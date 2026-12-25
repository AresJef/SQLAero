"""Keep free-threaded runs GIL-free across collection and test execution."""

from collections.abc import Iterator
from importlib import import_module
import sys
import sysconfig

import pytest

from tools.release_artifacts import split_probe_builds

PROBE_SYMBOLS = ("_async_exit_test", "_async_start", "_async_loopback", "_AsyncPeer", "_AsyncBatch")


def pytest_addoption(parser: pytest.Parser) -> None:
    parser.addoption("--internal-probes", action="store_true", help="Run only internal extension probes")


def check_probe_symbols(native: object, probes: bool) -> None:
    mismatches = [name for name in PROBE_SYMBOLS if hasattr(native, name) != probes]
    if mismatches:
        expected = "present" if probes else "absent"
        raise pytest.UsageError(f"Expected internal probe symbols {expected}: {mismatches}")


def check_gil() -> None:
    enabled = getattr(sys, "_is_gil_enabled", None)
    forced = getattr(sys, "_xoptions", {}).get("gil") == "1"
    if enabled is not None and sysconfig.get_config_var("Py_GIL_DISABLED") == 1 and not forced:
        if enabled() is not False:
            raise AssertionError("a free-threaded test enabled the GIL")


def pytest_sessionstart(session: pytest.Session) -> None:
    check_gil()
    if split_probe_builds():
        check_probe_symbols(import_module("sqlaero._sqlaero"), session.config.getoption("--internal-probes") is True)
        check_gil()


@pytest.hookimpl(tryfirst=True)
def pytest_collection_modifyitems(config: pytest.Config, items: list[pytest.Item]) -> None:
    """Mark shared server mutations before pytest evaluates -m expressions."""
    probes = config.getoption("--internal-probes")
    if probes or split_probe_builds():
        selected: list[pytest.Item] = []
        deselected: list[pytest.Item] = []
        for item in items:
            internal = item.get_closest_marker("internal_probe") is not None
            if internal == probes:
                selected.append(item)
            else:
                deselected.append(item)
        config.hook.pytest_deselected(items=deselected)
        items[:] = selected
    for item in items:
        uses_local = isinstance(item, pytest.Function) and "local_server" in item.fixturenames
        if uses_local or item.get_closest_marker("mutable_tls") is not None:
            if item.get_closest_marker("serial") is None:
                item.add_marker(pytest.mark.serial)


def pytest_sessionfinish(session: pytest.Session) -> None:
    check_gil()


@pytest.fixture(autouse=True)
def guard_gil() -> Iterator[None]:
    check_gil()
    yield
    check_gil()
