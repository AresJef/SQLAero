"""Validate public installed declarations against actual native boundaries."""

# Private import is used only to verify public identity-preserving re-exports.
# pyright: reportPrivateUsage=false

import ast
from importlib import metadata
import inspect
import json
from collections.abc import Callable
from pathlib import Path
import subprocess
import sys
from typing import Any

import pytest

import sqlaero
from sqlaero import Connection, Cursor, error_codes, retry, sqlfunc, sqlintv, sqltype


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
"""], check=True)


@pytest.mark.parametrize("cursor", ["ArrowCursor", "PandasCursor", "PolarsCursor"])
def test_columnar_selector_protocol(tmp_path: Path, cursor: str) -> None:
    """Exercise both factories and both wrong families even without provider stubs."""
    _check_columnar_selector(
        tmp_path, cursor, selector_import=f"from sqlaero.typing import {cursor}Selector",
        selector="selector", parameter=f"selector: {cursor}Selector",
    )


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
        _check_columnar_selector(
            tmp_path, cursor, selector_import=f"import {provider} as provider",
            selector=f"provider.{selector}",
        )


def _check_columnar_selector(
    tmp_path: Path, cursor: str, *, selector_import: str, selector: str, parameter: str = "",
) -> None:
    template = Path(__file__).with_name("typechecking") / "columnar_provider.py.txt"
    consumer = template.read_text(encoding="utf-8").format(
        selector_import=selector_import, selector=selector, cursor=cursor,
        parameter=f", {parameter}" if parameter else "",
    )
    (tmp_path / "provider.py").write_text(consumer, encoding="utf-8")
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
    (tmp_path / "negative.py").write_text("\n".join(negative), encoding="utf-8")
    configuration = tmp_path / "pyrightconfig.json"
    configuration.write_text(json.dumps({
        "include": ["provider.py", "negative.py"], "typeCheckingMode": "strict", "pythonVersion": "3.13",
        "extraPaths": [str(Path(sqlaero.__file__).parent.parent)],
    }))
    result = subprocess.run(
        ["pyright", "--outputjson", "--pythonpath", sys.executable, "--project", str(configuration)],
        text=True, capture_output=True, timeout=30, check=False,
    )
    report: dict[str, Any] = json.loads(result.stdout)
    diagnostics = report["generalDiagnostics"]
    assert result.returncode == 1 and len(diagnostics) == 2, result.stdout + result.stderr
    assert all(Path(entry["file"]).name == "negative.py"
               and entry["rule"] == "reportAssignmentType" for entry in diagnostics), result.stdout
    assert {entry["range"]["start"]["line"] for entry in diagnostics} == {3, 4}, result.stdout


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


def test_installed_types_reject_forbidden_construction_and_subclassing(tmp_path: Path) -> None:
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
    negative.append(READ_ONLY_CASE)
    (tmp_path / 'positive.py').write_text(positive)
    sample = Path(__file__).with_name('typechecking') / 'columnar_positive.py'
    (tmp_path / 'columnar.py').write_text(sample.read_text(encoding='utf-8'))
    (tmp_path / 'negative.py').write_text('\n'.join(negative) + '\n')
    settings = {'include': ['positive.py', 'columnar.py', 'negative.py'], 'typeCheckingMode': 'strict',
                'pythonVersion': f'{sys.version_info.major}.{sys.version_info.minor}',
                'extraPaths': [str(Path(sqlaero.__file__).parent.parent)]}
    configuration = tmp_path / 'pyrightconfig.json'
    configuration.write_text(json.dumps(settings))
    result = subprocess.run(['pyright', '--outputjson', '--pythonpath', sys.executable,
                             '--project', str(configuration)], text=True, capture_output=True,
                            timeout=30, check=False)
    report: dict[str, Any] = json.loads(result.stdout)
    errors = [entry for entry in report['generalDiagnostics'] if entry['severity'] == 'error']
    expected_count = len(constructors) + len(final_classes) + 1
    assert result.returncode == 1 and len(errors) == expected_count, result.stdout + result.stderr
    assert all(Path(entry['file']).name == 'negative.py' for entry in errors), result.stdout
    assert {entry['range']['start']['line'] for entry in errors} == set(
        range(len(imports), len(imports) + expected_count)
    ), result.stdout


def test_installed_escape_alias_keeps_optional_families_and_rejects_forbidden_roots(tmp_path: Path) -> None:
    """Check the installed stub, including an environment without provider imports."""
    (tmp_path / "positive.py").write_text('''from datetime import datetime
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
    (tmp_path / "negative.py").write_text('''from sqlaero import Cursor
class Unsupported: pass
def rejected(cursor: Cursor) -> None:
    cursor.execute("SELECT %s", bytearray(b"x"))
    cursor.execute("SELECT %s", memoryview(b"x"))
    cursor.execute("SELECT %s", Unsupported())
''')
    configuration = tmp_path / "pyrightconfig.json"
    configuration.write_text(json.dumps({
        "include": ["positive.py", "negative.py"], "typeCheckingMode": "strict",
        "pythonVersion": f"{sys.version_info.major}.{sys.version_info.minor}",
        "extraPaths": [str(Path(sqlaero.__file__).parent.parent)],
    }))
    result = subprocess.run(
        ["pyright", "--outputjson", "--pythonpath", sys.executable, "--project", str(configuration)],
        text=True, capture_output=True, timeout=30, check=False,
    )
    report: dict[str, Any] = json.loads(result.stdout)
    errors = [entry for entry in report["generalDiagnostics"] if entry["severity"] == "error"]
    assert result.returncode == 1 and len(errors) == 3, result.stdout + result.stderr
    assert all(Path(entry["file"]).name == "negative.py" for entry in errors), result.stdout
    assert {entry["range"]["start"]["line"] for entry in errors} == {3, 4, 5}


def test_installed_json_value_returning_matches_the_runtime_targets(
    tmp_path: Path, record_property: Callable[[str, object], None],
) -> None:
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
    ]
    negative = [
        "from sqlaero import sqlfunc, sqltype",
        'sqlfunc.JSON_VALUE("{}", "$.price", returning=sqltype.POINT)',
        'sqlfunc.JSON_VALUE("{}", "$.price", returning=sqltype.BINARY(4))',
        'sqlfunc.JSON_VALUE("{}", "$.price", returning=sqltype.JSON({}))',
        'sqlfunc.JSON_VALUE("{}", 3)',
    ]
    for name, lines in (("positive.py", positive), ("negative.py", negative)):
        (tmp_path / name).write_text("\n".join(lines) + "\n", encoding="utf-8")

    configuration = tmp_path / "pyrightconfig.json"
    configuration.write_text(json.dumps({
        "include": ["positive.py", "negative.py"], "typeCheckingMode": "strict",
        "pythonVersion": f"{sys.version_info.major}.{sys.version_info.minor}",
        "extraPaths": [str(Path(sqlaero.__file__).parent.parent)],
    }), encoding="utf-8")
    result = subprocess.run(
        ["pyright", "--outputjson", "--pythonpath", sys.executable, "--project", str(configuration)],
        text=True, capture_output=True, timeout=30, check=False,
    )
    report: dict[str, Any] = json.loads(result.stdout)
    diagnostics = report["generalDiagnostics"]
    record_property("f4_installed_stub", str(Path(sqlaero.__file__).with_name("sqlfunc.pyi")))
    record_property("f4_pyright_report", result.stdout)
    assert result.returncode == 1 and len(diagnostics) == len(negative) - 1, result.stdout + result.stderr
    assert all(Path(entry["file"]).name == "negative.py" and entry["severity"] == "error"
               and entry["rule"] == "reportArgumentType" for entry in diagnostics), result.stdout
    assert {entry["range"]["start"]["line"] for entry in diagnostics} == set(range(1, len(negative)))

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
        "pythonVersion": f"{sys.version_info.major}.{sys.version_info.minor}",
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
        actual = " ".join((inspect.getdoc(runtime) or "").split())
        expected = " ".join((ast.get_docstring(node) or "").split())
        assert actual == expected, node.name
        for phrase in phrases:
            assert phrase in actual, (node.name, phrase)

    for cls in (sqlaero.Geometry, sqlaero.Vector):
        declaration = classes[cls.__name__]
        if cls is sqlaero.Vector:
            assert inspect.getdoc(cls) == ast.get_docstring(declaration)
        for member in declaration.body:
            if isinstance(member, ast.FunctionDef) and (
                cls is sqlaero.Vector or member.name in ("from_wkb", "from_raw")
            ):
                expected = ast.get_docstring(member)
                assert expected and inspect.getdoc(getattr(cls, member.name)) == expected, member.name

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
        "venvPath": ".", "venv": "empty", "pythonVersion": "3.13",
    }))
    (tmp_path / "empty/lib/python3.13/site-packages").mkdir(parents=True)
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

    assert metadata.version("sqlaero") == "0.2.0b7"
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


def test_installed_async_protocols(tmp_path: Path) -> None:
    samples = Path(__file__).with_name("typechecking")
    positive = (samples / "async_positive.py").read_text(encoding="utf-8")
    negative = (samples / "async_negative.py.txt").read_text(encoding="utf-8")
    (tmp_path / "positive.py").write_text(positive, encoding="utf-8")
    (tmp_path / "negative.py").write_text(negative, encoding="utf-8")
    configuration = tmp_path / "pyrightconfig.json"
    configuration.write_text(json.dumps({
        "include": ["positive.py", "negative.py"],
        "typeCheckingMode": "strict", "pythonVersion": "3.13",
        "extraPaths": [str(Path(sqlaero.__file__).parent.parent)],
    }), encoding="utf-8")
    result = subprocess.run(
        ["pyright", "--outputjson", "--pythonpath", sys.executable, "--project", str(configuration)],
        text=True, capture_output=True, timeout=30, check=False,
    )
    assert result.returncode == 1, result.stdout + result.stderr
    diagnostics = json.loads(result.stdout)["generalDiagnostics"]
    assert all(Path(item["file"]).name == "negative.py" for item in diagnostics), result.stdout
    expected = {index for index, line in enumerate(negative.splitlines()) if line.endswith("# reject")}
    rejected = {item["range"]["start"]["line"] for item in diagnostics if item["severity"] == "error"}
    assert rejected == expected, result.stdout
