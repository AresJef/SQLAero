"""End-to-end Wave 1 cancellation, fork, binding and settlement probes."""

import asyncio
from collections.abc import AsyncGenerator, AsyncIterator, Coroutine
from contextlib import asynccontextmanager
from datetime import datetime, timedelta, tzinfo
import gc
from importlib import import_module
import inspect
import os
from pathlib import Path
import selectors
import signal
import socket
import ssl
import subprocess
import sys
import threading
import time
from typing import Any
from unittest.mock import Mock
import weakref

import pytest
from sqlaero import CustomEscape
from sqlaero.errors import InterfaceError, SQLAeroErrorCode

bridge: Any = import_module("sqlaero._async_bridge")
native: Any = import_module("sqlaero._sqlaero")
SQL = "INSERT t VALUES (%s)"
OK = b"\0\0\0\x02\0\0\0"
EOF = b"\xfe\0\0\x02\0"
COLUMN = b"\x03def\0\0\0\x01x\0\x0c\x2d\0\x80\0\0\0\xfd\0\0\0\0\0"


def frame(sequence: int, payload: bytes) -> bytes:
    return len(payload).to_bytes(3, "little") + bytes([sequence]) + payload


HEADER = frame(1, b"\1") + frame(2, COLUMN) + frame(3, EOF)


async def receive(reader: asyncio.StreamReader, sequence: int = 0) -> bytes:
    header = await reader.readexactly(4)
    assert header[3] == sequence
    return await reader.readexactly(int.from_bytes(header[:3], "little"))


@asynccontextmanager
async def endpoint() -> AsyncGenerator[tuple[int, asyncio.StreamReader, asyncio.Future[asyncio.StreamWriter]]]:
    reader = asyncio.StreamReader()
    accepted: asyncio.Future[asyncio.StreamWriter] = asyncio.get_running_loop().create_future()

    def connected(source: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
        assert source is reader
        accepted.set_result(writer)

    loop = asyncio.get_running_loop()
    async with await loop.create_server(
        lambda: asyncio.StreamReaderProtocol(reader, connected), "127.0.0.1", 0
    ) as server:
        async with asyncio.timeout(8):
            try:
                yield server.sockets[0].getsockname()[1], reader, accepted
            finally:
                if accepted.done():
                    writer = accepted.result()
                    writer.close()
                    await writer.wait_closed()


async def exchange(peer: Any, reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
    task = asyncio.create_task(bridge._execute(peer, "SELECT 9"))
    assert await receive(reader) == b"\x03SELECT 9"
    writer.write(frame(1, OK))
    await task


def cancel_current() -> None:
    task = asyncio.current_task()
    assert task is not None
    task.cancel("local")


@pytest.mark.parametrize("eager", [False, True])
@pytest.mark.parametrize("packet", [1, 2])
def test_p1_attach_barrier(eager: bool, packet: int) -> None:
    calls: list[int] = []

    def convert(value: int) -> str:
        calls.append(value)
        # The second conversion belongs to the first packet's lookahead.
        if len(calls) == 2 * packet - 1:
            cancel_current()
        return "1"

    async def run() -> None:
        if eager:
            asyncio.get_running_loop().set_task_factory(asyncio.eager_task_factory)
        async with endpoint() as (port, reader, accepted):
            async with bridge._acquire(port) as peer:
                writer = await accepted
                data = [CustomEscape(i, convert) for i in range(1, 2 * packet)]
                task = asyncio.create_task(bridge._executemany(peer, SQL, data, limit=20))
                if packet == 2:
                    assert await receive(reader) == b"\x03INSERT t VALUES (1)"
                    writer.write(frame(1, OK))
                with pytest.raises(asyncio.CancelledError) as error:
                    await task
                assert error.value.args == ("local",)
                assert calls == list(range(1, 2 * packet))
                assert peer.state()[5:7] == (packet - 1, packet - 1)
                await exchange(peer, reader, writer)
            assert await reader.read() == b""

    asyncio.run(run())


def isolated(mode: str) -> None:
    result = subprocess.run(
        [sys.executable, "-I", "-B", "-W", "error", __file__, mode],
        timeout=25, capture_output=True, text=True,
    )
    print(result.stdout)
    assert result.returncode == 0 and not result.stderr, result.stdout + result.stderr


@pytest.mark.parametrize("mode", ["sigint", "exit", "closed"])
def test_p1_runner_shutdown(mode: str) -> None:
    isolated(mode)


async def interrupt() -> None:
    def convert(_: int) -> str:
        signal.raise_signal(signal.SIGINT)
        return "1"

    async with endpoint() as (port, reader, accepted):
        async with bridge._acquire(port) as peer:
            writer = await accepted
            with pytest.raises(asyncio.CancelledError):
                await bridge._execute(peer, "SELECT %s", (CustomEscape(1, convert),))
            assert peer.state()[:4] == (True, False, False, 0)
            await exchange(peer, reader, writer)
        assert await reader.read() == b""


def shutdown() -> None:
    entered = threading.Event()
    drained = threading.Event()

    def post(_: object) -> None:
        entered.set()
        while not native._async_runtime_info()["exiting"]:
            time.sleep(0.001)
        drained.set()

    async def launch() -> Any:
        peer = native._AsyncPeer(native._scalar_types)
        waiter = bridge._Waiter(peer.slow(10))
        waiter._post = post
        waiter.start()
        return waiter

    loop = asyncio.new_event_loop()
    pending = loop.run_until_complete(launch())
    loop.close()
    assert entered.wait(3)
    assert native._async_exit_test()
    assert drained.is_set()
    assert not pending.done()


def test_p1_acquire_ownership(monkeypatch: pytest.MonkeyPatch) -> None:
    with pytest.warns(RuntimeWarning, match="unconsumed"):
        unused = bridge._acquire(1)
        del unused
        gc.collect()

    async def run() -> None:
        async with endpoint() as (port, reader, accepted):
            owner = bridge._acquire(port)
            peer = await owner.__aenter__()
            with pytest.raises(InterfaceError):
                await owner
            with pytest.raises(InterfaceError):
                await owner.__aenter__()
            with pytest.raises(InterfaceError) as error:
                await asyncio.to_thread(asyncio.run, owner.__aexit__(None, None, None))
            assert error.value.code == SQLAeroErrorCode.ASYNC_EVENT_LOOP == 65560
            await exchange(peer, reader, await accepted)
            await owner.__aexit__(None, None, None)
            assert await reader.read() == b""
        async with endpoint() as (port, reader, accepted):
            owner = bridge._acquire(port)
            peer = await owner
            with pytest.raises(InterfaceError):
                await owner
            with pytest.raises(InterfaceError):
                await owner.__aenter__()
            peer.close()
            await accepted
            assert await reader.read() == b""
        async with endpoint() as (port, reader, accepted):
            wake = bridge._Waiter._wake

            def revoke(waiter: Any) -> None:
                wake(waiter)
                task.cancel("unclaimed")

            monkeypatch.setattr(bridge._Waiter, "_wake", revoke)
            task = asyncio.create_task(bridge._acquire(port).__aenter__())
            with pytest.raises(asyncio.CancelledError, match="unclaimed"):
                await task
            await accepted
            assert await reader.read() == b""

    asyncio.run(run())


@pytest.mark.skipif(not hasattr(os, "fork"), reason="requires fork")
def test_p2_quiescent_forks() -> None:
    isolated("fork")


def fd_count() -> int:
    directory = Path("/dev/fd")
    return len(os.listdir(directory if directory.exists() else "/proc/self/fd"))


async def child_query(peers: list[Any]) -> None:
    for inherited in peers:
        with pytest.raises(InterfaceError) as error:
            inherited.check()
        assert error.value.code == SQLAeroErrorCode.ASYNC_EVENT_LOOP == 65560
    async with endpoint() as (port, reader, accepted):
        async with bridge._acquire(port) as peer:
            await exchange(peer, reader, await accepted)


def forks() -> None:
    info = native._async_runtime_info
    peers: list[Any] = []
    sockets: list[socket.socket] = []
    parent = os.getpid()

    async def setup(listener: socket.socket) -> Any:
        port = listener.getsockname()[1]
        owner = bridge._acquire(port)
        for connect in (bridge._connect(port), owner.__aenter__(), bridge._connect(port)):
            peers.append(await connect)
            remote, _ = listener.accept()
            remote.settimeout(2)
            sockets.append(remote)
        bad = native._async_loopback(port, True)
        failed, _ = listener.accept()
        failed.settimeout(2)
        sockets.append(failed)
        sockets[2].sendall(HEADER)
        assert await bridge._execute(peers[2], "SELECT 1", stream=True) == 0
        assert sockets[2].recv(13, socket.MSG_WAITALL) == frame(0, b"\x03SELECT 1")
        assert info()["registered_transports"] == 4
        return owner, bad

    async def recover() -> None:
        for index, peer in enumerate(peers):
            assert peer.state()[:3] == (True, True, index == 2)
        for peer, remote in zip(peers[:2], sockets[:2], strict=True):
            remote.sendall(frame(1, OK))
            await bridge._execute(peer, "SELECT 9")
            assert remote.recv(13, socket.MSG_WAITALL) == frame(0, b"\x03SELECT 9")
            assert peer.state()[:2] == (True, False)

    async def finish(owner: Any) -> None:
        sockets[2].sendall(frame(4, b"\1a") + frame(5, b"\1b") + frame(6, EOF))
        rows: list[int] = []
        while peers[2].state()[2]:
            rows.append(await bridge._resume(peers[2]))
        assert rows == [1, 1, 0]
        await owner.__aexit__(None, None, None)
        peers[0].close()
        peers[2].close()

    def make_loop() -> asyncio.AbstractEventLoop:
        # macOS closes inherited kqueues on fork. Select has no kernel handle.
        return asyncio.SelectorEventLoop(selectors.SelectSelector())

    with asyncio.Runner(loop_factory=make_loop) as runner, socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        listener.listen()
        listener.settimeout(3)
        owner, bad = runner.run(setup(listener))
        listener.setblocking(False)
        children: list[tuple[int, socket.socket]] = []
        baseline = fd_count()
        for generation in (1, 2):
            assert info()["origin_pid"] == parent
            assert info()["generation"] == generation
            control, child = socket.socketpair()
            control.settimeout(5)
            child.settimeout(10)
            pid = os.fork()
            if pid == 0:
                control.close()
                for _, inherited in children:
                    inherited.close()
                for remote in sockets:
                    remote.close()
                listener.close()
                assert info()["registered_transports"] == 0
                assert info()["origin_pid"] is None
                with child:
                    child.sendall(b"R")
                    assert child.recv(1) == b"G"
                asyncio.run(child_query(peers))
                assert info()["origin_pid"] == os.getpid()
                assert info()["generation"] == generation + 1
                # Compare like-for-like after lazy initialization of the new runtime.
                warm = fd_count()
                asyncio.run(child_query(peers))
                print("child", os.getpid(), generation + 1, warm, fd_count(), flush=True)
                assert fd_count() == warm
                sys.exit(0)

            child.close()
            children.append((pid, control))
            assert control.recv(1) == b"R"
            assert info()["origin_pid"] is None
            assert info()["registered_transports"] == 3
            assert bad.state() == (False, False)
            assert sockets[3].recv(1) == b""
            runner.run(recover())
            assert info()["generation"] == generation + 1
            assert info()["origin_pid"] == parent
            print("parent", parent, generation + 1, baseline, fd_count(), flush=True)
            assert fd_count() - len(children) == baseline - 1

        for pid, _ in children:
            assert os.waitpid(pid, os.WNOHANG) == (0, 0)
        runner.run(finish(owner))
        with pytest.raises(BlockingIOError):
            listener.accept()
        # A child holding even one inherited client fd would delay EOF until exit.
        for remote in sockets[:3]:
            remote.settimeout(0.5)
            assert remote.recv(1) == b""
        for pid, _ in children:
            assert os.waitpid(pid, os.WNOHANG) == (0, 0)
        print("three EOFs without QUIT while both children are alive", flush=True)
        for remote in sockets:
            remote.close()
        for _, control in children:
            with control:
                control.sendall(b"G")
        for pid, _ in children:
            assert os.waitpid(pid, 0) == (pid, 0)


async def rollover(
    source: object, expected: list[bytes], *, change: bool = False,
    observe: list[object] | None = None,
) -> None:
    ends: list[int] = []
    async with endpoint() as (port, reader, accepted):
        async with bridge._acquire(port) as peer:
            writer = await accepted
            task = asyncio.create_task(bridge._executemany(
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
                writer.write(frame(1, OK))
            assert await task == len(expected)
            assert ends == list(range(1, len(expected) + 1))
            assert peer.state()[5:7] == (len(expected), len(expected))
        assert await reader.read() == b""


def test_p3_replay_and_cancel() -> None:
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
            async with bridge._acquire(port) as peer:
                def stop(end: int) -> None:
                    assert end == 1
                    assert calls == ["é", "é"]
                    cancel_current()

                task = asyncio.create_task(bridge._executemany(
                    peer, SQL, [item] * 3, limit=len(first), confirmed=stop,
                ))
                assert await receive(reader) == first
                (await accepted).write(frame(1, OK))
                with pytest.raises(asyncio.CancelledError, match="local"):
                    await task
                assert calls == ["é", "é"]
                assert peer.state()[5:7] == (1, 1)
            assert await reader.read() == b""

    asyncio.run(run())


def test_p3_timezone_and_binary() -> None:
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


def test_p3_prepare_snapshot() -> None:
    async def run() -> None:
        async with endpoint() as (port, reader, accepted):
            async with bridge._acquire(port) as peer:
                writer = await accepted
                data = [17]
                task = asyncio.create_task(bridge._execute(peer, "SELECT %s", data, prepared=True))
                assert await receive(reader) == b"\x16SELECT ?"
                data[:] = [50, 51]
                writer.write(frame(1, b"\0\x09\0\0\0\0\0\x01\0\0\0\0") + frame(2, COLUMN) + frame(3, EOF))
                execute = b"\x17\x09\0\0\0\0\1\0\0\0\0\1\x08\0" + (17).to_bytes(8, "little")
                assert await receive(reader) == execute
                writer.write(frame(1, OK))
                await task

    asyncio.run(run())


def test_p3_callback_guards() -> None:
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
            async with bridge._acquire(port) as peer:
                await accepted
                callback = AsyncCall()
                with pytest.raises(TypeError, match="synchronous"):
                    await bridge._execute(peer, "SELECT %s", (native.CustomEscape(1, callback),))
                coroutine = callback(1)

                def unexpected(_: int) -> Coroutine[Any, Any, str]:
                    return coroutine

                with pytest.raises(TypeError, match="coroutine"):
                    item = native.CustomEscape(1, unexpected)
                    await bridge._execute(peer, "SELECT %s", (item,))
                assert inspect.getcoroutinestate(coroutine) == inspect.CORO_CLOSED
                with pytest.raises(TypeError, match="AsyncIterable"):
                    await bridge._executemany(peer, SQL, Dual([1, 2]))
            assert await reader.read() == b""

    asyncio.run(run())


@pytest.mark.parametrize("provider", ["numpy", "pandas", "polars", "pyarrow"])
def test_p3_provider(provider: str) -> None:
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


async def settle(peer: Any, task: asyncio.Task[Any], reusable: bool) -> None:
    while not peer.state()[-1]:
        assert not task.done()
        await asyncio.sleep(0)
    previous = peer.state()[3]
    assert peer.pool_state() == (1, 0)
    assert task.cancel("cut")
    assert peer.pool_state() == (0, 1)
    assert peer.state()[0] is reusable
    assert peer.state()[3:5] == (previous + 1, reusable)
    assert peer.state()[-1]
    with pytest.raises(asyncio.CancelledError, match="cut"):
        await task
    peer.release_cut()
    assert not peer.state()[-1]
    assert peer.pool_state() == (0, 1)
    assert peer.state()[3:5] == (previous + 1, reusable)


@pytest.mark.parametrize("cut", ["set", "stream", "sent", "resume"])
def test_p4_settlement(cut: str) -> None:
    async def run() -> None:
        async with endpoint() as (port, reader, accepted):
            async with bridge._acquire(port) as peer:
                writer = await accepted
                if cut == "resume":
                    header = asyncio.create_task(bridge._execute(peer, "SELECT 1", stream=True))
                    assert await receive(reader) == b"\x03SELECT 1"
                    writer.write(HEADER)
                    assert await header == 0
                    assert peer.state()[2]
                    operation = bridge._resume(peer, cut=1)
                else:
                    operation = bridge._execute(
                        peer, "SET @x=1", stream=cut == "stream", cut=3 if cut == "sent" else 1,
                    )
                peer.queue_slot()
                task = asyncio.create_task(operation)
                if cut == "sent":
                    assert await receive(reader) == b"\x03SET @x=1"
                reusable = cut in ("set", "stream")
                await settle(peer, task, reusable)
                if reusable:
                    assert not peer.state()[2]
                    await exchange(peer, reader, writer)
                else:
                    assert await reader.read() == b""
            assert await reader.read() == b""

    asyncio.run(run())


def tls_context(tmp_path: Path) -> ssl.SSLContext:
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.minimum_version = ssl.TLSVersion.TLSv1_3
    key = tmp_path / "key.pem"
    cert = tmp_path / "cert.pem"
    subprocess.run([
        os.environ.get("SQLAERO_OPENSSL", "openssl"), "req", "-x509", "-newkey",
        "rsa:2048", "-nodes", "-keyout", str(key), "-out", str(cert),
        "-days", "1", "-subj", "/CN=localhost",
    ], check=True, capture_output=True)
    context.load_cert_chain(cert, key)
    return context


async def authenticate(
    reader: asyncio.StreamReader, writer: asyncio.StreamWriter, context: ssl.SSLContext,
) -> None:
    greeting = (
        b"\x0a8.4.0\0\x01\0\0\0abcdefgh\0\x00\xaa\xff\x02\0\x9e\x01\x15"
        + bytes(10) + b"ijklmnopqrst\0caching_sha2_password\0"
    )

    writer.write(frame(0, greeting))
    request = await receive(reader, 1)
    assert len(request) == 32 and int.from_bytes(request[:4], "little") & 0x800
    await writer.start_tls(context)
    assert writer.get_extra_info("ssl_object").version() == "TLSv1.3"
    assert await receive(reader, 2)
    writer.write(frame(3, OK + b"\0"))


def closed_loop() -> None:
    from tempfile import TemporaryDirectory

    def launch(port: int) -> Any:
        async def start() -> Any:
            peer = native._AsyncPeer(native._scalar_types)
            waiter = bridge._Waiter(peer.connect(port, True, 5000))
            waiter.start()
            return waiter

        with asyncio.Runner() as runner:
            return runner.run(start())

    async def run(context: ssl.SSLContext) -> None:
        async with endpoint() as (port, reader, accepted):
            # Withhold the greeting until the client loop has actually closed.
            waiter = await asyncio.to_thread(launch, port)
            assert waiter.get_loop().is_closed()
            assert waiter._post == waiter.get_loop().call_soon_threadsafe
            with pytest.raises(RuntimeError, match="^Event loop is closed$"):
                waiter._post(waiter._wake)
            await authenticate(reader, await accepted, context)
            # Keep the operation alive. Only failed notification can revoke it here.
            assert await asyncio.wait_for(reader.read(), 2) == b""
            assert not waiter.done()
            assert native._async_runtime_info()["registered_transports"] == 1
            reference = weakref.ref(waiter)
            del waiter
            await asyncio.sleep(0)
            gc.collect()
            assert reference() is None
            async with asyncio.timeout(2):
                while native._async_runtime_info()["registered_transports"]:
                    await asyncio.sleep(0)

    with TemporaryDirectory() as directory:
        asyncio.run(run(tls_context(Path(directory))))


def test_p4_tls_preflush(tmp_path: Path) -> None:
    context = tls_context(tmp_path)

    async def run() -> None:
        async with endpoint() as (port, reader, accepted):
            connect = asyncio.create_task(bridge._connect(port, tls=True))
            writer = await accepted
            await authenticate(reader, writer, context)
            peer = await connect
            try:
                peer.queue_slot()
                task = asyncio.create_task(bridge._execute(peer, "SET @x=1", cut=2))
                await settle(peer, task, False)
                assert await reader.read() == b""
            finally:
                peer.close()

    asyncio.run(run())


def test_p4_blocking_isolation() -> None:
    async def run() -> None:
        async with endpoint() as (port, reader, accepted):
            async with bridge._acquire(port) as peer:
                writer = await accepted
                slow = [asyncio.create_task(bridge._slow(peer, 600)) for _ in range(16)]
                await asyncio.sleep(0.05)
                # A short blocking job must queue behind the sixteen sleepers.
                queued = asyncio.create_task(bridge._slow(peer, 1))
                await asyncio.sleep(0.03)
                assert not queued.done()
                start = time.monotonic()
                await exchange(peer, reader, writer)
                elapsed = time.monotonic() - start
                print("query seconds with 16 blocking jobs", elapsed)
                assert elapsed < 0.3
                assert not queued.done()
                slow.append(queued)
                for task in slow:
                    assert task.cancel()
                await asyncio.gather(*slow, return_exceptions=True)
                assert all(task.cancelled() for task in slow)
                await asyncio.sleep(0.65)
            assert await reader.read() == b""

    asyncio.run(run())


if __name__ == "__main__":
    if sys.argv[1] == "fork":
        forks()
    elif sys.argv[1] == "closed":
        closed_loop()
    elif sys.argv[1] == "sigint":
        with asyncio.Runner() as main_runner:
            main_runner.run(interrupt())
    else:
        shutdown()
