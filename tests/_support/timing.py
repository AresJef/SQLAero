"""Bounded polling for asynchronous and threaded tests."""

from __future__ import annotations

import asyncio
from collections.abc import Callable
import time

from tests._native_signal import NativeAlarm as NativeAlarm, native_call_offsets as native_call_offsets


def wait_until(
    ready: Callable[[], bool], *, timeout: float = 3, diagnostic: Callable[[], object] | None = None,
) -> None:
    deadline = time.monotonic() + timeout
    while not ready():
        if time.monotonic() >= deadline:
            raise AssertionError(diagnostic() if diagnostic else "condition did not become ready")
        time.sleep(0.002)


async def wait_until_async(ready: Callable[[], bool]) -> None:
    async with asyncio.timeout(4):
        while not ready():
            await asyncio.sleep(0.001)
