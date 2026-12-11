//! Immediate target consumption of shared provider facts at the Python boundary.
//!
//! A source acquires values once. Targets own encoding, layout and policy; no
//! SQL context is passed to a source reader or fabricated for JSON.

use super::source::PreparedSource;
use crate::control::Checkpoint;
use pyo3::exceptions::PyTypeError;
use pyo3::prelude::*;
use pyo3::types::PyString;
use sqlaero_transcode::value::{ChunkRef, ScalarRef};
use std::collections::HashSet;
use std::num::NonZeroUsize;

use super::{ScalarTypes, scalar_source, transparent};
use crate::{control, errors};

/// A flat stack of owning references for transparent Object and Enum layers.
/// Identities stay live until the final value has finished traversing.
pub(crate) struct ObjectChain<'py> {
    payload: Bound<'py, PyAny>,
    owners: Vec<Bound<'py, PyAny>>,
    identities: HashSet<usize>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ObjectDispatch {
    MysqlText,
    MysqlPrepared,
    Json,
}

impl<'py> ObjectChain<'py> {
    pub(crate) fn read(
        owner: &Bound<'py, PyAny>,
        value: &Bound<'py, PyAny>,
        types: &ScalarTypes,
        active: &[usize],
        budget: &dyn Checkpoint,
        dispatch: ObjectDispatch,
        cycle: impl Fn(Python<'_>, bool) -> PyErr,
    ) -> PyResult<Self> {
        let py = value.py();
        let mut chain = Self {
            payload: value.clone(),
            owners: Vec::new(),
            identities: HashSet::new(),
        };
        let root = owner.as_ptr() as usize;
        if !transparent::contains(py, active, root, Some(budget))? {
            chain.reserve_identities(1)?;
            chain.identities.insert(root);
        }
        let mut enum_payload = false;
        loop {
            let value = &chain.payload;
            let id = value.as_ptr() as usize;
            if chain.identities.contains(&id)
                || transparent::contains(py, active, id, Some(budget))?
            {
                return Err(cycle(
                    py,
                    enum_payload && types.enum_type(value, Some(budget))?.is_some(),
                ));
            }
            if scalar_source::precedes_providers(types, value)?
                || (dispatch != ObjectDispatch::MysqlPrepared
                    && super::sequence::kind(value, types).is_some())
            {
                return Ok(chain);
            }
            control::check(py, budget)?;
            let numpy = types.numpy_types(py, Some(budget))?;
            let json_array = dispatch == ObjectDispatch::Json
                && numpy
                    .as_deref()
                    .is_some_and(|numpy| numpy.recognizes_array(value));
            let next = if !json_array && types.enum_type(value, Some(budget))?.is_some() {
                if scalar_source::provider_or_subclass_precedes_enum(types, value, budget)? {
                    return Ok(chain);
                }
                enum_payload = true;
                control::callback(py, Some(budget), || {
                    super::attribute::instance_item(value, "_value_")?.ok_or_else(|| {
                        errors::builtin_message::<PyTypeError>(
                            py,
                            "Enum's actual member dictionary has no _value_ storage",
                        )
                    })
                })?
            } else {
                let Some(numpy) = numpy else {
                    return Ok(chain);
                };
                let Some(next) = numpy.object_scalar(value, budget)? else {
                    return Ok(chain);
                };
                enum_payload = false;
                next
            };
            chain.reserve_identities(1)?;
            chain
                .owners
                .try_reserve(1)
                .map_err(|_| errors::memory_error(py))?;
            chain.identities.insert(id);
            chain
                .owners
                .push(std::mem::replace(&mut chain.payload, next));
        }
    }

    fn reserve_identities(&mut self, count: usize) -> PyResult<()> {
        self.identities
            .try_reserve(count)
            .map_err(|_| errors::memory_error(self.payload.py()))
    }

    pub(crate) fn payload(&self) -> &Bound<'py, PyAny> {
        &self.payload
    }

    pub(crate) fn len(&self) -> usize {
        self.identities.len()
    }

    pub(crate) fn for_each_identity(
        &self,
        budget: &dyn Checkpoint,
        mut consume: impl FnMut(usize),
    ) -> PyResult<()> {
        for (index, &identity) in self.identities.iter().enumerate() {
            if index.is_multiple_of(256) {
                control::check(self.payload.py(), budget)?;
            }
            consume(identity);
        }
        Ok(())
    }
}

pub(crate) use super::arrow::TextReference;

/// A failure token returned without invoking Python while native data is borrowed.
#[derive(Clone, Copy, Debug)]
pub(crate) enum NativeError {
    /// The sink retains the error until the borrow ends.
    Deferred,
    /// The sink rejected a code point at this byte offset in the fragment.
    TextEncoding { offset: usize },
}

/// Native source schema information, independent of any target's admission.
#[derive(Clone, Copy)]
pub(crate) enum Schema {
    Binary,
}

/// Work charged by the original scalar path, in order of consumption.
#[derive(Clone, Copy)]
pub(crate) enum ChunkWork<'a> {
    /// A positive, fixed charge per position.
    Uniform(NonZeroUsize),
    /// One unit for the mask, and one more when reading a present value.
    Nullable(&'a [bool]),
}

impl ChunkWork<'_> {
    pub(crate) fn at(self, index: usize) -> usize {
        match self {
            Self::Uniform(work) => work.get(),
            Self::Nullable(present) => 1 + usize::from(present[index]),
        }
    }

    pub(crate) fn total(self, len: usize) -> Option<usize> {
        match self {
            Self::Uniform(work) => work.get().checked_mul(len),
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
                let work = work.get();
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
    ) -> PyResult<()>;

    /// Frame a vector position before acquiring a value that needs live
    /// validation. The target retains the position if acquisition or writing fails.
    fn with_vector_item(
        &mut self,
        py: Python<'_>,
        index: usize,
        consume: &mut dyn FnMut(&mut dyn ProviderSink) -> PyResult<()>,
    ) -> PyResult<()>;

    /// Optional reuse of stable native text. JSON/prepared targets decline
    /// SQL byte reuse and consume the same already referenced scalar facts.
    fn referenced_text(
        &mut self,
        _py: Python<'_>,
        _reference: &TextReference<'_>,
        _budget: &dyn Checkpoint,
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
    fn native_scalar(&mut self, value: ScalarRef<'_>) -> Result<(), NativeError>;
    fn scalar(&mut self, py: Python<'_>, value: ScalarRef<'_>) -> PyResult<()> {
        self.native_scalar(value)
            .map_err(|_| self.finish_native_error(py))
    }
    fn float(&mut self, py: Python<'_>, value: f64) -> PyResult<()> {
        self.scalar(py, ScalarRef::Float(value))
    }
    fn signed(&mut self, py: Python<'_>, value: i64) -> PyResult<()> {
        self.scalar(py, ScalarRef::Signed(value))
    }
    fn native_text_start(&mut self, length: usize) -> Result<(), NativeError>;
    fn native_text_fragment(&mut self, value: &str) -> Result<(), NativeError>;
    fn native_text_end(&mut self) -> Result<(), NativeError>;
    fn finish_native_error(&mut self, py: Python<'_>) -> PyErr;
    fn finish_encoding_error(
        &mut self,
        py: Python<'_>,
        _source: &Bound<'_, PyString>,
        _text: &str,
        _byte_offset: usize,
        _budget: &dyn Checkpoint,
    ) -> PyErr {
        self.finish_native_error(py)
    }
    /// Consume a transparent 0D Object layer from an already prepared source.
    fn object_scalar(
        &mut self,
        owner: &Bound<'_, PyAny>,
        value: &Bound<'_, PyAny>,
        budget: &dyn Checkpoint,
    ) -> PyResult<()>;
    fn python(&mut self, value: &Bound<'_, PyAny>, child: Option<usize>) -> PyResult<()>;
    fn text(&mut self, value: &Bound<'_, PyString>, budget: &dyn Checkpoint) -> PyResult<()>;
    fn text_utf8(&mut self, py: Python<'_>, value: &str, budget: &dyn Checkpoint) -> PyResult<()>;
    fn text_minimum(&self, py: Python<'_>, characters: usize) -> PyResult<()>;
    fn binary_minimum(&self, py: Python<'_>, length: usize) -> PyResult<()>;
    fn bytes_start(&mut self, py: Python<'_>, length: usize) -> PyResult<()>;
    fn bytes_fragment(&mut self, py: Python<'_>, value: &[u8]) -> PyResult<()>;
    fn bytes_end(&mut self, py: Python<'_>) -> PyResult<()>;
}
