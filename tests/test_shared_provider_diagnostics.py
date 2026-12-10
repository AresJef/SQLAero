"""Native provider diagnostics retain full original text with bounded work."""

# pyright: reportPrivateUsage=false
from types import FrameType
from typing import Any


import pytest
from sqlaero import _sqlaero, json_dumps
from _native_signal import NativeAlarm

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
    with pytest.raises(_sqlaero.OperationalTimeoutError):
        _sqlaero._bind_sql("SELECT %s", value, charset="ascii", timeout_ns=5_000_000)


def test_original_signal_is_preserved_while_reconstructing_the_error_payload() -> None:
    class InterruptedDiagnostic(Exception):
        pass
    original = InterruptedDiagnostic("original diagnostic signal")
    _sqlaero._bind_sql("SELECT %s", pa.array(["a"]), charset="ascii")
    value = pa.array(["🙂" + "a" * (16 * 1024 * 1024)])
    def interrupt(signum: int, frame: FrameType | None):
        raise original
    alarm = NativeAlarm(interrupt)
    try:
        alarm.start(0.005)
        with pytest.raises(InterruptedDiagnostic) as caught:
            _sqlaero._bind_sql("SELECT %s", value, charset="ascii")
        assert caught.value is original
    finally:
        alarm.close()


@pytest.mark.parametrize("provider", ["arrow", "pandas", "polars"])
@pytest.mark.parametrize("layout", ["generic", "short-first", "fast"])
def test_primitive_provider_blocks_preserve_control(provider: str, layout: str) -> None:
    np = pytest.importorskip("numpy")
    dtype = pa.int8() if layout == "generic" else pa.int64()
    array = pa.array(np.full(4 * 1024 * 1024, 7, dtype=dtype.to_pandas_dtype()))

    def wrap(value: Any) -> Any:
        chunks = [value[:17], value[17:]] if layout == "short-first" else [value]
        if provider == "arrow":
            return pa.chunked_array(chunks) if len(chunks) > 1 else value
        if provider == "pandas":
            pd = pytest.importorskip("pandas")
            return pd.Series(pa.chunked_array(chunks), dtype=pd.ArrowDtype(dtype))
        pl = pytest.importorskip("polars")
        return pl.concat([pl.from_arrow(chunk) for chunk in chunks], rechunk=False)

    short, value = wrap(array[:768]), wrap(array)
    sql = "SELECT %s"
    expected = [7] * 768
    assert _sqlaero._bind_sql(sql, (short,)) == _sqlaero._bind_sql(sql, (expected,))
    assert json_dumps(short) == b"[" + b"7," * 767 + b"7]"

    original = RuntimeError("original signal during primitive provider consumption")

    def bind(source: Any) -> Any:
        return _sqlaero._bind_sql(sql, (source,))

    def interrupt(signum: int, frame: FrameType | None) -> None:
        if frame is not None and frame.f_code in (
            bind.__code__, test_primitive_provider_blocks_preserve_control.__code__,
        ):
            alarm.cancel()
            raise original

    alarm = NativeAlarm(interrupt)
    try:
        for encode in (bind, json_dumps):
            with pytest.raises(RuntimeError) as caught:
                alarm.start(0.002, 0.002, wait_ready=True)
                encode(value)
            assert caught.value is original
            assert encode(short) == encode(expected)
    finally:
        alarm.close()
    with pytest.raises(_sqlaero.OperationalTimeoutError):
        _sqlaero._bind_sql(sql, (value,), timeout_ns=2_000_000)
    assert _sqlaero._bind_sql(sql, (short,)) == _sqlaero._bind_sql(sql, (expected,))
