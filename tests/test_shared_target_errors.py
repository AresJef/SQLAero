"""Target resource failures keep the same typed client error through codecs."""

# pyright: reportPrivateUsage=false
import os
from collections.abc import Callable, Sequence
from typing import Any


import pytest

from sqlaero import Cursor, DictCursor, SSCursor, SSDictCursor, _sqlaero, json_dumps
from sqlaero.errors import OperationalError, SQLAeroErrorCode
from test_public_connection import live, requires_mysql


@pytest.mark.parametrize(("missing", "coordinates", "diagnostic"), [
    pytest.param(3, "args[0]", [], id="comma"),
    pytest.param(2, "args[0][50]", ["failed escape input: int 2"], id="integer"),
    pytest.param(1, "args[0]", [], id="close"),
])
def test_native_range_packet_failure_keeps_exact_position(
    missing: int, coordinates: str, diagnostic: list[str],
) -> None:
    sql = "SELECT %s"
    source = range(102, 0, -2)
    expected = b"\x03SELECT (" + b",".join(str(value).encode() for value in source) + b")"
    limit = len(expected) - missing
    with pytest.raises(OperationalError) as caught:
        _sqlaero._bind_sql(sql, (source,), limit=limit)
    assert caught.value.code == SQLAeroErrorCode.RESOURCE_LIMIT
    assert caught.value.args == (
        f"MySQL logical message requires {limit + 1} bytes, exceeding the {limit}-byte limit",
    )
    assert getattr(caught.value, "__notes__", []) == [
        *diagnostic, f"while binding {coordinates}; current request was not sent",
    ]
    assert _sqlaero._bind_sql(sql, (source,), limit=len(expected)) == [expected]


@pytest.mark.parametrize("source", ["oversized", "中文", type("ActualText", (str,), {})("oversized")])
def test_scalar_text_capacity_preserves_the_resource_error_class_and_code(source: Any) -> None:
    with pytest.raises(OperationalError) as caught:
        _sqlaero._encode_scalar(source, limit=1)
    assert caught.value.code == SQLAeroErrorCode.RESOURCE_LIMIT
    assert caught.value.is_server_error is False
    assert _sqlaero._encode_scalar("ok") == b"'ok'"


@requires_mysql
@pytest.mark.parametrize("label", ["84", "97"])
@pytest.mark.parametrize("kind", [Cursor, DictCursor, SSCursor, SSDictCursor])
def test_public_text_expansion_limit_is_a_resource_error_before_any_request(label: str, kind: type[Cursor] | type[DictCursor] | type[SSCursor] | type[SSDictCursor]) -> None:
    # The lower bound fits 2KiB. Actual SQL quoting expands it beyond 2KiB.
    source = "'" * 1500
    with live(label, max_allowed_packet="2KB") as connection:
        with connection.cursor() as setup:
            setup.execute("SET SESSION sql_mode=''")
            setup.execute("CREATE TEMPORARY TABLE resource_boundary (value TEXT)")
        with connection.cursor(kind) as current:
            current.execute("SELECT 41 AS value UNION ALL SELECT 42")
            columns = current.columns
            literal = "'" + "\\'" * 1500 + "'"
            # Escape is a fragment; mogrify plans actual requests and therefore
            # retains the request capacity bound without executing those SQLs.
            assert connection.escape(source) == literal
            with pytest.raises(OperationalError) as preview_error:
                current.mogrify("SELECT %s", (source,))
            assert preview_error.value.code == SQLAeroErrorCode.RESOURCE_LIMIT
            assert preview_error.value.is_server_error is False
            assert current.columns is columns
            expected = ({"value": 41}, {"value": 42}) if kind in (DictCursor, SSDictCursor) else ((41,), (42,))
            assert current.fetchall() == expected
            with pytest.raises(OperationalError) as caught:
                current.execute("INSERT INTO resource_boundary VALUES (%s)", (source,))
            assert caught.value.code == SQLAeroErrorCode.RESOURCE_LIMIT
            assert caught.value.is_server_error is False
        with connection.cursor() as observer:
            observer.execute("SELECT COUNT(*) FROM resource_boundary")
            assert observer.fetchone() == (0,)
            observer.execute("SELECT 42")
            assert observer.fetchone() == (42,)


def _primitive_vector(provider: str) -> tuple[Any, Sequence[object], int]:
    if provider == "arrow":
        pa = pytest.importorskip("pyarrow")
        values = [True] * 1100 + [None, False]
        return pa.chunked_array([values[:17], values[17:]], type=pa.bool_()), values, 1
    if provider == "polars":
        pl = pytest.importorskip("polars")
        values = [7] * 1100 + [None, 8]
        return pl.concat([pl.Series(values[:17]), pl.Series(values[17:])], rechunk=False), values, 1
    pd = pytest.importorskip("pandas")
    if provider == "pandas-bool":
        values = [True] * 1100 + [None, False]
        return pd.Series(values, dtype="boolean"), values, 1
    values = [17.5] * 1100 + [None, 8.5]
    return pd.Series(values, dtype="Float32"), values, 6


@pytest.mark.parametrize("provider", ["arrow", "polars", "pandas", "pandas-bool"])
@pytest.mark.parametrize("entry", ["thin", "84", "97"])
def test_primitive_block_resource_diagnostics(provider: str, entry: str) -> None:
    if entry != "thin" and "SQLAERO_TEST_MYSQL_ROOT" not in os.environ:
        pytest.skip("requires explicitly selected owned MySQL fixtures")
    vector, values, width = _primitive_vector(provider)
    sql = "SELECT 1 WHERE 7 IN %s"
    assert json_dumps(vector) == json_dumps(values)
    assert _sqlaero._bind_sql(sql, (vector,)) == _sqlaero._bind_sql(sql, (values,))

    prefix = sql.index("%s") + 2  # COM_QUERY byte and opening row parenthesis.
    index = (2048 - prefix) // (width + 1)

    def verify(bind: Callable[[Any], object]) -> None:
        with pytest.raises(OperationalError) as reference:
            bind(values)
        with pytest.raises(OperationalError) as caught:
            bind(vector)
        expected, actual = reference.value, caught.value
        assert actual.code == expected.code == SQLAeroErrorCode.RESOURCE_LIMIT
        assert str(actual) == str(expected)
        assert actual.__notes__ == [
            f"failed escape input: {type(vector).__name__} (value preview omitted)",
            f"while binding args[0][{index}]; current request was not sent",
        ]

    if entry == "thin":
        verify(lambda value: _sqlaero._bind_sql(sql, (value,), limit=2048))
    else:
        with live(entry, max_allowed_packet="2KB") as connection, connection.cursor() as cursor:
            verify(lambda value: cursor.mogrify(sql, (value,)))


@requires_mysql
@pytest.mark.parametrize("label", ["84", "97"])
@pytest.mark.parametrize("charset", ["utf8mb4", "gbk", "sjis", "big5", "latin1", "utf8mb3"])
@pytest.mark.parametrize("no_backslash", [False, True])
def test_native_label_resource_diagnostics_and_rollback(
    label: str, charset: str, no_backslash: bool,
) -> None:
    pa = pytest.importorskip("pyarrow")
    pd = pytest.importorskip("pandas")
    text = (("é" if charset == "latin1" else "中") + "'\\") * 2
    plain = pa.array([text] * 500)
    dictionary = pa.DictionaryArray.from_arrays(pa.array([0] * 500), plain.slice(0, 1))
    categorical = pd.Categorical.from_codes(
        [0] * 500, categories=pd.Index(pd.array([text], dtype="string[pyarrow]")),
    )
    sql = "INSERT INTO r1_packet_labels SELECT 9 WHERE %s IS NOT NULL"
    mode = "NO_BACKSLASH_ESCAPES" if no_backslash else ""
    [encoded] = _sqlaero._bind_sql("SELECT %s", (text,), charset=charset, no_backslash=no_backslash)
    width = len(encoded) - len(b"\x03SELECT ")
    with live(label, charset=charset, max_allowed_packet="2KB") as connection, connection.cursor() as cursor:
        cursor.execute("SET SESSION sql_mode=%s", (mode,))
        cursor.execute("CREATE TEMPORARY TABLE r1_packet_labels (value INT)")
        cursor.execute("INSERT INTO r1_packet_labels VALUES (41),(42)")
        prefix = sql.index("%s") + 2  # COM_QUERY byte and opening row parenthesis.
        index, remainder = divmod(2048 - prefix, width + 1)
        assert remainder < width
        required = prefix + index * (width + 1) + width

        with pytest.raises(OperationalError) as reference:
            cursor.execute(sql, (plain,))
        for source in (dictionary, categorical):
            with pytest.raises(OperationalError) as caught:
                cursor.execute(sql, (source,))
            error = caught.value
            assert error.code == SQLAeroErrorCode.RESOURCE_LIMIT
            if source is dictionary:
                assert str(error) == (
                    f"Client Error [65538]: MySQL logical message requires {required} bytes, "
                    "exceeding the 2048-byte limit"
                )
            else:
                assert str(error) == str(reference.value)
            assert error.__notes__ == [
                f"failed escape input: {type(source).__name__} (value preview omitted)",
                f"while binding args[0][{index}]; current request was not sent",
            ]
            cursor.execute("SELECT value FROM r1_packet_labels ORDER BY value")
            assert cursor.fetchall() == ((41,), (42,))
