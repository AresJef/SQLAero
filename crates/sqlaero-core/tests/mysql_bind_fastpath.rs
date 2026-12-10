//! Byte-level regression tests for the bulk MySQL writers.

use sqlaero_core::bind::{Context, value::TextSink};
use sqlaero_core::charset::{codec::Codec, resolve};
use sqlaero_core::protocol::prepared::Parameters;
use sqlaero_transcode::structure::DictionaryId;
use sqlaero_transcode::value::{ChunkRef, Consumer, ScalarRef, Validity};

fn context(limit: usize) -> Context {
    Context {
        codec: Codec::new(resolve(None, None).unwrap().charset),
        no_backslash_escapes: false,
        ansi_quotes: false,
        utc_confirmed: true,
        limit,
    }
}

#[test]
fn chunks_keep_scalar_order_validity_and_first_failure() {
    let floats = [f64::NAN, -0.0, f64::MAX];
    let masked = [false, true, true];
    for chunk in [
        ChunkRef::I64(&[i64::MIN, 1]),
        ChunkRef::U64(&[0, u64::MAX]),
        ChunkRef::Bool(&[true, false]),
        ChunkRef::F64(&floats),
        ChunkRef::range(9, -5, 4).unwrap(),
        ChunkRef::masked_i64(&[i64::MIN, 8, 9], Validity::Bools(&masked)).unwrap(),
        ChunkRef::masked_u64(&[1, u64::MAX, 9], Validity::Bitmap(&[0b110], 0)).unwrap(),
        ChunkRef::masked_f64(&floats, Validity::Bools(&masked)).unwrap(),
    ] {
        for limit in [7, 20, 1024] {
            let ctx = context(limit);
            let mut expected = b"prefix".to_vec();
            let mut sink = TextSink::new(&mut expected);
            let expected_result = chunk.iter().try_for_each(|item| sink.write(item, &ctx));
            let mut actual = b"prefix".to_vec();
            let result = TextSink::new(&mut actual).write_chunk(chunk, &ctx);
            assert_eq!(
                result.map_err(|error| error.to_string()),
                expected_result.map_err(|error| error.to_string())
            );
            assert_eq!(actual, expected);
        }
    }
}

#[test]
fn vector_chunks_keep_chunk_separators_and_refuse_an_insufficient_bound() {
    let mut output = b"(".to_vec();
    assert!(TextSink::try_write_vector_chunk(
        &mut output,
        ChunkRef::I64(&[2, -1]),
        false,
        1024
    ));
    let masked = ChunkRef::masked_f64(&[2.0, -0.0], Validity::Bitmap(&[0b10], 0)).unwrap();
    assert!(TextSink::try_write_vector_chunk(
        &mut output,
        masked,
        true,
        1024
    ));
    assert!(!TextSink::try_write_vector_chunk(
        &mut output,
        ChunkRef::Bool(&[true]),
        true,
        5
    ));
    output.push(b')');
    assert_eq!(output, b"(2,-1,NULL,-0.0e0)");
}

#[test]
fn dictionary_reuses_only_matching_context_and_checks_current_limit() {
    let mut output = Vec::new();
    let mut sink = TextSink::new(&mut output);
    let dict = DictionaryId::new().unwrap();
    let ctx = context(256);
    assert!(!sink.write_dict_cached(dict, 3, &ctx).unwrap());
    sink.write_dict_text(dict, 3, "a'b", &ctx).unwrap();
    assert!(sink.write_dict_cached(dict, 3, &ctx).unwrap());
    assert!(!sink.write_dict_cached(dict, 3, &context(10)).unwrap());
    let quote = Context {
        no_backslash_escapes: true,
        ..ctx
    };
    assert!(!sink.write_dict_cached(dict, 3, &quote).unwrap());
    sink.write_dict_text(dict, 3, "a'b", &quote).unwrap();
    assert!(sink.write_dict_cached(dict, 3, &quote).unwrap());
    assert_eq!(output, b"'a\\'b''a\\'b''a''b''a''b'");
}

#[test]
fn prepared_lengths_are_encoded_in_bytes_and_short_headers_fit_exactly() {
    let text = "é".repeat(125);
    let ctx = context(265);
    let mut wire = Parameters::new(1, 1, ctx.limit).unwrap();
    wire.text_start(Some(text.len()), &ctx).unwrap();
    wire.text_fragment(&text[..2], &ctx).unwrap();
    wire.text_fragment(&text[2..], &ctx).unwrap();
    wire.text_end(&ctx).unwrap();
    let packet = wire.finish().unwrap();
    assert_eq!(&packet[12..15], &[253, 0, 250]);
    assert_eq!(&packet[15..], text.as_bytes());

    let ctx = context(1024);
    for (length, prefix) in [(0, &[0][..]), (250, &[250]), (251, &[252, 251, 0])] {
        let mut wire = Parameters::new(1, 1, ctx.limit).unwrap();
        let data = vec![0x5c; length];
        wire.write(ScalarRef::Bytes(&data), &ctx).unwrap();
        let packet = wire.finish().unwrap();
        assert_eq!(&packet[12..14], &[252, 0]);
        assert_eq!(&packet[14..14 + prefix.len()], prefix);
        assert_eq!(&packet[14 + prefix.len()..], data);
    }
}
