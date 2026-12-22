//! One immutable schema for all fetches from a result.
#![deny(unsafe_code)]
use super::{Code, invalid, overflow, reserve};
use crate::connection::OpError;
use crate::{errors, metadata::Snapshot, output, providers::ColumnarProvider, reader::column_plan};
use arrow_schema::{DataType as D, Field, Schema, SchemaRef, TimeUnit::Microsecond};
use pyo3::{prelude::*, types::PyString};
use sqlaero_core::{
    charset::output::OutputCodec,
    memory::Reservation,
    result::{
        decode::{Kind, Options, Plan},
        text::{Column, Columns},
    },
};
use std::sync::Arc;

pub(super) struct ColumnarKind {
    pub(super) decode: Plan,
    pub(super) dtype: D,
}

pub(crate) struct ColumnarPlan {
    pub(super) schema: SchemaRef,
    pub(crate) target: ColumnarProvider,
    pub(super) kinds: Vec<ColumnarKind>,
    _charge: Reservation,
}

impl ColumnarPlan {
    /// Use the same frozen text decoder for sizing and materialization.
    pub(super) fn text_codec(&self, index: usize) -> OutputCodec {
        self.kinds[index].decode.text
    }

    /// Fixed bridge allowance per batch, including one for an empty stream.
    /// Add the per-node Polars estimates for the actual prefix separately.
    pub(super) fn bridge_descriptor_bytes(&self) -> Option<usize> {
        // Include the stream header and room for nested array/schema pairs,
        // their release state, and batch-local layout and token vectors.
        self.kinds.len().checked_mul(4096)?.checked_add(1024)
    }

    #[cfg(test)]
    pub(crate) fn freeze(
        py: Python<'_>,
        snapshot: &Snapshot,
        columns: &Columns,
        options: Options,
        target: ColumnarProvider,
    ) -> PyResult<Self> {
        Self::for_delivery(py, snapshot, columns, options, target).map_err(Into::into)
    }
    /// Freeze the same deduplicated keys exposed by Columns.keys, even for no rows.
    pub(crate) fn for_delivery(
        py: Python<'_>,
        snapshot: &Snapshot,
        columns: &Columns,
        options: Options,
        target: ColumnarProvider,
    ) -> Result<Self, OpError> {
        // Resolve fallible keys before the Python tuple cache erases signal provenance.
        if !columns.is_empty() {
            snapshot.prepared_keys(py)?;
        }
        let keys = snapshot.key_tuple(py)?;
        let mut names = reserve(py, keys.len())?;
        for key in keys.iter() {
            names.push(key.cast_into::<PyString>().map_err(PyErr::from)?);
        }
        Self::build(py, &names, columns, options, target)
    }
    #[cfg(test)]
    pub(super) fn with_names(
        py: Python<'_>,
        names: &[Bound<'_, PyString>],
        columns: &Columns,
        options: Options,
        target: ColumnarProvider,
    ) -> PyResult<Self> {
        Self::build(py, names, columns, options, target).map_err(Into::into)
    }
    fn build(
        py: Python<'_>,
        names: &[Bound<'_, PyString>],
        columns: &Columns,
        options: Options,
        target: ColumnarProvider,
    ) -> Result<Self, OpError> {
        if names.len() != columns.len() {
            return Err(invalid(py, "column key count mismatch").into());
        }
        // Reserve the plan, fields and nested schema nodes before construction.
        let mut bytes = columns
            .len()
            .checked_mul(1024)
            .ok_or_else(|| overflow(py))?;
        for (index, key) in names.iter().enumerate() {
            let name = key.to_str().map_err(|e| {
                if e.is_instance_of::<pyo3::exceptions::PyUnicodeEncodeError>(py) {
                    bad_name(py, index)
                } else {
                    e
                }
            })?;
            if name.contains('\0') {
                return Err(bad_name(py, index).into());
            }
            bytes = bytes.checked_add(name.len()).ok_or_else(|| overflow(py))?;
        }
        let charge = columns
            .scope()
            .charge(bytes)
            .map_err(|e| output::memory(py, e))?;
        let mut fields = reserve(py, columns.len())?;
        let mut kinds = reserve(py, columns.len())?;
        for (i, (key, col)) in names.iter().zip(columns.iter()).enumerate() {
            if i.is_multiple_of(64) {
                py.check_signals().map_err(OpError::Signal)?;
            }
            let decode = column_plan(col, options);
            let dtype = data_type(py, col, decode, target).inspect_err(|e| {
                errors::note_format(py, e, format_args!("while freezing result column {i}"))
            })?;
            fields.push(Field::new(key.to_str()?, dtype.clone(), true));
            kinds.push(ColumnarKind { decode, dtype });
        }
        Ok(Self {
            schema: Arc::new(Schema::new(fields)),
            target,
            kinds,
            _charge: charge,
        })
    }
}
fn bad_name(py: Python<'_>, index: usize) -> PyErr {
    errors::client_format(
        py,
        Code::DecodeContent,
        format_args!("column {index} requires a UTF-8 name without embedded NUL"),
    )
}
fn data_type(py: Python<'_>, col: &Column, plan: Plan, target: ColumnarProvider) -> PyResult<D> {
    let list = |dtype| D::List(Arc::new(Field::new("item", dtype, false)));
    Ok(match plan.kind {
        Kind::Integer { unsigned, bits } => match (unsigned, bits) {
            (true, 8) => D::UInt8,
            (true, 16) => D::UInt16,
            (true, 24 | 32) => D::UInt32,
            (true, 64) => D::UInt64,
            (false, 8) => D::Int8,
            (false, 16) => D::Int16,
            (false, 24 | 32) => D::Int32,
            (false, 64) => D::Int64,
            _ => return Err(invalid(py, "invalid integer width")),
        },
        Kind::Year => D::UInt16,
        Kind::Float32 => D::Float32,
        Kind::Float64 | Kind::Decimal { exact: false } => D::Float64,
        Kind::Decimal { exact: true } => match col.arrow_decimal_precision_scale() {
            Some((p @ 1..=38, s)) => D::Decimal128(p, s),
            Some((p @ 39..=76, s)) if target != ColumnarProvider::Polars => D::Decimal256(p, s),
            Some((39..=76, _)) => {
                return Err(errors::client(
                    py,
                    Code::OutputUnsupported,
                    "Polars cannot represent Decimal256. Use CAST, use_decimal=False, ArrowCursor or PandasCursor.",
                ));
            }
            _ => {
                return Err(errors::client(
                    py,
                    Code::OutputUnsupported,
                    "Unreliable decimal precision or scale. Use CAST or use_decimal=False.",
                ));
            }
        },
        Kind::Date { .. } => D::Date32,
        Kind::Datetime { .. } => D::Timestamp(Microsecond, None),
        Kind::Time { duration: true } => D::Duration(Microsecond),
        Kind::Time { duration: false } => D::Time64(Microsecond),
        Kind::Bit { integer: true, .. } => D::UInt64,
        Kind::Bit { integer: false, .. } | Kind::Bytes => D::Binary,
        Kind::Text | Kind::Set => {
            if let OutputCodec::Unknown(id) = plan.text {
                return Err(output::unknown_collation(py, id));
            }
            if matches!(plan.kind, Kind::Set) {
                list(D::Utf8)
            } else {
                D::Utf8
            }
        }
        Kind::Json => {
            return Err(errors::client(
                py,
                Code::OutputUnsupported,
                "Columnar output requires decode_json=False.",
            ));
        }
        Kind::Geometry => D::Struct(
            vec![
                Field::new("srid", D::UInt32, false),
                Field::new("wkb", D::Binary, false),
            ]
            .into(),
        ),
        Kind::Vector => list(D::Float32),
        Kind::Null => D::Null,
    })
}
