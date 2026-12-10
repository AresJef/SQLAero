//! Immediate target consumption of shared provider facts at the Python boundary.
//!
//! A source acquires values once. Targets own encoding, layout and policy; no
//! SQL context is passed to a source reader or fabricated for JSON.

use super::source::PreparedSource;
use crate::control::Checkpoint;
use crate::errors;
use pyo3::exceptions::{PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::PyString;
use sqlaero_core::bind::{scalar::ScalarError, value::ValueError};
use sqlaero_core::charset::codec::CodecError;
use sqlaero_core::error::ClientErrorCode;
use sqlaero_core::json::Error as JsonError;
use sqlaero_transcode::value::{ChunkRef, ScalarRef};

/// A target failure produced without invoking Python while an external native
/// source is borrowed. Normalize it only after that borrow has ended.
pub(crate) enum NativeFailure {
    Mysql(ValueError),
    Json(JsonError),
}

impl NativeFailure {
    pub(crate) fn python(self, py: Python<'_>) -> PyErr {
        match self {
            Self::Mysql(error) => mysql_failure(py, error),
            Self::Json(error) => json_failure(py, error),
        }
    }
}

pub(crate) fn mysql_failure(py: Python<'_>, error: ValueError) -> PyErr {
    match error {
        ValueError::UtcRequired => {
            errors::client(py, ClientErrorCode::SessionState, error.to_string())
        }
        ValueError::Scalar(ScalarError::Wire(error)) => errors::wire(py, error),
        ValueError::Scalar(ScalarError::Range(message)) => {
            errors::client(py, ClientErrorCode::NumericRange, message)
        }
        ValueError::Calendar(error) => errors::builtin_format::<PyValueError>(
            py,
            format_args!("invalid calendar components with UTC offset: {error}"),
        ),
        ValueError::Wire(error) | ValueError::Encoding(CodecError::Wire(error)) => {
            errors::wire(py, error)
        }
        ValueError::Encoding(error) => {
            errors::builtin_message::<PyValueError>(py, error.to_string())
        }
    }
}

fn json_failure(py: Python<'_>, error: JsonError) -> PyErr {
    match error {
        JsonError::Unsupported(name) => errors::builtin_format::<PyTypeError>(
            py,
            format_args!("JSON serialization does not support {name}"),
        ),
        JsonError::NonFinite | JsonError::Depth | JsonError::Range(_) => {
            errors::builtin_format::<PyValueError>(py, format_args!("{error}"))
        }
        JsonError::Capacity(_) => errors::memory_error(py),
        JsonError::State(_) => errors::message(py, format_args!("{error}"))
            .map_or_else(|error| error, |message| errors::internal_state(py, message)),
    }
}

/// Native source schema information, independent of any target's admission.
#[derive(Clone, Copy)]
pub(crate) enum Schema {
    Binary,
}

/// Nonreused identity for one native text domain. A target can retain bytes
/// after its source advances without retaining foreign buffers or trusting a
/// recycled address. Exhaustion simply disables this optional reuse path.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct TextIdentity(std::num::NonZeroU64);
impl TextIdentity {
    pub(crate) fn new() -> Option<Self> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(1);
        NEXT.try_update(Ordering::Relaxed, Ordering::Relaxed, |value| {
            value.checked_add(1)
        })
        .ok()
        .and_then(std::num::NonZeroU64::new)
        .map(Self)
    }
}

/// An already resolved stable native text label. The public native owner
/// remains at the attached boundary; pure writers never retain it.
/// The channel is a positional hint, never a type or formatting policy.
#[derive(Clone, Copy)]
pub(crate) struct TextReference<'a> {
    pub(crate) identity: Option<TextIdentity>,
    pub(crate) values: &'a super::arrow::ArrayRef,
    pub(crate) index: usize,
    pub(crate) channel: usize,
}

/// Work charged by the original scalar path, in order of consumption.
#[derive(Clone, Copy)]
pub(crate) enum ChunkWork<'a> {
    /// A positive, fixed charge per position.
    Uniform(usize),
    /// One unit for the mask, and one more when reading a present value.
    Nullable(&'a [bool]),
}

impl ChunkWork<'_> {
    pub(crate) fn at(self, index: usize) -> usize {
        match self {
            Self::Uniform(work) => work,
            Self::Nullable(present) => 1 + usize::from(present[index]),
        }
    }

    pub(crate) fn total(self, len: usize) -> Option<usize> {
        match self {
            Self::Uniform(work) => work.checked_mul(len),
            Self::Nullable(present) => len.checked_add(present.iter().filter(|&&bit| bit).count()),
        }
    }

    /// Return the end and charge for a suffix that can fit before a checkpoint.
    pub(crate) fn before_checkpoint(
        self,
        start: usize,
        end: usize,
        capacity: usize,
    ) -> (usize, usize) {
        match self {
            Self::Uniform(work) => {
                let count = (end - start).min(capacity / work);
                (start + count, count * work)
            }
            Self::Nullable(present) => {
                let mut next = start;
                let mut charge = 0;
                for &bit in &present[start..end] {
                    let work = 1 + usize::from(bit);
                    if charge + work > capacity {
                        break;
                    }
                    charge += work;
                    next += 1;
                }
                (next, charge)
            }
        }
    }
}

/// Preserve the scalar source's existing permission to preview a vector value.
#[derive(Clone, Copy)]
pub(crate) enum VectorDiagnostic {
    Omit,
    Preview,
}

impl VectorDiagnostic {
    pub(crate) fn write(
        self,
        sink: &mut dyn ProviderSink,
        py: Python<'_>,
        value: ScalarRef<'_>,
    ) -> PyResult<()> {
        match self {
            Self::Omit => sink.scalar(py, value),
            Self::Preview => sink.vector_value(py, value),
        }
    }
}

/// Consume borrowed facts before returning. Python references never leave this
/// attached boundary, and sources retain no target-formatted answers.
pub(crate) trait ProviderSink {
    /// Consume a bounded window of Rust-owned or intrinsically stable values.
    /// Charge the same per-position work as a cell read. A provider must end
    /// external buffer borrows before calling this checkpoint-capable method.
    fn write_chunk(
        &mut self,
        py: Python<'_>,
        start_index: usize,
        chunk: ChunkRef<'_>,
        work: ChunkWork<'_>,
        diagnostic: VectorDiagnostic,
    ) -> PyResult<()>;

    /// Frame a vector position before acquiring a value that needs live
    /// validation. The target retains the position if acquisition or writing fails.
    fn with_vector_item(
        &mut self,
        py: Python<'_>,
        index: usize,
        consume: &mut dyn FnMut(&mut dyn ProviderSink) -> PyResult<()>,
    ) -> PyResult<()>;

    /// Write one already framed vector value from owned data.
    fn vector_value(&mut self, py: Python<'_>, value: ScalarRef<'_>) -> PyResult<()> {
        self.scalar(py, value)
    }

    /// Optional reuse of stable native text. JSON/prepared targets decline
    /// SQL byte reuse and consume the same already referenced scalar facts.
    fn referenced_text(
        &mut self,
        _py: Python<'_>,
        _reference: TextReference<'_>,
        _budget: &dyn Checkpoint,
    ) -> PyResult<bool> {
        Ok(false)
    }
    /// Accept an already selected native integer window as one array.
    /// Targets that own another layout may use the usual projected cells.
    fn signed_slice(
        &mut self,
        _py: Python<'_>,
        _slice: &super::arrow::SignedSlice<'_>,
    ) -> PyResult<bool> {
        Ok(false)
    }
    fn needs_field_names(&self) -> bool {
        false
    }
    /// Whether source-aware UTC storage needs its original local offset too.
    /// Positional MySQL consumes the original UTC ticks without that protocol.
    fn needs_local_offsets(&self) -> bool {
        false
    }

    fn source(
        &mut self,
        source: &mut dyn PreparedSource<'_>,
        budget: &dyn Checkpoint,
    ) -> PyResult<()>;
    fn schema(&mut self, py: Python<'_>, schema: Schema) -> PyResult<()>;
    fn checkpoint(&mut self, py: Python<'_>, work: usize) -> PyResult<()>;
    fn native_scalar(&mut self, value: ScalarRef<'_>) -> Result<(), NativeFailure>;
    fn scalar(&mut self, py: Python<'_>, value: ScalarRef<'_>) -> PyResult<()> {
        self.native_scalar(value).map_err(|error| error.python(py))
    }
    fn float(&mut self, py: Python<'_>, value: f64) -> PyResult<()> {
        self.scalar(py, ScalarRef::Float(value))
    }
    fn signed(&mut self, py: Python<'_>, value: i64) -> PyResult<()> {
        self.scalar(py, ScalarRef::Signed(value))
    }
    fn native_text_start(&mut self, length: usize) -> Result<(), NativeFailure>;
    fn native_text_fragment(&mut self, value: &str) -> Result<(), NativeFailure>;
    fn native_text_end(&mut self) -> Result<(), NativeFailure>;
    fn text_encoding(&self) -> &'static str;
    fn python(&mut self, value: &Bound<'_, PyAny>, child: Option<usize>) -> PyResult<()>;
    fn text(&mut self, value: &Bound<'_, PyString>, budget: &dyn Checkpoint) -> PyResult<()>;
    fn text_utf8(&mut self, py: Python<'_>, value: &str, budget: &dyn Checkpoint) -> PyResult<()>;
    fn text_minimum(&self, py: Python<'_>, characters: usize) -> PyResult<()>;
    fn binary_minimum(&self, py: Python<'_>, length: usize) -> PyResult<()>;
    fn bytes_start(&mut self, py: Python<'_>, length: usize) -> PyResult<()>;
    fn bytes_fragment(&mut self, py: Python<'_>, value: &[u8]) -> PyResult<()>;
    fn bytes_end(&mut self, py: Python<'_>) -> PyResult<()>;

    /// Reuse a label selected from an otherwise ordinary scalar column.
    fn referenced_label(
        &mut self,
        py: Python<'_>,
        reference: TextReference<'_>,
        budget: &dyn Checkpoint,
    ) -> PyResult<bool> {
        self.referenced_text(py, reference, budget)
    }
}
