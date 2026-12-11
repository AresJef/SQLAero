//! Bounded native block and dictionary consumption contracts.

use sqlaero_transcode::decimal::{Header, Layout};
use sqlaero_transcode::structure::DictionaryId;
use sqlaero_transcode::value::{ChunkRef, Consumer, ScalarRef, Validity};

#[derive(Debug, PartialEq)]
enum Value {
    Null,
    Signed(i64),
    Unsigned(u64),
    FloatBits(u64),
    Bool(bool),
    Text(String),
}

#[derive(Default)]
struct Recorder {
    values: Vec<Value>,
    attempts: usize,
}

impl Consumer for Recorder {
    type Context = Option<usize>;
    type Error = &'static str;

    fn write(&mut self, value: ScalarRef<'_>, stop_at: &Self::Context) -> Result<(), Self::Error> {
        let index = self.attempts;
        self.attempts += 1;
        if *stop_at == Some(index) {
            return Err("target stopped");
        }
        self.values.push(match value {
            ScalarRef::Null => Value::Null,
            ScalarRef::Signed(value) => Value::Signed(value),
            ScalarRef::Unsigned(value) => Value::Unsigned(value),
            ScalarRef::Float(value) => Value::FloatBits(value.to_bits()),
            ScalarRef::Boolean(value) => Value::Bool(value),
            ScalarRef::Text(value) => Value::Text(value.to_owned()),
            _ => return Err("unexpected scalar"),
        });
        Ok(())
    }

    fn integer_start(
        &mut self,
        _: bool,
        _: Option<usize>,
        _: &Self::Context,
    ) -> Result<(), Self::Error> {
        Err("unexpected fragment")
    }
    fn integer_fragment(&mut self, _: &str, _: &Self::Context) -> Result<(), Self::Error> {
        Err("unexpected fragment")
    }
    fn integer_end(&mut self, _: &Self::Context) -> Result<(), Self::Error> {
        Err("unexpected fragment")
    }
    fn decimal_start(
        &mut self,
        _: Header,
        _: &Self::Context,
    ) -> Result<Option<Layout>, Self::Error> {
        Err("unexpected fragment")
    }
    fn decimal_fragment(&mut self, _: &str, _: &Self::Context) -> Result<(), Self::Error> {
        Err("unexpected fragment")
    }
    fn decimal_end(&mut self, _: &Self::Context) -> Result<(), Self::Error> {
        Err("unexpected fragment")
    }
    fn text_start(&mut self, _: Option<usize>, _: &Self::Context) -> Result<(), Self::Error> {
        Err("unexpected fragment")
    }
    fn text_fragment(&mut self, _: &str, _: &Self::Context) -> Result<(), Self::Error> {
        Err("unexpected fragment")
    }
    fn text_end(&mut self, _: &Self::Context) -> Result<(), Self::Error> {
        Err("unexpected fragment")
    }
    fn bytes_start(&mut self, _: usize, _: &Self::Context) -> Result<(), Self::Error> {
        Err("unexpected fragment")
    }
    fn bytes_fragment(&mut self, _: &[u8], _: &Self::Context) -> Result<(), Self::Error> {
        Err("unexpected fragment")
    }
    fn bytes_end(&mut self, _: &Self::Context) -> Result<(), Self::Error> {
        Err("unexpected fragment")
    }
}

#[test]
fn all_nine_chunks_write_native_values_and_keep_masked_positions() {
    let floats = [-0.0_f64, f64::from_bits(0x7FF8_0000_0000_0001)];
    let mask = Validity::Bools(&[true, false]);
    let bitmap = Validity::Bitmap(&[0x80, 0x02], 7);
    let chunks = [
        ChunkRef::I64(&[-2, 3]),
        ChunkRef::U64(&[0, u64::MAX]),
        ChunkRef::F64(&floats),
        ChunkRef::Bool(&[true, false]),
        ChunkRef::range(5, -2, 2).unwrap(),
        ChunkRef::masked_i64(&[-2, 3], mask).unwrap(),
        ChunkRef::masked_u64(&[u64::MAX, 1, 2], bitmap).unwrap(),
        ChunkRef::masked_f64(&floats, mask).unwrap(),
        ChunkRef::masked_bool(&[false, true], mask).unwrap(),
    ];
    let mut recorder = Recorder::default();
    for (chunk, length) in chunks.into_iter().zip([2, 2, 2, 2, 2, 2, 3, 2, 2]) {
        assert_eq!(chunk.len(), length);
        assert!(!chunk.is_empty());
        assert_eq!(chunk.iter().len(), length);
        recorder.write_chunk(chunk, &None).unwrap();
    }
    use Value::*;
    assert_eq!(
        recorder.values,
        [
            Signed(-2),
            Signed(3),
            Unsigned(0),
            Unsigned(u64::MAX),
            FloatBits(floats[0].to_bits()),
            FloatBits(floats[1].to_bits()),
            Bool(true),
            Bool(false),
            Signed(5),
            Signed(3),
            Signed(-2),
            Null,
            Unsigned(u64::MAX),
            Null,
            Unsigned(2),
            FloatBits(floats[0].to_bits()),
            Null,
            Bool(false),
            Null,
        ]
    );
}

#[test]
fn empty_chunks_write_nothing() {
    let empty = Validity::Bools(&[]);
    let chunks = [
        ChunkRef::I64(&[]),
        ChunkRef::U64(&[]),
        ChunkRef::F64(&[]),
        ChunkRef::Bool(&[]),
        ChunkRef::range(i64::MAX, i64::MAX, 0).unwrap(),
        ChunkRef::masked_i64(&[], empty).unwrap(),
        ChunkRef::masked_u64(&[], empty).unwrap(),
        ChunkRef::masked_f64(&[], empty).unwrap(),
        ChunkRef::masked_bool(&[], empty).unwrap(),
    ];
    let mut recorder = Recorder::default();
    for chunk in chunks {
        assert!(chunk.is_empty());
        assert_eq!(chunk.len(), 0);
        assert!(chunk.iter().next().is_none());
        recorder.write_chunk(chunk, &Some(0)).unwrap();
    }
    assert_eq!(recorder.attempts, 0);
}

#[test]
fn range_checks_endpoints_without_intermediate_i64_overflow() {
    for (start, step, expected) in [
        (i64::MIN, i64::MAX, [i64::MIN, -1, i64::MAX - 1]),
        (i64::MAX, -i64::MAX, [i64::MAX, 0, -i64::MAX]),
        (i64::MAX - 2, 1, [i64::MAX - 2, i64::MAX - 1, i64::MAX]),
        (i64::MIN + 2, -1, [i64::MIN + 2, i64::MIN + 1, i64::MIN]),
        (i64::MIN, 0, [i64::MIN; 3]),
    ] {
        let chunk = ChunkRef::range(start, step, 3).unwrap();
        let ChunkRef::Range(range) = chunk else {
            panic!("expected range")
        };
        assert_eq!(range.parts(), (start, step, 3));
        for (value, expected) in chunk.iter().zip(expected) {
            assert!(matches!(value, ScalarRef::Signed(actual) if actual == expected));
        }
    }
    assert!(ChunkRef::range(i64::MAX, 1, 2).is_none());
    assert!(ChunkRef::range(i64::MIN, -1, 2).is_none());
    assert!(ChunkRef::range(i64::MAX, i64::MIN, 3).is_none());
    assert!(ChunkRef::range(i64::MIN, i64::MIN, 1).is_some());
    assert!(ChunkRef::range(0, i64::MAX, usize::MAX).is_none());
    assert!(ChunkRef::range(0, 0, usize::MAX).is_some());
}

#[test]
fn validity_checks_dense_and_offset_bitmap_boundaries() {
    let dense = Validity::Bools(&[false, true]);
    assert!(!dense.is_valid(0));
    assert!(dense.is_valid(1));
    assert!(!dense.is_valid(2));
    assert!(dense.covers(2));
    assert!(!dense.covers(3));

    let bitmap = Validity::Bitmap(&[0x80, 0x01], 7);
    assert!(bitmap.is_valid(0));
    assert!(bitmap.is_valid(1));
    assert!(!bitmap.is_valid(2));
    assert!(!bitmap.is_valid(9));
    assert!(!bitmap.is_valid(usize::MAX));
    assert!(bitmap.covers(9));
    assert!(!bitmap.covers(10));
    assert!(Validity::Bitmap(&[0], 8).covers(0));
    assert!(!Validity::Bitmap(&[0], 9).covers(0));
    assert!(!Validity::Bitmap(&[0], usize::MAX).covers(usize::MAX));

    assert!(ChunkRef::masked_i64(&[0; 3], dense).is_none());
    assert!(ChunkRef::masked_u64(&[0; 10], bitmap).is_none());
    assert!(ChunkRef::masked_f64(&[0.0], Validity::Bitmap(&[], 0)).is_none());
    let values = [12, 34];
    let Some(ChunkRef::MaskedI64(slice)) = ChunkRef::masked_i64(&values, dense) else {
        panic!("expected masked signed values");
    };
    let (borrowed, validity) = slice.parts();
    assert!(std::ptr::eq(borrowed, values.as_slice()));
    assert!(validity.is_valid(1));
}

#[test]
fn masked_booleans_share_logical_positions_for_dense_and_offset_masks() {
    let values = [false, true, true];
    let dense = Validity::Bools(&[true, false, true]);
    let bitmap = Validity::Bitmap(&[0x80, 0x02], 7);
    for validity in [dense, bitmap] {
        let Some(ChunkRef::MaskedBool(slice)) = ChunkRef::masked_bool(&values, validity) else {
            panic!("expected masked boolean values");
        };
        assert_eq!(slice.iter().len(), values.len());
        assert!(slice.iter().eq([Some(false), None, Some(true)]));
        let mut recorder = Recorder::default();
        recorder
            .write_chunk(ChunkRef::MaskedBool(slice), &None)
            .unwrap();
        assert_eq!(
            recorder.values,
            [Value::Bool(false), Value::Null, Value::Bool(true)]
        );
    }
    assert!(ChunkRef::masked_bool(&values, Validity::Bools(&[true, false])).is_none());
    assert!(ChunkRef::masked_bool(&values, Validity::Bitmap(&[0x80], 7)).is_none());
}

#[test]
fn consumer_object_uses_defaults_and_stops_at_first_error() {
    let mut recorder = Recorder::default();
    let consumer: &mut dyn Consumer<Context = Option<usize>, Error = &'static str> = &mut recorder;
    let dictionary = DictionaryId::new().unwrap();
    assert!(!consumer.write_dict_cached(dictionary, 1, &Some(0)).unwrap());
    assert_eq!(
        consumer.write_dict_text(dictionary, 1, "字典", &Some(1)),
        Ok(())
    );
    assert_eq!(
        consumer.write_chunk(ChunkRef::I64(&[7, 8, 9]), &Some(2)),
        Err("target stopped")
    );
    assert_eq!(
        consumer.write_dict_text(dictionary, 1, "字典", &Some(3)),
        Err("target stopped")
    );
    assert_eq!(recorder.attempts, 4);
    assert_eq!(
        recorder.values,
        [Value::Text("字典".into()), Value::Signed(7)]
    );
}

#[test]
fn dictionary_ids_are_nonzero_increasing_and_unique_across_threads() {
    use std::collections::HashSet;

    let first = DictionaryId::new().unwrap();
    let ids: HashSet<_> = std::thread::scope(|scope| {
        let workers = (0..4)
            .map(|_| {
                scope.spawn(|| {
                    let ids: Vec<_> = (0..64).map(|_| DictionaryId::new().unwrap()).collect();
                    assert!(ids.windows(2).all(|pair| pair[0] < pair[1]));
                    ids
                })
            })
            .collect::<Vec<_>>();
        workers
            .into_iter()
            .flat_map(|worker| worker.join().unwrap())
            .collect()
    });
    let last = DictionaryId::new().unwrap();
    assert_eq!(ids.len(), 256);
    assert!(first.get().get() > 0);
    assert!(ids.iter().all(|id| first < *id && *id < last));
}
