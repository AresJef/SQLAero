//! SQL lexical preparation with native ranges, not Python interpolation.

use super::writer;
use crate::charset::codec::Codec;
use crate::protocol::framing::WireError;
use std::{ops::Range, sync::Arc};

mod compiler;
mod context_guard;
mod position;
mod splice;
mod text;
mod utc_hints;

pub use compiler::Compiler;
pub(crate) use compiler::Observation;
pub use position::HintPositionCursor;
pub use splice::SpliceBoundary;
pub use text::{PrepareWriter, TextCursor, TextStep};

use super::batch::{MergeCursor, Tokens};
use utc_hints::UtcOverride;

pub(super) const WORK_BYTES: usize = 256 * 1024;

/// A positional-template failure, located in the original Unicode SQL source.
#[derive(Debug, thiserror::Error)]
pub enum TemplateError {
    /// Active named placeholders are outside the supported interface.
    #[error("named binding is not supported at SQL character {offset}")]
    Named {
        /// Zero-based original character of the unsupported directive.
        offset: usize,
    },
    /// A binding directive was found inside executable comment/hint code.
    #[error(
        "binding inside executable comments or optimizer hints is not supported at SQL character {offset}"
    )]
    CommentBinding {
        /// Zero-based original character of the prohibited directive.
        offset: usize,
    },
    /// Native MySQL markers are not part of the public binding interface.
    #[error("raw '?' binding is not supported at SQL character {offset}; use %s")]
    RawQuestion {
        /// Zero-based original Unicode character of the raw marker.
        offset: usize,
    },
    /// A preceding statement can change how later text values are parsed.
    #[error(
        "cannot safely bind the directive at SQL character {offset} after {setting} at SQL character {change_offset} may change the request context; execute the context change separately and wait for its response before binding another request"
    )]
    ContextChange {
        /// Zero-based original character of the later potential directive.
        offset: usize,
        /// Zero-based original character of the context-changing target.
        change_offset: usize,
        /// The lexical setting or opaque statement responsible for the barrier.
        setting: &'static str,
    },
    /// A dynamic SQL fragment cannot be embedded without changing its boundary.
    #[error("CustomEscape fragment at character {offset}: {reason}")]
    Fragment {
        /// Zero-based Unicode character within the converted fragment.
        offset: usize,
        /// The unsafe lexical boundary.
        reason: &'static str,
    },
    /// A native allocation or final request-bound failure.
    #[error(transparent)]
    Wire(#[from] WireError),
}

struct Piece {
    offset: u32,
    len: u32,
}

const _: () = assert!(size_of::<Piece>() == 8);

impl Piece {
    fn new(offset: usize, len: usize) -> Result<Self, WireError> {
        let limit = u32::MAX as usize;
        let required = offset.saturating_add(len);
        if offset > limit || len > limit - offset {
            return Err(WireError::Limit { required, limit });
        }
        Ok(Self {
            offset: offset as u32,
            len: len as u32,
        })
    }

    fn bytes(range: Range<usize>) -> Result<Self, WireError> {
        if range.is_empty() {
            return Err(WireError::Malformed("empty fixed SQL piece"));
        }
        Self::new(range.start, range.len())
    }

    fn view(&self) -> Fragment {
        let start = self.offset as usize;
        if self.len == 0 {
            Fragment::Value(start)
        } else {
            Fragment::Bytes(start..start + self.len as usize)
        }
    }
}

enum Source {
    Owned {
        bytes: Vec<u8>,
        merge_tokens: Option<Tokens>,
    },
    Shared(Arc<Vec<u8>>),
}

impl std::ops::Deref for Source {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        match self {
            Self::Owned { bytes, .. } => bytes,
            Self::Shared(bytes) => bytes,
        }
    }
}

enum Fragment {
    Bytes(Range<usize>),
    Value(usize),
}

/// One encoded SQL template, shared by all rows under an unchanged context.
/// Fixed fragments borrow ranges of this same owned buffer; %% never triggers
/// a second scan, and there is no copied SQL string for each parameter.
pub struct Template {
    source: Source,
    pieces: Vec<Piece>,
    slots: usize,
    local_infile: bool,
    utc_overrides: Vec<UtcOverride>,
    fragment_is_scalar: bool,
}

impl Template {
    /// Whether a validated fragment has no top-level value separator.
    pub fn fragment_is_scalar(&self) -> bool {
        self.fragment_is_scalar
    }

    /// Scan the explicit-args path. Text no-args execution bypasses this
    /// module; native no-args preparation uses its raw-marker guard mode.
    ///
    /// # Errors
    /// Returns unsupported active binding syntax or actual native allocation.
    pub fn compile(
        source: Vec<u8>,
        codec: Codec,
        no_backslash: bool,
        ansi_quotes: bool,
    ) -> Result<Self, TemplateError> {
        let mut compiler = Compiler::new(source, codec, no_backslash, ansi_quotes);
        loop {
            if let Some(template) = compiler.advance()? {
                return Ok(template);
            }
        }
    }

    /// Return the native adapter width required for each current row.
    #[must_use]
    #[inline]
    pub fn slots(&self) -> usize {
        self.slots
    }

    /// Whether the completed lexical scan found slot-specific UTC restrictions.
    #[must_use]
    #[inline]
    pub fn has_utc_overrides(&self) -> bool {
        !self.utc_overrides.is_empty()
    }

    /// Encoded byte offset of a SET_VAR hint whose effective statement time
    /// zone cannot be proven UTC for this slot. This independent fact applies
    /// to text, native PREPARE and prepared display alike; it does not assert
    /// that a possibly invalid or ignored hint actually changed the server.
    #[must_use]
    pub fn utc_override(&self, slot: usize) -> Option<usize> {
        if slot >= self.slots {
            return None;
        }
        let index = self
            .utc_overrides
            .partition_point(|entry| entry.slots.end <= slot);
        self.utc_overrides
            .get(index)
            .filter(|entry| entry.slots.contains(&slot))
            .map(|entry| entry.hint)
    }

    /// Start bounded resolution of the time-zone hint for a parameter slot.
    /// Returns `None` for a slot without a hint or outside the template.
    /// The codec must match the one used to encode the template.
    #[must_use]
    pub fn utc_override_cursor(&self, slot: usize, codec: Codec) -> Option<HintPositionCursor<'_>> {
        self.utc_override(slot)
            .map(|offset| HintPositionCursor::new(&self.source, codec, offset))
    }

    /// Whether the lexer found a single ordinary LOAD DATA LOCAL INFILE.
    /// Inspect before consuming lexical metadata with the merge cursor.
    /// This does not authorize access to a local filesystem source.
    #[must_use]
    pub fn is_single_local_infile(&self) -> bool {
        self.local_infile
    }

    /// Original encoded SQL for physical-session identity.
    #[must_use]
    pub fn source(&self) -> &[u8] {
        &self.source
    }

    /// Return the same encoded allocation after a read-only lexical check.
    #[must_use]
    pub fn into_source(self) -> Vec<u8> {
        match self.source {
            Source::Owned { bytes, .. } => bytes,
            Source::Shared(bytes) => Arc::unwrap_or_clone(bytes),
        }
    }

    pub(crate) fn freeze(&mut self, resident: Option<Arc<Vec<u8>>>) -> Arc<Vec<u8>> {
        let source = resident.unwrap_or_else(|| match &mut self.source {
            Source::Owned { bytes, .. } => Arc::new(std::mem::take(bytes)),
            Source::Shared(bytes) => Arc::clone(bytes),
        });
        self.source = Source::Shared(Arc::clone(&source));
        source
    }

    #[cfg(test)]
    pub(super) fn has_merge_tokens(&self) -> bool {
        matches!(
            self.source,
            Source::Owned {
                merge_tokens: Some(_),
                ..
            }
        )
    }

    #[cfg(test)]
    pub(crate) fn retained_storage(&self) -> (&Arc<Vec<u8>>, usize) {
        let Source::Shared(source) = &self.source else {
            panic!("unfrozen cache entry")
        };
        (
            source,
            8 * self.pieces.capacity() + size_of::<UtcOverride>() * self.utc_overrides.capacity(),
        )
    }

    pub(crate) fn heap_bytes(&self) -> usize {
        self.pieces.capacity() * size_of::<Piece>()
            + self.utc_overrides.capacity() * size_of::<UtcOverride>()
    }

    /// Consume the optional merge metadata once, even if the cursor is dropped.
    pub fn merge_cursor(&mut self) -> MergeCursor<'_> {
        self.local_infile = false;
        let tokens = match &mut self.source {
            Source::Owned { merge_tokens, .. } => merge_tokens.take(),
            Source::Shared(_) => None,
        };
        MergeCursor::new(tokens, &self.source)
    }

    /// Encoded source length used by range-based request assembly.
    #[must_use]
    #[inline]
    pub fn len(&self) -> usize {
        self.source.len()
    }

    /// Whether the encoded template is empty.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.source.is_empty()
    }
}

#[cfg(test)]
mod tests;
