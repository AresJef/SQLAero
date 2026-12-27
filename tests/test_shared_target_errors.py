"""Target resource failures keep the same typed client error through codecs."""

# pyright: reportPrivateUsage=false
import os
from collections.abc import Callable, Sequence
from typing import Any


import pytest

from sqlaero import Cursor, DictCursor, SSCursor, SSDictCursor, _sqlaero, json_dumps
from sqlaero.errors import OperationalError, SQLAeroErrorCode
from tests._support.mysql_env import live, requires_mysql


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
    pd = pytest.importorskip("pandas")
    if provider == "pandas-bool":
        values = [True] * 1100 + [None, False]
        return pd.Series(values, dtype="boolean"), values, 1
    values = [17.5] * 1100 + [None, 8.5]
    return pd.Series(values, dtype="Float32"), values, 6


@pytest.mark.optional_provider
@pytest.mark.parametrize("provider", ["pandas", "pandas-bool"])
@pytest.mark.parametrize("entry", ["thin", pytest.param("84", marks=pytest.mark.mysql),
                                    pytest.param("97", marks=pytest.mark.mysql)])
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


@pytest.mark.parametrize("length", [63, 64, 65, 4096])
def test_unsupported_class_name_is_bounded_without_conversion_hooks(length: int) -> None:
    calls: list[str] = []

    class Name(str):
        def __str__(self) -> str:
            calls.append("str")
            raise AssertionError("class name must use base Unicode storage")

    raw = "a\n" + "😀" * (length - 2)
    unsupported = type("Original", (), {})
    unsupported.__name__ = Name(raw)
    with pytest.raises(TypeError) as caught:
        _sqlaero._bind_sql("SELECT %s", (unsupported(),))
    expected = "a\\n" + "😀" * (min(length, 64) - 2)
    assert caught.value.args == (f"unsupported exact escape type: {expected}",)
    assert caught.value.__notes__[0] == f"failed escape input: {expected} (value preview omitted)"
    assert calls == []
