"""Verify the isolated declaration exercise through the installed public API."""

import hashlib
import inspect
import json
import os
from pathlib import Path
import sys

import sqlaero
from sqlaero import _sqlaero, sqlfunc, sqlintv


def main() -> None:
    assert sys._is_gil_enabled()
    assert "PI" not in sqlfunc.__all__ and not hasattr(sqlfunc, "PI")
    assert all(not hasattr(sqlfunc, name) for name in ("DISTANCE", "VECTOR_DISTANCE"))
    assert list(inspect.signature(sqlfunc.EXTRACT).parameters) == ["unit", "source"]
    assert list(inspect.signature(sqlintv.WEEK).parameters) == ["whole_weeks"]
    assert len(sqlfunc.__all__) == 410
    root = Path(os.environ["SQLAERO_TEST_MYSQL_ROOT"])
    observations = {}
    for label, expected in (("84", "8.4."), ("97", "9.7.")):
        state = json.loads((root / label / "state.json").read_text())
        with sqlaero.connect(
            unix_socket=root / f"{label}.sock", user="sqlaero", password=state["test_password"],
            database="sqlaero_test", autocommit=True,
        ) as connection, connection.cursor() as cursor:
            cursor.execute("SELECT VERSION()")
            version, = cursor.fetchone()
            assert version.startswith(expected)
            day = sqlfunc.DATE("2026-11-27")
            cursor.execute("SELECT %s,%s,%s", (
                sqlfunc.ABS(-7), sqlfunc.EXTRACT("YEAR", source=day),
                sqlfunc.DATE_ADD(day, sqlintv.WEEK(whole_weeks=2)),
            ))
            number, year, later = cursor.fetchone()
            assert (number, year, str(later)) == (7, 2026, "2026-12-11")
            observations[version] = [number, year, str(later)]
    native = Path(_sqlaero.__file__).resolve()
    assert native.is_relative_to(Path(sys.prefix))
    result = {
        "public_functions": len(sqlfunc.__all__),
        "removed": "PI",
        "native": str(native),
        "native_sha256": hashlib.sha256(native.read_bytes()).hexdigest(),
        "gil_enabled": sys._is_gil_enabled(),
        "observations": observations,
    }
    Path(sys.argv[1]).write_text(json.dumps(result, indent=2) + "\n")


if __name__ == "__main__":
    main()
