"""Check result decoding against the column's actual character set."""

# pyright: reportPrivateUsage=false

import pytest

from sqlaero import _sqlaero


@pytest.mark.parametrize("collation_id", [11, 65])
@pytest.mark.parametrize("space_count", [0, 256 * 1024])
def test_ascii_json_rejects_raw_non_ascii_at_the_text_decoder_offset(
    collation_id: int, space_count: int,
) -> None:
    payload = b" " * space_count + '"é"'.encode()
    with pytest.raises(UnicodeDecodeError) as plain:
        _sqlaero._decode_field(245, payload, collation_id=collation_id)
    with pytest.raises(UnicodeDecodeError) as parsed:
        _sqlaero._decode_field(245, payload, collation_id=collation_id, decode_json=True)
    assert parsed.value.args == plain.value.args
    assert (parsed.value.encoding, parsed.value.start, parsed.value.end) == (
        "ascii", space_count + 1, space_count + 2,
    )


@pytest.mark.parametrize("collation_id", [11, 65])
def test_ascii_json_can_represent_unicode_with_ascii_escapes(collation_id: int) -> None:
    assert _sqlaero._decode_field(
        245, b'"\\u00e9"', collation_id=collation_id, decode_json=True,
    ) == "é"
