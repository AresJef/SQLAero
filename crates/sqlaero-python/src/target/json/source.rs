//! JSON consumes the same checked provider cells as both MySQL destinations.

use super::{Serialize, Utf8Sink, failure, output::OutputError, output_failure};
use crate::control::Checkpoint;
use crate::input::cell::{ChunkWork, NativeError, ProviderSink, Schema, TextReference};
use crate::input::source::{PreparedSource, Shape};
use crate::{errors, input};
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use pyo3::types::PyString;
use sqlaero_core::json::{DirectKey, Error};
use sqlaero_transcode::diagnostic::{Coordinate, Path};
use sqlaero_transcode::value::{ChunkRef, Consumer, ScalarRef};

struct Cell<'a, 'b, 'c, S: Utf8Sink> {
    state: &'a mut Serialize<'b, S>,
    path: &'a Path<'c>,
    index: Option<usize>,
    pending_error: Option<OutputError<S::Error>>,
}

impl<'a, 'b, 'c, S: Utf8Sink> Cell<'a, 'b, 'c, S> {
    fn new(state: &'a mut Serialize<'b, S>, path: &'a Path<'c>) -> Self {
        Self {
            state,
            path,
            index: None,
            pending_error: None,
        }
    }

    // A vector reuses one sink. Construct its row path only when a child
    // needs to traverse it or when an error must be located.
    fn with_path<R>(&mut self, action: impl FnOnce(&mut Serialize<'b, S>, &Path<'_>) -> R) -> R {
        match self.index {
            Some(index) => action(self.state, &self.path.child(Coordinate::Index(index))),
            None => action(self.state, self.path),
        }
    }

    #[cold]
    fn locate_index(&mut self, py: Python<'_>, error: &PyErr, index: usize) {
        self.with_path(|state, path| {
            state.locate(py, error, &path.child(Coordinate::Index(index)))
        });
    }

    #[cold]
    fn defer(&mut self, error: OutputError<S::Error>) -> NativeError {
        self.pending_error = Some(error);
        NativeError::Deferred
    }

    #[inline]
    fn write_scalar(&mut self, value: ScalarRef<'_>) -> Result<(), OutputError<S::Error>> {
        if let ScalarRef::Text(text) = value
            && let Some((dict, index)) = self.state.writer.label.take()
        {
            return self
                .state
                .writer
                .write_dict_text(dict, index, text, &self.state.options);
        }
        self.state.writer.write(value, &self.state.options)
    }
}

struct RecordKeys {
    fields: Vec<(SourceKey, usize)>,
    minimum: usize,
}

enum SourceKey {
    Direct(DirectKey),
    Fragmented(String),
}

impl SourceKey {
    fn name(&self) -> &str {
        match self {
            Self::Direct(key) => key.name(),
            Self::Fragmented(name) => name,
        }
    }
}

impl<S: Utf8Sink> ProviderSink for Cell<'_, '_, '_, S> {
    #[cold]
    fn limit_error(
        &self,
        py: Python<'_>,
        _kind: crate::input::cell::InputLimit,
        message: &'static str,
    ) -> PyErr {
        errors::builtin_message::<pyo3::exceptions::PyValueError>(py, message)
    }
    fn write_chunk(
        &mut self,
        py: Python<'_>,
        start_index: usize,
        chunk: ChunkRef<'_>,
        work: ChunkWork<'_>,
    ) -> PyResult<()> {
        let width = if self.state.writer.is_buffered() {
            Some(0)
        } else {
            match self
                .state
                .writer
                .stream_chunk_width(chunk, &self.state.options)
            {
                Ok(width) => width,
                Err(error) => {
                    let error = output_failure::<S>(py, error);
                    self.locate_index(py, &error, start_index);
                    return Err(error);
                }
            }
        };
        if let Some(width) = width {
            let mut start = 0;
            while start < chunk.len() {
                let index = start_index + start;
                for _ in 0..work.at(start) {
                    self.checkpoint(py, 1)
                        .inspect_err(|error| self.locate_index(py, error, index))?;
                }

                // Write up to (and excluding) the next original checkpoint.
                // When a check resets the count, the next item also checks.
                let nodes = self.state.nodes;
                let (end, charge) = if nodes == 0 {
                    (start + 1, 0)
                } else {
                    work.before_checkpoint(start + 1, chunk.len(), 255 - nodes)
                };
                if S::BUFFERED || self.state.writer.is_buffered() {
                    self.state
                        .writer
                        .buffered_chunk(chunk, start..end, &self.state.options)
                        .map_err(|(offset, error)| {
                            let error = output_failure::<S>(py, error);
                            self.locate_index(py, &error, start_index + offset);
                            error
                        })?;
                } else {
                    self.state
                        .writer
                        .stream_chunk_window(chunk, start..end, width, &self.state.options)
                        .map_err(|(offset, error)| {
                            let error = output_failure::<S>(py, error);
                            self.locate_index(py, &error, start_index + offset);
                            error
                        })?;
                }
                self.state.nodes += charge;
                start = end;
            }
            return Ok(());
        }
        for (offset, value) in chunk.iter().enumerate() {
            self.with_vector_item(py, start_index + offset, &mut |sink| {
                for _ in 0..work.at(offset) {
                    sink.checkpoint(py, 1)?;
                }
                sink.scalar(py, value)
            })?;
        }
        Ok(())
    }

    fn referenced_text(
        &mut self,
        py: Python<'_>,
        reference: &TextReference<'_>,
        budget: &dyn Checkpoint,
    ) -> PyResult<bool> {
        let Some(id) = reference.identity else {
            return Ok(false);
        };
        if self
            .state
            .writer
            .write_dict_cached(id, reference.index, &self.state.options)
            .map_err(|error| output_failure::<S>(py, error))?
        {
            return Ok(true);
        }

        // Only an immediate native text fact can populate the cache. Long
        // fragments, nulls and source failures continue through the same reader.
        self.state.writer.label = Some((id, reference.index));
        let result = reference.consume(py, self, budget);
        self.state.writer.label = None;
        result.map(|()| true)
    }

    fn with_vector_item(
        &mut self,
        py: Python<'_>,
        index: usize,
        consume: &mut dyn FnMut(&mut dyn ProviderSink) -> PyResult<()>,
    ) -> PyResult<()> {
        self.with_path(|state, path| {
            let child = path.child(Coordinate::Index(index));
            let result = state
                .writer
                .before_value(py)
                .and_then(|()| consume(&mut Cell::new(state, &child)));
            if let Err(error) = &result {
                state.locate(py, error, &child);
            }
            result
        })
    }

    fn needs_field_names(&self) -> bool {
        true
    }
    fn needs_local_offsets(&self) -> bool {
        true
    }
    fn source(
        &mut self,
        source: &mut dyn PreparedSource<'_>,
        budget: &dyn Checkpoint,
    ) -> PyResult<()> {
        self.with_path(|state, path| state.typed_source(source, path, budget))
    }
    fn schema(&mut self, py: Python<'_>, schema: Schema) -> PyResult<()> {
        match schema {
            Schema::Binary => Err(failure::<S>(py, Error::Unsupported("binary values"))),
        }
    }
    #[inline]
    fn checkpoint(&mut self, py: Python<'_>, work: usize) -> PyResult<()> {
        let previous = self.state.nodes;
        self.state.nodes = previous.saturating_add(work);
        if previous == 0 || self.state.nodes >= 256 {
            crate::control::check(py, self.state.budget)?;
            if self.state.nodes >= 256 {
                self.state.nodes = 0;
            }
        }
        Ok(())
    }
    fn native_scalar(&mut self, value: ScalarRef<'_>) -> Result<(), NativeError> {
        self.write_scalar(value).map_err(|error| self.defer(error))
    }

    fn scalar(&mut self, py: Python<'_>, value: ScalarRef<'_>) -> PyResult<()> {
        self.write_scalar(value)
            .map_err(|error| output_failure::<S>(py, error))
    }

    fn signed(&mut self, py: Python<'_>, value: i64) -> PyResult<()> {
        self.state
            .writer
            .signed(value)
            .map_err(|error| output_failure::<S>(py, error))
    }
    fn text_encoding(&self) -> &'static str {
        "utf-8"
    }
    fn native_text_start(&mut self, length: Option<usize>) -> Result<(), NativeError> {
        self.state
            .writer
            .text_start(length, &self.state.options)
            .map_err(|error| self.defer(error))
    }
    fn native_text_fragment(&mut self, value: &str) -> Result<(), NativeError> {
        self.state
            .writer
            .text_fragment(value, &self.state.options)
            .map_err(|error| self.defer(error))
    }
    fn native_text_end(&mut self) -> Result<(), NativeError> {
        self.state
            .writer
            .text_end(&self.state.options)
            .map_err(|error| self.defer(error))
    }
    #[cold]
    fn finish_native_error(&mut self, py: Python<'_>) -> PyErr {
        match self.pending_error.take() {
            Some(error) => output_failure::<S>(py, error),
            None => S::state_error(
                py,
                "native JSON sink reported a failure without storing an error",
            ),
        }
    }
    fn object_scalar(
        &mut self,
        owner: &Bound<'_, PyAny>,
        value: &Bound<'_, PyAny>,
        budget: &dyn Checkpoint,
    ) -> PyResult<()> {
        self.with_path(|state, path| {
            let chain = crate::input::transparent::read_object(
                owner,
                value,
                state.types,
                &state.active,
                budget,
                crate::input::transparent::UnwrapPolicy {
                    stop_at_sequence: true,
                    provider_source_precedes_enum: true,
                    unwrap_numpy_object: true,
                },
                |py, is_enum| {
                    if is_enum {
                        errors::builtin_message::<PyValueError>(
                            py,
                            "transparent JSON source contains a true cycle",
                        )
                    } else {
                        super::cycle_error(py)
                    }
                },
            )?;
            let previous = state.active.len();
            state
                .active
                .try_reserve(chain.len())
                .map_err(|_| errors::memory_error(value.py()))?;
            let result = chain
                .for_each_identity(Some(budget), |id| state.active.push(id))
                .and_then(|()| state.value_at(chain.payload(), path));
            state.active.truncate(previous);
            result
        })
    }

    fn python(&mut self, value: &Bound<'_, PyAny>, child: Option<usize>) -> PyResult<()> {
        self.with_path(|state, path| match child {
            Some(index) => state.value_at(value, &path.child(Coordinate::Index(index))),
            None => state.value_at(value, path),
        })
    }
    fn text(&mut self, value: &Bound<'_, PyString>, budget: &dyn Checkpoint) -> PyResult<()> {
        input::unicode::write(
            value,
            &mut self.state.writer,
            &self.state.options,
            Some(budget),
            "utf-8",
            |error, _, _| output_failure::<S>(value.py(), error),
        )
    }
    fn text_utf8(&mut self, py: Python<'_>, value: &str, budget: &dyn Checkpoint) -> PyResult<()> {
        if value.len() <= crate::control::WORK_BYTES {
            crate::control::bytes(py, Some(budget), value.len())?;
            return self.scalar(py, ScalarRef::Text(value));
        }
        self.state
            .writer
            .text_start(Some(value.len()), &self.state.options)
            .map_err(|error| output_failure::<S>(py, error))?;
        input::unicode::native_fragments(py, value, Some(budget), |_, text| {
            self.state
                .writer
                .text_fragment(text, &self.state.options)
                .map_err(|error| output_failure::<S>(py, error))
        })?;
        self.state
            .writer
            .text_end(&self.state.options)
            .map_err(|error| output_failure::<S>(py, error))
    }
    fn text_minimum(&self, _py: Python<'_>, _characters: usize) -> PyResult<()> {
        // Standalone JSON has no connection packet quota. Actual reservations
        // and every target write remain fallible and bounded by work checks.
        Ok(())
    }
    fn binary_minimum(&self, py: Python<'_>, _length: usize) -> PyResult<()> {
        Err(failure::<S>(py, Error::Unsupported("binary values")))
    }
    fn bytes_start(&mut self, py: Python<'_>, _length: usize) -> PyResult<()> {
        self.schema(py, Schema::Binary)
    }
    fn bytes_fragment(&mut self, py: Python<'_>, _value: &[u8]) -> PyResult<()> {
        self.schema(py, Schema::Binary)
    }
    fn bytes_end(&mut self, py: Python<'_>) -> PyResult<()> {
        self.schema(py, Schema::Binary)
    }
}

impl<S: Utf8Sink> Serialize<'_, S> {
    pub(super) fn typed(&mut self, value: &Bound<'_, PyAny>, path: &Path<'_>) -> PyResult<bool> {
        let py = value.py();
        let budget = self.budget;
        let Some(mut source) = input::source::prepare(prepare_error, value, self.types, budget)
            .map_err(|error| prepare_error(value.py(), error))?
        else {
            return Ok(false);
        };
        self.active
            .try_reserve(1)
            .map_err(|_| errors::memory_error(py))?;
        self.active.push(value.as_ptr() as usize);
        let result = self.typed_source(source.as_mut(), path, budget);
        self.active.pop();
        result.map(|()| true)
    }

    /// Native projections already belong to the original active input. Their
    /// actual output containers still pass through the writer's depth checks.
    fn typed_source(
        &mut self,
        source: &mut dyn PreparedSource<'_>,
        path: &Path<'_>,
        budget: &dyn Checkpoint,
    ) -> PyResult<()> {
        let py = source.owner().py();
        source.check_schema(&mut Cell::new(self, path))?;
        match source.shape() {
            Shape::Scalar => {
                self.typed_cell(source, 0, 0, path, budget)?;
            }
            Shape::Vector { length } => {
                self.writer
                    .array_start()
                    .map_err(|error| output_failure::<S>(py, error))?;
                let mut cell = Cell::new(self, path);
                if !source.drain_chunks(&mut cell, budget)? {
                    for row in 0..length {
                        cell.index = Some(row);
                        cell.state.writer.before_value(py)?;
                        if let Err(error) = source.read_cell(row, 0, &mut cell, budget) {
                            cell.with_path(|state, path| state.locate(py, &error, path));
                            return Err(error);
                        }
                    }
                }
                self.writer
                    .array_end()
                    .map_err(|error| output_failure::<S>(py, error))?;
            }
            Shape::Table { rows, columns } => {
                self.writer
                    .array_start()
                    .map_err(|error| output_failure::<S>(py, error))?;
                let keys = if rows != 0 && source.prepare_field_names(budget)? {
                    Some(self.source_keys(source, columns, rows, path)?)
                } else {
                    None
                };
                if let Some(keys) = &keys {
                    let outer = self.writer.reserved;
                    for row in 0..rows {
                        self.writer.set_reserved(
                            py,
                            outer.saturating_add(
                                (rows - row - 1).saturating_mul(keys.minimum.saturating_add(1)),
                            ),
                        )?;
                        crate::control::checkpoint(py, Some(budget))?;
                        let current = path.child(Coordinate::Index(row));
                        self.record_cells(source, row, keys, &current, budget)?;
                    }
                } else {
                    self.unnamed_table_rows(source, (rows, columns), path, budget)?;
                }
                self.writer
                    .array_end()
                    .map_err(|error| output_failure::<S>(py, error))?;
            }
            Shape::Tensor {
                dimensions,
                elements,
            } => {
                let mut position = 0;
                self.tensor(source, 0..dimensions, &mut position, path, budget)?;
                if position != elements {
                    return Err(errors::builtin_message::<PyValueError>(
                        py,
                        "native array axes disagree with the prepared logical cell count",
                    ));
                }
            }
            Shape::Record { fields } => self.typed_record(source, fields, path, budget)?,
        }
        Ok(())
    }

    fn unnamed_table_rows(
        &mut self,
        source: &mut dyn PreparedSource<'_>,
        (rows, columns): (usize, usize),
        path: &Path<'_>,
        budget: &dyn Checkpoint,
    ) -> PyResult<()> {
        let py = source.owner().py();
        for row in 0..rows {
            crate::control::checkpoint(py, Some(budget))?;
            let current = path.child(Coordinate::Index(row));
            self.writer
                .array_start()
                .map_err(|error| output_failure::<S>(py, error))?;
            for column in 0..columns {
                let child = current.child(Coordinate::Index(column));
                self.typed_cell(source, row, column, &child, budget)?;
            }
            self.writer
                .array_end()
                .map_err(|error| output_failure::<S>(py, error))?;
        }
        Ok(())
    }

    pub(super) fn range_chunk(
        &mut self,
        py: Python<'_>,
        integers: input::sequence::NativeIntegers,
        path: &Path<'_>,
    ) -> PyResult<()> {
        let range = integers
            .chunk_range(0, integers.length)
            .ok_or_else(|| S::state_error(py, "native range does not cover its declared length"))?;
        // Each integer fits in 20 ASCII bytes. The shared chunk writer checks
        // nodes at most 256 items apart, also bounding bytes between checks.
        Cell::new(self, path).write_chunk(
            py,
            0,
            ChunkRef::Range(range),
            ChunkWork::Uniform(std::num::NonZeroUsize::MIN),
        )
    }

    // Use the ordinary JSON escaper on bounded spans, then measure the
    // escaped content in the destination. Delimiters are charged separately.
    fn key_content_cost(&mut self, py: Python<'_>, key: &str) -> PyResult<usize> {
        if self.writer.buffer_limit().limit == usize::MAX {
            return Ok(0);
        }
        let mut cost = 0usize;
        input::unicode::native_fragments(py, key, Some(self.budget), |_, part| {
            let mut writer = sqlaero_core::json::Writer::new();
            writer
                .write(ScalarRef::Text(part), &self.options)
                .map_err(|error| failure::<S>(py, error))?;
            let quoted = writer
                .pending_output()
                .map_err(|error| failure::<S>(py, error))?;
            cost = cost.saturating_add(self.writer.measure(py, &quoted[1..quoted.len() - 1])?);
            Ok(())
        })?;
        Ok(cost)
    }

    fn source_keys(
        &mut self,
        source: &mut dyn PreparedSource<'_>,
        fields: usize,
        rows: usize,
        path: &Path<'_>,
    ) -> PyResult<RecordKeys> {
        let py = source.owner().py();
        let mut seen = super::keys::Names::<usize>::new(fields);
        let mut names: Vec<(SourceKey, usize)> = Vec::new();
        let pair = self.writer.measure(py, r#""":0"#)?;
        let mut minimum = 2usize
            .saturating_add(fields.saturating_mul(pair))
            .saturating_add(fields.saturating_sub(1));
        let separators = self
            .writer
            .next_comma()
            .saturating_add(rows.saturating_sub(1));
        let total = |minimum: usize| minimum.saturating_mul(rows).saturating_add(separators);
        self.writer.check(py, total(minimum))?;
        for column in 0..fields {
            Cell::new(self, path).checkpoint(py, 1)?;
            let name = source.field_name(column)?.ok_or_else(|| {
                errors::builtin_message::<PyValueError>(py, "native field name is missing")
            })?;
            let key = super::keys::read::<S>(
                self.writer.buffer_limit(),
                &name,
                self.types,
                Some(self.budget),
            )?;
            if let Some(slot) = seen.slot(py, &key, Some(self.budget))? {
                if slot.contains(|index| {
                    super::keys::same(py, names[*index].0.name(), &key, Some(self.budget))
                })? {
                    return Err(errors::builtin_format::<PyValueError>(
                        py,
                        format_args!(
                            "JSON object keys collide after normalization at entry {column}"
                        ),
                    ));
                }
                slot.keep(py, column)?;
            }
            let (name, content) = match DirectKey::from_name(key) {
                Ok(key) => {
                    let cost = self.writer.measure(py, key.name())?;
                    (SourceKey::Direct(key), cost)
                }
                Err(name) => {
                    let cost = self.key_content_cost(py, &name)?;
                    (SourceKey::Fragmented(name), cost)
                }
            };
            minimum = minimum.saturating_add(content);
            self.writer.check(py, total(minimum))?;
            let cost = pair
                .saturating_add(content)
                .saturating_add(usize::from(column != 0));
            names.try_reserve(1).map_err(|_| errors::memory_error(py))?;
            names.push((name, cost));
        }
        Ok(RecordKeys {
            fields: names,
            minimum,
        })
    }

    fn typed_record(
        &mut self,
        source: &mut dyn PreparedSource<'_>,
        fields: usize,
        path: &Path<'_>,
        budget: &dyn Checkpoint,
    ) -> PyResult<()> {
        source.prepare_field_names(budget)?;
        let names = self.source_keys(source, fields, 1, path)?;
        self.record_cells(source, 0, &names, path, budget)
    }

    fn record_cells(
        &mut self,
        source: &mut dyn PreparedSource<'_>,
        row: usize,
        names: &RecordKeys,
        path: &Path<'_>,
        budget: &dyn Checkpoint,
    ) -> PyResult<()> {
        let py = source.owner().py();
        self.writer
            .object_start()
            .map_err(|error| output_failure::<S>(py, error))?;
        // Replace each reservation with actual output as its field starts.
        if S::BUFFERED {
            // Keep the checked subtraction in the buffered assignment.
            self.writer.reserved = self.writer.reserved.saturating_add(names.minimum - 2);
        } else {
            self.writer
                .set_reserved(py, self.writer.reserved.saturating_add(names.minimum - 2))?;
        }
        for (column, (key, cost)) in names.fields.iter().enumerate() {
            self.writer.reserved -= cost;
            Cell::new(self, path).checkpoint(py, 1)?;
            let name = key.name();
            match key {
                SourceKey::Direct(key) => {
                    // Keep the existing short-name work accounting. Longer
                    // names continue to yield control between fragments.
                    crate::control::bytes(py, Some(self.budget), name.len())?;
                    self.writer
                        .direct_key(key)
                        .map_err(|error| output_failure::<S>(py, error))?;
                }
                SourceKey::Fragmented(_) => {
                    self.write_key_fragments(py, name)?;
                }
            }
            let child = path.child(Coordinate::Field {
                name,
                ordinal: column,
            });
            self.typed_cell(source, row, column, &child, budget)?;
        }
        self.writer
            .object_end()
            .map_err(|error| output_failure::<S>(py, error))
    }

    fn typed_cell(
        &mut self,
        source: &mut dyn PreparedSource<'_>,
        row: usize,
        column: usize,
        path: &Path<'_>,
        budget: &dyn Checkpoint,
    ) -> PyResult<()> {
        let result = self
            .writer
            .before_value(source.owner().py())
            .and_then(|()| source.read_cell(row, column, &mut Cell::new(self, path), budget));
        if let Err(error) = &result {
            self.locate(source.owner().py(), error, path);
        }
        result
    }

    /// Output axes are target structure, not source chunking or SQL row layout.
    /// Only actual reached arrays consume depth; an empty early axis ends here.
    fn tensor(
        &mut self,
        source: &mut dyn PreparedSource<'_>,
        axes: std::ops::Range<usize>,
        position: &mut usize,
        path: &Path<'_>,
        budget: &dyn Checkpoint,
    ) -> PyResult<()> {
        let py = source.owner().py();
        let axis = axes.start;
        let length = source.axis_length(axis).ok_or_else(|| {
            errors::builtin_message::<PyValueError>(py, "native array axis length is missing")
        })?;
        Cell::new(self, path).checkpoint(py, 1)?;
        self.writer
            .array_start()
            .map_err(|error| output_failure::<S>(py, error))?;
        for index in 0..length {
            let child = path.child(Coordinate::Index(index));
            if axis + 1 == axes.end {
                self.typed_cell(source, *position, 0, &child, budget)?;
                *position = position
                    .checked_add(1)
                    .ok_or_else(|| errors::memory_error(py))?;
            } else {
                self.tensor(source, axis + 1..axes.end, position, &child, budget)?;
            }
        }
        self.writer
            .array_end()
            .map_err(|error| output_failure::<S>(py, error))
    }
}

#[cold]
fn prepare_error(py: Python<'_>, error: crate::input::source::PrepareError) -> PyErr {
    use crate::input::source::PrepareError;
    match error {
        PrepareError::Py(error) => error,
        PrepareError::ContainerNesting(message) => {
            errors::builtin_message::<pyo3::exceptions::PyValueError>(py, message)
        }
    }
}
