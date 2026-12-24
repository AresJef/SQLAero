"""Isolated, GIL-disabled reader probes at the Decimal conversion boundary."""

import hashlib
import json
from pathlib import Path
import subprocess
import sys

PRELUDE = r"""from __future__ import annotations
from concurrent.futures import ThreadPoolExecutor
import decimal
from decimal import Decimal as NativeDecimal
import gc
import hashlib
import json
from pathlib import Path
import sys
from threading import Barrier, Event
from typing import Callable

startup = sys._is_gil_enabled()
if startup is not False:
    raise AssertionError()
action: Callable[[str], None] | None = None

class GateDecimal:
    def __new__(cls: type[GateDecimal], value: str) -> NativeDecimal:
        callback = action
        if callback is not None:
            callback(value)
        return NativeDecimal(value)

# Capture the existing supported final-output constructor boundary in this
# isolated interpreter; all normal module state is restored immediately.
decimal.Decimal = GateDecimal
import sqlaero
from sqlaero import _sqlaero
decimal.Decimal = NativeDecimal
imported = sys._is_gil_enabled()
if imported is not False:
    raise AssertionError()
sys.path.insert(0, sys.argv[1])
from tests._support.mysql_env import live
from sqlaero.errors import InterfaceBusyError, InterfaceError, OperationalError, SQLAeroErrorCode

label, case = sys.argv[2:4]

native = Path(_sqlaero.__file__).resolve()
before = hashlib.sha256(native.read_bytes()).hexdigest()
"""

RECEIPT = """
computed = sys._is_gil_enabled()
digest = hashlib.sha256(native.read_bytes()).hexdigest()
if computed is not False:
    raise AssertionError("GIL enabled during reader operation")
if digest != before:
    raise AssertionError("native extension changed during reader operation")
print(json.dumps(dict(label=label, case=case, gil=[startup, imported, computed],
                      native=str(native), sha256=digest, completed=1)))
"""


def check_reader(script: str, label: str, case: str, installed: str) -> None:
    root = str(Path(__file__).resolve().parents[2])
    result = subprocess.run(
        [sys.executable, "-I", "-B", "-c", PRELUDE + script + RECEIPT, root, label, case],
        text=True, capture_output=True, timeout=30,
    )
    if result.returncode != 0:
        raise AssertionError(result.stdout + result.stderr)
    record = json.loads(result.stdout)
    native = Path(installed).resolve()
    if record["case"] != case or record["label"] != label:
        raise AssertionError(("wrong reader case or label", record))
    if type(record["completed"]) is not int or record["completed"] != 1:
        raise AssertionError(("wrong reader completion count", record))
    gil: list[object] = record["gil"]
    if len(gil) != 3 or any(value is not False for value in gil):
        raise AssertionError(("unexpected GIL states", record))
    if record["native"] != str(native):
        raise AssertionError(("wrong native path", record))
    if record["sha256"] != hashlib.sha256(native.read_bytes()).hexdigest():
        raise AssertionError(("wrong native digest", record))
    print(result.stdout.strip())
