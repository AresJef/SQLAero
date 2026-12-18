#![deny(unsafe_code)]
//! Deterministic pool accounting. The host serializes transitions and owns
//! all transport work, wakeups, clock readings and random samples.

use std::collections::{TryReserveError, VecDeque};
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
            max_waiting: None,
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
    /// Exclusive sequential warmup.
    Opening,
    /// Ready for checkout.
    Open,
    /// Permanently sealed.
    Closed,
}
/// Exclusive warmup owner.
#[derive(Debug)]
pub struct Opening(u64);
/// One outstanding dial.
#[derive(Debug)]
pub struct Dial(u64);
/// One reserved physical slot.
#[derive(Debug)]
pub struct Slot(u64, bool);
/// One admitted queue interval.
#[derive(Debug)]
pub struct Waiter(u64, Instant);

/// Explicit opening decision.
#[derive(Debug)]
pub enum Open {
    /// Run sequential warmup.
    Start(Opening),
    /// Wait for another opener.
    Pending,
    /// Already open.
    Ready,
    /// Permanently closed.
    Closed,
}
/// Decision under the host lock.
pub enum Acquire<T> {
    /// Candidate and whether to probe it before delivery.
    Candidate(Slot, Entry<T>, bool),
    /// Establish outside the lock.
    Connect(Dial),
    /// No capacity available.
    Wait(Waiter),
    /// Queue is full.
    RejectWaitLimit,
    /// Closed.
    Closed,
}
/// A successful checkout candidate, a settled warmup or failure, or a late
/// physical resource requiring local disposal.
pub type DialResult<T> = Result<Option<(Slot, Entry<T>)>, Option<Entry<T>>>;
/// Exclusive outcome for one occupied slot.
pub enum Return<T> {
    /// Clean return, including a successful rollback or reset.
    Idle(Entry<T>, bool),
    /// Discard after failure or scheduled close.
    Discard,
    /// Host lost a checked out object.
    Leak,
}

/// The host holds its short lock across each PID check and transition.
/// Wake all waiters after opening finishes, aborts or closes, and after
/// releasing capacity. Drop detached resources outside that lock.
pub struct Pool<T> {
    config: PoolConfig,
    owner_pid: u32,
    epoch: u64,
    state: State,
    ever_opened: bool,
    notify_all: bool,
    idle: VecDeque<Entry<T>>,
    counts: PoolStats,
}

/// Access confined to one checked process generation.
pub struct Turn<'a, T>(&'a mut Pool<T>);

impl<T> Pool<T> {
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
            notify_all: false,
            idle: VecDeque::new(),
            counts: PoolStats::default(),
        })
    }
    /// Detach inherited resources for strictly local close. An empty detached
    /// list can still accompany an epoch change (all sessions checked out).
    pub fn enter(&mut self, pid: u32) -> (Turn<'_, T>, VecDeque<Entry<T>>) {
        let inherited = if self.owner_pid != pid {
            self.notify_all = false;
            self.owner_pid = pid;
            self.epoch += 1;
            self.counts.in_use = 0;
            self.counts.connecting = 0;
            self.counts.waiting = 0;
            if self.state == State::Opening {
                self.state = State::Created
            }
            std::mem::take(&mut self.idle)
        } else {
            VecDeque::new()
        };
        (Turn(self), inherited)
    }
    /// Snapshot without independent total or idle counters.
    #[must_use]
    pub fn stats(&self) -> PoolStats {
        let idle = self.idle.len();
        PoolStats {
            idle,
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
    /// Drain the wake instruction before unlocking, then broadcast outside
    /// the lock. This includes open callers separate from the acquire queue.
    #[must_use]
    pub fn take_notify_all(&mut self) -> bool {
        std::mem::take(&mut self.0.notify_all)
    }

    /// Generation for the host's weak registry.
    #[must_use]
    pub fn epoch(&self) -> u64 {
        self.0.epoch
    }
    /// Reserve warmup storage before exposing Opening.
    /// # Errors
    /// Returns reservation failure with no transition.
    pub fn begin_open(&mut self) -> Result<Open, TryReserveError> {
        let pool = &mut self.0;
        Ok(match pool.state {
            State::Created => {
                pool.idle.try_reserve_exact(pool.config.min_size)?;
                pool.state = State::Opening;
                Open::Start(Opening(pool.epoch))
            }
            State::Opening => Open::Pending,
            State::Open => Open::Ready,
            State::Closed => Open::Closed,
        })
    }
    /// Reserve the next sequential warmup attempt.
    pub fn warm(&mut self, owner: &Opening) -> Option<Dial> {
        let pool = &mut self.0;
        if pool.state != State::Opening
            || owner.0 != pool.epoch
            || pool.counts.connecting != 0
            || pool.idle.len() >= pool.config.min_size
        {
            return None;
        }
        pool.counts.connecting = 1;
        Some(Dial(pool.epoch))
    }
    /// Publish all warmed sessions together. Wake all on success.
    pub fn finish_open(&mut self, owner: &Opening) -> bool {
        let pool = &mut self.0;
        if pool.state != State::Opening
            || owner.0 != pool.epoch
            || pool.idle.len() != pool.config.min_size
        {
            return false;
        }
        pool.notify_all = true;
        pool.state = State::Open;
        pool.ever_opened = true;
        true
    }
    /// After settling the final attempt, detach partial warmup and wake all.
    pub fn abort_open(&mut self, owner: Opening) -> VecDeque<Entry<T>> {
        let pool = &mut self.0;
        if pool.state == State::Opening && owner.0 == pool.epoch && pool.counts.connecting == 0 {
            pool.notify_all = true;
            pool.state = State::Created;
            return std::mem::take(&mut pool.idle);
        }
        VecDeque::new()
    }
    /// Seal permanently. Notify all waiters and quit detached sessions.
    pub fn close(&mut self) -> VecDeque<Entry<T>> {
        self.0.notify_all |= self.0.state != State::Closed;
        self.0.state = State::Closed;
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
    /// Remove lifetime victims first, then excess cold sessions. The output
    /// belongs to the caller even if a subsequent allocation fails.
    fn sweep(&mut self, now: Instant, expired: &mut Vec<Entry<T>>) -> Result<(), TryReserveError> {
        let pool = &mut self.0;
        if pool.state != State::Open {
            return Ok(());
        }
        let count = pool.idle.len();
        if pool.idle.iter().any(|entry| entry.timing.expired(now)) {
            expired.try_reserve(count)?;
            for _ in 0..count {
                if let Some(entry) = pool.idle.pop_front() {
                    if entry.timing.expired(now) {
                        expired.push(entry);
                        pool.counts.expirations += 1;
                    } else {
                        pool.idle.push_back(entry)
                    }
                }
            }
        }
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
    /// Select a candidate or reserve exactly one dial or queue slot.
    /// # Errors
    /// Returns reservation failure before taking any new slot.
    pub fn acquire(
        &mut self,
        now: Instant,
        expired: &mut Vec<Entry<T>>,
    ) -> Result<Acquire<T>, TryReserveError> {
        self.acquire_queued(now, expired, &mut None)
    }

    /// Retry under the admission lock, retaining the original queue interval
    /// across broadcasts. On error the caller still owns the waiter.
    /// # Errors
    /// Returns reservation failure before taking any new slot.
    pub fn acquire_queued(
        &mut self,
        now: Instant,
        expired: &mut Vec<Entry<T>>,
        waiter: &mut Option<Waiter>,
    ) -> Result<Acquire<T>, TryReserveError> {
        if waiter
            .as_ref()
            .is_some_and(|ticket| ticket.0 != self.epoch())
        {
            *waiter = None;
            return Ok(Acquire::Closed);
        }
        let choice = self.select(now, expired, waiter)?;
        if let Some(ticket) = waiter.take() {
            self.leave_queue(ticket, now, false);
        }
        Ok(choice)
    }

    fn select(
        &mut self,
        now: Instant,
        expired: &mut Vec<Entry<T>>,
        waiter: &mut Option<Waiter>,
    ) -> Result<Acquire<T>, TryReserveError> {
        self.ensure_open_for_acquire();
        self.sweep(now, expired)?;
        let pool = &mut self.0;
        if pool.state == State::Closed {
            return Ok(Acquire::Closed);
        }
        if pool.state == State::Open {
            if let Some(entry) = pool.idle.pop_back() {
                pool.counts.in_use += 1;
                let ping =
                    now.saturating_duration_since(entry.timing.last_used) >= IDLE_PING_THRESHOLD;
                return Ok(Acquire::Candidate(Slot(pool.epoch, false), entry, ping));
            }
            if pool.stats().total < pool.config.max_size {
                pool.idle.try_reserve(pool.stats().total + 1)?;
                pool.counts.connecting += 1;
                return Ok(Acquire::Connect(Dial(pool.epoch)));
            }
        }
        if let Some(ticket) = waiter.take() {
            return Ok(Acquire::Wait(ticket));
        }
        if pool
            .config
            .max_waiting
            .is_some_and(|limit| pool.counts.waiting >= limit)
        {
            pool.counts.rejections += 1;
            return Ok(Acquire::RejectWaitLimit);
        }
        pool.counts.waiting += 1;
        pool.counts.waits += 1;
        Ok(Acquire::Wait(Waiter(pool.epoch, now)))
    }
    /// Finish an interval on admission, interruption or timeout.
    pub fn leave_queue(&mut self, waiter: Waiter, now: Instant, timed_out: bool) {
        if waiter.0 == self.epoch() {
            self.0.counts.waiting -= 1;
            self.0.counts.wait_seconds += now.saturating_duration_since(waiter.1).as_secs_f64();
            self.0.counts.timeouts += u64::from(timed_out);
        }
    }
    /// Charge a non-queue deadline only to its originating generation.
    pub fn timeout(&mut self, epoch: u64) {
        if epoch == self.epoch() {
            self.0.counts.timeouts += 1
        }
    }
    /// Complete one attempt. Errors return a late session for local disposal.
    /// A successful warmup stays private until finish_open.
    /// # Errors
    /// The pool closed or changed generation during establishment.
    pub fn connected(&mut self, dial: Dial, entry: Option<Entry<T>>) -> DialResult<T> {
        let pool = &mut self.0;
        if dial.0 != pool.epoch {
            return Err(entry);
        }
        pool.counts.connecting -= 1;
        let Some(entry) = entry else {
            pool.notify_all |= pool.state == State::Open;
            pool.counts.connect_errors += 1;
            return Ok(None);
        };
        pool.counts.connects += 1;
        match pool.state {
            State::Opening => {
                pool.idle.push_back(entry);
                Ok(None)
            }
            State::Open => {
                pool.counts.in_use += 1;
                Ok(Some((Slot(pool.epoch, false), entry)))
            }
            _ => {
                pool.counts.discards += 1;
                Err(Some(entry))
            }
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
        pool.notify_all |= pool.state == State::Open;
        pool.counts.in_use -= 1;
        match outcome {
            Return::Leak => pool.counts.leaks += 1,
            Return::Discard => pool.counts.discards += 1,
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
        self.sweep(now, expired)?;
        Ok(None)
    }
}
