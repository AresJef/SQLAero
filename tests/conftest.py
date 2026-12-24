"""Keep free-threaded runs GIL-free across collection and test execution."""

from collections.abc import Iterator
import sys
import sysconfig

import pytest


def check_gil() -> None:
    enabled = getattr(sys, "_is_gil_enabled", None)
    forced = getattr(sys, "_xoptions", {}).get("gil") == "1"
    if enabled is not None and sysconfig.get_config_var("Py_GIL_DISABLED") == 1 and not forced:
        assert enabled() is False, "a free-threaded test enabled the GIL"


def pytest_sessionstart(session: pytest.Session) -> None:
    check_gil()


def pytest_sessionfinish(session: pytest.Session) -> None:
    check_gil()


@pytest.fixture(autouse=True)
def guard_gil() -> Iterator[None]:
    check_gil()
    yield
    check_gil()
