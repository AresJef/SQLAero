"""Identifiers are explicit operands of expressions that accept column references."""

from decimal import Decimal
from importlib import import_module
from typing import Any, cast

import pytest
from sqlaero import Column, Connection, sqlfunc
from sqlaero.errors import InterfaceError, OperationalError
from tests._support.mysql_env import connection as connection, requires_mysql
from tests._support.native import plan


def test_column_checks_components_and_sum_option() -> None:
    with pytest.raises(ValueError, match="name"):
        getattr(import_module("sqlaero"), "Column")("", database="shop")
    with pytest.raises(TypeError, match="database"):
        getattr(import_module("sqlaero"), "Column")("price", database=1)
    with pytest.raises(ValueError, match="nonempty"):
        Column("")
    with pytest.raises(ValueError, match="NUL"):
        Column("pri\0ce")
    with pytest.raises(ValueError, match="table"):
        cast(Any, Column)("price", database="shop")
    with pytest.raises(TypeError, match="distinct"):
        sqlfunc.SUM(Column("price"), distinct=1)  # type: ignore[arg-type]


def test_reused_column_is_encoded_and_limited_in_each_request_context() -> None:
    expression = sqlfunc.SUM(Column("é`total", table="réceipts"))
    utf8 = "\x03SELECT SUM(`réceipts`.`é``total`)".encode()
    latin1 = "\x03SELECT SUM(`réceipts`.`é``total`)".encode("latin1")
    assert plan("SELECT %s", [expression, expression], many=True, change_charset="latin1") == [
        (utf8, 0, 1, False), (latin1, 1, 2, True),
    ]
    assert plan("SELECT %s", expression, limit=len(utf8)) == [(utf8, 0, 1, True)]
    with pytest.raises(OperationalError):
        plan("SELECT %s", expression, limit=len(utf8) - 1)


@requires_mysql
def test_column_segments_are_quoted_and_original_strings_remain_data(
    connection: Connection,
) -> None:
    assert connection.escape(sqlfunc.SUM("price")) == "SUM('price')"
    assert connection.escape(sqlfunc.SUM(Column("a.b"))) == "SUM(`a.b`)"
    assert connection.escape(sqlfunc.SUM(Column("b", table="a", database="shop"))) == (
        "SUM(`shop`.`a`.`b`)"
    )
    assert connection.escape(sqlfunc.SUM(Column("a`b"))) == "SUM(`a``b`)"
    with connection.cursor() as cursor:
        query = "WITH amounts AS (SELECT 3 AS price UNION ALL SELECT 4 UNION ALL SELECT 4) SELECT %s FROM amounts"
        cursor.execute(query, sqlfunc.SUM(Column("price")))
        assert cursor.fetchone() == (Decimal("11"),)
        cursor.execute(query, sqlfunc.SUM(Column("price"), distinct=True))
        assert cursor.fetchone() == (Decimal("7"),)
        expression = sqlfunc.SUM(Column("price"))
        preview = cursor.mogrify(query, expression)
        cursor.close()
        assert cursor.mogrify(query, expression) == preview
        with pytest.raises(InterfaceError):
            cursor.execute(query, expression)
