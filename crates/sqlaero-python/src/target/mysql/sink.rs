//! MySQL scalar diagnostics and Python-only routing around native consumers.

use super::cell::{CellWriter, FragmentRole, Mysql};
use crate::control::Checkpoint;
use crate::errors;
use crate::input::source::{PreparedSource, Shape};
use pyo3::exceptions::PyValueError;
use pyo3::prelude::*;
use sqlaero_core::bind::template::SpliceBoundary;
use sqlaero_core::bind::value::{CalendarComponents, TextSink, ValueError};
use sqlaero_core::bind::{Context, scalar::ScalarError};
use sqlaero_core::charset::codec::CodecError;
use sqlaero_core::error::ClientErrorCode;
use sqlaero_core::protocol::framing::WireError;
use sqlaero_transcode::value::{Consumer, ScalarRef};

pub(crate) enum TextBudget {
    Literal { occupied: usize, limit: usize },
    Prepared { occupied: usize, limit: usize },
    Discard,
}

/// A native scalar destination can optionally be a local SQL preview.
/// Protocol parameters never expose a SQL buffer.
pub(crate) trait ParameterSink: Consumer<Context = Context, Error = ValueError> {
    fn text_budget(&self, context: &Context) -> TextBudget;
    fn geometry_start(
        &mut self,
        srid: u32,
        wkb_len: usize,
        context: &Context,
    ) -> Result<(), ValueError>;
    fn geometry_fragment(&mut self, wkb_chunk: &[u8], context: &Context) -> Result<(), ValueError>;
    fn geometry_end(&mut self, context: &Context) -> Result<(), ValueError>;
    /// Native and prepared-display sinks consume the bounded payload
    /// (at most 65,532 bytes). Text binding drives checkpointed fragments
    /// when this returns false.
    fn try_write_vector_native(
        &mut self,
        _raw: &[u8],
        _context: &Context,
    ) -> Result<bool, ValueError> {
        Ok(false)
    }
    fn vector_start(&mut self, raw_len: usize, context: &Context) -> Result<(), ValueError>;
    fn vector_fragment(&mut self, f32_le_chunk: &[u8], context: &Context)
    -> Result<(), ValueError>;
    fn vector_end(&mut self, context: &Context) -> Result<(), ValueError>;

    fn write_calendar_components(
        &mut self,
        components: CalendarComponents<'_>,
        context: &Context,
    ) -> Result<(), ValueError>;

    fn expression_output(
        &mut self,
        _context: &Context,
    ) -> Result<Option<&mut Vec<u8>>, ValueError> {
        Ok(None)
    }

    /// Recover the original Python failure from bounded preview assembly.
    fn take_display_error(&mut self) -> Option<PyErr> {
        None
    }

    fn add_splices(&mut self, _splices: Vec<SpliceBoundary>) -> Result<(), ValueError> {
        Err(WireError::Malformed("SQL splices require a local preview").into())
    }
}

impl ParameterSink for sqlaero_core::protocol::prepared::Parameters {
    fn text_budget(&self, _: &Context) -> TextBudget {
        let (occupied, limit) = self.request_bounds();
        TextBudget::Prepared { occupied, limit }
    }
    fn geometry_start(
        &mut self,
        srid: u32,
        _wkb_len: usize,
        context: &Context,
    ) -> Result<(), ValueError> {
        self.write_geometry(srid, &[], context)
    }
    fn geometry_fragment(
        &mut self,
        _wkb_chunk: &[u8],
        _context: &Context,
    ) -> Result<(), ValueError> {
        Err(WireError::Malformed("unexpected prepared geometry fragment").into())
    }
    fn geometry_end(&mut self, _context: &Context) -> Result<(), ValueError> {
        Err(WireError::Malformed("unexpected prepared geometry fragment").into())
    }
    fn try_write_vector_native(
        &mut self,
        raw: &[u8],
        context: &Context,
    ) -> Result<bool, ValueError> {
        self.write_vector(raw, context).map(|()| true)
    }

    fn vector_start(&mut self, _raw_len: usize, _context: &Context) -> Result<(), ValueError> {
        Err(WireError::Malformed("unexpected prepared vector fragment").into())
    }
    fn vector_fragment(
        &mut self,
        _f32_le_chunk: &[u8],
        _context: &Context,
    ) -> Result<(), ValueError> {
        Err(WireError::Malformed("unexpected prepared vector fragment").into())
    }
    fn vector_end(&mut self, _context: &Context) -> Result<(), ValueError> {
        Err(WireError::Malformed("unexpected prepared vector fragment").into())
    }

    fn write_calendar_components(
        &mut self,
        components: CalendarComponents<'_>,
        context: &Context,
    ) -> Result<(), ValueError> {
        Self::write_calendar_components(self, components, context)
    }
}

impl ParameterSink for TextSink<'_> {
    fn text_budget(&self, context: &Context) -> TextBudget {
        TextBudget::Literal {
            occupied: self.output_len(),
            limit: context.limit,
        }
    }
    fn geometry_start(
        &mut self,
        srid: u32,
        wkb_len: usize,
        context: &Context,
    ) -> Result<(), ValueError> {
        Self::geometry_start(self, srid, wkb_len, context)
    }
    fn geometry_fragment(&mut self, wkb_chunk: &[u8], context: &Context) -> Result<(), ValueError> {
        Self::geometry_fragment(self, wkb_chunk, context)
    }
    fn geometry_end(&mut self, context: &Context) -> Result<(), ValueError> {
        Self::geometry_end(self, context)
    }
    fn vector_start(&mut self, raw_len: usize, context: &Context) -> Result<(), ValueError> {
        Self::vector_start(self, raw_len, true, context)
    }
    fn vector_fragment(
        &mut self,
        f32_le_chunk: &[u8],
        context: &Context,
    ) -> Result<(), ValueError> {
        Self::vector_fragment(self, f32_le_chunk, context)
    }
    fn vector_end(&mut self, context: &Context) -> Result<(), ValueError> {
        Self::vector_end(self, context)
    }

    fn write_calendar_components(
        &mut self,
        components: CalendarComponents<'_>,
        context: &Context,
    ) -> Result<(), ValueError> {
        Self::write_calendar_components(self, components, context)
    }
}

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
        source.read_cell(0, 0, &mut Mysql::new(self, context, visitor), budget)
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
        ValueError::UnsupportedCapability(message) => {
            errors::client(py, ClientErrorCode::UnsupportedCapability, message)
        }
        ValueError::UtcRequired => {
            errors::client_format(py, ClientErrorCode::SessionState, format_args!("{error}"))
        }
        ValueError::Scalar(ScalarError::Wire(error)) => errors::wire(py, error),
        ValueError::Scalar(ScalarError::Range(message)) => {
            errors::client(py, ClientErrorCode::NumericRange, message)
        }
        ValueError::Calendar(error) => errors::builtin_format::<PyValueError>(
            py,
            format_args!("invalid calendar components with UTC offset: {error}"),
        ),
        ValueError::Wire(error) | ValueError::Encoding(CodecError::Wire(error)) => {
            errors::wire(py, error)
        }
        ValueError::Encoding(error @ CodecError::Unavailable) => errors::client_format(
            py,
            ClientErrorCode::UnsupportedCharset,
            format_args!("{error}"),
        ),
        ValueError::Encoding(error) => {
            errors::builtin_format::<PyValueError>(py, format_args!("{error}"))
        }
    }
}

/// Observe only explicit writer operations, never parse escaped SQL bytes.
/// This destination is instantiated solely for a whole-row layout proof;
/// ordinary text and native parameter hot paths keep their static sinks.
pub(crate) struct RoleSink<'a> {
    output: &'a mut Vec<u8>,
    role: Option<FragmentRole>,
}
impl<'a> RoleSink<'a> {
    pub(crate) fn new(output: &'a mut Vec<u8>) -> Self {
        Self { output, role: None }
    }
    pub(crate) fn role(&self) -> FragmentRole {
        self.role.unwrap_or(FragmentRole::Scalar)
    }
    fn observe(&mut self, role: FragmentRole) {
        self.role.get_or_insert(role);
    }
    fn scalar(&mut self) {
        self.observe(FragmentRole::Scalar);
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
