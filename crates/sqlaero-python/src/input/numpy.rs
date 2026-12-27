//! Exact NumPy scalar acquisition through the public, fallible buffer API.
//!
//! These readers only consume immutable canonical scalars. Array buffers have
//! different ownership and concurrent-mutation requirements and are deliberately
//! not accepted by the fixed-width reader.

use super::buffer::{Canonical, Export};
use super::{ImportKeys, ProviderBindings, loaded_module, module_dict};
use crate::control::Checkpoint;
use crate::errors;
use pyo3::exceptions::{PyBufferError, PyTypeError};
use pyo3::prelude::*;
use pyo3::types::{PyInt, PyModule, PyString, PyTuple, PyType};
use std::ffi::CStr;
use std::sync::OnceLock;

use sqlaero_transcode::temporal::{TimeKind, TimeUnit};
use sqlaero_transcode::value::ScalarRef;

mod allocation;
mod array;
pub(super) use array::Suspended;
pub(crate) use array::{NumpySource, RowValue};
mod record;
pub(crate) use record::RecordSource;
mod mask;
pub(crate) use mask::MaskedSource;
pub(crate) use mask::Reader as MaskReader;
pub(crate) use mask::State as MaskState;

/// A native value obtained without an intermediate Python numeric object.
pub(crate) enum NumpyScalar {
    Signed(i64),
    Unsigned(u64),
    Float(f64),
    Bool(bool),
    Temporal {
        ticks: i64,
        unit: TimeUnit,
        multiplier: u64,
        kind: TimeKind,
    },
}

impl NumpyScalar {
    pub(crate) fn fact(&self) -> ScalarRef<'static> {
        match *self {
            Self::Signed(value) => ScalarRef::Signed(value),
            Self::Unsigned(value) => ScalarRef::Unsigned(value),
            Self::Float(value) => ScalarRef::Float(value),
            Self::Bool(value) => ScalarRef::Boolean(value),
            Self::Temporal {
                ticks,
                unit,
                multiplier,
                kind,
            } => ScalarRef::Ticks {
                value: ticks,
                unit,
                multiplier,
                kind,
            },
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    I8,
    I16,
    I32,
    I64,
    U8,
    U16,
    U32,
    U64,
    F16,
    F32,
    F64,
    Bool,
    DateTime,
    Duration,
}

impl Kind {
    fn width(self) -> usize {
        match self {
            Self::I8 | Self::U8 | Self::Bool => 1,
            Self::I16 | Self::U16 | Self::F16 => 2,
            Self::I32 | Self::U32 | Self::F32 => 4,
            Self::I64 | Self::U64 | Self::F64 | Self::DateTime | Self::Duration => 8,
        }
    }

    /// Decode a complete native-endian word or leave temporal metadata to its owner.
    #[inline]
    fn fixed_number(self, bytes: &[u8]) -> Option<NumpyScalar> {
        Some(match self {
            Self::I8 => NumpyScalar::Signed(i64::from(i8::from_ne_bytes(*bytes.first_chunk()?))),
            Self::I16 => NumpyScalar::Signed(i64::from(i16::from_ne_bytes(*bytes.first_chunk()?))),
            Self::I32 => NumpyScalar::Signed(i64::from(i32::from_ne_bytes(*bytes.first_chunk()?))),
            Self::I64 => NumpyScalar::Signed(i64::from_ne_bytes(*bytes.first_chunk()?)),
            Self::U8 => NumpyScalar::Unsigned(u64::from(*bytes.first()?)),
            Self::U16 => {
                NumpyScalar::Unsigned(u64::from(u16::from_ne_bytes(*bytes.first_chunk()?)))
            }
            Self::U32 => {
                NumpyScalar::Unsigned(u64::from(u32::from_ne_bytes(*bytes.first_chunk()?)))
            }
            Self::U64 => NumpyScalar::Unsigned(u64::from_ne_bytes(*bytes.first_chunk()?)),
            Self::F16 => NumpyScalar::Float(half_to_f64(u16::from_ne_bytes(*bytes.first_chunk()?))),
            Self::F32 => NumpyScalar::Float(f64::from(f32::from_ne_bytes(*bytes.first_chunk()?))),
            Self::F64 => NumpyScalar::Float(f64::from_ne_bytes(*bytes.first_chunk()?)),
            Self::Bool => NumpyScalar::Bool(*bytes.first()? != 0),
            Self::DateTime | Self::Duration => return None,
        })
    }
}

#[derive(Clone, Copy)]
enum ScalarExport<'a> {
    Exact,
    Qualified(&'a Canonical),
}

/// Canonical type and function references owned by one Python module state.
pub(crate) struct NumpyTypes {
    numeric: Vec<(Canonical, Kind)>,
    exact_export: bool,
    numeric_base: Option<Py<PyType>>,
    datetime_data: Py<PyAny>,
    datetime_dtype_get: DtypeGetter,
    duration_dtype_get: DtypeGetter,
    arrays: NumpyArrayApi,
}

/// The two owned public API references needed by bounded column re-preparation.
/// Scalar caches are not borrowed across the lifetime of a prepared source.
pub(crate) struct NumpyArrayApi {
    pub(super) arrow: Py<super::ArrowProvider>,
    array: Canonical,
    dtype: super::attribute::GetSet,
    base: super::attribute::GetSet,
    flags: super::attribute::GetSet,
    schemas: Py<PyTuple>,
    masked: Py<MaskedType>,
    datetime_data: Py<PyAny>,
    item: pyo3::ffi::binaryfunc,
    record: Canonical,
    record_dtype: super::attribute::GetSet,
    record_base: super::attribute::GetSet,
    record_array: Py<PyAny>,
    array_view: Py<PyAny>,
    boolean: Canonical,
}

/// Initialize internal types without publishing them on the module.
pub(crate) fn prewarm(py: Python<'_>) -> PyResult<()> {
    crate::class_type::<MaskedType>(py)?;
    Ok(())
}

// NumPy can import numpy.ma on first attribute access. These keys and the
// first qualified mask base stay with this interpreter's array API.
#[pyclass(frozen)]
struct MaskedType {
    numpy: Py<PyModule>,
    keys: ImportKeys,
    parent_binding: Py<PyString>,
    package: Py<PyString>,
    core: Py<PyString>,
    class: Py<PyString>,
    known: OnceLock<Py<PyType>>,
}

impl MaskedType {
    fn new(numpy: &Bound<'_, PyModule>) -> PyResult<Self> {
        let py = numpy.py();
        Ok(Self {
            numpy: numpy.clone().unbind(),
            keys: ImportKeys::new(py)?,
            parent_binding: PyString::from_bytes(py, b"ma")?.unbind(),
            package: PyString::from_bytes(py, b"numpy.ma")?.unbind(),
            core: PyString::from_bytes(py, b"numpy.ma.core")?.unbind(),
            class: PyString::from_bytes(py, b"MaskedArray")?.unbind(),
            known: OnceLock::new(),
        })
    }

    fn recognizes(
        &self,
        value: &Bound<'_, PyAny>,
        budget: Option<&dyn Checkpoint>,
    ) -> PyResult<bool> {
        let py = value.py();
        let modules = module_dict(py);
        let check_imports = || {
            if self.keys.public_imports(&modules)? {
                Ok(())
            } else {
                Err(errors::builtin_message::<PyTypeError>(
                    py,
                    "cannot qualify NumPy mask with detached sys.modules",
                ))
            }
        };
        check_imports()?;
        let parent = loaded_module(&self.numpy.bind(py).dict(), self.parent_binding.bind(py))?;
        let published = parent.is_some();
        let package = loaded_module(&modules, self.package.bind(py))?
            .filter(|module| !parent.as_ref().is_some_and(|p| p.is(module)));
        let core = loaded_module(&modules, self.core.bind(py))?;
        let mut initializing = false;
        let mut matched = None;
        for module in [parent, package, core].into_iter().flatten() {
            let pending = crate::control::callback(py, budget, || self.keys.initializing(&module))?;
            check_imports()?;
            if pending {
                initializing = true;
                continue;
            }
            let Some(typ) = module.dict().get_item(self.class.bind(py))? else {
                continue;
            };
            let typ = typ.cast_into::<PyType>()?;
            if super::actual_instance(value, &typ) {
                matched = Some(typ);
            }
        }
        // During import the ready core can identify an instance before the
        // package is attached to its parent. Never infer a plain array then.
        if (!initializing || !published)
            && let Some(typ) = matched
        {
            let _ = self.known.set(typ.unbind());
            return Ok(true);
        }
        // A source might belong to the initializing module's new class even
        // when an older class has already been published elsewhere.
        if initializing {
            return Err(errors::builtin_message::<PyTypeError>(
                py,
                "NumPy mask types are still initializing; cannot qualify this ndarray subclass",
            ));
        }
        Ok(self
            .known
            .get()
            .is_some_and(|typ| super::actual_instance(value, typ.bind(py))))
    }
}

impl NumpyArrayApi {
    pub(crate) fn traverse(
        &self,
        visit: &pyo3::class::PyVisit<'_>,
    ) -> Result<(), pyo3::class::PyTraverseError> {
        visit.call(&self.arrow)?;
        self.array.traverse(visit)?;
        self.dtype.traverse(visit)?;
        self.base.traverse(visit)?;
        self.flags.traverse(visit)?;
        visit.call(&self.schemas)?;
        visit.call(&self.masked)?;
        visit.call(&self.datetime_data)?;
        self.record.traverse(visit)?;
        self.record_dtype.traverse(visit)?;
        self.record_base.traverse(visit)?;
        visit.call(&self.record_array)?;
        visit.call(&self.array_view)?;
        self.boolean.traverse(visit)
    }

    fn new(
        module: &Bound<'_, PyModule>,
        array: &Bound<'_, PyType>,
        numeric: &[(Canonical, Kind)],
        datetime_data: &Bound<'_, PyAny>,
        arrow: &Py<super::ArrowProvider>,
        budget: Option<&dyn Checkpoint>,
        bindings: &mut ProviderBindings,
    ) -> PyResult<Self> {
        let py = module.py();
        let buffer = Canonical::new(array.clone().unbind(), py)?;
        let dtype = super::attribute::GetSet::new(array, c"dtype", budget)?;
        let base = super::attribute::GetSet::new(array, c"base", budget)?;
        let flags = super::attribute::GetSet::new(array, c"flags", budget)?;
        let record = exact_type(bindings, module, c"void", budget)?;
        let record_dtype = super::attribute::GetSet::new(record.bind(py), c"dtype", budget)?;
        let record_base = super::attribute::GetSet::new(record.bind(py), c"base", budget)?;
        let record_array = crate::control::callback(py, budget, || {
            errors::attribute(record.bind(py).as_any(), c"__array__")
        })?
        .unbind();
        let array_view =
            crate::control::callback(py, budget, || errors::attribute(array.as_any(), c"view"))?
                .unbind();
        let record = Canonical::new(record, py)?;
        let boolean = numeric
            .iter()
            .find(|(_, kind)| matches!(kind, Kind::Bool))
            .map(|(typ, _)| typ.clone_ref(py))
            .ok_or_else(|| {
                errors::builtin_message::<PyTypeError>(py, "NumPy bool base is missing")
            })?;
        let constructor =
            crate::control::callback(py, budget, || bindings.attribute(module, c"dtype"))?;
        let mut schemas = Vec::new();
        schemas
            .try_reserve_exact(numeric.len() + 4)
            .map_err(|_| errors::memory_error(py))?;
        let mut registered = Vec::new();
        registered
            .try_reserve_exact(numeric.len() + 4)
            .map_err(|_| errors::memory_error(py))?;
        let mut register = |typ: &Bound<'_, PyType>| -> PyResult<()> {
            if registered.iter().any(|prior: &Py<PyType>| prior.is(typ)) {
                return Ok(());
            }
            registered.push(typ.clone().unbind());
            let args = crate::py_util::tuple_from_ready(py, [typ.clone().into_any()])?;
            let value = crate::control::callback(py, budget, || constructor.call1(args))?;
            let schema = value.get_type();
            if !schemas.iter().any(|other: &Py<PyAny>| other.is(&schema)) {
                schemas.push(schema.into_any().unbind());
            }
            Ok(())
        };
        for (canonical, _) in numeric {
            register(canonical.typ(py))?;
        }
        for name in [c"str_", c"bytes_", c"object_"] {
            register(exact_type(bindings, module, name, budget)?.bind(py))?;
        }
        register(record.typ(py))?;
        // SAFETY: this retained immutable native ndarray type owns the public
        // mapping subscript slot. Its exact signature is binaryfunc.
        let item =
            unsafe { pyo3::ffi::PyType_GetSlot(array.as_ptr().cast(), pyo3::ffi::Py_mp_subscript) };
        if item.is_null() {
            return Err(errors::builtin_message::<PyTypeError>(
                py,
                "canonical ndarray must have a public subscript slot",
            ));
        }
        // SAFETY: Py_mp_subscript has this documented non-null callback type.
        let item =
            unsafe { std::mem::transmute::<*mut std::ffi::c_void, pyo3::ffi::binaryfunc>(item) };
        Ok(Self {
            arrow: arrow.clone_ref(py),
            array: buffer,
            dtype,
            base,
            flags,
            schemas: crate::py_util::tuple_from_ready_vec(py, schemas)?.unbind(),
            masked: crate::py_util::py_new(py, MaskedType::new(module)?)?,
            datetime_data: datetime_data.clone().unbind(),
            item,
            record,
            record_dtype,
            record_base,
            record_array,
            array_view,
            boolean,
        })
    }

    fn clone_ref(&self, py: Python<'_>) -> Self {
        Self {
            arrow: self.arrow.clone_ref(py),
            array: self.array.clone_ref(py),
            dtype: self.dtype.clone_ref(py),
            base: self.base.clone_ref(py),
            flags: self.flags.clone_ref(py),
            schemas: self.schemas.clone_ref(py),
            masked: self.masked.clone_ref(py),
            datetime_data: self.datetime_data.clone_ref(py),
            item: self.item,
            record: self.record.clone_ref(py),
            record_dtype: self.record_dtype.clone_ref(py),
            record_base: self.record_base.clone_ref(py),
            record_array: self.record_array.clone_ref(py),
            array_view: self.array_view.clone_ref(py),
            boolean: self.boolean.clone_ref(py),
        }
    }

    /// Recognize qualified base storage without invoking replacement methods.
    pub(crate) fn accepts(
        &self,
        value: &Bound<'_, PyAny>,
        budget: Option<&dyn Checkpoint>,
    ) -> PyResult<bool> {
        let base = self.array.typ(value.py());
        Ok(value.get_type().is(base)
            || (super::actual_instance(value, base)
                && !self.masked.get().recognizes(value, budget)?))
    }

    fn is_masked(&self, value: &Bound<'_, PyAny>, budget: &dyn Checkpoint) -> PyResult<bool> {
        let base = self.array.typ(value.py());
        if value.get_type().is(base) || !super::actual_instance(value, base) {
            return Ok(false);
        }
        self.masked.get().recognizes(value, Some(budget))
    }

    /// Reuse admitted physical dtype facts without acquiring a value array.
    pub(crate) fn dtype_schema(
        &self,
        dtype: &Bound<'_, PyAny>,
        budget: &dyn Checkpoint,
    ) -> PyResult<Option<super::cell::Schema>> {
        if !self.supports_dtype(dtype) {
            return Err(errors::builtin_message::<PyTypeError>(
                dtype.py(),
                "unsupported NumPy dtype schema",
            ));
        }
        array::dtype_schema(dtype, budget)
    }

    /// Prepare through one canonical checked reader; mask never falls through.
    pub(crate) fn prepare<'py>(
        &self,
        value: &Bound<'py, PyAny>,
        budget: &dyn Checkpoint,
    ) -> PyResult<Option<NumpySource<'py>>> {
        if !super::actual_instance(value, self.array.typ(value.py())) {
            return Ok(None);
        }
        if self.is_masked(value, budget)? {
            return Err(errors::builtin_message::<PyTypeError>(
                value.py(),
                "MaskedArray requires the dedicated mask-aware source path",
            ));
        }
        crate::control::callback(value.py(), Some(budget), || {
            NumpySource::new(value, self, budget)
        })
        .map(Some)
    }

    fn supports_dtype(&self, dtype: &Bound<'_, PyAny>) -> bool {
        let actual = dtype.get_type();
        self.schemas
            .bind(dtype.py())
            .iter()
            .any(|typ| typ.is(&actual))
    }
}

impl NumpyTypes {
    pub(crate) fn traverse(
        &self,
        visit: &pyo3::class::PyVisit<'_>,
    ) -> Result<(), pyo3::class::PyTraverseError> {
        for (canonical, _) in &self.numeric {
            canonical.traverse(visit)?;
        }
        visit.call(&self.numeric_base)?;
        visit.call(&self.datetime_data)?;
        for getter in [&self.datetime_dtype_get, &self.duration_dtype_get] {
            match getter {
                DtypeGetter::Native(descriptor) => descriptor.traverse(visit)?,
                DtypeGetter::Dynamic(callable) => visit.call(callable)?,
            }
        }
        self.arrays.traverse(visit)
    }

    pub(crate) fn prepare_masked<'py>(
        &self,
        value: &Bound<'py, PyAny>,
        budget: &dyn Checkpoint,
    ) -> PyResult<Option<MaskedSource<'py>>> {
        if !self.arrays.is_masked(value, budget)? {
            return Ok(None);
        }
        crate::control::callback(value.py(), Some(budget), || {
            MaskedSource::new(value, &self.arrays, budget)
        })
        .map(Some)
    }

    /// Prepare NumPy only on the actual optional-input path.
    pub(super) fn new(
        module: &Bound<'_, PyModule>,
        array: &Bound<'_, PyType>,
        arrow: &Py<super::ArrowProvider>,
        budget: Option<&dyn Checkpoint>,
        bindings: &mut ProviderBindings,
    ) -> PyResult<Self> {
        let py = module.py();
        let definitions: &[(&CStr, Kind)] = &[
            (c"int8", Kind::I8),
            (c"int16", Kind::I16),
            (c"int32", Kind::I32),
            (c"int64", Kind::I64),
            (c"uint8", Kind::U8),
            (c"uint16", Kind::U16),
            (c"uint32", Kind::U32),
            (c"uint64", Kind::U64),
            // LongLong can be a distinct scalar class even when its logical
            // width equals Long. Never use C long for this conversion.
            (c"longlong", Kind::I64),
            (c"ulonglong", Kind::U64),
            (c"float16", Kind::F16),
            (c"float32", Kind::F32),
            (c"float64", Kind::F64),
            (c"bool_", Kind::Bool),
            (c"datetime64", Kind::DateTime),
            (c"timedelta64", Kind::Duration),
        ];
        let mut numeric = Vec::new();
        numeric
            .try_reserve_exact(definitions.len())
            .map_err(|_| errors::memory_error(py))?;
        for &(name, kind) in definitions {
            numeric.push((
                Canonical::new(exact_type(bindings, module, name, budget)?, py)?,
                kind,
            ));
        }
        let module_type = py.get_type::<PyModule>();
        let exact_export = numeric.iter().all(|(registered, _)| {
            // Canonical::new established immutable types. CPython allows
            // class reassignment between module subtypes despite that flag.
            !super::actual_type_is_subtype(registered.typ(py), &module_type)
        });
        let numeric_base =
            crate::control::callback(py, budget, || bindings.export(module, c"generic"))?
                .and_then(|value| value.cast_into::<PyType>().ok())
                .filter(|base| {
                    // Static CPython types can only have immutable static bases. Only
                    // use this rejection shortcut while that common ancestry is proven.
                    numeric.iter().all(|(registered, _)| {
                        let candidate = registered.typ(py);
                        crate::py_util::is_static_immutable_type(candidate)
                            && super::actual_type_is_subtype(candidate, base)
                    })
                })
                .map(Bound::unbind);
        let datetime_data =
            crate::control::callback(py, budget, || bindings.attribute(module, c"datetime_data"))?;
        if !datetime_data.is_callable() {
            return Err(errors::builtin_message::<PyTypeError>(
                py,
                "NumPy datetime_data API must be callable before preparing input",
            ));
        }
        let arrays = NumpyArrayApi::new(
            module,
            array,
            &numeric,
            &datetime_data,
            arrow,
            budget,
            bindings,
        )?;
        let temporal_getter = |kind: Kind| {
            let (canonical, _) = numeric
                .iter()
                .find(|(_, registered)| *registered == kind)
                .ok_or_else(|| {
                    errors::builtin_message::<pyo3::exceptions::PyRuntimeError>(
                        py,
                        "missing NumPy temporal type",
                    )
                })?;
            dtype_get(canonical.typ(py), budget)
        };
        Ok(Self {
            datetime_dtype_get: temporal_getter(Kind::DateTime)?,
            duration_dtype_get: temporal_getter(Kind::Duration)?,
            numeric,
            exact_export,
            numeric_base,
            datetime_data: datetime_data.unbind(),
            arrays,
        })
    }

    pub(super) fn module<'py>(&self, py: Python<'py>) -> &Bound<'py, PyModule> {
        self.arrays.masked.get().numpy.bind(py)
    }

    /// Prepare only an exact ndarray; logical shape is independent of SQL.
    pub(crate) fn prepare_array<'py>(
        &self,
        value: &Bound<'py, PyAny>,
        budget: &dyn Checkpoint,
    ) -> PyResult<Option<NumpySource<'py>>> {
        self.arrays.prepare(value, budget)
    }

    /// Own only the array preparation API used by a provider's bounded blocks.
    pub(crate) fn array_api(&self, py: Python<'_>) -> NumpyArrayApi {
        self.arrays.clone_ref(py)
    }

    /// A canonical record is one logical row, not a general structured array.
    pub(crate) fn prepare_record<'py>(
        &self,
        value: &Bound<'py, PyAny>,
        budget: &dyn Checkpoint,
    ) -> PyResult<Option<RecordSource<'py>>> {
        let is_void = super::actual_instance(value, self.arrays.record.typ(value.py()));
        let is_array = super::actual_instance(value, self.arrays.array.typ(value.py()));
        if !is_void && !is_array {
            return Ok(None);
        }
        crate::control::check(value.py(), budget)?;
        let source = RecordSource::new(value, &self.arrays, budget, is_void)?;
        crate::control::check(value.py(), budget)?;
        Ok(source)
    }

    /// Read a recognized immutable numeric scalar into a native value.
    pub(crate) fn read(
        &self,
        value: &Bound<'_, PyAny>,
        budget: Option<&dyn Checkpoint>,
    ) -> PyResult<Option<NumpyScalar>> {
        let Some((export, kind)) = self.recognize(value) else {
            return Ok(None);
        };
        self.read_classified(value, export, kind, budget).map(Some)
    }

    /// Ask for actual integer facts without reading unrelated numeric/temporal
    /// payloads or executing a protocol that the consuming target cannot use.
    pub(crate) fn read_integer(&self, value: &Bound<'_, PyAny>) -> PyResult<Option<NumpyScalar>> {
        let Some((export, kind)) = self.recognize(value) else {
            return Ok(None);
        };
        if !matches!(
            kind,
            Kind::I8
                | Kind::I16
                | Kind::I32
                | Kind::I64
                | Kind::U8
                | Kind::U16
                | Kind::U32
                | Kind::U64
        ) {
            return Ok(None);
        }
        self.read_classified(value, export, kind, None).map(Some)
    }

    fn recognize<'a>(&'a self, value: &Bound<'_, PyAny>) -> Option<(ScalarExport<'a>, Kind)> {
        let py = value.py();
        // Only compare the source's type pointer to retained canonical types.
        // A non-match uses a live type reference for subclass inspection.
        let pointer = value.get_type_ptr().cast();
        if let Some((registered, kind)) = self
            .numeric
            .iter()
            .find(|(registered, _)| pointer == registered.typ(py).as_ptr())
        {
            let export = if self.exact_export {
                ScalarExport::Exact
            } else {
                ScalarExport::Qualified(registered)
            };
            return Some((export, *kind));
        }
        let typ = value.get_type();
        if self.outside_numeric_base(&typ) {
            return None;
        }
        self.numeric
            .iter()
            .find(|(registered, _)| super::actual_type_is_subtype(&typ, registered.typ(py)))
            .map(|(registered, kind)| (ScalarExport::Qualified(registered), *kind))
    }

    /// Uses only the common immutable base proved for all registered scalars.
    fn outside_numeric_base(&self, typ: &Bound<'_, PyType>) -> bool {
        self.numeric_base
            .as_ref()
            .is_some_and(|base| !super::actual_type_is_subtype(typ, base.bind(typ.py())))
    }

    fn read_classified(
        &self,
        value: &Bound<'_, PyAny>,
        export: ScalarExport<'_>,
        kind: Kind,
        budget: Option<&dyn Checkpoint>,
    ) -> PyResult<NumpyScalar> {
        let bytes = fixed_bytes(value, export, kind.width())?;
        if let Some(scalar) = kind.fixed_number(&bytes) {
            return Ok(scalar);
        }
        let ticks = i64::from_ne_bytes(bytes);
        let kind = if matches!(kind, Kind::DateTime) {
            TimeKind::DateTime
        } else {
            TimeKind::Duration
        };
        // The source sentinel is sufficient for NaT. Do not ask a
        // generic or unsupported unit to interpret a missing value.
        let (unit, multiplier) = if ticks == i64::MIN {
            (TimeUnit::Generic, 1)
        } else {
            self.temporal_metadata(value, kind, budget)?
        };
        Ok(NumpyScalar::Temporal {
            ticks,
            unit,
            multiplier,
            kind,
        })
    }

    fn temporal_metadata(
        &self,
        value: &Bound<'_, PyAny>,
        kind: TimeKind,
        budget: Option<&dyn Checkpoint>,
    ) -> PyResult<(TimeUnit, u64)> {
        let get = match kind {
            TimeKind::DateTime => &self.datetime_dtype_get,
            TimeKind::Duration => &self.duration_dtype_get,
        };
        let dtype = crate::control::callback(value.py(), budget, || get.read(value))?;
        temporal_dtype_metadata(&dtype, &self.datetime_data, budget)
    }
}

fn temporal_dtype_metadata(
    dtype: &Bound<'_, PyAny>,
    datetime_data: &Py<PyAny>,
    budget: Option<&dyn Checkpoint>,
) -> PyResult<(TimeUnit, u64)> {
    let py = dtype.py();
    let metadata = crate::control::callback(py, budget, || datetime_data.bind(py).call1((dtype,)))?;
    let metadata = metadata.cast::<PyTuple>()?;
    if metadata.len() != 2 {
        return Err(errors::builtin_message::<PyTypeError>(
            py,
            "NumPy datetime_data must return exactly (unit, multiplier)",
        ));
    }
    let name = metadata.get_item(0)?;
    let name = name.cast::<PyString>()?;
    // SAFETY: the actual Unicode base was checked above. The public length API
    // reads its base storage without dispatching a subclass __len__ override.
    let length = unsafe { pyo3::ffi::PyUnicode_GetLength(name.as_ptr()) };
    if length < 0 {
        return Err(PyErr::fetch(py));
    }
    if length > 7 {
        return Err(errors::builtin_message::<PyTypeError>(
            py,
            "NumPy returned an unrecognized datetime unit",
        ));
    }
    let name = name.to_str()?;
    let unit = match name {
        "Y" => TimeUnit::Year,
        "M" => TimeUnit::Month,
        "W" => TimeUnit::Week,
        "D" => TimeUnit::Day,
        "h" => TimeUnit::Hour,
        "m" => TimeUnit::Minute,
        "s" => TimeUnit::Second,
        "ms" => TimeUnit::Millisecond,
        "us" => TimeUnit::Microsecond,
        "ns" => TimeUnit::Nanosecond,
        "ps" => TimeUnit::Picosecond,
        "fs" => TimeUnit::Femtosecond,
        "as" => TimeUnit::Attosecond,
        "generic" => TimeUnit::Generic,
        _ => {
            return Err(errors::builtin_message::<PyTypeError>(
                py,
                "NumPy returned an unrecognized datetime unit",
            ));
        }
    };
    let multiplier = metadata.get_item(1)?.cast::<PyInt>()?.extract::<u64>()?;
    // A dtype can carry zero units for a source NaT. Retain the metadata until
    // the common boundary has checked its ticks; finite zero multipliers are
    // rejected there, after the source-specific NaT -> NULL rule.
    Ok((unit, multiplier))
}

enum DtypeGetter {
    Native(super::attribute::GetSet),
    Dynamic(Py<PyAny>),
}

impl DtypeGetter {
    fn read<'py>(&self, value: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
        match self {
            Self::Native(get) => get.get(value),
            Self::Dynamic(get) => get.bind(value.py()).call1((value,)),
        }
    }
}

fn dtype_get(typ: &Bound<'_, PyType>, budget: Option<&dyn Checkpoint>) -> PyResult<DtypeGetter> {
    let descriptor = crate::control::callback(typ.py(), budget, || {
        errors::attribute(typ.as_any(), c"dtype")
    })?;
    if descriptor.get_type_ptr() == std::ptr::addr_of_mut!(pyo3::ffi::PyGetSetDescr_Type) {
        return super::attribute::GetSet::new(typ, c"dtype", budget).map(DtypeGetter::Native);
    }
    Ok(DtypeGetter::Dynamic(
        crate::control::callback(typ.py(), budget, || {
            errors::attribute(&descriptor, c"__get__")
        })?
        .unbind(),
    ))
}

fn exact_type(
    bindings: &mut ProviderBindings,
    module: &Bound<'_, PyModule>,
    name: &CStr,
    budget: Option<&dyn Checkpoint>,
) -> PyResult<Py<PyType>> {
    Ok(
        crate::control::callback(module.py(), budget, || bindings.attribute(module, name))?
            .cast_into::<PyType>()?
            .unbind(),
    )
}

/// Copy at most eight bytes from an immutable canonical scalar export.
fn fixed_bytes(
    value: &Bound<'_, PyAny>,
    source: ScalarExport<'_>,
    width: usize,
) -> PyResult<[u8; 8]> {
    let py = value.py();
    let export = match source {
        ScalarExport::Exact => Export::acquire(value, pyo3::ffi::PyBUF_SIMPLE)?,
        ScalarExport::Qualified(base) => base.acquire(value, pyo3::ffi::PyBUF_SIMPLE)?,
    };
    let raw = &export.raw;
    let valid = raw.len == width as isize && raw.readonly != 0 && !raw.buf.is_null();
    let mut bytes = [0; 8];
    if valid {
        // SAFETY: only registered immutable canonical scalar classes reach
        // this function. Their native contiguous export has exactly `width`
        // bytes, is owned until release, and width is fixed to 1, 2, 4 or 8.
        // No Python call, allocation or safepoint occurs during the copy.
        unsafe {
            std::ptr::copy_nonoverlapping(raw.buf.cast::<u8>(), bytes.as_mut_ptr(), width);
        }
    }
    // SAFETY: release the one successful export exactly once while attached;
    // only copied native bytes survive this potentially callback-capable step.
    drop(export);
    if valid {
        Ok(bytes)
    } else {
        Err(errors::builtin_message::<PyBufferError>(
            py,
            "canonical NumPy scalar must export its exact immutable native width",
        ))
    }
}

/// Promote every IEEE binary16 bit pattern exactly into binary64.
pub(crate) fn half_to_f64(bits: u16) -> f64 {
    let sign = u64::from(bits & 0x8000) << 48;
    let exponent = u64::from((bits >> 10) & 0x1f);
    let fraction = u64::from(bits & 0x03ff);
    let native = match (exponent, fraction) {
        (0, 0) => sign,
        (0, fraction) => {
            let top = 63 - fraction.leading_zeros();
            let native_exponent = u64::from(top) + 999;
            sign | (native_exponent << 52) | ((fraction - (1 << top)) << (52 - top))
        }
        (31, fraction) => sign | (0x7ff << 52) | (fraction << 42),
        (exponent, fraction) => sign | ((exponent + 1008) << 52) | (fraction << 42),
    };
    f64::from_bits(native)
}

#[cfg(test)]
#[test]
fn cold_catalog_looks_up_each_type_once_and_keeps_unique_schemas() {
    Python::initialize();
    Python::attach(|py| {
        // Use an isolated provider namespace so aliasing does not depend on
        // C long width, and lazy exports expose each individual lookup.
        let module = PyModule::new(py, "catalog_probe").unwrap();
        py.run(
            c"import numpy as np
longlong = np.int64
ulonglong = np.uint64
lookups = []
constructors = []
def __getattr__(name):
    lookups.append(name)
    return getattr(np, name)
def dtype(typ):
    assert typ not in constructors
    constructors.append(typ)
    return np.dtype(typ)",
            Some(&module.dict()),
            None,
        )
        .unwrap();
        let types = super::ScalarTypes::new(py).unwrap();
        let array = module
            .getattr(c"ndarray")
            .unwrap()
            .cast_into::<PyType>()
            .unwrap();
        let numpy = NumpyTypes::new(
            &module,
            &array,
            &types.arrow,
            None,
            &mut ProviderBindings::default(),
        )
        .unwrap();
        let schemas = numpy.arrays.schemas.bind(py);
        let unique: std::collections::HashSet<_> = schemas.iter().map(|typ| typ.as_ptr()).collect();
        assert_eq!(unique.len(), schemas.len());
        py.run(
            c"for name in ('void', 'datetime64', 'timedelta64'):
    assert lookups.count(name) == 1
    assert getattr(np, name) in constructors",
            Some(&module.dict()),
            None,
        )
        .unwrap();
    });
}
