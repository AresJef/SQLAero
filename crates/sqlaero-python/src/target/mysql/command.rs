//! Strict MySQL command inputs.
//! Execution, deadlines and session facts retain their existing authority.

use super::text;
use crate::control::{Checkpoint, check};
use crate::errors;
use crate::input::unicode::{self, TextFailure, TextPart};
use pyo3::exceptions::{PyTypeError, PyUnicodeEncodeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyList, PyString, PyTuple};
use sqlaero_core::bind::{Context, writer};
use sqlaero_core::charset::codec::Codec;
use sqlaero_core::transport::deadline::{IoBudget, TimeoutKind};
use std::cell::Cell;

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
    let command = match action {
        SavepointAction::Create => b"\x03SAVEPOINT ".as_slice(),
        SavepointAction::Rollback => b"\x03ROLLBACK TO SAVEPOINT ",
        SavepointAction::Release => b"\x03RELEASE SAVEPOINT ",
    };
    let mut output = Vec::new();
    raw_identifier(name, "name", command, &mut output, context, budget)?;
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
    raw_identifier(name, name_label, b"", output, context, budget)
}

fn raw_identifier(
    name: &Bound<'_, PyAny>,
    name_label: &str,
    prefix: &[u8],
    output: &mut Vec<u8>,
    context: &Context,
    budget: &dyn Checkpoint,
) -> PyResult<()> {
    let py = name.py();
    check(py, budget)?;
    let source = name.cast::<PyString>().map_err(|_| {
        errors::builtin_format::<PyTypeError>(py, format_args!("{name_label} must be str"))
    })?;
    let invalid = || {
        errors::builtin_format::<PyValueError>(
            py,
            format_args!("{name_label} must be nonempty and contain no NUL"),
        )
    };
    let write_prefix = |output: &mut Vec<u8>| {
        if prefix.is_empty() {
            return Ok(());
        }
        writer::append(output, prefix, context.limit).map_err(|error| errors::wire(py, error))
    };
    let mut long = false;
    let mut has_nul = false;
    unicode::read_text(
        source,
        output,
        budget,
        context.codec.name(),
        |output, value| {
            if value.is_empty() || value.contains('\0') {
                return Err(invalid());
            }
            write_prefix(output)?;
            context
                .codec
                .identifier(value, output, context.limit)
                .map_err(|error| {
                    text::codec_error(source, value, context.codec.name(), error, Some(budget))
                })
        },
        |_, part| {
            // Unicode validation must finish before rejecting a NUL or
            // attempting to encode any part under the MySQL charset.
            match part {
                TextPart::Start => long = true,
                TextPart::Fragment(_, value) => has_nul |= value.contains('\0'),
                TextPart::End(_) if has_nul => return Err(TextFailure::Python(invalid())),
                TextPart::End(_) => {}
            }
            Ok(())
        },
        std::convert::identity,
    )?;
    if long {
        write_prefix(output)?;
        validated_identifier(source, output, context, budget)
    } else {
        check(py, budget)
    }
}

/// Write a name whose immutable text was already validated.
pub(super) fn validated_identifier(
    source: &Bound<'_, PyString>,
    output: &mut Vec<u8>,
    context: &Context,
    budget: &dyn Checkpoint,
) -> PyResult<()> {
    let py = source.py();
    check(py, budget)?;
    writer::append(output, b"`", context.limit).map_err(|error| errors::wire(py, error))?;
    text::identifier(source, output, context, budget)?;
    writer::append(output, b"`", context.limit).map_err(|error| errors::wire(py, error))?;
    check(py, budget)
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
    // PyAny's length protocol can invoke a str subclass override.
    let mut result = String::new();
    if !source.is_exact_instance_of::<PyString>() || !source.is_empty()? {
        let read_budget = InitSqlCheckpoint {
            budget,
            failed: Cell::new(false),
        };
        let append = |output: &mut String, fragment: &str| {
            sqlaero_transcode::buffer::append_text(output, fragment, usize::MAX)
                .map_err(|_| errors::memory_error(py))
        };
        unicode::read_text(
            source,
            &mut result,
            &read_budget,
            "utf-8",
            append,
            |output, part| {
                if let TextPart::Fragment(_, fragment) = part {
                    append(output, fragment).map_err(TextFailure::Python)?;
                }
                Ok(())
            },
            std::convert::identity,
        )
        .map_err(|error| {
            if read_budget.failed.get() || !error.is_instance_of::<PyUnicodeEncodeError>(py) {
                return error;
            }
            init_sql_unicode_error(source, error)
        })?;
    }
    if result.is_empty() {
        let name = index.map_or_else(
            || "init_sql".to_owned(),
            |index| format!("init_sql[{index}]"),
        );
        return Err(errors::builtin_message::<PyValueError>(
            py,
            format!("{name} must be nonempty"),
        ));
    }
    check(py, budget)?;
    Ok(result)
}

// A checkpoint can propagate any Python exception, including one with the
// same type and source object as an error produced by the Unicode reader.
struct InitSqlCheckpoint<'a> {
    budget: &'a dyn Checkpoint,
    failed: Cell<bool>,
}

impl Checkpoint for InitSqlCheckpoint<'_> {
    fn checkpoint(&self, py: Python<'_>) -> PyResult<()> {
        self.budget
            .checkpoint(py)
            .inspect_err(|_| self.failed.set(true))
    }

    fn bytes(&self, py: Python<'_>, amount: usize) -> PyResult<()> {
        self.budget
            .bytes(py, amount)
            .inspect_err(|_| self.failed.set(true))
    }
}

#[cold]
fn init_sql_unicode_error(source: &Bound<'_, PyString>, original: PyErr) -> PyErr {
    // Preserve init_sql's CPython diagnostic wording with the reader's
    // complete surrogate range, including runs across work windows.
    let value = original.value(source.py());
    let indices = || -> PyResult<(usize, usize)> {
        Ok((
            value.getattr("start")?.extract()?,
            value.getattr("end")?.extract()?,
        ))
    };
    match indices() {
        Ok((start, end)) => {
            unicode::encode_error(source, "utf-8", start, end, "surrogates not allowed")
        }
        Err(_) => original,
    }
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
