//! Interpreter-local optional package probes and execution-owned output APIs.

#![deny(unsafe_code)]

use crate::errors;
use crate::py_util::{generic_flag, public_imports};
pub(crate) use crate::py_util::{module_dict, provider_key};
use pyo3::class::{PyTraverseError, PyVisit};
use pyo3::exceptions::{PyAttributeError, PyImportError, PyModuleNotFoundError};
use pyo3::prelude::*;
use pyo3::types::{PyBool, PyDict, PyString, PyType};

/// Read import readiness without invoking a module's lazy attribute hook.
pub(crate) struct ImportKeys {
    modules: Py<PyString>,
    pub(crate) spec: Py<PyString>,
    initializing: Py<PyString>,
}

impl ImportKeys {
    pub(crate) fn traverse(
        &self,
        visit: &pyo3::class::PyVisit<'_>,
    ) -> Result<(), pyo3::class::PyTraverseError> {
        visit.call(&self.modules)?;
        visit.call(&self.spec)?;
        visit.call(&self.initializing)?;
        Ok(())
    }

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
        let export = PyString::from_bytes(py, export.as_bytes())?;
        if !module
            .dict()
            .get_item(&export)?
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
            .get_item(&export)?
            .is_some_and(|value| selector.is(value));
    Ok(current.then_some(provider))
}

/// Every field is an owned Python reference. Keep cloning and GC traversal
/// tied to the same field list when a downstream consumer needs another API.
macro_rules! snapshot {
    ($name:ident { $($field:ident: $ty:ty),+ $(,)? } $(, clone_ref: #[$clone_attr:meta])?) => {
        pub(crate) struct $name {
            $(pub(crate) $field: Py<$ty>,)+
        }

        impl $name {
            $(#[$clone_attr])?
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

snapshot!(PyArrowOutputApi {
    from_stream: PyAny,
    table: PyType
});
snapshot!(PandasOutputApi {
    arrow_dtype: PyType,
    from_stream: PyAny,
    data_frame: PyType,
});
snapshot!(PolarsOutputApi { data_frame: PyType });
snapshot!(
    NumpyVectorApi {
        frombuffer: PyAny,
        dtype: PyAny
    },
    clone_ref: #[cfg(test)]
);

// UTF-8 conversion of a native Python string fails with UnicodeEncodeError
// for isolated surrogates. Allocation failures must reach the caller.
fn provider_text<'a>(value: &'a Bound<'_, PyString>) -> PyResult<Option<&'a str>> {
    match value.to_str() {
        Ok(text) => Ok(Some(text)),
        Err(error)
            if error.is_instance_of::<pyo3::exceptions::PyUnicodeEncodeError>(value.py()) =>
        {
            Ok(None)
        }
        Err(error) => Err(error),
    }
}

/// Only translate absence of the requested package. A broken installation
/// can raise ModuleNotFoundError for an unrelated dependency during import.
fn package<'py>(
    py: Python<'py>,
    name: &'static std::ffi::CStr,
    extra: &'static str,
) -> PyResult<Bound<'py, PyModule>> {
    let module = match errors::module(py, name) {
        Ok(module) => module,
        Err(err) if err.is_instance_of::<PyModuleNotFoundError>(py) => {
            let key = PyString::from_bytes(py, b"name")?;
            let missing = err.value(py).getattr(&key)?;
            let Ok(missing_name) = missing.cast::<PyString>() else {
                return Err(err);
            };
            let Some(missing) = provider_text(missing_name)? else {
                return Err(err);
            };
            if missing.as_bytes() != name.to_bytes() && !(extra == "pandas" && missing == "pyarrow")
            {
                return Err(err);
            }
            let error = errors::builtin_format::<PyModuleNotFoundError>(
                py,
                format_args!(
                    "Missing optional package '{missing}'. Run pip install 'sqlaero[{extra}]'."
                ),
            );
            if error.is_instance_of::<PyModuleNotFoundError>(py) {
                error.value(py).setattr(key, missing_name)?;
            }
            return Err(error);
        }
        Err(err) => return Err(err),
    };
    let keys = ImportKeys::new(py)?;
    let modules = module_dict(py);
    if keys.initializing(&module)?
        || !keys.public_imports(&modules)?
        || !modules
            .get_item(PyString::from_bytes(py, name.to_bytes())?)?
            .is_some_and(|current| current.is(&module))
    {
        return Err(package_changed(py));
    }
    Ok(module)
}

fn package_changed(py: Python<'_>) -> PyErr {
    errors::builtin_message::<PyImportError>(
        py,
        "Optional package changed or is still initializing",
    )
}

/// Only local capability checks produce structured errors. Python failures retain identity.
#[derive(Debug)]
pub(crate) enum ProviderError {
    Py(PyErr),
    MissingResultClass,
    MissingCallable {
        package: &'static str,
        requirement: &'static str,
    },
    VersionTooOld {
        package: &'static str,
        minimum: Release,
    },
}

impl From<PyErr> for ProviderError {
    fn from(error: PyErr) -> Self {
        Self::Py(error)
    }
}

fn missing_callable(package: &'static str, name: &'static str) -> ProviderError {
    let requirement = match (package, name) {
        ("pyarrow", "from_stream") => "RecordBatchReader.from_stream",
        _ => name,
    };
    ProviderError::MissingCallable {
        package,
        requirement,
    }
}

fn required<'py>(
    owner: &Bound<'py, PyAny>,
    package: &'static str,
    name: &'static str,
) -> Result<Bound<'py, PyAny>, ProviderError> {
    let py = owner.py();
    match owner.getattr(PyString::from_bytes(py, name.as_bytes())?) {
        Ok(value) if value.is_callable() => Ok(value),
        Ok(_) => Err(missing_callable(package, name)),
        Err(error) if error.is_instance_of::<PyAttributeError>(py) => {
            Err(missing_callable(package, name))
        }
        Err(error) => Err(error.into()),
    }
}

type Release = (u32, u32, u32);

fn component(text: &mut &str) -> Option<u32> {
    let rest = text.trim_start_matches(|c: char| c.is_ascii_digit());
    let value = text[..text.len() - rest.len()].parse().ok()?;
    *text = rest;
    Some(value)
}

// Consume a PEP 440 suffix label and its optional serial number.
fn suffix(text: &mut &str, labels: &[&str]) -> bool {
    let separator = ['.', '-', '_'];
    let body = text.strip_prefix(separator).unwrap_or(text);
    for label in labels {
        if let Some(prefix) = body.get(..label.len())
            && prefix.eq_ignore_ascii_case(label)
        {
            let rest = &body[label.len()..];
            *text = rest
                .strip_prefix(separator)
                .unwrap_or(rest)
                .trim_start_matches(|c: char| c.is_ascii_digit());
            return true;
        }
    }
    false
}

fn meets_minimum(version: &str, minimum: Release) -> bool {
    let version = version.trim_ascii();
    let mut text = version.strip_prefix(['v', 'V']).unwrap_or(version);
    if let Some((public, local)) = text.split_once('+') {
        if local
            .split(['.', '-', '_'])
            .any(|part| part.is_empty() || !part.bytes().all(|byte| byte.is_ascii_alphanumeric()))
        {
            return false;
        }
        text = public;
    }
    let Some(major) = component(&mut text) else {
        return false;
    };
    let Some(mut text) = text.strip_prefix('.') else {
        return false;
    };
    let Some(minor) = component(&mut text) else {
        return false;
    };
    let mut micro = 0;
    if let Some(rest) = text.strip_prefix('.')
        && rest.as_bytes().first().is_some_and(u8::is_ascii_digit)
    {
        text = rest;
        let Some(value) = component(&mut text) else {
            return false;
        };
        micro = value;
    }
    let pre = suffix(
        &mut text,
        &["alpha", "beta", "preview", "pre", "rc", "a", "b", "c"],
    );
    let post = suffix(&mut text, &["post", "rev", "r"]);
    let dev = suffix(&mut text, &["dev"]);
    let release = (major, minor, micro);
    // A development build of a post-release is above the base release.
    text.is_empty() && (release > minimum || (release == minimum && !pre && (!dev || post)))
}

fn require_version(
    module: &Bound<'_, PyModule>,
    package: &'static str,
    minimum: Release,
) -> Result<(), ProviderError> {
    let py = module.py();
    match module.getattr(PyString::from_bytes(py, b"__version__")?) {
        Ok(value) => {
            if let Ok(version) = value.cast::<PyString>()
                && provider_text(version)?.is_some_and(|text| meets_minimum(text, minimum))
            {
                return Ok(());
            }
        }
        Err(error) if error.is_instance_of::<PyAttributeError>(py) => {}
        Err(error) => return Err(error.into()),
    }
    Err(ProviderError::VersionTooOld { package, minimum })
}

/// Dependency resolution may run Python and replace the original provider.
fn result_class(
    module: &Bound<'_, PyModule>,
    name: &[u8],
    export: &[u8],
) -> Result<Py<PyType>, ProviderError> {
    let py = module.py();
    let keys = ImportKeys::new(py)?;
    let modules = module_dict(py);
    if keys.initializing(module)? || !keys.public_imports(&modules)? {
        return Err(package_changed(py).into());
    }
    let current = loaded_module(&modules, &PyString::from_bytes(py, name)?)?
        .ok_or(ProviderError::MissingResultClass)?;
    if !current.is(module) {
        return Err(package_changed(py).into());
    }
    module
        .dict()
        .get_item(PyString::from_bytes(py, export)?)?
        .and_then(|value| value.cast_into::<PyType>().ok())
        .map(Bound::unbind)
        .ok_or(ProviderError::MissingResultClass)
}

fn from_stream(arrow: &Bound<'_, PyModule>) -> Result<Py<PyAny>, ProviderError> {
    require_version(arrow, "pyarrow", (18, 0, 0))?;
    let reader = required(arrow, "pyarrow", "RecordBatchReader")?;
    Ok(required(&reader, "pyarrow", "from_stream")?.unbind())
}

/// Resolve the stream consumer for this execution.
pub(crate) fn load_pyarrow_output(py: Python<'_>) -> Result<PyArrowOutputApi, ProviderError> {
    let arrow = package(py, c"pyarrow", "arrow")?;
    Ok(PyArrowOutputApi {
        from_stream: from_stream(&arrow)?,
        table: result_class(&arrow, b"pyarrow", b"Table")?,
    })
}

/// Pandas consumes the same Arrow stream, with its own installation extra.
pub(crate) fn load_pandas_output(py: Python<'_>) -> Result<PandasOutputApi, ProviderError> {
    let pandas = package(py, c"pandas", "pandas")?;
    require_version(&pandas, "pandas", (2, 2, 3))?;
    let arrow_dtype = required(&pandas, "pandas", "ArrowDtype")?
        .cast_into::<PyType>()
        .map_err(|_| missing_callable("pandas", "ArrowDtype"))?;
    let arrow = package(py, c"pyarrow", "pandas")?;
    Ok(PandasOutputApi {
        arrow_dtype: arrow_dtype.unbind(),
        from_stream: from_stream(&arrow)?,
        data_frame: result_class(&pandas, b"pandas", b"DataFrame")?,
    })
}

/// Polars consumes the native stream without a PyArrow dependency.
pub(crate) fn load_polars_output(py: Python<'_>) -> Result<PolarsOutputApi, ProviderError> {
    let polars = package(py, c"polars", "polars")?;
    require_version(&polars, "polars", (1, 10, 0))?;
    let data_frame = required(&polars, "polars", "DataFrame")?
        .cast_into::<PyType>()
        .map_err(|_| missing_callable("polars", "DataFrame"))?;
    Ok(PolarsOutputApi {
        data_frame: data_frame.unbind(),
    })
}

/// Retain both NumPy's buffer constructor and the explicit little-endian dtype.
pub(crate) fn load_numpy_vector(py: Python<'_>) -> Result<NumpyVectorApi, ProviderError> {
    let numpy = package(py, c"numpy", "vector")?;
    require_version(&numpy, "numpy", (2, 1, 0))?;
    Ok(NumpyVectorApi {
        frombuffer: required(&numpy, "numpy", "frombuffer")?.unbind(),
        dtype: required(&numpy, "numpy", "dtype")?
            .call1((PyString::from_bytes(py, b"<f4")?,))?
            .unbind(),
    })
}

// CPython's legacy PySys_GetObject reports allocation failures to
// sys.unraisablehook and returns NULL without a pending exception. Require
// direct evidence for that case before accepting a closed registry check.
#[cfg(test)]
pub(crate) struct AllocationProbe<'py> {
    enable: Bound<'py, PyAny>,
    disable: Bound<'py, PyAny>,
    sys: Bound<'py, PyModule>,
    original: Bound<'py, PyAny>,
    ignored: Bound<'py, pyo3::types::PyList>,
}

#[cfg(test)]
impl<'py> AllocationProbe<'py> {
    pub(crate) fn new(py: Python<'py>) -> PyResult<Self> {
        let capi = py.import("_testcapi")?;
        let sys = py.import("sys")?;
        let probe = Self {
            enable: capi.getattr("set_nomemory")?,
            disable: capi.getattr("remove_mem_hooks")?,
            original: sys.getattr("unraisablehook")?,
            sys,
            ignored: pyo3::types::PyList::empty(py),
        };
        probe
            .sys
            .setattr("unraisablehook", probe.ignored.getattr("append")?)?;
        Ok(probe)
    }

    pub(crate) fn run<T>(
        &self,
        offset: usize,
        operation: impl FnOnce() -> PyResult<T>,
    ) -> PyResult<(PyResult<T>, bool)> {
        let py = self.sys.py();
        self.enable.call1((offset, offset + 1))?;
        let result = operation().inspect_err(|error| {
            let _ = error.value(py);
        });
        self.disable.call0()?;
        if self.ignored.is_empty() {
            return Ok((result, false));
        }
        assert_eq!(self.ignored.len(), 1);
        let report = self.ignored.get_item(0)?;
        assert!(
            report
                .getattr("exc_type")?
                .is(py.get_type::<pyo3::exceptions::PyMemoryError>())
        );
        assert!(
            report
                .getattr("err_msg")?
                .extract::<String>()?
                .contains("PySys_GetObject")
        );
        self.ignored.del_item(0)?;
        Ok((result, true))
    }
}

#[cfg(test)]
impl Drop for AllocationProbe<'_> {
    fn drop(&mut self) {
        let _ = self.disable.call0();
        let _ = self.sys.setattr("unraisablehook", &self.original);
    }
}

#[cfg(test)]
pub(crate) use tests::{Slot, skip_missing_pyarrow, skip_missing_pyarrow_na};

#[cfg(test)]
mod tests {
    use super::*;

    /// Only Windows ARM64 lacks a fixed PyArrow wheel (NO_FIXED_PROVIDER_WHEEL_WINDOWS_ARM64
    /// in tools/release_artifacts.py). All other targets must fail on a missing package.
    pub(crate) fn skip_missing_pyarrow(py: Python<'_>) -> PyResult<bool> {
        if !cfg!(all(target_os = "windows", target_arch = "aarch64")) {
            return Ok(false);
        }
        let util = py.import("importlib.util")?;
        Ok(util.call_method1("find_spec", ("pyarrow",))?.is_none())
    }

    fn na_marker(test: &str) -> String {
        format!("SQLAERO_RUST_NA:{test}:windows-aarch64-no-pyarrow")
    }

    pub(crate) fn skip_missing_pyarrow_na(py: Python<'_>) -> PyResult<bool> {
        if !skip_missing_pyarrow(py)? {
            return Ok(false);
        }
        let thread = std::thread::current();
        eprintln!(
            "{}",
            na_marker(thread.name().expect("named libtest thread"))
        );
        Ok(true)
    }

    #[test]
    fn missing_pyarrow_marker_preserves_full_test_path() {
        assert_eq!(
            na_marker("output::columnar::tests::example"),
            "SQLAERO_RUST_NA:output::columnar::tests::example:windows-aarch64-no-pyarrow"
        );
    }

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
    pub(crate) struct Slot<'py> {
        modules: Bound<'py, PyDict>,
        name: &'static str,
        previous: Option<Bound<'py, PyAny>>,
    }

    impl<'py> Slot<'py> {
        pub(crate) fn install(module: &Bound<'py, PyAny>, name: &'static str) -> Self {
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
                let _ = self.modules.set_item(self.name, value);
            } else {
                let _ = self.modules.del_item(self.name);
            }
        }
    }

    #[test]
    fn numeric_release_and_prerelease_boundaries() {
        for (version, accepted) in [
            ("0.20.31", false),
            ("1.9.0", false),
            ("1.9.9", false),
            ("1.10", true),
            ("1.10.0", true),
            (" V1.10.0\t", true),
            ("1.10.0rc1", false),
            ("1.10.0a1", false),
            ("1.10.0b2", false),
            ("1.10.0.dev0", false),
            ("1.10.0.post1", true),
            ("1.10.0+local", true),
            ("1.10.1rc1", true),
            ("1.11.0.dev0", true),
            ("26.0.0+g1234", true),
            ("", false),
            ("1", false),
            ("1..0", false),
            ("1.10.", false),
            ("1.10.0?", false),
            ("1.10.0+", false),
            ("２.0", false),
            ("x1.10", false),
            ("99999999999999999999999999.10", false),
            ("1.10.4294967296", false),
        ] {
            assert_eq!(meets_minimum(version, (1, 10, 0)), accepted, "{version:?}");
        }
        for (version, minimum, accepted) in [
            ("17.0.0", (18, 0, 0), false),
            ("18.0.0", (18, 0, 0), true),
            ("2.2.3rc1", (2, 2, 3), false),
            ("2.2.3", (2, 2, 3), true),
            ("2.3.0.dev0", (2, 2, 3), true),
            ("2.0.2", (2, 1, 0), false),
            ("2.1.0", (2, 1, 0), true),
        ] {
            assert_eq!(meets_minimum(version, minimum), accepted, "{version:?}");
        }
    }

    #[test]
    fn minimum_versions_apply_to_each_execution() -> PyResult<()> {
        Python::initialize();
        Python::attach(|py| {
            let arrow = PyModule::new(py, "pyarrow")?;
            let pandas = PyModule::new(py, "pandas")?;
            let polars = PyModule::new(py, "polars")?;
            let numpy = PyModule::new(py, "numpy")?;
            let _slots = [
                Slot::install(&arrow, "pyarrow"),
                Slot::install(&pandas, "pandas"),
                Slot::install(&polars, "polars"),
                Slot::install(&numpy, "numpy"),
            ];
            py.run(
                c"class RecordBatchReader: from_stream = staticmethod(int)",
                Some(&arrow.dict()),
                None,
            )?;
            arrow.add("Table", py.get_type::<PyString>())?;
            pandas.add("DataFrame", py.get_type::<PyType>())?;
            pandas.add("ArrowDtype", py.get_type::<PyDict>())?;
            polars.add("DataFrame", py.get_type::<PyDict>())?;
            numpy.add("frombuffer", py.get_type::<PyString>())?;
            numpy.add("dtype", py.get_type::<PyString>())?;
            let reject = |result: Result<(), ProviderError>, name: &str, expected: Release| {
                let error = result.expect_err("unsupported provider accepted");
                assert!(
                    matches!(error, ProviderError::VersionTooOld { package, minimum } if package == name && minimum == expected)
                );
            };
            arrow.add("__version__", "17.0.0")?;
            pandas.add("__version__", "2.2.3")?;
            reject(load_pandas_output(py).map(drop), "pyarrow", (18, 0, 0));
            reject(load_pyarrow_output(py).map(drop), "pyarrow", (18, 0, 0));
            arrow.setattr("__version__", "18.0.0")?;
            load_pyarrow_output(py).unwrap();
            pandas.setattr("__version__", "2.2.3rc1")?;
            reject(load_pandas_output(py).map(drop), "pandas", (2, 2, 3));
            pandas.setattr("__version__", "2.2.3")?;
            load_pandas_output(py).unwrap();
            let reject_polars = || reject(load_polars_output(py).map(drop), "polars", (1, 10, 0));
            reject_polars();
            polars.add("__version__", 110)?;
            reject_polars();
            for version in ["0.20.31", "1.9.0", "1.10.0rc1", ""] {
                polars.setattr("__version__", version)?;
                reject_polars();
            }
            polars.setattr("__version__", "1.10.0")?;
            load_polars_output(py).unwrap();
            polars.delattr("__version__")?;
            py.run(
                c"failure = MemoryError()\ndef __getattr__(name): raise failure",
                Some(&polars.dict()),
                None,
            )?;
            // The selector must work with imports disabled and a raising version hook.
            let builtins = py.import("builtins")?;
            let import = builtins.getattr("__import__")?;
            builtins.setattr("__import__", py.None())?;
            let selected = match_columnar_selector(py, &py.get_type::<PyDict>());
            builtins.setattr("__import__", import)?;
            assert_eq!(selected?, Some(ColumnarProvider::Polars));
            let error = errors::output_capability(py, load_polars_output(py))
                .err()
                .unwrap();
            assert!(error.value(py).is(polars.getattr("failure")?));
            numpy.add("__version__", "2.0.2")?;
            reject(load_numpy_vector(py).map(drop), "numpy", (2, 1, 0));
            numpy.setattr("__version__", "2.1.0")?;
            load_numpy_vector(py).unwrap();
            module_dict(py).set_item("numpy", py.None())?;
            let error = errors::output_capability(py, load_numpy_vector(py))
                .err()
                .unwrap();
            assert!(error.is_instance_of::<PyModuleNotFoundError>(py));
            assert!(error.value(py).getattr("name")?.eq("numpy")?);
            Ok(())
        })
    }

    #[test]
    fn provider_allocation_failures_preserve_python_errors() -> PyResult<()> {
        Python::initialize();
        Python::attach(|py| {
            let faults = AllocationProbe::new(py)?;
            let scan = |label: &str,
                        operation: &dyn Fn() -> Result<(), ProviderError>,
                        missing: Option<(&str, &str)>|
             -> PyResult<()> {
                let mut failures = 0;
                let mut completed = 0;
                for offset in 0..64 {
                    let (result, ignored) = faults.run(offset, || match operation() {
                        Err(ProviderError::Py(error)) => Err(error),
                        result => Ok(result),
                    })?;
                    if ignored {
                        let error = result.unwrap_err();
                        assert!(error.is_instance_of::<PyImportError>(py));
                        assert_eq!(
                            error.value(py).str()?.to_str()?,
                            "Optional package changed or is still initializing"
                        );
                        continue;
                    }
                    match result {
                        Err(error)
                            if error.is_instance_of::<pyo3::exceptions::PyMemoryError>(py) =>
                        {
                            failures += 1
                        }
                        Ok(Err(ProviderError::MissingCallable {
                            package,
                            requirement,
                        })) => {
                            assert_eq!(missing, Some((package, requirement)));
                            completed += 1;
                        }
                        Ok(Err(ProviderError::VersionTooOld {
                            package,
                            minimum: (major, minor, micro),
                        })) => {
                            let version = format!(">={major}.{minor}.{micro}");
                            assert_eq!(missing, Some((package, version.as_str())));
                            completed += 1;
                        }
                        Ok(Ok(())) if missing.is_none() => completed += 1,
                        Err(error) => panic!("{label} offset {offset}: {error}"),
                        Ok(other) => panic!("{label} unexpected result: {other:?}"),
                    }
                }
                assert!(failures > 0 && completed > 0, "{label}");
                Ok(())
            };
            let skip_arrow = skip_missing_pyarrow(py)?;
            type Loader = fn(Python<'_>) -> Result<(), ProviderError>;
            let loaders: [(&str, &str, &str, Loader); 4] = [
                ("pyarrow", "RecordBatchReader", ">=18.0.0", |py| {
                    load_pyarrow_output(py).map(drop)
                }),
                ("pandas", "ArrowDtype", ">=2.2.3", |py| {
                    load_pandas_output(py).map(drop)
                }),
                ("polars", "DataFrame", ">=1.10.0", |py| {
                    load_polars_output(py).map(drop)
                }),
                ("numpy", "frombuffer", ">=2.1.0", |py| {
                    load_numpy_vector(py).map(drop)
                }),
            ];
            for (name, api, minimum, load) in loaders {
                if skip_arrow && matches!(name, "pyarrow" | "pandas") {
                    continue;
                }
                load(py).unwrap();
                scan(name, &|| load(py), None)?;
                {
                    let incomplete = PyModule::new(py, name)?;
                    let _slot = Slot::install(&incomplete, name);
                    scan(name, &|| load(py), Some((name, minimum)))?;
                    incomplete.add("__version__", "0.1.0")?;
                    scan(name, &|| load(py), Some((name, minimum)))?;
                    incomplete.setattr("__version__", "26.0.0")?;
                    scan(name, &|| load(py), Some((name, api)))?;
                    if name == "pyarrow" {
                        incomplete.add("RecordBatchReader", py.get_type::<PyDict>())?;
                        scan(
                            name,
                            &|| load(py),
                            Some((name, "RecordBatchReader.from_stream")),
                        )?;
                    }
                }
                load(py).unwrap();
            }
            if skip_arrow {
                return Ok(());
            }
            let table = py.import("pyarrow")?.getattr("Table")?;
            let mut failures = 0;
            for offset in 0..64 {
                let (result, ignored) =
                    faults.run(offset, || match_columnar_selector(py, &table))?;
                if ignored {
                    assert_eq!(result?, None);
                } else if let Err(error) = result {
                    assert!(error.is_instance_of::<pyo3::exceptions::PyMemoryError>(py));
                    failures += 1;
                } else {
                    assert_eq!(result?, Some(ColumnarProvider::Arrow));
                }
            }
            assert!(failures > 0);
            assert_eq!(
                match_columnar_selector(py, &table)?,
                Some(ColumnarProvider::Arrow)
            );
            Ok(())
        })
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

            arrow.add("__version__", "18.0.0").unwrap();
            pandas.add("__version__", "2.2.3").unwrap();
            polars.setattr("__version__", "1.10.0").unwrap();
            let original = load_pyarrow_output(py).unwrap();
            arrow.delattr("Table").unwrap();
            let frame = load_pandas_output(py).unwrap();
            arrow.add("Table", &table).unwrap();
            let modules = module_dict(py);
            modules.set_item("pyarrow", py.None()).unwrap();
            pandas.delattr("ArrowDtype").unwrap();
            assert!(matches!(
                load_pandas_output(py),
                Err(ProviderError::MissingCallable {
                    package: "pandas",
                    requirement: "ArrowDtype"
                })
            ));
            pandas.add("ArrowDtype", py.get_type::<PyString>()).unwrap();
            let missing = errors::output_capability(py, load_pandas_output(py))
                .err()
                .unwrap();
            assert!(missing.is_instance_of::<PyModuleNotFoundError>(py));
            assert!(missing.to_string().contains("pyarrow"));
            assert!(
                missing
                    .to_string()
                    .contains("pip install 'sqlaero[pandas]'")
            );
            let missing = errors::output_capability(py, load_pyarrow_output(py))
                .err()
                .unwrap();
            assert!(missing.to_string().contains("pip install 'sqlaero[arrow]'"));
            let polars_api = load_polars_output(py).unwrap();
            modules.set_item("polars", py.None()).unwrap();
            let missing = errors::output_capability(py, load_polars_output(py))
                .err()
                .unwrap();
            assert!(
                missing
                    .to_string()
                    .contains("pip install 'sqlaero[polars]'")
            );
            modules.set_item("pandas", py.None()).unwrap();
            let missing = errors::output_capability(py, load_pandas_output(py))
                .err()
                .unwrap();
            assert!(missing.to_string().contains("package 'pandas'"));
            let replacement = PyModule::new(py, "pyarrow").unwrap();
            replacement.add("__version__", "18.0.0").unwrap();
            modules.set_item("pyarrow", &replacement).unwrap();
            assert_eq!(select(&table), None);
            let unsupported = load_pyarrow_output(py).err().unwrap();
            assert!(matches!(
                unsupported,
                ProviderError::MissingCallable {
                    package: "pyarrow",
                    requirement: "RecordBatchReader"
                }
            ));
            replacement
                .setattr("RecordBatchReader", py.get_type::<PyDict>())
                .unwrap();
            let unsupported = load_pyarrow_output(py).err().unwrap();
            assert!(matches!(
                unsupported,
                ProviderError::MissingCallable {
                    package: "pyarrow",
                    requirement: "RecordBatchReader.from_stream"
                }
            ));
            py.run(
                c"class RecordBatchReader: from_stream = staticmethod(str)",
                Some(&replacement.dict()),
                None,
            )
            .unwrap();
            assert!(matches!(
                load_pyarrow_output(py),
                Err(ProviderError::MissingResultClass)
            ));
            replacement.add("Table", py.None()).unwrap();
            assert!(matches!(
                load_pyarrow_output(py),
                Err(ProviderError::MissingResultClass)
            ));
            replacement
                .setattr("Table", py.get_type::<PyString>())
                .unwrap();
            let current = load_pyarrow_output(py).unwrap();
            assert!(original.table.is(&table));
            assert!(!current.table.is(&original.table));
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
                original.table.bind(py).as_any(),
                frame.data_frame.bind(py).as_any(),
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
