"""Prepared lifecycle facts on real MySQL and one explicitly controlled ERR.

The shared lifecycle relay follows the existing public packet-relay tests. It
intercepts one EXECUTE before server execution and sends a complete 1243/1615
ERR. Authentication, PREPARE, CLOSE and the next explicit execution still use
the owned server. This is not a naturally occurring MySQL reprepare failure.
"""

import pytest
from sqlaero.errors import SQLAeroError
from tests._support.lifecycle import lifecycle_connection
from tests._support.mysql_env import live, requires_mysql
from tests._support.providers import buffered, row, statement_counts


@requires_mysql
@pytest.mark.parametrize('label', ['84', '97'])
@pytest.mark.parametrize('dictionary', [False, True])
def test_actual_use_rebuilds_the_same_template_on_the_next_explicit_execution(
    label: str, dictionary: bool,
) -> None:
    with live(label) as connection, connection.cursor() as setup:
        setup.execute('SELECT DATABASE()')
        original = setup.fetchone()
        assert original is not None and isinstance(original[0], str)
        database = original[0]
        sql = 'SELECT DATABASE() AS active_schema, %s AS value'
        with buffered(connection, dictionary) as current:
            before = statement_counts(connection)
            for index, schema in enumerate((database, 'information_schema', database)):
                if index:
                    setup.execute('USE `' + schema.replace('`', '``') + '`')
                assert current.execute(sql, (index,)) == 1
                assert current.fetchone() == row(dictionary, active_schema=schema, value=index)
                counts = statement_counts(connection)
                assert counts['Client_stmt_prepare'] == before['Client_stmt_prepare'] + min(index + 1, 2)
                assert counts['Com_stmt_close'] == before['Com_stmt_close']
                assert counts['Com_stmt_execute'] == before['Com_stmt_execute'] + index + 1
            assert connection.ping()


@requires_mysql
@pytest.mark.parametrize('label', ['84', '97'])
@pytest.mark.parametrize('dictionary', [False, True])
def test_actual_charset_and_collation_changes_rebuild_before_native_binding(
    label: str, dictionary: bool,
) -> None:
    settings = (
        ('SET NAMES utf8mb4 COLLATE utf8mb4_0900_ai_ci', 'utf8mb4', 'utf8mb4_0900_ai_ci'),
        ('SET NAMES latin1 COLLATE latin1_swedish_ci', 'latin1', 'latin1_swedish_ci'),
        ("SET SESSION collation_connection='latin1_bin'", 'latin1', 'latin1_bin'),
        ('SET NAMES utf8mb4 COLLATE utf8mb4_0900_ai_ci', 'utf8mb4', 'utf8mb4_0900_ai_ci'),
    )
    sql = 'SELECT %s AS value, CHARSET(%s) AS charset_name, COLLATION(%s) AS collation_name'
    with live(label) as connection, connection.cursor() as setup:
        with buffered(connection, dictionary) as current:
            before = statement_counts(connection)
            for index, (setting, charset, collation) in enumerate(settings):
                setup.execute(setting)
                assert current.execute(sql, ('é', 'é', 'é')) == 1
                assert current.fetchone() == row(
                    dictionary, value='é', charset_name=charset, collation_name=collation,
                )
                counts = statement_counts(connection)
                assert counts['Client_stmt_prepare'] == before['Client_stmt_prepare'] + min(index + 1, 3)
                assert counts['Com_stmt_close'] == before['Com_stmt_close']
                assert counts['Com_stmt_execute'] == before['Com_stmt_execute'] + index + 1
            assert connection.ping()


@requires_mysql
@pytest.mark.parametrize('label', ['84', '97'])
@pytest.mark.parametrize('dictionary', [False, True])
def test_failed_replacement_prepare_keeps_old_handle_and_its_buffered_result(
    label: str, dictionary: bool,
) -> None:
    sql = 'SELECT %s AS stable UNION ALL SELECT %s'
    with lifecycle_connection(label, None) as (connection, events), buffered(connection, dictionary) as current:
        current.execute(sql, (11, 12))
        assert current.fetchone() == row(dictionary, stable=11)
        columns = current.columns
        before = statement_counts(connection)
        with pytest.raises(SQLAeroError) as caught:
            current.execute('SELECT FROM')
        assert caught.value.code == 1064 and caught.value.is_server_error is True
        assert caught.value.error_info.stage == 'cursor.execute'
        assert any('target SQL was not executed' in note for note in caught.value.__notes__)
        failed = statement_counts(connection)
        assert failed['Client_stmt_prepare'] == before['Client_stmt_prepare'] + 1
        assert failed['Com_stmt_close'] == before['Com_stmt_close']
        assert failed['Com_stmt_execute'] == before['Com_stmt_execute']
        assert columns is not None and columns.names == ('stable',)
        assert current.columns is not None and current.columns.names == ('stable',)
        assert current.fetchone() == row(dictionary, stable=12)
        assert not connection.closed
        assert current.execute(sql, (21, 22)) == 2
        assert current.fetchall() == (row(dictionary, stable=21), row(dictionary, stable=22))
        recovered = statement_counts(connection)
        assert recovered['Client_stmt_prepare'] == failed['Client_stmt_prepare']
        assert recovered['Com_stmt_close'] == failed['Com_stmt_close']
        assert recovered['Com_stmt_execute'] == failed['Com_stmt_execute'] + 1
        assert [event for event, _ in events] == [
            'prepare request', 'prepare', 'execute', 'prepare request', 'prepare ERR', 'execute',
        ]
        assert events[1][1] == events[2][1] == events[5][1]
        assert events[4][1] == 1064


@requires_mysql
@pytest.mark.parametrize('label', ['84', '97'])
@pytest.mark.parametrize('dictionary', [False, True])
@pytest.mark.parametrize('code', [1243, 1615])
def test_complete_controlled_invalid_handle_err_rebuilds_only_on_explicit_next_call(
    label: str, dictionary: bool, code: int,
) -> None:
    with lifecycle_connection(label, code) as (connection, events):
        with buffered(connection, dictionary) as current:
            with pytest.raises(SQLAeroError) as caught:
                current.execute('SELECT %s AS value', (7,))
            assert caught.value.code == code and caught.value.is_server_error is True
            assert not connection.closed
            failure = 'forgotten' if code == 1243 else 'injected'
            assert [event for event, _ in events] == ['prepare request', 'prepare', 'execute', failure]
            old_identifier = events[1][1]
            assert events[2][1] == old_identifier
            if code == 1243:
                assert events[3][1] == old_identifier
            else:
                assert caught.value.message == 'controlled lifecycle execute error'
            assert connection.ping()
            assert events[4:] == [('close', old_identifier)]
            events.append(('explicit next call', 0))
            assert current.execute('SELECT %s AS value', (8,)) == 1
            assert current.fetchone() == row(dictionary, value=8)
            assert [event for event, _ in events] == [
                'prepare request', 'prepare', 'execute', failure, 'close',
                'explicit next call', 'prepare request', 'prepare', 'execute',
            ]
            new_identifier = events[-2][1]
            assert new_identifier != old_identifier and events[-1][1] == new_identifier
            assert current.execute('SELECT %s AS value', (9,)) == 1
            assert current.fetchone() == row(dictionary, value=9)
            assert events[9:] == [('execute', new_identifier)]
            assert connection.ping()
