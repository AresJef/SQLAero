"""Validate public installed declarations against actual native boundaries."""

# Private import is used only to verify public identity-preserving re-exports.
# pyright: reportPrivateUsage=false

import ast
import asyncio
import builtins
import pickle
import re
from textwrap import dedent
from importlib import metadata
import inspect
import json
from collections import Counter
from collections.abc import Callable
from pathlib import Path
import subprocess
import sys
import tomllib
from typing import Any, cast

import pytest

import sqlaero
from sqlaero import Connection, Cursor, error_codes, errors, retry, sqlfunc, sqlintv, sqltype


PYTHON_VERSION = f"{sys.version_info.major}.{sys.version_info.minor}"
COLUMNAR_EXPORTS = (
    "ArrowCursor", "SSArrowCursor", "PandasCursor", "SSPandasCursor",
    "PolarsCursor", "SSPolarsCursor", "Geometry", "Vector",
)


def test_public_stub_modules_export_the_same_native_identities() -> None:
    from sqlaero import _sqlaero
    from sqlaero import errors
    from sqlaero.error_codes import MySQLErrorCode, SQLAeroErrorCode

    package = Path(sqlaero.__file__).parent
    assert (package / '__init__.pyi').is_file()
    assert (package / 'errors.pyi').is_file()
    assert (package / '_sql_roles.pyi').is_file()
    from sqlaero import typing as public_typing

    assert set(public_typing.__all__) == {
        "EscapeInput", "PathInput", "ErrorTypesInput", "ErrorCodesInput",
        "ArrowCursorSelector", "PandasCursorSelector", "PolarsCursorSelector",
    }
    assert errors.MySQLErrorCode is MySQLErrorCode is _sqlaero.MySQLErrorCode
    assert errors.SQLAeroErrorCode is SQLAeroErrorCode is _sqlaero.SQLAeroErrorCode
    for name in COLUMNAR_EXPORTS:
        assert sqlaero.__all__.count(name) == 1
        assert getattr(sqlaero, name) is getattr(_sqlaero, name)
    for name in ("_ArrowStreamExport", "RecordBatchReader", "__arrow_c_stream__"):
        assert name not in sqlaero.__all__
        assert not hasattr(sqlaero, name)
        assert not hasattr(_sqlaero, name)
    assert sqlaero.Connection is _sqlaero.Connection
    assert sqlaero.CustomEscape is _sqlaero.CustomEscape
    assert len(sqlintv.__all__) == len(set(sqlintv.__all__)) == 20
    assert len({getattr(sqltype, name) for name in sqltype.__all__}) == 21


@pytest.mark.parametrize(("name", "result"), [("connect", "Connection"), ("aconnect", "_AsyncAcquire")])
def test_connect_stub_matches_native_signature(name: str, result: str) -> None:
    stub = Path(sqlaero.__file__).with_name("_sqlaero.pyi")
    positional, function = [
        node for node in ast.parse(stub.read_text(encoding="utf-8")).body
        if isinstance(node, ast.FunctionDef) and node.name == name
    ]
    for overload in (positional, function):
        assert [ast.unparse(item) for item in overload.decorator_list] == ["overload"]
        assert overload.returns and ast.unparse(overload.returns) == result
    first = positional.args
    assert not (first.args or first.kwonlyargs or first.vararg or first.kwarg or first.defaults)
    (option,) = first.posonlyargs
    assert option.arg == "options" and option.annotation and ast.unparse(option.annotation) == "ConnectOptions"
    args = function.args
    assert not (args.posonlyargs or args.args or args.vararg or args.kwarg)
    parameters = [
        inspect.Parameter(arg.arg, inspect.Parameter.KEYWORD_ONLY,
                          default=inspect.Parameter.empty if default is None else ast.literal_eval(default))
        for arg, default in zip(args.kwonlyargs, args.kw_defaults, strict=True)
    ]
    # Signature equality alone disregards the order of keyword-only parameters.
    runtime = list(inspect.signature(getattr(sqlaero, name)).parameters.values())
    assert parameters[0] == inspect.Parameter("user", inspect.Parameter.KEYWORD_ONLY)
    parameters[0] = parameters[0].replace(default=...)
    parameters.insert(0, inspect.Parameter("options", inspect.Parameter.POSITIONAL_ONLY, default=...))
    assert parameters == runtime
    assert [type(p.default) for p in parameters] == [type(p.default) for p in runtime]


def test_public_imports_leave_optional_providers_unloaded() -> None:
    subprocess.run([sys.executable, "-I", "-B", "-c", """
import sys
import sqlaero
import sqlaero.typing
assert not {"pyarrow", "pandas", "polars", "numpy"}.intersection(sys.modules)
"""], check=True, timeout=30)


def test_columnar_selector_protocol(tmp_path: Path) -> None:
    """Check the three selector families without optional provider imports."""
    cursors = ("ArrowCursor", "PandasCursor", "PolarsCursor")
    for cursor in cursors:
        write_selector_cases(
            tmp_path, cursor, selector_import=f"from sqlaero.typing import {cursor}Selector",
            selector="selector", parameter=f"selector: {cursor}Selector",
        )
    check_selectors(tmp_path, cursors)


@pytest.mark.optional_provider
@pytest.mark.parametrize(("provider", "selector", "cursor"), [
    ("pyarrow", "Table", "ArrowCursor"),
    ("pandas", "DataFrame", "PandasCursor"),
    ("polars", "DataFrame", "PolarsCursor"),
])
def test_installed_columnar_selector(
    tmp_path: Path, provider: str, selector: str, cursor: str,
) -> None:
    module = pytest.importorskip(provider)
    typed = True
    if provider == "pyarrow":
        from sqlaero import _sqlaero

        array = module.array([7])
        records = module.table({"id": [7]})
        scalar = module.scalar(7)
        assert _sqlaero._escape_projection(array) == ("7",)
        assert _sqlaero._escape_projection(records) == [("7",)]
        assert sqlaero.json_dumps(array) == b"[7]"
        assert sqlaero.json_dumps(records) == b'[{"id":7}]'
        with pytest.raises(TypeError):
            _sqlaero._escape_projection(scalar)
        with pytest.raises(TypeError):
            sqlaero.json_dumps(scalar)
        table = getattr(module, selector)
        for method in ("combine_chunks", "to_batches"):
            assert callable(getattr(table, method)), method
        for method in ("to_records", "itertuples", "get_columns", "iter_rows"):
            assert not hasattr(table, method), method
        # PyArrow's Cython Table is Unknown without its separate stubs.
        # The independent protocol cases above always run in that environment.
        try:
            metadata.version("pyarrow-stubs")
        except metadata.PackageNotFoundError:
            typed = False
    if typed:
        write_selector_cases(
            tmp_path, cursor, selector_import=f"import {provider} as provider",
            selector=f"provider.{selector}",
        )
        check_selectors(tmp_path, (cursor,))


def write_selector_cases(
    tmp_path: Path, cursor: str, *, selector_import: str, selector: str, parameter: str = "",
) -> None:
    template = Path(__file__).with_name("typechecking") / "columnar_provider.py.txt"
    consumer = template.read_text(encoding="utf-8").format(
        selector_import=selector_import, selector=selector, cursor=cursor,
        parameter=f", {parameter}" if parameter else "",
    )
    (tmp_path / f"{cursor}_provider.py").write_text(consumer, encoding="utf-8")
    other_selectors = [
        name + "Selector" for name in COLUMNAR_EXPORTS
        if name.endswith("Cursor") and not name.startswith("SS") and name != cursor
    ]
    negative = [
        selector_import,
        "from sqlaero.typing import " + ", ".join(other_selectors),
        f"def reject({parameter}) -> None:",
        *(f"    _wrong_{name}: {name} = {selector}" for name in other_selectors),
    ]
    (tmp_path / f"{cursor}_negative.py").write_text("\n".join(negative), encoding="utf-8")


def check_selectors(tmp_path: Path, cursors: tuple[str, ...]) -> None:
    configuration = tmp_path / "pyrightconfig.json"
    configuration.write_text(json.dumps({
        "include": ["*.py"], "typeCheckingMode": "strict", "pythonVersion": PYTHON_VERSION,
        "extraPaths": [str(Path(sqlaero.__file__).parent.parent)],
    }))
    result = subprocess.run(
        ["pyright", "--outputjson", "--pythonpath", sys.executable, "--project", str(configuration)],
        text=True, capture_output=True, timeout=30, check=False,
    )
    report: dict[str, Any] = json.loads(result.stdout)
    diagnostics = report["generalDiagnostics"]
    assert result.returncode == 1 and len(diagnostics) == 2 * len(cursors), result.stdout + result.stderr
    assert all(entry["rule"] == "reportAssignmentType" for entry in diagnostics), result.stdout
    actual = {(Path(entry["file"]).name, entry["range"]["start"]["line"]) for entry in diagnostics}
    assert actual == {(f"{cursor}_negative.py", line) for cursor in cursors for line in (3, 4)}, result.stdout


def test_installed_sqlfunc_stub_matches_runtime_aliases() -> None:
    stub = Path(sqlfunc.__file__).with_suffix('.pyi')
    declarations = ast.parse(stub.read_text(encoding='utf-8'), filename=str(stub)).body
    aliases = [
        node.name for node in declarations
        if isinstance(node, (ast.ClassDef, ast.FunctionDef, ast.AsyncFunctionDef))
        and not node.name.startswith('_')
    ]
    assert len(set(aliases)) == len(aliases) == len(sqlfunc.__all__) == 411
    assert set(aliases) == set(sqlfunc.__all__)

    # Native intervals share the renderer. Only this edge is absent in the stubs.
    bases = {node.name: node.bases for node in installed_tree("_sqlaero.pyi").body
             if isinstance(node, ast.ClassDef)}
    assert bases["_SQLFunction"] == bases["_SQLInterval"] == []
    interval_base = sqlintv.DAY.__base__
    assert interval_base is not None and interval_base.__base__ is sqlfunc.ABS.__base__
    for module, base in ((sqlfunc, "_SQLFunction"), (sqlintv, "_SQLInterval")):
        tree = installed_tree(f"{module.__name__.split('.')[-1]}.pyi")
        classes = {node.name: node for node in tree.body if isinstance(node, ast.ClassDef)}
        assert set(classes) == set(module.__all__)
        for name, node in classes.items():
            assert [ast.unparse(item) for item in node.bases] == [base]
            assert getattr(module, name).__base__.__name__ == base


@pytest.mark.parametrize('module', [retry, error_codes], ids=['retry', 'error_codes'])
def test_installed_stub_declares_runtime_all(module: Any) -> None:
    stub = Path(module.__file__).with_suffix('.pyi')
    declarations = ast.parse(stub.read_text(encoding='utf-8'), filename=str(stub)).body
    (export_list,) = [
        node for node in declarations
        if isinstance(node, ast.AnnAssign) and isinstance(node.target, ast.Name)
        and node.target.id == '__all__'
    ]
    assert ast.unparse(export_list.annotation) == 'list[str]'
    assert export_list.value is not None
    assert ast.literal_eval(export_list.value) == module.__all__


def write_construction_cases(tmp_path: Path) -> set[int]:
    """Use the real Pyright executable, not string checks on the stub source."""
    positive = '''# pyright: reportPrivateUsage=false
from typing import Literal, assert_type
from sqlaero import connect, Connection, Cursor, DictCursor, SSCursor, SSDictCursor, Columns, ColumnInfo, SSL, Compression, TLSInfo, TLSCertificate, _sqlaero
from sqlaero.errors import SQLAeroError, ErrorInfo, OperationalError, MySQLErrorCode
from sqlaero.retry import Retry, RetryRule, retry
connection = connect(user="type check only", ssl=SSL())
assert_type(connection, Connection)
assert_type(connection.tls_info, TLSInfo | None)
info = connection.tls_info
if info is not None:
    assert_type(info.mode, Literal["REQUIRED", "VERIFY_CA", "VERIFY_IDENTITY"])
    assert_type(info.version, Literal["TLSv1.2", "TLSv1.3"])
    assert_type(info.peer_certificates, tuple[TLSCertificate, ...])
assert_type(Compression(algorithms="zstd").zstd_compression_level, int | None)
assert_type(connection.cursor(dict), DictCursor)
assert_type(connection.cursor(Cursor, streaming=True), SSCursor)
assert_type(connection.cursor(SSDictCursor, streaming=False), DictCursor)
assert_type(connection.cursor(dict, streaming=True, prepared=True), SSDictCursor)
assert_type(_sqlaero._decode_binary_field(8, b"\\x01" * 8, decimals=0), object)
cursor = connection.cursor()
cursor.execute("SELECT %s", {"one": 1})
cursor.execute("SELECT %s", range(3), many=True)
assert_type(cursor, Cursor)
assert_type(cursor.columns, Columns)
assert_type(cursor.columns[0], ColumnInfo)
assert_type(SQLAeroError().error_info, ErrorInfo)
assert_type(SQLAeroError().args, tuple[str] | tuple[()])
assert_type(Compression(), Compression)
assert_type(SQLAeroError(code=MySQLErrorCode.ER_NON_UNIQ_ERROR).code, int | None)
for attempt in Retry(RetryRule(error_types=OperationalError)):
    with attempt:
        pass
@retry(RetryRule(error_types=OperationalError))
def decorated(value: int, *, enabled: bool = True) -> str:
    return str(value) if enabled else "disabled"
assert_type(decorated(1, enabled=True), str)
class ApplicationError(SQLAeroError):
    pass
'''
    imports = [
        'from sqlaero import ' + ', '.join(COLUMNAR_EXPORTS),
        'from sqlaero import Connection, Cursor, DictCursor, SSCursor, SSDictCursor, Columns, ColumnInfo, SSL, Compression, TLSInfo, TLSCertificate, PoolStats',
        'from sqlaero.errors import ErrorInfo',
        'from sqlaero.retry import Retry, RetryRule, RetryAttempt',
    ]
    constructors = [*COLUMNAR_EXPORTS, 'Connection', 'Cursor', 'DictCursor', 'SSCursor', 'SSDictCursor',
                    'Columns', 'ColumnInfo', 'TLSInfo', 'TLSCertificate', 'ErrorInfo', 'RetryAttempt']
    final_classes = ['SSL', 'Compression', *constructors, 'Retry', 'RetryRule']
    from typechecking.pool import READ_ONLY_CASE

    negative = imports + [f'{name}()' for name in constructors]
    negative += [f'class Invalid{name}({name}): pass' for name in final_classes]
    negative += ["Retry()", READ_ONLY_CASE]
    (tmp_path / 'construction_positive.py').write_text(positive)
    sample = Path(__file__).with_name('typechecking') / 'columnar_positive.py'
    (tmp_path / 'columnar.py').write_text(sample.read_text(encoding='utf-8'))
    (tmp_path / 'construction_negative.py').write_text('\n'.join(negative) + '\n')
    count = len(constructors) + len(final_classes) + 2
    return set(range(len(imports), len(imports) + count))


def write_escape_cases(tmp_path: Path) -> None:
    """Check the installed stub, including an environment without provider imports."""
    (tmp_path / "escape_positive.py").write_text('''from datetime import datetime
from decimal import Decimal
from sqlaero import Cursor
def accepted(cursor: Cursor, integers: list[int], mapping: dict[str, int]) -> None:
    cursor.execute("SELECT %s", None)
    cursor.execute("SELECT %s", 1)
    cursor.execute("SELECT %s", "text")
    cursor.execute("SELECT %s", b"binary")
    cursor.execute("SELECT %s", Decimal("1.2"))
    cursor.execute("SELECT %s", datetime(2024, 1, 1))
    count: int = cursor.load_local("LOAD DATA LOCAL INFILE %s INTO TABLE t", b"", ("label",))
    assert count >= 0
    cursor.execute("SELECT %s", integers)
    cursor.execute("SELECT %s", mapping)
    cursor.execute("SELECT %s", mapping.items())
    cursor.execute("SELECT %s", range(3), many=True)
''')
    (tmp_path / "escape_negative.py").write_text('''from sqlaero import Cursor
class Unsupported: pass
def rejected(cursor: Cursor) -> None:
    cursor.execute("SELECT %s", bytearray(b"x"))
    cursor.execute("SELECT %s", memoryview(b"x"))
    cursor.execute("SELECT %s", Unsupported())
''')


def write_json_cases(tmp_path: Path) -> set[int]:
    descriptors = {
        "FLOAT": "FLOAT(10)",
        "DOUBLE": "DOUBLE()",
        "DECIMAL": "DECIMAL(10, 2)",
        "SIGNED": "SIGNED()",
        "UNSIGNED": "UNSIGNED()",
        "DATE": "DATE()",
        "TIME": "TIME(6)",
        "DATETIME": "DATETIME(6)",
        "YEAR": "YEAR()",
        "CHAR": "CHAR(5)",
    }
    targets = [*descriptors, *descriptors.values(), "JSON"]
    positive = [
        "from sqlaero import sqlfunc, sqltype",
        'sqlfunc.JSON_VALUE("{}", "$.price", on_empty=("default", None))',
        'sqlfunc.JSON_VALUE("{}", "$.price", returning=None)',
        *(f'sqlfunc.JSON_VALUE("{{}}", "$.price", returning=sqltype.{target})' for target in targets),
        'sqlfunc.CAST("POINT(1 2)", sqltype.POINT)',
        'sqlfunc.CONVERT("text", sqltype.BINARY)',
        'sqlfunc.CONVERT("text", using="utf8mb4")',
        'sqlfunc.CAST("date", sqltype.DATETIME, at_utc=True)',
        'sqlfunc.COUNT(1, 2, distinct=True)',
        'sqlfunc.LAG(1, 2, None)',
        'sqlfunc.REGEXP_REPLACE("x", "x", "y", 1, 2, "c")',
        'sqlfunc.NOW(None)',
        'sqltype.DECIMAL(12, 3)',
    ]
    negative = [
        "from sqlaero import sqlfunc, sqltype",
        'sqlfunc.JSON_VALUE("{}", "$.price", returning=sqltype.POINT)',
        'sqlfunc.JSON_VALUE("{}", "$.price", returning=sqltype.BINARY(4))',
        'sqlfunc.JSON_VALUE("{}", "$.price", returning=sqltype.JSON({}))',
        'sqlfunc.JSON_VALUE("{}", 3)',
    ]
    for name, lines in (("json_positive.py", positive), ("json_negative.py", negative)):
        (tmp_path / name).write_text("\n".join(lines) + "\n", encoding="utf-8")

    return set(range(1, len(negative)))


def test_installed_consumer_contracts(tmp_path: Path, record_property: Callable[[str, object], None]) -> None:
    construction = write_construction_cases(tmp_path)
    write_escape_cases(tmp_path)
    json_lines = write_json_cases(tmp_path)
    samples = Path(__file__).with_name("typechecking")
    for name in ("async_positive.py", "async_negative.py", "entry_positive.py", "entry_negative.py"):
        source = samples / (name + ".txt" if "negative" in name else name)
        (tmp_path / name).write_bytes(source.read_bytes())
    entry_source = (tmp_path / "entry_negative.py").read_text(encoding="utf-8")
    entry_lines = {i for i, line in enumerate(entry_source.splitlines()) if "# error:" in line}
    assert entry_lines
    async_source = (tmp_path / "async_negative.py").read_text(encoding="utf-8")
    async_rules = Counter(
        (index, rule)
        for index, line in enumerate(async_source.splitlines())
        for rule in line.partition("# reject ")[2].split()
    )
    assert async_rules
    actual_rules: Counter[tuple[int, str]] = Counter()

    configuration = tmp_path / "pyrightconfig.json"
    configuration.write_text(json.dumps({
        "include": sorted(path.name for path in tmp_path.glob("*.py")),
        "typeCheckingMode": "strict", "pythonVersion": PYTHON_VERSION,
        "extraPaths": [str(Path(sqlaero.__file__).parent.parent)],
    }), encoding="utf-8")
    result = subprocess.run(
        ["pyright", "--outputjson", "--pythonpath", sys.executable, "--project", str(configuration)],
        text=True, capture_output=True, timeout=45, check=False,
    )
    record_property("f4_installed_stub", str(Path(sqlaero.__file__).with_name("sqlfunc.pyi")))
    record_property("f4_pyright_report", result.stdout)
    assert result.returncode == 1, result.stdout + result.stderr
    expected = {
        "entry_negative.py": entry_lines,
        "construction_negative.py": construction,
        "escape_negative.py": {3, 4, 5},
        "json_negative.py": json_lines,
        "async_negative.py": {index for index, _ in async_rules},
    }
    observed: dict[str, list[int]] = {name: [] for name in expected}
    entry_rules: Counter[tuple[int, str]] = Counter()
    for entry in json.loads(result.stdout)["generalDiagnostics"]:
        name = Path(entry["file"]).name
        assert name in expected and entry["severity"] == "error", result.stdout
        if name == "entry_negative.py":
            entry_rules[entry["range"]["start"]["line"] + 1, entry["rule"]] += 1
            assert entry["rule"] in {"reportArgumentType", "reportCallIssue"}, entry
        if name == "json_negative.py":
            assert entry["rule"] == "reportArgumentType", result.stdout
        line = entry["range"]["start"]["line"]
        if name == "async_negative.py":
            actual_rules[line, entry["rule"]] += 1
        observed[name].append(line)
    assert actual_rules == async_rules
    for name, lines in expected.items():
        assert set(observed[name]) == lines, (entry_rules if name == "entry_negative.py" else result.stdout)
        if name not in ("async_negative.py", "entry_negative.py"):
            assert len(observed[name]) == len(lines), result.stdout


def test_installed_json_value_returning_matches_the_runtime_targets() -> None:
    for target in (sqltype.FLOAT, sqltype.DOUBLE, sqltype.DECIMAL(10, 2), sqltype.SIGNED,
                   sqltype.UNSIGNED, sqltype.DATE, sqltype.TIME(6), sqltype.DATETIME(6),
                   sqltype.YEAR, sqltype.CHAR(5), sqltype.JSON):
        assert type(sqlfunc.JSON_VALUE("{}", "$.price", returning=target)) is sqlfunc.JSON_VALUE
    for target in (sqltype.POINT, sqltype.BINARY(4), sqltype.JSON({})):
        with pytest.raises((ValueError, TypeError), match="JSON_VALUE RETURNING|JSON"):
            sqlfunc.JSON_VALUE("{}", "$.price", returning=target)  # type: ignore[arg-type]
    with pytest.raises(TypeError):
        sqlfunc.JSON_VALUE("{}", 3)  # type: ignore[arg-type]


def test_decode_and_close_docs_explain_both_values_and_deadline_boundaries() -> None:
    options = ('decode_geometry', 'decode_vector', 'decode_json', 'decode_set', 'decode_bit', 'use_decimal',
               'use_timedelta', 'decode_text_strict', 'decode_date_strict')
    for cls in (Connection, Cursor):
        for name in options:
            doc = inspect.getdoc(getattr(cls, name)) or ''
            assert all(word in doc for word in ('True', 'False', 'Default', 'bool', 'close')), (cls, name, doc)
    close = inspect.getdoc(Connection.close) or ''
    assert all(word in close for word in ('None', 'read_timeout', 'write_timeout',
                                          'operation_timeout', 'cleanup', 'budget')), close


@pytest.mark.optional_provider
def test_installed_escape_alias_accepts_typed_numpy_and_pandas_families(tmp_path: Path) -> None:
    """Use real provider stubs, including the distinct NA and NaT singleton types."""
    pytest.importorskip("numpy")
    pytest.importorskip("pandas")
    (tmp_path / "providers.py").write_text('''# pyright: reportUnknownMemberType=false, reportUnknownArgumentType=false, reportUnknownVariableType=false
from typing import assert_type
import numpy as np
import pandas as pd
from pandas._libs.missing import NAType
from pandas._libs.tslibs.nattype import NaTType
from sqlaero import Cursor
assert_type(pd.NA, NAType)
assert_type(pd.NaT, NaTType)
def accepted(cursor: Cursor) -> None:
    cursor.execute("SELECT %s", np.int64(7))
    cursor.execute("SELECT %s", np.float16(0.1))
    cursor.execute("SELECT %s", np.datetime64("2024-01-01"))
    cursor.execute("SELECT %s", np.timedelta64(1, "s"))
    cursor.execute("SELECT %s", np.str_("x"))
    cursor.execute("SELECT %s", np.bytes_(b"x"))
    cursor.execute("SELECT %s", np.array([1, 2]))
    cursor.execute("SELECT %s", np.rec.array([(1,)], dtype=[("v", "i8")])[0])
    cursor.execute("SELECT %s", pd.Series([1, None], dtype="Int64"))
    cursor.execute("SELECT %s", pd.DataFrame({"v": [1, 2]}))
    cursor.execute("SELECT %s", pd.array([1, None], dtype="Int64"))
    cursor.execute("SELECT %s", pd.array([True, None], dtype="boolean"))
    cursor.execute("SELECT %s", pd.array(["a", None], dtype="string"))
    cursor.execute("SELECT %s", pd.Categorical(["a", None]))
    cursor.execute("SELECT %s", pd.Index([1, 2]))
    cursor.execute("SELECT %s", pd.DatetimeIndex(["2024-01-01"]))
    cursor.execute("SELECT %s", pd.TimedeltaIndex(["1 day"]))
    cursor.execute("SELECT %s", pd.NA)
    cursor.execute("SELECT %s", pd.NaT)
''')
    configuration = tmp_path / "pyrightconfig.json"
    configuration.write_text(json.dumps({
        "include": ["providers.py"], "typeCheckingMode": "strict",
        "pythonVersion": PYTHON_VERSION,
        "extraPaths": [str(Path(sqlaero.__file__).parent.parent)],
    }))
    result = subprocess.run(
        ["pyright", "--outputjson", "--pythonpath", sys.executable, "--project", str(configuration)],
        text=True, capture_output=True, timeout=30, check=False,
    )
    report: dict[str, Any] = json.loads(result.stdout)
    assert result.returncode == 0 and report["summary"]["errorCount"] == 0, result.stdout + result.stderr


def test_columnar_docs_match_installed_stub() -> None:
    stub = Path(sqlaero.__file__).with_name("_sqlaero.pyi")
    tree = ast.parse(stub.read_text(encoding="utf-8"))
    classes = {node.name: node for node in tree.body if isinstance(node, ast.ClassDef)}

    def check(runtime: Any, node: ast.ClassDef | ast.FunctionDef, *phrases: str) -> None:
        core = {
            "Connection": ("buffered Cursor", "independent"),
            "cursor": ("Selection", "streaming", "prepared"),
            "transaction": ("transaction", "streaming", "prepared"),
            "close": ("COM_QUIT", "cleanup", "budget"),
            "result_memory_limit": ("construction peak", "RowBatch"),
            "total_result_memory_limit": ("construction peak", "RowBatch"),
            "call_output_params": ("row decoding", "NumPy", "VECTOR"),
            "decode_json": ("JSON", "reject decode_json=True"),
            "decode_geometry": ("Geometry", "struct"),
            "decode_vector": ("NumPy", "list<float32>"),
            "decode_set": ("SET", "tuples", "lists"),
            "decode_bit": ("BIT", "unsigned big-endian"),
            "use_decimal": ("Decimal", "floating-point"),
            "use_timedelta": ("datetime.time", "time64[us]", "Polars"),
            "decode_text_strict": ("surrogateescape", "rows"),
            "decode_date_strict": ("invalid dates", "str"),
        }
        if node.name.endswith("Cursor"):
            assert_summary(runtime, phrases[0], "decode_json=False", "strict", "10_000")
        else:
            assert_summary(runtime, *core[node.name])
        expected = " ".join((ast.get_docstring(node) or "").split())
        for phrase in phrases:
            assert phrase in expected, (node.name, phrase)

    for cls in (sqlaero.Geometry, sqlaero.Vector):
        declaration = classes[cls.__name__]
        if cls is sqlaero.Vector:
            vector_doc = ast.get_docstring(declaration) or ""
            assert (inspect.getdoc(cls) or "").split("\n\n")[0] == vector_doc.split("\n\n")[0]
            check_details(declaration, "float32", "exact built-in list or tuple", "little-endian", "NumPy")
            raises = vector_doc.partition("\n\nRaises:\n")[2]
            assert "TypeError:" in raises and "ValueError:" in raises
        for member in declaration.body:
            if isinstance(member, ast.FunctionDef) and (
                cls is sqlaero.Vector or member.name in ("from_wkb", "from_raw")
            ):
                expected = ast.get_docstring(member) or ""
                summary, _, raises = expected.partition("\n\nRaises:\n")
                runtime_doc = inspect.getdoc(getattr(cls, member.name)) or ""
                assert summary and runtime_doc.splitlines()[0] == summary.splitlines()[0], member.name
                if member.name in ("from_wkb", "from_raw"):
                    assert runtime_doc.splitlines()[:2] == summary.splitlines()[:2]
                    check_details(member, "SRID", "two-dimensional OGC WKB", "byte order")
                if member.name in ("from_bytes", "from_raw", "from_wkb", "to_numpy"):
                    if member.name == "to_numpy":
                        assert "ImportError:" in raises and "ModuleNotFoundError:" in raises
                    else:
                        assert "TypeError:" in raises and "ValueError:" in raises

    check(Connection, classes["Connection"], "buffered Cursor reads retain independent local ownership")
    for backend, output in (("Arrow", "pyarrow.Table"), ("Pandas", "pandas.DataFrame"),
                            ("Polars", "polars.DataFrame")):
        for prefix, mode in (("", "Buffered"), ("SS", "Streaming")):
            name = f"{prefix}{backend}Cursor"
            provider = ("Requires pyarrow at runtime", "Arrow-backed dtypes") if backend == "Pandas" else ()
            check(getattr(sqlaero, name), classes[name], f"{mode} {output}", "decode_json=False",
                  "Text and calendar dates are always strict", "row fallback options", *provider)
    selector = "exact already imported pyarrow.Table, pandas.DataFrame or polars.DataFrame class"
    vector_out = ("Even for a columnar CALL, call_output_params uses row decoding",
                  "requires NumPy on first access to a native VECTOR output with decode_vector=True")
    options = {
        "decode_json": ("reject decode_json=True", "before sending SQL", "decode_json=False"),
        "decode_set": ("tuple[str, ...]", "ordered list[str]", "list<utf8>",
                       "An empty raw SET field yields () in rows or [] in columns",
                       "Only comma-delimited empty members are preserved"),
        "decode_bit": ("unsigned big-endian integers", "int in rows, uint64 in columnar output", "never bool"),
        "use_decimal": ("decimal.Decimal values in rows", "Decimal128 up to precision 38 or Decimal256 up to 76",
                        "Polars cannot represent Decimal256", "float in rows, float64 in columns"),
        "decode_geometry": ("read-only Geometry in rows", "Arrow struct<srid: uint32, wkb: binary>"),
        "decode_vector": ("read-only 1D numpy.ndarray[float32] in rows",
                          "Arrow list<float32> without requiring NumPy", *vector_out),
        "decode_text_strict": ("surrogateescape", "valid UTF-8", "CAST(... AS BINARY)"),
        "decode_date_strict": ("row cursors return str", "without string fallback", "CAST(... AS BINARY)"),
        "use_timedelta": ("datetime.time", "Arrow and pandas use time64[us]",
                          "Polars uses Time (nanosecond storage, microsecond input precision)"),
    }
    for cls, declaration in ((Connection, "Connection"), (Cursor, "_CursorCore")):
        members = {fn.name: fn for fn in classes[declaration].body
                   if isinstance(fn, ast.FunctionDef) and ast.get_docstring(fn)}
        for name, phrases in options.items():
            check(getattr(cls, name), members[name], *phrases)
        if cls is Connection:
            for name in ("cursor", "transaction"):
                check(getattr(cls, name), members[name], selector, "Selection imports no packages",
                      "minimum versions")

            for name in ("result_memory_limit", "total_result_memory_limit"):
                check(getattr(cls, name), members[name], "construction peak", "retained RowBatch buffers",
                      "live failed-export tracebacks", "leave connection accounting on successful handover")
            check(Connection.close, members["close"], "synchronized idle channel", "COM_QUIT")
        else:
            for cursor in (Cursor, sqlaero.DictCursor, sqlaero.SSCursor, sqlaero.SSDictCursor,
                           sqlaero.ArrowCursor, sqlaero.SSArrowCursor, sqlaero.PandasCursor,
                           sqlaero.SSPandasCursor, sqlaero.PolarsCursor, sqlaero.SSPolarsCursor):
                check(cursor.call_output_params, members["call_output_params"], *vector_out)


def test_scalar_types_without_providers(tmp_path: Path) -> None:
    """Resolve only installed SQLAero declarations and the standard library."""
    import shutil

    shutil.copytree(Path(sqlaero.__file__).parent, tmp_path / "sqlaero",
                    ignore=shutil.ignore_patterns("*.so", "*.pyd", "__pycache__"))
    (tmp_path / "positive.py").write_text("""from typing import assert_type
from sqlaero import Cursor, Geometry, Vector
def bind(cur: Cursor, raw: bytes) -> None:
    g = assert_type(Geometry.from_raw(raw), Geometry)
    assert_type(Geometry.from_wkb(g.wkb, srid=g.srid), Geometry)
    v = assert_type(Vector.from_bytes(raw), Vector)
    assert_type(Vector(v), Vector)
    assert_type(Vector([1, 2]).values, tuple[float, ...])
    assert_type(Vector((1, 2)).dimension, int)
    cur.execute("SELECT %s, %s", (g, v))
""")
    negative = ["from array import array", "from sqlaero import Geometry, Vector",
                "Geometry()", "class Derived(Vector): pass", "Vector(array('f', [1.]))",
                "Vector(bytearray(4))", "Vector(memoryview(bytes(4)))"]
    (tmp_path / "negative.py").write_text("\n".join(negative))
    configuration = tmp_path / "pyrightconfig.json"
    configuration.write_text(json.dumps({
        "include": ["positive.py", "negative.py"], "typeCheckingMode": "strict",
        "venvPath": ".", "venv": "empty", "pythonVersion": PYTHON_VERSION,
    }))
    (tmp_path / f"empty/lib/python{PYTHON_VERSION}/site-packages").mkdir(parents=True)
    result = subprocess.run(["pyright", "--outputjson", "--project", str(configuration)],
                            text=True, capture_output=True, timeout=30)
    diagnostics = json.loads(result.stdout)["generalDiagnostics"]
    assert result.returncode == 1, result.stdout
    assert all(Path(d["file"]).name == "negative.py" and d["severity"] == "error"
               for d in diagnostics), result.stdout
    assert {d["range"]["start"]["line"] for d in diagnostics} == set(range(2, 7))
    with pytest.raises(TypeError):
        getattr(sqlaero, "Geometry")()
    with pytest.raises(TypeError):
        type("Derived", (sqlaero.Vector,), {})


def test_connect_options_stub_matches_native_signatures() -> None:
    from sqlaero import ConnectOptions, _sqlaero

    assert ConnectOptions is _sqlaero.ConnectOptions
    assert sqlaero.__all__.count("ConnectOptions") == 1
    stub = Path(sqlaero.__file__).with_name("_sqlaero.pyi")
    (options,) = [node for node in ast.parse(stub.read_text(encoding="utf-8")).body
                  if isinstance(node, ast.ClassDef) and node.name == "ConnectOptions"]
    assert [ast.unparse(item) for item in options.decorator_list] == ["final"]
    methods = {node.name: node for node in options.body if isinstance(node, ast.FunctionDef)}
    cache = methods["statement_cache_size"]
    assert cache.returns and ast.unparse(cache.returns) == "int"
    assert [ast.unparse(item) for item in cache.decorator_list] == ["property"]
    getter = methods["tcp_keepalive"]
    assert getter.returns and ast.unparse(getter.returns) == "int | None"
    assert [ast.unparse(item) for item in getter.decorator_list] == ["property"]
    instance = ConnectOptions(user="u")
    for name in ("__init__", "replace", "__replace__", "from_url"):
        method = methods[name]
        args = method.args
        assert not (args.vararg or args.kwarg or args.defaults)
        assert method.returns and ast.unparse(method.returns) == ("None" if name == "__init__" else "Self")
        # Native construction is exposed on the class through tp_new.
        target = ConnectOptions if name == "__init__" else getattr(instance, name)
        actual = list(inspect.signature(target).parameters.values())
        if name == "from_url":
            assert [ast.unparse(item) for item in method.decorator_list] == ["classmethod"]
            assert [arg.arg for arg in args.args] == ["cls", "url"]
            assert not (args.posonlyargs or args.kwonlyargs)
            assert actual == [inspect.Parameter("url", inspect.Parameter.POSITIONAL_OR_KEYWORD)]
            continue
        assert [arg.arg for arg in args.posonlyargs + args.args] == ["self"]
        expected = [
            inspect.Parameter(arg.arg, inspect.Parameter.KEYWORD_ONLY,
                              default=inspect.Parameter.empty if value is None else ast.literal_eval(value))
            for arg, value in zip(args.kwonlyargs, args.kw_defaults, strict=True)
        ]
        assert actual == expected
        assert [type(p.default) for p in actual] == [type(p.default) for p in expected]


def test_pool_public_exports() -> None:
    from sqlaero import _sqlaero

    project = Path(__file__).resolve().parents[1] / "pyproject.toml"
    assert metadata.version("sqlaero") == tomllib.loads(project.read_text(encoding="utf-8"))["project"]["version"]
    assert len(set(sqlaero.__all__)) == len(sqlaero.__all__) == 43
    stub = Path(sqlaero.__file__).with_name("_sqlaero.pyi")
    stats, = [item for item in ast.parse(stub.read_text(encoding="utf-8")).body
              if isinstance(item, ast.ClassDef) and item.name == "PoolStats"]
    fields = [method.name for method in stats.body if isinstance(method, ast.FunctionDef)
              and any(isinstance(d, ast.Name) and d.id == "property" for d in method.decorator_list)]
    assert len(fields) == 17
    assert fields[fields.index("rejections") + 1] == "cancellations"
    assert set(fields) == {name for name in vars(sqlaero.PoolStats) if not name.startswith("_")}
    for name in ("Pool", "PoolStats"):
        assert getattr(sqlaero, name) is getattr(_sqlaero, name)
        assert sqlaero.__all__.count(name) == 1
    signature = inspect.signature(sqlaero.Pool)
    assert signature.parameters["options"].kind is inspect.Parameter.POSITIONAL_ONLY
    assert all(param.kind is inspect.Parameter.KEYWORD_ONLY
               for param in list(signature.parameters.values())[1:])


def test_async_public_exports() -> None:
    from sqlaero import _sqlaero

    for filename in ("__init__.py", "__init__.pyi"):
        source = Path(sqlaero.__file__).with_name(filename)
        declaration, = [
            node for node in ast.parse(source.read_text(encoding="utf-8")).body
            if isinstance(node, ast.AnnAssign) and ast.unparse(node.target) == "__all__"
        ]
        assert declaration.value and ast.literal_eval(declaration.value) == sqlaero.__all__
    for name in (
        "aconnect", "AsyncConnection", "AsyncPool", "AsyncCursor", "AsyncDictCursor",
        "AsyncSSCursor", "AsyncSSDictCursor", "AsyncArrowCursor", "AsyncSSArrowCursor",
        "AsyncPandasCursor", "AsyncSSPandasCursor", "AsyncPolarsCursor", "AsyncSSPolarsCursor",
    ):
        assert sqlaero.__all__.count(name) == 1
        public = getattr(sqlaero, name)
        assert public is getattr(_sqlaero, name)
        assert public.__module__ == "sqlaero"
    for name in ("_AsyncAcquire", "_AsyncTransaction", "_AsyncPoolTransaction",
                 "_async_runtime_info", "_async_bridge"):
        assert name not in sqlaero.__all__
    assert error_codes.SQLAeroErrorCode.ASYNC_EVENT_LOOP == 65560


type Declaration = ast.FunctionDef | ast.AsyncFunctionDef
PACKAGE = Path(sqlaero.__file__).parent


def installed_tree(filename: str) -> ast.Module:
    path = PACKAGE / filename
    return ast.parse(path.read_text(encoding="utf-8"), filename=str(path))


def assert_summary(runtime: Any, *terms: str) -> None:
    doc = runtime.__doc__
    assert isinstance(doc, str) and doc.strip() and doc.isascii(), runtime
    assert 1 <= len(doc.strip().splitlines()) <= 2, (runtime, doc)
    for term in terms:
        assert term in doc, (runtime, term, doc)


def test_root_and_submodule_ownership() -> None:
    from sqlaero import _sqlaero, errors

    modules = {"sqlfunc", "sqlintv", "sqltype"}
    native = set(sqlaero.__all__) - modules
    assert len(native) == 40
    for filename in ("__init__.py", "__init__.pyi"):
        imports = [
            (node.module, alias.name, alias.asname or alias.name)
            for node in installed_tree(filename).body
            if isinstance(node, ast.ImportFrom) and node.level == 1
            for alias in node.names
        ]
        assert len(imports) == len(set(imports)) == 43
        assert set(imports) == {(None if name in modules else "_sqlaero", name, name)
                                for name in sqlaero.__all__}

    declarations = installed_tree("_sqlaero.pyi").body
    public = {node.name for node in declarations
              if isinstance(node, (ast.ClassDef, ast.FunctionDef, ast.AsyncFunctionDef))
              and not node.name.startswith("_")}
    auxiliary = set(getattr(errors, "__all__")) | {"Retry", "RetryRule", "RetryAttempt"}
    assert public == native | (auxiliary - set(error_codes.__all__))
    assert {name for name in dir(_sqlaero) if not name.startswith("_")} == native | auxiliary
    for module in modules:
        assert getattr(sqlaero, module).__name__ == f"sqlaero.{module}"
        assert any(isinstance(node, ast.AnnAssign) and ast.unparse(node.target) == f"_{module}"
                   and ast.unparse(node.annotation) == "ModuleType" for node in declarations)
        for name in getattr(sqlaero, module).__all__:
            value = getattr(getattr(sqlaero, module), name)
            if module == "sqltype" and name == "JSON":
                assert value is sqlaero.JSON
            else:
                canonical = "GEOMETRYCOLLECTION" if module == "sqltype" and name == "GEOMCOLLECTION" else name
                assert value is getattr(getattr(_sqlaero, f"_{module}"), canonical)
    for owner in (sqlaero, errors, retry):
        for name in getattr(owner, "__all__"):
            if name in modules:
                continue
            value = getattr(owner, name)
            assert value.__module__ == owner.__name__, name
            if value is not retry.retry:
                assert value is getattr(_sqlaero, name), name


def test_async_private_surface() -> None:
    from sqlaero import _sqlaero
    from tests.conftest import PROBE_SYMBOLS

    present = {name for name in PROBE_SYMBOLS if hasattr(_sqlaero, name)}
    assert len(PROBE_SYMBOLS) == 5 and present in (set(), set(PROBE_SYMBOLS))
    classes = [getattr(sqlaero, name) for name in sqlaero.__all__ if name.startswith("Async")]
    classes.append(retry.RetryAttempt)
    assert len(classes) == 13
    private = {f"{cls.__name__}.{name}" for cls in classes for name in dir(cls)
               if name.startswith("_") and not name.startswith("__")}
    assert private == ({"AsyncConnection._abandon", "AsyncConnection._retire", "AsyncPool._start"}
                       if present else set())


def parameter_shape(node: Declaration) -> list[tuple[str, int, bool]]:
    args = node.args
    param = inspect.Parameter
    positional = [(arg.arg, param.POSITIONAL_ONLY) for arg in args.posonlyargs]
    positional.extend((arg.arg, param.POSITIONAL_OR_KEYWORD) for arg in args.args)
    required = len(positional) - len(args.defaults)
    params: list[tuple[str, int, bool]] = [
        (name, kind, index >= required) for index, (name, kind) in enumerate(positional)
    ]
    if args.vararg:
        params.append((args.vararg.arg, param.VAR_POSITIONAL, False))
    params.extend((arg.arg, param.KEYWORD_ONLY, default is not None)
                  for arg, default in zip(args.kwonlyargs, args.kw_defaults, strict=True))
    if args.kwarg:
        params.append((args.kwarg.arg, param.VAR_KEYWORD, False))
    return params


def check_signature(runtime: Any, declaration: Declaration, *, method: bool) -> None:
    expected = parameter_shape(declaration)
    parameters = inspect.signature(runtime).parameters
    actual = [(p.name, p.kind, p.default is not inspect.Parameter.empty) for p in parameters.values()]
    if method:
        receiver, *expected = expected
        assert receiver[0] in ("self", "cls") and not receiver[2]
        if receiver[0] == "self" and declaration.name != "__init__":
            assert actual.pop(0) == ("self", inspect.Parameter.POSITIONAL_ONLY, False)
    if runtime is retry.Retry or (runtime is retry.retry and declaration.args.posonlyargs):
        # The native variadic envelope rejects an empty tuple at runtime.
        assert expected[:2] == [("rule", inspect.Parameter.POSITIONAL_ONLY, False),
                                ("rules", inspect.Parameter.VAR_POSITIONAL, False)]
        expected.pop(0)
    if runtime in (sqlaero.Column, retry.RetryRule):
        # Validate each branch against the native envelope after checking
        # the union of required keywords in test_native_declarations.
        expected = [(name, kind, default or kind == inspect.Parameter.KEYWORD_ONLY)
                    for name, kind, default in expected]
    if declaration.name in ("cursor", "transaction") and expected:
        # Overloads narrow the selector and require streaming for Literal modes.
        args = declaration.args
        selector = args.args[1].annotation
        mode = args.kwonlyargs[0].annotation
        assert selector and mode
        assert expected == [
            ("cursor", inspect.Parameter.POSITIONAL_OR_KEYWORD,
             ast.unparse(selector) in ("_TupleFactory", "_TupleBufferedFactory")),
            ("streaming", inspect.Parameter.KEYWORD_ONLY, not ast.unparse(mode).startswith("Literal[")),
            ("prepared", inspect.Parameter.KEYWORD_ONLY, True),
        ]
        expected = [(name, kind, True) for name, kind, _ in expected]
    if declaration.name in ("__exit__", "__aexit__"):
        assert [arg.arg for arg in declaration.args.posonlyargs] == ["self", "typ", "value", "traceback"]
        assert expected == [(name, inspect.Parameter.POSITIONAL_ONLY, False)
                            for name in ("typ", "value", "traceback")]
    assert actual == expected, (runtime, actual, expected)

    # Only explicit defaults are comparable in narrowed selector overloads.
    # Positional defaults correspond to the trailing positional parameters.
    args = declaration.args
    positional = args.posonlyargs + args.args
    first = len(positional) - len(args.defaults)
    defaults = [*zip(positional[first:], args.defaults, strict=True),
                *zip(args.kwonlyargs, args.kw_defaults, strict=True)]
    for argument, expression in defaults:
        if expression is None:
            continue
        declared = ast.literal_eval(expression)
        observed = parameters[argument.arg].default
        assert type(observed) is type(declared) and observed == declared, (
            runtime, argument.arg, observed, declared,
        )


def test_native_declarations() -> None:
    from sqlaero import _sqlaero

    tree = installed_tree("_sqlaero.pyi")
    classes = {node.name: node for node in tree.body if isinstance(node, ast.ClassDef)}
    root_classes = {name for name in sqlaero.__all__ if inspect.isclass(getattr(sqlaero, name))}
    public = root_classes | {name for name in classes if not name.startswith("_")}
    summary_terms = {
        "Column": ("separate table and database qualifiers",),
        "CustomEscape": ("trusted SQL", "text binding", "prepared", "before calling converter"),
        "Compression": ("permissions", "does not establish", "negotiated connection"),
    }
    assert summary_terms.keys() <= root_classes
    # Geometry and Vector summaries are checked with their factory docs.
    # Exception and warning classes follow the separate errors hierarchy.
    summarized = root_classes - {"Geometry", "Vector"}
    member_summaries = {
        "Connection", "Pool", "PoolStats", "JSON", "Retry", "RetryRule", "RetryAttempt",
        "AsyncConnection", "AsyncPool",
    }
    managers = {"_Transaction", "_PoolTransaction", "_AsyncAcquire", "_AsyncTransaction", "_AsyncPoolTransaction"}
    for name in sorted(public | managers):
        cls = getattr(_sqlaero, name)
        declaration = classes[name]
        hierarchy = [declaration]
        for item in hierarchy:
            for base in item.bases:
                parent = base.value if isinstance(base, ast.Subscript) else base
                if isinstance(parent, ast.Name) and parent.id in classes and classes[parent.id] not in hierarchy:
                    hierarchy.append(classes[parent.id])
        nodes = [fn for base in hierarchy for fn in base.body
                 if isinstance(fn, (ast.FunctionDef, ast.AsyncFunctionDef))]
        properties = {fn.name for fn in nodes if any(ast.unparse(d) == "property" for d in fn.decorator_list)}
        methods = {fn.name for fn in nodes if not fn.name.startswith("_")} - properties
        if name in public:
            inherited = set(dir(BaseException)) if issubclass(cls, BaseException) else set[str]()
            members = {key: getattr(cls, key) for key in dir(cls)
                       if not key.startswith("_") and key not in inherited}
            check_members = name in member_summaries or name.endswith("Cursor")
            if check_members or (name in summarized and not issubclass(cls, BaseException)):
                assert_summary(cls, *summary_terms.get(name, ()))
            if check_members:
                for value in members.values():
                    assert_summary(value)
            assert properties == {key for key, value in members.items() if inspect.isdatadescriptor(value)}, name
            assert methods == {key for key, value in members.items() if callable(value)}, name
            assert properties | methods == set(members), name
        constructors = [fn for fn in nodes if fn.name in ("__init__", "__new__")]
        if name in ("Column", "RetryRule"):
            shapes: list[tuple[str, ...]] = []
            for constructor in constructors:
                assert [ast.unparse(d) for d in constructor.decorator_list] == ["overload"]
                shapes.append(tuple(key for key, kind, optional in parameter_shape(constructor)
                                    if kind == inspect.Parameter.KEYWORD_ONLY and not optional))
            assert shapes == ([(), ("table",)] if name == "Column" else
                              [("error_types",), ("error_codes",), ("error_types", "error_codes")])
        elif name in public and not issubclass(cls, Warning):
            assert len(constructors) == 1, name
        if name == "_Transaction":
            assert [ast.unparse(d) for d in declaration.decorator_list] == ["final"]
            assert len(constructors) == 1 and constructors[0].name == "__new__"
            with pytest.raises(TypeError):
                cls()
        if issubclass(cls, BaseException):
            for base in declaration.bases:
                assert cls.__base__ is not None and cls.__base__.__name__ == ast.unparse(base)
        contexts = {"__enter__", "__exit__", "__aenter__", "__aexit__"}
        assert contexts.intersection(dir(cls)) == contexts.intersection(fn.name for fn in nodes), name
        for fn in nodes:
            if fn.name in properties:
                continue
            if fn.name in ("__init__", "__new__"):
                if any(arg.arg == "_factory_only" for arg in fn.args.posonlyargs):
                    # Never is the typing sentinel for construction by a factory only.
                    assert ast.unparse(fn.args) == "cls, _factory_only: Never, /"
                    if name in public:
                        assert cls.__text_signature__ is None
                        with pytest.raises(TypeError):
                            cls()
                    continue
                target = cls
            elif fn.name.startswith("_") and fn.name not in contexts | {
                "__anext__", "__aiter__", "__await__", "__replace__", "__next__",
            }:
                continue
            else:
                target = getattr(cls, fn.name)
            check_signature(target, fn, method=True)
    # connect and aconnect combine two mutually exclusive overloads, checked above.
    dumps, = [fn for fn in tree.body if isinstance(fn, ast.FunctionDef) and fn.name == "json_dumps"]
    check_signature(sqlaero.json_dumps, dumps, method=False)
    for target in (sqlaero.json_dumps, sqlaero.JSON, sqlaero.connect, sqlaero.aconnect):
        assert_summary(target)


def test_context_keyword_rejection() -> None:
    import asyncio
    from tests._support.commands import quit_only
    from tests._support.loopback import capture

    pickle_mismatches: dict[str, str] = {}

    def reject(obj: Any, name: str) -> None:
        reject_pickle(obj, pickle_mismatches)
        if type(obj).__name__.endswith(("Connection", "Cursor")):
            check_properties(obj)
        method = getattr(obj, name)
        with pytest.raises(TypeError):
            method(typ=None, value=None, traceback=None)
        with pytest.raises(TypeError):
            method(None, None, traceback=None)

    classes = native_classes()
    writable: set[tuple[str, str]] = set()

    def check_properties(owner: Any) -> None:
        name = type(owner).__name__
        declaration = classes[name]
        if name.endswith("Cursor"):
            declaration = classes["_AsyncCursorCore" if name.startswith("Async") else "_CursorCore"]
        fields = {fn.name: fn for fn in declaration.body if isinstance(fn, ast.FunctionDef)
                  and any(ast.unparse(d) == "property" for d in fn.decorator_list)}
        setters = {fn.name: fn for fn in declaration.body if isinstance(fn, ast.FunctionDef)
                   and any(ast.unparse(d) == f"{fn.name}.setter" for d in fn.decorator_list)}
        flags = {"decode_json", "decode_geometry", "decode_vector", "decode_set", "decode_bit",
                 "use_decimal", "use_timedelta", "decode_text_strict", "decode_date_strict"}
        extra = {"arraysize"} if name.endswith("Cursor") else {"read_timeout", "write_timeout", "operation_timeout"}
        assert setters.keys() == flags | extra
        for key, field in fields.items():
            if key not in setters:
                with pytest.raises(AttributeError):
                    setattr(owner, key, object())
                continue
            setter = setters[key]
            argument = setter.args.args[1].annotation
            assert argument and field.returns and ast.unparse(argument) == ast.unparse(field.returns)
            expected = "bool" if key in flags else "int" if key == "arraysize" else "int | float | None"
            assert ast.unparse(argument) == expected
            original = getattr(owner, key)
            replacement = not original if key in flags else 17
            setattr(owner, key, replacement)
            assert getattr(owner, key) == replacement
            with pytest.raises(TypeError):
                setattr(owner, key, object())
            assert getattr(owner, key) == replacement
            setattr(owner, key, original)
            writable.add((name, key))

    rule = retry.RetryRule(error_types=ValueError)
    attempt = next(iter(retry.Retry(rule)))
    reject(attempt, "__exit__")
    reject(attempt, "__aexit__")
    with capture(quit_only, quit_only) as options:
        pool = sqlaero.Pool(options)
        reject_pickle(pool.stats(), pickle_mismatches)
        reject(pool, "__exit__")
        reject(pool.transaction(), "__exit__")
        pool.close()
        with sqlaero.connect(options) as connection:
            with pytest.raises(TypeError):
                getattr(connection.cursor(), "callproc")("p", object())
            reject(connection, "__exit__")
            reject(connection.transaction(), "__exit__")
            for name in sqlaero.__all__:
                if name.endswith("Cursor") and not name.startswith("Async"):
                    with getattr(connection, "cursor")(getattr(sqlaero, name)) as cursor:
                        reject(cursor, "__exit__")

        async def run() -> None:
            pool = sqlaero.AsyncPool(options)
            reject(pool, "__aexit__")
            reject(pool.transaction(), "__aexit__")
            await pool.close()
            acquisition = sqlaero.aconnect(options)
            reject(acquisition, "__aexit__")
            async with acquisition as connection:
                with pytest.raises(TypeError):
                    await getattr(connection.cursor(), "callproc")("p", object())
                reject(connection, "__aexit__")
                reject(connection.transaction(), "__aexit__")
                for name in sqlaero.__all__:
                    if name.startswith("Async") and name.endswith("Cursor"):
                        async with getattr(connection, "cursor")(getattr(sqlaero, name)) as cursor:
                            reject(cursor, "__aexit__")

        asyncio.run(run())
    assert len(writable) == 224
    assert not pickle_mismatches, str(pickle_mismatches)


def test_retry_declarations() -> None:
    import pickle

    rule = retry.RetryRule(error_types=ValueError)
    policy = retry.Retry(rule)
    for value in (rule, policy, next(iter(policy))):
        with pytest.raises(TypeError):
            pickle.dumps(value)
    implementation, stub = (installed_tree(filename) for filename in ("retry.py", "retry.pyi"))
    functions: list[ast.FunctionDef] = []
    for tree in (implementation, stub):
        fn, = [node for node in tree.body if isinstance(node, ast.FunctionDef) and not node.name.startswith("_")]
        assert fn.name == "retry"
        functions.append(fn)
        check_signature(retry.retry, fn, method=False)
        imports = {alias.asname or alias.name: alias.name for node in tree.body
                   if isinstance(node, ast.ImportFrom) and node.module == "_sqlaero" for alias in node.names}
        assert imports == {name: name for name in ("Retry", "RetryRule", "RetryAttempt")}
    source, declaration = functions
    first, = declaration.args.posonlyargs
    assert ast.unparse(first) == "rule: RetryRule"
    assert not source.args.posonlyargs
    declaration.args.posonlyargs.clear()
    assert ast.dump(source.args) == ast.dump(declaration.args)
    assert source.returns and declaration.returns and ast.dump(source.returns) == ast.dump(declaration.returns)
    assert ast.get_docstring(implementation) == ast.get_docstring(stub) == inspect.getdoc(retry)
    summary, _, raises = (ast.get_docstring(declaration) or "").partition("\n\nRaises:\n")
    runtime_doc = inspect.getdoc(retry.retry) or ""
    assert ast.get_docstring(source) == runtime_doc
    assert summary.split("\n\n")[0] == runtime_doc.split("\n\n")[0]
    assert all(term in summary for term in ("explicit rule", "unlimited", "Jitter", "backoff", "cancellation"))
    assert "TypeError:" in raises and "ValueError:" in raises
    for term in ("iscoroutinefunction", "@retry", "async def", "cancellation"):
        assert term in (ast.get_docstring(source) or "")
    for term in ("RetryRule", "RetryAttempt", "Retry", "pickle", "TypeError"):
        assert term in (ast.get_docstring(stub) or "")


def check_details(node: ast.ClassDef | Declaration, *terms: str) -> None:
    """Require operation semantics independently of the shared async boilerplate."""
    paragraphs = [" ".join(part.split()) for part in (ast.get_docstring(node) or "").split("\n\n")]
    details = " ".join(part for part in paragraphs
                       if "inspect.iscoroutinefunction" not in part and not part.startswith("Use the owning loop"))
    assert details.strip() and details.isascii(), node.name
    for term in terms:
        assert term.casefold() in details.casefold(), (node.name, term, details)


def test_async_documentation() -> None:
    from sqlaero import _sqlaero

    def bridge_doc(node: ast.ClassDef | Declaration) -> None:
        doc = " ".join((ast.get_docstring(node) or "").split())
        assert doc.isascii() and all(word in doc for word in (
            "Rust", "awaitable", "inspect.iscoroutinefunction", "False", "async def", "@retry",
        )), node.name

    tree = installed_tree("_sqlaero.pyi")
    async_functions = [node for node in ast.walk(tree) if isinstance(node, ast.AsyncFunctionDef)]
    assert len(async_functions) == 42
    checked: set[ast.AsyncFunctionDef] = set()
    cursor_types = [getattr(sqlaero, name) for name in sqlaero.__all__
                    if name.startswith("Async") and name.endswith("Cursor")]
    assert len(cursor_types) == 10
    ping = ("COM_PING", "True", "False", "closed", "disconnect", "times out",
            "InterfaceBusyError", "protocol", "never reconnect", "replay")
    operations = {
        "open": ("min_size", "warmup", "None"),
        "begin": ("START TRANSACTION", "None"),
        "commit": ("commit", "confirmation", "None"),
        "rollback": ("roll back", "transaction", "None"),
        "set_autocommit": ("autocommit", "bool", "None"),
        "create_savepoint": ("savepoint", "name", "None"),
        "rollback_to_savepoint": ("roll back", "savepoint", "None"),
        "release_savepoint": ("release", "savepoint", "None"),
        "show_warnings": ("SHOW WARNINGS", "tuples"),
        "ping": ping,
        "set_multi_statements": ("COM_SET_OPTION", "bool", "None"),
        "execute": ("sql", "count", "many", "itemize", "None"),
        "executemany": ("batch", "count", "many=True"),
        "load_local": ("LOAD DATA LOCAL", "local_infile", "count"),
        "callproc": ("parameter_modes", "call_output_params", "count"),
        "nextset": ("set", "True", "None"),
        "scroll": ("position", "IndexError", "None"),
        "fetchone": ("row", "None"),
        "fetchmany": ("size", "arraysize", "EOF"),
        "fetchall": ("remaining", "rows"),
        "__anext__": ("arraysize", "StopAsyncIteration"),
    }
    # Context entry, settlement and close differ by resource owner.
    entry = {
        "_AsyncAcquire": ("acquisition", "connection"),
        "_AsyncTransaction": ("transaction", "cursor"),
        "_AsyncPoolTransaction": ("connection", "transaction"),
        "AsyncPool": ("warmup", "pool"),
        "AsyncConnection": ("connection", "InterfaceError"),
        "_AsyncCursorCore": ("cursor", "InterfaceError"),
        "RetryAttempt": ("attempt", "asynchronous"),
    }
    exit_terms = {
        "_AsyncAcquire": ("connection", "None"),
        "_AsyncTransaction": ("cursor", "commit", "roll back", "None"),
        "_AsyncPoolTransaction": ("checkout", "commit", "roll back", "None"),
        "AsyncPool": ("pool", "idle", "None"),
        "AsyncConnection": ("connection", "pooled", "None"),
        "_AsyncCursorCore": ("cursor", "stream", "None"),
        "RetryAttempt": ("True", "matching", "cancellation"),
    }
    close = {
        "AsyncPool": ("checkout", "idle", "None"),
        "AsyncConnection": ("pooled", "standalone", "None"),
        "_AsyncCursorCore": ("cursor", "fetch", "None"),
    }
    contexts = {"__aenter__": entry, "__aexit__": exit_terms, "close": close}
    class_terms = {
        "Column": ("dot is part of the identifier", "table and database separately",
                   "database qualifier requires a table", "SQL functions", "column or scalar expression"),
        "CustomEscape": ("text execution and local previews", "converter once per visited position",
                         "original value", "must return a built-in str", "ordinary parameters for untrusted data",
                         "native prepared execution rejects", "before calling converter"),
        "Compression": ("permissions", "does not establish a negotiated connection", "priority order",
                        "zstd_compression_level defaults to 3", "int other than bool", "1..22 even when zstd is absent",
                        "stored integer value of subclasses", "without calling conversion hooks",
                        "getter returns None when zstd is not permitted"),
        "JSON": ("lazy", "allow_nan", "null", "ValueError"),
        "Connection": ("synchronous", "buffered"),
        "AsyncConnection": ("event loop", "InterfaceBusyError", "cancellation"),
        "Pool": ("checkout", "warmup"),
        "AsyncPool": ("event loop", "checkout", "FIFO"),
        "PoolStats": ("pool", "counters"),
        "RetryRule": ("condition", "exception"),
        "Retry": ("backoff", "traversal"),
        "RetryAttempt": ("context", "exception"),
    }
    constraints = {
        "__anext__": ("StopAsyncIteration",),
        "open": ("minimum",),
        "close": ("close",),
        "commit": ("commit",),
        "rollback": ("rollback",),
        "execute": ("count",),
        "fetchmany": ("arraysize",),
        "load_local": ("LOAD DATA LOCAL",),
        "callproc": ("OUT/INOUT",),
        "ping": ("reconnecting",),
    }
    for node in tree.body:
        if isinstance(node, ast.FunctionDef) and not node.name.startswith("_"):
            if node.name == "aconnect":
                bridge_doc(node)
                check_details(node, "single-use", "acquisition", "async with",
                              "ConnectOptions" if node.args.posonlyargs else "user")
            elif node.name == "connect":
                check_details(node, "connection", "options" if node.args.posonlyargs else "MySQL")
            elif node.name == "json_dumps":
                check_details(node, "UTF-8", "bytes", "allow_nan", "null", "ValueError")
        if not isinstance(node, ast.ClassDef):
            continue
        if node.name.endswith("Cursor"):
            family = node.name.removeprefix("Async")
            if family in ("Cursor", "DictCursor", "SSCursor", "SSDictCursor"):
                check_details(node, "forward-only" if family.startswith("SS") else "buffered",
                              "dict" if "Dict" in family else "tuple")
            else:
                check_details(node, "streaming" if family.startswith("SS") else "buffered",
                              "arraysize", "decode_json=False")
        elif not node.name.startswith("_"):
            check_details(node, *class_terms.get(node.name, ()))
        if node.name == "Connection":
            method, = [fn for fn in node.body if isinstance(fn, ast.FunctionDef) and fn.name == "ping"]
            check_details(method, *ping)
        if node.name in ("RetryRule", "Retry", "RetryAttempt"):
            doc = ast.get_docstring(node) or ""
            assert "pickle" in doc and "TypeError" in doc
        if not node.name.lstrip("_").startswith("Async") and node.name != "RetryAttempt":
            continue
        bridge_doc(node)
        targets = cursor_types if node.name == "_AsyncCursorCore" else [getattr(_sqlaero, node.name)]
        for cls in targets:
            assert_summary(cls)
            for fn in node.body:
                if not isinstance(fn, (ast.FunctionDef, ast.AsyncFunctionDef)):
                    continue
                if isinstance(fn, ast.AsyncFunctionDef):
                    if fn not in checked:
                        checked.add(fn)
                        bridge_doc(fn)
                        if fn.name in contexts:
                            required = contexts[fn.name][node.name]
                        elif fn.name.startswith("set_") and fn.name.endswith("_timeout"):
                            required = (fn.name.removeprefix("set_"), "seconds", "None")
                        else:
                            required = operations[fn.name]
                        check_details(fn, *required)
                    runtime = getattr(cls, fn.name)
                    assert not inspect.iscoroutinefunction(runtime)
                    assert_summary(runtime)
                    terms = constraints.get(fn.name, ())
                    if fn.name == "__aexit__":
                        terms = ("commit", "roll back", "cancellation") if node.name == "_AsyncTransaction" else ("exception",)
                    for term in terms:
                        assert term.lower() in runtime.__doc__.lower(), (cls, fn.name, term)
                elif any(ast.unparse(d) == "property" for d in fn.decorator_list):
                    if fn.name.startswith(("decode_", "use_")):
                        check_details(fn, "Default", "True", "False", "bool", "close")
                    elif fn.name.endswith("_timeout") or fn.name in ("max_idle_time", "max_lifetime"):
                        check_details(fn, "seconds")
                    else:
                        check_details(fn)
                    assert_summary(getattr(cls, fn.name))
    assert checked == set(async_functions)


def native_classes() -> dict[str, ast.ClassDef]:
    return {item.name: item for item in installed_tree("_sqlaero.pyi").body if isinstance(item, ast.ClassDef)}


def reject_pickle(value: Any, mismatches: dict[str, str] | None = None) -> None:
    name = type(value).__name__
    with pytest.raises(TypeError) as direct:
        value.__reduce__()
    for protocol in range(6):
        with pytest.raises(TypeError) as reduced:
            value.__reduce_ex__(protocol)
        with pytest.raises(TypeError) as serialized:
            pickle.dumps(value, protocol)
        assert direct.value.args == reduced.value.args == serialized.value.args
    if name not in str(direct.value).split():
        if mismatches is None:
            pytest.fail(f"{name} missing from pickle rejection: {direct.value}")
        mismatches[name] = str(direct.value)


def test_native_inheritance_and_protocols() -> None:
    from sqlaero import _sqlaero

    classes = native_classes()
    mismatches: list[str] = []
    for name, node in classes.items():
        if name in {"_SQLFunction", "_SQLInterval", "_CursorCore", "_AsyncCursorCore"}:
            continue
        cls = getattr(_sqlaero, name)
        bases = [ast.unparse(b).split("[")[0] for b in node.bases]
        hierarchy = [node]
        if name.endswith("Cursor"):
            assert bases == ["_AsyncCursorCore" if name.startswith("Async") else "_CursorCore"]
            hierarchy.append(classes[bases[0]])
            bases = []
        if bases == ["Generic"]:
            bases = []
        assert [b.__name__ for b in cls.__bases__] == (bases or ["object"]), name
        try:
            type("Derived", (cls,), {})
        except TypeError:
            final = True
        else:
            final = False
        if final != any(ast.unparse(d) == "final" for d in node.decorator_list):
            mismatches.append(name)
        declared = {fn.name for base in hierarchy for fn in base.body
                    if isinstance(fn, (ast.FunctionDef, ast.AsyncFunctionDef)) and fn.name.startswith("__")}
        assert declared <= set(dir(cls)), name
        # Object supplies repr, rich comparison and pickle hooks even without an override.
        members = cast(dict[str, Any], vars(cls))
        protocols = {key for key in members if key.startswith("__") and callable(getattr(cls, key))
                     and key not in vars(object) and key != "__class_getitem__"}
        assert protocols == declared - set(vars(object)), (name, protocols, declared)
        if not issubclass(cls, BaseException) and name not in {"_Rows", "_ValueEncoder", "_EncodedValue"}:
            assert {"__reduce__", "__reduce_ex__"} <= members.keys(), name
    assert not mismatches, f"Native subclassability differs from @final for {mismatches}"


def test_explicit_protocol_signatures() -> None:
    classes = native_classes()

    def check(owner: str, name: str, *signatures: str) -> None:
        methods = [fn for fn in classes[owner].body
                   if isinstance(fn, (ast.FunctionDef, ast.AsyncFunctionDef)) and fn.name == name]
        assert len(methods) == len(signatures), (owner, name)
        for method, signature in zip(methods, signatures, strict=True):
            assert method.returns
            assert isinstance(method, ast.AsyncFunctionDef) == (name in {"__aenter__", "__aexit__", "__anext__"})
            decorators = [ast.unparse(d) for d in method.decorator_list]
            assert decorators == (["overload"] if len(signatures) > 1 else []), (owner, name)
            actual = f"({ast.unparse(method.args)}) -> {ast.unparse(method.returns)}"
            assert actual == signature, (owner, name, actual)

    check("Columns", "__getitem__", "(self, key: int | str) -> ColumnInfo",
          "(self, key: slice) -> tuple[ColumnInfo, ...]")
    check("Columns", "__iter__", "(self) -> Iterator[ColumnInfo]")
    for owner in ("Columns", "Vector", "_EncodedValue"):
        check(owner, "__len__", "(self) -> int")
    for owner in ("Geometry", "Vector"):
        for method in ("__eq__", "__ne__"):
            check(owner, method, "(self, other: object, /) -> bool")
        check(owner, "__hash__", "(self) -> int")
    for owner in ("SSL", "Geometry", "Vector", "TLSInfo", "TLSCertificate", "Compression"):
        check(owner, "__repr__", "(self) -> str")
    for owner in ("TLSInfo", "TLSCertificate", "Compression"):
        check(owner, "__str__", "(self) -> str")
    check("_Rows", "__iter__", "(self) -> _Rows")
    check("_Rows", "__next__", "(self) -> tuple[object, ...]")
    check("_CursorCore", "__iter__", "(self) -> Self")
    check("_CursorCore", "__next__", "(self) -> _SingleT")
    check("_AsyncCursorCore", "__aiter__", "(self) -> Self")
    check("_AsyncCursorCore", "__anext__", "(self) -> _SingleT")
    check("_AsyncAcquire", "__await__", "(self) -> Generator[Any, None, AsyncConnection]")
    check("Retry", "__iter__", "(self) -> Iterator[RetryAttempt]")
    check("Retry", "__aiter__", "(self) -> AsyncIterator[RetryAttempt]")
    for prefix, owners in (
        ("", {"Pool": "Self", "Connection": "Connection", "_CursorCore": "Self",
              "_PoolTransaction": "Connection", "_Transaction": "_CursorT", "RetryAttempt": "RetryAttempt"}),
        ("a", {"AsyncPool": "Self", "AsyncConnection": "AsyncConnection", "_AsyncCursorCore": "Self",
               "_AsyncPoolTransaction": "AsyncConnection", "_AsyncTransaction": "_AsyncCursorT",
               "_AsyncAcquire": "AsyncConnection", "RetryAttempt": "RetryAttempt"}),
    ):
        for owner, result in owners.items():
            check(owner, f"__{prefix}enter__", f"(self) -> {result}")
            if owner == "RetryAttempt":
                exit_signature = ("(self, typ: type[BaseException] | None, value: BaseException | None, "
                                  "traceback: TracebackType | None, /) -> bool")
            else:
                returns = "None" if prefix or owner == "Pool" else "bool"
                exit_signature = f"(self, typ: object, value: object, traceback: object, /) -> {returns}"
            check(owner, f"__{prefix}exit__", exit_signature)


def test_pickle_contracts_and_exception_args() -> None:
    from sqlaero import _sqlaero
    from tests._support.wire import column, packets

    rows = _sqlaero._rows_from_packets(packets([column("id")], [(b"7",)]))
    columns = rows.columns
    sliced = columns[:]
    assert type(sliced) is tuple and len(sliced) == 1 and type(sliced[0]) is sqlaero.ColumnInfo
    with pytest.raises(TypeError):
        getattr(columns, "__getitem__")(b"id")
    rule = retry.RetryRule(error_types=ValueError)
    for value in (rule, retry.Retry(rule), errors.SQLAeroError().error_info, columns, columns[0], iter(columns), sqlaero.CustomEscape(1, str), sqlaero.Column("id"),
                  sqlaero.JSON({}), sqlfunc.ABS(1), sqlintv.DAY(1), sqltype.CHAR(), sqlaero.SSL(),
                  sqlaero.Compression(), sqlaero.ConnectOptions(user="fixture"), sqlaero.Vector([1]),
                  sqlaero.Geometry.from_wkb(b"\x01\x01\x00\x00\x00" + bytes(16)), iter(retry.Retry(rule))):
        reject_pickle(value)
    classes = native_classes()
    sql_type, = [n for n in installed_tree("sqltype.pyi").body if isinstance(n, ast.ClassDef) and n.name == "_SQLType"]
    for base in (sql_type, *(classes[name] for name in (
        "Columns", "ColumnInfo", "TLSInfo", "TLSCertificate", "Column", "CustomEscape", "JSON",
        "_SQLFunction", "_SQLInterval",
    ))):
        methods = [fn for fn in base.body if isinstance(fn, ast.FunctionDef)
                   and fn.name in ("__reduce__", "__reduce_ex__")]
        assert len(methods) == 2 and all(not fn.decorator_list for fn in methods), base.name
        hooks = {fn.name: fn for fn in methods}
        assert set(hooks) == {"__reduce__", "__reduce_ex__"}, base.name
        for fn in hooks.values():
            assert fn.returns and ast.unparse(fn.returns) == "Never"
        assert ast.unparse(hooks["__reduce__"].args) == "self"
        assert ast.unparse(hooks["__reduce_ex__"].args) == "self, protocol: object, /"
    args, = [node for node in classes["SQLAeroError"].body
             if isinstance(node, ast.AnnAssign) and ast.unparse(node.target) == "args"]
    assert ast.unparse(args.annotation) == "tuple[str] | tuple[()]"
    for name in errors.__all__:
        cls = getattr(errors, name)
        if not issubclass(cls, errors.SQLAeroError):
            continue
        for message in ((), ("",), ("failure",)):
            error = cls(*message, code=65536, is_server_error=False)
            with pytest.raises(AttributeError):
                error.args = ("changed",)
            for protocol in range(6):
                restored = pickle.loads(pickle.dumps(error, protocol))
                assert type(restored) is cls and restored.args == message
                assert restored.code == 65536 and restored.is_server_error is False


def test_first_await_validation() -> None:
    from tests._support.commands import quit_only
    from tests._support.loopback import capture

    with capture(quit_only) as options, asyncio.Runner() as runner:
        active = sqlaero.aconnect(options)
        connection = runner.run(active.__aenter__())
        pool = sqlaero.AsyncPool(options)
        rule = retry.RetryRule(error_types=ValueError)
        owners: dict[str, Any] = {
            "_AsyncAcquire": active, "_AsyncPoolTransaction": pool.transaction(), "AsyncPool": pool,
            "_AsyncTransaction": connection.transaction(), "AsyncConnection": connection,
            "_AsyncCursorCore": connection.cursor(), "RetryAttempt": next(iter(retry.Retry(rule))),
        }
        checked: set[tuple[str, str]] = set()
        try:
            # Outside the owning loop, a first poll must fail before any request can be sent.
            for name, node in native_classes().items():
                for fn in node.body:
                    if not isinstance(fn, ast.AsyncFunctionDef):
                        continue
                    owner = owners[name]
                    if name == "_AsyncAcquire" and fn.name == "__aenter__":
                        owner = sqlaero.aconnect(options)
                    required = len(fn.args.posonlyargs + fn.args.args) - 1 - len(fn.args.defaults)
                    pending = getattr(owner, fn.name)(*([None] * required))
                    assert inspect.iscoroutine(pending)
                    try:
                        assert inspect.getcoroutinestate(pending) == inspect.CORO_CREATED
                        if name == "RetryAttempt":
                            with pytest.raises(StopIteration) as completed:
                                pending.send(None)
                            assert completed.value.value is (owner if fn.name == "__aenter__" else False)
                        elif required and fn.name != "__aexit__":
                            with pytest.raises(TypeError):
                                pending.send(None)
                        else:
                            with pytest.raises(errors.InterfaceError) as failure:
                                pending.send(None)
                            assert failure.value.code == 65560
                    finally:
                        pending.close()
                    checked.add((name, fn.name))
        finally:
            runner.run(connection.close())
            runner.run(pool.close())
        assert len(checked) == 42


def test_installed_export_owners() -> None:
    from sqlaero import typing as public_typing

    distribution = metadata.distribution("sqlaero")
    assert PACKAGE.resolve() == Path(str(distribution.locate_file("sqlaero"))).resolve()
    assert "sqlaero/_sql_roles.pyi" in {path.as_posix() for path in distribution.files or ()}
    for module in (sqlaero, retry, error_codes, errors, public_typing, sqlfunc, sqlintv, sqltype):
        exports: list[str] = getattr(module, "__all__")
        assert len(exports) == len(set(exports))
        tree = installed_tree(Path(module.__file__ or "").with_suffix(".pyi").name)
        declaration, = [n for n in tree.body if isinstance(n, ast.AnnAssign) and ast.unparse(n.target) == "__all__"]
        assert ast.unparse(declaration.annotation) == "list[str]"
        if declaration.value:
            assert ast.literal_eval(declaration.value) == exports
        else:
            names = {n.name for n in tree.body if isinstance(n, ast.ClassDef)}
            names.update(ast.unparse(n.target) for n in tree.body if isinstance(n, ast.AnnAssign))
            names.update(a.asname for n in tree.body if isinstance(n, ast.ImportFrom) for a in n.names if a.asname)
            names.update(ast.unparse(t) for n in tree.body if isinstance(n, ast.Assign) for t in n.targets)
            assert {name for name in names if not name.startswith("_")} == set(exports)
        for name in exports:
            value = getattr(module, name)
            if module is public_typing:
                # Type aliases deliberately reuse builtins and typing objects at runtime.
                assert name in vars(module)
            elif inspect.ismodule(value):
                assert value.__name__ == f"sqlaero.{name}"
            else:
                owner = module
                if module is error_codes:
                    owner = errors
                if module is sqltype and name == "JSON":
                    owner = sqlaero
                assert value.__module__ == owner.__name__, (module, name)
    assert len(errors.__all__) == 15 and len(public_typing.__all__) == 7


def test_entry_annotations() -> None:
    tree = installed_tree("_sqlaero.pyi")
    aliases = {ast.unparse(n.target): ast.unparse(n.value) for n in tree.body
               if isinstance(n, ast.AnnAssign) and n.value}
    assert aliases["_Algorithms"] == "_Algorithm | list[_Algorithm] | tuple[_Algorithm, ...]"
    assert aliases["_Algorithm"] == "Literal['zstd', 'zlib', 'uncompressed']"
    assert aliases["_Types"] == "type[Exception] | tuple[type[Exception], ...] | list[type[_ExceptionT]]"
    assert aliases["_Codes"] == "int | tuple[int, ...] | list[_CodeT]"
    variables = {ast.unparse(n.targets[0]): ast.unparse(n.value) for n in tree.body if isinstance(n, ast.Assign)}
    for variable, bound in (("_CodeT", "int"), ("_ExceptionT", "Exception")):
        assert variables[variable] == f"TypeVar('{variable}', bound={bound})"
    classes = native_classes()
    retry_init, = [n for n in classes["Retry"].body if isinstance(n, ast.FunctionDef) and n.name == "__init__"]
    assert ast.unparse(retry_init.args.posonlyargs[-1]) == "rule: RetryRule"
    assert retry_init.args.vararg and ast.unparse(retry_init.args.vararg) == "rules: RetryRule"
    assert not classes["RetryRule"].bases
    overloads = [n for n in classes["RetryRule"].body if isinstance(n, ast.FunctionDef) and n.name == "__init__"]
    assert [[ast.unparse(a) for a in fn.args.kwonlyargs] for fn in overloads] == [
        ["error_types: _Types[_ExceptionT]", "error_codes: None"],
        ["error_types: None", "error_codes: _Codes[_CodeT]"],
        ["error_types: _Types[_ExceptionT]", "error_codes: _Codes[_CodeT]"],
    ]
    for name in ("_CursorCore", "_AsyncCursorCore"):
        for method in ("callproc", "execute", "executemany", "mogrify", "load_local"):
            fn, = [f for f in classes[name].body if isinstance(f, (ast.FunctionDef, ast.AsyncFunctionDef))
                   and f.name == method]
            argument, = [a for a in fn.args.args if a.arg == "args"]
            assert ast.unparse(argument) == "args: EscapeInput"
    ssl, = [f for f in classes["SSL"].body if isinstance(f, ast.FunctionDef) and f.name == "__init__"]
    assert ast.unparse(ssl.args.kwonlyargs[0]) == (
        "mode: Literal['DISABLED', 'REQUIRED', 'VERIFY_CA', 'VERIFY_IDENTITY'] | None"
    )
    role_tree = installed_tree("_sql_roles.pyi")
    roles = {ast.unparse(n.target): ast.unparse(n.value) for n in role_tree.body
             if isinstance(n, ast.AnnAssign) and n.value}
    for filename, expected in (("sqlfunc.pyi", {"_Scalar": "SQLScalarInput", "_Value": "SQLValueInput",
                                                "_Identifier": "SQLIdentifierInput", "_Interval": "SQLIntervalInput"}),
                               ("sqlintv.pyi", {"_Scalar": "SQLScalarInput"})):
        imports = {a.asname: a.name for n in installed_tree(filename).body if isinstance(n, ast.ImportFrom)
                   and n.module == "_sql_roles" for a in n.names}
        assert imports == expected
    assert roles["SQLIdentifierInput"] == "Column"
    assert roles["SQLIntervalInput"] == "IntervalBase"
    assert roles["SQLScalarInput"] == "SQLValueInput | SQLIdentifierInput | FunctionBase | CustomEscape[Any]"
    assert set(roles["SQLValueInput"].split(" | ")) == {
        "None", "bool", "int", "float", "str", "bytes", "Decimal", "date", "time", "timedelta",
        "struct_time", "UUID", "Enum", "Geometry", "Vector", "JSON", "_NumpyScalar",
        "_PandasMissingInput", "_PandasMissingTimeInput",
    }


def check_prefixes(cls: Any, overloads: list[ast.FunctionDef]) -> int:
    parameters = list(inspect.signature(cls).parameters.values())
    required = sum(p.default is inspect.Parameter.empty for p in parameters)
    assert all(p.kind == inspect.Parameter.POSITIONAL_OR_KEYWORD for p in parameters)
    assert all(p.default is Ellipsis for p in parameters[required:])
    lengths: list[int] = []
    for fn in overloads:
        args = fn.args
        assert not (args.vararg or args.kwarg or args.kwonlyargs or args.posonlyargs)
        size = len(args.args) - 1
        assert [ast.unparse(a) for a in args.args[1:]] == [f"{p.name}: _Scalar" for p in parameters[:size]]
        assert len(args.defaults) <= 1 and all(ast.literal_eval(d) is Ellipsis for d in args.defaults)
        lengths.extend(range(size - len(args.defaults), size + 1))
    assert lengths == list(range(required, len(parameters) + 1)), cls
    for length in lengths:
        reject_pickle(cls(*([1] * length)))
    for index in range(required + 1, len(parameters)):
        with pytest.raises(TypeError):
            cls(*([1] * required), **{parameters[index].name: 1})
    return len(parameters) - required


def test_sql_constructor_envelopes() -> None:
    combinations = {
        "CAST": 2, "CONVERT": 2, "COUNT": 3, "JSON_SEARCH": 2, "JSON_OBJECT": 2, "JSON_VALUE": 2,
        "LAG": 2, "LEAD": 2, "DECIMAL": 2,
    }
    seen: set[type[Any]] = set()
    prefix_counts: Counter[tuple[int, int]] = Counter()
    scalar_positions: set[tuple[str, str]] = set()
    special_roles: dict[tuple[str, str], str] = {}
    for module, base, count in ((sqlfunc, "_SQLFunction", 411), (sqlintv, "_SQLInterval", 20),
                                (sqltype, "_SQLType", 20)):
        tree = installed_tree(Path(module.__file__ or "").with_suffix(".pyi").name)
        classes = [c for c in tree.body if isinstance(c, ast.ClassDef) and not c.name.startswith("_")]
        assert len(classes) == count
        for node in classes:
            cls = getattr(module, node.name)
            seen.add(cls)
            assert [ast.unparse(b) for b in node.bases] == [base] == [cls.__base__.__name__]
            assert [ast.unparse(d) for d in node.decorator_list] == ["final"]
            with pytest.raises(TypeError):
                type("Derived", (cls,), {})
            methods = [f for f in node.body if isinstance(f, ast.FunctionDef) and f.name == "__init__"]
            for fn in methods:
                assert fn.returns and ast.unparse(fn.returns) == "None"
                for arg in ast.walk(fn.args):
                    if not isinstance(arg, ast.arg) or arg.arg == "self":
                        continue
                    assert arg.annotation and ast.unparse(arg.annotation) not in {"object", "Any"}
                    role = ast.unparse(arg.annotation)
                    if module is sqlfunc and role == "_Scalar":
                        scalar_positions.add((node.name, arg.arg))
                    if module is sqlfunc and any(r in role for r in ("_Identifier", "_Value", "_Interval")):
                        special_roles[node.name, arg.arg] = role
                    if module is sqlintv:
                        assert role == ("int" if "_" in node.name else "_Scalar")
            if not methods:
                assert module is sqltype and not inspect.signature(cls).parameters
                reject_pickle(cls())
            elif len(methods) == 1:
                assert not methods[0].decorator_list
                check_signature(cls, methods[0], method=True)
                if module is sqlintv:
                    reject_pickle(cls(*([1] * (len(methods[0].args.args) - 1))))
            else:
                assert all([ast.unparse(d) for d in f.decorator_list] == ["overload"] for f in methods)
                if node.name in combinations:
                    assert len(methods) == combinations.pop(node.name)
                    check_combinations(cls, methods)
                else:
                    prefix_counts[check_prefixes(cls, methods), len(methods)] += 1
    assert not combinations and prefix_counts == {(2, 2): 36, (3, 2): 3, (4, 3): 3}
    assert special_roles == {
        ("MATCH", "columns"): "list[_Identifier] | tuple[_Identifier, ...]", ("MATCH", "search"): "_Value",
        ("DEFAULT", "column"): "_Identifier", ("VALUES", "column"): "_Identifier",
        ("DATE_ADD", "interval"): "_Interval", ("DATE_SUB", "interval"): "_Interval",
        ("ADDDATE", "days"): "_Scalar | _Interval", ("SUBDATE", "days"): "_Scalar | _Interval",
    }
    assert len(scalar_positions) == 684
    # MATCH uses a data-only operand instead of the broader scalar role.
    assert len({name for name, _ in scalar_positions} | {"MATCH"}) == 366
    assert sqltype.JSON is sqlaero.JSON
    json_constructor, = [f for f in native_classes()["JSON"].body if isinstance(f, ast.FunctionDef)
                         and f.name == "__new__"]
    check_signature(sqltype.JSON, json_constructor, method=True)
    assert len(seen | {sqlaero.JSON}) == 452
    check_combinations(sqlaero.Column, [fn for fn in native_classes()["Column"].body
                                       if isinstance(fn, ast.FunctionDef) and fn.name == "__init__"])


def check_combinations(cls: Any, methods: list[ast.FunctionDef]) -> None:
    signature = inspect.signature(cls)
    expected = {
        "Column": "(name, *, table=None, database=None)",
        "CAST": "(value, target, *, at_utc=False)",
        "CONVERT": "(value, target=Ellipsis, *, using=None)",
        "COUNT": "(*values, distinct=False)",
        "DECIMAL": "(precision=None, scale=None)",
        "LAG": "(value, offset=Ellipsis, default=Ellipsis, *, null_treatment=None)",
        "LEAD": "(value, offset=Ellipsis, default=Ellipsis, *, null_treatment=None)",
        "JSON_SEARCH": "(document, mode, search, escape_char=Ellipsis, *paths)",
        "JSON_OBJECT": "(*key_values)",
        "JSON_VALUE": "(document, path, *, returning=None, on_empty=None, on_error=None)",
    }
    assert str(signature) == expected[cls.__name__]
    # Each string is an independent argument list, including positional-only
    # boundaries, omitted defaults and literal constraints on each branch.
    window = (
        "self, value: _Scalar, *, null_treatment: Literal['RESPECT NULLS'] | None=None",
        "self, value: _Scalar, offset: int, default: _Scalar=..., *, null_treatment: Literal['RESPECT NULLS'] | None=None",
    )
    branches = {
        "Column": ("self, name: str, *, table: None=None, database: None=None",
                   "self, name: str, *, table: str, database: str | None=None"),
        "CAST": ("self, value: _Scalar, target: _Target, *, at_utc: Literal[False]=False",
                 "self, value: _Scalar, target: _sqltype.DATETIME | type[_sqltype.DATETIME], *, at_utc: bool"),
        "CONVERT": ("self, value: _Scalar, target: _Target, *, using: None=None", "self, value: _Scalar, *, using: str"),
        "COUNT": ("self, *, distinct: Literal[False]=False",
                  "self, value: _Scalar, /, *, distinct: bool=False",
                  "self, value: _Scalar, second: _Scalar, /, *values: _Scalar, distinct: Literal[True]"),
        "DECIMAL": ("self, precision: None=None, scale: None=None", "self, precision: int, scale: int | None=None"),
        "LAG": window,
        "LEAD": window,
        "JSON_SEARCH": ("self, document: _Scalar, mode: _Scalar, search: _Scalar",
                        "self, document: _Scalar, mode: _Scalar, search: _Scalar, escape_char: str | None, *paths: _Scalar"),
        "JSON_OBJECT": ("self", "self, key: _Scalar, value: _Scalar, /, *key_values: _Scalar"),
        "JSON_VALUE": (
            "self, document: _Scalar, path: str, *, returning: _JsonValueTarget | None=None, "
            "on_empty: Literal['null', 'error'] | None=None, on_error: _JsonPolicy | None=None",
            "self, document: _Scalar, path: str, *, returning: _JsonValueTarget | None=None, "
            "on_empty: _JsonDefault, on_error: _JsonPolicy | None=None",
        ),
    }
    assert tuple(ast.unparse(fn.args) for fn in methods) == branches[cls.__name__], cls
    names: set[str] = set()
    for method in methods:
        positional: list[object] = []
        keywords: dict[str, object] = {}
        for name, kind, optional in parameter_shape(method)[1:]:
            if kind == inspect.Parameter.POSITIONAL_ONLY:
                positional.append(1)
                continue
            assert signature.parameters[name].kind == kind
            names.add(name)
            if kind == inspect.Parameter.VAR_POSITIONAL:
                positional.append(1)
            elif kind == inspect.Parameter.POSITIONAL_OR_KEYWORD:
                positional.append(1)
            else:
                keywords[name] = True
            if optional:
                assert signature.parameters[name].default is not inspect.Parameter.empty
        signature.bind(*positional, **keywords)
    assert names == signature.parameters.keys()


def test_combination_runtime_contracts() -> None:
    column = sqlaero.Column("id", table="t", database="db")
    for value in (sqlfunc.DEFAULT(column), sqlfunc.MATCH([column], "term"), sqlfunc.DATE_ADD(1, sqlintv.DAY(1)),
                  sqlfunc.COUNT(), sqlfunc.COUNT(1), sqlfunc.COUNT(1, 2, distinct=True),
                  sqlfunc.CAST(1, sqltype.DATETIME, at_utc=True), sqlfunc.CAST(1, sqltype.DATE),
                  sqlfunc.CONVERT(1, sqltype.DECIMAL(9, 2)), sqlfunc.CONVERT("x", using="utf8mb4"),
                  sqlfunc.JSON_SEARCH("{}", "one", "x"), sqlfunc.JSON_SEARCH("{}", "one", "x", None, "$"),
                  sqlfunc.LAG(1), sqlfunc.LEAD(1, 2, None)):
        reject_pickle(value)
    invalid: list[tuple[Any, tuple[object, ...], dict[str, object], type[Exception]]] = [
        (sqlfunc.DEFAULT, ("id",), {}, TypeError), (sqlfunc.MATCH, ([column], column), {}, TypeError),
        (sqlfunc.ABS, (sqlintv.DAY(1),), {}, TypeError), (sqlfunc.DATE_ADD, (1, 1), {}, TypeError),
        (sqlintv.DAY, ([],), {}, TypeError), (sqlfunc.LAG, (1,), {"default": 1}, TypeError),
        (sqlfunc.LEAD, (1,), {"default": 1}, TypeError), (sqlfunc.COUNT, (), {"distinct": True}, TypeError),
        (sqlfunc.COUNT, (1, 2), {"distinct": False}, TypeError),
        (sqlfunc.COUNT, (1, 2), {}, TypeError), (sqlfunc.CAST, (1, sqltype.DATE), {"at_utc": True}, ValueError),
        (sqlfunc.CONVERT, (1,), {}, ValueError), (sqlfunc.CONVERT, (1, sqltype.DATE), {"using": "utf8mb4"}, ValueError),
        (sqlfunc.JSON_SEARCH, ("{}", "one", "x", 1), {}, TypeError), (sqltype.DECIMAL, (), {"scale": 2}, ValueError),
        (sqlaero.Column, ("id",), {"database": "db"}, ValueError), (retry.RetryRule, (), {}, ValueError),
        (retry.Retry, (), {}, ValueError), (retry.retry, (), {}, ValueError),
        (sqlaero.SSL, (), {"mode": "PREFERRED"}, ValueError),
        (sqlaero.Compression, (), {"algorithms": "gzip"}, ValueError),
    ]
    for constructor, args, kwargs, exception in invalid:
        with pytest.raises(exception):
            constructor(*args, **kwargs)


type Raises = set[tuple[str, int | None]]


def parse_raises(doc: str, location: str) -> Raises:
    assert doc.count("Raises:") == 1, location
    section = dedent(doc.partition("Raises:")[2]).strip()
    assert section and section.isascii(), location
    facts: Raises = set()
    for entry in re.split(r"\n(?=\S)", section):
        name, separator, detail = entry.partition(": ")
        assert separator and detail.strip() and name.isidentifier(), (location, entry)
        exception = next((getattr(module, name) for module in (builtins, asyncio, errors)
                          if hasattr(module, name)), None)
        assert isinstance(exception, type) and issubclass(exception, BaseException), (location, name)
        numbers = re.findall(r"\b[0-9]{5,}\b", detail)
        if not numbers:
            facts.add((name, None))
        for number in numbers:
            code = int(number)
            assert code in error_codes.SQLAeroErrorCode, (location, code)
            member = error_codes.SQLAeroErrorCode(code)
            assert (member.__doc__ or "").endswith(f"exception class {name}."), (location, name, member)
            facts.add((name, code))
    return facts


def installed_raises() -> dict[str, str]:
    docs: dict[str, str] = {}
    for path in PACKAGE.glob("*.pyi"):
        tree = installed_tree(path.name)
        prefix = "" if path.stem == "_sqlaero" else path.stem + "."
        for parent in [tree, *(n for n in tree.body if isinstance(n, ast.ClassDef))]:
            container = prefix.rstrip(".") if isinstance(parent, ast.Module) else prefix + parent.name
            doc = ast.get_docstring(parent) or ""
            if "Raises:" in doc:
                docs[container] = doc
            seen: set[str] = set()
            for fn in parent.body:
                if not isinstance(fn, (ast.FunctionDef, ast.AsyncFunctionDef)):
                    continue
                key = f"{container}.{fn.name}" if container else fn.name
                if any(isinstance(d, ast.Attribute) and d.attr == "setter" for d in fn.decorator_list):
                    key += ".setter"
                doc = ast.get_docstring(fn) or ""
                if "Raises:" in doc:
                    assert key not in seen, f"Only the first overload may document {key}"
                    docs[key] = doc
                seen.add(key)
    return docs


def check_raises(docs: dict[str, str]) -> None:
    facts = {name: parse_raises(doc, name) for name, doc in docs.items()}
    required = {
        "connect", "aconnect", "json_dumps", "Vector", "Vector.from_bytes", "Vector.to_numpy",
        "Geometry.from_wkb", "Geometry.from_raw", "retry.retry", "CustomEscape", "Column.__init__",
        "JSON.__new__", "RetryRule.__init__", "Retry.__init__", "SSL.__init__", "Compression.__init__",
        "ConnectOptions.__init__", "ConnectOptions.from_url", "ConnectOptions.replace",
        "SQLAeroError.__init__", "Columns.__getitem__", "Columns.__iter__", "TLSCertificate",
        "sqlfunc", "sqlintv", "sqltype", "sqltype.DECIMAL.__init__", "_AsyncAcquire.__await__",
        "_AsyncAcquire.__aenter__", "_AsyncAcquire.__aexit__", "Connection", "AsyncConnection",
        "_CursorCore", "_AsyncCursorCore", "Pool", "AsyncPool", "_Transaction", "_AsyncTransaction",
    }
    required.update(f"sqlfunc.{name}.__init__" for name in (
        "CAST", "CONVERT", "JSON_OBJECT", "JSON_SEARCH", "JSON_VALUE", "COUNT", "GROUP_CONCAT", "LAG", "LEAD",
    ))
    required.update(f"Connection.{name}" for name in (
        "cursor", "transaction", "escape", "commit", "rollback", "begin", "ping", "close", "decode_json",
        "set_autocommit", "show_warnings", "schedule_close", "__enter__", "__exit__",
    ))
    required.update(f"_CursorCore.{name}" for name in (
        "execute", "executemany", "load_local", "mogrify", "callproc", "fetchone", "fetchmany", "fetchall",
        "nextset", "scroll", "close", "__next__", "__enter__", "__exit__", "decode_json", "call_output_params",
    ))
    required.update(f"Pool.{name}" for name in ("open", "close", "acquire", "transaction", "stats"))
    # Derive obligations from declarations, independently of the docs being tested.
    # Simple getters use class-level documentation. These getters also document
    # operation-specific failures, separately from their corresponding setters.
    documented_getters = {
        "Connection": {"multi_statements", "net_read_timeout", "net_write_timeout", "wait_timeout",
                       "innodb_lock_wait_timeout", "autocommit", "decode_json"},
        "_CursorCore": {"call_output_params", "decode_json"},
    }
    documented_getters["AsyncConnection"] = documented_getters["Connection"]
    documented_getters["_AsyncCursorCore"] = documented_getters["_CursorCore"]
    # The Vector constructor is covered on its class. The remaining exceptions
    # are infallible protocols or diagnostic helpers outside the public API.
    without_section = {
        "Vector.__new__", "Columns.__len__", "_CursorCore.__iter__", "Vector.__len__",
        "_EncodedValue.__len__", "_EncodedValue.to_bytes", "_ValueEncoder.encode", "_ValueEncoder.encode_json",
        "_Rows.fetchone", "_Rows.fetchmany", "_Rows.fetchall", "_Rows.close", "_Rows.__iter__", "_Rows.__next__",
    }
    without_section.update(f"{name}.__repr__" for name in (
        "SSL", "TLSInfo", "TLSCertificate", "Compression", "Geometry", "Vector",
    ))
    without_section.update(f"{name}.__str__" for name in ("TLSInfo", "TLSCertificate", "Compression"))
    without_section.update(f"{name}.{method}" for name in ("Geometry", "Vector")
                           for method in ("__eq__", "__ne__", "__hash__"))
    classes = native_classes()
    entry_points: set[str] = set()
    for owner, node in classes.items():
        for fn in node.body:
            if not isinstance(fn, (ast.FunctionDef, ast.AsyncFunctionDef)):
                continue
            decorators = {ast.unparse(d) for d in fn.decorator_list}
            if "property" in decorators and fn.name not in documented_getters.get(owner, set()):
                continue
            key = f"{owner}.{fn.name}"
            if f"{fn.name}.setter" in decorators:
                key += ".setter"
            entry_points.add(key)
    assert without_section <= entry_points, without_section - entry_points
    required.update(entry_points - without_section)
    required.update({"PoolStats", "_AsyncAcquire", "_AsyncPoolTransaction"})
    assert required <= facts.keys(), required - facts.keys()

    loop_error = ("InterfaceError", 65560)
    cancellation = ("CancelledError", None)
    # Async ownership and cancellation are exclusive to these endpoints.
    # RetryAttempt has async context methods but no loop-bound operation.
    loop_owners = {"_AsyncAcquire", "_AsyncTransaction", "_AsyncPoolTransaction", "AsyncPool",
                   "AsyncConnection", "_AsyncCursorCore"}
    cancellable = {"aconnect"}
    cancellable.update(f"{owner}.{fn.name}" for owner in loop_owners for fn in classes[owner].body
                       if isinstance(fn, ast.AsyncFunctionDef))
    loop_bound = cancellable | loop_owners | {"_AsyncCursorCore.__aiter__"}
    assert {key for key, values in facts.items() if loop_error in values} == loop_bound
    assert {key for key, values in facts.items() if cancellation in values} == cancellable
    assert {key for key, values in facts.items() if ("StopAsyncIteration", None) in values} == {
        "_AsyncCursorCore.__anext__",
    }
    assert facts["aconnect"] - facts["connect"] == {loop_error, cancellation}
    assert not facts["connect"] - facts["aconnect"]
    for sync, asynchronous in (("Connection", "AsyncConnection"), ("_CursorCore", "_AsyncCursorCore"),
                               ("Pool", "AsyncPool"), ("_Transaction", "_AsyncTransaction")):
        assert facts[asynchronous] - facts[sync] == {loop_error}, sync
        assert not facts[sync] - facts[asynchronous], sync
    assert facts["Retry.__iter__"] == facts["Retry.__aiter__"]
    for method in ("enter", "exit"):
        assert facts[f"RetryAttempt.__{method}__"] == facts[f"RetryAttempt.__a{method}__"]
    counterparts = {"__enter__": "__aenter__", "__exit__": "__aexit__", "__next__": "__anext__",
                    "__iter__": "__aiter__"}
    for sync, asynchronous in (("Connection", "AsyncConnection"), ("Pool", "AsyncPool"),
                               ("_CursorCore", "_AsyncCursorCore"), ("_Transaction", "_AsyncTransaction"),
                               ("_PoolTransaction", "_AsyncPoolTransaction")):
        sync_docs = {key.removeprefix(sync + "."): value for key, value in facts.items()
                     if key.startswith(sync + ".")}
        async_docs = {key.removeprefix(asynchronous + "."): value for key, value in facts.items()
                      if key.startswith(asynchronous + ".")}
        if sync == "_CursorCore":
            # Starting async iteration checks loop ownership synchronously.
            assert async_docs.pop("__aiter__") == {loop_error}
        assert {counterparts.get(key, key) for key in sync_docs} == async_docs.keys(), sync
        async_methods = {fn.name for fn in classes[asynchronous].body if isinstance(fn, ast.AsyncFunctionDef)}
        for name, declared in sync_docs.items():
            other = counterparts.get(name, name)
            additions: Raises = set()
            removals: Raises = set()
            if other in async_methods:
                additions.update((loop_error, cancellation))
            if name == "__next__":
                removals.add(("StopIteration", None))
                additions.add(("StopAsyncIteration", None))
            if sync == "_CursorCore" and name == "mogrify":
                # Only the async preview takes an exclusive cursor operation guard.
                additions.add(("InterfaceBusyError", 65546))
            assert async_docs[other] - declared == additions, (sync, name, async_docs[other] - declared)
            assert declared - async_docs[other] == removals, (sync, name, declared - async_docs[other])


def test_installed_raises_contract() -> None:
    check_raises(installed_raises())
    for target in (sqlaero.Vector, sqlaero.Geometry.from_raw, sqlaero.Geometry.from_wkb, retry.retry):
        assert "Raises:" not in (inspect.getdoc(target) or "")


@pytest.mark.parametrize("mutation", [
    "unknown", "deleted", "owner", "asymmetry", "missing", "sync_cancel", "sync_loop", "both_missing", "pickle",
])
def test_raises_rejects_drift(mutation: str) -> None:
    docs = installed_raises()
    check_raises(docs)
    key = "_CursorCore.fetchone"
    original = docs.copy()
    if mutation == "sync_cancel":
        docs["connect"] += "\n    CancelledError: The caller cancels the operation."
        assert ("CancelledError", None) in parse_raises(docs["connect"], "connect")
    elif mutation == "sync_loop":
        docs["Connection.commit"] += "\nInterfaceError: The operation runs on a foreign loop (65560)."
        assert ("InterfaceError", 65560) in parse_raises(docs["Connection.commit"], "Connection.commit")
    elif mutation == "both_missing":
        del docs["Connection.create_savepoint"]
        del docs["AsyncConnection.create_savepoint"]
    elif mutation == "pickle":
        del docs["TLSInfo.__reduce__"]
    elif mutation == "missing":
        del docs["connect"]
    elif mutation == "unknown":
        docs[key] = original[key].replace("DataError:", "UnknownError:")
    elif mutation == "deleted":
        docs[key] = original[key].replace("DataError:", ":")
    elif mutation == "owner":
        docs[key] = original[key].replace("65545", "65547")
    else:
        docs[key] = original[key].replace("65545", "65536")
    assert docs != original
    with pytest.raises(AssertionError):
        check_raises(docs)


def test_reused_acquisition_validates_on_first_await() -> None:
    from tests._support.commands import quit_only
    from tests._support.loopback import capture

    async def reuse(options: sqlaero.ConnectOptions) -> None:
        acquisition = sqlaero.aconnect(options)
        async with acquisition:
            pending = acquisition.__aenter__()
            with pytest.raises(errors.InterfaceError) as failure:
                await pending
            assert failure.value.code == 65537

    with capture(quit_only) as options:
        asyncio.run(reuse(options))
