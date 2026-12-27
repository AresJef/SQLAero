//! The classic compression layer, independent of socket and TLS ownership.

use super::channel::SendScope;
use crate::memory::{Buffer, Scope};
use crate::protocol::CapabilityFlags;
use crate::protocol::framing::{MessageReader, MessageWriter, Progress, Sequence, WireError};
use std::io::{self, Read, Write};
use std::sync::Arc;

mod engine;
mod inbound;
mod outbound;

use inbound::Inbound;
#[cfg(test)]
pub(crate) use outbound::FAIL_NEXT_COMPRESSED_BODY_WRITE;
use outbound::Outbound;

/// One connection's compression state, above plain/TLS I/O and below normal
/// classic framing. Its sequence is independent of the normal packet sequence.
pub struct Codec {
    algorithm: Algorithm,
    zstd_level: u8,
    sequence: u8,
    inbound: Inbound,
    outbound: Outbound,
    ready: Option<Buffer<u8>>,
    failed: bool,
    command_write: CommandWrite,
}

enum CommandWrite {
    New,
    Staging(Sequence),
    Exchanged,
    Discarded,
}

impl Codec {
    /// Initialize the actually negotiated algorithm after authentication OK.
    /// No dictionary, legacy format or background worker is enabled.
    ///
    /// # Errors
    /// Returns an invalid level. Zstandard contexts are allocated on first use.
    pub fn new(algorithm: Algorithm, zstd_level: u8) -> Result<Self, WireError> {
        if !(1..=22).contains(&zstd_level) {
            return Err(WireError::Malformed("invalid Zstandard compression level"));
        }
        Ok(Self {
            algorithm,
            zstd_level,
            sequence: 0,
            inbound: Inbound::new(algorithm),
            outbound: Outbound::new(algorithm, zstd_level),
            ready: None,
            failed: false,
            command_write: CommandWrite::New,
        })
    }

    /// Actual configured wire algorithm, without any Python object dependency.
    #[must_use]
    pub const fn algorithm(&self) -> Algorithm {
        self.algorithm
    }

    /// Actual immutable single-algorithm configuration, without reparsing user
    /// input or constructing a Python object. The level applies only to zstd.
    #[must_use]
    pub const fn snapshot(&self) -> Options {
        Options {
            algorithms: Algorithms(match self.algorithm {
                Algorithm::Zlib => 1,
                Algorithm::Zstd => 2,
            }),
            zstd_level: self.zstd_level,
        }
    }

    /// Current Zstandard encoder/decoder context sizes reported by the frozen
    /// safe library, excluding result buffers. This is a point-in-time native
    /// workspace observation, not a peak or process-RSS bound. The decoder's
    /// history window is separately capped at log2(16 MiB). An unallocated
    /// Zstandard context contributes zero bytes.
    #[must_use]
    pub fn zstd_workspace_bytes(&self) -> Option<(usize, usize)> {
        Some((
            self.outbound.encoder.zstd_workspace_bytes()?,
            self.inbound.decoder.zstd_workspace_bytes()?,
        ))
    }

    /// Reset independent framing only at a fully synchronized command boundary.
    /// This does not discard unread bytes or silently repair a failed exchange.
    ///
    /// # Errors
    /// Rejects unconsumed compressed input/output or a previous framing failure.
    pub fn start_command(&mut self) -> Result<(), WireError> {
        self.finish_response()?;
        self.sequence = 0;
        self.outbound.start_command();
        self.command_write = CommandWrite::New;
        Ok(())
    }

    /// Whether a local staging failure discarded the command before any
    /// downstream write attempt and left the protocol synchronized.
    ///
    /// Discard the failed message writer and start a new command before
    /// sending again. This fact does not authorize replay of a request.
    #[must_use]
    pub const fn discarded_unsent_command(&self) -> bool {
        matches!(self.command_write, CommandWrite::Discarded) && !self.failed
    }

    /// Validate an actual command terminator without reading another frame or
    /// resetting either sequence. The read path validates a compressed footer
    /// before releasing its last expanded byte, so idle input also proves that
    /// footer was accepted. Unread bytes after a command terminator are invalid.
    ///
    /// # Errors
    /// Rejects unfinished frame contents, output or a previously failed codec.
    pub fn finish_response(&mut self) -> Result<(), WireError> {
        if !self.is_idle() {
            self.failed = true;
            return Err(WireError::Malformed(
                "compressed response has unfinished frame bytes",
            ));
        }
        self.trim_idle();
        Ok(())
    }

    fn is_idle(&self) -> bool {
        !self.failed && self.ready.is_none() && self.inbound.is_idle() && self.outbound.is_idle()
    }

    pub(crate) fn trim_idle(&mut self) {
        const LIMIT: usize = 2 * 1024 * 1024;
        if !self.is_idle() {
            return;
        }
        if let Some((encoder, decoder)) = self.zstd_workspace_bytes()
            && encoder.saturating_add(decoder) > LIMIT
        {
            self.outbound.encoder.drop_workspace();
            self.inbound.decoder.drop_workspace();
        }
    }

    /// Feed a normal framing reader from bounded streaming decompression. The
    /// final logical message remains owned until its compressed checksum/footer
    /// is verified. Actual temporary buffer capacity shares the result scope.
    ///
    /// # Errors
    /// Preserves actual compressed lengths, independent sequence, engine,
    /// allocation and transport failures. Never retries as raw byte framing.
    pub fn read_message_step<R: Read>(
        &mut self,
        message: &mut MessageReader,
        source: &mut R,
        ordinary: &mut Sequence,
        scope: &Arc<Scope>,
    ) -> Result<Progress<Buffer<u8>>, WireError> {
        if self.failed {
            return Err(WireError::Malformed("compression exchange already failed"));
        }
        if self.discarded_unsent_command() {
            return Err(WireError::Malformed(
                "start a new command after discarded output",
            ));
        }
        self.command_write = CommandWrite::Exchanged;
        let result = self.read_inner(message, source, ordinary, scope);
        if result.is_err() {
            self.failed = true;
        }
        result
    }

    fn read_inner<R: Read>(
        &mut self,
        message: &mut MessageReader,
        source: &mut R,
        ordinary: &mut Sequence,
        scope: &Arc<Scope>,
    ) -> Result<Progress<Buffer<u8>>, WireError> {
        let mut work = 0;
        if self.ready.is_none() {
            loop {
                let mut adapter = Reader {
                    codec: self,
                    source,
                    scope,
                    work: &mut work,
                    error: None,
                };
                let result = message.step(&mut adapter, ordinary);
                if let Some(error) = adapter.error {
                    return Err(error);
                }
                match result {
                    Err(WireError::Sequence { received, .. })
                        if received == self.sequence.wrapping_sub(1) =>
                    {
                        // Match mysql_common's bounded net_flush exception;
                        // the outer compressed ID was already checked strictly.
                        message.accept_compressed_sequence(ordinary, received)?;
                    }
                    Err(error) => return Err(error),
                    Ok(Progress::Ready(bytes)) => {
                        self.ready = Some(bytes);
                        break;
                    }
                    Ok(Progress::Pending) => return Ok(Progress::Pending),
                    Ok(Progress::Yield) => return Ok(Progress::Yield),
                }
            }
        }
        let finishing_footer = self.inbound.needs_footer();
        if finishing_footer {
            match self.inbound.finish_footer(source, scope, &mut work)? {
                Progress::Ready(()) => (),
                Progress::Pending => return Ok(Progress::Pending),
                Progress::Yield => return Ok(Progress::Yield),
            }
        }
        let bytes = self.ready.take().ok_or(WireError::Malformed(
            "compression lost completed message ownership",
        ))?;
        // Reader already handled frames that ended on the last data byte.
        if finishing_footer {
            self.trim_idle();
        }
        Ok(Progress::Ready(bytes))
    }

    /// Frame and compress bounded chunks, preserving offsets across short
    /// writes and host-control returns. `message.is_complete()` alone does not
    /// mean this method has flushed its last compressed block; wait for Ready.
    ///
    /// # Errors
    /// Returns actual scope/quota, compression, framing or transport failures.
    pub fn write_message_step<W: Write>(
        &mut self,
        message: &mut MessageWriter,
        bytes: &[u8],
        target: &mut W,
        ordinary: &mut Sequence,
        scope: &Arc<Scope>,
    ) -> Result<Progress<()>, WireError> {
        self.write_scoped(message, bytes, target, ordinary, SendScope::Tracked(scope))
    }

    pub(super) fn write_scoped<W: Write>(
        &mut self,
        message: &mut MessageWriter,
        bytes: &[u8],
        target: &mut W,
        ordinary: &mut Sequence,
        scope: SendScope<'_>,
    ) -> Result<Progress<()>, WireError> {
        if self.failed {
            return Err(WireError::Malformed("compression exchange already failed"));
        }
        if self.discarded_unsent_command() {
            return Err(WireError::Malformed(
                "start a new command after discarded output",
            ));
        }
        if matches!(self.command_write, CommandWrite::New) {
            self.command_write = CommandWrite::Staging(*ordinary);
        }
        let result = self.write_inner(message, bytes, target, ordinary, scope);
        if self.outbound.write_attempted() {
            self.command_write = CommandWrite::Exchanged;
        }
        if let Err(error) = &result {
            let local_allocation = match error {
                WireError::Memory(_) | WireError::Allocation(_) => true,
                // Lazy creation reports Io, while native encoding reports Decode.
                // A downstream attempt already moved the command out of Staging.
                WireError::Decode(source) | WireError::Io(source) => {
                    source.kind() == io::ErrorKind::OutOfMemory
                }
                _ => false,
            };
            if local_allocation && let CommandWrite::Staging(initial) = self.command_write {
                // No downstream write was attempted and no input was read, so
                // the compressed sequence has not advanced. Only local staging
                // accepted bytes and advanced the ordinary sequence.
                self.outbound.release();
                *ordinary = initial;
                self.command_write = CommandWrite::Discarded;
                self.trim_idle();
            } else {
                self.failed = true;
            }
        }
        result
    }

    fn write_inner<W: Write>(
        &mut self,
        message: &mut MessageWriter,
        bytes: &[u8],
        target: &mut W,
        ordinary: &mut Sequence,
        scope: SendScope<'_>,
    ) -> Result<Progress<()>, WireError> {
        let mut work = 0;
        if !message.is_complete() {
            if matches!(scope, SendScope::ControlFrame) {
                self.outbound.stage_control_frame(bytes.len())?;
            }
            let mut adapter = Writer {
                codec: self,
                target,
                scope,
                work: &mut work,
                error: None,
            };
            let result = message.step(&mut adapter, bytes, ordinary);
            if let Some(error) = adapter.error {
                return Err(error);
            }
            match result? {
                Progress::Ready(()) => (),
                Progress::Pending => return Ok(Progress::Pending),
                Progress::Yield => return Ok(Progress::Yield),
            }
        }
        match self.outbound.flush(target, &mut self.sequence, &mut work)? {
            Progress::Ready(()) => {
                self.outbound.release();
                self.trim_idle();
                // MySQL net_flush and mysql_common's encoder synchronize the
                // next ordinary packet ID after flushing compressed output.
                *ordinary = Sequence::new(self.sequence);
                Ok(Progress::Ready(()))
            }
            Progress::Pending => Ok(Progress::Pending),
            Progress::Yield => Ok(Progress::Yield),
        }
    }
}

struct Reader<'a, R> {
    codec: &'a mut Codec,
    source: &'a mut R,
    scope: &'a Arc<Scope>,
    work: &'a mut usize,
    error: Option<WireError>,
}

impl<R: Read> Read for Reader<'_, R> {
    fn read(&mut self, target: &mut [u8]) -> io::Result<usize> {
        if target.is_empty() {
            return Ok(0);
        }
        loop {
            let result = self.codec.inbound.read_frame(
                self.source,
                &mut self.codec.sequence,
                target,
                self.scope,
                self.work,
            );
            let length = io_progress(result, &mut self.error)?;
            if self.codec.inbound.is_idle() {
                self.codec.trim_idle();
            }
            // Empty frames and standalone footers consume wire bytes without
            // producing ordinary bytes. Continue with the same work budget.
            if length != 0 {
                return Ok(length);
            }
        }
    }
}

struct Writer<'a, W> {
    codec: &'a mut Codec,
    target: &'a mut W,
    scope: SendScope<'a>,
    work: &'a mut usize,
    error: Option<WireError>,
}

impl<W: Write> Write for Writer<'_, W> {
    fn write(&mut self, input: &[u8]) -> io::Result<usize> {
        io_progress(self.write_chunk(input), &mut self.error)
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn io_progress(
    result: Result<Progress<usize>, WireError>,
    error: &mut Option<WireError>,
) -> io::Result<usize> {
    match result {
        Ok(Progress::Ready(length)) => Ok(length),
        Ok(Progress::Pending) => Err(io::ErrorKind::WouldBlock.into()),
        Ok(Progress::Yield) => Err(io::ErrorKind::Interrupted.into()),
        Err(actual) => {
            *error = Some(actual);
            Err(io::Error::other("compression layer failed"))
        }
    }
}

/// An actual negotiated compression algorithm; no compression is `None`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Algorithm {
    /// The classic zlib-wrapped deflate format.
    Zlib,
    /// A separate Zstandard frame for each compressed protocol payload.
    Zstd,
}

impl Algorithm {
    /// Canonical public algorithm name.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Zlib => "zlib",
            Self::Zstd => "zstd",
        }
    }
}

/// A normalized permission set. Input order never becomes an algorithm priority.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Algorithms(u8);

impl Algorithms {
    /// Default permission: only an uncompressed connection is allowed.
    pub const UNCOMPRESSED: Self = Self(4);

    /// An empty accumulator for incremental parsing.
    #[must_use]
    pub const fn empty() -> Self {
        Self(0)
    }

    /// Whether no algorithm is permitted.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Combine two permission sets without priority or duplicate entries.
    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Parse one exact lowercase algorithm name.
    ///
    /// # Errors
    /// Rejects empty items, unknown names and compound elements.
    pub fn parse_name(name: &str) -> Result<Self, &'static str> {
        if name == "zlib" {
            Ok(Self(1))
        } else if name == "zstd" {
            Ok(Self(2))
        } else if name == "uncompressed" {
            Ok(Self::UNCOMPRESSED)
        } else {
            Err("compression algorithm must be zlib, zstd or uncompressed")
        }
    }

    /// Parse one root CSV string; every empty item is an actual input error.
    ///
    /// # Errors
    /// Returns a strict unknown/empty algorithm error without arbitrary coercion.
    pub fn from_csv(names: &str) -> Result<Self, &'static str> {
        Self::from_names(names.split(','))
    }

    /// Parse list/tuple element names. Elements never recursively expand CSV.
    ///
    /// # Errors
    /// Rejects empty input, empty items, unknown names and compound elements.
    pub fn from_names<'a>(names: impl IntoIterator<Item = &'a str>) -> Result<Self, &'static str> {
        let mut algorithms = Self::empty();
        for name in names {
            algorithms = algorithms.union(Self::parse_name(name)?);
        }
        if algorithms.is_empty() {
            return Err("compression algorithms must not be empty");
        }
        Ok(algorithms)
    }

    /// Canonical names in stable order, independent of source ordering.
    pub fn names(self) -> impl Iterator<Item = &'static str> {
        ["zlib", "zstd", "uncompressed"]
            .into_iter()
            .enumerate()
            .filter_map(move |(index, name)| (self.0 & (1 << index) != 0).then_some(name))
    }

    /// Whether a compressed algorithm is explicitly permitted.
    #[must_use]
    pub const fn permits(self, algorithm: Algorithm) -> bool {
        self.0
            & match algorithm {
                Algorithm::Zlib => 1,
                Algorithm::Zstd => 2,
            }
            != 0
    }

    /// Whether a raw connection is explicitly permitted.
    #[must_use]
    pub const fn permits_uncompressed(self) -> bool {
        self.0 & 4 != 0
    }
}

/// Immutable native configuration shared by the shorthand and public class.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Options {
    algorithms: Algorithms,
    zstd_level: u8,
}

/// The exact flag offer and deterministic algorithm implied by a greeting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Negotiated {
    /// Only allowed compression flags that the greeting actually provided.
    pub capabilities: CapabilityFlags,
    /// Actual compression mode implied by those flags, or allowed raw mode.
    pub algorithm: Option<Algorithm>,
    /// Requested Zstandard level. It applies only if Zstandard is selected.
    pub zstd_level: u8,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            algorithms: Algorithms::UNCOMPRESSED,
            zstd_level: 3,
        }
    }
}

impl Options {
    /// Prepare one already type-checked native level in the approved 1..=22 range.
    ///
    /// # Errors
    /// Rejects an empty permission set or an out-of-range level. Python
    /// exact-int validation stays upstream.
    pub fn new(algorithms: Algorithms, zstd_level: u8) -> Result<Self, &'static str> {
        if algorithms.is_empty() {
            return Err("compression algorithms must not be empty");
        }
        if !(1..=22).contains(&zstd_level) {
            return Err("zstd_compression_level must be in 1..=22");
        }
        Ok(Self {
            algorithms,
            zstd_level,
        })
    }

    /// Prepared immutable permissions, without a Python input object's identity.
    #[must_use]
    pub const fn algorithms(self) -> Algorithms {
        self.algorithms
    }

    /// Configured native Zstandard level, applicable only to Zstandard.
    #[must_use]
    pub const fn zstd_level(self) -> u8 {
        self.zstd_level
    }

    /// Select the official priority zlib, then zstd, then explicitly allowed raw.
    /// A later authentication failure still keeps its actual server origin;
    /// greeting flags do not reveal whether the server permits raw connections.
    ///
    /// # Errors
    /// Rejects a greeting with no mutually permitted compressed capability when
    /// raw fallback was not explicitly allowed. Never reconnects or probes SQL.
    pub fn negotiate(self, server: CapabilityFlags) -> Result<Negotiated, &'static str> {
        let mut capabilities = CapabilityFlags::empty();
        if self.algorithms.permits(Algorithm::Zlib) {
            capabilities |= server & CapabilityFlags::CLIENT_COMPRESS;
        }
        if self.algorithms.permits(Algorithm::Zstd) {
            capabilities |= server & CapabilityFlags::CLIENT_ZSTD_COMPRESSION_ALGORITHM;
        }
        let algorithm = if capabilities.contains(CapabilityFlags::CLIENT_COMPRESS) {
            Some(Algorithm::Zlib)
        } else if capabilities.contains(CapabilityFlags::CLIENT_ZSTD_COMPRESSION_ALGORITHM) {
            Some(Algorithm::Zstd)
        } else if self.algorithms.permits_uncompressed() {
            None
        } else {
            return Err("server provides no permitted compression algorithm");
        };
        Ok(Negotiated {
            capabilities,
            algorithm,
            zstd_level: self.zstd_level,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::{Pool, Scope};
    use crate::protocol::framing;
    use std::io::Cursor;

    fn scope() -> Arc<Scope> {
        Scope::new(Pool::new(64 * 1024 * 1024), 64 * 1024 * 1024).unwrap()
    }

    fn send<W: Write>(
        codec: &mut Codec,
        bytes: &[u8],
        target: &mut W,
        sequence: &mut Sequence,
        scope: &Arc<Scope>,
    ) {
        let mut message = MessageWriter::new(bytes.len(), bytes.len()).unwrap();
        for _ in 0..100_000 {
            if matches!(
                codec
                    .write_message_step(&mut message, bytes, target, sequence, scope)
                    .unwrap(),
                Progress::Ready(())
            ) {
                return;
            }
        }
        panic!("bounded writer did not finish");
    }

    fn receive<R: Read>(
        codec: &mut Codec,
        source: &mut R,
        sequence: &mut Sequence,
        scope: &Arc<Scope>,
    ) -> Result<Buffer<u8>, WireError> {
        let mut message = MessageReader::tracked(8 * 1024 * 1024, scope);
        for _ in 0..100_000 {
            if let Progress::Ready(bytes) =
                codec.read_message_step(&mut message, source, sequence, scope)?
            {
                return Ok(bytes);
            }
        }
        panic!("bounded reader did not finish");
    }

    fn frame(algorithm: Algorithm, plain: &[u8]) -> Vec<u8> {
        let mut encoder = engine::Encoder::new(algorithm, 3);
        let mut compressed = vec![0; engine::Encoder::bound(plain.len())];
        let length = encoder.encode(plain, &mut compressed).unwrap();
        compressed.truncate(length);
        let expanded = plain.len();
        let mut bytes = vec![
            length as u8,
            (length >> 8) as u8,
            (length >> 16) as u8,
            0,
            expanded as u8,
            (expanded >> 8) as u8,
            (expanded >> 16) as u8,
        ];
        bytes.extend_from_slice(&compressed);
        bytes
    }

    #[test]
    fn permission_parsers_accept_exact_names_without_expanding_sequence_csv() {
        let expected = Algorithms::from_csv("zstd,zlib,zstd,uncompressed").unwrap();
        assert_eq!(
            expected,
            Algorithms::from_names(["uncompressed", "zlib", "zstd"]).unwrap()
        );
        assert_eq!(
            expected.names().collect::<Vec<_>>(),
            ["zlib", "zstd", "uncompressed"]
        );
        for names in [
            "",
            " ",
            "zstd,",
            ",zlib",
            "zstd,,zlib",
            "off",
            "none",
            "auto",
            "\u{a0}zstd",
        ] {
            assert!(Algorithms::from_csv(names).is_err());
        }
        assert!(Algorithms::from_names([]).is_err());
        assert!(Algorithms::from_names(["zlib,zstd"]).is_err());
    }

    #[test]
    fn single_algorithm_parsing_supports_incremental_union() {
        let empty = Algorithms::empty();
        assert!(empty.is_empty());
        assert_eq!(empty.names().count(), 0);
        assert!(Options::new(empty, 3).is_err());
        let zlib = Algorithms::parse_name("zlib").unwrap();
        let zstd = Algorithms::parse_name("zstd").unwrap();
        let raw = Algorithms::parse_name("uncompressed").unwrap();
        assert_eq!(zlib.union(empty).union(zlib), zlib);
        assert_eq!(
            zstd.union(raw).union(zlib).names().collect::<Vec<_>>(),
            ["zlib", "zstd", "uncompressed"]
        );
        for name in [
            "",
            " ",
            " zLiB\t",
            "ZsTD",
            "UNCOMPRESSED",
            "brotli",
            "zlib,zstd",
            "\u{a0}zstd",
        ] {
            assert!(Algorithms::parse_name(name).is_err());
        }
    }

    #[test]
    fn negotiation_follows_mysql_priority_and_explicit_raw_permission() {
        let both =
            CapabilityFlags::CLIENT_COMPRESS | CapabilityFlags::CLIENT_ZSTD_COMPRESSION_ALGORITHM;
        let configured = Options::new(Algorithms::from_csv("zstd,zlib").unwrap(), 10).unwrap();
        assert_eq!(
            configured.negotiate(both).unwrap(),
            Negotiated {
                capabilities: both,
                algorithm: Some(Algorithm::Zlib),
                zstd_level: 10
            }
        );
        assert_eq!(
            configured
                .negotiate(CapabilityFlags::CLIENT_ZSTD_COMPRESSION_ALGORITHM)
                .unwrap()
                .algorithm,
            Some(Algorithm::Zstd)
        );
        assert!(configured.negotiate(CapabilityFlags::empty()).is_err());
        assert_eq!(Options::default().negotiate(both).unwrap().algorithm, None);
        assert_eq!(
            Options::new(Algorithms::from_csv("zstd,uncompressed").unwrap(), 3)
                .unwrap()
                .negotiate(CapabilityFlags::CLIENT_COMPRESS)
                .unwrap()
                .algorithm,
            None
        );
        assert!(Options::new(Algorithms::UNCOMPRESSED, 0).is_err());
        assert!(Options::new(Algorithms::UNCOMPRESSED, 23).is_err());
    }

    #[test]
    fn both_algorithms_roundtrip_fragmented_messages_with_independent_sequences() {
        for algorithm in [Algorithm::Zlib, Algorithm::Zstd] {
            let scope = scope();
            let baseline = scope.used();
            let input = vec![0x5a; 1_000_000];
            let mut wire = Vec::new();
            let mut sender = Codec::new(algorithm, 3).unwrap();
            assert_eq!(
                sender.snapshot().algorithms().names().collect::<Vec<_>>(),
                [algorithm.name()]
            );
            assert_eq!(sender.snapshot().zstd_level(), 3);
            sender.start_command().unwrap();
            let mut ordinary = Sequence::default();
            send(&mut sender, &input, &mut wire, &mut ordinary, &scope);
            assert_eq!(
                scope.used(),
                baseline,
                "outbound work buffers must release at send completion"
            );
            assert_eq!(ordinary.next(), sender.sequence);
            assert!(sender.sequence > 1);
            let mut receiver = Codec::new(algorithm, 3).unwrap();
            let mut ordinary = Sequence::default();
            assert_eq!(
                receive(&mut receiver, &mut Cursor::new(wire), &mut ordinary, &scope).unwrap(),
                input
            );
            assert_eq!(ordinary.next(), 1);
            assert_eq!(receiver.sequence, sender.sequence);
            receiver.start_command().unwrap();
            assert_eq!(scope.used(), baseline);
        }
    }

    #[test]
    fn one_compressed_frame_can_hold_several_logical_messages() {
        for algorithm in [Algorithm::Zlib, Algorithm::Zstd] {
            let scope = scope();
            let mut plain = Vec::new();
            let mut sequence = Sequence::default();
            for input in [vec![b'a'; 2000], vec![b'b'; 3000]] {
                framing::write_message(&mut plain, &input, &mut sequence, 4096).unwrap();
            }
            let mut wire = Cursor::new(frame(algorithm, &plain));
            let mut codec = Codec::new(algorithm, 3).unwrap();
            let mut sequence = Sequence::default();
            assert_eq!(
                receive(&mut codec, &mut wire, &mut sequence, &scope).unwrap(),
                vec![b'a'; 2000]
            );
            assert_eq!(
                receive(&mut codec, &mut wire, &mut sequence, &scope).unwrap(),
                vec![b'b'; 3000]
            );
            codec.start_command().unwrap();
        }
    }

    #[test]
    fn command_end_requires_a_verified_frame_boundary_without_reading_extra_bytes() {
        let mut state = 0x1234_5678_u32;
        let extra: Vec<u8> = (0..100_000)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                state as u8
            })
            .collect();
        for algorithm in [Algorithm::Zlib, Algorithm::Zstd] {
            for corrupt_checksum in [false, true] {
                if algorithm == Algorithm::Zstd && corrupt_checksum {
                    continue; // The selected encoder does not emit a checksum.
                }
                let scope = scope();
                let mut plain = Vec::new();
                let mut sequence = Sequence::default();
                framing::write_message(&mut plain, &[0, 0, 0, 2, 0, 0, 0], &mut sequence, 4096)
                    .unwrap();
                framing::write_message(&mut plain, &extra, &mut sequence, 128 * 1024).unwrap();
                let mut wire = frame(algorithm, &plain);
                assert!(wire.len() > 16 * 1024);
                if corrupt_checksum {
                    *wire.last_mut().unwrap() ^= 1;
                }
                let mut wire = Cursor::new(wire);
                let mut codec = Codec::new(algorithm, 3).unwrap();
                let mut sequence = Sequence::default();
                assert_eq!(
                    receive(&mut codec, &mut wire, &mut sequence, &scope)
                        .unwrap()
                        .as_slice(),
                    [0, 0, 0, 2, 0, 0, 0]
                );
                let before = (wire.position(), sequence.next(), codec.sequence);
                assert!(codec.finish_response().is_err());
                assert_eq!(before, (wire.position(), sequence.next(), codec.sequence));
                assert!(codec.start_command().is_err());
            }
            let scope = scope();
            let mut plain = Vec::new();
            framing::write_message(&mut plain, b"complete", &mut Sequence::default(), 4096)
                .unwrap();
            let mut codec = Codec::new(algorithm, 3).unwrap();
            let mut sequence = Sequence::default();
            receive(
                &mut codec,
                &mut Cursor::new(frame(algorithm, &plain)),
                &mut sequence,
                &scope,
            )
            .unwrap();
            let before = (sequence.next(), codec.sequence);
            codec.finish_response().unwrap();
            assert_eq!(before, (sequence.next(), codec.sequence));
            codec.start_command().unwrap();
        }
    }

    #[test]
    fn compressed_and_ordinary_sequences_wrap_separately() {
        let scope = scope();
        let mut sender = Codec::new(Algorithm::Zlib, 3).unwrap();
        sender.sequence = 255;
        let mut sequence = Sequence::new(254);
        let mut wire = Vec::new();
        for input in [b"one", b"two", b"end"] {
            send(&mut sender, input, &mut wire, &mut sequence, &scope);
        }
        assert_eq!((sender.sequence, sequence.next()), (2, 2));
        let mut receiver = Codec::new(Algorithm::Zlib, 3).unwrap();
        receiver.sequence = 255;
        let mut sequence = Sequence::new(254);
        let mut wire = Cursor::new(wire);
        for expected in [b"one", b"two", b"end"] {
            assert_eq!(
                receive(&mut receiver, &mut wire, &mut sequence, &scope)
                    .unwrap()
                    .as_slice(),
                expected
            );
        }
        assert_eq!((receiver.sequence, sequence.next()), (2, 2));
    }

    #[test]
    fn malformed_lengths_sequences_checksums_and_trailing_bytes_never_publish_a_message() {
        for algorithm in [Algorithm::Zlib, Algorithm::Zstd] {
            let scope = scope();
            let mut plain = Vec::new();
            framing::write_message(&mut plain, &vec![b'a'; 512], &mut Sequence::default(), 4096)
                .unwrap();
            let wire = frame(algorithm, &plain);
            let mut wrong_sequence = wire.clone();
            wrong_sequence[3] = 7;
            let mut too_short = wire.clone();
            too_short[4] -= 1;
            let mut too_long = wire.clone();
            too_long[4] += 1;
            let mut trailing = wire.clone();
            trailing[0] += 1;
            trailing.push(0);
            let mut invalid = wire.clone();
            invalid[7] ^= 0xff;
            for bytes in [
                wrong_sequence,
                too_short,
                too_long,
                trailing,
                invalid,
                vec![0, 0, 0, 0, 1, 0, 0],
            ] {
                assert!(
                    receive(
                        &mut Codec::new(algorithm, 3).unwrap(),
                        &mut Cursor::new(bytes),
                        &mut Sequence::default(),
                        &scope
                    )
                    .is_err()
                );
            }
            if algorithm == Algorithm::Zlib {
                let mut checksum = wire;
                *checksum.last_mut().unwrap() ^= 1;
                assert!(
                    receive(
                        &mut Codec::new(algorithm, 3).unwrap(),
                        &mut Cursor::new(checksum),
                        &mut Sequence::default(),
                        &scope
                    )
                    .is_err()
                );
            }
        }
    }

    #[test]
    fn first_compressed_frame_quota_failure_leaves_command_unsent_and_synchronized() {
        for algorithm in [Algorithm::Zlib, Algorithm::Zstd] {
            let scope = tight_write_scope();
            let initial_used = scope.used();
            let input = [b'a'; 300];
            let mut codec = Codec::new(algorithm, 3).unwrap();
            codec.start_command().unwrap();
            let mut sequence = Sequence::new(17);
            let mut message = MessageWriter::new(input.len(), input.len()).unwrap();
            let mut target = CountingWriter::default();
            assert!(matches!(
                codec.write_message_step(&mut message, &input, &mut target, &mut sequence, &scope),
                Err(WireError::Memory(_))
            ));
            assert!(
                message.is_complete(),
                "the ordinary bytes fit in plain staging"
            );
            assert_eq!(target.calls, 0);
            assert_eq!(sequence.next(), 17);
            assert_eq!(scope.used(), initial_used);
            assert!(codec.discarded_unsent_command());
            codec.finish_response().unwrap();

            codec.start_command().unwrap();
            sequence = Sequence::default();
            assert!(!codec.discarded_unsent_command());
            let next = [b'b'; 64];
            send(&mut codec, &next, &mut target, &mut sequence, &scope);
            assert!(target.calls > 0);
            let read_scope = self::scope();
            let mut input = target.bytes.as_slice();
            let mut peer = Codec::new(algorithm, 3).unwrap();
            assert_eq!(
                receive(&mut peer, &mut input, &mut Sequence::default(), &read_scope)
                    .unwrap()
                    .as_slice(),
                next
            );
            assert!(input.is_empty());
        }
    }

    #[test]
    fn compression_staging_failure_after_a_downstream_write_invalidates_command() {
        for algorithm in [Algorithm::Zlib, Algorithm::Zstd] {
            let scope = tight_write_scope();
            let mut codec = Codec::new(algorithm, 3).unwrap();
            codec.start_command().unwrap();
            let mut sequence = Sequence::default();
            let mut target = CountingWriter::default();
            send(&mut codec, &[b'a'; 64], &mut target, &mut sequence, &scope);
            let first_writes = target.calls;
            assert!(first_writes > 0);
            let input = [b'b'; 300];
            let mut message = MessageWriter::new(input.len(), input.len()).unwrap();
            assert!(matches!(
                codec.write_message_step(&mut message, &input, &mut target, &mut sequence, &scope),
                Err(WireError::Memory(_))
            ));
            assert_eq!(target.calls, first_writes);
            assert!(!codec.discarded_unsent_command());
            assert!(codec.start_command().is_err());
        }
    }

    #[test]
    fn native_encoding_oom_recovers_only_before_downstream_writes() {
        check_encoding_oom(WireError::Decode);
        check_encoding_oom(WireError::Io);
    }

    fn check_encoding_oom(wrap: fn(io::Error) -> WireError) {
        let scope = self::scope();
        let initial_used = scope.used();
        let input = [b'a'; 300];
        let mut codec = Codec::new(Algorithm::Zstd, 3).unwrap();
        codec.start_command().unwrap();
        codec.sequence = 23;
        let mut ordinary = Sequence::new(17);
        let mut message = MessageWriter::new(input.len(), input.len()).unwrap();
        let mut target = CountingWriter::default();
        let oom = || wrap(io::ErrorKind::OutOfMemory.into());
        let is_expected_oom = |error: &WireError| match (oom(), error) {
            (WireError::Decode(_), WireError::Decode(source))
            | (WireError::Io(_), WireError::Io(source)) => {
                source.kind() == io::ErrorKind::OutOfMemory
            }
            _ => false,
        };
        codec.outbound.fail_next_encoding(oom());
        assert!(matches!(
            codec.write_message_step(&mut message, &input, &mut target, &mut ordinary, &scope),
            Err(error) if is_expected_oom(&error)
        ));
        assert!(message.is_complete());
        assert_eq!(target.calls, 0);
        assert_eq!(codec.sequence, 23);
        assert_eq!(ordinary.next(), 17);
        assert_eq!(scope.used(), initial_used);
        assert!(codec.discarded_unsent_command());

        codec.start_command().unwrap();
        ordinary = Sequence::default();
        let next = [b'b'; 64];
        send(&mut codec, &next, &mut target, &mut ordinary, &scope);
        let mut peer = Codec::new(Algorithm::Zstd, 3).unwrap();
        let mut input = target.bytes.as_slice();
        assert_eq!(
            receive(&mut peer, &mut input, &mut Sequence::default(), &scope)
                .unwrap()
                .as_slice(),
            next
        );
        assert!(input.is_empty());

        let first_writes = target.calls;
        assert!(first_writes > 0);
        let mut message = MessageWriter::new(next.len(), next.len()).unwrap();
        codec.outbound.fail_next_encoding(oom());
        assert!(matches!(
            codec.write_message_step(&mut message, &next, &mut target, &mut ordinary, &scope),
            Err(error) if is_expected_oom(&error)
        ));
        assert_eq!(target.calls, first_writes);
        assert!(!codec.discarded_unsent_command());
        assert!(codec.start_command().is_err());
    }

    fn tight_write_scope() -> Arc<Scope> {
        let capacity = size_of::<Scope>() + 2 * size_of::<usize>() + 340;
        Scope::new(Pool::new(capacity), capacity).unwrap()
    }

    #[derive(Default)]
    struct CountingWriter {
        calls: usize,
        bytes: Vec<u8>,
    }

    impl Write for CountingWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.calls += 1;
            self.bytes.write(bytes)
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    struct Intermittent {
        cursor: Cursor<Vec<u8>>,
        blocked: bool,
    }
    impl Read for Intermittent {
        fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
            self.blocked = !self.blocked;
            if self.blocked {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            let length = bytes.len().min(1);
            self.cursor.read(&mut bytes[..length])
        }
    }
    impl Write for Intermittent {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            self.blocked = !self.blocked;
            if self.blocked {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            self.cursor.write(&bytes[..bytes.len().min(2)])
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn partial_headers_payloads_and_footer_waits_keep_owned_progress() {
        for algorithm in [Algorithm::Zlib, Algorithm::Zstd] {
            let scope = scope();
            let input = vec![b'a'; 512];
            let mut stream = Intermittent {
                cursor: Cursor::new(Vec::new()),
                blocked: false,
            };
            let mut sender = Codec::new(algorithm, 3).unwrap();
            send(
                &mut sender,
                &input,
                &mut stream,
                &mut Sequence::default(),
                &scope,
            );
            stream.cursor.set_position(0);
            let mut receiver = Codec::new(algorithm, 3).unwrap();
            let mut message = MessageReader::tracked(4096, &scope);
            let mut sequence = Sequence::default();
            let mut saw_footer_wait = false;
            let mut finished = false;
            for _ in 0..10_000 {
                match receiver
                    .read_message_step(&mut message, &mut stream, &mut sequence, &scope)
                    .unwrap()
                {
                    Progress::Ready(bytes) => {
                        assert_eq!(bytes, input);
                        finished = true;
                        break;
                    }
                    Progress::Pending | Progress::Yield => {
                        saw_footer_wait |= receiver.ready.is_some()
                    }
                }
            }
            assert!(finished);
            if algorithm == Algorithm::Zlib {
                assert!(
                    saw_footer_wait,
                    "zlib checksum must be validated before publishing the message"
                );
            }
            receiver.start_command().unwrap();
        }
    }

    #[test]
    fn new_command_rejects_unread_bytes_without_sending_or_resetting() {
        let scope = scope();
        let mut plain = Vec::new();
        let mut sequence = Sequence::default();
        framing::write_message(&mut plain, b"first", &mut sequence, 4096).unwrap();
        framing::write_message(&mut plain, b"extra", &mut sequence, 4096).unwrap();
        let mut codec = Codec::new(Algorithm::Zlib, 3).unwrap();
        receive(
            &mut codec,
            &mut Cursor::new(frame(Algorithm::Zlib, &plain)),
            &mut Sequence::default(),
            &scope,
        )
        .unwrap();
        assert!(codec.start_command().is_err());
        let mut wire = Vec::new();
        let mut message = MessageWriter::new(1, 1).unwrap();
        assert!(
            codec
                .write_message_step(
                    &mut message,
                    b"x",
                    &mut wire,
                    &mut Sequence::default(),
                    &scope
                )
                .is_err()
        );
        assert!(wire.is_empty());
    }

    #[test]
    fn configured_zstd_levels_keep_bounded_frames_and_report_workspace_separately() {
        for level in 1..=22 {
            let scope = scope();
            let input = vec![b'a'; 64 * 1024];
            let mut codec = Codec::new(Algorithm::Zstd, level).unwrap();
            let before = codec.zstd_workspace_bytes().unwrap();
            assert_eq!(before, (0, 0));
            // A single-segment 64 KiB frame would hide a missing window cap.
            // Probe a larger source directly and inspect its window descriptor.
            let probe: Vec<u8> = (0..128 * 1024)
                .map(|i| ((i * 31) ^ (i / 101)) as u8)
                .collect();
            let mut encoded = vec![0; engine::Encoder::bound(probe.len())];
            let mut reference = zstd::zstd_safe::CCtx::try_create().unwrap();
            use zstd::zstd_safe::CParameter;
            reference
                .set_parameter(CParameter::CompressionLevel(level.into()))
                .unwrap();
            reference.set_parameter(CParameter::WindowLog(16)).unwrap();
            let mut expected = vec![0; encoded.len()];
            let length = reference.compress2(&mut expected[..], &probe).unwrap();
            for _ in 0..2 {
                let size = codec.outbound.encoder.encode(&probe, &mut encoded).unwrap();
                assert_eq!(encoded[4] & 0x20, 0);
                assert_eq!(encoded[5], (16 - 10) << 3);
                assert_eq!(&encoded[..size], &expected[..length]);
                assert_eq!(codec.zstd_workspace_bytes(), Some((reference.sizeof(), 0)));
                warm_decoder(&mut codec, 24);
                codec.finish_response().unwrap();
                assert_eq!(codec.zstd_workspace_bytes(), Some((0, 0)));
            }
            let mut wire = Vec::new();
            send(
                &mut codec,
                &input,
                &mut wire,
                &mut Sequence::default(),
                &scope,
            );
            let mut receiver = Codec::new(Algorithm::Zstd, level).unwrap();
            assert!((1..=2 * 1024 * 1024).contains(&codec.zstd_workspace_bytes().unwrap().0));
            println!("level={level} probe_bytes={}", reference.sizeof());
            assert_eq!(
                receive(
                    &mut receiver,
                    &mut Cursor::new(wire),
                    &mut Sequence::default(),
                    &scope
                )
                .unwrap(),
                input
            );
            println!(
                "zstd level={level} fixed_output_block=65536 decoder_window_log_max=24 initial_contexts={before:?} encoder_current={} decoder_current={}",
                codec.zstd_workspace_bytes().unwrap().0,
                receiver.zstd_workspace_bytes().unwrap().1
            );
        }
    }

    // A complete Zstandard frame with an explicit window and a one-byte raw block.
    fn window_frame(log: u8) -> [u8; 10] {
        [0x28, 0xb5, 0x2f, 0xfd, 0, (log - 10) << 3, 9, 0, 0, b'x']
    }

    fn warm_decoder(codec: &mut Codec, log: u8) {
        let mut output = [0; 1];
        let decoded = codec
            .inbound
            .decoder
            .decode(&window_frame(log), &mut output)
            .unwrap();
        assert!(decoded.finished);
        assert_eq!(output, [b'x']);
    }

    #[test]
    fn idle_handoffs_release_large_native_workspaces() {
        use crate::session::shared::{Connection, connection_with_channel};
        use crate::transport::{channel::Channel, socket::Transport};
        let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let address = listener.local_addr().unwrap();
        let mut channel = Channel::new(Transport::tcp(address).unwrap(), false);
        channel.enable_compression(Algorithm::Zstd, 3).unwrap();
        let codec = channel.compression_for_test();
        warm_decoder(codec, 24);
        assert!(codec.zstd_workspace_bytes().unwrap().1 > 2 * 1024 * 1024);
        let owner = connection_with_channel(channel);
        let physical = owner
            .try_close_command()
            .unwrap()
            .take_physical()
            .unwrap()
            .unwrap();
        let fresh = Connection::from_physical(physical, 4096);
        let mut lease = fresh.try_command().unwrap();
        let codec = lease.session().unwrap().channel.compression_for_test();
        assert_eq!(codec.zstd_workspace_bytes(), Some((0, 0)));
        warm_decoder(codec, 24);
        codec.finish_response().unwrap();
        assert_eq!(codec.zstd_workspace_bytes(), Some((0, 0)));
        assert!(
            matches!(codec.inbound.decoder.decode(&window_frame(25), &mut [0]), Err(WireError::Decode(error)) if error.kind() == io::ErrorKind::InvalidData)
        );

        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let transport = Transport::tcp_async(address, None).await.unwrap();
                let mut channel = Channel::new(transport, false);
                channel.enable_compression(Algorithm::Zstd, 3).unwrap();
                warm_decoder(channel.compression_for_test(), 24);
                channel.detach_to_std().unwrap();
                assert_eq!(
                    channel.compression_for_test().zstd_workspace_bytes(),
                    Some((0, 0))
                );
                channel.reattach_tokio().unwrap();
                warm_decoder(channel.compression_for_test(), 24);
            });
    }

    #[test]
    fn independent_footer_trims_before_the_next_frame_of_an_ordinary_message() {
        struct Available<'a>(&'a [u8]);
        impl Read for Available<'_> {
            fn read(&mut self, target: &mut [u8]) -> io::Result<usize> {
                if self.0.is_empty() {
                    return Err(io::ErrorKind::WouldBlock.into());
                }
                self.0.read(target)
            }
        }

        for window in [None, Some(24)] {
            let mut encoder = zstd::stream::write::Encoder::new(Vec::new(), 3).unwrap();
            if let Some(log) = window {
                encoder.window_log(log).unwrap();
            }
            encoder.write_all(&[1, 32, 0, 0]).unwrap();
            encoder.flush().unwrap();
            let header_end = encoder.get_ref().len();
            let mut expected = vec![b'a'; 8192];
            encoder.write_all(&expected).unwrap();
            encoder.flush().unwrap();
            let footer_start = encoder.get_ref().len();
            let compressed = encoder.finish().unwrap();
            assert!(footer_start < compressed.len());
            expected.push(b'b');
            let mut wire = vec![u8::try_from(compressed.len()).unwrap(), 0, 0, 0, 4, 32, 0];
            wire.extend_from_slice(&compressed);
            let next_frame = wire.len();
            // The raw frame completes the first message and holds the entire second.
            wire.extend_from_slice(&[6, 0, 0, 1, 0, 0, 0, b'b', 1, 0, 0, 1, b'c']);

            for wait_for_next in [true, false] {
                let scope = scope();
                let mut codec = Codec::new(Algorithm::Zstd, 3).unwrap();
                let mut ordinary = Sequence::default();
                let mut message = MessageReader::tracked(8 * 1024 * 1024, &scope);
                let mut offset = 0;
                for end in [7 + header_end, 7 + footer_start, next_frame] {
                    if end == next_frame && !wait_for_next {
                        break;
                    }
                    let mut source = Available(&wire[offset..end]);
                    assert!(matches!(
                        codec
                            .read_message_step(&mut message, &mut source, &mut ordinary, &scope)
                            .unwrap(),
                        Progress::Pending
                    ));
                    assert!(source.0.is_empty());
                    offset = end;
                    assert_eq!(codec.sequence, 1);
                    if end == 7 + footer_start {
                        assert!(codec.zstd_workspace_bytes().unwrap().1 > 2 * 1024 * 1024);
                    } else if end == next_frame {
                        assert_eq!(codec.zstd_workspace_bytes(), Some((0, 0)));
                    }
                }
                let mut source = &wire[offset..];
                let Progress::Ready(first) = codec
                    .read_message_step(&mut message, &mut source, &mut ordinary, &scope)
                    .unwrap()
                else {
                    panic!("first message still pending with all frame bytes available");
                };
                assert_eq!(first, expected);
                assert_eq!((ordinary.next(), codec.sequence), (1, 2));
                assert_eq!(codec.zstd_workspace_bytes(), Some((0, 0)));
                assert_eq!(
                    receive(&mut codec, &mut source, &mut ordinary, &scope)
                        .unwrap()
                        .as_slice(),
                    b"c"
                );
                assert_eq!((ordinary.next(), codec.sequence), (2, 2));
                assert!(source.is_empty());
                codec.finish_response().unwrap();
            }
        }
    }

    #[test]
    fn large_window_survives_unread_input_and_is_reclaimed_at_frame_end() {
        let scope = scope();
        let mut codec = Codec::new(Algorithm::Zstd, 3).unwrap();
        // Two ordinary messages in one final raw block with a 16 MiB window.
        let wire = [
            19, 0, 0, 0, 10, 0, 0, 0x28, 0xb5, 0x2f, 0xfd, 0, 0x70, 81, 0, 0, 1, 0, 0, 0, b'a', 1,
            0, 0, 1, b'b',
        ];
        for _ in 0..2 {
            codec.start_command().unwrap();
            let mut source = wire.as_slice();
            let mut sequence = Sequence::default();
            assert_eq!(
                receive(&mut codec, &mut source, &mut sequence, &scope)
                    .unwrap()
                    .as_slice(),
                b"a"
            );
            let active = codec.zstd_workspace_bytes().unwrap();
            assert!(active.1 > 2 * 1024 * 1024);
            codec.trim_idle();
            assert_eq!(codec.zstd_workspace_bytes(), Some(active));
            assert_eq!(
                receive(&mut codec, &mut source, &mut sequence, &scope)
                    .unwrap()
                    .as_slice(),
                b"b"
            );
            assert_eq!(codec.zstd_workspace_bytes(), Some((0, 0)));
            assert!(source.is_empty());
        }
    }

    #[test]
    fn combined_workspace_waits_for_the_last_output_byte() {
        let mut codec = Codec::new(Algorithm::Zstd, 8).unwrap();
        warm_decoder(&mut codec, 20);
        let scope = scope();
        let input = vec![42; outbound::BLOCK - 4];
        let mut stream = Intermittent {
            cursor: Cursor::new(Vec::new()),
            blocked: false,
        };
        let mut writer = MessageWriter::new(input.len(), input.len()).unwrap();
        let mut sequence = Sequence::default();
        assert!(matches!(
            codec
                .write_message_step(&mut writer, &input, &mut stream, &mut sequence, &scope)
                .unwrap(),
            Progress::Pending
        ));
        let (encoder, decoder) = codec.zstd_workspace_bytes().unwrap();
        println!("combined {encoder} {decoder}");
        let limit = 2 * 1024 * 1024;
        assert!(encoder <= limit && decoder <= limit && encoder + decoder > limit);
        codec.trim_idle();
        assert_eq!(codec.zstd_workspace_bytes(), Some((encoder, decoder)));
        for _ in 0..100 {
            if matches!(
                codec
                    .write_message_step(&mut writer, &input, &mut stream, &mut sequence, &scope)
                    .unwrap(),
                Progress::Ready(())
            ) {
                break;
            }
        }
        assert_eq!(sequence.next(), 1);
        assert_eq!(codec.zstd_workspace_bytes(), Some((0, 0)));
        codec.start_command().unwrap();
        stream.cursor.set_position(0);
        assert_eq!(
            receive(
                &mut codec,
                &mut stream.cursor,
                &mut Sequence::default(),
                &scope
            )
            .unwrap(),
            input
        );
        let retained = codec.zstd_workspace_bytes().unwrap();
        assert!(retained.1 > 0 && retained.1 <= limit);
        codec.finish_response().unwrap();
        assert_eq!(codec.zstd_workspace_bytes(), Some(retained));
    }

    #[test]
    fn logical_receive_limit_is_enforced_on_decompressed_framing_header() {
        for algorithm in [Algorithm::Zlib, Algorithm::Zstd] {
            let scope = scope();
            let plain = b"\x09\0\0\0ninebytes";
            let mut codec = Codec::new(algorithm, 3).unwrap();
            let mut message = MessageReader::tracked(8, &scope);
            assert!(matches!(
                codec.read_message_step(
                    &mut message,
                    &mut Cursor::new(frame(algorithm, plain)),
                    &mut Sequence::default(),
                    &scope
                ),
                Err(WireError::Limit {
                    required: 9,
                    limit: 8
                })
            ));
        }
    }

    #[test]
    fn maximum_expanded_frame_streams_without_an_extra_full_expansion_buffer() {
        let length = framing::MAX_FRAME_PAYLOAD - 4;
        for algorithm in [Algorithm::Zlib, Algorithm::Zstd] {
            let scope = scope();
            let mut plain = Vec::new();
            framing::write_message(
                &mut plain,
                &vec![b'a'; length],
                &mut Sequence::default(),
                length,
            )
            .unwrap();
            assert_eq!(plain.len(), framing::MAX_FRAME_PAYLOAD);
            let mut source = Cursor::new(frame(algorithm, &plain));
            drop(plain);
            let mut codec = Codec::new(algorithm, 3).unwrap();
            let mut message = MessageReader::tracked(length, &scope);
            let mut sequence = Sequence::default();
            loop {
                if let Progress::Ready(bytes) = codec
                    .read_message_step(&mut message, &mut source, &mut sequence, &scope)
                    .unwrap()
                {
                    assert_eq!(bytes.len(), length);
                    assert!(bytes.iter().all(|byte| *byte == b'a'));
                    break;
                }
            }
            codec.start_command().unwrap();
        }
    }

    #[test]
    fn completed_compression_can_be_polled_again_while_tls_records_flush() {
        for algorithm in [Algorithm::Zlib, Algorithm::Zstd] {
            let scope = scope();
            let input = vec![b'a'; 100_000];
            let mut message = MessageWriter::new(input.len(), input.len()).unwrap();
            let mut codec = Codec::new(algorithm, 3).unwrap();
            let mut wire = Vec::new();
            let mut sequence = Sequence::default();
            loop {
                if matches!(
                    codec
                        .write_message_step(&mut message, &input, &mut wire, &mut sequence, &scope)
                        .unwrap(),
                    Progress::Ready(())
                ) {
                    break;
                }
            }
            let original = wire.clone();
            let finished_sequence = (sequence.next(), codec.sequence);
            for _ in 0..3 {
                assert!(matches!(
                    codec
                        .write_message_step(&mut message, &input, &mut wire, &mut sequence, &scope)
                        .unwrap(),
                    Progress::Ready(())
                ));
                assert_eq!(wire, original);
                assert_eq!((sequence.next(), codec.sequence), finished_sequence);
            }
        }
    }

    #[test]
    fn server_flush_rebases_only_to_the_verified_compressed_frame_id() {
        for valid in [false, true] {
            let scope = scope();
            let mut first = Vec::new();
            let mut sequence = Sequence::default();
            framing::write_message(&mut first, b"first", &mut sequence, 4096).unwrap();
            framing::write_message(&mut first, b"second", &mut sequence, 4096).unwrap();
            let mut second = Vec::new();
            framing::write_message(
                &mut second,
                b"after flush",
                &mut Sequence::new(if valid { 1 } else { 7 }),
                4096,
            )
            .unwrap();
            let mut wire = frame(Algorithm::Zlib, &first);
            let mut next = frame(Algorithm::Zlib, &second);
            next[3] = 1;
            wire.extend_from_slice(&next);
            let mut wire = Cursor::new(wire);
            let mut codec = Codec::new(Algorithm::Zlib, 3).unwrap();
            let mut sequence = Sequence::default();
            assert_eq!(
                receive(&mut codec, &mut wire, &mut sequence, &scope)
                    .unwrap()
                    .as_slice(),
                b"first"
            );
            assert_eq!(
                receive(&mut codec, &mut wire, &mut sequence, &scope)
                    .unwrap()
                    .as_slice(),
                b"second"
            );
            let received = receive(&mut codec, &mut wire, &mut sequence, &scope);
            if valid {
                assert_eq!(received.unwrap().as_slice(), b"after flush");
            } else {
                assert!(matches!(
                    received,
                    Err(WireError::Sequence {
                        expected: 2,
                        received: 7
                    })
                ));
            }
        }
    }
}
