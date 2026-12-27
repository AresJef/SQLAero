#![deny(unsafe_code)]
//! Retry configuration and attempt boundaries; no implicit database replay.

use crate::{config::Argument, errors, py_util};
use pyo3::class::{PyTraverseError, PyVisit};
use pyo3::exceptions::{
    PyException, PyOSError, PyOverflowError, PyRuntimeError, PyTypeError, PyValueError,
};
use pyo3::prelude::*;
use pyo3::types::{PyBool, PyFloat, PyInt, PyList, PyTuple, PyType};
use sqlaero_core::retry::{Policy, Run};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU8, Ordering},
};
use std::time::{Duration, Instant};

fn entries<'py, T>(
    value: &Bound<'py, PyAny>,
    name: &str,
    validate: impl Fn(usize, Bound<'py, PyAny>) -> PyResult<T>,
) -> PyResult<Vec<T>> {
    let py = value.py();
    let tuple = if value.is_instance_of::<PyTuple>() || value.is_instance_of::<PyList>() {
        crate::py_util::snapshot_list_or_tuple(value, || {
            crate::errors::builtin_message::<PyTypeError>(py, "expected a tuple or list")
        })?
    } else {
        py_util::tuple_from_ready(py, [value.clone()])?
    };
    if tuple.is_empty() {
        return Err(errors::builtin_format::<PyValueError>(
            py,
            format_args!("{name} cannot be an empty collection"),
        ));
    }
    let mut values = Vec::new();
    values
        .try_reserve_exact(tuple.len())
        .map_err(|_| errors::memory_error(py))?;
    for (index, item) in tuple.iter().enumerate() {
        if index % 1024 == 0 {
            py.check_signals()?;
        }
        values.push(validate(index, item)?);
    }
    Ok(values)
}

/// Match all specified conditions against one exception. At least one condition is required.
#[pyclass(module = "sqlaero.retry")]
pub(crate) struct RetryRule {
    types: Option<Py<PyTuple>>,
    codes: Option<Py<PyTuple>>,
    numbers: Option<Vec<errors::SignedInteger>>,
}
impl RetryRule {
    fn matches(&self, py: Python<'_>, error: &PyErr) -> bool {
        if (self.types.is_none() && self.numbers.is_none())
            || !error.is_instance_of::<PyException>(py)
        {
            return false;
        }
        let types = self
            .types
            .as_ref()
            .is_none_or(|types| error.is_instance(py, types.bind(py).as_any()));
        let codes = self.numbers.as_ref().is_none_or(|codes| {
            error
                .value(py)
                .extract::<PyRef<'_, errors::SQLAeroError>>()
                .ok()
                .is_some_and(|error| error.code().is_some_and(|code| codes.contains(code)))
        });
        types && codes
    }
}
#[pymethods]
impl RetryRule {
    fn __reduce__(&self, py: Python<'_>) -> PyResult<()> {
        crate::py_util::no_pickle(py, "RetryRule objects cannot be pickled")
    }

    fn __reduce_ex__(&self, py: Python<'_>, _protocol: &Bound<'_, PyAny>) -> PyResult<()> {
        self.__reduce__(py)
    }

    #[new]
    #[pyo3(signature=(*,error_types=None,error_codes=None))]
    fn new(
        py: Python<'_>,
        error_types: Option<&Bound<'_, PyAny>>,
        error_codes: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<Self> {
        let types = error_types
            .map(|value| {
                let values = entries(value, "error_types", |index, item| {
                    let valid = item.cast::<PyType>().is_ok_and(|typ| {
                        typ.is_subclass_of::<PyException>().unwrap_or(false)
                    });
                    if !valid {
                        return Err(errors::builtin_format::<PyTypeError>(
                            py,
                            format_args!(
                                "error_types[{index}] must be an Exception subclass, excluding control-flow BaseException classes"
                            ),
                        ));
                    }
                    Ok(item.unbind())
                })?;
                py_util::tuple_from_ready_vec(py, values).map(Bound::unbind)
            })
            .transpose()?;
        let numbers = error_codes
            .map(|value| {
                entries(value, "error_codes", |index, item| {
                    if !item.is_instance_of::<PyInt>() || item.is_instance_of::<PyBool>() {
                        return Err(errors::builtin_format::<PyTypeError>(
                            py,
                            format_args!("error_codes[{index}] must be int or IntEnum, not bool"),
                        ));
                    }
                    errors::SignedInteger::from_python(&item)
                })
            })
            .transpose()?;
        if types.is_none() && numbers.is_none() {
            return Err(crate::errors::builtin_message::<PyValueError>(
                py,
                "at least one of error_types or error_codes must be provided",
            ));
        }
        let codes = numbers
            .as_ref()
            .map(|values| {
                crate::py_util::tuple_from_values(
                    py,
                    values.iter().enumerate().map(|(index, value)| {
                        if index % 1024 == 0 {
                            py.check_signals()?;
                        }
                        value.to_python(py).map(Bound::into_any)
                    }),
                )
                .map(Bound::unbind)
            })
            .transpose()?;
        Ok(Self {
            types,
            codes,
            numbers,
        })
    }
    /// Normalized immutable exception classes, or None when not constrained.
    #[getter]
    fn error_types(&self, py: Python<'_>) -> Option<Py<PyTuple>> {
        self.types.as_ref().map(|value| value.clone_ref(py))
    }
    /// Normalized plain integer codes, or None when not constrained.
    #[getter]
    fn error_codes(&self, py: Python<'_>) -> Option<Py<PyTuple>> {
        self.codes.as_ref().map(|value| value.clone_ref(py))
    }
    fn __traverse__(&self, visit: PyVisit<'_>) -> Result<(), PyTraverseError> {
        visit.call(&self.types)?;
        visit.call(&self.codes)
    }
    fn __clear__(&mut self) {
        self.types = None;
        self.codes = None;
        self.numbers = None;
    }
}

fn numeric(
    py: Python<'_>,
    value: &Argument<'_>,
    name: &str,
    default: f64,
) -> PyResult<(f64, Py<PyAny>)> {
    let original = value.0.as_ref().map_or_else(
        || py_util::float_f64(py, default).map(Bound::into_any),
        |value| Ok(value.clone()),
    )?;
    if !original.is_exact_instance_of::<PyInt>() && !original.is_exact_instance_of::<PyFloat>() {
        return Err(crate::errors::builtin_format::<PyTypeError>(
            py,
            format_args!("{name} must be a built-in int or float, not bool"),
        ));
    }
    let number = if original.is_exact_instance_of::<PyFloat>() {
        py_util::float_native(&original)?
    } else {
        original.extract::<f64>().map_err(|error| {
            if error.is_instance_of::<PyOverflowError>(py) {
                crate::errors::builtin_format::<PyValueError>(
                    py,
                    format_args!("{name} cannot be represented safely"),
                )
            } else {
                error
            }
        })?
    };
    if !number.is_finite() || number < 0.0 {
        return Err(crate::errors::builtin_format::<PyValueError>(
            py,
            format_args!("{name} must be finite and nonnegative"),
        ));
    }
    Ok((number, original.unbind()))
}

/// Reusable immutable retry configuration. Each iteration owns fresh native
/// count/backoff state. The caller owns connection replacement and replay safety.
#[pyclass(module = "sqlaero.retry")]
pub(crate) struct Retry {
    rules: Option<Py<PyTuple>>,
    policy: Policy,
    maximum: Option<u64>,
    interval: Py<PyAny>,
    multiplier: Py<PyAny>,
    cap: Py<PyAny>,
    jitter: bool,
}
impl Retry {
    fn matches(&self, py: Python<'_>, error: &PyErr) -> PyResult<bool> {
        let rules = self.rules.as_ref().ok_or_else(|| {
            crate::errors::builtin_message::<PyRuntimeError>(py, "retry configuration was released")
        })?;
        for rule in rules.bind(py).iter() {
            if rule.extract::<PyRef<'_, RetryRule>>()?.matches(py, error) {
                return Ok(true);
            }
        }
        Ok(false)
    }
}
#[pymethods]
impl Retry {
    fn __reduce__(&self, py: Python<'_>) -> PyResult<()> {
        crate::py_util::no_pickle(py, "Retry objects cannot be pickled")
    }

    fn __reduce_ex__(&self, py: Python<'_>, _protocol: &Bound<'_, PyAny>) -> PyResult<()> {
        self.__reduce__(py)
    }

    #[new]
    #[pyo3(signature=(*rules,max_attempts=Argument::default(),wait_interval=Argument::default(),wait_multiplier=Argument::default(),max_wait_interval=Argument::default(),wait_jitter=Argument::default()))]
    #[pyo3(
        text_signature = "(*rules, max_attempts=3, wait_interval=1.0, wait_multiplier=1.0, max_wait_interval=10.0, wait_jitter=False)"
    )]
    fn new(
        py: Python<'_>,
        rules: &Bound<'_, PyTuple>,
        max_attempts: Argument<'_>,
        wait_interval: Argument<'_>,
        wait_multiplier: Argument<'_>,
        max_wait_interval: Argument<'_>,
        wait_jitter: Argument<'_>,
    ) -> PyResult<Self> {
        if rules.is_empty() {
            return Err(crate::errors::builtin_message::<PyValueError>(
                py,
                "Retry requires at least one RetryRule",
            ));
        }
        for (index, rule) in rules.iter().enumerate() {
            if index % 1024 == 0 {
                py.check_signals()?;
            }
            if !rule.is_instance_of::<RetryRule>() {
                return Err(crate::errors::builtin_format::<PyTypeError>(
                    py,
                    format_args!("rules[{index}] must be RetryRule"),
                ));
            }
        }
        let maximum = match max_attempts.0.as_ref() {
            None => Some(3),
            Some(value) if value.is_none() => None,
            Some(value) if value.is_exact_instance_of::<PyInt>() => {
                let maximum = value.extract::<u64>().map_err(|error| {
                    if error.is_instance_of::<PyOverflowError>(py) {
                        crate::errors::builtin_message::<PyValueError>(
                            py,
                            "max_attempts must be 1..2**64-1, or None for unlimited attempts",
                        )
                    } else {
                        error
                    }
                })?;
                if maximum == 0 {
                    return Err(crate::errors::builtin_message::<PyValueError>(
                        py,
                        "max_attempts must be 1..2**64-1, or None for unlimited attempts",
                    ));
                }
                Some(maximum)
            }
            _ => {
                return Err(crate::errors::builtin_message::<PyTypeError>(
                    py,
                    "max_attempts must be a built-in int or None, not bool",
                ));
            }
        };
        let (initial, interval) = numeric(py, &wait_interval, "wait_interval", 1.0)?;
        let (factor, multiplier) = numeric(py, &wait_multiplier, "wait_multiplier", 1.0)?;
        let (limit, cap) = numeric(py, &max_wait_interval, "max_wait_interval", 10.0)?;
        let policy = Policy::new(maximum, initial, factor, limit).map_err(|name| {
            crate::errors::builtin_format::<PyValueError>(
                py,
                format_args!("{name} is outside its supported finite timing range"),
            )
        })?;
        let jitter = wait_jitter.0.as_ref().map_or(Ok(false), |value| {
            crate::config::boolean(value, "wait_jitter")
        })?;
        Ok(Self {
            rules: Some(rules.clone().unbind()),
            policy,
            maximum,
            interval,
            multiplier,
            cap,
            jitter,
        })
    }
    /// Immutable rule tuple. Rules are ORed; each rule combines its conditions with AND.
    #[getter]
    fn rules(&self, py: Python<'_>) -> Option<Py<PyTuple>> {
        self.rules.as_ref().map(|value| value.clone_ref(py))
    }
    /// Maximum attempts including the first, or None for no count limit.
    #[getter]
    fn max_attempts(&self) -> Option<u64> {
        self.maximum
    }
    /// Initial nonnegative waiting seconds; the first attempt never waits.
    #[getter]
    fn wait_interval(&self, py: Python<'_>) -> Py<PyAny> {
        self.interval.clone_ref(py)
    }
    /// Finite multiplier at least one; jitter does not alter its base sequence.
    #[getter]
    fn wait_multiplier(&self, py: Python<'_>) -> Py<PyAny> {
        self.multiplier.clone_ref(py)
    }
    /// Mandatory finite waiting cap, applied even to fixed/first-retry delays.
    #[getter]
    fn max_wait_interval(&self, py: Python<'_>) -> Py<PyAny> {
        self.cap.clone_ref(py)
    }
    /// Whether each actual delay is sampled uniformly from zero to its capped base.
    #[getter]
    fn wait_jitter(&self) -> bool {
        self.jitter
    }
    fn __aiter__(slf: PyRef<'_, Self>) -> PyResult<Py<PyAny>> {
        let py = slf.py();
        Ok(crate::async_bridge::hook(py, b"_attempts")?
            .call1((crate::py_util::py_new(py, Self::__iter__(slf))?,))?
            .unbind())
    }
    fn __iter__(slf: PyRef<'_, Self>) -> RetryIterator {
        let state = Arc::new(Mutex::new(slf.policy.run()));
        RetryIterator {
            owner: Some(slf.into()),
            state,
        }
    }
    fn __traverse__(&self, visit: PyVisit<'_>) -> Result<(), PyTraverseError> {
        visit.call(&self.rules)?;
        visit.call(&self.interval)?;
        visit.call(&self.multiplier)?;
        visit.call(&self.cap)
    }
    fn __clear__(&mut self) {
        self.rules = None;
    }
}

fn lock<'a>(py: Python<'_>, state: &'a Mutex<Run>) -> PyResult<std::sync::MutexGuard<'a, Run>> {
    state.lock().map_err(|error| {
        drop(error);
        crate::errors::builtin_message::<PyRuntimeError>(py, "retry traversal state is unavailable")
    })
}
fn sample(py: Python<'_>, seconds: f64, jitter: bool) -> PyResult<f64> {
    if seconds == 0.0 {
        return Ok(0.0);
    }
    let seconds = if jitter {
        let mut bytes = [0; 8];
        getrandom::fill(&mut bytes).map_err(|error| {
            crate::errors::builtin_format::<PyOSError>(py, format_args!("{error}"))
        })?;
        let fraction = (u64::from_ne_bytes(bytes) >> 11) as f64 / ((1u64 << 53) - 1) as f64;
        seconds * fraction
    } else {
        seconds
    };
    Ok(seconds)
}
fn wait(py: Python<'_>, seconds: f64) -> PyResult<()> {
    let duration = Duration::try_from_secs_f64(seconds).map_err(|_| {
        crate::errors::builtin_message::<PyValueError>(
            py,
            "retry delay cannot be represented safely",
        )
    })?;
    let start = Instant::now();
    while let Some(remaining) = duration.checked_sub(start.elapsed()) {
        if remaining.is_zero() {
            break;
        }
        py.detach(|| {
            std::thread::sleep(remaining.min(sqlaero_core::transport::deadline::CONTROL_INTERVAL))
        });
        py.check_signals()?;
    }
    Ok(())
}
/// Internal iterator; it owns only this traversal, never another traversal's state.
#[pyclass(name = "_RetryIterator", module = "sqlaero._sqlaero")]
pub(crate) struct RetryIterator {
    owner: Option<Py<Retry>>,
    state: Arc<Mutex<Run>>,
}
#[pymethods]
impl RetryIterator {
    fn __reduce__(&self, py: Python<'_>) -> PyResult<()> {
        crate::py_util::no_pickle(py, "_RetryIterator objects cannot be pickled")
    }

    fn __reduce_ex__(&self, py: Python<'_>, _protocol: &Bound<'_, PyAny>) -> PyResult<()> {
        self.__reduce__(py)
    }

    fn __iter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }
    fn __next__(&self, py: Python<'_>) -> PyResult<Option<RetryAttempt>> {
        let Some((attempt, delay)) = self.next_attempt(py)? else {
            return Ok(None);
        };
        wait(py, delay).inspect_err(|_| {
            let _ = self._cancel(py);
        })?;
        Ok(Some(attempt))
    }
    fn _cancel(&self, py: Python<'_>) -> PyResult<()> {
        lock(py, &self.state)?.cancel();
        Ok(())
    }
    fn _next_attempt<'py>(&self, py: Python<'py>) -> PyResult<Option<Bound<'py, PyTuple>>> {
        let Some((attempt, delay)) = self.next_attempt(py)? else {
            return Ok(None);
        };
        (|| {
            let attempt = py_util::bound_new(py, attempt)?.into_any();
            let delay = py_util::float_f64(py, delay)?.into_any();
            py_util::tuple_from_ready(py, [attempt, delay]).map(Some)
        })()
        .inspect_err(|_| {
            let _ = self._cancel(py);
        })
    }
    fn __traverse__(&self, visit: PyVisit<'_>) -> Result<(), PyTraverseError> {
        visit.call(&self.owner)
    }
    fn __clear__(&mut self) {
        self.owner = None;
    }
}

impl RetryIterator {
    fn next_attempt(&self, py: Python<'_>) -> PyResult<Option<(RetryAttempt, f64)>> {
        let owner = self.owner.as_ref().ok_or_else(|| {
            crate::errors::builtin_message::<PyRuntimeError>(py, "retry traversal was released")
        })?;
        let begun = lock(py, &self.state)?.begin();
        let delay = begun
            .map_err(|message| crate::errors::builtin_message::<PyRuntimeError>(py, message))?;
        let Some(delay) = delay else {
            return Ok(None);
        };
        let seconds = sample(py, delay, owner.borrow(py).jitter).inspect_err(|_| {
            let _ = self._cancel(py);
        })?;
        Ok(Some((
            RetryAttempt {
                owner: Some(owner.clone_ref(py)),
                state: Arc::clone(&self.state),
                phase: AtomicU8::new(FRESH),
            },
            seconds,
        )))
    }
}

/// Suppress only matching exceptions with attempts remaining. Final errors and cancellation propagate.
#[pyclass(module = "sqlaero.retry")]
pub(crate) struct RetryAttempt {
    owner: Option<Py<Retry>>,
    state: Arc<Mutex<Run>>,
    phase: AtomicU8,
}
const FRESH: u8 = 0;
const SYNC_ENTERED: u8 = 1;
const ASYNC_ENTERED: u8 = 2;
const FINISHED: u8 = 3;
#[pymethods]
impl RetryAttempt {
    fn __reduce__(&self, py: Python<'_>) -> PyResult<()> {
        crate::py_util::no_pickle(py, "RetryAttempt objects cannot be pickled")
    }

    fn __reduce_ex__(&self, py: Python<'_>, _protocol: &Bound<'_, PyAny>) -> PyResult<()> {
        self.__reduce__(py)
    }

    fn __enter__(slf: PyRef<'_, Self>) -> PyResult<PyRef<'_, Self>> {
        slf.enter_mode(slf.py(), false)?;
        Ok(slf)
    }
    /// Enter one asynchronous retry attempt.
    fn __aenter__<'py>(slf: &Bound<'py, Self>) -> PyResult<Bound<'py, PyAny>> {
        AttemptFlow {
            attempt: slf.clone().unbind(),
            value: None,
        }
        .drive(slf.py())
    }
    /// Suppress a matching exception only when another retry remains. Cancellation propagates.
    #[pyo3(signature = (typ, value, traceback, /))]
    fn __aexit__<'py>(
        slf: &Bound<'py, Self>,
        typ: &Bound<'py, PyAny>,
        value: &Bound<'py, PyAny>,
        traceback: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let _ = (typ, traceback);
        AttemptFlow {
            attempt: slf.clone().unbind(),
            value: Some(value.clone().unbind()),
        }
        .drive(slf.py())
    }
    /// Suppress a matching exception only when another retry remains. Cancellation propagates.
    #[pyo3(signature = (typ, value, traceback, /))]
    fn __exit__(
        &self,
        py: Python<'_>,
        typ: &Bound<'_, PyAny>,
        value: &Bound<'_, PyAny>,
        traceback: &Bound<'_, PyAny>,
    ) -> PyResult<bool> {
        let _ = (typ, traceback);
        self.exit_mode(py, value, false)
    }
    fn __traverse__(&self, visit: PyVisit<'_>) -> Result<(), PyTraverseError> {
        visit.call(&self.owner)
    }
    fn __clear__(&mut self) {
        self.owner = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pyo3::exceptions::PyValueError;

    #[test]
    fn t8_cleared_rule_releases_codes_and_never_matches() {
        Python::initialize();
        Python::attach(|py| {
            let types = PyTuple::new(py, [py.get_type::<PyValueError>()]).unwrap();
            let codes = PyTuple::new(py, [42]).unwrap();
            let mut rule = RetryRule::new(py, Some(types.as_any()), Some(codes.as_any())).unwrap();
            rule.__clear__();
            assert!(rule.types.is_none() && rule.codes.is_none() && rule.numbers.is_none());
            assert!(!rule.matches(py, &PyValueError::new_err("unmatched")));
        });
    }

    #[test]
    fn t8_released_retry_iterator_leaves_the_first_attempt_unreserved() {
        Python::initialize();
        Python::attach(|py| {
            let types = PyTuple::new(py, [py.get_type::<PyValueError>()]).unwrap();
            let rule = RetryRule::new(py, Some(types.as_any()), None).unwrap();
            let rules = PyTuple::new(py, [Py::new(py, rule).unwrap()]).unwrap();
            let retry = Retry::new(
                py,
                &rules,
                Argument::default(),
                Argument::default(),
                Argument::default(),
                Argument::default(),
                Argument::default(),
            )
            .unwrap();
            let mut iterator = RetryIterator {
                state: Arc::new(Mutex::new(retry.policy.run())),
                owner: Some(Py::new(py, retry).unwrap()),
            };
            iterator.__clear__();
            let Err(error) = iterator.__next__(py) else {
                panic!("released iterator must fail");
            };
            assert!(error.is_instance_of::<PyRuntimeError>(py));
            assert_eq!(
                error.value(py).str().unwrap().to_str().unwrap(),
                "retry traversal was released"
            );
            assert_eq!(lock(py, &iterator.state).unwrap().begin(), Ok(Some(0.0)));
        });
    }
}

impl RetryAttempt {
    fn enter_mode(&self, py: Python<'_>, asynchronous: bool) -> PyResult<()> {
        let mode = if asynchronous {
            ASYNC_ENTERED
        } else {
            SYNC_ENTERED
        };
        if self
            .phase
            .compare_exchange(FRESH, mode, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(crate::errors::builtin_message::<PyRuntimeError>(
                py,
                "RetryAttempt can be entered only once",
            ));
        }
        Ok(())
    }
    fn exit_mode(
        &self,
        py: Python<'_>,
        value: &Bound<'_, PyAny>,
        asynchronous: bool,
    ) -> PyResult<bool> {
        let mode = if asynchronous {
            ASYNC_ENTERED
        } else {
            SYNC_ENTERED
        };
        if self
            .phase
            .compare_exchange(mode, FINISHED, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return Err(crate::errors::builtin_message::<PyRuntimeError>(
                py,
                "RetryAttempt has no active context to exit",
            ));
        }
        let matched = if value.is_none() {
            false
        } else {
            let owner = self.owner.as_ref().ok_or_else(|| {
                crate::errors::builtin_message::<PyRuntimeError>(py, "retry attempt was released")
            })?;
            owner
                .borrow(py)
                .matches(py, &PyErr::from_value(value.clone()))?
        };
        let finished = lock(py, &self.state)?.finish(matched);
        finished.map_err(|message| crate::errors::builtin_message::<PyRuntimeError>(py, message))
    }
}
struct AttemptFlow {
    attempt: Py<RetryAttempt>,
    value: Option<Py<PyAny>>,
}
crate::async_bridge::stepper!(AttemptStep, AttemptFlow, attempt, value);
pub(crate) fn prewarm(py: Python<'_>) -> PyResult<()> {
    crate::class_type::<AttemptStep>(py)?;
    Ok(())
}
impl AttemptFlow {
    fn advance(
        &mut self,
        py: Python<'_>,
        _reply: &Bound<'_, PyAny>,
        _error: Option<PyErr>,
    ) -> crate::async_bridge::Step {
        let attempt = self.attempt.bind(py).try_borrow()?;
        if let Some(value) = &self.value {
            let matched = attempt.exit_mode(py, value.bind(py), true)?;
            return Ok((
                true,
                crate::py_util::bool_obj(py, matched)?.into_any().unbind(),
            ));
        }
        attempt.enter_mode(py, true)?;
        Ok((true, self.attempt.clone_ref(py).into_any()))
    }
}
