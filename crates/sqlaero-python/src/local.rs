//! One-operation LOCAL path attachment and read-only statement preparation.

use crate::{config, errors};
use pyo3::{prelude::*, pybacked::PyBackedBytes, types::PyBytes};
use sqlaero_core::bind::{Context, template::Compiler};
use sqlaero_core::protocol::local_infile::{Source, SourceKind};
use sqlaero_core::{session::query::Query, transport::deadline::IoBudget};
use std::path::{Path, PathBuf};

/// Copy already observed upload facts only on failure. These counters describe
/// this file/channel, not server receipt, SQL success or transaction commit.
#[cold]
pub(crate) fn failure(py: Python<'_>, job: &Query, primary: &PyErr) {
    if let Some(progress) = job.local_progress() {
        errors::note_format(
            py,
            primary,
            format_args!(
                "LOCAL upload observations: source={}, source_length={}, read_bytes={}, flushed_bytes={}, eof_flushed={}. Flushed bytes describe this client's completed channel writes, not proof of server receipt, SQL success or transaction commit.",
                match progress.source {
                    SourceKind::File => "file",
                    SourceKind::Data => "data",
                },
                progress.source_length,
                progress.read_bytes,
                progress.flushed_bytes,
                progress.eof_flushed,
            ),
        );
    }
}

pub(crate) const PREPARATION: &str = "cursor.local_preparation";

pub(crate) fn preparation_note(py: Python<'_>, error: &PyErr, path: &Path) {
    errors::note_format(
        py,
        error,
        format_args!(
            "LOCAL preparation: while preparing LOCAL source {}; SQL has not been sent",
            crate::preview::path(path.to_str().unwrap_or("<non-Unicode path>"))
        ),
    );
}

/// Validate the final bound request before either executor can open a file.
pub(crate) fn authorize(
    py: Python<'_>,
    local: bool,
    supplied: bool,
    final_request: bool,
) -> PyResult<()> {
    let message = match (local, supplied, final_request) {
        (false, false, _) | (true, true, true) => return Ok(()),
        (true, _, _) => {
            "LOAD DATA LOCAL INFILE requires connect(local_infile=True) and an explicit load_local source; no source was opened and SQL was not sent"
        }
        (false, true, _) => {
            "load_local requires one ordinary text LOAD DATA LOCAL INFILE statement"
        }
    };
    Err(errors::client(
        py,
        sqlaero_core::error::ClientErrorCode::UnsupportedCapability,
        message,
    ))
}

/// Keep the Python owner alive across every detached write and checkpoint.
pub(crate) enum Input {
    File(PathBuf),
    Data(PyBackedBytes),
}

impl Input {
    pub(crate) fn check(value: &Bound<'_, PyAny>) -> PyResult<()> {
        if value.is_instance_of::<PyBytes>() {
            return Ok(());
        }
        if value.is_instance_of::<pyo3::types::PyByteArray>()
            || !value.is_instance_of::<pyo3::types::PyString>()
                && !crate::py_util::check_path_capable(value)?
        {
            return Err(errors::builtin_message::<pyo3::exceptions::PyTypeError>(
                value.py(),
                "source must be a str or os.PathLike path, or bytes for file contents; bytearray is not accepted",
            ));
        }
        Ok(())
    }

    pub(crate) fn resolve(
        py: Python<'_>,
        value: &Bound<'_, PyAny>,
        budget: &IoBudget,
    ) -> PyResult<Self> {
        crate::control::check(py, budget)?;
        let input = if let Ok(bytes) = value.cast::<PyBytes>() {
            Self::Data(PyBackedBytes::from(bytes.clone()))
        } else {
            Self::File(config::checked_path(value, "source").map_err(|error| {
                errors::note(
                    py,
                    &error,
                    "LOCAL preparation: path resolution failed before SQL was sent",
                );
                errors::at(py, error, PREPARATION)
            })?)
        };
        crate::control::check(py, budget)?;
        Ok(input)
    }

    pub(crate) fn prepare(&self, py: Python<'_>, budget: &IoBudget) -> PyResult<Source> {
        match self {
            Self::File(path) => open(py, path, budget),
            Self::Data(bytes) => Ok(Source::memory(bytes)),
        }
    }
}

/// Open exactly one actual regular-file source after the caller has validated
/// the command shape and capability. This does not authorize a server filename
/// or send SQL. The same handle and opening length pass into the native upload.
/// Blocking filesystem calls are cooperative and cannot promise hard timeout.
pub(crate) fn open(py: Python<'_>, path: &Path, budget: &IoBudget) -> PyResult<Source> {
    crate::control::check(py, budget)?;
    let source = py.detach(|| Source::open(path)).map_err(|source| {
        let primary = errors::io_error(py, &source);
        preparation_note(py, &primary, path);
        errors::at(py, primary, PREPARATION)
    })?;
    crate::control::check(py, budget)?;
    Ok(source)
}

/// Check the final COM_QUERY allocation without another binding pass or copy.
/// A positive result only identifies one ordinary LOCAL LOAD; the caller still
/// owns file authorization, negotiated capability and one-operation lifetime.
pub(crate) fn statement(
    py: Python<'_>,
    request: Vec<u8>,
    context: &Context,
    ansi_quotes: bool,
    budget: &IoBudget,
) -> PyResult<(Vec<u8>, bool)> {
    crate::control::check(py, budget)?;
    let mut compiler = Compiler::for_local_query(
        request,
        context.codec,
        context.no_backslash_escapes,
        ansi_quotes,
    );
    loop {
        let template = compiler
            .advance()
            .map_err(|error| errors::template_error(py, error))?;
        crate::control::check(py, budget)?;
        if let Some(template) = template {
            let local = template.is_single_local_infile();
            crate::control::check(py, budget)?;
            return Ok((template.into_source(), local));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pyo3::exceptions::{PyRuntimeError, PyTypeError, PyValueError};
    use pyo3::types::PyModule;
    use sqlaero_core::charset::{codec::Codec, resolve};
    use sqlaero_core::transport::deadline::TimeoutKind;
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{Duration, Instant};

    fn budget() -> IoBudget {
        IoBudget::new(TimeoutKind::Operation, None, None, None)
    }
    fn expired() -> IoBudget {
        IoBudget::starting_at(
            Instant::now() - Duration::from_secs(1),
            TimeoutKind::Operation,
            Some(Duration::from_millis(1)),
            None,
            None,
        )
    }
    fn context() -> Context {
        Context {
            codec: Codec::new(resolve(None, None).unwrap().charset),
            no_backslash_escapes: false,
            vector_supported: false,
            ansi_quotes: false,
            utc_confirmed: true,
            limit: 1_000_000,
        }
    }
    struct Directory(PathBuf);
    impl Directory {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let directory = std::env::temp_dir().join(format!(
                "sqlaero-a-local-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&directory).unwrap();
            Self(directory)
        }
    }
    impl Drop for Directory {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[test]
    fn none_and_nonpaths_follow_the_existing_path_boundary() {
        Python::initialize();
        Python::attach(|py| {
            assert!(
                matches!(Input::resolve(py, py.None().bind(py), &budget()), Err(error) if error.is_instance_of::<PyTypeError>(py))
            );
            for source in [
                c"True",
                c"False",
                c"bytearray()",
                c"memoryview(b'file')",
                c"1",
                c"1.5",
                c"iter([b'contents'])",
                c"__import__('io').BytesIO(b'body')",
            ] {
                let value = py.eval(source, None, None).unwrap();
                assert!(
                    Input::resolve(py, &value, &budget())
                        .err()
                        .unwrap()
                        .is_instance_of::<PyTypeError>(py)
                );
            }
            for source in [c"''", c"'a'+chr(0)+'b'"] {
                let value = py.eval(source, None, None).unwrap();
                assert!(
                    Input::resolve(py, &value, &budget())
                        .err()
                        .unwrap()
                        .is_instance_of::<PyValueError>(py)
                );
            }
        });
    }

    #[test]
    fn path_protocol_runs_once_and_keeps_its_original_exception() {
        Python::initialize();
        Python::attach(|py| {
            let module = PyModule::from_code(py, c"\nimport os\nclass Once:\n    calls = 0\n    def __init__(self, result):\n        self.result = result\n    def __fspath__(self):\n        self.calls += 1\n        assert self.calls == 1\n        return self.result\noriginal = RuntimeError('path identity')\nclass Broken:\n    calls = 0\n    def __fspath__(self):\n        self.calls += 1\n        raise original\n", c"local_case.py", c"local_case").unwrap();
            for source in [
                "授权-🙂.tsv".into_pyobject(py).unwrap().into_any(),
                "授权-🙂.tsv"
                    .as_bytes()
                    .into_pyobject(py)
                    .unwrap()
                    .into_any(),
            ] {
                let value = module.getattr("Once").unwrap().call1((source,)).unwrap();
                let Input::File(native) = Input::resolve(py, &value, &budget()).unwrap() else {
                    panic!("expected file")
                };
                assert_eq!(native, PathBuf::from("授权-🙂.tsv"));
                assert_eq!(
                    value.getattr("calls").unwrap().extract::<usize>().unwrap(),
                    1
                );
            }
            let value = module.getattr("Broken").unwrap().call0().unwrap();
            let error = Input::resolve(py, &value, &budget()).err().unwrap();
            assert!(error.is_instance_of::<PyRuntimeError>(py));
            assert!(error.value(py).is(module.getattr("original").unwrap()));
            assert_eq!(
                value.getattr("calls").unwrap().extract::<usize>().unwrap(),
                1
            );
        });
    }

    #[test]
    fn opened_source_stays_on_the_same_file_and_fixed_source_length() {
        Python::initialize();
        Python::attach(|py| {
            let directory = Directory::new();
            let source_path = directory.0.join("授权-🙂.tsv");
            fs::write(&source_path, b"original").unwrap();
            let value = source_path.clone().into_pyobject(py).unwrap();
            let Input::File(native) = Input::resolve(py, &value, &budget()).unwrap() else {
                panic!("expected file")
            };
            let mut source = open(py, &native, &budget()).unwrap();
            assert_eq!(source.length(), 8);
            let renamed = directory.0.join("renamed.tsv");
            fs::rename(&source_path, &renamed).unwrap();
            fs::write(&source_path, b"decoy-source").unwrap();
            use std::io::Write;
            fs::OpenOptions::new()
                .append(true)
                .open(&renamed)
                .unwrap()
                .write_all(b"-later")
                .unwrap();
            let mut bytes = [0; 64];
            assert_eq!(source.read_chunk(&mut bytes).unwrap(), 8);
            assert_eq!(&bytes[..8], b"original");
            assert_eq!(source.read_chunk(&mut bytes).unwrap(), 0);
            assert_eq!(source.read_bytes(), 8);
        });
    }

    #[test]
    fn preparation_errors_keep_os_identity_and_path_without_file_contents() {
        Python::initialize();
        Python::attach(|py| {
            let directory = Directory::new();
            let missing = directory.0.join("missing.tsv");
            let error = open(py, &missing, &budget()).err().unwrap();
            assert!(error.is_instance_of::<pyo3::exceptions::PyFileNotFoundError>(py));
            assert_eq!(
                error
                    .value(py)
                    .getattr("errno")
                    .unwrap()
                    .extract::<i32>()
                    .unwrap(),
                2
            );
            let notes = error
                .value(py)
                .getattr("__notes__")
                .unwrap()
                .extract::<Vec<String>>()
                .unwrap();
            assert!(
                notes
                    .iter()
                    .any(|note| note.contains("missing.tsv")
                        && note.contains("SQL has not been sent"))
            );
            let error = open(py, &directory.0, &budget()).err().unwrap();
            assert!(error.is_instance_of::<pyo3::exceptions::PyOSError>(py));
            let empty = directory.0.join("empty.tsv");
            fs::write(&empty, []).unwrap();
            assert_eq!(open(py, &empty, &budget()).unwrap().length(), 0);
            #[cfg(unix)]
            {
                let link = directory.0.join("link.tsv");
                std::os::unix::fs::symlink(&empty, &link).unwrap();
                assert_eq!(open(py, &link, &budget()).unwrap().length(), 0);
            }
        });
    }

    #[test]
    fn expired_budget_precedes_user_protocol_and_filesystem_open() {
        Python::initialize();
        Python::attach(|py| {
            let trap = py.eval(c"type('Trap', (), {'calls': [], '__fspath__': lambda self: self.calls.append(1)})()", None, None).unwrap();
            let error = Input::resolve(py, &trap, &expired()).err().unwrap();
            assert!(error.to_string().contains("operation deadline"));
            assert_eq!(trap.getattr("calls").unwrap().len().unwrap(), 0);
            let error = open(py, Path::new("/does-not-exist/a-local-file"), &expired())
                .err()
                .unwrap();
            assert!(error.to_string().contains("operation deadline"));
            let error =
                statement(py, b"\x03SELECT 1".to_vec(), &context(), false, &expired()).unwrap_err();
            assert!(error.to_string().contains("operation deadline"));
        });
    }

    #[test]
    fn path_protocol_work_remains_in_the_original_operation_budget() {
        Python::initialize();
        Python::attach(|py| {
            let module = PyModule::from_code(
                py,
                c"
import time
class Slow:
    calls = 0
    def __fspath__(self):
        self.calls += 1
        time.sleep(0.12)
        return 'file'
",
                c"slow_path.py",
                c"slow_path",
            )
            .unwrap();
            let slow = module.getattr("Slow").unwrap().call0().unwrap();
            let limited = IoBudget::new(
                TimeoutKind::Operation,
                Some(Duration::from_millis(50)),
                None,
                None,
            );
            let error = Input::resolve(py, &slow, &limited).err().unwrap();
            assert!(error.to_string().contains("operation deadline"));
            assert_eq!(
                slow.getattr("calls").unwrap().extract::<usize>().unwrap(),
                1
            );
        });
    }

    #[test]
    fn final_request_is_classified_without_binding_or_copying() {
        Python::initialize();
        Python::attach(|py| {
            for (sql, expected) in [
                (
                    "LOAD DATA LOCAL INFILE 'x; %s ? %%' INTO TABLE t; /* ; */",
                    true,
                ),
                (
                    "LOAD DATA LOCAL INFILE 'x' INTO TABLE t; DELETE FROM t",
                    false,
                ),
                ("/*!80000 LOAD DATA LOCAL INFILE 'x' INTO TABLE t */", false),
                ("SELECT 1", false),
            ] {
                let request = [b"\x03".as_slice(), sql.as_bytes()].concat();
                let pointer = request.as_ptr();
                let (request, local) =
                    statement(py, request, &context(), false, &budget()).unwrap();
                assert_eq!(local, expected, "{sql}");
                assert_eq!(request.as_ptr(), pointer);
                assert_eq!(&request[1..], sql.as_bytes());
            }
        });
    }
}
