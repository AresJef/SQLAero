//! Check that reentrant Python work cannot change a planned row's positions.

use super::{PlanMode, Rows, call::NativeCall};
use crate::control::{Checkpoint, Control};
use crate::input::ScalarTypes;
use pyo3::exceptions::{PyIndexError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyList, PyString};
use sqlaero_core::bind::{Context, template::Compiler};
use sqlaero_core::charset::{codec::Codec, resolve};
use std::cell::Cell;

const SEVEN: &[u8] = &[
    23, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 1, 8, 0, 7, 0, 0, 0, 0, 0, 0, 0,
];

#[derive(Clone, Copy)]
enum Change {
    Grow,
    Clear,
}

#[derive(Default)]
struct Checkpoints<'a, 'py> {
    count: Cell<usize>,
    change: Option<(usize, &'a Bound<'py, PyList>, Change)>,
}

impl Checkpoint for Checkpoints<'_, '_> {
    fn checkpoint(&self, _py: Python<'_>) -> PyResult<()> {
        let count = self.count.get() + 1;
        self.count.set(count);
        if let Some((step, list, change)) = self.change
            && count == step
        {
            match change {
                Change::Grow => list.append(8)?,
                Change::Clear => {
                    list.call_method0("clear")?;
                }
            }
        }
        Ok(())
    }
}

fn context() -> Context {
    Context {
        codec: Codec::new(resolve(None, None).unwrap().charset),
        no_backslash_escapes: false,
        vector_supported: false,
        ansi_quotes: false,
        utc_confirmed: true,
        limit: 4096,
    }
}

fn assert_missing_first_position(py: Python<'_>, error: PyErr) {
    assert!(error.is_instance_of::<PyIndexError>(py), "{error}");
    let notes: Vec<String> = error
        .value(py)
        .getattr("__notes__")
        .unwrap()
        .extract()
        .unwrap();
    assert!(
        notes
            .iter()
            .any(|note| note == "while binding args[0]; current request was not sent"),
        "{notes:?}"
    );
}

#[test]
fn prepared_parameters_keep_validated_list_width() {
    Python::initialize();
    Python::attach(|py| {
        let types = ScalarTypes::new(py).unwrap();
        let context = context();
        let budget = Control::unlimited();
        let mut compiler =
            Compiler::for_prepared(b"SELECT %s".to_vec(), context.codec, false, false);
        let template = loop {
            if let Some(template) = compiler.advance().unwrap() {
                break template;
            }
        };
        for native in [true, false] {
            let encode = |args: &Bound<'_, PyAny>, control: &dyn Checkpoint| {
                let mut rows = Rows::new(args, false, true, &types, &budget).unwrap();
                let row = rows.next(&types, &budget).unwrap().unwrap();
                if native {
                    row.native_parameters(&template, 1, &types, &context, control)
                } else {
                    row.display_parameters(&template, &types, &context, control)
                }
            };
            let expected = if native { SEVEN } else { b"\x03SELECT 7" };
            for expression in [
                c"[7]",
                c"(7,)",
                c"__import__('numpy').array([7], dtype='int64')",
            ] {
                let args = py.eval(expression, None, None).unwrap();
                assert_eq!(encode(&args, &budget).unwrap(), expected);
            }

            for change in [Change::Grow, Change::Clear] {
                let list = PyList::new(py, [7]).unwrap();
                let control = Checkpoints {
                    change: Some((1, &list, change)),
                    ..Checkpoints::default()
                };
                let result = encode(list.as_any(), &control);
                match change {
                    Change::Grow => {
                        assert_eq!(list.len(), 2);
                        assert_eq!(result.unwrap(), expected);
                    }
                    Change::Clear => {
                        assert!(list.is_empty());
                        assert_missing_first_position(py, result.unwrap_err());
                    }
                }
            }
        }
    });
}

#[test]
fn call_keeps_list_width_used_for_direction_validation() {
    Python::initialize();
    Python::attach(|py| {
        let types = ScalarTypes::new(py).unwrap();
        let context = context();
        let name = PyString::new(py, "example");
        let modes = py.eval(c"('IN',)", None, None).unwrap();
        let invalid = py.eval(c"('invalid',)", None, None).unwrap();

        for mode in [PlanMode::PreparedNative, PlanMode::Text] {
            let encode = |args: &Bound<'_, PyAny>,
                          directions: &Bound<'_, PyAny>,
                          control: &dyn Checkpoint| {
                NativeCall::new(
                    &name,
                    Some(args),
                    None,
                    super::call::FrozenModes::parse(
                        py,
                        Some(directions),
                        mode == PlanMode::PreparedNative,
                        control,
                    )?,
                    "_sqlaero_call_7_",
                    mode,
                    &types,
                    &context,
                    false,
                    control,
                )
            };
            let assert_request = |call: NativeCall| {
                assert_eq!(call.directions.len(), 1);
                if mode == PlanMode::PreparedNative {
                    assert_eq!(call.call.bytes, SEVEN);
                    let prepared = call.call.prepared.unwrap();
                    assert_eq!(prepared.parameters, 1);
                    assert_eq!(prepared.request.as_slice(), b"\x16CALL `example`(?)");
                } else {
                    assert_eq!(call.call.bytes, b"\x03CALL `example`(7)");
                }
            };
            for expression in [
                c"[7]",
                c"(7,)",
                c"__import__('numpy').array([7], dtype='int64')",
            ] {
                let args = py.eval(expression, None, None).unwrap();
                assert_request(encode(&args, &modes, &Control::unlimited()).unwrap());
            }

            let list = PyList::new(py, [7]).unwrap();
            let error = encode(list.as_any(), &invalid, &Control::unlimited())
                .err()
                .unwrap();
            assert!(error.is_instance_of::<PyValueError>(py), "{error}");
            assert!(error.to_string().contains("parameter_modes[0] must be IN"));
            // A mismatched frozen count stops exactly at the width boundary.
            // Mutate at the next checkpoint on an otherwise identical input.
            let baseline = Checkpoints::default();
            let extra = py.eval(c"('IN','IN')", None, None).unwrap();
            let error = encode(list.as_any(), &extra, &baseline).err().unwrap();
            assert!(error.is_instance_of::<PyValueError>(py));
            let direction_checkpoint = baseline.count.get() + 1;

            for change in [Change::Grow, Change::Clear] {
                let list = PyList::new(py, [7]).unwrap();
                let control = Checkpoints {
                    change: Some((direction_checkpoint, &list, change)),
                    ..Checkpoints::default()
                };
                let result = encode(list.as_any(), &modes, &control);
                match change {
                    Change::Grow => {
                        assert_eq!(list.len(), 2);
                        assert_request(result.unwrap());
                    }
                    Change::Clear => {
                        assert!(list.is_empty());
                        assert_missing_first_position(py, result.err().unwrap());
                    }
                }
            }
        }
    });
}
