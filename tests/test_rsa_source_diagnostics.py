"""RSA preparation failures retain their actual source before endpoint opening."""
from __future__ import annotations

import errno
import os
from pathlib import Path
import subprocess
import sys
from tempfile import TemporaryDirectory
from typing import Literal

import pytest
from sqlaero import SSL, connect

# Reuse the existing exact Windows DACL/POSIX mode restoration boundary.
from tests._support.permissions import deny_ca_read as _deny_ca_read


_MALFORMED = b'OWNED_MALFORMED_RSA_PEM_SENTINEL'


def _diagnostic(error: BaseException) -> str:
    return '\n'.join([str(error), *getattr(error, '__notes__', ())])


def _native_io(error: OSError, expected_errno: int | None) -> None:
    if os.name == "nt" and expected_errno is not None:
        assert error.winerror == expected_errno
    else:
        assert error.errno == expected_errno


def _source(error: OSError, member: Path) -> None:
    diagnostic = _diagnostic(error)
    assert 'server_public_key' in diagnostic, diagnostic
    # Native path display may escape Windows separators; require the complete
    # actual path, not merely the basename or an unrelated endpoint path.
    path = str(member)
    assert path in diagnostic or repr(path)[1:-1] in diagnostic, diagnostic
    assert 'TLS material' not in diagnostic, diagnostic
    assert 'TLS handshake' not in diagnostic, diagnostic


def _connect(member: Path | bytes) -> None:
    # The selected source must fail before any socket/DNS/auth attempt. There
    # is no live server, credential, query or external path in these tests.
    connection = connect(user='unopened', host='127.0.0.1', port=1,
                         ssl=SSL(mode='DISABLED'), server_public_key=member)
    connection.close()


def test_missing_rsa_file_reports_parameter_actual_path_and_native_errno(tmp_path: Path) -> None:
    member = tmp_path / 'missing-public-key.pem'
    with pytest.raises(OSError) as caught:
        _connect(member)
    _native_io(caught.value, errno.ENOENT)
    _source(caught.value, member)


def test_rsa_directory_failure_is_a_non_tls_source_with_original_native_kind(tmp_path: Path) -> None:
    member = tmp_path / 'public-key-directory'
    member.mkdir()
    with pytest.raises(OSError) as caught:
        _connect(member)
    # The shared regular-file gate creates InvalidInput, not a synthetic OS
    # errno; adding source context must not change that underlying fact.
    _native_io(caught.value, None)
    assert 'regular file' in _diagnostic(caught.value)
    _source(caught.value, member)


def _assert_permission_failure(member: Path) -> None:
    original_mode = member.stat().st_mode
    try:
        with _deny_ca_read(member):
            with pytest.raises(OSError) as caught:
                _connect(member)
            # Preserve the platform number from the original IO failure.
            # Windows access-denied is Win32 5; POSIX uses EACCES.
            _native_io(caught.value, 5 if os.name == 'nt' else errno.EACCES)
            _source(caught.value, member)
    finally:
        assert member.read_bytes() == _MALFORMED
        if os.name != 'nt':
            assert member.stat().st_mode == original_mode


def test_unreadable_rsa_file_preserves_actual_permission_source_and_restores_it(tmp_path: Path) -> None:
    if os.name == 'posix' and os.geteuid() == 0:
        import pwd

        identity = pwd.getpwnam('nobody')
        assert identity.pw_uid != 0
        # As in the existing CA permission test, only a new owned directory
        # and public synthetic input change owner; no fixture/user is modified.
        with TemporaryDirectory(prefix='sqlaero-rsa-permission-', dir='/tmp') as directory:
            parent = Path(directory)
            member = parent / 'unreadable-public-key.pem'
            member.write_bytes(_MALFORMED)
            os.chown(parent, identity.pw_uid, identity.pw_gid)
            os.chown(member, identity.pw_uid, identity.pw_gid)
            code = r'''
import os
from pathlib import Path
import sys
assert os.geteuid() != 0
sys.path.insert(0, sys.argv[2])
from tests.test_rsa_source_diagnostics import _assert_permission_failure
_assert_permission_failure(Path(sys.argv[1]))
print('RSA permission source and restoration verified')
'''
            child = subprocess.run([sys.executable, '-I', '-B', '-c', code, str(member),
                                    str(Path(__file__).resolve().parent.parent)],
                                   user=identity.pw_uid, group=identity.pw_gid, extra_groups=[],
                                   capture_output=True, text=True, timeout=8, check=False)
            assert child.returncode == 0, child.stdout + child.stderr
            assert child.stdout.strip() == 'RSA permission source and restoration verified'
        return
    member = tmp_path / 'unreadable-public-key.pem'
    member.write_bytes(_MALFORMED)
    _assert_permission_failure(member)


@pytest.mark.parametrize('source', ['file', 'bytes'])
def test_malformed_rsa_pem_reports_parameter_without_material(
    tmp_path: Path, source: Literal['file', 'bytes'],
) -> None:
    member = tmp_path / 'malformed-public-key.pem'
    member.write_bytes(_MALFORMED)
    material = member if source == 'file' else _MALFORMED
    with pytest.raises(ValueError) as caught:
        _connect(material)
    error = caught.value
    assert type(error) is ValueError
    diagnostic = _diagnostic(error)
    assert 'server_public_key' in diagnostic and 'SubjectPublicKeyInfo PEM' in diagnostic
    assert _MALFORMED.decode('ascii') not in diagnostic
    assert 'TLS handshake' not in diagnostic
