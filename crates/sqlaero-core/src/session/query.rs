//! One native command exchange over the existing channel and original budget.

use crate::memory::{Buffer, MemoryError, Pool, Scope};
use crate::protocol::framing::{MessageReader, MessageWriter, WireError};
use crate::protocol::local_infile::{LocalError, Source, Upload, UploadProgress};
use crate::result::text::{self, Delivery, Receiver, Response, ResultError, RowBatch, StreamEvent};
use crate::result::value::RowEncoding;
use crate::transport::channel::{Channel, ChannelError, ControlStep};
use crate::transport::deadline::IoBudget;
use mysql_common::constants::{CapabilityFlags, Command, StatusFlags};
use std::num::NonZeroUsize;
use std::ops::Range;
use std::sync::Arc;

mod managed;
pub use managed::Managed;
use managed::ManagedStorage;

/// A command failure whose server/transport/resource origin remains explicit.
#[derive(Debug, thiserror::Error)]
pub enum QueryError {
    /// The next body is unread or a complete valid row is still owned.
    /// Release cached rows and explicitly resume this same response.
    #[error(transparent)]
    Paused(MemoryError),
    /// The explicitly authorized LOCAL source or upload failed.
    #[error(transparent)]
    Local(#[from] LocalError),
    /// A complete result failed protocol, data or resource validation.
    #[error(transparent)]
    Result(#[from] ResultError),
    /// A real channel failure occurred.
    #[error(transparent)]
    Channel(#[from] ChannelError),
    /// Native request or message storage was invalid.
    #[error(transparent)]
    Wire(#[from] WireError),
}

pub use crate::result::text::CommandConfirmation;

/// Actual request-transfer progress, independent of response or commit facts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RequestProgress {
    /// No request bytes have been accepted by the transport writer.
    NotSent,
    /// Sending started, including plaintext accepted by a TLS writer.
    Sending,
    /// The complete request and required TLS records have been flushed.
    AwaitingResponse,
}

/// Actual completed prefix of one user batch. These facts are attached to a
/// later error; they never masquerade as the failed call's success counters
/// and do not assert that any transaction was committed.
#[derive(Debug, Default)]
pub struct ConfirmedPrefix {
    /// Number of complete commands whose full responses were consumed.
    pub commands: usize,
    /// Contiguous source-row range already confirmed; an empty root can issue
    /// one zero-position command without inventing a source row.
    pub source_rows: usize,
    /// Sum of actual affected rows, or actual returned rows for row responses.
    pub row_count: u128,
    /// Sum of each actual command's warning count, exactly once per command.
    pub warnings: u128,
    /// Insert ID of the most recent completed command, not a guessed range.
    pub last_insert_id: Option<u64>,
}

impl ConfirmedPrefix {
    /// Add only a complete response in source order. A send, partial response,
    /// server ERR or local encoding failure must not call this method.
    ///
    /// # Errors
    /// Returns inconsistent source-range or command-count overflow failures
    /// without partially mutating the existing confirmed prefix.
    pub fn record(&mut self, rows: Range<usize>, response: &Response) -> Result<(), WireError> {
        self.record_confirmation(rows, CommandConfirmation::from_response(response))
    }
    /// Retain confirmation even when subsequent local state/result publication
    /// fails. A confirmation says execution completed, not transaction commit.
    ///
    /// # Errors
    /// Returns noncontiguous-source or command-count overflow failures.
    pub fn record_confirmation(
        &mut self,
        rows: Range<usize>,
        confirmation: CommandConfirmation,
    ) -> Result<(), WireError> {
        if rows.start != self.source_rows || rows.end < rows.start {
            return Err(WireError::Malformed(
                "batch confirmation is not a contiguous source prefix",
            ));
        }
        let commands = self
            .commands
            .checked_add(1)
            .ok_or(WireError::Malformed("batch command count overflow"))?;
        self.commands = commands;
        self.source_rows = rows.end;
        self.row_count += confirmation.count;
        self.warnings += u128::from(confirmation.warnings);
        self.last_insert_id = confirmation.last_insert_id;
        Ok(())
    }
}

impl std::fmt::Display for ConfirmedPrefix {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "confirmed {} commands covering source rows 0..{}; actual cumulative row count {}, warnings {}, final insert ID ",
            self.commands, self.source_rows, self.row_count, self.warnings
        )?;
        match self.last_insert_id {
            Some(id) => write!(f, "{id}")?,
            None => f.write_str("None")?,
        }
        f.write_str("; confirmation does not imply transaction commit")
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ResponsePhase {
    Reading,
    StreamingRows,
    NextSet,
    Finished,
}

impl ResponsePhase {
    fn after_set(more: bool) -> Self {
        if more { Self::NextSet } else { Self::Finished }
    }
}

enum ReadMode<'a> {
    Buffered(&'a [u8]),
    Stream(NonZeroUsize),
    Skip(&'a mut usize),
}

enum PauseOrigin {
    Deferred,
    Current,
}

/// An owned complete request beginning with its actual MySQL command byte.
pub struct Query {
    pub(super) response_key: Option<Arc<()>>,
    pub(super) execution: Option<(u64, u32)>,
    observation: crate::bind::template::Observation,
    request: Vec<u8>,
    sender: MessageWriter,
    incoming: MessageReader,
    pending_message: Option<Buffer<u8>>,
    deferred_pause: Option<MemoryError>,
    pause_origin: Option<PauseOrigin>,
    collector: Receiver,
    capabilities: CapabilityFlags,
    encoding: RowEncoding,
    max_receive: usize,
    max_send: usize,
    local_upload: Option<Upload>,
    local_progress: Option<UploadProgress>,
    scope: Arc<Scope>,
    sent: bool,
    discarded_unsent: bool,
    started: bool,
    phase: ResponsePhase,
    discard: bool,
    memory_limit: usize,
    pool: Arc<Pool>,
    streaming: bool,
    stream_boundary: bool,
    managed: Option<ManagedStorage>,
}

impl Query {
    /// Observe exactly the first send, before the request storage is released.
    pub(super) fn observe(
        &mut self,
        facts: &mut super::state::Facts,
        active: &[(u32, bool)],
    ) -> ControlStep<()> {
        match self.classify(facts, active) {
            ControlStep::Ready(dirty) => {
                if dirty {
                    facts.mark_changed()
                }
                ControlStep::Ready(())
            }
            ControlStep::Control => ControlStep::Control,
        }
    }

    pub(super) fn classify(
        &mut self,
        facts: &super::state::Facts,
        active: &[(u32, bool)],
    ) -> ControlStep<bool> {
        if self.started || !facts.needs_observation() {
            return ControlStep::Ready(false);
        }
        let dirty = match self.request.as_slice() {
            [3, ..] => {
                let Some(dirty) = facts.mutates_session(&self.request, &mut self.observation)
                else {
                    return ControlStep::Control;
                };
                dirty
            }
            [0x17, a, b, c, d, ..] => {
                let id = u32::from_le_bytes([*a, *b, *c, *d]);
                active
                    .iter()
                    .find(|item| item.0 == id)
                    .is_none_or(|item| item.1)
            }
            [0x0e] => false,
            _ => true,
        };
        ControlStep::Ready(dirty)
    }

    pub(super) fn abort_local(&mut self) -> bool {
        if !self.local_upload.as_ref().is_some_and(Upload::is_requested) {
            return false;
        }
        self.local_progress = self.local_upload.take().map(|upload| upload.progress());
        self.phase = ResponsePhase::Finished;
        self.response_key = None;
        true
    }

    pub(super) async fn read_local_async(
        &mut self,
        budget: &mut IoBudget,
        gate: &crate::transport::asynchronous::AsyncBlockingGate,
        cancel: &crate::transport::asynchronous::CancelGate,
    ) -> Result<(), QueryError> {
        let phase = std::mem::replace(&mut self.phase, ResponsePhase::Finished);
        self.local_upload
            .as_mut()
            .ok_or(WireError::Malformed("missing LOCAL upload"))?
            .read_async(budget, gate, cancel)
            .await?;
        self.phase = phase;
        Ok(())
    }

    pub(super) fn statement_id(&self) -> Option<u32> {
        match self.request.as_slice() {
            [0x17, a, b, c, d, ..] => Some(u32::from_le_bytes([*a, *b, *c, *d])),
            _ => None,
        }
    }

    pub(super) fn starting(&self) -> bool {
        !self.started
    }

    /// Whether the complete command ended, rather than just one result set.
    /// A validated server ERR also ends this exchange without inventing success.
    #[must_use]
    pub fn is_finished(&self) -> bool {
        self.phase == ResponsePhase::Finished
            && !self
                .managed
                .as_ref()
                .is_some_and(|managed| managed.pending())
    }

    /// True after a recoverable refusal at a validated header or complete row.
    /// This is not an EOF, ACK or permission to replay SQL.
    #[must_use]
    pub const fn resource_paused(&self) -> bool {
        self.pause_origin.is_some()
    }

    /// The next streaming advance reports the refusal that flushed the
    /// preceding batch, without receiving a packet or publishing another row.
    #[must_use]
    pub const fn has_deferred_pause(&self) -> bool {
        self.deferred_pause.is_some()
    }

    /// Whether the last pause reports a flushed batch's refusal. The pending
    /// message has not yet been tried against the empty collector.
    #[must_use]
    pub const fn pause_was_deferred(&self) -> bool {
        matches!(self.pause_origin, Some(PauseOrigin::Deferred))
    }

    fn can_pause_rows(&self) -> bool {
        self.streaming
            && !self.collector.is_discarding()
            && self
                .managed
                .as_ref()
                .is_none_or(|managed| managed.published_business())
    }

    /// Read existing framing facts only when needed for failure handling.
    #[must_use]
    pub fn progress(&self) -> RequestProgress {
        if self.sent {
            RequestProgress::AwaitingResponse
        } else if !self.discarded_unsent && self.sender.has_started() {
            RequestProgress::Sending
        } else {
            RequestProgress::NotSent
        }
    }
    /// The channel discarded a locally failed compressed request before any
    /// downstream write attempt and can accept a new command.
    #[must_use]
    pub const fn discarded_unsent_command(&self) -> bool {
        self.discarded_unsent
    }

    /// A validated ERR is a complete failure response, not a lost response.
    #[must_use]
    pub fn received_server_err(&self) -> bool {
        self.collector.received_server_err()
    }

    /// Prepare a native request that already includes its command byte. SQL
    /// binding writes directly into this request before the network phase.
    ///
    /// # Errors
    /// Returns invalid/oversize request failures before transmission.
    pub fn new(
        request: Vec<u8>,
        capabilities: CapabilityFlags,
        max_send: usize,
        max_receive: usize,
        memory_limit: usize,
    ) -> Result<Self, QueryError> {
        Self::with_pool(
            request,
            capabilities,
            max_send,
            max_receive,
            memory_limit,
            Pool::new(usize::MAX),
            false,
        )
    }

    /// Execute under the same aggregate pool as other live connection results.
    /// Discard only row storage for known intermediate commands; validation,
    /// real counts and session-state parsing remain identical.
    ///
    /// # Errors
    /// Returns actual request, native-owner or configured capacity failures.
    /// COM_SET_OPTION must be exactly its opcode and supported little-endian
    /// u16 operation (0 enables multi-statements, 1 disables them).
    pub fn with_pool(
        request: Vec<u8>,
        capabilities: CapabilityFlags,
        max_send: usize,
        max_receive: usize,
        memory_limit: usize,
        pool: Arc<Pool>,
        discard: bool,
    ) -> Result<Self, QueryError> {
        if request.is_empty() {
            return Err(WireError::Malformed("request has no command byte").into());
        }
        let set_option = request[0] == Command::COM_SET_OPTION as u8;
        if set_option && !matches!(request.as_slice(), [0x1b, 0 | 1, 0]) {
            return Err(
                WireError::Malformed("COM_SET_OPTION requires one supported u16 option").into(),
            );
        }
        let sender = MessageWriter::new(request.len(), max_send)?;
        let scope = Scope::new(Arc::clone(&pool), memory_limit).map_err(ResultError::from)?;
        let encoding = if request[0] == Command::COM_STMT_EXECUTE as u8 {
            RowEncoding::Binary
        } else {
            RowEncoding::Text
        };
        let mut collector =
            Receiver::with_encoding(capabilities, Arc::clone(&scope), discard, encoding)?;
        if set_option {
            collector.enable_set_option_ack();
        }
        Ok(Self {
            response_key: None,
            execution: None,
            observation: Default::default(),
            request,
            sender,
            incoming: MessageReader::tracked(max_receive, &scope),
            pending_message: None,
            deferred_pause: None,
            pause_origin: None,
            collector,
            capabilities,
            encoding,
            max_receive,
            max_send,
            local_upload: None,
            local_progress: None,
            scope,
            sent: false,
            discarded_unsent: false,
            started: false,
            phase: ResponsePhase::Reading,
            discard,
            memory_limit,
            pool,
            streaming: false,
            stream_boundary: false,
            managed: None,
        })
    }

    /// Attach one already opened source before SQL transmission and old-result
    /// handoff. The boundary has already verified single plain-text LOAD shape.
    ///
    /// # Errors
    /// Rejects late, repeated, non-text or unnegotiated permission and reserves
    /// bounded work storage before the shared channel is touched.
    pub fn with_local_infile(mut self, source: Source) -> Result<Self, QueryError> {
        if self.started || self.local_upload.is_some() || self.request.first() != Some(&3) {
            return Err(WireError::Malformed("invalid LOCAL source command").into());
        }
        if !self
            .capabilities
            .contains(CapabilityFlags::CLIENT_LOCAL_FILES)
        {
            return Err(WireError::Malformed("LOCAL client capability is disabled").into());
        }
        // LOCAL upload storage is bounded work, not a retained database result.
        // Its data/EOF compression uses this same independent scope; response
        // parsing keeps the configured result scope and connection pool.
        let work_scope =
            Scope::new(Pool::new(usize::MAX), usize::MAX).map_err(ResultError::from)?;
        self.local_upload = Some(Upload::new(source, self.max_send, work_scope)?);
        Ok(self)
    }

    /// Actual LOCAL observations even if the final server response is unknown.
    #[must_use]
    pub fn local_progress(&self) -> Option<UploadProgress> {
        self.local_upload
            .as_ref()
            .map(Upload::progress)
            .or(self.local_progress)
    }

    /// Select resumable row delivery before transmission. Row parsing, native
    /// ownership, encoding, limits and the original channel remain identical.
    ///
    /// # Errors
    /// Rejects changing a started query or a discard-only collector.
    pub fn with_streaming(mut self) -> Result<Self, QueryError> {
        if self.started || self.streaming {
            return Err(WireError::Malformed("invalid streaming command state").into());
        }
        self.collector.enable_streaming()?;
        self.streaming = true;
        Ok(self)
    }

    /// A Header, Rows, End, or completed skip was delivered. The host can
    /// reserve its accumulation slot before advancing again. Query still owns
    /// any unread message or framing already retained across a control yield.
    #[must_use]
    pub const fn at_stream_boundary(&self) -> bool {
        self.streaming && self.stream_boundary
    }

    /// Stop storing subsequent rows of this current streaming set only.
    /// Validation, actual counts, channel ownership and budget remain intact;
    /// a following set gets the original delivery policy and a new Receiver.
    ///
    /// # Errors
    /// Rejects calls outside a delivered Header/Rows boundary, including an
    /// already ended set. This local rejection does not advance the exchange.
    pub fn discard_current_rows(&mut self) -> Result<(), QueryError> {
        if !self.at_stream_boundary() && !self.resource_paused() {
            return Err(
                WireError::Malformed("discard requires a streaming result boundary").into(),
            );
        }
        if let Some(managed) = self.managed.as_mut()
            && managed.discard_rows()?
        {
            return Ok(());
        }
        self.collector.discard_current_rows()?;
        self.incoming.disarm_header_guard();
        // Explicit discard may clear an unreported reservation failure, but
        // the complete row remains pending for normal validation/counting.
        self.deferred_pause = None;
        self.pause_origin = None;
        Ok(())
    }

    /// Advance only to completed column definitions, a bounded complete-row
    /// batch, or an actual set terminator. A delivered batch has no fabricated
    /// Completion and remains owned for conversion retry before the next call.
    ///
    /// # Errors
    /// Framing, metadata and parser failures remain terminal. Only the typed
    /// Paused error preserves an unread body or a complete validated row;
    /// the host must keep this Query, its original budget and command owner.
    pub fn advance_stream(
        &mut self,
        channel: &mut Channel,
        budget: &mut IoBudget,
        row_limit: NonZeroUsize,
    ) -> Result<ControlStep<StreamEvent>, QueryError> {
        if self.managed.is_some() {
            return Err(WireError::Malformed("managed query needs managed delivery").into());
        }
        self.advance_stream_raw(channel, budget, row_limit)
    }

    /// Skip up to `remaining` rows of the current published streaming set.
    /// The caller first consumes its own delivered batches. This method
    /// decrements `remaining` as rows are validated, including across Control
    /// returns. Keep the same budget and command owner when resuming.
    ///
    /// Ready(None) means the target was reached. Ready(Some(End)) delivers
    /// the actual terminator, with the remaining count still available to the
    /// caller. Ready(Some(Rows)) hands back an already-buffered suffix when
    /// the target fits inside an undelivered batch. Own that suffix as with
    /// normal delivery. Freshly skipped rows never allocate batch storage.
    ///
    /// # Errors
    /// Rejects calls before the header or after the set has ended. Framing,
    /// single-message quota, metadata and server failures remain terminal.
    pub fn advance_stream_skip(
        &mut self,
        channel: &mut Channel,
        budget: &mut IoBudget,
        remaining: &mut usize,
    ) -> Result<ControlStep<Option<StreamEvent>>, QueryError> {
        let queued_end = self
            .managed
            .as_ref()
            .is_some_and(|managed| managed.end.is_some());
        if (self.phase != ResponsePhase::StreamingRows && !queued_end)
            || self
                .managed
                .as_ref()
                .is_some_and(|managed| !managed.published_business())
        {
            return Err(WireError::Malformed("skip requires a published streaming header").into());
        }
        if *remaining == 0 {
            return Ok(ControlStep::Ready(None));
        }
        let result = self.advance_stream_skip_inner(channel, budget, remaining);
        self.stream_boundary = matches!(&result, Ok(ControlStep::Ready(_)));
        if result.is_err() {
            self.fail_stream();
            if let Some(managed) = self.managed.as_mut() {
                managed.clear_pending();
            }
        }
        result
    }

    fn advance_stream_skip_inner(
        &mut self,
        channel: &mut Channel,
        budget: &mut IoBudget,
        remaining: &mut usize,
    ) -> Result<ControlStep<Option<StreamEvent>>, QueryError> {
        budget.check().map_err(ChannelError::from)?;
        // The previously paused message is still pending. Waive only the
        // old batch reservation failure, and validate the message normally.
        self.deferred_pause = None;
        self.pause_origin = None;
        if let Some(managed) = self.managed.as_mut() {
            while let Some(event) = managed.pop() {
                match event {
                    StreamEvent::Rows(rows) => {
                        if let Some(suffix) = skip_batch(rows, remaining) {
                            return Ok(ControlStep::Ready(Some(StreamEvent::Rows(suffix))));
                        }
                        if *remaining == 0 {
                            return Ok(ControlStep::Ready(None));
                        }
                    }
                    end @ StreamEvent::End { .. } => {
                        return Ok(ControlStep::Ready(Some(end)));
                    }
                    StreamEvent::Header(_) => {
                        return Err(WireError::Malformed(
                            "unexpected managed header while skipping",
                        )
                        .into());
                    }
                }
            }
        }
        if let Some(rows) = self.collector.take_stream_rows()? {
            let suffix = skip_batch(rows, remaining);
            if *remaining == 0 {
                return Ok(ControlStep::Ready(suffix.map(StreamEvent::Rows)));
            }
        }
        match self.advance_inner(channel, budget, ReadMode::Skip(remaining))? {
            ControlStep::Ready(Some(Delivery::Streaming(StreamEvent::End {
                tail,
                completion,
                total_rows,
                metadata_status,
            }))) => {
                let completion = if let Some(managed) = self.managed.as_mut() {
                    managed.finish_skipped_set(completion, metadata_status)?
                } else {
                    completion
                };
                Ok(ControlStep::Ready(Some(StreamEvent::End {
                    tail,
                    completion,
                    total_rows,
                    metadata_status,
                })))
            }
            ControlStep::Ready(None) => Ok(ControlStep::Ready(None)),
            ControlStep::Ready(Some(_)) => Err(WireError::Malformed("wrong skip delivery").into()),
            ControlStep::Control => Ok(ControlStep::Control),
        }
    }

    fn fail_stream(&mut self) {
        self.phase = ResponsePhase::Finished;
        self.pending_message = None;
        self.deferred_pause = None;
        self.pause_origin = None;
    }

    fn advance_stream_raw(
        &mut self,
        channel: &mut Channel,
        budget: &mut IoBudget,
        row_limit: NonZeroUsize,
    ) -> Result<ControlStep<StreamEvent>, QueryError> {
        self.stream_boundary = false;
        let result = if self.streaming {
            self.advance_inner(channel, budget, ReadMode::Stream(row_limit))
                .and_then(|step| match step {
                    ControlStep::Ready(Some(Delivery::Streaming(event))) => {
                        Ok(ControlStep::Ready(event))
                    }
                    ControlStep::Ready(_) => {
                        Err(WireError::Malformed("wrong query delivery").into())
                    }
                    ControlStep::Control => Ok(ControlStep::Control),
                })
        } else {
            Err(WireError::Malformed("query is not streaming").into())
        };
        if result
            .as_ref()
            .is_err_and(|error| !matches!(error, QueryError::Paused(_)))
        {
            self.fail_stream();
        }
        result
    }

    /// Receive the next complete result of this command, retaining framing
    /// across waits, host checks and set boundaries. `Ready` publishes one set;
    /// consult `is_finished` before releasing command ownership. The caller
    /// applies every terminator's session facts before advancing again.
    ///
    /// # Errors
    /// Returns real server, resource, protocol or transport failures. Callers
    /// preserve actual sending/confirmation facts when invalidating a session.
    pub fn advance(
        &mut self,
        channel: &mut Channel,
        budget: &mut IoBudget,
    ) -> Result<ControlStep<Response>, QueryError> {
        self.advance_with_data(channel, budget, &[])
    }

    fn advance_buffered_raw(
        &mut self,
        channel: &mut Channel,
        budget: &mut IoBudget,
    ) -> Result<ControlStep<Response>, QueryError> {
        self.advance_buffered(channel, budget, &[])
    }

    /// Advance a buffered text upload with the original caller-owned bytes.
    /// # Errors
    /// Rejects managed delivery or propagates the command failure.
    pub fn advance_with_data(
        &mut self,
        channel: &mut Channel,
        budget: &mut IoBudget,
        data: &[u8],
    ) -> Result<ControlStep<Response>, QueryError> {
        if self.managed.is_some() {
            return Err(WireError::Malformed("managed query needs managed delivery").into());
        }
        self.advance_buffered(channel, budget, data)
    }

    fn advance_buffered(
        &mut self,
        channel: &mut Channel,
        budget: &mut IoBudget,
        data: &[u8],
    ) -> Result<ControlStep<Response>, QueryError> {
        let result = if self.streaming {
            Err(WireError::Malformed("streaming query needs stream delivery").into())
        } else {
            self.advance_inner(channel, budget, ReadMode::Buffered(data))
                .and_then(|step| match step {
                    ControlStep::Ready(Some(Delivery::Buffered(response))) => {
                        Ok(ControlStep::Ready(response))
                    }
                    ControlStep::Ready(_) => {
                        Err(WireError::Malformed("wrong query delivery").into())
                    }
                    ControlStep::Control => Ok(ControlStep::Control),
                })
        };
        if result.is_err() {
            self.phase = ResponsePhase::Finished;
        }
        result
    }

    /// Take validated full-command facts after a local completion-storage failure.
    /// An intermediate set never masquerades as full-command confirmation.
    pub fn take_confirmation(&mut self) -> Option<CommandConfirmation> {
        self.collector.take_confirmation()
    }

    fn pause_rows(
        &mut self,
        error: MemoryError,
    ) -> Result<ControlStep<Option<Delivery>>, QueryError> {
        if let Some(rows) = self.collector.take_stream_rows()? {
            // Report the exact refusal even if the caller releases the prefix.
            self.deferred_pause = Some(error);
            self.stream_boundary = true;
            return Ok(ControlStep::Ready(Some(Delivery::Streaming(
                StreamEvent::Rows(rows),
            ))));
        }
        self.pause_origin = Some(PauseOrigin::Current);
        Err(QueryError::Paused(error))
    }

    fn advance_inner(
        &mut self,
        channel: &mut Channel,
        budget: &mut IoBudget,
        mut mode: ReadMode<'_>,
    ) -> Result<ControlStep<Option<Delivery>>, QueryError> {
        if self.phase == ResponsePhase::Finished {
            return Err(WireError::Malformed("command exchange already ended").into());
        }
        if let Some(error) = self.deferred_pause.take() {
            self.pause_origin = Some(PauseOrigin::Deferred);
            return Err(QueryError::Paused(error));
        }
        self.pause_origin = None;
        if self.pending_message.is_some() {
            budget.check().map_err(ChannelError::from)?;
        }
        if self.phase == ResponsePhase::NextSet {
            // Every set retains its own per-result quota; earlier owners stay
            // charged to the same connection pool. Prepare the next collector
            // only after the previous complete set was returned to its owner.
            let scope =
                Scope::new(Arc::clone(&self.pool), self.memory_limit).map_err(ResultError::from)?;
            let mut collector = Receiver::with_encoding(
                self.capabilities,
                Arc::clone(&scope),
                self.discard,
                self.encoding,
            )?;
            if self.streaming {
                collector.enable_streaming()?;
            }
            self.incoming = MessageReader::tracked(self.max_receive, &scope);
            self.collector = collector;
            self.scope = scope;
            self.phase = ResponsePhase::Reading;
        }
        let mut processed = 0usize;
        let mut cached = None;
        if !self.started {
            channel.new_command()?;
            self.started = true;
        }
        loop {
            if !self.sent {
                match channel
                    .send_until_control(&mut self.sender, &self.request, budget, Some(&self.scope))
                    .inspect_err(|_| {
                        self.discarded_unsent = channel.discarded_unsent_command();
                    })? {
                    ControlStep::Ready(()) => {
                        self.sent = true;
                        self.request = Vec::new();
                        // Publish first-write effects before parsing even a
                        // prefetched reply under a revocable lease.
                        if channel.transport.is_async() {
                            return Ok(ControlStep::Control);
                        }
                    }
                    ControlStep::Control => return Ok(ControlStep::Control),
                }
            }
            if let Some(upload) = self.local_upload.as_mut()
                && upload.is_requested()
            {
                let data = match mode {
                    ReadMode::Buffered(data) => data,
                    _ => &[],
                };
                match upload.advance_with_data(channel, budget, data)? {
                    ControlStep::Ready(progress) => {
                        self.local_progress = Some(progress);
                        self.local_upload = None;
                    }
                    ControlStep::Control => return Ok(ControlStep::Control),
                }
            }
            if let Some(length) = self.incoming.held_length() {
                budget.check().map_err(ChannelError::from)?;
                self.collector.reclaim_page_slack();
                if matches!(mode, ReadMode::Stream(_))
                    && self.can_pause_rows()
                    && let Err(error) = self.scope.charge(length)
                    // Releasing owners can only help if the frame itself fits.
                    && matches!(
                        error,
                        MemoryError::Result { limit, .. } | MemoryError::Total { limit, .. }
                            if length <= limit
                    )
                {
                    return self.pause_rows(error);
                }
                self.incoming.resume_header();
            }
            let mut data = if let Some(data) = cached.take().or_else(|| self.pending_message.take())
            {
                data
            } else {
                let data = match channel.receive_until_control(
                    &mut self.incoming,
                    budget,
                    Some(&self.scope),
                )? {
                    ControlStep::Ready(data) => data,
                    ControlStep::Control => return Ok(ControlStep::Control),
                };
                self.incoming = MessageReader::tracked(self.max_receive, &self.scope);
                data
            };
            // An unused permission belongs only to this command's first
            // response. Drop it on any other packet, before row parsing, so a
            // later text row beginning with a NULL byte cannot trigger upload.
            if let Some(mut upload) = self.local_upload.take() {
                if data.first() == Some(&0xfb) {
                    upload.accept_request()?;
                    self.local_upload = Some(upload);
                    return Ok(ControlStep::Control);
                }
                self.local_progress = Some(upload.progress());
            }
            if matches!(mode, ReadMode::Stream(_))
                && let Err(error) = self.collector.preflight_stream_row(&data)
            {
                match error {
                    ResultError::Memory(error) if self.can_pause_rows() => {
                        self.pending_message = Some(data);
                        return self.pause_rows(error);
                    }
                    error => return Err(error.into()),
                }
            }
            processed = processed.saturating_add(data.len());
            let delivery = match &mut mode {
                ReadMode::Stream(limit) => self.collector.push_stream_owned(&mut data, limit.get()),
                ReadMode::Buffered(_) => self
                    .collector
                    .push_owned(&mut data)
                    .map(|response| response.map(Delivery::Buffered)),
                ReadMode::Skip(remaining) => {
                    self.collector.push_stream_skip(&data).map(|skipped| {
                        **remaining -= skipped.rows;
                        skipped.end.map(Delivery::Streaming)
                    })
                }
            };
            // Only recycle a complete buffer for immediate local consumption.
            // No spare capacity may survive a signal, yield, pause or return.
            let reusable = (matches!(delivery, Ok(None))
                && processed < 256 * 1024
                && (1..=512).contains(&data.len()))
            .then_some(data);
            // A parsed final OK/ERR is not trusted until its compression frame
            // has ended. This check also precedes exposing terminal facts on a
            // subsequent local Completion/diagnostic storage failure. Legal
            // intermediate MORE/legacy OUT sets and streaming rows have no
            // whole-command facts and continue under the same framing state.
            if self.collector.has_terminal_facts()
                && let Err(error) = channel.finish_response()
            {
                self.collector.invalidate_terminal_facts();
                return Err(error.into());
            }
            let delivery = delivery?;
            if self.collector.retaining_rows() && !matches!(mode, ReadMode::Skip(_)) {
                let mut reusable = reusable;
                loop {
                    self.incoming
                        .guard_result_header(&self.scope, self.collector.page_reclaim_reserve());
                    let Some(body) = reusable.as_mut() else { break };
                    let Some(frame) = channel.reuse_plain_row(&self.incoming, body, budget)? else {
                        break;
                    };
                    // The channel has committed this frame. Preserve owned delivery
                    // for stream preflight, terminal packets and page transitions.
                    if !matches!(mode, ReadMode::Buffered(_))
                        || !self.collector.try_cached_row(frame)?
                    {
                        body.as_mut_slice().copy_from_slice(frame);
                        cached = reusable;
                        break;
                    }
                    processed += frame.len();
                    if processed >= 256 * 1024 {
                        reusable = None;
                    }
                }
            }
            if let Some(delivery) = delivery {
                match &delivery {
                    Delivery::Buffered(response) => {
                        self.phase = ResponsePhase::after_set(
                            text::has_more(response) || self.collector.legacy_out_has_tail(),
                        );
                    }
                    Delivery::Streaming(StreamEvent::Header(_)) => {
                        self.phase = ResponsePhase::StreamingRows
                    }
                    Delivery::Streaming(StreamEvent::End { completion, .. }) => {
                        self.phase = ResponsePhase::after_set(
                            self.collector.legacy_out_has_tail()
                                || completion
                                    .status_flags()
                                    .contains(StatusFlags::SERVER_MORE_RESULTS_EXISTS),
                        );
                    }
                    Delivery::Streaming(_) => (),
                }
                self.stream_boundary = matches!(mode, ReadMode::Stream(_));
                return Ok(ControlStep::Ready(Some(delivery)));
            }
            if matches!(&mode, ReadMode::Skip(remaining) if **remaining == 0) {
                return Ok(ControlStep::Ready(None));
            }
            if processed >= 256 * 1024 {
                if let Some(rows) = self.collector.take_stream_rows()? {
                    self.stream_boundary = true;
                    return Ok(ControlStep::Ready(Some(Delivery::Streaming(
                        StreamEvent::Rows(rows),
                    ))));
                }
                return Ok(ControlStep::Control);
            }
        }
    }
}

fn skip_batch(mut rows: RowBatch, remaining: &mut usize) -> Option<RowBatch> {
    *remaining -= rows.skip_prefix(*remaining);
    (rows.row_count != 0).then_some(rows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::{self, OpenOptions};
    use std::path::PathBuf;

    #[test]
    fn query_releases_request_only_after_flush() {
        use crate::transport::{channel::paused_peer, compression::Algorithm};

        for compression in [None, Some(Algorithm::Zlib), Some(Algorithm::Zstd)] {
            let mut request = vec![b'x'; 512 * 1024];
            request[0] = 3;
            let (mut channel, mut budget, peer) = paused_peer(request.clone(), compression);
            let flags = CapabilityFlags::CLIENT_PROTOCOL_41 | CapabilityFlags::CLIENT_DEPRECATE_EOF;
            let mut query = Query::new(request, flags, 1_000_000, 8192, 2_000_000)
                .unwrap()
                .with_streaming()
                .unwrap();
            let capacity = query.request.capacity();
            assert!(matches!(
                query
                    .advance_stream(&mut channel, &mut budget, NonZeroUsize::MIN)
                    .unwrap(),
                ControlStep::Control
            ));
            assert_eq!(query.progress(), RequestProgress::Sending);
            while !query.sent {
                assert_eq!(query.request.capacity(), capacity);
                assert!(matches!(
                    query
                        .advance_stream(&mut channel, &mut budget, NonZeroUsize::MIN)
                        .unwrap(),
                    ControlStep::Control
                ));
            }
            let mut socket = peer.join().unwrap();
            assert_eq!(query.progress(), RequestProgress::AwaitingResponse);
            assert_eq!(query.request.capacity(), 0);
            if compression.is_none() {
                resume_stream(&mut query, &mut channel, &mut budget, &mut socket);
            }
        }
    }

    fn resume_stream(
        query: &mut Query,
        channel: &mut Channel,
        budget: &mut IoBudget,
        socket: &mut std::net::TcpStream,
    ) {
        use crate::protocol::framing::{Sequence, write_message};
        use mysql_common::{constants::ColumnType, packets::Column, proto::MySerialize};

        let mut column = Vec::new();
        Column::new(ColumnType::MYSQL_TYPE_VAR_STRING)
            .with_column_length(4096)
            .serialize(&mut column);
        let mut row = vec![0xfc, 0, 16];
        row.resize(4099, b'x');
        let mut sequence = Sequence::new(1);
        for packet in [
            &[1][..],
            &column,
            &row,
            &[0xfe, 0, 0, 10, 0, 0, 0],
            &[0, 0, 0, 2, 0, 0, 0],
        ] {
            write_message(socket, packet, &mut sequence, 8192).unwrap();
        }
        let mut next = |query: &mut Query| loop {
            let result = query.advance_stream(channel, budget, NonZeroUsize::MIN);
            assert_eq!(query.request.capacity(), 0);
            match result {
                Ok(ControlStep::Control) => (),
                Ok(ControlStep::Ready(event)) => break Ok(event),
                Err(error) => break Err(error),
            }
        };
        assert!(matches!(next(query), Ok(StreamEvent::Header(_))));
        let credit = query
            .scope
            .charge(2_000_000 - query.scope.used() - 6000)
            .unwrap();
        assert!(matches!(next(query), Err(QueryError::Paused(_))));
        assert!(query.resource_paused());
        drop(credit);
        assert!(matches!(next(query), Ok(StreamEvent::Rows(_))));
        assert!(matches!(next(query), Ok(StreamEvent::End { .. })));
        assert!(!query.is_finished());
        assert!(matches!(next(query), Ok(StreamEvent::End { .. })));
        assert!(query.is_finished());
    }

    struct LocalFile(PathBuf);
    impl Drop for LocalFile {
        fn drop(&mut self) {
            fs::remove_file(&self.0).unwrap();
        }
    }

    #[test]
    fn stream_skip_hands_back_an_undelivered_batch_suffix_in_order() {
        use crate::transport::socket::Transport;
        use mysql_common::constants::ColumnType;
        use mysql_common::packets::Column;
        use mysql_common::proto::MySerialize;
        use std::net::TcpListener;

        let flags = CapabilityFlags::CLIENT_PROTOCOL_41 | CapabilityFlags::CLIENT_DEPRECATE_EOF;
        let mut query = Query::new(vec![3], flags, 4096, 4096, 4096)
            .unwrap()
            .with_streaming()
            .unwrap();
        let mut column = Vec::new();
        Column::new(ColumnType::MYSQL_TYPE_VAR_STRING).serialize(&mut column);
        assert!(query.collector.push_stream(&[1], 8).unwrap().is_none());
        assert!(matches!(
            query.collector.push_stream(&column, 8).unwrap(),
            Some(StreamEvent::Header(_))
        ));
        query.phase = ResponsePhase::StreamingRows;
        // The normal receive driver has accumulated rows but has yet to
        // deliver the batch (for example, a control yield while reading).
        for &value in b"abc" {
            query.collector.preflight_stream_row(&[1, value]).unwrap();
            assert!(
                query
                    .collector
                    .push_stream(&[1, value], 8)
                    .unwrap()
                    .is_none()
            );
        }
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let mut channel = Channel::new(
            Transport::tcp(listener.local_addr().unwrap()).unwrap(),
            false,
        );
        let mut budget = IoBudget::new(
            crate::transport::deadline::TimeoutKind::Operation,
            None,
            None,
            None,
        );
        let mut remaining = 1;
        let ControlStep::Ready(Some(StreamEvent::Rows(rows))) = query
            .advance_stream_skip(&mut channel, &mut budget, &mut remaining)
            .unwrap()
        else {
            panic!("the already buffered suffix must be returned without wire access");
        };
        assert_eq!(remaining, 0);
        assert_eq!(rows.row_count, 2);
        for (index, &value) in b"bc".iter().enumerate() {
            assert_eq!(
                rows.row(index).unwrap().raw(0).unwrap().unwrap(),
                Some(&[value][..])
            );
        }
        assert!(query.collector.take_stream_rows().unwrap().is_none());
    }

    #[test]
    fn local_work_storage_does_not_charge_live_result_quotas() {
        let path =
            std::env::temp_dir().join(format!("sqlaero-local-work-quota-{}", std::process::id()));
        let opened = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .unwrap();
        let file = LocalFile(path);
        opened.set_len(128 * 1024).unwrap();
        drop(opened);
        let pool = Pool::new(4096);
        let old_result = Scope::new(Arc::clone(&pool), 4096).unwrap();
        let old_credit = old_result.charge(512).unwrap();
        let old_used = pool.used();
        let query = Query::with_pool(
            vec![Command::COM_QUERY as u8],
            CapabilityFlags::CLIENT_LOCAL_FILES,
            128 * 1024,
            128 * 1024,
            4096,
            Arc::clone(&pool),
            false,
        )
        .unwrap();
        let before = pool.used();
        let query = query
            .with_local_infile(Source::open(&file.0).unwrap())
            .unwrap();
        assert_eq!(pool.used(), before);
        assert_eq!(old_result.used(), old_used);
        assert_eq!(query.local_progress().unwrap().read_bytes, 0);
        assert!(matches!(
            query.scope.charge(4096),
            Err(MemoryError::Result { limit: 4096, .. })
        ));
        drop(query);
        assert_eq!(pool.used(), old_used);
        drop(old_credit);
        drop(old_result);
        assert_eq!(pool.used(), 0);
    }
}
