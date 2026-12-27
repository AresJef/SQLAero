"""The new installed JSON exits retain their real public typing contract."""

import json
from pathlib import Path
import shutil
import subprocess
import sys

import pytest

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
    pa = pytest.importorskip("pyarrow")
    project = tmp_path / "pyrightconfig.json"
    project.write_text(json.dumps({
        "include": ["arrow.py"],
        "extraPaths": [str(Path(sqlaero.__file__).parent.parent)],
        "typeCheckingMode": "strict",
        "pythonVersion": f"{sys.version_info.major}.{sys.version_info.minor}",
    }))
    sample = tmp_path / "arrow.py"
    sample.write_text("""import pyarrow as pa
from sqlaero import Connection

def bind(connection: Connection) -> None:
    connection.escape(pa.array([7]))
    connection.escape(pa.table({"id": [7]}))
    connection.escape(pa.scalar(7))
""")
    result = subprocess.run(
        ["pyright", "--outputjson", "--pythonpath", sys.executable, "--project", str(project)],
        capture_output=True, text=True, timeout=30, check=False,
    )
    report = json.loads(result.stdout)
    assert result.returncode == 1, result.stdout + result.stderr
    diagnostic, = report["generalDiagnostics"]
    assert diagnostic["rule"] == "reportArgumentType", result.stdout
    line = int(diagnostic["range"]["start"]["line"])
    assert sample.read_text().splitlines()[line].strip() == (
        "connection.escape(pa.scalar(7))"
    )
    from importlib import import_module

    project_value = getattr(import_module("sqlaero._sqlaero"), "_escape_projection")
    assert project_value(pa.array([7])) == ("7",)
    assert project_value(pa.table({"id": [7]})) == [("7",)]
    with pytest.raises(TypeError):
        project_value(pa.scalar(7))
    assert sqlaero.json_dumps(pa.array([7])) == b"[7]"
    assert sqlaero.json_dumps(pa.table({"id": [7]})) == b'[{"id":7}]'
    with pytest.raises(TypeError):
        sqlaero.json_dumps(pa.scalar(7))
