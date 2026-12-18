#![deny(unsafe_code)]
//! Physical-session SQL plans and server statements under the command lease.
use super::state::Facts;
use crate::{
    bind::{Context, batch::Layout, template::Template},
    protocol::prepared::Statement,
};
use std::{borrow::Cow, collections::HashMap, hash::BuildHasher, sync::Arc};

/// Independent lexer modes sharing one SQL identity.
#[derive(Clone, Copy)]
pub enum Mode {
    /// Scalar text binding.
    Text,
    /// Text VALUES merge analysis.
    Batch,
    /// Binary parameters with public markers.
    Bound,
    /// Binary execution without binding.
    Unbound,
}

/// A compiled source and its already consumed merge analysis.
pub struct Plan {
    /// Immutable binding instructions.
    pub template: Template,
    /// None also records a completed negative merge decision.
    pub layout: Option<Layout>,
}

/// Exact source, compilation policy and confirmed server context.
#[derive(Hash, PartialEq, Eq)]
pub struct Key<'a> {
    sql: Cow<'a, [u8]>,
    database: Option<Cow<'a, [u8]>>,
    mode: Cow<'a, [u8]>,
    client: Cow<'a, [u8]>,
    connection: Cow<'a, [u8]>,
    collation: Cow<'a, [u8]>,
    codec: &'static str,
    no_backslash: bool,
    ansi: bool,
    utc: bool,
    limit: usize,
}

fn copy(bytes: &[u8]) -> Option<Cow<'static, [u8]>> {
    let mut owned = Vec::new();
    owned.try_reserve_exact(bytes.len()).ok()?;
    owned.extend_from_slice(bytes);
    Some(Cow::Owned(owned))
}

impl<'a> Key<'a> {
    /// Missing facts or insufficient storage make this request uncached.
    #[must_use]
    pub fn new(sql: &'a [u8], context: &Context, facts: &'a Facts, capacity: u16) -> Option<Self> {
        if capacity == 0 || sql.len() > 65536 {
            return None;
        }
        Some(Self {
            sql: Cow::Borrowed(sql),
            database: facts.database.as_ref()?.as_deref().map(Cow::Borrowed),
            mode: Cow::Borrowed(facts.sql_mode.as_ref()?.as_bytes()),
            client: Cow::Borrowed(facts.client_charset.as_ref()?.as_bytes()),
            connection: Cow::Borrowed(facts.connection_charset.as_ref()?.as_bytes()),
            collation: Cow::Borrowed(facts.connection_collation.as_ref()?.as_bytes()),
            codec: context.codec.name(),
            no_backslash: context.no_backslash_escapes,
            ansi: context.ansi_quotes,
            utc: context.utc_confirmed,
            limit: context.limit,
        })
    }
    fn freeze(&self) -> Option<Key<'static>> {
        Some(Key {
            sql: copy(&self.sql)?,
            database: match &self.database {
                Some(db) => Some(copy(db)?),
                None => None,
            },
            mode: copy(&self.mode)?,
            client: copy(&self.client)?,
            connection: copy(&self.connection)?,
            collation: copy(&self.collation)?,
            codec: self.codec,
            no_backslash: self.no_backslash,
            ansi: self.ansi,
            utc: self.utc,
            limit: self.limit,
        })
    }
}

struct Server {
    info: Statement,
    request: Arc<Vec<u8>>,
    dirty: bool,
    token: u64,
}
#[derive(Clone, Copy)]
struct Active {
    slot: Option<usize>,
    token: u64,
    id: u32,
    dirty: bool,
}

struct Entry {
    key: Key<'static>,
    plans: [Option<Plan>; 4],
    server: Option<Server>,
    prev: Option<usize>,
    next: Option<usize>,
}

/// A fixed emergency release slot covers both eviction and uncached execution.
/// Each command drains it before installing another server statement.
#[derive(Default)]
pub struct Cache {
    index: HashMap<u64, usize>,
    entries: Vec<Entry>,
    head: Option<usize>,
    tail: Option<usize>,
    handles: usize,
    release: Option<u32>,
    // An execution error can arrive while the previous eviction still awaits CLOSE.
    invalidated: Option<u32>,
    sequence: u64,
    current: Option<Active>,
    #[cfg(test)]
    fail_reservation: bool,
}

pub(super) fn enqueue_release(
    pending: &mut Vec<u32>,
    id: u32,
) -> Result<(), std::collections::TryReserveError> {
    if !pending.contains(&id) {
        pending.try_reserve(1)?;
        pending.push(id);
    }
    Ok(())
}

impl Cache {
    fn unlink(&mut self, i: usize) {
        let (prev, next) = (self.entries[i].prev, self.entries[i].next);
        if let Some(p) = prev {
            self.entries[p].next = next;
        } else {
            self.head = next;
        }
        if let Some(n) = next {
            self.entries[n].prev = prev;
        } else {
            self.tail = prev;
        }
    }
    fn promote(&mut self, i: usize) {
        if self.head == Some(i) {
            return;
        }
        self.unlink(i);
        self.link(i);
    }
    fn link(&mut self, i: usize) {
        self.entries[i].prev = None;
        self.entries[i].next = self.head;
        if let Some(h) = self.head {
            self.entries[h].prev = Some(i);
        } else {
            self.tail = Some(i);
        }
        self.head = Some(i);
    }
    fn find(&self, key: &Key<'_>) -> Option<usize> {
        let i = *self.index.get(&self.index.hasher().hash_one(key))?;
        (self.entries[i].key == *key).then_some(i)
    }
    fn insert(&mut self, key: Key<'_>, capacity: u16) -> Option<usize> {
        let hash = self.index.hasher().hash_one(&key);
        if let Some(&i) = self.index.get(&hash) {
            // A hash collision bypasses retention, never equality checking.
            return (self.entries[i].key == key).then_some(i);
        }
        if capacity == 0 {
            return None;
        }
        // Reserve before any eviction, including a table rehash caused by tombstones.
        #[cfg(test)]
        if self.fail_reservation {
            self.index.try_reserve(usize::MAX).ok()?;
        }
        self.index.try_reserve(1).ok()?;
        let entry = Entry {
            key: key.freeze()?,
            plans: [const { None }; 4],
            server: None,
            prev: None,
            next: None,
        };
        let i = if self.entries.len() < usize::from(capacity) {
            self.entries.try_reserve(1).ok()?;
            self.entries.push(entry);
            self.entries.len() - 1
        } else {
            let i = self.tail?;
            if self.release.is_some() && self.entries[i].server.is_some() {
                return None;
            }
            self.unlink(i);
            let old = std::mem::replace(&mut self.entries[i], entry);
            self.index.remove(&self.index.hasher().hash_one(&old.key));
            if let Some(server) = old.server {
                self.handles -= 1;
                self.release = Some(server.info.id);
            }
            i
        };
        self.index.insert(hash, i);
        self.link(i);
        Some(i)
    }
    /// Lend a compiled plan to the exclusive command owner.
    pub fn take(&mut self, key: &Key<'_>, mode: Mode) -> Option<Plan> {
        let i = self.find(key)?;
        self.entries[i].plans[mode as usize].take()
    }
    /// Publish only completed plans. A failed PREPARE may restore an existing slot only.
    pub fn store(
        &mut self,
        context: &Context,
        facts: &Facts,
        capacity: u16,
        mode: Mode,
        plan: Plan,
        success: bool,
    ) {
        let Some(key) = Key::new(plan.template.source(), context, facts, capacity) else {
            return;
        };
        let slot = if success {
            self.insert(key, capacity)
        } else {
            self.find(&key)
        };
        if let Some(i) = slot {
            self.entries[i].plans[mode as usize] = Some(plan);
            if success {
                self.promote(i);
            }
        }
    }
    /// Select a handle only for the exact final PREPARE bytes.
    pub fn resolve(&mut self, key: &Key<'_>, request: &[u8], parameters: u16) -> Option<u32> {
        let i = self.find(key)?;
        let server = self.entries[i].server.as_mut()?;
        if server.request.as_slice() != request || server.info.parameters != parameters {
            return None;
        }
        self.sequence = self.sequence.checked_add(1)?;
        server.token = self.sequence;
        let id = server.info.id;
        self.current = Some(Active {
            slot: Some(i),
            token: server.token,
            id,
            dirty: server.dirty,
        });
        self.promote(i);
        Some(id)
    }
    /// Register a synchronized one-shot handle before the next host checkpoint.
    pub(super) fn prepared(&mut self, id: u32, dirty: bool) {
        self.release = Some(id);
        self.sequence = self.sequence.saturating_add(1);
        self.current = Some(Active {
            slot: None,
            token: self.sequence,
            id,
            dirty,
        });
    }
    /// Commit only after successful preparation and parameter validation.
    pub fn install(&mut self, key: Key<'_>, capacity: u16, info: Statement, request: Arc<Vec<u8>>) {
        let Some(Active {
            slot: None,
            token,
            id,
            dirty,
        }) = self.current
        else {
            return;
        };
        if id != info.id || request.len() > 65537 {
            return;
        }

        if token == u64::MAX {
            return;
        }
        self.release = None;
        let Some(i) = self.insert(key, capacity) else {
            self.release = Some(id);
            return;
        };

        if let Some(old) = self.entries[i].server.replace(Server {
            info,
            request,
            dirty,
            token,
        }) {
            self.release = Some(old.info.id);
        } else {
            self.handles += 1;
        }
        self.current = Some(Active {
            slot: Some(i),
            token,
            id,
            dirty,
        });
        self.promote(i);
    }
    /// Number of live retained server statements.
    #[must_use]
    pub fn handles(&self) -> usize {
        self.handles
    }
    /// Take the next release only at a safe wire boundary.
    pub fn release(&mut self) -> Option<u32> {
        self.release.take().or_else(|| self.invalidated.take())
    }
    pub(super) fn active(&self) -> Option<(u32, bool)> {
        self.current.map(|current| (current.id, current.dirty))
    }
    pub(super) fn execution(&self) -> Option<(u64, u32)> {
        self.current.map(|current| (current.token, current.id))
    }
    pub(super) fn invalidate(&mut self, execution: (u64, u32)) {
        if self.execution() != Some(execution) {
            return;
        }
        let id = execution.1;
        let Some(Active { slot, token, .. }) = self.current else {
            return;
        };

        if let Some(i) = slot {
            if self.entries[i]
                .server
                .as_ref()
                .is_none_or(|s| s.token != token)
            {
                return;
            }
            self.entries[i].server = None;
            self.handles -= 1;
        }
        // A nested EXECUTE can report 1243 while the outer ID is still live.
        // One-shot IDs already own a release slot. Preserve any unrelated eviction.
        if self.release != Some(id) {
            self.invalidated = Some(id);
        }
        self.current = None;
    }
    pub(super) fn closed(&mut self, id: u32) {
        if self.release == Some(id) {
            self.release = None;
        }
        if self.invalidated == Some(id) {
            self.invalidated = None;
        }
        if self.active().is_some_and(|(current, _)| current == id) {
            self.current = None;
        }
    }
    pub(super) fn handoff(&mut self, pending: &mut Vec<u32>) {
        self.current = None;
        // Only IDs that could not be queued travel inline with the wire.
        for slot in [&mut self.release, &mut self.invalidated] {
            if let Some(id) = *slot
                && enqueue_release(pending, id).is_ok()
            {
                *slot = None;
            }
        }
    }
    pub(super) fn reset(&mut self) {
        for entry in &mut self.entries {
            entry.server = None;
        }
        self.handles = 0;
        self.current = None;
        self.release = None;
        self.invalidated = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{bind::template::Compiler, charset, session::initialize::Confirmed};
    use mysql_common::constants::StatusFlags;

    fn facts() -> Facts {
        Facts::from(Confirmed {
            status: StatusFlags::SERVER_STATUS_AUTOCOMMIT,
            database: Some("db".into()),
            time_zone: "+00:00".into(),
            sql_mode: String::new(),
            encoding: charset::resolve(None, None).unwrap(),
            server_timeouts: [1; 4],
            server_packet_limit: 1 << 20,
        })
    }

    fn key(sql: &[u8]) -> Key<'static> {
        let facts = facts();
        Key::new(
            sql,
            &facts.execution_context(65536).unwrap().binding,
            &facts,
            2,
        )
        .unwrap()
        .freeze()
        .unwrap()
    }

    fn prepare(cache: &mut Cache, sql: &[u8], id: u32, request: &[u8]) {
        let info = Statement {
            id,
            parameters: 1,
            columns: 1,
            warnings: 0,
        };
        cache.prepared(id, false);
        cache.install(key(sql), 2, info, Arc::new(request.to_vec()));
    }

    #[test]
    fn eligibility_and_all_ten_dimensions() {
        let facts = facts();
        let context = facts.execution_context(65536).unwrap().binding;
        let sql = vec![b'x'; 65537];
        assert!(Key::new(&sql[..65536], &context, &facts, 1).is_some());
        assert!(Key::new(&sql, &context, &facts, 1).is_none());
        assert!(Key::new(b"x", &context, &facts, 0).is_none());
        let mut cache = Cache::default();
        prepare(&mut cache, b"x", 1, b"request");
        assert_eq!(cache.resolve(&key(b"y"), b"request", 1), None);
        for dimension in 0..10 {
            let mut changed_facts = self::facts();
            let mut binding = changed_facts.execution_context(65536).unwrap().binding;
            match dimension {
                0 => {
                    let latin1 = charset::resolve(Some("latin1"), None).unwrap();
                    binding.codec = charset::codec::Codec::new(latin1.charset);
                }
                1 => changed_facts.database = Some(None),
                2 => changed_facts.sql_mode = Some("NO_ZERO_DATE".into()),
                3 => changed_facts.client_charset = Some("latin1".into()),
                4 => changed_facts.connection_charset = Some("latin1".into()),
                5 => changed_facts.connection_collation = Some("utf8mb4_bin".into()),
                6 => binding.no_backslash_escapes = true,
                7 => binding.ansi_quotes = true,
                8 => binding.utc_confirmed = false,
                _ => binding.limit += 1,
            }
            let changed = Key::new(b"x", &binding, &changed_facts, 2).unwrap();
            assert_eq!(cache.resolve(&changed, b"request", 1), None, "{dimension}");
            assert_eq!(cache.resolve(&key(b"x"), b"request", 1), Some(1));
        }
    }

    #[test]
    fn promotion_eviction_and_failed_allocation_leave_ownership_exact() {
        let mut cache = Cache::default();
        prepare(&mut cache, b"a", 1, b"a");
        prepare(&mut cache, b"b", 2, b"b");
        assert_eq!(cache.resolve(&key(b"a"), b"a", 1), Some(1));
        cache.fail_reservation = true;
        prepare(&mut cache, b"c", 3, b"c");
        assert_eq!(cache.release(), Some(3));
        assert_eq!(cache.handles(), 2);
        cache.fail_reservation = false;
        prepare(&mut cache, b"c", 4, b"c");
        assert_eq!(cache.release(), Some(2));
        assert_eq!(cache.release(), None);
        assert!(cache.find(&key(b"b")).is_none());
        assert_eq!(cache.resolve(&key(b"a"), b"a", 1), Some(1));
    }

    #[test]
    fn replacement_commits_only_after_prepare_and_stale_token_cannot_erase_it() {
        let mut cache = Cache::default();
        prepare(&mut cache, b"source", 8, b"SELECT ABS(?)");
        let old = cache.execution().unwrap();
        let source = key(b"source");
        assert_eq!(cache.resolve(&source, b"SELECT CEIL(?)", 1), None);
        // A 1461 or syntax ERR never acknowledges a new statement.
        assert_eq!(cache.release(), None);
        assert_eq!(cache.resolve(&source, b"SELECT ABS(?)", 1), Some(8));
        cache.invalidate(old);
        assert_eq!(cache.handles(), 1);
        prepare(&mut cache, b"source", 9, b"SELECT CEIL(?)");
        cache.invalidate(old);
        assert_eq!(cache.resolve(&source, b"SELECT CEIL(?)", 1), Some(9));
        cache.invalidate(cache.execution().unwrap());
        assert_eq!(cache.handles(), 0);
        assert_eq!(cache.release(), Some(8));
        assert_eq!(cache.release(), Some(9));
        assert_eq!(cache.release(), None);
        prepare(&mut cache, b"source", 10, b"SELECT CEIL(?)");
        cache.invalidate(cache.execution().unwrap());
        assert_eq!(cache.release(), Some(10));
        assert_eq!(cache.release(), None);
        assert_eq!(cache.handles(), 0);
    }

    #[test]
    fn invalidation_releases_once_and_reset_discards_both_pending_ids() {
        let mut cache = Cache::default();
        cache.prepared(1, false);
        let old = cache.execution().unwrap();
        cache.invalidate(old);
        cache.invalidate(old);
        assert_eq!(cache.release(), Some(1));
        assert_eq!(cache.release(), None);

        prepare(&mut cache, b"a", 2, b"a");
        prepare(&mut cache, b"b", 3, b"b");
        prepare(&mut cache, b"c", 4, b"c");
        let stale = cache.execution().unwrap();
        cache.invalidate(stale);
        assert_eq!(cache.release, Some(2));
        assert_eq!(cache.invalidated, Some(4));
        cache.reset();
        prepare(&mut cache, b"c", 4, b"c");
        cache.invalidate(stale);
        assert_eq!(cache.release(), None);
        assert_eq!(cache.resolve(&key(b"c"), b"c", 1), Some(4));
    }

    #[test]
    fn handoff_keeps_one_copy_of_an_externally_deferred_statement() {
        let mut cache = Cache::default();
        cache.prepared(7, false);
        let mut pending = vec![7, 8];
        cache.handoff(&mut pending);
        assert_eq!(pending, [7, 8]);
        assert_eq!(cache.release(), None);
        assert_eq!(cache.active(), None);
    }

    #[test]
    fn external_close_clears_only_matching_inline_releases() {
        let mut cache = Cache::default();
        cache.prepared(7, false);
        cache.closed(7);
        assert_eq!(cache.active(), None);
        assert_eq!(cache.release(), None);

        prepare(&mut cache, b"a", 8, b"a");
        prepare(&mut cache, b"a", 9, b"b");
        cache.invalidate(cache.execution().unwrap());
        cache.closed(9);
        let mut pending = Vec::new();
        cache.handoff(&mut pending);
        assert_eq!(pending, [8]);
        assert_eq!(cache.release(), None);
    }

    #[test]
    fn reset_preserves_consumed_batch_layout_and_removes_server_state() {
        let facts = facts();
        let context = facts.execution_context(65536).unwrap().binding;
        for sql in ["INSERT INTO t VALUES (%s)", "SELECT %s"] {
            let mut cache = Cache::default();
            let mut compiler =
                Compiler::for_batch(sql.as_bytes().to_vec(), context.codec, false, false);
            let mut template = loop {
                if let Some(template) = compiler.advance().unwrap() {
                    break template;
                }
            };
            let layout = template.merge_cursor().step(4096).unwrap();
            let merged = sql.starts_with("INSERT");
            assert_eq!(layout.is_some(), merged);
            let source = template.source().as_ptr();
            cache.store(
                &context,
                &facts,
                2,
                Mode::Batch,
                Plan { template, layout },
                true,
            );
            prepare(&mut cache, sql.as_bytes(), 11, b"request");
            assert_eq!(cache.entries.len(), 1);
            cache.reset();
            assert_eq!(cache.handles(), 0);
            assert!(cache.release().is_none());
            let identity = key(sql.as_bytes());
            assert_eq!(cache.resolve(&identity, b"request", 1), None);
            for _ in 0..3 {
                let plan = cache.take(&identity, Mode::Batch).unwrap();
                assert_eq!(plan.template.source().as_ptr(), source);
                assert_eq!(plan.layout.is_some(), merged);
                cache.store(&context, &facts, 2, Mode::Batch, plan, true);
            }
        }
    }
}
