"""Check the native factories without loading optional provider packages."""

from typing import Any, Literal, assert_type

from sqlaero import (
    ArrowCursor, SSArrowCursor, PandasCursor, SSPandasCursor,
    PolarsCursor, SSPolarsCursor, Geometry, connect,
)


def columnar(streaming: bool, value: Geometry) -> None:
    connection = connect(user="static", decode_geometry=True, decode_vector=False)
    assert_type(connection.decode_geometry, bool)
    assert_type(connection.decode_vector, bool)
    connection.decode_geometry = False
    connection.decode_vector = True
    cursor = connection.cursor(ArrowCursor)
    assert_type(cursor, ArrowCursor)
    assert_type(cursor.decode_geometry, bool)
    assert_type(cursor.decode_vector, bool)
    cursor.decode_geometry = True
    cursor.decode_vector = False
    assert_type(cursor.fetchone(), Any | None)
    assert_type(cursor.fetchmany(None), Any)
    assert_type(cursor.fetchall(), Any)
    assert_type(iter(cursor), ArrowCursor)
    assert_type(next(cursor), Any)
    assert_type(cursor.execute("SELECT 1"), int)
    assert_type(connection.cursor(SSArrowCursor).execute("SELECT 1"), int | None)
    assert_type(connection.cursor(SSArrowCursor, streaming=False), ArrowCursor)
    assert_type(connection.cursor(ArrowCursor, streaming=True), SSArrowCursor)
    assert_type(connection.cursor(PandasCursor), PandasCursor)
    assert_type(connection.cursor(SSPandasCursor), SSPandasCursor)
    assert_type(connection.cursor(PolarsCursor), PolarsCursor)
    assert_type(connection.cursor(SSPolarsCursor), SSPolarsCursor)
    with connection.transaction(SSArrowCursor, prepared=True) as arrow:
        assert_type(arrow, SSArrowCursor)
    with connection.transaction(PandasCursor, streaming=True) as pandas:
        assert_type(pandas, SSPandasCursor)
    with connection.transaction(SSPolarsCursor, streaming=streaming) as polars:
        assert_type(polars, PolarsCursor | SSPolarsCursor)

    assert_type(value.srid, int)
    assert_type(value.geometry_type, Literal[
        "Point", "LineString", "Polygon", "MultiPoint", "MultiLineString",
        "MultiPolygon", "GeometryCollection",
    ])
    assert_type(value.wkb, bytes)
    assert_type(value.is_empty, bool)
    assert_type(value.coordinates, tuple[Any, ...] | None)
    assert_type(value.geometries, tuple[Geometry, ...])
