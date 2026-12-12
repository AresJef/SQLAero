"""Target schema admission is independent of missing category/level codes."""

# pyright: reportPrivateUsage=false
from typing import Any, cast
from collections.abc import Callable


import pytest
from sqlaero import _sqlaero, json_dumps

pd = pytest.importorskip("pandas")
np = pytest.importorskip("numpy")
pa = pytest.importorskip("pyarrow")


@pytest.mark.parametrize("family", ["complex", "arrow_binary", "arrow_unknown"])
@pytest.mark.parametrize("kind", ["category", "multi"])
@pytest.mark.parametrize("empty", [False, True])
def test_unused_declared_schema_is_admitted_without_acquiring_label_values(family: str, kind: str, empty: bool, monkeypatch: pytest.MonkeyPatch, record_property: Callable[[str, object], None]) -> None:
    if family == "complex":
        labels = pd.Index(np.array([] if empty else [1 + 2j], dtype="complex128"))
    else:
        dtype = pa.binary() if family == "arrow_binary" else pa.float16()
        labels = pd.Index(pd.array([] if empty else [b"a"] if family == "arrow_binary" else [1.0], dtype=pd.ArrowDtype(dtype)))
    try:
        value = pd.Categorical.from_codes([-1, -1], categories=labels) if kind == "category" else pd.MultiIndex(levels=[labels], codes=[[-1, -1]], verify_integrity=False)
    except TypeError as error:
        # Pandas3.1.0's float16 Index uniqueness engine rejects this actual
        # source before SQLAero runs. If a provider version permits it, the
        # ordinary product assertions below still apply.
        if family != "arrow_unknown" or kind != "category" or "expected numpy.ndarray, got ArrowExtensionArray" not in str(error):
            raise
        record_property("verification_boundary", "provider-construction-only")
        record_property("provider_error", str(error))
        record_property("provider_versions", f"pandas={pd.__version__};pyarrow={pa.__version__}")
        return
    def forbidden(self: Any):
        raise AssertionError("unreferenced label values were acquired")
    monkeypatch.setattr(pd.Index, "array", property(forbidden))
    with pytest.raises(TypeError, match="dtype|schema|[Bb]inary"):
        json_dumps(value)
    if family == "arrow_binary":
        assert _sqlaero._escape_projection(value, many=True) == (["NULL", "NULL"] if kind == "category" else [("NULL",), ("NULL",)])
    else:
        with pytest.raises(TypeError, match="dtype|schema"):
            _sqlaero._escape_projection(value)


def test_generic_object_labels_are_not_eagerly_examined_when_unused(monkeypatch: pytest.MonkeyPatch) -> None:
    labels = pd.Index([object()], dtype=object)
    value = pd.Categorical.from_codes([-1, -1], categories=labels)
    def forbidden(self: Any):
        raise AssertionError("unreferenced Object labels were acquired")
    monkeypatch.setattr(pd.Index, "array", property(forbidden))
    assert json_dumps(value) == b"[null,null]"


@pytest.mark.parametrize("dtype", ["string[python]", "string[pyarrow]", "Int64", "datetime64[ns]"])
def test_supported_declared_labels_do_not_need_their_value_array_when_unused(dtype: Any, monkeypatch: pytest.MonkeyPatch) -> None:
    labels = pd.Index(pd.array(["a"] if dtype.startswith("string") else [7], dtype=dtype))
    value = pd.Categorical.from_codes([-1, -1], categories=labels)
    def forbidden(self: Any):
        raise AssertionError("unreferenced typed labels were acquired")
    monkeypatch.setattr(pd.Index, "array", property(forbidden))
    assert json_dumps(value) == b"[null,null]"


@pytest.mark.parametrize("category", [True, False])
@pytest.mark.parametrize("module,key", [(pa, "DataType"), (pa.lib, "DataType"), (pa.lib, "TimestampType")])
@pytest.mark.parametrize("missing", [True, False])
def test_declared_arrow_requires_real_exports_without_lazy_lookup(
    category: bool, module: Any, key: str, missing: bool, monkeypatch: pytest.MonkeyPatch,
) -> None:
    labels = pd.Index(pd.array([1], dtype=pd.ArrowDtype(pa.timestamp("us"))))
    source = (pd.Categorical.from_codes([-1], categories=labels) if category else
              pd.MultiIndex(levels=[labels], codes=[[-1]], verify_integrity=False))
    assert json_dumps(source) == (b"[null]" if category else b"[[null]]")
    calls: list[str] = []

    def forbidden(name: str) -> Any:
        calls.append(name)
        raise AssertionError(name)

    namespace = cast(dict[str, Any], vars(module))
    if missing:
        monkeypatch.delitem(namespace, key)
    else:
        monkeypatch.setitem(namespace, key, type(key, (), {"__module__": "pyarrow.lib"}))
    monkeypatch.setitem(namespace, "__getattr__", forbidden)
    with pytest.raises(TypeError, match="declared Arrow"):
        json_dumps(source)
    assert calls == []


@pytest.mark.parametrize("forge_base", [True, False])
def test_declared_arrow_dual_impostor_cannot_export(forge_base: bool, monkeypatch: pytest.MonkeyPatch) -> None:
    labels = pd.Index(pd.array([1], dtype=pd.ArrowDtype(pa.int64())))
    source = pd.Categorical.from_codes([-1], categories=labels)
    calls: list[str] = []

    def forbidden(self: Any) -> None:
        calls.append("export")
        raise AssertionError("impostor export")

    key = "DataType" if forge_base else "TimestampType"
    base = object if forge_base else pa.DataType
    impostor = type(key, (base,), {"__module__": "pyarrow.lib", "__arrow_c_schema__": forbidden})
    monkeypatch.setattr(labels.dtype, "pyarrow_dtype", impostor.__new__(impostor))
    for module in (pa, pa.lib):
        monkeypatch.setitem(cast(dict[str, Any], vars(module)), key, impostor)
    with pytest.raises(TypeError, match="declared Arrow"):
        json_dumps(source)
    assert calls == []


@pytest.mark.parametrize("dtype", [
    pa.int64(), pa.list_(pa.int64()), pa.large_list(pa.string()), pa.list_(pa.int32(), 2),
    pa.struct([("x", pa.list_(pa.int32()))]), pa.timestamp("ns", "UTC"), pa.duration("us"),
    pa.time32("s"), pa.time64("us"), pa.decimal32(6), pa.decimal64(10), pa.decimal128(20),
    pa.decimal256(40), pa.dictionary(pa.int32(), pa.string()), pa.binary(4),
])
def test_declared_native_dtype_allows_library_only_subclass(dtype: Any, monkeypatch: pytest.MonkeyPatch) -> None:
    labels = pd.Index(pd.array([], dtype=pd.ArrowDtype(dtype)))
    source = pd.MultiIndex(levels=[labels], codes=[[-1]], verify_integrity=False)
    binary = pa.types.is_fixed_size_binary(dtype)
    if type(dtype) is not pa.DataType:
        monkeypatch.delitem(cast(dict[str, Any], vars(pa)), type(dtype).__name__, raising=False)
    calls: list[str] = []

    def forbidden(name: str) -> None:
        calls.append(name)
        raise AssertionError(name)

    monkeypatch.setitem(cast(dict[str, Any], vars(pa)), "__getattr__", forbidden)
    if binary:
        assert _sqlaero._escape_projection(source, many=True) == [("NULL",)]
        with pytest.raises(TypeError, match="[Bb]inary"):
            json_dumps(source)
    else:
        assert json_dumps(source) == b"[[null]]"
    assert calls == []


@pytest.mark.parametrize("chunked", [False, True])
@pytest.mark.parametrize("expected,actual", [(1, 2), (2, 1), (1, 0), (2, 2)])
@pytest.mark.parametrize("category", [False, True])
def test_pandas_arrow_export_length_before_read(
    expected: int, actual: int, chunked: bool, category: bool, monkeypatch: pytest.MonkeyPatch,
) -> None:
    storage = pd.array(range(expected), dtype=pd.ArrowDtype(pa.int64()))
    source = (pd.Categorical.from_codes([expected - 1, 0, -1], categories=pd.Index(storage))
              if category else pd.Series(storage))
    values = pa.array(range(actual), type=pa.int64())
    result = pa.chunked_array([values[:1], values[:0], values[1:]]) if chunked else values
    calls = 0

    def export(self: Any) -> Any:
        nonlocal calls
        calls += 1
        return result

    monkeypatch.setattr(pd.arrays.ArrowExtensionArray, "__arrow_array__", export)
    if expected != actual:
        with pytest.raises(TypeError, match="length"):
            json_dumps(source)
    else:
        assert json_dumps(source) == (b"[1,0,null]" if category else b"[0,1]")
        assert calls == 1
        calls = 0
        assert _sqlaero._escape_projection(source, many=True) == (["1", "0", "NULL"] if category else ["0", "1"])
    assert calls == 1
