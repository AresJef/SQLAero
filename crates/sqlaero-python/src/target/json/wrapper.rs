//! Read-only Python owner for a lazy JSON payload and its number policy.

use crate::config;
use pyo3::class::{PyTraverseError, PyVisit};
use pyo3::prelude::*;

/// Bind current data lazily as one JSON text parameter. Each call serializes the payload anew.
#[pyclass(name = "JSON", module = "sqlaero")]
pub(crate) struct Json {
    data: Option<Py<PyAny>>,
    allow_nan: bool,
}

#[pymethods]
impl Json {
    fn __reduce__(&self, py: Python<'_>) -> PyResult<()> {
        crate::py_util::no_pickle(py, "JSON objects cannot be pickled")
    }

    fn __reduce_ex__(&self, py: Python<'_>, _protocol: &Bound<'_, PyAny>) -> PyResult<()> {
        self.__reduce__(py)
    }

    #[new]
    #[pyo3(signature = (data, *, allow_nan=config::Argument::default()), text_signature = "(data, *, allow_nan=True)")]
    fn new(data: Py<PyAny>, allow_nan: config::Argument<'_>) -> PyResult<Self> {
        Ok(Self {
            data: Some(data),
            allow_nan: option(allow_nan)?,
        })
    }

    /// The original read-only payload reference; no serialized answer is cached.
    #[getter]
    pub(crate) fn data(&self, py: Python<'_>) -> Py<PyAny> {
        self.data
            .as_ref()
            .map_or_else(|| py.None(), |value| value.clone_ref(py))
    }

    /// Nonfinite-number policy; default True writes null, False raises ValueError.
    #[getter]
    pub(crate) fn allow_nan(&self) -> bool {
        self.allow_nan
    }

    fn __traverse__(&self, visit: PyVisit<'_>) -> Result<(), PyTraverseError> {
        visit.call(&self.data)
    }
    fn __clear__(&mut self) {
        self.data = None;
    }
}

pub(crate) fn option(argument: config::Argument<'_>) -> PyResult<bool> {
    argument
        .0
        .as_ref()
        .map_or(Ok(true), |value| config::boolean(value, "allow_nan"))
}
