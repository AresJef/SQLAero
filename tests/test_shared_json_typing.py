"""The new installed JSON exits retain their real public typing contract."""

from importlib import metadata
from importlib.util import find_spec
import json
from pathlib import Path
import shutil
import subprocess
import sys

import sqlaero


def test_installed_json_exports_and_escape_use_have_precise_types(tmp_path: Path) -> None:
    positive = tmp_path/"json_positive.py"
    positive.write_text('''
from typing import assert_type
from enum import Enum, Flag
from uuid import UUID
from sqlaero import Connection, JSON, json_dumps, sqlfunc
from sqlaero.typing import EscapeInput

wrapped = JSON({"id": 7}, allow_nan=False)
assert_type(wrapped, JSON)
assert_type(sqlfunc.JSON_OBJECT(), sqlfunc.JSON_OBJECT)
assert_type(sqlfunc.JSON_OBJECT("id", wrapped), sqlfunc.JSON_OBJECT)
assert_type(sqlfunc.JSON_VALUE(wrapped, "$.id", on_empty="null",
                               on_error=("default", 0)), sqlfunc.JSON_VALUE)
assert_type(sqlfunc.JSON_SEARCH(wrapped, "one", "x", None, "$.id"), sqlfunc.JSON_SEARCH)
assert_type(wrapped.data, object)
assert_type(wrapped.allow_nan, bool)
assert_type(json_dumps({"id": 7}), bytes)
assert_type(json_dumps(data=[7], allow_nan=False), bytes)
assert_type(JSON(data={"id": 7}), JSON)

def use(connection: Connection) -> None:
    value: EscapeInput = JSON({"id": 7})
    connection.escape(value)
    cursor = connection.cursor()
    cursor.execute("SELECT %s", (value,))
    assert_type(cursor.mogrify("SELECT %s", (value,)), str | list[str])

class Number(Enum):
    ACTUAL = 7
class Permission(Flag):
    READ = 1
    WRITE = 2
def accepted_scalars(connection: Connection) -> None:
    for source in (JSON({"id": 7}), UUID(int=7), Number.ACTUAL, Permission.READ):
        value: EscapeInput = source
        connection.cursor().execute("SELECT %s", value)
''')
    negative = tmp_path/"json_negative.py"
    negative.write_text('''
from sqlaero import JSON, json_dumps, sqlfunc, sqlintv
from sqlaero.typing import EscapeInput
wrapped = JSON({})
sqlfunc.JSON_OBJECT("key")  # error:
sqlfunc.JSON_VALUE(wrapped, "$", on_empty="NULL")  # error:
sqlfunc.JSON_VALUE(wrapped, "$", on_error=("DEFAULT", 1))  # error:
sqlfunc.JSON_VALUE(wrapped, "$", on_empty=("default", []))  # error:
sqlfunc.JSON_SEARCH(wrapped, "one", "x", 1)  # error:
sqlfunc.JSON_ARRAY(sqlintv.DAY(1))  # error:
sqlfunc.JSON_ARRAY([1, 2])  # error:
JSON()  # error:
JSON({}, False)  # error:
JSON({}, allow_nan=1)  # error:
JSON(obj={})  # error:
json_dumps(obj={})  # error:
wrapped.data = {}  # error:
wrapped.allow_nan = False  # error:
json_dumps()  # error:
json_dumps({}, False)  # error:
json_dumps({}, allow_nan="yes")  # error:
class Child(JSON):  # error:
    pass
unsupported: EscapeInput = object()  # error:
''')
    expected = {i for i,line in enumerate(negative.read_text().splitlines()) if "# error:" in line}
    config = tmp_path/"pyrightconfig.json"
    config.write_text(json.dumps({
        "include":[str(positive),str(negative)],
        "extraPaths":[str(Path(sqlaero.__file__).parent.parent)],
        "typeCheckingMode":"strict","pythonVersion": f"{sys.version_info.major}.{sys.version_info.minor}",
    }))
    pyright = shutil.which("pyright")
    assert pyright is not None, "pyright is required for installed typing checks"
    result = subprocess.run(
        [pyright,"--outputjson","--pythonpath",sys.executable,"--project",str(config)],
        capture_output=True,text=True,timeout=30,check=False,
    )
    report = json.loads(result.stdout)
    errors = [x for x in report["generalDiagnostics"] if x["severity"]=="error"]
    assert result.returncode==1 and errors,result.stdout+result.stderr
    assert all(Path(x["file"])==negative for x in errors),result.stdout
    assert {x["range"]["start"]["line"] for x in errors}==expected,result.stdout
    assert report["summary"]["warningCount"]==0,result.stdout


def test_arrow_arrays_and_tables_are_inputs_but_scalars_are_not(tmp_path: Path) -> None:
    try:
        stubs = metadata.distribution("pyarrow-stubs")
    except metadata.PackageNotFoundError:
        typed_arrow = False
    else:
        typed_arrow = find_spec("pyarrow") is not None
        if typed_arrow:
            assert Path(str(stubs.locate_file("pyarrow-stubs/__init__.pyi"))).is_file()

    project = tmp_path / "pyrightconfig.json"
    project.write_text(json.dumps({
        "include": ["arrow.py"],
        "extraPaths": [str(Path(sqlaero.__file__).parent.parent)],
        "typeCheckingMode": "strict",
        "pythonVersion": f"{sys.version_info.major}.{sys.version_info.minor}",
    }))
    sample = tmp_path / "arrow.py"
    source = """from typing import Protocol
from sqlaero import Connection

class Array(Protocol):
    @property
    def type(self) -> object: ...
    @property
    def null_count(self) -> int: ...
    def __len__(self) -> int: ...

class Table(Protocol):
    @property
    def schema(self) -> object: ...
    @property
    def num_rows(self) -> int: ...
    @property
    def num_columns(self) -> int: ...

class Scalar(Protocol):
    @property
    def type(self) -> object: ...
    @property
    def is_valid(self) -> bool: ...
    def as_py(self) -> object: ...

def bind(connection: Connection, array: Array, table: Table, scalar: Scalar) -> None:
    connection.escape(array)
    connection.escape(table)
    connection.escape(scalar)  # error:
"""
    if typed_arrow:
        source += """
import pyarrow as pa

def bind_provider(connection: Connection) -> None:
    connection.escape(pa.array([7]))
    connection.escape(pa.table({"id": [7]}))
    connection.escape(pa.scalar(7))  # error:
"""
    sample.write_text(source, encoding="utf-8")
    result = subprocess.run(
        ["pyright", "--outputjson", "--pythonpath", sys.executable, "--project", str(project)],
        capture_output=True, text=True, timeout=30, check=False,
    )
    report = json.loads(result.stdout)
    assert result.returncode == 1, result.stdout + result.stderr
    expected = [i for i, line in enumerate(source.splitlines()) if "# error:" in line]
    assert len(expected) == (2 if typed_arrow else 1)
    if typed_arrow:
        assert source.splitlines()[expected[-1]].partition("#")[0].strip() == "connection.escape(pa.scalar(7))"
    diagnostics = report["generalDiagnostics"]
    assert all(d["rule"] == "reportArgumentType" and d["severity"] == "error"
               and Path(d["file"]) == sample for d in diagnostics), result.stdout
    assert sorted(d["range"]["start"]["line"] for d in diagnostics) == expected, result.stdout
