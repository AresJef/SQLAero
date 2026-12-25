"""Declared unsupported label schemas cannot disappear behind missing codes."""

# pyright: reportPrivateUsage=false


from typing import Any

import pytest
from sqlaero import _sqlaero, json_dumps

pytestmark = pytest.mark.optional_provider

pd = pytest.importorskip("pandas")
np = pytest.importorskip("numpy")


@pytest.mark.parametrize("family", ["period", "interval"])
@pytest.mark.parametrize("kind", ["category", "series", "frame", "multi"])
def test_missing_codes_do_not_hide_unsupported_label_schema(family: str, kind: str) -> None:
    labels = pd.period_range("2026-01-01", periods=2, freq="D") if family == "period" else pd.IntervalIndex.from_breaks([0, 1, 2])
    value = pd.Categorical.from_codes([-1, -1], categories=labels)
    if kind == "series":
        value = pd.Series(value)
    elif kind == "frame":
        value = pd.DataFrame({"value": value})
    elif kind == "multi":
        value = pd.MultiIndex(levels=[pd.CategoricalIndex(value)], codes=[[-1, -1]], verify_integrity=False)
    with pytest.raises(TypeError, match="declared Pandas extension dtype"):
        json_dumps(value)
    with pytest.raises(TypeError, match="declared Pandas extension dtype"):
        _sqlaero._escape_projection(value)


@pytest.mark.parametrize("kind", ["category", "multi"])
@pytest.mark.parametrize("empty", [False, True])
def test_unused_complex_schema_rejects_missing_codes(kind: str, empty: bool, monkeypatch: pytest.MonkeyPatch) -> None:
    labels = pd.Index(np.array([] if empty else [1 + 2j], dtype="complex128"))
    value = (pd.Categorical.from_codes([-1, -1], categories=labels) if kind == "category" else
             pd.MultiIndex(levels=[labels], codes=[[-1, -1]], verify_integrity=False))

    def forbidden(self: Any) -> None:
        raise AssertionError("unreferenced label values were acquired")

    monkeypatch.setattr(pd.Index, "array", property(forbidden))
    with pytest.raises(TypeError, match="dtype|schema"):
        json_dumps(value)
    with pytest.raises(TypeError, match="dtype|schema"):
        _sqlaero._escape_projection(value)


def test_generic_object_labels_are_not_eagerly_examined_when_unused(monkeypatch: pytest.MonkeyPatch) -> None:
    labels = pd.Index([object()], dtype=object)
    value = pd.Categorical.from_codes([-1, -1], categories=labels)
    def forbidden(self: Any):
        raise AssertionError("unreferenced Object labels were acquired")
    monkeypatch.setattr(pd.Index, "array", property(forbidden))
    assert json_dumps(value) == b"[null,null]"


@pytest.mark.parametrize("dtype", ["string[python]", "Int64", "datetime64[ns]"])
def test_supported_declared_labels_do_not_need_their_value_array_when_unused(dtype: Any, monkeypatch: pytest.MonkeyPatch) -> None:
    labels = pd.Index(pd.array(["a"] if dtype.startswith("string") else [7], dtype=dtype))
    value = pd.Categorical.from_codes([-1, -1], categories=labels)
    def forbidden(self: Any):
        raise AssertionError("unreferenced typed labels were acquired")
    monkeypatch.setattr(pd.Index, "array", property(forbidden))
    assert json_dumps(value) == b"[null,null]"
