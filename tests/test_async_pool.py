"""Async pool lifecycle, queue order and process ownership."""

import asyncio
import gc
import inspect
import os
from pathlib import Path

import pytest
from sqlaero import AsyncConnection, AsyncPool
from sqlaero.errors import OperationalError, OperationalTimeoutError
from test_async_cancellation_matrix import capture, checkout, silence, wait_until
from test_async_runtime import isolated
from test_pool import options
from test_public_connection import requires_mysql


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
                        acquire_timeout=30, max_idle_time=600, max_lifetime=3600, max_waiting=None)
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
        sys.path.insert(0, {str(Path(__file__).parent)!r})
        from test_pool import options
        pool = sqlaero.AsyncPool(options({label!r}), min_size=2, max_size=2)

        async def child(old):
            assert old.closed and pool.stats().total == 0
            with pytest.raises(sqlaero.errors.InterfaceError) as caught:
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


@requires_mysql
@pytest.mark.parametrize("label", ["84", "97"])
@pytest.mark.parametrize("mode", ["cancel", "closed", "transient"])
def test_pool_notification_batch(label: str, mode: str) -> None:
    isolated(f"label = {label!r}\nmode = {mode!r}\n"
             f"import sys\nsys.path.insert(0, {str(Path(__file__).parent)!r})\n"
             + inspect.cleandoc("""
        import asyncio
        import threading
        from sqlaero import _async_bridge as bridge
        from test_pool import options

        settings = options(label)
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
            # Native command tag 9 is COM_PING. Hold only the first post.
            waiters = [bridge._Waiter(conn._operation(9, None)) for conn in connections]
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
                loop.close()
                release.set()
                assert reported.wait(5)
                assert native._async_exit_test()
                assert info()["exiting"] and not info()["initialized"]
                assert len(failures) == 1 and isinstance(failures[0], RuntimeError), failures
        finally:
            release.set()
            loop.close()
    """))


@requires_mysql
@pytest.mark.parametrize("label", ["84", "97"])
@pytest.mark.parametrize("size", [1, 4, 5, 32, 33])
def test_pool_notification_batch_size(label: str, size: int) -> None:
    isolated(f"label = {label!r}\nsize = {size}\n"
             f"import sys\nsys.path.insert(0, {str(Path(__file__).parent)!r})\n"
             + inspect.cleandoc("""
        import asyncio
        import threading
        import time
        from sqlaero import _async_bridge as bridge
        from test_pool import options

        lock = threading.Lock()
        submitted = threading.Event()
        posts = []
        wakes = {"Drain": [], "method": []}

        class Waiter(bridge._Waiter):
            def _wake(self):
                with lock:
                    wakes[loop.current].append(self)
                super()._wake()

        class Loop(asyncio.SelectorEventLoop):
            intercept = False
            current = None

            def call_soon_threadsafe(self, callback, *args, **kwargs):
                if not self.intercept:
                    return super().call_soon_threadsafe(callback, *args, **kwargs)
                kind = type(callback).__name__
                if kind == "method":
                    assert callback.__func__ is Waiter._wake
                    assert callback.__self__ in group

                def observe(*args):
                    self.current = kind
                    try:
                        callback(*args)
                    finally:
                        self.current = None

                handle = super().call_soon_threadsafe(observe, *args, **kwargs)
                with lock:
                    posts.append(kind)
                    if "Drain" in posts and (size != 33 or "method" in posts):
                        submitted.set()
                return handle

        loop = Loop()
        group = set()

        async def exercise():
            pool = sqlaero.AsyncPool(options(label), max_size=size)
            connections = [await pool.acquire() for _ in range(size)]
            waiters = [Waiter(conn._operation(9, None)) for conn in connections]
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
                # Settlement precedes enqueue. Merged entries have no separate post.
                time.sleep(0.005)
            await asyncio.wait_for(asyncio.gather(*waiters), 5)
            loop.intercept = False
            with lock:
                drained = set(wakes["Drain"])
                overflow = set(wakes["method"])
                assert len(drained) == len(wakes["Drain"]) == min(size, 32)
                assert len(overflow) == len(wakes["method"]) == size - len(drained)
                assert drained.isdisjoint(overflow)
                assert drained | overflow == group
                if size == 33:
                    assert sorted(posts) == ["Drain", "method"], posts
                else:
                    assert posts == ["Drain"], posts
            for waiter in waiters:
                assert waiter.operation.deliver() is True
            await asyncio.gather(*(conn.close() for conn in connections))
            await pool.close()
            assert pool.stats().leaks == pool.stats().total == 0

        asyncio.run(exercise(), loop_factory=lambda: loop)
    """))


@requires_mysql
@pytest.mark.parametrize("label", ["84", "97"])
@pytest.mark.parametrize("mode", ["late", "drop"])
def test_pool_notification_batch_handle(label: str, mode: str) -> None:
    isolated(f"label = {label!r}\nmode = {mode!r}\n"
             f"import sys\nsys.path.insert(0, {str(Path(__file__).parent)!r})\n"
             + inspect.cleandoc("""
        import asyncio
        import gc
        import threading
        import weakref
        from sqlaero import _async_bridge as bridge
        from test_pool import options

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
        pool = sqlaero.AsyncPool(options(label), max_size=2)

        async def exercise():
            connections = [await pool.acquire() for _ in range(2)]
            first, second = [Waiter(conn._operation(9, None)) for conn in connections]
            loop.intercept = True
            first.start()
            assert queued.wait(5)
            if mode == "drop":
                loop.stop()
                return connections, first, second
            assert posts == ["Drain", "method"]
            queued.clear()
            # Run between the stale Handle and the new Drain.
            snapshots = []
            loop.call_soon(lambda: snapshots.append(wakes.copy()))
            second.start()
            assert queued.wait(5)
            loop.intercept = False
            await asyncio.wait_for(asyncio.gather(first, second), 5)
            assert posts == ["Drain", "method", "Drain"]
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
