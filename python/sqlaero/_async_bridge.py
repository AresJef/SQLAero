"""Event-loop driver for the native operation and batch boundaries."""

import asyncio
from collections.abc import Callable
from functools import partial
from importlib import import_module
from typing import Any

_native: Any = import_module("sqlaero._sqlaero")
_CancelledError: type[asyncio.CancelledError] = _native._async_cancelled_error()
_BoundLoop = _native._BoundLoop
_AsyncAcquire = _native._AsyncAcquire


class _Waiter(asyncio.Future[None]):
    def __init__(self, operation: Any) -> None:
        super().__init__()
        self.operation = operation
        self._post = self.get_loop().call_soon_threadsafe

    def cancel(self, msg: object = None) -> bool:
        if self.done():
            return False
        self.operation.cancel()
        return super().cancel(msg)

    def start(self) -> None:
        if not self.done():
            try:
                self.operation.start(self)
            except BaseException as error:
                self.operation.cancel()
                self.set_exception(error)

    def _wake(self) -> None:
        if not self.done():
            self.set_result(None)


async def _run(operation: Any) -> Any:
    waiter = _Waiter(operation)
    handle = None
    try:
        handle = waiter.get_loop().call_soon(waiter.start)
        await waiter
    except BaseException as error:
        if handle is not None:
            handle.cancel()
        # Cancellation or coroutine close can win after set_result.
        operation.cancel()
        if isinstance(error, _CancelledError):
            # A short native step may still own the settlement ticket.
            while operation.settling():
                await asyncio.sleep(0)
        raise
    return operation.deliver()


async def _connect(port: int, *, tls: bool = False, timeout_ms: int = 5000) -> Any:
    peer = _native._AsyncPeer(_native._scalar_types)
    await _run(peer.connect(port, tls, timeout_ms))
    return peer


def _acquire(port: int, *, tls: bool = False) -> Any:
    return _AsyncAcquire(partial(_connect, port, tls=tls))


async def _enter(owner: Any, factory: Callable[[], Any]) -> Any:
    resource = await factory()
    try:
        owner.claim(resource)
        return resource
    except BaseException:
        if isinstance(resource, _native.AsyncConnection):
            resource._retire()
        else:
            resource.close()
        raise


async def _release(owner: Any, typ: Any, value: Any, tb: Any) -> None:
    resource = owner.release()
    if isinstance(resource, _native.AsyncConnection):
        await resource.__aexit__(typ, value, tb)
    else:
        resource.close()


async def _open(factory: Any) -> Any:
    connection = await _run(factory.start())
    try:
        while (operation := connection._initialize()) is not None:
            await _run(operation)
        return connection
    except BaseException:
        connection._retire()
        raise


async def _command(connection: Any, kind: int, value: Any = None) -> Any:
    operation = connection._operation(kind, value)
    if operation is None or operation is False:
        return operation
    return await _run(operation)


async def _connection_enter(connection: Any) -> Any:
    connection._check_open()
    return connection


async def _connection_exit(connection: Any, value: Any) -> None:
    connection._check_loop()
    if isinstance(value, _CancelledError):
        connection._retire()
        return
    try:
        await connection.close()
    except _CancelledError:
        connection._retire()
        raise
    except Exception as error:
        if value is None:
            raise
        connection._record_cleanup(value, error)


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
                count = await _run(peer.request(packet, stream, cut))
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
        return await _run(peer.request(None, True, cut))
    finally:
        peer.end()


async def _slow(peer: Any, milliseconds: int) -> int:
    return await _run(peer.slow(milliseconds))


# Names consumed dynamically by the extension and external loopback probes.
_hooks = (_open, _command, _connection_enter, _connection_exit, _acquire, _enter, _release, _local, _executemany, _resume, _slow)


async def _transaction_enter(scope: Any) -> Any:
    cursor = scope._start()
    try:
        await _run(scope._begin())
        scope._claim(cursor)
        return cursor
    except BaseException:
        scope._revoke()
        raise


async def _transaction_exit(scope: Any, connection: Any, value: Any) -> None:
    cursor = scope._take()
    try:
        if isinstance(value, _CancelledError):
            cursor._abort()
            return
        closing = True
        try:
            await cursor.close()
            closing = False
            await _run(scope._end(value is None))
        except _CancelledError:
            if not scope._exit_confirmed():
                cursor._abort()
            raise
        except BaseException as error:
            if not isinstance(error, _native.InterfaceBusyError) and not scope._exit_confirmed():
                connection._retire()
            if value is None:
                raise
            scope._cleanup(value, error, not closing)
    finally:
        scope._release()


async def _cursor_enter(cursor: Any) -> Any:
    cursor._check()
    return cursor


async def _cursor_exit(cursor: Any, value: Any) -> None:
    cursor._check_loop()
    if isinstance(value, _CancelledError):
        cursor._abort()
        return
    try:
        await cursor.close()
    except _CancelledError:
        cursor._abort()
        raise
    except BaseException as error:
        if value is None:
            raise
        cursor._cleanup(value, error)


async def _cursor(cursor: Any, method: str, *args: Any) -> Any:
    driver = cursor._begin(method, args)
    try:
        reply = None
        while True:
            result = driver.step(reply)
            if not isinstance(result, _native._AsyncOperation):
                return result
            reply = await _run(result)
    finally:
        driver.finish()


_hooks += (_cursor, _cursor_enter, _cursor_exit, _transaction_enter, _transaction_exit)
