"""Section 25 native quotas preserve recoverable streaming delivery positions."""

import asyncio
import zlib
from socket import socket

import pytest
from sqlaero import Compression, Connection, SSCursor, SSDictCursor, aconnect, connect
from tests._support import loopback, wire
from sqlaero.errors import OperationalError
from tests._support.mysql_env import live, requires_mysql
from tests._support.streaming import (
    ROWS, PAYLOAD_BYTES, RESULT_LIMIT, PACKET_LIMIT, expected_row, consume_small_batches,
    assert_one_execution, assert_resource_error,
)

StreamingCursor = SSCursor | SSDictCursor


def start_stream(connection: Connection, dictionary: bool, rows: int = ROWS) -> StreamingCursor:
    """Start one response whose individual rows fit the independent limits."""
    with connection.cursor() as setup:
        setup.execute("SET @a_resource_visits=0")
    cursor = connection.cursor(dict, streaming=True) if dictionary else connection.cursor(streaming=True)
    cursor.execute(
        f"WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM seq WHERE n<{rows}) "
        f"SELECT n AS ordinal,REPEAT('x',{PAYLOAD_BYTES}) AS payload,"
        "(@a_resource_visits:=@a_resource_visits+1) AS visits FROM seq ORDER BY n"
    )
    return cursor


@requires_mysql
@pytest.mark.parametrize("label", ["84", "97"])
@pytest.mark.parametrize("dictionary", [False, True])
def test_small_batches_fit_while_the_same_total_response_exceeds_the_result_limit(
    label: str, dictionary: bool,
) -> None:
    with live(label, result_memory_limit=RESULT_LIMIT,
              total_result_memory_limit=512 * 1024, max_received_packet=PACKET_LIMIT) as connection:
        cursor = start_stream(connection, dictionary)
        columns = cursor.columns
        consume_small_batches(cursor, dictionary)
        assert cursor.columns is columns and columns.names == ("ordinal", "payload", "visits")
        assert_one_execution(connection)
        cursor.close()


@requires_mysql
@pytest.mark.parametrize("label", ["84", "97"])
@pytest.mark.parametrize("dictionary", [False, True])
@pytest.mark.parametrize("operation", ["fetchall", "fetchmany"])
def test_native_accumulation_failure_keeps_the_original_start_for_explicit_smaller_fetch(
    label: str, dictionary: bool, operation: str,
) -> None:
    connection = live(label, result_memory_limit=RESULT_LIMIT,
                      total_result_memory_limit=512 * 1024, max_received_packet=PACKET_LIMIT)
    try:
        cursor = start_stream(connection, dictionary)
        columns = cursor.columns
        with pytest.raises(OperationalError) as failure:
            if operation == "fetchall":
                cursor.fetchall()
            else:
                cursor.fetchmany(ROWS)
        assert_resource_error(failure.value, RESULT_LIMIT)
        assert connection.closed is False, "individually fitting rows must retain a safe continuation"
        assert cursor.columns is columns
        assert cursor.scroll(0, mode="absolute") is None
        consume_small_batches(cursor, dictionary)
        assert_one_execution(connection)
        cursor.close()
    finally:
        connection.close()


@requires_mysql
@pytest.mark.parametrize("label", ["84", "97"])
@pytest.mark.parametrize("dictionary", [False, True])
def test_aggregate_pressure_keeps_the_other_result_until_its_owner_releases_it(
    label: str, dictionary: bool,
) -> None:
    aggregate_limit = 2 * 1024 * 1024
    aggregate_rows = ROWS
    # First prove the full response fits without another result owner. Its
    # own limit is deliberately higher so only the aggregate can bind here.
    with live(label, result_memory_limit=4 * 1024 * 1024,
              total_result_memory_limit=aggregate_limit, max_received_packet=1024 * 1024) as reference:
        baseline = start_stream(reference, dictionary, aggregate_rows)
        assert baseline.fetchall() == tuple(expected_row(index, dictionary)
                                            for index in range(1, aggregate_rows + 1))
        assert baseline.row_count == aggregate_rows
        assert_one_execution(reference, aggregate_rows)
        baseline.close()
    connection = live(label, result_memory_limit=4 * 1024 * 1024,
                      total_result_memory_limit=aggregate_limit, max_received_packet=1024 * 1024)
    try:
        held = connection.cursor()
        held.execute("SELECT REPEAT('h',819200) AS held")
        held_columns = held.columns
        second_held = connection.cursor()
        second_held.execute("SELECT REPEAT('i',819200) AS second_held")
        second_columns = second_held.columns
        cursor = start_stream(connection, dictionary, aggregate_rows)
        columns = cursor.columns
        with pytest.raises(OperationalError) as failure:
            cursor.fetchall()
        assert_resource_error(failure.value, aggregate_limit)
        assert "total result memory limit" in failure.value.message
        assert held.columns is held_columns and held.fetchone() == ("h" * 819200,)
        assert second_held.columns is second_columns and second_held.fetchone() == ("i" * 819200,)
        assert connection.closed is False, "aggregate pressure must preserve the bounded stream state"
        held.close()
        second_held.close()
        assert held_columns.names == ("held",) and second_columns.names == ("second_held",)
        assert cursor.columns is columns and cursor.scroll(0, mode="absolute") is None
        consume_small_batches(cursor, dictionary, aggregate_rows)
        assert_one_execution(connection, aggregate_rows)
        cursor.close()
    finally:
        connection.close()


@requires_mysql
@pytest.mark.parametrize("label", ["84", "97"])
@pytest.mark.parametrize("dictionary", [False, True])
def test_one_logical_message_over_the_packet_limit_cannot_resume_as_smaller_fetches(
    label: str, dictionary: bool,
) -> None:
    connection = live(label, max_received_packet=PACKET_LIMIT,
                      result_memory_limit=512 * 1024, total_result_memory_limit=1024 * 1024)
    try:
        cursor = connection.cursor(dict, streaming=True) if dictionary else connection.cursor(streaming=True)
        cursor.execute("SELECT 1 AS ordinal,REPEAT('z',32768) AS payload")
        columns = cursor.columns
        assert connection.max_received_packet == PACKET_LIMIT
        with pytest.raises(OperationalError) as failure:
            cursor.fetchone()
        assert_resource_error(failure.value, PACKET_LIMIT)
        assert "logical message" in failure.value.message
        assert connection.closed and cursor.row_count is None and cursor.batch_row_count is None
        assert cursor.columns is columns and columns.names == ("ordinal", "payload")
        with pytest.raises(OperationalError) as repeated:
            cursor.fetchmany(1)
        assert repeated.value.code == failure.value.code
    finally:
        connection.close()


@pytest.mark.parametrize(("width", "limit", "count"), [
    (32764, 128 << 10, 4),
    (32765, 128 << 10, 4),
    (32768, 128 << 10, 4),
    (65536, 256 << 10, 4),
    (65536, 320 << 10, 5),
])
def test_direct_frame_pressure_preserves_stream(width: int, limit: int, count: int) -> None:
    values = [(bytes([i]) * width,) for i in range(count)]

    def script(peer: socket) -> None:
        assert wire.request(peer) == b"\x03SELECT payload"
        wire.send(peer, wire.rows([wire.column("payload", 252)], values))
        assert wire.request(peer) == b"\x0e"
        wire.send(peer, [wire.ok()])
        assert wire.request(peer) == b"\x01"

    with loopback.connection(script, limit=limit) as connection:
        with connection.cursor(streaming=True) as cursor:
            cursor.execute("SELECT payload")
            columns = cursor.columns
            with pytest.raises(OperationalError) as failure:
                cursor.fetchall()
            assert_resource_error(failure.value, limit)
            assert not connection.closed and cursor.columns is columns
            cursor.scroll(0, mode="absolute")
            for expected in values:
                assert cursor.fetchone() == expected
            assert cursor.fetchone() is None and cursor.row_count == count
            assert connection.ping()


@pytest.mark.parametrize(("width", "count", "last", "limit"), [
    (24576, 3, 65536, 153239),
    (0, 8193, 131072, 225300),
])
@pytest.mark.parametrize("aggregate", [False, True])
@pytest.mark.parametrize("reverse", [False, True])
def test_buffered_frame_reclaims_prediction(
    width: int, count: int, last: int, limit: int, aggregate: bool, reverse: bool,
) -> None:
    values: list[tuple[bytes | None, ...]] = [(b"a" * width if width else None,)] * count
    values.append((b"z" * last,))
    if reverse:
        values.reverse()

    def script(peer: socket) -> None:
        for _ in range(2):
            assert wire.request(peer) == b"\x03SELECT payload"
            wire.send(peer, wire.rows([wire.column("payload", 252)], values))
        assert wire.request(peer) == b"\x01"

    with loopback.capture(script) as options:
        with connect(options.replace(result_memory_limit=1 << 20 if aggregate else limit,
                                     total_result_memory_limit=limit if aggregate else 1 << 20)) as conn:
            for _ in range(2):
                with conn.cursor() as cursor:
                    cursor.execute("SELECT payload")
                    assert cursor.fetchall() == tuple(values)


@pytest.mark.parametrize("dictionary", [False, True])
def test_loopback_aggregate_releases_two_owners(dictionary: bool) -> None:
    limit = 2 << 20
    packets = wire.rows(
        [wire.column("ordinal"), wire.column("payload", 253, 45), wire.column("visits")],
        [(str(i).encode(), b"x" * PAYLOAD_BYTES, str(i).encode()) for i in range(1, ROWS + 1)],
    )

    def script(peer: socket) -> None:
        assert wire.request(peer) == b"\x03SELECT reference"
        wire.send(peer, packets)
        for name in ("h", "i"):
            assert wire.request(peer) == b"\x03SELECT " + name.encode()
            wire.send(peer, wire.rows([wire.column(name, 253, 45)], [(name.encode() * 819200,)]))
        assert wire.request(peer) == b"\x03SELECT rows"
        wire.send(peer, packets)
        assert wire.request(peer) == b"\x0e"
        wire.send(peer, [wire.ok()])
        assert wire.request(peer) == b"\x01"

    with loopback.capture(script) as options:
        with connect(options.replace(result_memory_limit=4 << 20, total_result_memory_limit=limit,
                                     max_received_packet=1 << 20)) as conn:
            baseline = conn.cursor(dict, streaming=True) if dictionary else conn.cursor(streaming=True)
            baseline.execute("SELECT reference")
            assert baseline.fetchall() == tuple(expected_row(i, dictionary) for i in range(1, ROWS + 1))
            baseline.close()
            held = [conn.cursor(), conn.cursor()]
            for owner, name in zip(held, ("h", "i")):
                owner.execute("SELECT " + name)
            snapshots = [owner.columns for owner in held]
            cursor = conn.cursor(dict, streaming=True) if dictionary else conn.cursor(streaming=True)
            cursor.execute("SELECT rows")
            with pytest.raises(OperationalError) as failure:
                cursor.fetchall()
            assert_resource_error(failure.value, limit)
            assert "total result memory limit" in failure.value.message and not conn.closed
            for owner, columns, name in zip(held, snapshots, ("h", "i")):
                assert owner.columns is columns and owner.fetchone() == (name * 819200,)
                owner.close()
                assert columns.names == (name,)
            cursor.scroll(0, mode="absolute")
            consume_small_batches(cursor, dictionary)
            cursor.close()
            assert conn.ping()


def assert_terminal_limit(error: OperationalError, limit: int) -> None:
    assert_resource_error(error, limit)
    for note in getattr(error, "__notes__", ()):
        assert "retained" not in note and "preserved" not in note


@pytest.mark.parametrize("asynchronous", [False, True])
@pytest.mark.parametrize("operation", ["nextset", "close"])
@pytest.mark.parametrize("paused", [False, True])
@pytest.mark.parametrize("release", [False, True])
def test_discard_under_aggregate_pressure(
    asynchronous: bool, operation: str, paused: bool, release: bool,
) -> None:
    limit = 2 << 20
    sql = "SELECT payload; SELECT 1"
    first = (b"x" * 1000,)

    def script(peer: socket) -> None:
        for name in ("a", "b"):
            assert wire.request(peer) == b"\x03SELECT " + name.encode()
            wire.send(peer, wire.rows([wire.column(name, 252)], [(name.encode() * 950000,)]))
        assert wire.request(peer) == b"\x03" + sql.encode()
        rows = wire.rows([wire.column("payload", 252)], [first, (b"y" * 200000,)],
                         status=wire.AUTOCOMMIT | 8)
        wire.send(peer, rows + wire.rows([wire.column("n")], [(b"1",)]))
        if release:
            assert wire.request(peer) == b"\x0e"
            wire.send(peer, [wire.ok()])
            assert wire.request(peer) == b"\x01"

    async def run_async() -> None:
        async with aconnect(settings) as conn:
            owners = [conn.cursor(), conn.cursor()]
            for owner, name in zip(owners, ("a", "b")):
                await owner.execute("SELECT " + name)
            cursor = conn.cursor(streaming=True)
            await cursor.execute(sql)
            assert await cursor.fetchone() == first
            if paused:
                with pytest.raises(OperationalError) as failure:
                    await cursor.fetchone()
                assert_resource_error(failure.value, limit)
                assert not conn.closed
            if release:
                for owner in owners:
                    await owner.close()
                if operation == "nextset":
                    assert await cursor.nextset() is True
                    assert await cursor.fetchall() == ((1,),)
                await cursor.close()
                assert await conn.ping()
            else:
                with pytest.raises(OperationalError) as failure:
                    if operation == "nextset":
                        await cursor.nextset()
                    else:
                        await cursor.close()
                assert conn.closed
                assert_terminal_limit(failure.value, limit)

    with loopback.capture(script) as options:
        settings = options.replace(result_memory_limit=4 << 20, total_result_memory_limit=limit,
                                   max_received_packet=1 << 20, multi_statements=True)
        if asynchronous:
            asyncio.run(run_async())
            return
        with connect(settings) as conn:
            owners = [conn.cursor(), conn.cursor()]
            for owner, name in zip(owners, ("a", "b")):
                owner.execute("SELECT " + name)
            cursor = conn.cursor(streaming=True)
            cursor.execute(sql)
            assert cursor.fetchone() == first
            if paused:
                with pytest.raises(OperationalError) as failure:
                    cursor.fetchone()
                assert_resource_error(failure.value, limit)
                assert not conn.closed
            if release:
                for owner in owners:
                    owner.close()
                if operation == "nextset":
                    assert cursor.nextset() is True
                    assert cursor.fetchall() == ((1,),)
                cursor.close()
                assert conn.ping()
            else:
                with pytest.raises(OperationalError) as failure:
                    if operation == "nextset":
                        cursor.nextset()
                    else:
                        cursor.close()
                assert conn.closed
                assert_terminal_limit(failure.value, limit)


@pytest.mark.parametrize("asynchronous", [False, True])
@pytest.mark.parametrize("discard", [False, True])
def test_unreceivable_second_frame_retires_connection(asynchronous: bool, discard: bool) -> None:
    limit = 65536 if discard else 2 << 20
    width = 65500 if discard else 2600000
    first = (b"x" * 10,)

    def script(peer: socket) -> None:
        assert wire.request(peer) == b"\x03SELECT payload"
        try:
            wire.send(peer, wire.rows([wire.column("payload", 252)], [first, (b"y" * width,)]))
        except (BrokenPipeError, ConnectionResetError):
            # The client closes on the first body bytes, before the full row arrives.
            pass

    async def run_async() -> None:
        async with aconnect(settings) as conn:
            cursor = conn.cursor(streaming=True)
            await cursor.execute("SELECT payload")
            assert await cursor.fetchone() == first
            with pytest.raises(OperationalError) as failure:
                if discard:
                    await cursor.close()
                else:
                    await cursor.fetchone()
            assert conn.closed
            assert_terminal_limit(failure.value, limit)

    with loopback.capture(script) as options:
        settings = options.replace(result_memory_limit=limit if discard else 4 << 20,
                                   total_result_memory_limit=2 << 20, max_received_packet=4 << 20)
        if asynchronous:
            asyncio.run(run_async())
            return
        with connect(settings) as conn:
            cursor = conn.cursor(streaming=True)
            cursor.execute("SELECT payload")
            assert cursor.fetchone() == first
            with pytest.raises(OperationalError) as failure:
                if discard:
                    cursor.close()
                else:
                    cursor.fetchone()
            assert conn.closed
            assert_terminal_limit(failure.value, limit)


@pytest.mark.parametrize("asynchronous", [False, True])
@pytest.mark.parametrize("many", [False, True])
@pytest.mark.parametrize(("count", "width", "limit", "variant"), [
    (1, 2048, 32768, "cold"),
    (1, 2090, 32768, "cold"),
    (16, 2048, 32768, "cold"),
    (64, 2048, 32768, "wide"),
    (64, 2048, 65536, "long"),
    (16, 2048, 32768, "duplicates"),
    (16, 2048, 32768, "warm"),
    (1, 40000, 65536, "direct"),
])
def test_dict_delivers_first_row_after_accumulation_pause(
    asynchronous: bool, many: bool, count: int, width: int, limit: int, variant: str,
) -> None:
    names = [f"f{i}" + ("a" * 60 if variant == "long" else "") for i in range(count)]
    keys = names.copy()
    if variant == "duplicates":
        names[:5] = ["v", "v", "v.1", "same", "same"]
        keys[:5] = ["v.2", "v.3", "v.1", "t.same", "u.same"]
    columns = [wire.column(name, 253, 255) for name in names]
    if variant == "duplicates":
        columns[4] = columns[4].replace(b"\x01t", b"\x01u")
    values = [
        (f"{i:04}".encode() + b"x" * (4096 if variant == "wide" and i == 5 else width),
         *(str(j).encode() for j in range(1, count)))
        for i in range(48 if variant != "direct" else 4)
    ]
    expected = [dict(zip(keys, (cell.decode() for cell in row), strict=True)) for row in values]

    def script(peer: socket) -> None:
        assert wire.request(peer) == b"\x03SELECT payload"
        wire.send(peer, wire.rows(columns, values))
        assert wire.request(peer) == b"\x0e"
        wire.send(peer, [wire.ok()])
        assert wire.request(peer) == b"\x01"

    async def run_async() -> None:
        async with aconnect(settings) as conn, conn.cursor(dict, streaming=True) as cursor:
            await cursor.execute("SELECT payload")
            snapshot = cursor.columns
            if variant == "warm":
                assert snapshot.keys == tuple(keys)
            with pytest.raises(OperationalError) as failure:
                if many:
                    await cursor.fetchmany(100)
                else:
                    await cursor.fetchall()
            assert_resource_error(failure.value, limit)
            assert not conn.closed and cursor.columns is snapshot
            for item in expected:
                assert await cursor.fetchone() == item
            assert await cursor.fetchone() is None and cursor.row_count == len(expected)
            assert await conn.ping()

    with loopback.capture(script) as options:
        settings = options.replace(result_memory_limit=limit)
        if asynchronous:
            asyncio.run(run_async())
            return
        with connect(settings) as conn, conn.cursor(dict, streaming=True) as cursor:
            cursor.execute("SELECT payload")
            snapshot = cursor.columns
            if variant == "warm":
                assert snapshot.keys == tuple(keys)
            with pytest.raises(OperationalError) as failure:
                if many:
                    cursor.fetchmany(100)
                else:
                    cursor.fetchall()
            assert_resource_error(failure.value, limit)
            assert not conn.closed and cursor.columns is snapshot
            for item in expected:
                assert cursor.fetchone() == item
            assert cursor.fetchone() is None and cursor.row_count == len(expected)
            assert conn.ping()


@pytest.mark.parametrize("asynchronous", [False, True])
@pytest.mark.parametrize("action", ["empty", "close", "nextset", "scroll", "change", "latin1"])
def test_dict_key_work_waits_for_delivery(asynchronous: bool, action: str) -> None:
    from sqlaero.errors import NotSupportedError, SQLAeroErrorCode

    variable = wire.length(b"character_set_results") + wire.length(b"latin1")
    state = wire.length(b"\x00" + wire.length(variable))
    column = wire.column("z", 253, 255).replace(b"\x01z", b"\x01\xe9")

    def script(peer: socket) -> None:
        if action == "latin1":
            assert wire.request(peer) == b"\x03SET character_set_results=latin1"
            wire.send(peer, [wire.ok(0x4002) + state])
        assert wire.request(peer) == b"\x03SELECT payload"
        values = [] if action == "empty" else [(b"ascii",)]
        packets = wire.rows([column], values)
        if action == "change":
            packets[-1] = b"\xfe" + wire.ok(0x400a)[1:] + state
        elif action == "nextset":
            packets[-1] = b"\xfe" + wire.ok(10)[1:]
            packets.extend(wire.rows([wire.column("n")], [(b"2",)]))
        wire.send(peer, packets)
        if action != "change":
            assert wire.request(peer) == b"\x0e"
            wire.send(peer, [wire.ok()])
            assert wire.request(peer) == b"\x01"

    async def run_async() -> None:
        async with aconnect(settings) as conn:
            if action == "latin1":
                async with conn.cursor() as setup:
                    await setup.execute("SET character_set_results=latin1")
            cursor = conn.cursor(dict, streaming=True)
            await cursor.execute("SELECT payload")
            assert await cursor.fetchmany(0) == ()
            if action == "change":
                with pytest.raises(UnicodeDecodeError):
                    _ = cursor.columns.names
                with pytest.raises(NotSupportedError) as error:
                    await cursor.fetchall()
                assert error.value.code == SQLAeroErrorCode.UNSUPPORTED_CAPABILITY
                assert cursor.row_count == 1 and conn.closed
                return
            if action == "nextset":
                assert await cursor.nextset()
                assert await cursor.fetchall() == ({"n": 2},)
            elif action == "scroll":
                await cursor.scroll(1)
                assert await cursor.fetchone() is None
            elif action == "empty":
                assert await cursor.fetchall() == ()
            elif action == "latin1":
                assert await cursor.fetchall() == ({"é": "ascii"},)
            await cursor.close()
            assert await conn.ping()

    with loopback.capture(script) as options:
        settings = options.replace(multi_statements=True, result_memory_limit=32768)
        if asynchronous:
            asyncio.run(run_async())
            return
        with connect(settings) as conn:
            if action == "latin1":
                with conn.cursor() as setup:
                    setup.execute("SET character_set_results=latin1")
            cursor = conn.cursor(dict, streaming=True)
            cursor.execute("SELECT payload")
            assert cursor.fetchmany(0) == ()
            if action == "change":
                with pytest.raises(UnicodeDecodeError):
                    _ = cursor.columns.names
                with pytest.raises(NotSupportedError) as error:
                    cursor.fetchall()
                assert error.value.code == SQLAeroErrorCode.UNSUPPORTED_CAPABILITY
                assert cursor.row_count == 1 and conn.closed
                return
            if action == "nextset":
                assert cursor.nextset()
                assert cursor.fetchall() == ({"n": 2},)
            elif action == "scroll":
                cursor.scroll(1)
                assert cursor.fetchone() is None
            elif action == "empty":
                assert cursor.fetchall() == ()
            elif action == "latin1":
                assert cursor.fetchall() == ({"é": "ascii"},)
            cursor.close()
            assert conn.ping()


@pytest.mark.parametrize("asynchronous", [False, True])
@pytest.mark.parametrize(("width", "count", "limit"), [(61040, 1, 65536), (1, 1024, 32768)])
def test_dict_first_row_leaves_room_for_real_completion(
    asynchronous: bool, width: int, count: int, limit: int,
) -> None:
    payload = b"x" * width
    expected = ({"payload": payload},) * count

    def script(peer: socket) -> None:
        assert wire.request(peer) == b"\x03SELECT payload"
        wire.send(peer, wire.rows([wire.column("payload", 252)], [(payload,)] * count))
        assert wire.request(peer) == b"\x0e"
        wire.send(peer, [wire.ok()])
        assert wire.request(peer) == b"\x01"

    async def run_async() -> None:
        async with aconnect(settings) as conn, conn.cursor(dict, streaming=True) as cursor:
            await cursor.execute("SELECT payload")
            try:
                assert await cursor.fetchall() == expected
            except OperationalError as error:
                assert count == 1, "small rows must still accumulate in batches"
                assert_resource_error(error, limit)
                assert not conn.closed
                assert await cursor.fetchone() == expected[0]
            assert await cursor.fetchone() is None and cursor.row_count == count
            assert await conn.ping()

    with loopback.capture(script) as options:
        settings = options.replace(result_memory_limit=limit)
        if asynchronous:
            asyncio.run(run_async())
            return
        with connect(settings) as conn, conn.cursor(dict, streaming=True) as cursor:
            cursor.execute("SELECT payload")
            try:
                assert cursor.fetchall() == expected
            except OperationalError as error:
                assert count == 1, "small rows must still accumulate in batches"
                assert_resource_error(error, limit)
                assert not conn.closed
                assert cursor.fetchone() == expected[0]
            assert cursor.fetchone() is None and cursor.row_count == count
            assert conn.ping()


def compressed_request(peer: socket) -> bytes:
    """Read one short command at the start of a compressed exchange."""
    header = wire.read(peer, 7)
    assert header[3] == 0
    packet = wire.read(peer, int.from_bytes(header[:3], "little"))
    length = int.from_bytes(header[4:], "little")
    if length:
        packet = zlib.decompress(packet)
        assert len(packet) == length
    assert packet[3] == 0 and int.from_bytes(packet[:3], "little") == len(packet) - 4
    return packet[4:]


def compressed_response(peer: socket, packets: list[bytes]) -> None:
    raw = b"".join(wire.frame(i, packet) for i, packet in enumerate(packets, 1))
    compressed = zlib.compress(raw)
    peer.sendall(len(compressed).to_bytes(3, "little") + b"\x01" + len(raw).to_bytes(3, "little") + compressed)


def initialize_zlib(peer: socket) -> None:
    # Compression starts after authentication, before the session probes.
    capabilities = 0x019EA200 | 0x00010000 | 0x20
    greeting = (
        b"\x0a8.4.0\x00\x01\x00\x00\x00abcdefgh\x00"
        + (capabilities & 0xffff).to_bytes(2, "little") + b"\xff\x02\x00"
        + (capabilities >> 16).to_bytes(2, "little")
        + b"\x15" + bytes(10) + b"ijklmnopqrst\x00caching_sha2_password\x00"
    )
    wire.send(peer, [greeting], first=0)
    response = wire.request(peer, seq=1)
    assert int.from_bytes(response[:4], "little") & 0x20
    wire.send(peer, [wire.ok()], first=2)
    assert compressed_request(peer) == b"\x03SELECT @@SESSION.max_allowed_packet,DATABASE()"
    compressed_response(peer, wire.rows([wire.column("packet"), wire.column("database")], [(b"1048576", None)]))
    assert compressed_request(peer).startswith(b"\x03SET SESSION ")
    compressed_response(peer, [wire.ok()])
    assert compressed_request(peer).startswith(b"\x03SELECT @@SESSION.autocommit,")
    values = (
        b"1", b"+00:00", b"", b"utf8mb4", b"utf8mb4", b"utf8mb4", b"utf8mb4_0900_ai_ci",
        b"30", b"60", b"28800", b"50", b"1048576", b"*", b"1", b"1",
    )
    compressed_response(peer, wire.rows([wire.column(f"f{i}", 253, 255) for i in range(len(values))], [values]))


@pytest.mark.parametrize("asynchronous", [False, True])
@pytest.mark.parametrize("operation", ["fetchall", "fetchmany", "callproc"])
@pytest.mark.parametrize(("first", "width", "limit", "compressed", "aggregate"), [
    (None, 1990, 32768, False, False),
    (None, 2145, 32768, False, False),
    (b"hi", 2048, 31404, False, False),
    (None, 4096, 64 << 10, True, False),
    (None, 4096, 96 << 10, True, False),
    (None, 4096, 128 << 10, True, False),
    (None, 4096, 256 << 10, True, False),
    (None, 4096, 256 << 10, True, True),
])
def test_deferred_pause_precedes_new_dict_credit(
    asynchronous: bool, operation: str, first: bytes | None, width: int,
    limit: int, compressed: bool, aggregate: bool,
) -> None:
    call = operation == "callproc"
    values: list[tuple[bytes | None]] = [(first,)]
    values.extend((f"{i:04}".encode() + b"x" * width,) for i in range(1, 80 if compressed else 25))
    expected = [{"payload": None if value is None else value.decode()} for value, in values]

    def script(peer: socket) -> None:
        if compressed:
            initialize_zlib(peer)
        request = compressed_request if compressed else wire.request
        send = compressed_response if compressed else wire.send
        if aggregate:
            assert request(peer) == b"\x03SELECT held"
            send(peer, wire.rows([wire.column("held", 252)], [(b"h" * 100000,)]))
        assert request(peer) == (b"\x03CALL `pure`()" if call else b"\x03SELECT payload")
        packets = wire.rows([wire.column("payload", 253, 255)], values,
                            status=wire.AUTOCOMMIT | 8 if call else wire.AUTOCOMMIT)
        if call:
            packets.append(wire.ok())
        send(peer, packets)
        assert request(peer) == b"\x0e"
        send(peer, [wire.ok()])
        assert request(peer) == b"\x01"

    async def run_async() -> None:
        async with aconnect(settings) as conn, conn.cursor(dict, streaming=True) as cursor:
            owner = conn.cursor() if aggregate else None
            if owner is not None:
                await owner.execute("SELECT held")
            if call:
                await cursor.callproc("pure", ())
            else:
                await cursor.execute("SELECT payload")
            with pytest.raises(OperationalError) as failure:
                if operation == "fetchmany":
                    await cursor.fetchmany(len(values))
                else:
                    await cursor.fetchall()
            assert_resource_error(failure.value, limit)
            assert not conn.closed
            if owner is not None:
                await owner.close()
            if operation == "fetchmany":
                assert [row async for row in cursor] == expected
            else:
                for item in expected:
                    assert await cursor.fetchone() == item
            assert await cursor.fetchone() is None and cursor.row_count == len(values)
            if call:
                assert await cursor.nextset() is True
                assert await cursor.nextset() is None
            assert await conn.ping()

    with loopback.capture(script, raw=compressed) as options:
        settings = options.replace(
            result_memory_limit=1 << 20 if aggregate else limit,
            total_result_memory_limit=limit if aggregate else 2 << 20,
            compression=Compression(algorithms=("zlib",)) if compressed else None,
        )
        if asynchronous:
            asyncio.run(run_async())
            return
        with connect(settings) as conn, conn.cursor(dict, streaming=True) as cursor:
            owner = conn.cursor() if aggregate else None
            if owner is not None:
                owner.execute("SELECT held")
            if call:
                cursor.callproc("pure", ())
            else:
                cursor.execute("SELECT payload")
            with pytest.raises(OperationalError) as failure:
                if operation == "fetchmany":
                    cursor.fetchmany(len(values))
                else:
                    cursor.fetchall()
            assert_resource_error(failure.value, limit)
            assert not conn.closed
            if owner is not None:
                owner.close()
            if operation == "fetchmany":
                assert list(cursor) == expected
            else:
                for item in expected:
                    assert cursor.fetchone() == item
            assert cursor.fetchone() is None and cursor.row_count == len(values)
            if call:
                assert cursor.nextset() is True
                assert cursor.nextset() is None
            assert conn.ping()
