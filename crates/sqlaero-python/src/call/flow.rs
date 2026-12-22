//! One CALL's native request sequence; public result ownership stays outside.

use super::Output;
use crate::connection::{
    CommandRole, Connection, ConnectionState, DriveFailure, OpError, ResourcePause,
};
use crate::errors;
use crate::target::mysql::binding::call::{Direction, NativeCall};
use pyo3::prelude::*;
use sqlaero_core::charset::output::OutputCodec;
use sqlaero_core::error::ClientErrorCode;
use sqlaero_core::memory::{Reservation, Scope};
use sqlaero_core::protocol::StatusFlags;
use sqlaero_core::protocol::framing::{MessageWriter, WireError};
use sqlaero_core::result::text::{CommandConfirmation, Response, RowBatch, StreamEvent};
use sqlaero_core::session::query::{Managed, Query, RequestProgress};
use sqlaero_core::session::shared::CommandLease;
use sqlaero_core::transport::deadline::IoBudget;
use std::num::NonZeroUsize;
use std::sync::Arc;

/// Confirmed operation policy. No live setting is refreshed between requests.
#[derive(Clone, Copy)]
pub(crate) struct Policy {
    pub(crate) multi_statements: bool,
    pub(crate) streaming: bool,
    pub(crate) send_limit: usize,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Layout {
    Single,
    Native,
    Combined,
    Split,
}
#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Initialize,
    Call,
    Select,
    Cleanup,
    Done,
    Failed,
}
impl Phase {
    fn name(self) -> &'static str {
        match self {
            Self::Initialize => "initializing private CALL slots",
            Self::Call => "receiving CALL business results",
            Self::Select => "receiving private CALL output",
            Self::Cleanup => "clearing private CALL slots",
            Self::Done => "completed CALL",
            Self::Failed => "failed CALL",
        }
    }
}

/// Only CALL pays for this fixed, checked allocation. No Python live
/// exception, Connection, lease or IoBudget is retained across public returns.
pub(crate) struct Flow {
    state: Box<State>,
    _owner: Reservation,
}
struct State {
    layout: Layout,
    phase: Phase,
    current: Query,
    call: Option<Query>,
    select: Option<Query>,
    cleanup: Option<Query>,
    current_streaming: bool,
    streaming: bool,
    expected: usize,
    output: Arc<Output>,
    private_row: Option<RowBatch>,
    pending_native: Option<RowBatch>,
    native_codec: Option<OutputCodec>,
    output_saved: bool,
    private_header: bool,
    select_codec: Option<OutputCodec>,
    live_codec: Option<OutputCodec>,
    public_codec: Option<OutputCodec>,
    boundary: bool,
    variables_touched: bool,
    call_started: bool,
    call_confirmation: Option<CommandConfirmation>,
    output_received: bool,
    cleanup_attempted: bool,
    cleanup_confirmed: bool,
    last_synchronized: bool,
    interrupted: bool,
    resource_pause: Option<ResourcePause>,
}

fn internal(py: Python<'_>, message: &'static str) -> PyErr {
    errors::client(py, ClientErrorCode::InternalState, message)
}
fn codec(py: Python<'_>, connection: &ConnectionState) -> PyResult<Option<OutputCodec>> {
    match connection.native.facts.lock() {
        Ok(facts) => Ok(facts.metadata_codec()),
        Err(error) => {
            drop(error.into_inner());
            connection.native.retire();
            Err(internal(py, "CALL metadata facts are unavailable"))
        }
    }
}
fn out(status: StatusFlags, metadata: Option<StatusFlags>) -> bool {
    (status | metadata.unwrap_or_default()).contains(StatusFlags::SERVER_PS_OUT_PARAMS)
}
impl Flow {
    #[expect(
        clippy::too_many_arguments,
        reason = "one CALL supplies owned requests and the existing operation's policy and allocation owner"
    )]
    pub(crate) fn new(
        py: Python<'_>,
        connection: &Connection,
        lease: &mut CommandLease<'_>,
        native: NativeCall,
        output: Arc<Output>,
        policy: Policy,
        scope: &Arc<Scope>,
        budget: &IoBudget,
    ) -> PyResult<Self> {
        Self::build(
            py,
            connection,
            native,
            output,
            policy,
            scope,
            budget,
            |bytes| connection.query_job(py, lease, bytes, false),
        )
    }
    #[expect(
        clippy::too_many_arguments,
        reason = "Shared CALL construction receives the existing operation policy, allocation and query factory"
    )]
    pub(crate) fn build(
        py: Python<'_>,
        connection: &ConnectionState,
        native: NativeCall,
        output: Arc<Output>,
        policy: Policy,
        scope: &Arc<Scope>,
        budget: &IoBudget,
        mut make: impl FnMut(Vec<u8>) -> PyResult<Query>,
    ) -> PyResult<Self> {
        let mut query = |bytes: Vec<u8>, streaming: bool, outputs: usize| -> PyResult<Query> {
            MessageWriter::new(bytes.len(), policy.send_limit)
                .map_err(|error| errors::wire(py, error))?;
            let mut q = make(bytes)?;
            if streaming {
                q = q.with_streaming().map_err(|e| errors::query(py, e))?;
            }
            if outputs != 0 {
                q = q
                    .with_managed_outputs(outputs)
                    .map_err(|e| errors::query(py, e))?;
            }
            Ok(q)
        };
        crate::control::check(py, budget)?;
        let prepared = native.call.bytes.first() == Some(&0x17);
        if !matches!(native.call.bytes.first(), Some(3 | 0x17)) {
            return Err(internal(py, "CALL request has an unexpected command byte"));
        }
        let expected = native
            .directions
            .iter()
            .filter(|direction| **direction != Direction::In)
            .count();
        if expected != native.output_positions.len() {
            return Err(internal(
                py,
                "CALL output directions and positions disagree",
            ));
        }
        let combined = if !prepared && expected != 0 && policy.multi_statements {
            native.combined(py, policy.send_limit, budget)?
        } else {
            None
        };
        let NativeCall {
            directions: _,
            output_positions: _,
            initialize,
            call,
            select,
            cleanup,
        } = native;
        let (layout, phase, current, later_call, later_select, later_cleanup, current_streaming) =
            if prepared || expected == 0 {
                if initialize.is_some() || select.is_some() || cleanup.is_some() {
                    return Err(internal(
                        py,
                        "CALL preparation mixed native or IN-only execution with private text requests",
                    ));
                }
                let current = query(
                    call.bytes,
                    policy.streaming,
                    if prepared { expected } else { 0 },
                )?;
                (
                    if prepared {
                        Layout::Native
                    } else {
                        Layout::Single
                    },
                    Phase::Call,
                    current,
                    None,
                    None,
                    None,
                    policy.streaming,
                )
            } else {
                let (Some(initialize), Some(select), Some(cleanup)) = (initialize, select, cleanup)
                else {
                    return Err(internal(
                        py,
                        "Text CALL output preparation omitted a required private request",
                    ));
                };
                // All possible requests, including the sole safe rescue cleanup,
                // are owned and checked before the first request can be sent.
                let cleanup = query(cleanup, false, 0)?;
                if let Some(combined) = combined {
                    let current = query(combined, policy.streaming, 0)?;
                    (
                        Layout::Combined,
                        Phase::Initialize,
                        current,
                        None,
                        None,
                        Some(cleanup),
                        policy.streaming,
                    )
                } else {
                    let current = query(initialize, false, 0)?;
                    let call = query(call.bytes, policy.streaming, 0)?;
                    let select = query(select, false, 0)?;
                    (
                        Layout::Split,
                        Phase::Initialize,
                        current,
                        Some(call),
                        Some(select),
                        Some(cleanup),
                        false,
                    )
                }
            };
        let live_codec = codec(py, connection)?;
        let owner = scope
            .charge(std::mem::size_of::<State>())
            .map_err(|error| crate::output::memory(py, error))?;
        let state = crate::py_util::boxed(
            py,
            State {
                layout,
                phase,
                current,
                call: later_call,
                select: later_select,
                cleanup: later_cleanup,
                current_streaming,
                streaming: policy.streaming,
                expected,
                output,
                private_row: None,
                pending_native: None,
                native_codec: None,
                output_saved: false,
                private_header: false,
                select_codec: None,
                live_codec,
                public_codec: None,
                boundary: false,
                variables_touched: false,
                call_started: false,
                call_confirmation: None,
                output_received: false,
                cleanup_attempted: false,
                cleanup_confirmed: false,
                last_synchronized: true,
                interrupted: false,
                resource_pause: None,
            },
        )?;
        Ok(Self {
            state,
            _owner: owner,
        })
    }
    pub(crate) fn touches_slots(&self) -> bool {
        self.state.phase == Phase::Initialize
    }
    pub(crate) fn awaiting_split_output(&self) -> bool {
        self.state.layout == Layout::Split && self.state.phase == Phase::Select
    }
    pub(crate) fn clearing_slots(&self) -> bool {
        self.state.phase == Phase::Cleanup
    }
    pub(crate) fn async_query(&mut self) -> (&mut Query, bool, bool, bool) {
        let s = &mut self.state;
        (
            &mut s.current,
            s.current_streaming,
            s.layout == Layout::Native && s.expected != 0,
            s.phase == Phase::Call,
        )
    }
    pub(crate) fn accept_async(
        &mut self,
        py: Python<'_>,
        conn: &ConnectionState,
        event: crate::async_cursor::Event,
    ) -> PyResult<Option<crate::async_cursor::Event>> {
        use crate::async_cursor::Event;
        let state = &mut self.state;
        state.progress();
        state.last_synchronized = state.current.is_finished();
        match event {
            Event::Output(status) => {
                state.track(py, conn, status)?;
                state.received_native(py)?;
                Ok(None)
            }
            Event::Buffered(response) if state.phase != Phase::Call => {
                state.accept_private(py, conn, state.phase, response)?;
                Ok(None)
            }
            Event::Buffered(response) => {
                state.accept_public(py, conn, &response)?;
                Ok(Some(Event::Buffered(response)))
            }
            Event::Stream(StreamEvent::End {
                total_rows: None,
                completion,
                ..
            }) if state.phase == Phase::Cleanup => {
                state.track(py, conn, completion.status_flags())?;
                state.cleanup_done(py, conn)?;
                Ok(None)
            }
            Event::Stream(event) if state.phase != Phase::Call => {
                state.accept_private_stream(py, conn, event)?;
                Ok(None)
            }
            Event::Stream(event) => {
                state.public_event(py, conn, &event)?;
                state.boundary = state.phase == Phase::Call;
                Ok(Some(Event::Stream(event)))
            }
        }
    }
    pub(crate) fn has_unread_response(&self) -> bool {
        let query = &self.state.current;
        query.progress() == RequestProgress::AwaitingResponse && !query.is_finished()
    }
    /// Keep the last accepted facts and output owner available while the
    /// command moves between the loop and its native operation.
    pub(crate) fn pending_cleanup(&mut self) -> (Failure, Arc<Output>) {
        let state = &mut self.state;
        state.progress();
        (state.failure(state.phase), state.output.clone())
    }
    pub(crate) fn rescue(
        &mut self,
        py: Python<'_>,
        conn: &ConnectionState,
        error: &PyErr,
    ) -> Option<Failure> {
        let state = &mut self.state;
        state.progress();
        state.last_synchronized = state.current.is_finished();
        state.output.fail();
        let failure = state.failure(state.phase);
        if state.variables_touched && !state.cleanup_confirmed {
            if state.phase != Phase::Cleanup
                && !conn.native.is_closed()
                && (state.last_synchronized || state.has_ordered_cleanup())
            {
                match state.prepare_cleanup(py) {
                    Ok(()) => return Some(failure),
                    Err(secondary) => {
                        errors::additional(py, error, secondary, "clearing private CALL slots")
                    }
                }
            }
            conn.native.retire();
        }
        failure.note(py, error, state.cleanup_confirmed);
        None
    }
    pub(crate) fn is_finished(&self) -> bool {
        matches!(self.state.phase, Phase::Done | Phase::Failed)
    }
    pub(crate) fn call_completed(&self) -> bool {
        self.state.call_confirmation.is_some()
    }
    pub(crate) fn call_confirmation(&self) -> Option<CommandConfirmation> {
        self.state.call_confirmation
    }
    pub(crate) fn resource_pause(&self) -> Option<ResourcePause> {
        self.state.resource_pause
    }
    pub(crate) fn synchronized(&self) -> bool {
        let state = &self.state;
        self.is_finished()
            && state.last_synchronized
            && (!state.variables_touched || state.cleanup_confirmed)
    }
    pub(crate) fn metadata_codec(&self) -> Option<OutputCodec> {
        self.state.public_codec
    }
    pub(crate) fn at_stream_boundary(&self) -> bool {
        let state = &self.state;
        state.phase == Phase::Call
            && ((state.boundary && state.current.at_stream_boundary())
                || state.current.resource_paused())
    }
    pub(crate) fn discard_current_rows(&mut self, py: Python<'_>) -> PyResult<()> {
        if !self.at_stream_boundary() {
            return Err(internal(
                py,
                "CALL discard requires a current public row boundary",
            ));
        }
        self.state
            .current
            .discard_current_rows()
            .map_err(|error| errors::query(py, error))
    }
    pub(crate) fn advance_buffered(
        &mut self,
        py: Python<'_>,
        connection: &Connection,
        lease: &mut CommandLease<'_>,
        budget: &mut IoBudget,
    ) -> PyResult<Option<Response>> {
        if self.state.streaming {
            return Err(internal(py, "Streaming CALL requires streaming delivery"));
        }
        let result = self.state.buffered(py, connection, lease, budget);
        result.map_err(|error| self.state.failed(py, connection, lease, budget, error))
    }
    pub(crate) fn advance_stream_skip(
        &mut self,
        py: Python<'_>,
        connection: &Connection,
        lease: &mut CommandLease<'_>,
        budget: &mut IoBudget,
        remaining: &mut usize,
    ) -> PyResult<Option<StreamEvent>> {
        if !self.at_stream_boundary() {
            return Err(internal(
                py,
                "CALL skip requires a current public row boundary",
            ));
        }
        let state = &mut *self.state;
        state.boundary = false;
        state.resource_pause = None;
        let result = (|| {
            let result =
                connection.drive_stream_skip(py, lease, &mut state.current, budget, remaining);
            let event = state.received(result)?;
            if let Some(event) = &event {
                state.public_event(py, connection, event)?;
            }
            state.boundary = state.phase == Phase::Call;
            Ok(event)
        })();
        result.map_err(|error| state.failed(py, connection, lease, budget, error))
    }

    pub(crate) fn advance_stream(
        &mut self,
        py: Python<'_>,
        connection: &Connection,
        lease: &mut CommandLease<'_>,
        budget: &mut IoBudget,
        row_limit: NonZeroUsize,
    ) -> PyResult<Option<StreamEvent>> {
        if !self.state.streaming {
            return Err(internal(py, "Buffered CALL requires buffered delivery"));
        }
        self.state.boundary = false;
        self.state.resource_pause = None;
        let result = self.state.stream(py, connection, lease, budget, row_limit);
        result.map_err(|error| {
            if self.state.resource_pause.is_some() {
                error
            } else {
                self.state.failed(py, connection, lease, budget, error)
            }
        })
    }
}

impl State {
    fn progress(&mut self) {
        if self.current.progress() != RequestProgress::NotSent {
            if self.layout == Layout::Combined || self.phase == Phase::Initialize {
                self.variables_touched = true;
            }
            if self.layout == Layout::Combined || self.phase == Phase::Call {
                self.call_started = true;
            }
        }
    }
    fn received<T>(&mut self, result: Result<T, DriveFailure>) -> PyResult<T> {
        self.progress();
        match result {
            Ok(value) => {
                self.last_synchronized = self.current.is_finished();
                Ok(value)
            }
            Err(failure) => {
                self.last_synchronized = failure.synchronized();
                if let Some(pause) = failure.resource_pause() {
                    self.resource_pause = Some(pause);
                    // The current Query and private CALL stages remain owned;
                    // a resource pause is not a failed CALL or ready output.
                    return Err(failure.into());
                }
                if self.phase == Phase::Call
                    && let Some(confirmation) = failure.command_set_confirmation()
                {
                    self.call_confirmation = Some(confirmation);
                }
                let error = OpError::from(failure);
                self.interrupted |= matches!(error, OpError::Signal(_));
                Err(error.into())
            }
        }
    }
    fn track(
        &mut self,
        py: Python<'_>,
        connection: &ConnectionState,
        status: StatusFlags,
    ) -> PyResult<()> {
        if status.contains(StatusFlags::SERVER_SESSION_STATE_CHANGED) {
            self.live_codec = codec(py, connection)?;
        }
        Ok(())
    }
    fn more(
        &mut self,
        py: Python<'_>,
        connection: &ConnectionState,
        expected: bool,
    ) -> PyResult<()> {
        if self.current.is_finished() == expected {
            // A structurally valid packet cannot prove an omitted known stage
            // executed. Do not guess a safe replay of its cleanup request.
            self.last_synchronized = false;
            connection.native.retire();
            return Err(errors::wire(
                py,
                WireError::Malformed(
                    "CALL response ended before or beyond its known request stages",
                ),
            ));
        }
        Ok(())
    }
    fn initialized(&mut self, py: Python<'_>, connection: &ConnectionState) -> PyResult<()> {
        self.more(py, connection, self.layout == Layout::Combined)?;
        self.phase = Phase::Call;
        if self.layout == Layout::Split {
            self.current = self
                .call
                .take()
                .ok_or_else(|| internal(py, "CALL request owner is missing"))?;
            self.current_streaming = self.streaming;
        }
        Ok(())
    }
    fn called(
        &mut self,
        py: Python<'_>,
        connection: &ConnectionState,
        confirmation: CommandConfirmation,
    ) -> PyResult<()> {
        self.call_confirmation = Some(confirmation);
        self.more(py, connection, self.layout == Layout::Combined)?;
        if self.layout == Layout::Combined || self.layout == Layout::Split {
            self.phase = Phase::Select;
            if self.layout == Layout::Split {
                self.current = self
                    .select
                    .take()
                    .ok_or_else(|| internal(py, "CALL output request owner is missing"))?;
                self.current_streaming = false;
            }
        } else {
            if self.expected != 0 && !self.output_received {
                return Err(errors::client(
                    py,
                    ClientErrorCode::ParameterCount,
                    "The completed prepared CALL did not return the OUT/INOUT values declared by parameter_modes; check the procedure's actual parameter directions; no CALL request was replayed",
                ));
            }
            // The OUT carrier precedes the actual CALL tail. Only this real
            // successful tail permits publication into the ready-capable owner.
            if self.layout == Layout::Native {
                self.commit_native(py)?;
            }
            self.phase = Phase::Done;
            self.output.finish();
        }
        Ok(())
    }
    fn selected(
        &mut self,
        py: Python<'_>,
        connection: &ConnectionState,
        rows: RowBatch,
        codec: Option<OutputCodec>,
    ) -> PyResult<()> {
        self.output_received = true;
        self.output.save(py, rows, codec)?;
        self.phase = Phase::Cleanup;
        self.output_saved = true;
        if self.layout == Layout::Combined {
            self.more(py, connection, true)?;
        } else {
            self.more(py, connection, false)?;
        }
        if self.layout == Layout::Split {
            self.current = self
                .cleanup
                .take()
                .ok_or_else(|| internal(py, "CALL cleanup request owner is missing"))?;
            self.current_streaming = false;
        }
        Ok(())
    }
    fn received_native(&mut self, py: Python<'_>) -> PyResult<()> {
        if let Some(rows) = self.current.take_call_output() {
            if self.pending_native.is_some() || self.output_saved {
                return Err(internal(py, "CALL returned duplicate native output"));
            }
            self.pending_native = Some(rows);
            self.native_codec = self.live_codec;
            self.output_received = true;
        }
        Ok(())
    }
    fn commit_native(&mut self, py: Python<'_>) -> PyResult<()> {
        if let Some(rows) = self.pending_native.take() {
            self.output.save(py, rows, self.native_codec)?;
            self.output_saved = true;
        }
        Ok(())
    }
    fn no_unmanaged_output(
        &self,
        py: Python<'_>,
        status: StatusFlags,
        metadata: Option<StatusFlags>,
    ) -> PyResult<()> {
        if self.layout == Layout::Native && self.expected == 0 && out(status, metadata) {
            return Err(errors::client(
                py,
                ClientErrorCode::ParameterCount,
                "The prepared CALL returned native OUT/INOUT values, but parameter_modes declared no outputs; the CALL was not replayed",
            ));
        }
        Ok(())
    }
    fn cleanup_done(&mut self, py: Python<'_>, connection: &ConnectionState) -> PyResult<()> {
        self.more(py, connection, false)?;
        self.cleanup_confirmed = true;
        self.last_synchronized = true;
        self.phase = Phase::Done;
        self.output.finish();
        Ok(())
    }
    fn private_buffered(
        &mut self,
        py: Python<'_>,
        connection: &Connection,
        lease: &mut CommandLease<'_>,
        budget: &mut IoBudget,
    ) -> PyResult<()> {
        let phase = self.phase;
        if phase == Phase::Cleanup {
            self.cleanup_attempted = true;
        }
        let result = connection.drive_set(
            py,
            lease,
            &mut self.current,
            budget,
            CommandRole::InternalControl,
        );
        let response = self.received(result)?;
        self.accept_private(py, connection, phase, response)
    }
    fn accept_private(
        &mut self,
        py: Python<'_>,
        connection: &ConnectionState,
        phase: Phase,
        response: Response,
    ) -> PyResult<()> {
        self.track(py, connection, response.completion().status_flags())?;
        match (phase, response) {
            (Phase::Initialize, Response::Command(_)) => self.initialized(py, connection),
            (Phase::Select, Response::Rows(rows)) => {
                self.selected(py, connection, rows.rows, self.live_codec)
            }
            (Phase::Cleanup, Response::Command(_)) => self.cleanup_done(py, connection),
            _ => Err(errors::wire(
                py,
                WireError::Malformed("unexpected private CALL response shape"),
            )),
        }
    }
    fn buffered(
        &mut self,
        py: Python<'_>,
        connection: &Connection,
        lease: &mut CommandLease<'_>,
        budget: &mut IoBudget,
    ) -> PyResult<Option<Response>> {
        loop {
            match self.phase {
                Phase::Done => return Ok(None),
                Phase::Failed => {
                    return Err(internal(py, "Failed CALL cannot be resumed or replayed"));
                }
                Phase::Call => {
                    let response = if self.layout == Layout::Native && self.expected != 0 {
                        let result = connection.drive_managed_set(
                            py,
                            lease,
                            &mut self.current,
                            budget,
                            CommandRole::UserSql,
                        );
                        match self.received(result)? {
                            Managed::Public(response) => response,
                            Managed::InternalOutput { completion, .. } => {
                                self.track(py, connection, completion.status_flags())?;
                                self.received_native(py)?;
                                continue;
                            }
                        }
                    } else {
                        let result = connection.drive_set(
                            py,
                            lease,
                            &mut self.current,
                            budget,
                            CommandRole::UserSql,
                        );
                        self.received(result)?
                    };
                    self.accept_public(py, connection, &response)?;
                    return Ok(Some(response));
                }
                _ => self.private_buffered(py, connection, lease, budget)?,
            }
        }
    }
    fn accept_public(
        &mut self,
        py: Python<'_>,
        connection: &ConnectionState,
        response: &Response,
    ) -> PyResult<()> {
        let metadata = match response {
            Response::Rows(rows) => rows.metadata_status,
            _ => None,
        };
        self.no_unmanaged_output(py, response.completion().status_flags(), metadata)?;
        if matches!(response, Response::Command(_)) {
            self.called(py, connection, CommandConfirmation::from_response(response))?;
        }
        self.track(py, connection, response.completion().status_flags())?;
        if matches!(response, Response::Rows(_)) {
            self.public_codec = self.live_codec;
        }
        Ok(())
    }
    fn public_event(
        &mut self,
        py: Python<'_>,
        connection: &ConnectionState,
        event: &StreamEvent,
    ) -> PyResult<()> {
        match event {
            StreamEvent::Header(header) => {
                self.no_unmanaged_output(py, StatusFlags::empty(), header.metadata_status)?;
                self.public_codec = self.live_codec;
            }
            StreamEvent::End {
                completion,
                metadata_status,
                total_rows,
                ..
            } => {
                self.no_unmanaged_output(py, completion.status_flags(), *metadata_status)?;
                if total_rows.is_none() {
                    self.called(
                        py,
                        connection,
                        CommandConfirmation::from_completion(completion, None),
                    )?;
                }
                self.track(py, connection, completion.status_flags())?;
            }
            StreamEvent::Rows(_) => (),
        }
        Ok(())
    }

    fn stream(
        &mut self,
        py: Python<'_>,
        connection: &Connection,
        lease: &mut CommandLease<'_>,
        budget: &mut IoBudget,
        limit: NonZeroUsize,
    ) -> PyResult<Option<StreamEvent>> {
        loop {
            if self.phase == Phase::Done {
                return Ok(None);
            }
            if self.phase == Phase::Failed {
                return Err(internal(py, "Failed CALL cannot be resumed or replayed"));
            }
            if self.phase != Phase::Call && !self.current_streaming {
                self.private_buffered(py, connection, lease, budget)?;
                continue;
            }
            let public = self.phase == Phase::Call;
            if self.phase == Phase::Cleanup {
                self.drive_cleanup_stream(
                    py,
                    connection,
                    lease,
                    budget,
                    "unexpected private CALL streaming response",
                )?;
                continue;
            }
            let role = if public {
                CommandRole::UserSql
            } else {
                CommandRole::InternalControl
            };
            let event = if self.layout == Layout::Native && self.expected != 0 {
                let result = connection.drive_managed_stream(
                    py,
                    lease,
                    &mut self.current,
                    budget,
                    role,
                    limit,
                );
                match self.received(result)? {
                    Managed::Public(event) => event,
                    Managed::InternalOutput { completion, .. } => {
                        self.track(py, connection, completion.status_flags())?;
                        self.received_native(py)?;
                        continue;
                    }
                }
            } else {
                let result = connection.drive_stream(
                    py,
                    lease,
                    &mut self.current,
                    budget,
                    role,
                    if public { limit } else { NonZeroUsize::MIN },
                );
                self.received(result)?
            };
            if public {
                self.public_event(py, connection, &event)?;
                self.boundary = self.phase == Phase::Call;
                return Ok(Some(event));
            }
            self.accept_private_stream(py, connection, event)?;
        }
    }
    fn accept_private_stream(
        &mut self,
        py: Python<'_>,
        connection: &ConnectionState,
        event: StreamEvent,
    ) -> PyResult<()> {
        match (self.phase, event) {
            (
                Phase::Initialize,
                StreamEvent::End {
                    total_rows: None,
                    completion,
                    ..
                },
            ) => {
                self.track(py, connection, completion.status_flags())?;
                self.initialized(py, connection)?;
            }
            (Phase::Select, StreamEvent::Header(_)) => {
                self.private_header = true;
                self.select_codec = self.live_codec;
            }
            (Phase::Select, StreamEvent::Rows(rows)) => {
                if self.private_row.is_some() || rows.row_count != 1 {
                    return Err(errors::wire(
                        py,
                        WireError::Malformed("private CALL SELECT returned more than one row"),
                    ));
                }
                self.private_row = Some(rows);
            }
            (
                Phase::Select,
                StreamEvent::End {
                    total_rows: Some(1),
                    tail,
                    completion,
                    ..
                },
            ) => {
                self.track(py, connection, completion.status_flags())?;
                if let Some(tail) = tail {
                    if self.private_row.is_some() || tail.row_count != 1 {
                        return Err(errors::wire(
                            py,
                            WireError::Malformed("private CALL SELECT returned more than one row"),
                        ));
                    }
                    self.private_row = Some(tail);
                }
                if !self.private_header {
                    return Err(internal(py, "CALL output has no complete metadata header"));
                }
                let rows = self
                    .private_row
                    .take()
                    .ok_or_else(|| internal(py, "CALL output SELECT returned no complete row"))?;
                self.selected(py, connection, rows, self.select_codec)?;
            }
            _ => {
                return Err(errors::wire(
                    py,
                    WireError::Malformed("unexpected private CALL streaming response"),
                ));
            }
        }
        Ok(())
    }
    fn has_ordered_cleanup(&self) -> bool {
        self.layout == Layout::Combined
            && !self.current.is_finished()
            && (self.phase == Phase::Cleanup || self.phase == Phase::Select && self.output_received)
    }

    fn drive_cleanup_stream(
        &mut self,
        py: Python<'_>,
        connection: &Connection,
        lease: &mut CommandLease<'_>,
        budget: &mut IoBudget,
        unexpected: &'static str,
    ) -> PyResult<()> {
        // This is the existing combined request's final response, not a
        // replacement request. The common parser retains its sequence.
        self.cleanup_attempted = true;
        let result = connection.drive_stream(
            py,
            lease,
            &mut self.current,
            budget,
            CommandRole::InternalControl,
            NonZeroUsize::MIN,
        );
        let event = self.received(result)?;
        match event {
            StreamEvent::End {
                total_rows: None,
                completion,
                ..
            } => {
                self.track(py, connection, completion.status_flags())?;
                self.cleanup_done(py, connection)
            }
            _ => Err(errors::wire(py, WireError::Malformed(unexpected))),
        }
    }

    fn prepare_cleanup(&mut self, py: Python<'_>) -> PyResult<()> {
        if self.cleanup_attempted {
            return Err(internal(
                py,
                "CALL cleanup was already attempted and is not replayed",
            ));
        }
        if !self.has_ordered_cleanup() {
            if !self.last_synchronized {
                return Err(internal(
                    py,
                    "CALL cleanup cannot start with an unread response",
                ));
            }
            self.current = self
                .cleanup
                .take()
                .ok_or_else(|| internal(py, "CALL cleanup request is unavailable"))?;
            self.current_streaming = false;
        }
        self.phase = Phase::Cleanup;
        Ok(())
    }
    fn clean_once(
        &mut self,
        py: Python<'_>,
        connection: &Connection,
        lease: &mut CommandLease<'_>,
        budget: &mut IoBudget,
    ) -> PyResult<()> {
        OpError::check(py, budget).inspect_err(|error| {
            self.interrupted |= matches!(error, OpError::Signal(_));
        })?;
        self.prepare_cleanup(py)?;
        if self.current_streaming {
            self.drive_cleanup_stream(
                py,
                connection,
                lease,
                budget,
                "unexpected CALL cleanup response",
            )
        } else {
            self.private_buffered(py, connection, lease, budget)
        }
    }
    fn failed(
        &mut self,
        py: Python<'_>,
        connection: &Connection,
        lease: &mut CommandLease<'_>,
        budget: &mut IoBudget,
        primary: PyErr,
    ) -> PyErr {
        let stage = self.phase;
        self.progress();
        // An OUT carrier alone does not prove CALL success. A host failure
        // can still leave its completely received row in the native Query.
        if let Some(rows) = self.current.take_call_output() {
            self.output_received = true;
            self.pending_native = Some(rows);
            self.native_codec = connection
                .native
                .facts
                .lock()
                .ok()
                .and_then(|facts| facts.metadata_codec());
        }
        if self.call_confirmation.is_some() && self.last_synchronized {
            if let Err(secondary) = self.commit_native(py) {
                errors::additional(py, &primary, secondary, "retaining confirmed CALL output");
            }
        } else {
            self.pending_native = None;
        }
        let needs_cleanup = self.variables_touched && !self.cleanup_confirmed;
        if needs_cleanup
            && !self.cleanup_attempted
            && !connection.native.is_closed()
            && budget.check().is_ok()
            && (self.last_synchronized || self.has_ordered_cleanup())
            && let Err(secondary) = self.clean_once(py, connection, lease, budget)
        {
            errors::additional(py, &primary, secondary, "clearing private CALL slots");
        }
        if needs_cleanup && !self.cleanup_confirmed || !self.last_synchronized {
            if self.interrupted {
                connection.cancel_checkout();
            }
            connection.native.retire();
        }
        self.output.fail();
        self.phase = Phase::Failed;
        self.boundary = false;
        self.failure(stage)
            .note(py, &primary, self.cleanup_confirmed);
        primary
    }
    fn failure(&self, stage: Phase) -> Failure {
        Failure {
            stage,
            call_started: self.call_started,
            call_completed: self.call_confirmation.is_some(),
            output_received: self.output_received,
            output_saved: self.output_saved,
        }
    }
}

/// Preserve the original CALL facts across a separate cleanup request.
pub(crate) struct Failure {
    stage: Phase,
    call_started: bool,
    call_completed: bool,
    output_received: bool,
    output_saved: bool,
}
impl Failure {
    pub(crate) fn note(&self, py: Python<'_>, primary: &PyErr, cleanup_confirmed: bool) {
        errors::note_format(
            py,
            primary,
            format_args!(
                "while {}; CALL sending started={}, CALL completion confirmed={}, complete OUT carrier received={}, output committed={}, private cleanup confirmed={}; no CALL request was replayed; these facts do not imply transaction commit",
                self.stage.name(),
                self.call_started,
                self.call_completed,
                self.output_received,
                self.output_saved,
                cleanup_confirmed
            ),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn call_job_keeps_only_an_opt_in_control_handle_inline() {
        assert!(std::mem::size_of::<Flow>() <= 64);
        eprintln!(
            "Flow control handle={} bytes; opt-in State={} bytes",
            std::mem::size_of::<Flow>(),
            std::mem::size_of::<State>()
        );
    }

    use crate::target::mysql::binding::PlanMode;
    use pyo3::types::{PyDict, PyModule, PyString};
    use sqlaero_core::result::decode::Options;
    use sqlaero_core::result::value::{FieldValue, RowEncoding};
    use sqlaero_core::session::query::QueryError;
    use sqlaero_core::transport::deadline::TimeoutKind;
    use std::path::PathBuf;
    use std::time::Duration;

    const LIMIT: usize = 16 * 1024 * 1024;
    fn budget() -> IoBudget {
        IoBudget::new(
            TimeoutKind::Operation,
            Some(Duration::from_secs(5)),
            None,
            None,
        )
    }
    fn connected(py: Python<'_>, label: &str, multi: bool) -> Py<Connection> {
        connected_compressed(py, label, multi, None)
    }
    fn connected_compressed(
        py: Python<'_>,
        label: &str,
        multi: bool,
        compression: Option<&str>,
    ) -> Py<Connection> {
        let root =
            PathBuf::from(std::env::var_os("SQLAERO_TEST_MYSQL_ROOT").expect("owned fixture root"));
        let state = py
            .import("json")
            .unwrap()
            .call_method1(
                "loads",
                (std::fs::read_to_string(root.join(label).join("state.json")).unwrap(),),
            )
            .unwrap();
        let module = PyModule::new(py, "_call_flow_test_native").unwrap();
        crate::_sqlaero(&module).unwrap();
        let kwargs = PyDict::new(py);
        kwargs.set_item("user", "sqlaero").unwrap();
        kwargs
            .set_item("password", state.get_item("test_password").unwrap())
            .unwrap();
        kwargs.set_item("database", "sqlaero_test").unwrap();
        kwargs
            .set_item(
                "unix_socket",
                root.join(format!("{label}.sock")).to_str().unwrap(),
            )
            .unwrap();
        kwargs.set_item("operation_timeout", 5).unwrap();
        kwargs.set_item("multi_statements", multi).unwrap();
        if let Some(compression) = compression {
            kwargs.set_item("compression", compression).unwrap();
        }
        module
            .getattr("connect")
            .unwrap()
            .call((), Some(&kwargs))
            .unwrap()
            .extract()
            .unwrap()
    }
    fn sql(
        py: Python<'_>,
        connection: &Connection,
        lease: &mut CommandLease<'_>,
        source: &str,
    ) -> Response {
        let mut request = vec![3];
        request.extend_from_slice(source.as_bytes());
        let job = connection.query_job(py, lease, request, false).unwrap();
        connection
            .drive(py, lease, job, &mut budget(), CommandRole::UserSql)
            .map_err(PyErr::from)
            .unwrap()
    }
    fn option_counter(
        py: Python<'_>,
        connection: &Connection,
        lease: &mut CommandLease<'_>,
    ) -> u64 {
        let Response::Rows(rows) = sql(
            py,
            connection,
            lease,
            "SHOW SESSION STATUS LIKE 'Com_set_option'",
        ) else {
            panic!("option counter")
        };
        std::str::from_utf8(rows.row(0).unwrap()[1].get(&rows.bytes).unwrap().unwrap())
            .unwrap()
            .parse()
            .unwrap()
    }
    fn native_call(
        py: Python<'_>,
        connection: &Connection,
        lease: &mut CommandLease<'_>,
        name: &str,
        prepared: bool,
        budget: &mut IoBudget,
    ) -> (NativeCall, String) {
        let prefix = if prepared {
            String::new()
        } else {
            super::super::slot_prefix(py, connection)
                .unwrap()
                .to_owned()
        };
        let proc_name = PyString::new(py, name);
        let args = py.eval(c"(5,None,10)", None, None).unwrap();
        let modes = py.eval(c"('IN','OUT','INOUT')", None, None).unwrap();
        let (context, ansi, _) = connection.context(py).unwrap();
        let mut native = {
            let types = connection.types.borrow(py);
            NativeCall::new(
                &proc_name,
                Some(&args),
                None,
                Some(&modes),
                &prefix,
                if prepared {
                    PlanMode::PreparedNative
                } else {
                    PlanMode::Text
                },
                &types,
                &context,
                ansi,
                budget,
            )
            .unwrap()
        };
        if prepared {
            let template = native.call.prepared.as_ref().unwrap().clone();
            let id =
                crate::statement::resolve(py, connection, lease, template, budget, None).unwrap();
            native.call.bytes[1..5].copy_from_slice(&id.to_le_bytes());
        }
        (native, prefix)
    }
    fn numbers(rows: &RowBatch) -> Vec<Vec<i64>> {
        (0..rows.row_count)
            .map(|index| {
                rows.columns
                    .iter()
                    .zip(rows.row(index).unwrap())
                    .map(|(column, cell)| {
                        let raw = cell.get(&rows.bytes).unwrap().unwrap();
                        if rows.encoding == RowEncoding::Text {
                            std::str::from_utf8(raw).unwrap().parse().unwrap()
                        } else {
                            match sqlaero_core::protocol::binary::value(column, raw).unwrap() {
                                FieldValue::Signed(value) => value,
                                FieldValue::Unsigned(value) => i64::try_from(value).unwrap(),
                                _ => panic!("numeric native field"),
                            }
                        }
                    })
                    .collect()
            })
            .collect()
    }
    fn drain(
        py: Python<'_>,
        connection: &Connection,
        lease: &mut CommandLease<'_>,
        flow: &mut Flow,
        budget: &mut IoBudget,
        streaming: bool,
        discard: bool,
    ) -> PyResult<Vec<Option<usize>>> {
        let mut ends = Vec::new();
        loop {
            if streaming {
                let Some(event) = flow.advance_stream(
                    py,
                    connection,
                    lease,
                    budget,
                    NonZeroUsize::new(4).unwrap(),
                )?
                else {
                    break;
                };
                match event {
                    StreamEvent::Header(_) => {
                        assert!(flow.at_stream_boundary());
                        if discard {
                            flow.discard_current_rows(py)?;
                        }
                    }
                    StreamEvent::Rows(_) => assert!(!discard),
                    StreamEvent::End { total_rows, .. } => ends.push(total_rows),
                }
            } else {
                let Some(response) = flow.advance_buffered(py, connection, lease, budget)? else {
                    break;
                };
                ends.push(match response {
                    Response::Rows(rows) => Some(rows.row_count),
                    Response::Command(_) => None,
                    Response::Counted { .. } => panic!("no counted-only CALL set"),
                });
            }
        }
        Ok(ends)
    }

    #[test]
    #[ignore = "requires C's two owned MySQL fixtures and CP313 embedded test runner"]
    fn real_text_combined_split_and_prepared_preserve_business_output_and_cleanup() {
        Python::initialize();
        Python::attach(|py| {
            for label in ["84", "97"] {
                for prepared in [false, true] {
                    for multi in [false, true] {
                        for streaming in [false, true] {
                            let owner = connected(py, label, multi);
                            let connection = owner.borrow(py);
                            let mut operation = budget();
                            let mut lease = connection.acquire(py, &mut operation).unwrap();
                            sql(
                                py,
                                &connection,
                                &mut lease,
                                "DROP PROCEDURE IF EXISTS c_flow_ok",
                            );
                            sql(
                                py,
                                &connection,
                                &mut lease,
                                "CREATE PROCEDURE c_flow_ok(IN a BIGINT,OUT b BIGINT,INOUT c BIGINT) BEGIN SELECT a AS n WHERE FALSE; SELECT a AS n; SELECT a AS n UNION ALL SELECT a+1 UNION ALL SELECT a+2; SET b=-9223372036854775808; SET c=c+1; END",
                            );
                            let (native, prefix) = native_call(
                                py,
                                &connection,
                                &mut lease,
                                "c_flow_ok",
                                prepared,
                                &mut operation,
                            );
                            let output = Output::new(
                                py,
                                &native.output_positions,
                                Options::default(),
                                Arc::clone(&connection.native.result_pool),
                                LIMIT,
                            )
                            .unwrap();
                            let scope =
                                Scope::new(Arc::clone(&connection.native.result_pool), LIMIT)
                                    .unwrap();
                            let mut flow = Flow::new(
                                py,
                                &connection,
                                &mut lease,
                                native,
                                Arc::clone(&output),
                                Policy {
                                    multi_statements: multi,
                                    streaming,
                                    send_limit: connection.context(py).unwrap().0.limit,
                                },
                                &scope,
                                &operation,
                            )
                            .unwrap();
                            assert_eq!(flow.state.layout == Layout::Combined, !prepared && multi);
                            assert_eq!(
                                drain(
                                    py,
                                    &connection,
                                    &mut lease,
                                    &mut flow,
                                    &mut operation,
                                    streaming,
                                    streaming
                                )
                                .unwrap(),
                                [Some(0), Some(1), Some(3), None]
                            );
                            assert!(
                                flow.is_finished() && flow.synchronized() && flow.call_completed()
                            );
                            assert!(flow.call_confirmation().is_some());
                            assert!(flow.state.output_received && output.is_ready());
                            assert_eq!(numbers(output.rows.get().unwrap()), [vec![i64::MIN, 11]]);
                            if !prepared {
                                assert!(flow.state.cleanup_confirmed);
                                let Response::Rows(rows) = sql(
                                    py,
                                    &connection,
                                    &mut lease,
                                    &format!("SELECT @{prefix}0 IS NULL,@{prefix}1 IS NULL"),
                                ) else {
                                    panic!("slot check")
                                };
                                assert_eq!(numbers(&rows), [vec![1, 1]]);
                            }
                            assert_eq!(
                                flow.metadata_codec().map(OutputCodec::name),
                                Some("utf8mb4")
                            );
                            assert!(!connection.native.is_closed());
                            eprintln!(
                                "MySQL {label} prepared={prepared} multi={multi} streaming={streaming}: business 0/1/3+tail, exact native outputs, cleanup confirmed"
                            );
                            sql(py, &connection, &mut lease, "DROP PROCEDURE c_flow_ok");
                            drop(lease);
                            drop(connection);
                            owner.bind(py).call_method0("close").unwrap();
                        }
                    }
                }
            }
        });
    }

    #[test]
    #[ignore = "requires C's two owned MySQL fixtures and CP313 embedded test runner"]
    fn real_call_error_cleans_once_and_cleanup_error_preserves_confirmed_values() {
        Python::initialize();
        Python::attach(|py| {
            for label in ["84", "97"] {
                for multi in [false, true] {
                    for cleanup_error in [false, true] {
                        let owner = connected(py, label, multi);
                        let connection = owner.borrow(py);
                        let mut operation = budget();
                        let mut lease = connection.acquire(py, &mut operation).unwrap();
                        sql(
                            py,
                            &connection,
                            &mut lease,
                            "DROP PROCEDURE IF EXISTS c_flow_error",
                        );
                        let body = if cleanup_error {
                            "SET b=99; SET c=c+1;"
                        } else {
                            "SET b=99; SIGNAL SQLSTATE '45000' SET MESSAGE_TEXT='c flow primary';"
                        };
                        sql(
                            py,
                            &connection,
                            &mut lease,
                            &format!(
                                "CREATE PROCEDURE c_flow_error(IN a BIGINT,OUT b BIGINT,INOUT c BIGINT) BEGIN {body} END"
                            ),
                        );
                        let (mut native, prefix) = native_call(
                            py,
                            &connection,
                            &mut lease,
                            "c_flow_error",
                            false,
                            &mut operation,
                        );
                        if cleanup_error {
                            native.cleanup = Some(b"\x03THIS IS NOT SQL".to_vec());
                        }
                        let output = Output::new(
                            py,
                            &native.output_positions,
                            Options::default(),
                            Arc::clone(&connection.native.result_pool),
                            LIMIT,
                        )
                        .unwrap();
                        let scope =
                            Scope::new(Arc::clone(&connection.native.result_pool), LIMIT).unwrap();
                        let mut flow = Flow::new(
                            py,
                            &connection,
                            &mut lease,
                            native,
                            Arc::clone(&output),
                            Policy {
                                multi_statements: multi,
                                streaming: false,
                                send_limit: LIMIT,
                            },
                            &scope,
                            &operation,
                        )
                        .unwrap();
                        let error = drain(
                            py,
                            &connection,
                            &mut lease,
                            &mut flow,
                            &mut operation,
                            false,
                            false,
                        )
                        .unwrap_err();
                        assert_eq!(
                            error
                                .value(py)
                                .getattr("code")
                                .unwrap()
                                .extract::<u16>()
                                .unwrap(),
                            if cleanup_error { 1064 } else { 1644 }
                        );
                        assert_eq!(flow.call_completed(), cleanup_error);
                        assert_eq!(output.is_ready(), cleanup_error);
                        assert_eq!(connection.native.is_closed(), cleanup_error);
                        assert!(flow.state.cleanup_attempted);
                        assert_eq!(flow.state.cleanup_confirmed, !cleanup_error);
                        if cleanup_error {
                            assert_eq!(numbers(output.rows.get().unwrap()), [vec![99, 11]]);
                        } else {
                            assert!(flow.synchronized());
                            let Response::Rows(rows) = sql(
                                py,
                                &connection,
                                &mut lease,
                                &format!("SELECT @{prefix}0 IS NULL,@{prefix}1 IS NULL"),
                            ) else {
                                panic!("cleaned slots")
                            };
                            assert_eq!(numbers(&rows), [vec![1, 1]]);
                            sql(py, &connection, &mut lease, "DROP PROCEDURE c_flow_error");
                        }
                        drop(lease);
                        drop(connection);
                        owner.bind(py).call_method0("close").unwrap();
                        if cleanup_error {
                            let observer = connected(py, label, false);
                            let connection = observer.borrow(py);
                            let mut operation = budget();
                            let mut lease = connection.acquire(py, &mut operation).unwrap();
                            sql(py, &connection, &mut lease, "DROP PROCEDURE c_flow_error");
                            drop(lease);
                            drop(connection);
                            observer.bind(py).call_method0("close").unwrap();
                        }
                    }
                }
            }
        });
    }

    #[test]
    #[ignore = "requires C's fixture for host state and a controlled native socket peer"]
    fn complete_native_out_requires_a_confirmed_tail_even_after_err_truncation_or_expiry() {
        use sqlaero_core::protocol::framing::{self, Sequence};
        use sqlaero_core::transport::channel::{Channel, ControlStep};
        use sqlaero_core::transport::deadline::Direction;
        use sqlaero_core::transport::socket::Transport;
        use std::io::Write;
        use std::net::TcpListener;
        Python::initialize();
        Python::attach(|py| {
            for streaming in [false, true] {
                for tail in 0..3 {
                    let truncated = tail == 1;
                    let expired = tail == 2;
                    let owner = connected(py, "84", false);
                    let connection = owner.borrow(py);
                    let mut operation = budget();
                    let mut lease = connection.acquire(py, &mut operation).unwrap();
                    let (context, ansi, _) = connection.context(py).unwrap();
                    let proc_name = PyString::new(py, "c_flow_controlled");
                    let args = py.eval(c"(5,None,10)", None, None).unwrap();
                    let modes = py.eval(c"('IN','OUT','INOUT')", None, None).unwrap();
                    let mut native = NativeCall::new(
                        &proc_name,
                        Some(&args),
                        None,
                        Some(&modes),
                        "",
                        PlanMode::PreparedNative,
                        &connection.types.borrow(py),
                        &context,
                        ansi,
                        &operation,
                    )
                    .unwrap();
                    native.call.bytes[1..5].copy_from_slice(&42_u32.to_le_bytes());
                    let request = native.call.bytes.clone();
                    let output = Output::new(
                        py,
                        &native.output_positions,
                        Options::default(),
                        Arc::clone(&connection.native.result_pool),
                        LIMIT,
                    )
                    .unwrap();
                    let scope =
                        Scope::new(Arc::clone(&connection.native.result_pool), LIMIT).unwrap();
                    let mut flow = Flow::new(
                        py,
                        &connection,
                        &mut lease,
                        native,
                        Arc::clone(&output),
                        Policy {
                            multi_statements: false,
                            streaming,
                            send_limit: LIMIT,
                        },
                        &scope,
                        &operation,
                    )
                    .unwrap();
                    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
                    let address = listener.local_addr().unwrap();
                    let server = std::thread::spawn(move || {
                        let (mut socket, _) = listener.accept().unwrap();
                        socket
                            .set_read_timeout(Some(Duration::from_secs(3)))
                            .unwrap();
                        let mut sequence = Sequence::default();
                        assert_eq!(
                            framing::read_message(&mut socket, &mut sequence, LIMIT).unwrap(),
                            request
                        );
                        framing::write_message(&mut socket, &[2], &mut sequence, LIMIT).unwrap();
                        for name in [b"b", b"c"] {
                            let mut column = Vec::new();
                            for label in [b"def".as_slice(), b"", b"", b"", name.as_slice(), b""] {
                                column.push(label.len() as u8);
                                column.extend_from_slice(label);
                            }
                            column.extend_from_slice(&[12, 63, 0, 20, 0, 0, 0, 8, 0, 0, 0, 0, 0]);
                            framing::write_message(&mut socket, &column, &mut sequence, LIMIT)
                                .unwrap();
                        }
                        let mut row = vec![0, 0];
                        row.extend_from_slice(&99_i64.to_le_bytes());
                        row.extend_from_slice(&11_i64.to_le_bytes());
                        framing::write_message(&mut socket, &row, &mut sequence, LIMIT).unwrap();
                        let flags = (StatusFlags::SERVER_STATUS_AUTOCOMMIT
                            | StatusFlags::SERVER_MORE_RESULTS_EXISTS
                            | StatusFlags::SERVER_PS_OUT_PARAMS)
                            .bits()
                            .to_le_bytes();
                        framing::write_message(
                            &mut socket,
                            &[0xfe, 0, 0, flags[0], flags[1], 0, 0, 0],
                            &mut sequence,
                            LIMIT,
                        )
                        .unwrap();
                        if truncated {
                            socket
                                .write_all(&[10, 0, 0, sequence.next(), 0xfe, 0])
                                .unwrap();
                        } else {
                            framing::write_message(
                                &mut socket,
                                b"\xff\x28\x04#42000controlled CALL tail error",
                                &mut sequence,
                                LIMIT,
                            )
                            .unwrap();
                        }
                    });
                    let mut channel = Channel::new(Transport::tcp(address).unwrap(), false);
                    while !channel.connected().unwrap() {
                        channel.wait(Direction::Write, &mut operation).unwrap();
                    }
                    loop {
                        let internal = if streaming {
                            match flow
                                .state
                                .current
                                .advance_managed_stream(
                                    &mut channel,
                                    &mut operation,
                                    NonZeroUsize::MIN,
                                )
                                .unwrap()
                            {
                                ControlStep::Ready(Managed::InternalOutput { .. }) => true,
                                ControlStep::Control => false,
                                _ => panic!("carrier remains internal"),
                            }
                        } else {
                            match flow
                                .state
                                .current
                                .advance_managed(&mut channel, &mut operation)
                                .unwrap()
                            {
                                ControlStep::Ready(Managed::InternalOutput { .. }) => true,
                                ControlStep::Control => false,
                                _ => panic!("carrier remains internal"),
                            }
                        };
                        if internal {
                            break;
                        }
                    }
                    flow.state.received_native(py).unwrap();
                    assert!(!flow.call_completed());
                    assert!(
                        output.rows.get().is_none(),
                        "OUT must not enter the ready-capable owner before CALL tail"
                    );
                    assert!(!output.is_ready());
                    assert!(flow.state.output_received && flow.state.pending_native.is_some());
                    assert!(
                        output.get(py, connection.output_types()).unwrap().is_none(),
                        "getter before CALL tail"
                    );
                    if expired {
                        // A completed carrier cannot override the original
                        // operation's exhausted budget before reading its tail.
                        operation =
                            IoBudget::new(TimeoutKind::Operation, Some(Duration::ZERO), None, None);
                    }
                    let error = loop {
                        let result = if streaming {
                            flow.state
                                .current
                                .advance_managed_stream(
                                    &mut channel,
                                    &mut operation,
                                    NonZeroUsize::MIN,
                                )
                                .map(|step| match step {
                                    ControlStep::Control => (),
                                    _ => panic!("no successful CALL tail"),
                                })
                        } else {
                            flow.state
                                .current
                                .advance_managed(&mut channel, &mut operation)
                                .map(|step| match step {
                                    ControlStep::Control => (),
                                    _ => panic!("no successful CALL tail"),
                                })
                        };
                        if let Err(error) = result {
                            break error;
                        }
                    };
                    assert_eq!(
                        matches!(
                            error,
                            QueryError::Result(sqlaero_core::result::text::ResultError::Server(_))
                        ),
                        !truncated && !expired
                    );
                    if expired {
                        assert_eq!(operation.check(), Err(TimeoutKind::Operation));
                    }
                    let primary = errors::query_with_codec(py, &error, None);
                    flow.state.last_synchronized = flow.state.current.received_server_err();
                    let _original =
                        flow.state
                            .failed(py, &connection, &mut lease, &mut operation, primary);
                    assert!(
                        flow.state.output_received,
                        "actual carrier observation is retained"
                    );
                    assert!(
                        flow.state.pending_native.is_none(),
                        "unconfirmed row is discarded"
                    );
                    assert!(!flow.call_completed() && flow.call_confirmation().is_none());
                    assert!(!output.is_ready() && output.rows.get().is_none());
                    assert!(
                        output.get(py, connection.output_types()).unwrap().is_none(),
                        "getter after failed/unconfirmed CALL"
                    );
                    server.join().unwrap();
                    drop(lease);
                    drop(connection);
                    owner.bind(py).call_method0("close").unwrap();
                }
            }
        });
    }

    #[test]
    #[ignore = "requires C's two owned MySQL fixtures"]
    fn capacity_preflight_splits_without_toggling_multi_statements() {
        Python::initialize();
        Python::attach(|py| {
            for label in ["84", "97"] {
                for streaming in [false, true] {
                    let owner = connected(py, label, true);
                    let connection = owner.borrow(py);
                    let mut operation = budget();
                    let mut lease = connection.acquire(py, &mut operation).unwrap();
                    sql(
                        py,
                        &connection,
                        &mut lease,
                        "DROP PROCEDURE IF EXISTS c_flow_capacity",
                    );
                    sql(
                        py,
                        &connection,
                        &mut lease,
                        "CREATE PROCEDURE c_flow_capacity(IN a BIGINT,OUT b BIGINT,INOUT c BIGINT) BEGIN SET b=a; SET c=c+1; END",
                    );
                    let options_before = option_counter(py, &connection, &mut lease);
                    let (native, _) = native_call(
                        py,
                        &connection,
                        &mut lease,
                        "c_flow_capacity",
                        false,
                        &mut operation,
                    );
                    let limit = [
                        native.initialize.as_ref().unwrap().len(),
                        native.call.bytes.len(),
                        native.select.as_ref().unwrap().len(),
                        native.cleanup.as_ref().unwrap().len(),
                    ]
                    .into_iter()
                    .max()
                    .unwrap();
                    assert!(native.combined(py, limit, &operation).unwrap().is_none());
                    let output = Output::new(
                        py,
                        &native.output_positions,
                        Options::default(),
                        Arc::clone(&connection.native.result_pool),
                        LIMIT,
                    )
                    .unwrap();
                    let scope =
                        Scope::new(Arc::clone(&connection.native.result_pool), LIMIT).unwrap();
                    let mut flow = Flow::new(
                        py,
                        &connection,
                        &mut lease,
                        native,
                        Arc::clone(&output),
                        Policy {
                            multi_statements: true,
                            streaming,
                            send_limit: limit,
                        },
                        &scope,
                        &operation,
                    )
                    .unwrap();
                    assert!(flow.state.layout == Layout::Split);
                    assert_eq!(
                        drain(
                            py,
                            &connection,
                            &mut lease,
                            &mut flow,
                            &mut operation,
                            streaming,
                            false
                        )
                        .unwrap(),
                        [None]
                    );
                    assert_eq!(numbers(output.rows.get().unwrap()), [vec![5, 11]]);
                    assert_eq!(
                        connection.native.facts.lock().unwrap().multi_statements,
                        Some(true)
                    );
                    // Both private SQL SET statements share this server counter
                    // with wire COM_SET_OPTION. The exact +2 excludes a hidden
                    // capability toggle in addition to init and cleanup.
                    assert_eq!(
                        option_counter(py, &connection, &mut lease),
                        options_before + 2
                    );
                    sql(
                        py,
                        &connection,
                        &mut lease,
                        "DROP PROCEDURE c_flow_capacity",
                    );
                    drop(lease);
                    drop(connection);
                    owner.bind(py).call_method0("close").unwrap();
                }
            }
        });
    }

    #[test]
    #[ignore = "requires C's two owned MySQL fixtures"]
    fn private_codec_changes_do_not_reinterpret_the_public_header() {
        Python::initialize();
        Python::attach(|py| {
            for label in ["84", "97"] {
                for multi in [false, true] {
                    for streaming in [false, true] {
                        let owner = connected(py, label, multi);
                        let connection = owner.borrow(py);
                        let mut operation = budget();
                        let mut lease = connection.acquire(py, &mut operation).unwrap();
                        sql(
                            py,
                            &connection,
                            &mut lease,
                            "DROP PROCEDURE IF EXISTS c_flow_codec",
                        );
                        sql(
                            py,
                            &connection,
                            &mut lease,
                            "CREATE PROCEDURE c_flow_codec(OUT b TEXT) BEGIN SELECT 'é' AS `é`; SET SESSION character_set_results='latin1'; SET b='ö'; END",
                        );
                        let prefix = super::super::slot_prefix(py, &connection).unwrap();
                        let name = PyString::new(py, "c_flow_codec");
                        let args = py.eval(c"(None,)", None, None).unwrap();
                        let modes = py.eval(c"('OUT',)", None, None).unwrap();
                        let (context, ansi, _) = connection.context(py).unwrap();
                        let native = NativeCall::new(
                            &name,
                            Some(&args),
                            None,
                            Some(&modes),
                            prefix,
                            PlanMode::Text,
                            &connection.types.borrow(py),
                            &context,
                            ansi,
                            &operation,
                        )
                        .unwrap();
                        let output = Output::new(
                            py,
                            &native.output_positions,
                            Options::default(),
                            Arc::clone(&connection.native.result_pool),
                            LIMIT,
                        )
                        .unwrap();
                        let scope =
                            Scope::new(Arc::clone(&connection.native.result_pool), LIMIT).unwrap();
                        let mut flow = Flow::new(
                            py,
                            &connection,
                            &mut lease,
                            native,
                            Arc::clone(&output),
                            Policy {
                                multi_statements: multi,
                                streaming,
                                send_limit: LIMIT,
                            },
                            &scope,
                            &operation,
                        )
                        .unwrap();
                        assert_eq!(
                            drain(
                                py,
                                &connection,
                                &mut lease,
                                &mut flow,
                                &mut operation,
                                streaming,
                                false
                            )
                            .unwrap(),
                            [Some(1), None]
                        );
                        assert_eq!(flow.metadata_codec().unwrap().name(), "utf8mb4");
                        assert_eq!(output.codec.get().unwrap().name(), "latin1");
                        let rows = output.rows.get().unwrap();
                        assert_eq!(
                            rows.row(0).unwrap()[0].get(&rows.bytes).unwrap().unwrap(),
                            b"\xf6"
                        );
                        assert!(output.is_ready());
                        sql(py, &connection, &mut lease, "DROP PROCEDURE c_flow_codec");
                        drop(lease);
                        drop(connection);
                        owner.bind(py).call_method0("close").unwrap();
                    }
                }
            }
        });
    }

    #[test]
    #[ignore = "requires C's two owned MySQL fixtures"]
    fn in_only_calls_do_not_allocate_slots_and_prepared_direction_mismatch_is_late() {
        Python::initialize();
        Python::attach(|py| {
            for label in ["84", "97"] {
                for prepared in [false, true] {
                    for streaming in [false, true] {
                        for mismatch in [false, true] {
                            if mismatch && !prepared {
                                continue;
                            }
                            let owner = connected(py, label, false);
                            let connection = owner.borrow(py);
                            let mut operation = budget();
                            let mut lease = connection.acquire(py, &mut operation).unwrap();
                            sql(
                                py,
                                &connection,
                                &mut lease,
                                "DROP PROCEDURE IF EXISTS c_flow_in",
                            );
                            let source = if mismatch {
                                "CREATE PROCEDURE c_flow_in(IN a BIGINT,OUT b BIGINT,INOUT c BIGINT) BEGIN SELECT a; SET b=99; SET c=c+1; END"
                            } else {
                                "CREATE PROCEDURE c_flow_in(IN a BIGINT) SELECT a"
                            };
                            sql(py, &connection, &mut lease, source);
                            let args = if mismatch {
                                py.eval(c"(5,None,10)", None, None).unwrap()
                            } else {
                                py.eval(c"(7,)", None, None).unwrap()
                            };
                            let (context, ansi, _) = connection.context(py).unwrap();
                            let mut native = NativeCall::new(
                                &PyString::new(py, "c_flow_in"),
                                Some(&args),
                                None,
                                None,
                                "",
                                if prepared {
                                    PlanMode::PreparedNative
                                } else {
                                    PlanMode::Text
                                },
                                &connection.types.borrow(py),
                                &context,
                                ansi,
                                &operation,
                            )
                            .unwrap();
                            assert!(native.output_positions.is_empty());
                            assert!(
                                native.initialize.is_none()
                                    && native.select.is_none()
                                    && native.cleanup.is_none()
                            );
                            assert!(connection.call_slots.get().is_none());
                            if prepared {
                                let template = native.call.prepared.as_ref().unwrap().clone();
                                let id = crate::statement::resolve(
                                    py,
                                    &connection,
                                    &mut lease,
                                    template,
                                    &mut operation,
                                    None,
                                )
                                .unwrap();
                                native.call.bytes[1..5].copy_from_slice(&id.to_le_bytes());
                            }
                            let output = Output::new(
                                py,
                                &[],
                                Options::default(),
                                Arc::clone(&connection.native.result_pool),
                                LIMIT,
                            )
                            .unwrap();
                            let scope =
                                Scope::new(Arc::clone(&connection.native.result_pool), LIMIT)
                                    .unwrap();
                            let mut flow = Flow::new(
                                py,
                                &connection,
                                &mut lease,
                                native,
                                Arc::clone(&output),
                                Policy {
                                    multi_statements: false,
                                    streaming,
                                    send_limit: LIMIT,
                                },
                                &scope,
                                &operation,
                            )
                            .unwrap();
                            let result = drain(
                                py,
                                &connection,
                                &mut lease,
                                &mut flow,
                                &mut operation,
                                streaming,
                                false,
                            );
                            if mismatch {
                                let error = result.unwrap_err();
                                assert_eq!(
                                    error
                                        .value(py)
                                        .getattr("code")
                                        .unwrap()
                                        .extract::<u32>()
                                        .unwrap(),
                                    ClientErrorCode::ParameterCount as u32
                                );
                                assert!(!flow.call_completed() && !output.is_ready());
                                assert!(
                                    connection.native.is_closed(),
                                    "the actual OUT terminator still has an unread CALL tail"
                                );
                                assert!(flow.call_confirmation().is_none());
                            } else {
                                assert_eq!(result.unwrap(), [Some(1), None]);
                                assert!(
                                    flow.call_completed()
                                        && flow.synchronized()
                                        && output.is_ready()
                                );
                                let result = output.get(py, connection.output_types()).unwrap();
                                assert_eq!(result.len().unwrap(), 0);
                            }
                            assert!(connection.call_slots.get().is_none());
                            if !mismatch {
                                sql(py, &connection, &mut lease, "DROP PROCEDURE c_flow_in");
                            }
                            drop(lease);
                            drop(connection);
                            owner.bind(py).call_method0("close").unwrap();
                            if mismatch {
                                let observer = connected(py, label, false);
                                let connection = observer.borrow(py);
                                let mut operation = budget();
                                let mut lease = connection.acquire(py, &mut operation).unwrap();
                                sql(py, &connection, &mut lease, "DROP PROCEDURE c_flow_in");
                                drop(lease);
                                drop(connection);
                                observer.bind(py).call_method0("close").unwrap();
                            }
                        }
                    }
                }
            }
        });
    }

    #[test]
    #[ignore = "requires C's two owned MySQL fixtures"]
    fn compressed_call_sequences_reuse_the_common_driver() {
        Python::initialize();
        Python::attach(|py| {
            for (label, algorithm, prepared, streaming) in [
                ("84", "zlib", false, false),
                ("84", "zstd", true, true),
                ("97", "zlib", true, false),
                ("97", "zstd", false, true),
            ] {
                let owner = connected_compressed(py, label, !prepared, Some(algorithm));
                let actual = owner
                    .bind(py)
                    .getattr("compression")
                    .unwrap()
                    .getattr("algorithms")
                    .unwrap()
                    .extract::<Vec<String>>()
                    .unwrap();
                assert_eq!(actual, [algorithm]);
                let connection = owner.borrow(py);
                let mut operation = budget();
                let mut lease = connection.acquire(py, &mut operation).unwrap();
                sql(
                    py,
                    &connection,
                    &mut lease,
                    "DROP PROCEDURE IF EXISTS c_flow_compressed",
                );
                sql(
                    py,
                    &connection,
                    &mut lease,
                    "CREATE PROCEDURE c_flow_compressed(IN a BIGINT,OUT b BIGINT,INOUT c BIGINT) BEGIN SELECT REPEAT('x',30000); SET b=a; SET c=c+1; END",
                );
                let (native, _) = native_call(
                    py,
                    &connection,
                    &mut lease,
                    "c_flow_compressed",
                    prepared,
                    &mut operation,
                );
                let output = Output::new(
                    py,
                    &native.output_positions,
                    Options::default(),
                    Arc::clone(&connection.native.result_pool),
                    LIMIT,
                )
                .unwrap();
                let scope = Scope::new(Arc::clone(&connection.native.result_pool), LIMIT).unwrap();
                let mut flow = Flow::new(
                    py,
                    &connection,
                    &mut lease,
                    native,
                    Arc::clone(&output),
                    Policy {
                        multi_statements: !prepared,
                        streaming,
                        send_limit: LIMIT,
                    },
                    &scope,
                    &operation,
                )
                .unwrap();
                assert_eq!(
                    drain(
                        py,
                        &connection,
                        &mut lease,
                        &mut flow,
                        &mut operation,
                        streaming,
                        false
                    )
                    .unwrap(),
                    [Some(1), None]
                );
                assert!(flow.call_completed() && flow.synchronized() && output.is_ready());
                assert_eq!(numbers(output.rows.get().unwrap()), [vec![5, 11]]);
                sql(
                    py,
                    &connection,
                    &mut lease,
                    "DROP PROCEDURE c_flow_compressed",
                );
                drop(lease);
                drop(connection);
                owner.bind(py).call_method0("close").unwrap();
            }
        });
    }

    #[test]
    #[ignore = "requires C's fixture host and its existing controlled native peer"]
    fn host_publication_failure_preserves_the_actual_no_row_call_tail_kind() {
        use sqlaero_core::protocol::framing::{self, Sequence};
        use sqlaero_core::transport::channel::Channel;
        use sqlaero_core::transport::deadline::Direction as IoDirection;
        use sqlaero_core::transport::socket::Transport;
        use std::net::TcpListener;
        Python::initialize();
        Python::attach(|py| {
            for streaming in [false, true] {
                for kind in 0..3 {
                    let zero_row_business = kind == 1;
                    let combined = kind == 2;
                    let owner = connected(py, "84", combined);
                    let connection = owner.borrow(py);
                    let mut operation = budget();
                    let mut lease = connection.acquire(py, &mut operation).unwrap();
                    let (context, ansi, _) = connection.context(py).unwrap();
                    let args = py.eval(c"(5,None,10)", None, None).unwrap();
                    let modes = py.eval(c"('IN','OUT','INOUT')", None, None).unwrap();
                    let prefix = if combined {
                        super::super::slot_prefix(py, &connection)
                            .unwrap()
                            .to_owned()
                    } else {
                        String::new()
                    };
                    let mut native = NativeCall::new(
                        &PyString::new(py, "c_flow_host_kind"),
                        Some(&args),
                        None,
                        Some(&modes),
                        &prefix,
                        if combined {
                            PlanMode::Text
                        } else {
                            PlanMode::PreparedNative
                        },
                        &connection.types.borrow(py),
                        &context,
                        ansi,
                        &operation,
                    )
                    .unwrap();
                    if !combined {
                        native.call.bytes[1..5].copy_from_slice(&42_u32.to_le_bytes());
                    }
                    let request = if combined {
                        native.combined(py, LIMIT, &operation).unwrap().unwrap()
                    } else {
                        native.call.bytes.clone()
                    };
                    let output = Output::new(
                        py,
                        &native.output_positions,
                        Options::default(),
                        Arc::clone(&connection.native.result_pool),
                        LIMIT,
                    )
                    .unwrap();
                    let scope =
                        Scope::new(Arc::clone(&connection.native.result_pool), LIMIT).unwrap();
                    let mut flow = Flow::new(
                        py,
                        &connection,
                        &mut lease,
                        native,
                        Arc::clone(&output),
                        Policy {
                            multi_statements: combined,
                            streaming,
                            send_limit: LIMIT,
                        },
                        &scope,
                        &operation,
                    )
                    .unwrap();
                    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
                    let address = listener.local_addr().unwrap();
                    let server = std::thread::spawn(move || {
                        let (mut socket, _) = listener.accept().unwrap();
                        socket
                            .set_read_timeout(Some(Duration::from_secs(3)))
                            .unwrap();
                        let mut sequence = Sequence::default();
                        assert_eq!(
                            framing::read_message(&mut socket, &mut sequence, LIMIT).unwrap(),
                            request
                        );
                        if combined {
                            let flags = (StatusFlags::SERVER_STATUS_AUTOCOMMIT
                                | StatusFlags::SERVER_MORE_RESULTS_EXISTS)
                                .bits()
                                .to_le_bytes();
                            framing::write_message(
                                &mut socket,
                                &[0, 0, 0, flags[0], flags[1], 0, 0, 0],
                                &mut sequence,
                                LIMIT,
                            )
                            .unwrap();
                        } else {
                            framing::write_message(&mut socket, &[2], &mut sequence, LIMIT)
                                .unwrap();
                            for name in [b"b", b"c"] {
                                let mut column = Vec::new();
                                for label in
                                    [b"def".as_slice(), b"", b"", b"", name.as_slice(), b""]
                                {
                                    column.push(label.len() as u8);
                                    column.extend_from_slice(label);
                                }
                                column
                                    .extend_from_slice(&[12, 63, 0, 20, 0, 0, 0, 8, 0, 0, 0, 0, 0]);
                                framing::write_message(&mut socket, &column, &mut sequence, LIMIT)
                                    .unwrap();
                            }
                            if !zero_row_business {
                                let mut row = vec![0, 0];
                                row.extend_from_slice(&99_i64.to_le_bytes());
                                row.extend_from_slice(&11_i64.to_le_bytes());
                                framing::write_message(&mut socket, &row, &mut sequence, LIMIT)
                                    .unwrap();
                                let flags = (StatusFlags::SERVER_STATUS_AUTOCOMMIT
                                    | StatusFlags::SERVER_MORE_RESULTS_EXISTS
                                    | StatusFlags::SERVER_PS_OUT_PARAMS)
                                    .bits()
                                    .to_le_bytes();
                                framing::write_message(
                                    &mut socket,
                                    &[0xfe, 0, 0, flags[0], flags[1], 0, 0, 0],
                                    &mut sequence,
                                    LIMIT,
                                )
                                .unwrap();
                            }
                        }
                        // The OK envelope is complete and structurally valid.
                        // Its non-ASCII tracked system identity fails only in
                        // host Facts::apply, after Query's real terminator.
                        let name = b"character_set_results";
                        let mut variable = vec![name.len() as u8];
                        variable.extend_from_slice(name);
                        variable.extend_from_slice(&[1, 0xff]);
                        let mut changes = vec![0, variable.len() as u8];
                        changes.extend_from_slice(&variable);
                        let flags = (StatusFlags::SERVER_STATUS_AUTOCOMMIT
                            | StatusFlags::SERVER_SESSION_STATE_CHANGED
                            | if combined {
                                StatusFlags::SERVER_MORE_RESULTS_EXISTS
                            } else {
                                StatusFlags::empty()
                            })
                        .bits()
                        .to_le_bytes();
                        let mut tail = vec![
                            if zero_row_business { 0xfe } else { 0 },
                            0,
                            0,
                            flags[0],
                            flags[1],
                            0,
                            0,
                            0,
                            changes.len() as u8,
                        ];
                        tail.extend_from_slice(&changes);
                        framing::write_message(&mut socket, &tail, &mut sequence, LIMIT).unwrap();
                    });
                    let mut channel = Channel::new(Transport::tcp(address).unwrap(), false);
                    while !channel.connected().unwrap() {
                        channel.wait(IoDirection::Write, &mut operation).unwrap();
                    }
                    // Keep the existing ownership, facts, capabilities and
                    // driver, replacing only this test connection's transport.
                    // No second I/O driver or fabricated DriveFailure is used.
                    let old = std::mem::replace(&mut lease.session().unwrap().channel, channel);
                    drop(old);
                    let failure = loop {
                        let role = if flow.state.phase == Phase::Initialize {
                            CommandRole::InternalControl
                        } else {
                            CommandRole::UserSql
                        };
                        if streaming {
                            let result = if combined {
                                connection
                                    .drive_stream(
                                        py,
                                        &mut lease,
                                        &mut flow.state.current,
                                        &mut operation,
                                        role,
                                        NonZeroUsize::MIN,
                                    )
                                    .map(Managed::Public)
                            } else {
                                connection.drive_managed_stream(
                                    py,
                                    &mut lease,
                                    &mut flow.state.current,
                                    &mut operation,
                                    CommandRole::UserSql,
                                    NonZeroUsize::MIN,
                                )
                            };
                            match result {
                                Err(failure) => break failure,
                                Ok(event) => match flow.state.received(Ok(event)).unwrap() {
                                    Managed::InternalOutput { completion, .. } => {
                                        assert!(!zero_row_business);
                                        flow.state
                                            .track(py, &connection, completion.status_flags())
                                            .unwrap();
                                        flow.state.received_native(py).unwrap();
                                    }
                                    Managed::Public(StreamEvent::Header(_)) => {
                                        assert!(zero_row_business)
                                    }
                                    Managed::Public(StreamEvent::End {
                                        total_rows: None,
                                        completion,
                                        ..
                                    }) if combined => {
                                        flow.state
                                            .track(py, &connection, completion.status_flags())
                                            .unwrap();
                                        flow.state.initialized(py, &connection).unwrap();
                                    }
                                    _ => panic!(
                                        "only internal OUT or empty-business header can precede host publication failure"
                                    ),
                                },
                            }
                        } else {
                            let result = if combined {
                                connection
                                    .drive_set(
                                        py,
                                        &mut lease,
                                        &mut flow.state.current,
                                        &mut operation,
                                        role,
                                    )
                                    .map(Managed::Public)
                            } else {
                                connection.drive_managed_set(
                                    py,
                                    &mut lease,
                                    &mut flow.state.current,
                                    &mut operation,
                                    CommandRole::UserSql,
                                )
                            };
                            match result {
                                Err(failure) => break failure,
                                Ok(event) => match flow.state.received(Ok(event)).unwrap() {
                                    Managed::InternalOutput { completion, .. } => {
                                        assert!(!zero_row_business);
                                        flow.state
                                            .track(py, &connection, completion.status_flags())
                                            .unwrap();
                                        flow.state.received_native(py).unwrap();
                                    }
                                    Managed::Public(Response::Command(completion)) if combined => {
                                        flow.state
                                            .track(py, &connection, completion.status_flags())
                                            .unwrap();
                                        flow.state.initialized(py, &connection).unwrap();
                                    }
                                    _ => panic!(
                                        "no public successful set is delivered after host publication failure"
                                    ),
                                },
                            }
                        }
                    };
                    assert_eq!(flow.state.current.is_finished(), !combined);
                    if combined {
                        assert!(
                            failure.confirmation().is_none(),
                            "MORE sub-tail cannot confirm the whole combined request"
                        );
                        assert!(
                            failure
                                .command_set_confirmation()
                                .unwrap()
                                .status()
                                .contains(StatusFlags::SERVER_MORE_RESULTS_EXISTS)
                        );
                    } else {
                        let confirmation = failure
                            .confirmation()
                            .expect("whole Query termination was actually parsed");
                        assert_eq!(confirmation.has_rows(), zero_row_business);
                    }
                    assert_eq!(
                        failure.command_set_confirmation().is_some(),
                        !zero_row_business
                    );
                    assert_eq!(failure.synchronized(), !combined);
                    let primary = flow.state.received::<()>(Err(failure)).unwrap_err();
                    let original = primary.value(py).clone();
                    let error =
                        flow.state
                            .failed(py, &connection, &mut lease, &mut operation, primary);
                    assert!(
                        error.value(py).is(&original),
                        "host primary exception identity survives"
                    );
                    assert!(
                        error
                            .to_string()
                            .contains("non-ASCII tracked system identity")
                    );
                    assert!(connection.native.is_closed());
                    assert_eq!(flow.call_completed(), !zero_row_business);
                    assert_eq!(flow.call_confirmation().is_some(), !zero_row_business);
                    assert_eq!(output.is_ready(), !zero_row_business && !combined);
                    if zero_row_business || combined {
                        assert!(output.rows.get().is_none());
                        assert!(output.get(py, connection.output_types()).unwrap().is_none());
                    } else {
                        assert!(!flow.call_confirmation().unwrap().has_rows());
                        assert_eq!(numbers(output.rows.get().unwrap()), [vec![99, 11]]);
                        let values = output.get(py, connection.output_types()).unwrap();
                        assert_eq!(values.get_item(1).unwrap().extract::<i64>().unwrap(), 99);
                        assert_eq!(values.get_item(2).unwrap().extract::<i64>().unwrap(), 11);
                    }
                    if combined {
                        assert!(!flow.synchronized());
                        assert!(!flow.state.cleanup_attempted && !flow.state.cleanup_confirmed);
                    }
                    server.join().unwrap();
                    drop(lease);
                    drop(connection);
                    owner.bind(py).call_method0("close").unwrap();
                }
            }
        });
    }
}
