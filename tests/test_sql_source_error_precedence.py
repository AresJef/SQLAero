"""Preserve the first SQL encoding failure and cooperative source checks."""

from collections.abc import Callable
from functools import partial
from importlib import import_module
from time import sleep
from types import FrameType

import pytest

from tests._native_signal import NativeAlarm, native_call_offsets
from sqlaero.errors import OperationalError
from tests._support.mysql_env import live, requires_mysql


native = import_module("sqlaero._sqlaero")


def plan(sql: str, *, limit: int) -> object:
    return getattr(native, "_plan_sql")(sql, limit=limit)


@pytest.fixture(scope="module", params=["é", "中", "😀"], ids=["ucs1", "ucs2", "ucs4"])
def long_sql(request: pytest.FixtureRequest) -> str:
    character = request.param
    assert isinstance(character, str)
    return "SELECT '" + character * (32 * 1024 * 1024) + "'"


# Leave room for a scheduler pause after the first packet error, while
# keeping each window shorter than encoding all 32 Mi characters.
_PACKET_WINDOWS = (0.024, 0.026, 0.028)


def _probe_suffix(
    operation: Callable[[], object], action: Callable[[], None], check: Callable[[], None],
    *, marker: int | None = None,
) -> None:
    # A one-shot timer can expire before the native call starts or after the
    # suffix finishes. Count only deliveries at the native CALL, and let two
    # ticks pass before interrupting so a single descheduling cannot trigger it.
    offsets = native_call_offsets(operation.__code__)
    ticks = 0
    interrupted = 0

    def interrupt(_number: int, frame: FrameType | None) -> None:
        nonlocal ticks, interrupted
        if frame is None or frame.f_code is not operation.__code__ or frame.f_lasti not in offsets:
            return
        ticks += 1
        if ticks == 3:
            alarm.cancel()
            interrupted += 1
            action()

    alarm = NativeAlarm(interrupt)
    try:
        # Sample a fixed batch. The sender can lose a whole time slice, but
        # at least one sample must actually exercise the interruption.
        for _ in range(5):
            before = interrupted
            ticks = 0
            alarm.start(0.001, 0.001, wait_ready=True)
            try:
                check()
            except UnicodeEncodeError as error:
                # An uninterrupted scan must report the exact tail marker.
                assert marker is not None and interrupted == before and error.start == marker
            finally:
                alarm.cancel()
    finally:
        alarm.close()
    assert interrupted > 0, "wide SQL did not reach the interruption probe"


@requires_mysql
@pytest.mark.parametrize("label", ["84", "97"])
def test_unbound_first_packet_error_survives_tight_operation_timeout(
    label: str, long_sql: str,
) -> None:
    required = 262143 if long_sql[8] == "中" else 262145
    with live(label, max_allowed_packet="128KB", operation_timeout=None) as connection:
        with connection.cursor(prepared=False) as cursor:
            for timeout in (None, *_PACKET_WINDOWS):
                connection.operation_timeout = timeout
                for attempt in range(1 if timeout is None else 5):
                    with pytest.raises(OperationalError) as caught:
                        cursor.execute(long_sql)
                    assert type(caught.value) is OperationalError, (timeout, attempt, caught.value)
                    assert caught.value.code == 65538 and not caught.value.is_server_error
                    assert f"requires {required} bytes, exceeding the 131072-byte limit" in str(caught.value)
                    connection.operation_timeout = None
                    cursor.execute("SELECT 17")
                    assert cursor.fetchone() == (17,)
                    connection.operation_timeout = timeout

            if long_sql[8] != "é":
                # A late surrogate wins only if the suffix scan reaches it.
                marked = long_sql + "\ud800"

                def execute() -> None:
                    cursor.execute(marked)

                connection.operation_timeout = None
                with pytest.raises(UnicodeEncodeError) as tail:
                    execute()
                assert tail.value.start == len(long_sql)
                # Drop traceback references to the wide string between cases.
                del tail
                budget = _PACKET_WINDOWS[-1]
                connection.operation_timeout = budget

                def check_packet() -> None:
                    with pytest.raises(OperationalError) as packet:
                        execute()
                    assert type(packet.value) is OperationalError
                    assert packet.value.code == 65538 and not packet.value.is_server_error
                    assert f"requires {required} bytes, exceeding the 131072-byte limit" in str(packet.value)

                # The signal handler returns normally after the real deadline.
                _probe_suffix(execute, lambda: sleep(budget), check_packet, marker=len(long_sql))
                del marked
                connection.operation_timeout = None
                cursor.execute("SELECT 17")
                assert cursor.fetchone() == (17,)


@pytest.mark.parametrize("delay", _PACKET_WINDOWS, ids=["24ms", "26ms", "28ms"])
def test_unbound_first_packet_error_survives_native_signal(long_sql: str, delay: float) -> None:
    original = RuntimeError("signal after the first packet window")
    required = 262143 if long_sql[8] == "中" else 262145

    planner = partial(getattr(native, "_plan_sql"), limit=125000)

    def encode() -> object:
        return planner(long_sql)

    offsets = native_call_offsets(encode.__code__)

    def interrupt(_number: int, frame: FrameType | None) -> None:
        if frame is not None and frame.f_code is encode.__code__ and frame.f_lasti in offsets:
            raise original

    def check_error() -> None:
        with pytest.raises(OperationalError) as caught:
            encode()
        assert type(caught.value) is OperationalError
        assert caught.value.code == 65538 and not caught.value.is_server_error
        assert f"requires {required} bytes, exceeding the 125000-byte limit" in str(caught.value)

    check_error()
    alarm = NativeAlarm(interrupt)
    try:
        for _ in range(5):
            alarm.start(delay, wait_ready=True)
            try:
                check_error()
            finally:
                alarm.cancel()
    finally:
        alarm.close()

    if long_sql[8] != "é":
        def raise_original() -> None:
            raise original

        _probe_suffix(encode, raise_original, check_error)


@pytest.mark.parametrize("character", ["中", "😀"], ids=["ucs2", "ucs4"])
@pytest.mark.parametrize("early_error", ["charset", "packet"])
@pytest.mark.parametrize("surrogate", [False, True])
def test_wide_sql_suffix_preserves_surrogate_or_first_codec_error(
    character: str, early_error: str, surrogate: bool,
) -> None:
    head = f"SELECT '{character}"
    start = 8 * 65536 - 1
    sql = head + "a" * (start - len(head)) + ("\ud800\udc00" if surrogate else "ab") + "'"
    encoding = "ascii" if early_error == "charset" else "utf8mb4"

    if surrogate or early_error == "charset":
        with pytest.raises(UnicodeEncodeError) as caught:
            if early_error == "charset":
                getattr(native, "_bind_sql")(sql, [], charset=encoding)
            else:
                plan(sql, limit=125000)
        error = caught.value
        assert error.object is sql
        if surrogate:
            assert (error.start, error.end, error.encoding, error.reason) == (
                start, start + 2, encoding, "surrogates are not valid input characters",
            )
        else:
            assert (error.start, error.end, error.encoding, error.reason) == (
                len("SELECT '"), len(head), encoding,
                f"character U+{ord(character):04X} is not representable in MySQL ascii",
            )
    else:
        with pytest.raises(OperationalError, match="requires 262145 bytes, exceeding the 125000-byte limit") as packet:
            plan(sql, limit=125000)
        assert type(packet.value) is OperationalError and packet.value.code == 65538


@pytest.mark.parametrize("character", ["é", "中", "😀"], ids=["ucs1", "ucs2", "ucs4"])
def test_valid_unbound_long_sql_returns_original_native_signal(character: str) -> None:
    sql = "SELECT '" + character * 8_000_000 + "'"
    original = RuntimeError("original long SQL source signal")
    calls = 0
    planner = getattr(native, "_plan_sql")

    def encode() -> object:
        return planner(sql)

    offsets = native_call_offsets(encode.__code__)

    def interrupt(_number: int, frame: FrameType | None) -> None:
        nonlocal calls
        if frame is None or frame.f_code is not encode.__code__ or frame.f_lasti not in offsets:
            return
        calls += 1
        if calls == 3:
            alarm.cancel()
            raise original

    alarm = NativeAlarm(interrupt)
    try:
        alarm.start(0.001, 0.001, wait_ready=True)
        with pytest.raises(RuntimeError) as caught:
            encode()
    finally:
        alarm.close()
    assert caught.value is original and calls == 3
