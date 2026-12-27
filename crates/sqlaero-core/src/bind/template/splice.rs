use super::WireError;
use super::compiler::Lex;
use super::context_guard::ContextChange;

/// An offset in an assembled query that must remain lexically reachable.
#[derive(Clone, Copy)]
pub struct SpliceBoundary {
    /// Absolute byte offset in the request.
    pub offset: usize,
    /// Raw fragment edges additionally cannot create a new token with neighbors.
    pub fragment: bool,
}

pub(super) struct Splices {
    boundaries: Vec<SpliceBoundary>,
    ansi_quotes: bool,
    next: usize,
    word_digits: bool,
    word_exponent: bool,
    previous_exponent: Option<usize>,
}

pub(super) enum SpliceError {
    Fragment { byte: usize },
    Context { byte: usize, change: ContextChange },
}

pub(super) fn word_byte(byte: u8) -> bool {
    byte >= 128 || byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'$')
}

fn literal_introducer(word: &[u8], quote: u8) -> bool {
    match word {
        [b'b' | b'B' | b'n' | b'N' | b'x' | b'X'] => quote == b'\'',
        [b'_', charset @ ..] if charset.len() <= 32 => std::str::from_utf8(charset)
            .ok()
            .and_then(crate::charset::expression_charset)
            .is_some(),
        _ => false,
    }
}

impl Splices {
    pub(super) fn new(boundaries: Vec<SpliceBoundary>, ansi_quotes: bool) -> Self {
        Self {
            boundaries,
            ansi_quotes,
            next: 0,
            word_digits: false,
            word_exponent: false,
            previous_exponent: None,
        }
    }

    pub(super) fn start_word(&mut self, byte: u8) {
        self.word_digits = byte.is_ascii_digit();
        self.word_exponent = false;
    }

    pub(super) fn observe_word_byte(&mut self, byte: u8, position: usize) {
        if word_byte(byte) {
            self.word_exponent = self.word_digits && matches!(byte, b'e' | b'E');
            self.word_digits &= byte.is_ascii_digit();
        } else {
            self.previous_exponent = self.word_exponent.then_some(position);
        }
    }

    pub(super) fn finish(&self) -> Result<(), WireError> {
        if self.next != self.boundaries.len() {
            return Err(WireError::Malformed("SQL splice lies outside the request"));
        }
        Ok(())
    }

    /// A marker must be reached as ordinary code, never skipped by a token
    /// spanning both sides or swallowed by protected text. If a preceding
    /// statement changes the context, later bound bytes cannot be certified.
    pub(super) fn check(
        &mut self,
        source: &[u8],
        position: usize,
        state: Lex,
        special: bool,
        barrier: Option<ContextChange>,
    ) -> Result<bool, SpliceError> {
        if let Some(change) = barrier {
            if let Some(marker) = self.boundaries.get(self.next) {
                return Err(SpliceError::Context {
                    byte: marker.offset,
                    change,
                });
            }
            return Ok(true);
        }
        while let Some(marker) = self.boundaries.get(self.next) {
            if marker.offset > position {
                break;
            }
            if marker.offset < position
                || special
                || !matches!(state, Lex::Code | Lex::Word { .. })
                || (marker.fragment && self.joins_spliced_token(source, position, state))
            {
                return Err(SpliceError::Fragment {
                    byte: marker.offset,
                });
            }
            self.next += 1;
        }
        Ok(false)
    }

    /// Words advance one character at a time and multi-byte operators may
    /// advance as individual symbols. The exponent check tracks digits and
    /// an exponent introducer within one word (for example, `1e+2`). A dot
    /// ends that word, so `1.e+2` is outside that check, and `t.e + 2` never
    /// treats an identifier's `e` as an exponent.
    fn joins_spliced_token(&self, source: &[u8], position: usize, state: Lex) -> bool {
        let Some(&after) = source.get(position) else {
            return false;
        };
        if let Lex::Word { start } = state
            && (word_byte(after)
                || (after == b'.' && self.word_digits)
                || (matches!(after, b'+' | b'-')
                    && self.word_exponent
                    && source.get(position + 1).is_some_and(u8::is_ascii_digit))
                || ((after == b'\'' || (after == b'"' && !self.ansi_quotes))
                    && literal_introducer(&source[start..position], after)))
        {
            return true;
        }
        let before = source[position - 1];
        match (before, after) {
            (b'<', b'=' | b'>' | b'<')
            | (b'>', b'=' | b'>')
            | (b'!' | b':', b'=')
            | (b'-', b'>')
            | (b'&', b'&')
            | (b'|', b'|') => true,
            (b'=', b'>') => source.get(position.wrapping_sub(2)) == Some(&b'<'),
            (b'@', next) => word_byte(next) || matches!(next, b'@' | b'\'' | b'"' | b'`'),
            (b'.', next) => next.is_ascii_digit(),
            (b'+' | b'-', next) => {
                next.is_ascii_digit() && self.previous_exponent == Some(position - 1)
            }
            _ => false,
        }
    }
}
