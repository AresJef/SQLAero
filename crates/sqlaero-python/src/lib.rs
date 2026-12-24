//! Python input and output boundary for SQLAero's native MySQL core.

#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

mod async_bridge;
mod async_connection;
mod async_pool;
mod async_rt;
mod async_transaction;
mod call;
mod call_output;
mod compression;
mod config;
mod connect_options;
mod connection;
mod control;
mod cursor;
use cursor::async_cursor;
mod diagnostics;
mod errors;
mod input;
mod json;
mod local;
mod metadata;
mod output;
mod pool;
mod probe;
mod providers;
mod py_util;
mod reader;
mod retry;
mod statement;
mod stream;
mod target;
mod tls_info;
mod transaction;
mod types;
mod vector;

use pyo3::prelude::*;

/// Identify the current interpreter only while attached and outside shutdown.
fn watcher_interpreter() -> Option<usize> {
    // SAFETY: the unchecked getter also works when detached. The interpreter
    // getter is used only after establishing a live, attached thread state.
    unsafe {
        if pyo3::ffi::Py_IsFinalizing() == 0 && !pyo3::ffi::PyThreadState_GetUnchecked().is_null() {
            return Some(pyo3::ffi::PyInterpreterState_Get() as usize);
        }
    }
    None
}

/// Resolve a cold PyClass without entering PyO3's infallible type_object_raw.
/// PyO3 wraps a failed type allocation in a RuntimeError with the original cause.
fn class_type<T: pyo3::PyClass>(py: Python<'_>) -> PyResult<&Bound<'_, pyo3::types::PyType>> {
    T::lazy_type_object().get_or_try_init(py).map_err(|error| {
        if error.is_instance_of::<pyo3::exceptions::PyRuntimeError>(py)
            && let Some(cause) = error.cause(py)
            && cause.is_instance_of::<pyo3::exceptions::PyMemoryError>(py)
        {
            return cause;
        }
        error
    })
}

fn register_class<T: pyo3::PyClass>(module: &Bound<'_, PyModule>) -> PyResult<()> {
    use pyo3::types::PyString;
    let py = module.py();
    let class = class_type::<T>(py)?;
    let name = PyString::from_bytes(py, <T as pyo3::PyClass>::NAME.as_bytes())?;
    // module.index() creates a missing list with infallible PyList::empty.
    // Prepare it fallibly for standalone registration as well.
    let key = PyString::from_bytes(py, b"__all__")?;
    let index = if module.dict().contains(&key)? {
        module.index()?
    } else {
        let names = py_util::list(py, [])?;
        module.setattr(&key, &names)?;
        names
    };
    let position = index.len();
    index.append(&name)?;
    if let Err(error) = module.setattr(&name, class) {
        // A failed publication must not leave duplicates on retry.
        let _ = index.del_item(position);
        return Err(error);
    }
    Ok(())
}

// CPython's generated slot wrappers replace Rust method documentation
// with generic text. Install native method descriptors on the heap type
// before publication so both explicit lookup and iteration use the same API.
fn register_cursor<T: pyo3::PyClass>(module: &Bound<'_, PyModule>) -> PyResult<()> {
    use pyo3::types::PyString;
    let py = module.py();
    let class = class_type::<T>(py)?;
    for (source, target) in [
        (b"_cursor_iter", b"__iter__"),
        (b"_cursor_next", b"__next__"),
    ] {
        let source = PyString::from_bytes(py, source)?;
        if class.hasattr(&source)? {
            let method = class.getattr(&source)?;
            class.setattr(PyString::from_bytes(py, target)?, method)?;
            class.delattr(source)?;
        }
    }
    register_class::<T>(module)
}

#[pymodule(gil_used = false)]
fn _sqlaero(module: &Bound<'_, PyModule>) -> PyResult<()> {
    errors::register(module)?;
    async_bridge::register(module)?;
    let aconnect = wrap_pyfunction!(async_connection::aconnect, module)?;
    aconnect.setattr("__module__", "sqlaero")?;
    module.add_function(aconnect)?;
    async_cursor::register(module)?;
    module.setattr(
        "AsyncPool",
        class_type::<async_pool::AsyncPool>(module.py())?,
    )?;
    module.setattr(
        "_AsyncPoolTransaction",
        class_type::<async_pool::PoolTransaction>(module.py())?,
    )?;
    module.setattr(
        "_AsyncTransaction",
        class_type::<async_transaction::Transaction>(module.py())?,
    )?;
    module.setattr(
        "AsyncConnection",
        class_type::<async_connection::AsyncConnection>(module.py())?,
    )?;
    module.setattr(
        "_async_runtime_info",
        wrap_pyfunction!(async_rt::_async_runtime_info, module)?,
    )?;
    module.setattr(
        "_async_start",
        wrap_pyfunction!(async_rt::_async_start, module)?,
    )?;
    module.setattr(
        "_async_loopback",
        wrap_pyfunction!(async_rt::_async_loopback, module)?,
    )?;
    module.setattr(
        "_async_exit_test",
        wrap_pyfunction!(async_rt::_async_exit_test, module)?,
    )?;

    module.add(
        "_scalar_types",
        Py::new(module.py(), input::ScalarTypes::new(module.py())?)?,
    )?;
    module.add_function(wrap_pyfunction!(probe::_parse_size, module)?)?;
    module.add_function(wrap_pyfunction!(probe::_decode_json, module)?)?;
    module.add_class::<target::json::Json>()?;
    module.add_class::<target::mysql::column::Column>()?;
    module.add_class::<target::mysql::custom_escape::CustomEscape>()?;
    target::mysql::sql_func::register(module)?;
    target::mysql::sql_intv::register(module)?;
    target::mysql::sql_type::register(module)?;
    module.add_function(wrap_pyfunction!(target::json::json_dumps, module)?)?;
    module.add_function(wrap_pyfunction!(probe::_encode_scalar, module)?)?;
    module.add_function(wrap_pyfunction!(
        target::mysql::probe::_encode_native_scalar,
        module
    )?)?;
    module.add_function(wrap_pyfunction!(
        target::mysql::probe::_encode_native_rows,
        module
    )?)?;
    module.add_function(wrap_pyfunction!(target::mysql::probe::_plan_sql, module)?)?;
    module.add_function(wrap_pyfunction!(
        target::mysql::probe::_escape_projection,
        module
    )?)?;
    module.add_function(wrap_pyfunction!(
        target::mysql::command::_savepoint_request,
        module
    )?)?;
    module.add_function(wrap_pyfunction!(
        target::mysql::command::_prepare_init_sql,
        module
    )?)?;
    module.add_function(wrap_pyfunction!(target::mysql::command::_sql_utf8, module)?)?;
    module.add_function(wrap_pyfunction!(probe::_warnings_from_packets, module)?)?;
    module.add_class::<probe::_EncodedValue>()?;
    module.add_class::<probe::_ValueEncoder>()?;
    module.add_function(wrap_pyfunction!(probe::_encode_value, module)?)?;
    module.add_function(wrap_pyfunction!(probe::_prepare_encoder, module)?)?;
    module.add_function(wrap_pyfunction!(probe::_decode_text, module)?)?;
    module.add_function(wrap_pyfunction!(probe::_bind_sql, module)?)?;
    module.add_function(wrap_pyfunction!(probe::_decode_field, module)?)?;
    module.add_function(wrap_pyfunction!(probe::_decode_binary_field, module)?)?;
    module.add_class::<reader::Reader>()?;
    module.add_class::<metadata::Columns>()?;
    module.add_class::<metadata::ColumnInfo>()?;
    module.add_class::<config::Ssl>()?;
    register_class::<connect_options::ConnectOptions>(module)?;
    module.add_class::<compression::Compression>()?;
    module.add_function(wrap_pyfunction!(compression::_parse_compression, module)?)?;
    module.add_class::<tls_info::TlsInfo>()?;
    module.add_class::<tls_info::TlsCertificate>()?;
    module.add_class::<pool::Pool>()?;
    module.add_class::<pool::PoolStats>()?;
    module.add_class::<pool::PoolTransaction>()?;
    module.add_class::<connection::Connection>()?;
    register_class::<output::geometry::Geometry>(module)?;
    register_class::<vector::Vector>(module)?;
    register_cursor::<cursor::ArrowCursor>(module)?;
    register_cursor::<cursor::SSArrowCursor>(module)?;
    register_cursor::<cursor::PandasCursor>(module)?;
    register_cursor::<cursor::SSPandasCursor>(module)?;
    register_cursor::<cursor::PolarsCursor>(module)?;
    register_cursor::<cursor::SSPolarsCursor>(module)?;
    register_cursor::<cursor::Cursor>(module)?;
    register_cursor::<cursor::DictCursor>(module)?;
    register_cursor::<cursor::SSCursor>(module)?;
    register_cursor::<cursor::SSDictCursor>(module)?;
    module.add_class::<transaction::Transaction>()?;
    module.add_class::<retry::RetryRule>()?;
    module.add_class::<retry::Retry>()?;
    module.add_class::<retry::RetryAttempt>()?;
    module.add_class::<retry::RetryIterator>()?;
    module.add_function(wrap_pyfunction!(connection::connect, module)?)?;
    module.add_function(wrap_pyfunction!(probe::_rows_from_packets, module)?)?;
    Ok(())
}

#[cfg(test)]
fn in_fresh_process<T: std::fmt::Display>(
    cases: impl IntoIterator<Item = T>,
    run: impl Fn(T) -> PyResult<()>,
) -> PyResult<()> {
    const CASE: &str = "SQLAERO_FRESH_PROCESS_CASE";
    let thread = std::thread::current();
    let test = thread.name().expect("named libtest thread");
    let selected = std::env::var_os(CASE);
    for case in cases {
        let key = format!("{test}:{case}");
        let receipt = format!("SQLAERO_FRESH_CASE_DONE:{key}");
        if let Some(target) = &selected {
            if target == key.as_str() {
                run(case)?;
                println!("\n{receipt}");
                return Ok(());
            }
            continue;
        }
        let output = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", test, "--test-threads=1", "--nocapture"])
            .env(CASE, &key)
            .output()?;
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            output.status.success()
                && stdout.contains("test result: ok. 1 passed;")
                && stdout.contains("test result: ok. 1 passed; 0 failed; 0 ignored;")
                && stdout.lines().any(|line| line == receipt),
            "{key} exited with {}\n{stdout}\n{}",
            output.status,
            String::from_utf8_lossy(&output.stderr),
        );
    }
    assert!(
        selected.is_none(),
        "unknown {CASE} for {test}: {selected:?}"
    );
    Ok(())
}

#[cfg(test)]
#[test]
fn r1_registration_oom() -> PyResult<()> {
    in_fresh_process(
        [
            "cold_cursor",
            "cold_geometry",
            "cold_vector",
            "cold_connect_options",
            "warm",
        ],
        |case| {
            Python::initialize();
            Python::attach(|py| -> PyResult<()> {
                let probe = providers::AllocationProbe::new(py)?;
                let warm = case == "warm";
                if warm {
                    _sqlaero(&PyModule::new(py, "warm")?)?;
                }
                let mut failures = [0; 4];
                for offset in 0..=if warm { 8 } else { 0 } {
                    for (index, (cold, name)) in [
                        ("cold_cursor", "ArrowCursor"),
                        ("cold_geometry", "Geometry"),
                        ("cold_vector", "Vector"),
                        ("cold_connect_options", "ConnectOptions"),
                    ]
                    .into_iter()
                    .enumerate()
                    {
                        if !warm && case != cold {
                            continue;
                        }
                        let module = PyModule::new(py, "registration")?;
                        let register = || match name {
                            "ArrowCursor" => register_cursor::<cursor::ArrowCursor>(&module),
                            "Geometry" => register_class::<output::geometry::Geometry>(&module),
                            "ConnectOptions" => {
                                register_class::<connect_options::ConnectOptions>(&module)
                            }
                            _ => register_class::<vector::Vector>(&module),
                        };
                        let (result, ignored) = probe.run(offset, register)?;
                        assert!(!ignored);
                        if let Err(error) = result {
                            failures[index] += 1;
                            assert!(
                                error
                                    .get_type(py)
                                    .is(py.get_type::<pyo3::exceptions::PyMemoryError>()),
                                "{case} {offset} {error:?}"
                            );
                            register()?;
                        } else {
                            assert!(warm);
                        }
                        assert!(module.hasattr(name)?);
                        assert_eq!(module.index()?.extract::<Vec<String>>()?, [name]);
                    }
                }
                if warm {
                    assert!(failures.iter().all(|&n| n > 0));
                }
                let module = PyModule::new(py, "retry")?;
                _sqlaero(&module)?;
                assert!(!module.hasattr("_ArrowStreamExport")?);
                Ok(())
            })
        },
    )
}

#[cfg(test)]
#[test]
fn cursor_fetch_docstrings() -> PyResult<()> {
    Python::initialize();
    Python::attach(|py| {
        let module = PyModule::new(py, "docs")?;
        _sqlaero(&module)?;
        for suffix in [
            "Cursor",
            "DictCursor",
            "ArrowCursor",
            "PolarsCursor",
            "PandasCursor",
        ] {
            for prefix in ["", "SS"] {
                let cls = module.getattr(format!("{prefix}{suffix}"))?;
                if !matches!(suffix, "Cursor" | "DictCursor") {
                    assert!(
                        cls.getattr("__doc__")?
                            .extract::<String>()?
                            .contains("10_000")
                    );
                }
                for method in ["fetchmany", "arraysize", "__iter__", "__next__"] {
                    assert!(
                        cls.getattr(method)?
                            .getattr("__doc__")?
                            .extract::<String>()?
                            .contains(if method == "arraysize" {
                                "total_result_memory_limit"
                            } else {
                                "arraysize"
                            })
                    );
                }
            }
        }
        Ok(())
    })
}
