//! Public column preparation and row-wise writes, without Python row objects.

use crate::control::{self, Checkpoint};
use crate::errors;
use crate::input::attribute::{GetSet, receiver_view};
use crate::input::cell::{ChunkWork, ProviderSink, Schema};
use crate::input::sequence::NativeIntegers;
use crate::input::source::{Child, PreparedSource, Selected, Shape};
use crate::input::{
    ProviderBindings, actual_instance, actual_type_is_subtype, arrow,
    numpy::{NumpyArrayApi, NumpySource, NumpyTypes, RowValue},
};
use pyo3::exceptions::{PyIndexError, PyOverflowError, PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyIterator, PyModule, PySlice, PyTuple, PyType};
use sqlaero_transcode::structure::DictionaryId;
use sqlaero_transcode::temporal::TimeUnit;
use sqlaero_transcode::value::{ChunkRef, ScalarRef};
use std::ffi::CStr;
use std::num::NonZeroUsize;

mod multi;
use std::fmt::Write;

struct ArrayTypes {
    categorical: Py<PyType>,
    nullable: [Py<PyType>; 3],
    string: Py<PyType>,
    arrow_string: Py<PyType>,
    arrow_extension: Py<PyType>,
    datetime: Py<PyType>,
    timedelta: Py<PyType>,
    numpy: Py<PyType>,
}

impl ArrayTypes {
    fn iter(&self) -> impl Iterator<Item = &Py<PyType>> {
        std::iter::once(&self.categorical)
            .chain(&self.nullable)
            .chain([
                &self.string,
                &self.arrow_string,
                &self.arrow_extension,
                &self.datetime,
                &self.timedelta,
                &self.numpy,
            ])
    }
}

struct OffsetApi {
    timestamp: Py<PyType>,
    utc_offset: Py<PyAny>,
    timezone: Py<PyAny>,
}

/// Fixed public dtype families. Unsupported extension schemas never disappear
/// merely because an array is empty or every value is missing.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Family {
    Nullable,
    PythonString,
    Arrow,
    Categorical,
    AwareTime,
    Numpy,
}

#[pyclass(frozen, module = "sqlaero._sqlaero", name = "_PandasSources")]
pub(super) struct SourceTypes {
    series: Py<PyType>,
    index: Py<PyType>,
    frame: Py<PyType>,
    range: Py<PyType>,
    multi: Py<PyType>,
    native_indices: [Py<PyType>; 5],
    arrays: ArrayTypes,
    dtypes: Vec<(Py<PyType>, Family)>,
    string_dtype: Py<PyType>,
    numpy_dtype: Py<PyType>,
    object_new: Py<PyAny>,
    native_arrays: Vec<NativeArray>,
    offset_api: OffsetApi,
}

/// Retained, provider-exposed native getters. No Cython structure offsets or
/// borrowed provider pointers are inspected by this adapter.
struct NativeArray {
    typ: Py<PyType>,
    data: GetSet,
    dtype: GetSet,
    family: Family,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SourceKind {
    Array,
    Frame,
    Series,
    Index,
}

impl SourceTypes {
    pub(super) fn new(
        module: &Bound<'_, PyModule>,
        series: &Bound<'_, PyType>,
        numpy: &Bound<'_, PyModule>,
        array_module: &Bound<'_, PyModule>,
        bindings: &mut ProviderBindings,
    ) -> PyResult<Self> {
        let py = module.py();
        let index = super::exact_type(bindings, module, c"Index")?;
        let range = super::exact_type(bindings, module, c"RangeIndex")?;
        let native_indices = [
            index.clone_ref(py),
            range.clone_ref(py),
            super::exact_type(bindings, module, c"DatetimeIndex")?,
            super::exact_type(bindings, module, c"TimedeltaIndex")?,
            super::exact_type(bindings, module, c"CategoricalIndex")?,
        ];
        let categorical = super::exact_type(bindings, module, c"Categorical")?;
        let mut array = |name| super::exact_type(bindings, array_module, name);
        let arrays = ArrayTypes {
            categorical,
            nullable: [
                array(c"IntegerArray")?,
                array(c"FloatingArray")?,
                array(c"BooleanArray")?,
            ],
            string: array(c"StringArray")?,
            arrow_string: array(c"ArrowStringArray")?,
            arrow_extension: array(c"ArrowExtensionArray")?,
            datetime: array(c"DatetimeArray")?,
            timedelta: array(c"TimedeltaArray")?,
            numpy: array(c"NumpyExtensionArray")?,
        };
        let definitions: &[(&CStr, Family)] = &[
            (c"Int8Dtype", Family::Nullable),
            (c"Int16Dtype", Family::Nullable),
            (c"Int32Dtype", Family::Nullable),
            (c"Int64Dtype", Family::Nullable),
            (c"UInt8Dtype", Family::Nullable),
            (c"UInt16Dtype", Family::Nullable),
            (c"UInt32Dtype", Family::Nullable),
            (c"UInt64Dtype", Family::Nullable),
            (c"Float32Dtype", Family::Nullable),
            (c"Float64Dtype", Family::Nullable),
            (c"BooleanDtype", Family::Nullable),
            (c"ArrowDtype", Family::Arrow),
            (c"CategoricalDtype", Family::Categorical),
            (c"DatetimeTZDtype", Family::AwareTime),
        ];
        let mut dtypes = Vec::new();
        dtypes
            .try_reserve_exact(definitions.len())
            .map_err(|_| errors::memory_error(py))?;
        for &(name, family) in definitions {
            dtypes.push((super::exact_type(bindings, module, name)?, family));
        }
        let object_new = errors::attribute(py.get_type::<PyAny>().as_any(), c"__new__")?;
        let multi = super::exact_type(bindings, module, c"MultiIndex")?;
        let datetime = errors::module(py, c"datetime")?;
        let offset_api = OffsetApi {
            timestamp: super::exact_type(bindings, module, c"Timestamp")?,
            utc_offset: errors::attribute(
                py.get_type::<pyo3::types::PyDateTime>().as_any(),
                c"utcoffset",
            )?
            .unbind(),
            timezone: errors::attribute(datetime.as_any(), c"timezone")?.unbind(),
        };
        let mut native_arrays = Vec::new();
        native_arrays
            .try_reserve_exact(5)
            .map_err(|_| errors::memory_error(py))?;
        for (array, family) in [
            (&arrays.categorical, Family::Categorical),
            (&arrays.string, Family::PythonString),
            (&arrays.datetime, Family::Numpy),
            (&arrays.timedelta, Family::Numpy),
            (&arrays.numpy, Family::Numpy),
        ] {
            let typ = array.bind(py);
            native_arrays.push(NativeArray {
                typ: typ.clone().unbind(),
                data: GetSet::new(typ, c"_ndarray", None)?,
                dtype: GetSet::new(typ, c"_dtype", None)?,
                family,
            });
        }
        Ok(Self {
            series: series.clone().unbind(),
            index,
            frame: super::exact_type(bindings, module, c"DataFrame")?,
            range,
            multi,
            native_indices,
            arrays,
            dtypes,
            string_dtype: super::exact_type(bindings, module, c"StringDtype")?,
            numpy_dtype: super::exact_type(bindings, numpy, c"dtype")?,
            object_new: object_new.unbind(),
            native_arrays,
            offset_api,
        })
    }

    fn receiver<'py>(
        &self,
        value: &Bound<'py, PyAny>,
        base: &Bound<'py, PyType>,
        budget: &dyn Checkpoint,
    ) -> PyResult<Bound<'py, PyAny>> {
        receiver_view(value, base, self.object_new.bind(value.py()), budget)
    }

    fn source_kind(&self, value: &Bound<'_, PyAny>) -> Option<SourceKind> {
        let py = value.py();
        let typ = value.get_type();
        if self
            .arrays
            .iter()
            .any(|array| actual_type_is_subtype(&typ, array.bind(py)))
        {
            Some(SourceKind::Array)
        } else if actual_type_is_subtype(&typ, self.frame.bind(py)) {
            Some(SourceKind::Frame)
        } else if actual_type_is_subtype(&typ, self.series.bind(py)) {
            Some(SourceKind::Series)
        } else if actual_type_is_subtype(&typ, self.index.bind(py)) {
            Some(SourceKind::Index)
        } else {
            None
        }
    }

    pub(super) fn recognizes(&self, value: &Bound<'_, PyAny>) -> bool {
        self.source_kind(value).is_some()
    }

    pub(super) fn prepare<'py>(
        &self,
        map: crate::input::source::PrepareMap,
        value: &Bound<'py, PyAny>,
        numpy: &NumpyTypes,
        budget: &dyn crate::control::Checkpoint,
        catalog: &Py<Self>,
    ) -> PyResult<Option<Box<dyn PreparedSource<'py> + 'py>>> {
        let py = value.py();
        let Some(kind) = self.source_kind(value) else {
            return Ok(None);
        };
        let is_frame = kind == SourceKind::Frame;
        let original = value.clone();
        crate::control::check(py, budget)?;
        let api = numpy.array_api(py);
        if kind == SourceKind::Array {
            let column = self.column(map, value, &api, budget, catalog)?;
            let length = column.length()?;
            let mut columns = Vec::new();
            columns
                .try_reserve_exact(1)
                .map_err(|_| errors::memory_error(py))?;
            columns.push(column);
            return Ok(Some(crate::py_util::boxed(
                py,
                PandasSource {
                    owner: original,
                    receiver: value.clone(),
                    names: None,
                    shape: Shape::Vector { length },
                    columns,
                    numpy: api,
                    map,
                    catalog: None,
                },
            )?));
        }
        let base = if is_frame {
            self.frame.bind(py)
        } else if kind == SourceKind::Series {
            self.series.bind(py)
        } else if actual_instance(value, self.multi.bind(py)) {
            self.multi.bind(py)
        } else {
            self.native_indices
                .iter()
                .rev()
                .find(|base| actual_instance(value, base.bind(py)))
                .ok_or_else(|| invalid(py, "Pandas index has no supported base storage"))?
                .bind(py)
        };
        let receiver = self.receiver(value, base, budget)?;
        let value = &receiver;
        let typ = value.get_type();
        let (shape, columns) = if is_frame {
            self.frame(map, value, &api, budget, catalog)?
        } else {
            // In particular, native PeriodIndex/IntervalIndex and a Sparse
            // Series must not enter the subclass values path and hide their
            // unsupported declared schema behind an empty object ndarray.
            let dtype = control::callback(py, Some(budget), || errors::attribute(value, c"dtype"))?;
            self.family(&dtype, budget)?;
            let length = control::callback(py, Some(budget), || value.len())?;
            let column = if typ.is(self.range.bind(py)) {
                self.index_column(map, value, &api, budget, catalog)?
            } else if typ.is(self.multi.bind(py)) {
                return Ok(Some(crate::py_util::boxed(
                    py,
                    multi::prepare(map, catalog, original, value.clone(), length, api, budget)?,
                )?));
            } else {
                let storage =
                    control::callback(py, Some(budget), || errors::attribute(value, c"array"))?;
                self.column(map, &storage, &api, budget, catalog)?
            };
            if column.length()? != length {
                return Err(invalid(
                    py,
                    "Pandas storage length differs from its outer logical source",
                ));
            }
            let mut columns = Vec::new();
            columns
                .try_reserve_exact(1)
                .map_err(|_| errors::memory_error(py))?;
            columns.push(column);
            (Shape::Vector { length }, columns)
        };
        crate::control::check(py, budget)?;
        Ok(Some(crate::py_util::boxed(
            py,
            PandasSource {
                owner: original,
                receiver,
                names: None,
                map,
                catalog: is_frame.then(|| catalog.bind(py).clone()),
                shape,
                columns,
                numpy: api,
            },
        )?))
    }

    fn frame<'py>(
        &self,
        map: crate::input::source::PrepareMap,
        value: &Bound<'py, PyAny>,
        api: &NumpyArrayApi,
        budget: &dyn crate::control::Checkpoint,
        catalog: &Py<Self>,
    ) -> PyResult<(Shape, Vec<Column<'py>>)> {
        enum FrameColumns<'py> {
            Items(Bound<'py, PyIterator>),
            Positions(Bound<'py, PyAny>, Bound<'py, PyAny>),
        }

        let py = value.py();
        let shape = control::callback(py, Some(budget), || errors::attribute(value, c"shape"))?
            .cast_into::<PyTuple>()?;
        if shape.len() != 2 {
            return Err(invalid(
                py,
                "Pandas DataFrame shape must have two dimensions",
            ));
        }
        let rows = control::callback(py, Some(budget), || shape.get_item(0)?.extract::<usize>())?;
        let count = control::callback(py, Some(budget), || shape.get_item(1)?.extract::<usize>())?;
        let mut columns = Vec::new();
        columns
            .try_reserve_exact(count)
            .map_err(|_| errors::memory_error(py))?;
        // Some Pandas releases use label lookup inside items(). Python-backed
        // strings can retain str subclasses, so read those columns by position.
        // Arrow-backed labels and exact RangeIndex cannot retain such objects.
        let use_items = {
            let labels =
                control::callback(py, Some(budget), || errors::attribute(value, c"columns"))?;
            let label_type = labels.get_type();
            label_type.is(self.range.bind(py))
                || (label_type.is(self.index.bind(py))
                    && control::callback(py, Some(budget), || {
                        errors::attribute(&labels, c"dtype")
                    })?
                    .get_type()
                    .is(self.string_dtype.bind(py))
                    && {
                        let storage = control::callback(py, Some(budget), || {
                            errors::attribute(&labels, c"array")
                        })?;
                        let typ = storage.get_type();
                        typ.is(self.arrays.arrow_string.bind(py))
                    })
        };
        let mut selector = if use_items {
            let items = control::callback(py, Some(budget), || {
                errors::attribute(self.frame.bind(py).as_any(), c"items")
            })?;
            let iterable = control::callback(py, Some(budget), || items.call1((value,)))?;
            let pairs = control::callback(py, Some(budget), || iterable.try_iter())?;
            FrameColumns::Items(pairs)
        } else {
            let iloc = control::callback(py, Some(budget), || errors::attribute(value, c"iloc"))?;
            let all = control::callback(py, Some(budget), || {
                py.get_type::<PySlice>().call1((py.None(),))
            })?;
            FrameColumns::Positions(iloc, all)
        };
        for index in 0..count {
            let series = match &mut selector {
                FrameColumns::Items(pairs) => {
                    let pair = control::callback(py, Some(budget), || pairs.next().transpose())?
                        .ok_or_else(|| {
                            invalid(py, "Pandas DataFrame column iteration ended early")
                        })?;
                    pair.cast_into::<PyTuple>()?.get_item(1)?
                }
                FrameColumns::Positions(iloc, all) => {
                    let position = crate::py_util::python_index(py, index)?;
                    let key = crate::py_util::tuple_from_ready(py, [all.clone(), position])?;
                    control::callback(py, Some(budget), || iloc.get_item(key))?
                }
            };
            let storage =
                control::callback(py, Some(budget), || errors::attribute(&series, c"array"))?;
            let column = self
                .column(map, &storage, api, budget, catalog)
                .map_err(|error| column_error(py, error, index))?;
            if column.length()? != rows {
                return Err(invalid(
                    py,
                    "Pandas DataFrame column length differs from its prepared row count",
                ));
            }
            columns.push(column);
        }
        Ok((
            Shape::Table {
                rows,
                columns: count,
            },
            columns,
        ))
    }

    fn index_column<'py>(
        &self,
        map: crate::input::source::PrepareMap,
        index: &Bound<'py, PyAny>,
        api: &NumpyArrayApi,
        budget: &dyn Checkpoint,
        catalog: &Py<Self>,
    ) -> PyResult<Column<'py>> {
        let py = index.py();
        if index.get_type().is(self.range.bind(py)) {
            let length = control::callback(py, Some(budget), || index.len())?;
            let start = control::callback(py, Some(budget), || errors::attribute(index, c"start"))?;
            let step = control::callback(py, Some(budget), || errors::attribute(index, c"step"))?;
            let native = match native_integer(&start)? {
                Some(start) => {
                    native_integer(&step)?.map(|step| RangeValues::new(start, step, length))
                }
                None => None,
            };
            return Ok(Column::Range {
                owner: index.clone(),
                length,
                native,
            });
        }
        let storage = control::callback(py, Some(budget), || errors::attribute(index, c"array"))?;
        self.column(map, &storage, api, budget, catalog)
    }

    fn family(&self, dtype: &Bound<'_, PyAny>, budget: &dyn Checkpoint) -> PyResult<Family> {
        let py = dtype.py();
        let typ = dtype.get_type();
        if typ.is(self.string_dtype.bind(py)) {
            let storage =
                control::callback(py, Some(budget), || errors::attribute(dtype, c"storage"))?;
            return match storage.extract::<&str>()? {
                "python" => Ok(Family::PythonString),
                "pyarrow" => Ok(Family::Arrow),
                _ => Err(invalid(py, "Pandas StringDtype storage is not supported")),
            };
        }
        if let Some(family) = self
            .dtypes
            .iter()
            .find_map(|(typ, family)| dtype.get_type().is(typ.bind(py)).then_some(*family))
        {
            return Ok(family);
        }
        if actual_instance(dtype, self.numpy_dtype.bind(py)) {
            return Ok(Family::Numpy);
        }
        Err(invalid(
            py,
            "unsupported declared Pandas extension dtype; Period, Interval, Sparse and custom extension schemas are excluded",
        ))
    }

    /// Admit declared label families before looking at codes. Missing rows do
    /// not erase an unsupported schema, and no unused label array is read.
    fn declared_schema(
        &self,
        map: crate::input::source::PrepareMap,
        dtype: &Bound<'_, PyAny>,
        api: &NumpyArrayApi,
        budget: &dyn Checkpoint,
    ) -> PyResult<Option<Schema>> {
        let root = self.family(dtype, budget)?;
        if root != Family::Categorical {
            return self.leaf_schema(map, dtype, root, api, budget);
        }
        let py = dtype.py();
        let mut current = dtype.clone();
        let mut retained = Vec::new();
        let mut seen = std::collections::HashSet::new();
        loop {
            crate::control::check(py, budget)?;
            seen.try_reserve(1).map_err(|_| errors::memory_error(py))?;
            if !seen.insert(current.as_ptr() as usize) {
                return Err(invalid(
                    py,
                    "declared Pandas categorical schema contains a cycle",
                ));
            }
            retained
                .try_reserve(1)
                .map_err(|_| errors::memory_error(py))?;
            retained.push(current.clone());
            let family = self.family(&current, budget)?;
            if family != Family::Categorical {
                return self.leaf_schema(map, &current, family, api, budget);
            }
            let categories = control::callback(py, Some(budget), || {
                errors::attribute(&current, c"categories")
            })?;
            let base = self
                .native_indices
                .iter()
                .rev()
                .find(|base| actual_instance(&categories, base.bind(py)))
                .ok_or_else(|| {
                    invalid(py, "Pandas categorical labels have no supported Index base")
                })?;
            let receiver = self.receiver(&categories, base.bind(py), budget)?;
            current =
                control::callback(py, Some(budget), || errors::attribute(&receiver, c"dtype"))?;
        }
    }

    fn leaf_schema(
        &self,
        map: crate::input::source::PrepareMap,
        dtype: &Bound<'_, PyAny>,
        family: Family,
        api: &NumpyArrayApi,
        budget: &dyn Checkpoint,
    ) -> PyResult<Option<Schema>> {
        match family {
            Family::Numpy => api.dtype_schema(dtype, budget),
            Family::Arrow if dtype.get_type().is(self.string_dtype.bind(dtype.py())) => Ok(None),
            Family::Arrow => {
                let arrow_dtype = control::callback(dtype.py(), Some(budget), || {
                    errors::attribute(dtype, c"pyarrow_dtype")
                })?;
                arrow::declared_schema(map, api.arrow.get(), &arrow_dtype, budget)
            }
            _ => Ok(None),
        }
    }

    fn column<'py>(
        &self,
        map: crate::input::source::PrepareMap,
        storage: &Bound<'py, PyAny>,
        api: &NumpyArrayApi,
        budget: &dyn crate::control::Checkpoint,
        catalog: &Py<Self>,
    ) -> PyResult<Column<'py>> {
        let py = storage.py();
        crate::control::check(py, budget)?;
        if let Some(native) = self
            .native_arrays
            .iter()
            .find(|native| actual_instance(storage, native.typ.bind(py)))
        {
            let data = control::callback(py, Some(budget), || native.data.get(storage))?;
            let dtype = control::callback(py, Some(budget), || native.dtype.get(storage))?;
            let source = api
                .prepare(&data, budget)?
                .ok_or_else(|| invalid(py, "canonical Pandas native storage must be an ndarray"))?;
            let length = require_vector(&source)?;
            return match native.family {
                Family::Categorical => {
                    let categories = control::callback(py, Some(budget), || {
                        errors::attribute(&dtype, c"categories")
                    })?;
                    let base = self
                        .native_indices
                        .iter()
                        .rev()
                        .find(|base| actual_instance(&categories, base.bind(py)))
                        .ok_or_else(|| {
                            invalid(py, "Pandas categorical labels have no supported Index base")
                        })?;
                    let categories = self.receiver(&categories, base.bind(py), budget)?;
                    let label_dtype = control::callback(py, Some(budget), || {
                        errors::attribute(&categories, c"dtype")
                    })?;
                    let declared = self.declared_schema(map, &label_dtype, api, budget)?;
                    let labels = control::callback(py, Some(budget), || categories.len())?;
                    Ok(Column::Categorical(crate::py_util::boxed(
                        py,
                        Category {
                            codes: source,
                            categories,
                            labels,
                            length,
                            map,
                            catalog: catalog.clone_ref(py),
                            declared,
                            native: None,
                            text_identity: None,
                        },
                    )?))
                }
                Family::PythonString => Ok(Column::String {
                    data: source,
                    length,
                }),
                _ if self.dtypes.iter().any(|(typ, family)| {
                    matches!(family, Family::AwareTime) && dtype.get_type().is(typ.bind(py))
                }) =>
                {
                    Ok(Column::Time {
                        ticks: source,
                        length,
                        offset: crate::py_util::boxed(
                            py,
                            OffsetSource {
                                dtype,
                                catalog: catalog.bind(py).clone(),
                                zone: None,
                                fixed: None,
                            },
                        )?,
                    })
                }
                _ => Ok(Column::Numpy(source)),
            };
        }
        let receiver_base = self
            .arrays
            .iter()
            .find(|array| actual_instance(storage, array.bind(py)));
        let receiver = if let Some(base) = receiver_base {
            self.receiver(storage, base.bind(py), budget)?
        } else {
            storage.clone()
        };
        let storage = &receiver;
        if let Some(array) = api.prepare(storage, budget)? {
            require_vector(&array)?;
            return Ok(Column::Numpy(array));
        }
        let length = control::callback(py, Some(budget), || storage.len())?;
        let dtype = control::callback(py, Some(budget), || errors::attribute(storage, c"dtype"))?;
        let family = self.family(&dtype, budget)?;
        match family {
            Family::Numpy => Err(invalid(
                py,
                "Pandas NumPy storage requires a supported actual base array",
            )),
            Family::Nullable => {
                if !self
                    .arrays
                    .nullable
                    .iter()
                    .any(|base| actual_instance(storage, base.bind(py)))
                {
                    return Err(invalid(
                        py,
                        "nullable Pandas storage requires a supported actual base array",
                    ));
                }
                let state = crate::input::numpy::MaskState::new(storage, budget)?;
                let data = crate::input::attribute::instance(storage, "_data", budget)?;
                let data = numpy_source(api, &data, budget, length)?;
                if !api.accepts(state.mask(), Some(budget))? {
                    return Err(invalid(
                        py,
                        "Pandas nullable mask requires a matching bool ndarray",
                    ));
                }
                let mask =
                    crate::input::numpy::MaskReader::from_array(state.mask(), &data, api, budget)?;
                state.validate(budget)?;
                Ok(Column::Masked(Masked {
                    data,
                    mask,
                    state,
                    length,
                }))
            }
            Family::PythonString => Err(invalid(
                py,
                "Pandas Python strings require qualified native StringArray storage",
            )),
            Family::Arrow => {
                if ![&self.arrays.arrow_string, &self.arrays.arrow_extension]
                    .into_iter()
                    .any(|base| actual_instance(storage, base.bind(py)))
                {
                    return Err(invalid(
                        py,
                        "Pandas Arrow storage requires an actual ArrowStringArray or ArrowExtensionArray",
                    ));
                }
                let export = control::callback(py, Some(budget), || {
                    errors::attribute(storage, c"__arrow_array__")
                })?;
                let exported = control::callback(py, Some(budget), || export.call0())?;
                Ok(Column::Arrow(arrow::prepare_pandas_export(
                    map,
                    api.arrow.get(),
                    storage,
                    &exported,
                    length,
                    budget,
                )?))
            }
            Family::Categorical => Err(invalid(
                py,
                "Pandas categorical storage requires qualified native Categorical data",
            )),
            Family::AwareTime => Err(invalid(
                py,
                "aware Pandas storage requires qualified native DatetimeArray data",
            )),
        }
    }
}

pub(crate) struct PandasSource<'py> {
    owner: Bound<'py, PyAny>,
    receiver: Bound<'py, PyAny>,
    names: Option<Vec<Bound<'py, PyAny>>>,
    map: crate::input::source::PrepareMap,
    catalog: Option<Bound<'py, SourceTypes>>,
    shape: Shape,
    columns: Vec<Column<'py>>,
    numpy: NumpyArrayApi,
}

enum SavedColumn {
    Reborrow,
    Arrow(arrow::Suspended),
    Numpy(Box<crate::input::numpy::Suspended>),
}

pub(crate) struct Suspended {
    owner: Py<PyAny>,
    receiver: Py<PyAny>,
    map: crate::input::source::PrepareMap,
    catalog: Option<Py<SourceTypes>>,
    shape: Shape,
    columns: Vec<SavedColumn>,
}

impl Suspended {
    pub(in crate::input) fn traverse(
        &self,
        visit: &pyo3::class::PyVisit<'_>,
    ) -> Result<(), pyo3::class::PyTraverseError> {
        visit.call(&self.owner)?;
        visit.call(&self.receiver)?;
        visit.call(&self.catalog)?;
        for column in &self.columns {
            match column {
                SavedColumn::Reborrow => (),
                SavedColumn::Arrow(source) => source.traverse(visit)?,
                SavedColumn::Numpy(source) => source.traverse(visit)?,
            }
        }
        Ok(())
    }
    pub(in crate::input) fn resume<'py>(
        self,
        py: Python<'py>,
        types: &crate::input::ScalarTypes,
        budget: &dyn Checkpoint,
    ) -> PyResult<Box<dyn PreparedSource<'py> + 'py>> {
        let numpy = types
            .numpy_types(py, Some(budget))?
            .ok_or_else(|| invalid(py, "NumPy unavailable while resuming Pandas source"))?
            .array_api(py);
        let mut columns = Vec::new();
        columns
            .try_reserve_exact(self.columns.len())
            .map_err(|_| errors::memory_error(py))?;
        for (index, column) in self.columns.into_iter().enumerate() {
            columns.push(match column {
                SavedColumn::Reborrow => {
                    let catalog = self
                        .catalog
                        .as_ref()
                        .ok_or_else(|| invalid(py, "missing Pandas column catalog"))?;
                    let series = control::callback(py, Some(budget), || {
                        let iloc = errors::attribute(self.receiver.bind(py), c"iloc")?;
                        let all = py.get_type::<PySlice>().call1((py.None(),))?;
                        iloc.get_item((all, index))
                    })?;
                    let storage = control::callback(py, Some(budget), || {
                        errors::attribute(&series, c"array")
                    })?;
                    let source = catalog
                        .get()
                        .column(self.map, &storage, &numpy, budget, catalog)
                        .map_err(|error| column_error(py, error, index))?;
                    if let Shape::Table { rows, .. } = self.shape
                        && source.length()? != rows
                    {
                        return Err(invalid(
                            py,
                            "Pandas column length changed during suspension",
                        ));
                    }
                    source
                }
                SavedColumn::Arrow(source) => Column::Arrow(source.resume(py)),
                SavedColumn::Numpy(source) => Column::Numpy(source.resume(py, budget)?),
            });
        }
        Ok(crate::py_util::boxed(
            py,
            PandasSource {
                owner: self.owner.into_bound(py),
                receiver: self.receiver.into_bound(py),
                map: self.map,
                catalog: self.catalog.map(|item| item.into_bound(py)),
                shape: self.shape,
                names: None,
                columns,
                numpy,
            },
        )?)
    }
}

impl<'py> PreparedSource<'py> for PandasSource<'py> {
    fn suspend_source(self: Box<Self>) -> PyResult<Option<crate::input::source::Suspended>> {
        let py = self.owner.py();
        let mut columns = Vec::new();
        columns
            .try_reserve_exact(self.columns.len())
            .map_err(|_| errors::memory_error(py))?;
        for column in self.columns {
            columns.push(match column {
                Column::Arrow(source) => SavedColumn::Arrow(source.suspend()),
                Column::Numpy(source) => {
                    SavedColumn::Numpy(crate::py_util::boxed(py, source.map(Bound::unbind))?)
                }
                _ if self.catalog.is_some() => SavedColumn::Reborrow,
                _ => return Ok(None),
            });
        }
        let state = Suspended {
            owner: self.owner.unbind(),
            receiver: self.receiver.unbind(),
            map: self.map,
            catalog: self.catalog.map(Bound::unbind),
            shape: self.shape,
            columns,
        };
        Ok(Some(crate::input::source::Suspended::Pandas(
            crate::py_util::boxed(py, state)?,
        )))
    }

    fn owner(&self) -> &Bound<'py, PyAny> {
        &self.owner
    }
    fn shape(&self) -> Shape {
        self.shape
    }
    fn prepare_field_names(&mut self, budget: &dyn Checkpoint) -> PyResult<bool> {
        let Shape::Table { columns, .. } = self.shape else {
            return Ok(false);
        };
        if self.names.is_some() {
            return Ok(true);
        }
        let py = self.owner.py();
        let api = self
            .catalog
            .as_ref()
            .ok_or_else(|| invalid(py, "named Pandas table has no prepared Index API"))?
            .get();
        let mut names = Vec::new();
        names
            .try_reserve_exact(columns)
            .map_err(|_| errors::memory_error(py))?;
        if columns != 0 {
            let index = control::callback(py, Some(budget), || {
                errors::attribute(&self.receiver, c"columns")
            })?;
            let base = std::iter::once(&api.multi)
                .chain(api.native_indices.iter().rev())
                .find(|typ| actual_instance(&index, typ.bind(py)))
                .ok_or_else(|| {
                    invalid(py, "Pandas columns require supported actual Index storage")
                })?;
            let index = api.receiver(&index, base.bind(py), budget)?;
            let length = control::callback(py, Some(budget), || index.len())?;
            if length != columns {
                return Err(invalid(
                    py,
                    "Pandas column names changed during preparation",
                ));
            }
            for column in 0..columns {
                names.push(control::callback(py, Some(budget), || {
                    index.get_item(crate::py_util::python_index(py, column)?)
                })?);
            }
        }
        self.names = Some(names);
        Ok(true)
    }
    fn field_name(&self, column: usize) -> PyResult<Option<Bound<'py, PyAny>>> {
        Ok(self
            .names
            .as_ref()
            .and_then(|names| names.get(column))
            .cloned())
    }
    fn check_schema(&self, target: &mut dyn ProviderSink) -> PyResult<()> {
        for source in &self.columns {
            target.checkpoint(self.owner.py(), 1)?;
            source.check_schema(target)?;
        }
        Ok(())
    }
    fn child<'a>(&'a mut self, index: usize, budget: &dyn Checkpoint) -> PyResult<Child<'a, 'py>> {
        // A one-dimensional wrapper must not erase its native element's
        // structure. Reuse the Arrow source's selected child and retained
        // owner; a table's compound cell remains one positional column.
        if matches!(self.shape, Shape::Vector { .. })
            && matches!(self.columns.first(), Some(Column::Arrow(_)))
        {
            let Column::Arrow(source) = &mut self.columns[0] else {
                unreachable!("native column was identified before borrowing its child")
            };
            return source.child(index, budget);
        }
        if let Some(value) = self.python_child(index, budget)? {
            return Ok(Child::Python(value));
        }
        let shape = self.child_shape(index)?;
        // A validated table row maps each position directly to a parent
        // column. Keep physical checks in read_cell without rediscovering
        // the parent shape for every value.
        if let Shape::Vector { length } = shape {
            return Ok(Child::Native(Selected::table_row(self, index, length)));
        }
        Ok(Child::Native(Selected::new(self, index, shape)))
    }
    fn python_child(
        &mut self,
        index: usize,
        budget: &dyn Checkpoint,
    ) -> PyResult<Option<Bound<'py, PyAny>>> {
        if matches!(self.shape, Shape::Vector { .. }) {
            self.columns[0].python_child(index, budget, &self.numpy)
        } else {
            Ok(None)
        }
    }
    fn drain_chunks(
        &mut self,
        sink: &mut dyn ProviderSink,
        budget: &dyn Checkpoint,
    ) -> PyResult<bool> {
        let Shape::Vector { length } = self.shape else {
            return Ok(false);
        };
        let py = self.owner.py();
        match self.columns.as_mut_slice() {
            [
                Column::Range {
                    native: Some(RangeValues::Compact(range)),
                    ..
                },
            ] if range.length == length => {
                let (_, step) = range.first_and_step();
                const WINDOW: usize = 1024;
                for index in (0..length).step_by(WINDOW) {
                    let chunk = range
                        .get(index)
                        .and_then(|start| {
                            ChunkRef::range(start, step, (length - index).min(WINDOW))
                        })
                        .ok_or_else(|| {
                            invalid(py, "Pandas range left its prepared integer bounds")
                        })?;
                    sink.write_chunk(py, index, chunk, ChunkWork::Uniform(NonZeroUsize::MIN))?;
                }
            }
            [Column::Numpy(source)] => return source.drain_vector(sink, budget, 2),
            [Column::Arrow(source)] => return source.drain_vector(sink, budget, 2),
            [Column::Masked(source)] => return source.drain_chunks(sink, budget),
            _ => return Ok(false),
        }
        Ok(true)
    }

    fn read_cell(
        &mut self,
        row: usize,
        column: usize,
        target: &mut dyn ProviderSink,
        budget: &dyn Checkpoint,
    ) -> PyResult<()> {
        let py = self.owner.py();
        let length = match self.shape {
            Shape::Vector { length } => length,
            Shape::Table { rows, .. } => rows,
            Shape::Record { .. } | Shape::Scalar | Shape::Tensor { .. } => {
                return Err(invalid(
                    py,
                    "Pandas source requires a vector or table shape",
                ));
            }
        };
        if row >= length {
            return Err(errors::builtin_message::<PyIndexError>(
                py,
                "Pandas row is outside its prepared shape",
            ));
        }
        let source = self.columns.get_mut(column).ok_or_else(|| {
            errors::builtin_message::<PyIndexError>(
                py,
                "Pandas column is outside its prepared shape",
            )
        })?;
        target.checkpoint(py, 1)?;
        source.consume(row, target, budget, &self.numpy)
    }
    fn as_source(&mut self) -> &mut dyn PreparedSource<'py> {
        self
    }
}

enum Column<'py> {
    Numpy(NumpySource<'py>),
    Arrow(arrow::Prepared<'py>),
    Masked(Masked<'py>),
    String {
        data: NumpySource<'py>,
        length: usize,
    },
    Range {
        owner: Bound<'py, PyAny>,
        length: usize,
        native: Option<RangeValues>,
    },
    Categorical(Box<Category<'py>>),
    Time {
        ticks: NumpySource<'py>,
        length: usize,
        offset: Box<OffsetSource<'py>>,
    },
}

enum RangeValues {
    Compact(NativeIntegers),
    Wide { start: i128, step: i128 },
}

impl RangeValues {
    fn new(start: i128, step: i128, length: usize) -> Self {
        if let (Ok(start), Ok(step)) = (i64::try_from(start), i64::try_from(step))
            && let Some(range) = NativeIntegers::new(start, step, length)
        {
            return Self::Compact(range);
        }
        Self::Wide { start, step }
    }
}

impl Column<'_> {
    fn length(&self) -> PyResult<usize> {
        match self {
            Self::Numpy(source) => require_vector(source),
            Self::Arrow(source) => match source.shape() {
                Shape::Vector { length } => Ok(length),
                _ => Err(invalid(
                    source.owner().py(),
                    "Pandas Arrow column must be one-dimensional",
                )),
            },
            Self::Masked(source) => Ok(source.length),
            Self::String { length, .. } => Ok(*length),
            Self::Categorical(source) => Ok(source.length),
            Self::Range { length, .. } | Self::Time { length, .. } => Ok(*length),
        }
    }

    fn check_schema(&self, target: &mut dyn ProviderSink) -> PyResult<()> {
        match self {
            Self::Numpy(source) | Self::String { data: source, .. } => source.check_schema(target),
            Self::Arrow(source) => source.check_schema(target),
            Self::Time { ticks, .. } => ticks.check_schema(target),
            Self::Categorical(source) => {
                if let Some(schema) = source.declared {
                    target.schema(source.categories.py(), schema)?;
                }
                Ok(())
            }
            _ => Ok(()),
        }
    }

    fn consume(
        &mut self,
        row: usize,
        target: &mut dyn ProviderSink,
        budget: &dyn Checkpoint,
        api: &NumpyArrayApi,
    ) -> PyResult<()> {
        match self {
            Self::Numpy(source) => source.read_cell(row, 0, target, budget),
            Self::Arrow(source) => source.read_cell(row, 0, target, budget),
            Self::Masked(source) => source.consume(row, target, budget),
            Self::String { data, .. } => {
                let py = data.owner().py();
                let value = data.object_child(row, 0, budget)?.ok_or_else(|| {
                    invalid(py, "Pandas string storage must expose actual object slots")
                })?;
                if value.is_none()
                    || value
                        .cast::<pyo3::types::PyFloat>()
                        .is_ok_and(|number| number.value().is_nan())
                {
                    target.scalar(py, ScalarRef::Null)
                } else {
                    target.python(&value, None)
                }
            }
            Self::Range { owner, native, .. } => {
                if let Some(RangeValues::Compact(range)) = native
                    && let Some(number) = range.get(row)
                {
                    return target.signed(owner.py(), number);
                }
                if let Some(RangeValues::Wide { start, step }) = native
                    && let Some(value) = (row as i128)
                        .checked_mul(*step)
                        .and_then(|delta| delta.checked_add(*start))
                {
                    if let Ok(value) = i64::try_from(value) {
                        return target.scalar(owner.py(), ScalarRef::Signed(value));
                    }
                    if let Ok(value) = u64::try_from(value) {
                        return target.scalar(owner.py(), ScalarRef::Unsigned(value));
                    }
                }
                let value = control::callback(owner.py(), Some(budget), || {
                    owner.get_item(crate::py_util::python_index(owner.py(), row)?)
                })?;
                target.python(&value, None)
            }
            Self::Categorical(source) => source.consume(row, target, budget, api),
            Self::Time { ticks, offset, .. } => {
                let py = ticks.owner().py();
                match ticks.temporal_at(row, budget)? {
                    ScalarRef::Null => target.scalar(py, ScalarRef::Null),
                    ScalarRef::Ticks {
                        value,
                        unit,
                        multiplier,
                        kind: sqlaero_transcode::temporal::TimeKind::DateTime,
                    } => {
                        let offset_micros = if target.needs_local_offsets() {
                            Some(offset.read(value, unit, multiplier, budget)?)
                        } else {
                            None
                        };
                        target.scalar(
                            py,
                            ScalarRef::UtcTicks {
                                value,
                                unit,
                                multiplier,
                                offset_micros,
                            },
                        )
                    }
                    _ => Err(invalid(
                        py,
                        "aware Pandas array must retain actual datetime ticks",
                    )),
                }
            }
        }
    }
}

impl<'py> Column<'py> {
    /// Acquire only the current row's owned facts before any target output.
    /// Native variable-width sources remain retained projections; numeric and
    /// Object storage is copied/owned before a later source protocol can run.
    fn capture(&mut self, row: usize, budget: &dyn Checkpoint) -> PyResult<multi::Leaf<'py>> {
        match self {
            Self::Numpy(data) => {
                if data.is_object() {
                    return data
                        .object_child(row, 0, budget)?
                        .map(multi::Leaf::Python)
                        .ok_or_else(|| {
                            invalid(
                                data.owner().py(),
                                "MultiIndex Object label has no actual owning reference",
                            )
                        });
                }
                Ok(data
                    .scalar_at(row, 0, budget)?
                    .map_or(multi::Leaf::Deferred(row), multi::Leaf::Native))
            }
            Self::String { data, .. } => {
                let value = data.object_child(row, 0, budget)?.ok_or_else(|| {
                    invalid(
                        data.owner().py(),
                        "Pandas string label has no actual owning reference",
                    )
                })?;
                if value.is_none()
                    || value
                        .cast::<pyo3::types::PyFloat>()
                        .is_ok_and(|number| number.value().is_nan())
                {
                    Ok(multi::Leaf::Native(RowValue::MISSING))
                } else {
                    Ok(multi::Leaf::Python(value))
                }
            }
            Self::Masked(source) => {
                source.state.validate(budget)?;
                let missing = source.mask.missing(row, 0, budget)?;
                source.state.validate(budget)?;
                if missing {
                    source.data.validate_layout(budget)?;
                    Ok(multi::Leaf::Native(RowValue::MISSING))
                } else {
                    Ok(source
                        .data
                        .scalar_at(row, 0, budget)?
                        .map_or(multi::Leaf::Deferred(row), multi::Leaf::Native))
                }
            }
            _ => Ok(multi::Leaf::Deferred(row)),
        }
    }

    fn python_child(
        &mut self,
        row: usize,
        budget: &dyn Checkpoint,
        api: &NumpyArrayApi,
    ) -> PyResult<Option<Bound<'py, PyAny>>> {
        match self {
            Self::Numpy(source) => source.object_child(row, 0, budget),
            Self::Categorical(source) => source.python_child(row, budget, api),
            _ => Ok(None),
        }
    }
}

/// Only a local-representation target asks for this source protocol. Exact
/// immutable datetime.timezone offsets are constant; other zones resolve each
/// actual instant, including DST. No timezone rules or results cross calls.
struct OffsetSource<'py> {
    dtype: Bound<'py, PyAny>,
    catalog: Bound<'py, SourceTypes>,
    zone: Option<Bound<'py, PyAny>>,
    fixed: Option<i128>,
}

impl OffsetSource<'_> {
    fn read(
        &mut self,
        ticks: i64,
        unit: TimeUnit,
        multiplier: u64,
        budget: &dyn Checkpoint,
    ) -> PyResult<i128> {
        if let Some(offset) = self.fixed {
            return Ok(offset);
        }
        let py = self.dtype.py();
        if self.zone.is_none() {
            self.zone = Some(control::callback(py, Some(budget), || {
                errors::attribute(&self.dtype, c"tz")
            })?);
        }
        let zone = self
            .zone
            .as_ref()
            .ok_or_else(|| invalid(py, "aware Pandas source has no timezone owner"))?;
        let api = &self.catalog.get().offset_api;
        let fixed = zone.get_type().is(api.timezone.bind(py));
        let offset = if fixed {
            let offset =
                control::callback(py, Some(budget), || errors::attribute(zone, c"utcoffset"))?;
            control::callback(py, Some(budget), || offset.call1((py.None(),)))?
        } else {
            let unit = match unit {
                TimeUnit::Second => b"s".as_slice(),
                TimeUnit::Millisecond => b"ms".as_slice(),
                TimeUnit::Microsecond => b"us".as_slice(),
                TimeUnit::Nanosecond => b"ns".as_slice(),
                _ => {
                    return Err(invalid(
                        py,
                        "Pandas timezone resolution requires a supported actual fixed unit",
                    ));
                }
            };
            let ticks = i128::from(ticks)
                .checked_mul(i128::from(multiplier))
                .and_then(|n| i64::try_from(n).ok())
                .ok_or_else(|| {
                    invalid(py, "Pandas timezone scalar exceeds its source tick range")
                })?;
            let ticks = crate::py_util::int_i64(py, ticks)?.into_any();
            let keywords = crate::py_util::dict_new(py)?;
            keywords.set_item(
                pyo3::types::PyString::from_bytes(py, b"unit")?,
                pyo3::types::PyString::from_bytes(py, unit)?,
            )?;
            keywords.set_item(pyo3::types::PyString::from_bytes(py, b"tz")?, zone)?;
            let factory = api.timestamp.bind(py);
            let value = control::callback(py, Some(budget), || {
                factory.call(
                    crate::py_util::tuple_from_ready(py, [ticks])?,
                    Some(&keywords),
                )
            })?;
            let method = api.utc_offset.bind(py);
            control::callback(py, Some(budget), || method.call1((value,)))?
        };
        if offset.is_none() {
            return Err(invalid(
                py,
                "aware Pandas source returned no actual UTC offset",
            ));
        }
        let micros = crate::input::delta(offset.cast::<pyo3::types::PyDelta>()?);
        if micros.unsigned_abs() >= 86_400_000_000 {
            return Err(invalid(
                py,
                "Pandas UTC offset must be strictly within one day",
            ));
        }
        if fixed {
            self.fixed = Some(micros);
        }
        Ok(micros)
    }
}

/// One category column owns its codes, label owner and optional standard
/// storage reader. No encoded label answers or raw Object slots are cached.
struct Category<'py> {
    codes: NumpySource<'py>,
    categories: Bound<'py, PyAny>,
    labels: usize,
    length: usize,
    map: crate::input::source::PrepareMap,
    catalog: Py<SourceTypes>,
    declared: Option<Schema>,
    native: Option<Box<Column<'py>>>,
    text_identity: Option<DictionaryId>,
}

impl<'py> Category<'py> {
    fn code(&mut self, row: usize, budget: &dyn Checkpoint) -> PyResult<Option<usize>> {
        let py = self.categories.py();
        let code = self.codes.signed_at(row, budget)?;
        if code == -1 {
            return Ok(None);
        }
        let code = usize::try_from(code)
            .ok()
            .filter(|code| *code < self.labels)
            .ok_or_else(|| {
                errors::builtin_message::<PyValueError>(
                    py,
                    "Pandas categorical code must be -1 or a valid categories position",
                )
            })?;
        Ok(Some(code))
    }

    fn python_child(
        &mut self,
        row: usize,
        budget: &dyn Checkpoint,
        api: &NumpyArrayApi,
    ) -> PyResult<Option<Bound<'py, PyAny>>> {
        let Some(code) = self.code(row, budget)? else {
            return Ok(None);
        };
        self.prepare_labels(api, budget)?;
        self.native
            .as_mut()
            .ok_or_else(|| {
                invalid(
                    self.categories.py(),
                    "Pandas categorical labels were not prepared",
                )
            })?
            .python_child(code, budget, api)
    }

    fn prepare_labels(&mut self, api: &NumpyArrayApi, budget: &dyn Checkpoint) -> PyResult<()> {
        if self.native.is_some() {
            return Ok(());
        }
        let py = self.categories.py();
        // Retain the single module/interpreter-owned registry; this source has
        // neither a copied type catalog nor an alternative label-value reader.
        let mut source = self.catalog.bind(py).get().index_column(
            self.map,
            &self.categories,
            api,
            budget,
            &self.catalog,
        )?;
        if source.length()? != self.labels {
            return Err(invalid(
                py,
                "Pandas categorical label storage length changed during encoding",
            ));
        }
        if let Column::Arrow(source) = &mut source {
            source.enable_random(budget)?;
            self.text_identity = DictionaryId::new();
        }
        self.native = Some(crate::py_util::boxed(py, source)?);
        Ok(())
    }

    fn consume(
        &mut self,
        row: usize,
        target: &mut dyn ProviderSink,
        budget: &dyn crate::control::Checkpoint,
        api: &NumpyArrayApi,
    ) -> PyResult<()> {
        let py = self.categories.py();
        let Some(code) = self.code(row, budget)? else {
            return target.scalar(py, ScalarRef::Null);
        };
        self.prepare_labels(api, budget)?;
        let source = self
            .native
            .as_mut()
            .ok_or_else(|| invalid(py, "Pandas categorical labels were not prepared"))?;
        if let Some(identity) = self.text_identity
            && let Column::Arrow(source) = source.as_mut()
            && source.read_text_label(code, identity, target, budget)?
        {
            return Ok(());
        }
        source.consume(code, target, budget, api)
    }
}

struct Masked<'py> {
    data: NumpySource<'py>,
    mask: crate::input::numpy::MaskReader<'py>,
    state: crate::input::numpy::MaskState<'py>,
    length: usize,
}

impl Masked<'_> {
    fn drain_chunks(
        &mut self,
        sink: &mut dyn ProviderSink,
        budget: &dyn Checkpoint,
    ) -> PyResult<bool> {
        self.data
            .drain_masked_vector(&mut self.mask, &self.state, sink, budget)
    }

    fn consume(
        &mut self,
        row: usize,
        target: &mut dyn ProviderSink,
        budget: &dyn Checkpoint,
    ) -> PyResult<()> {
        if self.mask.checked_vector_missing(&self.state, row, budget)? {
            self.data.validate_layout(budget)?;
            target.scalar(self.data.owner().py(), ScalarRef::Null)
        } else {
            self.data.read_cell(row, 0, target, budget)
        }
    }
}

fn require_vector(source: &NumpySource<'_>) -> PyResult<usize> {
    match source.shape() {
        Shape::Vector { length } => Ok(length),
        _ => Err(invalid(
            source.owner().py(),
            "Pandas storage must be one-dimensional",
        )),
    }
}
fn numpy_source<'py>(
    api: &NumpyArrayApi,
    value: &Bound<'py, PyAny>,
    budget: &dyn crate::control::Checkpoint,
    expected: usize,
) -> PyResult<NumpySource<'py>> {
    let source = api.prepare(value, budget)?.ok_or_else(|| {
        invalid(
            value.py(),
            "Pandas public storage conversion must return an exact NumPy ndarray",
        )
    })?;
    if require_vector(&source)? != expected {
        return Err(invalid(
            value.py(),
            "Pandas converted storage length differs from its prepared source",
        ));
    }
    Ok(source)
}

fn native_integer(value: &Bound<'_, PyAny>) -> PyResult<Option<i128>> {
    match value.extract::<i128>() {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.is_instance_of::<PyOverflowError>(value.py()) => Ok(None),
        Err(error) => Err(error),
    }
}

fn invalid(py: Python<'_>, message: &str) -> PyErr {
    errors::builtin_message::<PyTypeError>(py, message)
}
fn column_error(py: Python<'_>, error: PyErr, column: usize) -> PyErr {
    let mut message = String::new();
    if message.try_reserve(96).is_ok()
        && write!(
            &mut message,
            "DataFrame column[{column}] preparation failed"
        )
        .is_ok()
    {
        errors::note(py, &error, message);
    }
    error
}
