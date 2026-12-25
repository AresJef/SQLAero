#![deny(unsafe_code)]
//! Private wheel probes for the executor lifecycle, independent of MySQL.

use super::*;
use sqlaero_core::transport::{
    deadline::{Direction, IoBudget, TimeoutKind},
    socket::Transport,
};
use std::io::{Read, Write};
use std::sync::Condvar;

pub(super) fn run<T: Send + 'static>(
    py: Python<'_>,
    task: impl Future<Output = T> + Send + 'static,
) -> PyResult<T> {
    let rt = ensure_runtime(py)?;
    // macOS may back a timed channel receive with a libdispatch semaphore
    // inherited across fork. A fresh condition variable belongs to this call.
    let result = Arc::new((Mutex::new(None), Condvar::new()));
    let sender = result.clone();
    let failure = result.clone();
    rt.spawn(
        ownership(None),
        task,
        move |value| {
            *lock(&sender.0) = Some(Ok(value));
            sender.1.notify_one();
        },
        move || {
            *lock(&failure.0) = Some(Err(()));
            failure.1.notify_one();
        },
    )?;
    py.detach(move || {
        let (mut value, _) = result
            .1
            .wait_timeout_while(lock(&result.0), TIMEOUT, |slot| slot.is_none())
            .unwrap_or_else(PoisonError::into_inner);
        value.take()
    })
    .ok_or_else(unavailable)?
    .map_err(|()| internal(py))
}

#[pyfunction]
pub(crate) fn _async_start(py: Python<'_>) -> PyResult<usize> {
    run(py, async {
        current_blocking_gate().ok_or_else(unavailable)
    })??;
    if origin_pid() != Some(id()) {
        return Err(unavailable());
    }
    Ok(parallelism())
}

struct Socket {
    transport: Option<Transport>,
    detached: bool,
}

impl ForkTransport for Mutex<Socket> {
    #[cfg(unix)]
    fn detach_to_std(&self) -> bool {
        let mut socket = lock(self);
        if socket.detached {
            return true;
        }
        if let Some(stream) = &mut socket.transport
            && stream.detach_to_std().is_ok()
        {
            socket.detached = true;
            return true;
        }
        socket.transport = None;
        false
    }

    #[cfg(unix)]
    fn retire_in_child(&self) {
        let transport = lock(self).transport.take();
        drop(transport);
    }
}

#[pyclass(frozen, module = "sqlaero._sqlaero")]
pub(crate) struct Loopback(Arc<Mutex<Socket>>);

#[pyfunction]
pub(crate) fn _async_loopback(py: Python<'_>, port: u16, broken: bool) -> PyResult<Loopback> {
    let mut stream = run(
        py,
        Transport::tcp_async(([127, 0, 0, 1], port).into(), None),
    )?
    .map_err(|_| unavailable())?;
    // A second deregistration exercises a real core mode error during before_fork.
    if broken {
        stream.detach_to_std().map_err(|_| unavailable())?;
    }
    let owner = Arc::new(Mutex::new(Socket {
        transport: Some(stream),
        detached: false,
    }));
    register_transport(py, Arc::downgrade(&owner) as Weak<dyn ForkTransport>)?;
    Ok(Loopback(owner))
}

#[pymethods]
impl Loopback {
    fn state(&self) -> (bool, bool) {
        let socket = lock(&self.0);
        (socket.transport.is_some(), socket.detached)
    }

    fn exchange(&self, py: Python<'_>) -> PyResult<u8> {
        enum ExchangeError {
            Unavailable,
            Io(std::io::Error),
        }
        let owner = self.0.clone();
        run(py, async move {
            let mut stream = {
                let mut socket = lock(&owner);
                let mut stream = socket.transport.take().ok_or(ExchangeError::Unavailable)?;
                if socket.detached {
                    stream
                        .reattach_tokio()
                        .map_err(|_| ExchangeError::Unavailable)?;
                    socket.detached = false;
                }
                stream
            };
            let mut budget = IoBudget::new(TimeoutKind::Operation, Some(TIMEOUT), None, None);
            let mut byte = [0];
            stream
                .wait_async(Direction::Read, &mut budget)
                .await
                .map_err(|_| ExchangeError::Unavailable)?;
            stream
                .io(&mut budget)
                .read_exact(&mut byte)
                .map_err(ExchangeError::Io)?;
            stream
                .wait_async(Direction::Write, &mut budget)
                .await
                .map_err(|_| ExchangeError::Unavailable)?;
            stream
                .io(&mut budget)
                .write_all(&byte)
                .map_err(ExchangeError::Io)?;
            lock(&owner).transport = Some(stream);
            Ok(byte[0])
        })?
        .map_err(|error| match error {
            ExchangeError::Unavailable => unavailable(),
            ExchangeError::Io(error) => error.into(),
        })
    }
}

#[pyfunction]
pub(crate) fn _async_exit_test(py: Python<'_>) -> PyResult<bool> {
    static REVOKED: AtomicBool = AtomicBool::new(false);
    let rt = ensure_runtime(py)?;
    register_exit_hook(py, || REVOKED.store(true, SeqCst))?;
    let guard = try_enter_notify().ok_or_else(unavailable)?;
    let attached = Arc::new(AtomicBool::new(false));
    let completed = attached.clone();
    std::thread::Builder::new().spawn(move || {
        let start = Instant::now();
        while !REVOKED.load(SeqCst) && start.elapsed() < TIMEOUT {
            std::thread::yield_now();
        }
        Python::try_attach(|_| completed.store(true, SeqCst));
        drop(guard);
    })?;
    shutdown(py);
    shutdown(py);
    Ok(attached.load(SeqCst)
        && REVOKED.load(SeqCst)
        && NOTIFYING.load(SeqCst) == 0
        && try_enter_notify().is_none()
        && rt.spawn(ownership(None), async {}, |()| {}, || {}).is_err()
        && ensure_runtime(py).is_err())
}
