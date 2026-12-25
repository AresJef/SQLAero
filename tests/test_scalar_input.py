"""Value and callback contracts for the actual native scalar writer."""

# pyright: reportPrivateUsage=false

from datetime import date, datetime, time, timedelta, timezone, tzinfo
from decimal import Decimal, localcontext
import re
import subprocess
import sys
from time import struct_time
from types import FrameType
from typing import Never
from zoneinfo import ZoneInfo

import pytest

from sqlaero._sqlaero import DataError, InterfaceError, OperationalError, OperationalTimeoutError, SQLAeroError
from sqlaero import _sqlaero
from tests._native_signal import NativeAlarm, native_call_offsets


@pytest.mark.parametrize("length", [16381, 16382, 16383])
def test_nested_descending_range_at_work_checkpoint(length: int) -> None:
    # The outer tuple and range each charge one unit before the native terms.
    source = range(length, 0, -1)
    expected = b"((" + b",".join(str(value).encode() for value in source) + b"),7)"
    assert _sqlaero._encode_value((source, 7)).to_bytes() == expected


def test_native_range_signal_preserves_error_and_binding_reuse() -> None:
    source = range(4_000_000, 0, -1)
    original = KeyboardInterrupt("native range interrupted")
    deliveries = 0

    def bind() -> list[bytes]:
        return _sqlaero._bind_sql("SELECT %s", (source,))

    offsets = native_call_offsets(bind.__code__)

    def interrupt(_number: int, frame: FrameType | None) -> None:
        nonlocal deliveries
        if frame is None or frame.f_code is not bind.__code__ or frame.f_lasti not in offsets:
            return
        deliveries += 1
        if deliveries == 3:
            alarm.cancel()
            raise original

    alarm = NativeAlarm(interrupt)
    try:
        alarm.start(0.002, 0.002, wait_ready=True)
        with pytest.raises(KeyboardInterrupt) as caught:
            bind()
        assert caught.value is original
        notes = "\n".join(getattr(original, "__notes__", ()))
        position = re.search(r"while binding args\[0\]\[(\d+)\]; current request was not sent", notes)
        assert position is not None and 0 <= int(position[1]) < len(source), notes
    finally:
        alarm.close()
    assert _sqlaero._bind_sql("SELECT %s", (7,)) == [b"\x03SELECT 7"]


def test_native_range_deadline_preserves_error_and_binding_reuse() -> None:
    sql = "SELECT %s"
    with pytest.raises(OperationalTimeoutError) as caught:
        _sqlaero._bind_sql(sql, (range(8_000_000),), timeout_ns=5_000_000)
    assert caught.value.code == 65544
    assert _sqlaero._bind_sql(sql, (range(7, 2, -2),)) == [b"\x03SELECT (7,5,3)"]


def test_nested_exact_containers_and_subclasses_share_the_depth_limit() -> None:
    class ListChild(list[object]):
        def __iter__(self) -> Never:
            raise AssertionError("list subclass iterator executed")

    class TupleChild(tuple[object, ...]):
        def __iter__(self) -> Never:
            raise AssertionError("tuple subclass iterator executed")

    leaf = TupleChild((ListChild([7]),))
    assert _sqlaero._encode_value([leaf, leaf]).to_bytes() == b"(((7)),((7)))"

    value: object = leaf
    for level in range(62):
        value = [value] if level % 2 else (value,)
    assert _sqlaero._encode_value(value).to_bytes() == b"(" * 64 + b"7" + b")" * 64
    with pytest.raises(DataError, match="exceeds 64 active container levels"):
        _sqlaero._encode_value([value])

    cycle: list[object] = []
    cycle.append((cycle,))
    with pytest.raises(DataError) as caught:
        _sqlaero._encode_value(cycle)
    assert caught.value.args == (
        "args[0][0] contains a true cycle or exceeds 64 active container levels; current request was not sent",
    )


@pytest.mark.parametrize("depth", [7, 10])
def test_deep_mixed_containers_bind_across_batch_rollover(depth: int) -> None:
    value: object = {"range": range(7, 2, -2), "last": 9}
    expected = b"((7,5,3),9)"
    for level in range(depth):
        if level % 2:
            value = [0, value]
            expected = b"(0," + expected + b")"
        else:
            value = (value,)
            expected = b"(" + expected + b")"

    assert _sqlaero._bind_sql("SELECT %s", (value,)) == [b"\x03SELECT " + expected]
    request = b"\x03INSERT t VALUES (" + expected + b")"
    assert _sqlaero._bind_sql(
        "INSERT t VALUES (%s)", [(value,), (value,), (value,)], many=True, limit=len(request),
    ) == [request] * 3


def test_deep_dictionary_acquisition_failure_keeps_its_coordinate() -> None:
    source: dict[str, object] = {}

    class AddingZone(tzinfo):
        def utcoffset(self, dt: datetime | None) -> timedelta:
            source["added"] = 7
            return timedelta(0)

    source["stamp"] = datetime(2026, 1, 1, tzinfo=AddingZone())
    value = ([(source,)],)
    value_at_depth_seven = [0, ([(value,)],)]
    with pytest.raises(RuntimeError, match="input container changed length during serialization") as caught:
        _sqlaero._bind_sql("SELECT %s", (value_at_depth_seven,))
    assert (
        "while binding args[0][1][0][0][0][0][0][0][1]; current request was not sent"
        in caught.value.__notes__
    )


@pytest.mark.parametrize(("value", "expected"), [
    (None, b"NULL"), (True, b"1"), (False, b"0"),
    (-(2**31) - 1, b"-2147483649"), (-(2**31), b"-2147483648"),
    (2**31 - 1, b"2147483647"), (2**31, b"2147483648"),
    (-(2**63), b"-9223372036854775808"),
    (2**63, b"9223372036854775808"),
    (2**64 - 1, b"18446744073709551615"),
    (10**65 - 1, b"9" * 65), (-(10**65 - 1), b"-" + b"9" * 65),
    (float("nan"), b"NULL"), (float("inf"), b"NULL"),
    (-float("inf"), b"NULL"), (Decimal("NaN123"), b"NULL"),
    (Decimal("-sNaN42"), b"NULL"), (Decimal("Infinity"), b"NULL"),
    (Decimal("-Infinity"), b"NULL"), (Decimal("1234.5600"), b"1234.5600"),
    (Decimal("1e-30"), b"0." + b"0" * 29 + b"1"),
    (Decimal("1e64"), b"1" + b"0" * 64),
    (Decimal("-0e999999999999999999"), b"-0"),
    (date(1, 1, 1), b"'0001-01-01'"),
    (datetime(2024, 1, 2, 3, 4, 5, 123789), b"'2024-01-02 03:04:05.123789'"),
    (time(0, 30, tzinfo=timezone(timedelta(hours=1))), b"'00:30:00'"),
    (timedelta(days=1, seconds=1), b"'24:00:01'"),
    (timedelta(microseconds=-1), b"'-00:00:00.000001'"),
    (timedelta(days=-999999999, microseconds=1), b"'-23999999975:59:59.999999'"),
])
def test_exact_scalar_values(value: object, expected: bytes) -> None:
    assert _sqlaero._encode_scalar(value) == expected


@pytest.mark.parametrize(("charset", "point", "encoded"), [
    pytest.param("utf8mb4", "😀", b"\xf0\x9f\x98\x80", id="utf8"),
    pytest.param("utf8mb3", "中", b"\xe4\xb8\xad", id="utf8mb3"),
    pytest.param("gbk", "乗", b"\x81\x5c", id="gbk"),
    pytest.param("sjis", "表", b"\x95\x5c", id="sjis"),
    pytest.param("ascii", "A", b"A", id="ascii"),
    pytest.param("latin1", "é", b"\xe9", id="latin1"),
])
@pytest.mark.parametrize("no_backslash", [False, True], ids=["escape", "double-quote"])
def test_dense_literal_preserves_encoded_character_boundaries(
    charset: str, point: str, encoded: bytes, no_backslash: bool,
) -> None:
    value = "a" * 17 + (point + "'\x00\n") * 32
    markers = b"''\x00\n" if no_backslash else b"\\'\\0\\n"
    expected = b"'" + b"a" * 17 + (encoded + markers) * 32 + b"'"
    assert _sqlaero._encode_scalar(
        value, charset=charset, no_backslash=no_backslash, limit=len(expected),
    ) == expected
    with pytest.raises(OperationalError) as caught:
        _sqlaero._encode_scalar(
            value, charset=charset, no_backslash=no_backslash, limit=len(expected) - 1,
        )
    assert caught.value.code == 65538


@pytest.mark.parametrize("value", [2**64 + 17, -(2**64 + 17), 2**215 - 1, -(2**215 - 1)])
def test_bounded_native_integer_transfer_preserves_the_full_signed_value(value: int) -> None:
    expected = str(value).encode("ascii")
    assert _sqlaero._encode_scalar(value) == expected
    assert _sqlaero._encode_value(value).to_bytes() == expected


@pytest.mark.parametrize("value", [2**255, -(2**255), 2**256 + 1, -(2**256 + 1)])
def test_bounded_native_integer_transfer_never_consumes_truncated_low_bits(value: int) -> None:
    with pytest.raises(DataError) as caught:
        _sqlaero._encode_value(value)
    assert caught.value.code == 65536
    assert caught.value.is_server_error is False


@pytest.mark.parametrize("value", [
    pytest.param(2**216 - 1, id="fits-transfer-positive-outside-decimal-domain"),
    pytest.param(-(2**216 - 1), id="fits-transfer-negative-outside-decimal-domain"),
    pytest.param(2**255 - 1, id="signed-transfer-positive-limit"),
    pytest.param(-(2**255 - 1), id="signed-transfer-negative-near-limit"),
    pytest.param((1 << 1_000_000) + 17, id="huge-positive-with-small-low-bits"),
    pytest.param(-((1 << 1_000_000) + 17), id="huge-negative-with-small-low-bits"),
])
def test_exact_integer_bounded_transfer_preserves_range_error_and_recovery(value: int) -> None:
    with pytest.raises(DataError) as caught:
        _sqlaero._encode_value(value)
    assert caught.value.message == "integer exceeds the 65-digit exact SQL range"
    assert caught.value.code == 65536 and caught.value.is_server_error is False
    # A conversion overflow must neither consume its truncated low bytes nor
    # leave its intermediate CPython error pending for the next valid call.
    assert _sqlaero._encode_value(7).to_bytes() == b"7"


@pytest.mark.parametrize("value", [10**65, -(10**65), pytest.param(10**10000, id="oversized-integer"), Decimal("1e-66"), Decimal("1e65")])
def test_numeric_range_has_a_real_client_data_error(value: object) -> None:
    with pytest.raises(DataError) as caught:
        _sqlaero._encode_scalar(value)
    assert isinstance(caught.value, SQLAeroError)
    assert caught.value.code == 65536
    assert caught.value.is_server_error is False


@pytest.mark.parametrize("value", [0.1, -0.0, 5e-324, 1.7976931348623157e308, 1.0])
def test_float_text_round_trips_and_remains_approximate(value: float) -> None:
    text = _sqlaero._encode_scalar(value).decode("ascii")
    assert "e" in text.lower()
    assert float(text).hex() == value.hex()


def test_decimal_is_independent_of_the_current_rounding_context() -> None:
    with localcontext() as context:
        context.prec = 2
        assert _sqlaero._encode_scalar(Decimal("1234.5600")) == b"1234.5600"


@pytest.mark.parametrize("value,expected", [
    (Decimal("1e-31"), b"0." + b"0" * 30 + b"1"),
    (Decimal("-1e-65"), b"-0." + b"0" * 64 + b"1"),
    (Decimal("0.000000000000000000000000000000012300"), b"0." + b"0" * 31 + b"12300"),
    (Decimal("9" * 65 + ".000"), b"9" * 65 + b".000"),
])
def test_decimal_value_precision_is_independent_of_target_column_scale(value: Decimal, expected: bytes) -> None:
    assert _sqlaero._encode_scalar(value) == expected


@pytest.mark.parametrize("capitals", [0, 1])
def test_decimal_encoding_does_not_apply_context_traps_precision_or_capitals(capitals: int) -> None:
    cases: tuple[tuple[str, bytes | None], ...] = (
        ("1.234567890123456789000", b"1.234567890123456789000"),
        ("1e64", b"1" + b"0" * 64),
        ("1e-65", b"0." + b"0" * 64 + b"1"),
        ("0e999999999999999999", b"0"),
        ("-0e999999999999999999", b"-0"),
        ("0e-999999999999999999", None),
        ("-0e-999999999999999999", None),
        ("-sNaN42", b"NULL"),
        ("Infinity", b"NULL"),
    )
    with localcontext() as context:
        context.prec = 1
        context.capitals = capitals
        for signal in context.traps:
            context.traps[signal] = True
        context.clear_flags()
        for text, expected in cases:
            if expected is None:
                # DEC01 retains negative-exponent zero scale; impossible output
                # is rejected by the existing request capacity before expansion.
                with pytest.raises(OperationalError) as caught:
                    _sqlaero._encode_value(Decimal(text))
                assert caught.value.code == 65538
            else:
                assert _sqlaero._encode_value(Decimal(text)).to_bytes() == expected
            assert not any(context.flags.values())


@pytest.mark.parametrize(("text", "expected"), [
    ("9" * 66, None),
    ("0." + "1" * 65, b"0." + b"1" * 65),
    ("0." + "1" * 66, None),
    ("1." + "2" * 64, b"1." + b"2" * 64),
    ("1." + "2" * 65, None),
])
def test_decimal_necessary_digits_respect_both_integral_and_fractional_boundaries(
    text: str, expected: bytes | None,
) -> None:
    value = Decimal(text)
    if expected is None:
        with pytest.raises(DataError) as caught:
            _sqlaero._encode_value(value)
        assert caught.value.code == 65536
        assert caught.value.is_server_error is False
    else:
        assert _sqlaero._encode_value(value).to_bytes() == expected


@pytest.mark.parametrize(("text", "expected"), [
    ("123" + "0" * 10000 + "e-10000", b"123." + b"0" * 10000),
    ("9" * 65 + "0" * 10000 + "e-10000", b"9" * 65 + b"." + b"0" * 10000),
    ("0." + "1" * 65 + "0" * 10000, b"0." + b"1" * 65 + b"0" * 10000),
])
def test_decimal_redundant_long_coefficient_zeroes_do_not_change_the_exact_domain(
    text: str, expected: bytes,
) -> None:
    assert _sqlaero._encode_value(Decimal(text)).to_bytes() == expected


@pytest.mark.parametrize(("text", "sign", "preview", "count", "exponent"), [
    ("1234567890" * 7, 0, "1, 2, 3, 4, 5, 6, 7, 8, 9, 0, 1, 2, 3, 4, 5, 6", 70, 0),
    ("-" + "9876543210" * 7 + "e-70", 1, "9, 8, 7, 6, 5, 4, 3, 2, 1, 0, 9, 8, 7, 6, 5, 4", 70, -70),
    ("1.00e65", 0, "1, 0, 0", 3, 63),
])
def test_decimal_range_notes_keep_original_coefficient_preview_count_and_exponent(
    text: str, sign: int, preview: str, count: int, exponent: int,
) -> None:
    with pytest.raises(DataError) as caught:
        _sqlaero._bind_sql("SELECT %s", (Decimal(text),))
    notes = "\n".join(getattr(caught.value, "__notes__", ()))
    truncated = " [truncated]" if count > 16 else ""
    expected = (
        f"failed Decimal components: sign={sign}, digits=[{preview}]{truncated} "
        f"({count} digits), exponent={exponent}"
    )
    assert expected in notes
    assert "while binding args[0]; current request was not sent" in notes
    assert caught.value.code == 65536


def test_real_decimal_subclass_uses_the_formal_base_value_without_its_string_hook() -> None:
    class StringTrap(Decimal):
        def __str__(self) -> str:
            raise AssertionError("a real Decimal subclass must normalize to its base value")

    assert _sqlaero._encode_value(StringTrap("1.2300")).to_bytes() == b"1.2300"


@pytest.mark.parametrize("provider", ["mutable", "pure-python"])
def test_unqualified_decimal_type_keeps_live_as_tuple_hooks_in_a_fresh_interpreter(provider: str) -> None:
    script = r'''
import decimal
import sys

calls: list[str] = []
if sys.argv[1] == "pure-python":
    import _pydecimal
    chosen = _pydecimal.Decimal
    original_tuple = chosen.as_tuple
    def parts(self: object) -> tuple[object, ...]:
        calls.append("tuple")
        return original_tuple(self)
    chosen.as_tuple = parts
else:
    class MutableDecimal:
        def __init__(self, value: object = None) -> None:
            pass
        def as_tuple(self) -> tuple[int, tuple[int, ...], int]:
            calls.append("tuple")
            return (0, (1, 2, 3, 0, 0), -2)
    chosen = MutableDecimal

def forbidden_string(self: object) -> str:
    raise AssertionError("an unqualified Decimal class must not use str")
chosen.__str__ = forbidden_string
decimal.Decimal = chosen
from sqlaero import _sqlaero

value = chosen("123.00")
encoded = _sqlaero._encode_value(value).to_bytes()
assert encoded == b"123.00"
assert calls == ["tuple"], calls

original = KeyboardInterrupt("actual live as_tuple failure")
def failure(self: object) -> tuple[object, ...]:
    calls.append("failure")
    raise original
chosen.as_tuple = failure
try:
    _sqlaero._encode_value(value)
except KeyboardInterrupt as error:
    assert error is original
else:
    raise AssertionError("the live as_tuple failure was bypassed")
assert calls == ["tuple", "failure"], calls
'''
    completed = subprocess.run(
        [sys.executable, "-I", "-B", "-c", script, provider],
        capture_output=True, text=True, timeout=20, check=False,
    )
    assert completed.returncode == 0, completed.stdout + completed.stderr


def test_sql_structures_skip_cold_numpy_discovery() -> None:
    script = r'''
import sys
from types import ModuleType

from sqlaero import CustomEscape, _sqlaero, sqlfunc

def reject_probe(name):
    raise AssertionError(f"unexpected NumPy probe: {name}")

numpy = ModuleType("numpy")
numpy.__getattr__ = reject_probe
sys.modules["numpy"] = numpy

calls = []
def convert(value):
    calls.append(value)
    return str(value)

wrapped = CustomEscape(-7, convert)
requests = _sqlaero._bind_sql("SELECT %s,%s", (wrapped, sqlfunc.ABS(wrapped)))
assert requests == [b"\x03SELECT -7,ABS(-7)"], requests
assert calls == [-7, -7], calls
'''
    completed = subprocess.run(
        [sys.executable, "-I", "-B", "-c", script],
        capture_output=True, text=True, timeout=20, check=False,
    )
    assert completed.returncode == 0, completed.stdout + completed.stderr


def test_utc_normalization_preserves_calendar_endpoints_and_fold() -> None:
    assert _sqlaero._encode_scalar(datetime(1, 1, 1, 0, 30, tzinfo=timezone(timedelta(hours=1)))) == b"'0000-12-31 23:30:00'"
    assert _sqlaero._encode_scalar(datetime(9999, 12, 31, 23, 30, tzinfo=timezone(-timedelta(hours=1)))) == b"'10000-01-01 00:30:00'"
    zone = ZoneInfo("America/New_York")
    assert _sqlaero._encode_scalar(datetime(2024, 11, 3, 1, 30, tzinfo=zone, fold=0)) == b"'2024-11-03 05:30:00'"
    assert _sqlaero._encode_scalar(datetime(2024, 11, 3, 1, 30, tzinfo=zone, fold=1)) == b"'2024-11-03 06:30:00'"


class BrokenZone(tzinfo):
    """An observable approved callback; time must never call it."""

    def utcoffset(self, dt: datetime | None) -> timedelta | None:
        raise ValueError("original zone callback")


def test_time_ignores_timezone_but_datetime_preserves_callback_failure() -> None:
    zone = BrokenZone()
    assert _sqlaero._encode_scalar(time(3, 4, 5, tzinfo=zone)) == b"'03:04:05'"
    assert _sqlaero._encode_scalar(time(3, 4, 5, 123456, tzinfo=zone)) == b"'03:04:05.123456'"
    with pytest.raises(ValueError, match="original zone callback"):
        _sqlaero._encode_scalar(datetime(2024, 1, 1, tzinfo=zone))


def test_aware_values_require_real_utc_session_confirmation() -> None:
    with pytest.raises(InterfaceError, match="confirmed UTC") as caught:
        _sqlaero._encode_scalar(datetime(2024, 1, 1, tzinfo=timezone.utc), utc_confirmed=False)
    assert caught.value.is_server_error is False
    assert _sqlaero._encode_scalar(datetime(2024, 1, 1), utc_confirmed=False) == b"'2024-01-01 00:00:00'"


def test_private_request_limit_uses_operational_error_not_data_error() -> None:
    with pytest.raises(OperationalError) as caught:
        _sqlaero._encode_scalar(1234, limit=3)
    assert caught.value.code == 65538
    assert caught.value.is_server_error is False


class IntegerSubclass(int):
    """A genuine integer subclass with its inherited conversion behavior."""


def test_inherited_integer_subclass_uses_the_approved_integer_protocol() -> None:
    assert _sqlaero._encode_scalar(IntegerSubclass(1)) == b"1"


@pytest.mark.parametrize("value", [memoryview(b"a"), object()])
def test_unsupported_types_are_not_implicitly_converted(value: object) -> None:
    with pytest.raises(TypeError, match="unsupported exact escape type"):
        _sqlaero._encode_scalar(value)


@pytest.mark.parametrize("year", [2024, 10**20], ids=["compact", "wide"])
def test_struct_time_packet_limit_precedes_the_next_index_callback(year: int) -> None:
    calls: list[str] = []

    class Offset:
        def __index__(self) -> int:
            calls.append("offset")
            return 0

    class Year:
        def __index__(self) -> int:
            calls.append("year")
            return year

    class Month:
        def __index__(self) -> Never:
            calls.append("month")
            raise AssertionError("the limit must stop calendar reads at the year")

    stamp = struct_time((Year(), Month(), 1, 0, 0, 0, 0, 1, 0), {"tm_gmtoff": Offset()})
    with pytest.raises(OperationalError) as caught:
        _sqlaero._encode_scalar(stamp, limit=3)
    assert caught.value.code == 65538
    assert calls == ["offset", "year"]
