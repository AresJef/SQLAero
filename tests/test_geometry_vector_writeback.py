"""Exercise installed scalar writers against the owned MySQL fixtures."""

from concurrent.futures import ThreadPoolExecutor
from enum import Enum
from importlib import import_module
import struct
import subprocess
import sys
from threading import Barrier
from time import monotonic, sleep
from types import FrameType
from typing import Any, Literal, NamedTuple, cast
from uuid import uuid4

import pytest

from tests._native_signal import NativeAlarm, native_call_offsets
from sqlaero import Column, CustomEscape, Geometry, JSON, Vector, json_dumps, sqlfunc
from sqlaero.errors import InterfaceBusyError, NotSupportedError, OperationalError, OperationalTimeoutError
from tests._support.mysql_env import live, requires_mysql
from tests._support.providers import questions, statement_counts

both = pytest.mark.parametrize("label", ["84", "97"])
charsets = pytest.mark.parametrize("charset", ["utf8mb4", "latin1", "binary"])
MODE = "ANSI_QUOTES,NO_BACKSLASH_ESCAPES,STRICT_ALL_TABLES"
POINT = struct.pack("<BIdd", 1, 1, 120., 30.)
SECOND = struct.pack("<BIdd", 1, 1, 10., 20.)
EXTREMES = struct.pack("<III", 0x80000000, 0x00800000, 0x7F7FFFFF)
TINY = b"\x01\x00\x00\x00"


def line(count: int) -> bytes:
    return struct.pack("<BII", 1, 2, count) + struct.pack("<dd", 1., 2.) * count


def test_geometry_factories() -> None:
    class Derived(bytes):
        pass

    raw = b"\xff" * 4 + POINT
    assert Geometry.from_raw(raw) == Geometry.from_wkb(POINT, 2**32 - 1)
    for factory, payload in ((Geometry.from_raw, raw), (Geometry.from_wkb, POINT)):
        invalid: Any
        assert factory(Derived(payload)) == factory(payload)
        for invalid in (bytearray(payload), memoryview(payload), None):
            with pytest.raises(TypeError):
                factory(invalid)
        for malformed in (payload[:-1], payload + b"x"):
            with pytest.raises(ValueError):
                factory(malformed)

    with pytest.raises(ValueError):
        Geometry.from_wkb(b"", srid=True)
    with pytest.raises(TypeError, match="wkb"):
        Geometry.from_wkb(cast(Any, None), srid=-1)

    class IndexOnly:
        def __index__(self) -> int:
            return 1

    class Srid(int):
        def __int__(self) -> int:
            raise AssertionError("int override")

    assert Geometry.from_wkb(POINT, Srid(4326)).srid == 4326
    for invalid in (None, True, False, IndexOnly()):
        with pytest.raises(TypeError, match="^srid must be an int other than bool$"):
            Geometry.from_wkb(POINT, srid=invalid)
    for srid in (-1, 2**32, 2**64 - 1, 2**100):
        with pytest.raises(ValueError, match="^srid must be between 0 and 4294967295$"):
            Geometry.from_wkb(POINT, srid)
    collection = struct.pack("<BII", 1, 7, 1)
    nested = collection * 64 + POINT
    assert Geometry.from_wkb(nested).wkb == nested
    with pytest.raises(ValueError):
        Geometry.from_wkb(collection + nested)


def test_vector_conversion() -> None:
    class Number(int):
        def __int__(self) -> int:
            raise AssertionError("int override")

        def __float__(self) -> float:
            raise AssertionError("float override")

    for n, word in ((1 << 127, 0x7F000000), (-(1 << 127), 0xFF000000),
                    ((1 << 128) - (1 << 104), 0x7F7FFFFF),
                    ((1 << 63) + (1 << 39) + 1, 0x5F000001)):
        value = Vector([n])
        assert value.bytes == struct.pack("<I", word)
        assert value == Vector((Number(n),)) == Vector(value)
    for bad in ([], [1] * 16384, [(1 << 128) - (1 << 103)], [float("inf")], [float("nan")]):
        with pytest.raises(ValueError):
            Vector(bad)
    with pytest.raises(TypeError):
        Vector([True])
    for raw in (b"", b"123", struct.pack("<I", 0x7F800000), bytes(100 * 1024**2)):
        with pytest.raises(ValueError):
            Vector.from_bytes(raw)

    class Derived(bytes):
        pass

    invalid: Any
    assert Vector.from_bytes(Derived(TINY)) == Vector.from_bytes(TINY)
    invalid = bytearray(TINY)
    with pytest.raises(TypeError, match="raw"):
        Vector.from_bytes(invalid)

    class Numbers(list[int]):
        pass

    class Coordinates(tuple[int, ...]):
        pass

    class Point(NamedTuple):
        x: int

    class Real(float):
        def __float__(self) -> float:
            raise AssertionError("float override")

    assert Vector([Real(1.25), Number(2)]).values == (1.25, 2.0)
    for invalid in (Numbers([1]), Coordinates((1,)), Point(1)):
        with pytest.raises(TypeError):
            Vector(invalid)
    minus = Vector([-0.])
    same = Vector.from_bytes(struct.pack("<I", 0x80000000))
    assert minus != Vector([0.]) and minus == same and hash(minus) == hash(same)
    assert len(minus) == minus.dimension == 1


def test_no_implicit_imports() -> None:
    subprocess.run([sys.executable, "-I", "-B", "-c", """
import sys
import sqlaero
assert not {"array", "numpy"}.intersection(sys.modules)
sqlaero.Vector([1])
sqlaero.Vector.from_bytes(bytes(4))
assert not {"array", "numpy"}.intersection(sys.modules)
from array import array
del sys.modules["array"]
for obj in (array("f", [1]), array("d", [1]), array("i", [1]), bytearray(4), memoryview(bytes(4))):
    for build in (sqlaero.Vector, sqlaero.Vector.from_bytes):
        try:
            build(obj)
        except TypeError:
            pass
        else:
            raise AssertionError(type(obj))
    assert not {"array", "numpy"}.intersection(sys.modules)
"""], check=True, timeout=30)


@pytest.mark.optional_provider
def test_numpy_lifetime(monkeypatch: pytest.MonkeyPatch) -> None:
    np = import_module("numpy")
    data = np.array([1, 2, 3], dtype=">i4")
    vector = Vector(data)
    data[0] = 0
    assert vector.values == (1., 2., 3.)
    for bad in (np.array([True]), np.array([[1]]), np.array([1j])):
        with pytest.raises(TypeError):
            Vector(bad)
    with monkeypatch.context() as patch:
        patch.setitem(sys.modules, "numpy", None)
        with pytest.raises(ModuleNotFoundError) as missing:
            vector.to_numpy()
        assert missing.value.name == "numpy"
    with monkeypatch.context() as patch:
        patch.setattr(np, "__version__", "2.0.2")
        with pytest.raises(ImportError) as old:
            vector.to_numpy()
        assert type(old.value) is ImportError and "CALL" not in str(old.value)
        assert "NumPy >= 2.1.0" in str(old.value)
        patch.setattr(np, "__version__", "2.1.0\ud800")
        with pytest.raises(ImportError):
            vector.to_numpy()
    array = vector.to_numpy()
    del vector
    assert array.dtype == np.dtype("<f4") and array.shape == (3,)
    assert array.tobytes() == struct.pack("<fff", 1., 2., 3.)
    assert not array.flags.writeable
    with pytest.raises(ValueError):
        array.setflags(write=True)


def test_concurrent_lazy_caches() -> None:
    vector = Vector([1.] * 16383)
    multi = Geometry.from_wkb(struct.pack("<BII", 1, 4, 2) + POINT + SECOND)
    ready = Barrier(8)

    def read(_: int) -> tuple[Any, ...]:
        ready.wait(timeout=10)
        return vector.values, multi.coordinates, multi.geometries

    with ThreadPoolExecutor(8) as pool:
        results = list(pool.map(read, range(8)))
    for values, coords, children in results:
        assert values is vector.values and values == (1.,) * 16383
        assert coords is multi.coordinates and coords == ((120., 30.), (10., 20.))
        assert children is multi.geometries and tuple(g.wkb for g in children) == (POINT, SECOND)


@requires_mysql
@both
@charsets
def test_geometry_text(label: str, charset: str) -> None:
    with live(label, charset=charset, sql_mode=MODE) as db, db.cursor() as cur:
        cur.execute("CREATE TEMPORARY TABLE shapes (i INT, g GEOMETRY)")
        big = struct.pack(">BIdd", 0, 1, 120., 30.)
        srids = (0, 4326, 3857, 3035)
        rows = [(i, Geometry.from_wkb(big, i)) for i in srids]
        before = inserts(db)
        cur.executemany("INSERT INTO shapes VALUES (%s,%s)", rows)
        assert cur.warning_count == 0 and inserts(db) == before + 1
        cur.execute("SELECT i,g,ST_AsWKB(g,'axis-order=long-lat') FROM shapes ORDER BY i")
        assert cur.fetchall() == tuple((i, struct.pack("<I", i) + POINT, POINT) for i in sorted(srids))
        for i, g in rows:
            assert g.wkb == big and g.srid == i
        g = Geometry.from_raw(bytes(4) + POINT)
        cur.execute("SELECT %s,%s", (sqlfunc.ST_X(g), sqlfunc.ST_SRID(g)))
        assert cur.fetchone() == (120., 0)


@requires_mysql
@both
def test_ogc_and_retained_child(label: str) -> None:
    ring = "0 0,1 0,1 1,0 0"
    shapes = ("POINT(1 2)", "LINESTRING(1 2,3 4)", f"POLYGON(({ring}))",
              "MULTIPOINT((1 2),(3 4))", "MULTILINESTRING((1 2,3 4))",
              f"MULTIPOLYGON((({ring})))", "GEOMETRYCOLLECTION(POINT(1 2))",
              "GEOMETRYCOLLECTION EMPTY")
    with live(label) as db, db.cursor() as cur:
        for wkt in shapes:
            cur.execute("SELECT ST_GeomFromText(%s)", wkt)
            row: Any = cur.fetchone()
            cur.execute("SELECT %s", Geometry.from_raw(row[0]))
            assert cur.fetchone() == row and cur.warning_count == 0
        parent = Geometry.from_wkb(struct.pack("<BII", 1, 7, 2) + POINT + SECOND, 4326)
        child = parent.geometries[1]
        del parent
        cur.execute("CREATE TEMPORARY TABLE children (g GEOMETRY)")
        cur.execute("INSERT INTO children VALUES (%s)", child)
        cur.execute("SELECT g FROM children")
        assert cur.fetchone() == (struct.pack("<I", 4326) + SECOND,)


@requires_mysql
@pytest.mark.parametrize(("label", "value"), [
    ("84", Geometry.from_wkb(POINT)), ("97", Geometry.from_wkb(POINT)), ("84", Vector([1])),
])
def test_prepared_rejection(label: str, value: Geometry | Vector) -> None:
    with live(label) as db, db.cursor() as ddl, db.cursor(prepared=True) as cur:
        ddl.execute("CREATE TEMPORARY TABLE prefix_rows (i INT)")
        insert = "INSERT INTO prefix_rows VALUES (%s)"
        for action in ("execute", "many", "call", "preview", "nested"):
            if action == "nested" and not isinstance(value, Geometry):
                continue
            cur.execute("SELECT 42")
            before = statement_counts(db)
            sent = questions(db)
            with pytest.raises(NotSupportedError) as caught:
                if action == "execute":
                    cur.execute("SELECT %s", value)
                elif action == "many":
                    cur.executemany(insert, [(value,), (1,)])
                elif action == "call":
                    cur.callproc("never_sent", (value,))
                elif action == "preview":
                    cur.mogrify("SELECT %s", value)
                else:
                    cur.mogrify("SELECT %s", sqlfunc.ST_X(value))
            assert caught.value.code == 65551
            assert questions(db) == sent + 1
            assert cur.fetchone() == (42,)
            assert statement_counts(db) == before
        before = statement_counts(db)
        with pytest.raises(NotSupportedError) as caught:
            cur.executemany(insert, [(1,), (value,), (3,)])
        assert caught.value.code == 65551
        assert statement_counts(db)["Com_stmt_execute"] == before["Com_stmt_execute"] + 1
        ddl.execute("SELECT i FROM prefix_rows")
        assert ddl.fetchall() == ((1,),)
    # The independent preview keeps the last confirmed version after close.
    with pytest.raises(NotSupportedError) as closed:
        cur.mogrify("SELECT %s", value)
    assert closed.value.code == 65551


def inserts(db: Any) -> int:
    with db.cursor() as observer:
        observer.execute("SHOW SESSION STATUS LIKE 'Com_insert'")
        name, value = observer.fetchone()
        assert name in ("Com_insert", b"Com_insert")
        return int(value)


@requires_mysql
@charsets
def test_vector_text(charset: str) -> None:
    vector = Vector.from_bytes(EXTREMES)
    tiny = Vector.from_bytes(TINY)
    with live("97", charset=charset, sql_mode=MODE) as db, db.cursor() as cur:
        cur.execute("CREATE TEMPORARY TABLE vectors (v VECTOR(3))")
        cur.execute("INSERT INTO vectors VALUES (%s)", vector)
        assert cur.warning_count == 0
        before = inserts(db)
        cur.executemany("INSERT INTO vectors VALUES (%s)", [(vector,), (vector,)])
        assert cur.warning_count == 0 and inserts(db) == before + 1
        cur.execute("SELECT v FROM vectors WHERE HEX(v)=HEX(%s)", vector)
        assert cur.columns[0].type_code == 242 and cur.fetchall() == ((EXTREMES,),) * 3
        cur.execute("SELECT %s UNION ALL SELECT %s", (vector, vector))
        assert cur.fetchall() == ((EXTREMES,),) * 2
        cur.execute("CREATE TEMPORARY TABLE copied AS SELECT %s AS v", vector)
        assert cur.warning_count == 0
        cur.execute("SELECT v FROM copied")
        assert cur.columns[0].type_code == 242 and cur.fetchone() == (EXTREMES,)
        sent = questions(db)
        with pytest.raises(NotSupportedError) as rejected:
            cur.execute("SELECT %s", tiny)
        assert rejected.value.code == 65551 and questions(db) == sent + 1


@requires_mysql
def test_native_vector_bindings() -> None:
    tiny = Vector.from_bytes(TINY)
    with live("97") as db, db.cursor() as ddl, db.cursor(prepared=True) as cur:
        ddl.execute("CREATE TEMPORARY TABLE vectors (id INT, v VECTOR(16383))")
        assert cur.mogrify("SELECT %s", tiny) == "SELECT STRING_TO_VECTOR('[1e-45]')"
        # A bare parameter inherits string metadata even with a native VECTOR bind.
        cur.execute("SELECT %s", tiny)
        assert cur.columns[0].type_code == 253 and cur.fetchone() == ("\x01\0\0\0",)
        before = statement_counts(db)
        payloads = (TINY * 8, EXTREMES, None, TINY * 62, TINY * 63, TINY * 16383)
        for i, raw in enumerate(payloads):
            value = None if raw is None else Vector.from_bytes(raw)
            cur.execute("INSERT INTO vectors VALUES (%s,%s)", (i, value))
            assert cur.warning_count == 0
        after = statement_counts(db)
        assert after["Client_stmt_prepare"] == before["Client_stmt_prepare"] + 1
        assert after["Com_stmt_execute"] == before["Com_stmt_execute"] + len(payloads)
        cur.execute("SELECT v FROM vectors ORDER BY id")
        assert cur.columns[0].type_code == 242
        assert cur.fetchall() == tuple((raw,) for raw in payloads)
        cur.execute("SELECT v FROM vectors WHERE HEX(v)=HEX(%s)", Vector.from_bytes(EXTREMES))
        assert cur.fetchone() == (EXTREMES,)
    assert cur.mogrify("SELECT %s", tiny) == "SELECT STRING_TO_VECTOR('[1e-45]')"


@requires_mysql
@pytest.mark.parametrize(("label", "kind", "prepared"), [
    ("84", "GEOMETRY", False), ("97", "GEOMETRY", False),
    ("97", "VECTOR(3)", False), ("97", "VECTOR(3)", True),
])
def test_call_roundtrip(label: str, kind: str, prepared: bool) -> None:
    name = "scalar_" + uuid4().hex
    if kind == "GEOMETRY":
        first = Geometry.from_wkb(POINT, 4326)
        second = Geometry.from_wkb(SECOND, 4326)
        a, b = struct.pack("<I", 4326) + POINT, struct.pack("<I", 4326) + SECOND
        code = 255
    else:
        a, b = EXTREMES, TINY * 3 if prepared else struct.pack("<fff", 3., 4., 5.)
        first, second = Vector.from_bytes(a), Vector.from_bytes(b)
        code = 242
    with live(label) as db, db.cursor() as ddl, db.cursor(prepared=prepared) as cur:
        ddl.execute(f"CREATE PROCEDURE {name}(IN x {kind}, INOUT y {kind}) "
                    "BEGIN SELECT x,y; SET y=x; END")
        try:
            cur.callproc(name, (first, second), parameter_modes=("IN", "INOUT"))
            assert cur.columns[0].type_code == cur.columns[1].type_code == code
            assert cur.fetchone() == (a, b)
            assert cur.nextset() is True
            assert cur.description is None
            assert cur.nextset() is None
            assert cur.call_output_params == {1: a}
            if not prepared:
                # callproc clears its private slots. Observe the server's type
                # conversion with a separate user variable on this same session.
                ddl.execute("SET @writeback=%s", first)
                ddl.execute("SELECT @writeback")
                assert ddl.columns[0].type_code == 250 and ddl.fetchone() == (a,)
        finally:
            ddl.execute(f"DROP PROCEDURE {name}")


@requires_mysql
@both
@pytest.mark.parametrize("mode", ["IN", "INOUT"])
def test_call_packet_preflight(label: str, mode: Literal["IN", "INOUT"]) -> None:
    with live(label, max_allowed_packet="2KB") as db, db.cursor() as cur:
        for value in (Geometry.from_wkb(line(90)), Vector([1.] * 700)):
            before = questions(db)
            with pytest.raises(OperationalError) as limit:
                cur.callproc("never_sent", (value,), parameter_modes=(mode,))
            assert limit.value.code == 65538 and questions(db) == before + 1


@pytest.mark.optional_provider
@requires_mysql
def test_scalar_interop(monkeypatch: pytest.MonkeyPatch) -> None:
    g, v = Geometry.from_wkb(POINT), Vector.from_bytes(EXTREMES)
    raw = bytes(4) + POINT

    class Wrapped(Enum):
        SHAPE = g
        VECTOR = v

    with live("97") as db, db.cursor() as cur:
        for value in (JSON(g), JSON([v])):
            with pytest.raises(TypeError):
                db.escape(value)
        for scalar in (g, v):
            with pytest.raises(TypeError):
                json_dumps(scalar)
        cur.execute("SELECT %s,%s", (Wrapped.SHAPE, Wrapped.VECTOR))
        assert cur.fetchone() == (raw, EXTREMES)
        np = import_module("numpy")
        assert db.escape(np.array([1, 2])) == db.escape([1, 2])
        pd = import_module("pandas")
        data = pd.DataFrame({"g": [g, g], "v": [v, v]}, dtype=object)
        cur.execute("CREATE TEMPORARY TABLE objects (g GEOMETRY,v VECTOR(3))")
        cur.executemany("INSERT INTO objects VALUES (%s,%s)", data)
        cur.execute("SELECT g,v FROM objects")
        assert cur.fetchall() == ((raw, EXTREMES),) * 2

        class Broken:
            def __getattr__(self, name: str) -> Any:
                raise AssertionError(name)

        with monkeypatch.context() as patch:
            patch.setitem(sys.modules, "numpy", Broken())
            for scalar, expected in ((g, raw), (v, EXTREMES)):
                assert db.escape(scalar)
                cur.execute("SELECT %s", scalar)
                assert cur.fetchone() == (expected,)
            cur.executemany("INSERT INTO objects VALUES (%s,%s)", [(g, v), (g, v)])
        cur.execute("SELECT g,v FROM objects")
        assert cur.fetchall() == ((raw, EXTREMES),) * 4


@requires_mysql
@both
def test_large_geometry_interrupt(label: str) -> None:
    # A LineString can skip all coordinate pairs in one step. Force a
    # structural scan and require interruption before the invalid tail.
    empty = struct.pack("<BII", 1, 7, 0)
    malformed = struct.pack("<BII", 1, 7, 3_000_000) + empty * 3_000_000 + b"x"
    geometry = Geometry.from_wkb(line(1_500_000))
    with live(label) as db, db.cursor() as cur:
        cur.execute("CREATE TEMPORARY TABLE interrupted (g GEOMETRY)")

        def construct() -> None:
            Geometry.from_wkb(malformed)

        def write() -> None:
            cur.execute("INSERT INTO interrupted VALUES (%s)", geometry)

        def interrupt(number: int, frame: FrameType | None) -> None:
            if (frame is not None and frame.f_code is operation.__code__
                    and frame.f_lasti in offsets):
                alarm.cancel()
                raise original

        alarm = NativeAlarm(interrupt, sigint=True)
        try:
            for operation in (construct, write):
                original = KeyboardInterrupt(operation.__name__)
                offsets = native_call_offsets(operation.__code__)
                before = questions(db)
                start = monotonic()
                with pytest.raises(KeyboardInterrupt) as caught:
                    alarm.start(0.001, 0.001, wait_ready=True)
                    operation()
                assert caught.value is original and monotonic() - start < 2
                assert questions(db) == before + 1
                cur.execute("SELECT COUNT(*) FROM interrupted")
                assert cur.fetchone() == (0,)
        finally:
            alarm.close()


@requires_mysql
def test_vector_execute_wire_type() -> None:
    """A VECTOR column can coerce BLOB too. Check the actual parameter tag."""
    from tests._support.lifecycle import lifecycle_connection

    executions: list[bytes] = []

    def observe(payload: bytes) -> None:
        if len(payload) > 10 and payload[0] == 0x17:
            executions.append(payload)

    with lifecycle_connection("97", None, on_packet=observe) as (db, events), db.cursor(prepared=True) as cur:
        for dimension in (62, 63, 16383):
            cur.execute("DO %s", Vector.from_bytes(TINY * dimension))
        assert [kind for kind, _ in events].count("execute") == len(executions) == 3
        for packet, dimension in zip(executions, (62, 63, 16383), strict=True):
            size = 4 * dimension
            length = bytes([size]) if size < 251 else b"\xfc" + struct.pack("<H", size)
            # After the fixed header: NULL bitmap, new types, type and flags.
            assert packet[10:] == b"\x00\x01\xf2\x00" + length + TINY * dimension


@requires_mysql
@both
def test_decoded_geometry_writeback(label: str) -> None:
    with live(label, decode_geometry=True) as db, db.cursor() as cur:
        cur.execute("CREATE TEMPORARY TABLE shapes (id INT, g GEOMETRY)")
        cur.execute("SELECT ST_GeomFromText("
                    "'GEOMETRYCOLLECTION(MULTIPOINT((120 30),(10 20)))',3857)")
        row: Any = cur.fetchone()
        root = row[0]
        multi = root.geometries[0]
        point = multi.geometries[1]
        multi_wkb = struct.pack("<BII", 1, 4, 2) + POINT + SECOND
        expected = (struct.pack("<BII", 1, 7, 1) + multi_wkb, multi_wkb, SECOND)
        for i, value in enumerate((root, multi, point)):
            assert type(value) is Geometry and value.srid == 3857 and value.wkb == expected[i]
            cur.execute("INSERT INTO shapes VALUES (%s,%s)", (i, value))
        cur.decode_geometry = False
        cur.execute("SELECT g,ST_SRID(g),ST_AsWKB(g) FROM shapes ORDER BY id")
        assert cur.fetchall() == tuple((struct.pack("<I", 3857) + wkb, 3857, wkb) for wkb in expected)


@pytest.mark.optional_provider
@requires_mysql
def test_decoded_vector_writeback() -> None:
    np = import_module("numpy")
    with live("97", decode_vector=True) as db, db.cursor() as cur, db.cursor(prepared=True) as writer:
        cur.execute("CREATE TEMPORARY TABLE vectors (id INT, v VECTOR(3))")
        insert = "INSERT INTO vectors VALUES (%s,%s)"
        for i, raw in enumerate((struct.pack("<fff", 1., -2., 3.), TINY * 3)):
            writer.execute(insert, (i, Vector.from_bytes(raw)))
            cur.execute("SELECT v FROM vectors WHERE id=%s", i)
            row: Any = cur.fetchone()
            arr = row[0]
            assert type(arr) is np.ndarray and arr.dtype == np.dtype("<f4")
            assert arr.shape == (3,) and not arr.flags.writeable and arr.tobytes() == raw
            assert db.escape(arr) == db.escape(list(arr))
            wrapped = Vector(arr)
            if raw == TINY * 3:
                before = questions(db)
                with pytest.raises(NotSupportedError) as caught:
                    cur.execute(insert, (4, wrapped))
                assert caught.value.code == 65551 and questions(db) == before + 1
            writer.execute(insert, (i + 2, wrapped))
            cur.execute("SELECT v FROM vectors WHERE id=%s", i + 2)
            copied: Any = cur.fetchone()
            assert copied[0].tobytes() == raw
            np.testing.assert_array_equal(copied[0], np.frombuffer(raw, dtype="<f4"))


@requires_mysql
@both
def test_values_geometry_budget(label: str) -> None:
    calls: list[int] = []

    def convert(value: int) -> str:
        calls.append(value)
        return str(value)

    insert = "INSERT INTO shapes VALUES (%s,%s)"
    with live(label, max_allowed_packet=2048) as db, db.cursor() as cur:
        cur.execute("CREATE TEMPORARY TABLE shapes (g GEOMETRY, i INT PRIMARY KEY)")
        shape = Geometry.from_wkb(line(62))
        before = questions(db)
        for later in (CustomEscape(1, convert), Vector.from_bytes(TINY)):
            with pytest.raises(OperationalError) as caught:
                cur.executemany(insert, [(shape, later)])
            assert caught.value.code == 65538
            assert "while binding args[0][0]; current request was not sent" in caught.value.__notes__
        assert not calls and questions(db) == before + 1

    wkb = line(40_000)
    shape = Geometry.from_wkb(wkb)
    # Include COM_QUERY and the complete single-row SQL frame in the packet limit.
    exact = 1 + len(f"INSERT INTO shapes VALUES (ST_GeomFromWKB(X'{wkb.hex()}', 0),1)")
    with live(label, max_allowed_packet=exact) as db, db.cursor() as cur:
        cur.execute("CREATE TEMPORARY TABLE shapes (g GEOMETRY, i INT PRIMARY KEY)")
        assert db.max_allowed_packet == exact
        before = inserts(db)
        with pytest.raises(OperationalError) as over:
            cur.executemany(insert, [(shape, 10)])
        assert over.value.code == 65538
        cur.executemany(insert, [(shape, 1), (shape, 2)])
        assert inserts(db) == before + 2
        for i in (1, 2):
            cur.execute("SELECT g FROM shapes WHERE i=%s", i)
            assert cur.fetchone() == (bytes(4) + wkb,)


@requires_mysql
@pytest.mark.parametrize("prepared", [False, True])
def test_nested_scalar_paths(prepared: bool) -> None:
    bad = Geometry.from_wkb(POINT) if prepared else Vector.from_bytes(TINY)
    expr = sqlfunc.COALESCE(bad, Column("i"))
    nested = sqlfunc.COALESCE(Column("i"), 2, expr)
    sql = "INSERT INTO shapes VALUES (%s,%s)"
    with live("97") as db, db.cursor(prepared=prepared) as cur:
        for many, args, path in (
            (False, (7, expr), "args[1][0]"),
            (True, [(1, 2)] * 3 + [(7, nested)], "args[3][1][2][0]"),
        ):
            with pytest.raises(NotSupportedError) as caught:
                cur.mogrify(sql, args, many=many)
            assert caught.value.code == 65551
            assert f"while binding {path}; current request was not sent" in caught.value.__notes__


@requires_mysql
@pytest.mark.parametrize(("label", "kind"), [("84", "GEOMETRY"), ("97", "GEOMETRY"), ("97", "VECTOR(16383)")])
@pytest.mark.parametrize("deadline", [False, True], ids=["close", "deadline"])
def test_scalar_write_interrupt(label: str, kind: str, deadline: bool) -> None:
    if kind == "GEOMETRY":
        value = Geometry.from_wkb(line(1_500_000))
        watched = value
    else:
        # A single VECTOR is capped at 16383 elements. Repeat operands in one
        # expression to keep the binder busy without sending a prefix request.
        vector = Vector([1.234567] * 16383)
        pair = sqlfunc.COALESCE(vector, vector)
        value = sqlfunc.COALESCE(*([pair] * 80))
        watched = vector
    with live(label) as db, db.cursor() as cur:
        cur.execute(f"CREATE TEMPORARY TABLE interrupted (i INT, v {kind})")
        cur.execute("SELECT 42")
        before = questions(db)
        hits: list[float] = []
        conflicts: list[InterfaceBusyError] = []

        # The binder owns a list item only while visiting its slot. For VECTOR,
        # each nested pair snapshot owns its operands inside args[1][i].
        args = [1, value]
        idle_refs = sys.getrefcount(watched)

        def write() -> None:
            cur.execute("INSERT INTO interrupted VALUES (%s,%s)", args)

        offsets = native_call_offsets(write.__code__)

        def interrupt(number: int, frame: FrameType | None) -> None:
            if frame is None or frame.f_code is not write.__code__ or frame.f_lasti not in offsets:
                return
            if sys.getrefcount(watched) <= idle_refs:
                return
            alarm.cancel()
            hits.append(monotonic())
            if deadline:
                # Cross the original operation deadline inside native binding.
                sleep(0.65)
                return
            try:
                cur.close()
            except InterfaceBusyError as error:
                conflicts.append(error)
                raise

        db.operation_timeout = 0.5 if deadline else 5
        alarm = NativeAlarm(interrupt, sigint=True)
        try:
            alarm.start(0.001, 0.001, wait_ready=True)
            start = monotonic()
            with pytest.raises(OperationalTimeoutError if deadline else InterfaceBusyError) as caught:
                write()
            assert len(hits) == 1
            if deadline:
                assert hits[0] < start + 0.5 <= monotonic() < start + 5
                assert caught.value.code == 65544
            else:
                assert len(conflicts) == 1 and caught.value is conflicts[0]
            prefix = "while binding args[1];" if kind == "GEOMETRY" else "while binding args[1]["
            assert any(note.startswith(prefix) for note in caught.value.__notes__)
        finally:
            alarm.close()
            db.operation_timeout = 5
        assert not cur.closed and not db.closed and questions(db) == before + 1
        assert cur.fetchone() == (42,)
        cur.execute("SELECT COUNT(*) FROM interrupted")
        assert cur.fetchone() == (0,)


def test_deep_mixed_children_survive_parent() -> None:
    empty = struct.pack(">BIII", 0, 3, 1, 0)
    nested = struct.pack(">BII", 0, 7, 3) + empty + POINT + empty
    wrapper = struct.pack("<BII", 1, 7, 1)
    root = Geometry.from_wkb(wrapper * 63 + nested, 4326)
    child = root.geometries[0]
    del root
    for _ in range(62):
        (child,) = child.geometries
    assert child.coordinates is None and child.wkb == nested
    left, point, right = child.geometries
    assert left.is_empty and right.is_empty and not point.is_empty
    assert left.coordinates == right.coordinates == ((),)
    assert point.srid == 4326 and point.coordinates == (120., 30.)
    with pytest.raises(ValueError, match="nesting"):
        Geometry.from_wkb(wrapper * 64 + nested)
