//! Independent native expectations for the JSON target's minimal output chain.

use sqlaero_core::json::{DirectKey, Error, Options, Writer};
use sqlaero_transcode::decimal::Digits;
use sqlaero_transcode::value::{Consumer, ScalarRef};

#[test]
fn complete_short_strings_and_fragmented_strings_keep_one_json_state() {
    let mut writer = Writer::new();
    let options = Options::default();
    let width_boundary = "é".repeat(32);
    let above_boundary = "a".repeat(65);
    let mut root = Writer::new();
    root.write(ScalarRef::Text(&width_boundary), &options)
        .unwrap();
    assert_eq!(root.finish().unwrap(), format!("\"{width_boundary}\""));
    writer.array_start().unwrap();
    for value in [
        "",
        width_boundary.as_str(),
        above_boundary.as_str(),
        "a\"\\\n\0",
    ] {
        writer.write(ScalarRef::Text(value), &options).unwrap();
    }
    writer.object_start().unwrap();
    writer.key("tail").unwrap();
    writer.write(ScalarRef::Text("ok"), &options).unwrap();
    writer.object_end().unwrap();
    writer.array_end().unwrap();
    assert_eq!(
        writer.finish().unwrap(),
        format!(r#"["","{width_boundary}","{above_boundary}","a\"\\\n\u0000",{{"tail":"ok"}}]"#)
    );
}

#[test]
fn direct_keys_keep_the_same_object_state_across_fragment_draining() {
    let mut writer = Writer::new();
    let key = DirectKey::from_name("é😀".to_owned()).unwrap();
    writer.object_start().unwrap();
    writer.direct_key(&key).unwrap();
    writer
        .write(ScalarRef::Signed(7), &Options::default())
        .unwrap();
    let mut output = writer.pending_output().unwrap().to_owned();
    writer.consume_output().unwrap();
    writer.key("a\0x").unwrap();
    writer
        .write(ScalarRef::Signed(8), &Options::default())
        .unwrap();
    writer.object_end().unwrap();
    output.push_str(&writer.finish_tail().unwrap());
    assert_eq!(output, "{\"é😀\":7,\"a\\u0000x\":8}");

    let mut invalid = Writer::new();
    invalid.object_start().unwrap();
    invalid.direct_key(&key).unwrap();
    assert!(matches!(invalid.direct_key(&key), Err(Error::State(_))));
    assert!(invalid.finish().is_err());

    assert!(DirectKey::from_name("k".repeat(255)).is_ok());
    assert!(DirectKey::from_name("k".repeat(256)).is_err());
    for special in ["a\0z", "a\n", "a\\", "a\""] {
        assert!(matches!(DirectKey::from_name(special.to_owned()), Err(name) if name == special));
    }
}

#[test]
fn direct_decimal_scalars_preserve_scale_and_surrounding_values() {
    let mut writer = Writer::new();
    let options = Options::default();
    writer.array_start().unwrap();
    writer.write(ScalarRef::Signed(7), &options).unwrap();
    writer
        .write(
            ScalarRef::Decimal {
                negative: false,
                digits: Digits::Ascii(b"12500", b""),
                exponent: -3,
            },
            &options,
        )
        .unwrap();
    writer
        .write(
            ScalarRef::Decimal {
                negative: true,
                digits: Digits::Values(&[0]),
                exponent: -2,
            },
            &options,
        )
        .unwrap();
    writer.write(ScalarRef::Unsigned(8), &options).unwrap();
    writer.array_end().unwrap();
    assert_eq!(writer.finish().unwrap(), "[7,\"12.500\",\"-0.00\",8]");
}

#[test]
fn direct_decimal_crosses_a_fragment_boundary_without_losing_digits() {
    let mut writer = Writer::new();
    let digits = vec![1; 4097];
    writer
        .write(
            ScalarRef::Decimal {
                negative: false,
                digits: Digits::Values(&digits),
                exponent: 0,
            },
            &Options::default(),
        )
        .unwrap();
    assert_eq!(
        writer.finish().unwrap(),
        format!("\"{}\"", "1".repeat(4097))
    );
}

#[test]
fn invalid_direct_decimal_keeps_the_whole_writer_failed() {
    let options = Options::default();
    for digits in [Digits::Values(&[1, 10]), Digits::Ascii(b"1", b"a")] {
        let mut writer = Writer::new();
        writer.array_start().unwrap();
        writer.write(ScalarRef::Signed(7), &options).unwrap();
        assert!(matches!(
            writer.write(
                ScalarRef::Decimal {
                    negative: false,
                    digits,
                    exponent: 0,
                },
                &options,
            ),
            Err(Error::Range(_))
        ));
        assert!(writer.pending_output().is_err());
        assert!(writer.finish().is_err());
    }
}

#[test]
fn drained_prefix_keeps_container_and_open_string_state() {
    let mut writer = Writer::new();
    let options = Options::default();
    writer.array_start().unwrap();
    writer.text_start(None, &options).unwrap();
    writer.text_fragment("é\n", &options).unwrap();
    let mut published = writer.pending_output().unwrap().to_owned();
    writer.consume_output().unwrap();
    writer.text_fragment("tail", &options).unwrap();
    writer.text_end(&options).unwrap();
    writer.write(ScalarRef::Signed(7), &options).unwrap();
    writer.array_end().unwrap();
    published.push_str(&writer.finish_tail().unwrap());
    assert_eq!(published, "[\"é\\ntail\",7]");
}

#[test]
fn drained_writer_cannot_claim_its_tail_is_a_whole_document() {
    let mut writer = Writer::new();
    writer
        .write(ScalarRef::Signed(7), &Options::default())
        .unwrap();
    assert_eq!(writer.pending_output().unwrap(), "7");
    writer.consume_output().unwrap();
    assert!(writer.finish().is_err());
}

#[test]
fn failed_or_incomplete_stream_never_publishes_a_tail() {
    let mut writer = Writer::new();
    writer.array_start().unwrap();
    writer.consume_output().unwrap();
    assert!(writer.finish_tail().is_err());
    let mut writer = Writer::new();
    writer.array_start().unwrap();
    writer.consume_output().unwrap();
    assert!(
        writer
            .write(ScalarRef::Float(f64::NAN), &Options { allow_nan: false })
            .is_err()
    );
    assert!(writer.pending_output().is_err());
    assert!(writer.consume_output().is_err());
    assert!(writer.finish_tail().is_err());
}

#[test]
fn bounded_integer_blocks_remain_one_exact_number() {
    let mut writer = Writer::new();
    writer.array_start().unwrap();
    writer.integer_start(true).unwrap();
    writer.integer_fragment(b"123").unwrap();
    writer.integer_fragment(b"000000007").unwrap();
    writer.integer_end().unwrap();
    writer
        .write(ScalarRef::Signed(8), &Options::default())
        .unwrap();
    writer.array_end().unwrap();
    assert_eq!(writer.finish().unwrap().as_bytes(), b"[-123000000007,8]");
}

#[test]
fn incomplete_or_invalid_integer_cannot_publish_or_close_an_array() {
    let mut writer = Writer::new();
    writer.integer_start(false).unwrap();
    assert!(writer.integer_end().is_err());
    assert!(writer.finish().is_err());
    for digits in [b"".as_slice(), b"01", b"1e9", b"1_0", b"+7"] {
        let mut writer = Writer::new();
        writer.integer_start(false).unwrap();
        assert!(writer.integer_fragment(digits).is_err());
        assert!(writer.finish().is_err());
    }
    let mut writer = Writer::new();
    writer.array_start().unwrap();
    writer.integer_start(false).unwrap();
    writer.integer_fragment(b"7").unwrap();
    assert!(writer.array_end().is_err());
    assert!(writer.finish().is_err());
    let mut writer = Writer::new();
    writer.integer_start(false).unwrap();
    writer.integer_fragment(b"0").unwrap();
    assert!(writer.integer_fragment(b"0").is_err());
    assert!(writer.finish().is_err());
}

#[test]
fn scalar_values_keep_numeric_bits_and_json_categories() {
    let options = Options::default();
    let mut writer = Writer::new();
    writer.array_start().unwrap();
    for value in [
        ScalarRef::Null,
        ScalarRef::Boolean(true),
        ScalarRef::Boolean(false),
        ScalarRef::Signed(i64::MIN),
        ScalarRef::Unsigned(u64::MAX),
        ScalarRef::Float(-0.0),
        ScalarRef::Float(1.5),
    ] {
        writer.write(value, &options).unwrap();
    }
    writer.array_end().unwrap();
    assert_eq!(
        writer.finish().unwrap().as_bytes(),
        b"[null,true,false,-9223372036854775808,18446744073709551615,-0.0,1.5]"
    );
}

#[test]
fn unicode_and_controls_are_escaped_without_ascii_replacement() {
    let mut writer = Writer::new();
    writer
        .write(
            ScalarRef::Text("\"\\\0\u{8}\t\n\u{c}\r\u{1f}/é😀"),
            &Options::default(),
        )
        .unwrap();
    assert_eq!(
        writer.finish().unwrap().as_bytes(),
        "\"\\\"\\\\\\u0000\\b\\t\\n\\f\\r\\u001f/é😀\"".as_bytes()
    );
}

#[test]
fn every_control_codepoint_and_adjacent_unicode_keep_exact_boundaries() {
    let mut input = String::from("é");
    for value in 0_u8..32 {
        input.push(char::from(value));
        input.push('😀');
    }
    let mut writer = Writer::new();
    writer
        .write(ScalarRef::Text(&input), &Options::default())
        .unwrap();
    let expected = concat!(
        "\"é",
        "\\u0000😀\\u0001😀\\u0002😀\\u0003😀\\u0004😀\\u0005😀\\u0006😀\\u0007😀",
        "\\b😀\\t😀\\n😀\\u000b😀\\f😀\\r😀\\u000e😀\\u000f😀",
        "\\u0010😀\\u0011😀\\u0012😀\\u0013😀\\u0014😀\\u0015😀\\u0016😀\\u0017😀",
        "\\u0018😀\\u0019😀\\u001a😀\\u001b😀\\u001c😀\\u001d😀\\u001e😀\\u001f😀\""
    );
    assert_eq!(writer.finish().unwrap(), expected);
}

#[test]
fn bounded_fragments_form_exactly_one_string() {
    let mut writer = Writer::new();
    let options = Options::default();
    writer.text_start(Some(6), &options).unwrap();
    writer.text_fragment("a", &options).unwrap();
    writer.text_fragment("😀\0", &options).unwrap();
    writer.text_end(&options).unwrap();
    assert_eq!(
        writer.finish().unwrap().as_bytes(),
        "\"a😀\\u0000\"".as_bytes()
    );
}

#[test]
fn unmeasured_utf8_fragments_keep_one_pass_source_conversion() {
    let mut writer = Writer::new();
    let options = Options::default();
    writer.text_start(None, &options).unwrap();
    writer.text_fragment("é", &options).unwrap();
    writer.text_fragment("😀", &options).unwrap();
    writer.text_end(&options).unwrap();
    assert_eq!(writer.finish().unwrap().as_bytes(), "\"é😀\"".as_bytes());
}

#[test]
fn all_nonfinite_floats_share_the_explicit_option() {
    for value in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let mut writer = Writer::new();
        writer
            .write(ScalarRef::Float(value), &Options::default())
            .unwrap();
        assert_eq!(writer.finish().unwrap().as_bytes(), b"null");
        let mut writer = Writer::new();
        assert!(matches!(
            writer.write(ScalarRef::Float(value), &Options { allow_nan: false }),
            Err(Error::NonFinite)
        ));
        assert!(writer.finish().is_err());
    }
}

#[test]
fn incomplete_or_reused_root_cannot_produce_a_successful_document() {
    assert!(Writer::new().finish().is_err());
    let mut writer = Writer::new();
    writer.array_start().unwrap();
    assert!(writer.finish().is_err());
    let mut writer = Writer::new();
    writer.write(ScalarRef::Null, &Options::default()).unwrap();
    assert!(writer.write(ScalarRef::Null, &Options::default()).is_err());
    assert!(writer.finish().is_err());
    let mut writer = Writer::new();
    writer.text_start(Some(2), &Options::default()).unwrap();
    assert!(writer.text_fragment("😀", &Options::default()).is_err());
    assert!(writer.finish().is_err());
    let mut writer = Writer::new();
    writer.object_start().unwrap();
    writer.key("x").unwrap();
    assert!(writer.object_end().is_err());
    assert!(writer.finish().is_err());
}

#[test]
fn actual_output_container_depth_is_64() {
    let mut writer = Writer::new();
    for _ in 0..64 {
        writer.array_start().unwrap();
    }
    writer.write(ScalarRef::Null, &Options::default()).unwrap();
    for _ in 0..64 {
        writer.array_end().unwrap();
    }
    let bytes = writer.finish().unwrap().into_bytes();
    assert_eq!(bytes.len(), 132);
    assert_eq!(&bytes[64..68], b"null");
    let mut writer = Writer::new();
    for _ in 0..64 {
        writer.array_start().unwrap();
    }
    assert!(matches!(writer.array_start(), Err(Error::Depth)));
    assert!(writer.finish().is_err());
}

#[test]
fn object_names_keep_full_nul_suffixes_and_nested_empty_shapes() {
    let mut writer = Writer::new();
    let options = Options::default();
    writer.object_start().unwrap();
    writer.key("a\0x").unwrap();
    writer.write(ScalarRef::Signed(7), &options).unwrap();
    writer.key("a\0y").unwrap();
    writer.write(ScalarRef::Signed(8), &options).unwrap();
    writer.key("rows").unwrap();
    writer.array_start().unwrap();
    writer.object_start().unwrap();
    writer.object_end().unwrap();
    writer.array_start().unwrap();
    writer.array_end().unwrap();
    writer.array_end().unwrap();
    writer.object_end().unwrap();
    assert_eq!(
        writer.finish().unwrap().as_bytes(),
        br#"{"a\u0000x":7,"a\u0000y":8,"rows":[{},[]]}"#
    );
}

#[test]
fn binary_is_rejected_even_when_empty() {
    let mut writer = Writer::new();
    assert!(matches!(
        writer.write(ScalarRef::Bytes(b""), &Options::default()),
        Err(Error::Unsupported("binary"))
    ));
    assert!(writer.finish().is_err());
}

#[test]
fn bounded_pending_output_charges_actual_escapes_and_retires_only_drained_bytes() {
    use sqlaero_transcode::buffer::CapacityError;
    let mut writer = Writer::new();
    writer.set_pending_limit(5);
    writer.array_start().unwrap();
    writer
        .write(ScalarRef::Text("\n"), &Options::default())
        .unwrap();
    assert_eq!(writer.pending_output().unwrap(), "[\"\\n\"");
    writer.consume_output().unwrap();
    writer.signed(1234).unwrap();
    assert_eq!(writer.pending_output().unwrap(), ",1234");
    assert!(matches!(
        writer.array_end(),
        Err(Error::Capacity(CapacityError::Limit {
            required: 6,
            limit: 5
        }))
    ));
    assert!(matches!(writer.finish_tail(), Err(Error::State(_))));
}
