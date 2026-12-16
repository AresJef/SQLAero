//! Installed diagnostic access to the native single-scalar sink contract.

use crate::input::ScalarTypes;
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyString};
use sqlaero_core::bind::Context;
use sqlaero_core::bind::value::TextSink;
use sqlaero_core::charset::codec::Codec;
use sqlaero_core::transport::deadline::{IoBudget, TimeoutKind};

/// Compare native sink adaptation with the established text scalar path.
/// This diagnostic output is not an execution route or a public interface.
#[pyfunction]
#[pyo3(pass_module, signature = (data, *, utc_confirmed=true, limit=67108864, charset=None, no_backslash=false))]
pub(crate) fn _encode_native_scalar<'py>(
    module: &Bound<'py, PyModule>,
    data: &Bound<'py, PyAny>,
    utc_confirmed: bool,
    limit: usize,
    charset: Option<&str>,
    no_backslash: bool,
) -> PyResult<Bound<'py, PyBytes>> {
    let py = module.py();
    let owner = ScalarTypes::from_module(module)?;
    let types = owner.extract::<PyRef<'_, ScalarTypes>>()?;
    let encoding = sqlaero_core::charset::resolve(charset, None)
        .map_err(|error| crate::errors::builtin_message::<PyValueError>(py, error.to_string()))?;
    let context = Context {
        codec: Codec::new(encoding.charset),
        no_backslash_escapes: no_backslash,
        vector_supported: false,
        ansi_quotes: false,
        utc_confirmed,
        limit,
    };
    let mut request = Vec::new();
    super::scalar::write_native(
        &types,
        data,
        &mut TextSink::new(&mut request),
        &context,
        None,
    )?;
    Ok(crate::py_util::bytes(py, &request)?.cast_into::<PyBytes>()?)
}

/// Materialize final diagnostic bytes from the real native row adapter.
/// Each list entry is one logical input row, with its scalar outputs in order.
#[pyfunction]
#[pyo3(pass_module, signature = (data, *, many=false, itemize=true, charset=None, no_backslash=false))]
pub(crate) fn _encode_native_rows<'py>(
    module: &Bound<'py, PyModule>,
    data: &Bound<'py, PyAny>,
    many: bool,
    itemize: bool,
    charset: Option<&str>,
    no_backslash: bool,
) -> PyResult<Vec<Py<PyBytes>>> {
    let py = module.py();
    let owner = ScalarTypes::from_module(module)?;
    let types = owner.extract::<PyRef<'_, ScalarTypes>>()?;
    let encoding = sqlaero_core::charset::resolve(charset, None)
        .map_err(|error| crate::errors::builtin_message::<PyValueError>(py, error.to_string()))?;
    let context = Context {
        codec: Codec::new(encoding.charset),
        no_backslash_escapes: no_backslash,
        vector_supported: false,
        ansi_quotes: false,
        utc_confirmed: true,
        limit: 67_108_864,
    };
    let budget = IoBudget::new(TimeoutKind::Operation, None, None, None);
    let mut rows = super::binding::Rows::new(data, many, itemize, &types, &budget)?;
    let mut result = Vec::new();
    while let Some(row) = rows.next(&types, &budget)? {
        let mut encoded = Vec::new();
        row.write_parameters(&types, &context, &budget, &mut TextSink::new(&mut encoded))?;
        result
            .try_reserve(1)
            .map_err(|_| crate::errors::memory_error(py))?;
        result.push(
            crate::py_util::bytes(py, &encoded)?
                .cast_into::<PyBytes>()?
                .unbind(),
        );
    }
    Ok(result)
}

type PlannedRequest = (Py<PyBytes>, usize, usize, bool);

/// Observe the production request planner without changing the older binder
/// probe's measurement boundary. Context changes emulate confirmed responses;
/// no command is sent and no mutable session state is read or published.
#[pyfunction]
#[pyo3(pass_module, signature = (sql, args=crate::config::Argument::default(), *, many=false, itemize=true, prepared=false, limit=67108864, change_charset=None))]
#[expect(
    clippy::too_many_arguments,
    reason = "private probe exposes planner policy and one context transition"
)]
pub(crate) fn _plan_sql<'py>(
    module: &Bound<'py, PyModule>,
    sql: &Bound<'py, PyString>,
    args: crate::config::Argument<'py>,
    many: bool,
    itemize: bool,
    prepared: bool,
    limit: usize,
    change_charset: Option<&str>,
) -> PyResult<Vec<PlannedRequest>> {
    let py = module.py();
    let owner = ScalarTypes::from_module(module)?;
    let types = owner.extract::<PyRef<'_, ScalarTypes>>()?;
    let mut context = Context {
        codec: Codec::new(
            sqlaero_core::charset::resolve(None, None)
                .map_err(|error| {
                    crate::errors::builtin_message::<PyValueError>(py, error.to_string())
                })?
                .charset,
        ),
        no_backslash_escapes: false,
        vector_supported: false,
        ansi_quotes: false,
        utc_confirmed: true,
        limit,
    };
    let changed = change_charset
        .map(|name| {
            sqlaero_core::charset::resolve(Some(name), None)
                .map(|encoding| Codec::new(encoding.charset))
                .map_err(|error| {
                    crate::errors::builtin_message::<PyValueError>(py, error.to_string())
                })
        })
        .transpose()?;
    let budget = IoBudget::new(TimeoutKind::Operation, None, None, None);
    let mode = if prepared {
        super::binding::PlanMode::PreparedDisplay
    } else {
        super::binding::PlanMode::Text
    };
    let mut planner =
        super::binding::Planner::new(sql, args.0.as_ref(), many, itemize, mode, &types, &budget)?;
    let mut result = Vec::new();
    while let Some(request) = planner.next(py, &context, &budget)? {
        result
            .try_reserve(1)
            .map_err(|_| crate::errors::memory_error(py))?;
        result.push((
            crate::py_util::bytes(py, &request.bytes)?
                .cast_into::<PyBytes>()?
                .unbind(),
            request.source_rows.start,
            request.source_rows.end,
            request.final_request,
        ));
        if let Some(codec) = changed {
            context.codec = codec;
        }
    }
    Ok(result)
}

/// Observe the same final projection as Connection.escape, independently of
/// connection establishment, wire/fetch leases or database result quotas.
#[pyfunction]
#[pyo3(pass_module, signature = (data, *, many=false, itemize=true, charset=None, no_backslash=false))]
pub(crate) fn _escape_projection<'py>(
    module: &Bound<'py, PyModule>,
    data: &Bound<'py, PyAny>,
    many: bool,
    itemize: bool,
    charset: Option<&str>,
    no_backslash: bool,
) -> PyResult<Bound<'py, PyAny>> {
    let py = module.py();
    let owner = ScalarTypes::from_module(module)?;
    let types = owner.extract::<PyRef<'_, ScalarTypes>>()?;
    let encoding = sqlaero_core::charset::resolve(charset, None)
        .map_err(|error| crate::errors::builtin_message::<PyValueError>(py, error.to_string()))?;
    let context = Context {
        codec: Codec::new(encoding.charset),
        no_backslash_escapes: no_backslash,
        vector_supported: false,
        ansi_quotes: false,
        utc_confirmed: true,
        limit: 1,
    };
    super::binding::escape(data, many, itemize, &types, &context)
}
