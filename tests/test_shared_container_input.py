"""Real container storage is shared; target layout never calls replacements."""

# pyright: reportPrivateUsage=false
from typing import Any
from typing import cast
from collections.abc import Callable
import json


import pytest
import os
from pathlib import Path
import subprocess
import sys
import textwrap
from concurrent.futures import ThreadPoolExecutor

from tests._native_signal import private_console_options

from sqlaero import _sqlaero, json_dumps


def hostile(base: type, data: object) -> object:
    def forbidden(*_args: object, **_kwargs: object) -> object:
        raise AssertionError("replacement container method must not execute")
    Child = type("Child", (base,), {name: forbidden for name in
        ("__iter__", "__len__", "__getitem__", "__str__", "values", "keys", "items", "copy")})
    return Child(data)


@pytest.mark.parametrize(("base", "data", "sql", "json"), [
    (list, [7, 8], b"(7,8)", b"[7,8]"),
    (tuple, (7, 8), b"(7,8)", b"[7,8]"),
    (dict, {"a": 7, "b": 8}, b"(7,8)", b'{"a":7,"b":8}'),
    (set, {7}, b"(7)", b"[7]"),
    (frozenset, {7}, b"(7)", b"[7]"),
])
def test_true_container_subclasses_use_base_storage_for_both_targets(base: type, data: object, sql: bytes, json: bytes) -> None:
    value = hostile(base, data)
    assert _sqlaero._encode_value(value).to_bytes() == sql
    assert json_dumps(value) == json


@pytest.mark.parametrize("source", [
    range(0),
    range(-2**63, -2**63 - 1, -1),
    range(2**63 - 1, 2**63, 2**70),
    range(2**80, 2**80 + 1),
    range(31),
    range(32),
    range(-30, 40, 2),
    range(2**63 - 1, 2**63 - 65, -2),
    range(-2**63, -2**63 + 64),
    range(-2**63 + 31, -2**63 - 1, -1),
    range(2**63 - 32, 2**63),
    range(2**63 - 16, 2**63 + 20),
    # Here offset * step can exceed signed width while every value fits.
    range(-2**63, 2**63, 2**58),
    range(2**63 - 1, -2**63 - 1, -(2**58)),
    range(0, 32 * 2**64, 2**64),
])
def test_range_keeps_exact_values_and_target_shapes(source: range) -> None:
    values = [str(value).encode("ascii") for value in source]
    sql = b"(" + b",".join(values) + b")"
    assert _sqlaero._encode_value(source).to_bytes() == sql
    assert json_dumps(source) == json.dumps(list(source), separators=(",", ":")).encode("ascii")
    assert _sqlaero._bind_sql("SELECT %s", (source,)) == [b"\x03SELECT " + sql]
    if values:
        assert _sqlaero._bind_sql("SELECT %s", source, many=True) == [
            b"\x03SELECT " + value for value in values
        ]


def test_long_range_projection_propagates_a_signal_at_its_current_position() -> None:
    script = textwrap.dedent(r"""
        import re
        from tests._native_signal import NativeAlarm, native_call_offsets
        from sqlaero import _sqlaero

        source = range(4_000_000)
        original = KeyboardInterrupt("original range projection signal")
        count = 0

        def project():
            return _sqlaero._escape_projection(source)

        offsets = native_call_offsets(project.__code__)

        def interrupt(number, frame):
            global count
            if frame is None or frame.f_code is not project.__code__ or frame.f_lasti not in offsets:
                return
            count += 1
            if count == 3:
                alarm.cancel()
                raise original

        alarm = NativeAlarm(interrupt)
        try:
            alarm.start(0.002, 0.002, wait_ready=True)
            try:
                project()
            except KeyboardInterrupt as error:
                assert error is original and count == 3
                match = re.search(r"while binding args\[(\d+)\]; current request was not sent",
                                  "\n".join(error.__notes__))
                assert match is not None and 0 <= int(match[1]) < len(source)
            else:
                raise AssertionError("long range did not observe its pending signal")
        finally:
            alarm.close()
        assert _sqlaero._escape_projection(range(33)) == tuple(map(str, range(33)))
    """)
    env = dict(os.environ)
    env["PYTHONPATH"] = str(Path(__file__).parent.parent) + os.pathsep + env.get("PYTHONPATH", "")
    result = subprocess.run(
        [sys.executable, "-c", script], **private_console_options(env),
        capture_output=True, text=True, timeout=15
    )
    assert result.returncode == 0, (result.stdout, result.stderr)


@pytest.mark.parametrize("base", [list, tuple, dict])
@pytest.mark.parametrize("many", [False, True])
def test_true_subclass_root_layout_reuses_the_same_actual_elements(base: type, many: bool) -> None:
    source = hostile(base, {"a": 7, "b": 8} if base is dict else [7, 8])
    if many:
        assert _sqlaero._bind_sql("SELECT %s", source, many=True) == [b"\x03SELECT 7", b"\x03SELECT 8"]
    else:
        assert _sqlaero._bind_sql("SELECT %s,%s", source) == [b"\x03SELECT 7,8"]


@pytest.mark.parametrize("base", [list, dict])
def test_cycle_identity_does_not_depend_on_a_normalized_copy(base: type) -> None:
    source = hostile(base, [] if base is list else {})
    if base is list:
        list[object].append(cast(list[object], source), source)
    else:
        dict[str, object].__setitem__(cast(dict[str, object], source), "self", source)
    with pytest.raises(Exception, match="cycle"):
        _sqlaero._encode_value(source)
    with pytest.raises(ValueError, match="cycle"):
        json_dumps(source)


def test_an_unregistered_iterable_does_not_gain_implicit_support() -> None:
    class Iterable:
        def __iter__(self):
            raise AssertionError("unregistered iterable must not be called")
    for convert in (_sqlaero._encode_value, json_dumps):
        with pytest.raises(TypeError):
            convert(Iterable())


@pytest.mark.parametrize(("projection", "sql", "json"), [
    (dict[str, object].keys, b"('a','b')", b'["a","b"]'),
    (dict[str, object].values, b"(7,8)", b"[7,8]"),
    (dict[str, object].items, b"(7,8)", b'[["a",7],["b",8]]'),
])
def test_dict_views_keep_their_real_projection_without_forwarding_overrides(projection: Callable[[Any], object], sql: bytes, json: bytes) -> None:
    value = hostile(dict, {"a": 7, "b": 8})
    view = projection(value)
    assert _sqlaero._encode_value(view).to_bytes() == sql
    assert json_dumps(view) == json


def test_keys_keep_complete_unicode_names_and_reject_normalized_collisions() -> None:
    assert json_dumps({"a\0x": 7, "a\0y": 8}) == b'{"a\\u0000x":7,"a\\u0000y":8}'
    assert json_dumps({"é": 7, "e\u0301": 8}) == '{"é":7,"é":8}'.encode()
    assert json_dumps({"A": 7, "a": 8}) == b'{"A":7,"a":8}'
    for value in ({1: 7, "1": 8}, {-7: 7, "-7": 8}):
        with pytest.raises(ValueError, match="collid"):
            json_dumps(value)


@pytest.mark.parametrize("earlier_names", [2, 3])
def test_key_collision_keeps_its_ordinal_on_each_side_of_the_inline_limit(earlier_names: int) -> None:
    source: dict[str | int, object] = {f"field{index}": index for index in range(earlier_names)}
    source[7] = "numeric key"
    source["7"] = "string key"
    with pytest.raises(ValueError) as caught:
        json_dumps(source)
    index = earlier_names + 1
    assert str(caught.value) == f"JSON object keys collide after normalization at entry {index}"
    assert f"while serializing JSON at data[key#{index}]" in getattr(caught.value, "__notes__", ())


def test_true_key_subclasses_ignore_display_and_conversion_replacements() -> None:
    class Integer(int):
        def __int__(self):
            raise AssertionError("no int conversion")
        def __index__(self):
            raise AssertionError("no index conversion")
        def __str__(self):
            raise AssertionError("no int display conversion")
    class Text(str):
        def __str__(self):
            raise AssertionError("no text display conversion")
    assert json_dumps({Integer(7): 1, Text("a"): 2}) == b'{"7":1,"a":2}'


@pytest.mark.parametrize("key", [True, False, None, 1.5, (1, 2), b"a"])
def test_non_key_families_do_not_gain_string_conversion(key: object) -> None:
    with pytest.raises(TypeError, match="keys"):
        json_dumps({key: 7})


def test_wide_integer_keys_share_the_exact_bounded_conversion() -> None:
    integer = 10**6000 + 123
    text = "1" + "0" * 5997 + "123"
    assert json_dumps({integer: 7}) == b'{"' + text.encode() + b'":7}'
    # Acquisition fragment sizes differ; normalized equality still must agree.
    with pytest.raises(ValueError, match="collid"):
        json_dumps({integer: 7, text: 8})


def test_long_key_compares_and_escapes_full_suffixes() -> None:
    prefix = "😀" * 100000
    assert json_dumps({prefix + "x": 7, prefix + "y": 8}) == (
        b'{"' + prefix.encode() + b'x":7,"' + prefix.encode() + b'y":8}'
    )


def test_shared_stable_subclass_containers_have_independent_concurrent_outputs() -> None:
    source = hostile(dict, {"first": hostile(list, [7, 8]), "second": {7}})
    def read(_index: int) -> bytes:
        return json_dumps(source)
    with ThreadPoolExecutor(max_workers=4) as pool:
        outputs = list(pool.map(read, range(64)))
    assert outputs == [b'{"first":[7,8],"second":[7]}'] * 64


def test_long_key_work_returns_to_signal_checks_without_publishing_a_prefix() -> None:
    script = textwrap.dedent("""
        import sys
        from tests._native_signal import NativeAlarm, native_call_offsets
        from sqlaero import json_dumps
        # Allow many 1 ms ticks even on fast hosts. Bound the key to 24 MB
        # and its UTF-8 payload to 48 MB in the time-limited subprocess.
        source = {"é" * 24_000_000: 7}
        original = MemoryError('original long-key signal')
        count = 0
        def serialize():
            return json_dumps(source)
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
            except MemoryError as error:
                assert error is original and count == 3
                assert 'while serializing JSON at data[key#0]' in '\\n'.join(error.__notes__)
            else:
                raise AssertionError('long key had no growing-work checks')
        finally:
            alarm.close()
    """)
    env = dict(os.environ)
    env["PYTHONPATH"] = str(Path(__file__).parent.parent) + os.pathsep + env.get("PYTHONPATH", "")
    result = subprocess.run([sys.executable, "-c", script], **private_console_options(env), capture_output=True, text=True, timeout=15)
    assert result.returncode == 0, (result.stdout, result.stderr)


@pytest.mark.parametrize("target", ["sql", "json", "bind", "whole"])
@pytest.mark.parametrize("action", ["replace", "shrink", "append", "raise"])
def test_list_acquisition_preserves_callback_mutation_and_original_failure(target: str, action: str) -> None:
    from datetime import datetime, timedelta, tzinfo

    source: list[object] = []
    original = MemoryError("original list acquisition callback failure")

    class Zone(tzinfo):
        def utcoffset(self, value: datetime | None) -> timedelta:
            if action == "replace":
                source[1] = 8
            elif action == "shrink":
                del source[1:]
            elif action == "append":
                source.append(9)
            else:
                source.clear()
                raise original
            return timedelta(0)

    source.extend([datetime(2026, 1, 2, tzinfo=Zone()), 7])

    def convert() -> bytes | list[bytes]:
        if target == "sql":
            return _sqlaero._encode_value(source).to_bytes()
        if target == "json":
            return json_dumps(source)
        if target == "whole":
            return _sqlaero._bind_sql("SELECT %s", source, itemize=False)
        return _sqlaero._bind_sql("SELECT %s,%s", source)

    if action == "raise":
        with pytest.raises(MemoryError) as caught:
            convert()
        assert caught.value is original
    elif action == "shrink":
        with pytest.raises(IndexError):
            convert()
    else:
        number = b"8" if action == "replace" else b"7"
        if target == "json":
            expected: bytes | list[bytes] = b'["2026-01-02T00:00:00+00:00",' + number + b"]"
        elif target == "sql":
            expected = b"('2026-01-02 00:00:00'," + number + b")"
        elif target == "whole":
            expected = [b"\x03SELECT ('2026-01-02 00:00:00'," + number + b")"]
        else:
            expected = [b"\x03SELECT '2026-01-02 00:00:00'," + number]
        assert convert() == expected


@pytest.mark.parametrize("target", ["sql", "json"])
def test_list_item_ownership_survives_concurrent_replacement_and_shrink(target: str) -> None:
    script = textwrap.dedent(r"""
        import json
        import sys
        from concurrent.futures import ThreadPoolExecutor
        from threading import Event
        from sqlaero import _sqlaero, json_dumps

        target = sys.argv[1]
        allowed = {f"v{index:03d}" for index in range(64)}
        source = sorted(allowed)
        stop = Event()
        ready = Event()
        release = Event()
        sql_values = {f"'{value}'".encode() for value in allowed}

        def mutate() -> None:
            source[:] = sorted(allowed)
            ready.set()
            if not release.wait(5):
                raise AssertionError("reader did not observe the full list")
            while not stop.is_set():
                source[:] = [f"v{index:03d}" for index in range(64)]
                source[:] = [f"v{index:03d}" for index in range(31, -1, -1)]
                source.clear()
                source.append("v000")

        def read_once() -> int:
            if target == "json":
                values = json.loads(json_dumps(source))
                if not isinstance(values, list) or not all(value in allowed for value in values):
                    raise AssertionError(values)
            else:
                result = _sqlaero._encode_value(source).to_bytes()
                if not result.startswith(b"(") or not result.endswith(b")"):
                    raise AssertionError(result)
                values = result[1:-1].split(b",") if result != b"()" else []
                if not all(value in sql_values for value in values):
                    raise AssertionError(values)
            return len(values)

        def read() -> int:
            nonempty = 0
            for _ in range(64):
                try:
                    nonempty += read_once() > 0
                except IndexError:
                    continue
            return nonempty

        with ThreadPoolExecutor(max_workers=5) as pool:
            writer = pool.submit(mutate)
            try:
                if not ready.wait(5) or read_once() != 64:
                    raise AssertionError("missing nonempty snapshot")
                release.set()
                readers = [pool.submit(read) for _ in range(4)]
                if sum(reader.result(timeout=15) for reader in readers) == 0:
                    raise AssertionError("all concurrent reads were empty")
            finally:
                release.set()
                stop.set()
            writer.result(timeout=5)
    """)
    completed = subprocess.run([sys.executable, "-c", script, target], capture_output=True, text=True, timeout=25)
    assert completed.returncode == 0, completed.stdout + completed.stderr
