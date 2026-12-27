"""Text callproc acceptance for all four cursor classes.

The direct-CALL control verifies these task-owned routines and server field
behavior. It is fixture evidence, not evidence that callproc is implemented.
"""

from collections.abc import Callable, Generator, Mapping
from contextlib import contextmanager
from decimal import Decimal
from functools import partial
from typing import Any, Literal, TypeAlias, cast

import pytest
import sqlaero
from sqlaero import Connection
from sqlaero.errors import InterfaceBusyError, SQLAeroError
from sqlaero.typing import EscapeInput
from tests._support.mysql_env import live, requires_mysql
from tests._support.providers import drain, target_command_counts
from tests._support.routines import (
    IDS, quote, scalar, streaming, formatted, readonly_outputs, session_variables, Routines,
    routines as routines,
)

CursorType: TypeAlias = (
    type[sqlaero.Cursor] | type[sqlaero.DictCursor]
    | type[sqlaero.SSCursor] | type[sqlaero.SSDictCursor]
)
CursorValue: TypeAlias = sqlaero.Cursor | sqlaero.DictCursor | sqlaero.SSCursor | sqlaero.SSDictCursor
KINDS: tuple[CursorType, ...] = (sqlaero.Cursor, sqlaero.DictCursor, sqlaero.SSCursor, sqlaero.SSDictCursor)


def test_public_callproc_surface_is_registered_on_all_four_cursor_classes() -> None:
    for kind in KINDS:
        assert callable(kind.callproc)
        assert hasattr(kind, 'call_output_params')


@requires_mysql
def test_fixture_direct_call_controls_and_actual_text_output_fields(routines: Routines,
                                                                  record_property: Callable[[str, object], None]) -> None:
    with live(routines.label) as connection, connection.cursor() as cur:
        cur.execute(f'CALL {routines.qualified("pure")}(4,8)')
        assert drain(cur) == [(('value',), ((12,), (13,)), 2),
                              (('second',), ((8,),), 1), (None, None, 0)]
        assert routines.typed is not None
        assert routines.typed[0] == Decimal('12.50')
        assert routines.typed[3:] == (b'\x00\xff', None)
        cur.execute(f'CALL {routines.qualified("echo")}(%s)', b'one value')
        assert drain(cur)[0][1] == ((b'one value',),)
        for sql, expected_code in (
            (f'CALL {routines.qualified("zero")}(NULL)', 1318),
            (f'CALL {routines.qualified("adjust")}(5,NULL,10)', 1414),
        ):
            with pytest.raises(SQLAeroError) as caught:
                cur.execute(sql)
            assert caught.value.code == expected_code and caught.value.is_server_error
        if routines.quoted_database is not None:
            cur.execute(f'CALL {quote(routines.quoted_database)}.{quote(routines.names["zero"])}()')
            assert drain(cur)[0][1] == ((42,),)
        record_property('actual_text_output_types', repr(tuple(type(value).__name__ for value in routines.typed)))
        record_property('quoted_database', routines.quoted_database or routines.database_error)
        record_property('server_variable_inspection', routines.variables_error or 'available')


@requires_mysql
@pytest.mark.parametrize('kind', KINDS)
def test_pure_in_results_tail_and_confirmed_empty_mapping(routines: Routines, kind: CursorType) -> None:
    with live(routines.label) as connection, connection.cursor(kind) as cur:
        assert cur.call_output_params is None
        result = cur.callproc(routines.names['pure'], (4, 8))
        assert result is None if streaming(kind) else result == 2
        assert drain(cur) == [(('value',), formatted(kind, 'value', 12, 13), 2),
                              (('second',), formatted(kind, 'second', 8), 1), (None, None, 0)]
        outputs = readonly_outputs(cur, {})
        cur.execute('SELECT 1 AS value')
        assert cur.call_output_params is None
        drain(cur)
        assert dict(outputs) == {}


@requires_mysql
@pytest.mark.parametrize('kind', KINDS)
def test_explicit_out_inout_positions_snapshot_and_no_hidden_sets(routines: Routines, kind: CursorType) -> None:
    with live(routines.label) as connection, connection.cursor(kind) as cur:
        args = [5, None, 10]
        result = cur.callproc(routines.names['adjust'], args, parameter_modes=['IN', 'OUT', 'INOUT'])
        assert result is None if streaming(kind) else result == 1
        assert args == [5, None, 10]
        if streaming(kind):
            for _ in range(2):
                assert cur.call_output_params is None
            with connection.cursor() as other, pytest.raises(InterfaceBusyError):
                other.execute('SELECT 9')
        assert drain(cur) == [(('value',), formatted(kind, 'value', 5), 1),
                              (('second',), formatted(kind, 'second', 11), 1), (None, None, 0)]
        first = readonly_outputs(cur, {1: 10, 2: 11})
        with pytest.raises(KeyError):
            first[0]
        cur.callproc(routines.names['adjust'], (7, None, 3), parameter_modes=('IN', 'OUT', 'INOUT'))
        drain(cur)
        second = readonly_outputs(cur, {1: 14, 2: 4})
        assert second is not first and dict(first) == {1: 10, 2: 11}


@requires_mysql
@pytest.mark.parametrize('kind', KINDS)
def test_none_is_input_without_inferred_direction_and_inout_accepts_null(routines: Routines, kind: CursorType) -> None:
    with live(routines.label) as connection, connection.cursor(kind) as cur:
        cur.callproc(routines.names['null'], None)
        assert drain(cur)[0][1] == formatted(kind, 'value', 1)
        readonly_outputs(cur, {})
        cur.callproc(routines.names['adjust'], (None, None, None), parameter_modes=('IN', 'OUT', 'INOUT'))
        drain(cur)
        readonly_outputs(cur, {1: None, 2: 1})
        with pytest.raises(SQLAeroError) as caught:
            cur.callproc(routines.names['adjust'], (5, None, 10))
        assert caught.value.is_server_error is True
        assert caught.value.code == 1414


@requires_mysql
@pytest.mark.parametrize('kind', KINDS)
def test_omitted_args_are_zero_positions_and_text_bytes_are_single_values(routines: Routines, kind: CursorType) -> None:
    with live(routines.label) as connection, connection.cursor(kind) as cur:
        cur.callproc(routines.names['zero'])
        assert drain(cur) == [(('value',), formatted(kind, 'value', 42), 1), (None, None, 0)]
        readonly_outputs(cur, {})
        for value in ('one value', b'bytes value'):
            cur.callproc(routines.names['echo'], value)
            expected = value.encode('ascii') if isinstance(value, str) else value
            assert drain(cur)[0][1] == formatted(kind, 'value', expected)
            readonly_outputs(cur, {})
        with pytest.raises(SQLAeroError) as caught:
            cur.callproc(routines.names['zero'], None)
        assert caught.value.is_server_error is True and caught.value.code == 1318


@requires_mysql
@pytest.mark.parametrize('kind', KINDS)
def test_direct_execute_call_does_not_create_managed_outputs(routines: Routines, kind: CursorType) -> None:
    with live(routines.label) as connection, connection.cursor(kind) as cur:
        cur.callproc(routines.names['zero'])
        drain(cur)
        saved = readonly_outputs(cur, {})
        cur.execute(f'CALL {routines.qualified("pure")}(4,8)')
        assert cur.call_output_params is None
        assert len(drain(cur)) == 3
        assert cur.call_output_params is None and dict(saved) == {}


@requires_mysql
@pytest.mark.parametrize('kind', KINDS)
@pytest.mark.parametrize('multi', [False, True])
def test_initialization_reuse_and_old_native_outputs_are_independent(routines: Routines, kind: CursorType, multi: bool) -> None:
    connection = live(routines.label, multi_statements=multi)
    first = connection.cursor(kind)
    second = connection.cursor(kind)
    try:
        first.callproc(routines.names['adjust'], (5, None, 10), parameter_modes=('IN', 'OUT', 'INOUT'))
        drain(first)
        second.callproc(routines.names['adjust'], (7, None, 3), parameter_modes=('IN', 'OUT', 'INOUT'))
        drain(second)
        connection.close()
        readonly_outputs(first, {1: 10, 2: 11})
        readonly_outputs(second, {1: 14, 2: 4})
    finally:
        first.close()
        second.close()
        connection.close()


@requires_mysql
@pytest.mark.parametrize('kind', KINDS)
def test_unassigned_out_is_null_instead_of_previous_slot_value(routines: Routines, kind: CursorType) -> None:
    with live(routines.label) as connection, connection.cursor(kind) as cur:
        for flag, expected in ((1, 99), (0, None), (1, 99)):
            cur.callproc(routines.names['sparse'], (flag, None), parameter_modes=('IN', 'OUT'))
            drain(cur)
            readonly_outputs(cur, {1: expected})


@requires_mysql
@pytest.mark.parametrize('kind', KINDS)
def test_actual_output_decode_policy_is_captured_before_later_option_changes(routines: Routines, kind: CursorType) -> None:
    assert routines.typed is not None, 'direct text-field fixture control must run first'
    with live(routines.label) as connection, connection.cursor(kind) as cur:
        cur.decode_json = True
        cur.use_decimal = True
        cur.callproc(routines.names['typed'], (None,) * 5, parameter_modes=('OUT',) * 5)
        cur.use_decimal = False
        cur.decode_json = False
        drain(cur)
        connection.close()
        outputs = cast(Mapping[int, object], readonly_outputs(cur, dict(enumerate(routines.typed))))
        assert tuple(type(outputs[index]) for index in range(5)) == tuple(type(value) for value in routines.typed)


@requires_mysql
@pytest.mark.parametrize('kind', KINDS)
def test_close_and_business_exception_preserve_confirmed_outputs(routines: Routines, kind: CursorType) -> None:
    with live(routines.label) as connection:
        cur = connection.cursor(kind)
        original = ValueError('dcpd business primary')
        with pytest.raises(ValueError) as caught:
            with cur:
                cur.callproc(routines.names['adjust'], (5, None, 10), parameter_modes=('IN', 'OUT', 'INOUT'))
                raise original
        assert caught.value is original and cur.closed
        assert connection.ping() is True
        connection.close()
        readonly_outputs(cur, {1: 10, 2: 11})


@requires_mysql
@pytest.mark.parametrize('kind', KINDS)
@pytest.mark.parametrize('rollback', [False, True])
def test_transaction_receipt_and_closed_output_are_separate_facts(routines: Routines, kind: CursorType, rollback: bool) -> None:
    with live(routines.label) as connection:
        cur: CursorValue | None = None
        value = next(IDS)
        original = ValueError('dcpd rollback primary')
        if rollback:
            with pytest.raises(ValueError) as caught:
                with connection.transaction(kind) as cur:
                    cur.callproc(routines.names['receipt'], (value, None), parameter_modes=('IN', 'OUT'))
                    assert cur.fetchone() == ({'value': value} if kind in (sqlaero.DictCursor, sqlaero.SSDictCursor) else (value,))
                    raise original
            assert caught.value is original
        else:
            with connection.transaction(kind) as cur:
                cur.callproc(routines.names['receipt'], (value, None), parameter_modes=('IN', 'OUT'))
        assert cur is not None and cur.closed
        readonly_outputs(cur, {1: value * 2})
        with connection.cursor() as check:
            check.execute(f'SELECT v FROM {quote(routines.database)}.{quote(routines.table)} WHERE v=%s', value)
            assert check.fetchall() == (() if rollback else ((value,),))


@requires_mysql
@pytest.mark.parametrize('kind', KINDS)
def test_failed_call_keeps_real_error_prefix_and_never_publishes_output(routines: Routines, kind: CursorType) -> None:
    with live(routines.label) as connection, connection.cursor(kind) as cur:
        if streaming(kind):
            cur.callproc(routines.names['failure'], (23, None), parameter_modes=('IN', 'OUT'))
            assert cur.fetchall() == formatted(kind, 'value', 23)
            with pytest.raises(SQLAeroError) as caught:
                cur.nextset()
        else:
            with pytest.raises(SQLAeroError) as caught:
                cur.callproc(routines.names['failure'], (23, None), parameter_modes=('IN', 'OUT'))
            assert cur.fetchall() == formatted(kind, 'value', 23)
        assert caught.value.code == 1644 and caught.value.is_server_error is True
        assert cur.call_output_params is None
        with pytest.raises(type(caught.value)) as boundary:
            cur.nextset()
        assert boundary.value.code == 1644


@requires_mysql
@pytest.mark.parametrize('kind', [sqlaero.SSCursor, sqlaero.SSDictCursor])
def test_business_primary_survives_later_call_error_on_exit(routines: Routines, kind: CursorType) -> None:
    connection = live(routines.label)
    cur = connection.cursor(kind)
    original = ValueError('business before CALL tail')
    try:
        with pytest.raises(ValueError) as caught:
            with cur:
                cur.callproc(routines.names['failure'], (23, None), parameter_modes=('IN', 'OUT'))
                raise original
        assert caught.value is original
        assert any('1644' in note or 'dcpd original CALL failure' in note for note in original.__notes__)
        assert cur.closed and cur.call_output_params is None
    finally:
        connection.close()


@requires_mysql
@pytest.mark.parametrize('kind', KINDS)
def test_raw_routine_name_and_explicit_database_are_quoted_separately(routines: Routines, kind: CursorType) -> None:
    class Name(str):
        def __str__(self) -> str:
            raise AssertionError('native string subclasses must not call __str__')

    with live(routines.label) as connection, connection.cursor(kind) as cur:
        before = scalar(connection, 'SELECT DATABASE()')
        cur.callproc(Name(routines.names['quoted']), database=Name(routines.database))
        assert drain(cur)[0][1] == formatted(kind, 'value', 73)
        assert scalar(connection, 'SELECT DATABASE()') == before


@requires_mysql
def test_database_identifier_with_backtick_when_fixture_privilege_allows(routines: Routines) -> None:
    assert routines.quoted_database is not None, routines.database_error
    with live(routines.label) as connection, connection.cursor() as cur:
        before = scalar(connection, 'SELECT DATABASE()')
        cur.callproc(routines.names['zero'], database=routines.quoted_database)
        assert drain(cur)[0][1] == ((42,),)
        assert scalar(connection, 'SELECT DATABASE()') == before


@requires_mysql
def test_strict_preparation_failure_preserves_old_mapping_and_results(routines: Routines) -> None:
    class NotName:
        def __str__(self) -> str:
            raise AssertionError('name validation must not stringify arbitrary objects')

    with live(routines.label) as connection, connection.cursor() as cur:
        cur.callproc(routines.names['adjust'], (5, None, 10), parameter_modes=('IN', 'OUT', 'INOUT'))
        old = readonly_outputs(cur, {1: 10, 2: 11})
        columns = cur.columns
        invalid: list[tuple[object, object, dict[str, object]]] = [
            (None, (), {}), (42, (), {}), (NotName(), (), {}),
            ('', (), {}), ('a\x00b', (), {}), (routines.names['zero'], (), {'database': ''}),
            (routines.names['zero'], (), {'database': 42}),
            (routines.names['zero'], (), {'database': NotName()}),
            (routines.names['zero'], (), {'database': 'a\x00b'}),
            (routines.names['adjust'], (5, None, 10), {'parameter_modes': ('IN',)}),
            (routines.names['adjust'], (5, 7, 10), {'parameter_modes': ('IN', 'OUT', 'INOUT')}),
            (routines.names['adjust'], (5, None, 10), {'parameter_modes': ('IN', 'BAD', 'INOUT')}),
            (routines.names['adjust'], (5, None, 10), {'parameter_modes': 'IN,OUT,INOUT'}),
            (routines.names['adjust'], (5, None, 10), {'parameter_modes': ('IN', 1, 'INOUT')}),
        ]
        for name, args, keywords in invalid:
            with pytest.raises((TypeError, ValueError, SQLAeroError)) as caught:
                cast(Any, cur).callproc(name, args, **keywords)
            assert getattr(caught.value, 'is_server_error', None) is not True
            assert cur.call_output_params is old and cur.columns is columns
        with pytest.raises(TypeError):
            cast(Any, cur).callproc(routines.names['zero'], many=True)
        with pytest.raises(TypeError):
            cast(Any, cur).callproc(routines.names['zero'], itemize=True)
        assert cur.fetchone() == (5,)


@pytest.mark.optional_provider
@requires_mysql
def test_multirow_table_is_rejected_before_call(routines: Routines) -> None:
    np = pytest.importorskip('numpy')
    with live(routines.label) as connection, connection.cursor() as cur:
        cur.execute('SELECT 91 AS untouched')
        columns = cur.columns
        commands = target_command_counts(connection)
        with pytest.raises(ValueError, match='callproc accepts one parameter row; a multirow source'):
            cur.callproc(routines.names['null'], np.array([[1], [2]], dtype=np.int64))
        assert target_command_counts(connection) == commands
        assert cur.columns is columns and cur.fetchone() == (91,)


def out_placeholder_arguments(source: str, receipt: int) -> object:
    """Build independent source-level NULL cases; none is a literal None slot."""
    if source.startswith('decimal-'):
        return (receipt, Decimal(source.removeprefix('decimal-')))
    if source == 'float-nan':
        return (receipt, float('nan'))
    if source == 'integer':
        return (receipt, 7)
    if source == 'json-null':
        return (receipt, sqlaero.JSON(None))
    if source == 'json-invalid-payload':
        # The source-level OUT rejection must precede JSON serialization.
        return (receipt, sqlaero.JSON(object()))
    if source in ('enum-null', 'enum-invalid-payload'):
        from enum import Enum
        value = None if source == 'enum-null' else object()
        return (receipt, Enum('OutSlot', {'VALUE': value}).VALUE)
    if source.startswith('numpy-'):
        np = pytest.importorskip('numpy')
        if source in ('numpy-masked-null', 'numpy-masked-hidden-none', 'numpy-masked-record-null'):
            payload = None if source == 'numpy-masked-hidden-none' else float('nan')
            if source == 'numpy-masked-record-null':
                return np.ma.array(np.array((receipt, payload), dtype=[('receipt', 'i8'), ('out', object)]),
                                   mask=(False, True))
            return np.ma.array([receipt, payload], dtype=object, mask=[False, True])
        if source == 'numpy-NaT':
            return (receipt, np.datetime64('NaT', 'ns'))
        if source == 'numpy-timedelta-NaT':
            return (receipt, np.timedelta64('NaT', 'ns'))
        if source == 'numpy-object-NaT':
            return np.array([receipt, np.datetime64('NaT', 'ns')], dtype=object)
        return np.array((receipt, 'NaT'), dtype=[('receipt', 'i8'), ('out', 'M8[ns]')])[()]
    if source.startswith('pandas-'):
        pd = pytest.importorskip('pandas')
        if source == 'pandas-NA':
            return (receipt, pd.NA)
        if source == 'pandas-NaT':
            return (receipt, pd.NaT)
        return pd.DataFrame({'receipt': [receipt], 'out': pd.array([None], dtype='Float64')})
    if source in ('arrow-null', 'arrow-list-containing-null',
                  'arrow-struct-containing-null', 'arrow-dictionary-list'):
        pa = pytest.importorskip('pyarrow')
        if source == 'arrow-null':
            out = pa.array([None], type=pa.int64())
        elif source == 'arrow-struct-containing-null':
            out = pa.array([{'value': None}], type=pa.struct([('value', pa.int64())]))
        else:
            out = pa.array([[None]], type=pa.list_(pa.int64()))
            if source == 'arrow-dictionary-list':
                out = pa.DictionaryArray.from_arrays(pa.array([0], type=pa.int8()), out)
        return pa.table({'receipt': [receipt], 'out': out})
    if source == 'polars-null':
        pl = pytest.importorskip('polars')
        return pl.DataFrame({'receipt': [receipt], 'out': pl.Series([None], dtype=pl.Int64)})
    raise AssertionError(f'Unknown test source: {source}')


@requires_mysql
@pytest.mark.parametrize('kind', KINDS)
@pytest.mark.parametrize('prepared', [False, True])
@pytest.mark.parametrize('source', [
    'decimal-NaN', 'decimal-Infinity', 'decimal--Infinity', 'decimal-sNaN',
    'float-nan', 'integer', 'json-null', 'json-invalid-payload',
    'enum-null', 'enum-invalid-payload',
    pytest.param('numpy-NaT', marks=pytest.mark.optional_provider),
    pytest.param('numpy-timedelta-NaT', marks=pytest.mark.optional_provider),
    pytest.param('numpy-object-NaT', marks=pytest.mark.optional_provider),
    pytest.param('numpy-record-NaT', marks=pytest.mark.optional_provider),
    pytest.param('numpy-masked-null', marks=pytest.mark.optional_provider),
    pytest.param('numpy-masked-hidden-none', marks=pytest.mark.optional_provider),
    pytest.param('numpy-masked-record-null', marks=pytest.mark.optional_provider),
    pytest.param('pandas-NA', marks=pytest.mark.optional_provider),
    pytest.param('pandas-NaT', marks=pytest.mark.optional_provider),
    pytest.param('pandas-nullable', marks=pytest.mark.optional_provider),
    pytest.param('arrow-null', marks=pytest.mark.optional_provider),
    pytest.param('arrow-list-containing-null', marks=pytest.mark.optional_provider),
    pytest.param('arrow-struct-containing-null', marks=pytest.mark.optional_provider),
    pytest.param('arrow-dictionary-list', marks=pytest.mark.optional_provider),
    pytest.param('polars-null', marks=pytest.mark.optional_provider),
])
def test_out_requires_literal_none_before_target_send(
    routines: Routines, kind: CursorType, prepared: bool, source: str,
) -> None:
    receipt = next(IDS)
    args = out_placeholder_arguments(source, receipt)
    with live(routines.label) as connection, connection.cursor(kind, prepared=prepared) as cur:
        cur.callproc(routines.names['zero'])
        drain(cur)
        saved_output = readonly_outputs(cur, {})
        columns = cur.columns
        commands = target_command_counts(connection)
        variables = session_variables(connection)
        with pytest.raises(ValueError, match=r'args\[1\].*must be None'):
            cast(Any, cur).callproc(routines.names['receipt'], args,
                                   parameter_modes=('IN', 'OUT'))
        assert target_command_counts(connection) == commands
        assert session_variables(connection) == variables
        assert scalar(connection, f'SELECT COUNT(*) FROM {quote(routines.table)} '
                      f'WHERE v={receipt}') == 0
        assert cur.columns is columns and cur.call_output_params is saved_output
        assert cur.nextset() is None
        assert connection.ping()


@requires_mysql
@pytest.mark.parametrize('kind', KINDS)
@pytest.mark.parametrize('prepared', [False, True])
@pytest.mark.parametrize('source', [
    'tuple', 'list',
    pytest.param('numpy-object', marks=pytest.mark.optional_provider),
    pytest.param('numpy-record', marks=pytest.mark.optional_provider),
    pytest.param('numpy-masked-object', marks=pytest.mark.optional_provider),
    pytest.param('numpy-masked-record', marks=pytest.mark.optional_provider),
    pytest.param('pandas-object', marks=pytest.mark.optional_provider),
    pytest.param('polars-object', marks=pytest.mark.optional_provider),
])
def test_literal_none_out_survives_shared_source_preparation(
    routines: Routines, kind: CursorType, prepared: bool, source: str,
) -> None:
    receipt = next(IDS)
    args: EscapeInput = (receipt, None)
    if source == 'list':
        args = [receipt, None]
    elif source.startswith('numpy-'):
        np = pytest.importorskip('numpy')
        args = (np.ma.array(np.array((receipt, None), dtype=[('receipt', 'i8'), ('out', object)]), mask=False) if source == 'numpy-masked-record'
                else np.ma.array([receipt, None], dtype=object, mask=[False, False]) if source == 'numpy-masked-object'
                else np.array([receipt, None], dtype=object) if source == 'numpy-object'
                else np.array((receipt, None), dtype=[('receipt', 'i8'), ('out', object)])[()])
    elif source == 'pandas-object':
        pd = pytest.importorskip('pandas')
        args = pd.DataFrame({'receipt': [receipt], 'out': pd.Series([None], dtype=object)})
    elif source == 'polars-object':
        pl = pytest.importorskip('polars')
        args = pl.DataFrame({'receipt': [receipt], 'out': pl.Series([None], dtype=pl.Object)})
    with live(routines.label) as connection, connection.cursor(kind, prepared=prepared) as cur:
        cur.callproc(routines.names['receipt'], args, parameter_modes=('IN', 'OUT'))
        drain(cur)
        readonly_outputs(cur, {1: receipt * 2})
        assert scalar(connection, f'SELECT COUNT(*) FROM {quote(routines.table)} '
                      f'WHERE v={receipt}') == 1


@requires_mysql
def test_output_mapping_allocation_failure_is_atomic_and_retryable(routines: Routines) -> None:
    from importlib import import_module
    capi = cast(Any, import_module('_testcapi'))
    assert routines.typed is not None
    expected = dict(enumerate(routines.typed))
    failures = 0
    for offset in range(24):
        with live(routines.label) as connection, connection.cursor() as cur:
            cur.use_decimal = True
            cur.decode_json = True
            cur.callproc(routines.names['typed'], (None,) * 5, parameter_modes=('OUT',) * 5)
            connection.close()
            operation = partial(getattr, cur, 'call_output_params')
            bounded = getattr(capi, 'call_with_nomemory', None)
            try:
                if bounded is not None:
                    result = bounded(offset, offset + 1, operation)
                else:
                    capi.set_nomemory(offset, offset + 1)
                    try:
                        result = operation()
                    finally:
                        capi.remove_mem_hooks()
            except MemoryError:
                failures += 1
                result = operation()
            assert dict(result) == expected
            assert operation() is result
    assert failures > 0


@requires_mysql
@pytest.mark.parametrize('multi', [False, True])
def test_server_slot_values_are_cleared_and_names_reused_without_touching_user_vars(routines: Routines, multi: bool) -> None:
    assert routines.variables_error is None, routines.variables_error
    with live(routines.label, multi_statements=multi) as connection, connection.cursor() as cur:
        cur.execute('SET @dcpd_user_sentinel=123')
        before = session_variables(connection)
        cur.callproc(routines.names['adjust'], (5, None, 10), parameter_modes=('IN', 'OUT', 'INOUT'))
        drain(cur)
        after = session_variables(connection)
        new_names = set(after) - set(before)
        assert new_names, 'the text OUT path must have observable output slots'
        assert all(after[name] is None for name in new_names)
        assert scalar(connection, 'SELECT @dcpd_user_sentinel') == 123
        saved = readonly_outputs(cur, {1: 10, 2: 11})
        cur.callproc(routines.names['adjust'], (7, None, 3), parameter_modes=('IN', 'OUT', 'INOUT'))
        drain(cur)
        repeated = session_variables(connection)
        assert set(repeated) == set(after), 'repeated calls reuse this session slot names'
        assert all(repeated[name] is None for name in new_names)
        assert dict(saved) == {1: 10, 2: 11}


@pytest.mark.parametrize('invalid_output', [False, True])
def test_combined_stream_cleanup_after_confirmed_call_tail(invalid_output: bool) -> None:

    with (
        zero_row_call_peer('bad_width' if invalid_output else 'ok') as connection,
        connection.cursor(streaming=True) as cur,
    ):
        cur.callproc('managed', (5, None), parameter_modes=('IN', 'OUT'))
        business = cur.columns
        assert business.names == ('business',)
        assert cur.fetchall() == () and cur.call_output_params is None
        assert cur.nextset() and cur.description is None
        assert cur.call_output_params is None
        if invalid_output:
            with pytest.raises(SQLAeroError, match='matching the declared original') as caught:
                cur.nextset()
            notes = '\n'.join(caught.value.__notes__)
            assert 'CALL completion confirmed=true' in notes
            assert 'private cleanup confirmed=true' in notes
            assert cur.call_output_params is None
            saved = None
        else:
            assert cur.nextset() is None
            saved = readonly_outputs(cur, {1: None})
        assert connection.ping()
        cur.callproc('pure')
        assert cur.nextset() is None
        empty = readonly_outputs(cur, {})
        cur.close()
        assert cur.call_output_params is empty and dict(empty) == {}
        assert business[0].name is business.names[0]
        if saved is not None:
            assert dict(saved) == {1: None}


def test_zero_row_business_end_does_not_confirm_a_failed_call() -> None:

    with zero_row_call_peer('call_error') as connection, connection.cursor(streaming=True) as cur:
        cur.callproc('managed', (5, None), parameter_modes=('IN', 'OUT'))
        assert cur.columns.names == ('business',) and cur.fetchall() == ()
        with pytest.raises(SQLAeroError) as caught:
            cur.nextset()
        assert caught.value.code == 1644 and caught.value.is_server_error
        notes = '\n'.join(caught.value.__notes__)
        assert 'CALL completion confirmed=false' in notes
        assert 'private cleanup confirmed=true' in notes
        assert cur.call_output_params is None
        assert connection.ping()


@contextmanager
def zero_row_call_peer(outcome: Literal['ok', 'bad_width', 'call_error']) -> Generator[Connection]:
    """Serve a zero-row business result, a CALL tail and private output metadata."""
    import socket
    from tests._support.wire import column
    from tests._support.loopback import connection as _connection
    from tests._support.wire import ok as _ok, request as _request, rows as _rows, send as _send

    def script(peer: socket.socket) -> None:
        command = _request(peer)
        assert command.startswith(b'\x03SET @') and command.count(b'CALL ') == 1
        assert b'SELECT @' in command and command.count(b'SET @') == 2
        more = 2 | 8  # AUTOCOMMIT and MORE_RESULTS_EXISTS
        business = _rows([column('business')], [], status=more)
        if outcome == 'call_error':
            _send(peer, [_ok(more), *business, b'\xff\x6c\x06#45000CALL failed'])
            cleanup = _request(peer)
            assert cleanup.startswith(b'\x03SET @') and cleanup.endswith(b'=NULL')
            _send(peer, [_ok()])
        else:
            if outcome == 'bad_width':
                output = _rows([column('a'), column('b')], [(None, b'7')], status=more)
            else:
                output = _rows([column('a')], [(None,)], status=more)
            _send(peer, [_ok(more), *business, _ok(more), *output, _ok()])
        assert _request(peer) == b'\x0e'
        _send(peer, [_ok()])
        if outcome != 'call_error':
            assert _request(peer) == b'\x03CALL `pure`()'
            _send(peer, [_ok()])
        assert _request(peer) == b'\x01'

    with _connection(script) as connection:
        yield connection
