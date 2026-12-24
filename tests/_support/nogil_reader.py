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
assert startup is False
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
assert imported is False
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
assert digest == before
print(json.dumps(dict(label=label, case=case, gil=[startup, imported, computed],
                      native=str(native), sha256=digest, completed=1)))
"""


def check_reader(script: str, label: str, case: str, installed: str) -> None:
    root = str(Path(__file__).resolve().parents[2])
    result = subprocess.run(
        [sys.executable, "-I", "-B", "-c", PRELUDE + script + RECEIPT, root, label, case],
        text=True, capture_output=True, timeout=30,
    )
    assert result.returncode == 0, result.stdout + result.stderr
    record = json.loads(result.stdout)
    assert record["case"] == case and record["label"] == label and record["completed"] == 1
    assert len(record["gil"]) == 3 and all(value is False for value in record["gil"])
    assert Path(record["native"]) == Path(installed).resolve()
    assert record["sha256"] == hashlib.sha256(Path(installed).read_bytes()).hexdigest()
    print(result.stdout.strip())
