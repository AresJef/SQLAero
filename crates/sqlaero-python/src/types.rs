//! Interpreter-owned Python types shared with result materialization.

#![deny(unsafe_code)]

use crate::providers::{NumpyVectorApi, PandasOutputApi, PolarsOutputApi, PyArrowOutputApi};
use pyo3::class::{PyTraverseError, PyVisit};
use pyo3::prelude::*;
use pyo3::types::PyType;

/// Provider selected for the lifetime of one columnar result.
pub(crate) enum ColumnarApi {
    Arrow(PyArrowOutputApi),
    Pandas(PandasOutputApi),
    Polars(PolarsOutputApi),
}

impl ColumnarApi {
    pub(crate) fn result_class(&self) -> &Py<PyType> {
        match self {
            Self::Arrow(api) => &api.table,
            Self::Pandas(api) => &api.data_frame,
            Self::Polars(api) => &api.data_frame,
        }
    }

    pub(crate) fn clone_ref(&self, py: Python<'_>) -> Self {
        match self {
            Self::Arrow(api) => Self::Arrow(api.clone_ref(py)),
            Self::Pandas(api) => Self::Pandas(api.clone_ref(py)),
            Self::Polars(api) => Self::Polars(api.clone_ref(py)),
        }
    }

    pub(crate) fn traverse(&self, visit: &PyVisit<'_>) -> Result<(), PyTraverseError> {
        match self {
            Self::Arrow(api) => api.traverse(visit),
            Self::Pandas(api) => api.traverse(visit),
            Self::Polars(api) => api.traverse(visit),
        }
    }
}

/// Retain the same Decimal class and optional output APIs selected for execution.
#[pyclass(frozen)]
pub(crate) struct OutputTypes {
    decimal: Py<PyType>,
    numpy_vector: Option<NumpyVectorApi>,
    columnar: Option<ColumnarApi>,
}

impl OutputTypes {
    pub(crate) fn new(decimal: Py<PyType>) -> Self {
        Self {
            decimal,
            numpy_vector: None,
            columnar: None,
        }
    }

    pub(crate) fn decimal_type<'py>(&self, py: Python<'py>) -> &Bound<'py, PyType> {
        self.decimal.bind(py)
    }

    /// Capture the providers selected before sending an operation.
    pub(crate) fn with_outputs(
        &self,
        py: Python<'_>,
        numpy_vector: Option<NumpyVectorApi>,
        columnar: Option<ColumnarApi>,
    ) -> Self {
        Self {
            decimal: self.decimal.clone_ref(py),
            numpy_vector,
            columnar,
        }
    }

    /// Add a private CALL decoder without changing the public result snapshot.
    pub(crate) fn with_numpy_vector(&self, py: Python<'_>, api: NumpyVectorApi) -> Self {
        self.with_outputs(py, Some(api), self.columnar().map(|api| api.clone_ref(py)))
    }

    pub(crate) fn numpy_vector(&self) -> Option<&NumpyVectorApi> {
        self.numpy_vector.as_ref()
    }

    pub(crate) fn columnar(&self) -> Option<&ColumnarApi> {
        self.columnar.as_ref()
    }
}

#[pymethods]
impl OutputTypes {
    fn __traverse__(&self, visit: PyVisit<'_>) -> Result<(), PyTraverseError> {
        visit.call(&self.decimal)?;
        if let Some(api) = &self.numpy_vector {
            api.traverse(&visit)?;
        }
        if let Some(api) = &self.columnar {
            api.traverse(&visit)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_snapshot_retains_all_provider_references() -> PyResult<()> {
        Python::initialize();
        Python::attach(|py| {
            let decimal = py
                .import("decimal")?
                .getattr("Decimal")?
                .cast_into::<PyType>()?;
            let from_stream = py.import("builtins")?.getattr("tuple")?;
            let table = py.get_type::<pyo3::types::PyDict>();
            let original = OutputTypes::new(decimal.clone().unbind()).with_outputs(
                py,
                None,
                Some(ColumnarApi::Arrow(PyArrowOutputApi {
                    table: table.clone().unbind(),
                    from_stream: from_stream.clone().unbind(),
                })),
            );
            let vector =
                crate::errors::output_capability(py, crate::providers::load_numpy_vector(py))?;
            let local = Bound::new(py, original.with_numpy_vector(py, vector.clone_ref(py)))?;
            assert!(original.numpy_vector().is_none());
            let refs = py.import("gc")?.call_method1("get_referents", (&local,))?;
            assert_eq!(refs.len()?, 5);
            for expected in [
                decimal.as_any(),
                &from_stream,
                table.as_any(),
                vector.frombuffer.bind(py),
                vector.dtype.bind(py),
            ] {
                assert!(refs.try_iter()?.any(|item| item.unwrap().is(expected)));
            }
            Ok(())
        })
    }
}
