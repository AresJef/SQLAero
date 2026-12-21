//! Cancellation and bounded blocking work shared by asynchronous drivers.
use super::deadline::{Direction, IoBudget};
use super::socket::TransportError;
use std::sync::{
    Arc,
    atomic::{AtomicU8, Ordering},
};
use std::{io, time::Instant};
use tokio::sync::{Notify, Semaphore};

const LIVE: u8 = 0;
const CANCELLED: u8 = 1;
const COMPLETED: u8 = 2;

/// One-way cancellation with wakeup for pending network and blocking work.
#[derive(Default)]
pub struct CancelGate {
    state: AtomicU8,
    wake: Notify,
}
impl CancelGate {
    /// Seal this operation permanently and wake every registered waiter.
    pub fn cancel(&self) {
        if self.seal() {
            self.wake_waiters()
        }
    }

    pub(crate) fn seal(&self) -> bool {
        self.state
            .compare_exchange(LIVE, CANCELLED, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    pub(crate) fn complete(&self) -> bool {
        self.state
            .compare_exchange(LIVE, COMPLETED, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    pub(crate) fn wake_waiters(&self) {
        self.wake.notify_waiters();
    }
    /// Whether cancellation has won.
    #[must_use]
    pub fn cancelled(&self) -> bool {
        self.state.load(Ordering::Acquire) == CANCELLED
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

    /// Resolve trust and signing material off the reactor.
    /// # Errors
    /// Retains both scheduling and TLS policy failures.
    pub async fn resolve_tls(
        &self,
        policy: Arc<super::tls::TlsPolicy>,
        unix: bool,
        budget: &mut IoBudget,
        cancel: &CancelGate,
    ) -> Result<Result<Option<Arc<rustls::ClientConfig>>, super::tls::ConfigError>, TransportError>
    {
        self.run(false, budget, cancel, move || {
            policy.resolve_client_config(unix)
        })
        .await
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
