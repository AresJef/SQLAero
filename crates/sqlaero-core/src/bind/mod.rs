//! Native SQL request writing shared by initialization and parameter binding.

pub mod batch;
pub mod scalar;
pub mod sql_func;
pub mod sql_intv;
pub mod sql_type;
pub mod template;
pub mod temporal;
pub mod value;
pub mod writer;

/// One immutable request-time view of confirmed encoding and value policy.
/// Input adaptation uses this snapshot throughout the current native request.
#[derive(Debug, Clone, Copy)]
pub struct Context {
    /// Prepared actual connection encoding; no per-value label parsing.
    pub codec: crate::charset::codec::Codec,
    /// Actual NO_BACKSLASH_ESCAPES value, not a guessed SQL mode.
    pub no_backslash_escapes: bool,
    /// Whether double quotes delimit identifiers in this confirmed context.
    pub ansi_quotes: bool,
    /// Whether UTC is reliably confirmed for this value's execution context.
    /// Statement-local modifiers can invalidate the confirmed session snapshot.
    pub utc_confirmed: bool,
    /// Whether the handshake confirmed MySQL 9.7 or newer.
    pub vector_supported: bool,
    /// Effective native request bound, including command byte when present.
    pub limit: usize,
}
