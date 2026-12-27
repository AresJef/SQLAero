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
mod preview;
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

use py_util::class_type;
use pyo3::types::PyString;

/// Publish a class without adding it to the module export list.
fn register_private<T: pyo3::PyClass>(module: &Bound<'_, PyModule>) -> PyResult<()> {
    let py = module.py();
    let name = pyo3::types::PyString::from_bytes(py, <T as pyo3::PyClass>::NAME.as_bytes())?;
    module.setattr(name, class_type::<T>(py)?)
}

fn register_class<T: pyo3::PyClass>(module: &Bound<'_, PyModule>) -> PyResult<()> {
    let py = module.py();
    publish(
        module,
        <T as pyo3::PyClass>::NAME,
        class_type::<T>(py)?.as_any(),
    )
}

/// Publish one export, including retries after a partially initialized module.
fn publish(module: &Bound<'_, PyModule>, name: &str, value: &Bound<'_, PyAny>) -> PyResult<()> {
    let py = module.py();
    let name = PyString::from_bytes(py, name.as_bytes())?;
    let key = PyString::from_bytes(py, b"__all__")?;
    let index = match module.dict().get_item(&key)? {
        Some(names) => names.cast_into::<pyo3::types::PyList>()?,
        None => {
            let names = py_util::list(py, [])?;
            module.setattr(&key, &names)?;
            names
        }
    };
    if index.contains(&name)? {
        return module.setattr(name, value);
    }
    let position = index.len();
    index.append(&name)?;
    if let Err(error) = module.setattr(&name, value) {
        let _ = index.del_item(position);
        return Err(error);
    }
    Ok(())
}

fn publish_function(
    module: &Bound<'_, PyModule>,
    function: Bound<'_, pyo3::types::PyCFunction>,
) -> PyResult<()> {
    let name = errors::attribute(&function, c"__name__")?;
    let name = name.cast::<PyString>()?.to_str()?;
    if !name.starts_with('_') {
        let py = module.py();
        function.setattr(
            PyString::from_bytes(py, b"__module__")?,
            PyString::from_bytes(py, b"sqlaero")?,
        )?;
    }
    publish(module, name, function.as_any())
}

// CPython's generated slot wrappers replace Rust method documentation
// with generic text. Install native method descriptors on the heap type
// before publication so both explicit lookup and iteration use the same API.
fn register_cursor<T: pyo3::PyClass>(module: &Bound<'_, PyModule>) -> PyResult<()> {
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

fn prewarm(py: Python<'_>) -> PyResult<()> {
    input::prewarm(py)?;
    output::columnar::prewarm(py)?;
    async_bridge::prewarm(py)?;
    retry::prewarm(py)?;
    async_transaction::prewarm(py)?;
    async_cursor::prewarm(py)?;
    async_connection::prewarm(py)?;
    async_pool::prewarm(py)?;
    #[cfg(feature = "internal-probes")]
    class_type::<async_rt::probe::Loopback>(py)?;
    class_type::<errors::SavedFailureOwner>(py)?;
    Ok(())
}

#[pymodule(gil_used = false)]
fn _sqlaero(module: &Bound<'_, PyModule>) -> PyResult<()> {
    let py = module.py();
    prewarm(py)?;
    errors::register(module)?;
    async_bridge::register(module)?;
    publish_function(
        module,
        wrap_pyfunction!(async_connection::aconnect, module)?,
    )?;
    async_cursor::register(module)?;
    crate::register_private::<async_pool::AsyncPool>(module)?;
    crate::register_private::<async_pool::PoolTransaction>(module)?;
    crate::register_private::<async_transaction::Transaction>(module)?;
    crate::register_private::<async_connection::AsyncConnection>(module)?;
    module.setattr(
        PyString::from_bytes(py, b"_async_runtime_info")?,
        wrap_pyfunction!(async_rt::_async_runtime_info, module)?,
    )?;
    #[cfg(feature = "internal-probes")]
    module.setattr(
        PyString::from_bytes(py, b"_async_start")?,
        wrap_pyfunction!(async_rt::_async_start, module)?,
    )?;
    #[cfg(feature = "internal-probes")]
    module.setattr(
        PyString::from_bytes(py, b"_async_loopback")?,
        wrap_pyfunction!(async_rt::_async_loopback, module)?,
    )?;
    #[cfg(feature = "internal-probes")]
    module.setattr(
        PyString::from_bytes(py, b"_async_exit_test")?,
        wrap_pyfunction!(async_rt::_async_exit_test, module)?,
    )?;

    publish(
        module,
        "_scalar_types",
        py_util::bound_new(py, input::ScalarTypes::new(py)?)?.as_any(),
    )?;
    publish_function(module, wrap_pyfunction!(probe::_parse_size, module)?)?;
    publish_function(module, wrap_pyfunction!(probe::_decode_json, module)?)?;
    crate::register_class::<target::json::Json>(module)?;
    crate::register_class::<target::mysql::column::Column>(module)?;
    crate::register_class::<target::mysql::custom_escape::CustomEscape>(module)?;
    target::mysql::sql_func::register(module)?;
    target::mysql::sql_intv::register(module)?;
    target::mysql::sql_type::register(module)?;
    publish_function(module, wrap_pyfunction!(target::json::json_dumps, module)?)?;
    publish_function(module, wrap_pyfunction!(probe::_encode_scalar, module)?)?;
    publish_function(
        module,
        wrap_pyfunction!(target::mysql::probe::_encode_native_scalar, module)?,
    )?;
    publish_function(
        module,
        wrap_pyfunction!(target::mysql::probe::_encode_native_rows, module)?,
    )?;
    publish_function(
        module,
        wrap_pyfunction!(target::mysql::probe::_plan_sql, module)?,
    )?;
    publish_function(
        module,
        wrap_pyfunction!(target::mysql::probe::_escape_projection, module)?,
    )?;
    publish_function(
        module,
        wrap_pyfunction!(target::mysql::command::_savepoint_request, module)?,
    )?;
    publish_function(
        module,
        wrap_pyfunction!(target::mysql::command::_prepare_init_sql, module)?,
    )?;
    publish_function(
        module,
        wrap_pyfunction!(target::mysql::command::_sql_utf8, module)?,
    )?;
    publish_function(
        module,
        wrap_pyfunction!(probe::_warnings_from_packets, module)?,
    )?;
    crate::register_class::<probe::_EncodedValue>(module)?;
    crate::register_class::<probe::_ValueEncoder>(module)?;
    publish_function(module, wrap_pyfunction!(probe::_encode_value, module)?)?;
    publish_function(module, wrap_pyfunction!(probe::_prepare_encoder, module)?)?;
    publish_function(module, wrap_pyfunction!(probe::_decode_text, module)?)?;
    publish_function(module, wrap_pyfunction!(probe::_bind_sql, module)?)?;
    publish_function(module, wrap_pyfunction!(probe::_decode_field, module)?)?;
    publish_function(
        module,
        wrap_pyfunction!(probe::_decode_binary_field, module)?,
    )?;
    crate::register_class::<reader::Reader>(module)?;
    crate::register_class::<metadata::Columns>(module)?;
    crate::register_class::<metadata::ColumnInfo>(module)?;
    crate::register_class::<config::Ssl>(module)?;
    register_class::<connect_options::ConnectOptions>(module)?;
    crate::register_class::<compression::Compression>(module)?;
    publish_function(
        module,
        wrap_pyfunction!(compression::_parse_compression, module)?,
    )?;
    crate::register_class::<tls_info::TlsInfo>(module)?;
    crate::register_class::<tls_info::TlsCertificate>(module)?;
    crate::register_class::<pool::Pool>(module)?;
    crate::register_class::<pool::PoolStats>(module)?;
    crate::register_class::<pool::PoolTransaction>(module)?;
    crate::register_class::<connection::Connection>(module)?;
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
    crate::register_class::<transaction::Transaction>(module)?;
    crate::register_class::<retry::RetryRule>(module)?;
    crate::register_class::<retry::Retry>(module)?;
    crate::register_class::<retry::RetryAttempt>(module)?;
    crate::register_class::<retry::RetryIterator>(module)?;
    publish_function(module, wrap_pyfunction!(connection::connect, module)?)?;
    publish_function(module, wrap_pyfunction!(probe::_rows_from_packets, module)?)?;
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
                        assert_eq!(module.getattr("__all__")?.extract::<Vec<String>>()?, [name]);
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

#[cfg(test)]
#[test]
fn registration_retry_after_allocation_failure() -> PyResult<()> {
    in_fresh_process(0..=46, |case| {
        Python::initialize();
        Python::attach(|py| {
            let probe = providers::AllocationProbe::new(py)?;
            prewarm(py)?;
            class_type::<errors::SQLAeroError>(py)?;
            class_type::<errors::ErrorInfo>(py)?;
            let warm = case == 46;
            if warm {
                _sqlaero(&PyModule::new(py, "warm")?)?;
            }
            let offsets = if warm { 0..=36 } else { case % 23..=case % 23 };
            let mut failures = 0;
            for offset in offsets {
                let module = PyModule::new(py, "registration")?;
                let register = || {
                    if case < 23 {
                        errors::register(&module)
                    } else {
                        _sqlaero(&module)
                    }
                };
                let (result, ignored) = probe.run(offset, register)?;
                assert!(!ignored);
                if let Err(error) = result {
                    assert!(
                        error.is_instance_of::<pyo3::exceptions::PyMemoryError>(py),
                        "{offset}: {error:?}"
                    );
                    failures += 1;
                    register()?;
                }
                let names = module.getattr("__all__")?.extract::<Vec<String>>()?;
                assert_eq!(
                    names.iter().collect::<std::collections::HashSet<_>>().len(),
                    names.len()
                );
                let interface = module.getattr("InterfaceError")?;
                assert!(interface.is(py.get_type::<errors::InterfaceError>()));
                assert!(interface.call0()?.is_instance_of::<errors::SQLAeroError>());
            }
            if warm {
                assert!(failures > 6);
            } else if case % 23 < 8 {
                assert_eq!(failures, 1);
            }
            Ok(())
        })
    })
}
