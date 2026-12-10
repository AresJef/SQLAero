//! Bridge lazy JSON wrappers into the current MySQL value destination.

use super::{sink, text};
use crate::control::{self, Checkpoint};
use crate::input::ScalarTypes;
use crate::target::json::{self, Json, Utf8Sink};
use pyo3::prelude::*;
use sqlaero_core::bind::{Context, value::ValueError};
use sqlaero_transcode::value::Consumer;

struct MysqlUtf8Sink<'a, D: ?Sized> {
    output: &'a mut D,
    context: &'a Context,
}

impl<D: Consumer<Context = Context, Error = ValueError> + ?Sized> Utf8Sink
    for MysqlUtf8Sink<'_, D>
{
    type Error = ValueError;

    fn write_fragment(&mut self, fragment: &str) -> Result<(), ValueError> {
        self.output.text_fragment(fragment, self.context)
    }

    fn into_python_error(py: Python<'_>, error: ValueError) -> PyErr {
        sink::failure(py, error)
    }
}

/// Serialize a wrapper as text using the current connection encoding.
#[inline(never)]
pub(crate) fn write<D: Consumer<Context = Context, Error = ValueError> + ?Sized>(
    value: &Bound<'_, Json>,
    types: &ScalarTypes,
    output: &mut D,
    context: &Context,
    budget: Option<&dyn Checkpoint>,
    text_output: bool,
) -> PyResult<()> {
    let py = value.py();
    let (data, allow_nan) = {
        let value = value.try_borrow()?;
        (value.data(py), value.allow_nan())
    };
    if context.codec.name() == "utf8mb4" && text_output {
        let local = control::Control::unlimited();
        let budget = budget.unwrap_or(&local as &dyn Checkpoint);
        output
            .text_start(None, context)
            .map_err(|error| sink::failure(py, error))?;
        json::serialize_stream(
            data.bind(py),
            types,
            allow_nan,
            budget,
            &mut MysqlUtf8Sink { output, context },
        )?;
        control::checkpoint(py, Some(budget))?;
        return output
            .text_end(context)
            .map_err(|error| sink::failure(py, error));
    }
    let document = json::serialize(data.bind(py), types, allow_nan, budget)?;
    text::text_utf8(py, &document, output, context, budget)
}
