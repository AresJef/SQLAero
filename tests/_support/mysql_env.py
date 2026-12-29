"""Explicitly selected owned MySQL servers and fixture credentials."""

from __future__ import annotations

from collections.abc import Callable, Iterator
import json
import os
from pathlib import Path
import shutil
from typing import Any, TYPE_CHECKING

import pytest

if TYPE_CHECKING:
    from sqlaero import Connection, ConnectOptions


def _mutable_tls_enabled() -> bool:
    selected = os.environ.get("SQLAERO_TEST_MYSQL_ROOT", "")
    mutable = os.environ.get("SQLAERO_TEST_MUTABLE_TLS_ROOT", "")
    if not selected.strip() or not mutable.strip():
        return False
    try:
        root = Path(selected)
        target = Path(mutable)
        # Windows can normalize away missing or non-directory prefixes before strict resolution.
        for path in (root, target):
            for part in (path, *path.parents):
                if part.name == ".." and not part.parent.is_dir():
                    return False
        root = root.resolve(strict=True)
        target = target.resolve(strict=True)
        return root.is_dir() and target.is_dir() and root.samefile(target)
    except (OSError, ValueError, RuntimeError):
        return False


_selected_root = os.environ.get("SQLAERO_TEST_MYSQL_ROOT", "")
ROOT = Path(_selected_root).absolute() if _selected_root.strip() else Path()
mysql_marks = [
    pytest.mark.mysql,
    pytest.mark.skipif(not _selected_root.strip(),
                       reason="requires explicitly selected owned MySQL fixtures"),
]


def requires_mysql[F: Callable[..., object]](function: F) -> F:
    for mark in mysql_marks:
        mark(function)
    return function


def fixture_state(label: str) -> dict[str, Any]:
    if not _selected_root.strip() or not os.environ.get("SQLAERO_TEST_MYSQL_ROOT", "").strip():
        raise RuntimeError("select an owned MySQL fixture first")
    return json.loads((ROOT / label / "state.json").read_text())


def settings(label: str, *, tcp: bool) -> dict[str, Any]:
    from sqlaero import SSL

    state = fixture_state(label)
    values: dict[str, Any] = {
        "user": "sqlaero", "password": state["test_password"],
        "database": "sqlaero_test", "operation_timeout": 5,
    }
    if tcp or os.name == "nt":
        values.update(host="127.0.0.1", port=int(state["port"]), ssl=SSL(ca_file=ROOT / "tls/ca.pem"))
    else:
        values["unix_socket"] = ROOT / f"{label}.sock"
    return values


def fixture_port(label: str) -> int:
    """Use the actual owned instance instead of assuming its default port."""
    return int(fixture_state(label)['port'])


def live(label: str, **overrides: Any) -> Connection:
    """Read private fixture credentials without printing or persisting them."""
    from sqlaero import connect

    values = settings(label, tcp=False)
    values.update(overrides)
    return connect(**values)


@pytest.fixture(params=['84', '97'])
def connection(request: pytest.FixtureRequest) -> Iterator[Connection]:
    value = live(str(request.param))
    try:
        yield value
    finally:
        value.close()


def options(label: str, **changes: Any) -> ConnectOptions:
    from sqlaero import ConnectOptions

    values = settings(label, tcp=False)
    values.update(changes)
    return ConnectOptions(**values)


@pytest.fixture(params=["84", "97"])
def label(request: pytest.FixtureRequest) -> str:
    return str(request.param)


def certificate_serial(path: Path) -> int:
    """Read the original certificate's exact serial using the fixture's OpenSSL."""
    from tools.mysql_fixture import run

    openssl = os.environ.get('SQLAERO_OPENSSL') or shutil.which('openssl')
    if openssl is None:
        raise AssertionError('select the existing native OpenSSL fixture tool')
    serial = run([openssl, 'x509', '-in', str(path), '-noout', '-serial']).strip()
    prefix, separator, hexadecimal = serial.partition('=')
    if not (prefix == 'serial' and separator == '=' and '\n' not in hexadecimal):
        raise AssertionError()
    return int(hexadecimal, 16)


def tls_live(label: str, **overrides: Any) -> Connection:
    """Use task-private credentials without exporting them to test diagnostics."""
    from sqlaero import connect

    values = settings(label, tcp=True)
    values.update(overrides)
    if values.get("unix_socket") is not None:
        for key in ("host", "port"):
            if key not in overrides:
                values.pop(key)
    return connect(**values)


requires_mutable_tls = pytest.mark.skipif(
    not _mutable_tls_enabled(),
    reason='requires explicit opt-in to reload the selected owned fixture TLS',
)


def admin_sql(label: str, sql: str) -> str:
    """Reuse the private fixture's credential-redacting administration bridge."""
    from tools.mysql_fixture import mysql_command, run as fixture_command

    return fixture_command(mysql_command(label), data=sql).strip()


@pytest.fixture(scope='module', params=['84', '97'])
def local_server(request: pytest.FixtureRequest) -> Iterator[str]:
    """Temporarily enable LOCAL only on the explicitly selected owned instance."""
    label = str(request.param)
    original = admin_sql(label, 'SELECT @@GLOBAL.local_infile')
    if original not in {'0', '1'}:
        raise AssertionError()
    try:
        admin_sql(label, 'SET GLOBAL local_infile=ON')
        yield label
    finally:
        admin_sql(label, f'SET GLOBAL local_infile={original}')
        if admin_sql(label, 'SELECT @@GLOBAL.local_infile') != original:
            raise AssertionError()


def load_sql(table: str = 'local_rows') -> str:
    """The filename marker binds a SQL label and never the actual source path."""
    return f'LOAD DATA LOCAL INFILE %s INTO TABLE {table} CHARACTER SET utf8mb4'
