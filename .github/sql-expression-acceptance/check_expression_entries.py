"""Record the missing C-A, C-B and X01 cases on the installed product wheel."""

import json
from pathlib import Path
import sys
from collections.abc import Callable, Iterator

from sqlaero import Connection, CustomEscape, connect, sqlfunc, sqlintv


def callback_contract(connection: Connection) -> dict[str, object]:
    attempts: list[str] = []

    class BindWrongSignature:
        def __get__(self, instance: object, owner: type[object]) -> Callable[[], str]:
            attempts.append("bind")
            return self.wrong

        @staticmethod
        def wrong() -> str:
            attempts.append("body")
            return "0"

    class WrongConverter:
        __call__ = BindWrongSignature()

        @property
        def __signature__(self) -> object:
            attempts.append("signature")
            raise AssertionError("No signature inspection is allowed")

    raw = [7]
    wrong = WrongConverter()
    invalid = CustomEscape(raw, wrong)  # type: ignore[arg-type]
    assert callable(wrong)
    assert invalid.value is raw and invalid.converter is wrong
    assert repr(invalid) and str(invalid) and not attempts
    try:
        connection.escape(invalid)
    except TypeError as error:
        wrong_error = str(error)
    else:
        raise AssertionError("A callable with the wrong signature returned SQL")
    assert "positional argument" in wrong_error and attempts == ["bind"], (wrong_error, attempts)

    events: list[tuple[str, int]] = []

    class AwaitableResult:
        def __await__(self) -> Iterator[object]:
            events.append(("awaited", 7))
            return iter(())

        def __str__(self) -> str:
            events.append(("coerced", 7))
            return "7"

    def return_awaitable(value: int) -> AwaitableResult:
        events.append(("converter", value))
        return AwaitableResult()

    try:
        connection.escape(CustomEscape(7, return_awaitable))  # type: ignore[arg-type]
    except TypeError as error:
        awaitable_error = str(error)
    else:
        raise AssertionError("The awaitable return was accepted as SQL")
    assert "exact" in awaitable_error and "str" in awaitable_error
    assert events == [("converter", 7)], events

    original = RuntimeError("callback's own exception")

    def fail(_: int) -> str:
        raise original

    try:
        connection.escape(CustomEscape(7, fail))
    except RuntimeError as error:
        assert error is original
    else:
        raise AssertionError("The converter exception did not propagate")
    return {
        "wrong_signature": {"constructor_read_display_events": [], "first_escape_events": attempts,
                            "error": {"type": "TypeError", "message": wrong_error}},
        "awaitable": {"events": events, "error": {"type": "TypeError", "message": awaitable_error}},
        "original_exception_identity_preserved": True,
    }


def expression_entries(connection: Connection) -> dict[str, object]:
    abs_expr = sqlfunc.ABS(-7)
    date_expr = sqlfunc.DAYOFMONTH(sqlfunc.DATE_ADD("2026-11-27", sqlintv.DAY(2)))
    expressions = (abs_expr, date_expr)
    sql = "SELECT %s, %s, %s"
    control = (7, 29, "ABS(-7)")
    args = (*expressions, control[2])
    escaped = [connection.escape(expression) for expression in expressions]
    assert escaped == ["ABS(-7)", "DAY(DATE_ADD('2026-11-27',INTERVAL 2 DAY))"], escaped
    rows: dict[str, object] = {}
    for streaming, label in ((False, "buffered"), (True, "streaming")):
        with connection.cursor(streaming=streaming) as cursor:
            expected_type = "SSCursor" if streaming else "Cursor"
            assert type(cursor).__name__ == expected_type
            preview = cursor.mogrify(sql, args)
            assert preview == f"SELECT {escaped[0]}, {escaped[1]}, 'ABS(-7)'", preview
            cursor.execute(sql, args)
            actual = cursor.fetchall()
            cursor.execute(sql, control)
            ordinary = cursor.fetchall()
            assert actual == ordinary == (control,), (label, actual, ordinary)
            rows[label] = {"class": type(cursor).__name__, "preview": preview, "expression_rows": actual,
                           "ordinary_rows": ordinary}

    with connection.cursor() as cursor:
        cursor.execute("CREATE TEMPORARY TABLE qa_expr_two (a INT, b INT)")
        count = cursor.executemany("INSERT INTO qa_expr_two VALUES (%s,%s)", [expressions, control[:2]])
        cursor.execute("SELECT a,b FROM qa_expr_two ORDER BY a,b")
        batch_rows = cursor.fetchall()
        assert count == 2 and batch_rows == ((7, 29), (7, 29)), (count, batch_rows)
        cursor.execute(
            "CREATE PROCEDURE qa_expr_calls(IN a INT, OUT b INT, INOUT c INT) "
            "BEGIN SET b = a + c; SET c = c + 1; SELECT a; END"
        )
        try:
            modes = ("IN", "OUT", "INOUT")
            calls: list[dict[str, object]] = []
            for label, call_args in (("expression", (abs_expr, None, date_expr)),
                                     ("ordinary", (7, None, 29))):
                cursor.callproc("qa_expr_calls", call_args, parameter_modes=modes)
                call_rows = cursor.fetchall()
                while cursor.nextset() is not None:
                    pass
                outputs = cursor.call_output_params
                assert outputs is not None
                assert call_rows == ((7,),) and dict(outputs) == {1: 36, 2: 30}, (call_rows, outputs)
                calls.append({"case": label, "rows": call_rows, "outputs": dict(outputs)})
            try:
                cursor.callproc("qa_expr_calls", (abs_expr, sqlfunc.ABS(0), date_expr),
                                parameter_modes=modes)
            except ValueError as error:
                out_error = str(error)
            else:
                raise AssertionError("An expression was accepted as an OUT source value")
            assert "None" in out_error, out_error
        finally:
            cursor.execute("DROP PROCEDURE qa_expr_calls")

    return {"public_escape": escaped, "select": rows, "batch": {"inserted": count, "rows": batch_rows},
            "call": calls, "out_error": {"type": "ValueError", "message": out_error}}


def main() -> None:
    source, output = map(Path, sys.argv[1:])
    records = json.loads(source.read_text())["instances"]
    assert {record["version"] for record in records} == {"8.4", "9.7"}
    results: dict[str, object] = {}
    failures = []
    for record in records:
        with connect(unix_socket=record["socket"], user="root", autocommit=True) as connection:
            with connection.cursor() as cursor:
                cursor.execute("CREATE DATABASE qa_expression_entries")
                cursor.execute("USE qa_expression_entries")
                cursor.execute("SELECT VERSION()")
                version, = cursor.fetchone()
                assert version.startswith(record["version"] + "."), version
            result: dict[str, object] = {}
            results[version] = result
            for name, check in (("C-A-C-B", callback_contract), ("X01", expression_entries)):
                try:
                    result[name] = check(connection)
                except Exception as error:
                    result[name] = {"error": type(error).__name__, "details": str(error)}
                    failures.append(f"{version} {name}")
            output.write_text(json.dumps(results, indent=2, ensure_ascii=False) + "\n")
    assert not failures, failures


if __name__ == "__main__":
    main()
