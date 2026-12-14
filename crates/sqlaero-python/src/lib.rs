//! Python input and output boundary for SQLAero's native MySQL core.

#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]

mod call;
mod call_output;
mod compression;
mod config;
mod connection;
mod control;
mod cursor;
mod diagnostics;
mod errors;
mod input;
mod json;
mod local;
mod metadata;
mod output;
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

use pyo3::prelude::*;

/// Only register interpreter resources when shutdown can be checked through
/// public APIs. Earlier runtimes retain the ordinary dictionary scan.
fn watcher_interpreter() -> Option<usize> {
    #[cfg(Py_3_13)]
    // SAFETY: the unchecked getter also works when detached. The interpreter
    // getter is used only after establishing a live, attached thread state.
    unsafe {
        if pyo3::ffi::Py_IsFinalizing() == 0 && !pyo3::ffi::PyThreadState_GetUnchecked().is_null() {
            return Some(pyo3::ffi::PyInterpreterState_Get() as usize);
        }
    }
    None
}

// CPython's generated slot wrappers replace Rust method documentation
// with generic text. Install native method descriptors on the heap type
// before publication so both explicit lookup and iteration use the same API.
fn register_cursor<T: pyo3::PyClass>(module: &Bound<'_, PyModule>) -> PyResult<()> {
    use pyo3::types::PyString;
    let py = module.py();
    let class = py.get_type::<T>();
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
    module.add_class::<T>()
}

#[pymodule(gil_used = false)]
fn _sqlaero(module: &Bound<'_, PyModule>) -> PyResult<()> {
    errors::register(module)?;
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
    module.add_class::<compression::Compression>()?;
    module.add_function(wrap_pyfunction!(compression::_parse_compression, module)?)?;
    module.add_class::<tls_info::TlsInfo>()?;
    module.add_class::<tls_info::TlsCertificate>()?;
    module.add_class::<connection::Connection>()?;
    module.add_class::<output::geometry::Geometry>()?;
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
