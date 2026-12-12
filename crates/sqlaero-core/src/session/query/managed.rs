//! Bounded lookahead for managed CALL outputs.

use super::*;
use crate::memory::Reservation;
use crate::result::text::{Completion, Header};
use std::ops::{Deref, DerefMut};

/// Managed CALL delivery keeps an internal output's actual status independent
/// of business results and their counters. Ordinary query delivery is unchanged.
pub enum Managed<T> {
    /// One original business result or streaming boundary.
    Public(T),
    /// An actual validated native output terminator, never a business set.
    /// Apply its status/session tracking before continuing the original CALL.
    InternalOutput {
        /// The original completion, without synthesized status flags.
        completion: Completion,
        /// Original legacy metadata flags, when that packet existed.
        metadata_status: Option<StatusFlags>,
    },
}

pub(super) struct ManagedOutputs {
    expected: usize,
    output: Option<RowBatch>,
    seen: bool,
    header: Option<Header>,
    rows: [Option<RowBatch>; 2],
    pub(super) end: Option<StreamEvent>,
    publish: bool,
    business: bool,
    failed_completion: Option<(Completion, Option<StatusFlags>)>,
}

impl ManagedOutputs {
    fn new(expected: usize) -> Self {
        Self {
            expected,
            output: None,
            seen: false,
            header: None,
            rows: [None, None],
            end: None,
            publish: false,
            business: false,
            failed_completion: None,
        }
    }

    pub(super) fn published_business(&self) -> bool {
        self.business && self.header.is_none()
    }

    // A zero/one-row lookahead may already own the terminator. Keep it
    // queued and tell the caller whether the wire has reached the set end.
    pub(super) fn discard_rows(&mut self) -> Result<bool, QueryError> {
        if !self.published_business() {
            return Err(
                WireError::Malformed("discard requires a published business header").into(),
            );
        }
        self.rows = [None, None];
        Ok(self.end.is_some())
    }

    pub(super) fn finish_skipped_set(
        &mut self,
        completion: Completion,
        metadata_status: Option<StatusFlags>,
    ) -> Result<Completion, QueryError> {
        self.business = false;
        if output_status(completion.status_flags(), metadata_status) {
            return Err(self.invalid(
                completion,
                metadata_status,
                WireError::Malformed("managed output has more than one row"),
            ));
        }
        Ok(completion)
    }

    pub(super) fn pending(&self) -> bool {
        self.header.is_some() || self.rows.iter().any(Option::is_some) || self.end.is_some()
    }

    pub(super) fn pop(&mut self) -> Option<StreamEvent> {
        if !self.publish {
            return None;
        }
        if let Some(header) = self.header.take() {
            return Some(StreamEvent::Header(header));
        }
        if let Some(rows) = self.rows[0].take() {
            self.rows[0] = self.rows[1].take();
            return Some(StreamEvent::Rows(rows));
        }
        self.publish = false;
        if let Some(end) = self.end.take() {
            self.business = false;
            return Some(end);
        }
        None
    }

    fn retain(&mut self, rows: RowBatch) -> Result<(), WireError> {
        if self.seen {
            return Err(WireError::Malformed("duplicate managed output result"));
        }
        if rows.row_count != 1 || rows.columns.len() != self.expected {
            return Err(WireError::Malformed(
                "managed output row or column count mismatch",
            ));
        }
        self.seen = true;
        self.output = Some(rows);
        Ok(())
    }

    fn internal<T>(
        &mut self,
        rows: Option<RowBatch>,
        completion: Completion,
        metadata_status: Option<StatusFlags>,
    ) -> Result<Managed<T>, QueryError> {
        let result = rows
            .ok_or(WireError::Malformed(
                "managed output requires exactly one row",
            ))
            .and_then(|rows| self.retain(rows));
        match result {
            Ok(()) => Ok(Managed::InternalOutput {
                completion,
                metadata_status,
            }),
            Err(error) => Err(self.invalid(completion, metadata_status, error)),
        }
    }

    fn invalid(
        &mut self,
        completion: Completion,
        metadata_status: Option<StatusFlags>,
        error: WireError,
    ) -> QueryError {
        self.failed_completion = Some((completion, metadata_status));
        error.into()
    }

    pub(super) fn clear_pending(&mut self) {
        self.header = None;
        self.rows = [None, None];
        self.end = None;
        self.publish = false;
        self.business = false;
    }
}

// One concrete opt-in control owner, not a result registry or growable queue.
// Keep one checked allocation: ordinary queries carry only its empty handle.
pub(super) struct ManagedStorage {
    state: Vec<ManagedOutputs>,
    _owner: Reservation,
}
impl ManagedStorage {
    fn new(expected: usize, scope: &Arc<Scope>) -> Result<Self, ResultError> {
        let mut owner = scope.charge(std::mem::size_of::<ManagedOutputs>())?;
        let mut state = Vec::new();
        state
            .try_reserve_exact(1)
            .map_err(crate::memory::MemoryError::from)?;
        owner.resize(
            state
                .capacity()
                .checked_mul(std::mem::size_of::<ManagedOutputs>())
                .ok_or(WireError::Malformed("managed control capacity overflow"))?,
        )?;
        state.push(ManagedOutputs::new(expected));
        Ok(Self {
            state,
            _owner: owner,
        })
    }
}
impl Deref for ManagedStorage {
    type Target = ManagedOutputs;
    fn deref(&self) -> &Self::Target {
        &self.state[0]
    }
}
impl DerefMut for ManagedStorage {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.state[0]
    }
}

fn output_status(status: StatusFlags, metadata_status: Option<StatusFlags>) -> bool {
    (status | metadata_status.unwrap_or_default()).contains(StatusFlags::SERVER_PS_OUT_PARAMS)
}

impl Query {
    /// Hide only a prepared CALL's explicitly managed native OUT/INOUT result.
    /// This opt-in belongs to callproc with known output directions. Direct
    /// execute CALL and calls without outputs must keep ordinary delivery.
    ///
    /// # Errors
    /// Rejects a started, non-EXECUTE, zero-output, duplicate or discard-only
    /// setup before sending bytes. The caller supplies the declared count;
    /// this does not inspect SQL or query a routine signature.
    pub fn with_managed_outputs(mut self, expected: usize) -> Result<Self, QueryError> {
        if self.started
            || self.managed.is_some()
            || self.encoding != RowEncoding::Binary
            || expected == 0
            || self.discard
        {
            return Err(WireError::Malformed("invalid managed output command").into());
        }
        self.managed = Some(ManagedStorage::new(expected, &self.scope)?);
        Ok(self)
    }

    /// Consume one completely received and shape-validated native output row.
    /// A later error does not erase it. This alone does not assert that the
    /// full CALL succeeded or that a public output mapping is ready.
    pub fn take_call_output(&mut self) -> Option<RowBatch> {
        self.managed
            .as_mut()
            .and_then(|managed| managed.output.take())
    }

    /// Consume a real non-business terminator saved only when subsequent OUT
    /// shape/duplicate validation failed. Publish its actual session status
    /// before reporting that error; it is never a whole-CALL confirmation.
    /// Normal InternalOutput events do not duplicate their completion here.
    pub fn take_managed_completion(&mut self) -> Option<(Completion, Option<StatusFlags>)> {
        self.managed
            .as_mut()
            .and_then(|managed| managed.failed_completion.take())
    }

    /// Receive one buffered business set or one actual managed OUT completion.
    /// It uses the same complete-set parser, without a second network driver.
    ///
    /// # Errors
    /// Returns real exchange errors and native output shape/duplicate errors.
    /// After the latter, take_managed_completion retains its real terminator.
    pub fn advance_managed(
        &mut self,
        channel: &mut Channel,
        budget: &mut IoBudget,
    ) -> Result<ControlStep<Managed<Response>>, QueryError> {
        if self.managed.is_none() || self.streaming {
            return Err(WireError::Malformed("query needs managed buffered delivery").into());
        }
        let result = self.advance_buffered_raw(channel, budget).and_then(|step| {
            let response = match step {
                ControlStep::Ready(response) => response,
                ControlStep::Control => return Ok(ControlStep::Control),
            };
            let metadata_status = match &response {
                Response::Rows(rows) => rows.metadata_status,
                _ => None,
            };
            if !output_status(response.completion().status_flags(), metadata_status) {
                return Ok(ControlStep::Ready(Managed::Public(response)));
            }
            let managed = self
                .managed
                .as_mut()
                .ok_or(WireError::Malformed("missing managed query state"))?;
            let (rows, completion) = match response {
                Response::Rows(rows) => (Some(rows.rows), rows.completion),
                Response::Command(completion) | Response::Counted { completion, .. } => {
                    (None, completion)
                }
            };
            managed
                .internal(rows, completion, metadata_status)
                .map(ControlStep::Ready)
        });
        if result.is_err() {
            self.phase = ResponsePhase::Finished;
        }
        result
    }

    /// Receive managed streaming delivery. Only this explicit mode waits for
    /// up to two native rows or the real set End before publishing its header.
    /// Two business rows are replayed in order without reading a third row.
    ///
    /// # Errors
    /// Returns actual parser/storage/transport errors without replaying SQL.
    /// Completed output and its real error completion remain independently
    /// takeable after a later failure or host signal.
    pub fn advance_managed_stream(
        &mut self,
        channel: &mut Channel,
        budget: &mut IoBudget,
        row_limit: NonZeroUsize,
    ) -> Result<ControlStep<Managed<StreamEvent>>, QueryError> {
        if self.managed.is_none() || !self.streaming {
            return Err(WireError::Malformed("query needs managed streaming delivery").into());
        }
        self.stream_boundary = false;
        let result = self.advance_managed_stream_inner(channel, budget, row_limit);
        match &result {
            Ok(ControlStep::Ready(Managed::Public(_))) => self.stream_boundary = true,
            Err(QueryError::Paused(_)) => self.stream_boundary = false,
            Err(_) => {
                self.phase = ResponsePhase::Finished;
                if let Some(managed) = self.managed.as_mut() {
                    managed.clear_pending();
                }
            }
            _ => self.stream_boundary = false,
        }
        result
    }

    fn advance_managed_stream_inner(
        &mut self,
        channel: &mut Channel,
        budget: &mut IoBudget,
        row_limit: NonZeroUsize,
    ) -> Result<ControlStep<Managed<StreamEvent>>, QueryError> {
        loop {
            let managed = self
                .managed
                .as_mut()
                .ok_or(WireError::Malformed("missing managed query state"))?;
            if let Some(event) = managed.pop() {
                return Ok(ControlStep::Ready(Managed::Public(event)));
            }
            let limit = if managed.business {
                row_limit
            } else {
                NonZeroUsize::MIN
            };
            let event = match self.advance_stream_raw(channel, budget, limit)? {
                ControlStep::Ready(event) => event,
                ControlStep::Control => return Ok(ControlStep::Control),
            };
            let managed = self
                .managed
                .as_mut()
                .ok_or(WireError::Malformed("missing managed query state"))?;
            match event {
                StreamEvent::Header(header) => managed.header = Some(header),
                StreamEvent::Rows(rows) if managed.business => {
                    return Ok(ControlStep::Ready(Managed::Public(StreamEvent::Rows(rows))));
                }
                StreamEvent::Rows(rows) => {
                    if rows.row_count != 1 || managed.header.is_none() {
                        return Err(
                            WireError::Malformed("invalid managed lookahead row boundary").into(),
                        );
                    }
                    if managed.rows[0].is_none() {
                        managed.rows[0] = Some(rows);
                    } else {
                        if managed
                            .header
                            .as_ref()
                            .and_then(|header| header.metadata_status)
                            .is_some_and(|status| {
                                status.contains(StatusFlags::SERVER_PS_OUT_PARAMS)
                            })
                        {
                            return Err(WireError::Malformed(
                                "managed output has more than one row",
                            )
                            .into());
                        }
                        managed.rows[1] = Some(rows);
                        managed.publish = true;
                        managed.business = true;
                    }
                }
                StreamEvent::End {
                    tail,
                    completion,
                    total_rows,
                    metadata_status,
                } => {
                    if output_status(completion.status_flags(), metadata_status) {
                        if managed.business {
                            return Err(managed.invalid(
                                completion,
                                metadata_status,
                                WireError::Malformed("managed output has more than one row"),
                            ));
                        }
                        if tail.is_some() {
                            return Err(managed.invalid(
                                completion,
                                metadata_status,
                                WireError::Malformed("invalid managed lookahead tail"),
                            ));
                        }
                        let rows = managed.rows[0].take();
                        managed.header = None;
                        return managed
                            .internal(rows, completion, metadata_status)
                            .map(ControlStep::Ready);
                    }
                    let end = StreamEvent::End {
                        tail,
                        completion,
                        total_rows,
                        metadata_status,
                    };
                    if managed.header.is_some() {
                        managed.end = Some(end);
                        managed.publish = true;
                        managed.business = true;
                    } else {
                        managed.business = false;
                        return Ok(ControlStep::Ready(Managed::Public(end)));
                    }
                }
            }
        }
    }
}
