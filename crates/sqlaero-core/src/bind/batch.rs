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

/// Lexical spans with the terminal statement delimiter and last binding marker
/// indexed as they are scanned. An UPDATE suffix needs no second token walk.
#[derive(Default)]
pub(super) struct Tokens {
    spans: Vec<Token>,
    first_delimiter: Option<usize>,
    last_marker: Option<usize>,
}

impl Tokens {
    pub(super) fn push(&mut self, token: Token) -> Result<(), WireError> {
        self.spans.try_reserve(1)?;
        let index = self.spans.len();
        match token.symbol {
            b';' => {
                self.first_delimiter.get_or_insert(index);
            }
            b'?' => self.last_marker = Some(index),
            _ => (),
        }
        self.spans.push(token);
        Ok(())
    }

    pub(super) fn get(&self, index: usize) -> Option<&Token> {
        self.spans.get(index)
    }

    pub(super) fn has_single_statement(&self) -> bool {
        self.first_delimiter
            .is_none_or(|first| first + 1 == self.spans.len())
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

fn identifier(symbol: Option<u8>) -> bool {
    symbol.is_some_and(|symbol| symbol == b'i' || (INSERT..=UPDATE).contains(&symbol))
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

pub(super) fn recognize(metadata: &Tokens, source: &[u8]) -> Option<Layout> {
    let tokens = &metadata.spans;
    let at = |index: usize| tokens.get(index).map(|token| token.symbol);
    let is_word = |index: usize, expected: &[u8]| {
        tokens.get(index).is_some_and(|token| {
            token.symbol == b'i' && source[token.start..token.end].eq_ignore_ascii_case(expected)
        })
    };
    let replace = match at(0)? {
        INSERT => false,
        REPLACE => true,
        _ => return None,
    };
    let mut i = 1;
    if matches!(at(i), Some(LOW | DELAYED)) || (!replace && at(i) == Some(HIGH)) {
        i += 1;
    }
    if !replace && at(i) == Some(IGNORE) {
        i += 1;
    }
    if at(i) == Some(INTO) {
        i += 1;
    }
    if !identifier(at(i)) {
        return None;
    }
    i += 1;
    if at(i) == Some(b'.') {
        if !identifier(at(i + 1)) {
            return None;
        }
        i += 2;
    }
    if is_word(i, b"PARTITION") {
        if at(i + 1) != Some(b'(') {
            return None;
        }
        i = names(tokens, i + 1, false)?;
    }
    if at(i) == Some(b'(') {
        i = names(tokens, i, true)?;
    }
    if at(i) != Some(VALUES) {
        return None;
    }
    i += 1;
    let start = tokens.get(i)?.start;
    let whole_row = at(i) == Some(b'?');
    let row_constructor = is_word(i, b"ROW");
    if whole_row {
        if &source[tokens[i].start..tokens[i].end] != b"%s" {
            return None;
        }
        i += 1;
    } else {
        loop {
            if row_constructor {
                if !is_word(i, b"ROW") {
                    return None;
                }
                i += 1;
            }
            if at(i) != Some(b'(') {
                return None;
            }
            i += 1;
            if at(i) != Some(b')') {
                loop {
                    let first = i;
                    while at(i).is_some() && !matches!(at(i), Some(b',' | b')')) {
                        if matches!(at(i), Some(b'(' | b';')) {
                            return None;
                        }
                        i += 1;
                    }
                    if !value_item(&tokens[first..i], source) {
                        return None;
                    }
                    if at(i) != Some(b',') {
                        break;
                    }
                    i += 1;
                }
            }
            if at(i) != Some(b')') {
                return None;
            }
            i += 1;
            if at(i) != Some(b',') {
                break;
            }
            i += 1;
        }
    }
    let end = tokens.get(i.checked_sub(1)?)?.end;
    if at(i) == Some(AS) {
        if replace || row_constructor || !identifier(at(i + 1)) {
            return None;
        }
        i += 2;
        if at(i) == Some(b'(') {
            i = names(tokens, i, false)?;
        }
    }
    if at(i) == Some(ON) {
        if replace
            || at(i + 1) != Some(DUPLICATE)
            || at(i + 2) != Some(KEY)
            || at(i + 3) != Some(UPDATE)
        {
            return None;
        }
        i += 4;
        let end = metadata.first_delimiter.unwrap_or(tokens.len());
        if !metadata.has_single_statement()
            || i >= end
            || metadata.last_marker.is_some_and(|last| last >= i)
        {
            return None;
        }
        i = end;
    }
    if at(i) == Some(b';') {
        i += 1;
    }
    (i == tokens.len()).then_some(Layout {
        row: start..end,
        whole_row,
    })
}

fn value_item(tokens: &[Token], source: &[u8]) -> bool {
    let Some(first) = tokens.first() else {
        return false;
    };
    let bytes = &source[first.start..tokens[tokens.len() - 1].end];
    if tokens.len() == 1 {
        if first.symbol == b'?' && bytes == b"%s" {
            return true;
        }
        if first.symbol == b'x' && matches!(bytes.first(), Some(b'\'' | b'"')) {
            return true;
        }
        if [b"NULL".as_slice(), b"TRUE", b"FALSE", b"DEFAULT"]
            .iter()
            .any(|word| bytes.eq_ignore_ascii_case(word))
        {
            return true;
        }
    }
    if let [prefix, quoted] = tokens {
        let prefix_bytes = &source[prefix.start..prefix.end];
        let quote = &source[quoted.start..quoted.end];
        if prefix.end == quoted.start
            && quoted.symbol == b'x'
            && quote.first() == Some(&b'\'')
            && quote.last() == Some(&b'\'')
        {
            let contents = &quote[1..quote.len() - 1];
            if prefix_bytes.eq_ignore_ascii_case(b"X") {
                return contents.len().is_multiple_of(2)
                    && contents.iter().all(u8::is_ascii_hexdigit);
            }
            if prefix_bytes.eq_ignore_ascii_case(b"B") {
                return contents.iter().all(|byte| matches!(byte, b'0' | b'1'));
            }
            if prefix_bytes.eq_ignore_ascii_case(b"N") {
                return true;
            }
        }
    }
    number(bytes)
}

/// A small literal grammar over the original source span, not an expression
/// parser. Unsupported forms take ordinary per-row execution unchanged.
fn number(mut bytes: &[u8]) -> bool {
    if matches!(bytes.first(), Some(b'+' | b'-')) {
        bytes = &bytes[1..];
        while bytes.first().is_some_and(u8::is_ascii_whitespace) {
            bytes = &bytes[1..];
        }
    }
    if bytes.starts_with(b"0x") || bytes.starts_with(b"0X") {
        return bytes.len() > 2 && bytes[2..].iter().all(u8::is_ascii_hexdigit);
    }
    if bytes.starts_with(b"0b") || bytes.starts_with(b"0B") {
        return bytes.len() > 2 && bytes[2..].iter().all(|byte| matches!(byte, b'0' | b'1'));
    }
    let mut i = 0;
    while bytes.get(i).is_some_and(u8::is_ascii_digit) {
        i += 1;
    }
    let mut digits = i;
    if bytes.get(i) == Some(&b'.') {
        i += 1;
        let start = i;
        while bytes.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        digits += i - start;
    }
    if digits == 0 {
        return false;
    }
    if matches!(bytes.get(i), Some(b'e' | b'E')) {
        i += 1;
        if matches!(bytes.get(i), Some(b'+' | b'-')) {
            i += 1;
        }
        let start = i;
        while bytes.get(i).is_some_and(u8::is_ascii_digit) {
            i += 1;
        }
        if i == start {
            return false;
        }
    }
    i == bytes.len()
}

fn names(tokens: &[Token], start: usize, empty: bool) -> Option<usize> {
    let at = |index: usize| tokens.get(index).map(|token| token.symbol);
    let mut i = start + 1;
    if empty && at(i) == Some(b')') {
        return Some(i + 1);
    }
    if !identifier(at(i)) {
        return None;
    }
    i += 1;
    while at(i) == Some(b',') {
        if !identifier(at(i + 1)) {
            return None;
        }
        i += 2;
    }
    (at(i) == Some(b')')).then_some(i + 1)
}

/// Reusable, native complete-row request builder. An overflowing but legal
/// encoded row remains owned by the caller, so normal rollover never converts
/// the same input again. A real row error must discard this unsent builder.
pub struct Blocks {
    prefix: Vec<u8>,
    suffix: Vec<u8>,
    current: Vec<u8>,
    rows: usize,
    limit: usize,
    target: usize,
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
                prefix,
                suffix: Vec::new(),
                current: Vec::new(),
                rows: 0,
                limit,
                target: target.min(limit),
            }),
        })
    }

    /// Validate one complete fragment without changing an unsent block.
    ///
    /// # Errors
    /// Returns the same hard-limit error as push, before any source is sent.
    #[inline]
    pub fn check_single(&self, row: &[u8]) -> Result<(), WireError> {
        let fixed = self.prefix.len().checked_add(self.suffix.len());
        let single = fixed
            .and_then(|fixed| fixed.checked_add(row.len()))
            .unwrap_or(usize::MAX);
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
        let length = self.prefix.len() + fragment.len() + self.suffix.len();
        writer::reserve(&mut output, length, self.limit)?;
        Ok(RequestWriter {
            output: Some(output),
            remaining: [&self.prefix, fragment, &self.suffix],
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
        self.check_single(row)?;
        let required = self
            .current
            .len()
            .checked_add(usize::from(self.rows != 0))
            .and_then(|length| length.checked_add(row.len()))
            .and_then(|length| length.checked_add(self.suffix.len()))
            .unwrap_or(usize::MAX);
        if self.rows != 0 && required > self.target {
            return Ok(None);
        }
        let prefix = if self.rows == 0 {
            self.prefix.as_slice()
        } else {
            b","
        };
        let length = prefix.len() + row.len();
        writer::reserve(&mut self.current, length, self.limit - self.suffix.len())?;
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
        writer::reserve(&mut self.current, self.suffix.len(), self.limit)?;
        let original_len = self.current.len();
        let original_rows = std::mem::take(&mut self.rows);
        Ok(Some(RequestWriter {
            output: Some(std::mem::take(&mut self.current)),
            remaining: [&self.suffix, &[], &[]],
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
            let start = blocks.prefix.len();
            match cursor.advance(&mut blocks.prefix, blocks.limit)? {
                TextStep::Pending => return Ok(None),
                TextStep::Slot(_) => {
                    return Err(WireError::Malformed("VALUES prefix contains a binding"));
                }
                TextStep::Done => self.prefix_cursor = None,
            }
            remaining -= blocks.prefix.len() - start;
            if remaining == 0 {
                return Ok(None);
            }
        }
        match self
            .suffix_cursor
            .advance_with_budget(&mut blocks.suffix, blocks.limit, remaining)?
        {
            TextStep::Pending => Ok(None),
            TextStep::Slot(_) => Err(WireError::Malformed("VALUES suffix contains a binding")),
            TextStep::Done => Ok(self.blocks.take()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bind::template::Compiler;
    use crate::charset::{codec::Codec, resolve};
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
            assert!(template.prepare_merge().is_some(), "{sql}");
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
            assert!(prepared(sql).prepare_merge().is_none(), "{sql}");
        }
    }

    #[test]
    fn complete_request_boundaries_include_command_suffix_and_delimiters() {
        let mut template = prepared("INSERT t VALUES (%s) ON DUPLICATE KEY UPDATE a=10%%3;");
        let layout = template.prepare_merge().unwrap();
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
        let layout = template.prepare_merge().unwrap();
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
        let layout = template.prepare_merge().unwrap();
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
            let layout = template.prepare_merge().unwrap();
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
        let layout = template.prepare_merge().unwrap();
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
        let layout = template.prepare_merge().unwrap();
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
    fn long_merge_suffix_is_certified_during_lexing_and_written_in_steps() {
        let prefix = format!("INSERT /* {} */ t VALUES ", "x".repeat(WORK_BYTES * 2));
        let suffix = format!(
            " ON DUPLICATE KEY UPDATE a=1{}",
            "+10%%3".repeat(WORK_BYTES / 2),
        );
        let stmt = format!("{prefix}(%s){suffix}");
        let sql = format!("{stmt}; /* protected ; ? */");
        let mut template = prepared(&sql);
        let layout = template.prepare_merge().unwrap();
        assert_eq!(layout.row, prefix.len()..prefix.len() + 4);
        assert!(template.prepare_merge().is_none());

        let limit = sql.len() + 10;
        let mut writer = Blocks::prepare(&template, &layout, limit, limit).unwrap();
        let mut yields = 0;
        let mut blocks = loop {
            let before = writer.blocks.as_ref().unwrap();
            let before = before.prefix.len() + before.suffix.len();
            if let Some(blocks) = writer.advance().unwrap() {
                assert!(blocks.prefix.len() + blocks.suffix.len() - before <= WORK_BYTES);
                break blocks;
            }
            let after = writer.blocks.as_ref().unwrap();
            assert!(after.prefix.len() + after.suffix.len() - before <= WORK_BYTES);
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
                prepared(&format!("{stmt}{tail}")).prepare_merge().is_none(),
                "{tail}"
            );
        }
        assert!(
            prepared("INSERT t VALUES (%s) ON DUPLICATE KEY UPDATE /* no tokens */;")
                .prepare_merge()
                .is_none()
        );
    }

    fn regex() -> &'static regex::bytes::Regex {
        static REGEX: std::sync::OnceLock<regex::bytes::Regex> = std::sync::OnceLock::new();
        REGEX.get_or_init(|| regex::bytes::RegexBuilder::new(
            r"\A(?:\x80[\x82-\x84]?\x85?|\x81[\x82\x84]?)\x86?[i\x80-\x8c](?:\.[i\x80-\x8c])?(?:\((?:[i\x80-\x8c](?:,[i\x80-\x8c])*)?\))?\x87(?P<row>\((?:\?(?:,\?)*)?\))(?:\x88[i\x80-\x8c](?:\([i\x80-\x8c](?:,[i\x80-\x8c])*\))?)?(?:\x89\x8a\x8b\x8c[^;?]+)?;?\z"
        ).unicode(false).build().unwrap())
    }
    fn recognize_regex(tokens: &[Token]) -> Option<Layout> {
        let symbols: Vec<u8> = tokens.iter().map(|token| token.symbol).collect();
        let matched = regex().captures(&symbols)?.name("row")?;
        Some(Layout {
            row: tokens[matched.start()].start..tokens[matched.end() - 1].end,
            whole_row: false,
        })
    }

    const PROBE_SQL: &[&str] = &[
        "INSERT INTO t VALUES (%s,%s)",
        "REPLACE LOW_PRIORITY INTO `db`.`t` (`a`,`b`) VALUE (%s, %s);",
        "INSERT HIGH_PRIORITY IGNORE t(a,b) VALUES (%s /* value */, %s) AS new(x,y) ON DUPLICATE KEY UPDATE a=new.x,b=IF(b='VALUES(%s)',10%%3,b); # tail",
        "INSERT INTO t () VALUES ()",
        "SELECT %s, '%s', 10%%3 /* fixed */",
        "INSERT INTO t VALUES (%s) ON DUPLICATE KEY UPDATE a=%s",
    ];

    #[test]
    fn scanner_and_precompiled_regex_recognize_the_same_lexical_inputs() {
        for sql in PROBE_SQL.iter().copied().chain([
            "INSERT INTO t VALUES (ABS(%s))",
            "INSERT INTO t VALUES (%s) AS new()",
            "INSERT INTO t VALUES (%s); SELECT 1",
            "INSERT INTO t VALUES (# %s\n%s)",
        ]) {
            let template = prepared(sql);
            let tokens = template.merge_tokens.unwrap();
            assert_eq!(
                recognize(&tokens, &template.source),
                recognize_regex(&tokens.spans),
                "{sql}"
            );
        }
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

    // This bounded development comparison is not a public performance gate.
    // Both alternatives include exactly the same lexical preparation and SQL
    // ownership, and regex initialization is outside every timed call.
    #[test]
    #[cfg(unix)]
    #[ignore = "bounded release-only implementation-choice measurement"]
    fn compare_recognition_paths() {
        use std::{
            hint::black_box,
            time::{Duration, Instant},
        };
        fn call(sql: &str, regular: bool, assembled: bool) {
            let mut template = prepared(black_box(sql));
            let tokens = template.merge_tokens.take().unwrap();
            let layout = if regular {
                recognize_regex(&tokens.spans)
            } else {
                recognize(&tokens, &template.source)
            };
            if assembled {
                if let Some(layout) = layout {
                    let mut blocks = Blocks::new(&template, &layout, 67108864, 67108864).unwrap();
                    let row = if template.slots() == 0 {
                        b"()".as_slice()
                    } else {
                        b"(7,'Ada')".as_slice()
                    };
                    for _ in 0..100 {
                        assert!(blocks.push(black_box(row)).unwrap());
                    }
                    black_box(blocks.take().unwrap());
                }
            } else {
                black_box(layout);
            }
        }
        fn thread_ns() -> u64 {
            let mut time = libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            };
            assert_eq!(
                // SAFETY: the destination is a valid writable timespec and
                // the OS counter belongs to this synchronous test thread.
                unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut time) },
                0
            );
            u64::try_from(time.tv_sec).unwrap() * 1_000_000_000
                + u64::try_from(time.tv_nsec).unwrap()
        }
        fn elapsed(sql: &str, regular: bool, assembled: bool, n: usize) -> (u64, u64) {
            let cpu = thread_ns();
            let start = Instant::now();
            for _ in 0..n {
                call(sql, regular, assembled);
            }
            let wall = start.elapsed().as_nanos() as u64;
            (wall, thread_ns() - cpu)
        }
        regex();
        let mut read_margin = 0_u64;
        for _ in 0..256 {
            let (wall, cpu) = elapsed(PROBE_SQL[0], false, false, 0);
            read_margin = read_margin.max(wall.abs_diff(cpu));
        }
        // Empirical interface allowance, not an absolute bound on interference.
        let read_margin = read_margin.saturating_mul(2).saturating_add(1000);
        println!(
            "{{\"phase\":\"clock_probe\",\"empirical_read_margin_ns\":{read_margin},\"off_cpu_limit\":0.1,\"target_ns\":2000000,\"group_limit_ns\":250000000,\"pairs_per_scale\":6}}"
        );
        let until = Instant::now() + Duration::from_secs(30);
        for (scene, sql) in PROBE_SQL.iter().enumerate() {
            for assembled in [false, true] {
                for _ in 0..32 {
                    call(sql, false, assembled);
                    call(sql, true, assembled);
                }
                let mut n = 16;
                while elapsed(sql, false, assembled, n).0 < 2_000_000 && n < 1_048_576 {
                    n *= 2;
                }
                for scale in [1, 2] {
                    let mut group = 0;
                    while group < 6 {
                        assert!(
                            Instant::now() < until,
                            "comparison exhausted its 30-second bound"
                        );
                        let order = if group % 2 == 0 {
                            [false, true]
                        } else {
                            [true, false]
                        };
                        let mut samples = [(0_u64, 0_u64); 2];
                        let started = Instant::now();
                        for regular in order {
                            samples[usize::from(regular)] =
                                elapsed(sql, regular, assembled, n * scale);
                        }
                        let valid = started.elapsed() <= Duration::from_millis(250)
                            && samples.iter().all(|(wall, cpu)| {
                                *wall >= 1_000_000
                                    && cpu.saturating_sub(*wall) <= read_margin
                                    && (*wall as f64 - *cpu as f64 + read_margin as f64)
                                        / *wall as f64
                                        <= 0.1
                            });
                        let values = samples.map(|(wall, _)| wall as f64 / (n * scale) as f64);
                        println!(
                            "{{\"scene\":{scene},\"assembled100\":{assembled},\"scale\":{scale},\"group\":{group},\"n\":{},\"valid\":{valid},\"scanner_wall\":{},\"scanner_cpu\":{},\"regex_wall\":{},\"regex_cpu\":{},\"scanner_ns\":{},\"regex_ns\":{},\"ratio\":{}}}",
                            n * scale,
                            samples[0].0,
                            samples[0].1,
                            samples[1].0,
                            samples[1].1,
                            values[0],
                            values[1],
                            values[1] / values[0]
                        );
                        if valid {
                            group += 1;
                        }
                    }
                }
            }
        }
    }
}
