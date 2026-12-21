"""Loopback tests for the private event-loop and native request boundary."""

import asyncio
from collections.abc import AsyncGenerator, AsyncIterator
from contextlib import asynccontextmanager
import gc
from importlib import import_module
import inspect
import pickle
import subprocess
import sys
from typing import Any
import weakref

import pytest
from sqlaero import CustomEscape
from sqlaero.errors import InterfaceError, SQLAeroErrorCode

bridge: Any = import_module("sqlaero._async_bridge")
native: Any = import_module("sqlaero._sqlaero")
SQL = "INSERT t VALUES (%s)"
OK = bytes([7, 0, 0, 1, 0, 0, 0, 2, 0, 0, 0])


@asynccontextmanager
async def listener(*, hold: bool = False) -> AsyncGenerator[tuple[int, list[bytes], asyncio.Event]]:
    packets: list[bytes] = []
    closed = asyncio.Event()

    async def serve(reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
        try:
            while header := await reader.readexactly(4):
                packets.append(await reader.readexactly(int.from_bytes(header[:3], "little")))
                if hold:
                    continue
                writer.write(OK)
                await writer.drain()
        except asyncio.IncompleteReadError as error:
            assert not error.partial
        finally:
            writer.close()
            await writer.wait_closed()
            closed.set()

    async with await asyncio.start_server(serve, "127.0.0.1", 0) as server:
        try:
            yield server.sockets[0].getsockname()[1], packets, closed
        finally:
            # Let the loop dispatch an accepted socket even if the peer was
            # closed immediately after connect, before the first command.
            await asyncio.wait_for(closed.wait(), 2)
            server.close()
            server.close_clients()
            await server.wait_closed()


def test_bound_loop_identity_and_local_completion() -> None:
    async def bind() -> Any:
        owner = bridge._BoundLoop()
        assert await bridge._local(owner, 17) == 17
        return owner

    owner = asyncio.run(bind())
    for check in (owner.check, lambda: asyncio.run(bridge._local(owner))):
        with pytest.raises(InterfaceError) as error:
            check()
        assert error.value.code == SQLAeroErrorCode.ASYNC_EVENT_LOOP == 65560


def test_strong_fallback_is_collectible() -> None:
    class Sentinel:
        pass

    class Loop:
        __slots__ = ("owner", "sentinel")
        owner: Any
        sentinel: Sentinel

    low: Any = import_module("_asyncio")
    loop = Loop()
    loop.sentinel = Sentinel()
    ref = weakref.ref(loop.sentinel)
    low._set_running_loop(loop)
    try:
        loop.owner = bridge._BoundLoop()
        loop.owner.check()
    finally:
        low._set_running_loop(None)
    del loop
    gc.collect()
    assert ref() is None


def test_pre_attach_cancel_and_reuse() -> None:
    def cancel(_: int) -> str:
        task = asyncio.current_task()
        assert task is not None
        task.cancel("local")
        return "1"

    async def run() -> None:
        async with listener() as (port, packets, _):
            async with bridge._acquire(port) as peer:
                with pytest.raises(asyncio.CancelledError) as error:
                    await bridge._execute(peer, "SELECT %s", (CustomEscape(1, cancel),))
                assert error.value.args == ("local",)
                assert peer.state()[:4] == (True, False, False, 0)
                await bridge._execute(peer, "SELECT 2")
                assert packets == [b"\x03SELECT 2"]

    asyncio.run(run())


def test_acquire_once_and_warning() -> None:
    async def run() -> None:
        async with listener() as (port, _, _):
            acquisition = bridge._acquire(port)
            assert repr(acquisition) == "_AsyncAcquire(...)"
            with pytest.raises(TypeError):
                pickle.dumps(acquisition)
            peer = await acquisition
            peer.close()
            with pytest.raises(InterfaceError):
                await acquisition
            with pytest.raises(InterfaceError):
                await acquisition.__aenter__()
        async with listener() as (port, _, _):
            second = bridge._acquire(port)
            async with second:
                with pytest.raises(InterfaceError):
                    await second

    with pytest.warns(RuntimeWarning, match="unconsumed"):
        unused = bridge._acquire(1)
        del unused
        gc.collect()
    asyncio.run(run())


def test_exit_suppresses_unused_warning() -> None:
    result = subprocess.run(
        [sys.executable, "-I", "-B", "-Walways", "-c",
         "from sqlaero import _async_bridge as b, _sqlaero as n; "
         "item=b._acquire(1); assert n._async_exit_test(); del item"],
        capture_output=True, text=True, timeout=10, check=True,
    )
    assert "RuntimeWarning" not in result.stderr


def test_cancel_between_notification_and_enter(monkeypatch: pytest.MonkeyPatch) -> None:
    async def run() -> None:
        async with listener() as (port, packets, closed):
            wake = bridge._Waiter._wake

            def cancel(waiter: Any) -> None:
                wake(waiter)
                task.cancel("unclaimed")

            monkeypatch.setattr(bridge._Waiter, "_wake", cancel)
            task = asyncio.create_task(bridge._acquire(port).__aenter__())
            with pytest.raises(asyncio.CancelledError, match="unclaimed"):
                await task
            await asyncio.wait_for(closed.wait(), 2)
            assert packets == []

    asyncio.run(run())


def test_callback_guards() -> None:
    async def convert(_: int) -> str:
        raise AssertionError("must not run")

    class AsyncCall:
        async def __call__(self, value: int) -> str:
            return await convert(value)

    coroutine = convert(1)
    def unexpected(_: int) -> Any:
        return coroutine

    for callback in (convert, AsyncCall(), unexpected):
        wrapper = native.CustomEscape(1, callback)
        with pytest.raises(TypeError, match="synchronous|coroutine"):
            native._bind_sql("SELECT %s", (wrapper,))
    assert inspect.getcoroutinestate(coroutine) == inspect.CORO_CLOSED

    async def items() -> AsyncIterator[int]:
        yield 1

    with pytest.raises(TypeError, match="AsyncIterable"):
        native._AsyncBatch(native._scalar_types, SQL, items(), True, False, 5000)


@pytest.mark.parametrize("charset", ["utf8mb4", "latin1"])
def test_pending_row_context(charset: str) -> None:
    calls: list[str] = []

    def quote(value: str) -> str:
        calls.append(value)
        return "'" + value + "'"

    async def run() -> None:
        first = b"\x03INSERT t VALUES ('\xc3\xa9')"
        second = first if charset == "utf8mb4" else b"\x03INSERT t VALUES ('\xe9')"
        item = CustomEscape("é", quote)
        async with listener() as (port, packets, _):
            async with bridge._acquire(port) as peer:
                assert await bridge._executemany(
                    peer, SQL, [item, item], limit=len(first), change_charset=charset,
                ) == 2
                assert packets == [first, second]
                assert peer.state()[5:7] == (2, 2)
                assert calls == ["é", "é"]

    asyncio.run(run())


@pytest.mark.parametrize("provider", ["numpy", "pyarrow", "pandas", "polars"])
def test_native_rollover(provider: str) -> None:
    module: Any = import_module(provider)
    values = [1, 2, 3, 4]
    if provider == "pyarrow":
        source = module.chunked_array([[1, 2], [3], [4]])
    elif provider == "numpy":
        source = module.array(values)
    else:
        source = module.Series(values)

    async def run(data: Any) -> None:
        expected = [f"\x03INSERT t VALUES ({value})".encode() for value in values]
        async with listener() as (port, packets, _):
            async with bridge._acquire(port) as peer:
                await bridge._executemany(peer, SQL, data, limit=len(expected[0]))
                assert packets == expected

    ref = weakref.ref(source)
    asyncio.run(run(source))
    del source
    gc.collect()
    assert ref() is None


def test_pending_cancel_stops_before_third_conversion() -> None:
    calls: list[int] = []

    def convert(value: int) -> str:
        calls.append(value)
        return str(value)

    def stop(count: int) -> None:
        assert count == 1
        task = asyncio.current_task()
        assert task is not None
        task.cancel("prefix")

    async def run() -> None:
        async with listener() as (port, packets, _):
            async with bridge._acquire(port) as peer:
                data = [CustomEscape(value, convert) for value in (1, 2, 3)]
                expected = b"\x03INSERT t VALUES (1)"
                with pytest.raises(asyncio.CancelledError, match="prefix"):
                    await bridge._executemany(
                        peer, SQL, data, limit=len(expected), confirmed=stop,
                    )
                assert calls == [1, 2]
                assert packets == [expected]
                assert peer.state()[5:7] == (1, 1)

    asyncio.run(run())


@pytest.mark.parametrize("stream", [True, False])
def test_cancel_before_first_write_settles_once(stream: bool) -> None:
    async def run() -> None:
        async with listener() as (port, packets, _):
            async with bridge._acquire(port) as peer:
                peer.queue_slot()
                task = asyncio.create_task(
                    bridge._execute(peer, "SET @x=1", stream=stream, cut=1)
                )
                async with asyncio.timeout(2):
                    while not peer.state()[-1]:
                        await asyncio.sleep(0)
                task.cancel("cut")
                assert peer.pool_state() == (0, 1)
                assert peer.state()[3:5] == (1, True)
                with pytest.raises(asyncio.CancelledError, match="cut"):
                    await task
                peer.release_cut()
                assert peer.state()[3:5] == (1, True)
                await bridge._execute(peer, "SELECT 2")
                assert packets == [b"\x03SELECT 2"]

    asyncio.run(run())


def test_arrow_export_and_release() -> None:
    pa: Any = import_module("pyarrow")

    async def run() -> None:
        async with listener() as (port, packets, _):
            async with bridge._acquire(port) as peer:
                origin = native._async_arrow_counts()
                data = pa.chunked_array([[1, 2], [3], [4]])
                ref = weakref.ref(data)
                await bridge._executemany(peer, SQL, data, limit=20, change_charset="latin1")
                assert len(packets) == 4
                exported, pulled, dropped = native._async_arrow_counts()
                assert (exported-origin[0], pulled-origin[1], dropped-origin[2]) == (1, 3, 1)
                del data
                gc.collect()
                assert ref() is None

    asyncio.run(run())


def test_sent_cancel_precedes_delayed_drop() -> None:
    async def run() -> None:
        async with listener(hold=True) as (port, packets, _):
            async with bridge._acquire(port) as peer:
                peer.queue_slot()
                task = asyncio.create_task(bridge._execute(peer, "SET @x=1", cut=3))
                async with asyncio.timeout(2):
                    while not peer.state()[-1] or not packets:
                        await asyncio.sleep(0)
                task.cancel("read")
                assert peer.pool_state() == (0, 1)
                assert peer.state() == (False, False, False, 1, False, 0, 0, True)
                with pytest.raises(asyncio.CancelledError, match="read"):
                    await task
                peer.release_cut()
                assert peer.state()[3:5] == (1, False)
                assert packets == [b"\x03SET @x=1"]

    asyncio.run(run())


def test_later_attach_cancel_and_reuse() -> None:
    calls: list[int] = []

    def convert(value: int) -> str:
        calls.append(value)
        if value == 3:
            task = asyncio.current_task()
            assert task is not None
            task.cancel("local")
        return str(value)

    async def run() -> None:
        async with listener() as (port, packets, _):
            async with bridge._acquire(port) as peer:
                data = [CustomEscape(value, convert) for value in (1, 2, 3)]
                with pytest.raises(asyncio.CancelledError, match="local"):
                    await bridge._executemany(peer, SQL, data, limit=20)
                assert calls == [1, 2, 3]
                assert peer.state()[5:7] == (1, 1)
                await bridge._execute(peer, "SELECT 1")
                assert packets == [b"\x03INSERT t VALUES (1)", b"\x03SELECT 1"]

    asyncio.run(run())


def test_cancelled_arrow_releases_before_gc() -> None:
    pa: Any = import_module("pyarrow")

    async def run() -> None:
        async with listener(hold=True) as (port, packets, _):
            async with bridge._acquire(port) as peer:
                start = native._async_arrow_counts()
                data = pa.chunked_array([[1, 2], [3], [4]])
                task = asyncio.create_task(bridge._executemany(peer, SQL, data, limit=20))
                async with asyncio.timeout(2):
                    while not packets:
                        await asyncio.sleep(0)
                task.cancel("stop")
                with pytest.raises(asyncio.CancelledError, match="stop"):
                    await task
                exported, pulled, dropped = native._async_arrow_counts()
                assert (exported - start[0], pulled - start[1], dropped - start[2]) == (1, 1, 1)

    asyncio.run(run())


@pytest.mark.parametrize("provider", ["pyarrow", "pandas", "polars"])
def test_table_stream_survives_column_rollover(provider: str) -> None:
    module: Any = import_module(provider)
    pa: Any = import_module("pyarrow")
    numbers = [1, 2, 3, 4]
    chunks = pa.chunked_array([[1, 2], [3], [4]])
    if provider == "pyarrow":
        data = pa.table({"a": chunks, "b": chunks})
    elif provider == "pandas":
        data = module.DataFrame({
            "a": module.Series(chunks, dtype="int64[pyarrow]"),
            "b": module.Series(numbers, dtype="Int64"),
        })
    else:
        data = module.DataFrame({
            "a": module.Series(numbers),
            "b": module.Series(numbers, dtype=module.Object),
        })

    async def run() -> None:
        expected = [f"\x03INSERT t VALUES ({i},{i})".encode() for i in numbers]
        async with listener() as (port, packets, _):
            async with bridge._acquire(port) as peer:
                start = native._async_arrow_counts()
                await bridge._executemany(
                    peer, "INSERT t VALUES (%s,%s)", data, limit=len(expected[0]),
                )
                assert packets == expected
                exported, pulled, dropped = native._async_arrow_counts()
                assert (exported - start[0], dropped - start[2]) == (1, 1)
                assert pulled - start[1] == (1 if provider == "polars" else 3)

    asyncio.run(run())
