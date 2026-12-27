//! Pandas public storage adapters for native input values.

use crate::control::Checkpoint;
use crate::errors;
use crate::input::attribute::GetSet;
use crate::input::numpy::{NumpyScalar, NumpyTypes};
use crate::input::source::PreparedSource;
use pyo3::exceptions::PyTypeError;
use pyo3::prelude::*;
use pyo3::types::{PyDateTime, PyModule, PyType, PyTzInfoAccess};
use sqlaero_transcode::temporal::{TimeKind, TimeUnit};
use std::ffi::CStr;

use super::{ModuleKeys, ProviderBindings};

mod source;
pub(in crate::input) use source::Suspended;

/// Pandas temporal facts retain their original native unit and precision.
pub(crate) struct PandasTemporal {
    pub(crate) ticks: i64,
    pub(crate) unit: TimeUnit,
    pub(crate) multiplier: u64,
    pub(crate) kind: TimeKind,
    pub(crate) aware: bool,
}

/// Optional canonical identities owned by this Python module's type cache.
pub(crate) struct PandasTypes {
    missing: Py<PyAny>,
    nat: Py<PyAny>,
    timestamp: Py<PyType>,
    timedelta: Py<PyType>,
    timestamp_storage: GetSet,
    timedelta_storage: GetSet,
    sources: Py<source::SourceTypes>,
}

/// Initialize internal types without publishing them on the module.
pub(crate) fn prewarm(py: Python<'_>) -> PyResult<()> {
    crate::class_type::<source::SourceTypes>(py)?;
    Ok(())
}

impl PandasTypes {
    pub(crate) fn traverse(
        &self,
        visit: &pyo3::class::PyVisit<'_>,
    ) -> Result<(), pyo3::class::PyTraverseError> {
        visit.call(&self.missing)?;
        visit.call(&self.nat)?;
        visit.call(&self.timestamp)?;
        visit.call(&self.timedelta)?;
        self.timestamp_storage.traverse(visit)?;
        self.timedelta_storage.traverse(visit)?;
        visit.call(&self.sources)
    }

    /// Prepare the already-used provider on its own optional boundary path.
    pub(super) fn new(
        module: &Bound<'_, PyModule>,
        series: &Bound<'_, PyType>,
        numpy: &Bound<'_, PyModule>,
        keys: &ModuleKeys,
        bindings: &mut ProviderBindings,
    ) -> PyResult<Option<Self>> {
        let py = module.py();
        let Some(arrays) = bindings.submodule(keys, module, c"arrays", b"pandas.arrays")? else {
            return Ok(None);
        };
        let timestamp = exact_type(bindings, module, c"Timestamp")?;
        let timedelta = exact_type(bindings, module, c"Timedelta")?;
        let missing = bindings.attribute(module, c"NA")?.unbind();
        let nat = bindings.attribute(module, c"NaT")?.unbind();
        let timestamp_storage = GetSet::new(timestamp.bind(py), c"asm8", None)?;
        let timedelta_storage = GetSet::new(timedelta.bind(py), c"asm8", None)?;
        let sources = source::SourceTypes::new(module, series, numpy, &arrays, bindings)?;
        Ok(Some(Self {
            missing,
            nat,
            timestamp_storage,
            timedelta_storage,
            timestamp,
            timedelta,
            sources: crate::py_util::py_new(py, sources)?,
        }))
    }

    pub(super) fn recognizes_source(&self, value: &Bound<'_, PyAny>) -> bool {
        self.sources.get().recognizes(value)
    }

    /// Normalize only supported public sources into the shared typed contract.
    pub(crate) fn prepare<'py>(
        &self,
        map: crate::input::source::PrepareMap,
        value: &Bound<'py, PyAny>,
        numpy: &NumpyTypes,
        budget: &dyn Checkpoint,
    ) -> PyResult<Option<Box<dyn PreparedSource<'py> + 'py>>> {
        self.sources
            .bind(value.py())
            .get()
            .prepare(map, value, numpy, budget, &self.sources)
    }

    /// Recognize only the interpreter-owned missing singletons.
    pub(super) fn is_missing(&self, value: &Bound<'_, PyAny>) -> bool {
        let py = value.py();
        value.is(self.missing.bind(py)) || value.is(self.nat.bind(py))
    }

    pub(super) fn recognizes_temporal(&self, value: &Bound<'_, PyAny>) -> bool {
        self.temporal_storage(value).is_some()
    }

    fn temporal_storage(&self, value: &Bound<'_, PyAny>) -> Option<(&GetSet, bool)> {
        let py = value.py();
        if super::actual_instance(value, self.timestamp.bind(py)) {
            Some((&self.timestamp_storage, true))
        } else if super::actual_instance(value, self.timedelta.bind(py)) {
            Some((&self.timedelta_storage, false))
        } else {
            None
        }
    }

    /// asm8 retains the canonical scalar's unit and nanoseconds. Aware
    /// Timestamp exposes UTC epoch ticks without converting through Python.
    pub(crate) fn read_temporal(
        &self,
        value: &Bound<'_, PyAny>,
        numpy: &NumpyTypes,
        budget: Option<&dyn Checkpoint>,
    ) -> PyResult<Option<PandasTemporal>> {
        let py = value.py();
        let Some((storage, timestamp)) = self.temporal_storage(value) else {
            return Ok(None);
        };
        let aware = timestamp && value.cast::<PyDateTime>()?.get_tzinfo().is_some();
        let scalar = crate::control::callback(py, budget, || storage.get(value))?;
        let Some(NumpyScalar::Temporal {
            ticks,
            unit,
            multiplier,
            kind,
        }) = numpy.read(&scalar, budget)?
        else {
            return Err(errors::builtin_message::<PyTypeError>(
                py,
                "canonical Pandas asm8 must expose its exact NumPy datetime64 or timedelta64 scalar",
            ));
        };
        Ok(Some(PandasTemporal {
            ticks,
            unit,
            multiplier,
            kind,
            aware,
        }))
    }
}

fn exact_type(
    bindings: &mut ProviderBindings,
    module: &Bound<'_, PyModule>,
    name: &CStr,
) -> PyResult<Py<PyType>> {
    Ok(bindings
        .attribute(module, name)?
        .cast_into::<PyType>()?
        .unbind())
}
