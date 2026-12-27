"""Public construction, preview, and execution of native SQL expressions."""

from datetime import date
from gc import collect
from time import gmtime
from typing import Any, NamedTuple, cast
from weakref import ref

import pytest
from sqlaero import Column, Connection, CustomEscape, JSON, json_dumps, sqlfunc, sqlintv
from sqlaero import _sqlaero  # pyright: ignore[reportPrivateUsage]
from sqlaero.errors import DataError, NotSupportedError, OperationalError
from tests._support.mysql_env import connection as connection, requires_mysql
from tests._support.providers import statement_counts


def test_expression_construction_checks_static_roles() -> None:
    assert sqlfunc.ABS.__module__ == "sqlaero.sqlfunc"
    assert sqlintv.DAY.__module__ == "sqlaero.sqlintv"
    interval_base = sqlintv.DAY.__base__
    assert interval_base is not None and interval_base.__base__ is sqlfunc.ABS.__base__
    assert not hasattr(sqlfunc, "SQLFunction")
    assert not hasattr(sqlintv, "SQLInterval")
    for name in ("DISTANCE", "VECTOR_DISTANCE"):
        assert name not in sqlfunc.__all__
        assert not hasattr(sqlfunc, name)
    with pytest.raises(TypeError):
        sqlfunc.ABS()  # type: ignore[call-arg]
    with pytest.raises(ValueError, match="EXTRACT.*unit"):
        cast(Any, sqlfunc.EXTRACT)("YEAR FROM 1", date(2026, 11, 27))
    with pytest.raises(TypeError, match="DATE_ADD.*interval"):
        sqlfunc.DATE_ADD(date(2026, 11, 27), "INTERVAL 2 DAY")  # type: ignore[arg-type]
    with pytest.raises(TypeError, match="ABS.*scalar"):
        cast(Any, sqlfunc.ABS)((1, 2))
    with pytest.raises(TypeError, match="ABS.*scalar"):
        cast(Any, sqlfunc.ABS)({"x": 1})


@pytest.mark.parametrize(("function", "args", "options", "parameter"), [
    ("EXTRACT", ("year", "2026-01-01"), {}, "unit"),
    ("GET_FORMAT", ("date", "ISO"), {}, "type"),
    ("TIMESTAMPADD", ("day", 1, "2026-01-01"), {}, "unit"),
    ("TRIM", ("a",), {"direction": "leading"}, "direction"),
    ("MATCH", ([Column("title")], "a"), {"mode": "in boolean mode"}, "mode"),
    ("GROUP_CONCAT", (1,), {"order_by": [(Column("x"), "desc")]}, "direction"),
    ("NTH_VALUE", (1, 1), {"from_position": "first"}, "from_position"),
    ("LAG", (1,), {"null_treatment": "respect nulls"}, "null_treatment"),
])
def test_keyword_case_is_significant(
    function: str, args: tuple[object, ...], options: dict[str, Any], parameter: str,
) -> None:
    with pytest.raises(ValueError, match=parameter):
        getattr(sqlfunc, function)(*args, **options)


class TupleRow(tuple[int, ...]):
    pass


def test_fixed_unary_expression_keeps_its_operand_and_allows_collection_of_a_cycle() -> None:
    class TrackedText(str):
        expression: object

    def make_cycle() -> "ref[TrackedText]":
        value = TrackedText("7")
        expression = sqlfunc.ABS(value)
        value.expression = expression
        owner = ref(value)
        del value
        assert owner() is not None
        return owner

    owner = make_cycle()
    collect()
    assert owner() is None


def test_two_operand_expression_keeps_both_operands_and_allows_cycle_collection() -> None:
    class TrackedText(str):
        expression: object

    def make_cycle() -> tuple[ref[TrackedText], ref[TrackedText]]:
        first = TrackedText("7")
        second = TrackedText("1")
        expression = sqlfunc.ROUND(first, second)
        first.expression = expression
        second.expression = expression
        owners = ref(first), ref(second)
        del first, second
        assert all(owner() is not None for owner in owners)
        return owners

    first, second = make_cycle()
    collect()
    assert first() is None
    assert second() is None


@pytest.mark.parametrize(
    "row",
    [
        TupleRow((1, 2)),
        {"x": 1}.keys(),
        {"x": 1}.values(),
        {"x": 1}.items(),
    ],
)
def test_known_row_operands_fail_before_any_converter_runs(row: object) -> None:
    seen: list[int] = []

    def convert(value: int) -> str:
        seen.append(value)
        return str(value)

    with pytest.raises(TypeError, match="CONCAT argument 2 requires one scalar"):
        cast(Any, sqlfunc.CONCAT)(CustomEscape(7, convert), row)
    assert seen == []


def test_namedtuple_is_a_row_in_a_scalar_operand() -> None:
    class Row(NamedTuple):
        x: int
        y: int

    with pytest.raises(TypeError, match="ABS.*scalar"):
        cast(Any, sqlfunc.ABS)(Row(1, 2))


def test_struct_time_is_still_a_scalar_operand() -> None:
    timestamp = gmtime(0)
    expression = sqlfunc.CONCAT("value ", timestamp)
    bind = _sqlaero._bind_sql  # pyright: ignore[reportPrivateUsage]
    assert bind("SELECT %s", expression) == [b"\x03SELECT CONCAT('value ','1970-01-01 00:00:00')"]


def test_variadic_constructor_keeps_argument_order_and_releases_rejected_values() -> None:
    bind = _sqlaero._bind_sql  # pyright: ignore[reportPrivateUsage]
    assert bind("SELECT %s", sqlfunc.CONCAT("first", "second")) == [b"\x03SELECT CONCAT('first','second')"]
    count = 16_385
    tail = (7,) * count
    expression = sqlfunc.CONCAT("first", *tail, "last")
    assert bind("SELECT %s", expression) == [b"\x03SELECT CONCAT('first'" + b",7" * count + b",'last')"]

    class TrackedText(str):
        pass

    def reject() -> "ref[TrackedText]":
        first = TrackedText("first")
        owner = ref(first)
        with pytest.raises(TypeError, match=f"CONCAT argument {count + 2} requires one scalar"):
            cast(Any, sqlfunc.CONCAT)(first, *tail, (1, 2))
        return owner

    owner = reject()
    collect()
    assert owner() is None


def test_expression_bytes_count_toward_the_complete_packet() -> None:
    query = "SELECT %s"
    expression = sqlfunc.ABS(-7)
    request = b"\x03SELECT ABS(-7)"
    bind = _sqlaero._bind_sql  # pyright: ignore[reportPrivateUsage]
    assert bind(query, expression, limit=len(request)) == [request]
    with pytest.raises(OperationalError) as caught:
        bind(query, expression, limit=len(request) - 1)
    assert caught.value.code == 65538


@requires_mysql
def test_expression_depth_is_bounded_by_the_existing_traversal(connection: Connection) -> None:
    expression: object = -7
    for _ in range(65):
        expression = sqlfunc.ABS(expression)
    assert isinstance(expression, sqlfunc.ABS)
    with pytest.raises(DataError, match="64 active"):
        connection.escape(expression)


@requires_mysql
def test_public_expression_escape_preview_and_execution(connection: Connection) -> None:
    day = date(2026, 11, 27)
    absolute = sqlfunc.ABS(-7)
    year = sqlfunc.EXTRACT("YEAR", day)
    interval = sqlintv.DAY(sqlfunc.ABS(-2))
    shifted = sqlfunc.DATE_ADD(day, interval)
    assert connection.escape(absolute) == "ABS(-7)"
    assert connection.escape(sqlintv.DAY(2)) == "INTERVAL 2 DAY"
    assert connection.escape(interval) == "INTERVAL ABS(-2) DAY"
    assert connection.escape(JSON({"x": 7})) == "'{\\\"x\\\":7}'"
    assert json_dumps({"x": 7}) == b'{"x":7}'

    with connection.cursor() as cursor:
        args = (absolute, year, shifted, "ABS(-7)", "O'Brien")
        assert cursor.mogrify("SELECT %s,%s,%s,%s,%s", args) == (
            "SELECT ABS(-7),EXTRACT(YEAR FROM '2026-11-27'),"
            "DATE_ADD('2026-11-27',INTERVAL ABS(-2) DAY),'ABS(-7)','O\\'Brien'"
        )
        cursor.execute("SELECT %s,%s,%s,%s,%s", args)
        assert cursor.fetchone() == (7, 2026, "2026-11-29", "ABS(-7)", "O'Brien")
        cursor.execute("SELECT %s", (sqlfunc.DATE_ADD(sqlfunc.DATE(day), sqlintv.DAY(2)),))
        assert cursor.fetchone() == (date(2026, 11, 29),)


@requires_mysql
def test_expression_is_reusable_in_both_string_modes(connection: Connection) -> None:
    original = "A'B\\C"
    expression = sqlfunc.EXTRACT("YEAR", date(2026, 11, 27))
    with connection.cursor() as cursor:
        for mode in ("", "NO_BACKSLASH_ESCAPES"):
            cursor.execute("SET SESSION sql_mode=%s", (mode,))
            cursor.execute("SELECT %s, %s", (expression, original))
            assert cursor.fetchone() == (2026, original)


@requires_mysql
def test_prepared_previews_expression_but_rejects_native_parameter(connection: Connection) -> None:
    with connection.cursor(prepared=True) as cursor:
        absolute = sqlfunc.ABS(-7)
        before = statement_counts(connection)
        assert cursor.mogrify("SELECT %s", (absolute,)) == "SELECT ABS(-7)"
        assert statement_counts(connection) == before
        with pytest.raises(NotSupportedError):
            cursor.execute("SELECT %s", (absolute,))
        assert statement_counts(connection) == before
        cursor.execute("SELECT ABS(%s)", (-7,))
        assert cursor.fetchone() == (7,)


@pytest.mark.parametrize(("function", "args", "options", "position"), [
    ("REGEXP_REPLACE", ("a", "b", "c"), {"occurrence": list[object]()}, 5),
    ("REGEXP_INSTR", ("a", "b"), {"match_type": list[object]()}, 6),
    ("EXPORT_SET", (1, "a", "b"), {"number_of_bits": list[object]()}, 5),
    ("SOURCE_POS_WAIT", ("f", 1), {"channel": list[object]()}, 4),
    ("MATCH", ([Column("x")] * 4, Column("other")), {}, 2),
    ("EXTRACT", ("YEAR", list[object]()), {}, 2),
    ("GET_FORMAT", ("DATE", list[object]()), {}, 2),
    ("TIMESTAMPADD", ("DAY", list[object](), 1), {}, 2),
    ("TIMESTAMPADD", ("DAY", 1, list[object]()), {}, 3),
    ("TIMESTAMPDIFF", ("DAY", list[object](), 1), {}, 2),
    ("TIMESTAMPDIFF", ("DAY", 1, list[object]()), {}, 3),
    ("JSON_SEARCH", ("{}", "one", "x", None, "$", list[object]()), {}, 6),
    ("TRIM", (1,), {"remove": list[object]()}, 2),
    ("LEAD", (1,), {"default": list[object]()}, 3),
    ("CONVERT", (list[object](),), {"using": "invalid"}, 1),
    ("CHAR", (1, 2, list[object]()), {"using": "invalid"}, 3),
    ("JSON_SET", ("{}", "$", 1, list[object]()), {}, 4),
])
def test_role_uses_public_argument_position(
    function: str, args: tuple[object, ...], options: dict[str, Any], position: int,
) -> None:
    with pytest.raises(TypeError, match=rf"\b{function}\b.*\bargument {position}\b"):
        getattr(sqlfunc, function)(*args, **options)


@pytest.mark.parametrize(("function", "args", "options", "parameter"), [
    ("MATCH", ([Column("x")] * 4 + ["bad"], "a"), {}, "columns"),
    ("GROUP_CONCAT", (1,), {"order_by": [(Column("x"), "ASC")] * 4 + [("bad", "ASC")]}, "order_by"),
])
def test_nested_identifiers_use_public_collection_names(
    function: str, args: tuple[object, ...], options: dict[str, Any], parameter: str,
) -> None:
    with pytest.raises(TypeError, match=parameter) as error:
        getattr(sqlfunc, function)(*args, **options)
    assert "argument 5" not in str(error.value)
