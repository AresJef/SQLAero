"""Independent scalar fixtures for approved NumPy type-table boundaries."""

# pyright: reportPrivateUsage=false
from typing import Any
from collections.abc import Callable


import json
import math

import pytest

from sqlaero import _sqlaero, json_dumps
from sqlaero.errors import OperationalError, SQLAeroErrorCode

pytestmark = pytest.mark.optional_provider

np = pytest.importorskip("numpy")

INTEGERS = [
    pytest.param(np.int8, -128, 127, id="024"),
    pytest.param(np.int16, -32768, 32767, id="025"),
    pytest.param(np.int32, -2147483648, 2147483647, id="026"),
    pytest.param(np.int64, -9223372036854775808, 9223372036854775807, id="027"),
    pytest.param(np.longlong, -9223372036854775808, 9223372036854775807, id="028"),
    pytest.param(np.uint8, 0, 255, id="029"),
    pytest.param(np.uint16, 0, 65535, id="030"),
    pytest.param(np.uint32, 0, 4294967295, id="031"),
    pytest.param(np.uint64, 0, 18446744073709551615, id="032"),
    pytest.param(np.ulonglong, 0, 18446744073709551615, id="033"),
]


@pytest.mark.parametrize(("base", "minimum", "maximum"), INTEGERS)
def test_numpy_integer_table_values_boundaries_and_keys(base: type[Any], minimum: int, maximum: int) -> None:
    for number in (7, minimum, maximum):
        source = base(number)
        expected = str(number)
        assert _sqlaero._escape_projection(source) == expected
        assert json_dumps(source) == expected.encode("ascii")
    assert _sqlaero._escape_projection({base(7): "ab"}) == ("'ab'",)
    assert json_dumps({base(7): "ab"}) == b'{"7":"ab"}'
    with pytest.raises(ValueError):
        json_dumps({base(7): "ab", "7": "cd"})


@pytest.mark.parametrize(("base", "minimum", "maximum"), INTEGERS)
def test_numpy_integer_table_source_overflow_is_not_library_validation(base: type[Any], minimum: int, maximum: int, record_property: Callable[[str, object], None]) -> None:
    record_property("verification_boundary", "provider-construction-only")
    record_property("provider_versions", "numpy=" + np.__version__)
    # The two unsigned64 rows explicitly use -2; narrower unsigned rows use -1.
    lower = -2 if minimum == 0 and maximum == 18446744073709551615 else minimum - 1
    for number in (lower, maximum + 1):
        with pytest.raises(OverflowError):
            base(number)


@pytest.mark.parametrize(("base", "minimum", "maximum"), INTEGERS)
def test_numpy_integer_table_true_subclass_uses_base_value(base: type[Any], minimum: int, maximum: int) -> None:
    def forbidden(*args: object, **kwargs: object):
        raise AssertionError("real NumPy integer must retain its actual base value")
    Child = type("StoredInteger", (base,), dict(__int__=forbidden, __index__=forbidden,
                                               __str__=forbidden, item=forbidden))
    source = Child(7)
    assert type(source) is Child
    assert _sqlaero._escape_projection(source) == "7"
    assert json_dumps(source) == b"7"


@pytest.mark.parametrize(("number", "sql", "document"), [(True, "1", b"true"), (False, "0", b"false")])
def test_numpy_boolean_table_values_and_key_role(number: int | float, sql: Any, document: bytes) -> None:
    source = np.bool_(number)
    assert _sqlaero._escape_projection(source) == sql
    assert json_dumps(source) == document
    assert _sqlaero._escape_projection({source: "ab"}) == ("'ab'",)
    with pytest.raises(TypeError):
        json_dumps({source: "ab"})


def test_numpy_boolean_table_conditional_subclass_source(record_property: Callable[[str, object], None]) -> None:
    try:
        Child = type("StoredBoolean", (np.bool_,), {})
    except TypeError as error:
        if "bool" not in str(error) or "acceptable base type" not in str(error):
            raise
        record_property("verification_boundary", "provider-construction-only")
        record_property("provider_versions", "numpy=" + np.__version__)
        record_property("conditional_subclass_unavailable", str(error))
        return
    source = Child(True)
    if type(source) is not Child:
        record_property("verification_boundary", "provider-construction-only")
        record_property("conditional_subclass_unavailable", "provider constructor did not return a real subclass instance")
        return
    assert _sqlaero._escape_projection(source) == "1"
    assert json_dumps(source) == b"true"


@pytest.mark.parametrize("base", [np.float16, np.float32, np.float64], ids=["034","035","036"])
@pytest.mark.parametrize("number", [2.5, 0.1, -0.0])
def test_numpy_float_table_preserves_the_promoted_value_and_category(base: type[Any], number: int | float) -> None:
    source = base(number)
    # NumPy's public scalar conversion independently provides the exact promoted value.
    expected = float(source)
    sql = _sqlaero._escape_projection(source)
    assert isinstance(sql, str)
    assert "e" in sql.lower() and float(sql).hex() == expected.hex()
    actual = json.loads(json_dumps(source))
    assert type(actual) is float and actual.hex() == expected.hex()
    assert _sqlaero._escape_projection({base(1): 7}) == ("7",)
    with pytest.raises(TypeError):
        json_dumps({base(1): 7})


@pytest.mark.parametrize("base", [np.float16, np.float32, np.float64], ids=["034","035","036"])
@pytest.mark.parametrize("number", [math.nan, math.inf, -math.inf])
def test_numpy_float_table_nonfinite_policy_does_not_change_sql(base: type[Any], number: int | float) -> None:
    source = base(number)
    assert _sqlaero._escape_projection(source) == "NULL"
    assert json_dumps(source) == b"null"
    with pytest.raises(ValueError):
        json_dumps(source, allow_nan=False)
    assert _sqlaero._escape_projection(source) == "NULL"


@pytest.mark.parametrize(("unsigned", "floating", "bits", "expected_hex"), [
    ("u2","f2",0x7bff,"0x1.ffcp+15"),
    ("u2","f2",0x0400,"0x1p-14"),
    ("u2","f2",0x0001,"0x1p-24"),
    ("u2","f2",0x3c01,"0x1.004p0"),
    ("u4","f4",0x7f7fffff,"0x1.fffffep+127"),
    ("u4","f4",0x00800000,"0x1p-126"),
    ("u4","f4",0x00000001,"0x1p-149"),
    ("u4","f4",0x3f800001,"0x1.000002p0"),
], ids=["034-08","034-09","034-10","034-11","035-08","035-09","035-10","035-11"])
def test_numpy_float_table_fixed_bits_do_not_flush_or_use_a_short_source_string(unsigned: str, floating: str, bits: int, expected_hex: str) -> None:
    source = np.array([bits], dtype=unsigned).view(floating)[0]
    expected = float.fromhex(expected_hex)
    sql = _sqlaero._escape_projection(source)
    assert isinstance(sql, str) and float(sql).hex() == expected.hex()
    actual = json.loads(json_dumps(source))
    assert type(actual) is float and actual.hex() == expected.hex()
    assert math.copysign(1, actual) == math.copysign(1, expected)


@pytest.mark.parametrize(("text", "sql", "document"), [
    ("ab", "'ab'", b'"ab"'), ("", "''", b'""'), ("a\0b", "'a\\0b'", b'"a\\u0000b"'),
], ids=["037-01","037-02","037-03"])
def test_numpy_text_table_keeps_the_complete_real_unicode(text: str, sql: Any, document: bytes) -> None:
    source = np.str_(text)
    assert _sqlaero._escape_projection(source) == sql
    assert json_dumps(source) == document


def test_numpy_text_table_rejects_real_surrogate_codepoints() -> None:
    for text in ("\ud800", "\ud83d\ude00"):
        source = np.str_(text)
        for convert in (_sqlaero._escape_projection, json_dumps):
            with pytest.raises(UnicodeEncodeError):
                convert(source)


@pytest.mark.parametrize(("value", "expected"), [
    (b"ab", "CAST(X'6162' AS BINARY)"), (b"", "CAST(X'' AS BINARY)"),
    (b"a\0b\0", "CAST(X'61006200' AS BINARY)"),
], ids=["038-01","038-02","038-03"])
def test_numpy_binary_table_uses_actual_source_length_without_guessing_json(value: Any, expected: Any) -> None:
    source = np.bytes_(value)
    assert _sqlaero._escape_projection(source) == expected
    with pytest.raises(TypeError):
        json_dumps(source)


@pytest.mark.parametrize(("base", "value", "sql", "document"), [
    (np.str_, "ab", "'ab'", b'"ab"'), (np.bytes_, b"ab", "CAST(X'6162' AS BINARY)", None),
], ids=["037-05","038-04"])
def test_numpy_text_binary_table_real_subclasses_ignore_replacements(base: type[Any], value: Any, sql: Any, document: bytes | None) -> None:
    def forbidden(*args: object, **kwargs: object):
        raise AssertionError("use actual text/binary base storage")
    Child = type("StoredText", (base,), dict(__str__=forbidden, __bytes__=forbidden))
    source = Child(value)
    assert _sqlaero._escape_projection(source) == sql
    if document is None:
        with pytest.raises(TypeError):
            json_dumps(source)
    else:
        assert json_dumps(source) == document


@pytest.mark.parametrize(("source", "sql", "document"), [
    pytest.param(np.datetime64("2026-11-12","D"), "'2026-11-12 00:00:00'", b'"2026-11-12T00:00:00"', id="039-04"),
    pytest.param(np.datetime64("2026-11-12T08","h"), "'2026-11-12 08:00:00'", b'"2026-11-12T08:00:00"', id="039-05"),
    pytest.param(np.datetime64("2026-11-12T08:09","m"), "'2026-11-12 08:09:00'", b'"2026-11-12T08:09:00"', id="039-06"),
    pytest.param(np.datetime64("2026-11-12T08:09:10","s"), "'2026-11-12 08:09:10'", b'"2026-11-12T08:09:10"', id="039-07"),
    pytest.param(np.datetime64("2026-11-12T08:09:10.123456000","ns"), "'2026-11-12 08:09:10.123456'", b'"2026-11-12T08:09:10.123456"', id="039-10"),
    pytest.param(np.array(1,dtype="datetime64[2D]")[()], "'1970-01-03 00:00:00'", b'"1970-01-03T00:00:00"', id="039-13"),
    pytest.param(np.datetime64("NaT","ns"), "NULL", b"null", id="039-17"),
    pytest.param(np.datetime64("2026-11-12T08:09:10.000000009","ns"), "'2026-11-12 08:09:10'", b'"2026-11-12T08:09:10.000000009"', id="039-20"),
    pytest.param(np.datetime64("2026-11-12T08:09:10.123456900","ns"), "'2026-11-12 08:09:10.123456'", b'"2026-11-12T08:09:10.123456900"', id="039-21"),
    pytest.param(np.timedelta64(90,"s"), "'00:01:30'", b'"PT90S"', id="040-01"),
    pytest.param(np.timedelta64(1,"us"), "'00:00:00.000001'", b'"PT0.000001S"', id="040-03"),
    pytest.param(np.array(3,dtype="timedelta64[2D]")[()], "'144:00:00'", b'"P6D"', id="040-08"),
    pytest.param(np.timedelta64(14,"M"), "'10226:47:24'", b'"P14M"', id="040-11"),
    pytest.param(np.timedelta64(0,"s"), "'00:00:00'", b'"P0D"', id="040-13"),
    pytest.param(np.timedelta64(0,"Y"), "'00:00:00'", b'"P0Y"', id="040-15"),
    pytest.param(np.timedelta64("NaT","ns"), "NULL", b"null", id="040-16"),
    pytest.param(np.timedelta64(999,"ns"), "'00:00:00'", b'"PT0.000000999S"', id="040-18"),
    pytest.param(np.timedelta64(-999,"ns"), "'00:00:00'", b'"-PT0.000000999S"', id="040-19"),
    pytest.param(np.timedelta64(1000,"ns"), "'00:00:00.000001'", b'"PT0.000001S"', id="040-20"),
    pytest.param(np.timedelta64(-1001,"ns"), "'-00:00:00.000001'", b'"-PT0.000001001S"', id="040-21"),
],)
def test_numpy_temporal_table_remaining_exact_policy_pairs(source: Any, sql: Any, document: bytes) -> None:
    assert _sqlaero._escape_projection(source) == sql
    assert json_dumps(source) == document


@pytest.mark.parametrize(("base", "value", "sql", "document"), [
    (np.datetime64, np.datetime64("2026-11-12T08:09:10.123456789","ns"),
     "'2026-11-12 08:09:10.123456'", b'"2026-11-12T08:09:10.123456789"'),
    (np.timedelta64, np.timedelta64(-1,"ns"), "'00:00:00'", b'"-PT0.000000001S"'),
], ids=["039-23","040-22"])
def test_numpy_temporal_table_conditional_subclass_source(base: type[Any], value: Any, sql: Any, document: bytes, record_property: Callable[[str, object], None]) -> None:
    def forbidden(*args: object, **kwargs: object):
        raise AssertionError("a real temporal subclass cannot replace its value")
    Child = type("StoredTemporal", (base,), dict(__str__=forbidden, item=forbidden))
    source = Child(value)
    if type(source) is not Child:
        record_property("verification_boundary", "provider-construction-only")
        record_property("provider_versions", "numpy=" + np.__version__)
        record_property("conditional_subclass_unavailable", "provider constructor returns the canonical base scalar")
        return
    assert _sqlaero._escape_projection(source) == sql
    assert json_dumps(source) == document


@pytest.mark.parametrize("base", [np.datetime64, np.timedelta64], ids=["039-17","040-16"])
def test_numpy_temporal_table_real_nat_is_valid_in_strict_json(base: type[Any]) -> None:
    source = base("NaT", "ns")
    assert _sqlaero._escape_projection(source) == "NULL"
    assert json_dumps(source, allow_nan=False) == b"null"


@pytest.mark.parametrize("dtype", [
    "i1", "i2", "i4", "i8", "u1", "u2", "u4", "u8", "f2", "f4", "f8", "?",
])
@pytest.mark.parametrize("layout", ["native", "strided", "swapped", "unaligned"])
def test_numeric_tables_preserve_each_logical_word(dtype: str, layout: str) -> None:
    values = [[0, 1], [1, 0]]
    if dtype.startswith("f"):
        values = [[-0.0, 0.5], [-1.25, 2.0]]
    elif dtype != "?":
        limits = np.iinfo(dtype)
        values = [[limits.min, 1], [limits.max, 0]]
    # Cross both the minimum copied-run length and the 1024-word boundary.
    values = values * 257
    source = np.array(values, dtype=dtype)
    if layout == "strided":
        source = np.repeat(source[::-1], 2, axis=1)[::-1, ::2]
    elif layout == "swapped":
        source = source.astype(source.dtype.newbyteorder("S"))
    elif layout == "unaligned":
        source = np.ndarray(source.shape, dtype=dtype, buffer=bytearray(source.nbytes + 1), offset=1)
        source[:] = values
    expected = [[False, True], [True, False]] * 257 if dtype == "?" else values
    assert json_dumps(source) == json.dumps(expected, separators=(",", ":")).encode()
    if dtype.startswith("f"):
        rows = [(b"-0.0e0", b"0.5e0"), (b"-1.25e0", b"2.0e0")]
    elif dtype == "?":
        rows = [(b"0", b"1"), (b"1", b"0")]
    else:
        rows = [(str(values[0][0]).encode(), b"1"), (str(values[1][0]).encode(), b"0")]
    sql = [b"(" + left + b"," + right + b")" for left, right in rows]
    assert _sqlaero._encode_value(source).to_bytes() == b"(" + b",".join(sql * 257) + b")"
    assert _sqlaero._encode_native_rows(source, many=True) == [left + right for left, right in rows] * 257


@pytest.mark.parametrize("dtype", ["f2", "f4", "f8"])
def test_nonfinite_table_keeps_target_policy(dtype: str) -> None:
    source = np.array([[0.5, math.nan], [math.inf, -math.inf]] * 32, dtype=dtype)
    assert json_dumps(source) == b"[" + b",".join([b"[0.5,null],[null,null]"] * 32) + b"]"
    with pytest.raises(ValueError):
        json_dumps(source, allow_nan=False)
    assert _sqlaero._encode_value(source).to_bytes() == b"(" + b",".join([b"(0.5e0,NULL),(NULL,NULL)"] * 32) + b")"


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
    pair = {"i8": b"-9223372036854775808,9223372036854775807",
            "u8": b"0,18446744073709551615", "f8": b"-0.0e0,8.5e0", "?": b"0,1"}[dtype]
    sql = b"(" + b",".join([pair] * 515) + b")"
    document = json.dumps(values, separators=(",", ":")).encode()
    for source in (packed, strided):
        assert _sqlaero._encode_value(source).to_bytes() == sql
        assert json_dumps(source) == document
