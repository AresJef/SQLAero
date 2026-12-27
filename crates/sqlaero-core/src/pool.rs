#![deny(unsafe_code)]
//! Deterministic pool accounting. The host serializes transitions and owns
//! all transport work, wakeups, clock readings and random samples.

use std::collections::{TryReserveError, VecDeque};
use std::sync::{
    Arc,
    atomic::{AtomicUsize, Ordering::Relaxed},
};
use std::time::{Duration, Instant};

/// Idle time at which checkout requires a successful probe.
pub const IDLE_PING_THRESHOLD: Duration = Duration::from_millis(500);

/// Limits shared by all acquisitions.
#[derive(Debug, Clone, Copy)]
pub struct PoolConfig {
    /// Explicit opening target and idle eviction floor.
    pub min_size: usize,
    /// Hard limit including in-flight connections.
    pub max_size: usize,
    /// Total queue, probe and dial deadline.
    pub acquire_timeout: Option<Duration>,
    /// Cold end eviction age.
    pub max_idle_time: Option<Duration>,
    /// Maximum age before downward jitter.
    pub max_lifetime: Option<Duration>,
    /// Queue bound. Zero rejects every would-be waiter.
    pub max_waiting: Option<usize>,
}
impl Default for PoolConfig {
    fn default() -> Self {
        Self {
            min_size: 1,
            max_size: 10,
            acquire_timeout: Some(Duration::from_secs(30)),
            max_idle_time: Some(Duration::from_secs(600)),
            max_lifetime: Some(Duration::from_secs(3600)),
            max_waiting: Some(1000),
        }
    }
}

/// Physical clocks survive logical ownership changes.
#[derive(Debug, Clone, Copy)]
pub struct Timing {
    /// Original creation.
    pub born: Instant,
    /// Last return.
    pub last_used: Instant,
    /// Once-only lifetime sample.
    pub expires_at: Option<Instant>,
}
impl Timing {
    /// Map a uniform sample to a reduction of at most ten percent.
    #[must_use]
    pub fn new(born: Instant, lifetime: Option<Duration>, sample: u32) -> Self {
        let expires_at = lifetime.and_then(|age| {
            let reduction = age.as_nanos() * u128::from(sample) / (10 * u128::from(u32::MAX));
            let reduction = Duration::new(
                (reduction / 1_000_000_000) as u64,
                (reduction % 1_000_000_000) as u32,
            );
            born.checked_add(age - reduction)
        });
        Self {
            born,
            last_used: born,
            expires_at,
        }
    }
    fn expired(self, now: Instant) -> bool {
        self.expires_at.is_some_and(|at| now >= at)
    }
}

/// Original physical session and its clocks.
pub struct Entry<T> {
    /// Host-owned resource.
    pub value: T,
    /// Clocks retained across checkouts.
    pub timing: Timing,
}

/// Current gauges and cumulative counters.
#[derive(Default, Debug, Clone, Copy, PartialEq)]
pub struct PoolStats {
    /// All allocated slots.
    pub total: usize,
    /// Free sessions.
    pub idle: usize,
    /// Checked out, probing or resetting.
    pub in_use: usize,
    /// Reserved for establishment.
    pub connecting: usize,
    /// Currently queued.
    pub waiting: usize,
    /// Successful deliveries.
    pub acquires: u64,
    /// Queue admissions.
    pub waits: u64,
    /// Completed queue intervals.
    pub wait_seconds: f64,
    /// Expired acquisition budgets.
    pub timeouts: u64,
    /// Queue limit failures.
    pub rejections: u64,
    /// Acquisitions or pool operations aborted by caller cancellation or signal.
    pub cancellations: u64,
    /// Successful establishments.
    pub connects: u64,
    /// Failed establishments.
    pub connect_errors: u64,
    /// Successful rollback or full reset.
    pub resets: u64,
    /// Unusable sessions.
    pub discards: u64,
    /// Age evictions.
    pub expirations: u64,
    /// Unreturned checkouts collected by the host.
    pub leaks: u64,
}

/// Pool lifecycle.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub enum State {
    /// No successful open.
    Created,
    /// Exclusive warmup generation.
    Opening,
    /// Ready for checkout.
    Open,
    /// Permanently sealed.
    Closed,
}
/// Exclusive warmup owner.
#[derive(Debug)]
pub struct Opening {
    epoch: u64,
    generation: u64,
    // Outstanding siblings after a real failure, independent of later rounds.
    failed_siblings: Arc<AtomicUsize>,
}
/// One outstanding dial. Demand reservations survive warmup changes.
#[derive(Debug)]
pub struct Dial {
    epoch: u64,
    opening: Option<Opening>,
}
/// One reserved physical slot.
#[derive(Debug)]
pub struct Slot(u64, bool);
/// Publication decision after the final lifetime check.
pub enum Publication {
    /// The checkout now belongs to the borrower.
    Delivered(Slot),
    /// The expired session must be retired before starting this replacement.
    Replace(Dial),
    /// The caller must discard the unpublished checkout.
    Closed(Slot),
}
/// One admitted queue interval. Consumed exactly once by leave_queue.
#[derive(Debug)]
pub struct Waiter {
    epoch: u64,
    index: usize,
    serial: u64,
    since: Instant,
    follower: bool,
}

struct Node<W> {
    prev: Option<usize>,
    next: Option<usize>,
    serial: u64,
    value: Option<W>,
}
// Reuse vacant indices without letting a late cancellation unlink a successor.
struct Queue<W> {
    nodes: Vec<Node<W>>,
    next_serial: u64,
    first: Option<usize>,
    last: Option<usize>,
    free: Option<usize>,
    len: usize,
}
impl<W> Queue<W> {
    fn new() -> Self {
        Self {
            nodes: Vec::new(),
            next_serial: 0,
            first: None,
            last: None,
            free: None,
            len: 0,
        }
    }
    fn is_empty(&self) -> bool {
        self.first.is_none()
    }
    fn push(
        &mut self,
        epoch: u64,
        since: Instant,
        follower: bool,
        make: impl FnOnce() -> W,
    ) -> Result<Waiter, TryReserveError> {
        let index = if let Some(index) = self.free {
            self.free = self.nodes[index].next;
            index
        } else {
            self.nodes.try_reserve(1)?;
            self.nodes.push(Node {
                prev: None,
                next: None,
                serial: 0,
                value: None,
            });
            self.nodes.len() - 1
        };
        let node = &mut self.nodes[index];
        self.next_serial = self.next_serial.wrapping_add(1);
        node.serial = self.next_serial;
        let serial = node.serial;
        node.value = Some(make());
        node.prev = self.last;
        node.next = None;
        if let Some(last) = self.last {
            self.nodes[last].next = Some(index);
        } else {
            self.first = Some(index);
        }
        self.last = Some(index);
        self.len += 1;
        Ok(Waiter {
            epoch,
            index,
            serial,
            since,
            follower,
        })
    }
    fn remove(&mut self, index: usize, serial: u64) -> Option<W> {
        let node = self.nodes.get_mut(index)?;
        if node.serial != serial {
            return None;
        }
        let value = node.value.take()?;
        let (prev, next) = (node.prev, node.next);
        node.next = self.free;
        self.free = Some(index);
        if let Some(prev) = prev {
            self.nodes[prev].next = next;
        } else {
            self.first = next;
        }
        if let Some(next) = next {
            self.nodes[next].prev = prev;
        } else {
            self.last = prev;
        }
        self.len -= 1;
        if self.len == 0 {
            self.nodes = Vec::new();
            self.free = None;
        }
        Some(value)
    }
    fn pop(&mut self) -> Option<W> {
        let index = self.first?;
        self.remove(index, self.nodes[index].serial)
    }
}
/// Explicit opening decision.
#[derive(Debug)]
pub enum Open {
    /// Own the warmup.
    Start(Opening),
    /// The combined queue is full.
    RejectWaitLimit,
    /// Wait for another opener.
    Pending(Waiter),
    /// Already open.
    Ready,
    /// Permanently closed.
    Closed,
}
/// Exclusive transfer to one waiter. Return unclaimed resources via relay_unclaimed.
#[must_use = "claim the transfer or return it through relay_unclaimed"]
pub enum Grant<T, E = ()> {
    /// Candidate and probe requirement.
    Candidate(Slot, Entry<T>, bool),
    /// Reserved demand dial.
    Connect(Dial),
    /// Pool closed.
    Closed,
    /// Warmup published.
    Opened,
    /// Owner cancelled. Recheck opening state.
    Retry,
    /// Shared failure from the first failed attempt.
    Failed(E),
}
/// Owners detached during handoff. Dispose only after unlocking.
#[must_use]
pub struct Retired<T, E> {
    /// Revoked transfer, including any host error.
    pub revoked: Option<Grant<T, E>>,
    /// Additional victims of an idle sweep.
    pub expired: Vec<Entry<T>>,
}

impl<T, E> Retired<T, E> {
    fn empty() -> Self {
        Self {
            revoked: None,
            expired: Vec::new(),
        }
    }

    /// Whether the transition detached no owners.
    pub fn is_empty(&self) -> bool {
        self.revoked.is_none() && self.expired.is_empty()
    }
}

/// Result of settling a received notification under the pool lock.
#[must_use]
pub struct Claimed<T, W, E> {
    /// Revalidated decision for the host.
    pub grant: Grant<T, E>,
    /// Drop after unlocking.
    pub retired: Retired<T, E>,
    /// Any unlinked notification owner, for disposal after unlocking.
    pub removed: Option<W>,
}

/// Notification to deliver outside the pool lock.
#[must_use = "deliver outside the pool lock or relay the unclaimed grant"]
pub struct Wakeup<T, W, E = ()> {
    /// Destination.
    pub waiter: W,
    /// Unique payload.
    pub grant: Grant<T, E>,
}
/// Decision under the host lock.
pub enum Acquire<T> {
    /// Candidate and probe requirement.
    Candidate(Slot, Entry<T>, bool),
    /// Establish outside the lock.
    Connect(Dial),
    /// Pool sealed.
    Closed,
    /// No capacity available.
    Wait(Waiter),
    /// Queue is full.
    RejectWaitLimit,
}
/// Final outcome of a queue interval.
#[derive(Clone, Copy)]
pub enum Exit {
    /// Notification consumed.
    Received,
    /// Budget expired.
    Timeout,
    /// Interrupted by the caller.
    Cancelled,
}
/// Cause of an unsuccessful establishment.
pub enum Failure<E> {
    /// Real error, shared with concurrent openers.
    Error(E),
    /// Interrupted establishment.
    Cancelled,
}
/// A checkout candidate, private warmup or late resource for local disposal.
pub type DialResult<T, L = Entry<T>> = Result<Option<(Slot, Entry<T>)>, L>;
/// Detached values from the unit host's dial completion.
pub enum DialCleanup<T> {
    /// A successful connection from a stale or closed generation.
    Late(Entry<T>),
    /// Warmup sessions revoked by a failed attempt.
    Partial(VecDeque<Entry<T>>),
}
/// Exclusive outcome for one occupied slot.
pub enum Return<T> {
    /// Clean return, including a successful rollback or reset.
    Idle(Entry<T>, bool),
    /// Discard after failure or scheduled close.
    Discard,
    /// Cancellation destroyed the session.
    Cancelled,
    /// Host lost a checked out object.
    Leak,
}

/// The host serializes transitions and delivers pending wakeups outside its lock.
pub struct Pool<T, W = (), E = ()> {
    config: PoolConfig,
    owner_pid: u32,
    epoch: u64,
    state: State,
    ever_opened: bool,
    opening_gen: u64,
    idle: VecDeque<Entry<T>>,
    spare: VecDeque<Entry<T>>,
    counts: PoolStats,
    waiters: Queue<W>,
    followers: Queue<W>,
    ready: VecDeque<Wakeup<T, W, E>>,
}
/// Inherited sessions and notification owners. Drop after unlocking.
pub struct Inherited<T, W, E> {
    /// Idle connections detached from the parent.
    pub idle: VecDeque<Entry<T>>,
    _spare: VecDeque<Entry<T>>,
    _waiters: Queue<W>,
    _followers: Queue<W>,
    _ready: VecDeque<Wakeup<T, W, E>>,
}
/// Access confined to one checked process generation.
pub struct Turn<'a, T, W = (), E = ()>(&'a mut Pool<T, W, E>);

/// Checked transition and any inherited resources for lock-free disposal.
pub type Entered<'a, T, W, E> = (Turn<'a, T, W, E>, Option<Inherited<T, W, E>>);

impl<T, W, E> Pool<T, W, E> {
    /// Borrow every retained connection and failure, including queued transfers.
    pub fn retained_values(&self) -> impl Iterator<Item = Result<&T, &E>> {
        self.idle
            .iter()
            .chain(&self.spare)
            .map(|entry| Ok(&entry.value))
            .chain(self.ready.iter().filter_map(|wake| match &wake.grant {
                Grant::Candidate(_, entry, _) => Some(Ok(&entry.value)),
                Grant::Failed(error) => Some(Err(error)),
                Grant::Connect(_) | Grant::Closed | Grant::Opened | Grant::Retry => None,
            }))
    }

    /// Validate sizes and positive enabled durations before allocating slots.
    /// # Errors
    /// Rejects inconsistent sizes and zero durations.
    pub fn new(config: PoolConfig, pid: u32) -> Result<Self, &'static str> {
        if config.max_size == 0 || config.min_size > config.max_size {
            return Err("invalid pool size bounds");
        }
        if [
            config.acquire_timeout,
            config.max_idle_time,
            config.max_lifetime,
        ]
        .into_iter()
        .flatten()
        .any(|time| time.is_zero())
        {
            return Err("pool timeouts must be positive");
        }
        Ok(Self {
            config,
            owner_pid: pid,
            epoch: 0,
            state: State::Created,
            ever_opened: false,
            opening_gen: 0,
            waiters: Queue::new(),
            followers: Queue::new(),
            ready: VecDeque::new(),
            spare: VecDeque::new(),
            idle: VecDeque::new(),
            counts: PoolStats::default(),
        })
    }
    /// Detach inherited resources for strictly local close outside the host lock.
    pub fn enter(&mut self, pid: u32) -> Entered<'_, T, W, E> {
        let inherited = if self.owner_pid != pid {
            self.owner_pid = pid;
            self.epoch += 1;
            self.counts.in_use = 0;
            self.counts.connecting = 0;

            if self.state == State::Opening {
                self.state = State::Created
            }
            Some(Inherited {
                idle: std::mem::take(&mut self.idle),
                _spare: std::mem::take(&mut self.spare),
                _waiters: std::mem::replace(&mut self.waiters, Queue::new()),
                _followers: std::mem::replace(&mut self.followers, Queue::new()),
                _ready: std::mem::take(&mut self.ready),
            })
        } else {
            None
        };
        (Turn(self), inherited)
    }
    /// Snapshot without independent total or idle counters.
    #[must_use]
    pub fn stats(&self) -> PoolStats {
        let idle = self.idle.len();
        PoolStats {
            idle,
            waiting: self.waiters.len,
            total: idle + self.counts.in_use + self.counts.connecting,
            ..self.counts
        }
    }
    /// Current lifecycle.
    #[must_use]
    pub fn state(&self) -> State {
        self.state
    }
    /// Whether collection should warn.
    #[must_use]
    pub fn warn_on_drop(&self) -> bool {
        self.ever_opened && self.state != State::Closed
    }
}

impl<T> Turn<'_, T> {
    /// Admit a caller using unit notifications.
    /// # Errors
    /// Returns allocation failure before admission.
    pub fn acquire(
        &mut self,
        now: Instant,
        expired: &mut Vec<Entry<T>>,
    ) -> Result<Acquire<T>, TryReserveError> {
        self.acquire_with(now, expired, || ())
    }
    /// Settle a dial for hosts without an error payload.
    /// # Errors
    /// Returns a late session or partial warmup for disposal after unlocking.
    pub fn connected(
        &mut self,
        dial: Dial,
        entry: Option<Entry<T>>,
    ) -> DialResult<T, DialCleanup<T>> {
        if let Some(entry) = entry {
            return self
                .connect_succeeded(dial, entry)
                .map_err(DialCleanup::Late);
        }
        let current = self.current(&dial);
        let partial = self.connect_failed(dial, &Failure::Error(()));
        if current && partial.is_empty() {
            Ok(None)
        } else {
            Err(DialCleanup::Partial(partial))
        }
    }
}

impl<T, W, E> Turn<'_, T, W, E> {
    /// Current state and counters.
    pub fn snapshot(&self) -> (State, PoolStats) {
        (self.0.state, self.0.stats())
    }
    /// Drain notifications in FIFO order. Never send under the pool lock.
    pub fn pop_wakeup(&mut self) -> Option<Wakeup<T, W, E>> {
        let wake = self.0.ready.pop_front();
        self.trim_ready();
        wake
    }
    fn trim_ready(&mut self) {
        let p = &mut self.0;
        if p.ready.capacity() > 64
            && p.ready.is_empty()
            && p.waiters.is_empty()
            && p.followers.is_empty()
        {
            p.ready = VecDeque::new();
        }
    }
    /// Whether more transfers are pending.
    pub fn has_wakeups(&self) -> bool {
        !self.0.ready.is_empty()
    }
    /// Generation for the host's weak registry.
    #[must_use]
    pub fn epoch(&self) -> u64 {
        self.0.epoch
    }

    fn full(&self) -> bool {
        let p = &self.0;
        p.config
            .max_waiting
            .is_some_and(|limit| p.waiters.len + p.followers.len >= limit)
    }
    // Prepay every possible notification before admission, including close.
    fn enqueue(
        &mut self,
        now: Instant,
        follower: bool,
        make: impl FnOnce() -> W,
    ) -> Result<Waiter, TryReserveError> {
        let p = &mut self.0;
        p.ready.try_reserve(p.waiters.len + p.followers.len + 1)?;
        let queue = if follower {
            &mut p.followers
        } else {
            &mut p.waiters
        };
        queue.push(p.epoch, now, follower, make)
    }
    /// Reserve warmup storage or register a follower.
    /// # Errors
    /// Returns allocation failure before admission.
    pub fn begin_open(
        &mut self,
        now: Instant,
        make: impl FnOnce() -> W,
    ) -> Result<Open, TryReserveError> {
        match self.try_open()? {
            Some(open) => Ok(open),
            None => self.enqueue(now, true, make).map(Open::Pending),
        }
    }
    /// Attempt opening without a host node. None requires a second admission.
    /// # Errors
    /// Returns allocation failure before reserving warmup.
    pub fn try_open(&mut self) -> Result<Option<Open>, TryReserveError> {
        let full = self.full();
        let p = &mut self.0;
        Ok(Some(match p.state {
            State::Created => {
                p.idle.try_reserve_exact(p.config.min_size)?;
                p.opening_gen += 1;
                p.state = State::Opening;
                Open::Start(Opening {
                    epoch: p.epoch,
                    generation: p.opening_gen,
                    failed_siblings: Arc::default(),
                })
            }
            State::Opening if full => {
                self.0.counts.rejections += 1;
                Open::RejectWaitLimit
            }
            State::Opening => return Ok(None),
            State::Open => Open::Ready,
            State::Closed => Open::Closed,
        }))
    }
    fn owns(&self, owner: &Opening) -> bool {
        self.0.state == State::Opening && self.same_opening(owner)
    }
    fn same_opening(&self, owner: &Opening) -> bool {
        owner.epoch == self.epoch() && owner.generation == self.0.opening_gen
    }
    /// Reserve the next sequential attempt only after the preceding one settles.
    pub fn warm(&mut self, owner: &Opening) -> Option<Dial> {
        if self.0.counts.connecting != 0 {
            return None;
        }
        self.warm_parallel(owner)
    }
    /// Reserve up to the opening target by calling repeatedly before dialing.
    pub fn warm_parallel(&mut self, owner: &Opening) -> Option<Dial> {
        if !self.owns(owner)
            || self.0.counts.connecting + self.0.idle.len() >= self.0.config.min_size
        {
            return None;
        }
        self.0.counts.connecting += 1;
        Some(Dial {
            epoch: self.epoch(),
            opening: Some(Opening {
                epoch: owner.epoch,
                generation: owner.generation,
                failed_siblings: owner.failed_siblings.clone(),
            }),
        })
    }
    fn followers(&mut self, make: impl Fn() -> Grant<T, E>) {
        while let Some(waiter) = self.0.followers.pop() {
            self.0.ready.push_back(Wakeup {
                waiter,
                grant: make(),
            });
        }
    }
    /// Publish a completed warmup and reserve every available slot in FIFO order.
    /// Return expired warmup sessions for disposal, or None if not publishable.
    pub fn finish_open(&mut self, owner: &Opening, now: Instant) -> Option<VecDeque<Entry<T>>> {
        if !self.owns(owner) || self.0.idle.len() != self.0.config.min_size {
            return None;
        }
        // Publication settles the owner even if close follows immediately.
        self.0.opening_gen += 1;
        self.0.state = State::Open;
        self.0.ever_opened = true;
        self.followers(|| Grant::Opened);
        let mut expired = std::mem::take(&mut self.0.spare);
        if !self.0.waiters.is_empty() {
            self.evict_expired(now, |item| expired.push_back(item));
            self.dispatch(now);
        }
        Some(expired)
    }
    fn abort(&mut self, failure: impl Fn() -> Grant<T, E>) -> VecDeque<Entry<T>> {
        let p = &mut self.0;
        p.opening_gen += 1;
        p.counts.connecting = 0;
        p.state = State::Created;
        let partial = std::mem::replace(&mut p.idle, std::mem::take(&mut p.spare));
        p.counts.discards += partial.len() as u64;
        self.followers(failure);
        if !self.0.waiters.is_empty() {
            self.ensure_open_for_acquire();
            self.dispatch_dials();
        }
        partial
    }
    /// Cancel the owner and detach partial warmup for local disposal.
    pub fn cancel_open(&mut self, owner: Opening) -> VecDeque<Entry<T>> {
        self.stop_opening(owner, None, true)
    }

    /// Cancel a warmup, counting only live sockets destroyed by the owner
    /// among outstanding dials. Published partial entries are counted by abort.
    /// After close, the owner still settles all outstanding warmup tickets.
    /// Already detached idle entries belong to close and are excluded.
    pub fn cancel_parallel_open(&mut self, owner: Opening, destroyed: usize) -> VecDeque<Entry<T>> {
        self.stop_opening(owner, Some(destroyed), true)
    }

    /// Settle siblings cancelled internally after the first dial failed.
    /// A concurrent close can leave tickets outstanding in the sealed generation.
    pub fn fail_parallel_open(&mut self, owner: Opening, destroyed: usize) -> VecDeque<Entry<T>> {
        self.stop_opening(owner, Some(destroyed), false)
    }

    fn stop_opening(
        &mut self,
        owner: Opening,
        parallel: Option<usize>,
        cancelled: bool,
    ) -> VecDeque<Entry<T>> {
        if !self.same_opening(&owner) {
            if owner.epoch == self.epoch()
                && let Some(destroyed) = parallel
            {
                let outstanding = owner.failed_siblings.swap(0, Relaxed);
                self.0.counts.discards += destroyed.min(outstanding) as u64;
            }
            return VecDeque::new();
        }
        if let Some(destroyed) = parallel {
            // Only this opening generation can have outstanding dials here.
            let counts = &mut self.0.counts;
            counts.discards += destroyed.min(counts.connecting) as u64;
            if self.0.state == State::Closed {
                counts.connecting = 0;
                self.0.opening_gen += 1;
            }
        }
        match self.0.state {
            State::Opening => {
                self.0.counts.cancellations += u64::from(cancelled);
                self.abort(|| Grant::Retry)
            }
            State::Closed => {
                // Close already detached the partial warmup and must stay terminal.
                self.0.counts.cancellations += u64::from(cancelled);
                VecDeque::new()
            }
            State::Created | State::Open => VecDeque::new(),
        }
    }
    /// Seal permanently. Notify all waiters and quit detached sessions.
    pub fn close(&mut self) -> VecDeque<Entry<T>> {
        self.0.state = State::Closed;
        self.0.spare = VecDeque::new();
        self.followers(|| Grant::Closed);
        while let Some(waiter) = self.0.waiters.pop() {
            self.0.ready.push_back(Wakeup {
                waiter,
                grant: Grant::Closed,
            });
        }
        self.trim_ready();
        std::mem::take(&mut self.0.idle)
    }
    /// Open on demand without warming additional slots.
    pub fn ensure_open_for_acquire(&mut self) -> State {
        if self.0.state == State::Created {
            self.0.state = State::Open;
            self.0.ever_opened = true;
        }
        self.0.state
    }
    fn evict_expired(&mut self, now: Instant, mut detach: impl FnMut(Entry<T>)) {
        let pool = &mut self.0;
        for _ in 0..pool.idle.len() {
            if let Some(entry) = pool.idle.pop_front() {
                if entry.timing.expired(now) {
                    detach(entry);
                    pool.counts.expirations += 1;
                } else {
                    pool.idle.push_back(entry);
                }
            }
        }
    }
    /// Remove lifetime victims first, then excess cold sessions. The output
    /// belongs to the caller even if a subsequent allocation fails.
    fn sweep(&mut self, now: Instant, expired: &mut Vec<Entry<T>>) -> Result<(), TryReserveError> {
        let pool = &mut self.0;
        if pool.state != State::Open {
            return Ok(());
        }
        self.sweep_lifetime(now, expired)?;
        self.sweep_cold(now, expired)
    }
    fn sweep_lifetime(
        &mut self,
        now: Instant,
        expired: &mut Vec<Entry<T>>,
    ) -> Result<(), TryReserveError> {
        let pool = &self.0;
        if pool.idle.iter().any(|entry| entry.timing.expired(now)) {
            expired.try_reserve(pool.idle.len())?;
            self.evict_expired(now, |item| expired.push(item));
        }
        Ok(())
    }
    fn sweep_cold(
        &mut self,
        now: Instant,
        expired: &mut Vec<Entry<T>>,
    ) -> Result<(), TryReserveError> {
        let pool = &mut self.0;
        if let Some(age) = pool.config.max_idle_time {
            // Pending dials reserve capacity but cannot replace live sessions.
            while pool.idle.len() + pool.counts.in_use > pool.config.min_size
                && pool.idle.front().is_some_and(|entry| {
                    now.saturating_duration_since(entry.timing.last_used) >= age
                })
            {
                expired.try_reserve(1)?;
                if let Some(entry) = pool.idle.pop_front() {
                    expired.push(entry);
                    pool.counts.expirations += 1;
                }
            }
        }
        Ok(())
    }
    fn candidate(&mut self, now: Instant) -> Option<(Slot, Entry<T>, bool)> {
        let p = &mut self.0;
        let entry = p.idle.pop_back()?;
        p.counts.in_use += 1;
        let ping = now.saturating_duration_since(entry.timing.last_used) >= IDLE_PING_THRESHOLD;
        Some((Slot(p.epoch, false), entry, ping))
    }
    fn demand_dial(&mut self) -> Dial {
        self.0.counts.connecting += 1;
        Dial {
            epoch: self.epoch(),
            opening: None,
        }
    }
    // A failed dial or a revoked warmup frees capacity without returning an idle session.
    fn dispatch_dials(&mut self) {
        while !self.0.waiters.is_empty()
            && self.0.state == State::Open
            && self.0.stats().total < self.0.config.max_size
        {
            if let Some(waiter) = self.0.waiters.pop() {
                let grant = Grant::Connect(self.demand_dial());
                self.0.ready.push_back(Wakeup { waiter, grant });
            }
        }
    }
    fn dispatch(&mut self, now: Instant) {
        if self.0.waiters.is_empty() || self.0.state != State::Open {
            return;
        }
        while !self.0.waiters.is_empty() {
            let Some((slot, item, ping)) = self.candidate(now) else {
                break;
            };
            if let Some(waiter) = self.0.waiters.pop() {
                self.0.ready.push_back(Wakeup {
                    waiter,
                    grant: Grant::Candidate(slot, item, ping),
                });
            }
        }
        self.dispatch_dials();
    }
    /// Allocate immediately or construct the host node only after queue admission.
    /// # Errors
    /// Returns allocation failure before taking any new slot.
    pub fn acquire_with(
        &mut self,
        now: Instant,
        expired: &mut Vec<Entry<T>>,
        make: impl FnOnce() -> W,
    ) -> Result<Acquire<T>, TryReserveError> {
        if let Some(choice) = self.try_acquire(now, expired)? {
            return Ok(choice);
        }
        let p = &mut self.0;
        if p.state == State::Opening {
            // Both publication and rollback can immediately grant demand dials.
            let need = (p.waiters.len + 1).min(p.config.max_size);
            p.idle.try_reserve(need.saturating_sub(p.idle.len()))?;
            p.spare.try_reserve(need.max(p.config.min_size))?;
        }
        let ticket = self.enqueue(now, false, make)?;
        self.0.counts.waits += 1;
        Ok(Acquire::Wait(ticket))
    }
    /// Attempt immediate acquisition. None requires a node and fresh admission.
    /// # Errors
    /// Returns allocation failure before reserving a new slot.
    pub fn try_acquire(
        &mut self,
        now: Instant,
        expired: &mut Vec<Entry<T>>,
    ) -> Result<Option<Acquire<T>>, TryReserveError> {
        match self.ensure_open_for_acquire() {
            State::Closed => return Ok(Some(Acquire::Closed)),
            State::Open => {
                self.sweep(now, expired)?;
                self.dispatch(now);
                if let Some((slot, item, ping)) = self.candidate(now) {
                    return Ok(Some(Acquire::Candidate(slot, item, ping)));
                }
                let total = self.0.stats().total;
                if total < self.0.config.max_size {
                    self.0.idle.try_reserve(total + 1 - self.0.idle.len())?;
                    return Ok(Some(Acquire::Connect(self.demand_dial())));
                }
            }
            _ => {}
        }
        if self.full() {
            self.0.counts.rejections += 1;
            return Ok(Some(Acquire::RejectWaitLimit));
        }
        Ok(None)
    }
    /// Complete one interval, including a race with a transfer already in flight.
    /// Returns the unlinked owner for disposal after unlocking.
    pub fn leave_queue(&mut self, ticket: Waiter, now: Instant, exit: Exit) -> Option<W> {
        if ticket.epoch != self.epoch() {
            return None;
        }
        let p = &mut self.0;
        let queue = if ticket.follower {
            &mut p.followers
        } else {
            p.counts.wait_seconds += now.saturating_duration_since(ticket.since).as_secs_f64();
            &mut p.waiters
        };
        let removed = queue.remove(ticket.index, ticket.serial);
        match exit {
            Exit::Cancelled => p.counts.cancellations += 1,
            Exit::Timeout => p.counts.timeouts += 1,
            Exit::Received => {}
        }
        self.trim_ready();
        removed
    }
    /// Charge a non-queue deadline only to its originating generation.
    pub fn timeout(&mut self, epoch: u64) {
        if epoch == self.epoch() {
            self.0.counts.timeouts += 1;
        }
    }
    /// Charge a cancellation without a ticket only to its originating generation.
    pub fn cancel(&mut self, epoch: u64) {
        if epoch == self.epoch() {
            self.0.counts.cancellations += 1;
        }
    }
    fn current(&self, dial: &Dial) -> bool {
        dial.epoch == self.epoch()
            && dial
                .opening
                .as_ref()
                .is_none_or(|owner| self.same_opening(owner))
    }
    // A reported outcome consumes its ticket even for an internal cancellation.
    // Only a real opening failure leaves credit for late reports before stop.
    fn settle_failed_sibling(&self, dial: Dial) -> bool {
        let Some(owner) = dial.opening else {
            return false;
        };
        owner.epoch == self.epoch()
            && owner
                .failed_siblings
                .try_update(Relaxed, Relaxed, |n| n.checked_sub(1))
                .is_ok()
    }
    /// Finish one successful attempt after checking both generations.
    /// # Errors
    /// Returns late resources to the caller for local disposal.
    pub fn connect_succeeded(&mut self, dial: Dial, entry: Entry<T>) -> DialResult<T> {
        if !self.current(&dial) {
            if self.settle_failed_sibling(dial) {
                self.0.counts.connects += 1;
                self.0.counts.discards += 1;
            }
            return Err(entry);
        }
        let p = &mut self.0;
        p.counts.connecting -= 1;
        p.counts.connects += 1;
        match p.state {
            State::Opening => {
                self.insert_idle(entry);
                Ok(None)
            }
            State::Open => {
                p.counts.in_use += 1;
                Ok(Some((Slot(p.epoch, false), entry)))
            }
            _ => {
                p.counts.discards += 1;
                Err(entry)
            }
        }
    }
    /// Settle one failed attempt and detach any revoked warmup sessions.
    pub fn connect_failed(&mut self, dial: Dial, failure: &Failure<E>) -> VecDeque<Entry<T>>
    where
        E: Clone,
    {
        self.connect_failed_with(dial, failure, E::clone)
    }

    /// Duplicate one host reference for each admitted follower.
    pub fn connect_failed_with(
        &mut self,
        dial: Dial,
        failure: &Failure<E>,
        retain: impl Fn(&E) -> E,
    ) -> VecDeque<Entry<T>> {
        if !self.current(&dial) {
            if self.settle_failed_sibling(dial) && matches!(failure, Failure::Error(_)) {
                self.0.counts.connect_errors += 1;
            }
            return VecDeque::new();
        }
        let error = match failure {
            Failure::Cancelled => None,
            Failure::Error(error) => Some(error),
        };
        self.record_failed_dial(error.is_none());
        if self.0.state == State::Opening {
            if error.is_some()
                && let Some(owner) = dial.opening
            {
                owner
                    .failed_siblings
                    .store(self.0.counts.connecting, Relaxed);
            }
            return self.abort(|| error.map_or(Grant::Retry, |error| Grant::Failed(retain(error))));
        }
        self.dispatch_dials();
        VecDeque::new()
    }
    /// Settle a demand dial without fabricating an opening failure for followers.
    pub fn fail_demand(&mut self, dial: Dial, cancelled: bool) {
        if dial.opening.is_some() || !self.current(&dial) {
            return;
        }
        self.record_failed_dial(cancelled);
        self.dispatch_dials();
    }
    fn record_failed_dial(&mut self, cancelled: bool) {
        self.0.counts.connecting -= 1;
        if cancelled {
            self.0.counts.cancellations += 1;
            self.0.counts.discards += 1;
        } else {
            self.0.counts.connect_errors += 1;
        }
    }
    /// Preserve a failed probe's priority without readmission.
    pub fn probe_failed(&mut self, slot: Slot) -> Option<Dial> {
        if slot.0 != self.epoch() {
            return None;
        }
        let p = &mut self.0;
        p.counts.in_use -= 1;
        p.counts.discards += 1;
        if p.state != State::Open {
            return None;
        }
        Some(self.demand_dial())
    }
    /// Settle and revalidate a notification before starting any host I/O.
    pub fn claim(&mut self, ticket: Waiter, grant: Grant<T, E>, now: Instant) -> Claimed<T, W, E> {
        let stale = ticket.epoch != self.epoch();
        // A failed or cancelled warmup may have returned to Created or
        // already begun another generation when its followers resume.
        let requires_open = matches!(
            grant,
            Grant::Candidate(..) | Grant::Connect(_) | Grant::Opened
        );
        let removed = self.leave_queue(ticket, now, Exit::Received);
        let mut retired = Retired::empty();
        let grant = if stale
            || self.0.state == State::Closed
            || (requires_open && self.0.state != State::Open)
        {
            retired = self.relay_unclaimed(grant, now);
            Grant::Closed
        } else {
            match grant {
                Grant::Candidate(slot, entry, _) => {
                    // A delayed grant competes only with live idle sessions.
                    // If storage is exhausted, defer optional idle eviction.
                    let checked = self.sweep_lifetime(now, &mut retired.expired).is_ok();
                    let p = &self.0;
                    let age = now.saturating_duration_since(entry.timing.last_used);
                    let excess = checked && p.idle.len() + p.counts.in_use > p.config.min_size;
                    if entry.timing.expired(now)
                        || (excess && p.config.max_idle_time.is_some_and(|limit| age >= limit))
                    {
                        self.0.counts.in_use -= 1;
                        self.0.counts.expirations += 1;
                        retired.revoked = Some(Grant::Candidate(slot, entry, false));
                        // If eviction storage is exhausted, avoid selecting an
                        // unchecked idle session. The revoked slot funds a dial.
                        let swept = checked && self.sweep_cold(now, &mut retired.expired).is_ok();
                        let replacement =
                            if swept && let Some((slot, item, ping)) = self.candidate(now) {
                                Grant::Candidate(slot, item, ping)
                            } else {
                                Grant::Connect(self.demand_dial())
                            };
                        self.dispatch(now);
                        replacement
                    } else {
                        Grant::Candidate(slot, entry, age >= IDLE_PING_THRESHOLD)
                    }
                }
                other => other,
            }
        };
        Claimed {
            grant,
            retired,
            removed,
        }
    }

    /// Preserve the original return order, including delayed handoffs.
    fn insert_idle(&mut self, entry: Entry<T>) {
        let idle = &mut self.0.idle;
        let index = idle.partition_point(|other| other.timing.last_used <= entry.timing.last_used);
        idle.insert(index, entry);
    }

    /// Relay a rejected transfer and return detached owners for unlocked disposal.
    pub fn relay_unclaimed(&mut self, grant: Grant<T, E>, now: Instant) -> Retired<T, E> {
        let mut retired = Retired::empty();
        match grant {
            Grant::Candidate(slot, entry, ping) => {
                if slot.0 == self.epoch() {
                    self.0.counts.in_use -= 1;
                    if self.0.state == State::Open {
                        self.insert_idle(entry);
                        // Cancellation cannot fail. On allocation failure, claim
                        // revalidates every dispatched session before use.
                        let _ = self.sweep(now, &mut retired.expired);
                        self.dispatch(now);
                        return retired;
                    }
                    self.0.counts.discards += 1;
                }
                retired.revoked = Some(Grant::Candidate(slot, entry, ping));
            }
            Grant::Connect(dial) if self.current(&dial) => {
                self.0.counts.connecting -= 1;
                self.dispatch(now);
            }
            other => retired.revoked = Some(other),
        }
        retired
    }
    /// Withdraw a restored candidate or an unused dial reservation without
    /// fabricating a physical discard. Preserve idle order and waiter priority.
    pub fn cancel_unclaimed(&mut self, grant: Grant<T, E>, now: Instant) -> Retired<T, E> {
        match &grant {
            Grant::Candidate(slot, ..) => self.cancel(slot.0),
            Grant::Connect(dial) if self.current(dial) => self.cancel(dial.epoch),
            _ => {}
        }
        self.relay_unclaimed(grant, now)
    }

    /// Recheck lifetime at publication and retain the caller's place when
    /// replacing an expired physical session under the same acquisition budget.
    pub fn publish(&mut self, mut slot: Slot, timing: Timing, now: Instant) -> Publication {
        if !slot.1 && slot.0 == self.epoch() && self.0.state == State::Open && timing.expired(now) {
            self.0.counts.in_use -= 1;
            self.0.counts.expirations += 1;
            return Publication::Replace(self.demand_dial());
        }
        if self.deliver(&mut slot) {
            Publication::Delivered(slot)
        } else {
            Publication::Closed(slot)
        }
    }

    /// Count only a published checkout. On false, discard the reserved slot.
    pub fn deliver(&mut self, slot: &mut Slot) -> bool {
        if slot.1 || slot.0 != self.epoch() || self.0.state != State::Open {
            return false;
        }
        slot.1 = true;
        self.0.counts.acquires += 1;
        true
    }
    /// Settle once, including failed probes. Notify waiters after settlement.
    /// # Errors
    /// Returns a detached late or expired session, or an eviction allocation
    /// failure. The slot is always settled even on failure.
    pub fn release(
        &mut self,
        slot: Slot,
        outcome: Return<T>,
        now: Instant,
        expired: &mut Vec<Entry<T>>,
    ) -> Result<Option<Entry<T>>, TryReserveError> {
        let pool = &mut self.0;
        if slot.0 != pool.epoch {
            return Ok(match outcome {
                Return::Idle(entry, _) => Some(entry),
                _ => None,
            });
        }

        pool.counts.in_use -= 1;
        match outcome {
            Return::Leak => pool.counts.leaks += 1,
            Return::Discard => pool.counts.discards += 1,
            Return::Cancelled => {
                pool.counts.cancellations += 1;
                pool.counts.discards += 1;
            }
            Return::Idle(mut entry, reset) => {
                pool.counts.resets += u64::from(reset);
                if pool.state != State::Open {
                    pool.counts.discards += 1;
                    return Ok(Some(entry));
                }
                entry.timing.last_used = now;
                pool.idle.push_back(entry);
            }
        }
        let result = self.sweep(now, expired);
        self.dispatch(now);
        result.map(|()| None)
    }
}

#[cfg(test)]
#[test]
fn retained_values_include_spare_and_undelivered_grants() {
    let mut pool = Pool::new(PoolConfig::default(), 1).unwrap();
    let entry = |value| Entry {
        value,
        timing: Timing::new(Instant::now(), None, 0),
    };
    pool.idle.push_back(entry(1));
    pool.spare.push_back(entry(2));
    pool.ready.push_back(Wakeup {
        waiter: (),
        grant: Grant::Candidate(Slot(0, false), entry(3), false),
    });
    pool.ready.push_back(Wakeup {
        waiter: (),
        grant: Grant::Failed(4),
    });
    assert_eq!(
        pool.retained_values().collect::<Vec<_>>(),
        [Ok(&1), Ok(&2), Ok(&3), Err(&4)]
    );
}

#[cfg(test)]
#[test]
fn empty_peak_releases_storage_without_reusing_ticket_identity() {
    let mut pool = Pool::<u8, usize>::new(PoolConfig::default(), 1).unwrap();
    let now = Instant::now();
    let mut turn = pool.enter(1).0;
    let Open::Start(owner) = turn.begin_open(now, || panic!()).unwrap() else {
        panic!()
    };
    let mut tickets = Vec::new();
    for i in 0..100 {
        let Open::Pending(ticket) = turn.begin_open(now, || i).unwrap() else {
            panic!()
        };
        tickets.push(ticket);
    }
    turn.cancel_open(owner);
    while turn.pop_wakeup().is_some() {}
    assert_eq!(turn.0.followers.nodes.capacity(), 0);
    assert_eq!(turn.0.ready.capacity(), 0);
    let Open::Start(_) = turn.begin_open(now, || panic!()).unwrap() else {
        panic!()
    };
    let Open::Pending(next) = turn.begin_open(now, || 101).unwrap() else {
        panic!()
    };
    for old in tickets {
        assert_eq!(turn.leave_queue(old, now, Exit::Received), None);
    }
    assert_eq!(turn.leave_queue(next, now, Exit::Cancelled), Some(101));
    assert_eq!(turn.0.followers.nodes.capacity(), 0);
    let _ = turn.acquire_with(now, &mut Vec::new(), || 102).unwrap();
    assert!(pool.spare.capacity() > 0);
    let (mut child, inherited) = pool.enter(2);
    assert!(inherited.is_some());
    assert_eq!(child.0.spare.capacity(), 0);
    assert_eq!(child.snapshot().1.waiting, 0);
    assert!(child.close().is_empty());
}
