//! MySQL parameter layout, command preparation, binding and scalar emission.

use crate::control::Checkpoint;
use crate::{errors, input::sequence};
use pyo3::exceptions::PyTypeError;
use pyo3::prelude::*;
use sqlaero_core::error::ClientErrorCode;

pub(crate) mod binding;
mod cell;
pub(crate) mod column;
pub(crate) mod command;
pub(crate) mod custom_escape;
mod json;
pub(crate) mod probe;
mod rollover;
pub(crate) mod scalar;
mod sink;
pub(crate) mod sql_func;
pub(crate) mod sql_intv;
pub(crate) mod sql_type;
pub(crate) mod text;

/// Recognize the library's explicit SQL inputs before probing external types.
pub(crate) fn is_sql_structure(value: &Bound<'_, PyAny>) -> bool {
    value.is_exact_instance_of::<custom_escape::CustomEscape>()
        || value.is_instance_of::<sql_func::SqlFunction>()
}

/// Keep fallible error formatting outside the common scalar visitor's frame.
#[cold]
#[inline(never)]
pub(crate) fn unsupported(value: &Bound<'_, PyAny>) -> PyErr {
    let name = value
        .get_type()
        .name()
        .and_then(|name| crate::py_util::unicode_prefix(&name, 64));
    let name = match name {
        Ok(name) => name,
        Err(error) => return error,
    };
    match name.to_str() {
        Ok(name) => errors::builtin_format::<PyTypeError>(
            value.py(),
            format_args!(
                "unsupported exact escape type: {}",
                crate::preview::text(name)
            ),
        ),
        Err(error) => error,
    }
}

/// Reject cycles with the MySQL parameter error and execution facts.
pub(crate) fn check_cycle(
    value: &Bound<'_, PyAny>,
    active: &[usize],
    budget: Option<&dyn Checkpoint>,
) -> PyResult<()> {
    sequence::check_cycle(value, active, budget, cycle_error)
}

fn cycle_error(py: Python<'_>) -> PyErr {
    errors::client(
        py,
        ClientErrorCode::ContainerNesting,
        "input contains a true cycle; current request was not sent",
    )
}
