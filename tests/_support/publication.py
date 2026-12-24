"""Coordinate response publication with a separate GIL holder."""

from __future__ import annotations

import _thread
from collections.abc import Generator
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
import mmap
from pathlib import Path
import select
import socket
import subprocess
import sys
from tempfile import NamedTemporaryFile
from time import perf_counter, sleep
from typing import TYPE_CHECKING

from tests._native_signal import private_console_options
from .wire import AUTOCOMMIT, STATEMENT, column, initialize, ok, read, request, send

if TYPE_CHECKING:
    from sqlaero import Connection

_MORE = 8


@contextmanager
def _client_holds_gil(
    control: socket.socket, holding: mmap.mmap, *, call: bool = False,
) -> Generator[None]:
    control.sendall(b'HOLD')
    start = perf_counter()
    while not holding[0]:
        elapsed = perf_counter() - start
        if elapsed >= 5:
            raise AssertionError('client did not acquire the GIL')
        # CALL needs its last byte before the next 100 ms read checkpoint.
        # Spin briefly in this separate process, then yield on a slow handoff.
        if not call:
            sleep(0.001)
        elif elapsed >= 0.050:
            sleep(0)
    if holding[0] != 1:
        raise AssertionError()
    yield
    if holding[0] != 1:
        raise AssertionError('GIL hold ended during response send')


def _send_while_held(
    peer: socket.socket, control: socket.socket, holding: mmap.mmap, response: bytes,
) -> None:
    with _client_holds_gil(control, holding):
        send(peer, [response])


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
                initialize(peer, True)
                if command in ('commit', 'rollback'):
                    _exit_peer(peer, control, holding, command == 'rollback')
                else:
                    _publication_peer(peer, control, holding, command)


@contextmanager
def publication_connection(
    command: str, *, interrupt: bool = False, limit: int = 32 * 1024,
) -> Generator[tuple[Connection, socket.socket]]:
    """Send the final response from a separate interpreter only after the holder owns the GIL."""
    from sqlaero import SSL, connect

    # Hold past the operation deadline even if the prefix arrives immediately.
    hold_seconds = 1.9 if command == 'call' else 0.75
    wait_timeout = 10 if command == 'call' else 5
    setup = """
import sys
sys.path.insert(0, sys.argv[1])
from tests._support.publication import publication_server
publication_server(int(sys.argv[2]), sys.argv[3], sys.argv[4])
"""
    with NamedTemporaryFile(delete_on_close=False) as file, socket.socket() as listener:
        file.write(b'\0')
        file.flush()
        listener.bind(('127.0.0.1', 0))
        listener.listen(1)
        listener.settimeout(10)
        args = [sys.executable, '-I', '-B', '-c', setup, str(Path(__file__).resolve().parents[2]),
                str(listener.getsockname()[1]), file.name, command]
        with subprocess.Popen(args, **private_console_options()) as server:
            try:
                with listener.accept()[0] as control, mmap.mmap(file.fileno(), 1) as holding:
                    control.settimeout(10)
                    port = int.from_bytes(read(control, 2), 'little')

                    def hold() -> None:
                        if read(control, 4) != b'HOLD':
                            raise AssertionError()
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
                returncode = server.wait(timeout=wait_timeout)
                if returncode != 0:
                    raise AssertionError(returncode)
            finally:
                if server.poll() is None:
                    server.kill()


def _exit_peer(channel: socket.socket, control: socket.socket, holding: mmap.mmap, rollback: bool) -> None:
    statement = (17).to_bytes(4, 'little')

    def result(name: str, value: int, status: int) -> list[bytes]:
        row = b'\x00\x00' + value.to_bytes(4, 'little')
        return [b'\x01', column(name), row, b'\xfe' + ok(status)[1:]]

    if request(channel) != b'\x03START TRANSACTION':
        raise AssertionError()
    send(channel, [ok(3)])
    if request(channel) != b'\x16CALL `give`(?)':
        raise AssertionError()
    send(channel, [b'\x00' + statement + b'\x00\x00\x01\x00\x00\x00\x00', column('param')])
    if not request(channel).startswith(b'\x17' + statement):
        raise AssertionError()
    send(channel, [*result('business', 31, 11), *result('hidden', 7, 0x100b), ok(3)])
    # Transaction control is the first safe boundary for the one-shot CALL.
    if request(channel) != b'\x19' + statement:
        raise AssertionError()
    action = b'ROLLBACK' if rollback else b'COMMIT'
    if request(channel) != b'\x03' + action + b' AND NO CHAIN NO RELEASE':
        raise AssertionError()

    _send_while_held(channel, control, holding, ok())
    control.settimeout(2)
    if read(control, 4) != b'EXIT':
        raise AssertionError()
    if select.select([channel], [], [], 0.1)[0]:
        if channel.recv(1, socket.MSG_PEEK) != b'':
            raise AssertionError('packet sent after exit deadline')
        raise EOFError('connection closed before the wire check')
    control.sendall(b'WIRE')
    if request(channel) != b'\x0e':
        raise AssertionError()
    send(channel, [ok()])
    if request(channel) != b'\x01':
        raise AssertionError()


def _publication_peer(
    peer: socket.socket, control: socket.socket, holding: mmap.mmap, command: str,
) -> None:
    if command in ('more-results', 'server-err'):
        more = command == 'more-results'
        if request(peer) != b'\x03CALL p()':
            raise AssertionError()
        response = ok(AUTOCOMMIT | _MORE) if more else b'\xff\x28\x04#42000controlled error'
        _send_while_held(peer, control, holding, response)
        if more:
            if peer.recv(1) != b'':
                raise AssertionError()
            return
    elif command == 'batch':
        for number in (1, 2):
            if request(peer) != f'\x03UPDATE t SET v={number}'.encode():
                raise AssertionError()
            send(peer, [bytes([0, number, 0, AUTOCOMMIT, 0, 1, 0, 0])])
        if request(peer) != b'\x03UPDATE t SET v=3':
            raise AssertionError()
        _send_while_held(peer, control, holding, bytes([0, 5, 0, AUTOCOMMIT, 0, 2, 0, 0]))
    elif command == 'insert':
        if request(peer) != b'\x03INSERT INTO t SELECT * FROM src':
            raise AssertionError()
        _send_while_held(peer, control, holding, bytes([0, 5, 11, AUTOCOMMIT, 0, 2, 0, 0]))
    else:
        if request(peer) != b'\x16CALL `give`(?)':
            raise AssertionError()
        send(peer, [b'\x00' + STATEMENT + b'\x00\x00\x01\x00\x00\x00\x00', column('param')])
        if not request(peer).startswith(b'\x17' + STATEMENT):
            raise AssertionError()
        out_status = AUTOCOMMIT | _MORE | 0x1000  # SERVER_PS_OUT_PARAMS
        send(peer, [b'\x01', column('value'), b'\x00\x00\x07\x00\x00\x00',
                     b'\xfe' + ok(out_status)[1:]])
        # Keep the second native read progressing below the 100 ms control
        # interval. Only the last byte can complete the public CALL terminator.
        response = ok()
        frame = len(response).to_bytes(3, 'little') + bytes([5]) + response
        # Session tracking adds an empty info field. Schedule all ten gaps from
        # one origin so a late wakeup never shifts the remaining deadlines.
        if len(frame) != 12:
            raise AssertionError()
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
        if request(peer) != b'\x19' + STATEMENT:
            raise AssertionError()
    if request(peer) != b'\x0e':
        raise AssertionError()
    send(peer, [ok()])
    if request(peer) != b'\x01':
        raise AssertionError()
