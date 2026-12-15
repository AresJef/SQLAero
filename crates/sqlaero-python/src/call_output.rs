//! Local, independently owned managed-CALL outputs and atomic Python caching.

use crate::{errors, output, providers, reader, types::OutputTypes};
use pyo3::class::{PyTraverseError, PyVisit};
use pyo3::prelude::*;
use sqlaero_core::error::ClientErrorCode;
use sqlaero_core::memory::{Buffer, Reservation};
use sqlaero_core::result::{
    decode::{Kind, Options, Plan},
    text::RowBatch,
};
use std::mem::size_of;
use std::sync::{Arc, OnceLock};

struct Native {
    rows: Arc<RowBatch>,
    plans: Buffer<Plan>,
    _owner: Reservation,
}

/// One confirmed output row, never the Connection or public result sequence.
/// The owner can survive Cursor changes/close and retains no input parameters.
pub(crate) struct Snapshot {
    // Output reserves the inline snapshot even for an empty mapping. Only
    // confirmed rows need a separately charged allocation for decode state.
    native: Option<Box<Native>>,
    types: Py<OutputTypes>,
    cache: OnceLock<Py<PyAny>>,
}

// Translate only the provider's two known missing-capability markers. Import
// hooks and dtype constructors may raise unrelated NotImplementedError values.
pub(crate) fn numpy_vector_api(
    py: Python<'_>,
    context: &str,
) -> PyResult<providers::NumpyVectorApi> {
    use pyo3::exceptions::PyNotImplementedError;
    use pyo3::types::{PyString, PyTuple};
    let error = match providers::load_numpy_vector(py) {
        Err(error)
            if error
                .value(py)
                .is_exact_instance_of::<PyNotImplementedError>() =>
        {
            error
        }
        result => return result,
    };
    let args = error
        .value(py)
        .getattr(PyString::from_bytes(py, b"args")?)?;
    if let Ok(args) = args.cast_exact::<PyTuple>()
        && args.len() == 2
        && let Ok(package) = args.get_item(0)?.cast_into_exact::<PyString>()
        && let Ok(api) = args.get_item(1)?.cast_into_exact::<PyString>()
        && package == "numpy"
    {
        let requirement = if api == "frombuffer" || api == "dtype" {
            "with callable frombuffer and dtype APIs"
        } else if api == ">=1.26.0" {
            ">= 1.26.0"
        } else {
            return Err(error);
        };
        return Err(errors::client_format(
            py,
            ClientErrorCode::OutputUnsupported,
            format_args!("{context} requires NumPy {requirement}"),
        ));
    }
    Err(error)
}

impl Snapshot {
    /// Confirmed absence of OUT/INOUT differs from an unready outer Option.
    pub(crate) fn empty(types: Py<OutputTypes>) -> Self {
        Self {
            native: None,
            types,
            cache: OnceLock::new(),
        }
    }

    /// Freeze the actual one-row output and its operation-time decode policy.
    /// The managed executor validates completion before handing over this row.
    pub(crate) fn new(
        py: Python<'_>,
        rows: Arc<RowBatch>,
        indices: &[usize],
        options: Options,
        types: Py<OutputTypes>,
    ) -> PyResult<Self> {
        if rows.row_count != 1
            || rows.columns.len() != indices.len()
            || rows.fields.len() != indices.len()
            || indices.windows(2).any(|pair| pair[0] >= pair[1])
        {
            return Err(errors::client(
                py,
                ClientErrorCode::InternalState,
                "managed CALL outputs require one complete row and ordered original argument positions",
            ));
        }
        let owner = rows
            .scope()
            .charge(size_of::<Native>())
            .map_err(|error| output::memory(py, error))?;
        let plans = reader::build_column_plans(py, &rows.columns, options)?;
        Ok(Self {
            native: Some(crate::py_util::boxed(
                py,
                Native {
                    rows,
                    plans,
                    _owner: owner,
                },
            )?),
            types,
            cache: OnceLock::new(),
        })
    }

    /// Decode locally and publish only a complete read-only mapping. A failed
    /// conversion leaves the native owner intact and never saves the exception.
    /// The caller holds its local Cursor operation permit during an uncached
    /// read; this also rejects callbacks recursively accessing the same getter.
    pub(crate) fn get<'py>(
        &self,
        py: Python<'py>,
        indices: &[usize],
    ) -> PyResult<Bound<'py, PyAny>> {
        let value = crate::py_util::once_try_init(&self.cache, || {
            py.check_signals()?;
            let dictionary = if let Some(native) = &self.native {
                let keys = crate::py_util::tuple_from_values(
                    py,
                    indices.iter().enumerate().map(|(column, position)| {
                        if column.is_multiple_of(64) {
                            py.check_signals()?;
                        }
                        crate::py_util::python_index(py, *position)
                    }),
                )?;
                let saved = self.types.bind(py).get();
                let local;
                let types = if saved.numpy_vector().is_none()
                    && native
                        .plans
                        .iter()
                        .any(|plan| matches!(plan.kind, Kind::Vector))
                {
                    let api = numpy_vector_api(py, "CALL VECTOR output")?;
                    local = Py::new(py, saved.with_numpy_vector(py, api))?;
                    &local
                } else {
                    &self.types
                };
                reader::Reader::snapshot_dict(py, &native.rows, &native.plans, types, &keys)
                    .inspect_err(|error| {
                        errors::note(
                            py,
                            error,
                            "while decoding confirmed CALL output parameters; native outputs remain available",
                        );
                    })?
            } else {
                errors::dictionary(py)?
            };
            // SAFETY: this attached constructor owns a reference to the exact dict.
            // The dict is private and never mutated after its proxy is published.
            // NULL preserves the actual Python allocation exception.
            let mapping = unsafe {
                Bound::<PyAny>::from_owned_ptr_or_err(
                    py,
                    pyo3::ffi::PyDictProxy_New(dictionary.as_ptr()),
                )?
            };
            py.check_signals()?;
            Ok(mapping.unbind())
        })?;
        Ok(value.clone_ref(py).into_bound(py))
    }

    /// A cache hit needs no Cursor operation permit or network ownership.
    pub(crate) fn cached<'py>(&self, py: Python<'py>) -> Option<Bound<'py, PyAny>> {
        self.cache
            .get()
            .map(|value| value.clone_ref(py).into_bound(py))
    }

    /// The outer Cursor visits this snapshot while it owns its native handle.
    pub(crate) fn traverse(&self, visit: &PyVisit<'_>) -> Result<(), PyTraverseError> {
        visit.call(&self.types)?;
        if let Some(value) = self.cache.get() {
            visit.call(value)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pyo3::exceptions::{PyKeyboardInterrupt, PyMemoryError, PyRuntimeError, PyTypeError};
    use pyo3::types::{PyDict, PyTuple};
    use sqlaero_core::memory::{Pool, Scope};
    use sqlaero_core::protocol::CapabilityFlags;
    use sqlaero_core::result::{
        text::{Receiver, Response},
        value::RowEncoding,
    };

    fn assert_gil_mode(py: Python<'_>) {
        let enabled = if py.version_info() >= (3, 13) {
            py.import("sys")
                .unwrap()
                .call_method0("_is_gil_enabled")
                .unwrap()
                .extract::<bool>()
                .unwrap()
        } else {
            // CPython 3.12 always has the GIL and lacks the runtime probe.
            true
        };
        assert_eq!(enabled, !cfg!(Py_GIL_DISABLED));
    }

    struct RestoreDecimal<'py> {
        module: Bound<'py, PyModule>,
        original: Bound<'py, PyAny>,
    }

    impl Drop for RestoreDecimal<'_> {
        fn drop(&mut self) {
            self.module.setattr("Decimal", &self.original).unwrap();
        }
    }

    #[test]
    fn decimal_is_restored_during_unwind() {
        Python::initialize();
        Python::attach(|py| {
            let module = PyModule::new(py, "decimal_probe").unwrap();
            let original = py.import("decimal").unwrap().getattr("Decimal").unwrap();
            module.setattr("Decimal", &original).unwrap();
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _restore = RestoreDecimal {
                    module: module.clone(),
                    original: original.clone(),
                };
                module.setattr("Decimal", py.None()).unwrap();
                panic!("interrupted type capture");
            }));
            assert_eq!(
                result.unwrap_err().downcast_ref::<&str>(),
                Some(&"interrupted type capture")
            );
            assert!(module.getattr("Decimal").unwrap().is(&original));
        });
    }

    fn types(py: Python<'_>) -> Py<OutputTypes> {
        assert_gil_mode(py);
        let decimal = py.import("decimal").unwrap().getattr("Decimal").unwrap();
        Py::new(py, OutputTypes::new(decimal.cast_into().unwrap().unbind())).unwrap()
    }

    fn rows(encoding: RowEncoding, columns: &[(u8, u16)], data: &[&[u8]]) -> Arc<RowBatch> {
        let scope = Scope::new(Pool::new(usize::MAX), 1024 * 1024).unwrap();
        let mut receiver = Receiver::with_encoding(
            CapabilityFlags::CLIENT_PROTOCOL_41 | CapabilityFlags::CLIENT_DEPRECATE_EOF,
            scope,
            false,
            encoding,
        )
        .unwrap();
        receiver.push(&[columns.len() as u8]).unwrap();
        for (code, collation) in columns {
            let mut packet = b"\x03def\x00\x00\x00\x01v\x01v\x0c".to_vec();
            packet.extend_from_slice(&collation.to_le_bytes());
            packet.extend_from_slice(&255_u32.to_le_bytes());
            packet.extend_from_slice(&[*code, 0, 0, 2, 0, 0]);
            receiver.push(&packet).unwrap();
        }
        for packet in data {
            receiver.push(packet).unwrap();
        }
        match receiver.push(b"\xfe\x00\x00\x02\x00\x00\x00").unwrap() {
            Some(Response::Rows(rows)) => Arc::new(rows.rows),
            _ => panic!("fixture must produce completed row storage"),
        }
    }

    fn snapshot(
        py: Python<'_>,
        rows: Arc<RowBatch>,
        positions: &[usize],
        options: Options,
    ) -> Snapshot {
        Snapshot::new(py, rows, positions, options, types(py)).unwrap()
    }

    #[test]
    fn private_vector_import_is_lazy_and_retryable() -> PyResult<()> {
        Python::initialize();
        Python::attach(|py| {
            let options = Options {
                decode_vector: true,
                ..Options::default()
            };
            let vector = snapshot(
                py,
                rows(RowEncoding::Text, &[(242, 63)], &[b"\x04\x00\x00\x80\x3f"]),
                &[1],
                options,
            );
            let ordinary = snapshot(
                py,
                rows(RowEncoding::Text, &[(3, 63)], &[b"\x017"]),
                &[1],
                options,
            );
            let numpy = py.import("numpy")?;
            let modules = py.import("sys")?.getattr("modules")?;
            let incomplete = PyModule::new(py, "numpy")?;
            modules.set_item("numpy", py.None())?;
            let number = ordinary.get(py, &[1]);
            let missing = vector.get(py, &[1]);
            modules.set_item("numpy", &numpy)?;
            assert_eq!(number?.get_item(1)?.extract::<i32>()?, 7);
            let error = missing.unwrap_err();
            assert!(error.is_instance_of::<pyo3::exceptions::PyModuleNotFoundError>(py));
            assert!(error.to_string().contains("pip install 'sqlaero[vector]'"));
            assert!(vector.cached(py).is_none() && vector.native.is_some());
            for (version, expected) in [
                (None, "CALL VECTOR output requires NumPy >= 1.26.0"),
                (
                    Some("1.25.2"),
                    "CALL VECTOR output requires NumPy >= 1.26.0",
                ),
                (
                    Some("1.26.0"),
                    "CALL VECTOR output requires NumPy with callable frombuffer and dtype APIs",
                ),
            ] {
                if let Some(version) = version {
                    incomplete.setattr("__version__", version)?;
                }
                modules.set_item("numpy", &incomplete)?;
                let unsupported = vector.get(py, &[1]);
                modules.set_item("numpy", &numpy)?;
                let error = unsupported.unwrap_err();
                assert_eq!(
                    error.value(py).getattr("code")?.extract::<u32>()?,
                    ClientErrorCode::OutputUnsupported as u32
                );
                assert_eq!(
                    error.value(py).getattr("message")?.extract::<String>()?,
                    expected
                );
                assert!(vector.cached(py).is_none() && vector.native.is_some());
            }
            let broken = PyModule::new(py, "numpy")?;
            broken.add("__version__", "1.26.0")?;
            py.run(
                c"
failure = NotImplementedError('provider error')
frombuffer = bytes
def dtype(name):
    raise failure
",
                Some(&broken.dict()),
                None,
            )?;
            for failure in [
                broken.getattr("failure")?,
                py.get_type::<pyo3::exceptions::PyNotImplementedError>()
                    .call1(("numpy", ">=1.25.0"))?,
            ] {
                broken.setattr("failure", &failure)?;
                modules.set_item("numpy", &broken)?;
                let failed = vector.get(py, &[1]);
                modules.set_item("numpy", &numpy)?;
                assert!(failed.unwrap_err().value(py).is(&failure));
                assert!(vector.cached(py).is_none() && vector.native.is_some());
            }
            let mapping = vector.get(py, &[1])?;
            assert_eq!(mapping.get_item(1)?.get_item(0)?.extract::<f32>()?, 1.0);
            assert!(mapping.is(vector.get(py, &[1])?));
            assert!(vector.types.bind(py).get().numpy_vector().is_none());
            Ok(())
        })
    }

    #[test]
    fn empty_output_needs_only_its_reserved_owner() -> PyResult<()> {
        Python::initialize();
        Python::attach(|py| {
            let pool = Pool::new(65536);
            let output =
                crate::call::Output::new(py, &[], Options::default(), Arc::clone(&pool), 65536)?;
            let types = types(py);
            let reserved = pool.used();
            assert!(output.get(py, &types)?.is_none());
            output.finish();
            let mapping = output.get(py, &types)?;
            assert!(mapping.is(output.get(py, &types)?));
            assert_eq!(pool.used(), reserved);
            drop(output);
            assert_eq!(pool.used(), 0);
            assert_eq!(mapping.len()?, 0);
            Ok(())
        })
    }

    #[test]
    fn confirmed_empty_is_readonly_and_cached() {
        Python::initialize();
        Python::attach(|py| {
            let snapshot = Snapshot::empty(types(py));
            assert!(snapshot.cached(py).is_none());
            let mapping = snapshot.get(py, &[]).unwrap();
            assert_eq!(mapping.len().unwrap(), 0);
            assert!(mapping.is(snapshot.get(py, &[]).unwrap()));
            assert!(
                mapping
                    .set_item(1, 2)
                    .unwrap_err()
                    .is_instance_of::<PyTypeError>(py)
            );
        });
    }

    #[test]
    fn real_fields_original_positions_and_values_outlive_native_rows() {
        Python::initialize();
        Python::attach(|py| {
            let rows = rows(
                RowEncoding::Text,
                &[(3, 63), (246, 63), (245, 255)],
                &[b"\x017\x0512.50\x07{\"v\":1}"],
            );
            let weak = Arc::downgrade(&rows);
            let snapshot = snapshot(
                py,
                rows,
                &[1, 4, 7],
                Options {
                    decode_geometry: false,
                    decode_vector: false,
                    decode_json: true,
                    ..Options::default()
                },
            );
            let mapping = snapshot.get(py, &[1, 4, 7]).unwrap();
            assert_eq!(mapping.get_item(1).unwrap().extract::<i64>().unwrap(), 7);
            assert_eq!(
                mapping
                    .get_item(4)
                    .unwrap()
                    .str()
                    .unwrap()
                    .to_str()
                    .unwrap(),
                "12.50"
            );
            let json = mapping.get_item(7).unwrap();
            assert_eq!(json.get_item("v").unwrap().extract::<i64>().unwrap(), 1);
            json.set_item("v", 9).unwrap();
            assert!(mapping.is(snapshot.get(py, &[1, 4, 7]).unwrap()));
            assert!(
                mapping
                    .set_item(4, 99)
                    .unwrap_err()
                    .is_instance_of::<PyTypeError>(py)
            );
            let keys = mapping.call_method0("keys").unwrap();
            let keys = py.get_type::<PyTuple>().call1((keys,)).unwrap();
            assert_eq!(keys.extract::<Vec<usize>>().unwrap(), [1, 4, 7]);
            drop(snapshot);
            assert!(weak.upgrade().is_none());
            assert_eq!(json.get_item("v").unwrap().extract::<i64>().unwrap(), 9);
            assert_eq!(mapping.get_item(1).unwrap().extract::<i64>().unwrap(), 7);
        });
    }

    #[test]
    fn binary_null_and_frozen_options_use_the_common_decoder() {
        Python::initialize();
        Python::attach(|py| {
            let native = rows(
                RowEncoding::Binary,
                &[(3, 63), (3, 63)],
                &[b"\x00\x08\x07\x00\x00\x00"],
            );
            let outputs = snapshot(py, native, &[2, 5], Options::default());
            let mapping = outputs.get(py, &[2, 5]).unwrap();
            assert_eq!(mapping.get_item(2).unwrap().extract::<i64>().unwrap(), 7);
            assert!(mapping.get_item(5).unwrap().is_none());
            let native = rows(RowEncoding::Text, &[(246, 63)], &[b"\x0512.50"]);
            let decimal = snapshot(py, Arc::clone(&native), &[3], Options::default());
            let float = snapshot(
                py,
                native,
                &[3],
                Options {
                    decode_geometry: false,
                    decode_vector: false,
                    use_decimal: false,
                    ..Options::default()
                },
            );
            assert_eq!(
                decimal
                    .get(py, &[3])
                    .unwrap()
                    .get_item(3)
                    .unwrap()
                    .str()
                    .unwrap()
                    .to_str()
                    .unwrap(),
                "12.50"
            );
            assert_eq!(
                float
                    .get(py, &[3])
                    .unwrap()
                    .get_item(3)
                    .unwrap()
                    .extract::<f64>()
                    .unwrap(),
                12.5
            );
        });
    }

    #[test]
    fn content_failure_does_not_publish_or_discard_native_values() {
        Python::initialize();
        Python::attach(|py| {
            let native = rows(RowEncoding::Text, &[(3, 63)], &[b"\x03bad"]);
            let snapshot = snapshot(py, native, &[4], Options::default());
            for _ in 0..2 {
                let error = snapshot.get(py, &[4]).unwrap_err();
                assert_eq!(
                    error
                        .value(py)
                        .getattr("code")
                        .unwrap()
                        .extract::<u32>()
                        .unwrap(),
                    ClientErrorCode::DecodeContent as u32
                );
                assert!(snapshot.cached(py).is_none());
                assert!(snapshot.native.as_ref().unwrap().rows.row(0).is_some());
            }
        });
    }

    #[test]
    fn constructor_rejects_inconsistent_row_shape_and_duplicate_positions() {
        Python::initialize();
        Python::attach(|py| {
            for (native, positions) in [
                (
                    rows(RowEncoding::Text, &[(3, 63)], &[b"\x017", b"\x018"]),
                    vec![1],
                ),
                (
                    rows(RowEncoding::Text, &[(3, 63), (3, 63)], &[b"\x017\x018"]),
                    vec![1, 1],
                ),
                (rows(RowEncoding::Text, &[(3, 63)], &[b"\x017"]), vec![1, 2]),
            ] {
                assert!(
                    Snapshot::new(
                        py,
                        Arc::clone(&native),
                        &positions,
                        Options::default(),
                        types(py)
                    )
                    .is_err()
                );
                assert!(native.row(0).is_some());
            }
        });
    }

    #[test]
    fn constructor_quota_failure_keeps_the_callers_native_owner_retryable() {
        Python::initialize();
        Python::attach(|py| {
            let native = rows(RowEncoding::Text, &[(3, 63)], &[b"\x017"]);
            let exhausted = native
                .scope()
                .charge(1024 * 1024 - native.scope().used())
                .unwrap();
            let result =
                Snapshot::new(py, Arc::clone(&native), &[3], Options::default(), types(py));
            let Err(error) = result else {
                panic!("full scope must reject the new owner");
            };
            assert_eq!(
                error
                    .value(py)
                    .getattr("code")
                    .unwrap()
                    .extract::<u32>()
                    .unwrap(),
                ClientErrorCode::ResourceLimit as u32
            );
            assert!(native.row(0).is_some());
            drop(exhausted);
            let outputs = snapshot(py, native, &[3], Options::default());
            assert_eq!(
                outputs
                    .get(py, &[3])
                    .unwrap()
                    .get_item(3)
                    .unwrap()
                    .extract::<i64>()
                    .unwrap(),
                7
            );
        });
    }

    // This helper exists only in the Rust unit-test binary, never in the
    // production module or its public/private Python registration table.
    #[pyclass(frozen)]
    struct Probe {
        snapshot: Snapshot,
    }
    #[pymethods]
    impl Probe {
        fn get<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
            self.snapshot.get(py, &[3])
        }

        fn __traverse__(&self, visit: PyVisit<'_>) -> Result<(), PyTraverseError> {
            self.snapshot.traverse(&visit)
        }
    }

    // Arm the allocator after normalizing the missing-API marker. This targets
    // its consumer independent of the provider's import and lookup allocations.
    #[pyfunction]
    fn missing_dtype(py: Python<'_>, _name: &Bound<'_, PyAny>) -> PyResult<()> {
        let marker = pyo3::exceptions::PyNotImplementedError::new_err(("numpy", "dtype"));
        let _ = marker.value(py);
        py.import("_testcapi")?
            .getattr("set_nomemory")?
            .call1((0, 1))?;
        Err(marker)
    }

    #[test]
    fn oom_vector_marker_lookup_keeps_snapshot_retryable() -> PyResult<()> {
        Python::initialize();
        Python::attach(|py| {
            let numpy = py.import("numpy")?;
            let modules = py.import("sys")?.getattr("modules")?;
            let incomplete = PyModule::new(py, "numpy")?;
            incomplete.add("__version__", "1.26.0")?;
            incomplete.setattr("frombuffer", numpy.getattr("frombuffer")?)?;
            let native = rows(RowEncoding::Text, &[(242, 63)], &[b"\x04\x00\x00\x80\x3f"]);
            let options = Options {
                decode_vector: true,
                ..Options::default()
            };
            let probe = Bound::new(
                py,
                Probe {
                    snapshot: snapshot(py, native, &[3], options),
                },
            )?;
            let operation = probe.getattr("get")?;
            // Warm up PyO3 exception types outside the allocation fault window.
            modules.set_item("numpy", &incomplete)?;
            let unsupported = operation.call0();
            modules.set_item("numpy", &numpy)?;
            let error = unsupported.unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("callable frombuffer and dtype APIs")
            );
            assert_eq!(
                error.value(py).getattr("code")?.extract::<u32>()?,
                ClientErrorCode::OutputUnsupported as u32
            );
            incomplete.setattr("dtype", wrap_pyfunction!(missing_dtype, py)?)?;
            let globals = PyDict::new(py);
            globals.set_item("operation", &operation)?;
            globals.set_item("incomplete", &incomplete)?;
            py.run(
                c"
import sys, _testcapi
stop = _testcapi.remove_mem_hooks
real = sys.modules['numpy']
sys.modules['numpy'] = incomplete
try:
    operation()
except BaseException as exc:
    failure = type(exc)
else:
    failure = None
finally:
    stop()
    sys.modules['numpy'] = real
assert failure is MemoryError, failure
",
                Some(&globals),
                None,
            )?;
            let saved = probe.borrow();
            assert!(saved.snapshot.cached(py).is_none() && saved.snapshot.native.is_some());
            drop(saved);
            let mapping = operation.call0()?;
            assert_eq!(mapping.get_item(3)?.get_item(0)?.extract::<f32>()?, 1.0);
            assert!(mapping.is(operation.call0()?));
            Ok(())
        })
    }

    #[test]
    fn cold_vector_allocation_failures_retry_the_same_snapshot() -> PyResult<()> {
        Python::initialize();
        Python::attach(|py| {
            let numpy = py.import("numpy")?;
            let incomplete = PyModule::new(py, "numpy")?;
            incomplete.add("__version__", "1.26.0")?;
            let no_dtype = PyModule::new(py, "numpy")?;
            no_dtype.add("__version__", "1.26.0")?;
            no_dtype.add("frombuffer", numpy.getattr("frombuffer")?)?;
            let modules = providers::module_dict(py);
            let faults = providers::AllocationProbe::new(py)?;
            let native = rows(RowEncoding::Text, &[(242, 63)], &[b"\x04\x00\x00\x80\x3f"]);
            let options = Options {
                decode_vector: true,
                ..Options::default()
            };
            // Initialize the driver's exception class before injecting faults.
            let expected = errors::client(py, ClientErrorCode::OutputUnsupported, "missing API");
            let unsupported = expected.get_type(py);
            for replacement in [None, Some(&incomplete), Some(&no_dtype)] {
                let mut failures = 0;
                let mut completed = 0;
                for offset in 0..64 {
                    let probe = Bound::new(
                        py,
                        Probe {
                            snapshot: snapshot(py, Arc::clone(&native), &[3], options),
                        },
                    )?;
                    let operation = probe.getattr("get")?;
                    if let Some(module) = replacement {
                        modules.set_item("numpy", module)?;
                    }
                    let (result, ignored) = faults.run(offset, || operation.call0())?;
                    modules.set_item("numpy", &numpy)?;
                    if ignored {
                        assert!(
                            result
                                .unwrap_err()
                                .is_instance_of::<pyo3::exceptions::PyImportError>(py)
                        );
                        assert!(probe.borrow().snapshot.cached(py).is_none());
                    } else if let Err(error) = result {
                        assert!(probe.borrow().snapshot.cached(py).is_none());
                        if error.is_instance_of::<PyMemoryError>(py) {
                            failures += 1;
                        } else {
                            assert!(
                                replacement.is_some() && error.get_type(py).is(&unsupported),
                                "offset {offset}: {error}"
                            );
                            assert_eq!(
                                error.value(py).getattr("code")?.extract::<u32>()?,
                                ClientErrorCode::OutputUnsupported as u32
                            );
                            completed += 1;
                        }
                    } else {
                        assert!(replacement.is_none());
                        completed += 1;
                    }
                    let mapping = operation.call0()?;
                    assert_eq!(mapping.get_item(3)?.get_item(0)?.extract::<f32>()?, 1.0);
                    assert!(mapping.is(operation.call0()?));
                }
                assert!(failures > 0 && completed > 0);
            }
            Ok(())
        })
    }

    #[test]
    fn bounded_python_allocation_failures_retry_the_same_native_snapshot() {
        Python::initialize();
        Python::attach(|py| {
            let capi = py.import("_testcapi").unwrap();
            let bounded = capi.getattr("call_with_nomemory").ok();
            let enable = capi.getattr("set_nomemory").unwrap();
            let disable = capi.getattr("remove_mem_hooks").unwrap();
            let native = rows(RowEncoding::Text, &[(246, 63)], &[b"\x0512.50"]);
            let mut failures = 0;
            for offset in 0..32 {
                let probe = Py::new(
                    py,
                    Probe {
                        snapshot: snapshot(py, Arc::clone(&native), &[3], Options::default()),
                    },
                )
                .unwrap();
                let operation = probe.bind(py).getattr("get").unwrap();
                let result = if let Some(bounded) = &bounded {
                    bounded.call1((offset, offset + 1, &operation))
                } else {
                    enable.call1((offset, offset + 1)).unwrap();
                    let result = operation.call0();
                    disable.call0().unwrap();
                    result
                };
                if let Err(error) = result {
                    assert!(error.is_instance_of::<PyMemoryError>(py), "{error}");
                    failures += 1;
                    assert!(probe.borrow(py).snapshot.cached(py).is_none());
                }
                let mapping = operation.call0().unwrap();
                assert_eq!(
                    mapping
                        .get_item(3)
                        .unwrap()
                        .str()
                        .unwrap()
                        .to_str()
                        .unwrap(),
                    "12.50"
                );
                assert!(mapping.is(operation.call0().unwrap()));
                if offset == 0 {
                    let referents = py
                        .import("gc")
                        .unwrap()
                        .call_method1("get_referents", (&probe,))
                        .unwrap();
                    assert!(
                        referents
                            .try_iter()
                            .unwrap()
                            .any(|value| value.unwrap().is(&mapping))
                    );
                }
            }
            assert!(failures > 0);
            assert_gil_mode(py);
        });
    }

    #[test]
    fn original_callback_exception_and_interrupt_are_retryable() {
        Python::initialize();
        Python::attach(|py| {
            let decimal = py.import("decimal").unwrap();
            let original_type = decimal.getattr("Decimal").unwrap();
            let context = PyDict::new(py);
            context.set_item("Original", &original_type).unwrap();
            py.run(c"failures = [RuntimeError('output callback primary'), KeyboardInterrupt('output interrupt')]\noriginals = tuple(failures)\nclass Decimal(Original):\n def __new__(cls, value):\n  if failures: raise failures.pop(0)\n  return Original.__new__(cls, value)", Some(&context), None).unwrap();
            let captured_types = {
                let _restore = RestoreDecimal {
                    module: decimal.clone(),
                    original: original_type,
                };
                decimal
                    .setattr("Decimal", context.get_item("Decimal").unwrap().unwrap())
                    .unwrap();
                types(py)
            };
            let native = rows(RowEncoding::Text, &[(246, 63)], &[b"\x0512.50"]);
            let snapshot =
                Snapshot::new(py, native, &[2], Options::default(), captured_types).unwrap();
            let originals = context.get_item("originals").unwrap().unwrap();
            for index in 0..2 {
                let error = snapshot.get(py, &[2]).unwrap_err();
                assert!(error.value(py).is(originals.get_item(index).unwrap()));
                assert!(if index == 0 {
                    error.is_instance_of::<PyRuntimeError>(py)
                } else {
                    error.is_instance_of::<PyKeyboardInterrupt>(py)
                });
                assert!(snapshot.cached(py).is_none());
            }
            assert_eq!(
                snapshot
                    .get(py, &[2])
                    .unwrap()
                    .get_item(2)
                    .unwrap()
                    .str()
                    .unwrap()
                    .to_str()
                    .unwrap(),
                "12.50"
            );
        });
    }
}
