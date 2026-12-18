"""Offline catalog checks and complete owned-server recipe coverage."""
from collections import Counter
import importlib.util
import json
from pathlib import Path
import subprocess
import sys
from typing import Any

import pytest
from test_local_infile import local_server as local_server
from test_public_connection import requires_mysql

TOOLS = Path(__file__).resolve().parents[1] / "tools"


def script(name: str, *args: str) -> subprocess.CompletedProcess[str]:
    return subprocess.run([sys.executable, str(TOOLS / name), *args],
                          capture_output=True, text=True, timeout=120)


def test_catalog() -> None:
    result = script("benchmark.py", "list")
    assert result.returncode == 0, result.stderr
    cases: list[dict[str, Any]] = json.loads(result.stdout)
    ids = {item["id"] for item in cases}
    assert len(ids) == len(cases)
    counts = Counter(item["family"] for item in cases)
    assert counts["feature"] == 30 and counts["tls"] == 6
    assert counts["pool"] == 8 and counts["local-memory"] == counts["concurrent"] == 4
    assert counts["cache"] == 12
    assert counts["spatial"] == 8 + int(importlib.util.find_spec("numpy") is not None)
    assert not any(name.startswith("spatial/84/vector") for name in ids)
    for package, provider in (("pyarrow", "Arrow"), ("pandas", "Pandas"), ("polars", "Polars")):
        present = importlib.util.find_spec(package) is not None
        if package == "pandas":
            present = present and importlib.util.find_spec("pyarrow") is not None
        for prefix in ("", "SS"):
            assert sum(f"/{prefix}{provider}Cursor/" in name for name in ids) == (8 if present else 0)


@requires_mysql
def test_recipes(local_server: str) -> None:
    spec = importlib.util.spec_from_file_location("wave_benchmark", TOOLS / "benchmark.py")
    assert spec and spec.loader
    runner = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = runner
    spec.loader.exec_module(runner)
    native = runner.load_native(None)
    for case in runner.wave_cases():
        if case.value["server"] != local_server:
            continue
        sessions: dict[str, Any] = {}
        try:
            task = runner.target(case, native, None, sessions)
            if task.prepare:
                task.prepare(1)
            runner.fingerprint(task.call())
            if task.finish:
                task.finish()
        finally:
            for session in sessions.values():
                session.close()


@pytest.mark.parametrize("threads", [2, 8])
@pytest.mark.parametrize("mode", ["dedicated-select", "pool-select"])
@requires_mysql
def test_parallel(tmp_path: Path, mode: str, threads: int, local_server: str) -> None:
    result = script("benchmark.py", "parallel", "--case", f"concurrent/{local_server}/{mode}",
                    "--threads", str(threads), "--calls", "3", "--cycles", "1",
                    "--output", str(tmp_path))
    if sys.platform == "win32":
        assert result.returncode and "RuntimeError: Formal resource-based" in result.stderr
        return
    assert result.returncode == 0, result.stderr
    trial = json.loads((tmp_path / "parallel-trials.jsonl").read_text())
    assert trial["complete"] and trial["total_calls"] == threads * 3
    if mode == "pool-select":
        stats = trial["pool_stats"]
        assert trial["pool_stats_delta"]["acquires"] == threads * 3
        assert stats["timeouts"] == stats["discards"] == 0
    else:
        assert "pool_stats" not in trial


def test_reference_cli() -> None:
    listing = script("benchmark_reference.py", "--list")
    assert listing.returncode == 0, listing.stderr
    assert json.loads(listing.stdout) == ["ref/connect", "ref/select-short", "ref/fetch-wide",
                                         "ref/executemany", "ref/concurrent-select"]
    smoke = script("benchmark_reference.py", "--smoke")
    assert smoke.returncode == 0, smoke.stderr
    probes = json.loads(smoke.stdout)
    assert probes["sqlaero"]["status"] == "ok"
    for name in ("pymysql", "MySQLdb"):
        if importlib.util.find_spec(name) is None:
            assert probes[name]["status"] == "unavailable" and probes[name]["reason"]


@pytest.fixture
def reference() -> Any:
    spec = importlib.util.spec_from_file_location("reference", TOOLS / "benchmark_reference.py")
    assert spec and spec.loader
    reference = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(reference)
    return reference


def test_reference_gil_guard(reference: Any, monkeypatch: pytest.MonkeyPatch) -> None:
    states = iter((False, True))
    monkeypatch.setattr(reference, "gil", lambda: next(states))
    probe = reference.worker("sqlaero", "84", "ref/connect", 1)
    assert probe["status"] == "gil_reenabled_excluded" and "wall_ns" not in probe


def test_reference_groups(reference: Any, tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    def child(driver: str, server: str, case: str = "", threads: int = 1) -> dict[str, Any]:
        if driver == "MySQLdb":
            assert not case
            return {"status": "unavailable", "reason": "not installed"}
        return dict(driver=driver, server=server, case=case, threads=threads, status="ok",
                    version="1", artifact=driver, sha256=driver, before_import=False,
                    calls_per_second=threads * (50 if driver == "pymysql" else 100))

    monkeypatch.setattr(reference, "child", child)
    monkeypatch.setattr(sys, "argv", ["reference", "--threads", "1,2", "--cycles", "1",
                                     "--output", str(tmp_path)])
    reference.main()
    summary = json.loads((tmp_path / "summary.json").read_text())
    assert summary["probes"]["MySQLdb"]["status"] == "unavailable"
    paired = summary["results"]["ref/concurrent-select/2"]["pymysql"]
    assert paired["median_relative_to_sqlaero"] == 0.5
    assert paired["scaling"] == 2 and paired["iqr"] == 0
    rows = [json.loads(line) for line in (tmp_path / "trials.jsonl").read_text().splitlines()]
    assert len(rows) == 24
    assert [row["driver"] for row in rows[:4]] == ["sqlaero", "pymysql", "pymysql", "sqlaero"]
