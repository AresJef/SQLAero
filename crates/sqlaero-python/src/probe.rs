//! Private installation, protocol fixture, and measurement probes.

use crate::{config, diagnostics, errors, input, json, output, py_util, reader, target};
use pyo3::exceptions::{PyUnicodeDecodeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyString};

/// Exercise the shared native size parser through the installed extension.
///
/// This private installation probe is not a public configuration API.
#[pyfunction]
pub(crate) fn _parse_size(py: Python<'_>, value: &str) -> PyResult<usize> {
    sqlaero_core::config::size::parse_size(value)
        .map_err(|error| errors::builtin_format::<PyValueError>(py, format_args!("{error}")))
}

/// Exercise the single-pass output decoder before result-set integration.
#[pyfunction]
pub(crate) fn _decode_json<'py>(py: Python<'py>, data: &[u8]) -> PyResult<Bound<'py, PyAny>> {
    json::decode(py, data).map_err(json::DecodeFailure::into_python)
}

/// Exercise the actual native scalar reader/writer before SQL binding is wired.
/// The returned bytes are diagnostic output, never per-value SQL Python str.
#[pyfunction]
#[pyo3(pass_module, signature = (data, *, utc_confirmed=true, limit=67108864, charset=None, no_backslash=false))]
pub(crate) fn _encode_scalar<'py>(
    module: &Bound<'py, PyModule>,
    data: &Bound<'py, PyAny>,
    utc_confirmed: bool,
    limit: usize,
    charset: Option<&str>,
    no_backslash: bool,
) -> PyResult<Bound<'py, PyBytes>> {
    let py = module.py();
    let owner = input::ScalarTypes::from_module(module)?;
    let types = owner.get();
    let mut request = Vec::new();
    let context = crate::probe::context(py, charset, no_backslash, false, utc_confirmed, limit)?;
    target::mysql::scalar::write(types, data, &mut request, &context, None)?;
    Ok(py_util::bytes(module.py(), &request)?.cast_into()?)
}

/// Own the actual native writer output; conversion is only for untimed checks.
#[pyclass(frozen, module = "sqlaero._sqlaero")]
pub(crate) struct _EncodedValue {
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
pub(crate) fn _encode_value(
    module: &Bound<'_, PyModule>,
    data: &Bound<'_, PyAny>,
    no_backslash: bool,
) -> PyResult<_EncodedValue> {
    _prepare_encoder(module, no_backslash)?.encode(data)
}

/// Retain the same prepared charset/type context as a real Connection.
#[pyclass(frozen, module = "sqlaero._sqlaero")]
pub(crate) struct _ValueEncoder {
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
pub(crate) fn _prepare_encoder(
    module: &Bound<'_, PyModule>,
    no_backslash: bool,
) -> PyResult<_ValueEncoder> {
    let py = module.py();
    let types = input::ScalarTypes::from_module(module)?.unbind();
    let context = crate::probe::context(py, None, no_backslash, false, true, 67108864)?;
    Ok(_ValueEncoder { types, context })
}

/// Validate the actual strict native codec before lazy row decoding is wired.
#[pyfunction]
#[pyo3(signature = (data, *, charset="utf8mb4"))]
pub(crate) fn _decode_text<'py>(
    data: &Bound<'py, PyBytes>,
    charset: &str,
) -> PyResult<Bound<'py, PyString>> {
    use sqlaero_core::charset::{
        codec::{Codec, CodecError},
        resolve,
    };
    let py = data.py();
    let codec = Codec::new(
        resolve(Some(charset), None)
            .map_err(|error| errors::builtin_format::<PyValueError>(py, format_args!("{error}")))?
            .charset,
    );
    match codec.decode(data.as_bytes()) {
        Ok(text) => PyString::from_bytes(py, text.as_bytes()),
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
        Err(error) => Err(errors::client_format(
            py,
            sqlaero_core::error::ClientErrorCode::UnsupportedCharset,
            format_args!("{error}"),
        )),
    }
}

pub(crate) const DEFAULT_LIMIT: usize = 67_108_864;

pub(crate) fn binding_context(
    py: Python<'_>,
    charset: Option<&Bound<'_, PyAny>>,
    no_backslash: config::Argument<'_>,
    limit: usize,
) -> PyResult<sqlaero_core::bind::Context> {
    let charset = charset.map(|v| v.extract::<&str>()).transpose()?;
    let mut context = context(py, charset, false, false, true, limit)?;
    context.no_backslash_escapes = no_backslash
        .0
        .as_ref()
        .map_or(Ok(false), |v| config::boolean(v, "no_backslash"))?;
    Ok(context)
}

pub(crate) fn binding_limit(limit: config::Argument<'_>) -> PyResult<usize> {
    limit.0.as_ref().map_or(Ok(DEFAULT_LIMIT), |value| {
        config::nonneg_int(value, "limit")?.extract()
    })
}

/// Return actual native COM_QUERY requests from the incremental binder.
/// Production executes one prepared request before asking for the next row;
/// this private correctness probe only materializes the final request bytes.
#[pyfunction]
#[pyo3(pass_module, signature = (sql, args, *, many=crate::config::Argument::default(), itemize=crate::config::Argument::default(), charset=None, no_backslash=crate::config::Argument::default(), ansi_quotes=crate::config::Argument::default(), timeout_ns=None, limit=crate::config::Argument::default()))]
#[expect(
    clippy::too_many_arguments,
    reason = "private probe mirrors the separately specified binding controls"
)]
pub(crate) fn _bind_sql<'py>(
    module: &Bound<'py, PyModule>,
    sql: &Bound<'py, PyString>,
    args: &Bound<'py, PyAny>,
    many: crate::config::Argument<'py>,
    itemize: crate::config::Argument<'py>,
    charset: Option<&Bound<'py, PyAny>>,
    no_backslash: crate::config::Argument<'py>,
    ansi_quotes: crate::config::Argument<'py>,
    timeout_ns: Option<&Bound<'py, PyAny>>,
    limit: crate::config::Argument<'py>,
) -> PyResult<Bound<'py, pyo3::types::PyList>> {
    use crate::target::mysql::binding;
    use sqlaero_core::transport::deadline::{IoBudget, TimeoutKind};
    let py = module.py();
    binding::root_structure(args)?;
    let (many, itemize) = binding::flags(many.0.as_ref(), itemize.0.as_ref())?;
    let mut context = binding_context(py, charset, no_backslash, DEFAULT_LIMIT)?;
    context.ansi_quotes = ansi_quotes
        .0
        .as_ref()
        .map_or(Ok(false), |v| config::boolean(v, "ansi_quotes"))?;
    let timeout_ns = timeout_ns
        .map(|v| config::nonneg_int(v, "timeout_ns")?.extract::<u64>())
        .transpose()?;
    context.limit = binding_limit(limit)?;
    let origin = IoBudget::new(
        TimeoutKind::Operation,
        timeout_ns.map(std::time::Duration::from_nanos),
        None,
        None,
    );
    let budget = crate::control::Control::local(&origin);
    crate::control::check(py, &budget)?;
    let owner = input::ScalarTypes::from_module(module)?;
    let types = owner.get();
    binding::root_virtual(args, types, &budget)?;
    let mut planner = target::mysql::binding::Planner::new(
        sql,
        Some(args),
        many,
        itemize,
        target::mysql::binding::PlanMode::Text,
        types,
        &budget,
    )?;
    let output = py_util::list(py, [])?;
    while let Some(request) = planner.next(py, &context, &budget)? {
        output.append(py_util::bytes(py, &request.bytes)?)?;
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
pub(crate) fn _decode_field<'py>(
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
    let owner = input::ScalarTypes::from_module(module)?;
    let types = owner.get().output_types().clone_ref(py);
    let options = sqlaero_core::result::decode::Options {
        decode_geometry: false,
        decode_vector: false,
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
pub(crate) fn _decode_binary_field<'py>(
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
        result::decode::Options,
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
    let column = &rows.columns[0];
    let native = sqlaero_core::protocol::binary::value(column, data.as_bytes())
        .map_err(|error| errors::wire(py, error))?;
    let owner = input::ScalarTypes::from_module(module)?;
    let types = owner.get().output_types().clone_ref(py);
    let plan = reader::column_plan(
        column,
        Options {
            decode_geometry: false,
            decode_vector: false,
            decode_json,
            decode_set,
            decode_bit,
            use_decimal,
            use_timedelta,
            decode_text_strict,
            decode_date_strict,
        },
    );
    output::value(py, native, plan, types.get(), None)
}

fn feed_packets(
    packets: &Bound<'_, pyo3::types::PyList>,
    map_error: impl Fn(sqlaero_core::result::text::ResultError) -> PyErr,
) -> PyResult<Option<sqlaero_core::result::text::Response>> {
    use sqlaero_core::{protocol::CapabilityFlags, result::text::Receiver};
    let py = packets.py();
    let caps = CapabilityFlags::CLIENT_PROTOCOL_41 | CapabilityFlags::CLIENT_DEPRECATE_EOF;
    let mut receiver = Receiver::isolated(caps, 256 * 1024 * 1024).map_err(&map_error)?;
    let mut complete = None;
    for index in 0..packets.len() {
        if complete.is_some() {
            return Err(errors::builtin_message::<PyValueError>(
                py,
                "packet fixture contains a second response",
            ));
        }
        let packet = packets.get_item(index)?.cast_into::<PyBytes>()?;
        complete = receiver.push(packet.as_bytes()).map_err(&map_error)?;
        py.check_signals()?;
    }
    Ok(complete)
}

/// Exercise the real diagnostic decoder with complete real-format responses.
/// The shared Receiver owns protocol validation; no metadata-name snapshots,
/// transport, Cursor or alternate protocol parser are constructed here.
#[pyfunction]
#[pyo3(pass_module, signature = (packets, *, strict=true))]
pub(crate) fn _warnings_from_packets<'py>(
    module: &Bound<'py, PyModule>,
    packets: &Bound<'py, pyo3::types::PyList>,
    strict: bool,
) -> PyResult<Bound<'py, pyo3::types::PyTuple>> {
    use sqlaero_core::result::decode::Options;
    use sqlaero_core::result::text::Response;
    use sqlaero_core::session::query::QueryError;
    use sqlaero_core::transport::deadline::IoBudget;
    let py = module.py();
    let complete = feed_packets(packets, |error| {
        errors::query(py, QueryError::Result(error))
    })?;
    let Some(Response::Rows(rows)) = complete else {
        return Err(errors::builtin_message::<PyValueError>(
            py,
            "packet fixture has no complete diagnostic row response",
        ));
    };
    let owner = input::ScalarTypes::from_module(module)?;
    let types = owner.get().output_types().clone_ref(py);
    let options = Options {
        decode_geometry: false,
        decode_vector: false,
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
pub(crate) fn _rows_from_packets(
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
    use sqlaero_core::result::text::Response;
    let py = module.py();
    let complete = feed_packets(packets, |error| {
        errors::builtin_format::<PyValueError>(py, format_args!("{error}"))
    })?;
    let response = complete.ok_or_else(|| {
        crate::errors::builtin_message::<PyValueError>(
            py,
            "packet fixture has no complete response",
        )
    })?;
    let types = input::ScalarTypes::from_module(module)?;
    let result = reader::Reader::empty(types.get().output_types().clone_ref(py));
    let options = sqlaero_core::result::decode::Options {
        decode_geometry: false,
        decode_vector: false,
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

/// Resolve a probe context using the same defaults for all encoders.
pub(crate) fn context(
    py: Python<'_>,
    charset: Option<&str>,
    no_backslash_escapes: bool,
    ansi_quotes: bool,
    utc_confirmed: bool,
    limit: usize,
) -> PyResult<sqlaero_core::bind::Context> {
    let encoding = sqlaero_core::charset::resolve(charset, None)
        .map_err(|error| errors::builtin_format::<PyValueError>(py, format_args!("{error}")))?;
    Ok(sqlaero_core::bind::Context {
        codec: sqlaero_core::charset::codec::Codec::new(encoding.charset),
        no_backslash_escapes,
        vector_supported: false,
        ansi_quotes,
        utc_confirmed,
        limit,
    })
}
