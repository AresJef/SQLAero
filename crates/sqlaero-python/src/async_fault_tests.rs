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
            driver: None::<()>,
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
                    driver: None::<()>,
                    failed: Some(|| {
                        failures.fetch_add(1, SeqCst);
                    }),
                };
                let mut future = pin!(task.run(|()| -> () { unreachable!() }));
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

#[cfg(feature = "internal-probes")]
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

#[cfg(feature = "internal-probes")]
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

std::thread_local! {
    static JOB_SIZE: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

pub(crate) fn record_job_layout<T: Future>(job: &Pin<Box<T>>) {
    assert_eq!(size_of_val(job), size_of::<usize>());
    JOB_SIZE.set(size_of::<T>());
}

#[pyfunction]
fn start_without_job_memory(
    operation: &Bound<'_, PyAny>,
    waiter: &Bound<'_, PyAny>,
) -> PyResult<()> {
    // The preceding checkout spawned the same future on this loop thread.
    let size = JOB_SIZE.get();
    assert_ne!(size, 0);
    let (result, hits) =
        crate::errors::tests::rejecting(size, || operation.call_method1("start", (waiter,)));
    assert_eq!(hits, 1);
    result.map(drop)
}

#[pyfunction]
fn reject_physical_box(call: &Bound<'_, PyAny>) -> PyResult<()> {
    let (result, hits) = crate::errors::tests::rejecting(
        size_of::<sqlaero_core::session::shared::Physical>(),
        || call.call0(),
    );
    assert_eq!(hits, 1);
    result.map(drop)
}

static CASE: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();
static PARKED: AtomicBool = AtomicBool::new(false);
static RELEASE: AtomicBool = AtomicBool::new(false);

#[pyfunction]
fn parked() -> bool {
    PARKED.load(SeqCst)
}

#[pyfunction]
fn resume_release() {
    RELEASE.store(true, SeqCst);
}

pub(crate) fn complete_ping() {
    if CASE.get() == Some(&"complete") {
        PARKED.store(true, SeqCst);
        let start = Instant::now();
        while !RELEASE.load(SeqCst) && start.elapsed() < TIMEOUT {
            std::thread::yield_now();
        }
        panic!("completion fault");
    }
}

pub(crate) async fn before_command(kind: crate::async_connection::Kind) {
    use crate::async_connection::Kind;
    let Some(&case) = CASE.get() else { return };
    if kind == Kind::Rollback && case == "rollback" {
        panic!("rollback fault")
    }
    if kind != Kind::Ping || !matches!(case, "parked" | "clean") {
        return;
    }
    struct DelayedDrop(bool);
    impl Drop for DelayedDrop {
        fn drop(&mut self) {
            let start = Instant::now();
            while !RELEASE.load(SeqCst) && start.elapsed() < TIMEOUT {
                std::thread::yield_now();
            }
            assert!(!self.0, "late cancellation fault");
        }
    }
    let _delay = DelayedDrop(case == "parked");
    PARKED.store(true, SeqCst);
    std::future::pending::<()>().await;
}

#[test]
fn physical_handoff_and_cleanup_diagnostics() -> PyResult<()> {
    crate::in_fresh_process(
        [
            "parked",
            "clean",
            "complete",
            "rollback",
            "posts",
            "job_oom",
            "budget",
            "physical_box",
        ],
        |case| {
            CASE.set(case).unwrap();
            Python::initialize();
            Python::attach(|py| {
                let module = PyModule::new(py, "sqlaero._sqlaero")?;
                crate::_sqlaero(&module)?;
                let globals = dict_new(py)?;
                globals.set_item("native", module)?;
                globals.set_item("case", case)?;
                globals.set_item(
                    "root",
                    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."),
                )?;
                #[cfg(feature = "internal-probes")]
                globals.set_item(
                    "batch_probe",
                    wrap_pyfunction!(crate::async_bridge::batch_probe, py)?,
                )?;
                globals.set_item("shutdown", wrap_pyfunction!(shutdown, py)?)?;
                globals.set_item(
                    "start_without_job_memory",
                    wrap_pyfunction!(start_without_job_memory, py)?,
                )?;
                globals.set_item(
                    "reject_physical_box",
                    wrap_pyfunction!(reject_physical_box, py)?,
                )?;
                globals.set_item("parked", wrap_pyfunction!(parked, py)?)?;
                globals.set_item("resume_release", wrap_pyfunction!(resume_release, py)?)?;
                py.run(
                    c"
import asyncio, sys, threading, weakref
sys.modules['sqlaero._sqlaero'] = native
sys.path[:0] = [str(root), str(root / 'python')]
import sqlaero as s
from sqlaero import _async_bridge as bridge
from tests._support.loopback import capture
from tests._support.commands import begin, silence, quit_only, acknowledge

async def job_oom():
    pool = s.AsyncPool(settings, max_size=1)
    async with pool.acquire() as conn:
        op = conn._ping_operation()
        try:
            start_without_job_memory(op, bridge._Waiter(op))
        except MemoryError as error:
            assert type(error) is MemoryError and error.__traceback__ is not None
            saved = error
        else:
            raise AssertionError('job allocation succeeded')
        assert not op.settling()
        await conn.close()
        assert pool.stats().in_use == pool.stats().leaks == 0
        other = await pool.acquire()
    assert not other.closed and pool.stats().in_use == 1
    assert await other.ping()
    await other.close()
    assert pool.stats().idle == 1
    assert pool.stats().in_use == pool.stats().leaks == 0
    assert pool.stats().connects == 1 and saved.__traceback__ is not None
    await pool.close()

async def cancellation():
    pool = s.AsyncPool(settings, max_size=1)
    conn = await pool.acquire()
    op = conn._ping_operation()
    task = asyncio.create_task(bridge._run(op))
    while not parked():
        await asyncio.sleep(0)
    if case != 'complete':
        task.cancel()
        await asyncio.sleep(0)
    try:
        assert op.settling()
        try:
            await conn.close()
        except native.InterfaceBusyError:
            pass
        else:
            raise AssertionError('physical transfer during destruction')
    finally:
        resume_release()
    try:
        await task
    except asyncio.CancelledError:
        assert case != 'complete'
    except native.InternalError as error:
        assert case == 'complete' and error.code == 65547
    else:
        raise AssertionError('missing cancellation or fault')
    assert not op.settling()
    assert conn.closed == (case != 'clean')
    await conn.close()
    assert pool.stats().discards == int(case != 'clean')
    async with pool.acquire() as other:
        await other.cursor().execute('DO 1')
        other._retire()
    assert pool.stats().connects == (1 if case == 'clean' else 2)
    await pool.close()

async def rollback(primary):
    pool = s.AsyncPool(settings, max_size=1)
    try:
        async with pool.acquire() as conn:
            await conn.begin()
            if primary is not None:
                raise primary
    except Exception as err:
        if primary is None:
            assert isinstance(err, native.InternalError) and err.code == 65547
        else:
            assert err is primary and err.__context__ is None
            assert len(err.__notes__) == 1 and '65547' in err.__notes__[0]
            if isinstance(err, native.SQLAeroError):
                assert [e.code for e in err.error_info.additional_errors] == [65547]
    else:
        raise AssertionError('missing failure')
    assert conn.closed and pool.stats().discards == 1
    await pool.close()

def usable(peer):
    acknowledge(peer, b'\\x03DO 1')
    silence(peer)

if case == 'budget':
    from tests._support.timing import wait_until_async
    from unittest.mock import patch

    class Loop(asyncio.SelectorEventLoop):
        calls = 0
        def call_soon_threadsafe(self, callback, *args, **kwargs):
            self.calls += 1
            if self.calls == 4 and cancel_first:
                final_attempt.set()
                assert resume.wait(4)
            if self.calls <= reject:
                raise MemoryError
            return super().call_soon_threadsafe(callback, *args, **kwargs)

    class Receiver(bridge._Waiter):
        def __setattr__(self, name, value):
            if name == '_posted_wake':
                observed.set()
                raise MemoryError
            super().__setattr__(name, value)

    async def exercise():
        pool = s.AsyncPool(settings, max_size=1)
        request = pool._start(False)
        operation = request.dial()
        waiter = Receiver(operation, request)
        waiter.start()
        if reject < 4:
            # Force the optional observer to fail before the loop runs the wake.
            assert observed.wait(3)
            await asyncio.wait_for(waiter, 3)
            assert loop.calls == reject + 1
            connection = request.deliver(operation.deliver())
            assert not connection.closed and pool.stats().in_use == 1
            operation.cancel()
            assert not connection.closed and pool.stats().in_use == 1
            connection._retire()
            await connection.close()
        else:
            if cancel_first:
                # Let the request owner take the dial while the last post is in flight.
                try:
                    assert final_attempt.wait(3)
                    request.failed(True, asyncio.CancelledError())
                finally:
                    resume.set()
            await wait_until_async(lambda: pool.stats().connecting == 0 and
                                   weakref.getweakrefcount(waiter) == 0)
            assert loop.calls == 4 and not waiter.done()
            assert pool.stats().cancellations == pool.stats().discards == 1
            # A late cancellation and a duplicate failure cannot withdraw a new dial.
            next_request = pool._start(False)
            for _ in range(2):
                operation.cancel()
                request.failed(True, asyncio.CancelledError())
                assert pool.stats().connecting == 1
                assert pool.stats().cancellations == pool.stats().discards == 1
            del next_request
        assert pool.stats().total == pool.stats().leaks == 0
        await pool.close()

    for reject, cancel_first in [(1, False), (2, False), (3, False), (4, False), (4, True)]:
        final_attempt = threading.Event()
        resume = threading.Event()
        observed = threading.Event()
        loop = Loop()
        errors = []
        with capture(silence) as settings, patch.object(sys, 'unraisablehook', lambda event: errors.append(type(event.exc_value))):
            asyncio.run(exercise(), loop_factory=lambda: loop)
        assert errors == [MemoryError], errors
elif case == 'physical_box':
    with capture(silence, silence, quit_only) as settings:
        pool = s.Pool(settings, max_size=1, max_waiting=0)
        for returning in (False, True):
            if returning:
                conn = pool.acquire()
            try:
                reject_physical_box(conn.close if returning else pool.acquire)
            except MemoryError as error:
                assert type(error) is MemoryError
            else:
                raise AssertionError('physical allocation succeeded')
            if returning:
                conn.close()
            stats = pool.stats()
            assert stats.total == stats.connecting == stats.in_use == stats.leaks == 0
            assert stats.connect_errors == 1 and stats.discards == int(returning)
        pool.acquire().close()
        assert pool.stats().idle == 1 and pool.stats().acquires == 2
        pool.close()
elif case == 'job_oom':
    def reused(peer):
        acknowledge(peer, b'\\x0e')
        quit_only(peer)
    with capture(reused) as settings:
        asyncio.run(asyncio.wait_for(job_oom(), 5))
elif case in ('parked', 'clean'):
    with capture(*([silence, usable] if case == 'parked' else [usable])) as settings:
        asyncio.run(asyncio.wait_for(cancellation(), 5))
elif case == 'complete':
    def ping(peer):
        acknowledge(peer, b'\\x0e')
        silence(peer)
    with capture(ping, usable) as settings:
        asyncio.run(asyncio.wait_for(cancellation(), 5))
elif case == 'rollback':
    def deny_frames(event, args):
        if event == 'sys._getframe':
            raise AssertionError('frame inspection during return')
    sys.addaudithook(deny_frames)
    def server(peer):
        begin(peer)
        silence(peer)
    for primary in (None, ValueError('business'), native.InternalError('business')):
        with capture(server) as settings:
            asyncio.run(asyncio.wait_for(rollback(primary), 5))
else:
    class Loop(asyncio.SelectorEventLoop):
        def call_soon_threadsafe(self, callback, *args, **kwargs):
            if type(callback).__name__ == 'Drain':
                raise MemoryError
            self.calls += 1
            if self.calls <= reject:
                raise MemoryError
            handle = super().call_soon_threadsafe(callback, *args, **kwargs)
            accepted.set()
            return handle

    def server(peer):
        silence(peer)
        eof.set()

    async def connect():
        return await s.aconnect(settings)

    async def grant():
        pool = s.AsyncPool(s.ConnectOptions(user='offline'), max_size=1, acquire_timeout=None)
        held = pool._start(False)
        op = pool._start(False)
        waiter = bridge._Waiter(op)
        op.start(waiter)
        del held
        return pool, waiter

    async def batch():
        global pending
        pending = bridge._Waiter(batch_probe(overflow))
        pending.start()
        loop.stop()

    for reject in (0,1):
        for overflow in ((False,True) if 'batch_probe' in globals() else ()):
            loop = Loop()
            loop.calls = 0
            accepted = threading.Event()
            loop.create_task(batch())
            loop.run_forever()
            assert accepted.wait(3)
            loop.close()
            assert not pending.done()
            assert weakref.getweakrefcount(pending) == 0

        loop = Loop()
        loop.calls = 0
        accepted = threading.Event()
        eof = threading.Event()
        with capture(server) as settings:
            task = loop.create_task(connect())
            loop.call_soon(loop.call_soon, loop.stop)
            loop.run_forever()
            assert accepted.wait(3)
            loop.close()
            assert eof.wait(3) and not task.done()
            task.get_coro().close()
        loop = Loop()
        loop.calls = 0
        accepted.clear()
        async def setup():
            global pool, waiter
            pool, waiter = await grant()
            loop.stop()
        loop.create_task(setup())
        loop.run_forever()
        assert accepted.wait(3)
        loop.close()
        assert pool.stats().connecting == 0 and pool.stats().cancellations == 1
        waiter.operation.cancel()
        assert pool.stats().cancellations == 1

    loop = Loop()
    loop.calls = 0
    accepted.clear()
    loop.create_task(setup())
    loop.run_forever()
    assert accepted.wait(3)
    if hasattr(native, '_async_exit_test'):
        assert native._async_exit_test()
    else:
        shutdown()
    assert pool.stats().connecting == 0 and pool.stats().cancellations == 1
    loop.close()
    assert pool.stats().cancellations == 1
",
                    Some(&globals),
                    None,
                )
            })
        },
    )
}

#[test]
fn reentrant_resource_drop_and_shared_failure_cycles() -> PyResult<()> {
    crate::in_fresh_process(["cycles"], |_| {
        Python::initialize();
        Python::attach(|py| {
            let module = PyModule::new(py, "native")?;
            crate::_sqlaero(&module)?;
            let globals = dict_new(py)?;
            globals.set_item("native", module)?;
            py.run(c"
import asyncio, gc, faulthandler
faulthandler.dump_traceback_later(10, exit=True)
events = []
class Reenter:
    def __del__(self):
        acquisition.claim(None)
        events.append('returned')
acquisition = native._AsyncAcquire(lambda: None)
acquisition.claim(Reenter())
acquisition.claim(None)
assert events == ['returned']
events.clear()

class Loop:
    __slots__ = ('link',)
    def __del__(self):
        events.append('loop')

def make_cycle(count):
    loop = Loop()
    asyncio.events._set_running_loop(loop)
    try:
        pool = native.AsyncPool(native.ConnectOptions(user='offline'), max_size=1)
        warm = pool._start(True)
        if not count:
            loop.link = warm
            assert gc.is_tracked(warm)
            return
        index, operation = warm.reserve()
        followers = [pool._start(True) for _ in range(count)]
        class Failure(Exception):
            marker = Loop()
        Failure.marker.link = followers
        failure = Failure('dial')
        failure.add_note('retained')
        warm.failed(index, failure)
        owners = [next(x for x in gc.get_referents(f) if type(x).__name__ == 'SavedFailureOwner') for f in followers]
        assert all(x is owners[0] for x in owners)
        assert Failure in gc.get_referents(owners[0])
    finally:
        asyncio.events._set_running_loop(None)

for count in (0, 1, 4):
    make_cycle(count)
    gc.collect()
    gc.collect()
    assert len(events) == (2 if count else 1), (count, events)
    events.clear()
faulthandler.cancel_dump_traceback_later()
", Some(&globals), None)
        })
    })
}

#[pyfunction]
fn expired_begin(
    py: Python<'_>,
    conn: &crate::async_connection::AsyncConnection,
) -> PyResult<Py<PyAny>> {
    use sqlaero_core::transport::deadline::{IoBudget, TimeoutKind};
    use std::time::{Duration, Instant};

    let expired = IoBudget::starting_at(
        Instant::now() - Duration::from_secs(1),
        TimeoutKind::Operation,
        Some(Duration::from_millis(1)),
        None,
        None,
    );
    conn.managed_command(
        py,
        crate::async_connection::Kind::Begin,
        Arc::default(),
        &expired,
    )
}

#[test]
fn runtime_reentry_during_connection_errors() -> PyResult<()> {
    crate::in_fresh_process(["init", "transaction"], |case| {
        Python::initialize();
        Python::attach(|py| {
            let module = PyModule::new(py, "sqlaero._sqlaero")?;
            crate::_sqlaero(&module)?;
            let globals = dict_new(py)?;
            globals.set_item("native", module)?;
            globals.set_item("expired_begin", wrap_pyfunction!(expired_begin, py)?)?;
            globals.set_item("case", case)?;
            globals.set_item(
                "root",
                std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."),
            )?;
            py.run(c"
import asyncio, faulthandler, sys
sys.modules['sqlaero._sqlaero'] = native
sys.path[:0] = [str(root), str(root / 'python')]
import sqlaero as s
from tests._support.loopback import capture
from tests._support.commands import silence

from sqlaero import _async_bridge as bridge

async def check(limit):
    observed = []
    run = bridge._run
    conn = None
    async def capture_connection(*args, **kwargs):
        nonlocal conn
        result = await run(*args, **kwargs)
        if isinstance(result, native.AsyncConnection):
            conn = result
        return result
    bridge._run = capture_connection
    cls = native.OperationalError if limit else native.OperationalTimeoutError
    original = cls.__init__
    def observe(exc, *args, **kw):
        original(exc, *args, **kw)
        assert isinstance(conn, native.AsyncConnection)
        observed.append((exc.code, conn.operation_timeout))
    if not limit:
        conn = await s.aconnect(settings)
    cls.__init__ = observe
    try:
        if limit:
            try:
                await s.aconnect(settings.replace(init_sql=['SELECT 1'], total_result_memory_limit=limit))
            except cls as exc:
                assert exc.code == 65538 and observed[0][0] == 65538
            else:
                raise AssertionError('init query exceeded its memory budget')
        else:
            try:
                expired_begin(conn)
            except cls as exc:
                assert exc.code == 65544 and observed[0][0] == 65544
            else:
                raise AssertionError('expired enclosing budget accepted')
            observed.clear()
            conn.operation_timeout = 1e-9
            try:
                async with conn.transaction():
                    raise AssertionError('unexpected BEGIN')
            except cls as exc:
                assert exc.code == 65544 and observed[0][0] == 65544
            assert not conn.closed
    finally:
        cls.__init__ = original
        bridge._run = run
        if not limit:
            conn._retire()

faulthandler.dump_traceback_later(10, exit=True)
try:
    for limit in ([1, 500] if case == 'init' else [None]):
        with capture(silence) as settings:
            asyncio.run(check(limit))
finally:
    faulthandler.cancel_dump_traceback_later()
", Some(&globals), None)
        })
    })
}

#[test]
fn cancellation_uses_real_exception_hierarchy() -> PyResult<()> {
    crate::in_fresh_process(["cancelled"], |_| {
        Python::initialize();
        Python::attach(|py| {
            let globals = dict_new(py)?;
            py.run(
                c"
import asyncio
calls = []
class Meta(type):
    def __instancecheck__(cls, value):
        calls.append('instance')
        return True
    def __subclasscheck__(cls, value):
        calls.append('subclass')
        return True
class Cancellation(asyncio.CancelledError, metaclass=Meta):
    pass
class Child(Cancellation):
    pass
class Spoof(Exception):
    @property
    def __class__(self):
        calls.append('class')
        return Cancellation
asyncio.CancelledError = Cancellation
",
                Some(&globals),
                None,
            )?;
            crate::async_bridge::prepare_driver(py)?;
            for (name, expected) in [("Cancellation", true), ("Child", true), ("Spoof", false)] {
                let value = globals.get_item(name)?.unwrap().call0()?;
                assert_eq!(crate::async_bridge::cancelled(&value), expected);
            }
            assert_eq!(globals.get_item("calls")?.unwrap().len()?, 0);
            Ok(())
        })
    })
}
