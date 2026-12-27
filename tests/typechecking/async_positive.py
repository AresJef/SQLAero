"""Static consumers of the synchronous and asyncio APIs."""

import json
from collections.abc import Mapping
from typing import Any, Literal, NoReturn, assert_type

import sqlaero as sa
from sqlaero.retry import Retry, RetryAttempt, RetryRule, retry
from sqlaero.typing import EscapeInput


@retry(RetryRule(error_types=ValueError))
def label(key: int, *, prefix: str) -> str:
    return f"{prefix}{key}"


@retry(RetryRule(error_types=ValueError))
def parse(text: str) -> Any:
    return json.loads(text)


@retry(RetryRule(error_types=ValueError))
def fail() -> NoReturn:
    raise RuntimeError("failed")


def sync_results() -> int:
    assert_type(label(42, prefix="id"), str)
    value = parse('{"answer": 42}')
    assert_type(value, Any)
    return value["answer"]


def stops() -> NoReturn:
    fail()


@retry(RetryRule(error_types=ValueError))
async def lookup(key: int, *, prefix: str) -> str:
    return f"{prefix}{key}"


async def connections(options: sa.ConnectOptions) -> None:
    configured = options.replace(ssl=sa.SSL(mode="REQUIRED"), compression=("zstd", "zlib"))
    assert_type(await sa.aconnect(configured), sa.AsyncConnection)
    conn = await sa.aconnect(options)
    assert_type(conn, sa.AsyncConnection)
    await conn.close()
    async with sa.aconnect(options) as opened:
        assert_type(opened, sa.AsyncConnection)
    async with sa.aconnect(
        user="user", password=None, host="localhost", port=3306, database=None,
        unix_socket=None, ssl=None, server_public_key=None, compression=None,
        multi_statements=True, local_infile=False, charset=None, collation=None,
        autocommit=True, sql_mode=None, init_sql=None, connect_timeout=10,
        read_timeout=None, write_timeout=None, operation_timeout=None, tcp_keepalive=60,
        net_read_timeout=None, net_write_timeout=None, wait_timeout=None,
        innodb_lock_wait_timeout=None, decode_json=False, decode_geometry=False,
        decode_vector=False, decode_set=False, decode_bit=False, use_decimal=True,
        use_timedelta=True, decode_text_strict=True, decode_date_strict=True,
        max_allowed_packet="64MB", max_received_packet="64MB", result_memory_limit="256MB",
        total_result_memory_limit="512MB", statement_cache_size=64,
    ) as configured:
        assert_type(configured, sa.AsyncConnection)


async def configure(conn: sa.AsyncConnection) -> None:
    assert_type(conn.close_scheduled, bool)
    assert_type(conn.closed, bool)
    assert_type(conn.server_version, str)
    assert_type(conn.connection_id, int)
    assert_type(conn.tls_info, sa.TLSInfo | None)
    assert_type(conn.compression, sa.Compression | None)
    assert_type(conn.multi_statements, bool)
    assert_type(conn.local_infile, bool)
    assert_type(conn.net_read_timeout, int)
    assert_type(conn.net_write_timeout, int)
    assert_type(conn.wait_timeout, int)
    assert_type(conn.innodb_lock_wait_timeout, int)
    assert_type(conn.autocommit, bool)
    assert_type(conn.connect_timeout, int | float | None)
    assert_type(conn.read_timeout, int | float | None)
    conn.read_timeout = None
    assert_type(conn.write_timeout, int | float | None)
    conn.write_timeout = None
    assert_type(conn.operation_timeout, int | float | None)
    conn.operation_timeout = None
    assert_type(conn.tcp_keepalive, int | None)
    assert_type(conn.max_allowed_packet, int)
    assert_type(conn.max_received_packet, int)
    assert_type(conn.result_memory_limit, int)
    assert_type(conn.statement_cache_size, int)
    assert_type(conn.total_result_memory_limit, int)
    assert_type(conn.decode_json, bool)
    conn.decode_json = True
    assert_type(conn.decode_geometry, bool)
    conn.decode_geometry = True
    assert_type(conn.decode_vector, bool)
    conn.decode_vector = True
    assert_type(conn.decode_set, bool)
    conn.decode_set = True
    assert_type(conn.decode_bit, bool)
    conn.decode_bit = True
    assert_type(conn.use_decimal, bool)
    conn.use_decimal = True
    assert_type(conn.use_timedelta, bool)
    conn.use_timedelta = True
    assert_type(conn.decode_text_strict, bool)
    conn.decode_text_strict = True
    assert_type(conn.decode_date_strict, bool)
    conn.decode_date_strict = True
    assert_type(conn.escape(1), str | tuple[str, ...] | list[str | tuple[str, ...]])
    assert_type(conn.schedule_close(), None)
    assert_type(await conn.ping(), bool)
    assert_type(await conn.show_warnings(), tuple[tuple[str, int, str], ...])
    await conn.set_autocommit(False)
    await conn.set_multi_statements(False)
    await conn.set_net_read_timeout(20)
    await conn.set_net_write_timeout(20)
    await conn.set_wait_timeout(60)
    await conn.set_innodb_lock_wait_timeout(10)
    await conn.begin()
    await conn.create_savepoint("step")
    await conn.rollback_to_savepoint("step")
    await conn.release_savepoint("step")
    await conn.commit()
    await conn.rollback()
    async with conn as same:
        assert_type(same, sa.AsyncConnection)


async def rows(cur: sa.AsyncCursor) -> None:
    assert_type(cur.prepared, bool)
    assert_type(cur.batch_row_count, int | None)
    assert_type(cur.call_output_params, Mapping[int, Any] | None)
    assert_type(cur.closed, bool)
    assert_type(cur.arraysize, int)
    cur.arraysize = 10
    assert_type(cur.rowcount, int)
    assert_type(cur.row_count, int | None)
    assert_type(cur.affected_rows, int | None)
    assert_type(cur.lastrowid, int | None)
    assert_type(cur.last_row_id, int | None)
    assert_type(cur.warning_count, int | None)
    assert_type(cur.columns, sa.Columns)
    assert_type(cur.description, tuple[tuple[str, int, None, None, int | None, int | None, bool], ...] | None)
    assert_type(cur.decode_json, bool)
    cur.decode_json = True
    assert_type(cur.decode_geometry, bool)
    cur.decode_geometry = True
    assert_type(cur.decode_vector, bool)
    cur.decode_vector = True
    assert_type(cur.decode_set, bool)
    cur.decode_set = True
    assert_type(cur.decode_bit, bool)
    cur.decode_bit = True
    assert_type(cur.use_decimal, bool)
    cur.use_decimal = True
    assert_type(cur.use_timedelta, bool)
    cur.use_timedelta = True
    assert_type(cur.decode_text_strict, bool)
    cur.decode_text_strict = True
    assert_type(cur.decode_date_strict, bool)
    cur.decode_date_strict = True
    assert_type(cur.mogrify("SELECT 1"), str | list[str])
    assert_type(await cur.execute("SELECT 1"), int)
    assert_type(await cur.executemany("SELECT %s", [(1,)]), int)
    assert_type(await cur.callproc("report"), int)
    assert_type(await cur.load_local("LOAD DATA LOCAL INFILE 'x' INTO TABLE t", b"x"), int)
    assert_type(await cur.nextset(), Literal[True] | None)
    await cur.scroll(1)
    assert_type(await cur.scroll(0, mode="absolute"), None)
    assert_type(await cur.callproc("adjust", (1, None, 2), parameter_modes=["IN", "OUT", "INOUT"]), int)
    assert_type(await cur.fetchone(), tuple[object, ...] | None)
    assert_type(await cur.fetchmany(10), tuple[tuple[object, ...], ...])
    assert_type(await cur.fetchall(), tuple[tuple[object, ...], ...])
    async for row in cur:
        assert_type(row, tuple[object, ...])
    await cur.close()


async def selectors(sync: sa.Connection, conn: sa.AsyncConnection, streaming: bool) -> None:
    assert_type(conn.cursor(dict), sa.AsyncDictCursor)
    assert_type(conn.cursor(tuple), sa.AsyncCursor)
    assert_type(conn.cursor(sa.DictCursor, streaming=True), sa.AsyncSSDictCursor)
    assert_type(conn.cursor(sa.SSDictCursor, streaming=False), sa.AsyncDictCursor)
    assert_type(conn.cursor(sa.DictCursor, streaming=streaming), sa.AsyncDictCursor | sa.AsyncSSDictCursor)
    assert_type(sync.cursor(sa.AsyncCursor), sa.Cursor)
    assert_type(conn.cursor(sa.Cursor), sa.AsyncCursor)
    with sync.transaction(sa.AsyncCursor) as sync_Cursor:
        assert_type(sync_Cursor, sa.Cursor)
    async with conn.transaction(sa.Cursor) as async_Cursor:
        assert_type(async_Cursor, sa.AsyncCursor)
    assert_type(sync.cursor(sa.AsyncSSCursor), sa.SSCursor)
    assert_type(conn.cursor(sa.SSCursor), sa.AsyncSSCursor)
    with sync.transaction(sa.AsyncSSCursor) as sync_SSCursor:
        assert_type(sync_SSCursor, sa.SSCursor)
    async with conn.transaction(sa.SSCursor) as async_SSCursor:
        assert_type(async_SSCursor, sa.AsyncSSCursor)
    assert_type(sync.cursor(sa.AsyncDictCursor), sa.DictCursor)
    assert_type(conn.cursor(sa.DictCursor), sa.AsyncDictCursor)
    with sync.transaction(sa.AsyncDictCursor) as sync_DictCursor:
        assert_type(sync_DictCursor, sa.DictCursor)
    async with conn.transaction(sa.DictCursor) as async_DictCursor:
        assert_type(async_DictCursor, sa.AsyncDictCursor)
    assert_type(sync.cursor(sa.AsyncSSDictCursor), sa.SSDictCursor)
    assert_type(conn.cursor(sa.SSDictCursor), sa.AsyncSSDictCursor)
    with sync.transaction(sa.AsyncSSDictCursor) as sync_SSDictCursor:
        assert_type(sync_SSDictCursor, sa.SSDictCursor)
    async with conn.transaction(sa.SSDictCursor) as async_SSDictCursor:
        assert_type(async_SSDictCursor, sa.AsyncSSDictCursor)
    assert_type(sync.cursor(sa.AsyncArrowCursor), sa.ArrowCursor)
    assert_type(conn.cursor(sa.ArrowCursor), sa.AsyncArrowCursor)
    with sync.transaction(sa.AsyncArrowCursor) as sync_ArrowCursor:
        assert_type(sync_ArrowCursor, sa.ArrowCursor)
    async with conn.transaction(sa.ArrowCursor) as async_ArrowCursor:
        assert_type(async_ArrowCursor, sa.AsyncArrowCursor)
    assert_type(sync.cursor(sa.AsyncSSArrowCursor), sa.SSArrowCursor)
    assert_type(conn.cursor(sa.SSArrowCursor), sa.AsyncSSArrowCursor)
    with sync.transaction(sa.AsyncSSArrowCursor) as sync_SSArrowCursor:
        assert_type(sync_SSArrowCursor, sa.SSArrowCursor)
    async with conn.transaction(sa.SSArrowCursor) as async_SSArrowCursor:
        assert_type(async_SSArrowCursor, sa.AsyncSSArrowCursor)
    assert_type(sync.cursor(sa.AsyncPandasCursor), sa.PandasCursor)
    assert_type(conn.cursor(sa.PandasCursor), sa.AsyncPandasCursor)
    with sync.transaction(sa.AsyncPandasCursor) as sync_PandasCursor:
        assert_type(sync_PandasCursor, sa.PandasCursor)
    async with conn.transaction(sa.PandasCursor) as async_PandasCursor:
        assert_type(async_PandasCursor, sa.AsyncPandasCursor)
    assert_type(sync.cursor(sa.AsyncSSPandasCursor), sa.SSPandasCursor)
    assert_type(conn.cursor(sa.SSPandasCursor), sa.AsyncSSPandasCursor)
    with sync.transaction(sa.AsyncSSPandasCursor) as sync_SSPandasCursor:
        assert_type(sync_SSPandasCursor, sa.SSPandasCursor)
    async with conn.transaction(sa.SSPandasCursor) as async_SSPandasCursor:
        assert_type(async_SSPandasCursor, sa.AsyncSSPandasCursor)
    assert_type(sync.cursor(sa.AsyncPolarsCursor), sa.PolarsCursor)
    assert_type(conn.cursor(sa.PolarsCursor), sa.AsyncPolarsCursor)
    with sync.transaction(sa.AsyncPolarsCursor) as sync_PolarsCursor:
        assert_type(sync_PolarsCursor, sa.PolarsCursor)
    async with conn.transaction(sa.PolarsCursor) as async_PolarsCursor:
        assert_type(async_PolarsCursor, sa.AsyncPolarsCursor)
    assert_type(sync.cursor(sa.AsyncSSPolarsCursor), sa.SSPolarsCursor)
    assert_type(conn.cursor(sa.SSPolarsCursor), sa.AsyncSSPolarsCursor)
    with sync.transaction(sa.AsyncSSPolarsCursor) as sync_SSPolarsCursor:
        assert_type(sync_SSPolarsCursor, sa.SSPolarsCursor)
    async with conn.transaction(sa.SSPolarsCursor) as async_SSPolarsCursor:
        assert_type(async_SSPolarsCursor, sa.AsyncSSPolarsCursor)

    async with conn.cursor(sa.AsyncSSDictCursor) as records:
        assert_type(await records.execute("SELECT 1"), int | None)
        async for record in records:
            assert_type(record, dict[str, object])
    async with conn.cursor(sa.AsyncArrowCursor) as arrow:
        assert_type(await arrow.fetchone(), Any | None)
        assert_type(await arrow.fetchmany(), Any)
        async for batch in arrow:
            assert_type(batch, Any)


async def pools(options: sa.ConnectOptions, sync_pool: sa.Pool) -> None:
    assert_type(sa.AsyncPool(options).max_waiting, int | None)
    assert_type(sa.AsyncPool(options, max_waiting=1000), sa.AsyncPool)
    assert_type(sa.AsyncPool(options, max_waiting=None), sa.AsyncPool)
    assert_type(sa.AsyncPool(options, max_size=65535, max_waiting=65535), sa.AsyncPool)
    pool = sa.AsyncPool(options, min_size=1, max_size=4, acquire_timeout=1,
                        max_idle_time=60, max_lifetime=300, max_waiting=5)
    assert_type(pool.options, sa.ConnectOptions)
    assert_type(pool.min_size, int)
    assert_type(pool.max_size, int)
    assert_type(pool.max_waiting, int | None)
    assert_type(pool.closed, bool)
    assert_type(pool.acquire_timeout, int | float | None)
    assert_type(pool.max_idle_time, int | float | None)
    assert_type(pool.max_lifetime, int | float | None)
    assert_type(pool.stats(), sa.PoolStats)
    assert_type(pool.stats().cancellations, int)
    with sync_pool.transaction() as sync:
        assert_type(sync, sa.Connection)
        assert_type(sync.cursor(sa.AsyncArrowCursor), sa.ArrowCursor)
    await pool.open()
    async with pool as opened:
        assert_type(opened, sa.AsyncPool)
        async with pool.transaction() as conn:
            assert_type(conn, sa.AsyncConnection)
            assert_type(conn.cursor(sa.DictCursor), sa.AsyncDictCursor)
        async with pool.acquire() as borrowed:
            assert_type(borrowed, sa.AsyncConnection)
        other = await pool.acquire()
        assert_type(other, sa.AsyncConnection)
        await other.close()
    await pool.close()


async def attempts() -> None:
    async for attempt in Retry(RetryRule(error_types=ValueError)):
        assert_type(attempt, RetryAttempt)
        async with attempt as active:
            assert_type(active, RetryAttempt)
            assert_type(await lookup(1, prefix="key"), str)


async def async_call(cur: sa.AsyncCursor, args: EscapeInput) -> None:
    assert_type(await cur.callproc("adjust", args, parameter_modes=("IN", "OUT", "INOUT")), int)
