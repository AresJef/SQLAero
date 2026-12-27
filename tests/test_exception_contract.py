"""Independent runtime expectations and installed Raises declarations."""

import ast
import asyncio
from collections.abc import AsyncGenerator, Callable
from contextlib import asynccontextmanager
from functools import cache
import inspect
from pathlib import Path
import re
import socket
import sys
from threading import Event
from types import ModuleType
from typing import Any, NamedTuple

import pytest

import sqlaero
from sqlaero import errors
from tests._support.commands import DUPLICATE_KEY, begin, expect_command, quit_only, refresh, silence
from tests._support.loopback import capture
from tests._support.wire import STATEMENT, column, ok, request, rows, send


type Claims = set[tuple[str, int | None]]
STUB = Path(sqlaero.__file__).with_name("_sqlaero.pyi")


@cache
def declarations(path: Path) -> dict[str, Claims]:
    tree = ast.parse(path.read_text(encoding="utf-8"))
    result: dict[str, Claims] = {}

    def visit(body: list[ast.stmt], prefix: str) -> None:
        for node in body:
            if isinstance(node, ast.ClassDef):
                visit(node.body, node.name + ".")
            if not isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)):
                continue
            name = prefix + node.name
            if any(isinstance(d, ast.Attribute) and d.attr == "setter" for d in node.decorator_list):
                name += ".setter"
            section = (ast.get_docstring(node) or "").partition("Raises:")[2]
            if not section:
                continue
            claims = result.setdefault(name, set())
            for entry in re.split(r"(?m)(?=^\s*[A-Za-z]+Error:)", section.strip()):
                label, _, detail = entry.strip().partition(":")
                if not label:
                    continue
                codes = re.findall(r"\b[0-9]{5,}\b", detail)
                if codes:
                    claims.update((label, int(code)) for code in codes)
                else:
                    claims.add((label, None))

    visit(tree.body, "")
    return result


def check_claims(path: Path, entry: str, expected: Claims) -> None:
    actual = declarations(path)[entry]
    assert actual == expected, (entry, expected - actual, actual - expected)


DECODE: Claims = {("DataError", 65545), ("NotSupportedError", 65556)}
SETTER: Claims = {("TypeError", None), ("InterfaceError", 65537)}
ASYNC: Claims = {("InterfaceError", 65560), ("CancelledError", None)}
COMMAND: Claims = {
    ("TypeError", None), ("ValueError", None), ("UnicodeEncodeError", None), ("ModuleNotFoundError", None),
    ("DataError", 65536), ("DataError", 65543), ("OperationalError", 65538),
    ("OperationalError", 65548), ("OperationalError", 65539), ("DatabaseError", None),
    ("InterfaceBusyError", 65546), ("InterfaceError", 65537), ("ProgrammingError", 65542),
    ("NotSupportedError", 65551), ("NotSupportedError", 65556),
    ("OperationalTimeoutError", 65544), ("OperationalTimeoutError", 65553),
    ("OperationalTimeoutError", 65554),
}


@pytest.mark.parametrize("owner", ["Connection", "AsyncConnection", "_CursorCore", "_AsyncCursorCore"])
def test_decode_declarations(owner: str) -> None:
    check_claims(STUB, owner + ".decode_json", DECODE)
    check_claims(STUB, owner + ".decode_json.setter", SETTER)


@pytest.mark.parametrize("owner", ["_CursorCore", "_AsyncCursorCore"])
@pytest.mark.parametrize("method", ["execute", "executemany", "callproc", "load_local"])
def test_command_declarations(owner: str, method: str) -> None:
    expected = COMMAND.copy()
    if "Async" in owner:
        expected.update(ASYNC)
    if method != "callproc":
        expected.add(("ProgrammingError", 65541))
    if method == "load_local":
        expected.update({("FileNotFoundError", None), ("OSError", None)})
    else:
        expected.add(("NotSupportedError", 65540))
    check_claims(STUB, f"{owner}.{method}", expected)


def test_simultaneous_wrong_decode_code_fails_both_sides(tmp_path: Path) -> None:
    text = STUB.read_text(encoding="utf-8")
    lines = text.splitlines(keepends=True)
    entries = ["_CursorCore.decode_json", "_AsyncCursorCore.decode_json"]
    for cls in ast.parse(text).body:
        if not isinstance(cls, ast.ClassDef) or cls.name + ".decode_json" not in entries:
            continue
        for node in cls.body:
            if isinstance(node, ast.FunctionDef) and node.name == "decode_json":
                for index in range(node.lineno - 1, node.end_lineno or node.lineno):
                    lines[index] = lines[index].replace("65545", "65536")
    mutant = tmp_path / STUB.name
    mutant.write_text("".join(lines), encoding="utf-8")
    for entry in entries:
        check_claims(STUB, entry, DECODE)
        assert declarations(mutant)[entry] == {("DataError", 65536), ("NotSupportedError", 65556)}
        with pytest.raises(AssertionError, match=entry):
            check_claims(mutant, entry, DECODE)


class Failure(NamedTuple):
    entry: str
    stage: str | None
    kind: type[Exception]
    code: int | None
    server: bool | None
    cause: type[BaseException] | None
    sends: int


def verify(expected: Failure, exc: Exception, packets: list[bytes]) -> None:
    info = exc.error_info if isinstance(exc, errors.SQLAeroError) else None
    actual = Failure(expected.entry, info.stage if info else None, type(exc),
                     info.code if info else None, info.is_server_error if info else None,
                     type(exc.__cause__) if exc.__cause__ is not None else None, len(packets))
    assert actual == expected
    if info is not None:
        assert info.exception_type is expected.kind
        assert (getattr(exc, "code"), getattr(exc, "is_server_error")) == (expected.code, expected.server)
    claim = ("DatabaseError", None) if expected.server else (expected.kind.__name__, expected.code)
    assert claim in declarations(STUB)[expected.entry], (expected.entry, claim)


async def resolve(value: Any) -> Any:
    return await value if inspect.isawaitable(value) else value


@asynccontextmanager
async def connected(asynchronous: bool, script: Callable[[socket.socket], None],
                    **settings: Any) -> AsyncGenerator[Any]:
    with capture(script, capabilities=128) as options:
        options = options.replace(**settings)
        if asynchronous:
            async with sqlaero.aconnect(options) as client:
                yield client
        else:
            with sqlaero.connect(options) as sync:
                yield sync


@pytest.mark.parametrize(("asynchronous", "method"), [
    *((mode, method) for mode in (False, True)
      for method in ("connect", "open", "acquire", "enter", "transaction")),
    (True, "await_owner"), (True, "enter_owner"),
])
@pytest.mark.parametrize("unsupported", [False, True])
def test_establishment(asynchronous: bool, method: str, unsupported: bool) -> None:
    packets: list[bytes] = []

    def script(peer: socket.socket) -> None:
        if unsupported:
            greeting = (b"\x0a8.0.0\0\x01\0\0\0abcdefgh\0\0\xa2\xff\x02\0\x9f\x01\x15"
                        + bytes(10) + b"ijklmnopqrst\0caching_sha2_password\0")
            send(peer, [greeting], first=0)
        else:
            peer.shutdown(socket.SHUT_WR)
        if chunk := peer.recv(4096):
            packets.append(chunk)

    async def run() -> None:
        with capture(script, raw=True) as options:
            pool: Any = (sqlaero.AsyncPool if asynchronous else sqlaero.Pool)(options)
            if method == "connect":
                entry = "aconnect" if asynchronous else "connect"
                action = lambda: getattr(sqlaero, entry)(options)
            elif method in ("await_owner", "enter_owner"):
                acquisition = pool.acquire()
                if method == "await_owner":
                    entry = "_AsyncAcquire.__await__"
                    action = lambda: acquisition
                else:
                    entry = "_AsyncAcquire.__aenter__"
                    action = acquisition.__aenter__
            elif method in ("enter", "transaction"):
                target = pool if method == "enter" else pool.transaction()
                name = "__aenter__" if asynchronous else "__enter__"
                owner = "AsyncPool" if asynchronous else "Pool"
                if method == "transaction":
                    owner = "_" + owner + "Transaction"
                entry = owner + "." + name
                action = getattr(target, name)
            else:
                entry = ("AsyncPool." if asynchronous else "Pool.") + method
                action = getattr(pool, method)
            with pytest.raises(errors.SQLAeroError) as caught:
                await resolve(action())
            await resolve(pool.close())
        kind = errors.NotSupportedError if unsupported else errors.OperationalError
        verify(Failure(entry, "connect", kind, 65551 if unsupported else 65548, False, None, 0),
               caught.value, packets)

    asyncio.run(run())


@pytest.mark.parametrize("asynchronous", [False, True])
@pytest.mark.parametrize("case", ["flags", "directive", "width", "limit", "closed", "import", "outdated", "columnar", "json"])
def test_unsent_command(asynchronous: bool, case: str, monkeypatch: pytest.MonkeyPatch) -> None:
    packets: list[bytes] = []

    def script(peer: socket.socket) -> None:
        packet = request(peer)
        if packet != b"\x01":
            packets.append(packet)
            send(peer, [DUPLICATE_KEY])
        silence(peer)

    async def run() -> None:
        owner = "_AsyncCursorCore" if asynchronous else "_CursorCore"
        async with connected(asynchronous, script, max_allowed_packet=2048) as client:
            cur = client.cursor(sqlaero.ArrowCursor if case in ("columnar", "import", "outdated") else None)
            if case == "closed":
                await resolve(cur.close())
            if case == "import":
                monkeypatch.setitem(sys.modules, "pyarrow", None)
            if case == "outdated":
                package = ModuleType("pyarrow")
                setattr(package, "__version__", "17.0.0")
                monkeypatch.setitem(sys.modules, "pyarrow", package)
            if case == "columnar":
                cur.decode_json = True
            cases: dict[str, tuple[str, object, dict[str, Any], type[Exception], int | None]] = {
                "flags": ("SELECT %s", (7,), {"many": 1}, TypeError, None),
                "directive": ("SELECT %(name)s", (7,), {}, errors.ProgrammingError, 65541),
                "width": ("SELECT %s", (), {}, errors.ProgrammingError, 65542),
                "limit": ("SELECT %s", (sqlaero.JSON(["a" * 3000]),), {}, errors.OperationalError, 65538),
                "closed": ("SELECT %s", (7,), {}, errors.InterfaceError, 65537),
                "import": ("SELECT %s", (7,), {}, ModuleNotFoundError, None),
                "outdated": ("SELECT %s", (7,), {}, errors.NotSupportedError, 65556),
                "columnar": ("SELECT %s", (7,), {}, errors.NotSupportedError, 65556),
                "json": ("SELECT %s", (sqlaero.JSON(float("nan"), allow_nan=False),), {}, ValueError, None),
            }
            sql, args, kwargs, kind, code = cases[case]
            with pytest.raises(kind) as caught:
                await resolve(cur.execute(sql, args, **kwargs))
        verify(Failure(owner + ".execute", "cursor.execute" if code else None, kind, code,
                       False if code else None, None, 0), caught.value, packets)
        if case == "columnar":
            assert ("NotSupportedError", 65556) in declarations(STUB)[owner + ".decode_json"]

    asyncio.run(run())


@pytest.mark.parametrize("asynchronous", [False, True])
def test_json_delivery_keeps_cause_and_position(asynchronous: bool) -> None:
    packets: list[bytes] = []

    def script(peer: socket.socket) -> None:
        packets.append(request(peer))
        assert packets == [b"\x03SELECT doc"]
        send(peer, rows([column("doc", 245, 255)], [(b'{"n":7}',), (b"\xff",)]))
        quit_only(peer)

    async def run() -> None:
        owner = "_AsyncCursorCore" if asynchronous else "_CursorCore"
        async with connected(asynchronous, script, decode_json=True) as client:
            cur = client.cursor()
            assert await resolve(cur.execute("SELECT doc")) == 2
            assert await resolve(cur.fetchone()) == ({"n": 7},)
            for _ in range(2):
                with pytest.raises(errors.DataError) as caught:
                    await resolve(cur.fetchone())
                verify(Failure(owner + ".fetchone", "cursor.fetchone", errors.DataError,
                               65545, False, UnicodeDecodeError, 1), caught.value, packets)
                assert ("DataError", 65545) in declarations(STUB)[owner + ".decode_json"]
            await resolve(cur.close())
            with pytest.raises(errors.InterfaceError) as closed:
                cur.decode_json = True
            verify(Failure(owner + ".decode_json.setter", None, errors.InterfaceError,
                           65537, False, None, 1), closed.value, packets)

    asyncio.run(run())


@pytest.mark.parametrize("asynchronous", [False, True])
@pytest.mark.parametrize("method", ["executemany", "load_local", "callproc", "transaction"])
def test_missing_dependency_before_send(
    asynchronous: bool, method: str, monkeypatch: pytest.MonkeyPatch,
) -> None:
    async def run() -> None:
        async with connected(asynchronous, quit_only, local_infile=True) as client:
            monkeypatch.setitem(sys.modules, "pyarrow", None)
            cur = client.cursor(sqlaero.ArrowCursor)
            owner = "_AsyncCursorCore" if asynchronous else "_CursorCore"
            entry = owner + "." + method
            with pytest.raises(ModuleNotFoundError) as missing:
                if method == "transaction":
                    scope = client.transaction(sqlaero.ArrowCursor)
                    entry = "_AsyncTransaction.__aenter__" if asynchronous else "_Transaction.__enter__"
                    await resolve(scope.__aenter__() if asynchronous else scope.__enter__())
                elif method == "executemany":
                    await resolve(cur.executemany("SELECT %s", [(7,)]))
                elif method == "load_local":
                    await resolve(cur.load_local("LOAD DATA LOCAL INFILE 'x' INTO TABLE t", b"7"))
                else:
                    await resolve(cur.callproc("p"))
            assert missing.value.name == "pyarrow"
            verify(Failure(entry, None, ModuleNotFoundError, None, None, None, 0), missing.value, [])

    asyncio.run(run())


@pytest.mark.parametrize("asynchronous", [False, True])
@pytest.mark.parametrize("outcome", ["unconfirmed", "server", "refresh"])
def test_command_confirmation(asynchronous: bool, outcome: str) -> None:
    packets: list[bytes] = []

    def script(peer: socket.socket) -> None:
        packets.append(request(peer))
        assert packets == [b"\x03BAD"]
        if outcome == "unconfirmed":
            peer.shutdown(socket.SHUT_WR)
            silence(peer)
            return
        send(peer, [DUPLICATE_KEY])
        if outcome == "refresh":
            refresh(peer, err=True)
            packets.append(b"refresh")
        quit_only(peer)

    async def run() -> None:
        entry = ("_AsyncCursorCore" if asynchronous else "_CursorCore") + ".execute"
        refresh_error = None
        async with connected(asynchronous, script) as client:
            cur = client.cursor()
            with pytest.raises(errors.SQLAeroError) as first:
                await resolve(cur.execute("BAD"))
            if outcome == "unconfirmed":
                verify(Failure(entry, "cursor.execute", errors.OperationalError, 65548, False, None, 1),
                       first.value, packets)
                assert client.closed
            else:
                verify(Failure(entry, "cursor.execute", errors.IntegrityError, 1062, True, None, 1),
                       first.value, packets)
                if outcome == "refresh":
                    with pytest.raises(errors.IntegrityError) as second:
                        await resolve(cur.execute("SELECT %s", (7,)))
                    refresh_error = second.value
        if outcome == "refresh":
            assert refresh_error is not None
            verify(Failure(entry, "cursor.execute", errors.IntegrityError, 1062, True, None, 2),
                   refresh_error, packets)

    asyncio.run(run())


@pytest.mark.parametrize("asynchronous", [False, True])
@pytest.mark.parametrize("executed", [False, True])
def test_prepared_call_parameter_count(asynchronous: bool, executed: bool) -> None:
    packets: list[bytes] = []

    def script(peer: socket.socket) -> None:
        packets.append(request(peer))
        assert packets[0] == b"\x16CALL `p`(?)"
        width = 1 if executed else 0
        header = b"\0" + STATEMENT + b"\0\0" + width.to_bytes(2, "little") + bytes(3)
        send(peer, [header] + [column("param")] * width)
        if executed:
            packets.append(request(peer))
            assert packets[1].startswith(b"\x17" + STATEMENT)
            # A successful CALL tail without the promised OUT carrier.
            send(peer, [ok()])
        tail = request(peer)
        if tail == b"\x19" + STATEMENT:
            tail = request(peer)
        assert tail == b"\x01"
        silence(peer)

    async def run() -> None:
        entry = ("_AsyncCursorCore" if asynchronous else "_CursorCore") + ".callproc"
        async with connected(asynchronous, script, statement_cache_size=0) as client:
            cur = client.cursor(prepared=True)
            with pytest.raises(errors.ProgrammingError) as caught:
                await resolve(cur.callproc("p", (None,), parameter_modes=["OUT"]))
            assert cur.call_output_params is None
        verify(Failure(entry, "cursor.callproc", errors.ProgrammingError, 65542, False, None,
                       2 if executed else 1), caught.value, packets)

    asyncio.run(run())


@pytest.mark.parametrize("asynchronous", [False, True])
def test_rollback_preserves_primary(asynchronous: bool) -> None:
    packets: list[bytes] = []

    def script(peer: socket.socket) -> None:
        begin(peer)
        packets.append(b"begin")
        expect_command(peer, b"\x03ROLLBACK AND NO CHAIN NO RELEASE", DUPLICATE_KEY)
        packets.append(b"rollback")
        silence(peer)

    async def run() -> None:
        primary = errors.DataError("primary", code=65536, is_server_error=False)
        async with connected(asynchronous, script) as client:
            with pytest.raises(errors.DataError) as caught:
                if asynchronous:
                    async with client.transaction():
                        raise primary
                else:
                    with client.transaction():
                        raise primary
        assert packets == [b"begin", b"rollback"] and caught.value is primary
        assert primary.code == 65536 and primary.__cause__ is None
        detail, = primary.error_info.additional_errors
        assert (detail.stage, detail.exception_type, detail.code, detail.is_server_error) == (
            "transaction.rollback", errors.IntegrityError, 1062, True,
        )

    asyncio.run(run())


def test_local_json_and_constructor_errors() -> None:
    check_claims(STUB, "json_dumps", {("TypeError", None), ("ValueError", None),
                                     ("UnicodeEncodeError", None), ("RuntimeError", None), ("MemoryError", None)})
    api: Any = sqlaero
    for entry, action, kind in (
        ("json_dumps", lambda: api.json_dumps(object()), TypeError),
        ("json_dumps", lambda: api.json_dumps(float("inf"), allow_nan=False), ValueError),
        ("json_dumps", lambda: api.json_dumps("\ud800"), UnicodeEncodeError),
        ("SSL.__init__", lambda: api.SSL(ca_file="unused", ca_data=b"x"), ValueError),
        ("ConnectOptions.__init__", lambda: api.ConnectOptions(user="u", port=True), TypeError),
        ("Pool.__new__", lambda: api.Pool(api.ConnectOptions(user="u"), min_size=3, max_size=2), ValueError),
        ("AsyncPool.__new__", lambda: api.AsyncPool(api.ConnectOptions(user="u"), min_size=3, max_size=2), ValueError),
    ):
        with pytest.raises(kind) as caught:
            action()
        verify(Failure(entry, None, kind, None, None, None, 0), caught.value, [])
    assert api.json_dumps(["a" * 3000]) == b'["' + b"a" * 3000 + b'"]'


@pytest.mark.parametrize("asynchronous", [False, True])
@pytest.mark.parametrize("same_cursor", [False, True])
def test_busy_command_preserves_only_inflight_send(asynchronous: bool, same_cursor: bool) -> None:
    packets: list[bytes] = []
    received = Event()
    release = Event()

    def script(peer: socket.socket) -> None:
        packets.append(request(peer))
        assert packets == [b"\x03SELECT 7"]
        received.set()
        assert release.wait(5)
        send(peer, rows([column("n")], [(b"7",)]))
        quit_only(peer)

    async def run() -> None:
        entry = ("_AsyncCursorCore" if asynchronous else "_CursorCore") + ".execute"
        async with connected(asynchronous, script) as client:
            active = client.cursor()
            cursor = active if same_cursor else client.cursor()
            pending = resolve(active.execute("SELECT 7")) if asynchronous else asyncio.to_thread(active.execute, "SELECT 7")
            task = asyncio.create_task(pending)
            try:
                assert await asyncio.to_thread(received.wait, 5)
                with pytest.raises(TypeError, match="many"):
                    await resolve(cursor.execute("DO 1", many=1))
                with pytest.raises(errors.InterfaceBusyError) as busy:
                    await resolve(cursor.execute("DO 1"))
                verify(Failure(entry, "cursor.execute", errors.InterfaceBusyError, 65546,
                               False, None, 1), busy.value, packets)
            finally:
                release.set()
                assert await task == 1
            assert await resolve(active.fetchone()) == (7,)

    asyncio.run(run())


@pytest.mark.parametrize("asynchronous", [False, True])
def test_local_preparation_stage_and_source_identity(asynchronous: bool) -> None:
    calls: list[str] = []
    original = errors.OperationalError("source", code=65548, is_server_error=False)

    class Source:
        def __fspath__(self) -> str:
            calls.append("source")
            raise original

    async def run() -> None:
        entry = ("_AsyncCursorCore" if asynchronous else "_CursorCore") + ".load_local"
        sql = "LOAD DATA LOCAL INFILE 'x' INTO TABLE t"
        async with connected(asynchronous, quit_only, local_infile=True) as client:
            with pytest.raises(errors.NotSupportedError) as prepared:
                await resolve(client.cursor(prepared=True).load_local(sql, Source()))
            verify(Failure(entry, "cursor.load_local", errors.NotSupportedError, 65551,
                           False, None, 0), prepared.value, [])
            assert not calls
            with pytest.raises(errors.OperationalError) as caught:
                await resolve(client.cursor().load_local(sql, Source()))
            assert calls == ["source"] and caught.value is original
            verify(Failure(entry, "cursor.local_preparation", errors.OperationalError, 65548,
                           False, None, 0), caught.value, [])

    asyncio.run(run())
