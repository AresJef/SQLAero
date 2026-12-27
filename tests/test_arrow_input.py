"""Arrow input values and shapes through the production native binding path."""

# pyright: reportPrivateUsage=false

from __future__ import annotations

from collections.abc import Callable
from concurrent.futures import ThreadPoolExecutor
import ctypes
from decimal import Decimal
from datetime import datetime, timedelta, tzinfo
from functools import partial
import gc
import math
import struct
import sys
from types import FrameType, ModuleType
from typing import Any, cast
import weakref

import pytest

from tests._native_signal import NativeAlarm, native_call_offsets

from sqlaero import _sqlaero, json_dumps
from tests._support.mysql_env import live, requires_mysql
from tests._support.provider_probes import (
    check_optional_provider_reload, check_optional_provider_unready, check_provider_descriptor,
    check_provider_import_pause, check_provider_public_table, check_provider_rebinding,
)
from tests._support.providers import target_command_counts
from tests._support.routines import Routines, routines as routines
from tests._support.subprocess_runner import check_provider_script

pytestmark = pytest.mark.optional_provider

pa = pytest.importorskip("pyarrow")


@requires_mysql
def test_callproc_arrow_null_is_a_regular_in_value(routines: Routines) -> None:
    args = pa.table({'value': pa.array([None], type=pa.int64())})
    with live(routines.label) as connection, connection.cursor(prepared=True) as cursor:
        cursor.callproc(routines.names['echo'], args)
        assert cursor.fetchall() == ((None,),)


@requires_mysql
def test_callproc_rejects_arrow_multirow_input_before_prepare_or_call(routines: Routines) -> None:
    args = pa.table({'value': pa.array([1, 2], type=pa.int64())})
    with live(routines.label) as connection, connection.cursor(prepared=True) as cursor:
        cursor.execute('SELECT 91 AS untouched')
        before = target_command_counts(connection)
        with pytest.raises(ValueError, match='callproc accepts one parameter row; a multirow source'):
            cursor.callproc(routines.names['null'], args)
        assert target_command_counts(connection) == before
        assert cursor.fetchone() == (91,)


@pytest.mark.parametrize("state", ["none", "placeholder", "initializing"])
def test_arrow_warm_catalog_ignores_unready_entries(state: str) -> None:
    check_optional_provider_unready("pyarrow", state, warm=True)


@pytest.mark.parametrize("change", ["reload", "reimport"])
def test_arrow_catalog_follows_module_and_export(change: str) -> None:
    check_optional_provider_reload("pyarrow", change)


def test_arrow_probe_while_real_import_is_paused() -> None:
    check_provider_import_pause("pyarrow")


def test_provider_changes_during_active_reads() -> None:
    check_provider_script("""
        from concurrent.futures import ThreadPoolExecutor
        import importlib
        import sys
        from threading import Barrier
        import pyarrow as pa
        from sqlaero import json_dumps

        value = pa.table({"n": [1]})
        expected = b'[{"n":1}]'
        assert json_dumps(value) == expected
        spec = pa.lib.__spec__
        original = pa.Table
        barrier = Barrier(4, timeout=10)

        def read():
            barrier.wait()
            for _ in range(512):
                try:
                    encoded = json_dumps(value)
                except TypeError as error:
                    assert "unsupported JSON input" in str(error)
                else:
                    assert encoded == expected

        def mutate():
            barrier.wait()
            for _ in range(32):
                del pa.Table
                pa.Table = original
                spec._initializing = True
                spec._initializing = False
                sys.modules["pyarrow"] = None
                sys.modules["pyarrow"] = pa
            assert importlib.reload(pa) is pa

        with ThreadPoolExecutor(max_workers=4) as workers:
            futures = [workers.submit(read) for _ in range(3)]
            workers.submit(mutate).result()
            for future in futures:
                future.result()
        assert json_dumps(value) == expected
    """)


@pytest.mark.parametrize("storage", ["inherited", "mixed", "property", "property_dict"])
def test_provider_spec_descriptor_precedence(storage: str) -> None:
    check_provider_descriptor("pyarrow.lib", storage, """
        import pyarrow as pa
        value, expected, export = pa.table({"n": [7]}), b'[{"n":7}]', "Table"
    """)


@pytest.mark.parametrize("warm", [False, True])
def test_provider_public_table_and_package_must_agree(warm: bool) -> None:
    pytest.importorskip("pandas")
    check_provider_public_table(warm, """
        import pyarrow as pa
        from sqlaero import json_dumps

        values = [(np.int8(7), b"7"), (pd.Series([7]), b"[7]"), (pa.array([7]), b"[7]")]
        packages = [
            ("pyarrow.lib", pa, "lib", values[2][0]),
            ("pandas.arrays", pd, "arrays", values[1][0]),
        ]
    """)


def test_provider_rebinding_during_spec_evaluation_rejects_stale_catalog() -> None:
    check_provider_rebinding("pyarrow.lib", """
        import pyarrow as pa
        value, expected = pa.array([7]), b"[7]"
    """)


@pytest.mark.parametrize("export", ["ChunkedArray", "RecordBatch", "Table", "lib"])
def test_arrow_catalog_refreshes_with_stable_array_export(export: str) -> None:
    check_provider_script("""
        import sys
        from types import ModuleType
        import pyarrow as pa
        from sqlaero import _sqlaero, json_dumps

        export = sys.argv[1]
        base, original = pa.Array, vars(pa)[export]
        value, document, literal = {
            "ChunkedArray": (pa.chunked_array([[7]]), b"[7]", b"(7)"),
            "RecordBatch": (pa.record_batch({"k": [7]}), b'[{"k":7}]', b"((7))"),
            "Table": (pa.table({"k": [7]}), b'[{"k":7}]', b"((7))"),
            "lib": (pa.array([7]), b"[7]", b"(7)"),
        }[export]

        def assert_accepted():
            assert json_dumps(value) == document
            assert _sqlaero._encode_value(value).to_bytes() == literal

        def assert_rejected():
            try:
                json_dumps(value)
            except TypeError as error:
                assert "unsupported JSON input" in str(error)
            else:
                raise AssertionError("an obsolete Arrow export remained admissible")

        replacement = ModuleType("pyarrow.lib") if export == "lib" else type(export, (), {})
        setattr(pa, export, replacement)
        assert_rejected()
        setattr(pa, export, original)
        assert pa.Array is base
        assert_accepted()
        setattr(pa, export, replacement)
        assert_rejected()
        setattr(pa, export, original)
        assert_accepted()
    """, export)


def test_arrow_entry_types_follow_the_loaded_module_identity(monkeypatch: pytest.MonkeyPatch) -> None:
    array = pa.array([7])
    assert json_dumps(array) == b"[7]"

    # A missing binding makes the directory unavailable without invoking
    # the module attribute protocol, even when the Array anchor is intact.
    def unexpected_attribute(name: str) -> None:
        raise AssertionError(f"unexpected Arrow attribute lookup: {name}")

    for missing in (("Array", "ChunkedArray", "RecordBatch", "Table"), ("ChunkedArray",)):
        with monkeypatch.context() as context:
            for name in missing:
                context.delattr(pa, name)
            context.setattr(pa, "__getattr__", unexpected_attribute, raising=False)
            with pytest.raises(TypeError, match="unsupported JSON input"):
                json_dumps(object())

    replacement = ModuleType("pyarrow")
    for name in ("Array", "ChunkedArray", "RecordBatch", "Table"):
        setattr(replacement, name, type(name, (), {}))
    setattr(replacement, "lib", ModuleType("pyarrow.lib"))
    with monkeypatch.context() as context:
        context.setitem(sys.modules, "pyarrow", replacement)
        assert json_dumps([7]) == b"[7]"
        with pytest.raises(TypeError):
            json_dumps(array)

    with monkeypatch.context() as context:
        context.setitem(sys.modules, "pyarrow", None)
        assert json_dumps([7]) == b"[7]"
        with pytest.raises(TypeError):
            json_dumps(array)
        context.delitem(sys.modules, "pyarrow")
        assert json_dumps([7]) == b"[7]"
        assert "pyarrow" not in sys.modules

    assert json_dumps(array) == b"[7]"


@pytest.mark.parametrize("kind", ["text", "binary"])
def test_arrow_medium_leaves_check_signals_during_one_native_chunk(kind: str) -> None:
    # Fewer values than the MySQL node checkpoint, but many byte windows.
    payload = b"\0" * (64 * 1024)
    array = pa.array([payload if kind == "binary" else payload.decode()] * 512,
                     type=pa.binary() if kind == "binary" else pa.string())
    original = RuntimeError("signal during medium Arrow leaves")

    args = [1, array]
    idle_refs = sys.getrefcount(array)
    bind_sql = partial(_sqlaero._bind_sql, limit=128 * 1024 * 1024)

    def bind() -> list[bytes]:
        return bind_sql("SELECT %s,%s", args)

    offsets = native_call_offsets(bind.__code__)

    def interrupt(number: int, frame: FrameType | None) -> None:
        if frame is None or frame.f_code is not bind.__code__ or frame.f_lasti not in offsets:
            return
        # The list item and Arrow name source already own references during
        # export. Prepared.owner adds the third only after import and validation.
        if sys.getrefcount(array) != idle_refs + 3:
            return
        alarm.cancel()
        raise original

    alarm = NativeAlarm(interrupt)
    try:
        alarm.start(0.001, 0.001, wait_ready=True)
        with pytest.raises(RuntimeError) as caught:
            bind()
        assert caught.value is original
        assert "args[1][" in "\n".join(getattr(original, "__notes__", ()))
    finally:
        alarm.close()


@pytest.mark.parametrize("kind", ["record-batch", "table"])
@pytest.mark.parametrize("location", ["schema", "field"])
@pytest.mark.parametrize("metadata", [
    {b"info": b"\xff"}, {b"\xff": b"opaque"},
    {b"info": b"before\0after\xff"}, {b"info": b""},
])
def test_opaque_arrow_metadata_does_not_change_sql_values(
    kind: str, location: str, metadata: dict[bytes, bytes],
) -> None:
    field = pa.field("value", pa.int64(), metadata=metadata if location == "field" else None)
    schema = pa.schema([field], metadata=metadata if location == "schema" else None)
    factory = pa.RecordBatch.from_arrays if kind == "record-batch" else pa.Table.from_arrays
    value = factory([pa.array([1, 2])], schema=schema)
    value.validate(full=True)
    assert _sqlaero._bind_sql("SELECT %s", value) == [b"\x03SELECT 1", b"\x03SELECT 2"]


@pytest.mark.parametrize("kind", ["array", "chunked"])
def test_nested_arrow_field_metadata_is_binary_and_not_sql_content(kind: str) -> None:
    dtype = pa.struct([pa.field("value", pa.int64(), metadata={b"opaque": b"\0\xff"})])
    chunk = pa.array([{"value": 1}, {"value": 2}], type=dtype)
    value = chunk if kind == "array" else pa.chunked_array([chunk.slice(0, 1), chunk.slice(1)])
    value.validate(full=True)
    assert _sqlaero._encode_value(value).to_bytes() == b"((1),(2))"


@pytest.mark.parametrize("native_levels", [62, 63])
def test_mixed_python_and_arrow_nesting_shares_one_logical_limit(native_levels: int) -> None:
    data: Any = 7
    dtype = pa.int64()
    for _ in range(native_levels):
        data = [data]
        dtype = pa.list_(dtype)
    value = [pa.array([data], type=dtype)]
    if native_levels == 62:
        assert _sqlaero._encode_value(value).to_bytes() == b"(" * 64 + b"7" + b")" * 64
    else:
        with pytest.raises(_sqlaero.DataError) as caught:
            _sqlaero._encode_value(value)
        assert caught.value.code == 65543


@pytest.mark.parametrize("native_levels", [61, 62])
def test_normalized_alias_python_and_arrow_share_the_exact_depth_boundary(native_levels: int) -> None:
    class Normalized(list[object]):
        pass

    data: Any = 7
    dtype = pa.int64()
    for _ in range(native_levels):
        data = [data]
        dtype = pa.list_(dtype)
    source = Normalized([[pa.array([data], type=dtype)]])
    # One normalized container + one canonical List + one Arrow vector,
    # followed by native_levels List values; the normalized alias adds zero.
    logical_levels = 3 + native_levels
    if logical_levels == 64:
        assert _sqlaero._encode_value(source).to_bytes() == b"(" * 64 + b"7" + b")" * 64
    else:
        with pytest.raises(_sqlaero.DataError) as caught:
            _sqlaero._encode_value(source)
        assert caught.value.code == 65543
        # The failing 65th entry has 64 single-element ancestors. The source
        # path contains those real indexes, never an index for an alias owner.
        expected_path = "args" + "[0]" * 64
        assert f"{expected_path} exceeds 64 active container levels" in str(caught.value)


@pytest.mark.parametrize(("outer_depth", "rows"), [(62, [7, 8]), (63, []), (63, [7, 8])])
def test_arrow_table_rows_share_depth_and_report_the_actual_first_row(
    outer_depth: int, rows: list[int],
) -> None:
    value: object = pa.table({"number": pa.array(rows, type=pa.int64())})
    for _ in range(outer_depth):
        value = [value]
    if outer_depth == 63 and rows:
        with pytest.raises(_sqlaero.DataError) as caught:
            _sqlaero._encode_value(value)
        assert caught.value.code == 65543
        expected_path = "args" + "[0]" * 64
        assert f"{expected_path} exceeds 64 active container levels" in str(caught.value)
    else:
        result = b"((7),(8))" if rows else b"()"
        expected = b"(" * outer_depth + result + b")" * outer_depth
        assert _sqlaero._encode_value(value).to_bytes() == expected


@pytest.mark.parametrize(
    ("value", "expected"),
    [
        pytest.param(pa.array([1, None, -3], type=pa.int64()), b"(1,NULL,-3)", id="int64-null"),
        pytest.param(pa.array([0, 2**64 - 1], type=pa.uint64()), b"(0,18446744073709551615)", id="uint64-full"),
        pytest.param(pa.array([True, None, False]), b"(1,NULL,0)", id="bit-packed-bool"),
        pytest.param(pa.array([None, None], type=pa.null()), b"(NULL,NULL)", id="null"),
        pytest.param(pa.array(["a", None, "中"]), "('a',NULL,'中')".encode(), id="utf8"),
        pytest.param(pa.array([], type=pa.int32()), b"()", id="empty-value-fragment"),
    ],
)
def test_arrow_array_values_use_shared_native_writer(value: object, expected: bytes) -> None:
    assert _sqlaero._encode_value(value).to_bytes() == expected


@pytest.mark.parametrize("raises_property", [False, True], ids=["pretends-array", "raises"])
def test_arrow_recognition_does_not_execute_a_disguised_class_property(raises_property: bool) -> None:
    calls: list[str] = []

    class Disguised:
        @property
        def __class__(self) -> type[object]:  # pyright: ignore[reportIncompatibleMethodOverride]
            calls.append("__class__")
            if raises_property:
                raise AssertionError("unapproved __class__ property must never execute")
            return pa.Array

    value = Disguised()
    with pytest.raises(TypeError):
        _sqlaero._encode_value(value)
    assert calls == []
    with pytest.raises(TypeError):
        _sqlaero._bind_sql("SELECT %s", [value])
    assert calls == []


@pytest.mark.parametrize("many", [False, True])
@pytest.mark.parametrize("itemize", [False, True])
def test_arrow_vector_has_explicit_row_and_cell_roles(many: bool, itemize: bool) -> None:
    value = pa.array([1, None, 3], type=pa.int64())
    if many:
        sql = "SELECT %s"
        expected = [b"\x03SELECT 1", b"\x03SELECT NULL", b"\x03SELECT 3"]
    elif itemize:
        sql = "SELECT %s,%s,%s"
        expected = [b"\x03SELECT 1,NULL,3"]
    else:
        sql = "SELECT 1 IN %s"
        expected = [b"\x03SELECT 1 IN (1,NULL,3)"]
    assert _sqlaero._bind_sql(sql, value, many=many, itemize=itemize) == expected


def test_arrow_slices_and_chunks_preserve_offsets_and_validity() -> None:
    base = pa.array([False, True, None, False, True, None, True, False, True])
    sliced = base.slice(1, 7)
    chunked = pa.chunked_array([sliced.slice(0, 2), sliced.slice(2, 0), sliced.slice(2)])
    assert _sqlaero._encode_value(sliced).to_bytes() == b"(1,NULL,0,1,NULL,1,0)"
    assert _sqlaero._encode_value(chunked).to_bytes() == b"(1,NULL,0,1,NULL,1,0)"


def test_arrow_boolean_slice_crosses_both_data_and_validity_byte_boundaries() -> None:
    values = [None if i % 7 == 0 else i % 3 == 0 for i in range(64)]
    value = pa.array(values).slice(5, 40)
    expected = "(" + ",".join("NULL" if item is None else str(int(item)) for item in values[5:45]) + ")"
    assert _sqlaero._encode_value(value).to_bytes() == expected.encode()


@pytest.mark.parametrize("many", [False, True])
@pytest.mark.parametrize("itemize", [False, True])
@pytest.mark.parametrize("kind", ["recordbatch", "table"])
def test_arrow_tables_are_natural_row_sources(kind: str, many: bool, itemize: bool) -> None:
    columns = [pa.array([1, 2]), pa.array(["a", "b"])]
    if kind == "recordbatch":
        value = pa.record_batch(columns, names=["duplicate", "duplicate"])
    else:
        value = pa.Table.from_arrays(columns, names=["duplicate", "duplicate"])
    sql = "SELECT %s,%s" if itemize else "SELECT %s"
    expected = (
        [b"\x03SELECT 1,'a'", b"\x03SELECT 2,'b'"]
        if itemize
        else [b"\x03SELECT (1,'a')", b"\x03SELECT (2,'b')"]
    )
    assert _sqlaero._bind_sql(sql, value, many=many, itemize=itemize) == expected


def test_arrow_table_columns_do_not_need_matching_chunk_boundaries() -> None:
    value = pa.table(
        {
            "x": pa.chunked_array([[1], [2, 3]]),
            "y": pa.chunked_array([["a", "b"], ["c"]]),
        }
    )
    assert _sqlaero._bind_sql("SELECT %s,%s", value) == [
        b"\x03SELECT 1,'a'", b"\x03SELECT 2,'b'", b"\x03SELECT 3,'c'"
    ]


@pytest.mark.parametrize("kind", ["recordbatch", "table"])
def test_arrow_sliced_table_applies_parent_and_child_offsets(kind: str) -> None:
    columns = [pa.array([1, 2, 3, 4]), pa.array([False, True, None, False])]
    value = (
        pa.record_batch(columns, names=["x", "y"])
        if kind == "recordbatch"
        else pa.Table.from_arrays(columns, names=["x", "y"])
    ).slice(1, 2)
    assert _sqlaero._bind_sql("SELECT %s,%s", value) == [b"\x03SELECT 2,1", b"\x03SELECT 3,NULL"]


def test_arrow_sliced_list_uses_its_own_offset_window() -> None:
    value = pa.array([[0], [1, None, 2], None, [], [3]], type=pa.list_(pa.int64())).slice(1, 3)
    assert _sqlaero._encode_value(value).to_bytes() == b"((1,NULL,2),NULL,())"


def test_arrow_large_list_uses_checked_64_bit_offsets() -> None:
    value = pa.array([[0], [1, None, 2], None, []], type=pa.large_list(pa.int64())).slice(1)
    assert _sqlaero._encode_value(value).to_bytes() == b"((1,NULL,2),NULL,())"


def test_arrow_dictionary_uses_each_chunks_labels() -> None:
    first = pa.DictionaryArray.from_arrays(pa.array([0, 1, None], type=pa.int8()), pa.array(["a", "b"]))
    second = pa.DictionaryArray.from_arrays(pa.array([0, 1], type=pa.int8()), pa.array(["b", "a"]))
    value = pa.chunked_array([first, second])
    assert _sqlaero._encode_value(value).to_bytes() == b"('a','b',NULL,'b','a')"


@pytest.mark.parametrize("dtype", [pa.string(), pa.large_string(), pa.string_view()])
@pytest.mark.parametrize("no_backslash", [False, True])
def test_arrow_repeated_dictionary_strings_keep_actual_encoding_and_null_labels(dtype: object, no_backslash: bool) -> None:
    # The non-ASCII category is valid UTF-8 but cannot be encoded as ASCII. Its
    # unused presence must never trigger eager label conversion or validation.
    labels = pa.array(["a'\\", None, "unused🙂"], type=dtype)
    value = pa.DictionaryArray.from_arrays(pa.array([0, 0, None, 1, 0, 1] * 8, type=pa.int16()), labels)
    literal = b"'a''\\'" if no_backslash else b"'a\\'\\\\'"
    expected = b"(" + b",".join([literal, literal, b"NULL", b"NULL", literal, b"NULL"] * 8) + b")"
    assert _sqlaero._bind_sql("SELECT %s", (value,), charset="ascii", no_backslash=no_backslash) == [b"\x03SELECT " + expected]


def test_arrow_repeated_dictionary_labels_are_independent_across_columns_and_chunks() -> None:
    chunks: list[Any] = []
    for labels in (["a'", "b\\"], ["b\\", "a'"]):
        chunks.append(pa.DictionaryArray.from_arrays(pa.array([0, 0, 1, None, 1] * 8), pa.array(labels)))
    left = pa.chunked_array(chunks)
    right = pa.chunked_array(list(reversed(chunks)))
    value = pa.table({"left": left, "right": right})
    left_values = ["a'", "a'", "b\\", None, "b\\"] * 8 + ["b\\", "b\\", "a'", None, "a'"] * 8
    right_values = left_values[40:] + left_values[:40]
    expected = _sqlaero._bind_sql("SELECT %s,%s", list(zip(left_values, right_values, strict=True)), many=True)
    assert _sqlaero._bind_sql("SELECT %s,%s", value) == expected


@pytest.mark.parametrize("kind", ["many-labels", "large-label"])
def test_arrow_dictionary_cache_bounds_keep_the_original_writer(kind: str) -> None:
    labels = [f"label{i}" for i in range(65)] if kind == "many-labels" else ["x" * (20 * 1024)]
    codes = [i % len(labels) for i in range(130 if kind == "many-labels" else 32)]
    value = pa.DictionaryArray.from_arrays(pa.array(codes, type=pa.int16()), pa.array(labels))
    expected = _sqlaero._encode_value([labels[code] for code in codes]).to_bytes()
    assert _sqlaero._encode_value(value).to_bytes() == expected


def test_arrow_repeated_dictionary_label_still_checks_the_output_limit() -> None:
    value = pa.DictionaryArray.from_arrays(pa.array([0] * 32, type=pa.int8()), pa.array(["abcd"]))
    with pytest.raises(_sqlaero.OperationalError):
        _sqlaero._bind_sql("SELECT %s", (value,), limit=len(b"\x03SELECT ('abcd','abc"))


def test_arrow_dictionary_reuse_keeps_later_original_encoding_errors_located() -> None:
    value = pa.DictionaryArray.from_arrays(pa.array([0] * 32 + [1]), pa.array(["ok", "🙂"]))
    with pytest.raises(UnicodeEncodeError) as caught:
        _sqlaero._bind_sql("SELECT %s", value, many=True, charset="ascii")
    assert caught.value.object == "🙂" and (caught.value.start, caught.value.end) == (0, 1)
    assert "args[32]" in "\n".join(getattr(caught.value, "__notes__", []))


def test_arrow_dictionary_columns_outside_the_small_cache_keep_the_same_values() -> None:
    columns = [
        pa.DictionaryArray.from_arrays(pa.array([0, 0, None] * 11), pa.array([f"c{column}'"]))
        for column in range(10)
    ]
    value = pa.Table.from_arrays(columns, names=[f"c{column}" for column in range(10)])
    sql = "SELECT " + ",".join(["%s"] * 10)
    expected = _sqlaero._bind_sql(sql, ([[f"c{column}'" for column in range(10)]] * 2 + [[None] * 10]) * 11, many=True)
    assert _sqlaero._bind_sql(sql, value) == expected


@pytest.mark.parametrize("length", [1, 100, 1000])
@pytest.mark.parametrize("high_cardinality", [False, True], ids=["low", "high"])
def test_arrow_small_and_large_dictionary_sources_keep_their_exact_labels(length: int, high_cardinality: bool) -> None:
    labels = [f"label{i}'" for i in range(length if high_cardinality else 3)]
    codes = [i % len(labels) for i in range(length)]
    value = pa.DictionaryArray.from_arrays(pa.array(codes), pa.array(labels))
    assert _sqlaero._encode_value(value).to_bytes() == _sqlaero._encode_value([labels[code] for code in codes]).to_bytes()


@pytest.mark.parametrize(
    "dtype", [pa.int8(), pa.int16(), pa.int32(), pa.int64(), pa.uint8(), pa.uint16(), pa.uint32(), pa.uint64()]
)
@pytest.mark.parametrize("length", [3, 40])
def test_arrow_dictionary_all_key_widths_resolve_actual_labels(dtype: object, length: int) -> None:
    codes = ([1, None, 0] * ((length + 2) // 3))[:length]
    keys = pa.array([None] + codes, type=dtype)
    value = pa.DictionaryArray.from_arrays(keys, pa.array(["a", "b"])).slice(1, length)
    tokens = [b"'b'", b"NULL", b"'a'"]
    expected = b"(" + b",".join(tokens[index % 3] for index in range(length)) + b")"
    assert _sqlaero._encode_value(value).to_bytes() == expected


@pytest.mark.parametrize("labels_count", [2, 65])
def test_arrow_dictionary_chunks_with_shared_values_keep_their_own_keys(labels_count: int) -> None:
    labels = pa.array(["left", *(f"unused{index}" for index in range(labels_count - 2)), "right"])
    right = labels_count - 1
    first = pa.DictionaryArray.from_arrays(pa.array([0, right, None, 0] * 10, type=pa.int16()), labels)
    second = pa.DictionaryArray.from_arrays(pa.array([right, 0, None, right] * 10, type=pa.int16()), labels)
    # Both exported chunks remain long enough to prepare their own readers.
    value = pa.chunked_array([first, second]).slice(1, 78)
    tokens = ([b"'left'", b"'right'", b"NULL", b"'left'"] * 10
              + [b"'right'", b"'left'", b"NULL", b"'right'"] * 10)
    expected = b"(" + b",".join(tokens[1:79]) + b")"
    assert _sqlaero._encode_value(value).to_bytes() == expected


def test_arrow_dictionary_nested_labels_keep_their_logical_value_and_validity() -> None:
    labels = pa.array([[1, None], None, []], type=pa.list_(pa.int64()))
    value = pa.DictionaryArray.from_arrays(pa.array([2, 0, None, 1], type=pa.int16()), labels)
    assert _sqlaero._bind_sql("SELECT %s", value, many=True, itemize=False) == [
        b"\x03SELECT ()", b"\x03SELECT (1,NULL)", b"\x03SELECT NULL", b"\x03SELECT NULL"
    ]


@pytest.mark.parametrize("kind", ["list", "struct"])
def test_arrow_null_parent_never_decodes_its_invalid_utf8_child(kind: str) -> None:
    child = pa.Array.from_buffers(
        pa.string(), 1, [None, pa.py_buffer(struct.pack("=ii", 0, 1)), pa.py_buffer(b"\xff")]
    )
    value = (
        pa.ListArray.from_arrays(pa.array([0, 1], type=pa.int32()), child, mask=pa.array([True]))
        if kind == "list"
        else pa.StructArray.from_arrays([child], names=["ignored"], mask=pa.array([True]))
    )
    assert _sqlaero._encode_value(value).to_bytes() == b"(NULL)"


def test_arrow_nested_cells_keep_one_parameter_and_schema_order() -> None:
    lists = pa.array([[1, None], None, []], type=pa.list_(pa.int64()))
    structs = pa.array(
        [{"last": 2, "first": 1}, None],
        type=pa.struct([("first", pa.int64()), ("last", pa.int64())]),
    )
    assert _sqlaero._bind_sql("SELECT %s", lists, many=True, itemize=False) == [
        b"\x03SELECT (1,NULL)", b"\x03SELECT NULL", b"\x03SELECT ()"
    ]
    assert _sqlaero._bind_sql("SELECT %s", structs, many=True, itemize=False) == [
        b"\x03SELECT (1,2)", b"\x03SELECT NULL"
    ]


@pytest.mark.parametrize("constructor", [pa.decimal32, pa.decimal64, pa.decimal128, pa.decimal256])
def test_arrow_negative_decimal_scale_is_an_exact_value(constructor: Callable[[int, int], object]) -> None:
    dtype = constructor(8, -2)
    value = pa.array([Decimal("12300"), None, Decimal("-4500")], type=dtype)
    assert _sqlaero._encode_value(value).to_bytes() == b"(12300,NULL,-4500)"


@pytest.mark.parametrize(("constructor", "bits", "precision"), [(pa.decimal32, 32, 9), (pa.decimal64, 64, 18), (pa.decimal128, 128, 38)])
@pytest.mark.parametrize("scale", [-2, 0, 4])
def test_arrow_decimal_physical_signed_extremes_keep_exact_values_and_owned_slices(
    constructor: Callable[[int, int], object], bits: int, precision: int, scale: int
) -> None:
    # These are memory-safe physical integer extrema, including the 39-digit
    # i128 minimum. They are not claims of logical precision-38 validity.
    coefficients = [9, -(2 ** (bits - 1)), 2 ** (bits - 1) - 1, 0, -1, 1, 99, 9]
    payload = b"".join(value.to_bytes(bits // 8, "little", signed=True) for value in coefficients)
    dtype = constructor(precision, scale)
    source = pa.Array.from_buffers(dtype, len(coefficients), [pa.py_buffer(b"\xbf"), pa.py_buffer(payload)])
    value = source.slice(1, 6)
    tokens: list[bytes] = []
    for coefficient in coefficients[1:6]:
        text = format(Decimal(f"{coefficient}e{-scale}"), "f")
        tokens.append(text.encode())
    expected = b"(" + b",".join([*tokens, b"NULL"]) + b")"
    assert _sqlaero._encode_value(value).to_bytes() == expected
    chunked = pa.chunked_array([value.slice(0, 2), value.slice(2, 0), value.slice(2)])
    assert _sqlaero._encode_value(chunked).to_bytes() == expected
    with pytest.raises(_sqlaero.OperationalError):
        _sqlaero._bind_sql("SELECT %s", (chunked,), limit=len(b"\x03SELECT ") + len(expected) - 1)


@pytest.mark.parametrize(("scale", "coefficient", "accepted"), [
    (0, 10**65 - 1, True), (0, -(10**65 - 1), True), (0, 10**65, False),
    (65, 1, True), (66, 1, False), (-2, -123, True),
])
def test_arrow_decimal256_keeps_wide_fallback_and_necessary_precision(
    scale: int, coefficient: int, accepted: bool
) -> None:
    payload = coefficient.to_bytes(32, "little", signed=True)
    value = pa.Array.from_buffers(pa.decimal256(76, scale), 1, [None, pa.py_buffer(payload)])
    if accepted:
        text = format(Decimal(f"{coefficient}e{-scale}"), "f")
        expected = text.encode()
        assert _sqlaero._encode_value(value).to_bytes() == b"(" + expected + b")"
    else:
        with pytest.raises(_sqlaero.DataError):
            _sqlaero._encode_value(value)


@pytest.mark.parametrize("coefficient", [
    pytest.param(0, id="zero"),
    pytest.param(-1, id="minus-one"),
    pytest.param(-(2**127), id="i128-min"),
    pytest.param(2**127 - 1, id="i128-max"),
    pytest.param(-(2**127) - 1, id="below-i128-min"),
    pytest.param(2**127, id="above-i128-max"),
    pytest.param(2**200 + 123, id="wide-positive"),
    pytest.param(-(2**200 + 123), id="wide-negative"),
    pytest.param(10**39 - 1, id="decimal-block-below"),
    pytest.param(-(10**39 + 1), id="decimal-block-above-negative"),
    pytest.param(10**57 + 1, id="decimal-zero-middle-blocks"),
    pytest.param(-(10**57 + 1), id="decimal-zero-middle-blocks-negative"),
    pytest.param(10**64, id="decimal-full-precision-power"),
    pytest.param(-(10**65 - 1), id="decimal-full-precision-negative"),
])
def test_arrow_decimal256_signed_narrowing_boundary_keeps_the_complete_value(coefficient: int) -> None:
    coefficients = [7, coefficient, 9, 8]
    payload = b"".join(value.to_bytes(32, "little", signed=True) for value in coefficients)
    source = pa.Array.from_buffers(
        pa.decimal256(76, 0), len(coefficients), [pa.py_buffer(b"\x0b"), pa.py_buffer(payload)]
    )
    value = source.slice(1, 2)
    assert _sqlaero._encode_value(value).to_bytes() == b"(" + str(coefficient).encode() + b",NULL)"


@pytest.mark.parametrize("coefficient", [10**70, -(10**70)])
def test_decimal256_wide_zero_suffix_keeps_scale_and_necessary_value_precision(coefficient: int) -> None:
    payload = coefficient.to_bytes(32, "little", signed=True)
    value = pa.Array.from_buffers(pa.decimal256(76, 70), 1, [None, pa.py_buffer(payload)])
    expected = (b"1." if coefficient > 0 else b"-1.") + b"0" * 70
    assert _sqlaero._encode_value(value).to_bytes() == b"(" + expected + b")"


@pytest.mark.parametrize("coefficient", [10**76 - 1, -(10**76 - 1), 2**255 - 1, -(2**255)])
def test_decimal256_full_width_never_wraps_or_truncates_an_oversized_coefficient(coefficient: int) -> None:
    payload = coefficient.to_bytes(32, "little", signed=True)
    value = pa.Array.from_buffers(pa.decimal256(76, 0), 1, [None, pa.py_buffer(payload)])
    with pytest.raises(_sqlaero.DataError):
        _sqlaero._encode_value(value)


@pytest.mark.parametrize(
    "dtype", [pa.int8(), pa.int16(), pa.int32(), pa.int64(), pa.uint8(), pa.uint16(), pa.uint32(), pa.uint64()]
)
def test_arrow_all_integer_widths_preserve_their_logical_values(dtype: object) -> None:
    value = pa.array([0, None, 17], type=dtype)
    assert _sqlaero._encode_value(value).to_bytes() == b"(0,NULL,17)"


@pytest.mark.parametrize("length", [1, 100, 1000])
@pytest.mark.parametrize("table", [False, True], ids=["vector", "table"])
def test_arrow_short_and_long_int64_sources_keep_nulls_and_exact_extremes(length: int, table: bool) -> None:
    values = [None if index % 7 == 6 else (-(2**63) if index % 2 else 2**63 - 1) for index in range(length)]
    array = pa.array(values, type=pa.int64())
    if table:
        value = pa.table({"left": array, "right": array})
        rows = [b"NULL,NULL" if item is None else f"{item},{item}".encode() for item in values]
        expected = [b"\x03SELECT " + row for row in rows]
        assert _sqlaero._bind_sql("SELECT %s,%s", value) == expected
    else:
        expected = b"(" + b",".join(b"NULL" if item is None else str(item).encode() for item in values) + b")"
        assert _sqlaero._encode_value(array).to_bytes() == expected


def test_arrow_long_int64_table_reprepares_typed_views_at_each_actual_chunk() -> None:
    left = list(range(100))
    right = [None if index % 9 == 8 else -index for index in left]
    value = pa.table({
        "left": pa.chunked_array([left[:40], left[40:]], type=pa.int64()),
        "right": pa.chunked_array([right[:50], right[50:]], type=pa.int64()),
    })
    # The union of column boundaries produces 40/10/50-row exported chunks;
    # the middle short chunk must retain the ordinary per-cell writer.
    expected = [b"\x03SELECT " + str(a).encode() + b"," + (b"NULL" if b is None else str(b).encode())
                for a, b in zip(left, right, strict=True)]
    assert _sqlaero._bind_sql("SELECT %s,%s", value) == expected
    assert _sqlaero._bind_sql("SELECT %s,%s", value.slice(5, 80)) == expected[5:85]


def test_arrow_nullable_struct_parent_keeps_its_value_and_recordbatch_nulls() -> None:
    logical = [None if index % 7 == 6 else {"left": index, "right": -index} for index in range(40)]
    value = pa.array(logical, type=pa.struct([("left", pa.int64()), ("right", pa.int64())]))
    cells = [b"NULL" if item is None else f"({item['left']},{item['right']})".encode() for item in logical]
    assert _sqlaero._encode_value(value).to_bytes() == b"(" + b",".join(cells) + b")"
    rows = pa.RecordBatch.from_struct_array(value)
    expected = [b"\x03SELECT NULL,NULL" if item is None else f"\x03SELECT {item['left']},{item['right']}".encode()
                for item in logical]
    assert _sqlaero._bind_sql("SELECT %s,%s", rows) == expected


def test_arrow_long_mixed_table_does_not_encode_a_future_bad_string_early() -> None:
    value = pa.table({"left": list(range(70)), "right": ["ok"] * 64 + ["🙂"] + ["ok"] * 5})
    with pytest.raises(UnicodeEncodeError) as caught:
        _sqlaero._bind_sql("SELECT %s,%s", value, charset="ascii")
    assert caught.value.object == "🙂"
    assert "args[64][1]" in "\n".join(getattr(caught.value, "__notes__", []))


@pytest.mark.parametrize("kind", ["int64", "float32", "float64", "boolean"])
def test_arrow_long_typed_writer_retains_the_current_output_limit(kind: str) -> None:
    if kind in ("float32", "float64"):
        value = pa.array([0.5] * 40, type=pa.float32() if kind == "float32" else pa.float64())
    elif kind == "boolean":
        value = pa.array([True] * 40, type=pa.bool_())
    else:
        value = pa.array([2**63 - 1] * 40, type=pa.int64())
    with pytest.raises(_sqlaero.OperationalError):
        _sqlaero._bind_sql("SELECT %s", (value,), limit=40)


def test_arrow_int64_list_span_limit_fails_at_the_actual_late_child() -> None:
    value = pa.array([[1, None, 2**63 - 1]], type=pa.list_(pa.int64()))
    with pytest.raises(_sqlaero.OperationalError) as caught:
        _sqlaero._bind_sql("SELECT %s", (value,), limit=20)
    assert "args[0][0][2]" in "\n".join(getattr(caught.value, "__notes__", ()))


@pytest.mark.parametrize("failure", [False, True], ids=["success", "limit-failure"])
@pytest.mark.parametrize("kind", ["int64", "float32", "float64", "boolean", "dictionary"])
def test_arrow_owned_typed_views_release_the_real_shared_buffer_on_every_exit(failure: bool, kind: str) -> None:
    np = pytest.importorskip("numpy")
    if kind == "dictionary":
        storage = np.zeros(40, dtype=np.int16)
        value = pa.DictionaryArray.from_arrays(pa.array(storage), pa.array(["label"]))
        expected = b"(" + b",".join([b"'label'"] * 40) + b")"
    elif kind in ("float32", "float64"):
        storage = np.full(40, 0.5, dtype=np.float32 if kind == "float32" else np.float64)
        value = pa.array(storage)
        expected = b"(" + b",".join([b"0.5e0"] * 40) + b")"
    elif kind == "boolean":
        # Bit-packed Arrow storage has a real external owner even though
        # converting NumPy bool_ elements would normally copy them.
        storage = np.full(5, 0x55, dtype=np.uint8)
        value = pa.Array.from_buffers(pa.bool_(), 40, [None, pa.py_buffer(storage)])
        expected = b"(" + b",".join([b"1", b"0"] * 20) + b")"
    else:
        storage = np.arange(40, dtype=np.int64)
        value = pa.array(storage)
        expected = b"(" + b",".join(str(index).encode() for index in range(40)) + b")"
    reference = weakref.ref(storage)
    del storage
    gc.collect()
    assert reference() is not None
    if failure:
        with pytest.raises(_sqlaero.OperationalError):
            _sqlaero._bind_sql("SELECT %s", (value,), limit=20)
    else:
        assert _sqlaero._encode_value(value).to_bytes() == expected
    del value
    gc.collect()
    assert reference() is None


@pytest.mark.parametrize("dtype", [pa.float32(), pa.float64()])
def test_arrow_floats_preserve_source_value_negative_zero_and_nonfinite_policy(dtype: object) -> None:
    value = pa.array([0.1, -0.0, float("nan"), float("inf"), -float("inf")], type=dtype)
    parts = _sqlaero._encode_value(value).to_bytes()[1:-1].split(b",")
    # as_py is only the test oracle for this one source value, never an encoder path.
    assert float(parts[0]) == value[0].as_py()
    assert float(parts[1]) == 0.0 and math.copysign(1.0, float(parts[1])) < 0
    assert parts[2:] == [b"NULL", b"NULL", b"NULL"]


@pytest.mark.parametrize("length", [1, 31, 32, 100, 1000])
def test_arrow_float32_prepared_vectors_keep_source_precision_and_sliced_nulls(length: int) -> None:
    pattern: list[float | None] = [0.1, -0.0, float("nan"), float("inf"), -float("inf"), None,
                                   1.5, -1.5, 2.0**-149, (2.0 - 2.0**-23) * 2.0**127]
    values = [pattern[index % len(pattern)] for index in range(length)]
    source = pa.array([None] * 9 + values, type=pa.float32()).slice(9, length)
    parts = _sqlaero._encode_value(source).to_bytes()[1:-1].split(b",")
    assert len(parts) == length
    for token, original in zip(parts, values, strict=True):
        if original is None or not math.isfinite(original):
            assert token == b"NULL"
        else:
            # The independent IEEE binary32 round-trip defines the source
            # value; no SQLAero writer generates this test's expectation.
            expected = struct.unpack("=f", struct.pack("=f", original))[0]
            actual = float(token)
            assert actual == expected
            if expected == 0.0:
                assert math.copysign(1.0, actual) == math.copysign(1.0, expected)


@pytest.mark.parametrize("length", [1, 31, 32, 40])
def test_arrow_float64_prepared_vectors_keep_exact_binary64_bits_and_sliced_nulls(length: int) -> None:
    pattern: list[float | None] = [0.1, 0.0, -0.0, 5e-324, -5e-324,
                                   sys.float_info.max, -sys.float_info.max, None,
                                   float("nan"), float("inf"), -float("inf")]
    values = [pattern[index % len(pattern)] for index in range(length)]
    source = pa.array([None] * 9 + values, type=pa.float64()).slice(9, length)
    parts = _sqlaero._encode_value(source).to_bytes()[1:-1].split(b",")
    assert len(parts) == length
    for token, original in zip(parts, values, strict=True):
        if original is None or not math.isfinite(original):
            assert token == b"NULL"
        else:
            # Python float is already the binary64 source. Its independent
            # hex oracle includes the full significand and the sign of zero.
            assert float(token).hex() == original.hex()
            assert b"e" in token.lower()


@pytest.mark.parametrize("length", [1, 31, 32, 100, 1000])
@pytest.mark.parametrize("offset", [1, 9])
def test_arrow_prepared_boolean_vectors_keep_bit_and_validity_offsets(length: int, offset: int) -> None:
    values = [None if index % 7 == 6 else index % 3 != 1 for index in range(length)]
    source = pa.array([False] * offset + values, type=pa.bool_()).slice(offset, length)
    expected = b"(" + b",".join(b"NULL" if value is None else b"1" if value else b"0" for value in values) + b")"
    assert _sqlaero._encode_value(source).to_bytes() == expected
    document = b"[" + b",".join(b"null" if value is None else b"true" if value else b"false" for value in values) + b"]"
    assert json_dumps(source) == document


@pytest.mark.parametrize("kind", ["float32", "float64", "boolean"])
def test_arrow_primitive_views_reprepare_across_empty_long_and_short_chunks(kind: str) -> None:
    values: list[float | bool | None]
    if kind in ("float32", "float64"):
        values = [None if index % 7 == 6 else index * 0.125 for index in range(100)]
        dtype = pa.float32() if kind == "float32" else pa.float64()
    else:
        values = [None if index % 7 == 6 else bool(index % 2) for index in range(100)]
        dtype = pa.bool_()
    chunks: list[Any] = [pa.array(values[:40], type=dtype), pa.array([], type=dtype),
                        pa.array(values[40:50], type=dtype), pa.array([], type=dtype), pa.array(values[50:], type=dtype)]
    source = pa.chunked_array(chunks).slice(5, 80)
    parts = _sqlaero._encode_value(source).to_bytes()[1:-1].split(b",")
    for token, value in zip(parts, values[5:85], strict=True):
        if value is None:
            assert token == b"NULL"
        elif kind in ("float32", "float64"):
            assert float(token) == value
        else:
            assert token == (b"1" if value else b"0")


@pytest.mark.parametrize("dtype", [pa.string(), pa.large_string(), pa.string_view()])
def test_arrow_text_storage_kinds_share_connection_escaping(dtype: object) -> None:
    value = pa.array(["a'\\中", None, ""], type=dtype)
    assert _sqlaero._encode_value(value).to_bytes() == "('a\\'\\\\中',NULL,'')".encode()
    assert _sqlaero._encode_value(value, no_backslash=True).to_bytes() == "('a''\\中',NULL,'')".encode()


@pytest.mark.parametrize("dtype", [pa.binary(), pa.large_binary(), pa.binary_view(), pa.binary(3)])
def test_arrow_binary_storage_preserves_trailing_zero_bytes(dtype: object) -> None:
    value = pa.array([b"A\x00\x00", None], type=dtype)
    assert _sqlaero._encode_value(value).to_bytes() == b"(CAST(X'410000' AS BINARY),NULL)"


def test_arrow_zero_width_fixed_binary_still_has_values_and_nulls() -> None:
    value = pa.array([b"", None, b""], type=pa.binary(0))
    assert _sqlaero._encode_value(value).to_bytes() == b"(CAST(X'' AS BINARY),NULL,CAST(X'' AS BINARY))"


@pytest.mark.parametrize("dtype", [pa.string(), pa.large_string(), pa.string_view()])
def test_arrow_long_text_crosses_native_chunks_on_complete_codepoints(dtype: object) -> None:
    source = "a" * (256 * 1024 - 1) + "中" + "b" * (256 * 1024 - 1) + "🙂"
    assert _sqlaero._encode_value(pa.array([source], type=dtype)).to_bytes() == ("('" + source + "')").encode()


@pytest.mark.parametrize("dtype", [pa.binary(), pa.large_binary(), pa.binary_view()])
def test_arrow_long_binary_uses_native_chunks_without_losing_bytes(dtype: object) -> None:
    source = bytes(range(256)) * 1025
    expected = b"(CAST(X'" + source.hex().upper().encode() + b"' AS BINARY))"
    assert _sqlaero._encode_value(pa.array([source], type=dtype)).to_bytes() == expected


@pytest.mark.parametrize("prefix", ["a", "中"])
def test_arrow_encoding_error_retains_full_source_and_character_position(prefix: str) -> None:
    source = prefix * (256 * 1024 + 1) + "🙂"
    with pytest.raises(UnicodeEncodeError) as caught:
        _sqlaero._bind_sql("SELECT %s", pa.array([source]), charset="gbk")
    assert caught.value.object == source
    assert (caught.value.start, caught.value.end) == (len(source) - 1, len(source))


def test_arrow_text_limit_preserves_wire_error_before_invalid_utf8_in_later_fragment() -> None:
    data = b"'" * (256 * 1024 + 4) + b"\xff"
    value = pa.Array.from_buffers(
        pa.string(), 1, [None, pa.py_buffer(struct.pack("=ii", 0, len(data))), pa.py_buffer(data)]
    )
    with pytest.raises(_sqlaero.OperationalError) as caught:
        _sqlaero._bind_sql("SELECT %s", value, limit=300_000)
    assert caught.value.code == 65538


@pytest.mark.parametrize("binary", [False, True], ids=["utf8", "binary"])
def test_arrow_long_value_keeps_the_original_operation_deadline(binary: bool) -> None:
    source = pa.array([b"x" * (16 * 1024 * 1024)]) if binary else pa.array(["'" * (16 * 1024 * 1024)])
    with pytest.raises(_sqlaero.OperationalTimeoutError):
        _sqlaero._bind_sql("SELECT %s", source, timeout_ns=5_000_000)


@pytest.mark.parametrize("kind", ["utf8", "binary", "list-int64", "boolean", "float64", "decimal128", "decimal256"])
def test_arrow_long_value_preserves_the_actual_signal_exception(kind: str) -> None:
    class InterruptedArrow(Exception):
        pass

    original = InterruptedArrow("original Arrow signal")
    if kind == "list-int64":
        source = pa.array([[0] * 1_000_000], type=pa.list_(pa.int64()))
    elif kind == "boolean":
        source = pa.array([True, None, False] * 350_000, type=pa.bool_())
    elif kind == "float64":
        source = pa.array([0.5, None, -0.0] * 350_000, type=pa.float64())
    elif kind in ("decimal128", "decimal256"):
        dtype = pa.decimal128(38, 2) if kind == "decimal128" else pa.decimal256(76, 2)
        source = pa.array([Decimal("1.25"), None] * 100_000, type=dtype)
    elif kind == "binary":
        source = pa.array([b"x" * (16 * 1024 * 1024)])
    else:
        source = pa.array(["'" * (16 * 1024 * 1024)])
    interrupted = False

    def interrupt(signum: int, frame: FrameType | None) -> None:
        nonlocal interrupted
        # Ignore delivery while the platform sender or approved tzinfo callback
        # is being armed; the periodic alarm must reach the native caller.
        if interrupted or frame is None or frame.f_code is not test_arrow_long_value_preserves_the_actual_signal_exception.__code__:
            return
        interrupted = True
        alarm.cancel()
        raise original

    class Arm(tzinfo):
        def utcoffset(self, value: datetime | None) -> timedelta:
            alarm.start(0.0001, 0.0001, wait_ready=True)
            return timedelta(0)

    alarm = NativeAlarm(interrupt)
    try:
        with pytest.raises(InterruptedArrow) as caught:
            _sqlaero._bind_sql("SELECT %s,%s", [datetime(2024, 1, 1, tzinfo=Arm()), source])
        assert caught.value is original
    finally:
        alarm.close()


@pytest.mark.parametrize(
    ("dtype", "ticks", "expected"),
    [
        (pa.date32(), -1, b"('1969-12-31',NULL)"),
        (pa.date64(), 86_400_000, b"('1970-01-02',NULL)"),
        (pa.timestamp("s"), -1, b"('1969-12-31 23:59:59',NULL)"),
        (pa.timestamp("ms"), -1, b"('1969-12-31 23:59:59.999000',NULL)"),
        (pa.timestamp("us"), -1, b"('1969-12-31 23:59:59.999999',NULL)"),
        (pa.timestamp("ns", tz="Asia/Shanghai"), -1, b"('1969-12-31 23:59:59.999999',NULL)"),
        (pa.duration("ns"), -1, b"('00:00:00',NULL)"),
        (pa.time32("s"), 1, b"('00:00:01',NULL)"),
        (pa.time32("ms"), 1, b"('00:00:00.001000',NULL)"),
        (pa.time64("us"), 1, b"('00:00:00.000001',NULL)"),
        (pa.time64("ns"), 1, b"('00:00:00',NULL)"),
    ],
)
def test_arrow_temporal_units_keep_source_precision_and_validity(dtype: object, ticks: int, expected: bytes) -> None:
    assert _sqlaero._encode_value(pa.array([ticks, None], type=dtype)).to_bytes() == expected


def test_arrow_valid_minimum_duration_is_not_numpy_nat() -> None:
    value = pa.array([-(2**63), None], type=pa.duration("ms"))
    assert _sqlaero._encode_value(value).to_bytes() == b"('-2562047788015:12:55.808000',NULL)"


@pytest.mark.parametrize(
    "unit,expected",
    [("s", b"('-00:00:01')"), ("ms", b"('-00:00:00.001000')"),
     ("us", b"('-00:00:00.000001')"), ("ns", b"('00:00:00')")],
)
def test_arrow_all_duration_units_use_exact_signed_ticks(unit: str, expected: bytes) -> None:
    assert _sqlaero._encode_value(pa.array([-1], type=pa.duration(unit))).to_bytes() == expected


@pytest.mark.parametrize("dtype,ticks", [(pa.date64(), 1)])
def test_arrow_invalid_date_storage_is_not_silently_changed(dtype: object, ticks: int) -> None:
    with pytest.raises(_sqlaero.DataError):
        _sqlaero._encode_value(pa.array([ticks], type=dtype))


@pytest.mark.parametrize(("dtype", "ticks", "expected"), [
    (pa.time32("s"), -1, b"('-00:00:01')"),
    (pa.time64("ns"), 86_400_000_000_000, b"('24:00:00')"),
])
def test_arrow_clock_storage_keeps_signed_total_hours(dtype: object, ticks: int, expected: bytes) -> None:
    assert _sqlaero._encode_value(pa.array([ticks], type=dtype)).to_bytes() == expected


def test_arrow_sliced_fixed_size_list_keeps_child_offset() -> None:
    values = pa.array([[1, 2], [3, 4], None, [5, 6]], type=pa.list_(pa.int64(), 2)).slice(1)
    assert _sqlaero._encode_value(values).to_bytes() == b"((3,4),NULL,(5,6))"


def test_arrow_invalid_utf8_from_public_buffer_constructor_fails_before_native_text() -> None:
    value = pa.Array.from_buffers(
        pa.string(), 1, [None, pa.py_buffer(struct.pack("=ii", 0, 1)), pa.py_buffer(b"\xff")]
    )
    with pytest.raises(ValueError, match="UTF-8.*byte 0"):
        _sqlaero._encode_value(value)


@pytest.mark.parametrize("long_message", [False, True], ids=["escaped-bytes", "bounded-512"])
def test_arrow_real_stream_failure_keeps_status_bounded_detail_and_one_release(
    monkeypatch: pytest.MonkeyPatch, long_message: bool
) -> None:
    """An exact PyArrow ChunkedArray supplies the failing C Stream."""

    class Stream(ctypes.Structure):
        _fields_ = [(name, ctypes.c_void_p) for name in ("get_schema", "get_next", "get_last_error", "release", "private_data")]

    source = pa.chunked_array([[7]], type=pa.int64())
    capsule = source.__arrow_c_stream__()
    get_pointer = ctypes.pythonapi.PyCapsule_GetPointer
    get_pointer.argtypes = [ctypes.py_object, ctypes.c_char_p]
    get_pointer.restype = ctypes.c_void_p
    stream = cast(Any, ctypes.cast(get_pointer(capsule, b"arrow_array_stream"), ctypes.POINTER(Stream)))
    expected_header = bytes(stream.contents)
    original_next = stream.contents.get_next
    original_error = stream.contents.get_last_error
    original_release = stream.contents.release
    release_type = ctypes.PYFUNCTYPE(None, ctypes.c_void_p)
    release_original = release_type(original_release)
    payload = b"x" * 600 if long_message else b"producer \xff detail"
    detail = ctypes.create_string_buffer(payload)
    failures: list[str] = []
    released: list[int] = []
    error_reads: list[int] = []

    def next_array(_stream: int, _array: int) -> int:
        # Returning a genuine C status leaves the initialized out-array empty;
        # no producer buffer address or schema is fabricated.
        return 73

    def last_error(_stream: int) -> int:
        error_reads.append(1)
        return ctypes.addressof(detail)

    def release(raw_pointer: int) -> None:
        live = cast(Any, ctypes.cast(raw_pointer, ctypes.POINTER(Stream)))
        live.contents.get_next = original_next
        live.contents.get_last_error = original_error
        live.contents.release = original_release
        if bytes(live.contents) != expected_header:
            failures.append("stream header changed before original release")
        released.append(1)
        release_original(raw_pointer)

    callbacks = (
        ctypes.PYFUNCTYPE(ctypes.c_int, ctypes.c_void_p, ctypes.c_void_p)(next_array),
        ctypes.PYFUNCTYPE(ctypes.c_void_p, ctypes.c_void_p)(last_error),
        release_type(release),
    )

    def export(receiver: object) -> object:
        assert receiver is source
        return capsule

    # PyArrow's extension class is immutable to setattr. Replace just this
    # method for the synchronous test, retaining the exact source class.
    cls = cast(type[object], type(source))
    assert cls is pa.ChunkedArray
    get_dict = ctypes.pythonapi.PyType_GetDict
    get_dict.argtypes = [ctypes.py_object]
    get_dict.restype = ctypes.c_void_p
    modified = ctypes.pythonapi.PyType_Modified
    modified.argtypes = [ctypes.py_object]
    modified.restype = None
    decref = ctypes.pythonapi.Py_DecRef
    decref.argtypes = [ctypes.c_void_p]
    decref.restype = None
    namespace_pointer = get_dict(cls)
    assert namespace_pointer is not None
    try:
        namespace = cast(dict[str, object], ctypes.cast(namespace_pointer, ctypes.py_object).value)
    finally:
        decref(namespace_pointer)
    try:
        with monkeypatch.context() as context:
            context.setitem(namespace, "__arrow_c_stream__", export)
            modified(cls)
            for name, callback in zip(("get_next", "get_last_error", "release"), callbacks, strict=True):
                setattr(stream.contents, name, ctypes.cast(callback, ctypes.c_void_p).value)
            with pytest.raises(TypeError) as caught:
                _sqlaero._encode_value(source)
    finally:
        modified(cls)
        if stream.contents.release:
            # If a regression leaves the capsule unconsumed, its destructor
            # must still have the original producer callbacks to release it.
            stream.contents.get_next = original_next
            stream.contents.get_last_error = original_error
            stream.contents.release = original_release
    message = str(caught.value)
    expected_detail = payload[:512].decode("ascii", "backslashreplace")
    assert "Arrow stream get_next failed with status 73:" in message
    assert message.endswith(expected_detail + (" [truncated]" if long_message else ""))
    assert len(message) < 650
    assert error_reads == [1] and released == [1] and failures == []
    assert not stream.contents.release, "the capsule must be consumed rather than released twice"


def test_arrow_invalid_intermediate_offset_is_checked_at_actual_value() -> None:
    value = pa.Array.from_buffers(
        pa.string(), 2, [None, pa.py_buffer(struct.pack("=iii", 0, 100, 2)), pa.py_buffer(b"ab")]
    )
    with pytest.raises(TypeError, match="offset"):
        _sqlaero._encode_value(value)


@pytest.mark.parametrize(
    "view,buffers,error,match",
    [
        (struct.pack("=IIII", 20, int.from_bytes(b"aaaa", "little"), 5, 0), [b"a" * 20], TypeError, None),
        (struct.pack("=I", 1) + b"\xff" + b"\0" * 11, [], ValueError, "UTF-8.*byte 0"),
    ],
    ids=["buffer-index", "inline-utf8"],
)
def test_arrow_invalid_string_view_is_checked_before_native_access(
    view: bytes, buffers: list[bytes], error: type[Exception], match: str | None,
) -> None:
    value = pa.Array.from_buffers(
        pa.string_view(), 1, [None, pa.py_buffer(view), *(pa.py_buffer(buffer) for buffer in buffers)]
    )
    with pytest.raises(error, match=match):
        _sqlaero._encode_value(value)


@pytest.mark.parametrize("key", [-1, 2])
@pytest.mark.parametrize("prefix", [0, 39], ids=["cold", "prepared-reader"])
def test_arrow_dictionary_rejects_invalid_actual_key(key: int, prefix: int) -> None:
    keys = pa.array([0] * prefix + [key], type=pa.int8())
    value = pa.DictionaryArray.from_arrays(keys, pa.array(["a", "b"]), safe=False)
    with pytest.raises(TypeError, match="[Dd]ictionary"):
        _sqlaero._encode_value(value)
    if prefix:
        with pytest.raises(TypeError, match="[Dd]ictionary") as caught:
            _sqlaero._bind_sql("SELECT %s", value, many=True)
        assert "args[39]" in "\n".join(getattr(caught.value, "__notes__", ()))


@pytest.mark.parametrize("many", [False, True])
@pytest.mark.parametrize("itemize", [False, True])
def test_empty_arrow_root_uses_zero_positions(many: bool, itemize: bool) -> None:
    value = pa.array([], type=pa.int64())
    fragment = not many and not itemize
    sql, expected = ("VALUES %s", b"\x03VALUES ()") if fragment else ("SELECT 1", b"\x03SELECT 1")
    assert _sqlaero._bind_sql(sql, value, many=many, itemize=itemize) == [expected]
    with pytest.raises(_sqlaero.ProgrammingError):
        _sqlaero._bind_sql("SELECT 1" if fragment else "SELECT %s", value, many=many, itemize=itemize)


def test_arrow_zero_width_table_preserves_its_nonzero_row_count() -> None:
    rows = pa.array([{}, {}], type=pa.struct([]))
    value = pa.RecordBatch.from_struct_array(rows)
    assert _sqlaero._bind_sql("SELECT 1", value) == [b"\x03SELECT 1", b"\x03SELECT 1"]


@pytest.mark.parametrize("kind", ["chunked", "batch", "table", "zero-batch", "zero-table"])
@pytest.mark.parametrize("many", [False, True])
@pytest.mark.parametrize("itemize", [False, True])
def test_arrow_empty_and_zero_column_shapes_keep_every_logical_row(kind: str, many: bool, itemize: bool) -> None:
    if kind == "chunked":
        value = pa.chunked_array([], type=pa.int64())
    elif kind in ("batch", "table"):
        batch = pa.record_batch([pa.array([], type=pa.int64())], names=["x"])
        value = batch if kind == "batch" else pa.Table.from_batches([batch])
    else:
        batch = pa.RecordBatch.from_struct_array(pa.array([{}, {}, {}], type=pa.struct([])))
        value = batch if kind == "zero-batch" else pa.Table.from_batches([batch])
    count = 3 if kind.startswith("zero-") else 1
    fragment = not itemize and (kind.startswith("zero-") or (kind == "chunked" and not many))
    sql, expected = ("VALUES %s", b"\x03VALUES ()") if fragment else ("SELECT 1", b"\x03SELECT 1")
    assert _sqlaero._bind_sql(sql, value, many=many, itemize=itemize) == [expected] * count
    with pytest.raises(_sqlaero.ProgrammingError):
        _sqlaero._bind_sql("SELECT 1" if fragment else "SELECT %s", value, many=many, itemize=itemize)


@pytest.mark.parametrize(
    "value",
    [
        pytest.param(pa.array([], type=pa.float16()), id="empty-half"),
        pytest.param(pa.array([None], type=pa.map_(pa.string(), pa.int64())), id="null-map"),
        pytest.param(pa.array([], type=pa.list_view(pa.int64())), id="empty-list-view"),
        pytest.param(pa.array([b"\0" * 16], type=pa.uuid()), id="uuid-extension"),
        pytest.param(
            pa.DictionaryArray.from_arrays(
                pa.array([0], type=pa.int8()), pa.array([b"\0" * 16], type=pa.uuid())
            ),
            id="dictionary-extension-label",
        ),
    ],
)
def test_unsupported_arrow_schema_is_not_hidden_by_empty_or_null_data(value: object) -> None:
    with pytest.raises(TypeError):
        _sqlaero._bind_sql("SELECT 1", value)


@pytest.mark.parametrize("kind", ["chunked", "cached-dictionary", "typed-int64", "typed-float32", "typed-float64", "typed-boolean"])
def test_arrow_repeated_shared_immutable_input_has_independent_stream_owners(kind: str) -> None:
    # Each call exports and consumes its own capsule. Sharing the Python source
    # cannot make another call observe an already consumed or released capsule.
    if kind == "cached-dictionary":
        value = pa.DictionaryArray.from_arrays(pa.array([0] * 40, type=pa.int8()), pa.array(["label"]))
        expected = b"(" + b",".join([b"'label'"] * 40) + b")"
    elif kind == "typed-int64":
        value = pa.array(list(range(40)), type=pa.int64())
        expected = b"(" + b",".join(str(index).encode() for index in range(40)) + b")"
    elif kind in ("typed-float32", "typed-float64"):
        value = pa.array([0.5] * 40, type=pa.float32() if kind == "typed-float32" else pa.float64())
        expected = b"(" + b",".join([b"0.5e0"] * 40) + b")"
    elif kind == "typed-boolean":
        value = pa.array([True, None, False, True] * 10, type=pa.bool_())
        expected = b"(" + b",".join([b"1", b"NULL", b"0", b"1"] * 10) + b")"
    else:
        value = pa.chunked_array([[1, None], [], [-3, 4]])
        expected = b"(1,NULL,-3,4)"

    def encode_repeatedly(_: int) -> bytes:
        result = b""
        for _ in range(25):
            result = _sqlaero._encode_value(value).to_bytes()
            assert result == expected
        return result

    with ThreadPoolExecutor(max_workers=4) as executor:
        assert list(executor.map(encode_repeatedly, range(8))) == [expected] * 8


@pytest.mark.parametrize(
    "kind,expected",
    [
        ("direct", b"(10,20,30,40,50,60)"),
        ("slice", b"(30,40,50)"),
        ("reverse", b"(60,50,40,30,20,10)"),
        ("gap", b"(20,40,60)"),
        ("positive-physical", b"(20,30,40,50,60)"),
        ("negative-physical", b"(20,10)"),
        ("zero-stride", b"(20,20,20)"),
    ],
)
def test_arrow_to_numpy_retains_the_real_physical_buffer_owner(kind: str, expected: bytes) -> None:
    np = pytest.importorskip("numpy")
    source = pa.array([10, 20, 30, 40, 50, 60], type=pa.int64())
    value = source.to_numpy()
    if kind == "slice":
        value = source.slice(2, 3).to_numpy()
    elif kind == "reverse":
        value = value[::-1]
    elif kind == "gap":
        value = value[1::2]
    elif kind in ("positive-physical", "negative-physical", "zero-stride"):
        value = source.slice(1, 2).to_numpy()
        shape, stride = {"positive-physical": (5, 8), "negative-physical": (2, -8), "zero-stride": (3, 0)}[kind]
        # These proposed windows are wholly inside the actual 48-byte Arrow
        # Buffer, including values outside this slice's 16 logical bytes.
        value = np.lib.stride_tricks.as_strided(value, shape=(shape,), strides=(stride,))
    assert _sqlaero._encode_value(value).to_bytes() == expected


@pytest.mark.parametrize("kind", ["end", "begin", "sliced-end", "huge-stride"])
def test_arrow_backed_numpy_rejects_out_of_buffer_spans_before_reading(kind: str) -> None:
    np = pytest.importorskip("numpy")
    source = pa.array([10, 20, 30, 40, 50, 60], type=pa.int64())
    value = source.slice(1, 2).to_numpy() if kind == "sliced-end" else source.to_numpy()
    shape, stride = {"end": (7, 8), "begin": (2, -8), "sliced-end": (6, 8), "huge-stride": (2, sys.maxsize)}[kind]
    # as_strided changes metadata only. Never index or stringify this invalid
    # view: the production allocation preflight must reject it before reading.
    value = np.lib.stride_tricks.as_strided(value, shape=(shape,), strides=(stride,))
    with pytest.raises(BufferError):
        _sqlaero._encode_value(value)


def test_empty_arrow_to_numpy_does_not_need_a_fabricated_allocation_interval() -> None:
    value = pa.array([], type=pa.int64()).to_numpy()
    assert _sqlaero._encode_value(value).to_bytes() == b"()"


def test_arrow_owner_bridge_does_not_expand_direct_arrow_dtype_support() -> None:
    source = pa.array([1.5], type=pa.float16())
    value = source.to_numpy()
    # The input is a supported NumPy float16 ndarray. Arrow is only the physical
    # owner; its direct half-float input contract remains explicitly excluded.
    assert _sqlaero._encode_value(value).to_bytes() == b"(1.5e0)"
    with pytest.raises(TypeError):
        _sqlaero._encode_value(source)


def test_arrow_backed_numpy_keeps_and_then_releases_its_actual_array_owner() -> None:
    np = pytest.importorskip("numpy")
    source = pa.array([10, 20, 30], type=pa.int64())
    value = source.to_numpy()
    owner = value
    while type(owner) is np.ndarray:
        owner = owner.base
    reference = weakref.ref(owner)
    del owner, source
    gc.collect()
    assert reference() is not None
    assert _sqlaero._encode_value(value).to_bytes() == b"(10,20,30)"
    del value
    gc.collect()
    assert reference() is None


@pytest.mark.parametrize("export", ["Table", "RecordBatch", "ChunkedArray", "Int64Array"])
def test_arrow_secondary_lookup_never_invokes_lazy_exports(export: str) -> None:
    check_provider_script("""
        import sys
        import pyarrow as pa
        from sqlaero import json_dumps

        key = sys.argv[1]
        value = {
            "Table": pa.table({"n": [7]}),
            "RecordBatch": pa.record_batch({"n": [7]}),
            "ChunkedArray": pa.chunked_array([[7]]),
            "Int64Array": pa.array([7]),
        }[key]
        expected = b'[{"n":7}]' if key in ("Table", "RecordBatch") else b"[7]"
        assert json_dumps(value) == expected
        original = vars(pa.lib)[key]
        def unexpected(name):
            raise AssertionError(name)
        pa.lib.__getattr__ = unexpected
        for remove in (True, False):
            if remove:
                delattr(pa.lib, key)
            else:
                setattr(pa.lib, key, type(key, (), {}))
            try:
                json_dumps(value)
            except TypeError as error:
                assert "unsupported JSON input" in str(error)
            else:
                raise AssertionError("stale secondary Arrow identity")
            setattr(pa.lib, key, original)
            assert json_dumps(value) == expected
    """, export)


DUAL_EXPORTS = ("Array", "ChunkedArray", "RecordBatch", "Table", "Int64Array")


@pytest.mark.heavy
@pytest.mark.parametrize("export", [*DUAL_EXPORTS, "warm"])
def test_arrow_dual_export_impostors_never_enter_protocol(export: str) -> None:
    check_provider_script("""
        import sys
        import pyarrow as pa
        from sqlaero import json_dumps

        warm = sys.argv[1] == "warm"

        def exercise(name):
            value = {
                "Array": pa.array([7]),
                "Int64Array": pa.array([7]),
                "Table": pa.table({"n": [7]}),
                "RecordBatch": pa.record_batch({"n": [7]}),
                "ChunkedArray": pa.chunked_array([[7]]),
            }[name]
            expected = b'[{"n":7}]' if name in ("RecordBatch", "Table") else b"[7]"
            calls = []
            def forbidden(*args):
                calls.append("entered")
                raise AssertionError("provider protocol entered")

            class Proxy:
                is_cpu = num_rows = num_columns = schema = property(forbidden)
                __arrow_c_stream__ = __arrow_c_array__ = forbidden
                __len__ = forbidden

            Proxy.__name__, Proxy.__module__ = name, "pyarrow.lib"
            def reject(source):
                try:
                    json_dumps(source)
                except TypeError as error:
                    assert "unsupported JSON input" in str(error)
                else:
                    raise AssertionError("impostor or obsolete source admitted")
                assert calls == []

            if warm:
                assert json_dumps(value) == expected
            native = vars(pa)[name]
            assert vars(pa.lib)[name] is native
            setattr(pa, name, Proxy)
            setattr(pa.lib, name, Proxy)
            reject(Proxy())
            reject(value)
            setattr(pa, name, native)
            setattr(pa.lib, name, native)
            assert json_dumps(value) == expected
            for owner in (pa, pa.lib):
                previous = vars(owner).get("__getattr__")
                owner.__getattr__ = forbidden
                delattr(owner, name)
                reject(value)
                setattr(owner, name, native)
                if previous is None:
                    del owner.__getattr__
                else:
                    owner.__getattr__ = previous
                assert json_dumps(value) == expected
            assert not calls

        for name in sys.argv[2:]:
            exercise(name)
    """, export, *(DUAL_EXPORTS if export == "warm" else (export,)))


@pytest.mark.parametrize("warm", [False, True])
def test_arrow_allocation_buffer_requires_native_dictionary_exports(warm: bool) -> None:
    pytest.importorskip("numpy")
    check_provider_script("""
        import sys
        import pyarrow as pa
        from sqlaero import json_dumps

        view = pa.array([10, 20]).to_numpy()
        assert not view.flags.writeable
        original = pa.Buffer
        reads = []
        def forbidden(name):
            reads.append(name)
            raise RuntimeError(name)

        if sys.argv[1] == "True":
            assert json_dumps(view) == b"[10,20]"
        pa.__getattr__ = pa.lib.__getattr__ = forbidden
        for owner in (pa, pa.lib, None):
            if owner is None:
                pa.Buffer = pa.lib.Buffer = type("Buffer", (), {"__module__": "pyarrow.lib"})
            else:
                del owner.Buffer
            try:
                json_dumps(view)
            except (BufferError, TypeError):
                pass
            else:
                raise AssertionError("missing Arrow owner proof")
            assert not reads
            pa.Buffer = pa.lib.Buffer = original
            assert json_dumps(view) == b"[10,20]"
    """, str(warm))


def test_arrow_array_metaclass_name_is_never_read() -> None:
    check_provider_script("""
        import pyarrow as pa
        from sqlaero import json_dumps

        calls = []
        class Meta(type):
            @property
            def __name__(cls):
                calls.append("name")
                return "Array"

        class Proxy(pa.Array, metaclass=Meta):
            def __arrow_c_array__(self):
                calls.append("export")
                raise AssertionError

        try:
            json_dumps(Proxy.__new__(Proxy))
        except TypeError:
            pass
        else:
            raise AssertionError("heap subclass admitted")
        assert calls == [], calls
    """)


@pytest.mark.parametrize("character", ["é", "中", "😀"])
def test_arrow_utf8_continuations_across_work_windows(character: str) -> None:
    for split in range(1, len(character.encode())):
        value = "a" * (256 * 1024 - split) + character + "尾"
        source = pa.array([value])
        assert json_dumps(source) == ('["' + value + '"]').encode()
        assert _sqlaero._escape_projection(source) == ("'" + value + "'",)


@pytest.mark.parametrize("nullable", [False, True])
@pytest.mark.parametrize("floating", [False, True])
def test_arrow_sliced_64bit_windows(nullable: bool, floating: bool) -> None:
    if floating:
        values: list[Any] = [-0.0, 0.5, math.nan, math.inf, -math.inf] * 133
        tokens = ["-0.0", "0.5", "null", "null", "null"] * 133
        sql = ["-0.0e0", "0.5e0", "NULL", "NULL", "NULL"] * 133
    else:
        values = [0, 2**64 - 1] * 333
        tokens = ["0", "18446744073709551615"] * 333
        sql = tokens.copy()
    if nullable:
        for index in (0, 255, 256, 510, 512, 600):
            values[index], tokens[index], sql[index] = None, "null", "NULL"
    dtype = pa.float64() if floating else pa.uint64()
    source = pa.array([7] + values + [8], type=dtype).slice(1, len(values))
    assert json_dumps(source) == ("[" + ",".join(tokens) + "]").encode()
    assert _sqlaero._escape_projection(source) == tuple(sql)
    if floating:
        with pytest.raises(ValueError, match="nonfinite"):
            json_dumps(source, allow_nan=False)


@pytest.mark.parametrize("dtype", [pa.decimal128(38, 2), pa.decimal256(76, 2)])
def test_decimal_vectors_retain_nested_and_encoded_values_after_timeout(dtype: Any) -> None:
    source = pa.array([Decimal("1.25"), None] * 100_000, type=dtype)
    with pytest.raises(_sqlaero.OperationalTimeoutError):
        _sqlaero._bind_sql("SELECT %s", source, timeout_ns=1)
    sliced = source.slice(1, 32)
    expected = ("NULL", "1.25") * 16
    assert _sqlaero._escape_projection(sliced) == expected
    assert _sqlaero._escape_projection(sliced.dictionary_encode()) == expected
    table = pa.table({"amount": sliced})
    assert _sqlaero._bind_sql("SELECT %s", table) == [
        b"\x03SELECT " + value.encode() for value in expected
    ]
    nested = pa.ListArray.from_arrays([0, 32], sliced)
    assert json_dumps(nested) == b"[[" + b",".join([b'null,"1.25"'] * 16) + b"]]"
