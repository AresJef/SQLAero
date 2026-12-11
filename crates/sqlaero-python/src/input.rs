//! Exact Python scalar readers; no Python objects cross into the native core.

use crate::control::{Checkpoint, callback, checkpoint};
use crate::errors;
use crate::types::OutputTypes;
use pyo3::prelude::*;
use pyo3::types::{PyBool, PyDate, PyDateTime, PyDict, PyModule, PyString, PyTime, PyType};
use pyo3::types::{PyWeakrefMethods, PyWeakrefReference};

use std::ffi::CStr;
use std::ops::Deref;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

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
        let current =
            load_optional_provider(py, &self.module_keys, &self.uuid, budget, |_, typ, _| {
                Ok(Some(UuidBinding {
                    typ: typ.clone().unbind(),
                    reader: identifier::UuidType::new(typ.clone().unbind()),
                }))
            })?;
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
        let arrow = Py::new(
            py,
            ArrowProvider {
                keys: ModuleKeys {
                    watch_exports: false,
                    registration: OnceLock::new(),
                    spec: module_keys.spec.clone_ref(py),
                    standard_spec: module_keys
                        .standard_spec
                        .as_ref()
                        .map(|typ| typ.clone_ref(py)),
                    initializing: module_keys.initializing.clone_ref(py),
                },
                provider: OptionalProvider::dictionary_export(py, b"pyarrow", b"Array")?,
            },
        )?;
        Ok(Self {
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
            numpy: OptionalProvider::new(py, b"numpy", b"ndarray")?,
            pandas: OptionalProvider::new(py, b"pandas", b"Series")?,
            polars: OptionalProvider::new(py, b"polars", b"Series")?,
            arrow,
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
    ) -> PyResult<Option<ProviderTypes<'_, numpy::NumpyTypes>>> {
        load_optional_provider(
            py,
            &self.module_keys,
            &self.numpy,
            budget,
            |module, array, bindings| {
                numpy::NumpyTypes::new(module, array, &self.arrow, budget, bindings).map(Some)
            },
        )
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
            |module, series, bindings| {
                let numpy = numpy.module(py);
                if !bindings
                    .import(self.numpy.name.bind(py))?
                    .is_some_and(|current| current.is(numpy))
                    || !bindings.ready(&self.module_keys, numpy)?
                {
                    return Ok(None);
                }
                pandas::PandasTypes::new(module, series, numpy, &self.module_keys, bindings)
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
            |module, series, _| polars::PolarsTypes::new(module, series).map(Some),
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

// One active registration per extension image also bounds use to one per
// interpreter. Other registries (including embedded tests) keep scanning.
// No Python state or callback target is reachable through these atomics.
static WATCH_CLAIMED: AtomicBool = AtomicBool::new(false);
static EXPORT_REVISION: AtomicU64 = AtomicU64::new(0);

unsafe extern "C" fn exports_changed(
    _: std::ffi::c_int,
    _: *mut pyo3::ffi::PyObject,
    _: *mut pyo3::ffi::PyObject,
    _: *mut pyo3::ffi::PyObject,
) -> std::ffi::c_int {
    EXPORT_REVISION.fetch_add(1, Ordering::Release);
    0
}

struct Registration {
    interpreter: usize,
    slot: std::ffi::c_int,
    system: Option<SystemWatch>,
}

struct SystemWatch {
    owner: Py<PyWeakrefReference>,
    revision: u64,
    modules: usize,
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

    fn watch_system(&mut self, modules: &Bound<'_, PyDict>) -> PyResult<()> {
        let py = modules.py();
        let Some(sys) = loaded_module(modules, provider_key(py, b"sys")?.bind(py))? else {
            return Ok(());
        };
        let dict = sys.dict();
        // A substitute sys.modules["sys"] must not certify its own table.
        // Require a live native sys function bound to the same module.
        let Some(function) = dict.get_item(provider_key(py, b"getrefcount")?.bind(py))? else {
            return Ok(());
        };
        // SAFETY: the live module holds its static CPython definition,
        // whose name is a constant C string. Only read that field. The
        // function is owned and checked before comparing borrowed identities.
        let genuine = unsafe {
            let definition = pyo3::ffi::PyModule_GetDef(sys.as_ptr());
            !definition.is_null()
                && !(*definition).m_name.is_null()
                && CStr::from_ptr((*definition).m_name) == c"sys"
                && pyo3::ffi::PyCFunction_Check(function.as_ptr()) != 0
                && pyo3::ffi::PySys_GetObject(c"getrefcount".as_ptr()) == function.as_ptr()
                && pyo3::ffi::PyCFunction_GetSelf(function.as_ptr()) == sys.as_ptr()
        };
        if !genuine {
            return Ok(());
        }
        let owner = PyWeakrefReference::new(&sys)?.unbind();
        let revision = EXPORT_REVISION.load(Ordering::Acquire);
        if !self.watch(&dict) {
            return Ok(());
        }
        // Only the winner installs this once. Keep no strong reference to
        // sys or its dictionary, and never dereference the address token.
        let coherent = current_imports(modules);
        self.system = Some(SystemWatch {
            owner,
            revision,
            modules: if coherent {
                modules.as_ptr() as usize
            } else {
                0
            },
        });
        Ok(())
    }
}

impl ModuleKeys {
    fn registration(&self, modules: &Bound<'_, PyDict>) -> Option<&Registration> {
        let interpreter = crate::watcher_interpreter()?;
        if let Some(registration) = self.registration.get() {
            return (registration.interpreter == interpreter).then_some(registration);
        }
        if !self.watch_exports || WATCH_CLAIMED.swap(true, Ordering::AcqRel) {
            return None;
        }
        // SAFETY: the callback has static lifetime, the documented ABI and
        // never touches Python state. No lock spans allocation or error cleanup.
        let slot = unsafe { PyDict_AddWatcher(exports_changed) };
        if slot < 0 {
            // SAFETY: registration failed on this attached thread. The
            // optional optimization must not leak its exception to callers.
            unsafe { pyo3::ffi::PyErr_Clear() };
            WATCH_CLAIMED.store(false, Ordering::Release);
            return None;
        }
        let mut registration = Registration {
            interpreter,
            slot,
            system: None,
        };
        // A missing or unusable sys owner only disables the fast check.
        let _ = registration.watch_system(modules);
        let _ = self.registration.set(registration);
        self.registration.get()
    }
}

impl Drop for ScalarTypes {
    fn drop(&mut self) {
        let Some(registration) = self.module_keys.registration.get() else {
            return;
        };
        if crate::watcher_interpreter() != Some(registration.interpreter) {
            return;
        }
        if let Some(system) = registration.system.as_ref() {
            // SAFETY: watcher_interpreter verified live attachment above.
            let py = unsafe { Python::assume_attached() };
            if let Some(owner) = system.owner.bind(py).upgrade()
                && let Ok(sys) = owner.cast::<PyModule>()
            {
                // SAFETY: the upgraded owner keeps the marked dictionary
                // live until the mark has been removed.
                unsafe { pyo3::ffi::PyDict_Unwatch(registration.slot, sys.dict().as_ptr()) };
            }
        }
        // Remove all marks before returning the ID for reuse. Only the
        // published catalogs below can use the main registry's ModuleKeys.
        for bindings in [
            self.numpy.entry.get().map(|entry| &entry.bindings),
            self.pandas.entry.get().map(|entry| &entry.bindings),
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
            for dict in bindings.dictionaries() {
                // SAFETY: the catalog still owns this dict and our watcher
                // ID is live in this interpreter until the clear below.
                unsafe { pyo3::ffi::PyDict_Unwatch(registration.slot, dict.as_ptr()) };
            }
        }
        // SAFETY: the sole owner is dropping in its attached interpreter,
        // outside finalization, after unmarking all live dictionaries.
        unsafe { pyo3::ffi::PyDict_ClearWatcher(registration.slot) };
        WATCH_CLAIMED.store(false, Ordering::Release);
    }
}

/// Intern only fixed provider vocabulary. Module dictionaries commonly
/// already own these names, so identity can discharge key comparison.
fn provider_key(py: Python<'_>, name: &[u8]) -> PyResult<Py<PyString>> {
    let mut key = PyString::from_bytes(py, name)?.into_ptr();
    // SAFETY: the interpreter is attached and key owns one exact Unicode
    // reference. InternInPlace replaces it with another owned reference.
    unsafe {
        pyo3::ffi::PyUnicode_InternInPlace(&mut key);
        Ok(Bound::from_owned_ptr_or_err(py, key)?
            .cast_into_unchecked::<PyString>()
            .unbind())
    }
}

/// Read import readiness without invoking a module's lazy attribute hook.
struct ModuleKeys {
    watch_exports: bool,
    registration: OnceLock<Registration>,
    spec: Py<PyString>,
    standard_spec: Option<Py<PyType>>,
    initializing: Py<PyString>,
}

impl ModuleKeys {
    fn new(py: Python<'_>) -> PyResult<Self> {
        Ok(Self {
            watch_exports: false,
            registration: OnceLock::new(),
            spec: provider_key(py, b"__spec__")?,
            // A hint only. The generic getter still resolves the live MRO
            // and instance value if this type is changed or substituted.
            standard_spec: match module_dict(py).get_item("_frozen_importlib")? {
                Some(module) if module.is_instance_of::<PyModule>() => module
                    .cast::<PyModule>()?
                    .dict()
                    .get_item("ModuleSpec")?
                    .and_then(|value| value.cast_into::<PyType>().ok())
                    .map(Bound::unbind),
                _ => None,
            },
            initializing: provider_key(py, b"_initializing")?,
        })
    }

    #[inline]
    fn current_imports(&self, modules: &Bound<'_, PyDict>) -> bool {
        if let Some(watch) = self.registration.get().and_then(|r| r.system.as_ref())
            && watch.revision == EXPORT_REVISION.load(Ordering::Acquire)
        {
            return watch.modules == modules.as_ptr() as usize;
        }
        current_imports(modules)
    }

    #[inline]
    fn initializing(&self, module: &Bound<'_, PyModule>) -> PyResult<bool> {
        let py = module.py();
        let Some(spec) = module.dict().get_item(self.spec.bind(py))? else {
            return Ok(false);
        };
        self.spec_initializing(&spec)
    }

    #[inline]
    fn spec_initializing(&self, spec: &Bound<'_, PyAny>) -> PyResult<bool> {
        let py = spec.py();
        if spec.is_none() {
            return Ok(false);
        }
        let flag = if self
            .standard_spec
            .as_ref()
            .is_some_and(|typ| spec.get_type_ptr() == typ.as_ptr().cast())
        {
            self.generic_flag(spec).map(Some)
        } else {
            self.synthetic_flag(spec)
        };
        match flag {
            Ok(value) => Ok(value.is_some_and(|value| value.is(PyBool::new(py, true)))),
            Err(error) if error.is_instance_of::<pyo3::exceptions::PyAttributeError>(py) => {
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }

    fn generic_flag<'py>(&self, spec: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
        // SAFETY: both operands are live and attached. CPython's generic
        // getter handles descriptor binding without calling custom
        // __getattribute__ or __getattr__ on the spec.
        unsafe {
            Bound::from_owned_ptr_or_err(
                spec.py(),
                pyo3::ffi::PyObject_GenericGetAttr(spec.as_ptr(), self.initializing.as_ptr()),
            )
        }
    }

    fn synthetic_flag<'py>(&self, spec: &Bound<'py, PyAny>) -> PyResult<Option<Bound<'py, PyAny>>> {
        let py = spec.py();
        let key = self.initializing.bind(py);
        let typ = spec.get_type();
        let mro = pyo3::sync::critical_section::with_critical_section(typ.as_any(), || typ.mro());
        for base in mro.iter() {
            let base = base.cast::<PyType>()?;
            // SAFETY: hold the live type while acquiring its owned namespace.
            let namespace =
                pyo3::sync::critical_section::with_critical_section(base.as_any(), || unsafe {
                    Bound::<PyAny>::from_owned_ptr_or_err(
                        py,
                        pyo3::ffi::PyType_GetDict(base.as_type_ptr()),
                    )
                })?
                .cast_into::<PyDict>()?;
            if namespace.get_item(key)?.is_some() {
                // Only the first defining class participates. Delegate to
                // CPython so member, getset, property and custom data slots
                // precede instance storage, and non-data slots follow it.
                return self.generic_flag(spec).map(Some);
            }
        }
        attribute::instance_item(spec, key)
    }
}

/// The first complete catalog remains available for its original class.
/// A successor catalog is owned only for the current operation.
struct OptionalProvider<T> {
    name: Py<PyString>,
    export: Py<PyString>,
    lazy_export: bool,
    entry: OnceLock<ProviderEntry<T>>,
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
    observed: OnceLock<Observation>,
    // Import bindings occupy the prefix. They are always checked live.
    imports: usize,
    ready_modules: Vec<Py<PyModule>>,
    used_lazy_attribute: bool,
    changed_during_preparation: bool,
}

enum WarmCheck {
    Current,
    Initializing,
    Recheck,
}

struct Observation {
    revision: u64,
    // The watched module dictionaries protect the identities of these
    // specs. Their instance dictionaries and flags are never cached.
    specs: Vec<Py<PyAny>>,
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

    fn observe(
        &self,
        primary: &Bound<'_, PyDict>,
        modules: &Bound<'_, PyDict>,
        keys: &ModuleKeys,
        still_current: impl FnOnce(&Self) -> PyResult<bool>,
    ) -> PyResult<()> {
        let py = primary.py();
        if !self.entries.iter().any(|entry| {
            entry
                .dict
                .as_ref()
                .is_some_and(|dict| primary.is(dict.bind(py)))
        }) {
            return Ok(());
        }
        let Some(registration) = keys.registration(modules) else {
            return Ok(());
        };
        // Notify precedes the store. Take a snapshot BEFORE synchronizing
        // with each writer, then validate outside all critical sections.
        // Never rearm a dirty catalog, even if a scan still sees old values.
        let revision = EXPORT_REVISION.load(Ordering::Acquire);
        for dict in self.dictionaries() {
            if !registration.watch(dict.bind(py)) {
                return Ok(());
            }
        }
        let mut specs = Vec::new();
        if specs
            .try_reserve_exact(1 + self.ready_modules.len())
            .is_err()
        {
            return Ok(());
        }
        let owners = std::iter::once(primary.clone()).chain(
            self.ready_modules
                .iter()
                .map(|module| module.bind(py).dict()),
        );
        for owner in owners {
            if !self.dictionaries().any(|dict| owner.is(dict.bind(py))) {
                return Ok(());
            }
            if let Some(spec) = owner.get_item(keys.spec.bind(py))? {
                if spec.is(modules) {
                    return Ok(());
                }
                specs.push(spec.unbind());
            }
        }
        if still_current(self)? && revision == EXPORT_REVISION.load(Ordering::Acquire) {
            let _ = self.observed.set(Observation { revision, specs });
        }
        Ok(())
    }

    #[inline]
    fn check_observation(
        &self,
        modules: &Bound<'_, PyDict>,
        keys: &ModuleKeys,
    ) -> PyResult<WarmCheck> {
        // A detached NumPy owner can outlive ScalarTypes and its watch.
        // Only a caller holding the registering registry may use this proof.
        if !keys.watch_exports {
            return Ok(WarmCheck::Recheck);
        }
        let Some(observation) = self.observed.get() else {
            return Ok(WarmCheck::Recheck);
        };
        if observation.revision != EXPORT_REVISION.load(Ordering::Acquire) {
            return Ok(WarmCheck::Recheck);
        }
        let py = modules.py();
        for entry in &self.entries[..self.imports] {
            let actual = modules.get_item(entry.key.bind(py))?;
            if actual.as_ref().map(Bound::as_ptr) != entry.value.as_ref().map(Py::as_ptr) {
                return Ok(WarmCheck::Recheck);
            }
        }
        for spec in &observation.specs {
            if keys.spec_initializing(spec.bind(py))? {
                return Ok(WarmCheck::Initializing);
            }
        }
        Ok(
            if observation.revision == EXPORT_REVISION.load(Ordering::Acquire)
                && keys.current_imports(modules)
            {
                WarmCheck::Current
            } else {
                WarmCheck::Recheck
            },
        )
    }

    fn matches(&self, modules: &Bound<'_, PyDict>, keys: &ModuleKeys) -> PyResult<bool> {
        if self.changed_during_preparation {
            return Ok(false);
        }
        let py = modules.py();
        for entry in &self.entries {
            let dictionary = entry.dict.as_ref().map_or(modules, |dict| dict.bind(py));
            let actual = dictionary.get_item(entry.key.bind(py))?;
            if actual.as_ref().map(Bound::as_ptr) != entry.value.as_ref().map(Py::as_ptr) {
                return Ok(false);
            }
        }
        for module in &self.ready_modules {
            if keys.initializing(module.bind(py))? {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

pub(crate) enum ProviderTypes<'a, T> {
    Cached(&'a T),
    Current(Box<T>),
}

impl<T> Deref for ProviderTypes<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        match self {
            Self::Cached(types) => types,
            Self::Current(types) => types,
        }
    }
}

impl<T> OptionalProvider<T> {
    fn new(py: Python<'_>, name: &[u8], export: &[u8]) -> PyResult<Self> {
        Ok(Self {
            name: provider_key(py, name)?,
            export: provider_key(py, export)?,
            lazy_export: true,
            entry: OnceLock::new(),
        })
    }

    fn dictionary_export(py: Python<'_>, name: &[u8], export: &[u8]) -> PyResult<Self> {
        let mut provider = Self::new(py, name, export)?;
        provider.lazy_export = false;
        Ok(provider)
    }

    fn cached(
        &self,
        module: &Bound<'_, PyModule>,
        export: &Bound<'_, PyAny>,
        modules: &Bound<'_, PyDict>,
        keys: &ModuleKeys,
    ) -> PyResult<Option<&ProviderEntry<T>>> {
        let py = module.py();
        if let Some(entry) = self.entry.get()
            && module.is(entry.module.bind(py))
            && export.is(entry.export.bind(py))
            && entry.bindings.matches(modules, keys)?
        {
            return Ok(Some(entry));
        }
        Ok(None)
    }
}

fn loaded_module<'py>(
    modules: &Bound<'py, PyDict>,
    name: &Bound<'py, PyString>,
) -> PyResult<Option<Bound<'py, PyModule>>> {
    Ok(modules
        .get_item(name)?
        .and_then(|value| value.cast_into::<PyModule>().ok()))
}

fn load_optional_provider<'a, T>(
    py: Python<'_>,
    keys: &ModuleKeys,
    provider: &'a OptionalProvider<T>,
    budget: Option<&dyn Checkpoint>,
    mut prepare: impl FnMut(
        &Bound<'_, PyModule>,
        &Bound<'_, PyType>,
        &mut ProviderBindings,
    ) -> PyResult<Option<T>>,
) -> PyResult<Option<ProviderTypes<'a, T>>> {
    let modules = module_dict(py);
    let name = provider.name.bind(py);
    let export_name = provider.export.bind(py);
    // Retry one concurrent replacement. A repeatedly changing entry is
    // unavailable to this operation and never becomes a negative cache.
    for _ in 0..2 {
        if !keys.current_imports(&modules) {
            return Ok(None);
        }
        let Some(module) = loaded_module(&modules, name)? else {
            return Ok(None);
        };
        if let Some(entry) = provider.entry.get()
            && module.is(entry.module.bind(py))
        {
            match entry.bindings.check_observation(&modules, keys)? {
                WarmCheck::Current => return Ok(Some(ProviderTypes::Cached(&entry.types))),
                WarmCheck::Initializing => return Ok(None),
                WarmCheck::Recheck => {}
            }
        }
        if keys.initializing(&module)? {
            return Ok(None);
        }
        let dictionary = module.dict();
        let binding = dictionary.get_item(export_name)?;
        if let Some(export) = &binding
            && let Some(entry) = provider.cached(&module, export, &modules, keys)?
        {
            // Dependency specs can run descriptors while matching the catalog.
            return Ok(keys
                .current_imports(&modules)
                .then_some(ProviderTypes::Cached(&entry.types)));
        }
        if !keys.current_imports(&modules) {
            return Ok(None);
        }
        if binding.is_none() && !provider.lazy_export {
            return Ok(None);
        }
        let mut bindings = ProviderBindings::default();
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
        let still_current = |bindings: &ProviderBindings| -> PyResult<bool> {
            let current = dictionary.get_item(export_name)?;
            Ok(current
                .as_ref()
                .map_or(binding.is_none(), |current| current.is(&export))
                && !keys.initializing(&module)?
                && modules
                    .get_item(name)?
                    .is_some_and(|current| current.is(&module))
                && bindings.matches(&modules, keys)?
                && current_imports(&modules))
        };
        if !still_current(&bindings)? {
            drop(types);
            checkpoint(py, budget)?;
            continue;
        }
        let unretained =
            if binding.is_some() && !bindings.used_lazy_attribute && provider.entry.get().is_none()
            {
                let entry = ProviderEntry {
                    module: module.clone().unbind(),
                    export: export.clone().unbind(),
                    bindings,
                    types,
                };
                match provider.entry.set(entry) {
                    Ok(()) => {
                        if let Some(winner) = provider.entry.get() {
                            winner
                                .bindings
                                .observe(&dictionary, &modules, keys, still_current)?;
                        }
                        None
                    }
                    Err(loser) => Some((loser.types, loser.bindings)),
                }
            } else {
                Some((types, bindings))
            };
        if let Some(winner) = provider.cached(&module, export.as_any(), &modules, keys)? {
            drop(unretained);
            // A drop or checkpoint may mutate imports, so check again.
            checkpoint(py, budget)?;
            if still_current(&winner.bindings)? {
                return Ok(Some(ProviderTypes::Cached(&winner.types)));
            }
        } else if let Some((types, bindings)) = unretained {
            let current = crate::py_util::boxed(py, types)?;
            checkpoint(py, budget)?;
            if still_current(&bindings)? {
                return Ok(Some(ProviderTypes::Current(current)));
            }
        } else {
            checkpoint(py, budget)?;
        }
    }
    Ok(None)
}

#[inline]
fn current_imports(modules: &Bound<'_, PyDict>) -> bool {
    // SAFETY: PySys_GetObject reads the attached interpreter's sys dict.
    // Never dereference or retain the borrowed result: only compare its
    // address with the owned internal dictionary, also on free threads.
    unsafe { pyo3::ffi::PySys_GetObject(c"modules".as_ptr()) == modules.as_ptr() }
}

fn module_dict(py: Python<'_>) -> Bound<'_, PyDict> {
    // SAFETY: an attached interpreter owns this permanent exact dictionary.
    // Take an owned reference before performing owned dictionary lookups.
    unsafe {
        Bound::<PyAny>::from_borrowed_ptr(py, pyo3::ffi::PyImport_GetModuleDict())
            .cast_into_unchecked::<PyDict>()
    }
}
