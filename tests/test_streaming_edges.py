"""Bounded SS failure/ownership checks on an explicitly selected installed build."""

from collections.abc import Callable
from pathlib import Path
import socket
import sys

import pytest

from sqlaero import SSL
from sqlaero.errors import DataError, InterfaceError, OperationalError, ProgrammingError, SQLAeroErrorCode
from tests._support.mysql_env import fixture_port, live, requires_mysql
from tests._support.subprocess_runner import run_scripted_peer


def closed_peer_query(
    transport: str, disposition: str, initialize: Callable[[socket.socket, bool], None],
) -> None:
    """Run in a child process so SIG_DFL can safely expose a broken write."""
    from concurrent.futures import ThreadPoolExecutor
    import errno
    from functools import partial
    import signal
    from tempfile import TemporaryDirectory
    from types import FrameType

    from sqlaero import connect

    signals = 0

    family: socket.AddressFamily = socket.AF_INET
    if sys.platform != 'win32' and transport == 'unix':
        family = socket.AF_UNIX
    with TemporaryDirectory() as directory, socket.socket(family) as listener, ThreadPoolExecutor(1) as executor:
        open_client = partial(connect, user='fixture', ssl=SSL(mode='DISABLED'), multi_statements=False,
                              operation_timeout=3, connect_timeout=3)
        if transport == 'unix':
            endpoint = str(Path(directory) / 'peer.sock')
            listener.bind(endpoint)
            dial = partial(open_client, unix_socket=endpoint)
        else:
            listener.bind(('127.0.0.1', 0))
            dial = partial(open_client, host='127.0.0.1', port=listener.getsockname()[1])
        listener.listen(1)
        listener.settimeout(5)

        def handshake() -> None:
            with listener.accept()[0] as peer:
                peer.settimeout(5)
                initialize(peer, False)

        closed = executor.submit(handshake)
        with dial() as connection:
            closed.result(timeout=6)
            if sys.platform != 'win32':
                def count_signal(signum: int, frame: FrameType | None) -> None:
                    nonlocal signals
                    signals += 1

                signal.signal(signal.SIGPIPE, signal.SIG_DFL if disposition == 'default' else count_signal)
            with pytest.raises(OperationalError) as caught:
                connection.cursor().execute('SELECT 1')
            error = caught.value
            assert signals == 0 and connection.closed and not error.is_server_error
            assert error.code == SQLAeroErrorCode.TRANSPORT
            if transport == 'unix':
                cause = error.error_info
                while cause.os_errno is None and cause.cause is not None:
                    cause = cause.cause
                assert cause.os_errno == errno.EPIPE
            print(transport, disposition, type(error).__name__, error.code, error.message, f'signals={signals}')


@pytest.mark.parametrize('transport,disposition', [
    ('tcp', 'native'),
] if sys.platform == 'win32' else [
    (transport, disposition)
    for transport in ('unix', 'tcp')
    for disposition in ('default', 'handler')
])
def test_plain_query_after_peer_close(transport: str, disposition: str) -> None:
    run_scripted_peer(f"""
from tests._support.wire import initialize as _initialize
from tests.test_streaming_edges import closed_peer_query
closed_peer_query({transport!r}, {disposition!r}, _initialize)
""")


@requires_mysql
@pytest.mark.parametrize('label', ['84', '97'])
def test_later_err_repeated_nextset_keeps_failure_boundary(label: str) -> None:
    with live(label) as connection:
        cursor = connection.cursor(streaming=True)
        cursor.execute('SELECT 7 AS trusted; SELECT * FROM sqlaero_absent_stream_edges')
        columns = cursor.columns
        assert cursor.fetchall() == ((7,),)
        assert cursor.row_count == cursor.batch_row_count == 1
        with pytest.raises(ProgrammingError) as immediate:
            cursor.nextset()
        original = immediate.value
        assert original.code == 1146 and original.is_server_error is True
        assert cursor.columns is columns
        assert connection.ping() is True
        for _ in range(2):
            with pytest.raises(ProgrammingError) as repeated:
                cursor.nextset()
            assert repeated.value.code == 1146
            assert repeated.value.message == original.message
        cursor.close()
        assert cursor.closed and connection.ping() is True


@requires_mysql
@pytest.mark.parametrize('label', ['84', '97'])
def test_complete_buffered_batch_prefix_stays_local_after_stream_connection_close(label: str) -> None:
    connection = live(label)
    cursor = connection.cursor(streaming=True)
    cursor.executemany('SELECT %s AS value', [(10,), (20,), (30,)])
    first_columns = cursor.columns
    assert cursor.row_count == 1
    connection.close()
    assert cursor.fetchall() == ((10,),)
    assert cursor.columns is first_columns
    assert cursor.nextset() is True
    assert cursor.fetchall() == ((20,),)
    with pytest.raises(InterfaceError):
        cursor.nextset()
    cursor.close()


@requires_mysql
@pytest.mark.parametrize('label', ['84', '97'])
def test_single_message_exceeding_result_capacity_retires_unfinished_stream(label: str) -> None:
    connection = live(label, result_memory_limit=32 * 1024)
    cursor = connection.cursor(streaming=True)
    cursor.execute("SELECT REPEAT('x', 131072) AS payload")
    columns = cursor.columns
    with pytest.raises(OperationalError) as immediate:
        cursor.fetchone()
    assert immediate.value.is_server_error is False
    assert immediate.value.code == SQLAeroErrorCode.RESOURCE_LIMIT
    assert connection.closed
    assert cursor.row_count is None and cursor.batch_row_count is None
    assert cursor.columns is columns
    for _ in range(2):
        with pytest.raises(OperationalError) as repeated:
            cursor.fetchone()
        assert repeated.value.code == immediate.value.code
    cursor.close()
    assert cursor.closed
    connection.close()


@requires_mysql
@pytest.mark.parametrize('label', ['84', '97'])
def test_rejected_closed_nextset_keeps_complete_current_remaining_rows(label: str) -> None:
    connection = live(label)
    cursor = connection.cursor(streaming=True)
    cursor.executemany('SELECT %s AS value UNION ALL SELECT %s+1', [(10, 10), (20, 20)])
    columns = cursor.columns
    assert cursor.fetchone() == (10,)
    connection.close()
    with pytest.raises(InterfaceError):
        cursor.nextset()
    assert cursor.columns is columns and cursor.row_count == 2
    assert cursor.fetchall() == ((11,),)
    with pytest.raises(InterfaceError):
        cursor.nextset()
    cursor.close()


@requires_mysql
@pytest.mark.parametrize('label', ['84', '97'])
@pytest.mark.parametrize('complete', [False, True])
def test_closed_decode_cache_requires_the_entire_set_to_be_complete(label: str, complete: bool) -> None:
    connection = live(label, sql_mode='')
    cursor = connection.cursor(streaming=True)
    cursor.execute("SELECT CAST('0000-00-00' AS DATE) AS value UNION ALL SELECT CAST('2024-01-01' AS DATE)")
    columns = cursor.columns
    operation = cursor.fetchall if complete else cursor.fetchone
    with pytest.raises(DataError):
        operation()
    assert cursor.row_count == (2 if complete else None)
    connection.close()
    for _ in range(2):
        with pytest.raises(DataError if complete else InterfaceError):
            operation()
    assert cursor.columns is columns
    cursor.close()


@requires_mysql
@pytest.mark.parametrize('label', ['84', '97'])
def test_failed_later_binding_keeps_trusted_ss_prefix_local_after_close(label: str) -> None:
    connection = live(label)
    cursor = connection.cursor(streaming=True)
    with pytest.raises(TypeError) as immediate:
        cursor.executemany('SELECT %s AS value', [(7,), (object(),)])
    original = immediate.value
    assert cursor.row_count == 1 and cursor.batch_row_count is None
    assert not connection.closed
    connection.close()
    assert cursor.fetchall() == ((7,),)
    for _ in range(2):
        with pytest.raises(type(original)) as boundary:
            cursor.nextset()
        assert str(boundary.value) == str(original)
    cursor.close()


@requires_mysql
@pytest.mark.parametrize('label', ['84', '97'])
@pytest.mark.parametrize('limit', ['result_memory_limit', 'total_result_memory_limit'])
@pytest.mark.parametrize('action', ['close', 'nextset', 'scroll'])
def test_plain_tcp_stream_drains_large_row_under_tight_quota(
    label: str, limit: str, action: str,
) -> None:
    with live(label, unix_socket=None, host='127.0.0.1', port=fixture_port(label),
              ssl=SSL(mode='DISABLED'), **{limit: 50_000}) as connection:
        cursor = connection.cursor(streaming=True)
        cursor.execute("SELECT REPEAT('a', 30000) AS v")
        if action == 'nextset':
            assert cursor.nextset() is None
        elif action == 'scroll':
            cursor.scroll(1)
            assert cursor.fetchall() == ()
        cursor.close()
        assert connection.ping() is True
