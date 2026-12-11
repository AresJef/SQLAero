//! Shared fallible CPython object construction and bounded diagnostics.

use crate::control::{Checkpoint, checkpoint};
use crate::errors;
use pyo3::exceptions::PyOverflowError;
use pyo3::prelude::*;
use pyo3::types::{PyBool, PyDict, PyFloat, PyInt, PyList, PyString, PyTuple};
use std::fmt::{self, Write};

/// Publish a small final list while preserving the original allocation error.
/// The private list cannot escape before all owned items have been installed.
pub(crate) fn list<'py, const N: usize>(
    py: Python<'py>,
    items: [Bound<'py, PyAny>; N],
) -> PyResult<Bound<'py, PyList>> {
    let length = isize::try_from(N).map_err(|_| errors::memory_error(py))?;
    // SAFETY: PyList_New returns a new exact list or NULL with an exception.
    // Each SetItem steals its one owned reference, including on failure. The
    // attached caller exclusively owns the list until every slot is filled.
    unsafe {
        let result = Bound::<PyAny>::from_owned_ptr_or_err(py, pyo3::ffi::PyList_New(length))?
            .cast_into_unchecked::<PyList>();
        for (index, item) in items.into_iter().enumerate() {
            if pyo3::ffi::PyList_SetItem(result.as_ptr(), index as isize, item.into_ptr()) < 0 {
                return Err(PyErr::fetch(py));
            }
        }
        Ok(result)
    }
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
    values: Vec<Py<PyAny>>,
) -> PyResult<Bound<'py, PyTuple>> {
    let length = isize::try_from(values.len()).map_err(|_| {
        errors::builtin_message::<PyOverflowError>(py, "tuple length exceeds Py_ssize_t")
    })?;
    // SAFETY: the attached constructor returns an owned exact tuple or its
    // original error. Vec iteration and into_ptr only transfer existing owned
    // references into distinct in-bounds slots. No callback, allocation, detach
    // or blocking operation can expose unfinished slots to another thread or GC.
    unsafe {
        let tuple = Bound::<PyAny>::from_owned_ptr_or_err(py, pyo3::ffi::PyTuple_New(length))?
            .cast_into_unchecked::<PyTuple>();
        for (index, value) in values.into_iter().enumerate() {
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
    // only under surrogateescape); CPython copies the initialized slice.
    unsafe {
        Bound::<PyAny>::from_owned_ptr_or_err(
            py,
            pyo3::ffi::PyUnicode_FromKindAndData(
                pyo3::ffi::PyUnicode_4BYTE_KIND as i32,
                data.as_ptr().cast(),
                data.len() as isize,
            ),
        )?
        .cast_into::<PyString>()
        .map_err(Into::into)
    }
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

#[inline]
pub(crate) fn int_signed_le_bytes<'py>(
    py: Python<'py>,
    bytes: &[u8],
) -> PyResult<Bound<'py, PyInt>> {
    // SAFETY: the attached constructors read the live byte slice as signed
    // little-endian two's complement. Both return a new exact int or NULL
    // with their original error. CPython 3.12 lacks the public constructor.
    unsafe {
        #[cfg(Py_3_13)]
        let pointer = pyo3::ffi::PyLong_FromNativeBytes(
            bytes.as_ptr().cast(),
            bytes.len(),
            pyo3::ffi::Py_ASNATIVEBYTES_LITTLE_ENDIAN,
        );
        #[cfg(not(Py_3_13))]
        let pointer = pyo3::ffi::_PyLong_FromByteArray(bytes.as_ptr(), bytes.len(), 1, 1);
        Ok(Bound::<PyAny>::from_owned_ptr_or_err(py, pointer)?.cast_into_unchecked())
    }
}

#[inline]
#[expect(
    dead_code,
    reason = "Callers migrate to this shared constructor in Wave 4/5"
)]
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

/// Borrow the bounded raw preview; formatting itself creates no intermediate
/// String and never calls Python or scans the complete field.
pub(crate) struct BinaryPreview<'a> {
    name: &'a str,
    value: &'a [u8],
    maximum: usize,
}

impl fmt::Display for BinaryPreview<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{} b'", self.name)?;
        for byte in self.value.iter().take(self.maximum) {
            for ascii in std::ascii::escape_default(*byte) {
                formatter.write_char(char::from(ascii))?;
            }
        }
        write!(
            formatter,
            "'{} (original length {})",
            if self.value.len() > self.maximum {
                " [truncated]"
            } else {
                ""
            },
            self.value.len()
        )
    }
}

pub(crate) fn binary_diagnostic<'a>(
    name: &'a str,
    value: &'a [u8],
    maximum: usize,
) -> BinaryPreview<'a> {
    BinaryPreview {
        name,
        value,
        maximum,
    }
}
