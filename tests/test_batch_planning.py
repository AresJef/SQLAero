"""Request planning shared by execution and complete local SQL previews."""

# pyright: reportPrivateUsage=false

from datetime import datetime, timedelta, tzinfo
from typing import Any

import pytest
from sqlaero import _sqlaero
from sqlaero.errors import OperationalError, ProgrammingError
from tests._support.native import plan


def test_omitted_arguments_keep_original_template_and_empty_source_range() -> None:
    assert plan("SELECT '%s', 10%%3") == [(b"\x03SELECT '%s', 10%%3", 0, 0, True)]
    assert plan("SELECT %s", None) == [(b"\x03SELECT NULL", 0, 1, True)]
    with pytest.raises(TypeError):
        plan("SELECT %s", ...)


def test_insert_and_positional_bind_keep_complete_rows_and_scalar_bytes() -> None:
    rows = [(7, "中'", True), (-3, "x", None)]
    prefix = b"\x03INSERT INTO t(a,b,c) VALUES "
    first = "(7,'中\\\'',1)".encode()
    second = b"(-3,'x',NULL)"
    assert plan("INSERT INTO t(a,b,c) VALUES (%s,%s,%s)", rows, many=True) == [
        (prefix + first + b"," + second, 0, 2, True),
    ]
    assert plan("SELECT %s,%s,%s", [7, "中'", True]) == [
        ("\x03SELECT 7,'中\\\'',1".encode(), 0, 1, True),
    ]


@pytest.mark.parametrize("prepared", [False, True])
@pytest.mark.parametrize("bound", [False, True])
@pytest.mark.parametrize(
    "prefix", ["a" * 65527, "😀" + "a" * 285000], ids=["ucs2-window", "ucs4-window"],
)
def test_sql_source_preserves_surrogate_runs_across_read_windows(
    prepared: bool, bound: bool, prefix: str,
) -> None:
    start = len("SELECT '") + len(prefix)
    sql = f"SELECT '{prefix}\ud800\udc00'"
    with pytest.raises(UnicodeEncodeError) as caught:
        if bound:
            plan(sql, [], prepared=prepared)
        else:
            plan(sql, prepared=prepared)
    error = caught.value
    assert error.object is sql
    assert (error.start, error.end, error.encoding, error.reason) == (
        start, start + 2, "utf8mb4", "surrogates are not valid input characters",
    )


def test_unbound_sql_source_preserves_packet_error_byte_window() -> None:
    with pytest.raises(OperationalError, match="requires 262145 bytes") as caught:
        plan("SELECT '" + "a" * 300000 + "'", limit=125000)
    assert caught.value.code == 65538


def test_empty_source_ranges_are_not_invented_rows() -> None:
    assert plan("SELECT 1", [], many=True) == [(b"\x03SELECT 1", 0, 0, True)]
    assert plan("INSERT t () VALUES ()", [(), ()], many=True) == [
        (b"\x03INSERT t () VALUES (),()", 0, 2, True),
    ]
    with pytest.raises(ProgrammingError):
        plan("SELECT %s", [], many=True)


def test_request_count_and_final_flag_follow_actual_requests() -> None:
    assert plan("SELECT %s", [1, 2, 3], many=True) == [
        (b"\x03SELECT 1", 0, 1, False), (b"\x03SELECT 2", 1, 2, False),
        (b"\x03SELECT 3", 2, 3, True),
    ]
    assert plan("SELECT %s; SELECT %s", (1, 2)) == [
        (b"\x03SELECT 1; SELECT 2", 0, 1, True),
    ]
    assert plan("INSERT t VALUES (%s)", [1, 2, 3], many=True, limit=len(b"\x03INSERT t VALUES (1),(2),(3)")) == [
        (b"\x03INSERT t VALUES (1),(2),(3)", 0, 3, True),
    ]


class CountingZone(tzinfo):
    def __init__(self) -> None:
        self.calls = 0

    def utcoffset(self, dt: datetime | None) -> timedelta:
        self.calls += 1
        return timedelta(hours=1)


@pytest.mark.parametrize("as_items", [False, True])
def test_rollover_keeps_encoded_row_when_context_is_unchanged(as_items: bool) -> None:
    zone = CountingZone()
    date = datetime(2024, 1, 2, 3, 4, 5, tzinfo=zone)
    request = b"\x03INSERT t VALUES ('2024-01-02 02:04:05')"
    dates = [date, date, date]
    source = dict(enumerate(dates)).items() if as_items else dates
    assert plan("INSERT t VALUES (%s)", source, many=True, limit=len(request)) == [
        (request, 0, 1, False), (request, 1, 2, False), (request, 2, 3, True),
    ]
    assert zone.calls == 3


def test_new_confirmed_context_reencodes_only_retained_rollover_row() -> None:
    first = b"\x03INSERT t VALUES ('\xc3\xa9')"
    assert plan("INSERT t VALUES (%s)", ["é", "é"], many=True, limit=len(first),
                change_charset="latin1") == [
        (first, 0, 1, False), (b"\x03INSERT t VALUES ('\xe9')", 1, 2, True),
    ]


def test_prepared_display_plans_rows_without_text_values_merging() -> None:
    assert plan("INSERT t VALUES (%s)", [1, 2], many=True, prepared=True) == [
        (b"\x03INSERT t VALUES (1)", 0, 1, False),
        (b"\x03INSERT t VALUES (2)", 1, 2, True),
    ]


@pytest.mark.optional_provider
def test_natural_table_and_zero_field_record_keep_the_shared_row_roles() -> None:
    np: Any = pytest.importorskip("numpy")
    pd: Any = pytest.importorskip("pandas")

    for table in (np.array([[1, 2], [3, 4]]), pd.DataFrame({"a": [1, 3], "b": [2, 4]})):
        assert plan("INSERT t VALUES (%s,%s)", table) == [
            (b"\x03INSERT t VALUES (1,2),(3,4)", 0, 2, True),
        ]
    assert plan("SELECT 1", np.empty((0, 2))) == [(b"\x03SELECT 1", 0, 0, True)]
    assert plan("SELECT 1", np.empty((1,), dtype=[])[0]) == [(b"\x03SELECT 1", 0, 1, True)]


@pytest.mark.optional_provider
def test_arrow_natural_table_keeps_the_shared_row_role() -> None:
    pa: Any = pytest.importorskip("pyarrow")
    assert plan("INSERT t VALUES (%s,%s)", pa.table({"a": [1, 3], "b": [2, 4]})) == [
        (b"\x03INSERT t VALUES (1,2),(3,4)", 0, 2, True),
    ]


@pytest.mark.parametrize(("sql", "args", "expected"), [
    ("INSERT t VALUES (1,%s,NULL,TRUE,FALSE,DEFAULT)", [7, 8],
     b"\x03INSERT t VALUES (1,7,NULL,TRUE,FALSE,DEFAULT),(1,8,NULL,TRUE,FALSE,DEFAULT)"),
    ("INSERT t VALUES (%s),(%s) AS new ON DUPLICATE KEY UPDATE a=new.a+1", [(1, 2), (3, 4)],
     b"\x03INSERT t VALUES (1),(2),(3),(4) AS new ON DUPLICATE KEY UPDATE a=new.a+1"),
    ("REPLACE t PARTITION (p0,p1) (a,b) VALUES (%s,2)", [7, 8],
     b"\x03REPLACE t PARTITION (p0,p1) (a,b) VALUES (7,2),(8,2)"),
    ("INSERT t VALUES ROW(%s,DEFAULT),ROW(2,%s) ON DUPLICATE KEY UPDATE b=b+1", [(1, 3), (4, 5)],
     b"\x03INSERT t VALUES ROW(1,DEFAULT),ROW(2,3),ROW(4,DEFAULT),ROW(2,5) ON DUPLICATE KEY UPDATE b=b+1"),
])
def test_approved_expansions_keep_exact_complete_fragments(
    sql: str, args: object, expected: bytes,
) -> None:
    assert plan(sql, args, many=True) == [(expected, 0, 2, True)]


def test_whole_row_proof_comes_from_the_shared_value_writer() -> None:
    assert plan("INSERT t VALUES %s", [(1, "A"), [2, "B"]], many=True, itemize=False) == [
        (b"\x03INSERT t VALUES (1,'A'),(2,'B')", 0, 2, True),
    ]
    assert plan("INSERT t VALUES %s", [((1, 2),), ((3, 4),)], many=True) == [
        (b"\x03INSERT t VALUES (1,2),(3,4)", 0, 2, True),
    ]
    assert plan("INSERT t VALUES %s", [(), ()], many=True, itemize=False) == [
        (b"\x03INSERT t VALUES (),()", 0, 2, True),
    ]
    with pytest.raises(ProgrammingError):
        plan("INSERT t VALUES %s", [], many=True, itemize=False)


def test_mixed_whole_row_and_scalar_values_flush_in_input_order() -> None:
    assert plan("INSERT t VALUES %s", [(1,), (2,), "(3)", "(4)", (5,), (6,)],
                many=True, itemize=False) == [
        (b"\x03INSERT t VALUES (1),(2)", 0, 2, False),
        (b"\x03INSERT t VALUES '(3)'", 2, 3, False),
        (b"\x03INSERT t VALUES '(4)'", 3, 4, False),
        (b"\x03INSERT t VALUES (5),(6)", 4, 6, True),
    ]
    assert plan("INSERT t VALUES %s", [b"(1)", b"(2)"], many=True, itemize=False) == [
        (b"\x03INSERT t VALUES CAST(X'283129' AS BINARY)", 0, 1, False),
        (b"\x03INSERT t VALUES CAST(X'283229' AS BINARY)", 1, 2, True),
    ]


@pytest.mark.optional_provider
def test_native_object_cells_publish_actual_writer_roles() -> None:
    np: Any = pytest.importorskip("numpy")
    pd: Any = pytest.importorskip("pandas")

    array = np.empty(2, dtype=object)
    array[:] = [(1, 2), (3, 4)]
    for vector in (array, pd.Series([(1, 2), (3, 4)])):
        assert plan("INSERT t VALUES (%s,%s)", vector, many=True) == [
            (b"\x03INSERT t VALUES (1,2),(3,4)", 0, 2, True),
        ]
        assert plan("INSERT t VALUES %s", vector, many=True, itemize=False) == [
            (b"\x03INSERT t VALUES (1,2),(3,4)", 0, 2, True),
        ]
        with pytest.raises(ProgrammingError):
            plan("INSERT t VALUES %s", vector, many=True)
    for table in (np.array([[1, 2], [3, 4]]), pd.DataFrame({"a": [1, 3], "b": [2, 4]})):
        assert plan("INSERT t VALUES %s", table, itemize=False) == [
            (b"\x03INSERT t VALUES (1,2),(3,4)", 0, 2, True),
        ]


@pytest.mark.optional_provider
def test_nested_arrow_cells_publish_actual_writer_roles() -> None:
    pa: Any = pytest.importorskip("pyarrow")
    source = pa.array([[1, 2], [3, 4]])
    assert plan("INSERT t VALUES (%s,%s)", source, many=True) == [
        (b"\x03INSERT t VALUES (1,2),(3,4)", 0, 2, True),
    ]
    assert plan("INSERT t VALUES %s", source, many=True, itemize=False) == [
        (b"\x03INSERT t VALUES (1,2),(3,4)", 0, 2, True),
    ]
    with pytest.raises(ProgrammingError):
        plan("INSERT t VALUES %s", source, many=True)


def test_original_multiple_groups_cannot_be_split_to_satisfy_request_limit() -> None:
    sql = "INSERT t VALUES (%s),(%s) AS new ON DUPLICATE KEY UPDATE a=new.a+1"
    request = b"\x03INSERT t VALUES (1),(2) AS new ON DUPLICATE KEY UPDATE a=new.a+1"
    assert plan(sql, [(1, 2), (3, 4)], many=True, limit=len(request)) == [
        (request, 0, 1, False),
        (b"\x03INSERT t VALUES (3),(4) AS new ON DUPLICATE KEY UPDATE a=new.a+1", 1, 2, True),
    ]
    from sqlaero.errors import OperationalError
    with pytest.raises(OperationalError):
        plan(sql, [(1, 2)], many=True, limit=len(request) - 1)


def test_text_probe_does_not_guess_whole_row_roles_from_strings() -> None:
    assert _sqlaero._bind_sql("INSERT t VALUES %s", ["(1)", "(2)"], many=True) == [
        b"\x03INSERT t VALUES '(1)'", b"\x03INSERT t VALUES '(2)'",
    ]


@pytest.mark.parametrize("itemize", [False, True])
def test_prepared_display_uses_native_single_value_role_validation(itemize: bool) -> None:
    from sqlaero.errors import NotSupportedError
    assert plan("SELECT %s", 42, prepared=True, itemize=itemize) == [(b"\x03SELECT 42", 0, 1, True)]
    value: object = ((1, 2),) if itemize else (1, 2)
    with pytest.raises(NotSupportedError):
        plan("SELECT %s", value, prepared=True, itemize=itemize)


def test_prepared_display_rejects_active_raw_question_without_rejecting_literals() -> None:
    with pytest.raises(ProgrammingError, match="SQL character 12"):
        plan("SELECT '中', ?", (), prepared=True)
    assert plan("SELECT '?%s%%', %s /* ? %s */", 7, prepared=True) == [
        ("\x03SELECT '?%s%%', 7 /* ? %s */".encode(), 0, 1, True),
    ]


@pytest.mark.optional_provider
def test_prepared_display_native_structures_and_empty_roles_match_parameter_sink() -> None:
    np: Any = pytest.importorskip("numpy")
    from sqlaero.errors import NotSupportedError

    # many=False is one empty argument row; an empty many=True source has
    # no source rows but still performs its synthetic zero-parameter call.
    assert plan("SELECT 1", [], prepared=True) == [(b"\x03SELECT 1", 0, 1, True)]
    assert plan("SELECT 1", np.empty(0), prepared=True) == [(b"\x03SELECT 1", 0, 1, True)]
    assert plan("SELECT 1", np.empty(0), many=True, itemize=False, prepared=True) == [(b"\x03SELECT 1", 0, 0, True)]
    with pytest.raises(ProgrammingError):
        plan("SELECT 1", np.empty(0), itemize=False, prepared=True)
    with pytest.raises(NotSupportedError):
        plan("SELECT %s", np.empty(0), itemize=False, prepared=True)
    assert plan("SELECT %s", np.array([[1], [2]]), prepared=True) == [
        (b"\x03SELECT 1", 0, 1, False), (b"\x03SELECT 2", 1, 2, True),
    ]
    with pytest.raises(NotSupportedError):
        plan("SELECT %s", np.empty(1, dtype=[])[0], itemize=False, prepared=True)


@pytest.mark.optional_provider
def test_prepared_display_rejects_nested_arrow_parameters() -> None:
    pa: Any = pytest.importorskip("pyarrow")
    from sqlaero.errors import NotSupportedError
    with pytest.raises(NotSupportedError):
        plan("SELECT %s", pa.array([[1, 2]]), itemize=False, prepared=True)


def test_prepared_display_checks_native_packet_size_without_capping_readable_sql() -> None:
    from sqlaero.errors import OperationalError
    value = b"x" * 100
    readable = b"\x03SELECT CAST(X'" + b"78" * 100 + b"' AS BINARY)"
    # Native EXECUTE: 10-byte header + bitmap/new-types flag/type pair (4),
    # one length byte + 100 data bytes. The displayed SQL is deliberately larger.
    assert len(readable) > 115
    assert plan("SELECT %s", value, prepared=True, limit=115) == [(readable, 0, 1, True)]
    with pytest.raises(OperationalError):
        plan("SELECT %s", value, prepared=True, limit=114)
    with pytest.raises(OperationalError):
        plan("SELECT %s", 1, prepared=True, limit=21)
    assert plan("SELECT %s", 1, prepared=True, limit=22) == [(b"\x03SELECT 1", 0, 1, True)]


def test_prepared_display_reads_base_values_and_invokes_approved_protocol_once() -> None:
    class Number(int):
        calls = 0
        def __int__(self) -> int:
            self.calls += 1
            return 7
    source = Number(1)
    assert plan("SELECT %s", source, prepared=True) == [(b"\x03SELECT 1", 0, 1, True)]
    assert source.calls == 0
    zone = CountingZone()
    source_time = datetime(2024, 1, 2, 3, 4, 5, tzinfo=zone)
    assert plan("SELECT %s", source_time, prepared=True) == [(b"\x03SELECT '2024-01-02 02:04:05'", 0, 1, True)]
    assert zone.calls == 1


def test_prepared_display_omitted_arguments_keep_unbound_text_but_guard_raw_questions() -> None:
    sql = "SELECT %(name)s, 10%%3 /*+ %s */"
    assert plan(sql, prepared=True) == [(b"\x03" + sql.encode(), 0, 0, True)]
    with pytest.raises(ProgrammingError, match="raw '\\?'"):
        plan("SELECT ?", prepared=True)
    assert plan("SELECT %s", None, prepared=True) == [(b"\x03SELECT NULL", 0, 1, True)]
