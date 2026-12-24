//! Monotonic total deadlines and progress-based network waiting limits.

use std::time::{Duration, Instant};

/// Maximum native readiness wait before returning to the binding boundary.
pub const CONTROL_INTERVAL: Duration = Duration::from_millis(100);

/// Direction of an actual socket readiness wait.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// Waiting for network input.
    Read,
    /// Waiting for network output capacity or connection completion.
    Write,
}

/// The applicable timeout that expired, without implying server cancellation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TimeoutKind {
    /// Total acquisition time including waiting, probing and establishment.
    #[error("pool acquisition deadline expired")]
    PoolAcquire,
    /// The connection's original establishment budget expired.
    #[error("connection establishment deadline expired")]
    Connect,
    /// One operation's original total budget expired.
    #[error("operation deadline expired")]
    Operation,
    /// No network input progress occurred within the allowed wait interval.
    #[error("network read timed out without progress")]
    Read,
    /// No network output progress occurred within the allowed wait interval.
    #[error("network write timed out without progress")]
    Write,
}

/// One immutable timeout snapshot shared by every batch and internal request
/// in an operation. Readiness events alone never reset a progress interval.
#[derive(Debug)]
pub struct IoBudget {
    started: Instant,
    total: Option<Duration>,
    total_kind: TimeoutKind,
    read: Option<Duration>,
    write: Option<Duration>,
    read_wait: Option<Instant>,
    write_wait: Option<Instant>,
}

impl IoBudget {
    /// Start an establishment or operation budget at the calling boundary,
    /// before DNS, SQL binding or other work covered by that deadline.
    #[must_use]
    pub fn new(
        total_kind: TimeoutKind,
        total: Option<Duration>,
        read: Option<Duration>,
        write: Option<Duration>,
    ) -> Self {
        Self::starting_at(Instant::now(), total_kind, total, read, write)
    }

    /// Retain the public call's original monotonic start while its typed
    /// configuration is being prepared. No stage receives a new total window.
    #[must_use]
    pub fn starting_at(
        started: Instant,
        total_kind: TimeoutKind,
        total: Option<Duration>,
        read: Option<Duration>,
        write: Option<Duration>,
    ) -> Self {
        Self {
            started,
            total,
            total_kind,
            read,
            write,
            read_wait: None,
            write_wait: None,
        }
    }

    /// Check the fixed total deadline without starting a network wait.
    ///
    /// # Errors
    /// Returns the original connection/operation timeout on expiry.
    pub fn check(&self) -> Result<(), TimeoutKind> {
        if self.total.is_some() {
            self.total_remaining(Instant::now()).map(|_| ())
        } else {
            Ok(())
        }
    }

    /// Check an existing directional wait without starting or resetting one.
    ///
    /// # Errors
    /// Returns an expired total or active no-progress timeout before new I/O.
    pub fn check_io(&self, direction: Direction) -> Result<(), TimeoutKind> {
        let now = Instant::now();
        self.check_at(direction, now)
    }

    fn check_at(&self, direction: Direction, now: Instant) -> Result<(), TimeoutKind> {
        let (started, maximum, kind) = match direction {
            Direction::Read => (self.read_wait, self.read, TimeoutKind::Read),
            Direction::Write => (self.write_wait, self.write, TimeoutKind::Write),
        };
        if let (Some(started), Some(maximum)) = (started, maximum)
            && let Some(overdue) = now.saturating_duration_since(started).checked_sub(maximum)
            && self
                .total
                .and_then(|limit| {
                    now.saturating_duration_since(self.started)
                        .checked_sub(limit)
                })
                .is_none_or(|total| overdue > total)
        {
            return Err(kind);
        }
        self.total_remaining(now).map(|_| ())
    }

    /// Exclude one measured host-idle interval between streaming API calls.
    /// This shifts all existing clocks equally: already consumed library work
    /// and no-progress waiting are retained, never given a fresh allowance.
    /// Ordinary commands do not call this and keep their fixed wall deadline.
    ///
    /// # Errors
    /// Returns the original total-timeout category if a clock cannot represent
    /// the shift, leaving every clock unchanged. Never exclude I/O, host checks,
    /// input/output conversion or other work performed within a library call.
    pub fn exclude_idle(&mut self, elapsed: Duration) -> Result<(), TimeoutKind> {
        let shifted = |value: Instant| value.checked_add(elapsed).ok_or(self.total_kind);
        let started = shifted(self.started)?;
        let read_wait = self.read_wait.map(shifted).transpose()?;
        let write_wait = self.write_wait.map(shifted).transpose()?;
        self.started = started;
        self.read_wait = read_wait;
        self.write_wait = write_wait;
        Ok(())
    }

    /// Limit remaining work by an enclosing operation's original deadline.
    /// Spent time and this stream's directional timeout snapshot are retained;
    /// transaction cleanup receives no fresh total or read/write allowance.
    ///
    /// # Errors
    /// Returns the actually expired budget or an unrepresentable total bound.
    pub fn cap_total(&mut self, enclosing: &Self) -> Result<(), TimeoutKind> {
        let now = Instant::now();
        let Some(outer) = enclosing.total else {
            return self.check();
        };
        // Compare from a common origin even if both deadlines already passed.
        let origin = self.started.min(enclosing.started);
        let end = enclosing.started.duration_since(origin).as_nanos() + outer.as_nanos();
        if self.total.is_some_and(|own| {
            self.started.duration_since(origin).as_nanos() + own.as_nanos() < end
        }) {
            return self.check();
        }
        let remaining = enclosing
            .total_remaining(now)?
            .ok_or(enclosing.total_kind)?;
        self.total = Some(
            now.saturating_duration_since(self.started)
                .checked_add(remaining)
                .ok_or(enclosing.total_kind)?,
        );
        self.total_kind = enclosing.total_kind;
        Ok(())
    }

    pub(crate) fn total_remaining(&self, now: Instant) -> Result<Option<Duration>, TimeoutKind> {
        self.total
            .map(|total| {
                total
                    .checked_sub(now.saturating_duration_since(self.started))
                    .filter(|left| !left.is_zero())
                    .ok_or(self.total_kind)
            })
            .transpose()
    }

    /// Record an actual positive byte transfer, not a readiness notification.
    pub fn progress(&mut self, direction: Direction) {
        match direction {
            Direction::Read => self.read_wait = None,
            Direction::Write => self.write_wait = None,
        }
    }

    /// Bound a readiness wait by the total budget, continuous no-progress
    /// interval and the control-check cadence. Repeated waits retain their
    /// original start unless bytes were transferred.
    ///
    /// # Errors
    /// Returns the applicable total or network-wait timeout on expiry.
    pub fn wait_duration(&mut self, direction: Direction) -> Result<Duration, TimeoutKind> {
        self.wait_at(direction, Instant::now())
    }

    fn wait_at(&mut self, direction: Direction, now: Instant) -> Result<Duration, TimeoutKind> {
        Ok(self
            .remaining_at(direction, now)?
            .map_or(CONTROL_INTERVAL, |d| d.min(CONTROL_INTERVAL)))
    }

    /// Remaining event-driven wait, unlimited when no timer applies.
    /// # Errors
    /// Reports the original expired budget.
    pub fn async_wait_duration(
        &mut self,
        direction: Direction,
    ) -> Result<Option<Duration>, TimeoutKind> {
        self.remaining_at(direction, Instant::now())
    }

    fn remaining_at(
        &mut self,
        direction: Direction,
        now: Instant,
    ) -> Result<Option<Duration>, TimeoutKind> {
        self.check_at(direction, now)?;
        let mut duration = self.total_remaining(now)?;
        let (started, maximum, kind) = match direction {
            Direction::Read => (&mut self.read_wait, self.read, TimeoutKind::Read),
            Direction::Write => (&mut self.write_wait, self.write, TimeoutKind::Write),
        };
        let started = *started.get_or_insert(now);
        if let Some(maximum) = maximum {
            let left = maximum
                .checked_sub(now.saturating_duration_since(started))
                .filter(|left| !left.is_zero())
                .ok_or(kind)?;
            duration = Some(duration.map_or(left, |d| d.min(left)));
        }
        Ok(duration)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn earliest_acquisition_and_directional_deadlines_keep_their_origin() {
        use TimeoutKind::*;
        let start = Instant::now();
        let seconds = Duration::from_secs;
        let budget = |kind, n| {
            IoBudget::starting_at(
                start,
                kind,
                Some(seconds(n)),
                Some(seconds(3)),
                Some(seconds(3)),
            )
        };
        for kind in [Connect, Operation, Read, Write] {
            for (inner, outer, expected) in [(2, 4, kind), (4, 2, PoolAcquire)] {
                let mut job = budget(kind, inner);
                job.cap_total(&budget(PoolAcquire, outer)).unwrap();
                assert_eq!(job.total_remaining(start + seconds(5)), Err(expected));
            }
        }
        for (dir, kind) in [(Direction::Read, Read), (Direction::Write, Write)] {
            for (outer, expected) in [(4, kind), (2, PoolAcquire)] {
                let mut job = budget(Connect, 6);
                job.cap_total(&budget(PoolAcquire, outer)).unwrap();
                job.wait_at(dir, start).unwrap();
                assert_eq!(job.wait_at(dir, start + seconds(8)), Err(expected));
            }
        }
    }

    #[test]
    fn absent_total_does_not_check_or_reset_directional_waits() {
        let now = Instant::now();
        let mut budget = IoBudget::starting_at(
            now,
            TimeoutKind::Operation,
            None,
            Some(Duration::from_millis(1)),
            None,
        );
        budget.read_wait = Some(now + Duration::from_secs(1));
        assert_eq!(budget.check(), Ok(()));
        assert_eq!(
            budget.check_at(Direction::Read, now + Duration::from_secs(2)),
            Err(TimeoutKind::Read)
        );
        assert_eq!(budget.read_wait, Some(now + Duration::from_secs(1)));
    }

    #[test]
    fn enclosing_total_caps_without_refreshing_spent_or_directional_time() {
        let now = Instant::now();
        let mut stream = IoBudget::starting_at(
            now,
            TimeoutKind::Operation,
            Some(Duration::from_secs(10)),
            Some(Duration::from_millis(100)),
            None,
        );
        stream.read_wait = Some(now);
        // Keep distinct origins so a reset to the outer start is observable.
        std::thread::sleep(Duration::from_millis(1));
        let outer_start = Instant::now();
        let outer = IoBudget::starting_at(
            outer_start,
            TimeoutKind::Operation,
            Some(Duration::from_secs(1)),
            None,
            None,
        );
        stream.cap_total(&outer).unwrap();
        assert_eq!(stream.started, now);
        assert_eq!(stream.read, Some(Duration::from_millis(100)));
        assert_eq!(stream.read_wait, Some(now));
        assert_eq!(
            stream.total_remaining(outer_start).unwrap(),
            Some(Duration::from_secs(1))
        );
        assert_eq!(stream.check_io(Direction::Write), Ok(()));
    }

    #[test]
    fn expired_enclosing_budget_does_not_mutate_or_extend_the_old_stream() {
        let now = Instant::now();
        let mut stream = IoBudget::starting_at(
            now,
            TimeoutKind::Operation,
            Some(Duration::from_secs(10)),
            None,
            None,
        );
        let outer = IoBudget::starting_at(
            now,
            TimeoutKind::Operation,
            Some(Duration::ZERO),
            None,
            None,
        );
        assert_eq!(stream.cap_total(&outer), Err(TimeoutKind::Operation));
        assert_eq!(stream.started, now);
        assert_eq!(stream.total, Some(Duration::from_secs(10)));
    }

    #[test]
    fn excluding_user_idle_retains_consumed_total_and_no_progress_time() {
        let mut budget = IoBudget::new(
            TimeoutKind::Operation,
            Some(Duration::from_secs(1)),
            Some(Duration::from_millis(100)),
            None,
        );
        let start = budget.started;
        budget.wait_at(Direction::Read, start).unwrap();
        budget.exclude_idle(Duration::from_secs(10)).unwrap();
        assert_eq!(
            budget
                .wait_at(Direction::Read, start + Duration::from_millis(10_050))
                .unwrap(),
            Duration::from_millis(50)
        );
        assert_eq!(
            budget.wait_at(Direction::Read, start + Duration::from_millis(10_100)),
            Err(TimeoutKind::Read)
        );
        assert_eq!(
            budget
                .total_remaining(start + Duration::from_millis(10_900))
                .unwrap(),
            Some(Duration::from_millis(100))
        );
        assert_eq!(
            budget.total_remaining(start + Duration::from_secs(11)),
            Err(TimeoutKind::Operation)
        );
    }

    #[test]
    fn readiness_or_interruption_does_not_reset_the_wait() {
        let mut budget = IoBudget::new(
            TimeoutKind::Operation,
            None,
            Some(Duration::from_secs(1)),
            None,
        );
        let start = budget.started;
        budget.wait_at(Direction::Read, start).unwrap();
        assert_eq!(
            budget.wait_at(Direction::Read, start + Duration::from_secs(1)),
            Err(TimeoutKind::Read)
        );
        budget.progress(Direction::Read);
        assert!(
            budget
                .wait_at(Direction::Read, start + Duration::from_secs(1))
                .is_ok()
        );
    }

    #[test]
    fn progress_never_extends_total_deadline_and_unlimited_still_yields_control() {
        let mut budget = IoBudget::new(
            TimeoutKind::Connect,
            Some(Duration::from_secs(2)),
            None,
            None,
        );
        let start = budget.started;
        budget.progress(Direction::Write);
        assert_eq!(
            budget.wait_at(Direction::Write, start + Duration::from_secs(2)),
            Err(TimeoutKind::Connect)
        );
        let mut unlimited = IoBudget::new(TimeoutKind::Operation, None, None, None);
        assert_eq!(
            unlimited.wait_duration(Direction::Read).unwrap(),
            CONTROL_INTERVAL
        );
    }
}
