#![deny(unsafe_code)]

use super::*;
use std::task::Context;

struct Inject {
    poll_fault: bool,
    drop_fault: bool,
    ready: bool,
}

impl Future for Inject {
    type Output = ();
    fn poll(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<()> {
        assert!(!self.poll_fault, "poll failure");
        if self.ready {
            Poll::Ready(())
        } else {
            Poll::Pending
        }
    }
}

impl Drop for Inject {
    fn drop(&mut self) {
        assert!(!self.drop_fault, "release failure");
    }
}

#[test]
fn poll_release_and_completion_faults_settle_exactly_once() {
    let runtime = Builder::new_current_thread().build().unwrap();
    for (poll_fault, drop_fault, complete_fault) in [
        (true, false, false),
        (true, true, false),
        (false, true, false),
        (false, false, true),
        (false, false, false),
    ] {
        let failures = AtomicUsize::new(0);
        let completed = AtomicBool::new(false);
        let task = Task {
            future: Some(Inject {
                poll_fault,
                drop_fault,
                ready: true,
            }),
            slot: None,
            failed: Some(|| {
                failures.fetch_add(1, SeqCst);
            }),
        };
        runtime.block_on(task.run(|()| {
            assert!(!complete_fault, "completion failure");
            completed.store(true, SeqCst);
        }));
        let failed = poll_fault || drop_fault || complete_fault;
        assert_eq!(failures.load(SeqCst), usize::from(failed));
        assert_eq!(completed.load(SeqCst), !failed);
    }
}

#[test]
fn cancellation_only_reports_unexpected_destructor_failure() {
    for polled in [false, true] {
        for drop_fault in [false, true] {
            let failures = AtomicUsize::new(0);
            {
                let task = Task {
                    future: Some(Inject {
                        poll_fault: false,
                        drop_fault,
                        ready: false,
                    }),
                    slot: None,
                    failed: Some(|| {
                        failures.fetch_add(1, SeqCst);
                    }),
                };
                let mut future = pin!(task.run(|()| unreachable!()));
                if polled {
                    assert!(
                        future
                            .as_mut()
                            .poll(&mut Context::from_waker(std::task::Waker::noop()))
                            .is_pending()
                    );
                }
            }
            assert_eq!(failures.load(SeqCst), usize::from(drop_fault));
        }
    }
}

#[test]
fn final_post_races_acknowledgement_and_cancellation() -> PyResult<()> {
    crate::in_fresh_process(["wake"], |_| {
        Python::initialize();
        Python::attach(|py| {
            let module = PyModule::new(py, "native")?;
            crate::_sqlaero(&module)?;
            let globals = dict_new(py)?;
            globals.set_item("native", module)?;
            py.run(c"
import asyncio, threading

class Receiver(asyncio.Future):
    def __init__(self, operation, cancel):
        super().__init__()
        self.operation = operation
        self.cancel_first = cancel
        self.calls = 0
        self.finished = threading.Event()
        self.owner = threading.get_ident()

    def _post(self, callback):
        self.calls += 1
        if self.calls == 4:
            self.get_loop().call_soon_threadsafe(callback)
            assert self.finished.wait(2)
        raise MemoryError

    def _wake(self):
        assert threading.get_ident() == self.owner
        if self.cancel_first:
            self.operation.cancel()
            self.cancel()
        else:
            self.set_result(None)
        self.finished.set()

async def exercise():
    peer = native._AsyncPeer(native._scalar_types)
    for queue in (False, True):
        for cancel in (False, True):
            if queue:
                pool = native.AsyncPool(native.ConnectOptions(user='offline'), max_size=1, acquire_timeout=None)
                held = pool._start(False)
                op = pool._start(False)
            else:
                op = peer.slow(0)
            waiter = Receiver(op, cancel)
            op.start(waiter)
            if queue:
                del held
            try:
                await asyncio.wait_for(waiter, 3)
            except asyncio.CancelledError:
                assert cancel
            assert waiter.calls == 4
            await asyncio.sleep(0.01)
            if cancel:
                try:
                    op.deliver()
                except Exception:
                    pass
                else:
                    raise AssertionError('cancelled result delivered')
            elif queue:
                assert op.deliver() is not None
            else:
                assert op.deliver() == 0
            if queue:
                assert pool.stats().waiting == 0
                pool._seal()

    # Exhaustion must return the reservation even while the receiver is alive.
    class Unreachable(Receiver):
        def _post(self, callback):
            self.calls += 1
            raise MemoryError

    pool = native.AsyncPool(native.ConnectOptions(user='offline'), max_size=1, acquire_timeout=None)
    held = pool._start(False)
    op = pool._start(False)
    waiter = Unreachable(op, False)
    op.start(waiter)
    del held
    async with asyncio.timeout(3):
        while pool.stats().cancellations != 1:
            await asyncio.sleep(0)
    assert waiter.calls == 4 and not waiter.done()
    assert pool.stats().connecting == pool.stats().waiting == 0
    op.cancel()
    assert pool.stats().cancellations == 1
    pool._seal()

asyncio.run(exercise())
", Some(&globals), None)
        })
    })
}

#[test]
fn unexpected_probe_fault_signals_internal_error() -> PyResult<()> {
    crate::in_fresh_process(["probe"], |_| {
        Python::initialize();
        Python::attach(|py| {
            let module = PyModule::new(py, "probe")?;
            crate::errors::register(&module)?;
            let fault = probe::run(
                py,
                Inject {
                    poll_fault: true,
                    drop_fault: false,
                    ready: false,
                },
            );
            let Err(error) = fault else {
                return Err(unavailable());
            };
            assert!(
                error
                    .value(py)
                    .is_instance(&module.getattr("InternalError")?)?
            );
            assert_eq!(error.value(py).getattr("code")?.extract::<u32>()?, 65547);
            Ok(())
        })
    })
}
