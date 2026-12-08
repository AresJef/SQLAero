"""Public CustomEscape callback and SQL placement behavior."""

from collections.abc import Callable
from concurrent.futures import ThreadPoolExecutor
from inspect import signature
import json
from pathlib import Path
from threading import Barrier
from typing import Literal, get_args, get_origin, get_type_hints
from uuid import uuid4

import pytest
from sqlaero import Connection, CustomEscape, JSON, json_dumps, sqlfunc, sqlintv
from sqlaero import _sqlaero  # pyright: ignore[reportPrivateUsage]
from sqlaero.errors import InterfaceBusyError, InterfaceError, NotSupportedError, ProgrammingError

from test_feature_expansion_a_planner import plan
from test_prepared_cursor import statement_counts
from test_public_connection import connection as connection, live, requires_mysql


def text_command_count(connection: Connection, command: Literal["Com_select", "Com_insert"]) -> int:
    with connection.cursor() as observer:
        observer.execute(f"SHOW SESSION STATUS LIKE '{command}'")
        row = observer.fetchone()
        assert row is not None and row[0] == command
        value = row[1]
        assert isinstance(value, str)
        return int(value)
    raise AssertionError(f"Unable to read {command} from the MySQL session")


def test_custom_escape_constructor_keeps_read_only_references() -> None:
    values = [7]
    calls: list[list[int]] = []

    def convert(value: list[int]) -> str:
        calls.append(value)
        return str(value[0])

    wrapped = CustomEscape(values, convert)
    assert wrapped.value is values and wrapped.converter is convert
    assert list(signature(CustomEscape).parameters) == ["value", "converter"]
    assert repr(wrapped) and str(wrapped)
    assert calls == []
    with pytest.raises(AttributeError):
        setattr(wrapped, "value", [])
    with pytest.raises(AttributeError):
        setattr(wrapped, "converter", convert)
    with pytest.raises(TypeError, match="callable"):
        CustomEscape(values, 1)  # type: ignore[arg-type]


def test_custom_escape_runtime_generic_alias() -> None:
    def annotated(value: "CustomEscape[int]") -> "CustomEscape[int]":
        return value

    alias = CustomEscape[int]
    assert get_origin(alias) is CustomEscape and get_args(alias) == (int,)
    assert get_type_hints(annotated) == {"value": alias, "return": alias}
    wrapped = alias(7, str)
    assert type(wrapped) is CustomEscape
    assert wrapped.value == 7 and wrapped.converter is str


@requires_mysql
def test_each_position_uses_the_original_value_once(connection: Connection) -> None:
    values = [-7]
    calls: list[list[int]] = []

    def convert(value: list[int]) -> str:
        assert value is values
        calls.append(value)
        return str(value[0])

    wrapped = CustomEscape(values, convert)
    with connection.cursor() as cursor:
        args = (wrapped, sqlfunc.ABS(wrapped))
        assert cursor.mogrify("SELECT %s,%s", args) == "SELECT -7,ABS(-7)"
        assert len(calls) == 2
        values[0] = -19
        cursor.execute("SELECT %s,%s", args)
        assert cursor.fetchone() == (-19, 19)
        assert len(calls) == 4


@requires_mysql
def test_custom_preserves_empty_whitespace_markers_and_original_error(connection: Connection) -> None:
    for text in ("", "  \t ", "  '\x25s'  "):
        wrapped = CustomEscape(text, lambda value: value)
        assert connection.escape(wrapped) == text
        with connection.cursor() as cursor:
            assert cursor.mogrify("SELECT 0%s", wrapped) == "SELECT 0" + text

    original = RuntimeError("from converter")

    def fail(_value: int) -> str:
        raise original

    with pytest.raises(RuntimeError) as caught:
        connection.escape(CustomEscape(1, fail))
    assert caught.value is original


@requires_mysql
def test_custom_accepts_only_exact_strings(connection: Connection) -> None:
    class Text(str):
        def __str__(self) -> str:
            raise AssertionError("do not coerce the converter result")

    for result in (Text("7"), b"7", None, CustomEscape(7, str)):
        convert: Callable[[int], object] = lambda _value: result
        with pytest.raises(TypeError, match="exact.*str"):
            connection.escape(CustomEscape(1, convert))  # type: ignore[arg-type]


@requires_mysql
def test_prepared_custom_preview_and_json_never_cross_execution_boundaries(
    connection: Connection, record_property: Callable[[str, object], None],
) -> None:
    calls: list[int] = []

    def convert(value: int) -> str:
        calls.append(value)
        return "7"

    wrapped = CustomEscape(7, convert)
    with connection.cursor() as text, connection.cursor(prepared=True) as cursor:
        day = sqlfunc.DAY(sqlfunc.DATE_ADD("2024-01-01", sqlintv.DAY(1)))
        text.execute("SELECT %s", day)
        text_result = text.fetchone()
        assert text_result == (2,)

        doc = cursor.mogrify.__doc__ or ""
        assert all(term in doc for term in ("native parameter validation", "CustomEscape", "structural parameters"))
        before = statement_counts(connection)
        before["Com_select"] = text_command_count(connection, "Com_select")
        preview = cursor.mogrify("SELECT %s", wrapped)
        preview_calls = calls.copy()
        after_preview = statement_counts(connection)
        after_preview["Com_select"] = text_command_count(connection, "Com_select")
        assert preview == "SELECT 7"
        assert preview_calls == [7]
        assert after_preview == before
        with pytest.raises(NotSupportedError) as caught:
            cursor.execute("SELECT %s", wrapped)
        after_rejection = statement_counts(connection)
        after_rejection["Com_select"] = text_command_count(connection, "Com_select")
        assert not caught.value.is_server_error
        assert calls == preview_calls
        assert after_rejection == before
        cursor.execute("SELECT ABS(%s)", (-7,))
        prepared_result = cursor.fetchone()
        assert prepared_result == (7,)
        record_property("f5_observed", json.dumps({
            "mysql": connection.server_version, "text_result": text_result, "preview": preview,
            "preview_calls": preview_calls, "prepared_calls": calls,
            "before": before, "after_preview": after_preview, "after_rejection": after_rejection,
            "rejection": type(caught.value).__name__, "prepared_result": prepared_result,
        }))
    with pytest.raises(TypeError):
        sqlintv.DAY_SECOND(0, 0, 0, wrapped)  # type: ignore[arg-type]
    with pytest.raises(TypeError, match="CustomEscape"):
        json_dumps({"x": wrapped})
    with pytest.raises(TypeError, match="CustomEscape"):
        connection.escape(JSON({"x": wrapped}))
    assert calls == [7]


@requires_mysql
def test_prepared_many_custom_escape_rejection_keeps_the_executed_prefix(
    connection: Connection, record_property: Callable[[str, object], None],
) -> None:
    calls: list[int] = []

    def convert(value: int) -> str:
        calls.append(value)
        return "7"

    with connection.cursor() as setup:
        setup.execute("CREATE TEMPORARY TABLE f5_batch_prefix (n INT) ENGINE=InnoDB")

    connection.begin()
    try:
        with connection.cursor(prepared=True) as cursor:
            doc = " ".join((cursor.mogrify.__doc__ or "").split())
            assert "before sending that row or invoking any converter for it" in doc
            assert "earlier rows may already have executed" in doc
            assert "The transaction determines whether those rows have been committed" in doc
            before = statement_counts(connection)
            inserts = text_command_count(connection, "Com_insert")
            with pytest.raises(NotSupportedError) as caught:
                cursor.executemany(
                    "INSERT INTO f5_batch_prefix VALUES (%s)",
                    [(3,), (CustomEscape(7, convert),)],
                )
            error = caught.value
            assert error.code == 65551 and error.is_server_error is False
            assert calls == []
            after = statement_counts(connection)
            delta = {
                "Com_stmt_prepare": after["Com_stmt_prepare"] - before["Com_stmt_prepare"],
                "Com_stmt_execute": after["Com_stmt_execute"] - before["Com_stmt_execute"],
                "Com_insert": text_command_count(connection, "Com_insert") - inserts,
            }
            assert delta == {"Com_stmt_prepare": 1, "Com_stmt_execute": 1, "Com_insert": 1}
            with connection.cursor() as check:
                check.execute("SELECT n FROM f5_batch_prefix")
                rows = check.fetchall()
                assert rows == ((3,),)
                observation = json.dumps({
                    "mysql": connection.server_version, "error": type(error).__name__,
                    "code": error.code, "is_server_error": error.is_server_error,
                    "second_row_callbacks": len(calls), "counter_delta": delta, "rows": rows,
                })
                record_property("f5_batch_observed", observation)
    finally:
        connection.rollback()


@requires_mysql
def test_readme_expression_and_prepared_preview_example(connection: Connection) -> None:
    readme = Path(__file__).resolve().parents[1] / "README.md"
    blocks = readme.read_text(encoding="utf-8").split("\x60\x60\x60python\n")[1:]
    examples = [
        block.split("\n\x60\x60\x60", 1)[0] for block in blocks
        if block.startswith("from sqlaero import CustomEscape, sqlfunc, sqlintv\n")
    ]
    assert len(examples) == 1
    exec(compile(examples[0], str(readme), "exec"), {"connection": connection})


@requires_mysql
@pytest.mark.parametrize("text", ("1; SELECT 2", "'unclosed", "1 /*", "1 # unfinished", "1)"))
def test_custom_fragment_rejects_independent_lexical_boundary_errors(
    connection: Connection, text: str,
) -> None:
    wrapped = CustomEscape(text, lambda value: value)
    with connection.cursor() as cursor:
        with pytest.raises(ProgrammingError):
            cursor.mogrify("SELECT %s", wrapped)


@requires_mysql
@pytest.mark.parametrize("prepared", (False, True))
def test_fragment_cannot_join_a_fixed_token_or_change_later_context(
    connection: Connection, prepared: bool,
) -> None:
    with connection.cursor(prepared=prepared) as cursor:
        for sql, args in (
            ("SELECT /%s", (CustomEscape("* 7 */", lambda value: value),)),
            ("SELECT 1 %s 2", (CustomEscape("--", lambda value: value),)),
            ("SE%s sql_mode='ANSI_QUOTES'; SELECT %s",
             (CustomEscape("T", lambda value: value), "after")),
            ("SELECT 1%s", (CustomEscape("0", str),)),
            ("SELECT %se0", (CustomEscape("1", str),)),
            ("SELECT 1.%s", (CustomEscape("2", str),)),
            ("SELECT 1%s", (CustomEscape(".2", str),)),
            ("SELECT 1e%s", (CustomEscape("+2", str),)),
            ("SELECT 1e+%s", (CustomEscape("2", str),)),
            ("SELECT 1<%s2", (CustomEscape("=", str),)),
            ("SELECT x%s", (CustomEscape("'41'", str),)),
            ("SELECT _utf8mb4%s", (CustomEscape("'word'", str),)),
            ("SELECT @%s", (CustomEscape("'variable'", str),)),
        ):
            with pytest.raises(ProgrammingError, match="boundary|context"):
                cursor.mogrify(sql, args)
        assert cursor.mogrify("SELECT %s,x%s", (CustomEscape(7, str), "41")) == "SELECT 7,x'41'"
    with connection.cursor() as cursor:
        assert cursor.mogrify("SELECT %s; SELECT %s", (CustomEscape(7, str), 8)) == "SELECT 7; SELECT 8"
        assert cursor.mogrify("SELECT 1+%s", CustomEscape(2, str)) == "SELECT 1+2"
        assert cursor.mogrify("SELECT 0x1e+%s", CustomEscape(2, str)) == "SELECT 0x1e+2"
        assert cursor.mogrify("SELECT %s AS label", CustomEscape("x'41'", str)) == "SELECT x'41' AS label"


@requires_mysql
def test_fragment_uses_confirmed_ansi_quotes_mode(connection: Connection) -> None:
    wrapped = CustomEscape('"a\\"b"', lambda value: value)
    with connection.cursor() as cursor:
        cursor.execute("SET SESSION sql_mode=''")
        cursor.execute("SELECT %s", wrapped)
        assert cursor.fetchone() == ('a"b',)
        cursor.execute("SET SESSION sql_mode='ANSI_QUOTES'")
        with pytest.raises(ProgrammingError, match="quote"):
            cursor.execute("SELECT %s", wrapped)


@requires_mysql
def test_fragment_uses_current_charset_in_bounded_windows(connection: Connection) -> None:
    text = "é" * (256 * 1024 + 17)
    with connection.cursor() as cursor:
        cursor.execute("SET NAMES latin1")
        fragment = CustomEscape(text, lambda value: "'" + value + "'")
        cursor.execute("SELECT CHAR_LENGTH(%s)", fragment)
        assert cursor.fetchone() == (len(text),)
        with pytest.raises(UnicodeEncodeError):
            cursor.execute("SELECT %s", CustomEscape("中", lambda value: "'" + value + "'"))


@requires_mysql
def test_safe_values_merge_and_a_top_level_separator_uses_single_rows(connection: Connection) -> None:
    seen: list[int] = []

    def convert(value: int) -> str:
        seen.append(value)
        return str(value)

    def inserts() -> int:
        result: tuple[object, ...] | None = None
        with connection.cursor() as status:
            status.execute("SHOW SESSION STATUS LIKE 'Com_insert'")
            result = status.fetchone()
        assert result is not None and isinstance(result[1], str)
        return int(result[1])

    with connection.cursor() as cursor:
        cursor.execute("CREATE TEMPORARY TABLE escape_merge (a INT, b INT)")
        before = inserts()
        rows = [(CustomEscape(value, convert), 0) for value in range(3)]
        assert cursor.executemany("INSERT INTO escape_merge VALUES (%s,%s)", rows) == 3
        assert inserts() - before == 1
        assert seen == [0, 1, 2]

        def two_values(value: int) -> str:
            seen.append(value)
            return f"{value}, {value + 1}"

        before = inserts()
        assert cursor.executemany(
            "INSERT INTO escape_merge VALUES (%s)",
            [CustomEscape(value, two_values) for value in (3, 4)],
        ) == 2
        assert inserts() - before == 2
        assert seen == [0, 1, 2, 3, 4]
        cursor.execute("SELECT a, b FROM escape_merge ORDER BY a")
        assert cursor.fetchall() == ((0, 0), (1, 0), (2, 0), (3, 4), (4, 5))


@requires_mysql
@pytest.mark.parametrize("catch_busy", (False, True), ids=("propagates", "caught"))
def test_custom_close_on_busy_cursor_preserves_cursor_and_send_state(
    connection: Connection, catch_busy: bool, record_property: Callable[[str, object], None],
) -> None:
    events: list[str] = []
    busy: list[InterfaceBusyError] = []

    def close(value: int) -> str:
        events.append("entered")
        try:
            cursor.close()
        except InterfaceBusyError as error:
            events.append("busy")
            busy.append(error)
            if not catch_busy:
                raise
        events.append("returning")
        return str(value)

    with connection.cursor() as cursor:
        before = text_command_count(connection, "Com_select")
        wrapped = CustomEscape(7, close)
        outcome: dict[str, object]
        if catch_busy:
            cursor.execute("SELECT %s", wrapped)
            result = cursor.fetchone()
            assert result == (7,)
            assert events == ["entered", "busy", "returning"]
            outcome = {"result": result}
        else:
            with pytest.raises(InterfaceBusyError) as caught:
                cursor.execute("SELECT %s", wrapped)
            assert caught.value is busy[0]
            assert events == ["entered", "busy"]
            outcome = {"exception": type(caught.value).__name__}
        sent = text_command_count(connection, "Com_select") - before
        assert sent == int(catch_busy)
        assert not cursor.closed
        record_property("f6_observed", json.dumps({
            "mysql": connection.server_version, "events": events, "closed": cursor.closed,
            "Com_select_delta": sent, **outcome,
        }))


def test_text_probe_uses_the_same_row_merge_decision_as_the_planner() -> None:
    sql = "INSERT INTO t VALUES (%s)"
    calls: list[int] = []

    def two_values(value: int) -> str:
        calls.append(value)
        return f"{value},{value + 1}"

    rows = [CustomEscape(value, two_values) for value in (3, 4)]
    expected = [b"\x03INSERT INTO t VALUES (3,4)", b"\x03INSERT INTO t VALUES (4,5)"]
    bind = _sqlaero._bind_sql  # pyright: ignore[reportPrivateUsage]
    assert bind(sql, rows, many=True) == expected
    assert calls == [3, 4]
    calls.clear()
    assert [row[0] for row in plan(sql, rows, many=True)] == expected
    assert calls == [3, 4]
    assert bind(sql, [3, 4], many=True) == [b"\x03INSERT INTO t VALUES (3),(4)"]


def test_text_probe_uses_ansi_quotes_for_template_and_fragment() -> None:
    wrapped = CustomEscape('"a\\"b"', str)
    bind = _sqlaero._bind_sql  # pyright: ignore[reportPrivateUsage]
    assert bind("SELECT %s", wrapped) == [b'\x03SELECT "a\\"b"']
    with pytest.raises(ProgrammingError, match="quote"):
        bind("SELECT %s", wrapped, ansi_quotes=True)


def test_pending_row_reencodes_the_saved_converter_result() -> None:
    calls: list[str] = []

    def quote(value: str) -> str:
        calls.append(value)
        return "'" + value + "'"

    item = CustomEscape("é", quote)
    first = b"\x03INSERT t VALUES ('\xc3\xa9')"
    second = b"\x03INSERT t VALUES ('\xe9')"
    actual = plan(
        "INSERT t VALUES (%s)", [item, item], many=True,
        limit=len(first), change_charset="latin1",
    )
    assert actual == [(first, 0, 1, False), (second, 1, 2, True)]
    assert calls == ["é", "é"]


@requires_mysql
def test_custom_error_keeps_the_completed_prefix(connection: Connection) -> None:
    error = RuntimeError("second request was not built")
    visited: list[int] = []

    def convert(value: int) -> str:
        visited.append(value)
        if value == 2:
            raise error
        return str(value)

    with connection.cursor() as cursor:
        cursor.execute("CREATE TEMPORARY TABLE escape_prefix (n INT)")
        cursor.execute("INSERT INTO escape_prefix VALUES (0)")
        with pytest.raises(RuntimeError) as caught:
            cursor.executemany(
                "UPDATE escape_prefix SET n=%s",
                [CustomEscape(value, convert) for value in (1, 2, 3)],
            )
        assert caught.value is error
        assert visited == [1, 2]
        cursor.execute("SELECT n FROM escape_prefix")
        assert cursor.fetchone() == (1,)


@requires_mysql
def test_call_uses_custom_in_and_inout_and_requires_literal_none_for_out(connection: Connection) -> None:
    name = "sqlaero_ce_" + uuid4().hex
    calls: list[int] = []

    def convert(value: int) -> str:
        calls.append(value)
        return str(value)

    with connection.cursor() as cursor:
        cursor.execute(
            f"CREATE PROCEDURE {name}(IN a INT, OUT b INT, INOUT c INT) "
            "BEGIN SET b = a + c; SET c = c + 1; SELECT a; END"
        )
        try:
            modes = ("IN", "OUT", "INOUT")
            local = CustomEscape(0, lambda value: calls.append(value) or "NULL")
            with pytest.raises(ValueError, match="None"):
                cursor.callproc(name, (1, local, 2), parameter_modes=modes)
            assert calls == []
            with connection.cursor(prepared=True) as prepared:
                before = statement_counts(connection)
                with pytest.raises(NotSupportedError):
                    prepared.callproc(name, (CustomEscape(7, convert), None, 2), parameter_modes=modes)
                assert statement_counts(connection) == before
            assert calls == []
            cursor.callproc(name, (CustomEscape(7, convert), None, CustomEscape(2, convert)),
                            parameter_modes=modes)
            assert cursor.fetchone() == (7,)
            while cursor.nextset() is not None:
                pass
            outputs = cursor.call_output_params
            assert outputs is not None and dict(outputs) == {1: 9, 2: 3}
            assert calls == [7, 2]
        finally:
            cursor.execute(f"DROP PROCEDURE {name}")


@requires_mysql
@pytest.mark.parametrize("raises", (False, True))
def test_custom_callback_retiring_a_transaction_preserves_the_actual_state(
    connection: Connection, raises: bool, record_property: Callable[[str, object], None],
) -> None:
    with connection.cursor() as setup:
        setup.execute("CREATE TEMPORARY TABLE escape_retire (n INT)")
    transaction = connection.transaction()
    current = transaction.__enter__()
    original = RuntimeError("callback retired its transaction")
    events: list[str] = []
    exited = False

    def convert(value: int) -> str:
        nonlocal exited
        events.append("entered")
        try:
            transaction.__exit__(None, None, None)
        except InterfaceBusyError:
            events.append("busy")
        finally:
            exited = True
        assert current.closed
        if raises:
            events.append("raising")
            raise original
        events.append("returning")
        return str(value)

    try:
        before = text_command_count(connection, "Com_insert")
        with pytest.raises(RuntimeError if raises else InterfaceError) as caught:
            current.execute("INSERT INTO escape_retire VALUES (%s)", CustomEscape(7, convert))
        assert exited and current.closed
        sent = text_command_count(connection, "Com_insert") - before
        assert sent == 0
        if raises:
            assert events == ["entered", "busy", "raising"]
            assert caught.value is original
        else:
            assert events == ["entered", "busy", "returning"]
            assert type(caught.value) is InterfaceError and not caught.value.is_server_error
        with connection.cursor() as check:
            check.execute("SELECT COUNT(*) FROM escape_retire")
            rows = check.fetchone()
            assert rows == (0,)
            record_property("f6_observed", json.dumps({
                "mysql": connection.server_version, "events": events, "closed": current.closed,
                "exception": type(caught.value).__name__, "Com_insert_delta": sent,
                "preserved_exception": caught.value is original, "rows": rows,
            }))
    finally:
        if not exited:
            transaction.__exit__(None, None, None)
        connection.rollback()


@requires_mysql
@pytest.mark.parametrize("label", ("84", "97"))
def test_independent_connections_share_one_immutable_wrapper(label: str) -> None:
    workers = 4
    entered = Barrier(workers)

    def convert(value: int) -> str:
        entered.wait(timeout=5)
        return str(abs(value))

    wrapped = CustomEscape(-7, convert)

    def read() -> tuple[object, ...] | None:
        result = None
        with live(label) as separate, separate.cursor() as cursor:
            cursor.execute("SELECT %s, CONNECTION_ID()", wrapped)
            result = cursor.fetchone()
        return result

    with ThreadPoolExecutor(max_workers=workers) as pool:
        futures = tuple(pool.submit(read) for _ in range(workers))
        results = tuple(future.result(timeout=10) for future in futures)
    assert all(result is not None and result[0] == 7 for result in results)
    assert len({result[1] for result in results if result is not None}) == workers
