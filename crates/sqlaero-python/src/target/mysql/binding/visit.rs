//! Visit nested scalar and container values for MySQL binding.

use super::super::{
    cell::{CellWriter, FragmentRole, Mysql, ObjectConsumer},
    check_cycle,
    custom_escape::Conversions,
    cycle_error,
    rollover::RolloverSequence,
    scalar,
    sink::{self, ParameterSink},
    unsupported,
};
use super::{dictionary, out::LiteralNoneWriter};
use crate::control::{Checkpoint, check};
use crate::input::sequence::{self, Forward, Kind, NativeIntegers, RangeSource, Sequence};
use crate::input::source::{self, PreparedSource, Shape};
use crate::{
    errors,
    input::{ScalarTypes, dict},
};
use pyo3::prelude::*;
use pyo3::types::{PyList, PyTuple};
use smallvec::SmallVec;
use sqlaero_core::bind::{Context, sql_func::Role, template::SpliceBoundary, writer};
use sqlaero_core::error::ClientErrorCode;

#[path = "expression.rs"]
mod expression;

pub(super) fn tensor_error(py: Python<'_>) -> PyErr {
    errors::builtin_message::<pyo3::exceptions::PyValueError>(
        py,
        "this source's tensor axes are outside the supported MySQL parameter layout; use JSON(...) for one JSON text parameter",
    )
}

/// MySQL target admission consumes source shape facts, without a Python type catalog.
pub(super) fn mysql_source<'py>(
    value: &Bound<'py, PyAny>,
    types: &ScalarTypes,
    budget: &dyn Checkpoint,
) -> PyResult<Option<Box<dyn PreparedSource<'py> + 'py>>> {
    let prepared = source::prepare(prepare_error, value, types, budget)
        .map_err(|error| prepare_error(value.py(), error))?;
    if prepared
        .as_ref()
        .is_some_and(|source| matches!(source.shape(), Shape::Tensor { .. }))
    {
        return Err(tensor_error(value.py()));
    }
    Ok(prepared)
}

pub(super) struct Visit<'a> {
    dictionary: &'a mut Option<Box<dictionary::Cache>>,
    types: &'a ScalarTypes,
    // Copy only the native policy, so one SQL position can refine its temporal
    // precondition without mutating session facts or another position.
    pub(super) context: Context,
    budget: &'a dyn Checkpoint,
    // Common shallow ancestry stays inline. This is an allocation hint, not
    // the nesting limit: deeper valid paths spill with checked reservation.
    active: SmallVec<[usize; 4]>,
    pub(super) path: SmallVec<[usize; 4]>,
    work: usize,
    native_depth: usize,
    // Restrict object-backed values reached while reading a scalar operand.
    provider_operand: Option<Role>,
    escape_diagnosed: bool,
    pub(super) standalone: bool,
    pub(super) prepared_preview: bool,
    #[cfg(test)]
    pub(super) preview_operand_depth: usize,
    guard_splices: bool,
    pub(super) splices: Option<Vec<SpliceBoundary>>,
    conversions: Option<&'a mut Conversions>,
    pub(super) slot: usize,
    active_depth: usize,
}

/// Measure the production value visitor without copying its bytes into Python.
/// SQL compilation and positional row assembly are measured separately. This
/// entry retains every scalar, container, deadline, and capacity check used by
/// `Row::fill`; it does not implement an alternative escape algorithm.
pub(crate) fn encode_value(
    value: &Bound<'_, PyAny>,
    types: &ScalarTypes,
    context: &Context,
    budget: &dyn Checkpoint,
) -> PyResult<Vec<u8>> {
    check(value.py(), budget)?;
    let mut output = Vec::new();
    let progress = crate::control::Control::local(budget);
    let mut dictionary = None;
    Visit::new(
        &mut dictionary,
        types,
        context,
        &progress,
        SmallVec::new(),
        false,
        None,
    )
    .value(value, &mut output, None)?;
    check(value.py(), budget)?;
    Ok(output)
}

impl<'a> Visit<'a> {
    pub(super) fn prepared_preview(&self) -> bool {
        self.prepared_preview
    }

    #[inline]
    pub(super) fn new(
        dictionary: &'a mut Option<Box<dictionary::Cache>>,
        types: &'a ScalarTypes,
        context: &Context,
        budget: &'a dyn Checkpoint,
        path: SmallVec<[usize; 4]>,
        guard_splices: bool,
        conversions: Option<&'a mut Conversions>,
    ) -> Self {
        Self {
            dictionary,
            types,
            context: *context,
            budget,
            active: SmallVec::new(),
            path,
            work: 0,
            native_depth: 0,
            provider_operand: None,
            escape_diagnosed: false,
            standalone: false,
            prepared_preview: false,
            #[cfg(test)]
            preview_operand_depth: 0,
            guard_splices,
            splices: None,
            conversions,
            slot: 0,
            active_depth: 0,
        }
    }

    /// Install a batch parent on a fresh visitor. The first identity has
    /// no ancestors and always fits the inline stack. Every child still
    /// goes through the ordinary cycle and depth checks.
    #[inline]
    pub(super) fn with_outer(mut self, outer: Option<usize>) -> Self {
        debug_assert!(self.active.is_empty() && self.active_depth == 0 && self.native_depth == 0);
        if let Some(identity) = outer {
            self.active.push(identity);
            self.active_depth = 1;
        }
        self
    }

    fn reuse_text<const SCALAR_LABEL: bool>(
        &mut self,
        py: Python<'_>,
        reference: &crate::input::cell::TextReference<'_>,
        output: &mut Vec<u8>,
        budget: &dyn Checkpoint,
    ) -> PyResult<bool> {
        let context = self.context;
        if let Some(encoded) = self
            .dictionary
            .as_ref()
            .and_then(|cache| cache.cached(reference, &context))
            && (!SCALAR_LABEL || encoded.len() <= context.limit.saturating_sub(output.len()))
        {
            checkpoint_work(py, self.budget, &mut self.work, encoded.len())?;
            sqlaero_core::bind::writer::append(output, encoded, context.limit)
                .map_err(|error| errors::wire(py, error))?;
            return Ok(true);
        }
        if !dictionary::Cache::eligible(reference) {
            return Ok(false);
        }
        let mut cache = match self.dictionary.take() {
            Some(cache) => cache,
            None => crate::py_util::boxed(py, dictionary::Cache::new())?,
        };
        let result = cache.write::<SCALAR_LABEL>(py, reference, output, &context, budget, self);
        *self.dictionary = Some(cache);
        result.map(|()| true)
    }

    /// Check source identity only for an explicit OUT cell.
    pub(super) fn with_literal_none(
        &mut self,
        py: Python<'_>,
        index: usize,
        write: impl FnOnce(&mut dyn CellWriter) -> PyResult<()>,
    ) -> PyResult<()> {
        let mut writer = LiteralNoneWriter::new(self, index);
        write(&mut writer)?;
        writer.validate(py)
    }

    pub(super) fn native_cell<const TRACK_ROLE: bool>(
        &mut self,
        source: &mut dyn PreparedSource<'_>,
        row: usize,
        column: usize,
        output: &mut Vec<u8>,
    ) -> PyResult<FragmentRole> {
        let context = self.context;
        let budget = self.budget;
        if TRACK_ROLE {
            let mut output = sink::RoleSink::new(output);
            source.read_cell(
                row,
                column,
                &mut Mysql::new(&mut output, &context, self),
                budget,
            )?;
            Ok(output.role())
        } else {
            source
                .read_cell(row, column, &mut Mysql::new(output, &context, self), budget)
                .map(|()| FragmentRole::Scalar)
        }
    }

    pub(super) fn enter(&mut self, py: Python<'_>, identity: usize) -> PyResult<()> {
        self.enter_source(py, identity, true)
    }

    #[inline]
    pub(super) fn enter_source(
        &mut self,
        py: Python<'_>,
        identity: usize,
        container: bool,
    ) -> PyResult<()> {
        if (container && self.active_depth + self.native_depth >= 64)
            || match &*self.active {
                [] => false,
                [outer] => *outer == identity,
                active => {
                    crate::input::transparent::contains(py, active, identity, Some(self.budget))?
                }
            }
        {
            return Err(errors::client_format(
                py,
                ClientErrorCode::ContainerNesting,
                format_args!(
                    "{} contains a true cycle or exceeds 64 active container levels; current request was not sent",
                    path_text(&self.path)
                ),
            ));
        }
        if self.active.len() == self.active.capacity() {
            self.active
                .try_reserve(1)
                .map_err(|_| errors::memory_error(py))?;
        }
        self.active.push(identity);
        self.active_depth += usize::from(container);
        Ok(())
    }

    fn enter_transparent(
        &mut self,
        source: &crate::input::transparent::Value<'_>,
    ) -> PyResult<usize> {
        let py = source.payload().py();
        if source.intersects(&self.active, Some(self.budget))? {
            return Err(errors::client(
                py,
                ClientErrorCode::ContainerNesting,
                "transparent source input contains a true cycle; current request was not sent",
            ));
        }
        let previous = self.active.len();
        self.active
            .try_reserve(source.len())
            .map_err(|_| errors::memory_error(py))?;
        if let Err(error) =
            source.for_each_identity(Some(self.budget), |identity| self.active.push(identity))
        {
            self.active.truncate(previous);
            return Err(error);
        }
        // These owners emit no container and do not consume output depth.
        Ok(previous)
    }
    /// Defer a leaf's diagnostic index until failure. Containers still keep
    /// their actual ancestry while traversing; successful scalars need no
    /// path allocation or push/pop and preserve the identical error location.
    pub(super) fn value(
        &mut self,
        value: &Bound<'_, PyAny>,
        output: &mut Vec<u8>,
        child: Option<usize>,
    ) -> PyResult<()> {
        self.value_with(value, output, child, None, |_| ())
    }
    pub(super) fn value_role(
        &mut self,
        value: &Bound<'_, PyAny>,
        output: &mut Vec<u8>,
        child: Option<usize>,
    ) -> PyResult<FragmentRole> {
        self.value_with(value, output, child, None, std::convert::identity)
    }

    /// Keep ordinary traversal unit-returning while shape consumers receive
    /// the role from the same visitor. The projection is static native code.
    #[inline(always)]
    fn value_with<T>(
        &mut self,
        value: &Bound<'_, PyAny>,
        output: &mut Vec<u8>,
        child: Option<usize>,
        operand: Option<Role>,
        project: impl FnOnce(FragmentRole) -> T,
    ) -> PyResult<T> {
        let py = value.py();
        self.work += 1;
        if self.work >= 16384 {
            if let Err(error) = check(py, self.budget) {
                if let Some(index) = child {
                    self.try_push_error_index(index);
                }
                return Err(error);
            }
            self.work = 0;
        }
        // The shared primitive registry reads exact native facts. A scalar
        // leaf can finish before container recognition or extended dispatch.
        match scalar::try_write_primitive(value, output, &self.context, Some(self.budget)) {
            Ok(true) => return self.scalar_role(value, child, operand, project),
            Err(error) => {
                self.failed_value(value, child, &error);
                return Err(error);
            }
            Ok(false) => (),
        }
        self.extended_value(value, output, child, operand, project)
    }

    fn extended_value<T>(
        &mut self,
        value: &Bound<'_, PyAny>,
        output: &mut Vec<u8>,
        child: Option<usize>,
        operand: Option<Role>,
        project: impl FnOnce(FragmentRole) -> T,
    ) -> PyResult<T> {
        let py = value.py();
        let mut sequence = if let Some(sequence) = Sequence::plain(value)? {
            sequence
        } else {
            match scalar::try_write_extended(
                self.types,
                value,
                output,
                &self.context,
                Some(self.budget),
                self.prepared_preview(),
            ) {
                Ok(true) => return self.scalar_role(value, child, operand, project),
                Err(error) => {
                    self.failed_value(value, child, &error);
                    return Err(error);
                }
                Ok(false) => (),
            }
            let depth = self.path.len();
            match self.structured(value, expression::Output::Text(output), operand) {
                Ok(true) => return Ok(project(FragmentRole::Scalar)),
                Err(error) => {
                    self.failed_at(value, child, depth, &error);
                    return Err(error);
                }
                Ok(false) => (),
            }
            if RangeSource::recognizes(value) {
                self.allow_row(py, operand)?;
                return self
                    .range_source(value, output, child)
                    .map(|()| project(FragmentRole::Row));
            }
            let Some(kind) = sequence::kind(value, self.types) else {
                return self
                    .native_or_unsupported(value, output, child, operand)
                    .map(project);
            };
            let prepared = check_cycle(value, &self.active, Some(self.budget)).and_then(|()| {
                if kind == Kind::Dict {
                    self.types
                        .dicts
                        .values(value, Some(self.budget))
                        .map(Sequence::Iterator)
                } else {
                    self.types.sequences.prepare(value, kind, Some(self.budget))
                }
            });
            let prepared = match prepared {
                Ok(prepared) => prepared,
                Err(error) => {
                    self.failed_value(value, child, &error);
                    return Err(error);
                }
            };
            if matches!(kind, Kind::Dict | Kind::Keys | Kind::Values | Kind::Items)
                && let Sequence::Iterator(items) = prepared
            {
                self.allow_row(py, operand)?;
                return self
                    .write_dict_values(value, items, kind, output, child)
                    .map(|()| project(FragmentRole::Row));
            }
            prepared
        };
        self.allow_row(py, operand)?;
        self.sequence(&mut sequence, output, child)
            .map(|()| project(FragmentRole::Row))
    }

    #[inline(always)]
    fn scalar_role<T>(
        &mut self,
        value: &Bound<'_, PyAny>,
        child: Option<usize>,
        operand: Option<Role>,
        project: impl FnOnce(FragmentRole) -> T,
    ) -> PyResult<T> {
        if operand == Some(Role::Row) {
            let error = expression::requires_row(value.py());
            self.failed_value(value, child, &error);
            return Err(error);
        }
        Ok(project(FragmentRole::Scalar))
    }

    #[inline(never)]
    fn range_source(
        &mut self,
        source: &Bound<'_, PyAny>,
        output: &mut Vec<u8>,
        child: Option<usize>,
    ) -> PyResult<()> {
        match RangeSource::prepare(source, &self.active, Some(self.budget), cycle_error) {
            Ok(RangeSource::Native(integers)) => {
                self.native_integer_sequence(source, &integers, output, child)
            }
            Ok(RangeSource::Iterated(items)) => {
                self.sequence(&mut Sequence::Iterator(items), output, child)
            }
            Err(error) => {
                self.failed_value(source, child, &error);
                Err(error)
            }
        }
    }

    fn native_integer_sequence(
        &mut self,
        source: &Bound<'_, PyAny>,
        integers: &NativeIntegers,
        output: &mut Vec<u8>,
        child: Option<usize>,
    ) -> PyResult<()> {
        let py = source.py();
        if let Some(index) = child {
            self.push_index(py, index)?;
        }
        self.enter(py, source.as_ptr() as usize)?;
        let (mut number, step) = integers.first_and_step();
        let result = (|| {
            writer::byte(output, b'(', self.context.limit)
                .map_err(|error| errors::wire(py, error))?;
            if let Some(range) = integers.chunk_range(0, integers.length)
                && self.try_vector_chunk(
                    output,
                    0,
                    sqlaero_transcode::value::ChunkRef::Range(range),
                    integers.length,
                )
            {
                return writer::byte(output, b')', self.context.limit)
                    .map_err(|error| errors::wire(py, error));
            }
            self.sequence_items(py, integers.length, output, |visit, index, output| {
                if let Err(error) = visit.checkpoint(py, 1) {
                    visit.try_push_error_index(index);
                    return Err(error);
                }
                if let Err(wire) =
                    sqlaero_core::bind::scalar::integer(output, number, visit.context.limit)
                {
                    let error = errors::wire(py, wire);
                    if let Ok(value) = NativeIntegers::diagnostic_value(py, number) {
                        visit.failed_value(&value, Some(index), &error);
                    } else {
                        visit.try_push_error_index(index);
                    }
                    return Err(error);
                }
                // Only the unused post-final term can wrap. Each written
                // value was proved to fit when the range was qualified.
                number = number.wrapping_add(step);
                Ok(())
            })?;
            writer::byte(output, b')', self.context.limit).map_err(|error| errors::wire(py, error))
        })();
        self.active.pop();
        self.active_depth -= 1;
        if result.is_ok() && child.is_some() {
            self.path.pop();
        }
        result
    }

    #[inline(never)]
    fn write_dict_values(
        &mut self,
        owner: &Bound<'_, PyAny>,
        mut items: Forward<'_>,
        kind: Kind,
        output: &mut Vec<u8>,
        child: Option<usize>,
    ) -> PyResult<()> {
        let py = owner.py();
        let length = items.length;
        self.write_sequence(
            py,
            owner.as_ptr() as usize,
            output,
            child,
            |visit, output| {
                dict::visit_values(&mut items, kind, Some(visit.budget), |index, value| {
                    let value = value.inspect_err(|_| {
                        visit.try_push_error_index(index);
                    })?;
                    visit.value(value, output, Some(index))?;
                    if index + 1 < length {
                        writer::byte(output, b',', visit.context.limit)
                            .map_err(|error| errors::wire(py, error))?;
                    }
                    Ok(())
                })
            },
        )
    }

    // Keep the existing specialized list and tuple paths for both consumers.
    #[inline(always)]
    fn sequence(
        &mut self,
        sequence: &mut Sequence<'_>,
        output: &mut Vec<u8>,
        child: Option<usize>,
    ) -> PyResult<()> {
        let owner = sequence.owner();
        let py = owner.py();
        self.write_sequence(
            py,
            owner.as_ptr() as usize,
            output,
            child,
            |visit, output| match sequence {
                Sequence::List(list) => visit.list_items(list, output),
                Sequence::Tuple(tuple) => visit.tuple_items(tuple, output),
                Sequence::Iterator(items) => {
                    visit.sequence_items(py, items.length, output, |visit, index, output| {
                        let value = items.next(Some(visit.budget)).inspect_err(|_| {
                            visit.try_push_error_index(index);
                        })?;
                        visit.value(value, output, Some(index))?;
                        if index + 1 == items.length {
                            items.check_length().inspect_err(|_| {
                                visit.try_push_error_index(index + 1);
                            })?;
                        }
                        Ok(())
                    })
                }
            },
        )
    }

    pub(super) fn row_sequence(
        &mut self,
        row: &RolloverSequence<'_>,
        output: &mut Vec<u8>,
        child: Option<usize>,
    ) -> PyResult<()> {
        let owner = row.owner();
        let py = owner.py();
        self.write_sequence(
            py,
            owner.as_ptr() as usize,
            output,
            child,
            |visit, output| match row {
                RolloverSequence::List(list) => visit.list_items(list, output),
                RolloverSequence::Tuple(tuple) => visit.tuple_items(tuple, output),
                RolloverSequence::Iterator(_) => {
                    visit.sequence_items(py, row.len(), output, |visit, index, output| {
                        let value = row.row_item(index, Some(visit.budget)).inspect_err(|_| {
                            visit.try_push_error_index(index);
                        })?;
                        visit.value(&value, output, Some(index))
                    })
                }
            },
        )
    }

    #[inline(always)]
    fn write_sequence(
        &mut self,
        py: Python<'_>,
        identity: usize,
        output: &mut Vec<u8>,
        child: Option<usize>,
        write_items: impl FnOnce(&mut Self, &mut Vec<u8>) -> PyResult<()>,
    ) -> PyResult<()> {
        if let Some(index) = child {
            self.push_index(py, index)?;
        }
        self.enter(py, identity)?;
        let result = (|| {
            writer::byte(output, b'(', self.context.limit)
                .map_err(|error| errors::wire(py, error))?;
            write_items(self, output)?;
            writer::byte(output, b')', self.context.limit).map_err(|error| errors::wire(py, error))
        })();
        self.active.pop();
        self.active_depth -= 1;
        if result.is_ok() && child.is_some() {
            self.path.pop();
        }
        result
    }

    #[inline(never)]
    fn list_items(&mut self, value: &Bound<'_, PyList>, output: &mut Vec<u8>) -> PyResult<()> {
        self.sequence_items(value.py(), value.len(), output, |visit, index, output| {
            let item = sequence::list_item(value, index).inspect_err(|_| {
                visit.try_push_error_index(index);
            })?;
            visit.value(&item, output, Some(index))
        })
    }

    #[inline(never)]
    fn tuple_items(&mut self, value: &Bound<'_, PyTuple>, output: &mut Vec<u8>) -> PyResult<()> {
        let items = sequence::tuple_items(value);
        self.sequence_items(value.py(), items.len(), output, |visit, index, output| {
            visit.value(&items[index], output, Some(index))
        })
    }

    fn sequence_items(
        &mut self,
        py: Python<'_>,
        width: usize,
        output: &mut Vec<u8>,
        mut value: impl FnMut(&mut Self, usize, &mut Vec<u8>) -> PyResult<()>,
    ) -> PyResult<()> {
        for index in 0..width {
            if index != 0 {
                writer::byte(output, b',', self.context.limit)
                    .map_err(|error| errors::wire(py, error))?;
            }
            value(self, index, output)?;
        }
        Ok(())
    }

    #[cold]
    fn native_or_unsupported(
        &mut self,
        value: &Bound<'_, PyAny>,
        output: &mut Vec<u8>,
        child: Option<usize>,
        operand: Option<Role>,
    ) -> PyResult<FragmentRole> {
        let py = value.py();
        if let Some(index) = child {
            self.push_index(py, index)?;
        }
        let mut delegated = false;
        let result = (|| {
            if crate::input::transparent::contains(
                py,
                &self.active,
                value.as_ptr() as usize,
                Some(self.budget),
            )? {
                return Err(errors::client(
                    py,
                    ClientErrorCode::ContainerNesting,
                    "input contains a true cycle; current request was not sent",
                ));
            }
            if let Some(source) = self.types.transparent(
                value,
                self.budget,
                crate::input::transparent::UnwrapPolicy {
                    stop_at_sequence: true,
                    provider_source_precedes_enum: false,
                    unwrap_numpy_object: false,
                },
            )? {
                let previous = self.enter_transparent(&source)?;
                delegated = true;
                let result = self.value_with(
                    source.payload(),
                    output,
                    None,
                    operand,
                    std::convert::identity,
                );
                self.active.truncate(previous);
                return result;
            }
            let Some(mut source) = mysql_source(value, self.types, self.budget)? else {
                return Err(unsupported(value));
            };
            let container = source.shape() != Shape::Scalar;
            if container {
                self.allow_row(py, operand)?;
            } else if operand == Some(Role::Row) {
                return Err(expression::requires_row(py));
            }
            self.enter_source(py, value.as_ptr() as usize, container)?;
            let result = if container {
                self.native_value(source.as_mut(), output)
                    .map(|()| FragmentRole::Row)
            } else {
                let previous = std::mem::replace(&mut self.provider_operand, operand);
                let mut output = sink::RoleSink::new(output);
                let context = self.context;
                let budget = self.budget;
                let mut cell = Mysql::new(&mut output, &context, self);
                let result = source.read_cell(0, 0, &mut cell, budget);
                delegated = cell.delegated_object();
                self.provider_operand = previous;
                result.map(|()| output.role())
            };
            self.active.pop();
            self.active_depth -= usize::from(container);
            result
        })();
        if let Err(error) = &result
            && !delegated
        {
            self.failed_value(value, None, error);
        }
        if result.is_ok() && child.is_some() {
            self.pop_index();
        }
        result
    }

    pub(super) fn native_value<'py>(
        &mut self,
        source: &mut dyn PreparedSource<'py>,
        output: &mut Vec<u8>,
    ) -> PyResult<()> {
        let py = source.owner().py();
        let context = self.context;
        let budget = self.budget;
        match source.shape() {
            Shape::Scalar => {
                source.read_cell(0, 0, &mut Mysql::new(output, &context, self), budget)
            }
            Shape::Vector { length } => {
                writer::byte(output, b'(', self.context.limit).map_err(|e| errors::wire(py, e))?;
                if source.drain_chunks(&mut Mysql::new(output, &context, self), budget)? {
                    return writer::byte(output, b')', context.limit)
                        .map_err(|error| errors::wire(py, error));
                }
                self.native_vector_cells(py, source, length, output)
            }
            Shape::Record { fields } => self.native_row(source, 0, fields, output),
            Shape::Tensor { .. } => Err(tensor_error(py)),
            Shape::Table { rows, columns } => {
                writer::byte(output, b'(', self.context.limit).map_err(|e| errors::wire(py, e))?;
                if columns != 0 && rows != 0 {
                    // Sibling rows have the same depth and operand role.
                    // Keep the first row's path for a failed depth check.
                    self.push_index(py, 0)?;
                    self.enter_native(py)?;
                    self.pop_index();
                    let result =
                        self.native_table_rows::<true, false>(py, source, rows, columns, output);
                    self.leave_native();
                    result?;
                } else if columns == 0 {
                    self.native_table_rows::<false, true>(py, source, rows, columns, output)?;
                } else {
                    self.native_table_rows::<false, false>(py, source, rows, columns, output)?;
                }
                writer::byte(output, b')', self.context.limit).map_err(|e| errors::wire(py, e))
            }
        }
    }

    /// Write the actual cells of a started vector, including native projections.
    #[inline(always)]
    fn native_vector_cells<'py>(
        &mut self,
        py: Python<'py>,
        source: &mut dyn PreparedSource<'py>,
        length: usize,
        output: &mut Vec<u8>,
    ) -> PyResult<()> {
        let context = self.context;
        let budget = self.budget;
        let limit = context.limit;
        for index in 0..length {
            self.push_index(py, index)?;
            if index != 0 {
                writer::byte(output, b',', limit).map_err(|error| errors::wire(py, error))?;
            }
            source.read_cell(index, 0, &mut Mysql::new(output, &context, self), budget)?;
            self.pop_index();
        }
        writer::byte(output, b')', limit).map_err(|error| errors::wire(py, error))
    }

    fn native_table_rows<'py, const SHARED_DEPTH: bool, const EMPTY_ROW: bool>(
        &mut self,
        py: Python<'py>,
        source: &mut dyn PreparedSource<'py>,
        rows: usize,
        columns: usize,
        output: &mut Vec<u8>,
    ) -> PyResult<()> {
        for row in 0..rows {
            if row != 0 {
                writer::byte(output, b',', self.context.limit).map_err(|e| errors::wire(py, e))?;
            }
            self.push_index(py, row)?;
            if EMPTY_ROW {
                self.checkpoint(py, 1)?;
            }
            if !SHARED_DEPTH {
                self.enter_native(py)?;
            }
            let result = self.native_row(source, row, columns, output);
            if !SHARED_DEPTH {
                self.leave_native();
            }
            result?;
            self.pop_index();
        }
        Ok(())
    }

    fn native_row<'py>(
        &mut self,
        source: &mut dyn PreparedSource<'py>,
        row: usize,
        columns: usize,
        output: &mut Vec<u8>,
    ) -> PyResult<()> {
        let py = source.owner().py();
        let context = self.context;
        let budget = self.budget;
        writer::byte(output, b'(', self.context.limit).map_err(|e| errors::wire(py, e))?;
        for column in 0..columns {
            if column != 0 {
                writer::byte(output, b',', self.context.limit).map_err(|e| errors::wire(py, e))?;
            }
            self.push_index(py, column)?;
            source.read_cell(row, column, &mut Mysql::new(output, &context, self), budget)?;
            self.pop_index();
        }
        writer::byte(output, b')', self.context.limit).map_err(|e| errors::wire(py, e))
    }

    /// Keep Python diagnostic construction off the successful traversal frame.
    /// The actual failure, child index, and best-effort note stay unchanged.
    #[cold]
    #[inline(never)]
    fn failed_value(&mut self, value: &Bound<'_, PyAny>, child: Option<usize>, error: &PyErr) {
        self.failed_at(value, child, self.path.len(), error);
    }

    // Descendants may already have recorded their indices during unwinding.
    #[cold]
    fn failed_at(
        &mut self,
        value: &Bound<'_, PyAny>,
        child: Option<usize>,
        depth: usize,
        error: &PyErr,
    ) {
        self.escape_diagnosed = true;
        if let Some(index) = child {
            if self.path.try_reserve(1).is_err() {
                return;
            }
            self.path.insert(depth, index);
        }
        if let Ok(summary) = self.types.diagnostic(value) {
            errors::note_format(
                value.py(),
                error,
                format_args!("failed escape input: {summary}"),
            );
        }
    }

    #[cold]
    fn try_push_error_index(&mut self, index: usize) -> bool {
        if self.path.try_reserve(1).is_err() {
            return false;
        }
        self.path.push(index);
        true
    }
}

impl CellWriter for Visit<'_> {
    fn try_vector_chunk(
        &mut self,
        output: &mut Vec<u8>,
        start_index: usize,
        chunk: sqlaero_transcode::value::ChunkRef<'_>,
        work: usize,
    ) -> bool {
        let Some(next) = self.work.checked_add(work).filter(|&next| next < 16384) else {
            return false;
        };
        if !sqlaero_core::bind::value::TextSink::try_write_vector_chunk(
            output,
            chunk,
            start_index != 0,
            self.context.limit,
        ) {
            return false;
        }
        self.work = next;
        true
    }

    fn referenced_text(
        &mut self,
        py: Python<'_>,
        reference: &crate::input::cell::TextReference<'_>,
        output: &mut Vec<u8>,
        budget: &dyn Checkpoint,
    ) -> PyResult<bool> {
        if reference.scalar_label {
            self.reuse_text::<true>(py, reference, output, budget)
        } else {
            self.reuse_text::<false>(py, reference, output, budget)
        }
    }

    fn source(
        &mut self,
        source: &mut dyn PreparedSource<'_>,
        output: &mut Vec<u8>,
    ) -> PyResult<FragmentRole> {
        let py = source.owner().py();
        let shape = source.shape();
        let container = shape != Shape::Scalar;
        if container {
            self.enter_native(py)?;
        }
        let result = self.native_value(source, output);
        if container {
            self.leave_native();
        }
        result.map(|()| {
            if container {
                FragmentRole::Row
            } else {
                FragmentRole::Scalar
            }
        })
    }

    fn python_role(
        &mut self,
        value: &Bound<'_, PyAny>,
        output: &mut Vec<u8>,
        child: Option<usize>,
    ) -> PyResult<FragmentRole> {
        let operand = self.provider_operand.take();
        let result = self.value_with(value, output, child, operand, std::convert::identity);
        self.provider_operand = operand;
        result
    }

    fn native_python(
        &mut self,
        value: &Bound<'_, PyAny>,
        sink: &mut dyn ParameterSink,
        child: Option<usize>,
    ) -> PyResult<()> {
        let py = value.py();
        let depth = self.path.len();
        let mut delegated = false;
        let source = (|| {
            self.checkpoint(py, 1)?;
            if scalar::try_write_native(self.types, value, sink, &self.context, Some(self.budget))?
            {
                return Ok(None);
            }
            if self.structured(value, expression::Output::Parameter(sink), None)? {
                if let Some(splices) = self.splices.take() {
                    sink.add_splices(splices)
                        .map_err(|error| sink::failure(py, error))?;
                }
                return Ok(None);
            }
            check_cycle(value, &self.active, Some(self.budget))?;
            if let Some(source) = self.types.transparent(
                value,
                self.budget,
                crate::input::transparent::UnwrapPolicy {
                    stop_at_sequence: false,
                    provider_source_precedes_enum: false,
                    unwrap_numpy_object: false,
                },
            )? {
                let previous = self.enter_transparent(&source)?;
                return Ok(Some((source, previous)));
            }
            if let Some(kind) = sequence::kind(value, self.types) {
                if !sequence::is_plain(value) {
                    if kind == Kind::Dict {
                        self.types.dicts.values(value, Some(self.budget))?;
                    } else {
                        self.types
                            .sequences
                            .prepare(value, kind, Some(self.budget))?;
                    }
                }
                return Err(sink::fragment_error(py));
            }
            if let Some(mut source) = mysql_source(value, self.types, self.budget)? {
                if source.shape() != Shape::Scalar {
                    return Err(sink::fragment_error(py));
                }
                self.enter_source(py, value.as_ptr() as usize, false)?;
                let context = self.context;
                let budget = self.budget;
                let mut cell = Mysql::new(sink, &context, self).with_object_child(child);
                let result = source.read_cell(0, 0, &mut cell, budget);
                delegated = cell.delegated_object();
                self.active.pop();
                return result.map(|()| None);
            }
            Err(unsupported(value))
        })()
        .map_err(|error| {
            let error = sink.take_display_error().unwrap_or(error);
            if !delegated {
                self.failed_at(value, child, depth, &error);
            }
            error
        })?;
        let Some((source, previous)) = source else {
            return Ok(());
        };
        let result = self.native_python(source.payload(), sink, child);
        self.active.truncate(previous);
        result
    }

    fn with_object_scalar<'py>(
        &mut self,
        owner: &Bound<'py, PyAny>,
        value: &Bound<'py, PyAny>,
        sequences_first: bool,
        consume: &mut ObjectConsumer<'_, 'py>,
    ) -> PyResult<bool> {
        let chain = crate::input::transparent::read_object(
            owner,
            value,
            self.types,
            &self.active,
            self.budget,
            crate::input::transparent::UnwrapPolicy {
                stop_at_sequence: sequences_first,
                provider_source_precedes_enum: false,
                unwrap_numpy_object: true,
            },
            |py, is_enum| {
                if is_enum {
                    errors::client(
                        py,
                        ClientErrorCode::ContainerNesting,
                        "transparent source input contains a true cycle; current request was not sent",
                    )
                } else {
                    cycle_error(py)
                }
            },
        )?;
        let previous = self.active.len();
        self.active
            .try_reserve(chain.len())
            .map_err(|_| errors::memory_error(value.py()))?;
        let result = chain
            .for_each_identity(Some(self.budget), |id| self.active.push(id))
            .and_then(|()| {
                let previous = std::mem::take(&mut self.escape_diagnosed);
                let result = consume(self, chain.payload());
                if let Err(error) = &result
                    && !self.escape_diagnosed
                {
                    self.failed_value(chain.payload(), None, error);
                }
                self.escape_diagnosed |= previous;
                result
            });
        self.active.truncate(previous);
        result.map(|()| true)
    }

    fn python(
        &mut self,
        value: &Bound<'_, PyAny>,
        output: &mut Vec<u8>,
        child: Option<usize>,
    ) -> PyResult<()> {
        self.python_role(value, output, child).map(|_| ())
    }
    fn enter_native(&mut self, py: Python<'_>) -> PyResult<()> {
        self.allow_row(py, self.provider_operand)?;
        if self.active_depth + self.native_depth >= 64 {
            return Err(errors::client_format(
                py,
                ClientErrorCode::ContainerNesting,
                format_args!(
                    "{} exceeds 64 active container levels; current request was not sent",
                    path_text(&self.path)
                ),
            ));
        }
        self.native_depth += 1;
        Ok(())
    }
    fn leave_native(&mut self) {
        self.native_depth -= 1;
    }
    #[inline(always)]
    fn push_index(&mut self, py: Python<'_>, index: usize) -> PyResult<()> {
        if self.path.len() == self.path.capacity() {
            self.path
                .try_reserve(1)
                .map_err(|_| errors::memory_error(py))?;
        }
        self.path.push(index);
        Ok(())
    }
    fn pop_index(&mut self) {
        self.path.pop();
    }
    fn checkpoint(&mut self, py: Python<'_>, work: usize) -> PyResult<()> {
        checkpoint_work(py, self.budget, &mut self.work, work)
    }
}

fn checkpoint_work(
    py: Python<'_>,
    budget: &dyn Checkpoint,
    count: &mut usize,
    work: usize,
) -> PyResult<()> {
    *count = count.saturating_add(work);
    if *count >= 16384 {
        *count = 0;
        check(py, budget)?;
    }
    Ok(())
}

pub(super) fn path_text(path: &[usize]) -> sqlaero_transcode::diagnostic::Indices<'_> {
    sqlaero_transcode::diagnostic::Indices::new("args", path)
}

#[cold]
fn prepare_error(py: Python<'_>, error: crate::input::source::PrepareError) -> PyErr {
    use crate::input::source::PrepareError;
    match error {
        PrepareError::Py(error) => error,
        PrepareError::ContainerNesting(message) => super::super::cell::input_limit(
            py,
            crate::input::cell::InputLimit::ContainerNesting,
            message,
        ),
    }
}
