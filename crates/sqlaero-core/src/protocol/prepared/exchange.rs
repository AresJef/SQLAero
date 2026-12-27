//! Cooperative prepared control commands over the one shared channel.

use super::{PrepareReceiver, Statement};
use crate::memory::{Pool, Reservation, Scope};
use crate::protocol::CapabilityFlags;
use crate::protocol::framing::{MessageReader, MessageWriter, WireError};
use crate::result::text::ResultError;
use crate::session::query::{QueryError, RequestProgress};
use crate::transport::channel::{Channel, ControlStep};
use crate::transport::deadline::IoBudget;
use std::mem::size_of;
use std::sync::Arc;

/// One PREPARE request and its complete metadata acknowledgement.
pub struct Prepare {
    mutates_session: bool,
    observation: crate::bind::template::Observation,
    request: Option<Arc<Vec<u8>>>,
    sender: MessageWriter,
    incoming: MessageReader,
    receiver: PrepareReceiver,
    scope: Arc<Scope>,
    max_receive: usize,
    started: bool,
    discarded_unsent: bool,
    finished: bool,
    _owner: Reservation,
}

impl Prepare {
    /// Prepare a complete request beginning with COM_STMT_PREPARE (0x16).
    /// The result scope belongs to the existing connection allocation pool.
    ///
    /// # Errors
    /// Returns local command, request-limit or actual allocation failures.
    pub fn new(
        request: Arc<Vec<u8>>,
        capabilities: CapabilityFlags,
        max_send: usize,
        max_receive: usize,
        memory_limit: usize,
        pool: Arc<Pool>,
    ) -> Result<Self, QueryError> {
        if request.first() != Some(&0x16) {
            return Err(WireError::Malformed("expected COM_STMT_PREPARE request").into());
        }
        let sender = MessageWriter::new(request.len(), max_send)?;
        let scope = Scope::new(pool, memory_limit).map_err(ResultError::from)?;
        let owner = scope.charge(size_of::<Self>()).map_err(ResultError::from)?;
        let receiver = PrepareReceiver::new(capabilities, Arc::clone(&scope));
        Ok(Self {
            mutates_session: true,
            observation: Default::default(),
            request: Some(request),
            sender,
            incoming: MessageReader::tracked(max_receive, &scope),
            receiver,
            scope,
            max_receive,
            started: false,
            discarded_unsent: false,
            finished: false,
            _owner: owner,
        })
    }

    pub(crate) fn observe(&mut self, facts: &crate::session::state::Facts) -> ControlStep<()> {
        if !self.started
            && let Some(request) = &self.request
        {
            let Some(dirty) = facts.mutates_session(request, &mut self.observation) else {
                return ControlStep::Control;
            };
            self.mutates_session = dirty;
        }
        ControlStep::Ready(())
    }

    pub(crate) fn mutates_session(&self) -> bool {
        self.mutates_session
    }

    /// Actual request transfer facts; preparing is not execution of target SQL.
    #[must_use]
    pub fn progress(&self) -> RequestProgress {
        if self.request.is_none() {
            RequestProgress::AwaitingResponse
        } else if !self.discarded_unsent && self.sender.has_started() {
            RequestProgress::Sending
        } else {
            RequestProgress::NotSent
        }
    }

    /// A provisional ID if the server allocated it before a later failure.
    #[must_use]
    pub fn statement_id(&self) -> Option<u32> {
        self.receiver.statement_id()
    }

    /// Whether a complete server ERR was received, independently of its storage.
    #[must_use]
    pub fn received_server_err(&self) -> bool {
        self.receiver.received_server_err()
    }

    /// Whether the control exchange has ended, including a terminal failure.
    #[must_use]
    pub const fn is_finished(&self) -> bool {
        self.finished
    }

    /// Advance bounded protocol work using the original command's remaining
    /// deadline. Every Control return lets the boundary check host signals.
    ///
    /// # Errors
    /// Returns the shared server/wire/resource/channel error without retrying.
    pub fn advance(
        &mut self,
        channel: &mut Channel,
        budget: &mut IoBudget,
    ) -> Result<ControlStep<Statement>, QueryError> {
        let result = self.advance_inner(channel, budget);
        if result.is_err() {
            self.finished = true;
        }
        result
    }

    fn advance_inner(
        &mut self,
        channel: &mut Channel,
        budget: &mut IoBudget,
    ) -> Result<ControlStep<Statement>, QueryError> {
        if self.finished {
            return Err(WireError::Malformed("prepare exchange already ended").into());
        }
        if !self.started {
            channel.new_command()?;
            self.started = true;
        }
        let mut processed = 0_usize;
        loop {
            if let Some(request) = &self.request {
                match channel
                    .send_until_control(&mut self.sender, request, budget, Some(&self.scope))
                    .inspect_err(|_| {
                        self.discarded_unsent = channel.discarded_unsent_command();
                    })? {
                    ControlStep::Ready(()) => {
                        self.request = None;
                    }
                    ControlStep::Control => return Ok(ControlStep::Control),
                }
            }
            let packet = match channel.receive_until_control(
                &mut self.incoming,
                budget,
                Some(&self.scope),
            )? {
                ControlStep::Ready(packet) => packet,
                ControlStep::Control => return Ok(ControlStep::Control),
            };
            self.incoming = MessageReader::tracked(self.max_receive, &self.scope);
            processed = processed.saturating_add(packet.len());
            let result = self.receiver.push(&packet);
            if (matches!(&result, Ok(Some(_))) || self.receiver.received_server_err())
                && let Err(error) = channel.finish_response()
            {
                self.receiver.invalidate_terminal_facts();
                return Err(error.into());
            }
            if let Some(statement) = result? {
                self.finished = true;
                return Ok(ControlStep::Ready(statement));
            }
            if processed >= 256 * 1024 {
                return Ok(ControlStep::Control);
            }
        }
    }
}

/// One no-response COM_STMT_CLOSE command. Completion confirms only that all
/// request bytes were flushed; MySQL sends no release acknowledgement.
pub struct Close {
    request: [u8; 5],
    sender: MessageWriter,
    started: bool,
    finished: bool,
    discarded_unsent: bool,
}

impl Close {
    pub(crate) fn id(&self) -> u32 {
        let [_, a, b, c, d] = self.request;
        u32::from_le_bytes([a, b, c, d])
    }

    /// Prepare release of the current connection's explicitly owned handle.
    ///
    /// # Errors
    /// Returns a send-limit failure before a channel is touched.
    pub fn new_control(statement_id: u32, max_send: usize) -> Result<Self, WireError> {
        let mut request = [0x19, 0, 0, 0, 0];
        request[1..].copy_from_slice(&statement_id.to_le_bytes());
        Ok(Self {
            request,
            sender: MessageWriter::new(5, max_send)?,
            started: false,
            finished: false,
            discarded_unsent: false,
        })
    }

    /// Actual transfer entry, without claiming that the peer applied CLOSE.
    #[must_use]
    pub fn has_started(&self) -> bool {
        !self.discarded_unsent && self.sender.has_started()
    }

    /// Whether a local staging failure discarded this synchronized command
    /// before any downstream write attempt.
    #[must_use]
    pub fn discarded_unsent_command(&self) -> bool {
        self.discarded_unsent
    }

    /// Advance one no-response command at an already safe command boundary.
    ///
    /// # Errors
    /// Preserves real send/channel/timeout errors; never receives a fake OK.
    pub fn advance(
        &mut self,
        channel: &mut Channel,
        budget: &mut IoBudget,
    ) -> Result<ControlStep<()>, QueryError> {
        let result = self.advance_inner(channel, budget);
        if result.is_err() {
            self.finished = true;
        }
        result
    }

    fn advance_inner(
        &mut self,
        channel: &mut Channel,
        budget: &mut IoBudget,
    ) -> Result<ControlStep<()>, QueryError> {
        if self.finished {
            return Err(WireError::Malformed("close exchange already ended").into());
        }
        if !self.started {
            channel.new_command()?;
            self.started = true;
        }
        match channel
            .send_control_until_control(&mut self.sender, &self.request, budget)
            .inspect_err(|_| {
                self.discarded_unsent = channel.discarded_unsent_command();
            })? {
            ControlStep::Ready(()) => {
                self.finished = true;
                Ok(ControlStep::Ready(()))
            }
            ControlStep::Control => Ok(ControlStep::Control),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::{channel::paused_peer, compression::Algorithm};

    #[test]
    fn prepare_releases_request_only_after_flush() {
        for compression in [None, Some(Algorithm::Zlib), Some(Algorithm::Zstd)] {
            let mut request = vec![b'x'; 512 * 1024];
            request[0] = 0x16;
            let (mut channel, mut budget, peer) = paused_peer(request.clone(), compression);
            let request = Arc::new(request);
            let mut prepare = Prepare::new(
                Arc::clone(&request),
                CapabilityFlags::CLIENT_PROTOCOL_41,
                1_000_000,
                8192,
                2_000_000,
                Pool::new(2_000_000),
            )
            .unwrap();
            assert!(matches!(
                prepare.advance(&mut channel, &mut budget).unwrap(),
                ControlStep::Control
            ));
            assert_eq!(prepare.progress(), RequestProgress::Sending);
            while let Some(retained) = &prepare.request {
                assert!(Arc::ptr_eq(retained, &request));
                assert!(matches!(
                    prepare.advance(&mut channel, &mut budget).unwrap(),
                    ControlStep::Control
                ));
            }
            let _socket = peer.join().unwrap();
            assert_eq!(prepare.progress(), RequestProgress::AwaitingResponse);
            assert_eq!(Arc::strong_count(&request), 1);
            assert!(!prepare.is_finished());
        }
    }
}
