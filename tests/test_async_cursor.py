"""Async cursor boundaries on loopback and delivery against both owned servers."""

import asyncio
from collections.abc import AsyncIterator, Iterator
from importlib import import_module
from importlib.util import find_spec
import inspect
import os
from pathlib import Path
import socket
from threading import Event
from typing import Any, cast

import pytest
from sqlaero import (
    ArrowCursor, AsyncArrowCursor, AsyncConnection, AsyncCursor, AsyncDictCursor, AsyncPandasCursor,
    AsyncPolarsCursor, AsyncPool, AsyncSSArrowCursor, AsyncSSCursor, AsyncSSDictCursor,
    AsyncSSPandasCursor, AsyncSSPolarsCursor, ConnectOptions, Cursor, CustomEscape, DictCursor,
    PandasCursor, PolarsCursor, SSArrowCursor, SSCursor, SSDictCursor, SSPandasCursor,
    SSPolarsCursor, aconnect,
)
from sqlaero.errors import IntegrityError, InterfaceBusyError, OperationalError, SQLAeroErrorCode
from tests._support.commands import DUPLICATE_KEY, begin, duplicate, expect_command, quit_only, refresh, silence, stats
from tests._support.loopback import capture, assert_fork_drops_client
from tests._support.subprocess_runner import supervised_fork
from tests._support.mysql_env import load_sql, local_server as local_server, options, live, requires_mysql
from tests._support.routines import Routines, routines as routines
from tests._support.timing import wait_until_async as wait_until
from tests._support.wire import OK, frame, column, packets

FAMILIES = (
    ((Cursor, SSCursor), (AsyncCursor, AsyncSSCursor), None),
    ((DictCursor, SSDictCursor), (AsyncDictCursor, AsyncSSDictCursor), None),
    ((ArrowCursor, SSArrowCursor), (AsyncArrowCursor, AsyncSSArrowCursor), "pyarrow"),
    ((PandasCursor, SSPandasCursor), (AsyncPandasCursor, AsyncSSPandasCursor), "pyarrow"),
    ((PolarsCursor, SSPolarsCursor), (AsyncPolarsCursor, AsyncSSPolarsCursor), "polars"),
)


@requires_mysql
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


@requires_mysql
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


@requires_mysql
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


@requires_mysql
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


@requires_mysql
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


@requires_mysql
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


def test_async_cursor_property_docs() -> None:
    for _, classes, _ in FAMILIES:
        for cursor in classes:
            for name in ("closed", "call_output_params", "batch_row_count"):
                doc = getattr(cursor, name).__doc__
                assert isinstance(doc, str) and doc.strip() and doc.isascii(), (cursor, name)


@pytest.mark.parametrize("explicit", [True, False])
@pytest.mark.parametrize("state", ["unused", "closed", "eof", "before_send", "unread"])
def test_stream_cancel_exit(explicit: bool, state: str) -> None:
    def server(peer: socket.socket) -> None:
        if state in ("eof", "unread"):
            expect_command(peer, b"\x03SELECT 1")
            rows = packets([column("x")], [(b"1",)])
            for seq, payload in enumerate(rows if state == "eof" else rows[:2], 1):
                peer.sendall(frame(seq, payload))
        if state == "unread":
            silence(peer)
        else:
            quit_only(peer)

    async def run(settings: ConnectOptions) -> None:
        pool = AsyncPool(settings, max_size=1)
        conn = await pool.acquire()
        cur = conn.cursor(AsyncSSCursor) if explicit else conn.cursor(streaming=True)
        yielded = Event()

        async def body() -> None:
            async with cur:
                if state == "before_send":
                    task = asyncio.current_task()
                    assert task is not None
                    task.cancel("before_send")
                    await cur.execute("SELECT 999")
                    pytest.fail("cancelled operation completed")
                if state == "closed":
                    await cur.close()
                if state in ("eof", "unread"):
                    await cur.execute("SELECT 1")
                    if state == "eof":
                        assert await cur.fetchone() == (1,)
                        assert await cur.fetchone() is None
                asyncio.get_running_loop().call_soon(yielded.set)
                raise asyncio.CancelledError(state)

        async def pooled_body() -> None:
            async with conn:
                await body()

        with pytest.raises(asyncio.CancelledError, match=state):
            if state == "before_send":
                await asyncio.create_task(pooled_body())
            elif state == "eof":
                await pooled_body()
            else:
                await body()
        assert cur.closed and not yielded.is_set()
        if state == "unread":
            assert conn.closed
            stats(pool, in_use=0, idle=0, discards=1, cancellations=1)
        else:
            if state in ("unused", "closed"):
                assert not conn.closed
                await conn.close()
            stats(pool, in_use=0, idle=1, discards=0, cancellations=0)
        await pool.close()

    with capture(server) as settings:
        asyncio.run(run(settings))


@pytest.mark.parametrize("explicit", [True, False])
def test_idle_stream_cancel_preserves_busy_sibling(explicit: bool) -> None:
    seen, release = Event(), Event()

    def server(peer: socket.socket) -> None:
        expect_command(peer, b"\x03SELECT 2")
        seen.set()
        assert release.wait(4)
        for seq, payload in enumerate(packets([column("x")], [(b"2",)]), 1):
            peer.sendall(frame(seq, payload))
        quit_only(peer)

    async def run(settings: ConnectOptions) -> None:
        async with aconnect(settings) as conn:
            idle = conn.cursor(AsyncSSCursor) if explicit else conn.cursor(streaming=True)
            other = conn.cursor()
            task = asyncio.create_task(other.execute("SELECT 2"))
            await wait_until(seen.is_set)
            try:
                with pytest.raises(asyncio.CancelledError):
                    async with idle:
                        raise asyncio.CancelledError
                assert idle.closed and not conn.closed and not task.done()
            finally:
                release.set()
            await task
            assert await other.fetchone() == (2,)

    with capture(server) as settings:
        asyncio.run(run(settings))


@pytest.mark.parametrize("prepared", [False, True])
@pytest.mark.parametrize("dirty", [False, True])
def test_async_args_before_refresh(prepared: bool, dirty: bool) -> None:
    valid = Event()

    def server(peer: socket.socket) -> None:
        if dirty:
            expect_command(peer, b"\x03BAD", DUPLICATE_KEY)
            assert valid.wait(3)
            refresh(peer)
        expect_command(peer, b"\x03DO 1", OK)
        quit_only(peer)

    async def rows() -> AsyncIterator[int]:
        yield 1

    class Dual:
        def __iter__(self) -> Iterator[int]:
            raise AssertionError("iterated invalid input")

        def __aiter__(self) -> AsyncIterator[int]:
            raise AssertionError("called __aiter__")

    async def run(settings: ConnectOptions) -> None:
        async with aconnect(settings) as conn:
            if dirty:
                await duplicate(conn)
            cur: Any = conn.cursor(prepared=prepared)
            for args in (rows(), Dual()):
                for method, params in (
                    (cur.execute, ("DO %s", args)),
                    (cur.executemany, ("DO %s", args)),
                    (cur.callproc, ("p", args)),
                    (cur.load_local, (load_sql(), b"", args)),
                ):
                    with pytest.raises(TypeError, match="AsyncIterable"):
                        await method(*params)
                    assert not conn.closed
            valid.set()
            assert await conn.cursor().execute("DO 1") == 0

    with capture(server, database=b"fixture") as settings:
        asyncio.run(run(settings))


@pytest.mark.optional_provider
@pytest.mark.parametrize("prepared", [False, True])
@pytest.mark.parametrize("cancel", [False, True])
@pytest.mark.internal_probe
def test_arrow_released_with_retained_traceback(cancel: bool, prepared: bool) -> None:
    arrow: Any = pytest.importorskip("pyarrow")
    native: Any = import_module("sqlaero._sqlaero")
    # One prepared row leaves the final plan live. Text retains a pending batch.
    data = arrow.chunked_array([[1]] if prepared else [[1], [2], [3]])
    sent = Event()

    def server(peer: socket.socket) -> None:
        expect_command(peer, b"\x16DO ?" if prepared else b"\x03DO 1")
        if cancel:
            sent.set()
            silence(peer)
        else:
            peer.sendall(frame(1, DUPLICATE_KEY))
            quit_only(peer)

    async def run(settings: ConnectOptions) -> None:
        conn = await aconnect(settings)
        exports, _, releases = native._async_arrow_counts()
        cur = conn.cursor(prepared=prepared)
        task = asyncio.create_task(cur.executemany("DO %s", data))
        if cancel:
            await wait_until(sent.is_set)
            task.cancel()
        with pytest.raises(asyncio.CancelledError if cancel else IntegrityError) as caught:
            await task
        retained = caught.value
        assert retained.__traceback__ is not None
        if isinstance(retained, IntegrityError):
            assert retained.code == 1062
        after, _, dropped = native._async_arrow_counts()
        assert (after - exports, dropped - releases) == (1, 1)
        await conn.close()

    with capture(server, database=b"fixture") as settings:
        asyncio.run(run(settings))


def test_load_local_preparation(tmp_path: Path) -> None:
    from sqlaero.errors import NotSupportedError

    class Probe:
        calls = 0

        def __aiter__(self) -> AsyncIterator[int]:
            raise AssertionError("a LOCAL path is not a SQL argument")

        def __fspath__(self) -> str:
            self.calls += 1
            return str(tmp_path / "missing.tsv")

    async def run(settings: ConnectOptions) -> None:
        async with aconnect(settings.replace(local_infile=True)) as conn:
            cur: Any = conn.cursor()
            path = Probe()
            with pytest.raises(TypeError, match="sql must be str"):
                await cur.load_local(123, path)
            with pytest.raises(NotSupportedError) as rejected:
                await conn.cursor(prepared=True).load_local(load_sql(), path)
            assert rejected.value.code == SQLAeroErrorCode.UNSUPPORTED_CAPABILITY
            assert path.calls == 0
            with pytest.raises(FileNotFoundError) as caught:
                await cur.load_local(load_sql(), path, ("private-label",))
            assert path.calls == 1
            notes = "\n".join(caught.value.__notes__)
            assert "LOCAL preparation" in notes and "SQL has not been sent" in notes
            assert "missing.tsv" in notes and "private-label" not in notes
            assert not conn.closed

    with capture(quit_only, capabilities=0x80) as settings:
        asyncio.run(run(settings))


@pytest.mark.parametrize("mode", [
    "close", "context", "pool_close", "acquire", "transaction", "resume", "cursor_close",
    pytest.param("fork", marks=pytest.mark.skipif(not hasattr(os, "fork"), reason="requires fork")),
])
def test_split_call_pause(mode: str) -> None:
    split_call(mode)


def fork_split_call(port: int) -> None:
    from sqlaero import SSL
    split_call("fork", ConnectOptions(user="fixture", port=port, ssl=SSL(mode="DISABLED"), operation_timeout=5))


def split_call(mode: str, remote: ConnectOptions | None = None) -> None:
    pooled = mode in ("pool_close", "acquire", "transaction")

    def server(peer: socket.socket) -> None:
        def request() -> bytes:
            with peer.makefile("rb") as reader:
                header = reader.read(4)
                assert len(header) == 4 and header[3] == 0
                return reader.read(int.from_bytes(header[:3], "little"))

        def send(payloads: list[bytes]) -> None:
            peer.sendall(b"".join(frame(i, data) for i, data in enumerate(payloads, 1)))

        status = 3 if mode == "transaction" else 2
        ok = b"\0\0\0" + bytes([status]) + b"\0\0\0"
        if mode == "transaction":
            expect_command(peer, b"\x03START TRANSACTION", ok)
        assert request().startswith(b"\x03SET @")
        send([ok])
        assert request().startswith(b"\x03CALL ")
        business = packets([column("x")], [(b"5",)])
        business[-1] = b"\xfe\0\0" + bytes([status | 8]) + b"\0\0\0"
        send([*business, ok])
        if mode not in ("resume", "fork", "cursor_close"):
            silence(peer)
            return
        command = request()
        if command.startswith(b"\x03SELECT @"):
            send(packets([column("a"), column("b")], [(b"7", b"11")]))
            command = request()
        assert command.startswith(b"\x03SET @") and command.count(b"NULL") == 2
        send([OK])
        expect_command(peer, b"\x03DO 1", OK)
        quit_only(peer)

    async def pause(conn: AsyncConnection) -> AsyncSSCursor:
        cur = conn.cursor(AsyncSSCursor)
        await cur.callproc("managed", (5, None, 10), parameter_modes=("IN", "OUT", "INOUT"))
        assert await cur.fetchall() == ((5,),)
        assert await cur.nextset() is True
        assert cur.description is None and cur.call_output_params is None
        with pytest.raises(InterfaceBusyError) as busy:
            await conn.cursor().execute("DO 1")
        assert busy.value.code == 65546
        return cur

    async def run(settings: ConnectOptions) -> None:
        settings = settings.replace(multi_statements=False)
        if pooled:
            pool = AsyncPool(settings, max_size=1, acquire_timeout=0.5)
            if mode == "transaction":
                # An open stream prevents COMMIT, but must not block pool return.
                conn = cur = None
                with pytest.raises(InterfaceBusyError) as exit_error:
                    async with pool.transaction() as conn:
                        cur = await pause(conn)
                assert conn is not None and cur is not None
                assert exit_error.value.code == 65546
                assert any("COMMIT was not attempted" in note for note in exit_error.value.__notes__)
            else:
                async with pool.acquire() as conn:
                    cur = await pause(conn)
                    if mode == "pool_close":
                        await conn.close()
            assert conn.closed
            stats(pool, in_use=0, idle=0, discards=1)
            async with pool.acquire() as replacement:
                assert not replacement.closed
            await pool.close()
        else:
            async with aconnect(settings) as conn:
                cur = await pause(conn)
                if mode == "close":
                    await conn.close()
                if mode == "fork":
                    assert_fork_drops_client(settings.port)
                    assert not conn.closed
                if mode in ("resume", "fork"):
                    assert await cur.nextset() is None
                    assert cur.call_output_params == {1: 7, 2: 11}
                if mode == "cursor_close":
                    await cur.close()
                if mode in ("resume", "fork", "cursor_close"):
                    await conn.cursor().execute("DO 1")
            assert conn.closed
        await cur.close()

    if remote is not None:
        asyncio.run(run(remote))
        return
    with capture(server, *([quit_only] if pooled else [])) as settings:
        if mode == "fork":
            supervised_fork(__name__, "fork_split_call", settings.port)
        else:
            asyncio.run(run(settings))


@pytest.mark.parametrize("control", [KeyboardInterrupt, SystemExit])
@pytest.mark.parametrize("transaction", [False, True])
def test_stream_exit_control_flow(
    control: type[BaseException], transaction: bool, monkeypatch: pytest.MonkeyPatch,
) -> None:
    from tests._support.wire import send

    def peer(sock: socket.socket) -> None:
        if transaction:
            begin(sock)
        expect_command(sock, b"\x03SELECT 7")
        send(sock, packets([column("x")], [])[:2])
        silence(sock)

    async def run() -> None:
        bridge = import_module("sqlaero._async_bridge")
        conn = await aconnect(settings)
        interruption = control("drain")

        def interrupt(waiter: asyncio.Future[None]) -> None:
            waiter.set_exception(interruption)

        manager = conn.transaction(streaming=True) if transaction else conn.cursor(streaming=True)
        cursor = None
        with pytest.raises(control) as caught:
            async with manager as cursor:
                await cursor.execute("SELECT 7")
                monkeypatch.setattr(bridge._Waiter, "start", interrupt)
                raise ValueError("business")
        assert caught.value is interruption
        assert cursor is not None and cursor.closed and conn.closed

    with capture(peer) as settings:
        asyncio.run(run())


def test_closed_stream_keeps_completed_rows_after_rejected_nextset() -> None:
    from sqlaero.errors import InterfaceError
    from tests._support.wire import rows, send

    def server(peer: socket.socket) -> None:
        expect_command(peer, b"\x03SELECT letters")
        send(peer, rows([column("v", 253, 255)], [(b"\xff",), (b"ok",)], status=10))
        silence(peer)

    async def run(settings: ConnectOptions) -> None:
        conn = await aconnect(settings)
        cur = conn.cursor(streaming=True)
        await cur.execute("SELECT letters")
        with pytest.raises(UnicodeDecodeError):
            await cur.fetchall()
        assert cur.row_count == 2
        await conn.close()
        assert cur.closed
        for _ in range(2):
            with pytest.raises(InterfaceError) as closed:
                await cur.nextset()
            assert closed.value.code == SQLAeroErrorCode.SESSION_STATE
        await cur.scroll(1)
        assert await cur.fetchall() == (("ok",),)
        await cur.close()
        with pytest.raises(InterfaceError):
            await cur.fetchone()

    with capture(server) as settings:
        asyncio.run(run(settings))


def test_cursor_static_inputs_precede_closed_state() -> None:
    from sqlaero.errors import InterfaceError

    class Index:
        calls = 0

        def __index__(self) -> int:
            self.calls += 1
            return 0

    async def run(settings: ConnectOptions) -> None:
        async with aconnect(settings) as conn:
            for streaming in (False, True):
                cur: Any = conn.cursor(streaming=streaming)
                await cur.close()
                index = Index()
                for pending in (cur.fetchmany(True), cur.scroll(True), cur.execute("DO 1", many=1)):
                    with pytest.raises(TypeError):
                        await pending
                for pending in (cur.scroll(index, "bad"), cur.callproc(""),
                                cur.callproc("p", (1,), parameter_modes=["in"]),
                                cur.callproc("p", (1,), parameter_modes=[])):
                    with pytest.raises(ValueError):
                        await pending
                with pytest.raises(InterfaceError):
                    await cur.scroll(index)
                assert index.calls == 0

    with capture(quit_only) as settings:
        asyncio.run(run(settings))


def test_call_modes_are_frozen_at_first_await_before_refresh() -> None:
    from tests._support.wire import request, rows, send

    modes = ["bad"]

    def server(peer: socket.socket) -> None:
        expect_command(peer, b"\x03BAD", DUPLICATE_KEY)
        assert request(peer).startswith(b"\x03SELECT @@SESSION.character_set_client,")
        modes.clear()
        values = (b"utf8mb4",) * 3 + (b"utf8mb4_0900_ai_ci", b"", b"+00:00")
        send(peer, rows([column(f"f{i}") for i in range(6)], [values]))
        expect_command(peer, b"\x03CALL `p`(7)", OK)
        quit_only(peer)

    async def run(settings: ConnectOptions) -> None:
        async with aconnect(settings) as conn:
            await duplicate(conn)
            cur: Any = conn.cursor()
            pending = cur.callproc("p", (7,), parameter_modes=modes)
            modes[0] = "IN"
            assert await pending == 0
            assert modes == [] and cur.call_output_params == {}

    with capture(server) as settings:
        asyncio.run(run(settings))


def test_staged_header_after_close_preserves_the_buffered_batch_prefix() -> None:
    from sqlaero.errors import InterfaceError
    from tests._support.wire import send

    def server(peer: socket.socket) -> None:
        for value in (b"1", b"2", b"3"):
            expect_command(peer, b"\x03SELECT " + value)
            result = packets([column("v")], [(value,)])
            send(peer, result[:2] if value == b"3" else result)
        silence(peer)

    async def run(settings: ConnectOptions) -> None:
        conn = await aconnect(settings)
        cur = conn.cursor(streaming=True)
        await cur.executemany("SELECT %s", [(1,), (2,), (3,)])
        await conn.close()
        assert cur.closed and await cur.fetchall() == ((1,),)
        assert await cur.nextset() is True
        with pytest.raises(InterfaceError) as rejected:
            await cur.nextset()
        assert rejected.value.code == SQLAeroErrorCode.SESSION_STATE
        assert await cur.fetchall() == ((2,),)
        await cur.close()

    with capture(server) as settings:
        asyncio.run(run(settings))


@pytest.mark.parametrize("asynchronous", [False, True])
def test_scalar_call_width_precedes_refresh(asynchronous: bool) -> None:
    from sqlaero import connect
    from tests._support.wire import request

    def server(peer: socket.socket) -> None:
        expect_command(peer, b"\x03BAD", DUPLICATE_KEY)
        packet = request(peer)
        if packet != b"\x01":
            peer.sendall(frame(1, DUPLICATE_KEY))
        assert packet == b"\x01"

    async def run(settings: ConnectOptions) -> None:
        if asynchronous:
            async with aconnect(settings) as conn:
                await duplicate(conn)
                with pytest.raises(ValueError):
                    await conn.cursor().callproc("p", 7, parameter_modes=[])
        else:
            with connect(settings) as client:
                with pytest.raises(IntegrityError) as duplicate_key:
                    client.cursor().execute("BAD")
                assert duplicate_key.value.code == 1062
                with pytest.raises(ValueError):
                    client.cursor().callproc("p", 7, parameter_modes=[])

    with capture(server) as settings:
        asyncio.run(run(settings))


@pytest.mark.parametrize("asynchronous", [False, True])
@pytest.mark.parametrize("streaming", [False, True])
@pytest.mark.parametrize("prepared", [False, True])
def test_closed_call_width_precedence(asynchronous: bool, streaming: bool, prepared: bool) -> None:
    from datetime import datetime, time, timedelta
    from decimal import Decimal
    from time import gmtime
    from sqlaero import connect

    async def run(settings: ConnectOptions) -> None:
        conn: Any = await aconnect(settings) if asynchronous else connect(settings)
        cur = conn.cursor(streaming=streaming, prepared=prepared)
        if asynchronous:
            await cur.close()
            await conn.close()
        else:
            cur.close()
            conn.close()
        for value in (7, 1.25, "x", b"x", True, None, datetime(2026, 1, 1),
                      time(1), timedelta(1), Decimal(1), gmtime(0)):
            with pytest.raises(ValueError):
                result = cur.callproc("p", value, parameter_modes=[])
                if asynchronous:
                    await result

    with capture(quit_only) as settings:
        asyncio.run(run(settings))


@pytest.mark.optional_provider
def test_closed_call_width_does_not_probe_numpy_subclasses() -> None:
    from sqlaero import connect
    from sqlaero.errors import InterfaceError
    np = pytest.importorskip("numpy")
    reads: list[str] = []

    def reject(self: object, name: str) -> object:
        reads.append(name)
        raise AssertionError(name)

    value = np.arange(2).view(type("Guarded", (np.ndarray,), {"__getattribute__": reject}))

    async def run(settings: ConnectOptions) -> None:
        with connect(settings) as client:
            cur = client.cursor()
            cur.close()
            with pytest.raises(InterfaceError) as closed:
                cur.callproc("p", value, parameter_modes=[])
            assert closed.value.code == SQLAeroErrorCode.SESSION_STATE
        async with aconnect(settings) as conn:
            other = conn.cursor()
            await other.close()
            with pytest.raises(InterfaceError) as closed:
                await other.callproc("p", value, parameter_modes=[])
            assert closed.value.code == SQLAeroErrorCode.SESSION_STATE
        assert reads == []

    with capture(quit_only, quit_only) as settings:
        asyncio.run(run(settings))


@pytest.mark.parametrize("factory", ["cursor", "transaction"])
def test_async_factory_checks_arguments_before_close(factory: str) -> None:
    from sqlaero.errors import InterfaceError

    async def run(settings: ConnectOptions) -> None:
        conn = await aconnect(settings)
        await conn.close()
        create = getattr(conn, factory)
        for name in ("cursor", "streaming", "prepared"):
            with pytest.raises(TypeError):
                create(**{name: 1})
        with pytest.raises(InterfaceError) as closed:
            create()
        assert closed.value.code == SQLAeroErrorCode.SESSION_STATE

    with capture(quit_only) as settings:
        asyncio.run(run(settings))
