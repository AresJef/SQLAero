//! Attached ownership for CPython's immutable, zero-copy integer export.

use super::control::Checkpoint;
use crate::errors;
use pyo3::exceptions::PyOverflowError;
use pyo3::prelude::*;
use pyo3::types::PyInt;
#[cfg(any(Py_3_14, all(Py_3_13, not(Py_GIL_DISABLED))))]
use pyo3::types::PyList;
use sqlaero_core::error::ClientErrorCode;
use sqlaero_transcode::integer::{DecimalDigits, Digits, Error};
use sqlaero_transcode::value::{Consumer, ScalarRef};
use std::ffi::c_void;

#[repr(C)]
struct RawView {
    handle: *mut c_void,
    digits: *const u8,
    count: usize,
    compact: i64,
    bits: u8,
    width: u8,
    order: i8,
    endian: i8,
    negative: u8,
}

unsafe extern "C" {
    fn sqlaero_long_as_i64(source: *mut pyo3::ffi::PyObject, overflow: *mut i32) -> i64;
    #[cfg(Py_3_15)]
    fn sqlaero_long_compact_i64(source: *mut pyo3::ffi::PyObject, output: *mut i64) -> i32;
    #[cfg(all(not(Py_3_15), any(Py_3_14, all(Py_3_13, not(Py_GIL_DISABLED)))))]
    fn sqlaero_list_compact_item(
        list: *mut pyo3::ffi::PyObject,
        index: pyo3::ffi::Py_ssize_t,
        output: *mut i64,
        compact: *mut i32,
    ) -> *mut pyo3::ffi::PyObject;
    #[cfg(all(Py_3_14, not(Py_3_15), not(Py_GIL_DISABLED)))]
    fn sqlaero_struct_time_compact_parts(source: *mut pyo3::ffi::PyObject, output: *mut i64)
    -> i32;
    fn sqlaero_long_open(value: *mut pyo3::ffi::PyObject, view: *mut RawView) -> i32;
    fn sqlaero_long_close(handle: *mut c_void);
}

/// Read the immutable compact representation without converting a wider integer.
#[cfg(Py_3_15)]
#[inline]
fn compact_i64(source: &Bound<'_, PyInt>) -> Option<i64> {
    let mut value = 0;
    // SAFETY: the attached typed owner keeps the real integer alive while the
    // shim reads its base storage and returns a copied value.
    let compact = unsafe { sqlaero_long_compact_i64(source.as_ptr(), &mut value) };
    (compact != 0).then_some(value)
}

// These are positions from the length already observed by the list visitor.
#[cfg(any(Py_3_14, all(Py_3_13, not(Py_GIL_DISABLED))))]
#[inline]
pub(crate) fn compact_list_item<'py>(
    list: &Bound<'py, PyList>,
    index: usize,
) -> PyResult<(Bound<'py, PyAny>, Option<i64>)> {
    #[cfg(Py_3_15)]
    {
        let item = list.get_item(index)?;
        let number = item.cast_exact::<PyInt>().ok().and_then(compact_i64);
        Ok((item, number))
    }
    #[cfg(all(not(Py_3_15), any(Py_3_14, all(Py_3_13, not(Py_GIL_DISABLED)))))]
    {
        let mut number = 0;
        let mut compact = 0;
        // SAFETY: the attached list is live, and the index came from a
        // Py_ssize_t length. The shim acquires an owning reference through a
        // checked live slot, using PyList_GetItemRef without the GIL.
        let item = unsafe {
            let pointer =
                sqlaero_list_compact_item(list.as_ptr(), index as _, &mut number, &mut compact);
            Bound::from_owned_ptr_or_err(list.py(), pointer)
        }?;
        Ok((item, (compact != 0).then_some(number)))
    }
}

/// Read all six ordinary calendar components in one attached operation.
/// The wider or dynamic cases remain with the canonical component reader.
#[cfg(all(Py_3_14, not(Py_3_15), not(Py_GIL_DISABLED)))]
pub(super) fn compact_struct_time_parts(
    value: &Bound<'_, pyo3::types::PyTuple>,
) -> Option<[i64; 6]> {
    let mut parts = [0; 6];
    // SAFETY: a live, attached tuple owns its immutable slots. The shim
    // checks the width and copies only actual exact-int values, without
    // calling back into Python. The stack output has six writable slots.
    let compact = unsafe { sqlaero_struct_time_compact_parts(value.as_ptr(), parts.as_mut_ptr()) };
    (compact != 0).then_some(parts)
}

#[inline]
pub(super) fn as_i64_with_overflow(source: &Bound<'_, PyInt>, overflow: &mut i32) -> i64 {
    // SAFETY: source is a verified int or subclass whose owner stays live
    // while Python is attached. The shim reads its base value and writes
    // overflow with the same contract as PyLong_AsLongLongAndOverflow.
    unsafe { sqlaero_long_as_i64(source.as_ptr(), overflow) }
}

/// Retains both the real Python owner and the API's export token. No raw view
/// can outlive this guard, detach from Python or cross a thread boundary.
pub(crate) struct Export<'a, 'py> {
    source: &'a Bound<'py, PyInt>,
    raw: RawView,
}

pub(crate) enum Value<'a> {
    Compact(i64),
    Digits { negative: bool, source: Digits<'a> },
}

enum Coefficient {
    Compact(u64),
    Blocks(Vec<u32>),
}

/// Preserve the unsigned scalar lane before falling back to exact digit streaming.
/// Returns true when the streaming lane was used.
#[inline(never)]
pub(super) fn write_wide<C: Consumer + ?Sized>(
    source: &Bound<'_, PyInt>,
    overflow: i32,
    sink: &mut C,
    context: &C::Context,
    budget: Option<&dyn Checkpoint>,
    failure: impl Fn(C::Error) -> PyErr,
) -> PyResult<bool> {
    if overflow > 0 {
        match source.extract::<u64>() {
            Ok(value) => {
                sink.write(ScalarRef::Unsigned(value), context)
                    .map_err(failure)?;
                return Ok(false);
            }
            Err(error) if error.is_instance_of::<PyOverflowError>(source.py()) => {}
            Err(error) => return Err(error),
        }
    }
    write(source, sink, context, budget, failure)?;
    Ok(true)
}

/// Feed the same integer stream to SQL, JSON or a normalized JSON key.
pub(super) fn write<C: Consumer + ?Sized>(
    source: &Bound<'_, PyInt>,
    sink: &mut C,
    context: &C::Context,
    budget: Option<&dyn Checkpoint>,
    failure: impl Fn(C::Error) -> PyErr,
) -> PyResult<()> {
    let py = source.py();
    super::checkpoint(py, budget)?;
    let owner = Export::new(source)?;
    let value = owner.value()?;
    let (negative, bit_len) = match value {
        Value::Compact(value) => (
            value < 0,
            (u64::BITS - value.unsigned_abs().leading_zeros()) as usize,
        ),
        Value::Digits { negative, source } => (
            negative,
            source.bit_len().map_err(|error| self::failure(py, error))?,
        ),
    };
    sink.integer_start(negative, Some(bit_len), context)
        .map_err(&failure)?;
    let coefficient = match value {
        Value::Compact(value) => Coefficient::Compact(value.unsigned_abs()),
        Value::Digits { source, .. } => {
            let mut digits =
                DecimalDigits::new(source).map_err(|error| self::failure(py, error))?;
            while !digits
                .step(4096)
                .map_err(|error| self::failure(py, error))?
            {
                super::checkpoint(py, budget)?;
            }
            super::checkpoint(py, budget)?;
            Coefficient::Blocks(digits.into_groups().ok_or_else(|| {
                errors::client(
                    py,
                    ClientErrorCode::InternalState,
                    "integer conversion did not finish",
                )
            })?)
        }
    };
    coefficient.fragments(py, budget, |text| {
        sink.integer_fragment(text, context).map_err(&failure)
    })?;
    sink.integer_end(context).map_err(failure)
}

impl Coefficient {
    fn fragments(
        &self,
        py: Python<'_>,
        budget: Option<&dyn Checkpoint>,
        mut consume: impl FnMut(&str) -> PyResult<()>,
    ) -> PyResult<()> {
        match self {
            Self::Compact(value) => consume(itoa::Buffer::new().format(*value))?,
            Self::Blocks(groups) => {
                for (index, group) in groups.iter().rev().enumerate() {
                    if index.is_multiple_of(1024) {
                        super::checkpoint(py, budget)?;
                    }
                    let mut buffer = itoa::Buffer::new();
                    let text = buffer.format(*group);
                    if index != 0 && text.len() < 9 {
                        consume(&"000000000"[..9 - text.len()])?;
                    }
                    consume(text)?;
                }
            }
        }
        super::checkpoint(py, budget)
    }
}

impl<'a, 'py> Export<'a, 'py> {
    pub(crate) fn new(source: &'a Bound<'py, PyInt>) -> PyResult<Self> {
        let mut raw = std::mem::MaybeUninit::uninit();
        // SAFETY: source is an owned actual int or subclass and Python stays
        // attached. The C shim initializes every RawView field on success and
        // preserves the actual Python allocation/export exception on failure.
        let result = unsafe { sqlaero_long_open(source.as_ptr(), raw.as_mut_ptr()) };
        if result < 0 {
            return Err(PyErr::fetch(source.py()));
        }
        // SAFETY: the successful C function initialized exactly our repr(C)
        // metadata; ownership of its export token now belongs to this guard.
        let raw = unsafe { raw.assume_init() };
        Ok(Self { source, raw })
    }

    pub(crate) fn value(&self) -> PyResult<Value<'_>> {
        if self.raw.digits.is_null() {
            return Ok(Value::Compact(self.raw.compact));
        }
        let py = self.source.py();
        let length = self
            .raw
            .count
            .checked_mul(usize::from(self.raw.width))
            .filter(|length| *length <= isize::MAX as usize)
            .ok_or_else(|| failure(py, Error::Representation))?;
        if !matches!(self.raw.order, -1 | 1)
            || !matches!(self.raw.endian, -1 | 1)
            || self.raw.negative > 1
        {
            return Err(failure(py, Error::Representation));
        }
        // SAFETY: the documented export owns a read-only array of count native
        // digits until FreeExport. Its exact length was checked above; source
        // and export remain live through all bounded steps and signal checks.
        // CPython integers are immutable, including on free-threaded builds.
        let bytes = unsafe { std::slice::from_raw_parts(self.raw.digits, length) };
        let source = Digits::new(
            bytes,
            self.raw.bits,
            self.raw.width,
            self.raw.order == -1,
            self.raw.endian == -1,
        )
        .map_err(|error| failure(py, error))?;
        Ok(Value::Digits {
            negative: self.raw.negative != 0,
            source,
        })
    }
}

impl Drop for Export<'_, '_> {
    fn drop(&mut self) {
        // SAFETY: only this attached guard owns handle. The retained source
        // prevents a last-owner destructor while the export token is released.
        unsafe { sqlaero_long_close(self.raw.handle) };
    }
}

pub(crate) fn failure(py: Python<'_>, error: Error) -> PyErr {
    match error {
        Error::Allocation(_) => errors::memory_error(py),
        Error::Representation => errors::client(
            py,
            ClientErrorCode::InternalState,
            "CPython integer export has an invalid native digit layout",
        ),
    }
}
