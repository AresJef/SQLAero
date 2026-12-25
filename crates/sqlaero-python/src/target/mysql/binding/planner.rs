//! Compile binding templates and assemble complete requests incrementally.

use super::super::{cell::FragmentRole, custom_escape::Conversions, sink, text};
use super::prepared_count;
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
use sqlaero_core::session::cache::{Cache, Key, Mode, Plan};
use std::{ops::Range, sync::Arc};

type SessionCache<'a> = (&'a crate::connection::ConnectionState, &'a mut Cache);

fn lookup(
    py: Python<'_>,
    session: Option<SessionCache<'_>>,
    sql: &[u8],
    context: &Context,
    mode: Mode,
) -> PyResult<Option<Plan>> {
    let Some((connection, cache)) = session else {
        return Ok(None);
    };
    let facts = connection.facts(py)?;
    let key = Key::new(sql, context, &facts, connection.statement_cache_size);
    Ok(key.and_then(|key| cache.take(&key, mode)))
}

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
        session: Option<SessionCache<'_>>,
        merge: bool,
        mode: PlanMode,
        budget: &dyn Checkpoint,
    ) -> PyResult<Self> {
        let ansi = context.ansi_quotes;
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
        let slot = if mode == PlanMode::PreparedNative {
            Mode::Bound
        } else if merge {
            Mode::Batch
        } else {
            Mode::Text
        };
        let Plan { template, layout } = if let Some(hit) =
            lookup(py, session, &encoded, context, slot)?
        {
            hit
        } else {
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
            let layout = if merge && mode == PlanMode::Text {
                recognize_merge(py, &mut template, budget)?
            } else {
                None
            };
            Plan { template, layout }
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
    context: ContextKey,
    role: FragmentRole,
    conversions: Conversions,
}
impl<'types, 'py> Planner<'types, 'py> {
    #[cfg(test)]
    pub(super) fn staged_blocks(&mut self) -> &mut Blocks {
        self.prepared.as_mut().unwrap().blocks.as_mut().unwrap()
    }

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

    pub(crate) fn source(&self) -> Option<&[u8]> {
        self.prepared.as_ref().map(|p| p.template.source())
    }
    pub(crate) fn publish(
        &mut self,
        py: Python<'_>,
        connection: &crate::connection::ConnectionState,
        cache: &mut Cache,
        context: &Context,
        success: bool,
    ) -> PyResult<()> {
        let Some(prepared) = self.prepared.take() else {
            return Ok(());
        };
        let capacity = connection.statement_cache_size;
        if capacity > 0 {
            let mode = if self.mode == PlanMode::PreparedNative {
                if self.rows.is_some() {
                    Mode::Bound
                } else {
                    Mode::Unbound
                }
            } else if self.merge {
                Mode::Batch
            } else {
                Mode::Text
            };
            cache.store(
                context,
                &*connection.facts(py)?,
                capacity,
                mode,
                Plan {
                    template: prepared.template,
                    layout: prepared.layout,
                },
                success,
            );
        }
        Ok(())
    }

    pub(crate) fn next(
        &mut self,
        py: Python<'py>,
        context: &Context,
        budget: &dyn Checkpoint,
    ) -> PyResult<Option<Request>> {
        self.next_cached(py, None, context, budget)
    }
    pub(crate) fn next_cached(
        &mut self,
        py: Python<'py>,
        session: Option<SessionCache<'_>>,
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
                let template =
                    if let Some(plan) = lookup(py, session, &encoded, context, Mode::Unbound)? {
                        plan.template
                    } else {
                        let mut compiler = Compiler::for_unbound_prepared(
                            encoded,
                            context.codec,
                            context.no_backslash_escapes,
                            ansi,
                        );
                        loop {
                            let step = py
                                .detach(|| compiler.advance())
                                .map_err(|error| errors::template_error(py, error))?;
                            check(py, budget)?;
                            if let Some(template) = step {
                                break template;
                            }
                        }
                    };
                use sqlaero_core::protocol::prepared::Parameters;
                let native = Parameters::new(0, 0, context.limit)
                    .and_then(Parameters::finish)
                    .map_err(|error| sink::failure(py, error))?;
                let mut bytes =
                    validate_prepared_template(py, &template, context.limit, true, budget)?;
                self.prepared = Some(Prepared {
                    key: ContextKey::new(context, ansi),
                    template,
                    layout: None,
                    blocks: None,
                    native: None,
                });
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
                let mut bytes = Vec::new();
                sqlaero_core::bind::writer::append(&mut bytes, &[3], usize::MAX)
                    .map_err(|e| errors::wire(py, e))?;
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
                session,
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
                let mut end = start;
                let mut ordinary = None;
                let mut conversions = Conversions::default();
                loop {
                    let index;
                    let role;
                    if let Some(previous) = self.pending.take() {
                        index = previous.index;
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
                                    bytes: blocks.start_row(),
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
                                bytes: blocks.start_row(),
                                conversions: Some(&mut conversions),
                            },
                        )?;
                    }
                    if role != FragmentRole::Row {
                        blocks
                            .check_single(blocks.staged_row())
                            .map_err(|error| errors::wire(py, error))?;
                        if blocks.rows() != 0 {
                            self.pending = Some(Pending {
                                index,
                                context: key,
                                role,
                                conversions,
                            });
                        } else {
                            let mut writer = blocks
                                .prepare_single(blocks.staged_row())
                                .map_err(|error| errors::wire(py, error))?;
                            ordinary = Some(finish_steps(py, budget, || writer.advance())?);
                            end = if empty { 0 } else { index + 1 };
                            drop(conversions);
                        }
                        break;
                    }
                    if !push_row(py, budget, blocks)? {
                        self.pending = Some(Pending {
                            index,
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
                let index = if let Some(previous) = &pending {
                    previous.index
                } else if let Some(next) = rows.next_index() {
                    next
                } else {
                    self.finished = true;
                    return Ok(None);
                };
                let row = rows.at(index, self.types, budget)?;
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

fn recognize_merge(
    py: Python<'_>,
    template: &mut Template,
    budget: &dyn Checkpoint,
) -> PyResult<Option<Layout>> {
    let mut cursor = template.merge_cursor();
    finish_steps(py, budget, || Ok(cursor.step(crate::control::WORK_BYTES)))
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

#[inline(always)]
fn push_row(py: Python<'_>, budget: &dyn Checkpoint, blocks: &mut Blocks) -> PyResult<bool> {
    let Some(mut writer) = blocks
        .prepare_staged_push()
        .map_err(|error| errors::wire(py, error))?
    else {
        return Ok(false);
    };
    finish_steps(py, budget, || {
        writer.advance().map(|done| done.then_some(()))
    })?;
    Ok(true)
}

pub(crate) struct Continuation {
    sql: Py<PyString>,
    rows: Option<super::rows::SuspendedRows>,
    mode: PlanMode,
    merge: bool,
    prepared: Option<Prepared>,
    pending: Option<Pending>,
    source_end: usize,
    finished: bool,
}

#[cfg(feature = "internal-probes")]
#[pyclass(module = "sqlaero._sqlaero", name = "_AsyncBatch")]
struct Batch {
    continuation: Option<Continuation>,
    budget: sqlaero_core::transport::deadline::IoBudget,
    types: Py<ScalarTypes>,
}

impl Planner<'_, '_> {
    pub(crate) fn suspend(self) -> PyResult<Continuation> {
        Ok(Continuation {
            sql: self.sql.unbind(),
            rows: self.rows.map(Rows::suspend).transpose()?,
            mode: self.mode,
            merge: self.merge,
            prepared: self.prepared,
            pending: self.pending,
            source_end: self.source_end,
            finished: self.finished,
        })
    }
    #[cfg(feature = "internal-probes")]
    pub(crate) fn register_batch(module: &Bound<'_, PyModule>) -> PyResult<()> {
        crate::register_private::<Batch>(module)
    }
}

#[cfg(feature = "internal-probes")]
#[pymethods]
impl Batch {
    #[new]
    #[pyo3(signature=(types,sql,args,many,prepared,timeout_ms))]
    fn new(
        types: Py<ScalarTypes>,
        sql: &Bound<'_, PyString>,
        args: Option<&Bound<'_, PyAny>>,
        many: bool,
        prepared: bool,
        timeout_ms: u64,
    ) -> PyResult<Self> {
        use sqlaero_core::transport::deadline::{IoBudget, TimeoutKind};
        let budget = IoBudget::new(
            TimeoutKind::Operation,
            Some(std::time::Duration::from_millis(timeout_ms)),
            None,
            None,
        );
        let control = crate::control::Control::new(&budget, &|| Ok(()));
        synchronous_args(sql.py(), args)?;
        let mode = if prepared {
            PlanMode::PreparedNative
        } else {
            PlanMode::Text
        };
        let continuation =
            Some(Planner::new(sql, args, many, true, mode, types.get(), &control)?.suspend()?);
        Ok(Self {
            continuation,
            budget,
            types,
        })
    }

    fn next(
        &mut self,
        py: Python<'_>,
        charset: &str,
        limit: usize,
        no_backslash: bool,
        ansi: bool,
    ) -> PyResult<Option<crate::async_bridge::Packet>> {
        use sqlaero_core::charset::{codec::Codec, resolve};
        let encoding = resolve(Some(charset), None).map_err(|_| {
            crate::errors::builtin_message::<pyo3::exceptions::PyValueError>(py, "invalid charset")
        })?;
        let context = Context {
            codec: Codec::new(encoding.charset),
            no_backslash_escapes: no_backslash,
            ansi_quotes: ansi,
            utc_confirmed: true,
            vector_supported: false,
            limit,
        };
        let Some(state) = self.continuation.take() else {
            return Ok(None);
        };
        let control = crate::control::Control::new(&self.budget, &|| Ok(()));
        let types = self.types.get();
        let mut planner = state.resume(py, types, &control)?;
        let Some(request) = planner.next(py, &context, &control)? else {
            return Ok(None);
        };
        if !request.final_request {
            self.continuation = Some(planner.suspend()?);
        }
        Ok(Some(crate::async_bridge::Packet::new(
            request,
            &self.budget,
            py,
        )?))
    }

    fn __traverse__(
        &self,
        visit: pyo3::class::PyVisit<'_>,
    ) -> Result<(), pyo3::class::PyTraverseError> {
        visit.call(&self.types)?;
        if let Some(state) = &self.continuation {
            state.traverse(&visit)?;
        }
        Ok(())
    }
    fn close(&mut self) {
        self.continuation = None;
    }
    fn __clear__(&mut self) {
        self.close();
    }
}

pub(crate) fn synchronous_args(py: Python<'_>, args: Option<&Bound<'_, PyAny>>) -> PyResult<()> {
    // Test the root protocol before container dispatch. AsyncIterable
    // examines the type MRO without invoking an __aiter__ descriptor and
    // also recognizes virtual subclasses without a visible class slot.
    if let Some(value) = args
        && value
            .get_type()
            .is_subclass(&py.import("collections.abc")?.getattr("AsyncIterable")?)?
    {
        return Err(crate::errors::builtin_message::<
            pyo3::exceptions::PyTypeError,
        >(py, "args must be synchronous, not AsyncIterable"));
    }
    Ok(())
}
impl Continuation {
    pub(crate) fn source(&self) -> Option<&[u8]> {
        self.prepared.as_ref().map(|p| p.template.source())
    }

    pub(crate) fn resume<'py, 'a>(
        self,
        py: Python<'py>,
        types: &'a ScalarTypes,
        control: &dyn Checkpoint,
    ) -> PyResult<Planner<'a, 'py>> {
        let state = self;
        Ok(Planner {
            sql: state.sql.into_bound(py),
            rows: state
                .rows
                .map(|rows| rows.resume(py, types, control))
                .transpose()?,
            mode: state.mode,
            types,
            merge: state.merge,
            prepared: state.prepared,
            pending: state.pending,
            source_end: state.source_end,
            finished: state.finished,
        })
    }
    pub(crate) fn traverse(
        &self,
        visit: &pyo3::class::PyVisit<'_>,
    ) -> Result<(), pyo3::class::PyTraverseError> {
        visit.call(&self.sql)?;
        if let Some(rows) = &self.rows {
            rows.traverse(visit)?;
        }
        if let Some(pending) = &self.pending {
            pending.conversions.traverse(visit)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::{Control, WORK_BYTES};
    use pyo3::exceptions::PyKeyboardInterrupt;
    use sqlaero_core::charset::{codec::Codec, resolve};
    use std::cell::Cell;

    struct InterruptDuringCopy<'a> {
        available: Cell<usize>,
        error: &'a PyErr,
    }

    impl Checkpoint for InterruptDuringCopy<'_> {
        fn checkpoint(&self, py: Python<'_>) -> PyResult<()> {
            match self.available.get().checked_sub(1) {
                Some(available) => {
                    self.available.set(available);
                    Ok(())
                }
                None => Err(self.error.clone_ref(py)),
            }
        }
    }

    #[test]
    fn interrupt_merge_inside_literal() {
        Python::initialize();
        Python::attach(|py| {
            let original = PyKeyboardInterrupt::new_err("merge interrupted");
            let codec = Codec::new(resolve(None, None).unwrap().charset);
            for literal in ["X'{}'", "B'{}'", "{}"] {
                let literal = literal.replace("{}", &"1".repeat(WORK_BYTES * 4));
                let sql = format!("INSERT t VALUES ({literal}, %s)");
                let mut compiler = Compiler::for_batch(sql.into_bytes(), codec, false, false);
                let mut template = loop {
                    if let Some(template) = compiler.advance().unwrap() {
                        break template;
                    }
                };
                let budget = InterruptDuringCopy {
                    available: Cell::new(1),
                    error: &original,
                };
                let err = recognize_merge(py, &mut template, &budget).unwrap_err();
                assert!(err.value(py).is(original.value(py)));
                assert_eq!(template.merge_cursor().step(1), Some(None));
            }
        });
    }

    #[test]
    fn unbound_command_byte_keeps_packet_boundaries() {
        Python::initialize();
        Python::attach(|py| {
            let types = ScalarTypes::new(py).unwrap();
            let budget = Control::unlimited();
            let sql = PyString::new(py, "SELECT 1");
            for limit in [0, 8, 9] {
                let context = Context {
                    codec: Codec::new(resolve(None, None).unwrap().charset),
                    no_backslash_escapes: false,
                    vector_supported: false,
                    ansi_quotes: false,
                    utc_confirmed: true,
                    limit,
                };
                let mut planner =
                    Planner::new(&sql, None, false, true, PlanMode::Text, &types, &budget).unwrap();
                let result = planner.next(py, &context, &budget);
                if limit == 9 {
                    assert_eq!(result.unwrap().unwrap().bytes, b"\x03SELECT 1");
                } else {
                    assert!(result.is_err());
                }
            }
        });
    }

    #[test]
    fn template_window_boundary_keeps_slot_and_fixed_bytes() {
        Python::initialize();
        Python::attach(|py| {
            let types = ScalarTypes::new(py).unwrap();
            let context = Context {
                codec: Codec::new(resolve(None, None).unwrap().charset),
                no_backslash_escapes: false,
                vector_supported: false,
                ansi_quotes: false,
                utc_confirmed: true,
                limit: usize::MAX,
            };
            let args = py.eval(c"(7,)", None, None).unwrap();
            let budget = Control::unlimited();
            for length in [WORK_BYTES - 1, WORK_BYTES, WORK_BYTES + 1, WORK_BYTES + 3] {
                let fixed = " ".repeat(length - 2);
                let template = Template::compile(
                    format!("{fixed}%s").into_bytes(),
                    context.codec,
                    false,
                    false,
                )
                .unwrap();
                let mut rows = Rows::new(&args, false, true, &types, &budget).unwrap();
                let row = rows.next(&types, &budget).unwrap().unwrap();
                assert_eq!(
                    row.bind(&template, &types, &context, &budget).unwrap(),
                    format!("\x03{fixed}7").into_bytes()
                );
            }
        });
    }

    #[test]
    fn long_fixed_template_checks_python_during_text_and_prepared_display() {
        Python::initialize();
        Python::attach(|py| {
            let original = PyKeyboardInterrupt::new_err("interrupted during fixed SQL copy");
            let budget = InterruptDuringCopy {
                available: Cell::new(1),
                error: &original,
            };
            let unlimited = Control::unlimited();
            let types = ScalarTypes::new(py).unwrap();
            let context = Context {
                codec: Codec::new(resolve(None, None).unwrap().charset),
                no_backslash_escapes: false,
                vector_supported: false,
                ansi_quotes: false,
                utc_confirmed: true,
                limit: usize::MAX,
            };
            let sql = format!("INSERT t VALUES (/* {} */ %s)", "x".repeat(4 * WORK_BYTES));
            let mut compiler = Compiler::for_batch(sql.into_bytes(), context.codec, false, false);
            let mut template = loop {
                if let Some(template) = compiler.advance().unwrap() {
                    break template;
                }
            };
            let layout = recognize_merge(py, &mut template, &Control::unlimited())
                .unwrap()
                .unwrap();
            let args = py.eval(c"(7,)", None, None).unwrap();
            let mut rows = Rows::new(&args, false, true, &types, &unlimited).unwrap();
            let row = rows.next(&types, &unlimited).unwrap().unwrap();
            let mut output = Vec::new();
            let error = row
                .bind_repeated(
                    &template,
                    &types,
                    &context,
                    &budget,
                    &layout,
                    TextOutput {
                        bytes: &mut output,
                        conversions: None,
                    },
                )
                .unwrap_err();
            assert!(error.value(py).is(original.value(py)));
            assert_eq!(output.len(), WORK_BYTES);

            let row = rows.at(0, &types, &unlimited).unwrap();
            budget.available.set(1);
            let error = row
                .display_parameters(&template, &types, &context, &budget)
                .unwrap_err();
            assert!(error.value(py).is(original.value(py)));
            let notes: Vec<String> = error
                .value(py)
                .getattr("__notes__")
                .unwrap()
                .extract()
                .unwrap();
            assert!(
                notes
                    .iter()
                    .any(|note| note.starts_with("while binding args[0]"))
            );
        });
    }

    #[test]
    fn long_batch_row_interrupt_rolls_back_the_incomplete_push() {
        fn push_row(
            py: Python<'_>,
            budget: &dyn Checkpoint,
            blocks: &mut Blocks,
            row: &[u8],
        ) -> PyResult<bool> {
            blocks.start_row().extend_from_slice(row);
            super::push_row(py, budget, blocks)
        }
        Python::initialize();
        Python::attach(|py| {
            let original = PyKeyboardInterrupt::new_err("interrupted during row copy");
            let budget = InterruptDuringCopy {
                available: Cell::new(1),
                error: &original,
            };
            let codec = Codec::new(resolve(None, None).unwrap().charset);
            let mut compiler =
                Compiler::for_batch(b"INSERT t VALUES (%s)".to_vec(), codec, false, false);
            let mut template = compiler.advance().unwrap().unwrap();
            let layout = recognize_merge(py, &mut template, &Control::unlimited())
                .unwrap()
                .unwrap();
            let mut prepare = Blocks::prepare(&template, &layout, usize::MAX, usize::MAX).unwrap();
            let unlimited = Control::unlimited();
            let mut blocks = finish_steps(py, &unlimited, || prepare.advance()).unwrap();
            assert!(push_row(py, &unlimited, &mut blocks, b"(7)").unwrap());
            // The comma consumes one byte of the same copy window.
            budget.available.set(0);
            let boundary = vec![b'x'; WORK_BYTES - 1];
            assert!(push_row(py, &budget, &mut blocks, &boundary).unwrap());
            let error = push_row(py, &budget, &mut blocks, &vec![b'y'; WORK_BYTES]).unwrap_err();
            assert!(error.value(py).is(original.value(py)));
            assert_eq!(blocks.rows(), 2);
            let request = blocks.take().unwrap().unwrap();
            assert_eq!(
                request.strip_prefix(b"\x03INSERT t VALUES (7),"),
                Some(&boundary[..])
            );
            assert!(push_row(py, &unlimited, &mut blocks, b"(7)").unwrap());
            budget.available.set(1);
            let row = format!("('{}')", "x".repeat(4 * WORK_BYTES));
            let error = push_row(py, &budget, &mut blocks, row.as_bytes()).unwrap_err();
            assert!(error.value(py).is(original.value(py)));
            assert_eq!(blocks.rows(), 1);
            assert_eq!(blocks.take().unwrap().unwrap(), b"\x03INSERT t VALUES (7)");
        });
    }

    #[test]
    fn prepared_native_reads_nested_numpy_scalars_and_rejects_scalar_cycles() {
        Python::initialize();
        Python::attach(|py| {
            let types = ScalarTypes::new(py).unwrap();
            let context = Context {
                codec: Codec::new(resolve(None, None).unwrap().charset),
                no_backslash_escapes: false,
                vector_supported: false,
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
            let layout = recognize_merge(py, &mut template, &Control::unlimited())
                .unwrap()
                .unwrap();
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
