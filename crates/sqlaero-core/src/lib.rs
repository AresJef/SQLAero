//! SQLAero's native MySQL core, independent of Python and the I/O runtime.
//!
//! Configuration parsing is shared by the binding boundary and native callers.

#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::panic)
)]
#![cfg_attr(not(test), deny(unsafe_code))]

pub mod bind;
pub mod charset;
pub mod config;
pub mod error;
pub mod json;
pub mod memory;
pub mod pool;
pub mod protocol;
pub mod result;
pub mod retry;
pub mod session;
pub mod transport;
