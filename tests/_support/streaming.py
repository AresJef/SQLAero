"""Independent streaming quota observations."""

from __future__ import annotations

from typing import TYPE_CHECKING

if TYPE_CHECKING:
    from sqlaero import Connection, SSCursor, SSDictCursor
    from sqlaero.errors import OperationalError
    type StreamingCursor = SSCursor | SSDictCursor


ROWS = 128
PAYLOAD_BYTES = 4096
RESULT_LIMIT = 64 * 1024
PACKET_LIMIT = 16 * 1024
Row = tuple[object, ...] | dict[str, object]


def expected_row(ordinal: int, dictionary: bool) -> Row:
    """Use literal server values, independent of native buffering decisions."""
    payload = "x" * PAYLOAD_BYTES
    if dictionary:
        return {"ordinal": ordinal, "payload": payload, "visits": ordinal}
    return (ordinal, payload, ordinal)


def consume_small_batches(cursor: StreamingCursor, dictionary: bool, rows: int = ROWS) -> None:
    """Check every original row rather than accepting a prefix or replay."""
    for ordinal in range(1, rows + 1):
        if cursor.fetchmany(1) != (expected_row(ordinal, dictionary),):
            raise AssertionError()
    if cursor.fetchmany(1) != ():
        raise AssertionError()
    if not cursor.row_count == cursor.batch_row_count == rows:
        raise AssertionError()


def assert_one_execution(connection: Connection, rows: int = ROWS) -> None:
    """Read the completed response's own session counter without rerunning it."""
    with connection.cursor() as observer:
        observer.execute("SELECT @a_resource_visits")
        if observer.fetchone() != (rows,):
            raise AssertionError()


def assert_resource_error(error: OperationalError, limit: int) -> None:
    """Configured native quotas are local resource errors with real bounds."""
    from sqlaero.errors import OperationalError, SQLAeroErrorCode

    if type(error) is not OperationalError:
        raise AssertionError()
    if error.code != SQLAeroErrorCode.RESOURCE_LIMIT:
        raise AssertionError()
    if error.is_server_error is not False:
        raise AssertionError()
    if str(limit) not in error.message:
        raise AssertionError()
