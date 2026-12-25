"""Loopback-only adapters for native async operation and batch probes."""

import asyncio
from collections.abc import Callable, Generator
from contextlib import contextmanager
from functools import partial
from importlib import import_module
from typing import Any
from unittest.mock import patch

from sqlaero import AsyncPool
from tests._support.commands import checkout

__all__ = [
    "_connect", "_acquire", "_local", "_execute", "_executemany", "_resume", "_slow",
    "pending_ping", "reserved_slot",
]

_native: Any = import_module("sqlaero._sqlaero")
_bridge: Any = import_module("sqlaero._async_bridge")


async def _connect(port: int, *, tls: bool = False, timeout_ms: int = 5000) -> Any:
    peer = _native._AsyncPeer(_native._scalar_types)
    await _bridge._run(peer.connect(port, tls, timeout_ms))
    return peer


def _acquire(port: int, *, tls: bool = False) -> Any:
    return _native._AsyncAcquire(partial(_connect, port, tls=tls))


async def _local(peer: Any, value: object = None) -> object:
    peer.check()
    return value


async def _execute(
    peer: Any,
    sql: str,
    args: object = None,
    *,
    many: bool = False,
    limit: int = 1 << 24,
    charset: str = "utf8mb4",
    change_charset: str | None = None,
    change_mode: tuple[bool, bool] | None = None,
    prepared: bool = False,
    stream: bool = False,
    cut: int = 0,
    timeout_ms: int = 5000,
    confirmed: Callable[[int], None] | None = None,
) -> int:
    peer.begin()
    try:
        batch = _native._AsyncBatch(
            _native._scalar_types, sql, args, many, prepared, timeout_ms
        )
        try:
            count = 0
            mode = (False, False)
            while (packet := batch.next(charset, limit, *mode)) is not None:
                count = await _bridge._run(peer.request(packet, stream, cut))
                if confirmed is not None:
                    confirmed(count)
                    await asyncio.sleep(0)
                if change_charset is not None:
                    charset = change_charset
                if change_mode is not None:
                    mode = change_mode
            return count
        finally:
            batch.close()
    finally:
        peer.end()


async def _executemany(peer: Any, sql: str, args: object, **options: Any) -> int:
    return await _execute(peer, sql, args, many=True, **options)


async def _resume(peer: Any, *, cut: int = 0) -> int:
    peer.begin()
    try:
        return await _bridge._run(peer.request(None, True, cut))
    finally:
        peer.end()


async def _slow(peer: Any, milliseconds: int) -> int:
    return await _bridge._run(peer.slow(milliseconds))


async def pending_ping(connection: Any) -> Any:
    """Extract the public ping operation before scheduling any notification."""
    async def capture(operation: Any) -> Any:
        return operation

    with patch.object(_bridge, "_run", capture):
        return await connection.ping()


@contextmanager
def reserved_slot(pool: AsyncPool) -> Generator[None]:
    """Pause a public checkout at its dial without opening a socket."""
    async def hold(operation: Any, *args: object, **kwargs: object) -> None:
        try:
            await asyncio.Future[None]()
        finally:
            operation.cancel()

    pending = checkout(pool)
    try:
        with patch.object(_bridge, "_run", hold):
            pending.send(None)
        assert pool.stats().connecting == 1
        yield
    finally:
        pending.close()
