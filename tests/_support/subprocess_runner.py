"""Bounded isolated interpreters for cold-start and signal probes."""

from __future__ import annotations

from pathlib import Path
import subprocess
import sys
import textwrap

from tests._native_signal import private_console_options

REPO_ROOT = str(Path(__file__).resolve().parents[2])


def run_with_gil(probe: str) -> None:
    """Run the same publication assertions with a GIL on free-threaded builds."""
    setup = """
import sys
assert getattr(sys, '_is_gil_enabled', lambda: True)()
sys.path.insert(0, sys.argv[1])
"""
    subprocess.run(
        [sys.executable, '-X', 'gil=1', '-I', '-B', '-c', setup + probe, REPO_ROOT],
        check=True, timeout=20, **private_console_options(),
    )


def run_scripted_peer(probe: str) -> None:
    """Bound native lock and wire waits with an independent process deadline."""
    setup = """
import sys
sys.path.insert(0, sys.argv[1])
from tests._support.wire import column, length
from tests._support.loopback import connection as _connection
from tests._support.wire import ok as _ok, request as _request, send as _send
"""
    subprocess.run([sys.executable, '-I', '-B', '-c', setup + probe, REPO_ROOT],
                   check=True, timeout=20, **private_console_options())


def isolated(script: str) -> None:
    prelude = """
import os
import socket
import sqlaero
from sqlaero import _sqlaero as native
info = native._async_runtime_info
"""
    result = subprocess.run(
        [sys.executable, "-I", "-B", "-c", prelude + textwrap.dedent(script)],
        timeout=20, capture_output=True, text=True, check=False, **private_console_options(),
    )
    assert result.returncode == 0, result.stdout + result.stderr
    assert "Exception ignored" not in result.stderr, result.stderr


def isolated_file(path: str, mode: str) -> None:
    result = subprocess.run(
        [sys.executable, "-I", "-B", "-W", "error", path, mode],
        timeout=25, capture_output=True, text=True, **private_console_options(),
    )
    print(result.stdout)
    assert result.returncode == 0 and not result.stderr, result.stdout + result.stderr


def isolated_columnar(label: str, scenario: str) -> None:
    command = """
import sys
sys.path.insert(0, sys.argv[1])
optional = {'pyarrow', 'pandas', 'polars', 'numpy'}
assert optional.isdisjoint(sys.modules)
import sqlaero
assert optional.isdisjoint(sys.modules)
from tests._support.columnar_probe import exercise
exercise(sys.argv[2], sys.argv[3], optional)
"""
    subprocess.run(
        [sys.executable, "-I", "-B", "-c", command, REPO_ROOT, label, scenario],
        check=True, timeout=60, **private_console_options(),
    )


def check_provider_script(script: str, *args: str) -> None:
    result = subprocess.run(
        [sys.executable, "-I", "-B", "-c", textwrap.dedent(script), *args],
        capture_output=True, text=True, timeout=30, **private_console_options(),
    )
    assert result.returncode == 0, result.stdout + result.stderr


def supervised_fork(module: str, probe: str, port: int | None = None) -> None:
    """Keep fork and all descendants in a disposable Unix process group."""
    import os
    import signal

    if sys.platform == "win32":
        raise NotImplementedError("requires fork")
    script = """
import importlib, sys, threading
sys.path.insert(0, sys.argv[1])
probe = getattr(importlib.import_module("tests." + sys.argv[2].split(".")[-1]), sys.argv[3])
assert threading.active_count() == 1
probe(*(int(value) for value in sys.argv[4:]))
"""
    command = [sys.executable, "-I", "-B", "-c", script, REPO_ROOT, module, probe]
    if port is not None:
        command.append(str(port))
    with subprocess.Popen(command, start_new_session=True) as process:
        try:
            assert process.wait(timeout=15) == 0
        finally:
            try:
                os.killpg(process.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
