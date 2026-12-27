#![deny(unsafe_code)]
//! Physical-session SQL plans and server statements under the command lease.
use super::state::Facts;
use crate::{
    bind::{Context, batch::Layout, template::Template},
    protocol::prepared::Statement,
};
use std::{
    borrow::Cow,
    hash::{BuildHasher, Hash, Hasher, RandomState},
    sync::Arc,
};

const MAX_PLAN: usize = 512 * 1024;
const MAX_CACHE: usize = 4 * 1024 * 1024;
const ARC_HEADER: usize = 2 * size_of::<usize>();

fn buffer_bytes(buffer: &Vec<u8>) -> usize {
    ARC_HEADER + size_of::<Vec<u8>>() + buffer.capacity()
}

enum Sql<'a> {
    Borrowed(&'a [u8]),
    Shared(Arc<Vec<u8>>),
}

impl Sql<'_> {
    fn bytes(&self) -> &[u8] {
        match self {
            Self::Borrowed(bytes) => bytes,
            Self::Shared(bytes) => bytes,
        }
    }

    fn share(&self) -> Option<Arc<Vec<u8>>> {
        match self {
            Self::Shared(bytes) => Some(Arc::clone(bytes)),
            Self::Borrowed(bytes) => Some(Arc::new(copy(bytes)?.into_owned())),
        }
    }
}

impl Hash for Sql<'_> {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.bytes().hash(state);
    }
}
impl PartialEq for Sql<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.bytes() == other.bytes()
    }
}
impl Eq for Sql<'_> {}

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
    sql: Sql<'a>,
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
            sql: Sql::Borrowed(sql),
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
    fn heap_bytes(&self) -> usize {
        let source = match &self.sql {
            Sql::Shared(bytes) => buffer_bytes(bytes),
            Sql::Borrowed(bytes) => ARC_HEADER + size_of::<Vec<u8>>() + bytes.len(),
        };
        let context = [&self.mode, &self.client, &self.connection, &self.collation]
            .into_iter()
            .chain(self.database.as_ref())
            .map(|field| match field {
                Cow::Owned(bytes) => bytes.capacity(),
                Cow::Borrowed(bytes) => bytes.len(),
            })
            .sum::<usize>();
        source + context
    }

    fn freeze(&self) -> Option<Key<'static>> {
        Some(Key {
            sql: Sql::Shared(self.sql.share()?),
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

impl Plan {
    fn heap_bytes(&self) -> usize {
        ARC_HEADER + size_of::<Self>() + self.template.heap_bytes()
    }
}

struct Slot {
    hash: u64,
    key: Key<'static>,
    plans: [Option<Arc<Plan>>; 4],
    server: Option<Server>,
    prev: Option<usize>,
    next: Option<usize>,
}

impl Slot {
    fn plan_bytes(&self) -> usize {
        self.plans
            .iter()
            .flatten()
            .map(|plan| plan.heap_bytes())
            .sum()
    }

    fn client_bytes(&self) -> usize {
        self.key.heap_bytes() + self.plan_bytes()
    }
}

type Index = (u64, usize);

/// A fixed emergency release slot covers both eviction and uncached execution.
/// Each command drains it before installing another server statement.
#[derive(Default)]
pub struct Cache {
    // A sorted hash index makes the allocation bound exact, including after churn.
    hasher: RandomState,
    index: Vec<Index>,
    entries: Vec<Slot>,
    bytes: usize,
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
    fn position(&self, hash: u64) -> usize {
        self.index
            .partition_point(|&(candidate, _)| candidate < hash)
    }

    fn slot(&self, hash: u64) -> Option<usize> {
        let &(candidate, i) = self.index.get(self.position(hash))?;
        (candidate == hash).then_some(i)
    }

    fn find(&self, key: &Key<'_>) -> Option<usize> {
        let i = self.slot(self.hasher.hash_one(key))?;
        (self.entries[i].key == *key).then_some(i)
    }

    // Structural removal only. The caller commits the dry-run total or the reset debit.
    fn remove(&mut self, i: usize) {
        self.unlink(i);
        let position = self.position(self.entries[i].hash);
        self.index.remove(position);
        let old = self.entries.swap_remove(i);
        self.handles -= usize::from(old.server.is_some());
        if let Some(active) = &mut self.current {
            if active.slot == Some(i) {
                self.current = None;
            } else if active.slot == Some(self.entries.len()) {
                active.slot = Some(i);
            }
        }
        if let Some(moved) = self.entries.get(i) {
            let (prev, next) = (moved.prev, moved.next);
            let position = self.position(moved.hash);
            self.index[position].1 = i;
            if let Some(prev) = prev {
                self.entries[prev].next = Some(i);
            } else {
                self.head = Some(i);
            }
            if let Some(next) = next {
                self.entries[next].prev = Some(i);
            } else {
                self.tail = Some(i);
            }
        }
    }

    // Count only cache owners. Planner and exchange references may outlive
    // every slot, and equal request bytes can belong to different allocations.
    fn request_charge(&self, request: &Arc<Vec<u8>>, excluding: Option<usize>) -> usize {
        if self.entries.iter().enumerate().any(|(i, slot)| {
            Some(i) != excluding
                && slot
                    .server
                    .as_ref()
                    .is_some_and(|server| Arc::ptr_eq(&server.request, request))
        }) {
            0
        } else {
            buffer_bytes(request)
        }
    }

    // Replacement and eviction share one CLOSE slot. Thus at most one server
    // leaves in a dry run, and the incoming request can itself keep it live.
    fn departing_bytes(
        &self,
        i: usize,
        request: &Arc<Vec<u8>>,
        incoming: Option<&Arc<Vec<u8>>>,
    ) -> usize {
        if incoming.is_some_and(|new| Arc::ptr_eq(request, new)) {
            0
        } else {
            self.request_charge(request, Some(i))
        }
    }

    // Only a successful server install can transfer its one-shot release slot.
    fn admit(
        &mut self,
        key: &Key<'_>,
        capacity: u16,
        added: usize,
        incoming: Option<&Arc<Vec<u8>>>,
    ) -> Option<usize> {
        let capacity = usize::from(capacity);
        let hash = self.hasher.hash_one(key);
        let existing = self.slot(hash);
        if capacity == 0 || existing.is_some_and(|i| self.entries[i].key != *key) {
            return None;
        }
        let mut total = self.bytes.checked_add(added)?;
        let mut release = self.release;
        if let Some(request) = incoming {
            total = total.checked_add(self.request_charge(request, None))?;
            release = None;
            if let Some(i) = existing
                && let Some(old) = &self.entries[i].server
            {
                total -= self.departing_bytes(i, &old.request, incoming);
                release = Some(old.info.id);
            }
        }
        let mut count = self.entries.len();
        let mut fresh = None;
        let mut growth = None;
        if existing.is_none() {
            if key.heap_bytes() > MAX_CACHE || added > MAX_CACHE {
                return None;
            }
            let frozen = key.freeze()?;
            total = total.checked_add(frozen.heap_bytes())?;
            fresh = Some(frozen);
            count += 1;
            // Stage both containers separately from live state. If growth alone
            // would exceed the budget, reuse a victim's slot instead.
            let old = self.entries.capacity() * size_of::<Slot>()
                + self.index.capacity() * size_of::<Index>();
            if count <= capacity
                && (count > self.entries.capacity() || count > self.index.capacity())
            {
                let target = count.next_power_of_two().min(capacity);
                let projected = total - old + target * (size_of::<Slot>() + size_of::<Index>());
                if projected <= MAX_CACHE {
                    let mut entries = Vec::<Slot>::new();
                    let mut index = Vec::<Index>::new();
                    entries.try_reserve_exact(target).ok()?;
                    #[cfg(test)]
                    if self.fail_reservation {
                        index.try_reserve_exact(usize::MAX).ok()?;
                    }
                    index.try_reserve_exact(target).ok()?;
                    total = total - old
                        + entries.capacity() * size_of::<Slot>()
                        + index.capacity() * size_of::<Index>();
                    if total > MAX_CACHE {
                        return None;
                    }
                    growth = Some((entries, index));
                }
            }
        }
        let slots = if growth.is_some() {
            capacity
        } else {
            capacity
                .min(self.entries.capacity())
                .min(self.index.capacity())
        };
        let mut victims = Vec::new();
        let mut cursor = self.tail;
        while count > slots || total > MAX_CACHE {
            let i = cursor?;
            let slot = &self.entries[i];
            cursor = slot.prev;
            if Some(i) == existing {
                continue;
            }
            let strip = slot.server.is_some() && release.is_some();
            if strip {
                let bytes = slot.plan_bytes();
                if bytes == 0 || total <= MAX_CACHE {
                    continue;
                }
                total -= bytes;
            } else {
                if let Some(server) = &slot.server {
                    total -= self.departing_bytes(i, &server.request, incoming);
                    release = Some(server.info.id);
                }
                count -= 1;
                total -= slot.client_bytes();
            }
            victims.try_reserve(1).ok()?;
            victims.push((slot.hash, strip));
        }
        #[cfg(test)]
        if self.fail_reservation {
            victims.try_reserve(usize::MAX).ok()?;
        }

        // Commit. Hashes are unique in the index and remain stable across
        // swap_remove. All pushes below fit the verified allocation.
        if let Some((mut entries, mut index)) = growth {
            entries.append(&mut self.entries);
            index.append(&mut self.index);
            self.entries = entries;
            self.index = index;
        }
        for (victim, strip) in victims {
            let i = self.index[self.position(victim)].1;
            if strip {
                self.entries[i].plans = Default::default();
            } else {
                self.remove(i);
            }
        }
        let position = self.position(hash);
        let i = if let Some(key) = fresh {
            let i = self.entries.len();
            self.entries.push(Slot {
                hash,
                key,
                plans: Default::default(),
                server: None,
                prev: None,
                next: None,
            });
            self.index.insert(position, (hash, i));
            self.link(i);
            i
        } else {
            let i = self.index[position].1;
            self.promote(i);
            i
        };
        self.bytes = total;
        self.release = release;
        Some(i)
    }

    /// Borrow immutable instructions without removing them during execution.
    pub fn lookup(&mut self, key: &Key<'_>, mode: Mode) -> Option<Arc<Plan>> {
        let i = self.find(key)?;
        let plan = Arc::clone(self.entries[i].plans[mode as usize].as_ref()?);
        self.promote(i);
        Some(plan)
    }

    /// Publish a completed plan after all mutable merge analysis has ended.
    pub fn store(
        &mut self,
        context: &Context,
        facts: &Facts,
        capacity: u16,
        mode: Mode,
        mut plan: Plan,
    ) {
        // A bypassed PREPARE must leave the entire prior cache intact.
        if self.current.is_some_and(|active| active.slot.is_none())
            && matches!(mode, Mode::Bound | Mode::Unbound)
        {
            return;
        }
        let Some(key) = Key::new(plan.template.source(), context, facts, capacity) else {
            return;
        };
        let existing = self.find(&key).map(|i| &self.entries[i]);
        let resident = if let Some(slot) = existing {
            if slot.plans[mode as usize].is_some() {
                return;
            }
            slot.key.sql.share()
        } else {
            None
        };
        let source = plan.template.freeze(resident);
        let Some(mut key) = Key::new(&source, context, facts, capacity) else {
            return;
        };
        key.sql = Sql::Shared(Arc::clone(&source));
        let added = plan.heap_bytes();
        if key.heap_bytes() + added > MAX_PLAN {
            return;
        }
        let plan = Arc::new(plan);
        if let Some(i) = self.admit(&key, capacity, added, None) {
            self.entries[i].plans[mode as usize] = Some(plan);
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
        if id != info.id || self.release != Some(id) || request.len() > 65537 {
            return;
        }

        if token == u64::MAX {
            return;
        }
        let Some(i) = self.admit(&key, capacity, 0, Some(&request)) else {
            return;
        };
        self.handles += usize::from(self.entries[i].server.is_none());
        self.entries[i].server = Some(Server {
            info,
            request,
            dirty,
            token,
        });
        self.current = Some(Active {
            slot: Some(i),
            token,
            id,
            dirty,
        });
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
            self.clear_server(i);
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
    fn clear_server(&mut self, i: usize) {
        if let Some(server) = self.entries[i].server.take() {
            self.bytes -= self.request_charge(&server.request, None);
            self.handles -= 1;
        }
        if self.entries[i].plans.iter().all(Option::is_none) {
            self.bytes -= self.entries[i].client_bytes();
            self.remove(i);
        }
    }

    pub(super) fn reset(&mut self) {
        for i in (0..self.entries.len()).rev() {
            self.clear_server(i);
        }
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
            cache.store(&context, &facts, 2, Mode::Batch, Plan { template, layout });
            prepare(&mut cache, sql.as_bytes(), 11, b"request");
            assert_eq!(cache.entries.len(), 1);
            cache.reset();
            assert_eq!(cache.handles(), 0);
            assert!(cache.release().is_none());
            let identity = key(sql.as_bytes());
            assert_eq!(cache.resolve(&identity, b"request", 1), None);
            for _ in 0..3 {
                let plan = cache.lookup(&identity, Mode::Batch).unwrap();
                assert_eq!(plan.template.source().as_ptr(), source);
                assert_eq!(plan.layout.is_some(), merged);
                assert!(Arc::ptr_eq(
                    &plan,
                    &cache.lookup(&identity, Mode::Batch).unwrap()
                ));
            }
        }
    }

    fn verify(cache: &Cache) {
        use std::collections::HashSet;
        let mut bytes = cache.entries.capacity() * size_of::<Slot>()
            + cache.index.capacity() * size_of::<Index>();
        let mut shared = HashSet::new();
        let mut handles = HashSet::new();
        let header = 2 * size_of::<usize>();
        let mut charge = |buffer: &Arc<Vec<u8>>| {
            if shared.insert(Arc::as_ptr(buffer)) {
                header + size_of::<Vec<u8>>() + buffer.capacity()
            } else {
                0
            }
        };
        assert_eq!(cache.index.len(), cache.entries.len());
        let mut previous = None;
        let mut cursor = cache.head;
        let mut seen = HashSet::new();
        while let Some(i) = cursor {
            assert!(seen.insert(i));
            let slot = &cache.entries[i];
            assert_eq!(slot.prev, previous);
            assert_eq!(cache.find(&slot.key), Some(i));
            previous = cursor;
            cursor = slot.next;
            let key = &slot.key;
            let Sql::Shared(source) = &key.sql else {
                panic!("borrowed resident SQL")
            };
            bytes += charge(source);
            for field in [&key.mode, &key.client, &key.connection, &key.collation]
                .into_iter()
                .chain(key.database.as_ref())
            {
                let Cow::Owned(value) = field else {
                    panic!("borrowed resident context")
                };
                bytes += value.capacity();
            }
            for plan in slot.plans.iter().flatten() {
                let (sql, storage) = plan.template.retained_storage();
                assert!(Arc::ptr_eq(source, sql));
                bytes += charge(sql) + header + size_of::<Plan>() + storage;
            }
            if let Some(server) = &slot.server {
                assert!(handles.insert(server.info.id));
                bytes += charge(&server.request);
            } else {
                assert!(slot.plans.iter().any(Option::is_some));
            }
        }
        assert_eq!(previous, cache.tail);
        assert_eq!(seen.len(), cache.entries.len());
        assert_eq!(handles.len(), cache.handles());
        assert_eq!(bytes, cache.bytes);
        assert!(bytes <= 4 * 1024 * 1024);
    }

    fn compile(sql: Vec<u8>, context: &Context, mode: Mode) -> Plan {
        let mut compiler = match mode {
            Mode::Text => Compiler::new,
            Mode::Batch => Compiler::for_batch,
            Mode::Bound => Compiler::for_prepared,
            Mode::Unbound => Compiler::for_unbound_prepared,
        }(sql, context.codec, false, false);
        let mut template = compiler.advance().unwrap().unwrap();
        let layout = template.merge_cursor().step(4096).unwrap();
        Plan { template, layout }
    }

    #[test]
    fn eligible_long_templates_evict_after_short_statement_high_water() {
        let facts = facts();
        let context = facts.execution_context(65536).unwrap().binding;
        let mut cache = Cache::default();
        let retain = |cache: &mut Cache, sql: Vec<u8>| {
            cache.store(
                &context,
                &facts,
                4096,
                Mode::Text,
                compile(sql, &context, Mode::Text),
            );
        };
        retain(&mut cache, vec![b'x'; 65537]);
        assert_eq!(cache.bytes, 0);
        for n in 0..2048 {
            retain(&mut cache, format!("SELECT {n}").into_bytes());
        }
        assert_eq!(cache.entries.len(), 2048);
        verify(&cache);
        for n in 0..62 {
            let mut sql = vec![b' '; 65536];
            let prefix = format!("SELECT {n}{}", ",%s".repeat(60));
            sql[..prefix.len()].copy_from_slice(prefix.as_bytes());
            let identity = key(&sql);
            retain(&mut cache, sql);
            let slot = &cache.entries[cache.find(&identity).unwrap()];
            assert!((65 * 1024..66 * 1024).contains(&slot.client_bytes()));
            verify(&cache);
        }
        assert!(cache.find(&key(b"SELECT 0")).is_none());
        assert!(cache.entries.len() < 62);
        assert!(
            cache
                .entries
                .iter()
                .all(|slot| slot.key.sql.bytes().len() == 65536)
        );
    }

    #[test]
    fn shared_modes_survive_borrow_drop_and_reset_with_exact_plan_limit() {
        let facts = facts();
        let context = facts.execution_context(65536).unwrap().binding;
        let mut cache = Cache::default();
        let sql = b"INSERT INTO t VALUES (%s)";
        let identity = key(sql);
        for mode in [Mode::Text, Mode::Batch, Mode::Bound, Mode::Unbound] {
            cache.store(
                &context,
                &facts,
                2,
                mode,
                compile(sql.to_vec(), &context, mode),
            );
            let borrowed = cache.lookup(&identity, mode).unwrap();
            verify(&cache);
            drop(borrowed);
            assert!(cache.lookup(&identity, mode).is_some());
        }
        let bytes = cache.bytes;
        prepare(&mut cache, sql, 1, b"request");
        prepare(&mut cache, b"shell", 2, b"other");
        verify(&cache);
        cache.reset();
        verify(&cache);
        assert_eq!(cache.entries.len(), 1);
        assert!(cache.entries[0].plans.iter().all(Option::is_some));
        assert_eq!(cache.bytes, bytes + size_of::<Slot>() + size_of::<Index>());

        let probe = compile(sql.to_vec(), &context, Mode::Text);
        let overhead = identity.heap_bytes() - sql.len() + probe.heap_bytes();
        for extra in [0, 1] {
            let mut cache = Cache::default();
            let mut padded = Vec::with_capacity(512 * 1024 - overhead + extra);
            padded.extend_from_slice(sql);
            cache.store(
                &context,
                &facts,
                2,
                Mode::Text,
                compile(padded, &context, Mode::Text),
            );
            assert_eq!(cache.lookup(&identity, Mode::Text).is_some(), extra == 0);
            verify(&cache);
        }
    }

    fn install(cache: &mut Cache, sql: &[u8], id: u32, request: Vec<u8>) {
        cache.prepared(id, false);
        cache.install(
            key(sql),
            64,
            Statement {
                id,
                parameters: 0,
                columns: 1,
                warnings: 0,
            },
            Arc::new(request),
        );
    }

    #[test]
    fn prepared_pressure_commits_one_close_or_keeps_the_one_shot() {
        let mut cache = Cache::default();
        let mut sql = vec![b' '; 61 * 1024];
        for id in 1..=34 {
            let prefix = format!("SELECT {id:02}");
            sql[..prefix.len()].copy_from_slice(prefix.as_bytes());
            install(&mut cache, &sql, id, [&[0x16], &sql[..]].concat());
            assert_eq!(cache.release(), (id == 34).then_some(1));
            assert_eq!(cache.release(), None);
            assert_eq!(cache.handles(), (id as usize).min(33));
            assert!(cache.find(&key(&sql)).is_some());
            verify(&cache);
        }

        let snapshot = |cache: &Cache| {
            let mut ids = Vec::new();
            let mut next = cache.head;
            while let Some(i) = next {
                ids.push(cache.entries[i].server.as_ref().unwrap().info.id);
                next = cache.entries[i].next;
            }
            (ids, cache.bytes, cache.index.clone())
        };
        let before = snapshot(&cache);
        for (id, fail, size) in [(35, true, 61 * 1024), (36, false, 256 * 1024)] {
            cache.fail_reservation = fail;
            let mut request = Vec::with_capacity(size);
            request.extend_from_slice(b"\x16SELECT 35");
            let mut new_sql = sql.clone();
            new_sql[..9].copy_from_slice(b"SELECT 35");
            install(&mut cache, &new_sql, id, request);
            assert_eq!(cache.active(), Some((id, false)));
            assert!(cache.current.unwrap().slot.is_none());
            assert_eq!(cache.release, Some(id));
            assert_eq!(cache.invalidated, None);
            assert_eq!(snapshot(&cache), before);
            cache.invalidate(cache.execution().unwrap());
            assert_eq!(cache.release(), Some(id));
            assert_eq!(cache.release(), None);
            verify(&cache);
        }

        // A same-key replacement already consumes the only available CLOSE.
        let mut request = Vec::with_capacity(256 * 1024);
        request.extend_from_slice(b"\x16SELECT 34");
        install(&mut cache, &sql, 37, request);
        assert_eq!(cache.release(), Some(37));
        assert_eq!(snapshot(&cache), before);
        let slot = &cache.entries[cache.find(&key(&sql)).unwrap()];
        let old = slot.server.as_ref().unwrap().request.capacity();
        let mut exact = Vec::with_capacity(4 * 1024 * 1024 - cache.bytes + old);
        exact.extend_from_slice(b"\x16SELECT 34");
        install(&mut cache, &sql, 38, exact);
        assert_eq!(cache.release(), Some(34));
        assert_eq!(cache.bytes, 4 * 1024 * 1024);
        verify(&cache);
        install(&mut cache, &sql, 39, vec![0x16; 65538]);
        assert_eq!(cache.release(), Some(39));
        assert_eq!(cache.release(), None);
        verify(&cache);
        cache.reset();
        assert!(cache.entries.is_empty());
        verify(&cache);
    }

    #[test]
    fn staged_growth_and_plan_stripping_preserve_handle_ownership() {
        let mut cache = Cache::default();
        install(&mut cache, b"first", 1, vec![0x16]);
        let bytes = cache.bytes;
        cache.fail_reservation = true;
        install(&mut cache, b"second", 2, vec![0x16]);
        assert_eq!(cache.release(), Some(2));
        assert_eq!(cache.bytes, bytes);
        assert!(cache.find(&key(b"second")).is_none());
        verify(&cache);
        cache.fail_reservation = false;
        install(&mut cache, b"second", 3, vec![0x16]);
        let facts = facts();
        let context = facts.execution_context(65536).unwrap().binding;
        cache.store(
            &context,
            &facts,
            64,
            Mode::Text,
            compile(b"second".to_vec(), &context, Mode::Text),
        );
        let borrowed = cache.lookup(&key(b"second"), Mode::Text).unwrap();
        let mut replacement = Vec::with_capacity(MAX_CACHE - cache.bytes + 2);
        replacement.push(0x16);
        install(&mut cache, b"first", 4, replacement);
        assert_eq!(cache.release(), Some(1));
        assert_eq!(cache.release(), None);
        assert_eq!(cache.handles(), 2);
        assert!(cache.lookup(&key(b"second"), Mode::Text).is_none());
        assert_eq!(borrowed.template.source(), b"second");
        assert_eq!(cache.resolve(&key(b"second"), &[0x16], 0), Some(3));
        verify(&cache);
    }

    fn install_request(
        cache: &mut Cache,
        key: Key<'_>,
        capacity: u16,
        id: u32,
        request: &Arc<Vec<u8>>,
    ) {
        cache.prepared(id, true);
        cache.install(
            key,
            capacity,
            Statement {
                id,
                parameters: 1,
                columns: 0,
                warnings: 0,
            },
            Arc::clone(request),
        );
    }

    fn shared_batch(cache: &mut Cache) -> (Vec<u8>, Arc<Vec<u8>>) {
        let mut facts = facts();
        let context = facts.execution_context(65536).unwrap().binding;
        let mut sql = b"SET SESSION sql_mode=%s".to_vec();
        sql.resize(61 * 1024, b' ');
        let plan = compile(sql.clone(), &context, Mode::Bound);
        let request = Arc::new(
            plan.template
                .prepare_request(context.limit)
                .unwrap()
                .advance()
                .unwrap()
                .unwrap(),
        );
        let initial = cache.handles();
        for (id, mode) in [(1, ""), (2, "STRICT_TRANS_TABLES")] {
            facts.sql_mode = Some(mode.into());
            let current = facts.execution_context(65536).unwrap().binding;
            assert_eq!(current.codec.name(), context.codec.name());
            assert_eq!(current.no_backslash_escapes, context.no_backslash_escapes);
            assert_eq!(current.ansi_quotes, context.ansi_quotes);
            assert_eq!(current.utc_confirmed, context.utc_confirmed);
            assert_eq!(current.limit, context.limit);
            let identity = Key::new(&sql, &current, &facts, 64).unwrap();
            assert_eq!(cache.resolve(&identity, &request, 1), None);
            install_request(cache, identity, 64, id, &request);
            assert_eq!(cache.release(), None);
            assert_eq!(cache.handles(), initial + id as usize);
            verify(cache);
        }
        (sql, request)
    }

    #[test]
    fn shared_request_across_modes_survives_replacement_and_invalidation() {
        let mut cache = Cache::default();
        let (sql, request) = shared_batch(&mut cache);
        let mut strict = facts();
        strict.sql_mode = Some("STRICT_TRANS_TABLES".into());
        let context = strict.execution_context(65536).unwrap().binding;
        let strict_key = Key::new(&sql, &context, &strict, 64).unwrap();
        let before = cache.bytes;
        cache.fail_reservation = true;
        let separate = Arc::new(request.as_ref().clone());
        install_request(&mut cache, key(&sql), 64, 3, &separate);
        assert_eq!(cache.release(), Some(3));
        assert_eq!(cache.bytes, before);
        assert_eq!(cache.resolve(&key(&sql), &request, 1), Some(1));
        verify(&cache);
        cache.fail_reservation = false;
        install_request(&mut cache, key(&sql), 64, 4, &separate);
        assert_eq!(cache.release(), Some(1));
        assert_eq!(cache.bytes, before + buffer_bytes(&separate));
        verify(&cache);
        install_request(&mut cache, key(&sql), 64, 5, &request);
        assert_eq!(cache.release(), Some(4));
        assert_eq!(cache.bytes, before);
        verify(&cache);
        cache.invalidate(cache.execution().unwrap());
        assert_eq!(cache.release(), Some(5));
        assert_eq!(cache.resolve(&strict_key, &request, 1), Some(2));
        verify(&cache);
        cache.invalidate(cache.execution().unwrap());
        assert_eq!(cache.release(), Some(2));
        assert!(cache.entries.is_empty());
        verify(&cache);
    }

    #[test]
    fn shared_request_under_pressure_keeps_both_session_keys() {
        let mut cache = Cache::default();
        for id in 10..42 {
            let mut sql = format!("SELECT {id}").into_bytes();
            sql.resize(61_500, b' ');
            install(&mut cache, &sql, id, [&[0x16], &sql[..]].concat());
            assert_eq!(cache.release(), None);
            verify(&cache);
        }
        let (_sql, _request) = shared_batch(&mut cache);
        assert_eq!(cache.handles(), 34);
        cache.reset();
        assert!(cache.entries.is_empty());
        verify(&cache);
    }

    #[test]
    fn shared_request_eviction_accounts_for_survivors_and_incoming_owner() {
        let mut cache = Cache::default();
        let (sql, request) = shared_batch(&mut cache);
        let separate = Arc::new(request.as_ref().clone());
        install_request(&mut cache, key(b"other"), 2, 3, &separate);
        assert_eq!(cache.release(), Some(1));
        assert!(cache.find(&key(&sql)).is_none());
        verify(&cache);
        // The only remaining owner is evicted while its allocation moves
        // to a new key. A dry run must not count those bytes as reclaimed.
        install_request(&mut cache, key(b"next"), 2, 4, &request);
        assert_eq!(cache.release(), Some(2));
        assert_eq!(cache.resolve(&key(b"next"), &request, 1), Some(4));
        verify(&cache);
        install_request(&mut cache, key(b"next"), 2, 5, &request);
        assert_eq!(cache.release(), Some(4));
        verify(&cache);
        install_request(&mut cache, key(b"another"), 2, 6, &request);
        assert_eq!(cache.release(), Some(3));
        assert_eq!(cache.release(), None);
        verify(&cache);
    }
}
