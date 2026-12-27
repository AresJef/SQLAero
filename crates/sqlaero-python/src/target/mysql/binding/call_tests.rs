//! Expected CALL bytes come from the approved contract, not from the planner.

use super::super::{out::DiscardValue, prepared_display::DisplaySink, visit::Visit};
use super::*;
use crate::target::mysql::{cell::CellWriter, sink::ParameterSink, sql_func};
use pyo3::types::{PyDict, PyList, PyModule, PyTuple};
use sqlaero_core::bind::{
    template::Template,
    value::{TextSink, ValueError},
};
use sqlaero_core::charset::{codec::Codec, resolve};
use sqlaero_core::protocol::framing::WireError;
use sqlaero_core::transport::deadline::{IoBudget, TimeoutKind};

fn budget() -> IoBudget {
    IoBudget::new(TimeoutKind::Operation, None, None, None)
}
fn context(limit: usize) -> Context {
    Context {
        codec: Codec::new(resolve(None, None).unwrap().charset),
        no_backslash_escapes: false,
        vector_supported: false,
        ansi_quotes: false,
        utc_confirmed: true,
        limit,
    }
}
fn call<'py>(
    py: Python<'py>,
    args: Option<&Bound<'py, PyAny>>,
    modes: Option<&Bound<'py, PyAny>>,
    mode: PlanMode,
    limit: usize,
) -> PyResult<NativeCall> {
    let proc = PyString::from_bytes(py, b"adjust").unwrap();
    let types = ScalarTypes::new(py).unwrap();
    NativeCall::new(
        &proc,
        args,
        None,
        FrozenModes::parse(py, modes, mode == PlanMode::PreparedNative, &budget())?,
        "_sqlaero_call_7_",
        mode,
        &types,
        &context(limit),
        false,
        &budget(),
    )
}

#[test]
fn omitted_empty_and_explicit_null_use_distinct_call_positions() {
    Python::initialize();
    Python::attach(|py| {
        let scope = PyDict::new(py);
        scope
            .set_item("np", PyModule::import(py, "numpy").unwrap())
            .unwrap();
        let tuple = PyTuple::empty(py).into_any();
        let vector = py
            .eval(c"np.array([],dtype='i8')", Some(&scope), None)
            .unwrap();
        let table = py
            .eval(c"np.empty((0,2),dtype='i8')", Some(&scope), None)
            .unwrap();
        let record = py
            .eval(c"np.array((),dtype=[])[()]", Some(&scope), None)
            .unwrap();
        let no_parameters = [23, 0, 0, 0, 0, 0, 1, 0, 0, 0];
        for (label, args) in [
            ("omitted", None),
            ("empty tuple", Some(&tuple)),
            ("empty NumPy vector", Some(&vector)),
            ("zero-row NumPy table", Some(&table)),
            ("zero-field NumPy record", Some(&record)),
        ] {
            let text = call(py, args, None, PlanMode::Text, 4096).unwrap();
            assert_eq!(text.call.bytes, b"\x03CALL `adjust`()", "{label}");
            let native = call(py, args, None, PlanMode::PreparedNative, 4096).unwrap();
            let template = native.call.prepared.as_ref().unwrap();
            assert_eq!(
                template.request.as_slice(),
                b"\x16CALL `adjust`()",
                "{label}"
            );
            assert_eq!(template.parameters, 0, "{label}");
            assert_eq!(native.call.bytes, no_parameters, "{label}");
            for plan in [text, native] {
                assert!(
                    plan.directions.is_empty() && plan.output_positions.is_empty(),
                    "{label}"
                );
                assert!(
                    plan.initialize.is_none() && plan.select.is_none() && plan.cleanup.is_none(),
                    "{label}"
                );
            }
        }

        let none = py.None().into_bound(py);
        let args = Some(&none);
        let text = call(py, args, None, PlanMode::Text, 4096).unwrap();
        assert_eq!(text.call.bytes, b"\x03CALL `adjust`(NULL)");
        assert_eq!(text.directions, [Direction::In]);
        let native = call(py, args, None, PlanMode::PreparedNative, 4096).unwrap();
        let template = native.call.prepared.as_ref().unwrap();
        assert_eq!(template.request.as_slice(), b"\x16CALL `adjust`(?)");
        assert_eq!(template.parameters, 1);
        assert_eq!(native.directions, [Direction::In]);
        assert_eq!(&native.call.bytes[..10], &no_parameters);
        assert_eq!(&native.call.bytes[10..], &[1, 1, 6, 0]);
    });
}

#[test]
fn text_output_slots_keep_original_positions_and_initialize_every_call() {
    Python::initialize();
    Python::attach(|py| {
        let args = py.eval(c"(5,None,10)", None, None).unwrap();
        let modes = py.eval(c"('IN','OUT','INOUT')", None, None).unwrap();
        let plan = call(py, Some(&args), Some(&modes), PlanMode::Text, 4096).unwrap();
        assert_eq!(
            plan.directions,
            [Direction::In, Direction::Out, Direction::InOut]
        );
        assert_eq!(plan.output_positions, [1, 2]);
        assert_eq!(
            plan.initialize.as_deref(),
            Some(b"\x03SET @_sqlaero_call_7_0=NULL,@_sqlaero_call_7_1=10".as_slice())
        );
        assert_eq!(
            plan.call.bytes,
            b"\x03CALL `adjust`(5,@_sqlaero_call_7_0,@_sqlaero_call_7_1)"
        );
        assert_eq!(
            plan.select.as_deref(),
            Some(b"\x03SELECT @_sqlaero_call_7_0,@_sqlaero_call_7_1".as_slice())
        );
        assert_eq!(
            plan.cleanup.as_deref(),
            Some(b"\x03SET @_sqlaero_call_7_0=NULL,@_sqlaero_call_7_1=NULL".as_slice())
        );
        let expected = b"\x03SET @_sqlaero_call_7_0=NULL,@_sqlaero_call_7_1=10;CALL `adjust`(5,@_sqlaero_call_7_0,@_sqlaero_call_7_1);SELECT @_sqlaero_call_7_0,@_sqlaero_call_7_1;SET @_sqlaero_call_7_0=NULL,@_sqlaero_call_7_1=NULL";
        assert_eq!(
            plan.combined(py, expected.len(), &budget())
                .unwrap()
                .as_deref(),
            Some(expected.as_slice())
        );
        assert!(
            plan.combined(py, expected.len() - 1, &budget())
                .unwrap()
                .is_none()
        );
        assert_eq!(args.get_item(0).unwrap().extract::<i32>().unwrap(), 5);
        assert!(args.get_item(1).unwrap().is_none());
    });
}

#[test]
fn text_nested_fragments_keep_one_position_but_prepared_rejects_structure() {
    Python::initialize();
    Python::attach(|py| {
        let args = py.eval(c"((1,2),['x','y'])", None, None).unwrap();
        let plan = call(py, Some(&args), None, PlanMode::Text, 4096).unwrap();
        assert_eq!(plan.call.bytes, b"\x03CALL `adjust`((1,2),('x','y'))");
        assert_eq!(plan.directions.len(), 2);
        assert!(call(py, Some(&args), None, PlanMode::PreparedNative, 4096).is_err());
    });
}

#[test]
fn prepared_call_uses_native_parameters_without_text_user_variables() {
    Python::initialize();
    Python::attach(|py| {
        let args = py.eval(c"(-1,None,2**64-1)", None, None).unwrap();
        let modes = py.eval(c"['IN','OUT','INOUT']", None, None).unwrap();
        let plan = call(
            py,
            Some(&args),
            Some(&modes),
            PlanMode::PreparedNative,
            4096,
        )
        .unwrap();
        let template = plan.call.prepared.as_ref().unwrap();
        assert_eq!(template.request.as_slice(), b"\x16CALL `adjust`(?,?,?)");
        assert_eq!(template.parameters, 3);
        assert_eq!(&plan.call.bytes[..10], &[23, 0, 0, 0, 0, 0, 1, 0, 0, 0]);
        assert_eq!(&plan.call.bytes[10..18], &[2, 1, 8, 0, 6, 0, 8, 128]);
        assert_eq!(&plan.call.bytes[18..26], &(-1_i64).to_le_bytes());
        assert_eq!(&plan.call.bytes[26..], &u64::MAX.to_le_bytes());
        assert_eq!(plan.output_positions, [1, 2]);
        assert!(plan.initialize.is_none() && plan.select.is_none() && plan.cleanup.is_none());
        assert!(plan.combined(py, 4096, &budget()).unwrap().is_none());
    });
}

#[test]
fn mode_validation_is_exact_and_does_not_call_conversion_hooks() {
    Python::initialize();
    Python::attach(|py| {
        let args = py.eval(c"(None,)", None, None).unwrap();
        use pyo3::exceptions::{PyTypeError, PyValueError};
        let globals = PyDict::new(py);
        py.run(
            c"
calls = []
class Trap(list):
    def __iter__(self):
        calls.append('iter')
        raise AssertionError('must not iterate')
",
            Some(&globals),
            None,
        )
        .unwrap();
        let subclass = py.eval(c"Trap(['OUT'])", Some(&globals), None).unwrap();
        let plan = call(py, Some(&args), Some(&subclass), PlanMode::Text, 4096).unwrap();
        assert_eq!(plan.directions, [Direction::Out]);
        let type_error = py.get_type::<PyTypeError>();
        let value_error = py.get_type::<PyValueError>();
        for (source, expected) in [
            (c"'OUT'", &type_error),
            (c"iter(['OUT'])", &type_error),
            (c"['out']", &value_error),
            (c"['InOut']", &value_error),
            (c"[1]", &type_error),
            (c"[' OUT']", &value_error),
            (c"['OUTPUT']", &value_error),
            (c"[]", &value_error),
            (c"['IN','OUT']", &value_error),
        ] {
            let modes = py.eval(source, Some(&globals), None).unwrap();
            let error = call(py, Some(&args), Some(&modes), PlanMode::Text, 4096)
                .err()
                .unwrap();
            assert!(error.get_type(py).is(expected), "{source:?}: {error}");
        }
        assert_eq!(
            globals.get_item("calls").unwrap().unwrap().len().unwrap(),
            0
        );
        for mode in [PlanMode::Text, PlanMode::PreparedNative] {
            let modes = PyList::new(py, ["OUT"]).unwrap().into_any();
            let bad = py.eval(c"(7,)", None, None).unwrap();
            assert!(
                call(py, Some(&bad), Some(&modes), mode, 4096)
                    .err()
                    .unwrap()
                    .to_string()
                    .contains("OUT")
            );
        }
    });
}

#[test]
fn long_call_name_keeps_original_unicode_error_position_and_owner() {
    Python::initialize();
    Python::attach(|py| {
        let types = ScalarTypes::new(py).unwrap();
        let mut name = vec![b'a'; 300_000];
        name.extend_from_slice("é".as_bytes());
        let proc = PyString::from_bytes(py, &name).unwrap();
        let ascii = Context {
            codec: Codec::new(resolve(Some("ascii"), None).unwrap().charset),
            ..context(400_000)
        };
        let error = NativeCall::new(
            &proc,
            None,
            None,
            FrozenModes::AllIn,
            "_sqlaero_call_7_",
            PlanMode::Text,
            &types,
            &ascii,
            false,
            &budget(),
        )
        .err()
        .unwrap();
        assert!(error.is_instance_of::<pyo3::exceptions::PyUnicodeEncodeError>(py));
        assert_eq!(
            error
                .value(py)
                .getattr("start")
                .unwrap()
                .extract::<usize>()
                .unwrap(),
            300_000
        );
        assert!(error.value(py).getattr("object").unwrap().is(&proc));
    });
}

#[test]
fn independent_stage_limits_allow_a_legal_segmented_call_without_rebinding() {
    Python::initialize();
    Python::attach(|py| {
        let args = py.eval(c"('a'*600,'b'*600)", None, None).unwrap();
        let modes = py.eval(c"['IN','INOUT']", None, None).unwrap();
        let plan = call(py, Some(&args), Some(&modes), PlanMode::Text, 800).unwrap();
        assert!(plan.call.bytes.len() < 800 && plan.initialize.as_ref().unwrap().len() < 800);
        assert!(plan.combined(py, 800, &budget()).unwrap().is_none());
        let too_long = py.eval(c"('a'*801,'b')", None, None).unwrap();
        assert!(call(py, Some(&too_long), Some(&modes), PlanMode::Text, 800).is_err());
        let out = py.eval(c"['OUT']", None, None).unwrap();
        for source in [c"('NULL',)", c"(0,)", c"(False,)", c"('',)"] {
            let args = py.eval(source, None, None).unwrap();
            for mode in [PlanMode::Text, PlanMode::PreparedNative] {
                assert!(call(py, Some(&args), Some(&out), mode, 4096).is_err());
            }
        }
        for source in [c"(float('nan'),)", c"(float('inf'),)"] {
            let nonfinite = py.eval(source, None, None).unwrap();
            for mode in [PlanMode::Text, PlanMode::PreparedNative] {
                assert!(call(py, Some(&nonfinite), Some(&out), mode, 4096).is_err());
            }
        }
    });
}

#[test]
fn long_text_binary_and_budget_checks_share_the_native_boundaries() {
    Python::initialize();
    Python::attach(|py| {
        let args = py
            .eval(c"('🙂'+chr(39)+chr(92)+chr(0))*70000", None, None)
            .unwrap();
        let text = call(py, Some(&args), None, PlanMode::Text, 2_000_000).unwrap();
        assert!(text.call.bytes.len() > 256 * 1024);
        let native = call(py, Some(&args), None, PlanMode::PreparedNative, 2_000_000).unwrap();
        assert_eq!(&native.call.bytes[12..14], &[253, 0]);
        assert_eq!(native.call.bytes.len(), 23 + 7 * 70_000);
        let bytes = py.eval(c"bytes(range(256))*2000", None, None).unwrap();
        let plan = call(py, Some(&bytes), None, PlanMode::PreparedNative, 2_000_000).unwrap();
        assert_eq!(&plan.call.bytes[14..18], &[253, 0, 208, 7]);
        assert_eq!(plan.call.bytes.len(), 18 + 512_000);
        let types = ScalarTypes::new(py).unwrap();
        let proc = PyString::from_bytes(py, b"p").unwrap();
        let expired = IoBudget::starting_at(
            std::time::Instant::now() - std::time::Duration::from_secs(1),
            TimeoutKind::Operation,
            Some(std::time::Duration::from_millis(1)),
            None,
            None,
        );
        assert!(
            NativeCall::new(
                &proc,
                Some(&args),
                None,
                FrozenModes::AllIn,
                "_sqlaero_call_7_",
                PlanMode::Text,
                &types,
                &context(2_000_000),
                false,
                &expired
            )
            .err()
            .unwrap()
            .to_string()
            .contains("operation deadline")
        );
    });
}

#[test]
fn planner_batch_identity_uses_the_prepared_row_role() {
    Python::initialize();
    Python::attach(|py| {
        let sql = PyString::from_bytes(py, b"SELECT %s").unwrap();
        let types = ScalarTypes::new(py).unwrap();
        let args = py.eval(c"(1,)", None, None).unwrap();
        for many in [false, true] {
            let plan = super::super::Planner::new(
                &sql,
                Some(&args),
                many,
                true,
                PlanMode::Text,
                &types,
                &budget(),
            )
            .unwrap();
            assert_eq!(plan.is_batch(), many);
        }
        let table = py
            .eval(c"__import__('numpy').array([[1]])", None, None)
            .unwrap();
        assert!(
            super::super::Planner::new(
                &sql,
                Some(&table),
                false,
                true,
                PlanMode::Text,
                &types,
                &budget()
            )
            .unwrap()
            .is_batch()
        );
        assert!(
            !super::super::Planner::new(&sql, None, true, true, PlanMode::Text, &types, &budget())
                .unwrap()
                .is_batch()
        );
    });
}

#[test]
fn text_call_preflights_each_binary_against_its_final_packet() {
    Python::initialize();
    Python::attach(|py| {
        // The 619-byte literal fits the shared buffer, but neither packet.
        // binary_width reports the complete width before try_reserve.
        for (args, modes, index, required, effective) in [
            (
                c"(bytes(300),)",
                c"['IN']",
                0,
                619 + b"\x03CALL `adjust`(".len(),
                512 - 1,
            ),
            (
                c"(bytes(300),)",
                c"['INOUT']",
                0,
                619,
                512 - b"\x03SET @_sqlaero_call_7_0=".len(),
            ),
            (
                c"(1,None,2,bytes(300))",
                c"['IN','OUT','INOUT','IN']",
                3,
                625,
                512 - b"\x03CALL `adjust`(1,@_sqlaero_call_7_0,@_sqlaero_call_7_1,)".len() + 6,
            ),
            (
                c"(1,None,2,bytes(300))",
                c"['IN','OUT','INOUT','INOUT']",
                3,
                625,
                512 - b"\x03SET @_sqlaero_call_7_0=NULL,@_sqlaero_call_7_1=2,@_sqlaero_call_7_2="
                    .len()
                    + 6,
            ),
        ] {
            let args = py.eval(args, None, None).unwrap();
            let modes = py.eval(modes, None, None).unwrap();
            let error = call(py, Some(&args), Some(&modes), PlanMode::Text, 512)
                .err()
                .unwrap();
            let value = error.value(py);
            assert_eq!(
                value.getattr("code").unwrap().extract::<u32>().unwrap(),
                65538
            );
            assert!(
                error.to_string().contains(&format!(
                    "requires {required} bytes, exceeding the {effective}-byte limit"
                )),
                "{error}"
            );
            let notes: Vec<String> = value.getattr("__notes__").unwrap().extract().unwrap();
            assert_eq!(notes.len(), 2);
            assert!(notes[0].starts_with("failed escape input: bytes "));
            assert_eq!(
                notes[1],
                format!("while binding args[{index}]; current request was not sent")
            );
        }
        let args = py.eval(c"(False, bytes(300))", None, None).unwrap();
        let modes = py.eval(c"['OUT','IN']", None, None).unwrap();
        let error = call(py, Some(&args), Some(&modes), PlanMode::Text, 16)
            .err()
            .unwrap();
        assert!(error.is_instance_of::<PyValueError>(py), "{error}");
        assert!(
            error
                .to_string()
                .contains("args[0] is OUT and must be None")
        );
    });
}

fn reject_fragments(sink: &mut dyn ParameterSink, cx: &Context) {
    for result in [
        sink.geometry_fragment(&[0], cx),
        sink.geometry_end(cx),
        sink.vector_start(4, cx),
        sink.vector_fragment(&[0; 4], cx),
        sink.vector_end(cx),
    ] {
        assert!(matches!(
            result,
            Err(ValueError::Wire(WireError::Malformed(_)))
        ));
    }
}

#[test]
fn parameter_sinks_distinguish_text_native_display_and_discard() {
    Python::initialize();
    Python::attach(|py| {
        let cx = Context {
            vector_supported: true,
            ..context(usize::MAX)
        };
        let old = context(usize::MAX);
        let raw = 1u32.to_le_bytes();
        let mut output = Vec::new();
        let text: &mut dyn ParameterSink = &mut TextSink::new(&mut output);
        text.geometry_start(0, 2, &cx).unwrap();
        text.geometry_fragment(&[0], &cx).unwrap();
        text.geometry_fragment(&[255], &cx).unwrap();
        text.geometry_end(&cx).unwrap();
        assert!(!text.try_write_vector_native(&raw, &cx).unwrap());
        text.vector_start(4, &cx).unwrap();
        assert!(matches!(
            text.vector_fragment(&raw, &cx),
            Err(ValueError::UnsupportedCapability(_))
        ));
        text.vector_start(4, &cx).unwrap();
        text.vector_fragment(&1.25f32.to_le_bytes(), &cx).unwrap();
        text.vector_end(&cx).unwrap();
        assert_eq!(
            output,
            b"ST_GeomFromWKB(X'00FF', 0)STRING_TO_VECTOR('[1.25]')"
        );

        let mut discard = DiscardValue;
        discard.geometry_start(0, 1, &cx).unwrap();
        discard.geometry_fragment(&[0], &cx).unwrap();
        discard.geometry_end(&cx).unwrap();
        assert!(discard.try_write_vector_native(&raw, &old).unwrap());
        discard.vector_start(4, &cx).unwrap();
        discard.vector_fragment(&raw, &cx).unwrap();
        discard.vector_end(&cx).unwrap();

        let template = Template::compile(b"SELECT %s".to_vec(), cx.codec, false, false).unwrap();
        let budget = budget();
        let display = || DisplaySink::new(&template, 1, 64, py, &budget).unwrap();
        for geometry in [false, true] {
            let mut native = Parameters::new(0, 1, 64).unwrap();
            let mut preview = display();
            for sink in [&mut native as &mut dyn ParameterSink, &mut preview] {
                reject_fragments(sink, &cx);
                let failure = if geometry {
                    sink.geometry_start(0, 1, &cx)
                } else {
                    sink.try_write_vector_native(&raw, &old).map(|_| ())
                };
                assert!(matches!(failure, Err(ValueError::UnsupportedCapability(_))));
            }
        }
        let mut native = Parameters::new(0, 1, 64).unwrap();
        assert!(native.try_write_vector_native(&raw, &cx).unwrap());
        assert_eq!(&native.finish().unwrap()[12..], &[242, 0, 4, 1, 0, 0, 0]);
        let mut preview = display();
        assert!(preview.try_write_vector_native(&raw, &cx).unwrap());
        assert_eq!(
            preview.finish().unwrap().0,
            b"\x03SELECT STRING_TO_VECTOR('[1e-45]')"
        );
    });
}

#[test]
fn vector_preview_restores_interrupt_and_discards_partial_literal() {
    struct Interrupt(PyErr, Cell<usize>);
    impl Checkpoint for Interrupt {
        fn checkpoint(&self, py: Python<'_>) -> PyResult<()> {
            self.1.set(self.1.get() + 1);
            if self.1.get() == 2 {
                return Err(self.0.clone_ref(py));
            }
            Ok(())
        }
    }
    Python::initialize();
    Python::attach(|py| {
        let cx = Context {
            vector_supported: true,
            ..context(usize::MAX)
        };
        let template = Template::compile(b"SELECT %s".to_vec(), cx.codec, false, false).unwrap();
        let interrupt = Interrupt(
            pyo3::exceptions::PyKeyboardInterrupt::new_err("vector"),
            Cell::new(0),
        );
        let raw = vec![0; 8192];
        let mut small = DisplaySink::new(&template, 1, 64, py, &interrupt).unwrap();
        assert!(matches!(
            small.try_write_vector_native(&raw, &cx),
            Err(ValueError::Wire(WireError::Limit { .. }))
        ));
        assert_eq!(interrupt.1.get(), 0);
        let mut preview = DisplaySink::new(&template, 1, 16384, py, &interrupt).unwrap();
        assert!(preview.try_write_vector_native(&raw, &cx).is_err());
        assert_eq!(interrupt.1.get(), 2);
        assert!(
            preview
                .take_display_error()
                .unwrap()
                .value(py)
                .is(interrupt.0.value(py))
        );
        assert!(preview.take_display_error().is_none());
        assert_eq!(preview.finish().unwrap().0, b"\x03SELECT ");
    });
}

#[test]
fn nested_preview_scopes_the_flag_to_one_parameter_even_on_failure() {
    Python::initialize();
    Python::attach(|py| {
        let module = PyModule::new(py, "preview").unwrap();
        sql_func::register(&module).unwrap();
        let abs = module.getattr("_sqlfunc").unwrap().getattr("ABS").unwrap();
        let types = ScalarTypes::new(py).unwrap();
        let cx = context(usize::MAX);
        let template = Template::compile(b"SELECT %s".to_vec(), cx.codec, false, false).unwrap();
        let budget = budget();
        for fail in [false, true] {
            let leaf = py
                .eval(if fail { c"chr(0xd800)" } else { c"1.25" }, None, None)
                .unwrap();
            let nested = abs.call1((abs.call1((leaf,)).unwrap(),)).unwrap();
            let mut dictionary = None;
            let mut visit = Visit::new(
                &mut dictionary,
                &types,
                &cx,
                &budget,
                Default::default(),
                false,
                None,
            );
            let mut preview = DisplaySink::new(&template, 1, 64, py, &budget).unwrap();
            assert!(!visit.prepared_preview());
            let result = visit.native_python(&nested, &mut preview, None);
            assert_eq!(result.is_err(), fail, "{result:?}");
            assert_eq!(visit.preview_operand_depth, 2);
            assert!(!visit.prepared_preview());
            if fail {
                assert!(
                    result
                        .unwrap_err()
                        .is_instance_of::<pyo3::exceptions::PyUnicodeEncodeError>(py)
                );
            } else {
                assert_eq!(preview.finish().unwrap().0, b"\x03SELECT ABS(ABS(1.25e0))");
            }
        }
    });
}

#[test]
fn json_parameter_budget_tracks_compact_and_streamed_header_bytes() {
    use crate::target::json::Json;
    use crate::target::mysql::json;
    Python::initialize();
    Python::attach(|py| {
        let types = ScalarTypes::new(py).unwrap();
        let budget = budget();
        let cx = context(usize::MAX);
        let template = Template::compile(b"SELECT %s".to_vec(), cx.codec, false, false).unwrap();
        for size in [250usize, 251, 4096, 65535, 65536, 262143, 262144, 262145] {
            let content = "x".repeat(size - 2);
            let wrapped = py
                .get_type::<Json>()
                .call1((&content,))
                .unwrap()
                .cast_into::<Json>()
                .unwrap();
            let header = match size {
                250 => vec![250],
                251..=65535 => vec![252, size as u8, (size >> 8) as u8],
                65536..=262144 => vec![253, size as u8, (size >> 8) as u8, (size >> 16) as u8],
                _ => vec![254, 1, 0, 4, 0, 0, 0, 0, 0],
            };
            let exact = 14 + header.len() + size;
            let mut native = Parameters::new(0, 1, exact).unwrap();
            json::write(&wrapped, &types, &mut native, &cx, Some(&budget)).unwrap();
            let payload = native.finish().unwrap();
            assert_eq!(payload.len(), exact);
            assert_eq!(&payload[14..14 + header.len()], &header);
            assert_eq!(
                &payload[14 + header.len()..],
                format!("\"{content}\"").as_bytes()
            );

            let mut display = DisplaySink::new(&template, 1, exact, py, &budget).unwrap();
            json::write(&wrapped, &types, &mut display, &cx, Some(&budget)).unwrap();
            assert_eq!(
                display.finish().unwrap().0,
                format!("\x03SELECT '\\\"{content}\\\"'").as_bytes()
            );
            let mut short = Parameters::new(0, 1, exact - 1).unwrap();
            let mut preview = DisplaySink::new(&template, 1, exact - 1, py, &budget).unwrap();
            for sink in [&mut short as &mut dyn ParameterSink, &mut preview] {
                let error = json::write(&wrapped, &types, sink, &cx, Some(&budget)).unwrap_err();
                assert_eq!(
                    error
                        .value(py)
                        .getattr("code")
                        .unwrap()
                        .extract::<u32>()
                        .unwrap(),
                    65538
                );
            }
            json::write(
                &wrapped,
                &types,
                &mut DiscardValue,
                &context(1),
                Some(&budget),
            )
            .unwrap();
        }
    });
}

#[test]
fn call_preserves_conversion_order_and_stops_at_the_first_invalid_out() {
    use crate::target::mysql::custom_escape::CustomEscape;
    Python::initialize();
    Python::attach(|py| {
        let globals = PyDict::new(py);
        globals
            .set_item("CustomEscape", py.get_type::<CustomEscape>())
            .unwrap();
        py.run(
            c"
calls = []
def convert(value):
    calls.append(value)
    return str(value)
a = CustomEscape(11, convert)
b = CustomEscape(22, convert)
",
            Some(&globals),
            None,
        )
        .unwrap();
        for (args, modes, expected, initialized) in [
            (c"(a,b)", c"['IN','IN']", vec![11, 22], false),
            (c"(a,None,b)", c"['IN','OUT','INOUT']", vec![11, 22], true),
            (c"(a,0,b)", c"['IN','OUT','INOUT']", vec![11], false),
        ] {
            let values = py.eval(args, Some(&globals), None).unwrap();
            let directions = py.eval(modes, None, None).unwrap();
            let result = call(py, Some(&values), Some(&directions), PlanMode::Text, 4096);
            if expected.len() == 1 {
                assert!(result.err().unwrap().is_instance_of::<PyValueError>(py));
            } else {
                let plan = result.unwrap();
                if !initialized {
                    assert!(plan.initialize.is_none());
                    assert_eq!(plan.call.bytes, b"\x03CALL `adjust`(11,22)");
                } else {
                    assert!(plan.initialize.unwrap().ends_with(b"=22"));
                }
            }
            assert_eq!(
                py.eval(c"calls", Some(&globals), None)
                    .unwrap()
                    .extract::<Vec<i32>>()
                    .unwrap(),
                expected
            );
            py.run(c"calls.clear()", Some(&globals), None).unwrap();
        }
    });
}

#[test]
fn resumed_unicode_rows_charge_only_trimmed_content() -> PyResult<()> {
    Python::initialize();
    Python::attach(|py| {
        let globals = PyDict::new(py);
        globals.set_item("np", PyModule::import(py, "numpy")?)?;
        let source = py.eval(
            c"np.array(['x', 'a'*5000], dtype='U65536')",
            Some(&globals),
            None,
        )?;
        let types = ScalarTypes::new(py)?;
        let budget = budget();
        let mut rows = Rows::new(&source, true, true, &types, &budget)?;
        for size in [1, 5000] {
            rows = rows.suspend()?.resume(py, &types, &budget)?;
            let header = if size == 1 { 1 } else { 9 };
            let limit = 14 + header + size;
            let mut native = Parameters::new(0, 1, limit).unwrap();
            rows.next(&types, &budget)?.unwrap().write_parameters(
                &types,
                &context(limit),
                &budget,
                &mut native,
            )?;
            let request = native.finish().unwrap();
            assert_eq!(request.len(), limit);
            if size == 1 {
                assert_eq!(&request[14..], b"\x01x");
            } else {
                assert_eq!(request[14], 254);
                assert_eq!(&request[15..23], &5000u64.to_le_bytes());
                assert_eq!(&request[23..], vec![b'a'; 5000]);
            }
        }
        assert_eq!(rows.remaining(), 0);
        Ok(())
    })
}

#[test]
fn prepared_json_stops_before_adapting_a_later_datetime() -> PyResult<()> {
    use crate::target::json::Json;
    use crate::target::mysql::json;
    Python::initialize();
    Python::attach(|py| {
        let globals = PyDict::new(py);
        globals.set_item("JSON", py.get_type::<Json>())?;
        py.run(
            c"
from datetime import datetime, tzinfo, timedelta
calls = []
class Zone(tzinfo):
    def utcoffset(self, dt):
        calls.append(1)
        return timedelta(0)
later = datetime(2026, 1, 1, tzinfo=Zone())
",
            Some(&globals),
            None,
        )?;
        let types = ScalarTypes::new(py)?;
        let budget = budget();
        let cx = context(usize::MAX);
        let template = Template::compile(b"SELECT %s".to_vec(), cx.codec, false, false).unwrap();
        for (size, header) in [(200, 1), (4096, 3), (262144, 4), (262145, 9)] {
            // Array brackets plus the two quotes occupy four bytes.
            globals.set_item("count", size - 4)?;
            let wrapped = py
                .eval(c"JSON(['x'*count, later])", Some(&globals), None)?
                .cast_into::<Json>()?;
            let limit = 14 + size + header - 1;
            let mut native = Parameters::new(0, 1, limit).unwrap();
            let mut display = DisplaySink::new(&template, 1, limit, py, &budget).unwrap();
            for destination in [&mut native as &mut dyn ParameterSink, &mut display] {
                let error =
                    json::write(&wrapped, &types, destination, &cx, Some(&budget)).unwrap_err();
                assert_eq!(error.value(py).getattr("code")?.extract::<u32>()?, 65538);
                assert_eq!(
                    py.eval(c"len(calls)", Some(&globals), None)?
                        .extract::<usize>()?,
                    0
                );
            }
        }
        for (expression, charset, limit, fits) in [
            (c"JSON(later)", "utf8mb4", 14, false),
            // The comma and shortest value cross the compact header boundary.
            (
                c"JSON(['x'*262139, later])",
                "utf8mb4",
                14 + 4 + 262145,
                false,
            ),
            (c"JSON(0)", "utf8mb4", 16, true),
            (c"JSON(['a'*2031, later])", "utf8mb4", 2052, false),
            (c"JSON(['a'*2031])", "utf8mb4", 2052, true),
            (c"JSON(['a'*2029, 0])", "utf8mb4", 2052, true),
            (c"JSON({'a'*2030: later})", "utf8mb4", 2052, false),
            (c"JSON({'a'*2029: 0})", "utf8mb4", 2052, true),
            (
                c"JSON(['a'*750 + '🙂' + '日'*800, later])",
                "sjis",
                2048,
                false,
            ),
            (c"JSON('ｶ'*3000)", "sjis", 2048, false),
            (c"JSON('ｶ'*3000)", "sjis", 3025, true),
            (c"JSON({'ｶ'*3000: 0})", "sjis", 2048, false),
        ] {
            let wrapped = py
                .eval(expression, Some(&globals), None)?
                .cast_into::<Json>()?;
            let mut cx = context(limit);
            cx.codec = Codec::new(resolve(Some(charset), None).unwrap().charset);
            let template =
                Template::compile(b"SELECT %s".to_vec(), cx.codec, false, false).unwrap();
            let mut native = Parameters::new(0, 1, limit).unwrap();
            let mut display = DisplaySink::new(&template, 1, limit, py, &budget).unwrap();
            for destination in [&mut native as &mut dyn ParameterSink, &mut display] {
                let result = json::write(&wrapped, &types, destination, &cx, Some(&budget));
                if fits {
                    result?;
                } else {
                    let error = result.unwrap_err();
                    assert_eq!(error.value(py).getattr("code")?.extract::<u32>()?, 65538);
                    assert!(
                        error.to_string().contains(&format!("{limit}-byte limit")),
                        "{error}"
                    );
                }
                assert_eq!(
                    py.eval(c"len(calls)", Some(&globals), None)?
                        .extract::<usize>()?,
                    0
                );
            }
            if fits {
                assert_eq!(native.finish().unwrap().len(), limit);
            }
        }
        let mut sjis = context(4096);
        sjis.codec = Codec::new(resolve(Some("sjis"), None).unwrap().charset);
        let wrapped = py
            .eval(
                c"JSON(['a'*750 + '🙂' + '日'*800, later])",
                Some(&globals),
                None,
            )?
            .cast_into::<Json>()?;
        let mut native = Parameters::new(0, 1, 4096).unwrap();
        let mut display = DisplaySink::new(&template, 1, 4096, py, &budget).unwrap();
        for destination in [&mut native as &mut dyn ParameterSink, &mut display] {
            let error =
                json::write(&wrapped, &types, destination, &sjis, Some(&budget)).unwrap_err();
            assert!(error.is_instance_of::<pyo3::exceptions::PyUnicodeEncodeError>(py));
            assert_eq!(error.value(py).getattr("start")?.extract::<usize>()?, 752);
            let document = error.value(py).getattr("object")?.extract::<String>()?;
            assert!(document.ends_with(']') && document.contains("2026-01-01"));
            assert_eq!(
                py.eval(c"len(calls)", Some(&globals), None)?
                    .extract::<usize>()?,
                1
            );
            py.run(c"calls.clear()", Some(&globals), None)?;
        }
        let wrapped = py
            .eval(c"JSON([later])", Some(&globals), None)?
            .cast_into::<Json>()?;
        let mut native = Parameters::new(0, 1, 128).unwrap();
        json::write(&wrapped, &types, &mut native, &cx, Some(&budget))?;
        assert_eq!(
            py.eval(c"len(calls)", Some(&globals), None)?
                .extract::<usize>()?,
            1
        );
        Ok(())
    })
}
