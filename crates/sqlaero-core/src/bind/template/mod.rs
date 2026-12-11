//! SQL lexical preparation with native ranges, not Python interpolation.

use super::writer;
use crate::charset::codec::Codec;
use crate::protocol::framing::WireError;
use std::ops::Range;

mod compiler;
mod context_guard;
mod position;
mod splice;
mod text;
mod utc_hints;

pub use compiler::Compiler;
pub use position::HintPositionCursor;
pub use splice::SpliceBoundary;
pub use text::{PrepareWriter, TextCursor, TextStep};

use super::batch::{Layout, Tokens};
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

enum Piece {
    Bytes(Range<usize>),
    Value(usize),
}

/// One encoded SQL template, shared by all rows under an unchanged context.
/// Fixed fragments borrow ranges of this same owned buffer; %% never triggers
/// a second scan, and there is no copied SQL string for each parameter.
pub struct Template {
    pub(crate) source: Vec<u8>,
    pieces: Vec<Piece>,
    slots: usize,
    pub(super) merge_tokens: Option<Tokens>,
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

    /// Resolve a hint's original Unicode position only when an actual aware
    /// value needs a diagnostic. Ordinary and non-aware values pay no prefix
    /// decoding or allocation merely because the SQL contains a fixed hint.
    ///
    /// # Errors
    /// Returns an invalid encoded-source failure using the caller's real codec.
    pub fn utc_override_character(
        &self,
        slot: usize,
        codec: Codec,
    ) -> Result<Option<usize>, WireError> {
        let Some(mut cursor) = self.utc_override_cursor(slot, codec) else {
            return Ok(None);
        };
        loop {
            if let Some(offset) = cursor.advance()? {
                return Ok(Some(offset));
            }
        }
    }

    /// Start bounded resolution of the time-zone hint for a parameter slot.
    /// Returns `None` for a slot without a hint or outside the template.
    /// The codec must match the one used to encode the template.
    #[must_use]
    pub fn utc_override_cursor(&self, slot: usize, codec: Codec) -> Option<HintPositionCursor<'_>> {
        self.utc_override(slot)
            .map(|offset| HintPositionCursor::new(&self.source, codec, offset))
    }

    /// Recognize one ordinary `LOAD DATA ... LOCAL INFILE` request using the
    /// retained lexical tokens. Call before `prepare_merge` consumes them.
    /// Missing or unsafe lexical metadata returns false; quoted/commented
    /// semicolons do not delimit a statement. This neither validates the rest
    /// of MySQL's LOAD grammar nor authorizes any local filesystem source.
    #[must_use]
    pub fn is_single_local_infile(&self) -> bool {
        let Some(tokens) = &self.merge_tokens else {
            return false;
        };
        let word = |index: usize, expected: &[u8]| {
            tokens.get(index).is_some_and(|token| {
                self.source
                    .get(token.start..token.end)
                    .is_some_and(|source| source.eq_ignore_ascii_case(expected))
            })
        };
        if !word(0, b"LOAD") || !word(1, b"DATA") {
            return false;
        }
        let local = if word(2, b"LOW_PRIORITY") || word(2, b"CONCURRENT") {
            3
        } else {
            2
        };
        word(local, b"LOCAL") && word(local + 1, b"INFILE") && tokens.has_single_statement()
    }

    /// Return the same encoded allocation after a read-only lexical check.
    #[must_use]
    pub fn into_source(self) -> Vec<u8> {
        self.source
    }

    /// Consume optional lexical metadata and recognize the approved repeated
    /// VALUES row. This preparation happens once, never once per input row.
    pub fn prepare_merge(&mut self) -> Option<Layout> {
        self.merge_tokens
            .take()
            .and_then(|tokens| super::batch::recognize(&tokens, &self.source))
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
