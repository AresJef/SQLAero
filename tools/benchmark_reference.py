"""Descriptive driver comparisons on the owned Unix fixtures, never an acceptance gate.

Each cycle covers all permutations of available drivers per workload. Driver
initialization SQL and authentication round trips remain at driver defaults.
Connect includes those costs. Other workloads reuse connections and cursors.
"""
import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import closing
import gc
import hashlib
import importlib
import importlib.metadata
import itertools
import json
import os
from pathlib import Path
import platform
import statistics
import subprocess
import sys
import sysconfig
import threading
import time
from typing import Any, Callable

DRIVERS = {"sqlaero": "sqlaero", "pymysql": "PyMySQL", "MySQLdb": "mysqlclient"}
CALLS = {"ref/connect": 10, "ref/select-short": 200, "ref/fetch-wide": 4,
         "ref/executemany": 1, "ref/concurrent-select": 200}
WIDE = ("WITH RECURSIVE seq(n) AS (SELECT 1 UNION ALL SELECT n+1 FROM seq WHERE n<1000) "
        "SELECT n,n*n,CONCAT('item',n),n+1,n+2,n+3,n+4,n+5,MOD(n,7) FROM seq ORDER BY n")
SHORT = "SELECT %s AS n"
SESSION: dict[str, Any] = dict(session_transport="Unix socket", ssl_cipher="", autocommit=1,
                               character_set_client="utf8mb4")
TLS_OPTIONS: dict[str, dict[str, Any]] = {
    "sqlaero": {"ssl": "DISABLED"}, "pymysql": {"ssl_disabled": True}, "MySQLdb": {"ssl_mode": "DISABLED"},
}


def python_package_identity(root: Path) -> dict[str, Any]:
    manifest = [(path.relative_to(root).as_posix(), hashlib.sha256(path.read_bytes()).hexdigest())
                for path in sorted(root.rglob("*.py"))]
    if not manifest:
        raise ImportError("Missing Python driver sources")
    digest = hashlib.sha256(json.dumps(manifest, separators=(",", ":")).encode()).hexdigest()
    return dict(package_root=str(root), file_count=len(manifest), sha256=digest)


def session_state(connect: Callable[[], Any]) -> dict[str, Any]:
    with closing(connect()) as connection, closing(connection.cursor()) as cursor:
        cursor.execute("SHOW SESSION STATUS LIKE 'Ssl_cipher'")
        cipher = cursor.fetchone()[1]
        cursor.execute("SELECT @@session.autocommit, @@session.character_set_client")
        autocommit, charset = cursor.fetchone()
        return dict(session_transport="Unix socket", ssl_cipher=cipher, autocommit=autocommit,
                    character_set_client=charset)



def gil() -> bool:
    return bool(getattr(sys, "_is_gil_enabled")())


def batch(operation: Callable[[], object], calls: int) -> int:
    start = time.perf_counter_ns()
    for _ in range(calls):
        operation()
    return time.perf_counter_ns() - start


def select(cursor: Any) -> Any:
    cursor.execute(SHORT, (7,))
    return cursor.fetchone()


def concurrent(connect: Callable[[], Any], threads: int, calls: int) -> int:
    times: list[int] = []

    def mark() -> None:
        times.append(time.perf_counter_ns())

    barrier = threading.Barrier(threads, action=mark, timeout=60)

    def run() -> None:
        try:
            with closing(connect()) as connection, closing(connection.cursor()) as cursor:
                if select(cursor) != (7,):
                    raise AssertionError("Concurrent short result differs")
                barrier.wait()
                for _ in range(calls):
                    select(cursor)
                barrier.wait()
        except BaseException:
            barrier.abort()
            raise

    with ThreadPoolExecutor(max_workers=threads) as executor:
        futures = [executor.submit(run) for _ in range(threads)]
        for future in futures:
            future.result()
    return times[1] - times[0]


def measure(connect: Callable[[], Any], case: str, threads: int) -> int:
    calls = CALLS[case]
    if case == "ref/concurrent-select":
        return concurrent(connect, threads, calls)
    if case == "ref/connect":
        def once() -> Any:
            with closing(connect()) as connection, closing(connection.cursor()) as cursor:
                cursor.execute("SELECT 1")
                return cursor.fetchone()

        if once() != (1,):
            raise AssertionError("Connect result differs")
        return batch(once, calls)

    with closing(connect()) as connection, closing(connection.cursor()) as cursor:
        if case == "ref/select-short":
            if select(cursor) != (7,):
                raise AssertionError("Short result differs")
            return batch(lambda: select(cursor), calls)
        if case == "ref/fetch-wide":
            def fetch() -> Any:
                cursor.execute(WIDE)
                return cursor.fetchall()

            if tuple(fetch()) != tuple((i, i*i, f"item{i}", i+1, i+2, i+3, i+4, i+5, i%7)
                                       for i in range(1, 1001)):
                raise AssertionError("Wide result differs")
            return batch(fetch, calls)
        rows = tuple((i, f"item{i}") for i in range(500))
        cursor.execute("CREATE TEMPORARY TABLE bench_ref(n INT PRIMARY KEY,s VARCHAR(32)) ENGINE=InnoDB")

        def insert() -> None:
            cursor.executemany("INSERT INTO bench_ref VALUES (%s,%s)", rows)

        connection.begin()
        insert()
        cursor.execute("SELECT n,s FROM bench_ref ORDER BY n")
        if tuple(cursor.fetchall()) != rows:
            raise AssertionError("Inserted values differ")
        connection.rollback()
        connection.begin()
        try:
            return batch(insert, calls)
        finally:
            connection.rollback()


def worker(driver: str, server: str, case: str, threads: int) -> dict[str, Any]:
    before = gil()
    free = bool(int(sysconfig.get_config_var("Py_GIL_DISABLED") or 0))
    record: dict[str, Any] = dict(driver=driver, server=server, case=case, threads=threads,
        executable=sys.executable, python=sys.version, platform=platform.platform(), pid=os.getpid(),
        free_threaded=free, before_import=before, start_unix_ns=time.time_ns())
    if free and before:
        raise RuntimeError("Free-threaded reference requires disabled GIL at startup")
    module: Any = None
    try:
        module = importlib.import_module(driver)
        extension = {"sqlaero": "sqlaero._sqlaero", "MySQLdb": "MySQLdb._mysql"}.get(driver)
        source = importlib.import_module(extension) if extension else module
        if not source.__file__:
            raise ImportError("Missing driver artifact")
        artifact = Path(source.__file__).resolve()
        record.update(version=importlib.metadata.version(DRIVERS[driver]), artifact=str(artifact),
                      native=bool(extension))
        if extension:
            record["sha256"] = hashlib.sha256(artifact.read_bytes()).hexdigest()
        else:
            record.update(python_package_identity(artifact.parent))
    except (ImportError, OSError) as error:
        if driver == "sqlaero":
            raise
        record.update(status="unavailable", reason=str(error))
    record["after_import"] = gil()
    if record["after_import"] != before:
        record.update(status="gil_reenabled_excluded", reason="Driver import changed GIL state")
    if "status" in record:
        return record
    if case:
        root = Path(os.environ["SQLAERO_TEST_MYSQL_ROOT"])
        secret = json.loads((root / server / "state.json").read_text())
        socket = root / f"{server}.sock"
        if not socket.is_socket():
            raise RuntimeError("Owned Unix fixture socket required")

        options = TLS_OPTIONS[driver].copy()
        if driver == "sqlaero":
            options["ssl"] = module.SSL(mode=options["ssl"])

        def connect() -> Any:
            return module.connect(unix_socket=str(socket), user="sqlaero", password=secret["test_password"],
                                  database="sqlaero_test", charset="utf8mb4", autocommit=True, **options)

        state = session_state(connect)
        record.update(state)
        if state != SESSION:
            record.update(status="transport_mismatch", reason=f"Expected {SESSION}, observed {state}")
            return record
        if not gc.isenabled():
            raise RuntimeError("Automatic GC required")
        elapsed = measure(connect, case, threads)
        record.update(wall_ns=elapsed, calls=CALLS[case]*threads,
                      calls_per_second=CALLS[case]*threads*1e9/elapsed, gc_enabled=gc.isenabled())
    record["after_work"] = gil()
    if record["after_work"] != before:
        record.update(status="gil_reenabled_excluded", reason="Work changed GIL state")
    elif not gc.isenabled():
        raise RuntimeError("Automatic GC disabled during work")
    else:
        record["status"] = "ok"
    return record


def child(driver: str, server: str, case: str = "", threads: int = 1) -> dict[str, Any]:
    result = subprocess.check_output([sys.executable, __file__, "--worker", driver, "--server", server,
                                      "--case", case, "--threads", str(threads)], timeout=180, stderr=subprocess.PIPE)
    record: dict[str, Any] = json.loads(result)
    if (record["executable"], record["python"], record["driver"], record["case"], record["threads"]) != (
            sys.executable, sys.version, driver, case, threads):
        raise RuntimeError("Unexpected child identity")
    return record


def summarize(rows: list[dict[str, Any]]) -> dict[str, Any]:
    samples: dict[str, list[float]] = {}
    ratios: dict[str, list[float]] = {}
    for row in rows:
        driver = row["driver"]
        samples.setdefault(driver, []).append(row["calls_per_second"])
        ratios.setdefault(driver, []).append(row["relative_to_sqlaero"])
    result: dict[str, Any] = {}
    for driver, values in samples.items():
        quartiles = statistics.quantiles(values, method="inclusive") if len(values) > 1 else values * 3
        result[driver] = dict(median_calls_per_second=statistics.median(values),
                              iqr=quartiles[2]-quartiles[0], samples=values,
                              median_relative_to_sqlaero=statistics.median(ratios[driver]))
    return result


def collect_group(order: tuple[str, ...], probes: dict[str, dict[str, Any]], server: str,
                  case: str, threads: int, cycle: int) -> list[dict[str, Any]]:
    """Keep one object per slot, including interrupted and unexecuted members."""
    group: list[dict[str, Any]] = []
    failure = ""
    for driver in order:
        row: dict[str, Any] = dict(driver=driver, server=server, case=case, threads=threads,
                                   cycle=cycle, order=order, status="NOT_EXECUTED")
        group.append(row)
        if failure:
            continue
        try:
            row.update(child(driver, server, case, threads))
        except (subprocess.SubprocessError, OSError, ValueError, RuntimeError, KeyError) as error:
            failure = "child_error"
            row.update(status="ERROR", error_type=type(error).__name__, reason=str(error))
            if isinstance(error, (subprocess.CalledProcessError, subprocess.TimeoutExpired)):
                row["stderr"] = (error.stderr or b"").decode(errors="replace")
            continue
        if row["status"] != "ok":
            failure = row["status"]
        elif any(row.get(key) != probes[driver][key]
                 for key in ("version", "artifact", "sha256", "before_import")):
            failure = "artifact_or_runtime_mismatch"
        elif any(row.get(key) != value for key, value in SESSION.items()):
            failure = "transport_mismatch"
        elif row.get("calls_per_second", 0) <= 0:
            failure = "invalid_throughput"
    if failure:
        for row in group:
            row.update(group_status="ERROR", group_error=failure)
    else:
        base = next(row["calls_per_second"] for row in group if row["driver"] == "sqlaero")
        for row in group:
            row.update(group_status="VALID", relative_to_sqlaero=row["calls_per_second"] / base)
    return group


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--server", choices=("84", "97"), default="84")
    parser.add_argument("--cycles", type=int, default=2)
    parser.add_argument("--threads", default="1,2,4,8")
    parser.add_argument("--output", type=Path, default=Path(".local/reference"))
    parser.add_argument("--list", action="store_true")
    parser.add_argument("--smoke", action="store_true", help="Probe imports in isolated processes offline")
    parser.add_argument("--worker", choices=DRIVERS, help=argparse.SUPPRESS)
    parser.add_argument("--case", choices=["", *CALLS], default="", help=argparse.SUPPRESS)
    args = parser.parse_args()
    if args.list:
        print(json.dumps(list(CALLS)))
        return
    sizes = sorted({int(n) for n in args.threads.split(",")})
    if not set(sizes) <= {1, 2, 4, 8} or args.cycles < 1:
        parser.error("Use positive cycles and thread counts from 1,2,4,8")
    if args.worker:
        print(json.dumps(worker(args.worker, args.server, args.case, sizes[0])))
        return
    probes = {name: child(name, args.server) for name in DRIVERS}
    drivers = [name for name in probes if probes[name]["status"] == "ok"]
    if "sqlaero" not in drivers:
        raise RuntimeError(str(probes["sqlaero"]))
    if args.smoke:
        print(json.dumps(probes))
        return
    output: Path = args.output
    output.mkdir(parents=True, exist_ok=True)
    results: dict[str, Any] = {}
    sessions: dict[str, Any] = {}
    summary = dict(sessions=sessions, tls_options=TLS_OPTIONS, probes=probes, results=results, server=args.server, cycles=args.cycles,
                   transport="Unix socket, TLS disabled",
                   initialization="Driver-specific authentication and setup SQL retained in connect only. "
                                  "All drivers use utf8mb4 and autocommit=True. Session checks are untimed.",
                   runner_sha256=hashlib.sha256(Path(__file__).read_bytes()).hexdigest())
    with (output / "trials.jsonl").open("x") as log:
        for case in CALLS:
            for threads in (sizes if case == "ref/concurrent-select" else [1]):
                rows: list[dict[str, Any]] = []
                for cycle in range(args.cycles):
                    for order in itertools.permutations(drivers):
                        group = collect_group(order, probes, args.server, case, threads, cycle)
                        for row in group:
                            print(json.dumps(row), file=log, flush=True)
                        if group[0]["group_status"] != "VALID":
                            raise RuntimeError(f"Rejected {case} group: {group[0]['group_error']}")
                        for row in group:
                            sessions[row["driver"]] = {key: row[key] for key in SESSION}
                        rows.extend(group)
                key = f"{case}/{threads}"
                results[key] = summarize(rows)
                if case == "ref/concurrent-select" and 1 in sizes:
                    for name, data in results[key].items():
                        baseline = results[f"{case}/1"][name]["median_calls_per_second"]
                        data["scaling"] = data["median_calls_per_second"] / baseline
                (output / "summary.json").write_text(json.dumps(summary, indent=2) + "\n")


if __name__ == "__main__":
    main()
