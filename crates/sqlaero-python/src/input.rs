//! Exact Python scalar readers; no Python objects cross into the native core.

use crate::control::{Checkpoint, callback, checkpoint};
use crate::errors;
use crate::types::OutputTypes;
use pyo3::prelude::*;
use pyo3::types::{PyDate, PyDateTime, PyDict, PyModule, PyString, PyTime, PyType};

use std::sync::OnceLock;

pub(crate) mod arrow;
mod attribute;
mod buffer;
pub(crate) mod cell;
pub(crate) mod decimal;
mod diagnostic;
pub(crate) mod dict;
mod identifier;
pub(crate) mod integer;
pub(crate) mod numpy;
pub(crate) mod pandas;
pub(crate) mod polars;
pub(crate) mod primitive;
pub(crate) mod record;
pub(crate) mod scalar_source;
pub(crate) mod sequence;
pub(crate) mod source;
pub(crate) mod standard;
mod temporal;
pub(crate) use temporal::delta;
pub(crate) mod transparent;
pub(crate) mod unicode;

/// Test the actual type hierarchy without invoking an object's __class__ hook.
pub(crate) fn actual_instance(value: &Bound<'_, PyAny>, base: &Bound<'_, PyType>) -> bool {
    actual_type_is_subtype(&value.get_type(), base)
}

/// Compare an already retained actual type against a canonical base.
pub(crate) fn actual_type_is_subtype(
    candidate: &Bound<'_, PyType>,
    base: &Bound<'_, PyType>,
) -> bool {
    // SAFETY: both references denote live actual type objects. The public
    // subtype predicate consults their MRO and does not call Python code.
    unsafe { pyo3::ffi::PyType_IsSubtype(candidate.as_ptr().cast(), base.as_ptr().cast()) != 0 }
}

/// Module-owned immutable type references; there is no process-global Python
/// type pointer or per-value import, and a future interpreter can own its state.
#[pyclass(frozen)]
pub(crate) struct ScalarTypes {
    decimal: decimal::Api,
    utc: Py<PyAny>,
    fixed_timezone: Py<PyType>,
    fixed_timezone_offset: Py<PyAny>,
    datetime_offset: Py<PyAny>,
    time_offset: Py<PyAny>,
    struct_time: Py<PyType>,
    struct_time_offset_name: Py<PyString>,
    pub(crate) sequences: sequence::Types,
    pub(crate) dicts: dict::DictTypes,
    uuid: OptionalProvider<identifier::UuidType>,
    enum_type: OptionalProvider<Py<PyType>>,
    numpy: OptionalProvider<numpy::NumpyTypes>,
    pandas: std::sync::OnceLock<pandas::PandasTypes>,
    polars: OptionalProvider<polars::PolarsTypes>,
    output_types: Py<OutputTypes>,
}

impl ScalarTypes {
    fn enum_type<'py>(
        &self,
        py: Python<'py>,
        budget: Option<&dyn Checkpoint>,
    ) -> PyResult<Option<&Bound<'py, PyType>>> {
        Ok(
            load_optional_provider(py, &self.enum_type, budget, transparent::prepare_type)?
                .map(|typ| typ.bind(py)),
        )
    }

    pub(crate) fn transparent<'py>(
        &self,
        value: &Bound<'py, PyAny>,
        budget: Option<&dyn Checkpoint>,
    ) -> PyResult<Option<transparent::Value<'py>>> {
        transparent::read(value, self, budget)
    }

    /// Describe only the failed with bounded text and no arbitrary repr
    /// or tzinfo callback. Failure to obtain this optional detail is ignored by
    /// callers so it cannot replace the real conversion exception.
    pub(crate) fn diagnostic(&self, value: &Bound<'_, PyAny>) -> PyResult<String> {
        diagnostic::value(value)
    }
    pub(crate) fn decimal(&self) -> &decimal::Api {
        &self.decimal
    }

    pub(super) fn struct_time_offset_name<'py>(&self, py: Python<'py>) -> &Bound<'py, PyString> {
        self.struct_time_offset_name.bind(py)
    }

    pub(crate) fn output_types(&self) -> &Py<OutputTypes> {
        &self.output_types
    }

    pub(crate) fn decimal_type<'py>(&self, py: Python<'py>) -> &Bound<'py, PyType> {
        self.decimal.typ(py)
    }

    pub(super) fn uuid_value(
        &self,
        value: &Bound<'_, PyAny>,
        budget: Option<&dyn Checkpoint>,
    ) -> PyResult<Option<u128>> {
        let py = value.py();
        match load_optional_provider(py, &self.uuid, budget, identifier::UuidType::new)? {
            Some(types) => types.read(value, budget),
            None => Ok(None),
        }
    }
    pub(crate) fn new(py: Python<'_>) -> PyResult<Self> {
        // PyO3's exact datetime type checks expect an initialized C API. Its
        // public constructor initializes that API fallibly; do this once at
        // module preparation, rather than allowing the first value check to
        // panic on a capsule-import failure. No temporary escapes this call.
        drop(PyDate::new(py, 1, 1, 1)?);
        let decimal = errors::module(py, c"decimal")?;
        // SAFETY: the datetime C API is initialized above. Its UTC singleton
        // remains live and from_borrowed_ptr takes a reference for this registry.
        let utc = unsafe { Bound::from_borrowed_ptr(py, pyo3::ffi::PyDateTime_TimeZone_UTC()) };
        let fixed_timezone = utc.get_type();
        let fixed_timezone_offset = errors::attribute(fixed_timezone.as_any(), c"utcoffset")?;
        let decimal_type =
            errors::attribute(decimal.as_any(), c"Decimal")?.cast_into::<PyType>()?;
        let decimal_api = decimal::Api::new(&decimal_type)?;
        // SAFETY: the static name is terminated and Python is attached. The
        // returned string belongs to this interpreter's scalar registry.
        let struct_time_offset_name = unsafe {
            Bound::from_owned_ptr_or_err(py, pyo3::ffi::PyUnicode_FromString(c"tm_gmtoff".as_ptr()))
        }?
        .cast_into::<PyString>()?
        .unbind();
        Ok(Self {
            decimal: decimal_api,
            sequences: sequence::Types::new(py)?,
            dicts: dict::DictTypes::new(py)?,
            uuid: OptionalProvider::new(py, b"uuid")?,
            enum_type: OptionalProvider::new(py, b"enum")?,
            utc: utc.unbind(),
            fixed_timezone: fixed_timezone.unbind(),
            fixed_timezone_offset: fixed_timezone_offset.unbind(),
            datetime_offset: errors::attribute(py.get_type::<PyDateTime>().as_any(), c"utcoffset")?
                .unbind(),
            time_offset: errors::attribute(py.get_type::<PyTime>().as_any(), c"utcoffset")?
                .unbind(),
            struct_time: errors::attribute(errors::module(py, c"time")?.as_any(), c"struct_time")?
                .cast_into::<PyType>()?
                .unbind(),
            struct_time_offset_name,
            numpy: OptionalProvider::new(py, b"numpy")?,
            pandas: std::sync::OnceLock::new(),
            polars: OptionalProvider::new(py, b"polars")?,
            output_types: Py::new(py, OutputTypes::new(decimal_type.unbind()))?,
        })
    }

    /// Discover an already-used optional provider, outside every primitive path.
    /// Full candidates are prepared without a cache lock and losers drop after
    /// OnceLock has returned; Python callbacks never run inside a publish lock.
    pub(crate) fn numpy_types(
        &self,
        py: Python<'_>,
        budget: Option<&dyn Checkpoint>,
    ) -> PyResult<Option<&numpy::NumpyTypes>> {
        load_optional_provider(py, &self.numpy, budget, |module| {
            numpy::NumpyTypes::new(module, budget)
        })
    }

    /// Discover Pandas only after the caller imported it, and publish a fully
    /// prepared interpreter-owned cache without holding a lock during Python.
    pub(crate) fn pandas_types(
        &self,
        py: Python<'_>,
        budget: Option<&dyn Checkpoint>,
    ) -> PyResult<Option<&pandas::PandasTypes>> {
        if let Some(types) = self.pandas.get() {
            return Ok(Some(types));
        }
        if !provider_loaded(py, b"pandas")? {
            return Ok(None);
        }
        let candidate = callback(py, budget, || pandas::PandasTypes::new(py))?;
        let _ = self.pandas.set(candidate);
        checkpoint(py, budget)?;
        Ok(self.pandas.get())
    }

    /// Retain complete provider identities without caching absence or holding
    /// a publish lock during Python preparation and losing-candidate drops.
    pub(crate) fn polars_types(
        &self,
        py: Python<'_>,
        budget: &dyn Checkpoint,
    ) -> PyResult<Option<&polars::PolarsTypes>> {
        if self.polars.get().is_none() {
            crate::control::check(py, budget)?;
        }
        load_optional_provider(py, &self.polars, Some(budget), polars::PolarsTypes::new)
    }
}

/// The lookup key and positive cache belong to the same interpreter state.
struct OptionalProvider<T> {
    name: Py<PyString>,
    types: OnceLock<T>,
}

impl<T> OptionalProvider<T> {
    fn get(&self) -> Option<&T> {
        self.types.get()
    }

    fn new(py: Python<'_>, name: &[u8]) -> PyResult<Self> {
        Ok(Self {
            name: PyString::from_bytes(py, name)?.unbind(),
            types: OnceLock::new(),
        })
    }
}

fn load_optional_provider<'a, T>(
    py: Python<'_>,
    provider: &'a OptionalProvider<T>,
    budget: Option<&dyn Checkpoint>,
    prepare: impl FnOnce(&Bound<'_, PyModule>) -> PyResult<T>,
) -> PyResult<Option<&'a T>> {
    load_optional_provider_from(py, provider, budget, || module_dict(py), prepare)
}

fn load_optional_provider_from<'a, 'py, T>(
    py: Python<'py>,
    provider: &'a OptionalProvider<T>,
    budget: Option<&dyn Checkpoint>,
    modules: impl FnOnce() -> Bound<'py, PyDict>,
    prepare: impl FnOnce(&Bound<'_, PyModule>) -> PyResult<T>,
) -> PyResult<Option<&'a T>> {
    if let Some(types) = provider.get() {
        return Ok(Some(types));
    }
    let modules = modules();
    let name = provider.name.bind(py);
    let Some(module) = modules
        .get_item(name)?
        .and_then(|value| value.cast_into::<PyModule>().ok())
    else {
        return Ok(None);
    };
    let candidate = callback(py, budget, || prepare(&module))?;
    // A module replaced during preparation must not seed the identity cache.
    if modules
        .get_item(name)?
        .is_some_and(|current| current.is(&module))
    {
        // Python work and losing-candidate cleanup are outside the publish lock.
        let _ = provider.types.set(candidate);
    } else {
        drop(candidate);
    }
    drop(module);
    checkpoint(py, budget)?;
    Ok(provider.get())
}

fn module_dict(py: Python<'_>) -> Bound<'_, PyDict> {
    // SAFETY: an attached interpreter owns this permanent exact dictionary.
    // Take an owned reference before performing owned dictionary lookups.
    unsafe {
        Bound::<PyAny>::from_borrowed_ptr(py, pyo3::ffi::PyImport_GetModuleDict())
            .cast_into_unchecked::<PyDict>()
    }
}

fn provider_loaded(py: Python<'_>, name: &[u8]) -> PyResult<bool> {
    Ok(module_dict(py)
        .get_item(PyString::from_bytes(py, name)?)?
        .is_some())
}
