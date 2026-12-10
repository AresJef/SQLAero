//! Attached ownership for CPython's immutable, zero-copy integer export.

use super::control::Checkpoint;
use crate::errors;
use pyo3::prelude::*;
use pyo3::types::PyInt;
use sqlaero_core::error::ClientErrorCode;
use sqlaero_transcode::integer::{DecimalDigits, Digits, Error};
use sqlaero_transcode::value::{Consumer, ScalarRef};
use std::ffi::c_void;
use std::mem::MaybeUninit;

#[repr(C, align(8))]
struct ExportStorage([MaybeUninit<u8>; 48]);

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
    fn sqlaero_long_open(
        value: *mut pyo3::ffi::PyObject,
        view: *mut RawView,
        storage: *mut c_void,
    ) -> i32;
    fn sqlaero_long_close(handle: *mut c_void, heap: i32);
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
    stack: Option<&'a mut ExportStorage>,
}

pub(crate) enum Value<'a> {
    Compact(i64),
    Digits { negative: bool, source: Digits<'a> },
}

enum Coefficient {
    Compact(u128),
    Blocks(Vec<u32>),
}

/// Preserve the unsigned scalar lane before falling back to exact digit streaming.
/// Returns true when the streaming lane was used.
#[inline(never)]
pub(crate) fn write_wide<C: Consumer + ?Sized>(
    source: &Bound<'_, PyInt>,
    overflow: i32,
    sink: &mut C,
    context: &C::Context,
    budget: Option<&dyn Checkpoint>,
    failure: impl Fn(C::Error) -> PyErr,
) -> PyResult<bool> {
    write_inner(source, overflow > 0, sink, context, budget, failure)
}

/// Feed the same integer stream to SQL, JSON or a normalized JSON key.
pub(crate) fn write<C: Consumer + ?Sized>(
    source: &Bound<'_, PyInt>,
    sink: &mut C,
    context: &C::Context,
    budget: Option<&dyn Checkpoint>,
    failure: impl Fn(C::Error) -> PyErr,
) -> PyResult<()> {
    write_inner(source, false, sink, context, budget, failure).map(|_| ())
}

fn write_inner<C: Consumer + ?Sized>(
    source: &Bound<'_, PyInt>,
    allow_unsigned: bool,
    sink: &mut C,
    context: &C::Context,
    budget: Option<&dyn Checkpoint>,
    failure: impl Fn(C::Error) -> PyErr,
) -> PyResult<bool> {
    let py = source.py();
    super::checkpoint(py, budget)?;
    let mut storage = ExportStorage([MaybeUninit::uninit(); 48]);
    let owner = Export::open(source, Some(&mut storage))?;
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
    let native = match value {
        Value::Compact(value) => Some(u128::from(value.unsigned_abs())),
        Value::Digits { source, .. } if bit_len <= 128 => source
            .unsigned128()
            .map_err(|error| self::failure(py, error))?,
        Value::Digits { .. } => None,
    };
    if allow_unsigned && let Some(value) = native.and_then(|value| u64::try_from(value).ok()) {
        sink.write(ScalarRef::Unsigned(value), context)
            .map_err(failure)?;
        return Ok(false);
    }
    sink.integer_start(negative, Some(bit_len), context)
        .map_err(&failure)?;
    let coefficient = match (value, native) {
        (Value::Digits { .. }, Some(value)) => {
            super::checkpoint(py, budget)?;
            super::checkpoint(py, budget)?;
            Coefficient::Compact(value)
        }
        (Value::Compact(value), _) => Coefficient::Compact(u128::from(value.unsigned_abs())),
        (Value::Digits { source, .. }, None) => {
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
    sink.integer_end(context).map_err(failure)?;
    Ok(true)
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
        Self::open(source, None)
    }

    fn open(
        source: &'a Bound<'py, PyInt>,
        mut stack: Option<&'a mut ExportStorage>,
    ) -> PyResult<Self> {
        let mut raw = MaybeUninit::uninit();
        let storage = stack
            .as_deref_mut()
            .map_or(std::ptr::null_mut(), |storage| {
                storage.0.as_mut_ptr().cast()
            });
        // SAFETY: source is an owned actual int or subclass and Python stays
        // attached. The shim checks the storage contract at compile time. Its
        // borrow keeps that address available until the export is released.
        let result = unsafe { sqlaero_long_open(source.as_ptr(), raw.as_mut_ptr(), storage) };
        if result < 0 {
            return Err(PyErr::fetch(source.py()));
        }
        // SAFETY: the successful C function initialized exactly our repr(C)
        // metadata; ownership of its export token now belongs to this guard.
        let raw = unsafe { raw.assume_init() };
        Ok(Self { source, raw, stack })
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
        unsafe { sqlaero_long_close(self.raw.handle, i32::from(self.stack.is_none())) };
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
