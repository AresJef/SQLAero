//! One CALL's attached input preparation and owned native target requests.

use super::super::{command, sink};
use super::rows::Positions;
use super::{PlanMode, PreparedKey, PreparedTemplate, Request, Rows, prepared_count};
use crate::control::Checkpoint;
use crate::errors;
use crate::input::ScalarTypes;
use pyo3::exceptions::{PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyList, PyString, PyTuple};
use sqlaero_core::bind::{Context, scalar, writer};
use sqlaero_core::error::ClientErrorCode;
use sqlaero_core::protocol::prepared::Parameters;
use std::{cell::Cell, sync::Arc};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Direction {
    In,
    Out,
    InOut,
}

/// One shared prefix for generated slot names and their trusted validation.
pub(crate) const SLOT_NAMESPACE: &str = "_sqlaero_call_";

/// Complete owned requests for one logical CALL. The execution owner decides
/// combined versus segmented delivery before sending, keeps private responses
/// private, and owns the slot namespace, output readiness and cleanup lifetime.
pub(crate) struct NativeCall {
    pub(crate) directions: Vec<Direction>,
    pub(crate) output_positions: Vec<usize>,
    pub(crate) initialize: Option<Vec<u8>>,
    pub(crate) call: Request,
    pub(crate) select: Option<Vec<u8>>,
    pub(crate) cleanup: Option<Vec<u8>>,
}

impl NativeCall {
    #[expect(
        clippy::too_many_arguments,
        reason = "one attached CALL boundary supplies explicit input and native execution snapshots"
    )]
    pub(crate) fn new(
        proc_name: &Bound<'_, PyString>,
        args: Option<&Bound<'_, PyAny>>,
        database: Option<&Bound<'_, PyAny>>,
        parameter_modes: FrozenModes,
        slot_prefix: &str,
        mode: PlanMode,
        types: &ScalarTypes,
        context: &Context,
        ansi: bool,
        budget: &dyn Checkpoint,
    ) -> PyResult<Self> {
        let py = proc_name.py();
        crate::control::check(py, budget)?;
        if mode == PlanMode::PreparedDisplay {
            return Err(errors::client(
                py,
                ClientErrorCode::InternalState,
                "CALL cannot use a display-only execution mode",
            ));
        }
        let mut target = Vec::new();
        append(py, &mut target, b"CALL ", context.limit)?;
        if let Some(database) = database.filter(|value| !value.is_none()) {
            command::identifier(database, "database", &mut target, context, budget)?;
            append(py, &mut target, b".", context.limit)?;
        }
        command::identifier(
            proc_name.as_any(),
            "proc_name",
            &mut target,
            context,
            budget,
        )?;
        let mut rows = args
            .map(|args| Rows::new(args, false, true, types, budget))
            .transpose()?;
        if rows.as_ref().is_some_and(|rows| rows.remaining() > 1) {
            return Err(errors::builtin_message::<PyValueError>(
                py,
                "callproc accepts one parameter row; a multirow source is not supported",
            ));
        }
        let row = rows
            .as_mut()
            .map(|rows| rows.next(types, budget))
            .transpose()?
            .flatten();
        let width = row.as_ref().map_or(0, |row| row.width());
        let oversized = mode == PlanMode::PreparedNative && width > usize::from(u16::MAX);
        let directions = parameter_modes.finish(py, width, oversized, budget)?;
        let positions = Positions {
            width,
            template: None,
        };
        let parameters = if mode == PlanMode::PreparedNative {
            Some(prepared_count(py, width)?)
        } else {
            None
        };
        let mut output_positions = Vec::new();
        // Charge fixed bytes without rejecting here. Literal OUT validation
        // and value errors must still occur in the original slot order.
        let mut call_fixed = target
            .len()
            .saturating_add(3)
            .saturating_add(width.saturating_sub(1));
        let mut set_fixed = 5usize;
        for (position, direction) in directions.iter().enumerate() {
            if position.is_multiple_of(4096) {
                crate::control::check(py, budget)?;
            }
            if *direction != Direction::In {
                output_positions
                    .try_reserve(1)
                    .map_err(|_| errors::memory_error(py))?;
                if mode == PlanMode::Text {
                    let slot = output_positions.len();
                    let digits = slot.checked_ilog10().unwrap_or(0) as usize + 1;
                    let name = slot_prefix.len().saturating_add(1 + digits);
                    call_fixed = call_fixed.saturating_add(name);
                    set_fixed = set_fixed
                        .saturating_add(name)
                        .saturating_add(1 + usize::from(slot != 0));
                    if *direction == Direction::Out {
                        set_fixed = set_fixed.saturating_add(4);
                    }
                }
                output_positions.push(position);
            }
        }
        let source_rows = 0..usize::from(args.is_some());
        if let Some(parameters) = parameters {
            let mut sink = Parameters::new(0, parameters, context.limit)
                .map_err(|error| sink::failure(py, error))?;
            if let Some(row) = row {
                crate::control::check(py, budget)?;
                row.write_parameters_checked(
                    types,
                    context,
                    budget,
                    &mut sink,
                    positions,
                    |index| {
                        let direction = directions.get(index).ok_or_else(|| {
                            errors::client(
                                py,
                                ClientErrorCode::ParameterCount,
                                "CALL parameter row changed width during preparation",
                            )
                        })?;
                        Ok(*direction == Direction::Out)
                    },
                )?;
            }
            let bytes = sink.finish().map_err(|error| sink::failure(py, error))?;
            let mut request = Vec::new();
            append(py, &mut request, &[0x16], context.limit)?;
            append_chunks(py, &mut request, &target, context.limit, budget)?;
            append(py, &mut request, b"(", context.limit)?;
            for index in 0..width {
                if index != 0 {
                    append(py, &mut request, b",", context.limit)?;
                }
                append(py, &mut request, b"?", context.limit)?;
                if index.is_multiple_of(4096) {
                    crate::control::check(py, budget)?;
                }
            }
            append(py, &mut request, b")", context.limit)?;
            crate::control::check(py, budget)?;
            return Ok(Self {
                directions,
                output_positions,
                initialize: None,
                select: None,
                cleanup: None,
                call: Request {
                    bytes,
                    source_rows,
                    final_request: true,
                    prepared: Some(PreparedTemplate {
                        request: Arc::new(request),
                        parameters,
                        key: PreparedKey::new(context, ansi, true),
                    }),
                },
            });
        }
        if output_positions.is_empty() {
            let mut call = Vec::new();
            append(py, &mut call, &[3], context.limit)?;
            append_chunks(py, &mut call, &target, context.limit, budget)?;
            append(py, &mut call, b"(", context.limit)?;
            if let Some(row) = row {
                crate::control::check(py, budget)?;
                row.walk::<false>(
                    types,
                    context,
                    budget,
                    &mut call,
                    positions,
                    None,
                    |index, output, limit| {
                        if index != 0 {
                            append(py, output, b",", context.limit)?;
                        }
                        // Reserve all remaining separators and the closing parenthesis.
                        *limit = context.limit.saturating_sub(width - index);
                        Ok(false)
                    },
                    |_, _, _| Ok(()),
                )?;
            }
            append(py, &mut call, b")", context.limit)?;
            crate::control::check(py, budget)?;
            return Ok(Self {
                directions,
                output_positions,
                initialize: None,
                select: None,
                cleanup: None,
                call: Request {
                    bytes: call,
                    source_rows,
                    final_request: true,
                    prepared: None,
                },
            });
        }
        let mut values = Vec::new();
        let mut ranges = Vec::new();
        ranges
            .try_reserve_exact(width)
            .map_err(|_| errors::memory_error(py))?;
        if let Some(row) = row {
            let start = Cell::new(0);
            let staging_limit = context.limit.saturating_mul(2);
            let rem_in = Cell::new(context.limit.saturating_sub(call_fixed));
            let rem_inout = Cell::new(context.limit.saturating_sub(set_fixed));
            let remaining = |direction: Direction| match direction {
                Direction::In => Some(&rem_in),
                Direction::InOut => Some(&rem_inout),
                Direction::Out => None,
            };
            // This single native buffer stores stable text fragments, never
            // per-value Python SQL strings. IN and INOUT occupy different
            // final requests, so their combined capture may exceed one packet.
            crate::control::check(py, budget)?;
            row.walk::<false>(
                types,
                &Context {
                    limit: staging_limit,
                    ..*context
                },
                budget,
                &mut values,
                positions,
                None,
                |index, output, limit| {
                    start.set(output.len());
                    let direction = directions.get(index).ok_or_else(|| {
                        errors::client(
                            py,
                            ClientErrorCode::ParameterCount,
                            "CALL parameter row changed width during preparation",
                        )
                    })?;
                    *limit = remaining(*direction).map_or(staging_limit, |left| {
                        staging_limit.min(output.len().saturating_add(left.get()))
                    });
                    Ok(*direction == Direction::Out)
                },
                |index, output, _| {
                    if let Some(left) = remaining(directions[index]) {
                        left.set(left.get().saturating_sub(output.len() - start.get()));
                    }
                    ranges.push(start.get()..output.len());
                    Ok(())
                },
            )?;
            crate::control::check(py, budget)?;
        }
        if ranges.len() != width {
            return Err(errors::client(
                py,
                ClientErrorCode::ParameterCount,
                "CALL parameter row changed width during preparation",
            ));
        }
        validate_prefix(py, slot_prefix, output_positions.len())?;
        let mut call = Vec::new();
        append(py, &mut call, &[3], context.limit)?;
        append_chunks(py, &mut call, &target, context.limit, budget)?;
        append(py, &mut call, b"(", context.limit)?;
        let mut slot = 0;
        for (index, direction) in directions.iter().enumerate() {
            if index != 0 {
                append(py, &mut call, b",", context.limit)?;
            }
            if *direction == Direction::In {
                append_chunks(
                    py,
                    &mut call,
                    &values[ranges[index].clone()],
                    context.limit,
                    budget,
                )?;
            } else {
                append_slot(py, &mut call, slot_prefix, slot, context.limit)?;
                slot += 1;
            }
            if index.is_multiple_of(4096) {
                crate::control::check(py, budget)?;
            }
        }
        append(py, &mut call, b")", context.limit)?;
        let mut initialize = Vec::new();
        append(py, &mut initialize, b"\x03SET ", context.limit)?;
        for (slot, position) in output_positions.iter().copied().enumerate() {
            if slot != 0 {
                append(py, &mut initialize, b",", context.limit)?;
            }
            append_slot(py, &mut initialize, slot_prefix, slot, context.limit)?;
            append(py, &mut initialize, b"=", context.limit)?;
            append_chunks(
                py,
                &mut initialize,
                &values[ranges[position].clone()],
                context.limit,
                budget,
            )?;
        }
        drop(values);
        drop(ranges);
        let mut select = Vec::new();
        let mut cleanup = Vec::new();
        append(py, &mut select, b"\x03SELECT ", context.limit)?;
        append(py, &mut cleanup, b"\x03SET ", context.limit)?;
        for slot in 0..output_positions.len() {
            if slot.is_multiple_of(4096) {
                crate::control::check(py, budget)?;
            }
            for output in [&mut select, &mut cleanup] {
                if slot != 0 {
                    append(py, output, b",", context.limit)?;
                }
                append_slot(py, output, slot_prefix, slot, context.limit)?;
            }
            append(py, &mut cleanup, b"=NULL", context.limit)?;
        }
        crate::control::check(py, budget)?;
        Ok(Self {
            directions,
            output_positions,
            initialize: Some(initialize),
            select: Some(select),
            cleanup: Some(cleanup),
            call: Request {
                bytes: call,
                source_rows,
                final_request: true,
                prepared: None,
            },
        })
    }

    /// Preflight the one optional combined text request. A capacity miss means
    /// segmented delivery; actual allocation, signal and timeout errors remain
    /// failures. This method never changes a path after any request was sent.
    pub(crate) fn combined(
        &self,
        py: Python<'_>,
        limit: usize,
        budget: &dyn Checkpoint,
    ) -> PyResult<Option<Vec<u8>>> {
        crate::control::check(py, budget)?;
        let (Some(initialize), Some(select), Some(cleanup)) =
            (&self.initialize, &self.select, &self.cleanup)
        else {
            return Ok(None);
        };
        let stages = [initialize, &self.call.bytes, select, cleanup];
        // Four command prefixes become one prefix and three semicolons, so
        // the complete combined request has the sum of the original lengths.
        let required = stages
            .iter()
            .try_fold(0_usize, |sum, stage| sum.checked_add(stage.len()));
        if required.is_none_or(|required| required > limit) {
            return Ok(None);
        }
        let mut output = Vec::new();
        for (index, stage) in stages.iter().enumerate() {
            append(
                py,
                &mut output,
                if index == 0 { b"\x03" } else { b";" },
                limit,
            )?;
            append_chunks(py, &mut output, &stage[1..], limit, budget)?;
        }
        crate::control::check(py, budget)?;
        Ok(Some(output))
    }
}

#[derive(Debug, Default)]
pub(crate) enum FrozenModes {
    #[default]
    AllIn,
    Explicit(Vec<Direction>),
    Oversized(usize),
}

impl FrozenModes {
    pub(crate) fn validate(
        name: &Bound<'_, PyAny>,
        args: Option<&Bound<'_, PyAny>>,
        database: Option<&Bound<'_, PyAny>>,
        modes: Option<&Bound<'_, PyAny>>,
        prepared: bool,
        types: &ScalarTypes,
    ) -> PyResult<Self> {
        crate::config::exact_token(name, "proc_name")?;
        if let Some(args) = args {
            super::root_structure(args)?;
        }
        if let Some(database) = database.filter(|value| !value.is_none()) {
            crate::config::exact_token(database, "database")?;
        }
        let py = name.py();
        let frozen = Self::parse(py, modes, prepared, &crate::control::Control::unlimited())?;
        if matches!(frozen, Self::AllIn) {
            return Ok(frozen);
        }
        // Match Rows::prepare without preparing any provider. Native sequences
        // take precedence, and the only excluded tuple is time.struct_time.
        use pyo3::types::{PyDate, PyDelta, PyTime};
        let width = match args {
            None => Some(0),
            Some(value) if crate::input::sequence::kind(value, types).is_some() => {
                use pyo3::types::{PyDict, PyFrozenSet, PySet};
                Some(if let Ok(tuple) = value.cast::<PyTuple>() {
                    tuple.len()
                } else if let Ok(list) = value.cast::<PyList>() {
                    list.len()
                } else if let Ok(dict) = value.cast::<PyDict>() {
                    dict.len()
                } else if let Ok(set) = value.cast::<PySet>() {
                    set.len()
                } else if let Ok(set) = value.cast::<PyFrozenSet>() {
                    set.len()
                } else {
                    // Only exact range and dictionary view types remain.
                    value.len()?
                })
            }
            Some(value)
                if crate::input::primitive::is_primitive_literal(value, false, true)
                    || value.is_instance_of::<PyDate>()
                    || value.is_instance_of::<PyTime>()
                    || value.is_instance_of::<PyDelta>()
                    || value.is_instance_of::<PyTuple>()
                    || value.get_type().is(types.decimal_type(py))
                    || super::super::is_sql_structure(value)
                    || super::super::scalar::is_exact_spatial_scalar(value) =>
            {
                Some(1)
            }
            Some(_) => None,
        };
        if let Some(width) = width {
            frozen.check_width(py, width)?;
        }
        Ok(frozen)
    }

    pub(crate) fn parse(
        py: Python<'_>,
        value: Option<&Bound<'_, PyAny>>,
        prepared: bool,
        budget: &dyn Checkpoint,
    ) -> PyResult<Self> {
        let Some(value) = value.filter(|value| !value.is_none()) else {
            return Ok(Self::AllIn);
        };
        let snapshot = crate::py_util::snapshot_list_or_tuple(value, || {
            errors::builtin_message::<PyTypeError>(
                py,
                "parameter_modes must be a list or tuple of IN, OUT, or INOUT strings, or None",
            )
        })?;
        let width = snapshot.len();
        let oversized = prepared && width > usize::from(u16::MAX);
        let mut modes = Vec::new();
        if !oversized {
            modes
                .try_reserve_exact(width)
                .map_err(|_| errors::memory_error(py))?;
        }
        for (index, item) in snapshot.iter().enumerate() {
            if index.is_multiple_of(4096) {
                crate::control::check(py, budget)?;
            }
            let source = item.cast::<PyString>().map_err(|_| {
                errors::builtin_format::<PyTypeError>(
                    py,
                    format_args!("parameter_modes[{index}] must be str"),
                )
            })?;
            let direction = match super::bounded_word(source, 5, Some(budget))? {
                Some("IN") => Direction::In,
                Some("OUT") => Direction::Out,
                Some("INOUT") => Direction::InOut,
                _ => {
                    return Err(errors::builtin_format::<PyValueError>(
                        py,
                        format_args!("parameter_modes[{index}] must be IN, OUT, or INOUT"),
                    ));
                }
            };
            if !oversized {
                modes.push(direction);
            }
        }
        Ok(if oversized {
            Self::Oversized(width)
        } else {
            Self::Explicit(modes)
        })
    }

    fn check_width(&self, py: Python<'_>, width: usize) -> PyResult<()> {
        let declared = match self {
            Self::AllIn => return Ok(()),
            Self::Explicit(modes) => modes.len(),
            Self::Oversized(count) => *count,
        };
        if declared != width {
            return Err(errors::builtin_format::<PyValueError>(
                py,
                format_args!("parameter_modes must contain exactly {width} directions"),
            ));
        }
        Ok(())
    }

    fn finish(
        self,
        py: Python<'_>,
        width: usize,
        oversized: bool,
        budget: &dyn Checkpoint,
    ) -> PyResult<Vec<Direction>> {
        self.check_width(py, width)?;
        if let Self::Explicit(modes) = self {
            return Ok(modes);
        }
        let mut modes = Vec::new();
        if !oversized {
            modes
                .try_reserve_exact(width)
                .map_err(|_| errors::memory_error(py))?;
            for index in 0..width {
                if index.is_multiple_of(4096) {
                    crate::control::check(py, budget)?;
                }
                modes.push(Direction::In);
            }
        }
        Ok(modes)
    }
}

fn validate_prefix(py: Python<'_>, prefix: &str, count: usize) -> PyResult<()> {
    let digits = count
        .saturating_sub(1)
        .checked_ilog10()
        .map_or(1, |digits| digits as usize + 1);
    if !prefix.starts_with(SLOT_NAMESPACE)
        || !prefix
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_')
        || prefix
            .len()
            .checked_add(digits)
            .is_none_or(|length| length > 64)
    {
        return Err(errors::client(
            py,
            ClientErrorCode::InternalState,
            "invalid internal CALL variable namespace",
        ));
    }
    Ok(())
}
fn append_slot(
    py: Python<'_>,
    output: &mut Vec<u8>,
    prefix: &str,
    index: usize,
    limit: usize,
) -> PyResult<()> {
    append(py, output, b"@", limit)?;
    append(py, output, prefix.as_bytes(), limit)?;
    scalar::integer(output, index, limit).map_err(|error| errors::wire(py, error))
}
fn append(py: Python<'_>, output: &mut Vec<u8>, bytes: &[u8], limit: usize) -> PyResult<()> {
    writer::append(output, bytes, limit).map_err(|error| errors::wire(py, error))
}
fn append_chunks(
    py: Python<'_>,
    output: &mut Vec<u8>,
    bytes: &[u8],
    limit: usize,
    budget: &dyn Checkpoint,
) -> PyResult<()> {
    for bytes in bytes.chunks(256 * 1024) {
        crate::control::check(py, budget)?;
        append(py, output, bytes, limit)?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "call_tests.rs"]
mod tests;

#[cfg(test)]
#[test]
fn oversized_prepared_call_validates_modes_without_storing_directions() {
    use crate::control::Control;
    use sqlaero_core::charset::{codec::Codec, resolve};

    Python::initialize();
    Python::attach(|py| {
        let budget = Control::unlimited();
        let width = 65_536;
        let declared = py.eval(c"('IN',) * 65536", None, None).unwrap();
        for value in [None, Some(&declared)] {
            assert_eq!(
                FrozenModes::parse(py, value, true, &budget)
                    .unwrap()
                    .finish(py, width, true, &budget)
                    .unwrap()
                    .capacity(),
                0
            );
        }
        let proc_name = PyString::new(py, "example");
        let args = py.eval(c"range(65536)", None, None).unwrap();
        let types = ScalarTypes::new(py).unwrap();
        let context = Context {
            codec: Codec::new(resolve(None, None).unwrap().charset),
            no_backslash_escapes: false,
            vector_supported: false,
            ansi_quotes: false,
            utc_confirmed: true,
            limit: 4096,
        };
        let prepare = |declaration: Option<&Bound<'_, PyAny>>| {
            let frozen = match FrozenModes::parse(py, declaration, true, &budget) {
                Ok(value) => value,
                Err(error) => return error,
            };
            NativeCall::new(
                &proc_name,
                Some(&args),
                None,
                frozen,
                SLOT_NAMESPACE,
                PlanMode::PreparedNative,
                &types,
                &context,
                false,
                &budget,
            )
            .err()
            .unwrap()
        };
        for value in [None, Some(&declared)] {
            let error = prepare(value);
            assert!(error.to_string().contains("65542"), "{error}");
        }
        for (expression, expected) in [
            (c"range(65536)", "must be a list or tuple"),
            (
                c"('IN',) * 65535 + ('界' * 200000,)",
                "parameter_modes[65535] must be IN",
            ),
            (c"('IN',)", "must contain exactly 65536 directions"),
            (
                c"('IN',) * 65535 + ('WRONG',)",
                "parameter_modes[65535] must be IN",
            ),
        ] {
            let declaration = py.eval(expression, None, None).unwrap();
            let error = prepare(Some(&declaration));
            assert!(error.to_string().contains(expected), "{error}");
        }
    });
}

#[cfg(test)]
#[test]
fn out_errors_share_the_actual_row_path() {
    use crate::control::Control;
    use sqlaero_core::charset::{codec::Codec, resolve};
    Python::initialize();
    Python::attach(|py| {
        let budget = Control::unlimited();
        let types = ScalarTypes::new(py).unwrap();
        let context = Context {
            codec: Codec::new(resolve(None, None).unwrap().charset),
            no_backslash_escapes: false,
            vector_supported: false,
            ansi_quotes: false,
            utc_confirmed: true,
            limit: 4096,
        };
        let name = PyString::new(py, "adjust");
        for (expression, declaration, path) in [
            (c"7", c"['OUT']", "args"),
            (c"__import__('numpy').array(7)", c"('OUT',)", "args"),
            (
                c"__import__('numpy').array(7,dtype=object)",
                c"('OUT',)",
                "args",
            ),
            (c"[1, 7]", c"['IN','OUT']", "args"),
            (c"(None, 7)", c"('OUT','OUT')", "args"),
            (
                c"__import__('numpy').array([None,7],dtype=object)",
                c"('OUT','OUT')",
                "args[1]",
            ),
            (
                c"__import__('numpy').array([1,7])",
                c"('IN','OUT')",
                "args[1]",
            ),
            (
                c"__import__('numpy').array([(1,7)], dtype='i4,i4')[0]",
                c"('IN','OUT')",
                "args[1]",
            ),
        ] {
            let args = py.eval(expression, None, None).unwrap();
            let declaration = py.eval(declaration, None, None).unwrap();
            for mode in [PlanMode::Text, PlanMode::PreparedNative] {
                let error = NativeCall::new(
                    &name,
                    Some(&args),
                    None,
                    FrozenModes::parse(
                        py,
                        Some(&declaration),
                        mode == PlanMode::PreparedNative,
                        &budget,
                    )
                    .unwrap(),
                    SLOT_NAMESPACE,
                    mode,
                    &types,
                    &context,
                    false,
                    &budget,
                )
                .err()
                .unwrap();
                assert!(
                    error.is_instance_of::<PyValueError>(py),
                    "{expression:?}: {error}"
                );
                let notes: Vec<String> = error
                    .value(py)
                    .getattr("__notes__")
                    .unwrap()
                    .extract()
                    .unwrap();
                assert_eq!(
                    notes,
                    [format!(
                        "while binding {path}; current request was not sent"
                    )],
                    "{expression:?}"
                );
            }
        }
    });
}

#[cfg(test)]
#[test]
fn modes_validate_base_strings_in_interruptible_windows() {
    use pyo3::exceptions::{PyKeyboardInterrupt, PyUnicodeEncodeError};
    struct Cancel(Cell<usize>, PyErr);
    impl Checkpoint for Cancel {
        fn checkpoint(&self, py: Python<'_>) -> PyResult<()> {
            self.0.set(self.0.get() + 1);
            if self.0.get() == 2 {
                Err(self.1.clone_ref(py))
            } else {
                Ok(())
            }
        }
    }
    Python::initialize();
    Python::attach(|py| {
        let budget = crate::control::Control::unlimited();
        let scope = pyo3::types::PyDict::new(py);
        py.run(c"class Word(str):\n def __len__(self): raise AssertionError\n def __str__(self): raise AssertionError", Some(&scope),None).unwrap();
        let declared = py
            .eval(
                c"[Word('IN'),Word('OUT'),Word('INOUT')]",
                Some(&scope),
                None,
            )
            .unwrap();
        assert_eq!(
            FrozenModes::parse(py, Some(&declared), false, &budget)
                .unwrap()
                .finish(py, 3, false, &budget)
                .unwrap(),
            [Direction::In, Direction::Out, Direction::InOut]
        );
        for expression in [c"['']", c"['😀']", c"[Word('界'*200000)]"] {
            let words = py.eval(expression, Some(&scope), None).unwrap();
            assert!(
                FrozenModes::parse(py, Some(&words), false, &budget)
                    .unwrap_err()
                    .is_instance_of::<PyValueError>(py)
            );
        }
        let words = py
            .eval(c"['界'*65535+'\\ud800\\ud801'+'界'*100000]", None, None)
            .unwrap();
        let err = FrozenModes::parse(py, Some(&words), false, &budget).unwrap_err();
        assert!(err.is_instance_of::<PyUnicodeEncodeError>(py));
        assert_eq!(
            err.value(py)
                .getattr("end")
                .unwrap()
                .extract::<usize>()
                .unwrap(),
            65537
        );
        let words = py.eval(c"['界'*200000]", None, None).unwrap();
        let cancel = Cancel(Cell::new(0), PyKeyboardInterrupt::new_err("stop"));
        let err = FrozenModes::parse(py, Some(&words), false, &cancel).unwrap_err();
        assert!(err.value(py).is(cancel.1.value(py)));
    });
}

#[cfg(test)]
#[test]
fn text_out_append_failure_retains_only_the_current_slot() {
    use crate::control::Control;
    use sqlaero_core::charset::{codec::Codec, resolve};

    Python::initialize();
    Python::attach(|py| {
        let scope = pyo3::types::PyDict::new(py);
        py.run(c"import numpy as np", Some(&scope), None).unwrap();
        let budget = Control::unlimited();
        let types = ScalarTypes::new(py).unwrap();
        let name = PyString::new(py, "p");
        let mut mismatches = Vec::new();
        // Pure OUTs leave zero or two bytes for the last staged NULL.
        for (limit, outputs, required, index) in [(32, 17, 68, 16), (33, 17, 68, 16)] {
            let context = Context {
                codec: Codec::new(resolve(None, None).unwrap().charset),
                no_backslash_escapes: false,
                vector_supported: false,
                ansi_quotes: false,
                utc_confirmed: true,
                limit,
            };

            scope.set_item("outputs", outputs).unwrap();
            py.run(c"row = [None]*outputs", Some(&scope), None).unwrap();
            let modes = py.eval(c"['OUT']*outputs", Some(&scope), None).unwrap();
            for (expression, parent) in [
                (c"row", "args"),
                (c"tuple(row)", "args"),
                (c"np.array(row, dtype=object)", "args"),
                (c"np.array([row], dtype=object)", "args[0]"),
                (
                    c"np.array([tuple(row)], dtype=[(str(i), object) for i in range(len(row))])[0]",
                    "args",
                ),
            ] {
                let args = py.eval(expression, Some(&scope), None).unwrap();
                let error = NativeCall::new(
                    &name,
                    Some(&args),
                    None,
                    FrozenModes::parse(py, Some(&modes), false, &budget).unwrap(),
                    SLOT_NAMESPACE,
                    PlanMode::Text,
                    &types,
                    &context,
                    false,
                    &budget,
                )
                .err()
                .unwrap();
                let value = error.value(py);
                assert_eq!(
                    value.getattr("code").unwrap().extract::<u32>().unwrap(),
                    65538,
                    "{error}"
                );
                assert!(
                    error.to_string().contains(&format!(
                        "requires {required} bytes, exceeding the {}-byte limit",
                        limit * 2
                    )),
                    "{error}"
                );
                let notes: Vec<String> = value.getattr("__notes__").unwrap().extract().unwrap();
                let expected =
                    format!("while binding {parent}[{index}]; current request was not sent");
                if notes.len() != 1 || notes[0] != expected {
                    mismatches.push((expression, expected, notes));
                }
            }
        }
        assert!(mismatches.is_empty(), "{mismatches:#?}");
    });
}
