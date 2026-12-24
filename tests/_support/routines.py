"""Module-scoped stored procedures and CALL result assertions."""

from __future__ import annotations

from collections.abc import Iterator, Mapping
from dataclasses import dataclass
from itertools import count
import os
from typing import Any, cast, TYPE_CHECKING
from uuid import uuid4

import pytest

from .mysql_env import live
from .providers import drain

if TYPE_CHECKING:
    import sqlaero
    type CursorType = type[sqlaero.Cursor | sqlaero.DictCursor | sqlaero.SSCursor | sqlaero.SSDictCursor]


PREFIX = os.environ.get('SQLAERO_TEST_CALLPROC_PREFIX') or ('dcpd_' + uuid4().hex[:12])
IDS = count(1000)


def quote(name: str) -> str:
    return '`' + name.replace('`', '``') + '`'


def scalar(connection: Any, sql: str) -> Any:
    with connection.cursor() as cur:
        cur.execute(sql)
        return cur.fetchone()[0]


def streaming(kind: CursorType) -> bool:
    import sqlaero

    return kind in (sqlaero.SSCursor, sqlaero.SSDictCursor)


def formatted(kind: CursorType, name: str, *values: Any) -> tuple[Any, ...]:
    import sqlaero

    if kind in (sqlaero.DictCursor, sqlaero.SSDictCursor):
        return tuple({name: value} for value in values)
    return tuple((value,) for value in values)


def readonly_outputs(cursor: Any, expected: dict[int, Any]) -> Mapping[int, Any]:
    raw = cursor.call_output_params
    if not isinstance(raw, Mapping):
        raise AssertionError("CALL output parameters must be a mapping")
    outputs = cast(Mapping[int, Any], raw)
    if tuple(outputs) != tuple(expected):
        raise AssertionError()
    if dict(outputs) != expected:
        raise AssertionError()
    if cursor.call_output_params is not outputs:
        raise AssertionError()
    with pytest.raises(TypeError):
        cast(Any, outputs)[999] = 'cannot mutate'
    with pytest.raises(AttributeError):
        cursor.call_output_params = {}
    return outputs


def session_variables(connection: Any) -> dict[str, Any]:
    """Observe this session only, without guessing any driver's private names."""
    with connection.cursor() as cur:
        cur.execute('SELECT v.VARIABLE_NAME,v.VARIABLE_VALUE '
                    'FROM performance_schema.user_variables_by_thread AS v '
                    'JOIN performance_schema.threads AS t ON t.THREAD_ID=v.THREAD_ID '
                    'WHERE t.PROCESSLIST_ID=CONNECTION_ID() ORDER BY v.VARIABLE_NAME')
        return dict(cur.fetchall())


@dataclass
class Routines:
    label: str
    database: str
    names: dict[str, str]
    table: str
    quoted_database: str | None
    database_error: str | None
    typed: tuple[object, ...] | None = None
    variables_error: str | None = None

    def qualified(self, name: str) -> str:
        return quote(self.database) + '.' + quote(self.names[name])


@pytest.fixture(scope='module', params=('84', '97'))
def routines(request: pytest.FixtureRequest) -> Iterator[Routines]:
    from sqlaero.errors import SQLAeroError

    if 'SQLAERO_TEST_MYSQL_ROOT' not in os.environ:
        pytest.skip('requires explicitly selected owned MySQL fixtures')
    label = str(request.param)
    names = {key: PREFIX + '_' + key for key in (
        'pure', 'zero', 'null', 'echo', 'adjust', 'typed', 'sparse', 'failure', 'receipt', 'quoted',
    )}
    names['quoted'] += '`name.with.dot'
    table = PREFIX + '_receipts'
    created: list[str] = []
    quoted_database = None
    database_error = None
    with live(label) as setup, setup.cursor() as cur:
        database = scalar(setup, 'SELECT DATABASE()')
        prefix = quote(database) + '.'
        cur.execute(f'DROP TABLE IF EXISTS {prefix}{quote(table)}')
        cur.execute(f'CREATE TABLE {prefix}{quote(table)} (v INT PRIMARY KEY) ENGINE=InnoDB')
        bodies = {
            'pure': '(IN a BIGINT, IN b BIGINT) BEGIN SELECT a+b AS value UNION ALL SELECT a+b+1; SELECT b AS second; END',
            'zero': '() BEGIN SELECT 42 AS value; END',
            'null': '(IN a BIGINT) BEGIN SELECT a IS NULL AS value; END',
            'echo': '(IN a VARBINARY(64)) BEGIN SELECT a AS value; END',
            'adjust': '(IN n BIGINT, OUT result BIGINT, INOUT counter BIGINT) BEGIN SELECT n AS value; SET result=n*2; SET counter=COALESCE(counter,0)+1; SELECT counter AS second; END',
            'typed': "(OUT d DECIMAL(12,2), OUT j JSON, OUT day_value DATE, OUT binary_value VARBINARY(4), OUT nullable_value INT) BEGIN SET d=12.50; SET j=JSON_OBJECT('v',1); SET day_value='2024-02-29'; SET binary_value=X'00FF'; SET nullable_value=NULL; END",
            'sparse': '(IN assign_value INT, OUT result BIGINT) BEGIN IF assign_value THEN SET result=99; END IF; SELECT assign_value AS value; END',
            'failure': "(IN n INT, OUT result INT) BEGIN SET result=444; SELECT n AS value; SIGNAL SQLSTATE '45000' SET MYSQL_ERRNO=1644, MESSAGE_TEXT='dcpd original CALL failure'; END",
            'receipt': f'(IN n INT, OUT result INT) BEGIN INSERT INTO {prefix}{quote(table)} VALUES(n); SET result=n*2; SELECT n AS value; END',
            'quoted': '() BEGIN SELECT 73 AS value; END',
        }
        try:
            for key, body in bodies.items():
                name = prefix + quote(names[key])
                cur.execute(f'DROP PROCEDURE IF EXISTS {name}')
                cur.execute(f'CREATE PROCEDURE {name} {body}')
                created.append(name)
            candidate = PREFIX + '`database'
            try:
                cur.execute(f'CREATE DATABASE {quote(candidate)}')
            except SQLAeroError as error:
                if error.code not in (1044, 1142, 1227):
                    raise
                database_error = f'CREATE DATABASE unavailable: {type(error).__name__} code={error.code}'
            else:
                quoted_database = candidate
                name = quote(candidate) + '.' + quote(names['zero'])
                cur.execute(f'CREATE PROCEDURE {name} {bodies["zero"]}')
            bundle = Routines(label, database, names, table, quoted_database, database_error)
            slots = [f'@{quote(PREFIX + "_control_" + str(i))}' for i in range(5)]
            cur.execute('SET ' + ','.join(f'{slot}=NULL' for slot in slots))
            cur.execute(f'CALL {bundle.qualified("typed")}({",".join(slots)})')
            drain(cur)
            cur.decode_json = True
            cur.execute('SELECT ' + ','.join(slots))
            bundle.typed = cur.fetchone()
            cur.execute('SET ' + ','.join(f'{slot}=NULL' for slot in slots))
            try:
                session_variables(setup)
            except SQLAeroError as error:
                if error.code not in (1044, 1142, 1227):
                    raise
                bundle.variables_error = f'performance_schema variable inspection unavailable: {type(error).__name__} code={error.code}'
            yield bundle
        finally:
            for name in reversed(created):
                cur.execute(f'DROP PROCEDURE IF EXISTS {name}')
            if quoted_database is not None:
                cur.execute(f'DROP DATABASE IF EXISTS {quote(quoted_database)}')
            cur.execute(f'DROP TABLE IF EXISTS {prefix}{quote(table)}')
