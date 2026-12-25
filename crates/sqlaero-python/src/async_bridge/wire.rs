#![deny(unsafe_code)]
//! A loopback peer with protocol-41 framing. TLS peers supply a real greeting.
use super::{Phase, Shared, lock};
use crate::{async_rt, errors, target::mysql::binding::Request};
use pyo3::prelude::*;
use sqlaero_core::{
    charset,
    protocol::{
        CapabilityFlags, StatusFlags, auth::AuthPath, framing::WireError, prepared::Prepare,
    },
    result::text::StreamEvent,
    session::{
        connect::{
            Authenticated, ConnectError, ConnectParams, ConnectTls, Endpoint, Establish,
            ServerMetadata,
        },
        initialize::{Confirmed, Ready},
        query::{ConfirmedPrefix, Query, QueryError},
        shared::{AccessError, Connection, OwnedCommand, OwnedLease},
    },
    transport::{
        asynchronous::AsyncBlockingGate,
        channel::Channel,
        deadline::{Direction, IoBudget, TimeoutKind},
        socket::Transport,
        tls::{self, CaMode, Mode, Version},
    },
};
use std::{
    num::NonZeroUsize,
    pin::Pin,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, AtomicUsize, Ordering::SeqCst},
    },
    task::Poll,
    time::Duration,
};

const LIMIT: usize = 16 * 1024 * 1024;

pub(super) enum Failure {
    Query(QueryError),
    Connect(ConnectError),
    Access(AccessError),
    Memory,
    Unavailable,
}
impl Failure {
    pub(super) fn python(self, py: Python<'_>) -> PyErr {
        match self {
            Self::Query(e) => errors::query(py, e),
            Self::Connect(e) => errors::establish(py, e),
            Self::Access(e) => errors::access(py, e),
            Self::Memory => errors::memory_error(py),
            Self::Unavailable => super::invalid(py),
        }
    }
}
impl From<QueryError> for Failure {
    fn from(error: QueryError) -> Self {
        Self::Query(error)
    }
}
impl From<WireError> for Failure {
    fn from(error: WireError) -> Self {
        Self::Query(error.into())
    }
}
pub(super) type Outcome = Result<(usize, Option<Stream>), Failure>;
type Parked = Pin<Box<dyn Future<Output = Outcome> + Send>>;

pub(super) struct Stream {
    connection: Arc<Connection>,
    owner: Arc<OwnedCommand>,
    query: Query,
    budget: IoBudget,
}
#[derive(Default)]
struct Socket {
    connection: Option<Arc<Connection>>,
    detached: bool,
    stream: Option<Stream>,
    closed: bool,
    capabilities: CapabilityFlags,
    secure: bool,
}

#[derive(Default)]
pub(super) struct Peer {
    socket: Mutex<Socket>,
    prefix: Mutex<ConfirmedPrefix>,
    settlements: AtomicUsize,
    reusable: AtomicBool,
    parked: Mutex<Option<Parked>>,
    // An optional one-slot handoff probe. A single settlement transfers
    // authority to the queued waiter, independently of the task destructor.
    queue: Mutex<(usize, usize)>,
}
pub(super) type Snapshot = (bool, bool, bool, usize, bool, usize, usize, bool);
impl Peer {
    pub(super) fn install(&self, stream: Stream) -> Result<(), Failure> {
        let mut socket = lock(&self.socket);
        if socket.closed
            || socket.stream.is_some()
            || stream.connection.is_closed()
            || !socket
                .connection
                .as_ref()
                .is_some_and(|conn| Arc::ptr_eq(conn, &stream.connection))
        {
            return Err(Failure::Unavailable);
        }
        socket.stream = Some(stream);
        Ok(())
    }
    pub(super) fn snapshot(&self) -> Snapshot {
        let socket = lock(&self.socket);
        let prefix = lock(&self.prefix);
        (
            socket
                .connection
                .as_ref()
                .is_some_and(|conn| !conn.is_closed()),
            socket.detached,
            socket.stream.is_some(),
            self.settlements.load(SeqCst),
            self.reusable.load(SeqCst),
            prefix.commands,
            prefix.source_rows,
            lock(&self.parked).is_some(),
        )
    }
    pub(super) fn queue_slot(&self) {
        *lock(&self.queue) = (1, 0);
    }
    pub(super) fn pool_state(&self) -> (usize, usize) {
        *lock(&self.queue)
    }
    pub(super) fn reset_prefix(&self) {
        *lock(&self.prefix) = ConfirmedPrefix::default();
    }
    pub(super) fn release_cut(&self) {
        let old = lock(&self.parked).take();
        drop(old);
    }
    pub(super) fn close(&self) {
        let old = {
            let mut socket = lock(&self.socket);
            socket.closed = true;
            (socket.connection.take(), socket.stream.take())
        };
        if let Some(conn) = old.0 {
            conn.retire();
        }
        self.release_cut();
    }
}
impl async_rt::ForkTransport for Peer {
    #[cfg(unix)]
    fn retire_in_child(&self) {
        // Peer::close only retires local ownership, including a paused stream.
        self.close();
    }

    #[cfg(unix)]
    fn detach_to_std(&self) -> bool {
        let mut socket = lock(&self.socket);
        if socket.detached {
            return true;
        }
        let Some(conn) = &socket.connection else {
            return !socket.closed;
        };
        if conn.detach_to_std().is_err() {
            conn.retire();
            return false;
        }
        socket.detached = true;
        true
    }
}

pub(super) struct Work {
    ticket: Option<sqlaero_core::session::shared::OperationSettlement>,
    delay: Option<Duration>,
    dial: Option<(u16, bool)>,
    request: Option<Request>,
    budget: IoBudget,
    stream: bool,
    cut: usize,
}
impl Work {
    pub(super) fn prepare(
        &mut self,
        py: Python<'_>,
        peer: &Arc<Peer>,
        settling: Arc<AtomicBool>,
    ) -> PyResult<()> {
        if self.delay.is_some() || self.dial.is_some() {
            return Ok(());
        }
        let counter = Arc::downgrade(peer);

        self.ticket = Some(crate::py_util::boxed(py, move |restored| {
            if let Some(peer) = counter.upgrade() {
                let mut queue = lock(&peer.queue);
                if queue.0 == 1 {
                    queue.0 = 0;
                    queue.1 += 1;
                }
                peer.reusable.store(restored, SeqCst);
                peer.settlements.fetch_add(1, SeqCst);
            }
            settling.store(false, SeqCst);
        })?);
        Ok(())
    }

    pub(super) fn slow(milliseconds: u16) -> Self {
        Self {
            delay: Some(Duration::from_millis(u64::from(milliseconds))),
            ..Self::resume(0)
        }
    }
    pub(super) fn connect(port: u16, tls: bool, timeout: Duration) -> Self {
        Self {
            ticket: None,
            delay: None,
            dial: Some((port, tls)),
            request: None,
            budget: IoBudget::new(TimeoutKind::Connect, Some(timeout), None, None),
            stream: false,
            cut: 0,
        }
    }
    pub(super) fn request(request: Request, budget: IoBudget, stream: bool, cut: usize) -> Self {
        Self {
            ticket: None,
            delay: None,
            dial: None,
            request: Some(request),
            budget,
            stream,
            cut,
        }
    }
    pub(super) fn resume(cut: usize) -> Self {
        Self {
            ticket: None,
            delay: None,
            dial: None,
            request: None,
            budget: IoBudget::new(TimeoutKind::Operation, None, None, None),
            stream: true,
            cut,
        }
    }
    pub(super) fn check(&self, py: Python<'_>) -> PyResult<()> {
        self.budget.check().map_err(|e| errors::timeout(py, e))
    }
}

async fn dial(
    peer: Weak<Peer>,
    cancel: Arc<sqlaero_core::transport::asynchronous::CancelGate>,
    port: u16,
    secure: bool,
    mut budget: IoBudget,
    gate: &AsyncBlockingGate,
) -> Outcome {
    let transport = if secure {
        let policy = tls::TlsPolicy::new(
            Some(Mode::Required),
            Version::Tls13,
            None,
            CaMode::Replace,
            None,
            None,
            None,
        )
        .map_err(|_| Failure::Unavailable)?;
        let config = gate
            .resolve_tls(Arc::new(policy), false, &mut budget, &cancel)
            .await
            .map_err(|_| Failure::Unavailable)?
            .map_err(|_| Failure::Unavailable)?
            .ok_or(Failure::Unavailable)?;
        let params = ConnectParams {
            endpoint: Endpoint::Tcp {
                host: "127.0.0.1".into(),
                port,
                keepalive: None,
            },
            user: "probe".into(),
            password: Default::default(),
            database: None,
            compression: Default::default(),
            multi_statements: false,
            local_infile: false,
            server_public_key: None,
            tls: Some(ConnectTls {
                minimum: Version::Tls13,
                maximum: None,
                config,
                name: "localhost".try_into().map_err(|_| Failure::Unavailable)?,
            }),
            connect_timeout: None,
            read_timeout: None,
            write_timeout: None,
            max_send: LIMIT,
            max_receive: LIMIT,
        };
        Establish::new_async(params, budget, gate, &cancel)
            .await
            .map_err(Failure::Connect)?
            .advance_async(gate, &cancel)
            .await
            .map_err(Failure::Connect)?
    } else {
        let socket = Transport::tcp_async(([127, 0, 0, 1], port).into(), None)
            .await
            .map_err(|_| Failure::Unavailable)?;
        socket
            .wait_async(Direction::Write, &mut budget)
            .await
            .map_err(|_| Failure::Unavailable)?;
        Authenticated {
            channel: Channel::new(socket, false),
            capabilities: CapabilityFlags::CLIENT_PROTOCOL_41,
            metadata: ServerMetadata {
                version: "8.4.0".into(),
                version_tuple: (8, 4, 0),
                connection_id: 1,
                status: StatusFlags::empty(),
                auth_path: AuthPath::Fast,
            },
            budget,
            max_send: LIMIT,
            max_receive: LIMIT,
        }
    };
    let capabilities = transport.capabilities;
    let connection = Connection::new(Ready {
        transport,
        cache: Default::default(),
        delivery: None,
        confirmed: Confirmed {
            status: StatusFlags::empty(),
            database: None,
            time_zone: "+00:00".into(),
            sql_mode: String::new(),
            encoding: charset::resolve(None, None).map_err(|_| Failure::Unavailable)?,
            server_timeouts: [1; 4],
            server_packet_limit: LIMIT,
        },
    });
    let peer = peer.upgrade().ok_or(Failure::Unavailable)?;
    let mut socket = lock(&peer.socket);
    if socket.closed || socket.connection.is_some() {
        return Err(Failure::Unavailable);
    }
    socket.secure = secure;
    socket.capabilities = capabilities;
    socket.connection = Some(Arc::new(connection));
    Ok((0, None))
}

/// A registration target for the explicit TLS pre-flush cut only. The
/// current-thread driver is never run and creates no workers. This reproduces
/// the core test's fresh registration without racing another reactor thread.
/// All query polling and timers still belong to the process executor.
struct ColdRegistration(Option<tokio::runtime::Runtime>);

impl ColdRegistration {
    fn attach(connection: &Connection) -> Result<Self, Failure> {
        let reactor = Self(Some(
            tokio::runtime::Builder::new_current_thread()
                .enable_io()
                .build()
                .map_err(|_| Failure::Unavailable)?,
        ));
        connection
            .detach_to_std()
            .map_err(|_| Failure::Unavailable)?;
        {
            let _entered = reactor.0.as_ref().ok_or(Failure::Unavailable)?.enter();
            connection
                .reattach_tokio()
                .map_err(|_| Failure::Unavailable)?;
        }
        Ok(reactor)
    }
}

impl Drop for ColdRegistration {
    fn drop(&mut self) {
        if let Some(reactor) = self.0.take() {
            reactor.shutdown_background();
        }
    }
}

pub(super) async fn drive(weak: &Weak<Shared>, mut work: Work) -> Outcome {
    let gate = async_rt::current_blocking_gate().ok_or(Failure::Unavailable)?;
    if let Some(delay) = work.delay {
        tokio::task::spawn_blocking(move || std::thread::sleep(delay))
            .await
            .map_err(|_| Failure::Unavailable)?;
        return Ok((0, None));
    }
    let shared = weak.upgrade().ok_or(Failure::Unavailable)?;
    if let Some((port, secure)) = work.dial {
        let peer = Arc::downgrade(&shared.peer);
        let cancel = shared.cancel.clone();
        drop(shared);
        return dial(peer, cancel, port, secure, work.budget, &gate).await;
    }
    let peer = Arc::downgrade(&shared.peer);
    let ticket = work.ticket.take();
    let (connection, lease, stream, _registration) = {
        let mut state = lock(&shared.state);
        if state.phase != Phase::Running {
            return Err(Failure::Unavailable);
        }
        let mut socket = lock(&shared.peer.socket);
        let connection = socket
            .connection
            .clone()
            .ok_or(Failure::Access(AccessError::Closed))?;
        if socket.detached {
            connection
                .reattach_tokio()
                .map_err(|_| Failure::Access(AccessError::Closed))?;
            socket.detached = false;
        }
        let registration = if socket.secure && work.cut == 2 && work.request.is_some() {
            Some(ColdRegistration::attach(&connection)?)
        } else {
            None
        };
        let (lease, stream) = if work.request.is_some() {
            (connection.try_owned(ticket).map_err(Failure::Access)?, None)
        } else {
            let stream = socket.stream.as_ref().ok_or(Failure::Unavailable)?;
            let lease = stream.owner.resume_owned(ticket).map_err(Failure::Access)?;
            (lease, socket.stream.take())
        };
        shared.settling.store(true, SeqCst);
        state.slot = Some(lease.slot());
        (connection, lease, stream, registration)
    };
    drop(shared);
    let cut = work.cut;
    let exchange = exchange(peer.clone(), connection, lease, stream, work, gate);
    if cut == 0 {
        return exchange.await;
    }
    // Freeze the actual native future at a poll boundary. Cancellation settles
    // the slot immediately even while the peer keeps this destructor delayed.
    let mut future: Parked =
        Box::into_pin(crate::py_util::try_boxed(exchange).map_err(|()| Failure::Memory)?);
    for _ in 0..cut {
        let poll = std::future::poll_fn(|cx| Poll::Ready(future.as_mut().poll(cx))).await;
        if let Poll::Ready(result) = poll {
            return result;
        }
    }
    if let Some(peer) = peer.upgrade() {
        *lock(&peer.parked) = Some(future);
    }
    std::future::pending().await
}

async fn exchange(
    peer: Weak<Peer>,
    connection: Arc<Connection>,
    mut lease: OwnedLease,
    stream: Option<Stream>,
    work: Work,
    gate: Arc<AsyncBlockingGate>,
) -> Outcome {
    let (mut query, mut budget, range) = if let Some(mut request) = work.request {
        let mut budget = work.budget;
        let capabilities = lock(&peer.upgrade().ok_or(Failure::Unavailable)?.socket).capabilities;
        if let Some(template) = request.prepared {
            let mut sql = Vec::new();
            sqlaero_core::bind::writer::append(&mut sql, &template.request, LIMIT)?;
            let mut prepare = Prepare::new(
                sql,
                capabilities,
                LIMIT,
                LIMIT,
                LIMIT,
                connection.result_pool.clone(),
            )?;
            let statement = lease.prepare_async(&mut prepare, &mut budget).await?;
            if statement.parameters != template.parameters {
                return Err(WireError::Malformed("prepared parameter count changed").into());
            }
            request
                .bytes
                .get_mut(1..5)
                .ok_or(WireError::Malformed("short execute"))?
                .copy_from_slice(&statement.id.to_le_bytes());
            if !connection.defer_statement(statement.id) {
                connection.retire();
                return Err(Failure::Unavailable);
            }
        }
        let query = Query::new(request.bytes, capabilities, LIMIT, LIMIT, LIMIT)?;
        let query = if work.stream {
            query.with_streaming()?
        } else {
            query
        };
        (query, budget, request.source_rows)
    } else {
        let stream = stream.ok_or(Failure::Unavailable)?;
        (stream.query, stream.budget, 0..0)
    };
    let count = if work.stream {
        match lease
            .stream_async(&mut query, &mut budget, &gate, NonZeroUsize::MIN)
            .await?
        {
            StreamEvent::Header(_) => 0,
            StreamEvent::Rows(batch) => batch.row_count,
            StreamEvent::End { tail, .. } => tail.map_or(0, |batch| batch.row_count),
        }
    } else {
        let response = lease
            .query_async(&mut query, &mut budget, &gate, &[])
            .await?;
        let peer = peer.upgrade().ok_or(Failure::Unavailable)?;
        let mut prefix = lock(&peer.prefix);
        prefix.record(range, &response)?;
        prefix.source_rows
    };
    // Until delivery, dropping the active OwnedCommand retires only its own
    // connection, including when completion loses the race with revocation.
    let pending = lease.finish()?.map(|owner| Stream {
        connection,
        owner,
        query,
        budget,
    });
    Ok((count, pending))
}
