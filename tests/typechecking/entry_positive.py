"""Public entry points accept each supported operand role and overload family."""

from typing import assert_type

from sqlaero import AsyncCursor, Column, ColumnInfo, Columns, Compression, Cursor, JSON, SSL, sqlfunc, sqlintv, sqltype
from sqlaero.retry import Retry, RetryRule, retry
from sqlaero.typing import EscapeInput


async def accepted(cursor: Cursor, asynchronous: AsyncCursor, row: EscapeInput, columns: Columns) -> None:
    assert_type(columns[:], tuple[ColumnInfo, ...])
    assert_type(columns[0], ColumnInfo)
    assert_type(columns["id"], ColumnInfo)
    cursor.callproc("p", row)
    await asynchronous.callproc("p", row)
    SSL(mode="VERIFY_IDENTITY")
    Compression(algorithms="uncompressed")
    types = RetryRule(error_types=[ValueError])
    codes = RetryRule(error_codes=[65536])
    both = RetryRule(error_types=ValueError, error_codes=65536)
    assert_type(Retry(types, codes, both), Retry)
    retry(types)
    column = Column("id", table="t", database="db")
    sqlfunc.DEFAULT(column)
    sqlfunc.MATCH([column], "text")
    sqlfunc.DATE_ADD(column, sqlintv.DAY(sqlfunc.ABS(1)))
    sqlfunc.LAG(column)
    sqlfunc.LEAD(column, 2, None)
    sqlfunc.COUNT()
    sqlfunc.COUNT(column, distinct=True)
    sqlfunc.COUNT(column, 2, distinct=True)
    sqlfunc.CAST(1, sqltype.DATETIME, at_utc=True)
    sqlfunc.CONVERT(1, sqltype.DECIMAL(9, 2))
    sqlfunc.CONVERT("text", using="utf8mb4")
    sqlfunc.JSON_SEARCH(JSON({}), "one", "x", None, "$.id")
    sqlfunc.ST_GeomFromText("POINT(0 0)", 0, "axis-order=long-lat")
