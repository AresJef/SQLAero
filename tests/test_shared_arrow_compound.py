"""Native Arrow cells expose structure once; targets choose row/JSON layout."""

# pyright: reportPrivateUsage=false
from typing import Any


import json
import struct
import pytest
from sqlaero import _sqlaero, json_dumps
from tests._support.mysql_env import live, requires_mysql

pytestmark = pytest.mark.optional_provider

pa = pytest.importorskip("pyarrow")


def test_native_dictionary_encoded_reuse_is_local_to_one_operation() -> None:
    payload = bytearray(b"a")
    labels = pa.Array.from_buffers(pa.string(), 1, [None, pa.py_buffer(struct.pack("=ii", 0, 1)), pa.py_buffer(payload)])
    source = pa.DictionaryArray.from_arrays(pa.array([0] * 40, type=pa.int8()), labels)
    assert _sqlaero._bind_sql("SELECT %s", source, many=True) == [b"\x03SELECT 'a'"] * 40
    assert json_dumps(source) == b"[" + b",".join([b'"a"'] * 40) + b"]"
    # The external owner is changed only between calls, as permitted. Retaining
    # an old formatted label across calls would now produce the wrong answer.
    payload[0] = ord("z")
    assert _sqlaero._bind_sql("SELECT %s", source, many=True) == [b"\x03SELECT 'z'"] * 40
    assert json_dumps(source) == b"[" + b",".join([b'"z"'] * 40) + b"]"


@requires_mysql
@pytest.mark.parametrize("label", ["84", "97"])
def test_dictionary_reuse_rechecks_actual_sql_mode_between_requests(label: str) -> None:
    text = "a'\\b"
    source = pa.DictionaryArray.from_arrays(pa.array([0] * 40, type=pa.int8()), pa.array([text]))
    with live(label) as connection:
        with connection.cursor() as current:
            current.execute("SET SESSION sql_mode=''")
            current.execute(
                "SET @stj_dictionary_value=%s; SET SESSION sql_mode="
                "IF(@@SESSION.sql_mode LIKE '%%NO_BACKSLASH_ESCAPES%%', '', 'NO_BACKSLASH_ESCAPES')",
                source,
                many=True,
            )
            current.execute("SELECT @stj_dictionary_value")
            assert current.fetchone() == (text,)


@pytest.mark.parametrize("dtype", [pa.list_(pa.int64()), pa.large_list(pa.int64()), pa.list_(pa.int64(), 2)])
@pytest.mark.parametrize("chunked", [False, True])
def test_list_cells_preserve_structure_and_parent_null(dtype: Any, chunked: bool) -> None:
    value = pa.array([[7, None], None, [8, 9]], type=dtype)
    if chunked:
        value = pa.chunked_array([value.slice(0, 1), value.slice(1, 0), value.slice(1)])
    assert json.loads(json_dumps(value)) == [[7, None], None, [8, 9]]
    assert _sqlaero._escape_projection(value) == ("(7,NULL)", "NULL", "(8,9)")
    assert _sqlaero._escape_projection(value, many=True) == [("7", "NULL"), "NULL", ("8", "9")]


def test_nested_list_shape_does_not_become_another_root_batch() -> None:
    value = pa.array([[[7, 8], [9]], [[]]], type=pa.list_(pa.list_(pa.int64())))
    assert json_dumps(value) == b"[[[7,8],[9]],[[]]]"
    assert _sqlaero._escape_projection(value, many=True) == [("(7,8)", "(9)"), ("()",)]


def test_each_dictionary_chunk_uses_its_own_nested_labels() -> None:
    def dictionary(labels: list[object], keys: list[int | None]):
        return pa.DictionaryArray.from_arrays(pa.array(keys, type=pa.int8()), pa.array(labels, type=pa.list_(pa.int64())))
    value = pa.chunked_array([dictionary([[7], [8, 9]], [1, None, 0]), dictionary([[10], []], [0, 1])])
    assert json_dumps(value) == b"[[8,9],null,[7],[10],[]]"
    assert _sqlaero._escape_projection(value, many=True) == [("8", "9"), "NULL", ("7",), ("10",), ()]


def test_struct_series_is_one_dimensional_rows_only_when_many_true() -> None:
    value = pa.array([{"id": 7, "name": "ab"}, {"id": 8, "name": "cd"}], type=pa.struct([("id", pa.int64()), ("name", pa.string())]))
    assert _sqlaero._escape_projection(value) == ("(7,'ab')", "(8,'cd')")
    assert _sqlaero._escape_projection(value, many=True) == [("7", "'ab'"), ("8", "'cd'")]


@pytest.mark.parametrize("kind", ["list", "struct"])
def test_missing_compound_parent_never_reads_invalid_utf8_payload(kind: str) -> None:
    child = pa.Array.from_buffers(pa.string(), 1, [None, pa.py_buffer(struct.pack("=ii", 0, 1)), pa.py_buffer(b"\xff")])
    value = pa.ListArray.from_arrays(pa.array([0, 1], type=pa.int32()), child, mask=pa.array([True])) if kind == "list" else pa.StructArray.from_arrays([child], names=["ignored"], mask=pa.array([True]))
    assert json_dumps(value) == b"[null]"
    assert _sqlaero._escape_projection(value, many=True) == ["NULL"]
    assert _sqlaero._bind_sql("SELECT %s", value, many=True) == [b"\x03SELECT NULL"]


def test_null_parent_does_not_make_an_unsupported_binary_schema_supported() -> None:
    value = pa.array([None], type=pa.struct([("data", pa.binary())]))
    with pytest.raises(TypeError, match="binary"):
        json_dumps(value)


def test_zero_field_records_are_objects_not_nulls() -> None:
    value = pa.array([{}, None, {}], type=pa.struct([]))
    assert json_dumps(value) == b"[{},null,{}]"
    assert _sqlaero._escape_projection(value, many=True) == [(), "NULL", ()]


@pytest.mark.parametrize("container", ["list", "large", "fixed"])
@pytest.mark.parametrize("element", ["integer", "text", "view"])
@pytest.mark.parametrize("chunked", [False, True])
def test_prepared_list_scalar_children_keep_slices_nulls_and_target_output(
    container: str, element: str, chunked: bool,
) -> None:
    if element == "integer":
        dtype = pa.int64()
        rows = [[7, None], None, [-8, 9]]
        expected_json = b"[[7,null],null,[-8,9]]"
        fragments = ("(7,NULL)", "NULL", "(-8,9)")
        batch = [("7", "NULL"), "NULL", ("-8", "9")]
    else:
        dtype = pa.string_view() if element == "view" else pa.string()
        rows = [["ab", None], None, ["c'd", "\u4e2d"]]
        expected_json = "[[\"ab\",null],null,[\"c'd\",\"\u4e2d\"]]".encode("utf-8")
        fragments = ("('ab',NULL)", "NULL", "('c\\'d','\u4e2d')")
        batch = [("'ab'", "NULL"), "NULL", ("'c\\'d'", "'\u4e2d'")]
    list_type = pa.large_list(dtype) if container == "large" else pa.list_(dtype, 2) if container == "fixed" else pa.list_(dtype)
    source = pa.array([rows[0], *rows], type=list_type).slice(1)
    if chunked:
        source = pa.chunked_array([source.slice(0, 1), source.slice(1, 0), source.slice(1)])
    assert json_dumps(source) == expected_json
    assert _sqlaero._escape_projection(source) == fragments
    assert _sqlaero._escape_projection(source, many=True) == batch


@pytest.mark.parametrize("compound", [False, True])
def test_prepared_list_dictionary_children_keep_resolution_and_field_names(compound: bool) -> None:
    labels = pa.array([{"x": 7}, {"x": 8}]) if compound else pa.array([7, 8], type=pa.int64())
    children = pa.DictionaryArray.from_arrays(pa.array([0, None, 1, 0], type=pa.int8()), labels)
    source = pa.ListArray.from_arrays(pa.array([0, 2, 4], type=pa.int32()), children)
    if compound:
        assert json_dumps(source) == b'[[{"x":7},null],[{"x":8},{"x":7}]]'
        assert _sqlaero._escape_projection(source) == ("((7),NULL)", "((8),(7))")
        assert _sqlaero._escape_projection(source, many=True) == [("(7)", "NULL"), ("(8)", "(7)")]
    else:
        assert json_dumps(source) == b"[[7,null],[8,7]]"
        assert _sqlaero._escape_projection(source) == ("(7,NULL)", "(8,7)")
        assert _sqlaero._escape_projection(source, many=True) == [("7", "NULL"), ("8", "7")]


@pytest.mark.parametrize("nullable", [False, True])
def test_selected_arrow_int64_chunk_preserves_offsets_and_null_bits(nullable: bool) -> None:
    expected = [-(2**63), None if nullable else -7, 0, 2**63 - 1] * 80
    # Both the child buffer and the selected parent row begin at nonzero offsets.
    child = pa.array([99, 11, 22, 33, *expected, 44], type=pa.int64()).slice(1)
    width = len(expected)
    offsets = pa.array([0, 3, 3 + width, 4 + width], type=pa.int32())
    source = pa.ListArray.from_arrays(offsets, child).slice(1, 1)

    assert json_dumps(source) == json.dumps([expected], separators=(",", ":")).encode()
    sql_values = ",".join("NULL" if value is None else str(value) for value in expected)
    assert _sqlaero._bind_sql("SELECT %s", source) == [f"\x03SELECT ({sql_values})".encode()]
    assert _sqlaero._escape_projection(source, many=True) == [
        tuple("NULL" if value is None else str(value) for value in expected),
    ]


@pytest.mark.parametrize("offset", [3, 4099])
def test_visible_invalid_utf8_keeps_the_original_byte_offset(offset: int) -> None:
    payload = b"a" * offset + b"\xff"
    child = pa.Array.from_buffers(
        pa.string(), 1,
        [None, pa.py_buffer(struct.pack("=ii", 0, len(payload))), pa.py_buffer(payload)],
    )
    source = pa.StructArray.from_arrays([child], names=["visible"])
    for convert in (_sqlaero._escape_projection, json_dumps):
        with pytest.raises(ValueError, match=rf"byte {offset}\b") as caught:
            convert(source)
        assert type(caught.value) is ValueError


def test_nested_arrow_schema_is_classified_by_the_target() -> None:
    dtype = pa.int64()
    for _ in range(64):
        dtype = pa.list_(dtype)
    source = pa.array([], type=dtype)
    with pytest.raises(_sqlaero.DataError) as sql:
        _sqlaero._escape_projection(source)
    assert sql.value.code == 65543
    with pytest.raises(ValueError) as local:
        json_dumps(source)
    assert type(local.value) is ValueError
