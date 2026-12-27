"""Synchronous pool ownership and delivery against both owned MySQL servers."""

# Share the private packet fixtures with the streaming and metadata suites.
# pyright: reportPrivateUsage=false

import _thread
import asyncio
from collections.abc import Callable, Generator
from concurrent.futures import Future, ThreadPoolExecutor
from contextlib import contextmanager, nullcontext
from functools import partial
import operator
import gc
import inspect
import os
import pickle
import signal
import socket
from threading import Barrier, Event
import stat
import sys
import time
from types import FrameType
from typing import Any, cast
import warnings
from uuid import uuid4

import pytest

from sqlaero import AsyncPool, aconnect, Connection, ConnectOptions, Pool, PoolStats, SSL
from sqlaero.errors import (
    InterfaceBusyError, InterfaceError, OperationalError, OperationalTimeoutError, SQLAeroError,
)
from tests._support.mysql_env import options, label as label, ROOT, live, requires_mysql
from tests._support.providers import statement_counts
from tests._support.subprocess_runner import supervised_fork
from tests._support.timing import NativeAlarm, wait_until
from tests._support.wire import (
    column, initialize as _initialize, ok as _ok, request as _request, rows as _rows, send as _send,
)


def wait_for_queue(pool: Pool, count: int) -> None:
    wait_until(lambda: pool.stats().waiting == count, diagnostic=pool.stats)


class CancelledByHandler(Exception):
    pass


@requires_mysql
@pytest.mark.parametrize("kind", ["timeout", "custom", "same_code"])
def test_departing_head(label: str, kind: str) -> None:
    timeout = kind == "timeout"
    original = (CancelledByHandler() if kind == "custom" else
                OperationalTimeoutError("handler", code=65557, is_server_error=False))
    with Pool(options(label), max_size=1, acquire_timeout=1.5 if timeout else 5) as pool:
        with ThreadPoolExecutor(2) as executor:
            def successor() -> Connection:
                wait_for_queue(pool, 1)
                if timeout:
                    # Stagger the shared acquisition deadline for the second ticket.
                    time.sleep(0.5)
                return pool.acquire()

            def cancel_head() -> None:
                wait_for_queue(pool, 2)
                _thread.interrupt_main()

            def interrupt(_number: int, _frame: FrameType | None) -> None:
                raise original

            held = pool.acquire()
            follower = executor.submit(successor)
            sender: Future[None] | None = None
            with held:
                previous = signal.signal(signal.SIGINT, interrupt)
                try:
                    if not timeout:
                        sender = executor.submit(cancel_head)
                    with pytest.raises(type(original)) as caught:
                        pool.acquire()
                    if timeout:
                        assert isinstance(caught.value, OperationalTimeoutError)
                        assert caught.value.code == 65557 and caught.value is not original
                    else:
                        assert caught.value is original
                    stats = pool.stats()
                    assert stats.waits == 2 and stats.waiting == stats.in_use == 1
                    assert stats.wait_seconds > 0 and stats.timeouts == int(timeout)
                    assert stats.cancellations == int(not timeout)
                    assert stats.discards == stats.connect_errors == stats.rejections == 0
                finally:
                    signal.signal(signal.SIGINT, previous)
            if sender is not None:
                sender.result(timeout=2)
            with follower.result(timeout=2) as next_conn:
                assert next_conn.connection_id == held.connection_id
            assert pool.stats().waiting == pool.stats().in_use == 0
            assert pool.stats().idle == 1


@requires_mysql
def test_cancel_after_reserved_handoff(label: str) -> None:
    # Return the only connection while the head is inside its signal check.
    # The next borrower must receive that grant without a second return.
    with Pool(options(label), max_size=1, acquire_timeout=4) as pool, ThreadPoolExecutor(2) as executor:
        held = pool.acquire()

        def successor() -> Connection:
            wait_for_queue(pool, 1)
            return pool.acquire()

        def interrupt() -> None:
            wait_for_queue(pool, 2)
            _thread.interrupt_main()

        def release_and_cancel(_number: int, _frame: FrameType | None) -> None:
            held.close()
            raise CancelledByHandler()

        previous = signal.signal(signal.SIGINT, release_and_cancel)
        try:
            follower = executor.submit(successor)
            sender = executor.submit(interrupt)
            with pytest.raises(CancelledByHandler):
                pool.acquire()
            sender.result(timeout=2)
            with follower.result(timeout=2) as granted:
                assert granted.connection_id == held.connection_id
            assert pool.stats().waits == 2 and pool.stats().idle == 1
            assert_settled(pool, 1, 0)
        finally:
            signal.signal(signal.SIGINT, previous)
            held.close()


def pending(action: Callable[[], object]) -> None:
    # Keep both calls in C so Python cannot consume SIGINT between them.
    list(map(operator.call, (_thread.interrupt_main, action)))


@contextmanager
def scripted_pool(script: Callable[[socket.socket], None], *, warm: int = 0,
                  timeout: float = 3, retry: bool = False, database: str | None = None) -> Generator[Pool]:
    with socket.socket() as listener, ThreadPoolExecutor(1) as executor:
        listener.bind(("127.0.0.1", 0))
        listener.listen()
        listener.settimeout(5)
        opts = ConnectOptions(user="fixture", host="127.0.0.1", port=listener.getsockname()[1],
                              ssl=SSL(mode="DISABLED"), multi_statements=True, autocommit=True,
                              connect_timeout=3, operation_timeout=timeout, database=database)
        pool = Pool(opts, min_size=warm, max_size=max(1, warm))
        original = OperationalError("handler", code=65557, is_server_error=False)

        def interrupt(_number: int, _frame: FrameType | None) -> None:
            raise original

        def run() -> None:
            with listener.accept()[0] as peer:
                peer.settimeout(5)
                if warm != 1:
                    _initialize(peer, True, database=database.encode() if database else None)
                if warm == 2:
                    with listener.accept()[0] as second:
                        second.settimeout(5)
                        script(second)
                    assert not peer.recv(1)
                else:
                    script(peer)
            if retry:
                with listener.accept()[0] as second:
                    second.settimeout(5)
                    _initialize(second, True)
                    assert _request(second) == b"\x01"

        previous = signal.signal(signal.SIGINT, interrupt)
        job = executor.submit(run)
        try:
            yield pool
        finally:
            signal.signal(signal.SIGINT, previous)
            pool.close()
            job.result(timeout=6)


def assert_settled(pool: Pool, cancellations: int, discards: int) -> None:
    stats = pool.stats()
    assert (stats.cancellations, stats.discards) == (cancellations, discards)
    assert stats.timeouts == stats.rejections == stats.connect_errors == stats.leaks == 0
    assert stats.waiting == stats.in_use == stats.connecting == 0


@pytest.mark.parametrize("warm", [1, 2])
def test_interrupted_warmup(warm: int) -> None:
    def script(peer: socket.socket) -> None:
        _thread.interrupt_main()
        assert not peer.recv(1)

    with scripted_pool(script, warm=warm) as pool:
        with pytest.raises(OperationalError) as caught:
            pool.open()
        assert caught.value.code == 65557
        assert pool.stats().connects == warm - 1 and pool.stats().total == 0
        assert_settled(pool, 1, warm)


def test_close_during_warmup_signal() -> None:
    pool = Pool(ConnectOptions(user="fixture"), min_size=0)

    def interrupt(_number: int, _frame: FrameType | None) -> None:
        pool.close()
        raise CancelledByHandler()

    previous = signal.signal(signal.SIGINT, interrupt)
    try:
        with pytest.raises(CancelledByHandler):
            pending(pool.open)
        assert pool.closed is True
        assert_settled(pool, 1, 0)
    finally:
        signal.signal(signal.SIGINT, previous)
        pool.close()


@pytest.mark.parametrize("failure", [False, True])
def test_concurrent_open(failure: bool) -> None:
    ready = Barrier(3, timeout=3)
    entered: list[Event] = [Event() for _ in range(3)]

    def script(peer: socket.socket) -> None:
        for event in entered:
            assert event.wait(3)
        if failure:
            _send(peer, [b"\xff\x15\x04#28000access denied"], first=0)
        else:
            _initialize(peer, True)
            assert _request(peer) == b"\x01"

    with scripted_pool(script, warm=1) as pool, ThreadPoolExecutor(3) as executor:
        def attempt(index: int) -> None:
            ready.wait()
            entered[index].set()
            pool.open()

        jobs = [executor.submit(attempt, index) for index in range(3)]
        if not failure:
            for job in jobs:
                job.result(timeout=5)
            assert pool.stats().connects == pool.stats().idle == 1
            assert_settled(pool, 0, 0)
            return
        errors: list[OperationalError] = []
        for job in jobs:
            with pytest.raises(OperationalError) as caught:
                job.result(timeout=5)
            error = caught.value
            assert error.code == 1045 and error.is_server_error
            assert error.__traceback__ is not None
            for other in errors:
                assert error is not other and error.__traceback__ is not other.__traceback__
                assert type(error) is type(other) and error.args == other.args
                assert getattr(error, "stage", None) == getattr(other, "stage", None)
                assert getattr(error, "__notes__", []) == getattr(other, "__notes__", [])
            errors.append(error)
        errors[0].add_note("private")
        assert all("private" not in getattr(exc, "__notes__", []) for exc in errors[1:])
        assert pool.stats().connect_errors == 1 and pool.stats().total == 0


def test_open_follower_retries_cancelled_warmup() -> None:
    accepted = Event()
    following = Event()

    def script(peer: socket.socket) -> None:
        accepted.set()
        assert following.wait(3)
        _thread.interrupt_main()
        assert not peer.recv(1)

    with scripted_pool(script, warm=1, retry=True) as pool, ThreadPoolExecutor(1) as executor:
        def follow() -> None:
            assert accepted.wait(3)
            following.set()
            pool.open()

        follower = executor.submit(follow)
        with pytest.raises(OperationalError) as caught:
            pool.open()
        assert caught.value.code == 65557
        follower.result(timeout=5)
        assert pool.stats().idle == pool.stats().connects == 1
        assert_settled(pool, 1, 1)


@pytest.mark.parametrize("state", ["idle", "active", "busy"])
def test_borrowed_unsent_start(state: str) -> None:
    busy = Event()
    release = Event()

    def script(peer: socket.socket) -> None:
        if state == "busy":
            assert _request(peer) == b"\x0e"
            busy.set()
            assert release.wait(3)
            _send(peer, [_ok()])
        if state == "active":
            assert _request(peer) == b"\x03START TRANSACTION"
            _send(peer, [_ok(3)])
            assert _request(peer) == b"\x03ROLLBACK AND NO CHAIN NO RELEASE"
            _send(peer, [_ok()])
        assert _request(peer) == b"\x0e"
        _send(peer, [_ok()])
        assert _request(peer) == b"\x01"

    with scripted_pool(script) as pool, ThreadPoolExecutor(1) as executor:
        conn = pool.acquire()
        if state == "active":
            conn.begin()
        ping = executor.submit(conn.ping) if state == "busy" else None
        try:
            if ping is not None:
                assert busy.wait(3)
            with pytest.raises(OperationalError) as caught:
                pending(conn.transaction().__enter__)
            assert caught.value.code == 65557
            assert conn.closed is False and pool.stats().in_use == 1
        finally:
            release.set()
        if ping is not None:
            assert ping.result(timeout=3)
        if state == "active":
            conn.rollback()
        assert conn.ping()
        conn.close()
        assert_settled(pool, 0, 0)


@pytest.mark.parametrize("stage", ["start", "pool-start", "precommit", "commit", "rollback",
                                    "pool-precommit", "pool-commit", "pool-rollback"])
def test_transaction_confirmation_signal(stage: str) -> None:
    managed = stage.startswith("pool-")
    stage = stage.removeprefix("pool-")

    def script(peer: socket.socket) -> None:
        assert _request(peer) == b"\x03START TRANSACTION"
        # Queue SIGINT while the native read is detached. The complete OK
        # must be published before the next Python signal checkpoint.
        if stage == "start":
            _thread.interrupt_main()
        _send(peer, [_ok(3)])
        action = b"COMMIT" if stage == "commit" else b"ROLLBACK"
        assert _request(peer) == b"\x03" + action + b" AND NO CHAIN NO RELEASE"
        if stage in ("commit", "rollback"):
            _thread.interrupt_main()
        _send(peer, [_ok()])
        if managed and stage == "start":
            assert not peer.recv(1)
        else:
            assert _request(peer) == b"\x0e"
            _send(peer, [_ok()])
            assert _request(peer) == b"\x01"

    with scripted_pool(script) as pool:
        conn = None if managed else pool.acquire()
        scope = pool.transaction() if conn is None else conn.transaction()
        if stage == "rollback":
            primary = ValueError("business")
            with pytest.raises(ValueError) as business:
                with scope:
                    raise primary
            assert business.value is primary
            notes = primary.__notes__
            assert any("handler" in note for note in notes)
        else:
            with pytest.raises(OperationalError) as caught:
                if stage == "precommit":
                    scope.__enter__()
                    pending(partial(scope.__exit__, None, None, None))
                else:
                    with scope:
                        assert stage == "commit"
            assert caught.value.code == 65557
            notes = caught.value.__notes__
        assert not any("COMMIT was not sent because the connection was retired" in n for n in notes)
        confirmation = ("COMMIT was fully confirmed" if stage == "commit" else
                        "ROLLBACK of the current transaction was confirmed")
        assert any(confirmation in note for note in notes)
        if conn is not None:
            assert conn.closed is False and conn.ping()
            conn.close()
        elif stage != "start":
            assert pool.stats().idle == 1
            with pool.acquire() as reused:
                assert reused.ping()
        if stage == "precommit":
            assert not any("COMMIT was fully confirmed" in note for note in notes)
        assert_settled(pool, int(managed), int(managed and stage == "start"))


@pytest.mark.parametrize("stage", ["start", "query", "commit", "rollback", "business", "keyboard"])
def test_transaction_signal_accounting(stage: str) -> None:
    local = stage in ("business", "keyboard")
    business = KeyboardInterrupt() if stage == "keyboard" else LookupError("primary")

    def script(peer: socket.socket) -> None:
        assert _request(peer) == b"\x03START TRANSACTION"
        if stage != "start":
            _send(peer, [_ok(3)])
            expected = {"query": b"SELECT 1", "commit": b"COMMIT AND NO CHAIN NO RELEASE"}
            assert _request(peer) == b"\x03" + expected.get(stage, b"ROLLBACK AND NO CHAIN NO RELEASE")
        if local:
            _send(peer, [_ok()])
            assert _request(peer) == b"\x01"
        else:
            _thread.interrupt_main()
            assert not peer.recv(1)

    with scripted_pool(script) as pool:
        conn: Connection | None = None
        with pytest.raises(type(business) if local or stage == "rollback" else OperationalError) as caught:
            with pool.transaction() as conn:
                if local or stage == "rollback":
                    raise business
                if stage == "query":
                    conn.cursor().execute("SELECT 1")
        if local or stage == "rollback":
            assert caught.value is business
        else:
            assert isinstance(caught.value, OperationalError) and caught.value.code == 65557
        if stage == "commit":
            assert not any("COMMIT was fully confirmed" in note for note in caught.value.__notes__)
        if local:
            with pool.acquire() as reused:
                assert conn is not None and reused.connection_id == conn.connection_id
        assert_settled(pool, int(not local), int(not local))


@pytest.mark.parametrize("managed", [True, False])
@pytest.mark.parametrize("stage", ["more", "call", "header", "scroll"])
def test_delivery_signal_accounting(stage: str, managed: bool) -> None:
    def script(peer: socket.socket) -> None:
        if managed:
            assert _request(peer) == b"\x03START TRANSACTION"
            _send(peer, [_ok(3)])
        commands = {"more": b"DO 1; DO 2", "call": b"CALL `give`()"}
        assert _request(peer) == b"\x03" + commands.get(stage, b"SELECT a")
        rows = _rows([column("a")], [(b"1",)], status=11)
        if stage == "more":
            _send(peer, [_ok(11)])
        elif stage == "call":
            _send(peer, rows)
        else:
            _send(peer, rows[:2])
        if stage != "scroll":
            _thread.interrupt_main()
        assert not peer.recv(1)

    with scripted_pool(script) as pool:
        conn: Connection | None = None
        with pytest.raises(OperationalError) as caught:
            with pool.transaction() if managed else nullcontext(pool.acquire()) as conn:
                cursor = conn.cursor(streaming=stage in ("header", "scroll"))
                if stage == "more":
                    cursor.execute("DO 1; DO 2")
                elif stage == "call":
                    cursor.callproc("give", ())
                else:
                    cursor.execute("SELECT a")
                    if stage == "scroll":
                        pending(partial(cursor.scroll, 1))
        assert caught.value.code == 65557 and conn is not None and conn.closed
        assert_settled(pool, 1, 1)
        conn.close()
        conn.close()
        assert_settled(pool, 1, 1)


@pytest.mark.parametrize("stage", ["acquire", "close", "exit", "disconnect", "timeout", "unsent"])
def test_pool_signal_controls(stage: str) -> None:
    def script(peer: socket.socket) -> None:
        if stage in ("close", "exit"):
            assert not peer.recv(1)
            return
        if stage != "acquire":
            assert _request(peer) == b"\x03SELECT a"
            if stage == "disconnect":
                return
            if stage == "timeout":
                assert not peer.recv(1)
                return
            _send(peer, _rows([column("a")], [(b"1",)]))
        assert _request(peer) == b"\x01"

    with scripted_pool(script, timeout=0.3 if stage == "timeout" else 3) as pool:
        conn = pool.acquire()
        if stage in ("close", "acquire", "exit"):
            conn.close()
            assert pool.stats().idle == 1
            if stage == "exit":
                primary = ValueError("primary")
                with pytest.raises(ValueError) as caught:
                    try:
                        raise primary
                    finally:
                        pending(partial(pool.__exit__, ValueError, primary, None))
                assert caught.value is primary and any("pool.close" in n for n in primary.__notes__)
            else:
                with pytest.raises(OperationalError) as interrupted:
                    pending(pool.close if stage == "close" else pool.acquire)
                assert interrupted.value.code == 65557
            assert pool.closed == (stage != "acquire")
            pool.close()
            pool.close()
            assert_settled(pool, 1, 0)
        else:
            cursor = conn.cursor()
            if stage == "unsent":
                with pytest.raises(OperationalError) as unsent:
                    pending(partial(cursor.execute, "DO 1"))
                assert unsent.value.code == 65557 and not conn.closed
                cursor.execute("SELECT a")
                assert cursor.fetchone() == (1,)
            else:
                with pytest.raises(OperationalError) as failed:
                    cursor.execute("SELECT a")
                assert isinstance(failed.value, OperationalTimeoutError) == (stage == "timeout")
                assert conn.closed
            conn.close()
            assert_settled(pool, 0, int(stage != "unsent"))


def test_pool_sizes_use_native_integer_values() -> None:
    class Size(int):
        def __int__(self) -> int:
            raise AssertionError("unexpected int conversion")

        def __index__(self) -> int:
            raise AssertionError("unexpected index conversion")

        def __eq__(self, other: object) -> bool:
            raise AssertionError("unexpected comparison")

    options = ConnectOptions(user="offline")
    for factory in (Pool, AsyncPool):
        pool = factory(options, min_size=Size(0), max_size=Size(65535), max_waiting=Size(7))
        assert (pool.min_size, pool.max_size, pool.max_waiting) == (0, 65535, 7)
        assert factory(options, max_waiting=None).max_waiting is None
        for key in ("min_size", "max_size", "max_waiting"):
            with pytest.raises(TypeError):
                factory(options, **{key: True})
            for bad in (Size(-1), Size(65536), Size(1 << 80)):
                with pytest.raises(ValueError):
                    factory(options, **{key: bad})
        with pytest.raises(ValueError):
            factory(options, max_size=Size(0))


def test_acquisition_consumes_on_first_await() -> None:
    from tests._support.commands import quit_only
    from tests._support.loopback import capture

    async def run(settings: ConnectOptions) -> None:
        owner = aconnect(settings)
        first = owner.__aenter__()
        second = owner.__aenter__()
        connection = await first
        try:
            assert not connection.closed
            for pending in (second, owner.__aenter__()):
                with pytest.raises(InterfaceError) as caught:
                    await pending
                assert caught.value.code == 65537
        finally:
            await owner.__aexit__(None, None, None)
        assert connection.closed

    with capture(quit_only) as settings:
        asyncio.run(run(settings))
    with pytest.warns(RuntimeWarning, match="unconsumed asynchronous acquisition"):
        pending = aconnect(settings).__aenter__()
        pending.close()
        del pending
        gc.collect()


def test_pool_configuration() -> None:
    opts = ConnectOptions(user="offline", password="very-private")
    pool = Pool(opts)
    assert (pool.min_size, pool.max_size, pool.acquire_timeout, pool.max_idle_time,
            pool.max_lifetime, pool.max_waiting) == (1, 10, 30, 600, 3600, 1000)
    snapshot = pool.stats()
    assert isinstance(snapshot, PoolStats) and snapshot != pool.stats()
    fields = ("total idle in_use connecting waiting acquires waits wait_seconds timeouts "
              "rejections cancellations connects connect_errors resets discards expirations leaks")
    assert "rejections: 0, cancellations: 0, connects: 0" in repr(snapshot)
    for field in fields.split():
        value = getattr(snapshot, field)
        assert value == 0 and type(value) is (float if field == "wait_seconds" else int)
        with pytest.raises(AttributeError):
            setattr(snapshot, field, 1)
    for obj in (pool, snapshot, pool.options):
        assert "very-private" not in repr(obj)
        with pytest.raises(TypeError):
            pickle.dumps(obj)
    for name in "options min_size max_size acquire_timeout max_idle_time max_lifetime max_waiting closed".split():
        with pytest.raises(AttributeError):
            setattr(pool, name, None)
    for key in ("min_size", "max_size", "max_waiting"):
        for bad in (False, 2.0, "2"):
            with pytest.raises(TypeError):
                Pool(opts, **cast(dict[str, Any], {key: bad}))
        with pytest.raises(ValueError):
            Pool(opts, **{key: -1})
    for key in ("acquire_timeout", "max_idle_time", "max_lifetime"):
        for invalid in (-1, 0, float("nan"), float("inf")):
            with pytest.raises(ValueError):
                Pool(opts, **cast(dict[str, Any], {key: invalid}))
        with pytest.raises(TypeError):
            Pool(opts, **{key: True})
    with pytest.raises(ValueError):
        Pool(opts, max_size=0)
    with pytest.raises(ValueError):
        Pool(opts, min_size=2, max_size=1)
    tiny = Pool(opts, acquire_timeout=1e-9)
    tiny.close()
    with pytest.raises(InterfaceError) as stopped:
        tiny.acquire()
    assert stopped.value.code == 65559 and tiny.stats().timeouts == 0
    pool.close()
    pool.close()
    assert pool.closed and pool.options is opts
    for attempt in (pool.acquire, pool.open, pool.transaction().__enter__):
        with pytest.raises(InterfaceError) as caught:
            attempt()
        assert caught.value.code == 65559
    with warnings.catch_warnings(record=True) as seen:
        warnings.simplefilter("always", ResourceWarning)
        del pool
        Pool(opts, min_size=0, max_waiting=0, acquire_timeout=None,
             max_idle_time=None, max_lifetime=None)
        gc.collect()
        assert not any(issubclass(w.category, ResourceWarning) for w in seen)


@requires_mysql
def test_lifetime_and_handoff(label: str) -> None:
    pool = Pool(options(label), min_size=3)
    cursor = None
    with pool.acquire() as first:
        assert pool.stats().total == 1
        pool.open()
        assert pool.stats().total == 1
        cursor = first.cursor()
        cursor.execute("SELECT 42")
        first.read_timeout = 0.1
    with pool.acquire() as second:
        assert second is not first and first.closed
        assert second.connection_id == first.connection_id and second.read_timeout is None
        assert cursor is not None and cursor.fetchone() == (42,)
        with pytest.raises(InterfaceError):
            cursor.execute("SELECT 2")
        assert pool.stats().resets == 0
        second.begin()
    assert pool.stats().resets == 1
    with pool.acquire() as third:
        assert third.connection_id == first.connection_id
        third.schedule_close()
        third.schedule_close()
        assert third.close_scheduled and third.ping()
    third.schedule_close()
    assert third.close_scheduled and pool.stats().discards == 1
    first.schedule_close()
    assert not first.close_scheduled
    pool.close()
    with Pool(options(label), min_size=2, max_size=2, max_idle_time=0.02) as warm:
        assert warm.stats().idle == 2
        a, b = warm.acquire(), warm.acquire()
        a.close()
        b.close()
        time.sleep(0.04)
        with warm.acquire() as last:
            assert last.connection_id == b.connection_id
            assert warm.stats().idle == 1
    with Pool(options(label), min_size=1, max_size=2, max_idle_time=0.02) as surplus:
        with surplus.acquire(), surplus.acquire():
            assert surplus.stats().in_use == 2
        time.sleep(0.04)
        with surplus.acquire():
            assert surplus.stats().total == 1 and surplus.stats().expirations == 1
    with Pool(options(label), max_lifetime=0.1) as short:
        time.sleep(0.12)
        with short.acquire():
            assert short.stats().expirations == 1


@requires_mysql
def test_reset_delivery(label: str) -> None:
    init = ("USE information_schema", "SET autocommit=0", "SET @seed=73")
    identity = 0
    with Pool(options(label, init_sql=init), max_size=1) as pool:
        with pool.acquire() as conn:
            assert not conn.autocommit and conn.multi_statements
            identity = conn.connection_id
        assert pool.stats().resets == 0
        with pool.acquire() as conn:
            conn.set_multi_statements(False)
            conn.set_autocommit(True)
            conn.cursor().execute("USE sqlaero_test")
            conn.cursor().execute("SET @seed=1")
        assert pool.stats().resets == 1
        with pool.acquire() as conn:
            assert conn.connection_id == identity and conn.multi_statements
            cursor = conn.cursor()
            cursor.execute("SELECT DATABASE(), @@autocommit, @seed")
            assert cursor.fetchone() == ("information_schema", 0, 73)
    with Pool(options(label, database=None)) as pool:
        with pool.acquire() as conn:
            conn.cursor().execute("USE sqlaero_test")
        assert pool.stats().discards == 1


@requires_mysql
def test_dirty_and_unread(label: str) -> None:
    with Pool(options(label)) as pool:
        for count, sql in enumerate(("SELECT 7 INTO @v", "SELECT @v := 2",
                "SET SESSION session_track_state_change=OFF, session_track_system_variables=''"), 1):
            with pool.acquire() as conn:
                conn.cursor().execute(sql)
            assert pool.stats().resets == count
        with pool.acquire() as conn:
            stream = conn.cursor(streaming=True)
            stream.execute("SELECT 1 UNION ALL SELECT 2")
        assert pool.stats().discards == 1 and conn.closed


@requires_mysql
def test_wait_close_and_gc(label: str) -> None:
    with Pool(options(label), max_size=1, max_waiting=0) as pool:
        borrowed = pool.acquire()
        with pytest.raises(OperationalError) as rejected:
            pool.acquire()
        assert rejected.value.code == 65558 and pool.stats().rejections == 1
        del rejected
        with pytest.warns(ResourceWarning, match="Unreturned"):
            del borrowed
            gc.collect()
        assert pool.stats().leaks == 1 and pool.stats().total == 0
        assert pool.stats().discards == pool.stats().expirations == 0
    with Pool(options(label), max_size=1, acquire_timeout=0.05) as pool:
        with pool.acquire():
            with pytest.raises(OperationalTimeoutError) as expired:
                pool.acquire()
            assert expired.value.code == 65557
            assert pool.stats().timeouts == 1 and pool.stats().waiting == 0
    with Pool(options(label), max_size=1) as pool, ThreadPoolExecutor(1) as executor:
        with pool.acquire() as held:
            waiter = executor.submit(pool.acquire)
            deadline = time.monotonic() + 2
            while not pool.stats().waiting and time.monotonic() < deadline:
                time.sleep(0.005)
            assert pool.stats().waiting == 1
            pool.close()
            with pytest.raises(InterfaceError) as stopped:
                waiter.result(timeout=1)
            assert stopped.value.code == 65559 and held.ping()
        assert pool.stats().total == pool.stats().waiting == 0
    abandoned = Pool(options(label))
    abandoned.open()
    with pytest.warns(ResourceWarning, match="Open Pool"):
        del abandoned
        gc.collect()


@requires_mysql
def test_fifo_admission(label: str) -> None:
    order: list[int] = []
    with Pool(options(label), max_size=1, max_waiting=5) as pool, ThreadPoolExecutor(5) as executor:
        def borrow(index: int) -> None:
            with pool.acquire():
                order.append(index)

        workers: list[Future[None]] = []
        with pool.acquire():
            for index in range(5):
                workers.append(executor.submit(borrow, index))
                wait_for_queue(pool, index + 1)
        for worker in workers:
            worker.result(timeout=3)
        stats = pool.stats()
        assert order == list(range(5))
        assert stats.acquires == 6 and stats.waits == 5
        assert stats.waiting == stats.rejections == 0


@requires_mysql
def test_transaction_return_interrupted(label: str) -> None:
    original = LookupError("business failure")
    timer = alarm_for(SystemExit(23))
    with Pool(options(label, init_sql="SELECT SLEEP(0.6)"), max_size=1) as pool:
        try:
            with pytest.raises(LookupError) as caught:
                with pool.transaction() as conn:
                    conn.cursor().execute("SET @dirty=1")
                    timer.start(0.2)
                    raise original
            assert caught.value is original
            assert any("Additional failure at connection.close" in note for note in original.__notes__)
            assert pool.stats().discards == 1
        finally:
            timer.close()


@requires_mysql
@pytest.mark.parametrize("server_error", [False, True])
def test_busy_close_during_transaction_return(label: str, server_error: bool) -> None:
    opts = options(label, init_sql="SELECT SLEEP(0.5)")
    with Pool(opts, max_size=1) as pool, live(label) as other, live(label) as observer:
        check = observer.cursor()
        original: LookupError | SQLAeroError = LookupError("business failure")
        if server_error:
            with pytest.raises(SQLAeroError) as syntax:
                check.execute("SELECT FROM")
            original = syntax.value
            assert original.code == 1064

        failures: list[InterfaceBusyError] = []

        def close_other(_number: int, _frame: FrameType | None) -> None:
            try:
                other.close()
            except InterfaceBusyError as error:
                failures.append(error)
                raise

        with ThreadPoolExecutor(1) as executor:
            timer = NativeAlarm(close_other, sigint=True)
            work = None
            try:
                with pytest.raises(type(original)) as caught:
                    with pool.transaction() as conn:
                        conn.cursor().execute("SET @dirty=42")
                        work = executor.submit(
                            other.cursor().execute, "SELECT GET_LOCK('pool_return_busy',0), SLEEP(0.8)",
                        )
                        deadline = time.monotonic() + 2
                        while True:
                            check.execute("SELECT IS_USED_LOCK('pool_return_busy')")
                            if check.fetchone() == (other.connection_id,):
                                break
                            assert time.monotonic() < deadline
                            time.sleep(0.005)
                        timer.start(0.15)
                        raise original
            finally:
                timer.close()
            assert work is not None
            work.result(timeout=2)
            assert caught.value is original
            assert [error.code for error in failures] == [65546]
            notes = original.__notes__
            assert sum("ROLLBACK of the current transaction was confirmed" in n for n in notes) == 1
            assert sum("Additional failure at connection.close" in n for n in notes) == 1
            if isinstance(original, SQLAeroError):
                additional, = original.error_info.additional_errors
                assert (additional.stage, additional.code) == ("connection.close", 65546)
            stats = pool.stats()
            assert (stats.total, stats.discards, stats.leaks) == (0, 1, 0)


@requires_mysql
@pytest.mark.parametrize("business", [False, True])
def test_busy_exit(label: str, business: bool) -> None:
    with live(label) as observer, Pool(options(label), max_size=1, acquire_timeout=2) as pool:
        check = observer.cursor()
        identifier = f"pool_busy_{uuid4().hex[:12]}"
        check.execute(f"DROP TABLE IF EXISTS {identifier}")
        check.execute(f"CREATE TABLE {identifier} (n INT) ENGINE=InnoDB")
        try:
            with ThreadPoolExecutor(1) as executor:
                conn = work = None
                original = LookupError("business failure")
                with pytest.raises(LookupError if business else InterfaceBusyError) as busy:
                    with pool.transaction() as conn:
                        assert isinstance(conn, Connection)
                        cursor = conn.cursor()
                        cursor.execute(f"INSERT INTO {identifier} VALUES (1)")
                        work = executor.submit(cursor.execute, f"SELECT GET_LOCK('{identifier}',0), SLEEP(0.5)")
                        deadline = time.monotonic() + 2
                        while True:
                            check.execute(f"SELECT IS_USED_LOCK('{identifier}')")
                            if check.fetchone() == (conn.connection_id,):
                                break
                            assert time.monotonic() < deadline
                            time.sleep(0.005)
                        with pytest.raises(InterfaceBusyError):
                            conn.close()
                        if business:
                            raise original
                if business:
                    assert busy.value is original
                else:
                    assert isinstance(busy.value, InterfaceBusyError) and busy.value.code == 65546
                assert len(busy.value.__notes__) == 1
                action = "ROLLBACK" if business else "COMMIT"
                assert f"{action} was not attempted" in busy.value.__notes__[0]
                assert conn is not None and conn.closed and work is not None
                try:
                    work.result(timeout=2)
                except InterfaceError:
                    pass
                stats = pool.stats()
                assert (stats.in_use, stats.discards, stats.leaks) == (0, 1, 0)
                check.execute(f"SELECT COUNT(*) FROM {identifier}")
                assert check.fetchone() == (0,)
                with pool.transaction() as fresh:
                    assert fresh.connection_id != conn.connection_id
                    with pytest.raises(InterfaceError):
                        with fresh.transaction():
                            pytest.fail("nested transaction")
                    fresh.commit()
        finally:
            check.execute(f"DROP TABLE {identifier}")


@requires_mysql
def test_disconnect(label: str) -> None:
    identity = 0
    with Pool(options(label)) as pool, live(label) as admin:
        with pool.acquire() as conn:
            identity = conn.connection_id
        admin.cursor().execute(f"KILL CONNECTION {identity}")
        time.sleep(0.55)
        with pool.acquire() as fresh:
            assert fresh.connection_id != identity
        assert pool.stats().discards == 1
        with pytest.raises(LookupError):
            with pool.acquire() as dirty:
                dirty.cursor().execute("SET @dirty=1")
                admin.cursor().execute(f"KILL CONNECTION {dirty.connection_id}")
                raise LookupError
        assert pool.stats().discards == 2


@requires_mysql
@pytest.mark.skipif(not hasattr(os, "fork"), reason="requires fork")
@pytest.mark.parametrize("first", ["command", "ping", "stream", "stats", "acquire"])
def test_fork(label: str, first: str) -> None:
    # Other tests may have initialized background threads in optional libraries.
    supervised_fork(__name__, "fork_in_fresh_process", label, first)


def open_sockets() -> set[tuple[int, int]]:
    # A fresh connection can reuse an inherited socket's descriptor.
    identities: set[tuple[int, int]] = set()
    for fd in range(256):
        try:
            info = os.fstat(fd)
            if stat.S_ISSOCK(info.st_mode):
                identities.add((info.st_dev, info.st_ino))
        except OSError:
            continue
    return identities


def fork_in_fresh_process(label: str, first: str) -> None:
    if sys.platform == "win32":
        raise RuntimeError("requires fork")
    parent, child = socket.socketpair()
    before = open_sockets()
    with parent, child, Pool(options(label), min_size=5) as pool:
        with pool.acquire() as untouched, pool.acquire() as old, pool.acquire() as streaming:
            inherited = open_sockets() - before
            assert len(inherited) == 5
            lock = untouched.cursor()
            lock.execute("SELECT GET_LOCK('s3_fork_lock',0)")
            assert lock.fetchone() == (1,)
            untouched.schedule_close()
            command = old.cursor()
            stream = streaming.cursor(streaming=True)
            stream.execute("SELECT 7 UNION ALL SELECT 8")
            assert stream.fetchone() == (7,)
            explicit = pool.acquire()
            pid = os.fork()
            if pid == 0:
                parent.close()
                try:
                    if first == "acquire":
                        with pool.acquire() as fresh:
                            assert fresh.ping() and fresh.connection_id != old.connection_id
                    elif first == "stats":
                        assert pool.stats().total == 0
                    else:
                        with pytest.raises(InterfaceError):
                            if first == "command":
                                command.execute("SELECT 1")
                            elif first == "ping":
                                old.ping()
                            else:
                                stream.fetchone()
                    # No second pool call may perform the missing retirement.
                    assert not inherited.intersection(open_sockets())
                    assert untouched.closed and old.closed and streaming.closed
                    with warnings.catch_warnings(record=True) as recorded:
                        warnings.simplefilter("always", ResourceWarning)
                        with pytest.raises(InterfaceError):
                            explicit.close()
                        del explicit
                        gc.collect()
                    assert not any(w.category is ResourceWarning for w in recorded)
                    assert pool.stats().leaks == 0
                    child.sendall(b"1")
                    assert child.recv(1) == b"2"
                    if first != "acquire":
                        with pool.acquire() as new:
                            assert new.ping() and new.connection_id != old.connection_id
                    pool.close()
                except BaseException:
                    import traceback
                    traceback.print_exc()
                    os._exit(1)
                os._exit(0)
            child.close()
            explicit.close()
            try:
                assert parent.recv(1) == b"1"
                assert old.ping() and untouched.ping()
                untouched.close()
                deadline = time.monotonic() + 2
                while True:
                    command.execute("SELECT IS_USED_LOCK('s3_fork_lock')")
                    if command.fetchone() == (None,):
                        break
                    assert time.monotonic() < deadline
                    time.sleep(0.01)
                assert stream.fetchone() == (8,)
                with pool.acquire() as idle:
                    assert idle.ping()
                parent.sendall(b"2")
            finally:
                parent.close()
                assert os.waitpid(pid, 0)[1] == 0


@requires_mysql
@pytest.mark.parametrize(("outer", "inner", "code"), [(0.1, 3, 65557), (3, 0.1, 65552)])
def test_connect_budget(label: str, outer: float, inner: float, code: int) -> None:
    opts = options(label, connect_timeout=inner, init_sql="SELECT SLEEP(1)")
    pool = Pool(opts, acquire_timeout=outer)
    try:
        with pytest.raises(OperationalTimeoutError) as error:
            pool.acquire()
        assert error.value.code == code and pool.stats().total == 0
        assert pool.stats().timeouts == int(code == 65557)
    finally:
        pool.close()


def interruption(kind: str) -> BaseException:
    if kind == "exit":
        return SystemExit(23)
    if kind == "custom":
        return OperationalError("handler", code=777888, is_server_error=False)
    return KeyboardInterrupt()


def alarm_for(original: BaseException) -> NativeAlarm:
    def handler(_number: int, _frame: FrameType | None) -> None:
        raise original

    return NativeAlarm(handler, sigint=True)


@requires_mysql
@pytest.mark.parametrize("stage", ["wait", "connect", "reset"])
@pytest.mark.parametrize("kind", ["default", "custom", "exit"])
def test_interrupt(label: str, stage: str, kind: str) -> None:
    opts = options(label, init_sql=None if stage == "wait" else "SELECT SLEEP(0.6)")
    pool = Pool(opts, max_size=1, min_size=0)
    held = None if stage == "connect" else pool.acquire()
    if held is not None and stage == "reset":
        held.cursor().execute("SET @reset=1")
    original = interruption(kind)
    alarm = alarm_for(original) if kind != "default" else NativeAlarm(signal.default_int_handler, sigint=True)
    try:
        alarm.start(0.1)
        with pytest.raises(type(original)) as caught:
            if stage == "reset" and held is not None:
                held.close()
            else:
                pool.acquire()
        if kind != "default":
            assert caught.value is original
    finally:
        alarm.close()
        if held is not None:
            held.close()
        pool.close()
    stats = pool.stats()
    assert stats.total == stats.waiting == 0
    assert stats.cancellations == 1 and stats.discards == int(stage != "wait")
    assert stats.timeouts == stats.rejections == stats.connect_errors == 0
    assert stats.waits == int(stage == "wait")
    assert (stats.wait_seconds > 0) == (stage == "wait")


@requires_mysql
def test_partial_warmup_retry_and_commit(label: str) -> None:
    with live(label) as admin:
        cur = admin.cursor()
        identifier = f"pool_warm_{uuid4().hex[:12]}"
        cur.execute(f"DROP TABLE IF EXISTS {identifier}")
        cur.execute(f"CREATE TABLE {identifier} (n INT PRIMARY KEY) ENGINE=InnoDB")
        pool = Pool(options(label, init_sql=f"INSERT INTO {identifier} VALUES (1)"), min_size=2)
        try:
            with pytest.raises(SQLAeroError) as duplicate:
                pool.open()
            assert duplicate.value.code == 1062
            assert pool.stats().total == 0 and pool.stats().connect_errors == 1
            cur.execute(f"ALTER TABLE {identifier} DROP PRIMARY KEY")
            pool.open()
            assert pool.stats().idle == 2
            pool.open()
            assert pool.stats().connects == 3
            with pool.transaction() as conn:
                conn.cursor().execute(f"INSERT INTO {identifier} VALUES (2)")
            with pytest.raises(LookupError):
                with pool.transaction() as conn:
                    conn.cursor().execute(f"INSERT INTO {identifier} VALUES (3)")
                    raise LookupError
            cur.execute(f"SELECT n FROM {identifier} WHERE n>1")
            assert cur.fetchall() == ((2,),)
        finally:
            pool.close()
            cur.execute(f"DROP TABLE {identifier}")


@requires_mysql
def test_call_and_lazy_transaction(label: str) -> None:
    with live(label) as admin:
        cur = admin.cursor()
        identifier = f"pool_dirty_{uuid4().hex[:12]}"
        cur.execute(f"DROP PROCEDURE IF EXISTS {identifier}")
        cur.execute(f"CREATE PROCEDURE {identifier}() SET @secret=77")
        pool = Pool(options(label), min_size=3)
        try:
            with pool.transaction() as conn:
                assert pool.stats().total == 1
                conn.cursor().execute(f"CALL {identifier}()")
            assert pool.stats().resets == 1
            with pool.acquire() as fresh:
                cursor = fresh.cursor()
                cursor.execute("SELECT @secret")
                assert cursor.fetchone() == (None,)
        finally:
            pool.close()
            cur.execute(f"DROP PROCEDURE {identifier}")


def unix_socket() -> socket.socket:
    if sys.platform == "win32":
        raise RuntimeError("requires the owned Unix fixture socket")
    return socket.socket(socket.AF_UNIX)


def relay(
    listener: socket.socket, label: str, sent: bytearray, warmed: Event,
    interrupt: bool, seen: Event, *, pause: Event | None = None,
) -> None:
    import select

    with listener.accept()[0] as client, unix_socket() as server:
        server.connect(str(ROOT / f"{label}.sock"))
        while True:
            ready, _, _ = select.select([client, server], [], [], 3)
            if not ready:
                return
            for source in ready:
                data = source.recv(65536)
                if not data:
                    return
                if source is client and warmed.is_set():
                    if pause is not None:
                        seen.set()
                        assert pause.wait(10)
                        return
                    sent.extend(data)
                if source is server and warmed.is_set() and interrupt:
                    seen.set()
                    continue
                (server if source is client else client).sendall(data)


@requires_mysql
@pytest.mark.skipif(sys.platform == "win32", reason="uses the owned Unix fixture socket")
@pytest.mark.parametrize("multi", [False, True])
@pytest.mark.parametrize("init", [None, "SET @seed=73"])
@pytest.mark.parametrize("database", [None, "sqlaero_test"])
def test_delivery_packets(
    label: str, multi: bool, init: str | None, database: str | None,
) -> None:

    endpoint = ROOT / f"{uuid4().hex[:12]}.sock"
    sent = bytearray()
    capture = Event()
    capture.set()
    try:
        with unix_socket() as listener, ThreadPoolExecutor(1) as executor:
            listener.bind(str(endpoint))
            listener.listen(1)
            listener.settimeout(3)
            worker = executor.submit(relay, listener, label, sent, capture, False, Event())
            opts = options(
                label, unix_socket=endpoint, multi_statements=multi, init_sql=init, database=database,
            )
            identity = 0
            with Pool(opts, max_size=1) as pool:
                with pool.acquire() as clean:
                    identity = clean.connection_id
                assert pool.stats().resets == 0
                with pool.acquire() as conn:
                    assert conn.connection_id == identity
                    conn.cursor().execute("SET @dirty=1")
                if database is None:
                    # Dirty SQL invalidates the proof that DATABASE() is NULL.
                    assert pool.stats().discards == 1 and pool.stats().resets == 0
                else:
                    assert pool.stats().resets == 1
                    with pool.acquire() as restored:
                        assert restored.connection_id == identity
                        assert restored.multi_statements is multi
                    assert pool.stats().resets == 1
            worker.result(timeout=4)
    finally:
        endpoint.unlink(missing_ok=True)

    commands: list[bytes] = []
    offset = 0
    while offset < len(sent):
        size = int.from_bytes(sent[offset:offset + 3], "little")
        if sent[offset + 3] == 0:
            commands.append(bytes(sent[offset + 4:offset + 4 + size]))
        offset += size + 4
    assert offset == len(sent)
    options_sent = [cmd for cmd in commands if cmd.startswith(b"\x1b")]
    if database is None:
        assert b"\x1f" not in commands and not options_sent
        phases = [commands]
    else:
        reset = commands.index(b"\x1f")
        restore = commands[reset + 1:]
        option = bytes((0x1B, int(not multi), 0))
        assert options_sent == [option] and option in restore
        if init is not None:
            assert restore.index(option) < restore.index(b"\x03SET @seed=73")
        phases = [commands[:reset], restore]
    for phase in phases:
        assert sum(cmd.startswith(b"\x03SELECT @@SESSION.autocommit,") for cmd in phase) == 1
        facts = [cmd for cmd in phase if cmd.startswith(b"\x03SELECT @@SESSION.character_set_client,")]
        assert len(facts) == int(init is not None)
        if init is not None:
            assert phase.index(b"\x03SET @seed=73") < phase.index(facts[0])


@requires_mysql
@pytest.mark.skipif(sys.platform == "win32", reason="uses the owned Unix fixture socket")
@pytest.mark.parametrize("mode", ["probe", "custom", "exit", "rollback_custom", "rollback_exit", "pool_gc", "checkout_gc", "clean_close"])
def test_wire_cleanup_and_probe_interrupt(label: str, mode: str) -> None:
    """Count bytes after warmup or pause just the probe reply on a real session."""

    endpoint = ROOT / f"{uuid4().hex[:12]}.sock"
    rollback = mode.startswith("rollback_")
    interrupt = rollback or mode in ("probe", "custom", "exit")
    warmed = Event()
    sent = bytearray()
    seen = Event()

    try:
        with unix_socket() as listener, ThreadPoolExecutor(1) as executor:
            listener.bind(str(endpoint))
            listener.listen(1)
            listener.settimeout(3)
            worker = executor.submit(relay, listener, label, sent, warmed, interrupt, seen)
            pool = Pool(options(label, unix_socket=endpoint), acquire_timeout=2)
            pool.open()
            held = pool.acquire() if rollback else None
            if held is not None:
                held.begin()
            warmed.set()
            if mode == "pool_gc":
                with pytest.warns(ResourceWarning, match="Open Pool"):
                    del pool
                    gc.collect()
            elif mode == "checkout_gc":
                conn = pool.acquire()
                with pytest.warns(ResourceWarning, match="Unreturned"):
                    del conn
                    gc.collect()
                pool.close()
            elif mode == "clean_close":
                pool.acquire().close()
                pool.close()
            else:
                if not rollback:
                    time.sleep(0.55)
                original = interruption(mode.removeprefix("rollback_"))
                timer = alarm_for(original) if mode != "probe" else NativeAlarm(signal.default_int_handler, sigint=True)
                try:
                    timer.start(0.2)
                    with pytest.raises(type(original)) as caught:
                        if held is not None:
                            held.close()
                        else:
                            pool.acquire()
                    if mode != "probe":
                        assert caught.value is original
                finally:
                    timer.close()
                assert seen.is_set()
                stats = pool.stats()
                assert stats.total == stats.waiting == stats.connecting == 0
                assert stats.discards == stats.connects == stats.cancellations == 1
                assert stats.timeouts == stats.rejections == 0
                assert stats.acquires == int(rollback) and stats.connect_errors == 0
                pool.close()
            worker.result(timeout=4)
            # COM_QUIT and COM_PING are each a four-byte header and one byte.
            if rollback:
                assert len(sent) == 5 + len("ROLLBACK AND NO CHAIN NO RELEASE")
            else:
                assert len(sent) == (5 if interrupt or mode == "clean_close" else 0)
    finally:
        endpoint.unlink(missing_ok=True)


def pool_socket(endpoint: str) -> socket.socket:
    """Duplicate the only pool client connected to this test's private relay."""
    if sys.platform == "win32":
        raise RuntimeError("requires the owned Unix fixture socket")
    for name in os.listdir("/dev/fd"):
        try:
            fd = int(name)
            if not stat.S_ISSOCK(os.fstat(fd).st_mode):
                continue
            with socket.fromfd(fd, socket.AF_UNIX, socket.SOCK_STREAM) as client:
                if client.getpeername() == endpoint:
                    return client.dup()
        except OSError:
            # The directory descriptor has closed, or this is a listener.
            continue
    pytest.fail("pool socket not found")


@requires_mysql
@pytest.mark.parametrize("kind", ["custom", "exit"])
def test_interrupt_idle_close(label: str, kind: str) -> None:
    """Send SIGINT only after the pool is sealed and QUIT processing has begun."""
    if sys.platform == "win32":
        pytest.skip("requires Unix socket and POSIX thread-directed SIGINT")
    from threading import get_ident

    endpoint = ROOT / f"{uuid4().hex[:12]}.sock"
    pool = Pool(options(label, unix_socket=endpoint), min_size=0, max_size=3)
    warmed = Event()
    paused = Event()
    release = Event()
    first_sent = bytearray()
    last_sent = bytearray()
    original = interruption(kind)
    main_thread = get_ident()
    closing = False

    def signal_after_quit() -> None:
        relay(listener, label, first_sent, warmed, False, Event())
        assert first_sent == b"\x01\x00\x00\x00\x01"
        assert pool.closed and closing
        if sys.platform != "win32":
            signal.pthread_kill(main_thread, signal.SIGINT)

    def handler(_number: int, _frame: FrameType | None) -> None:
        if closing:
            raise original

    try:
        with unix_socket() as listener, ThreadPoolExecutor(3) as executor:
            listener.bind(str(endpoint))
            listener.listen(1)
            listener.settimeout(3)
            middle = executor.submit(relay, listener, label, bytearray(), warmed,
                                     False, paused, pause=release)
            blocked = pool.acquire()
            with pool_socket(str(endpoint)) as writer:
                sender = executor.submit(signal_after_quit)
                first = pool.acquire()
                tail = executor.submit(relay, listener, label, last_sent, warmed, False, Event())
                last = pool.acquire()
                # The idle queue drains in return order.
                first.close()
                blocked.close()
                last.close()
                assert pool.stats().idle == 3
                warmed.set()
                writer.sendall(b"x")
                assert paused.wait(3)
                # The relay discards this padding locally. Keep the second
                # QUIT blocked until the first relay has delivered SIGINT.
                blocking = os.get_blocking(writer.fileno())
                writer.setblocking(False)
                try:
                    padding = bytes(4096)
                    with pytest.raises(BlockingIOError):
                        while True:
                            writer.send(padding)
                finally:
                    writer.setblocking(blocking)

            previous = signal.signal(signal.SIGINT, handler)
            try:
                with pytest.raises(type(original)) as caught:
                    closing = True
                    try:
                        pool.close()
                    finally:
                        closing = False
                assert caught.value is original
                assert pool.closed and pool.stats().total == 0
                pool.close()
                assert pool.stats().cancellations == 1 and pool.stats().discards == 0
            finally:
                release.set()
                try:
                    sender.result()
                finally:
                    signal.signal(signal.SIGINT, previous)
            middle.result()
            tail.result()
            assert not last_sent
    finally:
        endpoint.unlink(missing_ok=True)


@requires_mysql
@pytest.mark.parametrize("prepared", [False, True])
@pytest.mark.parametrize("streaming", [False, True])
def test_version_comment_session_isolation(
    label: str, prepared: bool, streaming: bool,
) -> None:
    with live(label) as admin, admin.cursor() as setup:
        identifier = f"pool_checkout_vars_{uuid4().hex[:12]}"
        setup.execute(f"DROP PROCEDURE IF EXISTS {identifier}")
        setup.execute(f"CREATE PROCEDURE {identifier}() SELECT 42 INTO @test")
        try:
            disable = "SET SESSION session_track_state_change=OFF, session_track_system_variables=''"
            call = f"CALL sqlaero_test.{identifier}()"
            statements = [
                f"/*!99999 SELECT {body} */ {command}"
                for body in ("1", "/*+ MAX_EXECUTION_TIME(1000) */ 1", "/* note */ 1")
                for command in (disable, call)
            ]
            statements.extend((
                f"/*!99999 SELECT 'unclosed */ {disable}",
                "/*!50000 SELECT '*/' INTO @test */",
                r"/*!50000 SELECT '\*/' INTO @test */",
                "/*! SELECT 42 AS `*/` INTO @test */",
                "/*!50000 SELECT 42 -- */ 'comment\n INTO @test */",
                "/*!50000 SELECT 42 # */ 'comment\n INTO @test */",
            ))
            if not prepared:
                statements.extend(
                    f"/*!50000 SELECT '*/' AS x */; {command}" for command in (call, disable)
                )
            for database in ("sqlaero_test", None):
                with Pool(options(label, database=database), max_size=1) as pool:
                    for sql in statements:
                        before = pool.stats()
                        with pool.acquire() as conn:
                            with conn.cursor(prepared=prepared, streaming=streaming) as cur:
                                cur.execute(sql)
                        assert pool.stats().resets - before.resets == int(database is not None)
                        assert pool.stats().discards - before.discards == int(database is None)
                        with pool.acquire() as other:
                            assert (other.connection_id == conn.connection_id) == (database is not None)
                            cur = other.cursor()
                            cur.execute(
                                "SELECT @test, @@session_track_state_change, "
                                "FIND_IN_SET('session_track_state_change', "
                                "@@session_track_system_variables)>0"
                            )
                            assert cur.fetchone() == (None, 1, 1)
        finally:
            setup.execute(f"DROP PROCEDURE {identifier}")


@requires_mysql
def test_clean_crud_keeps_prepared_handle(label: str) -> None:
    with live(label) as admin, admin.cursor() as setup:
        identifier = f"pool_checkout_crud_{uuid4().hex[:12]}"
        setup.execute(f"DROP TABLE IF EXISTS {identifier}")
        setup.execute(f"CREATE TABLE {identifier} (n INT)")
        try:
            with Pool(options(label), max_size=1) as pool:
                for index in range(2):
                    with pool.acquire() as conn:
                        before = statement_counts(conn)
                        with conn.cursor(prepared=True, streaming=bool(index)) as cur:
                            cur.execute("SELECT /*+ MAX_EXECUTION_TIME(1000) */ %s", (index,))
                            assert cur.fetchall() == ((index,),)
                        after = statement_counts(conn)
                        assert after["Client_stmt_prepare"] - before["Client_stmt_prepare"] == 1 - index
                        with conn.cursor() as crud:
                            for statement in (
                                "/* note */ SELECT 1",
                                "/*+ MAX_EXECUTION_TIME(1000) */ SELECT 1",
                                "/*!99999 SELECT 1 */ SELECT 1",
                                "/*!50000 SELECT 1 */",
                            ):
                                crud.execute(statement)
                                assert crud.fetchone() == (1,)
                            crud.execute(f"INSERT INTO {identifier} VALUES (1)")
                            crud.execute(f"UPDATE {identifier} SET n=2")
                            crud.execute(f"DELETE FROM {identifier}")
                    assert pool.stats().resets == pool.stats().discards == 0
        finally:
            setup.execute(f"DROP TABLE {identifier}")


def test_cancellations_documentation() -> None:
    doc = inspect.getdoc(PoolStats.cancellations)
    assert doc and "synchronous signal" in doc.lower() and "asynchronous cancellations" in doc


def test_commit_confirmed_before_interrupted_reset() -> None:
    original = CancelledByHandler("reset")

    def interrupt(_number: int, _frame: FrameType | None) -> None:
        raise original

    def script(peer: socket.socket) -> None:
        for sql in (b"START TRANSACTION", b"SET @dirty=1", b"COMMIT AND NO CHAIN NO RELEASE"):
            assert _request(peer) == b"\x03" + sql
            _send(peer, [_ok(2 if sql.startswith(b"COMMIT") else 3)])
        assert _request(peer) == b"\x1f"
        _thread.interrupt_main()
        assert not peer.recv(1)

    with scripted_pool(script, database="fixture") as pool:
        signal.signal(signal.SIGINT, interrupt)
        with pytest.raises(CancelledByHandler) as caught:
            with pool.transaction() as conn:
                conn.cursor().execute("SET @dirty=1")
        assert caught.value is original
        assert sum("COMMIT was fully confirmed" in note for note in original.__notes__) == 1
        assert_settled(pool, 1, 1)


@pytest.mark.parametrize("stage", ["before", "awaiting", "server_err", "after"])
@pytest.mark.parametrize("managed", [False, True])
@pytest.mark.parametrize("library", [False, True])
def test_rollback_failure_facts(stage: str, managed: bool, library: bool) -> None:
    def script(peer: socket.socket) -> None:
        assert _request(peer) == b"\x03START TRANSACTION"
        _send(peer, [_ok(3)])
        if stage != "before":
            assert _request(peer) == b"\x03ROLLBACK AND NO CHAIN NO RELEASE"
            if stage == "server_err":
                _send(peer, [b"\xff\x28\x04#42000rollback rejected"])
            else:
                _thread.interrupt_main()
                if stage == "after":
                    _send(peer, [_ok()])
                    assert _request(peer) == b"\x01"
                    return
        assert not peer.recv(1)

    facts = {
        "before": "ROLLBACK was not attempted",
        "awaiting": "ROLLBACK outcome is unknown",
        "server_err": "server returned an error for ROLLBACK",
        "after": "ROLLBACK of the current transaction was confirmed",
    }
    with scripted_pool(script) as pool:
        conn = None if managed else pool.acquire()
        scope = pool.transaction() if conn is None else conn.transaction()
        primary = (OperationalError("primary", code=1234, is_server_error=True)
                   if library else ValueError("primary"))
        cause = RuntimeError("cause")
        with pytest.raises(type(primary)) as caught:
            scope.__enter__()
            try:
                raise primary from cause
            finally:
                finish = partial(scope.__exit__, type(primary), primary, primary.__traceback__)
                if stage == "before":
                    pending(finish)
                else:
                    finish()
        assert caught.value is primary and primary.__cause__ is cause and primary.__context__ is None
        notes = primary.__notes__
        assert [key for note in notes for key, fact in facts.items() if fact in note] == [stage]
        assert sum("Additional failure at transaction.rollback" in note for note in notes) == 1
        if isinstance(primary, OperationalError):
            additional = primary.error_info.additional_errors
            assert len(additional) == 1 and additional[0].stage == "transaction.rollback"
            assert additional[0].code == (1064 if stage == "server_err" else 65557)
            assert additional[0].is_server_error is (stage == "server_err")
        if conn is not None:
            conn.close()
        assert_settled(pool, int(stage in ("before", "awaiting") or (managed and stage == "after")),
                       int(stage != "after"))


@pytest.mark.parametrize("managed", [False, True])
@pytest.mark.parametrize("mode", ["default", "deadline", "reraise"])
def test_rollback_interruption_reason(managed: bool, mode: str) -> None:
    primary = ValueError("business")
    cause = RuntimeError("cause")

    def script(peer: socket.socket) -> None:
        assert _request(peer) == b"\x03START TRANSACTION"
        _send(peer, [_ok(3)])
        if mode == "reraise":
            assert _request(peer) == b"\x03ROLLBACK AND NO CHAIN NO RELEASE"
            _thread.interrupt_main()
        assert not peer.recv(1)

    def handle(_number: int, _frame: FrameType | None) -> None:
        if mode == "reraise":
            raise primary
        # Return normally after consuming the budget at the pre-send check.
        time.sleep(0.1)

    with scripted_pool(script) as pool:
        signal.signal(signal.SIGINT, signal.default_int_handler if mode == "default" else handle)
        conn = None if managed else pool.acquire()
        scope = pool.transaction() if conn is None else conn.transaction()
        entered = scope.__enter__()
        if mode == "deadline":
            owner = conn if conn is not None else entered
            assert isinstance(owner, Connection)
            owner.operation_timeout = 0.05
        with pytest.raises(ValueError) as caught:
            try:
                raise primary from cause
            finally:
                finish = partial(scope.__exit__, type(primary), primary, primary.__traceback__)
                if mode == "reraise":
                    finish()
                else:
                    pending(finish)
        assert caught.value is primary and primary.__cause__ is cause and primary.__context__ is None
        notes = primary.__notes__
        assert sum(note.startswith("ROLLBACK outcome is unknown") for note in notes) == int(mode == "reraise")
        assert sum(note.startswith("ROLLBACK was not attempted") for note in notes) == int(mode != "reraise")
        assert sum(note.startswith("Additional failure at transaction.rollback") for note in notes) == 1
        if mode == "default":
            assert notes == [
                "ROLLBACK was not attempted because a signal interrupted cleanup before sending.",
                "Additional failure at transaction.rollback",
            ]
        elif mode == "deadline":
            assert "signal" not in " ".join(notes).lower()
            assert "65544" in notes[-1]
        if conn is not None:
            conn.close()
        assert_settled(pool, int(mode != "deadline"), 1)


@pytest.mark.parametrize("stage", ["fifo", "race", "ping", "close", "signal", "timeout"])
def test_expiry_during_publication(stage: str) -> None:
    lifetime = 1.0 if stage == "ping" else 0.2
    order: list[str] = []
    replacing = Event()
    with socket.socket() as listener, ThreadPoolExecutor(3) as executor:
        listener.bind(("127.0.0.1", 0))
        listener.listen()
        listener.settimeout(5)
        options = ConnectOptions(user="fixture", host="127.0.0.1", port=listener.getsockname()[1],
                                 ssl=SSL(mode="DISABLED"), multi_statements=True, autocommit=True)
        pool = Pool(options, min_size=0, max_size=1, max_lifetime=lifetime,
                    max_waiting=0 if stage == "race" else None,
                    acquire_timeout=0.55 if stage == "timeout" else 3)

        def serve() -> None:
            if stage == "fifo":
                with listener.accept()[0] as held:
                    held.settimeout(5)
                    _initialize(held, True)
                    assert not held.recv(1)
            with listener.accept()[0] as old:
                old.settimeout(5)
                if stage == "ping":
                    _initialize(old, True)
                    assert _request(old) == b"\x0e"
                    time.sleep(0.55)
                    _send(old, [_ok()])
                else:
                    time.sleep(lifetime + 0.05)
                    _initialize(old, True)
                assert not old.recv(1)
            with listener.accept()[0] as new:
                new.settimeout(5)
                replacing.set()
                if stage in ("timeout", "signal"):
                    if stage == "signal":
                        _thread.interrupt_main()
                    assert not new.recv(1)
                    return
                if stage == "close":
                    pool.close()
                _initialize(new, True)
                if stage == "close":
                    assert not new.recv(1)
                else:
                    assert _request(new) == b"\x01"

        def borrow(name: str) -> None:
            with pool.acquire():
                order.append(name)

        def compete() -> None:
            # Try to take any gap between expiry and replacement. A reserved
            # dial must never expose a free slot to this zero-wait challenger.
            deadline = time.monotonic() + 4
            while not replacing.is_set():
                assert time.monotonic() < deadline
                if pool.stats().total == 0:
                    borrow("B")
                    return
                time.sleep(0)

        server = executor.submit(serve)
        try:
            if stage == "fifo":
                first = pool.acquire()
                first.schedule_close()
                a = executor.submit(borrow, "A")
                wait_for_queue(pool, 1)
                b = executor.submit(borrow, "B")
                wait_for_queue(pool, 2)
                first.close()
                a.result(timeout=5)
                b.result(timeout=5)
                assert order == ["A", "B"]
                assert pool.stats().waits == 2 and pool.stats().acquires == 3
            elif stage == "race":
                a = executor.submit(borrow, "A")
                deadline = time.monotonic() + 3
                while not pool.stats().connecting:
                    assert time.monotonic() < deadline
                    time.sleep(0.001)
                compete()
                a.result(timeout=5)
                assert order == ["A"]
            elif stage == "ping":
                pool.acquire().close()
                time.sleep(0.55)
                borrow("A")
                assert pool.stats().connects == 2
            elif stage == "signal":
                with pytest.raises(KeyboardInterrupt):
                    pool.acquire()
                assert pool.stats().cancellations == 1
            else:
                with pytest.raises(InterfaceError if stage == "close" else OperationalTimeoutError) as caught:
                    pool.acquire()
                assert caught.value.code == (65559 if stage == "close" else 65557)
                assert pool.stats().timeouts == int(stage == "timeout")
            stats = pool.stats()
            assert stats.expirations == 1 and stats.rejections == 0
            assert stats.waiting == stats.connecting == stats.in_use == stats.leaks == 0
            assert stats.cancellations == int(stage == "signal")
        finally:
            pool.close()
            server.result(timeout=6)


def test_native_resources_reject_pickle() -> None:
    import struct

    import sqlaero
    from sqlaero.retry import Retry, RetryRule
    from tests._support.commands import quit_only
    from tests._support.loopback import capture, connection

    seen: set[type[object]] = set()

    def reject(value: Any) -> None:
        message = f"^{type(value).__name__} objects cannot be pickled$"
        with pytest.raises(TypeError, match=message):
            value.__reduce__()
        for protocol in (10**20, "bad", *range(pickle.HIGHEST_PROTOCOL + 1)):
            with pytest.raises(TypeError, match=message):
                value.__reduce_ex__(protocol)
        for protocol in range(pickle.HIGHEST_PROTOCOL + 1):
            with pytest.raises(TypeError, match=message):
                pickle.dumps(value, protocol)
        seen.add(value.__class__)

    def check_connection(conn: Any, *, asynchronous: bool) -> None:
        reject(conn)
        reject(conn.transaction())
        for name in sqlaero.__all__:
            if name.endswith("Cursor") and name.startswith("Async") == asynchronous:
                cursor = conn.cursor(getattr(sqlaero, name))
                assert type(cursor) is getattr(sqlaero, name)
                reject(cursor)

    settings = ConnectOptions(user="fixture")
    pool = Pool(settings, min_size=0)
    rule = RetryRule(error_types=ValueError)
    retry = Retry(rule)
    iterator = iter(retry)
    for value in (
        settings, pool, pool.stats(), pool.transaction(), rule, retry, iterator, next(iterator),
        SSL(), sqlaero.Compression(algorithms="zlib"), SQLAeroError().error_info,
        sqlaero.Geometry.from_wkb(struct.pack("<BIdd", 1, 1, 1.0, 2.0)), sqlaero.Vector([1.0, 2.0]),
    ):
        reject(value)
    with connection(quit_only) as conn:
        check_connection(conn, asynchronous=False)

    async def run() -> None:
        with capture(quit_only) as options:
            acquisition = sqlaero.aconnect(options)
            reject(acquisition)
            async with acquisition as conn:
                check_connection(conn, asynchronous=True)
        pool = sqlaero.AsyncPool(settings, min_size=0)
        reject(pool)
        reject(pool.transaction())
        await pool.close()

    asyncio.run(run())
    assert len(seen) == 40

    from sqlaero import sqlfunc, sqlintv, sqltype
    from sqlaero._sqlaero import _rows_from_packets
    from tests._support.wire import packets

    columns = _rows_from_packets(packets([column("x")], [])).columns
    for value in (
        columns, columns[0], iter(columns), sqlaero.Column("x"), sqlaero.JSON({}),
        sqlaero.CustomEscape(1, str), sqlfunc.ABS(1), sqlfunc.LCASE("a"),
        sqlfunc.GeomCollection(), sqlfunc.LOCALTIME(), sqlfunc.JSON_VALUE("{}", "$"),
        sqlintv.DAY(1), sqlintv.YEAR_MONTH(1, 2), sqltype.SIGNED(), sqltype.TIME(),
        sqltype.DECIMAL(5, 2), sqltype.CHAR(), sqltype.GEOMETRYCOLLECTION(),
    ):
        reject(value)


def test_queue_limits_and_gc_ownership() -> None:
    from tests._support.commands import acknowledge, begin, silence
    from tests._support.loopback import capture

    settings = ConnectOptions(user="offline")
    assert Pool(settings, max_waiting=None).max_waiting is None
    assert Pool(settings, max_size=65535, max_waiting=65535).max_waiting == 65535
    with pytest.raises(ValueError):
        Pool(settings, max_size=65536)
    with pytest.raises(ValueError):
        Pool(settings, max_waiting=65536)

    def server(peer: socket.socket) -> None:
        begin(peer)
        acknowledge(peer, b"\x03COMMIT AND NO CHAIN NO RELEASE")
        silence(peer)

    with capture(server) as options:
        pool = Pool(options)
        scope = pool.transaction()
        conn = scope.__enter__()
        assert sum(item is options for item in gc.get_referents(pool)) == 1
        assert sum(item is pool for item in gc.get_referents(scope)) == 1
        assert sum(item is conn for item in gc.get_referents(scope)) == 1
        assert gc.is_tracked(conn) and gc.get_referents(conn)
        conn.schedule_close()
        scope.__exit__(None, None, None)
        assert conn.closed and pool.stats().total == 0
        pool.close()


def test_escape_checks_structural_and_virtual_async_roots() -> None:
    from abc import ABCMeta
    from collections.abc import AsyncIterable
    from tests._support.commands import quit_only
    from tests._support.loopback import capture

    class Dual(list[int]):
        def __aiter__(self) -> Any:
            raise AssertionError("async iterator invoked")

    class Virtual(list[int]):
        pass

    assert isinstance(AsyncIterable, ABCMeta)
    AsyncIterable.register(Virtual)
    from sqlaero import _sqlaero
    registry = getattr(_sqlaero, "_scalar_types")
    with capture(quit_only) as options:
        with Pool(options) as pool, pool.acquire() as conn:
            for root in (Dual([1]), Virtual([2])):
                with pytest.raises(TypeError):
                    conn.escape(root)
            assert conn.escape([1, 2]) == ("1", "2")
            assert sum(item is registry for item in gc.get_referents(conn)) == 1
            assert sum(item is AsyncIterable for item in gc.get_referents(registry)) == 1


@pytest.mark.parametrize("phase", ["dial", "idle", "rollback", "async_return"])
def test_pool_handoff_memory_error(phase: str) -> None:
    from tests._support.subprocess_runner import native_probe

    native_probe(inspect.cleandoc("""
        import _testcapi
        import asyncio
        from unittest.mock import patch
        check_import()
        from sqlaero import Pool, AsyncPool, _async_bridge
        from tests._support.commands import begin, quit_only, silence
        from tests._support.loopback import capture

        phase = sys.argv[1]
        enable = _testcapi.set_nomemory
        disable = _testcapi.remove_mem_hooks

        def rollback(peer):
            begin(peer)
            silence(peer)

        def verify(pool, error):
            stats = pool.stats()
            counts = (stats.total, stats.connecting, stats.in_use, stats.connect_errors, stats.discards)
            assert type(error) is MemoryError, (phase, type(error), counts)
            assert counts == (0, 0, 0, int(phase == "dial"), int(phase != "dial")), counts

        def sync(pool):
            if phase == "idle":
                pool.open()
            if phase == "rollback":
                conn = pool.acquire()
                conn.begin()
                call = conn.close
            else:
                call = pool.acquire
            try:
                try:
                    enable(0, 1)
                    call()
                finally:
                    disable()
            except BaseException as error:
                verify(pool, error)
            else:
                raise AssertionError("allocation was not rejected")
            with pool.acquire():
                assert pool.stats().in_use == 1
            pool.close()

        async def asynchronous(pool):
            conn = await pool.acquire()
            pending = conn.close()
            drive = _async_bridge._drive

            async def inject(state):
                # Arm only the nested return driver, after close has dispatched.
                work = drive(state)
                try:
                    enable(0, 1)
                    return await work
                finally:
                    disable()

            with patch.object(_async_bridge, "_drive", inject):
                try:
                    await pending
                except BaseException as error:
                    verify(pool, error)
                else:
                    raise AssertionError("allocation was not rejected")
            async with pool.acquire():
                assert pool.stats().in_use == 1
            await pool.close()

        peers = {"dial": (), "idle": (silence,), "rollback": (rollback,), "async_return": (silence,)}
        with capture(*peers[phase], quit_only) as settings:
            if phase == "async_return":
                asyncio.run(asynchronous(AsyncPool(settings, max_size=1)))
            else:
                sync(Pool(settings, max_size=1))
    """), phase)


@pytest.mark.skipif(not hasattr(os, "fork"), reason="requires fork")
@pytest.mark.parametrize("mode", ["sync", "async"])
def test_inherited_control_arguments(mode: str) -> None:
    supervised_fork(__name__, "inherited_control_arguments", mode)


def inherited_control_arguments(mode: str) -> None:
    from tests._support.commands import quit_only
    from tests._support.loopback import capture

    def check(conn: Any) -> None:
        if sys.platform == "win32":
            raise RuntimeError("requires fork")
        pid = os.fork()
        if pid:
            assert os.waitpid(pid, 0)[1] == 0
            return
        failures: list[tuple[str, Any, Any]] = []
        try:
            for method, valid, invalid in (
                (conn.create_savepoint, "s", ""),
                (conn.release_savepoint, "s", "a\0b"),
                (conn.rollback_to_savepoint, "s", ""),
                (conn.set_wait_timeout, 1, 0),
                (conn.set_net_read_timeout, 1, 0),
                (conn.set_net_write_timeout, 1, 0),
                (conn.set_innodb_lock_wait_timeout, 1, 0),
            ):
                for argument, expected in ((None, TypeError), (invalid, ValueError),
                                           (valid, 65537 if mode == "sync" else 65560)):
                    try:
                        result = method(argument)
                        if mode == "async":
                            asyncio.run(result)
                    except BaseException as exc:
                        actual = getattr(exc, "code", type(exc))
                        if actual == expected:
                            continue
                    else:
                        actual = "accepted"
                    failures.append((method.__name__, argument, actual))
            if failures:
                print(failures, file=sys.stderr, flush=True)
            os._exit(int(bool(failures)))
        except BaseException:
            os._exit(2)

    async def run() -> None:
        async with AsyncPool(settings) as pool, pool.acquire() as conn:
            check(conn)

    with capture(quit_only) as settings:
        if mode == "async":
            asyncio.run(run())
        else:
            with Pool(settings) as pool, pool.acquire() as conn:
                check(conn)
