"""Observe every client byte after a known command boundary on loopback."""
# pyright: reportPrivateUsage=false

import asyncio
from collections.abc import Callable, Generator
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
import socket
from threading import Event
from typing import Any

import pytest
from sqlaero import AsyncConnection, AsyncPool, ConnectOptions, CustomEscape, SSL, aconnect
from sqlaero import _async_bridge
from sqlaero.errors import InterfaceError
from test_buffered_reader import column
from test_streaming_state_machine import _initialize, _ok, _request, _rows, _send


@contextmanager
def capture(*scripts: Callable[[socket.socket], None]) -> Generator[ConnectOptions]:
    with socket.socket() as listener, ThreadPoolExecutor(len(scripts) + 1) as workers:
        listener.bind(("127.0.0.1", 0))
        listener.listen()
        listener.settimeout(8)

        def handle(peer: socket.socket, script: Callable[[socket.socket], None]) -> None:
            with peer:
                peer.settimeout(8)
                _initialize(peer, True)
                script(peer)

        def serve() -> None:
            jobs = [workers.submit(handle, listener.accept()[0], script) for script in scripts]
            for job in jobs:
                job.result()

        server = workers.submit(serve)
        yield ConnectOptions(user="fixture", port=listener.getsockname()[1],
                             ssl=SSL(mode="DISABLED"), operation_timeout=5)
        server.result()


def silence(peer: socket.socket) -> None:
    tail = bytearray()
    while chunk := peer.recv(4096):
        tail.extend(chunk)
    assert tail == b""


def quit_only(peer: socket.socket) -> None:
    assert _request(peer) == b"\x01"
    silence(peer)


async def wait_until(ready: Callable[[], bool]) -> None:
    async with asyncio.timeout(4):
        while not ready():
            await asyncio.sleep(0.001)


async def checkout(pool: AsyncPool) -> AsyncConnection:
    return await pool.acquire()


@pytest.mark.parametrize("kind", ["transaction", "pool_transaction", "stream", "pool_stream",
                                  "direct", "connection", "clean", "dirty"])
def test_cancel_exit(kind: str) -> None:
    pooled = kind in ("pool_transaction", "pool_stream", "clean", "dirty")

    def original(peer: socket.socket) -> None:
        if kind in ("transaction", "pool_transaction", "dirty"):
            assert _request(peer) == b"\x03START TRANSACTION"
            _send(peer, [_ok(3)])
        if kind in ("stream", "pool_stream"):
            assert _request(peer) == b"\x03SELECT 1"
            # Withhold rows and EOF so even a read-only drain would stall.
            _send(peer, _rows([column("x")], [(b"1",)])[:2])
        if kind == "clean":
            assert _request(peer) == b"\x0e"
            _send(peer, [_ok()])
            quit_only(peer)
        else:
            silence(peer)

    async def run(settings: ConnectOptions) -> None:
        pool = AsyncPool(settings, max_size=1)
        conn = None
        first = second = None
        manager: Any
        if kind == "pool_transaction":
            manager = pool.transaction()
        elif kind in ("direct", "clean", "dirty"):
            manager = pool.acquire() if pooled else aconnect(settings)
        else:
            conn = await (pool.acquire() if pooled else aconnect(settings))
            if kind == "connection":
                manager = conn
            elif kind == "transaction":
                manager = conn.transaction()
            else:
                manager = conn.cursor(streaming=True)
        yielded = Event()
        error = asyncio.CancelledError("body")
        with pytest.raises(asyncio.CancelledError) as caught:
            async with manager as value:
                if kind in ("direct", "clean", "dirty", "pool_transaction"):
                    conn = value
                if kind == "dirty":
                    assert conn is not None
                    await conn.begin()
                if kind in ("stream", "pool_stream"):
                    await value.execute("SELECT 1")
                if pooled:
                    first = asyncio.create_task(checkout(pool))
                    second = asyncio.create_task(checkout(pool))
                    await wait_until(lambda: pool.stats().waiting == 2)
                asyncio.get_running_loop().call_soon(yielded.set)
                raise error
        assert caught.value is error and not yielded.is_set()
        assert conn is not None and conn.closed
        if pooled:
            assert first is not None and second is not None
            successor = await asyncio.wait_for(first, 4)
            assert not second.done()
            if kind == "clean":
                assert await successor.ping()
            assert pool.stats().discards == int(kind != "clean")
            assert pool.stats().cancellations == int(kind != "clean")
            await successor.close()
            await (await asyncio.wait_for(second, 4)).close()
        await pool.close()

    scripts = [original]
    if pooled and kind != "clean":
        scripts.append(quit_only)
    with capture(*scripts) as settings:
        asyncio.run(run(settings))


@pytest.mark.parametrize("mode", ["body", "close", "deadline"])
def test_cancel_pool_shutdown(monkeypatch: pytest.MonkeyPatch, mode: str) -> None:
    async def run(settings: ConnectOptions) -> None:
        pool = AsyncPool(settings, min_size=2)
        if mode == "body":
            yielded = Event()
            with pytest.raises(asyncio.CancelledError):
                async with pool:
                    assert pool.stats().idle == 2
                    asyncio.get_running_loop().call_soon(yielded.set)
                    raise asyncio.CancelledError
            assert not yielded.is_set()
        else:
            await pool.open()
            held: list[object] = []
            def hold(waiter: object) -> None:
                held.append(waiter)

            monkeypatch.setattr(_async_bridge._Waiter, "start", hold)
            task = asyncio.create_task(pool.close())
            await wait_until(lambda: len(held) == 2)
            if mode == "close":
                task.cancel()
                with pytest.raises(asyncio.CancelledError):
                    await task
            else:
                await asyncio.wait_for(task, 4)
        assert pool.closed and pool.stats().total == 0

    with capture(silence, silence) as settings:
        asyncio.run(run(settings))


def test_cancel_before_and_after_send() -> None:
    sent = Event()

    def script(peer: socket.socket) -> None:
        assert _request(peer) == b"\x0e"
        _send(peer, [_ok()])
        assert _request(peer) == b"\x03DO 2"
        sent.set()
        silence(peer)

    async def run(settings: ConnectOptions) -> None:
        conn = await aconnect(settings)
        cur = conn.cursor()

        def convert(value: object) -> str:
            task = asyncio.current_task()
            assert task is not None
            task.cancel("before")
            return str(value)

        with pytest.raises(asyncio.CancelledError, match="before"):
            await asyncio.create_task(cur.executemany("DO %s", [(CustomEscape(1, convert),)]))
        assert await conn.ping()
        pending = asyncio.create_task(cur.execute("DO 2"))
        await wait_until(sent.is_set)
        pending.cancel()
        with pytest.raises(asyncio.CancelledError):
            await pending
        assert conn.closed

    with capture(script) as settings:
        asyncio.run(run(settings))


def test_rollback_failure_preserves_primary() -> None:
    def script(peer: socket.socket) -> None:
        assert _request(peer) == b"\x03START TRANSACTION"
        _send(peer, [_ok(3)])
        assert _request(peer) == b"\x03ROLLBACK AND NO CHAIN NO RELEASE"
        _send(peer, [b"\xff\x28\x04#42000bad"])
        silence(peer)

    async def run(settings: ConnectOptions) -> None:
        conn = await aconnect(settings)
        primary = InterfaceError("body", code=65537, is_server_error=False)
        with pytest.raises(InterfaceError) as caught:
            async with conn.transaction():
                raise primary
        assert caught.value is primary and conn.closed
        assert primary.error_info.additional_errors[0].code == 1064

    with capture(script) as settings:
        asyncio.run(run(settings))
