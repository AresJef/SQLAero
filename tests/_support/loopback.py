"""Owned synchronous and asynchronous loopback endpoints."""

from __future__ import annotations

import asyncio
from collections.abc import AsyncGenerator, Callable, Generator
from concurrent.futures import Future, ThreadPoolExecutor
from contextlib import asynccontextmanager, contextmanager
import os
from pathlib import Path
import socket
import sys
from threading import Event
from typing import TYPE_CHECKING

from .wire import initialize

if TYPE_CHECKING:
    from sqlaero import Connection, ConnectOptions


@contextmanager
def connection(
    script: Callable[[socket.socket], None], *, multi: bool = True, limit: int = 32 * 1024,
    send_limit: int = 64 * 1024 * 1024, statement_cache_size: int = 0,
) -> Generator[Connection]:
    from sqlaero import SSL, connect

    # Fixed packet scripts expect one-shot handles unless they opt into reuse.
    with socket.socket() as listener, ThreadPoolExecutor(max_workers=1) as executor:
        listener.bind(('127.0.0.1', 0))
        listener.listen(1)
        listener.settimeout(5)

        def run() -> None:
            with listener.accept()[0] as peer:
                peer.settimeout(5)
                initialize(peer, multi)
                script(peer)

        future = executor.submit(run)
        try:
            with connect(
                user='fixture', host='127.0.0.1', port=listener.getsockname()[1],
                ssl=SSL(mode='DISABLED'), multi_statements=multi, autocommit=True,
                operation_timeout=3, connect_timeout=3, result_memory_limit=limit, max_allowed_packet=send_limit,
                statement_cache_size=statement_cache_size,
            ) as connection:
                yield connection
        finally:
            future.result(timeout=6)


@contextmanager
def capture(
    *scripts: Callable[[socket.socket], None], raw: bool = False, database: bytes | None = None,
    capabilities: int = 0,
) -> Generator[ConnectOptions]:
    from sqlaero import ConnectOptions, SSL

    with socket.socket() as listener, ThreadPoolExecutor(len(scripts) + 1) as workers:
        listener.bind(("127.0.0.1", 0))
        listener.listen()
        listener.settimeout(8)

        def handle(slot: Future[socket.socket], script: Callable[[socket.socket], None]) -> None:
            with slot.result() as peer:
                peer.settimeout(8)
                if not raw:
                    initialize(peer, True, database=database, capabilities=capabilities)
                script(peer)

        slots = [Future[socket.socket]() for _ in scripts]
        started = Event()

        def serve() -> None:
            try:
                started.set()
                for slot in slots:
                    # A failed thread start can leave serve queued for a released handler.
                    if slot.cancelled():
                        return
                    conn, _ = listener.accept()
                    slot.set_result(conn)
            finally:
                for slot in slots:
                    slot.cancel()
            for job in jobs:
                job.result()

        try:
            # Reserve every handler before short-lived peers can return workers to the pool.
            jobs = [workers.submit(handle, slot, script) for slot, script in zip(slots, scripts)]
            server = workers.submit(serve)
            # Keep startup cleanup active until serve has entered its try block.
            if not started.wait(8):
                raise TimeoutError("loopback server did not start")
        except BaseException:
            # Submission can be interrupted before serve can release waiting handlers.
            for slot in slots:
                slot.cancel()
            raise

        yield ConnectOptions(user="fixture", port=listener.getsockname()[1],
                             ssl=SSL(mode="DISABLED"), operation_timeout=5)
        server.result()


@asynccontextmanager
async def endpoint(*, allow_reset: bool = False) -> AsyncGenerator[tuple[int, asyncio.StreamReader, asyncio.Future[asyncio.StreamWriter]]]:
    reader = asyncio.StreamReader()
    accepted: asyncio.Future[asyncio.StreamWriter] = asyncio.get_running_loop().create_future()

    def connected(source: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
        if source is not reader:
            raise AssertionError()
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
                    try:
                        await writer.wait_closed()
                    except ConnectionResetError:
                        if not allow_reset:
                            raise


def assert_fork_drops_client(port: int | None) -> None:
    if port is None:
        raise AssertionError()
    if sys.platform == "win32":
        raise NotImplementedError("The fork probe requires Unix")

    def clients() -> list[int]:
        found: list[int] = []
        directory = Path("/dev/fd")
        for name in os.listdir(directory if directory.exists() else "/proc/self/fd"):
            if not name.isdecimal():
                continue
            try:
                with socket.fromfd(int(name), socket.AF_INET, socket.SOCK_STREAM) as probe:
                    if probe.getpeername() == ("127.0.0.1", port):
                        found.append(int(name))
            except (OSError, ValueError):
                continue
        return found

    if len(clients()) != 1:
        raise AssertionError()
    from threading import active_count
    if active_count() != 1:
        raise AssertionError()
    pid = os.fork()
    if pid == 0:
        try:
            os._exit(int(bool(clients())))
        except BaseException:
            os._exit(2)
    if os.waitpid(pid, 0) != (pid, 0):
        raise AssertionError()
