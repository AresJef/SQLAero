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
