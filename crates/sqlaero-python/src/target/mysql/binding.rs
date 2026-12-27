//! Incremental input-row adaptation and native positional request assembly.

pub(crate) mod call;
mod dictionary;
mod planner;
mod prepared_display;
mod rows;
mod visit;

pub(crate) use planner::{Continuation, PlanMode, Planner, PreparedKey, PreparedTemplate, Request};
pub(crate) use rows::{Rows, escape};
pub(crate) use visit::encode_value;

use crate::errors;
pub(crate) use crate::input::async_iterable::{root_structure, root_virtual};
use pyo3::{prelude::*, types::PyString};
#[cfg(test)]
use sqlaero_core::bind::Context;
use sqlaero_core::error::ClientErrorCode;
#[cfg(test)]
mod prepared_native_tests;

#[cfg(test)]
mod width_tests;

pub(crate) fn validate_sql<'a, 'py>(
    sql: &'a Bound<'py, PyAny>,
    source: Option<&Bound<'_, PyAny>>,
    args: Option<&Bound<'_, PyAny>>,
) -> PyResult<&'a Bound<'py, PyString>> {
    let sql = sql.cast::<PyString>().map_err(|_| {
        errors::builtin_message::<pyo3::exceptions::PyTypeError>(
            sql.py(),
            "sql must be str; already encoded bytes are not accepted",
        )
    })?;
    if let Some(source) = source {
        crate::local::Input::check(source)?;
    }
    if let Some(value) = args {
        root_structure(value)?;
    }
    Ok(sql)
}

pub(crate) fn flags(
    many: Option<&Bound<'_, PyAny>>,
    itemize: Option<&Bound<'_, PyAny>>,
) -> PyResult<(bool, bool)> {
    Ok((
        many.map_or(Ok(false), |value| crate::config::boolean(value, "many"))?,
        itemize.map_or(Ok(true), |value| crate::config::boolean(value, "itemize"))?,
    ))
}

pub(super) fn bounded_word<'a>(
    text: &'a Bound<'_, PyString>,
    max_chars: usize,
    budget: Option<&dyn crate::control::Checkpoint>,
) -> PyResult<Option<&'a str>> {
    let length = crate::py_util::unicode_length(text)?;
    if length <= max_chars {
        return text.to_str().map(Some);
    }
    // Preserve encoding errors before rejecting the option, even in a late window.
    let local = crate::control::Control::unlimited();
    crate::input::unicode::read_text(
        text,
        &mut (),
        budget.unwrap_or(&local),
        "utf-8",
        |_, _| Ok(()),
        |_, _| Ok(()),
        |error: PyErr| error,
    )?;
    Ok(None)
}

fn prepared_count(py: Python<'_>, count: usize) -> PyResult<u16> {
    u16::try_from(count).map_err(|_| {
        errors::client(
            py,
            ClientErrorCode::ParameterCount,
            "prepared parameters exceed the native u16 position count",
        )
    })
}

/// Materialize final SQL text using the writer's connection codec, never
/// result metadata or a Python codec callback. UTF-8 has no native transcode.
pub(crate) fn display<'py>(
    py: Python<'py>,
    bytes: &[u8],
    codec: sqlaero_core::charset::codec::Codec,
) -> PyResult<Bound<'py, PyString>> {
    use sqlaero_core::charset::output::OutputCodec;
    // These strict routes are self-inverse over their complete valid domains:
    // UTF-8 encodes exactly its decoded scalar bytes, ASCII exactly its bytes.
    let route = match codec.name() {
        "utf8mb4" => return crate::output::text(py, bytes, OutputCodec::Utf8(codec), true, None),
        "ascii" => return crate::output::text(py, bytes, OutputCodec::Ascii(codec), true, None),
        "binary" => OutputCodec::ByteValues(codec),
        _ => OutputCodec::Mysql(codec),
    };
    let points = crate::output::points(py, bytes, route, true, None)?;
    const CHUNK: usize = 256 * 1024;
    let mut text = String::new();
    text.try_reserve_exact(points.len().saturating_mul(4).min(CHUNK + 4))
        .map_err(|_| errors::memory_error(py))?;
    let mut encoded = Vec::new();
    let mut consumed = 0;
    let mut verify = |text: &str| -> PyResult<()> {
        encoded.clear();
        codec
            .encode(text, &mut encoded, usize::MAX)
            .map_err(|error| match error {
                sqlaero_core::charset::codec::CodecError::Wire(error) => errors::wire(py, error),
                sqlaero_core::charset::codec::CodecError::Unavailable => errors::client_format(
                    py,
                    ClientErrorCode::UnsupportedCharset,
                    format_args!("{error}"),
                ),
                _ => display_error(py, codec.name()),
            })?;
        if !bytes
            .get(consumed..)
            .is_some_and(|remaining| remaining.starts_with(&encoded))
        {
            return Err(display_error(py, codec.name()));
        }
        consumed += encoded.len();
        py.check_signals()
    };
    for point in points.iter() {
        let point = char::from_u32(*point).ok_or_else(|| {
            errors::client(
                py,
                ClientErrorCode::InternalState,
                "strict text decoder produced a non-scalar value",
            )
        })?;
        text.push(point);
        if text.len() >= CHUNK {
            verify(&text)?;
            text.clear();
        }
    }
    if !text.is_empty() {
        verify(&text)?;
    }
    if consumed != bytes.len() {
        return Err(display_error(py, codec.name()));
    }
    crate::py_util::codepoints(py, &points)
}

fn display_error(py: Python<'_>, charset: &str) -> PyErr {
    errors::builtin_format::<pyo3::exceptions::PyValueError>(
        py,
        format_args!(
            "auxiliary SQL text for charset {charset} cannot be represented losslessly as str: decoding and re-encoding changes bytes; no SQL was executed"
        ),
    )
}

mod out {
    use super::super::{
        cell::{CellWriter, FragmentRole},
        sink::ParameterSink,
    };
    use crate::errors;
    use pyo3::{exceptions::PyValueError, prelude::*};
    use sqlaero_core::bind::{
        Context,
        value::{CalendarComponents, ValueError},
    };
    use sqlaero_transcode::value::{Consumer, ScalarRef};

    fn placeholder_error(py: Python<'_>, index: usize) -> PyErr {
        errors::builtin_format::<PyValueError>(
            py,
            format_args!("args[{index}] is OUT and must be None (the literal Python placeholder)"),
        )
    }

    pub(super) fn require_none(value: &Bound<'_, PyAny>, index: usize) -> PyResult<()> {
        if !value.is_none() {
            return Err(placeholder_error(value.py(), index));
        }
        Ok(())
    }

    /// Check the source of one OUT cell during the provider's existing read.
    /// Only a literal Python None qualifies. The ordinary visitor stays neutral.
    pub(super) struct LiteralNoneWriter<'a> {
        visitor: &'a mut dyn CellWriter,
        index: usize,
        observed: bool,
    }
    impl<'a> LiteralNoneWriter<'a> {
        pub(super) fn new(visitor: &'a mut dyn CellWriter, index: usize) -> Self {
            Self {
                visitor,
                index,
                observed: false,
            }
        }

        fn observe(&mut self, value: &Bound<'_, PyAny>) -> PyResult<()> {
            require_none(value, self.index)?;
            self.observed = true;
            Ok(())
        }

        pub(super) fn validate(&self, py: Python<'_>) -> PyResult<()> {
            if !self.observed {
                return Err(placeholder_error(py, self.index));
            }
            Ok(())
        }
    }

    impl CellWriter for LiteralNoneWriter<'_> {
        fn source(
            &mut self,
            source: &mut dyn crate::input::source::PreparedSource<'_>,
            _output: &mut Vec<u8>,
        ) -> PyResult<FragmentRole> {
            Err(placeholder_error(source.owner().py(), self.index))
        }

        fn python(
            &mut self,
            value: &Bound<'_, PyAny>,
            output: &mut Vec<u8>,
            child: Option<usize>,
        ) -> PyResult<()> {
            self.observe(value)?;
            self.visitor.python(value, output, child)
        }

        fn python_role(
            &mut self,
            value: &Bound<'_, PyAny>,
            output: &mut Vec<u8>,
            child: Option<usize>,
        ) -> PyResult<FragmentRole> {
            self.observe(value)?;
            self.visitor.python_role(value, output, child)
        }

        fn native_python(
            &mut self,
            value: &Bound<'_, PyAny>,
            sink: &mut dyn ParameterSink,
            child: Option<usize>,
        ) -> PyResult<()> {
            self.observe(value)?;
            self.visitor.native_python(value, sink, child)
        }

        fn enter_native(&mut self, py: Python<'_>) -> PyResult<()> {
            // A nested native container cannot itself be the None placeholder,
            // even if one of its children later visits a Python None.
            Err(placeholder_error(py, self.index))
        }

        fn leave_native(&mut self) {
            self.visitor.leave_native();
        }

        fn push_index(&mut self, py: Python<'_>, index: usize) -> PyResult<()> {
            self.visitor.push_index(py, index)
        }

        fn pop_index(&mut self) {
            self.visitor.pop_index();
        }

        fn checkpoint(&mut self, py: Python<'_>, work: usize) -> PyResult<()> {
            self.visitor.checkpoint(py, work)
        }
    }

    /// Text CALL substitutes its own NULL after the source check. Consume the
    /// existing cell read without formatting or treating an adapted NULL as proof.
    pub(super) struct DiscardValue;
    impl ParameterSink for DiscardValue {
        fn text_budget(&self, _: &Context) -> super::super::sink::TextBudget {
            super::super::sink::TextBudget::Discard
        }
        fn geometry_start(&mut self, _: u32, _: usize, _: &Context) -> Result<(), ValueError> {
            Ok(())
        }
        fn geometry_fragment(&mut self, _: &[u8], _: &Context) -> Result<(), ValueError> {
            Ok(())
        }
        fn geometry_end(&mut self, _: &Context) -> Result<(), ValueError> {
            Ok(())
        }
        fn try_write_vector_native(&mut self, _: &[u8], _: &Context) -> Result<bool, ValueError> {
            Ok(true)
        }
        fn vector_start(&mut self, _: usize, _: &Context) -> Result<(), ValueError> {
            Ok(())
        }
        fn vector_fragment(&mut self, _: &[u8], _: &Context) -> Result<(), ValueError> {
            Ok(())
        }
        fn vector_end(&mut self, _: &Context) -> Result<(), ValueError> {
            Ok(())
        }

        fn write_calendar_components(
            &mut self,
            _: CalendarComponents<'_>,
            _: &Context,
        ) -> Result<(), ValueError> {
            Ok(())
        }
    }

    impl Consumer for DiscardValue {
        type Context = Context;
        type Error = ValueError;
        fn write(&mut self, _: ScalarRef<'_>, _: &Context) -> Result<(), ValueError> {
            Ok(())
        }
        fn integer_start(
            &mut self,
            _: bool,
            _: Option<usize>,
            _: &Self::Context,
        ) -> Result<(), Self::Error> {
            Ok(())
        }
        fn integer_fragment(&mut self, _: &str, _: &Self::Context) -> Result<(), Self::Error> {
            Ok(())
        }
        fn integer_end(&mut self, _: &Self::Context) -> Result<(), Self::Error> {
            Ok(())
        }
        fn decimal_start(
            &mut self,
            _: sqlaero_transcode::decimal::Header,
            _: &Context,
        ) -> Result<Option<sqlaero_transcode::decimal::Layout>, ValueError> {
            Ok(None)
        }
        fn decimal_fragment(&mut self, _: &str, _: &Context) -> Result<(), ValueError> {
            Ok(())
        }
        fn decimal_end(&mut self, _: &Context) -> Result<(), ValueError> {
            Ok(())
        }
        fn text_start(&mut self, _: Option<usize>, _: &Context) -> Result<(), ValueError> {
            Ok(())
        }
        fn text_fragment(&mut self, _: &str, _: &Context) -> Result<(), ValueError> {
            Ok(())
        }
        fn text_end(&mut self, _: &Context) -> Result<(), ValueError> {
            Ok(())
        }
        fn bytes_start(&mut self, _: usize, _: &Context) -> Result<(), ValueError> {
            Ok(())
        }
        fn bytes_fragment(&mut self, _: &[u8], _: &Context) -> Result<(), ValueError> {
            Ok(())
        }
        fn bytes_end(&mut self, _: &Context) -> Result<(), ValueError> {
            Ok(())
        }
    }
}
