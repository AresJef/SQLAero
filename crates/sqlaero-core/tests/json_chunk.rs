//! JSON chunk and dictionary token contracts.

use sqlaero_core::json::{Error, Options, Writer};
use sqlaero_transcode::structure::DictionaryId;
use sqlaero_transcode::value::{ChunkRef, Consumer, ScalarRef, Validity};

#[test]
fn bounded_chunks_share_delimiters_and_respect_masked_payloads() {
    let options = Options::default();
    let mut writer = Writer::new();
    writer.array_start().unwrap();
    let chunks = [
        ChunkRef::I64(&[]),
        ChunkRef::I64(&[i64::MIN, 7]),
        ChunkRef::U64(&[u64::MAX]),
        ChunkRef::Bool(&[false, true]),
        ChunkRef::F64(&[2.5, f64::NEG_INFINITY]),
        ChunkRef::range(1, -2, 3).unwrap(),
        ChunkRef::masked_i64(&[7, 10], Validity::Bools(&[false, true])).unwrap(),
        ChunkRef::masked_u64(&[5, 9], Validity::Bools(&[true, false])).unwrap(),
        ChunkRef::masked_f64(
            &[f64::INFINITY, -0.0, f64::NAN],
            Validity::Bitmap(&[0b0110_0000], 4),
        )
        .unwrap(),
        ChunkRef::masked_bool(&[true, true, false], Validity::Bools(&[true, false, true])).unwrap(),
    ];
    for chunk in chunks {
        writer.write_chunk(chunk, &options).unwrap();
    }
    writer.write(ScalarRef::Null, &options).unwrap();
    writer.array_end().unwrap();
    assert_eq!(
        writer.finish().unwrap(),
        concat!(
            "[-9223372036854775808,7,18446744073709551615,false,true,2.5,null,1,-1,-3,",
            "null,10,5,null,null,-0.0,null,true,null,false,null]"
        )
    );
}

#[test]
fn chunk_windows_offset_ranges_slices_and_validity_in_source_order() {
    let options = Options::default();
    let mut writer = Writer::new();
    writer.array_start().unwrap();
    writer
        .write_chunk_window(
            ChunkRef::range(i64::MIN, i64::MAX, 3).unwrap(),
            2..3,
            &options,
        )
        .unwrap();
    writer
        .write_chunk_window(ChunkRef::F64(&[0.0, -0.0, 1.5]), 1..2, &options)
        .unwrap();
    let chunk = ChunkRef::masked_bool(
        &[false, true, true, false],
        Validity::Bitmap(&[0x80, 0x05], 7),
    )
    .unwrap();
    writer.write_chunk_window(chunk, 1..4, &options).unwrap();
    writer.array_end().unwrap();
    assert_eq!(
        writer.finish().unwrap(),
        "[9223372036854775806,-0.0,true,null,false]"
    );
}

#[test]
fn strict_chunk_failure_preserves_index_and_poisons_document() {
    let options = Options { allow_nan: false };
    let mut writer = Writer::new();
    writer.array_start().unwrap();
    let chunk = ChunkRef::masked_f64(
        &[f64::NAN, f64::INFINITY, 1.5, f64::NAN],
        Validity::Bools(&[true, false, true, true]),
    )
    .unwrap();
    assert!(matches!(
        writer.write_chunk_window(chunk, 1..4, &options),
        Err((3, Error::NonFinite))
    ));
    assert!(writer.pending_output().is_err());
    assert!(writer.array_end().is_err());
    assert!(writer.finish().is_err());
}

#[test]
fn state_error_precedes_float_rendering_outside_an_array() {
    let options = Options { allow_nan: false };
    let mut writer = Writer::new();
    let chunk = ChunkRef::F64(&[f64::NAN, 1.5, f64::INFINITY]);
    assert!(matches!(
        writer.write_chunk_window(chunk, 1..3, &options),
        Err((2, Error::State("document already has a root")))
    ));
    assert!(writer.finish().is_err());
}

#[test]
fn cached_text_reuses_the_token_under_its_dictionary_identity() {
    let options = Options::default();
    let first = DictionaryId::new().unwrap();
    let second = DictionaryId::new().unwrap();
    let mut writer = Writer::new();
    writer.array_start().unwrap();
    assert!(!writer.write_dict_cached(first, 0, &options).unwrap());
    writer
        .write_dict_text(first, 0, "中\n\u{0}", &options)
        .unwrap();
    assert!(writer.write_dict_cached(first, 0, &options).unwrap());
    assert!(!writer.write_dict_cached(second, 0, &options).unwrap());
    writer
        .write_dict_text(second, 0, "other", &options)
        .unwrap();
    assert_eq!(
        writer.pending_output().unwrap(),
        "[\"中\\n\\u0000\",\"中\\n\\u0000\",\"other\""
    );
    writer.consume_output().unwrap();
    assert!(writer.write_dict_cached(first, 0, &options).unwrap());
    writer.array_end().unwrap();
    assert_eq!(writer.finish_tail().unwrap(), ",\"中\\n\\u0000\"]");
}

#[test]
fn non_array_chunks_use_the_same_state_as_individual_values() {
    let options = Options::default();
    let mut writer = Writer::new();
    writer.object_start().unwrap();
    writer.key("a").unwrap();
    writer.write_chunk(ChunkRef::F64(&[2.5]), &options).unwrap();
    writer.key("b").unwrap();
    writer
        .write_chunk(ChunkRef::Bool(&[true]), &options)
        .unwrap();
    writer.object_end().unwrap();
    assert_eq!(writer.finish().unwrap(), "{\"a\":2.5,\"b\":true}");
}
