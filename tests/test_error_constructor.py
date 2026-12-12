"""Check the native exception constructor without claiming full diagnostics."""

# pyright: reportPrivateUsage=false

from collections.abc import Callable
from enum import IntEnum
import socket
from typing import Any

import pytest

from sqlaero._sqlaero import SQLAeroError


class SampleCode(IntEnum):
    """An independent enum accepted by manual exception construction."""
    DUPLICATE = 1062


def test_native_error_message_arguments_and_metadata() -> None:
    assert SQLAeroError().args == ()
    assert SQLAeroError('').args == ('',)
    assert SQLAeroError(message='message').args == ('message',)
    error = SQLAeroError('message', code=SampleCode.DUPLICATE, is_server_error=False)
    assert error.code == 1062 and type(error.code) is int
    assert error.is_server_error is False
    assert str(error) == 'Client Error [1062]: message'
    assert SQLAeroError(code=10 ** 100).code == 10 ** 100
    assert str(SQLAeroError()) == ''


def test_native_error_constructor_values_are_read_only() -> None:
    error = SQLAeroError('original', code=1062, is_server_error=True)
    for name in ['args', 'message', 'code', 'is_server_error']:
        with pytest.raises(AttributeError):
            setattr(error, name, None)
        with pytest.raises(AttributeError):
            delattr(error, name)
    assert error.args == ('original',)
    assert str(error) == 'Server Error [1062]: original'


@pytest.mark.parametrize('arguments', [
    {'message': None}, {'message': 1}, {'code': True}, {'code': '1062'},
    {'is_server_error': 1}, {'is_server_error': 'true'}, {'unknown': 1},
])
def test_native_error_rejects_wrong_types_and_unknown_keywords(arguments: dict[str, Any]) -> None:
    with pytest.raises(TypeError):
        SQLAeroError(**arguments)


def test_native_error_preserves_python_identity_and_chaining() -> None:
    error = SQLAeroError('failure')
    cause = ValueError('root')
    error.add_note('existing note')
    try:
        raise error from cause
    except SQLAeroError as received:
        assert received is error
        assert received.__cause__ is cause
        assert received.__notes__ == ['existing note']


def test_all_declared_exception_classes_share_the_constructor_and_exact_tree() -> None:
    from sqlaero import errors
    parents: dict[type[SQLAeroError], type[BaseException]] = {
        errors.SQLAeroError: Exception,
        errors.InterfaceError: errors.SQLAeroError,
        errors.InterfaceBusyError: errors.InterfaceError,
        errors.DatabaseError: errors.SQLAeroError,
        errors.DataError: errors.DatabaseError,
        errors.OperationalError: errors.DatabaseError,
        errors.OperationalTimeoutError: errors.OperationalError,
        errors.IntegrityError: errors.DatabaseError,
        errors.InternalError: errors.DatabaseError,
        errors.ProgrammingError: errors.DatabaseError,
        errors.NotSupportedError: errors.DatabaseError,
    }
    for cls, parent in parents.items():
        assert cls.__bases__ == (parent,)
        error = cls('specific message', code=700000, is_server_error=False)
        assert error.args == ('specific message',) and error.code == 700000
        assert error.is_server_error is False and error.message == 'specific message'
        assert str(error) == 'Client Error [700000]: specific message'
        assert error.error_info.exception_type is cls
        with pytest.raises(AttributeError):
            error.code = 1  # type: ignore[misc]
    assert not issubclass(errors.OperationalTimeoutError, TimeoutError)
    assert issubclass(errors.SQLAeroWarning, Warning) and not issubclass(errors.SQLAeroWarning, errors.SQLAeroError)
    assert errors.SQLAeroWarning('heads up').args == ('heads up',)


@pytest.mark.parametrize('code', [
    2**64 - 1,
    2**127,
    2**128 - 1,
    2**128,
    -(2**128) - 1,
    2**4096,
    -(2**4096) + 1,
])
def test_wide_signed_error_code_round_trips_through_constructor_and_snapshot(code: int) -> None:
    from sqlaero.retry import RetryRule

    error = SQLAeroError('wide code', code=code)
    assert type(error.code) is int and error.code == code
    assert error.error_info.code == code
    assert str(error) == f'Error [{code}]: wide code'
    assert RetryRule(error_codes=code).error_codes == (code,)


@pytest.mark.parametrize('matches', [False, True])
def test_retry_rule_matches_wide_integer_by_signed_value(matches: bool) -> None:
    from sqlaero.retry import Retry, RetryRule

    wide = 2**4096
    original = SQLAeroError(code=-wide)
    rule = RetryRule(error_codes=-wide if matches else wide)
    calls = 0
    with pytest.raises(SQLAeroError) as raised:
        for attempt in Retry(rule, max_attempts=2, wait_interval=0):
            with attempt:
                calls += 1
                raise original
    assert raised.value is original
    assert calls == (2 if matches else 1)


@pytest.mark.parametrize(
    ('port', 'message'),
    [(1 << 1_000_000, 'port must be an integer in 1..=65535'),
     (-(1 << 1_000_000), 'port must be greater than zero')],
    ids=['overflow', 'negative'],
)
def test_port_rejects_unbounded_integers_before_opening_a_socket(port: int, message: str) -> None:
    from sqlaero import connect

    with pytest.raises(ValueError) as caught:
        connect(user='fixture', port=port)
    assert str(caught.value) == message


@pytest.mark.parametrize(('port', 'kind', 'message'), [
    (False, TypeError, 'port must be a positive int; bool is not accepted'),
    (0, ValueError, 'port must be greater than zero'),
    (65536, ValueError, 'port must be an integer in 1..=65535'),
])
def test_port_validation_preserves_precise_errors(port: int, kind: type[Exception], message: str) -> None:
    from sqlaero import connect

    with pytest.raises(kind) as caught:
        connect(user='fixture', port=port)
    assert type(caught.value) is kind
    assert str(caught.value) == message


def test_packet_probe_completion_errors_remain_distinct() -> None:
    from sqlaero._sqlaero import _rows_from_packets
    from test_feature_expansion_a_warnings import decode as _warnings_from_packets

    with pytest.raises(ValueError, match='fixture has no complete response'):
        _rows_from_packets([])
    with pytest.raises(ValueError, match='fixture has no complete diagnostic row response'):
        _warnings_from_packets([])
    ok = b'\x00\x00\x00\x02\x00\x00\x00'
    for probe in (_rows_from_packets, _warnings_from_packets):
        with pytest.raises(ValueError, match='fixture contains a second response'):
            probe([ok, ok])


def replay_after_first_result(original: Exception) -> Exception:
    return replay_twice(original)[0]


def replay_twice(
    original: Exception, before_replay: Callable[[], None] | None = None,
) -> tuple[Exception, Exception]:
    """Exercise the installed cursor with a scripted first response and a failing second input."""
    from sqlaero import CustomEscape
    from test_buffered_reader import column
    from test_streaming_state_machine import _connection, _request, _rows, _send

    def script(peer: socket.socket) -> None:
        assert _request(peer) == b'\x03SELECT 7'
        _send(peer, _rows([column('value')], [(b'7',)]))
        assert _request(peer) == b'\x01'

    calls = 0

    def fail(_value: int) -> str:
        nonlocal calls
        calls += 1
        raise original

    with _connection(script) as client, client.cursor() as cur:
        with pytest.raises(type(original)) as immediate:
            cur.executemany('SELECT %s', [(7,), (CustomEscape(8, fail),)])
        assert immediate.value is original
        assert cur.fetchall() == ((7,),)
        if before_replay is not None:
            before_replay()
        with pytest.raises(Exception) as first:
            cur.nextset()
        with pytest.raises(Exception) as second:
            cur.nextset()
        assert calls == 1
        assert first.value is not second.value
        return first.value, second.value
    raise AssertionError('the scripted cursor suppressed its failure')
