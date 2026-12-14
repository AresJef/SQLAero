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
use pyo3::{prelude::*, types::PyCapsule};
use std::sync::{Arc, Mutex};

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
        let (schema, batches) = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take()
            .ok_or_else(|| {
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
pub(crate) struct ColumnarOutput {
    object: Py<PyAny>,
    charges: Vec<Arc<ChargeToken>>,
    pub(crate) row_count: usize,
}
impl ColumnarOutput {
    /// Call only after atomic read-position commit. Dropping without committing
    /// leaves every retained buffer charged until its final owner is gone.
    pub(crate) fn into_committed(self, py: Python<'_>) -> Bound<'_, PyAny> {
        for token in self.charges {
            token.release_on_handover();
        }
        self.object.into_bound(py)
    }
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
        charges,
        row_count,
        bridge_charges: _bridge,
    } = built;
    let export = Bound::new(
        py,
        _ArrowStreamExport(Mutex::new(Some((plan.schema.clone(), batches)))),
    )?;
    let object = control::callback(py, control, || match (plan.target, target) {
        (ColumnarProvider::Arrow, ColumnarTarget::Arrow(api)) => api
            .from_stream
            .bind(py)
            .call1((export,))?
            .call_method0("read_all"),
        (ColumnarProvider::Pandas, ColumnarTarget::Pandas(api)) => {
            let table = api
                .from_stream
                .bind(py)
                .call1((export,))?
                .call_method0("read_all")?;
            control::checkpoint(py, control)?;
            let kwargs = py_util::dict_new(py)?;
            kwargs.set_item("types_mapper", api.arrow_dtype.bind(py))?;
            kwargs.set_item("ignore_metadata", true)?;
            kwargs.set_item("split_blocks", true)?;
            kwargs.set_item("zero_copy_only", true)?;
            kwargs.set_item("use_threads", false)?;
            table.call_method("to_pandas", (), Some(&kwargs))
        }
        (ColumnarProvider::Polars, ColumnarTarget::Polars(api)) => {
            api.data_frame.bind(py).call1((export,))
        }
        _ => Err(errors::client(
            py,
            Code::SessionState,
            "columnar target differs from frozen schema",
        )),
    })?;
    if object.getattr("shape")?.extract::<(usize, usize)>()? != (row_count, plan.kinds.len()) {
        return Err(errors::client(
            py,
            Code::InternalState,
            "unexpected columnar result shape",
        ));
    }
    control::checkpoint(py, control)?;
    Ok(ColumnarOutput {
        object: object.unbind(),
        charges,
        row_count,
    })
}
