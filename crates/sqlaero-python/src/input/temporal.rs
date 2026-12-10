//! Calendar, clock and offset facts from the standard Python time types.

use super::{
    ScalarTypes,
    control::{self, Checkpoint},
};
use pyo3::prelude::*;
use pyo3::types::{
    PyDateAccess, PyDateTime, PyDelta, PyDeltaAccess, PyTime, PyTimeAccess, PyTzInfoAccess,
};
use sqlaero_core::bind::scalar::{Clock, Date};
use sqlaero_transcode::value::ScalarRef;

impl ScalarTypes {
    /// Acquire original local fields and the actual base datetime offset.
    /// UTC admission and normalization are policies of the MySQL target.
    pub(super) fn read_datetime(
        &self,
        datetime: &Bound<'_, PyDateTime>,
        budget: Option<&dyn Checkpoint>,
    ) -> PyResult<ScalarRef<'static>> {
        let offset_micros = self.read_datetime_offset(datetime, budget)?;
        Ok(ScalarRef::Datetime {
            date: date(datetime),
            clock: clock(datetime),
            offset_micros,
        })
    }

    /// Acquire only the required original offset, without narrowing provider
    /// calendar fields or discarding its higher-resolution UTC epoch ticks.
    pub(super) fn read_datetime_offset(
        &self,
        datetime: &Bound<'_, PyDateTime>,
        budget: Option<&dyn Checkpoint>,
    ) -> PyResult<Option<i128>> {
        let py = datetime.py();
        // SAFETY: the attached live datetime owns its immutable tzinfo slot.
        // Only compare borrowed pointers here, before any Python callback.
        let zone = unsafe { pyo3::ffi::PyDateTime_DATE_GET_TZINFO(datetime.as_ptr()) };
        // SAFETY: Py_None returns the interpreter's live singleton.
        if zone == unsafe { pyo3::ffi::Py_None() } {
            return Ok(None);
        }
        if zone == self.utc.bind(py).as_ptr() {
            return Ok(Some(0));
        }
        Ok(match datetime.get_tzinfo() {
            None => None,
            Some(zone) => {
                let offset = control::callback(py, budget, || {
                    if zone.get_type_ptr() == self.fixed_timezone.bind(py).as_type_ptr() {
                        // The exact built-in stores a validated, immutable offset.
                        self.fixed_timezone_offset.bind(py).call1((&zone, datetime))
                    } else {
                        self.datetime_offset.bind(py).call1((datetime,))
                    }
                })?;
                if offset.is_none() {
                    None
                } else {
                    Some(delta(offset.cast::<PyDelta>()?))
                }
            }
        })
    }

    /// Only a target requiring a clock offset calls this source protocol.
    pub(super) fn read_time(
        &self,
        time: &Bound<'_, PyTime>,
        need_local_offset: bool,
        budget: Option<&dyn Checkpoint>,
    ) -> PyResult<ScalarRef<'static>> {
        let py = time.py();
        let offset_micros = match need_local_offset.then(|| time.get_tzinfo()).flatten() {
            None => None,
            Some(zone) if zone.is(self.utc.bind(py)) => Some(0),
            Some(_) => {
                let offset =
                    control::callback(py, budget, || self.time_offset.bind(py).call1((time,)))?;
                if offset.is_none() {
                    None
                } else {
                    Some(delta(offset.cast::<PyDelta>()?))
                }
            }
        };
        Ok(ScalarRef::Time {
            clock: clock(time),
            offset_micros,
        })
    }
}

/// Read the original calendar fields through base storage.
pub(super) fn date(value: &impl PyDateAccess) -> Date {
    Date {
        year: value.get_year(),
        month: value.get_month(),
        day: value.get_day(),
    }
}
fn clock(value: &impl PyTimeAccess) -> Clock {
    Clock {
        hour: value.get_hour(),
        minute: value.get_minute(),
        second: value.get_second(),
        microsecond: value.get_microsecond(),
    }
}
/// Read the exact signed duration in microseconds.
pub(crate) fn delta(value: &impl PyDeltaAccess) -> i128 {
    (i128::from(value.get_days()) * 86_400 + i128::from(value.get_seconds())) * 1_000_000
        + i128::from(value.get_microseconds())
}
