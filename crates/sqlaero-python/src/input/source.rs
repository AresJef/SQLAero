//! Prepared input shapes and the shared, boundary-only native column contract.

use super::cell::ProviderSink;
use crate::control::Checkpoint;
use pyo3::prelude::*;
pub(crate) use sqlaero_transcode::structure::Shape;

pub(crate) enum PrepareError {
    Py(PyErr),
    ContainerNesting(&'static str),
}

impl From<PyErr> for PrepareError {
    fn from(error: PyErr) -> Self {
        Self::Py(error)
    }
}

pub(crate) type PrepareMap = fn(Python<'_>, PrepareError) -> PyErr;

pub(crate) enum Suspended {
    Arrow(Box<super::arrow::Suspended>),
    Numpy(Box<super::numpy::Suspended>),
    Pandas(Box<super::pandas::Suspended>),
    Polars(Box<super::polars::Suspended>),
}
impl Suspended {
    pub(crate) fn resume<'py>(
        self,
        py: Python<'py>,
        types: &super::ScalarTypes,
        budget: &dyn Checkpoint,
    ) -> PyResult<Box<dyn PreparedSource<'py> + 'py>> {
        match self {
            Self::Arrow(source) => Ok(crate::py_util::boxed(py, source.resume(py))?),
            Self::Numpy(source) => Ok(crate::py_util::boxed(py, source.resume(py, budget)?)?),
            Self::Polars(source) => Ok(crate::py_util::boxed(py, source.resume(py)?)?),
            Self::Pandas(source) => source.resume(py, types, budget),
        }
    }
    pub(crate) fn traverse(
        &self,
        visit: &pyo3::class::PyVisit<'_>,
    ) -> Result<(), pyo3::class::PyTraverseError> {
        match self {
            Self::Arrow(source) => source.traverse(visit),
            Self::Numpy(source) => source.traverse(visit),
            Self::Polars(source) => source.traverse(visit),
            Self::Pandas(source) => source.traverse(visit),
        }
    }
}

fn excludes_providers(value: &Bound<'_, PyAny>, types: &super::ScalarTypes) -> bool {
    use pyo3::types::{PyBytes, PyDate, PyDelta, PyFloat, PyInt, PyString, PyTime};
    // Scalar shape discovery cannot import or prepare a foreign provider. This
    // also keeps repeated ordinary many=True leaves off the optional paths.
    value.is_none()
        || value.is_instance_of::<PyInt>()
        || value.is_instance_of::<PyFloat>()
        || value.is_instance_of::<PyString>()
        || value.is_instance_of::<PyBytes>()
        || value.is_instance_of::<PyDate>()
        || value.is_instance_of::<PyTime>()
        || value.is_instance_of::<PyDelta>()
        || value.get_type().is(types.decimal_type(value.py()))
        || value.get_type().is(types.struct_time.bind(value.py()))
}

/// Decide whether a transparent member belongs to the ordinary source
/// dispatcher. Never acquire storage, call an exporter, or clone a frame here.
/// The dispatcher retains responsibility for masks and schema validation.
pub(super) fn recognizes(
    value: &Bound<'_, PyAny>,
    types: &super::ScalarTypes,
    numpy: Option<&super::numpy::NumpyTypes>,
    budget: &dyn Checkpoint,
) -> PyResult<bool> {
    if excludes_providers(value, types) {
        return Ok(false);
    }
    let py = value.py();
    if let Some(numpy) = numpy {
        if numpy.recognizes_source(value, budget)? {
            return Ok(true);
        }
        if let Some(pandas) = types.pandas_types(py, numpy, Some(budget))?
            && pandas.recognizes_source(value)
        {
            return Ok(true);
        }
    }
    if let Some(polars) = types.polars_types(py, budget)?
        && polars.source_base(value).is_some()
    {
        return Ok(true);
    }
    if let Some(arrow) = types.arrow_types(py, budget)? {
        return arrow.recognizes_source(value);
    }
    Ok(false)
}

/// Prepare a recognized typed provider at the Python boundary. The caller
/// checks ordinary scalar and sequence paths first; no provider is imported
/// merely because an unsupported object was supplied.
pub(crate) fn prepare<'py>(
    map: PrepareMap,
    value: &Bound<'py, PyAny>,
    types: &super::ScalarTypes,
    budget: &dyn crate::control::Checkpoint,
) -> Result<Option<Box<dyn PreparedSource<'py> + 'py>>, PrepareError> {
    if excludes_providers(value, types) {
        return Ok(None);
    }
    if let Some(numpy) = types.numpy_types(value.py(), Some(budget))? {
        if let Some(source) = numpy.prepare_masked(value, budget)? {
            return Ok(Some(crate::py_util::boxed(value.py(), source)?));
        }
        if let Some(source) = numpy.prepare_record(value, budget)? {
            return Ok(Some(crate::py_util::boxed(value.py(), source)?));
        }
        if let Some(source) = numpy.prepare_array(value, budget)? {
            return Ok(Some(crate::py_util::boxed(value.py(), source)?));
        }
        if let Some(pandas) = types.pandas_types(value.py(), &numpy, Some(budget))?
            && let Some(source) = pandas.prepare(map, value, &numpy, budget)?
        {
            return Ok(Some(source));
        }
    }
    if let Some(polars) = types.polars_types(value.py(), budget)?
        && let Some(source) = polars.prepare(map, value, budget)?
    {
        return Ok(Some(crate::py_util::boxed(value.py(), source)?));
    }
    if let Some(source) = super::arrow::prepare(map, types, value, budget)? {
        return Ok(Some(crate::py_util::boxed(value.py(), source)?));
    }
    Ok(None)
}

/// One actual child, not a normalized Python scalar or an encoded answer.
/// Native selection borrows the existing prepared owner without allocating a
/// provider per row. Object storage instead returns its actual owning reference.
pub(crate) enum Child<'a, 'py> {
    Python(Bound<'py, PyAny>),
    Native(Selected<'a, 'py>),
}

pub(crate) struct Selected<'a, 'py> {
    parent: &'a mut dyn PreparedSource<'py>,
    index: usize,
    shape: Shape,
    direct_table_row: bool,
}

impl<'a, 'py> Selected<'a, 'py> {
    /// Borrow an already qualified actual child shape. The source remains the
    /// owner and revalidates its physical cell at consumption, never a writer.
    pub(crate) fn new(parent: &'a mut dyn PreparedSource<'py>, index: usize, shape: Shape) -> Self {
        Self {
            parent,
            index,
            shape,
            direct_table_row: false,
        }
    }

    /// Borrow a table row whose positional cells are the parent's row cells.
    pub(crate) fn table_row(
        parent: &'a mut dyn PreparedSource<'py>,
        index: usize,
        columns: usize,
    ) -> Self {
        Self {
            direct_table_row: true,
            ..Self::new(parent, index, Shape::Vector { length: columns })
        }
    }
}

impl<'py> PreparedSource<'py> for Selected<'_, 'py> {
    fn as_source(&mut self) -> &mut dyn PreparedSource<'py> {
        self
    }

    fn owner(&self) -> &Bound<'py, PyAny> {
        self.parent.owner()
    }
    fn shape(&self) -> Shape {
        self.shape
    }
    fn check_schema(&self, _target: &mut dyn ProviderSink) -> PyResult<()> {
        // The retained root already admitted its complete schema.
        Ok(())
    }
    fn read_cell(
        &mut self,
        row: usize,
        column: usize,
        target: &mut dyn ProviderSink,
        budget: &dyn crate::control::Checkpoint,
    ) -> PyResult<()> {
        if self.direct_table_row && column == 0 {
            return self.parent.read_cell(self.index, row, target, budget);
        }
        self.parent
            .consume_child(self.index, row, column, target, budget)
    }
}

/// Own preparation and traversal of one provider, not a materialized value tree.
/// A stream supports forward rows and re-encoding its most recent row only.
/// No raw view or borrowed slot may survive a callback through `visitor`.
pub(crate) trait PreparedSource<'py> {
    fn suspend_source(self: Box<Self>) -> PyResult<Option<Suspended>> {
        Ok(None)
    }

    /// Reborrow the concrete provider for child selection.
    fn as_source(&mut self) -> &mut dyn PreparedSource<'py>;

    /// Retain the canonical original source for identity and lifetime purposes.
    fn owner(&self) -> &Bound<'py, PyAny>;

    /// Return the prepared logical shape without per-value Python metadata work.
    fn shape(&self) -> Shape;

    /// Acquire complete name facts only when the caller needs them. Anonymous
    /// matrices return false; a named table can prepare its stable schema once.
    fn prepare_field_names(&mut self, _budget: &dyn crate::control::Checkpoint) -> PyResult<bool> {
        Ok(false)
    }

    /// A source owns child facts; the caller owns root/row policy such as many.
    fn child<'a>(
        &'a mut self,
        index: usize,
        budget: &dyn crate::control::Checkpoint,
    ) -> PyResult<Child<'a, 'py>> {
        if let Some(value) = self.python_child(index, budget)? {
            return Ok(Child::Python(value));
        }
        let shape = self.child_shape(index)?;
        Ok(Child::Native(Selected::new(self.as_source(), index, shape)))
    }

    fn python_child(
        &mut self,
        _index: usize,
        _budget: &dyn crate::control::Checkpoint,
    ) -> PyResult<Option<Bound<'py, PyAny>>> {
        Ok(None)
    }

    fn child_shape(&self, index: usize) -> PyResult<Shape> {
        match self.shape() {
            Shape::Vector { length } if index < length => Ok(Shape::Scalar),
            Shape::Table { rows, columns } if index < rows => Ok(Shape::Vector { length: columns }),
            _ => Err(crate::errors::builtin_message::<
                pyo3::exceptions::PyIndexError,
            >(
                self.owner().py(),
                "source child is outside its prepared shape",
            )),
        }
    }

    fn consume_child(
        &mut self,
        index: usize,
        row: usize,
        _column: usize,
        target: &mut dyn ProviderSink,
        budget: &dyn crate::control::Checkpoint,
    ) -> PyResult<()> {
        match self.shape() {
            Shape::Vector { .. } => self.read_cell(index, 0, target, budget),
            Shape::Table { .. } => self.read_cell(index, row, target, budget),
            _ => Err(crate::errors::builtin_message::<
                pyo3::exceptions::PyTypeError,
            >(
                self.owner().py(),
                "source child consumption requires explicit field facts",
            )),
        }
    }

    /// Complete actual field name, acquired only by targets that need names.
    /// Positional targets consume the same values without JSON key work.
    fn field_name(&self, _column: usize) -> PyResult<Option<Bound<'py, PyAny>>> {
        Ok(None)
    }

    /// Return one actual axis length without rereading Python metadata.
    /// Higher-rank sources implement this over their prepared native facts.
    fn axis_length(&self, axis: usize) -> Option<usize> {
        match (self.shape(), axis) {
            (Shape::Vector { length }, 0) => Some(length),
            (Shape::Table { rows, .. }, 0) => Some(rows),
            (Shape::Table { columns, .. }, 1) => Some(columns),
            _ => None,
        }
    }

    /// Present source schema facts without acquiring payload cells.
    fn check_schema(&self, sink: &mut dyn ProviderSink) -> PyResult<()>;

    /// Drain a complete vector in bounded native windows. A false return
    /// leaves both the output and the logical read position untouched.
    fn drain_chunks(
        &mut self,
        _sink: &mut dyn ProviderSink,
        _budget: &dyn Checkpoint,
    ) -> PyResult<bool> {
        Ok(false)
    }

    /// Consume the actual value at one logical coordinate.
    fn read_cell(
        &mut self,
        row: usize,
        column: usize,
        sink: &mut dyn ProviderSink,
        budget: &dyn Checkpoint,
    ) -> PyResult<()>;
}
