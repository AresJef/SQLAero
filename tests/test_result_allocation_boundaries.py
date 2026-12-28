"""Allocation failures during error capture, restoration and row counting."""


import os
import subprocess
import sys

import pytest


@pytest.mark.mysql
@pytest.mark.skipif('SQLAERO_TEST_MYSQL_ROOT' not in os.environ,
                    reason='requires explicitly selected owned MySQL fixtures')
def test_capture_allocation_never_replaces_immediate_unicode_failure() -> None:
    source = r'''
import _testcapi
from functools import partial
import json
import os
from pathlib import Path
import sqlaero
from sqlaero.errors import InterfaceError, SQLAeroErrorCode
import sys
import sysconfig

if sysconfig.get_config_var('Py_GIL_DISABLED'):
    assert not sys._is_gil_enabled()

root = Path(os.environ['SQLAERO_TEST_MYSQL_ROOT'])
state = json.loads((root/'84/state.json').read_text())
enable = _testcapi.set_nomemory
disable = _testcapi.remove_mem_hooks
bounded_call = getattr(_testcapi, 'call_with_nomemory', None)
with sqlaero.connect(host='127.0.0.1', port=int(state['port']), user='sqlaero',
                     password=state['test_password'], database='sqlaero_test',
                     charset='latin1', ssl=sqlaero.SSL(ca_file=root/'tls/ca.pem')) as connection:
    restored = limited = 0
    original_failures = 0
    resource_failures = 0
    tested_offsets = 0
    for offset in range(256):
        with connection.cursor() as cur:
            operation = partial(cur.executemany, 'SELECT %s AS trusted', [('ok',), ('\U0001f600',)])
            try:
                if bounded_call is not None:
                    bounded_call(offset, offset+1, operation)
                else:
                    enable(offset, offset+1)
                    try:
                        operation()
                    finally:
                        disable()
            except MemoryError:
                resource_failures += 1
            except UnicodeEncodeError as original:
                original_failures += 1
                assert (original.encoding, original.object, original.start, original.end) == ('latin1', '\U0001f600', 0, 1)
                trusted = cur.fetchall()
                assert trusted == (('ok',),)
                try:
                    cur.nextset()
                except InterfaceError as error:
                    assert error.code == SQLAeroErrorCode.SESSION_STATE
                    assert not error.is_server_error
                    limited += 1
                except UnicodeEncodeError as replay:
                    assert replay.args == original.args
                    restored += 1
                else:
                    raise AssertionError('retained encoding failure lost')
            else:
                raise AssertionError('encoding failure claimed success')
        tested_offsets += 1
        if tested_offsets >= 64 and limited > 0 and restored >= 8 and resource_failures > 0:
            break
    print((limited, restored, original_failures, resource_failures, tested_offsets))
    assert limited > 0 and restored >= 8 and limited + restored == original_failures
    assert resource_failures > 0 and original_failures + resource_failures == tested_offsets
print('capture keeps the immediate original cause', original_failures, resource_failures)
if sysconfig.get_config_var('Py_GIL_DISABLED'):
    assert not sys._is_gil_enabled()
'''
    result = subprocess.run([sys.executable, '-I', '-B', '-'], input=source, text=True,
                            capture_output=True, timeout=30, check=False)
    assert result.returncode == 0, result.stdout + result.stderr
    assert 'capture keeps the immediate original cause' in result.stdout
    print(result.stdout.strip())


@pytest.mark.mysql
@pytest.mark.skipif('SQLAERO_TEST_MYSQL_ROOT' not in os.environ,
                    reason='requires explicitly selected owned MySQL fixtures')
@pytest.mark.parametrize('kind', ['unicode', 'native', 'unavailable'])
def test_retained_failure_allocation_preserves_primary_and_retry(kind: str) -> None:
    source = r'''
import _testcapi
from functools import partial
import json
import os
from pathlib import Path
import sys
import sysconfig
import sqlaero

kind = KIND
if sysconfig.get_config_var('Py_GIL_DISABLED'):
    assert not sys._is_gil_enabled()
root = Path(os.environ['SQLAERO_TEST_MYSQL_ROOT'])
state = json.loads((root/'84/state.json').read_text())
enable = _testcapi.set_nomemory
disable = _testcapi.remove_mem_hooks
bounded_call = getattr(_testcapi, 'call_with_nomemory', None)
failures = 0
with sqlaero.connect(host='127.0.0.1', port=int(state['port']), user='sqlaero',
                     password=state['test_password'], database='sqlaero_test',
                     charset='latin1' if kind != 'native' else 'utf8mb4',
                     ssl=sqlaero.SSL(ca_file=root/'tls/ca.pem')) as connection:
    with connection.cursor() as cur:
        try:
            if kind != 'native':
                text = '\U0001f600' if kind == 'unicode' else 'a' * 2000 + '\U0001f600'
                cur.executemany('SELECT %s AS trusted', [('ok',), (text,)])
            else:
                cur.execute('SELECT 7; SELECT * FROM sqlaero_absent_allocation_boundary')
        except Exception as original:
            expected_type = type(original)
            expected_notes = tuple(original.__notes__)
        cur.fetchall()
        if kind == 'unavailable':
            from sqlaero.errors import InterfaceError
            expected_type = InterfaceError
        operation = cur.nextset
        for offset in range(32):
            try:
                if bounded_call is not None:
                    bounded_call(offset, offset+1, operation)
                else:
                    enable(offset, offset+1)
                    try:
                        operation()
                    finally:
                        disable()
            except MemoryError:
                failures += 1
            except expected_type:
                pass
            else:
                raise AssertionError('failure boundary claimed success')
            try:
                operation()
            except expected_type as restored:
                assert tuple(restored.__notes__) == expected_notes
                if kind == 'unicode':
                    assert (restored.encoding, restored.object, restored.start, restored.end) == ('latin1', '\U0001f600', 0, 1)
                elif kind == 'native':
                    assert restored.code == 1146
                else:
                    assert 'local diagnostic limitation, not a new database failure' in restored.message
            else:
                raise AssertionError('resource failure poisoned the boundary')
    with connection.cursor() as other:
        affected = other.execute('SELECT 1')
        assert affected == 1
assert failures > 0, (kind, failures)
if sysconfig.get_config_var('Py_GIL_DISABLED'):
    assert not sys._is_gil_enabled()
print('retained boundary resource exceptions and retry preserved', kind, failures)
'''.replace('KIND', repr(kind))
    result = subprocess.run([sys.executable, '-I', '-B', '-'], input=source, text=True,
                            capture_output=True, timeout=30, check=False)
    assert result.returncode == 0, result.stdout + result.stderr
    assert 'retained boundary resource exceptions and retry preserved' in result.stdout
    print(result.stdout.strip())



@pytest.mark.mysql
@pytest.mark.skipif("SQLAERO_TEST_MYSQL_ROOT" not in os.environ,
                    reason="requires the explicitly selected owned MySQL fixture")
@pytest.mark.parametrize("kind", ["execute", "rowcount", "row_count", "affected_rows", "batch_row_count"])
def test_count_allocation_failure_is_not_a_panic_or_connection_poison(kind: str) -> None:
    source = r'''
import _testcapi
from functools import partial
import gc
import json
import os
from pathlib import Path
import sqlaero

kind = KIND
root = Path(os.environ['SQLAERO_TEST_MYSQL_ROOT'])
state = json.loads((root / '84/state.json').read_text())
enable = _testcapi.set_nomemory
disable = _testcapi.remove_mem_hooks
# Keep recursion below MySQL's default depth while producing 1200 real rows,
# above CPython 3.15's preallocated positive integers (0 through 1024).
sql = ('WITH RECURSIVE n AS (SELECT 1 AS i UNION ALL SELECT i+1 FROM n WHERE i<300) '
       'SELECT n.i FROM n CROSS JOIN (SELECT 1 AS copy_number UNION ALL SELECT 2 '
       'UNION ALL SELECT 3 UNION ALL SELECT 4) AS copies ORDER BY n.i')
with sqlaero.connect(host='127.0.0.1', port=int(state['port']), user='sqlaero',
                     password=state['test_password'], database='sqlaero_test',
                     ssl=sqlaero.SSL(ca_file=root / 'tls/ca.pem')) as connection:
    with connection.cursor() as cursor:
        if kind == 'execute':
            operation = partial(cursor.execute, sql)
        else:
            affected = cursor.execute(sql)
            assert affected == 1200
            operation = partial(getattr, cursor, kind)
        # Static cached integers cannot be made allocating by gc.collect().
        # The count above avoids that cache; also clear any thread-local integer
        # free-list leftovers before the one exact allocation fault.
        gc.collect()
        failure = None
        try:
            enable(0, 1)
            try:
                operation()
            finally:
                disable()
        except BaseException as error:
            failure = error
        assert type(failure) is MemoryError, type(failure)
        counts = cursor.rowcount, cursor.row_count, cursor.affected_rows, cursor.batch_row_count
        assert counts == (1200, 1200, 1200, 1200), counts
        fetched = cursor.fetchone()
        assert fetched == (1,)
        if kind == 'execute':
            try:
                cursor.nextset()
            except MemoryError:
                pass
            else:
                raise AssertionError('failed count publication must retain a failure boundary')
        else:
            next_result = cursor.nextset()
            assert next_result is None
        with connection.cursor() as other:
            affected = other.execute('SELECT 9')
            assert affected == 1
            fetched = other.fetchone()
            assert fetched == (9,)
'''.replace("KIND", repr(kind))
    result = subprocess.run([sys.executable, "-I", "-B", "-c", source], capture_output=True, text=True,
                            timeout=45, check=False)
    assert result.returncode == 0, result.stdout + result.stderr


@pytest.mark.parametrize(
    ("type_code", "collation", "encoding", "value", "kib"),
    [
        (253, 8, "cp1252", "€" * 9000, 50),
        (253, 28, "gbk", "中" * 4096, 37),
        (245, 8, "cp1252", "é" * 9000, 32),
        (245, 54, "utf-16-be", "a" * 8000, 39),
        (245, 255, "utf-8", "😀" * 4000, 39),
    ],
    ids=["single-byte", "multibyte", "json-expands", "json-contracts", "json-utf8"],
)
def test_decode_with_bounded_native_scratch(
    type_code: int, collation: int, encoding: str, value: str, kib: int,
) -> None:
    import socket
    from tests._support import loopback, wire

    # The wire bytes and decoded scratch coexist. Reserving one u32 per GBK
    # byte or four UTF-8 bytes per JSON source byte would exceed these limits.
    raw = (f'"{value}"' if type_code == 245 else value).encode(encoding)

    def script(peer: socket.socket) -> None:
        assert wire.request(peer) == b"\x03SELECT v"
        wire.send(peer, wire.rows([wire.column("v", type_code, collation)], [(raw,)]))
        assert wire.request(peer) == b"\x01"

    with loopback.connection(script, limit=kib * 1024) as db, db.cursor() as cur:
        cur.decode_json = True
        assert cur.execute("SELECT v") == 1
        assert cur.fetchone() == (value,)
        assert cur.fetchone() is None


def test_label_decode_retains_the_complete_name_under_quota() -> None:
    import socket
    from tests._support import loopback, wire

    name = "a" * 8192

    def script(peer: socket.socket) -> None:
        assert wire.request(peer) == b"\x03SELECT v"
        wire.send(peer, wire.rows([wire.column(name)], []))
        assert wire.request(peer) == b"\x01"

    with loopback.connection(script, limit=68 * 1024) as db, db.cursor() as cur:
        assert cur.execute("SELECT v") == 0
        item = cur.columns[0]
        assert item.name == name
        assert cur.columns[0].name is item.name


def test_single_byte_decode_quota_failure_keeps_the_row() -> None:
    import socket
    from sqlaero.errors import OperationalError
    from tests._support import loopback, wire

    def script(peer: socket.socket) -> None:
        assert wire.request(peer) == b"\x03SELECT v"
        wire.send(peer, wire.rows([wire.column("v", 253, 8)], [(b"x" * 9000,)]))
        assert wire.request(peer) == b"\x01"

    with loopback.connection(script, limit=32 * 1024) as db, db.cursor() as cur:
        assert cur.execute("SELECT v") == 1
        for _ in range(2):
            with pytest.raises(OperationalError) as caught:
                cur.fetchone()
            assert caught.value.code == 65538


@pytest.mark.parametrize(
    ("limit", "count", "width"),
    [(49152, 33, w) for w in (29800, 30000, 31000)]
    + [(98304, 65, w) for w in (62000, 62500, 63000)]
    # Tight ordinary pages and a projected page with a large funded frame.
    + [(24576, 40, 10824), (24576, 62, 4950), (32768, 95, 4331), (196608, 65, 160800)],
)
def test_wider_result_frame_preserves_the_buffered_prefix(
    limit: int, count: int, width: int,
) -> None:
    import socket
    from tests._support import loopback, wire

    values = [(b"x" * 256,)] * count + [(b"y" * width,)]
    column = wire.column("v", 252, 63)
    column = column[:-10] + (1 << 20).to_bytes(4, "little") + column[-6:]

    def script(peer: socket.socket) -> None:
        assert wire.request(peer) == b"\x03SELECT v"
        wire.send(peer, wire.packets([column], values))
        assert wire.request(peer) == b"\x01"

    with loopback.connection(script, limit=limit) as db, db.cursor() as cur:
        assert cur.execute("SELECT v") == count + 1
        assert cur.fetchall() == tuple(values)


@pytest.mark.parametrize(
    ("prefix", "count", "wide", "tail", "minimum"),
    [(b"a" * 256, 253 + 130, 42_000, 30_000, 185_000),
     (None, 8192 + 4500, 46_000, 34_000, 205_000)],
    ids=["payload", "null-fields"],
)
def test_second_page_projection_preserves_success_at_higher_limits(
    prefix: bytes | None, count: int, wide: int, tail: int, minimum: int,
) -> None:
    import socket
    from sqlaero.errors import OperationalError
    from tests._support import loopback, wire

    values = [(prefix,)] * count + [(b"b" * wide,), (b"c" * tail,)]
    column = wire.column("v", 15, 63)
    column = column[:-10] + wide.to_bytes(4, "little") + column[-6:]
    packets = wire.packets([column], values)

    def script(peer: socket.socket) -> None:
        assert wire.request(peer) == b"\x03SELECT v"
        wire.send(peer, packets)

    first_success = None
    for limit in range(minimum, minimum + 35_001, 1000):
        with loopback.connection(script, limit=limit) as db, db.cursor() as cur:
            try:
                received = cur.execute("SELECT v")
            except OperationalError as error:
                assert error.code == 65538
                assert first_success is None, (first_success, limit)
            else:
                assert received == len(values)
                assert cur.fetchall() == tuple(values)
                if first_success is None:
                    first_success = limit
    # The live rows fit even at the lower endpoint of each sweep.
    assert first_success == minimum


@pytest.mark.parametrize(
    ("prefix", "count", "next_value", "extra", "minimum"),
    [
        (b"a" * 256, 383, None, 4000, 190_000),
        (None, 8192 + 4500, b"a" * 256, 200, 220_000),
    ],
    ids=["payload-to-nulls", "nulls-to-payload"],
)
def test_mixed_rows_keep_the_wide_tail_at_higher_limits(
    prefix: bytes | None, count: int, next_value: bytes | None, extra: int, minimum: int,
) -> None:
    import socket
    from tests._support import loopback, wire

    values = [(prefix,)] * count + [(next_value,)] * extra + [(b"b" * 45_000,)]
    column = wire.column("v", 252, 63)
    column = column[:-10] + (1 << 20).to_bytes(4, "little") + column[-6:]
    packets = wire.packets([column], values)

    def script(peer: socket.socket) -> None:
        assert wire.request(peer) == b"\x03SELECT v"
        wire.send(peer, packets)

    for limit in range(minimum, minimum + 40_001, 1000):
        with loopback.connection(script, limit=limit) as db, db.cursor() as cur:
            assert cur.execute("SELECT v") == len(values), limit
            assert cur.fetchall() == tuple(values), limit


@pytest.mark.parametrize("second_page_values", [215, 220])
def test_zlib_input_pressure_keeps_the_projected_page(second_page_values: int) -> None:
    from random import Random
    import socket
    import zlib
    from sqlaero import Compression, connect
    from tests._support import loopback, wire

    def compressed_frame(sequence: int, raw: bytes) -> bytes:
        body = zlib.compress(raw)
        return (len(body).to_bytes(3, "little") + bytes([sequence])
                + len(raw).to_bytes(3, "little") + body)

    def command(peer: socket.socket) -> bytes:
        header = wire.read(peer, 7)
        assert header[3] == 0
        packet = wire.read(peer, int.from_bytes(header[:3], "little"))
        length = int.from_bytes(header[4:], "little")
        if length:
            packet = zlib.decompress(packet)
            assert len(packet) == length
        assert packet == wire.frame(0, packet[4:])
        return packet[4:]

    # Fill the second page's field slots just before a compressed block
    # whose input buffer competes with the live payload replacement.
    rng = Random(7)
    prefix = [(b"a" * 256,)] * (253 + second_page_values) + [(None,)] * (253 - second_page_values)
    middle = [(None,)] + [(rng.randbytes(100),) for _ in range(170)]
    values = prefix + middle + [(b"b" * 58_000,)]
    column = wire.column("v", 252, 63)
    column = column[:-10] + (1 << 20).to_bytes(4, "little") + column[-6:]
    packets = wire.packets([column], values)
    frames = [wire.frame(i % 256, packet) for i, packet in enumerate(packets, 1)]
    start = 2 + len(prefix)
    end = start + len(middle)
    blocks = [compressed_frame(i, b"".join(group)) for i, group in enumerate(
        (frames[:start], frames[start:end], frames[end:]), 1
    )]
    assert len(blocks[1]) - 7 >= 16 * 1024

    def script(peer: socket.socket) -> None:
        capabilities = 0x019EA200 | 0x00010000 | 0x20
        greeting = (
            b"\x0a8.4.0\x00\x01\x00\x00\x00abcdefgh\x00"
            + (capabilities & 0xffff).to_bytes(2, "little") + b"\xff\x02\x00"
            + (capabilities >> 16).to_bytes(2, "little")
            + b"\x15" + bytes(10) + b"ijklmnopqrst\x00caching_sha2_password\x00"
        )
        wire.send(peer, [greeting], first=0)
        assert int.from_bytes(wire.request(peer, seq=1)[:4], "little") & 0x20
        wire.send(peer, [wire.ok()], first=2)
        settings = (
            b"1", b"+00:00", b"", b"utf8mb4", b"utf8mb4", b"utf8mb4", b"utf8mb4_0900_ai_ci",
            b"30", b"60", b"28800", b"50", b"1048576", b"*", b"1", b"1",
        )
        for request, response in [
            (b"\x03SELECT @@SESSION.max_allowed_packet,DATABASE()",
             wire.rows([wire.column("packet"), wire.column("database")], [(b"1048576", None)])),
            (b"\x03SET SESSION ", [wire.ok()]),
            (b"\x03SELECT @@SESSION.autocommit,",
             wire.rows([wire.column(f"f{i}", 253, 255) for i in range(len(settings))], [settings])),
        ]:
            assert command(peer).startswith(request)
            raw = b"".join(wire.frame(i, packet) for i, packet in enumerate(response, 1))
            peer.sendall(compressed_frame(1, raw))
        assert command(peer) == b"\x03SELECT v"
        peer.sendall(b"".join(blocks))
        assert command(peer) == b"\x01"

    for limit in range(205_000, 220_001, 1000):
        with loopback.capture(script, raw=True) as options:
            config = options.replace(result_memory_limit=limit, compression=Compression(algorithms=("zlib",)))
            with connect(config) as db, db.cursor() as cur:
                assert cur.execute("SELECT v") == len(values), limit
                assert cur.fetchall() == tuple(values), limit
