//! Uncompressed MySQL logical messages, independent of the transport backend.

use crate::memory::{Buffer, MemoryError, Scope};
use std::collections::TryReserveError;
use std::io::{self, Read, Write};
use std::sync::Arc;

/// Maximum payload in one three-byte-length classic-protocol frame.
pub const MAX_FRAME_PAYLOAD: usize = 0x00ff_ffff;
/// Maximum logical payload permitted by MySQL's packet-size contract.
pub const MAX_MESSAGE_PAYLOAD: usize = 1 << 30;

/// A framing, resource or underlying I/O failure. Callers decide connection
/// invalidation from the actual send/receive boundary, not from its text.
#[derive(Debug, thiserror::Error)]
pub enum WireError {
    /// A native owner panicked while holding protected session state.
    #[error("native session state is poisoned")]
    Poisoned,
    /// The transport failed or ended before a complete message was read.
    #[error("MySQL transport I/O failed: {0}")]
    Io(#[from] io::Error),
    /// A frame did not continue the current command's shared sequence.
    #[error("MySQL packet sequence mismatch: expected {expected}, received {received}")]
    Sequence {
        /// Expected modulo-256 sequence number.
        expected: u8,
        /// Sequence number found in the frame header.
        received: u8,
    },
    /// A logical payload exceeded the configured or protocol limit.
    #[error("MySQL logical message requires {required} bytes, exceeding the {limit}-byte limit")]
    Limit {
        /// Observed or requested logical payload length, excluding frame headers.
        required: usize,
        /// Effective logical-message limit.
        limit: usize,
    },
    /// Native storage could not be reserved.
    #[error("cannot reserve MySQL message storage: {0}")]
    Allocation(#[from] TryReserveError),
    /// A result-owned message exhausted the actual native capacity budget.
    #[error(transparent)]
    Memory(MemoryError),
    /// Packet fields did not satisfy the negotiated protocol contract.
    #[error("invalid MySQL packet: {0}")]
    Malformed(&'static str),
    /// A selected public packet parser rejected the payload.
    #[error("invalid MySQL packet fields: {0}")]
    Decode(io::Error),
}
impl From<MemoryError> for WireError {
    fn from(error: MemoryError) -> Self {
        match error {
            MemoryError::Allocation(error) => Self::Allocation(error),
            error => Self::Memory(error),
        }
    }
}

impl From<sqlaero_transcode::buffer::CapacityError> for WireError {
    fn from(error: sqlaero_transcode::buffer::CapacityError) -> Self {
        match error {
            sqlaero_transcode::buffer::CapacityError::Limit { required, limit } => {
                Self::Limit { required, limit }
            }
            sqlaero_transcode::buffer::CapacityError::Allocation(error) => Self::Allocation(error),
        }
    }
}

/// The next shared sequence number in a handshake or command exchange.
#[derive(Debug, Clone, Copy, Default)]
pub struct Sequence(u8);

impl Sequence {
    /// Start an exchange with an explicit first sequence number.
    #[must_use]
    pub const fn new(next: u8) -> Self {
        Self(next)
    }

    /// Return the next expected or emitted frame number.
    #[must_use]
    pub const fn next(self) -> u8 {
        self.0
    }

    fn advance(&mut self) {
        self.0 = self.0.wrapping_add(1);
    }
}

/// Result of bounded nonblocking framing work. A yield permits the binding
/// boundary to check signals without a Python callback inside the native core.
#[derive(Debug)]
pub enum Progress<T> {
    /// The entire logical message was transferred.
    Ready(T),
    /// The socket needs an appropriate readiness event.
    Pending,
    /// The bounded work slice ended or an OS interruption requires a check.
    Yield,
}

const STEP_BYTES: usize = 256 * 1024;

/// Resumable message reception. Partial headers and bodies remain owned here
/// across readiness waits and interpreter signal checks.
#[derive(Debug)]
pub struct MessageReader {
    header: [u8; 4],
    header_read: usize,
    frame_remaining: usize,
    frame_length: usize,
    payload: Buffer<u8>,
    guard_reserve: Option<usize>,
    held_header: bool,
    limit: usize,
    complete: bool,
}

impl MessageReader {
    /// Prepare one logical message under a fixed receive limit.
    #[must_use]
    pub fn new(limit: usize) -> Self {
        Self {
            header: [0; 4],
            header_read: 0,
            frame_remaining: 0,
            frame_length: 0,
            payload: Buffer::new(),
            guard_reserve: None,
            held_header: false,
            limit: limit.min(MAX_MESSAGE_PAYLOAD),
            complete: false,
        }
    }

    /// Receive into the same result/connection quota as the collector. A
    /// complete message retains its charge until parsing/copying releases it.
    #[must_use]
    pub fn tracked(limit: usize, scope: &Arc<Scope>) -> Self {
        let mut reader = Self::new(limit);
        reader.payload = Buffer::tracked(scope);
        reader
    }

    #[cfg(test)]
    pub(crate) fn guard_header(&mut self, scope: &Arc<Scope>) {
        self.guard_result_header(scope, 0);
    }

    /// Let a result owner reclaim space before reading any body bytes.
    /// The tracked payload keeps the same scope alive for this message.
    pub(crate) fn guard_result_header(&mut self, scope: &Arc<Scope>, reserve: usize) {
        debug_assert!(
            self.payload
                .scope_ref()
                .is_some_and(|owner| std::ptr::eq(owner, scope.as_ref()))
        );
        self.guard_reserve = Some(reserve);
    }

    /// Stop guarding future reads without losing an already validated header.
    pub(crate) fn disarm_header_guard(&mut self) {
        self.guard_reserve = None;
    }

    pub(crate) fn held_length(&self) -> Option<usize> {
        self.held_header.then_some(self.frame_length)
    }

    pub(crate) fn resume_header(&mut self) {
        self.held_header = false;
        self.disarm_header_guard();
    }

    /// Borrow only an exact, complete, already funded ordinary frame.
    /// All other headers remain untouched for the resumable reader.
    pub(crate) fn reuse_cached<'a>(
        &self,
        cached: &'a [u8],
        sequence: &mut Sequence,
        body: &Buffer<u8>,
    ) -> Option<&'a [u8]> {
        let n = body.len();
        let reserve = self.guard_reserve?;
        if self.header_read != 0
            || self.frame_remaining != 0
            || self.complete
            || self.held_header
            || !self.payload.is_empty()
            || n == 0
            || n > 512
            || n > self.limit
            || body.capacity() != n
            || cached.len() < n + 4
            || !self.payload.scope_ref().is_some_and(|scope| {
                body.scope_ref()
                    .is_some_and(|owner| std::ptr::eq(owner, scope))
                    && scope.has_headroom(n.saturating_add(reserve))
            })
        {
            return None;
        }
        let header = (n as u32 | (u32::from(sequence.next()) << 24)).to_le_bytes();
        if cached[..4] != header {
            return None;
        }
        sequence.advance();
        Some(&cached[4..4 + n])
    }

    /// Consume available bytes without blocking internally. At most a bounded
    /// byte slice is processed before yielding. A completed reader is not reused.
    ///
    /// # Errors
    /// Returns a framing, allocation or transport error. The caller must not
    /// infer non-execution from an incomplete response.
    pub fn step<R: Read>(
        &mut self,
        reader: &mut R,
        sequence: &mut Sequence,
    ) -> Result<Progress<Buffer<u8>>, WireError> {
        if self.complete {
            return Err(WireError::Malformed("message reader already consumed"));
        }
        let mut transferred = 0;
        loop {
            if transferred >= STEP_BYTES {
                return Ok(Progress::Yield);
            }
            if self.header_read < 4 {
                let end = 4.min(self.header_read + STEP_BYTES - transferred);
                match reader.read(&mut self.header[self.header_read..end]) {
                    Ok(0) => return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into()),
                    Ok(length) => {
                        self.header_read += length;
                        transferred += length;
                    }
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        return Ok(Progress::Pending);
                    }
                    Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                        return Ok(Progress::Yield);
                    }
                    Err(error) => return Err(error.into()),
                }
                if self.header_read < 4 {
                    continue;
                }
                self.begin_frame(sequence)?;
            }
            if self.frame_remaining > 0 {
                // A validated first header can be held without losing a byte.
                // Never suspend for quota after reading any part of a body.
                if self.payload.is_empty()
                    && let Some(reserve) = self.guard_reserve
                    && let Some(scope) = self.payload.scope_ref()
                    && !scope.has_headroom(self.frame_length.saturating_add(reserve))
                {
                    self.held_header = true;
                    return Ok(Progress::Yield);
                }
                let length = self
                    .frame_remaining
                    .min(16 * 1024)
                    .min(STEP_BYTES - transferred);
                if length == 0 {
                    return Ok(Progress::Yield);
                }
                let start = self.payload.len();
                // A header alone is not evidence that any payload will arrive.
                let received = if start == 0 {
                    if length <= 64 {
                        self.read_first::<64, _>(reader, length)?
                    } else if length <= 512 {
                        self.read_first::<512, _>(reader, length)?
                    } else {
                        self.read_first::<8192, _>(reader, length)?
                    }
                } else {
                    self.payload.resize(start + length, 0)?;
                    reader.read(&mut self.payload.as_mut_slice()[start..])
                };
                match received {
                    Ok(0) => {
                        self.payload.truncate(start);
                        return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into());
                    }
                    Ok(length) => {
                        self.payload.truncate(start + length);
                        self.frame_remaining -= length;
                        transferred += length;
                    }
                    Err(error) => {
                        self.payload.truncate(start);
                        return match error.kind() {
                            io::ErrorKind::WouldBlock => Ok(Progress::Pending),
                            io::ErrorKind::Interrupted => Ok(Progress::Yield),
                            _ => Err(error.into()),
                        };
                    }
                }
                if self.frame_remaining > 0 {
                    continue;
                }
            }
            if self.frame_length < MAX_FRAME_PAYLOAD {
                self.complete = true;
                return Ok(Progress::Ready(std::mem::take(&mut self.payload)));
            }
            self.header_read = 0;
        }
    }

    fn read_first<const N: usize, R: Read>(
        &mut self,
        reader: &mut R,
        length: usize,
    ) -> Result<io::Result<usize>, WireError> {
        let mut first = [0_u8; N];
        let received = reader.read(&mut first[..length.min(N)]);
        if let Ok(n @ 1..) = received {
            self.payload.reserve_exact(self.frame_length)?;
            self.payload.extend_from_slice(&first[..n])?;
        }
        Ok(received)
    }

    #[inline]
    fn begin_frame(&mut self, sequence: &mut Sequence) -> Result<(), WireError> {
        if self.header[3] != sequence.0 {
            return Err(WireError::Sequence {
                expected: sequence.0,
                received: self.header[3],
            });
        }
        sequence.advance();
        self.frame_length = usize::from(self.header[0])
            | (usize::from(self.header[1]) << 8)
            | (usize::from(self.header[2]) << 16);
        let total = self
            .payload
            .len()
            .checked_add(self.frame_length)
            .ok_or(WireError::Limit {
                required: usize::MAX,
                limit: self.limit,
            })?;
        if total > self.limit {
            return Err(WireError::Limit {
                required: total,
                limit: self.limit,
            });
        }
        self.frame_remaining = self.frame_length;
        Ok(())
    }

    // The compression codec calls this only immediately after a strict
    // sequence error whose received ID equals its independently validated
    // compressed frame ID. MySQL net_flush can legally rebase that inner ID.
    // Keep and parse the same complete header; never read or discard it twice.
    pub(crate) fn accept_compressed_sequence(
        &mut self,
        sequence: &mut Sequence,
        received: u8,
    ) -> Result<(), WireError> {
        if self.complete
            || self.header_read != 4
            || self.header[3] != received
            || self.frame_remaining != 0
        {
            return Err(WireError::Malformed(
                "no complete compressed sequence header to accept",
            ));
        }
        *sequence = Sequence::new(received);
        self.begin_frame(sequence)
    }
}

/// Resumable framing state for an immutable native request. The caller keeps
/// the same payload alive throughout transfer; no self-referential borrow or
/// second copy of the request is needed.
#[derive(Debug)]
pub struct MessageWriter {
    length: usize,
    offset: usize,
    frame_start: usize,
    frame_end: usize,
    header: [u8; 4],
    header_sent: usize,
    complete: bool,
}

impl MessageWriter {
    /// Whether the byte writer accepted any frame bytes. With TLS this is
    /// conservative evidence of entered sending, not proof of server receipt.
    #[must_use]
    pub const fn has_started(&self) -> bool {
        self.header_sent != 0 || self.offset != 0 || self.complete
    }

    /// Return whether every frame has been accepted by the byte writer. A TLS
    /// channel separately flushes its encrypted records before reporting sent.
    #[must_use]
    pub const fn is_complete(&self) -> bool {
        self.complete
    }

    /// Validate the full logical length before any byte can be sent.
    ///
    /// # Errors
    /// Returns a size-limit failure, including the command byte when present.
    pub fn new(length: usize, limit: usize) -> Result<Self, WireError> {
        let limit = limit.min(MAX_MESSAGE_PAYLOAD);
        if length > limit {
            return Err(WireError::Limit {
                required: length,
                limit,
            });
        }
        Ok(Self {
            length,
            offset: 0,
            frame_start: 0,
            frame_end: length.min(MAX_FRAME_PAYLOAD),
            header: [0; 4],
            header_sent: 0,
            complete: false,
        })
    }

    /// Write a bounded slice of available request bytes without waiting.
    ///
    /// # Errors
    /// Returns an I/O failure or a changed-payload contract violation. Partial
    /// progress remains real even if the transfer subsequently fails.
    pub fn step<W: Write>(
        &mut self,
        writer: &mut W,
        payload: &[u8],
        sequence: &mut Sequence,
    ) -> Result<Progress<()>, WireError> {
        self.step_with(payload, sequence, |first, _| writer.write(first))
    }

    // A scalar writer consumes only the first slice. Plain sockets can accept
    // the following payload in the same call, without copying either slice.
    pub(crate) fn step_with(
        &mut self,
        payload: &[u8],
        sequence: &mut Sequence,
        mut write: impl FnMut(&[u8], &[u8]) -> io::Result<usize>,
    ) -> Result<Progress<()>, WireError> {
        if payload.len() != self.length {
            return Err(WireError::Malformed(
                "request length changed during transfer",
            ));
        }
        if self.complete {
            return Err(WireError::Malformed("message writer already consumed"));
        }
        let mut transferred = 0;
        loop {
            if transferred >= STEP_BYTES {
                return Ok(Progress::Yield);
            }
            if self.header_sent == 0 {
                let length = self.frame_end - self.frame_start;
                self.header = [
                    length as u8,
                    (length >> 8) as u8,
                    (length >> 16) as u8,
                    sequence.0,
                ];
            }
            let remaining = STEP_BYTES - transferred;
            let header_len = (4 - self.header_sent).min(remaining);
            let end = self.frame_end.min(self.offset + (remaining - header_len));
            let body = &payload[self.offset..end];
            let result = if header_len == 0 {
                write(body, &[])
            } else {
                write(
                    &self.header[self.header_sent..self.header_sent + header_len],
                    body,
                )
            };
            match result {
                Ok(0) => return Err(io::Error::from(io::ErrorKind::WriteZero).into()),
                Ok(length) => {
                    let header_written = length.min(header_len);
                    self.header_sent += header_written;
                    self.offset += length - header_written;
                    transferred += length;
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    return Ok(Progress::Pending);
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                    return Ok(Progress::Yield);
                }
                Err(error) => return Err(error.into()),
            }
            if self.header_sent < 4 || self.offset < self.frame_end {
                continue;
            }
            sequence.advance();
            if self.frame_end - self.frame_start < MAX_FRAME_PAYLOAD {
                self.complete = true;
                return Ok(Progress::Ready(()));
            }
            self.frame_start = self.offset;
            self.frame_end = self.length.min(self.offset + MAX_FRAME_PAYLOAD);
            self.header_sent = 0;
        }
    }
}

/// Read one complete logical message from a blocking reader.
///
/// Nonblocking production transports use [`MessageReader::step`] so a wait
/// never loses partial state. This convenience function never polls a socket.
///
/// # Errors
/// Returns an I/O, sequence, size-limit or allocation failure.
pub fn read_message<R: Read>(
    reader: &mut R,
    sequence: &mut Sequence,
    limit: usize,
) -> Result<Buffer<u8>, WireError> {
    let mut message = MessageReader::new(limit);
    loop {
        match message.step(reader, sequence)? {
            Progress::Ready(payload) => return Ok(payload),
            Progress::Yield => (),
            Progress::Pending => return Err(io::Error::from(io::ErrorKind::WouldBlock).into()),
        }
    }
}

/// Write one complete logical payload to a blocking writer.
///
/// # Errors
/// Returns a size-limit failure before writing, or an actual transport failure.
pub fn write_message<W: Write>(
    writer: &mut W,
    payload: &[u8],
    sequence: &mut Sequence,
    limit: usize,
) -> Result<(), WireError> {
    let mut message = MessageWriter::new(payload.len(), limit)?;
    loop {
        match message.step(writer, payload, sequence)? {
            Progress::Ready(()) => return Ok(()),
            Progress::Yield => (),
            Progress::Pending => return Err(io::Error::from(io::ErrorKind::WouldBlock).into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn first_read_thresholds_preserve_exact_capacity_and_release() {
        struct Partial {
            input: Cursor<Vec<u8>>,
            phase: usize,
        }
        impl Read for Partial {
            fn read(&mut self, dest: &mut [u8]) -> io::Result<usize> {
                self.phase += 1;
                match self.phase {
                    2 | 4 => Err(io::ErrorKind::WouldBlock.into()),
                    3 => self.input.read(&mut dest[..1]),
                    _ => self.input.read(dest),
                }
            }
        }
        for n in [
            1usize, 63, 64, 65, 127, 128, 129, 511, 512, 513, 8191, 8192, 8193, 32767, 32768, 32769,
        ] {
            let scope = Scope::new(crate::memory::Pool::new(65536), 65536).unwrap();
            let baseline = scope.used();
            let mut wire = Vec::new();
            write_message(&mut wire, &vec![7; n], &mut Sequence::default(), n).unwrap();
            let mut reader = MessageReader::tracked(n, &scope);
            reader.guard_header(&scope);
            let mut seq = Sequence::default();
            let mut header = &wire[..4];
            assert!(
                matches!(reader.step(&mut header,&mut seq), Err(WireError::Io(e)) if e.kind()==io::ErrorKind::UnexpectedEof)
            );
            assert_eq!(reader.payload.capacity(), 0);
            assert_eq!(scope.used(), baseline);
            let mut reader = MessageReader::tracked(n, &scope);
            reader.guard_header(&scope);
            let mut seq = Sequence::default();
            let mut partial = Partial {
                input: Cursor::new(wire),
                phase: 0,
            };
            assert!(matches!(
                reader.step(&mut partial, &mut seq),
                Ok(Progress::Pending)
            ));
            assert_eq!(scope.used(), baseline);
            assert_eq!(reader.payload.capacity(), 0);
            let mut ptr = None;
            loop {
                match reader.step(&mut partial, &mut seq).unwrap() {
                    Progress::Pending | Progress::Yield => {
                        assert_eq!(reader.payload.capacity(), n);
                        assert_eq!(scope.used(), baseline + n);
                        assert_eq!(
                            *ptr.get_or_insert(reader.payload.as_ptr()),
                            reader.payload.as_ptr()
                        );
                    }
                    Progress::Ready(payload) => {
                        if n > 1 {
                            assert_eq!(ptr, Some(payload.as_ptr()));
                        }
                        assert_eq!(payload.capacity(), n);
                        assert_eq!(payload.as_slice(), &vec![7; n]);
                        assert_eq!(seq.next(), 1);
                        break;
                    }
                }
            }
            assert_eq!(scope.used(), baseline);
        }
    }

    #[test]
    fn reuse_cached_rejects_mismatched_and_recycles_exact_short_frames() {
        let scope = Scope::new(crate::memory::Pool::new(65536), 65536).unwrap();
        let baseline = scope.used();
        for n in [1usize, 64, 512, 513] {
            let mut body = Buffer::tracked(&scope);
            body.reserve_exact(n).unwrap();
            body.extend_from_slice(&vec![5; n]).unwrap();
            let ptr = body.as_ptr();
            let mut wire = Vec::new();
            write_message(&mut wire, &vec![7; n], &mut Sequence::new(255), n).unwrap();
            let mut reader = MessageReader::tracked(n, &scope);
            let mut seq = Sequence::new(255);
            assert!(reader.reuse_cached(&wire, &mut seq, &body).is_none());
            reader.guard_header(&scope);
            let other = Scope::new(crate::memory::Pool::new(65536), 65536).unwrap();
            let mut alien = MessageReader::tracked(n, &other);
            alien.guard_header(&other);
            assert!(alien.reuse_cached(&wire, &mut seq, &body).is_none());
            let mut small = MessageReader::tracked(n - 1, &scope);
            small.guard_header(&scope);
            assert!(small.reuse_cached(&wire, &mut seq, &body).is_none());
            assert!(
                reader
                    .reuse_cached(&wire[..n + 3], &mut seq, &body)
                    .is_none()
            );
            for idx in [0, 1, 2, 3] {
                wire[idx] ^= 1;
                assert!(reader.reuse_cached(&wire, &mut seq, &body).is_none());
                wire[idx] ^= 1;
            }
            let pressure = scope.charge(65536 - scope.used()).unwrap();
            assert!(reader.reuse_cached(&wire, &mut seq, &body).is_none());
            drop(pressure);
            assert_eq!(seq.next(), 255);
            assert_eq!(body.as_slice(), &vec![5; n]);
            let frame = reader.reuse_cached(&wire, &mut seq, &body);
            assert_eq!(frame.is_some(), n <= 512);
            if let Some(frame) = frame {
                assert_eq!(frame.as_ptr(), wire[4..].as_ptr());
                assert_eq!(body.as_slice(), &vec![5; n]);
                body.as_mut_slice().copy_from_slice(frame);
            }
            assert_eq!(body.as_ptr(), ptr);
            assert_eq!(scope.used(), baseline + n);
            assert_eq!(seq.next(), if n <= 512 { 0 } else { 255 });
            assert_eq!(body.as_slice(), &vec![if n <= 512 { 7 } else { 5 }; n]);
            drop(body);
            assert_eq!(scope.used(), baseline);
        }
    }

    #[test]
    fn guarded_header_preserves_body_and_sequence_across_pressure() {
        let scope = Scope::new(crate::memory::Pool::new(65536), 65536).unwrap();
        for (truncated, spare) in [(false, 0), (true, 0), (false, 3), (true, 3)] {
            let held = scope.charge(65536 - scope.used() - spare).unwrap();
            let mut reader = MessageReader::tracked(65536, &scope);
            reader.guard_result_header(&scope, spare);
            let mut input = Cursor::new(if truncated {
                &b"\x03\0\0\x07a"[..]
            } else {
                &b"\x03\0\0\x07abc"[..]
            });
            let mut sequence = Sequence::new(7);
            assert!(matches!(
                reader.step(&mut input, &mut sequence),
                Ok(Progress::Yield)
            ));
            assert_eq!(reader.held_length(), Some(3));
            assert_eq!(input.position(), 4);
            assert_eq!(sequence.next(), 8);
            drop(held);
            reader.resume_header();
            let result = reader.step(&mut input, &mut sequence);
            if truncated {
                assert!(
                    matches!(result, Err(WireError::Io(error)) if error.kind() == io::ErrorKind::UnexpectedEof)
                );
            } else {
                assert!(matches!(result, Ok(Progress::Ready(body)) if body.as_slice() == b"abc"));
            }
            assert_eq!(sequence.next(), 8);
        }
    }

    #[test]
    fn empty_body_does_not_charge_a_declared_large_frame() {
        let scope = Scope::new(crate::memory::Pool::new(1024), 1024).unwrap();
        let baseline = scope.used();
        let mut reader = MessageReader::tracked(MAX_FRAME_PAYLOAD, &scope);
        let mut header = &[0xff, 0xff, 0xff, 0][..];
        assert!(matches!(reader.step(&mut header, &mut Sequence::default()),
            Err(WireError::Io(error)) if error.kind() == io::ErrorKind::UnexpectedEof));
        assert_eq!(scope.used(), baseline);
        assert_eq!(reader.payload.capacity(), 0);
    }

    #[test]
    fn fragmented_first_body_reserves_once_for_the_complete_frame() {
        let length = STEP_BYTES * 2 + 1;
        let scope = Scope::new(crate::memory::Pool::new(length + 128), length + 128).unwrap();
        let baseline = scope.used();
        let mut reader = MessageReader::tracked(length, &scope);
        let mut wire = Vec::new();
        write_message(
            &mut wire,
            &vec![7; length],
            &mut Sequence::default(),
            length,
        )
        .unwrap();
        let mut input = Cursor::new(wire);
        let mut sequence = Sequence::default();
        let mut allocation = None;
        loop {
            match reader.step(&mut input, &mut sequence).unwrap() {
                Progress::Yield => {
                    assert_eq!(scope.used(), baseline + length);
                    let current = reader.payload.as_ptr();
                    assert_eq!(*allocation.get_or_insert(current), current);
                }
                Progress::Ready(payload) => {
                    assert_eq!(allocation, Some(payload.as_ptr()));
                    assert_eq!(payload.capacity(), length);
                    assert_eq!(payload.len(), length);
                    assert!(payload.iter().all(|byte| *byte == 7));
                    break;
                }
                Progress::Pending => panic!("in-memory wire cannot block"),
            }
        }
        assert_eq!(scope.used(), baseline);
    }

    #[test]
    fn partial_plain_writes_resume_at_the_first_unsent_byte() {
        use io::ErrorKind::{BrokenPipe, Interrupted, WouldBlock};
        let payload = b"abc";
        let packet = b"\x03\0\0\xffabc";
        for sent in [2usize, 5] {
            for error in [WouldBlock, Interrupted, BrokenPipe] {
                let mut message = MessageWriter::new(3, 3).unwrap();
                let mut sequence = Sequence::new(255);
                let mut first = true;
                let check_remaining = |head: &[u8], body: &[u8]| {
                    if sent == 2 {
                        assert_eq!(head, &packet[2..4]);
                        assert_eq!(body, payload);
                    } else {
                        assert_eq!(head, b"bc");
                        assert!(body.is_empty());
                    }
                };
                let result = message.step_with(payload, &mut sequence, |head, body| {
                    if first {
                        first = false;
                        assert_eq!(head, &packet[..4]);
                        assert_eq!(body, payload);
                        return Ok(sent);
                    }
                    check_remaining(head, body);
                    Err(error.into())
                });
                match error {
                    WouldBlock => assert!(matches!(result, Ok(Progress::Pending))),
                    Interrupted => assert!(matches!(result, Ok(Progress::Yield))),
                    _ => assert!(matches!(result, Err(WireError::Io(e)) if e.kind() == error)),
                }
                assert!(message.has_started());
                assert_eq!(message.header_sent, sent.min(4));
                assert_eq!(message.offset, sent.saturating_sub(4));
                assert_eq!(sequence.next(), 255);
                if error != BrokenPipe {
                    let result = message.step_with(payload, &mut sequence, |head, body| {
                        check_remaining(head, body);
                        Ok(head.len() + body.len())
                    });
                    assert!(matches!(result, Ok(Progress::Ready(()))));
                    assert_eq!(sequence.next(), 0);
                }
            }
        }
    }

    #[test]
    fn zero_plain_write_does_not_start_the_message() {
        let mut message = MessageWriter::new(1, 1).unwrap();
        let mut sequence = Sequence::new(7);
        let result = message.step_with(b"x", &mut sequence, |head, body| {
            assert_eq!(head, &[1, 0, 0, 7]);
            assert_eq!(body, b"x");
            Ok(0)
        });
        assert!(matches!(result, Err(WireError::Io(e)) if e.kind() == io::ErrorKind::WriteZero));
        assert!(!message.has_started());
        assert_eq!(sequence.next(), 7);
    }

    #[test]
    fn plain_writes_bound_each_step_and_terminate_full_frames() {
        for length in [
            0,
            STEP_BYTES - 4,
            STEP_BYTES,
            MAX_FRAME_PAYLOAD,
            MAX_FRAME_PAYLOAD + 1,
        ] {
            let payload = vec![42; length];
            let mut message = MessageWriter::new(length, length).unwrap();
            let mut sequence = Sequence::new(255);
            let mut wire = Vec::new();
            while !message.is_complete() {
                let start = wire.len();
                let result = message
                    .step_with(&payload, &mut sequence, |first, second| {
                        assert!(!first.is_empty());
                        if wire.is_empty() {
                            assert_eq!(first.len(), 4);
                            assert_eq!(second.len(), length.min(STEP_BYTES - 4));
                        }
                        wire.extend_from_slice(first);
                        wire.extend_from_slice(second);
                        Ok(first.len() + second.len())
                    })
                    .unwrap();
                assert!(wire.len() - start <= STEP_BYTES);
                if matches!(result, Progress::Yield) {
                    assert_eq!(wire.len() - start, STEP_BYTES);
                }
            }
            let end = length.min(MAX_FRAME_PAYLOAD);
            assert_eq!(&wire[..3], &end.to_le_bytes()[..3]);
            assert_eq!(wire[3], 255);
            assert_eq!(&wire[4..4 + end], &payload[..end]);
            let tail = &wire[4 + end..];
            if length >= MAX_FRAME_PAYLOAD {
                assert_eq!(&tail[..4], &[(length - end) as u8, 0, 0, 0]);
                assert_eq!(&tail[4..], &payload[end..]);
                assert_eq!(sequence.next(), 1);
            } else {
                assert!(tail.is_empty());
                assert_eq!(sequence.next(), 0);
            }
        }
    }

    struct ShortIo {
        bytes: Cursor<Vec<u8>>,
    }
    impl Read for ShortIo {
        fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
            let length = output.len().min(3);
            self.bytes.read(&mut output[..length])
        }
    }
    impl Write for ShortIo {
        fn write(&mut self, input: &[u8]) -> io::Result<usize> {
            self.bytes.write(&input[..input.len().min(2)])
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn short_io_preserves_complete_payload_and_shared_sequence() {
        let mut stream = ShortIo {
            bytes: Cursor::new(Vec::new()),
        };
        let mut write_sequence = Sequence::new(9);
        write_message(&mut stream, b"\x03SELECT 1", &mut write_sequence, 64).unwrap();
        stream.bytes.set_position(0);
        let mut read_sequence = Sequence::new(9);
        assert_eq!(
            read_message(&mut stream, &mut read_sequence, 64)
                .unwrap()
                .as_slice(),
            b"\x03SELECT 1"
        );
        assert_eq!(read_sequence.next(), write_sequence.next());
    }

    #[test]
    fn exact_frame_boundary_emits_empty_terminator_and_wraps_sequence() {
        let input = vec![0xa5; MAX_FRAME_PAYLOAD];
        let mut bytes = Vec::new();
        let mut sequence = Sequence::new(255);
        write_message(&mut bytes, &input, &mut sequence, MAX_MESSAGE_PAYLOAD).unwrap();
        assert_eq!(&bytes[bytes.len() - 4..], &[0, 0, 0, 0]);
        assert_eq!(sequence.next(), 1);
        assert_eq!(
            read_message(
                &mut Cursor::new(bytes),
                &mut Sequence::new(255),
                input.len()
            )
            .unwrap(),
            input
        );
    }

    #[test]
    fn limits_reject_before_sending_or_reading_a_declared_body() {
        let mut bytes = Vec::new();
        assert!(matches!(
            write_message(&mut bytes, b"12345", &mut Sequence::default(), 4),
            Err(WireError::Limit { .. })
        ));
        assert!(bytes.is_empty());
        let mut declared = Cursor::new([9, 0, 0, 0]);
        assert!(matches!(
            read_message(&mut declared, &mut Sequence::default(), 8),
            Err(WireError::Limit {
                required: 9,
                limit: 8
            })
        ));
        assert_eq!(declared.position(), 4);
    }

    #[test]
    fn sequence_and_truncation_are_not_treated_as_valid_empty_messages() {
        assert!(matches!(
            read_message(&mut Cursor::new([0, 0, 0, 1]), &mut Sequence::default(), 64),
            Err(WireError::Sequence { .. })
        ));
        for bytes in [vec![1, 0], vec![2, 0, 0, 0, 1]] {
            assert!(matches!(
                read_message(&mut Cursor::new(bytes), &mut Sequence::default(), 64),
                Err(WireError::Io(_))
            ));
        }
    }

    #[test]
    fn pending_at_partial_headers_and_bodies_preserves_exact_progress() {
        struct Intermittent {
            bytes: Cursor<Vec<u8>>,
            block: bool,
        }
        impl Read for Intermittent {
            fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
                self.block = !self.block;
                if self.block {
                    return Err(io::ErrorKind::WouldBlock.into());
                }
                let end = output.len().min(1);
                self.bytes.read(&mut output[..end])
            }
        }
        impl Write for Intermittent {
            fn write(&mut self, input: &[u8]) -> io::Result<usize> {
                self.block = !self.block;
                if self.block {
                    return Err(io::ErrorKind::WouldBlock.into());
                }
                self.bytes.write(&input[..input.len().min(1)])
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let input = b"\x03SELECT 12345";
        let mut stream = Intermittent {
            bytes: Cursor::new(Vec::new()),
            block: false,
        };
        let mut send = MessageWriter::new(input.len(), 64).unwrap();
        let mut sequence = Sequence::new(255);
        assert!(!send.has_started());
        assert!(matches!(
            send.step(&mut stream, input, &mut sequence).unwrap(),
            Progress::Pending
        ));
        assert!(!send.has_started());
        for _ in 0..128 {
            if matches!(
                send.step(&mut stream, input, &mut sequence).unwrap(),
                Progress::Ready(())
            ) {
                break;
            }
        }
        assert!(send.has_started() && send.is_complete());
        assert_eq!(sequence.next(), 0);
        stream.bytes.set_position(0);
        let mut receive = MessageReader::new(64);
        let mut sequence = Sequence::new(255);
        let mut output = None;
        for _ in 0..128 {
            if let Progress::Ready(data) = receive.step(&mut stream, &mut sequence).unwrap() {
                output = Some(data);
                break;
            }
        }
        assert_eq!(output.as_deref(), Some(input.as_slice()));
        assert_eq!(sequence.next(), 0);
    }
}
