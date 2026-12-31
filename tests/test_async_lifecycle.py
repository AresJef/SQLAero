"""End-to-end cancellation, fork and settlement probes."""

import asyncio
import gc
from importlib import import_module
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
import weakref

import pytest

if __name__ == "__main__":
    sys.path.insert(0, str(Path(__file__).resolve().parent.parent))

from sqlaero import AsyncPool, ConnectOptions, CustomEscape
from sqlaero.errors import InterfaceError, OperationalTimeoutError, SQLAeroErrorCode
from tests._support import async_probe
from tests._support.loopback import endpoint, assert_fork_drops_client
from tests._support.subprocess_runner import isolated_file as isolated, supervised_fork
from tests._support.wire import OK, frame, receive

bridge: Any = import_module("sqlaero._async_bridge")
native: Any = import_module("sqlaero._sqlaero")
SQL = "INSERT t VALUES (%s)"
EOF = b"\xfe\0\0\x02\0"
COLUMN = b"\x03def\0\0\0\x01x\0\x0c\x2d\0\x80\0\0\0\xfd\0\0\0\0\0"


HEADER = frame(1, b"\1") + frame(2, COLUMN) + frame(3, EOF)


async def exchange(peer: Any, reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
    task = asyncio.create_task(async_probe._execute(peer, "SELECT 9"))
    assert await receive(reader) == b"\x03SELECT 9"
    writer.write(frame(1, OK))
    await task


@pytest.mark.parametrize("eager", [False, True])
@pytest.mark.parametrize("packet", [1, 2])
@pytest.mark.internal_probe
def test_attach_barrier(eager: bool, packet: int) -> None:
    calls: list[int] = []

    def convert(value: int) -> str:
        calls.append(value)
        # The second conversion belongs to the first packet's lookahead.
        if len(calls) == 2 * packet - 1:
            task = asyncio.current_task()
            assert task is not None
            task.cancel("local")
        return "1"

    async def run() -> None:
        if eager:
            asyncio.get_running_loop().set_task_factory(asyncio.eager_task_factory)
        async with endpoint() as (port, reader, accepted):
            async with async_probe._acquire(port) as peer:
                writer = await accepted
                data = [CustomEscape(i, convert) for i in range(1, 2 * packet)]
                task = asyncio.create_task(async_probe._executemany(peer, SQL, data, limit=20))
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


@pytest.mark.parametrize("mode", ["sigint", "exit", "closed"])
@pytest.mark.internal_probe
def test_runner_shutdown(mode: str) -> None:
    isolated(__file__, mode)


async def interrupt() -> None:
    def convert(_: int) -> str:
        signal.raise_signal(signal.SIGINT)
        return "1"

    async with endpoint() as (port, reader, accepted):
        async with async_probe._acquire(port) as peer:
            writer = await accepted
            with pytest.raises(asyncio.CancelledError):
                await async_probe._execute(peer, "SELECT %s", (CustomEscape(1, convert),))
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


@pytest.mark.internal_probe
def test_acquire_ownership(monkeypatch: pytest.MonkeyPatch) -> None:
    with pytest.warns(RuntimeWarning, match="unconsumed"):
        unused = async_probe._acquire(1)
        del unused
        gc.collect()

    async def run() -> None:
        async with endpoint() as (port, reader, accepted):
            owner = async_probe._acquire(port)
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
            owner = async_probe._acquire(port)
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
            task = asyncio.create_task(async_probe._acquire(port).__aenter__())
            with pytest.raises(asyncio.CancelledError, match="unclaimed"):
                await task
            await accepted
            assert await reader.read() == b""

    asyncio.run(run())


@pytest.mark.skipif(not hasattr(os, "fork"), reason="requires fork")
@pytest.mark.internal_probe
def test_quiescent_forks() -> None:
    isolated(__file__, "fork")


def fd_count() -> int:
    directory = Path("/dev/fd")
    return len(os.listdir(directory if directory.exists() else "/proc/self/fd"))


async def child_query(peers: list[Any]) -> None:
    for inherited in peers:
        with pytest.raises(InterfaceError) as error:
            inherited.check()
        assert error.value.code == SQLAeroErrorCode.ASYNC_EVENT_LOOP == 65560
    async with endpoint() as (port, reader, accepted):
        async with async_probe._acquire(port) as peer:
            await exchange(peer, reader, await accepted)


def forks() -> None:
    if sys.platform == "win32":
        raise NotImplementedError("The fork probe requires Unix")
    info = native._async_runtime_info
    peers: list[Any] = []
    sockets: list[socket.socket] = []
    parent = os.getpid()

    async def setup(listener: socket.socket) -> Any:
        port = listener.getsockname()[1]
        owner = async_probe._acquire(port)
        for connect in (async_probe._connect(port), owner.__aenter__(), async_probe._connect(port)):
            peers.append(await connect)
            remote, _ = listener.accept()
            remote.settimeout(2)
            sockets.append(remote)
        bad = native._async_loopback(port, True)
        failed, _ = listener.accept()
        failed.settimeout(2)
        sockets.append(failed)
        sockets[2].sendall(HEADER)
        assert await async_probe._execute(peers[2], "SELECT 1", stream=True) == 0
        assert sockets[2].recv(13, socket.MSG_WAITALL) == frame(0, b"\x03SELECT 1")
        assert info()["registered_transports"] == 4
        return owner, bad

    async def recover() -> None:
        for index, peer in enumerate(peers):
            assert peer.state()[:3] == (True, True, index == 2)
        for peer, remote in zip(peers[:2], sockets[:2], strict=True):
            remote.sendall(frame(1, OK))
            await async_probe._execute(peer, "SELECT 9")
            assert remote.recv(13, socket.MSG_WAITALL) == frame(0, b"\x03SELECT 9")
            assert peer.state()[:2] == (True, False)

    async def finish(owner: Any) -> None:
        sockets[2].sendall(frame(4, b"\1a") + frame(5, b"\1b") + frame(6, EOF))
        rows: list[int] = []
        while peers[2].state()[2]:
            rows.append(await async_probe._resume(peers[2]))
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


@pytest.mark.internal_probe
def test_prepare_snapshot() -> None:
    async def run() -> None:
        async with endpoint() as (port, reader, accepted):
            async with async_probe._acquire(port) as peer:
                writer = await accepted
                data = [17]
                task = asyncio.create_task(async_probe._execute(peer, "SELECT %s", data, prepared=True))
                assert await receive(reader) == b"\x16SELECT ?"
                data[:] = [50, 51]
                writer.write(frame(1, b"\0\x09\0\0\0\0\0\x01\0\0\0\0") + frame(2, COLUMN) + frame(3, EOF))
                execute = b"\x17\x09\0\0\0\0\1\0\0\0\0\1\x08\0" + (17).to_bytes(8, "little")
                assert await receive(reader) == execute
                writer.write(frame(1, OK))
                await task

    asyncio.run(run())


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
@pytest.mark.internal_probe
def test_settlement(cut: str) -> None:
    async def run() -> None:
        async with endpoint() as (port, reader, accepted):
            async with async_probe._acquire(port) as peer:
                writer = await accepted
                if cut == "resume":
                    header = asyncio.create_task(async_probe._execute(peer, "SELECT 1", stream=True))
                    assert await receive(reader) == b"\x03SELECT 1"
                    writer.write(HEADER)
                    assert await header == 0
                    assert peer.state()[2]
                    operation = async_probe._resume(peer, cut=1)
                else:
                    operation = async_probe._execute(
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
    ], check=True, capture_output=True, timeout=30)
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


@pytest.mark.internal_probe
def test_tls_preflush(tmp_path: Path) -> None:
    context = tls_context(tmp_path)

    async def run() -> None:
        async with endpoint() as (port, reader, accepted):
            connect = asyncio.create_task(async_probe._connect(port, tls=True))
            writer = await accepted
            await authenticate(reader, writer, context)
            peer = await connect
            try:
                peer.queue_slot()
                task = asyncio.create_task(async_probe._execute(peer, "SET @x=1", cut=2))
                await settle(peer, task, False)
                assert await reader.read() == b""
            finally:
                peer.close()

    asyncio.run(run())


async def acquire_timeout_with_busy_blocking_gate(count: int) -> None:
    peer = native._AsyncPeer(native._scalar_types)
    pool = AsyncPool(ConnectOptions(user="offline"), max_size=1, acquire_timeout=0.045)
    held = getattr(pool, "_start")(False)
    slow = [bridge._Waiter(peer.slow(600)) for _ in range(count)]
    try:
        for waiter in slow:
            waiter.start()
        async with asyncio.timeout(0.2):
            with pytest.raises(OperationalTimeoutError) as error:
                await pool.acquire()
        assert error.value.code == 65557
        assert all(not waiter.done() for waiter in slow)
        stats = pool.stats()
        assert (stats.waiting, stats.timeouts, stats.cancellations) == (0, 1, 0)
    finally:
        del held
        await pool.close()
        async with asyncio.timeout(3):
            await asyncio.gather(*slow)
        for waiter in slow:
            assert waiter.operation.deliver() == 0


def blocked_timeout_posts_preserve_native_capacity() -> None:
    from tests._support.subprocess_runner import isolated as run_isolated

    run_isolated("""
        import asyncio
        import threading
        from functools import partial
        from sqlaero import _async_bridge as bridge
        from sqlaero.errors import OperationalTimeoutError

        async def run():
            loop = asyncio.get_running_loop()
            release = threading.Event()
            saturated = asyncio.Event()
            lock = threading.Lock()
            active = peak = 0
            stalled = []

            order = []

            def block(index, callback):
                nonlocal active, peak
                with lock:
                    order.append(index)
                    active += 1
                    peak = max(peak, active)
                    if active == 2:
                        loop.call_soon_threadsafe(saturated.set)
                try:
                    if not release.wait(5):
                        stalled.append(callback)
                finally:
                    with lock:
                        active -= 1
                return loop.call_soon_threadsafe(callback)

            peer = native._AsyncPeer(native._scalar_types)
            options = sqlaero.ConnectOptions(user="offline")
            pools = [sqlaero.AsyncPool(options, max_size=1, acquire_timeout=0.05)
                     for _ in range(20)]
            held = [pool._start(False) for pool in pools]
            waiters = []

            def submit(index, count):
                for _ in range(count):
                    waiter = bridge._Waiter(pools[index]._start(False))
                    waiter._post = partial(block, index)
                    waiters.append(waiter)
                    waiter.start()

            try:
                # Occupy both workers with long queues before adding short queues.
                submit(0, 64)
                submit(1, 64)
                async with asyncio.timeout(2):
                    await saturated.wait()
                    for index in range(2, len(pools)):
                        submit(index, 1)
                    while any(pool.stats().waiting for pool in pools):
                        await asyncio.sleep(0)
                    assert [pool.stats().timeouts for pool in pools] == [64, 64] + [1] * 18
                    jobs = [bridge._Waiter(peer.slow(0)) for _ in range(16)]
                    for job in jobs:
                        job.start()
                    await asyncio.gather(*jobs)
                    assert all(job.operation.deliver() == 0 for job in jobs)
                    assert not any(waiter.done() for waiter in waiters)
            finally:
                release.set()
            async with asyncio.timeout(3):
                await asyncio.gather(*waiters)
            assert peak == 2 and active == 0 and not stalled
            first_short = next(i for i, index in enumerate(order) if index >= 2)
            assert first_short < 64, order
            for waiter in waiters:
                try:
                    waiter.operation.deliver()
                except OperationalTimeoutError as error:
                    assert error.code == 65557
                else:
                    raise AssertionError("missing timeout")
            held.clear()
            for pool in pools:
                await pool.close()

        asyncio.run(run())
    """)


@pytest.mark.internal_probe
def test_blocking_isolation() -> None:
    for count in (0, 15, 16):
        asyncio.run(acquire_timeout_with_busy_blocking_gate(count))
    blocked_timeout_posts_preserve_native_capacity()

    async def run() -> None:
        async with endpoint() as (port, reader, accepted):
            async with async_probe._acquire(port) as peer:
                writer = await accepted
                submitted = asyncio.Event()
                slow = [bridge._Waiter(peer.slow(600)) for _ in range(16)]

                def submit() -> None:
                    for waiter in slow:
                        waiter.start()
                    submitted.set()

                asyncio.get_running_loop().call_soon(submit)
                await asyncio.wait_for(submitted.wait(), 2)
                queued = bridge._Waiter(peer.slow(1))
                queued.start()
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
                assert await asyncio.wait_for(async_probe._slow(peer, 1), 3) == 0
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


@pytest.mark.parametrize("stage", ["header", "rows", "SET @x=1", "COMMIT"])
@pytest.mark.internal_probe
def test_cancel_after_wake(stage: str, monkeypatch: pytest.MonkeyPatch) -> None:
    async def run() -> None:
        async with endpoint() as (port, reader, accepted):
            async with async_probe._acquire(port) as peer:
                writer = await accepted
                stream = stage in ("header", "rows")
                sql = "SELECT 1" if stream else stage
                if stage == "rows":
                    header = asyncio.create_task(async_probe._execute(peer, sql, stream=True))
                    assert await receive(reader) == b"\x03SELECT 1"
                    writer.write(HEADER)
                    assert await header == 0
                    assert peer.state()[2]
                    operation = async_probe._resume(peer)
                else:
                    operation = async_probe._execute(peer, sql, stream=stream)
                before = peer.state()[3]
                wake = bridge._Waiter._wake

                def cancel(waiter: Any) -> None:
                    wake(waiter)
                    assert waiter.done() and not waiter.cancel()
                    assert task.cancel("unclaimed")

                with monkeypatch.context() as patch:
                    patch.setattr(bridge._Waiter, "_wake", cancel)
                    task = asyncio.create_task(operation)
                    if stage == "rows":
                        writer.write(frame(4, b"\x011"))
                    else:
                        assert await receive(reader) == b"\x03" + sql.encode()
                        writer.write(HEADER if stream else frame(1, OK))
                    with pytest.raises(asyncio.CancelledError, match="unclaimed"):
                        await task
                assert peer.state()[2:4] == (False, before + 1)
                if stream:
                    assert await reader.read() == b""
                    with pytest.raises(InterfaceError) as error:
                        await async_probe._execute(peer, "SELECT 9")
                    assert error.value.code == 65537
                else:
                    assert peer.state()[4:7] == (True, 1, 0)
                    await exchange(peer, reader, writer)

    asyncio.run(run())


def stream_request(peer: Any) -> Any:
    batch = native._AsyncBatch(native._scalar_types, "SELECT 1", None, False, False, 5000)
    try:
        return peer.request(batch.next("utf8mb4", 1024, False, False), True)
    finally:
        batch.close()


@pytest.mark.parametrize("rows", [False, True])
@pytest.mark.internal_probe
def test_stream_closed_loop(rows: bool) -> None:
    def launch(port: int) -> tuple[Any, Any, int]:
        async def start() -> tuple[Any, Any, int]:
            peer = await async_probe._connect(port)
            if rows:
                assert await async_probe._execute(peer, "SELECT 1", stream=True) == 0
            before = peer.state()[3]
            waiter = bridge._Waiter(peer.request(None, True) if rows else stream_request(peer))
            waiter.start()
            return peer, waiter, before

        return asyncio.run(start())

    def snapshot(peer: Any, loop: Any) -> Any:
        # Restore the owner identity only for the synchronous state probe.
        low: Any = import_module("_asyncio")
        low._set_running_loop(loop)
        try:
            return peer.state()
        finally:
            low._set_running_loop(None)

    async def run() -> None:
        async with endpoint() as (port, reader, accepted):
            client = asyncio.create_task(asyncio.to_thread(launch, port))
            writer = await accepted
            assert await receive(reader) == b"\x03SELECT 1"
            if rows:
                writer.write(HEADER)
            peer, waiter, before = await client
            loop = waiter.get_loop()
            assert loop.is_closed() and waiter._post == loop.call_soon_threadsafe
            writer.write(frame(4, b"\x011") if rows else HEADER)
            assert await reader.read() == b""
            assert not waiter.done()
            state = await asyncio.to_thread(snapshot, peer, loop)
            assert state[:4] == (False, False, False, before + 1)

    asyncio.run(run())


@pytest.mark.parametrize("action", ["close", "interrupt", "deliver"])
@pytest.mark.internal_probe
def test_ready_stream_ownership(action: str) -> None:
    async def run() -> None:
        async with endpoint() as (port, reader, accepted):
            async with async_probe._acquire(port) as peer:
                writer = await accepted
                op = stream_request(peer)
                coro = bridge._run(op)
                waiter = coro.send(None)
                assert await receive(reader) == b"\x03SELECT 1"
                writer.write(HEADER)
                while not waiter.done():
                    await asyncio.sleep(0)
                if action == "deliver":
                    async def foreign() -> None:
                        with pytest.raises(InterfaceError) as error:
                            op.deliver()
                        assert error.value.code == 65560

                    await asyncio.to_thread(asyncio.run, foreign())
                    with pytest.raises(StopIteration) as result:
                        coro.send(None)
                    assert result.value.value == 0
                    op.cancel()
                    assert peer.state()[2]
                    writer.write(frame(4, b"\x011") + frame(5, EOF))
                    assert await async_probe._resume(peer) == 1
                    assert await async_probe._resume(peer) == 0
                    await exchange(peer, reader, writer)
                else:
                    if action == "close":
                        coro.close()
                    else:
                        with pytest.raises(KeyboardInterrupt):
                            coro.throw(KeyboardInterrupt())
                    assert await reader.read() == b""
                    assert peer.state()[2:4] == (False, 1)

    asyncio.run(run())


@pytest.mark.internal_probe
def test_prepare_cancel_write_gate(monkeypatch: pytest.MonkeyPatch) -> None:
    async def run() -> None:
        async with endpoint(allow_reset=True) as (port, reader, accepted):
            async with async_probe._acquire(port) as peer:
                writer = await accepted
                attached: list[Any] = []
                start = bridge._Waiter.start

                def capture(waiter: Any) -> None:
                    start(waiter)
                    attached.append(waiter)

                monkeypatch.setattr(bridge._Waiter, "start", capture)
                task = asyncio.create_task(async_probe._execute(peer, "SELECT %s", [17], prepared=True))
                assert await receive(reader) == b"\x16SELECT ?"
                waiter, = attached
                posted = False

                def profile(_: Any, event: str, func: Any) -> None:
                    nonlocal posted
                    if event == "c_return" and getattr(func, "__self__", None) is waiter:
                        if func.__name__ == "cancel" and waiter.cancelled():
                            posted = True
                            writer.write(frame(1, b"\0\x09\0\0\0\0\0\x01\0\0\0\0")
                                         + frame(2, COLUMN) + frame(3, EOF))
                            assert peer.state()[3:5] == (1, False)

                previous = sys.getprofile()
                sys.setprofile(profile)
                try:
                    assert task.cancel("prepare")
                finally:
                    sys.setprofile(previous)
                assert posted
                with pytest.raises(asyncio.CancelledError) as error:
                    await task
                assert error.value.args == ("prepare",)
                # A late PREPARE response can hit an already retired socket.
                received = bytearray()
                try:
                    while chunk := await reader.read(128):
                        received.extend(chunk)
                except ConnectionResetError:
                    # StreamReader raises a pending reset before returning buffered bytes.
                    received.extend(vars(reader)["_buffer"])
                assert received == b""
                assert peer.state()[:4] == (False, False, False, 1)

    asyncio.run(run())


@pytest.mark.parametrize("action", ["deliver", "cancel", "clear"])
@pytest.mark.internal_probe
def test_operation_releases_waiter_reference(action: str) -> None:
    import ctypes

    def references(op: Any) -> int:
        return sum(isinstance(item, weakref.ReferenceType) for item in gc.get_referents(op))

    async def run() -> None:
        async with endpoint() as (port, reader, accepted):
            async with async_probe._acquire(port) as peer:
                writer = await accepted
                op = stream_request(peer)
                waiter = bridge._Waiter(op)
                waiter.start()
                assert await receive(reader) == b"\x03SELECT 1"
                assert references(op) == 1
                if action == "deliver":
                    writer.write(HEADER)
                    await asyncio.wait_for(waiter, 3)
                    op.deliver()
                elif action == "cancel":
                    op.cancel()
                else:
                    # PyO3 exposes __clear__ only through the stable Py_tp_clear slot.
                    get_slot = ctypes.pythonapi.PyType_GetSlot
                    get_slot.argtypes = (ctypes.py_object, ctypes.c_int)
                    get_slot.restype = ctypes.c_void_p
                    clear = ctypes.PYFUNCTYPE(ctypes.c_int, ctypes.py_object)(get_slot(type(op), 51))
                    assert clear(op) == 0
                assert references(op) == 0

    asyncio.run(run())


@pytest.mark.skipif(not hasattr(os, "fork"), reason="requires fork")
@pytest.mark.internal_probe
def test_fork_ignores_unix_socket_pair() -> None:
    supervised_fork(__name__, "fork_socket_pair")


def fork_socket_pair() -> None:
    getpeername = socket.socket.getpeername

    def checked_peer(probe: socket.socket) -> Any:
        address = getpeername(probe)
        # Some runtimes return a Unix address even when fromfd specified AF_INET.
        if probe.family == socket.AF_INET and isinstance(address, (str, bytes)):
            raise ValueError("Invalid address type")
        return address

    async def run() -> None:
        async with endpoint() as (port, _, accepted):
            peer = await async_probe._connect(port)
            try:
                await accepted
                left, right = socket.socketpair()  # AF_UNIX on fork-capable platforms.
                with left, right, pytest.MonkeyPatch.context() as patch:
                    patch.setattr(socket.socket, "getpeername", checked_peer)
                    assert_fork_drops_client(port)
                    left.sendall(b"x")
                    assert right.recv(1) == b"x"
            finally:
                peer.close()

    asyncio.run(run())


@pytest.mark.skipif(not hasattr(os, "fork"), reason="requires fork")
def test_fork_cancels_undelivered_operation() -> None:
    from tests._support.loopback import capture
    from tests._support.commands import expect_command, silence

    def server(peer: socket.socket) -> None:
        expect_command(peer, b"\x03DO 1", OK)
        silence(peer)

    with capture(server) as settings:
        supervised_fork(__name__, "fork_undelivered", settings.port)


def fork_undelivered(port: int) -> None:
    from sqlaero import ConnectOptions, SSL, aconnect

    settings = ConnectOptions(user="fixture", port=port, ssl=SSL(mode="DISABLED"), operation_timeout=5)

    async def run() -> None:
        with pytest.MonkeyPatch.context() as monkeypatch:
            conn = await aconnect(settings)
            ready = asyncio.Event()
            # Park the result with its lease outside the runtime. Shutting
            # down Tokio alone cannot close the descriptor in this slot.
            def park(waiter: Any) -> None:
                ready.set()

            monkeypatch.setattr(bridge._Waiter, "_wake", park)
            task = asyncio.ensure_future(conn.cursor().execute("DO 1"))
            try:
                await asyncio.wait_for(ready.wait(), 3)
                assert_fork_drops_client(settings.port)
                assert conn.closed
            finally:
                task.cancel()
                with pytest.raises(asyncio.CancelledError):
                    await task

    asyncio.run(run())
