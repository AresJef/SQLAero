"""Offline protocol boundaries for stream navigation and transaction cleanup."""

import _thread
from collections.abc import Callable, Generator
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from datetime import datetime, timedelta, tzinfo
from functools import partial
import gc
import mmap
import operator
from pathlib import Path
import select
import signal
import socket
import struct
import subprocess
import sys
from tempfile import NamedTemporaryFile
from threading import Event, Lock
from time import perf_counter, sleep
from types import FrameType
from typing import Literal, cast
import weakref

import pytest
from sqlaero import Connection, CustomEscape, SSL, connect
from sqlaero.errors import (
    InterfaceBusyError, InterfaceError, OperationalError, OperationalTimeoutError,
    SQLAeroError, SQLAeroErrorCode,
)

from _native_signal import NativeAlarm, private_console_options
from test_buffered_reader import column, packets


_AUTOCOMMIT = 2
_IN_TRANSACTION = 3
_MORE = 8
_STATEMENT = (17).to_bytes(4, 'little')


def _send(peer: socket.socket, payloads: list[bytes], *, first: int = 1) -> None:
    peer.sendall(b''.join(
        len(payload).to_bytes(3, 'little') + bytes([sequence % 256]) + payload
        for sequence, payload in enumerate(payloads, first)
    ))


def _read(peer: socket.socket, size: int) -> bytes:
    data = bytearray()
    while len(data) < size:
        part = peer.recv(size - len(data))
        if not part:
            raise EOFError('scripted peer ended before the expected packet')
        data.extend(part)
    return bytes(data)


def _request(peer: socket.socket, *, seq: int = 0) -> bytes:
    header = _read(peer, 4)
    assert header[3] == seq
    return _read(peer, int.from_bytes(header[:3], 'little'))


def _ok(status: int = _AUTOCOMMIT) -> bytes:
    return b'\x00\x00\x00' + status.to_bytes(2, 'little') + b'\x00\x00\x00'


def _rows(
    columns: list[bytes], rows: list[tuple[bytes | None, ...]], *, status: int = _AUTOCOMMIT,
) -> list[bytes]:
    result = packets(columns, rows)
    result[-1] = b'\xfe' + _ok(status)[1:]
    return result


def _initialize(
    peer: socket.socket, multi: bool, *, expect_no_settings: bool = False,
) -> None:
    # Protocol 4.1, secure connection, plugin auth, session tracking, and
    # deprecated EOF. Requests are asserted before any scripted response.
    capabilities = 0x019EA200
    if multi:
        capabilities |= 0x00010000
    greeting = (
        b'\x0a8.4.0\x00\x01\x00\x00\x00abcdefgh\x00'
        + (capabilities & 0xffff).to_bytes(2, 'little')
        + b'\xff\x02\x00'
        + (capabilities >> 16).to_bytes(2, 'little')
        + b'\x15' + bytes(10) + b'ijklmnopqrst\x00caching_sha2_password\x00'
    )
    _send(peer, [greeting], first=0)
    _request(peer, seq=1)
    _send(peer, [_ok()], first=2)
    assert _request(peer) == b'\x03SELECT @@SESSION.max_allowed_packet,DATABASE()'
    _send(peer, _rows([column('packet'), column('database')], [(b'1048576', None)]))
    if expect_no_settings:
        assert peer.recv(1) == b''
        return
    assert _request(peer).startswith(b'\x03SET SESSION ')
    _send(peer, [_ok()])
    assert _request(peer).startswith(b'\x03SELECT @@SESSION.autocommit,')
    values = (
        b'1', b'+00:00', b'', b'utf8mb4', b'utf8mb4', b'utf8mb4', b'utf8mb4_0900_ai_ci',
        b'30', b'60', b'28800', b'50', b'1048576', b'*', b'1', b'1',
    )
    _send(peer, _rows([column(f'f{i}', 253, 255) for i in range(len(values))], [values]))


@contextmanager
def _connection(
    script: Callable[[socket.socket], None], *, multi: bool = True, limit: int = 32 * 1024,
    send_limit: int = 64 * 1024 * 1024, statement_cache_size: int = 0,
) -> Generator[Connection]:
    # Fixed packet scripts expect one-shot handles unless they opt into reuse.
    with socket.socket() as listener, ThreadPoolExecutor(max_workers=1) as executor:
        listener.bind(('127.0.0.1', 0))
        listener.listen(1)
        listener.settimeout(5)

        def run() -> None:
            with listener.accept()[0] as peer:
                peer.settimeout(5)
                _initialize(peer, multi)
                script(peer)

        future = executor.submit(run)
        try:
            with connect(
                user='fixture', host='127.0.0.1', port=listener.getsockname()[1],
                ssl=SSL(mode='DISABLED'), multi_statements=multi, autocommit=True,
                operation_timeout=3, connect_timeout=3, result_memory_limit=limit, max_allowed_packet=send_limit,
                statement_cache_size=statement_cache_size,
            ) as connection:
                yield connection
        finally:
            future.result(timeout=6)


@contextmanager
def rollback_failure_peer(response: bytes | None) -> Generator[tuple[Connection, Event]]:
    rollback_received = Event()

    def script(peer: socket.socket) -> None:
        assert _request(peer) == b'\x03START TRANSACTION'
        _send(peer, [_ok(_IN_TRANSACTION)])
        assert _request(peer) == b'\x03ROLLBACK AND NO CHAIN NO RELEASE'
        rollback_received.set()
        if response is not None:
            _send(peer, [response])
        assert peer.recv(1) == b''

    with _connection(script) as connection:
        yield connection, rollback_received


@pytest.mark.parametrize('pause_first', [False, True])
def test_large_scroll_keeps_only_the_unread_suffix(pause_first: bool) -> None:
    def script(peer: socket.socket) -> None:
        assert _request(peer) == b'\x03SELECT payload'
        values: list[tuple[bytes | None, ...]] = [
            (f'{i:04}'.encode() + b'x' * 2048,) for i in range(256)
        ]
        _send(peer, _rows([column('payload', 253, 255)], values))
        assert _request(peer) == b'\x0e'
        _send(peer, [_ok()])
        assert _request(peer) == b'\x01'

    with _connection(script) as connection, connection.cursor(streaming=True) as cursor:
        assert cursor.execute('SELECT payload') is None
        if pause_first:
            with pytest.raises(OperationalError) as pause:
                cursor.fetchall()
            assert pause.value.code == SQLAeroErrorCode.RESOURCE_LIMIT
            assert not connection.closed
            cursor.scroll(1)
            assert cursor.fetchone() == ('0001' + 'x' * 2048,)
        else:
            assert cursor.fetchone() == ('0000' + 'x' * 2048,)
        cursor.scroll(250, mode='absolute')
        assert cursor.fetchone() == ('0250' + 'x' * 2048,)
        with pytest.raises(IndexError, match='actually skipped to position 256'):
            cursor.scroll(100)
        cursor.scroll(256, mode='absolute')
        assert cursor.fetchone() is None
        assert cursor.row_count == 256 and connection.ping()


def test_unfinished_scroll_rejects_a_single_oversized_row() -> None:
    def script(peer: socket.socket) -> None:
        assert _request(peer) == b'\x03SELECT payload'
        _send(peer, _rows([column('payload', 253, 255)], [(b'x' * 40_000,)]))

    with _connection(script) as connection, connection.cursor(streaming=True) as cursor:
        cursor.execute('SELECT payload')
        with pytest.raises(OperationalError) as caught:
            cursor.scroll(1)
        assert caught.value.code == SQLAeroErrorCode.RESOURCE_LIMIT
        assert connection.closed and not connection.ping()


@pytest.mark.parametrize('business_failure', [False, True], ids=['normal-exit', 'business-error'])
def test_transaction_drain_failure_describes_the_unattempted_control(business_failure: bool) -> None:
    def script(peer: socket.socket) -> None:
        assert _request(peer) == b'\x03START TRANSACTION'
        _send(peer, [_ok(_IN_TRANSACTION)])
        assert _request(peer) == b'\x03SELECT value'
        _send(peer, [b'\x01', column('value')])
        peer.shutdown(socket.SHUT_WR)
        assert peer.recv(1) == b''

    with _connection(script) as connection:
        context = connection.transaction(streaming=True)
        cursor = context.__enter__()
        cursor.execute('SELECT value')
        if business_failure:
            primary = RuntimeError('business failure')
            assert context.__exit__(RuntimeError, primary, None) is False
            attempted, other = 'ROLLBACK', 'COMMIT'
        else:
            with pytest.raises(OperationalError) as caught:
                context.__exit__(None, None, None)
            primary = caught.value
            attempted, other = 'COMMIT', 'ROLLBACK'
        notes = '\n'.join(primary.__notes__)
        assert f'{attempted} was not attempted' in notes
        assert f'{other} was not attempted' not in notes
        assert connection.closed and cursor.closed


def test_transaction_saved_exception_type_cycle_is_collected() -> None:
    def script(peer: socket.socket) -> None:
        assert _request(peer) == b'\x03START TRANSACTION'
        _send(peer, [_ok(_IN_TRANSACTION)])
        assert _request(peer) == b'\x03SELECT 7'
        _send(peer, _rows([column('value')], [(b'7',)], status=_IN_TRANSACTION))
        assert _request(peer) == b'\x01'

    with _connection(script) as connection:
        def cycle() -> weakref.ReferenceType[type[LookupError]]:
            context = connection.transaction()
            cursor = context.__enter__()

            class Sentinel(LookupError):
                owner = context

            def fail(_value: int) -> str:
                raise Sentinel('saved type owns its transaction')

            with pytest.raises(Sentinel):
                cursor.executemany('SELECT %s', [(7,), (CustomEscape(8, fail),)])
            assert cursor.fetchall() == ((7,),)
            with pytest.raises(Sentinel, match='saved type owns'):
                cursor.nextset()
            return weakref.ref(Sentinel)

        reference = cycle()
        gc.collect()
        assert reference() is None


@pytest.mark.parametrize('multi', [False, True])
@pytest.mark.parametrize('streaming', [False, True])
def test_output_save_failure_keeps_select_stage_and_actual_carrier(
    multi: bool, streaming: bool,
) -> None:
    def script(peer: socket.socket) -> None:
        initialize = _request(peer)
        assert initialize.startswith(b'\x03SET @')
        wrong_output = _rows([column('a'), column('b')], [(b'12', b'13')])
        if multi:
            assert b'CALL' in initialize and b'SELECT' in initialize
            wrong_output[-1] = b'\xfe' + _ok(_AUTOCOMMIT | _MORE)[1:]
            _send(peer, [_ok(_AUTOCOMMIT | _MORE), _ok(_AUTOCOMMIT | _MORE),
                         *wrong_output, _ok()])
        else:
            _send(peer, [_ok()])
            assert _request(peer).startswith(b'\x03CALL ')
            _send(peer, [_ok()])
            assert _request(peer).startswith(b'\x03SELECT @')
            _send(peer, wrong_output)
            assert _request(peer).startswith(b'\x03SET @')
            _send(peer, [_ok()])
        assert _request(peer) == b'\x0e'
        _send(peer, [_ok()])
        assert _request(peer) == b'\x01'

    with _connection(script, multi=multi) as connection, connection.cursor(streaming=streaming) as cursor:
        if streaming:
            cursor.callproc('output_once', (None,), parameter_modes=('OUT',))
            with pytest.raises(SQLAeroError, match='matching the declared original') as caught:
                cursor.nextset()
        else:
            with pytest.raises(SQLAeroError, match='matching the declared original') as caught:
                cursor.callproc('output_once', (None,), parameter_modes=('OUT',))
        notes = '\n'.join(caught.value.__notes__)
        assert 'while receiving private CALL output' in notes
        assert 'complete OUT carrier received=true, output committed=false' in notes
        assert 'private cleanup confirmed=true' in notes
        assert connection.ping()


def test_retirement_while_stream_owner_is_held() -> None:
    def script(peer: socket.socket) -> None:
        assert _request(peer) == b'\x03START TRANSACTION'
        _send(peer, [_ok(_IN_TRANSACTION)])
        assert _request(peer) == b'\x03SELECT value'
        _send(peer, [b'\x01', column('value')])
        assert peer.recv(1) == b''

    with _connection(script) as connection, ThreadPoolExecutor(max_workers=1) as executor:
        context = connection.transaction(streaming=True)
        cursor = context.__enter__()
        cursor.execute('SELECT value')

        class Index:
            def __index__(self) -> int:
                exit_scope = executor.submit(context.__exit__, None, None, None)
                with pytest.raises(InterfaceBusyError):
                    exit_scope.result(timeout=5)
                assert cursor.closed
                return 0

        with pytest.raises(InterfaceError, match='closed|retired'):
            cursor.scroll(Index())
        assert connection.closed


def test_retirement_during_binding_releases_uncached_statement_once() -> None:
    def script(peer: socket.socket) -> None:
        assert _request(peer) == b'\x03START TRANSACTION'
        _send(peer, [_ok(_IN_TRANSACTION)])
        assert _request(peer) == b'\x16DO ?'
        _send(peer, [b'\x00' + _STATEMENT + b'\x00\x00\x01\x00\x00\x00\x00', column('param')])
        assert _request(peer).startswith(b'\x17' + _STATEMENT)
        _send(peer, [_ok(_IN_TRANSACTION)])
        assert _request(peer) == b'\x19' + _STATEMENT
        assert _request(peer) == b'\x0e'
        _send(peer, [_ok(_IN_TRANSACTION)])
        assert _request(peer) == b'\x01'

    with _connection(script, statement_cache_size=0) as connection, ThreadPoolExecutor(max_workers=1) as executor:
        context = connection.transaction(prepared=True)
        cursor = context.__enter__()
        cursor.execute('DO %s', (7,))

        class Offset(tzinfo):
            def utcoffset(self, _value: datetime | None) -> timedelta:
                exit_scope = executor.submit(context.__exit__, None, None, None)
                with pytest.raises(InterfaceBusyError):
                    exit_scope.result(timeout=5)
                assert cursor.closed
                return timedelta()

        with pytest.raises(InterfaceError, match='closed|retired'):
            cursor.execute('DO %s', (datetime(2026, 1, 1, tzinfo=Offset()),))
        assert connection.ping()


@pytest.mark.parametrize('disconnect', [False, True])
def test_ping_reports_availability_and_preserves_protocol_errors(disconnect: bool) -> None:
    def script(peer: socket.socket) -> None:
        assert _request(peer) == b'\x0e'
        if not disconnect:
            _send(peer, [_ok()], first=2)

    with _connection(script) as connection:
        if disconnect:
            assert not connection.ping()
        else:
            with pytest.raises(OperationalError, match='sequence mismatch') as caught:
                connection.ping()
            assert caught.value.error_info.stage == 'connection.ping'
        assert connection.closed and not connection.ping()


@contextmanager
def _deferred_statement_closes(
    script: Callable[[socket.socket], None],
) -> Generator[Connection]:
    ready = Event()
    prepared = False

    def prepared_peer(peer: socket.socket) -> None:
        peer.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
        assert _request(peer) == b'\x16DO ?'
        _send(peer, [b'\x00' + _STATEMENT + b'\x00\x00\x01\x00\x00\x00\x00', column('param')])
        assert _request(peer).startswith(b'\x17' + _STATEMENT)
        _send(peer, [_ok()])
        # An abortive close can discard the last unread OK on Winsock.
        ready.wait()
        if prepared:
            script(peer)

    with _connection(prepared_peer, statement_cache_size=0) as connection:
        try:
            cursor = connection.cursor(prepared=True)
            cursor.execute('DO %s', (7,))
            del cursor
            assert not connection.closed
            prepared = True
        finally:
            ready.set()
        yield connection


def test_ping_retires_when_flushing_a_deferred_close_hits_a_disconnect() -> None:
    reset = Event()

    def script(peer: socket.socket) -> None:
        # Abortive close puts a TCP reset on the wire before ping can send.
        # Winsock uses two ushorts for linger, POSIX uses two ints.
        peer.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER,
                        struct.pack('HH' if sys.platform == 'win32' else 'ii', 1, 0))
        peer.close()
        reset.set()

    with _deferred_statement_closes(script) as connection:
        assert reset.wait(5)
        assert connection.ping() is False
        assert connection.closed
        assert connection.ping() is False


def test_ping_preserves_the_signal_exception_from_deferred_close_flush() -> None:
    original = KeyboardInterrupt('interrupted during deferred statement CLOSE')
    start = Lock()
    pending = Lock()
    start.acquire()
    pending.acquire()
    requests: list[bytes] = []

    def script(peer: socket.socket) -> None:
        assert start.acquire(timeout=5)
        try:
            signal.raise_signal(signal.SIGINT)
        finally:
            pending.release()
        while peer.recv(1, socket.MSG_PEEK):
            requests.append(_request(peer))

    def interrupt(_signum: int, _frame: FrameType | None) -> None:
        raise original

    previous = signal.signal(signal.SIGINT, interrupt)
    try:
        with _deferred_statement_closes(script) as connection:
            # Run all three builtins in one C iterator. Returning to Python
            # bytecode after waiting would dispatch SIGINT before ping enters
            # flush. Its first checkpoint runs after taking the deferred ID.
            calls = (start.release, partial(pending.acquire, timeout=5), connection.ping)
            with pytest.raises(KeyboardInterrupt) as caught:
                list(map(operator.call, calls))
            assert caught.value is original
            assert any('Releasing a prepared statement could not complete safely' in note
                       for note in original.__notes__)
            assert connection.closed is True
            assert connection.ping() is False
    finally:
        signal.signal(signal.SIGINT, previous)
    assert requests == []  # Neither COM_STMT_CLOSE nor COM_PING reached the peer.


def test_ping_preserves_the_signal_exception_after_deferred_close() -> None:
    original = KeyboardInterrupt('interrupted after deferred statement CLOSE')

    def script(peer: socket.socket) -> None:
        # Only one uncached statement can await the next command boundary.
        assert _request(peer) == b'\x19' + _STATEMENT
        assert _request(peer) == b'\x0e'
        signal.raise_signal(signal.SIGINT)
        assert peer.recv(1) == b''

    def interrupt(_signum: int, _frame: FrameType | None) -> None:
        raise original

    previous = signal.signal(signal.SIGINT, interrupt)
    try:
        with _deferred_statement_closes(script) as connection:
            with pytest.raises(KeyboardInterrupt) as caught:
                connection.ping()
            assert caught.value is original
            assert connection.closed
    finally:
        signal.signal(signal.SIGINT, previous)


def run_with_gil(probe: str) -> None:
    """Run the same publication assertions with a GIL on free-threaded builds."""
    setup = """
import sys
assert getattr(sys, '_is_gil_enabled', lambda: True)()
sys.path.insert(0, sys.argv[1])
"""
    subprocess.run(
        [sys.executable, '-X', 'gil=1', '-I', '-B', '-c', setup + probe, str(Path(__file__).parent)],
        check=True, timeout=20, **private_console_options(),
    )


@contextmanager
def _client_holds_gil(
    control: socket.socket, holding: mmap.mmap, *, call: bool = False,
) -> Generator[None]:
    control.sendall(b'HOLD')
    start = perf_counter()
    while not holding[0]:
        elapsed = perf_counter() - start
        assert elapsed < 5, 'client did not acquire the GIL'
        # CALL needs its last byte before the next 100 ms read checkpoint.
        # Spin briefly in this separate process, then yield on a slow handoff.
        if not call:
            sleep(0.001)
        elif elapsed >= 0.050:
            sleep(0)
    assert holding[0] == 1
    yield
    assert holding[0] == 1, 'GIL hold ended during response send'


def _send_while_held(
    peer: socket.socket, control: socket.socket, holding: mmap.mmap, response: bytes,
) -> None:
    with _client_holds_gil(control, holding):
        _send(peer, [response])


def publication_server(port: int, path: str, command: str) -> None:
    with socket.create_connection(('127.0.0.1', port), timeout=10) as control, socket.socket() as listener:
        listener.bind(('127.0.0.1', 0))
        listener.listen(1)
        listener.settimeout(5)
        control.sendall(listener.getsockname()[1].to_bytes(2, 'little'))
        with open(path, 'rb') as file, mmap.mmap(file.fileno(), 1, access=mmap.ACCESS_READ) as holding:
            with listener.accept()[0] as peer:
                peer.settimeout(5)
                peer.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
                _initialize(peer, True)
                if command in ('commit', 'rollback'):
                    _exit_peer(peer, control, holding, command == 'rollback')
                else:
                    _publication_peer(peer, control, holding, command)


@contextmanager
def publication_connection(
    command: str, *, interrupt: bool = False, limit: int = 32 * 1024,
) -> Generator[tuple[Connection, socket.socket]]:
    """Send the final response from a separate interpreter only after the holder owns the GIL."""
    # Hold past the operation deadline even if the prefix arrives immediately.
    hold_seconds = 1.9 if command == 'call' else 0.75
    wait_timeout = 10 if command == 'call' else 5
    setup = """
import sys
sys.path.insert(0, sys.argv[1])
from test_streaming_state_machine import publication_server
publication_server(int(sys.argv[2]), sys.argv[3], sys.argv[4])
"""
    with NamedTemporaryFile(delete_on_close=False) as file, socket.socket() as listener:
        file.write(b'\0')
        file.flush()
        listener.bind(('127.0.0.1', 0))
        listener.listen(1)
        listener.settimeout(10)
        args = [sys.executable, '-I', '-B', '-c', setup, str(Path(__file__).parent),
                str(listener.getsockname()[1]), file.name, command]
        with subprocess.Popen(args, **private_console_options()) as server:
            try:
                with listener.accept()[0] as control, mmap.mmap(file.fileno(), 1) as holding:
                    control.settimeout(10)
                    port = int.from_bytes(_read(control, 2), 'little')

                    def hold() -> None:
                        assert _read(control, 4) == b'HOLD'
                        # A socket acknowledgement could release the GIL. This byte store
                        # and the subsequent loop retain it across native receipt.
                        stop = perf_counter() + hold_seconds
                        holding[0] = 1
                        while perf_counter() < stop:
                            pass
                        holding[0] = 2
                        if interrupt:
                            _thread.interrupt_main()

                    with ThreadPoolExecutor(max_workers=1) as executor, connect(
                        user='fixture', host='127.0.0.1', port=port, ssl=SSL(mode='DISABLED'),
                        multi_statements=True, autocommit=True, operation_timeout=3, connect_timeout=3,
                        result_memory_limit=limit, max_allowed_packet=64 * 1024 * 1024, statement_cache_size=0,
                    ) as connection:
                        future = executor.submit(hold)
                        yield connection, control
                        future.result(timeout=wait_timeout)
                assert server.wait(timeout=wait_timeout) == 0
            finally:
                if server.poll() is None:
                    server.kill()


def _exit_peer(channel: socket.socket, control: socket.socket, holding: mmap.mmap, rollback: bool) -> None:
    statement = (17).to_bytes(4, 'little')

    def result(name: str, value: int, status: int) -> list[bytes]:
        row = b'\x00\x00' + value.to_bytes(4, 'little')
        return [b'\x01', column(name), row, b'\xfe' + _ok(status)[1:]]

    assert _request(channel) == b'\x03START TRANSACTION'
    _send(channel, [_ok(3)])
    assert _request(channel) == b'\x16CALL `give`(?)'
    _send(channel, [b'\x00' + statement + b'\x00\x00\x01\x00\x00\x00\x00', column('param')])
    assert _request(channel).startswith(b'\x17' + statement)
    _send(channel, [*result('business', 31, 11), *result('hidden', 7, 0x100b), _ok(3)])
    # Transaction control is the first safe boundary for the one-shot CALL.
    assert _request(channel) == b'\x19' + statement
    action = b'ROLLBACK' if rollback else b'COMMIT'
    assert _request(channel) == b'\x03' + action + b' AND NO CHAIN NO RELEASE'

    _send_while_held(channel, control, holding, _ok())
    control.settimeout(2)
    assert _read(control, 4) == b'EXIT'
    if select.select([channel], [], [], 0.1)[0]:
        assert channel.recv(1, socket.MSG_PEEK) == b'', 'packet sent after exit deadline'
        raise EOFError('connection closed before the wire check')
    control.sendall(b'WIRE')
    assert _request(channel) == b'\x0e'
    _send(channel, [_ok()])
    assert _request(channel) == b'\x01'


def _publication_peer(
    peer: socket.socket, control: socket.socket, holding: mmap.mmap, command: str,
) -> None:
    if command in ('more-results', 'server-err'):
        more = command == 'more-results'
        assert _request(peer) == b'\x03CALL p()'
        response = _ok(_AUTOCOMMIT | _MORE) if more else b'\xff\x28\x04#42000controlled error'
        _send_while_held(peer, control, holding, response)
        if more:
            assert peer.recv(1) == b''
            return
    elif command == 'batch':
        for number in (1, 2):
            assert _request(peer) == f'\x03UPDATE t SET v={number}'.encode()
            _send(peer, [bytes([0, number, 0, _AUTOCOMMIT, 0, 1, 0, 0])])
        assert _request(peer) == b'\x03UPDATE t SET v=3'
        _send_while_held(peer, control, holding, bytes([0, 5, 0, _AUTOCOMMIT, 0, 2, 0, 0]))
    elif command == 'insert':
        assert _request(peer) == b'\x03INSERT INTO t SELECT * FROM src'
        _send_while_held(peer, control, holding, bytes([0, 5, 11, _AUTOCOMMIT, 0, 2, 0, 0]))
    else:
        assert _request(peer) == b'\x16CALL `give`(?)'
        _send(peer, [b'\x00' + _STATEMENT + b'\x00\x00\x01\x00\x00\x00\x00', column('param')])
        assert _request(peer).startswith(b'\x17' + _STATEMENT)
        out_status = _AUTOCOMMIT | _MORE | 0x1000  # SERVER_PS_OUT_PARAMS
        _send(peer, [b'\x01', column('value'), b'\x00\x00\x07\x00\x00\x00',
                     b'\xfe' + _ok(out_status)[1:]])
        # Keep the second native read progressing below the 100 ms control
        # interval. Only the last byte can complete the public CALL terminator.
        ok = _ok()
        frame = len(ok).to_bytes(3, 'little') + bytes([5]) + ok
        # Session tracking adds an empty info field. Schedule all ten gaps from
        # one origin so a late wakeup never shifts the remaining deadlines.
        assert len(frame) == 12
        start = perf_counter()
        peer.sendall(frame[:1])
        for index in range(1, len(frame) - 1):
            remaining = start + index * 0.010 - perf_counter()
            if remaining > 0:
                sleep(remaining)
            peer.sendall(frame[index:index + 1])
        with _client_holds_gil(control, holding, call=True):
            peer.sendall(frame[-1:])

    if command == 'call':
        assert _request(peer) == b'\x19' + _STATEMENT
    assert _request(peer) == b'\x0e'
    _send(peer, [_ok()])
    assert _request(peer) == b'\x01'


@pytest.mark.parametrize('dictionary', [False, True])
@pytest.mark.parametrize('interrupt', [False, True], ids=['deadline', 'signal'])
@pytest.mark.parametrize('command', ['insert', 'batch', 'call'])
def test_stream_publication_preserves_confirmed_prefix(
    command: str, interrupt: bool, dictionary: bool,
) -> None:
    if not getattr(sys, '_is_gil_enabled', lambda: True)():
        run_with_gil(
            'from test_streaming_state_machine import test_stream_publication_preserves_confirmed_prefix as probe\n'
            f'probe({command!r}, {interrupt}, {dictionary})'
        )
        return

    original = RuntimeError('publication interrupted')

    def handler(_number: int, _frame: FrameType | None) -> None:
        raise original

    if command == 'batch':
        facts = '3 commands covering source rows 0..3; actual cumulative row count 8, warnings 4, final insert ID None'
    elif command == 'insert':
        facts = '1 commands covering source rows 0..0; actual cumulative row count 5, warnings 2, final insert ID Some(11)'
    else:
        facts = '1 commands covering source rows 0..1; actual cumulative row count 0, warnings 0, final insert ID None'
    expected = f'confirmed {facts}; confirmation does not imply transaction commit'
    previous_interval = sys.getswitchinterval()
    previous_handler = signal.signal(signal.SIGINT, handler)
    try:
        sys.setswitchinterval(5.0)
        with publication_connection(command, interrupt=interrupt) as (connection, _):
            connection.operation_timeout = 1.5 if command == 'call' else 0.55
            cursor = connection.cursor(dict if dictionary else tuple, streaming=True, prepared=command == 'call')
            with pytest.raises(RuntimeError if interrupt else OperationalTimeoutError) as first:
                if command == 'batch':
                    cursor.executemany('UPDATE t SET v=%s', [(1,), (2,), (3,)])
                elif command == 'insert':
                    cursor.execute('INSERT INTO t SELECT * FROM src')
                else:
                    cursor.callproc('give', (None,), parameter_modes=('out',))
            if interrupt:
                assert first.value is original
            if command == 'batch':
                assert cursor.batch_row_count == 8 and cursor.row_count == 1
                assert cursor.nextset() is True and cursor.row_count == 2
            elif command == 'insert':
                assert cursor.batch_row_count == cursor.row_count == 5
                assert (cursor.lastrowid, cursor.warning_count) == (11, 2)
            else:
                assert cursor.batch_row_count == cursor.row_count == 0
                assert cursor.call_output_params == {0: 7}
            for _ in range(2):
                with pytest.raises(type(first.value)) as repeated:
                    cursor.nextset()
                assert repeated.value.__notes__ == first.value.__notes__
            cursor.close()
            assert connection.ping()
            assert first.value.__notes__ == [expected]
    finally:
        signal.signal(signal.SIGINT, previous_handler)
        sys.setswitchinterval(previous_interval)


@pytest.mark.parametrize('more', [False, True], ids=['server-err', 'more-results'])
def test_stream_publication_does_not_confirm_an_incomplete_command(more: bool) -> None:
    if not getattr(sys, '_is_gil_enabled', lambda: True)():
        run_with_gil(
            'from test_streaming_state_machine import test_stream_publication_does_not_confirm_an_incomplete_command as probe\n'
            f'probe({more})'
        )
        return

    previous = sys.getswitchinterval()
    try:
        sys.setswitchinterval(5.0)
        command = 'more-results' if more else 'server-err'
        with publication_connection(command) as (connection, _):
            connection.operation_timeout = 0.55
            cursor = connection.cursor(streaming=True)
            with pytest.raises(SQLAeroError) as first:
                cursor.execute('CALL p()')
            if more:
                assert isinstance(first.value, OperationalTimeoutError)
                assert cursor.row_count == 0 and connection.closed
            else:
                assert first.value.code == 1064 and first.value.is_server_error
                assert connection.ping()
            notes = [note for note in first.value.__notes__ if note.startswith('confirmed ')]
            assert notes == [
                'confirmed 0 commands covering source rows 0..0; actual cumulative row count 0, '
                'warnings 0, final insert ID None; confirmation does not imply transaction commit'
            ]
            for _ in range(2):
                with pytest.raises(type(first.value)) as repeated:
                    cursor.nextset()
                assert repeated.value.code == first.value.code
                assert repeated.value.__notes__ == first.value.__notes__
            cursor.close()
    finally:
        sys.setswitchinterval(previous)


@pytest.mark.parametrize('dictionary', [False, True])
@pytest.mark.parametrize('failure', ['skip', 'slow_index', 'cached'])
def test_scroll_preserves_the_terminal_server_error_and_does_not_replay(
    dictionary: bool, failure: str,
) -> None:
    def script(peer: socket.socket) -> None:
        assert _request(peer) == b'\x03SELECT value'
        # Cross the 256 KiB receive checkpoint so fetchall has an unread batch.
        value = b'x' * (256 * 1024) if failure == 'cached' else b'7'
        response = _rows([column('value', 253, 255)], [(value,)])
        response[-1] = b'\xff\x28\x04#42000controlled error after rows'
        _send(peer, response)
        assert _request(peer) == b'\x0e'
        _send(peer, [_ok()])
        assert _request(peer) == b'\x01'

    class SlowIndex:
        def __index__(self) -> int:
            sleep(0.45)
            return 1

    with _connection(script, limit=4 * 1024 * 1024) as connection, connection.cursor(
        dict if dictionary else tuple, streaming=True,
    ) as cursor:
        connection.operation_timeout = 0.3
        cursor.execute('SELECT value')
        with pytest.raises(SQLAeroError, match='controlled error after rows') as immediate:
            if failure == 'cached':
                cursor.fetchall()
            else:
                cursor.scroll(2)
        assert immediate.value.code == 1064 and immediate.value.is_server_error
        position = 0 if failure == 'cached' else 1
        cursor.scroll(position, mode='absolute')
        with pytest.raises(type(immediate.value)) as repeated:
            cursor.scroll(SlowIndex() if failure == 'slow_index' else 1)
        assert repeated.value.code == 1064 and repeated.value.is_server_error
        cursor.scroll(position, mode='absolute')
        for _ in range(2):
            with pytest.raises(type(immediate.value)) as retained:
                cursor.nextset()
            assert retained.value.code == 1064 and retained.value.is_server_error
            assert retained.value.message == immediate.value.message
        assert not connection.closed and connection.ping()


def test_finished_prepared_stream_closes_with_a_fresh_budget() -> None:
    def script(peer: socket.socket) -> None:
        assert _request(peer) == b'\x16SELECT ?'
        _send(peer, [b'\x00' + _STATEMENT + b'\x01\x00\x01\x00\x00\x00\x00',
                     column('param'), column('value')])
        assert _request(peer).startswith(b'\x17' + _STATEMENT)
        _send(peer, [b'\x01', column('value'), b'\xfe' + _ok()[1:]])
        assert _request(peer) == b'\x19' + _STATEMENT
        assert _request(peer) == b'\x0e'
        _send(peer, [_ok()])
        assert _request(peer) == b'\x01'

    class SlowZero:
        def __index__(self) -> int:
            # Spend library time after EOF. Between-call idle is excluded.
            sleep(0.45)
            return 0

    with _connection(script, statement_cache_size=0) as connection:
        connection.operation_timeout = 0.3
        cursor = connection.cursor(streaming=True, prepared=True)
        cursor.execute('SELECT %s', (7,))
        assert cursor.fetchone() is None
        cursor.scroll(SlowZero())
        cursor.close()
        assert cursor.closed and connection.ping()


@pytest.mark.parametrize('dictionary', [False, True])
def test_wire_scroll_preserves_decode_error_row_and_fetch_position(dictionary: bool) -> None:
    def script(peer: socket.socket) -> None:
        assert _request(peer) == b'\x03SELECT letters'
        _send(peer, _rows([column('letter', 253, 255)], [(b'good',), (b'ok',), (b'\xff',)]))
        assert _request(peer) == b'\x01'

    with _connection(script) as connection, connection.cursor(
        dict if dictionary else tuple, streaming=True,
    ) as cursor:
        cursor.execute('SELECT letters')
        cursor.scroll(2)
        for _ in range(2):
            with pytest.raises(UnicodeDecodeError) as caught:
                cursor.fetchone()
            error = caught.value
            assert error.object == b'\xff' and (error.start, error.end) == (0, 1)
            note = '\n'.join(error.__notes__)
            assert 'while decoding result row 2, column 0' in note
            assert 'fetch position remains 2' in note
            if dictionary:
                assert "(key='letter')" in note
        cursor.scroll(3, mode='absolute')
        assert cursor.fetchone() is None
        assert cursor.row_count == 3


def test_nextset_resets_position_after_wire_scroll() -> None:
    def script(peer: socket.socket) -> None:
        assert _request(peer) == b'\x03SELECT letters; SELECT broken'
        first = _rows([column('letter', 253, 255)], [(b'a',), (b'b',), (b'c',)],
                      status=_AUTOCOMMIT | _MORE)
        second = _rows([column('broken', 253, 255)], [(b'\xff',), (b'ok',)])
        _send(peer, first + second)
        assert _request(peer) == b'\x01'

    with _connection(script) as connection, connection.cursor(streaming=True) as cursor:
        cursor.execute('SELECT letters; SELECT broken')
        cursor.scroll(2)
        assert cursor.nextset() is True
        with pytest.raises(UnicodeDecodeError) as caught:
            cursor.fetchone()
        assert 'while decoding result row 0, column 0; fetch position remains 0' in caught.value.__notes__
        cursor.scroll(1, mode='absolute')
        assert cursor.fetchone() == ('ok',)
        assert cursor.nextset() is None


@pytest.mark.parametrize('dictionary', [False, True])
def test_scroll_tracks_cached_rows_pending_packet_and_wire_rows(dictionary: bool) -> None:
    def script(peer: socket.socket) -> None:
        assert _request(peer) == b'\x03SELECT payload'
        values: list[tuple[bytes | None, ...]] = [
            (f'{i:04}'.encode() + b'x' * 2048,) for i in range(220)
        ]
        values.extend([(b'good',), (b'\xff',), (b'last',)])
        _send(peer, _rows([column('payload', 253, 255)], values))
        assert _request(peer) == b'\x01'

    with _connection(script) as connection, connection.cursor(
        dict if dictionary else tuple, streaming=True,
    ) as cursor:
        cursor.execute('SELECT payload')
        with pytest.raises(OperationalError) as paused:
            cursor.fetchall()
        assert paused.value.code == SQLAeroErrorCode.RESOURCE_LIMIT and not connection.closed
        first = '0000' + 'x' * 2048
        assert cursor.fetchone() == ({'payload': first} if dictionary else (first,))
        cursor.scroll(1)
        third = '0002' + 'x' * 2048
        assert cursor.fetchone() == ({'payload': third} if dictionary else (third,))
        cursor.scroll(220, mode='absolute')
        with pytest.raises(UnicodeDecodeError) as caught:
            cursor.fetchmany(2)
        note = '\n'.join(caught.value.__notes__)
        assert 'while decoding result row 221, column 0' in note
        assert 'fetch position remains 220' in note
        assert cursor.fetchone() == ({'payload': 'good'} if dictionary else ('good',))
        cursor.scroll(1)
        assert cursor.fetchone() == ({'payload': 'last'} if dictionary else ('last',))
        assert cursor.fetchone() is None and cursor.row_count == 223


@pytest.mark.parametrize('streaming', [False, True])
def test_scroll_parameter_validation_preserves_order_messages_and_position(streaming: bool) -> None:
    def script(peer: socket.socket) -> None:
        assert _request(peer) == b'\x03SELECT value'
        _send(peer, _rows([column('value')], [(b'7',), (b'8',)]))
        assert _request(peer) == b'\x01'

    class IndexFailure(OverflowError):
        pass

    original = IndexFailure('user index keeps its original OverflowError')
    calls = 0

    class Index:
        def __index__(self) -> int:
            nonlocal calls
            calls += 1
            raise original

    with _connection(script) as connection, connection.cursor(streaming=streaming) as cursor:
        cursor.execute('SELECT value')
        with pytest.raises(ValueError, match="^scroll mode must be 'relative' or 'absolute'$"):
            cursor.scroll(Index(), mode=cast(Literal['relative', 'absolute'], 'invalid'))
        with pytest.raises(TypeError, match='bool is not accepted'):
            cursor.scroll(True)
        assert calls == 0
        with pytest.raises(IndexFailure) as caught:
            cursor.scroll(Index())
        assert caught.value is original and calls == 1
        overflow_message = (
            'scroll target exceeds the representable native row range; the position is unchanged'
            if streaming else 'scroll target is outside the current result'
        )
        with pytest.raises(IndexError, match=f'^{overflow_message}$'):
            cursor.scroll(1 << 140)
        assert cursor.fetchone() == (7,)


def test_timeout_width_preflight_and_arraysize_preserve_large_integer_contracts() -> None:
    wide = 10**100
    enormous = 1 << 1_000_000

    def script(peer: socket.socket) -> None:
        assert _request(peer) == b'\x03SET SESSION wait_timeout=17'
        _send(peer, [_ok()])
        assert _request(peer) == b'\x03SET SESSION wait_timeout=1' + b'0' * 100
        _send(peer, [b'\xff\x6c\x06#45000wide wait_timeout rejected by scripted peer'])
        assert _request(peer) == b'\x0e'
        _send(peer, [_ok()])
        assert _request(peer) == b'\x01'

    with _connection(script, send_limit=8192) as connection:
        connection.set_wait_timeout(17)
        with pytest.raises(SQLAeroError, match='wide wait_timeout rejected') as rejected:
            connection.set_wait_timeout(wide)
        assert rejected.value.is_server_error is True
        assert rejected.value.error_info.stage == 'connection.set_wait_timeout'
        with pytest.raises(OperationalError, match='exceeding the 8192-byte limit') as oversized:
            connection.set_wait_timeout(enormous)
        assert oversized.value.code == SQLAeroErrorCode.RESOURCE_LIMIT
        assert oversized.value.error_info.stage == 'connection.set_wait_timeout'
        with connection.cursor() as cursor:
            cursor.arraysize = enormous
            assert type(cursor.arraysize) is int
            assert cursor.arraysize == enormous
        assert cursor.arraysize == enormous
        assert connection.ping()


@pytest.mark.parametrize('interrupt', [True, False], ids=['signal', 'deadline'])
def test_wide_timeout_setter_observes_control_before_sending(interrupt: bool) -> None:
    enormous = 1 << 1_000_000

    def script(peer: socket.socket) -> None:
        assert _request(peer) == b'\x0e'
        _send(peer, [_ok()])
        assert _request(peer) == b'\x01'

    with _connection(script) as connection:
        if interrupt:
            original = KeyboardInterrupt('timeout serialization interrupted')

            def setter() -> None:
                connection.set_wait_timeout(enormous)

            def on_signal(_signum: int, frame: FrameType | None) -> None:
                if frame is not None and frame.f_code is setter.__code__:
                    alarm.cancel()
                    raise original

            alarm = NativeAlarm(on_signal)
            try:
                alarm.start(0.02, 0.002, wait_ready=True)
                start = perf_counter()
                with pytest.raises(KeyboardInterrupt) as caught:
                    setter()
                elapsed = perf_counter() - start
                assert caught.value is original
            finally:
                alarm.close()
        else:
            connection.operation_timeout = 0.02
            start = perf_counter()
            with pytest.raises(OperationalTimeoutError) as timeout:
                connection.set_wait_timeout(enormous)
            elapsed = perf_counter() - start
            assert timeout.value.error_info.stage == 'connection.set_wait_timeout'

        print(f'wide timeout setter (signal={interrupt}): {elapsed:.6f} s, original connection reusable')
        assert elapsed < 0.25
        connection.operation_timeout = 3
        assert connection.ping()


def test_wide_timeout_initialization_observes_original_connect_deadline() -> None:
    enormous = 1 << 1_000_000
    with socket.socket() as listener, ThreadPoolExecutor(max_workers=1) as executor:
        listener.bind(('127.0.0.1', 0))
        listener.listen(1)
        listener.settimeout(5)

        def run() -> None:
            with listener.accept()[0] as peer:
                peer.settimeout(5)
                _initialize(peer, True, expect_no_settings=True)

        future = executor.submit(run)
        start = perf_counter()
        try:
            with pytest.raises(OperationalTimeoutError) as timeout:
                connect(
                    user='fixture', host='127.0.0.1', port=listener.getsockname()[1],
                    ssl=SSL(mode='DISABLED'), wait_timeout=enormous, connect_timeout=0.10,
                )
            elapsed = perf_counter() - start
            print(f'wide timeout initialization: {elapsed:.6f} s, zero SET bytes')
            assert elapsed < 0.25
            assert timeout.value.error_info.stage == 'connect'
        finally:
            future.result(timeout=6)


def race_close_with_timeout_read() -> None:
    def script(peer: socket.socket) -> None:
        assert _request(peer) == b'\x01'
        assert peer.recv(1) == b''

    def read_after_close(conn: Connection, ready: Event) -> float | None:
        ready.set()
        while not conn.closed:
            sleep(0)
        return conn.read_timeout

    with ThreadPoolExecutor(1) as executor:
        for _ in range(32):
            with _connection(script) as conn:
                conn.read_timeout = 1.25
                ready = Event()
                snapshot = executor.submit(read_after_close, conn, ready)
                assert ready.wait(2)
                conn.close()
                assert snapshot.result(timeout=2) == 1.25
                conn.close()


def test_close_releases_runtime_before_detaching() -> None:
    run_with_gil("""
from test_streaming_state_machine import race_close_with_timeout_read
race_close_with_timeout_read()
""")
