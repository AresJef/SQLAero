//! The standard struct_time source and its two field projections.

use super::ScalarTypes;
use crate::control::Checkpoint;
use crate::errors;
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyo3::types::{PyInt, PyTuple};
use std::borrow::Cow;

pub(crate) const STRUCT_FIELDS: [&str; 11] = [
    "tm_year",
    "tm_mon",
    "tm_mday",
    "tm_hour",
    "tm_min",
    "tm_sec",
    "tm_wday",
    "tm_yday",
    "tm_isdst",
    "tm_zone",
    "tm_gmtoff",
];

/// The source is an exact, non-subclassable standard struct_time. Only its
/// first nine fields are tuple slots; extra facts use its public attributes.
pub(crate) fn struct_field<'py>(
    value: &Bound<'py, PyTuple>,
    index: usize,
) -> PyResult<Bound<'py, PyAny>> {
    match index {
        0..9 => value.get_item(index),
        9 => errors::attribute(value.as_any(), c"tm_zone"),
        10 => errors::attribute(value.as_any(), c"tm_gmtoff"),
        _ => Err(errors::internal_state(
            value.py(),
            "struct_time field index is outside its fixed source schema",
        )),
    }
}

fn integer<'a, 'py>(
    value: &'a Bound<'py, PyAny>,
    index: usize,
    budget: Option<&dyn Checkpoint>,
) -> PyResult<Cow<'a, Bound<'py, PyAny>>> {
    if value.is_instance_of::<PyInt>() {
        return Ok(Cow::Borrowed(value));
    }
    let py = value.py();
    crate::control::callback(py, budget, || {
        // SAFETY: attached and owned input; the approved integer protocol
        // returns a new exact integer or preserves its actual exception.
        unsafe { Bound::from_owned_ptr_or_err(py, pyo3::ffi::PyNumber_Index(value.as_ptr())) }
    }).inspect_err(|error| {
        errors::note_format(py, error, format_args!(
            "while reading struct_time {} [{index}]; an integer or __index__ result is required",
            STRUCT_FIELDS[index],
        ));
    })
    .map(Cow::Owned)
}

fn compact_integer(value: &Bound<'_, PyAny>) -> PyResult<(i64, i32)> {
    let mut overflow = 0;
    // SAFETY: integer() obtained a real int from the immutable tuple slot or
    // an owned __index__ result. The base-storage API does not call overrides.
    let number = unsafe { pyo3::ffi::PyLong_AsLongLongAndOverflow(value.as_ptr(), &mut overflow) };
    if number == -1
        && let Some(error) = PyErr::take(value.py())
    {
        return Err(error);
    }
    Ok((number, overflow))
}

/// Read and validate the optional offset before visiting any calendar slots.
pub(crate) fn read_struct_time_offset(
    types: &ScalarTypes,
    value: &Bound<'_, PyTuple>,
    budget: Option<&dyn Checkpoint>,
) -> PyResult<Option<i32>> {
    let py = value.py();
    let offset = value.as_any().getattr(types.struct_time_offset_name(py))?;
    if offset.is_none() {
        Ok(None)
    } else {
        let offset = integer(&offset, 10, budget)?;
        let (seconds, overflow) = compact_integer(&offset)?;
        if overflow != 0 || !(-86_399..=86_399).contains(&seconds) {
            return Err(errors::builtin_message::<PyValueError>(
                py,
                "struct_time tm_gmtoff must be integer seconds strictly within 24 hours",
            ));
        }
        Ok(Some(seconds as i32))
    }
}

/// The integer fact for one calendar slot, borrowing a wide value during the visit.
pub(crate) enum CalendarSlot<'a, 'py> {
    NonNegative(i64),
    WidePositive {
        value: &'a Bound<'py, PyInt>,
        overflow: i32,
    },
}

/// Visit the six calendar slots in order, stopping before reading another slot on failure.
pub(crate) fn for_each_calendar_component(
    value: &Bound<'_, PyTuple>,
    budget: Option<&dyn Checkpoint>,
    mut visit: impl FnMut(usize, CalendarSlot<'_, '_>) -> PyResult<()>,
) -> PyResult<()> {
    let py = value.py();
    let slots = value.as_slice();
    for index in 0..6 {
        let source = slots.get(index).ok_or_else(|| {
            errors::builtin_message::<pyo3::exceptions::PyIndexError>(
                py,
                "tuple index out of range",
            )
        })?;
        let converted = integer(source, index, budget)?;
        let (number, overflow) = compact_integer(&converted)?;
        if overflow < 0 || (overflow == 0 && number < 0) {
            return Err(errors::builtin_format::<PyValueError>(
                py,
                format_args!(
                    "struct_time component [{index}] must be nonnegative; negative separators cannot be encoded accurately"
                ),
            ));
        }
        let slot = if overflow > 0 {
            CalendarSlot::WidePositive {
                value: converted.cast()?,
                overflow,
            }
        } else {
            CalendarSlot::NonNegative(number)
        };
        visit(index, slot)?;
    }
    Ok(())
}
