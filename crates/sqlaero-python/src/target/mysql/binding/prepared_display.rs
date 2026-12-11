//! One native adaptation writes both real-capacity validation and readable SQL.

use super::super::sink::ParameterSink;
use super::rows::append_text_step;
use crate::control::Checkpoint;
use pyo3::prelude::*;
use sqlaero_core::bind::{
    Context,
    template::{SpliceBoundary, Template, TextCursor},
    value::{CalendarComponents, TextSink, ValueError},
    writer,
};
use sqlaero_core::protocol::{framing::WireError, prepared::Parameters};
use sqlaero_transcode::stack::StackBuf;
use sqlaero_transcode::value::{Consumer, ScalarRef};

pub(super) struct DisplaySink<'template, 'py> {
    native: Parameters,
    cursor: TextCursor<'template>,
    py: Python<'py>,
    budget: &'template dyn Checkpoint,
    error: Option<PyErr>,
    output: Vec<u8>,
    integer: StackBuf<66>,
    splices: Option<Vec<SpliceBoundary>>,
}

impl ParameterSink for DisplaySink<'_, '_> {
    fn write_calendar_components(
        &mut self,
        components: CalendarComponents<'_>,
        context: &Context,
    ) -> Result<(), ValueError> {
        self.native.write_calendar_components(components, context)?;
        self.before()?;
        TextSink::new(&mut self.output).write_calendar_components(components, context)
    }

    fn expression_output(&mut self, context: &Context) -> Result<Option<&mut Vec<u8>>, ValueError> {
        // Keep ordinary neighbors subject to their native capacity checks.
        // An expression itself has no native parameter representation, so
        // only its position is counted in the local validation artifact.
        self.native.write(ScalarRef::Null, context)?;
        self.before()?;
        Ok(Some(&mut self.output))
    }

    fn take_display_error(&mut self) -> Option<PyErr> {
        self.error.take()
    }

    fn add_splices(&mut self, splices: Vec<SpliceBoundary>) -> Result<(), ValueError> {
        if let Some(previous) = &mut self.splices {
            previous
                .try_reserve(splices.len())
                .map_err(WireError::from)?;
            previous.extend(splices);
        } else {
            self.splices = Some(splices);
        }
        Ok(())
    }
}
impl<'template, 'py> DisplaySink<'template, 'py> {
    pub(super) fn new(
        template: &'template Template,
        expected: u16,
        limit: usize,
        py: Python<'py>,
        budget: &'template dyn Checkpoint,
    ) -> Result<Self, ValueError> {
        let native = Parameters::new(0, expected, limit)?;
        let mut output = Vec::new();
        writer::append(&mut output, &[3], usize::MAX)?;
        Ok(Self {
            native,
            cursor: template.text_cursor(),
            py,
            budget,
            error: None,
            output,
            integer: StackBuf::new(),
            splices: None,
        })
    }
    fn before(&mut self) -> Result<(), ValueError> {
        match append_text_step(
            self.py,
            self.budget,
            &mut self.cursor,
            &mut self.output,
            usize::MAX,
        ) {
            Ok(Some(_)) => (),
            Ok(None) => {
                return Err(
                    WireError::Malformed("prepared display position is unavailable").into(),
                );
            }
            Err(error) => {
                self.error = Some(error);
                return Err(WireError::Malformed("prepared display text assembly failed").into());
            }
        }
        if let Some(splices) = &mut self.splices {
            splices.try_reserve(1).map_err(WireError::from)?;
            splices.push(SpliceBoundary {
                offset: self.output.len(),
                fragment: false,
            });
        }
        Ok(())
    }
    pub(super) fn finish(self) -> PyResult<(Vec<u8>, Option<Vec<SpliceBoundary>>)> {
        let Self {
            native,
            py,
            budget,
            mut output,
            mut cursor,
            splices,
            ..
        } = self;
        // This payload is a local validation artifact only. Neither statement
        // id zero nor any byte here is sent, and the native buffer is released
        // before final readable text allocation. Peak native + SQL cost remains.
        drop(
            native
                .finish()
                .map_err(|error| super::super::sink::failure(py, error))?,
        );
        if append_text_step(py, budget, &mut cursor, &mut output, usize::MAX)?.is_some() {
            return Err(crate::errors::wire(
                py,
                WireError::Malformed("prepared display has an unconsumed position"),
            ));
        }
        Ok((output, splices))
    }
}
impl Consumer for DisplaySink<'_, '_> {
    type Context = Context;
    type Error = ValueError;
    fn write(&mut self, value: ScalarRef<'_>, context: &Context) -> Result<(), ValueError> {
        self.native.write(value, context)?;
        self.before()?;
        TextSink::new(&mut self.output).write(value, context)
    }
    fn integer_start(
        &mut self,
        negative: bool,
        bit_len: Option<usize>,
        context: &Context,
    ) -> Result<(), ValueError> {
        self.native.integer_start(negative, bit_len, context)?;
        if negative {
            self.integer.push_str("-").map_err(WireError::from)?;
        }
        Ok(())
    }

    fn integer_fragment(&mut self, ascii: &str, context: &Context) -> Result<(), ValueError> {
        self.native.integer_fragment(ascii, context)?;
        self.integer.push_str(ascii).map_err(WireError::from)?;
        Ok(())
    }

    fn integer_end(&mut self, context: &Context) -> Result<(), ValueError> {
        // Native validation and capacity checks precede display splicing.
        self.native.integer_end(context)?;
        self.before()?;
        let text = std::mem::take(&mut self.integer);
        writer::append(&mut self.output, text.as_bytes(), context.limit)?;
        Ok(())
    }

    fn decimal_start(
        &mut self,
        header: sqlaero_transcode::decimal::Header,
        context: &Context,
    ) -> Result<Option<sqlaero_transcode::decimal::Layout>, ValueError> {
        let plan = self.native.decimal_start(header, context)?;
        self.before()?;
        TextSink::new(&mut self.output).decimal_start(header, context)?;
        Ok(plan)
    }
    fn decimal_fragment(&mut self, ascii: &str, context: &Context) -> Result<(), ValueError> {
        self.native.decimal_fragment(ascii, context)?;
        TextSink::new(&mut self.output).decimal_fragment(ascii, context)
    }
    fn decimal_end(&mut self, context: &Context) -> Result<(), ValueError> {
        self.native.decimal_end(context)?;
        TextSink::new(&mut self.output).decimal_end(context)
    }
    fn text_start(&mut self, length: Option<usize>, context: &Context) -> Result<(), ValueError> {
        self.native.text_start(length, context)?;
        self.before()?;
        TextSink::new(&mut self.output).text_start(length, context)
    }
    fn text_fragment(&mut self, text: &str, context: &Context) -> Result<(), ValueError> {
        self.native.text_fragment(text, context)?;
        TextSink::new(&mut self.output).text_fragment(text, context)
    }
    fn text_end(&mut self, context: &Context) -> Result<(), ValueError> {
        self.native.text_end(context)?;
        TextSink::new(&mut self.output).text_end(context)
    }
    fn bytes_start(&mut self, length: usize, context: &Context) -> Result<(), ValueError> {
        self.native.bytes_start(length, context)?;
        self.before()?;
        TextSink::new(&mut self.output).bytes_start(length, context)
    }
    fn bytes_fragment(&mut self, bytes: &[u8], context: &Context) -> Result<(), ValueError> {
        self.native.bytes_fragment(bytes, context)?;
        TextSink::new(&mut self.output).bytes_fragment(bytes, context)
    }
    fn bytes_end(&mut self, context: &Context) -> Result<(), ValueError> {
        self.native.bytes_end(context)?;
        TextSink::new(&mut self.output).bytes_end(context)
    }
}
