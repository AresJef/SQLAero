//! Checked binary rows borrowing the shared result's native byte owner.

use super::framing::WireError;
use super::lenenc;
use crate::memory::Buffer;
use crate::result::text::{Cell, Column, ResultError};
use crate::result::value::{FieldValue, RowEncoding};

/// Return the binary row bitmap width, including the two reserved bits.
///
/// # Errors
/// Rejects column counts whose rounded bit count overflows.
pub fn null_bitmap_len(columns: usize) -> Result<usize, WireError> {
    Ok(columns
        .checked_add(9)
        .ok_or(WireError::Malformed("binary NULL bitmap overflow"))?
        / 8)
}

enum Layout {
    Null,
    Fixed(usize),
    Temporal,
    LengthEncoded,
}

fn layout(code: u8) -> Option<Layout> {
    Some(match code {
        1 => Layout::Fixed(1),
        2 | 13 => Layout::Fixed(2),
        3 | 4 | 9 => Layout::Fixed(4),
        5 | 8 => Layout::Fixed(8),
        6 => Layout::Null,
        7 | 10..=12 | 14 => Layout::Temporal,
        0 | 15 | 16 | 242 | 245..=255 => Layout::LengthEncoded,
        _ => return None,
    })
}

/// Restore the canonical wire width of a scanned field. Temporal spans
/// retain their length byte. Binary NULLs are charged in the row bitmap.
///
/// # Errors
/// Rejects unknown non-NULL binary column types.
pub fn field_wire_len(
    encoding: RowEncoding,
    code: u8,
    span: Option<usize>,
) -> Result<usize, WireError> {
    let Some(len) = span else {
        return Ok(usize::from(matches!(encoding, RowEncoding::Text)));
    };
    if matches!(encoding, RowEncoding::Binary) {
        match layout(code).ok_or(WireError::Malformed("unknown binary column type"))? {
            Layout::Null => return Ok(0),
            Layout::Fixed(_) | Layout::Temporal => return Ok(len),
            Layout::LengthEncoded => {}
        }
    }
    Ok(len.saturating_add(lenenc::encoded_len(len as u64)))
}

/// Validate one binary row and optionally store spans in its actual byte owner.
/// `base` is the row's absolute offset in that owner. Discarded rows undergo
/// exactly the same field and end-of-row checks without retaining locations.
///
/// # Errors
/// Returns malformed data, unsupported binary types or an actual quota error.
pub fn scan_row(
    data: &[u8],
    columns: &[Column],
    base: usize,
    mut fields: Option<&mut Buffer<Cell>>,
) -> Result<(), ResultError> {
    let initial = fields.as_ref().map_or(0, |fields| fields.len());
    let result = (|| {
        base.checked_add(data.len())
            .ok_or(WireError::Malformed("binary row offset overflow"))?;
        if data.first() != Some(&0) {
            return Err(WireError::Malformed("expected binary row marker").into());
        }
        let bitmap_length = null_bitmap_len(columns.len())?;
        let mut position = 1 + bitmap_length;
        let bitmap = data
            .get(1..position)
            .ok_or(WireError::Malformed("truncated binary NULL bitmap"))?;
        if let Some(fields) = &mut fields {
            fields.reserve(columns.len())?;
        }
        for (index, column) in columns.iter().enumerate() {
            let bit = index + 2;
            let kind = if bitmap[bit / 8] & (1 << (bit % 8)) != 0 {
                Layout::Null
            } else {
                layout(column.type_code)
                    .ok_or(ResultError::Unsupported("unknown binary column type"))?
            };
            let start = position;
            let span = match kind {
                Layout::Null => None,
                Layout::Fixed(width) => Some((start, advance(data, &mut position, width)?)),
                Layout::Temporal => {
                    let length = *data
                        .get(position)
                        .ok_or(WireError::Malformed("missing binary temporal length"))?;
                    Some((
                        start,
                        advance(data, &mut position, usize::from(length) + 1)?,
                    ))
                }
                Layout::LengthEncoded => {
                    let width = length(data, &mut position)?;
                    Some((position, advance(data, &mut position, width)?))
                }
            };
            let field = if let Some((start, end)) = span {
                // This also validates temporal lengths/components when the row
                // is discarded instead of retained for a later Decode call.
                value(column, &data[start..end])?;
                Cell::range(base + start, base + end)?
            } else {
                Cell::null()
            };
            if let Some(fields) = &mut fields {
                fields.push(field)?;
            }
        }
        if position != data.len() {
            return Err(WireError::Malformed("unexpected trailing binary row bytes").into());
        }
        Ok(())
    })();
    if result.is_err()
        && let Some(fields) = fields
    {
        fields.truncate(initial);
    }
    result
}

/// Interpret a checked field span without converting native numbers to text.
/// Temporal spans include their length byte; length-encoded byte spans exclude
/// their prefix. The returned view cannot outlive the shared result byte owner.
///
/// # Errors
/// Rejects malformed field widths and unsupported binary column types.
pub fn value<'a>(column: &Column, raw: &'a [u8]) -> Result<FieldValue<'a>, WireError> {
    let unsigned = column.is_unsigned();
    Ok(match column.type_code {
        1 => {
            let [number] = array(raw)?;
            if unsigned {
                FieldValue::Unsigned(u64::from(number))
            } else {
                FieldValue::Signed(i64::from(number as i8))
            }
        }
        2 | 13 => {
            let number = u16::from_le_bytes(array(raw)?);
            if unsigned {
                FieldValue::Unsigned(u64::from(number))
            } else {
                FieldValue::Signed(i64::from(number as i16))
            }
        }
        3 | 9 => {
            let number = u32::from_le_bytes(array(raw)?);
            if unsigned {
                FieldValue::Unsigned(u64::from(number))
            } else {
                FieldValue::Signed(i64::from(number as i32))
            }
        }
        8 => {
            let number = u64::from_le_bytes(array(raw)?);
            if unsigned {
                FieldValue::Unsigned(number)
            } else {
                FieldValue::Signed(number as i64)
            }
        }
        4 => FieldValue::Float32(f32::from_le_bytes(array(raw)?)),
        5 => FieldValue::Float64(f64::from_le_bytes(array(raw)?)),
        6 if raw.is_empty() => FieldValue::Null,
        7 | 10 | 12 | 14 => calendar(column.type_code, raw)?,
        11 => duration(raw)?,
        0 | 15 | 16 | 242 | 245..=255 => FieldValue::Bytes(raw),
        _ => {
            return Err(WireError::Malformed(
                "unsupported binary field type or width",
            ));
        }
    })
}

fn array<const N: usize>(raw: &[u8]) -> Result<[u8; N], WireError> {
    raw.try_into()
        .map_err(|_| WireError::Malformed("invalid binary numeric width"))
}

fn advance(data: &[u8], position: &mut usize, width: usize) -> Result<usize, WireError> {
    *position = position
        .checked_add(width)
        .filter(|end| *end <= data.len())
        .ok_or(WireError::Malformed("truncated binary field"))?;
    Ok(*position)
}

fn length(data: &[u8], position: &mut usize) -> Result<usize, WireError> {
    let value = match lenenc::read(data, position) {
        Ok(Some(value)) => value,
        Ok(None) | Err(lenenc::Error::Reserved) => {
            return Err(WireError::Malformed("invalid binary field length marker"));
        }
        Err(lenenc::Error::Missing) => {
            return Err(WireError::Malformed("missing binary field length"));
        }
        Err(lenenc::Error::Truncated) => {
            return Err(WireError::Malformed("truncated binary field"));
        }
    };
    usize::try_from(value)
        .map_err(|_| WireError::Malformed("binary field length overflows native index"))
}

fn calendar(kind: u8, raw: &[u8]) -> Result<FieldValue<'_>, WireError> {
    let length = *raw
        .first()
        .ok_or(WireError::Malformed("missing binary calendar length"))?;
    let date_only = matches!(kind, 10 | 14);
    if raw.len() != usize::from(length) + 1 || !matches!(length, 0 | 4 | 7 | 11) {
        return Err(WireError::Malformed("invalid binary calendar length"));
    }
    let (year, month, day) = if length >= 4 {
        (u16::from_le_bytes([raw[1], raw[2]]), raw[3], raw[4])
    } else {
        (0, 0, 0)
    };
    let (hour, minute, second) = if length >= 7 {
        (raw[5], raw[6], raw[7])
    } else {
        (0, 0, 0)
    };
    let microsecond = if length == 11 {
        u32::from_le_bytes(array(&raw[8..])?)
    } else {
        0
    };
    if microsecond > 999_999 {
        return Err(WireError::Malformed("invalid binary calendar microseconds"));
    }
    if date_only {
        return Ok(FieldValue::Date { year, month, day });
    }
    Ok(FieldValue::Datetime {
        year,
        month,
        day,
        hour,
        minute,
        second,
        microsecond,
    })
}

fn duration(raw: &[u8]) -> Result<FieldValue<'_>, WireError> {
    let length = *raw
        .first()
        .ok_or(WireError::Malformed("missing binary TIME length"))?;
    if raw.len() != usize::from(length) + 1 || !matches!(length, 0 | 8 | 12) {
        return Err(WireError::Malformed("invalid binary TIME length"));
    }
    if length == 0 {
        return Ok(FieldValue::Duration(0));
    }
    let days = u32::from_le_bytes(array(&raw[2..6])?);
    let micros = if length == 12 {
        u32::from_le_bytes(array(&raw[9..])?)
    } else {
        0
    };
    if raw[1] > 1 || raw[6] > 23 || raw[7] > 59 || raw[8] > 59 || micros > 999_999 {
        return Err(WireError::Malformed("invalid binary TIME components"));
    }
    let seconds = ((i128::from(days) * 24 + i128::from(raw[6])) * 60 + i128::from(raw[7])) * 60
        + i128::from(raw[8]);
    let micros = seconds * 1_000_000 + i128::from(micros);
    Ok(FieldValue::Duration(if raw[1] == 1 {
        -micros
    } else {
        micros
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::{Pool, Scope};
    use crate::protocol::CapabilityFlags;
    use crate::result::text::{Receiver, Response};

    fn column(kind: u8, unsigned: bool) -> Column {
        let mut packet = Vec::new();
        for name in [b"def".as_slice(), b"", b"", b"", b"value", b""] {
            packet.push(name.len() as u8);
            packet.extend_from_slice(name);
        }
        packet.extend_from_slice(&[
            12,
            45,
            0,
            255,
            0,
            0,
            0,
            kind,
            u8::from(unsigned) * 32,
            0,
            6,
            0,
            0,
        ]);
        let mut receiver = Receiver::new(
            CapabilityFlags::CLIENT_PROTOCOL_41 | CapabilityFlags::CLIENT_DEPRECATE_EOF,
            Scope::new(Pool::new(1_000_000), 1_000_000).unwrap(),
            false,
        )
        .unwrap();
        receiver.push(&[1]).unwrap();
        receiver.push(&packet).unwrap();
        let Response::Rows(rows) = receiver.push(&[0xfe, 0, 0, 2, 0, 0, 0]).unwrap().unwrap()
        else {
            panic!("expected columns");
        };
        rows.columns[0]
    }

    #[test]
    fn wire_lengths_follow_scanned_spans_for_every_type() {
        for code in 0..=u8::MAX {
            let columns = [column(code, false)];
            let mut fields = Buffer::new();
            scan_row(&[0, 4], &columns, 0, Some(&mut fields)).unwrap();
            assert!(fields[0].get(&[]).unwrap().is_none());
            assert_eq!(field_wire_len(RowEncoding::Binary, code, None).unwrap(), 0);
            assert_eq!(field_wire_len(RowEncoding::Text, code, None).unwrap(), 1);
            let mut row = vec![0, 0];
            match code {
                1 | 7 | 10..=12 | 14 => row.push(0),
                2 | 13 => row.extend([0; 2]),
                3 | 4 | 9 => row.extend([0; 4]),
                5 | 8 => row.extend([0; 8]),
                6 => {}
                0 | 15 | 16 | 242 | 245..=255 => row.extend([2, 1, 2]),
                _ => {
                    assert!(matches!(
                        scan_row(&row, &columns, 0, None),
                        Err(ResultError::Unsupported(_))
                    ));
                    assert!(field_wire_len(RowEncoding::Binary, code, Some(0)).is_err());
                    continue;
                }
            }
            scan_row(&row, &columns, 0, Some(&mut fields)).unwrap();
            let span = fields[1].get(&row).unwrap().map(<[u8]>::len);
            assert_eq!(span.is_none(), code == 6);
            assert_eq!(
                field_wire_len(RowEncoding::Binary, code, span).unwrap(),
                row.len() - 2,
                "code {code}"
            );
        }
    }

    #[test]
    fn canonical_prefix_widths_at_length_boundaries() {
        for (len, prefix) in [
            (250, 1),
            (251, 3),
            (65535, 3),
            (65536, 4),
            (16777215, 4),
            (16777216, 9),
        ] {
            for encoding in [RowEncoding::Text, RowEncoding::Binary] {
                assert_eq!(
                    field_wire_len(encoding, 253, Some(len)).unwrap(),
                    len + prefix
                );
            }
        }
        assert_eq!(
            field_wire_len(RowEncoding::Text, 1, Some(usize::MAX)).unwrap(),
            usize::MAX
        );
    }

    #[test]
    fn bitmap_rounding_matches_scan_and_rejects_overflow() {
        for (count, width) in [(0, 1), (6, 1), (7, 2), (14, 2), (15, 3)] {
            assert_eq!(null_bitmap_len(count).unwrap(), width);
            let columns = vec![column(6, false); count];
            let row = vec![0; 1 + width];
            scan_row(&row, &columns, 0, None).unwrap();
            assert!(scan_row(&row[..width], &columns, 0, None).is_err());
        }
        assert_eq!(null_bitmap_len(usize::MAX - 9).unwrap(), usize::MAX / 8);
        assert!(null_bitmap_len(usize::MAX - 8).is_err());
        assert!(null_bitmap_len(usize::MAX).is_err());
    }

    #[test]
    fn row_spans_keep_nulls_empty_bytes_and_native_integer_bits_distinct() {
        let columns = [column(8, true), column(253, false), column(8, false)];
        let mut row = vec![0, 0b0001_0000];
        row.extend_from_slice(&u64::MAX.to_le_bytes());
        row.push(0);
        let mut fields = Buffer::new();
        scan_row(&row, &columns, 2, Some(&mut fields)).unwrap();
        let mut owner = vec![99, 99];
        owner.extend_from_slice(&row);
        assert_eq!(
            value(&columns[0], fields[0].get(&owner).unwrap().unwrap()).unwrap(),
            FieldValue::Unsigned(u64::MAX)
        );
        assert_eq!(fields[1].get(&owner).unwrap(), Some(b"".as_slice()));
        assert_eq!(fields[2].get(&owner).unwrap(), None);
        scan_row(&row, &columns, 0, None).unwrap();
    }

    #[test]
    fn fixed_width_values_apply_signedness_and_preserve_float_bits() {
        for (kind, bytes, expected) in [
            (1, vec![0xff], FieldValue::Signed(-1)),
            (2, vec![0xfe, 0xff], FieldValue::Signed(-2)),
            (9, (-3_i32).to_le_bytes().to_vec(), FieldValue::Signed(-3)),
            (
                8,
                i64::MIN.to_le_bytes().to_vec(),
                FieldValue::Signed(i64::MIN),
            ),
        ] {
            assert_eq!(value(&column(kind, false), &bytes).unwrap(), expected);
        }
        let FieldValue::Float64(number) =
            value(&column(5, false), &(-0.0_f64).to_le_bytes()).unwrap()
        else {
            panic!("expected native float");
        };
        assert_eq!(number.to_bits(), (-0.0_f64).to_bits());
        assert_eq!(
            value(&column(4, false), &1.5_f32.to_le_bytes()).unwrap(),
            FieldValue::Float32(1.5)
        );
    }

    #[test]
    fn temporal_values_keep_calendar_components_and_exact_negative_duration() {
        assert_eq!(
            value(&column(10, false), &[0]).unwrap(),
            FieldValue::Date {
                year: 0,
                month: 0,
                day: 0
            }
        );
        assert_eq!(
            value(&column(12, false), &[4, 0xea, 7, 0, 31]).unwrap(),
            FieldValue::Datetime {
                year: 2026,
                month: 0,
                day: 31,
                hour: 0,
                minute: 0,
                second: 0,
                microsecond: 0
            }
        );
        let mut time = vec![12, 1, 2, 0, 0, 0, 3, 4, 5];
        time.extend_from_slice(&123_456_u32.to_le_bytes());
        assert_eq!(
            value(&column(11, false), &time).unwrap(),
            FieldValue::Duration(-183_845_123_456)
        );
        // The official grouped temporal wire contract permits all four
        // widths. DATE/NEWDATE still expose date components by column type;
        // do not infer a narrower grammar from usual server serialization.
        for kind in [10, 14] {
            let columns = [column(kind, false)];
            for length in [0, 4, 7, 11] {
                let mut raw = vec![length];
                if length >= 4 {
                    raw.extend_from_slice(&[0xea, 7, 11, 5]);
                }
                if length >= 7 {
                    raw.extend_from_slice(&[3, 4, 5]);
                }
                if length == 11 {
                    raw.extend_from_slice(&123_456_u32.to_le_bytes());
                }
                let mut row = vec![0, 0];
                row.extend_from_slice(&raw);
                let mut fields = Buffer::new();
                scan_row(&row, &columns, 0, Some(&mut fields)).unwrap();
                scan_row(&row, &columns, 0, None).unwrap();
                assert_eq!(
                    value(&columns[0], fields[0].get(&row).unwrap().unwrap()).unwrap(),
                    if length == 0 {
                        FieldValue::Date {
                            year: 0,
                            month: 0,
                            day: 0,
                        }
                    } else {
                        FieldValue::Date {
                            year: 2026,
                            month: 11,
                            day: 5,
                        }
                    }
                );
            }
        }
    }

    #[test]
    fn malformed_rows_are_rejected_even_when_discarded() {
        let columns = [column(253, false)];
        for data in [
            vec![],
            vec![1, 0, 0],
            vec![0],
            vec![0, 0, 0xfb],
            vec![0, 0, 4, b'a'],
            vec![0, 0, 0, 99],
        ] {
            assert!(scan_row(&data, &columns, 0, None).is_err(), "{data:?}");
        }
        for data in [vec![0, 0, 1], vec![0, 0, 5, 1, 2, 3, 4, 5]] {
            assert!(scan_row(&data, &[column(10, false)], 0, None).is_err());
        }
        assert!(scan_row(&[0, 0, 0], &[column(0xaa, false)], 0, None).is_err());
        assert!(scan_row(&[0, 0, 0], &columns, usize::MAX, None).is_err());
    }
}
