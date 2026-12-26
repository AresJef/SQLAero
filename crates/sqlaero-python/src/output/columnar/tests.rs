//! Exercise actual consumers against protocol-owned inputs.
#![deny(unsafe_code)]
use super::*;
use crate::{
    metadata::Snapshot,
    providers::{self, ColumnarProvider as Provider},
};
use pyo3::{
    exceptions::PyUnicodeDecodeError,
    types::{PyDict, PyString},
};
use sqlaero_core::{
    charset::output::OutputCodec,
    memory::Pool,
    protocol::CapabilityFlags,
    result::{
        decode::Options,
        text::{Receiver, Response, RowBatch},
        value::RowEncoding,
    },
};
use std::{ops::Range, sync::Mutex};

const LIMIT: usize = 8 << 20;
type Spec = (u8, u16, u32, u16, u8);
fn spec(code: u8) -> Spec {
    (code, 45, 8, 0, 0)
}
fn scope() -> Arc<Scope> {
    Scope::new(Pool::new(LIMIT), LIMIT).unwrap()
}
fn fixture(cols: &[Spec], rows: &[Vec<u8>], encoding: RowEncoding) -> RowBatch {
    let mut receiver = Receiver::with_encoding(
        CapabilityFlags::CLIENT_PROTOCOL_41 | CapabilityFlags::CLIENT_DEPRECATE_EOF,
        scope(),
        false,
        encoding,
    )
    .unwrap();
    receiver.push(&[cols.len() as u8]).unwrap();
    for (i, &(ty, collation, length, flags, decimals)) in cols.iter().enumerate() {
        let mut field = b"\x03def\0\0\0".to_vec();
        let name = if i == 0 {
            String::new()
        } else {
            format!("c{i}")
        };
        field.push(name.len() as u8);
        field.extend_from_slice(name.as_bytes());
        field.extend_from_slice(&[0, 12]);
        field.extend_from_slice(&collation.to_le_bytes());
        field.extend_from_slice(&length.to_le_bytes());
        field.push(ty);
        field.extend_from_slice(&flags.to_le_bytes());
        field.extend_from_slice(&[decimals, 0, 0]);
        receiver.push(&field).unwrap();
    }
    for row in rows {
        receiver.push(row).unwrap();
    }
    let Some(Response::Rows(result)) = receiver.push(b"\xfe\0\0\x02\0\0\0").unwrap() else {
        panic!("missing fixture result")
    };
    result.rows
}
fn text(values: &[Option<&[u8]>]) -> Vec<u8> {
    let mut row = vec![];
    for v in values {
        if let Some(raw) = v {
            assert!(raw.len() < 251);
            row.push(raw.len() as u8);
            row.extend_from_slice(raw);
        } else {
            row.push(251);
        }
    }
    row
}
fn one(col: Spec, raw: &[u8], n: usize) -> RowBatch {
    fixture(&[col], &vec![text(&[Some(raw)]); n], RowEncoding::Text)
}
fn options() -> Options {
    Options {
        decode_geometry: true,
        decode_vector: true,
        decode_bit: true,
        decode_set: true,
        decode_text_strict: false,
        decode_date_strict: false,
        ..Options::default()
    }
}
fn plan(
    py: Python<'_>,
    batch: &RowBatch,
    target: Provider,
    opts: Options,
) -> PyResult<ColumnarPlan> {
    let snapshot = Snapshot::new(py, Some(batch.columns.clone()), OutputCodec::utf8(), false)?;
    ColumnarPlan::freeze(py, &snapshot, &batch.columns, opts, target)
}
fn slice(batch: &RowBatch, range: Range<usize>) -> RowSlice<'_> {
    RowSlice {
        batch,
        first_row: range.start,
        range,
    }
}
fn code(py: Python<'_>, e: &PyErr) -> u32 {
    e.value(py).getattr("code").unwrap().extract().unwrap()
}
fn all(wide: bool, clock: bool) -> RowBatch {
    let mut cols = vec![
        spec(1),
        spec(2),
        spec(9),
        spec(3),
        (8, 63, 20, 32, 0),
        spec(13),
        spec(4),
        spec(5),
        (246, 63, 12, 0, 2),
        spec(10),
        spec(7),
        spec(12),
        spec(11),
        spec(16),
        spec(248),
        spec(247),
        (245, 63, 80, 0, 0),
        spec(255),
        spec(242),
        spec(6),
        (252, 63, 50, 0, 0),
        spec(253),
    ];
    let mut geo = 4326u32.to_le_bytes().to_vec();
    geo.extend_from_slice(&[1, 1, 0, 0, 0]);
    geo.extend_from_slice(&[0; 16]);
    let vector = [1.25f32.to_le_bytes(), (-2.0f32).to_le_bytes()].concat();
    let mut values: Vec<Option<&[u8]>> = vec![
        Some(b"-128"),
        Some(b"-32000"),
        Some(b"8388607"),
        Some(b"-123"),
        Some(b"18446744073709551615"),
        Some(b"2024"),
        Some(b"-0.0"),
        Some(b"1.5"),
        Some(b"-12.34"),
        Some(b"1970-01-02"),
        Some(b"1969-12-31 23:59:59.999999"),
        Some(b"2024-02-29 00:00:00"),
        Some(if clock { b"01:02:03" } else { b"-25:00:00" }),
        Some(b"\x81"),
        Some(b"b,a"),
        Some(b"x"),
        Some(b"{}"),
        Some(&geo),
        Some(&vector),
        None,
        Some(b"\xff"),
        Some("汉".as_bytes()),
    ];
    if wide {
        cols.push((246, 63, 67, 0, 0));
        values.push(Some(
            b"123456789012345678901234567890123456789012345678901234567890123456",
        ));
    }
    let row = text(&values);
    fixture(
        &cols,
        &[row.clone(), row, vec![251; cols.len()]],
        RowEncoding::Text,
    )
}
fn check_frame(py: Python<'_>, object: &Bound<'_, PyAny>, script: &std::ffi::CStr) -> PyResult<()> {
    let globals = PyDict::new(py);
    globals.set_item("t", object)?;
    py.run(script, Some(&globals), None)
}
#[test]
fn arrow_all_types_no_pandas_and_multiple_batches() -> PyResult<()> {
    Python::initialize();
    if Python::attach(crate::providers::skip_missing_pyarrow_na)? {
        return Ok(());
    }
    crate::in_fresh_process(["arrow"], |_| check_arrow_batches())
}

fn check_arrow_batches() -> PyResult<()> {
    Python::attach(|py| {
        let modules = py.import("sys")?.getattr("modules")?;
        assert!(!modules.contains("pandas")?);
        let api = crate::errors::output_capability(py, providers::load_pyarrow_output(py))?;
        for clock in [false, true] {
            let batch = all(true, clock);
            let plan = plan(
                py,
                &batch,
                Provider::Arrow,
                Options {
                    use_timedelta: !clock,
                    ..options()
                },
            )?;
            assert!(plan.schema.fields().iter().all(|f| f.is_nullable()));
            for count in [0, 1, 3] {
                let built = builder::build_limited(
                    py,
                    &plan,
                    &[slice(&batch, 0..count)],
                    &scope(),
                    None,
                    24,
                )?;
                assert_eq!(built.batches.len(), count.min(2));
                let output = bridge::export(py, &plan, built, ColumnarTarget::Arrow(&api), None)?;
                assert_eq!(output.row_count, count);
                let table = output.into_committed(py);
                assert!(!modules.contains("pandas")?);
                check_frame(py,&table,cr#"
import pyarrow as pa
assert t.column_names[0] == ""
assert list(t.schema.types[:12]) == [pa.int8(),pa.int16(),pa.int32(),pa.int32(),pa.uint64(),pa.uint16(),pa.float32(),pa.float64(),pa.decimal128(10,2),pa.date32(),pa.timestamp('us'),pa.timestamp('us')]
assert t.schema.types[12] in [pa.duration('us'),pa.time64('us')]
assert t.schema.types[13:] == [pa.uint64(),pa.list_(pa.field('item',pa.string(),False)),pa.string(),pa.string(),pa.struct([pa.field('srid',pa.uint32(),False),pa.field('wkb',pa.binary(),False)]),pa.list_(pa.field('item',pa.float32(),False)),pa.null(),pa.binary(),pa.string(),pa.decimal256(66,0)]
if len(t):
    import math
    assert t[4][0].as_py() == 2**64 - 1
    assert math.copysign(1,t[6][0].as_py()) == -1
    assert str(t[8][0].as_py()) == '-12.34'
    assert str(t[9][0].as_py()) == '1970-01-02'
    assert str(t[10][0].as_py()) == '1969-12-31 23:59:59.999999'
    assert str(t[12][0].as_py()) in ['-2 days, 23:00:00','01:02:03']
    assert [t[i][0].as_py() for i in range(13,17)] == [129,['b','a'],'x','{}']
    assert t[17][0].as_py() == {'srid':4326,'wkb':bytes([1,1])+bytes(19)}
    assert t[18][0].as_py() == [1.25,-2]
    assert t[20][0].as_py() == bytes([255]) and t[21][0].as_py() == '汉'
    assert str(t[22][0].as_py()) == '123456789012345678901234567890123456789012345678901234567890123456'
if len(t)==3:
    assert t[0].num_chunks == 2
    assert all(c[2].as_py() is None for c in t.columns)
"#)?;
            }
        }
        assert!(!modules.contains("pandas")?);
        Ok(())
    })
}
#[test]
fn polars_without_pyarrow_and_recursive_set_budget() -> PyResult<()> {
    Python::initialize();
    Python::attach(|py| {
        let modules = py.import("sys")?.getattr("modules")?;
        let old = modules.get_item("pyarrow").ok();
        modules.set_item("pyarrow", py.None())?;
        let result = (|| -> PyResult<()> {
            let api = crate::errors::output_capability(py, providers::load_polars_output(py))?;
            for clock in [false, true] {
                let batch = all(false, clock);
                let plan = plan(
                    py,
                    &batch,
                    Provider::Polars,
                    Options {
                        use_timedelta: !clock,
                        ..options()
                    },
                )?;
                for count in [0, 3] {
                    let built = builder::build_limited(
                        py,
                        &plan,
                        &[slice(&batch, 0..count)],
                        &scope(),
                        None,
                        24,
                    )?;
                    assert_eq!(built.batches.len(), count.min(2));
                    let frame =
                        bridge::export(py, &plan, built, ColumnarTarget::Polars(&api), None)?
                            .into_committed(py);
                    check_frame(
                        py,
                        &frame,
                        cr#"
import polars as pl
assert t.dtypes[8] == pl.Decimal(10,2)
assert t.dtypes[14] == pl.List(pl.String)
assert t.dtypes[17] == pl.Struct({'srid':pl.UInt32,'wkb':pl.Binary})
assert t.dtypes[18] == pl.List(pl.Float32)
if len(t):
    assert t.row(0)[14]==['b','a'] and t.row(0)[17]['srid']==4326
    assert t.row(0)[18]==[1.25,-2] and t.row(2)[18] is None
"#,
                    )?;
                }
            }
            let raw = ["x"; 64].join(",");
            let batch = one(spec(248), raw.as_bytes(), 100);
            let plan = plan(py, &batch, Provider::Polars, options())?;
            let dtype = plan.schema.field(0).data_type();
            assert_eq!(estimate_polars_bridge_bytes(dtype, 100, 6400), Some(103208));
            assert_eq!(estimate_polars_bridge_bytes(dtype, usize::MAX, 1), None);
            let pool = Pool::new(80_000);
            let scope = Scope::new(pool.clone(), LIMIT).unwrap();
            let run = |range| {
                build_and_export(
                    py,
                    &plan,
                    &[slice(&batch, range)],
                    ColumnarTarget::Polars(&api),
                    &scope,
                    None,
                )
            };
            let error = run(0..100).err().unwrap();
            assert_eq!(code(py, &error), Code::ResourceLimit as u32);
            for range in [0..50, 50..100] {
                let frame = run(range)?.into_committed(py);
                check_frame(py, &frame, c"assert len(t)==50 and len(t.row(49)[0])==64")?;
            }
            assert!(modules.get_item("pyarrow")?.is_none());
            Ok(())
        })();
        if let Some(old) = old {
            modules.set_item("pyarrow", old)?;
        } else {
            modules.del_item("pyarrow")?;
        }
        result
    })
}
#[test]
fn pandas_arrow_backed_and_range_index() -> PyResult<()> {
    Python::initialize();
    Python::attach(|py| {
        if crate::providers::skip_missing_pyarrow_na(py)? {
            return Ok(());
        }
        let api = crate::errors::output_capability(py, providers::load_pandas_output(py))?;
        let batch = all(true, false);
        let plan = plan(py, &batch, Provider::Pandas, options())?;
        for count in [0, 3] {
            let frame = build_and_export(
                py,
                &plan,
                &[slice(&batch, 0..count)],
                ColumnarTarget::Pandas(&api),
                &scope(),
                None,
            )?
            .into_committed(py);
            check_frame(
                py,
                &frame,
                cr#"
import pandas as pd, pyarrow as pa
assert isinstance(t.index,pd.RangeIndex) and (t.index.start,t.index.stop,t.index.step)==(0,len(t),1)
assert all(isinstance(d,pd.ArrowDtype) for d in t.dtypes)
assert t.dtypes.iloc[-1].pyarrow_dtype==pa.decimal256(66,0)
assert t.dtypes.iloc[18].pyarrow_dtype.value_type==pa.float32()
assert t.columns[0]==''
if len(t):
    assert t.iloc[0,4]==2**64-1
"#,
            )?;
        }
        Ok(())
    })
}

#[test]
fn traceback_retains_real_arrow_buffers_until_gc() -> PyResult<()> {
    Python::initialize();
    Python::attach(|py| {
        if crate::providers::skip_missing_pyarrow_na(py)? {
            return Ok(());
        }
        let batch = one(spec(3), b"42", 128);
        let plan = plan(py, &batch, Provider::Pandas, options())?;
        let globals = PyDict::new(py);
        py.run(cr#"
import pyarrow as pa
class Reader:
    def __init__(self, export):
        self.reader = pa.RecordBatchReader.from_stream(export)
    def read_all(self):
        self.tbl = self.reader.read_all()
        return self
    def to_pandas(self, **kwargs):
        tbl = self.tbl
        assert kwargs == dict(types_mapper=Fail, ignore_metadata=True, split_blocks=True, zero_copy_only=True, use_threads=False)
        return tbl.to_pandas(**kwargs)
class Fail:
    def __new__(cls, dtype):
        raise ValueError("retained Arrow table")
"#,Some(&globals),None)?;
        let api = providers::PandasOutputApi {
            data_frame: py.get_type::<PyDict>().unbind(),
            from_stream: globals.get_item("Reader")?.unwrap().unbind(),
            arrow_dtype: globals.get_item("Fail")?.unwrap().cast_into()?.unbind(),
        };
        let pool = Pool::new(LIMIT);
        let s = Scope::new(pool.clone(), LIMIT).unwrap();
        let base = pool.used();
        let live = LiveCharges::new();
        let err = build_and_export_tracked(
            py,
            &plan,
            &[slice(&batch, 0..128)],
            ColumnarTarget::Pandas(&api),
            &s,
            None,
            Some(&live),
        )
        .err()
        .unwrap();
        assert!(
            err.is_instance_of::<pyo3::exceptions::PyValueError>(py),
            "{err}"
        );
        assert!(err.traceback(py).is_some());
        assert_eq!(s.used(), base + 512);
        assert_eq!(live.live_count(), 1);
        drop(s);
        assert_eq!(pool.used(), base + 512);
        drop(err);
        py.import("gc")?.call_method0("collect")?;
        assert_eq!(pool.used(), 0);
        assert_eq!(live.live_count(), 0);
        Ok(())
    })
}

#[test]
fn stream_single_use_partial_read_and_committed_cross_thread_drop() -> PyResult<()> {
    Python::initialize();
    Python::attach(|py| {
        let batch = one(spec(253), b"abc", 2);
        let plan = plan(py, &batch, Provider::Arrow, options())?;
        let pool = Pool::new(LIMIT);
        let input = [slice(&batch, 0..2)];
        let new_export = || -> PyResult<_> {
            let s = Scope::new(pool.clone(), LIMIT).unwrap();
            let built = builder::build_limited(py, &plan, &input, &s, None, 3)?;
            Ok(bridge::_ArrowStreamExport(Mutex::new(Some((
                plan.schema.clone(),
                built.batches,
            )))))
        };
        let export = new_export()?;
        assert!(pool.used() > 0);
        drop(export);
        assert_eq!(pool.used(), 0);
        let export = new_export()?;
        let capsule = export.__arrow_c_stream__(py, None)?;
        let err = export.__arrow_c_stream__(py, None).unwrap_err();
        assert_eq!(code(py, &err), Code::SessionState as u32);
        assert!(pool.used() > 0);
        drop(capsule);
        assert_eq!(pool.used(), 0);
        if providers::skip_missing_pyarrow(py)? {
            return Ok(());
        }
        let api = crate::errors::output_capability(py, providers::load_pyarrow_output(py))?;
        let reader = api
            .from_stream
            .bind(py)
            .call1((Bound::new(py, new_export()?)?,))?;
        let first = reader.call_method0("read_next_batch")?;
        let before = pool.used();
        drop(reader);
        assert!(pool.used() > 0 && pool.used() < before);
        let first = first.unbind();
        py.detach(move || {
            std::thread::spawn(move || Python::attach(|py| first.drop_ref(py)))
                .join()
                .unwrap()
        });
        assert_eq!(pool.used(), 0);
        let run = || {
            build_and_export(
                py,
                &plan,
                &input,
                ColumnarTarget::Arrow(&api),
                &Scope::new(pool.clone(), LIMIT).unwrap(),
                None,
            )
        };
        let pending = run()?;
        assert!(pool.used() > 0);
        drop(pending);
        assert_eq!(pool.used(), 0);
        let pending = run()?;
        assert!(pool.used() > 0);
        let table = pending.into_committed(py);
        assert_eq!(pool.used(), 0);
        check_frame(py, &table, c"assert t[0].to_pylist()==['abc','abc']")?;
        let table = table.unbind();
        py.detach(move || {
            std::thread::spawn(move || Python::attach(|py| table.drop_ref(py)))
                .join()
                .unwrap()
        });
        assert_eq!(pool.used(), 0);
        Ok(())
    })
}
#[test]
fn rejects_bad_names_and_unsupported_decimal_before_any_rows() -> PyResult<()> {
    Python::initialize();
    Python::attach(|py| {
        for (length, scale) in [(42, 0), (67, 0), (78, 0), (65, 31)] {
            let batch = one((246, 63, length, 0, scale), b"0", 0);
            for provider in [Provider::Arrow, Provider::Pandas, Provider::Polars] {
                if length <= 67 && scale == 0 && provider != Provider::Polars {
                    continue;
                }
                let e = plan(py, &batch, provider, options()).err().unwrap();
                assert_eq!(code(py, &e), 65556);
                assert_eq!(
                    e.value(py).get_type().name()?.to_str()?,
                    "NotSupportedError"
                );
                let float = plan(
                    py,
                    &batch,
                    provider,
                    Options {
                        use_decimal: false,
                        ..options()
                    },
                )?;
                assert_eq!(
                    float.schema.field(0).data_type(),
                    &arrow_schema::DataType::Float64
                );
            }
        }
        let batch = one(spec(3), b"1", 0);
        for name in [
            PyString::new(py, "a\0b"),
            py.eval(c"chr(0xd800)", None, None)?.cast_into()?,
        ] {
            let e =
                ColumnarPlan::with_names(py, &[name], &batch.columns, options(), Provider::Arrow)
                    .err()
                    .unwrap();
            assert_eq!(code(py, &e), Code::DecodeContent as u32);
            assert!(e.to_string().contains("column 0"));
        }
        Ok(())
    })
}
#[test]
fn strict_cell_failures_preserve_location_and_quota() -> PyResult<()> {
    Python::initialize();
    Python::attach(|py| {
        let cases: &[(Spec, &[u8])] = &[
            (spec(10), b"0000-00-00"),
            (spec(12), b"2025-02-29 12:00:00"),
            (spec(9), b"8388608"),
            (spec(13), b"1900"),
            (spec(4), b"NaN"),
            (spec(6), b"x"),
            (spec(255), b"abc"),
            (spec(242), b"xyz"),
            (spec(242), &f32::INFINITY.to_le_bytes()),
            ((16, 63, 1, 0, 0), b"\x02"),
            ((246, 63, 5, 0, 2), b"1.003"),
            (spec(11), b"24:00:00"),
            (spec(253), b"\xff"),
            (spec(248), b"x,\xff"),
            (spec(247), b"\xff"),
            ((245, 63, 10, 0, 0), b"\xff"),
        ];
        let s = scope();
        let base = s.used();
        for &(col, raw) in cases {
            let batch = one(col, raw, 1);
            let plan = plan(
                py,
                &batch,
                Provider::Arrow,
                Options {
                    use_timedelta: false,
                    ..options()
                },
            )?;
            let e = builder::build(
                py,
                &plan,
                &[RowSlice {
                    batch: &batch,
                    range: 0..1,
                    first_row: 42,
                }],
                &s,
                None,
            )
            .err()
            .unwrap();
            if matches!(col.0, 253 | 248 | 247 | 245) {
                assert!(e.is_instance_of::<PyUnicodeDecodeError>(py));
            } else {
                assert_eq!(code(py, &e), Code::DecodeContent as u32);
            }
            assert!(
                e.value(py)
                    .getattr("__notes__")?
                    .get_item(0)?
                    .extract::<String>()?
                    .contains("row 42, column 0")
            );
            assert_eq!(s.used(), base);
        }
        let batch = one(spec(253), b"1234", 1);
        let p = plan(py, &batch, Provider::Arrow, options())?;
        let e = builder::build_limited(py, &p, &[slice(&batch, 0..1)], &s, None, 3)
            .err()
            .unwrap();
        assert_eq!(code(py, &e), Code::DecodeContent as u32);
        let batch = one((253, 65535, 5, 0, 0), b"", 0);
        let e = plan(py, &batch, Provider::Arrow, options()).err().unwrap();
        assert_eq!(code(py, &e), Code::UnsupportedCharset as u32);
        Ok(())
    })
}
#[test]
fn columnar_slice_crosses_pages_and_reports_absolute_errors() -> PyResult<()> {
    Python::initialize();
    Python::attach(|py| {
        let mut packets = vec![text(&[Some(b"1")]); 8192];
        packets.push(text(&[Some(b"bad")]));
        let batch = fixture(&[spec(3)], &packets, RowEncoding::Text);
        let plan = plan(py, &batch, Provider::Arrow, options())?;
        let slice = RowSlice {
            batch: &batch,
            range: 8191..8193,
            first_row: 20000,
        };
        let error = builder::build(py, &plan, &[slice], &scope(), None)
            .err()
            .unwrap();
        assert_eq!(code(py, &error), Code::DecodeContent as u32);
        assert!(
            error
                .value(py)
                .getattr("__notes__")?
                .get_item(0)?
                .extract::<String>()?
                .contains("row 20001, column 0")
        );
        Ok(())
    })
}

#[test]
fn columnar_split_retains_the_first_uncommitted_row_across_slices() -> PyResult<()> {
    Python::initialize();
    Python::attach(|py| {
        let mut packets = vec![text(&[Some(b"a"), Some(b"bc")]); 4096];
        packets.push(text(&[Some(b"b"), Some(b"de")]));
        packets.push(text(&[Some(b"c"), None]));
        let batch = fixture(&[spec(253), spec(253)], &packets, RowEncoding::Text);
        let other = fixture(
            &[spec(253), spec(253)],
            &[text(&[Some(b"d"), Some(b"f")])],
            RowEncoding::Text,
        );
        let p = plan(py, &batch, Provider::Arrow, options())?;
        let slices = [
            slice(&batch, 0..0),
            RowSlice {
                batch: &batch,
                range: 4095..4098,
                first_row: 50_000,
            },
            slice(&other, 0..0),
            RowSlice {
                batch: &other,
                range: 0..1,
                first_row: 90_000,
            },
        ];
        let s = scope();
        let before = s.used();
        let built = builder::build_limited(py, &p, &slices, &s, None, 3)?;
        assert_eq!(built.row_count, 4);
        assert_eq!(built.batches.len(), 2);
        assert_eq!(built.batches[0].num_rows(), 1);
        let last = &built.batches[1];
        assert_eq!(last.num_rows(), 3);
        for (i, expected) in [
            vec![Some("b"), Some("c"), Some("d")],
            vec![Some("de"), None, Some("f")],
        ]
        .into_iter()
        .enumerate()
        {
            let col = last
                .column(i)
                .as_any()
                .downcast_ref::<arrow_array::StringArray>()
                .unwrap();
            assert_eq!(col.iter().collect::<Vec<_>>(), expected);
        }
        drop(built);
        assert_eq!(s.used(), before);
        let err = builder::build_limited(py, &p, &slices, &s, None, 1)
            .err()
            .unwrap();
        assert_eq!(code(py, &err), Code::DecodeContent as u32);
        assert!(
            err.value(py)
                .getattr("__notes__")?
                .get_item(0)?
                .extract::<String>()?
                .contains("row 50000, column 1")
        );
        assert_eq!(s.used(), before);
        Ok(())
    })
}

#[test]
fn mixed_wire_ranges_and_empty_set() -> PyResult<()> {
    Python::initialize();
    Python::attach(|py| {
        if crate::providers::skip_missing_pyarrow_na(py)? {
            return Ok(());
        }
        let cols = [spec(9), spec(4), spec(10), spec(248)];
        let first = fixture(
            &cols,
            &[text(&[
                Some(b"1"),
                Some(b"1.5"),
                Some(b"1970-01-01"),
                Some(b""),
            ])],
            RowEncoding::Text,
        );
        let mut row = vec![0, 0];
        row.extend_from_slice(&(-8388608i32).to_le_bytes());
        row.extend_from_slice(&(-2.5f32).to_le_bytes());
        row.extend_from_slice(&[4, 0xb2, 7, 1, 2, 3, b'a', b',', b'b']);
        let second = fixture(&cols, &[row], RowEncoding::Binary);
        let plan = plan(py, &first, Provider::Arrow, options())?;
        let api = crate::errors::output_capability(py, providers::load_pyarrow_output(py))?;
        let t = build_and_export(
            py,
            &plan,
            &[
                slice(&first, 0..1),
                RowSlice {
                    batch: &second,
                    range: 0..1,
                    first_row: 1,
                },
            ],
            ColumnarTarget::Arrow(&api),
            &scope(),
            None,
        )?
        .into_committed(py);
        check_frame(
            py,
            &t,
            cr#"
assert t[0].to_pylist()==[1,-8388608]
assert t[1].to_pylist()==[1.5,-2.5]
assert str(t[2][1].as_py())=='1970-01-02'
assert t[3].to_pylist()==[[],['a','b']]
"#,
        )
    })
}

#[test]
fn long_field_checkpoint_preserves_interrupt_and_drops_partial_buffers() -> PyResult<()> {
    use std::cell::Cell;
    struct StopAt {
        calls: Cell<usize>,
        stop: usize,
        err: PyErr,
    }
    impl Checkpoint for StopAt {
        fn checkpoint(&self, py: Python<'_>) -> PyResult<()> {
            self.calls.set(self.calls.get() + 1);
            if self.calls.get() == self.stop {
                Err(self.err.clone_ref(py))
            } else {
                Ok(())
            }
        }
    }
    Python::initialize();
    Python::attach(|py| {
        let mut packet = vec![253, 0, 0, 2];
        packet.resize(4 + 131072, b'x');
        let batch = fixture(&[spec(253)], &[packet], RowEncoding::Text);
        let p = plan(py, &batch, Provider::Arrow, options())?;
        let s = scope();
        let before = s.used();
        // The first checkpoint is at entry. The next four are in the pre-scan.
        for stop in [2, 7] {
            let check = StopAt {
                calls: Cell::new(0),
                stop,
                err: pyo3::exceptions::PyKeyboardInterrupt::new_err("stop"),
            };
            let e = builder::build(py, &p, &[slice(&batch, 0..1)], &s, Some(&check))
                .err()
                .unwrap();
            assert!(e.value(py).is(check.err.value(py)));
            assert_eq!(check.calls.get(), stop);
            assert_eq!(s.used(), before);
        }
        Ok(())
    })
}

#[test]
fn raw_modes_flags_transcoding_and_nested_geometry_errors() -> PyResult<()> {
    Python::initialize();
    Python::attach(|py| {
        let cols = [
            spec(255),
            spec(242),
            spec(16),
            (254, 45, 20, 2048, 0),
            (254, 45, 20, 256, 0),
            (253, 8, 20, 0, 0),
            spec(200),
        ];
        let row = text(&[
            Some(b"raw"),
            Some(b"bad"),
            Some(b"\x80"),
            Some(b"x,y"),
            Some(b"red"),
            Some(b"caf\xe9"),
            Some(b"\xff"),
        ]);
        let batch = fixture(&cols, &[row], RowEncoding::Text);
        let mut geo = vec![0; 4];
        for _ in 0..65 {
            geo.extend_from_slice(&[1, 7, 0, 0, 0, 1, 0, 0, 0]);
        }
        geo.extend_from_slice(&[1, 7, 0, 0, 0, 0, 0, 0, 0]);
        let mut row = vec![252];
        row.extend_from_slice(&(geo.len() as u16).to_le_bytes());
        row.extend_from_slice(&geo);
        let nested = fixture(&[spec(255)], &[row], RowEncoding::Text);
        let p = plan(py, &nested, Provider::Arrow, options())?;
        let e = builder::build(py, &p, &[slice(&nested, 0..1)], &scope(), None)
            .err()
            .unwrap();
        assert_eq!(code(py, &e), Code::ContainerNesting as u32);
        if providers::skip_missing_pyarrow(py)? {
            return Ok(());
        }
        let api = crate::errors::output_capability(py, providers::load_pyarrow_output(py))?;
        for decode_set in [false, true] {
            let p = plan(
                py,
                &batch,
                Provider::Arrow,
                Options {
                    decode_set,
                    ..Options::default()
                },
            )?;
            let t = build_and_export(
                py,
                &p,
                &[slice(&batch, 0..1)],
                ColumnarTarget::Arrow(&api),
                &scope(),
                None,
            )?
            .into_committed(py);
            check_frame(
                py,
                &t,
                cr#"
assert [c[0].as_py() for c in t.columns[:3]] == [b'raw', b'bad', bytes([128])]
assert [c[0].as_py() for c in t.columns[4:]] == ['red','café',bytes([255])]
"#,
            )?;
            if decode_set {
                check_frame(py, &t, c"assert t[3][0].as_py()==['x','y']")?;
            } else {
                check_frame(py, &t, c"assert t[3][0].as_py()=='x,y'")?;
            }
        }
        Ok(())
    })
}

/// Arm only around the production operation. Always remove CPython's process-wide
/// hook before inspecting the result, including when a conversion unwinds.
#[test]
fn r1_strict_oom() -> PyResult<()> {
    use pyo3::exceptions::PyMemoryError;
    use std::{
        cell::Cell,
        panic::{AssertUnwindSafe, catch_unwind},
    };

    struct FailAt<'py> {
        hook: Bound<'py, PyAny>,
        calls: Cell<usize>,
        checkpoint: usize,
        offset: usize,
    }
    impl Checkpoint for FailAt<'_> {
        fn checkpoint(&self, _py: Python<'_>) -> PyResult<()> {
            self.calls.set(self.calls.get() + 1);
            if self.calls.get() == self.checkpoint {
                self.hook.call1((self.offset, self.offset + 1))?;
            }
            Ok(())
        }
    }
    fn check_oom<T>(
        off: &Bound<'_, PyAny>,
        operation: impl FnOnce() -> PyResult<T>,
    ) -> PyResult<()> {
        let result = catch_unwind(AssertUnwindSafe(operation));
        off.call0()?;
        let error = result
            .expect("Rust panic during Python allocation")
            .err()
            .expect("allocation failure was not propagated");
        assert!(error.is_instance_of::<PyMemoryError>(off.py()), "{error}");
        Ok(())
    }

    Python::initialize();
    Python::attach(|py| {
        let capi = py.import("_testcapi")?;
        let hook = capi.getattr("set_nomemory")?;
        let off = capi.getattr("remove_mem_hooks")?;
        let arrow = if providers::skip_missing_pyarrow(py)? {
            None
        } else {
            Some((
                crate::errors::output_capability(py, providers::load_pyarrow_output(py))?,
                crate::errors::output_capability(py, providers::load_pandas_output(py))?,
            ))
        };
        let polars = crate::errors::output_capability(py, providers::load_polars_output(py))?;
        let pool = Pool::new(LIMIT);
        let s = Scope::new(pool.clone(), LIMIT).unwrap();
        let base = s.used();
        let balanced = || {
            assert_eq!(s.used(), base);
            assert_eq!(pool.used(), base);
        };

        // A one-byte bytes object and small integers can be cached. The long
        // packet forces both UnicodeDecodeError indices outside that cache.
        let mut packet = vec![252, 1, 4];
        packet.resize(3 + 1024, b'a');
        packet.push(0xff);
        for (bad, start, allocations) in [
            (one(spec(253), b"\xff", 1), 0, 2),
            (fixture(&[spec(253)], &[packet], RowEncoding::Text), 1024, 5),
        ] {
            let p = plan(py, &bad, Provider::Arrow, options())?;
            let run = || builder::build(py, &p, &[slice(&bad, 0..1)], &s, None);
            let retry = || -> PyResult<()> {
                let e = run().err().unwrap();
                assert!(e.is_instance_of::<PyUnicodeDecodeError>(py));
                assert_eq!(e.value(py).getattr("start")?.extract::<usize>()?, start);
                assert_eq!(e.value(py).getattr("end")?.extract::<usize>()?, start + 1);
                assert!(
                    e.value(py)
                        .getattr("__notes__")?
                        .get_item(0)?
                        .extract::<String>()?
                        .contains("row 0, column 0")
                );
                Ok(())
            };
            retry()?;
            for offset in 0..allocations {
                hook.call1((offset, offset + 1))?;
                check_oom(&off, run)?;
                balanced();
                retry()?;
            }
        }

        let batch = one(spec(3), b"123", 6);
        let input = [slice(&batch, 0..6)];
        let arrow_plan = plan(py, &batch, Provider::Arrow, options())?;
        let stream = || -> PyResult<_> {
            let built = builder::build(py, &arrow_plan, &input, &s, None)?;
            Ok(bridge::_ArrowStreamExport(Mutex::new(Some((
                arrow_plan.schema.clone(),
                built.batches,
            )))))
        };
        let export = stream()?;
        hook.call1((0, 1))?;
        check_oom(&off, || export.__arrow_c_stream__(py, None))?;
        balanced();
        if let Some((api, _)) = &arrow {
            let reader = api
                .from_stream
                .bind(py)
                .call1((Bound::new(py, stream()?)?,))?;
            let retained = s.used();
            assert_eq!(retained, base + 6 * size_of::<i32>());
            hook.call1((0, 1))?;
            check_oom(&off, || bridge::read_all(&reader))?;
            assert_eq!(pool.used(), retained);
            let table = bridge::read_all(&reader)?;
            check_frame(py, &table, c"assert t[0].to_pylist()==[123]*6")?;
            drop(table);
            drop(reader);
            balanced();
        }

        for provider in [Provider::Arrow, Provider::Pandas, Provider::Polars] {
            let p = plan(py, &batch, provider, options())?;
            if provider != Provider::Polars && arrow.is_none() {
                continue;
            }
            let target = || match provider {
                Provider::Arrow => ColumnarTarget::Arrow(&arrow.as_ref().unwrap().0),
                Provider::Pandas => ColumnarTarget::Pandas(&arrow.as_ref().unwrap().1),
                Provider::Polars => ColumnarTarget::Polars(&polars),
            };
            let retry = || -> PyResult<()> {
                let output = build_and_export(py, &p, &input, target(), &s, None)?;
                let frame = output.into_committed(py);
                balanced();
                check_frame(py, &frame, c"assert t.shape==(6,1)")
            };
            retry()?;
            // Checkpoint two is before kwargs for Pandas. With a warmed
            // dictionary, five key strings, its first insertion and the
            // method lookup occupy the first seven allocations. The next
            // checkpoint is immediately before shape for every provider.
            let shape = if provider == Provider::Pandas { 3 } else { 2 };
            for checkpoint in 2..=shape {
                let allocations = if checkpoint == shape { 1 } else { 7 };
                for offset in 0..allocations {
                    let cx = FailAt {
                        hook: hook.clone(),
                        calls: Cell::new(0),
                        checkpoint,
                        offset,
                    };
                    let built = builder::build(py, &p, &input, &s, None)?;
                    check_oom(&off, || bridge::export(py, &p, built, target(), Some(&cx)))?;
                    assert_eq!(cx.calls.get(), checkpoint);
                    balanced();
                    retry()?;
                }
            }
        }
        drop(s);
        assert_eq!(pool.used(), 0);
        Ok(())
    })
}

#[test]
fn polars_traceback_keeps_views() -> PyResult<()> {
    Python::initialize();
    Python::attach(|py| {
        let batch = one(spec(248), ["x"; 64].join(",").as_bytes(), 900);
        let plan = plan(py, &batch, Provider::Polars, options())?;
        let live = LiveCharges::new();
        let api = crate::errors::output_capability(py, providers::load_polars_output(py))?;
        let pool = Pool::new(LIMIT);
        let s = Scope::new(pool.clone(), LIMIT).unwrap();
        let base = s.used();
        let globals = PyDict::new(py);
        py.run(
            c"
import polars as pl, sys
target = pl.DataFrame.shape.fget.__code__
def interrupt(frame, event, arg):
    if event == 'call' and frame.f_code is target:
        raise KeyboardInterrupt
saved = []
previous = sys.gettrace()
",
            Some(&globals),
            None,
        )?;
        let mut limited = false;
        for index in 0..10 {
            py.run(c"sys.settrace(interrupt)", Some(&globals), None)?;
            let result = build_and_export_tracked(
                py,
                &plan,
                &[slice(&batch, 0..900)],
                ColumnarTarget::Polars(&api),
                &s,
                None,
                Some(&live),
            );
            py.run(c"sys.settrace(previous)", Some(&globals), None)?;
            let err = result.err().unwrap();
            if !err.is_instance_of::<pyo3::exceptions::PyKeyboardInterrupt>(py) {
                assert_eq!(code(py, &err), Code::ResourceLimit as u32);
                assert!(index > 1);
                limited = true;
                break;
            }
            globals.set_item("error", err.value(py))?;
            py.run(
                c"
saved.append(error.__traceback__)
del error
def check(tb):
    while tb.tb_frame.f_code is not target:
        tb = tb.tb_next
    assert tb.tb_frame.f_locals['self'].shape == (900, 1)
check(saved[-1])
",
                Some(&globals),
                None,
            )?;
            assert_eq!(pool.used(), s.used());
            assert!(live.live_count() > 0);
            assert!(
                s.used() - base >= (index + 1) * (900 * 64 * 16 + 901 * 8),
                "retained {}",
                s.used() - base
            );
        }
        assert!(limited);
        py.run(c"del saved; import gc; gc.collect()", Some(&globals), None)?;
        assert_eq!(s.used(), base);
        assert_eq!(pool.used(), base);
        assert_eq!(live.live_count(), 0);
        Ok(())
    })
}

#[test]
fn polars_committed_frames_release_views() -> PyResult<()> {
    Python::initialize();
    Python::attach(|py| {
        let batch = one(spec(248), b"a,b", 3);
        let plan = plan(py, &batch, Provider::Polars, options())?;
        let live = LiveCharges::new();
        let api = crate::errors::output_capability(py, providers::load_polars_output(py))?;
        let s = scope();
        let base = s.used();
        let weakref = py.import("weakref")?;
        let registry = weakref.getattr("finalize")?.getattr("_registry")?;
        let mut frames = Vec::new();
        let before = registry.len()?;
        for _ in 0..1000 {
            let output = build_and_export_tracked(
                py,
                &plan,
                &[slice(&batch, 0..3)],
                ColumnarTarget::Polars(&api),
                &s,
                None,
                Some(&live),
            )?;
            assert!(s.used() - base >= 6 * 16 + 4 * 8);
            assert!(live.live_count() > 0);
            let frame = output.into_committed(py);
            assert_eq!(live.live_count(), 0);
            assert_eq!(s.used(), base);
            assert_eq!(
                weakref
                    .call_method1("getweakrefcount", (&frame,))?
                    .extract::<usize>()?,
                0
            );
            frames.push(frame);
        }
        assert!(registry.len()? <= before);
        Ok(())
    })
}

#[test]
fn live_charges_release_once() {
    let s = scope();
    let base = s.used();
    let live = LiveCharges::new();
    let token = || accounting::ChargeToken::new(s.charge(1024).unwrap(), Some(&live));
    let committed = token();
    let abandoned = token();
    assert_eq!(live.live_count(), 2);
    std::thread::scope(|threads| {
        for _ in 0..8 {
            let owner = committed.clone();
            threads.spawn(move || {
                owner.release_on_handover();
                owner.release_on_handover();
            });
        }
    });
    assert_eq!(live.live_count(), 1);
    assert_eq!(s.used(), base + 1024);
    std::thread::spawn(move || drop((committed, abandoned)))
        .join()
        .unwrap();
    assert_eq!(live.live_count(), 0);
    assert_eq!(s.used(), base);
}

#[test]
fn polars_weakref_oom() -> PyResult<()> {
    crate::in_fresh_process(["polars_weakref"], |_| check_polars_weakref())
}

fn check_polars_weakref() -> PyResult<()> {
    Python::initialize();
    Python::attach(|py| {
        let pool = Pool::new(LIMIT);
        let s = Scope::new(pool.clone(), LIMIT).unwrap();
        let base = s.used();
        let live = LiveCharges::new();
        let api = crate::errors::output_capability(py, providers::load_polars_output(py))?;
        let probe = providers::AllocationProbe::new(py)?;
        // First fail cold type initialization. Each successful retry warms
        // the class, leaving the callback and weakref allocations to probe.
        for offset in [0, 0, 1] {
            let frame = api.data_frame.bind(py).call0()?;
            let tokens = vec![accounting::ChargeToken::new(
                s.charge(128).unwrap(),
                Some(&live),
            )];
            let (result, ignored) = probe.run(offset, || bridge::watch_polars(&frame, tokens))?;
            let err = result.err().unwrap();
            assert!(
                !ignored && err.is_instance_of::<pyo3::exceptions::PyMemoryError>(py),
                "{err}"
            );
            assert_eq!(s.used(), base);
            assert_eq!(pool.used(), base);
            assert_eq!(live.live_count(), 0);
            let tokens = vec![accounting::ChargeToken::new(
                s.charge(128).unwrap(),
                Some(&live),
            )];
            let watch = bridge::watch_polars(&frame, tokens)?;
            drop(watch);
            assert_eq!(live.live_count(), 1);
            let frame = frame.unbind();
            py.detach(move || {
                std::thread::spawn(move || Python::attach(|_| drop(frame)))
                    .join()
                    .unwrap();
            });
            assert_eq!(live.live_count(), 0);
            assert_eq!(pool.used(), base);
        }
        Ok(())
    })
}
