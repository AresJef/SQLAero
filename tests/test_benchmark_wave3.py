"""Offline catalog checks and complete owned-server recipe coverage."""
from collections import Counter
import importlib.util
import json
from pathlib import Path
import subprocess
import sys
from typing import Any

import pytest
from tests._support.mysql_env import local_server as local_server, requires_mysql

pytestmark = pytest.mark.benchmark_tool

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


@pytest.fixture
def runner(monkeypatch: pytest.MonkeyPatch) -> Any:
    spec = importlib.util.spec_from_file_location("wave_benchmark", TOOLS / "benchmark.py")
    assert spec and spec.loader
    runner = importlib.util.module_from_spec(spec)
    monkeypatch.setitem(sys.modules, spec.name, runner)
    spec.loader.exec_module(runner)
    return runner


@requires_mysql
def test_recipes(local_server: str, runner: Any) -> None:
    native = runner.load_native(None)
    cases = [case for case in runner.wave_cases() if case.value["server"] == local_server]
    expected = {
        *(f"pool/{local_server}/{mode}" for mode in
          ("clean-checkout", "rollback-return", "reset-return", "acquire-select")),
        *(f"concurrent/{local_server}/{mode}" for mode in ("dedicated-select", "pool-select")),
        f"pool-contention/{local_server}/pool-contended",
        *(f"local-memory/{local_server}/{mode}/N10000" for mode in ("bytes", "file")),
        *(f"cache/{local_server}/{mode}{size}" for mode in ("text/cache", "prepared/cache", "prepared/churn")
          for size in (0, 64)),
        *(f"spatial/{local_server}/geometry/{mode}" for mode in ("decoded", "raw", "write")),
    }
    if local_server == "97":
        expected.update(f"spatial/97/vector/{mode}" for mode in ("raw", "write"))
        if importlib.util.find_spec("numpy"):
            expected.add("spatial/97/vector/decoded")
    for package, provider in (("pyarrow", "Arrow"), ("pandas", "Pandas"), ("polars", "Polars")):
        if importlib.util.find_spec(package) and (package != "pandas" or importlib.util.find_spec("pyarrow")):
            expected.update(f"columnar/{local_server}/{prefix}{provider}Cursor/{kind}/R1000"
                            for prefix in ("", "SS") for kind in ("numeric", "text", "temporal", "mixed"))
    assert cases and len(cases) == len(expected)
    assert {case.id for case in cases} == expected
    for case in cases:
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
                    calls_per_second=threads * (50 if driver == "pymysql" else 100), **reference.SESSION)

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


def test_pool_quality(runner: Any) -> None:
    cases = [case for case in runner.wave_cases() if case.family == "pool"]
    assert len(cases) == 8
    for case in cases:
        cpu = runner.uses_cpu_quality(case)
        assert cpu == case.id.endswith("/clean-checkout")
        sample = dict(n=1, wall_ns=6000, cpu_ns=5700, clock={"margin_ns": 200}, cpu_quality=cpu)
        assert runner.quality(sample, 1_000_000) == ("short_batch" if cpu else None)


@pytest.mark.parametrize("mode", ["clean-checkout", "acquire-select", "rollback-return",
                                  "reset-return", "pool-select"])
def test_pool_deltas(runner: Any, mode: str) -> None:
    before = dict(acquires=12, resets=2, discards=1, timeouts=1, connects=2)
    after = dict(before, acquires=16, resets=6 if mode.endswith("-return") else 2)
    runner.check_pool_batch({}, mode, 4, before, after)
    for key, value in after.items():
        with pytest.raises(AssertionError, match=key):
            runner.check_pool_batch({}, mode, 4, before, {**after, key: value + 1})


def test_python_artifact(reference: Any, tmp_path: Path) -> None:
    (tmp_path / "__init__.py").write_text("")
    sub = tmp_path / "internal"
    sub.mkdir()
    module = sub / "connections.py"
    module.write_text("version = 1")
    first = reference.python_package_identity(tmp_path)
    assert first["file_count"] == 2 and first["package_root"] == str(tmp_path)
    (sub / "ignored.pyc").write_bytes(b"cache")
    assert first == reference.python_package_identity(tmp_path)
    module.write_text("version = 2")
    assert first["sha256"] != reference.python_package_identity(tmp_path)["sha256"]


@pytest.mark.parametrize("failure", ["ssl_cipher", "autocommit", "character_set_client",
                                     "timeout", "exit", "gil_reenabled_excluded"])
def test_rejected_reference_group(reference: Any, tmp_path: Path,
                                  monkeypatch: pytest.MonkeyPatch, failure: str) -> None:
    def child(driver: str, server: str, case: str = "", threads: int = 1) -> dict[str, Any]:
        row: dict[str, Any] = dict(driver=driver, server=server, case=case, threads=threads,
                                  status="ok", version="1", artifact=driver, sha256=driver,
                                  before_import=False, calls_per_second=123, **reference.SESSION)
        if not case or driver == "sqlaero":
            return row
        assert driver == "pymysql"
        if failure == "timeout":
            raise subprocess.TimeoutExpired("driver", 1)
        if failure == "exit":
            raise subprocess.CalledProcessError(1, "driver", stderr=b"connection failed")
        if failure == "gil_reenabled_excluded":
            row["status"] = failure
        else:
            row[failure] = {"ssl_cipher": "TLS_AES_256_GCM_SHA384", "autocommit": 0,
                            "character_set_client": "latin1"}[failure]
        return row

    monkeypatch.setattr(reference, "child", child)
    monkeypatch.setattr(sys, "argv", ["reference", "--output", str(tmp_path)])
    reason = "transport_mismatch" if failure in reference.SESSION else "child_error"
    if failure == "gil_reenabled_excluded":
        reason = failure
    with pytest.raises(RuntimeError, match=reason):
        reference.main()
    rows = [json.loads(line) for line in (tmp_path / "trials.jsonl").read_text().splitlines()]
    assert len(rows) == 3 and rows[0]["calls_per_second"] == 123
    assert rows[2]["status"] == "NOT_EXECUTED"
    assert all(row["group_error"] == reason and "relative_to_sqlaero" not in row for row in rows)
    assert not (tmp_path / "summary.json").exists()
    if failure == "exit":
        assert rows[1]["stderr"] == "connection failed"
