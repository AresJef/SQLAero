//! Native JSON output, independent of connection encoding and SQL syntax.
//!
//! Source recognition and Python ownership stay at the binding boundary. This
//! target consumes shared native facts and writes only the final UTF-8 buffer.

use sqlaero_transcode::buffer::{self, CapacityError};
use sqlaero_transcode::integer::validate_canonical_digits;
use sqlaero_transcode::number;
use sqlaero_transcode::scan::{TextScan, below, equal, scan};
use sqlaero_transcode::stack::StackBuf;
use sqlaero_transcode::structure::DictionaryId;
use sqlaero_transcode::value::{ChunkRef, Consumer, ScalarRef};
use std::ops::Range;
mod chunk;

mod temporal;

/// JSON policy prepared once for the current serialization.
#[derive(Clone, Copy, Debug)]
pub struct Options {
    /// Map nonfinite numeric values to null; reject them when false.
    pub allow_nan: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self { allow_nan: true }
    }
}

/// Find the first byte that needs escaping in a JSON string.
/// The caller owns UTF-8 validation.
pub fn scan_json_text(bytes: &[u8]) -> TextScan {
    scan(
        bytes,
        |word| below(word, 0x20) | equal(word, b'"') | equal(word, b'\\'),
        |byte| matches!(byte, 0x00..=0x1F | b'"' | b'\\'),
    )
}

/// A complete normalized field name which fits in one unescaped write.
pub struct DirectKey(String);

impl DirectKey {
    /// Qualify the already owned name once. Longer or escaped keys retain
    /// their original storage for the caller's normal fragment path.
    /// # Errors
    /// Returns the original name if it needs escaping or bounded fragments.
    pub fn from_name(name: String) -> Result<Self, String> {
        if name.len() >= 256 || scan_json_text(name.as_bytes()) != TextScan::Clean {
            return Err(name);
        }
        Ok(Self(name))
    }

    /// Use the same complete name for diagnostics and duplicate detection.
    pub fn name(&self) -> &str {
        &self.0
    }
}

/// A real JSON target failure, before any output is published.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Recognized native temporal facts exceed the accurate admitted domain.
    #[error("{0}")]
    Range(&'static str),
    /// A source family has no permitted JSON mapping.
    #[error("JSON serialization does not support {0}")]
    Unsupported(&'static str),
    /// The explicit strict-numeric option rejected a nonfinite value.
    #[error("JSON serialization encountered a nonfinite number with allow_nan=False")]
    NonFinite,
    /// The writer was called outside its current structural contract.
    #[error("invalid JSON writer state: {0}")]
    State(&'static str),
    /// The actual output contains too many nested containers.
    #[error("JSON output exceeds 64 nested containers")]
    Depth,
    /// Checked output capacity or an allocation failed.
    #[error(transparent)]
    Capacity(#[from] CapacityError),
}

/// Format one complete JSON token for an unquoted primitive scalar.
///
/// # Errors
/// Rejects nonfinite floats when the configured policy forbids them.
#[inline(always)]
pub fn scalar_token<'a>(
    value: ScalarRef<'_>,
    options: Options,
    int_buf: &'a mut number::IntegerBuffer,
    float_buf: &'a mut number::FloatBuffer,
) -> Result<Option<&'a str>, Error> {
    Ok(Some(match value {
        ScalarRef::Null => "null",
        ScalarRef::Boolean(value) => {
            if value {
                "true"
            } else {
                "false"
            }
        }
        ScalarRef::Signed(value) => int_buf.format(value),
        ScalarRef::Unsigned(value) => int_buf.format(value),
        ScalarRef::Float(value) => Writer::float_text(float_buf, value, &options)?,
        _ => return Ok(None),
    }))
}

enum Frame {
    Array { populated: bool },
    Object { populated: bool, waiting: bool },
}

struct Text {
    remaining: Option<usize>,
    key: bool,
}

struct Integer {
    populated: bool,
    zero: bool,
}

/// One privately owned final JSON document, with fallible growth.
/// Bounded text fragments return control to the caller between writes.
#[derive(Default)]
pub struct Writer {
    limit: Option<usize>,
    output: String,
    frames: Vec<Frame>,
    text: Option<Text>,
    integer: Option<Integer>,
    root: bool,
    failed: bool,
    drained: bool,
    dictionary: Dictionary,
}

#[derive(Default)]
struct Dictionary {
    domains: Vec<(DictionaryId, Vec<Option<String>>)>,
    bytes: usize,
}

impl Dictionary {
    fn get(&self, id: DictionaryId, index: usize) -> Option<&str> {
        self.domains
            .iter()
            .find(|(domain, _)| *domain == id)?
            .1
            .get(index)?
            .as_deref()
    }

    fn remember(&mut self, id: DictionaryId, index: usize, token: &str) {
        const MAX_LABEL: usize = 256;
        const MAX_INDEX: usize = 64;
        const MAX_DOMAINS: usize = 8;
        const MAX_BYTES: usize = 16 * 1024;
        if index >= MAX_INDEX || token.len() > MAX_LABEL || token.len() > MAX_BYTES - self.bytes {
            return;
        }
        let entries = match self.domains.iter().position(|(domain, _)| *domain == id) {
            Some(position) => &mut self.domains[position].1,
            None => {
                if self.domains.len() == MAX_DOMAINS || self.domains.try_reserve(1).is_err() {
                    return;
                }
                self.domains.push((id, Vec::new()));
                let Some((_, entries)) = self.domains.last_mut() else {
                    return;
                };
                entries
            }
        };
        if index >= entries.len() {
            if entries.try_reserve(index + 1 - entries.len()).is_err() {
                return;
            }
            entries.resize_with(index + 1, || None);
        }
        if entries[index].is_none() {
            let mut encoded = String::new();
            if encoded.try_reserve_exact(token.len()).is_ok() {
                encoded.push_str(token);
                self.bytes += token.len();
                entries[index] = Some(encoded);
            }
        }
    }
}

impl Writer {
    /// Start one document without an artificial output-size quota.
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of mandatory one-byte array and object terminators still due.
    #[must_use]
    pub fn pending_terminators(&self) -> usize {
        self.frames.len()
    }

    /// Shortest valid continuation for one more entry, excluding closing delimiters.
    #[must_use]
    pub fn next_entry_minimum(&self) -> &'static str {
        match self.frames.last() {
            Some(Frame::Array { populated: true }) => ",0",
            Some(Frame::Object {
                populated: true,
                waiting: false,
            }) => r#","":0"#,
            Some(Frame::Object {
                populated: false,
                waiting: false,
            }) => r#""":0"#,
            _ => "0",
        }
    }

    /// Bound the pending UTF-8 buffer independently of previously drained bytes.
    pub fn set_pending_limit(&mut self, limit: usize) {
        self.limit = Some(limit);
    }

    /// Return only a complete, successful, independently owned document.
    /// # Errors
    /// Rejects an empty, incomplete or previously failed document.
    pub fn finish(self) -> Result<String, Error> {
        self.complete()?;
        if self.drained {
            return Err(Error::State("document prefix was already consumed"));
        }
        Ok(self.output)
    }

    fn complete(&self) -> Result<(), Error> {
        if self.failed || !self.root || !self.frames.is_empty() || self.fragment_open() {
            return Err(Error::State("document is incomplete or failed"));
        }
        Ok(())
    }

    /// Read the current complete-character UTF-8 fragment without copying it.
    /// A fragment may end inside a JSON value; its consumer retains the prefix
    /// privately until the complete document has successfully finished.
    /// # Errors
    /// A failed writer cannot publish any further fragment.
    pub fn pending_output(&self) -> Result<&str, Error> {
        if self.failed {
            return Err(Error::State("document already failed"));
        }
        Ok(&self.output)
    }

    /// Retire only a successfully consumed fragment, retaining its allocation
    /// and all container/string/integer state for the next native write.
    /// # Errors
    /// Rejects a failed writer instead of resetting or hiding its failure.
    pub fn consume_output(&mut self) -> Result<(), Error> {
        if self.failed {
            return Err(Error::State("document already failed"));
        }
        self.drained |= !self.output.is_empty();
        self.output.clear();
        Ok(())
    }

    /// Finish a fragmented document and return only its unconsumed tail.
    /// The caller owns all earlier fragments and must discard them on failure.
    /// # Errors
    /// Rejects an empty, incomplete or previously failed document.
    pub fn finish_tail(self) -> Result<String, Error> {
        self.complete()?;
        Ok(self.output)
    }

    fn fragment_open(&self) -> bool {
        self.text.is_some() || self.integer.is_some()
    }

    fn perform<T>(
        &mut self,
        action: impl FnOnce(&mut Self) -> Result<T, Error>,
    ) -> Result<T, Error> {
        if self.failed {
            return Err(Error::State("document already failed"));
        }
        let result = action(self);
        self.failed = result.is_err();
        result
    }

    fn append(&mut self, text: &str) -> Result<(), Error> {
        buffer::append_text(&mut self.output, text, self.limit.unwrap_or(usize::MAX))?;
        Ok(())
    }

    fn value_delimiter(&mut self) -> Result<bool, Error> {
        let fragment_open = self.fragment_open();
        Self::slot_delimiter(&mut self.frames, &mut self.root, fragment_open)
    }

    fn slot_delimiter(
        frames: &mut [Frame],
        root: &mut bool,
        fragment_open: bool,
    ) -> Result<bool, Error> {
        if fragment_open {
            return Err(Error::State("a scalar fragment is still open"));
        }
        match frames.last_mut() {
            Some(Frame::Array { populated }) => {
                return Ok(std::mem::replace(populated, true));
            }
            Some(Frame::Object { waiting, .. }) if *waiting => *waiting = false,
            Some(Frame::Object { .. }) => return Err(Error::State("object value has no key")),
            None if *root => return Err(Error::State("document already has a root")),
            None => *root = true,
        }
        Ok(false)
    }

    fn value(&mut self) -> Result<(), Error> {
        if self.value_delimiter()? {
            self.append(",")?;
        }
        Ok(())
    }

    /// Write one already qualified signed value with the usual JSON state and
    /// integer formatting contract.
    /// # Errors
    /// Propagates the original writer state or reservation error.
    #[inline]
    pub fn signed(&mut self, value: i64) -> Result<(), Error> {
        self.perform(|writer| writer.signed_value(value))
    }

    fn signed_value(&mut self, value: i64) -> Result<(), Error> {
        self.raw_scalar(ScalarRef::Signed(value), Options::default())
    }

    #[inline(always)]
    fn raw_scalar(&mut self, value: ScalarRef<'_>, options: Options) -> Result<(), Error> {
        let comma = self.value_delimiter()?;
        let mut integers = number::IntegerBuffer::new();
        let mut floats = number::FloatBuffer::new();
        let text = scalar_token(value, options, &mut integers, &mut floats)?
            .ok_or(Error::State("expected an unquoted scalar"))?;
        Self::append_token(&mut self.output, text, comma, self.limit)
    }

    fn append_token(
        output: &mut String,
        text: &str,
        comma: bool,
        limit: Option<usize>,
    ) -> Result<(), Error> {
        Self::check_capacity(output.len(), text.len() + usize::from(comma), limit)?;
        if !comma {
            return Ok(buffer::append_text(output, text, usize::MAX)?);
        }
        // Reserve the comma and complete token together for populated arrays.
        output
            .try_reserve(text.len() + 1)
            .map_err(CapacityError::Allocation)?;
        output.push(',');
        output.push_str(text);
        Ok(())
    }

    fn begin(&mut self, frame: Frame, opening: &str) -> Result<(), Error> {
        if self.frames.len() >= 64 {
            return Err(Error::Depth);
        }
        self.value()?;
        self.frames
            .try_reserve(1)
            .map_err(CapacityError::Allocation)?;
        self.append(opening)?;
        self.frames.push(frame);
        Ok(())
    }

    /// Begin one actual output array.
    /// # Errors
    /// Returns a depth, structural or allocation failure.
    pub fn array_start(&mut self) -> Result<(), Error> {
        self.perform(|writer| writer.begin(Frame::Array { populated: false }, "["))
    }

    /// Finish the current output array.
    /// # Errors
    /// Rejects mismatched containers or an unfinished string.
    pub fn array_end(&mut self) -> Result<(), Error> {
        self.perform(|writer| {
            if writer.fragment_open() || !matches!(writer.frames.last(), Some(Frame::Array { .. }))
            {
                return Err(Error::State("array end does not match the current value"));
            }
            writer.append("]")?;
            writer.frames.pop();
            Ok(())
        })
    }

    /// Begin one actual output object.
    /// # Errors
    /// Returns a depth, structural or allocation failure.
    pub fn object_start(&mut self) -> Result<(), Error> {
        self.perform(|writer| {
            writer.begin(
                Frame::Object {
                    populated: false,
                    waiting: false,
                },
                "{",
            )
        })
    }

    /// Finish an object after all its keys have values.
    /// # Errors
    /// Rejects mismatched containers, missing values or unfinished strings.
    pub fn object_end(&mut self) -> Result<(), Error> {
        self.perform(|writer| {
            if writer.fragment_open()
                || !matches!(
                    writer.frames.last(),
                    Some(Frame::Object { waiting: false, .. })
                )
            {
                return Err(Error::State(
                    "object end has a missing value or mismatched container",
                ));
            }
            writer.append("}")?;
            writer.frames.pop();
            Ok(())
        })
    }

    fn begin_key(&mut self) -> Result<bool, Error> {
        if self.fragment_open() {
            return Err(Error::State("a scalar fragment is still open"));
        }
        let Some(Frame::Object { populated, waiting }) = self.frames.last_mut() else {
            return Err(Error::State("a key requires an object"));
        };
        if *waiting {
            return Err(Error::State("the preceding key has no value"));
        }
        let comma = *populated;
        *populated = true;
        *waiting = true;
        Ok(comma)
    }

    fn string_start(&mut self, length: Option<usize>, key: bool) -> Result<(), Error> {
        if key {
            if self.begin_key()? {
                self.append(",")?;
            }
        } else {
            self.value()?;
        }
        self.append("\"")?;
        self.text = Some(Text {
            remaining: length,
            key,
        });
        Ok(())
    }

    fn string_fragment(&mut self, value: &str) -> Result<(), Error> {
        let remaining = match self
            .text
            .as_ref()
            .ok_or(Error::State("text fragment has no start"))?
            .remaining
        {
            Some(remaining) => Some(
                remaining
                    .checked_sub(value.len())
                    .ok_or(Error::State("text source length changed"))?,
            ),
            None => None,
        };
        self.escaped(value, scan_json_text(value.as_bytes()))?;
        // No callback or borrow of external mutable storage occurs above.
        if let Some(text) = &mut self.text {
            text.remaining = remaining;
        }
        Ok(())
    }

    fn escaped(&mut self, mut text: &str, mut scan: TextScan) -> Result<(), Error> {
        while let TextScan::FirstEscape(index) = scan {
            // The scanner only stops at ASCII, which is a UTF-8 boundary.
            if index != 0 {
                self.append(&text[..index])?;
            }
            let bytes = &text.as_bytes()[index..];
            let escape =
                Self::ascii_escape(bytes[0]).ok_or(Error::State("invalid escape position"))?;
            let consumed = if let Some(second) = bytes.get(1).copied().and_then(Self::ascii_escape)
            {
                self.append_escape_run(escape, second, &bytes[2..])?
            } else {
                self.append(escape)?;
                1
            };
            text = &text[index + consumed..];
            scan = scan_json_text(text.as_bytes());
        }
        if !text.is_empty() {
            self.append(text)?;
        }
        Ok(())
    }

    #[inline]
    fn ascii_escape(byte: u8) -> Option<&'static str> {
        const CONTROLS: [&str; 32] = [
            "\\u0000", "\\u0001", "\\u0002", "\\u0003", "\\u0004", "\\u0005", "\\u0006", "\\u0007",
            "\\b", "\\t", "\\n", "\\u000b", "\\f", "\\r", "\\u000e", "\\u000f", "\\u0010",
            "\\u0011", "\\u0012", "\\u0013", "\\u0014", "\\u0015", "\\u0016", "\\u0017", "\\u0018",
            "\\u0019", "\\u001a", "\\u001b", "\\u001c", "\\u001d", "\\u001e", "\\u001f",
        ];
        match byte {
            b'"' => Some("\\\""),
            b'\\' => Some("\\\\"),
            0..=31 => Some(CONTROLS[usize::from(byte)]),
            _ => None,
        }
    }

    /// Combine short ASCII escapes inside this already bounded input fragment.
    #[inline(never)]
    fn append_escape_run(
        &mut self,
        first: &'static str,
        second: &'static str,
        rest: &[u8],
    ) -> Result<usize, Error> {
        const CAPACITY: usize = 192;
        let mut buffer = StackBuf::<CAPACITY>::new();
        let mut consumed = 0;
        let escapes = [first, second]
            .into_iter()
            .chain(rest.iter().copied().map_while(Self::ascii_escape));
        for escape in escapes {
            if buffer.len() + escape.len() > CAPACITY {
                self.append(buffer.as_str())?;
                buffer = StackBuf::new();
            }
            buffer.push_str(escape)?;
            consumed += 1;
        }
        self.append(buffer.as_str())?;
        Ok(consumed)
    }

    fn string_end(&mut self) -> Result<(), Error> {
        let Some(Text { remaining, key }) = self.text else {
            return Err(Error::State("text end has an incomplete or missing source"));
        };
        if remaining.is_some_and(|remaining| remaining != 0) {
            return Err(Error::State("text source is incomplete"));
        }
        self.append(if key { "\":" } else { "\"" })?;
        self.text = None;
        Ok(())
    }

    /// Begin a key using its complete UTF-8 byte length.
    /// Name admission and duplicate detection occur before this target call.
    /// # Errors
    /// Returns an invalid object state or allocation failure.
    pub fn key_start(&mut self, utf8_len: usize) -> Result<(), Error> {
        self.perform(|writer| writer.string_start(Some(utf8_len), true))
    }

    /// Write a small, already admitted full key without truncating at NUL.
    /// Long-name adapters use key_start and bounded text fragments instead.
    /// # Errors
    /// Returns a structural or allocation failure.
    pub fn key(&mut self, value: &str) -> Result<(), Error> {
        self.perform(|writer| writer.quoted(value, true, scan_json_text(value.as_bytes())))
    }

    /// Write a prequalified name, reusing the same object state as other keys.
    /// # Errors
    /// Returns a structural or allocation failure.
    pub fn direct_key(&mut self, key: &DirectKey) -> Result<(), Error> {
        self.perform(|writer| writer.quoted(key.name(), true, TextScan::Clean))
    }

    fn temporal(&mut self, text: temporal::Formatter) -> Result<(), Error> {
        self.unescaped_string(text.as_str())
    }

    /// Reserve and append a canonical UUID with its full JSON delimiter.
    #[inline(never)]
    fn uuid(&mut self, value: u128) -> Result<(), Error> {
        let uuid = sqlaero_transcode::identifier::UuidText::new(value);
        self.unescaped_string(uuid.as_str())
    }

    fn unescaped_string(&mut self, text: &str) -> Result<(), Error> {
        self.quoted(text, false, TextScan::Clean)
    }

    fn quoted(&mut self, text: &str, key: bool, scan: TextScan) -> Result<(), Error> {
        let comma = if key {
            self.begin_key()?
        } else {
            self.value_delimiter()?
        };
        let suffix = if key { "\":" } else { "\"" };
        if scan == TextScan::Clean {
            self.reserve(text.len() + 1 + suffix.len() + usize::from(comma))?;
            if comma {
                self.output.push(',');
            }
            self.output.push('"');
            self.output.push_str(text);
            self.output.push_str(suffix);
        } else {
            self.append(if comma { ",\"" } else { "\"" })?;
            self.escaped(text, scan)?;
            self.append(suffix)?;
        }
        Ok(())
    }

    fn check_capacity(
        current: usize,
        additional: usize,
        limit: Option<usize>,
    ) -> Result<(), Error> {
        if let Some(limit) = limit {
            let required = current.saturating_add(additional);
            if required > limit {
                return Err(CapacityError::Limit { required, limit }.into());
            }
        }
        Ok(())
    }

    fn reserve(&mut self, length: usize) -> Result<(), Error> {
        Self::check_capacity(self.output.len(), length, self.limit)?;
        self.output
            .try_reserve(length)
            .map_err(CapacityError::Allocation)?;
        Ok(())
    }

    // Keep text qualification out of the shared scalar dispatch body.
    #[inline(never)]
    fn string_value(&mut self, value: &str) -> Result<(), Error> {
        self.quoted(value, false, scan_json_text(value.as_bytes()))
    }

    /// Start an exact integer with no bit-length hint.
    /// # Errors
    /// Propagates an actual writer-state or output-capacity error.
    pub fn integer_start(&mut self, negative: bool) -> Result<(), Error> {
        Consumer::integer_start(self, negative, None, &Options::default())
    }

    /// Append ASCII magnitude digits from a byte slice.
    /// # Errors
    /// Rejects invalid, empty or noncanonical digit blocks.
    pub fn integer_fragment(&mut self, digits: &[u8]) -> Result<(), Error> {
        match std::str::from_utf8(digits) {
            Ok(digits) => Consumer::integer_fragment(self, digits, &Options::default()),
            Err(_) => self.perform(|_| Err(Error::State("invalid integer digit fragment"))),
        }
    }

    /// Finish the current exact integer.
    /// # Errors
    /// Rejects an empty or mismatched integer boundary.
    pub fn integer_end(&mut self) -> Result<(), Error> {
        Consumer::integer_end(self, &Options::default())
    }
}

impl Consumer for Writer {
    type Context = Options;
    type Error = Error;

    fn write(&mut self, value: ScalarRef<'_>, options: &Options) -> Result<(), Error> {
        self.perform(|writer| match value {
            ScalarRef::Signed(value) => writer.signed_value(value),
            ScalarRef::Text(value) => writer.string_value(value),
            ScalarRef::Bytes(_) => Err(Error::Unsupported("binary")),
            ScalarRef::Decimal {
                negative,
                digits,
                exponent,
            } => {
                use sqlaero_transcode::decimal::Render;
                let header = digits.inspect(negative, exponent).map_err(Error::Range)?;
                if let Some(layout) = writer.decimal_start(header, options)? {
                    let mut render = Render::new(digits, layout).map_err(Error::Range)?;
                    render.write_all::<4096, Error>(|chunk| {
                        let text = std::str::from_utf8(chunk)
                            .map_err(|_| Error::State("decimal renderer emitted non-ASCII"))?;
                        writer.decimal_fragment(text, options)
                    })?;
                    writer.decimal_end(options)?;
                }
                Ok(())
            }
            ScalarRef::Uuid(value) => writer.uuid(value),
            ScalarRef::Date(date) => {
                writer.temporal(temporal::Formatter::calendar(date, None, None)?)
            }
            ScalarRef::Datetime {
                date,
                clock,
                offset_micros,
            } => writer.temporal(temporal::Formatter::calendar(
                date,
                Some(clock),
                offset_micros,
            )?),
            ScalarRef::Time {
                clock,
                offset_micros,
            } => writer.temporal(temporal::Formatter::time(clock, offset_micros)?),
            ScalarRef::Duration(micros) => writer.temporal(temporal::Formatter::duration(micros)?),
            ScalarRef::Ticks {
                value,
                unit,
                multiplier,
                kind,
            } => {
                let value = sqlaero_transcode::temporal::decompose(value, unit, multiplier, kind)
                    .map_err(temporal::source_error)?;
                writer.temporal(temporal::Formatter::native(value)?)
            }
            ScalarRef::UtcTicks {
                value,
                unit,
                multiplier,
                offset_micros,
            } => {
                let offset = offset_micros.ok_or(Error::State(
                    "aware datetime source did not acquire its requested local offset",
                ))?;
                writer.temporal(temporal::Formatter::utc_ticks(
                    value, unit, multiplier, offset,
                )?)
            }
            ScalarRef::ClockTicks {
                value,
                unit,
                multiplier,
            } => {
                let value = sqlaero_transcode::temporal::decompose_clock(value, unit, multiplier)
                    .map_err(temporal::source_error)?;
                writer.temporal(temporal::Formatter::native(value)?)
            }
            ScalarRef::DateDays(value) => {
                let value = sqlaero_transcode::temporal::decompose_date(value)
                    .map_err(temporal::source_error)?;
                writer.temporal(temporal::Formatter::native(value)?)
            }
            ScalarRef::Null => writer.raw_scalar(ScalarRef::Null, *options),
            ScalarRef::Boolean(value) => writer.raw_scalar(ScalarRef::Boolean(value), *options),
            ScalarRef::Unsigned(value) => writer.raw_scalar(ScalarRef::Unsigned(value), *options),
            ScalarRef::Float(value) => writer.raw_scalar(ScalarRef::Float(value), *options),
        })
    }

    fn write_chunk(&mut self, chunk: ChunkRef<'_>, options: &Options) -> Result<(), Error> {
        self.write_chunk_window(chunk, 0..chunk.len(), options)
            .map_err(|(_, error)| error)
    }

    fn write_dict_cached(
        &mut self,
        dict: DictionaryId,
        index: usize,
        _: &Options,
    ) -> Result<bool, Error> {
        self.perform(|writer| {
            let Some(token) = writer.dictionary.get(dict, index) else {
                return Ok(false);
            };
            let fragment_open = writer.text.is_some() || writer.integer.is_some();
            let comma = Self::slot_delimiter(&mut writer.frames, &mut writer.root, fragment_open)?;
            Self::append_token(&mut writer.output, token, comma, writer.limit)?;
            Ok(true)
        })
    }

    fn write_dict_text(
        &mut self,
        dict: DictionaryId,
        index: usize,
        text: &str,
        _: &Options,
    ) -> Result<(), Error> {
        self.perform(|writer| {
            let start = writer.output.len();
            writer.string_value(text)?;
            let token = &writer.output[start..];
            writer
                .dictionary
                .remember(dict, index, token.strip_prefix(',').unwrap_or(token));
            Ok(())
        })
    }

    fn integer_start(
        &mut self,
        negative: bool,
        _: Option<usize>,
        _: &Options,
    ) -> Result<(), Error> {
        self.perform(|writer| {
            writer.value()?;
            if negative {
                writer.append("-")?;
            }
            writer.integer = Some(Integer {
                populated: false,
                zero: false,
            });
            Ok(())
        })
    }

    fn integer_fragment(&mut self, ascii: &str, _: &Options) -> Result<(), Error> {
        self.perform(|writer| {
            let Some(integer) = writer.integer.as_ref() else {
                return Err(Error::State("integer fragment has no active integer"));
            };
            let zero = validate_canonical_digits(integer.populated, integer.zero, ascii)
                .map_err(Error::State)?;
            writer.append(ascii)?;
            writer.integer = Some(Integer {
                populated: true,
                zero,
            });
            Ok(())
        })
    }

    fn integer_end(&mut self, _: &Options) -> Result<(), Error> {
        self.perform(|writer| {
            if !matches!(
                writer.integer,
                Some(Integer {
                    populated: true,
                    ..
                })
            ) {
                return Err(Error::State("integer end has no complete integer"));
            }
            writer.integer = None;
            Ok(())
        })
    }

    fn decimal_start(
        &mut self,
        header: sqlaero_transcode::decimal::Header,
        options: &Options,
    ) -> Result<Option<sqlaero_transcode::decimal::Layout>, Error> {
        self.perform(|writer| {
            use sqlaero_transcode::decimal::{Layout, Notation};
            if header.category().is_some() {
                if !options.allow_nan {
                    return Err(Error::NonFinite);
                }
                writer.value()?;
                writer.append("null")?;
                return Ok(None);
            }
            let notation = if header.exponent() <= 0 && header.adjusted() >= -6 {
                Notation::Plain
            } else {
                Notation::Scientific
            };
            let layout = Layout::new(header, notation).map_err(Error::Range)?;
            writer.string_start(Some(layout.len()), false)?;
            Ok(Some(layout))
        })
    }
    fn decimal_fragment(&mut self, ascii: &str, _: &Options) -> Result<(), Error> {
        self.perform(|writer| writer.string_fragment(ascii))
    }
    fn decimal_end(&mut self, _: &Options) -> Result<(), Error> {
        self.perform(Self::string_end)
    }

    fn text_start(&mut self, length: Option<usize>, _: &Options) -> Result<(), Error> {
        self.perform(|writer| writer.string_start(length, false))
    }
    fn text_fragment(&mut self, value: &str, _: &Options) -> Result<(), Error> {
        self.perform(|writer| writer.string_fragment(value))
    }
    fn text_end(&mut self, _: &Options) -> Result<(), Error> {
        self.perform(Self::string_end)
    }
    fn bytes_start(&mut self, _: usize, _: &Options) -> Result<(), Error> {
        self.perform(|_| Err(Error::Unsupported("binary")))
    }
    fn bytes_fragment(&mut self, _: &[u8], _: &Options) -> Result<(), Error> {
        self.perform(|_| Err(Error::Unsupported("binary")))
    }
    fn bytes_end(&mut self, _: &Options) -> Result<(), Error> {
        self.perform(|_| Err(Error::Unsupported("binary")))
    }
}

#[cfg(test)]
mod integer_stream_tests {
    use super::*;

    #[test]
    fn consumer_writes_a_negative_integer_beyond_the_sql_width() {
        let mut writer = Writer::new();
        let consumer: &mut dyn Consumer<Context = Options, Error = Error> = &mut writer;
        let options = Options::default();
        let digits = "1234567890".repeat(100);
        consumer.integer_start(true, Some(3319), &options).unwrap();
        for fragment in [&digits[..150], &digits[150..]] {
            consumer.integer_fragment(fragment, &options).unwrap();
        }
        consumer.integer_end(&options).unwrap();
        assert_eq!(writer.finish().unwrap(), format!("-{digits}"));
    }

    #[test]
    fn consumer_rejects_invalid_digits_and_incomplete_integers() {
        let options = Options::default();
        for ascii in ["", "01", "1é", "-2"] {
            let mut writer = Writer::new();
            Consumer::integer_start(&mut writer, false, None, &options).unwrap();
            assert!(Consumer::integer_fragment(&mut writer, ascii, &options).is_err());
            assert!(writer.finish().is_err());
        }
        let mut writer = Writer::new();
        Consumer::integer_start(&mut writer, true, None, &options).unwrap();
        assert!(Consumer::integer_end(&mut writer, &options).is_err());
        assert!(writer.finish().is_err());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scalar_tokens_match_json_writer() {
        let cases = [
            (ScalarRef::Null, "null"),
            (ScalarRef::Boolean(true), "true"),
            (ScalarRef::Boolean(false), "false"),
            (ScalarRef::Signed(i64::MIN), "-9223372036854775808"),
            (ScalarRef::Unsigned(u64::MAX), "18446744073709551615"),
            (ScalarRef::Float(0.1), "0.1"),
            (ScalarRef::Float(-0.0), "-0.0"),
            (ScalarRef::Float(f64::INFINITY), "null"),
            (ScalarRef::Float(f64::NEG_INFINITY), "null"),
            (ScalarRef::Float(f64::NAN), "null"),
        ];
        let options = Options::default();
        let mut integers = number::IntegerBuffer::new();
        let mut floats = number::FloatBuffer::new();
        for (value, expected) in cases {
            assert_eq!(
                scalar_token(value, options, &mut integers, &mut floats).unwrap(),
                Some(expected)
            );
            let mut writer = Writer::new();
            writer.write(value, &options).unwrap();
            assert_eq!(writer.finish().unwrap(), expected);
        }
        for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(matches!(
                scalar_token(
                    ScalarRef::Float(value),
                    Options { allow_nan: false },
                    &mut integers,
                    &mut floats,
                ),
                Err(Error::NonFinite)
            ));
        }
        for value in [ScalarRef::Text("text"), ScalarRef::Bytes(b"bytes")] {
            assert_eq!(
                scalar_token(value, options, &mut integers, &mut floats).unwrap(),
                None
            );
        }
    }
}
