//! Persistent native response ownership between public streaming calls.
//!
//! The shared Query parses every packet. This owner holds no Python
//! callback or lock guard, and releases its wire token only at real command end.

use crate::{
    connection::{CommandRole, Connection, ResourcePause},
    errors,
    reader::{Reader, StreamRows},
};
use pyo3::prelude::*;
use sqlaero_core::{
    charset::output::OutputCodec,
    error::ClientErrorCode,
    result::{
        decode::Options,
        text::{CommandConfirmation, Completion, StreamEvent},
    },
    session::{
        query::{ConfirmedPrefix, Query},
        shared::{CommandLease, OwnedCommand},
    },
    transport::deadline::IoBudget,
};
use std::{num::NonZeroUsize, ops::Range, time::Instant};

/// An actual event and, only for a header, its independently confirmed label
/// codec. A later terminator cannot rewrite that header's saved representation.
pub(crate) struct Event {
    pub(crate) value: StreamEvent,
    pub(crate) codec: Option<OutputCodec>,
    /// A real row terminator disclosed a different results charset after the
    /// Header had already been returned. Names are static catalog identities.
    pub(crate) charset_change: Option<(&'static str, &'static str)>,
}

fn skip_pending_rows(pending: &mut Option<Event>, count: usize) -> usize {
    let Some(Event {
        value: StreamEvent::Rows(batch),
        ..
    }) = pending
    else {
        return 0;
    };
    let skipped = batch.skip_prefix(count);
    if batch.row_count == 0 {
        *pending = None;
    }
    skipped
}

pub(crate) fn charset_error(py: Python<'_>, before: &str, after: &str, complete: bool) -> PyErr {
    let error = errors::client_format(
        py,
        ClientErrorCode::UnsupportedCapability,
        format_args!(
            "character_set_results changed from {before} to {after} inside an unread streaming result. SSCursor and SSDictCursor require this setting to remain stable until that result ends; use buffered Cursor or DictCursor for routines that change it internally."
        ),
    );
    errors::note(
        py,
        &error,
        "The actual current-set terminator and row count were received. This change could not be known when the Header returned; earlier delivered values or metadata cannot be withdrawn. No result encoding was guessed and no request was replayed. A result-set terminator is not a transaction-commit confirmation.",
    );
    errors::note(
        py,
        &error,
        if complete {
            "The whole response is synchronized; its Connection remains available with the newly confirmed session facts."
        } else {
            "Later command results or required internal stages remain unread; the Connection was retired rather than claiming that the whole command completed."
        },
    );
    error
}
pub(crate) fn results_charset(facts: &sqlaero_core::session::state::Facts) -> Option<&'static str> {
    match facts.results_charset.as_ref()? {
        None => Some("NULL"),
        Some(name) => sqlaero_core::charset::by_charset_name(name).map(|charset| charset.name),
    }
}

/// Only CALL adds staged private work. The ordinary stream keeps its concrete
/// Query; Flow owns a prepaid small handle rather than enlarging that parser.
#[expect(
    clippy::large_enum_variant,
    reason = "keeping ordinary Query inline avoids an allocation in every streaming command; only CALL pays for Flow's checked storage"
)]
pub(crate) enum Job {
    Query(Query),
    Call(crate::call::flow::Flow),
}
impl Job {
    fn has_deferred_pause(&self) -> bool {
        match self {
            Self::Query(query) => query.has_deferred_pause(),
            Self::Call(flow) => flow.has_deferred_pause(),
        }
    }

    fn is_finished(&self) -> bool {
        match self {
            Self::Query(query) => query.is_finished(),
            Self::Call(flow) => flow.is_finished(),
        }
    }
    fn discard_current_rows(&mut self, py: Python<'_>) -> PyResult<()> {
        match self {
            Self::Query(query) => query
                .discard_current_rows()
                .map_err(|error| errors::query(py, error)),
            Self::Call(flow) => flow.discard_current_rows(py),
        }
    }
}

pub(crate) struct Stream {
    owner: Option<OwnedCommand>,
    job: Job,
    pub(crate) budget: IoBudget,
    returned: Option<Instant>,
    pub(crate) rows: Option<StreamRows>,
    pub(crate) pending: Option<Event>,
    pub(crate) options: Options,
    pub(crate) request_index: usize,
    pub(crate) set_index: usize,
    source_rows: Range<usize>,
    prefix: ConfirmedPrefix,
    base_count: u128,
    first: Option<CommandConfirmation>,
    recorded: bool,
    results_charset: Option<&'static str>,
    pub(crate) batch: Option<u128>,
    pub(crate) failed: bool,
    pub(crate) resource_paused: bool,
    pub(crate) call_output: Option<std::sync::Arc<crate::call::Output>>,
}

enum Receive<'a> {
    Rows(NonZeroUsize),
    Skip(&'a mut usize),
}

impl Stream {
    #[expect(
        clippy::too_many_arguments,
        reason = "one final request retains the existing operation's concrete owners"
    )]
    pub(crate) fn start(
        py: Python<'_>,
        connection: &Connection,
        lease: &mut CommandLease<'_>,
        job: Job,
        budget: IoBudget,
        options: Options,
        source_rows: Range<usize>,
        prefix: ConfirmedPrefix,
        base_count: u128,
    ) -> PyResult<Self> {
        let owner = connection
            .native
            .retain_command(lease)
            .map_err(|error| errors::access(py, error))?;
        Ok(Self {
            owner: Some(owner),
            job,
            budget,
            returned: None,
            rows: None,
            pending: None,
            options,
            request_index: prefix.commands,
            set_index: 0,
            source_rows,
            prefix,
            base_count,
            first: None,
            recorded: false,
            results_charset: None,
            batch: None,
            failed: false,
            resource_paused: false,
            call_output: None,
        })
    }

    /// Charge all library work while excluding exactly the measured interval
    /// after the previous public return. Configuration is never refreshed here.
    pub(crate) fn enter(&mut self, py: Python<'_>) -> PyResult<()> {
        if let Some(returned) = self.returned.take() {
            self.budget
                .exclude_idle(returned.elapsed())
                .map_err(|error| errors::timeout(py, error))?;
        }
        Ok(())
    }
    pub(crate) fn returned(&mut self) {
        self.returned = Some(Instant::now());
    }
    pub(crate) fn prefix_diagnostic(&self) -> String {
        self.prefix.diagnostic()
    }

    pub(crate) fn finished(&self) -> bool {
        self.job.is_finished()
    }
    pub(crate) fn owns_wire(&self) -> bool {
        self.owner.is_some() && !self.finished()
    }
    pub(crate) fn discard_current(&mut self, py: Python<'_>) -> PyResult<()> {
        self.job.discard_current_rows(py)
    }
    pub(crate) fn abort(&mut self, connection: &Connection) {
        self.failed = true;
        if let Some(output) = &self.call_output {
            output.fail();
        }
        connection.native.retire();
        self.owner.take();
    }

    pub(crate) fn charset_failure(
        &mut self,
        py: Python<'_>,
        connection: &Connection,
        before: &'static str,
        after: &'static str,
    ) -> PyErr {
        let complete = self.finished();
        if complete {
            self.failed = true;
        } else {
            self.abort(connection);
        }
        let error = charset_error(py, before, after, complete);
        errors::note(py, &error, self.prefix.diagnostic());
        error
    }

    /// Reserve the next accumulation slot before Query starts another message.
    /// This local failure leaves all cached rows and the synchronized message
    /// boundary intact for a smaller subsequent fetch to consume and release.
    pub(crate) fn reserve(&mut self, py: Python<'_>, connection: &Connection) -> PyResult<()> {
        self.resource_paused = false;
        let had_live_charges = self.rows.as_ref().is_some_and(StreamRows::has_live_charges);
        // A flushed batch must report its original refusal before a new
        // queue slot or dictionary workspace can fail locally.
        if self.pending.is_none() && self.job.has_deferred_pause() {
            return Ok(());
        }
        let result = match &mut self.rows {
            Some(rows) if self.pending.is_none() => rows.reserve_fetch(connection.compressed()),
            Some(rows) => rows.reserve_batch(),
            None => Ok(()),
        };
        if let Err(error) = result {
            let kind = ResourcePause::from_memory(&error);
            let error = crate::output::memory(py, &error);
            self.resource_failure(py, connection, kind, had_live_charges, &error);
            errors::note(py, &error, self.prefix_diagnostic());
            return Err(error);
        }
        Ok(())
    }

    fn resource_failure(
        &mut self,
        py: Python<'_>,
        connection: &Connection,
        kind: ResourcePause,
        had_live_charges: bool,
        error: &PyErr,
    ) {
        if kind == ResourcePause::Result
            && !had_live_charges
            && self.rows.as_ref().is_none_or(|rows| rows.available() == 0)
            && !self
                .pending
                .as_ref()
                .is_some_and(|event| matches!(event.value, StreamEvent::Rows(_)))
        {
            self.abort(connection);
            errors::note(
                py,
                error,
                "The minimum current row and required native structures cannot fit this result's memory limit even without a retained row prefix. The incomplete response cannot continue; its Connection was retired. No query was replayed.",
            );
        } else {
            self.resource_paused = true;
            errors::note(
                py,
                error,
                "This resource failure preserved the native streaming response and its public read position. No partial Python result was returned. Explicitly use a smaller fetch to consume retained rows, or release other result owners when the total limit is binding; continuation is not guaranteed until enough capacity is available. The original operation budget and no-replay rule still apply.",
            );
        }
        errors::note_format(
            py,
            error,
            format_args!(
                "while receiving streaming request {}, result set {}; source rows {}..{}; no request was replayed",
                self.request_index, self.set_index, self.source_rows.start, self.source_rows.end
            ),
        );
    }

    pub(crate) fn advance(
        &mut self,
        py: Python<'_>,
        connection: &Connection,
        count: usize,
    ) -> PyResult<Event> {
        let (limit, _credit) = self
            .rows
            .as_mut()
            .and_then(StreamRows::take_fetch)
            .unwrap_or((count, None));
        self.receive_event(py, connection, count.min(limit))
            .inspect_err(|error| errors::note(py, error, self.prefix_diagnostic()))
    }

    /// Execution publication owns its prefix note, including failures after
    /// the first event has already been received.
    pub(crate) fn stage_first(&mut self, py: Python<'_>, connection: &Connection) -> PyResult<()> {
        self.pending = Some(self.receive_event(py, connection, 1)?);
        Ok(())
    }

    fn receive_event(
        &mut self,
        py: Python<'_>,
        connection: &Connection,
        count: usize,
    ) -> PyResult<Event> {
        self.receive_optional(py, connection, count)?
            .ok_or_else(|| {
                errors::client(
                    py,
                    ClientErrorCode::InternalState,
                    "The native response ended before the required public result event",
                )
            })
    }

    /// A managed CALL may finish private output/cleanup after its last public
    /// set. That completion is not an extra result or an invented terminator.
    pub(crate) fn advance_optional(
        &mut self,
        py: Python<'_>,
        connection: &Connection,
        count: usize,
    ) -> PyResult<Option<Event>> {
        self.receive_optional(py, connection, count)
            .inspect_err(|error| errors::note(py, error, self.prefix_diagnostic()))
    }

    fn receive_optional(
        &mut self,
        py: Python<'_>,
        connection: &Connection,
        count: usize,
    ) -> PyResult<Option<Event>> {
        self.resource_paused = false;
        if let Some(event) = self.pending.take() {
            return Ok(Some(event));
        }
        let limit = NonZeroUsize::new(count).unwrap_or(NonZeroUsize::MIN);
        self.advance_wire(py, connection, Receive::Rows(limit))
    }

    pub(crate) fn skip(
        &mut self,
        py: Python<'_>,
        connection: &Connection,
        reader: &Reader,
        mut remaining: usize,
    ) -> PyResult<Option<Event>> {
        self.resource_paused = false;
        let requested = remaining;
        // A previous skip can own a suffix before there is space for a
        // Reader batch slot. Consume it directly before touching the wire.
        remaining -= skip_pending_rows(&mut self.pending, remaining);
        let result = if remaining == 0 {
            Ok(None)
        } else {
            self.advance_wire(py, connection, Receive::Skip(&mut remaining))
                .inspect_err(|error| errors::note(py, error, self.prefix_diagnostic()))
        };
        // The parser can consume rows before returning an error or EOF.
        let position = self
            .rows
            .as_mut()
            .ok_or_else(|| {
                errors::internal_state(py, "Missing stream rows while advancing position")
            })
            .and_then(|rows| {
                rows.advance_unbuffered(py, requested - remaining)?;
                reader.sync_stream_position(py, rows)
            });
        match (result, position) {
            (Err(primary), Err(position)) => {
                errors::additional(py, &primary, position, "cursor.scroll.position");
                Err(primary)
            }
            (Ok(_), Err(position)) => Err(position),
            (result, Ok(())) => result,
        }
    }

    fn advance_wire(
        &mut self,
        py: Python<'_>,
        connection: &Connection,
        receive: Receive<'_>,
    ) -> PyResult<Option<Event>> {
        // A traceback can release its buffers between refusal and classification.
        // Snapshot before receiving so that race costs at most one extra pause.
        let had_live_charges = self.rows.as_ref().is_some_and(StreamRows::has_live_charges);
        let skipping = matches!(receive, Receive::Skip(_));
        let owner = self.owner.as_ref().ok_or_else(|| {
            errors::client(
                py,
                ClientErrorCode::SessionState,
                "The streaming command already ended; no later response is available",
            )
        })?;
        connection.check_pid(py)?;
        let mut lease = owner.resume().map_err(|error| errors::access(py, error))?;
        let (result, synchronized, confirmation, resource_pause) = match &mut self.job {
            Job::Query(query) => {
                let result = match receive {
                    Receive::Rows(limit) => connection
                        .drive_stream(
                            py,
                            &mut lease,
                            query,
                            &mut self.budget,
                            CommandRole::UserSql,
                            limit,
                        )
                        .map(Some),
                    Receive::Skip(remaining) => connection.drive_stream_skip(
                        py,
                        &mut lease,
                        query,
                        &mut self.budget,
                        remaining,
                    ),
                };
                let synchronized = result
                    .as_ref()
                    .map_or_else(|failure| failure.synchronized(), |_| query.is_finished());
                let confirmation = result
                    .as_ref()
                    .err()
                    .and_then(|failure| failure.confirmation());
                let resource_pause = result
                    .as_ref()
                    .err()
                    .and_then(|failure| failure.resource_pause());
                (
                    result.map_err(PyErr::from),
                    synchronized,
                    confirmation,
                    resource_pause,
                )
            }
            Job::Call(flow) => {
                let result = match receive {
                    Receive::Rows(limit) => {
                        flow.advance_stream(py, connection, &mut lease, &mut self.budget, limit)
                    }
                    Receive::Skip(remaining) => flow.advance_stream_skip(
                        py,
                        connection,
                        &mut lease,
                        &mut self.budget,
                        remaining,
                    ),
                };
                (
                    result,
                    flow.synchronized(),
                    flow.call_confirmation(),
                    flow.resource_pause(),
                )
            }
        };
        // Synchronous columnar planning runs before reserve(), with access
        // only to StreamRows. Refresh its hint on every wire transition.
        if let Some(rows) = &mut self.rows {
            rows.deferred_pause = self.job.has_deferred_pause();
        }
        let released = if synchronized && !connection.native.is_closed() {
            lease
                .finish_owned(owner)
                .map_err(|error| errors::access(py, error))
        } else {
            Ok(())
        };
        drop(lease);
        if synchronized || connection.native.is_closed() {
            self.owner.take();
        }
        let event = match result {
            Ok(event) => {
                released?;
                event
            }
            Err(error) => {
                if let Err(secondary) = released {
                    errors::additional(py, &error, secondary, "stream.release_wire");
                }
                if let Some(kind) = resource_pause {
                    self.resource_failure(py, connection, kind, had_live_charges, &error);
                    return Err(error);
                }
                self.failed = true;
                if let Some(output) = &self.call_output {
                    output.fail();
                }
                if let Some(confirmation) = confirmation
                    && let Err(recording) = self
                        .first_confirmation(py, confirmation)
                        .and_then(|()| self.record_command(py))
                {
                    errors::additional(py, &error, recording, "cursor.call_confirmation");
                }
                errors::note_format(
                    py,
                    &error,
                    format_args!(
                        "while receiving streaming request {}, result set {}; source rows {}..{}; no request was replayed",
                        self.request_index,
                        self.set_index,
                        self.source_rows.start,
                        self.source_rows.end
                    ),
                );
                return Err(error);
            }
        };
        let Some(event) = event else {
            if skipping {
                return Ok(None);
            }
            if !self.job.is_finished() {
                self.abort(connection);
                return Err(errors::client(
                    py,
                    ClientErrorCode::InternalState,
                    "The native CALL yielded no public event before its private stages finished",
                ));
            }
            self.record_command(py)?;
            if let Some(output) = &self.call_output {
                output.finish();
            }
            return Ok(None);
        };
        if let StreamEvent::End {
            completion,
            total_rows,
            ..
        } = &event
        {
            self.completed(py, completion, *total_rows)?;
        }
        let mut charset_change = None;
        let codec = match &event {
            StreamEvent::Header(_) => {
                let facts = connection.native.facts.lock().map_err(|_| {
                    errors::client(
                        py,
                        ClientErrorCode::InternalState,
                        "stream metadata facts are unavailable",
                    )
                })?;
                self.results_charset = results_charset(&facts);
                match &self.job {
                    Job::Call(flow) => flow.metadata_codec(),
                    Job::Query(_) => facts.metadata_codec(),
                }
            }
            StreamEvent::End {
                completion,
                total_rows: Some(_),
                ..
            } if completion
                .status_flags()
                .contains(sqlaero_core::protocol::StatusFlags::SERVER_SESSION_STATE_CHANGED) =>
            {
                let after = {
                    let facts = connection.native.facts.lock().map_err(|_| {
                        errors::client(
                            py,
                            ClientErrorCode::InternalState,
                            "stream terminal charset facts are unavailable",
                        )
                    })?;
                    results_charset(&facts)
                };
                if let Some(before) = self.results_charset
                    && after != Some(before)
                {
                    charset_change = Some((before, after.unwrap_or("unconfirmed or unsupported")));
                }
                None
            }
            _ => None,
        };
        Ok(Some(Event {
            value: event,
            codec,
            charset_change,
        }))
    }

    /// Account only actual set terminators. Each concrete request contributes
    /// its first set once, irrespective of later CALL or multi-SQL results.
    pub(crate) fn completed(
        &mut self,
        py: Python<'_>,
        completion: &Completion,
        rows: Option<usize>,
    ) -> PyResult<()> {
        if self.job.is_finished()
            && let Some(output) = &self.call_output
        {
            output.finish();
        }
        self.first_confirmation(py, CommandConfirmation::from_completion(completion, rows))?;
        let confirmed = match &self.job {
            Job::Query(query) => query.is_finished(),
            Job::Call(flow) => flow.call_completed(),
        };
        if confirmed {
            self.record_command(py)?;
        }
        self.set_index = self.set_index.checked_add(1).ok_or_else(|| {
            errors::client(
                py,
                ClientErrorCode::InternalState,
                "stream result index overflow",
            )
        })?;
        Ok(())
    }

    fn first_confirmation(
        &mut self,
        py: Python<'_>,
        confirmation: CommandConfirmation,
    ) -> PyResult<()> {
        if self.first.is_none() {
            let count = self
                .base_count
                .checked_add(confirmation.count())
                .ok_or_else(|| {
                    errors::client(
                        py,
                        ClientErrorCode::InternalState,
                        "batch first-result row count overflow",
                    )
                })?;
            self.first = Some(confirmation);
            self.batch = Some(count);
        }
        Ok(())
    }

    fn record_command(&mut self, py: Python<'_>) -> PyResult<()> {
        if !self.recorded {
            let first = self.first.ok_or_else(|| {
                errors::client(
                    py,
                    ClientErrorCode::InternalState,
                    "The native command completed without a first public result confirmation",
                )
            })?;
            self.prefix
                .record_confirmation(self.source_rows.clone(), first)
                .map_err(|error| errors::wire(py, error))?;
            self.recorded = true;
        }
        Ok(())
    }
}

#[cfg(test)]
#[test]
fn pending_suffix_keeps_whole_rows_and_returns_the_consumed_count() {
    use sqlaero_core::{
        protocol::CapabilityFlags,
        result::text::{Receiver, Response},
    };

    let caps = CapabilityFlags::CLIENT_PROTOCOL_41 | CapabilityFlags::CLIENT_DEPRECATE_EOF;
    let mut receiver = Receiver::isolated(caps, 8192).unwrap();
    receiver.push(&[2]).unwrap();
    for name in *b"ab" {
        receiver
            .push(&[
                3, b'd', b'e', b'f', 0, 0, 0, 1, name, 0, 12, 63, 0, 32, 0, 0, 0, 253, 0, 0, 0, 0,
                0,
            ])
            .unwrap();
    }
    for row in [b"\x01a\x01b", b"\x01c\x01d", b"\x01e\x01f"] {
        receiver.push(row).unwrap();
    }
    let Some(Response::Rows(rows)) = receiver.push(&[0xfe, 0, 0, 2, 0, 0, 0]).unwrap() else {
        panic!("the parser must supply a complete row batch");
    };
    let mut pending = Some(Event {
        value: StreamEvent::Rows(rows.rows),
        codec: None,
        charset_change: None,
    });
    assert_eq!(skip_pending_rows(&mut pending, 1), 1);
    assert_eq!(skip_pending_rows(&mut pending, 1), 1);
    let Some(Event {
        value: StreamEvent::Rows(suffix),
        ..
    }) = &pending
    else {
        panic!("one row must remain pending");
    };
    assert_eq!(suffix.row_count, 1);
    let fields = suffix.row(0).unwrap();
    assert_eq!(fields[0].get(fields.bytes).unwrap(), Some(b"e".as_slice()));
    assert_eq!(fields[1].get(fields.bytes).unwrap(), Some(b"f".as_slice()));
    assert_eq!(skip_pending_rows(&mut pending, 3), 1);
    assert!(pending.is_none());
}
