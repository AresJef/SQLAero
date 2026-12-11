//! Borrowed native scalar facts and immediate target consumption.
//!
//! This module has no Python, SQL, encoding or session dependency. A consumer
//! must finish using each borrowed fact before the call returns. Keeping bytes
//! for a later call requires an independently owned destination.

use crate::structure::DictionaryId;
use crate::temporal::{Clock, Date, TimeKind, TimeUnit};

/// One native scalar, without a formatted SQL or JSON representation.
/// Target-specific limits and spelling are deliberately absent.
#[derive(Debug, Clone, Copy)]
pub enum ScalarRef<'a> {
    /// An explicit null or an already classified source missing value.
    Null,
    /// The actual boolean value.
    Boolean(bool),
    /// An exact signed native-width integer.
    Signed(i64),
    /// An exact unsigned native-width integer.
    Unsigned(u64),
    /// Actual UUID bits, without a target's binary or textual representation.
    Uuid(u128),
    /// Original binary64 bits, including negative zero and nonfinite values.
    Float(f64),
    /// Exact coefficient and exponent, retaining scale and signed zero.
    Decimal {
        /// Original sign.
        negative: bool,
        /// Original coefficient digits in the source's native digit storage.
        digits: crate::decimal::Digits<'a>,
        /// Original base-ten exponent.
        exponent: i64,
    },
    /// Valid UTF-8 text. Source surrogate validation belongs to the adapter.
    Text(&'a str),
    /// Source binary bytes; a target may reject binary rather than stringify it.
    Bytes(&'a [u8]),
    /// Calendar date fields.
    Date(Date),
    /// Calendar datetime fields of a microsecond-resolution source.
    Datetime {
        /// Calendar fields.
        date: Date,
        /// Full source clock fields.
        clock: Clock,
        /// Actual UTC offset from the required source protocol, if aware.
        /// The original local calendar fields above have not been shifted.
        offset_micros: Option<i128>,
    },
    /// Local clock fields of a microsecond-resolution source.
    Time {
        /// Actual local clock fields.
        clock: Clock,
        /// Actual optional offset, acquired only when the target requires it.
        offset_micros: Option<i128>,
    },
    /// Exact signed microseconds from a source with that native resolution.
    Duration(i128),
    /// Original temporal storage, without truncation or range clipping.
    Ticks {
        /// Actual signed source ticks after its validity check.
        value: i64,
        /// Original source unit.
        unit: TimeUnit,
        /// Original positive unit multiplier.
        multiplier: u64,
        /// Calendar datetime or duration source semantics.
        kind: TimeKind,
    },
    /// Datetime storage is a UTC instant. The source's actual local offset is
    /// acquired only for targets needing the original local representation;
    /// None means not requested, rather than a naive datetime or zero offset.
    UtcTicks {
        /// Actual source UTC epoch ticks.
        value: i64,
        /// Original fixed unit.
        unit: TimeUnit,
        /// Original positive multiplier.
        multiplier: u64,
        /// Actual local offset, when requested from the source protocol.
        offset_micros: Option<i128>,
    },
    /// Original clock storage, without a target's day-range interpretation.
    ClockTicks {
        /// Actual signed source ticks.
        value: i64,
        /// Original source unit.
        unit: TimeUnit,
        /// Original positive unit multiplier.
        multiplier: u64,
    },
    /// Signed Gregorian day count relative to the Unix epoch.
    DateDays(i64),
}

/// Borrowed source validity, where a true value or set bit marks a present value.
#[derive(Debug, Clone, Copy)]
pub enum Validity<'a> {
    /// One boolean per source value.
    Bools(&'a [bool]),
    /// Packed LSB-first bits and the bit offset of the first source value.
    Bitmap(&'a [u8], usize),
}

impl Validity<'_> {
    /// Report whether the indexed source value is present.
    /// An index outside the borrowed storage returns false.
    pub fn is_valid(self, index: usize) -> bool {
        match self {
            Self::Bools(values) => values.get(index).copied().unwrap_or(false),
            Self::Bitmap(bytes, offset) => offset.checked_add(index).is_some_and(|bit| {
                bytes
                    .get(bit / 8)
                    .is_some_and(|byte| byte & (1 << (bit % 8)) != 0)
            }),
        }
    }

    /// Check that the first `len` positions are backed by the borrowed storage.
    /// An empty bitmap window may start at the end of the storage.
    pub fn covers(self, len: usize) -> bool {
        match self {
            Self::Bools(values) => len <= values.len(),
            Self::Bitmap(bytes, offset) => match len.checked_sub(1) {
                Some(last) => offset
                    .checked_add(last)
                    .is_some_and(|bit| bit / 8 < bytes.len()),
                None => offset.div_ceil(8) <= bytes.len(),
            },
        }
    }
}

/// A checked arithmetic progression whose values all fit in `i64`.
#[derive(Debug, Clone, Copy)]
pub struct ChunkRange {
    start: i64,
    step: i64,
    len: usize,
}

impl ChunkRange {
    /// Return the original start, step and length for a whole-block consumer.
    pub fn parts(self) -> (i64, i64, usize) {
        (self.start, self.step, self.len)
    }
}

/// Borrowed native values paired with validity covering the entire slice.
#[derive(Debug, Clone, Copy)]
pub struct MaskedSlice<'a, T> {
    values: &'a [T],
    validity: Validity<'a>,
}

impl<'a, T> MaskedSlice<'a, T> {
    /// Borrow the values and their validity for a whole-block consumer.
    pub fn parts(&self) -> (&'a [T], Validity<'a>) {
        (self.values, self.validity)
    }

    /// Visit the logical values in source order, yielding `None` for each
    /// invalid position without reading its payload.
    pub fn iter(&self) -> impl ExactSizeIterator<Item = Option<T>> + use<'a, T>
    where
        T: Copy,
    {
        let slice = *self;
        (0..slice.values.len()).map(move |index| slice.value(index))
    }

    fn new(values: &'a [T], validity: Validity<'a>) -> Option<Self> {
        validity
            .covers(values.len())
            .then_some(Self { values, validity })
    }

    fn value(&self, index: usize) -> Option<T>
    where
        T: Copy,
    {
        self.validity.is_valid(index).then(|| self.values[index])
    }
}

/// One bounded block of native values in source order.
/// Construct ranges and masked blocks with the checked constructors.
#[derive(Debug, Clone, Copy)]
pub enum ChunkRef<'a> {
    /// Signed native-width integers.
    I64(&'a [i64]),
    /// Unsigned native-width integers.
    U64(&'a [u64]),
    /// Original binary64 values.
    F64(&'a [f64]),
    /// Native boolean values.
    Bool(&'a [bool]),
    /// An arithmetic progression in which every element fits in `i64`.
    Range(ChunkRange),
    /// Signed integers paired with their source validity.
    MaskedI64(MaskedSlice<'a, i64>),
    /// Unsigned integers paired with their source validity.
    MaskedU64(MaskedSlice<'a, u64>),
    /// Binary64 values paired with their source validity.
    MaskedF64(MaskedSlice<'a, f64>),
    /// Boolean values paired with their source validity.
    MaskedBool(MaskedSlice<'a, bool>),
}

impl<'a> ChunkRef<'a> {
    /// Construct a range, returning `None` if its last value is outside `i64`.
    pub fn range(start: i64, step: i64, len: usize) -> Option<Self> {
        if let Some(last) = len.checked_sub(1) {
            i64::try_from(range_value(start, step, last)).ok()?;
        }
        Some(Self::Range(ChunkRange { start, step, len }))
    }

    /// Borrow signed values, returning `None` if validity does not cover them.
    pub fn masked_i64(values: &'a [i64], validity: Validity<'a>) -> Option<Self> {
        MaskedSlice::new(values, validity).map(Self::MaskedI64)
    }

    /// Borrow unsigned values, returning `None` if validity does not cover them.
    pub fn masked_u64(values: &'a [u64], validity: Validity<'a>) -> Option<Self> {
        MaskedSlice::new(values, validity).map(Self::MaskedU64)
    }

    /// Borrow binary64 values, returning `None` if validity does not cover them.
    pub fn masked_f64(values: &'a [f64], validity: Validity<'a>) -> Option<Self> {
        MaskedSlice::new(values, validity).map(Self::MaskedF64)
    }

    /// Borrow boolean values, returning `None` if validity does not cover them.
    pub fn masked_bool(values: &'a [bool], validity: Validity<'a>) -> Option<Self> {
        MaskedSlice::new(values, validity).map(Self::MaskedBool)
    }

    /// Return the number of logical values, including masked positions.
    pub fn len(self) -> usize {
        match self {
            Self::I64(values) => values.len(),
            Self::U64(values) => values.len(),
            Self::F64(values) => values.len(),
            Self::Bool(values) => values.len(),
            Self::Range(range) => range.len,
            Self::MaskedI64(slice) => slice.values.len(),
            Self::MaskedU64(slice) => slice.values.len(),
            Self::MaskedF64(slice) => slice.values.len(),
            Self::MaskedBool(slice) => slice.values.len(),
        }
    }

    /// Report whether this block contains zero logical values.
    pub fn is_empty(self) -> bool {
        self.len() == 0
    }

    /// Visit each logical value in order, yielding null without reading a masked payload.
    pub fn iter(self) -> impl ExactSizeIterator<Item = ScalarRef<'a>> {
        (0..self.len()).map(move |index| match self {
            Self::I64(values) => ScalarRef::Signed(values[index]),
            Self::U64(values) => ScalarRef::Unsigned(values[index]),
            Self::F64(values) => ScalarRef::Float(values[index]),
            Self::Bool(values) => ScalarRef::Boolean(values[index]),
            Self::Range(range) => {
                // The constructor checks the endpoint, and the progression is monotonic.
                ScalarRef::Signed(range_value(range.start, range.step, index) as i64)
            }
            Self::MaskedI64(slice) => slice
                .value(index)
                .map_or(ScalarRef::Null, ScalarRef::Signed),
            Self::MaskedU64(slice) => slice
                .value(index)
                .map_or(ScalarRef::Null, ScalarRef::Unsigned),
            Self::MaskedF64(slice) => slice.value(index).map_or(ScalarRef::Null, ScalarRef::Float),
            Self::MaskedBool(slice) => slice
                .value(index)
                .map_or(ScalarRef::Null, ScalarRef::Boolean),
        })
    }
}

fn range_value(start: i64, step: i64, index: usize) -> i128 {
    // Even the sum of an i64 and an i64 times a u64 fits in i128.
    i128::from(start) + i128::from(step) * index as i128
}

/// Immediate consumption of scalars, bounded native blocks or fragments of one value.
/// Concrete targets choose their own context and actual error type.
pub trait Consumer {
    /// Prepared target policy, independent of source recognition.
    type Context;
    /// The actual target failure, without an implicit fallback conversion.
    type Error;

    /// Consume one borrowed scalar immediately.
    /// # Errors
    /// Returns the target's actual policy, encoding or capacity failure.
    fn write(&mut self, value: ScalarRef<'_>, context: &Self::Context) -> Result<(), Self::Error>;

    /// Consume a native block in source order using scalar semantics by default.
    ///
    /// # Errors
    /// Returns the first target failure and leaves any earlier successful writes in place.
    fn write_chunk(
        &mut self,
        chunk: ChunkRef<'_>,
        context: &Self::Context,
    ) -> Result<(), Self::Error> {
        for value in chunk.iter() {
            self.write(value, context)?;
        }
        Ok(())
    }

    /// Try to write a previously cached dictionary entry without acquiring its text.
    /// `Ok(true)` means the value was consumed; `Ok(false)` leaves the output unchanged.
    /// An override may reuse an entry only under the applicable target context.
    ///
    /// # Errors
    /// Returns the actual target failure while writing a cache hit.
    fn write_dict_cached(
        &mut self,
        _dict: DictionaryId,
        _index: usize,
        _context: &Self::Context,
    ) -> Result<bool, Self::Error> {
        Ok(false)
    }

    /// Write the resolved text of a dictionary entry after a cache miss.
    /// An override can retain its own representation under this identity and context.
    ///
    /// # Errors
    /// Returns the actual target failure while writing the text.
    fn write_dict_text(
        &mut self,
        _dict: DictionaryId,
        _index: usize,
        text: &str,
        context: &Self::Context,
    ) -> Result<(), Self::Error> {
        self.write(ScalarRef::Text(text), context)
    }

    /// Begin one exact integer with its sign and optional magnitude bit length.
    /// # Errors
    /// Returns the target's admission, state or capacity failure.
    fn integer_start(
        &mut self,
        negative: bool,
        bit_len: Option<usize>,
        context: &Self::Context,
    ) -> Result<(), Self::Error>;

    /// Consume a nonempty block of ASCII magnitude digits in source order.
    /// The complete magnitude has no leading zero unless it is exactly zero.
    /// # Errors
    /// Returns the target's digit, state or capacity failure.
    fn integer_fragment(
        &mut self,
        ascii_digits: &str,
        context: &Self::Context,
    ) -> Result<(), Self::Error>;

    /// Finish the current integer after its last digit.
    /// # Errors
    /// Returns an incomplete value, state or destination failure.
    fn integer_end(&mut self, context: &Self::Context) -> Result<(), Self::Error>;

    /// Select decimal notation/policy and begin one value. None means that the
    /// target completely consumed a nonfinite fact (for example as null).
    /// # Errors
    /// Returns an actual target admission, state or capacity failure.
    fn decimal_start(
        &mut self,
        header: crate::decimal::Header,
        context: &Self::Context,
    ) -> Result<Option<crate::decimal::Layout>, Self::Error>;
    /// Consume a bounded ASCII fragment produced by the shared decimal renderer.
    /// # Errors
    /// Returns the actual destination or state failure.
    fn decimal_fragment(&mut self, ascii: &str, context: &Self::Context)
    -> Result<(), Self::Error>;
    /// Finish exactly the current decimal without changing its numeric category.
    /// # Errors
    /// Returns an incomplete value, state or destination failure.
    fn decimal_end(&mut self, context: &Self::Context) -> Result<(), Self::Error>;

    /// Begin one text value, with its exact UTF-8 size when already known.
    /// None permits one-pass bounded conversion of immutable source codepoints;
    /// the adapter must still consume the whole original source exactly once.
    /// # Errors
    /// Returns an actual preparation or destination failure.
    fn text_start(
        &mut self,
        utf8_len: Option<usize>,
        context: &Self::Context,
    ) -> Result<(), Self::Error>;
    /// Consume a complete-character fragment before the borrow expires.
    /// # Errors
    /// Returns an actual conversion or destination failure.
    fn text_fragment(&mut self, text: &str, context: &Self::Context) -> Result<(), Self::Error>;
    /// End the current text value.
    /// # Errors
    /// Returns an actual finalization failure.
    fn text_end(&mut self, context: &Self::Context) -> Result<(), Self::Error>;
    /// Begin one source binary value.
    /// # Errors
    /// Returns an actual policy or destination failure.
    fn bytes_start(&mut self, length: usize, context: &Self::Context) -> Result<(), Self::Error>;
    /// Consume a bounded fragment of the current binary value.
    /// # Errors
    /// Returns an actual policy or destination failure.
    fn bytes_fragment(&mut self, bytes: &[u8], context: &Self::Context) -> Result<(), Self::Error>;
    /// End the current binary value.
    /// # Errors
    /// Returns an actual finalization failure.
    fn bytes_end(&mut self, context: &Self::Context) -> Result<(), Self::Error>;
}
