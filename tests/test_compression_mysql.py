"""Public compression configuration and actual owned-connection snapshots."""

from typing import Literal

import pytest
from sqlaero import Compression, SSL
from tests._support.mysql_env import ROOT, fixture_port, live, requires_mysql


@requires_mysql
@pytest.mark.parametrize("label", ["84", "97"])
@pytest.mark.parametrize(("algorithm", "level"), [("zlib", None), ("zstd", 3), ("zstd", 10)])
def test_public_compression_reports_actual_server_facts_and_retains_closed_snapshot(
    label: str, algorithm: Literal["zlib", "zstd"], level: int | None,
) -> None:
    config = Compression(algorithms=algorithm, zstd_compression_level=level or 3)
    connection = live(label, compression=config)
    snapshot: Compression | None = None
    try:
        with connection.cursor() as cursor:
            cursor.execute("SELECT 10 AS v UNION ALL SELECT 20")
            assert cursor.fetchone() == (10,)
            columns = cursor.columns
            snapshot = connection.compression
            assert snapshot is not None
            assert type(snapshot) is type(config)
            assert snapshot is connection.compression
            assert snapshot.algorithms == (algorithm,)
            assert snapshot.zstd_compression_level == level
            assert cursor.columns is columns and cursor.fetchone() == (20,)
            cursor.execute("SHOW SESSION STATUS LIKE 'Compression_algorithm'")
            assert cursor.fetchone() == ("Compression_algorithm", algorithm)
            if level is not None:
                cursor.execute("SHOW SESSION STATUS LIKE 'Compression_level'")
                assert cursor.fetchone() == ("Compression_level", str(level))
            for owner, attribute, value in ((connection, "compression", None),
                                            (snapshot, "algorithms", ("uncompressed",)),
                                            (snapshot, "zstd_compression_level", 22)):
                with pytest.raises(AttributeError):
                    setattr(owner, attribute, value)
            payload = "中文😀'\\\x00" * 50_000
            cursor.execute("SELECT %s", payload)
            assert cursor.fetchone() == (payload,)
    finally:
        connection.close()
    assert connection.compression is snapshot
    assert config.algorithms == (algorithm,) and config.zstd_compression_level == level
    if algorithm == "zlib":
        assert "level" not in repr(snapshot)


@requires_mysql
@pytest.mark.parametrize("label", ["84", "97"])
def test_default_and_explicit_raw_permissions_return_none_without_mutating_the_config(label: str) -> None:
    raw = Compression(algorithms="uncompressed", zstd_compression_level=10)
    for settings in ({}, {"compression": None}, {"compression": "uncompressed"}, {"compression": raw}):
        connection = live(label, **settings)
        assert connection.compression is None
        connection.close()
        assert connection.compression is None
    assert raw.algorithms == ("uncompressed",) and raw.zstd_compression_level is None


@requires_mysql
@pytest.mark.parametrize("label", ["84", "97"])
def test_shorthand_permissions_and_one_reusable_config_match_native_negotiation(label: str) -> None:
    config = Compression(algorithms=("zstd", "zlib", "uncompressed"), zstd_compression_level=10)
    with live(label, compression=config) as first, live(label, compression=config) as second:
        a, b = first.compression, second.compression
        assert a is not None and b is not None
        assert a is not b and a.algorithms == b.algorithms == ("zlib",)
        assert a.zstd_compression_level is b.zstd_compression_level is None
        assert config.algorithms == ("zlib", "zstd", "uncompressed")
        assert config.zstd_compression_level == 10
    for source in ("zstd", ["zstd", "uncompressed"], ("zstd", "uncompressed")):
        with live(label, compression=source) as connection:
            snapshot = connection.compression
            assert snapshot is not None
            assert snapshot.algorithms == ("zstd",) and snapshot.zstd_compression_level == 3


@requires_mysql
@pytest.mark.parametrize("label", ["84", "97"])
def test_public_zstd_and_verified_tls_share_the_same_transport_and_snapshot(label: str) -> None:
    with live(label, host="127.0.0.1", port=fixture_port(label), unix_socket=None,
              ssl=SSL(mode="VERIFY_IDENTITY", ca_file=ROOT / "tls/ca.pem"),
              compression="zstd") as connection, connection.cursor() as cursor:
        assert connection.tls_info is not None
        assert connection.compression is not None
        assert connection.compression.algorithms == ("zstd",)
        cursor.execute("SELECT %s", "TLS+zstd 中文😀")
        assert cursor.fetchone() == ("TLS+zstd 中文😀",)
