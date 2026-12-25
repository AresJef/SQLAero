"""Native provider diagnostics retain full original text with bounded work."""

# pyright: reportPrivateUsage=false
from functools import partial
from typing import Any


import pytest
from sqlaero import _sqlaero
from tests._support.provider_control import DEADLINE_NS, check_primitive_control, interrupt_native

pytestmark = pytest.mark.optional_provider

pa = pytest.importorskip("pyarrow")


@pytest.mark.parametrize("kind", ["utf8", "large", "view", "dictionary"])
@pytest.mark.parametrize("prefix", ["a", "é", "中"])
def test_long_encoding_error_keeps_full_source_and_character_coordinates(kind: str, prefix: str) -> None:
    count = 256 * 1024 + 1
    source = prefix * count + "🙂\0tail"
    dtype = pa.string() if kind in ("utf8", "dictionary") else pa.large_string() if kind == "large" else pa.string_view()
    values = pa.array([source], type=dtype)
    if kind == "dictionary":
        values = pa.DictionaryArray.from_arrays(pa.array([0], type=pa.int8()), values)
    with pytest.raises(UnicodeEncodeError) as caught:
        _sqlaero._bind_sql("SELECT %s", values, charset="gbk")
    error = caught.value
    assert error.object == source
    assert (error.start, error.end) == (count, count + 1)
    assert "U+1F642" in error.reason
    assert "args[0]" in "\n".join(getattr(error, "__notes__", ()))


def test_error_payload_reconstruction_uses_the_original_operation_deadline() -> None:
    _sqlaero._bind_sql("SELECT %s", pa.array(["a"]), charset="ascii")
    # The incompatible first character reaches encoding failure immediately;
    # the full error payload still has substantial required source work.
    value = pa.array(["🙂" + "a" * (16 * 1024 * 1024)])
    interrupt_native(partial(_sqlaero._bind_sql, "SELECT %s", value, charset="ascii", timeout_ns=DEADLINE_NS), None)
    assert _sqlaero._bind_sql("SELECT %s", pa.array(["a"]), charset="ascii") == [b"\x03SELECT 'a'"]


def test_original_signal_is_preserved_while_reconstructing_the_error_payload() -> None:
    class InterruptedDiagnostic(Exception):
        pass
    original = InterruptedDiagnostic("original diagnostic signal")
    _sqlaero._bind_sql("SELECT %s", pa.array(["a"]), charset="ascii")
    value = pa.array(["🙂" + "a" * (16 * 1024 * 1024)])
    interrupt_native(partial(_sqlaero._bind_sql, "SELECT %s", value, charset="ascii"), original)
    assert _sqlaero._bind_sql("SELECT %s", pa.array(["a"]), charset="ascii") == [b"\x03SELECT 'a'"]


@pytest.mark.parametrize("provider", ["arrow", "pandas"])
@pytest.mark.parametrize("layout", ["generic", "short-first", "fast"])
def test_primitive_provider_blocks_preserve_control(provider: str, layout: str) -> None:
    np = pytest.importorskip("numpy")
    dtype = pa.int8() if layout == "generic" else pa.int64()
    array = pa.array(np.full(4 * 1024 * 1024, 7, dtype=dtype.to_pandas_dtype()))

    def wrap(value: Any) -> Any:
        chunks = [value[:17], value[17:]] if layout == "short-first" else [value]
        if provider == "arrow":
            return pa.chunked_array(chunks) if len(chunks) > 1 else value
        pd = pytest.importorskip("pandas")
        return pd.Series(pa.chunked_array(chunks), dtype=pd.ArrowDtype(dtype))

    short, value = wrap(array[:768]), wrap(array)
    check_primitive_control(short, value)
