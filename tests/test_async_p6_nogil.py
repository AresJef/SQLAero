"""Run P6 in a fresh interpreter so startup and extension import are observable."""

# pyright: reportPrivateUsage=false
import asyncio
from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
import socket
import subprocess
import sys
import sysconfig
from threading import Barrier

NATIVE_MYSQL = os.environ.get("SQLAERO_NATIVE_MYSQL") == "1"

if __name__ != "__main__":
    import pytest

    pytestmark = [pytest.mark.nogil, pytest.mark.heavy]
    if NATIVE_MYSQL:
        pytestmark.append(pytest.mark.mysql)

THREADS = 6
ROUNDS = 12


def gil() -> bool:
    enabled = sys._is_gil_enabled()
    if sysconfig.get_config_var("Py_GIL_DISABLED") == 1:
        assert enabled is False
    return enabled


def stress() -> None:
    startup = gil()
    from sqlaero import AsyncPool, ConnectOptions
    from sqlaero.retry import Retry, RetryRule
    imported = gil()
    sys.path.insert(0, str(Path(__file__).parent.parent))
    from tests._support.loopback import capture
    from tests._support.commands import checkout
    from tests._support.timing import wait_until_async as wait_until
    from tests._support.mysql_env import options
    from tests._support.wire import column, ok as _ok, request as _request, rows as _rows, send as _send

    def script(peer: socket.socket) -> None:
        for _ in range(ROUNDS):
            assert _request(peer) == b"\x03START TRANSACTION"
            _send(peer, [_ok(3)])
            query = _request(peer)
            assert query.startswith(b"\x03SELECT ")
            _send(peer, _rows([column("n")], [(query[8:],)], status=3))
            assert _request(peer) == b"\x03COMMIT AND NO CHAIN NO RELEASE"
            _send(peer, [_ok()])
        assert _request(peer) == b"\x01"

    def exercise(settings: ConnectOptions, label: str) -> None:
        pools = [AsyncPool(settings, min_size=1, max_size=1) for _ in range(THREADS)]
        during: list[bool] = []
        ready = Barrier(THREADS, timeout=15)

        async def work(index: int) -> list[int]:
            pool = pools[index]
            policy = Retry(RetryRule(error_types=ValueError), wait_interval=0)
            values: list[int] = []
            async with pool:
                ready.wait()
                for step in range(ROUNDS):
                    expected = index * ROUNDS + step
                    async with pool.transaction() as conn:
                        waiting = asyncio.create_task(checkout(pool))
                        await wait_until(lambda: pool.stats().waiting == 1)
                        ready.wait()
                        other = pools[(index + 1) % THREADS].stats()
                        assert other.in_use == other.waiting == 1
                        observed = gil()
                        assert observed == startup
                        if index == 0 and step == 0:
                            during.append(observed)
                        ready.wait()
                        waiting.cancel()
                        try:
                            await waiting
                        except asyncio.CancelledError:
                            pass
                        else:
                            raise AssertionError("checkout survived cancellation")
                        attempts = 0
                        async for attempt in policy:
                            async with attempt:
                                attempts += 1
                                if attempts == 1:
                                    raise ValueError
                                async with conn.cursor(streaming=True) as cur:
                                    await cur.execute(f"SELECT {expected}")
                                    assert await cur.fetchall() == ((expected,),)
                                    values.append(expected)
                        assert attempts == 2
                stats = pool.stats()
                assert stats.in_use == stats.connecting == stats.waiting == 0
                assert stats.total == stats.idle == 1
                assert stats.cancellations == ROUNDS and stats.discards == 0
            assert pool.stats().total == 0
            return values

        with ThreadPoolExecutor(THREADS) as executor:
            jobs = [executor.submit(asyncio.run, work(index)) for index in range(THREADS)]
            assert [n for job in jobs for n in job.result()] == list(range(THREADS * ROUNDS))
        print(json.dumps(dict(label=label, threads=THREADS, rounds=ROUNDS,
                              gil=[startup, imported, *during], transactions=THREADS * ROUNDS)))

    with capture(*([script] * THREADS)) as settings:
        exercise(settings, "loopback")
    if NATIVE_MYSQL:
        for label in ("84", "97"):
            exercise(options(label), label)


def test_multiloop() -> None:
    subprocess.run([sys.executable, "-I", "-B", __file__], check=True, timeout=120)


if __name__ == "__main__":
    stress()
