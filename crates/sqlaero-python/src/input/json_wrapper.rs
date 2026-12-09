//! Read-only Python owner for a lazy JSON payload and its number policy.

use crate::config;
use pyo3::class::{PyTraverseError, PyVisit};
use pyo3::prelude::*;

/// Wrap data as one lazy JSON text parameter.
///
/// data and allow_nan are read-only; mutable contents may change between calls.
/// Every Escape call serializes current contents without caching a document.
/// Keep mutable/provider storage stable during a call, including with NoGIL.
///
/// Serialization is connection-independent UTF-8. Escape then applies the
/// actual MySQL encoding and quoting to that one text value. It is not a SQL
/// fragment or a native MySQL JSON parameter; SQL determines interpretation.
///
/// allow_nan is an exact bool: True maps nonfinite float/Decimal to null;
/// False raises ValueError. Real missing values remain null. Nested JSON
/// wrappers are rejected; pass their data explicitly.
#[pyclass(name = "JSON", module = "sqlaero._sqlaero")]
pub(crate) struct Json {
    data: Option<Py<PyAny>>,
    allow_nan: bool,
}

#[pymethods]
impl Json {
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
