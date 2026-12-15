//! One-time VALUES recognition and complete-row, byte-bounded request assembly.

use super::{
    template::{Template, TextCursor, TextStep, WORK_BYTES},
    writer,
};
use crate::protocol::framing::WireError;
use std::ops::Range;

pub(crate) struct Token {
    pub(crate) symbol: u8,
    pub(crate) start: usize,
    pub(crate) end: usize,
}

/// Retain only potential merge candidates. A single trailing delimiter
/// is legal and does not belong to the row or the UPDATE suffix.
#[derive(Default)]
pub(super) struct Tokens {
    spans: Vec<Token>,
    delimited: bool,
}

impl Tokens {
    pub(super) fn is_empty(&self) -> bool {
        self.spans.is_empty()
    }

    pub(super) fn push(&mut self, token: Token) -> Result<bool, WireError> {
        if self.delimited || (self.is_empty() && !matches!(token.symbol, INSERT | REPLACE)) {
            return Ok(false);
        }
        if token.symbol == b';' {
            self.delimited = true;
        } else {
            self.spans.try_reserve(1)?;
            self.spans.push(token);
        }
        Ok(true)
    }
}

const INSERT: u8 = 128;
const REPLACE: u8 = 129;
const LOW: u8 = 130;
const HIGH: u8 = 131;
const DELAYED: u8 = 132;
const IGNORE: u8 = 133;
const INTO: u8 = 134;
const VALUES: u8 = 135;
const AS: u8 = 136;
const ON: u8 = 137;
const DUPLICATE: u8 = 138;
const KEY: u8 = 139;
const UPDATE: u8 = 140;

pub(crate) fn word(bytes: &[u8]) -> u8 {
    for (name, symbol) in [
        (b"INSERT".as_slice(), INSERT),
        (b"REPLACE", REPLACE),
        (b"LOW_PRIORITY", LOW),
        (b"HIGH_PRIORITY", HIGH),
        (b"DELAYED", DELAYED),
        (b"IGNORE", IGNORE),
        (b"INTO", INTO),
        (b"VALUE", VALUES),
        (b"VALUES", VALUES),
        (b"AS", AS),
        (b"ON", ON),
        (b"DUPLICATE", DUPLICATE),
        (b"KEY", KEY),
        (b"UPDATE", UPDATE),
    ] {
        if bytes.eq_ignore_ascii_case(name) {
            return symbol;
        }
    }
    if bytes.first().is_some_and(u8::is_ascii_digit) {
        b'x'
    } else {
        b'i'
    }
}

fn identifier(symbol: u8) -> bool {
    symbol == b'i' || (INSERT..=UPDATE).contains(&symbol)
}

/// Source range of one complete, indivisible input fragment. Prefix and
/// suffix retain ranges of the original encoded template, without an SQL AST.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Layout {
    /// Opening through closing boundary of all original VALUES groups.
    pub row: Range<usize>,
    /// One whole-row placeholder needs a role proof from the value writer.
    pub whole_row: bool,
}

#[derive(Clone, Copy)]
enum Names {
    Partition,
    Columns,
    Aliases,
}

#[derive(Clone, Copy)]
enum Phase {
    Verb,
    Priority,
    Ignore,
    Into,
    Table,
    AfterTable,
    QualifiedTable,
    Partition,
    PartitionOpen,
    Columns,
    Name(Names),
    NameEnd(Names),
    Values,
    FirstRow,
    Row,
    Open,
    Item(usize),
    AfterRow,
    Alias,
    AliasColumns,
    Suffix,
    Duplicate,
    Key,
    Update,
    Assignment,
    Tail,
    Done,
}

/// One-shot recognition of an INSERT or REPLACE layout. The token vector
/// moves out of the template, while literal checks borrow the original SQL.
pub struct MergeCursor<'a> {
    tokens: Vec<Token>,
    source: &'a [u8],
    index: usize,
    phase: Phase,
    replace: bool,
    constructor: bool,
    layout: Layout,
    literal: Option<Literal<'a>>,
}

impl<'a> MergeCursor<'a> {
    pub(super) fn new(metadata: Option<Tokens>, source: &'a [u8]) -> Self {
        Self {
            tokens: metadata.map_or_else(Vec::new, |tokens| tokens.spans),
            source,
            index: 0,
            phase: Phase::Verb,
            replace: false,
            constructor: false,
            layout: Layout {
                row: 0..0,
                whole_row: false,
            },
            literal: None,
        }
    }

    /// Spend one unit per token transition or literal byte. Return None
    /// while pending, Some(None) on rejection or after consumption.
    pub fn step(&mut self, work: usize) -> Option<Option<Layout>> {
        for _ in 0..work {
            if let Some(literal) = &mut self.literal {
                if !literal.advance() {
                    self.phase = Phase::Done;
                    self.literal = None;
                    return Some(None);
                }
                if literal.bytes.is_empty() {
                    self.literal = None;
                }
            } else if self.index == self.tokens.len() {
                let accepted = matches!(
                    self.phase,
                    Phase::AfterRow | Phase::AliasColumns | Phase::Suffix | Phase::Tail
                );
                self.phase = Phase::Done;
                return Some(accepted.then(|| self.layout.clone()));
            } else if self.transition().is_none() {
                self.phase = Phase::Done;
                return Some(None);
            }
        }
        None
    }

    // Optional clauses can advance the grammar without consuming the token.
    // Each such transition still spends one unit of the caller's budget.
    fn transition(&mut self) -> Option<()> {
        use Phase as P;
        let token = &self.tokens[self.index];
        let symbol = token.symbol;
        let word = |name: &[u8]| {
            symbol == b'i' && self.source[token.start..token.end].eq_ignore_ascii_case(name)
        };
        let next = self.index + 1;
        self.phase = match self.phase {
            P::Verb if matches!(symbol, INSERT | REPLACE) => {
                self.replace = symbol == REPLACE;
                P::Priority
            }
            P::Priority if matches!(symbol, LOW | DELAYED) || (!self.replace && symbol == HIGH) => {
                P::Ignore
            }
            P::Priority => return self.retry(P::Ignore),
            P::Ignore if !self.replace && symbol == IGNORE => P::Into,
            P::Ignore => return self.retry(P::Into),
            P::Into if symbol == INTO => P::Table,
            P::Into => return self.retry(P::Table),
            P::Table if identifier(symbol) => P::AfterTable,
            P::AfterTable if symbol == b'.' => P::QualifiedTable,
            P::AfterTable => return self.retry(P::Partition),
            P::QualifiedTable if identifier(symbol) => P::Partition,
            P::Partition if word(b"PARTITION") => P::PartitionOpen,
            P::Partition => return self.retry(P::Columns),
            P::PartitionOpen if symbol == b'(' => P::Name(Names::Partition),
            P::Columns if symbol == b'(' => P::Name(Names::Columns),
            P::Columns => return self.retry(P::Values),
            P::Name(kind) if identifier(symbol) => P::NameEnd(kind),
            P::Name(Names::Columns)
                if symbol == b')' && self.tokens[self.index - 1].symbol == b'(' =>
            {
                P::Values
            }
            P::NameEnd(kind) if symbol == b',' => P::Name(kind),
            P::NameEnd(kind) if symbol == b')' => match kind {
                Names::Partition => P::Columns,
                Names::Columns => P::Values,
                Names::Aliases => P::Suffix,
            },
            P::Values if symbol == VALUES => P::FirstRow,
            P::FirstRow => {
                self.layout.row.start = token.start;
                self.constructor = word(b"ROW");
                if symbol == b'?' && &self.source[token.start..token.end] == b"%s" {
                    self.layout.whole_row = true;
                    self.layout.row.end = token.end;
                    P::AfterRow
                } else {
                    return self.retry(P::Row);
                }
            }
            P::Row if !self.constructor => return self.retry(P::Open),
            P::Row if word(b"ROW") => P::Open,
            P::Open if symbol == b'(' => P::Item(next),
            P::Item(first) => match symbol {
                b'(' => return None,
                b',' | b')' => {
                    if first != self.index {
                        self.literal = value_item(&self.tokens[first..self.index], self.source)?;
                    } else if symbol != b')' || self.tokens[first - 1].symbol != b'(' {
                        return None;
                    }
                    if symbol == b',' {
                        P::Item(next)
                    } else {
                        self.layout.row.end = token.end;
                        P::AfterRow
                    }
                }
                _ => P::Item(first),
            },
            P::AfterRow if symbol == b',' && !self.layout.whole_row => P::Row,
            P::AfterRow if symbol == AS && !self.replace && !self.constructor => P::Alias,
            P::AfterRow => return self.retry(P::Suffix),
            P::Alias if identifier(symbol) => P::AliasColumns,
            P::AliasColumns if symbol == b'(' => P::Name(Names::Aliases),
            P::AliasColumns => return self.retry(P::Suffix),
            P::Suffix if symbol == ON && !self.replace => P::Duplicate,
            P::Duplicate if symbol == DUPLICATE => P::Key,
            P::Key if symbol == KEY => P::Update,
            P::Update if symbol == UPDATE => P::Assignment,
            P::Assignment | P::Tail if symbol != b'?' => P::Tail,
            _ => return None,
        };
        self.index = next;
        Some(())
    }

    fn retry(&mut self, phase: Phase) -> Option<()> {
        self.phase = phase;
        Some(())
    }
}

/// Fixed-size tests use exact lengths. Only numeric and bit/hex payloads
/// require a second walk over source bytes, which the cursor resumes.
fn value_item<'a>(tokens: &[Token], source: &'a [u8]) -> Option<Option<Literal<'a>>> {
    let first = tokens.first()?;
    let bytes = &source[first.start..tokens.last()?.end];
    if tokens.len() == 1
        && ((first.symbol == b'?' && bytes == b"%s")
            || (first.symbol == b'x' && matches!(bytes.first(), Some(b'\'' | b'"')))
            || [b"NULL".as_slice(), b"TRUE", b"FALSE", b"DEFAULT"]
                .iter()
                .any(|word| bytes.eq_ignore_ascii_case(word)))
    {
        return Some(None);
    }
    if let [prefix, quoted] = tokens {
        let quote = &source[quoted.start..quoted.end];
        if prefix.end == quoted.start
            && quoted.symbol == b'x'
            && let [b'\'', contents @ .., b'\''] = quote
        {
            let kind = match &source[prefix.start..prefix.end] {
                b"X" | b"x" if contents.len().is_multiple_of(2) => Digit::Hex,
                b"B" | b"b" => Digit::Bit,
                b"N" | b"n" => return Some(None),
                _ => return None,
            };
            return Some((!contents.is_empty()).then_some(Literal {
                bytes: contents,
                kind,
            }));
        }
    }
    Some(Some(Literal {
        bytes,
        kind: Digit::Start,
    }))
}

struct Literal<'a> {
    bytes: &'a [u8],
    kind: Digit,
}

#[derive(Clone, Copy)]
enum Digit {
    Start,
    Signed,
    Zero,
    Integer,
    LeadingDot,
    Fraction,
    Exponent,
    ExponentSign,
    ExponentDigits,
    Hex,
    Bit,
}

impl Literal<'_> {
    fn advance(&mut self) -> bool {
        use Digit as D;
        let byte = self.bytes[0];
        self.bytes = &self.bytes[1..];
        self.kind = match (self.kind, byte) {
            (D::Start, b'+' | b'-') => D::Signed,
            (D::Signed, b) if b.is_ascii_whitespace() => D::Signed,
            (D::Start | D::Signed, b'0') => D::Zero,
            (D::Start | D::Signed, b'.') => D::LeadingDot,
            (D::Zero, b'x' | b'X') if !self.bytes.is_empty() => D::Hex,
            (D::Zero, b'b' | b'B') if !self.bytes.is_empty() => D::Bit,
            (D::Start | D::Signed | D::Zero | D::Integer, b'0'..=b'9') => D::Integer,
            (D::Zero | D::Integer, b'.') | (D::LeadingDot | D::Fraction, b'0'..=b'9') => {
                D::Fraction
            }
            (D::Zero | D::Integer | D::Fraction, b'e' | b'E') => D::Exponent,
            (D::Exponent, b'+' | b'-') => D::ExponentSign,
            (D::Exponent | D::ExponentSign | D::ExponentDigits, b'0'..=b'9') => D::ExponentDigits,
            (D::Hex, b) if b.is_ascii_hexdigit() => D::Hex,
            (D::Bit, b'0' | b'1') => D::Bit,
            _ => return false,
        };
        !self.bytes.is_empty()
            || matches!(
                self.kind,
                D::Zero | D::Integer | D::Fraction | D::ExponentDigits | D::Hex | D::Bit
            )
    }
}

/// Reusable complete-row builder. A real row error discards this unsent builder.
pub struct Blocks {
    // [command + prefix | suffix | staged row]. Keeping the fixed bytes in
    // the writer's buffer charges them once, including in native limit errors.
    frame: Vec<u8>,
    prefix_len: usize,
    fixed_len: usize,
    current: Vec<u8>,
    rows: usize,
    limit: usize,
    // Excludes the normalized suffix once fixed fragments are complete.
    body_target: usize,
}
impl Blocks {
    /// Prepare fixed fragments once. The target is only a soft batching goal;
    /// a larger legal single row can be sent intact up to the hard limit.
    ///
    /// # Errors
    /// Returns a fixed-fragment size, unexpected slot or allocation failure.
    pub fn new(
        template: &Template,
        layout: &Layout,
        limit: usize,
        target: usize,
    ) -> Result<Self, WireError> {
        let mut writer = Self::prepare(template, layout, limit, target)?;
        loop {
            if let Some(blocks) = writer.advance()? {
                return Ok(blocks);
            }
        }
    }

    /// Start bounded assembly of the reusable fixed fragments.
    ///
    /// # Errors
    /// Returns a command-byte capacity or allocation failure.
    pub fn prepare<'template>(
        template: &'template Template,
        layout: &Layout,
        limit: usize,
        target: usize,
    ) -> Result<BlocksWriter<'template>, WireError> {
        let mut prefix = Vec::new();
        writer::byte(&mut prefix, 3, limit)?;
        Ok(BlocksWriter {
            prefix_cursor: Some(template.range_cursor(0..layout.row.start)),
            suffix_cursor: template.range_cursor(layout.row.end..template.len()),
            blocks: Some(Self {
                frame: prefix,
                prefix_len: 0,
                fixed_len: 0,
                current: Vec::new(),
                rows: 0,
                limit,
                body_target: target.min(limit),
            }),
        })
    }

    /// Start a new row after the normalized fixed bytes. Append only, using
    /// the full request limit. A rollover retains this row until the next call.
    pub fn start_row(&mut self) -> &mut Vec<u8> {
        self.frame.truncate(self.fixed_len);
        &mut self.frame
    }

    /// Encoded row without the fixed bytes charged during binding.
    #[must_use]
    pub fn staged_row(&self) -> &[u8] {
        &self.frame[self.fixed_len..]
    }

    /// Validate one complete fragment without changing an unsent block.
    ///
    /// # Errors
    /// Returns the same hard-limit error as push, before any source is sent.
    #[inline]
    pub fn check_single(&self, row: &[u8]) -> Result<(), WireError> {
        let single = self.fixed_len.saturating_add(row.len());
        if single > self.limit {
            return Err(WireError::Limit {
                required: single,
                limit: self.limit,
            });
        }
        Ok(())
    }

    /// Assemble one ordinary request for a value without a complete row role.
    /// This does not alter any buffered merged rows.
    ///
    /// # Errors
    /// Returns the same hard-limit and allocation failures as normal assembly.
    pub fn single(&self, fragment: &[u8]) -> Result<Vec<u8>, WireError> {
        self.prepare_single(fragment)?.finish()
    }

    /// Prepare a bounded ordinary request from a fragment without a row role.
    /// The writer borrows the bytes and leaves buffered merged rows untouched.
    ///
    /// # Errors
    /// Returns a hard-limit or allocation failure before copying any bytes.
    pub fn prepare_single<'source>(
        &'source self,
        fragment: &'source [u8],
    ) -> Result<RequestWriter<'source>, WireError> {
        self.check_single(fragment)?;
        let mut output = Vec::new();
        let length = self.fixed_len + fragment.len();
        writer::reserve(&mut output, length, self.limit)?;
        Ok(RequestWriter {
            output: Some(output),
            remaining: [
                &self.frame[..self.prefix_len],
                fragment,
                &self.frame[self.prefix_len..self.fixed_len],
            ],
            unsent: None,
        })
    }

    /// Append an indivisible fragment, or return false for normal rollover.
    ///
    /// # Errors
    /// Returns a hard-limit or allocation failure before changing the block.
    pub fn push(&mut self, row: &[u8]) -> Result<bool, WireError> {
        let Some(mut writer) = self.prepare_push(row)? else {
            return Ok(false);
        };
        while !writer.advance()? {}
        Ok(true)
    }

    /// Reserve one complete fragment for bounded append. Returns `None` for
    /// normal rollover. Dropping the writer before completion restores the
    /// previous bytes and leaves the number of complete rows unchanged.
    ///
    /// # Errors
    /// Returns a hard-limit or allocation failure before copying any bytes.
    #[inline(always)]
    pub fn prepare_push<'builder, 'row>(
        &'builder mut self,
        row: &'row [u8],
    ) -> Result<Option<PushWriter<'builder, 'row>>, WireError> {
        self.prepare_append(|_| row)
    }

    /// Append the staged fragment, retaining it on normal rollover.
    ///
    /// # Errors
    /// Returns the same hard-limit and allocation errors as `prepare_push`.
    #[inline]
    pub fn prepare_staged_push(&mut self) -> Result<Option<PushWriter<'_, '_>>, WireError> {
        self.prepare_append(|staged| staged)
    }

    #[inline]
    fn prepare_append<'builder, 'row>(
        &'builder mut self,
        select: impl FnOnce(&'builder [u8]) -> &'row [u8],
    ) -> Result<Option<PushWriter<'builder, 'row>>, WireError> {
        let row = select(&self.frame[self.fixed_len..]);
        self.check_single(row)?;
        let suffix_len = self.fixed_len - self.prefix_len;
        let prefix = if self.rows == 0 {
            &self.frame[..self.prefix_len]
        } else {
            // Both byte slices are bounded by isize::MAX, so even with
            // the comma their combined length fits in usize.
            if self.current.len() + 1 + row.len() > self.body_target {
                return Ok(None);
            }
            b","
        };
        let length = prefix.len() + row.len();
        writer::reserve(&mut self.current, length, self.limit - suffix_len)?;
        Ok(Some(PushWriter {
            original_len: Some(self.current.len()),
            current: &mut self.current,
            rows: &mut self.rows,
            prefix,
            row,
        }))
    }

    /// Number of complete source rows in the current unsent command.
    #[must_use]
    pub fn rows(&self) -> usize {
        self.rows
    }

    /// Seal the current complete request, or return None for an empty builder.
    ///
    /// # Errors
    /// Returns a request-bound or allocation failure before changing the block.
    pub fn take(&mut self) -> Result<Option<Vec<u8>>, WireError> {
        self.prepare_take()?.map(RequestWriter::finish).transpose()
    }

    /// Prepare bounded final assembly of the buffered merged rows.
    /// An empty builder returns `None`. The writer owns the request until
    /// completion, and dropping it early restores the original unsent rows.
    ///
    /// # Errors
    /// Returns a request-bound or allocation failure before transferring the
    /// buffered rows or appending any suffix bytes.
    pub fn prepare_take(&mut self) -> Result<Option<RequestWriter<'_>>, WireError> {
        if self.rows == 0 {
            return Ok(None);
        }
        let suffix = &self.frame[self.prefix_len..self.fixed_len];
        writer::reserve(&mut self.current, suffix.len(), self.limit)?;
        let original_len = self.current.len();
        let original_rows = std::mem::take(&mut self.rows);
        Ok(Some(RequestWriter {
            output: Some(std::mem::take(&mut self.current)),
            remaining: [suffix, &[], &[]],
            unsent: Some(UnsentBlock {
                current: &mut self.current,
                rows: &mut self.rows,
                original_len,
                original_rows,
            }),
        }))
    }
}

/// Bounded append of a complete fragment to an unsent merged request.
pub struct PushWriter<'builder, 'row> {
    current: &'builder mut Vec<u8>,
    rows: &'builder mut usize,
    original_len: Option<usize>,
    prefix: &'builder [u8],
    row: &'row [u8],
}

impl PushWriter<'_, '_> {
    /// Copy at most 256 KiB. Returns `true` after committing the complete row.
    ///
    /// # Errors
    /// Returns a consumed-job error if the row was already committed.
    #[inline(always)]
    pub fn advance(&mut self) -> Result<bool, WireError> {
        if self.original_len.is_none() {
            return Err(WireError::Malformed("VALUES push writer already consumed"));
        }
        // prepare_push already reserved both slices as one checked length.
        if self.prefix.len() + self.row.len() <= WORK_BYTES {
            if let [separator] = self.prefix {
                self.current.push(*separator);
            } else {
                self.current.extend_from_slice(self.prefix);
            }
            self.current.extend_from_slice(self.row);
        } else {
            self.copy_window();
            return Ok(false);
        }
        *self.rows += 1;
        self.original_len = None;
        Ok(true)
    }

    #[cold]
    fn copy_window(&mut self) {
        let mut budget = WORK_BYTES;
        if copy_part(self.current, &mut self.prefix, &mut budget) {
            copy_part(self.current, &mut self.row, &mut budget);
        }
    }
}

impl Drop for PushWriter<'_, '_> {
    fn drop(&mut self) {
        if let Some(original_len) = self.original_len {
            self.current.truncate(original_len);
        }
    }
}

fn copy_part(output: &mut Vec<u8>, bytes: &mut &[u8], budget: &mut usize) -> bool {
    let copied = bytes.len().min(*budget);
    let (part, rest) = bytes.split_at(copied);
    output.extend_from_slice(part);
    *bytes = rest;
    *budget -= copied;
    rest.is_empty()
}

struct UnsentBlock<'builder> {
    current: &'builder mut Vec<u8>,
    rows: &'builder mut usize,
    original_len: usize,
    original_rows: usize,
}

/// Bounded assembly of a complete merged or ordinary COM_QUERY request.
pub struct RequestWriter<'source> {
    output: Option<Vec<u8>>,
    remaining: [&'source [u8]; 3],
    unsent: Option<UnsentBlock<'source>>,
}

impl RequestWriter<'_> {
    /// Copy at most 256 KiB into the reserved request, returning `None` if
    /// more bytes remain. Only a complete request is handed to the caller.
    ///
    /// # Errors
    /// Returns a consumed-job error if the request was already returned.
    pub fn advance(&mut self) -> Result<Option<Vec<u8>>, WireError> {
        let output = self.output.as_mut().ok_or(WireError::Malformed(
            "VALUES request writer already consumed",
        ))?;
        let mut budget = WORK_BYTES;
        if !self
            .remaining
            .iter_mut()
            .all(|bytes| copy_part(output, bytes, &mut budget))
        {
            return Ok(None);
        }
        Ok(self.output.take())
    }

    fn finish(mut self) -> Result<Vec<u8>, WireError> {
        loop {
            if let Some(output) = self.advance()? {
                return Ok(output);
            }
        }
    }
}

impl Drop for RequestWriter<'_> {
    fn drop(&mut self) {
        if let Some(unsent) = &mut self.unsent
            && let Some(mut output) = self.output.take()
        {
            output.truncate(unsent.original_len);
            *unsent.current = output;
            *unsent.rows = unsent.original_rows;
        }
    }
}

/// Bounded preparation of the fixed prefix and suffix of each merged request.
pub struct BlocksWriter<'template> {
    prefix_cursor: Option<TextCursor<'template>>,
    suffix_cursor: TextCursor<'template>,
    blocks: Option<Blocks>,
}

impl BlocksWriter<'_> {
    /// Copy at most 256 KiB across the prefix and suffix and return the builder
    /// when ready.
    ///
    /// # Errors
    /// Returns a consumed-job, unexpected slot, request-bound or allocation
    /// failure. A failed writer must be discarded.
    pub fn advance(&mut self) -> Result<Option<Blocks>, WireError> {
        let result = self.advance_inner();
        if result.is_err() {
            self.blocks = None;
        }
        result
    }

    fn advance_inner(&mut self) -> Result<Option<Blocks>, WireError> {
        let blocks = self
            .blocks
            .as_mut()
            .ok_or(WireError::Malformed("VALUES writer already consumed"))?;
        let mut remaining = WORK_BYTES;
        if let Some(cursor) = &mut self.prefix_cursor {
            let start = blocks.frame.len();
            match cursor.advance(&mut blocks.frame, blocks.limit)? {
                TextStep::Pending => return Ok(None),
                TextStep::Slot(_) => {
                    return Err(WireError::Malformed("VALUES prefix contains a binding"));
                }
                TextStep::Done => {
                    self.prefix_cursor = None;
                    blocks.prefix_len = blocks.frame.len();
                }
            }
            remaining -= blocks.frame.len() - start;
            if remaining == 0 {
                return Ok(None);
            }
        }
        match self
            .suffix_cursor
            .advance_with_budget(&mut blocks.frame, blocks.limit, remaining)?
        {
            TextStep::Pending => Ok(None),
            TextStep::Slot(_) => Err(WireError::Malformed("VALUES suffix contains a binding")),
            TextStep::Done => {
                blocks.fixed_len = blocks.frame.len();
                let suffix_len = blocks.fixed_len - blocks.prefix_len;
                blocks.body_target = blocks.body_target.saturating_sub(suffix_len);
                Ok(self.blocks.take())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bind::template::Compiler;
    use crate::charset::{codec::Codec, resolve};
    fn recognize(template: &mut Template) -> Option<Layout> {
        let mut cursor = template.merge_cursor();
        loop {
            if let Some(layout) = cursor.step(WORK_BYTES) {
                return layout;
            }
        }
    }
    fn prepared(sql: &str) -> Template {
        let codec = Codec::new(resolve(None, None).unwrap().charset);
        let mut job = Compiler::for_batch(sql.as_bytes().to_vec(), codec, false, false);
        loop {
            if let Some(template) = job.advance().unwrap() {
                return template;
            }
        }
    }

    #[test]
    fn approved_shapes_share_the_original_lexical_boundaries() {
        for sql in [
            "insert into t values (%s)",
            "REPLACE LOW_PRIORITY INTO `db`.`t` (`a`,`b`) VALUE (%s, %s);",
            "INSERT HIGH_PRIORITY IGNORE t(a,b) VALUES (%s /* value */, %s) AS new(x,y) ON DUPLICATE KEY UPDATE a=new.x,b=IF(b='VALUES(%s)',10%%3,b); # tail",
            "INSERT /* header */ INTO t VALUES /* row */ (%s) AS `new` ON DUPLICATE KEY UPDATE a=VALUES(a)",
            "INSERT INTO t () VALUES ()",
            "INSERT INTO t VALUES (# protected %s\n%s)",
        ] {
            let mut template = prepared(sql);
            assert!(recognize(&mut template).is_some(), "{sql}");
        }
        for sql in [
            "UPDATE t SET a=%s",
            "INSERT INTO t SELECT %s",
            "INSERT INTO t SET a=%s",
            "INSERT INTO t VALUES (ABS(%s))",
            "INSERT INTO t VALUES (%s) ON DUPLICATE KEY UPDATE a=%s",
            "INSERT INTO t VALUES (%s); SELECT 1",
            "INSERT /*! IGNORE */ INTO t VALUES (%s)",
            "INSERT INTO t VALUES (%s) AS new()",
            "INSERT INTO t VALUES (%s) 'unfinished",
        ] {
            assert!(recognize(&mut prepared(sql)).is_none(), "{sql}");
        }
    }

    #[test]
    fn complete_request_boundaries_include_command_suffix_and_delimiters() {
        let mut template = prepared("INSERT t VALUES (%s) ON DUPLICATE KEY UPDATE a=10%%3;");
        let layout = recognize(&mut template).unwrap();
        let expected = b"\x03INSERT t VALUES (7),(8) ON DUPLICATE KEY UPDATE a=10%3;";
        let mut blocks = Blocks::new(&template, &layout, expected.len(), expected.len()).unwrap();
        assert!(blocks.push(b"(7)").unwrap());
        assert!(blocks.push(b"(8)").unwrap());
        assert!(!blocks.push(b"(9)").unwrap());
        assert_eq!(blocks.rows(), 2);
        assert_eq!(blocks.take().unwrap().unwrap(), expected);
        assert!(blocks.push(b"(9)").unwrap());
        assert!(blocks.take().unwrap().is_some());
        assert!(blocks.take().unwrap().is_none());
        let mut soft = Blocks::new(&template, &layout, expected.len(), 1).unwrap();
        assert!(soft.push(b"(1234)").unwrap());
        assert!(!soft.push(b"(1)").unwrap());
        assert!(soft.push(&vec![b'x'; expected.len()]).is_err());
        assert_eq!(soft.rows(), 1);
    }

    #[test]
    fn short_fixed_fragments_and_requests_finish_in_one_step() {
        let mut template = prepared("INSERT t VALUES (%s) ON DUPLICATE KEY UPDATE a=10%%3;");
        let layout = recognize(&mut template).unwrap();
        let expected = b"\x03INSERT t VALUES (7) ON DUPLICATE KEY UPDATE a=10%3;";
        let mut writer =
            Blocks::prepare(&template, &layout, expected.len(), expected.len()).unwrap();
        let mut blocks = writer.advance().unwrap().unwrap();

        assert!(blocks.prepare_take().unwrap().is_none());
        assert!(blocks.take().unwrap().is_none());
        let mut single = blocks.prepare_single(b"(7)").unwrap();
        assert_eq!(single.advance().unwrap().unwrap(), expected);
        assert!(matches!(single.advance(), Err(WireError::Malformed(_))));
        drop(single);
        let mut push = blocks.prepare_push(b"(7)").unwrap().unwrap();
        let output = push.current.as_ptr();
        assert!(push.advance().unwrap());
        assert_eq!(push.current.as_ptr(), output);
        assert!(matches!(push.advance(), Err(WireError::Malformed(_))));
        drop(push);
        let mut merged = blocks.prepare_take().unwrap().unwrap();
        assert_eq!(merged.advance().unwrap().unwrap(), expected);
        assert!(matches!(merged.advance(), Err(WireError::Malformed(_))));
        drop(merged);
        assert_eq!(blocks.rows(), 0);
        assert!(blocks.take().unwrap().is_none());
    }

    #[test]
    fn long_row_pushes_share_one_copy_budget_and_restore_uncommitted_bytes() {
        let prefix = format!("INSERT /* {} */ t VALUES ", "x".repeat(2 * WORK_BYTES));
        let row = format!("('{}')", "y".repeat(2 * WORK_BYTES));
        let mut template = prepared(&format!("{prefix}(%s)"));
        let layout = recognize(&mut template).unwrap();
        let limit = prefix.len() + row.len() + 5;
        let mut blocks = Blocks::new(&template, &layout, limit, limit).unwrap();

        {
            let mut push = blocks.prepare_push(row.as_bytes()).unwrap().unwrap();
            assert!(!push.advance().unwrap());
            assert_eq!(push.current.len(), WORK_BYTES);
            assert_eq!(*push.rows, 0);
        }
        assert!(blocks.current.is_empty());
        assert_eq!(blocks.rows(), 0);

        {
            let mut push = blocks.prepare_push(row.as_bytes()).unwrap().unwrap();
            let total = prefix.len() + 1 + row.len();
            for step in 1..=total.div_ceil(WORK_BYTES) {
                let done = step * WORK_BYTES >= total;
                assert_eq!(push.advance().unwrap(), done);
                assert_eq!(push.current.len(), (step * WORK_BYTES).min(total));
                assert_eq!(*push.rows, usize::from(done));
            }
        }
        assert_eq!(
            blocks.take().unwrap().unwrap(),
            format!("\x03{prefix}{row}").as_bytes()
        );

        assert!(blocks.push(b"(7)").unwrap());
        let committed = blocks.current.clone();
        {
            let mut push = blocks.prepare_push(row.as_bytes()).unwrap().unwrap();
            assert!(!push.advance().unwrap());
            assert_eq!(push.current.len(), committed.len() + WORK_BYTES);
            assert_eq!(push.current[committed.len()], b',');
            assert_eq!(*push.rows, 1);
        }
        assert_eq!(blocks.current, committed);
        assert_eq!(blocks.rows(), 1);
        assert_eq!(blocks.take().unwrap().unwrap(), committed);
    }

    fn assert_bounded_request(mut writer: RequestWriter<'_>, expected: &[u8]) {
        let mut yields = 0;
        loop {
            let before = writer.output.as_ref().unwrap().len();
            match writer.advance().unwrap() {
                Some(output) => {
                    assert!(output.len() - before <= WORK_BYTES);
                    assert_eq!(output, expected);
                    assert!(yields > 0);
                    return;
                }
                None => {
                    let output = writer.output.as_ref().unwrap();
                    assert_eq!(output.len() - before, WORK_BYTES);
                    yields += 1;
                }
            }
        }
    }

    #[test]
    fn final_requests_bound_long_comment_and_percent_suffix_copies() {
        let comment = "x".repeat(WORK_BYTES + 1024);
        let operators = "+10%%3".repeat(WORK_BYTES / 4);
        for (raw_suffix, normalized_suffix) in [
            (
                format!(" ON DUPLICATE KEY UPDATE a=1 /* {comment} */;"),
                format!(" ON DUPLICATE KEY UPDATE a=1 /* {comment} */;"),
            ),
            (
                format!(" ON DUPLICATE KEY UPDATE a=1{operators};"),
                format!(
                    " ON DUPLICATE KEY UPDATE a=1{};",
                    "+10%3".repeat(WORK_BYTES / 4)
                ),
            ),
        ] {
            let mut template = prepared(&format!("INSERT t VALUES (%s){raw_suffix}"));
            let layout = recognize(&mut template).unwrap();
            let merged = format!("\x03INSERT t VALUES (7),(8){normalized_suffix}");
            let single = format!("\x03INSERT t VALUES (9){normalized_suffix}");
            let mut blocks = Blocks::new(&template, &layout, merged.len(), merged.len()).unwrap();
            assert!(blocks.push(b"(7)").unwrap());
            assert!(blocks.push(b"(8)").unwrap());

            assert_bounded_request(blocks.prepare_single(b"(9)").unwrap(), single.as_bytes());
            assert_eq!(blocks.single(b"(9)").unwrap(), single.as_bytes());
            assert_eq!(blocks.rows(), 2);

            let buffered = blocks.current.clone();
            let mut interrupted = blocks.prepare_take().unwrap().unwrap();
            assert!(interrupted.advance().unwrap().is_none());
            drop(interrupted);
            assert_eq!(blocks.rows(), 2);
            assert_eq!(blocks.current, buffered);

            assert_bounded_request(blocks.prepare_take().unwrap().unwrap(), merged.as_bytes());
            assert_eq!(blocks.rows(), 0);
            assert!(blocks.take().unwrap().is_none());
            assert!(blocks.push(b"(7)").unwrap());
            assert!(blocks.push(b"(8)").unwrap());
            assert_eq!(blocks.take().unwrap().unwrap(), merged.as_bytes());
        }
    }

    #[test]
    fn ordinary_request_shares_one_budget_across_prefix_fragment_and_suffix() {
        let prefix = format!("INSERT /* {} */ t VALUES ", "x".repeat(WORK_BYTES + 10));
        let fragment = format!("('{}')", "y".repeat(WORK_BYTES + 20));
        let suffix = " ON DUPLICATE KEY UPDATE a=1;";
        let mut template = prepared(&format!("{prefix}(%s){suffix}"));
        let layout = recognize(&mut template).unwrap();
        let expected = format!("\x03{prefix}{fragment}{suffix}");
        let blocks = Blocks::new(&template, &layout, expected.len(), expected.len()).unwrap();
        assert_bounded_request(
            blocks.prepare_single(fragment.as_bytes()).unwrap(),
            expected.as_bytes(),
        );
    }

    #[test]
    fn request_preflight_keeps_limit_diagnostics_and_unsent_rows() {
        let mut template = prepared("INSERT t VALUES (%s) ON DUPLICATE KEY UPDATE a=10%%3;");
        let layout = recognize(&mut template).unwrap();
        let expected = b"\x03INSERT t VALUES (7) ON DUPLICATE KEY UPDATE a=10%3;";
        let mut blocks = Blocks::new(&template, &layout, expected.len(), expected.len()).unwrap();
        assert!(blocks.push(b"(7)").unwrap());
        let buffered = blocks.current.clone();
        assert!(matches!(
            blocks.prepare_single(b"(99)"),
            Err(WireError::Limit { required, limit })
                if required == expected.len() + 1 && limit == expected.len()
        ));

        // Public push reserves the suffix budget. Fault-inject a tighter
        // limit to exercise the defensive final preflight before handoff.
        blocks.limit -= 1;
        assert!(matches!(
            blocks.prepare_take(),
            Err(WireError::Limit { required, limit })
                if required == expected.len() && limit == expected.len() - 1
        ));
        assert_eq!(blocks.current, buffered);
        assert_eq!(blocks.rows(), 1);
        blocks.limit += 1;
        assert_eq!(blocks.take().unwrap().unwrap(), expected);
    }

    #[test]
    fn long_merge_suffix_is_recognized_and_written_in_steps() {
        let prefix = format!("INSERT /* {} */ t VALUES ", "x".repeat(WORK_BYTES * 2));
        let suffix = format!(
            " ON DUPLICATE KEY UPDATE a=1{}",
            "+10%%3".repeat(WORK_BYTES / 2),
        );
        let stmt = format!("{prefix}(%s){suffix}");
        let sql = format!("{stmt}; /* protected ; ? */");
        let mut template = prepared(&sql);
        let layout = recognize(&mut template).unwrap();
        assert_eq!(layout.row, prefix.len()..prefix.len() + 4);
        assert!(recognize(&mut template).is_none());

        let limit = sql.len() + 10;
        let mut writer = Blocks::prepare(&template, &layout, limit, limit).unwrap();
        let mut yields = 0;
        let mut blocks = loop {
            let before = writer.blocks.as_ref().unwrap();
            let before = before.frame.len();
            if let Some(blocks) = writer.advance().unwrap() {
                assert!(blocks.frame.len() - before <= WORK_BYTES);
                break blocks;
            }
            let after = writer.blocks.as_ref().unwrap();
            assert!(after.frame.len() - before <= WORK_BYTES);
            yields += 1;
        };
        let normalized_suffix = suffix.replace("%%", "%");
        let tail = "; /* protected ; ? */";
        let fixed_bytes = prefix.len() + normalized_suffix.len() + tail.len();
        assert_eq!(yields, fixed_bytes.div_ceil(WORK_BYTES) - 1);
        let expected = format!("\x03{prefix}(7),(8){normalized_suffix}{tail}");
        let mut legacy = Blocks::new(&template, &layout, limit, limit).unwrap();
        for builder in [&mut blocks, &mut legacy] {
            assert!(builder.push(b"(7)").unwrap());
            assert!(builder.push(b"(8)").unwrap());
            assert_eq!(builder.take().unwrap().unwrap(), expected.as_bytes());
        }

        for tail in [",b=%s", ",b=?", "; SELECT 1", ";;"] {
            assert!(
                recognize(&mut prepared(&format!("{stmt}{tail}"))).is_none(),
                "{tail}"
            );
        }
        assert!(
            recognize(&mut prepared(
                "INSERT t VALUES (%s) ON DUPLICATE KEY UPDATE /* no tokens */;"
            ))
            .is_none()
        );
    }

    #[test]
    fn confirmed_prefix_uses_actual_responses_without_counting_unsent_rows() {
        use crate::protocol::packets::{self, OkKind};
        use crate::result::text::Response;
        use mysql_common::constants::CapabilityFlags;
        let caps = CapabilityFlags::CLIENT_PROTOCOL_41;
        let scope = crate::memory::Scope::new(crate::memory::Pool::new(10000), 10000).unwrap();
        let first = Response::Command(
            crate::result::text::Completion::new(
                packets::ok(&[0, 2, 8, 2, 0, 3, 0], caps, OkKind::Command).unwrap(),
                &scope,
            )
            .unwrap(),
        );
        let second = Response::Command(
            crate::result::text::Completion::new(
                packets::ok(&[0, 0, 0, 2, 0, 1, 0], caps, OkKind::Command).unwrap(),
                &scope,
            )
            .unwrap(),
        );
        let mut prefix = crate::session::query::ConfirmedPrefix::default();
        prefix.record(0..100, &first).unwrap();
        assert_eq!(
            (
                prefix.commands,
                prefix.source_rows,
                prefix.row_count,
                prefix.warnings,
                prefix.last_insert_id
            ),
            (1, 100, 2, 3, Some(8))
        );
        assert!(prefix.record(101..110, &second).is_err());
        assert_eq!(prefix.commands, 1);
        prefix.record(100..120, &second).unwrap();
        assert_eq!(
            (
                prefix.commands,
                prefix.source_rows,
                prefix.row_count,
                prefix.warnings,
                prefix.last_insert_id
            ),
            (2, 120, 2, 4, None)
        );
        assert!(
            prefix
                .diagnostic()
                .contains("does not imply transaction commit")
        );
    }

    #[test]
    fn excluded_statements_and_load_tails_retain_no_merge_storage() {
        for count in [8, 150_000] {
            let list = "1,".repeat(count);
            for head in [
                "UPDATE t SET a=%s WHERE id IN (",
                "SELECT ",
                "INSERT t VALUES (%s); SELECT ",
                "INSERT t VALUES (%s) /*+ hint */ ON DUPLICATE KEY UPDATE a=",
            ] {
                let template = prepared(&format!("{head}{list}%s"));
                assert!(template.merge_tokens.is_none());
                assert_eq!(template.slots(), head.matches("%s").count() + 1);
            }
            for (tail, single) in [
                ("", true),
                ("; /* ; */ -- ;\n", true),
                ("; SELECT 2", false),
                ("; 'other'", false),
                (";;", false),
                (" /*+ hint */", false),
            ] {
                let sql = format!(
                    "LOAD DATA CONCURRENT LOCAL INFILE 'a;b' INTO TABLE t SET a=({list}1){tail}"
                );
                let mut batch = prepared(&sql);
                assert!(batch.merge_tokens.is_none());
                assert_eq!(batch.is_single_local_infile(), single);
                assert_eq!(recognize(&mut batch), None);
                assert!(!batch.is_single_local_infile());
                let codec = Codec::new(resolve(None, None).unwrap().charset);
                let mut compiler = Compiler::for_local_query(
                    format!("\x03{sql}").into_bytes(),
                    codec,
                    false,
                    false,
                );
                loop {
                    if let Some(local) = compiler.advance().unwrap() {
                        assert!(local.merge_tokens.is_none());
                        assert_eq!(local.is_single_local_infile(), single);
                        break;
                    }
                }
            }
        }
    }

    fn check_steps(sql: &str, row: Option<&str>, minimum: usize) {
        let expected = row.map(|row| {
            let start = sql.find(row).unwrap();
            Layout {
                row: start..start + row.len(),
                whole_row: false,
            }
        });
        assert_eq!(recognize(&mut prepared(sql)), expected);
        let mut template = prepared(sql);
        let mut cursor = template.merge_cursor();
        assert_eq!(cursor.step(0), None);
        let mut yields = 0;
        loop {
            let before = cursor.index;
            let pending = cursor.literal.as_ref().map(|literal| literal.bytes.len());
            let result = cursor.step(17);
            let consumed = cursor.index - before;
            assert!(consumed <= 17);
            if let Some(bytes) = pending
                && bytes > 17
            {
                assert_eq!(consumed, 0);
                assert_eq!(cursor.literal.as_ref().unwrap().bytes.len(), bytes - 17);
            }
            if let Some(layout) = result {
                assert_eq!(layout, expected);
                break;
            }
            yields += 1;
            assert!(yields <= sql.len());
        }
        assert!(yields >= minimum / 17);
        assert_eq!(cursor.step(1), Some(None));
        assert_eq!(recognize(&mut template), None);
    }

    #[test]
    fn merge_cursor_charges_each_literal_byte_including_late_failures() {
        let length = WORK_BYTES * 2;
        let digits = "1".repeat(length);
        for literal in [
            format!("X'{digits}'"),
            format!("B'{digits}'"),
            format!("- {digits}.5e-3"),
        ] {
            let row = format!("(%s,{literal})");
            check_steps(&format!("INSERT t VALUES {row}"), Some(&row), length);
        }
        check_steps(&format!("INSERT t VALUES (B'{digits}2')"), None, length);
        check_steps(&format!("INSERT t VALUES ({digits}e+)"), None, length);
    }

    #[test]
    fn merge_cursor_charges_names_rows_and_suffix_and_consumes_on_drop() {
        let count = 2048;
        let names = "a,".repeat(count);
        let rows = format!("{}(%s)", "(%s),".repeat(count));
        let tail = "a=1,".repeat(count);
        for sql in [
            format!("INSERT t PARTITION ({names}p) VALUES (%s)"),
            format!("INSERT t ({names}b) VALUES (%s)"),
            format!("INSERT t VALUES (%s) AS n({names}b)"),
            format!("INSERT t VALUES (%s) ON DUPLICATE KEY UPDATE {tail}a=2"),
        ] {
            check_steps(&sql, Some("(%s)"), count * 2);
        }
        check_steps(&format!("INSERT t VALUES {rows}"), Some(&rows), count * 3);
        check_steps(
            &format!("INSERT t VALUES {rows} AS n({names})"),
            None,
            count * 5,
        );
        check_steps(
            &format!("INSERT t VALUES (%s) ON DUPLICATE KEY UPDATE {tail}a=%s"),
            None,
            count * 3,
        );
        let mut template = prepared("INSERT t VALUES %s");
        assert_eq!(template.merge_cursor().step(1), None);
        assert_eq!(recognize(&mut template), None);
    }
}
