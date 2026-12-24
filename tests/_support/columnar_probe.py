"""Cold columnar selection checks in a fresh interpreter."""

import sys
from typing import Any

import pytest

from .mysql_env import live
from .providers import columnar_rows as rows, kind, questions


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
    import sqlaero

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
