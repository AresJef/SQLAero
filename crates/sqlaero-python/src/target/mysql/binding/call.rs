//! One CALL's attached input preparation and owned native target requests.

use super::super::command;
use super::super::{
    cell::{CellWriter, FragmentRole},
    sink::{self, ParameterSink},
};
use super::planner::prepared_count;
use super::{PlanMode, PreparedKey, PreparedTemplate, Request, Rows};
use crate::control::Checkpoint;
use crate::errors;
use crate::input::ScalarTypes;
use pyo3::exceptions::{PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyList, PyString, PyTuple};
use sqlaero_core::bind::value::{CalendarComponents, ValueError};
use sqlaero_core::bind::{Context, scalar, writer};
use sqlaero_core::error::ClientErrorCode;
use sqlaero_core::protocol::prepared::Parameters;
use sqlaero_transcode::value::{Consumer, ScalarRef};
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
        parameter_modes: Option<&Bound<'_, PyAny>>,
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
        let directions = modes(py, parameter_modes, width, oversized, budget)?;
        let parameters = if mode == PlanMode::PreparedNative {
            Some(prepared_count(py, width)?)
        } else {
            None
        };
        let mut output_positions = Vec::new();
        for (position, direction) in directions.iter().enumerate() {
            if position.is_multiple_of(4096) {
                crate::control::check(py, budget)?;
            }
            if *direction != Direction::In {
                output_positions
                    .try_reserve(1)
                    .map_err(|_| errors::memory_error(py))?;
                output_positions.push(position);
            }
        }
        let source_rows = 0..usize::from(args.is_some());
        if let Some(parameters) = parameters {
            let mut sink = Parameters::new(0, parameters, context.limit)
                .map_err(|error| sink::failure(py, error))?;
            if let Some(row) = row {
                row.write_parameters_checked(types, context, budget, &mut sink, None, |index| {
                    let direction = directions.get(index).ok_or_else(|| {
                        errors::client(
                            py,
                            ClientErrorCode::ParameterCount,
                            "CALL parameter row changed width during preparation",
                        )
                    })?;
                    Ok(*direction == Direction::Out)
                })?;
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
                crate::control::check(py, budget)?;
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
        let mut values = Vec::new();
        let mut ranges = Vec::new();
        ranges
            .try_reserve_exact(width)
            .map_err(|_| errors::memory_error(py))?;
        if let Some(row) = row {
            let start = Cell::new(0);
            // This single native buffer stores stable text fragments, never
            // per-value Python SQL strings. IN and INOUT occupy different
            // final requests, so their combined capture may exceed one packet.
            crate::control::check(py, budget)?;
            row.walk::<false>(
                types,
                &Context {
                    limit: context.limit.saturating_mul(2),
                    ..*context
                },
                budget,
                &mut values,
                None,
                None,
                |index, output| {
                    start.set(output.len());
                    let direction = directions.get(index).ok_or_else(|| {
                        errors::client(
                            py,
                            ClientErrorCode::ParameterCount,
                            "CALL parameter row changed width during preparation",
                        )
                    })?;
                    Ok(*direction == Direction::Out)
                },
                |_, output, _| {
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
        if !output_positions.is_empty() {
            validate_prefix(py, slot_prefix, output_positions.len())?;
        }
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
            crate::control::check(py, budget)?;
        }
        append(py, &mut call, b")", context.limit)?;
        let (initialize, select, cleanup) = if output_positions.is_empty() {
            (None, None, None)
        } else {
            let mut initialize = Vec::new();
            let mut select = Vec::new();
            let mut cleanup = Vec::new();
            append(py, &mut initialize, b"\x03SET ", context.limit)?;
            append(py, &mut select, b"\x03SELECT ", context.limit)?;
            append(py, &mut cleanup, b"\x03SET ", context.limit)?;
            for (slot, position) in output_positions.iter().copied().enumerate() {
                for output in [&mut initialize, &mut select, &mut cleanup] {
                    if slot != 0 {
                        append(py, output, b",", context.limit)?;
                    }
                    append_slot(py, output, slot_prefix, slot, context.limit)?;
                }
                append(py, &mut initialize, b"=", context.limit)?;
                append_chunks(
                    py,
                    &mut initialize,
                    &values[ranges[position].clone()],
                    context.limit,
                    budget,
                )?;
                append(py, &mut cleanup, b"=NULL", context.limit)?;
            }
            (Some(initialize), Some(select), Some(cleanup))
        };
        crate::control::check(py, budget)?;
        Ok(Self {
            directions,
            output_positions,
            initialize,
            select,
            cleanup,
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

fn modes(
    py: Python<'_>,
    value: Option<&Bound<'_, PyAny>>,
    width: usize,
    oversized: bool,
    budget: &dyn Checkpoint,
) -> PyResult<Vec<Direction>> {
    let mut modes = Vec::new();
    if !oversized {
        modes
            .try_reserve_exact(width)
            .map_err(|_| errors::memory_error(py))?;
    }
    let Some(value) = value.filter(|value| !value.is_none()) else {
        if oversized {
            return Ok(modes);
        }
        for index in 0..width {
            if index.is_multiple_of(4096) {
                crate::control::check(py, budget)?;
            }
            modes.push(Direction::In);
        }
        return Ok(modes);
    };
    if !value.is_exact_instance_of::<PyList>() && !value.is_exact_instance_of::<PyTuple>() {
        return Err(errors::builtin_message::<PyTypeError>(
            py,
            "parameter_modes must be an exact list or tuple of IN, OUT, or INOUT strings, or None",
        ));
    }
    if value.len()? != width {
        return Err(errors::builtin_format::<PyValueError>(
            py,
            format_args!("parameter_modes must contain exactly {width} directions"),
        ));
    }
    for index in 0..width {
        crate::control::check(py, budget)?;
        let item = if let Ok(list) = value.cast::<PyList>() {
            list.get_item(index)?
        } else {
            value
                .cast::<PyTuple>()?
                .get_borrowed_item(index)?
                .to_owned()
        };
        let source = item.cast::<PyString>().map_err(|_| {
            errors::builtin_format::<PyTypeError>(
                py,
                format_args!("parameter_modes[{index}] must be str"),
            )
        })?;
        let text = source.to_str()?;
        let direction = if text.eq_ignore_ascii_case("IN") {
            Direction::In
        } else if text.eq_ignore_ascii_case("OUT") {
            Direction::Out
        } else if text.eq_ignore_ascii_case("INOUT") {
            Direction::InOut
        } else {
            return Err(errors::builtin_format::<PyValueError>(
                py,
                format_args!("parameter_modes[{index}] must be IN, OUT, or INOUT"),
            ));
        };
        // Preserve explicit direction errors even for a row that cannot fit
        // the prepared protocol, without allocating its direction table.
        if !oversized {
            modes.push(direction);
        }
    }
    Ok(modes)
}
fn placeholder_error(py: Python<'_>, index: usize) -> PyErr {
    errors::builtin_format::<PyValueError>(
        py,
        format_args!("args[{index}] is OUT and must be None (the literal Python placeholder)"),
    )
}

pub(super) fn require_none(value: &Bound<'_, PyAny>, index: usize) -> PyResult<()> {
    if !value.is_none() {
        return Err(placeholder_error(value.py(), index));
    }
    Ok(())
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

/// Check the source of one OUT cell during the provider's existing read.
/// Only a literal Python None qualifies. The ordinary visitor stays neutral.
pub(super) struct LiteralNoneWriter<'a> {
    visitor: &'a mut dyn CellWriter,
    index: usize,
    observed: bool,
}
impl<'a> LiteralNoneWriter<'a> {
    pub(super) fn new(visitor: &'a mut dyn CellWriter, index: usize) -> Self {
        Self {
            visitor,
            index,
            observed: false,
        }
    }

    fn observe(&mut self, value: &Bound<'_, PyAny>) -> PyResult<()> {
        require_none(value, self.index)?;
        self.observed = true;
        Ok(())
    }

    pub(super) fn validate(&self, py: Python<'_>) -> PyResult<()> {
        if !self.observed {
            return Err(placeholder_error(py, self.index));
        }
        Ok(())
    }
}

impl CellWriter for LiteralNoneWriter<'_> {
    fn source(
        &mut self,
        source: &mut dyn crate::input::source::PreparedSource<'_>,
        _output: &mut Vec<u8>,
    ) -> PyResult<FragmentRole> {
        Err(placeholder_error(source.owner().py(), self.index))
    }

    fn python(
        &mut self,
        value: &Bound<'_, PyAny>,
        output: &mut Vec<u8>,
        child: Option<usize>,
    ) -> PyResult<()> {
        self.observe(value)?;
        self.visitor.python(value, output, child)
    }

    fn python_role(
        &mut self,
        value: &Bound<'_, PyAny>,
        output: &mut Vec<u8>,
        child: Option<usize>,
    ) -> PyResult<FragmentRole> {
        self.observe(value)?;
        self.visitor.python_role(value, output, child)
    }

    fn native_python(
        &mut self,
        value: &Bound<'_, PyAny>,
        sink: &mut dyn ParameterSink,
        child: Option<usize>,
    ) -> PyResult<()> {
        self.observe(value)?;
        self.visitor.native_python(value, sink, child)
    }

    fn enter_native(&mut self, py: Python<'_>) -> PyResult<()> {
        // A nested native container cannot itself be the None placeholder,
        // even if one of its children later visits a Python None.
        Err(placeholder_error(py, self.index))
    }

    fn leave_native(&mut self) {
        self.visitor.leave_native();
    }

    fn push_index(&mut self, py: Python<'_>, index: usize) -> PyResult<()> {
        self.visitor.push_index(py, index)
    }

    fn pop_index(&mut self) {
        self.visitor.pop_index();
    }

    fn checkpoint(&mut self, py: Python<'_>, work: usize) -> PyResult<()> {
        self.visitor.checkpoint(py, work)
    }
}

/// Text CALL substitutes its own NULL after the source check. Consume the
/// existing cell read without formatting or treating an adapted NULL as proof.
pub(super) struct DiscardValue;
impl ParameterSink for DiscardValue {
    fn write_calendar_components(
        &mut self,
        _: CalendarComponents<'_>,
        _: &Context,
    ) -> Result<(), ValueError> {
        Ok(())
    }
}

impl Consumer for DiscardValue {
    type Context = Context;
    type Error = ValueError;
    fn write(&mut self, _: ScalarRef<'_>, _: &Context) -> Result<(), ValueError> {
        Ok(())
    }
    fn integer_start(
        &mut self,
        _: bool,
        _: Option<usize>,
        _: &Self::Context,
    ) -> Result<(), Self::Error> {
        Ok(())
    }
    fn integer_fragment(&mut self, _: &str, _: &Self::Context) -> Result<(), Self::Error> {
        Ok(())
    }
    fn integer_end(&mut self, _: &Self::Context) -> Result<(), Self::Error> {
        Ok(())
    }
    fn decimal_start(
        &mut self,
        _: sqlaero_transcode::decimal::Header,
        _: &Context,
    ) -> Result<Option<sqlaero_transcode::decimal::Layout>, ValueError> {
        Ok(None)
    }
    fn decimal_fragment(&mut self, _: &str, _: &Context) -> Result<(), ValueError> {
        Ok(())
    }
    fn decimal_end(&mut self, _: &Context) -> Result<(), ValueError> {
        Ok(())
    }
    fn text_start(&mut self, _: Option<usize>, _: &Context) -> Result<(), ValueError> {
        Ok(())
    }
    fn text_fragment(&mut self, _: &str, _: &Context) -> Result<(), ValueError> {
        Ok(())
    }
    fn text_end(&mut self, _: &Context) -> Result<(), ValueError> {
        Ok(())
    }
    fn bytes_start(&mut self, _: usize, _: &Context) -> Result<(), ValueError> {
        Ok(())
    }
    fn bytes_fragment(&mut self, _: &[u8], _: &Context) -> Result<(), ValueError> {
        Ok(())
    }
    fn bytes_end(&mut self, _: &Context) -> Result<(), ValueError> {
        Ok(())
    }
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
                modes(py, value, width, true, &budget).unwrap().capacity(),
                0
            );
        }
        let proc_name = PyString::new(py, "example");
        let args = py.eval(c"range(65536)", None, None).unwrap();
        let types = ScalarTypes::new(py).unwrap();
        let context = Context {
            codec: Codec::new(resolve(None, None).unwrap().charset),
            no_backslash_escapes: false,
            ansi_quotes: false,
            utc_confirmed: true,
            limit: 4096,
        };
        let prepare = |declaration: Option<&Bound<'_, PyAny>>| {
            NativeCall::new(
                &proc_name,
                Some(&args),
                None,
                declaration,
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
            (c"range(65536)", "must be an exact list or tuple"),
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
