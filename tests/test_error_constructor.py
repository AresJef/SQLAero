"""Check the native exception constructor without claiming full diagnostics."""

# pyright: reportPrivateUsage=false


from dataclasses import dataclass
from enum import IntEnum
from itertools import permutations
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


@dataclass(frozen=True)
class Keyword(str):
    name: str
    origin: str

    def __new__(cls, name: str, origin: str) -> "Keyword":
        return str.__new__(cls, name)


@pytest.mark.parametrize(("name", "first", "second"), [
    ("message", "initial", "override"), ("code", 7, 8), ("is_server_error", False, True),
])
def test_duplicate_keyword_names_ignore_origin(name: str, first: object, second: object) -> None:
    def duplicate(left: object, right: object) -> TypeError:
        arguments: dict[str, Any] = {Keyword(name, "config"): left, Keyword(name, "override"): right}
        assert len(arguments) == 2 and list(map(str, arguments)) == [name, name]
        with pytest.raises(TypeError, match=name) as caught:
            SQLAeroError(**arguments)
        return caught.value

    # Two valid values isolate the duplicate diagnostic from value validation.
    expected = duplicate(first, second)
    for left, right in ((object(), second), (None, second), (None, object())):
        assert duplicate(left, right).args == expected.args


def test_positional_message_conflicts_with_keyword_message() -> None:
    arguments: dict[str, Any] = {Keyword("message", "override"): "second"}
    with pytest.raises(TypeError, match="message"):
        SQLAeroError("first", **arguments)


@pytest.mark.parametrize("fields", [
    ("message", "code"), ("message", "is_server_error"),
    ("code", "is_server_error"), ("message", "code", "is_server_error"),
])
def test_error_arguments_follow_declaration_order(fields: tuple[str, ...]) -> None:
    for order in permutations(fields):
        arguments: dict[str, Any] = dict.fromkeys(order, object())
        with pytest.raises(TypeError, match=fields[0]):
            SQLAeroError(**arguments)
    positional: Any = object() if "message" in fields else "valid"
    for order in permutations(field for field in fields if field != "message"):
        arguments = dict.fromkeys(order, object())
        with pytest.raises(TypeError, match=fields[0]):
            SQLAeroError(positional, **arguments)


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
    from tests._support.native import decode as _warnings_from_packets

    with pytest.raises(ValueError, match='fixture has no complete response'):
        _rows_from_packets([])
    with pytest.raises(ValueError, match='fixture has no complete diagnostic row response'):
        _warnings_from_packets([])
    ok = b'\x00\x00\x00\x02\x00\x00\x00'
    for probe in (_rows_from_packets, _warnings_from_packets):
        with pytest.raises(ValueError, match='fixture contains a second response'):
            probe([ok, ok])


@pytest.mark.parametrize("code", [
    0, -1, 127, 128, -128, -129, 2**127, -(2**127),
    pytest.param(2**100_000 + 3, id="wide-positive"),
    pytest.param(-(2**100_000) + 5, id="wide-negative"),
])
def test_signed_code_pickle_uses_base_integer_storage(code: int) -> None:
    import pickle

    class Code(int):
        def bit_length(self) -> int:
            raise AssertionError("unexpected bit_length")

        def __len__(self) -> int:
            raise AssertionError("unexpected length")

        def __lt__(self, other: int) -> bool:
            raise AssertionError("unexpected comparison")

        def __le__(self, other: int) -> bool:
            raise AssertionError("unexpected comparison")

    error = SQLAeroError("original", code=Code(code))
    for protocol in range(6):
        restored = pickle.loads(pickle.dumps(error, protocol=protocol))
        assert type(restored) is SQLAeroError
        assert type(restored.code) is int and restored.code == code
        assert restored.error_info.code == code
        assert restored.message == "original"


def test_keyword_names_use_stored_text_and_bounded_diagnostics() -> None:
    class Key(str):
        def __repr__(self) -> str:
            raise AssertionError("repr hook")

        def __str__(self) -> str:
            raise AssertionError("str hook")

    options: dict[str, Any] = {Key("message"): "stored", Key("code"): 17}
    error = SQLAeroError(**options)
    assert error.message == "stored" and error.code == 17
    options = {Key("bad\n" + "x" * 1000 + "hidden"): 1}
    with pytest.raises(TypeError) as caught:
        SQLAeroError(**options)
    text = str(caught.value)
    assert "bad" in text and "\n" not in text and "hidden" not in text and len(text) < 200
