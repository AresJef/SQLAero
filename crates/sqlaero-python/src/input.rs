//! Exact Python scalar readers; no Python objects cross into the native core.

use crate::errors;
use crate::input::control::Checkpoint;
use pyo3::exceptions::PyTypeError;
use pyo3::prelude::*;
use pyo3::types::{PyDate, PyDateTime, PyString, PyTime, PyType};
use sink::emit;
use sqlaero_core::bind::Context;
use sqlaero_core::bind::scalar::ScalarError;
use sqlaero_core::bind::value::{TextSink, ValueError};
use sqlaero_core::error::ClientErrorCode;
use sqlaero_transcode::value::{Consumer, ScalarRef};

pub(crate) mod arrow;
mod attribute;
mod buffer;
pub(crate) mod cell;
pub(crate) mod column;
pub(crate) mod control;
pub(crate) mod custom_escape;
mod decimal;
mod diagnostic;
pub(crate) mod dict;
mod identifier;
pub(crate) mod integer;
pub(crate) mod json;
pub(crate) mod sink;
pub(crate) use diagnostic::binary_diagnostic;
pub(crate) mod numpy;
pub(crate) mod pandas;
pub(crate) mod polars;
pub(crate) mod primitive;
pub(crate) mod probe;
mod record;
pub(crate) mod rollover;
mod scalar_source;
pub(crate) mod sequence;
pub(crate) mod source;
pub(crate) mod sql_func;
pub(crate) mod sql_intv;
pub(crate) mod sql_type;
mod standard;
mod temporal;
pub(crate) use temporal::delta;
pub(crate) mod transparent;
pub(crate) mod unicode;
pub(crate) use unicode::sql_utf8;
use unicode::{codec_error, sql_fragment as text};

/// Recognize the library's explicit SQL inputs before probing external types.
pub(crate) fn is_sql_structure(value: &Bound<'_, PyAny>) -> bool {
    value.is_exact_instance_of::<custom_escape::CustomEscape>()
        || value.is_instance_of::<sql_func::SqlFunction>()
}

/// Allocate one boundary-owned strategy fallibly, using the same global
/// allocation/layout that Box will later release. No upstream storage is read.
pub(crate) fn boxed<T>(py: Python<'_>, value: T) -> PyResult<Box<T>> {
    let layout = std::alloc::Layout::new::<T>();
    let pointer = if layout.size() == 0 {
        std::ptr::NonNull::<T>::dangling()
    } else {
        // SAFETY: Layout::new is valid for T; alloc returns suitably aligned
        // storage or NULL. NULL is checked before any write or ownership move.
        let raw = unsafe { std::alloc::alloc(layout) }.cast::<T>();
        std::ptr::NonNull::new(raw).ok_or_else(|| errors::memory_error(py))?
    };
    // SAFETY: this is the unique suitably aligned allocation for exactly T
    // (or its valid ZST dangling pointer). Initialize before giving Box the
    // matching global-allocator ownership; no fallible work follows the write.
    unsafe {
        pointer.as_ptr().write(value);
        Ok(Box::from_raw(pointer.as_ptr()))
    }
}

/// Build a public Python index fallibly, shared by provider boundary adapters.
/// No intermediate Python value or implicit infallible tuple conversion is used.
pub(crate) fn python_index<'py>(py: Python<'py>, index: usize) -> PyResult<Bound<'py, PyAny>> {
    // SAFETY: CPython returns a new integer reference or its actual allocation
    // exception. `usize` is exactly the argument domain of PyLong_FromSize_t.
    unsafe { Bound::from_owned_ptr_or_err(py, pyo3::ffi::PyLong_FromSize_t(index)) }
}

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
    uuid: std::sync::OnceLock<identifier::UuidType>,
    enum_type: std::sync::OnceLock<Py<PyType>>,
    numpy: std::sync::OnceLock<numpy::NumpyTypes>,
    pandas: std::sync::OnceLock<pandas::PandasTypes>,
    polars: std::sync::OnceLock<polars::PolarsTypes>,
}

impl ScalarTypes {
    fn enum_type<'py>(
        &self,
        py: Python<'py>,
        budget: Option<&dyn Checkpoint>,
    ) -> PyResult<Option<&Bound<'py, PyType>>> {
        if self.enum_type.get().is_none() {
            if !provider_loaded(py, b"enum")? {
                return Ok(None);
            }
            let candidate = control::callback(py, budget, || transparent::prepare_type(py))?;
            let _ = self.enum_type.set(candidate);
            checkpoint(py, budget)?;
        }
        Ok(self.enum_type.get().map(|typ| typ.bind(py)))
    }

    pub(crate) fn transparent<'py>(
        &self,
        value: &Bound<'py, PyAny>,
        budget: Option<&dyn Checkpoint>,
    ) -> PyResult<Option<transparent::Value<'py>>> {
        transparent::read(value, self, budget)
    }

    /// Describe only the failed input, with bounded text and no arbitrary repr
    /// or tzinfo callback. Failure to obtain this optional detail is ignored by
    /// callers so it cannot replace the real conversion exception.
    pub(crate) fn diagnostic(&self, value: &Bound<'_, PyAny>) -> PyResult<String> {
        diagnostic::value(value)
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
        if self.uuid.get().is_none() {
            if !provider_loaded(py, b"uuid")? {
                return Ok(None);
            }
            let candidate = control::callback(py, budget, || identifier::UuidType::new(py))?;
            let _ = self.uuid.set(candidate);
            // A losing candidate is dropped after OnceLock has released its
            // publish lock, before actual source facts are consumed.
            checkpoint(py, budget)?;
        }
        match self.uuid.get() {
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
            uuid: std::sync::OnceLock::new(),
            enum_type: std::sync::OnceLock::new(),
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
            numpy: std::sync::OnceLock::new(),
            pandas: std::sync::OnceLock::new(),
            polars: std::sync::OnceLock::new(),
        })
    }

    /// Retain the scalar-only probe contract without treating a recognized
    /// provider failure as an unsupported-type sentinel.
    pub(crate) fn write(
        &self,
        value: &Bound<'_, PyAny>,
        output: &mut Vec<u8>,
        context: &Context,
        budget: Option<&dyn Checkpoint>,
    ) -> PyResult<()> {
        if self.try_write(value, output, context, budget)? {
            Ok(())
        } else {
            Err(unsupported(value))
        }
    }

    /// Read one supported exact scalar directly into the native request.
    /// Approved tzinfo code executes only here, while attached to Python.
    pub(crate) fn try_write(
        &self,
        value: &Bound<'_, PyAny>,
        output: &mut Vec<u8>,
        context: &Context,
        budget: Option<&dyn Checkpoint>,
    ) -> PyResult<bool> {
        self.try_write_to(value, &mut TextSink::new(output), context, budget, true)
    }

    /// Consume one scalar through the common recognition and protocol boundary.
    pub(crate) fn write_native<S: sink::ParameterSink + ?Sized>(
        &self,
        value: &Bound<'_, PyAny>,
        sink: &mut S,
        context: &Context,
        budget: Option<&dyn Checkpoint>,
    ) -> PyResult<()> {
        if self.try_write_native(value, sink, context, budget)? {
            Ok(())
        } else {
            Err(unsupported(value))
        }
    }

    pub(crate) fn try_write_native(
        &self,
        value: &Bound<'_, PyAny>,
        output: &mut (impl sink::ParameterSink + ?Sized),
        context: &Context,
        budget: Option<&dyn Checkpoint>,
    ) -> PyResult<bool> {
        self.try_write_to(value, output, context, budget, false)
    }

    #[inline(always)]
    fn try_write_to<D: Consumer<Context = Context, Error = ValueError> + ?Sized>(
        &self,
        value: &Bound<'_, PyAny>,
        output: &mut D,
        context: &Context,
        budget: Option<&dyn Checkpoint>,
        text_output: bool,
    ) -> PyResult<bool> {
        let py = value.py();
        if let Some(source) = primitive::read(value)? {
            match source {
                primitive::Source::Native(ScalarRef::Bytes(bytes)) => {
                    binary(py, bytes, output, context, budget, text_output)?;
                }
                primitive::Source::Native(value) => emit(output, py, value, context)?,
                primitive::Source::Text(value) => unicode::mysql(value, output, context, budget)?,
                primitive::Source::WideInteger { value, overflow } => {
                    integer::write_wide(value, overflow, output, context, budget, |error| {
                        sink::failure(py, error)
                    })?;
                }
            }
            return Ok(true);
        }
        self.write_extended(value, output, context, budget, text_output)
    }

    /// Read through the single extended registry, then consume source facts.
    #[inline(never)]
    fn write_extended<D: Consumer<Context = Context, Error = ValueError> + ?Sized>(
        &self,
        value: &Bound<'_, PyAny>,
        output: &mut D,
        context: &Context,
        budget: Option<&dyn Checkpoint>,
        text_output: bool,
    ) -> PyResult<bool> {
        let py = value.py();
        let Some(source) = scalar_source::read(self, value, false, budget)? else {
            return Ok(false);
        };
        match source {
            scalar_source::Source::Native(value) => emit(output, py, value, context)?,
            scalar_source::Source::Decimal(value) => {
                self.decimal.read(value, budget, |source| {
                    let (header, digits) = (source.header, source.digits);
                    decimal::consume(py, source, output, context, budget, |error| {
                        let error = sink::failure(py, error);
                        decimal::note(py, &error, header, digits);
                        error
                    })
                })?;
            }
            scalar_source::Source::StructTime(value) => {
                standard::struct_time(
                    value,
                    self.struct_time_offset_name.bind(py),
                    output,
                    context,
                    budget,
                )?;
            }
            scalar_source::Source::Json(value) => {
                json::mysql(value, self, output, context, budget, text_output)?
            }
        }
        Ok(true)
    }

    /// Discover an already-used optional provider, outside every primitive path.
    /// Full candidates are prepared without a cache lock and losers drop after
    /// OnceLock has returned; Python callbacks never run inside a publish lock.
    pub(crate) fn numpy_types(
        &self,
        py: Python<'_>,
        budget: Option<&dyn Checkpoint>,
    ) -> PyResult<Option<&numpy::NumpyTypes>> {
        if let Some(types) = self.numpy.get() {
            return Ok(Some(types));
        }
        if !provider_loaded(py, b"numpy")? {
            return Ok(None);
        }
        let candidate = control::callback(py, budget, || numpy::NumpyTypes::new(py, budget))?;
        let _ = self.numpy.set(candidate);
        checkpoint(py, budget)?;
        Ok(self.numpy.get())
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
        let candidate = control::callback(py, budget, || pandas::PandasTypes::new(py))?;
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
        if let Some(types) = self.polars.get() {
            return Ok(Some(types));
        }
        check(py, budget)?;
        let Some(candidate) =
            control::callback(py, Some(budget), || polars::PolarsTypes::loaded(py))?
        else {
            return Ok(None);
        };
        let _ = self.polars.set(candidate);
        checkpoint(py, Some(budget))?;
        Ok(self.polars.get())
    }
}

fn provider_loaded(py: Python<'_>, name: &[u8]) -> PyResult<bool> {
    // SAFETY: CPython owns sys.modules for this interpreter; acquire an owned
    // reference while attached and use PyO3's owned dictionary lookup API.
    let modules =
        unsafe { Bound::<PyAny>::from_borrowed_ptr(py, pyo3::ffi::PyImport_GetModuleDict()) }
            .cast_into::<pyo3::types::PyDict>()?;
    Ok(modules.get_item(PyString::from_bytes(py, name)?)?.is_some())
}

/// Keep fallible error formatting outside the common scalar visitor's frame.
#[cold]
#[inline(never)]
pub(crate) fn unsupported(value: &Bound<'_, PyAny>) -> PyErr {
    match value.get_type().name() {
        Ok(name) => errors::builtin_format::<PyTypeError>(
            value.py(),
            format_args!("unsupported exact escape type: {name}"),
        ),
        Err(error) => error,
    }
}

fn scalar_error(py: Python<'_>, error: ScalarError) -> PyErr {
    match error {
        ScalarError::Wire(error) => errors::wire(py, error),
        ScalarError::Range(message) => errors::client(py, ClientErrorCode::NumericRange, message),
    }
}
const WORK_BYTES: usize = 256 * 1024;

#[inline(never)]
fn binary(
    py: Python<'_>,
    source: &[u8],
    output: &mut (impl Consumer<Context = Context, Error = ValueError> + ?Sized),
    context: &Context,
    budget: Option<&dyn Checkpoint>,
    text_output: bool,
) -> PyResult<()> {
    let failure = |error| sink::failure(py, error);
    if source.len() <= WORK_BYTES {
        if text_output {
            control::bytes(py, budget, source.len().saturating_mul(2))?;
        } else {
            checkpoint(py, budget)?;
        }
        output
            .write(ScalarRef::Bytes(source), context)
            .map_err(failure)?;
    } else {
        checkpoint(py, budget)?;
        output.bytes_start(source.len(), context).map_err(failure)?;
        for chunk in source.chunks(WORK_BYTES) {
            checkpoint(py, budget)?;
            output.bytes_fragment(chunk, context).map_err(failure)?;
        }
        output.bytes_end(context).map_err(failure)?;
    }
    if !text_output {
        checkpoint(py, budget)?;
    }
    Ok(())
}

/// Check the original whole-operation budget and actual pending Python signal.
// Keep the Python-error path out of the recursive value visitor's stack frame.
// This boundary remains checked at every existing signal/deadline checkpoint.
#[inline(never)]
pub(crate) fn check(py: Python<'_>, budget: &dyn Checkpoint) -> PyResult<()> {
    budget.checkpoint(py)
}
pub(crate) fn checkpoint(py: Python<'_>, budget: Option<&dyn Checkpoint>) -> PyResult<()> {
    match budget {
        Some(budget) => check(py, budget),
        None => py.check_signals(),
    }
}
