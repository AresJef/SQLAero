//! One concrete plain/TLS byte channel with resumable MySQL message transfer.

use super::asynchronous::{AsyncBlockingGate, CancelGate};
use super::compression::{Algorithm, Codec as CompressionCodec, Options as CompressionOptions};
use super::deadline::{Direction, IoBudget, TimeoutKind};
use super::socket::{Transport, TransportError, WaitStatus};
use crate::memory::{Buffer, Pool, Scope};
use crate::protocol::framing::{MessageReader, MessageWriter, Progress, Sequence, WireError};
use rustls::{ClientConfig, ClientConnection};
use rustls_pki_types::ServerName;
use std::io;
use std::sync::Arc;

/// An actual channel failure, preserving its native source category.
#[derive(Debug, thiserror::Error)]
pub enum ChannelError {
    /// A classic-protocol or native storage failure.
    #[error(transparent)]
    Wire(WireError),
    /// A raw socket or readiness failure.
    #[error(transparent)]
    Transport(#[from] TransportError),
    /// The TLS engine rejected the peer or its records.
    #[error("TLS connection failed: {0}")]
    Tls(#[from] rustls::Error),
    /// The original total or no-progress interval expired.
    #[error(transparent)]
    Timeout(#[from] TimeoutKind),
}

impl From<WireError> for ChannelError {
    fn from(error: WireError) -> Self {
        // Read/Write must return io::Error. SocketIo preserves our exact
        // deadline kind as its source; recover that typed fact, not an errno
        // or message guess, before the native host boundary maps the failure.
        if let WireError::Io(io) = &error
            && let Some(kind) = io
                .get_ref()
                .and_then(|source| source.downcast_ref::<TimeoutKind>())
        {
            return Self::Timeout(*kind);
        }
        Self::Wire(error)
    }
}

/// Outcome of concrete channel work; waiting never discards message progress.
#[derive(Debug)]
pub enum Step<T> {
    /// The requested channel work completed.
    Ready(T),
    /// Wait for this specific network direction.
    Wait(Direction),
    /// Return to the host boundary for a signal check, retaining native state.
    Control,
}

/// Outcome of synchronous work after handling socket readiness locally.
#[derive(Debug)]
pub enum ControlStep<T> {
    /// The operation reached its next delivery boundary.
    Ready(T),
    /// Check host signals before resuming with the same budget.
    Control,
}

#[derive(Clone, Copy)]
pub(super) enum SendScope<'a> {
    None,
    Tracked(&'a Arc<Scope>),
    ControlFrame,
}

/// An owned socket and optional TLS state, shared by authentication and commands.
pub struct Channel {
    pub(crate) transport: Transport,
    pub(crate) pending: Pending,
    tls: Option<ClientConnection>,
    sequence: Sequence,
    local: bool,
    compression: Option<CompressionCodec>,
    plain: PlainInput,
}

#[derive(Clone, Copy)]
pub(crate) enum Pending {
    Control,
    Wait(Direction),
    TlsHandshake,
    FileRead,
}

const READ_AHEAD: usize = 8192;

// Like the socket receive queue, unread plaintext and deferred read outcomes
// survive command boundaries and writes. Only a layer change or a read that
// bypasses this queue requires it to be empty.
// This fixed transport workspace stays with the physical channel once allocated.
// Its private pool is independent of managed result and connection quotas.
#[derive(Default)]
struct PlainInput {
    bytes: Buffer<u8>,
    start: usize,
    end: usize,
    deferred: Option<io::Result<usize>>,
}

impl PlainInput {
    fn check_empty(&self) -> Result<(), WireError> {
        if self.start != self.end || self.deferred.is_some() {
            return Err(WireError::Malformed(
                "unconsumed plaintext at transport layer boundary",
            ));
        }
        Ok(())
    }

    fn consume(&mut self, target: &mut [u8]) -> usize {
        let count = target.len().min(self.end - self.start);
        target[..count].copy_from_slice(&self.bytes[self.start..self.start + count]);
        self.start += count;
        count
    }

    fn prepare(&mut self, scope: &Arc<Scope>) -> bool {
        if !scope.has_headroom(READ_AHEAD) {
            return false;
        }
        if self.bytes.is_empty() {
            let limit = READ_AHEAD + 128;
            let Ok(storage) = Scope::new(Pool::new(limit), limit) else {
                return false;
            };
            let mut bytes = Buffer::tracked(&storage);
            if bytes.resize(READ_AHEAD, 0).is_err() {
                return false;
            }
            self.bytes = bytes;
        }
        true
    }
}

struct PlainReader<'a, R> {
    input: &'a mut PlainInput,
    socket: R,
    scope: &'a Arc<Scope>,
}

impl<R: io::Read> io::Read for PlainReader<'_, R> {
    fn read(&mut self, target: &mut [u8]) -> io::Result<usize> {
        let input = &mut self.input;
        if target.is_empty() {
            return Ok(0);
        }
        if let Some(result) = input.deferred.take() {
            return result;
        }
        let cached = input.consume(target);
        if cached == target.len() {
            return Ok(cached);
        }

        // Complete the same framing window with at most one socket read. A
        // cached prefix alone can force an extra payload growth allocation.
        let target_len = target.len();
        let remaining = &mut target[cached..];
        let received = if target_len >= READ_AHEAD || !input.prepare(self.scope) {
            self.socket.read(remaining)
        } else {
            // A small suffix can share its refill with subsequent packets.
            self.socket.read(input.bytes.as_mut_slice()).map(|count| {
                input.start = 0;
                input.end = count;
                input.consume(remaining)
            })
        };
        match received {
            // Deliver the prefix first, then expose even a one-shot error
            // on the next read without retrying or reporting false progress.
            result @ (Ok(0) | Err(_)) if cached > 0 => {
                input.deferred = Some(result);
                Ok(cached)
            }
            result => result.map(|count| cached + count),
        }
    }
}

/// Translate rustls's full application buffer into resumable backpressure.
/// A zero socket write still means failure; this adapter is only for rustls's
/// bounded plaintext sink, which accepts more bytes after TLS records drain.
struct TlsPlaintextWriter<'a>(rustls::Writer<'a>);

impl io::Write for TlsPlaintextWriter<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        match self.0.write(bytes) {
            Ok(0) if !bytes.is_empty() => Err(io::ErrorKind::WouldBlock.into()),
            result => result,
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        self.0.flush()
    }
}

impl Channel {
    /// Wrap the selected endpoint. `local` is true only for the explicit Unix
    /// channel, not for a TCP loopback address.
    #[must_use]
    pub fn new(transport: Transport, local: bool) -> Self {
        Self {
            transport,
            pending: Pending::Control,
            tls: None,
            sequence: Sequence::default(),
            local,
            compression: None,
            plain: PlainInput::default(),
        }
    }

    /// Confirm completion of the originally selected endpoint.
    ///
    /// # Errors
    /// Returns its actual connection failure.
    pub fn connected(&mut self) -> Result<bool, ChannelError> {
        Ok(self.transport.connected()?)
    }

    /// Begin a new command's packet sequence after the preceding exchange has
    /// been fully consumed. Preserve any plaintext prefetched for the next
    /// exchange and keep the existing operation timeout budget.
    ///
    /// # Errors
    /// Returns a framing failure if a negotiated transport cannot begin a new
    /// exchange while preceding frame work is still incomplete.
    pub fn new_command(&mut self) -> Result<(), ChannelError> {
        if let Some(compression) = &mut self.compression {
            compression.start_command()?;
        }
        self.sequence = Sequence::default();
        Ok(())
    }

    /// Whether a compressed command was discarded after a local staging
    /// failure, before any downstream write attempt, with framing synchronized.
    /// Start a new command with a fresh message writer before sending again.
    #[must_use]
    pub fn discarded_unsent_command(&self) -> bool {
        self.compression
            .as_ref()
            .is_some_and(CompressionCodec::discarded_unsent_command)
    }

    /// Whether the authenticated channel uses an additional compression layer.
    #[must_use]
    pub const fn is_compressed(&self) -> bool {
        self.compression.is_some()
    }

    /// Enable the actually negotiated layer after the final authentication OK.
    /// # Errors
    /// Returns an invalid transition or actual compression-engine failure.
    pub fn enable_compression(
        &mut self,
        algorithm: Algorithm,
        zstd_level: u8,
    ) -> Result<(), ChannelError> {
        self.plain.check_empty()?;
        if self.compression.is_some() || self.tls.as_ref().is_some_and(|tls| tls.is_handshaking()) {
            return Err(WireError::Malformed(
                "compression cannot be activated in this channel state",
            )
            .into());
        }
        self.compression = Some(CompressionCodec::new(algorithm, zstd_level)?);
        Ok(())
    }

    pub(crate) fn trim_idle_compression(&mut self) {
        if let Some(codec) = &mut self.compression {
            codec.trim_idle();
        }
    }

    #[cfg(test)]
    pub(crate) fn compression_for_test(&mut self) -> &mut CompressionCodec {
        self.compression.as_mut().unwrap()
    }

    /// Actual immutable native snapshot; no compression is represented by None.
    #[must_use]
    pub fn compression_options(&self) -> Option<CompressionOptions> {
        self.compression.as_ref().map(CompressionCodec::snapshot)
    }

    /// Certify the already received whole-command boundary without reading a
    /// future frame. Compressed frames must have ended and passed validation
    /// before their final response may become a confirmed session fact.
    /// Plaintext read-ahead belongs to the next read, even for deferred EOF.
    ///
    /// # Errors
    /// Returns a malformed or failed compression-frame boundary. Intermediate
    /// result sets and streaming row batches must not call this operation.
    pub fn finish_response(&mut self) -> Result<(), ChannelError> {
        if let Some(compression) = &mut self.compression {
            compression.finish_response()?;
        }
        Ok(())
    }

    /// Return whether full authentication may use this established channel.
    #[must_use]
    pub fn secure(&self) -> bool {
        match &self.tls {
            Some(tls) => !tls.is_handshaking(),
            None => self.local,
        }
    }

    /// Borrow completed TLS engine facts only while the native wire owner is
    /// protected. Diagnostic adapters must copy their snapshot before returning
    /// it to a host; they must never retain this live session reference.
    #[must_use]
    pub fn tls_session(&self) -> Option<&ClientConnection> {
        self.tls.as_ref().filter(|tls| !tls.is_handshaking())
    }

    /// Install TLS only after the complete SSLRequest has been sent.
    ///
    /// # Errors
    /// Returns invalid upgrade state or invalid TLS configuration/name failures.
    pub fn start_tls(
        &mut self,
        config: Arc<ClientConfig>,
        name: ServerName<'static>,
    ) -> Result<(), ChannelError> {
        self.plain.check_empty()?;
        if self.tls.is_some() {
            return Err(WireError::Malformed("TLS was already started").into());
        }
        self.tls = Some(ClientConnection::new(config, name)?);
        Ok(())
    }

    /// Advance the TLS handshake, including its final outgoing flight.
    ///
    /// # Errors
    /// Returns real TLS, transport or timeout failures; no downgrade is attempted.
    pub fn handshake_step(&mut self, budget: &mut IoBudget) -> Result<Step<()>, ChannelError> {
        budget.check()?;
        for _ in 0..16 {
            match self.flush_tls(budget)? {
                Step::Ready(()) => (),
                other => return Ok(other),
            }
            let tls = self
                .tls
                .as_mut()
                .ok_or(WireError::Malformed("TLS handshake was not started"))?;
            if !tls.is_handshaking() {
                return Ok(Step::Ready(()));
            }
            match self.read_tls_record(budget)? {
                Step::Ready(()) => (),
                other => return Ok(other),
            }
        }
        Ok(Step::Control)
    }

    /// Drive readiness with the original budget, yielding at each host checkpoint.
    pub(crate) fn until_control<T>(
        &mut self,
        budget: &mut IoBudget,
        mut step: impl FnMut(&mut Self, &mut IoBudget) -> Result<Step<T>, ChannelError>,
    ) -> Result<ControlStep<T>, ChannelError> {
        loop {
            match step(self, budget)? {
                Step::Ready(value) => return Ok(ControlStep::Ready(value)),
                Step::Control => return Ok(ControlStep::Control),
                Step::Wait(direction) => {
                    if self.transport.is_async() {
                        self.pending = Pending::Wait(direction);
                        return Ok(ControlStep::Control);
                    }
                    if self.wait(direction, budget)? == WaitStatus::Control {
                        return Ok(ControlStep::Control);
                    }
                }
            }
        }
    }

    /// Send ordinary data, charging compressed storage to the supplied scope.
    pub(crate) fn send_until_control(
        &mut self,
        message: &mut MessageWriter,
        bytes: &[u8],
        budget: &mut IoBudget,
        scope: Option<&Arc<Scope>>,
    ) -> Result<ControlStep<()>, ChannelError> {
        self.until_control(budget, |channel, budget| {
            channel.send_step(message, bytes, budget, scope)
        })
    }

    /// Send a bounded CLOSE or QUIT independently of retained results.
    pub(crate) fn send_control_until_control(
        &mut self,
        message: &mut MessageWriter,
        bytes: &[u8],
        budget: &mut IoBudget,
    ) -> Result<ControlStep<()>, ChannelError> {
        self.until_control(budget, |channel, budget| {
            channel.send_scoped(message, bytes, budget, SendScope::ControlFrame)
        })
    }

    pub(crate) fn reuse_plain_row(
        &mut self,
        reader: &MessageReader,
        body: &Buffer<u8>,
        budget: &IoBudget,
    ) -> Result<Option<&[u8]>, ChannelError> {
        if self.compression.is_some() || self.tls.is_some() || self.plain.deferred.is_some() {
            return Ok(None);
        }
        budget.check()?;
        let input = &mut self.plain;
        let frame = reader.reuse_cached(
            &input.bytes[input.start..input.end],
            &mut self.sequence,
            body,
        );
        if let Some(data) = frame {
            input.start += 4 + data.len();
        }
        Ok(frame)
    }

    /// Receive one logical message or yield for a host check.
    pub(crate) fn receive_until_control(
        &mut self,
        message: &mut MessageReader,
        budget: &mut IoBudget,
        scope: Option<&Arc<Scope>>,
    ) -> Result<ControlStep<Buffer<u8>>, ChannelError> {
        self.until_control(budget, |channel, budget| {
            channel.receive_step(message, budget, scope)
        })
    }

    /// Advance a native request, keeping plaintext storage alive until every
    /// TLS record has also been flushed. Framing and network completion differ.
    ///
    /// # Errors
    /// Returns real framing, transport, TLS or timeout failures. Partial progress
    /// does not establish whether MySQL executed the command.
    pub fn send_step(
        &mut self,
        message: &mut MessageWriter,
        bytes: &[u8],
        budget: &mut IoBudget,
        scope: Option<&Arc<Scope>>,
    ) -> Result<Step<()>, ChannelError> {
        self.send_scoped(
            message,
            bytes,
            budget,
            scope.map_or(SendScope::None, SendScope::Tracked),
        )
    }

    fn send_scoped(
        &mut self,
        message: &mut MessageWriter,
        bytes: &[u8],
        budget: &mut IoBudget,
        scope: SendScope<'_>,
    ) -> Result<Step<()>, ChannelError> {
        if self.compression.is_some() || self.tls.is_some() {
            self.plain.check_empty()?;
        }
        budget.check()?;
        if self.compression.is_some() {
            if matches!(scope, SendScope::None) {
                return Err(WireError::Malformed("compressed send has no allocation scope").into());
            }
            return self.send_compressed(message, bytes, budget, scope);
        }
        if self.tls.is_none() {
            let mut socket = self.transport.io(budget);
            return message
                .step_with(bytes, &mut self.sequence, |first, second| {
                    socket.write_parts(first, second)
                })
                .map(|step| convert(step, Direction::Write))
                .map_err(ChannelError::from);
        }
        if !message.is_complete() {
            let tls = self
                .tls
                .as_mut()
                .ok_or(WireError::Malformed("missing TLS state"))?;
            if tls.is_handshaking() {
                return Err(WireError::Malformed("application data before TLS completion").into());
            }
            // Framing retains its exact offsets on both buffer pressure and a
            // bounded-work yield. Drain accepted records in either case before
            // returning to the host; never grow the TLS buffer without a bound.
            message.step(
                &mut TlsPlaintextWriter(tls.writer()),
                bytes,
                &mut self.sequence,
            )?;
        }
        match self.flush_tls(budget)? {
            Step::Ready(()) if message.is_complete() => Ok(Step::Ready(())),
            Step::Ready(()) => Ok(Step::Control),
            other => Ok(other),
        }
    }

    /// Advance a response without losing partial headers across TLS records or
    /// host signal checks. Final Python values are not constructed here.
    ///
    /// # Errors
    /// Returns real framing, transport, TLS or timeout failures.
    pub fn receive_step(
        &mut self,
        message: &mut MessageReader,
        budget: &mut IoBudget,
        scope: Option<&Arc<Scope>>,
    ) -> Result<Step<Buffer<u8>>, ChannelError> {
        budget.check()?;
        if self.compression.is_some() {
            return self.receive_compressed(
                message,
                budget,
                scope.ok_or(WireError::Malformed(
                    "compressed receive has no allocation scope",
                ))?,
            );
        }
        if self.tls.is_none() {
            let mut socket = self.transport.io(budget);
            // Authentication uses unscoped reads up to the negotiated upgrade.
            let progress = if let Some(scope) = scope {
                let mut reader = PlainReader {
                    input: &mut self.plain,
                    socket,
                    scope,
                };
                message.step(&mut reader, &mut self.sequence)
            } else {
                self.plain.check_empty()?;
                message.step(&mut socket, &mut self.sequence)
            };
            return progress
                .map(|step| convert(step, Direction::Read))
                .map_err(ChannelError::from);
        }
        self.receive_tls_loop(budget, |channel| {
            let tls = channel
                .tls
                .as_mut()
                .ok_or(WireError::Malformed("missing TLS state"))?;
            message.step(&mut tls.reader(), &mut channel.sequence)
        })
    }

    fn send_compressed(
        &mut self,
        message: &mut MessageWriter,
        bytes: &[u8],
        budget: &mut IoBudget,
        scope: SendScope<'_>,
    ) -> Result<Step<()>, ChannelError> {
        let compression = self
            .compression
            .as_mut()
            .ok_or(WireError::Malformed("missing compression layer"))?;
        if self.tls.is_none() {
            return compression
                .write_scoped(
                    message,
                    bytes,
                    &mut self.transport.io(budget),
                    &mut self.sequence,
                    scope,
                )
                .map(|step| convert(step, Direction::Write))
                .map_err(ChannelError::from);
        }
        let tls = self
            .tls
            .as_mut()
            .ok_or(WireError::Malformed("missing TLS state"))?;
        if tls.is_handshaking() {
            return Err(WireError::Malformed("application data before TLS completion").into());
        }
        // Even after normal framing is complete, the last compressed block may
        // still need flushing. TLS buffer pressure is relieved by flush_tls.
        let complete = matches!(
            compression.write_scoped(
                message,
                bytes,
                &mut TlsPlaintextWriter(tls.writer()),
                &mut self.sequence,
                scope
            )?,
            Progress::Ready(())
        );
        match self.flush_tls(budget)? {
            Step::Ready(()) if complete => Ok(Step::Ready(())),
            Step::Ready(()) => Ok(Step::Control),
            other => Ok(other),
        }
    }

    fn receive_compressed(
        &mut self,
        message: &mut MessageReader,
        budget: &mut IoBudget,
        scope: &Arc<Scope>,
    ) -> Result<Step<Buffer<u8>>, ChannelError> {
        if self.tls.is_none() {
            let compression = self
                .compression
                .as_mut()
                .ok_or(WireError::Malformed("missing compression layer"))?;
            return compression
                .read_message_step(
                    message,
                    &mut self.transport.io(budget),
                    &mut self.sequence,
                    scope,
                )
                .map(|step| convert(step, Direction::Read))
                .map_err(ChannelError::from);
        }
        self.receive_tls_loop(budget, |channel| {
            let tls = channel
                .tls
                .as_mut()
                .ok_or(WireError::Malformed("missing TLS state"))?;
            let compression = channel
                .compression
                .as_mut()
                .ok_or(WireError::Malformed("missing compression layer"))?;
            compression.read_message_step(message, &mut tls.reader(), &mut channel.sequence, scope)
        })
    }

    fn receive_tls_loop<T>(
        &mut self,
        budget: &mut IoBudget,
        mut receive: impl FnMut(&mut Self) -> Result<Progress<T>, WireError>,
    ) -> Result<Step<T>, ChannelError> {
        if self.tls.as_ref().is_some_and(|tls| tls.is_handshaking()) {
            return Err(WireError::Malformed("application data before TLS completion").into());
        }
        for _ in 0..16 {
            match receive(self)? {
                Progress::Ready(value) => return Ok(Step::Ready(value)),
                Progress::Yield => return Ok(Step::Control),
                Progress::Pending => (),
            }
            match self.flush_tls(budget)? {
                Step::Ready(()) => (),
                Step::Wait(direction) => return Ok(Step::Wait(direction)),
                Step::Control => return Ok(Step::Control),
            }
            match self.read_tls_record(budget)? {
                Step::Ready(()) => (),
                Step::Wait(direction) => return Ok(Step::Wait(direction)),
                Step::Control => return Ok(Step::Control),
            }
        }
        Ok(Step::Control)
    }

    fn read_tls_record(&mut self, budget: &mut IoBudget) -> Result<Step<()>, ChannelError> {
        let tls = self
            .tls
            .as_mut()
            .ok_or(WireError::Malformed("missing TLS state"))?;
        match tls.read_tls(&mut self.transport.io(budget)) {
            Ok(0) => Err(WireError::Io(io::ErrorKind::UnexpectedEof.into()).into()),
            Ok(_) => {
                if tls.is_handshaking() && self.transport.is_async() {
                    self.pending = Pending::TlsHandshake;
                    return Ok(Step::Control);
                }
                tls.process_new_packets()?;
                Ok(Step::Ready(()))
            }
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                Ok(Step::Wait(Direction::Read))
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => Ok(Step::Control),
            Err(error) => Err(WireError::Io(error).into()),
        }
    }

    fn flush_tls(&mut self, budget: &mut IoBudget) -> Result<Step<()>, ChannelError> {
        let Some(tls) = self.tls.as_mut() else {
            return Ok(Step::Ready(()));
        };
        let mut transferred = 0;
        while tls.wants_write() {
            if transferred >= 256 * 1024 {
                return Ok(Step::Control);
            }
            match tls.write_tls(&mut self.transport.io(budget)) {
                Ok(0) => return Err(WireError::Io(io::ErrorKind::WriteZero.into()).into()),
                Ok(length) => transferred += length,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    return Ok(Step::Wait(Direction::Write));
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                    return Ok(Step::Control);
                }
                Err(error) => return Err(WireError::Io(error).into()),
            }
        }
        Ok(Step::Ready(()))
    }

    /// Wait only as long as the existing monotonic budget permits.
    ///
    /// # Errors
    /// Returns the actual readiness or timeout failure.
    pub fn wait(
        &mut self,
        direction: Direction,
        budget: &mut IoBudget,
    ) -> Result<WaitStatus, ChannelError> {
        Ok(self.transport.wait(direction, budget)?)
    }

    /// Return the actual negotiated TLS protocol version, if enabled.
    #[must_use]
    pub fn tls_version(&self) -> Option<rustls::ProtocolVersion> {
        self.tls.as_ref()?.protocol_version()
    }

    /// Disable the local transport without claiming server-side cancellation.
    ///
    /// # Errors
    /// Returns the actual shutdown failure.
    pub fn shutdown(&self) -> Result<(), ChannelError> {
        Ok(self.transport.shutdown()?)
    }
}

fn convert<T>(step: Progress<T>, direction: Direction) -> Step<T> {
    match step {
        Progress::Ready(value) => Step::Ready(value),
        Progress::Pending => Step::Wait(direction),
        Progress::Yield => Step::Control,
    }
}

#[cfg(test)]
pub(crate) fn paused_peer(
    expected: Vec<u8>,
    compression: Option<Algorithm>,
) -> (
    Channel,
    IoBudget,
    std::thread::JoinHandle<std::net::TcpStream>,
) {
    use crate::memory::Pool;
    use crate::protocol::framing;
    use std::net::TcpListener;
    use std::time::Duration;

    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let address = listener.local_addr().unwrap();
    let timeout = Some(Duration::from_secs(5));
    let peer = std::thread::spawn(move || {
        let (mut socket, _) = listener.accept().unwrap();
        socket.set_read_timeout(timeout).unwrap();
        let mut sequence = Sequence::default();
        let received = if let Some(algorithm) = compression {
            let scope = Scope::new(Pool::new(4_000_000), 4_000_000).unwrap();
            let mut codec = CompressionCodec::new(algorithm, 3).unwrap();
            let mut reader = MessageReader::tracked(expected.len(), &scope);
            loop {
                if let Progress::Ready(bytes) = codec
                    .read_message_step(&mut reader, &mut socket, &mut sequence, &scope)
                    .unwrap()
                {
                    codec.finish_response().unwrap();
                    break bytes;
                }
            }
        } else {
            framing::read_message(&mut socket, &mut sequence, expected.len()).unwrap()
        };
        assert_eq!(received.as_slice(), expected);
        socket
    });
    let mut channel = Channel::new(Transport::tcp(address).unwrap(), false);
    let mut budget = IoBudget::new(TimeoutKind::Operation, timeout, None, None);
    while !channel.connected().unwrap() {
        channel.wait(Direction::Write, &mut budget).unwrap();
    }
    if let Some(algorithm) = compression {
        channel.enable_compression(algorithm, 3).unwrap();
    }
    (channel, budget, peer)
}

impl Channel {
    pub(crate) fn retire_async(&mut self) {
        drop(self.transport.take_async());
    }

    pub(crate) async fn resume_async(
        &mut self,
        budget: &mut IoBudget,
        gate: &AsyncBlockingGate,
        cancel: &CancelGate,
    ) -> Result<(), ChannelError> {
        let parked = cancel.park(&mut self.transport)?;
        match std::mem::replace(&mut self.pending, Pending::Control) {
            Pending::Control => cancel.wait(budget, None, tokio::task::yield_now()).await?,
            Pending::Wait(dir) => cancel
                .wait(
                    budget,
                    Some(dir),
                    std::future::poll_fn(|cx| parked.poll_ready(cx, dir, cancel)),
                )
                .await?
                .map_err(TransportError::from)?,
            Pending::TlsHandshake => {
                let mut tls = self
                    .tls
                    .take()
                    .ok_or(WireError::Malformed("missing handshake"))?;
                self.tls = Some(
                    gate.run(false, budget, cancel, move || {
                        tls.process_new_packets().map(|_| tls)
                    })
                    .await??,
                );
            }
            Pending::FileRead => return Err(WireError::Malformed("missing LOCAL driver").into()),
        }
        self.transport = parked.reclaim(cancel)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};

    #[test]
    fn unread_plaintext_blocks_bypass_and_protocol_transitions() {
        let (mut channel, mut budget, peer) = paused_peer(vec![1], None);
        let mut request = MessageWriter::new(1, 1).unwrap();
        assert!(matches!(
            channel.send_until_control(&mut request, &[1], &mut budget, None),
            Ok(ControlStep::Ready(()))
        ));
        let mut socket = peer.join().unwrap();
        socket.write_all(&[1, 0, 0, 1, 42, 0, 0, 0, 2]).unwrap();
        let mut greeting = MessageReader::new(1);
        assert!(
            matches!(channel.receive_until_control(&mut greeting, &mut budget, None), Ok(ControlStep::Ready(value)) if value.as_slice() == [42])
        );
        assert!(channel.plain.bytes.is_empty());
        let scope = Scope::new(Pool::new(65536), 65536).unwrap();
        assert!(channel.plain.prepare(&scope));
        // Model a prefetched header independently of TCP segmentation.
        channel.plain.end = 4;
        assert!(matches!(
            channel.receive_step(&mut MessageReader::new(1), &mut budget, None),
            Err(ChannelError::Wire(WireError::Malformed(_)))
        ));
        assert!(channel.enable_compression(Algorithm::Zlib, 3).is_err());
        let config = ClientConfig::builder()
            .with_root_certificates(rustls::RootCertStore::empty())
            .with_no_client_auth();
        assert!(
            channel
                .start_tls(Arc::new(config), ServerName::try_from("localhost").unwrap())
                .is_err()
        );
        // Simulate a violated post-upgrade invariant without consuming the queue.
        channel.compression = Some(CompressionCodec::new(Algorithm::Zlib, 3).unwrap());
        let mut upload = MessageWriter::new(1, 1).unwrap();
        assert!(
            channel
                .send_step(&mut upload, &[1], &mut budget, Some(&scope))
                .is_err()
        );
        assert!(!upload.has_started());
    }

    #[test]
    fn partial_compressed_frame_still_blocks_exchange_boundaries() {
        let (mut channel, mut budget, peer) = paused_peer(vec![3], Some(Algorithm::Zlib));
        let scope = Scope::new(Pool::new(4_000_000), 4_000_000).unwrap();
        let mut request = MessageWriter::new(1, 1).unwrap();
        assert!(matches!(
            channel.send_until_control(&mut request, &[3], &mut budget, Some(&scope)),
            Ok(ControlStep::Ready(()))
        ));
        let mut socket = peer.join().unwrap();
        socket.write_all(&[5]).unwrap();
        channel.wait(Direction::Read, &mut budget).unwrap();
        assert!(matches!(
            channel.receive_step(&mut MessageReader::new(1), &mut budget, Some(&scope)),
            Ok(Step::Wait(Direction::Read))
        ));
        assert!(channel.finish_response().is_err());
        assert!(channel.new_command().is_err());
    }

    #[test]
    fn reuse_plain_row_respects_deferred_eof_and_reuses_exact_buffer() {
        let (mut ch, mut budget, peer) = paused_peer(vec![3], None);
        let scope = Scope::new(Pool::new(65536), 65536).unwrap();
        let baseline = scope.used();
        assert!(ch.plain.prepare(&scope));
        ch.new_command().unwrap();
        let mut req = MessageWriter::new(1, 1).unwrap();
        assert!(matches!(
            ch.send_until_control(&mut req, &[3], &mut budget, Some(&scope)),
            Ok(ControlStep::Ready(()))
        ));
        let _socket = peer.join().unwrap();
        ch.plain.bytes.as_mut_slice()[..16]
            .copy_from_slice(&[2, 0, 0, 1, 1, 42, 2, 0, 0, 2, 1, 43, 2, 0, 0, 3]);
        ch.plain.end = 16;
        let mut reader = MessageReader::tracked(1024, &scope);
        reader.guard_header(&scope);
        let mut body = Buffer::tracked(&scope);
        body.reserve_exact(2).unwrap();
        body.extend_from_slice(&[1, 41]).unwrap();
        let ptr = body.as_ptr();
        ch.plain.deferred = Some(Ok(0));
        assert!(
            ch.reuse_plain_row(&reader, &body, &budget)
                .unwrap()
                .is_none()
        );
        assert_eq!(ch.plain.start, 0);
        assert_eq!(ch.plain.deferred.take().unwrap().unwrap(), 0);
        for i in 0usize..2 {
            let frame = ch
                .reuse_plain_row(&reader, &body, &budget)
                .unwrap()
                .unwrap();
            assert_eq!(frame, &[1, 42 + i as u8]);
            body.as_mut_slice().copy_from_slice(frame);
            assert_eq!(body.as_ptr(), ptr);
            assert_eq!(body.as_slice(), &[1, 42 + i as u8]);
            assert_eq!(ch.plain.start, (i + 1) * 6);
            assert_eq!(scope.used(), baseline + 2);
        }
        assert!(
            ch.reuse_plain_row(&reader, &body, &budget)
                .unwrap()
                .is_none()
        );
        assert_eq!(ch.plain.start, 12);
        assert_eq!(ch.sequence.next(), 3);
        drop(body);
        assert_eq!(scope.used(), baseline);
    }

    #[test]
    fn plaintext_read_ahead_survives_command_sequence_reset() {
        let (mut channel, mut budget, peer) = paused_peer(vec![3], None);
        let scope = Scope::new(Pool::new(65536), 65536).unwrap();
        // Keep the peer silent. Both responses must come from the same refill.
        assert!(channel.plain.prepare(&scope));
        channel.plain.bytes.as_mut_slice()[..10].copy_from_slice(&[1, 0, 0, 1, 42, 1, 0, 0, 1, 43]);
        channel.plain.end = 10;
        for expected in [42, 43] {
            channel.new_command().unwrap();
            let mut request = MessageWriter::new(1, 1).unwrap();
            assert!(matches!(
                channel.send_until_control(&mut request, &[3], &mut budget, Some(&scope)),
                Ok(ControlStep::Ready(()))
            ));
            let mut reader = MessageReader::new(1);
            assert!(matches!(
                channel.receive_until_control(&mut reader, &mut budget, Some(&scope)),
                Ok(ControlStep::Ready(value)) if value.as_slice() == [expected]
            ));
            channel.finish_response().unwrap();
        }
        channel.plain.check_empty().unwrap();
        let mut second = [0; 5];
        peer.join().unwrap().read_exact(&mut second).unwrap();
        assert_eq!(second, [1, 0, 0, 0, 3]);
    }

    #[test]
    fn deferred_plaintext_eof_belongs_to_the_next_read() {
        let (mut channel, mut budget, peer) = paused_peer(vec![3], None);
        let scope = Scope::new(Pool::new(65536), 65536).unwrap();
        let mut reader = PlainReader {
            input: &mut channel.plain,
            socket: &[41, 42][..],
            scope: &scope,
        };
        assert_eq!(reader.read(&mut [0]).unwrap(), 1);
        // Deliver the cached prefix before reporting EOF from the refill.
        let mut tail = [0; 2];
        assert_eq!(reader.read(&mut tail).unwrap(), 1);
        assert_eq!(tail[0], 42);
        assert!(matches!(channel.plain.deferred, Some(Ok(0))));
        channel.finish_response().unwrap();
        channel.new_command().unwrap();
        let mut request = MessageWriter::new(1, 1).unwrap();
        assert!(matches!(
            channel.send_until_control(&mut request, &[3], &mut budget, Some(&scope)),
            Ok(ControlStep::Ready(()))
        ));
        let _socket = peer.join().unwrap();
        assert!(matches!(
            channel.receive_step(&mut MessageReader::new(1), &mut budget, Some(&scope)),
            Err(ChannelError::Wire(WireError::Io(error))) if error.kind() == io::ErrorKind::UnexpectedEof
        ));
        channel.plain.check_empty().unwrap();
    }

    #[test]
    fn quit_can_be_sent_with_unread_plaintext() {
        let (mut channel, mut budget, peer) = paused_peer(vec![1], None);
        let scope = Scope::new(Pool::new(65536), 65536).unwrap();
        assert!(channel.plain.prepare(&scope));
        channel.plain.end = 4;
        let mut quit = MessageWriter::new(1, 1).unwrap();
        assert!(matches!(
            channel.send_control_until_control(&mut quit, &[1], &mut budget),
            Ok(ControlStep::Ready(()))
        ));
        peer.join().unwrap();
        assert_eq!((channel.plain.start, channel.plain.end), (0, 4));
    }

    #[test]
    fn read_ahead_rejects_oversize_before_payload_allocation() {
        let scope = Scope::new(Pool::new(65536), 65536).unwrap();
        let before = scope.used();
        let mut input = PlainInput::default();
        let mut reader = PlainReader {
            input: &mut input,
            socket: &[9, 0, 0, 0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 0, 0, 0, 1][..],
            scope: &scope,
        };
        let mut message = MessageReader::tracked(8, &scope);
        assert!(matches!(
            message.step(&mut reader, &mut Sequence::default()),
            Err(WireError::Limit {
                required: 9,
                limit: 8
            })
        ));
        assert_eq!(scope.used(), before);
        assert_eq!(input.start, 4);
        assert_eq!(input.end, 17);
        assert!(input.check_empty().is_err());
    }

    #[test]
    fn tight_result_or_connection_credit_reads_only_the_current_packet() {
        for (total, limit) in [(128, 65536), (65536, 128)] {
            let scope = Scope::new(Pool::new(total), limit).unwrap();
            let mut input = PlainInput::default();
            let mut reader = PlainReader {
                input: &mut input,
                socket: &[1, 0, 0, 0, 42, 0, 0, 0, 1][..],
                scope: &scope,
            };
            let mut message = MessageReader::tracked(1, &scope);
            let Progress::Ready(value) =
                message.step(&mut reader, &mut Sequence::default()).unwrap()
            else {
                panic!("expected complete row");
            };
            assert_eq!(value.as_slice(), &[42]);
            assert_eq!(reader.socket, &[0, 0, 0, 1]);
            assert!(input.bytes.is_empty());
        }
    }

    struct Reads<I>(I);
    impl<'a, I: Iterator<Item = Result<&'a [u8], io::ErrorKind>>> Read for Reads<I> {
        fn read(&mut self, target: &mut [u8]) -> io::Result<usize> {
            self.0.next().unwrap()?.read(target)
        }
    }

    #[test]
    fn cached_prefix_preserves_tracked_payload_growth_under_either_quota() {
        let mut bytes = vec![0x30, 0x75, 0, 0];
        bytes.resize(30_004, b'A');
        for (total, limit) in [(47_000, 100_000), (100_000, 47_000)] {
            let scope = Scope::new(Pool::new(total), limit).unwrap();
            let baseline = scope.used();
            let mut input = PlainInput::default();
            let mut cached = PlainReader {
                input: &mut input,
                socket: bytes.as_slice(),
                scope: &scope,
            };
            let mut direct = bytes.as_slice();
            for mut source in [&mut direct as &mut dyn Read, &mut cached] {
                let mut message = MessageReader::tracked(30_000, &scope);
                let Progress::Ready(row) =
                    message.step(&mut source, &mut Sequence::default()).unwrap()
                else {
                    panic!("expected a complete frame");
                };
                assert_eq!(row.as_slice(), &bytes[4..]);
                drop(row);
                assert_eq!(scope.used(), baseline);
            }
            assert_eq!(input.bytes.len(), READ_AHEAD);
            input.check_empty().unwrap();
        }
    }

    #[test]
    fn cached_prefix_precedes_one_shot_socket_outcomes() {
        for outcome in [
            Err(io::ErrorKind::WouldBlock),
            Err(io::ErrorKind::Interrupted),
            Err(io::ErrorKind::ConnectionReset),
            Ok(&b""[..]),
        ] {
            let scope = Scope::new(Pool::new(20_000), 20_000).unwrap();
            let mut input = PlainInput::default();
            let mut events = [Ok(&b"abc"[..]), outcome, Ok(&b"de"[..])].into_iter();
            let mut reader = PlainReader {
                input: &mut input,
                socket: Reads(&mut events),
                scope: &scope,
            };
            let mut bytes = [0; 5];
            assert_eq!(reader.read(&mut bytes[..1]).unwrap(), 1);
            assert_eq!(reader.read(&mut bytes[1..]).unwrap(), 2);
            assert_eq!(reader.socket.0.len(), 1);
            assert_eq!(
                reader.read(&mut bytes[3..]).map_err(|e| e.kind()),
                outcome.map(<[u8]>::len)
            );
            assert_eq!(reader.read(&mut bytes[3..]).unwrap(), 2);
            assert_eq!(&bytes, b"abcde");
        }
    }

    #[test]
    fn read_ahead_probes_never_compete_with_other_result_allocations() {
        let pool = Pool::new(20_000);
        let probing = Scope::new(Arc::clone(&pool), 20_000).unwrap();
        let allocating = Scope::new(Arc::clone(&pool), 20_000).unwrap();
        let baseline = pool.used();
        let mut input = PlainInput::default();
        assert!(input.prepare(&probing));
        let start = std::sync::Barrier::new(2);
        std::thread::scope(|threads| {
            threads.spawn(|| {
                start.wait();
                for _ in 0..500_000 {
                    std::hint::black_box(input.prepare(&probing));
                }
            });
            start.wait();
            for _ in 0..500_000 {
                assert_eq!(pool.used(), baseline);
                let credit = allocating.charge(15_000).unwrap();
                assert_eq!(pool.used(), baseline + 15_000);
                drop(credit);
            }
        });
        assert_eq!(pool.used(), baseline);
    }

    #[test]
    fn partial_header_yields_resume_and_retain_the_next_packet() {
        for split in 1..4 {
            let scope = Scope::new(Pool::new(65536), 65536).unwrap();
            let mut input = PlainInput::default();
            let bytes = [1, 0, 0, 255, 42, 0, 0, 0, 0];
            let mut sequence = Sequence::new(255);
            let mut message = MessageReader::tracked(1, &scope);
            let mut events = [
                Ok(&bytes[..split]),
                Err(io::ErrorKind::Interrupted),
                Err(io::ErrorKind::WouldBlock),
                Ok(&bytes[split..]),
                Ok(&[][..]),
            ]
            .into_iter();
            let mut reader = PlainReader {
                input: &mut input,
                socket: Reads(&mut events),
                scope: &scope,
            };
            assert!(matches!(
                message.step(&mut reader, &mut sequence),
                Ok(Progress::Yield)
            ));
            assert!(matches!(
                message.step(&mut reader, &mut sequence),
                Ok(Progress::Pending)
            ));
            assert!(
                matches!(message.step(&mut reader, &mut sequence), Ok(Progress::Ready(row)) if row.as_slice() == [42])
            );
            assert!(reader.input.check_empty().is_err());
            let mut next = MessageReader::tracked(1, &scope);
            assert!(
                matches!(next.step(&mut reader, &mut sequence), Ok(Progress::Ready(row)) if row.is_empty())
            );
            assert_eq!(sequence.next(), 1);
            reader.input.check_empty().unwrap();
            let mut last = MessageReader::tracked(1, &scope);
            assert!(
                matches!(last.step(&mut reader, &mut sequence), Err(WireError::Io(error)) if error.kind() == io::ErrorKind::UnexpectedEof)
            );
        }
    }

    #[test]
    fn large_plain_frame_reads_directly_and_consumes_wrapped_terminator() {
        use crate::protocol::framing::{MAX_FRAME_PAYLOAD, read_message, write_message};
        let scope = Scope::new(Pool::new(65536), 65536).unwrap();
        let mut input = PlainInput::default();
        let payload = vec![42; MAX_FRAME_PAYLOAD];
        let mut bytes = Vec::new();
        write_message(&mut bytes, &payload, &mut Sequence::new(255), payload.len()).unwrap();
        let mut reader = PlainReader {
            input: &mut input,
            socket: bytes.as_slice(),
            scope: &scope,
        };
        let mut sequence = Sequence::new(255);
        assert_eq!(
            read_message(&mut reader, &mut sequence, payload.len()).unwrap(),
            payload
        );
        assert_eq!(sequence.next(), 1);
        input.check_empty().unwrap();
    }

    #[test]
    fn tls_application_buffer_pressure_preserves_partial_writes() {
        let config = ClientConfig::builder()
            .with_root_certificates(rustls::RootCertStore::empty())
            .with_no_client_auth();
        let name = ServerName::try_from("localhost").expect("valid test server name");
        let mut tls = ClientConnection::new(Arc::new(config), name).expect("valid test config");
        tls.set_buffer_limit(Some(1));
        let mut writer = TlsPlaintextWriter(tls.writer());
        assert_eq!(writer.write(b"ab").expect("first byte fits"), 1);
        assert_eq!(
            writer.write(b"b").expect_err("buffer is full").kind(),
            io::ErrorKind::WouldBlock
        );
        assert_eq!(writer.write(b"").expect("empty write remains empty"), 0);
    }

    #[test]
    fn only_actual_native_deadline_sources_become_timeout_variants() {
        for kind in [
            TimeoutKind::Connect,
            TimeoutKind::Operation,
            TimeoutKind::Read,
            TimeoutKind::Write,
        ] {
            let native = io::Error::new(io::ErrorKind::TimedOut, kind);
            assert!(
                matches!(ChannelError::from(WireError::Io(native)), ChannelError::Timeout(actual) if actual==kind)
            );
        }
        let os = io::Error::new(io::ErrorKind::TimedOut, "unrelated OS timeout");
        assert!(matches!(
            ChannelError::from(WireError::Io(os)),
            ChannelError::Wire(WireError::Io(_))
        ));
    }
}
