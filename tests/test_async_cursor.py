"""Cross-family selectors and delivery against both owned servers."""

import asyncio
from collections.abc import AsyncIterator
from importlib.util import find_spec
import inspect
from pathlib import Path
from typing import Any, cast

import pytest
from sqlaero import (
    ArrowCursor, AsyncArrowCursor, AsyncCursor, AsyncDictCursor, AsyncPandasCursor,
    AsyncPolarsCursor, AsyncSSArrowCursor, AsyncSSCursor, AsyncSSDictCursor,
    AsyncSSPandasCursor, AsyncSSPolarsCursor, Cursor, CustomEscape, DictCursor,
    PandasCursor, PolarsCursor, SSArrowCursor, SSCursor, SSDictCursor, SSPandasCursor,
    SSPolarsCursor, aconnect,
)
from sqlaero.errors import InterfaceBusyError, OperationalError, SQLAeroErrorCode
from test_callproc_cursor import Routines, routines as routines
from test_local_infile import load_sql, local_server as local_server
from test_pool import options
from test_public_connection import live, requires_mysql

pytestmark = requires_mysql
FAMILIES = (
    ((Cursor, SSCursor), (AsyncCursor, AsyncSSCursor), None),
    ((DictCursor, SSDictCursor), (AsyncDictCursor, AsyncSSDictCursor), None),
    ((ArrowCursor, SSArrowCursor), (AsyncArrowCursor, AsyncSSArrowCursor), "pyarrow"),
    ((PandasCursor, SSPandasCursor), (AsyncPandasCursor, AsyncSSPandasCursor), "pyarrow"),
    ((PolarsCursor, SSPolarsCursor), (AsyncPolarsCursor, AsyncSSPolarsCursor), "polars"),
)


@pytest.mark.parametrize("label", ["84", "97"])
def test_cursor_families(label: str) -> None:
    async def run(sync: Any) -> None:
        async with aconnect(options(label)) as conn:
            db: Any = conn
            for regular, asynchronous, provider in FAMILIES:
                for pair in (regular, asynchronous):
                    for index, factory in enumerate(pair):
                        for override in (None, False, True):
                            target = index if override is None else int(override)
                            with sync.cursor(factory, streaming=override) as row:
                                assert type(row) is regular[target]
                            async with db.cursor(factory, streaming=override) as cur:
                                assert type(cur) is asynchronous[target]
                for kind in asynchronous:
                    async with db.cursor(kind) as cur:
                        if provider and find_spec(provider) is None:
                            with pytest.raises(ModuleNotFoundError) as missing:
                                await cur.execute("SELECT 1")
                            assert missing.value.name == provider
                            continue
                        await cur.execute("SELECT 7 AS n UNION ALL SELECT 8")
                        properties = {k: getattr(cur, k) for k, v in vars(kind).items()
                                      if inspect.isgetsetdescriptor(v) and not k.startswith("_")}
                        assert len(properties) == 22 and not properties["closed"]
                        result = await cur.fetchall()
                        if kind in (AsyncArrowCursor, AsyncSSArrowCursor):
                            assert result.to_pylist() == [{"n": 7}, {"n": 8}]
                        elif kind in (AsyncPandasCursor, AsyncSSPandasCursor):
                            assert result["n"].tolist() == [7, 8]
                        elif kind in (AsyncPolarsCursor, AsyncSSPolarsCursor):
                            assert result.rows() == [(7,), (8,)]
                        elif kind in (AsyncDictCursor, AsyncSSDictCursor):
                            assert result == ({"n": 7}, {"n": 8})
                        else:
                            assert result == ((7,), (8,))

    with live(label) as sync:
        asyncio.run(run(sync))


@pytest.mark.parametrize("label", ["84", "97"])
def test_cursor_lifetime_and_cache(label: str) -> None:
    async def run() -> None:
        conn = await aconnect(options(label, statement_cache_size=2))
        cur = conn.cursor()
        assert cur.mogrify("SELECT %s", (7,)) == "SELECT 7"
        for n in (7, 8):
            async with conn.cursor(prepared=True) as prepared:
                await prepared.execute("SELECT %s", (n,))
                assert await prepared.fetchone() == (n,)
        await cur.execute("SHOW SESSION STATUS WHERE Variable_name IN "
                          "('Com_stmt_prepare','Com_stmt_reprepare','Com_stmt_execute','Com_stmt_close')")
        counts = {str(name): int(str(value)) for name, value in await cur.fetchall()}
        assert counts["Com_stmt_prepare"] - counts["Com_stmt_reprepare"] == 1
        assert counts["Com_stmt_execute"] == 2 and counts["Com_stmt_close"] == 0
        await cur.execute("SELECT 1 UNION ALL SELECT 2; SELECT 3")
        await cur.scroll(1)
        assert await cur.fetchone() == (2,)
        assert await cur.nextset() is True
        stream = conn.cursor(streaming=True)
        await stream.execute("SELECT 4 UNION ALL SELECT 5")
        with pytest.raises(InterfaceBusyError) as busy:
            await conn.ping()
        assert busy.value.code == 65546
        await conn.close()
        assert stream.closed
        assert await cur.fetchall() == ((3,),)
        assert await cur.nextset() is None

    asyncio.run(run())


@pytest.mark.parametrize("label", ["84", "97"])
def test_stream_pause_resume(label: str) -> None:
    async def run() -> None:
        async with aconnect(options(label, result_memory_limit=32768)) as conn:
            async with conn.cursor(streaming=True) as cur:
                await cur.execute("WITH RECURSIVE t(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM t "
                                  "WHERE n<220) SELECT n,REPEAT('x',2048) FROM t ORDER BY n")
                with pytest.raises(OperationalError) as paused:
                    await cur.fetchall()
                assert paused.value.code == SQLAeroErrorCode.RESOURCE_LIMIT
                assert [row async for row in cur] == [(n, "x" * 2048) for n in range(1, 221)]
            assert await conn.ping()

    asyncio.run(run())


@pytest.mark.parametrize("label", ["84", "97"])
def test_multi_batch_callbacks(label: str) -> None:
    async def run() -> None:
        async with aconnect(options(label, max_allowed_packet=1048576)) as conn:
            cur = conn.cursor()
            await cur.execute("CREATE TEMPORARY TABLE items (v MEDIUMTEXT)")
            calls: list[int] = []

            def render(n: int) -> str:
                calls.append(n)
                return "'" + str(n) * 610000 + "'"

            async def invalid(n: int) -> str:
                calls.append(n)
                return str(n)

            async def rows() -> AsyncIterator[int]:
                yield 1

            with pytest.raises(TypeError):
                await cur.execute("DO %s", (CustomEscape(9, cast(Any, invalid)),))
            with pytest.raises(TypeError, match="AsyncIterable"):
                await cur.executemany("DO %s", cast(Any, rows()))
            args = [(CustomEscape(i, render),) for i in range(3)]
            assert await cur.executemany("INSERT INTO items VALUES (%s)", args) == 3
            assert calls == [0, 1, 2] and cur.batch_row_count == 3
            await cur.execute("SELECT LEFT(v,1), LENGTH(v) FROM items ORDER BY 1")
            assert await cur.fetchall() == (("0", 610000), ("1", 610000), ("2", 610000))

    asyncio.run(run())


@pytest.mark.parametrize("prepared", [False, True])
@pytest.mark.parametrize("streaming", [False, True])
def test_call_outputs(routines: Routines, prepared: bool, streaming: bool) -> None:
    async def run() -> None:
        async with aconnect(options(routines.label)) as conn:
            async with conn.cursor(prepared=prepared, streaming=streaming) as cur:
                await cur.callproc(routines.names["adjust"], (5, None, 10),
                                   parameter_modes=("IN", "OUT", "INOUT"))
                if streaming:
                    assert cur.call_output_params is None
                assert await cur.fetchall() == ((5,),)
                assert await cur.nextset()
                assert await cur.fetchall() == ((11,),)
                if streaming:
                    assert cur.call_output_params is None
                assert await cur.nextset() is True
                assert cur.description is None
                expected = None if streaming and not prepared else {1: 10, 2: 11}
                assert cur.call_output_params == expected
                assert await cur.nextset() is None
                assert cur.call_output_params == {1: 10, 2: 11}

    asyncio.run(run())


def test_local_sources(local_server: str, tmp_path: Path) -> None:
    async def run() -> None:
        async with aconnect(options(local_server, local_infile=True)) as conn:
            cur = conn.cursor()
            await cur.execute("CREATE TEMPORARY TABLE local_rows (id INT, txt VARCHAR(10))")
            path = tmp_path / "rows.tsv"
            path.write_bytes(b"1\tone\n")
            for source in (memoryview(b""), bytearray()):
                with pytest.raises(TypeError):
                    await cur.load_local(load_sql(), cast(Any, source), ("label",))
            assert await cur.load_local(load_sql(), path, ("label",)) == 1
            assert await cur.load_local(load_sql(), b"2\ttwo\n", ("label",)) == 1
            await cur.execute("SELECT * FROM local_rows ORDER BY id")
            assert await cur.fetchall() == ((1, "one"), (2, "two"))

    asyncio.run(run())
