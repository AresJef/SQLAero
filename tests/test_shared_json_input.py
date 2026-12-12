"""Public JSON output and shared input-reading contracts, independent of MySQL."""

# pyright: reportPrivateUsage=false


import gc
import inspect
import json
import math
import os
from pathlib import Path
import subprocess
import sys
import textwrap
import weakref
from collections.abc import Callable
from concurrent.futures import ThreadPoolExecutor
from typing import Any
from uuid import UUID

import pytest

from _native_signal import private_console_options

from sqlaero import JSON, Cursor, DictCursor, SSCursor, SSDictCursor, json_dumps
from sqlaero import _sqlaero
from test_public_connection import live, requires_mysql


OBJECT_CHAIN_PROBE = """
    from concurrent.futures import ThreadPoolExecutor
    from enum import Enum
    import threading

    import numpy as np
    from sqlaero import _sqlaero, json_dumps

    prepared = lambda value: _sqlaero._encode_native_rows((value,))
    text = lambda value: _sqlaero._encode_value(value).to_bytes()
    paths = (prepared, text, json_dumps)

    def run():
        for shape in ("ndarray", "masked", "mixed"):
            value = 7
            owners = []
            for depth in range(4096):
                if shape == "mixed":
                    value = Enum("Layer", {"VALUE": value}).VALUE
                api = np.ma if shape == "masked" or (shape == "mixed" and depth % 2) else np
                array = api.empty((), dtype=object)
                np.ndarray.__setitem__(array, (), value)
                owners.append(array)
                value = array
            try:
                result = tuple(encode(value) for encode in paths)
                assert result == ([b"7"], b"7", b"7")
                print(f"4096 {shape} Object layers: {result!r}")
            finally:
                for array in reversed(owners):
                    np.ndarray.__setitem__(array, (), None)

        for api in (np, np.ma):
            cycle = api.empty((), dtype=object)
            np.ndarray.__setitem__(cycle, (), cycle)
            try:
                for encode in paths:
                    try:
                        encode(cycle)
                    except (ValueError, _sqlaero.DataError) as error:
                        assert "true cycle" in str(error)
                        if isinstance(error, _sqlaero.DataError):
                            assert error.code == 65543 and not error.is_server_error
                        print(api.__name__, type(error).__name__, str(error))
                    else:
                        raise AssertionError("a true 0D Object cycle was accepted")
                if api is np.ma:
                    outer = np.empty((), dtype=object)
                    outer[()] = cycle
                    # A masked self-cycle must never reach the object getter.
                    cycle._mask = np.array(True)
                    result = tuple(encode(outer) for encode in paths)
                    assert result == ([b"NULL"], b"NULL", b"null")
                    print(f"masked self-cycle under an ndarray: {result!r}")
                    cycle._mask = np.array([False])
                    for encode in paths:
                        try:
                            encode(outer)
                        except TypeError as error:
                            assert "same axes" in str(error)
                        else:
                            raise AssertionError("an invalid 0D mask layout was accepted")
            finally:
                np.ndarray.__setitem__(cycle, (), None)

    threading.stack_size(512 * 1024)
    with ThreadPoolExecutor(max_workers=1) as pool:
        pool.submit(run).result()
"""


SCALAR_ENUM_PROBE = """
    from datetime import date, datetime, timedelta, tzinfo
    from decimal import Decimal
    from enum import Enum
    from uuid import UUID

    import numpy as np
    from sqlaero import _sqlaero, json_dumps

    class Holiday(date, Enum):
        X = (2026, 1, 1)

    class Count(np.int64, Enum):
        X = 83

    Holiday.X._value_ = 7
    Count.X._value_ = 7

    class Amount(Decimal, Enum):
        def __new__(cls, text, member_value):
            member = Decimal.__new__(cls, text)
            member._value_ = member_value
            return member

        X = ("1.25", 7)

    class Zone(tzinfo):
        calls = 0

        def utcoffset(self, dt):
            self.calls += 1
            return timedelta(0)

    zone = Zone()

    class Stamp(datetime, Enum):
        def __new__(cls, member_value, zone):
            member = datetime.__new__(cls, 2024, 1, 2, 3, 4, 5, tzinfo=zone)
            member._value_ = member_value
            return member

        X = (7, zone)

    class Identifier(UUID, Enum):
        __setattr__ = object.__setattr__

        def __new__(cls, number, member_value):
            member = object.__new__(cls)
            UUID.__init__(member, int=number)
            member._value_ = member_value
            return member

        def __init__(self, number, member_value):
            pass

        X = (42, 7)

    class Text(str, Enum):
        def __new__(cls, text, member_value):
            member = str.__new__(cls, text)
            member._value_ = member_value
            return member

        X = ("original", 7)

    class FlagInt(int, Enum):
        def __new__(cls, number, member_value):
            member = int.__new__(cls, number)
            member._value_ = member_value
            return member

        X = (42, 7)

    def box(value, api):
        array = api.empty((), dtype=object)
        np.ndarray.__setitem__(array, (), value)
        return array

    paths = (
        lambda value: _sqlaero._encode_native_rows((value,)),
        lambda value: _sqlaero._encode_value(value).to_bytes(),
        json_dumps,
    )
    expected = (
        (Holiday.X, ([b"'2026-01-01'"], b"'2026-01-01'", b'"2026-01-01"')),
        (Count.X, ([b"83"], b"83", b"83")),
        (Amount.X, ([b"1.25"], b"1.25", b'"1.25"')),
        (Stamp.X, ([b"'2024-01-02 03:04:05'"], b"'2024-01-02 03:04:05'", b'"2024-01-02T03:04:05+00:00"')),
        (Identifier.X, ([b"'00000000-0000-0000-0000-00000000002a'"], b"'00000000-0000-0000-0000-00000000002a'", b'"00000000-0000-0000-0000-00000000002a"')),
        (Text.X, ([b"'original'"], b"'original'", b'"original"')),
        (FlagInt.X, ([b"42"], b"42", b"42")),
    )
    for value, expected_outputs in expected:
        for label, wrapped in (
            ("bare", value),
            ("ordinary Enum", Enum("Outer", {"VALUE": value}).VALUE),
            ("ndarray", box(value, np)),
            ("MaskedArray", box(value, np.ma)),
            ("nested", box(box(box(value, np), np.ma), np)),
            ("Enum inside Object", box(Enum("Outer", {"VALUE": value}).VALUE, np.ma)),
        ):
            zone.calls = 0
            result = tuple(encode(wrapped) for encode in paths)
            assert result == expected_outputs, (type(value).__name__, label, result)
            assert zone.calls == (3 if value is Stamp.X else 0), (label, zone.calls)
            print(type(value).__name__, label, result)
"""


def test_deep_numpy_object_chains_share_stack_safe_encoding() -> None:
    pytest.importorskip("numpy")
    child = subprocess.run(
        [sys.executable, "-I", "-B", "-c", textwrap.dedent(OBJECT_CHAIN_PROBE)],
        capture_output=True, text=True, timeout=45, **private_console_options(),
    )
    assert child.returncode == 0, f"exit={child.returncode}\n{child.stdout}{child.stderr}"


def test_wrapped_scalar_enum_preserves_native_value_and_callback_count() -> None:
    pytest.importorskip("numpy")
    child = subprocess.run(
        [sys.executable, "-I", "-B", "-c", textwrap.dedent(SCALAR_ENUM_PROBE)],
        capture_output=True, text=True, timeout=45, **private_console_options(),
    )
    assert child.returncode == 0, f"exit={child.returncode}\n{child.stdout}{child.stderr}"


def test_json_dumps_reports_registry_allocation_failure_as_memory_error() -> None:
    child = subprocess.run(
        [sys.executable, "-I", "-B", "-"],
        input=textwrap.dedent("""
            from _testcapi import remove_mem_hooks, set_nomemory
            from sqlaero import json_dumps

            set_nomemory(0)
            try:
                json_dumps(123)
            except MemoryError:
                pass
            else:
                raise AssertionError("expected MemoryError")
            finally:
                remove_mem_hooks()
            assert json_dumps(123) == b"123"
        """),
        text=True, capture_output=True, timeout=15, check=False,
    )
    assert child.returncode == 0, child.stdout + child.stderr


class _KeyText(str):
    pass


@pytest.mark.parametrize(
    "replacement_type", [str, int, _KeyText], ids=["exact-str", "integer", "str-subclass"],
)
@pytest.mark.parametrize("length", [3, 65])
def test_json_live_dictionary_compares_previously_emitted_keys(
    replacement_type: type[str] | type[int],
    length: int,
) -> None:
    from datetime import datetime, timedelta, tzinfo

    original = str(10101)
    replacement = replacement_type(str(10101))
    source: dict[str | int, object] = {original: 0}

    class ReplacingZone(tzinfo):
        def utcoffset(self, dt: datetime | None) -> timedelta:
            del source[original]
            del source[2]
            source[replacement] = 9
            source["tail"] = 10
            return timedelta(0)

    source["stamp"] = datetime(2024, 1, 1, tzinfo=ReplacingZone())
    source[2] = 8
    source.update({f"k{index}": index for index in range(length - 3)})
    original_refs = sys.getrefcount(original)
    replacement_refs = sys.getrefcount(replacement)
    index = length - 1
    with pytest.raises(ValueError, match=rf"collide after normalization at entry {index}\b") as caught:
        json_dumps(source)
    assert f"while serializing JSON at data[key#{index}]" in "\n".join(caught.value.__notes__)
    assert sys.getrefcount(original) == original_refs - 1
    assert sys.getrefcount(replacement) == replacement_refs + 1


@pytest.mark.parametrize("length", [4, 63, 64, 65])
def test_json_object_uses_normalized_names_after_an_exact_prefix(length: int) -> None:
    source: dict[str | int, object] = {str(index): index for index in range(length - 1)}
    source[1] = "different value"
    index = length - 1
    with pytest.raises(ValueError, match=rf"collide after normalization at entry {index}\b") as caught:
        json_dumps(source)
    assert f"while serializing JSON at data[key#{index}]" in "\n".join(caught.value.__notes__)


@pytest.mark.parametrize("length", [0, 1, 4, 63, 64, 65])
@pytest.mark.parametrize("mixed", [False, True], ids=["exact", "mixed"])
def test_json_dictionary_prefix_boundaries(length: int, mixed: bool) -> None:
    key_types = (17, _KeyText("subclass"), UUID(int=42)) if mixed else ()
    keys = [*key_types, *(f"k{index}" for index in range(length))][:length]
    source = {key: index for index, key in enumerate(keys)}
    expected = json.dumps({str(key): index for index, key in enumerate(keys)}, separators=(",", ":"))
    counts = [sys.getrefcount(key) for key in keys]
    assert json_dumps(source) == expected.encode()
    assert [sys.getrefcount(key) for key in keys] == counts


def test_json_dictionary_does_not_retain_a_large_tail_before_first_value() -> None:
    from datetime import datetime, timedelta, tzinfo

    tail = "-".join(("last", "key"))
    source: dict[str, object] = {}

    class InspectingZone(tzinfo):
        def utcoffset(self, dt: datetime | None) -> timedelta:
            assert sys.getrefcount(tail) == references
            return timedelta(0)

    source["first"] = datetime(2024, 1, 1, tzinfo=InspectingZone())
    source.update({f"k{index}": index for index in range(512)})
    source[tail] = 0
    references = sys.getrefcount(tail)
    json_dumps(source)
    assert sys.getrefcount(tail) == references


def test_json_object_backfills_a_long_exact_key() -> None:
    long_key = "long key" * 100_000
    source = {long_key: 0, _KeyText("subclass"): 1, "": 2, 4: 3}
    expected = json.dumps({str(key): value for key, value in source.items()}, separators=(",", ":"))
    references = sys.getrefcount(long_key)
    assert json_dumps(source) == expected.encode()
    assert sys.getrefcount(long_key) == references


def test_json_chunk_keeps_nonfinite_error_at_the_provider_index() -> None:
    np = pytest.importorskip("numpy")
    values = np.ones(300, dtype="float64")
    values[257] = math.inf
    with pytest.raises(ValueError, match="allow_nan=False") as caught:
        json_dumps(values, allow_nan=False)
    assert "while serializing JSON at data[257]" in "\n".join(caught.value.__notes__)
    expected: list[float | None] = [1.0] * 300
    expected[257] = None
    assert json.loads(json_dumps(values)) == expected


@pytest.mark.parametrize(("value", "expected"), [
    (None, b"null"), (True, b"true"), (False, b"false"),
    (7, b"7"), (-(2**63), b"-9223372036854775808"),
    (2**64 - 1, b"18446744073709551615"),
    (1.5, b"1.5"), (-0.0, b"-0.0"),
    ("", b'""'), ("é中文😀", '"é中文😀"'.encode()),
    ('"\\\0\n', b'"\\\"\\\\\\u0000\\n"'),
    ([], b"[]"), ((), b"[]"), (dict[str, object](), b"{}"),
    ([dict[str, object]()], b"[{}]"),
    ([7, (None, True)], b"[7,[null,true]]"),
])
def test_minimal_public_json_values(value: object, expected: bytes) -> None:
    actual = json_dumps(value)
    assert type(actual) is bytes and actual == expected


def test_json_list_uses_live_slots_after_writing_compact_integers() -> None:
    from datetime import datetime, timedelta, tzinfo

    source: list[object] = []
    calls: list[str] = []

    class ClearingZone(tzinfo):
        def utcoffset(self, dt: datetime | None) -> timedelta:
            calls.append("offset")
            source.clear()
            return timedelta(0)

    source.extend([1, datetime(2024, 1, 1, tzinfo=ClearingZone())])
    source.extend([7] * 32)
    with pytest.raises(IndexError) as caught:
        json_dumps(source)
    assert calls == ["offset"]
    assert "while serializing JSON at data[2]" in "\n".join(caught.value.__notes__)


@pytest.mark.parametrize("view", [False, True])
def test_dictionary_length_change_during_the_final_value_is_detected(view: bool) -> None:
    from datetime import datetime, timedelta, tzinfo

    source: dict[str, object] = {}

    class AddingZone(tzinfo):
        def utcoffset(self, dt: datetime | None) -> timedelta:
            source["added"] = 7
            return timedelta(0)

    source["stamp"] = datetime(2024, 1, 1, tzinfo=AddingZone())
    value = source.items() if view else source
    with pytest.raises(RuntimeError, match="input container changed length during serialization"):
        json_dumps(value)

    del source["added"]
    with pytest.raises(RuntimeError, match="input container changed length during serialization") as caught:
        _sqlaero._bind_sql("SELECT %s", (value,))
    assert "while binding args[0][1]; current request was not sent" in caught.value.__notes__


@pytest.mark.parametrize("target", ["json", "mysql"])
@pytest.mark.parametrize("concurrent", [False, True])
def test_dictionary_reads_replacements_after_callback(target: str, concurrent: bool) -> None:
    from datetime import datetime, timedelta, tzinfo

    source: dict[str, object] = {}
    calls: list[str] = []

    def replace() -> None:
        source["later"] = 9

    with ThreadPoolExecutor(max_workers=1) as executor:
        class ReplacingZone(tzinfo):
            def utcoffset(self, dt: datetime | None) -> timedelta:
                calls.append("offset")
                if concurrent:
                    executor.submit(replace).result(timeout=5)
                else:
                    replace()
                return timedelta(0)

        source["first"] = datetime(2024, 1, 1, tzinfo=ReplacingZone())
        source["later"] = 7
        if target == "json":
            assert json.loads(json_dumps(source))["later"] == 9
        else:
            actual = _sqlaero._bind_sql("SELECT %s", (source,))
            assert len(actual) == 1 and actual[0].endswith(b",9)")
    assert calls == ["offset"]


@pytest.mark.parametrize(("stamp", "length"), [
    ("first", 1), ("first", 2), ("first", 3), ("first", 4),
    ("middle", 2), ("middle", 3), ("middle", 4),
])
@pytest.mark.parametrize("grow", [False, True], ids=["replace", "grow"])
def test_dictionary_item_finalizers_follow_items_iterator_timing(
    stamp: str, length: int, grow: bool,
) -> None:
    from datetime import datetime, timedelta, tzinfo

    source: dict[str, object] = {}
    keys = ("first", "middle", "last", "tail")[:length]
    destination = "extra" if grow else keys[-1]
    calls: list[str] = []

    class Zone(tzinfo):
        def utcoffset(self, dt: datetime | None) -> timedelta:
            calls.append("offset")
            source[stamp] = None
            return timedelta(0)

        def __del__(self) -> None:
            calls.append("finalize")
            source[destination] = 99

    source.update(dict.fromkeys(keys, 7))
    if length > 1:
        source["middle"] = 0
    expected = source.copy()
    expected[stamp] = "2025-01-01T00:00:00+00:00"
    source[stamp] = datetime(2025, 1, 1, tzinfo=Zone())
    if grow and length >= 3:
        message = (
            "input container changed length during serialization" if length == 3
            else "dictionary changed size during iteration"
        )
        with pytest.raises(RuntimeError) as caught:
            json_dumps(source)
        assert str(caught.value) == message
        assert "while serializing JSON at data[key#3]" in "\n".join(caught.value.__notes__)
    else:
        if length == 4:
            expected["tail"] = 99
        assert json.loads(json_dumps(source)) == expected
    assert source[destination] == 99
    assert calls == ["offset", "finalize"]


@pytest.mark.parametrize("digits", [21, 65, 66, 1000, 6000])
@pytest.mark.parametrize("negative", [False, True])
def test_json_integer_precision_has_no_sql_or_python_string_limit(digits: int, negative: bool) -> None:
    # The expected decimal is constructed independently, without int->str or
    # changing Python's process-global maximum decimal conversion setting.
    value = 10**digits + 123
    expected = b"1" + b"0" * (digits - 3) + b"123"
    if negative:
        value = -value
        expected = b"-" + expected
    assert json_dumps(value) == expected
    assert json_dumps([value]) == b"[" + expected + b"]"


def test_public_json_document_has_no_mysql_packet_quota() -> None:
    # J10/current resource policy: independent JSON is not a COM_QUERY.
    length = 64 * 1024 * 1024 + 1
    source = "a" * length
    result = json_dumps(source)
    assert type(result) is bytes and len(result) == length + 2
    assert result[:1] == result[-1:] == b'"'
    assert result.count(b"a") == length


def test_json_wide_integer_subclass_reads_only_base_storage() -> None:
    class Integer(int):
        def __int__(self) -> int:
            raise AssertionError("must read actual int base storage")
        def __index__(self) -> int:
            raise AssertionError("must read actual int base storage")
        def __str__(self) -> str:
            raise AssertionError("must not create a Python decimal string")
        def bit_length(self) -> int:
            raise AssertionError("must not call an overridden size method")

    value = Integer(10**100 + 7)
    assert json_dumps(value) == b"1" + b"0" * 99 + b"7"


def test_concurrent_integer_exports_keep_independent_native_owners() -> None:
    value = 10**6000 + 123
    expected = b"1" + b"0" * 5997 + b"123"
    def read(index: int) -> bytes:
        return json_dumps(value if index % 2 == 0 else -value)
    with ThreadPoolExecutor(max_workers=4) as pool:
        results = list(pool.map(read, range(16)))
    assert results == [expected if index % 2 == 0 else b"-" + expected for index in range(16)]


def test_large_integer_returns_to_signal_control_during_native_work() -> None:
    # An isolated process makes a missing checkpoint a bounded test failure.
    # Three deliveries inside a frame containing only the json_dumps call
    # distinguish growing native work from one entry/final signal check.
    script = textwrap.dedent("""
        import sys
        from _native_signal import NativeAlarm, native_call_offsets
        from sqlaero import json_dumps
        value = 1 << 2_000_000
        original = RuntimeError('original integer signal')
        count = 0
        def serialize():
            return json_dumps(value)
        offsets = native_call_offsets(serialize.__code__)
        def interrupt(number, frame):
            global count
            if frame is None or frame.f_code is not serialize.__code__ or frame.f_lasti not in offsets:
                return
            count += 1
            if count == 3:
                alarm.cancel()
                raise original
        alarm = NativeAlarm(interrupt)
        try:
            alarm.start(0.001, 0.001, wait_ready=True)
            try:
                serialize()
            except RuntimeError as error:
                assert error is original and count == 3
                assert 'while serializing JSON at data' in '\\n'.join(error.__notes__)
            else:
                raise AssertionError('large integer never observed growing-work signals')
        finally:
            alarm.close()
        assert not hasattr(sys, '_is_gil_enabled') or sys._is_gil_enabled() == (not sysconfig_free)
    """)
    # Import mode must stay unchanged; do not turn the GIL on to pass the probe.
    free = hasattr(sys, "_is_gil_enabled") and not getattr(sys, "_is_gil_enabled")()
    script = "sysconfig_free = " + repr(free) + "\n" + script
    env = dict(os.environ)
    env["PYTHONPATH"] = str(Path(__file__).parent) + os.pathsep + env.get("PYTHONPATH", "")
    result = subprocess.run([sys.executable, "-c", script], **private_console_options(env),
                            capture_output=True, text=True, timeout=15)
    assert result.returncode == 0, (result.stdout, result.stderr)


@pytest.mark.parametrize("value", [math.nan, math.inf, -math.inf])
def test_nonfinite_is_null_or_an_explicit_strict_error(value: float) -> None:
    assert json_dumps(value) == b"null"
    assert _sqlaero._encode_native_scalar(JSON(value)) == b"'null'"
    with pytest.raises(ValueError, match="allow_nan"):
        json_dumps(value, allow_nan=False)
    with pytest.raises(ValueError, match="allow_nan"):
        _sqlaero._encode_native_scalar(JSON(value, allow_nan=False))


def test_both_public_signatures_show_the_real_default() -> None:
    assert str(inspect.signature(JSON)) == "(data, *, allow_nan=True)"
    assert str(inspect.signature(json_dumps)) == "(data, *, allow_nan=True)"


def test_both_public_entries_accept_the_same_data_keyword() -> None:
    payload: list[object] = [7, None]
    wrapped = JSON(data=payload, allow_nan=False)
    assert wrapped.data is payload and wrapped.allow_nan is False
    assert json_dumps(data=payload, allow_nan=False) == b"[7,null]"
    assert _sqlaero._encode_native_scalar(wrapped) == b"'[7,null]'"
    assert JSON(data=None).data is None
    assert json_dumps(data=None) == b"null"
    unsupported = object()
    assert JSON(data=unsupported).data is unsupported


@pytest.mark.parametrize("factory", [JSON, json_dumps])
@pytest.mark.parametrize("shape", ["missing", "extra", "duplicate", "obj", "both_names", "unknown"])
def test_public_json_data_keyword_keeps_normal_argument_errors(
    factory: Callable[..., object], shape: str,
) -> None:
    with pytest.raises(TypeError):
        if shape == "missing":
            factory()
        elif shape == "extra":
            factory(7, False)
        elif shape == "duplicate":
            factory(7, data=8)
        elif shape == "obj":
            factory(obj=7)
        elif shape == "both_names":
            factory(data=7, obj=8)
        else:
            factory(data=7, unknown=8)


@pytest.mark.parametrize("flag", [0, 1, None, "true"])
def test_allow_nan_is_strict_for_both_entries(flag: Any) -> None:
    with pytest.raises(TypeError, match="allow_nan"):
        json_dumps(7, allow_nan=flag)
    with pytest.raises(TypeError, match="allow_nan"):
        JSON(7, allow_nan=flag)


def test_wrapper_is_lazy_readonly_and_reads_current_payload_each_time() -> None:
    data: list[object] = [7, "ab"]
    wrapped = JSON(data)
    assert wrapped.data is data and wrapped.allow_nan is True
    assert _sqlaero._encode_native_scalar(wrapped) == b"'[7,\\\"ab\\\"]'"
    data.append(8)
    assert _sqlaero._encode_native_scalar(wrapped) == b"'[7,\\\"ab\\\",8]'"
    with pytest.raises(AttributeError):
        wrapped.data = []  # type: ignore[misc]
    with pytest.raises(AttributeError):
        wrapped.allow_nan = False  # type: ignore[misc]
    # Construction does not test the payload's serialization support.
    JSON(object())
    with pytest.raises(TypeError):
        json_dumps(wrapped)
    with pytest.raises(TypeError):
        json_dumps([wrapped])


@pytest.mark.parametrize("many",[False,True])
@pytest.mark.parametrize("itemize",[False,True])
@pytest.mark.parametrize(("payload", "literal"), [
    (None, "'null'"),
    (True, "'true'"),
    (False, "'false'"),
    (dict[str, object](), "'{}'"),
    ([7, 8], "'[7,8]'"),
    (float("nan"), "'null'"),
])
def test_json_wrapper_is_one_text_parameter_for_all_root_flags(payload: object,literal: str,many: bool,itemize: bool) -> None:
    wrapped=JSON(payload)
    assert _sqlaero._escape_projection(wrapped,many=many,itemize=itemize)==literal
    with pytest.raises(TypeError):json_dumps(wrapped)


def test_strict_wrapper_and_nested_wrapper_fail_only_when_serialized() -> None:
    strict=JSON(float("nan"),allow_nan=False)
    assert json_dumps(strict.data)==b"null"
    with pytest.raises(ValueError):json_dumps(strict.data,allow_nan=strict.allow_nan)
    with pytest.raises(ValueError):_sqlaero._escape_projection(strict)
    nested=JSON([JSON(7)])
    with pytest.raises(TypeError):_sqlaero._escape_projection(nested)


def test_json_encoding_and_embedded_temporal_text_do_not_inherit_mysql_value_policy() -> None:
    wrapped=JSON({"value":"🙂"})
    assert json_dumps(wrapped.data)=='{"value":"🙂"}'.encode()
    with pytest.raises(UnicodeEncodeError):
        _sqlaero._bind_sql("SELECT %s",(wrapped,),charset="latin1")
    np=pytest.importorskip("numpy")
    timestamp=JSON(np.datetime64("2026-11-12T08:09:10.123456789","ns"))
    assert json_dumps(timestamp.data)==b'"2026-11-12T08:09:10.123456789"'
    requests=_sqlaero._bind_sql("SELECT %s",(timestamp,))
    assert len(requests)==1 and b"2026-11-12T08:09:10.123456789" in requests[0]


def test_actual_subclasses_read_base_values_without_replacement_protocols() -> None:
    class Integer(int):
        def __int__(self) -> int:
            raise AssertionError("must read int base storage")
        def __index__(self) -> int:
            raise AssertionError("must read int base storage")
    class Float(float):
        def __float__(self) -> float:
            raise AssertionError("must read float base storage")
    class Text(str):
        def __str__(self) -> str:
            raise AssertionError("must read str base storage")
    class Binary(bytes):
        def __bytes__(self) -> bytes:
            raise AssertionError("must read bytes base storage")
    for value, expected, sql in [
        (Integer(7), b"7", b"7"), (Float(1.5), b"1.5", b"1.5e0"),
        (Integer(2**64 - 1), b"18446744073709551615", b"18446744073709551615"),
        (Text("base"), b'"base"', b"'base'"),
    ]:
        assert json_dumps(value) == expected
        assert _sqlaero._encode_native_scalar(value) == sql
    assert _sqlaero._encode_native_scalar(Binary(b"ab")) == b"CAST(X'6162' AS BINARY)"
    with pytest.raises(TypeError):
        json_dumps(Binary(b"ab"))


@pytest.mark.parametrize("value", ["\ud800", "x\ud800y", "\ud83d\ude00", "😀\udfff"])
def test_actual_surrogates_are_rejected_even_as_a_pair(value: str) -> None:
    with pytest.raises(UnicodeEncodeError) as caught:
        json_dumps(value)
    expected = next(index for index, point in enumerate(value) if 0xD800 <= ord(point) <= 0xDFFF)
    assert caught.value.object is value
    assert (caught.value.start, caught.value.end) == (expected, expected + 1)


def test_long_unicode_and_controls_do_not_change_data() -> None:
    source = ('é中😀"\\\0\n' * 45_000) + "tail"
    assert json.loads(json_dumps(source)) == source
    assert _sqlaero._encode_native_scalar(source) == _sqlaero._encode_scalar(source)


@pytest.mark.parametrize("width", [15, 16, 17, 1023, 1024, 1025, 4095, 4096, 4097])
def test_json_string_marker_boundaries_match_independent_standard_output(width: int) -> None:
    for point in range(128):
        left, right = "a" * (width // 2), "z" * (width - width // 2 - 1)
        for text in (left + chr(point) + right, left + chr(point) + "中😀" + right):
            for value in (text, {text: [text]}):
                expected = json.dumps(value, ensure_ascii=False, separators=(",", ":")).encode("utf-8")
                assert json_dumps(value) == expected


@pytest.mark.parametrize("prefix", [
    pytest.param("中" * 59, id="ucs2-at-checkpoint"),
    pytest.param("😀" * 16_379, id="ucs4-at-window-limit"),
    pytest.param("é" * 65536, id="latin1-65536"),
    pytest.param("中" * 65535, id="ucs2-65535"),
    pytest.param("😀" * 65537, id="ucs4-65537"),
])
def test_unicode_storage_windows_keep_original_source_positions(prefix: str) -> None:
    # Pytest includes the parameter ID in PYTEST_CURRENT_TEST; raw long values
    # exceed Windows' environment-variable limit before this test can run.
    source = prefix + "\ud800tail"
    for encode in (json_dumps, _sqlaero._encode_native_scalar):
        with pytest.raises(UnicodeEncodeError) as caught:
            encode(source)
        assert caught.value.object is source
        assert (caught.value.start, caught.value.end) == (len(prefix), len(prefix) + 1)


@pytest.mark.parametrize("width", [0, 1, 63, 64, 255, 256, 257, 16_384, 16_385, 65535, 65536, 65537])
def test_bounded_base_text_storage_uses_exact_characters(width: int) -> None:
    class Text(str):
        def __str__(self) -> str:
            raise AssertionError("must read actual base text storage")
        def __len__(self) -> int:
            raise AssertionError("must read actual base text length")

    for pattern in ("a", "a'\\\0\n", "\u00c3\u00a9", "\u00c2\u00a3", "é", "中😀"):
        source = (pattern * (width // len(pattern) + 1))[:width]
        expected = json.dumps(source, ensure_ascii=False, separators=(",", ":")).encode("utf-8")
        assert json_dumps(source) == expected
        assert json_dumps(Text(source)) == expected
        expected_object = json.dumps(
            {source: [source]}, ensure_ascii=False, separators=(",", ":"),
        ).encode("utf-8")
        assert json_dumps({Text(source): [Text(source)]}) == expected_object


@pytest.mark.parametrize(("size", "encoded_size"), [(1024, 3074), (262144, 786434)])
def test_dense_json_escapes_match_all_three_target_boundaries(
    size: int, encoded_size: int,
) -> None:
    dense = '"\\\n\0' * (size // 4)
    assert len(json_dumps(dense)) == encoded_size
    # Cover the boundaries between dense runs, ordinary UTF-8, and control
    # characters with both two- and six-byte escapes.
    mixed = "é😀" + dense + "中" + "".join(chr(index) for index in range(32)) + "\\tail"
    encoder = _sqlaero._prepare_encoder()
    for source in (dense, mixed):
        expected = json.dumps(source, ensure_ascii=False, separators=(",", ":")).encode("utf-8")
        assert encoder.encode_json(source).to_bytes() == expected
        public = json_dumps(source)
        assert type(public) is bytes and public == expected
        for no_backslash in (False, True):
            sql = _sqlaero._prepare_encoder(no_backslash=no_backslash)
            assert sql.encode(JSON(source)).to_bytes() == sql.encode(expected.decode("utf-8")).to_bytes()


def test_independent_calls_share_no_writer_or_wrapper_output_state() -> None:
    payload: list[object] = [7, "é中😀" * 1000, [None, True, -0.0]]
    wrapped = JSON(payload)
    expected = json_dumps(payload)

    def read(index: int) -> tuple[bytes, bytes]:
        assert index >= 0
        return json_dumps(wrapped.data), _sqlaero._encode_native_scalar(wrapped)

    sql = _sqlaero._encode_native_scalar(wrapped)
    with ThreadPoolExecutor(max_workers=4) as pool:
        assert all(result == (expected, sql) for result in pool.map(read, range(64)))


def test_depth_cycles_and_repeated_independent_references() -> None:
    source: object = None
    for _ in range(64):
        source = [source]
    assert json_dumps(source) == b"[" * 64 + b"null" + b"]" * 64
    with pytest.raises(ValueError, match="64"):
        json_dumps([source])
    cyclic: list[object] = []
    cyclic.append(cyclic)
    with pytest.raises(ValueError, match="cycle"):
        json_dumps(cyclic)
    shared = [7]
    assert json_dumps([shared, shared]) == b"[[7],[7]]"


def test_wrapper_payload_cycle_can_be_collected() -> None:
    class Payload(list[object]):
        pass
    data = Payload()
    reference = weakref.ref(data)
    wrapped = JSON(data)
    data.append(wrapped)
    del data, wrapped
    gc.collect()
    assert reference() is None


@requires_mysql
@pytest.mark.parametrize("label", ["84", "97"])
@pytest.mark.parametrize("prepared", [False, True])
@pytest.mark.parametrize("kind", [Cursor, DictCursor, SSCursor, SSDictCursor])
@pytest.mark.parametrize("no_backslash", [False, True])
def test_wrapper_is_a_text_value_through_both_protocols_and_four_cursors(
    label: str,
    prepared: bool,
    kind: type[Cursor] | type[DictCursor] | type[SSCursor] | type[SSDictCursor],
    no_backslash: bool,
) -> None:
    payload = [7, "O'Reilly\\\0😀; SELECT 99", None]
    with live(label) as connection, connection.cursor(kind, prepared=prepared) as cursor:
        cursor.decode_json = True
        if no_backslash:
            cursor.execute("SET SESSION sql_mode='NO_BACKSLASH_ESCAPES'")
        count = cursor.execute("SELECT CAST(%s AS JSON) AS payload", (JSON(payload),))
        assert count is None if kind in (SSCursor, SSDictCursor) else count == 1
        expected = (({"payload": payload},) if kind in (DictCursor, SSDictCursor)
                    else ((payload,),))
        assert cursor.fetchall() == expected
        cursor.execute("SELECT ISNULL(%s) AS n, JSON_TYPE(%s) AS j, JSON_TYPE(%s) AS s",
                       (None, JSON(None), JSON("null")))
        expected_nulls = (({"n": 1, "j": "NULL", "s": "STRING"},)
                          if kind in (DictCursor, SSDictCursor) else ((1, "NULL", "STRING"),))
        assert cursor.fetchall() == expected_nulls


def _sparse_two_key_dictionary(
    first_before_gap: bool, first_value: object, last_key: str, last_value: object,
) -> dict[str | int, object]:
    import ctypes

    source: dict[str | int, object] = {}
    if first_before_gap:
        source["7"] = first_value
    for key in range(100_000):
        source[key] = None
    if not first_before_gap:
        source["7"] = first_value
    source[last_key] = last_value
    for key in range(100_000):
        del source[key]

    # No other thread can mutate this unpublished dictionary during inspection.
    next_key = ctypes.pythonapi.PyDict_Next
    next_key.argtypes = [ctypes.py_object, ctypes.POINTER(ctypes.c_ssize_t),
                         ctypes.c_void_p, ctypes.c_void_p]
    next_key.restype = ctypes.c_int
    positions: list[int] = []
    position = ctypes.c_ssize_t()
    while next_key(source, ctypes.byref(position), None, None):
        positions.append(position.value)
    assert positions == ([1, 100_002] if first_before_gap else [100_001, 100_002])
    return source


@pytest.mark.parametrize("first_before_gap", [False, True])
def test_sparse_dictionary_first_value_fails_before_second_value(first_before_gap: bool) -> None:
    from datetime import datetime, timedelta, tzinfo

    calls: list[str] = []

    class MustNotVisit(tzinfo):
        def utcoffset(self, dt: datetime | None) -> timedelta:
            calls.append("offset")
            return timedelta(0)

    tail = datetime(2024, 1, 1, tzinfo=MustNotVisit())
    source = _sparse_two_key_dictionary(first_before_gap, object(), "tail", tail)
    with pytest.raises(TypeError, match="unsupported JSON input") as caught:
        json_dumps(source)
    assert caught.value.__notes__ == ['while serializing JSON at data["7"]']
    assert not calls


@pytest.mark.parametrize("first_before_gap", [False, True])
def test_sparse_dictionary_checks_collisions_against_emitted_keys(
    first_before_gap: bool,
) -> None:
    from datetime import datetime, timedelta, tzinfo

    calls: list[str] = []

    class ReplacingZone(tzinfo):
        def utcoffset(self, dt: datetime | None) -> timedelta:
            calls.append("offset")
            del source["later"]
            source[7] = 1
            return timedelta(0)

    stamp = datetime(2024, 1, 1, tzinfo=ReplacingZone())
    source = _sparse_two_key_dictionary(first_before_gap, stamp, "later", 2)

    assert len(source) == 2
    with pytest.raises(ValueError, match="keys collide after normalization at entry 1") as caught:
        json_dumps(source)
    assert "while serializing JSON at data[key#1]" in caught.value.__notes__
    assert calls == ["offset"]


@pytest.mark.parametrize(("payload", "expected"), [
    (None, b"null"),
    (True, b"true"),
    (0.1, b"0.1"),
    (math.inf, b"null"),
    (7, b"7"),
])
def test_streaming_json_scalar_matches_buffered_json(payload: object, expected: bytes) -> None:
    assert json_dumps(payload) == expected
    sql = _sqlaero._prepare_encoder()
    assert sql.encode(JSON(payload)).to_bytes() == b"'" + expected + b"'"


def test_streaming_json_strict_float_keeps_root_diagnostic() -> None:
    sql = _sqlaero._prepare_encoder()
    with pytest.raises(ValueError, match="nonfinite") as caught:
        sql.encode(JSON(math.inf, allow_nan=False))
    assert "while serializing JSON at data" in caught.value.__notes__


@pytest.mark.parametrize("values", [
    range(7, 1_000, 3),
    range(400, -400, -3),
    range(-(2**63), -(2**63) + 300),
    range(2**63 - 1, 2**63 - 301, -1),
    range(2**63 - 16, 2**63 + 40),
    range(2**64, 2**64 + 1),
    range(0),
    range(7, 8, 2**70),
])
def test_range_keeps_exact_order_and_integer_boundaries(values: range) -> None:
    expected = json.dumps([list(values)], separators=(",", ":")).encode()
    assert json_dumps([values]) == expected
    assert _sqlaero._encode_native_scalar(JSON([values])) == b"'" + expected + b"'"


def test_range_reports_signal_at_a_native_element() -> None:
    from types import FrameType

    from _native_signal import NativeAlarm, native_call_offsets

    value = range(10_000_000, -10_000_000, -1)
    original = RuntimeError("original range signal")

    def serialize() -> bytes:
        return json_dumps(value)

    offsets = native_call_offsets(serialize.__code__)
    deliveries = 0

    def interrupt(number: int, frame: FrameType | None) -> None:
        nonlocal deliveries
        if frame is None or frame.f_code is not serialize.__code__ or frame.f_lasti not in offsets:
            return
        deliveries += 1
        if deliveries == 3:
            alarm.cancel()
            raise original

    alarm = NativeAlarm(interrupt)
    try:
        alarm.start(0.001, 0.001, wait_ready=True)
        with pytest.raises(RuntimeError) as caught:
            serialize()
        assert caught.value is original
        assert "while serializing JSON at data[" in "\n".join(getattr(caught.value, "__notes__", []))
    finally:
        alarm.close()


def test_namedtuple_and_struct_time_emit_names_in_field_order() -> None:
    from time import struct_time
    from typing import NamedTuple

    class Record(NamedTuple):
        short: int
        café: None

    record = Record(7, None)
    expected = '{"short":7,"café":null}'.encode()
    assert json_dumps(record) == expected
    assert _sqlaero._encode_native_scalar(JSON(record)) == b"'" + expected.replace(b'"', rb'\"') + b"'"
    calendar = struct_time((2024, 2, 29, 1, 2, 3, 3, 60, 0, "UTC", 0))
    assert json_dumps(calendar) == (
        b'{"tm_year":2024,"tm_mon":2,"tm_mday":29,"tm_hour":1,"tm_min":2,'
        b'"tm_sec":3,"tm_wday":3,"tm_yday":60,"tm_isdst":0,"tm_zone":"UTC","tm_gmtoff":0}'
    )


def _check_provider_member(member: object, document: bytes, mysql: bytes | None = None) -> None:
    from enum import Enum

    np = pytest.importorskip("numpy")

    class Outer(Enum):
        X = member

    class Double(Enum):
        X = Outer.X

    def box(value: object) -> Any:
        array = np.empty((), dtype=object)
        array[()] = value
        return array

    vector = np.empty(2, dtype=object)
    vector[0], vector[1] = member, Outer.X
    for value in (member, Outer.X, Double.X, box(member), box(Outer.X), vector):
        expected = b"[" + document + b"," + document + b"]" if value is vector else document
        assert json_dumps(value) == expected
        quoted = expected.replace(b'"', b'\\"')
        assert _sqlaero._bind_sql("SELECT %s", JSON(value)) == [b"\x03SELECT '" + quoted + b"'"]
        if mysql is not None and value is not vector:
            assert _sqlaero._encode_value(value).to_bytes() == mysql
            assert _sqlaero._encode_native_rows((value,)) == [mysql]


def test_numpy_provider_members_keep_mask_and_record_before_enum() -> None:
    from enum import Enum

    np = pytest.importorskip("numpy")

    class Reading(np.ma.MaskedArray, Enum):
        def __new__(cls, n: int, missing: bool) -> Any:
            value = np.ma.MaskedArray.__new__(cls, n + 1, mask=missing)
            value._value_ = n
            return value

        MISSING = (42, True)
        PRESENT = (51, False)

    class Record(np.void, Enum):
        def __new__(cls, n: int) -> Any:
            value = np.array([(n,)], dtype=(cls, [("id", "i8")]))[0]
            value._value_ = n
            return value

        X = 121

    class Blob(np.void, Enum):
        def __new__(cls, n: int) -> Any:
            value = np.zeros(1, dtype=(cls, 8))[0]
            value._value_ = n
            return value

        X = 73

    class Plain(np.ndarray, Enum):
        def __new__(cls, n: int) -> Any:
            value = np.array(92).view(cls)
            value._value_ = n
            return value

        X = 55

    assert np.ma.is_masked(Reading.MISSING) and not np.ma.is_masked(Reading.PRESENT)
    _check_provider_member(Reading.MISSING, b"null", b"42")
    _check_provider_member(Reading.PRESENT, b"52", b"51")
    _check_provider_member(Record.X, b'{"id":121}')
    _check_provider_member(Blob.X, b"73")
    _check_provider_member(Plain.X, b"92", b"55")


def test_pandas_provider_members_keep_real_container_storage() -> None:
    from enum import Enum

    np = pytest.importorskip("numpy")
    pd = pytest.importorskip("pandas")

    class Series(pd.Series, Enum):
        def __new__(cls, n: int) -> Any:
            value = object.__new__(cls)
            pd.Series.__init__(value, [n, n + 1])
            value._value_ = n
            return value

        def __init__(self, n: int) -> None:
            pass

        X = 73

    class Frame(pd.DataFrame, Enum):
        def __new__(cls, n: int) -> Any:
            value = object.__new__(cls)
            pd.DataFrame.__init__(value, {"a": [n, n + 1]})
            value._value_ = n
            return value

        def __init__(self, n: int) -> None:
            pass

        X = 73

    class Index(pd.Index, Enum):
        def __new__(cls, n: int) -> Any:
            value = pd.Index([n, n + 1])
            value.__class__ = cls
            value._value_ = n
            return value

        X = 73

    class Nullable(pd.arrays.IntegerArray, Enum):
        def __new__(cls, n: int) -> Any:
            value = object.__new__(cls)
            pd.arrays.IntegerArray.__init__(value, np.array([n, n + 1]), np.array([False, True]))
            value._value_ = n
            return value

        def __init__(self, n: int) -> None:
            pass

        X = 73

    _check_provider_member(Series.X, b"[73,74]")
    _check_provider_member(Frame.X, b'[{"a":73},{"a":74}]')
    _check_provider_member(Index.X, b"[73,74]")
    _check_provider_member(Nullable.X, b"[73,null]")


def test_polars_member_is_cloned_once_per_reached_value(monkeypatch: pytest.MonkeyPatch) -> None:
    from enum import Enum

    pl = pytest.importorskip("polars")

    class Frame(pl.DataFrame, Enum):
        def __new__(cls, n: int) -> Any:
            value = object.__new__(cls)
            pl.DataFrame.__init__(value, {"a": [n, n + 1]})
            value._value_ = n
            return value

        def __init__(self, n: int) -> None:
            pass

        X = 73

    original = pl.DataFrame.clone
    calls: list[object] = []

    def clone(frame: object) -> Any:
        calls.append(frame)
        return original(frame)

    monkeypatch.setattr(pl.DataFrame, "clone", clone)
    _check_provider_member(Frame.X, b'[{"a":73},{"a":74}]')
    # Five individual positions and two vector elements, each serialized twice.
    assert len(calls) == 14


def test_arrow_member_rejection_does_not_enter_export() -> None:
    from enum import Enum

    pa = pytest.importorskip("pyarrow")
    calls: list[str] = []

    class Unsupported(pa.Array, Enum):
        def __new__(cls, n: int) -> Any:
            value = pa.Array.__new__(cls)
            value._value_ = n
            return value

        def __init__(self, n: int) -> None:
            pass

        def __arrow_c_array__(self, *args: object) -> None:
            calls.append("array")
            raise AssertionError("unqualified array was exported")

        def __arrow_c_stream__(self, *args: object) -> None:
            calls.append("stream")
            raise AssertionError("unqualified stream was exported")

        X = 73

    class Outer(Enum):
        X = Unsupported.X

    for value in (Unsupported.X, Outer.X):
        with pytest.raises(TypeError, match="Arrow extension storage"):
            json_dumps(value)
    assert calls == []
