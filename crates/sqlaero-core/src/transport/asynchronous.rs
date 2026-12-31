//! Cancellation and bounded blocking work shared by asynchronous drivers.
use super::channel::{Channel, ChannelError};
use super::deadline::{Direction, IoBudget};
use super::socket::{Transport, TransportError};
use std::sync::{
    Arc, Mutex, TryLockError,
    atomic::{AtomicU8, Ordering},
};
use std::{io, time::Instant};
use tokio::sync::{Notify, Semaphore};

impl Channel {
    /// Detach the descriptor while retaining framing, TLS and read-ahead state.
    /// # Errors
    /// Reports mode and deregistration failures.
    pub fn detach_to_std(&mut self) -> Result<(), ChannelError> {
        self.transport.detach_to_std()?;
        self.trim_idle_compression();
        Ok(())
    }
    /// Reattach to the current I/O runtime without reconnecting.
    /// # Errors
    /// A registration error permanently invalidates this transport.
    pub fn reattach_tokio(&mut self) -> Result<(), ChannelError> {
        Ok(self.transport.reattach_tokio()?)
    }
}

const LIVE: u8 = 0;
const CANCELLED: u8 = 1;
const COMPLETED: u8 = 2;

type Settlement = Box<dyn FnOnce(bool) + Send>;

type Dial = std::pin::Pin<Box<dyn Future<Output = Result<Transport, TransportError>> + Send>>;

#[derive(Default)]
enum Slot {
    #[default]
    Idle,
    Dialing(Dial),
    Active,
    Parked(Transport),
    Retired,
}

#[derive(Default)]
struct Exchange {
    state: AtomicU8,
    ticketed: bool,
    slot: Mutex<Slot>,
    settlement: Mutex<Option<Settlement>>,
}

impl Exchange {
    fn settle(&self, success: bool) {
        let ticket = self.settlement.lock().ok().and_then(|mut slot| slot.take());
        if let Some(ticket) = ticket {
            ticket(success);
        }
    }

    // Only the driver can relinquish an active short step. All other states
    // own their descriptor here, including an in-progress Tokio connect.
    fn retire(&self, driver: bool) {
        let mut guard = match self.slot.try_lock() {
            Ok(guard) => guard,
            Err(TryLockError::WouldBlock) if !driver => return,
            Err(TryLockError::WouldBlock) => match self.slot.lock() {
                Ok(guard) => guard,
                Err(error) => error.into_inner(),
            },
            Err(TryLockError::Poisoned(error)) => error.into_inner(),
        };
        if matches!(*guard, Slot::Retired) || (!driver && matches!(*guard, Slot::Active)) {
            return;
        }
        let previous = std::mem::replace(&mut *guard, Slot::Retired);
        drop(guard);
        drop(previous);
        if self.ticketed {
            self.settle(false);
        } else if driver {
            self.release_slot();
        }
    }

    // Only the slot is reusable. Cancellation remains sticky across exchanges.
    fn release_slot(&self) {
        if let Ok(mut slot) = self.slot.lock() {
            *slot = if self.state.load(Ordering::Acquire) == CANCELLED {
                Slot::Retired
            } else {
                Slot::Idle
            };
        }
        // A concurrent seal may have missed the lock above.
        if self.state.load(Ordering::Acquire) == CANCELLED {
            self.retire(false);
        }
    }
}

// A dialed job may outlive the future that created it. Keep its descriptor
// reachable by cancellation until the next driver takes ownership.
pub(crate) struct Parked(Option<Arc<Exchange>>);

impl Parked {
    pub(crate) fn poll_ready(
        &self,
        cx: &mut std::task::Context<'_>,
        dir: Direction,
        cancel: &CancelGate,
    ) -> std::task::Poll<io::Result<()>> {
        let guard = cancel
            .exchange
            .slot
            .lock()
            .map_err(|_| io::Error::other("invalid parked transport"))?;
        let Slot::Parked(socket) = &*guard else {
            return std::task::Poll::Ready(Err(io::ErrorKind::Interrupted.into()));
        };
        let result = socket.poll_ready(cx, dir);
        drop(guard);
        if cancel.cancelled() {
            cancel.exchange.retire(false);
            return std::task::Poll::Ready(Err(io::ErrorKind::Interrupted.into()));
        }
        result
    }

    pub(crate) fn reclaim(mut self, cancel: &CancelGate) -> Result<Transport, TransportError> {
        if !self
            .0
            .as_ref()
            .is_some_and(|owner| Arc::ptr_eq(owner, &cancel.exchange))
        {
            return Err(io::Error::other("wrong cancellation gate").into());
        }
        let mut guard = cancel
            .exchange
            .slot
            .lock()
            .map_err(|_| io::Error::other("invalid parked transport"))?;
        if !matches!(*guard, Slot::Parked(_)) {
            return Err(io::Error::from(io::ErrorKind::Interrupted).into());
        }
        let previous = std::mem::replace(&mut *guard, Slot::Active);
        drop(guard);
        cancel.check()?;
        self.0 = None;
        match previous {
            Slot::Parked(socket) => Ok(socket),
            _ => Err(io::Error::other("missing parked transport").into()),
        }
    }
}

impl Drop for Parked {
    fn drop(&mut self) {
        if let Some(owner) = &self.0 {
            owner.retire(true);
        }
    }
}

pub(crate) struct ExchangeGuard<'a> {
    gate: &'a CancelGate,
    armed: bool,
}

impl ExchangeGuard<'_> {
    pub(crate) fn handoff(mut self) {
        self.armed = false;
    }

    pub(crate) fn finish(&mut self) -> Result<(), TransportError> {
        if !self.gate.exchange.ticketed {
            self.armed = false;
            self.gate.exchange.release_slot();
            return self.gate.check();
        }
        if !self.gate.complete() {
            return Err(io::Error::from(io::ErrorKind::Interrupted).into());
        }
        self.armed = false;
        if let Ok(mut slot) = self.gate.exchange.slot.lock() {
            *slot = Slot::Retired;
        }
        self.gate.exchange.settle(true);
        Ok(())
    }
}

impl Drop for ExchangeGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.gate.exchange.retire(true);
        }
    }
}

/// One-way cancellation with wakeup for pending network and blocking work.
/// A default gate supports sequential exchanges until cancelled. A gate
/// created with [`Self::with_settlement`] belongs to one exchange only.
#[derive(Default)]
pub struct CancelGate {
    wake: Notify,
    exchange: Arc<Exchange>,
}
impl CancelGate {
    /// Seal this operation permanently and wake every registered waiter.
    pub fn cancel(&self) {
        if self.seal() {
            self.exchange.retire(false);
            self.wake_waiters()
        }
    }

    /// Attach a single pool settlement ticket to this physical exchange.
    /// The callback receives true only after successful protocol delivery.
    /// Use one gate per physical exchange, from preparation through delivery.
    pub fn with_settlement(ticket: impl FnOnce(bool) + Send + 'static) -> Self {
        Self {
            exchange: Arc::new(Exchange {
                ticketed: true,
                settlement: Mutex::new(Some(Box::new(ticket))),
                ..Exchange::default()
            }),
            ..Self::default()
        }
    }

    pub(crate) fn guard(&self) -> ExchangeGuard<'_> {
        ExchangeGuard {
            gate: self,
            armed: true,
        }
    }

    pub(crate) async fn dial(
        &self,
        budget: &mut IoBudget,
        work: impl Future<Output = Result<Transport, TransportError>> + Send + 'static,
    ) -> Result<Result<Transport, TransportError>, TransportError> {
        {
            let mut slot = self
                .exchange
                .slot
                .lock()
                .map_err(|_| io::Error::other("invalid dial"))?;
            self.check()?;
            if !matches!(*slot, Slot::Idle) {
                return Err(io::Error::other("cancellation gate already in use").into());
            }
            *slot = Slot::Dialing(Box::pin(work));
        }
        let poll = std::future::poll_fn(|cx| {
            let mut slot = self
                .exchange
                .slot
                .lock()
                .map_err(|_| io::Error::other("invalid dial"))?;
            let Slot::Dialing(work) = &mut *slot else {
                return std::task::Poll::Ready(Err(
                    io::Error::from(io::ErrorKind::Interrupted).into()
                ));
            };
            let result = work.as_mut().poll(cx);
            let previous = match &result {
                std::task::Poll::Ready(Ok(_)) => std::mem::replace(&mut *slot, Slot::Active),
                std::task::Poll::Ready(Err(_)) => std::mem::take(&mut *slot),
                std::task::Poll::Pending => Slot::Idle,
            };
            drop(slot);
            drop(previous);
            if self.cancelled() {
                self.exchange.retire(false);
            }
            result
        });
        self.wait(budget, Some(Direction::Write), poll).await
    }

    pub(crate) fn park(&self, transport: &mut Transport) -> Result<Parked, TransportError> {
        let socket = transport.take_async();
        let mut guard = self
            .exchange
            .slot
            .lock()
            .map_err(|_| io::Error::other("invalid parked transport"))?;
        // Publish before checking the seal. A cancelling thread that failed
        // try_lock relies on this side to close and settle after unlocking.
        if !matches!(*guard, Slot::Idle | Slot::Active) {
            self.check()?;
            return Err(io::Error::other("cancellation gate already in use").into());
        }
        *guard = Slot::Parked(socket);
        drop(guard);
        let parked = Parked(Some(self.exchange.clone()));
        self.check()?;
        Ok(parked)
    }

    pub(crate) fn seal(&self) -> bool {
        self.exchange
            .state
            .compare_exchange(LIVE, CANCELLED, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    pub(crate) fn complete(&self) -> bool {
        self.exchange
            .state
            .compare_exchange(LIVE, COMPLETED, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    pub(crate) fn wake_waiters(&self) {
        self.wake.notify_waiters();
    }
    /// Whether cancellation has won.
    #[must_use]
    pub fn cancelled(&self) -> bool {
        self.exchange.state.load(Ordering::Acquire) == CANCELLED
    }

    pub(crate) fn check(&self) -> Result<(), TransportError> {
        if self.cancelled() {
            Err(io::Error::from(io::ErrorKind::Interrupted).into())
        } else {
            Ok(())
        }
    }

    pub(crate) async fn wait<T>(
        &self,
        budget: &mut IoBudget,
        dir: Option<Direction>,
        work: impl Future<Output = T>,
    ) -> Result<T, TransportError> {
        let duration = match dir {
            Some(d) => budget.async_wait_duration(d)?,
            None => budget.total_remaining(Instant::now())?,
        };
        let mut wake = std::pin::pin!(self.wake.notified());
        let mut work = std::pin::pin!(work);
        let guarded = std::future::poll_fn(|cx| {
            let _ = wake.as_mut().poll(cx);
            self.check()?;
            work.as_mut().poll(cx).map(Ok::<_, TransportError>)
        });
        let result = match duration {
            None => Some(guarded.await),
            Some(d) => tokio::time::timeout(d, guarded).await.ok(),
        };
        self.check()?;
        match dir {
            Some(d) => budget.check_io(d)?,
            None => budget.check()?,
        }
        result.ok_or_else(|| TransportError::Io(io::ErrorKind::TimedOut.into()))?
    }
}

/// File work takes its own permit first so it cannot exhaust DNS/TLS capacity.
pub struct AsyncBlockingGate {
    total: Arc<Semaphore>,
    files: Arc<Semaphore>,
}
impl AsyncBlockingGate {
    /// Construct a runtime-wide gate with 16 to 32 slots, including eight file slots.
    #[must_use]
    pub fn new(total: usize) -> Self {
        Self {
            total: Arc::new(Semaphore::new(total.clamp(16, 32))),
            files: Arc::new(Semaphore::new(8)),
        }
    }
    #[cfg(test)]
    pub(crate) fn file_in_flight(&self) -> bool {
        self.files.available_permits() < 8
    }

    pub(crate) async fn run<T: Send + 'static>(
        &self,
        file: bool,
        budget: &mut IoBudget,
        cancel: &CancelGate,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, TransportError> {
        let acquire = |slots: &Arc<Semaphore>| Arc::clone(slots).acquire_owned();
        let file_slot = if file {
            Some(
                cancel
                    .wait(budget, None, acquire(&self.files))
                    .await?
                    .map_err(io::Error::other)?,
            )
        } else {
            None
        };
        let slot = cancel
            .wait(budget, None, acquire(&self.total))
            .await?
            .map_err(io::Error::other)?;
        cancel.check()?;
        let task = tokio::task::spawn_blocking(move || {
            let _permits = (slot, file_slot);
            work()
        });
        Ok(cancel
            .wait(budget, None, task)
            .await?
            .map_err(io::Error::other)?)
    }

    /// Run a blocking probe with the same capacity and cancellation as DNS.
    /// # Errors
    /// Returns transport errors on timeout, cancellation or scheduling failure.
    #[doc(hidden)]
    pub async fn run_probe<T: Send + 'static>(
        &self,
        budget: &mut IoBudget,
        cancel: &CancelGate,
        work: impl FnOnce() -> T + Send + 'static,
    ) -> Result<T, TransportError> {
        self.run(false, budget, cancel, work).await
    }

    /// Resolve trust and signing material off the reactor.
    /// # Errors
    /// Retains both scheduling and TLS policy failures.
    pub fn resolve_tls(
        &self,
        policy: Arc<super::tls::TlsPolicy>,
        unix: bool,
        budget: &mut IoBudget,
        cancel: &CancelGate,
    ) -> impl Future<
        Output = Result<
            Result<Option<Arc<rustls::ClientConfig>>, super::tls::ConfigError>,
            TransportError,
        >,
    > + Send {
        let guard = cancel.guard();
        async move {
            let result = self
                .run(false, budget, cancel, move || {
                    policy.resolve_client_config(unix)
                })
                .await?;
            if result.is_ok() {
                guard.handoff();
            }
            Ok(result)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transport::deadline::TimeoutKind;
    use std::time::Duration;
    fn budget() -> IoBudget {
        IoBudget::new(
            TimeoutKind::Operation,
            Some(Duration::from_secs(5)),
            None,
            None,
        )
    }
    #[test]
    fn async_file_backlog_leaves_dns_and_tls_capacity() {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let gate = Arc::new(AsyncBlockingGate::new(16));
                let (started, mut ready) = tokio::sync::mpsc::unbounded_channel();
                let mut releases = Vec::new();
                let mut jobs = Vec::new();
                for _ in 0..24 {
                    let (release, wait) = std::sync::mpsc::channel();
                    releases.push(release);
                    let gate = gate.clone();
                    let started = started.clone();
                    jobs.push(tokio::spawn(async move {
                        gate.run(true, &mut budget(), &CancelGate::default(), move || {
                            started.send(()).unwrap();
                            wait.recv_timeout(Duration::from_secs(5)).unwrap();
                        })
                        .await
                        .unwrap();
                    }));
                }
                for _ in 0..8 {
                    ready.recv().await.unwrap()
                }
                assert_eq!(gate.files.available_permits(), 0);
                assert_eq!(gate.total.available_permits(), 8);
                let reactor = std::thread::current().id();
                let dns = gate
                    .run(false, &mut budget(), &CancelGate::default(), || {
                        use std::net::ToSocketAddrs;
                        assert!(
                            ("127.0.0.1", 3306)
                                .to_socket_addrs()
                                .unwrap()
                                .next()
                                .is_some()
                        );
                        std::thread::current().id()
                    })
                    .await
                    .unwrap();
                assert_ne!(reactor, dns);
                let cancel = CancelGate::default();
                let mut deadline = budget();
                let mut waiting = std::pin::pin!(gate.run(true, &mut deadline, &cancel, || ()));
                assert!(
                    waiting
                        .as_mut()
                        .poll(&mut std::task::Context::from_waker(std::task::Waker::noop()))
                        .is_pending()
                );
                cancel.cancel();
                assert!(waiting.await.is_err());
                for release in releases {
                    release.send(()).unwrap()
                }
                for job in jobs {
                    job.await.unwrap()
                }
                assert_eq!(gate.total.available_permits(), 16);
            });
    }
}
