//! Native Planner requests are checked independently of the display formatter.

use super::*;
use crate::control::{Checkpoint, WORK_BYTES};
use crate::input::ScalarTypes;
use crate::target::mysql::{cell::CellWriter, sink::ParameterSink};
use pyo3::types::{PyBytes, PyDict, PyList, PyModule, PyTuple};
use sqlaero_core::bind::template::Template;
use sqlaero_core::charset::{codec::Codec, resolve};
use sqlaero_core::transport::deadline::IoBudget;
use sqlaero_core::transport::deadline::TimeoutKind;
use std::cell::Cell;
use std::sync::Arc;

fn context(charset: &str, limit: usize) -> Context {
    Context {
        codec: Codec::new(resolve(Some(charset), None).unwrap().charset),
        no_backslash_escapes: false,
        vector_supported: false,
        ansi_quotes: false,
        utc_confirmed: true,
        limit,
    }
}
fn budget() -> IoBudget {
    IoBudget::new(TimeoutKind::Operation, None, None, None)
}
fn expression<'py>(py: Python<'py>, source: &std::ffi::CStr) -> Bound<'py, PyAny> {
    py.eval(source, None, None).unwrap()
}

#[test]
fn one_shared_template_and_fresh_native_types_for_every_row() {
    Python::initialize();
    Python::attach(|py| {
        let types = ScalarTypes::new(py).unwrap();
        let sql = PyString::from_bytes(py, b"SELECT %s").unwrap();
        let args = expression(
            py,
            c"[-1,2**64-1,chr(65)+chr(0)+chr(39)+chr(92)+chr(0x1f600),None]",
        );
        let context = context("utf8mb4", 4096);
        let mut planner = Planner::new(
            &sql,
            Some(&args),
            true,
            true,
            PlanMode::PreparedNative,
            &types,
            &budget(),
        )
        .unwrap();
        let mut requests = Vec::new();
        while let Some(request) = planner.next(py, &context, &budget()).unwrap() {
            requests.push(request);
        }
        assert_eq!(requests.len(), 4);
        let first = requests[0].prepared.as_ref().unwrap();
        assert_eq!(first.request.as_slice(), b"\x16SELECT ?");
        assert_eq!(first.parameters, 1);
        assert!(first.key.bound);
        for (index, request) in requests.iter().enumerate() {
            assert!(Arc::ptr_eq(
                &first.request,
                &request.prepared.as_ref().unwrap().request
            ));
            assert_eq!(request.source_rows, index..index + 1);
            assert_eq!(request.final_request, index == 3);
            assert_eq!(&request.bytes[..10], &[23, 0, 0, 0, 0, 0, 1, 0, 0, 0]);
        }
        assert_eq!(&requests[0].bytes[12..14], &[8, 0]);
        assert_eq!(&requests[0].bytes[14..], &(-1_i64).to_le_bytes());
        assert_eq!(&requests[1].bytes[12..14], &[8, 128]);
        assert_eq!(&requests[1].bytes[14..], &u64::MAX.to_le_bytes());
        assert_eq!(&requests[2].bytes[12..14], &[253, 0]);
        assert_eq!(requests[2].bytes[14], 8);
        assert_eq!(&requests[2].bytes[15..], "A\0'\\😀".as_bytes());
        assert_eq!(&requests[3].bytes[10..], &[1, 1, 6, 0]);
    });
}

#[test]
fn omitted_args_keep_raw_prepare_source_and_zero_parameter_execute() {
    Python::initialize();
    Python::attach(|py| {
        let types = ScalarTypes::new(py).unwrap();
        let sql = PyString::from_bytes(py, b"SELECT '%%', '%s', %(name)s /* ? %s */").unwrap();
        let context = context("utf8mb4", 4096);
        let mut planner = Planner::new(
            &sql,
            None,
            true,
            false,
            PlanMode::PreparedNative,
            &types,
            &budget(),
        )
        .unwrap();
        let request = planner.next(py, &context, &budget()).unwrap().unwrap();
        assert_eq!(request.bytes, [23, 0, 0, 0, 0, 0, 1, 0, 0, 0]);
        let template = request.prepared.unwrap();
        assert_eq!(
            template.request.as_slice(),
            b"\x16SELECT '%%', '%s', %(name)s /* ? %s */"
        );
        assert_eq!(template.parameters, 0);
        assert!(!template.key.bound);
        assert_eq!(request.source_rows, 0..0);
        assert!(request.final_request);
        let raw = PyString::from_bytes(py, b"SELECT ?").unwrap();
        assert!(
            Planner::new(
                &raw,
                None,
                false,
                true,
                PlanMode::PreparedNative,
                &types,
                &budget()
            )
            .unwrap()
            .next(py, &context, &budget())
            .is_err()
        );
    });
}

#[test]
fn empty_roles_and_explicit_none_remain_distinct() {
    Python::initialize();
    Python::attach(|py| {
        let types = ScalarTypes::new(py).unwrap();
        let context = context("utf8mb4", 4096);
        let sql = PyString::from_bytes(py, b"SELECT 1").unwrap();
        let empty = PyTuple::empty(py).into_any();
        let mut bound = Planner::new(
            &sql,
            Some(&empty),
            true,
            false,
            PlanMode::PreparedNative,
            &types,
            &budget(),
        )
        .unwrap();
        let bound = bound.next(py, &context, &budget()).unwrap().unwrap();
        assert_eq!(bound.source_rows, 0..0);
        let mut unbound = Planner::new(
            &sql,
            None,
            false,
            true,
            PlanMode::PreparedNative,
            &types,
            &budget(),
        )
        .unwrap();
        let unbound = unbound.next(py, &context, &budget()).unwrap().unwrap();
        let (a, b) = (bound.prepared.unwrap(), unbound.prepared.unwrap());
        assert_eq!(a.request, b.request);
        assert!(a.key != b.key);
        let sql = PyString::from_bytes(py, b"SELECT %s").unwrap();
        let none = py.None().into_bound(py);
        let mut planner = Planner::new(
            &sql,
            Some(&none),
            false,
            false,
            PlanMode::PreparedNative,
            &types,
            &budget(),
        )
        .unwrap();
        let request = planner.next(py, &context, &budget()).unwrap().unwrap();
        assert_eq!(request.source_rows, 0..1);
        assert_eq!(request.prepared.unwrap().parameters, 1);
        assert_eq!(&request.bytes[10..], &[1, 1, 6, 0]);
    });
}

#[test]
fn lexical_keys_change_without_treating_utc_or_packet_limit_as_server_prepare_context() {
    Python::initialize();
    Python::attach(|py| {
        let types = ScalarTypes::new(py).unwrap();
        let sql = PyString::from_bytes(py, b"SELECT %s").unwrap();
        let args = expression(py, c"[1,2,3]");
        let mut context = context("utf8mb4", 4096);
        let mut planner = Planner::new(
            &sql,
            Some(&args),
            true,
            true,
            PlanMode::PreparedNative,
            &types,
            &budget(),
        )
        .unwrap();
        let first = planner
            .next(py, &context, &budget())
            .unwrap()
            .unwrap()
            .prepared
            .unwrap();
        context.utc_confirmed = false;
        context.limit = 8192;
        let second = planner
            .next(py, &context, &budget())
            .unwrap()
            .unwrap()
            .prepared
            .unwrap();
        assert!(first.key == second.key);
        assert_eq!(first.request, second.request);
        context.no_backslash_escapes = true;
        let third = planner
            .next(
                py,
                &Context {
                    ansi_quotes: true,
                    ..context
                },
                &budget(),
            )
            .unwrap()
            .unwrap()
            .prepared
            .unwrap();
        assert!(first.key != third.key && third.key.ansi && third.key.no_backslash);
    });
}

#[test]
fn native_capacity_counts_execute_bytes_and_complete_prepare_request() {
    Python::initialize();
    Python::attach(|py| {
        let types = ScalarTypes::new(py).unwrap();
        let sql = PyString::from_bytes(py, b"SELECT %s").unwrap();
        let args = expression(py, c"b'x'*100");
        for (limit, success) in [(115, true), (114, false)] {
            let context = context("utf8mb4", limit);
            let result = Planner::new(
                &sql,
                Some(&args),
                false,
                true,
                PlanMode::PreparedNative,
                &types,
                &budget(),
            )
            .unwrap()
            .next(py, &context, &budget());
            if success {
                assert_eq!(result.unwrap().unwrap().bytes.len(), 115);
            } else {
                assert!(result.is_err());
            }
        }
        let raw = PyString::from_bytes(py, b"SELECT 1").unwrap();
        let context = context("utf8mb4", 9);
        assert!(
            Planner::new(
                &raw,
                None,
                false,
                true,
                PlanMode::PreparedNative,
                &types,
                &budget()
            )
            .unwrap()
            .next(py, &context, &budget())
            .is_err()
        );
        let sql = PyString::from_bytes(
            py,
            b"SELECT %s /* a complete template longer than the allowed prepare request */",
        )
        .unwrap();
        assert!(
            Planner::new(
                &sql,
                Some(&args),
                false,
                true,
                PlanMode::PreparedNative,
                &types,
                &budget()
            )
            .unwrap()
            .next(py, &context, &budget())
            .is_err()
        );
    });
}

#[test]
fn provider_tables_use_shared_rows_and_numbers_temporals_keep_sink_types() {
    Python::initialize();
    Python::attach(|py| {
        let types = ScalarTypes::new(py).unwrap();
        let context = context("utf8mb4", 4096);
        let sql = PyString::from_bytes(py, b"SELECT %s,%s").unwrap();
        let args = expression(
            py,
            c"__import__('numpy').array([[1,2],[3,4]],dtype='int64')",
        );
        let mut planner = Planner::new(
            &sql,
            Some(&args),
            false,
            true,
            PlanMode::PreparedNative,
            &types,
            &budget(),
        )
        .unwrap();
        let first = planner.next(py, &context, &budget()).unwrap().unwrap();
        let second = planner.next(py, &context, &budget()).unwrap().unwrap();
        assert_eq!(first.source_rows, 0..1);
        assert_eq!(second.source_rows, 1..2);
        assert!(Arc::ptr_eq(
            &first.prepared.unwrap().request,
            &second.prepared.unwrap().request
        ));
        let sql = PyString::from_bytes(py, b"SELECT %s,%s,%s,%s").unwrap();
        let args = expression(py, c"(10**30,__import__('decimal').Decimal('1.2300'),__import__('datetime').date(2024,2,29),__import__('numpy').datetime64('2024-01-01T00:00:00.123456789','ns'))");
        let mut planner = Planner::new(
            &sql,
            Some(&args),
            false,
            true,
            PlanMode::PreparedNative,
            &types,
            &budget(),
        )
        .unwrap();
        let request = planner.next(py, &context, &budget()).unwrap().unwrap();
        assert_eq!(&request.bytes[12..20], &[246, 0, 246, 0, 10, 0, 12, 0]);
        let datetime = &request.bytes[request.bytes.len() - 12..];
        assert_eq!(&datetime[..8], &[11, 0xe8, 0x07, 1, 1, 0, 0, 0]);
        assert_eq!(&datetime[8..], &123_456_u32.to_le_bytes());
    });
}

fn spatial(py: Python<'_>) -> PyResult<Bound<'_, PyDict>> {
    let env = PyDict::new(py);
    env.set_item(
        "Geometry",
        py.get_type::<crate::output::geometry::Geometry>(),
    )?;
    env.set_item("Vector", py.get_type::<crate::vector::Vector>())?;
    py.run(
        c"
import struct
point = struct.pack('<BIdd', 1, 1, 1, 2)
big = struct.pack('>BIdd', 0, 1, 3, 4)
g = Geometry.from_wkb(point, 0)
v = Vector([1.25, -0.0])
def line(n):
    return Geometry.from_wkb(struct.pack('<BII', 1, 2, n) + bytes(16*n), 0)
",
        Some(&env),
        None,
    )?;
    Ok(env)
}

fn request(
    value: &Bound<'_, PyAny>,
    mode: PlanMode,
    cx: &Context,
    types: &ScalarTypes,
) -> PyResult<Vec<u8>> {
    let py = value.py();
    let sql = PyString::from_bytes(py, b"SELECT %s")?;
    let mut planner = Planner::new(&sql, Some(value), false, true, mode, types, &budget())?;
    Ok(planner.next(py, cx, &budget())?.unwrap().bytes)
}

fn assert_client(py: Python<'_>, error: &PyErr, class: &str, code: u32) -> PyResult<()> {
    assert_eq!(error.get_type(py).name()?.to_str()?, class, "{error}");
    assert_eq!(error.value(py).getattr("code")?.extract::<u32>()?, code);
    Ok(())
}

const POINT_SQL: &str = "ST_GeomFromWKB(X'0101000000000000000000F03F0000000000000040', 0)";
const VECTOR_SQL: &str = "STRING_TO_VECTOR('[1.25,-0.0]')";

#[test]
fn spatial_text_preserves_child_spans_words_and_merged_rows() -> PyResult<()> {
    Python::initialize();
    Python::attach(|py| {
        let env = spatial(py)?;
        let types = ScalarTypes::new(py)?;
        let cx = context("utf8mb4", 4096);
        py.run(
            c"
parent = Geometry.from_wkb(struct.pack('<BII', 1, 7, 2) + point + big, 3857)
child = parent.geometries[1]
del parent
",
            Some(&env),
            None,
        )?;
        for (source, expected) in [
            (c"g", POINT_SQL),
            (
                c"Geometry.from_wkb(point, 4326)",
                "ST_GeomFromWKB(X'0101000000000000000000F03F0000000000000040', 4326, 'axis-order=long-lat')",
            ),
            (
                c"child",
                "ST_GeomFromWKB(X'000000000140080000000000004010000000000000', 3857, 'axis-order=long-lat')",
            ),
            (c"v", VECTOR_SQL),
            (
                c"Vector.from_bytes(struct.pack('<III', 0x80000000, 0x00800000, 0x7f7fffff))",
                "STRING_TO_VECTOR('[-0.0,1.1754944e-38,3.4028235e+38]')",
            ),
        ] {
            let value = py.eval(source, Some(&env), None)?;
            assert_eq!(
                encode_value(&value, &types, &cx, &budget())?,
                expected.as_bytes()
            );
        }
        for (source, expected) in [(c"[g,g]", POINT_SQL), (c"[v,v]", VECTOR_SQL)] {
            let sql = PyString::from_bytes(py, b"INSERT INTO t VALUES (%s)")?;
            let args = py.eval(source, Some(&env), None)?;
            let mut planner = Planner::new(
                &sql,
                Some(&args),
                true,
                true,
                PlanMode::Text,
                &types,
                &budget(),
            )?;
            let merged = planner.next(py, &cx, &budget())?.unwrap();
            assert_eq!(merged.source_rows, 0..2);
            assert_eq!(
                merged.bytes,
                format!("\x03INSERT INTO t VALUES ({expected}),({expected})").as_bytes()
            );
            assert!(planner.next(py, &cx, &budget())?.is_none());
        }
        Ok(())
    })
}

#[test]
fn spatial_geometry_rejects_direct_and_nested_prepared_slots() -> PyResult<()> {
    Python::initialize();
    Python::attach(|py| {
        let env = spatial(py)?;
        let module = PyModule::new(py, "spatial_preview")?;
        crate::target::mysql::sql_func::register(&module)?;
        env.set_item("f", module.getattr("_sqlfunc")?)?;
        let types = ScalarTypes::new(py)?;
        let cx = context("utf8mb4", 4096);
        let geometry = py.eval(c"g", Some(&env), None)?;
        let direct = request(&geometry, PlanMode::PreparedNative, &cx, &types).unwrap_err();
        assert_client(py, &direct, "NotSupportedError", 65551)?;
        for source in [c"g", c"f.ST_X(g)", c"f.ST_SRID(f.ST_Buffer(g, 1))"] {
            let value = py.eval(source, Some(&env), None)?;
            let error = request(&value, PlanMode::PreparedDisplay, &cx, &types).unwrap_err();
            assert_client(py, &error, "NotSupportedError", 65551)?;
            assert_eq!(error.to_string(), direct.to_string());
        }
        // Finishing a single-position sink proves that only the outer
        // expression consumed a native position before its leaf failed.
        let template = Template::compile(b"SELECT %s".to_vec(), cx.codec, false, false).unwrap();
        let budget = budget();
        for source in [c"f.ST_X(g)", c"f.ST_SRID(f.ST_Buffer(g, 1))"] {
            let value = py.eval(source, Some(&env), None)?;
            let mut dictionary = None;
            let mut visitor = visit::Visit::new(
                &mut dictionary,
                &types,
                &cx,
                &budget,
                Default::default(),
                false,
                None,
            );
            let mut sink =
                prepared_display::DisplaySink::new(&template, 1, cx.limit, py, &budget).unwrap();
            let error = visitor.native_python(&value, &mut sink, None).unwrap_err();
            assert_client(py, &error, "NotSupportedError", 65551)?;
            assert!(!visitor.prepared_preview());
            sink.finish()?;
        }
        let x = py.eval(c"f.ST_X(g)", Some(&env), None)?;
        assert_eq!(
            request(&x, PlanMode::Text, &cx, &types)?,
            format!("\x03SELECT ST_X({POINT_SQL})").as_bytes()
        );
        Ok(())
    })
}

#[test]
fn spatial_vector_protocol_capability_and_length_encoding() -> PyResult<()> {
    Python::initialize();
    Python::attach(|py| {
        let types = ScalarTypes::new(py)?;
        let old = context("utf8mb4", 1 << 20);
        let new = Context {
            vector_supported: true,
            ..old
        };
        let vector = py.get_type::<crate::vector::Vector>();
        for dimension in [1, 62, 63, 16383] {
            let word = if dimension == 1 {
                1_u32
            } else {
                1.25_f32.to_bits()
            };
            let raw = word.to_le_bytes().repeat(dimension);
            let value = vector.call_method1("from_bytes", (PyBytes::new(py, &raw),))?;
            let native = request(&value, PlanMode::PreparedNative, &new, &types)?;
            assert_eq!(&native[10..14], &[0, 1, 0xf2, 0]);
            let length = match dimension {
                1 => &[4][..],
                62 => &[248],
                63 => &[252, 252, 0],
                _ => &[252, 252, 255],
            };
            assert_eq!(&native[14..14 + length.len()], length);
            assert_eq!(&native[14 + length.len()..], raw);
            let preview = request(&value, PlanMode::PreparedDisplay, &new, &types)?;
            if dimension == 1 {
                assert_eq!(preview, b"\x03SELECT STRING_TO_VECTOR('[1e-45]')");
                let error = request(&value, PlanMode::Text, &new, &types).unwrap_err();
                assert_client(py, &error, "NotSupportedError", 65551)?;
            } else {
                let expected = format!(
                    "\x03SELECT STRING_TO_VECTOR('[{}]')",
                    vec!["1.25"; dimension].join(",")
                );
                assert_eq!(preview, expected.as_bytes());
                assert_eq!(request(&value, PlanMode::Text, &new, &types)?, preview);
            }
            for mode in [PlanMode::PreparedNative, PlanMode::PreparedDisplay] {
                let error = request(&value, mode, &old, &types).unwrap_err();
                assert_client(py, &error, "NotSupportedError", 65551)?;
            }
        }
        Ok(())
    })
}

struct StopAt {
    error: PyErr,
    calls: Cell<usize>,
    stop: usize,
}

impl Checkpoint for StopAt {
    fn checkpoint(&self, py: Python<'_>) -> PyResult<()> {
        self.calls.set(self.calls.get() + 1);
        if self.calls.get() == self.stop {
            return Err(self.error.clone_ref(py));
        }
        Ok(())
    }
}

struct WorkLimit {
    error: PyErr,
    charged: Cell<usize>,
    limit: usize,
}

impl Checkpoint for WorkLimit {
    fn checkpoint(&self, _: Python<'_>) -> PyResult<()> {
        Ok(())
    }

    fn bytes(&self, py: Python<'_>, amount: usize) -> PyResult<()> {
        self.charged.set(self.charged.get() + amount);
        if self.charged.get() >= self.limit {
            return Err(self.error.clone_ref(py));
        }
        Ok(())
    }
}

#[test]
fn spatial_text_interrupts_within_wkb_and_across_medium_leaves() -> PyResult<()> {
    Python::initialize();
    Python::attach(|py| {
        let env = spatial(py)?;
        let types = ScalarTypes::new(py)?;
        let cx = context("utf8mb4", usize::MAX);
        for (source, limit, charged, completed) in [
            (c"line(40000)", 4 * WORK_BYTES, 4 * WORK_BYTES, 0),
            (c"[line(4096)] * 4", WORK_BYTES, 4 * (4096 * 16 + 9), 1),
            (c"[Vector([1]*2048)] * 8", WORK_BYTES, WORK_BYTES, 5),
        ] {
            let value = py.eval(source, Some(&env), None)?;
            let work = WorkLimit {
                error: if completed == 0 {
                    pyo3::exceptions::PyKeyboardInterrupt::new_err("fragment")
                } else {
                    errors::timeout(py, TimeoutKind::Operation)
                },
                charged: Cell::new(0),
                limit,
            };
            let mut output = Vec::new();
            let mut dictionary = None;
            let error = visit::Visit::new(
                &mut dictionary,
                &types,
                &cx,
                &work,
                Default::default(),
                false,
                None,
            )
            .value(&value, &mut output, None)
            .unwrap_err();
            assert!(error.value(py).is(work.error.value(py)));
            assert_eq!(work.charged.get(), charged);
            if completed == 0 {
                assert!(output.starts_with(b"ST_GeomFromWKB(X'"));
                assert_eq!(output.len(), b"ST_GeomFromWKB(X'".len() + 2 * WORK_BYTES);
            } else {
                assert_eq!(output.iter().filter(|&&b| b == b')').count(), completed);
            }
        }
        Ok(())
    })
}

#[test]
fn spatial_display_restores_prefix_and_vector_interrupts() -> PyResult<()> {
    Python::initialize();
    Python::attach(|py| {
        let cx = Context {
            vector_supported: true,
            ..context("utf8mb4", usize::MAX)
        };
        let raw = vec![0; 16383 * 4];
        for (prefix, stop) in [
            (format!("SELECT /*{}*/ ", "x".repeat(3 * WORK_BYTES)), 2),
            ("SELECT ".to_owned(), 8),
        ] {
            let sql = format!("{prefix}%s");
            let template = Template::compile(sql.into_bytes(), cx.codec, false, false).unwrap();
            let interrupt = StopAt {
                error: errors::client(
                    py,
                    sqlaero_core::error::ClientErrorCode::SessionState,
                    "connection closed",
                ),
                calls: Cell::new(0),
                stop,
            };
            let mut sink =
                prepared_display::DisplaySink::new(&template, 1, cx.limit, py, &interrupt).unwrap();
            assert!(sink.try_write_vector_native(&raw, &cx).is_err());
            assert_eq!(interrupt.calls.get(), stop);
            assert!(
                sink.take_display_error()
                    .unwrap()
                    .value(py)
                    .is(interrupt.error.value(py))
            );
            assert!(sink.take_display_error().is_none());
            if prefix.len() < WORK_BYTES {
                assert_eq!(sink.finish()?.0, b"\x03SELECT ");
            }
        }
        Ok(())
    })
}

#[test]
fn spatial_call_rejects_oversize_in_and_inout_at_the_input_slot() -> PyResult<()> {
    Python::initialize();
    Python::attach(|py| {
        let env = spatial(py)?;
        let types = ScalarTypes::new(py)?;
        let proc = PyString::from_bytes(py, b"adjust")?;
        // The smaller literals fit the two-packet staging space but exceed
        // the final packet. The larger ones exercise the same early bound.
        for source in [
            c"(line(4),)",
            c"(Vector([1]*32),)",
            c"(line(40000),)",
            c"(Vector([1]*16383),)",
        ] {
            let args = py.eval(source, Some(&env), None)?;
            for mode in ["IN", "INOUT"] {
                let modes = PyList::new(py, [mode])?;
                let error = call::NativeCall::new(
                    &proc,
                    Some(&args),
                    None,
                    super::call::FrozenModes::parse(
                        py,
                        Some(&modes),
                        false,
                        &crate::control::Control::unlimited(),
                    )
                    .unwrap(),
                    "_sqlaero_call_7_",
                    PlanMode::Text,
                    &types,
                    &context("utf8mb4", 128),
                    false,
                    &budget(),
                )
                .err()
                .unwrap();
                assert_client(py, &error, "OperationalError", 65538)?;
                let fixed = if mode == "IN" {
                    1 // Direct IN writes reserve only the closing parenthesis.
                } else {
                    b"\x03SET @_sqlaero_call_7_0=".len()
                };
                assert!(
                    error
                        .to_string()
                        .contains(&format!("exceeding the {}-byte limit", 128 - fixed)),
                    "{error}"
                );
                let notes: Vec<String> = error.value(py).getattr("__notes__")?.extract()?;
                assert_eq!(
                    notes.last().unwrap(),
                    "while binding args[0]; current request was not sent"
                );
            }
        }
        Ok(())
    })
}

#[test]
fn spatial_cold_numpy_and_interoperability() -> PyResult<()> {
    crate::in_fresh_process(["spatial_cold_numpy"], |_| check_spatial_numpy())
}

fn check_spatial_numpy() -> PyResult<()> {
    Python::initialize();
    Python::attach(|py| {
        let env = spatial(py)?;
        let module = PyModule::new(py, "sqlaero._sqlaero")?;
        crate::_sqlaero(&module)?;
        env.set_item("m", &module)?;
        py.run(
            c"
import sys, types
sys.modules['sqlaero._sqlaero'] = m
assert 'numpy' not in sys.modules
def reject_probe(name):
    raise AssertionError(f'unexpected NumPy probe: {name}')
numpy = sys.modules['numpy'] = types.ModuleType('numpy')
numpy.__getattr__ = reject_probe
",
            Some(&env),
            None,
        )?;
        let types = ScalarTypes::new(py)?;
        let cx = context("utf8mb4", 4096);
        for (source, expected) in [(c"g", POINT_SQL), (c"v", VECTOR_SQL)] {
            let value = py.eval(source, Some(&env), None)?;
            assert_eq!(
                encode_value(&value, &types, &cx, &budget())?,
                expected.as_bytes()
            );
            assert_eq!(
                escape(&value, false, true, &types, &cx)?.extract::<String>()?,
                expected
            );
            let batch = PyList::new(py, [&value])?;
            assert_eq!(
                escape(&batch, true, true, &types, &cx)?.extract::<Vec<String>>()?,
                [expected]
            );
        }
        let geometry = py.eval(c"g", Some(&env), None)?;
        let probe = visit::mysql_source(&geometry, &types, &budget())
            .err()
            .unwrap();
        assert!(probe.is_instance_of::<pyo3::exceptions::PyAssertionError>(py));
        py.run(
            c"
del sys.modules['numpy']
from enum import Enum
class Wrapped(Enum):
    geom = g
    vec = v
j1, j2 = m.JSON(g), m.JSON([v])
for value in (g, v):
    try:
        m.json_dumps(value)
    except TypeError:
        pass
    else:
        raise AssertionError('unexpected JSON scalar')
",
            Some(&env),
            None,
        )?;
        for source in [c"j1", c"j2"] {
            let value = py.eval(source, Some(&env), None)?;
            let error = encode_value(&value, &types, &cx, &budget()).unwrap_err();
            assert!(
                error.is_instance_of::<pyo3::exceptions::PyTypeError>(py),
                "{error}"
            );
        }
        for (source, expected) in [(c"Wrapped.geom", POINT_SQL), (c"Wrapped.vec", VECTOR_SQL)] {
            let value = py.eval(source, Some(&env), None)?;
            assert_eq!(
                encode_value(&value, &types, &cx, &budget())?,
                expected.as_bytes()
            );
        }
        let array = py.eval(c"__import__('numpy').array([1,2,3])", None, None)?;
        assert_eq!(encode_value(&array, &types, &cx, &budget())?, b"(1,2,3)");
        let projection = escape(&array, false, true, &types, &cx)?;
        assert_eq!(projection.extract::<Vec<String>>()?, ["1", "2", "3"]);
        Ok(())
    })
}

fn assert_binding_path(py: Python<'_>, error: &PyErr, path: &str) -> PyResult<()> {
    let notes: Vec<String> = error.value(py).getattr("__notes__")?.extract()?;
    assert_eq!(
        notes.last().unwrap(),
        &format!("while binding {path}; current request was not sent")
    );
    Ok(())
}

#[test]
fn spatial_values_preflight_before_hex_or_later_slots() -> PyResult<()> {
    Python::initialize();
    Python::attach(|py| {
        let env = spatial(py)?;
        let types = ScalarTypes::new(py)?;
        env.set_item(
            "CustomEscape",
            py.get_type::<crate::target::mysql::custom_escape::CustomEscape>(),
        )?;
        py.run(
            c"
calls = []
custom = CustomEscape(1, lambda x: calls.append(x) or '1')
tiny = Vector.from_bytes(bytes([1,0,0,0]))
",
            Some(&env),
            None,
        )?;
        let single = PyString::new(py, "INSERT INTO shapes VALUES (%s)");
        let pair = PyString::new(py, "INSERT INTO shapes VALUES (%s,%s)");
        let prefix = b"\x03INSERT INTO shapes VALUES ";
        for points in [62, 40000] {
            env.set_item("n", points)?;
            py.run(c"shape = line(n)", Some(&env), None)?;
            let limit = 2048 + 32 * (points - 62);
            let cx = context("utf8mb4", limit);
            let mut rejected_capacity = 0;
            for (sql, source, many, path) in [
                (&single, c"[(shape,)]", true, "args[0][0]"),
                (&pair, c"(shape,tiny)", false, "args[0]"),
                (&pair, c"[(shape,tiny)]", true, "args[0][0]"),
                (&pair, c"[(shape,custom)]", true, "args[0][0]"),
            ] {
                let args = py.eval(source, Some(&env), None)?;
                let mut planner = Planner::new(
                    sql,
                    Some(&args),
                    many,
                    true,
                    PlanMode::Text,
                    &types,
                    &budget(),
                )?;
                let error = planner.next(py, &cx, &budget()).err().unwrap();
                assert_client(py, &error, "OperationalError", 65538)?;
                assert_binding_path(py, &error, path)?;
                assert!(
                    error.to_string().contains(&format!(
                        "requires {} bytes, exceeding the {limit}-byte limit",
                        limit + 4
                    )),
                    "{error}"
                );
                assert_eq!(
                    py.eval(c"len(calls)", Some(&env), None)?
                        .extract::<usize>()?,
                    0
                );
                if many {
                    // Inspect the actual frame before resetting it to the fixed bytes.
                    let blocks = planner.staged_blocks();
                    assert_eq!(blocks.staged_row(), b"(");
                    let frame = blocks.start_row();
                    assert_eq!(frame, prefix);
                    assert!(frame.capacity() < limit);
                    rejected_capacity = rejected_capacity.max(frame.capacity());
                }
            }
            // The same geometry at the exact limit must reserve and write its full WKB.
            let hex = py
                .eval(
                    c"(struct.pack('<BII',1,2,n)+bytes(16*n)).hex().upper()",
                    Some(&env),
                    None,
                )?
                .extract::<String>()?;
            for (sql, source, tail) in [
                (&single, c"[(shape,)]", ")"),
                (&pair, c"[(shape,7)]", ",7)"),
            ] {
                let expected = format!("(ST_GeomFromWKB(X'{hex}', 0){tail}");
                let exact = prefix.len() + expected.len();
                let args = py.eval(source, Some(&env), None)?;
                let mut planner = Planner::new(
                    sql,
                    Some(&args),
                    true,
                    true,
                    PlanMode::Text,
                    &types,
                    &budget(),
                )?;
                let request = planner
                    .next(py, &context("utf8mb4", exact), &budget())?
                    .unwrap();
                assert_eq!(request.bytes.len(), exact);
                assert_eq!(
                    request.bytes.strip_prefix(prefix),
                    Some(expected.as_bytes())
                );
                let blocks = planner.staged_blocks();
                assert_eq!(blocks.staged_row().len(), exact - prefix.len());
                assert_eq!(blocks.staged_row(), expected.as_bytes());
                let frame = blocks.start_row();
                assert_eq!(frame, prefix);
                assert!(frame.capacity() > rejected_capacity);
            }
        }
        Ok(())
    })
}

#[test]
fn nested_column_errors_only_include_operands_that_were_entered() -> PyResult<()> {
    Python::initialize();
    Python::attach(|py| {
        let env = PyDict::new(py);
        let module = PyModule::new(py, "column_paths")?;
        crate::target::mysql::sql_func::register(&module)?;
        env.set_item("f", module.getattr("_sqlfunc")?)?;
        env.set_item(
            "Column",
            py.get_type::<crate::target::mysql::column::Column>(),
        )?;
        let types = ScalarTypes::new(py)?;
        let sql = PyString::new(py, "SELECT %s,%s");
        for name in ["ST_X", "VECTOR_DIM", "DEFAULT"] {
            env.set_item("name", name)?;
            py.run(
                c"expr = f.COALESCE(1,2,getattr(f,name)(Column('坐标')))",
                Some(&env),
                None,
            )?;
            for (source, many, parent) in [
                (c"(7,expr)", false, "args[1][2]"),
                (c"[(1,2),(3,4),(5,6),(7,expr)]", true, "args[3][1][2]"),
            ] {
                let args = py.eval(source, Some(&env), None)?;
                // Display text is unbounded by the native parameter packet limit.
                let opening = format!("\x03SELECT 7,COALESCE(1,2,{name}(").len();
                for (mode, charset, limit, entered) in [
                    (PlanMode::Text, "latin1", 4096, true),
                    (PlanMode::PreparedDisplay, "latin1", 4096, true),
                    (PlanMode::Text, "utf8mb4", opening + 1, true),
                    (PlanMode::Text, "utf8mb4", opening - 1, false),
                ] {
                    let mut planner =
                        Planner::new(&sql, Some(&args), many, true, mode, &types, &budget())?;
                    let cx = context(charset, limit);
                    if many {
                        for row in 0..3 {
                            assert_eq!(
                                planner.next(py, &cx, &budget())?.unwrap().source_rows,
                                row..row + 1
                            );
                        }
                    }
                    let error = planner.next(py, &cx, &budget()).err().unwrap();
                    if charset == "latin1" {
                        assert!(error.is_instance_of::<pyo3::exceptions::PyUnicodeEncodeError>(py));
                    } else {
                        assert_client(py, &error, "OperationalError", 65538)?;
                    }
                    let notes: Vec<String> = error.value(py).getattr("__notes__")?.extract()?;
                    assert!(notes.contains(&"while writing COALESCE argument 3".to_owned()));
                    assert_eq!(
                        notes.contains(&format!("while writing {name} argument 1")),
                        entered
                    );
                    let leaf = if entered { "[0]" } else { "" };
                    assert_binding_path(py, &error, &format!("{parent}{leaf}"))?;
                }
            }
        }
        Ok(())
    })
}

#[test]
fn spatial_nested_errors_keep_outer_slot_before_operand() -> PyResult<()> {
    Python::initialize();
    Python::attach(|py| {
        let env = spatial(py)?;
        let module = PyModule::new(py, "spatial_paths")?;
        crate::target::mysql::sql_func::register(&module)?;
        env.set_item("f", module.getattr("_sqlfunc")?)?;
        py.run(
            c"tiny = Vector.from_bytes(bytes([1,0,0,0]))",
            Some(&env),
            None,
        )?;
        let types = ScalarTypes::new(py)?;
        let cx = context("utf8mb4", 4096);
        let sql = PyString::new(py, "INSERT INTO shapes VALUES (%s,%s)");
        for (mode, single, batch, nested) in [
            (
                PlanMode::Text,
                c"(7,f.VECTOR_DIM(tiny))",
                c"[(1,2),(7,f.COALESCE(1,tiny))]",
                c"[(1,2)]*3+[(7,f.COALESCE(1,2,f.VECTOR_DIM(tiny)))]",
            ),
            (
                PlanMode::PreparedDisplay,
                c"(7,f.ST_X(g))",
                c"[(1,2),(7,f.COALESCE(1,g))]",
                c"[(1,2)]*3+[(7,f.COALESCE(1,2,f.ST_X(g)))]",
            ),
        ] {
            for (source, many, prior, path) in [
                (single, false, 0, "args[1][0]"),
                (batch, true, 1, "args[1][1][1]"),
                (nested, true, 3, "args[3][1][2][0]"),
            ] {
                let args = py.eval(source, Some(&env), None)?;
                let mut planner =
                    Planner::new(&sql, Some(&args), many, true, mode, &types, &budget())?;
                if mode == PlanMode::PreparedDisplay {
                    for row in 0..prior {
                        assert_eq!(
                            planner.next(py, &cx, &budget())?.unwrap().source_rows,
                            row..row + 1
                        );
                    }
                }
                let error = planner.next(py, &cx, &budget()).err().unwrap();
                assert_client(py, &error, "NotSupportedError", 65551)?;
                assert_binding_path(py, &error, path)?;
            }
        }
        env.set_item(
            "CustomEscape",
            py.get_type::<crate::target::mysql::custom_escape::CustomEscape>(),
        )?;
        py.run(
            c"
failure = RuntimeError('original')
def fail(x):
    raise failure
bad = CustomEscape(3, fail)
",
            Some(&env),
            None,
        )?;
        let original = py.eval(c"failure", Some(&env), None)?;
        let args = py.eval(c"(7,f.COALESCE(f.VECTOR_DIM(bad),1))", Some(&env), None)?;
        for mode in [PlanMode::Text, PlanMode::PreparedDisplay] {
            let mut planner =
                Planner::new(&sql, Some(&args), false, true, mode, &types, &budget())?;
            let error = planner.next(py, &cx, &budget()).err().unwrap();
            assert!(error.value(py).is(&original));
            assert_binding_path(py, &error, "args[1][0][0]")?;
        }
        Ok(())
    })
}

#[test]
fn spatial_values_exact_limit_rollover_and_replay() -> PyResult<()> {
    Python::initialize();
    Python::attach(|py| {
        let env = spatial(py)?;
        let types = ScalarTypes::new(py)?;
        env.set_item(
            "CustomEscape",
            py.get_type::<crate::target::mysql::custom_escape::CustomEscape>(),
        )?;
        py.run(
            c"
shape = line(62)
calls = []
custom = CustomEscape(1, lambda x: calls.append(x) or '1')
",
            Some(&env),
            None,
        )?;
        let args = py.eval(c"[(shape,), (shape,)]", Some(&env), None)?;
        for suffix in ["", " ON DUPLICATE KEY UPDATE a=10%%3"] {
            let sql = PyString::new(py, &format!("INSERT INTO shapes VALUES (%s){suffix}"));
            let normalized = suffix.replace("%%", "%");
            let limit = 2053 + normalized.len();
            let cx = context("utf8mb4", limit);
            let mut planner = Planner::new(
                &sql,
                Some(&args),
                true,
                true,
                PlanMode::Text,
                &types,
                &budget(),
            )?;
            for i in 0..2 {
                let request = planner.next(py, &cx, &budget())?.unwrap();
                assert_eq!(request.source_rows, i..i + 1);
                assert_eq!(request.bytes.len(), limit);
                assert!(request.bytes.ends_with(normalized.as_bytes()));
            }
            assert!(planner.next(py, &cx, &budget())?.is_none());
            let mut planner = Planner::new(
                &sql,
                Some(&args),
                true,
                true,
                PlanMode::Text,
                &types,
                &budget(),
            )?;
            let error = planner
                .next(py, &context("utf8mb4", limit - 1), &budget())
                .err()
                .unwrap();
            assert_client(py, &error, "OperationalError", 65538)?;
            assert!(
                error.to_string().contains(&format!(
                    "requires {limit} bytes, exceeding the {}-byte limit",
                    limit - 1
                )),
                "{error}"
            );
        }

        let sql = PyString::new(
            py,
            "INSERT INTO shapes VALUES (%s,%s) ON DUPLICATE KEY UPDATE a=10%%3",
        );
        let args = py.eval(c"[(1,2),(shape,custom)]", Some(&env), None)?;
        let limit = 2055 + b" ON DUPLICATE KEY UPDATE a=10%3".len();
        for shrink in [false, true] {
            let mut planner = Planner::new(
                &sql,
                Some(&args),
                true,
                true,
                PlanMode::Text,
                &types,
                &budget(),
            )?;
            let mut cx = context("utf8mb4", limit);
            assert_eq!(planner.next(py, &cx, &budget())?.unwrap().source_rows, 0..1);
            cx.no_backslash_escapes = true;
            if shrink {
                cx.limit -= 7;
                let error = planner.next(py, &cx, &budget()).err().unwrap();
                assert_client(py, &error, "OperationalError", 65538)?;
                assert_binding_path(py, &error, "args[1][0]")?;
            } else {
                let request = planner.next(py, &cx, &budget())?.unwrap();
                assert_eq!(request.source_rows, 1..2);
                assert_eq!(request.bytes.len(), limit);
                assert!(
                    request
                        .bytes
                        .ends_with(b",1) ON DUPLICATE KEY UPDATE a=10%3")
                );
            }
            assert_eq!(
                py.eval(c"calls", Some(&env), None)?.extract::<Vec<i32>>()?,
                [1]
            );
            py.run(c"calls.clear()", Some(&env), None)?;
        }
        let proc = PyString::new(py, "adjust");
        let args = py.eval(c"(shape,shape)", Some(&env), None)?;
        let modes = PyList::new(py, ["IN", "INOUT"])?;
        let call = call::NativeCall::new(
            &proc,
            Some(&args),
            None,
            super::call::FrozenModes::parse(
                py,
                Some(&modes),
                false,
                &crate::control::Control::unlimited(),
            )
            .unwrap(),
            "_sqlaero_call_7_",
            PlanMode::Text,
            &types,
            &context("utf8mb4", 2100),
            false,
            &budget(),
        )?;
        assert!(call.call.bytes.len() <= 2100);
        assert!(call.initialize.as_ref().unwrap().len() <= 2100);
        assert!(call.combined(py, 2100, &budget())?.is_none());
        Ok(())
    })
}
