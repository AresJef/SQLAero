"""MySQL protocol frames and scripted handshake."""

from __future__ import annotations

import asyncio
from collections.abc import Callable, Sequence
import socket


AUTOCOMMIT = 2
IN_TRANSACTION = 3
STATEMENT = (17).to_bytes(4, 'little')
OK = b"\0\0\0\x02\0\0\0"


def frame(sequence: int, payload: bytes) -> bytes:
    return len(payload).to_bytes(3, "little") + bytes([sequence]) + payload


async def receive(reader: asyncio.StreamReader, sequence: int = 0) -> bytes:
    header = await reader.readexactly(4)
    if header[3] != sequence:
        raise AssertionError()
    return await reader.readexactly(int.from_bytes(header[:3], "little"))


def length(data: bytes) -> bytes:
    count = len(data)
    if count < 251:
        return bytes([count]) + data
    if count < 65536:
        return b"\xfc" + count.to_bytes(2, "little") + data
    if count < 1 << 24:
        return b"\xfd" + count.to_bytes(3, "little") + data
    return b"\xfe" + count.to_bytes(8, "little") + data


def column(name: str, type_code: int = 3, collation_id: int = 63) -> bytes:
    labels = (b"def", b"db", b"t", b"t", name.encode(), name.encode())
    return (
        b"".join(length(item) for item in labels) + b"\x0c"
        + collation_id.to_bytes(2, "little") + (255).to_bytes(4, "little")
        + bytes([type_code, 0, 0, 0, 0, 0])
    )


def packets(columns: list[bytes], rows: Sequence[tuple[bytes | None, ...]]) -> list[bytes]:
    count = len(columns)
    header = bytes([count]) if count < 251 else b'\xfc' + count.to_bytes(2, 'little')
    return [header, *columns,
            *(b"".join(b"\xfb" if value is None else length(value) for value in row) for row in rows),
            b"\xfe\x00\x00\x02\x00\x00\x00"]


def send(
    peer: socket.socket, payloads: list[bytes], *, first: int = 1,
    send_hook: Callable[[bytes], None] | None = None,
) -> None:
    data = b"".join(frame(sequence % 256, payload) for sequence, payload in enumerate(payloads, first))
    if send_hook is not None:
        send_hook(data)
    peer.sendall(data)


def read(peer: socket.socket, size: int) -> bytes:
    data = bytearray()
    while len(data) < size:
        part = peer.recv(size - len(data))
        if not part:
            raise EOFError('scripted peer ended before the expected packet')
        data.extend(part)
    return bytes(data)


def request(
    peer: socket.socket, *, seq: int = 0, on_packet: Callable[[bytes], None] | None = None,
) -> bytes:
    header = read(peer, 4)
    if header[3] != seq:
        raise AssertionError()
    payload = read(peer, int.from_bytes(header[:3], "little"))
    if on_packet is not None:
        on_packet(payload)
    return payload


def ok(status: int = AUTOCOMMIT) -> bytes:
    return b'\x00\x00\x00' + status.to_bytes(2, 'little') + b'\x00\x00\x00'


def rows(
    columns: list[bytes], rows: Sequence[tuple[bytes | None, ...]], *, status: int = AUTOCOMMIT,
) -> list[bytes]:
    result = packets(columns, rows)
    result[-1] = b'\xfe' + ok(status)[1:]
    return result


def initialize(
    peer: socket.socket, multi: bool, *, expect_no_settings: bool = False, database: bytes | None = None,
    capabilities: int = 0,
) -> None:
    """Advertise the standard fixture flags plus any requested capabilities."""
    # Protocol 4.1, secure connection, plugin auth, session tracking, and
    # deprecated EOF. Requests are asserted before any scripted response.
    capabilities |= 0x019EA200
    if database is not None:
        capabilities |= 8
    if multi:
        capabilities |= 0x00010000
    greeting = (
        b'\x0a8.4.0\x00\x01\x00\x00\x00abcdefgh\x00'
        + (capabilities & 0xffff).to_bytes(2, 'little')
        + b'\xff\x02\x00'
        + (capabilities >> 16).to_bytes(2, 'little')
        + b'\x15' + bytes(10) + b'ijklmnopqrst\x00caching_sha2_password\x00'
    )
    send(peer, [greeting], first=0)
    request(peer, seq=1)
    send(peer, [ok()], first=2)
    session_settings(peer, database, expect_no_settings)


def session_settings(
    peer: socket.socket, database: bytes | None, expect_no_settings: bool = False,
) -> None:
    if request(peer) != b'\x03SELECT @@SESSION.max_allowed_packet,DATABASE()':
        raise AssertionError()
    send(peer, rows([column('packet'), column('database')], [(b'1048576', database)]))
    if expect_no_settings:
        if peer.recv(1) != b'':
            raise AssertionError()
        return
    if not request(peer).startswith(b'\x03SET SESSION '):
        raise AssertionError()
    send(peer, [ok()])
    if not request(peer).startswith(b'\x03SELECT @@SESSION.autocommit,'):
        raise AssertionError()
    values = (
        b'1', b'+00:00', b'', b'utf8mb4', b'utf8mb4', b'utf8mb4', b'utf8mb4_0900_ai_ci',
        b'30', b'60', b'28800', b'50', b'1048576', b'*', b'1', b'1',
    )
    send(peer, rows([column(f'f{i}', 253, 255) for i in range(len(values))], [values]))
