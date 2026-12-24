"""Validate the actual native JSON path before result-set integration."""

# pyright: reportPrivateUsage=false

import math
from typing import Any, cast

import pytest
from tests._native_signal import NativeAlarm, native_call_offsets

from sqlaero import _sqlaero


def decode(data: bytes) -> Any:
    """Call the private native output adapter, without a Python JSON parser."""
    return _sqlaero._decode_json(data)


def test_json_exact_integers_and_signed_float_underflow() -> None:
    values = decode(b'[9007199254740993,9007199254740993.0,-0,-0.0,-1e-400]')
    assert values[:3] == [9007199254740993, 9007199254740992.0, 0]
    assert math.copysign(1.0, values[3]) == -1.0
    assert math.copysign(1.0, values[4]) == -1.0
    text = b'9' * 1000
    assert decode(text) == int(text)


def test_json_final_objects_and_duplicate_key_order() -> None:
    result = decode(b'{"a":1,"b":[true,false,null,"\\u4e2d"],"a":2}')
    assert result == {'a': 2, 'b': [True, False, None, '中']}
    assert list(result) == ['a', 'b']
    assert decode(b'""') == ''
    assert decode(b'{"":1,"k":2,"":3}') == {'': 3, 'k': 2}


@pytest.mark.parametrize('data', [
    b'1e400', b'-1e400', b'NaN', b'Infinity', b'-Infinity', b'',
    b'{}[]', b'[1,]', b'{"a":}', b'/*x*/1', b'"\\ud800"', b'"\xff"',
])
def test_json_rejects_invalid_or_out_of_range_documents(data: bytes) -> None:
    with pytest.raises(ValueError):
        decode(data)


def test_json_preserves_upstream_resource_bounds() -> None:
    assert decode(b'[' * 200 + b'0' + b']' * 200) is not None
    with pytest.raises(ValueError, match='recursion'):
        decode(b'[' * 201 + b'0' + b']' * 201)
    with pytest.raises(ValueError):
        decode(b'9' * 4301)


def test_json_bigint_keeps_its_bound_independent_of_python_text_conversion_limit() -> None:
    """Fallible native construction must retain the existing JSON number policy."""
    import sys

    previous = sys.get_int_max_str_digits()
    try:
        sys.set_int_max_str_digits(640)
        assert decode(b'9' * 1000) == 10 ** 1000 - 1
        assert decode(b'-' + b'9' * 1000) == -(10 ** 1000 - 1)
    finally:
        sys.set_int_max_str_digits(previous)


@pytest.mark.parametrize('escaped', [False, True])
def test_json_checks_signals_before_a_single_large_value_completes(escaped: bool) -> None:
    """Observe a real handler inside one value, without a timing-based SLA."""
    import gc
    from time import monotonic, sleep
    from types import FrameType

    marker = 8712394560123 + int(escaped)
    # Use the same substantial work window on fast native runners. No handler
    # observation is evidence only about delivery, not proof of a missing check.
    ascii_size = 64 * 1024 * 1024
    text = b'\\u0001' * (4 * 1024 * 1024) if escaped else b'x' * ascii_size
    payload = b'[' + str(marker).encode() + b',"' + text + b'"]'
    original = ValueError('original single-value signal')
    observed: list[int] = []
    deliveries = 0
    decode_calls = native_call_offsets(decode.__code__)

    def inspect_progress(_signum: int, frame: FrameType | None) -> None:
        nonlocal deliveries
        deliveries += 1
        if frame is None or frame.f_code is not decode.__code__ or frame.f_lasti not in decode_calls:
            return
        for value in gc.get_objects():
            if type(value) is not list:
                continue
            candidate = cast(list[object], value)
            if len(candidate) in (1, 2) and type(candidate[0]) is int and candidate[0] == marker:
                observed.append(len(candidate))
                alarm.cancel()
                raise original

    alarm = NativeAlarm(inspect_progress)
    try:
        alarm.start(0.0001, 0.0001, wait_ready=True)
        deadline = monotonic() + 5
        while deliveries == 0 and monotonic() < deadline:
            sleep(0.001)
        assert deliveries > 0, 'no real OS signal reached the prepared JSON handler'
        with pytest.raises(ValueError) as caught:
            decode(payload)
        assert caught.value is original
        assert observed == [1], 'the handler ran only after the whole value was constructed'
        assert not hasattr(original, 'error_info')
    finally:
        alarm.close()


@pytest.mark.parametrize('offset', [0, 1, 2, 3, 4, 5, 6])
@pytest.mark.parametrize('ascii_escapes', [False, True])
def test_json_string_and_both_key_positions_cross_work_windows(offset: int, ascii_escapes: bool) -> None:
    """Keep UTF-8, escapes, surrogate pairs and repeated keys exact across windows."""
    import json

    value = 'a' * (65536 - offset) + 'é中😀\\"\n\x00' + 'z' * 65540
    expected = [value, {value: 3, 'other': value}]
    encoded = json.dumps(value, ensure_ascii=ascii_escapes).encode()
    document = b'[' + encoded + b',{' + encoded + b':1,"other":' + encoded + b',' + encoded + b':3}]'
    assert decode(document) == expected


@pytest.mark.parametrize(('escape', 'message', 'column'), [
    (br'\uD800', 'unexpected end of hex escape', 9),
    (br'\uDC00', 'lone leading surrogate in hex escape', 8),
    (br'\uDC00\uD800', 'lone leading surrogate in hex escape', 8),
    (br'\uD800\n', 'unexpected end of hex escape', 10),
    (br'\uD800\u0041', 'lone leading surrogate in hex escape', 14),
    (br'\uD800\uDEq0', 'invalid escape', 13),
])
@pytest.mark.parametrize('prefix', [b'{"', b'{"ok":0,"'])
def test_json_invalid_key_surrogates_keep_syntax_before_long_whitespace(
    escape: bytes, message: str, column: int, prefix: bytes,
) -> None:
    with pytest.raises(ValueError) as caught:
        decode(prefix + escape + b'"' + b' ' * 65536 + b':1}')
    assert str(caught.value) == f'{message} at line 1 column {column + len(prefix) - 2}'


@pytest.mark.parametrize("prefix", [b'{"', b'{"ok":0,"'])
@pytest.mark.parametrize(("key", "message", "offset"), [
    (b"\xff", "invalid unicode code point", 2),
    (b"\xc3", "invalid unicode code point", 2),
    (b"\x01", r"control character (\u0000-\u001F) found while parsing a string", 1),
    (br"\q", "invalid escape", 2),
])
def test_json_invalid_key_before_long_colon_whitespace(
    prefix: bytes, key: bytes, message: str, offset: int,
) -> None:
    with pytest.raises(ValueError) as caught:
        decode(prefix + key + b'"' + b' ' * 65536 + b':1}')
    assert str(caught.value) == f"{message} at line 1 column {len(prefix) + offset}"


@pytest.mark.parametrize('bytes_before_window_end', range(1, 12))
def test_json_key_surrogate_pair_at_each_interior_work_boundary(bytes_before_window_end: int) -> None:
    prefix_length = 65536 - bytes_before_window_end
    key = b'a' * prefix_length + br'\uD83d\uDe00\u0021\"'
    expected = 'a' * prefix_length + '😀!"'
    assert decode(b'{"' + key + b'":1,"' + key + b'":2}') == {expected: 2}


@pytest.mark.parametrize('point', ['a', '\x7f', '\x80', 'é', 'Ā', '中', '\uffff', '\U00010000', '\U0010ffff'])
@pytest.mark.parametrize('offset', [-1, 0, 1, 2])
def test_json_long_unicode_storage_kinds_keep_every_scalar(point: str, offset: int) -> None:
    """Cover ASCII, Latin-1, two-byte and four-byte Python strings at the boundary."""
    value = point * (65536 // len(point.encode()) + offset)
    assert decode(b'"' + value.encode() + b'"') == value


@pytest.mark.parametrize('ending', [b'\\uD800"', b'\\uDC00"', b'\\u12xz"', b'\xff"', b'\x01"', b'\\', b''])
def test_json_invalid_string_after_work_window_preserves_error(ending: bytes) -> None:
    """A cooperative boundary must not enable partial JSON or hide invalid text."""
    with pytest.raises(ValueError):
        decode(b'"' + b'a' * 65535 + ending)


@pytest.mark.parametrize('kind', ['unicode', 'containers', 'numbers'])
def test_json_native_unicode_allocation_failure_is_fallible(kind: str) -> None:
    """Fail native Python allocations in an isolated child, never exhaust RAM."""
    import subprocess
    import sys

    source = r'''
import _testcapi
from sqlaero import _sqlaero

payload: bytes = PAYLOAD
failures: int = 0
for offset in range(30):
    failed: bool = False
    try:
        _testcapi.set_nomemory(offset, offset + 1)
        try:
            _sqlaero._decode_json(payload)
        finally:
            _testcapi.remove_mem_hooks()
    except MemoryError:
        failed = True
    failures += int(failed)
assert failures > 0
assert _sqlaero._decode_json(b'"ready"') == 'ready'
print('native allocation failures propagated as MemoryError:', failures)
'''
    payload = {
        'unicode': b'"' + b'a' * 131072 + b'"',
        'containers': b'[' + b'[],{},' * 100 + b'[]]',
        'numbers': b'[0.1,1234567,1000000000000000000000000]',
    }[kind]
    source = source.replace('PAYLOAD', repr(payload))
    # Large fault-injection inputs must not depend on OS command-line limits.
    result = subprocess.run([sys.executable, '-'], input=source, text=True,
                            capture_output=True, timeout=15, check=False)
    assert result.returncode == 0, result.stdout + result.stderr
    assert 'propagated as MemoryError' in result.stdout


def test_parallel_json_and_set_construction_with_gc_inspection() -> None:
    """Inspect GC while independent decoders build final strings and tuples."""
    import subprocess
    import sys

    source = r'''
from concurrent.futures import ThreadPoolExecutor
import gc
import json
import sys
from threading import Barrier

def gil_enabled() -> bool:
    check = getattr(sys, '_is_gil_enabled', None)
    return True if check is None else bool(check())

initial_gil: bool = gil_enabled()
from sqlaero import _sqlaero
assert gil_enabled() is initial_gil, 'extension import changed the GIL state'

# Every storage kind crosses the private Unicode filling work window. Long
# keys exercise the same path before insertion; escapes exercise jiter's tape.
texts: list[str] = [point * 65540 for point in ('a', 'é', '中', '😀')]
texts.append('\\"\n\x00' * 22000)
expected: dict[str, list[str]] = {texts[2]: texts, 'other': texts}
payload: bytes = json.dumps(expected, ensure_ascii=False).encode()
members: tuple[str, ...] = tuple(str(index) for index in range(32))
set_payload: bytes = ','.join(members).encode()
barrier: Barrier = Barrier(4, timeout=15)

def decode_worker() -> int:
    barrier.wait()
    for _ in range(12):
        assert _sqlaero._decode_json(payload) == expected
        assert _sqlaero._decode_field(248, set_payload, decode_set=True) == members
    return 12

with ThreadPoolExecutor(max_workers=3) as pool:
    futures = [pool.submit(decode_worker) for _ in range(3)]
    barrier.wait()
    for _ in range(12):
        gc.collect()
        for value in gc.get_objects():
            if type(value) is tuple and len(value) == 32:
                for index in range(len(value)):
                    _ = value[index]
    assert [future.result(timeout=30) for future in futures] == [12, 12, 12]
assert gil_enabled() is initial_gil
print('parallel JSON and SET construction with GC inspection completed')
'''
    # Send UTF-8 source bytes without the parent's locale-dependent text codec.
    result = subprocess.run([sys.executable, '-'], input=source.encode('utf-8'),
                            capture_output=True, timeout=60, check=False)
    assert result.returncode == 0, result.stdout + result.stderr
    assert b'GC inspection completed' in result.stdout


def test_long_json_whitespace_keeps_values_and_original_error_positions() -> None:
    padding = b" \t\r\n" * 20000
    assert decode(
        padding + b'[' + padding + b'1' + padding + b',' + padding
        + b'{' + padding + b'"a"' + padding + b':' + padding + b'2'
        + padding + b',' + padding + b'"b"' + padding + b':3}'
        + padding + b']' + padding
    ) == [1, {"a": 2, "b": 3}]
    with pytest.raises(ValueError, match=r"trailing comma at line 20001 column 1$"):
        decode(b"[1," + padding + b"]")
    with pytest.raises(ValueError, match=r"expected `:` at line 20001 column 1$"):
        decode(b'{"\\\"escaped"' + padding + b'=1}')


@pytest.mark.parametrize(("before", "after"), [
    (b'{"key"', b':1}'),
    (b'{"key":', b'1}'),
    (b'{"a":0,', b'"key":1}'),
    (b'[0,', b'1]'),
])
def test_json_checks_signals_inside_nested_whitespace(before: bytes, after: bytes) -> None:
    """Observe the original signal before a long whitespace segment is consumed."""
    import gc
    import json
    from time import monotonic, sleep
    from types import FrameType

    marker = 8712394560229
    prefix = b'[' + str(marker).encode() + b',' + before
    assert decode(prefix + b' ' * 65536 + after + b']') == [marker, json.loads(before + after)]
    payload = prefix + b' ' * (64 * 1024 * 1024) + after + b']'
    original = ValueError('original whitespace signal')
    decode_calls = native_call_offsets(decode.__code__)
    deliveries = 0
    observed: list[int] = []

    def inspect_progress(_signum: int, frame: FrameType | None) -> None:
        nonlocal deliveries
        deliveries += 1
        if frame is None or frame.f_code is not decode.__code__ or frame.f_lasti not in decode_calls:
            return
        for value in gc.get_objects():
            if type(value) is list:
                candidate = cast(list[object], value)
                if len(candidate) == 1 and type(candidate[0]) is int and candidate[0] == marker:
                    observed.append(len(candidate))
                    alarm.cancel()
                    raise original

    alarm = NativeAlarm(inspect_progress)
    try:
        alarm.start(0.0001, 0.0001, wait_ready=True)
        deadline = monotonic() + 5
        while deliveries == 0 and monotonic() < deadline:
            sleep(0.001)
        assert deliveries > 0, 'no real OS signal reached the prepared JSON handler'
        with pytest.raises(ValueError) as caught:
            decode(payload)
        assert caught.value is original
        assert observed == [1]
    finally:
        alarm.close()


@pytest.mark.parametrize(
    ("document", "message"),
    [
        (b"", "EOF while parsing a value at line 1 column 0"),
        (b" \t\r\n" * 16384, "EOF while parsing a value at line 16385 column 0"),
        (b" \t\r\n" * 16384 + b'["\xc3\xa9"]   >', "trailing characters at line 16385 column 10"),
        (b" \t\r\n" * 16384 + b'["\xc3\xa9",\n  ]', "trailing comma at line 16386 column 3"),
        (b" \t\r\n" * 16384 + b'"\xc3\xa9', "EOF while parsing a string at line 16385 column 3"),
        (b'["\xc3\xa9"]' + b" " * 65536 + b">", "trailing characters at line 1 column 65543"),
    ],
    ids=["empty", "whitespace-only", "trailing-token", "trailing-comma", "open-string", "long-trailing-space"],
)
def test_root_whitespace_preserves_jiter_error_coordinates(document: bytes, message: str) -> None:
    with pytest.raises(ValueError) as caught:
        decode(document)
    assert str(caught.value) == message


@pytest.mark.parametrize("leading", [False, True])
def test_json_checks_real_signals_while_consuming_root_whitespace(leading: bool) -> None:
    from time import monotonic, sleep
    from types import FrameType

    padding = b" " * (64 * 1024 * 1024)
    document = padding + b"1" if leading else b"1" + padding
    original = KeyboardInterrupt("interrupted in root whitespace")
    decode_calls = native_call_offsets(decode.__code__)
    deliveries = 0

    def interrupt(_signum: int, frame: FrameType | None) -> None:
        nonlocal deliveries
        deliveries += 1
        if frame is not None and frame.f_code is decode.__code__ and frame.f_lasti in decode_calls:
            alarm.cancel()
            raise original

    alarm = NativeAlarm(interrupt)
    try:
        alarm.start(0.0001, 0.0001, wait_ready=True)
        deadline = monotonic() + 5
        while deliveries == 0 and monotonic() < deadline:
            sleep(0.001)
        assert deliveries > 0, "no real OS signal reached the prepared JSON handler"
        with pytest.raises(KeyboardInterrupt) as caught:
            decode(document)
        assert caught.value is original
    finally:
        alarm.close()
