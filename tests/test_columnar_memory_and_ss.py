"""Atomic columnar handover, streaming recovery and preflight wire boundaries."""

from concurrent.futures import ThreadPoolExecutor
import gc
from importlib import import_module
from importlib.abc import Loader
from importlib.util import spec_from_loader
import select
from socket import socket
import sys
from threading import Event
from time import monotonic, sleep
from types import FrameType
from typing import Any
import weakref

import pytest
import sqlaero
from sqlaero.errors import (
    InterfaceBusyError, InterfaceError, NotSupportedError, OperationalError,
    OperationalTimeoutError, SQLAeroErrorCode,
)
from _native_signal import NativeAlarm
from test_buffered_reader import column
from test_columnar_optional_deps import questions
from test_columnar_outputs import BACKENDS, kind, provider, rows
from test_public_connection import live, requires_mysql

wire = import_module("test_streaming_state_machine")
BLOBS = ("WITH RECURSIVE t(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM t WHERE i<10) "
         "SELECT i, CAST(REPEAT('x',IF(i=1,1,65536)) AS BINARY) AS b FROM t")
MEMBERS = [f"m{i}" for i in range(64)]


def check_blobs(cur: Any, backend: str) -> list[Any]:
    delivered: list[Any] = []
    for ordinal in range(1, 11):
        batch = cur.fetchone()
        assert rows(batch, backend) == [(ordinal, b"x" * (1 if ordinal == 1 else 65536))]
        delivered.append(batch)
    assert cur.fetchone() is None
    return delivered


@requires_mysql
@pytest.mark.parametrize("label", ["84", "97"])
@pytest.mark.parametrize("prepared", [False, True])
@pytest.mark.parametrize("backend", BACKENDS)
def test_prefix(label: str, prepared: bool, backend: str) -> None:
    provider(backend)
    if backend == "Arrow" and not prepared:
        check_latin1_tail(extra=0)
        check_latin1_tail(extra=100_000)
        check_latin1_tail(extra=1, retire=True)
    deliveries: list[list[Any]] = []
    with live(label, result_memory_limit=524288) as conn:
        db: Any = conn
        assert conn.max_received_packet == 64 * 1024 * 1024
        with db.cursor(kind(backend, True), prepared=prepared) as cur:
            cur.execute(BLOBS)
            deliveries.append(check_blobs(cur, backend))
            assert conn.ping()
            cur.execute(BLOBS)
            with pytest.raises(OperationalError) as failure:
                cur.fetchall()
            assert failure.value.code == SQLAeroErrorCode.RESOURCE_LIMIT
            assert not conn.closed
            assert cur.scroll(0, mode="absolute") is None
            deliveries.append(check_blobs(cur, backend))
            assert conn.ping()
    assert len(deliveries) == 2
    for batches in deliveries:
        assert rows(batches[0], backend) == [(1, b"x")]
        assert rows(batches[-1], backend) == [(10, b"x" * 65536)]


@requires_mysql
@pytest.mark.parametrize("label", ["84", "97"])
@pytest.mark.parametrize("prepared", [False, True])
@pytest.mark.parametrize("backend", BACKENDS)
def test_shared_pool(label: str, prepared: bool, backend: str) -> None:
    provider(backend)
    with live(label, result_memory_limit=4 << 20, total_result_memory_limit=2 << 20) as conn:
        db: Any = conn
        with db.cursor(kind(backend, True), prepared=prepared) as cur:
            cur.execute(BLOBS)
            original = cur.fetchall()
            held = [conn.cursor(), conn.cursor()]
            for owner in held:
                owner.execute("SELECT REPEAT('h',524288)")
            cur.execute(BLOBS)
            with pytest.raises(OperationalError) as pressure:
                cur.fetchall()
            assert pressure.value.code == SQLAeroErrorCode.RESOURCE_LIMIT
            assert "total result memory limit" in pressure.value.message
            assert not conn.closed
            for owner in held:
                assert owner.fetchone() == ("h" * 524288,)
                owner.close()
            restored = cur.fetchall()
            assert conn.ping()
            expected = [(i, b"x" * (1 if i == 1 else 65536)) for i in range(1, 11)]
            assert rows(original, backend) == rows(restored, backend) == expected


def set_table(db: Any) -> str:
    members = ",".join(f"'{member}'" for member in MEMBERS)
    with db.cursor() as ddl:
        ddl.execute(f"CREATE TEMPORARY TABLE members (v SET({members}))")
        ddl.execute(f"INSERT INTO members VALUES ('{','.join(MEMBERS)}')")
    return ("WITH RECURSIVE seq(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM seq WHERE i<900) "
            "SELECT i,v FROM seq CROSS JOIN members ORDER BY i")


@requires_mysql
@pytest.mark.parametrize("label", ["84", "97"])
@pytest.mark.parametrize("prepared", [False, True])
@pytest.mark.parametrize("backend", BACKENDS)
def test_set_prefix(label: str, prepared: bool, backend: str) -> None:
    provider(backend)
    with live(label, decode_set=True, result_memory_limit=256 << 10) as conn:
        db: Any = conn
        sql = set_table(db)
        assert conn.max_received_packet == 64 << 20
        with db.cursor(kind(backend, True), prepared=prepared) as cur:
            cur.execute(sql)
            with pytest.raises(OperationalError) as pressure:
                cur.fetchall()
            assert pressure.value.code == SQLAeroErrorCode.RESOURCE_LIMIT
            assert not conn.closed
            for ordinal in range(1, 901):
                assert rows(cur.fetchone(), backend) == [(ordinal, MEMBERS)]
            assert cur.fetchone() is None and conn.ping()


@requires_mysql
@pytest.mark.parametrize("label", ["84", "97"])
def test_recursive_views(label: str) -> None:
    pl = provider("Polars")
    check_polars_handover(label, pl)
    # 900 * 64 child views alone require 921600 bytes, before strings,
    # offsets and retained rows. A parent-only estimate fits this limit.
    with live(label, decode_set=True, result_memory_limit=1 << 20) as conn:
        sql = set_table(conn)
        with conn.cursor(sqlaero.PolarsCursor) as cur:
            cur.execute(sql)
            with pytest.raises(OperationalError) as pressure:
                cur.fetchall()
            assert pressure.value.code == SQLAeroErrorCode.RESOURCE_LIMIT
            for start in range(1, 901, 100):
                assert rows(cur.fetchmany(100), "Polars") == [
                    (i, MEMBERS) for i in range(start, start + 100)
                ]
            assert cur.fetchone() is None


@requires_mysql
@pytest.mark.parametrize("label", ["84", "97"])
@pytest.mark.parametrize("backend", BACKENDS)
def test_hard_limit(label: str, backend: str) -> None:
    provider(backend)
    with live(label, result_memory_limit=128 << 10) as conn:
        db: Any = conn
        for streaming in (False, True):
            with db.cursor(kind(backend, streaming)) as iterator:
                with pytest.raises(InterfaceError) as empty:
                    next(iterator)
                assert empty.value.error_info.stage == "cursor.__next__"
                iterator.execute("SELECT 42")
                assert rows(next(iterator), backend) == [(42,)]
                with pytest.raises(StopIteration):
                    next(iterator)
            with pytest.raises(InterfaceError) as closed:
                next(iterator)
            assert closed.value.error_info.stage == "cursor.__next__"
        cur = db.cursor(kind(backend, True))
        cur.execute("SELECT CAST(REPEAT('b',262144) AS BINARY)")
        check_retired(conn, cur)

    # A tiny row fits on the wire, but its columnar allocation cannot fit.
    with live(label, result_memory_limit=6000) as conn:
        db = conn
        cur = db.cursor(kind(backend, True))
        cur.execute("SELECT 1 AS x")
        assert cur.description and cur.columns[0]
        check_retired(conn, cur)


def check_retired(conn: Any, cur: Any) -> None:
    for fetch in (cur.fetchone, cur.fetchone, cur.fetchmany, cur.fetchall, lambda: next(cur)):
        with pytest.raises(OperationalError) as hard:
            fetch()
        assert hard.value.code == SQLAeroErrorCode.RESOURCE_LIMIT == 65538
        assert conn.closed
    assert hard.value.error_info.stage == "cursor.__next__"


def invalid_operations(db: Any, missing: bool) -> None:
    db.decode_json = not missing
    cur = db.cursor(sqlaero.ArrowCursor, prepared=True)
    for action in (lambda: db.transaction(sqlaero.ArrowCursor).__enter__(),
                   lambda: cur.execute("SELECT 1"),
                   lambda: cur.executemany("SELECT %s", [(1,), (2,)]),
                   lambda: cur.callproc("never_sent")):
        if missing:
            with pytest.raises(ModuleNotFoundError) as absent:
                action()
            assert absent.value.name == "pyarrow"
        else:
            with pytest.raises(NotSupportedError) as unsupported:
                action()
            assert unsupported.value.code == SQLAeroErrorCode.OUTPUT_UNSUPPORTED
            assert "decode_json=False" in str(unsupported.value)


@requires_mysql
@pytest.mark.parametrize("label", ["84", "97"])
@pytest.mark.parametrize("missing", [False, True])
def test_questions(label: str, missing: bool, monkeypatch: pytest.MonkeyPatch) -> None:
    with live(label) as conn:
        before = questions(conn)
        if missing:
            monkeypatch.setitem(sys.modules, "pyarrow", None)
        invalid_operations(conn, missing)
        assert questions(conn) == before + 1


@pytest.mark.parametrize("missing", [False, True])
def test_deferred_close(missing: bool, monkeypatch: pytest.MonkeyPatch) -> None:
    checked = Event()
    finished = Event()

    def script(peer: socket) -> None:
        assert finished.wait(5)
        assert not select.select([peer], [], [], 0.1)[0], "preflight flushed deferred CLOSE"
        checked.set()
        assert wire._request(peer) == b"\x19" + wire._STATEMENT
        assert wire._request(peer) == b"\x0e"
        wire._send(peer, [wire._ok()])
        assert wire._request(peer) == b"\x01"

    if missing:
        monkeypatch.setitem(sys.modules, "pyarrow", None)
    with wire._deferred_statement_closes(script) as conn:
        try:
            invalid_operations(conn, missing)
        finally:
            finished.set()
        assert checked.wait(5)
        assert conn.ping()


def blob_peer(peer: socket) -> None:
    assert wire._request(peer) == b"\x03SELECT payload"
    wire._send(peer, wire._rows([column("payload", 252)], [(b"x" * 16384,)]))
    assert wire._request(peer) == b"\x01"


def test_traceback(monkeypatch: pytest.MonkeyPatch) -> None:
    pa = provider("Arrow")
    reader = pa.RecordBatchReader
    retained: list[ValueError] = []
    failing = True

    class RetainingReader:
        @staticmethod
        def from_stream(export: Any) -> Any:
            table = reader.from_stream(export).read_all()
            if failing:
                raise ValueError("retained table", len(table))
            return reader.from_batches(table.schema, table.to_batches())

    with wire._connection(blob_peer, limit=128 << 10) as conn:
        with conn.cursor(sqlaero.ArrowCursor) as cur:
            with monkeypatch.context() as patch:
                patch.setattr(pa, "RecordBatchReader", RetainingReader)
                cur.execute("SELECT payload")
            # The traceback owns a real table. Retain each exception until
            # admission fails, then prove the same capacity returns after GC.
            counts: list[int] = []
            for _ in range(3):
                for _ in range(9):
                    try:
                        cur.fetchall()
                    except ValueError as error:
                        assert error.args == ("retained table", 1)
                        retained.append(error)
                    except OperationalError as error:
                        assert error.code == SQLAeroErrorCode.RESOURCE_LIMIT
                        break
                else:
                    pytest.fail("retained Arrow buffers escaped accounting")
                assert retained and not conn.closed
                counts.append(len(retained))
                retained.clear()
                gc.collect()
            assert len(set(counts)) == 1
            failing = False
            assert rows(cur.fetchone(), "Arrow") == [(b"x" * 16384,)]
            assert cur.fetchone() is None


def test_interrupted_bridge(monkeypatch: pytest.MonkeyPatch) -> None:
    pa = provider("Arrow")
    reader = pa.RecordBatchReader
    interruption = KeyboardInterrupt("during Arrow handover")
    calls = 0

    def interrupt(number: int, frame: FrameType | None) -> None:
        alarm.cancel()
        raise interruption

    class InterruptingReader:
        @staticmethod
        def from_stream(export: Any) -> Any:
            nonlocal calls
            calls += 1
            consumer = reader.from_stream(export)
            if calls == 1:
                first = consumer.read_next_batch()
                assert len(first) == 1
                with ThreadPoolExecutor(max_workers=1) as pool:
                    with pytest.raises(InterfaceBusyError):
                        pool.submit(cur.fetchone).result(timeout=5)
                alarm.start(0.01)
                deadline = monotonic() + 5
                while monotonic() < deadline:
                    sleep(0.005)
                pytest.fail("no signal during bridge call")
            return consumer

    alarm = NativeAlarm(interrupt)
    try:
        with wire._connection(blob_peer, limit=256 << 10) as conn:
            with conn.cursor(sqlaero.ArrowCursor) as cur:
                with monkeypatch.context() as patch:
                    patch.setattr(pa, "RecordBatchReader", InterruptingReader)
                    cur.execute("SELECT payload")
                with pytest.raises(KeyboardInterrupt) as caught:
                    cur.fetchone()
                assert caught.value is interruption
                delivered = cur.fetchone()
                assert calls == 2 and cur.fetchone() is None
        with ThreadPoolExecutor(max_workers=1) as pool:
            assert pool.submit(rows, delivered, "Arrow").result(timeout=5) == [(b"x" * 16384,)]
    finally:
        alarm.close()


def test_unconsumed_capsule(monkeypatch: pytest.MonkeyPatch) -> None:
    pa = provider("Arrow")
    reader = pa.RecordBatchReader
    attempts = 0

    class AbandoningReader:
        @staticmethod
        def from_stream(export: Any) -> Any:
            nonlocal attempts
            attempts += 1
            if attempts <= 10:
                capsule = export.__arrow_c_stream__()
                with pytest.raises(InterfaceError) as consumed:
                    export.__arrow_c_stream__()
                assert consumed.value.code == SQLAeroErrorCode.SESSION_STATE
                del capsule
                raise MemoryError("consumer declined stream")
            return reader.from_stream(export)

    with wire._connection(blob_peer, limit=128 << 10) as conn:
        with conn.cursor(sqlaero.ArrowCursor) as cur:
            with monkeypatch.context() as patch:
                patch.setattr(pa, "RecordBatchReader", AbandoningReader)
                cur.execute("SELECT payload")
            for _ in range(10):
                with pytest.raises(MemoryError, match="consumer declined stream"):
                    cur.fetchone()
                gc.collect()
            assert rows(cur.fetchone(), "Arrow") == [(b"x" * 16384,)]
            assert attempts == 11 and cur.fetchone() is None


@pytest.mark.parametrize("backend", BACKENDS)
def test_zero_does_not_read(backend: str) -> None:
    provider(backend)
    release = Event()

    def script(peer: socket) -> None:
        assert wire._request(peer) == b"\x03SELECT n"
        packets = wire._rows([column("n")], [(b"1",)])
        wire._send(peer, packets[:2])
        assert release.wait(5), "fetchmany(0) waited for row data"
        wire._send(peer, packets[2:], first=3)
        assert wire._request(peer) == b"\x01"

    with wire._connection(script, limit=128 << 10) as conn:
        with conn.cursor(kind(backend, True)) as cur:
            cur.execute("SELECT n")
            try:
                assert rows(cur.fetchmany(0), backend) == []
            finally:
                release.set()
            assert rows(cur.fetchone(), backend) == [(1,)]
            assert cur.fetchone() is None


def check_latin1_tail(*, extra: int, retire: bool = False) -> None:
    limit = 4_200_000 if retire else 2380 << 10
    second = 1 if retire else 200 << 10
    large = 1_500_000 if retire else 768 << 10

    def script(peer: socket) -> None:
        assert wire._request(peer) == b"\x03SELECT x"
        values = [(b"a",), (b"b" * second,), (b"\xe9" * large,)]
        if extra:
            values.append((b"c" * extra,))
        wire._send(peer, wire._rows([column("x", 252, collation_id=8)], values))
        if retire:
            try:
                assert peer.recv(1) == b""
            except ConnectionResetError:
                pass
        else:
            assert wire._request(peer) == b"\x0e"
            wire._send(peer, [wire._ok()])
            assert wire._request(peer) == b"\x01"

    with wire._connection(script, limit=limit) as conn:
        with conn.cursor(sqlaero.SSArrowCursor) as cur:
            cur.execute("SELECT x")
            with pytest.raises(OperationalError) as pause:
                cur.fetchmany(3)
            assert pause.value.code == SQLAeroErrorCode.RESOURCE_LIMIT and not conn.closed
            assert rows(cur.fetchone(), "Arrow") == [("a",)]
            assert rows(cur.fetchone(), "Arrow") == [("b" * second,)]
            if retire:
                check_retired(conn, cur)
                return
            if extra:
                with pytest.raises(OperationalError) as pressure:
                    cur.fetchall()
                assert pressure.value.code == SQLAeroErrorCode.RESOURCE_LIMIT and not conn.closed
            assert rows(cur.fetchone(), "Arrow") == [("é" * large,)]
            if extra:
                assert rows(cur.fetchone(), "Arrow") == [("c" * extra,)]
            assert cur.fetchone() is None and conn.ping()


def check_polars_handover(label: str, pl: Any) -> None:
    target = pl.DataFrame.shape.fget.__code__

    def interrupt(frame: FrameType, event: str, arg: Any) -> None:
        if event == "call" and frame.f_code is target:
            raise ValueError("retained Polars frame")

    with live(label, decode_set=True, result_memory_limit=6 << 20) as conn:
        sql = set_table(conn)
        with conn.cursor(sqlaero.PolarsCursor) as cur:
            cur.execute(sql)
            saved: list[ValueError] = []
            previous = sys.gettrace()
            for _ in range(10):
                try:
                    sys.settrace(interrupt)
                    cur.fetchall()
                except ValueError as error:
                    assert error.args == ("retained Polars frame",)
                    saved.append(error)
                except OperationalError as error:
                    assert error.code == SQLAeroErrorCode.RESOURCE_LIMIT
                    break
                finally:
                    sys.settrace(previous)
            else:
                pytest.fail("retained Polars views escaped accounting")
            assert saved and not conn.closed
            saved.clear()
            gc.collect()
            assert rows(cur.fetchall(), "Polars") == [(i, MEMBERS) for i in range(1, 901)]
            registry = getattr(weakref.finalize, "_registry")
            before = set(registry)
            cur.scroll(0, mode="absolute")
            frames = [cur.fetchmany(9) for _ in range(100)]
            assert all(frame.shape == (9, 2) for frame in frames)
            assert set(registry) <= before


@pytest.mark.parametrize("operation", ["transaction", "execute", "executemany", "callproc"])
def test_slow_import_preserves_deferred_close(operation: str, monkeypatch: pytest.MonkeyPatch) -> None:
    finished = Event()
    checked = Event()

    def script(peer: socket) -> None:
        assert finished.wait(10)
        assert not select.select([peer], [], [], 0.1)[0], "preflight sent a command"
        checked.set()
        assert wire._request(peer) == b"\x19" + wire._STATEMENT
        assert wire._request(peer) == b"\x03START TRANSACTION"
        wire._send(peer, [wire._ok(wire._IN_TRANSACTION)])
        assert wire._request(peer) == b"\x03COMMIT AND NO CHAIN NO RELEASE"
        wire._send(peer, [wire._ok()])
        assert wire._request(peer) == b"\x01"

    class SlowArrow(Loader):
        called = False

        def find_spec(self, fullname: str, path: Any, target: Any = None) -> Any:
            if fullname == "pyarrow":
                return spec_from_loader(fullname, self)

        def exec_module(self, module: Any) -> None:
            self.called = True
            sleep(0.6)
            # No batch is consumed. Supply only the preflight API, even on Win-ARM64.
            module.__version__ = "16.0.0"
            module.Table = type("Table", (), {})
            module.RecordBatchReader = type("Reader", (), {"from_stream": staticmethod(int)})

    with wire._deferred_statement_closes(script) as conn:
        cur = conn.cursor(sqlaero.ArrowCursor)
        tx = conn.transaction(sqlaero.ArrowCursor)
        action = {
            "transaction": tx.__enter__,
            "execute": lambda: cur.execute("SELECT 1"),
            "executemany": lambda: cur.executemany("SELECT %s", [(1,), (2,)]),
            "callproc": lambda: cur.callproc("never_sent"),
        }[operation]
        hook = SlowArrow()
        try:
            with monkeypatch.context() as patch:
                # Record an absent entry too, so undo removes the synthetic import.
                patch.setitem(sys.modules, "pyarrow", None)
                del sys.modules["pyarrow"]
                patch.setattr(sys, "meta_path", [hook, *sys.meta_path])
                conn.operation_timeout = 0.25
                with pytest.raises(OperationalTimeoutError) as timeout:
                    action()
                assert hook.called and timeout.value.code == 65544
                assert not conn.closed
                conn.operation_timeout = 3
                finished.set()
                assert checked.wait(5)
                with tx as retry:
                    assert type(retry) is sqlaero.ArrowCursor
        finally:
            finished.set()
