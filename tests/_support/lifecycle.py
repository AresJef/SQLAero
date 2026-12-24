"""Observe prepared commands on the owned server relay."""

from __future__ import annotations

from collections.abc import Callable, Generator
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
import select
import socket
from threading import Event
from typing import TYPE_CHECKING

from .mysql_env import ROOT, fixture_port, live
from .wire import read

if TYPE_CHECKING:
    from sqlaero import Connection


@contextmanager
def lifecycle_connection(
    label: str, code: int | None, *, capacity: int = 64,
    on_packet: Callable[[bytes], None] | None = None,
) -> Generator[tuple[Connection, list[tuple[str, int]]], None, None]:
    """Trace real handles and optionally inject one PREPARE or EXECUTE error."""
    from sqlaero import SSL

    if code not in (None, 1243, 1615, 1461):
        raise AssertionError()
    events: list[tuple[str, int]] = []
    stop = Event()
    with socket.socket() as listener, ThreadPoolExecutor(max_workers=1) as executor:
        listener.bind(('127.0.0.1', 0))
        endpoint = listener.getsockname()
        listener.listen(1)
        listener.settimeout(5)

        def relay() -> None:
            with listener.accept()[0] as client, socket.create_connection(
                ('127.0.0.1', fixture_port(label)), timeout=5,
            ) as server:
                client.settimeout(5)
                server.settimeout(5)
                injected = False
                preparing = False
                while not stop.is_set():
                    readable, _, _ = select.select([client, server], [], [], 0.05)
                    for peer in readable:
                        try:
                            header = read(peer, 4)
                            size = int.from_bytes(header[:3], 'little')
                            if size >= 1024 * 1024:
                                raise AssertionError('fixed lifecycle packets exceed relay bound')
                            payload = read(peer, size)
                        except EOFError:
                            return
                        if peer is client:
                            if on_packet is not None:
                                on_packet(payload)
                            if header[3] == 0 and payload[:1] == b'\x16':
                                if code == 1461 and not injected and events:
                                    injected = True
                                    error = b'\xff' + code.to_bytes(2, 'little') + b'#42000controlled quota'
                                    events.append(('injected', code))
                                    client.sendall(len(error).to_bytes(3, 'little') + b'\x01' + error)
                                    continue
                                preparing = True
                                events.append(('prepare request', 0))
                            elif header[3] == 0 and payload[:1] in (b'\x17', b'\x19'):
                                if len(payload) < 5:
                                    raise AssertionError()
                                identifier = int.from_bytes(payload[1:5], 'little')
                                if payload[0] == 0x19:
                                    events.append(('close', identifier))
                                else:
                                    events.append(('execute', identifier))
                                    if code in (1243, 1615) and not injected:
                                        injected = True
                                        if code == 1243:
                                            # Let MySQL reject the original EXECUTE after forgetting its ID.
                                            server.sendall(b'\x05\x00\x00\x00\x19' + payload[1:5])
                                            events.append(('forgotten', identifier))
                                        else:
                                            error = (b'\xff' + code.to_bytes(2, 'little')
                                                     + b'#HY000controlled lifecycle execute error')
                                            events.append(('injected', code))
                                            client.sendall(len(error).to_bytes(3, 'little') + b'\x01' + error)
                                            continue
                            server.sendall(header + payload)
                        else:
                            if preparing:
                                if header[3] != 1:
                                    raise AssertionError()
                                if payload[:1] == b'\xff':
                                    if len(payload) < 9:
                                        raise AssertionError()
                                    events.append(('prepare ERR', int.from_bytes(payload[1:3], 'little')))
                                else:
                                    if not (len(payload) >= 12 and payload[:1] == b'\x00'):
                                        raise AssertionError()
                                    events.append(('prepare', int.from_bytes(payload[1:5], 'little')))
                                preparing = False
                            client.sendall(header + payload)

        future = executor.submit(relay)
        connection: Connection | None = None
        try:
            connection = live(
                label, unix_socket=None, host=endpoint[0], port=endpoint[1],
                ssl=SSL(mode='DISABLED'), compression=None,
                server_public_key=ROOT / label / 'data/public_key.pem',
                operation_timeout=5, statement_cache_size=capacity,
            )
            yield connection, events
        finally:
            if connection is not None:
                connection.close()
            stop.set()
            future.result(timeout=6)
