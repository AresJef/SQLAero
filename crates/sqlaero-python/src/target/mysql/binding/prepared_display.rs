//! One native adaptation writes both real-capacity validation and readable SQL.

use super::super::sink::ParameterSink;
use super::rows::append_text_step;
use crate::control::Checkpoint;
use pyo3::prelude::*;
use sqlaero_core::bind::{
    Context,
    template::{SpliceBoundary, Template, TextCursor, TextStep},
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
    fn text_budget(&self, context: &Context) -> super::super::sink::TextBudget {
        self.native.text_budget(context)
    }
    fn geometry_start(
        &mut self,
        srid: u32,
        _wkb_len: usize,
        context: &Context,
    ) -> Result<(), ValueError> {
        self.native.write_geometry(srid, &[], context)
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
        self.native.write_vector(raw, context)?;
        self.before()?;
        let start = self.output.len();
        // Native validation already accepted subnormals. This rendering is
        // for inspection only and consumes no additional protocol position.
        let mut text = TextSink::new(&mut self.output);
        text.vector_start(raw.len(), false, context)?;
        for chunk in raw.chunks(4096) {
            if let Err(error) = crate::control::check(self.py, self.budget) {
                self.error = Some(error);
                self.output.truncate(start);
                return Err(WireError::Malformed("prepared display text assembly failed").into());
            }
            text.vector_fragment(chunk, context)?;
        }
        text.vector_end(context)?;
        Ok(true)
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
        self.mark_slot()
    }

    fn mark_slot(&mut self) -> Result<(), ValueError> {
        if let Some(splices) = &mut self.splices {
            splices.try_reserve(1).map_err(WireError::from)?;
            splices.push(SpliceBoundary {
                offset: self.output.len(),
                fragment: false,
            });
        }
        Ok(())
    }
    #[cold]
    fn resume_value(&mut self, value: ScalarRef<'_>, context: &Context) -> Result<(), ValueError> {
        use sqlaero_transcode::decimal::Digits;
        // The native sink has already checked capacity. Snapshot only the
        // current leaf. Even Native digits can reference an Arrow reader's
        // stack coefficient. No original slice is read after the checkpoint.
        let mut storage = Vec::new();
        let snapshot = match value {
            ScalarRef::Bytes(bytes) => {
                storage
                    .try_reserve_exact(bytes.len())
                    .map_err(WireError::from)?;
                storage.extend_from_slice(bytes);
                ScalarRef::Bytes(&storage)
            }
            ScalarRef::Text(text) => {
                storage
                    .try_reserve_exact(text.len())
                    .map_err(WireError::from)?;
                storage.extend_from_slice(text.as_bytes());
                ScalarRef::Text(
                    std::str::from_utf8(&storage)
                        .map_err(|_| WireError::Malformed("invalid display text"))?,
                )
            }
            ScalarRef::Decimal {
                negative,
                digits,
                exponent,
            } => {
                let header = digits
                    .inspect(negative, exponent)
                    .map_err(WireError::Malformed)?;
                storage
                    .try_reserve_exact(header.digits())
                    .map_err(WireError::from)?;
                storage.resize(header.digits(), 0);
                digits
                    .preview(header, &mut storage)
                    .map_err(WireError::Malformed)?;
                ScalarRef::Decimal {
                    negative,
                    digits: Digits::Values(&storage),
                    exponent,
                }
            }
            // Keep this exhaustive so a new borrowed variant requires review.
            owned @ (ScalarRef::Null
            | ScalarRef::Boolean(_)
            | ScalarRef::Signed(_)
            | ScalarRef::Unsigned(_)
            | ScalarRef::Uuid(_)
            | ScalarRef::Float(_)
            | ScalarRef::Date(_)
            | ScalarRef::Datetime { .. }
            | ScalarRef::Time { .. }
            | ScalarRef::Duration(_)
            | ScalarRef::Ticks { .. }
            | ScalarRef::UtcTicks { .. }
            | ScalarRef::ClockTicks { .. }
            | ScalarRef::DateDays(_)) => owned,
        };
        if let Err(error) = crate::control::check(self.py, self.budget) {
            self.error = Some(error);
            return Err(WireError::Malformed("prepared display text assembly failed").into());
        }
        self.before()?;
        TextSink::new(&mut self.output).write(snapshot, context)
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
        // The first cursor step is pure Rust. Only Pending can reach Python.
        // Never copy a borrowed leaf on the ordinary short-prefix path.
        match self.cursor.advance(&mut self.output, usize::MAX)? {
            TextStep::Slot(_) => self.mark_slot()?,
            TextStep::Done => {
                return Err(
                    WireError::Malformed("prepared display position is unavailable").into(),
                );
            }
            TextStep::Pending => return self.resume_value(value, context),
        }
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

#[cfg(test)]
#[test]
fn pending_prefix_preserves_interrupt_and_releases_borrowed_owner_once() {
    use crate::control::WORK_BYTES;
    use sqlaero_core::charset::{codec::Codec, resolve};
    use std::cell::Cell;

    struct Owner<'a>(String, &'a Cell<usize>);
    impl Drop for Owner<'_> {
        fn drop(&mut self) {
            self.1.set(self.1.get() + 1);
        }
    }
    struct Interrupt(PyErr, Cell<usize>);
    impl Checkpoint for Interrupt {
        fn checkpoint(&self, py: Python<'_>) -> PyResult<()> {
            self.1.set(self.1.get() + 1);
            Err(self.0.clone_ref(py))
        }
    }
    Python::initialize();
    Python::attach(|py| {
        let context = Context {
            codec: Codec::new(resolve(None, None).unwrap().charset),
            no_backslash_escapes: false,
            vector_supported: false,
            ansi_quotes: false,
            utc_confirmed: true,
            limit: usize::MAX,
        };
        let sql = format!("SELECT %s, /*{}*/ %s", "x".repeat(WORK_BYTES * 2));
        let template = Template::compile(sql.into_bytes(), context.codec, false, false).unwrap();
        for binary in [false, true] {
            let drops = Cell::new(0);
            let budget = Interrupt(
                pyo3::exceptions::PyKeyboardInterrupt::new_err("prefix"),
                Cell::new(0),
            );
            let mut sink = DisplaySink::new(&template, 2, usize::MAX, py, &budget).unwrap();
            sink.write(ScalarRef::Signed(7), &context).unwrap();
            let first = sink.output.len();
            {
                let owner = Owner("é".into(), &drops);
                let value = if binary {
                    ScalarRef::Bytes(owner.0.as_bytes())
                } else {
                    ScalarRef::Text(&owner.0)
                };
                assert!(sink.write(value, &context).is_err());
            }
            assert_eq!(sink.output.len(), first + WORK_BYTES);
            assert!(
                sink.take_display_error()
                    .unwrap()
                    .value(py)
                    .is(budget.0.value(py))
            );
            assert!(sink.take_display_error().is_none());
            assert_eq!(budget.1.get(), 1);
            drop(sink);
            assert_eq!(drops.get(), 1);
        }
    });
}

#[cfg(test)]
#[test]
fn pending_display_preserves_decimal_text_and_native_capacity_priority() {
    use crate::control::{Control, WORK_BYTES};
    use sqlaero_core::charset::{codec::Codec, resolve};
    use sqlaero_transcode::decimal::{Coefficient, Digits};
    struct Unexpected;
    impl Checkpoint for Unexpected {
        fn checkpoint(&self, _py: Python<'_>) -> PyResult<()> {
            panic!("native failure must precede SQL copy")
        }
    }
    Python::initialize();
    Python::attach(|py| {
        let context = Context {
            codec: Codec::new(resolve(None, None).unwrap().charset),
            no_backslash_escapes: false,
            vector_supported: false,
            ansi_quotes: false,
            utc_confirmed: true,
            limit: usize::MAX,
        };
        let prefix = " ".repeat(WORK_BYTES + 1);
        let template = Template::compile(
            format!("{prefix}%s").into_bytes(),
            context.codec,
            false,
            false,
        )
        .unwrap();
        let budget = Control::unlimited();
        let coefficient = Coefficient::from_i128(1230);
        for digits in [
            Digits::Values(&[0, 1, 2, 3, 0]),
            Digits::Ascii(b"012", b"30"),
            Digits::Native(&coefficient),
        ] {
            let mut sink = DisplaySink::new(&template, 1, usize::MAX, py, &budget).unwrap();
            sink.write(
                ScalarRef::Decimal {
                    negative: true,
                    digits,
                    exponent: -2,
                },
                &context,
            )
            .unwrap();
            let (bytes, _) = sink.finish().unwrap();
            assert_eq!(&bytes[prefix.len() + 1..], b"-12.30");
        }
        let mut sink = DisplaySink::new(&template, 1, 32, py, &Unexpected).unwrap();
        assert!(sink.write(ScalarRef::Bytes(&[1; 64]), &context).is_err());
        assert_eq!(sink.output, [3]);
        assert!(sink.take_display_error().is_none());
    });
}
