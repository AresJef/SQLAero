//! Explicit caller-owned SQL conversion, confined to the Python boundary.

use super::text;
use crate::control::{self, Checkpoint};
use crate::errors;
use crate::py_util::{once_try_init, provider_key};
use pyo3::class::gc::{PyTraverseError, PyVisit};
use pyo3::exceptions::{PyRuntimeError, PyTypeError};
use pyo3::prelude::*;
use pyo3::types::PyString;
use sqlaero_core::bind::{
    Context,
    template::{Compiler, SpliceBoundary},
    writer,
};
use sqlaero_core::error::ClientErrorCode;
use std::cell::Cell;
use std::collections::HashSet;
use std::sync::OnceLock;

/// Use trusted SQL text for text binding and local previews.
/// Native prepared execution rejects this wrapper before calling converter.
#[pyclass(module = "sqlaero", generic)]
pub(crate) struct CustomEscape {
    value: Option<Py<PyAny>>,
    converter: Option<Py<PyAny>>,
}

#[pymethods]
impl CustomEscape {
    fn __reduce__(&self, py: Python<'_>) -> PyResult<()> {
        crate::py_util::no_pickle(py, "CustomEscape objects cannot be pickled")
    }

    fn __reduce_ex__(&self, py: Python<'_>, _protocol: &Bound<'_, PyAny>) -> PyResult<()> {
        self.__reduce__(py)
    }

    #[new]
    fn new(value: Py<PyAny>, converter: Bound<'_, PyAny>) -> PyResult<Self> {
        if !converter.is_callable() {
            return Err(errors::builtin_message::<PyTypeError>(
                converter.py(),
                "CustomEscape converter must be callable",
            ));
        }
        Ok(Self {
            value: Some(value),
            converter: Some(converter.unbind()),
        })
    }

    /// The original payload, kept alive without copying or conversion.
    #[getter]
    fn value(&self, py: Python<'_>) -> Py<PyAny> {
        self.value
            .as_ref()
            .map_or_else(|| py.None(), |value| value.clone_ref(py))
    }

    /// The original callable, kept alive without inspecting its signature.
    #[getter]
    fn converter(&self, py: Python<'_>) -> Py<PyAny> {
        self.converter
            .as_ref()
            .map_or_else(|| py.None(), |value| value.clone_ref(py))
    }

    fn __repr__(&self) -> &'static str {
        "CustomEscape(...)"
    }

    fn __traverse__(&self, visit: PyVisit<'_>) -> Result<(), PyTraverseError> {
        visit.call(&self.value)?;
        visit.call(&self.converter)
    }

    fn __clear__(&mut self) {
        self.value = None;
        self.converter = None;
    }
}

struct Converted {
    slot: usize,
    source: Py<CustomEscape>,
    text: Py<PyString>,
}

/// Only a row that might be rebound retains its per-position results.
#[derive(Default)]
pub(crate) struct Conversions {
    values: Vec<Converted>,
    replay: Option<usize>,
}

impl Conversions {
    pub(crate) fn traverse(&self, visit: &PyVisit<'_>) -> Result<(), PyTraverseError> {
        for converted in &self.values {
            visit.call(&converted.source)?;
            visit.call(&converted.text)?;
        }
        Ok(())
    }

    /// Release a completed row's results before advancing to the next row.
    pub(crate) fn finish_row(&mut self) {
        if self.values.capacity() != 0 {
            self.values = Vec::new();
        }
    }

    pub(crate) fn begin_replay(&mut self) {
        self.replay = Some(0);
    }

    pub(crate) fn finish_replay(&mut self, py: Python<'_>) -> PyResult<()> {
        if self.replay.take() == Some(self.values.len()) {
            Ok(())
        } else {
            Err(previous_position_changed(py))
        }
    }

    pub(crate) fn convert<'py>(
        &mut self,
        slot: usize,
        source: &Bound<'py, CustomEscape>,
        budget: &dyn Checkpoint,
    ) -> PyResult<Bound<'py, PyString>> {
        let py = source.py();
        if let Some(next) = &mut self.replay {
            let prior = self
                .values
                .get(*next)
                .filter(|prior| prior.slot == slot && prior.source.bind(py).is(source))
                .ok_or_else(|| previous_position_changed(py))?;
            *next += 1;
            return Ok(prior.text.bind(py).clone());
        }
        self.values
            .try_reserve(1)
            .map_err(|_| errors::memory_error(py))?;
        let text = CustomEscape::convert(source, budget)?;
        self.values.push(Converted {
            slot,
            source: source.clone().unbind(),
            text: text.clone().unbind(),
        });
        Ok(text)
    }
}

fn previous_position_changed(py: Python<'_>) -> PyErr {
    errors::client(
        py,
        ClientErrorCode::TemplateBinding,
        "CustomEscape position changed while rebinding a pending row; current request was not sent",
    )
}

thread_local! {
    static CONVERSION_DEPTH: Cell<usize> = const { Cell::new(0) };
}

struct Conversion;

impl Conversion {
    fn enter(py: Python<'_>) -> PyResult<Self> {
        CONVERSION_DEPTH.with(|depth| {
            if depth.get() >= 64 {
                return Err(errors::client(
                    py,
                    ClientErrorCode::ContainerNesting,
                    "CustomEscape callbacks exceed 64 active conversions",
                ));
            }
            depth.set(depth.get() + 1);
            Ok(Self)
        })
    }
}

impl Drop for Conversion {
    fn drop(&mut self) {
        CONVERSION_DEPTH.with(|depth| depth.set(depth.get() - 1));
    }
}

struct ConverterTypes {
    function: Py<PyAny>,
    method: Py<PyAny>,
    partial: Py<PyAny>,
    static_method: Py<PyAny>,
    class_method: Py<PyAny>,
    coroutine: Py<PyAny>,
    code: Py<PyString>,
    flags: Py<PyString>,
    marker: Py<PyString>,
    wrapped: Py<PyString>,
}

fn converter_types(py: Python<'_>) -> PyResult<&'static ConverterTypes> {
    static TYPES: OnceLock<ConverterTypes> = OnceLock::new();
    once_try_init(&TYPES, || {
        let types = py.import("types")?;
        let builtins = py.import("builtins")?;
        Ok(ConverterTypes {
            function: types.getattr("FunctionType")?.unbind(),
            method: types.getattr("MethodType")?.unbind(),
            partial: py.import("functools")?.getattr("partial")?.unbind(),
            static_method: builtins.getattr("staticmethod")?.unbind(),
            class_method: builtins.getattr("classmethod")?.unbind(),
            coroutine: types.getattr("CoroutineType")?.unbind(),
            code: provider_key(py, b"__code__")?,
            flags: provider_key(py, b"co_flags")?,
            marker: provider_key(py, b"_is_coroutine_marker")?,
            wrapped: provider_key(py, b"__func__")?,
        })
    })
}

/// Never inspect instance metadata on a callable proxy. Only exact runtime
/// wrappers have trusted targets; inspect the type slot once for an instance.
fn asynchronous_converter(converter: &Bound<'_, PyAny>, types: &ConverterTypes) -> PyResult<bool> {
    static IS_COROUTINE: OnceLock<Py<PyAny>> = OnceLock::new();
    static GET_STATIC: OnceLock<Py<PyAny>> = OnceLock::new();
    let py = converter.py();
    let mut target = converter.clone();
    let mut checked_slot = false;
    let mut first_wrapper = None;
    let mut wrappers = None;
    loop {
        let ty = target.get_type();
        if ty.is(&types.function) {
            // Both __code__ and the mark can change between conversions.
            // Leave marker identity to inspect, loaded only on demand.
            const CO_COROUTINE: u32 = 0x80;
            let code = target.getattr(types.code.bind(py))?;
            let flags = code.getattr(types.flags.bind(py))?.extract::<u32>()?;
            if flags & CO_COROUTINE != 0 {
                return Ok(true);
            }
            if !target.hasattr(types.marker.bind(py))? {
                return Ok(false);
            }
            let check = once_try_init(&IS_COROUTINE, || {
                Ok(py
                    .import("inspect")?
                    .getattr("iscoroutinefunction")?
                    .unbind())
            })?;
            return check.bind(py).call1((target,))?.is_truthy();
        }
        let partial = ty.is(&types.partial);
        if partial
            || ty.is(&types.method)
            || ty.is(&types.static_method)
            || ty.is(&types.class_method)
        {
            // A single bound method needs no set. Reinitialized wrappers
            // can point back to themselves or any earlier wrapper.
            let pointer = target.as_ptr();
            if let Some(first) = first_wrapper {
                let seen = wrappers.get_or_insert_with(HashSet::new);
                seen.try_reserve(1).map_err(|_| errors::memory_error(py))?;
                if pointer == first || !seen.insert(pointer) {
                    return Err(crate::errors::builtin_message::<PyTypeError>(
                        py,
                        "cyclic CustomEscape converter",
                    ));
                }
            } else {
                first_wrapper = Some(pointer);
            }
            target = if partial {
                target.getattr("func")?
            } else {
                target.getattr(types.wrapped.bind(py))?
            };
        } else if !checked_slot {
            let get_static = once_try_init(&GET_STATIC, || {
                Ok(py.import("inspect")?.getattr("getattr_static")?.unbind())
            })?;
            target = get_static.bind(py).call1((ty, "__call__", py.None()))?;
            checked_slot = true;
        } else {
            return Ok(false);
        }
    }
}

impl CustomEscape {
    /// Clone the two owners in one short borrow, releasing it before Python.
    pub(crate) fn convert<'py>(
        object: &Bound<'py, Self>,
        budget: &dyn Checkpoint,
    ) -> PyResult<Bound<'py, PyString>> {
        let py = object.py();
        let (value, converter) = {
            let wrapper = object.try_borrow()?;
            let (Some(value), Some(converter)) = (&wrapper.value, &wrapper.converter) else {
                return Err(errors::builtin_message::<PyRuntimeError>(
                    py,
                    "CustomEscape references have been cleared",
                ));
            };
            (value.bind(py).clone(), converter.bind(py).clone())
        };
        let result = control::callback(py, Some(budget), || {
            let _conversion = Conversion::enter(py)?;
            let types = converter_types(py)?;
            if asynchronous_converter(&converter, types)? {
                return Err(crate::errors::builtin_message::<PyTypeError>(
                    py,
                    "CustomEscape requires a synchronous converter",
                ));
            }

            control::check(py, budget)?;
            let result = converter.call1((value,))?;
            if !result.is_exact_instance_of::<PyString>() && result.get_type().is(&types.coroutine)
            {
                result.call_method0("close")?;
                return Err(crate::errors::builtin_message::<PyTypeError>(
                    py,
                    "CustomEscape converter returned a coroutine",
                ));
            }
            Ok(result)
        })?;
        result.cast_into_exact::<PyString>().map_err(|_| {
            errors::builtin_message::<PyTypeError>(
                py,
                "CustomEscape converter must return an exact built-in str",
            )
        })
    }
}

/// Encode and prove the independently embeddable portion with the shared lexer.
/// The original text is retained by the caller for any subsequent re-encoding.
pub(crate) fn write(
    source: &Bound<'_, PyString>,
    output: &mut Vec<u8>,
    context: &Context,
    budget: &dyn Checkpoint,
) -> PyResult<bool> {
    let py = source.py();
    let mut fragment = Vec::new();
    text::sql(
        source,
        &mut fragment,
        &Context {
            limit: context.limit.saturating_sub(output.len()),
            ..*context
        },
        budget,
    )?;
    let mut compiler = Compiler::for_fragment(fragment, context);
    let verified = loop {
        let step = py
            .detach(|| compiler.advance())
            .map_err(|error| errors::template_error(py, error))?;
        crate::control::check(py, budget)?;
        if let Some(verified) = step {
            break verified;
        }
    };
    let scalar = verified.fragment_is_scalar();
    for chunk in verified.into_source().chunks(crate::control::WORK_BYTES) {
        crate::control::check(py, budget)?;
        writer::append(output, chunk, context.limit).map_err(|error| errors::wire(py, error))?;
    }
    Ok(scalar)
}

pub(crate) fn boundary(
    py: Python<'_>,
    boundaries: &mut Vec<SpliceBoundary>,
    position: usize,
    fragment: bool,
) -> PyResult<()> {
    if let Some(last) = boundaries.last_mut().filter(|last| last.offset == position) {
        last.fragment |= fragment;
    } else {
        boundaries
            .try_reserve(1)
            .map_err(|_| errors::memory_error(py))?;
        boundaries.push(SpliceBoundary {
            offset: position,
            fragment,
        });
    }
    Ok(())
}

pub(crate) fn verify_splices(
    py: Python<'_>,
    output: Vec<u8>,
    boundaries: Option<Vec<SpliceBoundary>>,
    context: &Context,
    budget: &dyn Checkpoint,
) -> PyResult<Vec<u8>> {
    let Some(boundaries) = boundaries else {
        return Ok(output);
    };
    let mut compiler = Compiler::for_spliced_query(output, boundaries, context)
        .map_err(|error| errors::wire(py, error))?;
    loop {
        let step = py
            .detach(|| compiler.advance())
            .map_err(|error| errors::template_error(py, error))?;
        crate::control::check(py, budget)?;
        if let Some(verified) = step {
            return Ok(verified.into_source());
        }
    }
}
