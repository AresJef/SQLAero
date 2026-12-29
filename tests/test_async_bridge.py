"""Loopback tests for the private event-loop and native request boundary."""

import asyncio
import builtins
from collections.abc import AsyncGenerator, AsyncIterator, Coroutine
from contextlib import asynccontextmanager
from datetime import datetime, timedelta, tzinfo
from functools import partial
import gc
from importlib import import_module
import inspect
import pickle
import socket
import subprocess
import sys
from typing import Any
from unittest.mock import Mock
import weakref

import pytest
from sqlaero import AsyncPool, ConnectOptions, CustomEscape, aconnect
from sqlaero.errors import InterfaceError, SQLAeroErrorCode
from sqlaero.retry import Retry, RetryRule
from tests._support.commands import acknowledge, begin, quit_only
from tests._support import async_probe
from tests._support.loopback import capture, endpoint
from tests._support.wire import receive

bridge: Any = import_module("sqlaero._async_bridge")
native: Any = import_module("sqlaero._sqlaero")
SQL = "INSERT t VALUES (%s)"
OK = bytes([7, 0, 0, 1, 0, 0, 0, 2, 0, 0, 0])


@asynccontextmanager
async def listener(*, hold: bool = False) -> AsyncGenerator[tuple[int, list[bytes], asyncio.Event]]:
    packets: list[bytes] = []
    closed = asyncio.Event()

    tasks: list[asyncio.Task[None]] = []

    async def serve(reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
        try:
            while True:
                try:
                    header = await reader.readexactly(4)
                except asyncio.IncompleteReadError as error:
                    if error.partial:
                        raise
                    break
                assert header[3] == 0
                packets.append(await reader.readexactly(int.from_bytes(header[:3], "little")))
                if hold:
                    continue
                writer.write(OK)
                await writer.drain()
        finally:
            writer.close()
            try:
                await writer.wait_closed()
            finally:
                closed.set()

    def accept(reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
        tasks.append(asyncio.create_task(serve(reader, writer)))

    async with await asyncio.start_server(accept, "127.0.0.1", 0) as server:
        try:
            yield server.sockets[0].getsockname()[1], packets, closed
        finally:
            # Let the loop dispatch an accepted socket even if the peer was
            # closed immediately after connect, before the first command.
            try:
                await asyncio.wait_for(closed.wait(), 2)
            finally:
                server.close()
                server.close_clients()
                await server.wait_closed()
                results = await asyncio.gather(*tasks, return_exceptions=True)
                for result in results:
                    if isinstance(result, BaseException):
                        raise result


@pytest.mark.internal_probe
def test_bound_loop_identity_and_local_completion() -> None:
    async def bind() -> Any:
        owner = bridge._BoundLoop()
        assert await async_probe._local(owner, 17) == 17
        return owner

    owner = asyncio.run(bind())
    for check in (owner.check, lambda: asyncio.run(async_probe._local(owner))):
        with pytest.raises(InterfaceError) as error:
            check()
        assert error.value.code == SQLAeroErrorCode.ASYNC_EVENT_LOOP == 65560


@pytest.mark.internal_probe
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


@pytest.mark.internal_probe
def test_pre_attach_cancel_and_reuse() -> None:
    def cancel(_: int) -> str:
        task = asyncio.current_task()
        assert task is not None
        task.cancel("local")
        return "1"

    async def run() -> None:
        async with listener() as (port, packets, _):
            async with async_probe._acquire(port) as peer:
                with pytest.raises(asyncio.CancelledError) as error:
                    await async_probe._execute(peer, "SELECT %s", (CustomEscape(1, cancel),))
                assert error.value.args == ("local",)
                assert peer.state()[:4] == (True, False, False, 0)
                await async_probe._execute(peer, "SELECT 2")
                assert packets == [b"\x03SELECT 2"]

    asyncio.run(run())


@pytest.mark.internal_probe
def test_acquire_once_and_warning() -> None:
    async def run() -> None:
        async with listener() as (port, _, _):
            acquisition = async_probe._acquire(port)
            assert repr(acquisition) == "_AsyncAcquire(...)"
            with pytest.raises(TypeError) as caught:
                pickle.dumps(acquisition)
            assert caught.value.args == (f"{type(acquisition).__name__} objects cannot be pickled",)
            peer = await acquisition
            peer.close()
            with pytest.raises(InterfaceError):
                await acquisition
            with pytest.raises(InterfaceError):
                await acquisition.__aenter__()
        async with listener() as (port, _, _):
            second = async_probe._acquire(port)
            async with second:
                with pytest.raises(InterfaceError):
                    await second

    with pytest.warns(RuntimeWarning, match="unconsumed"):
        unused = async_probe._acquire(1)
        del unused
        gc.collect()
    asyncio.run(run())


@pytest.mark.internal_probe
def test_exit_suppresses_unused_warning() -> None:
    result = subprocess.run(
        [sys.executable, "-I", "-B", "-Walways", "-c",
         "from sqlaero import aconnect, _sqlaero as n; "
         "item=aconnect(user='unused'); assert n._async_exit_test(); del item"],
        capture_output=True, text=True, timeout=10, check=True,
    )
    assert "RuntimeWarning" not in result.stderr


@pytest.mark.internal_probe
def test_cancel_between_notification_and_enter(monkeypatch: pytest.MonkeyPatch) -> None:
    async def run() -> None:
        async with listener() as (port, packets, closed):
            wake = bridge._Waiter._wake

            def cancel(waiter: Any) -> None:
                wake(waiter)
                task.cancel("unclaimed")

            monkeypatch.setattr(bridge._Waiter, "_wake", cancel)
            task = asyncio.create_task(async_probe._acquire(port).__aenter__())
            with pytest.raises(asyncio.CancelledError, match="unclaimed"):
                await task
            await asyncio.wait_for(closed.wait(), 2)
            assert packets == []

    asyncio.run(run())


@pytest.mark.internal_probe
def test_callback_guards() -> None:
    async def convert(_: int) -> str:
        raise AssertionError("must not run")

    class AsyncCall:
        async def __call__(self, value: int) -> str:
            return await convert(value)

    coroutine = convert(1)
    def unexpected(_: int) -> Any:
        return coroutine

    instance = AsyncCall()
    for callback in (convert, instance, instance.__call__, partial(convert)):
        wrapper = native.CustomEscape(1, callback)
        with pytest.raises(TypeError, match="synchronous"):
            native._bind_sql("SELECT %s", (wrapper,))
    with pytest.raises(TypeError, match="coroutine"):
        native._bind_sql("SELECT %s", (native.CustomEscape(1, unexpected),))
    assert inspect.getcoroutinestate(coroutine) == inspect.CORO_CLOSED

    async def items() -> AsyncIterator[int]:
        yield 1

    with pytest.raises(TypeError, match="AsyncIterable"):
        native._AsyncBatch(native._scalar_types, SQL, items(), True, False, 5000)


@pytest.mark.parametrize("charset", ["utf8mb4", "latin1"])
@pytest.mark.internal_probe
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
            async with async_probe._acquire(port) as peer:
                assert await async_probe._executemany(
                    peer, SQL, [item, item], limit=len(first), change_charset=charset,
                ) == 2
                assert packets == [first, second]
                assert peer.state()[5:7] == (2, 2)
                assert calls == ["é", "é"]

    asyncio.run(run())


@pytest.mark.optional_provider
@pytest.mark.parametrize("provider", ["numpy", "pyarrow", "pandas", "polars"])
@pytest.mark.internal_probe
def test_native_rollover(provider: str) -> None:
    module: Any = (
        pytest.importorskip(provider) if provider in ("pyarrow", "polars")
        else import_module(provider)
    )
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
            async with async_probe._acquire(port) as peer:
                await async_probe._executemany(peer, SQL, data, limit=len(expected[0]))
                assert packets == expected

    ref = weakref.ref(source)
    asyncio.run(run(source))
    del source
    gc.collect()
    assert ref() is None


async def rollover(
    source: object, expected: list[bytes], *, change: bool = False,
    observe: list[object] | None = None,
) -> None:
    ends: list[int] = []
    async with endpoint() as (port, reader, accepted):
        async with async_probe._acquire(port) as peer:
            writer = await accepted
            task = asyncio.create_task(async_probe._executemany(
                peer, SQL, source, limit=len(expected[0]), confirmed=ends.append,
                change_charset="latin1" if change else None,
            ))
            for index, payload in enumerate(expected):
                assert await receive(reader) == payload
                assert ends == list(range(1, index + 1))
                if index == 0 and observe is not None:
                    driver: Any = task.get_coro()
                    batch = driver.cr_await.cr_frame.f_locals["batch"]
                    observe.extend(
                        item for item in gc.get_referents(batch)
                        if type(item).__name__ == "PyCapsule"
                    )
                    del batch, driver
                writer.write(OK)
            assert await task == len(expected)
            assert ends == list(range(1, len(expected) + 1))
            assert peer.state()[5:7] == (len(expected), len(expected))
        assert await reader.read() == b""


@pytest.mark.internal_probe
def test_replay_and_cancel() -> None:
    calls: list[str] = []

    def quote(value: str) -> str:
        calls.append(value)
        return "'" + value + "'"

    first = b"\x03INSERT t VALUES ('\xc3\xa9')"
    second = b"\x03INSERT t VALUES ('\xe9')"
    item = CustomEscape("é", quote)
    asyncio.run(rollover([item, item], [first, second], change=True))
    assert calls == ["é", "é"]
    calls.clear()

    async def run() -> None:
        async with endpoint() as (port, reader, accepted):
            async with async_probe._acquire(port) as peer:
                def stop(end: int) -> None:
                    assert end == 1
                    assert calls == ["é", "é"]
                    task = asyncio.current_task()
                    assert task is not None
                    task.cancel("local")

                task = asyncio.create_task(async_probe._executemany(
                    peer, SQL, [item] * 3, limit=len(first), confirmed=stop,
                ))
                assert await receive(reader) == first
                (await accepted).write(OK)
                with pytest.raises(asyncio.CancelledError, match="local"):
                    await task
                assert calls == ["é", "é"]
                assert peer.state()[5:7] == (1, 1)
            assert await reader.read() == b""

    asyncio.run(run())


@pytest.mark.internal_probe
def test_timezone_and_binary() -> None:
    class Zone(tzinfo):
        calls = 0

        def utcoffset(self, dt: datetime | None) -> timedelta:
            self.calls += 1
            return timedelta(hours=1)

    zone = Zone()
    value = datetime(2024, 1, 2, 3, 4, 5, tzinfo=zone)
    asyncio.run(rollover([value] * 3, [b"\x03INSERT t VALUES ('2024-01-02 02:04:05')"] * 3))
    assert zone.calls == 3
    source = bytes(range(256)) * 1025
    payload = b"\x03INSERT t VALUES (CAST(X'" + source.hex().upper().encode() + b"' AS BINARY))"
    asyncio.run(rollover([source] * 3, [payload] * 3))


@pytest.mark.internal_probe
def test_loopback_callback_guards() -> None:
    calls: list[int] = []

    def convert(value: int) -> str:
        calls.append(value)
        return str(value)

    class Proxy:
        @property
        def __code__(self) -> object:
            raise AssertionError("inspected code")

        @property
        def __signature__(self) -> object:
            raise AssertionError("inspected signature")

        def __call__(self, value: int) -> str:
            return convert(value)

    class AsyncCall:
        async def __call__(self, value: int) -> str:
            raise AssertionError(value)

    class Dual(list[int]):
        async def __aiter__(self) -> AsyncIterator[int]:
            yield 1

    async def run() -> None:
        mock = Mock(spec=convert, side_effect=convert)
        items = [native.CustomEscape(1, mock), native.CustomEscape(2, Proxy())]
        assert not calls
        await rollover(items, [b"\x03INSERT t VALUES (1)", b"\x03INSERT t VALUES (2)"])
        mock.assert_called_once_with(1)
        assert calls == [1, 2]
        async with endpoint() as (port, reader, accepted):
            async with async_probe._acquire(port) as peer:
                await accepted
                callback = AsyncCall()
                with pytest.raises(TypeError, match="synchronous"):
                    await async_probe._execute(peer, "SELECT %s", (native.CustomEscape(1, callback),))
                coroutine = callback(1)

                def unexpected(_: int) -> Coroutine[Any, Any, str]:
                    return coroutine

                with pytest.raises(TypeError, match="coroutine"):
                    item = native.CustomEscape(1, unexpected)
                    await async_probe._execute(peer, "SELECT %s", (item,))
                assert inspect.getcoroutinestate(coroutine) == inspect.CORO_CLOSED
                with pytest.raises(TypeError, match="AsyncIterable"):
                    await async_probe._executemany(peer, SQL, Dual([1, 2]))
            assert await reader.read() == b""

    asyncio.run(run())


@pytest.mark.optional_provider
@pytest.mark.parametrize("provider", ["numpy", "pandas", "polars", "pyarrow"])
@pytest.mark.internal_probe
def test_provider_rollover_ownership(provider: str) -> None:
    module: Any = (
        pytest.importorskip(provider) if provider in ("pyarrow", "polars")
        else import_module(provider)
    )
    chunks = [[1, 2], [3], [4, 5]]
    observed: list[object] = []
    baseline = 0
    if provider == "pyarrow":
        module.array([1])
        gc.collect()
        baseline = module.total_allocated_bytes()
        data = module.chunked_array(chunks)
    elif provider == "polars":
        data = module.concat([module.Series(chunk) for chunk in chunks], rechunk=False)
        assert data.n_chunks() == 3
    elif provider == "numpy":
        data = module.concatenate(chunks)
    else:
        data = module.concat([module.Series(chunk) for chunk in chunks], ignore_index=True)
    reference = weakref.ref(data)
    start = native._async_arrow_counts()
    expected = [f"\x03INSERT t VALUES ({i})".encode() for i in range(1, 6)]
    asyncio.run(rollover(data, expected, observe=observed if provider == "pyarrow" else None))
    del data
    gc.collect()
    assert reference() is None
    if provider == "pyarrow":
        assert len(observed) == 1
        # Check once with the observer alive, then after capsule destruction.
        for retained in (True, False):
            if not retained:
                observed.clear()
                gc.collect()
            assert module.total_allocated_bytes() == baseline
            exports, pulls, drops = native._async_arrow_counts()
            assert (exports - start[0], pulls - start[1], drops - start[2]) == (1, 3, 1)


@pytest.mark.internal_probe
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
            async with async_probe._acquire(port) as peer:
                data = [CustomEscape(value, convert) for value in (1, 2, 3)]
                expected = b"\x03INSERT t VALUES (1)"
                with pytest.raises(asyncio.CancelledError, match="prefix"):
                    await async_probe._executemany(
                        peer, SQL, data, limit=len(expected), confirmed=stop,
                    )
                assert calls == [1, 2]
                assert packets == [expected]
                assert peer.state()[5:7] == (1, 1)

    asyncio.run(run())


@pytest.mark.parametrize("stream", [True, False])
@pytest.mark.internal_probe
def test_cancel_before_first_write_settles_once(stream: bool) -> None:
    async def run() -> None:
        async with listener() as (port, packets, _):
            async with async_probe._acquire(port) as peer:
                peer.queue_slot()
                task = asyncio.create_task(
                    async_probe._execute(peer, "SET @x=1", stream=stream, cut=1)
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
                await async_probe._execute(peer, "SELECT 2")
                assert packets == [b"\x03SELECT 2"]

    asyncio.run(run())


@pytest.mark.optional_provider
@pytest.mark.internal_probe
def test_arrow_export_and_release() -> None:
    pa: Any = pytest.importorskip("pyarrow")

    async def run() -> None:
        async with listener() as (port, packets, _):
            async with async_probe._acquire(port) as peer:
                origin = native._async_arrow_counts()
                data = pa.chunked_array([[1, 2], [3], [4]])
                ref = weakref.ref(data)
                await async_probe._executemany(peer, SQL, data, limit=20, change_charset="latin1")
                assert len(packets) == 4
                exported, pulled, dropped = native._async_arrow_counts()
                assert (exported-origin[0], pulled-origin[1], dropped-origin[2]) == (1, 3, 1)
                del data
                gc.collect()
                assert ref() is None

    asyncio.run(run())


@pytest.mark.internal_probe
def test_sent_cancel_precedes_delayed_drop() -> None:
    async def run() -> None:
        async with listener(hold=True) as (port, packets, _):
            async with async_probe._acquire(port) as peer:
                peer.queue_slot()
                task = asyncio.create_task(async_probe._execute(peer, "SET @x=1", cut=3))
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


@pytest.mark.internal_probe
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
            async with async_probe._acquire(port) as peer:
                data = [CustomEscape(value, convert) for value in (1, 2, 3)]
                with pytest.raises(asyncio.CancelledError, match="local"):
                    await async_probe._executemany(peer, SQL, data, limit=20)
                assert calls == [1, 2, 3]
                assert peer.state()[5:7] == (1, 1)
                await async_probe._execute(peer, "SELECT 1")
                assert packets == [b"\x03INSERT t VALUES (1)", b"\x03SELECT 1"]

    asyncio.run(run())


@pytest.mark.optional_provider
@pytest.mark.internal_probe
def test_cancelled_arrow_releases_before_gc() -> None:
    pa: Any = pytest.importorskip("pyarrow")

    async def run() -> None:
        async with listener(hold=True) as (port, packets, _):
            async with async_probe._acquire(port) as peer:
                start = native._async_arrow_counts()
                data = pa.chunked_array([[1, 2], [3], [4]])
                task = asyncio.create_task(async_probe._executemany(peer, SQL, data, limit=20))
                async with asyncio.timeout(2):
                    while not packets:
                        await asyncio.sleep(0)
                task.cancel("stop")
                with pytest.raises(asyncio.CancelledError, match="stop"):
                    await task
                exported, pulled, dropped = native._async_arrow_counts()
                assert (exported - start[0], pulled - start[1], dropped - start[2]) == (1, 1, 1)

    asyncio.run(run())


@pytest.mark.optional_provider
@pytest.mark.parametrize("provider", ["pyarrow", "pandas", "polars"])
@pytest.mark.internal_probe
def test_table_stream_survives_column_rollover(provider: str) -> None:
    numbers = [1, 2, 3, 4]
    if provider == "polars":
        pl: Any = pytest.importorskip("polars")
        data = pl.DataFrame({
            "a": pl.Series(numbers),
            "b": pl.Series(numbers, dtype=pl.Object),
        })
    else:
        pa: Any = pytest.importorskip("pyarrow")
        chunks = pa.chunked_array([[1, 2], [3], [4]])
        if provider == "pyarrow":
            data = pa.table({"a": chunks, "b": chunks})
        else:
            pd: Any = import_module("pandas")
            data = pd.DataFrame({
                "a": pd.Series(chunks, dtype="int64[pyarrow]"),
                "b": pd.Series(numbers, dtype="Int64"),
            })

    async def run() -> None:
        expected = [f"\x03INSERT t VALUES ({i},{i})".encode() for i in numbers]
        async with listener() as (port, packets, _):
            async with async_probe._acquire(port) as peer:
                start = native._async_arrow_counts()
                await async_probe._executemany(
                    peer, "INSERT t VALUES (%s,%s)", data, limit=len(expected[0]),
                )
                assert packets == expected
                exported, pulled, dropped = native._async_arrow_counts()
                assert (exported - start[0], dropped - start[2]) == (1, 1)
                assert pulled - start[1] == (1 if provider == "polars" else 3)

    asyncio.run(run())


@pytest.mark.optional_provider
@pytest.mark.internal_probe
def test_arrow_capsule_observer_does_not_delay_release() -> None:
    pa: Any = pytest.importorskip("pyarrow")
    pa.array([1])
    gc.collect()
    baseline = pa.total_allocated_bytes()
    start = native._async_arrow_counts()
    data = pa.chunked_array([[1, 2, 3], list(range(50000))], type=pa.int64())
    batch = native._AsyncBatch(native._scalar_types, SQL, data, True, False, 5000)
    packet = batch.next("utf8mb4", 20, False, False)
    assert packet is not None
    del data
    observed = [obj for obj in gc.get_referents(batch) if type(obj).__name__ == "PyCapsule"]
    assert len(observed) == 1
    assert pa.total_allocated_bytes() > baseline
    batch.close()
    del batch, packet
    gc.collect()
    assert pa.total_allocated_bytes() == baseline
    assert native._async_arrow_counts()[2] == start[2] + 1
    del observed
    gc.collect()
    assert pa.total_allocated_bytes() == baseline
    assert native._async_arrow_counts()[2] == start[2] + 1


@pytest.mark.internal_probe
def test_cross_loop_exit_preserves_acquisition() -> None:
    async def run() -> None:
        async with listener() as (port, packets, closed):
            owner = async_probe._acquire(port)
            peer = await owner.__aenter__()
            exit_coro = owner.__aexit__(None, None, None)
            with pytest.raises(InterfaceError) as error:
                await asyncio.to_thread(asyncio.run, exit_coro)
            assert error.value.code == SQLAeroErrorCode.ASYNC_EVENT_LOOP
            with pytest.raises(InterfaceError) as missing_loop:
                await asyncio.to_thread(owner.__aexit__(None, None, None).send, None)
            assert missing_loop.value.code == SQLAeroErrorCode.ASYNC_EVENT_LOOP
            with pytest.raises(InterfaceError) as close_error:
                await asyncio.to_thread(peer.close)
            assert close_error.value.code == SQLAeroErrorCode.ASYNC_EVENT_LOOP
            assert not closed.is_set()
            await async_probe._execute(peer, "SELECT 1")
            assert packets == [b"\x03SELECT 1"]
            await owner.__aexit__(None, None, None)
            await asyncio.wait_for(closed.wait(), 2)
            with pytest.raises(RuntimeError, match="inactive asynchronous operation"):
                await owner.__aexit__(None, None, None)

    asyncio.run(run())


@pytest.mark.internal_probe
def test_dual_protocol_args_rejected_before_binding() -> None:
    class Dual(list[object]):
        async def __aiter__(self) -> AsyncIterator[int]:
            yield 3
            yield 4

    calls: list[int] = []

    def convert(value: int) -> str:
        calls.append(value)
        return str(value)

    class InstanceOnly:
        def __get__(self, instance: object, owner: type[object]) -> object:
            raise AssertionError("async iterator descriptor evaluated")

    class DescriptorDual(list[int]):
        __aiter__ = InstanceOnly()

    with pytest.raises(TypeError, match="AsyncIterable"):
        native._AsyncBatch(native._scalar_types, SQL, DescriptorDual([1, 2]), True, False, 5000)

    data = Dual([CustomEscape(1, convert), 2])
    assert native._bind_sql(SQL, list(data), many=True) == [b"\x03INSERT t VALUES (1),(2)"]
    assert calls == [1]
    calls.clear()

    async def run() -> None:
        async with listener() as (port, packets, _):
            async with async_probe._acquire(port) as peer:
                with pytest.raises(TypeError, match="AsyncIterable"):
                    native._AsyncBatch(native._scalar_types, SQL, data, True, False, 5000)
                with pytest.raises(TypeError, match="AsyncIterable"):
                    await async_probe._executemany(peer, SQL, data)
                with pytest.raises(TypeError, match="AsyncIterable"):
                    await async_probe._execute(peer, "SELECT %s,%s", data)
                assert calls == []
                await async_probe._execute(peer, "SELECT 1")
                assert packets == [b"\x03SELECT 1"]

    asyncio.run(run())

    for root in (data, DescriptorDual([1, 2])):
        with pytest.raises(TypeError, match="AsyncIterable"):
            native._bind_sql(SQL, root, many=True)
        assert calls == []


def test_sync_converter_does_not_probe_instance_metadata() -> None:
    calls: list[int] = []

    def convert(value: int) -> str:
        calls.append(value)
        return str(value)

    class Proxy:
        @property
        def __code__(self) -> object:
            raise AssertionError("instance metadata queried")

        def __call__(self, value: int) -> str:
            return convert(value)

    mock = Mock(spec=convert, side_effect=convert)
    for callback in (mock, Proxy()):
        wrapper = native.CustomEscape(9, callback)
        assert native._bind_sql("SELECT %s", (wrapper,)) == [b"\x03SELECT 9"]
    mock.assert_called_once_with(9)
    assert calls == [9, 9]


@pytest.mark.internal_probe
def test_cancelled_operation_cannot_restart() -> None:
    async def run() -> None:
        peer = native._AsyncPeer(native._scalar_types)
        op = peer.slow(1)
        op.cancel()
        waiter = bridge._Waiter(op)
        waiter.start()
        assert waiter.done()
        with pytest.raises(RuntimeError):
            await waiter

    asyncio.run(run())


def test_converter_wrappers_and_cycles() -> None:
    @inspect.markcoroutinefunction
    def marked(_: int) -> str:
        raise AssertionError("marked converter ran")

    class Static:
        __call__ = staticmethod(marked)

    class Class:
        @classmethod
        async def __call__(cls, _: int) -> str:
            raise AssertionError("async converter ran")

    inner: Any = partial(marked)
    inner.label = "keep nested partial"
    for callback in (marked, Static(), Class(), partial(inner), staticmethod(marked)):
        with pytest.raises(TypeError, match="synchronous"):
            native._bind_sql("SELECT %s", (native.CustomEscape(1, callback),))

    cycle: Any = partial(str)
    cycle.__setstate__((cycle, (), {}, {}))
    with pytest.raises(TypeError, match="cyclic"):
        native._bind_sql("SELECT %s", (native.CustomEscape(1, cycle),))


def test_sync_converter_defers_inspect() -> None:
    subprocess.run([sys.executable, "-I", "-B", "-Werror", "-c", """
import sys
from sqlaero import _sqlaero as native

def convert(value):
    return str(value)

class Converter:
    def convert(self, value):
        return str(value)

assert "inspect" not in sys.modules
for callback in (convert, Converter().convert):
    item = native.CustomEscape(9, callback)
    assert native._bind_sql("SELECT %s", (item,)) == [b"\\x03SELECT 9"]
    assert "inspect" not in sys.modules
"""], check=True, timeout=10)


def test_repeated_cancel_waits_for_settlement() -> None:
    async def run() -> None:
        operation = Mock()
        task = asyncio.create_task(bridge._run(operation))

        def settling() -> bool:
            if operation.settling.call_count > 3:
                return False
            asyncio.get_running_loop().call_soon(task.cancel, "later")
            return True

        operation.settling.side_effect = settling
        await asyncio.sleep(0)
        task.cancel("original")
        with pytest.raises(asyncio.CancelledError) as caught:
            await task
        assert caught.value.args == ("original",)
        assert operation.settling.call_count == 4
        operation.cancelled.assert_called_once_with()
        operation.deliver.assert_not_called()

        class Spoof(Exception):
            def __getattribute__(self, name: str) -> Any:
                if name == "__class__":
                    raise AssertionError("must inspect the real exception type")
                return super().__getattribute__(name)

        failed = Mock()
        failed.start.side_effect = Spoof()
        with pytest.raises(Spoof):
            await bridge._run(failed)
        failed.cancelled.assert_not_called()
        failed.settling.assert_not_called()

    asyncio.run(run())


def test_loaded_bridge_uses_current_hooks_without_imports() -> None:
    def script(peer: socket.socket) -> None:
        begin(peer)
        acknowledge(peer, b"\x03COMMIT AND NO CHAIN NO RELEASE")
        acknowledge(peer, b"\x03DO 1")
        quit_only(peer)

    async def run() -> None:
        async with aconnect(settings) as conn:
            async with conn.transaction():
                pass
            async with conn.cursor() as cursor:
                original = bridge._run
                hook = Mock(wraps=original)
                try:
                    bridge._run = hook
                    await cursor.execute("DO 1")
                    hook.assert_called_once()
                    assert not cursor.closed
                    await cursor.close()
                    assert cursor.closed
                finally:
                    bridge._run = original
            assert hook.call_count == 1
        await AsyncPool(settings).close()
        attempts = 0
        async for attempt in Retry(RetryRule(error_types=ValueError)):
            async with attempt:
                attempts += 1
        assert attempts == 1

    imports: list[str] = []
    original_import = builtins.__import__

    def observe(name: str, *args: Any, **kwargs: Any) -> Any:
        if name == bridge.__name__:
            imports.append(name)
        return original_import(name, *args, **kwargs)

    with capture(script) as settings:
        try:
            builtins.__import__ = observe
            asyncio.run(run())
        finally:
            builtins.__import__ = original_import
    assert imports == []


@pytest.mark.parametrize("case", [
    "blocked", "missing", "nonmodule", "initializing", "private_table",
    "replace_entry", "replace_table", "descriptor_error",
])
def test_bridge_import_fallback(case: str) -> None:
    name = bridge.__name__
    modules: dict[str, Any] = sys.modules
    spec = bridge.__spec__
    initializing = spec._initializing
    original_import = builtins.__import__
    imports: list[str] = []
    pool = AsyncPool(ConnectOptions(user="offline"))

    class ImportObserved(Exception):
        pass

    def observe(request: str, *args: Any, **kwargs: Any) -> Any:
        if request == name:
            imports.append(request)
            # Avoid re-executing the bridge and changing package attributes.
            if case not in ("blocked", "replace_entry"):
                raise ImportObserved
        return original_import(request, *args, **kwargs)

    class Spec:
        @property
        def _initializing(self) -> bool:
            if case == "descriptor_error":
                raise RuntimeError("spec failed")
            if case == "replace_entry":
                modules[name] = None
            else:
                sys.modules = modules.copy()
            return False

    async def run() -> None:
        try:
            builtins.__import__ = observe
            if case == "blocked":
                modules[name] = None
            elif case == "missing":
                del modules[name]
            elif case == "nonmodule":
                modules[name] = object()
            elif case == "initializing":
                spec._initializing = True
            elif case == "private_table":
                sys.modules = modules.copy()
            else:
                bridge.__spec__ = Spec()

            if case == "descriptor_error":
                with pytest.raises(RuntimeError, match="spec failed"):
                    await pool.close()
            elif case in ("blocked", "replace_entry"):
                with pytest.raises(ModuleNotFoundError) as caught:
                    await pool.close()
                assert caught.value.name == name
            else:
                with pytest.raises(ImportObserved):
                    await pool.close()
        finally:
            builtins.__import__ = original_import
            sys.modules = modules
            modules[name] = bridge
            bridge.__spec__ = spec
            spec._initializing = initializing
        assert imports == ([] if case == "descriptor_error" else [name])
        await pool.close()

    asyncio.run(run())


@pytest.mark.parametrize("late_error", [False, True])
def test_sql_notification_retry_without_replay(late_error: bool) -> None:
    from threading import Event

    confirmed = Event()
    returned = Event()

    class Loop(asyncio.SelectorEventLoop):
        armed = False
        posts = 0

        def call_soon_threadsafe(self, callback: Any, *args: Any, **kwargs: Any) -> asyncio.Handle:
            if not self.armed:
                return super().call_soon_threadsafe(callback, *args, **kwargs)
            self.posts += 1
            if self.posts < (4 if late_error else 2):
                raise MemoryError
            handle = super().call_soon_threadsafe(callback, *args, **kwargs)
            if late_error:
                # Make the final scheduler error race a confirmed delivery.
                if confirmed.wait(4):
                    returned.set()
                raise MemoryError
            return handle

    def peer(sock: socket.socket) -> None:
        acknowledge(sock, b"\x03DO 42")
        acknowledge(sock, b"\x0e")
        quit_only(sock)

    async def run() -> None:
        async with aconnect(settings) as conn:
            loop.armed = True
            async with asyncio.timeout(5):
                assert await conn.cursor().execute("DO 42") == 0
            loop.armed = False
            if late_error:
                assert returned.is_set()
            assert loop.posts == (4 if late_error else 2)
            assert await conn.ping()

    from unittest.mock import patch

    wake = bridge._Waiter._wake

    def acknowledge_wake(waiter: Any) -> None:
        wake(waiter)
        if loop.armed and late_error:
            confirmed.set()
            assert returned.wait(5)

    with capture(peer) as settings, patch.object(bridge._Waiter, "_wake", acknowledge_wake):
        loop = Loop()
        asyncio.run(run(), loop_factory=lambda: loop)


@pytest.mark.parametrize("pooled", [False, True])
@pytest.mark.parametrize("reject", [0, 1])
@pytest.mark.parametrize("confirmed", [False, True])
def test_loop_close_discards_accepted_notification(pooled: bool, reject: int, confirmed: bool) -> None:
    from tests._support.subprocess_runner import run_scripted_peer

    params = f"pooled = {pooled!r}\nreject = {reject}\nconfirmed = {confirmed!r}\n"
    run_scripted_peer(params + inspect.cleandoc("""
        import asyncio, threading
        from unittest.mock import patch
        from sqlaero import AsyncPool, aconnect, _async_bridge
        from tests._support.commands import silence, checkout
        from tests._support.loopback import capture
        from tests._support.timing import wait_until

        accepted = threading.Event()
        eof = threading.Event()
        delivered = []
        original_wake = _async_bridge._Waiter._wake

        def record(waiter):
            original_wake(waiter)
            delivered.append(waiter)

        _async_bridge._Waiter._wake = record

        class Loop(asyncio.SelectorEventLoop):
            posts = 0
            def call_soon_threadsafe(self, callback, *args, **kwargs):
                self.posts += 1
                if self.posts <= reject:
                    raise MemoryError
                handle = super().call_soon_threadsafe(callback, *args, **kwargs)
                self.notify = callback
                accepted.set()
                return handle

        def stop_before_dispatch():
            # A second copy can win while the accepted Handle is still queued.
            if confirmed and accepted.wait(4):
                loop.notify()
            loop.stop()

        def peer(sock):
            silence(sock)
            eof.set()

        async def connect():
            return await aconnect(settings)

        async def fail_dial(operation, *args, **kwargs):
            # Release the first reservation only after the second task queues.
            await release
            operation.cancel()
            raise LookupError

        loop = Loop()
        errors = []
        loop.set_exception_handler(lambda loop, context: errors.append(context))
        try:
            with capture(*(() if pooled else (peer,))) as settings:
                if pooled:
                    pool = AsyncPool(settings, max_size=1, acquire_timeout=None)
                    release = loop.create_future()
                    with patch.object(_async_bridge, "_run", fail_dial):
                        owner = loop.create_task(checkout(pool))
                        pending = loop.create_task(checkout(pool))
                        loop.call_soon(loop.stop)
                        loop.run_forever()
                        assert pool.stats().waiting == pool.stats().connecting == 1
                        release.set_result(None)
                        loop.call_soon(stop_before_dispatch)
                        loop.run_forever()
                        assert type(owner.exception()) is LookupError
                        assert pool.stats().connecting == 1
                else:
                    pending = loop.create_task(connect())
                    loop.call_soon(loop.call_soon, stop_before_dispatch)
                    loop.run_forever()
                assert accepted.wait(4) and loop.posts == reject + 1
                loop.close()
                if confirmed:
                    waiter, = delivered
                    assert waiter.done()
                    if pooled:
                        assert pool.stats().connecting == 1 and pool.stats().cancellations == 0
                    else:
                        asyncio._set_running_loop(loop)
                        try:
                            connection = waiter.operation.deliver()
                            assert not connection.closed
                        finally:
                            asyncio._set_running_loop(None)
                        del connection
                elif pooled:
                    wait_until(lambda: pool.stats().connecting == 0)
                    assert pool.stats().cancellations == 1 and pool.stats().waiting == 0
                else:
                    assert eof.wait(4)
                assert not pending.done() and not errors
                pending.get_coro().close()
        finally:
            loop.close()
    """))


@pytest.mark.parametrize("cancel", [False, True, "before_reply"])
@pytest.mark.parametrize("case", [
    "borrow", "open", "partial", "handshake", "initializing", "ping", "rollback", "reset",
])
def test_loop_close_settles_pending_pool_work(case: str, cancel: bool | str) -> None:
    check_pending_pool_work(case, cancel)


@pytest.mark.internal_probe
def test_loop_close_discards_retry_with_live_task() -> None:
    check_pending_pool_work("borrow", "retry")


def check_pending_pool_work(case: str, cancel: bool | str) -> None:
    from tests._support.subprocess_runner import native_probe

    native_probe(f"case = {case!r}\ncancel = {cancel!r}\n" + inspect.cleandoc(r"""
        import asyncio, gc, threading, weakref
        check_import()
        from sqlaero import AsyncPool
        from tests._support.commands import acknowledge, begin, checkout, silence
        from tests._support.loopback import capture
        from tests._support.timing import wait_until, wait_until_async
        from tests._support.wire import initialize, ok, request, send, session_settings

        blocked = threading.Event()
        release = threading.Event()
        eof = threading.Event()
        sibling_ready = threading.Event()
        sibling_eof = threading.Event()
        parallel = case in ("partial", "handshake", "initializing")

        def sibling(sock):
            if case != "handshake":
                initialize(sock, True)
            if case == "initializing":
                assert request(sock) == b"\x03SET @seed=1"
            sibling_ready.set()
            silence(sock)
            sibling_eof.set()

        def peer(sock):
            if case in ("ping", "rollback", "reset"):
                initialize(sock, True, database=b"fixture" if case == "reset" else None)
                if case == "rollback":
                    begin(sock)
                elif case == "reset":
                    acknowledge(sock, b"\x03SET @dirty=1")
                expected = {
                    "ping": b"\x0e",
                    "rollback": b"\x03ROLLBACK AND NO CHAIN NO RELEASE",
                    "reset": b"\x1f",
                }
                assert request(sock) == expected[case]
            blocked.set()
            if cancel == "before_reply":
                silence(sock)
                eof.set()
                return
            assert release.wait(5)
            if parallel or case in ("borrow", "open"):
                initialize(sock, True)
            else:
                send(sock, [ok()])
                if case == "reset":
                    acknowledge(sock, b"\x02fixture")
                    acknowledge(sock, b"\x1b\x00\x00")
                    session_settings(sock, b"fixture")
            silence(sock)
            eof.set()

        async def stage():
            if case == "ping":
                await pool.open()
                await asyncio.sleep(0.55)
            if case in ("rollback", "reset"):
                conn = await pool.acquire()
                if case == "rollback":
                    await conn.begin()
                else:
                    await conn.cursor().execute("SET @dirty=1")
                work = conn.close()
            elif parallel or case == "open":
                work = pool.open()
            else:
                work = checkout(pool)
            task = asyncio.create_task(work)
            await wait_until_async(lambda: blocked.is_set() and
                                   (not parallel or sibling_ready.is_set()) and
                                   (case != "partial" or pool.stats().idle == 1))
            return task

        count = 2 if parallel else 1
        peers = (sibling, peer) if parallel else (peer,)
        with capture(*peers, raw=True) as settings:
            if case == "reset":
                settings = settings.replace(database="fixture")
            if parallel:
                settings = settings.replace(connect_timeout=None, read_timeout=None,
                                            operation_timeout=None)
            if case == "initializing":
                settings = settings.replace(init_sql=["SET @seed=1"])
            pool = AsyncPool(settings, min_size=count, max_size=count)
            loop = asyncio.new_event_loop()
            try:
                task = loop.run_until_complete(stage())
                stats = pool.stats()
                assert stats.connecting + stats.in_use == count - int(case == "partial")

                def ready_types():
                    # Proactor queues its own self-read on loop entry and cancellation.
                    self_read = getattr(type(loop), "_loop_self_reading", None)
                    names = []
                    for handle in tuple(loop._ready):
                        callback = handle._callback
                        if (self_read is not None
                                and getattr(callback, "__self__", None) is loop
                                and getattr(callback, "__func__", None) is self_read):
                            continue
                        names.append(type(callback).__name__)
                    return names

                def queue_reply():
                    assert not ready_types()
                    release.set()
                    wait_until(lambda: bool(ready_types()))
                    assert ready_types() == ["Drain"]

                if cancel == "retry":
                    import sys
                    from sqlaero import _async_bridge
                    failures = []
                    sys.unraisablehook = lambda event: failures.append(event.exc_type)
                    def fail(waiter):
                        loop.stop()
                        raise MemoryError
                    _async_bridge._Waiter._wake = fail
                    queue_reply()
                    loop.run_forever()
                    assert failures == [MemoryError]
                    assert ready_types() == ["RetryWake"]
                    assert pool.stats().connecting == 1
                elif cancel:
                    cancelled = []
                    def cancel_and_stop():
                        try:
                            if cancel != "before_reply":
                                queue_reply()
                            cancelled.append(task.cancel())
                            task.cancel()
                        finally:
                            loop.stop()
                    loop.call_soon(cancel_and_stop)
                    loop.run_forever()
                    assert cancelled == [True]
                else:
                    queue_reply()
            finally:
                release.set()
                loop.close()
            def check_settled():
                stats = pool.stats()
                assert stats.connecting == stats.in_use == stats.waiting == stats.idle == stats.total == 0
                assert stats.discards == count and stats.cancellations == 1
                assert stats.connect_errors == stats.timeouts == stats.leaks == 0

            gc.collect()
            assert not task.done()
            if cancel == "before_reply":
                wait_until(lambda: pool.stats().total == 0)
            check_settled()
            assert eof.wait(4)
            if cancel == "retry":
                assert weakref.getweakrefcount(task._fut_waiter) == 0
                assert failures == [MemoryError]
            if parallel:
                assert sibling_eof.wait(4)

            # Late finalization on a closed loop cannot settle a second time.
            pending = weakref.ref(task)
            del task
            gc.collect()
            gc.collect()
            assert pending() is None
            check_settled()
    """))
