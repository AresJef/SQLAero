//! Exact Python scalar readers; no Python objects cross into the native core.

use crate::control::{Checkpoint, callback, checkpoint};
use crate::errors;
use crate::providers::{ImportKeys, loaded_module, module_dict, provider_key};
use crate::types::OutputTypes;
use pyo3::class::{PyTraverseError, PyVisit};
use pyo3::prelude::*;
use pyo3::types::{PyDate, PyDateTime, PyDict, PyModule, PyString, PyTime, PyType};
use std::ffi::CStr;
use std::ops::Deref;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};

pub(crate) mod arrow;
pub(crate) mod async_iterable;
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

/// Initialize internal types without publishing them on the module.
pub(crate) fn prewarm(py: Python<'_>) -> PyResult<()> {
    crate::class_type::<ScalarTypes>(py)?;
    crate::class_type::<ArrowProvider>(py)?;
    crate::class_type::<ExportProof>(py)?;
    crate::class_type::<crate::types::OutputTypes>(py)?;
    numpy::prewarm(py)?;
    pandas::prewarm(py)?;
    Ok(())
}

/// Module-owned immutable type references; there is no process-global Python
/// type pointer or per-value import, and a future interpreter can own its state.
#[pyclass(frozen)]
pub(crate) struct ScalarTypes {
    async_iterable: async_iterable::Cache,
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
    module_keys: ModuleKeys,
    uuid: OptionalProvider<UuidBinding>,
    enum_type: OptionalProvider<Py<PyType>>,
    numpy: OptionalProvider<numpy::NumpyTypes>,
    pandas: OptionalProvider<pandas::PandasTypes>,
    polars: OptionalProvider<polars::PolarsTypes>,
    arrow: Py<ArrowProvider>,
    output_types: Py<OutputTypes>,
}

/// Keep the shared Arrow catalog available to owned NumPy array APIs as well
/// as direct inputs, without retaining the whole scalar registry.
#[pyclass(frozen)]
struct ArrowProvider {
    keys: ModuleKeys,
    provider: OptionalProvider<arrow::ArrowTypes>,
}

impl ArrowProvider {
    fn types(
        &self,
        py: Python<'_>,
        budget: &dyn Checkpoint,
    ) -> PyResult<Option<ProviderTypes<'_, arrow::ArrowTypes>>> {
        self.types_with_keys(py, budget, &self.keys)
    }

    fn types_with_keys(
        &self,
        py: Python<'_>,
        budget: &dyn Checkpoint,
        keys: &ModuleKeys,
    ) -> PyResult<Option<ProviderTypes<'_, arrow::ArrowTypes>>> {
        load_optional_provider(
            py,
            keys,
            &self.provider,
            Some(budget),
            |_| Ok(true),
            |module, array, bindings| {
                let Some(library) = bindings.submodule(keys, module, c"lib", b"pyarrow.lib")?
                else {
                    return Ok(None);
                };
                arrow::ArrowTypes::new(module, array, library, bindings)
            },
        )
    }
}

struct UuidBinding {
    typ: Py<PyType>,
    reader: identifier::UuidType,
}

impl ScalarTypes {
    const ATTRIBUTE: &'static CStr = c"_scalar_types";

    pub(crate) fn from_module<'py>(module: &Bound<'py, PyModule>) -> PyResult<Bound<'py, Self>> {
        Ok(errors::attribute(module.as_any(), Self::ATTRIBUTE)?.cast_into()?)
    }

    pub(crate) fn try_loaded<'py>(
        py: Python<'py>,
        on_mismatch: impl Fn(pyo3::CastIntoError<'py>) -> PyErr,
    ) -> PyResult<Option<Bound<'py, Self>>> {
        let modules = module_dict(py);
        let name = PyString::from_bytes(py, b"sqlaero._sqlaero")?;
        let Some(value) = modules.get_item(&name)? else {
            return Ok(None);
        };
        let module = value.cast_into::<PyModule>().map_err(&on_mismatch)?;
        let key = PyString::from_bytes(py, Self::ATTRIBUTE.to_bytes())?;
        let Some(registry) = module.dict().get_item(key)? else {
            return Ok(None);
        };
        registry.cast_into::<Self>().map(Some).map_err(on_mismatch)
    }

    fn enum_type<'py>(
        &self,
        value: &Bound<'py, PyAny>,
        budget: Option<&dyn Checkpoint>,
    ) -> PyResult<Option<Bound<'py, PyType>>> {
        let py = value.py();
        let current = load_optional_provider(
            py,
            &self.module_keys,
            &self.enum_type,
            budget,
            |_| Ok(true),
            |_, typ, _| Ok(Some(typ.clone().unbind())),
        )?;
        if let Some(typ) = current
            && actual_instance(value, typ.bind(py))
        {
            return Ok(Some(typ.bind(py).clone()));
        }
        // Existing members of the first qualified class retain that identity
        // after reload. Check the actual instance before admitting it.
        Ok(self
            .enum_type
            .entry
            .get()
            .map(|entry| entry.types.bind(py))
            .filter(|typ| actual_instance(value, typ))
            .cloned())
    }

    pub(crate) fn transparent<'py>(
        &self,
        value: &Bound<'py, PyAny>,
        budget: &dyn Checkpoint,
        policy: transparent::UnwrapPolicy,
    ) -> PyResult<Option<transparent::Value<'py>>> {
        let chain = transparent::read(value, self, budget, policy, None, &[])?;
        Ok((chain.len() != 0).then_some(chain))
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
        self.with_uuid(value.py(), budget, |types| types.reader.read(value, budget))
    }

    fn is_uuid(&self, value: &Bound<'_, PyAny>, budget: Option<&dyn Checkpoint>) -> PyResult<bool> {
        self.with_uuid(value.py(), budget, |types| {
            Ok(actual_instance(value, types.typ.bind(value.py())).then_some(()))
        })
        .map(|source| source.is_some())
    }

    fn with_uuid<T>(
        &self,
        py: Python<'_>,
        budget: Option<&dyn Checkpoint>,
        read: impl Fn(&UuidBinding) -> PyResult<Option<T>>,
    ) -> PyResult<Option<T>> {
        let current = load_optional_provider(
            py,
            &self.module_keys,
            &self.uuid,
            budget,
            |_| Ok(true),
            |_, typ, _| {
                Ok(Some(UuidBinding {
                    typ: typ.clone().unbind(),
                    reader: identifier::UuidType::new(typ.clone().unbind()),
                }))
            },
        )?;
        if let Some(types) = &current
            && let Some(value) = read(types)?
        {
            return Ok(Some(value));
        }
        if let Some(entry) = self.uuid.entry.get()
            && current
                .as_deref()
                .is_none_or(|types| !std::ptr::eq(types, &entry.types))
        {
            return read(&entry.types);
        }
        Ok(None)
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
        let mut module_keys = ModuleKeys::new(py)?;
        module_keys.watch_exports = true;
        let arrow = crate::py_util::py_new(
            py,
            ArrowProvider {
                keys: ModuleKeys {
                    watch_exports: false,
                    imports: OnceLock::new(),
                    probe: module_keys.probe.clone_ref(py),
                },
                provider: OptionalProvider::dictionary_export(py, b"pyarrow", b"Array")?,
            },
        )?;
        Ok(Self {
            async_iterable: async_iterable::Cache::new(py)?,
            decimal: decimal_api,
            sequences: sequence::Types::new(py)?,
            dicts: dict::DictTypes::new(py)?,
            module_keys,
            uuid: OptionalProvider::new(py, b"uuid", b"UUID")?,
            enum_type: OptionalProvider::new(py, b"enum", b"Enum")?,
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
            numpy: OptionalProvider {
                active: Some(Mutex::default()),
                ..OptionalProvider::new(py, b"numpy", b"ndarray")?
            },
            pandas: OptionalProvider::new(py, b"pandas", b"Series")?,
            polars: OptionalProvider::new(py, b"polars", b"Series")?,
            arrow,
            output_types: crate::py_util::py_new(py, OutputTypes::new(decimal_type.unbind()))?,
        })
    }

    /// Discover an already-used optional provider, outside every primitive path.
    /// Full candidates are prepared without a cache lock and losers drop after
    /// OnceLock has returned; Python callbacks never run inside a publish lock.
    pub(crate) fn numpy_types(
        &self,
        py: Python<'_>,
        budget: Option<&dyn Checkpoint>,
    ) -> PyResult<Option<ProviderTypes<'_, numpy::NumpyTypes>>> {
        load_optional_provider(
            py,
            &self.module_keys,
            &self.numpy,
            budget,
            |_| Ok(true),
            |module, array, bindings| {
                numpy::NumpyTypes::new(module, array, &self.arrow, budget, bindings).map(Some)
            },
        )
    }

    fn numpy_current(
        &self,
        modules: &Bound<'_, PyDict>,
        numpy: &numpy::NumpyTypes,
    ) -> PyResult<bool> {
        let py = modules.py();
        let module = numpy.module(py);
        if let Some(first) = self.numpy.entry.get()
            && std::ptr::eq(&first.types, numpy)
        {
            if first.bindings.revisions(&self.module_keys).is_some() {
                return self.module_keys.probe.public_imports(modules);
            }
            if !first.bindings.matches(modules, true)? {
                return Ok(false);
            }
        } else {
            let identity = std::ptr::from_ref(numpy).addr();
            let proof = self.numpy.active.as_ref().and_then(|registry| {
                let active = registry.lock().unwrap_or_else(|e| e.into_inner());
                active
                    .iter()
                    .find(|(key, _)| *key == identity)
                    .map(|(_, proof)| proof.clone_ref(py))
            });
            let Some(proof) = proof else { return Ok(false) };
            if !proof.get().bindings.matches(modules, false)? {
                return Ok(false);
            }
        }
        Ok(modules
            .get_item(self.numpy.name.bind(py))?
            .is_some_and(|item| item.is(module))
            && self.module_keys.probe.public_imports(modules)?)
    }

    /// Discover Pandas only after the caller imported it, and publish a fully
    /// prepared interpreter-owned cache without holding a lock during Python.
    pub(crate) fn pandas_types(
        &self,
        py: Python<'_>,
        numpy: &numpy::NumpyTypes,
        budget: Option<&dyn Checkpoint>,
    ) -> PyResult<Option<ProviderTypes<'_, pandas::PandasTypes>>> {
        load_optional_provider(
            py,
            &self.module_keys,
            &self.pandas,
            budget,
            |modules| self.numpy_current(modules, numpy),
            |module, series, bindings| {
                let numpy = numpy.module(py);
                if !bindings
                    .import(self.numpy.name.bind(py))?
                    .is_some_and(|current| current.is(numpy))
                    || self.module_keys.initializing(numpy)?
                {
                    return Ok(None);
                }
                let types =
                    pandas::PandasTypes::new(module, series, numpy, &self.module_keys, bindings)?;
                // Read NumPy readiness after the Pandas submodule descriptors.
                if !bindings.ready(&self.module_keys, numpy)? {
                    return Ok(None);
                }
                Ok(types)
            },
        )
    }

    /// Discover the current Arrow catalog without importing PyArrow.
    fn arrow_types(
        &self,
        py: Python<'_>,
        budget: &dyn Checkpoint,
    ) -> PyResult<Option<ProviderTypes<'_, arrow::ArrowTypes>>> {
        self.arrow
            .get()
            .types_with_keys(py, budget, &self.module_keys)
    }

    /// Retain complete provider identities without caching absence or holding
    /// a publish lock during Python preparation and losing-candidate drops.
    pub(crate) fn polars_types(
        &self,
        py: Python<'_>,
        budget: &dyn Checkpoint,
    ) -> PyResult<Option<ProviderTypes<'_, polars::PolarsTypes>>> {
        if self.polars.entry.get().is_none() {
            crate::control::check(py, budget)?;
        }
        load_optional_provider(
            py,
            &self.module_keys,
            &self.polars,
            Some(budget),
            |_| Ok(true),
            |module, series, bindings| {
                // A cold lazy module may publish both anchors together. Only
                // trust what it installs in the dictionary, never its return
                // value. A missing cached binding must not invoke the hook.
                if self.polars.entry.get().is_none() && !module.dict().contains("DataFrame")? {
                    callback(py, Some(budget), || module.getattr_opt(c"DataFrame"))?;
                }
                polars::PolarsTypes::new(module, series, bindings)
            },
        )
    }
}

// PyO3 exposes Watch, Unwatch and ClearWatcher but omits the registration
// prototype. The public CPython enum is passed as a C int on supported ABIs.
unsafe extern "C" {
    fn PyDict_AddWatcher(
        callback: unsafe extern "C" fn(
            std::ffi::c_int,
            *mut pyo3::ffi::PyObject,
            *mut pyo3::ffi::PyObject,
            *mut pyo3::ffi::PyObject,
        ) -> std::ffi::c_int,
    ) -> std::ffi::c_int;
}

// Each callback has a static target, even during concurrent teardown.
// A second registry or an exhausted interpreter falls back to live scans.
struct Watch {
    claimed: AtomicBool,
    revision: AtomicU64,
}

static WATCHES: [Watch; 5] = [const {
    Watch {
        claimed: AtomicBool::new(false),
        revision: AtomicU64::new(1),
    }
}; 5];

unsafe extern "C" fn exports_changed<const INDEX: usize>(
    _: std::ffi::c_int,
    _: *mut pyo3::ffi::PyObject,
    _: *mut pyo3::ffi::PyObject,
    _: *mut pyo3::ffi::PyObject,
) -> std::ffi::c_int {
    WATCHES[INDEX].revision.fetch_add(1, Ordering::Release);
    0
}

struct Registration {
    interpreter: usize,
    slot: std::ffi::c_int,
    watch: &'static Watch,
    validated: AtomicU64,
}

impl Registration {
    fn watch(&self, dict: &Bound<'_, PyDict>) -> bool {
        let result = pyo3::sync::critical_section::with_critical_section(dict, || {
            // SAFETY: the attached interpreter owns both the slot and
            // the dictionary. Watch only sets a bit on a valid dict.
            unsafe { pyo3::ffi::PyDict_Watch(self.slot, dict.as_ptr()) }
        });
        if result < 0 {
            // SAFETY: clear only the optional watch failure after unlock.
            unsafe { pyo3::ffi::PyErr_Clear() };
        }
        result == 0
    }

    fn new<const INDEX: usize>() -> Option<Self> {
        let interpreter = crate::watcher_interpreter()?;
        let watch = &WATCHES[INDEX];
        if watch.claimed.swap(true, Ordering::AcqRel) {
            return None;
        }
        // SAFETY: the callback uses only static atomics and the documented ABI.
        let slot = unsafe { PyDict_AddWatcher(exports_changed::<INDEX>) };
        if slot < 0 {
            // SAFETY: discard only the optional registration error.
            unsafe { pyo3::ffi::PyErr_Clear() };
            watch.claimed.store(false, Ordering::Release);
            return None;
        }
        Some(Self {
            interpreter,
            slot,
            watch,
            validated: AtomicU64::new(0),
        })
    }

    fn release(&self, py: Python<'_>, bindings: &ProviderBindings) {
        for dict in bindings.dictionaries() {
            self.unwatch(dict.bind(py));
        }
        self.clear();
    }

    fn unwatch(&self, dict: &Bound<'_, PyDict>) {
        pyo3::sync::critical_section::with_critical_section(dict, || {
            // SAFETY: the owner retains the dictionary and the attached
            // interpreter owns this slot until ClearWatcher below.
            unsafe {
                if pyo3::ffi::PyDict_Unwatch(self.slot, dict.as_ptr()) < 0 {
                    pyo3::ffi::PyErr_Clear();
                }
            }
        });
    }

    fn clear(&self) {
        // SAFETY: all marks have been removed in the owning interpreter.
        unsafe {
            if pyo3::ffi::PyDict_ClearWatcher(self.slot) < 0 {
                pyo3::ffi::PyErr_Clear();
            }
        }
        self.watch.claimed.store(false, Ordering::Release);
    }
}

#[pymethods]
impl ScalarTypes {
    fn __traverse__(&self, visit: PyVisit<'_>) -> Result<(), PyTraverseError> {
        self.async_iterable.traverse(&visit)?;
        self.decimal.traverse(&visit)?;
        visit.call(&self.utc)?;
        visit.call(&self.fixed_timezone)?;
        visit.call(&self.fixed_timezone_offset)?;
        visit.call(&self.datetime_offset)?;
        visit.call(&self.time_offset)?;
        visit.call(&self.struct_time)?;
        visit.call(&self.struct_time_offset_name)?;
        self.sequences.traverse(&visit)?;
        self.dicts.traverse(&visit)?;
        self.module_keys.probe.traverse(&visit)?;
        self.uuid.traverse(&visit, |binding, visit| {
            visit.call(&binding.typ)?;
            binding.reader.traverse(visit)
        })?;
        self.enum_type
            .traverse(&visit, |typ, visit| visit.call(typ))?;
        self.numpy.traverse(&visit, numpy::NumpyTypes::traverse)?;
        self.pandas
            .traverse(&visit, pandas::PandasTypes::traverse)?;
        self.polars
            .traverse(&visit, polars::PolarsTypes::traverse)?;
        visit.call(&self.arrow)?;
        visit.call(&self.output_types)
    }
}

#[pymethods]
impl ArrowProvider {
    fn __traverse__(&self, visit: PyVisit<'_>) -> Result<(), PyTraverseError> {
        self.keys.probe.traverse(&visit)?;
        self.provider.traverse(&visit, arrow::ArrowTypes::traverse)
    }
}

#[pymethods]
impl ExportProof {
    fn __traverse__(&self, visit: PyVisit<'_>) -> Result<(), PyTraverseError> {
        self.bindings.traverse(&visit)
    }
}

impl Drop for ScalarTypes {
    fn drop(&mut self) {
        let Some(interpreter) = crate::watcher_interpreter() else {
            return;
        };
        // SAFETY: watcher_interpreter verified live attachment. Keep the
        // owned exception out of optional cleanup until the final restore.
        let (py, pending) = unsafe {
            (
                Python::assume_attached(),
                pyo3::ffi::PyErr_GetRaisedException(),
            )
        };
        for bindings in [
            self.numpy.entry.get().map(|entry| &entry.bindings),
            self.pandas.entry.get().map(|entry| &entry.bindings),
            self.polars.entry.get().map(|entry| &entry.bindings),
            self.arrow
                .get()
                .provider
                .entry
                .get()
                .map(|entry| &entry.bindings),
        ]
        .into_iter()
        .flatten()
        {
            if let Some(registration) = bindings.registration.get()
                && registration.interpreter == interpreter
            {
                registration.release(py, bindings);
            }
        }
        if let Some(imports) = self.module_keys.imports.get()
            && imports.interpreter == interpreter
        {
            // The internal import dictionary lives for this interpreter.
            imports.unwatch(&module_dict(py));
            imports.clear();
        }
        // SAFETY: restore the same owned reference (or null), stealing it.
        unsafe { pyo3::ffi::PyErr_SetRaisedException(pending) };
    }
}

struct ModuleKeys {
    watch_exports: bool,
    imports: OnceLock<Registration>,
    probe: ImportKeys,
}

impl ModuleKeys {
    fn new(py: Python<'_>) -> PyResult<Self> {
        Ok(Self {
            watch_exports: false,
            imports: OnceLock::new(),
            probe: ImportKeys::new(py)?,
        })
    }

    fn initializing(&self, module: &Bound<'_, PyModule>) -> PyResult<bool> {
        self.probe.initializing(module)
    }

    fn watch_imports(&self, modules: &Bound<'_, PyDict>) {
        // The static claim selects a single installer. Never hold a
        // publication lock while attaching a dictionary watcher.
        if self.imports.get().is_none()
            && let Some(registration) = Registration::new::<4>()
        {
            if registration.watch(modules) {
                let _ = self.imports.set(registration);
            } else {
                registration.clear();
            }
        }
    }
}

/// The first complete catalog remains available for its original class.
/// A successor catalog is owned only for the current operation.
struct OptionalProvider<T> {
    name: Py<PyString>,
    export: Py<PyString>,
    lazy_export: bool,
    entry: OnceLock<ProviderEntry<T>>,
    active: Option<ActiveProofs>,
}

struct ProviderEntry<T> {
    module: Py<PyModule>,
    export: Py<PyType>,
    bindings: ProviderBindings,
    types: T,
}

/// Bindings consumed during preparation, including owners of nested exports.
/// A warm check uses only owned dictionary lookups with retained string keys.
#[derive(Default)]
struct ProviderBindings {
    entries: Vec<ProviderBinding>,
    registration: OnceLock<Registration>,
    validated_imports: AtomicU64,
    specs: Vec<SpecBinding>,
    specs_revision: AtomicU64,
    // Import bindings occupy the prefix for live scans after table changes.
    imports: usize,
    ready_modules: Vec<Py<PyModule>>,
    used_lazy_attribute: bool,
    changed_during_preparation: bool,
}

struct SpecBinding {
    dict: Py<PyDict>,
    key: Py<PyString>,
    spec: Py<PyAny>,
}

struct ProviderBinding {
    // None refers to the interpreter's current import dictionary. Keeping a
    // strong reference to sys.modules would keep the extension alive through
    // its own provider registry.
    dict: Option<Py<PyDict>>,
    key: Py<PyString>,
    value: Option<Py<PyAny>>,
}

impl ProviderBindings {
    fn traverse(&self, visit: &PyVisit<'_>) -> Result<(), PyTraverseError> {
        for entry in &self.entries {
            visit.call(&entry.dict)?;
            visit.call(&entry.key)?;
            visit.call(&entry.value)?;
        }
        for spec in &self.specs {
            visit.call(&spec.dict)?;
            visit.call(&spec.key)?;
            visit.call(&spec.spec)?;
        }
        for module in &self.ready_modules {
            visit.call(module)?;
        }
        Ok(())
    }

    fn item<'py>(
        &mut self,
        dict: &Bound<'py, PyDict>,
        key: &Bound<'py, PyString>,
    ) -> PyResult<Option<Bound<'py, PyAny>>> {
        let value = dict.get_item(key)?;
        self.record(Some(dict.clone().unbind()), key, value.as_ref())?;
        Ok(value)
    }

    fn import<'py>(&mut self, key: &Bound<'py, PyString>) -> PyResult<Option<Bound<'py, PyAny>>> {
        let value = module_dict(key.py()).get_item(key)?;
        self.record(None, key, value.as_ref())?;
        Ok(value)
    }

    fn record(
        &mut self,
        dict: Option<Py<PyDict>>,
        key: &Bound<'_, PyString>,
        value: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<()> {
        let key_bytes = key.to_str()?.as_bytes();
        for entry in &self.entries {
            if entry.dict.as_ref().map(Py::as_ptr) == dict.as_ref().map(Py::as_ptr)
                && (entry.key.as_ptr() == key.as_ptr()
                    || entry.key.bind(key.py()).to_str()?.as_bytes() == key_bytes)
            {
                // A catalog built from mixed exports must fail validation.
                self.changed_during_preparation |=
                    entry.value.as_ref().map(Py::as_ptr) != value.map(Bound::as_ptr);
                return Ok(());
            }
        }
        self.entries
            .try_reserve(1)
            .map_err(|_| errors::memory_error(key.py()))?;
        let entry = ProviderBinding {
            dict,
            key: key.clone().unbind(),
            value: value.map(|value| value.clone().unbind()),
        };
        if entry.dict.is_none() {
            self.entries.insert(self.imports, entry);
            self.imports += 1;
        } else {
            self.entries.push(entry);
        }
        Ok(())
    }

    fn export<'py>(
        &mut self,
        module: &Bound<'py, PyModule>,
        name: &CStr,
    ) -> PyResult<Option<Bound<'py, PyAny>>> {
        let key = provider_key(module.py(), name.to_bytes())?.into_bound(module.py());
        self.item(&module.dict(), &key)
    }

    fn attribute<'py>(
        &mut self,
        module: &Bound<'py, PyModule>,
        name: &CStr,
    ) -> PyResult<Bound<'py, PyAny>> {
        if let Some(value) = self.export(module, name)? {
            return Ok(value);
        }
        // Preserve the cold attribute protocol and its original error. A
        // successful lazy result cannot be verified through the dictionary.
        self.used_lazy_attribute = true;
        errors::attribute(module.as_any(), name)
    }

    /// Reimport may leave one binding absent. Never let either binding
    /// override a conflicting identity or a negative import entry.
    fn submodule<'py>(
        &mut self,
        keys: &ModuleKeys,
        package: &Bound<'py, PyModule>,
        name: &CStr,
        qualified: &[u8],
    ) -> PyResult<Option<Bound<'py, PyModule>>> {
        let py = package.py();
        let attribute = self.export(package, name)?;
        let imported = self.import(provider_key(py, qualified)?.bind(py))?;
        if let (Some(left), Some(right)) = (&attribute, &imported)
            && !left.is(right)
        {
            return Ok(None);
        }
        let Some(module) = imported
            .or(attribute)
            .and_then(|value| value.cast_into::<PyModule>().ok())
        else {
            return Ok(None);
        };
        Ok(self.ready(keys, &module)?.then_some(module))
    }

    fn ready(&mut self, keys: &ModuleKeys, module: &Bound<'_, PyModule>) -> PyResult<bool> {
        if keys.initializing(module)? {
            return Ok(false);
        }
        self.ready_modules
            .try_reserve(1)
            .map_err(|_| errors::memory_error(module.py()))?;
        self.ready_modules.push(module.clone().unbind());
        Ok(true)
    }

    fn dictionaries(&self) -> impl Iterator<Item = &Py<PyDict>> {
        self.entries
            .iter()
            .enumerate()
            .filter_map(|(index, entry)| {
                let dict = entry.dict.as_ref()?;
                let seen = self.entries[..index].iter().any(|previous| {
                    previous
                        .dict
                        .as_ref()
                        .is_some_and(|old| old.as_ptr() == dict.as_ptr())
                });
                (!seen).then_some(dict)
            })
    }

    fn observe(&self, name: &Bound<'_, PyString>) -> PyResult<()> {
        let registration = match name.to_str()? {
            "numpy" => Registration::new::<0>(),
            "pandas" => Registration::new::<1>(),
            "pyarrow" => Registration::new::<2>(),
            "polars" => Registration::new::<3>(),
            _ => None,
        };
        if let Some(registration) = registration {
            // Only the publication winner can install a registration.
            if self
                .dictionaries()
                .all(|dict| registration.watch(dict.bind(name.py())))
            {
                let _ = self.registration.set(registration);
            } else {
                registration.release(name.py(), self);
            }
        }
        Ok(())
    }

    // Only the registry that owns both slots may use this proof. Detached
    // owners have their own ModuleKeys and always take the live path.
    #[inline]
    fn revisions(&self, keys: &ModuleKeys) -> Option<(u64, u64)> {
        let imports = keys.imports.get()?;
        let exports = self.registration.get()?;
        let table = imports.watch.revision.load(Ordering::Acquire);
        let catalog = exports.watch.revision.load(Ordering::Acquire);
        (self.validated_imports.load(Ordering::Acquire) == table
            && exports.validated.load(Ordering::Acquire) == catalog)
            .then_some((table, catalog))
    }

    // Reuse only spec identities from watched dictionaries. Always read
    // the dynamic flag, and stop reusing later specs after any callback
    // that invalidates the catalog.
    fn retain_specs(&mut self, keys: &ModuleKeys, primary: &Bound<'_, PyModule>) -> PyResult<()> {
        let py = primary.py();
        let mut specs = Vec::new();
        if specs
            .try_reserve_exact(1 + self.ready_modules.len())
            .is_err()
        {
            return Ok(());
        }
        for owner in
            std::iter::once(primary).chain(self.ready_modules.iter().map(|item| item.bind(py)))
        {
            let dict = owner.dict();
            if !self.dictionaries().any(|item| item.is(&dict)) {
                return Ok(());
            }
            let Some(spec) = dict.get_item(keys.probe.spec.bind(py))? else {
                return Ok(());
            };
            if spec.is(module_dict(py)) {
                return Ok(());
            }
            specs.push(SpecBinding {
                dict: dict.unbind(),
                key: keys.probe.spec.clone_ref(py),
                spec: spec.unbind(),
            });
        }
        self.specs = specs;
        Ok(())
    }

    fn validate_specs(&self, py: Python<'_>, revision: u64) -> PyResult<()> {
        for item in &self.specs {
            if !item
                .dict
                .bind(py)
                .get_item(item.key.bind(py))?
                .is_some_and(|value| value.is(&item.spec))
            {
                // A replacement spec needs a live lookup but does not
                // invalidate the provider's otherwise unchanged types.
                return Ok(());
            }
        }
        self.specs_revision.store(revision, Ordering::Release);
        Ok(())
    }

    fn dependencies_ready(&self, keys: &ModuleKeys, py: Python<'_>) -> PyResult<bool> {
        for dependency in &self.ready_modules {
            if keys.initializing(dependency.bind(py))? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn matches(&self, modules: &Bound<'_, PyDict>, watch_exports: bool) -> PyResult<bool> {
        if self.changed_during_preparation {
            return Ok(false);
        }
        let py = modules.py();
        // Detached Arrow owners always scan, even after ScalarTypes drops.
        let registration = self.registration.get().filter(|_| watch_exports);
        let mut entries = &self.entries[..];
        let mut revision = 0;
        if let Some(registration) = registration {
            revision = registration.watch.revision.load(Ordering::Acquire);
            if registration.validated.load(Ordering::Acquire) == revision {
                entries = &entries[..self.imports];
            } else {
                // Notification precedes the store. Synchronize with every
                // writer already counted before scanning and rearming.
                for dict in self.dictionaries() {
                    pyo3::sync::critical_section::with_critical_section(dict.bind(py), || {});
                }
                self.validate_specs(py, revision)?;
            }
        }
        for entry in entries {
            let dictionary = entry.dict.as_ref().map_or(modules, |dict| dict.bind(py));
            let actual = dictionary.get_item(entry.key.bind(py))?;
            if actual.as_ref().map(Bound::as_ptr) != entry.value.as_ref().map(Py::as_ptr) {
                return Ok(false);
            }
        }
        if let Some(registration) = registration {
            if registration.watch.revision.load(Ordering::Acquire) != revision {
                return Ok(false);
            }
            if entries.len() != self.imports {
                registration.validated.store(revision, Ordering::Release);
            }
        }
        Ok(true)
    }
}

// pandas_types receives the bare NumPy reference. Keep successor proofs
// discoverable for exactly the lifetime of their boxed catalog. The address
// is an identity token only, never dereferenced. Reentrant and concurrent
// calls can hold different catalogs even for the same module.
type ActiveProofs = Mutex<Vec<(usize, Py<ExportProof>)>>;

#[pyclass(frozen)]
struct ExportProof {
    bindings: ProviderBindings,
}

pub(crate) struct ActiveProof<'a> {
    registry: &'a ActiveProofs,
    identity: usize,
}

impl Drop for ActiveProof<'_> {
    fn drop(&mut self) {
        // Release Python owners only after unlocking.
        let _removed = {
            let mut active = self.registry.lock().unwrap_or_else(|e| e.into_inner());
            active
                .iter()
                .position(|(key, _)| *key == self.identity)
                .map(|index| active.swap_remove(index))
        };
    }
}

pub(crate) enum ProviderTypes<'a, T> {
    Cached(&'a T),
    Current(Option<ActiveProof<'a>>, Box<T>),
}

impl<T> Deref for ProviderTypes<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        match self {
            Self::Cached(types) => types,
            Self::Current(_proof, types) => types,
        }
    }
}

impl<T> OptionalProvider<T> {
    fn traverse(
        &self,
        visit: &PyVisit<'_>,
        visit_types: impl FnOnce(&T, &PyVisit<'_>) -> Result<(), PyTraverseError>,
    ) -> Result<(), PyTraverseError> {
        visit.call(&self.name)?;
        visit.call(&self.export)?;
        if let Some(entry) = self.entry.get() {
            visit.call(&entry.module)?;
            visit.call(&entry.export)?;
            entry.bindings.traverse(visit)?;
            visit_types(&entry.types, visit)?;
        }
        if let Some(active) = &self.active {
            // Writers never detach or call Python while holding this lock.
            let proofs = active.lock().unwrap_or_else(|error| error.into_inner());
            for (_, proof) in proofs.iter() {
                visit.call(proof)?;
            }
        }
        Ok(())
    }

    fn new(py: Python<'_>, name: &[u8], export: &[u8]) -> PyResult<Self> {
        Ok(Self {
            name: provider_key(py, name)?,
            export: provider_key(py, export)?,
            lazy_export: true,
            entry: OnceLock::new(),
            active: None,
        })
    }

    fn temporary(
        &self,
        py: Python<'_>,
        types: T,
        bindings: ProviderBindings,
    ) -> PyResult<ProviderTypes<'_, T>> {
        let types = crate::py_util::boxed(py, types)?;
        let proof = if let Some(registry) = &self.active {
            let identity = std::ptr::from_ref(types.as_ref()).addr();
            let proof = crate::py_util::py_new(py, ExportProof { bindings })?;
            let mut active = registry.lock().unwrap_or_else(|e| e.into_inner());
            if active.try_reserve(1).is_err() {
                drop(active);
                return Err(errors::memory_error(py));
            }
            active.push((identity, proof));
            Some(ActiveProof { registry, identity })
        } else {
            None
        };
        Ok(ProviderTypes::Current(proof, types))
    }

    fn dictionary_export(py: Python<'_>, name: &[u8], export: &[u8]) -> PyResult<Self> {
        let mut provider = Self::new(py, name, export)?;
        provider.lazy_export = false;
        Ok(provider)
    }
}

fn load_optional_provider<'a, T>(
    py: Python<'_>,
    keys: &ModuleKeys,
    provider: &'a OptionalProvider<T>,
    budget: Option<&dyn Checkpoint>,
    validate_dependency: impl Fn(&Bound<'_, PyDict>) -> PyResult<bool>,
    prepare: impl FnMut(
        &Bound<'_, PyModule>,
        &Bound<'_, PyType>,
        &mut ProviderBindings,
    ) -> PyResult<Option<T>>,
) -> PyResult<Option<ProviderTypes<'a, T>>> {
    let modules = module_dict(py);
    let mut checked = None;
    if let Some(entry) = provider.entry.get()
        && let Some(before) = entry.bindings.revisions(keys)
    {
        let module = entry.module.bind(py);
        let bindings = &entry.bindings;
        if !keys.probe.public_imports(&modules)? {
            return Ok(None);
        }
        let cached = !bindings.specs.is_empty()
            && bindings.specs_revision.load(Ordering::Acquire) == before.1;
        let initializing = if cached {
            keys.probe
                .spec_initializing(bindings.specs[0].spec.bind(py))?
        } else {
            keys.initializing(module)?
        };
        if initializing {
            return Ok(None);
        }
        let mut ready = true;
        for (index, dependency) in bindings.ready_modules.iter().enumerate() {
            let pending = if cached && bindings.revisions(keys) == Some(before) {
                keys.probe
                    .spec_initializing(bindings.specs[index + 1].spec.bind(py))?
            } else {
                keys.initializing(dependency.bind(py))?
            };
            if pending {
                ready = false;
                break;
            }
        }
        if ready
            && (entry.bindings.revisions(keys) == Some(before)
                || (entry.bindings.matches(&modules, true)?
                    && modules
                        .get_item(provider.name.bind(py))?
                        .is_some_and(|found| found.is(module))))
            && keys.probe.public_imports(&modules)?
        {
            return Ok(
                validate_dependency(&modules)?.then_some(ProviderTypes::Cached(&entry.types))
            );
        }
        // A descriptor invalidated this lookup. Retain the selected module
        // for the live retry without invoking the same descriptors again.
        checked = Some(module.clone());
    }
    prepare_provider(
        &modules,
        checked,
        keys,
        provider,
        budget,
        validate_dependency,
        prepare,
    )
}

#[inline(never)]
fn prepare_provider<'a, 'py, T>(
    modules: &Bound<'py, PyDict>,
    mut checked: Option<Bound<'py, PyModule>>,
    keys: &ModuleKeys,
    provider: &'a OptionalProvider<T>,
    budget: Option<&dyn Checkpoint>,
    validate_dependency: impl Fn(&Bound<'_, PyDict>) -> PyResult<bool>,
    mut prepare: impl FnMut(
        &Bound<'_, PyModule>,
        &Bound<'_, PyType>,
        &mut ProviderBindings,
    ) -> PyResult<Option<T>>,
) -> PyResult<Option<ProviderTypes<'a, T>>> {
    let py = modules.py();
    let name = provider.name.bind(py);
    let export_name = provider.export.bind(py);
    for _ in 0..2 {
        let recheck = checked.is_some();
        let revision = keys
            .imports
            .get()
            .filter(|_| {
                provider
                    .entry
                    .get()
                    .is_some_and(|entry| entry.bindings.registration.get().is_some())
            })
            .map(|imports| {
                // Notification precedes the store. Synchronize before scanning.
                let revision = imports.watch.revision.load(Ordering::Acquire);
                pyo3::sync::critical_section::with_critical_section(modules, || {});
                revision
            });
        let module = if let Some(module) = checked.take() {
            module
        } else {
            if !keys.probe.public_imports(modules)? {
                return Ok(None);
            }
            let Some(module) = loaded_module(modules, name)? else {
                return Ok(None);
            };
            if keys.initializing(&module)? {
                return Ok(None);
            }
            module
        };
        let current = |bindings: &ProviderBindings,
                       export: &Bound<'_, PyAny>,
                       lazy: bool|
         -> PyResult<bool> {
            Ok(bindings.dependencies_ready(keys, py)?
                && bindings.matches(modules, keys.watch_exports)?
                && module
                    .dict()
                    .get_item(export_name)?
                    .as_ref()
                    .map_or(lazy, |item| item.is(export))
                && modules.get_item(name)?.is_some_and(|item| item.is(&module))
                && keys.probe.public_imports(modules)?)
        };
        if !recheck
            && let Some(entry) = provider.entry.get()
            && module.is(entry.module.bind(py))
            && current(&entry.bindings, entry.export.bind(py), false)?
        {
            if let Some(revision) = revision {
                // A concurrent update leaves this stamp stale, never current.
                entry
                    .bindings
                    .validated_imports
                    .store(revision, Ordering::Release);
            }
            return Ok(validate_dependency(modules)?.then_some(ProviderTypes::Cached(&entry.types)));
        }
        if !keys.probe.public_imports(modules)? {
            return Ok(None);
        }
        if !modules.get_item(name)?.is_some_and(|item| item.is(&module)) {
            continue;
        }
        let dictionary = module.dict();
        let binding = dictionary.get_item(export_name)?;
        if binding.is_none() && !provider.lazy_export {
            return Ok(None);
        }
        let mut bindings = ProviderBindings::default();
        if provider.active.is_some() {
            bindings.record(
                Some(dictionary.clone().unbind()),
                export_name,
                binding.as_ref(),
            )?;
        }
        let prepared = callback(py, budget, || {
            let export = match &binding {
                Some(value) => Some(value.clone()),
                None => module.getattr_opt(export_name)?,
            };
            let Some(export) = export else {
                return Ok(None);
            };
            let export = export.cast_into::<PyType>()?;
            Ok(prepare(&module, &export, &mut bindings)?.map(|types| (export, types)))
        })?;
        let Some((export, types)) = prepared else {
            return Ok(None);
        };
        checkpoint(py, budget)?;
        if keys.watch_exports
            && binding.is_some()
            && !bindings.entries.is_empty()
            && !bindings.used_lazy_attribute
            && provider.entry.get().is_none()
        {
            bindings.record(Some(dictionary.unbind()), export_name, Some(&export))?;
            bindings.retain_specs(keys, &module)?;
        }
        if keys.initializing(&module)? || !current(&bindings, &export, binding.is_none())? {
            continue;
        }
        if !validate_dependency(modules)? {
            return Ok(None);
        }
        if binding.is_some() && !bindings.used_lazy_attribute && provider.entry.get().is_none() {
            let entry = ProviderEntry {
                module: module.clone().unbind(),
                export: export.clone().unbind(),
                bindings,
                types,
            };
            match provider.entry.set(entry) {
                Ok(()) => {
                    let Some(winner) = provider.entry.get() else {
                        return Ok(None);
                    };
                    if keys.watch_exports && !winner.bindings.entries.is_empty() {
                        winner.bindings.observe(name)?;
                        if winner.bindings.registration.get().is_some() {
                            keys.watch_imports(modules);
                        }
                    }
                    return Ok(Some(ProviderTypes::Cached(&winner.types)));
                }
                Err(loser) => {
                    return provider
                        .temporary(py, loser.types, loser.bindings)
                        .map(Some);
                }
            }
        }
        return provider.temporary(py, types, bindings).map(Some);
    }
    Ok(None)
}

#[cfg(test)]
#[test]
fn provider_observation_rearms_and_drop_preserves_raised_exception() {
    Python::initialize();
    Python::attach(|py| {
        let types = ScalarTypes::new(py).unwrap();
        let module = PyModule::new(py, "probe").unwrap();
        let series = py.get_type::<PyString>();
        module.add("DataFrame", py.get_type::<PyDict>()).unwrap();
        let mut bindings = ProviderBindings::default();
        let catalog = polars::PolarsTypes::new(&module, &series, &mut bindings)
            .unwrap()
            .unwrap();
        let entry = crate::py_util::once_try_init(&types.polars.entry, || {
            Ok(ProviderEntry {
                module: module.clone().unbind(),
                export: series.unbind(),
                types: catalog,
                bindings,
            })
        })
        .unwrap();
        let bindings = &entry.bindings;
        bindings.observe(types.polars.name.bind(py)).unwrap();
        let modules = module_dict(py);
        assert!(bindings.matches(&modules, true).unwrap());
        let registration = bindings.registration.get().unwrap();
        let revision = || registration.watch.revision.load(Ordering::Acquire);
        let initial = revision();
        let numpy = PyModule::new(py, "numpy").unwrap();
        numpy.add("ndarray", py.get_type::<PyDict>()).unwrap();
        let mut other = ProviderBindings::default();
        other.export(&numpy, c"ndarray").unwrap();
        other.observe(types.numpy.name.bind(py)).unwrap();
        let numpy_watch = other.registration.get().unwrap();
        assert!(other.matches(&modules, true).unwrap());
        let before = numpy_watch.validated.load(Ordering::Acquire);
        py.run(
            c"import sys, contextlib, io\nwith contextlib.redirect_stdout(io.StringIO()):\n    sys._sqlaero_probe = True\n    del sys._sqlaero_probe",
            Some(&PyDict::new(py)),
            None,
        ).unwrap();
        assert_eq!(numpy_watch.watch.revision.load(Ordering::Acquire), before);
        numpy.add("linalg", true).unwrap();
        let after = numpy_watch.watch.revision.load(Ordering::Acquire);
        assert_ne!(after, before);
        assert!(other.matches(&modules, true).unwrap());
        assert_eq!(numpy_watch.validated.load(Ordering::Acquire), after);
        numpy_watch.release(py, &other);
        assert_eq!(revision(), initial);
        module.add("testing", true).unwrap();
        assert_ne!(revision(), initial);
        assert!(bindings.matches(&modules, true).unwrap());
        assert_eq!(registration.validated.load(Ordering::Acquire), revision());
        module.add("DataFrame", py.None()).unwrap();
        assert!(!bindings.matches(&modules, true).unwrap());
        let error = pyo3::exceptions::PyValueError::new_err("pending");
        let original = error.value(py).clone();
        error.restore(py);
        drop(types);
        assert!(PyErr::fetch(py).value(py).is(&original));
    });
}
