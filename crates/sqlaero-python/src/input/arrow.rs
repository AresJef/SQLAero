//! Canonical CPU Arrow sources, imported through the public C Data interface.

use crate::control::Checkpoint;
use crate::input::source::PrepareError;
use std::ffi::{c_char, c_int, c_void};

use super::cell::{NativeError, ProviderSink, Schema};
use super::{ArrowProvider, ProviderBindings, ScalarTypes};
use arrow_array::ffi::FFI_ArrowArray;
use arrow_array::{
    Array, BooleanArray, Date32Array, Date64Array, Decimal32Array, Decimal64Array, Decimal128Array,
    Decimal256Array, DurationMicrosecondArray, DurationMillisecondArray, DurationNanosecondArray,
    DurationSecondArray, Float32Array, Float64Array, Int8Array, Int16Array, Int32Array, Int64Array,
    Time32MillisecondArray, Time32SecondArray, Time64MicrosecondArray, Time64NanosecondArray,
    TimestampMicrosecondArray, TimestampMillisecondArray, TimestampNanosecondArray,
    TimestampSecondArray, UInt8Array, UInt16Array, UInt32Array, UInt64Array,
};
use arrow_buffer::{ArrowNativeType, BooleanBuffer, NullBuffer, ScalarBuffer, i256};
use arrow_data::{ByteView, validate_binary_view};
use arrow_schema::{DataType, TimeUnit as ArrowTimeUnit, ffi::FFI_ArrowSchema};
use pyo3::exceptions::{PyBufferError, PyTypeError};
use pyo3::prelude::*;
use pyo3::types::{PyList, PyModule, PyString, PyTuple, PyType};
use sqlaero_transcode::decimal::Coefficient;
use sqlaero_transcode::structure::DictionaryId;
use sqlaero_transcode::value::ScalarRef;

use super::source::{PreparedSource, Shape};
use crate::errors;
use sqlaero_transcode::temporal::{TimeKind, TimeUnit};

mod dictionary;
pub(super) mod names;
mod native;
use dictionary::dictionary_label;
pub(super) use native::ArrayRef;
use native::Record as StructArray;
mod offset;
mod projection;
mod schema;
use projection::consume as consume_value;
use schema::{Field, View as TypeView};

/// The five fields of the public Arrow C Stream ABI. Apache's record-batch
/// reader requires a Struct root, while this input also accepts primitive
/// streams from ChunkedArray and Polars Series. Only the pull wrapper lives
/// here; array/schema parsing and native buffers use Apache Arrow.
#[repr(C)]
struct StreamAbi {
    get_schema: Option<unsafe extern "C" fn(*mut Self, *mut FFI_ArrowSchema) -> c_int>,
    get_next: Option<unsafe extern "C" fn(*mut Self, *mut FFI_ArrowArray) -> c_int>,
    get_last_error: Option<unsafe extern "C" fn(*mut Self) -> *const c_char>,
    release: Option<unsafe extern "C" fn(*mut Self)>,
    private_data: *mut c_void,
}

impl StreamAbi {
    fn empty() -> Self {
        Self {
            get_schema: None,
            get_next: None,
            get_last_error: None,
            release: None,
            private_data: std::ptr::null_mut(),
        }
    }

    fn borrow<'a>(capsule: &'a mut Py<PyAny>, py: Python<'_>) -> PyResult<&'a mut Self> {
        // SAFETY: only canonical producers supply this private capsule. Its
        // owner stays attached and exclusive throughout each pull.
        let stream = unsafe {
            let raw =
                pyo3::ffi::PyCapsule_GetPointer(capsule.as_ptr(), c"arrow_array_stream".as_ptr())
                    .cast::<Self>();
            raw.as_mut().ok_or_else(|| PyErr::fetch(py))?
        };
        if stream.release.is_none() {
            return Err(invalid(py, "Arrow stream capsule was already consumed"));
        }
        if stream.get_next.is_none() {
            return Err(invalid(py, "Arrow stream has no get_next callback"));
        }
        Ok(stream)
    }

    fn failure(&mut self, py: Python<'_>, operation: &str, status: c_int) -> PyErr {
        let mut bytes = [0u8; 512];
        let mut length = 0;
        let mut clipped = false;
        if let Some(callback) = self.get_last_error {
            // SAFETY: called only after a failed operation on a live standard
            // stream. The producer owns the returned NUL-terminated message.
            let message = unsafe { callback(self) };
            if !message.is_null() {
                while length < bytes.len() {
                    // SAFETY: a valid C string is readable through its NUL;
                    // stop at that NUL, or after the bounded diagnostic prefix.
                    let byte = unsafe { *message.add(length).cast::<u8>() };
                    if byte == 0 {
                        break;
                    }
                    bytes[length] = byte;
                    length += 1;
                }
                clipped = length == bytes.len();
            }
        }
        errors::builtin_format::<PyTypeError>(
            py,
            format_args!(
                "Arrow stream {operation} failed with status {status}: {}{}",
                bytes[..length].escape_ascii(),
                if clipped { " [truncated]" } else { "" }
            ),
        )
    }
}

/// Optional random-label history keeps ordinary inline source headers small.
struct RetainedChunks {
    chunks: Vec<(usize, ArrayRef)>,
}

// Per-thread export and pull counts let the loopback driver check that a
// suspended source never reopens its stream or scans earlier chunks.
thread_local! {
    static STREAM_COUNTS: std::cell::Cell<(u64,u64,u64)> = const { std::cell::Cell::new((0,0,0)) };
}

#[pyfunction]
pub(crate) fn _async_arrow_counts() -> (u64, u64, u64) {
    STREAM_COUNTS.get()
}

struct StreamStorage {
    capsule: Option<Py<PyAny>>,
    current: Option<ArrayRef>,
    start: usize,
    end: usize,
    retained: Option<Box<RetainedChunks>>,
}

fn release_capsule(py: Python<'_>, capsule: &Py<PyAny>) {
    let pending = PyErr::take(py);
    // SAFETY: the canonical producer owns the named ABI allocation. Move the
    // live stream exactly once, leaving an empty ABI for the capsule destructor
    // before invoking any producer code, including a reentrant release.
    unsafe {
        let raw = pyo3::ffi::PyCapsule_GetPointer(capsule.as_ptr(), c"arrow_array_stream".as_ptr())
            .cast::<StreamAbi>();
        if !raw.is_null()
            && let Some(release) = (*raw).release
        {
            let mut moved = std::ptr::replace(raw, StreamAbi::empty());
            release(&mut moved);
            let (exports, pulls, releases) = STREAM_COUNTS.get();
            STREAM_COUNTS.set((exports, pulls, releases.wrapping_add(1)));
        }
    }
    // A cleanup error cannot replace the failure that caused this drop.
    drop(PyErr::take(py));
    if let Some(error) = pending {
        error.restore(py);
    }
}

impl StreamStorage {
    fn release_attached(py: Python<'_>, owner: &mut Option<Py<PyAny>>) {
        if let Some(capsule) = owner.take() {
            release_capsule(py, &capsule);
        }
    }
}

impl Drop for StreamStorage {
    fn drop(&mut self) {
        if self.capsule.is_some() {
            Python::try_attach(|py| Self::release_attached(py, &mut self.capsule));
        }
    }
}

enum Storage {
    Single(ArrayRef),
    Stream(StreamStorage),
}

/// Boundary-owned source. Rust Arrow buffers own the moved C release callback;
/// the Python owner and token keep provider access/release in the right domain.
pub(crate) struct Prepared<'py> {
    storage: Storage,
    fast_path: Option<Box<FastPath>>,
    field: Field,
    shape: Shape,
    owner: Bound<'py, PyAny>,
    offsets: Option<Box<offset::Offsets<'py>>>,
    names: names::Source<'py>,
}

/// Attached source metadata and its current schema position. This carries no
/// SQL context or formatted answers, and is borrowed only for this traversal.
struct Read<'a, 'py> {
    owner: &'a Bound<'py, PyAny>,
    offsets: &'a mut Option<Box<offset::Offsets<'py>>>,
    names: &'a mut names::Source<'py>,
    node: usize,
}

impl<'py> Read<'_, 'py> {
    fn at(&mut self, node: usize) -> Read<'_, 'py> {
        Read {
            owner: self.owner,
            offsets: self.offsets,
            names: self.names,
            node,
        }
    }
    fn child(
        &mut self,
        edge: names::Edge,
        dtype: TypeView<'_>,
        wanted: bool,
        budget: &dyn Checkpoint,
    ) -> PyResult<usize> {
        if wanted && names::needed(dtype) {
            self.names.child(self.node, edge, budget)
        } else {
            Ok(0)
        }
    }
    fn dictionary(
        &mut self,
        mut dtype: TypeView<'_>,
        wanted: bool,
        budget: &dyn Checkpoint,
    ) -> PyResult<()> {
        while let TypeView::Dictionary(_, value) = dtype {
            self.node = self.child(names::Edge::Value, value.data_type(), wanted, budget)?;
            dtype = value.data_type();
        }
        Ok(())
    }
}

/// These strategies are mutually exclusive for one validated source schema.
/// A generic source owns neither, keeping the original Prepared header small.
enum FastPath {
    Dictionary(dictionary::Reader),
    Int64(Int64Views),
    Float32(FloatReader<f32>),
    Boolean(BooleanReader),
    Float64(FloatReader<f64>),
    Decimal128(DecimalReader<i128>),
    Decimal256(DecimalReader<i256>),
}

/// Public typed arrays retain their own buffers and validity/offset metadata.
/// This replaces repeated dynamic downcasts, not the original root ownership
/// or the producer's required buffer-lifetime and input-stability contract.
enum Int64Views {
    Vector(Int64Array),
    Table(Vec<Int64Array>),
}

impl Int64Views {
    fn prepare(
        py: Python<'_>,
        array: &ArrayRef,
        shape: Shape,
        budget: &dyn Checkpoint,
    ) -> PyResult<Option<Self>> {
        // Tiny chunks cannot amortize new strategy/column allocations. This
        // also keeps long sources made of many tiny chunks on the old path.
        if array.len() < 32 {
            return Ok(None);
        }
        let views = match shape {
            Shape::Vector { .. } if array.data_type().is_scalar(&DataType::Int64) => {
                let Some(values) = array.as_any().downcast_ref::<Int64Array>() else {
                    return Ok(None);
                };
                Self::Vector(values.clone())
            }
            Shape::Table { columns, .. } if columns != 0 => {
                let TypeView::Struct(fields) = array.data_type() else {
                    return Ok(None);
                };
                // Nullable Struct parents and nested Struct vectors retain
                // their existing visitor. No parent validity is discarded.
                if fields.len() != columns || array.null_count() != 0 {
                    return Ok(None);
                }
                for (index, field) in fields.iter().enumerate() {
                    if index != 0 && index.is_multiple_of(64) {
                        crate::control::check(py, budget)?;
                    }
                    if !field.data_type().is_scalar(&DataType::Int64) {
                        return Ok(None);
                    }
                }
                let Some(data) = array.as_any().downcast_ref::<StructArray>() else {
                    return Ok(None);
                };
                let mut values = Vec::new();
                values
                    .try_reserve_exact(columns)
                    .map_err(|_| errors::memory_error(py))?;
                for column in 0..columns {
                    if column != 0 && column.is_multiple_of(64) {
                        crate::control::check(py, budget)?;
                    }
                    let Some(value) = data.column(column).as_any().downcast_ref::<Int64Array>()
                    else {
                        return Ok(None);
                    };
                    values.push(value.clone());
                }
                Self::Table(values)
            }
            _ => return Ok(None),
        };
        Ok(Some(views))
    }

    fn write(
        &self,
        py: Python<'_>,
        row: usize,
        column: usize,
        target: &mut (impl ProviderSink + ?Sized),
    ) -> PyResult<()> {
        let values = match self {
            Self::Vector(values) if column == 0 => values,
            Self::Vector(_) => return Err(invalid(py, "Arrow cell is outside its prepared shape")),
            Self::Table(columns) => columns
                .get(column)
                .ok_or_else(|| invalid(py, "Arrow cell is outside its prepared shape"))?,
        };
        Self::write_value(py, values, row, target)
    }

    fn write_value(
        py: Python<'_>,
        values: &Int64Array,
        row: usize,
        target: &mut (impl ProviderSink + ?Sized),
    ) -> PyResult<()> {
        if row >= values.len() {
            return Err(invalid(py, "Arrow child index is outside its array"));
        }
        if values.is_null(row) {
            target.scalar(py, ScalarRef::Null)
        } else {
            let value = values.value(row);
            target.signed(py, value)
        }
    }
}

/// Own only the two public buffers used by the native float vector readers.
/// Logical slices already contain source offsets; never apply them twice.
/// The two primitive instantiations convert to binary64 statically.
struct FloatReader<T: ArrowNativeType + Into<f64>> {
    values: ScalarBuffer<T>,
    nulls: Option<NullBuffer>,
}

impl<T: ArrowNativeType + Into<f64>> FloatReader<T> {
    fn write(
        &self,
        py: Python<'_>,
        row: usize,
        target: &mut (impl ProviderSink + ?Sized),
    ) -> PyResult<()> {
        if row >= self.values.len() {
            return Err(invalid(py, "Arrow child index is outside its array"));
        }
        if self.nulls.as_ref().is_some_and(|nulls| nulls.is_null(row)) {
            return target.scalar(py, ScalarRef::Null);
        }
        let value = self.values[row].into();
        target.float(py, value)
    }
}

/// Decimal values and validity already include the logical slice offsets.
struct DecimalReader<T: ArrowNativeType> {
    values: ScalarBuffer<T>,
    nulls: Option<NullBuffer>,
    scale: i8,
}

impl<T: ArrowNativeType> DecimalReader<T> {
    fn read(
        &self,
        py: Python<'_>,
        row: usize,
        target: &mut dyn ProviderSink,
    ) -> PyResult<Option<T>> {
        // Preserve the scalar consumer's work charge after read_cell.
        target.checkpoint(py, 1)?;
        if row >= self.values.len() {
            return Err(invalid(py, "Arrow child index is outside its array"));
        }
        if self.nulls.as_ref().is_some_and(|nulls| nulls.is_null(row)) {
            return Ok(None);
        }
        Ok(Some(self.values[row]))
    }
}

fn write_decimal256(
    py: Python<'_>,
    value: i256,
    scale: i8,
    target: &mut (impl ProviderSink + ?Sized),
) -> PyResult<()> {
    let coefficient = Coefficient::from_signed_le(&value.to_le_bytes()).map_err(|message| {
        target.limit_error(py, crate::input::cell::InputLimit::NumericRange, message)
    })?;
    target.scalar(py, coefficient.scalar(scale))
}

/// Retain only the public bit-packed data and validity used by this reader.
/// Each buffer already carries its own bit offset and logical slice length.
struct BooleanReader {
    values: BooleanBuffer,
    nulls: Option<NullBuffer>,
}

impl BooleanReader {
    fn prepare(array: &ArrayRef) -> Option<Self> {
        let values = array.as_any().downcast_ref::<BooleanArray>()?;
        Some(Self {
            values: values.values().clone(),
            nulls: values.nulls().cloned(),
        })
    }

    fn read(&self, py: Python<'_>, row: usize) -> PyResult<ScalarRef<'static>> {
        if row >= self.values.len() {
            return Err(invalid(py, "Arrow child index is outside its array"));
        }
        Ok(
            if self.nulls.as_ref().is_some_and(|nulls| nulls.is_null(row)) {
                ScalarRef::Null
            } else {
                ScalarRef::Boolean(self.values.value(row))
            },
        )
    }
}

/// Keep existing native strategies first. Only long primitive vectors prepare
/// an additional data/validity owner, after the current chunk is valid.
fn native_fast_path(
    py: Python<'_>,
    array: &ArrayRef,
    shape: Shape,
    budget: &dyn Checkpoint,
) -> PyResult<Option<FastPath>> {
    if let Some(reader) = dictionary::Reader::prepare(array.data_type(), shape) {
        return Ok(Some(FastPath::Dictionary(reader)));
    }
    if let Some(views) = Int64Views::prepare(py, array, shape, budget)? {
        return Ok(Some(FastPath::Int64(views)));
    }
    if !matches!(shape, Shape::Vector { length } if length >= 32) || array.len() < 32 {
        return Ok(None);
    }
    // Defer physical mismatches until a non-null value is requested.
    Ok(match array.data_type().scalar() {
        Some(DataType::Boolean) => BooleanReader::prepare(array).map(FastPath::Boolean),
        Some(DataType::Float32) => array.as_any().downcast_ref::<Float32Array>().map(|values| {
            FastPath::Float32(FloatReader {
                values: values.values().clone(),
                nulls: values.nulls().cloned(),
            })
        }),
        Some(DataType::Float64) => array.as_any().downcast_ref::<Float64Array>().map(|values| {
            FastPath::Float64(FloatReader {
                values: values.values().clone(),
                nulls: values.nulls().cloned(),
            })
        }),
        Some(DataType::Decimal128(_, scale)) => array
            .as_any()
            .downcast_ref::<Decimal128Array>()
            .map(|values| {
                FastPath::Decimal128(DecimalReader {
                    values: values.values().clone(),
                    nulls: values.nulls().cloned(),
                    scale: *scale,
                })
            }),
        Some(DataType::Decimal256(_, scale)) => array
            .as_any()
            .downcast_ref::<Decimal256Array>()
            .map(|values| {
                FastPath::Decimal256(DecimalReader {
                    values: values.values().clone(),
                    nulls: values.nulls().cloned(),
                    scale: *scale,
                })
            }),
        _ => None,
    })
}

fn invalid(py: Python<'_>, message: impl AsRef<str>) -> PyErr {
    errors::builtin_message::<PyTypeError>(py, message)
}

fn current_python_error(py: Python<'_>) -> PyResult<()> {
    // SAFETY: this thread is attached; observing the current error indicator
    // does not call Python or normalize/replace the original exception.
    if unsafe { pyo3::ffi::PyErr_Occurred() }.is_null() {
        Ok(())
    } else {
        Err(PyErr::fetch(py))
    }
}

/// The package and its native library must both publish this exact class.
struct ClassExport {
    key: Py<PyString>,
    class: Py<PyType>,
}

pub(super) struct ArrowTypes {
    module: Py<PyModule>,
    library: Py<PyModule>,
    array: Py<PyType>,
    data_type: ClassExport,
    chunked: ClassExport,
    batch: ClassExport,
    table: ClassExport,
    cpu_key: Py<PyString>,
    rows_key: Py<PyString>,
    columns_key: Py<PyString>,
}

/// Two mutable dictionaries alone cannot establish native provenance.
/// Check flags before any type metadata that could dispatch to a metaclass.
fn native_arrow_class(typ: &Bound<'_, PyType>, name: &Bound<'_, PyString>) -> PyResult<bool> {
    match ArrowTypes::native_name(typ)? {
        Some(actual) => Ok(actual.to_str()? == name.to_str()?),
        None => Ok(false),
    }
}

impl ArrowTypes {
    pub(crate) fn traverse(
        &self,
        visit: &pyo3::class::PyVisit<'_>,
    ) -> Result<(), pyo3::class::PyTraverseError> {
        visit.call(&self.module)?;
        visit.call(&self.library)?;
        visit.call(&self.array)?;
        for export in [&self.data_type, &self.chunked, &self.batch, &self.table] {
            visit.call(&export.key)?;
            visit.call(&export.class)?;
        }
        visit.call(&self.cpu_key)?;
        visit.call(&self.rows_key)?;
        visit.call(&self.columns_key)
    }

    fn native_name<'py>(typ: &Bound<'py, PyType>) -> PyResult<Option<Bound<'py, PyString>>> {
        if !crate::py_util::is_static_immutable_type(typ) || !typ.is_exact_instance_of::<PyType>() {
            return Ok(None);
        }
        if typ.module()?.to_str()? != "pyarrow.lib" {
            return Ok(None);
        }
        typ.name().map(Some)
    }

    pub(super) fn new(
        module: &Bound<'_, PyModule>,
        array: &Bound<'_, PyType>,
        library: Bound<'_, PyModule>,
        bindings: &mut ProviderBindings,
    ) -> PyResult<Option<Self>> {
        let array_key = super::provider_key(module.py(), b"Array")?;
        if !native_arrow_class(array, array_key.bind(module.py()))?
            || !bindings
                .item(&library.dict(), array_key.bind(module.py()))?
                .is_some_and(|base| base.is(array))
        {
            return Ok(None);
        }
        let mut class = |name: &[u8]| -> PyResult<Option<ClassExport>> {
            let key = super::provider_key(module.py(), name)?;
            let Some(value) = bindings.item(&module.dict(), key.bind(module.py()))? else {
                return Ok(None);
            };
            let Ok(class) = value.cast_into::<PyType>() else {
                return Ok(None);
            };
            if !native_arrow_class(&class, key.bind(module.py()))? {
                return Ok(None);
            }
            Ok(Some(ClassExport {
                key,
                class: class.unbind(),
            }))
        };
        let (Some(chunked), Some(batch), Some(table), Some(data_type)) = (
            class(b"ChunkedArray")?,
            class(b"RecordBatch")?,
            class(b"Table")?,
            class(b"DataType")?,
        ) else {
            return Ok(None);
        };
        if !bindings
            .item(&library.dict(), data_type.key.bind(module.py()))?
            .is_some_and(|base| base.is(data_type.class.bind(module.py())))
        {
            return Ok(None);
        }
        Ok(Some(Self {
            data_type,
            module: module.clone().unbind(),
            library: library.unbind(),
            array: array.clone().unbind(),
            chunked,
            batch,
            table,
            cpu_key: super::provider_key(module.py(), b"is_cpu")?,
            rows_key: super::provider_key(module.py(), b"num_rows")?,
            columns_key: super::provider_key(module.py(), b"num_columns")?,
        }))
    }

    fn canonical_array(&self, dtype: &Bound<'_, PyType>) -> PyResult<bool> {
        if !super::actual_type_is_subtype(dtype, self.array.bind(dtype.py())) {
            return Ok(false);
        }
        let Some(name) = Self::native_name(dtype)? else {
            return Err(invalid(
                dtype.py(),
                "Arrow extension storage is outside the supported input contract",
            ));
        };
        self.exported_class(dtype, &name, true)
    }

    // Concrete DataType classes may be published only by pyarrow.lib.
    fn exported_class(
        &self,
        dtype: &Bound<'_, PyType>,
        name: &Bound<'_, PyString>,
        require_public: bool,
    ) -> PyResult<bool> {
        if !self.library_class(dtype, name)? {
            return Ok(false);
        }
        Ok(match self.module.bind(dtype.py()).dict().get_item(name)? {
            Some(class) => dtype.is(&class),
            None => !require_public,
        })
    }

    fn library_class(
        &self,
        dtype: &Bound<'_, PyType>,
        key: &Bound<'_, PyString>,
    ) -> PyResult<bool> {
        Ok(self
            .library
            .bind(dtype.py())
            .dict()
            .get_item(key)?
            .is_some_and(|canonical| dtype.is(&canonical)))
    }

    pub(super) fn recognizes_source(&self, value: &Bound<'_, PyAny>) -> PyResult<bool> {
        let dtype = value.get_type();
        Ok(self.canonical_vector(&dtype)? || self.canonical_table(&dtype)?)
    }

    fn canonical_vector(&self, dtype: &Bound<'_, PyType>) -> PyResult<bool> {
        let py = dtype.py();
        if dtype.is(self.chunked.class.bind(py)) {
            self.library_class(dtype, self.chunked.key.bind(py))
        } else {
            self.canonical_array(dtype)
        }
    }

    fn canonical_table(&self, dtype: &Bound<'_, PyType>) -> PyResult<bool> {
        let py = dtype.py();
        for export in [&self.table, &self.batch] {
            if dtype.is(export.class.bind(py)) && self.library_class(dtype, export.key.bind(py))? {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

fn is_cpu(value: &Bound<'_, PyAny>) -> PyResult<bool> {
    errors::attribute(value, c"is_cpu")?.extract()
}

/// Retain a genuine CPU Buffer containing a NumPy view's origin address.
/// Array.buffers() supplies physical storage, including a slice's parent
/// allocation; neither logical Array bytes nor NumPy nbytes define this range.
/// Only metadata is inspected here. The NumPy reader acquires its own public
/// buffer export before checking the complete proposed shape/stride span.
pub(super) fn allocation_buffer<'py>(
    provider: &ArrowProvider,
    owner: &Bound<'py, PyAny>,
    address: usize,
    budget: &dyn Checkpoint,
) -> PyResult<Option<Bound<'py, PyAny>>> {
    let py = owner.py();
    crate::control::check(py, budget)?;
    let Some(types) = provider.types(py, budget)? else {
        return Ok(None);
    };
    if !types.canonical_array(&owner.get_type())? || !is_cpu(owner)? {
        return Ok(None);
    }
    let key = super::provider_key(py, b"Buffer")?.into_bound(py);
    let Some(buffer_type) = types
        .module
        .bind(py)
        .dict()
        .get_item(&key)?
        .and_then(|value| value.cast_into::<PyType>().ok())
    else {
        return Ok(None);
    };
    if !native_arrow_class(&buffer_type, &key)? || !types.library_class(&buffer_type, &key)? {
        return Ok(None);
    }
    let buffers = owner.call_method0(c"buffers")?.cast_into::<PyList>()?;
    crate::control::check(py, budget)?;
    for index in 0..buffers.len() {
        crate::control::check(py, budget)?;
        let buffer = buffers.get_item(index)?;
        if buffer.is_none() {
            continue;
        }
        if !super::actual_instance(&buffer, &buffer_type) {
            return Err(invalid(py, "Arrow buffers() returned a non-Buffer object"));
        }
        if !errors::attribute(&buffer, c"is_cpu")?.extract::<bool>()? {
            return Ok(None);
        }
        let start: usize = errors::attribute(&buffer, c"address")?.extract()?;
        let length: usize = errors::attribute(&buffer, c"size")?.extract()?;
        if length == 0 {
            continue;
        }
        let end = start.checked_add(length).ok_or_else(|| {
            errors::builtin_message::<PyBufferError>(
                py,
                "Arrow Buffer address range overflows usize",
            )
        })?;
        if start == 0 {
            return Err(errors::builtin_message::<PyBufferError>(
                py,
                "nonempty Arrow Buffer has a null address",
            ));
        }
        if start <= address && address < end {
            return Ok(Some(buffer));
        }
    }
    Ok(None)
}

/// Recognize only canonical PyArrow CPU classes already loaded by the caller.
/// Ordinary SQLAero input never imports an optional provider merely to probe it.
pub(crate) fn prepare<'py>(
    map: crate::input::source::PrepareMap,
    scalar_types: &ScalarTypes,
    value: &Bound<'py, PyAny>,
    budget: &dyn Checkpoint,
) -> PyResult<Option<Prepared<'py>>> {
    let py = value.py();
    crate::control::check(py, budget)?;
    let Some(types) = scalar_types.arrow_types(py, budget)? else {
        return Ok(None);
    };
    let dtype = value.get_type();
    let vector = types.canonical_vector(&dtype)?;
    if !vector && !types.canonical_table(&dtype)? {
        return Ok(None);
    }
    if !value.getattr(types.cpu_key.bind(py))?.extract::<bool>()? {
        return Ok(None);
    }
    let shape = if vector {
        Shape::Vector {
            length: value.len()?,
        }
    } else {
        Shape::Table {
            rows: value.getattr(types.rows_key.bind(py))?.extract()?,
            columns: value.getattr(types.columns_key.bind(py))?.extract()?,
        }
    };
    prepare_exported(
        map,
        value,
        value,
        shape,
        names::Source::arrow(value, shape),
        budget,
    )
    .map(Some)
}

/// Pandas' extension protocol may return either of the canonical CPU vector
/// containers. Qualify the actual result before any C export can run.
pub(super) fn prepare_pandas_export<'py>(
    map: crate::input::source::PrepareMap,
    provider: &ArrowProvider,
    owner: &Bound<'py, PyAny>,
    exported: &Bound<'py, PyAny>,
    length: usize,
    budget: &dyn Checkpoint,
) -> PyResult<Prepared<'py>> {
    let py = owner.py();
    let canonical = match provider.types(py, budget)? {
        Some(types) => types.canonical_vector(&exported.get_type())? && is_cpu(exported)?,
        None => false,
    };
    if !canonical {
        return Err(invalid(
            py,
            "Pandas Arrow export must return a canonical CPU Arrow Array or ChunkedArray",
        ));
    }
    if exported.len()? != length {
        return Err(invalid(
            py,
            "Pandas Arrow export length does not match its prepared logical shape",
        ));
    }
    let shape = Shape::Vector { length };
    prepare_exported(
        map,
        owner,
        exported,
        shape,
        names::Source::arrow(exported, shape),
        budget,
    )
}

/// Import a public CPU export whose canonical outer type was already checked.
/// Polars calls this after separating Object columns and preserving its shape.
pub(crate) fn prepare_exported<'py>(
    map: crate::input::source::PrepareMap,
    owner: &Bound<'py, PyAny>,
    exported: &Bound<'py, PyAny>,
    shape: Shape,
    mut names: names::Source<'py>,
    budget: &dyn Checkpoint,
) -> PyResult<Prepared<'py>> {
    let py = owner.py();
    crate::control::check(py, budget)?;
    if exported.hasattr(c"__arrow_c_array__")? {
        let capsules = exported.call_method0(c"__arrow_c_array__")?;
        crate::control::check(py, budget)?;
        let pair = capsules.cast::<PyTuple>()?;
        if pair.len() != 2 {
            return Err(invalid(
                py,
                "Arrow array export must return schema and array capsules",
            ));
        }
        let schema_capsule = pair.get_item(0)?;
        let array_capsule = pair.get_item(1)?;
        // SAFETY: named PyCapsules are checked by CPython. Both complete C
        // structures are moved once, leaving empty release slots in capsules.
        let (schema, array) = unsafe {
            let schema =
                pyo3::ffi::PyCapsule_GetPointer(schema_capsule.as_ptr(), c"arrow_schema".as_ptr())
                    .cast::<FFI_ArrowSchema>();
            if schema.is_null() {
                return Err(PyErr::fetch(py));
            }
            let array =
                pyo3::ffi::PyCapsule_GetPointer(array_capsule.as_ptr(), c"arrow_array".as_ptr())
                    .cast::<FFI_ArrowArray>();
            if array.is_null() {
                return Err(PyErr::fetch(py));
            }
            if (*schema).release().is_none() || (*array).is_released() {
                return Err(invalid(
                    py,
                    "Arrow schema or array capsule was already consumed",
                ));
            }
            (
                FFI_ArrowSchema::from_raw(schema),
                FFI_ArrowArray::from_raw(array),
            )
        };
        let field =
            schema::import(py, &schema, &mut names, budget).map_err(|error| map(py, error))?;
        validate_field(py, &field, 0, budget).map_err(|error| map(py, error))?;
        crate::control::check(py, budget)?;
        let array = native::import(py, array, &field, budget)?;
        validate_root_shape(py, &array, shape)?;
        let fast_path = native_fast_path(py, &array, shape, budget)?
            .map(|views| crate::py_util::boxed(py, views))
            .transpose()?;
        return Ok(Prepared {
            storage: Storage::Single(array),
            fast_path,
            field,
            shape,
            owner: owner.clone(),
            offsets: None,
            names,
        });
    }
    let capsule = exported.call_method0(c"__arrow_c_stream__")?;
    let mut storage = StreamStorage {
        capsule: Some(capsule.unbind()),
        current: None,
        start: 0,
        end: 0,
        retained: None,
    };
    let (exports, pulls, releases) = STREAM_COUNTS.get();
    STREAM_COUNTS.set((exports.wrapping_add(1), pulls, releases));
    crate::control::check(py, budget)?;
    let capsule = storage
        .capsule
        .as_mut()
        .ok_or_else(|| invalid(py, "missing Arrow stream"))?;
    let stream = StreamAbi::borrow(capsule, py)?;
    let Some(get_schema) = stream.get_schema else {
        return Err(invalid(py, "Arrow stream has no get_schema callback"));
    };
    let mut schema = FFI_ArrowSchema::empty();
    // SAFETY: the live standard stream owns both callback and private state;
    // schema is an initialized empty out-parameter with its own release guard.
    let status = unsafe { get_schema(stream, &mut schema) };
    current_python_error(py)?;
    if status != 0 {
        return Err(stream.failure(py, "get_schema", status));
    }
    crate::control::check(py, budget)?;
    if schema.release().is_none() {
        return Err(invalid(py, "Arrow stream returned a released schema"));
    }
    let field = schema::import(py, &schema, &mut names, budget).map_err(|error| map(py, error))?;
    validate_field(py, &field, 0, budget).map_err(|error| map(py, error))?;
    validate_table_schema(py, &field, shape)?;
    crate::control::check(py, budget)?;
    Ok(Prepared {
        storage: Storage::Stream(storage),
        fast_path: None,
        field,
        shape,
        owner: owner.clone(),
        offsets: None,
        names,
    })
}

fn validate_table_schema(py: Python<'_>, field: &Field, shape: Shape) -> PyResult<()> {
    if let Shape::Table { columns, .. } = shape {
        match field.data_type() {
            TypeView::Struct(fields) if fields.len() == columns => {}
            _ => {
                return Err(invalid(
                    py,
                    "Arrow table schema does not match its declared columns",
                ));
            }
        }
    }
    Ok(())
}

fn validate_root_shape(py: Python<'_>, array: &ArrayRef, shape: Shape) -> PyResult<()> {
    match shape {
        Shape::Vector { length } if array.len() == length => Ok(()),
        Shape::Table { rows, columns }
            if array.len() == rows
                && matches!(array.data_type(), TypeView::Struct(fields) if fields.len() == columns) =>
        {
            Ok(())
        }
        _ => Err(invalid(
            py,
            "Arrow array does not match its prepared logical shape",
        )),
    }
}

fn validate_field(
    py: Python<'_>,
    field: &Field,
    depth: usize,
    budget: &dyn Checkpoint,
) -> Result<(), PrepareError> {
    budget.bytes(py, 8)?;
    if depth >= 64 {
        return Err(PrepareError::ContainerNesting(
            "Arrow schema exceeds 64 nested container levels",
        ));
    }
    match field.data_type() {
        TypeView::Scalar(dtype) => match dtype {
            DataType::Null
            | DataType::Boolean
            | DataType::Int8
            | DataType::Int16
            | DataType::Int32
            | DataType::Int64
            | DataType::UInt8
            | DataType::UInt16
            | DataType::UInt32
            | DataType::UInt64
            | DataType::Float32
            | DataType::Float64
            | DataType::Utf8
            | DataType::LargeUtf8
            | DataType::Utf8View
            | DataType::Binary
            | DataType::LargeBinary
            | DataType::BinaryView
            | DataType::Date32
            | DataType::Date64
            | DataType::Duration(_)
            | DataType::Decimal32(_, _)
            | DataType::Decimal64(_, _)
            | DataType::Decimal128(_, _)
            | DataType::Decimal256(_, _) => Ok(()),
            DataType::Time32(ArrowTimeUnit::Second | ArrowTimeUnit::Millisecond)
            | DataType::Time64(ArrowTimeUnit::Microsecond | ArrowTimeUnit::Nanosecond) => Ok(()),
            DataType::FixedSizeBinary(width) if *width >= 0 => Ok(()),
            _ => Err(invalid(py, "unsupported Arrow logical input dtype").into()),
        },
        TypeView::Timestamp(..) => Ok(()),
        TypeView::List(child) | TypeView::LargeList(child) => {
            validate_field(py, child, depth + 1, budget)
        }
        TypeView::FixedSizeList(child, width) if *width >= 0 => {
            validate_field(py, child, depth + 1, budget)
        }
        TypeView::Struct(fields) => {
            for child in fields {
                validate_field(py, child, depth + 1, budget)?;
            }
            Ok(())
        }
        TypeView::Dictionary(key, value) => {
            if !matches!(
                key,
                DataType::Int8
                    | DataType::Int16
                    | DataType::Int32
                    | DataType::Int64
                    | DataType::UInt8
                    | DataType::UInt16
                    | DataType::UInt32
                    | DataType::UInt64
            ) {
                return Err(
                    invalid(py, "Arrow dictionary key must be an 8/16/32/64-bit integer").into(),
                );
            }
            validate_field(py, value, depth + 1, budget)
        }
        _ => Err(invalid(py, "unsupported Arrow logical input dtype").into()),
    }
}

impl Prepared<'_> {
    pub(crate) fn read_text_label(
        &mut self,
        index: usize,
        identity: DictionaryId,
        target: &mut dyn ProviderSink,
        budget: &dyn Checkpoint,
    ) -> PyResult<bool> {
        if !matches!(
            self.field.data_type().scalar(),
            Some(DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View)
        ) {
            return Ok(false);
        }
        let py = self.owner.py();
        target.checkpoint(py, 1)?;
        let (array, local) = self.storage.current_array(
            py,
            index,
            &self.field,
            self.shape,
            &mut self.fast_path,
            budget,
        )?;
        // A chunk's local index is not unique across the full label column.
        // Only single arrays use the prepared column's stable identity.
        if matches!(self.shape, Shape::Vector { length } if length == array.len())
            && target.referenced_text(
                py,
                &TextReference {
                    identity: Some(identity),
                    values: array,
                    index: local,
                    channel: 0,
                    scalar_label: true,
                },
                budget,
            )?
        {
            return Ok(true);
        }
        consume_scalar(py, array, local, target, budget, &mut self.offsets)?;
        Ok(true)
    }

    /// Qualified categorical labels need native random access. Retain only
    /// already visited chunk owners, never values, Python rows or SQL bytes.
    /// Ordinary streaming inputs keep their one-current-chunk release policy.
    pub(crate) fn enable_random(&mut self, budget: &dyn Checkpoint) -> PyResult<()> {
        let py = self.owner.py();
        crate::control::check(py, budget)?;
        if let Storage::Stream(stream) = &mut self.storage
            && stream.retained.is_none()
        {
            stream.retained = Some(crate::py_util::boxed(
                py,
                RetainedChunks { chunks: Vec::new() },
            )?);
        }
        Ok(())
    }
}

impl Storage {
    /// Borrow the root already owned by the single array or current chunk.
    /// Only a missing or out-of-window chunk needs the stream state machine.
    #[inline]
    fn current_array(
        &mut self,
        py: Python<'_>,
        row: usize,
        field: &Field,
        shape: Shape,
        fast_path: &mut Option<Box<FastPath>>,
        budget: &dyn Checkpoint,
    ) -> PyResult<(&ArrayRef, usize)> {
        match self {
            Self::Single(array) => Ok((array, row)),
            Self::Stream(stream) => {
                if stream.current.is_none() || !(stream.start..stream.end).contains(&row) {
                    return stream.load_or_replay(py, row, field, shape, fast_path, budget);
                }
                let array = stream
                    .current
                    .as_ref()
                    .ok_or_else(|| invalid(py, "Arrow stream has no current chunk"))?;
                Ok((array, row - stream.start))
            }
        }
    }
}

impl StreamStorage {
    #[cold]
    fn load_or_replay(
        &mut self,
        py: Python<'_>,
        row: usize,
        field: &Field,
        shape: Shape,
        fast_path: &mut Option<Box<FastPath>>,
        budget: &dyn Checkpoint,
    ) -> PyResult<(&ArrayRef, usize)> {
        let Self {
            capsule,
            current,
            start,
            end,
            retained,
        } = self;
        if row < *start {
            if let Some(retained) = retained {
                // Numeric binary search takes at most pointer-width
                // steps and never scans labels or exported values.
                let after = retained.chunks.partition_point(|(start, _)| *start <= row);
                if let Some((begin, array)) = after
                    .checked_sub(1)
                    .and_then(|index| retained.chunks.get(index))
                    && row - *begin < array.len()
                {
                    *fast_path = None;
                    return Ok((array, row - *begin));
                }
            }
            return Err(invalid(py, "Arrow stream cannot replay an earlier chunk"));
        }
        while current.is_none() || row >= *end {
            crate::control::check(py, budget)?;
            let stream = StreamAbi::borrow(
                capsule
                    .as_mut()
                    .ok_or_else(|| invalid(py, "Arrow stream already released"))?,
                py,
            )?;
            let Some(next) = stream.get_next else {
                return Err(invalid(
                    py,
                    "Arrow stream no longer has a get_next callback",
                ));
            };
            let (exports, pulls, releases) = STREAM_COUNTS.get();
            STREAM_COUNTS.set((exports, pulls.wrapping_add(1), releases));
            let mut raw = FFI_ArrowArray::empty();
            // SAFETY: the stream is live and uniquely held by this
            // attached source, and raw is a guarded empty out-value.
            let status = unsafe { next(stream, &mut raw) };
            current_python_error(py)?;
            if status != 0 {
                return Err(stream.failure(py, "get_next", status));
            }
            crate::control::check(py, budget)?;
            if raw.is_released() {
                return Err(invalid(
                    py,
                    "Arrow stream ended before its declared row count",
                ));
            }
            let array = native::import(py, raw, field, budget)?;
            let next_end = end
                .checked_add(array.len())
                .ok_or_else(|| invalid(py, "Arrow stream length overflows usize"))?;
            let next_fast_path = if matches!(fast_path.as_deref(), Some(FastPath::Dictionary(_))) {
                None
            } else {
                native_fast_path(py, &array, shape, budget)?
                    .map(|views| crate::py_util::boxed(py, views))
                    .transpose()?
            };
            if let Some(retained) = retained
                && let Some(previous) = current.as_ref()
                && !previous.is_empty()
            {
                retained
                    .chunks
                    .try_reserve(1)
                    .map_err(|_| errors::memory_error(py))?;
                retained.chunks.push((*start, previous.clone()));
            }
            *start = *end;
            *end = next_end;
            *current = Some(array);
            // The last array owns its buffers independently of the stream.
            if matches!(shape, Shape::Vector { length } if *end >= length)
                || matches!(shape, Shape::Table { rows, .. } if *end >= rows)
            {
                Self::release_attached(py, capsule);
            }
            if let Some(FastPath::Dictionary(reader)) = fast_path.as_deref_mut() {
                reader.clear_chunk();
            } else {
                *fast_path = next_fast_path;
            }
        }
        let array = current
            .as_ref()
            .ok_or_else(|| invalid(py, "Arrow stream has no current chunk"))?;
        Ok((array, row - *start))
    }
}

impl<'py> PreparedSource<'py> for Prepared<'py> {
    fn suspend_source(self: Box<Self>) -> PyResult<Option<super::source::Suspended>> {
        let py = self.owner.py();
        Ok(Some(super::source::Suspended::Arrow(
            crate::py_util::boxed(py, self.suspend())?,
        )))
    }

    fn owner(&self) -> &Bound<'py, PyAny> {
        &self.owner
    }
    fn shape(&self) -> Shape {
        self.shape
    }
    fn prepare_field_names(&mut self, budget: &dyn Checkpoint) -> PyResult<bool> {
        let Shape::Table { columns, .. } = self.shape else {
            return Ok(false);
        };
        self.names.prepare_fields(0, columns, budget)?;
        Ok(true)
    }
    fn field_name(&self, column: usize) -> PyResult<Option<Bound<'py, PyAny>>> {
        self.names.field(0, column)
    }

    fn check_schema(&self, target: &mut dyn ProviderSink) -> PyResult<()> {
        consume_schema(self.owner.py(), self.field.data_type(), target)
    }

    fn drain_chunks(
        &mut self,
        sink: &mut dyn ProviderSink,
        budget: &dyn Checkpoint,
    ) -> PyResult<bool> {
        self.drain_vector(sink, budget, 1)
    }

    fn child<'a>(
        &'a mut self,
        index: usize,
        budget: &dyn Checkpoint,
    ) -> PyResult<super::source::Child<'a, 'py>> {
        let shape = match self.shape {
            Shape::Table { rows, columns } if index < rows => {
                return Ok(super::source::Child::Native(
                    super::source::Selected::table_row(self, index, columns),
                ));
            }
            Shape::Vector { length } if index < length => {
                let (array, local) = self.storage.current_array(
                    self.owner.py(),
                    index,
                    &self.field,
                    self.shape,
                    &mut self.fast_path,
                    budget,
                )?;
                projection::shape(&self.owner, array, local, budget)?
            }
            _ => {
                return Err(invalid(
                    self.owner.py(),
                    "Arrow child is outside its prepared shape",
                ));
            }
        };
        Ok(super::source::Child::Native(super::source::Selected::new(
            self, index, shape,
        )))
    }

    fn consume_child(
        &mut self,
        index: usize,
        row: usize,
        column: usize,
        target: &mut dyn ProviderSink,
        budget: &dyn Checkpoint,
    ) -> PyResult<()> {
        if matches!(self.shape, Shape::Table { .. }) {
            if column != 0 {
                return Err(invalid(
                    self.owner.py(),
                    "Arrow table row has only one positional axis",
                ));
            }
            return self.read_cell(index, row, target, budget);
        }
        let (array, local) = self.storage.current_array(
            self.owner.py(),
            index,
            &self.field,
            self.shape,
            &mut self.fast_path,
            budget,
        )?;
        if row == 0
            && column == 0
            && (self.fast_path.is_some()
                || projection::shape(&self.owner, array, local, budget)? == Shape::Scalar)
        {
            return self.read_cell(index, 0, target, budget);
        }
        projection::consume_child(
            Read {
                owner: &self.owner,
                offsets: &mut self.offsets,
                names: &mut self.names,
                node: 0,
            },
            array,
            local,
            row,
            column,
            target,
            budget,
        )
    }

    fn read_cell(
        &mut self,
        row: usize,
        column: usize,
        target: &mut dyn ProviderSink,
        budget: &dyn Checkpoint,
    ) -> PyResult<()> {
        let py = self.owner.py();
        target.checkpoint(py, 1)?;
        let (array, index) = self.storage.current_array(
            py,
            row,
            &self.field,
            self.shape,
            &mut self.fast_path,
            budget,
        )?;
        // The typed view validates its own column and row before writing.
        let reader = match self.fast_path.as_deref_mut() {
            Some(FastPath::Int64(reader)) => return reader.write(py, index, column, target),
            reader => reader,
        };
        let table = match self.shape {
            Shape::Table { columns, .. } if column < columns => true,
            Shape::Vector { .. } if column == 0 => false,
            _ => return Err(invalid(py, "Arrow cell is outside its prepared shape")),
        };
        if let Some(reader) = reader {
            let value = match reader {
                FastPath::Dictionary(reader) if reader.has_column(column) => {
                    let value = cell_array(py, array, table, column)?;
                    let Some(reference) = reader.reference(py, value, index, column)? else {
                        return target.scalar(py, ScalarRef::Null);
                    };
                    if target.referenced_text(py, &reference, budget)? {
                        return Ok(());
                    }
                    return consume_scalar(
                        py,
                        reference.values,
                        reference.index,
                        target,
                        budget,
                        &mut self.offsets,
                    );
                }
                FastPath::Dictionary(_) | FastPath::Int64(_) => None,
                FastPath::Float32(reader) => return reader.write(py, index, target),
                FastPath::Float64(reader) => return reader.write(py, index, target),
                FastPath::Decimal128(reader) => {
                    let Some(value) = reader.read(py, index, target)? else {
                        return target.scalar(py, ScalarRef::Null);
                    };
                    return target.scalar(py, Coefficient::from_i128(value).scalar(reader.scale));
                }
                FastPath::Decimal256(reader) => {
                    let Some(value) = reader.read(py, index, target)? else {
                        return target.scalar(py, ScalarRef::Null);
                    };
                    return write_decimal256(py, value, reader.scale, target);
                }
                FastPath::Boolean(reader) => Some(reader.read(py, index)?),
            };
            if let Some(value) = value {
                // Native buffer borrows end before target error/control work.
                return target.scalar(py, value);
            }
        }
        let value = cell_array(py, array, table, column)?;
        let node = if table && target.needs_field_names() && names::needed(value.data_type()) {
            self.names.child(0, names::Edge::Field(column), budget)?
        } else {
            0
        };
        consume_value(
            Read {
                owner: &self.owner,
                offsets: &mut self.offsets,
                names: &mut self.names,
                node,
            },
            value,
            index,
            target,
            budget,
        )
    }

    fn as_source(&mut self) -> &mut dyn PreparedSource<'py> {
        self
    }
}

impl Prepared<'_> {
    pub(crate) fn drain_vector(
        &mut self,
        sink: &mut dyn ProviderSink,
        budget: &dyn Checkpoint,
        work: usize,
    ) -> PyResult<bool> {
        let Shape::Vector { length } = self.shape else {
            return Ok(false);
        };
        if length < 32 || !native::chunk_dtype(self.field.data_type()) {
            return Ok(false);
        }
        let py = self.owner.py();
        let mut index = 0;
        while index < length {
            // Pulling a stream can invoke producer code. Frame that read at
            // its original position before consuming the captured chunk.
            sink.with_vector_item(py, index, &mut |sink| {
                for _ in 1..work {
                    sink.checkpoint(py, 1)?;
                }
                self.read_cell(index, 0, sink, budget)
            })?;
            let (array, local) = match &self.storage {
                Storage::Single(array) => (array, index),
                Storage::Stream(stream) => {
                    let array = stream
                        .current
                        .as_ref()
                        .ok_or_else(|| invalid(py, "Arrow stream has no current chunk"))?;
                    (array, index - stream.start)
                }
            };
            index += 1;
            let remaining = (length - index).min(array.len() - local - 1);
            // Generic reads enter both read_cell and consume_scalar. The
            // decision belongs to this physical chunk, including short chunks.
            let chunk_work = work + usize::from(self.fast_path.is_none());
            native::write_chunks(py, array, local + 1, index, remaining, sink, chunk_work)?;
            index += remaining;
        }
        Ok(true)
    }
}

fn consume_schema(
    py: Python<'_>,
    dtype: TypeView<'_>,
    target: &mut dyn ProviderSink,
) -> PyResult<()> {
    if binary_schema(dtype, &mut || target.checkpoint(py, 1))? {
        target.schema(py, Schema::Binary)?;
    }
    Ok(())
}
fn binary_schema(dtype: TypeView<'_>, check: &mut impl FnMut() -> PyResult<()>) -> PyResult<bool> {
    check()?;
    match dtype {
        TypeView::Scalar(
            DataType::Binary
            | DataType::LargeBinary
            | DataType::BinaryView
            | DataType::FixedSizeBinary(_),
        ) => Ok(true),
        TypeView::List(child)
        | TypeView::LargeList(child)
        | TypeView::FixedSizeList(child, _)
        | TypeView::Dictionary(_, child) => binary_schema(child.data_type(), check),
        TypeView::Struct(fields) => {
            for child in fields {
                if binary_schema(child.data_type(), check)? {
                    return Ok(true);
                }
            }
            Ok(false)
        }
        _ => Ok(false),
    }
}

/// Inspect an existing declared Arrow dtype, never an unused label array.
/// Reuse the same qualified public C Schema importer and admitted logical
/// kinds as actual arrays; targets still decide whether Binary is writable.
pub(super) fn declared_schema(
    map: crate::input::source::PrepareMap,
    provider: &ArrowProvider,
    dtype: &Bound<'_, PyAny>,
    budget: &dyn Checkpoint,
) -> PyResult<Option<Schema>> {
    let py = dtype.py();
    let types = provider
        .types(py, budget)?
        .ok_or_else(|| invalid(py, "declared Arrow dtype has no loaded provider"))?;
    let base = types.data_type.class.bind(py);
    let key = types.data_type.key.bind(py);
    if !native_arrow_class(base, key)?
        || !types.exported_class(base, key, true)?
        || !super::actual_instance(dtype, base)
    {
        return Err(invalid(
            py,
            "declared Arrow schema requires an actual DataType",
        ));
    }
    let actual = dtype.get_type();
    let Some(name) = ArrowTypes::native_name(&actual)? else {
        return Err(invalid(
            py,
            "unsupported declared Arrow dtype subclass or extension schema",
        ));
    };
    if !types.exported_class(&actual, &name, actual.is(base))? {
        return Err(invalid(
            py,
            "unsupported declared Arrow dtype subclass or extension schema",
        ));
    }
    let capsule = crate::control::callback(py, Some(budget), || {
        dtype.call_method0(c"__arrow_c_schema__")
    })?;
    // SAFETY: CPython checks the standard capsule name; the canonical provider
    // owns a live public C Schema. Moving it empties its release slot once.
    let schema = unsafe {
        let raw = pyo3::ffi::PyCapsule_GetPointer(capsule.as_ptr(), c"arrow_schema".as_ptr())
            .cast::<FFI_ArrowSchema>();
        if raw.is_null() {
            return Err(PyErr::fetch(py));
        }
        if (*raw).release().is_none() {
            return Err(invalid(py, "declared Arrow schema was already consumed"));
        }
        FFI_ArrowSchema::from_raw(raw)
    };
    let mut logical = names::Source::ArrowType(dtype.clone());
    let field =
        schema::import(py, &schema, &mut logical, budget).map_err(|error| map(py, error))?;
    validate_field(py, &field, 0, budget).map_err(|error| map(py, error))?;
    let binary = binary_schema(field.data_type(), &mut || crate::control::check(py, budget))?;
    Ok(binary.then_some(Schema::Binary))
}

fn consume_scalar<'py>(
    py: Python<'py>,
    array: &ArrayRef,
    index: usize,
    target: &mut (impl ProviderSink + ?Sized),
    budget: &dyn Checkpoint,
    offsets: &mut Option<Box<offset::Offsets<'py>>>,
) -> PyResult<()> {
    target.checkpoint(py, 1)?;
    if index >= array.len() {
        return Err(invalid(py, "Arrow child index is outside its array"));
    }
    if array.is_null(index) {
        return target.scalar(py, ScalarRef::Null);
    }
    macro_rules! native {
        ($kind:ty) => {
            array
                .as_any()
                .downcast_ref::<$kind>()
                .ok_or_else(|| invalid(py, "Arrow logical and physical array types differ"))?
                .value(index)
        };
    }
    if let ArrayRef::Timestamp { dtype, .. } = array {
        let TypeView::Timestamp(unit, zone) = dtype.view() else {
            return Err(invalid(py, "Arrow timestamp logical schema differs"));
        };
        let value = match unit {
            ArrowTimeUnit::Second => native!(TimestampSecondArray),
            ArrowTimeUnit::Millisecond => native!(TimestampMillisecondArray),
            ArrowTimeUnit::Microsecond => native!(TimestampMicrosecondArray),
            ArrowTimeUnit::Nanosecond => native!(TimestampNanosecondArray),
        };
        let fact = if let Some(zone) = zone {
            ScalarRef::UtcTicks {
                value,
                unit: time_unit(unit),
                multiplier: 1,
                offset_micros: if target.needs_local_offsets() {
                    if offsets.is_none() {
                        *offsets = Some(crate::py_util::boxed(py, offset::Offsets::default())?);
                    }
                    Some(
                        offsets
                            .as_mut()
                            .ok_or_else(|| invalid(py, "Arrow timezone source was not prepared"))?
                            .read(py, dtype, zone, value, unit, budget)?,
                    )
                } else {
                    None
                },
            }
        } else {
            ScalarRef::Ticks {
                value,
                unit: time_unit(unit),
                multiplier: 1,
                kind: TimeKind::DateTime,
            }
        };
        return target.scalar(py, fact);
    }
    match array
        .data_type()
        .scalar()
        .ok_or_else(|| invalid(py, "Arrow compound reached the scalar input boundary"))?
    {
        DataType::Null => target.scalar(py, ScalarRef::Null),
        DataType::Boolean => target.scalar(py, ScalarRef::Boolean(native!(BooleanArray))),
        DataType::Int8 => target.scalar(py, ScalarRef::Signed(i64::from(native!(Int8Array)))),
        DataType::Int16 => target.scalar(py, ScalarRef::Signed(i64::from(native!(Int16Array)))),
        DataType::Int32 => target.scalar(py, ScalarRef::Signed(i64::from(native!(Int32Array)))),
        DataType::Int64 => target.scalar(py, ScalarRef::Signed(native!(Int64Array))),
        DataType::UInt8 => target.scalar(py, ScalarRef::Unsigned(u64::from(native!(UInt8Array)))),
        DataType::UInt16 => target.scalar(py, ScalarRef::Unsigned(u64::from(native!(UInt16Array)))),
        DataType::UInt32 => target.scalar(py, ScalarRef::Unsigned(u64::from(native!(UInt32Array)))),
        DataType::UInt64 => target.scalar(py, ScalarRef::Unsigned(native!(UInt64Array))),
        DataType::Float32 => target.scalar(py, ScalarRef::Float(f64::from(native!(Float32Array)))),
        DataType::Float64 => target.scalar(py, ScalarRef::Float(native!(Float64Array))),
        DataType::Utf8
        | DataType::LargeUtf8
        | DataType::Utf8View
        | DataType::Binary
        | DataType::LargeBinary
        | DataType::BinaryView
        | DataType::FixedSizeBinary(_) => consume_bytes(py, array, index, target, budget),
        DataType::Date32 => target.scalar(py, ScalarRef::DateDays(i64::from(native!(Date32Array)))),
        DataType::Date64 => {
            let value = native!(Date64Array);
            if value % 86_400_000 != 0 {
                return Err(target.limit_error(
                    py,
                    crate::input::cell::InputLimit::NumericRange,
                    "Arrow date64 is not an integral day",
                ));
            }
            target.scalar(py, ScalarRef::DateDays(value / 86_400_000))
        }
        DataType::Duration(unit) => {
            let value = match unit {
                ArrowTimeUnit::Second => native!(DurationSecondArray),
                ArrowTimeUnit::Millisecond => native!(DurationMillisecondArray),
                ArrowTimeUnit::Microsecond => native!(DurationMicrosecondArray),
                ArrowTimeUnit::Nanosecond => native!(DurationNanosecondArray),
            };
            target.scalar(
                py,
                ScalarRef::Ticks {
                    value,
                    unit: time_unit(unit),
                    multiplier: 1,
                    kind: TimeKind::Duration,
                },
            )
        }
        DataType::Time32(unit) => {
            let value = match unit {
                ArrowTimeUnit::Second => i64::from(native!(Time32SecondArray)),
                ArrowTimeUnit::Millisecond => i64::from(native!(Time32MillisecondArray)),
                _ => return Err(invalid(py, "unsupported Arrow time32 unit")),
            };
            target.scalar(
                py,
                ScalarRef::ClockTicks {
                    value,
                    unit: time_unit(unit),
                    multiplier: 1,
                },
            )
        }
        DataType::Time64(unit) => {
            let value = match unit {
                ArrowTimeUnit::Microsecond => native!(Time64MicrosecondArray),
                ArrowTimeUnit::Nanosecond => native!(Time64NanosecondArray),
                _ => return Err(invalid(py, "unsupported Arrow time64 unit")),
            };
            target.scalar(
                py,
                ScalarRef::ClockTicks {
                    value,
                    unit: time_unit(unit),
                    multiplier: 1,
                },
            )
        }
        DataType::Decimal32(_, scale) => target.scalar(
            py,
            Coefficient::from_i128(i128::from(native!(Decimal32Array))).scalar(*scale),
        ),
        DataType::Decimal64(_, scale) => target.scalar(
            py,
            Coefficient::from_i128(i128::from(native!(Decimal64Array))).scalar(*scale),
        ),
        DataType::Decimal128(_, scale) => target.scalar(
            py,
            Coefficient::from_i128(native!(Decimal128Array)).scalar(*scale),
        ),
        DataType::Decimal256(_, scale) => {
            write_decimal256(py, native!(Decimal256Array), *scale, target)
        }
        _ => Err(invalid(
            py,
            "unsupported Arrow scalar at the shared input boundary",
        )),
    }
}

fn cell_array<'a>(
    py: Python<'_>,
    array: &'a ArrayRef,
    table: bool,
    column: usize,
) -> PyResult<&'a ArrayRef> {
    if table {
        let data = array
            .as_any()
            .downcast_ref::<StructArray>()
            .ok_or_else(|| invalid(py, "Arrow table did not produce a Struct array"))?;
        Ok(data.column(column))
    } else {
        Ok(array)
    }
}

/// An already resolved stable native text label. The Arrow owner remains
/// attached while the target formats the label or reuses its encoded bytes.
#[derive(Clone, Copy)]
pub(crate) struct TextReference<'a> {
    pub(crate) identity: Option<DictionaryId>,
    values: &'a ArrayRef,
    pub(crate) index: usize,
    pub(crate) channel: u8,
    pub(crate) scalar_label: bool,
}

impl TextReference<'_> {
    pub(crate) fn domain_len(&self) -> usize {
        self.values.len()
    }

    pub(crate) fn consume(
        &self,
        py: Python<'_>,
        target: &mut dyn ProviderSink,
        budget: &dyn Checkpoint,
    ) -> PyResult<()> {
        consume_scalar(py, self.values, self.index, target, budget, &mut None)
    }
}

/// Borrow only during native reading. No returned slice is retained across a
/// Python checkpoint; a live conforming producer must keep its exported buffers
/// allocated for the entire C array lifetime.
fn byte_slice<'a>(py: Python<'_>, array: &'a ArrayRef, index: usize) -> PyResult<&'a [u8]> {
    let view_array = match array {
        ArrayRef::Bytes(bytes) => {
            return bytes
                .value(index)
                .ok_or_else(|| invalid(py, "Arrow byte value offsets exceed its data buffer"));
        }
        ArrayRef::View(view) => view,
        _ => return Err(invalid(py, "Arrow byte storage physical type differs")),
    };
    let view = view_array
        .views()
        .get(index)
        .ok_or_else(|| invalid(py, "Arrow byte view index exceeds its view buffer"))?;
    validate_binary_view(std::slice::from_ref(view), view_array.data_buffers())
        .map_err(|error| errors::builtin_format::<PyTypeError>(py, format_args!("{error}")))?;
    let length = (*view as u32) as usize;
    if length <= 12 {
        // SAFETY: the mature single-view validator accepted this inline view;
        // the selected length is within its fixed 12-byte inline storage.
        return Ok(unsafe { arrow_array::BinaryViewArray::inline_value(view, length) });
    }
    let view = ByteView::from(*view);
    let start = view.offset as usize;
    let end = start
        .checked_add(length)
        .ok_or_else(|| invalid(py, "Arrow byte view length overflows usize"))?;
    view_array
        .data_buffers()
        .get(view.buffer_index as usize)
        .and_then(|buffer| buffer.get(start..end))
        .ok_or_else(|| invalid(py, "Arrow byte view exceeds its data buffer"))
}

fn utf8<'a>(py: Python<'_>, bytes: &'a [u8], start: usize) -> PyResult<&'a str> {
    std::str::from_utf8(bytes).map_err(|error| utf8_error(py, error, start))
}

fn utf8_error(py: Python<'_>, error: std::str::Utf8Error, start: usize) -> PyErr {
    errors::builtin_format::<pyo3::exceptions::PyValueError>(
        py,
        format_args!(
            "Arrow UTF-8 value is invalid at byte {}",
            start.saturating_add(error.valid_up_to())
        ),
    )
}

fn utf8_window_end(source: &[u8], mut end: usize) -> usize {
    for _ in 0..3 {
        if end == source.len() || source[end] & 0xc0 != 0x80 {
            break;
        }
        end += 1;
    }
    end
}

fn consume_bytes(
    py: Python<'_>,
    array: &ArrayRef,
    index: usize,
    target: &mut (impl ProviderSink + ?Sized),
    budget: &dyn Checkpoint,
) -> PyResult<()> {
    let text = matches!(
        array.data_type().scalar(),
        Some(DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View)
    );
    let (length, short) = {
        let source = byte_slice(py, array, index)?;
        let length = source.len();
        let short = if length <= crate::control::WORK_BYTES {
            Some(if text {
                std::str::from_utf8(source)
                    .map(|value| target.native_scalar(ScalarRef::Text(value)))
            } else {
                Ok(target.native_scalar(ScalarRef::Bytes(source)))
            })
        } else {
            None
        };
        (length, short)
    };
    if let Some(result) = short {
        result
            .map_err(|error| utf8_error(py, error, 0))?
            .map_err(|error| finish_byte_error(py, target, array, index, 0, error, budget))?;
        return crate::control::bytes(py, Some(budget), length);
    }
    if !text {
        target.binary_minimum(py, length)?;
    }
    // Allocate a bounded owned fragment before any callback. Only that scratch
    // reaches Python diagnostics; successful small values were never copied.
    let mut scratch = Vec::new();
    scratch
        .try_reserve(crate::control::WORK_BYTES + 3)
        .map_err(|_| errors::memory_error(py))?;
    crate::control::check(py, budget)?;
    if text {
        target
            .native_text_start(Some(length))
            .map_err(|_| target.finish_native_error(py))?;
    } else {
        target.bytes_start(py, length)?;
    }
    let mut start = 0;
    while start < length {
        crate::control::check(py, budget)?;
        let end = {
            let source = byte_slice(py, array, index)?;
            if source.len() != length {
                return Err(invalid(
                    py,
                    "Arrow byte value changed length during encoding",
                ));
            }
            let limit = (start + crate::control::WORK_BYTES).min(length);
            let end = if text {
                utf8_window_end(source, limit)
            } else {
                limit
            };
            scratch.clear();
            scratch.extend_from_slice(&source[start..end]);
            end
        };
        if text {
            if let Err(error) = target.native_text_fragment(utf8(py, &scratch, start)?) {
                return Err(finish_byte_error(
                    py, target, array, index, start, error, budget,
                ));
            }
        } else {
            target.bytes_fragment(py, &scratch)?;
        }
        start = end;
    }
    if text {
        target
            .native_text_end()
            .map_err(|_| target.finish_native_error(py))
    } else {
        target.bytes_end(py)
    }
}

#[cold]
fn finish_byte_error(
    py: Python<'_>,
    target: &mut (impl ProviderSink + ?Sized),
    array: &ArrayRef,
    index: usize,
    start: usize,
    error: NativeError,
    budget: &dyn Checkpoint,
) -> PyErr {
    match error {
        NativeError::Deferred => target.finish_native_error(py),
        NativeError::TextEncoding { offset } => {
            let owned = match reconstruct_utf8_source(py, array, index, budget) {
                Ok(owned) => owned,
                Err(error) => return error,
            };
            // SAFETY: Reconstruction validates disjoint, complete-character
            // fragments that cover the entire owned buffer.
            let text = unsafe { std::str::from_utf8_unchecked(&owned) };
            match super::unicode::from_utf8(py, text, budget) {
                Ok(source) => {
                    match super::unicode::char_position_at_byte(
                        py,
                        text,
                        start + offset,
                        Some(budget),
                    ) {
                        Ok(position) => target.finish_encoding_error(py, &source, position),
                        Err(error) => error,
                    }
                }
                Err(error) => error,
            }
        }
    }
}

/// Copy and validate the source in bounded fragments for encoding diagnostics.
fn reconstruct_utf8_source(
    py: Python<'_>,
    array: &ArrayRef,
    index: usize,
    budget: &dyn Checkpoint,
) -> PyResult<Vec<u8>> {
    let length = byte_slice(py, array, index)?.len();
    let mut owned = Vec::new();
    owned
        .try_reserve(length)
        .map_err(|_| errors::memory_error(py))?;
    let mut position = 0;
    while position < length {
        crate::control::check(py, budget)?;
        let end = {
            let source = byte_slice(py, array, index)?;
            if source.len() != length {
                None
            } else {
                let end =
                    utf8_window_end(source, (position + crate::control::WORK_BYTES).min(length));
                owned.extend_from_slice(&source[position..end]);
                Some(end)
            }
        }
        .ok_or_else(|| invalid(py, "Arrow value changed during encoding-error diagnosis"))?;
        // Validate each complete owned fragment after the external borrow
        // ends. Error creation/checkpoints never borrow producer bytes.
        utf8(py, &owned[position..end], position)?;
        position = end;
    }
    Ok(owned)
}

fn time_unit(unit: &ArrowTimeUnit) -> TimeUnit {
    match unit {
        ArrowTimeUnit::Second => TimeUnit::Second,
        ArrowTimeUnit::Millisecond => TimeUnit::Millisecond,
        ArrowTimeUnit::Microsecond => TimeUnit::Microsecond,
        ArrowTimeUnit::Nanosecond => TimeUnit::Nanosecond,
    }
}

pub(crate) struct Suspended {
    storage: Storage,
    field: Field,
    shape: Shape,
    owner: Py<PyAny>,
    names: names::Origin,
}

impl Prepared<'_> {
    pub(crate) fn suspend(self) -> Suspended {
        Suspended {
            storage: self.storage,
            field: self.field,
            shape: self.shape,
            owner: self.owner.unbind(),
            names: self.names.suspend(),
        }
    }
}

impl Suspended {
    pub(crate) fn resume(self, py: Python<'_>) -> Prepared<'_> {
        Prepared {
            storage: self.storage,
            field: self.field,
            shape: self.shape,
            owner: self.owner.into_bound(py),
            names: self.names.resume(py, self.shape),
            offsets: None,
            fast_path: None,
        }
    }

    pub(crate) fn traverse(
        &self,
        visit: &pyo3::class::PyVisit<'_>,
    ) -> Result<(), pyo3::class::PyTraverseError> {
        visit.call(&self.owner)?;
        if let Storage::Stream(stream) = &self.storage {
            visit.call(&stream.capsule)?;
        }
        self.names.traverse(visit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn fast_path_defers_mismatched_physical_values_including_nulls() {
        Python::initialize();
        Python::attach(|py| {
            let budget = crate::control::Control::unlimited();
            for dtype in [
                DataType::Int64,
                DataType::Float32,
                DataType::Float64,
                DataType::Boolean,
                DataType::Decimal128(38, 2),
                DataType::Decimal256(76, -2),
            ] {
                // This internal pair deliberately violates the importer's normal
                // invariant without forging pointers or a foreign C export.
                let array = ArrayRef::Timestamp {
                    dtype: Arc::new(schema::Type::Scalar(dtype)),
                    values: Arc::new(Int8Array::from_iter((0..32).map(|i| (i != 0).then_some(1)))),
                };
                assert!(array.is_null(0));
                assert!(!array.is_null(1));
                assert!(
                    native_fast_path(py, &array, Shape::Vector { length: 32 }, &budget)
                        .unwrap()
                        .is_none()
                );
            }
        });
    }
}
