//! Bounded JSON fragments compose with a native text destination at the boundary.
//!
//! No Python protocol or signal handler runs while borrowed native facts are
//! being written. The existing source driver retains all original work checks.

use crate::errors;
use pyo3::exceptions::{PyTypeError, PyValueError};
use pyo3::prelude::*;
use sqlaero_core::json::{DirectKey, Error, Options, Writer};
use sqlaero_transcode::decimal::{Header, Layout};
use sqlaero_transcode::structure::DictionaryId;
use sqlaero_transcode::value::{ChunkRef, Consumer, ScalarRef};
use std::ops::Range;

use sqlaero_transcode::buffer::CapacityError;

#[derive(Clone, Copy)]
pub(crate) struct BufferLimit {
    pub(crate) bytes: usize,
    pub(crate) limit: usize,
}

impl BufferLimit {
    const UNLIMITED: Self = Self {
        bytes: usize::MAX,
        limit: usize::MAX,
    };

    // Exceeding the conservative scratch bound proves at least one
    // destination byte over quota, regardless of the source encoding.
    pub(super) fn translate(self, error: CapacityError) -> CapacityError {
        match error {
            CapacityError::Limit { .. } => CapacityError::Limit {
                required: self.limit.saturating_add(1),
                limit: self.limit,
            },
            other => other,
        }
    }
}

pub(crate) trait Utf8Sink {
    type Error;
    const BUFFERED: bool = false;

    fn capacity_error(py: Python<'_>, error: sqlaero_transcode::buffer::CapacityError) -> PyErr;
    fn state_error(py: Python<'_>, message: &'static str) -> PyErr;
    fn refresh_window(&mut self, _reserved: usize) -> Option<usize> {
        None
    }
    fn covers(&self, _width: usize, _reserved: usize) -> bool {
        false
    }
    fn unsettled_start(&self) -> Option<usize> {
        None
    }
    fn numeric_room(&self) -> Option<usize> {
        None
    }
    fn buffer_limit(&self) -> BufferLimit {
        BufferLimit::UNLIMITED
    }
    fn measure(&mut self, _: &str) -> Result<usize, Self::Error> {
        Ok(0)
    }
    fn check(&self, _: usize) -> Result<(), Self::Error> {
        Ok(())
    }
    fn observe(&mut self, _delta: &str, _terminators: usize) -> Result<(), Self::Error> {
        Ok(())
    }
    fn should_flush(&self, _length: usize) -> bool {
        false
    }
    fn flush(&mut self, fragment: &str, terminators: usize) -> Result<(), Self::Error>;
    fn write_fragment(&mut self, fragment: &str) -> Result<(), Self::Error>;
    fn into_python_error(py: Python<'_>, error: Self::Error) -> PyErr;
}

pub(super) struct BufferedSink;

impl Utf8Sink for BufferedSink {
    type Error = std::convert::Infallible;
    const BUFFERED: bool = true;

    fn capacity_error(py: Python<'_>, _: sqlaero_transcode::buffer::CapacityError) -> PyErr {
        errors::memory_error(py)
    }
    fn state_error(py: Python<'_>, message: &'static str) -> PyErr {
        errors::builtin_message::<pyo3::exceptions::PyRuntimeError>(py, message)
    }
    fn flush(&mut self, _: &str, _: usize) -> Result<(), Self::Error> {
        Ok(())
    }
    fn write_fragment(&mut self, _: &str) -> Result<(), Self::Error> {
        Ok(())
    }

    fn into_python_error(_: Python<'_>, error: Self::Error) -> PyErr {
        match error {}
    }
}

pub(super) enum OutputError<E> {
    Json(Error),
    Sink(E),
}

impl<E> OutputError<E> {
    pub(super) fn python<S: Utf8Sink<Error = E>>(self, py: Python<'_>) -> PyErr {
        let error = match self {
            Self::Json(error) => error,
            Self::Sink(error) => return S::into_python_error(py, error),
        };
        json_error::<S>(py, error)
    }
}

pub(super) fn json_error<S: Utf8Sink>(py: Python<'_>, error: Error) -> PyErr {
    match error {
        Error::Unsupported(name) => errors::builtin_format::<PyTypeError>(
            py,
            format_args!("JSON serialization does not support {name}"),
        ),
        Error::NonFinite | Error::Depth | Error::Range(_) => {
            errors::builtin_format::<PyValueError>(py, format_args!("{error}"))
        }
        Error::Capacity(error) => S::capacity_error(py, error),
        Error::State(message) => S::state_error(py, message),
    }
}

impl<E> From<Error> for OutputError<E> {
    fn from(error: Error) -> Self {
        Self::Json(error)
    }
}

/// The same traversal either retains its document or drains UTF-8 fragments.
pub(super) struct Output<'a, S: Utf8Sink = BufferedSink> {
    writer: Writer,
    pub(super) reserved: usize,
    stream: Option<&'a mut S>,
    pub(super) label: Option<(DictionaryId, usize)>,
}

// Keep the buffered layout at the size of its original four fields.
const _: () = assert!(
    size_of::<Output<'_, BufferedSink>>()
        == size_of::<(
            Writer,
            usize,
            Option<&mut BufferedSink>,
            Option<(DictionaryId, usize)>
        )>()
);

macro_rules! structural {
    ($name:ident, $width:expr $(, $argument:ident: $kind:ty)*) => {
        pub(super) fn $name(&mut self, $($argument: $kind),*) -> Result<(), OutputError<S::Error>> {
            self.bounded($width, |writer| writer.$name($($argument),*))
        }
    };
}

impl Output<'_, BufferedSink> {
    pub(super) fn buffered() -> Self {
        Self {
            writer: Writer::new(),
            reserved: 0,
            stream: None,
            label: None,
        }
    }
}

impl<'a, S: Utf8Sink> Output<'a, S> {
    pub(super) fn streaming(sink: &'a mut S) -> Self {
        let mut output = Self {
            writer: Writer::new(),
            reserved: 0,
            stream: Some(sink),
            label: None,
        };
        output.refresh_window();
        output
    }

    fn refresh_window(&mut self) {
        if let Some(stream) = self.stream.as_deref_mut()
            && let Some(end) = stream.refresh_window(self.reserved)
        {
            self.writer.set_pending_limit(end);
        }
    }

    fn covers(&self, width: usize, reserved: usize) -> bool {
        self.stream
            .as_deref()
            .is_some_and(|stream| stream.covers(width, reserved))
    }

    fn settle(&mut self) -> Result<(), OutputError<S::Error>> {
        if let Some(stream) = self.stream.as_deref_mut()
            && let Some(start) = stream.unsettled_start()
        {
            let fragment = self.writer.pending_output()?;
            if start == fragment.len() {
                return Ok(());
            }
            stream
                .observe(
                    &fragment[start..],
                    self.writer
                        .pending_terminators()
                        .saturating_add(self.reserved),
                )
                .map_err(OutputError::Sink)?;
        }
        Ok(())
    }

    pub(super) fn set_reserved(&mut self, py: Python<'_>, reserved: usize) -> PyResult<()> {
        if S::BUFFERED || self.covers(0, reserved) {
            self.reserved = reserved;
            return Ok(());
        }
        self.settle().map_err(|error| error.python::<S>(py))?;
        self.reserved = reserved;
        self.refresh_window();
        Ok(())
    }

    fn bounded<T>(
        &mut self,
        width: usize,
        action: impl FnOnce(&mut Writer) -> Result<T, Error>,
    ) -> Result<T, OutputError<S::Error>> {
        if S::BUFFERED {
            return action(&mut self.writer).map_err(OutputError::Json);
        }
        if !self.covers(width, self.reserved) {
            return self.apply(action);
        }
        let result = action(&mut self.writer)?;
        let fragment = self.writer.pending_output()?;
        if fragment.len() >= crate::control::WORK_BYTES {
            let stream = self
                .stream
                .as_deref_mut()
                .ok_or(Error::State("missing JSON sink"))?;
            stream
                .flush(
                    fragment,
                    self.writer
                        .pending_terminators()
                        .saturating_add(self.reserved),
                )
                .map_err(OutputError::Sink)?;
            self.writer.consume_output()?;
            self.refresh_window();
        }
        Ok(result)
    }

    fn apply<T>(
        &mut self,
        action: impl FnOnce(&mut Writer) -> Result<T, Error>,
    ) -> Result<T, OutputError<S::Error>> {
        if S::BUFFERED {
            return action(&mut self.writer).map_err(OutputError::Json);
        }
        self.settle()?;
        let stream = self
            .stream
            .as_deref_mut()
            .ok_or(Error::State("missing JSON sink"))?;
        let start = self.writer.pending_output()?.len();
        let bound = stream.buffer_limit();
        self.writer
            .set_pending_limit(start.saturating_add(bound.bytes));
        let result = action(&mut self.writer).map_err(|error| match error {
            Error::Capacity(error) => Error::Capacity(bound.translate(error)),
            other => other,
        })?;
        let fragment = self.writer.pending_output()?;
        let terminators = self
            .writer
            .pending_terminators()
            .saturating_add(self.reserved);
        if stream.should_flush(fragment.len()) {
            stream
                .flush(fragment, terminators)
                .map_err(OutputError::Sink)?;
            self.writer.consume_output()?;
        } else {
            stream
                .observe(&fragment[start..], terminators)
                .map_err(OutputError::Sink)?;
        }
        self.refresh_window();
        Ok(result)
    }

    pub(super) fn buffer_limit(&self) -> BufferLimit {
        self.stream
            .as_deref()
            .map_or(BufferLimit::UNLIMITED, Utf8Sink::buffer_limit)
    }

    pub(super) fn check(&self, py: Python<'_>, extra: usize) -> PyResult<()> {
        if let Some(stream) = self.stream.as_deref() {
            stream
                .check(
                    self.writer
                        .pending_terminators()
                        .saturating_add(self.reserved)
                        .saturating_add(extra),
                )
                .map_err(|error| S::into_python_error(py, error))?;
        }
        Ok(())
    }

    pub(super) fn measure(&mut self, py: Python<'_>, text: &str) -> PyResult<usize> {
        self.settle().map_err(|error| error.python::<S>(py))?;
        let Some(stream) = self.stream.as_deref_mut() else {
            return Ok(0);
        };
        stream
            .measure(text)
            .map_err(|error| S::into_python_error(py, error))
    }

    pub(super) fn before_value(&mut self, py: Python<'_>) -> PyResult<()> {
        if self.is_buffered() {
            return Ok(());
        }
        let minimum = self.writer.next_entry_minimum();
        // Object keys read an exact scratch limit immediately after this check.
        if self.covers(0, self.reserved) && !minimum.contains('"') {
            return Ok(());
        }
        let bytes = if minimum.contains('"') {
            self.measure(py, minimum)?
        } else {
            minimum.len()
        };
        self.check(py, bytes)
    }

    pub(super) fn next_comma(&self) -> usize {
        usize::from(self.writer.next_entry_minimum().starts_with(','))
    }

    pub(super) fn finish(self) -> Result<String, OutputError<S::Error>> {
        if self.stream.is_some() {
            self.writer.finish_tail().map_err(Into::into)
        } else {
            self.writer.finish().map_err(Into::into)
        }
    }

    structural!(array_start, 2);
    structural!(array_end, 2);
    structural!(object_start, 2);
    structural!(object_end, 2);
    structural!(key_start, 2, length: usize);
    structural!(key, text_width(name.len()), name: &str);
    structural!(direct_key, text_width(key.name().len()), key: &DirectKey);
    structural!(signed, 21, value: i64);

    pub(super) fn is_buffered(&self) -> bool {
        S::BUFFERED || self.stream.is_none()
    }

    // The provider supplies an owned numeric block inside an open array.
    // Admit it before its first checkpoint, without moving a flush boundary.
    pub(super) fn stream_chunk_width(
        &mut self,
        chunk: ChunkRef<'_>,
        options: &Options,
    ) -> Result<Option<usize>, OutputError<S::Error>> {
        let width = match chunk {
            ChunkRef::F64(_) | ChunkRef::MaskedF64(_) if !options.allow_nan => return Ok(None),
            ChunkRef::F64(_) | ChunkRef::MaskedF64(_) => 25,
            ChunkRef::Bool(_) | ChunkRef::MaskedBool(_) => 6,
            ChunkRef::I64(_)
            | ChunkRef::U64(_)
            | ChunkRef::Range(_)
            | ChunkRef::MaskedI64(_)
            | ChunkRef::MaskedU64(_) => 21,
        };
        let Some(bytes) = chunk.len().checked_mul(width) else {
            return Ok(None);
        };
        let pending = self.writer.pending_output()?.len();
        if !pending
            .checked_add(bytes)
            .is_some_and(|end| end < crate::control::WORK_BYTES)
        {
            return Ok(None);
        }
        if self.covers(bytes, self.reserved) {
            return Ok(Some(width));
        }

        // Numeric tokens have no SQL escapes. Charge the actual suffix
        // before asking for exact room, including the next comma and value.
        self.settle()?;
        let required = bytes
            .checked_add(self.reserved)
            .and_then(|n| n.checked_add(self.writer.pending_terminators()))
            .and_then(|n| n.checked_add(2));
        let room = self.stream.as_deref().and_then(Utf8Sink::numeric_room);
        Ok(required
            .zip(room)
            .filter(|(need, available)| need <= available)
            .map(|_| width))
    }

    pub(super) fn stream_chunk_window(
        &mut self,
        chunk: ChunkRef<'_>,
        window: Range<usize>,
        width: usize,
        options: &Options,
    ) -> Result<(), (usize, OutputError<S::Error>)> {
        let mut failed = window.start;
        // The whole block's product was checked before the first checkpoint.
        self.bounded(window.len() * width, |writer| {
            writer
                .write_chunk_window(chunk, window, options)
                .map_err(|(offset, error)| {
                    failed = offset;
                    error
                })
        })
        .map_err(|error| (failed, error))
    }

    pub(super) fn buffered_chunk(
        &mut self,
        chunk: ChunkRef<'_>,
        window: Range<usize>,
        options: &Options,
    ) -> Result<(), (usize, Error)> {
        debug_assert!(self.is_buffered());
        self.writer.write_chunk_window(chunk, window, options)
    }
}

fn text_width(length: usize) -> usize {
    length
        .checked_mul(6)
        .and_then(|bytes| bytes.checked_add(4))
        .unwrap_or(usize::MAX)
}

impl<S: Utf8Sink> Consumer for Output<'_, S> {
    type Context = Options;
    type Error = OutputError<S::Error>;

    fn write(
        &mut self,
        value: ScalarRef<'_>,
        context: &Options,
    ) -> Result<(), OutputError<S::Error>> {
        if S::BUFFERED {
            return self.apply(|writer| writer.write(value, context));
        }
        // Include one optional comma in every token bound.
        let width = match value {
            ScalarRef::Null | ScalarRef::Boolean(_) => 6,
            ScalarRef::Signed(_) | ScalarRef::Unsigned(_) => 21,
            ScalarRef::Float(_) => 25,
            ScalarRef::Text(text) => text_width(text.len()),
            ScalarRef::Uuid(_) => 36 + 3,
            // All temporal forms use Formatter's checked 128-byte ASCII buffer.
            // This covers signed wide years, days or hours, fractional seconds
            // and UTC offsets. Unescaped output adds two quotes and a comma.
            ScalarRef::Date(_)
            | ScalarRef::Datetime { .. }
            | ScalarRef::Time { .. }
            | ScalarRef::Duration(_)
            | ScalarRef::Ticks { .. }
            | ScalarRef::UtcTicks { .. }
            | ScalarRef::ClockTicks { .. }
            | ScalarRef::DateDays(_) => 128 + 3,
            ScalarRef::Bytes(_) | ScalarRef::Decimal { .. } => {
                return self.apply(|writer| writer.write(value, context));
            }
        };
        self.bounded(width, |writer| writer.write(value, context))
    }
    fn write_dict_cached(
        &mut self,
        dict: DictionaryId,
        index: usize,
        context: &Options,
    ) -> Result<bool, OutputError<S::Error>> {
        // Dictionary::remember caps the encoded token at 256 bytes.
        // A hit can add one comma. A miss writes nothing and consumes no slot.
        const MAX_CACHED_TOKEN_WIDTH: usize = 256 + 1;
        self.bounded(MAX_CACHED_TOKEN_WIDTH, |writer| {
            writer.write_dict_cached(dict, index, context)
        })
    }
    fn write_dict_text(
        &mut self,
        dict: DictionaryId,
        index: usize,
        text: &str,
        context: &Options,
    ) -> Result<(), OutputError<S::Error>> {
        self.apply(|writer| writer.write_dict_text(dict, index, text, context))
    }
    fn integer_start(
        &mut self,
        negative: bool,
        bit_len: Option<usize>,
        context: &Options,
    ) -> Result<(), OutputError<S::Error>> {
        self.bounded(2, |writer| {
            Consumer::integer_start(writer, negative, bit_len, context)
        })
    }
    fn integer_fragment(
        &mut self,
        ascii: &str,
        context: &Options,
    ) -> Result<(), OutputError<S::Error>> {
        self.bounded(ascii.len(), |writer| {
            Consumer::integer_fragment(writer, ascii, context)
        })
    }
    fn integer_end(&mut self, context: &Options) -> Result<(), OutputError<S::Error>> {
        self.bounded(0, |writer| Consumer::integer_end(writer, context))
    }
    fn decimal_start(
        &mut self,
        header: Header,
        context: &Options,
    ) -> Result<Option<Layout>, OutputError<S::Error>> {
        self.apply(|writer| writer.decimal_start(header, context))
    }
    fn decimal_fragment(
        &mut self,
        ascii: &str,
        context: &Options,
    ) -> Result<(), OutputError<S::Error>> {
        self.apply(|writer| writer.decimal_fragment(ascii, context))
    }
    fn decimal_end(&mut self, context: &Options) -> Result<(), OutputError<S::Error>> {
        self.apply(|writer| writer.decimal_end(context))
    }
    // Charge the opening quote separately so settlement scans only the body.
    // Defer covered fragments until a flush or settlement before the closing quote.
    fn text_start(
        &mut self,
        length: Option<usize>,
        context: &Options,
    ) -> Result<(), OutputError<S::Error>> {
        self.apply(|writer| writer.text_start(length, context))
    }
    fn text_fragment(
        &mut self,
        text: &str,
        context: &Options,
    ) -> Result<(), OutputError<S::Error>> {
        self.bounded(text_width(text.len()), |writer| {
            writer.text_fragment(text, context)
        })
    }
    fn text_end(&mut self, context: &Options) -> Result<(), OutputError<S::Error>> {
        self.apply(|writer| writer.text_end(context))
    }
    fn bytes_start(
        &mut self,
        length: usize,
        context: &Options,
    ) -> Result<(), OutputError<S::Error>> {
        self.apply(|writer| writer.bytes_start(length, context))
    }
    fn bytes_fragment(
        &mut self,
        bytes: &[u8],
        context: &Options,
    ) -> Result<(), OutputError<S::Error>> {
        self.apply(|writer| writer.bytes_fragment(bytes, context))
    }
    fn bytes_end(&mut self, context: &Options) -> Result<(), OutputError<S::Error>> {
        self.apply(|writer| writer.bytes_end(context))
    }
}

#[test]
fn local_writer_failures_are_exact_builtins() {
    use pyo3::exceptions::{PyMemoryError, PyRuntimeError};
    use sqlaero_transcode::buffer::CapacityError;
    Python::initialize();
    Python::attach(|py| {
        let state = Output::buffered()
            .finish()
            .unwrap_err()
            .python::<BufferedSink>(py);
        assert!(state.value(py).is_exact_instance_of::<PyRuntimeError>());
        for error in [
            CapacityError::Limit {
                required: 2,
                limit: 1,
            },
            CapacityError::Allocation(Vec::<u8>::new().try_reserve(usize::MAX).unwrap_err()),
        ] {
            let error = json_error::<BufferedSink>(py, Error::Capacity(error));
            assert!(error.value(py).is_exact_instance_of::<PyMemoryError>());
        }
    });
}
