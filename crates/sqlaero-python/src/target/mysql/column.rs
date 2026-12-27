//! A minimal column reference for SQL expression operands.

use super::command::validated_identifier;
use crate::control::Checkpoint;
use crate::errors;
use pyo3::exceptions::{PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::PyString;
use sqlaero_core::bind::{Context, writer};

/// Reference a column with separate table and database qualifiers.
#[pyclass(frozen, module = "sqlaero")]
pub(crate) struct Column {
    name: Py<PyString>,
    table: Option<Py<PyString>>,
    database: Option<Py<PyString>>,
}

#[pymethods]
impl Column {
    fn __reduce__(&self, py: Python<'_>) -> PyResult<()> {
        crate::py_util::no_pickle(py, "Column objects cannot be pickled")
    }

    fn __reduce_ex__(&self, py: Python<'_>, _protocol: &Bound<'_, PyAny>) -> PyResult<()> {
        self.__reduce__(py)
    }

    #[new]
    #[pyo3(signature = (name, *, table=None, database=None))]
    fn new<'py>(
        name: &Bound<'py, PyAny>,
        table: Option<&Bound<'py, PyAny>>,
        database: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<Self> {
        let py = name.py();
        let name = component(name, "name")?;
        let table = table.map(|value| component(value, "table")).transpose()?;
        let database = database
            .map(|value| component(value, "database"))
            .transpose()?;
        if database.is_some() && table.is_none() {
            return Err(errors::builtin_message::<PyValueError>(
                py,
                "a database qualifier requires a table qualifier",
            ));
        }
        Ok(Self {
            name,
            table,
            database,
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
            validated_identifier(qualifier.bind(py), output, context, budget)?;
            writer::append(output, b".", context.limit).map_err(|error| errors::wire(py, error))?;
        }
        validated_identifier(self.name.bind(py), output, context, budget)
    }
}

fn component(value: &Bound<'_, PyAny>, label: &str) -> PyResult<Py<PyString>> {
    let py = value.py();
    let text = value.cast::<PyString>().map_err(|_| {
        errors::builtin_format::<PyTypeError>(py, format_args!("Column {label} must be str"))
    })?;
    let contents = text.to_str()?;
    if contents.is_empty() || contents.contains('\0') {
        return Err(errors::builtin_format::<PyValueError>(
            py,
            format_args!("Column {label} must be nonempty and contain no NUL"),
        ));
    }
    crate::py_util::unicode_from_object(text).map(Bound::unbind)
}
