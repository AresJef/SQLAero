//! Public Polars C exports, with Object values separated before any export.

use crate::control::{self, Checkpoint};
use crate::input::cell::ProviderSink;
use crate::input::source::PrepareError;
use std::ffi::CStr;
use std::sync::OnceLock;

use pyo3::exceptions::PyTypeError;
use pyo3::prelude::*;
use pyo3::types::{PyList, PyModule, PyString, PyType};

use super::source::{Child, PreparedSource, Selected, Shape};
use super::{ProviderBindings, arrow, module_dict};
use crate::errors;

enum Column<'py> {
    Native(arrow::Prepared<'py>),
    Object(ObjectColumn<'py>),
}

enum Storage<'py> {
    Native(arrow::Prepared<'py>),
    Object(ObjectColumn<'py>),
    Columns(Vec<Column<'py>>),
}

struct ObjectColumn<'py> {
    series: Bound<'py, PyAny>,
}

/// The original source retains identity; private Polars COW shells retain the
/// schema/column selection without copying their value buffers or SQL rows.
pub(crate) struct Prepared<'py> {
    storage: Storage<'py>,
    shape: Shape,
    owner: Bound<'py, PyAny>,
    names: Option<arrow::names::Source<'py>>,
}

struct Dtypes {
    bindings: ProviderBindings,
    primitive: Vec<Py<PyAny>>,
    list: Py<PyAny>,
    array: Py<PyAny>,
    structure: Py<PyAny>,
    object: Py<PyAny>,
}

/// Immutable identities owned by this interpreter's ScalarTypes. Entry types
/// are prepared separately so an unrelated value does not prepare dtype APIs.
pub(crate) struct PolarsTypes {
    module: Py<PyModule>,
    series: Py<PyType>,
    frame: Py<PyType>,
    object_new: Py<PyAny>,
    dtypes: OnceLock<Dtypes>,
}

fn invalid(py: Python<'_>, message: impl AsRef<str>) -> PyErr {
    errors::builtin_message::<PyTypeError>(py, message)
}

// Method lookup can run a descriptor. Check the original deadline and
// pending signals before entering the callable it returned.
fn method<'py>(
    receiver: &Bound<'py, PyAny>,
    name: &CStr,
    budget: &dyn Checkpoint,
) -> PyResult<Bound<'py, PyAny>> {
    control::callback(receiver.py(), Some(budget), || {
        errors::attribute(receiver, name)
    })
}

fn call_method<'py>(
    receiver: &Bound<'py, PyAny>,
    name: &CStr,
    budget: &dyn Checkpoint,
) -> PyResult<Bound<'py, PyAny>> {
    let callable = method(receiver, name, budget)?;
    control::callback(receiver.py(), Some(budget), || callable.call0())
}

fn export_name(
    name: &Bound<'_, PyAny>,
    location: std::fmt::Arguments<'_>,
    budget: &dyn Checkpoint,
) -> PyResult<()> {
    if super::unicode::contains_nul(name.cast::<PyString>()?, budget)? {
        return Err(errors::builtin_format::<PyTypeError>(
            name.py(),
            format_args!(
                "Polars {location} contains NUL; the supported native C Data exporter cannot safely export this name and can abort the process. The source was rejected before export; its name and values were not changed"
            ),
        ));
    }
    Ok(())
}

impl Dtypes {
    fn new(module: &Bound<'_, PyModule>, budget: &dyn Checkpoint) -> PyResult<Self> {
        const NATIVE: &[&CStr] = &[
            c"Int8",
            c"Int16",
            c"Int32",
            c"Int64",
            c"UInt8",
            c"UInt16",
            c"UInt32",
            c"UInt64",
            c"Float32",
            c"Float64",
            c"Boolean",
            c"Null",
            c"String",
            c"Binary",
            c"Date",
            c"Time",
            c"Datetime",
            c"Duration",
            c"Decimal",
            c"Categorical",
            c"Enum",
        ];
        let mut bindings = ProviderBindings::default();
        // A missing cold export may be lazy. Record its absence too, so
        // subsequent checks never have to invoke the module hook again.
        let mut export = |name: &CStr| {
            control::callback(module.py(), Some(budget), || {
                bindings.attribute(module, name)
            })
        };
        let mut primitive = Vec::new();
        primitive
            .try_reserve(NATIVE.len())
            .map_err(|_| errors::memory_error(module.py()))?;
        for name in NATIVE {
            primitive.push(export(name)?.unbind());
        }
        Ok(Self {
            primitive,
            list: export(c"List")?.unbind(),
            array: export(c"Array")?.unbind(),
            structure: export(c"Struct")?.unbind(),
            object: export(c"Object")?.unbind(),
            bindings,
        })
    }

    /// Return true only for an explicitly permitted top-level Object column.
    fn validate(
        &self,
        dtype: &Bound<'_, PyAny>,
        top: bool,
        depth: usize,
        budget: &dyn Checkpoint,
    ) -> Result<bool, PrepareError> {
        let py = dtype.py();
        crate::control::check(py, budget)?;
        if depth >= 64 {
            return Err(PrepareError::ContainerNesting(
                "Polars dtype exceeds 64 nested container levels",
            ));
        }
        let base = call_method(dtype, c"base_type", budget)?;
        if self.primitive.iter().any(|kind| base.is(kind.bind(py))) {
            return Ok(false);
        }
        if base.is(self.object.bind(py)) {
            return if top {
                Ok(true)
            } else {
                Err(invalid(py, "nested Polars Object input is not supported").into())
            };
        }
        if base.is(self.list.bind(py)) || base.is(self.array.bind(py)) {
            self.validate(
                &control::callback(py, Some(budget), || errors::attribute(dtype, c"inner"))?,
                false,
                depth + 1,
                budget,
            )?;
            return Ok(false);
        }
        if base.is(self.structure.bind(py)) {
            let fields =
                control::callback(py, Some(budget), || errors::attribute(dtype, c"fields"))?
                    .cast_into::<PyList>()
                    .map_err(PyErr::from)?;
            for index in 0..fields.len() {
                let field = fields.get_item(index)?;
                let name =
                    control::callback(py, Some(budget), || errors::attribute(&field, c"name"))?;
                export_name(
                    &name,
                    format_args!("schema field {index} at depth {depth}"),
                    budget,
                )?;
                self.validate(
                    &control::callback(py, Some(budget), || errors::attribute(&field, c"dtype"))?,
                    false,
                    depth + 1,
                    budget,
                )?;
            }
            return Ok(false);
        }
        Err(invalid(py, "unsupported Polars logical input dtype").into())
    }
}

impl PolarsTypes {
    pub(crate) fn traverse(
        &self,
        visit: &pyo3::class::PyVisit<'_>,
    ) -> Result<(), pyo3::class::PyTraverseError> {
        visit.call(&self.module)?;
        visit.call(&self.series)?;
        visit.call(&self.frame)?;
        visit.call(&self.object_new)?;
        if let Some(dtypes) = self.dtypes.get() {
            dtypes.bindings.traverse(visit)?;
            for primitive in &dtypes.primitive {
                visit.call(primitive)?;
            }
            visit.call(&dtypes.list)?;
            visit.call(&dtypes.array)?;
            visit.call(&dtypes.structure)?;
            visit.call(&dtypes.object)?;
        }
        Ok(())
    }

    pub(super) fn new(
        module: &Bound<'_, PyModule>,
        series: &Bound<'_, PyType>,
        bindings: &mut ProviderBindings,
    ) -> PyResult<Option<Self>> {
        let Some(frame_type) = bindings.export(module, c"DataFrame")? else {
            return Ok(None);
        };
        Ok(Some(Self {
            module: module.clone().unbind(),
            series: series.clone().unbind(),
            frame: frame_type.cast_into::<PyType>()?.unbind(),
            object_new: errors::attribute(module.py().get_type::<PyAny>().as_any(), c"__new__")?
                .unbind(),
            dtypes: OnceLock::new(),
        }))
    }

    fn dtypes(&self, py: Python<'_>, budget: &dyn Checkpoint) -> PyResult<&Dtypes> {
        if self.dtypes.get().is_none() {
            let candidate = Dtypes::new(self.module.bind(py), budget)?;
            control::check(py, budget)?;
            if !candidate.bindings.matches(&module_dict(py), false)? {
                return Err(invalid(
                    py,
                    "Polars dtype exports changed during preparation",
                ));
            }
            let _ = self.dtypes.set(candidate);
        }
        let types = self
            .dtypes
            .get()
            .ok_or_else(|| invalid(py, "Polars dtype identities were not published"))?;
        if !types.bindings.matches(&module_dict(py), false)? {
            return Err(invalid(py, "Polars dtype exports changed"));
        }
        Ok(types)
    }

    pub(super) fn source_base<'py>(
        &self,
        value: &Bound<'py, PyAny>,
    ) -> Option<&Bound<'py, PyType>> {
        let py = value.py();
        [self.series.bind(py), self.frame.bind(py)]
            .into_iter()
            .find(|base| super::actual_instance(value, base))
    }

    /// Reuse immutable identities, but resolve actual data, methods, dtype
    /// structure and export ownership anew for every independent call.
    pub(crate) fn prepare<'py>(
        &self,
        map: crate::input::source::PrepareMap,
        value: &Bound<'py, PyAny>,
        budget: &dyn Checkpoint,
    ) -> PyResult<Option<Prepared<'py>>> {
        let py = value.py();
        crate::control::check(py, budget)?;
        let Some(base) = self.source_base(value) else {
            return Ok(None);
        };
        let series_type = self.series.bind(py);
        let series = base.is(series_type);

        // Public clone creates a private COW header, not a full data snapshot. The
        // metadata inspected below and the export come from that same header.
        let receiver =
            super::attribute::receiver_view(value, base, self.object_new.bind(py), budget)?;
        let snapshot = call_method(&receiver, c"clone", budget)?;
        if !snapshot.get_type().is(base) {
            return Err(invalid(py, "Polars clone returned a different source type"));
        }
        let types = self.dtypes(py, budget)?;
        let mut names = None;
        let (shape, storage) = if series {
            let shape = Shape::Vector {
                length: control::callback(py, Some(budget), || snapshot.len())?,
            };
            let dtype =
                control::callback(py, Some(budget), || errors::attribute(&snapshot, c"dtype"))?;
            let storage = if types
                .validate(&dtype, true, 0, budget)
                .map_err(|error| map(py, error))?
            {
                Storage::Object(ObjectColumn::new(snapshot))
            } else {
                let name =
                    control::callback(py, Some(budget), || errors::attribute(&snapshot, c"name"))?;
                export_name(&name, format_args!("Series name"), budget)?;
                let source = arrow::prepare_exported(
                    map,
                    value,
                    &snapshot,
                    shape,
                    arrow::names::Source::polars(dtype, None),
                    budget,
                )?;
                Storage::Native(source)
            };
            (shape, storage)
        } else {
            let height =
                control::callback(py, Some(budget), || errors::attribute(&snapshot, c"height"))?;
            let rows: usize = control::callback(py, Some(budget), || height.extract())?;
            let width =
                control::callback(py, Some(budget), || errors::attribute(&snapshot, c"width"))?;
            let columns: usize = control::callback(py, Some(budget), || width.extract())?;
            let shape = Shape::Table { rows, columns };
            let dtypes =
                control::callback(py, Some(budget), || errors::attribute(&snapshot, c"dtypes"))?
                    .cast_into::<PyList>()?;
            if dtypes.len() != columns {
                return Err(invalid(py, "Polars dtype count does not match its width"));
            }
            let mut object = false;
            for index in 0..columns {
                object |= types
                    .validate(&dtypes.get_item(index)?, true, 0, budget)
                    .map_err(|error| map(py, error))?;
            }
            if object {
                let mut prepared_names =
                    arrow::names::Source::polars(dtypes.clone().into_any(), Some(snapshot.clone()));
                let sources =
                    call_method(&snapshot, c"get_columns", budget)?.cast_into::<PyList>()?;
                if sources.len() != columns {
                    return Err(invalid(py, "Polars column count does not match its width"));
                }
                let mut prepared = Vec::new();
                prepared
                    .try_reserve(columns)
                    .map_err(|_| errors::memory_error(py))?;
                for index in 0..columns {
                    let column = sources.get_item(index)?;
                    if !column.get_type().is(series_type)
                        || control::callback(py, Some(budget), || column.len())? != rows
                    {
                        return Err(invalid(
                            py,
                            "Polars column does not match its prepared table",
                        ));
                    }
                    let dtype = control::callback(py, Some(budget), || {
                        errors::attribute(&column, c"dtype")
                    })?;
                    prepared_names.bind_polars_column(index, column.clone(), budget)?;
                    prepared.push(
                        if types
                            .validate(&dtype, true, 0, budget)
                            .map_err(|error| map(py, error))?
                        {
                            Column::Object(ObjectColumn::new(column))
                        } else {
                            let name = prepared_names.acquire_field(index, budget)?;
                            export_name(
                                &name,
                                format_args!("column name at position {index}"),
                                budget,
                            )?;
                            let source = arrow::prepare_exported(
                                map,
                                &column,
                                &column,
                                Shape::Vector { length: rows },
                                arrow::names::Source::polars(dtype, None),
                                budget,
                            )?;
                            Column::Native(source)
                        },
                    );
                }
                names = Some(prepared_names);
                (shape, Storage::Columns(prepared))
            } else {
                let mut prepared_names =
                    arrow::names::Source::polars(dtypes.into_any(), Some(snapshot.clone()));
                for index in 0..columns {
                    let name = prepared_names.acquire_field(index, budget)?;
                    export_name(
                        &name,
                        format_args!("column name at position {index}"),
                        budget,
                    )?;
                }
                let source =
                    arrow::prepare_exported(map, value, &snapshot, shape, prepared_names, budget)?;
                (shape, Storage::Native(source))
            }
        };
        crate::control::check(py, budget)?;
        Ok(Some(Prepared {
            storage,
            shape,
            owner: value.clone(),
            names,
        }))
    }
}

enum SavedColumn {
    Native(arrow::Suspended),
    Object(Py<PyAny>),
}

pub(crate) struct Suspended {
    owner: Py<PyAny>,
    shape: Shape,
    names: Option<arrow::names::Origin>,
    columns: Vec<SavedColumn>,
}

impl Suspended {
    pub(super) fn traverse(
        &self,
        visit: &pyo3::class::PyVisit<'_>,
    ) -> Result<(), pyo3::class::PyTraverseError> {
        visit.call(&self.owner)?;
        if let Some(names) = &self.names {
            names.traverse(visit)?;
        }
        for column in &self.columns {
            match column {
                SavedColumn::Native(source) => source.traverse(visit)?,
                SavedColumn::Object(series) => visit.call(series)?,
            }
        }
        Ok(())
    }
    pub(super) fn resume(self, py: Python<'_>) -> PyResult<Prepared<'_>> {
        let mut columns = Vec::new();
        columns
            .try_reserve_exact(self.columns.len())
            .map_err(|_| errors::memory_error(py))?;
        for column in self.columns {
            columns.push(match column {
                SavedColumn::Native(source) => Column::Native(source.resume(py)),
                SavedColumn::Object(series) => {
                    Column::Object(ObjectColumn::new(series.into_bound(py)))
                }
            });
        }
        Ok(Prepared {
            owner: self.owner.into_bound(py),
            shape: self.shape,
            names: self.names.map(|names| names.resume(py, self.shape)),
            storage: Storage::Columns(columns),
        })
    }
}

impl<'py> PreparedSource<'py> for Prepared<'py> {
    fn suspend_source(self: Box<Self>) -> PyResult<Option<super::source::Suspended>> {
        let py = self.owner.py();
        match self.storage {
            Storage::Native(source) => Ok(Some(super::source::Suspended::Arrow(
                crate::py_util::boxed(py, source.suspend())?,
            ))),
            Storage::Object(_) => Ok(None),
            Storage::Columns(sources) => {
                let mut columns = Vec::new();
                columns
                    .try_reserve_exact(sources.len())
                    .map_err(|_| errors::memory_error(py))?;
                for source in sources {
                    columns.push(match source {
                        Column::Native(source) => SavedColumn::Native(source.suspend()),
                        Column::Object(object) => SavedColumn::Object(object.series.unbind()),
                    });
                }
                let state = Suspended {
                    owner: self.owner.unbind(),
                    shape: self.shape,
                    names: self.names.map(arrow::names::Source::suspend),
                    columns,
                };
                Ok(Some(super::source::Suspended::Polars(
                    crate::py_util::boxed(py, state)?,
                )))
            }
        }
    }

    fn owner(&self) -> &Bound<'py, PyAny> {
        &self.owner
    }

    fn shape(&self) -> Shape {
        self.shape
    }

    fn prepare_field_names(&mut self, budget: &dyn Checkpoint) -> PyResult<bool> {
        if let Storage::Native(source) = &mut self.storage {
            return source.prepare_field_names(budget);
        }
        if let (Shape::Table { columns, .. }, Some(names)) = (self.shape, &mut self.names) {
            names.prepare_fields(0, columns, budget)?;
            return Ok(true);
        }
        Ok(false)
    }

    fn field_name(&self, column: usize) -> PyResult<Option<Bound<'py, PyAny>>> {
        if let Storage::Native(source) = &self.storage {
            return source.field_name(column);
        }
        self.names
            .as_ref()
            .map(|names| names.field(0, column))
            .transpose()
            .map(Option::flatten)
    }

    fn check_schema(&self, target: &mut dyn ProviderSink) -> PyResult<()> {
        match &self.storage {
            Storage::Native(source) => source.check_schema(target),
            Storage::Object(_) => Ok(()),
            Storage::Columns(columns) => {
                for column in columns {
                    target.checkpoint(self.owner.py(), 1)?;
                    if let Column::Native(source) = column {
                        source.check_schema(target)?;
                    }
                }
                Ok(())
            }
        }
    }

    fn drain_chunks(
        &mut self,
        sink: &mut dyn ProviderSink,
        budget: &dyn Checkpoint,
    ) -> PyResult<bool> {
        match &mut self.storage {
            Storage::Native(source) => source.drain_vector(sink, budget, 2),
            _ => Ok(false),
        }
    }

    fn child<'a>(&'a mut self, index: usize, budget: &dyn Checkpoint) -> PyResult<Child<'a, 'py>> {
        if matches!(self.storage, Storage::Columns(_)) {
            let shape = self.child_shape(index)?;
            return Ok(Child::Native(Selected::new(self, index, shape)));
        }
        match &mut self.storage {
            Storage::Native(source) => source.child(index, budget),
            Storage::Object(column) => Ok(Child::Python(column.value(index, budget)?)),
            Storage::Columns(_) => {
                unreachable!("column rows were selected before borrowing storage")
            }
        }
    }

    fn read_cell(
        &mut self,
        row: usize,
        column: usize,
        target: &mut dyn ProviderSink,
        budget: &dyn Checkpoint,
    ) -> PyResult<()> {
        let py = self.owner.py();
        target.checkpoint(py, 1)?;
        match &mut self.storage {
            Storage::Native(source) => source.read_cell(row, column, target, budget),
            Storage::Object(object) => {
                if column != 0 {
                    return Err(invalid(py, "Polars Series has only one cell per row"));
                }
                target.python(&object.value(row, budget)?, None)
            }
            Storage::Columns(columns) => {
                let column = columns
                    .get_mut(column)
                    .ok_or_else(|| invalid(py, "Polars column is outside its prepared table"))?;
                match column {
                    Column::Native(source) => source.read_cell(row, 0, target, budget),
                    Column::Object(object) => target.python(&object.value(row, budget)?, None),
                }
            }
        }
    }

    fn as_source(&mut self) -> &mut dyn PreparedSource<'py> {
        self
    }
}

impl<'py> ObjectColumn<'py> {
    fn new(series: Bound<'py, PyAny>) -> Self {
        Self { series }
    }

    fn value(&mut self, row: usize, budget: &dyn Checkpoint) -> PyResult<Bound<'py, PyAny>> {
        let py = self.series.py();
        crate::control::check(py, budget)?;
        let index = crate::py_util::python_index(py, row)?;
        let item = method(&self.series, c"item", budget)?;
        control::callback(py, Some(budget), || item.call1((index,)))
    }
}
