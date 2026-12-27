//! Installed diagnostic access to the native single-scalar sink contract.

use crate::input::ScalarTypes;
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyString};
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
    let types = owner.get();
    let context = crate::probe::context(py, charset, no_backslash, false, utc_confirmed, limit)?;
    let mut request = Vec::new();
    super::scalar::write_native(
        types,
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
#[pyo3(pass_module, signature = (data, *, many=crate::config::Argument::default(), itemize=crate::config::Argument::default(), charset=None, no_backslash=crate::config::Argument::default()))]
pub(crate) fn _encode_native_rows<'py>(
    module: &Bound<'py, PyModule>,
    data: &Bound<'py, PyAny>,
    many: crate::config::Argument<'py>,
    itemize: crate::config::Argument<'py>,
    charset: Option<&Bound<'py, PyAny>>,
    no_backslash: crate::config::Argument<'py>,
) -> PyResult<Vec<Py<PyBytes>>> {
    use crate::target::mysql::binding;
    let py = module.py();
    binding::root_structure(data)?;
    let (many, itemize) = binding::flags(many.0.as_ref(), itemize.0.as_ref())?;
    let context =
        crate::probe::binding_context(py, charset, no_backslash, crate::probe::DEFAULT_LIMIT)?;
    let owner = ScalarTypes::from_module(module)?;
    let types = owner.get();
    let budget = IoBudget::new(TimeoutKind::Operation, None, None, None);
    binding::root_virtual(data, types, &budget)?;
    let mut rows = super::binding::Rows::new(data, many, itemize, types, &budget)?;
    let mut result = Vec::new();
    while let Some(row) = rows.next(types, &budget)? {
        let mut encoded = Vec::new();
        row.write_parameters(types, &context, &budget, &mut TextSink::new(&mut encoded))?;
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
#[pyo3(pass_module, signature = (sql, args=crate::config::Argument::default(), *, many=crate::config::Argument::default(), itemize=crate::config::Argument::default(), prepared=crate::config::Argument::default(), limit=crate::config::Argument::default(), change_charset=None))]
#[expect(
    clippy::too_many_arguments,
    reason = "private probe exposes planner policy and one context transition"
)]
pub(crate) fn _plan_sql<'py>(
    module: &Bound<'py, PyModule>,
    sql: &Bound<'py, PyString>,
    args: crate::config::Argument<'py>,
    many: crate::config::Argument<'py>,
    itemize: crate::config::Argument<'py>,
    prepared: crate::config::Argument<'py>,
    limit: crate::config::Argument<'py>,
    change_charset: Option<&Bound<'py, PyAny>>,
) -> PyResult<Vec<PlannedRequest>> {
    use crate::target::mysql::binding;
    let py = module.py();
    let root = args.0.as_ref();
    if let Some(value) = root {
        binding::root_structure(value)?;
    }
    let (many, itemize) = binding::flags(many.0.as_ref(), itemize.0.as_ref())?;
    let prepared = prepared
        .0
        .as_ref()
        .map_or(Ok(false), |v| crate::config::boolean(v, "prepared"))?;
    let limit = crate::probe::binding_limit(limit)?;
    let change_charset = change_charset.map(|v| v.extract::<&str>()).transpose()?;
    let owner = ScalarTypes::from_module(module)?;
    let types = owner.get();
    let mut context = crate::probe::context(py, None, false, false, true, limit)?;
    let changed = change_charset
        .map(|name| {
            sqlaero_core::charset::resolve(Some(name), None)
                .map(|encoding| Codec::new(encoding.charset))
                .map_err(|error| {
                    crate::errors::builtin_format::<PyValueError>(py, format_args!("{error}"))
                })
        })
        .transpose()?;
    let budget = IoBudget::new(TimeoutKind::Operation, None, None, None);
    if let Some(value) = root {
        binding::root_virtual(value, types, &budget)?;
    }
    let mode = if prepared {
        super::binding::PlanMode::PreparedDisplay
    } else {
        super::binding::PlanMode::Text
    };
    let mut planner =
        super::binding::Planner::new(sql, args.0.as_ref(), many, itemize, mode, types, &budget)?;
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
#[pyo3(pass_module, signature = (data, *, many=crate::config::Argument::default(), itemize=crate::config::Argument::default(), charset=None, no_backslash=crate::config::Argument::default()))]
pub(crate) fn _escape_projection<'py>(
    module: &Bound<'py, PyModule>,
    data: &Bound<'py, PyAny>,
    many: crate::config::Argument<'py>,
    itemize: crate::config::Argument<'py>,
    charset: Option<&Bound<'py, PyAny>>,
    no_backslash: crate::config::Argument<'py>,
) -> PyResult<Bound<'py, PyAny>> {
    use crate::target::mysql::binding;
    let py = module.py();
    binding::root_structure(data)?;
    let (many, itemize) = binding::flags(many.0.as_ref(), itemize.0.as_ref())?;
    let context = crate::probe::binding_context(py, charset, no_backslash, 1)?;
    let owner = ScalarTypes::from_module(module)?;
    let types = owner.get();
    binding::root_virtual(data, types, &crate::control::Control::unlimited())?;
    super::binding::escape(data, many, itemize, types, &context)
}
