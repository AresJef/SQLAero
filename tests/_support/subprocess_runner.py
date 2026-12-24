"""Bounded isolated interpreters for cold-start and signal probes."""

from __future__ import annotations

import json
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
if not getattr(sys, '_is_gil_enabled', lambda: True)():
    raise AssertionError()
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
    if result.returncode != 0:
        raise AssertionError(result.stdout + result.stderr)
    if "Exception ignored" in result.stderr:
        raise AssertionError(result.stderr)


def isolated_file(path: str, mode: str) -> None:
    result = subprocess.run(
        [sys.executable, "-I", "-B", "-W", "error", path, mode],
        timeout=25, capture_output=True, text=True, **private_console_options(),
    )
    print(result.stdout)
    if not (result.returncode == 0 and not result.stderr):
        raise AssertionError(result.stdout + result.stderr)


def isolated_columnar(label: str, scenario: str) -> None:
    command = """
import sys
sys.path.insert(0, sys.argv[1])
optional = {'pyarrow', 'pandas', 'polars', 'numpy'}
if not optional.isdisjoint(sys.modules):
    raise AssertionError()
import sqlaero
if not optional.isdisjoint(sys.modules):
    raise AssertionError()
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
    if result.returncode != 0:
        raise AssertionError(result.stdout + result.stderr)


def supervised_fork(module: str, probe: str, *args: int | str | None) -> None:
    """Keep fork and all descendants in a disposable Unix process group."""
    import os
    import signal

    if sys.platform == "win32":
        raise NotImplementedError("requires fork")
    if None in args:
        raise AssertionError("missing fork probe argument")
    script = """
import importlib, json, sys, threading
sys.path.insert(0, sys.argv[1])
probe = getattr(importlib.import_module("tests." + sys.argv[2].split(".")[-1]), sys.argv[3])
if threading.active_count() != 1:
    raise AssertionError()
probe(*json.loads(sys.argv[4]))
"""
    command = [sys.executable, "-I", "-B", "-c", script, REPO_ROOT, module, probe, json.dumps(args)]
    with subprocess.Popen(command, start_new_session=True) as process:
        try:
            returncode = process.wait(timeout=15)
            if returncode != 0:
                raise AssertionError(f"fork probe {probe} exited with {returncode}")
        finally:
            try:
                os.killpg(process.pid, signal.SIGKILL)
            except ProcessLookupError:
                pass


def native_probe(script: str, *args: str, timeout: int = 30) -> str:
    """Run installed native work with an explicit import and completion handshake."""
    from importlib import import_module

    native = import_module("sqlaero._sqlaero")
    if native.__file__ is None:
        raise AssertionError("missing installed extension path")
    prelude = """
import sys
from pathlib import Path
sys.path.insert(0, sys.argv[1])
native_path, expected_gil = sys.argv[2:4]
del sys.argv[1:4]

def check_gil(stage):
    if str(sys._is_gil_enabled()) != expected_gil:
        raise AssertionError(stage)

check_gil("startup")
def check_import():
    from sqlaero import _sqlaero
    if str(Path(_sqlaero.__file__).resolve()) != native_path:
        raise AssertionError(_sqlaero.__file__)
    check_gil("import")
"""
    receipt = """
check_gil("completed")
print("NATIVE_PROBE_COMPLETE")
"""
    result = subprocess.run(
        # Standard input also accommodates large fault-injection payloads.
        [sys.executable, "-I", "-B", "-", REPO_ROOT, str(Path(native.__file__).resolve()),
         str(getattr(sys, "_is_gil_enabled")()), *args],
        input=prelude + script + receipt, encoding="utf-8", capture_output=True,
        timeout=timeout, **private_console_options(),
    )
    lines = result.stdout.splitlines()
    if result.returncode != 0 or not lines or lines[-1] != "NATIVE_PROBE_COMPLETE":
        raise AssertionError((result.returncode, result.stdout, result.stderr))
    return "\n".join(lines[:-1])
