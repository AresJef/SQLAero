"""Offline TLS configuration and publication of normalized versions."""

from concurrent.futures import ThreadPoolExecutor
from threading import Barrier
import os
from pathlib import Path

import pytest
from sqlaero import SSL


def test_tls_version_cache_publishes_one_identity() -> None:
    config = SSL(mode='DISABLED', min_tls_version='TLSv1.2', max_tls_version='TLSv1.3')

    ready = Barrier(4, timeout=5)

    def versions(_: int) -> tuple[str, str | None]:
        ready.wait()
        return config.min_tls_version, config.max_tls_version

    with ThreadPoolExecutor(max_workers=4) as pool:
        results = list(pool.map(versions, range(32)))
    assert results[0] == ('TLSv1.2', 'TLSv1.3')
    assert all(low is results[0][0] and high is results[0][1] for low, high in results)
    assert SSL().max_tls_version is None


def test_tls_long_server_name_is_rejected_before_transport() -> None:
    with pytest.raises(ValueError, match='server_name must be a valid DNS name or IP'):
        SSL(server_name='x' * 100_000)


def test_tls_byte_path_is_normalized_once(tmp_path: Path) -> None:
    root = Path(__file__).resolve().parents[1]
    anchors = root / 'crates/sqlaero-core/tests/fixtures/tls-diagnostics/anchors.pem'
    path = tmp_path / 'ca-测试.pem'
    path.write_bytes(anchors.read_bytes())

    class BytePath:
        calls = 0

        def __fspath__(self) -> bytes:
            self.calls += 1
            return os.fsencode(path)

    source = BytePath()
    config = SSL(ca_file=source)
    assert source.calls == 1
    assert config.min_tls_version == 'TLSv1.2'


def test_tls_non_bmp_path_calls_protocol_once(tmp_path: Path) -> None:
    anchors = Path(__file__).resolve().parents[1] / 'crates/sqlaero-core/tests/fixtures/tls-diagnostics/anchors.pem'
    path = tmp_path / 'anchor-\U0001f642.pem'
    path.write_bytes(anchors.read_bytes())

    class TextPath:
        calls = 0

        def __fspath__(self) -> str:
            self.calls += 1
            return str(path)

    source = TextPath()
    SSL(ca_file=source)
    assert source.calls == 1


@pytest.mark.parametrize('prefix', [254, 255, 256, 100_000])
def test_wide_path_surrogates_follow_filesystem_validation(prefix: int) -> None:
    class WidePath:
        calls = 0

        def __fspath__(self) -> str:
            self.calls += 1
            return 'x' * prefix + '\ud83d\ude00\U0001f642\ud800a\udfff\0'

    source = WidePath()
    if os.name == 'nt':
        with pytest.raises(ValueError, match='must be a nonempty filesystem path without NUL'):
            SSL(ca_file=source)
    else:
        with pytest.raises(UnicodeEncodeError, match='surrogates not allowed') as error:
            SSL(ca_file=source)
        assert type(error.value) is UnicodeEncodeError
        assert error.value.start == prefix
    assert source.calls == 1
