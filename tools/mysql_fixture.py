"""Prepare or stop SQLAero's isolated, loopback-only MySQL test instances.

This development utility never uses Homebrew services or its default data
directory. Secrets remain in a private temporary directory, outside Git.
"""

from __future__ import annotations

import argparse
from collections.abc import Generator
from contextlib import contextmanager, ExitStack
import json
import os
from pathlib import Path
import secrets
import shutil
import socket as network
import subprocess
import sys
import time
from typing import Any


VERSIONS = {'84': '8.4', '97': '9.7'}
REPOSITORY = Path(__file__).resolve().parents[1]


def contains_directory(parent: Path, path: Path) -> bool:
    """Compare resolved ancestors by identity, including aliases of existing directories."""
    if parent.exists():
        return any(part.exists() and part.samefile(parent) for part in (path, *path.parents))
    return False


def fixture_root() -> Path:
    """Reject unsafe roots before any fixture operation, including diagnostics."""
    configured = os.environ.get('SQLAERO_TEST_MYSQL_ROOT')
    if not configured or not configured.strip():
        raise ValueError('SQLAERO_TEST_MYSQL_ROOT must not be empty')
    root = Path(configured).absolute()
    resolved = check_destination(root, 'SQLAERO_TEST_MYSQL_ROOT')
    if contains_directory(resolved, Path.cwd()) or contains_directory(resolved, REPOSITORY):
        raise ValueError(f'Unsafe SQLAERO_TEST_MYSQL_ROOT: {root}')
    return resolved


def check_destination(path: Path, option: str = '--output') -> Path:
    """Reject writes under protected checkout directories, including aliases."""
    resolved = checked_leaf(path, option)
    for name in ('evidence', 'dist'):
        protected = REPOSITORY / name
        if contains_directory(protected, resolved) or resolved.is_relative_to(protected.resolve()):
            raise ValueError(f'Unsafe {option}: {path}')
        if not protected.exists():
            # The first creation has no inode yet. Probe case handling in this checkout.
            for part in (resolved, *resolved.parents):
                if part.name.casefold() != name or not part.parent.exists() or not part.parent.samefile(REPOSITORY):
                    continue
                probe = REPOSITORY / 'tools'
                if not probe.exists():
                    probe = REPOSITORY
                alias = probe.with_name(probe.name.swapcase())
                if part.name == name or (alias.exists() and alias.samefile(probe)):
                    raise ValueError(f'Unsafe {option}: {path}')
    return resolved


def fixture_ports() -> dict[str, int]:
    """Only preparation needs explicit, distinct loopback ports."""
    ports: dict[str, int] = {}
    for label in VERSIONS:
        name = f'SQLAERO_TEST_MYSQL_PORT_{label}'
        value = os.environ.get(name, '')
        if not value.isascii() or not value.isdecimal() or not 1 <= int(value) <= 65535:
            raise ValueError(f'{name} must be a decimal port in 1..=65535')
        ports[label] = int(value)
    if len(set(ports.values())) != len(ports):
        raise ValueError('SQLAERO_TEST_MYSQL_PORT_84 and SQLAERO_TEST_MYSQL_PORT_97 must differ')
    return ports


def reject_link(path: Path, option: str = 'fixture file') -> None:
    if path.is_symlink() or (path.is_file() and path.stat().st_nlink > 1):
        raise ValueError(f'Linked {option}: {path}')


def checked_leaf(path: Path, option: str) -> Path:
    """Resolve parent aliases and missing/.. without following a final link."""
    # Path drops trailing dots. A trailing .. selects the parent itself.
    path = path.absolute()
    target = path.resolve() if path.name == '..' else path.parent.resolve() / path.name
    reject_link(target, option)
    return target


def ensure_private_root(root: Path) -> None:
    root.mkdir(mode=0o700, exist_ok=True)
    info = root.stat()
    if root.is_symlink() or (os.name == 'posix' and (
            info.st_uid != os.getuid() or info.st_mode & 0o7777 != 0o700)):
        raise RuntimeError('Fixture root must be private (0700) and owned by the current user')


@contextmanager
def operation_lock(root: Path) -> Generator[None, None, None]:
    """Serialize host mutations without reclaiming another process's lock."""
    lock = root / '.fixture.lock'
    try:
        descriptor = os.open(lock, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600)
    except FileExistsError as error:
        raise RuntimeError(f'Fixture operation already locked: {lock}') from error
    try:
        with os.fdopen(descriptor, 'w', encoding='utf-8') as stream:
            json.dump({'pid': os.getpid(), 'owner_repo': str(REPOSITORY)}, stream)
        yield
    finally:
        lock.unlink()


def owned_state(root: Path, label: str) -> dict[str, Any]:
    """Require the original host checkout and private root for mutations."""
    path = root / label / 'state.json'
    reject_link(path.parent)
    reject_link(path)
    if not path.is_file():
        raise RuntimeError(f'Missing fixture state: {path}')
    state: dict[str, Any] = json.loads(path.read_text(encoding='utf-8'))
    if state.get('owner_repo') != str(REPOSITORY) or state.get('root') != str(root):
        raise RuntimeError(f'Fixture ownership mismatch: {path}')
    return state


def program(label: str, name: str) -> Path:
    """Resolve an explicitly provisioned native installation or a Homebrew keg."""
    prefix = os.environ.get(f'SQLAERO_MYSQL_{label}_ROOT')
    if prefix is None:
        brew = shutil.which('brew')
        if brew is None and Path('/opt/homebrew/bin/brew').is_file():
            brew = '/opt/homebrew/bin/brew'
        if brew is None:
            raise RuntimeError(f'Set SQLAERO_MYSQL_{label}_ROOT to the isolated MySQL installation')
        prefix = run([brew, '--prefix', f'mysql@{VERSIONS[label]}']).strip()
    path = Path(prefix) / 'bin' / (name + ('.exe' if os.name == 'nt' else ''))
    if not path.is_file():
        raise RuntimeError(f'Native fixture executable is unavailable: {path}')
    return path


def config_path(path: Path) -> str:
    """Quote one native path for MySQL option-file syntax, including Windows."""
    return '"' + path.as_posix().replace('"', '\\"') + '"'


def redact(text: str) -> str:
    """Remove this fixture's credentials before exporting native diagnostics."""
    try:
        root = fixture_root()
    except (ValueError, OSError, RuntimeError):
        return text
    for label in VERSIONS:
        state_file = root / label / 'state.json'
        if state_file.is_file():
            state: dict[str, Any] = json.loads(state_file.read_text(encoding='utf-8'))
            for name in ('root_password', 'test_password'):
                password = state.get(name)
                if isinstance(password, str) and password:
                    text = text.replace(password, '<redacted>')
    return text


def run(command: list[str], *, data: str | None = None) -> str:
    """Report a native command failure while redacting fixture passwords."""
    result = subprocess.run(command, input=data, text=True, encoding='utf-8',
                            capture_output=True, check=False, timeout=90)
    if result.returncode:
        detail = redact(result.stderr.strip())
        raise RuntimeError(f'{Path(command[0]).name} failed (exit {result.returncode}); '
                           + detail[-2000:])
    return result.stdout


def diagnostics(destination: Path) -> None:
    """Export only known logs, never account state, option files or private keys."""
    root = fixture_root()
    destination = check_destination(destination)
    destination.mkdir(parents=True, exist_ok=True)
    for label in VERSIONS:
        for name in ('initialize.log', 'server.log', 'launcher.log'):
            path = root / label / name
            if path.is_file():
                text = path.read_text(encoding='utf-8', errors='replace')
                output = check_destination(destination / f'mysql-{label}-{name}')
                output.write_text(redact(text), encoding='utf-8')


def write_private(path: Path, content: str) -> None:
    """Write in the private fixture root; POSIX files additionally use mode 0600."""
    path = checked_leaf(path, 'fixture file')
    descriptor = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    with os.fdopen(descriptor, 'w', encoding='utf-8', newline='\n') as output:
        output.write(content)


def openssl_program() -> str:
    """Resolve an already provisioned OpenSSL; never install a fallback tool."""
    selected = os.environ.get('SQLAERO_OPENSSL') or 'openssl'
    executable = shutil.which(selected)
    if executable is None:
        raise RuntimeError('Set SQLAERO_OPENSSL or provide OpenSSL on PATH')
    return str(Path(executable).resolve())


def fixture_entry_exists(path: Path) -> bool:
    """Count dangling links as entries and propagate inspection failures."""
    try:
        path.lstat()
    except FileNotFoundError:
        return False
    return True


def feature_environment(output: Path) -> None:
    """Opt in only this owned fixture to mutable TLS tests in the Actions job."""
    root = fixture_root()
    output = check_destination(output)
    ensure_private_root(root)
    with operation_lock(root):
        for label in VERSIONS:
            directory = root / label
            reject_link(directory)
            if fixture_entry_exists(directory / 'state.json'):
                owned_state(root, label)
                continue
            # CI exports before prepare, so an uninitialized instance is valid.
            remnants = [directory / 'data', directory / 'mysql.pid']
            if os.name == 'posix':
                remnants.append(root / f'{label}.sock')
            for path in remnants:
                if fixture_entry_exists(path):
                    raise RuntimeError(f'Unregistered MySQL fixture entry: {path}')
        openssl = openssl_program()
        with output.open('a', encoding='utf-8') as stream:
            stream.write(f'SQLAERO_OPENSSL={openssl}\n')
            stream.write(f'SQLAERO_TEST_MUTABLE_TLS_ROOT={root}\n')


def certificates(root: Path) -> Path:
    """Create a private CA, server certificate and encrypted client key once."""
    directory = root / 'tls'
    reject_link(directory)
    directory.mkdir(mode=0o700, exist_ok=True)
    if (directory / 'complete').exists():
        return directory
    openssl = openssl_program()
    configuration = directory / 'openssl.cnf'
    write_private(configuration, '[req]\ndistinguished_name=dn\nprompt=no\n'
                  '[dn]\nCN=SQLAero isolated test CA\n'
                  '[ca_extensions]\nbasicConstraints=critical,CA:TRUE\n'
                  'keyUsage=critical,keyCertSign,cRLSign\nsubjectKeyIdentifier=hash\n')
    run([openssl, 'req', '-x509', '-newkey', 'rsa:2048', '-nodes', '-days', '7',
         '-config', str(configuration), '-extensions', 'ca_extensions',
         '-subj', '/CN=SQLAero isolated test CA', '-keyout', str(directory / 'ca-key.pem'),
         '-out', str(directory / 'ca.pem')])
    for name, usage in [('server', 'serverAuth'), ('client', 'clientAuth')]:
        run([openssl, 'req', '-new', '-newkey', 'rsa:2048', '-nodes',
             '-config', str(configuration),
             '-subj', f'/CN=SQLAero {name}', '-keyout', str(directory / f'{name}-key.pem'),
             '-out', str(directory / f'{name}.csr')])
        extensions = directory / f'{name}.ext'
        write_private(extensions, f'basicConstraints=CA:FALSE\nextendedKeyUsage={usage}\n'
                      'keyUsage=digitalSignature,keyEncipherment\n'
                      + ('subjectAltName=DNS:localhost,IP:127.0.0.1\n' if name == 'server' else ''))
        run([openssl, 'x509', '-req', '-in', str(directory / f'{name}.csr'),
             '-CA', str(directory / 'ca.pem'), '-CAkey', str(directory / 'ca-key.pem'),
             '-CAcreateserial', '-days', '7', '-extfile', str(extensions),
             '-out', str(directory / f'{name}.pem')])
    password = directory / 'key-password'
    write_private(password, secrets.token_hex(24))
    run([openssl, 'pkcs8', '-topk8', '-in', str(directory / 'client-key.pem'),
         '-out', str(directory / 'client-key-encrypted.pem'), '-v2', 'aes-256-cbc',
         '-v2prf', 'hmacWithSHA256', '-passout', f'file:{password}'])
    for path in directory.iterdir():
        path.chmod(0o600)
    write_private(directory / 'complete', 'Fixture certificates generated with native OpenSSL.\n')
    return directory


def mysql_command(label: str, account: str = 'root') -> list[str]:
    """Build a client command using the instance's private option file."""
    root = fixture_root()
    state: dict[str, Any] = json.loads((root / label / 'state.json').read_text())
    return [state['mysql'],
            f'--defaults-file={root / label / (account + ".cnf")}',
            '--no-login-paths',
            '--batch', '--raw', '--skip-column-names']


def register_clients(root: Path, clients: dict[str, Path]) -> None:
    """Verify owned administration bridges before replacing prepared clients.

    Only CI preparation calls this operation. The same stored executable is
    subsequently used by existing Rust and Python tests; product code never
    knows whether administration runs on the host or in a client container.
    """
    prepared: list[tuple[Path, dict[str, Any]]] = []
    for label, client in clients.items():
        client = client.resolve(strict=True)
        if not client.is_file() or not client.is_relative_to(root):
            raise RuntimeError('Administration bridge must be a file in the owned fixture root')
        state_path = root / label / 'state.json'
        state = owned_state(root, label)
        identity = run([str(client), '--version']).strip()
        if f'Ver {VERSIONS[label]}.' not in identity:
            raise RuntimeError(f'Unexpected MySQL {label} administration client version')
        state['mysql'] = str(client)
        state['client_identity'] = identity
        prepared.append((state_path, state))
    for state_path, state in prepared:
        write_private(state_path, json.dumps(state))
    for label in clients:
        run(mysql_command(label), data='SELECT 1;')


def ready_endpoint(port: int, unix_socket: Path | None) -> bool:
    """Probe the local transport selected for fixture administration."""
    try:
        if unix_socket is None:
            with network.create_connection(('127.0.0.1', port), timeout=0.2):
                return True
        family: int | None = getattr(network, 'AF_UNIX', None)
        if family is None:
            return False
        with network.socket(family, network.SOCK_STREAM) as probe:
            probe.settimeout(0.2)
            probe.connect(str(unix_socket))
            return True
    except OSError:
        return False


def feature_grants(prefix: str | None, partial_revokes: bool) -> str:
    """Grant only the owned CALL schema and two diagnostic tables, never global CREATE.

    Database-level GRANT names are patterns when partial_revokes is disabled;
    literal underscores must then be escaped even inside identifier quotes.
    """
    if prefix is not None and (not 1 <= len(prefix) <= 32
            or not all(char.isascii() and (char.isalnum() or char == '_') for char in prefix)):
        raise ValueError('SQLAERO_TEST_CALLPROC_PREFIX must contain 1..32 ASCII letters, digits or underscores')
    statements: list[str] = []
    for host in ('localhost', '127.0.0.1'):
        account = f"'sqlaero'@'{host}'"
        if prefix is not None:
            database = prefix + '`database'
            if not partial_revokes:
                database = database.replace('_', r'\_')
            quoted = '`' + database.replace('`', '``') + '`'
            statements.append(f'GRANT CREATE, DROP, CREATE ROUTINE, ALTER ROUTINE, EXECUTE ON {quoted}.* TO {account};')
        for table in ('user_variables_by_thread', 'threads'):
            statements.append(f'GRANT SELECT ON `performance_schema`.`{table}` TO {account};')
    return '\n'.join(statements) + '\n'


def check_inactive(root: Path, label: str, port: int) -> None:
    directory = root / label
    reject_link(directory)
    pidfile = directory / 'mysql.pid'
    if pidfile.exists() or pidfile.is_symlink():
        raise RuntimeError(f'Fixture PID file already present: {pidfile}')
    if os.name == 'posix':
        socket = root / f'{label}.sock'
        limit = 108 if sys.platform.startswith('linux') else 104
        if len(os.fsencode(socket)) >= limit:
            raise ValueError(f'Unix socket path too long: {socket}. Use a shorter private root (mktemp -d).')
        reject_link(socket)
        if ready_endpoint(port, socket):
            raise RuntimeError(f'Fixture socket already active: {socket}')
    # Binding also detects reserved ports that have no listening socket yet.
    with network.socket(network.AF_INET, network.SOCK_STREAM) as probe:
        try:
            probe.bind(('127.0.0.1', port))
        except OSError as error:
            raise RuntimeError(f'Fixture port unavailable: {port}') from error


def rollback(process: subprocess.Popen[bytes], pidfile: Path) -> None:
    """Only signal the child handle we launched, never a PID supplied by disk."""
    if process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=15)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()
    if pidfile.is_file() and pidfile.read_text().strip() == str(process.pid):
        pidfile.unlink()


def prepare(root: Path) -> None:
    """Validate both instances before changing either configuration."""
    ports = fixture_ports()
    for label, port in ports.items():
        check_inactive(root, label, port)
    instances: dict[str, tuple[Path, dict[str, Any]]] = {}
    for label in VERSIONS:
        directory = root / label
        path = directory / 'state.json'
        reject_link(path)
        reject_link(directory / 'data')
        state = owned_state(root, label) if path.exists() else {}
        if not state and (directory / 'data').exists():
            raise RuntimeError(f'Unregistered data directory exists: {directory / "data"}')
        binary = program(label, 'mysqld')
        identity = run([str(binary), '--version']).strip()
        if state and state.get('identity') != identity:
            raise RuntimeError('Fixture executable identity changed; explicit rebuild required')
        state.update(owner_repo=str(REPOSITORY), root=str(root), identity=identity)
        instances[label] = binary, state

    tls = certificates(root)
    with ExitStack() as cleanup:
        result = [launch(root, label, ports[label], tls, binary, state, cleanup)
                  for label, (binary, state) in instances.items()]
        report = json.dumps(result, indent=2)
        write_private(root / 'instances.json', report + '\n')
        print(report)
        cleanup.pop_all()


def launch(root: Path, label: str, port: int, tls: Path, binary: Path,
           state: dict[str, Any], cleanup: ExitStack) -> dict[str, Any]:
    """Initialize, launch and verify one independent native MySQL instance."""
    windows = sys.platform == 'win32'
    version = VERSIONS[label]
    directory = root / label
    directory.mkdir(mode=0o700, exist_ok=True)
    data = directory / 'data'
    state_path = directory / 'state.json'
    fresh = not state_path.exists()
    if fresh:
        state.update(root_password=secrets.token_hex(24), test_password=secrets.token_hex(24))
        run([str(binary), '--no-defaults', '--initialize-insecure', f'--datadir={data}',
             f'--basedir={binary.parent.parent}', f'--log-error={directory / "initialize.log"}'])
        write_private(state_path, json.dumps(state))
    socket = root / f'{label}.sock'
    pidfile = directory / 'mysql.pid'
    config = directory / 'my.cnf'
    write_private(config, '\n'.join([
        '[mysqld]', f'basedir={config_path(binary.parent.parent)}', f'datadir={config_path(data)}',
        'bind-address=127.0.0.1', f'port={port}', f'pid-file={config_path(pidfile)}',
        *([f'socket={config_path(socket)}'] if not windows else []),
        f'log-error={config_path(directory / "server.log")}', 'mysqlx=0', 'skip-name-resolve=ON',
        'max-allowed-packet=64M', 'local-infile=OFF', f'ssl-ca={config_path(tls / "ca.pem")}',
        f'ssl-cert={config_path(tls / "server.pem")}', f'ssl-key={config_path(tls / "server-key.pem")}', '',
    ]))
    bootstrap = directory / 'bootstrap.sql'
    if fresh:
        # Initialize accounts before accepting authenticated clients. This
        # avoids relying on root@localhost matching a TCP loopback address.
        setup = (f"ALTER USER 'root'@'localhost' IDENTIFIED BY '{state['root_password']}';\n"
                 f"CREATE USER 'root'@'127.0.0.1' IDENTIFIED BY '{state['root_password']}';\n"
                 "GRANT ALL ON *.* TO 'root'@'127.0.0.1' WITH GRANT OPTION;\n"
                 'CREATE DATABASE sqlaero_test;\n')
        for host in ('localhost', '127.0.0.1'):
            setup += (f"CREATE USER 'sqlaero'@'{host}' IDENTIFIED BY '{state['test_password']}';\n"
                      f"GRANT ALL ON sqlaero_test.* TO 'sqlaero'@'{host}';\n")
        write_private(bootstrap, setup)
    launcher_log = directory / 'launcher.log'
    reject_link(launcher_log)
    with launcher_log.open('ab') as output:
        # Keep the handle bound to the server, not the Windows restart monitor.
        process = subprocess.Popen([str(binary), f'--defaults-file={config}',
                                    *(['--no-monitor'] if windows else []),
                                    *([f'--init-file={bootstrap.as_posix()}'] if fresh else [])],
                                   stdin=subprocess.DEVNULL, stdout=output, stderr=output,
                                   start_new_session=not windows)
        cleanup.callback(rollback, process, pidfile)
    end = time.monotonic() + 60
    while True:
        if process.poll() is not None or time.monotonic() >= end:
            raise RuntimeError(f'MySQL {version} did not become ready; inspect {directory}')
        listening = ready_endpoint(port, None if windows else socket)
        try:
            content = pidfile.read_bytes()
        except FileNotFoundError:
            content = b''
        digits = content.strip()
        if digits.isdigit():
            if int(digits) == process.pid:
                if listening:
                    break
            elif content.endswith(b'\n') or not str(process.pid).encode().startswith(digits):
                # An unterminated prefix can still be a partial write of our PID.
                raise RuntimeError(f'Unexpected MySQL {version} PID')
        time.sleep(0.1)
    endpoint = (f'protocol=TCP\nhost=127.0.0.1\nport={port}\n'
                f'ssl-mode=VERIFY_IDENTITY\nssl-ca={config_path(tls / "ca.pem")}\n'
                if windows else f'protocol=SOCKET\nsocket={config_path(socket)}\n')
    for account, user, password in [
        ('root', 'root', state['root_password']), ('test', 'sqlaero', state['test_password']),
    ]:
        write_private(directory / f'{account}.cnf', f'[client]\n{endpoint}'
                      f'user={user}\npassword={password}\n')
    state.update({'pid': process.pid, 'mysql': str(program(label, 'mysql')), 'port': str(port),
                  'transport': 'tcp' if windows else 'unix'})
    write_private(state_path, json.dumps(state))
    actual = run(mysql_command(label), data='SELECT VERSION(), @@port, @@datadir, @@socket;').rstrip('\r\n')
    server, actual_port, datadir, actual_socket = actual.split('\t')
    if (not server.startswith(version + '.') or int(actual_port) != port
            or not Path(datadir).is_dir() or not data.samefile(datadir)
            or (not windows and actual_socket != str(socket))):
        raise RuntimeError(f'Unexpected MySQL {version} instance: {actual}')
    partial_revokes = run(mysql_command(label), data='SELECT @@GLOBAL.partial_revokes;').strip()
    if partial_revokes not in ('0', '1'):
        raise RuntimeError('Unexpected partial_revokes value from the owned fixture')
    run(mysql_command(label), data=feature_grants(
        os.environ.get('SQLAERO_TEST_CALLPROC_PREFIX'), partial_revokes == '1'))
    if fresh:
        bootstrap.unlink()
    run(mysql_command(label, 'test'), data='SELECT 1;')
    tcp = mysql_command(label, 'test') + ['--protocol=TCP', '--host=127.0.0.1', f'--port={port}',
                                       '--ssl-mode=VERIFY_IDENTITY', f'--ssl-ca={tls / "ca.pem"}']
    run(tcp, data="SELECT 1; SHOW SESSION STATUS LIKE 'Ssl_version';")
    for name, statement in [('charsets', 'SHOW CHARACTER SET;'), ('collations', 'SHOW COLLATION;')]:
        write_private(directory / f'{name}.tsv', run(mysql_command(label), data=statement))
    return {'line': version, 'identity': state['identity'], 'owner_repo': str(REPOSITORY),
            'root': str(root), 'actual': actual,
            'port': port, 'socket': str(socket), 'tcp_tls_verified': True,
            'unix_verified': not windows, 'pid': process.pid}


def stop(root: Path) -> None:
    """Validate all active instances before sending either shutdown command."""
    active: list[str] = []
    for label in VERSIONS:
        directory = root / label
        pidfile = directory / 'mysql.pid'
        if not pidfile.exists():
            continue
        reject_link(pidfile)
        state = owned_state(root, label)
        config = directory / 'root.cnf'
        reject_link(config)
        if not config.is_file() or state.get('pid') != int(pidfile.read_text()):
            raise RuntimeError(f'Invalid administration config or PID for MySQL {label}')
        active.append(label)
    for label in active:
        shutdown(root / label, label)


def shutdown(directory: Path, label: str) -> None:
    pidfile = directory / 'mysql.pid'
    run([str(program(label, 'mysqladmin')), f'--defaults-file={directory / "root.cnf"}',
         '--no-login-paths', 'shutdown'])
    end = time.monotonic() + 15
    while pidfile.exists() and time.monotonic() < end:
        time.sleep(0.1)
    if pidfile.exists():
        raise RuntimeError(f'MySQL fixture {label} did not stop cleanly')


def main() -> None:
    """Run the explicitly selected fixture operation."""
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument('action', choices=['prepare', 'stop', 'diagnostics', 'clients', 'environment'])
    parser.add_argument('--output', type=Path)
    parser.add_argument('--client84', type=Path)
    parser.add_argument('--client97', type=Path)
    arguments = parser.parse_args()
    if arguments.action == 'diagnostics':
        if arguments.output is None:
            parser.error('diagnostics requires --output')
        diagnostics(arguments.output)
        return
    if arguments.action == 'environment':
        if arguments.output is None:
            parser.error('environment requires --output')
        feature_environment(arguments.output)
        return
    root = fixture_root()
    if arguments.action == 'stop' and not root.exists():
        return
    ensure_private_root(root)
    with operation_lock(root):
        if arguments.action == 'clients':
            if arguments.client84 is None or arguments.client97 is None:
                parser.error('clients requires --client84 and --client97')
            register_clients(root, {'84': arguments.client84, '97': arguments.client97})
        elif arguments.action == 'stop':
            stop(root)
        else:
            prepare(root)


if __name__ == '__main__':
    main()
