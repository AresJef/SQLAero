"""Async pool lifecycle, queue order and process ownership."""

import asyncio
import gc
import inspect
import os
import socket
from pathlib import Path
from typing import Any

import pytest
from sqlaero import AsyncConnection, AsyncPool
from sqlaero.errors import OperationalError, OperationalTimeoutError
from tests._support.commands import acknowledge, begin, checkout, silence
from tests._support.loopback import capture
from tests._support.mysql_env import options, requires_mysql
from tests._support.subprocess_runner import isolated
from tests._support.timing import wait_until_async as wait_until


@pytest.mark.internal_probe
def test_cold_stats() -> None:
    isolated("""
        pool = sqlaero.AsyncPool(sqlaero.ConnectOptions(user="offline"))
        assert pool.stats().total == 0
        assert not info()["initialized"]
    """)


def test_leaked_checkout() -> None:
    async def run(pool: AsyncPool) -> None:
        conn = await pool.acquire()
        with pytest.warns(ResourceWarning):
            del conn
            gc.collect()
        assert pool.stats().leaks == 1 and pool.stats().total == 0
        await pool.close()

    with capture(silence) as settings:
        asyncio.run(run(AsyncPool(settings)))


@requires_mysql
@pytest.mark.parametrize("label", ["84", "97"])
def test_pool_delivery(label: str) -> None:
    async def run() -> None:
        settings = options(label)
        pool = AsyncPool(settings, min_size=2, max_size=2)
        expected = dict(options=settings, min_size=2, max_size=2, closed=False,
                        acquire_timeout=30, max_idle_time=600, max_lifetime=3600, max_waiting=1000)
        for key, value in expected.items():
            assert getattr(pool, key) == value
            with pytest.raises(AttributeError):
                setattr(pool, key, value)
        await asyncio.gather(pool.open(), pool.open(), pool.open())
        assert pool.stats().idle == pool.stats().connects == 2
        first = await pool.acquire()
        second = await pool.acquire()
        last_id = second.connection_id
        await first.close()
        await second.close()
        assert not inspect.signature(pool.transaction).parameters
        async with pool.transaction() as conn:
            assert type(conn) is AsyncConnection and conn.connection_id == last_id
            await conn.cursor().execute("SELECT 1")
        assert pool.stats().resets == 0
        async with pool.acquire() as conn:
            await conn.begin()
        assert pool.stats().resets == 1  # Rollback counts as a reset.
        async with pool.acquire() as conn:
            assert conn.connection_id == last_id
            await conn.cursor().execute("SET @dirty=1")
        assert pool.stats().resets == 2
        async with pool.acquire() as conn:
            cur = conn.cursor()
            await cur.execute("SELECT @dirty")
            assert await cur.fetchone() == (None,)
        assert (await asyncio.to_thread(pool.stats)).idle == 2
        await asyncio.wait_for(pool.close(), 4)
        assert (await asyncio.to_thread(pool.stats)).total == 0

        async with AsyncPool(settings, max_size=1, acquire_timeout=0.25, max_waiting=1) as small:
            async with small.acquire():
                pending = asyncio.create_task(checkout(small))
                await wait_until(lambda: small.stats().waiting == 1)
                with pytest.raises(OperationalError) as rejected:
                    await small.acquire()
                assert rejected.value.code == 65558
                with pytest.raises(OperationalTimeoutError) as timeout:
                    await pending
                assert timeout.value.code == 65557
                stats = small.stats()
                assert stats.rejections == stats.timeouts == 1 and stats.cancellations == 0

    asyncio.run(run())


@requires_mysql
@pytest.mark.skipif(not hasattr(os, "fork"), reason="requires fork")
@pytest.mark.parametrize("label", ["84", "97"])
def test_pool_fork(label: str) -> None:
    isolated(f"""
        import sys, asyncio, traceback, warnings, pytest
        from sqlaero.errors import InterfaceError
        sys.path.insert(0, {str(Path(__file__).parent.parent)!r})
        from tests._support.mysql_env import options
        pool = sqlaero.AsyncPool(options({label!r}), min_size=2, max_size=2)

        async def child(old):
            assert old.closed and pool.stats().total == 0
            with pytest.raises(InterfaceError) as caught:
                await old.ping()
            assert caught.value.code == 65560
            async with pool.acquire() as fresh:
                assert await fresh.ping()
            await pool.close()

        async def parent():
            await pool.open()
            held = await pool.acquire()
            with warnings.catch_warnings():
                warnings.simplefilter("ignore", DeprecationWarning)
                pid = os.fork()
            if pid == 0:
                try:
                    asyncio.run(child(held))
                except BaseException:
                    traceback.print_exc()
                    os._exit(1)
                os._exit(0)
            assert os.waitpid(pid, 0)[1] == 0
            assert pool.stats().idle == pool.stats().in_use == 1
            assert await held.ping()
            await held.close()
            async with pool.acquire() as a, pool.acquire() as b:
                assert await a.ping() and await b.ping()
            await pool.close()
        asyncio.run(parent())
    """)


@requires_mysql
@pytest.mark.parametrize("label", ["84", "97"])
def test_leak_from_thread_wakes_waiter(label: str) -> None:
    async def run() -> None:
        pool = AsyncPool(options(label), max_size=1, acquire_timeout=None)
        held = [await pool.acquire()]
        pending = asyncio.create_task(checkout(pool))
        await wait_until(lambda: pool.stats().waiting == 1)
        with pytest.warns(ResourceWarning):
            await asyncio.to_thread(held.clear)
            await asyncio.to_thread(gc.collect)
        fresh = await asyncio.wait_for(pending, 4)
        assert await fresh.ping()
        await fresh.close()
        snapshot = pool.stats()
        assert snapshot.leaks == snapshot.idle == snapshot.waits == 1
        assert snapshot.connects == 2 and snapshot.in_use == snapshot.waiting == 0
        await pool.close()

    asyncio.run(run(), debug=True)


def notification_probe(size: int, mode: str, script: str, label: str | None = None) -> None:
    from tests._support.commands import acknowledge, quit_only

    prelude = (f"import sys\nsys.path.insert(0, {str(Path(__file__).resolve().parents[1])!r})\n"
               "from tests._support.async_probe import pending_ping\n")
    if label is not None:
        isolated(prelude + f"from tests._support.mysql_env import options\nsettings = options({label!r})\n" + script)
        return

    def ping(peer: socket.socket) -> None:
        acknowledge(peer, b"\x0e")
        if mode in ("closed", "drop"):
            silence(peer)
        else:
            quit_only(peer)

    scripts = [ping, silence] if mode == "drop" else [ping] * size
    with capture(*scripts) as settings:
        isolated(prelude + f"settings = sqlaero.ConnectOptions(user='fixture', port={settings.port}, "
                 "ssl=sqlaero.SSL(mode='DISABLED'), operation_timeout=5)\n" + script)


@pytest.mark.parametrize("mode", ["cancel", pytest.param("closed", marks=pytest.mark.internal_probe), "transient"])
def test_pool_notification_batch(mode: str) -> None:
    notification_probe(33, mode, f"mode = {mode!r}\nimport sys\n" + inspect.cleandoc("""
        import asyncio
        import threading
        from sqlaero import _async_bridge as bridge

        pool = sqlaero.AsyncPool(settings, max_size=33)
        entered = threading.Event()
        overflow = threading.Event()
        release = threading.Event()
        failures = []
        posts = []
        reported = threading.Event()

        def record(event):
            failures.append(event.exc_value)
            reported.set()

        sys.unraisablehook = record

        class Loop(asyncio.SelectorEventLoop):
            intercept = False

            def call_soon_threadsafe(self, callback, *args, **kwargs):
                if self.intercept:
                    posts.append(callback)
                    if len(posts) == 1:
                        entered.set()
                        assert release.wait(5)
                        if mode == "closed":
                            try:
                                return super().call_soon_threadsafe(callback, *args, **kwargs)
                            except RuntimeError as error:
                                if self.is_closed() and str(error) == "Event loop is closed":
                                    post_done.set()
                                raise
                        if mode == "transient":
                            raise RuntimeError("post rejected")
                    else:
                        handle = super().call_soon_threadsafe(callback, *args, **kwargs)
                        overflow.set()
                        return handle
                return super().call_soon_threadsafe(callback, *args, **kwargs)

        loop = Loop()

        async def exercise():
            connections = [await pool.acquire() for _ in range(33)]
            loop.intercept = True
            # Prepare COM_PING through the public API. Hold only the first post.
            waiters = [bridge._Waiter(await pending_ping(conn)) for conn in connections]
            waiters[0].start()
            assert entered.wait(5)
            for waiter in waiters[1:]:
                waiter.start()
            # The independent overflow post proves all 32 slots are full.
            assert overflow.wait(5)
            loop.intercept = False
            assert len(posts) == 2
            if mode == "closed":
                return connections, waiters
            for waiter in waiters[::4]:
                assert waiter.cancel()
            release.set()
            await asyncio.wait_for(asyncio.gather(*waiters, return_exceptions=True), 5)
            for index, waiter in enumerate(waiters):
                if index % 4 == 0:
                    assert waiter.cancelled()
                else:
                    assert waiter.operation.deliver() is True
            await asyncio.gather(*(conn.close() for conn in connections))
            await pool.close()
            assert pool.stats().leaks == pool.stats().total == 0
            if mode == "transient":
                assert [str(error) for error in failures] == ["post rejected"]
            else:
                assert not failures

        try:
            retained = loop.run_until_complete(exercise())
            if mode == "closed":
                post_done = threading.Event()
                loop.close()
                release.set()
                assert post_done.wait(5)
                assert native._async_exit_test()
                assert info()["exiting"] and not info()["initialized"]
                assert not failures, failures
        finally:
            release.set()
            loop.close()
    """))


@pytest.mark.parametrize("size", [
    1,
    pytest.param(4, marks=pytest.mark.internal_probe),
    pytest.param(5, marks=pytest.mark.internal_probe),
    pytest.param(32, marks=pytest.mark.internal_probe),
    33,
])
def test_pool_notification_batch_size(size: int) -> None:
    notification_size(size)


@requires_mysql
@pytest.mark.parametrize("label", ["84", "97"])
@pytest.mark.internal_probe
def test_notification_mysql_smoke(label: str) -> None:
    notification_size(4, label)


@pytest.mark.internal_probe
def test_batch_retries_only_failed_item() -> None:
    notification_size(4, retry=True)


def notification_size(size: int, label: str | None = None, *, retry: bool = False) -> None:
    params = f"size = {size}\nretry = {retry}\nimport sys\n"
    notification_probe(size, "size", params + inspect.cleandoc("""
        import asyncio
        import threading
        import time
        from sqlaero import _async_bridge as bridge

        lock = threading.Lock()
        submitted = threading.Event()
        posts = []
        wakes = {"Drain": [], "RetryWake": []}
        retries = []
        failures = []
        if retry:
            sys.unraisablehook = lambda event: failures.append(event.exc_type)

        class Waiter(bridge._Waiter):
            def _wake(self):
                with lock:
                    assert self in group
                    if loop.current is None:
                        retries.append(self)
                    else:
                        wakes[loop.current].append(self)
                    if retry and wakes["Drain"] == [self] and not retries:
                        raise MemoryError
                super()._wake()

        class Loop(asyncio.SelectorEventLoop):
            intercept = False
            current = None

            def call_soon_threadsafe(self, callback, *args, **kwargs):
                if not self.intercept:
                    return super().call_soon_threadsafe(callback, *args, **kwargs)
                kind = type(callback).__name__

                def observe(*args):
                    self.current = kind
                    try:
                        callback(*args)
                    finally:
                        self.current = None

                handle = super().call_soon_threadsafe(observe, *args, **kwargs)
                with lock:
                    posts.append(kind)
                    if "Drain" in posts and (size != 33 or "RetryWake" in posts):
                        submitted.set()
                return handle

        loop = Loop()
        group = set()

        async def exercise():
            pool = sqlaero.AsyncPool(settings, max_size=size)
            connections = [await pool.acquire() for _ in range(size)]
            waiters = [Waiter(await pending_ping(conn)) for conn in connections]
            group.update(waiters)
            assert len(group) == size
            loop.intercept = True
            for waiter in waiters:
                waiter.start()
            # Block only the owner loop. Overflow proves that all 32 slots filled.
            if size < 33:
                deadline = time.monotonic() + 5
                while any(waiter.operation.settling() for waiter in waiters):
                    assert time.monotonic() < deadline
                    time.sleep(0.001)
            assert submitted.wait(5), posts
            if 1 < size < 33:
                # A successful ping settles and enqueues in the same Tokio poll.
                # Rendezvous on every worker after settlement so none can still
                # be between those steps when the owner loop runs Drain.
                workers = info()["worker_threads"]
                barrier = threading.Barrier(workers + 1, timeout=5)

                def rendezvous(wake):
                    barrier.wait()
                    asyncio.SelectorEventLoop.call_soon_threadsafe(loop, wake)

                peer = native._AsyncPeer(native._scalar_types)
                probes = [bridge._Waiter(peer.slow(0)) for _ in range(workers)]
                for probe in probes:
                    probe._post = rendezvous
                    probe.start()
                barrier.wait()
                await asyncio.wait_for(asyncio.gather(*probes), 5)
                for probe in probes:
                    assert probe.operation.deliver() == 0
            await asyncio.wait_for(asyncio.gather(*waiters), 5)
            loop.intercept = False
            with lock:
                drained = set(wakes["Drain"])
                overflow = set(wakes["RetryWake"])
                assert len(drained) == len(wakes["Drain"]) == min(size, 32)
                assert len(overflow) == len(wakes["RetryWake"]) == size - len(drained)
                assert drained.isdisjoint(overflow)
                assert drained | overflow == group
                assert retries == ([wakes["Drain"][0]] if retry else [])
                assert failures == ([MemoryError] if retry else [])
                if size == 33:
                    assert sorted(posts) == ["Drain", "RetryWake"], posts
                else:
                    assert posts == ["Drain"], posts
            for waiter in waiters:
                assert waiter.operation.deliver() is True
            await asyncio.gather(*(conn.close() for conn in connections))
            await pool.close()
            assert pool.stats().leaks == pool.stats().total == 0

        asyncio.run(exercise(), loop_factory=lambda: loop)
    """), label)


@pytest.mark.parametrize("mode", ["late", pytest.param("drop", marks=pytest.mark.internal_probe)])
def test_pool_notification_batch_handle(mode: str) -> None:
    notification_probe(2, mode, f"mode = {mode!r}\nimport sys\n" + inspect.cleandoc("""
        import asyncio
        import gc
        import threading
        import weakref
        from sqlaero import _async_bridge as bridge

        failures = []
        errors = []
        posts = []
        wakes = []
        queued = threading.Event()
        rejected = RuntimeError("queued before rejection")
        sys.unraisablehook = lambda event: failures.append(event.exc_value)

        class Waiter(bridge._Waiter):
            def _wake(self):
                wakes.append(self)
                super()._wake()

        class Loop(asyncio.SelectorEventLoop):
            intercept = False

            def call_soon_threadsafe(self, callback, *args, **kwargs):
                handle = super().call_soon_threadsafe(callback, *args, **kwargs)
                if self.intercept:
                    posts.append(type(callback).__name__)
                    if mode == "late" and len(posts) == 1:
                        raise rejected
                    queued.set()
                return handle

        loop = Loop()
        loop.set_exception_handler(lambda loop, context: errors.append(context))
        pool = sqlaero.AsyncPool(settings, max_size=2)

        async def exercise():
            connections = [await pool.acquire() for _ in range(2)]
            first, second = [Waiter(await pending_ping(conn)) for conn in connections]
            loop.intercept = True
            first.start()
            assert queued.wait(5)
            if mode == "drop":
                loop.stop()
                return connections, first, second
            assert posts == ["Drain", "RetryWake"]
            queued.clear()
            # Run between the stale Handle and the new Drain.
            snapshots = []
            loop.call_soon(lambda: snapshots.append(wakes.copy()))
            second.start()
            assert queued.wait(5)
            loop.intercept = False
            await asyncio.wait_for(asyncio.gather(first, second), 5)
            assert posts == ["Drain", "RetryWake", "Drain"]
            assert snapshots == [[first]] and wakes == [first, second]
            assert failures == [rejected] and not errors, (failures, errors)
            for waiter in (first, second):
                assert waiter.operation.deliver() is True
            await asyncio.gather(*(conn.close() for conn in connections))
            await pool.close()
            assert pool.stats().leaks == pool.stats().total == 0

        try:
            if mode == "drop":
                task = loop.create_task(exercise())
                loop.run_forever()
                connections, first, second = task.result()
                assert posts == ["Drain"] and weakref.getweakrefcount(first) == 1
                loop.close()
                gc.collect()
                assert weakref.getweakrefcount(first) == 0 and not wakes
                second.cancel()
                for conn in connections:
                    conn._retire()
                del conn, connections, first, second, task
                gc.collect()
                assert native._async_exit_test()
                assert info()["registered_transports"] == 0 and not info()["initialized"]
                assert not failures and not errors, (failures, errors)
            else:
                loop.run_until_complete(exercise())
        finally:
            loop.close()
    """))


def test_deep_close_preserves_queue_outcome() -> None:
    assert inspect.getdoc(AsyncPool)
    isolated(f"import sys\nsys.path.insert(0, {str(Path(__file__).parent.parent)!r})\n"
             + inspect.cleandoc("""
        import asyncio, sys
        import sqlaero.errors
        from tests._support.async_probe import reserved_slot

        def remaining(depth=0):
            try:
                return remaining(depth + 1)
            except RecursionError:
                return depth

        async def close(pool, depth):
            if depth:
                await close(pool, depth - 1)
            else:
                await pool.close()

        async def run(depth):
            pool = sqlaero.AsyncPool(sqlaero.ConnectOptions(user="offline"),
                                     max_size=1, acquire_timeout=0.05)
            with reserved_slot(pool):
                waiting = asyncio.ensure_future(pool.acquire())
                await asyncio.sleep(0)
                assert pool.stats().waiting == 1
                await close(pool, depth)
                try:
                    await asyncio.wait_for(waiting, 2)
                except sqlaero.errors.InterfaceError as error:
                    assert error.code == 65559
                else:
                    raise AssertionError
                stats = pool.stats()
                assert stats.waiting == stats.cancellations == stats.timeouts == 0

        async def exercise():
            limit = remaining()
            for depth in (0, *(limit - margin for margin in (7, 6, 5, 4))):
                await run(depth)

        asyncio.run(exercise())
    """))


def test_pool_post_recovery() -> None:
    isolated(f"import sys\nsys.path.insert(0, {str(Path(__file__).parent.parent)!r})\n"
             + inspect.cleandoc("""
        import asyncio
        from sqlaero import _async_bridge as bridge

        import sqlaero.errors
        from tests._support.async_probe import reserved_slot

        async def run(mode):
            timeout = mode == "timeout"
            pool = sqlaero.AsyncPool(sqlaero.ConnectOptions(user="offline"),
                                     max_size=1, acquire_timeout=0.05 if timeout else None)
            with reserved_slot(pool):
                calls = []

                class Waiter(bridge._Waiter):
                    def __init__(self, operation, *args, **kwargs):
                        super().__init__(operation, *args, **kwargs)
                        post = self._post

                        def flaky(callback):
                            calls.append(callback)
                            if len(calls) == 1:
                                if mode == "posted":
                                    post(callback)
                                if mode == "cancel":
                                    self.cancel("interrupted")
                                raise MemoryError
                            return post(callback)

                        self._post = flaky

                from unittest.mock import patch
                with patch.object(bridge, "_Waiter", Waiter):
                    waiting = asyncio.ensure_future(pool.acquire())
                    await asyncio.sleep(0)
                assert pool.stats().waiting == 1
                if not timeout:
                    await pool.close()
                if mode == "cancel":
                    try:
                        await asyncio.wait_for(waiting, 2)
                    except asyncio.CancelledError as error:
                        assert error.args == ("interrupted",)
                    else:
                        raise AssertionError
                    assert waiting.cancelled() and pool.stats().cancellations == 1
                else:
                    try:
                        await asyncio.wait_for(waiting, 2)
                    except sqlaero.errors.SQLAeroError as error:
                        assert error.code == (65557 if timeout else 65559)
                    else:
                        raise AssertionError
                    assert pool.stats().cancellations == 0
                    assert len(calls) == 2 or mode == "posted"
                assert pool.stats().timeouts == int(timeout)
                assert pool.stats().waiting == 0
                await pool.close()

        for mode in ("close", "timeout", "posted", "cancel"):
            asyncio.run(run(mode))
    """))


@pytest.mark.internal_probe
def test_queue_wait_collects_nonweak_loop() -> None:
    isolated("""
        import asyncio, gc
        from sqlaero import _async_bridge as bridge
        freed = []

        class Loop:
            __slots__ = ("pool", "waiter")
            def __del__(self):
                freed.append(True)
            def get_debug(self):
                return False
            def call_soon_threadsafe(self, callback):
                self.waiter = callback

        def abandon(retain_pool):
            loop = Loop()
            asyncio._set_running_loop(loop)
            try:
                pool = sqlaero.AsyncPool(sqlaero.ConnectOptions(user="offline"),
                                         max_size=1, acquire_timeout=None)
                if retain_pool:
                    loop.pool = pool
                held = pool._start(False)
                operation = pool._start(False)
                loop.waiter = bridge._Waiter(operation)
                operation.start(loop.waiter)
            finally:
                asyncio._set_running_loop(None)

        abandon(True)
        abandon(False)
        gc.collect()
        gc.collect()
        assert freed == [True, True], freed
    """)


@pytest.mark.parametrize("mode", ["caller", "timeout", "body"])
def test_close_cancellation_accounting(mode: str) -> None:
    from unittest.mock import patch

    async def run() -> None:
        pool = AsyncPool(settings)
        entered = asyncio.Event()

        from importlib import import_module
        bridge = import_module("sqlaero._async_bridge")
        original = bridge._run

        async def block(operation: Any, *args: object, **kwargs: Any) -> Any:
            if not pool.closed:
                return await original(operation, *args, **kwargs)
            entered.set()
            await asyncio.Future[None]()

        with patch.object(bridge, "_run", block):
            if mode == "body":
                with pytest.raises(asyncio.CancelledError):
                    async with pool:
                        raise asyncio.CancelledError("body")
                assert not entered.is_set()
            else:
                await pool.open()
                closing = asyncio.create_task(pool.close())
                await asyncio.wait_for(entered.wait(), 3)
                if mode == "caller":
                    closing.cancel("caller")
                    with pytest.raises(asyncio.CancelledError) as caught:
                        await closing
                    assert caught.value.args == ("caller",)
                else:
                    await asyncio.wait_for(closing, 4)
            await pool.close()
            stats = pool.stats()
            assert stats.cancellations == int(mode == "caller")
            assert stats.discards == stats.idle == stats.total == 0

    with capture(silence) as settings:
        asyncio.run(run())


def test_open_failure_cancels_sibling_without_charging_caller() -> None:
    from threading import Event
    from sqlaero.errors import SQLAeroError

    started = Event()
    eof = Event()

    def stalled(peer: socket.socket) -> None:
        started.set()
        silence(peer)
        eof.set()

    def fail(peer: socket.socket) -> None:
        assert started.wait(4)
        peer.close()

    async def run() -> None:
        pool = AsyncPool(settings, min_size=2, max_size=2)
        with pytest.raises(SQLAeroError) as caught:
            await pool.open()
        assert caught.value.code == 65548
        await wait_until(eof.is_set)
        stats = pool.stats()
        assert stats.connect_errors == stats.discards == 1
        assert stats.total == stats.connecting == stats.cancellations == stats.timeouts == 0
        await pool.close()

    with capture(stalled, fail, raw=True) as settings:
        asyncio.run(run())


@pytest.mark.parametrize("initializing", [False, True])
@pytest.mark.parametrize("cancel", [False, True])
def test_open_settlement_after_close(initializing: bool, cancel: bool) -> None:
    from threading import Event
    from sqlaero.errors import SQLAeroError
    from tests._support.wire import initialize, request

    ready, other_ready, fail = Event(), Event(), Event()
    eof, other_eof = Event(), Event()

    def stalled(peer: socket.socket) -> None:
        if initializing:
            initialize(peer, True)
            assert request(peer) == b"\x03SET @seed=1"
        ready.set()
        silence(peer)
        eof.set()

    def other(peer: socket.socket) -> None:
        other_ready.set()
        if cancel:
            silence(peer)
            other_eof.set()
        else:
            assert fail.wait(4)

    async def run() -> None:
        options = settings.replace(init_sql=["SET @seed=1"]) if initializing else settings
        pool = AsyncPool(options, min_size=2, max_size=2)
        task = asyncio.create_task(pool.open())
        await wait_until(lambda: ready.is_set() and other_ready.is_set())
        await pool.close()
        assert pool.stats().connecting == 2
        if cancel:
            assert task.cancel()
            with pytest.raises(asyncio.CancelledError):
                await task
            await wait_until(other_eof.is_set)
        else:
            fail.set()
            with pytest.raises(SQLAeroError) as caught:
                await task
            assert caught.value.code == 65548
        await wait_until(eof.is_set)
        await pool.close()
        stats = pool.stats()
        assert stats.total == stats.connecting == stats.idle == stats.in_use == stats.waiting == 0
        assert stats.leaks == stats.timeouts == 0
        assert stats.cancellations == int(cancel)
        assert stats.connect_errors == int(not cancel)
        assert stats.discards == (2 if cancel else 1)

    with capture(stalled, other, raw=True) as settings:
        asyncio.run(run())


@pytest.mark.parametrize("timeout", [False, True])
def test_pool_probe_before_start(timeout: bool) -> None:
    from importlib import import_module
    from unittest.mock import patch
    from tests._support.commands import acknowledge, quit_only

    def peer(sock: socket.socket) -> None:
        acknowledge(sock, b"\x0e")
        quit_only(sock)

    async def run() -> None:
        bridge = import_module("sqlaero._async_bridge")
        pool = AsyncPool(settings, max_size=1, acquire_timeout=0.2)
        await pool.open()
        await asyncio.sleep(0.55)
        staged = asyncio.Event()
        start = bridge._Waiter.start

        def hold(waiter: object) -> None:
            staged.set()
            if timeout:
                asyncio.get_running_loop().call_later(0.25, start, waiter)

        with patch.object(bridge._Waiter, "start", hold):
            task = asyncio.create_task(checkout(pool))
            await asyncio.wait_for(staged.wait(), 4)
            if timeout:
                with pytest.raises(OperationalTimeoutError) as caught:
                    await task
                assert caught.value.code == 65557
            else:
                assert task.cancel()
                with pytest.raises(asyncio.CancelledError):
                    await task
        stats = pool.stats()
        assert stats.total == stats.idle == 1
        assert stats.in_use == stats.discards == stats.connect_errors == 0
        assert stats.timeouts == int(timeout) and stats.cancellations == int(not timeout)
        async with pool.acquire() as fresh:
            assert not fresh.closed
        await pool.close()

    with capture(peer) as settings:
        asyncio.run(run())


def test_cancel_inflight_pool_probe() -> None:
    import socket
    from threading import Event
    from tests._support.commands import quit_only

    sent = Event()

    def probe(peer: socket.socket) -> None:
        with peer.makefile("rb") as stream:
            assert stream.read(5) == b"\x01\x00\x00\x00\x0e"
        sent.set()
        silence(peer)

    async def run() -> None:
        pool = AsyncPool(settings, max_size=1)
        await pool.open()
        await asyncio.sleep(0.55)
        acquiring = asyncio.create_task(checkout(pool))
        await wait_until(sent.is_set)
        acquiring.cancel("first")
        asyncio.get_running_loop().call_soon(acquiring.cancel, "second")
        with pytest.raises(asyncio.CancelledError) as caught:
            await acquiring
        assert caught.value.args == ("first",)
        stats = pool.stats()
        assert stats.idle == stats.total == 0
        assert stats.discards == stats.cancellations == 1
        async with pool.acquire() as fresh:
            assert not fresh.closed
        await pool.close()

    with capture(probe, quit_only) as settings:
        asyncio.run(run())


@pytest.mark.internal_probe
def test_closed_receiver_relays_grant() -> None:
    isolated("""
        import asyncio
        from sqlaero import _async_bridge as bridge

        class Unreachable:
            def __init__(self):
                self.loop = asyncio.new_event_loop()
                self.loop.close()
            def get_loop(self):
                return self.loop
            def _wake(self):
                raise AssertionError
            def _post(self, callback):
                self.loop.call_soon_threadsafe(callback)

        async def run():
            pool = sqlaero.AsyncPool(sqlaero.ConnectOptions(user="offline"),
                                     max_size=1, acquire_timeout=None)
            held = pool._start(False)
            first = pool._start(False)
            receiver = Unreachable()
            first.start(receiver)
            second = pool._start(False)
            waiter = bridge._Waiter(second)
            second.start(waiter)
            del held
            await asyncio.wait_for(waiter, 2)
            request = second.deliver()
            assert pool.stats().waiting == 0
            assert pool.stats().cancellations == 1
            del request
            await pool.close()

        asyncio.run(run())
    """)


@pytest.mark.internal_probe
@pytest.mark.parametrize("retire", ["immediate", "before_probe", "after_probe", "unclaimed"])
def test_closed_candidate_is_replaced_before_publication(retire: str) -> None:
    from unittest.mock import patch
    from tests._support.commands import acknowledge, quit_only

    def probe(peer: socket.socket) -> None:
        acknowledge(peer, b"\x0e")
        silence(peer)

    async def run() -> None:
        from importlib import import_module
        bridge = import_module("sqlaero._async_bridge")
        original = bridge._run
        pool = AsyncPool(settings, max_size=1)
        candidates: list[AsyncConnection] = []

        async def remember(*args: object) -> AsyncConnection:
            connection = await original(*args)
            if isinstance(connection, AsyncConnection):
                candidates.append(connection)
            return connection

        with patch.object(bridge, "_run", remember):
            await pool.open()
        previous, = candidates
        retired = retire != "after_probe"
        if retired:
            getattr(previous, "_retire")()
        if retire in ("before_probe", "after_probe"):
            await asyncio.sleep(0.55)
        if retire == "unclaimed":
            request = getattr(pool, "_start")(False)
            assert pool.stats().in_use == 1
            del request
            gc.collect()
            assert pool.stats().idle == pool.stats().in_use == 0
            assert pool.stats().discards == 1

        async def retire_after_ping(*args: object, **kwargs: object) -> object:
            nonlocal retired
            result = await original(*args, **kwargs)
            if not retired and len(args) == 2 and args[1] is not None and result is True:
                retired = True
                getattr(previous, "_retire")()
            return result

        with patch.object(bridge, "_run", retire_after_ping):
            async with pool.acquire() as fresh:
                assert retired and fresh is not previous and not fresh.closed
                assert pool.stats().discards == 1
        await pool.close()

    with capture(probe if retire == "after_probe" else silence, quit_only) as settings:
        asyncio.run(run())


def test_deep_local_return_preserves_task_wakeup() -> None:
    isolated(f"import sys\nsys.path.insert(0, {str(Path(__file__).parent.parent)!r})\n"
             + inspect.cleandoc("""
        import asyncio
        from sqlaero import AsyncPool
        from tests._support.commands import acknowledge, checkout, quit_only
        from tests._support.loopback import capture

        def server(peer):
            acknowledge(peer, b"\\x0e")
            quit_only(peer)

        async def deep(conn, depth):
            if depth:
                await deep(conn, depth - 1)
            else:
                await conn.close()

        async def run(settings, depth):
            pool = AsyncPool(settings, max_size=1, acquire_timeout=0.1)
            held = await pool.acquire()
            task = asyncio.create_task(checkout(pool))
            await asyncio.sleep(0)
            assert pool.stats().waiting == 1
            try:
                await deep(held, depth)
            except RecursionError:
                # Only exhaustion before handoff is allowed. Unwind and
                # release the still-owned checkout at normal stack depth.
                assert not held.closed and pool.stats().waiting == 1, depth
                await held.close()

            # A timeout must not cancel the Task and mask a lost callback.
            done, _ = await asyncio.wait([task], timeout=2)
            if not done:
                print(depth, pool.stats(), flush=True)
                os._exit(4)
            received = task.result()
            assert pool.stats().acquires == 2 and await received.ping(), depth
            await received.close()
            await pool.close()
            stats = pool.stats()
            assert stats.total == stats.in_use == stats.waiting == 0, stats
            assert stats.timeouts == stats.cancellations == 0, stats

        def remaining(depth=0):
            try:
                return remaining(depth + 1)
            except RecursionError:
                return depth

        limit = remaining()
        for depth in (0, *(limit - margin for margin in range(17, 4, -1))):
            with capture(server) as settings:
                asyncio.run(run(settings, depth))
    """))


@pytest.mark.parametrize("followers", [1, 4])
@pytest.mark.internal_probe
def test_failed_warmup_collects_nonweak_followers(followers: int) -> None:
    isolated(f"count = {followers}\n" + inspect.cleandoc("""
        import asyncio, gc
        freed = []

        class Loop:
            __slots__ = ("link", "label")
            def __init__(self, label):
                self.label = label
            def __del__(self):
                freed.append(self.label)

        def abandon():
            loop = Loop("owner")
            asyncio._set_running_loop(loop)
            try:
                pool = sqlaero.AsyncPool(sqlaero.ConnectOptions(user="offline"), max_size=1)
                leader = pool._start(True)
                index, operation = leader.reserve()
                class Failure(Exception):
                    marker = Loop("failure")
                Failure.marker.link = [pool._start(True) for _ in range(count)]
                failure = Failure("dial")
                failure.add_note("retained")
                leader.failed(index, failure)
                assert pool.stats().connect_errors == 1
                assert len(Failure.marker.link) == count
            finally:
                asyncio._set_running_loop(None)

        abandon()
        gc.collect()
        gc.collect()
        assert sorted(freed) == ["failure", "owner"], freed
    """))


def test_idle_connection_collects_nonweak_loop() -> None:
    from tests._support.subprocess_runner import run_scripted_peer

    run_scripted_peer(inspect.cleandoc("""
        import asyncio, gc
        from sqlaero import AsyncPool
        from tests._support.loopback import capture
        from tests._support.commands import silence

        freed = []

        class Loop:
            __slots__ = ("pool", "driver")
            def __init__(self, driver):
                self.driver = driver
            def __getattr__(self, name):
                return getattr(self.driver, name)
            def __del__(self):
                freed.append("loop")

        async def exercise(loop):
            pool = loop.pool = AsyncPool(settings, max_size=1)
            conn = await pool.acquire()
            await conn.close()
            assert pool.stats().idle == pool.stats().total == 1

        def abandon():
            driver = asyncio.new_event_loop()
            loop = Loop(driver)
            try:
                driver.call_soon(asyncio._set_running_loop, loop)
                task = asyncio.Task(exercise(loop), loop=loop)
                task.add_done_callback(lambda done: driver.stop())
                driver.run_forever()
                task.result()
            finally:
                driver.close()

        with capture(silence) as settings:
            abandon()
            gc.collect()
            gc.collect()
            assert freed == ["loop"], freed
    """))


@pytest.mark.internal_probe
@pytest.mark.parametrize("case", ["before", "after", "exhaust", "mixed", "queued"])
def test_notification_confirmation(case: str) -> None:
    """Inject failure on both sides of completion and across scheduler handoff."""
    from tests._support.commands import quit_only

    success = case in ("before", "after")
    with capture(quit_only if success else silence) as settings:
        isolated(f"port = {settings.port}\ncase = {case!r}\n" + inspect.cleandoc("""
            import asyncio, sys, threading
            from sqlaero import _async_bridge as bridge
            from sqlaero.errors import InternalError

            failures = []
            sys.unraisablehook = lambda event: failures.append(event.exc_type)
            owner = threading.get_ident()

            class Loop(asyncio.SelectorEventLoop):
                armed = False
                rejected = 0

                def call_soon_threadsafe(self, callback, *args, **kwargs):
                    if self.armed and case == "mixed" and self.rejected < 2:
                        self.rejected += 1
                        raise MemoryError
                    return super().call_soon_threadsafe(callback, *args, **kwargs)

                def call_soon(self, callback, *args, **kwargs):
                    handle = super().call_soon(callback, *args, **kwargs)
                    if self.armed and case == "queued" and type(callback).__name__ == "RetryWake":
                        self.rejected += 1
                        raise MemoryError
                    return handle

            class Waiter(bridge._Waiter):
                calls = 0

                def set_result(self, value):
                    assert threading.get_ident() == owner
                    self.calls += 1
                    if case == "after" or (case == "before" and self.calls == 2):
                        super().set_result(value)
                    if case != "before" or self.calls == 1:
                        raise MemoryError

                def set_exception(self, error):
                    raise AssertionError("must terminate through the Future base class")

            async def run():
                settings = sqlaero.ConnectOptions(user="fixture", port=port,
                    ssl=sqlaero.SSL(mode="DISABLED"), operation_timeout=5)
                pool = sqlaero.AsyncPool(settings, max_size=1)
                for queue in (True, False):
                    if queue:
                        held = pool._start(False)
                        op = pool._start(False)
                    else:
                        request = pool._start(False)
                        op = request.dial()
                    waiter = Waiter(op)
                    failures.clear()
                    loop.rejected = 0
                    loop.armed = True
                    waiter.start()
                    if queue:
                        del held
                    try:
                        await asyncio.wait_for(waiter, 5)
                    except InternalError as error:
                        assert case in ("exhaust", "mixed", "queued") and error.code == 65547
                        assert pool.stats().connecting == pool.stats().waiting == 0
                    else:
                        assert case in ("before", "after")
                        result = op.deliver()
                        if queue:
                            del result
                        else:
                            conn = request.deliver(result)
                            await conn.close()
                    loop.armed = False
                    await asyncio.sleep(0)
                    expected = {"before": 2, "after": 1, "exhaust": 4, "mixed": 2, "queued": 1}
                    assert waiter.calls == expected[case], (case, queue, waiter.calls)
                    assert loop.rejected == {"mixed": 2, "queued": 1}.get(case, 0)
                    count = expected[case] - int(case == "before") + loop.rejected
                    if case == "mixed":
                        # Tokio post rejection is silent. Only a rejected Drain reports it.
                        count = expected[case] + int(not queue)
                    assert failures == [MemoryError] * count, (case, queue, failures)
                await pool.close()
                assert pool.stats().leaks == pool.stats().total == 0

            loop = Loop()
            asyncio.run(run(), loop_factory=lambda: loop)
        """))


@pytest.mark.internal_probe
def test_queue_wake_allocation_failure() -> None:
    """A consumed ready callback must settle its grant even if allocation fails."""
    from tests._support.subprocess_runner import native_probe

    native_probe(inspect.cleandoc("""
        import _testcapi
        import asyncio
        import gc
        check_import()
        from sqlaero import AsyncPool, ConnectOptions, _async_bridge as bridge
        from sqlaero.errors import InterfaceError, InternalError

        enable = _testcapi.set_nomemory
        disable = _testcapi.remove_mem_hooks
        errors = []
        failures = []

        class Loop(asyncio.SelectorEventLoop):
            def call_soon_threadsafe(self, callback, *args, **kwargs):
                if type(callback).__name__ != "RetryWake":
                    return super().call_soon_threadsafe(callback, *args, **kwargs)

                def invoke():
                    gc.collect()
                    try:
                        if not repost:
                            enable(offset, offset + 1)
                        callback()
                    finally:
                        disable()
                        if discard:
                            self.stop()
                        else:
                            self.invoked.set()

                return super().call_soon_threadsafe(invoke, *args, **kwargs)

        class RejectOnce(bridge._Waiter):
            attempts = 0

            def set_result(self, value):
                self.attempts += 1
                if self.attempts == 1:
                    raise LookupError
                super().set_result(value)

        def report(event):
            failures.append(event.exc_type)
            if event.exc_type is LookupError:
                # Start the sweep immediately before scheduling the retry.
                enable(offset, offset + 1)

        def grant_waiter():
            loop.invoked = asyncio.Event()
            pool = AsyncPool(ConnectOptions(user="offline"), max_size=1, acquire_timeout=None)
            held = pool._start(False)
            op = pool._start(False)
            waiter = (RejectOnce if repost else bridge._Waiter)(op)
            op.start(waiter)
            del held
            return pool, waiter

        async def exercise():
            pool, waiter = grant_waiter()
            op = waiter.operation
            await asyncio.wait_for(loop.invoked.wait(), 5)
            for _ in range(4):
                await asyncio.sleep(0)
            assert not errors and waiter.done(), (repost, offset, errors)
            if waiter.exception() is None:
                grant = op.deliver()
                assert grant is not None and pool.stats().connecting == 1
                del grant
            else:
                assert type(waiter.exception()) is InternalError
                assert waiter.exception().code == 65547
                assert pool.stats().cancellations == 1
            assert pool.stats().waiting == pool.stats().connecting == 0
            try:
                op.deliver()
            except InterfaceError as error:
                assert error.code == 65559
            else:
                raise AssertionError("duplicate grant")
            return pool, waiter

        sys.unraisablehook = report
        discard = False
        for repost in (False, True):
            failures.clear()
            outcomes = set()
            for offset in range(16):
                loop = Loop()
                loop.set_exception_handler(lambda _, ctx: errors.append(ctx.get("exception")))
                try:
                    pool, waiter = loop.run_until_complete(exercise())
                    outcomes.add(type(waiter.exception()))
                    cancellations = pool.stats().cancellations
                finally:
                    loop.close()
                gc.collect()
                assert not errors and pool.stats().total == 0
                waiter.operation.cancel()
                assert pool.stats().cancellations == cancellations
            assert MemoryError in failures and set(failures) <= {MemoryError, LookupError}
            assert type(None) in outcomes
            if repost:
                assert InternalError in outcomes

        # Keep the receiver alive while closing the loop before the retry.
        discard, repost, offset = True, False, 0
        loop = Loop()
        retained = []
        failures.clear()
        loop.call_soon(lambda: retained.append(grant_waiter()))
        loop.call_later(5, loop.stop)
        try:
            loop.run_forever()
            pool, waiter = retained.pop()
            assert failures == [MemoryError] and not waiter.done()
            assert pool.stats().connecting == 1
        finally:
            loop.close()
        gc.collect()
        assert pool.stats().connecting == pool.stats().waiting == 0
        assert pool.stats().cancellations == 1
        waiter.operation.cancel()
        assert pool.stats().cancellations == 1
    """))


def test_pool_bounds_and_deferred_transaction_state() -> None:
    from sqlaero import ConnectOptions
    from sqlaero.errors import InterfaceError

    async def run() -> None:
        settings = ConnectOptions(user="offline")
        pool = AsyncPool(settings)
        assert sum(item is settings for item in gc.get_referents(pool)) == 1
        assert pool.max_waiting == 1000
        assert AsyncPool(settings, max_waiting=None).max_waiting is None
        assert AsyncPool(settings, max_waiting=0).max_waiting == 0
        assert AsyncPool(settings, max_size=65535, max_waiting=65535).max_size == 65535
        with pytest.raises(ValueError):
            AsyncPool(settings, max_size=65536)
        with pytest.raises(ValueError):
            AsyncPool(settings, max_waiting=65536)
        await pool.close()
        scope = pool.transaction()
        with pytest.raises(InterfaceError) as failure:
            await scope.__aenter__()
        assert failure.value.code == 65559

    asyncio.run(run())


@pytest.mark.parametrize("control", [KeyboardInterrupt, SystemExit, asyncio.CancelledError, GeneratorExit])
@pytest.mark.parametrize("command", ["COMMIT", "ROLLBACK"])
def test_pool_transaction_reset_interruption(
    control: type[BaseException], command: str,
) -> None:
    def peer(sock: socket.socket) -> None:
        begin(sock)
        acknowledge(sock, b"\x03SET @dirty=1", 3)
        acknowledge(sock, b"\x03" + command.encode("ascii") + b" AND NO CHAIN NO RELEASE")
        silence(sock)

    async def run() -> None:
        pool = AsyncPool(settings.replace(database="fixture"), max_size=1)
        scope = pool.transaction()
        conn = await scope.__aenter__()
        await conn.cursor().execute("SET @dirty=1")
        primary = ValueError("business") if command == "ROLLBACK" else None
        exiting = scope.__aexit__(type(primary) if primary else None, primary, None)

        # Deliver the transaction reply, then interrupt RESET before dispatch.
        reply: asyncio.Future[None] = exiting.send(None)
        done, pending = await asyncio.wait([reply], timeout=3)
        assert done == {reply} and not pending
        reply.result()
        reset: asyncio.Future[None] = exiting.send(None)
        assert not reset.done()
        interruption = control("reset")
        with pytest.raises(control) as caught:
            exiting.throw(interruption)
        assert caught.value is interruption
        assert conn.closed
        stats = pool.stats()
        assert stats.total == stats.leaks == 0 and stats.discards == 1
        await pool.close()
        confirmations = [note for note in interruption.__notes__ if "confirmed" in note]
        assert len(confirmations) == 1 and confirmations[0].startswith(command)
        opposite = "ROLLBACK" if command == "COMMIT" else "COMMIT"
        assert all(opposite not in note for note in interruption.__notes__)

    with capture(peer, database=b"fixture") as settings:
        asyncio.run(run())


@pytest.mark.parametrize("control", [KeyboardInterrupt, SystemExit])
@pytest.mark.parametrize("scope", ["acquire", "connection", "transaction"])
def test_pool_scope_exit_control_flow(
    control: type[BaseException], scope: str, monkeypatch: pytest.MonkeyPatch,
) -> None:
    from importlib import import_module

    def peer(sock: socket.socket) -> None:
        begin(sock)
        silence(sock)

    async def run() -> None:
        bridge = import_module("sqlaero._async_bridge")
        pool = AsyncPool(settings, max_size=1)
        interruption = control("exit")

        def interrupt(waiter: asyncio.Future[None]) -> None:
            waiter.set_exception(interruption)

        if scope == "connection":
            manager = await pool.acquire()
        elif scope == "transaction":
            manager = pool.transaction()
        else:
            manager = pool.acquire()
        conn = None
        with pytest.raises(control) as caught:
            async with manager as conn:
                if scope != "transaction":
                    await conn.begin()
                monkeypatch.setattr(bridge._Waiter, "start", interrupt)
                raise ValueError("business")
        assert caught.value is interruption
        assert conn is not None and conn.closed
        assert pool.stats().total == pool.stats().leaks == 0
        await pool.close()

    with capture(peer) as settings:
        asyncio.run(run())


@pytest.mark.parametrize("control", [KeyboardInterrupt, SystemExit])
@pytest.mark.parametrize("business", [False, True])
def test_pool_close_prioritizes_control_flow(
    control: type[BaseException], business: bool, monkeypatch: pytest.MonkeyPatch,
) -> None:
    from importlib import import_module

    async def run() -> None:
        bridge = import_module("sqlaero._async_bridge")
        pool = AsyncPool(settings, min_size=3)
        interruption = control("first control")
        failures = iter([RuntimeError("earlier"), interruption, GeneratorExit("later")])

        async def fail(operation: object) -> None:
            raise next(failures)

        with pytest.raises(control) as caught:
            if business:
                async with pool:
                    monkeypatch.setattr(bridge, "_run", fail)
                    raise ValueError("business")
            else:
                await pool.open()
                monkeypatch.setattr(bridge, "_run", fail)
                await pool.close()
        assert caught.value is interruption
        expected = ["earlier", "later"]
        if business:
            expected.insert(0, "business")
        assert all(label in note for label, note in zip(expected, interruption.__notes__, strict=True))
        assert pool.closed and pool.stats().total == 0

    with capture(silence, silence, silence) as settings:
        asyncio.run(run())


@pytest.mark.parametrize("business", [False, True])
def test_close_preserves_ordered_local_failures(business: bool) -> None:
    from importlib import import_module
    from unittest.mock import patch

    async def run() -> None:
        bridge = import_module("sqlaero._async_bridge")
        pool = AsyncPool(settings, min_size=2)
        await pool.open()
        failures = [TimeoutError("first"), MemoryError("second")]
        calls = iter(failures)
        primary = ValueError("body")

        async def fail(operation: object) -> None:
            raise next(calls)

        with patch.object(bridge, "_run", fail):
            if business:
                await pool.__aexit__(ValueError, primary, None)
                assert len(primary.__notes__) == 2
                assert all("pool.close" in note for note in primary.__notes__)
                assert "first" in primary.__notes__[0] and "second" in primary.__notes__[1]
            else:
                with pytest.raises(TimeoutError) as failure:
                    await pool.close()
                assert failure.value is failures[0]
                assert len(failure.value.__notes__) == 1
                assert "second" in failure.value.__notes__[0]
        assert pool.closed and pool.stats().total == 0

    with capture(silence, silence) as settings:
        asyncio.run(run())


def test_open_rejects_follower_at_acquire_limit() -> None:
    from threading import Event

    started = Event()

    def stalled(peer: socket.socket) -> None:
        started.set()
        silence(peer)

    async def run() -> None:
        pool = AsyncPool(settings, max_waiting=1)
        opening = asyncio.create_task(pool.open())
        await wait_until(started.is_set)
        waiting = asyncio.create_task(checkout(pool))
        await wait_until(lambda: pool.stats().waiting == 1)
        with pytest.raises(OperationalError) as failure:
            await pool.open()
        assert failure.value.code == 65558
        assert pool.stats().waiting == pool.stats().rejections == 1
        for task in (waiting, opening):
            task.cancel()
            with pytest.raises(asyncio.CancelledError):
                await task
        assert pool.stats().total == pool.stats().waiting == 0
        await pool.close()

    with capture(stalled, raw=True) as settings:
        asyncio.run(run())


@pytest.mark.parametrize("cause", ["factory", "parent", "child"])
def test_close_preserves_completed_failure_on_interruption(cause: str) -> None:
    from importlib import import_module
    from unittest.mock import patch

    async def run() -> None:
        loop = asyncio.get_running_loop()
        bridge = import_module("sqlaero._async_bridge")
        pool = AsyncPool(settings, min_size=2)
        await pool.open()
        first = MemoryError("completed")
        factory_error = RecursionError("factory")
        calls = 0
        pending = asyncio.Event()

        async def fail(operation: object) -> None:
            nonlocal calls
            calls += 1
            if calls == 1:
                if cause == "child":
                    raise asyncio.CancelledError("child")
                raise first
            if cause == "child":
                raise first
            pending.set()
            await asyncio.Future[None]()

        with patch.object(bridge, "_run", fail):
            if cause == "factory":
                original = asyncio.create_task

                def submit(job: Any) -> asyncio.Task[Any]:
                    if calls:
                        raise factory_error
                    return original(job)

                previous = loop.get_task_factory()
                loop.set_task_factory(asyncio.eager_task_factory)
                try:
                    with patch.object(asyncio, "create_task", submit), pytest.raises(RecursionError) as error:
                        await pool.close()
                    assert error.value is factory_error
                    primary = error.value
                finally:
                    loop.set_task_factory(previous)
            else:
                closing = asyncio.create_task(pool.close())
                if cause == "parent":
                    await asyncio.wait_for(pending.wait(), 3)
                    closing.cancel("parent")
                with pytest.raises(asyncio.CancelledError) as cancelled:
                    await closing
                assert cancelled.value.args == (cause,)
                primary = cancelled.value
            assert len(primary.__notes__) == 1 and "completed" in primary.__notes__[0]
            assert pool.stats().cancellations == int(cause == "parent")
            assert pool.closed and pool.stats().total == 0

    with capture(silence, silence) as settings:
        asyncio.run(run())


def test_late_close_failure_reaches_loop_handler() -> None:
    from importlib import import_module
    from unittest.mock import patch

    async def run() -> None:
        loop = asyncio.get_running_loop()
        bridge = import_module("sqlaero._async_bridge")
        pool = AsyncPool(settings)
        await pool.open()
        started = asyncio.Event()
        release = asyncio.Event()
        reported: asyncio.Future[BaseException] = loop.create_future()
        failure = MemoryError("late")

        async def delayed(operation: object) -> None:
            started.set()
            try:
                await asyncio.Future[None]()
            except asyncio.CancelledError:
                await release.wait()
                raise failure

        previous = loop.get_exception_handler()
        loop.set_exception_handler(lambda _, context: reported.set_result(context["exception"]))
        try:
            with patch.object(bridge, "_run", delayed):
                closing = asyncio.create_task(pool.close())
                await asyncio.wait_for(started.wait(), 3)
                closing.cancel()
                with pytest.raises(asyncio.CancelledError):
                    await asyncio.wait_for(closing, 3)
                assert pool.closed and pool.stats().total == 0
                release.set()
                assert await asyncio.wait_for(reported, 3) is failure
        finally:
            release.set()
            loop.set_exception_handler(previous)

    with capture(silence) as settings:
        asyncio.run(run())
