"""Check incremental compression permissions across parser checkpoints."""

import pytest

from test_feature_expansion_a_compression import configured, prepared


def test_incremental_permissions_across_csv_and_sequence_work_windows() -> None:
    names = ['zStD'] * 1024 + [' UNCOMPRESSED ', 'zLib', 'ZSTD']
    # Place a delimiter on the first byte of the next CSV work window.
    csv = ' ' * (256 * 1024 - len(names[0])) + ','.join(names)
    expected = (('zlib', 'zstd', 'uncompressed'), 3)
    for value in (csv, names, tuple(names)):
        assert prepared(value) == prepared(configured(algorithms=value)) == expected
    with pytest.raises(ValueError, match=r'compression\[1027\]: compression algorithm must be'):
        prepared(names + ['zlib,zstd'])
