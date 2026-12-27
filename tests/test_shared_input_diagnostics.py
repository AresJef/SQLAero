"""All JSON families use coordinates rather than per-type tracing adapters."""

# pyright: reportPrivateUsage=false


from datetime import datetime, tzinfo
import math

import pytest

from sqlaero import JSON, json_dumps, _sqlaero


def notes(error: BaseException) -> str:
    return "\n".join(getattr(error, "__notes__", ()))


@pytest.mark.parametrize("sql", [False, True])
def test_nested_fields_and_rows_locate_the_actual_nonfinite_value(sql: bool) -> None:
    source = {"orders": [{"amount": math.nan}]}
    with pytest.raises(ValueError) as caught:
        if sql:
            _sqlaero._bind_sql("SELECT %s", (JSON(source, allow_nan=False),))
        else:
            json_dumps(source, allow_nan=False)
    assert "while serializing JSON at data.orders[0].amount" in notes(caught.value)
    if sql:
        assert "args[0]" in notes(caught.value)


@pytest.mark.parametrize(("source", "location", "error_type"), [
    ({"a": [b"binary"]}, "data.a[0]", TypeError),
    ({None: 7}, "data[key#0]", TypeError),
    ({1: 7, "1": 8}, "data[key#1]", ValueError),
    ({"a\0x": object()}, 'data["a\\0x"]', TypeError),
])
def test_value_and_key_failures_keep_distinct_source_coordinates(source: object, location: str, error_type: type[Exception]) -> None:
    with pytest.raises(error_type) as caught:
        json_dumps(source)
    assert "while serializing JSON at " + location in notes(caught.value)


def test_the_original_protocol_exception_is_kept_and_located_once() -> None:
    original = MemoryError("actual offset protocol error")
    class Zone(tzinfo):
        def utcoffset(self, dt: datetime | None):
            raise original
    with pytest.raises(MemoryError) as caught:
        json_dumps({"orders": [{"created": datetime(2026, 1, 2, tzinfo=Zone())}]})
    assert caught.value is original
    assert notes(original).count("while serializing JSON at") == 1
    assert "data.orders[0].created" in notes(original)


def test_long_diagnostic_names_are_explicitly_bounded_not_copied_in_full() -> None:
    name = "😀" * 10000
    with pytest.raises(TypeError) as caught:
        json_dumps({name: object()})
    diagnostic = notes(caught.value)
    assert name not in diagnostic
    assert "entry#0" in diagnostic and "…" in diagnostic
    assert len(diagnostic) < 1000


def test_custom_preview_escapes_only_the_intrinsic_bounded_type_name() -> None:
    calls: list[str] = []

    class Hostile:
        def __repr__(self) -> str:
            calls.append("repr")
            return "unexpected"

        def __str__(self) -> str:
            calls.append("str")
            return "unexpected"

    Hostile.__name__ = "A\n\r\t\u2028" + "界" * 59 + "hidden" * 10000
    with pytest.raises(TypeError) as caught:
        _sqlaero._bind_sql("SELECT %s", [Hostile()])
    assert calls == []
    preview, = [note for note in caught.value.__notes__ if "value preview omitted" in note]
    assert preview.splitlines() == [preview]
    assert r"A\n\r\t\u{2028}" in preview
    assert preview.count("界") == 59 and "hidden" not in preview


@pytest.mark.parametrize("size", [64, 65, 1_000_000])
def test_text_preview_limits_source_characters_before_escaping(size: int) -> None:
    source = "😀\n" * (size // 2) + "x" * (size % 2)
    with pytest.raises(UnicodeEncodeError) as caught:
        _sqlaero._bind_sql("SELECT %s", [source], charset="ascii")
    assert caught.value.object is source
    preview, = [note for note in caught.value.__notes__ if "original length" in note]
    assert preview.splitlines() == [preview]
    assert preview.count("😀") == preview.count(r"\n") == 32
    assert ("[truncated]" in preview) == (size > 64)
    assert f"original length {size}" in preview


@pytest.mark.parametrize("size", [32, 33, 1_000_000])
def test_binary_preview_limits_source_bytes_before_escaping(size: int) -> None:
    from sqlaero.errors import OperationalError

    with pytest.raises(OperationalError) as caught:
        _sqlaero._bind_sql("SELECT %s", [b"\xff" * size], limit=30)
    preview, = [note for note in caught.value.__notes__ if "original length" in note]
    assert preview.count(r"\xff") == 32
    assert ("[truncated]" in preview) == (size > 32)
    assert f"original length {size}" in preview


@pytest.mark.parametrize("bits", [512, 513, 1_000_001])
def test_integer_preview_uses_the_full_magnitude_width(bits: int) -> None:
    from sqlaero.errors import DataError

    source = -((1 << (bits - 1)) + 7)
    with pytest.raises(DataError) as caught:
        _sqlaero._bind_sql("SELECT %s", (source,))
    assert caught.value.code == 65536
    diagnostic = notes(caught.value)
    if bits == 512:
        assert str(source) in diagnostic
    else:
        assert f"{bits} bits" in diagnostic and "value preview omitted" in diagnostic
    assert len(diagnostic) < 500
