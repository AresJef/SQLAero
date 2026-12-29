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
from types import FrameType, ModuleType
from typing import Any
import weakref

import pytest

import sqlaero
from sqlaero.errors import (
    DataError, InterfaceBusyError, InterfaceError, NotSupportedError, OperationalError,
    OperationalTimeoutError, SQLAeroErrorCode,
)
from tests._native_signal import NativeAlarm, native_call_offsets
from tests._support import commands, loopback, wire
from tests._support.mysql_env import live, requires_mysql
from tests._support.providers import questions, BACKENDS, kind, provider, columnar_rows as rows
from tests._support.wire import column

pytestmark = pytest.mark.optional_provider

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
    module = provider(backend)
    if backend == "Arrow" and not prepared:
        for reject_json in (True, False):
            check_transaction_preflight_retry(label, module, reject_json=reject_json)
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


def check_transaction_preflight_retry(label: str, pa: Any, *, reject_json: bool) -> None:
    with live(label, decode_json=reject_json) as conn:
        tx = conn.transaction(sqlaero.ArrowCursor)
        before = questions(conn)
        with pytest.MonkeyPatch.context() as patch:
            if not reject_json:
                patch.setattr(pa, "__version__", "17.0.0")
            with pytest.raises(NotSupportedError) as rejected:
                tx.__enter__()
            assert rejected.value.code == 65556
            assert rejected.value.error_info.stage == "transaction.enter"
            assert ("decode_json=False" if reject_json else "pyarrow >= 18.0.0") in str(rejected.value)
        assert not conn.closed and questions(conn) == before + 1
        conn.decode_json = False
        with tx as retry:
            assert type(retry) is sqlaero.ArrowCursor


@pytest.mark.parametrize("missing", [False, True])
def test_deferred_close(missing: bool, monkeypatch: pytest.MonkeyPatch) -> None:
    checked = Event()
    finished = Event()

    def script(peer: socket) -> None:
        assert finished.wait(5)
        assert not select.select([peer], [], [], 0.1)[0], "preflight flushed deferred CLOSE"
        checked.set()
        assert wire.request(peer) == b"\x19" + wire.STATEMENT
        assert wire.request(peer) == b"\x0e"
        wire.send(peer, [wire.ok()])
        assert wire.request(peer) == b"\x01"

    if missing:
        monkeypatch.setitem(sys.modules, "pyarrow", None)
    with commands.deferred_statement_closes(script) as conn:
        try:
            invalid_operations(conn, missing)
        finally:
            finished.set()
        assert checked.wait(5)
        assert conn.ping()


def blob_peer(peer: socket) -> None:
    assert wire.request(peer) == b"\x03SELECT payload"
    wire.send(peer, wire.rows([column("payload", 252)], [(b"x" * 16384,)]))
    assert wire.request(peer) == b"\x01"


def test_traceback(monkeypatch: pytest.MonkeyPatch) -> None:
    pa = provider("Arrow")
    check_stream_traceback_after_scroll(pa, monkeypatch)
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

    with loopback.connection(blob_peer, limit=128 << 10) as conn:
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


def check_stream_traceback_after_scroll(pa: Any, monkeypatch: pytest.MonkeyPatch) -> None:
    reader = pa.RecordBatchReader

    class RetainingReader:
        @staticmethod
        def from_stream(export: Any) -> Any:
            table = reader.from_stream(export).read_all()
            if table[0].to_pylist() == [b"B" * 12_000]:
                raise ValueError("keep B charged")
            return reader.from_batches(table.schema, table.to_batches())

    def script(peer: socket) -> None:
        assert wire.request(peer) == b"\x03SELECT x"
        values = [(b"A",), (b"B" * 12_000,), (b"C" * 15_000,)]
        wire.send(peer, wire.rows([column("x", 252)], values))
        assert wire.request(peer) == b"\x03SELECT 1"
        wire.send(peer, wire.rows([column("n")], [(b"1",)]))
        assert wire.request(peer) == b"\x01"

    with loopback.connection(script, limit=42_000) as conn:
        with conn.cursor(sqlaero.SSArrowCursor) as cur:
            with monkeypatch.context() as patch:
                patch.setattr(pa, "RecordBatchReader", RetainingReader)
                cur.execute("SELECT x")
            assert rows(cur.fetchone(), "Arrow") == [(b"A",)]
            with pytest.raises(ValueError, match="keep B charged") as retained:
                cur.fetchone()
            cur.scroll(1)
            with pytest.raises(OperationalError) as pause:
                cur.fetchone()
            assert pause.value.code == 65538 and not conn.closed
            assert any("while receiving streaming request" in note for note in pause.value.__notes__)
            del retained
            gc.collect()
            assert rows(cur.fetchone(), "Arrow") == [(b"C" * 15_000,)]
            assert cur.fetchone() is None
            cur.execute("SELECT 1")
            assert rows(cur.fetchall(), "Arrow") == [(1,)]


def expect_disconnect(peer: socket) -> None:
    try:
        assert peer.recv(1) == b""
    except ConnectionResetError:
        pass


def test_empty_queue_receive_limit() -> None:
    def script(peer: socket) -> None:
        assert wire.request(peer) == b"\x03SELECT x"
        wire.send(peer, wire.rows([column("x", 252)], [(b"A",), (b"B" * 15_000,)]))
        expect_disconnect(peer)

    # The 15,003-byte packet fits, but its RowBatch copy cannot coexist with it.
    with loopback.connection(script, limit=24_000) as conn:
        cur = conn.cursor(sqlaero.SSCursor)
        cur.execute("SELECT x")
        assert cur.fetchone() == (b"A",) and not conn.closed
        with pytest.raises(OperationalError) as first:
            cur.fetchone()
        assert first.value.code == 65538 and conn.closed is True
        notes = tuple(first.value.__notes__)
        assert any("minimum current row" in note for note in notes)
        for action in (cur.fetchone, cur.fetchmany, cur.fetchall, cur.nextset):
            with pytest.raises(OperationalError) as repeated:
                action()
            assert repeated.value.code == 65538 and repeated.value.message == first.value.message
            assert tuple(repeated.value.__notes__) == notes


def check_unfinished_local_fetch_timeout(pa: Any, monkeypatch: pytest.MonkeyPatch) -> None:
    reader = pa.RecordBatchReader
    calls = 0

    class SlowReader:
        @staticmethod
        def from_stream(export: Any) -> Any:
            nonlocal calls
            calls += 1
            if calls == 1:
                raise ValueError("retain two rows")
            consumer = reader.from_stream(export)
            sleep(0.75)
            return consumer

    def script(peer: socket) -> None:
        assert wire.request(peer) == b"\x03SELECT x"
        wire.send(peer, wire.rows([column("x", 252)], [(b"A",), (b"B",), (b"C",)]))
        expect_disconnect(peer)

    with loopback.connection(script, limit=1_000_000) as conn:
        conn.operation_timeout = 0.5
        cur = conn.cursor(sqlaero.SSArrowCursor)
        with monkeypatch.context() as patch:
            patch.setattr(pa, "RecordBatchReader", SlowReader)
            cur.execute("SELECT x")
        with pytest.raises(ValueError, match="retain two rows"):
            cur.fetchmany(2)
        assert not conn.closed
        # Both rows are cached. Only the local Arrow conversion consumes the budget.
        with pytest.raises(OperationalTimeoutError) as first:
            cur.fetchmany(2)
        assert calls == 2 and first.value.code == 65544 and conn.closed
        assert first.value.error_info.stage == "cursor.fetchmany"
        notes = tuple(getattr(first.value, "__notes__", ()))
        for name in ("fetchone", "fetchmany", "fetchall", "__next__", "nextset", "scroll"):
            with pytest.raises(OperationalTimeoutError) as repeated:
                if name == "scroll":
                    cur.scroll(1)
                else:
                    getattr(cur, name)()
            assert repeated.value.code == 65544 and repeated.value.message == first.value.message
            assert repeated.value.error_info.stage == f"cursor.{name}"
            assert tuple(getattr(repeated.value, "__notes__", ())) == notes
        assert calls == 2


def test_interrupted_bridge(monkeypatch: pytest.MonkeyPatch) -> None:
    pa = provider("Arrow")
    check_unfinished_local_fetch_timeout(pa, monkeypatch)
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
    delivered: Any = None
    try:
        with loopback.connection(blob_peer, limit=256 << 10) as conn:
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

    with loopback.connection(blob_peer, limit=128 << 10) as conn:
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
        assert wire.request(peer) == b"\x03SELECT n"
        packets = wire.rows([column("n")], [(b"1",)])
        wire.send(peer, packets[:2])
        assert release.wait(5), "fetchmany(0) waited for row data"
        wire.send(peer, packets[2:], first=3)
        assert wire.request(peer) == b"\x01"

    with loopback.connection(script, limit=128 << 10) as conn:
        db: Any = conn
        with db.cursor(kind(backend, True)) as cur:
            cur.execute("SELECT n")
            try:
                assert rows(cur.fetchmany(0), backend) == []
            finally:
                release.set()
            assert rows(cur.fetchone(), backend) == [(1,)]
            assert cur.fetchone() is None


WINDOW = 256 << 10
EMPTY_ROWS = 17_000


def send_segmented_rows(peer: socket, large: int, extra: int) -> None:
    # The empty prefix and Latin-1 tail share a reader quantum. The next
    # framed row spans four quanta and cannot grow the same raw batch.
    values = [(b"a",)] + [(b"",)] * EMPTY_ROWS + [(b"\xe9" * large,), (b"c" * extra,)]
    wire.send(peer, wire.rows([column("x", 252, collation_id=8)], values))


@pytest.mark.parametrize("extra", [0, 100_000, 1, 4 * WINDOW - 4])
def test_latin1_tail(extra: int) -> None:
    provider("Arrow")
    retire = extra == 1
    segmented = extra == 4 * WINDOW - 4
    limit = 4_200_000 if retire else 2380 << 10
    second = 1 if retire else 200 << 10
    large = 1_500_000 if retire else 768 << 10
    if segmented:
        limit, large = 10 * WINDOW + WINDOW // 4, 224 << 10

    def script(peer: socket) -> None:
        assert wire.request(peer) == b"\x03SELECT x"
        if segmented:
            send_segmented_rows(peer, large, extra)
        else:
            values = [(b"a",), (b"b" * second,), (b"\xe9" * large,)]
            if extra:
                values.append((b"c" * extra,))
            wire.send(peer, wire.rows([column("x", 252, collation_id=8)], values))
        if retire:
            expect_disconnect(peer)
        else:
            assert wire.request(peer) == b"\x0e"
            wire.send(peer, [wire.ok()])
            assert wire.request(peer) == b"\x03SELECT 1"
            wire.send(peer, wire.rows([column("n")], [(b"1",)]))
            assert wire.request(peer) == b"\x01"

    with loopback.connection(script, limit=limit) as conn:
        if segmented:
            conn.operation_timeout = 30
            conn.read_timeout = 30
        with conn.cursor(sqlaero.SSArrowCursor) as cur:
            cur.execute("SELECT x")
            with pytest.raises(OperationalError) as pause:
                cur.fetchmany(EMPTY_ROWS + 3 if segmented else 3)
            assert pause.value.code == SQLAeroErrorCode.RESOURCE_LIMIT and not conn.closed
            if segmented:
                # Consume only the prefix. Reading the tail directly can leave
                # its batch's deferred pause pending against an empty queue.
                cur.scroll(EMPTY_ROWS + 1)
            else:
                assert rows(cur.fetchone(), "Arrow") == [("a",)]
                assert rows(cur.fetchone(), "Arrow") == [("b" * second,)]
            if retire:
                check_retired(conn, cur)
                return
            if extra and not segmented:
                with pytest.raises(OperationalError) as pressure:
                    cur.fetchall()
                assert pressure.value.code == SQLAeroErrorCode.RESOURCE_LIMIT and not conn.closed
            assert rows(cur.fetchone(), "Arrow") == [("é" * large,)]
            if extra:
                try:
                    following = cur.fetchone()
                except OperationalError as deferred:
                    assert segmented and deferred.code == 65538 and not conn.closed
                    following = cur.fetchone()
                assert rows(following, "Arrow") == [("c" * extra,)]
            assert cur.fetchone() is None and conn.ping()
            cur.execute("SELECT 1")
            assert rows(cur.fetchall(), "Arrow") == [(1,)]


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
            cur.scroll(0, mode="absolute")
            frames = [cur.fetchmany(9) for _ in range(100)]
            assert all(frame.shape == (9, 2) for frame in frames)
            references = [weakref.ref(frame) for frame in frames]
            frames.clear()
            gc.collect()
            assert all(reference() is None for reference in references)
            cur.scroll(0, mode="absolute")
            assert rows(cur.fetchall(), "Polars") == [(i, MEMBERS) for i in range(1, 901)]


@pytest.mark.parametrize("operation", ["transaction", "execute", "executemany", "callproc"])
def test_slow_import_preserves_deferred_close(operation: str, monkeypatch: pytest.MonkeyPatch) -> None:
    finished = Event()
    checked = Event()

    def script(peer: socket) -> None:
        assert finished.wait(10)
        assert not select.select([peer], [], [], 0.1)[0], "preflight sent a command"
        checked.set()
        assert wire.request(peer) == b"\x19" + wire.STATEMENT
        assert wire.request(peer) == b"\x03START TRANSACTION"
        wire.send(peer, [wire.ok(wire.IN_TRANSACTION)])
        assert wire.request(peer) == b"\x03COMMIT AND NO CHAIN NO RELEASE"
        wire.send(peer, [wire.ok()])
        assert wire.request(peer) == b"\x01"

    class SlowArrow(Loader):
        called = False

        def find_spec(self, fullname: str, path: Any, target: Any = None) -> Any:
            if fullname == "pyarrow":
                return spec_from_loader(fullname, self)

        def exec_module(self, module: Any) -> None:
            self.called = True
            sleep(0.6)
            # No batch is consumed. Supply only the preflight API, even on Win-ARM64.
            module.__version__ = "18.0.0"
            module.Table = type("Table", (), {})
            module.RecordBatchReader = type("Reader", (), {"from_stream": staticmethod(int)})

    with commands.deferred_statement_closes(script) as conn:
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
                if operation == "transaction":
                    assert timeout.value.error_info.stage == "transaction.enter"
                assert not conn.closed
                conn.operation_timeout = 3
                finished.set()
                assert checked.wait(5)
                with tx as retry:
                    assert type(retry) is sqlaero.ArrowCursor
        finally:
            finished.set()


def test_unfinished_vector_stops_at_expired_first_callback(monkeypatch: pytest.MonkeyPatch) -> None:
    np = pytest.importorskip("numpy")
    original = np.frombuffer
    seen: list[bytes] = []
    first = b"\0\0\0\x80"

    def slow(raw: bytes, dtype: Any) -> Any:
        seen.append(raw)
        if len(seen) == 1:
            raise ValueError("retain the first two rows")
        sleep(0.5)
        return original(raw, dtype)

    def script(peer: socket) -> None:
        assert wire.request(peer) == b"\x03SELECT v"
        wire.send(peer, wire.rows(
            [column("v", 242), column("n", 3)],
            [(first, b"bad"), (bytes(4), b"1"), (b"", b"2")],
        ))
        expect_disconnect(peer)

    with loopback.connection(script, limit=1_000_000) as conn:
        conn.operation_timeout = 0.25
        cur = conn.cursor(sqlaero.SSCursor)
        cur.decode_vector = True
        with monkeypatch.context() as patch:
            patch.setattr(np, "frombuffer", slow)
            cur.execute("SELECT v")
        with pytest.raises(ValueError, match="retain"):
            cur.fetchmany(2)
        assert cur.row_count is None and not conn.closed
        with pytest.raises(OperationalTimeoutError) as caught:
            cur.fetchmany(2)
        assert caught.value.code == 65544 and conn.closed
        assert any("row 0" in note and "column 0" in note for note in caught.value.__notes__)
        with pytest.raises(OperationalTimeoutError):
            cur.fetchone()
        assert seen == [first, first]


@pytest.mark.parametrize("target", ["children", "row", "column"])
def test_geometry_scan_interruption(target: str, monkeypatch: pytest.MonkeyPatch) -> None:
    if target == "column":
        try:
            import_module("pyarrow")
        except ModuleNotFoundError as err:
            if err.name != "pyarrow":
                raise

            class Reader:
                @staticmethod
                def from_stream(export: Any) -> None:
                    pytest.fail("unexpected bridge export")

            # Both scans must fail in the builder before Arrow export.
            module: Any = ModuleType("pyarrow")
            module.__version__ = "18.0.0"
            module.Table = tuple
            module.RecordBatchReader = Reader
            monkeypatch.setitem(sys.modules, "pyarrow", module)

    # Keep the scan long enough for the external sender while fitting the
    # entire row in one MySQL packet (three-byte payload length).
    rings = 4_000_000
    polygon = b"\x01\x03\0\0\0" + rings.to_bytes(4, "little") + bytes(4 * rings)
    original = KeyboardInterrupt(target)
    deliveries = 0

    def interrupt(number: int, frame: FrameType | None) -> None:
        nonlocal deliveries
        deliveries += 1
        if frame is not None and frame.f_code is scan.__code__ and frame.f_lasti in offsets:
            alarm.cancel()
            raise original

    def scan() -> Any:
        if target == "children":
            return getattr(parent, "geometries")
        return cur.fetchone()

    def script(peer: socket) -> None:
        assert wire.request(peer) == b"\x03SELECT g"
        wire.send(peer, wire.rows([column("g", 255)], [(bytes(4) + polygon + b"x",)]))
        assert wire.request(peer) == b"\x01"

    def fresh_parent() -> sqlaero.Geometry:
        return sqlaero.Geometry.from_wkb(b"\x01\x07\0\0\0\x01\0\0\0" + polygon)

    def check() -> None:
        nonlocal parent
        try:
            alarm.start(0.0001, 0.0001, wait_ready=True)
            deadline = monotonic() + 5
            while deliveries == 0 and monotonic() < deadline:
                sleep(0.001)
            assert deliveries > 0, "no real OS signal reached the prepared handler"

            with pytest.raises(KeyboardInterrupt) as caught:
                scan()
                if target == "children":
                    # A completed scan caches its children. Each attempt must start cold.
                    for _ in range(2):
                        parent = fresh_parent()
                        scan()
            assert caught.value is original
        finally:
            alarm.close()

    offsets = native_call_offsets(scan.__code__)
    if target == "children":
        parent = fresh_parent()
        alarm = NativeAlarm(interrupt)
        check()
        assert not gc.get_referents(parent)
        children = parent.geometries
        assert children is parent.geometries and len(children) == 1 and children[0].is_empty
        assert children[0].wkb == polygon
    else:
        with loopback.connection(script, limit=96 << 20) as conn:
            cur = conn.cursor(sqlaero.ArrowCursor if target == "column" else sqlaero.Cursor)
            cur.decode_geometry = True
            cur.execute("SELECT g")
            alarm = NativeAlarm(interrupt)
            check()
            with pytest.raises(DataError) as malformed:
                cur.fetchone()
            assert malformed.value.code == SQLAeroErrorCode.DECODE_CONTENT
