//! Frozen result layouts and single-use Arrow stream delivery.
#![deny(unsafe_code)]

mod accounting;
mod bridge;
mod builder;
mod schema;
#[cfg(test)]
mod tests;

pub(crate) use self::accounting::{LiveCharges, estimate_polars_bridge_bytes};
pub(crate) use self::bridge::{ColumnarOutput, ColumnarTarget};
pub(crate) use self::builder::RowSlice;
pub(crate) use self::schema::ColumnarPlan;

use crate::{control::Checkpoint, errors};
use pyo3::prelude::*;
use sqlaero_core::{error::ClientErrorCode as Code, memory::Scope};
use std::sync::Arc;

fn invalid(py: Python<'_>, message: &str) -> PyErr {
    errors::client(py, Code::DecodeContent, message)
}
fn overflow(py: Python<'_>) -> PyErr {
    errors::client(
        py,
        Code::ResourceLimit,
        "columnar size exceeds the address space",
    )
}
fn reserve<T>(py: Python<'_>, n: usize) -> PyResult<Vec<T>> {
    let mut values = Vec::new();
    values
        .try_reserve_exact(n)
        .map_err(|_| errors::memory_error(py))?;
    Ok(values)
}

/// Build without advancing any cursor. Commit the position before releasing charges.
pub(crate) fn build_and_export(
    py: Python<'_>,
    plan: &ColumnarPlan,
    rows: &[RowSlice<'_>],
    target: ColumnarTarget<'_>,
    scope: &Arc<Scope>,
    control: Option<&dyn Checkpoint>,
) -> PyResult<ColumnarOutput> {
    build_and_export_tracked(py, plan, rows, target, scope, control, None)
}

/// Share a counter across attempts to observe buffers retained by failed exports.
pub(crate) fn build_and_export_tracked(
    py: Python<'_>,
    plan: &ColumnarPlan,
    rows: &[RowSlice<'_>],
    target: ColumnarTarget<'_>,
    scope: &Arc<Scope>,
    control: Option<&dyn Checkpoint>,
    live: Option<&LiveCharges>,
) -> PyResult<ColumnarOutput> {
    let built = builder::build_tracked(py, plan, rows, scope, control, live)?;
    bridge::export(py, plan, built, target, control)
}
