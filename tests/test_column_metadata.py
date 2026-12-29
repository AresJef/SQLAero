"""Immutable metadata, naming rules, and lazy cache contracts."""

# pyright: reportPrivateUsage=false


from collections.abc import Sequence
from typing import Any, cast

import pytest
from sqlaero import ColumnInfo, Columns
from sqlaero._sqlaero import _Rows, _rows_from_packets
from tests._support.wire import length, packets


def field(
    name: bytes = b"id", *, table: bytes = b"u", database: bytes = b"db",
    original_name: bytes = b"id", original_table: bytes = b"users",
    type_code: int = 3, collation_id: int = 63, flags: int = 0,
    column_length: int = 11, decimals: int = 0,
) -> bytes:
    labels = (b"def", database, table, original_table, name, original_name)
    return (
        b"".join(length(value) for value in labels) + b"\x0c"
        + collation_id.to_bytes(2, "little") + column_length.to_bytes(4, "little")
        + bytes([type_code]) + flags.to_bytes(2, "little") + bytes([decimals, 0, 0])
    )


def result(columns: Sequence[bytes], *, strict: bool = True) -> _Rows:
    return _rows_from_packets(packets(list(columns), []), decode_text_strict=strict)


@pytest.mark.parametrize(
    ("labels", "tables", "expected"),
    [
        (["id", "id"], ["u", "u"], ("id.1", "id.2")),
        (["id", "id"], ["u", "o"], ("u.id", "o.id")),
        (["id", "id", "id"], ["u", "o", "o"], ("u.id", "o.id.1", "o.id.2")),
        (["id", "id"], ["u", ""], ("u.id", "id")),
        (["id", "id", "id"], ["u", "u", ""], ("u.id.1", "u.id.2", "id")),
        (["x", "x"], ["", ""], ("x.1", "x.2")),
        (["id", "id", "id.1"], ["u", "u", ""], ("id.2", "id.3", "id.1")),
        (["id", "id", "u.id"], ["u", "o", ""], ("u.id.1", "o.id", "u.id")),
    ],
)
def test_native_unique_keys_and_exact_lookup(
    labels: list[str], tables: list[str], expected: tuple[str, ...],
) -> None:
    columns = result([
        field(label.encode(), table=table.encode())
        for label, table in zip(labels, tables, strict=True)
    ]).columns
    assert columns.names == tuple(labels)
    assert columns.keys == expected
    assert columns.names is columns.names
    assert columns.keys is columns.keys
    for index, key in enumerate(expected):
        assert columns[key] is columns[index]
        assert columns[index].key is columns.keys[index]
        assert columns[index].index == index
    with pytest.raises(KeyError):
        columns["missing"]


def test_item_slice_iteration_and_snapshot_lifetime() -> None:
    value = result([field(b"a"), field(b"b"), field(b"c")])
    columns = value.columns
    assert columns is value.columns
    assert isinstance(columns, Columns)
    assert isinstance(columns[0], ColumnInfo)
    import gc

    iterator = iter(columns)
    assert iter(iterator) is iterator
    assert gc.is_tracked(iterator)
    assert columns in gc.get_referents(iterator)
    assert next(iterator) is columns[0]
    assert tuple(columns) == columns[:]
    assert tuple(iterator) == columns[1:]
    with pytest.raises(StopIteration):
        next(iterator)
    detached = iter(result([field(b"kept")]).columns)
    gc.collect()
    assert next(detached).name == "kept"
    assert columns[-1] is columns[2]
    assert columns[::-1] == (columns[2], columns[1], columns[0])
    assert columns[99:] == ()
    for flag in (True, False):
        for key in (slice(flag, None), slice(None, flag), slice(None, None, flag)):
            with pytest.raises(TypeError):
                columns[key]

    class Offset:
        calls = 0

        def __index__(self) -> int:
            self.calls += 1
            return 1

    offset = Offset()
    with pytest.raises(TypeError):
        columns[slice(offset, True)]
    assert offset.calls == 0
    assert columns[slice(offset, None)] == (columns[1], columns[2])
    assert offset.calls == 1
    for index in (3, -4, 10**10000):
        with pytest.raises(IndexError):
            columns[index]
    with pytest.raises(ValueError):
        columns[::0]
    with pytest.raises(TypeError):
        cast(Any, columns)[1.5]
    saved = columns[0]
    description = value.description
    assert description is value.description
    value.close()
    del value
    assert columns.names == ("a", "b", "c")
    assert saved.name == "a"
    assert saved.name is saved.name
    assert description is not None and description[0] == ("a", 3, None, None, None, 0, True)
    with pytest.raises(AttributeError):
        setattr(saved, "name", "changed")
    with pytest.raises(AttributeError):
        setattr(columns, "names", ())


def test_key_preparation_is_not_required_for_position_or_name_access() -> None:
    value = result([field(b"first", table=b"\xff"), field(b"second")])
    columns = value.columns
    assert columns.names == ("first", "second")
    assert columns[0].name == "first"
    assert columns[:1] == (columns[0],)
    assert value.description is not None
    with pytest.raises(UnicodeDecodeError):
        _ = columns.keys
    assert columns[0].name == "first"


def test_surrogateescaped_names_preserve_exact_key_lookup() -> None:
    columns = result([field(b"bad\xff", table=b"")], strict=False).columns
    assert columns.names == ("bad\udcff",)
    assert columns.keys == columns.names
    assert columns["bad\udcff"] is columns[0]


@pytest.mark.parametrize('workers', [2, 4])
@pytest.mark.parametrize('width', [256, 512])
@pytest.mark.parametrize('closed', [False, True])
@pytest.mark.parametrize('duplicate', [False, True])
@pytest.mark.parametrize('entry', ['keys', 'column-key', 'lookup'])
def test_concurrent_cold_key_readers_reuse_one_complete_publication(
    workers: int, width: int, closed: bool, duplicate: bool, entry: str,
) -> None:
    from concurrent.futures import ThreadPoolExecutor
    from threading import Barrier

    names = [b'id'] * width if duplicate else [f'c{index}'.encode() for index in range(width)]
    first = 'id.1' if duplicate else 'c0'
    source = result([field(name) for name in names])
    columns = source.columns
    if closed:
        source.close()
    ready = Barrier(workers)

    def read(_index: int) -> object:
        ready.wait(timeout=5)
        if entry == 'keys':
            return columns.keys
        if entry == 'column-key':
            return columns[0].key
        return columns[first]

    with ThreadPoolExecutor(max_workers=workers) as executor:
        observed = list(executor.map(read, range(workers)))
    expected = tuple(f'id.{index + 1}' for index in range(width)) if duplicate else tuple(
        name.decode() for name in names)
    assert columns.keys == expected
    assert all(value is observed[0] for value in observed)
    if entry == 'keys':
        assert observed[0] is columns.keys
    elif entry == 'column-key':
        assert observed[0] is columns[0].key and observed[0] == first
    else:
        assert observed[0] is columns[0]
    assert source.closed is closed


def test_key_tuple_gc_reentry_reuses_complete_values() -> None:
    import dis
    import gc

    from tests._native_signal import NativeAlarm
    from types import FrameType

    # Free-threaded CPython can buffer allocations without triggering GC.
    # Collect explicitly only inside the cold getter, including its inline caches.
    label = b'id' * 8192
    source = result([field(label)] * 512)
    columns = source.columns
    observed: list[tuple[str, ...]] = []
    active = False
    fired = False
    code = test_key_tuple_gc_reentry_reuses_complete_values.__code__
    key_reads: set[int] = set()
    for instruction in dis.get_instructions(code):
        if instruction.opname == 'LOAD_ATTR' and instruction.argval == 'keys':
            key_reads.update(range(instruction.offset, instruction.end_offset, 2))

    def observe(phase: str, _info: dict[str, int]) -> None:
        if active and fired and phase == 'start' and not observed:
            observed.append(columns.keys)

    def on_signal(_number: int, frame: FrameType | None) -> None:
        nonlocal fired
        if (not active or fired or frame is None or frame.f_code is not code
                or frame.f_lasti not in key_reads):
            return
        fired = True
        alarm.cancel()
        pressure: list[list[int]] = [[] for _ in range(32)]
        assert len(pressure) == 32
        gc.collect()

    alarm = NativeAlarm(on_signal)
    enabled = gc.isenabled()
    old = gc.get_threshold()
    gc.collect()
    gc.callbacks.append(observe)
    try:
        gc.disable()
        alarm.start(0.001, 0.001, wait_ready=True)
        active = True
        keys = columns.keys
        active = False
        assert fired
        assert len(observed) == 1
        assert observed[0] is keys
    finally:
        active = False
        alarm.close()
        gc.callbacks.remove(observe)
        gc.set_threshold(*old)
        if enabled:
            gc.enable()
        else:
            gc.disable()
    assert columns.keys is keys
    assert len(keys) == 512
    name = label.decode()
    assert keys[0] == name + '.1' and keys[-1] == name + '.512'
    for index, key in enumerate(keys, start=1):
        assert key == f'{name}.{index}'


@pytest.mark.parametrize('interrupt', [False, True])
def test_cold_key_preparation_survives_signal_reentry_or_interruption(interrupt: bool) -> None:
    import dis
    from types import FrameType
    from tests._native_signal import NativeAlarm

    # Real-format metadata stresses the existing progress boundary; this is a
    # private malformed-server robustness fixture, not a legal SQL alias claim.
    label = b'x' * 16384
    source = result([field(label)] * 512)
    columns = source.columns
    entered = False
    observed: list[tuple[str, ...]] = []
    original = KeyboardInterrupt('original metadata preparation interruption')
    code = test_cold_key_preparation_survives_signal_reentry_or_interruption.__code__
    key_reads: set[int] = set()
    for instruction in dis.get_instructions(code):
        if instruction.opname == 'LOAD_ATTR' and instruction.argval == 'keys':
            key_reads.update(range(instruction.offset, instruction.end_offset, 2))

    def on_signal(_number: int, frame: FrameType | None) -> None:
        nonlocal entered
        # Accept one delivery only while the caller is actually in the native
        # getter, including its inline-cache instruction span. Queued console
        # events before/after that call must not escape the expected exception.
        if (not entered or frame is None or frame.f_code is not code
                or frame.f_lasti not in key_reads):
            return
        entered = False
        alarm.cancel()
        if interrupt:
            raise original
        observed.append(columns.keys)

    alarm = NativeAlarm(on_signal)
    try:
        alarm.start(0.001, 0.001, wait_ready=True)
        if interrupt:
            with pytest.raises(KeyboardInterrupt) as caught:
                entered = True
                _ = columns.keys
            assert caught.value is original
        else:
            entered = True
            keys = columns.keys
            assert observed and all(value is keys for value in observed)
    finally:
        entered = False
        alarm.close()
    keys = columns.keys
    assert keys is columns.keys
    assert keys[0] == 'x' * 16384 + '.1' and keys[-1] == 'x' * 16384 + '.512'


def test_optional_flags_types_numeric_facts_and_description() -> None:
    value = result([
        field(b"price", type_code=246, flags=1 | 32 | 64 | 512 | 2 | 4 | 8,
              column_length=11, decimals=2),
        field(b"moment", type_code=12, decimals=6),
        field(b"binary", type_code=253),
        field(b"text", type_code=253, collation_id=46),
        field(b"enum", type_code=254, flags=256),
        field(b"set", type_code=254, flags=2048),
        field(b"future", type_code=241, collation_id=65000),
        field(b"expression", table=b"", database=b"", original_name=b"", original_table=b""),
    ])
    columns = value.columns
    price = columns[0]
    assert (price.precision, price.scale, price.is_unsigned, price.is_zerofill) == (10, 2, True, True)
    assert price.type_name == "NEWDECIMAL"
    assert price.catalog == "def"
    assert price.original_name == "id" and price.original_table == "users"
    assert price.table == "u" and price.database == "db"
    assert not price.is_nullable
    assert price.is_auto_increment and price.is_primary_key_part
    assert price.is_unique_key_part and price.is_non_unique_key_part
    assert price.column_length == 11 and price.decimals == 2
    assert columns[1].fractional_seconds_precision == 6
    assert columns[2].is_binary_string
    assert not columns[3].is_binary_string
    assert columns[3].charset_name == "utf8mb4"
    assert columns[3].collation_name == "utf8mb4_bin"
    assert columns[4].is_enum and not columns[4].is_binary_string
    assert columns[5].is_set and not columns[5].is_binary_string
    assert columns[6].type_code == 241 and columns[6].type_name is None
    assert columns[6].collation_id == 65000
    assert columns[6].charset_name is None and columns[6].collation_name is None
    assert columns[7].table is None and columns[7].database is None
    assert columns[7].original_name is None and columns[7].original_table is None
    assert value.description is not None
    assert value.description[0] == ("price", 246, None, None, 10, 2, False)
    assert Columns.names.__doc__ and ColumnInfo.precision.__doc__


def test_no_row_result_has_empty_columns_but_zero_rows_keep_real_description() -> None:
    empty = _rows_from_packets([b"\x00\x00\x00\x02\x00\x00\x00"])
    assert empty.description is None
    columns = empty.columns
    assert columns is empty.columns
    assert columns.names == columns.keys == ()
    assert tuple(columns) == () and columns[:] == ()
    with pytest.raises(IndexError):
        columns[0]
    with pytest.raises(KeyError):
        columns[""]
    rows = result([field()])
    assert rows.description is not None
    assert len(rows.columns) == 1
    for cls in (Columns, ColumnInfo):
        with pytest.raises(TypeError):
            cls()  # pyright: ignore[reportCallIssue] -- intentional invalid construction


def test_fixed_seed_access_order_reuses_objects_and_preserves_old_metadata() -> None:
    import random
    seed = 20261026
    generator = random.Random(seed)
    value = result([field(b'id', table=b'u'), field(b'id', table=b'o'), field(b'label', table=b'')])
    columns = value.columns
    names = ('id', 'id', 'label')
    keys = ('u.id', 'o.id', 'label')
    for step in range(64):
        position = generator.randrange(3)
        operation = generator.randrange(5)
        if operation == 0:
            assert columns.names == names, (seed, step, operation)
        elif operation == 1:
            assert columns.keys == keys, (seed, step, operation)
        elif operation == 2:
            assert columns[position] is columns[keys[position]], (seed, step, operation)
        elif operation == 3:
            assert columns[position - 3] is columns[position], (seed, step, operation)
        else:
            assert tuple(item.name for item in columns[position:]) == names[position:], (seed, step, operation)
    retained = columns[0]
    value.close()
    assert columns.keys == keys and retained is columns['u.id'] and retained.name == 'id'


def test_cold_reverse_slice_preserves_wide_column_and_text_identity() -> None:
    width = 1024
    source = result([field(f"field_{i}".encode(), flags=527) for i in range(width)])
    columns = source.columns
    reverse = columns[::-1]
    names = columns.names
    description = source.description
    assert description is not None and description is source.description
    keys = columns.keys
    source.close()
    for index, item in enumerate(reversed(reverse)):
        assert item is columns[index] is columns[keys[index]]
        assert item.index == index
        assert item.name is names[index] is description[index][0]
        assert item.key is keys[index]
        assert item.table is item.table and item.type_name is item.type_name
        assert item.is_nullable is False and item.is_auto_increment is True
        assert item.is_primary_key_part and item.is_unique_key_part and item.is_non_unique_key_part
        assert item.flags == 527


def test_column_lookup_rejects_bool_and_uses_base_string_keys() -> None:
    class Key(str):
        def __str__(self) -> str:
            raise AssertionError("key conversion")

        def __hash__(self) -> int:
            raise AssertionError("key hashing")

    valid = result([field(b"a")]).columns
    assert valid[Key("a")] is valid[0]
    with pytest.raises(KeyError) as missing:
        valid[Key("absent")]
    assert type(missing.value.args[0]) is str and missing.value.args == ("absent",)
    columns = result([field(b"a", table=b"\xff"), field(b"b")]).columns
    for key in (True, False):
        with pytest.raises(TypeError):
            columns[key]
    with pytest.raises(UnicodeDecodeError):
        columns[Key("a")]
    assert columns[1].name == "b"
    with pytest.raises(UnicodeDecodeError):
        _ = columns.keys


@pytest.mark.parametrize(("width", "kib"), [(128, 48), (128, 64), (1024, 320), (1024, 384), (1024, 512)])
def test_sparse_metadata_under_result_limit(width: int, kib: int) -> None:
    import socket
    from tests._support.loopback import connection as _connection
    from tests._support.wire import request as _request, rows as _rows, send as _send

    names = tuple(f"f{i}" for i in range(width))
    sql = "SELECT " + ",".join(f"1 AS {name}" for name in names) + " WHERE 0"
    fields = [
        field(name.encode(), table=b"", database=b"", original_table=b"", original_name=b"",
              column_length=1, flags=129)
        for name in names
    ]

    def script(peer: socket.socket) -> None:
        for _ in range(2):
            assert _request(peer) == b"\x03" + sql.encode()
            _send(peer, _rows(fields, []))
        assert _request(peer) == b"\x01"

    with _connection(script, limit=kib * 1024) as connection, connection.cursor() as cur:
        assert cur.execute(sql) == 0
        last = cur.columns[-1]
        assert last.index == width - 1 and last.is_nullable is False
        assert last.name == names[-1]
        assert cur.columns.names == names
        assert cur.columns.names[-1] is last.name
        description = cur.description
        assert description is not None and description[-1][0] is last.name
        # Repeat with the same per-result quota and a cold item cache.
        assert cur.execute(sql) == 0
        reverse = cur.columns[::-1]
        assert reverse[0] is cur.columns[-1] and reverse[-1] is cur.columns[0]
        assert reverse[0].name == last.name and reverse[0] is not last
        assert last.name is description[-1][0]


@pytest.mark.parametrize("number", [256, 257])
def test_metadata_integer_identity_boundary(number: int) -> None:
    columns = result([field(type_code=253, flags=number, collation_id=number,
                            column_length=number)] * (number + 1)).columns
    item = columns[number]
    for attr in ("index", "column_length", "collation_id", "flags"):
        first = getattr(item, attr)
        assert first == number and first is getattr(item, attr)
    # DECIMAL precision is validated by the core and cannot exceed 65.
    decimal = result([field(type_code=246, column_length=size) for size in (66, 257, 258)]).columns
    assert decimal[0].precision == 65 and decimal[0].precision is decimal[0].precision
    assert decimal[1].precision is None and decimal[2].precision is None


def test_concurrent_cold_large_integer_and_metadata_identity() -> None:
    from concurrent.futures import ThreadPoolExecutor
    from threading import Barrier

    source = result([field(f"f{i}".encode(), type_code=253, flags=512,
                           collation_id=309, column_length=4096) for i in range(1024)])
    columns = source.columns
    ready = Barrier(8)

    def read(worker: int) -> tuple[object, ...]:
        ready.wait(timeout=5)
        if worker % 3 == 0:
            item = columns[::-1][123]
        elif worker % 3 == 1:
            item = columns["f900"]
        else:
            item = columns[900]
        ready.wait(timeout=5)
        return (item.index, item.column_length, item.collation_id, item.flags, item.precision,
                item, item.key, item.name, item.table, item.type_name, columns.keys,
                columns.names, source.description)

    with ThreadPoolExecutor(max_workers=8) as executor:
        results = list(executor.map(read, range(8)))
    assert results[0][:5] == (900, 4096, 309, 512, None)
    for group in zip(*results, strict=True):
        assert all(value is group[0] for value in group)
