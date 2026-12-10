//! Python input and output boundary for SQLAero's native MySQL core.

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
mod py_util;
mod reader;
mod retry;
mod statement;
mod stream;
mod target;
mod tls_info;
mod transaction;
mod types;

use pyo3::exceptions::{PyUnicodeDecodeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyString};

fn output_types_from_owner(owner: &Bound<'_, PyAny>) -> PyResult<Py<types::OutputTypes>> {
    let scalar = owner.extract::<PyRef<'_, input::ScalarTypes>>()?;
    Ok(scalar.output_types().clone_ref(owner.py()))
}

/// Exercise the shared native size parser through the installed extension.
///
/// This private installation probe is not a public configuration API.
#[pyfunction]
fn _parse_size(py: Python<'_>, value: &str) -> PyResult<usize> {
    sqlaero_core::config::size::parse_size(value)
        .map_err(|error| crate::errors::builtin_message::<PyValueError>(py, error.to_string()))
}

/// Exercise the single-pass output decoder before result-set integration.
#[pyfunction]
fn _decode_json<'py>(py: Python<'py>, data: &[u8]) -> PyResult<Bound<'py, PyAny>> {
    json::decode(py, data).map_err(json::DecodeFailure::into_python)
}

/// Exercise the actual native scalar reader/writer before SQL binding is wired.
/// The returned bytes are diagnostic output, never per-value SQL Python str.
#[pyfunction]
#[pyo3(pass_module, signature = (data, *, utc_confirmed=true, limit=67108864, charset=None, no_backslash=false))]
fn _encode_scalar<'py>(
    module: &Bound<'py, PyModule>,
    data: &Bound<'py, PyAny>,
    utc_confirmed: bool,
    limit: usize,
    charset: Option<&str>,
    no_backslash: bool,
) -> PyResult<Bound<'py, PyBytes>> {
    let py = module.py();
    let owner = module.getattr(PyString::from_bytes(module.py(), b"_scalar_types")?)?;
    let types = owner.extract::<PyRef<'_, input::ScalarTypes>>()?;
    let mut request = Vec::new();
    let encoding = sqlaero_core::charset::resolve(charset, None)
        .map_err(|error| crate::errors::builtin_message::<PyValueError>(py, error.to_string()))?;
    let context = sqlaero_core::bind::Context {
        codec: sqlaero_core::charset::codec::Codec::new(encoding.charset),
        no_backslash_escapes: no_backslash,
        ansi_quotes: false,
        utc_confirmed,
        limit,
    };
    target::mysql::scalar::write(&types, data, &mut request, &context, None)?;
    Ok(PyBytes::new(module.py(), &request))
}

/// Own the actual native writer output; conversion is only for untimed checks.
#[pyclass(frozen, module = "sqlaero._sqlaero")]
struct _EncodedValue {
    bytes: Vec<u8>,
}

#[pymethods]
impl _EncodedValue {
    fn __len__(&self) -> usize {
        self.bytes.len()
    }

    /// Copy diagnostic bytes outside a performance measurement.
    fn to_bytes<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyBytes>> {
        // JSON owners have no SQL packet quota. Even this untimed diagnostic
        // copy therefore uses the same bounded final-output boundary.
        Ok(crate::py_util::bytes_bounded(py, &self.bytes, None)?.cast_into::<PyBytes>()?)
    }
}

/// Private measurement boundary for the production native value visitor.
/// The returned owner is not a public escape API or a Python SQL string.
#[pyfunction]
#[pyo3(pass_module, signature = (data, *, no_backslash=false))]
fn _encode_value(
    module: &Bound<'_, PyModule>,
    data: &Bound<'_, PyAny>,
    no_backslash: bool,
) -> PyResult<_EncodedValue> {
    _prepare_encoder(module, no_backslash)?.encode(data)
}

/// Retain the same prepared charset/type context as a real Connection.
#[pyclass(frozen, module = "sqlaero._sqlaero")]
struct _ValueEncoder {
    types: Py<input::ScalarTypes>,
    context: sqlaero_core::bind::Context,
}

#[pymethods]
impl _ValueEncoder {
    /// Run the production visitor into a fresh owned native value buffer.
    fn encode(&self, data: &Bound<'_, PyAny>) -> PyResult<_EncodedValue> {
        use sqlaero_core::transport::deadline::{IoBudget, TimeoutKind};
        let budget = IoBudget::new(TimeoutKind::Operation, None, None, None);
        target::mysql::binding::encode_value(
            data,
            &self.types.borrow(data.py()),
            &self.context,
            &budget,
        )
        .map(|bytes| _EncodedValue { bytes })
    }

    /// Run the production JSON serializer with prepared types and retain its
    /// native allocation. JSON is independent of this encoder's SQL context;
    /// conversion to builtin bytes belongs outside this measurement boundary.
    #[pyo3(signature = (data, *, allow_nan=config::Argument::default()), text_signature = "($self, data, *, allow_nan=True)")]
    fn encode_json(
        &self,
        data: &Bound<'_, PyAny>,
        allow_nan: config::Argument<'_>,
    ) -> PyResult<_EncodedValue> {
        target::json::serialize(
            data,
            &self.types.borrow(data.py()),
            target::json::option(allow_nan)?,
            None,
        )
        .map(|text| _EncodedValue {
            bytes: text.into_bytes(),
        })
    }
}

/// Prepare only the context that production prepares outside value traversal.
#[pyfunction]
#[pyo3(pass_module, signature = (*, no_backslash=false))]
fn _prepare_encoder(module: &Bound<'_, PyModule>, no_backslash: bool) -> PyResult<_ValueEncoder> {
    let py = module.py();
    let types = module
        .getattr(PyString::from_bytes(module.py(), b"_scalar_types")?)?
        .cast_into::<input::ScalarTypes>()?
        .unbind();
    let encoding = sqlaero_core::charset::resolve(None, None)
        .map_err(|error| crate::errors::builtin_message::<PyValueError>(py, error.to_string()))?;
    let context = sqlaero_core::bind::Context {
        codec: sqlaero_core::charset::codec::Codec::new(encoding.charset),
        no_backslash_escapes: no_backslash,
        ansi_quotes: false,
        utc_confirmed: true,
        limit: 67108864,
    };
    Ok(_ValueEncoder { types, context })
}

/// Validate the actual strict native codec before lazy row decoding is wired.
#[pyfunction]
#[pyo3(signature = (data, *, charset="utf8mb4"))]
fn _decode_text<'py>(data: &Bound<'py, PyBytes>, charset: &str) -> PyResult<Bound<'py, PyString>> {
    use sqlaero_core::charset::{
        codec::{Codec, CodecError},
        resolve,
    };
    let py = data.py();
    let codec = Codec::new(
        resolve(Some(charset), None)
            .map_err(|error| crate::errors::builtin_message::<PyValueError>(py, error.to_string()))?
            .charset,
    );
    match codec.decode(data.as_bytes()) {
        Ok(text) => Ok(PyString::new(py, &text)),
        Err(CodecError::Decode { start, end }) => {
            match py.get_type::<PyUnicodeDecodeError>().call1((
                codec.name(),
                data,
                start,
                end,
                "invalid or incomplete byte sequence",
            )) {
                Ok(error) => Err(PyErr::from_value(error)),
                Err(error) => Err(error),
            }
        }
        Err(CodecError::Wire(error)) => Err(errors::wire(py, error)),
        Err(error) => Err(errors::client(
            py,
            sqlaero_core::error::ClientErrorCode::UnsupportedCharset,
            error.to_string(),
        )),
    }
}

/// Return actual native COM_QUERY requests from the incremental binder.
/// Production executes one prepared request before asking for the next row;
/// this private correctness probe only materializes the final request bytes.
#[pyfunction]
#[pyo3(pass_module, signature = (sql, args, *, many=false, itemize=true, charset=None, no_backslash=false, ansi_quotes=false, timeout_ns=None, limit=67108864))]
#[expect(
    clippy::too_many_arguments,
    reason = "private probe mirrors the separately specified binding controls"
)]
fn _bind_sql<'py>(
    module: &Bound<'py, PyModule>,
    sql: &Bound<'py, PyString>,
    args: &Bound<'py, PyAny>,
    many: bool,
    itemize: bool,
    charset: Option<&str>,
    no_backslash: bool,
    ansi_quotes: bool,
    timeout_ns: Option<u64>,
    limit: usize,
) -> PyResult<Bound<'py, pyo3::types::PyList>> {
    use sqlaero_core::{
        bind::Context,
        charset::{codec::Codec, resolve},
        transport::deadline::{IoBudget, TimeoutKind},
    };
    let py = module.py();
    let origin = IoBudget::new(
        TimeoutKind::Operation,
        timeout_ns.map(std::time::Duration::from_nanos),
        None,
        None,
    );
    let budget = crate::control::Control::local(&origin);
    crate::control::check(py, &budget)?;
    let owner = module.getattr(PyString::from_bytes(module.py(), b"_scalar_types")?)?;
    let types = owner.extract::<PyRef<'_, input::ScalarTypes>>()?;
    let context = Context {
        codec: Codec::new(
            resolve(charset, None)
                .map_err(|error| {
                    crate::errors::builtin_message::<PyValueError>(py, error.to_string())
                })?
                .charset,
        ),
        no_backslash_escapes: no_backslash,
        ansi_quotes,
        utc_confirmed: true,
        limit,
    };
    let mut planner = target::mysql::binding::Planner::new(
        sql,
        Some(args),
        many,
        itemize,
        target::mysql::binding::PlanMode::Text,
        &types,
        &budget,
    )?;
    let output = pyo3::types::PyList::empty(py);
    while let Some(request) = planner.next(py, &context, &budget)? {
        output.append(PyBytes::new(py, &request.bytes))?;
    }
    Ok(output)
}

/// Exercise the production output action chosen from actual column metadata.
/// SQL NULL remains None; this private probe is not a public row API.
#[pyfunction]
#[pyo3(pass_module, signature = (type_code, data, *, collation_id=255, flags=0, length=0, decode_json=false, decode_set=false, decode_bit=false, use_decimal=true, use_timedelta=true, decode_text_strict=true, decode_date_strict=true))]
#[expect(
    clippy::too_many_arguments,
    reason = "private probe mirrors explicit output metadata and the seven frozen policies"
)]
fn _decode_field<'py>(
    module: &Bound<'py, PyModule>,
    type_code: u8,
    data: Option<&Bound<'py, PyBytes>>,
    collation_id: u16,
    flags: u16,
    length: u32,
    decode_json: bool,
    decode_set: bool,
    decode_bit: bool,
    use_decimal: bool,
    use_timedelta: bool,
    decode_text_strict: bool,
    decode_date_strict: bool,
) -> PyResult<Bound<'py, PyAny>> {
    let py = module.py();
    let Some(data) = data else {
        return Ok(py.None().into_bound(py));
    };
    let owner = module.getattr(PyString::from_bytes(module.py(), b"_scalar_types")?)?;
    let types = output_types_from_owner(&owner)?;
    let options = sqlaero_core::result::decode::Options {
        decode_json,
        decode_set,
        decode_bit,
        use_decimal,
        use_timedelta,
        decode_text_strict,
        decode_date_strict,
    };
    let plan =
        sqlaero_core::result::decode::Plan::new(type_code, flags, collation_id, length, options);
    output::field(py, data.as_bytes(), plan, types.get(), None)
}

/// Exercise the same binary interpreter and final output boundary used by rows.
/// The synthetic column is parsed by the production metadata receiver; this
/// private probe adds neither a public row API nor another protocol decoder.
#[pyfunction]
#[pyo3(pass_module, signature = (type_code, data, *, collation_id=255, flags=0, length=0, decimals=0, decode_json=false, decode_set=false, decode_bit=false, use_decimal=true, use_timedelta=true, decode_text_strict=true, decode_date_strict=true))]
#[expect(
    clippy::too_many_arguments,
    reason = "private probe mirrors actual binary metadata and the seven frozen policies"
)]
fn _decode_binary_field<'py>(
    module: &Bound<'py, PyModule>,
    type_code: u8,
    data: Option<&Bound<'py, pyo3::types::PyBytes>>,
    collation_id: u16,
    flags: u16,
    length: u32,
    decimals: u8,
    decode_json: bool,
    decode_set: bool,
    decode_bit: bool,
    use_decimal: bool,
    use_timedelta: bool,
    decode_text_strict: bool,
    decode_date_strict: bool,
) -> PyResult<Bound<'py, PyAny>> {
    use sqlaero_core::{
        error::ClientErrorCode,
        protocol::CapabilityFlags,
        result::decode::{self, Plan},
        result::text::{Receiver, Response},
        session::query::QueryError,
    };
    let py = module.py();
    let Some(data) = data else {
        return Ok(py.None().into_bound(py));
    };
    // Six labels (catalog def and five empty labels), then the ordinary
    // twelve-byte fixed ColumnDefinition payload. All storage is initialized.
    let mut metadata = [
        3, b'd', b'e', b'f', 0, 0, 0, 0, 0, 12, 0, 0, 0, 0, 0, 0, type_code, 0, 0, decimals, 0, 0,
    ];
    metadata[10..12].copy_from_slice(&collation_id.to_le_bytes());
    metadata[12..16].copy_from_slice(&length.to_le_bytes());
    metadata[17..19].copy_from_slice(&flags.to_le_bytes());
    let failure = |error| errors::query(py, QueryError::Result(error));
    let capabilities = CapabilityFlags::CLIENT_PROTOCOL_41 | CapabilityFlags::CLIENT_DEPRECATE_EOF;
    let mut receiver = Receiver::isolated(capabilities, 1_000_000).map_err(failure)?;
    receiver.push(&[1]).map_err(failure)?;
    receiver.push(&metadata).map_err(failure)?;
    let Some(Response::Rows(rows)) = receiver.push(&[0xfe, 0, 0, 2, 0, 0, 0]).map_err(failure)?
    else {
        return Err(errors::client(
            py,
            ClientErrorCode::InternalState,
            "private binary metadata fixture did not produce a column",
        ));
    };
    let native = sqlaero_core::protocol::binary::value(&rows.columns[0], data.as_bytes())
        .map_err(|error| errors::wire(py, error))?;
    let owner = errors::attribute(module.as_any(), c"_scalar_types")?;
    let types = output_types_from_owner(&owner)?;
    let plan = Plan::new(
        type_code,
        flags,
        collation_id,
        length,
        decode::Options {
            decode_json,
            decode_set,
            decode_bit,
            use_decimal,
            use_timedelta,
            decode_text_strict,
            decode_date_strict,
        },
    )
    .with_decimals(decimals);
    output::value(py, native, plan, types.get(), None)
}

/// Exercise the real diagnostic decoder with complete real-format responses.
/// The shared Receiver owns protocol validation; no metadata-name snapshots,
/// transport, Cursor or alternate protocol parser are constructed here.
#[pyfunction]
#[pyo3(pass_module, signature = (packets, *, strict=true))]
fn _warnings_from_packets<'py>(
    module: &Bound<'py, PyModule>,
    packets: &Bound<'py, pyo3::types::PyList>,
    strict: bool,
) -> PyResult<Bound<'py, pyo3::types::PyTuple>> {
    use sqlaero_core::protocol::CapabilityFlags;
    use sqlaero_core::result::decode::Options;
    use sqlaero_core::result::text::{Receiver, Response};
    use sqlaero_core::session::query::QueryError;
    use sqlaero_core::transport::deadline::IoBudget;
    let py = module.py();
    let caps = CapabilityFlags::CLIENT_PROTOCOL_41 | CapabilityFlags::CLIENT_DEPRECATE_EOF;
    let mut receiver = Receiver::isolated(caps, 256 * 1024 * 1024)
        .map_err(|error| errors::query(py, QueryError::Result(error)))?;
    let mut complete = None;
    for index in 0..packets.len() {
        if complete.is_some() {
            return Err(errors::builtin_message::<PyValueError>(
                py,
                "packet fixture contains a second response",
            ));
        }
        let packet = packets.get_item(index)?.cast_into::<PyBytes>()?;
        complete = receiver
            .push(packet.as_bytes())
            .map_err(|error| errors::query(py, QueryError::Result(error)))?;
        py.check_signals()?;
    }
    let Some(Response::Rows(rows)) = complete else {
        return Err(errors::builtin_message::<PyValueError>(
            py,
            "packet fixture has no complete diagnostic row response",
        ));
    };
    let owner = module.getattr(PyString::from_bytes(py, b"_scalar_types")?)?;
    let types = output_types_from_owner(&owner)?;
    let options = Options {
        decode_text_strict: strict,
        ..Options::default()
    };
    let budget = IoBudget::new(
        sqlaero_core::transport::deadline::TimeoutKind::Operation,
        None,
        None,
        None,
    );
    diagnostics::warnings(py, rows, types.get(), options, &budget)
}

/// Exercise the production buffered Reader using complete real-format packets.
/// It does not open a network connection or expose a second public Cursor API.
#[pyfunction]
#[pyo3(pass_module, signature = (packets, *, name_collation_id=255, decode_json=false, decode_set=false, decode_bit=false, use_decimal=true, use_timedelta=true, decode_text_strict=true, decode_date_strict=true))]
#[expect(
    clippy::too_many_arguments,
    reason = "private packet fixture supplies the exact execute-time output policy"
)]
fn _rows_from_packets(
    module: &Bound<'_, PyModule>,
    packets: &Bound<'_, pyo3::types::PyList>,
    name_collation_id: u16,
    decode_json: bool,
    decode_set: bool,
    decode_bit: bool,
    use_decimal: bool,
    use_timedelta: bool,
    decode_text_strict: bool,
    decode_date_strict: bool,
) -> PyResult<reader::Reader> {
    use sqlaero_core::{
        protocol::CapabilityFlags,
        result::text::{Receiver, Response},
    };
    let py = module.py();
    let capabilities = CapabilityFlags::CLIENT_PROTOCOL_41 | CapabilityFlags::CLIENT_DEPRECATE_EOF;
    let mut collector = Receiver::isolated(capabilities, 256 * 1024 * 1024)
        .map_err(|error| crate::errors::builtin_message::<PyValueError>(py, error.to_string()))?;
    let mut complete = None;
    for index in 0..packets.len() {
        if complete.is_some() {
            return Err(crate::errors::builtin_message::<PyValueError>(
                py,
                "packet fixture contains a second response",
            ));
        }
        let packet = packets.get_item(index)?.cast_into::<PyBytes>()?;
        complete = collector.push(packet.as_bytes()).map_err(|error| {
            crate::errors::builtin_message::<PyValueError>(py, error.to_string())
        })?;
        py.check_signals()?;
    }
    let response = complete.ok_or_else(|| {
        crate::errors::builtin_message::<PyValueError>(
            py,
            "packet fixture has no complete response",
        )
    })?;
    let types = module
        .getattr(PyString::from_bytes(module.py(), b"_scalar_types")?)?
        .cast_into::<input::ScalarTypes>()?;
    let result = reader::Reader::empty(types.get().output_types().clone_ref(py));
    let options = sqlaero_core::result::decode::Options {
        decode_json,
        decode_set,
        decode_bit,
        use_decimal,
        use_timedelta,
        decode_text_strict,
        decode_date_strict,
    };
    match response {
        Response::Rows(rows) => result.install(
            py,
            rows,
            options,
            sqlaero_core::charset::output::OutputCodec::for_collation(name_collation_id),
        )?,
        _ => result.clear_result(py)?,
    }
    Ok(result)
}

#[pymodule(gil_used = false)]
fn _sqlaero(module: &Bound<'_, PyModule>) -> PyResult<()> {
    errors::register(module)?;
    module.add(
        "_scalar_types",
        Py::new(module.py(), input::ScalarTypes::new(module.py())?)?,
    )?;
    module.add_function(wrap_pyfunction!(_parse_size, module)?)?;
    module.add_function(wrap_pyfunction!(_decode_json, module)?)?;
    module.add_class::<target::json::Json>()?;
    module.add_class::<target::mysql::column::Column>()?;
    module.add_class::<target::mysql::custom_escape::CustomEscape>()?;
    target::mysql::sql_func::register(module)?;
    target::mysql::sql_intv::register(module)?;
    target::mysql::sql_type::register(module)?;
    module.add_function(wrap_pyfunction!(target::json::json_dumps, module)?)?;
    module.add_function(wrap_pyfunction!(_encode_scalar, module)?)?;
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
    module.add_function(wrap_pyfunction!(_warnings_from_packets, module)?)?;
    module.add_class::<_EncodedValue>()?;
    module.add_class::<_ValueEncoder>()?;
    module.add_function(wrap_pyfunction!(_encode_value, module)?)?;
    module.add_function(wrap_pyfunction!(_prepare_encoder, module)?)?;
    module.add_function(wrap_pyfunction!(_decode_text, module)?)?;
    module.add_function(wrap_pyfunction!(_bind_sql, module)?)?;
    module.add_function(wrap_pyfunction!(_decode_field, module)?)?;
    module.add_function(wrap_pyfunction!(_decode_binary_field, module)?)?;
    module.add_class::<reader::Reader>()?;
    module.add_class::<metadata::Columns>()?;
    module.add_class::<metadata::ColumnInfo>()?;
    module.add_class::<config::Ssl>()?;
    module.add_class::<compression::Compression>()?;
    module.add_function(wrap_pyfunction!(compression::_parse_compression, module)?)?;
    module.add_class::<tls_info::TlsInfo>()?;
    module.add_class::<tls_info::TlsCertificate>()?;
    module.add_class::<connection::Connection>()?;
    module.add_class::<cursor::Cursor>()?;
    module.add_class::<cursor::DictCursor>()?;
    module.add_class::<cursor::SSCursor>()?;
    module.add_class::<cursor::SSDictCursor>()?;
    module.add_class::<transaction::Transaction>()?;
    module.add_class::<retry::RetryRule>()?;
    module.add_class::<retry::Retry>()?;
    module.add_class::<retry::RetryAttempt>()?;
    module.add_class::<retry::RetryIterator>()?;
    module.add_function(wrap_pyfunction!(connection::connect, module)?)?;
    module.add_function(wrap_pyfunction!(_rows_from_packets, module)?)?;
    Ok(())
}
