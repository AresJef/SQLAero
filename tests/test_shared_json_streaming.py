"""Native JSON fragments preserve one SQL value, control and actual facts."""

# pyright: reportPrivateUsage=false
from datetime import datetime, timedelta, tzinfo
import json
import re
from typing import NoReturn

import pytest

from sqlaero import JSON, Cursor, DictCursor, SSCursor, SSDictCursor, _sqlaero, json_dumps
from sqlaero.errors import OperationalError, SQLAeroErrorCode
from tests._support.mysql_env import live, requires_mysql


def test_utf8_packet_capacity_stops_before_a_later_json_source_protocol() -> None:
    calls: list[str] = []
    original = RuntimeError("later source must remain unread after request capacity fails")
    class Zone(tzinfo):
        def utcoffset(self, value: datetime | None) -> NoReturn:
            calls.append("offset")
            raise original
    payload = ["x" * (1024 * 1024), datetime(2026, 1, 1, tzinfo=Zone())]
    with pytest.raises(OperationalError) as caught:
        _sqlaero._bind_sql("SELECT %s", (JSON(payload),), limit=4096)
    assert caught.value.code == SQLAeroErrorCode.RESOURCE_LIMIT
    assert caught.value.is_server_error is False
    assert calls == []
    # The independent public document has no SQL packet quota. This proves
    # the later protocol is reachable, with its original exception intact.
    with pytest.raises(RuntimeError) as independent:
        json_dumps(payload)
    assert independent.value is original and calls == ["offset"]


@pytest.mark.parametrize("no_backslash", [False, True])
@pytest.mark.parametrize("marker", ["'", "\\"])
def test_nested_json_escape_budget_precedes_later_callback(marker: str, no_backslash: bool) -> None:
    calls: list[int] = []
    original = RuntimeError("later value")

    class Zone(tzinfo):
        def utcoffset(self, value: datetime | None) -> NoReturn:
            calls.append(1)
            raise original

    text = marker * 2200
    quote = b'"' if no_backslash else b'\\"'
    if marker == "'":
        escaped = b"''" if no_backslash else b"\\'"
    else:
        escaped = b"\\\\" if no_backslash else b"\\\\\\\\"
    expected = b"\x03SELECT '[[" + quote + escaped * len(text) + quote + b"]]'"
    assert _sqlaero._bind_sql(
        "SELECT %s", (JSON([[text]]),), no_backslash=no_backslash, limit=len(expected),
    ) == [expected]
    # The next item requires a comma and at least one byte before its getter.
    payload = JSON([[text, datetime(2026, 1, 1, tzinfo=Zone())]])
    with pytest.raises(OperationalError) as limited:
        _sqlaero._bind_sql("SELECT %s", (payload,), no_backslash=no_backslash, limit=len(expected) + 1)
    assert limited.value.code == SQLAeroErrorCode.RESOURCE_LIMIT
    assert calls == []
    with pytest.raises(RuntimeError) as reached:
        _sqlaero._bind_sql("SELECT %s", (payload,), no_backslash=no_backslash, limit=len(expected) + 2)
    assert reached.value is original and calls == [1]


def test_buffered_integer_array_does_not_bypass_sql_packet_limit() -> None:
    values = list(range(10000))
    expected = ("[" + ",".join(map(str, values)) + "]").encode()
    assert json_dumps(values) == expected
    calls: list[int] = []

    class Zone(tzinfo):
        def utcoffset(self, value: datetime | None) -> NoReturn:
            calls.append(1)
            raise RuntimeError("later value")

    payload = [*values, datetime(2026, 1, 1, tzinfo=Zone())]
    with pytest.raises(OperationalError) as limited:
        _sqlaero._bind_sql("SELECT %s", (JSON(payload),), limit=2048)
    assert limited.value.code == SQLAeroErrorCode.RESOURCE_LIMIT
    assert calls == []
    with pytest.raises(RuntimeError):
        json_dumps(payload)
    assert calls == [1]


def test_non_utf8_keeps_the_complete_document_content_error() -> None:
    document = '{"first":"é","last":"🙂"}'
    with pytest.raises(UnicodeEncodeError) as caught:
        _sqlaero._bind_sql("SELECT %s", (JSON({"first":"é","last":"🙂"}),), charset="latin1")
    assert caught.value.object == document
    index = document.index("🙂")
    assert (caught.value.start, caught.value.end) == (index, index + 1)


@requires_mysql
@pytest.mark.parametrize("label", ["84", "97"])
@pytest.mark.parametrize("kind", [Cursor, DictCursor, SSCursor, SSDictCursor])
@pytest.mark.parametrize("prepared", [False, True])
@pytest.mark.parametrize("no_backslash", [False, True])
def test_large_fragmented_json_has_the_same_real_database_value(
    label: str, kind: type[Cursor] | type[DictCursor] | type[SSCursor] | type[SSDictCursor],
    prepared: bool, no_backslash: bool,
) -> None:
    text = "é中🙂'\\\"\0\n" * 20000
    payload = {"long":text, "rows":[7, None, {"tail":"end"}]}
    with live(label) as connection:
        with connection.cursor(kind, prepared=prepared) as current:
            if no_backslash:
                current.execute("SET SESSION sql_mode='NO_BACKSLASH_ESCAPES'")
            current.decode_json = True
            current.execute("SELECT CAST(%s AS JSON) AS document", (JSON(payload),))
            expected = {"document":payload} if kind in (DictCursor, SSDictCursor) else (payload,)
            assert current.fetchone() == expected
            assert current.fetchone() is None
            assert json.loads(json_dumps(payload)) == payload


@requires_mysql
@pytest.mark.parametrize("label", ["84", "97"])
@pytest.mark.parametrize("kind", [Cursor, DictCursor, SSCursor, SSDictCursor])
def test_late_fragment_capacity_failure_preserves_the_real_confirmed_prefix(
    label: str, kind: type[Cursor] | type[DictCursor] | type[SSCursor] | type[SSDictCursor],
) -> None:
    calls: list[str] = []
    class Zone(tzinfo):
        def utcoffset(self, value: datetime | None) -> timedelta:
            calls.append("unexpected offset")
            return timedelta(0)
    values = [JSON({"id":7}), JSON(["x" * (1024 * 1024), datetime(2026, 1, 1, tzinfo=Zone())])]
    with live(label, max_allowed_packet="4KB") as connection:
        with connection.cursor() as setup:
            setup.execute("CREATE TEMPORARY TABLE json_fragment_prefix (document LONGTEXT)")
        with connection.cursor(kind) as current:
            with pytest.raises(OperationalError) as caught:
                current.execute("INSERT INTO json_fragment_prefix SELECT %s", values, many=True)
            assert caught.value.code == SQLAeroErrorCode.RESOURCE_LIMIT
            assert caught.value.is_server_error is False
            assert calls == []
            assert current.row_count == 1 and current.batch_row_count is None
            with pytest.raises(OperationalError):
                current.nextset()
        with connection.cursor() as check:
            check.execute("SELECT document FROM json_fragment_prefix")
            assert check.fetchall() == (("{\"id\":7}",),)
            check.execute("SELECT 42")
            assert check.fetchone() == (42,)


@pytest.mark.parametrize(("charset", "text", "encoded"), [
    ("utf8mb4", "'" * 800, b"\\'" * 800),
    ("sjis", "ｶ" * 800, b"\xb6" * 800),
    ("cp932", "ｶ" * 800, b"\xb6" * 800),
    ("utf8mb4", "a" * 4094, b"a" * 4094),
    ("utf8mb4", "a" * 4095, b"a" * 4095),
])
def test_json_request_counts_encoded_pending_bytes_before_callbacks(
    charset: str, text: str, encoded: bytes,
) -> None:
    calls: list[str] = []

    class Zone(tzinfo):
        def utcoffset(self, value: datetime | None) -> timedelta:
            calls.append("offset")
            return timedelta(0)

    # MySQL backslash mode quotes the two JSON string delimiters, too.
    prefix = b"\x03SELECT '"
    token = b'\\"' + encoded + b'\\"'
    expected = prefix + token + b"'"
    assert _sqlaero._bind_sql("SELECT %s", (JSON(text),), charset=charset, limit=len(expected)) == [expected]
    payload = [text, datetime(2026, 1, 1, tzinfo=Zone())]
    # The opening bracket makes the first complete token one byte too long.
    with pytest.raises(OperationalError) as caught:
        _sqlaero._bind_sql("SELECT %s", (JSON(payload),), charset=charset, limit=len(expected))
    assert caught.value.code == 65538
    assert calls == []
    json_dumps(payload)
    assert calls == ["offset"]


@pytest.mark.parametrize("kind", ["root", "array", "object", "nested", "frame", "escaped-key"])
def test_required_json_items_precede_user_callbacks(kind: str) -> None:
    calls: list[int] = []

    class Zone(tzinfo):
        def utcoffset(self, value: datetime | None) -> NoReturn:
            calls.append(1)
            raise RuntimeError("later callback")

    later = datetime(2026, 1, 1, tzinfo=Zone())
    sql = "SELECT %s"
    data: object
    if kind == "root":
        sql = "SELECT " + " " * 2040 + "%s"
        data = later
    elif kind == "array":
        data = ["a" * 2032, later]
    elif kind == "object":
        data = {"a" * 2031: later}
    elif kind == "nested":
        data = [["a" * 2030, later]]
    else:
        pd = pytest.importorskip("pandas")
        columns = ["a" * 1200, "b" * 1200] if kind == "frame" else ["'" * 1200, object()]
        data = pd.DataFrame([[later, 1]], columns=columns, dtype=object)
    with pytest.raises(OperationalError) as caught:
        _sqlaero._bind_sql(sql, (JSON(data),), limit=2048)
    assert caught.value.code == 65538
    assert calls == []
    if kind != "escaped-key":
        with pytest.raises(RuntimeError, match="later callback"):
            _sqlaero._bind_sql(sql, (JSON(data),), limit=4096)
        assert calls == [1]


@pytest.mark.parametrize(("charset", "suffix"), [("sjis", "日"), ("latin1", "'")])
@pytest.mark.parametrize("no_backslash", [False, True])
@pytest.mark.parametrize(("prefix", "invalid"), [(750, "🙂"), (1023, "🙂🙂"), (4093, "🙂🙂")])
def test_unencodable_json_keeps_counting_the_encodable_suffix(
    charset: str, suffix: str, no_backslash: bool, prefix: int, invalid: str,
) -> None:
    calls: list[int] = []

    class Zone(tzinfo):
        def utcoffset(self, value: datetime | None) -> timedelta:
            calls.append(1)
            return timedelta(0)

    data = ["a" * prefix + invalid + suffix * 800, datetime(2026, 1, 1, tzinfo=Zone())]
    limit = 2048 if prefix < 4093 else 5500
    with pytest.raises(OperationalError) as caught:
        _sqlaero._bind_sql("SELECT %s", (JSON(data),), charset=charset, limit=limit, no_backslash=no_backslash)
    assert caught.value.code == 65538 and calls == []
    with pytest.raises(UnicodeEncodeError) as content:
        _sqlaero._bind_sql("SELECT %s", (JSON(data),), charset=charset, limit=2 * limit, no_backslash=no_backslash)
    assert calls == [1]
    assert content.value.start == prefix + 2
    assert content.value.object == json_dumps(data).decode()


@pytest.mark.parametrize("data", ["ｶ" * 3000, {"ｶ" * 3000: 0}, ["a" * 4096, "b" * 4096]],
                         ids=["string", "key", "after-flush"])
def test_json_limit_uses_request_coordinates(data: str | list[str] | dict[str, int]) -> None:
    charset = "utf8mb4" if isinstance(data, list) else "sjis"
    limit = 5000 if isinstance(data, list) else 2048
    expected, = _sqlaero._bind_sql("SELECT %s", (JSON(data),), charset=charset)
    if isinstance(data, str):
        assert len(expected) == 3014
    assert _sqlaero._bind_sql("SELECT %s", (JSON(data),), charset=charset, limit=len(expected)) == [expected]
    with pytest.raises(OperationalError) as caught:
        _sqlaero._bind_sql("SELECT %s", (JSON(data),), charset=charset, limit=limit)
    assert caught.value.code == 65538
    message = str(caught.value)
    required = re.search(r"(\d+) bytes", message)
    assert required and limit < int(required[1]) <= len(expected)
    assert f"{limit}-byte limit" in message


@pytest.mark.parametrize("no_backslash", [False, True])
def test_json_field_reservations_match_final_request(no_backslash: bool) -> None:
    pd = pytest.importorskip("pandas")
    names = ["ｶ" * 800, "'\"\n" * 80]
    frame = pd.DataFrame([[0, 1], [2, 3]], columns=names)
    records = [dict(zip(names, row, strict=True)) for row in ((0, 1), (2, 3))]
    assert json_dumps(frame) == json_dumps(records)
    expected, = _sqlaero._bind_sql(
        "SELECT %s", (JSON(records),), charset="sjis", no_backslash=no_backslash,
    )
    assert _sqlaero._bind_sql(
        "SELECT %s", (JSON(frame),), charset="sjis", no_backslash=no_backslash, limit=len(expected),
    ) == [expected]
    with pytest.raises(OperationalError) as caught:
        _sqlaero._bind_sql(
            "SELECT %s", (JSON(frame),), charset="sjis", no_backslash=no_backslash, limit=len(expected) - 1,
        )
    assert caught.value.code == 65538
    empty = pd.DataFrame(columns=["a" * 3000])
    assert _sqlaero._bind_sql("SELECT %s", (JSON(empty),), limit=2048) == [b"\x03SELECT '[]'"]
    with pytest.raises(ValueError):
        _sqlaero._bind_sql("SELECT %s", (JSON(pd.DataFrame([[1, 2]], columns=["x", "x"])),), limit=2048)


@pytest.mark.parametrize("data", [["a" * 2032], ["a" * 2030, 0], {"a" * 2030: 0}])
def test_json_minimum_allows_exact_short_values(data: object) -> None:
    expected = b"\x03SELECT '" + json_dumps(data).replace(b'"', b'\\"') + b"'"
    assert len(expected) == 2048
    assert _sqlaero._bind_sql("SELECT %s", (JSON(data),), limit=2048) == [expected]
