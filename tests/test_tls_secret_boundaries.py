"""Secret PEM/password text errors must not retain their malformed input."""

from os import PathLike
from typing import Any, Literal, cast

import pytest
from sqlaero import SSL, connect


SecretParameter = Literal['key_data', 'key_password']
_MARKER = 'SYNTHETIC_TLS_SECRET_MARKER'


class _BaseContents(str):
    def __str__(self) -> str:
        raise AssertionError('secret strings must use their base contents')

    def encode(self, encoding: str = 'utf-8', errors: str = 'strict') -> bytes:
        raise AssertionError('secret strings must not invoke encode overrides')


def _construct(name: SecretParameter, value: object) -> SSL:
    # These tests deliberately exercise malformed/illegal boundary inputs.
    if name == 'key_data':
        return SSL(cert_data=b'placeholder certificate', key_data=cast(Any, value))
    return SSL(key_password=cast(Any, value))


def _assert_no_secret(error: BaseException) -> None:
    for display in (str(error), repr(error), repr(error.args),
                    repr(getattr(error, '__notes__', ())),
                    repr(error.__cause__), repr(error.__context__)):
        assert _MARKER not in display
    assert error.__cause__ is None
    assert error.__context__ is None


@pytest.mark.parametrize('name', ['key_data', 'key_password'])
@pytest.mark.parametrize('subclass', [False, True])
def test_malformed_secret_text_reports_parameter_without_retaining_input(
    name: SecretParameter, subclass: bool,
) -> None:
    raw = _MARKER + '\ud800'
    value = _BaseContents(raw) if subclass else raw
    with pytest.raises(ValueError) as caught:
        _construct(name, value)
    assert type(caught.value) is ValueError
    assert name in str(caught.value)
    assert 'UTF-8' in str(caught.value)
    _assert_no_secret(caught.value)


@pytest.mark.parametrize('name', ['key_data', 'key_password'])
@pytest.mark.parametrize('subclass', [False, True])
def test_valid_secret_text_keeps_base_content_and_later_validation(
    name: SecretParameter, subclass: bool,
) -> None:
    value = _BaseContents(_MARKER) if subclass else _MARKER
    with pytest.raises(ValueError) as caught:
        _construct(name, value)
    assert type(caught.value) is ValueError
    # No real key is needed: certificate parsing / missing-key validation is
    # later than the text boundary being protected by this regression.
    expected = 'cert_data' if name == 'key_data' else 'key_password requires'
    assert expected in str(caught.value)
    assert 'UTF-8' not in str(caught.value)
    _assert_no_secret(caught.value)


@pytest.mark.parametrize('value', [1, False, bytearray(b'key'), memoryview(b'key'), object()])
def test_private_key_data_keeps_its_strict_type_boundary(value: object) -> None:
    with pytest.raises(TypeError, match='key_data') as caught:
        _construct('key_data', value)
    _assert_no_secret(caught.value)


@pytest.mark.parametrize('value', [1, False, b'password', bytearray(b'password'),
                                 memoryview(b'password'), object()])
def test_key_password_keeps_its_strict_string_boundary(value: object) -> None:
    with pytest.raises(TypeError, match='key_password') as caught:
        _construct('key_password', value)
    _assert_no_secret(caught.value)


@pytest.mark.parametrize('value', ['', b''])
def test_private_key_data_keeps_empty_material_rejection(value: str | bytes) -> None:
    with pytest.raises(ValueError, match='key_data.*nonempty'):
        _construct('key_data', value)


@pytest.mark.parametrize('value', ['', '\0'])
def test_key_password_keeps_empty_and_nul_rejection(value: str) -> None:
    with pytest.raises(ValueError, match='key_password.*nonempty.*NUL'):
        _construct('key_password', value)


def test_absent_secret_material_remains_optional() -> None:
    policy = SSL(key_data=None, key_password=None)
    assert policy.min_tls_version == 'TLSv1.2'
    assert policy.max_tls_version is None


@pytest.mark.parametrize('subclass', [False, True])
def test_connection_password_encoding_error_does_not_retain_input(subclass: bool) -> None:
    raw = _MARKER + '\ud800'
    value = _BaseContents(raw) if subclass else raw
    # The malformed secret must fail locally before DNS, sockets or auth.
    with pytest.raises(ValueError) as caught:
        connect(user='synthetic', password=value)
    assert type(caught.value) is ValueError
    assert 'password' in str(caught.value) and 'UTF-8' in str(caught.value)
    _assert_no_secret(caught.value)


@pytest.mark.parametrize('name', ['ca_data', 'cert_data'])
def test_public_material_encoding_errors_do_not_retain_input(name: str) -> None:
    value = _MARKER + '\ud800'
    with pytest.raises(ValueError) as caught:
        if name == 'ca_data':
            SSL(ca_data=value)
        else:
            SSL(cert_data=value, key_data=b'placeholder key')
    assert type(caught.value) is ValueError
    assert name in str(caught.value) and 'UTF-8' in str(caught.value)
    _assert_no_secret(caught.value)


class _FailurePath(PathLike[str]):
    def __init__(self, error: BaseException) -> None:
        self.error = error
        self.calls = 0

    def __fspath__(self) -> str:
        self.calls += 1
        raise self.error


@pytest.mark.parametrize('error', [MemoryError('synthetic allocation failure'),
                                   KeyboardInterrupt('synthetic interruption'),
                                   UnicodeEncodeError('utf-8', 'PUBLIC\ud800', 6, 7, 'synthetic')])
def test_path_protocol_exceptions_keep_their_original_identity(error: BaseException) -> None:
    path = _FailurePath(error)
    with pytest.raises(type(error)) as caught:
        SSL(ca_file=path)
    assert caught.value is error and path.calls == 1


def test_invalid_combination_never_calls_path_protocol() -> None:
    path = _FailurePath(AssertionError("unexpected callback"))
    with pytest.raises(ValueError, match="key_password"):
        SSL(ca_file=path, key_password=_MARKER)
    assert path.calls == 0


def test_public_key_encoding_error_does_not_retain_input() -> None:
    with pytest.raises(ValueError, match="server_public_key") as caught:
        connect(user="synthetic", server_public_key=_MARKER + "\ud800")
    assert type(caught.value) is ValueError
    _assert_no_secret(caught.value)


def test_path_capability_does_not_consult_instance_or_metaclass_hooks() -> None:
    from enum import StrEnum

    class Meta(type):
        def __getattribute__(self, name: str) -> Any:
            raise AssertionError(name)

    class Missing(metaclass=Meta):
        def __getattr__(self, name: str) -> Any:
            raise AssertionError(name)

    class FileName(StrEnum):
        EMPTY = ''

        def __fspath__(self) -> str:
            raise AssertionError("string paths must use their base contents")

    for invalid in (Missing(), b'file', bytearray(b'file')):
        with pytest.raises(TypeError, match='ca_file'):
            SSL(ca_file=cast(Any, invalid))
    with pytest.raises(ValueError, match='ca_file'):
        SSL(ca_file=FileName.EMPTY)


def test_inherited_path_protocol_preserves_original_os_error() -> None:
    class Inherited(_FailurePath):
        pass

    original = OSError(13, 'synthetic permission failure')
    path = Inherited(original)
    with pytest.raises(OSError) as caught:
        connect(user='synthetic', server_public_key=path)
    assert path.calls == 1 and caught.value is original and caught.value.errno == 13


@pytest.mark.parametrize(("first", "invalid", "expected", "name"), [
    ("cert_file", {"key_file": b"bad"}, TypeError, "key_file"),
    ("cert_file", {"key_file": ""}, ValueError, "key_file"),
    ("ca_dir", {"cert_data": b"present", "key_file": "bad\0path"}, ValueError, "key_file"),
    ("ca_file", {"cert_file": object(), "key_data": b"present"}, TypeError, "cert_file"),
])
def test_ssl_preflights_all_paths(first: str, invalid: dict[str, Any],
                                  expected: type[Exception], name: str) -> None:
    source = _FailurePath(PermissionError(13, "unexpected path callback"))
    settings: dict[str, Any] = {first: source, **invalid}
    with pytest.raises(expected, match=name):
        SSL(**settings)
    assert source.calls == 0


@pytest.mark.parametrize("later", [
    {"ca_mode": "APPEND"}, {"min_tls_version": "TLSv1.3", "max_tls_version": "TLSv1.2"},
    {"ca_data": b"present"},
])
def test_ssl_single_fields_precede_combinations(later: dict[str, Any]) -> None:
    settings: dict[str, Any] = {"ca_file": b"invalid", **later}
    with pytest.raises(TypeError, match="ca_file"):
        SSL(**settings)
