//! Streaming decompression into the shared framing reader's charged target.

use super::Algorithm;
use super::engine::{Decoded, Decoder};
use super::outbound::STEP;
use crate::memory::{Buffer, Scope};
use crate::protocol::framing::{Progress, WireError};
use std::io::{self, Read};
use std::sync::Arc;

const INPUT: usize = 16 * 1024;

pub(super) struct Inbound {
    decoder: Decoder,
    header: [u8; 7],
    header_read: usize,
    active: bool,
    remaining: usize,
    expected: usize,
    expanded: usize,
    input: Buffer<u8>,
    input_scope: Option<Arc<Scope>>,
    position: usize,
}

impl Inbound {
    pub(super) fn new(algorithm: Algorithm) -> Result<Self, WireError> {
        Ok(Self {
            decoder: Decoder::new(algorithm)?,
            header: [0; 7],
            header_read: 0,
            active: false,
            remaining: 0,
            expected: 0,
            expanded: 0,
            input: Buffer::new(),
            input_scope: None,
            position: 0,
        })
    }

    pub(super) fn is_idle(&self) -> bool {
        !self.active && self.header_read == 0
    }

    pub(super) fn zstd_workspace_bytes(&self) -> Option<usize> {
        self.decoder.zstd_workspace_bytes()
    }

    pub(super) fn needs_footer(&self) -> bool {
        self.active && self.expected != 0 && self.expanded == self.expected
    }

    fn header<R: Read>(
        &mut self,
        source: &mut R,
        sequence: &mut u8,
        work: &mut usize,
    ) -> Result<Progress<()>, WireError> {
        while self.header_read < 7 {
            if *work >= STEP {
                return Ok(Progress::Yield);
            }
            let end = (self.header_read + STEP - *work).min(7);
            match source.read(&mut self.header[self.header_read..end]) {
                Ok(0) => return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into()),
                Ok(length) => {
                    self.header_read += length;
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
        if self.header[3] != *sequence {
            return Err(WireError::Sequence {
                expected: *sequence,
                received: self.header[3],
            });
        }
        *sequence = sequence.wrapping_add(1);
        self.remaining = size(&self.header[..3]);
        self.expected = size(&self.header[4..]);
        if self.expected != 0 && self.remaining == 0 {
            return Err(WireError::Malformed(
                "empty compressed body declares expanded bytes",
            ));
        }
        self.expanded = 0;
        self.position = 0;
        self.active = true;
        if self.expected != 0 {
            self.decoder.reset()?;
        }
        Ok(Progress::Ready(()))
    }

    fn fill<R: Read>(
        &mut self,
        source: &mut R,
        scope: &Arc<Scope>,
        work: &mut usize,
    ) -> Result<Progress<()>, WireError> {
        if self.position != self.input.len() {
            return Ok(Progress::Ready(()));
        }
        if self
            .input_scope
            .as_ref()
            .is_none_or(|current| !Arc::ptr_eq(current, scope))
        {
            self.input = Buffer::tracked(scope);
            self.input_scope = Some(Arc::clone(scope));
            self.position = 0;
        }
        if self.remaining == 0 {
            return Ok(Progress::Ready(()));
        }
        if *work >= STEP {
            return Ok(Progress::Yield);
        }
        self.input
            .resize(self.remaining.min(INPUT).min(STEP - *work), 0)?;
        self.position = 0;
        match source.read(self.input.as_mut_slice()) {
            Ok(0) => {
                self.input.clear();
                Err(io::Error::from(io::ErrorKind::UnexpectedEof).into())
            }
            Ok(length) => {
                self.input.truncate(length);
                self.remaining -= length;
                *work += length;
                Ok(Progress::Ready(()))
            }
            Err(error) => {
                self.input.clear();
                match error.kind() {
                    io::ErrorKind::WouldBlock => Ok(Progress::Pending),
                    io::ErrorKind::Interrupted => Ok(Progress::Yield),
                    _ => Err(error.into()),
                }
            }
        }
    }

    fn decoded(&mut self, decoded: &Decoded, work: &mut usize) -> Result<(), WireError> {
        self.position += decoded.consumed;
        self.expanded = self
            .expanded
            .checked_add(decoded.produced)
            .filter(|expanded| *expanded <= self.expected)
            .ok_or(WireError::Malformed(
                "compressed payload exceeds declared expanded length",
            ))?;
        *work = work.saturating_add(decoded.produced);
        if decoded.finished {
            if self.expanded != self.expected {
                return Err(WireError::Malformed(
                    "compressed payload has wrong expanded length",
                ));
            }
            if self.remaining != 0 || self.position != self.input.len() {
                return Err(WireError::Malformed("trailing compressed payload bytes"));
            }
            self.end_frame();
        }
        Ok(())
    }

    fn end_frame(&mut self) {
        self.active = false;
        self.header_read = 0;
        self.input = Buffer::new();
        self.input_scope = None;
        self.position = 0;
    }

    pub(super) fn finish_footer<R: Read>(
        &mut self,
        source: &mut R,
        scope: &Arc<Scope>,
        work: &mut usize,
    ) -> Result<Progress<()>, WireError> {
        while self.needs_footer() {
            if *work >= STEP {
                return Ok(Progress::Yield);
            }
            match self.fill(source, scope, work)? {
                Progress::Ready(()) => (),
                Progress::Pending => return Ok(Progress::Pending),
                Progress::Yield => return Ok(Progress::Yield),
            }
            let mut extra = [0; 1];
            let decoded = self
                .decoder
                .decode(&self.input[self.position..], &mut extra)?;
            self.decoded(&decoded, work)?;
            if decoded.consumed == 0 && decoded.produced == 0 && !decoded.finished {
                return Err(WireError::Malformed("truncated compressed payload footer"));
            }
        }
        Ok(Progress::Ready(()))
    }

    pub(super) fn read<R: Read>(
        &mut self,
        source: &mut R,
        sequence: &mut u8,
        target: &mut [u8],
        scope: &Arc<Scope>,
        work: &mut usize,
    ) -> Result<Progress<usize>, WireError> {
        if target.is_empty() {
            return Ok(Progress::Ready(0));
        }
        loop {
            if *work >= STEP {
                return Ok(Progress::Yield);
            }
            if !self.active {
                match self.header(source, sequence, work)? {
                    Progress::Ready(()) => (),
                    Progress::Pending => return Ok(Progress::Pending),
                    Progress::Yield => return Ok(Progress::Yield),
                }
            }
            if *work >= STEP {
                return Ok(Progress::Yield);
            }
            if self.expected == 0 {
                if self.remaining == 0 {
                    self.end_frame();
                    continue;
                }
                let length = target.len().min(self.remaining).min(STEP - *work);
                match source.read(&mut target[..length]) {
                    Ok(0) => return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into()),
                    Ok(length) => {
                        self.remaining -= length;
                        *work += length;
                        if self.remaining == 0 {
                            self.end_frame();
                        }
                        return Ok(Progress::Ready(length));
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
            if self.needs_footer() {
                match self.finish_footer(source, scope, work)? {
                    Progress::Ready(()) => continue,
                    Progress::Pending => return Ok(Progress::Pending),
                    Progress::Yield => return Ok(Progress::Yield),
                }
            }
            match self.fill(source, scope, work)? {
                Progress::Ready(()) => (),
                Progress::Pending => return Ok(Progress::Pending),
                Progress::Yield => return Ok(Progress::Yield),
            }
            let length = target
                .len()
                .min(self.expected - self.expanded)
                .min(STEP - *work);
            if length == 0 {
                return Ok(Progress::Yield);
            }
            let decoded = self
                .decoder
                .decode(&self.input[self.position..], &mut target[..length])?;
            self.decoded(&decoded, work)?;
            if decoded.produced != 0 {
                return Ok(Progress::Ready(decoded.produced));
            }
            if decoded.consumed == 0 && !decoded.finished {
                return Err(WireError::Malformed(
                    "compressed payload cannot make progress",
                ));
            }
        }
    }
}

fn size(bytes: &[u8]) -> usize {
    usize::from(bytes[0]) | usize::from(bytes[1]) << 8 | usize::from(bytes[2]) << 16
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::Pool;
    use flate2::{Compress, Compression, FlushCompress, Status};

    #[test]
    fn shared_frame_refills_under_the_next_result_scope() {
        let first = b"first result";
        let second = [b'x'; 4096];
        // Put two results in the same zlib frame, with a point at which the
        // first result is readable before the rest of that frame is loaded.
        let mut encoded = [0; 128];
        let mut encoder = Compress::new(Compression::fast(), true);
        encoder
            .compress(first, &mut encoded, FlushCompress::Sync)
            .unwrap();
        let prefix = encoder.total_out() as usize;
        assert_eq!(
            encoder
                .compress(&second, &mut encoded[prefix..], FlushCompress::Finish)
                .unwrap(),
            Status::StreamEnd
        );
        let length = encoder.total_out() as usize;
        assert!(length - prefix > prefix);
        let expanded = first.len() + second.len();
        let header = [
            length as u8,
            0,
            0,
            0,
            expanded as u8,
            (expanded >> 8) as u8,
            0,
        ];
        let mut source = header.as_slice().chain(&encoded[..length]);

        let pool = Pool::new(16 * 1024);
        let own = size_of::<Scope>() + 2 * size_of::<usize>();
        let first_scope = Scope::new(Arc::clone(&pool), own + prefix).unwrap();
        let second_scope = Scope::new(pool, own + 4096).unwrap();
        let mut inbound = Inbound::new(Algorithm::Zlib).unwrap();
        let mut sequence = 0;
        let mut first_output = [0; 12];
        let mut work = STEP - header.len() - prefix;
        assert!(matches!(
            inbound
                .read(
                    &mut source,
                    &mut sequence,
                    &mut first_output,
                    &first_scope,
                    &mut work
                )
                .unwrap(),
            Progress::Yield
        ));
        let mut work = 0;
        assert!(matches!(
            inbound
                .read(
                    &mut source,
                    &mut sequence,
                    &mut first_output,
                    &first_scope,
                    &mut work
                )
                .unwrap(),
            Progress::Ready(12)
        ));
        assert_eq!(&first_output, first);
        assert_eq!(first_scope.used(), own + prefix);

        let mut second_output = [0; 4096];
        assert!(matches!(
            inbound
                .read(
                    &mut source,
                    &mut sequence,
                    &mut second_output,
                    &second_scope,
                    &mut work
                )
                .unwrap(),
            Progress::Ready(4096)
        ));
        assert_eq!(second_output, second);
        assert_eq!(first_scope.used(), own);
        assert!(matches!(
            inbound
                .finish_footer(&mut source, &second_scope, &mut work)
                .unwrap(),
            Progress::Ready(())
        ));
        assert!(inbound.is_idle());
    }
}
