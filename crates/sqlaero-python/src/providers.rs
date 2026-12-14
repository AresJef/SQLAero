//! Interpreter-local optional package probes and execution-owned output APIs.

#![deny(unsafe_code)]
#![cfg_attr(
    not(test),
    expect(
        dead_code,
        reason = "Wave 2 and 3 wire the output snapshots and selector into execution."
    )
)]

use crate::py_util::{generic_flag, public_imports};
pub(crate) use crate::py_util::{module_dict, provider_key};
use pyo3::class::{PyTraverseError, PyVisit};
use pyo3::exceptions::{PyAttributeError, PyModuleNotFoundError, PyNotImplementedError};
use pyo3::prelude::*;
use pyo3::types::{PyBool, PyDict, PyString, PyType};

/// Read import readiness without invoking a module's lazy attribute hook.
pub(crate) struct ImportKeys {
    modules: Py<PyString>,
    pub(crate) spec: Py<PyString>,
    initializing: Py<PyString>,
}

impl ImportKeys {
    pub(crate) fn new(py: Python<'_>) -> PyResult<Self> {
        Ok(Self {
            modules: provider_key(py, b"modules")?,
            spec: provider_key(py, b"__spec__")?,
            initializing: provider_key(py, b"_initializing")?,
        })
    }

    pub(crate) fn clone_ref(&self, py: Python<'_>) -> Self {
        Self {
            modules: self.modules.clone_ref(py),
            spec: self.spec.clone_ref(py),
            initializing: self.initializing.clone_ref(py),
        }
    }

    #[inline]
    pub(crate) fn public_imports(&self, modules: &Bound<'_, PyDict>) -> PyResult<bool> {
        public_imports(&self.modules, modules)
    }

    #[inline]
    pub(crate) fn initializing(&self, module: &Bound<'_, PyModule>) -> PyResult<bool> {
        let py = module.py();
        let Some(spec) = module.dict().get_item(self.spec.bind(py))? else {
            return Ok(false);
        };
        self.spec_initializing(&spec)
    }

    #[inline]
    pub(crate) fn spec_initializing(&self, spec: &Bound<'_, PyAny>) -> PyResult<bool> {
        let py = spec.py();
        if spec.is_none() {
            return Ok(false);
        }
        match generic_flag(&self.initializing, spec) {
            Ok(value) => Ok(value.is(PyBool::new(py, true))),
            Err(error) if error.is_instance_of::<PyAttributeError>(py) => Ok(false),
            Err(error) => Err(error),
        }
    }
}

pub(crate) fn loaded_module<'py>(
    modules: &Bound<'py, PyDict>,
    name: &Bound<'py, PyString>,
) -> PyResult<Option<Bound<'py, PyModule>>> {
    Ok(modules
        .get_item(name)?
        .and_then(|value| value.cast_into::<PyModule>().ok()))
}

/// Exact public class selected from the current interpreter's module table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ColumnarProvider {
    Arrow,
    Pandas,
    Polars,
}

/// Look only at completed modules and their dictionaries. In particular, a
/// missing lazy export must never cause an import or call a module hook.
pub(crate) fn match_columnar_selector(
    py: Python<'_>,
    selector: &Bound<'_, PyAny>,
) -> PyResult<Option<ColumnarProvider>> {
    if !selector.is_instance_of::<PyType>() {
        return Ok(None);
    }
    let keys = ImportKeys::new(py)?;
    let modules = module_dict(py);
    if !keys.public_imports(&modules)? {
        return Ok(None);
    }
    let mut matched = None;
    for (package, export, provider) in [
        ("pyarrow", "Table", ColumnarProvider::Arrow),
        ("pandas", "DataFrame", ColumnarProvider::Pandas),
        ("polars", "DataFrame", ColumnarProvider::Polars),
    ] {
        let name = provider_key(py, package.as_bytes())?;
        let Some(module) = loaded_module(&modules, name.bind(py))? else {
            continue;
        };
        if !module
            .dict()
            .get_item(export)?
            .is_some_and(|class| selector.is(class))
        {
            continue;
        }
        if matched.is_some() || keys.initializing(&module)? {
            return Ok(None);
        }
        matched = Some((provider, name, module, export));
    }
    let Some((provider, name, module, export)) = matched else {
        return Ok(None);
    };
    // A spec descriptor can execute Python. Recheck the identity after it ran.
    let current = keys.public_imports(&modules)?
        && modules
            .get_item(name.bind(py))?
            .is_some_and(|value| value.is(&module))
        && module
            .dict()
            .get_item(export)?
            .is_some_and(|value| selector.is(value));
    Ok(current.then_some(provider))
}

/// Every field is an owned Python reference. Keep cloning and GC traversal
/// tied to the same field list when a downstream consumer needs another API.
macro_rules! snapshot {
    ($name:ident { $($field:ident: $ty:ty),+ $(,)? }) => {
        pub(crate) struct $name {
            $(pub(crate) $field: Py<$ty>,)+
        }

        impl $name {
            pub(crate) fn clone_ref(&self, py: Python<'_>) -> Self {
                Self { $($field: self.$field.clone_ref(py),)+ }
            }

            pub(crate) fn traverse(&self, visit: &PyVisit<'_>) -> Result<(), PyTraverseError> {
                $(visit.call(&self.$field)?;)+
                Ok(())
            }
        }
    };
}

snapshot!(PyArrowOutputApi { from_stream: PyAny });
snapshot!(PandasOutputApi {
    arrow_dtype: PyType,
    from_stream: PyAny
});
snapshot!(PolarsOutputApi { data_frame: PyType });
snapshot!(NumpyVectorApi {
    frombuffer: PyAny,
    dtype: PyAny
});

/// Only translate absence of the requested package. A broken installation
/// can raise ModuleNotFoundError for an unrelated dependency during import.
fn package<'py>(
    py: Python<'py>,
    name: &'static str,
    extra: &'static str,
) -> PyResult<Bound<'py, PyModule>> {
    let module = match py.import(name) {
        Ok(module) => module,
        Err(err) if err.is_instance_of::<PyModuleNotFoundError>(py) => {
            let missing = err.value(py).getattr("name")?;
            let Ok(missing) = missing.cast::<PyString>() else {
                return Err(err);
            };
            let missing = missing.to_str()?;
            if missing != name && !(extra == "pandas" && missing == "pyarrow") {
                return Err(err);
            }
            let error = crate::errors::builtin_format::<PyModuleNotFoundError>(
                py,
                format_args!(
                    "Missing optional package '{missing}'. Run pip install 'sqlaero[{extra}]'."
                ),
            );
            error.value(py).setattr("name", missing)?;
            return Err(error);
        }
        Err(err) => return Err(err),
    };
    let keys = ImportKeys::new(py)?;
    let modules = module_dict(py);
    // An import hook can return an arbitrary object, and PyO3's import
    // boundary casts it unchecked. Validate it before accessing module data.
    if !module.as_any().is_instance_of::<PyModule>()
        || keys.initializing(&module)?
        || !keys.public_imports(&modules)?
        || !modules
            .get_item(name)?
            .is_some_and(|current| current.is(&module))
    {
        return Err(pyo3::exceptions::PyImportError::new_err(
            "Optional package changed or is still initializing",
        ));
    }
    Ok(module)
}

/// A missing capability is distinct from import and provider execution errors.
/// The output boundary can map these two arguments to OutputUnsupported.
fn unsupported(package: &'static str, required_api: &'static str) -> PyErr {
    let path = match (package, required_api) {
        ("pyarrow", "from_stream") => "RecordBatchReader.from_stream",
        _ => required_api,
    };
    PyNotImplementedError::new_err((package, path))
}

fn required<'py>(
    owner: &Bound<'py, PyAny>,
    package: &'static str,
    name: &'static str,
) -> PyResult<Bound<'py, PyAny>> {
    match owner.getattr(name) {
        Ok(value) if value.is_callable() => Ok(value),
        Ok(_) => Err(unsupported(package, name)),
        Err(error) if error.is_instance_of::<PyAttributeError>(owner.py()) => {
            Err(unsupported(package, name))
        }
        Err(error) => Err(error),
    }
}

fn from_stream(py: Python<'_>, extra: &'static str) -> PyResult<Py<PyAny>> {
    let arrow = package(py, "pyarrow", extra)?;
    let reader = required(&arrow, "pyarrow", "RecordBatchReader")?;
    Ok(required(&reader, "pyarrow", "from_stream")?.unbind())
}

/// Resolve the stream consumer for this execution.
pub(crate) fn load_pyarrow_output(py: Python<'_>) -> PyResult<PyArrowOutputApi> {
    Ok(PyArrowOutputApi {
        from_stream: from_stream(py, "arrow")?,
    })
}

/// Pandas consumes the same Arrow stream, with its own installation extra.
pub(crate) fn load_pandas_output(py: Python<'_>) -> PyResult<PandasOutputApi> {
    let pandas = package(py, "pandas", "pandas")?;
    let arrow_dtype = required(&pandas, "pandas", "ArrowDtype")?
        .cast_into::<PyType>()
        .map_err(|_| unsupported("pandas", "ArrowDtype"))?;
    Ok(PandasOutputApi {
        arrow_dtype: arrow_dtype.unbind(),
        from_stream: from_stream(py, "pandas")?,
    })
}

/// Polars consumes the native stream without a PyArrow dependency.
pub(crate) fn load_polars_output(py: Python<'_>) -> PyResult<PolarsOutputApi> {
    let polars = package(py, "polars", "polars")?;
    let data_frame = required(&polars, "polars", "DataFrame")?
        .cast_into::<PyType>()
        .map_err(|_| unsupported("polars", "DataFrame"))?;
    Ok(PolarsOutputApi {
        data_frame: data_frame.unbind(),
    })
}

/// Retain both NumPy's buffer constructor and the explicit little-endian dtype.
pub(crate) fn load_numpy_vector(py: Python<'_>) -> PyResult<NumpyVectorApi> {
    let numpy = package(py, "numpy", "vector")?;
    Ok(NumpyVectorApi {
        frombuffer: required(&numpy, "numpy", "frombuffer")?.unbind(),
        dtype: required(&numpy, "numpy", "dtype")?
            .call1(("<f4",))?
            .unbind(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[pyclass]
    struct Owner {
        arrow: PyArrowOutputApi,
        pandas: PandasOutputApi,
        polars: PolarsOutputApi,
        vector: NumpyVectorApi,
    }

    #[pymethods]
    impl Owner {
        fn __traverse__(&self, visit: PyVisit<'_>) -> Result<(), PyTraverseError> {
            self.arrow.traverse(&visit)?;
            self.pandas.traverse(&visit)?;
            self.polars.traverse(&visit)?;
            self.vector.traverse(&visit)
        }
    }

    /// Restore interpreter state on assertion failure as well as success.
    struct Slot<'py> {
        modules: Bound<'py, PyDict>,
        name: &'static str,
        previous: Option<Bound<'py, PyAny>>,
    }

    impl<'py> Slot<'py> {
        fn install(module: &Bound<'py, PyModule>, name: &'static str) -> Self {
            let modules = module_dict(module.py());
            let previous = modules.get_item(name).unwrap();
            modules.set_item(name, module).unwrap();
            Self {
                modules,
                name,
                previous,
            }
        }
    }

    impl Drop for Slot<'_> {
        fn drop(&mut self) {
            if let Some(value) = &self.previous {
                self.modules.set_item(self.name, value).unwrap();
            } else {
                self.modules.del_item(self.name).unwrap();
            }
        }
    }

    #[test]
    fn exact_selectors_and_execution_snapshots_follow_live_exports() {
        Python::initialize();
        Python::attach(|py| {
            let vector = load_numpy_vector(py).unwrap();
            assert_eq!(
                vector
                    .dtype
                    .bind(py)
                    .getattr("str")
                    .unwrap()
                    .extract::<String>()
                    .unwrap(),
                "<f4"
            );
            let arrow = PyModule::new(py, "pyarrow").unwrap();
            let pandas = PyModule::new(py, "pandas").unwrap();
            let polars = PyModule::new(py, "polars").unwrap();
            py.run(
                c"
class Table:
    def __new__(cls):
        raise AssertionError('constructed selector')
class Child(Table): pass
Fake = type('Table', (), {})
class RecordBatchReader:
    from_stream = staticmethod(int)
",
                Some(&arrow.dict()),
                None,
            )
            .unwrap();
            py.run(
                c"
def __getattr__(name):
    raise AssertionError(name)
",
                Some(&polars.dict()),
                None,
            )
            .unwrap();
            let table = arrow.getattr("Table").unwrap();
            pandas.add("ArrowDtype", py.get_type::<PyString>()).unwrap();
            pandas.add("DataFrame", py.get_type::<PyDict>()).unwrap();
            let _slots = [
                Slot::install(&arrow, "pyarrow"),
                Slot::install(&pandas, "pandas"),
                Slot::install(&polars, "polars"),
            ];
            let select = |value: &Bound<'_, PyAny>| match_columnar_selector(py, value).unwrap();
            assert_eq!(select(&table), Some(ColumnarProvider::Arrow));
            assert_eq!(select(&arrow.getattr("Child").unwrap()), None);
            assert_eq!(select(&arrow.getattr("Fake").unwrap()), None);
            assert_eq!(
                select(&py.get_type::<PyDict>()),
                Some(ColumnarProvider::Pandas)
            );
            polars.setattr("DataFrame", &table).unwrap();
            assert_eq!(select(&table), None);
            polars
                .setattr("DataFrame", py.get_type::<PyString>())
                .unwrap();
            assert_eq!(
                select(&py.get_type::<PyString>()),
                Some(ColumnarProvider::Polars)
            );
            let spec = PyModule::new(py, "spec").unwrap();
            spec.add("_initializing", true).unwrap();
            arrow.setattr("__spec__", &spec).unwrap();
            assert_eq!(select(&table), None);
            spec.setattr("_initializing", false).unwrap();

            let original = load_pyarrow_output(py).unwrap();
            let frame = load_pandas_output(py).unwrap();
            let modules = module_dict(py);
            modules.set_item("pyarrow", py.None()).unwrap();
            let missing = load_pandas_output(py).err().unwrap();
            assert!(missing.is_instance_of::<PyModuleNotFoundError>(py));
            assert!(missing.to_string().contains("pyarrow"));
            assert!(
                missing
                    .to_string()
                    .contains("pip install 'sqlaero[pandas]'")
            );
            let missing = load_pyarrow_output(py).err().unwrap();
            assert!(missing.to_string().contains("pip install 'sqlaero[arrow]'"));
            let polars_api = load_polars_output(py).unwrap();
            modules.set_item("polars", py.None()).unwrap();
            let missing = load_polars_output(py).err().unwrap();
            assert!(
                missing
                    .to_string()
                    .contains("pip install 'sqlaero[polars]'")
            );
            modules.set_item("pandas", py.None()).unwrap();
            let missing = load_pandas_output(py).err().unwrap();
            assert!(missing.to_string().contains("package 'pandas'"));
            let replacement = PyModule::new(py, "pyarrow").unwrap();
            modules.set_item("pyarrow", &replacement).unwrap();
            assert_eq!(select(&table), None);
            let unsupported = load_pyarrow_output(py).err().unwrap();
            assert!(unsupported.is_instance_of::<PyNotImplementedError>(py));
            replacement
                .setattr("RecordBatchReader", py.get_type::<PyDict>())
                .unwrap();
            let unsupported = load_pyarrow_output(py).err().unwrap();
            assert!(
                unsupported
                    .value(py)
                    .getattr("args")
                    .unwrap()
                    .eq(("pyarrow", "RecordBatchReader.from_stream"))
                    .unwrap()
            );
            py.run(
                c"class RecordBatchReader: from_stream = staticmethod(str)",
                Some(&replacement.dict()),
                None,
            )
            .unwrap();
            let current = load_pyarrow_output(py).unwrap();
            assert!(!current.from_stream.is(&original.from_stream));
            assert!(original.from_stream.is(&frame.from_stream));
            let owner = Py::new(
                py,
                Owner {
                    arrow: original.clone_ref(py),
                    pandas: frame.clone_ref(py),
                    polars: polars_api.clone_ref(py),
                    vector: vector.clone_ref(py),
                },
            )
            .unwrap();
            let refs = py
                .import("gc")
                .unwrap()
                .call_method1("get_referents", (owner,))
                .unwrap();
            for expected in [
                original.from_stream.bind(py),
                frame.arrow_dtype.bind(py).as_any(),
                polars_api.data_frame.bind(py).as_any(),
                vector.frombuffer.bind(py),
                vector.dtype.bind(py),
            ] {
                assert!(
                    refs.try_iter()
                        .unwrap()
                        .any(|item| item.unwrap().is(expected))
                );
            }
        });
    }
}
