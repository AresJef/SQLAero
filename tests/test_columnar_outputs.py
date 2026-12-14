"""Live columnar contracts across both wire encodings and all six cursors."""

from datetime import date, datetime, time, timedelta
from decimal import Decimal
from importlib import import_module
from socket import socket
from typing import Any
from uuid import uuid4

import pytest
import sqlaero
from sqlaero.errors import DataError, InterfaceError, NotSupportedError, SQLAeroErrorCode
from test_public_connection import live, requires_mysql
from test_buffered_reader import column

BACKENDS = ("Arrow", "Pandas", "Polars")
pytestmark = [requires_mysql, pytest.mark.parametrize("label", ["84", "97"]),
              pytest.mark.parametrize("prepared", [False, True]),
              pytest.mark.parametrize("backend", BACKENDS)]


def provider(backend: str) -> Any:
    if backend == "Polars":
        return pytest.importorskip("polars")
    arrow = pytest.importorskip("pyarrow")
    return arrow if backend == "Arrow" else pytest.importorskip("pandas")


def kind(backend: str, streaming: bool) -> Any:
    return getattr(sqlaero, ("SS" if streaming else "") + backend + "Cursor")


def rows(batch: Any, backend: str) -> list[tuple[Any, ...]]:
    module = provider(backend)
    if backend == "Arrow":
        assert type(batch) is module.Table
        assert all(field.nullable for field in batch.schema)
        return list(zip(*(col.to_pylist() for col in batch.columns), strict=True))
    assert type(batch) is module.DataFrame
    if backend == "Polars":
        return batch.rows()
    assert isinstance(batch.index, module.RangeIndex)
    assert (batch.index.start, batch.index.stop, batch.index.step) == (0, len(batch), 1)
    assert all(isinstance(dtype, module.ArrowDtype) for dtype in batch.dtypes)
    return list(zip(*(col.array.__arrow_array__().to_pylist()
                      for _, col in batch.items()), strict=True))


def schema(batch: Any, backend: str) -> tuple[tuple[str, ...], list[Any]]:
    if backend == "Arrow":
        return tuple(batch.column_names), batch.schema.types
    if backend == "Pandas":
        return tuple(batch.columns), [dtype.pyarrow_dtype for dtype in batch.dtypes]
    return tuple(batch.columns), batch.dtypes


def test_fetch(label: str, prepared: bool, backend: str) -> None:
    module = provider(backend)
    selector = module.Table if backend == "Arrow" else module.DataFrame
    with live(label) as conn:
        db: Any = conn
        with db.cursor() as plain:
            assert plain.arraysize == 1
        with db.cursor(selector) as default:
            assert type(default) is kind(backend, False)
        for factory in (db.cursor, db.transaction):
            for bad in (type("Derived", (selector,), {}), type(selector.__name__, (), {}),
                        selector.from_arrays([], names=[]) if backend == "Arrow" else selector()):
                with pytest.raises(TypeError):
                    factory(bad)
        for streaming in (False, True):
            expected = kind(backend, streaming)
            for factory in (db.cursor, db.transaction):
                for choice in (selector, kind(backend, not streaming)):
                    with factory(choice, streaming=streaming, prepared=prepared) as cur:
                        assert type(cur) is expected and cur.prepared is prepared
                        assert cur.arraysize == 10_000
            assert "10_000" in expected.__doc__
            for word in ("10_000", "1", "result_memory_limit"):
                assert word in expected.arraysize.__doc__
            for method in (expected.fetchmany, expected.__iter__, expected.__next__):
                assert "arraysize" in method.__doc__
            with db.cursor(expected, prepared=prepared) as cur:
                for fetch in (cur.fetchone, cur.fetchmany, cur.fetchall):
                    with pytest.raises(InterfaceError) as error:
                        fetch()
                    assert error.value.code == SQLAeroErrorCode.SESSION_STATE
                cur.arraysize = 2
                sql = "SELECT 1 AS x UNION ALL SELECT 2 UNION ALL SELECT 3 UNION ALL SELECT 4"
                cur.execute(sql)
                empty = cur.fetchmany(0)
                assert rows(empty, backend) == []
                frozen = schema(empty, backend)
                assert frozen[0] == ("x",)
                for batch, values in ((cur.fetchone(), [1]), (cur.fetchmany(None), [2, 3]),
                                      (cur.fetchall(), [4])):
                    assert rows(batch, backend) == [(v,) for v in values]
                    assert schema(batch, backend) == frozen
                for zero in (False, True):
                    if zero:
                        cur.execute(f"SELECT * FROM ({sql}) t WHERE 1=0")
                    assert cur.fetchone() is None
                    for batch in (cur.fetchmany(3), cur.fetchall()):
                        assert rows(batch, backend) == [] and schema(batch, backend) == frozen
                cur.execute(sql)
                cur.scroll(1)
                assert [rows(chunk, backend) for chunk in cur] == [[(2,), (3,)], [(4,)]]
                with pytest.raises(StopIteration):
                    next(cur)
                if not streaming:
                    cur.scroll(0, mode="absolute")
                    assert rows(cur.fetchone(), backend) == [(1,)]
                cur.execute("SELECT 1 AS a, 2 AS a, 3 AS ``")
                assert cur.columns.names == ("a", "a", "")
                batch = cur.fetchall()
                names, _ = schema(batch, backend)
                assert names == cur.columns.keys and len(set(names)) == 3 and names[-1] == ""
                assert rows(batch, backend) == [(1, 2, 3)]


def test_nextset(label: str, prepared: bool, backend: str) -> None:
    provider(backend)
    name = "sets_" + uuid4().hex
    with live(label) as conn, conn.cursor() as ddl:
        ddl.execute(f"CREATE PROCEDURE {name}() BEGIN SELECT 1 AS a; SELECT 'x' AS b; END")
        try:
            db: Any = conn
            for streaming in (False, True):
                with db.cursor(kind(backend, streaming), prepared=prepared) as cur:
                    cur.callproc(name)
                    first = cur.fetchall()
                    assert rows(first, backend) == [(1,)]
                    assert cur.nextset() is True
                    second = cur.fetchall()
                    assert rows(second, backend) == [("x",)]
                    assert schema(first, backend)[0] == ("a",)
                    assert schema(second, backend)[0] == ("b",)
                    assert schema(first, backend)[1] != schema(second, backend)[1]
                    while cur.nextset():
                        assert cur.description is None
        finally:
            ddl.execute(f"DROP PROCEDURE {name}")


def expected_types(backend: str, decoded: bool) -> list[Any]:
    if backend == "Polars":
        pl = provider(backend)
        return [pl.Int8, pl.UInt8, pl.Int16, pl.UInt16, pl.Int32, pl.UInt32, pl.Int32,
                pl.UInt32, pl.Int64, pl.UInt64, pl.UInt16, pl.Float32, pl.Float64,
                pl.Decimal(38, 2) if decoded else pl.Float64, pl.Date, pl.Datetime("us"),
                pl.Datetime("us"), pl.Duration("us") if decoded else pl.Time,
                pl.UInt64 if decoded else pl.Binary, pl.List(pl.String) if decoded else pl.String,
                pl.String, pl.String, pl.String, pl.Binary, pl.Null]
    pa = provider("Arrow")
    return [pa.int8(), pa.uint8(), pa.int16(), pa.uint16(), pa.int32(), pa.uint32(),
            pa.int32(), pa.uint32(), pa.int64(), pa.uint64(), pa.uint16(), pa.float32(),
            pa.float64(), pa.decimal128(38, 2) if decoded else pa.float64(), pa.date32(),
            pa.timestamp("us"), pa.timestamp("us"), pa.duration("us") if decoded else pa.time64("us"),
            pa.uint64() if decoded else pa.binary(),
            pa.list_(pa.field("item", pa.string(), nullable=False)) if decoded else pa.string(),
            pa.string(), pa.string(), pa.string(), pa.binary(), pa.null()]


def test_mapping(label: str, prepared: bool, backend: str) -> None:
    provider(backend)
    with live(label) as conn, conn.cursor() as ddl:
        db: Any = conn
        ddl.execute("""CREATE TEMPORARY TABLE vals (
            a TINYINT,b TINYINT UNSIGNED,c SMALLINT,d SMALLINT UNSIGNED,e MEDIUMINT,
            f MEDIUMINT UNSIGNED,g INT,h INT UNSIGNED,i BIGINT,j BIGINT UNSIGNED,
            k YEAR,l FLOAT,m DOUBLE,n DECIMAL(38,2),o DATE,p DATETIME(6),q TIMESTAMP(6) NULL,
            r TIME(6),s BIT(9),t SET('a','b'),u ENUM('x'),v JSON,w TEXT,y BLOB)""")
        ddl.execute("""INSERT INTO vals VALUES
            (-128,255,-32768,65535,-8388608,16777215,-2147483648,4294967295,
             -9223372036854775808,18446744073709551615,2024,1.25,2.5,123.25,'2024-02-29',
             '2024-02-29 11:22:33.123456','2024-02-29 11:22:33.123456','12:34:56.123456',
             b'100000001','a,b','x','[1]','雪',X'00FF')""")
        ddl.execute("INSERT INTO vals (t) VALUES (''), (NULL)")
        stamp = datetime(2024, 2, 29, 11, 22, 33, 123456)
        sql = "SELECT vals.*, NULL AS z FROM vals ORDER BY a IS NULL, t IS NULL"
        for streaming in (False, True):
            for decoded in (False, True):
                with db.cursor(kind(backend, streaming), prepared=prepared) as cur:
                    for option in ("use_decimal", "use_timedelta", "decode_bit", "decode_set"):
                        setattr(cur, option, decoded)
                    cur.execute(sql)
                    for option in ("use_decimal", "use_timedelta", "decode_bit", "decode_set"):
                        setattr(cur, option, not decoded)
                    expected = (-128, 255, -32768, 65535, -8388608, 16777215, -2147483648,
                                4294967295, -(2**63), 2**64 - 1, 2024, 1.25, 2.5,
                                Decimal("123.25") if decoded else 123.25, date(2024, 2, 29),
                                stamp, stamp, timedelta(seconds=45296, microseconds=123456)
                                if decoded else time(12, 34, 56, 123456),
                                257 if decoded else b"\x01\x01", ["a", "b"] if decoded else "a,b",
                                "x", "[1]", "雪", b"\x00\xff", None)
                    for value in (expected, (None,) * 19 + (list[str]() if decoded else "",) + (None,) * 5,
                                  (None,) * 25):
                        batch = cur.fetchone()
                        assert schema(batch, backend)[1] == expected_types(backend, decoded)
                        assert rows(batch, backend) == [value]
                    assert cur.fetchone() is None


def test_precision(label: str, prepared: bool, backend: str) -> None:
    provider(backend)
    # A rejected streaming header may retire its still-unread response.
    # Give each result its own connection, including the no-row case.
    for empty in (True, False):
        with live(label, use_decimal=True) as stream_conn:
            stream_db: Any = stream_conn
            with stream_db.cursor(kind(backend, True), prepared=prepared) as stream:
                sql = "SELECT CAST(7 AS DECIMAL(65,30)) AS amount" + (" WHERE 1=0" if empty else "")
                if backend == "Polars":
                    with pytest.raises(NotSupportedError) as rejected:
                        stream.execute(sql)
                    assert rejected.value.code == SQLAeroErrorCode.OUTPUT_UNSUPPORTED
                else:
                    stream.execute(sql)
                    batch = stream.fetchall()
                    assert schema(batch, backend)[1] == [provider("Arrow").decimal256(65, 30)]
                    assert rows(batch, backend) == ([] if empty else [(Decimal(7),)])

    with live(label, use_decimal=True) as conn, conn.cursor() as ddl:
        db: Any = conn
        ddl.execute("CREATE TEMPORARY TABLE wide (i BIGINT, d DECIMAL(65,30), n DECIMAL(65,0))")
        ddl.execute("INSERT INTO wide VALUES (7, 12345678901234567890.123456789012345678901234567890, 9)")
        for expr, precision, scale, value in (
            ("d", 65, 30, Decimal("12345678901234567890.123456789012345678901234567890")),
            ("SUM(i)", 41, 0, Decimal(7)), ("n + 0", 66, 0, Decimal(9)),
            ("CAST(n AS DECIMAL(39,0))", 39, 0, Decimal(9)),
            # 9.7 caps this aggregate metadata at 65. 8.4 reports 65 + 22.
            ("SUM(n)", 87 if label == "84" else 65, 0, Decimal(9)),
        ):
            for empty in (True, False):
                sql = f"SELECT {expr} AS amount FROM wide" + (" LIMIT 0" if empty else "")
                with db.cursor(kind(backend, False), prepared=prepared) as cur:
                    if backend == "Polars" or precision > 76:
                        with pytest.raises(NotSupportedError) as failure:
                            cur.execute(sql)
                        assert failure.value.code == SQLAeroErrorCode.OUTPUT_UNSUPPORTED == 65556
                    else:
                        cur.execute(sql)
                        batch = cur.fetchall()
                        assert schema(batch, backend)[1] == [provider("Arrow").decimal256(precision, scale)]
                        assert rows(batch, backend) == ([] if empty else [(value,)])
                    cur.use_decimal = False
                    cur.execute(sql)
                    batch = cur.fetchall()
                    assert schema(batch, backend)[1] == [expected_types(backend, False)[12]]
                    assert rows(batch, backend) == ([] if empty else [(float(value),)])


def test_invalid_content(label: str, prepared: bool, backend: str) -> None:
    provider(backend)
    with live(label, decode_date_strict=False, decode_text_strict=False) as conn:
        db: Any = conn
        with db.cursor(kind(backend, False), prepared=prepared) as cur:
            cur.execute("SET sql_mode=''")
            for literal, hours in (("-12:00:00", -12), ("36:00:00", 36)):
                cur.use_timedelta = True
                cur.execute(f"SELECT TIME('{literal}')")
                assert rows(cur.fetchone(), backend) == [(timedelta(hours=hours),)]
                cur.use_timedelta = False
                cur.execute(f"SELECT TIME('{literal}')")
                with pytest.raises(DataError) as bad_time:
                    cur.fetchone()
                assert bad_time.value.code == SQLAeroErrorCode.DECODE_CONTENT
            cur.execute("SELECT CAST('0000-00-00' AS DATE)")
            with pytest.raises(DataError) as bad_date:
                cur.fetchone()
            assert bad_date.value.code == SQLAeroErrorCode.DECODE_CONTENT
            assert "row 0, column 0" in str(bad_date.value.__notes__)

    # The servers reject malformed introducer literals with ER_INVALID_CHARACTER_STRING.
    # Use the existing packet peer to deliver an actual invalid field to the decoder.
    wire = import_module("test_streaming_state_machine")

    def script(peer: socket) -> None:
        field = column("bad", 253, 255)
        if prepared:
            assert wire._request(peer) == b"\x16SELECT ?"
            wire._send(peer, [b"\x00" + wire._STATEMENT + b"\x01\x00\x01\x00\x00\x00\x00",
                              column("param"), field])
            assert wire._request(peer).startswith(b"\x17" + wire._STATEMENT)
            wire._send(peer, [b"\x01", field, b"\x00\x00\x03A\xffB", b"\xfe" + wire._ok()[1:]])
            assert wire._request(peer) == b"\x19" + wire._STATEMENT
        else:
            assert wire._request(peer) == b"\x03SELECT 1"
            wire._send(peer, wire._rows([field], [(b"A\xffB",)]))
        assert wire._request(peer) == b"\x01"

    with wire._connection(script) as peer_db:
        db = peer_db
        with db.cursor(kind(backend, False), prepared=prepared) as cur:
            cur.decode_text_strict = False
            cur.execute("SELECT %s", (1,))
            with pytest.raises(UnicodeDecodeError) as text:
                cur.fetchall()
            assert "row 0, column 0" in str(text.value.__notes__)
