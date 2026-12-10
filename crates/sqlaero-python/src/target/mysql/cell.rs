//! Adapt prepared Python provider facts to MySQL destinations.

use super::sink::{self, MysqlSink, ParameterSink};
use crate::control::Checkpoint;
use crate::input::{
    arrow,
    cell::{ChunkWork, NativeFailure, ProviderSink, Schema, TextReference, VectorDiagnostic},
    source::PreparedSource,
    unicode,
};
use pyo3::prelude::*;
use pyo3::types::PyString;
use sqlaero_core::bind::Context;
use sqlaero_transcode::value::{ChunkRef, ScalarRef};

/// The writer's structural role, independent of literal bytes or Python type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FragmentRole {
    Scalar,
    Row,
    Standalone,
}

/// Reuse the production visitor for Python leaves and native nesting facts.
/// Implementations live at the attached Python boundary, never in the core.
pub(crate) trait CellWriter {
    /// Reuse target-formatted native text within one operation. Validators
    /// decline it so source checks cannot be bypassed by a successful cache.
    fn referenced_text(
        &mut self,
        _py: Python<'_>,
        _reference: TextReference<'_>,
        _output: &mut Vec<u8>,
        _budget: &dyn Checkpoint,
    ) -> PyResult<bool> {
        Ok(false)
    }

    /// Try a bounded native block that can finish before the next checkpoint.
    fn try_vector_chunk(
        &mut self,
        _output: &mut Vec<u8>,
        _start_index: usize,
        _chunk: ChunkRef<'_>,
        _work: usize,
    ) -> bool {
        false
    }

    /// Consume an already prepared native projection, without recognizing a
    /// Python class again or treating its retained owner as a new input cycle.
    fn source(
        &mut self,
        source: &mut dyn PreparedSource<'_>,
        output: &mut Vec<u8>,
    ) -> PyResult<FragmentRole>;

    /// Write a Python leaf or nested value without an intermediate SQL object.
    fn python(
        &mut self,
        value: &Bound<'_, PyAny>,
        output: &mut Vec<u8>,
        child: Option<usize>,
    ) -> PyResult<()>;

    /// Return the structural role from the same actual value traversal.
    fn python_role(
        &mut self,
        value: &Bound<'_, PyAny>,
        output: &mut Vec<u8>,
        child: Option<usize>,
    ) -> PyResult<FragmentRole>;

    /// Read the same Python leaf into one immediate native scalar sink.
    fn native_python(
        &mut self,
        value: &Bound<'_, PyAny>,
        sink: &mut dyn ParameterSink,
        child: Option<usize>,
    ) -> PyResult<()>;

    /// Account for a native nested sequence under the common depth limit.
    fn enter_native(&mut self, py: Python<'_>) -> PyResult<()>;

    /// Leave a successfully entered native sequence.
    fn leave_native(&mut self);

    /// Retain an element or field position without formatting a diagnostic.
    fn push_index(&mut self, py: Python<'_>, index: usize) -> PyResult<()>;

    /// Restore the parent position after successful child processing.
    fn pop_index(&mut self);

    /// Charge actual work to the existing signal and operation deadline checks.
    fn checkpoint(&mut self, py: Python<'_>, work: usize) -> PyResult<()>;

    /// Reuse a scalar label while keeping the scalar codec's error boundary.
    fn referenced_label(
        &mut self,
        _py: Python<'_>,
        _reference: TextReference<'_>,
        _output: &mut Vec<u8>,
        _budget: &dyn Checkpoint,
    ) -> PyResult<bool> {
        Ok(false)
    }
}

/// Statically specialized adapter for existing text/role/prepared destinations.
pub(crate) struct Mysql<'a, D: MysqlSink + ?Sized> {
    pub(crate) output: &'a mut D,
    pub(crate) context: &'a Context,
    pub(crate) visitor: &'a mut dyn CellWriter,
}

impl<D: MysqlSink + ?Sized> ProviderSink for Mysql<'_, D> {
    fn write_chunk(
        &mut self,
        py: Python<'_>,
        start_index: usize,
        chunk: ChunkRef<'_>,
        work: ChunkWork<'_>,
        diagnostic: VectorDiagnostic,
    ) -> PyResult<()> {
        if let Some(output) = self.output.text_buffer()
            && let Some(total_work) = work.total(chunk.len())
            && self
                .visitor
                .try_vector_chunk(output, start_index, chunk, total_work)
        {
            return Ok(());
        }
        for (offset, value) in chunk.iter().enumerate() {
            self.with_vector_item(py, start_index + offset, &mut |sink| {
                for _ in 0..work.at(offset) {
                    sink.checkpoint(py, 1)?;
                }
                diagnostic.write(sink, py, value)
            })?;
        }
        Ok(())
    }

    fn with_vector_item(
        &mut self,
        py: Python<'_>,
        index: usize,
        consume: &mut dyn FnMut(&mut dyn ProviderSink) -> PyResult<()>,
    ) -> PyResult<()> {
        self.visitor.push_index(py, index)?;
        if index != 0 {
            let output = self.output.text_buffer().ok_or_else(|| {
                crate::errors::client_format(
                    py,
                    sqlaero_core::error::ClientErrorCode::InternalState,
                    format_args!("native vector chunks require a MySQL text destination"),
                )
            })?;
            sqlaero_core::bind::writer::byte(output, b',', self.context.limit)
                .map_err(|error| crate::errors::wire(py, error))?;
        }
        consume(self)?;
        self.visitor.pop_index();
        Ok(())
    }

    fn vector_value(&mut self, py: Python<'_>, value: ScalarRef<'_>) -> PyResult<()> {
        self.scalar(py, value).inspect_err(|error| {
            crate::errors::note_format(
                py,
                error,
                format_args!("failed native vector value: {value:?}"),
            );
        })
    }

    fn signed_slice(&mut self, py: Python<'_>, slice: &arrow::SignedSlice<'_>) -> PyResult<bool> {
        // Destinations that track a role or bind a parameter classify the row.
        let Some(output) = self.output.text_buffer() else {
            return Ok(false);
        };
        let mut target = Mysql {
            output,
            context: self.context,
            visitor: &mut *self.visitor,
        };
        let limit = target.context.limit;
        let append = |output: &mut Vec<u8>, bytes: &[u8]| {
            sqlaero_core::bind::writer::append(output, bytes, limit)
                .map_err(|error| crate::errors::wire(py, error))
        };
        target.visitor.enter_native(py)?;
        let result = (|| {
            append(target.output, b"(")?;
            for index in 0..slice.len() {
                target.visitor.push_index(py, index)?;
                if index != 0 {
                    append(target.output, b",")?;
                }
                slice.write(py, index, &mut target)?;
                target.visitor.pop_index();
            }
            append(target.output, b")")
        })();
        target.visitor.leave_native();
        result.map(|()| true)
    }

    fn referenced_text(
        &mut self,
        py: Python<'_>,
        reference: TextReference<'_>,
        budget: &dyn Checkpoint,
    ) -> PyResult<bool> {
        if let Some(output) = self.output.text_buffer() {
            return self.visitor.referenced_text(py, reference, output, budget);
        }
        Ok(false)
    }

    fn referenced_label(
        &mut self,
        py: Python<'_>,
        reference: TextReference<'_>,
        budget: &dyn Checkpoint,
    ) -> PyResult<bool> {
        if let Some(output) = self.output.text_buffer() {
            return self.visitor.referenced_label(py, reference, output, budget);
        }
        Ok(false)
    }
    fn source(
        &mut self,
        source: &mut dyn PreparedSource<'_>,
        budget: &dyn Checkpoint,
    ) -> PyResult<()> {
        self.output
            .source(source, self.context, budget, self.visitor)
    }
    fn schema(&mut self, _py: Python<'_>, _schema: Schema) -> PyResult<()> {
        Ok(())
    }
    fn checkpoint(&mut self, py: Python<'_>, work: usize) -> PyResult<()> {
        self.visitor.checkpoint(py, work)
    }
    #[inline(always)]
    fn native_scalar(&mut self, value: ScalarRef<'_>) -> Result<(), NativeFailure> {
        self.output
            .consume(|output| output.write(value, self.context))
            .map_err(NativeFailure::Mysql)
    }
    fn signed(&mut self, py: Python<'_>, value: i64) -> PyResult<()> {
        if let Some(output) = self.output.text_buffer() {
            sqlaero_core::bind::scalar::integer(output, value, self.context.limit)
                .map_err(|error| crate::errors::wire(py, error))
        } else {
            self.scalar(py, ScalarRef::Signed(value))
        }
    }
    fn float(&mut self, py: Python<'_>, value: f64) -> PyResult<()> {
        if let Some(output) = self.output.text_buffer() {
            // A plain text destination is already selected. Keep the same
            // formatter, exact capacity limit and original error conversion.
            sqlaero_core::bind::scalar::float(output, value, self.context.limit)
                .map_err(|error| crate::errors::wire(py, error))
        } else {
            self.scalar(py, ScalarRef::Float(value))
        }
    }
    fn native_text_start(&mut self, length: usize) -> Result<(), NativeFailure> {
        self.output
            .consume(|output| output.text_start(Some(length), self.context))
            .map_err(NativeFailure::Mysql)
    }
    fn native_text_fragment(&mut self, value: &str) -> Result<(), NativeFailure> {
        self.output
            .consume(|output| output.text_fragment(value, self.context))
            .map_err(NativeFailure::Mysql)
    }
    fn native_text_end(&mut self) -> Result<(), NativeFailure> {
        self.output
            .consume(|output| output.text_end(self.context))
            .map_err(NativeFailure::Mysql)
    }
    fn text_encoding(&self) -> &'static str {
        self.context.codec.name()
    }
    fn python(&mut self, value: &Bound<'_, PyAny>, child: Option<usize>) -> PyResult<()> {
        self.output.python(self.visitor, value, child)
    }
    fn text(&mut self, value: &Bound<'_, PyString>, budget: &dyn Checkpoint) -> PyResult<()> {
        self.output
            .consume(|output| unicode::mysql(value, output, self.context, Some(budget)))
    }
    fn text_utf8(&mut self, py: Python<'_>, value: &str, budget: &dyn Checkpoint) -> PyResult<()> {
        self.output
            .consume(|output| unicode::text_utf8(py, value, output, self.context, Some(budget)))
    }
    fn text_minimum(&self, py: Python<'_>, characters: usize) -> PyResult<()> {
        let required = match self.output.text_len() {
            Some(length) => length
                .checked_add(characters)
                .and_then(|n| n.checked_add(2)),
            None => Some(characters),
        };
        sink::minimum(required, self.context.limit).map_err(|error| crate::errors::wire(py, error))
    }
    fn binary_minimum(&self, py: Python<'_>, length: usize) -> PyResult<()> {
        match self.output.text_len() {
            Some(current) => {
                sqlaero_core::bind::writer::binary_width(current, length, self.context.limit)
                    .map(|_| ())
            }
            None => sink::minimum(Some(length), self.context.limit),
        }
        .map_err(|error| crate::errors::wire(py, error))
    }
    fn bytes_start(&mut self, py: Python<'_>, length: usize) -> PyResult<()> {
        self.output
            .consume(|output| output.bytes_start(length, self.context))
            .map_err(|error| sink::failure(py, error))
    }
    fn bytes_fragment(&mut self, py: Python<'_>, value: &[u8]) -> PyResult<()> {
        self.output
            .consume(|output| output.bytes_fragment(value, self.context))
            .map_err(|error| sink::failure(py, error))
    }
    fn bytes_end(&mut self, py: Python<'_>) -> PyResult<()> {
        self.output
            .consume(|output| output.bytes_end(self.context))
            .map_err(|error| sink::failure(py, error))
    }
}
