"""Scripted command expectations and async pool observations."""

from __future__ import annotations

from collections.abc import Generator, Callable
from contextlib import contextmanager
import socket
from threading import Event
from typing import TYPE_CHECKING

import pytest

from .loopback import connection
from .wire import STATEMENT, column, ok, request, rows, send

if TYPE_CHECKING:
    from sqlaero import AsyncConnection, AsyncPool, Connection


def silence(peer: socket.socket) -> None:
    tail = bytearray()
    while chunk := peer.recv(4096):
        tail.extend(chunk)
    if tail:
        raise AssertionError(("unexpected trailing bytes", tail))


def quit_only(peer: socket.socket) -> None:
    if request(peer) != b"\x01":
        raise AssertionError()
    silence(peer)


async def checkout(pool: AsyncPool) -> AsyncConnection:
    return await pool.acquire()


def acknowledge(p: socket.socket, b: bytes, status: int = 2) -> None:
    got = request(p)
    if got != b:
        raise AssertionError((got, b))
    send(p, [ok(status)])


def begin(p: socket.socket) -> None:
    acknowledge(p, b"\x03START TRANSACTION", 3)


def expect_command(
    peer: socket.socket, expected: bytes, response: bytes | None = None
) -> None:
    got = request(peer)
    if got != expected:
        raise AssertionError((got, expected))
    if response:
        send(peer, [response])


DUPLICATE_KEY = b"\xff\x26\x04#23000duplicate"


def refresh(p: socket.socket, err: bool = False) -> None:
    got = request(p)
    if not got.startswith(b"\x03SELECT @@SESSION.character_set_client,"):
        raise AssertionError(got)
    vals = (b"utf8mb4",) * 3 + (b"utf8mb4_0900_ai_ci", b"", b"+00:00")
    send(
        p,
        [DUPLICATE_KEY]
        if err
        else rows([column(f"f{i}") for i in range(6)], [vals], status=3),
    )


async def duplicate(c: AsyncConnection) -> None:
    from sqlaero.errors import SQLAeroError

    with pytest.raises(SQLAeroError) as e:
        await c.cursor().execute("BAD")
    if e.value.code != 1062:
        raise AssertionError()


def stats(pool: AsyncPool, **expected: int) -> None:
    snapshot = pool.stats()
    for name, value in expected.items():
        if getattr(snapshot, name) != value:
            raise AssertionError((name, snapshot))


@contextmanager
def deferred_statement_closes(
    script: Callable[[socket.socket], None],
) -> Generator[Connection]:
    ready = Event()
    prepared = False

    def prepared_peer(peer: socket.socket) -> None:
        peer.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        if request(peer) != b'\x16DO ?':
            raise AssertionError()
        send(peer, [b'\x00' + STATEMENT + b'\x00\x00\x01\x00\x00\x00\x00', column('param')])
        if not request(peer).startswith(b'\x17' + STATEMENT):
            raise AssertionError()
        send(peer, [ok()])
        # An abortive close can discard the last unread OK on Winsock.
        ready.wait()
        if prepared:
            script(peer)

    with connection(prepared_peer, statement_cache_size=0) as client:
        try:
            cursor = client.cursor(prepared=True)
            cursor.execute('DO %s', (7,))
            del cursor
            if client.closed:
                raise AssertionError()
            prepared = True
        finally:
            ready.set()
        yield client
