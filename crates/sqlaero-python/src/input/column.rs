//! A minimal column reference for SQL expression operands.

use super::control::{Checkpoint, validated_identifier};
use crate::errors;
use pyo3::exceptions::{PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::pybacked::PyBackedStr;
use pyo3::types::PyString;
use sqlaero_core::bind::{Context, writer};

/// Reference a column using one name and optional separate qualifiers.
///
/// A dot in a name is part of that identifier. Pass table and database
/// separately to qualify the reference. Use this object inside SQL functions
/// that accept a column or scalar expression.
#[pyclass(frozen, module = "sqlaero")]
pub(crate) struct Column {
    name: PyBackedStr,
    table: Option<PyBackedStr>,
    database: Option<PyBackedStr>,
}

#[pymethods]
impl Column {
    #[new]
    #[pyo3(signature = (name, *, table=None, database=None))]
    fn new<'py>(
        name: &Bound<'py, PyAny>,
        table: Option<&Bound<'py, PyAny>>,
        database: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<Self> {
        if database.is_some() && table.is_none() {
            return Err(errors::builtin_message::<PyValueError>(
                name.py(),
                "a database qualifier requires a table qualifier",
            ));
        }
        Ok(Self {
            name: component(name, "name")?,
            table: table.map(|table| component(table, "table")).transpose()?,
            database: database.map(|db| component(db, "database")).transpose()?,
        })
    }
}

impl Column {
    pub(crate) fn write(
        &self,
        py: Python<'_>,
        output: &mut Vec<u8>,
        context: &Context,
        budget: &dyn Checkpoint,
    ) -> PyResult<()> {
        for qualifier in [&self.database, &self.table].into_iter().flatten() {
            validated_identifier(py, qualifier, output, context, budget)?;
            writer::append(output, b".", context.limit).map_err(|error| errors::wire(py, error))?;
        }
        validated_identifier(py, &self.name, output, context, budget)
    }
}

fn component(value: &Bound<'_, PyAny>, label: &str) -> PyResult<PyBackedStr> {
    let py = value.py();
    let text = value.cast::<PyString>().map_err(|_| {
        errors::builtin_format::<PyTypeError>(py, format_args!("Column {label} must be str"))
    })?;
    if value.is_exact_instance_of::<PyString>() {
        let stored = PyBackedStr::try_from(text.clone())?;
        validate_component(py, &stored, label)?;
        return Ok(stored);
    }
    let contents = text.to_str()?;
    validate_component(py, contents, label)?;
    // Retain base text without any subclass state or methods.
    PyBackedStr::try_from(PyString::from_bytes(py, contents.as_bytes())?)
}

fn validate_component(py: Python<'_>, contents: &str, label: &str) -> PyResult<()> {
    if contents.is_empty() || contents.contains('\0') {
        return Err(errors::builtin_format::<PyValueError>(
            py,
            format_args!("Column {label} must be nonempty and contain no NUL"),
        ));
    }
    Ok(())
}
