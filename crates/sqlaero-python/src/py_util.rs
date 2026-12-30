//! Shared fallible CPython object construction and bounded diagnostics.

use crate::control::{Checkpoint, checkpoint};
use crate::errors;
pub(crate) use crate::preview::binary_diagnostic;
use num_bigint::{BigInt, Sign};
use pyo3::exceptions::{PyOverflowError, PyTypeError};
use pyo3::prelude::*;
use pyo3::types::{
    PyBool, PyBytes, PyDict, PyFloat, PyFloatMethods, PyInt, PyList, PyString, PyTuple, PyType,
};
use std::sync::OnceLock;

/// Match the real exception type without consulting __class__ or metaclass hooks.
pub(crate) fn matches_exception(value: &Bound<'_, PyAny>, base: &Bound<'_, PyType>) -> bool {
    let typ = value.get_type();
    let mro = pyo3::sync::critical_section::with_critical_section(typ.as_any(), || typ.mro());
    mro.iter().any(|ancestor| ancestor.is(base))
}

/// Inspect the type hierarchy without binding descriptors or calling __fspath__.
pub(crate) fn check_path_capable(value: &Bound<'_, PyAny>) -> PyResult<bool> {
    let typ = value.get_type();
    let mro = pyo3::sync::critical_section::with_critical_section(typ.as_any(), || typ.mro());
    for base in mro.iter() {
        if errors::declares_attribute(base.cast::<PyType>()?, "__fspath__")? {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Check the native index slot without invoking a user-defined __index__.
pub(crate) fn check_index_capable(value: &Bound<'_, PyAny>) -> bool {
    // SAFETY: the attached owner stays live while CPython inspects its type slot.
    !value.is_instance_of::<PyBool>() && unsafe { pyo3::ffi::PyIndex_Check(value.as_ptr()) != 0 }
}

pub(crate) fn slice_indices_no_bool(
    slice: &Bound<'_, pyo3::types::PySlice>,
    length: isize,
) -> PyResult<pyo3::types::PySliceIndices> {
    for name in [c"start", c"stop", c"step"] {
        if errors::attribute(slice.as_any(), name)?.is_instance_of::<PyBool>() {
            return Err(errors::builtin_message::<PyTypeError>(
                slice.py(),
                "Columns slice endpoints cannot be bool",
            ));
        }
    }
    slice.indices(length)
}

/// Reject serialization without interpreting the caller's protocol object.
pub(crate) fn no_pickle(py: Python<'_>, message: &'static str) -> PyResult<()> {
    Err(errors::builtin_message::<PyTypeError>(py, message))
}

/// Resolve a cold PyClass without entering PyO3's infallible type_object_raw.
/// PyO3 wraps a failed type allocation in a RuntimeError with the original cause.
pub(crate) fn class_type<T: pyo3::PyClass>(
    py: Python<'_>,
) -> PyResult<&Bound<'_, pyo3::types::PyType>> {
    T::lazy_type_object().get_or_try_init(py).map_err(|error| {
        if error.is_instance_of::<pyo3::exceptions::PyRuntimeError>(py)
            && let Some(cause) = error.cause(py)
            && cause.is_instance_of::<pyo3::exceptions::PyMemoryError>(py)
        {
            return cause;
        }
        error
    })
}

/// Resolve the type fallibly before PyO3 enters its allocation path.
pub(crate) fn bound_new<T>(py: Python<'_>, value: T) -> PyResult<Bound<'_, T>>
where
    T: pyo3::PyClass + Into<pyo3::PyClassInitializer<T>>,
{
    class_type::<T>(py)?;
    Bound::new(py, value)
}

/// Create an owned reference after fallible type initialization.
pub(crate) fn py_new<T>(py: Python<'_>, value: T) -> PyResult<Py<T>>
where
    T: pyo3::PyClass + Into<pyo3::PyClassInitializer<T>>,
{
    bound_new(py, value).map(Bound::unbind)
}

/// Read type flags without Python attribute lookup or integer allocation.
pub(crate) fn type_flags(typ: &Bound<'_, PyType>) -> std::ffi::c_ulong {
    // SAFETY: The bound reference keeps the type alive on this attached thread.
    unsafe { pyo3::ffi::PyType_GetFlags(typ.as_type_ptr()) }
}

pub(crate) fn is_immutable_type(typ: &Bound<'_, PyType>) -> bool {
    type_flags(typ) & pyo3::ffi::Py_TPFLAGS_IMMUTABLETYPE != 0
}

pub(crate) fn is_static_immutable_type(typ: &Bound<'_, PyType>) -> bool {
    let flags = type_flags(typ);
    flags & pyo3::ffi::Py_TPFLAGS_HEAPTYPE == 0 && flags & pyo3::ffi::Py_TPFLAGS_IMMUTABLETYPE != 0
}

/// Reserve space for a known element count and report allocation failure to Python.
pub(crate) fn vec_exact<T>(py: Python<'_>, capacity: usize) -> PyResult<Vec<T>> {
    let mut values = Vec::new();
    values
        .try_reserve_exact(capacity)
        .map_err(|_| errors::memory_error(py))?;
    Ok(values)
}

/// Copy boundary text without an infallible heap allocation.
pub(crate) fn copy_str(py: Python<'_>, value: &str) -> PyResult<String> {
    try_copy_str(value).map_err(|()| errors::memory_error(py))
}

/// Copy text without touching Python, including on allocation failure.
pub(crate) fn try_copy_str(value: &str) -> Result<String, ()> {
    let mut result = String::new();
    result.try_reserve_exact(value.len()).map_err(|_| ())?;
    result.push_str(value);
    Ok(result)
}

/// Run fallible work outside the publication lock, then reuse the first winner.
#[expect(
    clippy::disallowed_methods,
    reason = "Only publish the completed value under the lock."
)]
pub(crate) fn once_try_init<T>(
    cell: &OnceLock<T>,
    make: impl FnOnce() -> PyResult<T>,
) -> PyResult<&T> {
    if let Some(value) = cell.get() {
        return Ok(value);
    }
    let value = make()?;
    Ok(cell.get_or_init(|| value))
}

/// Materialize an exact code with fallible CPython constructors at every size.
pub(crate) fn int_bigint<'py>(py: Python<'py>, value: &BigInt) -> PyResult<Bound<'py, PyInt>> {
    if let Ok(value) = i64::try_from(value) {
        return int_i64(py, value);
    }
    if let Ok(value) = u64::try_from(value) {
        return int_u64(py, value);
    }
    if let Ok(value) = u128::try_from(value) {
        return int_u128(py, value);
    }
    int_from_magnitude(py, value.sign() == Sign::Minus, value.iter_u32_digits())
}

/// Publish a small final list while preserving the original allocation error.
/// The private list cannot escape before all owned items have been installed.
pub(crate) fn list<'py, const N: usize>(
    py: Python<'py>,
    items: [Bound<'py, PyAny>; N],
) -> PyResult<Bound<'py, PyList>> {
    // SAFETY: The empty constructor returns a new exact list or NULL with an
    // exception. Growing a fully initialized list via append avoids deallocating
    // an uninitialized item array on allocation failure in free-threaded CPython.
    let result = unsafe {
        Bound::<PyAny>::from_owned_ptr_or_err(py, pyo3::ffi::PyList_New(0))?
            .cast_into_unchecked::<PyList>()
    };
    for item in items {
        result.append(item)?;
    }
    Ok(result)
}

/// Construct a final tuple from already decoded stack values. Array iteration
/// only transfers owned references, so no callback can see unfinished slots.
pub(crate) fn tuple_from_ready<'py, const N: usize>(
    py: Python<'py>,
    values: [Bound<'py, PyAny>; N],
) -> PyResult<Bound<'py, PyTuple>> {
    let length = isize::try_from(N).map_err(|_| {
        errors::builtin_message::<PyOverflowError>(py, "tuple length exceeds Py_ssize_t")
    })?;
    // SAFETY: the attached constructor returns a new exact tuple or its original
    // error. The array already owns every final value; filling only moves those
    // references into distinct in-bounds slots. There is no callback, allocation,
    // detach or blocking operation after allocation and before all slots are
    // valid. In free-threaded CPython, GC heap inspection stops attached threads
    // at safepoints; it cannot discover this private tuple inside that interval.
    unsafe {
        let tuple = Bound::<PyAny>::from_owned_ptr_or_err(py, pyo3::ffi::PyTuple_New(length))?
            .cast_into_unchecked::<PyTuple>();
        for (index, value) in values.into_iter().enumerate() {
            pyo3::ffi::PyTuple_SET_ITEM(tuple.as_ptr(), index as isize, value.into_ptr());
        }
        Ok(tuple)
    }
}

/// Transfer an existing buffer of final owned values into a fallible tuple.
/// No element conversion or reference cloning runs while its slots are empty.
pub(crate) fn tuple_from_ready_vec<'py>(
    py: Python<'py>,
    mut values: Vec<Py<PyAny>>,
) -> PyResult<Bound<'py, PyTuple>> {
    tuple_from_ready_vec_reuse(py, &mut values)
}

/// Transfer ready values and retain only the empty capacity on success.
/// If allocation fails, the caller still owns all values in their original order.
pub(crate) fn tuple_from_ready_vec_reuse<'py>(
    py: Python<'py>,
    values: &mut Vec<Py<PyAny>>,
) -> PyResult<Bound<'py, PyTuple>> {
    let length = isize::try_from(values.len()).map_err(|_| {
        errors::builtin_message::<PyOverflowError>(py, "tuple length exceeds Py_ssize_t")
    })?;
    // SAFETY: the attached constructor returns an owned exact tuple or its
    // original error. Draining the complete Vec and into_ptr only transfer existing owned
    // references into distinct in-bounds slots. No callback, allocation, detach
    // or blocking operation can expose unfinished slots to another thread or GC.
    unsafe {
        let tuple = Bound::<PyAny>::from_owned_ptr_or_err(py, pyo3::ffi::PyTuple_New(length))?
            .cast_into_unchecked::<PyTuple>();
        for (index, value) in values.drain(..).enumerate() {
            pyo3::ffi::PyTuple_SET_ITEM(tuple.as_ptr(), index as isize, value.into_ptr());
        }
        Ok(tuple)
    }
}

/// Fill one final tuple without exposing its unfinished slots to Python GC.
/// The iterator may decode values or check signals. Keep the tuple untracked
/// until all slots are valid; already completed children remain normal values.
/// The sole owned reference also cleans up initialized slots on any exception.
/// Allocation through immediate untracking stays attached without callbacks,
/// detach or blocking operations. Free-threaded GC cannot inspect an attached
/// thread's private heap until it reaches a safepoint. Once untracked, this
/// private tuple stays invisible to GC while decoding or signal handlers run.
pub(crate) fn tuple_from_values<'py>(
    py: Python<'py>,
    mut values: impl ExactSizeIterator<Item = PyResult<Bound<'py, PyAny>>>,
) -> PyResult<Bound<'py, PyTuple>> {
    let length = isize::try_from(values.len()).map_err(|_| {
        errors::builtin_message::<PyOverflowError>(py, "tuple length exceeds Py_ssize_t")
    })?;
    // SAFETY: attached CPython returns an owned exact tuple or NULL with its
    // original allocation error. The only owner is local, and no callback,
    // detach, blocking operation or safepoint intervenes before untracking.
    // CPython's free-threaded GC inspections stop the world, and object
    // enumeration excludes untracked values. The empty tuple is shared and
    // must not be re-tracked.
    let tuple = unsafe {
        let tuple = Bound::<PyAny>::from_owned_ptr_or_err(py, pyo3::ffi::PyTuple_New(length))?
            .cast_into_unchecked::<PyTuple>();
        if length != 0 {
            pyo3::ffi::PyObject_GC_UnTrack(tuple.as_ptr().cast());
        }
        tuple
    };
    for index in 0..length {
        let value = values
            .next()
            .ok_or_else(|| errors::internal_state(py, "native tuple iterator ended early"))??;
        // SAFETY: this private tuple has one owner, is hidden from GC, and
        // index is within its allocated length. Each new slot steals exactly
        // one owned final value; no initialized slot is overwritten.
        unsafe { pyo3::ffi::PyTuple_SET_ITEM(tuple.as_ptr(), index, value.into_ptr()) };
    }
    if let Some(extra) = values.next() {
        extra?;
        return Err(errors::internal_state(
            py,
            "native tuple iterator exceeded its declared length",
        ));
    }
    if length != 0 {
        // SAFETY: every slot is initialized and the tuple is still untracked.
        // It may now safely become visible to ordinary GC and user callbacks.
        unsafe { pyo3::ffi::PyObject_GC_Track(tuple.as_ptr().cast()) };
    }
    Ok(tuple)
}

/// Copy a final independent bytes value with normal Python MemoryError behavior.
pub(crate) fn bytes<'py>(py: Python<'py>, data: &[u8]) -> PyResult<Bound<'py, PyAny>> {
    // SAFETY: this initialized Rust slice remains alive for the copying C call;
    // its object-backed length fits Py_ssize_t, and Python is attached.
    unsafe {
        Bound::from_owned_ptr_or_err(
            py,
            pyo3::ffi::PyBytes_FromStringAndSize(data.as_ptr().cast(), data.len() as isize),
        )
    }
}

/// Publish final bytes with bounded copies and the current call's control view.
/// The new Python object remains private until every byte is initialized.
pub(crate) fn bytes_bounded<'py>(
    py: Python<'py>,
    data: &[u8],
    budget: Option<&dyn Checkpoint>,
) -> PyResult<Bound<'py, PyAny>> {
    const WINDOW: usize = 256 * 1024;
    checkpoint(py, budget)?;
    if data.len() <= WINDOW {
        let value = bytes(py, data)?;
        checkpoint(py, budget)?;
        return Ok(value);
    }
    let length = isize::try_from(data.len()).map_err(|_| errors::memory_error(py))?;
    // SAFETY: the public constructor accepts NULL data to allocate a fresh,
    // unique bytes object of this checked length. The owner never escapes
    // before initialization, and deallocation does not inspect payload bytes.
    let value = unsafe {
        Bound::<PyAny>::from_owned_ptr_or_err(
            py,
            pyo3::ffi::PyBytes_FromStringAndSize(std::ptr::null(), length),
        )?
    };
    // SAFETY: this exact, freshly allocated bytes object has no other owner.
    // The public API exposes its buffer for initialization in precisely this
    // constructor case. No Rust shared reference to that buffer exists yet.
    let target = unsafe { pyo3::ffi::PyBytes_AsString(value.as_ptr()).cast::<u8>() };
    if target.is_null() {
        return Err(PyErr::fetch(py));
    }
    for (index, source) in data.chunks(WINDOW).enumerate() {
        checkpoint(py, budget)?;
        // SAFETY: every range lies inside the measured bytes allocation;
        // source is a disjoint live Rust slice. Its immutable owner and the
        // private Python bytes owner remain live across signal checkpoints.
        // No partially initialized bytes object is published to Python code.
        unsafe {
            std::ptr::copy_nonoverlapping(
                source.as_ptr(),
                target.add(index * WINDOW),
                source.len(),
            );
        }
    }
    checkpoint(py, budget)?;
    Ok(value)
}
pub(crate) fn codepoints<'py>(py: Python<'py>, data: &[u32]) -> PyResult<Bound<'py, PyString>> {
    // SAFETY: every u32 is a Unicode code point (surrogates are intentional
    // only under surrogateescape). CPython copies the initialized slice and
    // returns a new exact str or NULL with its original error.
    unsafe {
        Ok(Bound::<PyAny>::from_owned_ptr_or_err(
            py,
            pyo3::ffi::PyUnicode_FromKindAndData(
                pyo3::ffi::PyUnicode_4BYTE_KIND as i32,
                data.as_ptr().cast(),
                data.len() as isize,
            ),
        )?
        .cast_into_unchecked())
    }
}

/// Allocate one boundary-owned strategy fallibly, using the same global
/// allocation/layout that Box will later release. No upstream storage is read.
pub(crate) fn boxed<T>(py: Python<'_>, value: T) -> PyResult<Box<T>> {
    try_boxed(value).map_err(|()| errors::memory_error(py))
}

/// Allocate on a detached worker without constructing a Python exception.
pub(crate) fn try_boxed<T>(value: T) -> Result<Box<T>, ()> {
    let layout = std::alloc::Layout::new::<T>();
    let pointer = if layout.size() == 0 {
        std::ptr::NonNull::<T>::dangling()
    } else {
        // SAFETY: Layout::new is valid for T; alloc returns suitably aligned
        // storage or NULL. NULL is checked before any write or ownership move.
        let raw = unsafe { std::alloc::alloc(layout) }.cast::<T>();
        std::ptr::NonNull::new(raw).ok_or(())?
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
pub(crate) fn python_index<'py>(py: Python<'py>, index: usize) -> PyResult<Bound<'py, PyAny>> {
    int_usize(py, index).map(Bound::into_any)
}

#[inline]
pub(crate) fn int_i64(py: Python<'_>, value: i64) -> PyResult<Bound<'_, PyInt>> {
    // SAFETY: the attached constructor returns a new exact int or NULL with
    // its original error. Its C argument accepts the entire i64 domain.
    unsafe {
        Ok(
            Bound::<PyAny>::from_owned_ptr_or_err(py, pyo3::ffi::PyLong_FromLongLong(value))?
                .cast_into_unchecked(),
        )
    }
}

#[inline]
pub(crate) fn int_u64(py: Python<'_>, value: u64) -> PyResult<Bound<'_, PyInt>> {
    // SAFETY: the attached constructor returns a new exact int or NULL with
    // its original error. Its C argument accepts the entire u64 domain.
    unsafe {
        Ok(Bound::<PyAny>::from_owned_ptr_or_err(
            py,
            pyo3::ffi::PyLong_FromUnsignedLongLong(value),
        )?
        .cast_into_unchecked())
    }
}

#[inline]
pub(crate) fn int_usize(py: Python<'_>, value: usize) -> PyResult<Bound<'_, PyInt>> {
    // SAFETY: the attached constructor receives a size_t and returns a new
    // exact int or NULL with its original error.
    unsafe {
        Ok(
            Bound::<PyAny>::from_owned_ptr_or_err(py, pyo3::ffi::PyLong_FromSize_t(value))?
                .cast_into_unchecked(),
        )
    }
}

#[inline]
pub(crate) fn int_isize(py: Python<'_>, value: isize) -> PyResult<Bound<'_, PyInt>> {
    // SAFETY: the attached constructor receives a Py_ssize_t and returns a new
    // exact int or NULL with its original error.
    unsafe {
        Ok(
            Bound::<PyAny>::from_owned_ptr_or_err(py, pyo3::ffi::PyLong_FromSsize_t(value))?
                .cast_into_unchecked(),
        )
    }
}

#[inline]
pub(crate) fn int_u128(py: Python<'_>, value: u128) -> PyResult<Bound<'_, PyInt>> {
    if let Ok(value) = u64::try_from(value) {
        return int_u64(py, value);
    }
    // The extra zero byte keeps values with bit 127 set positive.
    let mut bytes = [0; 17];
    bytes[..16].copy_from_slice(&value.to_le_bytes());
    int_signed_le_bytes(py, &bytes)
}

/// Canonical native code. Only magnitudes outside i128 use owned digits.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SignedInteger {
    Small(i128),
    Large { negative: bool, digits: Vec<u32> },
}

impl SignedInteger {
    pub(crate) fn from_python(value: &Bound<'_, PyAny>) -> PyResult<Self> {
        read_signed_integer(value)
    }

    pub(crate) fn to_python<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyInt>> {
        match self {
            Self::Small(value) => {
                if let Ok(value) = i64::try_from(*value) {
                    int_i64(py, value)
                } else if let Ok(value) = u128::try_from(*value) {
                    int_u128(py, value)
                } else {
                    int_signed_le_bytes(py, &value.to_le_bytes())
                }
            }
            Self::Large { negative, digits } => {
                int_from_magnitude(py, *negative, digits.iter().copied())
            }
        }
    }

    pub(crate) fn try_clone(&self, py: Python<'_>) -> PyResult<Self> {
        match self {
            Self::Small(value) => Ok(Self::Small(*value)),
            Self::Large { negative, digits } => {
                let mut copy = vec_exact(py, digits.len())?;
                copy.extend_from_slice(digits);
                Ok(Self::Large {
                    negative: *negative,
                    digits: copy,
                })
            }
        }
    }

    pub(crate) fn magnitude_bytes(&self) -> usize {
        match self {
            Self::Small(value) => (128 - value.unsigned_abs().leading_zeros()).div_ceil(8) as usize,
            Self::Large { digits, .. } => {
                digits.len() * size_of::<u32>()
                    - digits
                        .last()
                        .map_or(0, |word| word.leading_zeros() as usize / 8)
            }
        }
    }
}

/// Borrow the immutable base bytes without invoking __bytes__ or __len__.
pub(crate) fn bytes_native<'a>(value: &'a Bound<'_, PyAny>) -> PyResult<&'a [u8]> {
    Ok(value.cast::<PyBytes>()?.as_bytes())
}

/// Read the stored double without invoking __float__.
pub(crate) fn float_native(value: &Bound<'_, PyAny>) -> PyResult<f64> {
    Ok(value.cast::<PyFloat>()?.value())
}

unsafe extern "C" {
    fn sqlaero_long_as_i64(source: *mut pyo3::ffi::PyObject, overflow: *mut i32) -> i64;
}

#[inline]
pub(crate) fn as_i64_with_overflow(source: &Bound<'_, PyInt>, overflow: &mut i32) -> i64 {
    // SAFETY: source is a verified int or subclass whose owner stays live
    // while Python is attached. The shim reads its base value and writes
    // overflow with the same contract as PyLong_AsLongLongAndOverflow.
    unsafe { sqlaero_long_as_i64(source.as_ptr(), overflow) }
}

/// Accept real integer storage, including subclasses, but never booleans.
pub(crate) fn integer_native<'a, 'py>(
    value: &'a Bound<'py, PyAny>,
) -> PyResult<&'a Bound<'py, PyInt>> {
    if !value.is_instance_of::<PyBool>()
        && let Ok(integer) = value.cast::<PyInt>()
    {
        return Ok(integer);
    }
    Err(errors::builtin_message::<PyTypeError>(
        value.py(),
        "integer value must be an int, not bool",
    ))
}

/// Invoke the immutable base descriptor without consulting subclass attributes.
pub(crate) fn int_bit_length_native(value: &Bound<'_, PyAny>) -> PyResult<usize> {
    let integer = integer_native(value)?;
    let descriptor = errors::attribute(value.py().get_type::<PyInt>().as_any(), c"bit_length")?;
    descriptor.call1((integer,))?.extract()
}

/// Return the compact value and signed overflow direction without comparisons.
pub(crate) fn int_with_overflow(value: &Bound<'_, PyAny>) -> PyResult<(i64, i32)> {
    let value = integer_native(value)?;
    let mut overflow = 0;
    let signed = as_i64_with_overflow(value, &mut overflow);
    if signed == -1
        && let Some(error) = PyErr::take(value.py())
    {
        return Err(error);
    }
    Ok((signed, overflow))
}

fn read_signed_integer(value: &Bound<'_, PyAny>) -> PyResult<SignedInteger> {
    let py = value.py();
    let (signed, overflow) = int_with_overflow(value)?;
    if overflow == 0 {
        return Ok(SignedInteger::Small(i128::from(signed)));
    }

    // Attempt an entire i128 on the stack. If truncated, CPython returns
    // the required byte count and the local partial value is discarded.
    let flags = pyo3::ffi::Py_ASNATIVEBYTES_LITTLE_ENDIAN;
    let mut stack = [0u8; 16];
    // SAFETY: the initialized stack buffer is writable for its full length.
    // Python copies the live int and the requested flags forbid __index__.
    let required = unsafe {
        pyo3::ffi::PyLong_AsNativeBytes(
            value.as_ptr(),
            stack.as_mut_ptr().cast(),
            stack.len() as isize,
            flags,
        )
    };
    if required < 0 {
        return Err(PyErr::fetch(py));
    }
    if required as usize <= stack.len() {
        return Ok(SignedInteger::Small(i128::from_le_bytes(stack)));
    }
    let words = (required as usize).div_ceil(size_of::<u32>());
    let mut digits = vec_exact::<u32>(py, words)?;
    let capacity = words * size_of::<u32>();
    // SAFETY: the checked reservation proves the writable byte range fits
    // the Vec and Py_ssize_t. Only a successful, non-truncated call gives
    // ownership of the entire initialized range, including sign padding.
    unsafe {
        let written = pyo3::ffi::PyLong_AsNativeBytes(
            value.as_ptr(),
            digits.as_mut_ptr().cast(),
            capacity as isize,
            flags,
        );
        if written < 0 {
            return Err(PyErr::fetch(py));
        }
        if written as usize > capacity {
            return Err(errors::internal_state(
                py,
                "native integer buffer was too short",
            ));
        }
        digits.set_len(words);
    }
    Ok(signed_integer_from_vec(digits))
}

/// Normalize signed little-endian bytes in their existing allocation.
fn signed_magnitude(words: &mut [u32]) -> (bool, usize) {
    let negative = words
        .last()
        .is_some_and(|word| u32::from_le(*word) >> 31 != 0);
    let mut carry = negative;
    for word in words.iter_mut() {
        *word = u32::from_le(*word);
        if negative {
            (*word, carry) = (!*word).overflowing_add(u32::from(carry));
        }
    }
    let length = words
        .iter()
        .rposition(|word| *word != 0)
        .map_or(0, |index| index + 1);
    (negative, length)
}

fn small_integer(negative: bool, digits: &[u32]) -> Option<SignedInteger> {
    if digits.len() > 4 {
        return None;
    }
    let magnitude = digits
        .iter()
        .rev()
        .fold(0u128, |value, digit| (value << 32) | u128::from(*digit));
    let signed = if negative {
        if magnitude > i128::MIN.unsigned_abs() {
            return None;
        }
        (magnitude as i128).wrapping_neg()
    } else {
        i128::try_from(magnitude).ok()?
    };
    Some(SignedInteger::Small(signed))
}

fn signed_integer_from_vec(mut digits: Vec<u32>) -> SignedInteger {
    let (negative, length) = signed_magnitude(&mut digits);
    digits.truncate(length);
    small_integer(negative, &digits).unwrap_or(SignedInteger::Large { negative, digits })
}

/// Materialize a large code directly from its little-endian magnitude.
pub(crate) fn int_from_magnitude(
    py: Python<'_>,
    negative: bool,
    digits: impl ExactSizeIterator<Item = u32>,
) -> PyResult<Bound<'_, PyInt>> {
    let capacity = digits
        .len()
        .checked_mul(size_of::<u32>())
        .and_then(|length| length.checked_add(1))
        .ok_or_else(|| errors::memory_error(py))?;
    let mut bytes = vec_exact(py, capacity)?;
    for digit in digits {
        bytes.extend_from_slice(&digit.to_le_bytes());
    }
    bytes.push(0);
    if negative {
        let mut carry = true;
        for byte in &mut bytes {
            (*byte, carry) = (!*byte).overflowing_add(u8::from(carry));
        }
    }
    int_signed_le_bytes(py, &bytes)
}

#[inline]
pub(crate) fn int_signed_le_bytes<'py>(
    py: Python<'py>,
    bytes: &[u8],
) -> PyResult<Bound<'py, PyInt>> {
    // SAFETY: the attached constructors read the live byte slice as signed
    // little-endian two's complement. Both return a new exact int or NULL
    // with their original error.
    unsafe {
        let pointer = pyo3::ffi::PyLong_FromNativeBytes(
            bytes.as_ptr().cast(),
            bytes.len(),
            pyo3::ffi::Py_ASNATIVEBYTES_LITTLE_ENDIAN,
        );
        Ok(Bound::<PyAny>::from_owned_ptr_or_err(py, pointer)?.cast_into_unchecked())
    }
}

#[inline]
pub(crate) fn float_f64(py: Python<'_>, value: f64) -> PyResult<Bound<'_, PyFloat>> {
    // SAFETY: the attached constructor returns a new exact float or NULL
    // with its original error. f64 matches the C double parameter.
    unsafe {
        Ok(
            Bound::<PyAny>::from_owned_ptr_or_err(py, pyo3::ffi::PyFloat_FromDouble(value))?
                .cast_into_unchecked(),
        )
    }
}

#[inline]
pub(crate) fn bool_obj(py: Python<'_>, value: bool) -> PyResult<Bound<'_, PyBool>> {
    // SAFETY: the attached constructor returns a new reference to the exact
    // bool singleton selected by the C long argument.
    unsafe {
        Ok(
            Bound::<PyAny>::from_owned_ptr_or_err(py, pyo3::ffi::PyBool_FromLong(value.into()))?
                .cast_into_unchecked(),
        )
    }
}

#[inline]
pub(crate) fn dict_new(py: Python<'_>) -> PyResult<Bound<'_, PyDict>> {
    // SAFETY: the attached constructor returns a new exact dict or NULL with
    // its original error.
    unsafe {
        Ok(
            Bound::<PyAny>::from_owned_ptr_or_err(py, pyo3::ffi::PyDict_New())?
                .cast_into_unchecked(),
        )
    }
}

#[inline]
pub(crate) fn dict_proxy<'py>(
    py: Python<'py>,
    dict: &Bound<'py, PyDict>,
) -> PyResult<Bound<'py, PyAny>> {
    // SAFETY: the attached dict stays alive through construction. The proxy
    // retains its own reference, or CPython returns NULL with an exception.
    unsafe { Bound::from_owned_ptr_or_err(py, pyo3::ffi::PyDictProxy_New(dict.as_ptr())) }
}

#[inline]
pub(crate) fn number_index<'py>(value: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyInt>> {
    // SAFETY: the bound input remains alive across __index__. CPython returns
    // a new exact int reference or NULL with the original exception.
    unsafe {
        Ok(Bound::<PyAny>::from_owned_ptr_or_err(
            value.py(),
            pyo3::ffi::PyNumber_Index(value.as_ptr()),
        )?
        .cast_into_unchecked::<PyInt>())
    }
}

pub(crate) enum DirectUnicode {
    Utf8,
    Ascii,
    Latin1,
}

#[inline]
pub(crate) fn decode_unicode<'py>(
    py: Python<'py>,
    data: &[u8],
    encoding: DirectUnicode,
    errors: &std::ffi::CStr,
) -> PyResult<Bound<'py, PyString>> {
    let length = isize::try_from(data.len()).map_err(|_| errors::memory_error(py))?;
    let bytes = data.as_ptr().cast();
    let handler = errors.as_ptr();
    // SAFETY: the initialized slice and NUL-terminated handler remain live
    // through decoding. Each decoder returns a new Unicode reference or
    // NULL with an exception set while the thread is attached.
    unsafe {
        let pointer = match encoding {
            DirectUnicode::Utf8 => pyo3::ffi::PyUnicode_DecodeUTF8(bytes, length, handler),
            DirectUnicode::Ascii => pyo3::ffi::PyUnicode_DecodeASCII(bytes, length, handler),
            DirectUnicode::Latin1 => pyo3::ffi::PyUnicode_DecodeLatin1(bytes, length, handler),
        };
        Ok(Bound::<PyAny>::from_owned_ptr_or_err(py, pointer)?.cast_into_unchecked::<PyString>())
    }
}

#[inline]
pub(crate) fn unicode_from_object<'py>(
    value: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyString>> {
    // SAFETY: the attached call borrows a live object and returns a new
    // reference to an exact str or NULL with its original error. A str
    // subclass is normalized without invoking its conversion hooks.
    unsafe {
        Ok(Bound::<PyAny>::from_owned_ptr_or_err(
            value.py(),
            pyo3::ffi::PyUnicode_FromObject(value.as_ptr()),
        )?
        .cast_into_unchecked())
    }
}

/// Read the base Unicode storage without invoking a subclass length slot.
pub(crate) fn unicode_length(value: &Bound<'_, PyString>) -> PyResult<usize> {
    // SAFETY: the attached caller retains a verified Unicode owner.
    let length = unsafe { pyo3::ffi::PyUnicode_GetLength(value.as_ptr()) };
    usize::try_from(length).map_err(|_| PyErr::fetch(value.py()))
}

/// Copy at most the requested code points before any UTF-8 conversion.
pub(crate) fn unicode_prefix<'py>(
    value: &Bound<'py, PyString>,
    limit: usize,
) -> PyResult<Bound<'py, PyString>> {
    let end = unicode_length(value)?.min(limit) as isize;
    // SAFETY: the live string bounds the slice. CPython returns owned
    // Unicode storage or NULL with the original exception.
    unsafe {
        Ok(Bound::<PyAny>::from_owned_ptr_or_err(
            value.py(),
            pyo3::ffi::PyUnicode_Substring(value.as_ptr(), 0, end),
        )?
        .cast_into_unchecked())
    }
}

/// Retain immutable tuple slots or snapshot the live list before checking signals.
pub(crate) fn snapshot_list_or_tuple<'py>(
    value: &Bound<'py, PyAny>,
    invalid: impl FnOnce() -> PyErr,
) -> PyResult<Bound<'py, PyTuple>> {
    if let Ok(tuple) = value.cast::<PyTuple>() {
        return Ok(tuple.clone());
    }
    let list = value.cast::<PyList>().map_err(|_| invalid())?;
    let py = list.py();
    let tuple = pyo3::sync::critical_section::with_critical_section(list.as_any(), || {
        // SAFETY: the attached caller owns the list throughout the snapshot.
        // PyList_AsTuple returns an owned tuple or sets the Python error.
        unsafe {
            Bound::<PyAny>::from_owned_ptr_or_err(py, pyo3::ffi::PyList_AsTuple(list.as_ptr()))
        }
    })?;
    py.check_signals()?;
    Ok(tuple.cast_into::<PyTuple>()?)
}

/// Intern only fixed provider vocabulary. Module dictionaries commonly
/// already own these names, so identity can discharge key comparison.
pub(crate) fn provider_key(py: Python<'_>, name: &[u8]) -> PyResult<Py<PyString>> {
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

pub(crate) fn generic_flag<'py>(
    initializing: &Py<PyString>,
    spec: &Bound<'py, PyAny>,
) -> PyResult<Bound<'py, PyAny>> {
    // SAFETY: both operands are live and attached. CPython's generic
    // getter handles descriptor binding without calling custom
    // __getattribute__ or __getattr__ on the spec.
    unsafe {
        Bound::from_owned_ptr_or_err(
            spec.py(),
            pyo3::ffi::PyObject_GenericGetAttr(spec.as_ptr(), initializing.as_ptr()),
        )
    }
}

#[inline]
pub(crate) fn public_imports(key: &Py<PyString>, modules: &Bound<'_, PyDict>) -> PyResult<bool> {
    unsafe extern "C" {
        fn sqlaero_sys_attr_is(
            name: *mut pyo3::ffi::PyObject,
            expected: *mut pyo3::ffi::PyObject,
        ) -> std::ffi::c_int;
    }
    // SAFETY: Python is attached, and the registry and caller retain both
    // arguments. The shim releases its own temporary reference on success
    // and leaves the original exception pending on failure.
    let result = unsafe { sqlaero_sys_attr_is(key.as_ptr(), modules.as_ptr()) };
    if result < 0 {
        return Err(PyErr::fetch(modules.py()));
    }
    Ok(result != 0)
}

pub(crate) fn module_dict(py: Python<'_>) -> Bound<'_, PyDict> {
    // SAFETY: an attached interpreter owns this permanent exact dictionary.
    // Take an owned reference before performing owned dictionary lookups.
    unsafe {
        Bound::<PyAny>::from_borrowed_ptr(py, pyo3::ffi::PyImport_GetModuleDict())
            .cast_into_unchecked::<PyDict>()
    }
}

/// Transfer a fallibly allocated value to a capsule. PyO3's value constructor
/// loses the box on PyCapsule_New failure. Consumers may rename the capsule
/// but must leave its original pointer and destructor paired.
pub(crate) fn capsule_from_value<'py, T: 'static + Send>(
    py: Python<'py>,
    value: T,
    name: &'static std::ffi::CStr,
) -> PyResult<Bound<'py, pyo3::types::PyCapsule>> {
    let boxed = boxed(py, value)?;
    transfer_capsule_box(boxed, |ptr| {
        // SAFETY: the unique allocation holds T, which can be dropped on any
        // attached thread. The name is static and the matching destructor
        // takes ownership only when CPython returns a live capsule.
        unsafe {
            pyo3::types::PyCapsule::new_with_pointer_and_destructor(
                py,
                ptr.cast(),
                name,
                Some(capsule_box_destructor::<T>),
            )
        }
    })
}

fn transfer_capsule_box<'py, T>(
    boxed: Box<T>,
    create: impl FnOnce(std::ptr::NonNull<T>) -> PyResult<Bound<'py, pyo3::types::PyCapsule>>,
) -> PyResult<Bound<'py, pyo3::types::PyCapsule>> {
    let ptr = Box::into_non_null(boxed);
    create(ptr).inspect_err(|_| {
        // SAFETY: a failed PyCapsule_New has no owner or registered destructor.
        // Reconstitute the original Box exactly once with its original layout.
        drop(unsafe { Box::from_raw(ptr.as_ptr()) });
    })
}

unsafe extern "C" fn capsule_box_destructor<T>(capsule: *mut pyo3::ffi::PyObject) {
    // SAFETY: CPython calls this once with the live capsule while attached.
    // A consumer may rename it, so use its current name for the pointer lookup.
    let ptr = unsafe {
        let name = pyo3::ffi::PyCapsule_GetName(capsule);
        pyo3::ffi::PyCapsule_GetPointer(capsule, name)
    };
    if !ptr.is_null() {
        // SAFETY: this destructor is paired with the original Box<T> pointer.
        // The capsule is dying and relinquishes its sole ownership here.
        let value = unsafe { Box::<T>::from_raw(ptr.cast()) };
        if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(value)))
        {
            // A panic payload can itself have a panicking destructor.
            std::mem::forget(payload);
        }
    }
}

/// Decode a native socket path with the interpreter's filesystem semantics.
pub(crate) fn os_path_str<'py>(
    py: Python<'py>,
    path: &std::path::Path,
) -> PyResult<Bound<'py, PyString>> {
    #[cfg(unix)]
    let raw = {
        use std::os::unix::ffi::OsStrExt;
        let bytes = path.as_os_str().as_bytes();
        // SAFETY: the path owns this readable byte slice throughout decoding.
        // CPython copies exactly its length and returns a new str or NULL.
        unsafe {
            pyo3::ffi::PyUnicode_DecodeFSDefaultAndSize(bytes.as_ptr().cast(), bytes.len() as isize)
        }
    };
    #[cfg(windows)]
    let raw = {
        use std::os::windows::ffi::OsStrExt;
        let mut wide = vec_exact(py, path.as_os_str().len())?;
        wide.extend(path.as_os_str().encode_wide());
        // SAFETY: Windows wchar_t is u16. All units are initialized and live
        // until CPython copies them into a new str or signals failure.
        unsafe { pyo3::ffi::PyUnicode_FromWideChar(wide.as_ptr(), wide.len() as isize) }
    };
    // SAFETY: both Unicode constructors return an owned exact str or NULL.
    unsafe { Ok(Bound::<PyAny>::from_owned_ptr_or_err(py, raw)?.cast_into_unchecked()) }
}

#[cfg(test)]
mod capsule_tests {
    use super::*;
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };

    struct CountDrop(Arc<AtomicUsize>);

    impl Drop for CountDrop {
        fn drop(&mut self) {
            self.0.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn check_release(rename: bool) {
        Python::initialize();
        Python::attach(|py| {
            let count = Arc::new(AtomicUsize::new(0));
            let capsule =
                capsule_from_value(py, CountDrop(count.clone()), c"arrow_array_stream").unwrap();
            if rename {
                // SAFETY: the capsule is alive, Python is attached and the new
                // name has static lifetime. Pointer and destructor stay intact.
                let status = unsafe {
                    pyo3::ffi::PyCapsule_SetName(
                        capsule.as_ptr(),
                        c"used_arrow_array_stream".as_ptr(),
                    )
                };
                assert_eq!(status, 0);
            }
            assert_eq!(count.load(Ordering::SeqCst), 0);
            drop(capsule);
            assert_eq!(count.load(Ordering::SeqCst), 1);
        });
    }

    #[test]
    fn capsule_releases_value() {
        check_release(false);
    }

    #[test]
    fn renamed_capsule_releases_value() {
        check_release(true);
    }

    #[test]
    fn failed_capsule_creation_reclaims_value_and_preserves_error() {
        Python::initialize();
        Python::attach(|py| {
            let count = Arc::new(AtomicUsize::new(0));
            let boxed = boxed(py, CountDrop(count.clone())).unwrap();
            let failure = pyo3::exceptions::PyMemoryError::new_err("capsule allocation");
            let original = failure.value(py).clone();
            let error = transfer_capsule_box(boxed, |_| Err(failure)).unwrap_err();
            assert!(error.value(py).is(original));
            assert_eq!(count.load(Ordering::SeqCst), 1);
        });
    }
}

#[cfg(test)]
#[test]
fn capsule_contains_panicking_drop() -> PyResult<()> {
    struct PanicOnDrop(std::sync::Arc<std::sync::atomic::AtomicBool>);
    impl Drop for PanicOnDrop {
        fn drop(&mut self) {
            self.0.store(true, std::sync::atomic::Ordering::SeqCst);
            panic!("injected capsule destructor failure");
        }
    }
    Python::initialize();
    Python::attach(|py| {
        let ran = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        drop(capsule_from_value(py, PanicOnDrop(ran.clone()), c"test")?);
        assert!(ran.load(std::sync::atomic::Ordering::SeqCst));
        Ok(())
    })
}

#[cfg(test)]
mod native_tests {
    use super::*;

    #[test]
    fn base_storage_ignores_subclass_hooks() -> PyResult<()> {
        Python::initialize();
        Python::attach(|py| {
            let scope = dict_new(py)?;
            py.run(
                c"
def fail(*args):
    raise AssertionError('subclass hook')
class Number(int):
    bit_length = __len__ = __index__ = __int__ = fail
    __lt__ = __le__ = __gt__ = __ge__ = __eq__ = __ne__ = fail
class Hooks:
    __len__ = __getitem__ = __iter__ = __float__ = __bytes__ = __str__ = fail
class Text(Hooks, str): pass
class Real(Hooks, float): pass
class Binary(Hooks, bytes): pass
class Mutable(Hooks, list): pass
class Frozen(Hooks, tuple): pass
",
                Some(&scope),
                None,
            )?;
            let number = py.eval(c"Number", Some(&scope), None)?;
            for (literal, bits, overflow) in [
                (c"0", 0, 0),
                (c"-1", 1, 0),
                (c"127", 7, 0),
                (c"128", 8, 0),
                (c"-128", 8, 0),
                (c"-129", 8, 0),
                (c"2**127", 128, 1),
                (c"-(2**127)", 128, -1),
                (c"(1<<1000000)+1", 1000001, 1),
            ] {
                let value = number.call1((py.eval(literal, None, None)?,))?;
                assert_eq!(int_bit_length_native(&value)?, bits);
                assert_eq!(int_with_overflow(&value)?.1, overflow);
            }
            let boolean = bool_obj(py, true)?;
            assert!(
                int_bit_length_native(&boolean)
                    .unwrap_err()
                    .is_instance_of::<PyTypeError>(py)
            );
            assert!(
                int_with_overflow(&boolean)
                    .unwrap_err()
                    .is_instance_of::<PyTypeError>(py)
            );
            let string = py.eval(c"Text('abc')", Some(&scope), None)?;
            assert_eq!(unicode_length(string.cast()?)?, 3);
            assert_eq!(unicode_from_object(&string)?.to_str()?, "abc");
            assert_eq!(
                float_native(&py.eval(c"Real(1.5)", Some(&scope), None)?)?,
                1.5
            );
            assert_eq!(
                bytes_native(&py.eval(c"Binary(b'abc')", Some(&scope), None)?)?,
                b"abc"
            );
            for expression in [c"Mutable([1, 2])", c"Frozen([1, 2])"] {
                let source = py.eval(expression, Some(&scope), None)?;
                let snapshot = snapshot_list_or_tuple(&source, || {
                    errors::internal_state(py, "invalid sequence")
                })?;
                if let Ok(list) = source.cast::<PyList>() {
                    list.append(3)?;
                }
                assert_eq!(snapshot.len(), 2);
                assert_eq!(snapshot.get_item(1)?.extract::<i32>()?, 2);
            }
            Ok(())
        })
    }
}
