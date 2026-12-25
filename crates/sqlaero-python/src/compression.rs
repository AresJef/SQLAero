//! Immutable Python compression permissions backed by the shared native options.

use crate::{
    config::Argument,
    control::{Checkpoint, WORK_BYTES, checkpoint},
    errors,
};
use pyo3::exceptions::{PyOverflowError, PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyInt, PyList, PyString, PyTuple};
use sqlaero_core::transport::compression::{Algorithm, Algorithms, Options};
use sqlaero_core::transport::deadline::IoBudget;

/// Immutable connection-compression permissions. Supply algorithms explicitly
/// as CSV text, a finite list/tuple of names, or None for uncompressed only.
/// Names use ASCII trimming/case folding; input order is not a priority.
/// zstd_compression_level is an exact built-in int in 1..=22, default 3, even
/// when zstd is absent. Its getter is None when zstd is not permitted.
/// A configured permission set does not establish any negotiated connection.
#[pyclass(frozen, module = "sqlaero")]
pub(crate) struct Compression {
    options: Options,
    algorithms: Py<PyTuple>,
}

impl Compression {
    /// Copy only already prepared native data into connection setup.
    pub(crate) fn options(&self) -> Options {
        self.options
    }

    /// Materialize known native facts without public parsing or a transport
    /// owner. Connection caches an actual single-algorithm snapshot separately;
    /// an actual uncompressed connection is represented by None at that caller.
    pub(crate) fn from_options(py: Python<'_>, options: Options) -> PyResult<Self> {
        Ok(Self {
            options,
            algorithms: names_object(py, options.algorithms())?,
        })
    }
}

#[pymethods]
impl Compression {
    fn __reduce__(&self, py: Python<'_>) -> PyResult<()> {
        crate::py_util::no_pickle(py, "Compression objects cannot be pickled")
    }

    fn __reduce_ex__(&self, py: Python<'_>, _protocol: &Bound<'_, PyAny>) -> PyResult<()> {
        self.__reduce__(py)
    }

    #[new]
    #[pyo3(signature = (*, algorithms, zstd_compression_level=Argument::default()),
        text_signature = "(*, algorithms, zstd_compression_level=3)")]
    fn new(algorithms: &Bound<'_, PyAny>, zstd_compression_level: Argument<'_>) -> PyResult<Self> {
        let py = algorithms.py();
        let algorithms = parse_algorithms(algorithms, "algorithms", None)?;
        let level = level(zstd_compression_level.0.as_ref(), py)?;
        let options = Options::new(algorithms, level)
            .map_err(|message| errors::builtin_message::<PyValueError>(py, message))?;
        Self::from_options(py, options)
    }

    /// Normalized immutable permissions, cached as one tuple. Their stable
    /// canonical order does not select the negotiated algorithm's priority.
    #[getter]
    fn algorithms<'py>(&self, py: Python<'py>) -> Bound<'py, PyTuple> {
        self.algorithms.bind(py).clone()
    }

    /// Saved zstd level when zstd is permitted, otherwise None. Validation is
    /// still strict for every constructor call, including zlib/raw permissions.
    #[getter]
    fn zstd_compression_level(&self) -> Option<u8> {
        self.options
            .algorithms()
            .permits(Algorithm::Zstd)
            .then_some(self.options.zstd_level())
    }

    fn __repr__<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyString>> {
        let names = self.algorithms.bind(py).repr()?;
        let names = names.to_str()?;
        let text = if self.options.algorithms().permits(Algorithm::Zstd) {
            errors::message(
                py,
                format_args!(
                    "Compression(algorithms={names}, zstd_compression_level={})",
                    self.options.zstd_level()
                ),
            )?
        } else {
            errors::message(py, format_args!("Compression(algorithms={names})"))?
        };
        PyString::from_bytes(py, text.as_bytes())
    }
    fn __str__<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyString>> {
        self.__repr__(py)
    }
}

/// Share the class and shorthand boundary without constructing a Python
/// Compression wrapper for shorthand or reparsing a prepared class instance.
type Selection = (Options, Option<Py<Compression>>);
pub(crate) fn parse_optional(
    value: Option<&Bound<'_, PyAny>>,
    budget: Option<&IoBudget>,
) -> PyResult<Option<Selection>> {
    let Some(value) = value.filter(|value| !value.is_none()) else {
        return Ok(None);
    };
    if let Ok(config) = value.cast::<Compression>() {
        return Ok(Some((
            config.get().options(),
            Some(config.clone().unbind()),
        )));
    }
    Options::new(
        parse_algorithms(
            value,
            "compression",
            budget.map(|budget| budget as &dyn Checkpoint),
        )?,
        3,
    )
    .map(|options| Some((options, None)))
    .map_err(|message| errors::builtin_message::<PyValueError>(value.py(), message))
}

fn level(value: Option<&Bound<'_, PyAny>>, py: Python<'_>) -> PyResult<u8> {
    let Some(value) = value else {
        return Ok(3);
    };
    if !value.is_exact_instance_of::<PyInt>() {
        return Err(errors::builtin_message::<PyTypeError>(
            py,
            "zstd_compression_level must be an exact built-in int in 1..=22",
        ));
    }
    let range_error =
        || errors::builtin_message::<PyValueError>(py, "zstd_compression_level must be in 1..=22");
    let level = value.extract::<u8>().map_err(|error| {
        if error.is_instance_of::<PyOverflowError>(py) {
            range_error()
        } else {
            error
        }
    })?;
    if !(1..=22).contains(&level) {
        return Err(range_error());
    }
    Ok(level)
}

fn names_object(py: Python<'_>, algorithms: Algorithms) -> PyResult<Py<PyTuple>> {
    let mut values = Vec::new();
    values
        .try_reserve(3)
        .map_err(|_| errors::memory_error(py))?;
    for name in algorithms.names() {
        values.push(
            PyString::from_bytes(py, name.as_bytes())?
                .into_any()
                .unbind(),
        );
    }
    crate::py_util::tuple_from_ready_vec(py, values).map(Bound::unbind)
}

fn parse_algorithms(
    value: &Bound<'_, PyAny>,
    path: &str,
    budget: Option<&dyn Checkpoint>,
) -> PyResult<Algorithms> {
    let py = value.py();
    checkpoint(py, budget)?;
    if value.is_none() {
        return Ok(Algorithms::UNCOMPRESSED);
    }
    let mut algorithms = Algorithms::empty();
    if let Ok(text) = value.cast::<PyString>() {
        let text = text.to_str()?;
        let mut start = 0;
        let mut item = 0;
        for (chunk, bytes) in text.as_bytes().chunks(WORK_BYTES).enumerate() {
            for (position, byte) in bytes.iter().enumerate() {
                if *byte == b',' {
                    let end = chunk * WORK_BYTES + position;
                    algorithms =
                        algorithms.union(parse_name(py, &text[start..end], path, item, budget)?);
                    item += 1;
                    start = end + 1;
                }
            }
            checkpoint(py, budget)?;
        }
        algorithms = algorithms.union(parse_name(py, &text[start..], path, item, budget)?);
    } else if let Ok(list) = value.cast::<PyList>() {
        algorithms = parse_sequence(py, path, budget, list.len(), |index| list.get_item(index))?;
    } else if let Ok(tuple) = value.cast::<PyTuple>() {
        algorithms = parse_sequence(py, path, budget, tuple.len(), |index| tuple.get_item(index))?;
    } else {
        return Err(errors::builtin_format::<PyTypeError>(
            py,
            format_args!("{path} must be str, list or tuple of str, or None"),
        ));
    }
    checkpoint(py, budget)?;
    if algorithms.is_empty() {
        return Err(errors::builtin_format::<PyValueError>(
            py,
            format_args!("{path}: compression algorithms must not be empty"),
        ));
    }
    Ok(algorithms)
}

fn parse_sequence<'py>(
    py: Python<'py>,
    path: &str,
    budget: Option<&dyn Checkpoint>,
    length: usize,
    get_item: impl Fn(usize) -> PyResult<Bound<'py, PyAny>>,
) -> PyResult<Algorithms> {
    let mut algorithms = Algorithms::empty();
    for index in 0..length {
        if index.is_multiple_of(1024) {
            checkpoint(py, budget)?;
        }
        let value = get_item(index)?;
        let name = value.cast::<PyString>().map_err(|_| {
            errors::builtin_format::<PyTypeError>(py, format_args!("{path}[{index}] must be str"))
        })?;
        algorithms = algorithms.union(parse_name(py, name.to_str()?, path, index, budget)?);
    }
    Ok(algorithms)
}

/// Bound whitespace scans as well as large CSV/list walks. The shared core
/// remains the sole authority for accepted algorithm names and permissions.
fn parse_name(
    py: Python<'_>,
    name: &str,
    path: &str,
    index: usize,
    budget: Option<&dyn Checkpoint>,
) -> PyResult<Algorithms> {
    let bytes = name.as_bytes();
    let mut start = 0;
    let mut end = bytes.len();
    let mut work = 0;
    while start < end && bytes[start].is_ascii_whitespace() {
        start += 1;
        work += 1;
        if work == WORK_BYTES {
            checkpoint(py, budget)?;
            work = 0;
        }
    }
    while end > start && bytes[end - 1].is_ascii_whitespace() {
        end -= 1;
        work += 1;
        if work == WORK_BYTES {
            checkpoint(py, budget)?;
            work = 0;
        }
    }
    Algorithms::parse_name(&name[start..end]).map_err(|message| {
        errors::builtin_format::<PyValueError>(py, format_args!("{path}[{index}]: {message}"))
    })
}

/// Observe shared native preparation; this does not negotiate a connection.
#[pyfunction]
#[pyo3(signature = (value=None))]
pub(crate) fn _parse_compression<'py>(
    py: Python<'py>,
    value: Option<&Bound<'py, PyAny>>,
) -> PyResult<(Py<PyTuple>, u8)> {
    let options = parse_optional(value, None)?
        .map(|v| v.0)
        .unwrap_or_default();
    Ok((
        names_object(py, options.algorithms())?,
        options.zstd_level(),
    ))
}
