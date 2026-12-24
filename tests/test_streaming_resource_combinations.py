"""Resource pauses retain prepared, compressed and managed CALL ownership."""

from collections.abc import Generator
from contextlib import contextmanager
from uuid import uuid4

import pytest
from sqlaero import Connection
from sqlaero.errors import InterfaceBusyError, OperationalError
from tests._support.mysql_env import live, requires_mysql
from tests._support.streaming import (
    PACKET_LIMIT, PAYLOAD_BYTES, RESULT_LIMIT, ROWS, assert_one_execution, assert_resource_error,
    consume_small_batches,
)

PRIVATE_CALL_PREFIX = "_sqlaero_call_"


def assert_wire_busy(connection: Connection) -> None:
    """A resource pause does not transfer the response lease to a new command."""
    with connection.cursor() as blocked:
        with pytest.raises(InterfaceBusyError):
            blocked.execute("SELECT 99")


def private_slot_nullness(observer: Connection, target: int) -> dict[str, bool]:
    """Read only private slot names and NULL flags, never user variable values."""
    result: dict[str, bool] = {}
    with observer.cursor() as cursor:
        cursor.execute(
            "SELECT v.VARIABLE_NAME,v.VARIABLE_VALUE IS NULL "
            "FROM performance_schema.user_variables_by_thread AS v "
            "JOIN performance_schema.threads AS t ON t.THREAD_ID=v.THREAD_ID "
            "WHERE t.PROCESSLIST_ID=%s AND LEFT(v.VARIABLE_NAME,14)=%s "
            "ORDER BY v.VARIABLE_NAME", (target, PRIVATE_CALL_PREFIX),
        )
        for name, null in cursor.fetchall():
            assert isinstance(name, str) and name.startswith(PRIVATE_CALL_PREFIX)
            assert type(null) is int and null in (0, 1)
            result[name] = bool(null)
    return result


@contextmanager
def owned_resource_routine(label: str) -> Generator[str, None, None]:
    """Create and finally remove only this case's uniquely named procedure."""
    name = "a_resource_combo_" + uuid4().hex
    qualified = "`sqlaero_test`.`" + name + "`"
    with live(label) as setup, setup.cursor() as create:
        create.execute(
            f"CREATE PROCEDURE {qualified}(IN row_total INT,OUT doubled INT,INOUT counter INT) "
            "BEGIN SET @a_combo_calls=COALESCE(@a_combo_calls,0)+1; "
            "WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM seq WHERE n<row_total) "
            f"SELECT n AS ordinal,REPEAT('x',{PAYLOAD_BYTES}) AS payload,"
            "(@a_resource_visits:=@a_resource_visits+1) AS visits FROM seq ORDER BY n; "
            "SET doubled=row_total*2; SET counter=counter+1; END"
        )
        try:
            yield name
        finally:
            create.execute(f"DROP PROCEDURE IF EXISTS {qualified}")


@requires_mysql
@pytest.mark.parametrize("label", ["84", "97"])
@pytest.mark.parametrize(("compression", "dictionary", "finish"), [
    pytest.param("zlib", False, "read", id="binary-zlib-read"),
    pytest.param("zstd", True, "close", id="binary-zstd-dict-close"),
])
def test_prepared_compressed_pause_resumes_or_drains_without_reexecution(
    label: str, compression: str, dictionary: bool, finish: str,
) -> None:
    with live(label, compression=compression, result_memory_limit=RESULT_LIMIT,
              total_result_memory_limit=512 * 1024, max_received_packet=PACKET_LIMIT) as connection:
        with connection.cursor() as setup:
            setup.execute("SET @a_resource_visits=0")
        cursor = (connection.cursor(dict, streaming=True, prepared=True) if dictionary
                  else connection.cursor(streaming=True, prepared=True))
        cursor.execute(
            "WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM seq WHERE n<%s) "
            "SELECT n AS ordinal,REPEAT('x',%s) AS payload,"
            "(@a_resource_visits:=@a_resource_visits+1) AS visits FROM seq ORDER BY n",
            (ROWS, PAYLOAD_BYTES),
        )
        columns = cursor.columns
        with pytest.raises(OperationalError) as failure:
            cursor.fetchall()
        assert_resource_error(failure.value, RESULT_LIMIT)
        assert not connection.closed and cursor.prepared
        assert_wire_busy(connection)
        assert cursor.scroll(0, mode="absolute") is None
        if finish == "read":
            consume_small_batches(cursor, dictionary)
        cursor.close()
        assert cursor.closed and cursor.columns is columns
        assert cursor.row_count == cursor.batch_row_count == ROWS
        assert_one_execution(connection)


@requires_mysql
@pytest.mark.parametrize("label", ["84", "97"])
@pytest.mark.parametrize("multi_statements", [False, True], ids=["split", "combined"])
@pytest.mark.parametrize(("prepared", "compression", "dictionary", "finish"), [
    pytest.param(False, None, False, "read", id="text-raw-read"),
    pytest.param(True, "zstd", True, "read", id="binary-zstd-dict-read"),
    pytest.param(False, "zlib", True, "close", id="text-zlib-dict-close"),
    pytest.param(True, None, False, "close", id="binary-raw-close"),
])
def test_call_resource_pause_keeps_outputs_pending_and_private_stages_ordered(
    label: str, prepared: bool, compression: str | None, dictionary: bool, finish: str,
    multi_statements: bool,
) -> None:
    with owned_resource_routine(label) as name, live(
        label, compression=compression, result_memory_limit=RESULT_LIMIT,
        total_result_memory_limit=512 * 1024, max_received_packet=PACKET_LIMIT,
        multi_statements=multi_statements,
    ) as connection, live(label) as observer:
        with connection.cursor() as setup:
            setup.execute("SET @a_resource_visits=0,@a_combo_calls=0")
        before = private_slot_nullness(observer, connection.connection_id)
        assert before == {}
        cursor = (connection.cursor(dict, streaming=True, prepared=prepared) if dictionary
                  else connection.cursor(streaming=True, prepared=prepared))
        args = [ROWS, None, 41]
        assert cursor.callproc(name, args, database="sqlaero_test",
                               parameter_modes=("IN", "OUT", "INOUT")) is None
        assert args == [ROWS, None, 41]
        columns = cursor.columns
        with pytest.raises(OperationalError) as failure:
            cursor.fetchall()
        assert_resource_error(failure.value, RESULT_LIMIT)
        assert not connection.closed
        assert cursor.call_output_params is None and cursor.call_output_params is None
        assert_wire_busy(connection)
        paused = private_slot_nullness(observer, connection.connection_id)
        if prepared:
            assert paused == before
        else:
            assert len(paused) == 2
            # A combined text request already contains initialization, CALL,
            # output SELECT and cleanup in that order. The server can complete
            # all four while the client retains unread packets. NULL private
            # slots do not imply ready public output or a released wire lease.
            # A split request has not sent its output SELECT/cleanup yet.
            if not multi_statements:
                assert any(null is False for null in paused.values())
        assert cursor.columns is columns and cursor.scroll(0, mode="absolute") is None
        if finish == "read":
            consume_small_batches(cursor, dictionary)
            assert cursor.call_output_params is None
            assert cursor.nextset() is True
            assert cursor.description is None
            assert cursor.nextset() is None
            assert cursor.columns.names == ()
        else:
            cursor.close()
            assert cursor.closed
        outputs = cursor.call_output_params
        assert outputs is not None and dict(outputs) == {1: ROWS * 2, 2: 42}
        assert cursor.call_output_params is outputs
        after = private_slot_nullness(observer, connection.connection_id)
        if prepared:
            assert after == before
        else:
            assert after.keys() == paused.keys() and all(after.values())
        with connection.cursor() as check:
            check.execute("SELECT @a_combo_calls,@a_resource_visits")
            assert check.fetchone() == (1, ROWS)
        assert columns.names == ("ordinal", "payload", "visits")
        cursor.close()
        assert cursor.call_output_params is outputs and dict(outputs) == {1: ROWS * 2, 2: 42}
