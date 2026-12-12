//! Lazy public timezone protocols for Arrow UTC instants, only when a target
//! needs the original local representation. MySQL never prepares these APIs.

use super::{invalid, schema};
use crate::control::{self, Checkpoint};
use crate::{errors, input};
use arrow_schema::TimeUnit;
use pyo3::prelude::*;
use pyo3::types::{PyDateTime, PyDelta};
use std::collections::HashMap;
use std::sync::Arc;

const LINEAR_LIMIT: usize = 16;

enum Zone<'py> {
    Fixed(i128),
    Named(Bound<'py, PyAny>),
}

#[derive(Default)]
pub(super) struct Offsets<'py> {
    zones: Vec<(Arc<schema::Type>, Zone<'py>)>,
    // Each address stays live through its strong owner in zones.
    index: HashMap<usize, usize>,
    #[cfg(test)]
    probes: usize,
    api: Option<(Bound<'py, PyAny>, Bound<'py, PyAny>)>,
}

impl<'py> Offsets<'py> {
    pub(super) fn read(
        &mut self,
        py: Python<'py>,
        schema: &Arc<schema::Type>,
        name: &str,
        value: i64,
        unit: &TimeUnit,
        budget: &dyn Checkpoint,
    ) -> PyResult<i128> {
        let address = Arc::as_ptr(schema).addr();
        let found = if self.index.is_empty() {
            self.zones.iter().position(|(key, _)| {
                #[cfg(test)]
                {
                    self.probes += 1;
                }
                Arc::ptr_eq(key, schema)
            })
        } else {
            #[cfg(test)]
            {
                self.probes += 1;
            }
            self.index.get(&address).copied()
        };
        let index = if let Some(index) = found {
            index
        } else {
            let zone = if let Some(offset) = fixed(name) {
                Zone::Fixed(offset)
            } else {
                let name = input::unicode::from_utf8(py, name, budget)?;
                let module =
                    control::callback(py, Some(budget), || errors::module(py, c"zoneinfo"))?;
                let factory = control::callback(py, Some(budget), || {
                    errors::attribute(module.as_any(), c"ZoneInfo")
                })?;
                let zone = control::callback(py, Some(budget), || factory.call1((name,)))?;
                Zone::Named(zone)
            };
            self.zones
                .try_reserve(1)
                .map_err(|_| errors::memory_error(py))?;
            let next = self.zones.len();
            if next >= LINEAR_LIMIT {
                let promote = next == LINEAR_LIMIT;
                self.index
                    .try_reserve(if promote { LINEAR_LIMIT + 1 } else { 1 })
                    .map_err(|_| errors::memory_error(py))?;
                if promote {
                    for (slot, (key, _)) in self.zones.iter().enumerate() {
                        self.index.insert(Arc::as_ptr(key).addr(), slot);
                    }
                }
                self.index.insert(address, next);
            }
            self.zones.push((schema.clone(), zone));
            next
        };
        let zone = match &self.zones[index].1 {
            Zone::Fixed(offset) => return Ok(*offset),
            Zone::Named(zone) => zone,
        };
        if self.api.is_none() {
            self.api = Some(control::callback(py, Some(budget), || {
                let base = py.get_type::<PyDateTime>();
                Ok((
                    errors::attribute(base.as_any(), c"fromtimestamp")?,
                    errors::attribute(base.as_any(), c"utcoffset")?,
                ))
            })?);
        }
        let (from_timestamp, utc_offset) = self
            .api
            .as_ref()
            .ok_or_else(|| invalid(py, "Arrow timezone source API was not prepared"))?;
        let divisor = match unit {
            TimeUnit::Second => 1,
            TimeUnit::Millisecond => 1000,
            TimeUnit::Microsecond => 1_000_000,
            TimeUnit::Nanosecond => 1_000_000_000,
        };
        // Resolve the actual UTC second; no binary64 epoch rounding or
        // nanosecond loss is used for the final native calendar conversion.
        let seconds = value.div_euclid(divisor);
        let local = control::callback(py, Some(budget), || from_timestamp.call1((seconds, zone)))?;
        let offset = control::callback(py, Some(budget), || utc_offset.call1((local,)))?;
        let micros = input::delta(offset.cast::<PyDelta>()?);
        if micros.unsigned_abs() >= 86_400_000_000 {
            return Err(invalid(
                py,
                "Arrow UTC offset must be strictly within one day",
            ));
        }
        Ok(micros)
    }
}

fn fixed(name: &str) -> Option<i128> {
    if matches!(name, "UTC" | "Etc/UTC" | "GMT" | "Etc/GMT" | "Z") {
        return Some(0);
    }
    let bytes = name.as_bytes();
    if bytes.len() != 6 || !matches!(bytes[0], b'+' | b'-') || bytes[3] != b':' {
        return None;
    }
    let digits = [bytes[1], bytes[2], bytes[4], bytes[5]];
    if !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let hour = i128::from((bytes[1] - b'0') * 10 + bytes[2] - b'0');
    let minute = i128::from((bytes[4] - b'0') * 10 + bytes[5] - b'0');
    if hour >= 24 || minute >= 60 {
        return None;
    }
    let micros = (hour * 60 + minute) * 60_000_000;
    Some(if bytes[0] == b'-' { -micros } else { micros })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wide_schema_uses_one_index_lookup_per_cached_zone() {
        Python::initialize();
        Python::attach(|py| {
            let budget = control::Control::unlimited();
            for width in [1, 8, 16, 17, 128, 512] {
                let mut offsets = Offsets::default();
                let fields: Vec<_> = (0..width)
                    .map(|_| {
                        Arc::new(schema::Type::Timestamp(
                            TimeUnit::Second,
                            Some("UTC".into()),
                        ))
                    })
                    .collect();
                for row in 0..2 {
                    offsets.probes = 0;
                    for field in &fields {
                        let value = offsets
                            .read(py, field, "UTC", row, &TimeUnit::Second, &budget)
                            .unwrap();
                        assert_eq!(value, 0);
                    }
                    assert_eq!(offsets.zones.len(), width);
                    if width <= LINEAR_LIMIT {
                        assert_eq!(offsets.index.capacity(), 0);
                    } else {
                        assert_eq!(offsets.index.len(), width);
                        if row == 0 {
                            assert_eq!(
                                offsets.probes,
                                LINEAR_LIMIT * (LINEAR_LIMIT + 1) / 2 + width - LINEAR_LIMIT - 1
                            );
                        } else {
                            assert_eq!(offsets.probes, width);
                        }
                    }
                }
            }
        });
    }
}
