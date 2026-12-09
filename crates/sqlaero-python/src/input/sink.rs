//! MySQL scalar diagnostics and Python-only routing around native consumers.

use super::cell::Mysql;
use super::control::Checkpoint;
use super::scalar_error;
use super::source::{CellWriter, PreparedSource, Shape};
use crate::errors;
use pyo3::prelude::*;
use sqlaero_core::bind::Context;
use sqlaero_core::bind::template::SpliceBoundary;
use sqlaero_core::bind::value::{TextSink, ValueError};
use sqlaero_core::charset::codec::CodecError;
use sqlaero_core::protocol::framing::WireError;
use sqlaero_transcode::value::{Consumer, ScalarRef};

/// A native scalar destination can optionally be a local SQL preview.
/// Protocol parameters never expose a SQL buffer.
pub(crate) trait ParameterSink: Consumer<Context = Context, Error = ValueError> {
    fn expression_output(
        &mut self,
        _context: &Context,
    ) -> Result<Option<&mut Vec<u8>>, ValueError> {
        Ok(None)
    }

    fn add_splices(&mut self, _splices: Vec<SpliceBoundary>) -> Result<(), ValueError> {
        Err(WireError::Malformed("SQL splices require a local preview").into())
    }
}

impl ParameterSink for sqlaero_core::protocol::prepared::Parameters {}
impl ParameterSink for TextSink<'_> {}

/// Connect a native consumer to the attached visitor. Text layout and role
/// detection need the current request buffer; prepared values own theirs.
pub(crate) trait MysqlSink {
    fn consume<R>(
        &mut self,
        write: impl FnOnce(&mut dyn Consumer<Context = Context, Error = ValueError>) -> R,
    ) -> R;

    fn source(
        &mut self,
        source: &mut dyn PreparedSource<'_>,
        context: &Context,
        budget: &dyn Checkpoint,
        visitor: &mut dyn CellWriter,
    ) -> PyResult<()>;

    fn python(
        &mut self,
        visitor: &mut dyn CellWriter,
        value: &Bound<'_, PyAny>,
        child: Option<usize>,
    ) -> PyResult<()>;

    fn text_buffer(&mut self) -> Option<&mut Vec<u8>> {
        None
    }

    fn text_len(&self) -> Option<usize> {
        None
    }
}

impl MysqlSink for Vec<u8> {
    #[inline]
    fn consume<R>(
        &mut self,
        write: impl FnOnce(&mut dyn Consumer<Context = Context, Error = ValueError>) -> R,
    ) -> R {
        write(&mut TextSink::new(self))
    }

    fn source(
        &mut self,
        source: &mut dyn PreparedSource<'_>,
        _context: &Context,
        _budget: &dyn Checkpoint,
        visitor: &mut dyn CellWriter,
    ) -> PyResult<()> {
        visitor.source(source, self).map(|_| ())
    }

    fn python(
        &mut self,
        visitor: &mut dyn CellWriter,
        value: &Bound<'_, PyAny>,
        child: Option<usize>,
    ) -> PyResult<()> {
        visitor.python(value, self, child)
    }

    fn text_buffer(&mut self) -> Option<&mut Vec<u8>> {
        Some(self)
    }

    fn text_len(&self) -> Option<usize> {
        Some(self.len())
    }
}

impl MysqlSink for dyn ParameterSink + '_ {
    #[inline]
    fn consume<R>(
        &mut self,
        write: impl FnOnce(&mut dyn Consumer<Context = Context, Error = ValueError>) -> R,
    ) -> R {
        write(self)
    }

    fn source(
        &mut self,
        source: &mut dyn PreparedSource<'_>,
        context: &Context,
        budget: &dyn Checkpoint,
        visitor: &mut dyn CellWriter,
    ) -> PyResult<()> {
        if source.shape() != Shape::Scalar {
            // Preserve depth validation before prepared fragment rejection.
            visitor.enter_native(source.owner().py())?;
            visitor.leave_native();
            return Err(fragment_error(source.owner().py()));
        }
        source.read_cell(
            0,
            0,
            &mut Mysql {
                output: self,
                context,
                visitor,
            },
            budget,
        )
    }

    fn python(
        &mut self,
        visitor: &mut dyn CellWriter,
        value: &Bound<'_, PyAny>,
        child: Option<usize>,
    ) -> PyResult<()> {
        visitor.native_python(value, self, child)
    }
}

pub(super) fn minimum(required: Option<usize>, limit: usize) -> Result<(), WireError> {
    match required {
        Some(required) if required <= limit => Ok(()),
        required => Err(WireError::Limit {
            required: required.unwrap_or(usize::MAX),
            limit,
        }),
    }
}

pub(crate) fn fragment_error(py: Python<'_>) -> PyErr {
    errors::client(
        py,
        sqlaero_core::error::ClientErrorCode::UnsupportedCapability,
        "a prepared parameter must be one scalar value; nested SQL fragments are not supported",
    )
}

// Keep this thin error bridge visible together with the destination so a
// statically known value does not regain a generic dispatch at its caller.
#[inline(always)]
pub(crate) fn emit(
    destination: &mut (impl Consumer<Context = Context, Error = ValueError> + ?Sized),
    py: Python<'_>,
    value: ScalarRef<'_>,
    context: &Context,
) -> PyResult<()> {
    destination
        .write(value, context)
        .map_err(|error| failure(py, error))
}

pub(crate) fn failure(py: Python<'_>, error: ValueError) -> PyErr {
    match error {
        ValueError::UtcRequired => errors::client(
            py,
            sqlaero_core::error::ClientErrorCode::SessionState,
            error.to_string(),
        ),
        ValueError::Scalar(error) => scalar_error(py, error),
        ValueError::Calendar(error) => errors::builtin_format::<pyo3::exceptions::PyValueError>(
            py,
            format_args!("invalid calendar components with UTC offset: {error}"),
        ),
        ValueError::Wire(error) | ValueError::Encoding(CodecError::Wire(error)) => {
            errors::wire(py, error)
        }
        ValueError::Encoding(error) => {
            errors::builtin_message::<pyo3::exceptions::PyValueError>(py, error.to_string())
        }
    }
}

/// Observe only explicit writer operations, never parse escaped SQL bytes.
/// This destination is instantiated solely for a whole-row layout proof;
/// ordinary text and native parameter hot paths keep their static sinks.
pub(crate) struct RoleSink<'a> {
    output: &'a mut Vec<u8>,
    role: Option<super::source::FragmentRole>,
}
impl<'a> RoleSink<'a> {
    pub(crate) fn new(output: &'a mut Vec<u8>) -> Self {
        Self { output, role: None }
    }
    pub(crate) fn role(&self) -> super::source::FragmentRole {
        self.role.unwrap_or(super::source::FragmentRole::Scalar)
    }
    fn observe(&mut self, role: super::source::FragmentRole) {
        self.role.get_or_insert(role);
    }
    fn scalar(&mut self) {
        self.observe(super::source::FragmentRole::Scalar);
    }
}
impl MysqlSink for RoleSink<'_> {
    #[inline]
    fn consume<R>(
        &mut self,
        write: impl FnOnce(&mut dyn Consumer<Context = Context, Error = ValueError>) -> R,
    ) -> R {
        self.scalar();
        self.output.consume(write)
    }

    fn source(
        &mut self,
        source: &mut dyn PreparedSource<'_>,
        _context: &Context,
        _budget: &dyn Checkpoint,
        visitor: &mut dyn CellWriter,
    ) -> PyResult<()> {
        let role = visitor.source(source, self.output)?;
        self.observe(role);
        Ok(())
    }

    fn python(
        &mut self,
        visitor: &mut dyn CellWriter,
        value: &Bound<'_, PyAny>,
        child: Option<usize>,
    ) -> PyResult<()> {
        let role = visitor.python_role(value, self.output, child)?;
        self.observe(role);
        Ok(())
    }

    fn text_len(&self) -> Option<usize> {
        Some(self.output.len())
    }
}
