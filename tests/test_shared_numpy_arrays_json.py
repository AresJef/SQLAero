"""The same checked ndarray cells feed JSON without Python scalar materialization."""

# pyright: reportPrivateUsage=false


import json
from collections.abc import Callable

import pytest
from tests._native_signal import private_console_options

from sqlaero import JSON, _sqlaero, json_dumps

pytestmark = pytest.mark.optional_provider

np = pytest.importorskip("numpy")


@pytest.mark.parametrize("dtype", ["i1", ">i2", "i4", ">i8", "u8", "f2", ">f4", "f8", "U2", "S3"])
@pytest.mark.parametrize("rows", [10, 33])
@pytest.mark.parametrize("layout", ["contiguous", "reversed", "transposed"])
def test_owned_array_runs_preserve_every_cell_across_rows_and_strides(
    dtype: str, rows: int, layout: str,
) -> None:
    count = rows * 32
    if dtype == "U2":
        values = np.array((["a", "中", "🙂", ""] * ((count + 3) // 4))[:count], dtype=dtype)
    elif dtype == "S3":
        values = np.array(([b"a", b"ab", b"abc", b""] * ((count + 3) // 4))[:count], dtype=dtype)
    else:
        values = (np.arange(count) % 17).astype(dtype)
    values = values.reshape(rows, 32)
    if layout == "reversed":
        values = values[::-1, ::-1]
    elif layout == "transposed":
        values = values.T
    actual = values.tolist()

    def literal(value: object) -> str:
        if isinstance(value, bytes):
            return "CAST(X'" + value.hex() + "' AS BINARY)"
        if isinstance(value, str):
            return "'" + value + "'"
        if isinstance(value, float):
            return f"{value:.1f}e0"
        return str(value)

    assert _sqlaero._escape_projection(values) == [tuple(literal(value) for value in row) for row in actual]
    if dtype == "S3":
        with pytest.raises(TypeError):
            json_dumps(values)
    else:
        assert json_dumps(values) == json.dumps(actual, ensure_ascii=False, separators=(",", ":")).encode()


@pytest.mark.parametrize("dtype", ["i1", "i2", "i4", "i8", "u1", "u2", "u4", "u8", "f2", "f4", "f8", "?", "U8", "O"])
@pytest.mark.parametrize("layout", ["vector", "reverse", "matrix", "transpose", "empty", "zero_columns"])
def test_standard_array_values_and_axes_are_shared(dtype: str, layout: str) -> None:
    value = np.array([[0, 1, 2], [3, 4, 5]], dtype=dtype)
    if layout == "vector":
        value = value[0]
    elif layout == "reverse":
        value = value[0, ::-1]
    elif layout == "transpose":
        value = value.T
    elif layout == "empty":
        value = value[:0]
    elif layout == "zero_columns":
        value = value[:, :0]
    expected = value.tolist()
    assert json.loads(json_dumps(value)) == expected
    # The wrapper remains exactly one SQL text value containing that document.
    assert _sqlaero._encode_value(JSON(value)).to_bytes() == _sqlaero._encode_value(json_dumps(value).decode()).to_bytes()


@pytest.mark.parametrize("dtype", [">i2", ">i4", ">i8", ">u2", ">u4", ">u8", ">f2", ">f4", ">f8"])
def test_non_native_order_arrays_preserve_actual_values(dtype: str) -> None:
    values = np.array([[1, 2], [3, 4]], dtype=dtype)
    assert json.loads(json_dumps(values)) == [[1, 2], [3, 4]]


@pytest.mark.parametrize("reverse", [False, True])
def test_signed64_extrema_across_owned_block_boundaries(reverse: bool) -> None:
    expected = list(range(1027))
    expected[1] = -(1 << 63)
    expected[1023] = (1 << 63) - 1
    expected[1024] = -7
    values = np.array(expected, dtype="=i8")
    if reverse:
        values = values[::-1]
        expected.reverse()
    assert json_dumps(values) == json.dumps(expected, separators=(",", ":")).encode("ascii")
    sql = "(" + ",".join(map(str, expected)) + ")"
    assert _sqlaero._encode_value(values).to_bytes() == sql.encode("ascii")


@pytest.mark.parametrize("reverse", [False, True])
def test_unsigned8_strides_across_owned_block_boundaries(reverse: bool) -> None:
    expected = list(range(256)) * 4 + [255, 0, 128]
    storage = np.zeros(2 * len(expected), dtype="u1")
    values = storage[::2]
    values[:] = expected
    if reverse:
        values = values[::-1]
        expected.reverse()
    assert json_dumps(values) == json.dumps(expected, separators=(",", ":")).encode("ascii")
    sql = "(" + ",".join(map(str, expected)) + ")"
    assert _sqlaero._encode_value(values).to_bytes() == sql.encode("ascii")


@pytest.mark.parametrize("dtype", ["<u2", ">u2"])
@pytest.mark.parametrize("reverse", [False, True])
def test_unsigned16_byte_order_across_owned_block_boundaries(dtype: str, reverse: bool) -> None:
    expected = [0, 65535, 256, 32768, 1] * 205 + [256, 65535]
    storage = np.zeros(2 * len(expected), dtype=dtype)
    values = storage[::2]
    values[:] = expected
    if reverse:
        values = values[::-1]
        expected.reverse()
    assert json_dumps(values) == json.dumps(expected, separators=(",", ":")).encode("ascii")
    sql = "(" + ",".join(map(str, expected)) + ")"
    assert _sqlaero._encode_value(values).to_bytes() == sql.encode("ascii")


@pytest.mark.parametrize("layout", ["contiguous", "reversed", "transposed"])
def test_signed64_table_extrema_across_owned_block_boundaries(layout: str) -> None:
    values = np.arange(31 * 35, dtype="=i8").reshape(31, 35)
    values[0, 0] = -(1 << 63)
    values[29, 8] = (1 << 63) - 1
    values[29, 9] = -7
    if layout == "reversed":
        values = values[::-1, ::-1]
    elif layout == "transposed":
        values = values.T
    expected = values.tolist()
    assert json_dumps(values) == json.dumps(expected, separators=(",", ":")).encode("ascii")
    assert _sqlaero._escape_projection(values) == [tuple(map(str, row)) for row in expected]


def test_actual_float_width_nonfinite_and_negative_zero_policies() -> None:
    assert json_dumps(np.array([0.1], dtype="f4")) == b"[0.10000000149011612]"
    for dtype in ["f2", "f4", "f8"]:
        values = np.array([-0.0, float("nan"), float("inf"), -float("inf")], dtype=dtype)
        assert json_dumps(values) == b"[-0.0,null,null,null]"
        with pytest.raises(ValueError, match="allow_nan"):
            json_dumps(values, allow_nan=False)


@pytest.mark.parametrize("dtype", ["S0", "S2", "V2", "c8", "c16"])
def test_unsupported_json_schema_is_not_hidden_by_empty_arrays(dtype: str) -> None:
    for values in [np.empty(0, dtype=dtype), np.zeros(1, dtype=dtype)]:
        with pytest.raises(TypeError):
            json_dumps(values)


def test_array_unicode_nul_emoji_and_actual_surrogate_error() -> None:
    values = np.array(["a\0b", "😀", ""], dtype="U4")
    assert json_dumps(values) == '["a\\u0000b","😀",""]'.encode()
    for value in ["\ud800", "\ud800\udc00"]:
        with pytest.raises(UnicodeEncodeError) as caught:
            json_dumps(np.array([value], dtype="U2"))
        assert "data[0]" in " ".join(caught.value.__notes__)


def test_short_owned_unicode_keeps_the_original_surrogate_diagnostic() -> None:
    text = "a\ud800b"
    values = np.array(["中文\x00🙂"] * 33 + [text], dtype="=U16")
    with pytest.raises(UnicodeEncodeError) as caught:
        json_dumps(values)
    assert (caught.value.object, caught.value.start, caught.value.end) == (text, 1, 2)
    assert "data[33]" in " ".join(caught.value.__notes__)


def test_array_objects_keep_structure_missing_and_true_cycle_boundaries() -> None:
    values = np.empty(2, dtype=object)
    values[:] = [{"key": [7]}, None]
    assert json_dumps(values) == b'[{"key":[7]},null]'
    values[1] = values
    with pytest.raises(ValueError, match="cycle"):
        json_dumps(values)


@pytest.mark.parametrize("unit", ["ps", "fs", "as", "generic", "0ns"])
@pytest.mark.parametrize("tag", ["M8", "m8"])
def test_array_nat_precedes_finite_unit_policy(unit: str, tag: str) -> None:
    suffix = "" if unit == "generic" else "[" + unit + "]"
    values = np.array([np.iinfo("i8").min], dtype="i8").view(tag + suffix)
    assert json_dumps(values) == b"[null]"
    with pytest.raises((TypeError, ValueError)):
        json_dumps(np.array([1], dtype="i8").view(tag + suffix))


def test_temporal_metadata_uses_actual_short_unicode_storage() -> None:
    import pathlib
    import subprocess
    import sys
    script = """
import pathlib, sys
import numpy as np
import sqlaero
assert str(pathlib.Path(sqlaero._sqlaero.__file__).resolve()) == sys.argv[1]
class Unit(str):
    def __len__(self):
        raise AssertionError('must read actual Unicode length')
    def __str__(self):
        raise AssertionError('must read actual Unicode value')
np.datetime_data = lambda dtype: (Unit('D'), 1)
value = np.array([1], dtype='i8').view('M8[D]')
actual = sqlaero.json_dumps(value)
assert actual == b'["1970-01-02T00:00:00"]'
encoded = sqlaero._sqlaero._encode_value(value).to_bytes()
assert encoded == b"('1970-01-02 00:00:00')"
"""
    result = subprocess.run([sys.executable, "-I", "-B", "-c", script, str(pathlib.Path(_sqlaero.__file__).resolve())],
                            capture_output=True, text=True, timeout=30, check=False)
    assert result.returncode == 0, result.stdout + result.stderr


def test_typed_array_charges_its_actual_container_depth() -> None:
    source = np.empty(1, dtype=object)
    value: object = 7
    for _ in range(63):
        value = [value]
    source[0] = value
    assert json.loads(json_dumps(source)) == [value]
    source[0] = [value]
    with pytest.raises(ValueError, match="64"):
        json_dumps(source)


def test_stable_typed_arrays_have_independent_concurrent_readers() -> None:
    from concurrent.futures import ThreadPoolExecutor
    values = np.arange(128, dtype=">i8")[::-1]
    expected = list(range(127, -1, -1))
    def read(_index: int) -> None:
        for _ in range(20):
            assert json.loads(json_dumps(values)) == expected
    with ThreadPoolExecutor(max_workers=4) as pool:
        list(pool.map(read, range(4)))


@pytest.mark.parametrize("shape", ["many", "single", "error_payload", "tensor", "empty_tensor", "masked", "masked_record"])
def test_typed_array_long_native_work_preserves_original_signal(
    shape: str, record_property: Callable[[str, object], None],
) -> None:
    import pathlib
    import subprocess
    import sys
    script = "shape = " + repr(shape) + "\n" + """
import numpy as np
import time
import sys
sys.path.insert(0, sys.argv[1])
from tests._native_signal import NativeAlarm, native_call_offsets
from sqlaero import json_dumps
if shape == 'masked':
    value = np.ma.array(np.arange(1000000, dtype='i8'), mask=True)
elif shape == 'masked_record':
    value = np.ma.array(np.zeros(1000000, dtype=[('id','i8'),('other','i8')]), mask=False)
    value.mask['other'] = True
else:
    # Keep a single Unicode value and leave scheduling margin for the CI
    # sender; the three native-frame deliveries remain mandatory.
    value = (np.arange(1000000, dtype='i8') if shape == 'many' else np.array(['a' * 16000000]) if shape == 'single'
         else np.array([chr(0xd800) + 'a' * 2000000]) if shape == 'error_payload'
         else np.arange(1000000, dtype='i8').reshape(100, 100, 100) if shape == 'tensor'
         else np.empty((1000000, 0, 2), dtype='i8'))
json_dumps(np.array([1], dtype='i8'))
original = MemoryError('original growing typed-array work error')
count = 0
deliveries = 0
started = None
def serialize():
    return json_dumps(value)
offsets = native_call_offsets(serialize.__code__)
def interrupt(number, frame):
    global count, deliveries
    deliveries += 1
    if frame is None or frame.f_code is not serialize.__code__ or frame.f_lasti not in offsets:
        return
    count += 1
    if count == 3:
        alarm.cancel()
        raise original
alarm = NativeAlarm(interrupt)
try:
    alarm.start(0.0001, 0.0001, wait_ready=True)
    started = time.perf_counter()
    try:
        serialize()
    except MemoryError as error:
        assert error is original and count == 3
        assert 'while serializing JSON at data' in '\\n'.join(error.__notes__)
    else:
        raise AssertionError('typed native work did not observe repeated signals')
finally:
    elapsed = None if started is None else time.perf_counter() - started
    alarm.close()
    print('typed native signal', shape, count, deliveries, elapsed, flush=True)
"""
    result = subprocess.run(
        [sys.executable, "-I", "-B", "-c", script, str(pathlib.Path(__file__).resolve().parent.parent)],
        capture_output=True, text=True, timeout=20, check=False, **private_console_options(),
    )
    record_property('typed_array_subprocess_signal', result.stdout)
    assert result.returncode == 0, result.stdout + result.stderr


@pytest.mark.parametrize(
    ("dtype", "low", "high"),
    [("i2", -(1 << 15), (1 << 15) - 1), ("u8", 0, (1 << 64) - 1)],
)
def test_fixed_width_scalar_and_projected_vector_agree_at_owned_block_edges(
    dtype: str, low: int, high: int,
) -> None:
    expected = [low, high, 1] * 350
    source = np.array(expected, dtype=dtype)[::-1]
    expected.reverse()
    assert _sqlaero._escape_projection(source) == tuple(map(str, expected))
    assert json_dumps(source) == json.dumps(expected, separators=(",", ":")).encode("ascii")
    scalar_type = source.dtype.type
    for number in (low, high):
        assert json_dumps(scalar_type(number)) == str(number).encode("ascii")


@pytest.mark.parametrize("order", ["<", ">"])
def test_long_unicode_uses_logical_width_and_original_codec_positions(order: str) -> None:
    text = "é" * 3073 + "x"
    source = np.array([text], dtype=f"{order}U65536")
    expected = b"\x03SELECT '" + text.encode("latin1") + b"'"
    assert _sqlaero._bind_sql("SELECT %s", source, charset="latin1", limit=len(expected)) == [expected]
    assert json_dumps(source) == ('["' + text + '"]').encode()
    invalid = text + "🙂"
    source[0] = invalid
    with pytest.raises(UnicodeEncodeError) as caught:
        _sqlaero._bind_sql("SELECT %s", source, charset="latin1")
    assert (caught.value.object, caught.value.start, caught.value.end) == (invalid, len(text), len(invalid))
    surrogate = text + "\ud800"
    source[0] = surrogate
    for convert in (json_dumps, _sqlaero._escape_projection):
        with pytest.raises(UnicodeEncodeError) as rejected:
            convert(source)
        assert rejected.value.object == surrogate
        assert (rejected.value.start, rejected.value.end) == (len(text), len(surrogate))
