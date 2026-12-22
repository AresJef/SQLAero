"""Async acquisition, session facts and managed transaction boundaries."""
# pyright: reportPrivateUsage=false

import asyncio
import gc
import inspect
from pathlib import Path
import socket

import pytest
from sqlaero import AsyncConnection, SSL, aconnect, connect
from sqlaero.errors import InterfaceError, OperationalError, SQLAeroError, SQLAeroErrorCode
from test_async_cancellation_matrix import capture, quit_only
from test_buffered_reader import column
from test_pool import options
from test_public_connection import ROOT, fixture_port, requires_mysql
from test_streaming_state_machine import _request, _rows, _send


def test_direct_acquisition(tmp_path: Path) -> None:
    assert inspect.signature(aconnect) == inspect.signature(connect)
    params = inspect.signature(aconnect).parameters.values()
    assert sum(p.kind == p.KEYWORD_ONLY for p in params) == 39
    with pytest.warns(RuntimeWarning, match="unconsumed"):
        unused = aconnect(user="unused")
        del unused
        gc.collect()

    async def run(port: int) -> None:
        pending = aconnect(user="fixture", server_public_key=tmp_path / "missing.pem",
                           ssl=SSL(mode="DISABLED"), port=port)
        with pytest.raises(OperationalError, match="missing.pem") as caught:
            await pending
        assert caught.value.code == SQLAeroErrorCode.TRANSPORT
        async with aconnect(user="fixture", port=port, ssl=SSL(mode="DISABLED")) as conn:
            assert type(conn) is AsyncConnection
        assert conn.closed

    with capture(quit_only) as settings:
        assert settings.port is not None
        asyncio.run(run(settings.port))


def test_unknown_transaction_status_is_probed() -> None:
    def script(peer: socket.socket) -> None:
        assert _request(peer) == b"\x03BAD"
        _send(peer, [b"\xff\x28\x04#42000bad"])
        assert _request(peer) == b"\x03SELECT 1"
        _send(peer, _rows([column("x")], [(b"1",)], status=3))
        quit_only(peer)

    async def run() -> None:
        async with aconnect(settings) as conn:
            with pytest.raises(SQLAeroError) as error:
                await conn.cursor().execute("BAD")
            assert error.value.code == 1064
            with pytest.raises(SQLAeroError) as active:
                await conn.transaction().__aenter__()
            assert active.value.code == 65537

    with capture(script) as settings:
        asyncio.run(run())


@requires_mysql
@pytest.mark.parametrize("label", ["84", "97"])
@pytest.mark.parametrize("algorithm", ["zlib", "zstd"])
def test_session(label: str, algorithm: str) -> None:
    async def run() -> None:
        pending = aconnect(options(label, unix_socket=None, port=fixture_port(label),
                                   ssl=SSL(ca_file=ROOT / "tls/ca.pem"), compression=algorithm,
                                   init_sql=["SET @seed=12", "SET @seed=@seed+1"]))
        conn = await pending
        with pytest.raises(InterfaceError):
            await pending
        with pytest.raises(InterfaceError):
            await pending.__aenter__()
        async with conn:
            facts = {key: getattr(conn, key) for key, value in vars(AsyncConnection).items()
                     if inspect.isgetsetdescriptor(value) and not key.startswith("_")}
            assert len(facts) == 32
            assert conn.tls_info is not None and conn.connection_id > 0
            assert conn.compression is not None and conn.compression.algorithms == (algorithm,)
            assert conn.server_version.startswith(label[0] + "." + label[1])
            assert conn.escape(13) == "13" and await conn.ping()
            with pytest.raises(InterfaceError) as cross:
                await asyncio.to_thread(asyncio.run, conn.ping())
            assert cross.value.code == 65560
            await conn.set_multi_statements(False)
            assert not conn.multi_statements
            await conn.set_multi_statements(True)
            await conn.set_net_read_timeout(41)
            await conn.set_net_write_timeout(42)
            await conn.set_wait_timeout(43)
            await conn.set_innodb_lock_wait_timeout(44)
            assert (conn.net_read_timeout, conn.net_write_timeout, conn.wait_timeout,
                    conn.innodb_lock_wait_timeout) == (41, 42, 43, 44)
            assert await conn.show_warnings() == ()
            await conn.set_autocommit(False)
            assert not conn.autocommit
            await conn.begin()
            await conn.create_savepoint("point")
            await conn.rollback_to_savepoint("point")
            await conn.release_savepoint("point")
            await conn.commit()
            await conn.rollback()
            await conn.set_autocommit(True)
            scope = conn.transaction()
            async with scope as cur:
                for nested in (scope, conn.transaction()):
                    with pytest.raises(InterfaceError) as busy:
                        await nested.__aenter__()
                    assert busy.value.code == 65537
                await cur.execute("CREATE TEMPORARY TABLE ledger (n INT) ENGINE=InnoDB")
                await cur.execute("INSERT INTO ledger VALUES (@seed)")
            with pytest.raises(ValueError, match="abort"):
                async with conn.transaction() as cur:
                    await cur.execute("INSERT INTO ledger VALUES (99)")
                    raise ValueError("abort")
            cur = conn.cursor()
            await cur.execute("SELECT n FROM ledger")
            assert await cur.fetchall() == ((13,),)
            conn.schedule_close()
            assert conn.close_scheduled
        assert conn.closed

    asyncio.run(run())


@requires_mysql
@pytest.mark.parametrize("label", ["84", "97"])
def test_savepoints_after_duplicate_key(label: str) -> None:
    async def run() -> None:
        async with aconnect(options(label)) as conn:
            cur = conn.cursor()
            await cur.execute("CREATE TEMPORARY TABLE points (id INT PRIMARY KEY) ENGINE=InnoDB")
            await conn.begin()
            await cur.execute("INSERT INTO points VALUES (1)")
            for operation in (conn.create_savepoint, conn.rollback_to_savepoint,
                              conn.release_savepoint):
                with pytest.raises(SQLAeroError) as duplicate:
                    await cur.execute("INSERT INTO points VALUES (1)")
                assert duplicate.value.code == 1062
                await operation("point")
                if operation == conn.create_savepoint:
                    await cur.execute("INSERT INTO points VALUES (2)")
            await cur.execute("SELECT id FROM points ORDER BY id")
            assert await cur.fetchall() == ((1,),)
            await conn.rollback()

    asyncio.run(run())
