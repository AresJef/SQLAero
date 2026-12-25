"""A measurement boundary must execute the existing production value visitor."""

# pyright: reportPrivateUsage=false

from datetime import date, datetime, time, timedelta
from decimal import Decimal
from argparse import Namespace
import json
from pathlib import Path
from types import SimpleNamespace
from typing import Any

import pytest

from sqlaero import _sqlaero
from tools.benchmark import Case, collect, fingerprint, network_target, quality, target

pytestmark = pytest.mark.benchmark_tool


@pytest.mark.parametrize("version", [None, "TLSv1.3"])
def test_connection_validation_fingerprint_accepts_both_public_tls_contracts(version: str | None) -> None:
    def obsolete(_connection: object) -> object:
        raise AssertionError("the current connection must not use its removed TLS alias")

    legacy = type("Connection", (), {"server_version": "8.4.13", "tls_version": version})
    current = type("Connection", (), {
        "server_version": "8.4.13", "tls_version": property(obsolete),
        "tls_info": None if version is None else SimpleNamespace(version=version),
    })
    assert fingerprint(legacy()) == fingerprint(current())


@pytest.mark.parametrize("configured", [None, "", "   "])
def test_network_recipe_requires_an_explicit_fixture(
    monkeypatch: pytest.MonkeyPatch, configured: str | None,
) -> None:
    if configured is None:
        monkeypatch.delenv("SQLAERO_TEST_MYSQL_ROOT", raising=False)
    else:
        monkeypatch.setenv("SQLAERO_TEST_MYSQL_ROOT", configured)
    case = Case("connect/84/unix/disabled/full", {"server": "84", "transport": "unix"}, "connect")
    with pytest.raises(ValueError, match="SQLAERO_TEST_MYSQL_ROOT"):
        network_target(case, None, {})


@pytest.mark.parametrize("fields", [
    {}, {"port": None}, {"port": ""}, {"port": " "}, {"port": "abc"},
    {"port": " 15384 "}, {"port": "+15384"}, {"port": "-1"}, {"port": "15384.0"},
    {"port": "１５３８４"}, {"port": "0"}, {"port": "65536"}, {"port": False},
    {"port": True}, {"port": 15384.0}, {"port": 0}, {"port": 65536},
])
def test_tcp_requires_valid_fixture_port(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, fields: dict[str, object],
) -> None:
    (tmp_path / "97").mkdir()
    (tmp_path / "97/state.json").write_text(json.dumps({"test_password": "fixture-only", **fields}))
    monkeypatch.setenv("SQLAERO_TEST_MYSQL_ROOT", str(tmp_path))
    case = Case("connect/97/tcp/disabled/cached", {"server": "97", "transport": "tcp"}, "connect")
    with pytest.raises(ValueError, match="port"):
        network_target(case, None, {})


@pytest.mark.parametrize("port", ["15384", 15384])
@pytest.mark.parametrize("current", [False, True])
def test_connection_measurement_prepares_each_public_key_contract(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, current: bool, port: str | int,
) -> None:
    (tmp_path / '84').mkdir()
    (tmp_path / '84/state.json').write_text(json.dumps({
        'test_password': 'owned-test-only', 'port': port,
    }))
    monkeypatch.setenv('SQLAERO_TEST_MYSQL_ROOT', str(tmp_path))
    observed: dict[str, object] = {}

    def legacy_connect(*, server_public_key_path: Path, **settings: Any) -> object:
        observed.update(settings, key=server_public_key_path, contract='legacy')
        return object()

    def current_connect(*, server_public_key: Path, **settings: Any) -> object:
        observed.update(settings, key=server_public_key, contract='current')
        return object()

    def ssl(**_settings: object) -> None:
        return None

    native = SimpleNamespace(connect=current_connect if current else legacy_connect,
                             SSL=ssl)
    case = Case('connect/84/tcp/disabled/cached', {
        'server': '84', 'transport': 'tcp', 'tls': 'disabled', 'auth': 'cached',
    }, 'connect')
    task = network_target(case, native, {})
    assert observed == {}
    task.call()
    assert observed['key'] == tmp_path / '84/data/public_key.pem'
    assert observed['contract'] == ('current' if current else 'legacy')
    assert observed['user'] == 'sqlaero'
    assert type(observed['port']) is int and observed['port'] == 15384


def test_mixed_valid_and_misspelled_case_ids_do_not_silently_reduce_coverage(tmp_path: Path) -> None:
    package = str(Path(_sqlaero.__file__).parent.parent)
    arguments = Namespace(output=str(tmp_path / 'run'), legacy=False, prefix=[],
                          case=['escape/none/v0/scalar', 'execute/84/unix/select/R100'],
                          reference=package, candidate=package, config=None,
                          command='calibrate', cycles=1, seconds=1,
                          target_ms=2, minimum_ms=1)
    with pytest.raises(ValueError, match='Unknown or inapplicable case IDs'):
        collect(arguments)
    assert not (tmp_path / 'run').exists()


@pytest.mark.parametrize("value", [
    None, True, 123, -0.0, Decimal("1.2300"), "a'\\\x00中文", b"\x00'\\",
    date(2024, 2, 29), datetime(2024, 2, 29, 3, 4, 5),
    time(3, 4, 5, 123), timedelta(days=-4, microseconds=5),
    [], (), [1, "x", None], (True, [2, ("中",)]),
])
@pytest.mark.parametrize("no_backslash", [False, True])
def test_native_owner_matches_production_binding(value: object, no_backslash: bool) -> None:
    owner = _sqlaero._encode_value(value, no_backslash=no_backslash)
    request = _sqlaero._bind_sql("SELECT %s", value, itemize=False, no_backslash=no_backslash)[0]
    assert owner.to_bytes() == request[len(b"\x03SELECT "):]
    assert _sqlaero._prepare_encoder(no_backslash=no_backslash).encode(value).to_bytes() == owner.to_bytes()
    assert len(owner) == len(owner.to_bytes())


def test_native_owner_retains_completed_bytes_independently() -> None:
    value = [1, 2]
    owner = _sqlaero._encode_value(value)
    value.clear()
    assert owner.to_bytes() == b"(1,2)"
    with pytest.raises(TypeError):
        _sqlaero._encode_value([[[object()]]])


def test_cpu_snapshot_allowance_is_not_wall_timer_precision() -> None:
    sample = {"wall_ns": 2_000_000, "cpu_ns": 2_000_000, "cpu_quality": True,
              "snapshot_ns": 1000,
              "clock": {"margin_ns": 30_000, "timer_read_allowance_ns": 200}}
    assert quality(sample, 1_000_000) is None
    sample["cpu_ns"] = 1_500_000
    assert quality(sample, 1_000_000) == "off_cpu_proxy"


@pytest.mark.parametrize('mode', [
    'snapshot-cold', 'snapshot-cached', 'notes-cached', 'additional-cached',
    'code-small', 'code-large',
])
def test_diagnostic_measurements_use_the_public_snapshot_and_code_contract(mode: str) -> None:
    task = target(Case('diagnostic/' + mode, mode, 'diagnostic'), _sqlaero, None, {})
    first, second = task.call(), task.call()
    assert fingerprint(first) == fingerprint(second)
    if mode == 'snapshot-cold':
        assert first is not second and getattr(first, 'message') == 'benchmark diagnostic'
    elif mode == 'snapshot-cached':
        assert first is second and getattr(first, 'code') == 65537
    elif mode in ('notes-cached', 'additional-cached'):
        assert first == () and first is second
    else:
        assert type(first) is int and first == (1 << 200 if mode == 'code-large' else 65537)
