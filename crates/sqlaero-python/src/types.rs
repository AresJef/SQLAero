//! Interpreter-owned Python types shared with result materialization.

use pyo3::prelude::*;
use pyo3::types::PyType;

/// Retain the same Decimal class selected for input preparation.
#[pyclass(frozen)]
pub(crate) struct OutputTypes {
    decimal: Py<PyType>,
}

impl OutputTypes {
    pub(crate) fn new(decimal: Py<PyType>) -> Self {
        Self { decimal }
    }

    pub(crate) fn decimal_type<'py>(&self, py: Python<'py>) -> &Bound<'py, PyType> {
        self.decimal.bind(py)
    }
}
