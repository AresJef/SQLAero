"""Host/container administration shares one private fixture client contract."""

import json
import os
import socket
import subprocess
import tempfile
from collections.abc import Generator
from contextlib import contextmanager
from pathlib import Path
import runpy
import sys
from types import SimpleNamespace
from unittest.mock import Mock

import pytest

from tools import mysql_fixture


def test_administration_uses_the_client_registered_with_the_instance(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setenv('SQLAERO_TEST_MYSQL_ROOT', str(tmp_path))
    directory = tmp_path / '84'
    directory.mkdir()
    client = tmp_path / 'mysql-client-84'
    (directory / 'state.json').write_text(json.dumps({'mysql': str(client)}))
    # No installed host server binary is needed when an owned container bridge
    # is the registered client. Both Rust and Python consume this same path.
    def unexpected_program(label: str, name: str) -> Path:
        pytest.fail(f'must not resolve a different native client: {label}/{name}')

    monkeypatch.setattr(mysql_fixture, 'program', unexpected_program)
    assert mysql_fixture.mysql_command('84', 'test') == [
        str(client), f'--defaults-file={directory / "test.cnf"}',
        '--no-login-paths', '--batch', '--raw', '--skip-column-names',
    ]


def test_unix_readiness_waits_for_its_socket_even_when_tcp_is_open(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch,
) -> None:
    unix_ready = False
    tcp_calls: list[tuple[str, int]] = []
    unix_calls: list[str] = []
    timeouts: list[float] = []
    closed: list[bool] = []

    class UnixProbe:
        def settimeout(self, timeout: float) -> None:
            timeouts.append(timeout)

        def connect(self, endpoint: str) -> None:
            unix_calls.append(endpoint)
            if not unix_ready:
                raise FileNotFoundError(endpoint)

    @contextmanager
    def tcp(endpoint: tuple[str, int], *, timeout: float) -> Generator[None, None, None]:
        assert timeout == 0.2
        tcp_calls.append(endpoint)
        yield None

    @contextmanager
    def unix(family: int, kind: int) -> Generator[UnixProbe, None, None]:
        assert (family, kind) == (1, 2)
        try:
            yield UnixProbe()
        finally:
            closed.append(True)

    fake = SimpleNamespace(create_connection=tcp, socket=unix, AF_UNIX=1, SOCK_STREAM=2)
    monkeypatch.setattr(mysql_fixture, 'network', fake)
    endpoint = tmp_path / 'mysql.sock'
    assert mysql_fixture.ready_endpoint(13384, None) is True
    assert mysql_fixture.ready_endpoint(13384, endpoint) is False
    unix_ready = True
    assert mysql_fixture.ready_endpoint(13384, endpoint) is True
    assert tcp_calls == [('127.0.0.1', 13384)]
    assert unix_calls == [str(endpoint), str(endpoint)]
    assert timeouts == [0.2, 0.2] and closed == [True, True]


def test_windows_selected_none_uses_only_tcp(monkeypatch: pytest.MonkeyPatch) -> None:
    calls: list[tuple[tuple[str, int], float]] = []

    @contextmanager
    def tcp(endpoint: tuple[str, int], *, timeout: float) -> Generator[None, None, None]:
        calls.append((endpoint, timeout))
        yield None

    # This module-level replacement deliberately has no Unix socket API.
    monkeypatch.setattr(mysql_fixture, 'network', SimpleNamespace(create_connection=tcp))
    assert mysql_fixture.ready_endpoint(13397, None) is True
    assert calls == [(('127.0.0.1', 13397), 0.2)]


@pytest.mark.parametrize('partial_revokes', [False, True])
def test_callproc_grants_are_exact_schema_and_two_table_selects(partial_revokes: bool) -> None:
    sql = mysql_fixture.feature_grants('sqlaero_ci_call', partial_revokes)
    expected = 'sqlaero_ci_call``database' if partial_revokes else r'sqlaero\_ci\_call``database'
    assert sql.count(f'ON `{expected}`.*') == 2
    assert sql.count('ON `performance_schema`.`user_variables_by_thread`') == 2
    assert sql.count('ON `performance_schema`.`threads`') == 2
    assert "TO 'sqlaero'@'localhost'" in sql and "TO 'sqlaero'@'127.0.0.1'" in sql
    assert 'ON *.*' not in sql and 'GRANT ALL' not in sql and 'GRANT OPTION' not in sql
    assert 'CREATE ROUTINE, ALTER ROUTINE, EXECUTE' in sql
    assert mysql_fixture.feature_grants('sqlaero_ci_call', partial_revokes) == sql


@pytest.mark.parametrize('prefix', ['', 'x%wild', 'x`inject', 'x\\wild', 'a'*33])
def test_callproc_grant_namespace_rejects_untrusted_patterns(prefix: str) -> None:
    with pytest.raises(ValueError):
        mysql_fixture.feature_grants(prefix, False)


def test_feature_environment_uses_only_provisioned_openssl_and_the_exact_owned_root(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch,
) -> None:
    owned = tmp_path / 'owned'
    owned.mkdir(mode=0o700)
    executable = tmp_path / 'existing-openssl.exe'
    executable.write_text('fixture executable, never run')
    executable.chmod(0o700)
    monkeypatch.setenv('SQLAERO_TEST_MYSQL_ROOT', str(owned))
    monkeypatch.setenv('SQLAERO_OPENSSL', str(executable))
    output = tmp_path / 'github-env'
    output.write_text('UNCHANGED=1\n')
    mysql_fixture.feature_environment(output)
    assert output.read_text() == (f'UNCHANGED=1\nSQLAERO_OPENSSL={executable.resolve()}\n'
                                  f'SQLAERO_TEST_MUTABLE_TLS_ROOT={owned}\n')


def test_missing_openssl_is_a_preparation_failure_without_download(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    def missing(_selected: str) -> None:
        return None

    monkeypatch.delenv('SQLAERO_OPENSSL', raising=False)
    monkeypatch.setattr(mysql_fixture.shutil, 'which', missing)
    with pytest.raises(RuntimeError, match='SQLAERO_OPENSSL'):
        mysql_fixture.openssl_program()


@pytest.mark.parametrize('location', [
    '', '   ', '.', '..', 'repository', 'ancestor', 'evidence/data', 'dist/data',
])
def test_unsafe_root_is_rejected_before_fixture_operations(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, location: str,
) -> None:
    repository = tmp_path / 'projects/checkout'
    cwd = tmp_path / 'other' / 'work'
    cwd.mkdir(parents=True)
    script = repository / 'tools/mysql_fixture.py'
    script.parent.mkdir(parents=True)
    script.write_bytes(Path(mysql_fixture.__file__).read_bytes())
    monkeypatch.chdir(cwd)
    monkeypatch.setattr(sys, 'argv', [str(script), 'stop'])
    roots = {'repository': repository, 'ancestor': repository.parent,
             'evidence/data': repository / 'evidence/data', 'dist/data': repository / 'dist/data'}
    monkeypatch.setenv('SQLAERO_TEST_MYSQL_ROOT', str(roots.get(location, location)))

    def unexpected_write(*args: object, **kwargs: object) -> None:
        pytest.fail('Unsafe fixture root reached a filesystem mutation')

    monkeypatch.setattr(Path, 'mkdir', unexpected_write)
    monkeypatch.setattr(Path, 'chmod', unexpected_write)
    with pytest.raises(ValueError, match='SQLAERO_TEST_MYSQL_ROOT'):
        runpy.run_path(str(script), run_name='__main__')


def test_unset_root_requires_explicit_selection(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.delenv('SQLAERO_TEST_MYSQL_ROOT', raising=False)
    with pytest.raises(ValueError, match='SQLAERO_TEST_MYSQL_ROOT'):
        mysql_fixture.fixture_root()


def test_fixture_ancestors_use_directory_identity(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    repository = tmp_path / 'projects/checkout'
    current = tmp_path / 'away/current'
    current.mkdir(parents=True)
    repository.mkdir(parents=True)
    monkeypatch.chdir(current)
    monkeypatch.setattr(mysql_fixture, 'REPOSITORY', repository)
    for original in (current, current.parent, repository, repository.parent):
        alias = original.with_name(original.name.upper())
        alias.mkdir(exist_ok=True)
        monkeypatch.setenv('SQLAERO_TEST_MYSQL_ROOT', str(alias))
        if alias.samefile(original):
            with pytest.raises(ValueError, match='Unsafe'):
                mysql_fixture.fixture_root()
        else:
            assert mysql_fixture.fixture_root() == alias.resolve()


@pytest.mark.parametrize('name', ['evidence', 'dist'])
def test_read_only_trees_follow_filesystem_aliases_before_creation(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, name: str,
) -> None:
    from tools import benchmark

    checkout = tmp_path / 'checkout'
    (checkout / 'tools').mkdir(parents=True)
    monkeypatch.setattr(mysql_fixture, 'REPOSITORY', checkout)
    monkeypatch.setattr(benchmark, 'ROOT', checkout)
    monkeypatch.chdir(tmp_path)
    protected = checkout / name
    alias = checkout / name.upper()
    probe = checkout / 'Probe'
    probe.mkdir()
    insensitive = (checkout / 'probe').exists() and (checkout / 'probe').samefile(probe)

    def check(path: Path, forbidden: bool) -> None:
        monkeypatch.setenv('SQLAERO_TEST_MYSQL_ROOT', str(path))
        if forbidden:
            with pytest.raises(ValueError, match='Unsafe'):
                mysql_fixture.fixture_root()
            for command in ('calibrate', 'run', 'summarize', 'smoke', 'parallel'):
                with pytest.raises(ValueError, match='read-only'):
                    benchmark.parse_args([command, '--output', str(path)])
        else:
            assert mysql_fixture.fixture_root() == path.resolve()
            assert benchmark.output_directory(path) == path.resolve()

    check(protected, True)
    check(alias / 'new', insensitive)
    assert not protected.exists() and not alias.exists()
    protected.mkdir()
    alias.mkdir(exist_ok=True)
    assert alias.samefile(protected) == insensitive
    for base in (protected, alias):
        check(base, base.samefile(protected))
        check(base / 'new/sub', base.samefile(protected))
    if sys.platform != 'win32':
        link = tmp_path / 'link'
        link.symlink_to(protected, target_is_directory=True)
        check(link / 'new/sub', True)
    check(checkout / '.local/run', False)
    assert not (protected / 'new').exists()


MYSQL_ENV = Path(__file__).resolve().parent / '_support/mysql_env.py'


@pytest.mark.parametrize('alias', ['relative', 'symlink'] if sys.platform != 'win32' else ['relative'])
def test_environment_export_enables_mutable_tls_for_same_directory(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, alias: str,
) -> None:
    monkeypatch.chdir(tmp_path)
    parent = tmp_path / 'fixtures'
    parent.mkdir()
    if alias == 'symlink':
        link = tmp_path / 'alias'
        link.symlink_to(parent, target_is_directory=True)
        root = link / 'owned'
    else:
        root = Path('fixtures/owned')
    monkeypatch.setenv('SQLAERO_TEST_MYSQL_ROOT', str(root))
    monkeypatch.setenv('SQLAERO_OPENSSL', sys.executable)
    output = tmp_path / 'github-env'
    monkeypatch.setattr(sys, 'argv', [mysql_fixture.__file__, 'environment', '--output', str(output)])
    runpy.run_path(mysql_fixture.__file__, run_name='__main__')
    exported = dict(line.split('=', 1) for line in output.read_text().splitlines())
    expected = (parent / 'owned').resolve()
    assert exported['SQLAERO_TEST_MUTABLE_TLS_ROOT'] == str(expected)
    monkeypatch.setenv('SQLAERO_TEST_MUTABLE_TLS_ROOT', str(expected))
    env = runpy.run_path(str(MYSQL_ENV))
    assert env['ROOT'].samefile(expected)
    if alias == 'symlink':
        assert env['ROOT'] == root.absolute()
    assert env['requires_mutable_tls'].args[0] is False


@pytest.mark.parametrize(('root', 'mutable'), [
    (None, '.'), ('', '.'), (' ', ' '), ('owned', ''), ('owned', None), ('owned', 'owned/sub'),
    ('owned', 'other'),
])
def test_mutable_tls_requires_two_explicit_matching_roots(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, root: str | None, mutable: str | None,
) -> None:
    monkeypatch.chdir(tmp_path)
    (tmp_path / 'owned').mkdir()
    (tmp_path / 'other').mkdir()
    for name, value in [('SQLAERO_TEST_MYSQL_ROOT', root), ('SQLAERO_TEST_MUTABLE_TLS_ROOT', mutable)]:
        if value is None:
            monkeypatch.delenv(name, raising=False)
        else:
            monkeypatch.setenv(name, value)
    env = runpy.run_path(str(MYSQL_ENV))
    assert env['requires_mutable_tls'].args[0] is True
    if not root or not root.strip():
        with pytest.raises(RuntimeError):
            env['fixture_state']('84')


@pytest.mark.parametrize('action', ['diagnostics', 'environment'])
@pytest.mark.parametrize('name', ['evidence', 'dist'])
def test_fixture_output_rejects_protected_aliases_before_writing(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, action: str, name: str,
) -> None:
    checkout = tmp_path / 'checkout'
    checkout.mkdir()
    protected = checkout / name
    owned = tmp_path / 'owned'
    monkeypatch.setattr(mysql_fixture, 'REPOSITORY', checkout)
    monkeypatch.setenv('SQLAERO_TEST_MYSQL_ROOT', str(owned))
    monkeypatch.setenv('SQLAERO_OPENSSL', sys.executable)

    def export(output: Path) -> None:
        monkeypatch.setattr(sys, 'argv', ['mysql_fixture.py', action, '--output', str(output)])
        mysql_fixture.main()

    with pytest.raises(ValueError, match='--output'):
        export(protected / 'new')
    assert not protected.exists() and not owned.exists()
    protected.mkdir()
    aliases = [protected]
    upper = checkout / name.upper()
    if upper.exists() and upper.samefile(protected):
        aliases.append(upper)
    if sys.platform != 'win32':
        link = tmp_path / 'alias'
        link.symlink_to(protected, target_is_directory=True)
        aliases.append(link)
    for base in aliases:
        with pytest.raises(ValueError, match='--output'):
            export(base / 'new')
        assert not (protected / 'new').exists() and not owned.exists()

    logs = owned / '84'
    owned.mkdir(mode=0o700)
    logs.mkdir()
    (logs / 'server.log').write_text('ready')
    external = tmp_path / 'external'
    export(external)
    if action == 'environment':
        assert f'SQLAERO_TEST_MUTABLE_TLS_ROOT={owned}\n' in external.read_text()
    else:
        report = external / 'mysql-84-server.log'
        assert report.read_text() == 'ready'
        if sys.platform != 'win32':
            report.unlink()
            report.symlink_to(protected / 'log')
            with pytest.raises(ValueError, match='--output'):
                export(external)
            assert not (protected / 'log').exists()


@pytest.mark.parametrize('invalid', [
    'missing', 'file', 'missing/../owned', 'file/../owned',
    *(['loop/../owned'] if sys.platform != 'win32' else []),
])
def test_mutable_tls_rejects_invalid_components_on_either_side(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, invalid: str,
) -> None:
    monkeypatch.chdir(tmp_path)
    (tmp_path / 'owned').mkdir()
    (tmp_path / 'file').touch()
    if invalid.startswith('loop/'):
        (tmp_path / 'loop').symlink_to('loop', target_is_directory=True)
    for selected, mutable in [('owned', invalid), (invalid, 'owned'), (invalid, invalid)]:
        monkeypatch.setenv('SQLAERO_TEST_MYSQL_ROOT', selected)
        monkeypatch.setenv('SQLAERO_TEST_MUTABLE_TLS_ROOT', mutable)
        env = runpy.run_path(str(MYSQL_ENV))
        assert env['requires_mutable_tls'].args[0] is True
        assert env['mysql_marks'][1].args[0] is False


@pytest.mark.parametrize('name', ['evidence', 'dist'])
@pytest.mark.parametrize('action', ['diagnostics', 'environment'])
def test_normalized_exports_leave_protected_prefixes_untouched(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, name: str, action: str,
) -> None:
    checkout = tmp_path / 'checkout'
    checkout.mkdir()
    protected = checkout / name
    owned = tmp_path / 'owned'
    owned.mkdir(mode=0o700)
    (owned / '84').mkdir()
    (owned / '84/server.log').write_text('ready')
    monkeypatch.setattr(mysql_fixture, 'REPOSITORY', checkout)
    monkeypatch.setenv('SQLAERO_TEST_MYSQL_ROOT', str(owned))
    monkeypatch.setenv('SQLAERO_OPENSSL', sys.executable)

    def export(path: Path, expected: Path) -> None:
        monkeypatch.setattr(sys, 'argv', ['mysql_fixture.py', action, '--output', str(path)])
        mysql_fixture.main()
        if action == 'diagnostics':
            assert (expected / 'mysql-84-server.log').read_text() == 'ready'
        else:
            assert f'SQLAERO_TEST_MUTABLE_TLS_ROOT={owned}\n' in expected.read_text()

    export(protected / '../logs', checkout / 'logs')
    assert not protected.exists()
    protected.mkdir()
    export(protected / 'new/../../safe', checkout / 'safe')
    assert not (protected / 'new').exists()
    if sys.platform != 'win32':
        link = tmp_path / 'alias'
        link.symlink_to(protected, target_is_directory=True)
        export(link / 'nested/../../external', checkout / 'external')
        assert not (protected / 'nested').exists()


def test_offline_import_and_native_failure(monkeypatch: pytest.MonkeyPatch) -> None:
    for name in list(os.environ):
        if name.startswith('SQLAERO_TEST_MYSQL_'):
            monkeypatch.delenv(name)
    result = subprocess.run([sys.executable, '-c', 'import tools.mysql_fixture'],
                            capture_output=True, text=True, check=True)
    assert not result.stdout and not result.stderr
    with pytest.raises(RuntimeError, match='offline failure'):
        mysql_fixture.run([sys.executable, '-c', 'raise SystemExit("offline failure")'])


@pytest.mark.parametrize('label', ['84', '97'])
@pytest.mark.parametrize('invalid', [None, '', ' ', ' 1', 'True', '+1', '-2', '1_2', '１', '0', '65536'])
def test_prepare_requires_explicit_decimal_ports(
    monkeypatch: pytest.MonkeyPatch, label: str, invalid: str | None,
) -> None:
    monkeypatch.setenv('SQLAERO_TEST_MYSQL_PORT_84', '1')
    monkeypatch.setenv('SQLAERO_TEST_MYSQL_PORT_97', '65535')
    assert mysql_fixture.fixture_ports() == {'84': 1, '97': 65535}
    name = f'SQLAERO_TEST_MYSQL_PORT_{label}'
    if invalid is None:
        monkeypatch.delenv(name)
    else:
        monkeypatch.setenv(name, invalid)
    with pytest.raises(ValueError, match=name):
        mysql_fixture.fixture_ports()


@pytest.fixture
def private_root(monkeypatch: pytest.MonkeyPatch) -> Generator[Path, None, None]:
    # Keep socket paths short even under deeply nested pytest working directories.
    with tempfile.TemporaryDirectory(dir='/tmp' if os.name == 'posix' else None) as folder:
        root = Path(folder).resolve()
        monkeypatch.setenv('SQLAERO_TEST_MYSQL_ROOT', str(root))
        with socket.socket() as first, socket.socket() as second:
            for label, probe in [('84', first), ('97', second)]:
                probe.bind(('127.0.0.1', 0))
                monkeypatch.setenv(f'SQLAERO_TEST_MYSQL_PORT_{label}', str(probe.getsockname()[1]))
                (root / label).mkdir()
        yield root


def invoke(monkeypatch: pytest.MonkeyPatch, action: str, *arguments: str) -> None:
    monkeypatch.setattr(sys, 'argv', ['mysql_fixture.py', action, *arguments])
    mysql_fixture.main()


def run_environment(root: Path, output: Path) -> subprocess.CompletedProcess[bytes]:
    command = [sys.executable, '-I', '-B', mysql_fixture.__file__, 'environment', '--output', str(output)]
    env = dict(os.environ, SQLAERO_OPENSSL=sys.executable, SQLAERO_TEST_MYSQL_ROOT=str(root))
    return subprocess.run(command, env=env, capture_output=True, timeout=10)


def assert_environment_rejected(root: Path) -> None:
    output = root / 'github-env'
    for original in (None, b'PRESERVE=1\r\n'):
        if original is not None:
            output.write_bytes(original)
        result = run_environment(root, output)
        assert result.returncode != 0
        if original is None:
            assert not os.path.lexists(output)
        else:
            assert output.read_bytes() == original


@pytest.mark.parametrize(('label', 'field'), [('84', 'owner_repo'), ('84', 'root'), ('97', 'owner_repo')])
def test_environment_checks_both_owners(private_root: Path, label: str, field: str) -> None:
    state = {'owner_repo': str(mysql_fixture.REPOSITORY), 'root': str(private_root)}
    for version in ('84', '97'):
        recorded = state.copy()
        if version == label:
            recorded[field] = str(private_root / 'other')
        (private_root / version / 'state.json').write_text(json.dumps(recorded))
    assert_environment_rejected(private_root)


def test_environment_respects_existing_lock(private_root: Path) -> None:
    with mysql_fixture.operation_lock(private_root):
        lock = private_root / '.fixture.lock'
        original = lock.read_bytes()
        assert_environment_rejected(private_root)
        assert lock.read_bytes() == original


@pytest.mark.parametrize(('entry', 'kind'), [
    ('97/data', 'directory'), ('97/mysql.pid', 'file'),
    ('97/state.json', 'directory'), ('97/state.json', 'file'),
    *([('97/state.json', 'link'), ('97/mysql.pid', 'link'), ('97/data', 'link'),
       ('97.sock', 'link'), ('97.sock', 'file'), ('97.sock', 'directory'), ('97.sock', 'socket')]
      if sys.platform != 'win32' else []),
])
def test_environment_rejects_unregistered_instances(private_root: Path, entry: str, kind: str) -> None:
    path = private_root / entry
    if sys.platform != 'win32' and kind == 'socket':
        with socket.socket(socket.AF_UNIX) as probe:
            probe.bind(str(path))
            probe.listen()
            assert_environment_rejected(private_root)
        return
    if kind == 'directory':
        path.mkdir()
    elif kind == 'link':
        path.symlink_to('missing')
    else:
        path.write_text('{' if path.name == 'state.json' else '123')
    assert_environment_rejected(private_root)


@pytest.mark.parametrize('before_prepare', [True, False])
def test_environment_and_prepare_share_the_private_root(
    private_root: Path, monkeypatch: pytest.MonkeyPatch, before_prepare: bool,
) -> None:
    root = private_root / 'fresh'
    output = private_root / 'github-env'
    monkeypatch.setenv('SQLAERO_TEST_MYSQL_ROOT', str(root))
    expected = f'SQLAERO_OPENSSL={Path(sys.executable).resolve()}\nSQLAERO_TEST_MUTABLE_TLS_ROOT={root}\n'
    if before_prepare:
        for count in (1, 2):
            run_environment(root, output).check_returncode()
            assert output.read_text() == expected * count
            assert not list(root.iterdir())

    def register(root: Path, label: str, port: int, tls: Path, binary: Path,
                 state: dict[str, object], cleanup: object) -> dict[str, object]:
        directory = root / label
        (directory / 'data').mkdir(parents=True)
        (directory / 'mysql.pid').write_text('123')
        (directory / 'state.json').write_text(json.dumps(state))
        return state

    monkeypatch.setattr(mysql_fixture, 'program', Mock(return_value=Path(sys.executable)))
    monkeypatch.setattr(mysql_fixture, 'run', Mock(return_value='offline'))
    monkeypatch.setattr(mysql_fixture, 'certificates', Mock(return_value=root / 'tls'))
    monkeypatch.setattr(mysql_fixture, 'launch', register)
    invoke(monkeypatch, 'prepare')
    assert all((root / label / 'state.json').is_file() for label in ('84', '97'))
    run_environment(root, output).check_returncode()
    assert output.read_text() == expected * (3 if before_prepare else 1)
    assert not (root / '.fixture.lock').exists()


def test_prepare_rejects_duplicate_ports(private_root: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setenv('SQLAERO_TEST_MYSQL_PORT_97', '0' + os.environ['SQLAERO_TEST_MYSQL_PORT_84'])
    with pytest.raises(ValueError):
        invoke(monkeypatch, 'prepare')
    assert not (private_root / 'tls').exists()


def test_exclusive_operations_and_idle_stop(private_root: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    with mysql_fixture.operation_lock(private_root):
        for action in ('prepare', 'stop', 'clients'):
            with pytest.raises(RuntimeError, match='lock'):
                invoke(monkeypatch, action, '--client84', 'a', '--client97', 'b')
    for label in ('84', '97'):
        monkeypatch.delenv(f'SQLAERO_TEST_MYSQL_PORT_{label}')
    for _ in range(2):
        invoke(monkeypatch, 'stop')
    assert sorted(path.name for path in private_root.iterdir()) == ['84', '97']


@pytest.mark.parametrize('active', ['pid', 'port'] + (['socket'] if os.name == 'posix' else []))
def test_active_second_instance_preserves_both_configurations(
    private_root: Path, monkeypatch: pytest.MonkeyPatch, active: str,
) -> None:
    files = [private_root / label / name for label in ('84', '97') for name in ('state.json', 'my.cnf')]
    for path in files:
        path.write_text('unchanged')
    family: socket.AddressFamily = socket.AF_INET
    if sys.platform != 'win32' and active == 'socket':
        family = socket.AF_UNIX
    with socket.socket(family) as probe:
        if active == 'pid':
            (private_root / '97/mysql.pid').write_text('123')
        elif active == 'port':
            probe.bind(('127.0.0.1', int(os.environ['SQLAERO_TEST_MYSQL_PORT_97'])))
        else:
            probe.bind(str(private_root / '97.sock'))
            probe.listen()
        with pytest.raises(RuntimeError, match={'pid': 'PID', 'port': 'port', 'socket': 'socket'}[active]):
            invoke(monkeypatch, 'prepare')
    assert all(path.read_text() == 'unchanged' for path in files)


@pytest.mark.parametrize('action', ['prepare', 'stop', 'clients'])
@pytest.mark.parametrize('invalid', ['missing', 'checkout', 'root'])
def test_host_mutations_require_matching_ownership(
    private_root: Path, monkeypatch: pytest.MonkeyPatch, action: str, invalid: str,
) -> None:
    directory = private_root / '84'
    state = {'root': str(private_root), 'owner_repo': str(mysql_fixture.REPOSITORY)}
    if invalid == 'missing':
        del state['owner_repo']
    else:
        state['root' if invalid == 'root' else 'owner_repo'] = str(private_root / 'other')
    path = directory / 'state.json'
    path.write_text(json.dumps(state))
    if action == 'stop':
        (directory / 'mysql.pid').write_text('123')
        (directory / 'root.cnf').touch()
    client = private_root / 'client'
    client.touch()

    def unexpected(*args: object, **kwargs: object) -> None:
        pytest.fail('Foreign state reached a native command')

    monkeypatch.setattr(mysql_fixture, 'run', unexpected)
    with pytest.raises(RuntimeError, match='ownership'):
        invoke(monkeypatch, action, '--client84', str(client), '--client97', str(client))
    assert json.loads(path.read_text()) == state


@pytest.mark.parametrize('link', ['hard'] + (['symbolic'] if os.name == 'posix' else []))
@pytest.mark.parametrize('target', ['environment', 'diagnostics', 'state.json', 'root.cnf'])
def test_linked_exports_and_shutdown_files_are_rejected(
    private_root: Path, monkeypatch: pytest.MonkeyPatch, link: str, target: str,
) -> None:
    directory = private_root / '84'
    original = private_root / 'original'
    original.write_text('preserved')
    output = private_root / 'export'
    if target == 'diagnostics':
        output.mkdir()
        (directory / 'server.log').write_text('ready')
        path = output / 'mysql-84-server.log'
    elif target == 'environment':
        path = output
    else:
        path = directory / target
        (directory / 'mysql.pid').write_text('123')
        if target == 'root.cnf':
            (directory / 'state.json').write_text(json.dumps({
                'owner_repo': str(mysql_fixture.REPOSITORY), 'root': str(private_root), 'pid': 123,
            }))
    if link == 'hard':
        path.hardlink_to(original)
    else:
        path.symlink_to(original)
    with pytest.raises(ValueError, match='Linked'):
        if target in ('environment', 'diagnostics'):
            invoke(monkeypatch, target, '--output', str(output))
        else:
            invoke(monkeypatch, 'stop')
    assert original.read_text() == 'preserved'


@pytest.mark.parametrize('failure', [
    'port', 'datadir', 'launch', 'windows-port', 'wrong-pid', 'timeout', 'exit',
    *(['socket'] if os.name == 'posix' else []),
])
def test_failed_second_launch_rolls_back_only_started_children(
    private_root: Path, monkeypatch: pytest.MonkeyPatch, failure: str,
) -> None:
    stopped: list[int] = []
    running: set[int] = set()
    windows = failure in ('windows-port', 'wrong-pid', 'timeout', 'exit') or sys.platform == 'win32'
    clock = 0.0
    writes = iter([b'', b'8', b'84\n'])

    def advance(seconds: float) -> None:
        nonlocal clock
        if running == {84}:
            (private_root / '84/mysql.pid').write_bytes(next(writes))
            clock += seconds
        elif failure == 'timeout' and clock < 60:
            clock += 60
        else:
            pytest.fail('Unexpected readiness retry')

    ports = mysql_fixture.fixture_ports()
    for label in ports:
        directory = private_root / label
        (directory / 'data').mkdir()
        (directory / 'state.json').write_text(json.dumps({
            'root': str(private_root), 'owner_repo': str(mysql_fixture.REPOSITORY),
            'identity': 'native', 'root_password': 'root', 'test_password': 'test',
        }))

    class Child:
        def __init__(self, command: list[str], **options: object) -> None:
            label = Path(command[0]).parent.name
            if label == '97' and failure == 'launch':
                raise OSError('launch failed')
            assert command[1].startswith('--defaults-file=')
            assert ('--no-monitor' in command) == windows
            self.pid = int(label)
            running.add(self.pid)
            if label == '97':
                assert json.loads((private_root / '84/state.json').read_text())['pid'] == 84
                assert (private_root / '84/mysql.pid').read_bytes() == b'84\n'
                pidfile = private_root / label / 'mysql.pid'
                if failure == 'wrong-pid':
                    pidfile.write_bytes(b'9\n')
                elif failure not in ('timeout', 'exit'):
                    pidfile.write_text(str(self.pid))

        def poll(self) -> int | None:
            if self.pid == 97 and failure == 'exit':
                running.discard(self.pid)
                return 1
            return None

        def terminate(self) -> None:
            running.remove(self.pid)
            stopped.append(self.pid)

        def wait(self, timeout: int) -> int:
            return 0

    def native(command: list[str], *, data: str | None = None) -> str:
        label = Path(command[0]).parent.name
        if data is None:
            return 'native'
        if '@@datadir' in data.lower():
            assert all(field in data.lower() for field in ('version()', '@@port', '@@socket'))
            port = ports[label]
            directory = private_root / label / 'data'
            endpoint = private_root / f'{label}.sock'
            if label == '97':
                if failure in ('port', 'windows-port'):
                    port = ports['84']
                elif failure == 'datadir':
                    directory = private_root / '84/data'
                else:
                    endpoint = private_root / '84.sock'
            version = '8.4.1' if label == '84' else '9.7.1'
            return f'{version}\t{port}\t{directory}\t{endpoint}\n'
        return '0'

    def program(label: str, name: str) -> Path:
        return private_root / label / name

    def ready(port: int, endpoint: Path | None) -> bool:
        if not running:
            return False
        assert (endpoint is None) == windows
        return not (failure == 'wrong-pid' and 97 in running)

    if windows:
        monkeypatch.setattr(mysql_fixture, 'sys', SimpleNamespace(platform='win32'))
    monkeypatch.setattr(mysql_fixture, 'time', SimpleNamespace(monotonic=lambda: clock, sleep=advance))
    monkeypatch.setattr(mysql_fixture, 'program', program)
    monkeypatch.setattr(mysql_fixture, 'run', native)
    monkeypatch.setattr(mysql_fixture, 'ready_endpoint', ready)
    monkeypatch.setattr(mysql_fixture, 'certificates', Path)
    monkeypatch.setattr(subprocess, 'Popen', Child)
    expected = 'launch failed' if failure == 'launch' else '9.7'
    with pytest.raises(OSError if failure == 'launch' else RuntimeError, match=expected):
        invoke(monkeypatch, 'prepare')
    assert not running
    assert stopped == ([84] if failure in ('launch', 'exit') else [97, 84])
    if failure == 'wrong-pid':
        assert (private_root / '97/mysql.pid').read_bytes() == b'9\n'
        assert not (private_root / '84/mysql.pid').exists()
    else:
        assert not list(private_root.glob('*/mysql.pid'))
    if failure in ('timeout', 'exit', 'wrong-pid'):
        assert not (private_root / '97/root.cnf').exists()
    assert not (private_root / 'instances.json').exists()


@pytest.mark.parametrize('unsafe', ['cwd'] + (['permissions', 'symlink', 'length'] if os.name == 'posix' else []))
def test_prepare_checks_root_and_socket_before_startup(
    private_root: Path, monkeypatch: pytest.MonkeyPatch, unsafe: str,
) -> None:
    if unsafe == 'permissions':
        private_root.chmod(0o755)
        with pytest.raises(RuntimeError, match='0700'):
            invoke(monkeypatch, 'prepare')
        assert private_root.stat().st_mode & 0o777 == 0o755
    elif unsafe == 'length':
        long_root = private_root / ('界' * 36)
        monkeypatch.setenv('SQLAERO_TEST_MYSQL_ROOT', str(long_root))
        assert mysql_fixture.fixture_root() == long_root
        with pytest.raises(ValueError, match='socket'):
            invoke(monkeypatch, 'prepare')
        assert not list(long_root.iterdir())
    else:
        root = Path.cwd()
        if unsafe == 'symlink':
            root = private_root / 'alias'
            root.symlink_to(private_root / '84', target_is_directory=True)
        monkeypatch.setenv('SQLAERO_TEST_MYSQL_ROOT', str(root))
        with pytest.raises(ValueError, match='SQLAERO_TEST_MYSQL_ROOT'):
            invoke(monkeypatch, 'prepare')


def test_stopped_instance_requires_unchanged_executable(
    private_root: Path, monkeypatch: pytest.MonkeyPatch,
) -> None:
    path = private_root / '84/state.json'
    path.write_text(json.dumps({
        'owner_repo': str(mysql_fixture.REPOSITORY), 'root': str(private_root), 'identity': 'old',
    }))

    def changed_binary(label: str, name: str) -> Path:
        return Path(sys.executable)

    monkeypatch.setattr(mysql_fixture, 'program', changed_binary)
    with pytest.raises(RuntimeError, match='identity'):
        invoke(monkeypatch, 'prepare')
    assert json.loads(path.read_text())['identity'] == 'old'


@pytest.mark.parametrize('target', [
    'hard', *(['symbolic', 'logs', 'root'] if os.name == 'posix' else []),
])
def test_missing_parent_does_not_hide_final_links(
    private_root: Path, monkeypatch: pytest.MonkeyPatch, target: str,
) -> None:
    (private_root / '84/server.log').write_text('fixture log')
    original = private_root / 'original'
    original.write_bytes(b'unchanged')
    alias = private_root / 'alias'
    missing = private_root / 'missing'
    selected = missing / '..' / alias.name
    if target == 'hard':
        alias.hardlink_to(original)
    elif target == 'symbolic':
        alias.symlink_to(original)
    else:
        alias.symlink_to(private_root / '97', target_is_directory=True)
    monkeypatch.setenv('SQLAERO_OPENSSL', sys.executable)
    with pytest.raises(ValueError, match='SQLAERO_TEST_MYSQL_ROOT' if target == 'root' else '--output'):
        if target == 'root':
            monkeypatch.setenv('SQLAERO_TEST_MYSQL_ROOT', str(selected))
            mysql_fixture.fixture_root()
        else:
            action = 'diagnostics' if target == 'logs' else 'environment'
            invoke(monkeypatch, action, '--output', str(selected))
    assert original.read_bytes() == b'unchanged'
    assert not list((private_root / '97').iterdir())
    assert not missing.exists()


def test_trailing_dot_components_keep_the_selected_directory(
    private_root: Path, monkeypatch: pytest.MonkeyPatch,
) -> None:
    for suffix in ('.', 'missing/..'):
        monkeypatch.setenv('SQLAERO_TEST_MYSQL_ROOT', f'{private_root}/{suffix}')
        assert mysql_fixture.fixture_root() == private_root
        assert not (private_root / 'missing').exists()
