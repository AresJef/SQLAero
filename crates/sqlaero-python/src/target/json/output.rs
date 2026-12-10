//! Bounded JSON fragments compose with a native text destination at the boundary.
//!
//! No Python protocol or signal handler runs while borrowed native facts are
//! being written. The existing source driver retains all original work checks.

use crate::errors;
use pyo3::exceptions::{PyTypeError, PyValueError};
use pyo3::prelude::*;
use sqlaero_core::bind::Context;
use sqlaero_core::bind::value::{TextSink, ValueError};
use sqlaero_core::json::{DirectKey, Error, Options, Writer};
use sqlaero_transcode::decimal::{Header, Layout};
use sqlaero_transcode::structure::DictionaryId;
use sqlaero_transcode::value::{ChunkRef, Consumer, ScalarRef};
use std::ops::Range;

pub(super) enum OutputError {
    Json(Error),
    Mysql(ValueError),
}

impl OutputError {
    pub(super) fn python(self, py: Python<'_>) -> PyErr {
        let error = match self {
            Self::Json(error) => error,
            Self::Mysql(error) => return crate::target::mysql::binding::value_failure(py, error),
        };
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
}

impl From<Error> for OutputError {
    fn from(error: Error) -> Self {
        Self::Json(error)
    }
}

struct Stream<'a, D: Consumer<Context = Context, Error = ValueError> + ?Sized> {
    output: &'a mut D,
    context: &'a Context,
}

/// The same JSON traversal either retains its document or drains native text
/// fragments. A streaming failure never publishes a request or resets state.
pub(super) struct Output<
    'a,
    D: Consumer<Context = Context, Error = ValueError> + ?Sized = TextSink<'a>,
> {
    writer: Writer,
    stream: Option<Stream<'a, D>>,
    pub(super) label: Option<(DictionaryId, usize)>,
}

macro_rules! structural {
    ($name:ident $(, $argument:ident: $kind:ty)*) => {
        pub(super) fn $name(&mut self, $($argument: $kind),*) -> Result<(), OutputError> {
            self.apply(|writer| writer.$name($($argument),*))
        }
    };
}

impl<'a, D: Consumer<Context = Context, Error = ValueError> + ?Sized> Output<'a, D> {
    pub(super) fn buffered() -> Self {
        Self {
            writer: Writer::new(),
            stream: None,
            label: None,
        }
    }

    pub(super) fn streaming(output: &'a mut D, context: &'a Context) -> Self {
        Self {
            writer: Writer::new(),
            stream: Some(Stream { output, context }),
            label: None,
        }
    }

    fn apply<T>(
        &mut self,
        action: impl FnOnce(&mut Writer) -> Result<T, Error>,
    ) -> Result<T, OutputError> {
        let result = action(&mut self.writer)?;
        if let Some(stream) = &mut self.stream {
            let fragment = self.writer.pending_output()?;
            if fragment.len() >= crate::control::WORK_BYTES {
                stream
                    .output
                    .text_fragment(fragment, stream.context)
                    .map_err(OutputError::Mysql)?;
                self.writer.consume_output()?;
            }
        }
        Ok(result)
    }

    pub(super) fn finish(self) -> Result<String, OutputError> {
        let Self { writer, stream, .. } = self;
        if let Some(stream) = stream {
            let tail = writer.finish_tail()?;
            stream
                .output
                .text_fragment(&tail, stream.context)
                .map_err(OutputError::Mysql)?;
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
        self.stream.is_none()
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

impl<D: Consumer<Context = Context, Error = ValueError> + ?Sized> Consumer for Output<'_, D> {
    type Context = Options;
    type Error = OutputError;

    fn write(&mut self, value: ScalarRef<'_>, context: &Options) -> Result<(), OutputError> {
        self.apply(|writer| writer.write(value, context))
    }
    fn write_dict_cached(
        &mut self,
        dict: DictionaryId,
        index: usize,
        context: &Options,
    ) -> Result<bool, OutputError> {
        self.apply(|writer| writer.write_dict_cached(dict, index, context))
    }
    fn write_dict_text(
        &mut self,
        dict: DictionaryId,
        index: usize,
        text: &str,
        context: &Options,
    ) -> Result<(), OutputError> {
        self.apply(|writer| writer.write_dict_text(dict, index, text, context))
    }
    fn integer_start(
        &mut self,
        negative: bool,
        bit_len: Option<usize>,
        context: &Options,
    ) -> Result<(), OutputError> {
        self.apply(|writer| Consumer::integer_start(writer, negative, bit_len, context))
    }
    fn integer_fragment(&mut self, ascii: &str, context: &Options) -> Result<(), OutputError> {
        self.apply(|writer| Consumer::integer_fragment(writer, ascii, context))
    }
    fn integer_end(&mut self, context: &Options) -> Result<(), OutputError> {
        self.apply(|writer| Consumer::integer_end(writer, context))
    }
    fn decimal_start(
        &mut self,
        header: Header,
        context: &Options,
    ) -> Result<Option<Layout>, OutputError> {
        self.apply(|writer| writer.decimal_start(header, context))
    }
    fn decimal_fragment(&mut self, ascii: &str, context: &Options) -> Result<(), OutputError> {
        self.apply(|writer| writer.decimal_fragment(ascii, context))
    }
    fn decimal_end(&mut self, context: &Options) -> Result<(), OutputError> {
        self.apply(|writer| writer.decimal_end(context))
    }
    fn text_start(&mut self, length: Option<usize>, context: &Options) -> Result<(), OutputError> {
        self.apply(|writer| writer.text_start(length, context))
    }
    fn text_fragment(&mut self, text: &str, context: &Options) -> Result<(), OutputError> {
        self.apply(|writer| writer.text_fragment(text, context))
    }
    fn text_end(&mut self, context: &Options) -> Result<(), OutputError> {
        self.apply(|writer| writer.text_end(context))
    }
    fn bytes_start(&mut self, length: usize, context: &Options) -> Result<(), OutputError> {
        self.apply(|writer| writer.bytes_start(length, context))
    }
    fn bytes_fragment(&mut self, bytes: &[u8], context: &Options) -> Result<(), OutputError> {
        self.apply(|writer| writer.bytes_fragment(bytes, context))
    }
    fn bytes_end(&mut self, context: &Options) -> Result<(), OutputError> {
        self.apply(|writer| writer.bytes_end(context))
    }
}
