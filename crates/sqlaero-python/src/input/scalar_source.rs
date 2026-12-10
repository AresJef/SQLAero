//! The single extended scalar registry, shared by every output target.
//!
//! Primitive recognition remains inlined separately. This registry retains
//! source owners at the attached boundary; targets receive the acquired native
//! facts and never repeat Python/provider type selection.

use super::temporal::{date, delta};
use super::{ScalarTypes, numpy::NumpyScalar, pandas::PandasTemporal, primitive};
use crate::errors;
use pyo3::exceptions::PyTypeError;
use pyo3::prelude::*;
use pyo3::types::{PyDate, PyDateTime, PyDelta, PyInt, PyString, PyTime, PyTuple};
use sqlaero_transcode::value::ScalarRef;

/// Native scalar facts and borrowed standard values with separate readers.
pub(crate) enum Source<'a, 'py> {
    Native(ScalarRef<'a>),
    Decimal(&'a Bound<'py, PyAny>),
    StructTime(&'a Bound<'py, PyTuple>),
}

/// Recognized text, integer, or UUID facts for object keys.
pub(crate) enum KeySource<'a, 'py> {
    Text(&'a Bound<'py, PyString>),
    Signed(i64),
    Unsigned(u64),
    WideInteger(&'a Bound<'py, PyInt>),
    Uuid(u128),
}

/// Inspect only primitive storage, NumPy integers, and UUID sources.
#[inline(always)]
pub(crate) fn read_key<'a, 'py>(
    types: &ScalarTypes,
    value: &'a Bound<'py, PyAny>,
    budget: Option<&dyn crate::control::Checkpoint>,
) -> PyResult<Option<KeySource<'a, 'py>>> {
    match primitive::read(value)? {
        Some(primitive::Source::Text(value)) => return Ok(Some(KeySource::Text(value))),
        Some(primitive::Source::Native(ScalarRef::Signed(value))) => {
            return Ok(Some(KeySource::Signed(value)));
        }
        Some(primitive::Source::WideInteger { value, .. }) => {
            return Ok(Some(KeySource::WideInteger(value)));
        }
        Some(_) => return Ok(None),
        None => {}
    }
    if let Some(numpy) = types.numpy_types(value.py(), budget)?
        && let Some(integer) = numpy.read_integer(value)?
    {
        return Ok(match integer {
            NumpyScalar::Signed(value) => Some(KeySource::Signed(value)),
            NumpyScalar::Unsigned(value) => Some(KeySource::Unsigned(value)),
            _ => None,
        });
    }
    Ok(types.uuid_value(value, budget)?.map(KeySource::Uuid))
}

/// Read extended scalars, acquiring optional local offsets only on request.
pub(crate) fn read<'a, 'py>(
    types: &ScalarTypes,
    value: &'a Bound<'py, PyAny>,
    need_local_offset: bool,
    budget: Option<&dyn crate::control::Checkpoint>,
) -> PyResult<Option<Source<'a, 'py>>> {
    if let Some(source) = read_standard(types, value, need_local_offset, budget)? {
        return Ok(Some(source));
    }
    read_provider_or_subclass(types, value, need_local_offset, budget)
}

/// Read exact standard scalars before probing any external providers.
#[inline(always)]
pub(crate) fn read_standard<'a, 'py>(
    types: &ScalarTypes,
    value: &'a Bound<'py, PyAny>,
    need_local_offset: bool,
    budget: Option<&dyn crate::control::Checkpoint>,
) -> PyResult<Option<Source<'a, 'py>>> {
    let py = value.py();
    // SAFETY: ScalarTypes::new initializes the C API while attached. The
    // imported table retains its canonical type pointers for these reads.
    let api = unsafe { pyo3::ffi::PyDateTimeAPI().as_ref() }.ok_or_else(|| {
        errors::internal_state(py, "the datetime C API is unavailable after initialization")
    })?;
    let type_ptr = value.get_type_ptr();
    if type_ptr == api.DateTimeType {
        // SAFETY: the canonical datetime type pointer proves the exact type.
        let datetime = unsafe { value.cast_unchecked::<PyDateTime>() };
        return Ok(Some(Source::Native(types.read_datetime(datetime, budget)?)));
    }
    if type_ptr == api.DateType {
        // SAFETY: the canonical date type pointer proves the exact type.
        let date_value = unsafe { value.cast_unchecked::<PyDate>() };
        return Ok(Some(Source::Native(ScalarRef::Date(date(date_value)))));
    }
    if type_ptr == api.TimeType {
        // SAFETY: the canonical time type pointer proves the exact type.
        let time = unsafe { value.cast_unchecked::<PyTime>() };
        return Ok(Some(Source::Native(types.read_time(
            time,
            need_local_offset,
            budget,
        )?)));
    }
    if type_ptr == api.DeltaType {
        // SAFETY: the canonical timedelta type pointer proves the exact type.
        let duration = unsafe { value.cast_unchecked::<PyDelta>() };
        return Ok(Some(Source::Native(ScalarRef::Duration(delta(duration)))));
    }
    if type_ptr == types.decimal_type(py).as_type_ptr() {
        return Ok(Some(Source::Decimal(value)));
    }
    if type_ptr == types.struct_time.bind(py).as_type_ptr() {
        return Ok(Some(Source::StructTime(value.cast()?)));
    }
    Ok(None)
}

/// Discover loaded providers before trying standard scalar subclasses.
pub(crate) fn read_provider_or_subclass<'a, 'py>(
    types: &ScalarTypes,
    value: &'a Bound<'py, PyAny>,
    need_local_offset: bool,
    budget: Option<&dyn crate::control::Checkpoint>,
) -> PyResult<Option<Source<'a, 'py>>> {
    let py = value.py();
    let numpy = match types.numpy.get() {
        Some(numpy) => Some(numpy),
        None => types.numpy_types(py, budget)?,
    };
    if let Some(numpy) = numpy {
        let mut pandas = types.pandas.get();
        let mut missing = pandas.is_some_and(|types| types.is_missing(value));
        // The proven NumPy base rules out every registered scalar type. Only
        // then may a cached Pandas singleton skip the NumPy type-table scan.
        if missing && numpy.outside_numeric_base(&value.get_type()) {
            return Ok(Some(Source::Native(ScalarRef::Null)));
        }
        if let Some(facts) = numpy.read(value, budget)? {
            return Ok(Some(Source::Native(numpy_fact(py, facts)?)));
        }
        if pandas.is_none() {
            pandas = types.pandas_types(py, budget)?;
            missing = pandas.is_some_and(|types| types.is_missing(value));
        }
        if missing {
            return Ok(Some(Source::Native(ScalarRef::Null)));
        }
        // Pandas temporal facts win over standard datetime/timedelta ancestry.
        if let Some(pandas) = pandas
            && let Some(facts) = pandas.read_temporal(value, numpy, budget)?
        {
            return Ok(Some(Source::Native(pandas_fact(
                types,
                value,
                facts,
                need_local_offset,
                budget,
            )?)));
        }
    }
    if value.is_instance_of::<PyDateTime>() {
        Ok(Some(Source::Native(
            types.read_datetime(value.cast()?, budget)?,
        )))
    } else if value.is_instance_of::<PyDate>() {
        Ok(Some(Source::Native(ScalarRef::Date(date(
            value.cast::<PyDate>()?,
        )))))
    } else if value.is_instance_of::<PyTime>() {
        Ok(Some(Source::Native(types.read_time(
            value.cast()?,
            need_local_offset,
            budget,
        )?)))
    } else if value.is_instance_of::<PyDelta>() {
        Ok(Some(Source::Native(ScalarRef::Duration(delta(
            value.cast::<PyDelta>()?,
        )))))
    } else if super::actual_instance(value, types.decimal_type(py)) {
        Ok(Some(Source::Decimal(value)))
    } else {
        Ok(types
            .uuid_value(value, budget)?
            .map(|value| Source::Native(ScalarRef::Uuid(value))))
    }
}

fn pandas_fact(
    types: &ScalarTypes,
    owner: &Bound<'_, PyAny>,
    facts: PandasTemporal,
    need_local_offset: bool,
    budget: Option<&dyn crate::control::Checkpoint>,
) -> PyResult<ScalarRef<'static>> {
    let PandasTemporal {
        ticks,
        unit,
        multiplier,
        kind,
        aware,
    } = facts;
    Ok(if ticks == i64::MIN {
        ScalarRef::Null
    } else if aware {
        // UTC ticks retain source awareness for target admission, even when
        // the target has no use for the original local offset.
        let offset_micros = if need_local_offset {
            types.read_datetime_offset(owner.cast()?, budget)?
        } else {
            None
        };
        ScalarRef::UtcTicks {
            value: ticks,
            unit,
            multiplier,
            offset_micros,
        }
    } else {
        ScalarRef::Ticks {
            value: ticks,
            unit,
            multiplier,
            kind,
        }
    })
}

fn numpy_fact(py: Python<'_>, facts: NumpyScalar) -> PyResult<ScalarRef<'static>> {
    Ok(match facts {
        NumpyScalar::Signed(value) => ScalarRef::Signed(value),
        NumpyScalar::Unsigned(value) => ScalarRef::Unsigned(value),
        NumpyScalar::Float(value) => ScalarRef::Float(value),
        NumpyScalar::Bool(value) => ScalarRef::Boolean(value),
        NumpyScalar::Temporal {
            ticks,
            unit,
            multiplier,
            kind,
        } => {
            if ticks == i64::MIN {
                ScalarRef::Null
            } else if multiplier == 0 {
                return Err(errors::builtin_message::<PyTypeError>(
                    py,
                    "NumPy datetime unit multiplier must be positive",
                ));
            } else {
                ScalarRef::Ticks {
                    value: ticks,
                    unit,
                    multiplier,
                    kind,
                }
            }
        }
    })
}
