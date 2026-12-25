"""Keep free-threaded runs GIL-free across collection and test execution."""

from collections.abc import Iterator
import sys
import sysconfig

import pytest


def check_gil() -> None:
    enabled = getattr(sys, "_is_gil_enabled", None)
    forced = getattr(sys, "_xoptions", {}).get("gil") == "1"
    if enabled is not None and sysconfig.get_config_var("Py_GIL_DISABLED") == 1 and not forced:
        if enabled() is not False:
            raise AssertionError("a free-threaded test enabled the GIL")


def pytest_sessionstart(session: pytest.Session) -> None:
    check_gil()


@pytest.hookimpl(tryfirst=True)
def pytest_collection_modifyitems(items: list[pytest.Item]) -> None:
    """Mark shared server mutations before pytest evaluates -m expressions."""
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
