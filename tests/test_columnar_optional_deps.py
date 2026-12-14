"""Isolate provider imports in a fresh installed interpreter for each scenario."""

from pathlib import Path
import subprocess
import sys
from types import ModuleType
from typing import Any

import pytest
import sqlaero
from sqlaero.errors import NotSupportedError, SQLAeroErrorCode
from test_columnar_outputs import BACKENDS, kind, provider, rows
from test_public_connection import live, requires_mysql

pytestmark = [requires_mysql, pytest.mark.parametrize("label", ["84", "97"])]


def isolated(label: str, scenario: str) -> None:
    command = """
import sys
sys.path.insert(0, sys.argv[1])
optional = {'pyarrow', 'pandas', 'polars', 'numpy'}
assert optional.isdisjoint(sys.modules)
import sqlaero
assert optional.isdisjoint(sys.modules)
from test_columnar_optional_deps import exercise
exercise(sys.argv[2], sys.argv[3], optional)
"""
    subprocess.run([sys.executable, "-I", "-B", "-c", command,
                    str(Path(__file__).resolve().parent), label, scenario], check=True, timeout=60)


def questions(db: Any) -> int:
    with db.cursor() as observer:
        observer.execute("SHOW SESSION STATUS LIKE 'Questions'")
        return int(observer.fetchone()[1])


def rejected(db: Any, factory: Any, missing: str, extra: str) -> None:
    before = questions(db)
    for transaction in (False, True):
        with pytest.raises(ModuleNotFoundError) as error:
            if transaction:
                with db.transaction(factory):
                    pytest.fail("entered transaction")
            else:
                with db.cursor(factory) as cur:
                    cur.execute("SELECT 1")
        assert error.value.name == missing
        assert f"pip install 'sqlaero[{extra}]'" in str(error.value)
    assert questions(db) == before + 1


def exercise(label: str, scenario: str, optional: set[str]) -> None:
    assert optional.isdisjoint(sys.modules)
    modules: dict[str, Any] = sys.modules
    with live(label) as conn:
        db: Any = conn
        with db.cursor() as row:
            row.execute("SELECT 1")
            assert row.fetchone() == (1,)
        for factory in (db.cursor, db.transaction):
            for name in ("Table", "DataFrame"):
                with pytest.raises(TypeError):
                    factory(type(name, (), {}))
        assert optional.isdisjoint(sys.modules)
        if scenario == "missing":
            modules["pyarrow"] = None
            modules["polars"] = None
            modules["numpy"] = None
            rejected(db, sqlaero.ArrowCursor, "pyarrow", "arrow")
            rejected(db, sqlaero.PolarsCursor, "polars", "polars")
            # Keep other row operations usable while only the target cursor opts in.
            with db.cursor() as cur:
                cur.decode_vector = True
                before = questions(db)
                with pytest.raises(ModuleNotFoundError, match=r"sqlaero\[vector\]") as absent:
                    cur.execute("SELECT 1")
                assert absent.value.name == "numpy"
                assert questions(db) == before + 1
            del sys.modules["numpy"]
            __import__("pandas")
            rejected(db, sqlaero.PandasCursor, "pyarrow", "pandas")
            return
        if scenario == "Polars":
            modules["pyarrow"] = None
        else:
            modules["polars"] = None
        for streaming in (False, True):
            with db.cursor(kind(scenario, streaming)) as cur:
                cur.decode_vector = True
                cur.execute("SELECT 1 AS value")
                batch = cur.fetchall()
                if scenario == "Arrow":
                    assert "pandas" not in sys.modules
                if scenario == "Polars":
                    assert "numpy" not in sys.modules and sys.modules["pyarrow"] is None
                assert rows(batch, scenario) == [(1,)]


def test_missing(label: str) -> None:
    isolated(label, "missing")


@pytest.mark.parametrize("backend", BACKENDS)
def test_isolated(label: str, backend: str) -> None:
    provider(backend)
    isolated(label, backend)


@pytest.mark.parametrize("backend", BACKENDS)
def test_replaced(label: str, backend: str, monkeypatch: pytest.MonkeyPatch) -> None:
    module = provider(backend)
    with live(label) as conn:
        db: Any = conn
        with db.cursor(kind(backend, False)) as cur:
            cur.execute("SELECT 17")
            before = questions(db)
            with monkeypatch.context() as patch:
                patch.setitem(sys.modules, module.__name__, ModuleType(module.__name__))
                with pytest.raises(NotSupportedError) as error:
                    cur.execute("SELECT 23")
                assert error.value.code == SQLAeroErrorCode.OUTPUT_UNSUPPORTED == 65556
                assert questions(db) == before + 1
            assert rows(cur.fetchone(), backend) == [(17,)]
            cur.execute("SELECT 29")
            assert rows(cur.fetchone(), backend) == [(29,)]
        for package, version, minimum in VERSION_CASES[backend]:
            check_minimum(db, kind(backend, False), package, version, minimum, monkeypatch)


VERSION_CASES = {
    "Arrow": [("pyarrow", "14.9.0", "15.0.0")],
    "Pandas": [("pyarrow", "15.0.0", "16.0.0"), ("pandas", "2.2.1", "2.2.2")],
    "Polars": [("polars", version, "1.10.0") for version in ("1.9.0", "0.20.31", "1.10.0rc1")],
}


def check_minimum(db: Any, factory: Any, package: str, version: str | None,
                  minimum: str, monkeypatch: pytest.MonkeyPatch) -> None:
    module = __import__(package)
    before = questions(db)
    with db.cursor(factory) as cur, monkeypatch.context() as patch:
        if version is None:
            patch.delattr(module, "__version__")
        else:
            patch.setattr(module, "__version__", version)
        for action in (lambda: db.transaction(factory).__enter__(),
                       lambda: cur.execute("SELECT 1"),
                       lambda: cur.executemany("SELECT %s", [(1,), (2,)]),
                       lambda: cur.callproc("never_sent")):
            with pytest.raises(NotSupportedError) as error:
                action()
            assert error.value.code == SQLAeroErrorCode.OUTPUT_UNSUPPORTED == 65556
            assert f"{package} >= {minimum}" in str(error.value)
    assert questions(db) == before + 1
    if package == "pyarrow" and version == "15.0.0":
        with monkeypatch.context() as patch, db.cursor(sqlaero.ArrowCursor) as arrow:
            patch.setattr(module, "__version__", version)
            arrow.execute("SELECT 17")
            assert rows(arrow.fetchall(), "Arrow") == [(17,)]


@pytest.mark.parametrize("version", ["1.25.2", None])
def test_vector_minimum(label: str, version: str | None, monkeypatch: pytest.MonkeyPatch) -> None:
    with live(label, decode_vector=True) as conn:
        check_minimum(conn, sqlaero.Cursor, "numpy", version, "1.26.0", monkeypatch)
