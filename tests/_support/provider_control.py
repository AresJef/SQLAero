"""Signal probes for a single, already prepared native operation."""

from collections.abc import Callable
from functools import partial
from importlib import import_module
from time import sleep
from types import FrameType
from typing import Any

import pytest

from tests._native_signal import NativeAlarm, native_call_offsets


DEADLINE_NS = 150_000_000


def interrupt_native(operation: Callable[[], object], original: Exception | None) -> None:
    """Raise the original signal or cross the deadline on the third native hit."""
    from sqlaero.errors import OperationalTimeoutError

    def invoke() -> object:
        return operation()

    offsets = native_call_offsets(invoke.__code__)
    hits: list[int] = []

    def interrupt(number: int, frame: FrameType | None) -> None:
        if frame is None or frame.f_code is not invoke.__code__ or frame.f_lasti not in offsets:
            return
        hits.append(frame.f_lasti)
        if len(hits) == 3:
            alarm.cancel()
            if original is not None:
                raise original
            sleep(DEADLINE_NS / 1_000_000_000 + 0.05)

    alarm = NativeAlarm(interrupt)
    try:
        alarm.start(0.0001, 0.0001, wait_ready=True)
        with pytest.raises(type(original) if original is not None else OperationalTimeoutError) as caught:
            invoke()
    finally:
        alarm.close()
    if len(hits) != 3 or (original is not None and caught.value is not original):
        raise AssertionError((hits, caught.value))


def check_primitive_control(short: Any, value: Any) -> None:
    from sqlaero import json_dumps

    sql = "SELECT %s"
    cells = b"7," * 767 + b"7"
    expected = [b"\x03SELECT (" + cells + b")"]
    bind = getattr(import_module("sqlaero._sqlaero"), "_bind_sql")
    for operation in (partial(bind, sql, (value,)), partial(json_dumps, value)):
        interrupt_native(operation, RuntimeError("original signal during primitive provider consumption"))
        if bind(sql, (short,)) != expected or json_dumps(short) != b"[" + cells + b"]":
            raise AssertionError("short provider recovery failed")
    interrupt_native(partial(bind, sql, (value,), timeout_ns=DEADLINE_NS), None)
    if bind(sql, (short,)) != expected:
        raise AssertionError("short provider recovery after timeout failed")
