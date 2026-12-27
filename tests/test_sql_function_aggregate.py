"""Verify supported aggregate and window function bodies on both MySQL servers."""

from collections.abc import Callable
from datetime import datetime
from importlib import import_module
from inspect import signature
import gc
import json
from typing import Any, Literal, cast

import pytest
from sqlaero import Column, Connection, CustomEscape, sqlfunc
from sqlaero.typing import EscapeInput
from tests._support.mysql_env import connection as connection, requires_mysql
from tests._support.providers import text_command_count


@requires_mysql
def test_aggregate_functions_match_native(connection: Connection) -> None:
    cases: tuple[tuple[EscapeInput, str], ...] = (
        (sqlfunc.ANY_VALUE(Column("x")), "ANY_VALUE(x)"),
        (sqlfunc.AVG(Column("x"), distinct=True), "AVG(DISTINCT x)"),
        (sqlfunc.BIT_AND(Column("x")), "BIT_AND(x)"),
        (sqlfunc.BIT_OR(Column("x")), "BIT_OR(x)"),
        (sqlfunc.BIT_XOR(Column("x")), "BIT_XOR(x)"),
        (sqlfunc.COUNT(), "COUNT(*)"),
        (sqlfunc.GROUP_CONCAT(Column("x"), order_by=[(Column("id"), "ASC")]), "GROUP_CONCAT(x ORDER BY id)"),
        (sqlfunc.GROUPING(Column("x")), "GROUPING(x)"),
        (sqlfunc.JSON_ARRAYAGG(Column("id")), "JSON_ARRAYAGG(id)"),
        (sqlfunc.JSON_OBJECTAGG(Column("label"), Column("x")), "JSON_OBJECTAGG(label,x)"),
        (sqlfunc.MAX(Column("x"), distinct=True), "MAX(DISTINCT x)"),
        (sqlfunc.MIN(Column("x"), distinct=True), "MIN(DISTINCT x)"),
        (sqlfunc.STDDEV_POP(Column("x")), "STDDEV_POP(x)"),
        (sqlfunc.STDDEV_SAMP(Column("x")), "STDDEV_SAMP(x)"),
        (sqlfunc.SUM(Column("x"), distinct=True), "SUM(DISTINCT x)"),
        (sqlfunc.VAR_POP(Column("x")), "VAR_POP(x)"),
        (sqlfunc.VAR_SAMP(Column("x")), "VAR_SAMP(x)"),
    )
    assert len({type(expr).__name__ for expr, _ in cases}) == 17
    with connection.cursor() as cursor:
        cursor.execute("CREATE TEMPORARY TABLE sqlaero_agg (id INT, x INT, label CHAR(1))")
        cursor.execute("INSERT INTO sqlaero_agg VALUES (1,2,'a'), (2,2,'b'), (3,5,'c')")
        for expr, native in cases:
            name = type(expr).__name__
            assert type(expr).__base__ is sqlfunc.ABS.__base__
            assert name in sqlfunc.__all__ and type(expr).__doc__
            assert str(connection.escape(expr)).startswith(f"{name}(")
            suffix = " GROUP BY x WITH ROLLUP" if name == "GROUPING" else ""
            cursor.execute(f"SELECT %s,{native} FROM sqlaero_agg{suffix}", expr)
            rows = cursor.fetchall()
            assert rows and all(row[0] == row[1] for row in rows)


@requires_mysql
def test_count_group_concat_and_column_order(connection: Connection) -> None:
    with connection.cursor() as cursor:
        cursor.execute(
            "CREATE TEMPORARY TABLE sqlaero_orders (order_no VARCHAR(9), paid_at DATETIME, "
            "amount INT, `paid.at` INT)"
        )
        cursor.executemany(
            "INSERT INTO sqlaero_orders VALUES (%s,%s,%s,%s)",
            [
                ("A17", datetime(2026, 11, 27, 10), 3, 1),
                ("B04", datetime(2026, 11, 27, 9), 3, 2),
                ("C09", datetime(2026, 11, 27, 11), None, 3),
            ],
        )
        expr = sqlfunc.GROUP_CONCAT(
            Column("order_no"), order_by=[(Column("paid_at"), "ASC")], separator=", ",
        )
        assert str(connection.escape(expr)) == "GROUP_CONCAT(`order_no` ORDER BY `paid_at` ASC SEPARATOR ', ')"
        cursor.execute("SELECT %s,%s,%s,%s,%s FROM sqlaero_orders", (
            expr, sqlfunc.COUNT(), sqlfunc.COUNT("*"), sqlfunc.COUNT(Column("amount")),
            sqlfunc.COUNT(Column("order_no"), Column("amount"), distinct=True),
        ))
        assert cursor.fetchone() == ("B04, A17, C09", 3, 3, 2, 2)
        expr = sqlfunc.GROUP_CONCAT(
            Column("order_no"), distinct=True,
            order_by=[(Column("amount"), "DESC"), (Column("paid.at", table="sqlaero_orders"), "DESC")],
            separator="' ",
        )
        cursor.execute("SET sql_mode='NO_BACKSLASH_ESCAPES'")
        assert str(connection.escape(expr)) == (
            "GROUP_CONCAT(DISTINCT `order_no` ORDER BY `amount` DESC,"
            "`sqlaero_orders`.`paid.at` DESC SEPARATOR ''' ')"
        )
        cursor.execute("SELECT %s FROM sqlaero_orders", expr)
        assert cursor.fetchone() == ("B04' A17' C09",)


def test_group_and_window_static_errors() -> None:
    with pytest.raises(TypeError, match="COUNT"):
        cast(Any, sqlfunc.COUNT)(1, 2)
    with pytest.raises(TypeError, match="COUNT"):
        cast(Any, sqlfunc.COUNT)(distinct=True)
    with pytest.raises(ValueError, match="direction"):
        cast(Any, sqlfunc.GROUP_CONCAT)(Column("order_no"), order_by=[(Column("paid_at"), "sideways")])
    with pytest.raises(TypeError, match="Column"):
        sqlfunc.GROUP_CONCAT(Column("order_no"), order_by=[("paid_at", "DESC")])  # type: ignore[arg-type]
    seen: list[int] = []
    raw = CustomEscape(1, lambda value: seen.append(value) or "'text'")
    with pytest.raises(TypeError):
        sqlfunc.GROUP_CONCAT(Column("order_no"), separator=raw)  # type: ignore[arg-type]
    assert not seen
    assert signature(sqlfunc.GROUP_CONCAT).parameters.keys() == {
        "value", "values", "distinct", "order_by", "separator",
    }
    for constructor in (sqlfunc.LAG, sqlfunc.LEAD):
        with pytest.raises(ValueError, match="offset"):
            constructor(1, -1)
        with pytest.raises(TypeError, match="offset"):
            cast(Any, constructor)(1, default=0)
        with pytest.raises(TypeError, match="offset"):
            constructor(1, None)  # type: ignore[arg-type]
    with pytest.raises(ValueError, match="position"):
        sqlfunc.NTH_VALUE(1, 0)
    with pytest.raises(ValueError, match="buckets"):
        sqlfunc.NTILE(0)
    with pytest.raises(ValueError, match="null_treatment"):
        cast(Any, sqlfunc.FIRST_VALUE)(1, null_treatment="IGNORE NULLS")


@requires_mysql
def test_window_functions_match_native(connection: Connection) -> None:
    cases: tuple[tuple[EscapeInput, str], ...] = (
        (sqlfunc.CUME_DIST(), "CUME_DIST()"),
        (sqlfunc.DENSE_RANK(), "DENSE_RANK()"),
        (sqlfunc.FIRST_VALUE(Column("n"), null_treatment="RESPECT NULLS"), "FIRST_VALUE(n) RESPECT NULLS"),
        (sqlfunc.LAG(Column("n"), 1, -1), "LAG(n,1,-1)"),
        (sqlfunc.LAST_VALUE(Column("n")), "LAST_VALUE(n)"),
        (sqlfunc.LEAD(Column("n"), 0, None), "LEAD(n,0,NULL)"),
        (sqlfunc.NTH_VALUE(Column("n"), 2, from_position="FIRST"), "NTH_VALUE(n,2) FROM FIRST"),
        (sqlfunc.NTILE(2), "NTILE(2)"),
        (sqlfunc.PERCENT_RANK(), "PERCENT_RANK()"),
        (sqlfunc.RANK(), "RANK()"),
        (sqlfunc.ROW_NUMBER(), "ROW_NUMBER()"),
    )
    assert len({type(expr).__name__ for expr, _ in cases}) == 11
    with connection.cursor() as cursor:
        cursor.execute("CREATE TEMPORARY TABLE sqlaero_window (id INT, n INT)")
        cursor.execute("INSERT INTO sqlaero_window VALUES (1,2), (2,NULL), (3,5)")
        for expr, native in cases:
            name = type(expr).__name__
            assert type(expr).__base__ is sqlfunc.ABS.__base__
            assert name in sqlfunc.__all__ and type(expr).__doc__
            assert str(connection.escape(expr)).startswith(f"{name}(")
            cursor.execute(
                f"SELECT %s OVER ordered, {native} OVER ordered FROM sqlaero_window "
                "WINDOW ordered AS (ORDER BY id) ORDER BY id",
                expr,
            )
            rows = cursor.fetchall()
            assert len(rows) == 3 and all(row[0] == row[1] for row in rows)


@requires_mysql
@pytest.mark.parametrize(("name", "argument", "minimum", "expected"), (
    ("LAG", "offset", 0, None),
    ("LEAD", "offset", 0, None),
    ("NTH_VALUE", "position", 1, None),
    ("NTILE", "buckets", 1, 1),
))
def test_window_integer_limits(
    connection: Connection, name: str, argument: str, minimum: int, expected: int | None,
    record_property: Callable[[str, object], None],
) -> None:
    builders: dict[str, Callable[[int], EscapeInput]] = {
        "LAG": lambda limit: sqlfunc.LAG(1, limit),
        "LEAD": lambda limit: sqlfunc.LEAD(1, limit),
        "NTH_VALUE": lambda limit: sqlfunc.NTH_VALUE(1, limit),
        "NTILE": sqlfunc.NTILE,
    }
    build = builders[name]
    maximum = 2**63 - 1
    parameters = str(maximum) if name == "NTILE" else f"1,{maximum}"
    native = f"{name}({parameters}) OVER ()"
    with connection.cursor() as cursor:
        preview = cursor.mogrify("SELECT %s OVER ()", build(maximum))
        assert preview == f"SELECT {native}"
        cursor.execute(f"SELECT %s OVER (), {native}", build(maximum))
        row = cursor.fetchone()
        assert row == (expected, expected)

        before = text_command_count(connection, "Com_select")
        assert build(minimum) is not None
        for limit in (maximum + 1, minimum - 1, -1):
            with pytest.raises(ValueError, match=rf"{name} {argument}.*{minimum}\.\.={maximum}"):
                build(limit)
        with pytest.raises(TypeError, match=f"{name} {argument}"):
            build(True)
        calls: list[int] = []
        if name == "LAG":
            def convert(value: int) -> str:
                calls.append(value)
                return "1"

            with pytest.raises(ValueError, match="LAG offset"):
                sqlfunc.LAG(CustomEscape(1, convert), maximum + 1)
            assert calls == []
        sent = text_command_count(connection, "Com_select") - before
        assert sent == 0
        record_property("f3_observed", json.dumps({
            "mysql": connection.server_version, "function": name, "minimum": minimum, "maximum": maximum,
            "preview": preview, "result_with_native_control": row, "overflow_Com_select_delta": sent,
            "overflow_callbacks": calls if name == "LAG" else None,
        }))


@requires_mysql
def test_group_concat_large_recipe_keeps_value_and_order_positions(connection: Connection) -> None:
    value_count = 16_385
    order_count = 16_385
    keys: list[tuple[Column, Literal["ASC", "DESC"]]] = [(Column("k", table="t"), "DESC")]
    keys *= order_count
    expression = sqlfunc.GROUP_CONCAT(
        "first", *(1,) * value_count, distinct=True, order_by=keys, separator="|",
    )
    expected = (
        "GROUP_CONCAT(DISTINCT 'first'" + ",1" * value_count + " ORDER BY "
        + ",".join(["`t`.`k` DESC"] * order_count) + " SEPARATOR '|')"
    )
    assert connection.escape(expression) == expected
    with connection.cursor(prepared=True) as cursor:
        assert cursor.mogrify("SELECT %s", expression) == "SELECT " + expected


@pytest.mark.parametrize("distinct", [False, True])
def test_distinct_aggregates_hold_the_operand_directly(distinct: bool) -> None:
    value = int("1701")
    for constructor in (sqlfunc.AVG, sqlfunc.MAX, sqlfunc.MIN, sqlfunc.SUM, sqlfunc.ST_Collect):
        references = gc.get_referents(constructor(value, distinct=distinct))
        assert len(references) == 1 and references[0] is value


@requires_mysql
@pytest.mark.parametrize("distinct", [False, True])
def test_distinct_aggregate_text_and_prepared_preview(connection: Connection, distinct: bool) -> None:
    modifier = "DISTINCT " if distinct else ""
    with connection.cursor(prepared=True) as cursor:
        for constructor in (sqlfunc.AVG, sqlfunc.MAX, sqlfunc.MIN, sqlfunc.SUM):
            expression = constructor(1701, distinct=distinct)
            sql = f"{constructor.__name__}({modifier}1701)"
            assert connection.escape(expression) == sql
            assert cursor.mogrify("SELECT %s", expression) == "SELECT " + sql


def test_small_operand_branches_hold_values_directly() -> None:
    column = Column("title")
    cases: tuple[tuple[EscapeInput, list[object]], ...] = (
        (sqlfunc.COUNT(1701), [1701]),
        (sqlfunc.COUNT(1701, 1702, distinct=True), [1701, 1702]),
        (sqlfunc.LAG(1701), [1701]),
        (sqlfunc.LAG(1701, 2), [1701, 2]),
        (sqlfunc.LEAD(1701, null_treatment="RESPECT NULLS"), [1701]),
        (sqlfunc.LEAD(1701, 2, null_treatment="RESPECT NULLS"), [1701, 2]),
        (sqlfunc.TIMESTAMP("2024-01-01"), ["2024-01-01"]),
        (sqlfunc.TIMESTAMP("2024-01-01", "01:00:00"), ["2024-01-01", "01:00:00"]),
        (sqlfunc.CONCAT("a"), ["a"]),
        (sqlfunc.CONCAT("a", "b"), ["a", "b"]),
        (sqlfunc.CHAR(65, using="utf8mb4"), [65]),
        (sqlfunc.CHAR(65, 66), [65, 66]),
        (sqlfunc.GROUP_CONCAT("a"), ["a"]),
        (sqlfunc.GROUP_CONCAT("a", separator="|"), ["a", "|"]),
        (sqlfunc.MATCH([column], "term"), [column, "term"]),
        (sqlfunc.JSON_VALUE("{}", "$.k"), ["{}", "$.k"]),
        (sqlfunc.JSON_ARRAY(1), [1]),
        (sqlfunc.JSON_OBJECT("key", "value"), ["key", "value"]),
        (sqlfunc.GeometryCollection(column), [column]),
    )
    for expression, values in cases:
        references = gc.get_referents(expression)
        assert sorted(map(id, references)) == sorted(map(id, values)), type(expression).__name__


def test_window_integer_and_bounded_keyword_contracts() -> None:
    escape = getattr(import_module("sqlaero._sqlaero"), "_escape_projection")

    class Word(str):
        def __len__(self) -> int:
            raise AssertionError("subclass length")

        def __str__(self) -> str:
            raise AssertionError("subclass conversion")

    class IndexOnly:
        def __index__(self) -> int:
            raise AssertionError("integer literals do not invoke conversion hooks")

    for empty in (list[object](), ()):
        with pytest.raises(ValueError, match="order_by"):
            sqlfunc.GROUP_CONCAT(1, order_by=cast(Any, empty), separator=cast(Any, 1))
    with pytest.raises(ValueError, match="offset"):
        cast(Any, sqlfunc.LAG)(1, -1, null_treatment="bad")
    with pytest.raises(ValueError, match="null_treatment"):
        cast(Any, sqlfunc.LEAD)(1, default=0, null_treatment="bad")
    for value in (1, 2**63 - 1):
        assert sqlfunc.NTILE(value) is not None
    assert sqlfunc.LAG(1, 0) is not None
    for value in (-1, 0, 2**63, 2**128):
        with pytest.raises(ValueError, match="buckets"):
            sqlfunc.NTILE(value)
    for invalid in (True, IndexOnly()):
        with pytest.raises(TypeError, match="integer literal"):
            sqlfunc.NTILE(cast(Any, invalid))
    expression = sqlfunc.LAG(1, null_treatment=cast(Any, Word("RESPECT NULLS")))
    assert escape(expression) == "LAG(1) RESPECT NULLS"
    for word in ("respect nulls", "ReSpEcT Nulls", "", "😀", "界" * 200_000):
        with pytest.raises(ValueError, match="null_treatment"):
            sqlfunc.LAG(1, null_treatment=cast(Any, Word(word)))
    with pytest.raises(UnicodeEncodeError) as error:
        sqlfunc.LAG(1, null_treatment=cast(Any, Word("界" * 65535 + "\ud800\ud801" + "界" * 65536)))
    assert (error.value.start, error.value.end) == (65535, 65537)
