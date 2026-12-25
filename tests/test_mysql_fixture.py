"""Host/container administration shares one private fixture client contract."""

import json
from collections.abc import Generator
from contextlib import contextmanager
from pathlib import Path
import runpy
import sys
from types import SimpleNamespace

import pytest

from tools import mysql_fixture


def test_administration_uses_the_client_registered_with_the_instance(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.setattr(mysql_fixture, 'ROOT', tmp_path)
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
    owned.mkdir()
    executable = tmp_path / 'existing-openssl.exe'
    executable.write_text('fixture executable, never run')
    executable.chmod(0o700)
    monkeypatch.setattr(mysql_fixture, 'ROOT', owned)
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


def test_unset_root_selects_the_private_default(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.delenv('SQLAERO_TEST_MYSQL_ROOT', raising=False)
    assert mysql_fixture.fixture_root().name.startswith('sqlaero-mysql-')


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
    monkeypatch.setattr(mysql_fixture, 'ROOT', owned)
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
    logs.mkdir(parents=True)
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
    (owned / '84').mkdir(parents=True)
    (owned / '84/server.log').write_text('ready')
    monkeypatch.setattr(mysql_fixture, 'REPOSITORY', checkout)
    monkeypatch.setattr(mysql_fixture, 'ROOT', owned)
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
