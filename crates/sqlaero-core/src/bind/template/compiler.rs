use super::context_guard::{ContextChange, ContextGuard, ContextStatement};
use super::position::PositionCursor;
use super::splice::{SpliceBoundary, SpliceError, Splices, word_byte};
use super::utc_hints::UtcHints;
use super::{Piece, Template, TemplateError, WORK_BYTES};
use crate::bind::{
    Context,
    batch::{self, Tokens},
};
use crate::charset::codec::Codec;
use crate::protocol::framing::WireError;

/// A bounded native lexical preparation job. It owns only source bytes and
/// fragment ranges; the host checks signals/deadlines between advance calls.
pub struct Compiler<S = Vec<u8>> {
    source: S,
    codec: Codec,
    no_backslash: bool,
    ansi_quotes: bool,
    pub(super) position: usize,
    copied: usize,
    slots: usize,
    pieces: Vec<Piece>,
    state: Lex,
    special: bool,
    finished: bool,
    diagnostic: Option<(PositionCursor, Diagnostic)>,
    tokens: Option<Tokens>,
    load: Option<LoadPrefix>,
    context: ContextGuard,
    special_version: bool,
    hint: bool,
    utc: UtcHints,
    mode: Mode,
}

#[derive(Default)]
struct Fragment {
    parentheses: usize,
    top_level_comma: bool,
}

/// Lexical policy and any state exclusive to one compiler entry point.
enum Mode {
    Observe {
        first: bool,
        outer_first: bool,
        dirty: bool,
    },
    Text,
    Batch,
    Prepared,
    PreparedDisplay,
    UnboundPrepared,
    Fragment(Fragment),
    Spliced(Splices),
    Local(LocalGate),
}

enum ScanError {
    Immediate(TemplateError),
    Located(usize, Diagnostic),
}

impl From<TemplateError> for ScanError {
    fn from(error: TemplateError) -> Self {
        Self::Immediate(error)
    }
}

impl From<WireError> for ScanError {
    fn from(error: WireError) -> Self {
        Self::Immediate(error.into())
    }
}

enum Diagnostic {
    Named,
    CommentBinding,
    RawQuestion,
    Context(ContextChange),
    ContextTarget {
        offset: usize,
        setting: &'static str,
    },
    Fragment(&'static str),
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LocalGate {
    Prefix,
    Load,
    Rejected,
}

/// Record the matched prefix and whether its terminal delimiter was seen.
/// Any further significant token after that delimiter cancels the match.
#[derive(Clone, Copy)]
enum LoadPrefix {
    Load,
    Data,
    Modifier,
    Local,
    Infile,
    Delimited,
}

impl LoadPrefix {
    fn observe(self, token: &[u8]) -> Option<Self> {
        match self {
            Self::Load if token.eq_ignore_ascii_case(b"DATA") => Some(Self::Data),
            Self::Data
                if token.eq_ignore_ascii_case(b"LOW_PRIORITY")
                    || token.eq_ignore_ascii_case(b"CONCURRENT") =>
            {
                Some(Self::Modifier)
            }
            Self::Data | Self::Modifier if token.eq_ignore_ascii_case(b"LOCAL") => {
                Some(Self::Local)
            }
            Self::Local if token.eq_ignore_ascii_case(b"INFILE") => Some(Self::Infile),
            Self::Infile if token == b";" => Some(Self::Delimited),
            Self::Infile => Some(Self::Infile),
            _ => None,
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Lex {
    Code,
    Quote {
        delimiter: u8,
        identifier: bool,
        start: usize,
    },
    Word {
        start: usize,
    },
    Line,
    Block,
    Named {
        start: usize,
    },
}
/// Minimal continuation for a request already encoded by its caller.
/// The request itself stays in the exchange across control boundaries.
pub(crate) struct Observation {
    position: usize,
    state: Lex,
    special: bool,
    special_version: bool,
    hint: bool,
    first: bool,
    outer_first: bool,
}

impl Default for Observation {
    fn default() -> Self {
        Self {
            position: 1,
            state: Lex::Code,
            special: false,
            special_version: false,
            hint: false,
            first: true,
            outer_first: false,
        }
    }
}

impl Observation {
    /// Scan one ordinary compiler window, preserving the exact opcode and bytes.
    pub(crate) fn advance(&mut self, request: &[u8], context: &Context) -> Option<bool> {
        let mut scan = Compiler::with_mode(
            request,
            context.codec,
            context.no_backslash_escapes,
            context.ansi_quotes,
            Mode::Observe {
                first: self.first,
                outer_first: self.outer_first,
                dirty: false,
            },
        );
        scan.position = self.position;
        scan.state = self.state;
        scan.special = self.special;
        scan.special_version = self.special_version;
        scan.hint = self.hint;
        let failed = scan.scan::<false, false>().is_err();
        let Mode::Observe {
            first,
            outer_first,
            dirty,
        } = scan.mode
        else {
            return Some(true);
        };
        if dirty || failed {
            return Some(true);
        }
        if scan.finished {
            return Some(false);
        }
        self.position = scan.position;
        self.state = scan.state;
        self.special = scan.special;
        self.special_version = scan.special_version;
        self.hint = scan.hint;
        self.first = first;
        self.outer_first = outer_first;
        None
    }
}
impl Compiler {
    /// Retain the one encoded source buffer; no copied template or value tree.
    #[must_use]
    #[inline]
    pub fn new(source: Vec<u8>, codec: Codec, no_backslash: bool, ansi_quotes: bool) -> Self {
        Self::with_mode(source, codec, no_backslash, ansi_quotes, Mode::Text)
    }

    /// Validate an independently embeddable fragment using the same lexer.
    /// Percent and question mark bytes remain exactly as supplied.
    #[must_use]
    pub fn for_fragment(source: Vec<u8>, context: &Context) -> Self {
        Self::with_mode(
            source,
            context.codec,
            context.no_backslash_escapes,
            context.ansi_quotes,
            Mode::Fragment(Fragment::default()),
        )
    }

    /// Verify already encoded COM_QUERY bytes around the supplied splice
    /// positions. This pass does not interpret any placeholder syntax.
    ///
    /// # Errors
    /// Returns a malformed request error if the command byte or bounds differ.
    pub fn for_spliced_query(
        request: Vec<u8>,
        boundaries: Vec<SpliceBoundary>,
        context: &Context,
    ) -> Result<Self, WireError> {
        if request.first() != Some(&3) || boundaries.iter().any(|marker| marker.offset == 0) {
            return Err(WireError::Malformed("invalid SQL splice boundaries"));
        }
        let mut compiler = Self::with_mode(
            request,
            context.codec,
            context.no_backslash_escapes,
            context.ansi_quotes,
            Mode::Spliced(Splices::new(boundaries, context.ansi_quotes)),
        );
        compiler.position = 1;
        Ok(compiler)
    }

    /// Enable compact token spans during the same bounded lexical pass.
    /// Ordinary single-row binding does not pay for this optional metadata.
    #[must_use]
    #[inline]
    pub fn for_batch(source: Vec<u8>, codec: Codec, no_backslash: bool, ansi_quotes: bool) -> Self {
        Self::with_mode(source, codec, no_backslash, ansi_quotes, Mode::Batch)
    }

    /// Inspect an already assembled COM_QUERY without activating binding or
    /// changing its bytes. A non-LOAD first keyword returns immediately without
    /// token/piece allocation or scanning the remaining SQL. Actual LOAD keeps
    /// bounded lexical checks. This read-only template is consumed with
    /// `is_single_local_infile` and `into_source`, never as a binding writer.
    /// A different/missing command prefix cannot authorize a LOCAL source.
    #[must_use]
    pub fn for_local_query(
        request: Vec<u8>,
        codec: Codec,
        no_backslash: bool,
        ansi_quotes: bool,
    ) -> Self {
        let valid = request.first() == Some(&0x03);
        let local = if valid {
            LocalGate::Prefix
        } else {
            LocalGate::Rejected
        };
        let mut compiler = Self::with_mode(
            request,
            codec,
            no_backslash,
            ansi_quotes,
            Mode::Local(local),
        );
        compiler.position = if valid { 1 } else { compiler.source.len() };
        compiler
    }

    /// Share the ordinary lexer while rejecting active raw native markers.
    /// Public positional directives remain %s and retain their exact ranges.
    #[must_use]
    pub fn for_prepared(
        source: Vec<u8>,
        codec: Codec,
        no_backslash: bool,
        ansi_quotes: bool,
    ) -> Self {
        Self::with_mode(source, codec, no_backslash, ansi_quotes, Mode::Prepared)
    }

    /// Build a readable text preview with native-marker validation and the
    /// same context barrier as ordinary text interpolation. Actual PREPARE
    /// leaves multiple-statement validity to the server instead.
    #[must_use]
    pub fn for_prepared_display(
        source: Vec<u8>,
        codec: Codec,
        no_backslash: bool,
        ansi_quotes: bool,
    ) -> Self {
        Self::with_mode(
            source,
            codec,
            no_backslash,
            ansi_quotes,
            Mode::PreparedDisplay,
        )
    }

    /// Guard native markers without activating the public binding language.
    /// Omitted arguments preserve all source bytes, including percent forms;
    /// only actual raw question marks outside protected text are rejected.
    #[must_use]
    pub fn for_unbound_prepared(
        source: Vec<u8>,
        codec: Codec,
        no_backslash: bool,
        ansi_quotes: bool,
    ) -> Self {
        Self::with_mode(
            source,
            codec,
            no_backslash,
            ansi_quotes,
            Mode::UnboundPrepared,
        )
    }

    /// Scan at most 256 KiB of source plus one complete encoded character.
    /// None yields to the host, including while resolving a diagnostic
    /// position. Some commits the finished immutable template.
    /// Unterminated quotes/comments do not create an extra SQL grammar check.
    ///
    /// # Errors
    /// Returns a prohibited active directive, consumed-job or allocation error.
    pub fn advance(&mut self) -> Result<Option<Template>, TemplateError> {
        let result = self.advance_inner();
        if result.is_err() {
            self.finished = true;
        }
        result
    }
    #[inline]
    fn advance_inner(&mut self) -> Result<Option<Template>, TemplateError> {
        if self.diagnostic.is_some() {
            return self.advance_diagnostic(WORK_BYTES);
        }
        let start = self.position;
        // The mode is fixed for ordinary text and spliced requests. Select
        // their lexical policy before entering the bounded scanner.
        let result = match self.mode {
            Mode::Text => self.scan::<false, true>(),
            Mode::Spliced(_) => self.scan::<true, false>(),
            _ => self.scan::<false, false>(),
        };
        match result {
            Ok(true) => Ok(Some(Template {
                source: super::Source::Owned {
                    bytes: std::mem::take(&mut self.source),
                    merge_tokens: self.tokens.take(),
                },
                pieces: std::mem::take(&mut self.pieces),
                slots: self.slots,
                utc_overrides: std::mem::take(&mut self.utc.ranges),
                fragment_is_scalar: !matches!(
                    &self.mode, Mode::Fragment(fragment) if fragment.top_level_comma
                ),
                local_infile: matches!(self.load, Some(LoadPrefix::Infile | LoadPrefix::Delimited)),
            })),
            Ok(false) => Ok(None),
            Err(ScanError::Immediate(error)) => Err(error),
            Err(ScanError::Located(byte, diagnostic)) => {
                self.diagnostic = Some((self.position_cursor(byte), diagnostic));
                self.advance_diagnostic(WORK_BYTES.saturating_sub(self.position - start))
            }
        }
    }

    fn position_cursor(&self, byte: usize) -> PositionCursor {
        let start = usize::from(matches!(self.mode, Mode::Spliced(_)));
        PositionCursor::new(start, byte)
    }

    #[cold]
    fn advance_diagnostic(&mut self, mut budget: usize) -> Result<Option<Template>, TemplateError> {
        while let Some((mut cursor, diagnostic)) = self.diagnostic.take() {
            let Some(offset) = cursor.advance(&self.source, self.codec, &mut budget)? else {
                self.diagnostic = Some((cursor, diagnostic));
                return Ok(None);
            };
            let error = match diagnostic {
                Diagnostic::Named => TemplateError::Named { offset },
                Diagnostic::CommentBinding => TemplateError::CommentBinding { offset },
                Diagnostic::RawQuestion => TemplateError::RawQuestion { offset },
                Diagnostic::Fragment(reason) => TemplateError::Fragment { offset, reason },
                Diagnostic::ContextTarget {
                    offset: directive,
                    setting,
                } => TemplateError::ContextChange {
                    offset: directive,
                    change_offset: offset,
                    setting,
                },
                Diagnostic::Context(change) => {
                    self.diagnostic = Some((
                        self.position_cursor(change.start),
                        Diagnostic::ContextTarget {
                            offset,
                            setting: change.setting,
                        },
                    ));
                    continue;
                }
            };
            return Err(error);
        }
        Ok(None)
    }
}
impl<S: std::ops::Deref<Target = [u8]>> Compiler<S> {
    #[inline]
    fn with_mode(
        source: S,
        codec: Codec,
        no_backslash: bool,
        ansi_quotes: bool,
        mode: Mode,
    ) -> Self {
        let context_enabled = matches!(
            mode,
            Mode::Text | Mode::Batch | Mode::PreparedDisplay | Mode::Spliced(_)
        );
        let tokens = matches!(mode, Mode::Batch).then(Tokens::default);
        Self {
            source,
            codec,
            no_backslash,
            ansi_quotes,
            position: 0,
            copied: 0,
            slots: 0,
            pieces: Vec::new(),
            state: Lex::Code,
            special: false,
            finished: false,
            diagnostic: None,
            tokens,
            load: None,
            context: ContextGuard::new(context_enabled),
            special_version: false,
            hint: false,
            utc: UtcHints::new(),
            mode,
        }
    }

    fn scan<const CHECK_SPLICES: bool, const TEXT_ONLY: bool>(
        &mut self,
    ) -> Result<bool, ScanError> {
        if self.finished {
            return Err(WireError::Malformed("template compiler already consumed").into());
        }
        let boundary = self
            .position
            .saturating_add(WORK_BYTES)
            .min(self.source.len());
        let raw_markers = !TEXT_ONLY
            && matches!(
                self.mode,
                Mode::Prepared | Mode::PreparedDisplay | Mode::UnboundPrepared
            );
        while self.position < boundary {
            if matches!(self.mode, Mode::Observe { dirty: true, .. }) {
                self.position = self.source.len();
                self.state = Lex::Code;
                break;
            }
            if CHECK_SPLICES && self.check_splice()? {
                break;
            }
            let position = self.position;
            let byte = self.source[position];
            if !TEXT_ONLY && byte == 0 && matches!(self.mode, Mode::Fragment(_)) {
                return self.fragment_error(position, "NUL in SQL source");
            }
            if let Some(change) = self.context.barrier {
                // The old lexer/codec can no longer prove which later bytes
                // are protected. Inspect the bounded suffix conservatively,
                // without rewriting it or guessing the new server context.
                if (raw_markers && byte == b'?')
                    || (byte == b'%'
                        && self
                            .source
                            .get(position + 1)
                            .is_some_and(|next| matches!(next, b's' | b'%' | b'(')))
                {
                    return Err(ScanError::Located(position, Diagnostic::Context(change)));
                }
                self.position += 1;
                continue;
            }
            // special_version only tracks the optional numeric prefix. The
            // executable block lasts until special clears. Skipping it and
            // executing it can disagree on nesting and protected delimiters.
            if self.special
                && !self.hint
                && let Mode::Observe { dirty, .. } = &mut self.mode
            {
                let pair = self.source.get(position..position + 2);
                if matches!(self.state, Lex::Block)
                    || pair == Some(b"/*")
                    || (matches!(self.state, Lex::Quote { .. } | Lex::Line) && pair == Some(b"*/"))
                {
                    *dirty = true;
                    continue;
                }
            }
            if self.special && self.source.get(position..position + 2) == Some(b"*/") {
                if let Lex::Word { start } = self.state
                    && matches!(self.mode, Mode::Observe { .. })
                {
                    self.word(start, position)?;
                }
                if self.hint {
                    self.utc.close_comment();
                }
                // A server skipping the executable block still expects the outer keyword.
                if let Mode::Observe {
                    first, outer_first, ..
                } = &mut self.mode
                {
                    *first |= std::mem::take(outer_first);
                }
                self.special = false;
                self.special_version = false;
                self.hint = false;
                self.state = Lex::Code;
                self.position += 2;
                continue;
            }
            match self.state {
                Lex::Quote {
                    delimiter,
                    identifier,
                    start,
                } => {
                    if byte >= 128 {
                        self.position += self.character(position);
                    } else if byte == delimiter {
                        if self.source.get(position + 1) == Some(&delimiter) {
                            self.position += 2;
                        } else {
                            self.position += 1;
                            self.token(if identifier { b'i' } else { b'x' }, start, self.position)?;
                            self.state = Lex::Code;
                        }
                    } else if byte == b'\\' && !identifier && !self.no_backslash && !self.hint {
                        self.position += 1;
                        if self.position < self.source.len()
                            && !(self.special
                                && self.source.get(self.position..self.position + 2) == Some(b"*/"))
                        {
                            // Keep an escaped opener visible to the observer too.
                            if self.special
                                && matches!(self.mode, Mode::Observe { .. })
                                && self.source.get(self.position..self.position + 2) == Some(b"/*")
                            {
                                continue;
                            }
                            if !TEXT_ONLY
                                && matches!(self.mode, Mode::Fragment(_))
                                && self.source[self.position] == 0
                            {
                                return self.fragment_error(self.position, "NUL in SQL source");
                            }
                            self.position += self.character(self.position);
                        }
                    } else {
                        self.position += 1;
                    }
                }
                Lex::Word { start } => {
                    if CHECK_SPLICES && let Mode::Spliced(splices) = &mut self.mode {
                        splices.observe_word_byte(byte, position);
                    }
                    if byte >= 128 {
                        self.position += self.character(position);
                    } else if word_byte(byte) {
                        self.position += 1;
                        // Splice checks need each byte. Other modes can stay
                        // inside the ASCII word up to this step's boundary.
                        if !CHECK_SPLICES {
                            while self.position < boundary {
                                let next = self.source[self.position];
                                if !next.is_ascii() || !word_byte(next) {
                                    break;
                                }
                                self.position += 1;
                            }
                        }
                    } else {
                        self.word(start, position)?;
                        self.state = Lex::Code;
                    }
                }
                Lex::Line => {
                    if byte == b'\n' {
                        self.state = Lex::Code;
                    }
                    self.position += 1;
                }
                Lex::Block => {
                    if self.source.get(position..position + 2) == Some(b"*/") {
                        self.state = Lex::Code;
                        self.position += 2;
                    } else {
                        self.position += 1;
                    }
                }
                Lex::Named { start } => {
                    if byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.') {
                        self.position += 1;
                    } else if position > start + 2
                        && self.source.get(position..position + 2) == Some(b")s")
                    {
                        let diagnostic = if self.special {
                            Diagnostic::CommentBinding
                        } else {
                            Diagnostic::Named
                        };
                        return Err(ScanError::Located(start, diagnostic));
                    } else {
                        self.state = Lex::Code;
                    }
                }
                Lex::Code => {
                    self.scan_code::<CHECK_SPLICES, TEXT_ONLY>(position, byte, raw_markers)?
                }
            }
        }
        if self.position < self.source.len() {
            return Ok(false);
        }
        self.finish()
    }

    #[inline]
    fn scan_code<const CHECK_SPLICES: bool, const TEXT_ONLY: bool>(
        &mut self,
        position: usize,
        byte: u8,
        raw_markers: bool,
    ) -> Result<(), ScanError> {
        if let Mode::Observe { dirty, .. } = &mut self.mode
            && !self.hint
        {
            if byte == b'@' && self.source.get(position + 1) == Some(&b'@') {
                self.position += 2;
                return Ok(());
            }
            if byte == b'@' || (byte == b':' && self.source.get(position + 1) == Some(&b'=')) {
                *dirty = true;
                self.position += 1;
                return Ok(());
            }
        }
        if (CHECK_SPLICES
            || matches!(self.mode, Mode::Observe { first: true, .. })
            || (!TEXT_ONLY
                && (self.tokens.is_some()
                    || self.load.is_some()
                    || matches!(self.mode, Mode::Local(LocalGate::Prefix))))
            || self.context.needs_words()
            || self.hint)
            && word_byte(byte)
        {
            if CHECK_SPLICES && let Mode::Spliced(splices) = &mut self.mode {
                splices.start_word(byte);
            }
            self.state = Lex::Word { start: position };
            self.position += if byte.is_ascii() {
                1
            } else {
                self.character(position)
            };
            return Ok(());
        }
        if byte >= 128 {
            self.position += self.character(position);
            return Ok(());
        }
        match byte {
            b'\'' | b'"' | b'`' => {
                if !TEXT_ONLY && matches!(self.mode, Mode::Local(LocalGate::Prefix)) {
                    self.reject_local();
                    return Ok(());
                }
                self.state = Lex::Quote {
                    delimiter: byte,
                    identifier: byte == b'`' || (byte == b'"' && self.ansi_quotes),
                    start: position,
                };
                self.position += 1;
            }
            b'#' => {
                self.state = Lex::Line;
                self.position += 1;
            }
            b'-' if self.source.get(position + 1) == Some(&b'-')
                && self
                    .source
                    .get(position + 2)
                    .is_some_and(|next| self.codec.comment_space(*next)) =>
            {
                self.state = Lex::Line;
                self.position += 2;
            }
            b'/' if self.source.get(position + 1) == Some(&b'*') => {
                if !self.special
                    && self
                        .source
                        .get(position + 2)
                        .is_some_and(|byte| matches!(byte, b'!' | b'+'))
                {
                    if !TEXT_ONLY && matches!(self.mode, Mode::Fragment(_)) {
                        return self.fragment_error(
                            position,
                            "executable comments and hints require a fixed template",
                        );
                    }
                    if !TEXT_ONLY && matches!(self.mode, Mode::Local(_)) {
                        self.reject_local();
                        return Ok(());
                    }
                    self.discard_metadata();
                    self.special = true;
                    self.special_version = self.source[position + 2] == b'!';
                    if self.special_version
                        && let Mode::Observe {
                            first, outer_first, ..
                        } = &mut self.mode
                    {
                        *outer_first = *first;
                        *first = true;
                    }
                    self.hint = self.source[position + 2] == b'+';
                    self.position += 3;
                } else {
                    self.state = Lex::Block;
                    self.position += 2;
                }
            }
            b'?' if raw_markers => {
                let diagnostic = if self.special {
                    Diagnostic::CommentBinding
                } else {
                    Diagnostic::RawQuestion
                };
                return Err(ScanError::Located(position, diagnostic));
            }
            b'%' => {
                if !TEXT_ONLY && matches!(self.mode, Mode::Local(LocalGate::Prefix)) {
                    self.reject_local();
                    return Ok(());
                }
                if !TEXT_ONLY
                    && !matches!(
                        self.mode,
                        Mode::Text | Mode::Batch | Mode::Prepared | Mode::PreparedDisplay
                    )
                {
                    self.position += 1;
                    return Ok(());
                }
                if self.source.get(position + 1) == Some(&b's') {
                    if self.special {
                        return Err(ScanError::Located(position, Diagnostic::CommentBinding));
                    }
                    self.edit(position, true)?;
                    self.token(b'?', position, position + 2)?;
                    self.position += 2;
                } else if self.source.get(position + 1) == Some(&b'%') {
                    if !self.special {
                        self.edit(position, false)?;
                    }
                    self.token(b'x', position, position + 2)?;
                    self.position += 2;
                } else if self.source.get(position + 1) == Some(&b'(') {
                    self.state = Lex::Named { start: position };
                    self.position += 2;
                } else {
                    self.token(byte, position, position + 1)?;
                    self.position += 1;
                }
            }
            _ => {
                if !TEXT_ONLY && let Mode::Fragment(fragment) = &mut self.mode {
                    match byte {
                        b';' => {
                            return self.fragment_error(position, "statement delimiter");
                        }
                        b'(' => fragment.parentheses += 1,
                        b')' if fragment.parentheses == 0 => {
                            return self.fragment_error(position, "unmatched closing parenthesis");
                        }
                        b')' => fragment.parentheses -= 1,
                        b',' if fragment.parentheses == 0 => fragment.top_level_comma = true,
                        _ => (),
                    }
                }
                if !byte.is_ascii_whitespace() {
                    if !TEXT_ONLY && matches!(self.mode, Mode::Local(LocalGate::Prefix)) {
                        self.reject_local();
                        return Ok(());
                    }
                    self.token(byte, position, position + 1)?;
                }
                self.position += 1;
            }
        }
        Ok(())
    }

    fn finish(&mut self) -> Result<bool, ScanError> {
        self.check_splice()?;
        if let Mode::Spliced(splices) = &self.mode {
            splices.finish()?;
        }
        if let Mode::Fragment(fragment) = &self.mode {
            if !matches!(self.state, Lex::Code | Lex::Word { .. }) {
                return self.fragment_error(self.position, "unfinished quote or comment");
            }
            if fragment.parentheses != 0 {
                return self.fragment_error(self.position, "unmatched opening parenthesis");
            }
        }
        if let Lex::Word { start } = self.state {
            self.word(start, self.position)?;
        } else if !matches!(self.state, Lex::Code | Lex::Line) {
            self.discard_metadata();
        }
        if self.special
            && !self.hint
            && let Mode::Observe { dirty, .. } = &mut self.mode
        {
            *dirty = true;
        }
        if self.copied < self.source.len()
            && !matches!(
                self.mode,
                Mode::Observe { .. }
                    | Mode::Local(_)
                    | Mode::Fragment(_)
                    | Mode::Spliced(_)
                    | Mode::UnboundPrepared
            )
        {
            self.pieces.try_reserve(1).map_err(WireError::from)?;
            self.pieces
                .push(Piece::bytes(self.copied..self.source.len())?);
        }
        if self.hint {
            self.utc.close_comment();
        }
        self.utc.finish_statement(self.slots)?;
        self.finished = true;
        Ok(true)
    }

    fn fragment_error<T>(&self, position: usize, reason: &'static str) -> Result<T, ScanError> {
        Err(ScanError::Located(position, Diagnostic::Fragment(reason)))
    }

    #[inline]
    fn check_splice(&mut self) -> Result<bool, ScanError> {
        let Mode::Spliced(splices) = &mut self.mode else {
            return Ok(false);
        };
        let finished = splices
            .check(
                &self.source,
                self.position,
                self.state,
                self.special,
                self.context.barrier,
            )
            .map_err(|error| match error {
                SpliceError::Fragment { byte } => ScanError::Located(
                    byte,
                    Diagnostic::Fragment("SQL token crosses a dynamic fragment boundary"),
                ),
                SpliceError::Context { byte, change } => {
                    ScanError::Located(byte, Diagnostic::Context(change))
                }
            })?;
        if finished {
            self.position = self.source.len();
        }
        Ok(finished)
    }

    #[inline]
    fn token(&mut self, symbol: u8, start: usize, end: usize) -> Result<(), WireError> {
        if let Mode::Observe { first, .. } = &mut self.mode {
            if !self.hint && symbol == b';' {
                *first = true
            }
            return Ok(());
        }
        // A completed ordinary statement prefix has no assignment target to
        // update. Keep delimiters, hints and optional token metadata on the
        // full path; only a token with no observable work can return here.
        if !self.hint
            && self.tokens.is_none()
            && self.load.is_none()
            && self.context.statement == ContextStatement::Other
            && symbol != b';'
            && self.context.barrier.is_none()
        {
            return Ok(());
        }
        self.observe_token(symbol, start, end)
    }

    fn observe_token(&mut self, symbol: u8, start: usize, end: usize) -> Result<(), WireError> {
        if self.hint {
            self.utc
                .comment
                .token(symbol, &self.source[start..end], start);
        } else if symbol == b';' {
            self.utc.finish_statement(self.slots)?;
        }
        if !self.hint
            && symbol == b'i'
            && self
                .source
                .get(start)
                .is_some_and(|byte| matches!(byte, b'`' | b'"'))
        {
            if self.context.statement == ContextStatement::First {
                self.context.statement = ContextStatement::Other;
            } else {
                self.context.word(&self.source[start + 1..end - 1], start);
            }
        } else if !self.hint {
            self.context.punctuation(symbol);
        }
        if self.context.barrier.is_some() {
            self.discard_metadata();
        }
        if let Some(prefix) = self.load {
            self.load = prefix.observe(&self.source[start..end]);
        } else if let Some(tokens) = &mut self.tokens {
            if tokens.is_empty() && self.source[start..end].eq_ignore_ascii_case(b"LOAD") {
                self.tokens = None;
                self.load = Some(LoadPrefix::Load);
            } else if !tokens.push(batch::Token { symbol, start, end })? {
                self.tokens = None;
            }
        }
        Ok(())
    }

    fn discard_metadata(&mut self) {
        self.tokens = None;
        self.load = None;
    }

    fn word(&mut self, start: usize, end: usize) -> Result<(), WireError> {
        if matches!(self.mode, Mode::Local(LocalGate::Prefix)) {
            if !self.source[start..end].eq_ignore_ascii_case(b"LOAD") {
                self.reject_local();
                return Ok(());
            }
            self.mode = Mode::Local(LocalGate::Load);
            self.load = Some(LoadPrefix::Load);
            return Ok(());
        }
        let mut context_start = start;
        if self.special_version {
            // MySQL recognizes five- or six-digit executable-comment version
            // prefixes. Keep this work bounded even for a giant numeric word.
            for _ in 0..6 {
                if context_start == end || !self.source[context_start].is_ascii_digit() {
                    break;
                }
                context_start += 1;
            }
            self.special_version = false;
        }
        if let Mode::Observe { first, dirty, .. } = &mut self.mode {
            if *first && !self.hint && context_start < end {
                let word = &self.source[context_start..end];
                *dirty = [
                    &b"SET"[..],
                    b"CALL",
                    b"EXECUTE",
                    b"PREPARE",
                    b"DEALLOCATE",
                    b"USE",
                    b"LOCK",
                    b"UNLOCK",
                    b"DO",
                    b"HANDLER",
                    b"RESET",
                    b"FLUSH",
                    b"CHANGE",
                    b"XA",
                    b"CREATE",
                    b"DROP",
                ]
                .iter()
                .any(|keyword| word.eq_ignore_ascii_case(keyword));
                *first = false;
            }
            return Ok(());
        }
        if context_start < end && !self.hint {
            self.context
                .word(&self.source[context_start..end], context_start);
        }
        // Ordinary words cannot be delimiters. After observing the
        // context, only hints and token collectors need classification.
        if self.tokens.is_none() && !self.hint {
            if let Some(prefix) = self.load {
                self.load = prefix.observe(&self.source[start..end]);
            }
            return Ok(());
        }
        let symbol = batch::word(&self.source[start..end]);
        self.token(symbol, start, end)
    }
    fn reject_local(&mut self) {
        self.mode = Mode::Local(LocalGate::Rejected);
        self.discard_metadata();
        self.position = self.source.len();
        self.state = Lex::Code;
    }
    fn character(&self, position: usize) -> usize {
        self.codec
            .encoded_width(&self.source[position..])
            .max(1)
            .min(self.source.len() - position)
    }
    fn edit(&mut self, position: usize, value: bool) -> Result<(), WireError> {
        self.pieces.try_reserve(2)?;
        if position > self.copied {
            self.pieces.push(Piece::bytes(self.copied..position)?);
        }
        if value {
            self.pieces.push(Piece::new(position, 0)?);
            self.slots += 1;
        } else {
            self.pieces.push(Piece::bytes(position..position + 1)?);
        }
        self.copied = position + 2;
        Ok(())
    }
}

#[test]
fn batch_discards_storage_before_long_tails_and_still_checks_set_targets() {
    let codec = Codec::new(crate::charset::resolve(None, None).unwrap().charset);
    for head in [
        "UPDATE t SET a=%s WHERE id IN (",
        "SELECT (",
        "INSERT t VALUES (%s); SELECT (",
        "INSERT t VALUES (%s) /*+ hint */ ON DUPLICATE KEY UPDATE a=(",
        "LOAD DATA LOCAL INFILE 'a;b' INTO TABLE t SET a=(",
    ] {
        let sql = format!(
            "{head}{}1); SET SESSION sql_mode=''; SELECT %s",
            "1,".repeat(WORK_BYTES)
        );
        let mut compiler = Compiler::for_batch(sql.as_bytes().to_vec(), codec, false, false);
        assert!(compiler.advance().unwrap().is_none());
        assert!(compiler.tokens.is_none(), "{head}");
        loop {
            match compiler.advance() {
                Ok(None) => assert!(compiler.tokens.is_none()),
                Err(TemplateError::ContextChange {
                    offset,
                    change_offset,
                    setting: "sql_mode",
                }) => {
                    assert_eq!(offset, sql.rfind("%s").unwrap());
                    assert_eq!(change_offset, sql.find("sql_mode").unwrap());
                    break;
                }
                _ => panic!("missing SET diagnostic after {head}"),
            }
        }
    }
}
