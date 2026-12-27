"""Complete VALUES blocks from the same production lexical and value paths."""

# pyright: reportPrivateUsage=false

from datetime import datetime, timedelta, tzinfo
import subprocess

import pytest
from sqlaero import CustomEscape, _sqlaero
from sqlaero._sqlaero import OperationalError, ProgrammingError
from tests._support.mysql_env import requires_mysql
from tools.mysql_fixture import mysql_command


def test_scalar_batch_custom_escape_preserves_callback_identity_and_reentry() -> None:
    first, second = object(), object()
    calls: list[object] = []

    def convert(value: object) -> str:
        calls.append(value)
        result = _sqlaero._bind_sql("SELECT %s", (11 if value is first else 29,))
        return result[0].removeprefix(b"\x03SELECT ").decode("ascii")

    rows = [CustomEscape(first, convert), CustomEscape(second, convert)]
    assert _sqlaero._bind_sql("INSERT INTO t VALUES (%s)", rows, many=True) == [
        b"\x03INSERT INTO t VALUES (11),(29)",
    ]
    assert calls == [first, second]


@pytest.mark.parametrize("sql", [
    "INSERT INTO t VALUES (%s,%s)",
    "INSERT LOW_PRIORITY IGNORE INTO `db`.`t` (`x`,`y`) VALUE (%s,%s)",
    "REPLACE DELAYED t(x,y) VALUES (%s,%s)",
])
def test_approved_headers_merge_complete_rows(sql: str) -> None:
    expected = sql.replace("(%s,%s)", "(1,'A'),(2,'B')").encode()
    assert _sqlaero._bind_sql(sql, [(1, "A"), (2, "B")], many=True) == [b"\x03" + expected]


def test_fixed_suffix_is_preserved_once_per_complete_request() -> None:
    sql = "INSERT t VALUES (%s,%s) AS new(x,y) ON DUPLICATE KEY UPDATE y=CONCAT(new.y,'VALUES(%s)'),x=10%%3; # tail"
    prefix = b"\x03INSERT t VALUES "
    suffix = b" AS new(x,y) ON DUPLICATE KEY UPDATE y=CONCAT(new.y,'VALUES(%s)'),x=10%3; # tail"
    rows = [(1, "A"), (2, "B"), (3, "C")]
    limit = len(prefix + b"(1,'A'),(2,'B')" + suffix)
    assert _sqlaero._bind_sql(sql, rows, many=True, limit=limit) == [
        prefix + b"(1,'A'),(2,'B')" + suffix,
        prefix + b"(3,'C')" + suffix,
    ]


@pytest.mark.parametrize(("sql", "args", "expected"), [
    ("INSERT t VALUES (%s) ON DUPLICATE KEY UPDATE x=%s", [(1, 7), (2, 8)], [b"\x03INSERT t VALUES (1) ON DUPLICATE KEY UPDATE x=7", b"\x03INSERT t VALUES (2) ON DUPLICATE KEY UPDATE x=8"]),
])
def test_outside_merge_scope_keeps_ordinary_per_row_binding(sql: str, args: object, expected: list[bytes]) -> None:
    assert _sqlaero._bind_sql(sql, args, many=True) == expected


def test_whole_rows_merge_when_proven_by_the_value_writer() -> None:
    sql = "INSERT t VALUES %s"
    assert _sqlaero._bind_sql(sql, [(1, "A"), (2, "B")], many=True, itemize=False) == [
        b"\x03INSERT t VALUES (1,'A'),(2,'B')",
    ]


def test_fixed_numeric_literal_and_parameter_are_now_in_approved_merge_scope() -> None:
    assert _sqlaero._bind_sql("INSERT t VALUES (1,%s)", [7, 8], many=True) == [
        b"\x03INSERT t VALUES (1,7),(1,8)",
    ]


def test_hard_bound_uses_encoded_and_escaped_complete_bytes() -> None:
    sql = "INSERT t VALUES (%s)"
    expected = b"\x03INSERT t VALUES ('" + "中文".encode() + b"\\\'')"
    assert _sqlaero._bind_sql(sql, ["中文'"], many=True, limit=len(expected)) == [expected]
    with pytest.raises(OperationalError):
        _sqlaero._bind_sql(sql, ["中文'"], many=True, limit=len(expected) - 1)
    assert _sqlaero._bind_sql("INSERT t () VALUES ()", [(), ()], many=True) == [b"\x03INSERT t () VALUES (),()"]
    with pytest.raises(ProgrammingError):
        _sqlaero._bind_sql(sql, [], many=True)


class CountingZone(tzinfo):
    """Record observable conversion calls at a normal block boundary."""

    def __init__(self) -> None:
        self.calls = 0

    def utcoffset(self, dt: datetime | None) -> timedelta:
        self.calls += 1
        return timedelta(hours=1)


def test_normal_rollover_reuses_the_encoded_row_without_timezone_callbacks() -> None:
    zone = CountingZone()
    date = datetime(2024, 1, 2, 3, 4, 5, tzinfo=zone)
    expected = b"\x03INSERT t VALUES ('2024-01-02 02:04:05')"
    assert _sqlaero._bind_sql("INSERT t VALUES (%s)", [date, date, date], many=True, limit=len(expected)) == [expected] * 3
    assert zone.calls == 3


def test_binary_rows_preserve_complete_contents_across_exact_limit_rollover() -> None:
    source = bytes(range(256)) * 1025
    literal = b"CAST(X'" + source.hex().upper().encode("ascii") + b"' AS BINARY)"
    request = b"\x03INSERT t VALUES (" + literal + b")"
    assert _sqlaero._bind_sql("INSERT t VALUES (%s)", [source, source, source], many=True,
                             limit=len(request)) == [request] * 3


def test_later_bad_row_aborts_the_probe_instead_of_returning_a_success_prefix() -> None:
    with pytest.raises(TypeError):
        _sqlaero._bind_sql("INSERT t VALUES (%s)", [1, 2, object()], many=True)


@requires_mysql
@pytest.mark.parametrize("label", ["84", "97"])
def test_native_mysql_executes_merged_rows_and_reports_actual_counts(label: str) -> None:
    statements = [b"CREATE TEMPORARY TABLE sqlaero_batch (id INT PRIMARY KEY, name VARCHAR(100));"]
    statements.extend(request[1:] + b";" for request in _sqlaero._bind_sql(
        "INSERT LOW_PRIORITY IGNORE INTO sqlaero_batch(id,name) VALUES (%s,%s)",
        [(1, "Ada"), (2, "Lin"), (3, "中文'\\")], many=True,
    ))
    statements.append(b"SELECT ROW_COUNT();")
    statements.extend(request[1:] + b";" for request in _sqlaero._bind_sql(
        "INSERT INTO sqlaero_batch(id,name) VALUES (%s,%s) AS new(x,y) ON DUPLICATE KEY UPDATE name=new.y",
        [(1, "NEW"), (2, "NEXT")], many=True,
    ))
    statements.append(b"SELECT ROW_COUNT();")
    statements.extend(request[1:] + b";" for request in _sqlaero._bind_sql(
        "REPLACE INTO sqlaero_batch(id,name) VALUE (%s,%s)", [(1, "A"), (2, "B")], many=True,
    ))
    statements.extend([b"SELECT ROW_COUNT();", b"SELECT id,HEX(name) FROM sqlaero_batch ORDER BY id;"])
    result = subprocess.run(mysql_command(label) + ["--default-character-set=utf8mb4", "sqlaero_test"],
                            input=b"\n".join(statements), timeout=30, capture_output=True, check=False)
    assert result.returncode == 0, result.stderr.decode(errors="replace")
    expected = ["3", "4", "4", "1\t41", "2\t42", "3\t" + "中文'\\".encode().hex().upper()]
    assert result.stdout.decode().splitlines() == expected


def test_root_and_child_strategies_survive_packet_rollover() -> None:
    sql = "INSERT t VALUES (%s)"
    expected = [b"\x03INSERT t VALUES (1)", b"\x03INSERT t VALUES (2)"]
    assert _sqlaero._bind_sql(sql, 1) == expected[:1]
    for rows in ([1, 2], [(1,), (2,)]):
        assert _sqlaero._bind_sql(sql, rows, many=True, limit=len(expected[0])) == expected
    for empty in (list[int](), ()):
        assert _sqlaero._bind_sql("SELECT 1", empty, many=True) == [b"\x03SELECT 1"]


@pytest.mark.optional_provider
def test_numpy_rows_survive_packet_rollover() -> None:
    np = pytest.importorskip("numpy")
    expected = [b"\x03INSERT t VALUES (1)", b"\x03INSERT t VALUES (2)"]
    assert _sqlaero._bind_sql("INSERT t VALUES (%s)", np.array([[1], [2]]),
                              many=True, limit=len(expected[0])) == expected
    assert _sqlaero._bind_sql("SELECT 1", np.empty((0, 2)), many=True) == [b"\x03SELECT 1"]


def test_async_cursor_rechecks_virtual_registration_after_a_synchronous_root() -> None:
    import asyncio
    from abc import ABCMeta
    from collections.abc import AsyncIterable
    import gc

    from sqlaero import ConnectOptions, aconnect
    from tests._support.commands import quit_only
    from tests._support.loopback import capture

    class Rows(list[int]):
        pass

    async def run(settings: ConnectOptions) -> None:
        async with aconnect(settings) as connection:
            cursor = connection.cursor()
            data = Rows([7])
            sql = "SELECT %s"
            assert cursor.mogrify(sql, data) == "SELECT 7"
            assert isinstance(AsyncIterable, ABCMeta)
            AsyncIterable.register(Rows)
            with pytest.raises(TypeError):
                cursor.mogrify(sql, data)
            with pytest.raises(TypeError):
                await cursor.execute(sql, data)
            assert cursor.mogrify(sql, [8]) == "SELECT 8"
            registry = getattr(_sqlaero, "_scalar_types")
            assert sum(item is AsyncIterable for item in gc.get_referents(registry)) == 1

    with capture(quit_only) as settings:
        asyncio.run(run(settings))


@pytest.mark.internal_probe
def test_batch_inherited_async_slot_precedes_abc_and_descriptor_callbacks(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    from collections.abc import AsyncIterable, AsyncIterator

    calls: list[str] = []

    class Descriptor:
        def __get__(self, instance: object, owner: type[object]) -> object:
            calls.append("descriptor")
            raise AssertionError

    class Base(list[int]):
        __aiter__ = Descriptor()

    class Rows(Base):
        pass

    class GuardedType(type):
        def __getattribute__(cls, name: str) -> object:
            if name in {"__mro__", "__dict__", "__aiter__"}:
                calls.append(name)
                raise AssertionError(name)
            return super().__getattribute__(name)

    class GuardedRows(Base, metaclass=GuardedType):
        pass

    class Direct(AsyncIterable[int]):
        async def __aiter__(self) -> AsyncIterator[int]:
            yield 1

    class Synchronous(list[int]):
        pass

    failure = RuntimeError("subclass hook")

    def hook(cls: type[object], candidate: type[object]) -> bool:
        calls.append("subclass")
        raise failure

    monkeypatch.setattr(AsyncIterable, "__subclasshook__", classmethod(hook))
    batch = getattr(_sqlaero, "_AsyncBatch")
    registry = getattr(_sqlaero, "_scalar_types")

    class Index:
        def __index__(self) -> int:
            calls.append("index")
            raise LookupError

    for root in (Rows([1]), GuardedRows([1]), Direct(), Direct().__aiter__()):
        for flags in ((True, False, Index()), (1, False, 5000), (True, 1, 5000)):
            with pytest.raises(TypeError, match="AsyncIterable"):
                batch(registry, "SELECT %s", root, *flags)
        with pytest.raises(TypeError):
            batch(registry, "SELECT %s", root, True, False, 5000)
    for flags in ((True, False, Index()), (1, False, 5000), (True, 1, 5000)):
        with pytest.raises(TypeError):
            batch(registry, "SELECT %s", Synchronous([1]), *flags)
    assert calls == []
    with pytest.raises(RuntimeError) as caught:
        batch(registry, "SELECT %s", Synchronous([1]), True, False, 5000)
    assert caught.value is failure
    assert calls == ["subclass"]
    with pytest.raises(TypeError, match="AsyncIterable"):
        _sqlaero._bind_sql("SELECT %s", Rows([1]), many=True)
    assert calls == ["subclass"]
    monkeypatch.undo()
    assert _sqlaero._bind_sql("SELECT %s", [1], many=True) == [b"\x03SELECT 1"]


@pytest.mark.parametrize("mode", ["own", "masked", "inherited", "dynamic"])
@pytest.mark.parametrize("probe", [False, pytest.param(True, marks=pytest.mark.internal_probe)])
def test_disabled_async_iteration_keeps_synchronous_rows(mode: str, probe: bool) -> None:
    import asyncio
    from collections.abc import AsyncIterable, AsyncIterator, Callable

    from sqlaero import ConnectOptions, aconnect
    from tests._support.commands import quit_only
    from tests._support.loopback import capture

    class Dual(list[int]):
        async def __aiter__(self) -> AsyncIterator[int]:
            for item in self:
                yield item

    class Rows(list[int]):
        __aiter__ = None

    class Inherited(Rows):
        pass

    class SyncOnly(Dual):
        pass

    class Dynamic(Dual):
        pass

    setattr(SyncOnly, "__aiter__", None)
    sql = "SELECT %s"

    def check(bind: Callable[[list[int]], None]) -> None:
        if mode == "dynamic":
            data = Dynamic([7])
            with pytest.raises(TypeError):
                bind(data)
            setattr(Dynamic, "__aiter__", None)
            bind(data)
            delattr(Dynamic, "__aiter__")
            with pytest.raises(TypeError):
                bind(data)
            return
        cls = {"own": Rows, "masked": SyncOnly, "inherited": Inherited}[mode]
        assert not issubclass(cls, AsyncIterable)
        bind(cls([7]))

    if probe:
        batch = getattr(_sqlaero, "_AsyncBatch")
        registry = getattr(_sqlaero, "_scalar_types")

        def plan(rows: list[int]) -> None:
            requests = batch(registry, sql, rows, False, False, 5000)
            assert requests.next("utf8mb4", 1024, False, False) is not None
            assert requests.next("utf8mb4", 1024, False, False) is None

        check(plan)
        return

    async def run(settings: ConnectOptions) -> None:
        async with aconnect(settings) as connection:
            cursor = connection.cursor()

            def preview(rows: list[int]) -> None:
                assert cursor.mogrify(sql, rows) == "SELECT 7"

            check(preview)

    with capture(quit_only) as settings:
        asyncio.run(run(settings))


def test_async_iterable_export_is_read_on_every_root() -> None:
    import asyncio
    import collections.abc as module
    import gc
    from typing import Any

    from sqlaero import ConnectOptions, aconnect
    from tests._support.commands import quit_only
    from tests._support.loopback import capture

    namespace: dict[Any, Any] = module.__dict__
    original = module.AsyncIterable
    registry = getattr(_sqlaero, "_scalar_types")
    calls: list[type[object]] = []

    class Meta(type):
        def __subclasscheck__(cls, candidate: type[object]) -> bool:
            calls.append(candidate)
            namespace["AsyncIterable"] = original
            return True

    class Alternate(metaclass=Meta):
        pass

    async def run(settings: ConnectOptions) -> None:
        async with aconnect(settings) as conn:
            cursor = conn.cursor()
            sql = "SELECT %s"
            assert cursor.mogrify(sql, [7]) == "SELECT 7"
            with pytest.MonkeyPatch.context() as patch:
                patch.setitem(namespace, "AsyncIterable", Alternate)
                with pytest.raises(TypeError):
                    _sqlaero._escape_projection([7])
                namespace["AsyncIterable"] = Alternate
                with pytest.raises(TypeError):
                    await cursor.execute(sql, [7])
                assert cursor.mogrify(sql, [7]) == "SELECT 7"
                for operation in (
                    lambda: _sqlaero._bind_sql(sql, [7]),
                    lambda: _sqlaero._escape_projection([7]),
                    lambda: cursor.mogrify(sql, [7]),
                ):
                    namespace["AsyncIterable"] = Alternate
                    with pytest.raises(TypeError):
                        operation()
                    assert _sqlaero._escape_projection([7]) == ("7",)
                assert calls == [list] * 5
                namespace["AsyncIterable"] = 123
                with pytest.raises(TypeError):
                    _sqlaero._escape_projection([7])
                del namespace["AsyncIterable"]

                def missing(name: str) -> object:
                    raise AssertionError(name)

                patch.setitem(namespace, "__getattr__", missing)
                assert _sqlaero._escape_projection([7]) == ("7",)
                reentered: list[object] = []

                class Collision:
                    def __hash__(self) -> int:
                        return hash("AsyncIterable")

                    def __eq__(self, other: object) -> bool:
                        if not reentered:
                            reentered.append(other)
                            assert _sqlaero._escape_projection([8]) == ("8",)
                        return False

                patch.setitem(namespace, Collision(), None)
                assert _sqlaero._escape_projection([7]) == ("7",)
                assert reentered == ["AsyncIterable"]
                refs = gc.get_referents(registry)
                for owner in (module, original):
                    assert sum(item is owner for item in refs) == 1
                assert all(item is not Alternate for item in refs)

    with capture(quit_only) as settings:
        asyncio.run(run(settings))
