"""Observe every client byte after a known command boundary on loopback."""
# pyright: reportPrivateUsage=false

import asyncio
from collections.abc import Callable, Generator
from concurrent.futures import Future, ThreadPoolExecutor
from contextlib import contextmanager
from importlib.util import find_spec
from pathlib import Path
import socket
import struct
import time
from threading import Event
from typing import Any
from unittest.mock import patch

import pytest
from sqlaero import AsyncConnection, AsyncPool, ConnectOptions, CustomEscape, SSL, aconnect
from sqlaero import AsyncArrowCursor, _async_bridge, errors
from sqlaero.errors import InterfaceError, OperationalTimeoutError, SQLAeroError
from test_buffered_reader import column
from test_streaming_state_machine import _initialize, _session_settings, _ok, _request, _rows, _send


@contextmanager
def capture(
    *scripts: Callable[[socket.socket], None], raw: bool = False, database: bytes | None = None,
) -> Generator[ConnectOptions]:
    with socket.socket() as listener, ThreadPoolExecutor(len(scripts) + 1) as workers:
        listener.bind(("127.0.0.1", 0))
        listener.listen()
        listener.settimeout(8)

        def handle(slot: Future[socket.socket], script: Callable[[socket.socket], None]) -> None:
            with slot.result() as peer:
                peer.settimeout(8)
                if not raw:
                    _initialize(peer, True, database=database)
                script(peer)

        slots = [Future[socket.socket]() for _ in scripts]
        started = Event()

        def serve() -> None:
            try:
                started.set()
                for slot in slots:
                    # A failed thread start can leave serve queued for a released handler.
                    if slot.cancelled():
                        return
                    conn, _ = listener.accept()
                    slot.set_result(conn)
            finally:
                for slot in slots:
                    slot.cancel()
            for job in jobs:
                job.result()

        try:
            # Reserve every handler before short-lived peers can return workers to the pool.
            jobs = [workers.submit(handle, slot, script) for slot, script in zip(slots, scripts)]
            server = workers.submit(serve)
            # Keep startup cleanup active until serve has entered its try block.
            if not started.wait(8):
                raise TimeoutError("loopback server did not start")
        except BaseException:
            # Submission can be interrupted before serve can release waiting handlers.
            for slot in slots:
                slot.cancel()
            raise

        yield ConnectOptions(user="fixture", port=listener.getsockname()[1],
                             ssl=SSL(mode="DISABLED"), operation_timeout=5)
        server.result()


def silence(peer: socket.socket) -> None:
    tail = bytearray()
    while chunk := peer.recv(4096):
        tail.extend(chunk)
    assert tail == b""


def quit_only(peer: socket.socket) -> None:
    assert _request(peer) == b"\x01"
    silence(peer)


async def wait_until(ready: Callable[[], bool]) -> None:
    async with asyncio.timeout(4):
        while not ready():
            await asyncio.sleep(0.001)


async def checkout(pool: AsyncPool) -> AsyncConnection:
    return await pool.acquire()


@pytest.mark.parametrize("kind", ["transaction", "pool_transaction", "stream", "pool_stream",
                                  "direct", "connection", "clean", "dirty"])
def test_cancel_exit(kind: str) -> None:
    pooled = kind in ("pool_transaction", "pool_stream", "clean", "dirty")

    def original(peer: socket.socket) -> None:
        if kind in ("transaction", "pool_transaction", "dirty"):
            assert _request(peer) == b"\x03START TRANSACTION"
            _send(peer, [_ok(3)])
        if kind in ("stream", "pool_stream"):
            assert _request(peer) == b"\x03SELECT 1"
            # Withhold rows and EOF so even a read-only drain would stall.
            _send(peer, _rows([column("x")], [(b"1",)])[:2])
        if kind == "clean":
            assert _request(peer) == b"\x0e"
            _send(peer, [_ok()])
            quit_only(peer)
        else:
            silence(peer)

    async def run(settings: ConnectOptions) -> None:
        pool = AsyncPool(settings, max_size=1)
        conn = None
        first = second = None
        manager: Any
        if kind == "pool_transaction":
            manager = pool.transaction()
        elif kind in ("direct", "clean", "dirty"):
            manager = pool.acquire() if pooled else aconnect(settings)
        else:
            conn = await (pool.acquire() if pooled else aconnect(settings))
            if kind == "connection":
                manager = conn
            elif kind == "transaction":
                manager = conn.transaction()
            else:
                manager = conn.cursor(streaming=True)
        yielded = Event()
        error = asyncio.CancelledError("body")
        with pytest.raises(asyncio.CancelledError) as caught:
            async with manager as value:
                if kind in ("direct", "clean", "dirty", "pool_transaction"):
                    conn = value
                if kind == "dirty":
                    assert conn is not None
                    await conn.begin()
                if kind in ("stream", "pool_stream"):
                    await value.execute("SELECT 1")
                if pooled:
                    first = asyncio.create_task(checkout(pool))
                    second = asyncio.create_task(checkout(pool))
                    await wait_until(lambda: pool.stats().waiting == 2)
                asyncio.get_running_loop().call_soon(yielded.set)
                raise error
        assert caught.value is error and not yielded.is_set()
        assert conn is not None and conn.closed
        if pooled:
            assert first is not None and second is not None
            successor = await asyncio.wait_for(first, 4)
            assert not second.done()
            if kind == "clean":
                assert await successor.ping()
            assert pool.stats().discards == int(kind != "clean")
            assert pool.stats().cancellations == int(kind != "clean")
            await successor.close()
            await (await asyncio.wait_for(second, 4)).close()
        await pool.close()

    scripts = [original]
    if pooled and kind != "clean":
        scripts.append(quit_only)
    with capture(*scripts) as settings:
        asyncio.run(run(settings))


@pytest.mark.parametrize("mode", ["body", "close", "deadline"])
def test_cancel_pool_shutdown(monkeypatch: pytest.MonkeyPatch, mode: str) -> None:
    async def run(settings: ConnectOptions) -> None:
        pool = AsyncPool(settings, min_size=2)
        if mode == "body":
            yielded = Event()
            with pytest.raises(asyncio.CancelledError):
                async with pool:
                    assert pool.stats().idle == 2
                    asyncio.get_running_loop().call_soon(yielded.set)
                    raise asyncio.CancelledError
            assert not yielded.is_set()
        else:
            await pool.open()
            held: list[object] = []
            def hold(waiter: object) -> None:
                held.append(waiter)

            monkeypatch.setattr(_async_bridge._Waiter, "start", hold)
            task = asyncio.create_task(pool.close())
            await wait_until(lambda: len(held) == 2)
            if mode == "close":
                task.cancel()
                with pytest.raises(asyncio.CancelledError):
                    await task
            else:
                await asyncio.wait_for(task, 4)
        assert pool.closed and pool.stats().total == 0

    with capture(silence, silence) as settings:
        asyncio.run(run(settings))


def test_cancel_before_and_after_send() -> None:
    sent = Event()

    def script(peer: socket.socket) -> None:
        assert _request(peer) == b"\x0e"
        _send(peer, [_ok()])
        assert _request(peer) == b"\x03DO 2"
        sent.set()
        silence(peer)

    async def run(settings: ConnectOptions) -> None:
        conn = await aconnect(settings)
        cur = conn.cursor()

        def convert(value: object) -> str:
            task = asyncio.current_task()
            assert task is not None
            task.cancel("before")
            return str(value)

        with pytest.raises(asyncio.CancelledError, match="before"):
            await asyncio.create_task(cur.executemany("DO %s", [(CustomEscape(1, convert),)]))
        assert await conn.ping()
        pending = asyncio.create_task(cur.execute("DO 2"))
        await wait_until(sent.is_set)
        pending.cancel()
        with pytest.raises(asyncio.CancelledError):
            await pending
        assert conn.closed

    with capture(script) as settings:
        asyncio.run(run(settings))


def test_rollback_failure_preserves_primary() -> None:
    def script(peer: socket.socket) -> None:
        assert _request(peer) == b"\x03START TRANSACTION"
        _send(peer, [_ok(3)])
        assert _request(peer) == b"\x03ROLLBACK AND NO CHAIN NO RELEASE"
        _send(peer, [b"\xff\x28\x04#42000bad"])
        silence(peer)

    async def run(settings: ConnectOptions) -> None:
        conn = await aconnect(settings)
        primary = InterfaceError("body", code=65537, is_server_error=False)
        with pytest.raises(InterfaceError) as caught:
            async with conn.transaction():
                raise primary
        assert caught.value is primary and conn.closed
        assert primary.error_info.additional_errors[0].code == 1064

    with capture(script) as settings:
        asyncio.run(run(settings))

def acknowledge(p: socket.socket, b: bytes, status: int = 2) -> None:
    got = _request(p)
    assert got == b, (got, b)
    _send(p, [_ok(status)])


def begin(p: socket.socket) -> None:
    acknowledge(p, b"\x03START TRANSACTION", 3)


def dirty(p: socket.socket, st: int = 2) -> None:
    acknowledge(p, b"\x03SET @dirty=1", st)


async def mark_dirty(c: AsyncConnection) -> None:
    await c.cursor().execute("SET @dirty=1")


async def cleanup(tier: int, mode: str, business: bool) -> None:
    seen = Event()

    def peer(p: socket.socket) -> None:
        (begin if tier == 2 else dirty)(p)
        got = _request(p)
        assert got == (
            b"\x03ROLLBACK AND NO CHAIN NO RELEASE" if tier == 2 else b"\x1f"
        ), got
        seen.set()
        if mode == "err":
            _send(p, [b"\xff\x28\x04#42000syntax error"])
        if mode != "eof":
            silence(p)

    with capture(peer, database=b"fixture") as cfg:
        pool = AsyncPool(cfg.replace(connect_timeout=0.25, database="fixture"))
        error = ValueError("boom")

        async def body() -> None:
            async with pool.acquire() as c:
                if tier == 2:
                    await c.begin()
                else:
                    await mark_dirty(c)
                if business:
                    raise error

        try:
            if business:
                with pytest.raises(ValueError) as exc:
                    await body()
                assert (
                    exc.value is error
                    and getattr(error, "additional_errors", ()) == ()
                    and (not getattr(error, "__notes__", []))
                )
            elif mode == "cancel":
                task = asyncio.create_task(body())
                await wait_until(seen.is_set)
                task.cancel()
                stats(pool, in_use=0, discards=1, cancellations=1)
                with pytest.raises(asyncio.CancelledError):
                    await task
            else:
                await body()
            st = pool.stats()
            assert (
                seen.is_set()
                and st.discards == 1
                and (st.cancellations == int(mode == "cancel"))
                and (st.total == 0)
            )
        finally:
            await pool.close()


@pytest.mark.parametrize("tier", [2, 3])
def test_pool_transaction_reset_budget(tier: int) -> None:
    async def run() -> None:
        def peer(p: socket.socket) -> None:
            begin(p)
            if tier == 2:
                # A confirmed COMMIT can still report an active transaction.
                acknowledge(p, b"\x03COMMIT AND NO CHAIN NO RELEASE", 3)
                assert _request(p) == b"\x03ROLLBACK AND NO CHAIN NO RELEASE"
                time.sleep(0.15)
                _send(p, [_ok()])
                quit_only(p)
                return
            dirty(p, 3)
            acknowledge(p, b"\x03COMMIT AND NO CHAIN NO RELEASE")
            assert _request(p) == b"\x1f"
            time.sleep(0.15)
            _send(p, [_ok()])
            acknowledge(p, b"\x02fixture")
            acknowledge(p, b"\x1b\x00\x00")
            _session_settings(p, b"fixture")
            quit_only(p)

        with capture(peer, database=b"fixture") as cfg:
            pool = AsyncPool(
                cfg.replace(
                    operation_timeout=0.05, connect_timeout=1.5, database="fixture"
                ),
                acquire_timeout=1.5,
            )
            try:
                async with pool.transaction() as c:
                    if tier == 3:
                        await mark_dirty(c)
                    await asyncio.sleep(0.08)
                st = pool.stats()
                assert st.discards == 0 and st.resets == 1 and st.idle == 1
                async with pool.acquire():
                    assert pool.stats().connects == 1
            finally:
                await pool.close()

    asyncio.run(run())


@pytest.mark.parametrize("business", [False, True])
def test_pool_transaction_closed_inside(business: bool) -> None:
    async def run() -> None:
        primary = ValueError("boom")

        def peer(p: socket.socket) -> None:
            begin(p)
            acknowledge(p, b"\x03ROLLBACK AND NO CHAIN NO RELEASE")
            quit_only(p)

        with capture(peer) as cfg:
            pool = AsyncPool(cfg)
            try:
                with pytest.raises(
                    ValueError if business else errors.InterfaceError
                ) as exc:
                    async with pool.transaction() as c:
                        await c.close()
                        if business:
                            raise primary
                if business:
                    assert exc.value is primary and any(
                        (
                            "ROLLBACK was not attempted because the connection is retired"
                            in n
                            for n in exc.value.__notes__
                        )
                    )
                else:
                    assert isinstance(exc.value, InterfaceError) and exc.value.code == 65537
                assert pool.stats().in_use == 0
            finally:
                await pool.close()
            assert pool.stats().total == 0

    asyncio.run(run())


@pytest.mark.parametrize("dial", [False, True])
def test_queued_grant_expires_before_io(dial: bool) -> None:
    async def run() -> None:
        with capture(*([silence, quit_only] if dial else [quit_only])) as cfg:
            pool = AsyncPool(
                cfg, max_size=1, acquire_timeout=0.15, max_lifetime=0.3 if dial else None
            )
            try:
                c = await pool.acquire()
                if dial:
                    await asyncio.sleep(0.34)
                task = asyncio.create_task(checkout(pool))
                await wait_until(lambda: pool.stats().waiting == 1)
                await c.close()
                assert (pool.stats().connecting if dial else pool.stats().in_use) == 1
                time.sleep(0.23)
                with pytest.raises(errors.OperationalTimeoutError) as exc:
                    await task
                assert exc.value.code == 65557
                st = pool.stats()
                assert (
                    st.timeouts == 1
                    and st.discards == st.connect_errors == st.cancellations == 0
                    and (st.idle == int(not dial))
                )
                async with pool.acquire():
                    assert pool.stats().connects == 1 + int(dial)
            finally:
                await pool.close()

    asyncio.run(run())


def test_return_local_errors() -> None:
    async def run() -> None:
        seen = Event()
        release = Event()

        def peer(p: socket.socket) -> None:
            assert _request(p) == b"\x0e"
            seen.set()
            assert release.wait(4)
            _send(p, [_ok()])
            quit_only(p)

        with capture(peer) as cfg:
            pool = AsyncPool(cfg)
            try:
                c = await pool.acquire()
                with pytest.raises(errors.InterfaceError) as exc:
                    await asyncio.to_thread(asyncio.run, c.close())
                assert exc.value.code == 65560
                task = asyncio.create_task(c.ping())
                await wait_until(seen.is_set)
                with pytest.raises(errors.InterfaceBusyError) as exc:
                    await c.close()
                assert exc.value.code == 65546
                release.set()
                assert await task
                await c.close()
                assert pool.stats().idle == 1
            finally:
                release.set()
                await pool.close()

    asyncio.run(run())


def expect_command(
    peer: socket.socket, expected: bytes, response: bytes | None = None
) -> None:
    got = _request(peer)
    assert got == expected, (got, expected)
    if response:
        _send(peer, [response])


DUPLICATE_KEY = b"\xff\x26\x04#23000duplicate"


def refresh(p: socket.socket, err: bool = False) -> None:
    got = _request(p)
    assert got.startswith(b"\x03SELECT @@SESSION.character_set_client,"), got
    vals = (b"utf8mb4",) * 3 + (b"utf8mb4_0900_ai_ci", b"", b"+00:00")
    _send(
        p,
        [DUPLICATE_KEY]
        if err
        else _rows([column(f"f{i}") for i in range(6)], [vals], status=3),
    )


async def duplicate(c: AsyncConnection) -> None:
    with pytest.raises(SQLAeroError) as e:
        await c.cursor().execute("BAD")
    assert e.value.code == 1062


def test_savepoints() -> None:

    def server(p: socket.socket) -> None:
        expect_command(p, b"\x03START TRANSACTION", _ok(3))
        for unknown in [True, False]:
            for sql in (b"SAVEPOINT", b"ROLLBACK TO SAVEPOINT", b"RELEASE SAVEPOINT"):
                if unknown:
                    expect_command(p, b"\x03BAD", DUPLICATE_KEY)
                    refresh(p)
                expect_command(p, b"\x03" + sql + b" `sp1`", _ok(3))
        expect_command(p, b"\x03BAD", DUPLICATE_KEY)
        refresh(p, True)
        expect_command(p, b"\x0e", _ok(3))
        quit_only(p)

    async def run() -> None:
        async with aconnect(settings) as c:
            await c.begin()
            for unknown in [True, False]:
                for op in (
                    c.create_savepoint,
                    c.rollback_to_savepoint,
                    c.release_savepoint,
                ):
                    if unknown:
                        await duplicate(c)
                        for name, error in [
                            ("", ValueError),
                            ("a\x00b", ValueError),
                            (42, TypeError),
                        ]:
                            with pytest.raises(error):
                                invalid: Any = name
                                await op(invalid)
                        task = asyncio.create_task(op("cancel"))
                        await asyncio.sleep(0)
                        task.cancel()
                        with pytest.raises(asyncio.CancelledError):
                            await task
                        assert not c.closed
                    await op("sp1")
            await duplicate(c)
            with pytest.raises(SQLAeroError) as e:
                await c.create_savepoint("err")
            assert e.value.code == 1062 and await c.ping()
            assert "The current request was not sent." in e.value.__notes__

    with capture(server) as settings:
        asyncio.run(run())


@pytest.mark.parametrize("cancel", [True, False])
@pytest.mark.parametrize("refreshing", [True, False])
def test_savepoint_refresh_or_ping_interruption(cancel: bool, refreshing: bool) -> None:
    sent = Event()

    def server(p: socket.socket) -> None:
        if refreshing:
            expect_command(p, b"\x03BAD", DUPLICATE_KEY)
            assert _request(p).startswith(b"\x03SELECT @@SESSION.character_set_client,")
        else:
            expect_command(p, b"\x0e")
        sent.set()
        silence(p)

    async def run() -> None:
        c = await aconnect(settings)
        if refreshing:
            await duplicate(c)
        c.operation_timeout = 2 if cancel else 0.12
        task = asyncio.create_task(c.create_savepoint("sp") if refreshing else c.ping())
        await wait_until(sent.is_set)
        if cancel:
            task.cancel()
            with pytest.raises(asyncio.CancelledError):
                await task
        elif refreshing:
            with pytest.raises(OperationalTimeoutError) as e:
                await task
            assert "The current request was not sent." in e.value.__notes__
        else:
            assert await task is False
        assert c.closed and await c.ping() is False

    with capture(server) as settings:
        asyncio.run(run())


@pytest.mark.parametrize("reset", [False, True])
def test_ping_after_deferred_statement_close(reset: bool) -> None:
    done = Event()

    def server(p: socket.socket) -> None:
        expect_command(p, b"\x16DO 1", b"\x00\t" + bytes(10))
        assert _request(p)[:5] == b"\x17\t\x00\x00\x00"
        _send(p, [_ok()])
        if reset:
            p.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, struct.pack("ii", 1, 0))
            p.close()
        done.set()
        if not reset:
            expect_command(p, b"\x19\t\x00\x00\x00")
            expect_command(p, b"\x0e", _ok())
            quit_only(p)

    async def run() -> None:
        c = await aconnect(settings.replace(statement_cache_size=0))
        cur = c.cursor(prepared=True)
        await cur.execute("DO 1")
        await wait_until(done.is_set)
        await asyncio.sleep(0.04)
        assert await c.ping() is (not reset)
        assert c.closed is reset
        await c.close()

    with capture(server) as settings:
        asyncio.run(run())


@pytest.mark.parametrize("hang", [True, False])
def test_pool_ping_and_rollback_budget(hang: bool) -> None:

    def server(p: socket.socket) -> None:
        expect_command(p, b"\x0e")
        if hang:
            return silence(p)
        time.sleep(0.15)
        _send(p, [_ok()])
        expect_command(p, b"\x03START TRANSACTION", _ok(3))
        expect_command(p, b"\x03ROLLBACK AND NO CHAIN NO RELEASE")
        time.sleep(0.15)
        _send(p, [_ok()])
        quit_only(p)

    async def run() -> None:
        pool = AsyncPool(
            settings.replace(operation_timeout=0.05, connect_timeout=1.5),
            max_size=1,
            acquire_timeout=0.35 if hang else 1.5,
        )
        await pool.open()
        await asyncio.sleep(0.55)
        if hang:
            with pytest.raises(OperationalTimeoutError) as e:
                await pool.acquire()
            assert (
                e.value.code == 65557
                and pool.stats().timeouts == pool.stats().discards == 1
            )
        else:
            c = await pool.acquire()
            await c.begin()
            await c.close()
            assert (
                pool.stats().idle == 1
                and pool.stats().connects == 1
                and (pool.stats().timeouts == pool.stats().discards == 0)
            )
        await pool.close()

    with capture(server) as settings:
        asyncio.run(run())


def test_transaction_preflight_reuse() -> None:
    has_arrow = find_spec("pyarrow") is not None

    def server(p: socket.socket) -> None:
        for _ in range(3 + int(has_arrow)):
            expect_command(p, b"\x03START TRANSACTION", _ok(3))
            expect_command(p, b"\x03COMMIT AND NO CHAIN NO RELEASE", _ok())
        quit_only(p)

    async def run() -> None:
        c = await aconnect(settings)
        with pytest.raises(TypeError):
            getattr(c, "transaction")(cursor=object)
        c.decode_json = True
        arrow = c.transaction(cursor=AsyncArrowCursor)
        for _ in range(2):
            with pytest.raises(SQLAeroError) as e:
                await arrow.__aenter__()
            assert (
                e.value.error_info.stage == "transaction.enter"
                and e.value.code != 65537
            )
        c.decode_json = False
        if has_arrow:
            async with arrow:
                pass
        expired = c.transaction()
        c.operation_timeout = 1e-09
        with pytest.raises(SQLAeroError) as e:
            await expired.__aenter__()
        assert e.value.error_info.stage == "transaction.enter" and e.value.code == 65544
        c.operation_timeout = 2
        async with expired:
            pass
        nested = c.transaction()
        async with c.transaction():
            with pytest.raises(SQLAeroError) as e:
                await nested.__aenter__()
            assert (
                e.value.error_info.stage == "transaction.enter"
                and e.value.code == 65537
            )
        async with nested:
            pass
        with pytest.raises(SQLAeroError) as e:
            await nested.__aenter__()
        assert e.value.error_info.stage == "transaction.enter" and e.value.code == 65537
        closed = c.transaction()
        await c.close()
        with pytest.raises(SQLAeroError) as e:
            await closed.__aenter__()
        assert e.value.error_info.stage == "transaction.enter"

    with capture(server) as settings:
        asyncio.run(run())


@pytest.mark.parametrize("prepared", [False, True])
@pytest.mark.parametrize("pooled", [False, True])
def test_cancel_buffered_sibling(prepared: bool, pooled: bool) -> None:
    async def run() -> None:
        seen, release = (Event(), Event())

        def server(p: socket.socket) -> None:
            if prepared:
                assert _request(p) == b"\x16SELECT 1"
                _send(p, [b"\x00*" + bytes(3) + b"\x01" + bytes(6), column("x")])
                assert _request(p).startswith(b"\x17*")
                _send(p, _rows([column("x")], []))
            q = _request(p)
            if prepared:
                assert q == b"\x19*" + bytes(3), q
                q = _request(p)
            assert q == b"\x03SELECT 2", q
            seen.set()
            assert release.wait(4)
            _send(p, _rows([column("x")], [(b"2",)]))
            assert _request(p) == b"\x03SELECT 1"
            _send(p, _rows([column("x")], [(b"1",)]))
            quit_only(p)

        with capture(server) as settings:
            settings = settings.replace(statement_cache_size=0)
            pool = AsyncPool(settings, max_size=1) if pooled else None
            conn = await (pool.acquire() if pool is not None else aconnect(settings))
            c = conn.cursor(prepared=prepared)
            if prepared:
                await c.execute("SELECT 1")
            other = conn.cursor()
            task = asyncio.create_task(other.execute("SELECT 2"))
            await wait_until(seen.is_set)

            async def cancel_body() -> None:
                async with c:
                    raise asyncio.CancelledError

            with pytest.raises(asyncio.CancelledError):
                await cancel_body()
            assert c.closed and (not conn.closed) and (not task.done())
            release.set()
            await task
            assert await other.fetchone() == (2,)
            await other.execute("SELECT 1")
            assert await other.fetchone() == (1,)
            await conn.close()
            if pool is not None:
                assert pool.stats().discards == 0 and pool.stats().idle == 1
                again = await pool.acquire()
                assert pool.stats().connects == 1
                await again.close()
                await pool.close()

    asyncio.run(run())


@pytest.mark.parametrize("streaming", [False, True])
@pytest.mark.parametrize(
    "method,args",
    [
        ("execute", ("DO %s", (1,))),
        ("executemany", ("DO %s", [(1,), (2,)])),
        ("callproc", ("managed", (1,))),
    ],
)
def test_prepare_stage(method: str, args: tuple[Any, ...], streaming: bool) -> None:
    async def run() -> None:
        def server(p: socket.socket) -> None:
            q = _request(p)
            assert q[0] == 22, q
            _send(p, [b"\xff\x6c\x06#45000CALL failed"])
            quit_only(p)

        with capture(server) as settings:
            conn = await aconnect(settings)
            c = conn.cursor(prepared=True, streaming=streaming)
            with pytest.raises(SQLAeroError) as caught:
                await getattr(c, method)(*args)
            assert caught.value.code == 1644
            assert caught.value.error_info.stage == "cursor." + method
            await conn.close()

    asyncio.run(run())


async def call_deadline(
    point: str, streaming: bool, combined: bool, close: bool = False
) -> None:
    received: list[bytes] = []

    def peer(sock: socket.socket) -> None:
        request = _request(sock)
        assert request.startswith(b"\x03SET @") and (b"CALL " in request) == combined
        sequence = 1

        def send(frames: list[bytes]) -> None:
            nonlocal sequence
            _send(sock, frames, first=sequence)
            sequence += len(frames)

        if point == "init":
            time.sleep(0.15)
        send([_ok(10 if combined else 2)])
        if point != "init":
            if not combined:
                assert _request(sock).startswith(b"\x03CALL ")
                sequence = 1
            if point == "business":
                send(_rows([column("x")], [], status=10))
            if point in ("business", "tail"):
                time.sleep(0.15)
            send([_ok(10 if combined else 2)])
            if point == "output":
                if not combined:
                    assert _request(sock).startswith(b"\x03SELECT @")
                    sequence = 1
                output = _rows([column("a")], [(b"7",)], status=10 if combined else 2)
                if combined and streaming:
                    send(output[:-1])
                    output = output[-1:]
                time.sleep(0.15)
                send(output)
        while True:
            data = sock.recv(4096)
            if not data:
                return
            received.append(data)

    with capture(peer) as opts:
        c = await aconnect(
            opts.replace(multi_statements=combined, operation_timeout=0.4)
        )
        cur = c.cursor(streaming=streaming)
        action = cur.callproc("managed", (5, None), parameter_modes=("IN", "OUT"))
        stage = "cursor.callproc"
        if streaming and point in ("business", "output"):
            await action
            if point == "business":
                assert await cur.fetchall() == ()
            assert cur.call_output_params is None
            action = cur.close() if close else cur.nextset()
            stage = "cursor.close" if close else "cursor.nextset"
        gate_delivery = combined and not streaming and point in ("business", "output")
        wakes = 0
        try:
            if gate_delivery:
                # Let SET and the next buffered response reach the driver before
                # stalling the third delivery on the event loop across the deadline.
                original_wake = _async_bridge._Waiter._wake

                def delay_third(self: _async_bridge._Waiter) -> None:
                    nonlocal wakes
                    wakes += 1
                    if wakes == 3:
                        time.sleep(0.65)
                    original_wake(self)

                _async_bridge._Waiter._wake = delay_third
                try:
                    await action
                finally:
                    _async_bridge._Waiter._wake = original_wake
            else:
                asyncio.get_running_loop().call_later(0.03, time.sleep, 0.65)
                await action
        except SQLAeroError as e:
            notes = [
                n
                for n in getattr(e, "__notes__", [])
                if "private cleanup confirmed=" in n
            ]
            output: Any = cur.call_output_params
            ping = await c.ping()
            assert e.code == 65544 and e.error_info.stage == stage
            assert c.closed is True and ping is False
            assert len(notes) == 1 and "private cleanup confirmed=false" in notes[0]
            assert (
                "CALL completion confirmed=" + str(point != "init").lower() in notes[0]
            )
            if gate_delivery:
                assert wakes == 3
                assert "complete OUT carrier received=" + str(point == "output").lower() in notes[0]
            assert "output committed=" + str(point == "output").lower() in notes[0]
            if point == "output":
                assert dict(output) == {1: 7}
                with pytest.raises(TypeError):
                    output[1] = 3
            else:
                assert output is None
        else:
            raise AssertionError("expected deadline")
        await cur.close()
        await c.close()
        if point == "output":
            assert cur.call_output_params and dict(cur.call_output_params) == {1: 7}
    assert not received, received


@pytest.mark.parametrize("close", [False, True])
@pytest.mark.parametrize("good", [0, 1])
def test_parallel_open_eof(close: bool, good: int) -> None:
    async def run() -> None:
        gate = Event()
        ready: list[socket.socket] = []

        def live(s: socket.socket) -> None:
            _initialize(s, True)
            if close:
                quit_only(s)
            else:
                silence(s)

        def fail(s: socket.socket) -> None:
            ready.append(s)
            assert gate.wait(3)

        with capture(*([live] * good + [fail] * 3), raw=True) as options:
            p = AsyncPool(options, min_size=3 + good, max_size=3 + good)
            t = asyncio.create_task(p.open())
            await wait_until(lambda: len(ready) == 3 and p.stats().idle == good)
            if close:
                await p.close()
            gate.set()
            # Let all three peers report EOF before the loop publishes the first failure.
            time.sleep(0.12)
            with pytest.raises(SQLAeroError) as exc:
                await t
            assert exc.value.code == 65548
            stats(
                p,
                total=0,
                connects=good,
                connect_errors=3,
                discards=good * int(not close),
                cancellations=0,
                connecting=0,
                idle=0,
                in_use=0,
            )
            await p.close()

    asyncio.run(run())


def stats(pool: AsyncPool, **expected: int) -> None:
    snapshot = pool.stats()
    for name, value in expected.items():
        assert getattr(snapshot, name) == value, (name, snapshot)


def test_late_open_after_reopen() -> None:
    async def run() -> None:
        def ready(s: socket.socket) -> None:
            _initialize(s, True)
            silence(s)

        def eof(s: socket.socket) -> None:
            pass

        def reopened(s: socket.socket) -> None:
            _initialize(s, True)
            quit_only(s)

        waiting = Event()

        def stall(s: socket.socket) -> None:
            waiting.set()
            silence(s)

        with capture(ready, ready, eof, eof, stall, *[reopened] * 5, raw=True) as opts:
            pool = AsyncPool(opts, min_size=5, max_size=5)
            owner = getattr(pool, "_start")(True)
            tasks: dict[int, asyncio.Task[Any]] = {}
            while (reservation := owner.reserve()) is not None:
                index, operation = reservation
                tasks[index] = asyncio.create_task(_async_bridge._initialized(operation))
            await wait_until(
                lambda: waiting.is_set() and sum((t.done() for t in tasks.values())) == 4
            )
            success: list[tuple[int, Any]] = []
            errors: list[tuple[int, Any]] = []
            pending: list[asyncio.Task[Any]] = []
            for index, task in tasks.items():
                if not task.done():
                    pending.append(task)
                elif task.exception():
                    assert getattr(task.exception(), "code") == 65548
                    errors.append((index, task.exception()))
                else:
                    success.append((index, task.result()))
            assert (len(success), len(errors), len(pending)) == (2, 2, 1)
            tasks.clear()
            # Hold back one success and one EOF across a fresh open generation.
            owner.connected(*success.pop(0))
            owner.failed(*errors[0])
            stats(pool, connects=1, discards=1, connect_errors=1, total=0)
            await pool.open()
            stats(pool, connects=6, connect_errors=1, discards=1, total=5, idle=5)
            owner.connected(*success.pop())
            owner.failed(*errors[1])
            stats(pool, connects=7, connect_errors=2, discards=2, total=5, idle=5)
            assert not pending[0].done()
            assert pending[0].cancel() is True
            owner.stop(False)
            with pytest.raises(asyncio.CancelledError):
                await pending[0]
            owner.stop(False)
            stats(
                pool,
                connects=7,
                connect_errors=2,
                discards=3,
                total=5,
                idle=5,
                cancellations=0,
                connecting=0,
                in_use=0,
            )
            await pool.close()
            stats(pool, total=0, connect_errors=2, discards=3, cancellations=0)

    asyncio.run(run())


@pytest.mark.parametrize("tier", [2, 3])
@pytest.mark.parametrize("mode", ["err", "eof", "timeout"])
@pytest.mark.parametrize("business", [False, True])
def test_pool_return_failure(tier: int, mode: str, business: bool) -> None:
    asyncio.run(cleanup(tier, mode, business))


@pytest.mark.parametrize("tier", [2, 3])
def test_pool_return_cancel(tier: int) -> None:
    asyncio.run(cleanup(tier, "cancel", False))


@pytest.mark.parametrize("streaming", [False, True])
@pytest.mark.parametrize("combined", [False, True])
@pytest.mark.parametrize("point", ["init", "business", "tail", "output"])
def test_call_delivery_deadline(point: str, streaming: bool, combined: bool) -> None:
    asyncio.run(call_deadline(point, streaming, combined))


@pytest.mark.parametrize("probe", [False, True])
def test_acquire_timeout_after_io(probe: bool) -> None:
    def server(peer: socket.socket) -> None:
        if probe:
            acknowledge(peer, b"\x0e")
            quit_only(peer)
        else:
            silence(peer)

    async def run() -> None:
        pool = AsyncPool(settings, max_size=1, acquire_timeout=0.2)
        original = _async_bridge._run

        async def delay_publication(*args: Any) -> Any:
            result = await original(*args)
            assert result is True
            time.sleep(0.25)
            return result

        try:
            if probe:
                await pool.open()
                await asyncio.sleep(0.55)
            with patch.object(
                _async_bridge, "_run", delay_publication if probe else original
            ):
                with pytest.raises(OperationalTimeoutError) as caught:
                    await pool.acquire()
            assert caught.value.code == 65557
            stats(
                pool,
                timeouts=1,
                discards=0,
                idle=int(probe),
                connect_errors=int(not probe),
            )
        finally:
            await pool.close()

    with capture(server, raw=not probe) as settings:
        asyncio.run(run())


@pytest.mark.parametrize("streaming", [False, True])
@pytest.mark.parametrize("rescue", ["ok", "err", "disconnect"])
def test_call_rescue_diagnostic(streaming: bool, rescue: str) -> None:
    def server(peer: socket.socket) -> None:
        request = _request(peer)
        assert request.startswith(b"\x03SET @") and b"CALL " in request
        business = _rows([column("business")], [], status=10)
        _send(peer, [_ok(10), *business, b"\xff\x6c\x06#45000CALL failed"])
        cleanup_request = _request(peer)
        assert cleanup_request.startswith(b"\x03SET @") and cleanup_request.endswith(
            b"=NULL"
        )
        if rescue == "disconnect":
            return
        if rescue == "err":
            _send(peer, [b"\xff\x28\x04#42000cleanup failed"])
            silence(peer)
        else:
            _send(peer, [_ok()])
            acknowledge(peer, b"\x0e")
            quit_only(peer)

    async def run() -> None:
        async with aconnect(settings) as conn:
            cur = conn.cursor(streaming=streaming)
            with pytest.raises(SQLAeroError) as caught:
                await cur.callproc("managed", (5, None), parameter_modes=("IN", "OUT"))
                assert streaming and await cur.fetchall() == ()
                await cur.nextset()
            assert caught.value.code == 1644 and cur.call_output_params is None
            notes = [
                n for n in caught.value.__notes__ if "private cleanup confirmed=" in n
            ]
            assert (
                len(notes) == 1
                and "private cleanup confirmed=" + str(rescue == "ok").lower()
                in notes[0]
            )
            assert conn.closed is (rescue != "ok")
            assert await conn.ping() is (rescue == "ok")

    with capture(server) as settings:
        asyncio.run(run())


@pytest.mark.parametrize("combined", [False, True])
@pytest.mark.parametrize("point", ["business", "output"])
def test_streaming_call_close_deadline(combined: bool, point: str) -> None:
    asyncio.run(call_deadline(point, True, combined, close=True))


@pytest.mark.parametrize("combined", [False, True])
def test_streaming_call_output_visibility(combined: bool) -> None:
    def server(peer: socket.socket) -> None:
        init = _request(peer)
        assert init.startswith(b"\x03SET @") and (b"CALL " in init) == combined
        business = _rows([column("value")], [], status=10)
        output = _rows([column("out")], [(b"4",)], status=10 if combined else 2)
        if combined:
            _send(peer, [_ok(10), *business, _ok(10), *output, _ok()])
        else:
            _send(peer, [_ok()])
            assert _request(peer).startswith(b"\x03CALL ")
            _send(peer, [*business, _ok()])
            assert _request(peer).startswith(b"\x03SELECT @")
            _send(peer, output)
            assert _request(peer).startswith(b"\x03SET @")
            _send(peer, [_ok()])
        quit_only(peer)

    async def run() -> None:
        async with aconnect(settings.replace(multi_statements=combined)) as conn:
            cur = conn.cursor(streaming=True)
            await cur.callproc("managed", (5, None), parameter_modes=("IN", "OUT"))
            assert await cur.fetchall() == () and cur.call_output_params is None
            assert await cur.nextset() and cur.description is None
            assert cur.call_output_params is None
            with pytest.raises(errors.InterfaceBusyError):
                await conn.cursor().execute("DO 3")
            assert await cur.nextset() is None
            assert cur.call_output_params == {1: 4}

    with capture(server) as settings:
        asyncio.run(run())


@pytest.mark.parametrize("timeout", [None, 3.0])
def test_local_grant_cancel_before_resume(timeout: float | None) -> None:
    def server(peer: socket.socket) -> None:
        expect_command(peer, b"\x03SELECT 3", _ok())
        quit_only(peer)

    async def run() -> None:
        pool = AsyncPool(settings, max_size=1, acquire_timeout=timeout)

        async def query(sql: str) -> None:
            async with pool.acquire() as connection:
                await connection.cursor().execute(sql)

        held = await pool.acquire()
        first = asyncio.create_task(query("SELECT 2"))
        await wait_until(lambda: pool.stats().waiting == 1)
        second = asyncio.create_task(query("SELECT 3"))
        await wait_until(lambda: pool.stats().waiting == 2)
        await held.close()
        stats(pool, waiting=1, in_use=1, idle=0)
        first.cancel()
        with pytest.raises(asyncio.CancelledError):
            await first
        await asyncio.wait_for(second, 4)
        stats(pool, waits=2, cancellations=1, idle=1, in_use=0, connects=1,
              acquires=2, waiting=0, timeouts=0, leaks=0)
        await pool.close()

    with capture(server) as settings:
        asyncio.run(run())


@pytest.mark.parametrize("mode", ["close", "lifetime", "idle", "ping"])
def test_local_grant_revalidation(mode: str) -> None:
    probing = Event()

    def server(peer: socket.socket) -> None:
        if mode == "ping":
            expect_command(peer, b"\x0e")
            probing.set()
        silence(peer)

    async def run() -> None:
        pool = AsyncPool(settings, min_size=0, max_size=1,
                         max_lifetime=0.3 if mode == "lifetime" else None,
                         max_idle_time=0.2 if mode == "idle" else None)
        held = await pool.acquire()
        task = asyncio.create_task(checkout(pool))
        await wait_until(lambda: pool.stats().waiting == 1)
        await held.close()
        stats(pool, waiting=0, in_use=1)
        if mode == "close":
            await pool.close()
            with pytest.raises(InterfaceError) as error:
                await task
            assert error.value.code == 65559
        elif mode == "ping":
            time.sleep(0.55)
            await wait_until(probing.is_set)
            task.cancel()
            with pytest.raises(asyncio.CancelledError):
                await task
            stats(pool, cancellations=1, discards=1)
        else:
            time.sleep(0.4)
            await (await task).close()
            stats(pool, expirations=1, connects=2, idle=1)
        await pool.close()
        stats(pool, total=0, in_use=0, waiting=0, leaks=0)

    with capture(*([server, quit_only] if mode in ("lifetime", "idle") else [server])) as settings:
        asyncio.run(run())


@pytest.mark.parametrize("early", [True, False])
def test_local_grant_attachment(early: bool) -> None:
    async def run() -> None:
        pool = AsyncPool(settings, max_size=1, acquire_timeout=None)
        held = await pool.acquire()
        operation = getattr(pool, "_start")(False)
        if early:
            await held.close()
            future = _async_bridge._Waiter(operation)
            operation.start(future)
            assert future.done()
            operation.cancel()
        else:
            # Keep the operation alive while the weak receiver disappears.
            import gc
            import weakref

            future = _async_bridge._Waiter(operation)
            operation.start(future)
            reference = weakref.ref(future)
            del future
            gc.collect()
            assert reference() is None
            await held.close()
        stats(pool, waits=1, cancellations=1, idle=1, in_use=0, waiting=0)
        await pool.close()

    with capture(quit_only) as settings:
        asyncio.run(run())


@pytest.mark.parametrize("close_first", [False, True])
def test_pool_sent_cancel_settlement(close_first: bool) -> None:
    sent = Event()

    def original(peer: socket.socket) -> None:
        expect_command(peer, b"\x03DO 1")
        sent.set()
        silence(peer)

    async def run() -> None:
        pool = AsyncPool(settings, min_size=0, max_size=1, max_waiting=0)
        conn = await pool.acquire()
        task = asyncio.create_task(conn.cursor().execute("DO 1"))
        await wait_until(sent.is_set)
        assert task.cancel("stop")
        assert conn.closed and not task.done()
        stats(pool, in_use=0, discards=1, cancellations=1, rejections=0)
        if close_first:
            await conn.close()
        replacement = await pool.acquire()
        with pytest.raises(asyncio.CancelledError, match="stop"):
            await task
        await conn.close()
        await conn.close()
        await replacement.close()
        stats(pool, in_use=0, idle=1, discards=1, cancellations=1, rejections=0, leaks=0)
        await pool.close()

    with capture(original, quit_only) as settings:
        asyncio.run(run())


def test_pool_unsent_cancel_settlement() -> None:
    def original(peer: socket.socket) -> None:
        acknowledge(peer, b"\x0e")
        quit_only(peer)

    async def run() -> None:
        pool = AsyncPool(settings, min_size=0, max_size=1)
        conn = await pool.acquire()
        task = asyncio.create_task(conn.cursor().execute("DO 1"))
        await asyncio.sleep(0)
        assert task.cancel("unsent")
        with pytest.raises(asyncio.CancelledError, match="unsent"):
            await task
        assert not conn.closed and await conn.ping()
        await conn.close()
        stats(pool, idle=1, discards=0, cancellations=0)
        await pool.close()

    with capture(original) as settings:
        asyncio.run(run())


def test_pool_ready_row_cancel_settlement() -> None:
    import gc

    def original(peer: socket.socket) -> None:
        expect_command(peer, b"\x03SELECT 1")
        _send(peer, _rows([column("x")], [(b"1",)])[:-1])
        silence(peer)

    def replacement(peer: socket.socket) -> None:
        expect_command(peer, b"\x03SELECT 2")
        _send(peer, _rows([column("x")], [(b"2",)]))
        silence(peer)

    async def run() -> None:
        pool = AsyncPool(settings, min_size=0, max_size=1)
        conn = await pool.acquire()
        cur = conn.cursor(streaming=True)
        await cur.execute("SELECT 1")
        queued = asyncio.create_task(checkout(pool))
        await wait_until(lambda: pool.stats().waiting == 1)
        wake = _async_bridge._Waiter._wake

        def cancel_ready(waiter: _async_bridge._Waiter) -> None:
            wake(waiter)
            task.cancel("ready")

        with patch.object(_async_bridge._Waiter, "_wake", cancel_ready):
            task = asyncio.create_task(cur.fetchone())
            with pytest.raises(asyncio.CancelledError, match="ready"):
                await task
        assert conn.closed and cur.closed
        stats(pool, in_use=0, waiting=0, discards=1, cancellations=1, leaks=0)
        other = await asyncio.wait_for(queued, 2)
        query = other.cursor()
        await query.execute("SELECT 2")
        assert await query.fetchone() == (2,)
        await conn.close()
        await conn.close()
        del conn, cur, task
        gc.collect()
        stats(pool, in_use=1, waiting=0, discards=1, cancellations=1, leaks=0)
        await pool.close()
        await other.close()

    with capture(original, replacement) as settings:
        asyncio.run(run())


@pytest.mark.parametrize("timeout", [False, True])
def test_pool_failed_ping_settlement(timeout: bool) -> None:
    def original(peer: socket.socket) -> None:
        expect_command(peer, b"\x0e")
        if timeout:
            silence(peer)

    async def run() -> None:
        pool = AsyncPool(settings, min_size=0, max_size=1)
        conn = await pool.acquire()
        conn.operation_timeout = 0.15
        assert await conn.ping() is False
        assert conn.closed
        await conn.close()
        await conn.close()
        stats(pool, in_use=0, discards=1, cancellations=0, leaks=0)
        await pool.close()

    with capture(original) as settings:
        asyncio.run(run())


@pytest.mark.parametrize("response", ["header", "eof", "timeout", "ack"])
@pytest.mark.parametrize("close_first", [False, True])
def test_pool_unclaimed_settlement(response: str, close_first: bool) -> None:
    def peer(sock: socket.socket) -> None:
        if response == "header":
            expect_command(sock, b"\x03SELECT 1")
            _send(sock, _rows([column("x")], [(b"1",)])[:2])
        else:
            expect_command(sock, b"\x0e")
            if response == "eof":
                return
            if response == "ack":
                _send(sock, [_ok()])
                acknowledge(sock, b"\x0e")
                quit_only(sock)
                return
        silence(sock)

    async def run() -> None:
        pool = AsyncPool(settings, min_size=0, max_size=1, max_waiting=0)
        conn = await pool.acquire()
        if response == "timeout":
            conn.operation_timeout = 0.1
        posted = Event()
        loop = asyncio.get_running_loop()
        post = loop.call_soon_threadsafe

        def notify(*args: Any, **kwargs: Any) -> asyncio.Handle:
            handle = post(*args, **kwargs)
            posted.set()
            return handle

        # Wait for Tokio to post the reply without letting the loop drain it.
        with patch.object(loop, "call_soon_threadsafe", notify):
            if response == "header":
                task = asyncio.create_task(conn.cursor(streaming=True).execute("SELECT 1"))
            else:
                task = asyncio.create_task(conn.ping())
            await asyncio.sleep(0)
            await asyncio.sleep(0)
            assert posted.wait(4) and not task.done()
        assert conn.closed is (response in ("eof", "timeout"))
        assert task.cancel("stop")
        cancelled = int(response == "header")
        if response == "ack":
            assert not conn.closed
            stats(pool, in_use=1, discards=0, cancellations=0)
        else:
            assert conn.closed
            if response == "header":
                stats(pool, total=0, in_use=0, discards=1, cancellations=1)
        if close_first:
            await conn.close()
        if response == "header":
            await (await pool.acquire()).close()
        with pytest.raises(asyncio.CancelledError, match="stop"):
            await task
        if response == "ack":
            healthy = await pool.acquire() if close_first else conn
            assert await healthy.ping()
            await healthy.close()
        await conn.close()
        stats(pool, in_use=0, discards=int(response != "ack"), cancellations=cancelled,
              rejections=0, leaks=0)
        await pool.close()

    with capture(*([peer, quit_only] if response == "header" else [peer])) as settings:
        asyncio.run(run())


@pytest.mark.parametrize("stage", ["unit", "confirmation"])
def test_pool_reset_init_settlement(stage: str) -> None:
    import gc

    sent = Event()
    values = (b"utf8mb4",) * 3 + (
        b"utf8mb4_0900_ai_ci", b"", b"+00:00", b"30", b"60", b"28800", b"50",
        b"*", b"1", b"fixture", b"1",
    )
    rows = _rows([column(f"f{i}", 253, 255) for i in range(len(values))], [values])

    def initialize(sock: socket.socket, replay: bool = False) -> None:
        for seed in (b"11", b"12"):
            expect_command(sock, b"\x03SET @seed=" + seed)
            last = replay and seed == b"12"
            if last and stage == "unit":
                break
            _send(sock, [_ok()])
            assert _request(sock).startswith(b"\x03SELECT @@SESSION.character_set_client,")
            if last:
                break
            _send(sock, rows)

    def original(sock: socket.socket) -> None:
        initialize(sock)
        dirty(sock)
        acknowledge(sock, b"\x1f")
        acknowledge(sock, b"\x02fixture")
        acknowledge(sock, b"\x1b\x00\x00")
        _session_settings(sock, b"fixture")
        initialize(sock, replay=True)
        sent.set()
        silence(sock)

    def replacement(sock: socket.socket) -> None:
        initialize(sock)
        quit_only(sock)

    async def run() -> None:
        cfg = settings.replace(database="fixture", init_sql=["SET @seed=11", "SET @seed=12"])
        pool = AsyncPool(cfg, min_size=0, max_size=1, max_waiting=0)
        conn = await pool.acquire()
        await mark_dirty(conn)
        task = asyncio.create_task(conn.close())
        await wait_until(sent.is_set)
        assert task.cancel("stop")
        stats(pool, total=0, in_use=0, discards=1, cancellations=1)
        task.cancel("again")
        await (await pool.acquire()).close()
        with pytest.raises(asyncio.CancelledError):
            await task
        await conn.close()
        del conn, task
        gc.collect()
        stats(pool, idle=1, in_use=0, discards=1, cancellations=1, leaks=0, rejections=0)
        await pool.close()

    with capture(original, replacement, database=b"fixture") as settings:
        asyncio.run(run())


@pytest.mark.parametrize("mode", ["truncate", "timeout", "cancel"])
def test_pool_local_settlement(mode: str, tmp_path: Path) -> None:
    from test_local_infile import load_sql
    from test_streaming_state_machine import _read

    path = tmp_path / "source.tsv"
    path.write_bytes(b"1\tone\n" if mode == "truncate" else b"x" * (16 << 20))
    uploading = Event()
    release = Event()

    def advertise(sock: socket.socket, packets: list[bytes], *, first: int = 1) -> None:
        if first == 0:
            greeting = bytearray(packets[0])
            capabilities = greeting.index(0, 1) + 1 + 4 + 8 + 1
            greeting[capabilities] |= 0x80  # CLIENT_LOCAL_FILES
            packets = [bytes(greeting)]
        _send(sock, packets, first=first)

    def peer(sock: socket.socket) -> None:
        with patch("test_streaming_state_machine._send", advertise):
            _initialize(sock, True)
        assert _request(sock).startswith(b"\x03LOAD DATA LOCAL INFILE ")
        if mode == "truncate":
            path.write_bytes(b"")
        _send(sock, [b"\xfblabel"])
        if mode == "truncate":
            silence(sock)
            return
        # Keep the write pending until cancellation or the operation deadline.
        first = _read(sock, 5)
        assert first[3:] == b"\x02x"
        uploading.set()
        assert release.wait(5)
        received = len(first)
        while chunk := sock.recv(65536):
            received += len(chunk)
        assert 0 < received < path.stat().st_size

    async def run() -> None:
        pool = AsyncPool(settings.replace(local_infile=True), min_size=0, max_size=1)
        conn = await pool.acquire()
        if mode == "timeout":
            conn.operation_timeout = 0.2
        upload = conn.cursor().load_local(load_sql(), path, ("label",))
        try:
            if mode == "cancel":
                task = asyncio.create_task(upload)
                await wait_until(uploading.is_set)
                assert task.cancel("stop")
                with pytest.raises(asyncio.CancelledError, match="stop"):
                    await task
            elif mode == "timeout":
                with pytest.raises(OperationalTimeoutError) as error:
                    await upload
                assert error.value.code == 65544
            else:
                with pytest.raises(OSError, match="LOCAL source ended before its opening length"):
                    await upload
        finally:
            release.set()
        assert conn.closed
        await conn.close()
        await conn.close()
        stats(pool, total=0, in_use=0, discards=1, cancellations=int(mode == "cancel"), leaks=0)
        await pool.close()

    with capture(peer, raw=True) as settings:
        asyncio.run(run())
