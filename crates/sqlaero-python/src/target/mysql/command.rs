//! Strict MySQL command inputs.
//! Execution, deadlines and session facts retain their existing authority.

use super::text;
use crate::control::{Checkpoint, WORK_BYTES, check};
use crate::{errors, input::unicode};
use pyo3::exceptions::{PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyList, PyString, PyTuple};
use sqlaero_core::bind::{Context, writer};
use sqlaero_core::charset::codec::{Codec, CodecError};
use sqlaero_core::transport::deadline::{IoBudget, TimeoutKind};

/// The three explicitly selected native savepoint operations.
#[derive(Clone, Copy)]
pub(crate) enum SavepointAction {
    Create,
    Rollback,
    Release,
}

/// Encode one original name as one safely quoted identifier. This helper does
/// not acquire a command lease, inspect transaction state or send any SQL.
pub(crate) fn savepoint(
    name: &Bound<'_, PyAny>,
    action: SavepointAction,
    context: &Context,
    budget: &dyn Checkpoint,
) -> PyResult<Vec<u8>> {
    let py = name.py();
    check(py, budget)?;
    let (source, text) = identifier_text(name, "name", context)?;
    let command = match action {
        SavepointAction::Create => b"\x03SAVEPOINT ".as_slice(),
        SavepointAction::Rollback => b"\x03ROLLBACK TO SAVEPOINT ",
        SavepointAction::Release => b"\x03RELEASE SAVEPOINT ",
    };
    let mut output = Vec::new();
    writer::append(&mut output, command, context.limit).map_err(|error| errors::wire(py, error))?;
    identifier_write(source, text, &mut output, context, budget)?;
    Ok(output)
}

/// Append one raw name as one quoted identifier under the current codec.
/// The original Python string remains available only at this attached boundary
/// for exact Unicode error offsets; no Python SQL object is created.
pub(crate) fn identifier(
    name: &Bound<'_, PyAny>,
    name_label: &str,
    output: &mut Vec<u8>,
    context: &Context,
    budget: &dyn Checkpoint,
) -> PyResult<()> {
    check(name.py(), budget)?;
    let (source, text) = identifier_text(name, name_label, context)?;
    identifier_write(source, text, output, context, budget)
}

/// Write a name whose immutable text was validated at construction.
pub(super) fn validated_identifier(
    source: &Bound<'_, PyString>,
    output: &mut Vec<u8>,
    context: &Context,
    budget: &dyn Checkpoint,
) -> PyResult<()> {
    check(source.py(), budget)?;
    let text = unicode::borrow_utf8(source, context.codec.name())?;
    identifier_write(source, text, output, context, budget)
}

fn identifier_text<'a, 'py>(
    name: &'a Bound<'py, PyAny>,
    name_label: &str,
    context: &Context,
) -> PyResult<(&'a Bound<'py, PyString>, &'a str)> {
    let py = name.py();
    let source = name.cast::<PyString>().map_err(|_| {
        errors::builtin_format::<PyTypeError>(py, format_args!("{name_label} must be str"))
    })?;
    let text = unicode::borrow_utf8(source, context.codec.name())?;
    if text.is_empty() || text.contains('\0') {
        return Err(errors::builtin_format::<PyValueError>(
            py,
            format_args!("{name_label} must be nonempty and contain no NUL"),
        ));
    }
    Ok((source, text))
}

fn identifier_write(
    source: &Bound<'_, PyString>,
    text: &str,
    output: &mut Vec<u8>,
    context: &Context,
    budget: &dyn Checkpoint,
) -> PyResult<()> {
    let py = source.py();
    writer::append(output, b"`", context.limit).map_err(|error| errors::wire(py, error))?;
    let mut start = 0;
    while start < text.len() {
        check(py, budget)?;
        let mut end = start.saturating_add(WORK_BYTES).min(text.len());
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        context
            .codec
            .identifier_fragment(&text[start..end], output, context.limit)
            .map_err(|error| {
                let error = match error {
                    CodecError::Encode { offset, point } => CodecError::Encode {
                        offset: start + offset,
                        point,
                    },
                    error => error,
                };
                text::codec_error(source, text, context.codec.name(), error, Some(budget))
            })?;
        start = end;
    }
    writer::append(output, b"`", context.limit).map_err(|error| errors::wire(py, error))?;
    check(py, budget)?;
    Ok(())
}

/// Copy a finite sequence of complete SQL units before connection delivery.
/// No semicolon splitting, user iteration, Python SQL tree or SET whitelist is
/// involved. The caller later encodes each unit under its actual current state.
pub(crate) fn init_sql(
    value: Option<&Bound<'_, PyAny>>,
    budget: &dyn Checkpoint,
) -> PyResult<Vec<String>> {
    let Some(value) = value.filter(|value| !value.is_none()) else {
        return Ok(Vec::new());
    };
    let py = value.py();
    check(py, budget)?;
    if let Ok(source) = value.cast::<PyString>() {
        let mut result = Vec::new();
        result
            .try_reserve(1)
            .map_err(|_| errors::memory_error(py))?;
        result.push(copy_sql(source, None, budget)?);
        return Ok(result);
    }
    let list = value.cast::<PyList>().ok();
    let tuple = value.cast::<PyTuple>().ok();
    let length = if let Some(list) = list {
        list.len()
    } else if let Some(tuple) = tuple {
        tuple.len()
    } else {
        return Err(errors::builtin_message::<PyTypeError>(
            py,
            "init_sql must be str, list or tuple of str, or None",
        ));
    };
    let mut result = Vec::new();
    result
        .try_reserve(length)
        .map_err(|_| errors::memory_error(py))?;
    for index in 0..length {
        check(py, budget)?;
        let item = if let Some(list) = list {
            list.get_item(index)?
        } else if let Some(tuple) = tuple {
            tuple.get_item(index)?
        } else {
            return Err(errors::internal_state(
                py,
                "init_sql sequence was not retained",
            ));
        };
        let source = item.cast::<PyString>().map_err(|_| {
            errors::builtin_message::<PyTypeError>(py, format!("init_sql[{index}] must be str"))
        })?;
        result.push(copy_sql(source, Some(index), budget)?);
    }
    check(py, budget)?;
    Ok(result)
}

fn copy_sql(
    source: &Bound<'_, PyString>,
    index: Option<usize>,
    budget: &dyn Checkpoint,
) -> PyResult<String> {
    let py = source.py();
    let text = source.to_str()?;
    if text.is_empty() {
        let name = index.map_or_else(
            || "init_sql".to_owned(),
            |index| format!("init_sql[{index}]"),
        );
        return Err(errors::builtin_message::<PyValueError>(
            py,
            format!("{name} must be nonempty"),
        ));
    }
    let mut result = String::new();
    result
        .try_reserve_exact(text.len())
        .map_err(|_| errors::memory_error(py))?;
    let mut start = 0;
    while start < text.len() {
        check(py, budget)?;
        let mut end = start.saturating_add(WORK_BYTES).min(text.len());
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        result.push_str(&text[start..end]);
        start = end;
    }
    check(py, budget)?;
    Ok(result)
}

/// Observe the real name adapter without performing a control command.
#[pyfunction]
#[pyo3(signature = (name, *, action="create", charset=None, limit=67108864, timeout_ns=None))]
pub(crate) fn _savepoint_request<'py>(
    py: Python<'py>,
    name: &Bound<'py, PyAny>,
    action: &str,
    charset: Option<&str>,
    limit: usize,
    timeout_ns: Option<u64>,
) -> PyResult<Bound<'py, PyBytes>> {
    let action = match action {
        "create" => SavepointAction::Create,
        "rollback" => SavepointAction::Rollback,
        "release" => SavepointAction::Release,
        _ => {
            return Err(errors::builtin_message::<PyValueError>(
                py,
                "unknown savepoint action",
            ));
        }
    };
    let selected = sqlaero_core::charset::resolve(charset, None)
        .map_err(|error| errors::builtin_message::<PyValueError>(py, error.to_string()))?;
    let context = Context {
        codec: Codec::new(selected.charset),
        no_backslash_escapes: false,
        ansi_quotes: false,
        utc_confirmed: true,
        limit,
    };
    let budget = IoBudget::new(
        TimeoutKind::Operation,
        timeout_ns.map(std::time::Duration::from_nanos),
        None,
        None,
    );
    Ok(PyBytes::new(
        py,
        &savepoint(name, action, &context, &budget)?,
    ))
}

/// Observe entry preparation, not initialization command execution.
#[pyfunction]
#[pyo3(signature = (value=None))]
pub(crate) fn _prepare_init_sql(value: Option<&Bound<'_, PyAny>>) -> PyResult<Vec<String>> {
    init_sql(
        value,
        &IoBudget::new(TimeoutKind::Connect, None, None, None),
    )
}

/// Observe native SQL-source encoding independently of command execution.
#[pyfunction]
#[pyo3(signature = (source, *, charset=None, prefix=b"".as_slice(), limit=67108864, timeout_ns=None))]
pub(crate) fn _sql_utf8<'py>(
    py: Python<'py>,
    source: &str,
    charset: Option<&str>,
    prefix: &[u8],
    limit: usize,
    timeout_ns: Option<u64>,
) -> PyResult<Bound<'py, PyBytes>> {
    let selected = sqlaero_core::charset::resolve(charset, None)
        .map_err(|error| errors::builtin_message::<PyValueError>(py, error.to_string()))?;
    let context = Context {
        codec: Codec::new(selected.charset),
        no_backslash_escapes: false,
        ansi_quotes: false,
        utc_confirmed: true,
        limit,
    };
    let mut request = Vec::new();
    writer::append(&mut request, prefix, limit).map_err(|error| errors::wire(py, error))?;
    let budget = IoBudget::new(
        TimeoutKind::Operation,
        timeout_ns.map(std::time::Duration::from_nanos),
        None,
        None,
    );
    text::sql_utf8(py, source, &mut request, &context, &budget)?;
    Ok(PyBytes::new(py, &request))
}
