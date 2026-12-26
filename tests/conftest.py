"""Keep free-threaded runs GIL-free across collection and test execution."""

from collections.abc import Iterator
from importlib import import_module
import sys
import sysconfig

import pytest

PROBE_SYMBOLS = ("_async_exit_test", "_async_start", "_async_loopback", "_AsyncPeer", "_AsyncBatch")
PROBE_PRIVATE_MEMBERS = frozenset({"AsyncConnection._abandon", "AsyncConnection._retire", "AsyncPool._start"})


def pytest_addoption(parser: pytest.Parser) -> None:
    parser.addoption("--internal-probes", action="store_true", help="Run only internal extension probes")


def check_probe_symbols(native: object, probes: bool) -> None:
    mismatches = [name for name in PROBE_SYMBOLS if hasattr(native, name) != probes]
    if mismatches:
        expected = "present" if probes else "absent"
        raise pytest.UsageError(f"Expected internal probe symbols {expected}: {mismatches}")


def check_async_private_surface(sqlaero_mod: object, retry_mod: object, probes: bool) -> None:
    exports: list[str] = getattr(sqlaero_mod, "__all__")
    classes = {name: getattr(sqlaero_mod, name, None) for name in exports if name.startswith("Async")}
    classes["RetryAttempt"] = getattr(retry_mod, "RetryAttempt", None)
    invalid = [name for name, cls in classes.items() if not isinstance(cls, type)]
    if len(classes) != 13 or invalid:
        raise pytest.UsageError(f"Expected 13 async classes, found {len(classes)} exports, invalid={invalid}")
    private = {
        f"{owner}.{name}"
        for owner, cls in classes.items()
        for name in dir(cls)
        if name.startswith("_") and not name.startswith("__")
    }
    expected: set[str] = set(PROBE_PRIVATE_MEMBERS) if probes else set()
    if private != expected:
        raise pytest.UsageError(
            f"Async private members missing={sorted(expected - private)}, unexpected={sorted(private - expected)}"
        )


def check_gil() -> None:
    enabled = getattr(sys, "_is_gil_enabled", None)
    forced = getattr(sys, "_xoptions", {}).get("gil") == "1"
    if enabled is not None and sysconfig.get_config_var("Py_GIL_DISABLED") == 1 and not forced:
        if enabled() is not False:
            raise AssertionError("a free-threaded test enabled the GIL")


def pytest_sessionstart(session: pytest.Session) -> None:
    check_gil()
    probes = session.config.getoption("--internal-probes") is True
    check_probe_symbols(import_module("sqlaero._sqlaero"), probes)
    check_async_private_surface(import_module("sqlaero"), import_module("sqlaero.retry"), probes)
    check_gil()


@pytest.hookimpl(tryfirst=True)
def pytest_collection_modifyitems(config: pytest.Config, items: list[pytest.Item]) -> None:
    """Mark shared server mutations before pytest evaluates -m expressions."""
    probes = config.getoption("--internal-probes")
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
