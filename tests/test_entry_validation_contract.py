"""Public validation order, root protocols and serialization on installed wheels."""

import asyncio
from collections.abc import AsyncGenerator, AsyncIterable, AsyncIterator, Callable
from contextlib import asynccontextmanager
from importlib import import_module
import inspect
import pickle
import socket
import struct
import sys
from typing import Any

import pytest

import sqlaero
from sqlaero import errors, sqlfunc, sqlintv, sqltype
from sqlaero.retry import Retry, RetryRule
from tests._support.commands import DUPLICATE_KEY, expect_command, quit_only
from tests._support.loopback import capture
from tests._support.wire import ok, request, send


class PathTrap:
    calls = 0

    def __fspath__(self) -> str:
        self.calls += 1
        raise AssertionError("unexpected path conversion")


@pytest.mark.parametrize("name", ["ConnectOptions", "connect", "aconnect", "replace", "__replace__"])
def test_connection_parameters_before_combinations_and_paths(name: str) -> None:
    options = sqlaero.ConnectOptions(user="fixture")
    target = getattr(options if name in ("replace", "__replace__") else sqlaero, name)
    path = PathTrap()
    with pytest.raises(TypeError, match="port"):
        target(decode_json=1, port=True, user="fixture", server_public_key=path)
    with pytest.raises(ValueError, match="statement_cache_size"):
        target(statement_cache_size=4097, host="localhost", unix_socket=path, user="fixture")
    assert path.calls == 0


def test_fixed_parameters_win_before_pair_constraints_and_conversion() -> None:
    api: Any = sqlaero
    path = PathTrap()
    rule = RetryRule(error_types=ValueError)
    cases: list[tuple[Callable[..., Any], tuple[Any, ...], dict[str, Any], type[Exception], str]] = [
        (api.SSL, (), dict(ca_dir=path, ca_file=path, server_name=1), TypeError, "server_name"),
        (api.SSL, (), dict(ca_file=path, max_tls_version=1, mode="bad"), ValueError, "mode"),
        (api.Compression, (), dict(zstd_compression_level=True, algorithms=[]), ValueError, "algorithms"),
        (Retry, (rule,), dict(wait_jitter=1, max_attempts=0), ValueError, "max_attempts"),
        (RetryRule, (), dict(error_codes=True, error_types=[]), ValueError, "error_types"),
        (api.Column, ("",), dict(database=1), ValueError, "name"),
        (api.Geometry.from_wkb, (None,), dict(srid=-1), TypeError, "wkb"),
        (sqlfunc.JSON_VALUE, ("{}", 1), dict(on_error="bad"), TypeError, "path"),
        (sqlfunc.CAST, (7, sqltype.SIGNED), dict(at_utc=1), TypeError, "at_utc"),
        (sqltype.DECIMAL, (0, True), {}, ValueError, "precision"),
        (sqlintv.YEAR_MONTH, (True, "x"), {}, TypeError, "years"),
        (api.JSON, (path,), dict(allow_nan=1), TypeError, "allow_nan"),
        (api.json_dumps, (path,), dict(allow_nan=1), TypeError, "allow_nan"),
    ]
    for target, args, kwargs, error, parameter in cases:
        with pytest.raises(error, match=parameter):
            target(*args, **kwargs)
    assert path.calls == 0


class Number(int):
    def __int__(self) -> int:
        raise AssertionError("unexpected int conversion")

    def __index__(self) -> int:
        raise AssertionError("unexpected index conversion")

    def __float__(self) -> float:
        raise AssertionError("unexpected float conversion")


class Text(str):
    def __str__(self) -> str:
        raise AssertionError("unexpected str conversion")


def test_base_storage_and_boolean_rejection() -> None:
    api: Any = sqlaero
    options = api.ConnectOptions(user=Text("fixture"), port=Number(1234))
    assert type(options.user) is str and options.user == "fixture"
    assert type(options.port) is int and options.port == 1234
    assert api.Compression(algorithms=Text("zstd"), zstd_compression_level=Number(5)).zstd_compression_level == 5
    assert api.SSL(min_tls_version=Text("TLSv1.3")).min_tls_version == "TLSv1.3"
    assert api.json_dumps([Number(5), Text("x")]) == b'[5,"x"]'
    assert RetryRule(error_codes=Number(7)).error_codes == (7,)
    assert api.Vector([Number(5)]).values == (5.0,)
    assert api.Vector.from_bytes(struct.pack("<f", 5.0)).values == (5.0,)
    point = struct.pack("<BIdd", 1, 1, 1.0, 2.0)
    assert api.Geometry.from_wkb(point, Number(7)).srid == 7
    for target in (sqlfunc.LOCALTIME, sqltype.TIME, sqlintv.YEAR_MONTH):
        constructor: Any = target
        extra = (1,) if target is sqlintv.YEAR_MONTH else ()
        assert type(constructor(Number(2), *extra)) is target
        with pytest.raises(TypeError):
            constructor(True, *extra)
    rule: Any = RetryRule
    for invalid in (
        lambda: api.Geometry.from_wkb(point, True), lambda: api.Vector([True]),
        lambda: api.Compression(zstd_compression_level=True), lambda: rule(error_codes=True),
        lambda: api.CustomEscape(1, False), lambda: api.ConnectOptions(user="u", read_timeout=True),
    ):
        with pytest.raises(TypeError):
            invalid()


async def resolve(value: Any) -> Any:
    return await value if inspect.isawaitable(value) else value


@asynccontextmanager
async def session(asynchronous: bool, script: Callable[[socket.socket], None] = quit_only,
                  *, local: bool = False) -> AsyncGenerator[Any]:
    with capture(script, capabilities=128 if local else 0) as options:
        options = options.replace(local_infile=local)
        if asynchronous:
            async with sqlaero.aconnect(options) as client:
                yield client
        else:
            with sqlaero.connect(options) as sync:
                yield sync


class Direct(AsyncIterable[int]):
    async def __aiter__(self) -> AsyncIterator[int]:
        yield 1


class Dual(list[int]):
    def __aiter__(self) -> AsyncIterator[int]:
        raise AssertionError("unexpected async iteration")


class Virtual(list[int]):
    pass


@pytest.mark.parametrize("asynchronous", [False, True])
@pytest.mark.parametrize("loaded", [False, True])
def test_binding_roots(asynchronous: bool, loaded: bool, monkeypatch: pytest.MonkeyPatch) -> None:
    native: Any = import_module("sqlaero._sqlaero")
    getattr(AsyncIterable, "register")(Virtual)

    async def run() -> None:
        async with session(asynchronous, local=True) as client:
            cur = client.cursor()
            with monkeypatch.context() as patch:
                if not loaded:
                    patch.delitem(sys.modules, "collections.abc")
                roots: list[object] = [Direct(), Dual([1])]
                if loaded:
                    roots.append(Virtual([1]))
                else:
                    assert client.escape(Virtual([1])) == ("1",)
                for root in roots:
                    for method, args in (
                        (native._bind_sql, ("SELECT %s", root)), (native._plan_sql, ("SELECT %s", root)),
                        (native._escape_projection, (root,)), (native._encode_native_rows, (root,)),
                        (client.escape, (root,)), (cur.mogrify, ("SELECT %s", root)),
                        (cur.execute, ("SELECT %s", root)), (cur.executemany, ("SELECT %s", root)),
                        (cur.callproc, ("p", root)), (cur.load_local, ("LOAD DATA LOCAL INFILE 'x' INTO TABLE t", b"", root)),
                    ):
                        with pytest.raises(TypeError, match="AsyncIterable"):
                            await resolve(method(*args))
                if not loaded:
                    assert "collections.abc" not in sys.modules

    asyncio.run(run())


@pytest.mark.parametrize("asynchronous", [False, True])
def test_path_preflight_avoids_namespace_key_equality(asynchronous: bool) -> None:
    calls: list[str] = []

    class Key(str):
        def __eq__(self, other: object) -> bool:
            calls.append("eq")
            return super().__eq__(other)

        __hash__ = str.__hash__

    def convert(self: object) -> str:
        calls.append("fspath")
        raise AssertionError("unexpected path conversion")

    path_type = type("Path", (), {Key("__fspath__"): convert})
    assert any(type(key) is Key for key in vars(path_type))
    calls.clear()
    path: Any = path_type()
    for field in ("unix_socket", "server_public_key"):
        with pytest.raises(ValueError, match="statement_cache_size"):
            sqlaero.ConnectOptions(user="fixture", statement_cache_size=4097, **{field: path})

    async def run() -> None:
        async with session(asynchronous, local=True) as client:
            with pytest.raises(TypeError, match="AsyncIterable"):
                await resolve(client.cursor().load_local("LOAD DATA LOCAL INFILE 'x' INTO TABLE t", path, Direct()))

    asyncio.run(run())
    assert calls == []


@pytest.mark.parametrize("asynchronous", [False, True])
def test_local_source_is_data_even_with_async_iteration(asynchronous: bool) -> None:
    class Payload(bytes):
        def __aiter__(self) -> AsyncIterator[int]:
            raise AssertionError("unexpected async iteration")

    sql = "LOAD DATA LOCAL INFILE 'x' INTO TABLE t"

    def script(peer: socket.socket) -> None:
        expect_command(peer, b"\x03" + sql.encode(), b"\xfbx")
        assert request(peer, seq=2) == b"7\n"
        assert request(peer, seq=3) == b""
        send(peer, [ok()], first=4)
        quit_only(peer)

    async def run() -> None:
        async with session(asynchronous, script, local=True) as client:
            assert await resolve(client.cursor().load_local(sql, Payload(b"7\n"))) == 0

    asyncio.run(run())


@pytest.mark.parametrize("asynchronous", [False, True])
def test_validation_before_refresh_import_callbacks_and_close(
    asynchronous: bool, monkeypatch: pytest.MonkeyPatch,
) -> None:
    def script(peer: socket.socket) -> None:
        expect_command(peer, b"\x03BAD", DUPLICATE_KEY)
        quit_only(peer)

    class Candidate(list[int]):
        pass

    calls: list[str] = []

    def hook(cls: type[object], candidate: type[object]) -> Any:
        if cls is AsyncIterable and candidate is Candidate:
            calls.append("ABC")
            return False
        return NotImplemented

    class ImportTrap:
        def find_spec(self, fullname: str, *args: object) -> None:
            if fullname in ("pyarrow", "pandas", "polars"):
                calls.append(fullname)
                raise AssertionError(fullname)

    async def run() -> None:
        async with session(asynchronous, script) as client:
            cur = client.cursor()
            path = PathTrap()
            columnar = client.cursor(sqlaero.ArrowCursor)
            with pytest.raises(errors.IntegrityError) as duplicate:
                await resolve(cur.execute("BAD"))
            assert duplicate.value.code == 1062
            monkeypatch.setattr(AsyncIterable, "__subclasshook__", classmethod(hook))
            monkeypatch.setattr(sys, "meta_path", [ImportTrap(), *sys.meta_path])
            for package in ("pyarrow", "pandas", "polars"):
                monkeypatch.delitem(sys.modules, package, raising=False)
            for closed in (False, True):
                if closed:
                    await resolve(cur.close())
                    await resolve(columnar.close())
                for cursor in (cur, columnar):
                    with pytest.raises(TypeError, match="many"):
                        await resolve(cursor.execute("DO %s", Candidate([1]), many=1, itemize=1))
                    with pytest.raises(TypeError, match="AsyncIterable"):
                        await resolve(cursor.execute("DO %s", Dual([1]), many=1))
                    with pytest.raises(TypeError, match="sql"):
                        await resolve(cursor.load_local(False, path, Direct()))
                    with pytest.raises(ValueError):
                        await resolve(cursor.callproc("p", 7, parameter_modes=[]))
                    with pytest.raises(TypeError):
                        await resolve(cursor.fetchmany(True))
            assert not calls and path.calls == 0
            assert client.escape(Candidate([7])) == ("7",)
            assert calls == ["ABC"]
        for factory in (client.cursor, client.transaction):
            with pytest.raises(TypeError, match="streaming"):
                factory(streaming=1, prepared=1)
        for method in (client.create_savepoint, client.release_savepoint, client.rollback_to_savepoint):
            with pytest.raises(ValueError):
                await resolve(method("bad\0name"))
        for method in (client.set_multi_statements, client.set_autocommit):
            with pytest.raises(TypeError):
                await resolve(method(1))
        for method in (client.set_net_read_timeout, client.set_net_write_timeout,
                       client.set_wait_timeout, client.set_innodb_lock_wait_timeout):
            with pytest.raises(ValueError):
                await resolve(method(0))

    asyncio.run(run())


def test_foreign_loop_checks_fixed_inputs_first() -> None:
    async def run() -> None:
        async with session(True) as client:
            cur = client.cursor()

            async def other() -> None:
                with pytest.raises(TypeError, match="many"):
                    await cur.execute("DO 1", many=1)
                with pytest.raises(errors.InterfaceError) as foreign:
                    await cur.execute("DO 1")
                assert foreign.value.code == 65560

            await asyncio.to_thread(asyncio.run, other())

    asyncio.run(run())


@pytest.mark.parametrize("asynchronous", [False, True])
def test_native_instance_pickle_contract(asynchronous: bool) -> None:
    mismatches: dict[str, str] = {}
    seen: set[str] = set()

    def reject(value: Any) -> None:
        name = type(value).__name__
        seen.add(name)
        for protocol in range(6):
            for method, args in ((value.__reduce__, ()), (value.__reduce_ex__, (protocol,)),
                                 (pickle.dumps, (value, protocol))):
                with pytest.raises(TypeError) as caught:
                    method(*args)
                if str(caught.value) != f"{name} objects cannot be pickled":
                    mismatches[name] = str(caught.value)

    async def run() -> None:
        with capture(quit_only) as options:
            pool: Any = (sqlaero.AsyncPool if asynchronous else sqlaero.Pool)(options, min_size=0)
            reject(pool)
            reject(pool.stats())
            reject(pool.transaction())
            if asynchronous:
                pending = pool.acquire()
                reject(pending)
                await pool.close()
                with pytest.raises(errors.InterfaceError) as closed:
                    await pending
                assert closed.value.code == 65559
            else:
                pool.close()
            if asynchronous:
                acquisition = sqlaero.aconnect(options)
                reject(acquisition)
                client: Any = await acquisition
            else:
                client = sqlaero.connect(options)
            try:
                reject(client)
                reject(client.transaction())
                prefix = "Async" if asynchronous else ""
                for provider in ("", "Dict", "Pandas", "Arrow", "Polars"):
                    for mode in ("", "SS"):
                        name = f"{prefix}{mode}{provider}Cursor"
                        cursor = client.cursor(getattr(sqlaero, name))
                        assert type(cursor).__name__ == name
                        reject(cursor)
                assert len([name for name in seen if name.endswith("Cursor")]) == 10
            finally:
                await resolve(client.close())

    asyncio.run(run())
    assert not mismatches, sorted(mismatches.items())


def test_value_and_expression_pickle_contract() -> None:
    from tests._support.wire import column, packets

    native = import_module("sqlaero._sqlaero")
    columns = getattr(native, "_rows_from_packets")(packets([column("v")], [])).columns
    rule = RetryRule(error_types=ValueError)
    retry = Retry(rule)
    iterator = iter(retry)
    for value in (
        sqlaero.ConnectOptions(user="u"), sqlaero.SSL(), sqlaero.Compression(),
        sqlaero.Geometry.from_wkb(struct.pack("<BIdd", 1, 1, 1.0, 2.0)), sqlaero.Vector([1.0]),
        rule, retry, iterator, next(iterator), errors.SQLAeroError().error_info,
        columns, columns[0], iter(columns), sqlaero.Column("v"), sqlaero.JSON({}),
        sqlaero.CustomEscape(1, str), sqlfunc.ABS(1), sqlfunc.JSON_VALUE("{}", "$"),
        sqlfunc.LOCALTIME(), sqlfunc.LCASE("abc"), sqlfunc.GeomCollection(),
        sqlintv.DAY(1), sqlintv.YEAR_MONTH(1, 2), sqltype.TIME(), sqltype.DECIMAL(5, 2),
        sqltype.SIGNED(), sqltype.GEOMETRYCOLLECTION(),
    ):
        name = type(value).__name__
        for protocol in range(6):
            with pytest.raises(TypeError) as caught:
                pickle.dumps(value, protocol)
            assert str(caught.value) == f"{name} objects cannot be pickled"


@pytest.mark.parametrize("protocol", range(6))
def test_error_pickle_round_trip(protocol: int) -> None:
    for kind in (errors.SQLAeroError, errors.InterfaceError, errors.InterfaceBusyError,
                 errors.DatabaseError, errors.DataError, errors.OperationalError,
                 errors.OperationalTimeoutError, errors.IntegrityError, errors.InternalError,
                 errors.ProgrammingError, errors.NotSupportedError):
        for source in (kind(), kind(""), kind("detail", code=1062, is_server_error=True)):
            restored = pickle.loads(pickle.dumps(source, protocol))
            assert type(restored) is kind
            assert restored.args == source.args and restored.code == source.code
            assert restored.is_server_error is source.is_server_error


@pytest.mark.parametrize("factory", [sqlaero.Pool, sqlaero.AsyncPool])
@pytest.mark.parametrize("field", ["min_size", "max_size", "max_waiting"])
def test_pool_base_integers(factory: Any, field: str) -> None:
    options = sqlaero.ConnectOptions(user="fixture")
    for invalid, exception in ((True, TypeError), (1.5, TypeError), (-1, ValueError), (65536, ValueError)):
        with pytest.raises(exception, match=field):
            factory(options, **{field: invalid})
    pool = factory(options, **{field: Number(3)})
    assert type(getattr(pool, field)) is int and getattr(pool, field) == 3
    assert pool.stats().connects == 0


@pytest.mark.parametrize("factory", [sqlaero.Pool, sqlaero.AsyncPool])
def test_pool_fixed_order_and_closed_scope(factory: Any) -> None:
    options = sqlaero.ConnectOptions(user="fixture")
    with pytest.raises(ValueError, match="max_size"):
        factory(options, max_size=0)
    with pytest.raises(TypeError, match="max_waiting"):
        factory(options, max_waiting=True, min_size=3, max_size=2)
    with pytest.raises(ValueError):
        factory(options, max_size=False, min_size=-1)

    async def run() -> None:
        pool = factory(options)
        await resolve(pool.close())
        scope = pool.transaction()
        with pytest.raises(errors.InterfaceError) as closed:
            if factory is sqlaero.AsyncPool:
                await scope.__aenter__()
            else:
                scope.__enter__()
        assert closed.value.code == 65559 and pool.stats().connects == 0

    asyncio.run(run())


@pytest.mark.parametrize("asynchronous", [False, True])
def test_busy_cursor_checks_inputs_before_operation_rights(asynchronous: bool) -> None:
    async def run() -> None:
        async with session(asynchronous) as client:
            cur = client.cursor()
            calls: list[int] = []
            failure = LookupError()

            def convert(value: int) -> str:
                calls.append(value)
                with pytest.raises(TypeError):
                    cur.decode_json = 1
                with pytest.raises(errors.InterfaceBusyError) as busy:
                    cur.decode_json = True
                assert busy.value.code == 65546
                raise failure

            with pytest.raises(LookupError) as caught:
                await resolve(cur.execute("SELECT %s", (sqlaero.CustomEscape(7, convert),)))
            assert caught.value is failure and calls == [7] and cur.decode_json is False

    asyncio.run(run())
