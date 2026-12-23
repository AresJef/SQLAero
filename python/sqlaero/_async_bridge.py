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


def _check_wake_stack(remaining: int) -> None:
    # Exercise the interpreter's own recursion budget without materializing
    # frame objects. Unwind before entering asyncio's callback scheduler.
    if remaining:
        _check_wake_stack(remaining - 1)


class _Waiter(asyncio.Future[None]):
    cleanup: Any = None

    def __init__(self, operation: Any, request: Any = None) -> None:
        super().__init__()
        self.operation = operation
        self.request = request
        self._post = self.get_loop().call_soon_threadsafe

    def cancel(self, msg: object = None) -> bool:
        if self.done():
            return False
        self.operation.cancel()
        if self.cleanup is not None:
            self.cleanup.failed(True)
        return super().cancel(msg)

    def start(self) -> None:
        if not self.done():
            try:
                if self.request is not None:
                    self.request.check_start()
                self.operation.start(self)
            except BaseException as error:
                self.operation.cancel()
                self.set_exception(error)

    def _wake_local(self) -> None:
        # Future.set_result detaches Task wakeups before call_soon builds its
        # Handle. Probe with room for the scheduler and debug traceback first,
        # so a recursion failure leaves a pending Future for shallow reposting.
        _check_wake_stack(16)
        self._wake()

    def _wake(self) -> None:
        if not self.done():
            self.set_result(None)


async def _run(operation: Any, request: Any = None, *, cleanup: Any = None) -> Any:
    waiter = _Waiter(operation, request)
    if cleanup is not None:
        waiter.cleanup = cleanup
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
                try:
                    await asyncio.sleep(0)
                except _CancelledError:
                    continue
            operation.cancelled()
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
    return await _initialized(factory.start())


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
    if connection._pooled():
        await _return(connection, value)
        return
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


async def _transaction_enter(scope: Any, owner: Any = None) -> Any:
    target = scope._start()
    try:
        await _run(scope._begin())
        if owner is None:
            scope._claim(target)
        else:
            owner._claim(target, scope)
        return target
    except BaseException as error:
        scope._revoke(isinstance(error, _CancelledError))
        raise


async def _transaction_exit(scope: Any, connection: Any, value: Any) -> None:
    cursor = scope._take()
    try:
        if isinstance(value, _CancelledError):
            if cursor is None:
                connection._abandon(True)
            else:
                cursor._abort()
            return
        primary = value
        if cursor is not None:
            try:
                await _cursor(cursor, "close", scope)
            except _CancelledError:
                cursor._abort()
                raise
            except BaseException as error:
                cursor._retire()
                if primary is None:
                    primary = error
                    if not isinstance(error, _native.InterfaceBusyError):
                        scope._drain_failure(error)
                else:
                    scope._cleanup(primary, error, False)
                if isinstance(error, _native.InterfaceBusyError):
                    scope._busy(primary, value is None)
                    if value is None:
                        raise
                    return
        if primary is None:
            try:
                await _run(scope._end(True))
                return
            except _CancelledError:
                if cursor is not None and not scope._exit_confirmed():
                    cursor._abort()
                raise
            except BaseException as error:
                if scope._exit_confirmed():
                    scope._confirmed(error, True)
                    raise
                if isinstance(error, _native.InterfaceBusyError):
                    scope._busy(error, True)
                    raise
                primary = error
        if scope._can_rollback(primary):
            try:
                await _run(scope._end(False))
            except _CancelledError:
                if cursor is not None and not scope._exit_confirmed():
                    cursor._abort()
                raise
            except BaseException as error:
                if not scope._exit_confirmed() and not isinstance(error, _native.InterfaceBusyError):
                    connection._retire()
                scope._cleanup(primary, error, True)
            if scope._exit_confirmed():
                scope._confirmed(primary, False)
        if value is None:
            raise primary
    except _CancelledError:
        connection._abandon(True)
        raise
    finally:
        scope._release()


async def _cursor_enter(cursor: Any) -> Any:
    cursor._check()
    return cursor


async def _cursor_exit(cursor: Any, value: Any) -> None:
    cursor._check_loop()
    if isinstance(value, _CancelledError):
        cursor._abort_cursor()
        return
    try:
        await cursor.close()
    except _CancelledError:
        cursor._abort_cursor()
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
    except _CancelledError:
        driver.cancel()
        raise
    finally:
        driver.finish()


_hooks += (_cursor, _cursor_enter, _cursor_exit, _transaction_enter, _transaction_exit)


async def _attempts(iterator: Any) -> Any:
    first = True
    while (step := iterator._next_attempt()) is not None:
        attempt, delay = step
        if not first:
            try:
                await asyncio.sleep(delay)
            except BaseException:
                iterator._cancel()
                raise
        first = False
        yield attempt


async def _attempt_enter(attempt: Any) -> Any:
    attempt._enter_mode(True)
    return attempt


async def _attempt_exit(attempt: Any, value: Any) -> bool:
    return attempt._exit_mode(value, True)


_hooks += (_attempts, _attempt_enter, _attempt_exit)


async def _initialized(operation: Any, request: Any = None) -> Any:
    connection = await _run(operation, request)
    return await _finish_init(connection)


async def _finish_init(connection: Any, *, cleanup: Any = None) -> Any:
    try:
        while (operation := connection._initialize()) is not None:
            await _run(operation, cleanup=cleanup)
        return connection
    except BaseException:
        connection._retire()
        raise


async def _warm(round_: Any, index: int, operation: Any) -> None:
    try:
        connection = await _initialized(operation)
    except Exception as error:
        round_.failed(index, error)
        raise
    round_.connected(index, connection)


async def _wait_for_pool(operation: Any) -> Any:
    try:
        waiter = _Waiter(operation)
        operation.start(waiter)
        await waiter
        return operation.deliver()
    except BaseException:
        operation.cancel()
        raise


async def _pool_open(pool: Any, entering: bool) -> Any:
    while (work := pool._start(True)) is not None:
        if isinstance(work, _native._PoolWait):
            if await _wait_for_pool(work) is False:
                continue
            break
        tasks: list[asyncio.Task[None]] = []
        try:
            while (reservation := work.reserve()) is not None:
                tasks.append(asyncio.create_task(_warm(work, *reservation)))
            if tasks:
                await asyncio.gather(*tasks)
            work.finish()
        except BaseException as error:
            for task in tasks:
                task.cancel()
            work.stop(isinstance(error, _CancelledError))
            raise
        break
    return pool if entering else None


async def _pool_close(pool: Any, value: Any) -> None:
    epoch, idle = pool._seal()
    if not idle:
        return
    try:
        if isinstance(value, _CancelledError):
            return
        timeout = pool.options.connect_timeout
        async with asyncio.timeout(2.0 if timeout is None else min(timeout, 2.0)):
            await asyncio.gather(*(conn.close() for conn in idle), return_exceptions=True)
    except _CancelledError:
        pool._cancel_close(epoch)
        raise
    except TimeoutError:
        pass
    finally:
        for conn in idle:
            conn._retire()


async def _borrow(pool: Any) -> Any:
    request = pool._start(False)
    if isinstance(request, _native._PoolWait):
        request = await _wait_for_pool(request)
    try:
        if (probe := request.probe()) is not None:
            try:
                alive = await _run(probe, request)
            except _native.SQLAeroError as error:
                if error.code == _native.SQLAeroErrorCode.POOL_ACQUIRE_DEADLINE:
                    raise
                alive = False
            if not alive:
                request.replace()
        while True:
            operation = request.dial()
            published = request.deliver(
                None if operation is None else await _initialized(operation, request)
            )
            if published is not None:
                return published
    except BaseException as error:
        request.failed(isinstance(error, _CancelledError), error)
        raise


async def _return(
    connection: Any, primary: Any, scope: Any = None, *, entering_transaction: bool = False
) -> None:
    cancelled = isinstance(primary, _CancelledError)
    try:
        cleanup = connection._pool_return(cancelled, scope, entering_transaction)
    except BaseException as error:
        if scope is not None or cancelled:
            connection._abandon(cancelled)
        if primary is None or isinstance(error, _CancelledError):
            raise
        connection._record_cleanup(primary, error)
        return
    if cleanup is None:
        return

    result = None
    try:
        result = await _run(cleanup.start(), cleanup=cleanup)
        if result is not None:
            await _finish_init(result, cleanup=cleanup)
        cleanup.finish(result)
    except BaseException as error:
        if result is not None:
            result._retire()
        cleanup.failed(isinstance(error, _CancelledError))
        if not isinstance(error, Exception):
            raise


async def _close_connection(connection: Any, kind: int) -> None:
    if connection._pooled():
        await _return(connection, None)
    else:
        await _command(connection, kind)


async def _pool_transaction_enter(owner: Any) -> Any:
    pool = owner._preflight()
    connection = await _borrow(pool)
    try:
        scope = owner._transaction(connection)
        return await _transaction_enter(scope, owner)
    except BaseException as error:
        await _return(connection, error, entering_transaction=True)
        raise


async def _pool_transaction_exit(owner: Any, value: Any) -> None:
    connection, scope = owner._take()
    try:
        await _transaction_exit(scope, connection, value)
    except BaseException as error:
        await _return(connection, error, scope)
        raise
    try:
        await _return(connection, value, scope)
    except BaseException as error:
        if value is None and scope._exit_confirmed():
            scope._confirmed(error, True)
        raise


_hooks += (_pool_open, _pool_close, _pool_transaction_enter, _pool_transaction_exit, _close_connection)
