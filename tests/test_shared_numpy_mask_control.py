"""Mask identity and owner checks share the existing operation boundaries."""

# pyright: reportPrivateUsage=false


from datetime import datetime, timedelta, tzinfo

import pytest

from sqlaero import Cursor, DictCursor, SSCursor, SSDictCursor, _sqlaero, json_dumps
from tests._support.mysql_env import live, requires_mysql

pytestmark = pytest.mark.optional_provider

np = pytest.importorskip("numpy")


@pytest.mark.parametrize("provider", ["numpy", "pandas"])
@pytest.mark.parametrize("target", ["json", "mysql"])
@pytest.mark.parametrize("raise_original", [False, True])
@pytest.mark.parametrize("trigger", [8, 16, 32])
def test_long_mask_dictionary_callback_preserves_source_error(
    provider: str, target: str, raise_original: bool, trigger: int,
) -> None:
    # A long source crosses several bounded native work units. The failure
    # must survive whenever its actual callback runs; per-cell lookup counts
    # are not part of the public contract.
    length = 4096
    if provider == "numpy":
        source = np.ma.array(np.arange(length), mask=np.zeros(length, dtype=bool))
    else:
        pd = pytest.importorskip("pandas")
        source = pd.array(np.arange(length), dtype="Int64")
    namespace = source.__dict__
    original_mask = namespace.pop("_mask")
    original_error = MemoryError("original long mask dictionary callback")

    class MaskKey:
        calls: int = 0
        fired: bool = False

        def __hash__(self) -> int:
            return hash("_mask")

        def __eq__(self, other: object) -> bool:
            if other != "_mask":
                return False
            self.calls += 1
            if self.calls >= trigger and not self.fired:
                self.fired = True
                if raise_original:
                    raise original_error
                namespace[self] = np.ones(length, dtype=bool)
            return True

    key = MaskKey()
    namespace[key] = original_mask
    with pytest.raises(MemoryError if raise_original else BufferError) as caught:
        if target == "json":
            json_dumps(source)
        else:
            _sqlaero._encode_value(source)
    assert key.fired
    if raise_original:
        assert caught.value is original_error
    else:
        assert "mask changed" in str(caught.value)


@pytest.mark.parametrize("change", ["shape", "dtype", "missing", "object"])
def test_invalid_actual_mask_storage_is_rejected(change: str) -> None:
    value = np.ma.array([7, 8], mask=[False, True])
    if change == "shape":
        value.__dict__["_mask"] = np.array([False])
    elif change == "dtype":
        value.__dict__["_mask"] = np.array([0, 1], dtype="i8")
    elif change == "missing":
        del value.__dict__["_mask"]
    else:
        value.__dict__["_mask"] = object()
    with pytest.raises(TypeError, match="mask"):
        json_dumps(value)


@pytest.mark.parametrize("target", ["json", "mysql"])
@pytest.mark.parametrize("replace_dictionary", [False, True])
@pytest.mark.parametrize("raise_original", [False, True])
def test_mask_replacement_after_payload_callback_is_not_reused(
    target: str, replace_dictionary: bool, raise_original: bool,
) -> None:
    original = MemoryError("original mask source protocol")
    source = np.ma.array([None, object()], dtype=object, mask=[False, True])

    class Zone(tzinfo):
        def utcoffset(self, value: datetime | None) -> timedelta:
            if replace_dictionary:
                namespace = dict(source.__dict__)
                namespace["_mask"] = np.array([False, False])
                source.__dict__ = namespace
            else:
                source.mask = [False, False]
            if raise_original:
                raise original
            return timedelta(0)

    source.data[0] = datetime(2026, 1, 2, tzinfo=Zone())
    with pytest.raises(MemoryError if raise_original else BufferError) as caught:
        if target == "json":
            json_dumps(source)
        else:
            _sqlaero._encode_value(source)
    if raise_original:
        assert caught.value is original
    else:
        assert "mask changed" in str(caught.value)


@requires_mysql
@pytest.mark.parametrize("label", ["84", "97"])
@pytest.mark.parametrize("kind", [Cursor, DictCursor, SSCursor, SSDictCursor])
@pytest.mark.parametrize("prepared", [False, True])
def test_actual_database_stores_masked_values_as_null(label: str, kind: type, prepared: bool) -> None:
    with live(label) as connection:
        with connection.cursor(kind, prepared=prepared) as current:
            current.execute("CREATE TEMPORARY TABLE mask_facts (id INT AUTO_INCREMENT PRIMARY KEY, value INT)")
            value = np.ma.array([7, 999, 8], mask=[False, True, False])
            current.execute("INSERT INTO mask_facts(value) VALUES (%s)", value, many=True)
            current.execute("INSERT INTO mask_facts(value) VALUES (%s)", np.ma.array(123, mask=True))
        with connection.cursor() as check:
            check.execute("SELECT value FROM mask_facts ORDER BY id")
            assert check.fetchall() == ((7,), (None,), (8,), (None,))


@pytest.mark.parametrize("source_kind", ["array", "enum", "masked", "mask", "record", "nullable"])
@pytest.mark.parametrize("failure", ["pending", "custom", "interrupt", "memory", "detached"])
def test_mask_qualification_preserves_readiness_failures(
    source_kind: str, failure: str, monkeypatch: pytest.MonkeyPatch,
) -> None:
    from enum import Enum
    import sys
    from typing import Any

    class ProbeError(Exception):
        pass

    class ArrEnum(np.ndarray, Enum):
        def __new__(cls, value: int) -> Any:
            member = np.array(value).view(cls)
            member._value_ = 91
            return member

        X = 7

    child = type("MaskView", (np.ndarray,), {})
    source: Any
    if source_kind == "array":
        source = np.array([7]).view(child)
    elif source_kind == "enum":
        source = np.empty((), dtype=object)
        source[()] = ArrEnum.X
    elif source_kind == "nullable":
        pd = pytest.importorskip("pandas")
        source = pd.array([7, None], dtype="Int64")
    elif source_kind == "record":
        source = np.ma.array([(7,)], dtype=[("x", "i4")], mask=[(True,)])
    else:
        source = np.ma.array([7], mask=[True])

    module = np.ma
    original = {"custom": ProbeError(), "interrupt": KeyboardInterrupt(), "memory": MemoryError()}.get(failure)
    modules = sys.modules

    class Spec:
        @property
        def _initializing(self) -> bool:
            if original is not None:
                raise original
            if failure == "detached":
                sys.modules = modules.copy()
                return False
            return True

    if source_kind in ("record", "mask"):
        # Arm the fault only after the outer MaskedArray was classified.
        class MaskKey:
            def __hash__(self) -> int:
                return hash("_mask")

            def __eq__(self, other: object) -> bool:
                if other == "_mask":
                    monkeypatch.setattr(module, "__spec__", Spec())
                    return True
                return False

        source.__dict__[MaskKey()] = source.__dict__.pop("_mask").view(child)
    else:
        if source_kind == "nullable":
            source.__dict__["_mask"] = source.__dict__["_mask"].view(child)
        monkeypatch.setattr(module, "__spec__", Spec())

    try:
        with pytest.raises(type(original) if original is not None else TypeError) as caught:
            json_dumps(source)
    finally:
        sys.modules = modules
    if original is not None:
        assert caught.value is original
    elif failure == "pending":
        assert "NumPy mask types are still initializing" in str(caught.value)
    else:
        assert "detached sys.modules" in str(caught.value)
