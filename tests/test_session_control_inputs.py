"""Thin control inputs stay native and preserve their specified protocols."""

# pyright: reportPrivateUsage=false

from functools import partial
from types import FrameType
from typing import Any, Never, Protocol, cast
import re

import pytest
from tests._native_signal import NativeAlarm, native_call_offsets
from sqlaero import CustomEscape, _sqlaero, connect


class ControlProbes(Protocol):
    """Test-only entry points outside the installed public declarations."""

    def _savepoint_request(self, name: object, **options: Any) -> bytes: ...
    def _prepare_init_sql(self, value: object) -> list[str]: ...
    def _sql_utf8(self, source: str, **options: Any) -> bytes: ...
    def _plan_sql(self, sql: str, args: object, **options: Any) -> list[tuple[bytes, int, int, bool]]: ...


probes = cast(ControlProbes, _sqlaero)


def request(name: object, **options: Any) -> bytes:
    return probes._savepoint_request(name, **options)


def initialize(value: object = None) -> list[str]:
    return probes._prepare_init_sql(value)


@pytest.mark.parametrize(("action", "prefix"), [("create", b"SAVEPOINT "),
                                                ("rollback", b"ROLLBACK TO SAVEPOINT "),
                                                ("release", b"RELEASE SAVEPOINT ")])
def test_savepoint_quotes_one_original_identifier(action: str, prefix: bytes) -> None:
    assert request(" x`'; SELECT 1 \\ ", action=action) == b"\x03" + prefix + b"` x``'; SELECT 1 \\ `"
    assert request("表`〜", action=action, charset="sjis") == b"\x03" + prefix + b"`\x95\x5c``\x81\x60`"


class NameString(str):
    def __str__(self) -> str:
        raise AssertionError("savepoint names use base string contents")

    def __len__(self) -> int:
        raise AssertionError("savepoint names use base string length")


def test_savepoint_name_subclass_uses_base_contents_without_escape_protocols() -> None:
    assert request(NameString("real`name")) == b"\x03SAVEPOINT `real``name`"


@pytest.mark.parametrize("name", [None, 1, b"bytes", object()])
def test_savepoint_wrong_types_are_local_type_errors(name: object) -> None:
    with pytest.raises(TypeError, match="name"):
        request(name)


@pytest.mark.parametrize("name", ["", "a\0b"])
def test_savepoint_empty_and_nul_names_are_local_value_errors(name: str) -> None:
    with pytest.raises(ValueError, match="name"):
        request(name)


def test_savepoint_encoding_and_whole_request_limits_preserve_positions() -> None:
    text = "中😀"
    with pytest.raises(UnicodeEncodeError) as failure:
        request(text, charset="utf8mb3")
    assert failure.value.object is text
    assert (failure.value.encoding, failure.value.start, failure.value.end) == ("utf8mb3", 1, 2)
    expected = b"\x03SAVEPOINT `a``b`"
    assert request("a`b", limit=len(expected)) == expected
    from sqlaero.errors import OperationalError
    with pytest.raises(OperationalError):
        request("a`b", limit=len(expected) - 1)


def test_init_sql_is_finite_ordered_rust_owned_text_without_semicolon_splitting() -> None:
    assert initialize() == []
    assert initialize(None) == []
    with pytest.raises(ValueError, match="init_sql"):
        initialize([])
    with pytest.raises(ValueError, match="init_sql"):
        initialize(())
    assert initialize("SELECT 1; SELECT 2") == ["SELECT 1; SELECT 2"]
    assert initialize(("SET @x=1", "SELECT @x")) == ["SET @x=1", "SELECT @x"]
    assert initialize("SELECT '\x00'") == ["SELECT '\x00'"]
    assert initialize(NameString("SELECT 'base'")) == ["SELECT 'base'"]


class SQLList(list[str]):
    def __iter__(self) -> Any:
        raise AssertionError("init_sql reads base finite sequence")

    def __getitem__(self, _index: Any) -> Never:
        raise AssertionError("init_sql reads base finite sequence")


def test_init_sql_reads_base_finite_sequence_without_user_iteration() -> None:
    assert initialize(SQLList(["SELECT 1", "SELECT 2"])) == ["SELECT 1", "SELECT 2"]


@pytest.mark.parametrize("value", [b"SELECT 1", iter(["SELECT 1"]), 1, object()])
def test_init_sql_rejects_unsupported_carriers_without_iterating(value: object) -> None:
    with pytest.raises(TypeError, match="init_sql"):
        initialize(value)


@pytest.mark.parametrize(("value", "kind", "label"), [("", ValueError, "init_sql"),
    (["SELECT 1", ""], ValueError, "init_sql[1]"),
    (["SELECT 1", None], TypeError, "init_sql[1]"), ([b"SELECT 1"], TypeError, "init_sql[0]")])
def test_init_sql_member_errors_identify_the_original_step(value: object, kind: type[Exception], label: str) -> None:
    with pytest.raises(kind, match=re.escape(label)):
        initialize(value)


def test_control_long_values_keep_original_unicode_positions_and_work_checks() -> None:
    text = "中" * 100_000 + "😀"
    with pytest.raises(UnicodeEncodeError) as failure:
        request(text, charset="utf8mb3")
    assert failure.value.object is text and (failure.value.start, failure.value.end) == (100_000, 100_001)
    from sqlaero.errors import OperationalTimeoutError
    with pytest.raises(OperationalTimeoutError):
        request("x" * 300_000, timeout_ns=1)
    sql = "SELECT '" + "中" * 100_000 + "'"
    assert initialize([sql, "SELECT 2"]) == [sql, "SELECT 2"]


def test_native_rust_sql_source_encoding_adds_no_quotes_or_command_and_preserves_prefix() -> None:
    encode = probes._sql_utf8
    assert encode("SELECT '中' \\ %s %%") == "SELECT '中' \\ %s %%".encode()
    assert encode("é'\\", charset="latin1", prefix=b"\x03") == b"\x03\xe9'\\"
    assert encode("\\", charset="sjis") == b"\x81\x5f"
    assert encode("", prefix=b"kept") == b"kept"


def test_native_rust_sql_source_encoding_checks_complete_size_work_and_global_error_offset() -> None:
    encode = probes._sql_utf8
    source = "中" * 100_000 + "😀"
    with pytest.raises(UnicodeEncodeError) as failure:
        encode(source, charset="utf8mb3")
    assert failure.value.object == source and type(failure.value.object) is str
    assert (failure.value.encoding, failure.value.start, failure.value.end) == ("utf8mb3", 100_000, 100_001)
    assert encode("abc", prefix=b"\x03", limit=4) == b"\x03abc"
    from sqlaero.errors import OperationalError, OperationalTimeoutError
    with pytest.raises(OperationalError):
        encode("abc", prefix=b"\x03", limit=3)
    with pytest.raises(OperationalTimeoutError):
        encode("x" * 300_000, timeout_ns=1)


def test_uncached_wide_control_inputs_preserve_quoting_and_nul() -> None:
    name = "中" * 70_000 + "`" + "😀" * 25_000
    expected = b"\x03SAVEPOINT `" + "中".encode() * 70_000 + b"``" + "😀".encode() * 25_000 + b"`"
    assert request(name, limit=len(expected)) == expected
    with pytest.raises(ValueError, match="name must be nonempty and contain no NUL"):
        request("中" * 70_000 + "\0" + "😀", charset="ascii", limit=1)

    sql = NameString("SELECT '" + "中" * 70_000 + "\0😀'; SELECT 2")
    assert initialize([sql, "SELECT 3"]) == [sql, "SELECT 3"]


def test_late_surrogate_run_wins_over_nul_and_mysql_encoding_errors() -> None:
    prefix = "中" * 50_000 + "\0" + "😀" * 81_070
    source = prefix + "\ud800\udfff" + "end"
    positions = (len(prefix), len(prefix) + 2)
    with pytest.raises(UnicodeEncodeError) as caught:
        request(source, charset="ascii", limit=1)
    error = caught.value
    assert error.object is source
    assert (error.encoding, error.start, error.end) == ("ascii", *positions)

    sql = NameString(prefix + "\ud800\udfff" + "end")
    with pytest.raises(UnicodeEncodeError) as caught:
        initialize(["SELECT 1", sql])
    error = caught.value
    assert error.object is sql
    assert (error.encoding, error.start, error.end, error.reason) == (
        "utf-8", *positions, "surrogates not allowed",
    )


@pytest.mark.parametrize("public", [False, True], ids=["prepare", "connect"])
def test_init_sql_preserves_unicode_error_raised_by_signal_handler(public: bool) -> None:
    for size in (1_000_000, 4_000_000, 8_000_000, 12_000_000, 12_000_000):
        if interrupt_init_sql(public, size):
            return
    pytest.fail("signal never interrupted native init_sql preparation")


def interrupt_init_sql(public: bool, size: int) -> bool:
    source = "SELECT '" + "中" * size + "\ud800\udfff'"
    original = UnicodeEncodeError("handler", source, 0, 1, "callback sentinel")
    prepare = (
        partial(connect, user="audit", host="127.0.0.1", init_sql=source)
        if public else partial(probes._prepare_init_sql, source)
    )

    def read() -> object:
        return prepare()

    offsets = native_call_offsets(read.__code__)
    raised = False

    def interrupt(_number: int, frame: FrameType | None) -> None:
        nonlocal raised
        if frame is not None and frame.f_code is read.__code__ and frame.f_lasti in offsets:
            raised = True
            alarm.cancel()
            raise original

    alarm = NativeAlarm(interrupt)
    try:
        alarm.start(0.002, 0.002, wait_ready=True)
        with pytest.raises(UnicodeEncodeError) as caught:
            read()
    finally:
        alarm.close()

    if not raised:
        assert caught.value.encoding == "utf-8" and caught.value.object is source
        return False
    error = caught.value
    assert error is original and error.object is source
    assert (error.encoding, error.start, error.end, error.reason) == (
        "handler", 0, 1, "callback sentinel",
    )
    return True


@pytest.mark.parametrize("mode", ["text", "prepared", "batch"])
def test_long_fixed_template_propagates_the_binding_signal(mode: str) -> None:
    column = "/*" + "x" * (1024 * 1024) + "*/ %s"
    sql = f"INSERT INTO t VALUES (%s, {column})" if mode == "batch" else f"SELECT %s, {column}"
    planned = probes._plan_sql
    original = KeyboardInterrupt("binding interrupted")
    callbacks = 0

    def escape(value: int) -> str:
        nonlocal callbacks
        callbacks += 1
        if callbacks == 1:
            alarm.start(0.0001, 0.0001, wait_ready=True)
        return str(value)

    rows = [(CustomEscape(7, escape), 8)] * 32
    plan = partial(planned, sql, rows, many=True, prepared=mode == "prepared")

    def bind() -> object:
        return plan()

    offsets = native_call_offsets(bind.__code__)

    def interrupt(_number: int, frame: FrameType | None) -> None:
        if frame is not None and frame.f_code is bind.__code__ and frame.f_lasti in offsets:
            alarm.cancel()
            raise original

    alarm = NativeAlarm(interrupt)
    try:
        with pytest.raises(KeyboardInterrupt) as caught:
            bind()
    finally:
        alarm.close()
    assert caught.value is original
    assert 1 <= callbacks < len(rows)
