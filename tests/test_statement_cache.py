"""Physical SQL cache boundaries on the isolated servers."""

import time
from typing import Any, cast

import pytest

from sqlaero import ConnectOptions, Connection, Pool
from sqlaero.errors import OperationalError, SQLAeroError
from tests._support.lifecycle import lifecycle_connection
from tests._support.mysql_env import options, live, requires_mysql, label as label
from tests._support.providers import statement_counts

pytestmark = pytest.mark.serial


def test_cache_options() -> None:
    class Derived(int):
        def __int__(self) -> int:
            raise AssertionError("must read the base integer")

    for value in (0, 64, Derived(1), 4096):
        option = ConnectOptions(user="u", statement_cache_size=value)
        assert option.statement_cache_size == value
        assert option.replace(host="localhost").statement_cache_size == value
        assert ConnectOptions.from_url(f"mysql://u@h?statement_cache_size={value}").statement_cache_size == value
    for invalid in (None, True, 1.0):
        with pytest.raises(TypeError):
            ConnectOptions(user="u", statement_cache_size=cast(Any, invalid))
    for bad in (-1, 4097, 65535, 65536, 1 << 128):
        with pytest.raises(ValueError):
            ConnectOptions(user="u", statement_cache_size=bad)
    for text in ("none", "-1", "4097", "65536", "+1", "1&statement_cache_size=2"):
        with pytest.raises(ValueError):
            ConnectOptions.from_url(f"mysql://u@h?statement_cache_size={text}")


def handles(conn: Connection) -> int:
    with conn.cursor() as observer:
        observer.execute("SHOW GLOBAL STATUS LIKE 'Prepared_stmt_count'")
        row = observer.fetchone()
        assert row is not None
        return int(cast(str, row[1]))
    raise AssertionError("missing global statement count")


@requires_mysql
@pytest.mark.parametrize(("capacity", "length", "retained"), [(0, 12, 0), (1, 65536, 1), (64, 65537, 0)])
def test_boundaries(label: str, capacity: int, length: int, retained: int) -> None:
    sql = "SELECT %s".ljust(length)
    with live(label, statement_cache_size=capacity) as conn:
        assert conn.statement_cache_size == capacity
        with pytest.raises(AttributeError):
            setattr(conn, "statement_cache_size", 2)
        before = statement_counts(conn)
        initial = handles(conn)
        for index in range(2):
            with conn.cursor(prepared=True, streaming=bool(index)) as cursor:
                cursor.execute(sql, (index,))
                assert cursor.fetchone() == (index,)
        after = statement_counts(conn)
        assert after["Client_stmt_prepare"] - before["Client_stmt_prepare"] == 2 - retained
        assert after["Com_stmt_close"] - before["Com_stmt_close"] == 2 * (1 - retained)
        assert handles(conn) == initial + retained
    assert conn.statement_cache_size == capacity


@requires_mysql
def test_lru_and_shared_text_budget(label: str) -> None:
    with live(label, statement_cache_size=2) as conn:
        with conn.cursor(prepared=True) as cur:
            for n in (1, 2, 1, 3, 1):
                cur.execute(f"SELECT {n}")
                assert cur.fetchone() == (n,)
        counts = statement_counts(conn)
        assert counts["Client_stmt_prepare"] == 3 and counts["Com_stmt_close"] == 1
        with conn.cursor() as text:
            text.execute("SELECT %s", (4,))
        assert statement_counts(conn)["Com_stmt_close"] == 2


@requires_mysql
def test_pool_reset_and_clean_handoff(label: str) -> None:
    with live(label) as observer, Pool(options(label), max_size=1) as pool:
        initial = handles(observer)
        for index in range(3):
            with pool.acquire() as conn, conn.cursor(prepared=True) as cur:
                assert conn.statement_cache_size == 64
                before = statement_counts(conn)
                cur.execute("SELECT %s", (index,))
                assert cur.fetchone() == (index,)
                after = statement_counts(conn)
                assert after["Client_stmt_prepare"] - before["Client_stmt_prepare"] == int(index != 1)
                if index == 1:
                    cur.execute("SELECT 42 INTO @cache_dirty")
            assert conn.statement_cache_size == 64
            assert pool.stats().resets == int(index >= 1)
            assert handles(observer) == initial + int(index != 1)
        pool.close()
        # COM_QUIT has no reply, so the observer may see the session before server cleanup.
        deadline = time.monotonic() + 2
        remaining = handles(observer)
        while remaining != initial and time.monotonic() < deadline:
            time.sleep(0.005)
            remaining = handles(observer)
        assert remaining == initial


@requires_mysql
@pytest.mark.parametrize("stage", ["execute", "executemany", "callproc"])
@pytest.mark.parametrize("capacity", [1, 64])
def test_quota_preserves_live_statement(label: str, stage: str, capacity: int) -> None:
    with lifecycle_connection(label, 1461, capacity=capacity) as (conn, events), conn.cursor(prepared=True) as cur:
        cur.execute("SELECT 1")
        with pytest.raises(OperationalError) as caught:
            if stage == "execute":
                cur.execute("SELECT 2")
            elif stage == "executemany":
                cur.executemany("SELECT %s", [(2,)])
            else:
                cur.callproc("cache_quota")
        error = caught.value
        assert error.code == 1461 and error.is_server_error
        assert error.error_info.stage == "cursor." + stage
        assert any("1 cached" in note and f"statement_cache_size={capacity}" in note
                   and "max_prepared_stmt_count" in note and "Pool.max_size" in note for note in error.__notes__)
        cur.execute("SELECT 1")
        assert cur.fetchone() == (1,)
        assert [event for event, _ in events] == ["prepare request", "prepare", "execute", "injected", "execute"]


@requires_mysql
@pytest.mark.parametrize("capacity", [0, 1])
@pytest.mark.parametrize("streaming", [False, True])
@pytest.mark.parametrize("call", [False, True])
def test_inner_unknown_statement_releases_outer_handle(
    label: str, capacity: int, streaming: bool, call: bool,
) -> None:
    with live(label) as observer, observer.cursor() as setup:
        name = "s4_badinner"
        setup.execute(f"DROP PROCEDURE IF EXISTS {name}")
        setup.execute(f"CREATE PROCEDURE {name}() BEGIN EXECUTE missing_inner; END")
        try:
            initial = handles(observer)
            with live(label, statement_cache_size=capacity) as conn:
                with conn.cursor(prepared=True, streaming=streaming) as cur:
                    for attempt in range(1, 4):
                        with pytest.raises(SQLAeroError) as caught:
                            if call:
                                cur.callproc(name)
                            else:
                                cur.execute(f"CALL {name}()")
                        assert caught.value.code == 1243 and caught.value.is_server_error
                        assert conn.ping()
                        assert handles(observer) == initial
                        counts = statement_counts(conn)
                        assert counts["Client_stmt_prepare"] == attempt
                        assert counts["Com_stmt_execute"] == attempt
                        assert counts["Com_stmt_close"] == attempt
        finally:
            setup.execute(f"DROP PROCEDURE {name}")


@requires_mysql
def test_reprepare_error_releases_eviction_and_invalidated_handle(label: str) -> None:
    with live(label) as observer, observer.cursor() as setup:
        initial = handles(observer)
        setup.execute("DROP PROCEDURE IF EXISTS s4_reprepare")
        setup.execute("CREATE PROCEDURE s4_reprepare() SIGNAL SQLSTATE 'HY000' SET MYSQL_ERRNO=1615")
        try:
            with live(label, statement_cache_size=1) as conn, conn.cursor(prepared=True) as cur:
                cur.execute("SELECT 1")
                assert cur.fetchone() == (1,)
                assert handles(observer) == initial + 1
                with pytest.raises(SQLAeroError) as caught:
                    cur.callproc("s4_reprepare")
                assert caught.value.code == 1615 and caught.value.is_server_error
                assert conn.ping()
                assert handles(observer) == initial
                counts = statement_counts(conn)
                assert counts["Com_stmt_execute"] == counts["Com_stmt_close"] == 2
        finally:
            setup.execute("DROP PROCEDURE s4_reprepare")


@requires_mysql
@pytest.mark.parametrize("code", [1243, 1615])
@pytest.mark.parametrize("call", [False, True])
def test_stream_invalidates_before_next_command(label: str, code: int, call: bool) -> None:
    with lifecycle_connection(label, code) as (conn, events):
        with conn.cursor() as setup, conn.cursor(prepared=True, streaming=True) as cur:
            name = "s4_cache_probe"
            if call:
                setup.execute(f"DROP PROCEDURE IF EXISTS {name}")
                setup.execute(f"CREATE PROCEDURE {name}() SELECT 7")
            try:
                with pytest.raises(SQLAeroError) as caught:
                    if call:
                        cur.callproc(name)
                    else:
                        cur.execute("SELECT 7")
                    cur.fetchall()
                assert caught.value.code == code
                with conn.cursor(prepared=True) as retry:
                    if call:
                        retry.callproc(name)
                    else:
                        retry.execute("SELECT 7")
                    assert retry.fetchone() == (7,)
                assert sum(event == "prepare" for event, _ in events) == 2
            finally:
                if call:
                    setup.execute(f"DROP PROCEDURE {name}")


@requires_mysql
def test_rendered_function_changes_sql_without_allowing_structural_binding(label: str) -> None:
    from sqlaero import sqlfunc
    from sqlaero.errors import NotSupportedError

    with live(label, statement_cache_size=1) as conn, conn.cursor(prepared=True) as cur:
        initial = handles(conn)
        for value in (2, 3):
            args = (sqlfunc.ABS(-value),)
            with pytest.raises(NotSupportedError):
                cur.execute("SELECT %s", args)
            rendered = cur.mogrify("SELECT %s", args)
            assert isinstance(rendered, str)
            cur.execute(rendered)
            assert cur.fetchone() == (value,)
            assert handles(conn) == initial + 1
        counts = statement_counts(conn)
        assert counts["Client_stmt_prepare"] == 2 and counts["Com_stmt_close"] == 1


@requires_mysql
def test_repeated_batch_rebuilds_values_and_preserves_grouping(label: str) -> None:
    with live(label) as conn, conn.cursor() as cur:
        cur.execute("CREATE TEMPORARY TABLE cached_rows (value INT)")
        for start in (1, 3):
            cur.executemany("INSERT INTO cached_rows VALUES (%s)", [(start,), (start + 1,)])
            assert cur.row_count == 2
        cur.execute("SELECT value FROM cached_rows ORDER BY value")
        assert cur.fetchall() == ((1,), (2,), (3,), (4,))


@requires_mysql
def test_one_shot_pool_return_while_old_cursor_lives(label: str) -> None:
    with live(label) as observer, Pool(options(label, statement_cache_size=0), max_size=1) as pool:
        initial = handles(observer)
        old = None
        with pool.acquire() as first:
            old = first.cursor(prepared=True)
            old.execute("SELECT 11")
            assert handles(observer) == initial + 1
        with pool.acquire() as second:
            assert old is not None
            assert second.connection_id == first.connection_id and pool.stats().resets == 0
            assert second.ping()
            assert handles(observer) == initial
            assert old.fetchone() == (11,)
            old.close()
            assert statement_counts(second)["Com_stmt_close"] == 1


@requires_mysql
def test_same_charset_collation_switch_and_return(label: str) -> None:
    with live(label) as conn, conn.cursor() as setup, conn.cursor(prepared=True) as cur:
        for name in ("utf8mb4_bin", "utf8mb4_0900_ai_ci", "utf8mb4_bin"):
            setup.execute(f"SET NAMES utf8mb4 COLLATE {name}")
            cur.execute("SELECT COLLATION(%s)", ("x",))
            assert cur.fetchone() == (name,)
        assert statement_counts(conn)["Client_stmt_prepare"] == 2
