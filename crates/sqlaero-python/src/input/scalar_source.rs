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

/// The native scalar cases that finish before any optional provider lookup.
pub(super) fn precedes_providers(types: &ScalarTypes, value: &Bound<'_, PyAny>) -> PyResult<bool> {
    Ok(primitive::is_primitive_literal(value, false, true)
        || Standard::exact(types, value)?.is_some())
}

/// Test the remaining scalar admission order without executing value readers.
pub(super) fn provider_or_subclass_precedes_enum(
    types: &ScalarTypes,
    value: &Bound<'_, PyAny>,
    budget: &dyn crate::control::Checkpoint,
) -> PyResult<bool> {
    Ok(provider_or_subclass::<true>(types, value, false, Some(budget))?.is_some())
}

enum Standard {
    DateTime,
    Date,
    Time,
    Delta,
    Decimal,
    StructTime,
}

impl Standard {
    #[inline(always)]
    fn exact(types: &ScalarTypes, value: &Bound<'_, PyAny>) -> PyResult<Option<Self>> {
        let py = value.py();
        // SAFETY: ScalarTypes::new initializes the C API while attached.
        // The imported table retains its canonical type pointers.
        let api = unsafe { pyo3::ffi::PyDateTimeAPI().as_ref() }.ok_or_else(|| {
            errors::builtin_message::<pyo3::exceptions::PyRuntimeError>(
                py,
                "the datetime C API is unavailable after initialization",
            )
        })?;
        let typ = value.get_type_ptr();
        Ok(Some(if typ == api.DateTimeType {
            Self::DateTime
        } else if typ == api.DateType {
            Self::Date
        } else if typ == api.TimeType {
            Self::Time
        } else if typ == api.DeltaType {
            Self::Delta
        } else if typ == types.decimal_type(py).as_type_ptr() {
            Self::Decimal
        } else if typ == types.struct_time.bind(py).as_type_ptr() {
            Self::StructTime
        } else {
            return Ok(None);
        }))
    }

    fn subclass(types: &ScalarTypes, value: &Bound<'_, PyAny>) -> Option<Self> {
        Some(if value.is_instance_of::<PyDateTime>() {
            Self::DateTime
        } else if value.is_instance_of::<PyDate>() {
            Self::Date
        } else if value.is_instance_of::<PyTime>() {
            Self::Time
        } else if value.is_instance_of::<PyDelta>() {
            Self::Delta
        } else if super::actual_instance(value, types.decimal_type(value.py())) {
            Self::Decimal
        } else {
            return None;
        })
    }

    #[inline(always)]
    fn read<'a, 'py>(
        self,
        types: &ScalarTypes,
        value: &'a Bound<'py, PyAny>,
        need_local_offset: bool,
        budget: Option<&dyn crate::control::Checkpoint>,
    ) -> PyResult<Source<'a, 'py>> {
        // SAFETY: Both constructors establish the corresponding CPython
        // type or real subtype, and the live owner retains its base storage.
        let native = unsafe {
            match self {
                Self::DateTime => types.read_datetime(value.cast_unchecked(), budget)?,
                Self::Date => ScalarRef::Date(date(value.cast_unchecked::<PyDate>())),
                Self::Time => types.read_time(value.cast_unchecked(), need_local_offset, budget)?,
                Self::Delta => ScalarRef::Duration(delta(value.cast_unchecked())),
                Self::Decimal => return Ok(Source::Decimal(value)),
                Self::StructTime => return Ok(Source::StructTime(value.cast()?)),
            }
        };
        Ok(Source::Native(native))
    }
}

/// Read exact standard scalars before probing any external providers.
#[inline(always)]
pub(crate) fn read_standard<'a, 'py>(
    types: &ScalarTypes,
    value: &'a Bound<'py, PyAny>,
    need_local_offset: bool,
    budget: Option<&dyn crate::control::Checkpoint>,
) -> PyResult<Option<Source<'a, 'py>>> {
    Standard::exact(types, value)?
        .map(|kind| kind.read(types, value, need_local_offset, budget))
        .transpose()
}

/// Discover loaded providers before trying standard scalar subclasses.
pub(crate) fn read_provider_or_subclass<'a, 'py>(
    types: &ScalarTypes,
    value: &'a Bound<'py, PyAny>,
    need_local_offset: bool,
    budget: Option<&dyn crate::control::Checkpoint>,
) -> PyResult<Option<Source<'a, 'py>>> {
    provider_or_subclass::<false>(types, value, need_local_offset, budget)
}

fn provider_or_subclass<'a, 'py, const PROBE: bool>(
    types: &ScalarTypes,
    value: &'a Bound<'py, PyAny>,
    need_local_offset: bool,
    budget: Option<&dyn crate::control::Checkpoint>,
) -> PyResult<Option<Source<'a, 'py>>> {
    // Probe callers only use presence. The marker never reaches a consumer.
    const QUALIFIED: Option<Source<'_, '_>> = Some(Source::Native(ScalarRef::Null));
    let py = value.py();
    let mut pandas_available = false;
    for attempt in 0..2 {
        let Some(numpy) = types.numpy_types(py, budget)? else {
            break;
        };
        if PROBE {
            if numpy.recognizes_scalar(value) {
                return Ok(QUALIFIED);
            }
        } else if let Some(facts) = numpy.read(value, budget)? {
            return Ok(Some(Source::Native(numpy_fact(py, facts)?)));
        }
        let current = types.pandas_types(py, &numpy, budget)?;
        // A readiness descriptor can replace NumPy after the initial read.
        // Retry the pair once, never consume a stale temporal reader.
        if current.is_none() && !types.numpy_current(&super::module_dict(py), &numpy)? {
            if attempt == 0 {
                crate::control::checkpoint(py, budget)?;
                continue;
            }
            return Err(errors::builtin_message::<PyTypeError>(
                py,
                "NumPy exports changed during Pandas preparation",
            ));
        }
        pandas_available = current.is_some();
        // Retained scalar identities still describe existing values after a
        // reload. Never use the first catalog to qualify a new class.
        let first = types
            .pandas
            .entry
            .get()
            .map(|entry| &entry.types)
            .filter(|first| {
                current
                    .as_deref()
                    .is_some_and(|current| !std::ptr::eq(current, *first))
            });
        for pandas in current.as_deref().into_iter().chain(first) {
            if pandas.is_missing(value) {
                return Ok(Some(Source::Native(ScalarRef::Null)));
            }
            // Pandas temporal facts win over standard datetime/timedelta ancestry.
            if PROBE {
                if pandas.recognizes_temporal(value) {
                    return Ok(QUALIFIED);
                }
            } else if let Some(facts) = pandas.read_temporal(value, &numpy, budget)? {
                return Ok(Some(Source::Native(pandas_fact(
                    types,
                    value,
                    facts,
                    need_local_offset,
                    budget,
                )?)));
            }
        }
        break;
    }
    if !pandas_available
        && let Some(first) = types.pandas.entry.get()
        && (first.types.is_missing(value) || first.types.recognizes_temporal(value))
    {
        if PROBE {
            return Ok(QUALIFIED);
        }
        return Err(errors::builtin_message::<PyTypeError>(
            py,
            "Pandas scalar requires a ready pandas and numpy provider",
        ));
    }
    if let Some(kind) = Standard::subclass(types, value) {
        if PROBE {
            Ok(QUALIFIED)
        } else {
            kind.read(types, value, need_local_offset, budget).map(Some)
        }
    } else if PROBE {
        Ok(types
            .is_uuid(value, budget)?
            .then_some(Source::Native(ScalarRef::Null)))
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
