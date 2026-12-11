//! Incremental input-row adaptation and native positional request assembly.

pub(crate) mod call;
mod dictionary;
mod planner;
mod prepared_display;
mod rows;
mod visit;

pub(crate) use planner::{PlanMode, Planner, PreparedKey, PreparedTemplate, Request, display};
pub(crate) use rows::{Rows, escape};
pub(crate) use visit::encode_value;

#[cfg(test)]
use crate::input::ScalarTypes;
#[cfg(test)]
use pyo3::{prelude::*, types::PyString};
#[cfg(test)]
use sqlaero_core::bind::Context;
#[cfg(test)]
mod prepared_native_tests;
