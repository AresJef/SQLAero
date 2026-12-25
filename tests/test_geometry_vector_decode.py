"""Native MySQL spatial and vector fields, including retained OUT snapshots."""

import gc
import importlib
import struct
import sys
from typing import Any
from uuid import uuid4

import pytest
import sqlaero
from sqlaero.errors import InterfaceError, NotSupportedError, OperationalError, SQLAeroErrorCode
from tests._support.mysql_env import live, mysql_marks
from tests._support.providers import BACKENDS, kind, provider, columnar_rows as rows, schema

pytestmark = [*mysql_marks, pytest.mark.parametrize("label", ["84", "97"])]
POINT = struct.pack("<BIdd", 1, 1, 1.0, 2.0)
RAW = struct.pack("<fff", 1.5, -0.0, 3.0)
LINE = ((1., 2.), (3., 4.))
RING = ((0., 0.), (1., 0.), (1., 1.), (0., 0.))


def test_options(label: str) -> None:
    for name in ("decode_geometry", "decode_vector"):
        for invalid in (0, 1, None, "true"):
            with pytest.raises(TypeError):
                live(label, **{name: invalid})
        conn = live(label)
        with conn:
            assert getattr(conn, name) is False
            setattr(conn, name, True)
            cur = conn.cursor()
            with cur:
                assert getattr(cur, name) is True
                for target in (conn, cur):
                    for invalid in (0, 1, None, "true"):
                        with pytest.raises(TypeError):
                            setattr(target, name, invalid)
            assert getattr(cur, name) is True
            with pytest.raises(InterfaceError):
                setattr(cur, name, False)
        assert getattr(conn, name) is True
        with pytest.raises(InterfaceError):
            setattr(conn, name, False)


@pytest.mark.parametrize("prepared", [False, True])
def test_geometry(label: str, prepared: bool) -> None:
    retained = None
    with live(label) as conn, conn.cursor(prepared=prepared) as cur:
        for name, wkt, coords, count in (
            ("Point", "POINT(1 2)", (1., 2.), 0),
            ("LineString", "LINESTRING(1 2,3 4)", LINE, 0),
            ("Polygon", "POLYGON((0 0,1 0,1 1,0 0))", (RING,), 0),
            ("MultiPoint", "MULTIPOINT((1 2),(3 4))", LINE, 2),
            ("MultiLineString", "MULTILINESTRING((1 2,3 4))", (LINE,), 1),
            ("MultiPolygon", "MULTIPOLYGON(((0 0,1 0,1 1,0 0)))", ((RING,),), 1),
            ("GeometryCollection", "GEOMETRYCOLLECTION(POINT(1 2))", None, 1),
            ("GeometryCollection", "GEOMETRYCOLLECTION EMPTY", None, 0),
        ):
            expr = f"ST_GeomFromText('{wkt}',4326,'axis-order=long-lat')"
            sql = f"SELECT {expr}, {expr}, ST_AsWKB({expr},'axis-order=long-lat')"
            cur.decode_geometry = False
            cur.execute(sql)
            cur.decode_geometry = True
            raw: Any = cur.fetchone()
            assert raw[0] == struct.pack("<I", 4326) + raw[2]
            cur.execute(sql)
            cur.decode_geometry = False
            result: Any = cur.fetchone()
            g, same, wkb = result
            assert type(g) is sqlaero.Geometry and g.geometry_type == name
            assert g.srid == 4326 and g.wkb == wkb == raw[2]
            assert g.is_empty is wkt.endswith("EMPTY")
            assert not gc.get_referents(g)
            assert g.coordinates == coords and g.coordinates is g.coordinates
            assert g.geometries is g.geometries and len(g.geometries) == count
            assert all(child.srid == 4326 for child in g.geometries)
            assert g == same and not g != same and hash(g) == hash(same)
            assert g.__eq__(wkb) is NotImplemented and g.__ne__(wkb) is NotImplemented
            assert repr(g) == f"Geometry(type='{name}', srid=4326, wkb_len={len(wkb)})"
            with pytest.raises(AttributeError):
                setattr(g, "srid", 1)
            if count:
                retained = g.geometries[0]
        cur.decode_geometry = True
        cur.execute(f"SELECT ST_GeomFromWKB(X'{POINT.hex()}',4326,'axis-order=long-lat'),"
                    f"ST_GeomFromWKB(X'{POINT.hex()}',0), POINT(2,3)")
        points: Any = cur.fetchone()
        assert points[0].wkb == points[1].wkb == POINT
        assert points[0] != points[1] and points[1] != points[2]
        cur.execute("SELECT ST_GeomFromText(NULL)")
        assert cur.fetchone() == (None,)
    gc.collect()
    assert retained is not None
    assert retained.coordinates == (1., 2.) and retained.wkb == POINT


def create_vectors(ddl: Any, label: str) -> None:
    ddl.execute("SELECT VERSION()")
    assert ddl.fetchone()[0].startswith("9.7." if label == "97" else "8.4.")
    native = "VECTOR(3)" if label == "97" else "VARBINARY(12)"
    value = "STRING_TO_VECTOR('[1.5,-0.0,3]')" if label == "97" else f"X'{RAW.hex()}'"
    ddl.execute(f"CREATE TEMPORARY TABLE fields (i INT,g GEOMETRY,v {native},b BLOB)")
    ddl.execute(f"INSERT INTO fields VALUES (1,ST_GeomFromWKB(X'{POINT.hex()}',4326,"
                f"'axis-order=long-lat'),{value},X'{POINT.hex()}'),(2,NULL,NULL,NULL)")


def check_array(array: Any, raw: bytes) -> None:
    np = importlib.import_module("numpy")
    assert type(array) is np.ndarray and array.dtype == np.dtype("<f4")
    assert array.shape == (len(raw) // 4,) and array.tobytes() == raw
    assert array.flags.writeable is False
    with pytest.raises(ValueError):
        array.setflags(write=True)


@pytest.mark.optional_provider
@pytest.mark.parametrize("prepared", [False, True])
def test_vector(label: str, prepared: bool, monkeypatch: pytest.MonkeyPatch) -> None:
    with live(label) as conn, conn.cursor(prepared=prepared) as cur:
        create_vectors(cur, label)
        sql = "SELECT v,b FROM fields ORDER BY i"
        cur.execute(sql)
        cur.decode_vector = True
        assert cur.fetchall() == ((RAW, POINT), (None, None))
        cur.execute(sql)
        cur.decode_vector = False
        result: Any = cur.fetchall()
        assert result[1] == (None, None) and result[0][1] == POINT
        if label == "84":
            assert result[0][0] == RAW
            return
        check_array(result[0][0], RAW)
        cur.decode_vector = True
        cur.execute("SELECT STRING_TO_VECTOR('[1]'),STRING_TO_VECTOR('[1,2]')")
        pair: Any = cur.fetchone()
        check_array(pair[0], struct.pack("<f", 1))
        check_array(pair[1], struct.pack("<ff", 1, 2))
        np = importlib.import_module("numpy")
        original = np.frombuffer
        failure = MemoryError("vector consumer allocation")
        attempts = 0

        def interrupted(*args: Any, **kwargs: Any) -> Any:
            nonlocal attempts
            attempts += 1
            if attempts == 1:
                raise failure
            return original(*args, **kwargs)

        with monkeypatch.context() as patch:
            patch.setattr(np, "frombuffer", interrupted)
            cur.execute(sql)
        with pytest.raises(MemoryError) as error:
            cur.fetchone()
        assert error.value is failure
        retry: Any = cur.fetchone()
        check_array(retry[0], RAW)
        assert attempts == 2


@pytest.mark.optional_provider
@pytest.mark.parametrize("prepared", [False, True])
@pytest.mark.parametrize("backend", BACKENDS)
def test_nested(label: str, prepared: bool, backend: str, monkeypatch: pytest.MonkeyPatch) -> None:
    module = provider(backend)
    if backend == "Polars":
        binary = module.Binary
        geometry = module.Struct({"srid": module.UInt32, "wkb": binary})
        vector = module.List(module.Float32)
    else:
        pa = provider("Arrow")
        binary = pa.binary()
        geometry = pa.struct([pa.field("srid", pa.uint32(), nullable=False),
                              pa.field("wkb", binary, nullable=False)])
        vector = pa.list_(pa.field("item", pa.float32(), nullable=False))
    with live(label) as conn, conn.cursor() as ddl:
        create_vectors(ddl, label)
        db: Any = conn
        for streaming in (False, True):
            with db.cursor(kind(backend, streaming), prepared=prepared) as cur:
                for decoded in (False, True):
                    cur.decode_geometry = cur.decode_vector = decoded
                    with monkeypatch.context() as patch:
                        patch.setitem(sys.modules, "numpy", None)
                        cur.execute("SELECT g,v,b FROM fields ORDER BY i")
                        cur.decode_geometry = cur.decode_vector = not decoded
                        # Pandas itself needs NumPy while constructing its index.
                        if backend == "Pandas":
                            patch.undo()
                        batch = cur.fetchall()
                    native = decoded and label == "97"
                    assert schema(batch, backend)[1] == [geometry if decoded else binary,
                                                          vector if native else binary, binary]
                    geo = {"srid": 4326, "wkb": POINT} if decoded else struct.pack("<I", 4326) + POINT
                    values = rows(batch, backend)
                    assert values == [(geo, [1.5, -0., 3.] if native else RAW, POINT), (None,) * 3]
                    if native:
                        assert struct.pack("<fff", *values[0][1]) == RAW


@pytest.mark.optional_provider
@pytest.mark.parametrize("backend", BACKENDS)
def test_vector_out(label: str, backend: str, monkeypatch: pytest.MonkeyPatch) -> None:
    provider(backend)
    name = "vectors_" + uuid4().hex
    sql_type = "VECTOR(3)" if label == "97" else "VARBINARY(12)"
    value = "STRING_TO_VECTOR('[1.5,-0.0,3]')" if label == "97" else f"X'{RAW.hex()}'"
    with live(label, decode_vector=True) as conn, conn.cursor() as ddl:
        db: Any = conn
        ddl.execute(f"CREATE PROCEDURE {name}(OUT x {sql_type}, INOUT y {sql_type}) "
                    f"BEGIN SET x={value}; SET y=x; SELECT 7; END")
        try:
            with db.cursor(kind(backend, False), prepared=True) as cur:
                with monkeypatch.context() as patch:
                    patch.setitem(sys.modules, "numpy", None)
                    cur.callproc(name, (None, None), parameter_modes=("OUT", "INOUT"))
                    if backend != "Pandas":
                        batch = cur.fetchall()
                    else:
                        patch.undo()
                        batch = cur.fetchall()
                        patch.setitem(sys.modules, "numpy", None)
                    assert cur.nextset() is True
                    assert cur.description is None
                    assert cur.nextset() is None
                    if label == "97":
                        with pytest.raises(ModuleNotFoundError) as absent:
                            _ = cur.call_output_params
                        assert absent.value.name == "numpy"
                    else:
                        assert dict(cur.call_output_params) == {0: RAW, 1: RAW}
                assert rows(batch, backend) == [(7,)]
                if label == "97":
                    with monkeypatch.context() as patch:
                        patch.setattr(importlib.import_module("numpy"), "__version__", "2.0.2")
                        with pytest.raises(NotSupportedError) as old:
                            _ = cur.call_output_params
                        assert old.value.code == SQLAeroErrorCode.OUTPUT_UNSUPPORTED == 65556
                        assert "NumPy >= 2.1.0" in str(old.value)
                outputs = cur.call_output_params
                assert outputs is cur.call_output_params
                if label == "97":
                    for index in (0, 1):
                        check_array(outputs[index], RAW)
                with pytest.raises(TypeError):
                    outputs[0] = None
                if label == "97":
                    initial = sqlaero.Vector([9, 8, 7])
                    cur.callproc(name, (None, initial), parameter_modes=("OUT", "INOUT"))
                    assert rows(cur.fetchall(), backend) == [(7,)]
                    assert cur.nextset() is True
                    assert cur.description is None
                    assert cur.nextset() is None
                    check_array(cur.call_output_params[1], RAW)
                    assert initial.values == (9., 8., 7.)
        finally:
            ddl.execute(f"DROP PROCEDURE {name}")


def test_geometry_handover(label: str) -> None:
    limit = 128 << 10
    coords = tuple((float(i), 2.) for i in range(128))
    points = ",".join(f"({i} 2)" for i in range(128))
    expr = f"ST_GeomFromText('MULTIPOINT({points})')"
    sql = ("WITH RECURSIVE t(i) AS (SELECT 1 UNION ALL SELECT i+1 FROM t WHERE i<200) "
           f"SELECT i,{expr} FROM t ORDER BY i")
    held: list[tuple[sqlaero.Geometry, sqlaero.Geometry]] = []
    with live(label, decode_geometry=True, result_memory_limit=limit,
              total_result_memory_limit=limit) as conn:
        with conn.cursor(sqlaero.SSCursor) as stream:
            stream.execute(sql)
            for i, row in enumerate(stream, 1):
                ordinal, root = row
                assert ordinal == i and isinstance(root, sqlaero.Geometry)
                assert root.coordinates == coords
                held.append((root, root.geometries[0]))
        assert len(held) == 200 and sum(len(g.wkb) for g, _ in held) > 4 * limit
        with conn.cursor() as cur:
            cur.execute(f"SELECT {expr}")
            # Keep every delivery alive so refcounting cannot hide a retained charge.
            repeated: list[sqlaero.Geometry] = []
            for _ in range(100):
                cur.scroll(0, mode="absolute")
                fetched = cur.fetchone()
                assert fetched and isinstance(fetched[0], sqlaero.Geometry)
                repeated.append(fetched[0])
            assert repeated == [held[0][0]] * 100
            cur.execute("SELECT REPEAT('x',48000)")
            assert cur.fetchone() == ("x" * 48000,)
            assert all(g.coordinates == coords and child.coordinates == (0., 2.)
                       for g, child in held)
            # Keep the raw row buffered, then deny just the WKB copy during construction.
            many = ",".join(["(1 2)"] * 2800)
            cur.execute(f"SELECT ST_GeomFromText('MULTIPOINT({many})') AS g")
            with conn.cursor() as owner:
                owner.execute("SELECT REPEAT('x',20000)")
                with pytest.raises(OperationalError) as failure:
                    cur.fetchone()
                assert failure.value.code == SQLAeroErrorCode.RESOURCE_LIMIT == 65538
            retry = cur.fetchone()
            assert retry and isinstance(retry[0], sqlaero.Geometry)
            assert retry[0].coordinates == ((1., 2.),) * 2800
            assert conn.ping()
