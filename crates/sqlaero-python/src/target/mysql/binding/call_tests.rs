//! Expected CALL bytes come from the approved contract, not from the planner.

use super::*;
use pyo3::types::{PyDict, PyList, PyModule, PyTuple};
use sqlaero_core::charset::{codec::Codec, resolve};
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
        modes,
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
        let modes = py.eval(c"('in','OuT','InOuT')", None, None).unwrap();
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
        let cases = [c"'OUT'", c"iter(['OUT'])", c"type('L',(list,),{'__iter__':lambda s:(_ for _ in ()).throw(AssertionError())})(['OUT'])", c"[1]", c"[' OUT']", c"['OUTPUT']", c"[]", c"['IN','OUT']"];
        for source in cases {
            let modes = py.eval(source, None, None).unwrap();
            assert!(
                call(py, Some(&args), Some(&modes), PlanMode::Text, 4096).is_err(),
                "{source:?}"
            );
        }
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
            None,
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
                None,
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
