//! Explicit diagnostics from current response metadata, without Cursor state.

use crate::{errors, output, types::OutputTypes};
use pyo3::prelude::*;
use pyo3::types::{PyInt, PyString, PyTuple};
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
    crate::control::check(py, budget)?;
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
    let mut result = Vec::new();
    result
        .try_reserve(rows.row_count)
        .map_err(|_| errors::memory_error(py))?;
    for index in 0..rows.row_count {
        crate::control::check(py, budget)?;
        let fields = rows.row(index).ok_or_else(|| {
            errors::wire(
                py,
                WireError::Malformed("SHOW WARNINGS row locations are unavailable"),
            )
        })?;
        let decode = |column: usize| -> PyResult<Bound<'py, PyAny>> {
            crate::control::check(py, budget)?;
            let plan = plans[column];
            let expected = if column == 1 {
                matches!(plan.kind, Kind::Integer { .. })
            } else {
                matches!(plan.kind, Kind::Text)
            };
            if !expected {
                return Err(if column == 1 {
                    errors::wire(
                        py,
                        WireError::Malformed("SHOW WARNINGS Code is not an integer column"),
                    )
                } else {
                    errors::client(
                        py,
                        ClientErrorCode::UnsupportedCharset,
                        "SHOW WARNINGS text lacks a reliable supported text-column encoding",
                    )
                });
            }
            let bytes = fields[column]
                .get(&rows.bytes)
                .map_err(|error| errors::wire(py, error))?
                .ok_or_else(|| {
                    errors::wire(
                        py,
                        WireError::Malformed("SHOW WARNINGS contains an unexpected NULL field"),
                    )
                })?;
            let value =
                output::field(py, bytes, plan, types, Some(rows.scope())).inspect_err(|error| {
                    errors::note_format(
                        py,
                        error,
                        format_args!("while decoding SHOW WARNINGS row {index}, column {column}"),
                    );
                })?;
            crate::control::check(py, budget)?;
            let valid = if column == 1 {
                value.is_exact_instance_of::<PyInt>()
            } else {
                value.is_exact_instance_of::<PyString>()
            };
            if !valid {
                return Err(errors::wire(
                    py,
                    WireError::Malformed("SHOW WARNINGS decoded field has an unexpected type"),
                ));
            }
            Ok(value)
        };
        let entry = crate::py_util::tuple_from_ready(py, [decode(0)?, decode(1)?, decode(2)?])?;
        result.push(entry.into_any().unbind());
    }
    crate::control::check(py, budget)?;
    crate::py_util::tuple_from_ready_vec(py, result)
}
