//! Compile binding templates and assemble complete requests incrementally.

use super::super::{cell::FragmentRole, custom_escape::Conversions, sink, text};
use super::rows::{Rows, TextOutput};
use crate::control::{Checkpoint, check};
use crate::{errors, input::ScalarTypes};
use pyo3::prelude::*;
use pyo3::types::PyString;
use sqlaero_core::bind::{
    Context,
    batch::{Blocks, Layout},
    template::{Compiler, Template},
};
use sqlaero_core::error::ClientErrorCode;
use std::{ops::Range, sync::Arc};

/// Select the request boundary policy. Prepared display is readable SQL,
/// never the binary payload and never eligible for text VALUES merging.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum PlanMode {
    Text,
    PreparedDisplay,
    PreparedNative,
}

/// Lexical and binding identity only. The execution owner also checks actual
/// database/collation/full SQL-mode facts before reusing a server handle.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct PreparedKey {
    pub(crate) charset: &'static str,
    pub(crate) no_backslash: bool,
    pub(crate) ansi: bool,
    pub(crate) bound: bool,
}
impl PreparedKey {
    pub(super) fn new(context: &Context, ansi: bool, bound: bool) -> Self {
        Self {
            charset: context.codec.name(),
            no_backslash: context.no_backslash_escapes,
            ansi,
            bound,
        }
    }
}

/// Shared complete COM_STMT_PREPARE source, never a Python SQL object. Cloning
/// a row request retains the same native buffer instead of copying its SQL.
#[derive(Clone)]
pub(crate) struct PreparedTemplate {
    pub(crate) request: Arc<Vec<u8>>,
    pub(crate) parameters: u16,
    pub(crate) key: PreparedKey,
}

/// One complete target request and its actual logical input coverage.
pub(crate) struct Request {
    pub(crate) bytes: Vec<u8>,
    pub(crate) source_rows: Range<usize>,
    pub(crate) final_request: bool,
    pub(crate) prepared: Option<PreparedTemplate>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ContextKey {
    charset: &'static str,
    no_backslash: bool,
    ansi: bool,
    utc: bool,
    limit: usize,
}
impl ContextKey {
    fn new(context: &Context, ansi: bool) -> Self {
        Self {
            charset: context.codec.name(),
            no_backslash: context.no_backslash_escapes,
            ansi,
            utc: context.utc_confirmed,
            limit: context.limit,
        }
    }
}

struct Prepared {
    key: ContextKey,
    template: Template,
    layout: Option<Layout>,
    blocks: Option<Blocks>,
    native: Option<PreparedTemplate>,
}
impl Prepared {
    fn new(
        sql: &Bound<'_, PyString>,
        context: &Context,
        ansi: bool,
        merge: bool,
        mode: PlanMode,
        budget: &dyn Checkpoint,
    ) -> PyResult<Self> {
        let py = sql.py();
        let mut encoded = Vec::new();
        text::sql(
            sql,
            &mut encoded,
            &Context {
                limit: usize::MAX,
                ..*context
            },
            budget,
        )?;
        // Avoid a thread-state round trip for small, already-owned text templates.
        const ATTACHED_TEXT_LIMIT: usize = 128;
        let scan_attached = mode == PlanMode::Text && encoded.len() <= ATTACHED_TEXT_LIMIT;
        let mut compiler = if mode == PlanMode::PreparedNative {
            Compiler::for_prepared(encoded, context.codec, context.no_backslash_escapes, ansi)
        } else if mode == PlanMode::PreparedDisplay {
            Compiler::for_prepared_display(
                encoded,
                context.codec,
                context.no_backslash_escapes,
                ansi,
            )
        } else if merge {
            Compiler::for_batch(encoded, context.codec, context.no_backslash_escapes, ansi)
        } else {
            Compiler::new(encoded, context.codec, context.no_backslash_escapes, ansi)
        };
        let mut template = loop {
            let step = if scan_attached {
                compiler.advance()
            } else {
                py.detach(|| compiler.advance())
            }
            .map_err(|error| errors::template_error(py, error))?;
            check(py, budget)?;
            if let Some(template) = step {
                break template;
            }
        };
        if mode == PlanMode::PreparedDisplay {
            validate_prepared_template(py, &template, context.limit, false, budget)?;
        }
        let native = if mode == PlanMode::PreparedNative {
            let parameters = prepared_count(py, template.slots())?;
            Some(PreparedTemplate {
                request: Arc::new(validate_prepared_template(
                    py,
                    &template,
                    context.limit,
                    false,
                    budget,
                )?),
                parameters,
                key: PreparedKey::new(context, ansi, true),
            })
        } else {
            None
        };
        let layout = if mode == PlanMode::Text {
            template.prepare_merge()
        } else {
            None
        };
        let blocks = if let Some(layout) = &layout {
            let mut writer = Blocks::prepare(&template, layout, context.limit, context.limit)
                .map_err(|error| errors::wire(py, error))?;
            Some(finish_steps(py, budget, || writer.advance())?)
        } else {
            None
        };
        Ok(Self {
            key: ContextKey::new(context, ansi),
            template,
            layout,
            blocks,
            native,
        })
    }
}

/// Incrementally assemble target requests without owning a command lease or
/// reading session facts. The caller supplies a confirmed context per request;
/// auxiliary callers can repeatedly supply one historical reference instead.
pub(crate) struct Planner<'types, 'py> {
    sql: Bound<'py, PyString>,
    rows: Option<Rows<'py>>,
    types: &'types ScalarTypes,
    mode: PlanMode,
    merge: bool,
    prepared: Option<Prepared>,
    pending: Option<Pending>,
    source_end: usize,
    finished: bool,
}

struct Pending {
    index: usize,
    fragment: Vec<u8>,
    context: ContextKey,
    role: FragmentRole,
    conversions: Conversions,
}
impl<'types, 'py> Planner<'types, 'py> {
    pub(crate) fn is_batch(&self) -> bool {
        self.rows.as_ref().is_some_and(Rows::is_batch)
    }

    pub(crate) fn new(
        sql: &Bound<'py, PyString>,
        args: Option<&Bound<'py, PyAny>>,
        many: bool,
        itemize: bool,
        mode: PlanMode,
        types: &'types ScalarTypes,
        budget: &dyn Checkpoint,
    ) -> PyResult<Self> {
        check(sql.py(), budget)?;
        let rows = args
            .map(|args| Rows::new(args, many, itemize, types, budget))
            .transpose()?;
        let merge = mode == PlanMode::Text && rows.as_ref().is_some_and(Rows::is_batch);
        Ok(Self {
            sql: sql.clone(),
            rows,
            types,
            mode,
            merge,
            prepared: None,
            pending: None,
            source_end: 0,
            finished: false,
        })
    }

    pub(crate) fn next(
        &mut self,
        py: Python<'py>,
        context: &Context,
        budget: &dyn Checkpoint,
    ) -> PyResult<Option<Request>> {
        let ansi = context.ansi_quotes;
        if self.finished {
            return Ok(None);
        }
        check(py, budget)?;
        let Some(rows) = self.rows.as_mut() else {
            let (bytes, prepared) = if self.mode != PlanMode::Text {
                let mut encoded = Vec::new();
                text::sql(
                    &self.sql,
                    &mut encoded,
                    &Context {
                        limit: usize::MAX,
                        ..*context
                    },
                    budget,
                )?;
                let mut compiler = Compiler::for_unbound_prepared(
                    encoded,
                    context.codec,
                    context.no_backslash_escapes,
                    ansi,
                );
                let template = loop {
                    let step = py
                        .detach(|| compiler.advance())
                        .map_err(|error| errors::template_error(py, error))?;
                    check(py, budget)?;
                    if let Some(template) = step {
                        break template;
                    }
                };
                use sqlaero_core::protocol::prepared::Parameters;
                let native = Parameters::new(0, 0, context.limit)
                    .and_then(Parameters::finish)
                    .map_err(|error| sink::failure(py, error))?;
                let mut bytes =
                    validate_prepared_template(py, &template, context.limit, true, budget)?;
                if self.mode == PlanMode::PreparedNative {
                    (
                        native,
                        Some(PreparedTemplate {
                            request: Arc::new(bytes),
                            parameters: 0,
                            key: PreparedKey::new(context, ansi, false),
                        }),
                    )
                } else {
                    drop(native);
                    bytes[0] = 3;
                    (bytes, None)
                }
            } else {
                let mut bytes = vec![3];
                text::sql(&self.sql, &mut bytes, context, budget)?;
                (bytes, None)
            };
            self.finished = true;
            return Ok(Some(Request {
                bytes,
                source_rows: 0..0,
                final_request: true,
                prepared,
            }));
        };
        let key = ContextKey::new(context, ansi);
        if self
            .prepared
            .as_ref()
            .is_none_or(|prepared| prepared.key != key)
        {
            self.prepared = Some(Prepared::new(
                &self.sql,
                context,
                ansi,
                self.merge && self.mode == PlanMode::Text,
                self.mode,
                budget,
            )?);
        }
        let prepared = self.prepared.as_mut().ok_or_else(|| {
            errors::client(
                py,
                ClientErrorCode::InternalState,
                "SQL preparation was not published",
            )
        })?;
        let start = self.source_end;
        let empty = rows.empty_root();
        let (bytes, end) =
            if let (Some(layout), Some(blocks)) = (&prepared.layout, &mut prepared.blocks) {
                let mut fragment = Vec::new();
                let mut end = start;
                let mut ordinary = None;
                let mut conversions = Conversions::default();
                loop {
                    let index;
                    let role;
                    if let Some(previous) = self.pending.take() {
                        index = previous.index;
                        fragment = previous.fragment;
                        conversions = previous.conversions;
                        role = if previous.context != key {
                            conversions.begin_replay();
                            let role = rows.at(index, self.types, budget)?.bind_repeated(
                                &prepared.template,
                                self.types,
                                context,
                                budget,
                                layout,
                                TextOutput {
                                    bytes: &mut fragment,
                                    conversions: Some(&mut conversions),
                                },
                            )?;
                            conversions.finish_replay(py)?;
                            role
                        } else {
                            previous.role
                        };
                    } else {
                        index = rows.position();
                        let Some(row) = rows.next(self.types, budget)? else {
                            break;
                        };
                        role = row.bind_repeated(
                            &prepared.template,
                            self.types,
                            context,
                            budget,
                            layout,
                            TextOutput {
                                bytes: &mut fragment,
                                conversions: Some(&mut conversions),
                            },
                        )?;
                    }
                    if role != FragmentRole::Row {
                        blocks
                            .check_single(&fragment)
                            .map_err(|error| errors::wire(py, error))?;
                        if blocks.rows() != 0 {
                            self.pending = Some(Pending {
                                index,
                                fragment,
                                context: key,
                                role,
                                conversions,
                            });
                        } else {
                            let mut writer = blocks
                                .prepare_single(&fragment)
                                .map_err(|error| errors::wire(py, error))?;
                            ordinary = Some(finish_steps(py, budget, || writer.advance())?);
                            end = if empty { 0 } else { index + 1 };
                            drop(conversions);
                        }
                        break;
                    }
                    if !blocks
                        .push(&fragment)
                        .map_err(|error| errors::wire(py, error))?
                    {
                        self.pending = Some(Pending {
                            index,
                            fragment,
                            context: key,
                            role,
                            conversions,
                        });
                        break;
                    }
                    end = if empty { 0 } else { index + 1 };
                    conversions.finish_row();
                }
                let bytes = match ordinary {
                    Some(bytes) => bytes,
                    None => {
                        let Some(mut writer) = blocks
                            .prepare_take()
                            .map_err(|error| errors::wire(py, error))?
                        else {
                            self.finished = true;
                            return Ok(None);
                        };
                        finish_steps(py, budget, || writer.advance())?
                    }
                };
                (bytes, end)
            } else {
                let pending = self.pending.take();
                let index = pending
                    .as_ref()
                    .map_or(rows.position(), |pending| pending.index);
                let row = if pending.is_some() {
                    rows.at(index, self.types, budget)?
                } else {
                    let Some(row) = rows.next(self.types, budget)? else {
                        self.finished = true;
                        return Ok(None);
                    };
                    row
                };
                let bytes = match self.mode {
                    PlanMode::PreparedDisplay => {
                        row.display_parameters(&prepared.template, self.types, context, budget)?
                    }
                    PlanMode::PreparedNative => row.native_parameters(
                        &prepared.template,
                        prepared
                            .native
                            .as_ref()
                            .ok_or_else(|| {
                                errors::client(
                                    py,
                                    ClientErrorCode::InternalState,
                                    "native prepared template was not retained",
                                )
                            })?
                            .parameters,
                        self.types,
                        context,
                        budget,
                    )?,
                    PlanMode::Text => match pending {
                        Some(mut previous) => {
                            previous.conversions.begin_replay();
                            let bytes = row.bind_with_conversions(
                                &prepared.template,
                                self.types,
                                context,
                                budget,
                                Some(&mut previous.conversions),
                            )?;
                            previous.conversions.finish_replay(py)?;
                            bytes
                        }
                        None => row.bind(&prepared.template, self.types, context, budget)?,
                    },
                };
                (bytes, if empty { 0 } else { index + 1 })
            };
        self.source_end = end;
        let final_request = self.pending.is_none() && rows.remaining() == 0;
        self.finished = final_request;
        check(py, budget)?;
        Ok(Some(Request {
            bytes,
            source_rows: start..end,
            final_request,
            prepared: prepared.native.clone(),
        }))
    }
}

pub(super) fn prepared_count(py: Python<'_>, count: usize) -> PyResult<u16> {
    u16::try_from(count).map_err(|_| {
        errors::client(
            py,
            ClientErrorCode::ParameterCount,
            "prepared parameters exceed the native u16 position count",
        )
    })
}

fn validate_prepared_template(
    py: Python<'_>,
    template: &Template,
    limit: usize,
    unbound: bool,
    budget: &dyn Checkpoint,
) -> PyResult<Vec<u8>> {
    let mut writer = if unbound {
        template.prepare_unbound_request(limit)
    } else {
        template.prepare_request(limit)
    }
    .map_err(|error| errors::wire(py, error))?;
    loop {
        let step = py
            .detach(|| writer.advance())
            .map_err(|error| errors::wire(py, error))?;
        check(py, budget)?;
        if let Some(request) = step {
            return Ok(request);
        }
    }
}

/// Materialize final SQL text using the writer's connection codec, never
/// result metadata or a Python codec callback. UTF-8 has no native transcode.
pub(crate) fn display<'py>(
    py: Python<'py>,
    bytes: &[u8],
    codec: sqlaero_core::charset::codec::Codec,
) -> PyResult<Bound<'py, PyString>> {
    use sqlaero_core::charset::output::OutputCodec;
    // These strict routes are self-inverse over their complete valid domains:
    // UTF-8 encodes exactly its decoded scalar bytes, ASCII exactly its bytes.
    let route = match codec.name() {
        "utf8mb4" => return crate::output::text(py, bytes, OutputCodec::Utf8(codec), true, None),
        "ascii" => return crate::output::text(py, bytes, OutputCodec::Ascii(codec), true, None),
        "binary" => OutputCodec::ByteValues(codec),
        _ => OutputCodec::Mysql(codec),
    };
    let points = crate::output::points(py, bytes, route, true, None)?;
    const CHUNK: usize = 256 * 1024;
    let mut text = String::new();
    text.try_reserve_exact(points.len().saturating_mul(4).min(CHUNK + 4))
        .map_err(|_| errors::memory_error(py))?;
    let mut encoded = Vec::new();
    let mut consumed = 0;
    let mut verify = |text: &str| -> PyResult<()> {
        encoded.clear();
        codec
            .encode(text, &mut encoded, usize::MAX)
            .map_err(|error| match error {
                sqlaero_core::charset::codec::CodecError::Wire(error) => errors::wire(py, error),
                _ => display_error(py, codec.name()),
            })?;
        if !bytes
            .get(consumed..)
            .is_some_and(|remaining| remaining.starts_with(&encoded))
        {
            return Err(display_error(py, codec.name()));
        }
        consumed += encoded.len();
        py.check_signals()
    };
    for point in points.iter() {
        let point = char::from_u32(*point).ok_or_else(|| {
            errors::client(
                py,
                ClientErrorCode::InternalState,
                "strict text decoder produced a non-scalar value",
            )
        })?;
        text.push(point);
        if text.len() >= CHUNK {
            verify(&text)?;
            text.clear();
        }
    }
    if !text.is_empty() {
        verify(&text)?;
    }
    if consumed != bytes.len() {
        return Err(display_error(py, codec.name()));
    }
    crate::py_util::codepoints(py, &points)
}

fn display_error(py: Python<'_>, charset: &str) -> PyErr {
    errors::builtin_message::<pyo3::exceptions::PyValueError>(
        py,
        format!(
            "auxiliary SQL text for charset {charset} cannot be represented losslessly as str: decoding and re-encoding changes bytes; no SQL was executed"
        ),
    )
}

fn finish_steps<T>(
    py: Python<'_>,
    budget: &dyn Checkpoint,
    mut advance: impl FnMut() -> Result<Option<T>, sqlaero_core::protocol::framing::WireError>,
) -> PyResult<T> {
    loop {
        if let Some(output) = advance().map_err(|error| errors::wire(py, error))? {
            return Ok(output);
        }
        check(py, budget)?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::{Control, WORK_BYTES};
    use pyo3::exceptions::PyKeyboardInterrupt;
    use sqlaero_core::charset::{codec::Codec, resolve};
    use std::cell::Cell;

    #[test]
    fn prepared_native_reads_nested_numpy_scalars_and_rejects_scalar_cycles() {
        Python::initialize();
        Python::attach(|py| {
            let types = ScalarTypes::new(py).unwrap();
            let context = Context {
                codec: Codec::new(resolve(None, None).unwrap().charset),
                no_backslash_escapes: false,
                ansi_quotes: false,
                utc_confirmed: true,
                limit: 4096,
            };
            let budget = Control::unlimited();
            let sql = PyString::new(py, "SELECT %s");
            let native = |expression| {
                let args = py.eval(expression, None, None).unwrap();
                let mut planner = Planner::new(
                    &sql,
                    Some(&args),
                    false,
                    true,
                    PlanMode::PreparedNative,
                    &types,
                    &budget,
                )
                .unwrap();
                planner.next(py, &context, &budget).map(Option::unwrap)
            };
            for expression in [
                c"(__import__('numpy').array(7),)",
                c"(__import__('enum').Enum('Number', {'SEVEN': __import__('numpy').array(7)}).SEVEN,)",
            ] {
                let request = native(expression).unwrap();
                assert_eq!(&request.bytes[10..14], &[0, 1, 8, 0]);
                assert_eq!(&request.bytes[14..], &7_i64.to_le_bytes());
            }
            let error = native(c"(lambda a: (a.__setitem__((), a), (a,))[1])(__import__('numpy').empty((), dtype='object'))")
                .err()
                .unwrap();
            assert!(error.to_string().contains("65543"), "{error}");
            assert!(error.to_string().contains("true cycle"), "{error}");
        });
    }

    #[test]
    fn long_batch_suffix_checks_python_between_request_steps() {
        struct InterruptOnSecondStep(Cell<usize>);
        impl Checkpoint for InterruptOnSecondStep {
            fn checkpoint(&self, py: Python<'_>) -> PyResult<()> {
                self.0.set(self.0.get() + 1);
                if self.0.get() == 2 {
                    return Err(errors::builtin_message::<PyKeyboardInterrupt>(
                        py,
                        "interrupted during batch assembly",
                    ));
                }
                Ok(())
            }
        }

        Python::initialize();
        Python::attach(|py| {
            let codec = Codec::new(resolve(None, None).unwrap().charset);
            let suffix = format!(
                " ON DUPLICATE KEY UPDATE a=1 /* {} */;",
                "x".repeat(3 * WORK_BYTES)
            );
            let sql = format!("INSERT t VALUES (%s){suffix}");
            let mut compiler = Compiler::for_batch(sql.into_bytes(), codec, false, false);
            let mut template = loop {
                if let Some(template) = compiler.advance().unwrap() {
                    break template;
                }
            };
            let layout = template.prepare_merge().unwrap();
            let mut fixed = Blocks::prepare(&template, &layout, usize::MAX, usize::MAX).unwrap();
            let mut blocks = finish_steps(py, &Control::unlimited(), || fixed.advance()).unwrap();
            assert!(blocks.push(b"(7)").unwrap());
            assert!(blocks.push(b"(8)").unwrap());

            for single in [false, true] {
                let mut request = if single {
                    blocks.prepare_single(b"(9)").unwrap()
                } else {
                    blocks.prepare_take().unwrap().unwrap()
                };
                let budget = InterruptOnSecondStep(Cell::new(0));
                let error = finish_steps(py, &budget, || request.advance()).unwrap_err();
                assert!(error.is_instance_of::<PyKeyboardInterrupt>(py));
                assert_eq!(budget.0.get(), 2);
            }

            // The interrupted take retains the original rows without a partial suffix.
            let mut request = blocks.prepare_take().unwrap().unwrap();
            let bytes = finish_steps(py, &Control::unlimited(), || request.advance()).unwrap();
            assert_eq!(
                bytes,
                format!("\x03INSERT t VALUES (7),(8){suffix}").into_bytes()
            );
        });
    }
}
