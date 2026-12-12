"""Pandas sources expose actual native facts to both immediate targets."""

# pyright: reportPrivateUsage=false


from collections.abc import Callable
import json
from typing import Any, cast
from datetime import timezone, timedelta
from zoneinfo import ZoneInfo

import pytest
from sqlaero import JSON, _sqlaero, json_dumps
from sqlaero.error_codes import SQLAeroErrorCode
from sqlaero.errors import OperationalError

pd = pytest.importorskip("pandas")
np = pytest.importorskip("numpy")


@pytest.mark.parametrize(("factory", "expected"), [
    (lambda: pd.Series([7, 8], index=["u", "u"], name="id"), [7, 8]),
    (lambda: pd.Index([7, 8], name="ignored"), [7, 8]),
    (lambda: pd.RangeIndex(5, 0, -2), [5, 3, 1]),
    (lambda: pd.CategoricalIndex(["ab", None, "ab"]), ["ab", None, "ab"]),
    (lambda: pd.Categorical(["ab", None, "cd"]), ["ab", None, "cd"]),
    (lambda: pd.MultiIndex.from_tuples([(7, "ab"), (8, "cd")]), [[7, "ab"], [8, "cd"]]),
    (lambda: pd.array([7, None, 8], dtype="Int64"), [7, None, 8]),
    (lambda: pd.array([0.5, None], dtype="Float64"), [0.5, None]),
    (lambda: pd.array([True, None, False], dtype="boolean"), [True, None, False]),
    (lambda: pd.array(["ab", None], dtype="string[python]"), ["ab", None]),
    (lambda: pd.arrays.NumpyExtensionArray(np.array([7, 8])), [7, 8]),
    (lambda: pd.array(["2026-11-12T08:09:10.123456789", None], dtype="datetime64[ns]"), ["2026-11-12T08:09:10.123456789", None]),
    (lambda: pd.array([900, None], dtype="timedelta64[ns]"), ["PT0.0000009S", None]),
    (lambda: pd.DatetimeIndex(["2026-11-12T08:09:10.123456789", None]), ["2026-11-12T08:09:10.123456789", None]),
    (lambda: pd.to_timedelta([900, None], unit="ns"), ["PT0.0000009S", None]),
    (lambda: pd.DataFrame({"id": [7, 8], "name": ["ab", "cd"]}), [{"id": 7, "name": "ab"}, {"id": 8, "name": "cd"}]),
])
def test_pandas_actual_values_reach_json_without_sql_or_row_materialization(
    factory: Callable[[], object], expected: object,
) -> None:
    assert json.loads(json_dumps(factory())) == expected


@pytest.mark.parametrize(("dtype", "present", "sql"), [
    ("Int64", -9, "-9"),
    ("UInt64", 2**64 - 1, str(2**64 - 1)),
    ("Float32", 0.5, "0.5e0"),
    ("boolean", True, "1"),
])
def test_nullable_vector_windows_preserve_missing_values(dtype: str, present: object, sql: str) -> None:
    values = [present if index % 7 > 1 else None for index in range(1107)]
    source = pd.Series(values, dtype=dtype).iloc[3:1104]
    expected = values[3:1104]
    literal = "(" + ",".join("NULL" if value is None else sql for value in expected) + ")"
    assert _sqlaero._encode_value(source).to_bytes() == literal.encode()
    assert json.loads(json_dumps(source, allow_nan=False)) == expected


@pytest.mark.parametrize("kind", ["series", "frame", "index", "range", "integer", "string", "numpy", "datetime", "timedelta", "categorical"])
def test_real_pandas_subclasses_ignore_all_replacement_attribute_access(kind: str) -> None:
    factories: dict[str, Callable[[], Any]] = {
        "series": lambda: pd.Series([7, 8]),
        "frame": lambda: pd.DataFrame({"id": [7, 8]}),
        "index": lambda: pd.Index([7, 8]),
        "range": lambda: pd.RangeIndex(7, 9),
        "integer": lambda: pd.array([7, None, 8], dtype="Int64"),
        "string": lambda: pd.array(["ab", None], dtype="string[python]"),
        "numpy": lambda: pd.arrays.NumpyExtensionArray(np.array([7, 8])),
        "datetime": lambda: pd.array(["2026-11-12", None], dtype="datetime64[ns]"),
        "timedelta": lambda: pd.array([900, None], dtype="timedelta64[ns]"),
        "categorical": lambda: pd.Categorical(["ab", None]),
    }
    value = factories[kind]()
    base = cast(type[Any], type(value))
    child = type("ActualChild", (base,), {"__slots__": ()})
    value.__class__ = child
    calls: list[str] = []

    def forbidden(self: object, name: str) -> Any:
        calls.append(name)
        raise AssertionError("Pandas replacement access ran")

    child.__getattribute__ = forbidden
    if kind == "frame":
        expected: object = [{"id": 7}, {"id": 8}]
    elif kind in ("series", "index", "range", "numpy"):
        expected = [7, 8]
    elif kind == "integer":
        expected = [7, None, 8]
    elif kind in ("string", "categorical"):
        expected = ["ab", None]
    elif kind == "datetime":
        expected = ["2026-11-12T00:00:00", None]
    else:
        expected = ["PT0.0000009S", None]
    assert json.loads(json_dumps(value)) == expected
    assert calls == []


@pytest.mark.parametrize("columns", [["id", "id"], [1, "1"]])
def test_pandas_json_checks_actual_output_names_only(columns: list[object]) -> None:
    value = pd.DataFrame([[7, 8]], columns=columns)
    with pytest.raises(ValueError, match="collid"):
        json_dumps(value)
    assert _sqlaero._escape_projection(value) == [("7", "8")]
    assert json_dumps(value.iloc[:0]) == b"[]"


def test_pandas_table_names_keep_embedded_nul_and_zero_width_rows() -> None:
    assert json_dumps(pd.DataFrame([[7, 8]], columns=["a\0x", "a\0y"])) == b'[{"a\\u0000x":7,"a\\u0000y":8}]'
    assert json_dumps(pd.DataFrame(index=[0, 1])) == b"[{},{}]"
    assert json_dumps(pd.DataFrame([[7]], columns=[np.uint64(2**64 - 1)])) == b'[{"18446744073709551615":7}]'


@pytest.mark.parametrize(("value", "expected"), [
    (pd.Timestamp("2026-11-12T08:09:10.123456789"), b'"2026-11-12T08:09:10.123456789"'),
    (pd.Timestamp("2026-11-12T08:09:10.123456789+08:00"), b'"2026-11-12T08:09:10.123456789+08:00"'),
    (pd.Timestamp(np.datetime64("12000-01-01", "s")), b'"12000-01-01T00:00:00"'),
    (pd.Timedelta(-900, unit="ns"), b'"-PT0.0000009S"'),
])
def test_pandas_temporal_scalars_preserve_source_resolution_and_offset(value: object, expected: bytes) -> None:
    assert json_dumps(value) == expected


@pytest.mark.parametrize("kind", ["array", "index", "series", "frame"])
@pytest.mark.parametrize(("zone", "expected"), [
    (timezone.utc, ["2026-11-01T05:30:00.123456789+00:00", "2026-11-01T06:30:00.123456789+00:00"]),
    (timezone(timedelta(hours=8)), ["2026-11-01T13:30:00.123456789+08:00", "2026-11-01T14:30:00.123456789+08:00"]),
    (ZoneInfo("America/New_York"), ["2026-11-01T01:30:00.123456789-04:00", "2026-11-01T01:30:00.123456789-05:00"]),
])
def test_aware_pandas_arrays_preserve_each_actual_offset_and_full_precision(
    kind: str, zone: object, expected: list[str],
) -> None:
    value = pd.DatetimeIndex(["2026-11-01T05:30:00.123456789Z", "2026-11-01T06:30:00.123456789Z"]).tz_convert(zone)
    data = {"array": lambda: value.array, "index": lambda: value,
            "series": lambda: pd.Series(value), "frame": lambda: pd.DataFrame({"at": value})}[kind]()
    result: object = [{"at": item} for item in expected] if kind == "frame" else expected
    assert json.loads(json_dumps(data)) == result


def test_wide_aware_array_uses_native_seconds_without_a_python_datetime_narrowing() -> None:
    value = pd.DatetimeIndex(np.array(["12000-01-01"], dtype="M8[s]")).tz_localize(timezone.utc)
    assert json_dumps(value) == b'["12000-01-01T00:00:00+00:00"]'


def test_nullable_mask_is_distinct_from_an_actual_unmasked_nan() -> None:
    value = pd.arrays.FloatingArray(np.array([float("nan"), 1.5]), np.array([False, True]))
    assert json_dumps(value) == b"[null,null]"
    with pytest.raises(ValueError, match="nonfinite"):
        json_dumps(value, allow_nan=False)
    value = pd.arrays.FloatingArray(np.array([float("nan")]), np.array([True]))
    assert json_dumps(value, allow_nan=False) == b"[null]"


def test_nullable_signed_vector_keeps_actual_mask_and_bounds_in_both_json_outputs() -> None:
    expected = [-(2**63), None, 2**63 - 1, 0] * 275
    values = np.array([-(2**63), 47, 2**63 - 1, 0] * 275, dtype=np.int64)
    mask = np.array([False, True, False, False] * 275)
    source = pd.Series(pd.arrays.IntegerArray(values[::-1], mask[::-1]), copy=False)
    payload = json_dumps(expected[::-1])
    assert json_dumps(source) == payload
    assert json_dumps([source]) == b"[" + payload + b"]"
    assert _sqlaero._encode_value(JSON(source)).to_bytes() == b"'" + payload + b"'"


def test_string_missing_nan_is_not_a_valid_nonfinite_float_value() -> None:
    value = pd.array(["ab", None], dtype=pd.StringDtype(storage="python", na_value=np.nan))
    assert json_dumps(value, allow_nan=False) == b'["ab",null]'


@pytest.mark.parametrize("nullable", [False, True])
def test_native_float_vector_failure_keeps_the_cross_window_coordinate(nullable: bool) -> None:
    values = np.zeros(1030, dtype=np.float64)
    values[1023:1026] = [float("nan"), -0.0, float("inf")]
    if nullable:
        mask = np.zeros(len(values), dtype=np.bool_)
        mask[1023] = True
        source = pd.arrays.FloatingArray(values, mask)
        failed = 1025
    else:
        source = values
        failed = 1023

    with pytest.raises(ValueError, match="nonfinite") as caught:
        json_dumps({"values": source}, allow_nan=False)
    assert f"data.values[{failed}]" in " ".join(caught.value.__notes__)


def test_compact_pandas_range_preserves_order_across_windows() -> None:
    source = pd.RangeIndex(2048, -10, -2)
    expected = list(range(2048, -10, -2))
    assert json_dumps(source) == json_dumps(expected)
    assert _sqlaero._encode_value(source).to_bytes() == _sqlaero._encode_value(expected).to_bytes()


@pytest.mark.parametrize("limit", [2056, 2057])
def test_native_vector_packet_limit_locates_the_actual_position(limit: int) -> None:
    values = np.full(1050, 1, dtype=np.int64)
    values[1024] = 1234567890
    strided = np.empty(2 * len(values), dtype=np.int64)[::2]
    strided[:] = values
    for source in (values, strided):
        with pytest.raises(OperationalError) as caught:
            _sqlaero._bind_sql("SELECT %s", (source,), limit=limit)
        error = caught.value
        assert error.code == SQLAeroErrorCode.RESOURCE_LIMIT
        assert error.is_server_error is False
        assert error.__notes__ == [
            f"failed escape input: {type(source).__name__} (value preview omitted)",
            "while binding args[0][1024]; current request was not sent",
        ]


@pytest.mark.parametrize(("dtype", "expected"), [
    ("i8", [-2**63, 2**63 - 1]),
    ("u8", [0, 2**64 - 1]),
    ("f8", [-0.0, 8.5]),
    ("?", [False, True]),
])
def test_native_contiguous_and_strided_vectors_reach_both_writers(
    dtype: str, expected: list[object],
) -> None:
    values = expected * 515
    packed = np.array(values, dtype=dtype)
    strided = np.empty(2 * len(values), dtype=dtype)[::2]
    strided[:] = packed
    sql = _sqlaero._encode_value(values).to_bytes()
    document = json_dumps(values)
    for source in (packed, strided):
        assert _sqlaero._encode_value(source).to_bytes() == sql
        assert json_dumps(source) == document


@pytest.mark.parametrize(("name", "factory", "document", "sql"), [
    ("Categorical", lambda: pd.Categorical([7]), b"[7]", b"(7)"),
    ("IntegerArray", lambda: pd.array([7], dtype="Int64"), b"[7]", b"(7)"),
    ("FloatingArray", lambda: pd.array([0.5], dtype="Float64"), b"[0.5]", b"(0.5e0)"),
    ("BooleanArray", lambda: pd.array([True], dtype="boolean"), b"[true]", b"(1)"),
    ("StringArray", lambda: pd.array(["a"], dtype="string[python]"), b'["a"]', b"('a')"),
    ("ArrowStringArray", lambda: pd.array(["a"], dtype="string[pyarrow]"), b'["a"]', b"('a')"),
    ("ArrowExtensionArray", lambda: pd.array([7], dtype="int64[pyarrow]"), b"[7]", b"(7)"),
    ("DatetimeArray", lambda: pd.array(["2026-01-01"], dtype="datetime64[ns]"),
     b'["2026-01-01T00:00:00"]', b"('2026-01-01 00:00:00')"),
    ("TimedeltaArray", lambda: pd.array([1], dtype="timedelta64[ns]"),
     b'["PT0.000000001S"]', b"('00:00:00')"),
    ("NumpyExtensionArray", lambda: pd.arrays.NumpyExtensionArray(np.array([7])), b"[7]", b"(7)"),
])
def test_pandas_array_catalog_uses_actual_storage(
    name: str, factory: Callable[[], Any], document: bytes, sql: bytes,
) -> None:
    if name.startswith("Arrow"):
        pytest.importorskip("pyarrow")
    source = factory()
    base = pd.Categorical if name == "Categorical" else getattr(pd.arrays, name)
    assert type(source) is base
    assert json_dumps(source[:0]) == b"[]"
    assert json_dumps(source) == document
    assert _sqlaero._encode_value(source).to_bytes() == sql


def test_single_numpy_column_consumes_each_positional_row() -> None:
    frame = pd.DataFrame({"n": np.array([7, -8], dtype="i8")})
    assert json_dumps(frame) == b'[{"n":7},{"n":-8}]'
    assert _sqlaero._encode_native_rows(frame, many=True) == [b"7", b"-8"]
    assert _sqlaero._bind_sql("SELECT %s", frame, many=True) == [b"\x03SELECT 7", b"\x03SELECT -8"]
