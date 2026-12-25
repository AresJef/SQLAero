//! One-shot C stream delivery. Only the reader may finalize a handover.
#![deny(unsafe_code)]
use super::{Code, ColumnarPlan, accounting::ChargeToken, builder::Built};
use crate::{
    control::{self, Checkpoint},
    errors,
    providers::{ColumnarProvider, PandasOutputApi, PolarsOutputApi, PyArrowOutputApi},
    py_util,
};
use arrow_array::{RecordBatch, RecordBatchIterator, ffi_stream::FFI_ArrowArrayStream};
use arrow_schema::SchemaRef;
use pyo3::{
    prelude::*,
    types::{PyCapsule, PyString, PyWeakrefMethods, PyWeakrefReference},
};
use std::sync::{Arc, Mutex};

/// Initialize internal types without publishing them on the module.
pub(crate) fn prewarm(py: Python<'_>) -> PyResult<()> {
    crate::class_type::<PolarsWatch>(py)?;
    crate::class_type::<_ArrowStreamExport>(py)?;
    Ok(())
}

#[pyclass(frozen)]
pub(super) struct _ArrowStreamExport(pub(super) Mutex<Option<(SchemaRef, Vec<RecordBatch>)>>);
#[pymethods]
impl _ArrowStreamExport {
    #[pyo3(signature = (requested_schema = None))]
    pub(super) fn __arrow_c_stream__<'py>(
        &self,
        py: Python<'py>,
        requested_schema: Option<Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyCapsule>> {
        let _ = requested_schema;
        let stream = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
        let (schema, batches) = stream.ok_or_else(|| {
            errors::client(py, Code::SessionState, "Arrow stream already consumed")
        })?;
        let reader = RecordBatchIterator::new(batches.into_iter().map(Ok), schema);
        let stream = FFI_ArrowArrayStream::new(py_util::boxed(py, reader)?);
        py_util::capsule_from_value(py, stream, c"arrow_array_stream")
    }
}
pub(crate) enum ColumnarTarget<'a> {
    Arrow(&'a PyArrowOutputApi),
    Pandas(&'a PandasOutputApi),
    Polars(&'a PolarsOutputApi),
}
struct PolarsRegistration {
    reference: Py<PyWeakrefReference>,
    _copies: Vec<Arc<ChargeToken>>,
}

#[pyclass(frozen)]
pub(super) struct PolarsWatch(Mutex<Option<PolarsRegistration>>);

impl PolarsWatch {
    fn detach(&self, dead: Option<&Bound<'_, PyWeakrefReference>>) {
        // The callback is accessible via weakref.__callback__. Only accept a
        // death notification for our own reference, or an explicit commit.
        let registration = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take_if(|entry| dead.is_none_or(|reference| entry.reference.is(reference)));
        // Release Python ownership outside the lock.
        drop(registration);
    }
}

#[pymethods]
impl PolarsWatch {
    fn __call__(&self, reference: &Bound<'_, PyWeakrefReference>) {
        if reference.upgrade().is_none() {
            self.detach(Some(reference));
        }
    }
}

pub(super) fn watch_polars<'py>(
    frame: &Bound<'py, PyAny>,
    copies: Vec<Arc<ChargeToken>>,
) -> PyResult<Bound<'py, PolarsWatch>> {
    let py = frame.py();
    let watch = crate::py_util::bound_new(py, PolarsWatch(Mutex::new(None)))?;
    let reference = PyWeakrefReference::new_with(frame, &watch)?;
    // CPython does not retain weakrefs. Keep this registration alive through
    // its callback, never the frame. Commit or referent death breaks the link
    // without a Python registry or a fallible call after reader commit.
    *watch
        .get()
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(PolarsRegistration {
        reference: reference.unbind(),
        _copies: copies,
    });
    Ok(watch)
}

pub(crate) struct ColumnarOutput {
    object: Py<PyAny>,
    watch: Option<Py<PolarsWatch>>,
    charges: Vec<Arc<ChargeToken>>,
    pub(crate) row_count: usize,
}
impl ColumnarOutput {
    pub(crate) fn has_class(&self, py: Python<'_>, class: &Py<pyo3::types::PyType>) -> bool {
        self.object.bind(py).get_type().is(class)
    }
    /// Call only after atomic read-position commit. Dropping without committing
    /// leaves every retained buffer charged until its final owner is gone.
    pub(crate) fn into_committed(self, py: Python<'_>) -> Bound<'_, PyAny> {
        for token in self.charges {
            token.release_on_handover();
        }
        if let Some(watch) = self.watch {
            watch.get().detach(None);
        }
        self.object.into_bound(py)
    }
}

pub(super) fn read_all<'py>(reader: &Bound<'py, PyAny>) -> PyResult<Bound<'py, PyAny>> {
    errors::attribute(reader, c"read_all")?.call0()
}

pub(super) fn export(
    py: Python<'_>,
    plan: &ColumnarPlan,
    built: Built,
    target: ColumnarTarget<'_>,
    control: Option<&dyn Checkpoint>,
) -> PyResult<ColumnarOutput> {
    let Built {
        batches,
        mut charges,
        row_count,
        descriptors: _descriptors,
        copies,
    } = built;
    charges
        .try_reserve(copies.len())
        .map_err(|_| errors::memory_error(py))?;
    charges.extend(copies.iter().cloned());
    let mut watch = None;
    let export = crate::py_util::bound_new(
        py,
        _ArrowStreamExport(Mutex::new(Some((plan.schema.clone(), batches)))),
    )?;
    let object = control::callback(py, control, || match (plan.target, &target) {
        (ColumnarProvider::Arrow, ColumnarTarget::Arrow(api)) => {
            let reader = api.from_stream.bind(py).call1((export,))?;
            read_all(&reader)
        }
        (ColumnarProvider::Pandas, ColumnarTarget::Pandas(api)) => {
            let table = read_all(&api.from_stream.bind(py).call1((export,))?)?;
            control::checkpoint(py, control)?;
            let kwargs = py_util::dict_new(py)?;
            kwargs.set_item(
                PyString::from_bytes(py, b"types_mapper")?,
                api.arrow_dtype.bind(py),
            )?;
            for (key, value) in [
                (b"ignore_metadata".as_slice(), true),
                (b"split_blocks", true),
                (b"zero_copy_only", true),
                (b"use_threads", false),
            ] {
                kwargs.set_item(
                    PyString::from_bytes(py, key)?,
                    py_util::bool_obj(py, value)?,
                )?;
            }
            errors::attribute(&table, c"to_pandas")?.call((), Some(&kwargs))
        }
        (ColumnarProvider::Polars, ColumnarTarget::Polars(api)) => {
            // Until the constructor returns a frame, only the stack can
            // cover the conversion peak. Register before callback's trailing
            // checkpoint or any validation that could retain a traceback.
            let frame = api.data_frame.bind(py).call1((export,))?;
            if !copies.is_empty() {
                watch = Some(watch_polars(&frame, copies)?.unbind());
            }
            Ok(frame)
        }
        _ => Err(errors::client(
            py,
            Code::SessionState,
            "columnar target differs from frozen schema",
        )),
    })?;
    if errors::attribute(&object, c"shape")?.extract::<(usize, usize)>()?
        != (row_count, plan.kinds.len())
    {
        return Err(errors::client(
            py,
            Code::InternalState,
            "unexpected columnar result shape",
        ));
    }
    control::checkpoint(py, control)?;
    validate_schema(&object, plan, row_count, &target, control)?;
    control::checkpoint(py, control)?;
    Ok(ColumnarOutput {
        object: object.unbind(),
        watch,
        charges,
        row_count,
    })
}

// Arrow Type::type ids are public PyArrow DataType.id values. Compare the
// physical type and all parameters used by the frozen SQL result schema.
fn matches_dtype(
    dtype: &Bound<'_, PyAny>,
    expected: &arrow_schema::DataType,
    polars: bool,
) -> PyResult<bool> {
    use arrow_schema::DataType as D;
    use errors::attribute as attr;
    let (arrow_id, base) = match expected {
        D::Null => (0, "Null"),
        D::UInt8 => (2, "UInt8"),
        D::Int8 => (3, "Int8"),
        D::UInt16 => (4, "UInt16"),
        D::Int16 => (5, "Int16"),
        D::UInt32 => (6, "UInt32"),
        D::Int32 => (7, "Int32"),
        D::UInt64 => (8, "UInt64"),
        D::Int64 => (9, "Int64"),
        D::Float32 => (11, "Float32"),
        D::Float64 => (12, "Float64"),
        D::Utf8 => (13, "String"),
        D::Binary => (14, "Binary"),
        D::Date32 => (16, "Date"),
        D::Timestamp(..) => (18, "Datetime"),
        D::Time64(_) => (20, "Time"),
        D::Duration(_) => (33, "Duration"),
        D::Decimal128(..) => (23, "Decimal"),
        D::Decimal256(..) => (24, "Decimal"),
        D::List(_) => (25, "List"),
        D::Struct(_) => (26, "Struct"),
        _ => return Ok(false),
    };
    if polars {
        let ty = attr(dtype, c"base_type")?.call0()?;
        if attr(&ty, c"__name__")?.cast::<PyString>()?.to_str()? != base {
            return Ok(false);
        }
    } else if attr(dtype, c"id")?.extract::<i32>()? != arrow_id {
        return Ok(false);
    }
    match expected {
        D::Decimal128(p, s) | D::Decimal256(p, s) => {
            Ok(attr(dtype, c"precision")?.extract::<u8>()? == *p
                && attr(dtype, c"scale")?.extract::<i8>()? == *s)
        }
        D::Time64(_) if polars => Ok(true),
        D::Timestamp(..) | D::Time64(_) | D::Duration(_) => {
            if matches!(expected, D::Timestamp(..))
                && !attr(dtype, if polars { c"time_zone" } else { c"tz" })?.is_none()
            {
                return Ok(false);
            }
            Ok(attr(dtype, if polars { c"time_unit" } else { c"unit" })?
                .cast::<PyString>()?
                .to_str()?
                == "us")
        }
        D::List(field) => {
            let child = if polars {
                attr(dtype, c"inner")?
            } else {
                let child = attr(dtype, c"value_field")?;
                if attr(&child, c"nullable")?.extract::<bool>()? {
                    return Ok(false);
                }
                attr(&child, c"type")?
            };
            matches_dtype(&child, field.data_type(), polars)
        }
        D::Struct(fields) => {
            let children = if polars {
                attr(dtype, c"fields")?
            } else {
                dtype.clone()
            };
            if children.len()? != fields.len() {
                return Ok(false);
            }
            for (i, field) in fields.iter().enumerate() {
                let child = children.get_item(py_util::int_usize(dtype.py(), i)?)?;
                if attr(&child, c"name")?.cast::<PyString>()?.to_str()? != field.name()
                    || (!polars && attr(&child, c"nullable")?.extract::<bool>()?)
                    || !matches_dtype(
                        &attr(&child, if polars { c"dtype" } else { c"type" })?,
                        field.data_type(),
                        polars,
                    )?
                {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        _ => Ok(true),
    }
}

fn validate_schema(
    object: &Bound<'_, PyAny>,
    plan: &ColumnarPlan,
    count: usize,
    target: &ColumnarTarget<'_>,
    control: Option<&dyn Checkpoint>,
) -> PyResult<()> {
    use errors::attribute as attr;
    let py = object.py();
    let bad = || errors::internal_state(py, "Columnar consumer changed the frozen schema or index");
    let names = attr(
        object,
        if plan.target == ColumnarProvider::Arrow {
            c"column_names"
        } else {
            c"columns"
        },
    )?;
    let types = match target {
        ColumnarTarget::Arrow(_) => attr(&attr(object, c"schema")?, c"types")?,
        ColumnarTarget::Polars(_) => attr(object, c"dtypes")?,
        ColumnarTarget::Pandas(_) => {
            let index = attr(object, c"index")?;
            if attr(&index.get_type(), c"__name__")?
                .cast::<PyString>()?
                .to_str()?
                != "RangeIndex"
                || attr(&index, c"start")?.extract::<usize>()? != 0
                || attr(&index, c"stop")?.extract::<usize>()? != count
                || attr(&index, c"step")?.extract::<usize>()? != 1
            {
                return Err(bad());
            }
            attr(&attr(object, c"dtypes")?, c"iloc")?
        }
    };
    for (i, field) in plan.schema.fields().iter().enumerate() {
        if i.is_multiple_of(64) {
            control::checkpoint(py, control)?;
        }
        let index = py_util::int_usize(py, i)?;
        let dtype = types.get_item(&index)?;
        let dtype = if let ColumnarTarget::Pandas(api) = target {
            if !dtype.get_type().is(&api.arrow_dtype) {
                return Err(bad());
            }
            attr(&dtype, c"pyarrow_dtype")?
        } else {
            dtype
        };
        if names.get_item(index)?.cast::<PyString>()?.to_str()? != field.name()
            || !matches_dtype(
                &dtype,
                field.data_type(),
                plan.target == ColumnarProvider::Polars,
            )?
        {
            return Err(bad());
        }
    }
    Ok(())
}

#[cfg(test)]
#[test]
fn r1_cold_export_oom() -> PyResult<()> {
    Python::initialize();
    if Python::attach(crate::providers::skip_missing_pyarrow_na)? {
        return Ok(());
    }
    crate::in_fresh_process(["bridge"], |_| check_cold_export_oom())
}

#[cfg(test)]
fn check_cold_export_oom() -> PyResult<()> {
    use super::{RowSlice, builder};
    use sqlaero_core::{
        charset::output::OutputCodec,
        protocol::CapabilityFlags,
        result::{
            decode::Options,
            text::{Receiver, Response},
        },
    };
    Python::attach(|py| {
        let api = crate::errors::output_capability(py, crate::providers::load_pyarrow_output(py))?;
        let mut receiver = Receiver::isolated(
            CapabilityFlags::CLIENT_PROTOCOL_41 | CapabilityFlags::CLIENT_DEPRECATE_EOF,
            1 << 20,
        )
        .unwrap();
        for packet in [
            b"\x01".as_slice(),
            b"\x03def\0\0\0\x01x\0\x0c?\0\xff\0\0\0\xfc\0\0\0\0\0",
            b"\x01A",
        ] {
            receiver.push(packet).unwrap();
        }
        let Some(Response::Rows(rows)) = receiver.push(b"\xfe\0\0\x02\0\0\0").unwrap() else {
            panic!("missing rows")
        };
        let snapshot = crate::metadata::Snapshot::new(
            py,
            Some(rows.columns.clone()),
            OutputCodec::utf8(),
            true,
        )?;
        let plan = ColumnarPlan::freeze(
            py,
            &snapshot,
            &rows.columns,
            Options::default(),
            ColumnarProvider::Arrow,
        )?;
        let scope = rows.scope();
        let base = scope.used();
        let build = || {
            builder::build(
                py,
                &plan,
                &[RowSlice {
                    batch: &rows,
                    range: 0..1,
                    first_row: 0,
                }],
                scope,
                None,
            )
        };
        let built = build()?;
        let probe = crate::providers::AllocationProbe::new(py)?;
        let (result, ignored) = probe.run(0, || {
            export(py, &plan, built, ColumnarTarget::Arrow(&api), None)
        })?;
        let err = result.err().unwrap();
        assert!(
            !ignored && err.is_instance_of::<pyo3::exceptions::PyMemoryError>(py),
            "{err:?}"
        );
        assert_eq!(scope.used(), base);
        let table =
            export(py, &plan, build()?, ColumnarTarget::Arrow(&api), None)?.into_committed(py);
        assert_eq!(
            table
                .get_item(0)?
                .call_method0("to_pylist")?
                .extract::<Vec<Vec<u8>>>()?,
            [b"A"]
        );
        assert_eq!(scope.used(), base);
        Ok(())
    })
}
