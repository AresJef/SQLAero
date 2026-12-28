"""Async acquisition, session facts and managed transaction boundaries."""
# pyright: reportPrivateUsage=false

import asyncio
import errno
from contextlib import nullcontext
import gc
import inspect
from pathlib import Path
import socket
from threading import Event
from typing import Any
from unittest.mock import patch
import weakref

import pytest
from sqlaero import AsyncConnection, AsyncPool, SSL, _async_bridge, aconnect, connect
from sqlaero.errors import InterfaceBusyError, InterfaceError, OperationalError, SQLAeroError
from tests._support.commands import acknowledge, begin, quit_only, silence
from tests._support.loopback import capture
from tests._support.mysql_env import options, ROOT, fixture_port, requires_mysql
from tests._support.timing import wait_until_async as wait_until
from tests._support.wire import column, ok as _ok, request as _request, rows as _rows, send as _send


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
        with pytest.raises(OSError, match="missing.pem") as caught:
            await pending
        assert caught.value.errno == errno.ENOENT
        malformed = aconnect(user="fixture", server_public_key=b"invalid", ssl=SSL(mode="DISABLED"), port=port)
        with pytest.raises(ValueError, match="server_public_key"):
            await malformed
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


@pytest.mark.parametrize("pooled", [False, True])
@pytest.mark.parametrize("phase", [pytest.param("claim", marks=pytest.mark.internal_probe), "cancel", "before"])
def test_managed_entry_delivery(pooled: bool, phase: str) -> None:
    received = Event()
    respond = Event()

    def peer(sock: socket.socket) -> None:
        if phase == "before":
            acknowledge(sock, b"\x0e")
            quit_only(sock)
            return
        if not pooled:
            assert _request(sock) == b"\x03SELECT 7"
            _send(sock, _rows([column("x")], [(b"7",)], status=2))
        begin(sock)
        if phase == "cancel":
            silence(sock)
            return
        assert _request(sock) == b"\x03DO 5"
        received.set()
        assert respond.wait(4)
        _send(sock, [_ok(3)])
        acknowledge(sock, b"\x03COMMIT AND NO CHAIN NO RELEASE")
        if pooled:
            silence(sock)
        else:
            quit_only(sock)

    async def run() -> None:
        pool = AsyncPool(settings, max_size=1)
        connections: list[AsyncConnection] = []
        parked: asyncio.Future[_async_bridge._Waiter] = asyncio.get_running_loop().create_future()
        original = _async_bridge._run
        wake = _async_bridge._Waiter._wake

        async def observe_connection(*args: Any, **kwargs: Any) -> Any:
            result = await original(*args, **kwargs)
            if isinstance(result, AsyncConnection):
                connections.append(result)
            return result

        def park(waiter: _async_bridge._Waiter) -> None:
            if connections and not parked.done():
                parked.set_result(waiter)
            elif phase == "before":
                start(waiter)
            else:
                wake(waiter)

        start = _async_bridge._Waiter.start
        manager: Any
        if pooled:
            manager = pool.transaction()
        else:
            connections.append(await aconnect(settings))
            manager = connections[0].transaction()
        buffered = None
        if not pooled and phase != "before":
            buffered = connections[0].cursor()
            await buffered.execute("SELECT 7")
        # Hold BEGIN before dispatch or after native settlement, before delivery.
        hook = "start" if phase == "before" else "_wake"
        with (patch.object(_async_bridge, "_run", observe_connection),
              patch.object(_async_bridge._Waiter, hook, park)):
            task = asyncio.create_task(manager.__aenter__())
            waiter = await asyncio.wait_for(parked, 4)
        conn = connections[0]
        sibling = conn.cursor()
        if phase != "before":
            assert not waiter.operation.settling()
            assert conn.escape(1) == "1"
            if buffered is not None:
                assert await buffered.fetchone() == (7,)
            for command in (conn.commit, conn.close, conn.rollback, conn.ping,
                            lambda: conn.create_savepoint("blocked"),
                            lambda: sibling.execute("DO 1"),
                            lambda: sibling.executemany("DO %s", [(1,)]),
                            lambda: sibling.callproc("blocked"),
                            lambda: sibling.load_local("LOAD DATA LOCAL INFILE 'x' INTO TABLE t", b"x")):
                with pytest.raises(InterfaceBusyError) as busy:
                    await command()
                assert busy.value.code == 65546
        if phase == "claim":
            wake(waiter)
            await task
            command_task = asyncio.create_task(sibling.execute("DO 5"))
            await wait_until(received.is_set)
            manager._revoke(True)
            respond.set()
            await command_task
            if pooled:
                conn.schedule_close()
            await manager.__aexit__(None, None, None)
        else:
            task.cancel()
            with pytest.raises(asyncio.CancelledError):
                await task
            if phase == "cancel":
                assert conn.closed
                if pooled:
                    assert pool.stats().discards == pool.stats().cancellations == 1
            elif pooled:
                async with pool.acquire() as reused:
                    assert await reused.ping()
                assert pool.stats().connects == 1 and pool.stats().discards == 0
            else:
                assert await conn.ping()
        if not pooled:
            await conn.close()
        await pool.close()

    with capture(peer) as settings:
        asyncio.run(run())


_ROLLBACK_FACTS = {
    "before": "ROLLBACK was not attempted because the connection or cursor was busy.",
    "awaiting": "ROLLBACK outcome is unknown. Sending began without complete confirmation. No rollback was replayed.",
    "server_err": "The server returned an error for ROLLBACK. Rollback was not confirmed.",
    "after": "ROLLBACK of the current transaction was confirmed; earlier commits and nontransactional effects are not undone.",
}


@pytest.mark.parametrize("pooled", [False, True])
@pytest.mark.parametrize("library", [False, True])
@pytest.mark.parametrize("outcome", list(_ROLLBACK_FACTS))
def test_managed_rollback_fact(pooled: bool, library: bool, outcome: str) -> None:
    received = Event()
    respond = Event()

    def peer(sock: socket.socket) -> None:
        begin(sock)
        if outcome == "before":
            assert _request(sock) == b"\x0e"
            received.set()
            assert respond.wait(4)
            _send(sock, [_ok(3)])
            if pooled:
                silence(sock)
            else:
                quit_only(sock)
            return
        assert _request(sock) == b"\x03ROLLBACK AND NO CHAIN NO RELEASE"
        if outcome == "awaiting":
            return
        if outcome == "server_err":
            _send(sock, [b"\xff\x6c\x06#45000rollback denied"])
            silence(sock)
        else:
            _send(sock, [_ok()])
            acknowledge(sock, b"\x0e")
            quit_only(sock)

    async def run() -> None:
        pool = AsyncPool(settings, max_size=1)
        conn = None if pooled else await aconnect(settings)
        manager: Any = pool.transaction() if conn is None else conn.transaction()
        primary = (OperationalError("business", code=65537, is_server_error=False)
                   if library else ValueError("business"))
        cause = RuntimeError("original")
        pending = None
        with pytest.raises(type(primary)) as caught:
            async with manager as target:
                if conn is None:
                    conn = target
                assert conn is not None
                if outcome == "before":
                    pending = asyncio.create_task(conn.ping())
                    await wait_until(received.is_set)
                try:
                    raise cause
                except RuntimeError:
                    raise primary from cause
        assert caught.value is primary
        assert primary.__cause__ is cause and primary.__context__ is cause
        notes = primary.__notes__
        facts = [note for note in notes if "ROLLBACK" in note]
        assert len(facts) == 1
        if outcome == "before":
            assert facts[0].startswith(_ROLLBACK_FACTS[outcome])
            assert pending is not None
            respond.set()
            assert await pending
        else:
            assert facts == [_ROLLBACK_FACTS[outcome]]
        assert conn is not None
        if outcome != "after":
            assert any(note.startswith("Additional failure at transaction.rollback") for note in notes)
            if isinstance(primary, OperationalError):
                detail = primary.error_info.additional_errors[0]
                assert detail.stage == "transaction.rollback"
                assert detail.is_server_error is (outcome == "server_err")
                assert detail.code == {"before": 65546, "awaiting": 65548, "server_err": 1644}[outcome]
            if outcome != "before":
                assert conn.closed
        elif pooled:
            async with pool.acquire() as reused:
                assert await reused.ping()
            assert pool.stats().connects == 1 and pool.stats().discards == 0
        else:
            assert await conn.ping()
        if not pooled:
            await conn.close()
        await pool.close()

    with capture(peer) as settings:
        asyncio.run(run())


@pytest.mark.parametrize("pooled", [False, True])
def test_managed_commit_error_keeps_rollback_fact(pooled: bool) -> None:
    def peer(sock: socket.socket) -> None:
        begin(sock)
        assert _request(sock) == b"\x03COMMIT AND NO CHAIN NO RELEASE"
        _send(sock, [b"\xff\x28\x04#42000commit denied"])
        assert _request(sock) == b"\x03ROLLBACK AND NO CHAIN NO RELEASE"
        _send(sock, [b"\xff\x6c\x06#45000rollback denied"])
        silence(sock)

    async def run() -> None:
        pool = AsyncPool(settings, max_size=1)
        conn = None if pooled else await aconnect(settings)
        manager: Any = pool.transaction() if conn is None else conn.transaction()
        with pytest.raises(SQLAeroError) as caught:
            async with manager:
                pass
        primary = caught.value
        assert primary.code == 1064 and primary.is_server_error
        assert primary.__notes__.count(_ROLLBACK_FACTS["server_err"]) == 1
        detail, = primary.error_info.additional_errors
        assert detail.stage == "transaction.rollback" and detail.code == 1644 and detail.is_server_error
        await pool.close()

    with capture(peer) as settings:
        asyncio.run(run())


@pytest.mark.parametrize("confirmed", [False, True])
def test_managed_rollback_local_failure(confirmed: bool) -> None:
    def peer(sock: socket.socket) -> None:
        begin(sock)
        if confirmed:
            acknowledge(sock, b"\x03ROLLBACK AND NO CHAIN NO RELEASE")
            quit_only(sock)
        else:
            silence(sock)

    async def run() -> None:
        conn = await aconnect(settings)
        original = _async_bridge._run

        async def fail(operation: Any) -> None:
            if confirmed:
                await original(operation)
            else:
                operation.cancel()
            raise RuntimeError("local failure")

        primary = ValueError("business")
        with pytest.raises(ValueError) as caught:
            with patch.object(_async_bridge, "_run", original):
                async with conn.transaction():
                    _async_bridge._run = fail
                    raise primary
        assert caught.value is primary
        expected = (_ROLLBACK_FACTS["after"] if confirmed
                    else "ROLLBACK was not attempted. No rollback request was sent.")
        assert [note for note in primary.__notes__ if "ROLLBACK" in note] == [expected]
        assert conn.closed is not confirmed
        await conn.close()

    with capture(peer) as settings:
        asyncio.run(run())


@pytest.mark.parametrize("business", [False, True])
def test_managed_drain_error_then_rollback(business: bool) -> None:
    from sqlaero.errors import DatabaseError

    def peer(sock: socket.socket) -> None:
        begin(sock)
        assert _request(sock) == b"\x03SELECT 7"
        _send(sock, [*_rows([column("x")], [(b"7",)], status=3)[:2],
                     b"\xff\x6b\x06#02000drain rejected"])
        assert _request(sock) == b"\x03ROLLBACK AND NO CHAIN NO RELEASE"
        _send(sock, [b"\xff\x6c\x06#45000rollback denied"])
        silence(sock)

    async def run() -> None:
        conn = await aconnect(settings)
        error = OperationalError("business", code=65537, is_server_error=False)
        drain = OperationalError("drain", code=65537, is_server_error=False)
        # Inject the local failure only while materializing the stream error.
        original = DatabaseError.__init__

        def fail_drain(exc: DatabaseError, *args: Any, **kwargs: Any) -> None:
            original(exc, *args, **kwargs)
            if exc.code == 1643:
                raise drain

        with patch.object(DatabaseError, "__init__", fail_drain), pytest.raises(OperationalError) as caught:
            async with conn.transaction(streaming=True) as cursor:
                await cursor.execute("SELECT 7")
                if business:
                    raise error
        primary = caught.value
        assert conn.closed
        if business:
            assert primary is error
            assert primary.error_info.additional_errors[0].code == drain.code
        else:
            assert primary is drain
        assert primary.__notes__.count(_ROLLBACK_FACTS["server_err"]) == 1
        details = primary.error_info.additional_errors
        expected = ["transaction.drain"] if business else []
        assert [detail.stage for detail in details] == [*expected, "transaction.rollback"]
        assert details[-1].code == 1644 and details[-1].is_server_error

    with capture(peer) as settings:
        asyncio.run(run())


@pytest.mark.parametrize("pooled", [False, True])
@pytest.mark.parametrize("library", [False, True])
@pytest.mark.parametrize("sent", [False, True])
@pytest.mark.parametrize("interrupt", ["gc", "close", "throw"])
def test_managed_rollback_interrupted(
    pooled: bool, library: bool, sent: bool, interrupt: str,
) -> None:
    received = Event()

    def peer(sock: socket.socket) -> None:
        begin(sock)
        if sent:
            assert _request(sock) == b"\x03ROLLBACK AND NO CHAIN NO RELEASE"
            received.set()
        silence(sock)

    def business_error() -> BaseException:
        if library:
            return OperationalError("business", code=65537, is_server_error=False)
        return ValueError("business")

    async def run() -> None:
        pool = AsyncPool(settings, max_size=1)
        conn = None if pooled else await aconnect(settings)
        manager: Any = pool.transaction() if conn is None else conn.transaction()
        cause = RuntimeError("original")
        observed: list[BaseException] = []
        if interrupt == "gc":
            # Keep no reference to the business exception or its traceback until
            # the pending Task is finalized. Both can keep the coroutine alive.
            entered = Event()
            parked = Event()
            start = _async_bridge._Waiter.start

            def dispatch(waiter: _async_bridge._Waiter) -> None:
                if entered.is_set():
                    parked.set()
                else:
                    start(waiter)

            async def worker() -> None:
                try:
                    async with manager:
                        entered.set()
                        raise business_error() from cause
                except GeneratorExit as closing:
                    if closing.__context__ is not None:
                        observed.append(closing.__context__)

            loop = asyncio.get_running_loop()
            messages: list[str] = []
            previous = loop.get_exception_handler()
            loop.set_exception_handler(lambda _, context: messages.append(context["message"]))
            try:
                with nullcontext() if sent else patch.object(_async_bridge._Waiter, "start", dispatch):
                    task = asyncio.create_task(worker())
                    watch = weakref.ref(task)
                    await wait_until(received.is_set if sent else parked.is_set)
                    del task
                    gc.collect()
                    assert watch() is None
                assert messages == ["Task was destroyed but it is pending!"]
            finally:
                loop.set_exception_handler(previous)
            primary, = observed
        else:
            await manager.__aenter__()
            primary = business_error()
            primary.__cause__ = cause
            exit_coro = manager.__aexit__(type(primary), primary, None)
            exit_coro.send(None)
            if sent:
                await wait_until(received.is_set)
            if interrupt == "close":
                exit_coro.close()
            else:
                interruption = RuntimeError("interrupted")
                # __aexit__ records the secondary interruption and returns to
                # the caller, which still owns the primary business exception.
                with pytest.raises(StopIteration):
                    exit_coro.throw(interruption)
        await pool.close()
        assert type(primary) is (OperationalError if library else ValueError)
        assert primary.__cause__ is cause
        fact = (_ROLLBACK_FACTS["awaiting"] if sent
                else "ROLLBACK was not attempted. No rollback request was sent.")
        first, additional = primary.__notes__
        assert first == fact
        assert additional.startswith("Additional failure at transaction.rollback")
        if isinstance(primary, OperationalError):
            detail, = primary.error_info.additional_errors
            assert detail.stage == "transaction.rollback"

    with capture(peer) as settings:
        asyncio.run(run())


@pytest.mark.parametrize("control", [KeyboardInterrupt, SystemExit])
@pytest.mark.parametrize("pooled", [False, True])
@pytest.mark.parametrize("commit", [False, True])
def test_transaction_exit_control_flow(
    control: type[BaseException], pooled: bool, commit: bool,
) -> None:
    def peer(sock: socket.socket) -> None:
        begin(sock)
        silence(sock)

    async def run() -> None:
        pool = AsyncPool(settings, max_size=1)
        conn = None if pooled else await aconnect(settings)
        manager: Any = pool.transaction() if conn is None else conn.transaction()
        target = await manager.__aenter__()
        primary = None if commit else ValueError("business")
        exiting = manager.__aexit__(None if commit else ValueError, primary, None)
        exiting.send(None)
        interruption = control("interrupted")
        with pytest.raises(control) as caught:
            exiting.throw(interruption)
        assert caught.value is interruption
        assert target.closed
        if conn is not None:
            assert conn.closed
        assert pool.stats().total == pool.stats().leaks == 0
        await pool.close()

    with capture(peer) as settings:
        asyncio.run(run())


@pytest.mark.parametrize("pooled", [False, True])
def test_managed_commit_busy_rollback(pooled: bool) -> None:
    received = Event()
    reply = Event()

    def peer(sock: socket.socket) -> None:
        begin(sock)
        assert _request(sock) == b"\x03COMMIT AND NO CHAIN NO RELEASE"
        _send(sock, [b"\xff\x28\x04#42000commit denied"])
        assert _request(sock) == b"\x0e"
        received.set()
        assert reply.wait(4)
        _send(sock, [_ok(3)])
        if pooled:
            silence(sock)
        else:
            quit_only(sock)

    async def run() -> None:
        pool = AsyncPool(settings, max_size=1)
        conn = None if pooled else await aconnect(settings)
        manager: Any = pool.transaction() if conn is None else conn.transaction()
        target = await manager.__aenter__()
        if conn is None:
            conn = target
        assert conn is not None
        # The COMMIT ERR has released the wire. Let a sibling own it before
        # the transaction coroutine receives that error and tries ROLLBACK.
        parked: asyncio.Future[_async_bridge._Waiter] = asyncio.get_running_loop().create_future()

        def park(waiter: _async_bridge._Waiter) -> None:
            parked.set_result(waiter)

        with patch.object(_async_bridge._Waiter, "_wake", park):
            exiting = asyncio.create_task(manager.__aexit__(None, None, None))
            waiter = await asyncio.wait_for(parked, 4)
        ping = asyncio.create_task(conn.ping())
        await wait_until(received.is_set)
        waiter._wake()
        with pytest.raises(SQLAeroError) as caught:
            await exiting
        reply.set()
        assert await ping
        if not pooled:
            await conn.close()
        await pool.close()
        primary = caught.value
        assert primary.code == 1064 and primary.is_server_error
        detail = primary.error_info.additional_errors[0]
        assert detail.stage == "transaction.rollback" and detail.code == 65546
        assert not any("No transaction-control command was sent by this exit" in note
                       for note in primary.__notes__)
        assert [note for note in primary.__notes__ if "ROLLBACK" in note] == [
            "ROLLBACK was not attempted because the connection or cursor was busy. "
            "No rollback request was sent. The in-flight operation was not cancelled."
        ]

    with capture(peer) as settings:
        asyncio.run(run())


@pytest.mark.parametrize("limit", [1, 500, None])
def test_error_constructor_reenters_connection(limit: int | None) -> None:
    from tests._support.subprocess_runner import run_scripted_peer

    run_scripted_peer(f"limit = {limit!r}\n" + inspect.cleandoc("""
        import asyncio
        from unittest.mock import patch
        from sqlaero import AsyncConnection, aconnect, _async_bridge
        from sqlaero.errors import OperationalError, OperationalTimeoutError
        from tests._support.commands import quit_only, silence
        from tests._support.loopback import capture

        async def exercise():
            observed = []
            connections = []
            cls = OperationalTimeoutError if limit is None else OperationalError
            original = cls.__init__
            run = _async_bridge._run

            async def remember(*args, **kwargs):
                result = await run(*args, **kwargs)
                if isinstance(result, AsyncConnection):
                    connections.append(result)
                return result

            def observe(error, *args, **kwargs):
                original(error, *args, **kwargs)
                observed.append((error.code, connections[0].operation_timeout))

            with patch.object(_async_bridge, "_run", remember), patch.object(cls, "__init__", observe):
                try:
                    if limit is None:
                        conn = await aconnect(settings)
                        conn.operation_timeout = 1e-9
                        async with conn.transaction():
                            raise AssertionError("unexpected BEGIN")
                    else:
                        await aconnect(settings.replace(init_sql=["SELECT 1"], total_result_memory_limit=limit))
                except cls as error:
                    expected = 65544 if limit is None else 65538
                    assert error.code == expected and observed[0][0] == expected
                    assert observed[0][1] == connections[0].operation_timeout
                else:
                    raise AssertionError("missing resource or deadline error")
            assert cls.__init__ is original
            if limit is None:
                assert not conn.closed
                conn.operation_timeout = 5
                await conn.close()

        with capture(quit_only if limit is None else silence) as settings:
            asyncio.run(exercise())
    """))


def test_fixed_inputs_precede_closed_connection() -> None:
    async def run() -> None:
        conn: Any = await aconnect(settings)
        await conn.close()
        for factory in (conn.cursor, conn.transaction):
            with pytest.raises(TypeError):
                factory(prepared=1)
        for method in (conn.create_savepoint, conn.release_savepoint, conn.rollback_to_savepoint):
            for bad in ("", "a\x00b"):
                pending = method(bad)
                with pytest.raises(ValueError):
                    await pending
            with pytest.raises(TypeError):
                await method(None)
        for setter in (conn.set_multi_statements, conn.set_autocommit):
            with pytest.raises(TypeError):
                await setter(1)
        for setter in (conn.set_wait_timeout, conn.set_net_read_timeout,
                       conn.set_net_write_timeout, conn.set_innodb_lock_wait_timeout):
            with pytest.raises(ValueError):
                await setter(0)

    with capture(quit_only) as settings:
        asyncio.run(run())


def test_rollback_remote_failure_settles_checkout() -> None:
    def server(peer: socket.socket) -> None:
        begin(peer)
        assert _request(peer) == b"\x03ROLLBACK AND NO CHAIN NO RELEASE"
        _send(peer, [b"\xff\x28\x04#42000bad"])
        silence(peer)

    async def run() -> None:
        pool = AsyncPool(settings, max_size=1)
        scope = pool.acquire()
        conn = await scope.__aenter__()
        await conn.begin()
        primary = OperationalError("body", code=1040)
        await scope.__aexit__(type(primary), primary, None)
        detail, = primary.error_info.additional_errors
        assert primary.code == 1040
        assert detail.stage == "connection.close" and detail.code == 1064 and detail.is_server_error
        assert conn.closed
        stats = pool.stats()
        assert stats.total == stats.in_use == 0 and stats.discards == 1
        await pool.close()

    with capture(server) as settings:
        asyncio.run(run())


@pytest.mark.parametrize("first_step", [False, True])
def test_scope_return_factory_failure_keeps_business_error(first_step: bool) -> None:
    async def run() -> None:
        pool = AsyncPool(settings, max_size=1)
        scope = pool.acquire()
        conn = await scope.__aenter__()
        original = ValueError("body")
        failure = MemoryError("return")
        pending = scope.__aexit__(ValueError, original, None)

        async def first(_: object) -> None:
            raise failure

        def create(_: object) -> None:
            raise failure

        with patch.object(_async_bridge, "_drive", first if first_step else create):
            await pending
        assert conn.closed and pool.stats().discards == 1
        assert pool.stats().in_use == pool.stats().leaks == 0
        assert len(original.__notes__) == 1 and "connection.close" in original.__notes__[0]
        await pool.close()

    with capture(silence) as settings:
        asyncio.run(run())
