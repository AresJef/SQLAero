//! MySQL parameter layout, binding and scalar emission.

pub(crate) mod binding;
mod cell;
pub(crate) mod probe;
pub(crate) mod scalar;
mod sink;
