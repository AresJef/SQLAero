"""Lazy columnar provider selection and server observations."""

from __future__ import annotations

from typing import Any, Literal, TYPE_CHECKING

import pytest

if TYPE_CHECKING:
    from sqlaero import Connection, Cursor, DictCursor


BACKENDS = ("Arrow", "Pandas", "Polars")


def provider(backend: str) -> Any:
    if backend == "Polars":
        return pytest.importorskip("polars")
    arrow = pytest.importorskip("pyarrow")
    return arrow if backend == "Arrow" else pytest.importorskip("pandas")


def kind(backend: str, streaming: bool) -> Any:
    import sqlaero

    return getattr(sqlaero, ("SS" if streaming else "") + backend + "Cursor")


def columnar_rows(batch: Any, backend: str) -> list[tuple[Any, ...]]:
    module = provider(backend)
    if backend == "Arrow":
        if type(batch) is not module.Table:
            raise AssertionError()
        if not all(field.nullable for field in batch.schema):
            raise AssertionError()
        return list(zip(*(col.to_pylist() for col in batch.columns), strict=True))
    if type(batch) is not module.DataFrame:
        raise AssertionError()
    if backend == "Polars":
        return batch.rows()
    if not isinstance(batch.index, module.RangeIndex):
        raise AssertionError()
    if (batch.index.start, batch.index.stop, batch.index.step) != (0, len(batch), 1):
        raise AssertionError()
    if not all(isinstance(dtype, module.ArrowDtype) for dtype in batch.dtypes):
        raise AssertionError()
    return list(zip(*(col.array.__arrow_array__().to_pylist()
                      for _, col in batch.items()), strict=True))


def schema(batch: Any, backend: str) -> tuple[tuple[str, ...], list[Any]]:
    if backend == "Arrow":
        return tuple(batch.column_names), batch.schema.types
    if backend == "Pandas":
        return tuple(batch.columns), [dtype.pyarrow_dtype for dtype in batch.dtypes]
    return tuple(batch.columns), batch.dtypes


def questions(db: Any) -> int:
    with db.cursor() as observer:
        observer.execute("SHOW SESSION STATUS LIKE 'Questions'")
        return int(observer.fetchone()[1])


def buffered(connection: Connection, dictionary: bool, *, prepared: bool = True) -> Cursor | DictCursor:
    """Select the public row family without inventing another Cursor class."""
    return connection.cursor(dict if dictionary else tuple, prepared=prepared)


def row(dictionary: bool, **values: object) -> tuple[object, ...] | dict[str, object]:
    """Spell identical expected data in the two public row representations."""
    return values if dictionary else tuple(values.values())


def statement_counts(connection: Connection) -> dict[str, int]:
    """Keep raw server counts and distinguish client PREPARE from reprepare."""
    counts: dict[str, int] = {}
    with connection.cursor() as observer:
        count = observer.execute(
            "SHOW SESSION STATUS WHERE Variable_name IN "
            "('Com_stmt_prepare','Com_stmt_reprepare','Com_stmt_execute','Com_stmt_close')"
        )
        if count != 4:
            raise AssertionError(count)
        for name, value in observer.fetchall():
            if not (isinstance(name, str) and isinstance(value, str)):
                raise AssertionError()
            counts[name] = int(value)
    if counts.keys() != {'Com_stmt_prepare', 'Com_stmt_reprepare', 'Com_stmt_execute', 'Com_stmt_close'}:
        raise AssertionError()
    # MySQL increments both raw counters for one internal reprepare. These
    # sessions never issue SQL PREPARE, so their difference counts client work.
    counts['Client_stmt_prepare'] = counts['Com_stmt_prepare'] - counts['Com_stmt_reprepare']
    return counts


def text_command_count(connection: Connection, command: Literal["Com_select", "Com_insert", "Com_call_procedure"]) -> int:
    with connection.cursor() as observer:
        observer.execute(f"SHOW SESSION STATUS LIKE '{command}'")
        row = observer.fetchone()
        if not (row is not None and row[0] == command):
            raise AssertionError()
        value = row[1]
        if not isinstance(value, str):
            raise AssertionError()
        return int(value)
    raise AssertionError(f"Unable to read {command} from the MySQL session")


def drain(cursor: Any) -> list[tuple[tuple[str, ...] | None, Any, int | None]]:
    result: list[tuple[tuple[str, ...] | None, Any, int | None]] = []
    while True:
        names = None if cursor.description is None else cursor.columns.names
        rows = None if names is None else cursor.fetchall()
        result.append((names, rows, cursor.row_count))
        if cursor.nextset() is None:
            return result


def target_command_counts(connection: Any) -> dict[str, int]:
    """Observe real target commands using a separate ordinary text Cursor."""
    with connection.cursor() as observer:
        observer.execute("SHOW SESSION STATUS WHERE Variable_name IN "
                         "('Com_stmt_prepare','Com_call_procedure')")
        result = {name: int(value) for name, value in observer.fetchall()}
        if set(result) != {'Com_stmt_prepare', 'Com_call_procedure'}:
            raise AssertionError()
        return result


def retirement_counts(connection: Connection) -> dict[str, int]:
    """Track target commands separately from legitimate prepared cleanup."""
    counts = statement_counts(connection)
    counts["Com_insert"] = text_command_count(connection, "Com_insert")
    counts["Com_call_procedure"] = text_command_count(connection, "Com_call_procedure")
    return counts


def check_retirement(connection: Connection, before: dict[str, int]) -> None:
    after = retirement_counts(connection)
    delta = {key: value - before[key] for key, value in after.items()}
    closes = delta.pop("Com_stmt_close")
    if closes not in (0, 1) or any(delta.values()):
        raise AssertionError((delta, closes))
