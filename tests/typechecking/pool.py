"""Public synchronous pool typing contract."""

from typing import assert_type

from sqlaero import Connection, ConnectOptions, Pool, PoolStats


def check_pool(options: ConnectOptions) -> None:
    assert_type(Pool(options).max_waiting, int | None)
    assert_type(Pool(options, max_waiting=1000), Pool)
    assert_type(Pool(options, max_waiting=None), Pool)
    assert_type(Pool(options, max_size=65535, max_waiting=65535), Pool)
    with Pool(options, min_size=0, max_waiting=0, acquire_timeout=None) as pool:
        assert_type(pool, Pool)
        assert_type(pool.options, ConnectOptions)
        assert_type(pool.stats(), PoolStats)
        assert_type(pool.stats().wait_seconds, float)
        assert_type(pool.stats().in_use, int)
        assert_type(pool.stats().cancellations, int)
        with pool.acquire() as conn:
            assert_type(conn, Connection)
            assert_type(conn.schedule_close(), None)
            assert_type(conn.close_scheduled, bool)
        with pool.transaction() as managed:
            assert_type(managed, Connection)


# Compiled in the installed-stub negative suite.
READ_ONLY_CASE = "def overwrite(stats: PoolStats) -> None: stats.cancellations = 0"
