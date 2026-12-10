"""Named records keep real tuple slots and original base-field metadata."""

# pyright: reportPrivateUsage=false


from collections import namedtuple
import ctypes
from datetime import datetime, timedelta, tzinfo
import gc
import sys
from typing import NamedTuple
import weakref

import pytest

from sqlaero import JSON, _sqlaero, json_dumps


def _type_namespace(cls: type[object]) -> object:
    get_dict = ctypes.pythonapi.PyType_GetDict
    get_dict.argtypes = [ctypes.py_object]
    get_dict.restype = ctypes.c_void_p
    decref = ctypes.pythonapi.Py_DecRef
    decref.argtypes = [ctypes.c_void_p]
    decref.restype = None
    pointer = get_dict(cls)
    assert pointer is not None
    try:
        return ctypes.cast(pointer, ctypes.py_object).value
    finally:
        # Balance PyType_GetDict's new reference. ctypes.value retains its own.
        decref(pointer)


def test_named_records_and_plain_tuple_subclasses_balance_type_namespace_references() -> None:
    class Point(NamedTuple):
        x: int
        y: int

    class Plain(tuple[int, ...]):
        pass

    point = Point(1, 2)
    point_namespace = _type_namespace(Point)
    plain_namespace = _type_namespace(Plain)
    tuple_namespace = _type_namespace(tuple)
    point_refs = sys.getrefcount(point_namespace)
    plain_refs = sys.getrefcount(plain_namespace)
    tuple_refs = sys.getrefcount(tuple_namespace)

    for _ in range(3):
        assert json_dumps([Point(1, 2)] * 100) == b"[" + b",".join([b'{"x":1,"y":2}'] * 100) + b"]"
        assert _sqlaero._encode_native_scalar(JSON(point)) == br"""'{\"x\":1,\"y\":2}'"""
        assert json_dumps(Plain((1, 2))) == b"[1,2]"

    assert sys.getrefcount(point_namespace) == point_refs
    assert sys.getrefcount(plain_namespace) == plain_refs
    assert sys.getrefcount(tuple_namespace) == tuple_refs


def test_serialized_dynamic_named_record_classes_and_namespaces_are_collected() -> None:
    classes: list[weakref.ReferenceType[type[object]]] = []
    namespace_ids: set[int] = set()
    gc_was_enabled = gc.isenabled()
    gc.disable()
    try:
        for _ in range(12):
            class Temporary(NamedTuple):
                value: int

            namespace = _type_namespace(Temporary)
            assert gc.is_tracked(namespace)
            namespace_ids.add(id(namespace))
            assert json_dumps(Temporary(7)) == b'{"value":7}'
            classes.append(weakref.ref(Temporary))
            del namespace, Temporary

        gc.collect()
        assert all(ref() is None for ref in classes)
        # CPython can clear a leaked dictionary while collecting its class.
        assert not any(type(obj) is dict and id(obj) in namespace_ids for obj in gc.get_objects())
    finally:
        if gc_was_enabled:
            gc.enable()


@pytest.mark.parametrize(("value", "expected"), [
    (namedtuple("Point", "x y")(7, 8), b'{"x":7,"y":8}'),  # pyright: ignore[reportUntypedNamedTuple]  # Exercise collections' real factory.
    (namedtuple("Box", "payload")({"x": 7, "y": 8}), b'{"payload":{"x":7,"y":8}}'),  # pyright: ignore[reportUntypedNamedTuple]  # Exercise collections' real factory.
    (namedtuple("Empty", "")(), b"{}"),  # pyright: ignore[reportUntypedNamedTuple]  # Exercise collections' real factory.
    (namedtuple("Renamed", ["bad field"], rename=True)(7), b'{"_0":7}'),  # pyright: ignore[reportUntypedNamedTuple]  # Exercise collections' real factory.
])
def test_named_records_are_field_objects_at_root_and_nested(value: object, expected: bytes) -> None:
    assert json_dumps(value) == expected
    assert json_dumps([value]) == b"[" + expected + b"]"


def test_typing_namedtuple_uses_the_same_record_contract() -> None:
    class Point(NamedTuple):
        x: int
        y: int
    assert json_dumps(Point(7, 8)) == b'{"x":7,"y":8}'


def test_named_record_subclasses_ignore_field_iteration_and_attribute_replacements() -> None:
    Point = namedtuple("Point", "x y")  # pyright: ignore[reportUntypedNamedTuple]  # Exercise collections' real factory.
    def forbidden(*args: object):
        raise AssertionError("replacement namedtuple access must not execute")
    Child = type("Child", (Point,), {
        "x": property(forbidden), "__getitem__": forbidden, "__iter__": forbidden,
        "__len__": forbidden, "_asdict": forbidden, "_fields": property(forbidden),
    })
    source = Child(7, 8)
    assert json_dumps(source) == b'{"x":7,"y":8}'
    assert _sqlaero._bind_sql("SELECT %s,%s", source) == [b"\x03SELECT 7,8"]
    assert _sqlaero._bind_sql("SELECT %s", source, many=True) == [b"\x03SELECT 7", b"\x03SELECT 8"]


def test_tuple_storage_alone_does_not_make_arbitrary_attributes_a_record_schema() -> None:
    class Plain(tuple[object, ...]):
        _fields = ("name",)
    assert json_dumps(Plain((7,))) == b"[7]"


def test_record_field_values_use_the_same_bounded_error_coordinates() -> None:
    source = namedtuple("Box", "payload")({"amount": float("nan")})  # pyright: ignore[reportUntypedNamedTuple]  # Exercise collections' real factory.
    with pytest.raises(ValueError) as caught:
        json_dumps(source, allow_nan=False)
    assert "data.payload.amount" in "\n".join(caught.value.__notes__)


@pytest.mark.parametrize("fields", [("x",), ["x", "y"], ("x", True)])
def test_invalid_named_record_metadata_does_not_fall_back_to_a_value_array(fields: tuple[object, ...] | list[object]) -> None:
    Point = namedtuple("Point", "x y")  # pyright: ignore[reportUntypedNamedTuple]  # Exercise collections' real factory.
    setattr(Point, "_fields", fields)
    with pytest.raises(TypeError, match="field"):
        json_dumps(Point(7, 8))
    assert _sqlaero._bind_sql("SELECT %s,%s", Point(7, 8)) == [b"\x03SELECT 7,8"]


def test_duplicate_record_names_share_the_object_collision_rule() -> None:
    Point = namedtuple("Point", "x y")  # pyright: ignore[reportUntypedNamedTuple]  # Exercise collections' real factory.
    Point._fields = ("x", "x")
    with pytest.raises(ValueError, match="collid"):
        json_dumps(Point(7, 8))


def test_record_cache_observes_schema_replaced_by_a_field_callback() -> None:
    class Point(NamedTuple):
        stamp: int | datetime

    class Rename(tzinfo):
        def utcoffset(self, dt: datetime | None) -> timedelta:
            setattr(Point, "_fields", ("renamed",))
            return timedelta(0)

    assert json_dumps([Point(1), Point(datetime(2026, 1, 1, tzinfo=Rename())), Point(3)]) == (
        b'[{"stamp":1},{"stamp":"2026-01-01T00:00:00+00:00"},{"renamed":3}]'
    )
