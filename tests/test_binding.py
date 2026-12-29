"""Native SQL positions and the one shared scalar/container shape contract."""

# pyright: reportPrivateUsage=false

from datetime import datetime, timedelta, tzinfo
from enum import Enum
from functools import partial
import re
import subprocess
import sys
import time
from types import FrameType
import pytest
from tests._native_signal import NativeAlarm, native_call_offsets
from sqlaero import _sqlaero
from sqlaero._sqlaero import DataError, OperationalError, ProgrammingError, OperationalTimeoutError


def test_bad_enum_has_one_escape_note_and_one_position_in_both_binding_paths() -> None:
    class BadEnum(Enum):
        X = object()

    with pytest.raises(TypeError) as prepared:
        _sqlaero._encode_native_rows((BadEnum.X,))
    with pytest.raises(TypeError) as text:
        _sqlaero._bind_sql("SELECT %s", (BadEnum.X,))
    for caught in (prepared, text):
        notes = getattr(caught.value, "__notes__")
        assert sum(note.startswith("failed escape input:") for note in notes) == 1
        assert [note for note in notes if note.startswith("while binding")] == [
            "while binding args[0]; current request was not sent"
        ]


@pytest.mark.optional_provider
def test_object_scalar_delegates_escape_diagnostics_once() -> None:
    np = pytest.importorskip("numpy")

    class Bad(Enum):
        X = object()

    def box(value: object, masked: bool) -> object:
        api = np.ma if masked else np
        result = api.empty((), dtype=object)
        np.ndarray.__setitem__(result, (), value)
        return result

    for masked in (False, True):
        for value, summary in ((Bad.X, "object "), (np.array([1j]), "ndarray ")):
            wrapped = box(value, masked)
            with pytest.raises(TypeError) as prepared:
                _sqlaero._encode_native_rows((wrapped,))
            with pytest.raises(TypeError) as text:
                _sqlaero._bind_sql("SELECT %s", (wrapped,))
            for caught in (prepared, text):
                notes = getattr(caught.value, "__notes__")
                escape = [note for note in notes if note.startswith("failed escape input:")]
                assert len(escape) == 1 and escape[0].startswith(f"failed escape input: {summary}")
                assert [note for note in notes if note.startswith("while binding")] == [
                    "while binding args[0]; current request was not sent"
                ]

    wrapped = box(np.array([7]), False)
    with pytest.raises(_sqlaero.NotSupportedError) as rejected:
        _sqlaero._encode_native_rows((wrapped,))
    notes = getattr(rejected.value, "__notes__")
    assert sum(note.startswith("failed escape input: ndarray ") for note in notes) == 1
    assert [note for note in notes if note.startswith("while binding")] == [
        "while binding args[0]; current request was not sent"
    ]
    assert _sqlaero._bind_sql("SELECT %s", (wrapped,)) == [b"\x03SELECT (7)"]


@pytest.mark.parametrize(("args", "many", "itemize", "sql", "expected"), [
    (None, False, True, "SELECT %s", [b"\x03SELECT NULL"]),
    ("ab", True, True, "SELECT %s", [b"\x03SELECT 'ab'"]),
    ([1, 2], False, True, "SELECT %s,%s", [b"\x03SELECT 1,2"]),
    ([1, 2], False, False, "SELECT 1 IN %s", [b"\x03SELECT 1 IN (1,2)"]),
    ([1, 2], True, True, "SELECT %s", [b"\x03SELECT 1", b"\x03SELECT 2"]),
    ([1, 2], True, False, "SELECT %s", [b"\x03SELECT 1", b"\x03SELECT 2"]),
    ([(1, "A"), (2, "B")], True, True, "VALUES (%s,%s)", [b"\x03VALUES (1,'A')", b"\x03VALUES (2,'B')"]),
    ([(1, "A"), (2, "B")], True, False, "VALUES %s", [b"\x03VALUES (1,'A')", b"\x03VALUES (2,'B')"]),
    ([], False, True, "SELECT 1", [b"\x03SELECT 1"]),
    ([], False, False, "VALUES %s", [b"\x03VALUES ()"]),
    ([], True, False, "SELECT 1", [b"\x03SELECT 1"]),
    ([(), ()], True, True, "SELECT 1", [b"\x03SELECT 1", b"\x03SELECT 1"]),
    ([()], True, False, "VALUES %s", [b"\x03VALUES ()"]),
    ([1, (2,), [3]], True, True, "SELECT %s", [b"\x03SELECT 1", b"\x03SELECT 2", b"\x03SELECT 3"]),
])
def test_shape_matrix(args: object, many: bool, itemize: bool, sql: str, expected: list[bytes]) -> None:
    assert _sqlaero._bind_sql(sql, args, many=many, itemize=itemize) == expected


def test_literals_comments_and_percent_sequences_have_one_pass_semantics() -> None:
    sql = "SELECT '%s',\"%s\",`%s`,%%s,%%%s /* %s */ -- %s\n,%s"
    assert _sqlaero._bind_sql(sql, [7, 8]) == [b"\x03SELECT '%s',\"%s\",`%s`,%s,%7 /* %s */ -- %s\n,8"]
    assert _sqlaero._bind_sql("SELECT %s", ["value%s%%"]) == [b"\x03SELECT 'value%s%%'"]
    assert _sqlaero._bind_sql("SELECT %s,'unfinished", [7]) == [b"\x03SELECT 7,'unfinished"]
    assert _sqlaero._bind_sql("SELECT 10%(2)", []) == [b"\x03SELECT 10%(2)"]
    assert _sqlaero._bind_sql("SELECT 7--\n%s", [8]) == [b"\x03SELECT 7--\n8"]
    assert _sqlaero._bind_sql("SELECT 7--\r%s", []) == [b"\x03SELECT 7--\r%s"]
    assert _sqlaero._bind_sql("SELECT 7--\u00a0%s", [], charset="armscii8") == [b"\x03SELECT 7--\xa0%s"]


def test_quote_modes_change_positions_using_the_actual_mysql_context() -> None:
    sql = r'SELECT "x\", %s'
    with pytest.raises(ProgrammingError):
        _sqlaero._bind_sql(sql, [1])
    assert _sqlaero._bind_sql(sql, [1], ansi_quotes=True) == [b'\x03SELECT "x\\", 1']
    sql = r"SELECT 'x\', %s"
    with pytest.raises(ProgrammingError):
        _sqlaero._bind_sql(sql, [1])
    assert _sqlaero._bind_sql(sql, [1], no_backslash=True) == [b"\x03SELECT 'x\\', 1"]


@pytest.mark.parametrize("sql", ["SELECT /*! %s */ 1", "SELECT /*+ %s */ 1", "SELECT %(name)s"])
def test_prohibited_active_templates_are_located(sql: str) -> None:
    with pytest.raises(ProgrammingError) as caught:
        _sqlaero._bind_sql(sql, [7])
    assert caught.value.code == 65541
    assert caught.value.is_server_error is False
    with pytest.raises(ProgrammingError, match="character 2"):
        _sqlaero._bind_sql("中 %(name)s", [7])


def test_special_comment_quoted_text_is_not_a_binding_directive() -> None:
    assert _sqlaero._bind_sql("SELECT /*! '%s' */ %s", [7]) == [b"\x03SELECT /*! '%s' */ 7"]


def test_multibyte_trail_backslash_does_not_escape_the_quote_boundary() -> None:
    assert _sqlaero._bind_sql("SELECT 'ソ',%s", [7], charset="sjis") == [b"\x03SELECT '\x83\x5c',7"]


def test_sql_source_late_surrogate_precedes_earlier_charset_failure() -> None:
    prefix = "SELECT 'é" + "a" * 270000
    sql = f"{prefix}\ud800\udc00'"
    with pytest.raises(UnicodeEncodeError) as caught:
        _sqlaero._bind_sql(sql, [], charset="ascii")
    error = caught.value
    assert error.object is sql
    assert (error.start, error.end, error.encoding, error.reason) == (
        len(prefix), len(prefix) + 2, "ascii", "surrogates are not valid input characters",
    )


def test_sql_source_reports_character_position_after_multibyte_windows() -> None:
    prefix = "SELECT '" + "é" * 150001
    sql = f"{prefix}😀'"
    with pytest.raises(UnicodeEncodeError) as caught:
        _sqlaero._bind_sql(sql, [], charset="latin1")
    error = caught.value
    assert error.object is sql
    assert (error.start, error.end, error.encoding, error.reason) == (
        len(prefix), len(prefix) + 1, "latin1",
        "character U+1F600 is not representable in MySQL latin1",
    )


def test_shared_container_references_are_not_cycles() -> None:
    shared = [1, 2]
    assert _sqlaero._bind_sql("SELECT %s,%s", [shared, shared]) == [b"\x03SELECT (1,2),(1,2)"]


def test_true_cycles_and_source_paths_are_preserved() -> None:
    cycle: list[object] = []
    cycle.append(cycle)
    with pytest.raises(DataError, match="args\\[0\\]") as caught:
        _sqlaero._bind_sql("SELECT %s", cycle)
    assert caught.value.code == 65543
    with pytest.raises(DataError):
        _sqlaero._bind_sql("SELECT %s", cycle, many=True)


def test_nesting_counts_the_root_batch_and_row_roles() -> None:
    value: object = 1
    for _ in range(64):
        value = [value]
    assert _sqlaero._bind_sql("SELECT %s", value, itemize=False)[0] == b"\x03SELECT " + b"(" * 64 + b"1" + b")" * 64
    with pytest.raises(DataError):
        _sqlaero._bind_sql("SELECT %s", [value], itemize=False)
    with pytest.raises(DataError):
        _sqlaero._bind_sql("SELECT %s", [value], many=True, itemize=False)


class ObservableZone(tzinfo):
    """Count callbacks to prove width errors precede scalar conversion."""

    def __init__(self) -> None:
        self.calls = 0

    def utcoffset(self, dt: datetime | None) -> timedelta | None:
        self.calls += 1
        return timedelta(0)


def test_width_mismatch_does_not_run_approved_conversion_callbacks() -> None:
    zone = ObservableZone()
    with pytest.raises(ProgrammingError) as caught:
        _sqlaero._bind_sql("SELECT %s,%s", [datetime(2024, 1, 1, tzinfo=zone)])
    assert caught.value.code == 65542
    assert zone.calls == 0


def test_whole_operation_deadline_is_not_an_extra_sampling_timeout() -> None:
    with pytest.raises(OperationalTimeoutError) as caught:
        _sqlaero._bind_sql("SELECT %s", [1], timeout_ns=0)
    assert caught.value.code == 65544


def test_sql_encoding_error_keeps_the_original_sql_character_position() -> None:
    source = "SELECT 'Café😀',%s"
    with pytest.raises(UnicodeEncodeError) as caught:
        _sqlaero._bind_sql(source, [1], charset="latin1")
    assert caught.value.object is source
    assert (caught.value.encoding, caught.value.start, caught.value.end) == ("latin1", 12, 13)


@pytest.mark.parametrize("source", ["中" * 200000, bytes(range(256)) * 2000],
                         ids=['unicode', 'bytes'])
def test_large_scalar_fragments_keep_exact_contents(source: str | bytes) -> None:
    literal = _sqlaero._encode_scalar(source)
    assert _sqlaero._bind_sql("SELECT %s", [source]) == [b"\x03SELECT " + literal]


@pytest.mark.parametrize("kind", ["text", "bytes"])
def test_large_binding_checks_the_original_operation_deadline(kind: str) -> None:
    class Expire(tzinfo):
        def utcoffset(self, dt: datetime | None) -> timedelta:
            time.sleep(0.04)
            return timedelta(0)

    with pytest.raises(OperationalTimeoutError) as caught:
        _sqlaero._bind_sql("SELECT %s", [datetime(2024, 1, 1, tzinfo=Expire())],
                           timeout_ns=20_000_000)
    assert caught.value.code == 65544 and not caught.value.is_server_error
    assert "while binding args[0]; current request was not sent" in caught.value.__notes__

    class Arm(tzinfo):
        def utcoffset(self, dt: datetime | None) -> timedelta:
            alarm.start(0.001, 0.001, wait_ready=True)
            return timedelta(0)

    bind_sql = partial(_sqlaero._bind_sql, timeout_ns=100_000_000)

    def bind() -> None:
        bind_sql("SELECT %s,%s", args)

    offsets = native_call_offsets(bind.__code__)

    def delay(_number: int, frame: FrameType | None) -> None:
        nonlocal entered
        if frame is None or frame.f_code is not bind.__code__ or frame.f_lasti not in offsets:
            return
        # The binder holds an extra reference only while visiting this list item.
        if sys.getrefcount(source) <= idle_refs:
            return
        alarm.cancel()
        entered = True
        time.sleep(0.15)

    alarm = NativeAlarm(delay)
    try:
        for size in (1, 4, 16, 31, 31):
            entered = False
            source = ("'" if kind == "text" else b"'") * (size << 20)
            args = [datetime(2024, 1, 1, tzinfo=Arm()), source]
            idle_refs = sys.getrefcount(source)
            try:
                bind()
            except OperationalTimeoutError as error:
                assert error.code == 65544 and not error.is_server_error
                if not entered and "while binding args[0]; current request was not sent" in error.__notes__:
                    continue
                assert entered
                assert "while binding args[1]; current request was not sent" in error.__notes__
                break
            else:
                assert not entered, "binding ignored the original deadline"
            finally:
                alarm.cancel()
        else:
            pytest.fail("deadline never interrupted the large scalar")
    finally:
        alarm.close()


class InterruptedBinding(Exception):
    """An actual user signal exception, preserved without library wrapping."""


@pytest.mark.parametrize("kind", ["text", "bytes"])
def test_large_binding_returns_to_python_signal_checks(kind: str) -> None:
    """Arm inside binding and require interruption at the following large leaf."""
    original = InterruptedBinding("original signal handler")
    zero = timedelta(0)
    interrupted = False

    def bind() -> None:
        _sqlaero._bind_sql("SELECT %s,%s", args)

    offsets = native_call_offsets(bind.__code__)

    def interrupt(signum: int, frame: FrameType | None) -> None:
        nonlocal interrupted
        if frame is None or frame.f_code is not bind.__code__ or frame.f_lasti not in offsets:
            return
        # Row and request checkpoints share the CALL but have released args[1].
        if interrupted or sys.getrefcount(source) <= idle_refs:
            return
        interrupted = True
        alarm.cancel()
        raise original

    class ArmingZone(tzinfo):
        def utcoffset(self, dt: datetime | None) -> timedelta:
            alarm.start(0.0001, 0.0001, wait_ready=True)
            return zero

    alarm = NativeAlarm(interrupt)
    try:
        for size in (1, 4, 16, 31, 31):
            source = ("'" if kind == "text" else b"'") * (size << 20)
            assert 2 * len(source) + 128 < 64 << 20
            args = [datetime(2024, 1, 1, tzinfo=ArmingZone()), source]
            idle_refs = sys.getrefcount(source)
            try:
                bind()
            except InterruptedBinding as error:
                assert error is original
                assert "while binding args[1]; current request was not sent" in "\n".join(error.__notes__)
                break
            else:
                assert not interrupted, "binding swallowed the signal exception"
            finally:
                alarm.cancel()
        else:
            pytest.fail("signal never interrupted the large binding")
    finally:
        alarm.close()


def test_failure_summaries_are_bounded_and_keep_source_unicode_error_identity() -> None:
    source = 'x' * 2000 + '😀'
    with pytest.raises(UnicodeEncodeError) as caught:
        _sqlaero._bind_sql('SELECT %s', [source], charset='ascii')
    assert caught.value.object is source and caught.value.start == 2000 and caught.value.end == 2001
    notes = '\n'.join(getattr(caught.value, '__notes__', []))
    assert 'args[0]' in notes and 'original length 2001' in notes and '[truncated]' in notes
    assert source not in notes and len(notes) < 400


def test_summary_does_not_call_unsupported_repr_or_datetime_zone_repr() -> None:
    class Hostile:
        def __repr__(self) -> str:
            raise AssertionError('diagnostics must not invoke arbitrary repr')

    class Zone(tzinfo):
        def utcoffset(self, dt: datetime | None) -> timedelta:
            raise ValueError('the original timezone conversion failure')

        def __repr__(self) -> str:
            raise AssertionError('diagnostics must not format tzinfo')

    for value, expected in [(Hostile(), TypeError), (datetime(2024, 1, 1, tzinfo=Zone()), ValueError)]:
        with pytest.raises(expected) as caught:
            _sqlaero._bind_sql('SELECT %s', [value])
        assert 'args[0]' in '\n'.join(getattr(caught.value, '__notes__', []))


def test_decimal_failure_detail_uses_already_read_native_components() -> None:
    from decimal import Decimal
    with pytest.raises(DataError) as caught:
        _sqlaero._bind_sql('SELECT %s', [Decimal('1e65')])
    notes = '\n'.join(getattr(caught.value, '__notes__', []))
    assert 'args[0]' in notes and 'exponent=65' in notes and 'digits=[1]' in notes


@pytest.mark.parametrize(("args", "itemize", "location"), [
    ([[1, 2], [True, object()]], False, "args[1][1]"),
    ([[1, 2], object()], True, "args[1]"),
])
def test_failed_leaf_keeps_its_location_after_successful_siblings(args: object, itemize: bool, location: str) -> None:
    with pytest.raises(TypeError) as caught:
        _sqlaero._bind_sql("SELECT %s,%s" if itemize else "SELECT %s", args, itemize=itemize)
    assert f"while binding {location};" in "\n".join(caught.value.__notes__)


@pytest.mark.parametrize("many", [False, True], ids=["row", "batch"])
def test_callback_removing_a_later_position_keeps_known_source_location(many: bool) -> None:
    """An unstable caller may fail indexing, but cannot lose the known index."""
    source: list[object] = []

    class ClearingZone(tzinfo):
        def utcoffset(self, dt: datetime | None) -> timedelta:
            source.clear()
            return timedelta(0)

    source.extend([datetime(2024, 1, 1, tzinfo=ClearingZone()), 2])
    with pytest.raises(IndexError) as caught:
        _sqlaero._bind_sql("SELECT %s" if many else "SELECT %s,%s", source, many=many)
    assert "while binding args[1]; current request was not sent" in "\n".join(
        getattr(caught.value, "__notes__", [])
    )


def test_bytes_failure_preview_is_bounded_and_keeps_original_length() -> None:
    source = b"\x00\xff'\\" * 1025
    with pytest.raises(OperationalError) as caught:
        _sqlaero._bind_sql("SELECT %s", [source], limit=30)
    notes = "\n".join(getattr(caught.value, "__notes__", []))
    assert "failed escape input: bytes b'" in notes
    assert f"original length {len(source)}" in notes
    assert "[truncated]" in notes and "while binding args[0]" in notes
    assert len(notes) < 500


@pytest.mark.parametrize("kind", ["dict", "keys", "values", "items"])
def test_nested_mapping_reports_the_first_failed_position_after_mutation(kind: str) -> None:
    source: dict[object, object] = {}
    armed = False

    class RemovingZone(tzinfo):
        def utcoffset(self, value: datetime | None) -> timedelta:
            if armed:
                del source["later"]
            return timedelta(0)

    first = datetime(2026, 11, 12, tzinfo=RemovingZone())
    if kind == "keys":
        source[first] = 0
    else:
        source["first"] = first
    source["later"] = 7
    observed = {"dict": source, "keys": source.keys(), "values": source.values(), "items": source.items()}[kind]
    armed = True
    with pytest.raises(RuntimeError, match="dictionary changed size") as caught:
        _sqlaero._bind_sql("SELECT %s", (observed,))
    assert "while binding args[0][1]; current request was not sent" in getattr(
        caught.value, "__notes__", ()
    )


def test_nested_set_reports_the_first_failed_position_after_mutation() -> None:
    source: set[object] = set()
    armed = False

    class AddingZone(tzinfo):
        def utcoffset(self, value: datetime | None) -> timedelta:
            if armed:
                source.add("new item")
            return timedelta(0)

    zone = AddingZone()
    source.add(datetime(2026, 11, 12, 1, tzinfo=zone))
    source.add(datetime(2026, 11, 12, 2, tzinfo=zone))
    armed = True
    with pytest.raises(RuntimeError, match="Set changed size during iteration") as caught:
        _sqlaero._bind_sql("SELECT %s", (source,))
    assert "while binding args[0][1]; current request was not sent" in getattr(
        caught.value, "__notes__", ()
    )


@pytest.mark.parametrize("kind", ["dict", "values", "items"])
def test_nested_mapping_acquires_the_next_value_before_releasing_the_previous(kind: str) -> None:
    source: dict[str, object] = {}
    events: list[str] = []

    class FirstZone(tzinfo):
        def utcoffset(self, value: datetime | None) -> timedelta:
            events.append("first")
            source["first"] = None
            return timedelta(0)

        def __del__(self) -> None:
            events.append("release first")
            source["second"] = 99

    class SecondZone(tzinfo):
        def utcoffset(self, value: datetime | None) -> timedelta:
            events.append("second")
            return timedelta(0)

    source["first"] = datetime(2026, 11, 12, 1, tzinfo=FirstZone())
    source["second"] = datetime(2026, 11, 12, 2, tzinfo=SecondZone())
    observed = {"dict": source, "values": source.values(), "items": source.items()}[kind]
    assert _sqlaero._bind_sql("SELECT %s", (observed,)) == [
        b"\x03SELECT ('2026-11-12 01:00:00','2026-11-12 02:00:00')"
    ]
    assert events == ["first", "release first", "second"]
    assert source["second"] == 99


def test_current_tuple_row_keeps_children_alive_after_callback_clears_batch() -> None:
    """The current row owns a tuple even if its original container changes."""
    source: list[tuple[object, ...]] = []

    class ClearingZone(tzinfo):
        def utcoffset(self, dt: datetime | None) -> timedelta:
            source.clear()
            return timedelta(0)

    source.append((datetime(2024, 1, 1, tzinfo=ClearingZone()), b"\x00\xff", (1, "x")))
    assert _sqlaero._bind_sql("SELECT %s,%s,%s", source, many=True) == [
        b"\x03SELECT '2024-01-01 00:00:00',CAST(X'00FF' AS BINARY),(1,'x')"
    ]
    assert source == []


@pytest.mark.parametrize("outer_kind", ["list", "tuple"])
@pytest.mark.parametrize("inner_kind", ["list", "tuple"])
def test_nested_encoder_keeps_live_owners_when_callback_removes_external_root(
    outer_kind: str, inner_kind: str,
) -> None:
    """Borrow traversal state without borrowing a mutable container slot."""
    import gc

    holder: list[object] = []
    calls: list[str] = []

    class ClearingZone(tzinfo):
        def utcoffset(self, dt: datetime | None) -> timedelta:
            calls.append("offset")
            holder.clear()
            gc.collect()
            return timedelta(0)

    cells: list[object] = [datetime(2024, 1, 1, tzinfo=ClearingZone()), 7]
    inner = cells if inner_kind == "list" else tuple(cells)
    root = [inner] if outer_kind == "list" else (inner,)
    holder.append(root)
    del root, inner, cells

    owner = _sqlaero._prepare_encoder().encode(holder[0])
    assert owner.to_bytes() == b"(('2024-01-01 00:00:00',7))"
    assert holder == []
    assert calls == ["offset"]


def test_recursive_list_shrink_keeps_the_checked_getter_failure_location() -> None:
    source: list[object] = []
    calls: list[str] = []

    class ClearingZone(tzinfo):
        def utcoffset(self, dt: datetime | None) -> timedelta:
            calls.append("offset")
            source.clear()
            return timedelta(0)

    source.extend([datetime(2024, 1, 1, tzinfo=ClearingZone()), 7])
    with pytest.raises(IndexError) as caught:
        _sqlaero._bind_sql("SELECT %s", (source,))
    assert calls == ["offset"]
    assert "while binding args[0][1]; current request was not sent" in "\n".join(
        getattr(caught.value, "__notes__", [])
    )


def test_list_subclass_uses_live_slots_after_leaving_compact_integers() -> None:
    class ListSubclass(list[object]):
        pass

    source = ListSubclass()
    calls: list[str] = []

    class ClearingZone(tzinfo):
        def utcoffset(self, dt: datetime | None) -> timedelta:
            calls.append("offset")
            source.clear()
            return timedelta(0)

    source.extend([1, datetime(2024, 1, 1, tzinfo=ClearingZone()), 7])
    with pytest.raises(IndexError) as caught:
        _sqlaero._bind_sql("SELECT %s", (source,))
    assert calls == ["offset"]
    assert "while binding args[0][2]; current request was not sent" in "\n".join(
        getattr(caught.value, "__notes__", [])
    )


@pytest.mark.optional_provider
def test_nested_zero_column_table_checks_signals_within_rows() -> None:
    from tests._native_signal import native_call_offsets

    np = pytest.importorskip("numpy")
    assert _sqlaero._bind_sql("SELECT %s", (np.empty((2, 0)),)) == [b"\x03SELECT ((),())"]
    args = (np.empty((16_000_000, 0)),)

    def bind() -> list[bytes]:
        return _sqlaero._bind_sql("SELECT %s", args)

    offsets = native_call_offsets(bind.__code__)
    thresholds = (16, 24, 32, 48)
    for threshold in thresholds:
        original = InterruptedBinding("original zero-column signal")
        deliveries = 0

        def interrupt(number: int, frame: FrameType | None) -> None:
            nonlocal deliveries
            if frame is None or frame.f_code is not bind.__code__ or frame.f_lasti not in offsets:
                return
            deliveries += 1
            if deliveries == threshold:
                alarm.cancel()
                raise original

        alarm = NativeAlarm(interrupt)
        try:
            alarm.start(0.001, 0.001, wait_ready=True)
            with pytest.raises(InterruptedBinding) as caught:
                bind()
            assert caught.value is original
        finally:
            alarm.close()

        paths = [note for note in original.__notes__ if note.startswith("while binding")]
        # A signal during ndarray preparation has no row yet.
        if paths == ["while binding args[0]; current request was not sent"] and threshold != thresholds[-1]:
            continue
        path, = paths
        match = re.fullmatch(r"while binding args\[0\]\[(\d+)\]; current request was not sent", path)
        assert match is not None, path
        row = int(match[1])
        assert 0 <= row < 16_000_000
        return


@pytest.mark.optional_provider
def test_multicolumn_table_depth_and_failed_cell_path() -> None:
    np = pytest.importorskip("numpy")
    table = np.array([[1, 2], [3, 4]])
    nested: object = table
    for _ in range(62):
        nested = [nested]
    assert _sqlaero._bind_sql("SELECT %s", nested, itemize=False) == [
        b"\x03SELECT " + b"(" * 62 + b"((1,2),(3,4))" + b")" * 62
    ]
    with pytest.raises(DataError, match="exceeds 64") as depth:
        _sqlaero._bind_sql("SELECT %s", [nested], itemize=False)
    assert "args" + "[0]" * 64 + " exceeds 64" in str(depth.value)
    broken = np.array([[1, 2], [3, object()]], dtype=object)
    with pytest.raises(TypeError) as cell:
        _sqlaero._bind_sql("SELECT %s", (broken,))
    assert "while binding args[0][1][1]; current request was not sent" in cell.value.__notes__


def test_standard_inputs_do_not_import_optional_providers() -> None:
    script = r"""
import importlib.abc,sys
class NoProviders(importlib.abc.MetaPathFinder):
    def find_spec(self,fullname,path=None,target=None):
        if fullname.split('.')[0] in {'numpy','pandas','pyarrow','polars'}:
            raise ModuleNotFoundError('optional provider deliberately unavailable',name=fullname)
sys.meta_path.insert(0,NoProviders())
from sqlaero import _sqlaero
bound = _sqlaero._bind_sql('SELECT %s,%s', (1, 'x'))
assert bound == [b"\x03SELECT 1,'x'"]
assert not {'numpy','pandas','pyarrow','polars'}.intersection(sys.modules)
"""
    result = subprocess.run([sys.executable, "-I", "-B", "-c", script], capture_output=True, text=True, timeout=30, check=False)
    assert result.returncode == 0, result.stdout + result.stderr


@pytest.mark.internal_probe
def test_batch_root_probes_only_loaded_abc_dictionaries() -> None:
    script = r"""
import collections.abc
import sys
from types import ModuleType
from sqlaero import _sqlaero as native

class Rows(list):
    pass

class Unavailable(ModuleType):
    def __getattr__(self, name):
        raise AssertionError(name)

class NoImport:
    def find_spec(self, fullname, path=None, target=None):
        if fullname == "collections.abc":
            raise AssertionError(fullname)

def plan():
    return native._AsyncBatch(native._scalar_types, "SELECT %s", Rows([7]), True, False, 5000)

abc = sys.modules.pop("collections.abc")
sys.meta_path.insert(0, NoImport())
assert plan() is not None
assert "collections.abc" not in sys.modules
sys.modules["collections.abc"] = Unavailable("collections.abc")
assert plan() is not None
sys.modules["collections.abc"] = abc
abc.AsyncIterable.register(Rows)
try:
    plan()
except TypeError:
    pass
else:
    raise AssertionError("virtual registration was ignored")
del sys.modules["collections.abc"]
assert plan() is not None
assert "collections.abc" not in sys.modules
"""
    result = subprocess.run(
        [sys.executable, "-I", "-B", "-c", script],
        capture_output=True, text=True, timeout=30, check=False,
    )
    assert result.returncode == 0, result.stdout + result.stderr


def test_binding_roots_distinguish_structural_and_registered_async_iterables() -> None:
    from collections.abc import AsyncIterable, AsyncIterator
    from typing import Any

    class Dual(list[int]):
        def __aiter__(self) -> AsyncIterator[int]:
            raise AssertionError("async root was invoked")

    class Registered(list[int]):
        pass

    getattr(AsyncIterable, "register")(Registered)
    native: Any = _sqlaero
    for bind in (partial(native._bind_sql, "SELECT %s"), partial(native._plan_sql, "SELECT %s"),
                 native._escape_projection, native._encode_native_rows):
        with pytest.raises(TypeError, match="AsyncIterable"):
            bind(Dual([7]), many=1)
        with pytest.raises(TypeError, match="many"):
            bind(Registered([7]), many=1)
        with pytest.raises(TypeError, match="AsyncIterable"):
            bind(Registered([7]))


@pytest.mark.parametrize(("probe", "keyword"), [
    ("_bind_sql", "limit"), ("_bind_sql", "timeout_ns"), ("_bind_sql", "ansi_quotes"),
    ("_bind_sql", "charset"), ("_bind_sql", "no_backslash"),
    ("_plan_sql", "prepared"), ("_plan_sql", "limit"), ("_plan_sql", "change_charset"),
    ("_encode_native_rows", "charset"), ("_encode_native_rows", "no_backslash"),
    ("_escape_projection", "charset"), ("_escape_projection", "no_backslash"),
])
def test_probe_root_precedes_later_arguments(probe: str, keyword: str) -> None:
    from collections.abc import AsyncIterable, AsyncIterator

    class Dual(list[int]):
        def __aiter__(self) -> AsyncIterator[int]:
            raise AssertionError

    class Registered(list[int]):
        pass

    class Index:
        calls = 0

        def __index__(self) -> int:
            self.calls += 1
            raise LookupError

    getattr(AsyncIterable, "register")(Registered)
    bind = getattr(_sqlaero, probe)
    sql = ("SELECT %s",) if probe in ("_bind_sql", "_plan_sql") else ()
    number = Index()
    with pytest.raises(TypeError, match="AsyncIterable"):
        bind(*sql, Dual([7]), **{keyword: number})
    with pytest.raises(TypeError) as fixed:
        bind(*sql, Registered([7]), **{keyword: number})
    assert "AsyncIterable" not in str(fixed.value)
    assert number.calls == 0


def test_scalar_roots_preserve_structural_and_virtual_checks() -> None:
    script = r"""
import abc
import collections.abc
import sys
from sqlaero import _sqlaero

project = _sqlaero._escape_projection
calls = []

class Descriptor:
    def __get__(self, instance, owner):
        calls.append("descriptor")
        raise AssertionError

class Dual(int):
    __aiter__ = Descriptor()

class StrAsync(str):
    def __aiter__(self):
        raise AssertionError

def reject(value, **options):
    try:
        project(value, **options)
    except TypeError as error:
        assert ("many" if options else "AsyncIterable") in str(error)
    else:
        raise AssertionError(type(value))

module = sys.modules.pop("collections.abc")
for value in (Dual(7), StrAsync("a")):
    reject(value)
assert project(7) == "7"
assert project("a") == "'a'"
assert project(True) == "1"
assert "collections.abc" not in sys.modules
sys.modules["collections.abc"] = module
for typ in (int, str):
    module.AsyncIterable.register(typ)
original = abc.ABCMeta.__subclasscheck__
def check(cls, candidate):
    if cls is module.AsyncIterable:
        calls.append(candidate)
    return original(cls, candidate)
abc.ABCMeta.__subclasscheck__ = check
for value in (7, "a"):
    reject(value, many=1)
assert calls == []
for value in (7, "a", True):
    reject(value)
assert calls == [int, str, bool]
"""
    result = subprocess.run(
        [sys.executable, "-I", "-B", "-c", script],
        capture_output=True, text=True, timeout=30, check=False,
    )
    assert result.returncode == 0, result.stdout + result.stderr
