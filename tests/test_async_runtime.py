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
        assert len(sqlaero.__all__) == 43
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


def test_cold_start_inside_import_finder_does_not_block_other_starter() -> None:
    isolated("""
        import faulthandler
        import gc
        import sys
        import threading
        import time

        assert "atexit" not in sys.modules
        assert "fractions" not in sys.modules
        finding = threading.Event()
        submitting = threading.Event()
        results = {}

        class Finder:
            def find_spec(self, fullname, path, target=None):
                if fullname == "fractions":
                    finding.set()
                    assert submitting.wait(2)
                    # Keep the import lock until the worker enters importlib.
                    deadline = time.monotonic() + 2
                    while True:
                        frame = sys._current_frames()[worker.ident]
                        while frame and frame.f_code.co_name != "_get_module_lock":
                            frame = frame.f_back
                        if frame:
                            break
                        assert time.monotonic() < deadline
                        time.sleep(0.001)
                    results["finder"] = native._async_start()
                return None

        def launch():
            assert finding.wait(2)
            submitting.set()
            results["worker"] = native._async_start()

        finder = Finder()
        sys.meta_path.insert(0, finder)
        faulthandler.dump_traceback_later(3, exit=True)
        worker = threading.Thread(target=launch)
        worker.start()
        import fractions
        worker.join()
        faulthandler.cancel_dump_traceback_later()
        sys.meta_path.remove(finder)
        assert results["finder"] == results["worker"] > 0
        assert info()["generation"] == 1

        import atexit
        assert atexit._ncallbacks() == 1
        if hasattr(os, "fork"):
            # Each successful registration retains its own native callbacks.
            gc.collect()
            names = [obj.__name__ for obj in gc.get_objects()
                     if type(obj) is type(len) and obj.__self__ is None]
            for name in ("before_fork", "after_parent", "after_child"):
                assert names.count(name) == 1, name
            child = os.fork()
            if child == 0:
                os._exit(int(info()["initialized"]))
            assert os.waitpid(child, 0) == (child, 0)
            assert not info()["initialized"]
            native._async_start()
            assert info()["generation"] == 2
            assert atexit._ncallbacks() == 1
        atexit._run_exitfuncs()
        assert info()["exiting"] and not info()["initialized"]
    """)


@pytest.mark.skipif(os.name != "posix", reason="requires os.register_at_fork")
def test_forked_child_runs_inherited_exit_hook_on_normal_exit() -> None:
    isolated("""
        import atexit
        import sys

        def verify_shutdown():
            state = info()
            if not state["exiting"] or state["initialized"]:
                os._exit(2)

        atexit.register(verify_shutdown)
        native._async_start()
        child = os.fork()
        if child == 0:
            native._async_start()
            assert info()["origin_pid"] == os.getpid()
            assert info()["generation"] == 2
            sys.exit(0)
        assert os.waitpid(child, 0) == (child, 0)
    """)


@pytest.mark.parametrize("mode", ["slow", "fast", "closed"])
def test_shutdown_waits_for_loop_post(mode: str) -> None:
    isolated(f"mode = {mode!r}\n" + textwrap.dedent("""
        import asyncio
        import threading
        import time
        from sqlaero import _async_bridge as bridge

        release = threading.Event()
        entered = threading.Event()
        finished = threading.Event()
        posts = []

        class Loop(asyncio.SelectorEventLoop):
            def call_soon_threadsafe(self, callback, *args, **kwargs):
                entered.set()
                try:
                    assert release.wait(5)
                    if mode == "slow":
                        # Exceed both former two-second waits (notification and shutdown).
                        time.sleep(5.0)
                    handle = super().call_soon_threadsafe(callback, *args, **kwargs)
                    posts.append(handle)
                    return handle
                finally:
                    finished.set()

        async def start():
            peer = native._AsyncPeer(native._scalar_types)
            waiter = bridge._Waiter(peer.slow(1))
            waiter.start()
            return waiter

        loop = Loop()
        try:
            waiter = loop.run_until_complete(start())
            assert entered.wait(5)
            if mode == "closed":
                loop.close()
            release.set()
            assert native._async_exit_test()
            assert finished.is_set()
            assert len(posts) == (0 if loop.is_closed() else 1)
            assert info()["exiting"]
            if not loop.is_closed():
                loop.run_until_complete(asyncio.sleep(0))
                assert len(posts) == 1
        finally:
            loop.close()
    """))


@pytest.mark.parametrize("closed", [False, True])
def test_pool_notification_recovery(closed: bool) -> None:
    from pathlib import Path

    isolated(
        f"import sys\nsys.path.insert(0, {str(Path(__file__).parent)!r})\n"
        f"closed = {closed!r}\n"
        + textwrap.dedent("""
        import asyncio
        import threading
        from sqlaero import _async_bridge as bridge
        from test_async_cancellation_matrix import capture, acknowledge, silence

        entered = threading.Event()
        release = threading.Event()
        checked = threading.Event()
        failures = []
        sys.unraisablehook = lambda event: failures.append(str(event.exc_value))

        class Loop(asyncio.SelectorEventLoop):
            intercept = False

            def call_soon_threadsafe(self, callback, *args, **kwargs):
                if self.intercept:
                    self.intercept = False
                    entered.set()
                    assert release.wait(5)
                    if not closed:
                        raise RuntimeError("post rejected")
                return super().call_soon_threadsafe(callback, *args, **kwargs)

            def is_closed(self):
                result = super().is_closed()
                if result and release.is_set():
                    checked.set()
                return result

        def peer(sock):
            acknowledge(sock, b"\\x0e")
            silence(sock)

        async def exercise():
            conn = await pool.acquire()
            waiter = bridge._Waiter(conn._operation(9, None))
            loop.intercept = True
            waiter.start()
            assert entered.wait(5)
            if not closed:
                release.set()
                await asyncio.wait_for(waiter, 3)
                assert waiter.operation.deliver() is True
                await pool.close()
                await conn.close()
            return conn, waiter

        with capture(peer) as settings:
            loop = Loop()
            pool = sqlaero.AsyncPool(settings, max_size=1)
            try:
                conn, waiter = loop.run_until_complete(exercise())
                if closed:
                    loop.close()
                    release.set()
                    assert checked.wait(5)
                    assert native._async_exit_test()
                    conn._abandon(True)
                assert failures == ([] if closed else ["post rejected"]), failures
            finally:
                release.set()
                loop.close()
        """)
    )
