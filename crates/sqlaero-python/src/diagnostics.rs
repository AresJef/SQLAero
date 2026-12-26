//! Explicit diagnostics from current response metadata, without Cursor state.

use crate::{control, errors, output, types::OutputTypes};
use pyo3::prelude::*;
use pyo3::types::PyTuple;
use sqlaero_core::charset::output::OutputCodec;
use sqlaero_core::error::ClientErrorCode;
use sqlaero_core::protocol::framing::WireError;
use sqlaero_core::result::{
    decode::{Kind, Options, Plan},
    text::Buffered,
    value::RowEncoding,
};
use sqlaero_core::transport::deadline::IoBudget;

/// Decode only the actual SHOW WARNINGS fields. No result-name snapshot,
/// historical codec, Reader installation or preliminary SQL is involved.
pub(crate) fn warnings<'py>(
    py: Python<'py>,
    rows: Buffered,
    types: &OutputTypes,
    options: Options,
    budget: &IoBudget,
) -> PyResult<Bound<'py, PyTuple>> {
    control::check(py, budget)?;
    if rows.encoding != RowEncoding::Text || rows.columns.len() != 3 {
        return Err(errors::wire(
            py,
            WireError::Malformed("SHOW WARNINGS did not return three text-protocol columns"),
        ));
    }
    let plans: [Plan; 3] = std::array::from_fn(|index| {
        let column = &rows.columns[index];
        Plan::new(
            column.type_code,
            column.flags,
            column.collation_id,
            column.column_length,
            options,
        )
    });
    for (column, plan) in plans.iter().enumerate() {
        if column == 1 {
            if !matches!(plan.kind, Kind::Integer { .. }) {
                return Err(errors::wire(
                    py,
                    WireError::Malformed("SHOW WARNINGS Code is not an integer column"),
                ));
            }
        } else if !matches!(plan.kind, Kind::Text) {
            return Err(errors::client(
                py,
                ClientErrorCode::UnsupportedCharset,
                "SHOW WARNINGS text lacks a reliable supported text-column encoding",
            ));
        } else if let OutputCodec::Unknown(id) = plan.text {
            return Err(output::unknown_collation(py, id));
        }
    }
    let mut result = Vec::new();
    result
        .try_reserve(rows.row_count)
        .map_err(|_| errors::memory_error(py))?;
    for index in 0..rows.row_count {
        control::check(py, budget)?;
        let fields = rows.row(index).ok_or_else(|| {
            errors::wire(
                py,
                WireError::Malformed("SHOW WARNINGS row locations are unavailable"),
            )
        })?;
        let decode = |column: usize| -> PyResult<Bound<'py, PyAny>> {
            let bytes = fields[column]
                .get(fields.bytes)
                .map_err(|error| errors::wire(py, error))?
                .ok_or_else(|| {
                    errors::wire(
                        py,
                        WireError::Malformed("SHOW WARNINGS contains an unexpected NULL field"),
                    )
                })?;
            output::field_checked(
                py,
                bytes,
                plans[column],
                types,
                Some(rows.scope()),
                Some(budget),
            )
            .inspect_err(|error| {
                errors::note_format(
                    py,
                    error,
                    format_args!("while decoding SHOW WARNINGS row {index}, column {column}"),
                );
            })
        };
        let entry = crate::py_util::tuple_from_ready(py, [decode(0)?, decode(1)?, decode(2)?])?;
        result.push(entry.into_any().unbind());
    }
    control::check(py, budget)?;
    crate::py_util::tuple_from_ready_vec(py, result)
}
