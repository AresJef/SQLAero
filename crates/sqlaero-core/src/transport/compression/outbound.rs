//! Bounded compression and resumable writing of independent compressed frames.

use super::engine::Encoder;
use super::{Algorithm, SendScope};
use crate::memory::{Buffer, control_frame_buffer};
use crate::protocol::framing::{Progress, WireError};
use std::io::{self, Write};

pub(super) const BLOCK: usize = 64 * 1024;
pub(super) const STEP: usize = 256 * 1024;
const COMPRESSION_THRESHOLD: usize = 50;

#[cfg(test)]
thread_local! {
    pub(crate) static FAIL_NEXT_COMPRESSED_BODY_WRITE: std::cell::Cell<bool> =
        const { std::cell::Cell::new(false) };
}

pub(super) struct Outbound {
    pub(super) encoder: Encoder,
    plain: Buffer<u8>,
    encoded: Buffer<u8>,
    header: [u8; 7],
    header_sent: usize,
    body_sent: usize,
    encoded_body: bool,
    pending: bool,
    write_attempted: bool,
    #[cfg(test)]
    encoding_error: Option<WireError>,
}

impl Outbound {
    pub(super) fn new(algorithm: Algorithm, level: u8) -> Self {
        Self {
            encoder: Encoder::new(algorithm, level),
            plain: Buffer::new(),
            encoded: Buffer::new(),
            header: [0; 7],
            header_sent: 0,
            body_sent: 0,
            encoded_body: false,
            pending: false,
            write_attempted: false,
            #[cfg(test)]
            encoding_error: None,
        }
    }

    pub(super) fn is_idle(&self) -> bool {
        !self.pending && self.plain.is_empty()
    }

    pub(super) fn start_command(&mut self) {
        self.write_attempted = false;
    }

    pub(super) fn write_attempted(&self) -> bool {
        self.write_attempted
    }

    #[cfg(test)]
    pub(super) fn fail_next_encoding(&mut self, error: WireError) {
        self.encoding_error = Some(error);
    }

    pub(super) fn release(&mut self) {
        self.plain = Buffer::new();
        self.encoded = Buffer::new();
    }

    pub(super) fn stage_control_frame(&mut self, payload_length: usize) -> Result<(), WireError> {
        let length = payload_length.saturating_add(4);
        // Control commands fit one classic packet and never need encoded
        // output. Reserve its full header and payload before accepting bytes.
        if length >= COMPRESSION_THRESHOLD {
            return Err(WireError::Malformed("oversized compressed control frame"));
        }
        if self.plain.capacity() == 0 {
            self.plain = control_frame_buffer(length)?;
        }
        Ok(())
    }

    fn prepare(&mut self, sequence: u8, work: &mut usize) -> Result<(), WireError> {
        if self.plain.is_empty() || self.pending {
            return Ok(());
        }
        self.encoded_body = false;
        let mut length = self.plain.len();
        let mut expanded = 0;
        if length >= COMPRESSION_THRESHOLD {
            self.encoded.resize(Encoder::bound(length), 0)?;
            #[cfg(test)]
            if let Some(error) = self.encoding_error.take() {
                return Err(error);
            }
            let compressed = self
                .encoder
                .encode(&self.plain, self.encoded.as_mut_slice())?;
            if compressed < length {
                self.encoded.truncate(compressed);
                expanded = length;
                length = compressed;
                self.encoded_body = true;
            }
        }
        self.header = [
            length as u8,
            (length >> 8) as u8,
            (length >> 16) as u8,
            sequence,
            expanded as u8,
            (expanded >> 8) as u8,
            (expanded >> 16) as u8,
        ];
        self.header_sent = 0;
        self.body_sent = 0;
        self.pending = true;
        *work = work.saturating_add(self.plain.len());
        Ok(())
    }

    pub(super) fn flush<W: Write>(
        &mut self,
        target: &mut W,
        sequence: &mut u8,
        work: &mut usize,
    ) -> Result<Progress<()>, WireError> {
        if self.is_idle() {
            return Ok(Progress::Ready(()));
        }
        if *work >= STEP {
            return Ok(Progress::Yield);
        }
        self.prepare(*sequence, work)?;
        loop {
            if *work >= STEP {
                return Ok(Progress::Yield);
            }
            let body = if self.encoded_body {
                self.encoded.as_slice()
            } else {
                self.plain.as_slice()
            };
            let bytes = if self.header_sent < 7 {
                &self.header[self.header_sent..]
            } else {
                &body[self.body_sent..]
            };
            if bytes.is_empty() {
                *sequence = sequence.wrapping_add(1);
                self.pending = false;
                self.plain.clear();
                self.encoded.clear();
                return Ok(Progress::Ready(()));
            }
            let bytes = &bytes[..bytes.len().min(STEP - *work)];
            #[cfg(test)]
            if self.header_sent == 7 && FAIL_NEXT_COMPRESSED_BODY_WRITE.replace(false) {
                return Err(io::Error::from(io::ErrorKind::BrokenPipe).into());
            }
            self.write_attempted = true;
            match target.write(bytes) {
                Ok(0) => return Err(io::Error::from(io::ErrorKind::WriteZero).into()),
                Ok(length) => {
                    if self.header_sent < 7 {
                        self.header_sent += length;
                    } else {
                        self.body_sent += length;
                    }
                    *work += length;
                }
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    return Ok(Progress::Pending);
                }
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                    return Ok(Progress::Yield);
                }
                Err(error) => return Err(error.into()),
            }
        }
    }
}

impl<W: Write> super::Writer<'_, W> {
    pub(super) fn write_chunk(&mut self, input: &[u8]) -> Result<Progress<usize>, WireError> {
        if input.is_empty() {
            return Ok(Progress::Ready(0));
        }
        if *self.work >= STEP {
            return Ok(Progress::Yield);
        }
        if self.codec.outbound.pending || self.codec.outbound.plain.len() == BLOCK {
            match self
                .codec
                .outbound
                .flush(self.target, &mut self.codec.sequence, self.work)?
            {
                Progress::Ready(()) => self.codec.trim_idle(),
                Progress::Pending => return Ok(Progress::Pending),
                Progress::Yield => return Ok(Progress::Yield),
            }
        }
        let outbound = &mut self.codec.outbound;
        if outbound.plain.capacity() == 0 {
            let SendScope::Tracked(scope) = self.scope else {
                return Err(WireError::Malformed("missing compressed frame storage"));
            };
            outbound.plain = Buffer::tracked(scope);
            outbound.encoded = Buffer::tracked(scope);
        }
        let length = input
            .len()
            .min(BLOCK - outbound.plain.len())
            .min(STEP - *self.work);
        outbound.plain.extend_from_slice(&input[..length])?;
        *self.work += length;
        Ok(Progress::Ready(length))
    }
}
