"""Time one closed-loop batch on a local mysql_fixture Unix socket.

Run with an isolated wheel interpreter and SQLAERO_TEST_MYSQL_ROOT set.
Example: python -I -B tools/benchmark_async.py pool 2000 --clients 50
The fixture needs a benchmark_rows table with (id, label, amount) equal
to (i, 'row' + str(i), i / 4) for i = 1..10000 (INT, VARCHAR, DOUBLE).
In fetchone and anext modes each call drains one prefilled AsyncCursor.
All SQL, cursor setup, EOF checks and row verification are outside the window.
Use a fresh process per sample. JSON includes all request durations in ns.
"""
from __future__ import annotations

import argparse
import asyncio
from concurrent.futures import ThreadPoolExecutor
from contextlib import AsyncExitStack
import hashlib
import importlib
import importlib.metadata
import json
import os
from pathlib import Path
import sys
import sysconfig
import threading
import time
from time import perf_counter_ns as clock
from typing import Any


def stats(pool: Any) -> dict[str, Any]:
    if pool is None or not hasattr(pool, "stats"):
        return {}
    snapshot = pool.stats()
    return {key: getattr(snapshot, key) for key in dir(snapshot)
            if not key.startswith("_") and not callable(getattr(snapshot, key))}


def main() -> None:
    gil = getattr(sys, "_is_gil_enabled")
    states: list[bool] = []

    def record_gil() -> None:
        enabled = gil()
        if sysconfig.get_config_var("Py_GIL_DISABLED") and enabled:
            raise RuntimeError("Free-threaded benchmark enabled the GIL")
        states.append(enabled)

    record_gil()
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("mode", choices=["single", "pool", "threads", "sync", "fetchone", "anext"])
    parser.add_argument("calls", type=int)
    parser.add_argument("--driver", choices=["sqlaero", "aiomysql", "asyncmy"], default="sqlaero")
    parser.add_argument("--clients", type=int, default=1)
    parser.add_argument("--server", choices=["84", "97"], default="84")
    parser.add_argument("--rows", type=int, choices=[1, 1000, 10000], default=1)
    parser.add_argument("--cursor", choices=["Cursor", "DictCursor", "SSCursor",
                        "ArrowCursor", "SSArrowCursor", "PandasCursor",
                        "SSPandasCursor", "PolarsCursor", "SSPolarsCursor"], default="Cursor")
    parser.add_argument("--prepared", action="store_true")
    args = parser.parse_args()
    clients = int(args.clients)
    if clients < 1 or args.calls <= 0 or args.calls % clients or (args.mode == "single" and clients != 1):
        parser.error("Use equal positive calls per client and one client in single mode")
    native = args.driver == "sqlaero"
    buffered = args.mode in ("fetchone", "anext")
    if buffered and (not native or clients != 1 or args.cursor != "Cursor"):
        parser.error("Buffered reads require one native AsyncCursor client")
    if not native and (args.mode == "sync" or args.prepared or args.cursor not in
                       ("Cursor", "DictCursor", "SSCursor")):
        parser.error("Unsupported external driver configuration")
    if args.mode == "sync" and (args.rows != 1 or args.cursor != "Cursor" or args.prepared):
        parser.error("Sync control supports only text SELECT 1 with tuple output")
    root = Path(os.environ["SQLAERO_TEST_MYSQL_ROOT"]).resolve(strict=True)
    socket = root / f"{args.server}.sock"
    if not socket.is_socket() or socket.is_symlink():
        raise RuntimeError("Expected a live fixture socket")
    state = json.loads((root / args.server / "state.json").read_text())
    options: dict[str, Any] = dict(user="sqlaero", password=state["test_password"],
                                   unix_socket=str(socket), autocommit=True, charset="utf8mb4")
    options["database" if native else "db"] = "sqlaero_test"
    driver: Any = importlib.import_module(args.driver)
    module = importlib.import_module("sqlaero._sqlaero" if native else args.driver)
    path = Path(str(module.__file__))
    record_gil()
    sql = ("SELECT 1" if args.rows == 1 else
           f"SELECT id,label,amount FROM benchmark_rows ORDER BY id LIMIT {args.rows}")
    expected = ([(1,)] if args.rows == 1 else
                [(i, f"row{i}", i / 4) for i in range(1, args.rows + 1)])
    pool: Any = None
    counters: dict[str, Any] = {}
    threads = clients if args.mode in ("sync", "threads") else 1
    barrier = threading.Barrier(threads, timeout=30)
    samples: list[list[int]] = [[] for _ in range(clients)]
    starts = [0] * threads
    ends = [0] * threads
    ids = [0] * threads
    count = args.calls // clients

    def begin(index: int) -> None:
        ids[index] = threading.get_native_id()
        barrier.wait()
        starts[index] = clock()

    def finish(index: int) -> None:
        ends[index] = clock()
        barrier.wait()

    def sync_worker(index: int) -> None:
        def request() -> None:
            with pool.acquire() as db, db.cursor() as cursor:
                cursor.execute(sql)
                if cursor.fetchall() != ((1,),):
                    raise ValueError("Unexpected sync result")

        for _ in range(5):
            request()
        if index == 0:
            record_gil()
        begin(index)
        for _ in range(count):
            start = clock()
            request()
            samples[index].append(clock() - start)
        finish(index)

    async def async_worker(index: int) -> None:
        nonlocal pool
        factory = (getattr(driver, "Async" + args.cursor) if native else
                   getattr(importlib.import_module(args.driver + ".cursors"), args.cursor))
        kwargs = {"prepared": args.prepared} if native else {}
        connection: Any = None
        if args.mode == "pool":
            if native:
                pool = driver.AsyncPool(driver.ConnectOptions(**options), min_size=10, max_size=10)
                await pool.open()
            else:
                pool = await driver.create_pool(minsize=10, maxsize=10, **options)
        else:
            connection = await (driver.aconnect(**options) if native else driver.connect(**options))

        async def drain(cursor: Any, rows: list[Any]) -> None:
            if args.mode == "fetchone":
                for _ in range(args.rows):
                    rows.append(await cursor.fetchone())
            else:
                for _ in range(args.rows):
                    rows.append(await cursor.__anext__())

        async def read_buffered() -> None:
            async with connection.cursor(factory, **kwargs) as warmup:
                await warmup.execute(sql)
                warm_rows: list[Any] = []
                await drain(warmup, warm_rows)
                if warm_rows != expected:
                    raise ValueError("Incorrect buffered warmup")

            async with AsyncExitStack() as stack:
                cursors: list[Any] = []
                for _ in range(count):
                    cursor = await stack.enter_async_context(connection.cursor(factory, **kwargs))
                    await cursor.execute(sql)
                    cursors.append(cursor)
                results: list[list[Any]] = [[] for _ in cursors]
                record_gil()
                begin(index)
                for cursor, rows in zip(cursors, results, strict=True):
                    start = clock()
                    await drain(cursor, rows)
                    samples[index].append(clock() - start)
                finish(index)
                for cursor, rows in zip(cursors, results, strict=True):
                    if rows != expected or await cursor.fetchone() is not None:
                        raise ValueError("Incorrect buffered result")

        async def query(db: Any, verify: bool) -> None:
            async with db.cursor(factory, **kwargs) as cursor:
                await cursor.execute(sql)
                total = 0
                while total < args.rows:
                    batch = (await cursor.fetchmany(1000) if args.cursor.startswith("SS")
                             else await cursor.fetchall())
                    if not len(batch):
                        raise ValueError("Short result")
                    if verify:
                        if "Arrow" in args.cursor:
                            rows = list(zip(*batch.to_pydict().values()))
                        elif "Pandas" in args.cursor:
                            rows = list(batch.itertuples(index=False, name=None))
                        elif "Polars" in args.cursor:
                            rows = batch.rows()
                        elif args.cursor == "DictCursor":
                            keys = ["1"] if args.rows == 1 else ["id", "label", "amount"]
                            rows = [tuple(row[key] for key in keys) for row in batch]
                        else:
                            rows = list(batch)
                        if rows != expected[total:total + len(batch)]:
                            raise ValueError("Incorrect rows")
                    total += len(batch)
                if total != args.rows or (args.cursor.startswith("SS") and len(await cursor.fetchmany(1000))):
                    raise ValueError("Extra rows")

        async def request(verify: bool) -> None:
            if pool is None:
                await query(connection, verify)
            else:
                async with pool.acquire() as db:
                    await query(db, verify)

        async def client(slot: int) -> None:
            for _ in range(count):
                start = clock()
                await request(False)
                samples[slot].append(clock() - start)

        try:
            if buffered:
                await read_buffered()
                return
            await request(True)
            for _ in range(4):
                await request(False)
            if index == 0:
                record_gil()
            begin(index)
            if pool is None:
                await client(index)
            else:
                await asyncio.gather(*(client(slot) for slot in range(clients)))
            finish(index)
        finally:
            if pool is not None:
                counters.update(stats(pool))
            target = connection if pool is None else pool
            if native:
                await target.close()
            else:
                target.close()
                if pool is not None:
                    await pool.wait_closed()

    def worker(index: int) -> None:
        if args.mode == "sync":
            sync_worker(index)
        else:
            asyncio.run(async_worker(index))

    if args.mode == "sync":
        pool = driver.Pool(driver.ConnectOptions(**options), min_size=4, max_size=4)
        pool.open()
    ticks = [clock() for _ in range(1001)]
    if threads == 1:
        worker(0)
    else:
        with ThreadPoolExecutor(threads) as executor:
            list(executor.map(worker, range(threads)))
    if args.mode == "sync":
        counters.update(stats(pool))
        pool.close()
    if len(set(ids)) != threads or any(len(values) != count for values in samples):
        raise RuntimeError("Incomplete workload")
    if gil() != states[0] or len(set(states)) != 1 or max(starts) >= min(ends):
        raise RuntimeError("GIL changed or workers failed to overlap")
    elapsed = max(ends) - min(starts)
    print(json.dumps(dict(config=vars(args), pid=os.getpid(), threads=ids, gil=states,
                          python=sys.version, path=str(path), version=importlib.metadata.version(args.driver),
                          sha256=hashlib.sha256(path.read_bytes()).hexdigest(), sql=sql,
                          socket=str(socket), starts=starts, ends=ends, elapsed_ns=elapsed,
                          ns_per_call=elapsed / args.calls, latency_ns=samples, stats=counters,
                          failures=0, cancellations=0, timeouts=0,
                          resolution=time.get_clock_info("perf_counter").resolution,
                          tick_ns=min(b-a for a, b in zip(ticks, ticks[1:]) if b > a),
                          clock_cost_ns=(ticks[-1]-ticks[0])/1000)))


if __name__ == "__main__":
    main()
