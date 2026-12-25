"""Installed Escape inputs through the public Cursor and owned MySQL servers."""
# pyright: reportPrivateUsage=false

from datetime import datetime, timedelta, tzinfo
from decimal import Decimal, ROUND_HALF_UP, localcontext
from uuid import uuid4

import pytest
from sqlaero import Cursor

from sqlaero.errors import DataError
from sqlaero.typing import EscapeInput
from tests._support.mysql_env import live, requires_mysql


@pytest.mark.optional_provider
@requires_mysql
@pytest.mark.parametrize("label", ["84", "97"])
@pytest.mark.parametrize("kind", ["batch", "table"])
@pytest.mark.parametrize("itemize", [False, True])
def test_binary_arrow_schema_metadata_keeps_the_actual_inserted_values(
    label: str, kind: str, itemize: bool,
) -> None:
    pa = pytest.importorskip("pyarrow")
    field = pa.field("value", pa.int64(), metadata={b"\xff": b"field\0\xff"})
    schema = pa.schema([field], metadata={b"info": b"schema\0\xff"})
    factory = pa.RecordBatch.from_arrays if kind == "batch" else pa.Table.from_arrays
    source = factory([pa.array([1, None, 2])], schema=schema)
    source.validate(full=True)
    with live(label) as connection, connection.cursor() as cursor:
        cursor.execute("CREATE TEMPORARY TABLE opaque_metadata_input (value BIGINT)")
        sql = "INSERT INTO opaque_metadata_input VALUES (%s)" if itemize else "INSERT INTO opaque_metadata_input VALUES %s"
        assert cursor.execute(sql, source, itemize=itemize) == 3
        assert cursor.row_count == 3 and cursor.warning_count == 0
        cursor.execute("SELECT value FROM opaque_metadata_input ORDER BY value")
        assert cursor.fetchall() == ((None,), (1,), (2,))


@pytest.mark.optional_provider
@requires_mysql
@pytest.mark.parametrize("label", ["84", "97"])
@pytest.mark.parametrize("many", [False, True])
@pytest.mark.parametrize("itemize", [False, True])
def test_zero_field_record_executes_one_real_default_row(
    label: str, many: bool, itemize: bool,
) -> None:
    np = pytest.importorskip("numpy")
    record = np.zeros(1, dtype=[]).view(np.recarray)[0]
    with live(label) as connection, connection.cursor() as cursor:
        cursor.execute("CREATE TEMPORARY TABLE empty_record_input (id BIGINT AUTO_INCREMENT PRIMARY KEY, value INT DEFAULT 7)")
        sql = "INSERT INTO empty_record_input () VALUES ()" if many or itemize else "INSERT INTO empty_record_input () VALUES %s"
        assert cursor.execute(sql, record, many=many, itemize=itemize) == 1
        assert cursor.row_count == 1 and cursor.lastrowid == 1
        cursor.execute("SELECT id,value FROM empty_record_input")
        assert cursor.fetchall() == ((1, 7),)


@pytest.mark.optional_provider
@requires_mysql
@pytest.mark.parametrize("label", ["84", "97"])
@pytest.mark.parametrize("kind", ["numpy", "pandas"])
@pytest.mark.parametrize("many", [False, True])
@pytest.mark.parametrize("itemize", [False, True])
def test_natural_table_depth_rejection_keeps_the_old_public_result(
    label: str, kind: str, many: bool, itemize: bool,
) -> None:
    np = pytest.importorskip("numpy")
    with live(label) as connection, connection.cursor() as cursor:
        for levels in [62, 63]:
            cell: object = 7
            for _ in range(levels):
                cell = [cell]
            storage = np.empty((1, 1), dtype=object)
            storage[0, 0] = cell
            source = storage if kind == "numpy" else pytest.importorskip("pandas").DataFrame(storage)
            cursor.execute("SELECT 41")
            if levels == 63:
                with pytest.raises(DataError) as caught:
                    cursor.execute("SELECT %s", source, many=many, itemize=itemize)
                assert type(caught.value) is DataError and caught.value.code == 65543
                assert cursor.fetchone() == (41,)
            else:
                assert cursor.execute("SELECT %s", source, many=many, itemize=itemize) == 1
                assert cursor.fetchone() == (7,)


@requires_mysql
@pytest.mark.parametrize("label", ["84", "97"])
@pytest.mark.parametrize("use_decimal", [False, True])
def test_high_scale_decimal_literal_round_trip_and_target_scale(label: str, use_decimal: bool) -> None:
    with live(label) as connection, connection.cursor() as cursor:
        cursor.use_decimal = use_decimal
        for source in [Decimal("1e-31"), Decimal("-1e-65"), Decimal("0." + "12345" * 13)]:
            cursor.execute("SELECT %s", (source,))
            actual = cursor.fetchone()
            assert actual is not None
            expected = source if use_decimal else float(source)
            assert actual == (expected,)
            assert isinstance(actual[0], Decimal if use_decimal else float)
            exponent = source.as_tuple().exponent
            assert isinstance(exponent, int)
            assert cursor.columns[0].scale == -exponent
        cursor.execute("CREATE TEMPORARY TABLE decimal_input_probe (value DECIMAL(65,30))")
        values = [Decimal("1e-31"), Decimal("-1e-65"), Decimal("0.12345678901234567890123456789015"), Decimal("-0.12345678901234567890123456789015")]
        cursor.execute("INSERT INTO decimal_input_probe VALUES (%s)", [(value,) for value in values], many=True)
        assert cursor.row_count == len(values)
        cursor.execute("SELECT value FROM decimal_input_probe")
        with localcontext() as context:
            context.prec = 80
            expected = [value.quantize(Decimal("1e-30"), rounding=ROUND_HALF_UP) for value in values]
        if not use_decimal:
            expected = [float(value) for value in expected]
        assert cursor.fetchall() == tuple((value,) for value in expected)


@pytest.mark.optional_provider
@requires_mysql
@pytest.mark.parametrize("label", ["84", "97"])
def test_arrow_decimal256_signed_boundaries_round_trip_exactly_through_mysql(label: str) -> None:
    pa = pytest.importorskip("pyarrow")
    numbers = [0, -1, -(2**127), 2**127 - 1, -(2**127) - 1, 2**127, 2**200 + 123, -(2**200 + 123)]
    values: list[Decimal | None] = [None, *(Decimal(str(number)) for number in numbers)]
    source = pa.array(values, type=pa.decimal256(76, 0))
    expected = ((None,), *((Decimal(str(number)),) for number in sorted(numbers)))
    with live(label) as connection, connection.cursor() as cursor:
        cursor.use_decimal = True
        cursor.execute("CREATE TEMPORARY TABLE decimal256_input_probe (value DECIMAL(65,0))")
        assert cursor.execute("INSERT INTO decimal256_input_probe VALUES (%s)", source, many=True) == len(values)
        assert cursor.row_count == len(values) and cursor.warning_count == 0
        cursor.execute("SELECT value FROM decimal256_input_probe ORDER BY value")
        actual = cursor.fetchall()
        assert actual == expected
        assert all(row[0] is None or isinstance(row[0], Decimal) for row in actual)


@pytest.mark.optional_provider
@requires_mysql
@pytest.mark.parametrize("label", ["84", "97"])
@pytest.mark.parametrize("truncate", [False, True])
def test_source_nanoseconds_are_truncated_before_mysql_for_both_server_modes(label: str, truncate: bool) -> None:
    np = pytest.importorskip("numpy")
    with live(label) as connection, connection.cursor() as cursor:
        mode = "STRICT_ALL_TABLES" + (",TIME_TRUNCATE_FRACTIONAL" if truncate else "")
        cursor.execute("SET SESSION sql_mode=%s", (mode,))
        stamp = np.datetime64("2024-01-02T03:04:05.123456789", "ns")
        duration = np.timedelta64(123456789, "ns")
        cursor.execute("SELECT CAST(%s AS DATETIME(6)),CAST(%s AS TIME(6))", (stamp, duration))
        # MySQL text/prepared truncate locally; server fractional mode cannot
        # round a nanosecond fraction which is no longer sent to the server.
        microsecond = 123456
        assert cursor.fetchone() == (datetime(2024, 1, 2, 3, 4, 5, microsecond), timedelta(microseconds=microsecond))
        cursor.execute("CREATE TEMPORARY TABLE temporal_input_probe (d DATETIME(6), t TIME(6))")
        cursor.execute("INSERT INTO temporal_input_probe VALUES (%s,%s)", (stamp, duration))
        cursor.execute("SELECT d,t FROM temporal_input_probe")
        assert cursor.fetchone() == (datetime(2024, 1, 2, 3, 4, 5, microsecond), timedelta(microseconds=microsecond))


@pytest.mark.optional_provider
@requires_mysql
@pytest.mark.parametrize("label", ["84", "97"])
@pytest.mark.parametrize("provider", ["numpy", "pandas", "arrow", "polars"])
def test_natural_table_source_uses_public_cursor_batch_and_actual_rows(label: str, provider: str) -> None:
    if provider == "numpy":
        np = pytest.importorskip("numpy")
        source = np.array([[1, 2], [3, 4]], dtype=np.int64)
    elif provider == "pandas":
        pd = pytest.importorskip("pandas")
        source = pd.DataFrame({"x": pd.array([1, 3], dtype="Int64"), "y": pd.array([2, 4], dtype="Int64")})
    elif provider == "arrow":
        pa = pytest.importorskip("pyarrow")
        source = pa.table({"x": [1, 3], "y": [2, 4]})
    else:
        pl = pytest.importorskip("polars")
        source = pl.DataFrame({"x": [1, 3], "y": [2, 4]})
    with live(label) as connection, connection.cursor() as cursor:
        cursor.execute("CREATE TEMPORARY TABLE typed_table_probe (x BIGINT, y BIGINT)")
        cursor.execute("INSERT INTO typed_table_probe VALUES (%s,%s)", source)
        assert cursor.row_count == 2
        cursor.execute("SELECT x,y FROM typed_table_probe ORDER BY x")
        assert cursor.fetchall() == ((1, 2), (3, 4))


def table_input(provider: str, rows: list[tuple[int, object]], *, objects: bool = False) -> EscapeInput:
    """Construct the same logical rows using each provider's actual storage."""
    if provider == "numpy":
        np = pytest.importorskip("numpy")
        return np.array(rows, dtype=object)
    if provider == "pandas":
        pd = pytest.importorskip("pandas")
        return pd.DataFrame({"id": [row[0] for row in rows],
                             "value": pd.Series([row[1] for row in rows], dtype=object)})
    if provider.startswith("pandas-category-"):
        pd = pytest.importorskip("pandas")
        storage = provider.removeprefix("pandas-category-")
        if storage == "pyarrow":
            pytest.importorskip("pyarrow")
        values = pd.array([row[1] for row in rows], dtype=pd.StringDtype(storage=storage))
        return pd.DataFrame({"id": [row[0] for row in rows], "value": pd.Categorical(values)})
    if provider == "arrow":
        pa = pytest.importorskip("pyarrow")
        return pa.table({"id": [row[0] for row in rows], "value": [row[1] for row in rows]})
    pl = pytest.importorskip("polars")
    values = [row[1] for row in rows]
    return pl.DataFrame({"id": [row[0] for row in rows],
                         "value": pl.Series("value", values, dtype=pl.Object) if objects else values})


def current_insert_ack(cursor: Cursor) -> int:
    """Read one real INSERT result's count without substituting batch totals."""
    count = cursor.row_count
    assert type(count) is int and count > 0
    assert cursor.rowcount == cursor.affected_rows == count
    assert cursor.warning_count == 0 and cursor.description is None
    return count


@pytest.mark.optional_provider
@requires_mysql
@pytest.mark.parametrize("label", ["84", "97"])
def test_multi_index_owned_signed_tuple_uses_public_cursor_and_current_context(label: str) -> None:
    pd = pytest.importorskip("pandas")
    numbers = [-9223372036854775808, 9223372036854775807]
    text = ["first'\\value", "next'\\value"]
    codes = [0, 1] * 18
    source = pd.MultiIndex(
        levels=[pd.Index(numbers, dtype="int64"), pd.Index(text, dtype=object)],
        codes=[codes, codes],
    )
    expected = tuple((numbers[code], text[code]) for code in codes)
    with live(label) as connection, connection.cursor() as cursor:
        cursor.execute("CREATE TEMPORARY TABLE multi_leaf_probe (pos INT AUTO_INCREMENT PRIMARY KEY,id BIGINT,value VARCHAR(128))")
        assert cursor.execute("INSERT INTO multi_leaf_probe(id,value) VALUES %s", source, many=True, itemize=False) == 36
        assert cursor.row_count == 36
        cursor.execute("SELECT id,value FROM multi_leaf_probe ORDER BY pos")
        assert cursor.fetchall() == expected
        cursor.execute("TRUNCATE TABLE multi_leaf_probe")
        identifier = f"sqlaero_multi_change_context_{uuid4().hex[:12]}"
        cursor.execute(f"DROP PROCEDURE IF EXISTS {identifier}")
        cursor.execute(f"CREATE PROCEDURE {identifier}(IN input_id BIGINT,IN input_value VARCHAR(128)) "
                       "BEGIN INSERT INTO multi_leaf_probe(id,value) VALUES(input_id,input_value); "
                       "SET SESSION sql_mode='NO_BACKSLASH_ESCAPES'; END")
        try:
            cursor.execute("SET SESSION sql_mode=''")
            cursor.execute(f"CALL {identifier}%s", source, many=True, itemize=False)
            cursor.execute("SELECT id,value FROM multi_leaf_probe ORDER BY pos")
            assert cursor.fetchall() == expected
        finally:
            cursor.execute(f"DROP PROCEDURE IF EXISTS {identifier}")


@pytest.mark.optional_provider
@requires_mysql
@pytest.mark.parametrize("label", ["84", "97"])
def test_nullable_primitive_blocks_keep_actual_values_across_statement_rollover(label: str) -> None:
    pd = pytest.importorskip("pandas")
    np = pytest.importorskip("numpy")
    pytest.importorskip("pyarrow")
    numbers = [None if index % 7 == 6 else index - 500 for index in range(1025)]
    amounts = [None if index % 11 == 10 else float(np.float32(0.1 if index % 2 else 1.25)) for index in range(1025)]
    flags = [None if index % 13 == 12 else bool(index % 2) for index in range(1025)]
    source = pd.DataFrame({
        "x": pd.array(numbers, dtype="Int64"),
        "y": pd.array(amounts, dtype="Float32"),
        "z": pd.array(flags, dtype="boolean"),
    })
    expected = tuple((number, amount, None if flag is None else int(flag))
                     for number, amount, flag in zip(numbers, amounts, flags))
    with live(label, max_allowed_packet="2KB") as connection, connection.cursor() as cursor:
        cursor.execute("CREATE TEMPORARY TABLE nullable_block_probe "
                       "(pos INT AUTO_INCREMENT PRIMARY KEY,x BIGINT,y DOUBLE,z TINYINT)")
        assert cursor.execute("INSERT INTO nullable_block_probe(x,y,z) VALUES (%s,%s,%s)", source) == 1025
        assert cursor.batch_row_count == 1025
        counts = [current_insert_ack(cursor)]
        assert counts[0] < 1025
        while cursor.nextset():
            counts.append(current_insert_ack(cursor))
            assert cursor.batch_row_count == 1025
        assert sum(counts) == 1025
        cursor.execute("SELECT x,y,z FROM nullable_block_probe ORDER BY pos")
        assert cursor.fetchall() == expected


@pytest.mark.optional_provider
@requires_mysql
@pytest.mark.parametrize("label", ["84", "97"])
@pytest.mark.parametrize("provider", ["numpy", "pandas", "arrow", "polars", "pandas-category-python", "pandas-category-pyarrow"])
def test_typed_table_rollover_preserves_every_actual_row(label: str, provider: str) -> None:
    count = 600 if provider == "pandas-category-python" else 100
    rows: list[tuple[int, object]] = [(index, "x'\\" * 30) for index in range(count)]
    source = table_input(provider, rows)
    with live(label, max_allowed_packet="2KB") as connection, connection.cursor() as cursor:
        cursor.execute("CREATE TEMPORARY TABLE typed_rollover_probe (id INT PRIMARY KEY,value VARCHAR(128))")
        assert cursor.execute("INSERT INTO typed_rollover_probe VALUES (%s,%s)", source) == count
        assert cursor.batch_row_count == count
        counts = [current_insert_ack(cursor)]
        assert counts[0] < count
        while cursor.nextset():
            counts.append(current_insert_ack(cursor))
            assert cursor.batch_row_count == count
        assert sum(counts) == count
        cursor.execute("SELECT id,value FROM typed_rollover_probe ORDER BY id")
        assert cursor.fetchall() == tuple(rows)


@pytest.mark.optional_provider
@requires_mysql
@pytest.mark.parametrize("label", ["84", "97"])
@pytest.mark.parametrize("provider", ["numpy", "pandas", "polars"])
def test_typed_later_callback_failure_keeps_original_and_confirmed_prefix(label: str, provider: str) -> None:
    original = MemoryError("actual later typed-cell conversion failure")
    class BrokenZone(tzinfo):
        def utcoffset(self, dt: datetime | None) -> timedelta:
            raise original
    rows: list[tuple[int, object]] = [(index, "x" * 100) for index in range(100)]
    # Real int subclasses now read base storage; the approved tzinfo protocol
    # remains an actual callback and preserves the original late-error test.
    rows[70] = (70, datetime(2026, 11, 12, tzinfo=BrokenZone()))
    source = table_input(provider, rows, objects=True)
    with live(label, max_allowed_packet="2KB") as connection, connection.cursor() as cursor:
        cursor.execute("CREATE TEMPORARY TABLE typed_failure_probe (id INT PRIMARY KEY,value VARCHAR(128))")
        with pytest.raises(MemoryError) as caught:
            cursor.execute("INSERT INTO typed_failure_probe VALUES (%s,%s)", source)
        assert caught.value is original
        counts = [current_insert_ack(cursor)]
        assert cursor.batch_row_count is None
        notes = "\n".join(getattr(original, "__notes__", ()))
        assert "[70]" in notes and "confirmed " in notes and "not sent" in notes
        while True:
            try:
                more = cursor.nextset()
            except MemoryError as saved:
                assert type(saved) is type(original) and str(saved) == str(original)
                break
            assert more is True, "the retained local failure must follow every confirmed set"
            counts.append(current_insert_ack(cursor))
            assert cursor.batch_row_count is None
        assert cursor.batch_row_count is None
        # The temporary table belongs to this session. A separate Cursor keeps
        # observation independent of the failed Cursor's saved result boundary.
        with connection.cursor() as observer:
            observer.execute("SELECT COUNT(*) FROM typed_failure_probe")
            count = observer.fetchone()
            assert count is not None and isinstance(count[0], int) and 0 < count[0] <= 70
            assert count[0] == sum(counts)
            observer.execute("SELECT id,value FROM typed_failure_probe ORDER BY id")
            assert observer.fetchall() == tuple((index, "x" * 100) for index in range(count[0]))
            observer.execute("SELECT 42")
            assert observer.fetchone() == (42,)


@pytest.mark.optional_provider
@requires_mysql
@pytest.mark.parametrize("label", ["84", "97"])
@pytest.mark.parametrize("provider", ["numpy", "pandas", "arrow", "polars", "pandas-category-python", "pandas-category-pyarrow"])
def test_typed_rows_use_confirmed_changed_quoting_context(label: str, provider: str) -> None:
    values = ["first'\\value", "next'\\value", "last'\\value"]
    if provider == "numpy":
        np = pytest.importorskip("numpy")
        source = np.array(values, dtype=object)
    elif provider == "pandas":
        pd = pytest.importorskip("pandas")
        source = pd.Series(values)
    elif provider.startswith("pandas-category-"):
        pd = pytest.importorskip("pandas")
        storage = provider.removeprefix("pandas-category-")
        if storage == "pyarrow":
            pytest.importorskip("pyarrow")
        labels = pd.Index(pd.array(values, dtype=pd.StringDtype(storage=storage)))
        count = 600 if storage == "python" else 40
        values = (values * ((count + 2) // 3))[:count]
        source = pd.Categorical.from_codes([index % 3 for index in range(count)], categories=labels)
    elif provider == "arrow":
        pa = pytest.importorskip("pyarrow")
        labels = values
        values = (labels * 14)[:40]
        # Keep one long dictionary across the first confirmed mode change;
        # a chunk rollover would clear the cache independently of Context.
        source = pa.DictionaryArray.from_arrays(
            pa.array([index % 3 for index in range(40)], type=pa.int8()),
            pa.array(labels),
        )
    else:
        pl = pytest.importorskip("polars")
        source = pl.concat([pl.Series(values[:1]), pl.Series(values[1:])], rechunk=False)
    with live(label) as connection, connection.cursor() as cursor:
        cursor.execute("CREATE TEMPORARY TABLE typed_context_probe (id INT AUTO_INCREMENT PRIMARY KEY,value VARCHAR(128))")
        identifier = f"sqlaero_typed_change_context_{uuid4().hex[:12]}"
        cursor.execute(f"DROP PROCEDURE IF EXISTS {identifier}")
        cursor.execute(f"CREATE PROCEDURE {identifier}(IN input_value VARCHAR(128)) "
                       "BEGIN INSERT INTO typed_context_probe(value) VALUES(input_value); "
                       "SET SESSION sql_mode='NO_BACKSLASH_ESCAPES'; END")
        try:
            cursor.execute("SET SESSION sql_mode='' ")
            cursor.execute(f"CALL {identifier}(%s)", source, many=True)
            cursor.execute("SELECT value FROM typed_context_probe ORDER BY id")
            assert cursor.fetchall() == tuple((value,) for value in values)
        finally:
            cursor.execute(f"DROP PROCEDURE IF EXISTS {identifier}")
