"""Exercise native process callbacks only in fresh, isolated interpreters."""

import os
import subprocess
import sys
import textwrap

import pytest


def isolated(script: str) -> None:
    prelude = """
import os
import socket
import sqlaero
from sqlaero import _sqlaero as native
info = native._async_runtime_info
"""
    result = subprocess.run(
        [sys.executable, "-I", "-B", "-c", prelude + textwrap.dedent(script)],
        timeout=20, capture_output=True, text=True, check=False,
    )
    assert result.returncode == 0, result.stdout + result.stderr
    assert "Exception ignored" not in result.stderr, result.stderr


def test_sync_never_starts_runtime() -> None:
    isolated("""
        assert not hasattr(sqlaero, "_async_runtime_info")
        assert len(sqlaero.__all__) == 30
        assert "_async_runtime_info" not in sqlaero.__all__
        assert "_async_runtime_info" not in native.__all__
        cold = dict(initialized=False, origin_pid=None, current_pid=os.getpid(),
                    worker_threads=None, generation=0, exiting=False,
                    registered_transports=0, blocking_total_permits=None,
                    blocking_file_permits=None)
        assert info() == cold
        opts = sqlaero.ConnectOptions(user="offline")
        pool = sqlaero.Pool(opts)
        pool.stats()
        assert info() == cold
    """)


def test_runtime_limits_and_reuse() -> None:
    isolated("""
        import atexit

        def verify_shutdown():
            if not info()["exiting"] or info()["initialized"]:
                os._exit(2)

        atexit.register(verify_shutdown)
        cores = native._async_start()
        state = info()
        assert state["initialized"] is True
        assert state["origin_pid"] == state["current_pid"] == os.getpid()
        assert state["generation"] == 1
        expected = cores if cores <= 3 else min(8, max(2, cores // 2))
        assert state["worker_threads"] == expected
        assert 16 <= state["blocking_total_permits"] <= 32
        assert state["blocking_file_permits"] == 8
        native._async_start()
        assert info() == state
    """)


@pytest.mark.skipif(os.name != "posix", reason="requires os.register_at_fork")
def test_two_forks_preserve_parent_socket_and_isolate_failure() -> None:
    isolated("""
        import traceback
        paused = []

        def verify_pause():
            try:
                native._async_start()
            except RuntimeError:
                paused.append(info()["generation"])

        # Before callbacks run in reverse registration order.
        os.register_at_fork(before=verify_pause)
        listener = socket.socket()
        listener.settimeout(3)
        listener.bind(("127.0.0.1", 0))
        listener.listen()
        port = listener.getsockname()[1]
        bad = native._async_loopback(port, True)
        failed_peer, _ = listener.accept()
        failed_peer.settimeout(3)
        good = native._async_loopback(port, False)
        peer, _ = listener.accept()
        peer.settimeout(3)
        listener.close()
        assert info()["registered_transports"] == 2
        assert bad.state() == good.state() == (True, False)
        for generation in (1, 2):
            assert info()["generation"] == generation
            peer.sendall(bytes([generation]))
            child = os.fork()
            if child == 0:
                try:
                    assert info()["initialized"] is False
                    assert info()["registered_transports"] == 0
                    native._async_start()
                    assert info()["origin_pid"] == os.getpid()
                    assert info()["generation"] == generation + 1
                    assert info()["registered_transports"] == 0
                except BaseException:
                    traceback.print_exc()
                    os._exit(1)
                os._exit(0)
            assert paused == list(range(1, generation + 1))
            waited = os.waitpid(child, 0)
            assert waited == (child, 0), (generation, waited)
            assert info()["initialized"] is False
            assert info()["origin_pid"] is None
            assert info()["registered_transports"] == 1
            assert bad.state() == (False, False)
            assert failed_peer.recv(1) == b""
            assert good.state() == (True, True)
            assert good.exchange() == generation
            assert peer.recv(1) == bytes([generation])
            assert good.state() == (True, False)
            assert info()["origin_pid"] == os.getpid()
            assert info()["generation"] == generation + 1
        del good
        assert info()["registered_transports"] == 0
    """)


def test_shutdown_drains_attaching_notifier_and_seals_runtime() -> None:
    isolated("""
        native._async_start()
        assert native._async_exit_test() is True
        assert info()["exiting"] is True
        assert info()["initialized"] is False
        try:
            native._async_start()
        except RuntimeError:
            pass
        else:
            raise AssertionError("restarted during shutdown")
    """)
