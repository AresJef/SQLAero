//! Adapt input owners into logical rows and bind their positions.

use super::super::{
    cell::{CellWriter, FragmentRole, Mysql},
    custom_escape::{self, Conversions},
    cycle_error, is_sql_structure,
    rollover::RolloverSequence,
    scalar,
    sink::{self, ParameterSink},
};
use super::visit::{Visit, mysql_source, path_text, tensor_error};
use super::{dictionary, display, out, prepared_count, prepared_display};
use crate::control::{Checkpoint, check};
use crate::input::sequence::{self, RangeSource};
use crate::input::source::{self, PreparedSource, Shape};
use crate::{errors, input::ScalarTypes};
use pyo3::prelude::*;
use smallvec::{SmallVec, smallvec};
use sqlaero_core::bind::{
    Context,
    batch::Layout,
    template::{SpliceBoundary, Template, TextCursor, TextStep},
    writer,
};
use sqlaero_core::error::ClientErrorCode;
use std::ops::Range;

/// Project the existing native input roles only at the public auxiliary
/// boundary. All final fragments are strings; no result-pool quota or SQL
/// timeout is inherited, and no output feeds back into execution.
pub(crate) fn escape<'py>(
    data: &Bound<'py, PyAny>,
    many: bool,
    itemize: bool,
    types: &ScalarTypes,
    context: &Context,
) -> PyResult<Bound<'py, PyAny>> {
    let py = data.py();
    let context = Context {
        limit: usize::MAX,
        ..*context
    };
    let budget = crate::control::Control::unlimited();
    if !many && itemize && RangeSource::recognizes(data) {
        return project_range(data, types, &context, &budget);
    }
    let mut rows = Rows::new(data, many, itemize, types, &budget)?;
    let mut scratch = ProjectionScratch::default();
    if rows.public_batch() {
        let output = crate::py_util::list(py, [])?;
        while let Some(row) = rows.next(types, &budget)? {
            output.append(row.project(py, types, &context, &budget, &mut scratch)?)?;
            scratch.release_large_buffers();
        }
        check(py, &budget)?;
        Ok(output.into_any())
    } else {
        let row = rows.next(types, &budget)?.ok_or_else(|| {
            errors::client(
                py,
                ClientErrorCode::InternalState,
                "root projection did not produce its logical row",
            )
        })?;
        let value = row.project(py, types, &context, &budget, &mut scratch)?;
        check(py, &budget)?;
        Ok(value)
    }
}

#[inline(never)]
fn project_range<'py>(
    source: &Bound<'py, PyAny>,
    types: &ScalarTypes,
    context: &Context,
    budget: &dyn Checkpoint,
) -> PyResult<Bound<'py, PyAny>> {
    let py = source.py();
    let prepared = RangeSource::prepare(source, &[], Some(budget), cycle_error)
        .inspect_err(|error| note_preparation(py, error, None))?;
    let projected = match prepared {
        RangeSource::Native(integers) => {
            check(py, budget)?;
            let mut formatted = sqlaero_transcode::number::IntegerBuffer::new();
            let mut values = Vec::new();
            let (mut number, step) = integers.first_and_step();
            for index in 0..integers.length {
                // Exact range has no user iterator. Keep the original
                // per-position interruption checks and diagnostic coordinate.
                let value = crate::control::callback(py, Some(budget), || {
                    let value = number;
                    // Only the unused post-final term can wrap.
                    number = number.wrapping_add(step);
                    Ok(value)
                })
                .inspect_err(|error| {
                    errors::note_format(
                        py,
                        error,
                        format_args!("while binding args[{index}]; current request was not sent"),
                    );
                })?;
                let value = display(py, formatted.format(value).as_bytes(), context.codec)?;
                values
                    .try_reserve(1)
                    .map_err(|_| errors::memory_error(py))?;
                values.push(value.into_any().unbind());
            }
            check(py, budget)?;
            crate::py_util::tuple_from_ready_vec(py, values)?.into_any()
        }
        RangeSource::Iterated(sequence) => Row {
            value: source.clone(),
            input: RowInput::Sequence(SequenceRef::Owned(RolloverSequence::from_forward(
                sequence, false,
            )?)),
            outer: None,
            path: SmallVec::new(),
            itemize: true,
            zero_positions: false,
            dictionary: &mut None,
        }
        .project(
            py,
            types,
            context,
            budget,
            &mut ProjectionScratch::default(),
        )?,
    };
    check(py, budget)?;
    Ok(projected)
}

#[derive(Default)]
struct ProjectionScratch {
    encoded: Vec<u8>,
    values: Vec<Py<PyAny>>,
}

impl ProjectionScratch {
    fn release_large_buffers(&mut self) {
        // Keep ordinary row capacity only. A long field or wide row must
        // not pin a correspondingly large scratch allocation for the batch.
        const RETAIN_BYTES: usize = 4096;
        if self.encoded.capacity() > RETAIN_BYTES {
            self.encoded = Vec::new();
        }
        if self.values.capacity() > RETAIN_BYTES / std::mem::size_of::<Py<PyAny>>() {
            self.values = Vec::new();
        }
    }
}

/// Retain an input owner and advance one logical row at a time. Native typed
/// providers retain their own current chunk; neither path materializes a batch.
pub(crate) struct Rows<'py> {
    root: Bound<'py, PyAny>,
    outer: Option<RolloverSequence<'py>>,
    single: Option<RolloverSequence<'py>>,
    native: Option<Box<dyn PreparedSource<'py> + 'py>>,
    dictionary: Option<Box<dictionary::Cache>>,
    itemize: bool,
    many: bool,
    position: usize,
    count: usize,
    empty: bool,
}
impl<'py> Rows<'py> {
    fn public_batch(&self) -> bool {
        self.outer.is_some()
            || self
                .native
                .as_ref()
                .is_some_and(|source| match source.shape() {
                    Shape::Table { .. } => true,
                    Shape::Vector { .. } | Shape::Record { .. } => self.many,
                    Shape::Scalar | Shape::Tensor { .. } => false,
                })
    }
    pub(crate) fn remaining(&self) -> usize {
        self.count.saturating_sub(self.position)
    }
    pub(crate) fn empty_root(&self) -> bool {
        self.empty
    }
    pub(crate) fn is_batch(&self) -> bool {
        self.many
            || self
                .native
                .as_ref()
                .is_some_and(|v| matches!(v.shape(), Shape::Table { .. }))
    }
    pub(crate) fn new(
        root: &Bound<'py, PyAny>,
        many: bool,
        itemize: bool,
        types: &ScalarTypes,
        budget: &dyn Checkpoint,
    ) -> PyResult<Self> {
        Self::prepare(root, many, itemize, types, budget)
            .inspect_err(|error| note_preparation(root.py(), error, None))
    }
    fn prepare(
        root: &Bound<'py, PyAny>,
        many: bool,
        itemize: bool,
        types: &ScalarTypes,
        budget: &dyn Checkpoint,
    ) -> PyResult<Self> {
        let sequence = RolloverSequence::from(root, types, &[], Some(budget))?;
        // A single SQL structure is already a scalar binding. Its original
        // owner still goes to the visitor for role checks and conversion.
        let structured_root = !many && sequence.is_none() && is_sql_structure(root);
        let native =
            if sequence.is_none() && !structured_root && !scalar::is_exact_spatial_scalar(root) {
                mysql_source(root, types, budget)?
            } else {
                None
            };
        if native.is_none()
            && sequence.is_none()
            && !structured_root
            && root.get_type().hasattr("__aiter__")?
        {
            return Err(pyo3::exceptions::PyTypeError::new_err(
                "args must be synchronous, not AsyncIterable",
            ));
        }
        let (outer, single) = if many {
            (sequence, None)
        } else {
            (None, sequence)
        };
        let (count, empty) = match native.as_ref().map(|v| v.shape()) {
            Some(Shape::Vector { length }) => {
                (if many { length.max(1) } else { 1 }, many && length == 0)
            }
            Some(Shape::Record { fields }) => {
                (if many { fields.max(1) } else { 1 }, many && fields == 0)
            }
            Some(Shape::Scalar) => (1, false),
            Some(Shape::Table { rows, .. }) => (rows.max(1), rows == 0),
            Some(Shape::Tensor { .. }) => return Err(tensor_error(root.py())),
            None => (
                outer.as_ref().map_or(1, |v| v.len().max(1)),
                outer.as_ref().is_some_and(|v| v.len() == 0),
            ),
        };
        Ok(Self {
            root: root.clone(),
            outer,
            single,
            native,
            dictionary: None,
            itemize,
            many,
            position: 0,
            count,
            empty,
        })
    }
    pub(crate) fn next<'r>(
        &'r mut self,
        types: &ScalarTypes,
        budget: &dyn Checkpoint,
    ) -> PyResult<Option<Row<'r, 'py>>> {
        let Some(index) = self.next_index() else {
            return Ok(None);
        };
        self.at(index, types, budget).map(Some)
    }

    /// Advance before preparing a fresh row. A retained rollover row
    /// already has its index and must not advance the input again.
    #[inline]
    pub(super) fn next_index(&mut self) -> Option<usize> {
        if self.position >= self.count {
            return None;
        }
        let index = self.position;
        self.position += 1;
        Some(index)
    }

    pub(super) fn position(&self) -> usize {
        self.position
    }

    /// Re-encode only the retained rollover row after a real session change.
    pub(crate) fn at<'r>(
        &'r mut self,
        index: usize,
        types: &ScalarTypes,
        budget: &dyn Checkpoint,
    ) -> PyResult<Row<'r, 'py>> {
        let py = self.root.py();
        let selected = (self.public_batch() && !self.empty).then_some(index);
        self.prepare_at(selected, types, budget)
            .inspect_err(|error| note_preparation(py, error, selected))
    }
    fn prepare_at<'r>(
        &'r mut self,
        selected: Option<usize>,
        types: &ScalarTypes,
        budget: &dyn Checkpoint,
    ) -> PyResult<Row<'r, 'py>> {
        let dictionary = &mut self.dictionary;
        if let Some(native) = self.native.as_mut() {
            if let Some(index) = selected {
                let outer = self.root.as_ptr() as usize;
                return match native.child(index, budget)? {
                    source::Child::Python(value) => Row::from_value(
                        value,
                        outer,
                        index,
                        self.itemize,
                        types,
                        budget,
                        dictionary,
                    ),
                    source::Child::Native(source) => Ok(Row {
                        value: self.root.clone(),
                        outer: Some(outer),
                        path: smallvec![index],
                        itemize: self.itemize,
                        zero_positions: false,
                        dictionary,
                        input: RowInput::Native(NativeRow {
                            source: SourceRef::Selected(source),
                        }),
                    }),
                };
            }
            return Ok(Row {
                value: self.root.clone(),
                outer: None,
                path: SmallVec::new(),
                itemize: self.itemize,
                zero_positions: self.empty,
                dictionary,
                input: RowInput::Native(NativeRow {
                    source: SourceRef::Borrowed(native.as_mut()),
                }),
            });
        }
        if let (Some(outer), Some(index)) = (&self.outer, selected) {
            let value = outer.row_item(index, Some(budget))?;
            return Row::from_value(
                value,
                outer.identity(),
                index,
                self.itemize,
                types,
                budget,
                dictionary,
            );
        }
        let value = self.root.clone();
        let sequence = self.single.as_ref().map(SequenceRef::Borrowed);
        let input = if let Some(sequence) = sequence {
            RowInput::Sequence(sequence)
        } else {
            RowInput::Scalar
        };
        Ok(Row {
            value,
            input,
            outer: None,
            path: SmallVec::new(),
            itemize: self.itemize,
            zero_positions: self.empty,
            dictionary,
        })
    }
}

fn note_preparation(py: Python<'_>, error: &PyErr, index: Option<usize>) {
    if let Some(index) = index {
        errors::note_format(
            py,
            error,
            format_args!("while binding args[{index}]; current request was not sent"),
        );
    } else {
        errors::note_format(
            py,
            error,
            format_args!("while binding args; current request was not sent"),
        );
    }
}

enum SourceRef<'r, 'py> {
    Borrowed(&'r mut (dyn PreparedSource<'py> + 'py)),
    Owned(Box<dyn PreparedSource<'py> + 'py>),
    Selected(source::Selected<'r, 'py>),
}

/// A single root strategy stays in Rows; a batch child owns its independently
/// prepared strategy. Re-encoding never clones an iterator or normalized Box.
enum SequenceRef<'r, 'py> {
    Borrowed(&'r RolloverSequence<'py>),
    Owned(RolloverSequence<'py>),
}
impl<'py> SequenceRef<'_, 'py> {
    fn sequence(&self) -> &RolloverSequence<'py> {
        match self {
            Self::Borrowed(value) => value,
            Self::Owned(value) => value,
        }
    }
}
impl<'py> SourceRef<'_, 'py> {
    fn source(&mut self) -> &mut (dyn PreparedSource<'py> + '_) {
        match self {
            Self::Borrowed(v) => *v,
            Self::Owned(v) => v.as_mut(),
            Self::Selected(v) => v,
        }
    }
    fn shape(&self) -> Shape {
        match self {
            Self::Borrowed(v) => v.shape(),
            Self::Owned(v) => v.shape(),
            Self::Selected(v) => v.shape(),
        }
    }
}
struct NativeRow<'r, 'py> {
    source: SourceRef<'r, 'py>,
}

/// The output for one rendered text row and the optional results it can reuse
/// if VALUES packet splitting requires the same position to be rebound.
pub(super) struct TextOutput<'a> {
    pub(super) bytes: &'a mut Vec<u8>,
    pub(super) conversions: Option<&'a mut Conversions>,
}

/// One width snapshot and the optional immutable SQL position metadata.
pub(super) struct Positions<'a> {
    pub(super) width: usize,
    pub(super) template: Option<&'a Template>,
}

/// A row has one prepared strategy; ordinary scalars need neither provider.
enum RowInput<'r, 'py> {
    Scalar,
    Sequence(SequenceRef<'r, 'py>),
    Native(NativeRow<'r, 'py>),
}

type NativeInput<'a, 'py> = (Shape, &'a mut (dyn PreparedSource<'py> + 'a));

impl<'r, 'py> RowInput<'r, 'py> {
    // Keep provider discovery out of the sequence-row construction path.
    #[inline(never)]
    fn non_sequence(
        value: &Bound<'py, PyAny>,
        types: &ScalarTypes,
        budget: &dyn Checkpoint,
    ) -> PyResult<Self> {
        if !scalar::is_exact_spatial_scalar(value)
            && let Some(source) = mysql_source(value, types, budget)?
        {
            return Ok(Self::Native(NativeRow {
                source: SourceRef::Owned(source),
            }));
        }
        Ok(Self::Scalar)
    }

    #[inline(always)]
    fn open<'a>(
        &'a mut self,
        value: &Bound<'py, PyAny>,
        itemize: bool,
        visit: &mut Visit<'_>,
    ) -> PyResult<(Option<SequenceRef<'r, 'py>>, Option<NativeInput<'a, 'py>>)> {
        let py = value.py();
        // Keep Sequence's original local-drop lifetime and NativeRow's
        // original value-before-provider field-drop order.
        match std::mem::replace(self, RowInput::Scalar) {
            RowInput::Sequence(sequence) => {
                if itemize {
                    visit.enter(py, sequence.sequence().identity())?;
                }
                return Ok((Some(sequence), None));
            }
            input => *self = input,
        }
        // The prepared logical shape belongs to this row. Resolve its
        // owner once, but still acquire each physical cell at its slot.
        let native = if let RowInput::Native(native) = self {
            let shape = native.source.shape();
            if matches!(native.source, SourceRef::Selected(_)) {
                if shape != Shape::Scalar {
                    visit.enter_native(py)?;
                }
            } else {
                visit.enter_source(py, value.as_ptr() as usize, shape != Shape::Scalar)?;
            }
            Some((shape, native.source.source()))
        } else {
            None
        };

        Ok((None, native))
    }
}

struct Slot<'a, 'py> {
    value: &'a Bound<'py, PyAny>,
    index: usize,
    child: Option<usize>,
    itemize: bool,
    budget: &'a dyn Checkpoint,
}

impl<'py> Slot<'_, 'py> {
    // Text OUT uses the discard validator only. Its SQL NULL is written by
    // the text caller. Prepared parameters always use their own native sink.
    fn parameter(
        &self,
        visit: &mut Visit<'_>,
        native: Option<&mut NativeInput<'_, 'py>>,
        sink: &mut dyn ParameterSink,
        require_none: bool,
        finish: Option<&mut dyn FnMut() -> PyResult<()>>,
    ) -> PyResult<()> {
        let py = self.value.py();
        let index = self.index;
        let positional = if let Some((shape, source)) = native {
            let (row, column) = match *shape {
                Shape::Scalar => (0, 0),
                Shape::Vector { .. } if self.itemize => (index, 0),
                Shape::Record { .. } if self.itemize => (0, index),
                _ => return Err(sink::fragment_error(py)),
            };
            let positional = *shape != Shape::Scalar;
            if positional {
                visit.push_index(py, index)?;
            }
            let effective = visit.context;
            let mut read = |writer: &mut dyn CellWriter| {
                source.read_cell(
                    row,
                    column,
                    &mut Mysql::new(&mut *sink, &effective, writer),
                    self.budget,
                )
            };
            if require_none {
                visit.with_literal_none(py, index, read)?;
            } else {
                read(visit)?;
            }
            positional
        } else {
            if require_none {
                out::require_none(self.value, index)?;
            }
            // native_python diagnoses its own child. Only the subsequent
            // text write needs a new scope after successful validation.
            visit.native_python(self.value, sink, self.child)?;
            let positional = finish.is_some() && self.child.is_some();
            if positional {
                visit.push_index(py, index)?;
            }
            positional
        };
        // A slot is complete only after the caller's write succeeds. Leave
        // its index on the path for Slot::note on any earlier return.
        if let Some(finish) = finish {
            finish()?;
        }
        if positional {
            visit.pop_index();
        }
        Ok(())
    }

    fn note(
        &self,
        visit: &Visit<'_>,
        error: &PyErr,
        template: Option<&Template>,
        context: &Context,
    ) {
        let py = self.value.py();
        note_slot_context(py, error, template, self.index, context, self.budget);
        errors::note_format(
            py,
            error,
            format_args!(
                "while binding {}; current request was not sent",
                path_text(&visit.path)
            ),
        );
    }
}

fn row_item<'py>(
    row: &RolloverSequence<'py>,
    index: usize,
    py: Python<'py>,
    visit: &Visit<'_>,
    budget: &dyn Checkpoint,
) -> PyResult<Bound<'py, PyAny>> {
    row.row_item(index, Some(budget)).inspect_err(|error| {
        errors::note_format(
            py,
            error,
            format_args!(
                "while binding {}[{index}]; current request was not sent",
                path_text(&visit.path)
            ),
        );
    })
}

pub(crate) struct Row<'r, 'py> {
    value: Bound<'py, PyAny>,
    input: RowInput<'r, 'py>,
    outer: Option<usize>,
    path: SmallVec<[usize; 4]>,
    itemize: bool,
    zero_positions: bool,
    dictionary: &'r mut Option<Box<dictionary::Cache>>,
}
impl<'r, 'py> Row<'r, 'py> {
    #[inline(always)]
    fn from_value(
        value: Bound<'py, PyAny>,
        outer: usize,
        index: usize,
        itemize: bool,
        types: &ScalarTypes,
        budget: &dyn Checkpoint,
        dictionary: &'r mut Option<Box<dictionary::Cache>>,
    ) -> PyResult<Self> {
        let input =
            if let Some(sequence) = RolloverSequence::from(&value, types, &[], Some(budget))? {
                RowInput::Sequence(SequenceRef::Owned(sequence))
            } else {
                RowInput::non_sequence(&value, types, budget)?
            };
        Ok(Self {
            value,
            input,
            outer: Some(outer),
            path: smallvec![index],
            itemize,
            zero_positions: false,
            dictionary,
        })
    }

    fn public_row(&self) -> bool {
        self.zero_positions
            || (self.itemize
                && match &self.input {
                    RowInput::Sequence(_) => true,
                    RowInput::Native(native) => native.source.shape() != Shape::Scalar,
                    RowInput::Scalar => false,
                })
    }

    fn project<'out>(
        self,
        py: Python<'out>,
        types: &ScalarTypes,
        context: &Context,
        budget: &dyn Checkpoint,
        scratch: &mut ProjectionScratch,
    ) -> PyResult<Bound<'out, PyAny>> {
        // Select the output shape once. Each emitted position already
        // belongs to that shape, so the sink has no per-value decision.
        if self.public_row() {
            self.project_values::<true>(py, types, context, budget, scratch)
        } else {
            self.project_values::<false>(py, types, context, budget, scratch)
        }
    }

    fn project_values<'out, const ROW: bool>(
        self,
        py: Python<'out>,
        types: &ScalarTypes,
        context: &Context,
        budget: &dyn Checkpoint,
        scratch: &mut ProjectionScratch,
    ) -> PyResult<Bound<'out, PyAny>> {
        let ProjectionScratch { encoded, values } = scratch;
        let mut single = None;
        check(py, budget)?;
        let positions = Positions {
            width: self.width(),
            template: None,
        };
        self.walk::<false>(
            types,
            context,
            budget,
            encoded,
            positions,
            None,
            |_, output, _| {
                output.clear();
                Ok(false)
            },
            |_, output, _| {
                let value = display(py, output, context.codec)?.into_any().unbind();
                if ROW {
                    values
                        .try_reserve(1)
                        .map_err(|_| errors::memory_error(py))?;
                    values.push(value);
                } else {
                    single = Some(value);
                }
                Ok(())
            },
        )?;
        check(py, budget)?;
        if ROW {
            crate::py_util::tuple_from_values(
                py,
                values.drain(..).map(|value| Ok(value.into_bound(py))),
            )
            .map(Bound::into_any)
        } else {
            single.map(|value| value.into_bound(py)).ok_or_else(|| {
                errors::client(
                    py,
                    ClientErrorCode::InternalState,
                    "scalar projection did not produce a value",
                )
            })
        }
    }

    #[inline]
    pub(crate) fn width(&self) -> usize {
        if self.zero_positions {
            return 0;
        }
        if !self.itemize {
            return 1;
        }
        match &self.input {
            RowInput::Native(native) => match native.source.shape() {
                Shape::Vector { length } => length,
                Shape::Record { fields } => fields,
                Shape::Table { rows, .. } => rows,
                _ => 1,
            },
            RowInput::Sequence(value) => value.sequence().len(),
            RowInput::Scalar => 1,
        }
    }

    /// Adapt one logical row directly into native prepared parameters.
    /// Container roles are the same roles used by positional text binding.
    pub(crate) fn write_parameters<S: ParameterSink>(
        self,
        types: &ScalarTypes,
        context: &Context,
        budget: &dyn Checkpoint,
        sink: &mut S,
    ) -> PyResult<()> {
        check(self.value.py(), budget)?;
        let positions = Positions {
            width: self.width(),
            template: None,
        };
        self.write_parameters_checked(types, context, budget, sink, positions, |_| Ok(false))
    }

    pub(super) fn write_parameters_checked<S: ParameterSink>(
        mut self,
        types: &ScalarTypes,
        context: &Context,
        budget: &dyn Checkpoint,
        sink: &mut S,
        Positions { width, template }: Positions<'_>,
        mut out: impl FnMut(usize) -> PyResult<bool>,
    ) -> PyResult<()> {
        let py = self.value.py();
        let progress = crate::control::Control::local(budget);
        let mut visit = Visit::new(
            self.dictionary,
            types,
            context,
            &progress,
            self.path,
            template.is_some(),
            None,
        )
        .with_outer(self.outer);
        let (sequence, mut native) = self.input.open(&self.value, self.itemize, &mut visit)?;
        let row = sequence
            .as_ref()
            .filter(|_| self.itemize)
            .map(SequenceRef::sequence);
        for index in 0..width {
            visit.context = slot_context(template, index, context);
            let require_none = out(index)?;
            let owned;
            let value = if let Some(row) = row {
                owned = row_item(row, index, py, &visit, budget)?;
                &owned
            } else {
                &self.value
            };
            let slot = Slot {
                value,
                index,
                child: row.map(|_| index),
                itemize: self.itemize,
                budget,
            };
            if let Err(error) =
                slot.parameter(&mut visit, native.as_mut(), sink, require_none, None)
            {
                let error = sink.take_display_error().unwrap_or(error);
                slot.note(&visit, &error, template, context);
                return Err(error);
            }
        }
        check(py, budget)
    }
    fn parameter_count(&self, expected: usize) -> PyResult<u16> {
        let width = self.width();
        self.validate_width(width, expected)?;
        prepared_count(self.value.py(), width)
    }

    #[inline]
    fn validate_width(&self, width: usize, expected: usize) -> PyResult<()> {
        if width != expected {
            return Err(errors::client_format(
                self.value.py(),
                ClientErrorCode::ParameterCount,
                format_args!(
                    "SQL expects {expected} positions but {} provides {width}; current request was not sent",
                    path_text(&self.path)
                ),
            ));
        }
        Ok(())
    }

    pub(super) fn native_parameters(
        self,
        template: &Template,
        expected: u16,
        types: &ScalarTypes,
        context: &Context,
        budget: &dyn Checkpoint,
    ) -> PyResult<Vec<u8>> {
        let py = self.value.py();
        let count = self.parameter_count(usize::from(expected))?;
        let positions = Positions {
            width: usize::from(count),
            template: Some(template),
        };
        let mut sink = sqlaero_core::protocol::prepared::Parameters::new(0, count, context.limit)
            .map_err(|error| sink::failure(py, error))?;
        check(py, budget)?;
        self.write_parameters_checked(types, context, budget, &mut sink, positions, |_| Ok(false))?;
        sink.finish().map_err(|error| sink::failure(py, error))
    }

    pub(super) fn display_parameters(
        self,
        template: &Template,
        types: &ScalarTypes,
        context: &Context,
        budget: &dyn Checkpoint,
    ) -> PyResult<Vec<u8>> {
        let py = self.value.py();
        let count = self.parameter_count(template.slots())?;
        let positions = Positions {
            width: usize::from(count),
            template: Some(template),
        };
        let mut sink =
            prepared_display::DisplaySink::new(template, count, context.limit, py, budget)
                .map_err(|error| sink::failure(py, error))?;
        check(py, budget)?;
        self.write_parameters_checked(
            types,
            &Context {
                limit: usize::MAX,
                ..*context
            },
            budget,
            &mut sink,
            positions,
            |_| Ok(false),
        )?;
        let (output, splices) = sink.finish()?;
        custom_escape::verify_splices(py, output, splices, context, budget)
    }

    pub(crate) fn bind(
        self,
        template: &Template,
        types: &ScalarTypes,
        context: &Context,
        budget: &dyn Checkpoint,
    ) -> PyResult<Vec<u8>> {
        self.bind_with_conversions(template, types, context, budget, None)
    }

    #[inline]
    pub(super) fn bind_with_conversions(
        self,
        template: &Template,
        types: &ScalarTypes,
        context: &Context,
        budget: &dyn Checkpoint,
        conversions: Option<&mut Conversions>,
    ) -> PyResult<Vec<u8>> {
        let py = self.value.py();
        let end = template.len();
        let mut output = Vec::new();
        const VALUE_GROWTH_ALLOWANCE: usize = 32;
        const MAX_INITIAL_TEXT_CAPACITY: usize = 4 * 1024;
        let initial_capacity = end.saturating_add(1 + VALUE_GROWTH_ALLOWANCE);
        if initial_capacity <= MAX_INITIAL_TEXT_CAPACITY {
            // Account for the command byte and modest expansion when values
            // replace slots. Let normal writes report any real failure.
            let _ = output.try_reserve(initial_capacity.min(context.limit));
        }
        writer::byte(&mut output, 3, context.limit).map_err(|error| errors::wire(py, error))?;
        self.fill::<false, true>(
            template,
            types,
            context,
            budget,
            0..end,
            TextOutput {
                bytes: &mut output,
                conversions,
            },
        )?;
        Ok(output)
    }

    /// Bind one repeated fragment and publish its writer-proven row role.
    #[inline]
    pub(super) fn bind_repeated(
        self,
        template: &Template,
        types: &ScalarTypes,
        context: &Context,
        budget: &dyn Checkpoint,
        layout: &Layout,
        output: TextOutput<'_>,
    ) -> PyResult<FragmentRole> {
        if layout.whole_row {
            self.fill::<true, false>(template, types, context, budget, layout.row.clone(), output)
        } else {
            self.fill::<false, false>(template, types, context, budget, layout.row.clone(), output)
                .map(|role| {
                    if role == FragmentRole::Standalone {
                        role
                    } else {
                        FragmentRole::Row
                    }
                })
        }
    }

    #[inline(never)]
    fn fill<const TRACK_ROLE: bool, const FULL_TEMPLATE: bool>(
        self,
        template: &Template,
        types: &ScalarTypes,
        context: &Context,
        budget: &dyn Checkpoint,
        range: Range<usize>,
        output: TextOutput<'_>,
    ) -> PyResult<FragmentRole> {
        let TextOutput {
            bytes: output,
            conversions,
        } = output;
        let py = self.value.py();
        check(py, budget)?;
        let row_start = output.len();
        // Select once per row. The short cursor also scans pieces outside
        // a repeated range, so its bound must cover the complete source.
        let target = TextOutput {
            bytes: output,
            conversions,
        };
        let walked = if template.len() <= crate::control::WORK_BYTES {
            let mut piece = 0;
            self.fill_slots::<TRACK_ROLE>(template, types, context, budget, target, |bytes| {
                if FULL_TEMPLATE {
                    template.append_until_slot(&mut piece, bytes, context.limit)
                } else {
                    template.append_range_until_slot(&range, &mut piece, bytes, context.limit)
                }
                .map_err(|error| errors::wire(py, error))
            })?
        } else {
            self.fill_long::<TRACK_ROLE, FULL_TEMPLATE>(
                template,
                types,
                context,
                budget,
                range.clone(),
                target,
            )?
        };
        if let Some(splices) = walked.splices {
            if FULL_TEMPLATE {
                *output = custom_escape::verify_splices(
                    py,
                    std::mem::take(output),
                    Some(splices),
                    context,
                    budget,
                )?;
            } else {
                // Splice positions include the fixed bytes staged before the row.
                let mut splices = splices;
                for boundary in &mut splices {
                    boundary.offset -= row_start;
                }
                verify_repeated_splices(
                    py,
                    template,
                    range,
                    &output[row_start..],
                    splices,
                    context,
                    budget,
                )?;
            }
        }
        check(py, budget)?;
        Ok(walked.role)
    }

    // Keep the resumable cursor and its checkpoint loop out of the
    // short-template path. Both paths retain the same slot traversal.
    #[cold]
    #[inline(never)]
    fn fill_long<const TRACK_ROLE: bool, const FULL_TEMPLATE: bool>(
        self,
        template: &Template,
        types: &ScalarTypes,
        context: &Context,
        budget: &dyn Checkpoint,
        range: Range<usize>,
        output: TextOutput<'_>,
    ) -> PyResult<Walked> {
        let py = self.value.py();
        let mut cursor = if FULL_TEMPLATE {
            template.text_cursor()
        } else {
            template.range_cursor(range)
        };
        self.fill_slots::<TRACK_ROLE>(template, types, context, budget, output, |bytes| {
            append_text_step(py, budget, &mut cursor, bytes, context.limit)
        })
    }

    #[inline]
    fn fill_slots<const TRACK_ROLE: bool>(
        self,
        template: &Template,
        types: &ScalarTypes,
        context: &Context,
        budget: &dyn Checkpoint,
        TextOutput {
            bytes: output,
            conversions,
        }: TextOutput<'_>,
        mut append: impl FnMut(&mut Vec<u8>) -> PyResult<Option<usize>>,
    ) -> PyResult<Walked> {
        let py = self.value.py();
        let width = self.width();
        self.validate_width(width, template.slots())?;
        let walked = self.walk::<TRACK_ROLE>(
            types,
            context,
            budget,
            output,
            Positions {
                width,
                template: Some(template),
            },
            conversions,
            |_, output, _| {
                if append(output)?.is_none() {
                    return Err(errors::client(
                        py,
                        ClientErrorCode::ParameterCount,
                        "binding position is unavailable",
                    ));
                }
                Ok(false)
            },
            |_, _, _| Ok(()),
        )?;
        if append(output)?.is_some() {
            return Err(errors::client(
                py,
                ClientErrorCode::ParameterCount,
                "unconsumed binding position",
            ));
        }
        Ok(walked)
    }

    /// Traverse each existing positional role exactly once. Binder framing and
    /// final public projection are static consumers around the same writes.
    /// Callers check the original budget and signals immediately before and
    /// after successful traversal; Visit retains the dynamic work checkpoints.
    #[expect(
        clippy::too_many_arguments,
        reason = "One traversal shares projection, text and CALL framing; the optional template supplies per-slot facts without another visitor or allocation."
    )]
    pub(super) fn walk<const TRACK_ROLE: bool>(
        self,
        types: &ScalarTypes,
        context: &Context,
        budget: &dyn Checkpoint,
        output: &mut Vec<u8>,
        positions: Positions<'_>,
        conversions: Option<&mut Conversions>,
        before: impl FnMut(usize, &mut Vec<u8>, &mut usize) -> PyResult<bool>,
        after: impl FnMut(usize, &mut Vec<u8>, FragmentRole) -> PyResult<()>,
    ) -> PyResult<Walked> {
        // Completed template facts are immutable during this traversal. Keep
        // the common base context without refining it again for every value.
        if context.utc_confirmed && positions.template.is_some_and(Template::has_utc_overrides) {
            self.walk_context::<TRACK_ROLE, true>(
                types,
                context,
                budget,
                output,
                positions,
                conversions,
                before,
                after,
            )
        } else {
            self.walk_context::<TRACK_ROLE, false>(
                types,
                context,
                budget,
                output,
                positions,
                conversions,
                before,
                after,
            )
        }
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "One traversal retains framing and diagnostics while its immutable UTC policy is selected once."
    )]
    fn walk_context<const TRACK_ROLE: bool, const REFINE_UTC: bool>(
        mut self,
        types: &ScalarTypes,
        context: &Context,
        budget: &dyn Checkpoint,
        output: &mut Vec<u8>,
        positions: Positions<'_>,
        conversions: Option<&mut Conversions>,
        mut before: impl FnMut(usize, &mut Vec<u8>, &mut usize) -> PyResult<bool>,
        mut after: impl FnMut(usize, &mut Vec<u8>, FragmentRole) -> PyResult<()>,
    ) -> PyResult<Walked> {
        let py = self.value.py();
        let Positions { width, template } = positions;
        let progress = crate::control::Control::local(budget);
        let mut visit = Visit::new(
            self.dictionary,
            types,
            context,
            &progress,
            self.path,
            template.is_some(),
            conversions,
        )
        .with_outer(self.outer);
        let (sequence, mut native) = self.input.open(&self.value, self.itemize, &mut visit)?;
        let row = sequence
            .as_ref()
            .filter(|_| self.itemize)
            .map(SequenceRef::sequence);
        // A tuple owner is retained through this walk. Mutable sequences
        // must still acquire each item when its position is reached.
        let tuple_items = match row {
            Some(RolloverSequence::Tuple(tuple)) => Some(sequence::tuple_items(tuple)),
            _ => None,
        };
        let mut role = FragmentRole::Scalar;
        for index in 0..width {
            visit.slot = index;
            let effective = if REFINE_UTC {
                slot_context(template, index, context)
            } else {
                *context
            };
            if REFINE_UTC {
                visit.context = effective;
            }
            let owned_source;
            let source = match row {
                Some(_) if let Some(item) = tuple_items.and_then(|items| items.get(index)) => item,
                Some(row) => {
                    owned_source = row_item(row, index, py, &visit, budget)?;
                    &owned_source
                }
                None => &self.value,
            };
            let out = before(index, output, &mut visit.context.limit)?;
            if let Some(splices) = &mut visit.splices {
                custom_escape::boundary(py, splices, output.len(), false)?;
            }
            let slot = Slot {
                value: source,
                index,
                child: row.map(|_| index),
                itemize: self.itemize,
                budget,
            };
            let result = if out {
                slot.parameter(
                    &mut visit,
                    native.as_mut(),
                    &mut out::DiscardValue,
                    true,
                    Some(&mut || {
                        writer::append(output, b"NULL", context.limit)
                            .map_err(|e| errors::wire(py, e))
                    }),
                )
                .map(|()| FragmentRole::Scalar)
            } else if let Some((shape, source)) = native.as_mut() {
                if *shape == Shape::Scalar {
                    visit.native_cell::<TRACK_ROLE>(*source, 0, 0, output)
                } else if self.itemize {
                    visit.push_index(py, index)?;
                    let result = match shape {
                        Shape::Vector { .. } => {
                            visit.native_cell::<TRACK_ROLE>(*source, index, 0, output)
                        }
                        Shape::Record { .. } => {
                            visit.native_cell::<TRACK_ROLE>(*source, 0, index, output)
                        }
                        Shape::Table { .. } => match source.child(index, budget)? {
                            source::Child::Native(mut child) => visit.source(&mut child, output),
                            source::Child::Python(value) => visit.value_role(&value, output, None),
                        },
                        Shape::Tensor { .. } => Err(tensor_error(py)),
                        Shape::Scalar => unreachable!("scalar handled before itemization"),
                    };
                    if result.is_ok() {
                        visit.pop_index();
                    }
                    result
                } else {
                    visit
                        .native_value(*source, output)
                        .map(|()| FragmentRole::Row)
                }
            } else if let Some(sequence) = sequence.as_ref().filter(|_| !self.itemize) {
                visit
                    .row_sequence(sequence.sequence(), output, None)
                    .map(|()| FragmentRole::Row)
            } else {
                if TRACK_ROLE {
                    visit.value_role(source, output, row.map(|_| index))
                } else {
                    visit
                        .value(source, output, row.map(|_| index))
                        .map(|()| FragmentRole::Scalar)
                }
            };
            role = match result {
                Ok(role) => {
                    after(index, output, role)?;
                    role
                }
                Err(error) => {
                    slot.note(&visit, &error, template, context);
                    return Err(error);
                }
            };
        }
        Ok(Walked {
            role: if visit.standalone {
                FragmentRole::Standalone
            } else {
                role
            },
            splices: visit.splices,
        })
    }
}

pub(super) struct Walked {
    role: FragmentRole,
    splices: Option<Vec<SpliceBoundary>>,
}

/// Append at most one bounded window before checking the original operation.
#[inline]
pub(super) fn append_text_step(
    py: Python<'_>,
    budget: &dyn Checkpoint,
    cursor: &mut TextCursor<'_>,
    output: &mut Vec<u8>,
    limit: usize,
) -> PyResult<Option<usize>> {
    loop {
        match cursor
            .advance(output, limit)
            .map_err(|error| errors::wire(py, error))?
        {
            TextStep::Pending => check(py, budget)?,
            TextStep::Slot(offset) => return Ok(Some(offset)),
            TextStep::Done => return Ok(None),
        }
    }
}

fn verify_repeated_splices(
    py: Python<'_>,
    template: &Template,
    range: Range<usize>,
    row: &[u8],
    mut splices: Vec<SpliceBoundary>,
    context: &Context,
    budget: &dyn Checkpoint,
) -> PyResult<()> {
    // The batch framing already proved there are no binding positions
    // outside the repeated row. Verify its seams with the actual fixed bytes.
    let mut request = Vec::new();
    writer::append(&mut request, &[3], usize::MAX).map_err(|e| errors::wire(py, e))?;
    let prefix = 0..range.start;
    let suffix = range.end..template.len();
    let fixed = |range, request: &mut Vec<u8>| {
        let next = append_text_step(
            py,
            budget,
            &mut template.range_cursor(range),
            request,
            context.limit,
        )?;
        if next.is_some() {
            return Err(errors::client(
                py,
                ClientErrorCode::InternalState,
                "batch framing contains a binding position",
            ));
        }
        Ok(())
    };
    fixed(prefix, &mut request)?;
    for boundary in &mut splices {
        boundary.offset += request.len();
    }
    for chunk in row.chunks(256 * 1024) {
        check(py, budget)?;
        writer::append(&mut request, chunk, context.limit)
            .map_err(|error| errors::wire(py, error))?;
    }
    fixed(suffix, &mut request)?;
    custom_escape::verify_splices(py, request, Some(splices), context, budget)?;
    Ok(())
}

fn slot_context(template: Option<&Template>, slot: usize, base: &Context) -> Context {
    Context {
        utc_confirmed: base.utc_confirmed
            && template.is_none_or(|template| template.utc_override(slot).is_none()),
        ..*base
    }
}

#[cold]
fn note_slot_context(
    py: Python<'_>,
    error: &PyErr,
    template: Option<&Template>,
    slot: usize,
    context: &Context,
    budget: &dyn Checkpoint,
) {
    let Some(mut cursor) =
        template.and_then(|template| template.utc_override_cursor(slot, context.codec))
    else {
        return;
    };
    let (position, secondary) = loop {
        match cursor.advance() {
            Ok(Some(position)) => break (Some(position), None),
            Ok(None) => {
                if let Err(secondary) = check(py, budget) {
                    break (None, Some(secondary));
                }
            }
            Err(_) => break (None, None),
        }
    };
    match position {
        Some(position) => errors::note_format(
            py,
            error,
            format_args!(
                "SQL parameter {slot} belongs to a statement with a SET_VAR hint at SQL character {position}; its effective time_zone cannot be certified as UTC. Aware inputs require reliably confirmed UTC. Session facts were not changed and the current request was not sent."
            ),
        ),
        _ => errors::note_format(
            py,
            error,
            format_args!(
                "SQL parameter {slot} belongs to a statement with a SET_VAR hint; its effective time_zone cannot be certified as UTC. The hint's Unicode position could not be reconstructed. The original failure is preserved; the current request was not sent."
            ),
        ),
    }
    if let Some(secondary) = secondary {
        errors::additional(py, error, secondary, "binding.hint_position");
    }
}

use super::super::rollover::SuspendedSequence;

pub(super) struct SuspendedRows {
    root: Py<PyAny>,
    outer: Option<SuspendedSequence>,
    single: Option<SuspendedSequence>,
    dictionary: Option<Box<dictionary::Cache>>,
    storage: Option<source::Suspended>,
    native_shape: Option<Shape>,
    itemize: bool,
    many: bool,
    position: usize,
    count: usize,
    empty: bool,
}

impl Rows<'_> {
    pub(super) fn suspend(self) -> PyResult<SuspendedRows> {
        Ok(SuspendedRows {
            root: self.root.unbind(),
            outer: self.outer.map(RolloverSequence::suspend),
            single: self.single.map(RolloverSequence::suspend),
            dictionary: self.dictionary,
            native_shape: self.native.as_ref().map(|source| source.shape()),
            storage: self
                .native
                .map(|source| source.suspend_source())
                .transpose()?
                .flatten(),
            itemize: self.itemize,
            many: self.many,
            position: self.position,
            count: self.count,
            empty: self.empty,
        })
    }
}

impl SuspendedRows {
    pub(super) fn traverse(
        &self,
        visit: &pyo3::class::PyVisit<'_>,
    ) -> Result<(), pyo3::class::PyTraverseError> {
        visit.call(&self.root)?;
        for sequence in self.outer.iter().chain(&self.single) {
            sequence.traverse(visit)?;
        }
        if let Some(storage) = &self.storage {
            storage.traverse(visit)?;
        }
        Ok(())
    }

    pub(super) fn resume<'py>(
        self,
        py: Python<'py>,
        types: &ScalarTypes,
        budget: &dyn Checkpoint,
    ) -> PyResult<Rows<'py>> {
        let root = self.root.into_bound(py);
        let native = if let Some(storage) = self.storage {
            Some(storage.resume(py, types, budget)?)
        } else if self.native_shape.is_some() {
            let source = mysql_source(&root, types, budget)?;
            if source.as_ref().map(|source| source.shape()) != self.native_shape {
                return Err(pyo3::exceptions::PyTypeError::new_err(
                    "batch source shape changed while suspended",
                ));
            }
            source
        } else {
            None
        };
        Ok(Rows {
            root,
            outer: self.outer.map(|v| v.resume(py)).transpose()?,
            single: self.single.map(|v| v.resume(py)).transpose()?,
            native,
            dictionary: self.dictionary,
            itemize: self.itemize,
            many: self.many,
            position: self.position,
            count: self.count,
            empty: self.empty,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pyo3::exceptions::{PyKeyboardInterrupt, PyValueError};
    use sqlaero_core::bind::template::Compiler;
    use sqlaero_core::charset::{codec::Codec, resolve};
    use sqlaero_core::transport::deadline::TimeoutKind;

    #[test]
    fn text_out_append_preserves_batch_ancestry_and_scalar_shape() {
        Python::initialize();
        Python::attach(|py| {
            let types = ScalarTypes::new(py).unwrap();
            let budget = crate::control::Control::unlimited();
            // Exercise the row writer directly so the CALL header cannot
            // exhaust the tiny limit before a scalar NULL reaches its slot.
            for (expression, many, limit, expected) in [
                (c"None", false, 3, "args"),
                (
                    c"__import__('numpy').array(None, dtype=object)",
                    false,
                    3,
                    "args",
                ),
                (c"[[], [None, None]]", true, 4, "args[1][1]"),
                (c"((), (None, None))", true, 4, "args[1][1]"),
            ] {
                let args = py.eval(expression, None, None).unwrap();
                let context = Context {
                    codec: Codec::new(resolve(None, None).unwrap().charset),
                    no_backslash_escapes: false,
                    vector_supported: false,
                    ansi_quotes: false,
                    utc_confirmed: true,
                    limit,
                };
                let mut rows = Rows::new(&args, many, true, &types, &budget).unwrap();
                let row = rows.at(usize::from(many), &types, &budget).unwrap();
                let positions = Positions {
                    width: row.width(),
                    template: None,
                };
                let mut output = Vec::new();
                let error = row
                    .walk::<false>(
                        &types,
                        &context,
                        &budget,
                        &mut output,
                        positions,
                        None,
                        |_, _, _| Ok(true),
                        |_, _, _| Ok(()),
                    )
                    .err()
                    .unwrap();
                let value = error.value(py);
                assert_eq!(
                    value.getattr("code").unwrap().extract::<u32>().unwrap(),
                    65538
                );
                let notes: Vec<String> = value.getattr("__notes__").unwrap().extract().unwrap();
                assert_eq!(
                    notes,
                    [format!(
                        "while binding {expected}; current request was not sent"
                    )]
                );
                if many {
                    assert_eq!(output, b"NULL");
                } else {
                    assert!(output.is_empty());
                }
            }
        });
    }

    #[test]
    fn interrupted_hint_note_preserves_the_primary_error() {
        struct Interrupt(PyErr);
        impl Checkpoint for Interrupt {
            fn checkpoint(&self, py: Python<'_>) -> PyResult<()> {
                Err(self.0.clone_ref(py))
            }
        }

        Python::initialize();
        Python::attach(|py| {
            let context = Context {
                codec: Codec::new(resolve(None, None).unwrap().charset),
                no_backslash_escapes: false,
                vector_supported: false,
                ansi_quotes: false,
                utc_confirmed: true,
                limit: usize::MAX,
            };
            let sql = format!(
                "SELECT '{}', %s /*+ SET_VAR(time_zone=SYSTEM) */",
                "界".repeat(crate::control::WORK_BYTES)
            );
            let mut compiler = Compiler::new(sql.into_bytes(), context.codec, false, false);
            let template = loop {
                if let Some(template) = compiler.advance().unwrap() {
                    break template;
                }
            };
            let primary = PyValueError::new_err("original binding failure");
            let original = primary.value(py).clone();
            let interrupt = Interrupt(PyKeyboardInterrupt::new_err("hint position interrupted"));
            note_slot_context(py, &primary, Some(&template), 0, &context, &interrupt);
            assert!(primary.value(py).is(&original));
            assert!(primary.is_instance_of::<PyValueError>(py));
            assert_eq!(
                primary.value(py).str().unwrap().to_str().unwrap(),
                "original binding failure"
            );
            let notes: Vec<String> = primary
                .value(py)
                .getattr("__notes__")
                .unwrap()
                .extract()
                .unwrap();
            assert!(notes[0].contains("The hint's Unicode position could not be reconstructed."));
            assert!(notes[1].starts_with("Additional failure at binding.hint_position:"));
            assert!(notes[1].contains("hint position interrupted"));
            assert!(!PyErr::occurred(py));

            for secondary in [interrupt.0, errors::timeout(py, TimeoutKind::Operation)] {
                let expected_type = secondary.value(py).get_type();
                let primary = errors::client(
                    py,
                    ClientErrorCode::SessionState,
                    "original binding failure",
                );
                let original = primary.value(py).clone();
                note_slot_context(
                    py,
                    &primary,
                    Some(&template),
                    0,
                    &context,
                    &Interrupt(secondary),
                );
                let result = primary.value(py);
                assert!(result.is(&original));
                let notes: Vec<String> = result.getattr("__notes__").unwrap().extract().unwrap();
                assert!(
                    notes[0].contains("The hint's Unicode position could not be reconstructed.")
                );
                assert!(notes[1].starts_with("Additional failure at binding.hint_position:"));
                let details = result.getattr("error_info").unwrap();
                let additional = details.getattr("additional_errors").unwrap();
                let additional = additional.cast::<pyo3::types::PyTuple>().unwrap();
                assert_eq!(additional.len(), 1);
                let detail = additional.get_item(0).unwrap();
                let stage: String = detail.getattr("stage").unwrap().extract().unwrap();
                assert_eq!(stage, "binding.hint_position");
                assert!(detail.getattr("exception_type").unwrap().is(&expected_type));
                assert!(!PyErr::occurred(py));
            }
        });
    }
}
