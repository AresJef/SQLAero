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

pub(crate) trait Utf8Sink {
    type Error;
    const BUFFERED: bool = false;

    fn write_fragment(&mut self, fragment: &str) -> Result<(), Self::Error>;
    fn into_python_error(py: Python<'_>, error: Self::Error) -> PyErr;
}

pub(super) struct BufferedSink;

impl Utf8Sink for BufferedSink {
    type Error = std::convert::Infallible;
    const BUFFERED: bool = true;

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
        json_error(py, error)
    }
}

pub(super) fn json_error(py: Python<'_>, error: Error) -> PyErr {
    match error {
        Error::Unsupported(name) => errors::builtin_format::<PyTypeError>(
            py,
            format_args!("JSON serialization does not support {name}"),
        ),
        Error::NonFinite | Error::Depth | Error::Range(_) => {
            errors::builtin_format::<PyValueError>(py, format_args!("{error}"))
        }
        Error::Capacity(_) => errors::memory_error(py),
        Error::State(_) => errors::message(py, format_args!("{error}"))
            .map_or_else(|error| error, |message| errors::internal_state(py, message)),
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
    stream: Option<&'a mut S>,
    pub(super) label: Option<(DictionaryId, usize)>,
}

macro_rules! structural {
    ($name:ident $(, $argument:ident: $kind:ty)*) => {
        pub(super) fn $name(&mut self, $($argument: $kind),*) -> Result<(), OutputError<S::Error>> {
            self.apply(|writer| writer.$name($($argument),*))
        }
    };
}

impl Output<'_, BufferedSink> {
    pub(super) fn buffered() -> Self {
        Self {
            writer: Writer::new(),
            stream: None,
            label: None,
        }
    }
}

impl<'a, S: Utf8Sink> Output<'a, S> {
    pub(super) fn streaming(sink: &'a mut S) -> Self {
        Self {
            writer: Writer::new(),
            stream: Some(sink),
            label: None,
        }
    }

    fn apply<T>(
        &mut self,
        action: impl FnOnce(&mut Writer) -> Result<T, Error>,
    ) -> Result<T, OutputError<S::Error>> {
        let result = action(&mut self.writer)?;
        if !S::BUFFERED
            && let Some(stream) = &mut self.stream
        {
            let fragment = self.writer.pending_output()?;
            if fragment.len() >= crate::control::WORK_BYTES {
                stream.write_fragment(fragment).map_err(OutputError::Sink)?;
                self.writer.consume_output()?;
            }
        }
        Ok(result)
    }

    pub(super) fn finish(self) -> Result<String, OutputError<S::Error>> {
        let Self { writer, stream, .. } = self;
        if !S::BUFFERED
            && let Some(stream) = stream
        {
            let tail = writer.finish_tail()?;
            stream.write_fragment(&tail).map_err(OutputError::Sink)?;
            Ok(String::new())
        } else {
            writer.finish().map_err(Into::into)
        }
    }

    structural!(array_start);
    structural!(array_end);
    structural!(object_start);
    structural!(object_end);
    structural!(key_start, length: usize);
    structural!(key, name: &str);
    structural!(direct_key, key: &DirectKey);
    structural!(signed, value: i64);

    pub(super) fn is_buffered(&self) -> bool {
        S::BUFFERED || self.stream.is_none()
    }

    #[inline]
    pub(super) fn buffered_signed(&mut self, value: i64) -> Result<(), Error> {
        debug_assert!(self.is_buffered());
        self.writer.signed(value)
    }

    #[inline]
    pub(super) fn buffered_scalar(
        &mut self,
        value: ScalarRef<'_>,
        options: &Options,
    ) -> Result<(), Error> {
        debug_assert!(self.is_buffered());
        self.writer.write(value, options)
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

impl<S: Utf8Sink> Consumer for Output<'_, S> {
    type Context = Options;
    type Error = OutputError<S::Error>;

    fn write(
        &mut self,
        value: ScalarRef<'_>,
        context: &Options,
    ) -> Result<(), OutputError<S::Error>> {
        self.apply(|writer| writer.write(value, context))
    }
    fn write_dict_cached(
        &mut self,
        dict: DictionaryId,
        index: usize,
        context: &Options,
    ) -> Result<bool, OutputError<S::Error>> {
        self.apply(|writer| writer.write_dict_cached(dict, index, context))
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
        self.apply(|writer| Consumer::integer_start(writer, negative, bit_len, context))
    }
    fn integer_fragment(
        &mut self,
        ascii: &str,
        context: &Options,
    ) -> Result<(), OutputError<S::Error>> {
        self.apply(|writer| Consumer::integer_fragment(writer, ascii, context))
    }
    fn integer_end(&mut self, context: &Options) -> Result<(), OutputError<S::Error>> {
        self.apply(|writer| Consumer::integer_end(writer, context))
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
        self.apply(|writer| writer.text_fragment(text, context))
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
