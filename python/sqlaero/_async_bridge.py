"""Drive native continuations on the owning event loop."""

import asyncio
from importlib import import_module
from typing import Any

_native: Any = import_module("sqlaero._sqlaero")
_BoundLoop = _native._BoundLoop


def _check_wake_stack(remaining: int) -> None:
    if remaining:
        _check_wake_stack(remaining - 1)


class _Waiter(asyncio.Future[None]):
    def __init__(self, operation: Any, request: Any = None) -> None:
        super().__init__()
        self.operation = operation
        self.request = request
        self.cleanup: Any = None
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
        # Leave a pending Future for shallow reposting on recursion failure.
        _check_wake_stack(16)
        self._wake()

    def _wake(self) -> None:
        if not self.done():
            self.set_result(None)


async def _run(operation: Any, request: Any = None, *, cleanup: Any = None) -> Any:
    waiter = _Waiter(operation, request)
    waiter.cleanup = cleanup
    handle = None
    try:
        handle = waiter.get_loop().call_soon(waiter.start)
        await waiter
    except BaseException as error:
        if handle is not None:
            handle.cancel()
        operation.cancel()
        if isinstance(error, asyncio.CancelledError):
            while operation.settling():
                try:
                    await asyncio.sleep(0)
                except asyncio.CancelledError:
                    continue
            operation.cancelled()
        raise
    return operation.deliver()


async def _drive(state: Any) -> Any:
    done, work = state.step(None, None)
    while not done:
        try:
            if isinstance(work, _native._PoolWait):
                waiter = _Waiter(work)
                work.start(waiter)
                await waiter
                reply = work.deliver()
            else:
                reply = await (_run(work) if isinstance(work, _native._AsyncOperation) else work)
        except BaseException as error:
            if isinstance(work, _native._PoolWait):
                work.cancel()
            done, work = state.step(None, error)
        else:
            done, work = state.step(reply, None)
    return work


async def _local(cursor: Any, method: str, *args: Any) -> Any:
    return _native._cursor_local(cursor, method, args)


async def _group(jobs: Any, timeout: float | None) -> Any:
    tasks: list[asyncio.Task[Any]] = []
    try:
        for job in jobs:
            tasks.append(asyncio.create_task(job))
        async with asyncio.timeout(timeout):
            return await asyncio.gather(*tasks, return_exceptions=timeout is not None)
    except BaseException:
        for task in tasks:
            task.cancel()
        raise


async def _attempts(iterator: Any) -> Any:
    if (step := iterator._next_attempt()) is None:
        return
    yield step[0]
    while (step := iterator._next_attempt()) is not None:
        try:
            await asyncio.sleep(step[1])
        except BaseException:
            iterator._cancel()
            raise
        yield step[0]


_hooks = (_drive, _local, _group, _attempts)
