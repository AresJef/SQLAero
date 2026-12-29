"""Check result decoding against the column's actual character set."""

# pyright: reportPrivateUsage=false

import pytest

from sqlaero import _sqlaero
from sqlaero.errors import DataError


@pytest.mark.parametrize("collation_id", [11, 65])
@pytest.mark.parametrize("space_count", [0, 256 * 1024])
def test_ascii_json_rejects_raw_non_ascii_at_the_text_decoder_offset(
    collation_id: int, space_count: int,
) -> None:
    payload = b" " * space_count + '"é"'.encode()
    with pytest.raises(UnicodeDecodeError) as plain:
        _sqlaero._decode_field(245, payload, collation_id=collation_id)
    with pytest.raises(DataError) as parsed:
        _sqlaero._decode_field(245, payload, collation_id=collation_id, decode_json=True)
    assert parsed.value.code == 65545
    cause = parsed.value.__cause__
    assert isinstance(cause, UnicodeDecodeError) and cause.args == plain.value.args
    assert (cause.encoding, cause.start, cause.end) == (
        "ascii", space_count + 1, space_count + 2,
    )


@pytest.mark.parametrize("collation_id", [11, 65])
def test_ascii_json_can_represent_unicode_with_ascii_escapes(collation_id: int) -> None:
    assert _sqlaero._decode_field(
        245, b'"\\u00e9"', collation_id=collation_id, decode_json=True,
    ) == "é"


@pytest.mark.parametrize(("collation", "payload", "start", "end"), [
    (63, b'"\xf0\x9f', 1, 3),
    pytest.param(
        255, b'"' + b'a' * 262142 + "中".encode() + b'\xff"', 262146, 262147,
        id="utf8mb4-invalid-after-window",
    ),
    (33, '"😀"'.encode(), 1, 2),
    (54, b'\x00"\xd8\x00', 2, 4),
    (60, b'\x00\x00\x00"\x00', 4, 5),
])
def test_json_encoding_failure_preserves_source_bytes(
    collation: int, payload: bytes, start: int, end: int,
) -> None:
    with pytest.raises(DataError) as failure:
        _sqlaero._decode_field(245, payload, collation_id=collation, decode_json=True)
    assert failure.value.code == 65545
    cause = failure.value.__cause__
    assert isinstance(cause, UnicodeDecodeError)
    assert (cause.object, cause.start, cause.end) == (payload, start, end)
