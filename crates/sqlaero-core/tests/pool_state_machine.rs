#![deny(unsafe_code)]
//! Pool transitions driven by an injected monotonic clock.
use sqlaero_core::pool::*;
use std::collections::VecDeque;
use std::time::{Duration, Instant};

fn entry(value: u8, now: Instant) -> Entry<u8> {
    Entry {
        value,
        timing: Timing::new(now, None, 0),
    }
}
fn acquire(pool: &mut Pool<u8>, now: Instant) -> Acquire<u8> {
    let stats = pool.stats();
    assert_eq!(stats.total, stats.idle + stats.in_use + stats.connecting);
    let mut expired = Vec::new();
    let action = pool.enter(1).0.acquire(now, &mut expired).unwrap();
    assert!(expired.is_empty());
    action
}
fn checkout(pool: &mut Pool<u8>, now: Instant, id: u8) -> (Slot, Entry<u8>) {
    let Acquire::Connect(dial) = acquire(pool, now) else {
        panic!()
    };
    let (mut slot, item) = pool
        .enter(1)
        .0
        .connected(dial, Some(entry(id, now)))
        .ok()
        .flatten()
        .unwrap();
    assert!(pool.enter(1).0.deliver(&mut slot));
    assert!(!pool.enter(1).0.deliver(&mut slot));
    (slot, item)
}
#[test]
fn ticketless_cancellation_survives_close_but_does_not_cross_fork() {
    let mut pool = Pool::<u8>::new(PoolConfig::default(), 1).unwrap();
    let mut turn = pool.enter(1).0;
    let epoch = turn.epoch();
    turn.cancel(epoch);
    assert!(turn.close().is_empty());
    turn.cancel(epoch);
    assert_eq!(
        pool.stats(),
        PoolStats {
            cancellations: 2,
            ..PoolStats::default()
        }
    );

    let before_fork = pool.stats();
    pool.enter(2).0.cancel(epoch);
    assert_eq!(pool.stats(), before_fork);
}

#[test]
fn opening_is_atomic_retryable_and_close_is_terminal() {
    let now = Instant::now();
    let mut pool = Pool::new(
        PoolConfig {
            min_size: 2,
            ..PoolConfig::default()
        },
        1,
    )
    .unwrap();
    assert!(!pool.warn_on_drop());
    for success in [false, true] {
        let (mut turn, _) = pool.enter(1);
        let Open::Start(owner) = turn.begin_open(now, || ()).unwrap() else {
            panic!()
        };
        let Open::Pending(follower) = turn.begin_open(now, || ()).unwrap() else {
            panic!()
        };
        let first = turn.warm(&owner).unwrap();
        assert!(turn.warm(&owner).is_none());

        assert!(turn.connect_succeeded(first, entry(1, now)).is_ok());
        assert!(turn.finish_open(&owner, now).is_none());
        let second = turn.warm(&owner).unwrap();
        assert!(turn.warm(&owner).is_none());
        if success {
            assert!(turn.connect_succeeded(second, entry(2, now)).is_ok());
            assert!(turn.finish_open(&owner, now).unwrap().is_empty());
            assert!(matches!(turn.begin_open(now, || ()), Ok(Open::Ready)));
            assert!(pool.warn_on_drop());
        } else {
            assert_eq!(turn.connect_failed(second, &Failure::Error(())).len(), 1);
            assert_eq!(pool.state(), State::Created);
            assert!(!pool.warn_on_drop());
        }
        let mut turn = pool.enter(1).0;
        let wake = turn.pop_wakeup().unwrap();
        assert!(matches!(
            (success, wake.grant),
            (true, Grant::Opened) | (false, Grant::Failed(_))
        ));
        assert!(turn.leave_queue(follower, now, Exit::Received).is_none());
    }
    assert_eq!(pool.stats().connect_errors, 1);
    assert_eq!(pool.stats().connects, 3);
    assert_eq!(pool.enter(1).0.close().len(), 2);
    assert!(pool.enter(1).0.close().is_empty());
    assert!(matches!(
        pool.enter(1).0.begin_open(now, || ()),
        Ok(Open::Closed)
    ));
    assert!(matches!(acquire(&mut pool, now), Acquire::Closed));
    assert!(!pool.warn_on_drop());
}

#[test]
fn lifo_probe_boundary_and_mutually_exclusive_outcomes() {
    let now = Instant::now();
    let mut pool = Pool::new(PoolConfig::default(), 1).unwrap();
    let (first, a) = checkout(&mut pool, now, 1);
    assert!(pool.warn_on_drop());
    assert_eq!(pool.stats().total, 1);
    let (second, b) = checkout(&mut pool, now, 2);
    let mut expired = Vec::new();
    for (slot, item) in [(first, a), (second, b)] {
        pool.enter(1)
            .0
            .release(slot, Return::Idle(item, true), now, &mut expired)
            .unwrap();
    }
    let Acquire::Candidate(slot, item, false) =
        acquire(&mut pool, now + Duration::from_millis(499))
    else {
        panic!()
    };
    assert_eq!(item.value, 2);
    pool.enter(1)
        .0
        .release(slot, Return::Leak, now, &mut expired)
        .unwrap();
    let Acquire::Candidate(slot, item, true) = acquire(&mut pool, now + IDLE_PING_THRESHOLD) else {
        panic!()
    };
    assert_eq!(item.value, 1);
    pool.enter(1)
        .0
        .release(slot, Return::Discard, now, &mut expired)
        .unwrap();
    assert_eq!(
        pool.stats(),
        PoolStats {
            acquires: 2,
            connects: 2,
            resets: 2,
            leaks: 1,
            discards: 1,
            ..PoolStats::default()
        }
    );
}
#[test]
fn lifetime_precedes_cold_eviction_and_counts_occupied_slots() {
    let now = Instant::now();
    let seconds = Duration::from_secs;
    for (seed, age) in [(0, 10), (u32::MAX, 9)] {
        assert_eq!(
            Timing::new(now, Some(seconds(10)), seed).expires_at,
            Some(now + seconds(age))
        );
    }
    let mut pool = Pool::new(
        PoolConfig {
            min_size: 2,
            max_idle_time: Some(seconds(1)),
            ..PoolConfig::default()
        },
        1,
    )
    .unwrap();
    let mut expired = Vec::new();
    let (first, a) = checkout(&mut pool, now, 1);
    let (second, mut b) = checkout(&mut pool, now, 2);
    let (third, c) = checkout(&mut pool, now, 3);
    b.timing.expires_at = Some(now + seconds(1));
    for (slot, item) in [(first, a), (second, b)] {
        pool.enter(1)
            .0
            .release(slot, Return::Idle(item, false), now, &mut expired)
            .unwrap();
    }
    pool.enter(1)
        .0
        .release(
            third,
            Return::Idle(c, false),
            now + seconds(1),
            &mut expired,
        )
        .unwrap();
    assert_eq!(expired.len(), 1);
    assert_eq!(expired[0].value, 2);
    assert_eq!(pool.stats().idle, 2);
    let Acquire::Candidate(slot, mut item, false) = acquire(&mut pool, now + seconds(1)) else {
        panic!()
    };
    assert_eq!(item.value, 3);
    item.timing.expires_at = Some(now + seconds(2));
    pool.enter(1)
        .0
        .release(
            slot,
            Return::Idle(item, false),
            now + seconds(2),
            &mut expired,
        )
        .unwrap();
    assert_eq!(pool.stats().idle, 1);
    assert_eq!(pool.stats().expirations, 2);
    assert_eq!(pool.stats().discards, 0);
    let mut pool = Pool::new(
        PoolConfig {
            min_size: 1,
            max_idle_time: Some(seconds(1)),
            ..PoolConfig::default()
        },
        1,
    )
    .unwrap();
    let (slot, item) = checkout(&mut pool, now, 1);
    let _occupied = checkout(&mut pool, now, 2);
    pool.enter(1)
        .0
        .release(slot, Return::Idle(item, false), now, &mut expired)
        .unwrap();
    assert!(matches!(
        pool.enter(1).0.acquire(now + seconds(1), &mut expired),
        Ok(Acquire::Connect(_))
    ));
    assert_eq!(pool.stats().expirations, 1);
}
#[test]
fn queue_limits_interrupts_and_deadlines() {
    let now = Instant::now();
    for limit in [Some(0), Some(1), None] {
        let mut pool = Pool::<u8>::new(
            PoolConfig {
                max_size: 1,
                max_waiting: limit,
                ..PoolConfig::default()
            },
            1,
        )
        .unwrap();
        let Acquire::Connect(dial) = acquire(&mut pool, now) else {
            panic!()
        };
        let mut waiting = Vec::new();
        for _ in 0..2 {
            match acquire(&mut pool, now) {
                Acquire::RejectWaitLimit => assert_eq!(limit, Some(waiting.len())),
                Acquire::Wait(ticket) => waiting.push(ticket),
                _ => panic!(),
            }
        }
        let n = limit.unwrap_or(2);
        assert_eq!(pool.stats().waiting, n);
        for (index, ticket) in waiting.into_iter().enumerate() {
            pool.enter(1).0.leave_queue(
                ticket,
                now + Duration::from_millis(250),
                if index == 0 {
                    Exit::Timeout
                } else {
                    Exit::Cancelled
                },
            );
        }
        assert!(
            pool.enter(1)
                .0
                .connect_failed(dial, &Failure::Error(()))
                .is_empty()
        );
        assert_eq!(
            pool.stats(),
            PoolStats {
                waits: n as u64,
                wait_seconds: n as f64 * 0.25,
                timeouts: u64::from(n > 0),
                cancellations: u64::from(n > 1),
                rejections: (2 - n) as u64,
                connect_errors: 1,
                ..PoolStats::default()
            }
        );
    }
}
#[test]
fn fork_rejects_late_tickets_and_detaches_inherited_idle() {
    let now = Instant::now();
    let mut pool = Pool::new(
        PoolConfig {
            max_size: 3,
            ..PoolConfig::default()
        },
        1,
    )
    .unwrap();
    let (slot, item) = checkout(&mut pool, now, 1);
    let (other, other_item) = checkout(&mut pool, now, 2);
    let Acquire::Connect(dial) = acquire(&mut pool, now) else {
        panic!()
    };
    let Acquire::Wait(waiter) = acquire(&mut pool, now) else {
        panic!()
    };
    pool.enter(1)
        .0
        .release(other, Return::Idle(other_item, false), now, &mut Vec::new())
        .unwrap();
    let mut turn = pool.enter(1).0;
    let grant = turn.pop_wakeup().unwrap().grant;
    assert!(turn.relay_unclaimed(grant, now).is_empty());
    let (mut child, inherited) = pool.enter(2);
    assert_eq!(inherited.unwrap().idle.len(), 1);
    assert_eq!(child.epoch(), 1);
    assert!(child.leave_queue(waiter, now, Exit::Cancelled).is_none());
    assert!(child.connect_succeeded(dial, entry(3, now)).is_err());
    assert!(
        child
            .release(slot, Return::Idle(item, false), now, &mut Vec::new())
            .unwrap()
            .is_some()
    );
    assert_eq!(pool.enter(2).0.epoch(), 1);
    assert_eq!(
        pool.stats(),
        PoolStats {
            acquires: 2,
            connects: 2,
            waits: 1,
            ..PoolStats::default()
        }
    );
}

#[test]
fn zero_warmup_bounds_and_late_completions_after_close() {
    for config in [
        PoolConfig {
            max_size: 0,
            ..PoolConfig::default()
        },
        PoolConfig {
            min_size: 11,
            ..PoolConfig::default()
        },
        PoolConfig {
            max_idle_time: Some(Duration::ZERO),
            ..PoolConfig::default()
        },
        PoolConfig {
            acquire_timeout: Some(Duration::ZERO),
            ..PoolConfig::default()
        },
        PoolConfig {
            max_lifetime: Some(Duration::ZERO),
            ..PoolConfig::default()
        },
    ] {
        assert!(Pool::<u8>::new(config, 1).is_err())
    }
    let now = Instant::now();
    let mut pool = Pool::new(
        PoolConfig {
            min_size: 0,
            max_size: 2,
            ..PoolConfig::default()
        },
        1,
    )
    .unwrap();
    let (mut turn, _) = pool.enter(1);
    let Open::Start(owner) = turn.begin_open(now, || ()).unwrap() else {
        panic!()
    };
    assert!(turn.warm(&owner).is_none());
    assert!(turn.finish_open(&owner, now).unwrap().is_empty());
    assert!(turn.pop_wakeup().is_none());
    assert!(!turn.has_wakeups());
    let (slot, item) = checkout(&mut pool, now, 1);
    let Acquire::Connect(dial) = acquire(&mut pool, now) else {
        panic!()
    };
    let Acquire::Wait(waiter) = acquire(&mut pool, now) else {
        panic!()
    };
    let (mut turn, _) = pool.enter(1);
    assert!(turn.close().is_empty());
    assert!(turn.has_wakeups());
    assert!(matches!(turn.pop_wakeup().unwrap().grant, Grant::Closed));
    assert!(turn.leave_queue(waiter, now, Exit::Received).is_none());
    assert!(turn.connect_succeeded(dial, entry(2, now)).is_err());
    assert!(
        turn.release(slot, Return::Idle(item, false), now, &mut Vec::new())
            .unwrap()
            .is_some()
    );
    assert!(matches!(acquire(&mut pool, now), Acquire::Closed));
    assert_eq!(
        pool.stats(),
        PoolStats {
            acquires: 1,
            connects: 2,
            discards: 2,
            waits: 1,
            ..PoolStats::default()
        }
    );
}

#[test]
fn pending_dial_does_not_replace_the_last_live_session() {
    let now = Instant::now();
    let mut pool = Pool::new(
        PoolConfig {
            min_size: 1,
            max_size: 2,
            max_idle_time: Some(Duration::from_secs(1)),
            ..PoolConfig::default()
        },
        1,
    )
    .unwrap();
    let (slot, item) = checkout(&mut pool, now, 42);
    let Acquire::Connect(dial) = acquire(&mut pool, now) else {
        panic!()
    };
    pool.enter(1)
        .0
        .release(slot, Return::Idle(item, false), now, &mut Vec::new())
        .unwrap();
    assert_eq!(pool.stats().total, 2);
    let Acquire::Candidate(_, item, true) = acquire(&mut pool, now + Duration::from_secs(1)) else {
        panic!()
    };
    assert_eq!(item.value, 42);
    assert!(
        pool.enter(1)
            .0
            .connect_failed(dial, &Failure::Error(()))
            .is_empty()
    );
    assert_eq!(pool.stats().total, 1);
    assert_eq!(pool.stats().expirations, 0);
}

#[test]
fn spurious_wakes_preserve_queue_admission_and_elapsed_time() {
    let now = Instant::now();
    let mut pool = Pool::new(
        PoolConfig {
            max_size: 1,
            max_waiting: Some(1),
            ..PoolConfig::default()
        },
        1,
    )
    .unwrap();
    let (slot, item) = checkout(&mut pool, now, 1);
    let Acquire::Wait(waiter) = acquire(&mut pool, now) else {
        panic!()
    };
    let mut expired = Vec::new();
    for _ in 1..5 {
        assert!(pool.enter(1).0.pop_wakeup().is_none());
        assert_eq!(pool.stats().waiting, 1);
        assert_eq!(pool.stats().waits, 1);
        assert_eq!(pool.stats().rejections, 0);
    }
    pool.enter(1)
        .0
        .release(slot, Return::Idle(item, false), now, &mut expired)
        .unwrap();
    let mut turn = pool.enter(1).0;
    let grant = turn.pop_wakeup().unwrap().grant;
    let end = now + Duration::from_millis(250);
    let Grant::Candidate(slot, item, false) = turn.claim(waiter, grant, end).grant else {
        panic!()
    };
    turn.release(slot, Return::Idle(item, false), end, &mut expired)
        .unwrap();
    assert_eq!(turn.close().len(), 1);
    assert_eq!(turn.snapshot().1.total, 0);
    assert_eq!(pool.stats().waiting, 0);
    assert_eq!(pool.stats().wait_seconds, 0.25);
}

fn queued(turn: &mut Turn<'_, u8, u8>, now: Instant, id: u8) -> Waiter {
    let Acquire::Wait(ticket) = turn.acquire_with(now, &mut Vec::new(), || id).unwrap() else {
        panic!()
    };
    ticket
}

#[test]
fn parallel_publication_reserves_fifo_before_barging_and_relays_both_resources() {
    let now = Instant::now();
    let mut pool = Pool::<u8, u8>::new(
        PoolConfig {
            min_size: 2,
            max_size: 3,
            ..PoolConfig::default()
        },
        1,
    )
    .unwrap();
    let mut turn = pool.enter(1).0;
    let Open::Start(owner) = turn.begin_open(now, || panic!()).unwrap() else {
        panic!()
    };
    let first = turn.warm_parallel(&owner).unwrap();
    let second = turn.warm_parallel(&owner).unwrap();
    assert!(turn.warm_parallel(&owner).is_none());
    let tickets: Vec<_> = (0..5).map(|id| queued(&mut turn, now, id)).collect();
    assert!(turn.connect_succeeded(second, entry(2, now)).is_ok());
    assert!(turn.finish_open(&owner, now).is_none());
    assert!(!turn.has_wakeups());
    assert!(turn.connect_succeeded(first, entry(1, now)).is_ok());
    assert!(turn.finish_open(&owner, now).unwrap().is_empty());
    let a = turn.pop_wakeup().unwrap();
    let b = turn.pop_wakeup().unwrap();
    let c = turn.pop_wakeup().unwrap();
    assert_eq!([a.waiter, b.waiter, c.waiter], [0, 1, 2]);
    assert!(!turn.has_wakeups());
    assert!(matches!(&a.grant,Grant::Candidate(_,item,false) if item.value==1));
    assert!(matches!(&b.grant,Grant::Candidate(_,item,false) if item.value==2));
    assert!(matches!(&c.grant, Grant::Connect(_)));
    let last = queued(&mut turn, now, 5);
    let end = now + Duration::from_millis(250);
    let mut tickets = tickets.into_iter();
    assert!(
        turn.leave_queue(tickets.next().unwrap(), end, Exit::Cancelled)
            .is_none()
    );
    assert!(turn.relay_unclaimed(a.grant, end).is_empty());
    assert!(
        turn.leave_queue(tickets.next().unwrap(), end, Exit::Received)
            .is_none()
    );
    assert!(
        turn.leave_queue(tickets.next().unwrap(), end, Exit::Timeout)
            .is_none()
    );
    assert!(turn.relay_unclaimed(c.grant, end).is_empty());
    let d = turn.pop_wakeup().unwrap();
    let e = turn.pop_wakeup().unwrap();
    assert_eq!([d.waiter, e.waiter], [3, 4]);
    assert!(matches!(&d.grant,Grant::Candidate(_,item,false) if item.value==1));
    assert!(matches!(e.grant, Grant::Connect(_)));
    for ticket in tickets {
        assert!(turn.leave_queue(ticket, end, Exit::Received).is_none());
    }
    assert_eq!(turn.leave_queue(last, end, Exit::Cancelled), Some(5));
    assert!(turn.relay_unclaimed(b.grant, end).is_empty());
    let stats = pool.stats();
    assert_eq!(
        (
            stats.waits,
            stats.wait_seconds,
            stats.cancellations,
            stats.timeouts
        ),
        (6, 1.5, 2, 1)
    );
    assert_eq!(
        (
            stats.total,
            stats.idle,
            stats.in_use,
            stats.connecting,
            stats.waiting
        ),
        (3, 1, 1, 1, 0)
    );
    assert_eq!(
        (stats.discards, stats.rejections, stats.connect_errors),
        (0, 0, 0)
    );
    let mut turn = pool.enter(1).0;
    assert!(turn.relay_unclaimed(d.grant, end).is_empty());
    assert!(turn.relay_unclaimed(e.grant, end).is_empty());
    assert_eq!(turn.close().len(), 2);
    assert_eq!(turn.snapshot().1.total, 0);
}

#[test]
fn failed_probe_keeps_priority_and_cancellation_has_its_own_ledger() {
    let now = Instant::now();
    let mut pool = Pool::new(
        PoolConfig {
            max_size: 1,
            ..PoolConfig::default()
        },
        1,
    )
    .unwrap();
    let (slot, item) = checkout(&mut pool, now, 42);
    let mut turn = pool.enter(1).0;
    turn.release(slot, Return::Idle(item, false), now, &mut Vec::new())
        .unwrap();
    let later = now + IDLE_PING_THRESHOLD;
    let Acquire::Candidate(slot, _, true) = turn
        .acquire_with(later, &mut Vec::new(), || panic!())
        .unwrap()
    else {
        panic!()
    };
    let Acquire::Wait(ticket) = turn.acquire_with(later, &mut Vec::new(), || ()).unwrap() else {
        panic!()
    };
    let dial = turn.probe_failed(slot).unwrap();
    assert!(!turn.has_wakeups());
    assert_eq!(turn.snapshot().1.connecting, 1);
    assert!(turn.connect_failed(dial, &Failure::Cancelled).is_empty());
    let Grant::Connect(dial) = turn.pop_wakeup().unwrap().grant else {
        panic!()
    };
    assert!(turn.leave_queue(ticket, later, Exit::Received).is_none());
    let (slot, _) = turn
        .connect_succeeded(dial, entry(2, later))
        .ok()
        .flatten()
        .unwrap();
    turn.release(slot, Return::Cancelled, later, &mut Vec::new())
        .unwrap();
    let (slot, _) = checkout(&mut pool, later, 3);
    pool.enter(1)
        .0
        .release(slot, Return::Cancelled, later, &mut Vec::new())
        .unwrap();
    assert_eq!(
        pool.stats(),
        PoolStats {
            waits: 1,
            acquires: 2,
            connects: 3,
            discards: 4,
            cancellations: 3,
            ..PoolStats::default()
        }
    );
}

#[test]
fn opening_cancellation_is_local_until_owner_revokes_the_generation() {
    let now = Instant::now();
    let mut pool = Pool::<u8, u8>::new(
        PoolConfig {
            min_size: 3,
            ..PoolConfig::default()
        },
        1,
    )
    .unwrap();
    let mut turn = pool.enter(1).0;
    let Open::Start(owner) = turn.begin_open(now, || panic!()).unwrap() else {
        panic!()
    };
    let Open::Pending(cancelled) = turn.begin_open(now, || 1).unwrap() else {
        panic!()
    };
    let Open::Pending(live) = turn.begin_open(now, || 2).unwrap() else {
        panic!()
    };
    let completed = turn.warm_parallel(&owner).unwrap();
    let late = turn.warm_parallel(&owner).unwrap();
    let failed = turn.warm_parallel(&owner).unwrap();
    assert!(turn.connect_succeeded(completed, entry(1, now)).is_ok());
    assert!(turn.leave_queue(cancelled, now, Exit::Cancelled).is_some());
    assert_eq!(turn.snapshot().0, State::Opening);
    assert_eq!(turn.snapshot().1.connecting, 2);
    assert!(!turn.has_wakeups());
    assert_eq!(turn.cancel_open(owner).len(), 1);
    assert_eq!(turn.snapshot().1.discards, 1);
    assert_eq!(turn.snapshot().0, State::Created);
    let wake = turn.pop_wakeup().unwrap();
    assert_eq!(wake.waiter, 2);
    assert!(matches!(wake.grant, Grant::Retry));
    assert!(turn.leave_queue(live, now, Exit::Received).is_none());
    let Open::Start(next) = turn.begin_open(now, || panic!()).unwrap() else {
        panic!()
    };
    let current = turn.warm_parallel(&next).unwrap();
    assert!(turn.connect_succeeded(late, entry(2, now)).is_err());
    assert!(turn.connect_failed(failed, &Failure::Error(())).is_empty());
    assert_eq!(turn.snapshot().1.connecting, 1);
    assert!(turn.connect_succeeded(current, entry(3, now)).is_ok());
    assert_eq!(turn.snapshot().1.cancellations, 2);
    assert_eq!(turn.snapshot().1.connect_errors, 0);
}

#[test]
fn first_failure_is_shared_and_releases_demand_without_retrying_warmup() {
    let now = Instant::now();
    let mut pool = Pool::<u8, u8, &str>::new(
        PoolConfig {
            min_size: 3,
            max_size: 3,
            ..PoolConfig::default()
        },
        1,
    )
    .unwrap();
    let mut turn = pool.enter(1).0;
    let Open::Start(owner) = turn.begin_open(now, || panic!()).unwrap() else {
        panic!()
    };
    let first = turn.warm_parallel(&owner).unwrap();
    let failed = turn.warm_parallel(&owner).unwrap();
    let stale = turn.warm_parallel(&owner).unwrap();
    let mut followers = Vec::new();
    for id in 1..=2 {
        let Open::Pending(ticket) = turn.begin_open(now, || id).unwrap() else {
            panic!()
        };
        followers.push(ticket);
    }
    let Acquire::Wait(ticket) = turn.acquire_with(now, &mut Vec::new(), || 3).unwrap() else {
        panic!()
    };
    assert!(turn.connect_succeeded(first, entry(1, now)).is_ok());
    assert_eq!(
        turn.connect_failed(failed, &Failure::Error("offline"))
            .len(),
        1
    );
    for (id, follower) in (1..=2).zip(followers) {
        let wake = turn.pop_wakeup().unwrap();
        assert_eq!(wake.waiter, id);
        assert!(matches!(wake.grant,Grant::Failed(err) if err=="offline"));
        assert!(turn.leave_queue(follower, now, Exit::Received).is_none());
    }
    let wake = turn.pop_wakeup().unwrap();
    assert_eq!(wake.waiter, 3);
    assert!(matches!(wake.grant, Grant::Connect(_)));
    assert!(turn.leave_queue(ticket, now, Exit::Received).is_none());
    assert!(turn.connect_succeeded(stale, entry(2, now)).is_err());
    assert_eq!(turn.snapshot().1.connecting, 1);
    assert_eq!(turn.snapshot().1.connect_errors, 1);
    assert!(turn.finish_open(&owner, now).is_none());
    assert!(turn.relay_unclaimed(wake.grant, now).is_empty());
    assert_eq!(turn.snapshot().1.total, 0);
}

use sqlaero_core::transport::asynchronous::CancelGate;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};
use tokio::sync::oneshot;

type AsyncPool = Arc<Mutex<Pool<u8, oneshot::Sender<Grant<u8>>>>>;

/// Owns a queued ticket until synchronous claim or cancellation. Construct
/// immediately after admission, before yielding. Drop outside the pool lock.
/// The cancellation callback must settle the ticket and relay any payload
/// in one transition, then flush notifications after unlocking.
struct PendingGrant<T, E, F: FnOnce(Waiter, Option<Grant<T, E>>, Exit)> {
    receiver: tokio::sync::oneshot::Receiver<Grant<T, E>>,
    pending: Option<(Waiter, F)>,
}

impl<T, E, F: FnOnce(Waiter, Option<Grant<T, E>>, Exit)> PendingGrant<T, E, F> {
    /// Arm cancellation for a newly admitted receiver.
    fn new(
        receiver: tokio::sync::oneshot::Receiver<Grant<T, E>>,
        ticket: Waiter,
        cancel: F,
    ) -> Self {
        Self {
            receiver,
            pending: Some((ticket, cancel)),
        }
    }

    /// Pass both values directly to Turn::claim before any further await.
    /// Sender loss cancels the ticket and returns None.
    async fn receive(mut self) -> Option<(Waiter, Grant<T, E>)> {
        self.wait().await
    }

    /// Borrow the receiver so a losing select branch can still call timeout.
    async fn wait(&mut self) -> Option<(Waiter, Grant<T, E>)> {
        let grant = (&mut self.receiver).await.ok()?;
        let (ticket, _) = self.pending.take()?;
        Some((ticket, grant))
    }

    /// Disarm cancellation and relay any racing grant as a timeout.
    fn timeout(mut self) {
        self.settle(Exit::Timeout);
    }

    fn settle(&mut self, reason: Exit) {
        if let Some((ticket, cancel)) = self.pending.take() {
            // After close, either send returns its payload or try_recv owns it.
            self.receiver.close();
            cancel(ticket, self.receiver.try_recv().ok(), reason);
        }
    }
}

impl<T, E, F: FnOnce(Waiter, Option<Grant<T, E>>, Exit)> Drop for PendingGrant<T, E, F> {
    fn drop(&mut self) {
        self.settle(Exit::Cancelled);
    }
}

type ReceiverGuard<F> = PendingGrant<u8, (), F>;

fn guarded(
    pool: AsyncPool,
    rx: oneshot::Receiver<Grant<u8>>,
    ticket: Waiter,
    clock: impl Fn() -> Instant,
) -> ReceiverGuard<impl FnOnce(Waiter, Option<Grant<u8>>, Exit)> {
    PendingGrant::new(rx, ticket, move |ticket, grant, reason| {
        let detached = {
            let mut guard = pool.lock().unwrap();
            let mut turn = guard.enter(1).0;
            let now = clock();
            let removed = turn.leave_queue(ticket, now, reason);
            let retired = grant.map(|grant| turn.relay_unclaimed(grant, now));
            (removed, retired)
        };
        drop(detached);
        flush(&pool);
    })
}

fn flush(pool: &AsyncPool) {
    loop {
        let notification = pool.lock().unwrap().enter(1).0.pop_wakeup();
        let Some(wake) = notification else { return };
        if let Err(grant) = wake.waiter.send(wake.grant) {
            assert!(
                pool.lock()
                    .unwrap()
                    .enter(1)
                    .0
                    .relay_unclaimed(grant, Instant::now())
                    .is_empty()
            );
        }
    }
}

#[test]
fn oneshot_cancel_gate_settles_each_transfer_once() {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .enable_time()
        .build()
        .unwrap()
        .block_on(async {
            tokio::time::timeout(Duration::from_secs(10), async {
                let now = Instant::now();
                let pool: AsyncPool = Arc::new(Mutex::new(
                    Pool::new(
                        PoolConfig {
                            max_size: 8,
                            ..PoolConfig::default()
                        },
                        1,
                    )
                    .unwrap(),
                ));
                let mut held = Vec::new();
                let mut tasks = Vec::new();
                let settlements = Arc::new(AtomicUsize::new(0));
                let mut seed = 0x51a7_u32;
                let mut dropped = Vec::new();
                let mut cancelled = 0;
                for _ in 0..8 {
                    let Acquire::Connect(dial) = pool
                        .lock()
                        .unwrap()
                        .enter(1)
                        .0
                        .acquire_with(now, &mut Vec::new(), || panic!())
                        .unwrap()
                    else {
                        panic!()
                    };
                    held.push(dial);
                }
                for id in 0..512 {
                    let (tx, rx) = oneshot::channel();
                    let Acquire::Wait(ticket) = pool
                        .lock()
                        .unwrap()
                        .enter(1)
                        .0
                        .acquire_with(now, &mut Vec::new(), || tx)
                        .unwrap()
                    else {
                        panic!()
                    };
                    // Fixed-seed cancellation schedule, with a guaranteed rejected first send.
                    seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                    if id == 0 || seed % 5 == 1 {
                        drop(rx);
                        dropped.push(ticket);
                        continue;
                    }
                    let cancel = seed % 3 == 1;
                    cancelled += usize::from(cancel);
                    let pool = pool.clone();
                    let settlements = settlements.clone();
                    let pending = guarded(pool.clone(), rx, ticket, Instant::now);
                    tasks.push(tokio::spawn(async move {
                        let (ticket, grant) = pending.receive().await.unwrap();
                        let (slot, item) = {
                            let mut guard = pool.lock().unwrap();
                            let mut turn = guard.enter(1).0;
                            let grant = turn.claim(ticket, grant, Instant::now()).grant;
                            let (mut slot, item) = match grant {
                                Grant::Connect(dial) => turn
                                    .connect_succeeded(dial, entry(1, now))
                                    .ok()
                                    .flatten()
                                    .unwrap(),
                                Grant::Candidate(slot, item, _) => (slot, item),
                                _ => panic!(),
                            };
                            assert!(turn.deliver(&mut slot));
                            (slot, item)
                        };
                        tokio::task::yield_now().await;
                        if cancel {
                            let gate = Arc::new(CancelGate::with_settlement(move |success| {
                                assert!(!success);
                                settlements.fetch_add(1, Ordering::SeqCst);
                                pool.lock()
                                    .unwrap()
                                    .enter(1)
                                    .0
                                    .release(
                                        slot,
                                        Return::Cancelled,
                                        Instant::now(),
                                        &mut Vec::new(),
                                    )
                                    .unwrap();
                                flush(&pool);
                            }));
                            let other = gate.clone();
                            let race = tokio::spawn(async move { other.cancel() });
                            gate.cancel();
                            race.await.unwrap();
                        } else {
                            pool.lock()
                                .unwrap()
                                .enter(1)
                                .0
                                .release(
                                    slot,
                                    Return::Idle(item, false),
                                    Instant::now(),
                                    &mut Vec::new(),
                                )
                                .unwrap();
                            flush(&pool);
                        }
                    }));
                }
                for dial in held {
                    assert!(
                        pool.lock()
                            .unwrap()
                            .enter(1)
                            .0
                            .relay_unclaimed(Grant::Connect(dial), now)
                            .is_empty()
                    );
                }
                flush(&pool);
                for task in tasks {
                    task.await.unwrap();
                }
                let mut guard = pool.lock().unwrap();
                let rejected = dropped.len();
                for ticket in dropped {
                    assert!(
                        guard
                            .enter(1)
                            .0
                            .leave_queue(ticket, Instant::now(), Exit::Cancelled)
                            .is_none()
                    );
                }
                let stats = guard.stats();
                assert_eq!(settlements.load(Ordering::SeqCst), cancelled);
                assert_eq!(stats.waits, 512);
                assert_eq!(stats.acquires, 512 - rejected as u64);
                assert_eq!(stats.cancellations, (cancelled + rejected) as u64);
                assert_eq!(stats.discards, cancelled as u64);
                assert_eq!(stats.connects, stats.discards + stats.idle as u64);
                assert_eq!((stats.waiting, stats.in_use, stats.connecting), (0, 0, 0));
                assert_eq!(stats.total, stats.idle);
                assert!(stats.total <= 8);
                assert!(!guard.enter(1).0.has_wakeups());
            })
            .await
            .unwrap();
        });
}

#[test]
fn warmup_sweep_grants_multiple_dials_and_late_cancellation_cannot_unlink_reused_node() {
    let now = Instant::now();
    let mut pool = Pool::<u8, u8>::new(
        PoolConfig {
            min_size: 2,
            max_size: 2,
            ..PoolConfig::default()
        },
        1,
    )
    .unwrap();
    let mut turn = pool.enter(1).0;
    let Open::Start(owner) = turn.begin_open(now, || panic!()).unwrap() else {
        panic!()
    };
    let first = queued(&mut turn, now, 1);
    let second = queued(&mut turn, now, 2);
    for id in 1..=2 {
        let dial = turn.warm(&owner).unwrap();
        let mut item = entry(id, now);
        item.timing.expires_at = Some(now + Duration::from_secs(1));
        assert!(turn.connect_succeeded(dial, item).is_ok());
    }
    let end = now + Duration::from_secs(1);
    assert_eq!(turn.finish_open(&owner, end).unwrap().len(), 2);
    assert_eq!(turn.snapshot().1.expirations, 2);
    let a = turn.pop_wakeup().unwrap();
    let b = turn.pop_wakeup().unwrap();
    assert_eq!([a.waiter, b.waiter], [1, 2]);
    assert!(matches!(a.grant, Grant::Connect(_)));
    assert!(matches!(b.grant, Grant::Connect(_)));
    let third = queued(&mut turn, end, 3);
    let fourth = queued(&mut turn, end, 4);
    assert!(turn.leave_queue(first, end, Exit::Cancelled).is_none());
    assert!(turn.leave_queue(second, end, Exit::Timeout).is_none());
    assert!(turn.relay_unclaimed(a.grant, end).is_empty());
    assert!(turn.relay_unclaimed(b.grant, end).is_empty());
    for (id, ticket) in [(3, third), (4, fourth)] {
        let wake = turn.pop_wakeup().unwrap();
        assert_eq!(wake.waiter, id);
        assert!(turn.leave_queue(ticket, end, Exit::Cancelled).is_none());
        assert!(turn.relay_unclaimed(wake.grant, end).is_empty());
    }
    assert_eq!(turn.snapshot().1.total, 0);
    assert_eq!(turn.snapshot().1.waiting, 0);
}

#[test]
fn rejected_idle_send_passes_the_same_session_to_the_next_receiver() {
    let now = Instant::now();
    let mut pool = Pool::<u8, oneshot::Sender<Grant<u8>>>::new(
        PoolConfig {
            max_size: 1,
            ..PoolConfig::default()
        },
        1,
    )
    .unwrap();
    let mut turn = pool.enter(1).0;
    let Acquire::Connect(dial) = turn
        .acquire_with(now, &mut Vec::new(), || panic!())
        .unwrap()
    else {
        panic!()
    };
    let (slot, item) = turn
        .connect_succeeded(dial, entry(77, now))
        .ok()
        .flatten()
        .unwrap();
    let (tx, rx) = oneshot::channel();
    let Acquire::Wait(first) = turn.acquire_with(now, &mut Vec::new(), || tx).unwrap() else {
        panic!()
    };
    let (tx, mut live) = oneshot::channel();
    let Acquire::Wait(second) = turn.acquire_with(now, &mut Vec::new(), || tx).unwrap() else {
        panic!()
    };
    turn.release(slot, Return::Idle(item, false), now, &mut Vec::new())
        .unwrap();
    let wake = turn.pop_wakeup().unwrap();
    drop(rx);
    let grant = wake.waiter.send(wake.grant).err().unwrap();
    assert!(turn.leave_queue(first, now, Exit::Cancelled).is_none());
    assert!(turn.relay_unclaimed(grant, now).is_empty());
    let wake = turn.pop_wakeup().unwrap();
    assert!(wake.waiter.send(wake.grant).is_ok());
    let Grant::Candidate(slot, item, false) = live.try_recv().unwrap() else {
        panic!()
    };
    assert_eq!(item.value, 77);
    assert!(turn.leave_queue(second, now, Exit::Received).is_none());
    turn.release(slot, Return::Idle(item, false), now, &mut Vec::new())
        .unwrap();
    assert_eq!(
        pool.stats(),
        PoolStats {
            idle: 1,
            total: 1,
            waits: 2,
            connects: 1,
            cancellations: 1,
            ..PoolStats::default()
        }
    );
}

#[test]
fn sent_before_first_poll_cancellation_relays_until_empty() {
    let now = Instant::now();
    let end = now + Duration::from_millis(250);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    for candidate in [false, true] {
        for close in [false, true] {
            let pool: AsyncPool = Arc::new(Mutex::new(
                Pool::new(
                    PoolConfig {
                        max_size: 1,
                        ..PoolConfig::default()
                    },
                    1,
                )
                .unwrap(),
            ));
            let mut tasks = VecDeque::new();
            {
                let mut guard = pool.lock().unwrap();
                let mut turn = guard.enter(1).0;
                let Acquire::Connect(dial) = turn
                    .acquire_with(now, &mut Vec::new(), || panic!())
                    .unwrap()
                else {
                    panic!()
                };
                for _ in 0..3 {
                    let (tx, rx) = oneshot::channel();
                    let Acquire::Wait(ticket) =
                        turn.acquire_with(now, &mut Vec::new(), || tx).unwrap()
                    else {
                        panic!()
                    };
                    let pending = guarded(pool.clone(), rx, ticket, move || end);
                    tasks.push_back(pending.receive());
                }
                if candidate {
                    let (slot, item) = turn
                        .connect_succeeded(dial, entry(42, now))
                        .ok()
                        .flatten()
                        .unwrap();
                    turn.release(slot, Return::Idle(item, false), now, &mut Vec::new())
                        .unwrap();
                } else {
                    assert!(turn.relay_unclaimed(Grant::Connect(dial), now).is_empty());
                }
            }
            let wake = pool.lock().unwrap().enter(1).0.pop_wakeup().unwrap();
            assert!(wake.waiter.send(wake.grant).is_ok());
            for index in 0..3 {
                let stats = pool.lock().unwrap().stats();
                assert_eq!((stats.total, stats.waiting), (1, 2 - index));
                assert_eq!(stats.in_use, usize::from(candidate));
                assert_eq!(stats.connecting, usize::from(!candidate));
                if close && index == 2 {
                    assert!(pool.lock().unwrap().enter(1).0.close().is_empty());
                }
                let task = runtime.spawn(tasks.pop_front().unwrap());
                task.abort();
                assert!(runtime.block_on(task).err().unwrap().is_cancelled());
            }
            let mut guard = pool.lock().unwrap();
            let stats = guard.stats();
            assert_eq!(
                (stats.waits, stats.wait_seconds, stats.cancellations),
                (3, 0.75, 3)
            );
            assert_eq!(
                (stats.timeouts, stats.connect_errors, stats.discards),
                (0, 0, u64::from(close && candidate))
            );
            let idle = guard.enter(1).0.close();
            assert_eq!(idle.len(), usize::from(candidate && !close));
            if let Some(item) = idle.front() {
                assert_eq!(item.value, 42);
                assert_eq!(item.timing.last_used, now);
            }
            assert_eq!(guard.stats().total, 0);
        }
    }
}

#[test]
fn sent_before_epoch_change_cannot_reclaim_child_capacity() {
    let now = Instant::now();
    for candidate in [false, true] {
        let mut pool = Pool::new(
            PoolConfig {
                max_size: 1,
                ..PoolConfig::default()
            },
            1,
        )
        .unwrap();
        let (slot, item) = checkout(&mut pool, now, 7);
        let Acquire::Wait(ticket) = acquire(&mut pool, now) else {
            panic!()
        };
        let mut turn = pool.enter(1).0;
        let outcome = if candidate {
            Return::Idle(item, false)
        } else {
            Return::Discard
        };
        turn.release(slot, outcome, now, &mut Vec::new()).unwrap();
        let (tx, rx) = oneshot::channel();
        assert!(tx.send(turn.pop_wakeup().unwrap().grant).is_ok());
        let mut child = pool.enter(2).0;
        let Acquire::Connect(dial) = child.acquire(now, &mut Vec::new()).unwrap() else {
            panic!()
        };
        let before = child.snapshot().1;
        drop(PendingGrant::new(rx, ticket, |ticket, grant, reason| {
            assert!(matches!(reason, Exit::Cancelled));
            assert!(child.leave_queue(ticket, now, Exit::Cancelled).is_none());
            assert!(child.relay_unclaimed(grant.unwrap(), now).revoked.is_some());
        }));
        assert_eq!(child.snapshot().1, before);
        assert!(child.relay_unclaimed(Grant::Connect(dial), now).is_empty());
        assert_eq!(child.snapshot().1.total, 0);
    }
}

#[test]
fn close_before_claim_revokes_both_resources_and_open_followers() {
    let now = Instant::now();
    for candidate in [false, true] {
        let mut pool = Pool::new(
            PoolConfig {
                max_size: 1,
                ..PoolConfig::default()
            },
            1,
        )
        .unwrap();
        let mut turn = pool.enter(1).0;
        let Open::Start(owner) = turn.begin_open(now, || ()).unwrap() else {
            panic!()
        };
        let Open::Pending(follower) = turn.begin_open(now, || ()).unwrap() else {
            panic!()
        };
        let Acquire::Wait(ticket) = turn.acquire(now, &mut Vec::new()).unwrap() else {
            panic!()
        };
        let dial = turn.warm(&owner).unwrap();
        let mut item = entry(7, now);
        if !candidate {
            item.timing.expires_at = Some(now);
        }
        assert!(turn.connect_succeeded(dial, item).is_ok());
        assert_eq!(
            turn.finish_open(&owner, now).unwrap().len(),
            usize::from(!candidate)
        );
        let opened = turn.pop_wakeup().unwrap().grant;
        let grant = turn.pop_wakeup().unwrap().grant;
        assert!(matches!(opened, Grant::Opened));
        assert_eq!(matches!(grant, Grant::Candidate(..)), candidate);
        assert!(turn.close().is_empty());
        assert!(matches!(
            turn.claim(follower, opened, now).grant,
            Grant::Closed
        ));
        let claimed = turn.claim(ticket, grant, now + IDLE_PING_THRESHOLD);
        assert!(matches!(claimed.grant, Grant::Closed));
        assert_eq!(claimed.retired.revoked.is_some(), candidate);
        let stats = turn.snapshot().1;
        assert_eq!(
            (stats.total, stats.connect_errors, stats.discards),
            (0, 0, u64::from(candidate))
        );
        assert_eq!((stats.waits, stats.wait_seconds), (1, 0.5));
    }
}

#[test]
fn delayed_claim_rechecks_probe_lifetime_and_idle_floor() {
    let now = Instant::now();
    for (ms, lifetime, min_size, expires) in [
        (499, false, 0, false),
        (500, false, 0, false),
        (1000, false, 0, true),
        (1000, false, 1, false),
        (1000, true, 1, true),
    ] {
        let mut pool = Pool::new(
            PoolConfig {
                min_size,
                max_size: 1,
                max_idle_time: Some(Duration::from_secs(1)),
                ..PoolConfig::default()
            },
            1,
        )
        .unwrap();
        let (slot, mut item) = checkout(&mut pool, now, 9);
        let Acquire::Wait(ticket) = acquire(&mut pool, now) else {
            panic!()
        };
        let end = now + Duration::from_millis(ms);
        if lifetime {
            item.timing.expires_at = Some(end);
        }
        let mut turn = pool.enter(1).0;
        turn.release(slot, Return::Idle(item, false), now, &mut Vec::new())
            .unwrap();
        let grant = turn.pop_wakeup().unwrap().grant;
        assert!(matches!(grant, Grant::Candidate(_, _, false)));
        let claimed = turn.claim(ticket, grant, end);
        assert_eq!(claimed.retired.revoked.is_some(), expires);
        match claimed.grant {
            Grant::Connect(dial) if expires => {
                assert!(turn.relay_unclaimed(Grant::Connect(dial), end).is_empty());
            }
            Grant::Candidate(slot, item, ping) if !expires => {
                assert_eq!((item.value, ping), (9, ms >= 500));
                turn.release(slot, Return::Idle(item, false), end, &mut Vec::new())
                    .unwrap();
                assert_eq!(turn.close().len(), 1);
            }
            _ => panic!(),
        }
        let stats = turn.snapshot().1;
        assert_eq!(
            (stats.total, stats.expirations, stats.connect_errors),
            (0, u64::from(expires), 0)
        );
        assert_eq!(
            (stats.waits, stats.wait_seconds),
            (1, (end - now).as_secs_f64())
        );
    }
}

#[test]
fn delayed_relay_sweeps_in_return_order_and_claim_prefers_hot_replacement() {
    let now = Instant::now();
    let later = now + Duration::from_millis(800);
    let end = now + Duration::from_millis(1100);
    for (limit, min_size, claim) in [
        (false, 0, false),
        (true, 0, false),
        (true, 2, false),
        (true, 0, true),
    ] {
        let mut pool = Pool::new(
            PoolConfig {
                min_size,
                max_size: 2,
                max_idle_time: limit.then_some(Duration::from_secs(1)),
                ..PoolConfig::default()
            },
            1,
        )
        .unwrap();
        let (x, first) = checkout(&mut pool, now, 1);
        let (y, second) = checkout(&mut pool, now, 2);
        let Acquire::Wait(ticket) = acquire(&mut pool, now) else {
            panic!()
        };
        let mut turn = pool.enter(1).0;
        turn.release(x, Return::Idle(first, false), now, &mut Vec::new())
            .unwrap();
        let grant = turn.pop_wakeup().unwrap().grant;
        turn.release(y, Return::Idle(second, false), later, &mut Vec::new())
            .unwrap();
        let expires = limit && min_size == 0;
        let (slot, item) = if claim {
            let claimed = turn.claim(ticket, grant, end);
            let Grant::Candidate(slot, item, false) = claimed.grant else {
                panic!()
            };
            (slot, item)
        } else {
            assert!(turn.leave_queue(ticket, end, Exit::Timeout).is_none());
            let retired = turn.relay_unclaimed(grant, end);
            assert_eq!(retired.expired.len(), usize::from(expires));
            let Acquire::Candidate(slot, item, false) = turn.acquire(end, &mut Vec::new()).unwrap()
            else {
                panic!()
            };
            (slot, item)
        };
        assert_eq!(item.value, 2);
        turn.release(slot, Return::Idle(item, false), end, &mut Vec::new())
            .unwrap();
        let idle = turn.close();
        assert_eq!(idle.len(), if expires { 1 } else { 2 });
        if !expires {
            assert_eq!((idle[0].value, idle[0].timing.last_used), (1, now));
        }
        let stats = turn.snapshot().1;
        assert_eq!(
            (stats.total, stats.expirations, stats.connect_errors),
            (0, u64::from(expires), 0)
        );
        assert_eq!(
            (stats.waits, stats.wait_seconds, stats.timeouts),
            (1, 1.1, u64::from(!claim))
        );
    }
}

#[test]
fn failed_warmup_and_unlinked_sender_survive_unlock() {
    let now = Instant::now();
    let pool = Mutex::new(
        Pool::new(
            PoolConfig {
                min_size: 2,
                ..PoolConfig::default()
            },
            1,
        )
        .unwrap(),
    );
    let partial = {
        let mut guard = pool.lock().unwrap();
        let mut turn = guard.enter(1).0;
        let Open::Start(owner) = turn.begin_open(now, || ()).unwrap() else {
            panic!()
        };
        let first = turn.warm(&owner).unwrap();
        assert!(turn.connected(first, Some(entry(12, now))).is_ok());
        let second = turn.warm(&owner).unwrap();
        let Err(DialCleanup::Partial(items)) = turn.connected(second, None) else {
            panic!()
        };
        items
    };
    assert_eq!(pool.lock().unwrap().stats().total, 0);
    assert_eq!(partial[0].value, 12);
    let (tx, mut rx) = oneshot::channel::<()>();
    let queue = Mutex::new(Pool::<u8, _>::new(PoolConfig::default(), 1).unwrap());
    let removed = {
        let mut guard = queue.lock().unwrap();
        let mut turn = guard.enter(1).0;
        let Open::Start(owner) = turn.begin_open(now, || panic!()).unwrap() else {
            panic!()
        };
        let Open::Pending(ticket) = turn.begin_open(now, || tx).unwrap() else {
            panic!()
        };
        let removed = turn.leave_queue(ticket, now, Exit::Cancelled);
        assert!(turn.cancel_open(owner).is_empty());
        removed
    };
    assert_eq!(rx.try_recv(), Err(oneshot::error::TryRecvError::Empty));
    drop(removed);
    assert_eq!(rx.try_recv(), Err(oneshot::error::TryRecvError::Closed));
}

fn start_opening(
    turn: &mut Turn<'_, u8>,
    now: Instant,
) -> Result<Opening, Box<dyn std::error::Error>> {
    let Open::Start(owner) = turn.begin_open(now, || ())? else {
        return Err("expected warmup owner".into());
    };
    Ok(owner)
}

#[test]
fn cancel_open_counts_only_unsettled_owners_across_close() -> Result<(), Box<dyn std::error::Error>>
{
    let now = Instant::now();
    for (close, partial) in [(false, false), (true, false), (true, true)] {
        let mut pool = Pool::new(
            PoolConfig {
                min_size: 2,
                ..PoolConfig::default()
            },
            1,
        )?;
        let mut turn = pool.enter(1).0;
        let owner = start_opening(&mut turn, now)?;
        if partial {
            let dial = turn.warm(&owner).ok_or("missing warmup dial")?;
            assert!(matches!(
                turn.connect_succeeded(dial, entry(1, now)),
                Ok(None)
            ));
        }
        if close {
            let detached = turn.close();
            assert_eq!(detached.len(), usize::from(partial));
            if partial {
                assert_eq!(detached[0].value, 1);
            }
        }
        assert!(turn.cancel_open(owner).is_empty());
        let (state, stats) = turn.snapshot();
        assert_eq!(state, if close { State::Closed } else { State::Created });
        assert_eq!(
            stats,
            PoolStats {
                cancellations: 1,
                connects: u64::from(partial),
                ..PoolStats::default()
            }
        );
    }
    Ok(())
}

#[test]
fn cancel_open_rejects_aborted_published_and_inherited_owners()
-> Result<(), Box<dyn std::error::Error>> {
    let now = Instant::now();
    let mut pool = Pool::new(PoolConfig::default(), 1)?;
    let mut turn = pool.enter(1).0;
    let owner = start_opening(&mut turn, now)?;
    let dial = turn.warm(&owner).ok_or("missing warmup dial")?;
    assert!(turn.connect_failed(dial, &Failure::Cancelled).is_empty());
    assert!(turn.close().is_empty());
    let before = turn.snapshot();
    assert_eq!(before.1.cancellations, 1);
    assert!(turn.cancel_open(owner).is_empty());
    assert_eq!(turn.snapshot(), before);

    for close in [false, true] {
        let mut pool = Pool::new(
            PoolConfig {
                min_size: 0,
                ..PoolConfig::default()
            },
            1,
        )?;
        let mut turn = pool.enter(1).0;
        let owner = start_opening(&mut turn, now)?;
        assert!(turn.finish_open(&owner, now).is_some());
        if close {
            assert!(turn.close().is_empty());
        }
        let before = turn.snapshot();
        assert!(turn.cancel_open(owner).is_empty());
        assert_eq!(turn.snapshot(), before);
        assert_eq!(before.1.cancellations, 0);
    }

    let mut pool = Pool::new(PoolConfig::default(), 1)?;
    let owner = start_opening(&mut pool.enter(1).0, now)?;
    let mut child = pool.enter(2).0;
    assert!(child.close().is_empty());
    assert!(child.cancel_open(owner).is_empty());
    assert_eq!(child.snapshot(), (State::Closed, PoolStats::default()));
    Ok(())
}

#[test]
fn delayed_claim_and_relay_count_only_live_idle_replacements()
-> Result<(), Box<dyn std::error::Error>> {
    let origin = Instant::now();
    let now = origin + Duration::from_secs(29);
    let later = now + Duration::from_millis(800);
    let end = now + Duration::from_millis(1100);
    let lifetime = Some(Duration::from_secs(30));
    for (min_size, born_a, born_b, relay, expected) in [
        (1, now, origin, false, Some((1, true))),
        (1, now, now, false, Some((2, false))),
        (1, origin, origin, false, None),
        (0, now, origin, false, None),
        (1, now, origin, true, Some((1, true))),
    ] {
        let mut pool = Pool::new(
            PoolConfig {
                min_size,
                max_size: 2,
                max_idle_time: Some(Duration::from_secs(1)),
                max_lifetime: lifetime,
                ..PoolConfig::default()
            },
            1,
        )?;
        let (b, mut second) = checkout(&mut pool, born_b, 2);
        let (a, mut first) = checkout(&mut pool, born_a, 1);
        first.timing = Timing::new(born_a, lifetime, 0);
        second.timing = Timing::new(born_b, lifetime, 0);
        let Acquire::Wait(ticket) = acquire(&mut pool, now) else {
            return Err("expected queued demand".into());
        };
        let mut turn = pool.enter(1).0;
        let mut expired = Vec::new();
        assert!(
            turn.release(a, Return::Idle(first, false), now, &mut expired)?
                .is_none()
        );
        let grant = turn.pop_wakeup().ok_or("missing handoff")?.grant;
        assert!(matches!(&grant, Grant::Candidate(_, item, false) if item.value == 1));
        assert!(
            turn.release(b, Return::Idle(second, false), later, &mut expired)?
                .is_none()
        );
        assert!(expired.is_empty());
        let retired = if relay {
            assert!(turn.leave_queue(ticket, end, Exit::Timeout).is_none());
            let retired = turn.relay_unclaimed(grant, end);
            assert_eq!(turn.snapshot().1.idle, 1);
            assert!(
                matches!(turn.acquire(end, &mut expired)?, Acquire::Candidate(_, item, true) if item.value == 1)
            );
            assert!(expired.is_empty());
            retired
        } else {
            let claimed = turn.claim(ticket, grant, end);
            match (claimed.grant, expected) {
                (Grant::Candidate(_, item, ping), Some(pair)) => {
                    assert_eq!((item.value, ping), pair)
                }
                (Grant::Connect(_), None) => {}
                _ => return Err("unexpected delayed grant".into()),
            }
            claimed.retired
        };
        assert_eq!(retired.expired.len(), usize::from(born_b == origin));
        if born_b == origin {
            assert_eq!(retired.expired[0].value, 2);
        }
        if expected == Some((1, true)) {
            assert!(retired.revoked.is_none());
        } else {
            assert!(
                matches!(retired.revoked, Some(Grant::Candidate(_, item, _)) if item.value == 1)
            );
        }
        let stats = turn.snapshot().1;
        assert_eq!(
            (
                stats.expirations,
                stats.in_use,
                stats.idle,
                stats.connecting
            ),
            if expected.is_some() {
                (1, 1, 0, 0)
            } else {
                (2, 0, 0, 1)
            }
        );
        assert_eq!(
            (stats.waits, stats.wait_seconds, stats.waiting),
            (1, 1.1, 0)
        );
    }
    Ok(())
}

#[test]
fn parallel_cancel_counts_only_destroyed_sockets() -> Result<(), Box<dyn std::error::Error>> {
    let now = Instant::now();
    for close_first in [false, true] {
        for partial in [false, true] {
            for destroyed in [0, 2, 3] {
                let mut pool = Pool::new(
                    PoolConfig {
                        min_size: 3 + usize::from(partial),
                        ..PoolConfig::default()
                    },
                    1,
                )?;
                let mut turn = pool.enter(1).0;
                let owner = start_opening(&mut turn, now)?;
                if partial {
                    let first = turn.warm_parallel(&owner).ok_or("missing partial dial")?;
                    assert!(turn.connect_succeeded(first, entry(1, now)).is_ok());
                }
                let success = turn.warm_parallel(&owner).ok_or("missing success ticket")?;
                let failure = turn.warm_parallel(&owner).ok_or("missing failure ticket")?;
                let unused = turn.warm_parallel(&owner).ok_or("missing reservation")?;
                if close_first {
                    assert_eq!(turn.close().len(), usize::from(partial));
                }
                let aborted = turn.cancel_parallel_open(owner, destroyed);
                assert_eq!(aborted.len(), usize::from(partial && !close_first));
                assert!(turn.close().is_empty());
                let expected = PoolStats {
                    cancellations: 1,
                    connects: u64::from(partial),
                    discards: (destroyed + aborted.len()) as u64,
                    ..PoolStats::default()
                };
                assert_eq!(turn.snapshot(), (State::Closed, expected));
                assert!(turn.connect_succeeded(success, entry(2, now)).is_err());
                assert!(turn.connect_failed(failure, &Failure::Cancelled).is_empty());
                assert!(
                    turn.relay_unclaimed(Grant::Connect(unused), now)
                        .revoked
                        .is_some()
                );
                assert!(matches!(turn.begin_open(now, || ())?, Open::Closed));
                assert_eq!(turn.snapshot(), (State::Closed, expected));
            }
        }
    }
    Ok(())
}

#[test]
fn pending_timeout_relays_already_sent_grant() -> Result<(), Box<dyn std::error::Error>> {
    let now = Instant::now();
    let mut pool = Pool::<u8, _>::new(PoolConfig::default(), 1)?;
    let mut turn = pool.enter(1).0;
    let owner = start_opening(&mut turn, now)?;
    let Open::Pending(ticket) = turn.begin_open(now, || ())? else {
        return Err("missing follower".into());
    };
    let (tx, rx) = oneshot::channel();
    assert!(turn.cancel_open(owner).is_empty());
    let wake = turn.pop_wakeup().ok_or("missing wakeup")?;
    assert!(tx.send(wake.grant).is_ok());
    PendingGrant::new(rx, ticket, |ticket, grant, reason| {
        assert!(matches!(reason, Exit::Timeout));
        assert!(matches!(grant, Some(Grant::Retry)));
        assert!(turn.leave_queue(ticket, now, reason).is_none());
    })
    .timeout();
    assert_eq!(turn.snapshot().1.timeouts, 1);
    assert_eq!(turn.snapshot().1.cancellations, 1); // Only the opening owner.
    Ok(())
}

#[test]
fn closed_warmup_distinguishes_internal_cleanup_from_owner_cancel()
-> Result<(), Box<dyn std::error::Error>> {
    let now = Instant::now();
    for cancelled in [false, true] {
        let mut pool = Pool::<u8>::new(
            PoolConfig {
                min_size: 2,
                ..PoolConfig::default()
            },
            1,
        )?;
        let mut turn = pool.enter(1).0;
        let owner = start_opening(&mut turn, now)?;
        let first = turn.warm_parallel(&owner).ok_or("first reservation")?;
        let sibling = turn.warm_parallel(&owner).ok_or("sibling reservation")?;
        assert!(turn.close().is_empty());
        assert!(turn.connect_failed(first, &Failure::Error(())).is_empty());
        let detached = if cancelled {
            turn.cancel_parallel_open(owner, 1)
        } else {
            turn.fail_parallel_open(owner, 1)
        };
        assert!(detached.is_empty());
        assert!(turn.connect_failed(sibling, &Failure::Cancelled).is_empty());
        assert_eq!(
            turn.snapshot(),
            (
                State::Closed,
                PoolStats {
                    connect_errors: 1,
                    discards: 1,
                    cancellations: u64::from(cancelled),
                    ..PoolStats::default()
                }
            )
        );
    }
    Ok(())
}

#[test]
fn withdrawn_reservations_preserve_physical_clocks_and_queue_priority()
-> Result<(), Box<dyn std::error::Error>> {
    let now = Instant::now();
    let mut pool = Pool::<u8>::new(
        PoolConfig {
            max_size: 1,
            ..PoolConfig::default()
        },
        1,
    )?;
    let mut turn = pool.enter(1).0;
    let Acquire::Connect(dial) = turn.acquire(now, &mut Vec::new())? else {
        return Err("expected reservation".into());
    };
    assert!(turn.cancel_unclaimed(Grant::Connect(dial), now).is_empty());
    assert_eq!(
        turn.snapshot().1,
        PoolStats {
            cancellations: 1,
            ..PoolStats::default()
        }
    );
    let Acquire::Connect(dial) = turn.acquire(now, &mut Vec::new())? else {
        return Err("expected second reservation".into());
    };
    let mut session = entry(1, now);
    session.timing = Timing::new(now, Some(Duration::from_secs(1)), 0);
    let Ok(Some((slot, item))) = turn.connect_succeeded(dial, session) else {
        return Err("expected session".into());
    };
    let later = now + Duration::from_millis(600);
    assert!(
        turn.cancel_unclaimed(Grant::Candidate(slot, item, true), later)
            .is_empty()
    );
    let Acquire::Candidate(slot, item, true) = turn.acquire(later, &mut Vec::new())? else {
        return Err("probe age was lost".into());
    };
    assert_eq!(item.timing.last_used, now);
    let Acquire::Wait(ticket) = turn.acquire(later, &mut Vec::new())? else {
        return Err("expected waiter".into());
    };
    let expiry = now + Duration::from_secs(1);
    let Publication::Replace(replacement) = turn.publish(slot, item.timing, expiry) else {
        return Err("expired checkout published".into());
    };
    assert!(!turn.has_wakeups());
    let stats = turn.snapshot().1;
    assert_eq!(
        (
            stats.cancellations,
            stats.discards,
            stats.expirations,
            stats.acquires
        ),
        (2, 0, 1, 0)
    );
    assert_eq!((stats.connecting, stats.waiting), (1, 1));
    assert!(
        turn.cancel_unclaimed(Grant::Connect(replacement), expiry)
            .is_empty()
    );
    let wake = turn.pop_wakeup().ok_or("lost grant")?;
    let claimed = turn.claim(ticket, wake.grant, expiry);
    assert!(matches!(claimed.grant, Grant::Connect(_)));
    assert!(turn.relay_unclaimed(claimed.grant, expiry).is_empty());
    assert_eq!(turn.snapshot().1.total, 0);
    Ok(())
}

#[test]
fn failed_warmup_counts_partial_and_late_siblings() -> Result<(), Box<dyn std::error::Error>> {
    let now = Instant::now();
    for close_first in [false, true] {
        let mut pool = Pool::new(
            PoolConfig {
                min_size: 6,
                ..PoolConfig::default()
            },
            1,
        )?;
        let mut turn = pool.enter(1).0;
        let owner = start_opening(&mut turn, now)?;
        for value in 1..=2 {
            let dial = turn.warm_parallel(&owner).ok_or("missing early dial")?;
            assert!(turn.connect_succeeded(dial, entry(value, now)).is_ok());
        }
        let failed = turn.warm_parallel(&owner).ok_or("missing failed dial")?;
        let late = turn.warm_parallel(&owner).ok_or("missing late dial")?;
        let later = turn.warm_parallel(&owner).ok_or("missing later dial")?;
        let _unfinished = turn.warm_parallel(&owner).ok_or("missing sibling")?;
        if close_first {
            assert_eq!(turn.close().len(), 2);
        }
        let partial = turn.connect_failed(failed, &Failure::Error(()));
        assert_eq!(partial.len(), if close_first { 0 } else { 2 });
        assert!(turn.connect_succeeded(late, entry(3, now)).is_err());
        assert!(turn.connect_succeeded(later, entry(4, now)).is_err());
        assert!(turn.fail_parallel_open(owner, 1).is_empty());
        let expected = PoolStats {
            connects: 4,
            connect_errors: 1,
            discards: if close_first { 3 } else { 5 },
            ..PoolStats::default()
        };
        assert_eq!(turn.snapshot().1, expected);
    }
    Ok(())
}

#[test]
fn every_reported_warmup_error_counts_but_only_the_first_wakes_followers()
-> Result<(), Box<dyn std::error::Error>> {
    let now = Instant::now();
    for close_first in [false, true] {
        let mut pool = Pool::<u8, (), &str>::new(
            PoolConfig {
                min_size: 4,
                max_size: 4,
                ..PoolConfig::default()
            },
            1,
        )?;
        let mut turn = pool.enter(1).0;
        let Open::Start(owner) = turn.begin_open(now, || ())? else {
            return Err("missing owner".into());
        };
        let Open::Pending(follower) = turn.begin_open(now, || ())? else {
            return Err("missing follower".into());
        };
        let good = turn.warm_parallel(&owner).ok_or("missing success")?;
        let first = turn.warm_parallel(&owner).ok_or("missing first error")?;
        let second = turn.warm_parallel(&owner).ok_or("missing second error")?;
        let third = turn.warm_parallel(&owner).ok_or("missing third error")?;
        assert!(turn.connect_succeeded(good, entry(1, now)).is_ok());
        if close_first {
            assert_eq!(turn.close().len(), 1);
        }
        for (dial, error) in [(first, "first"), (second, "second"), (third, "third")] {
            drop(turn.connect_failed(dial, &Failure::Error(error)));
        }
        assert!(turn.fail_parallel_open(owner, 0).is_empty());
        let wake = turn.pop_wakeup().ok_or("missing notification")?;
        assert!(matches!(
            (close_first, wake.grant),
            (true, Grant::Closed) | (false, Grant::Failed("first"))
        ));
        assert!(!turn.has_wakeups());
        assert!(turn.leave_queue(follower, now, Exit::Received).is_none());
        assert_eq!(
            turn.snapshot().1,
            PoolStats {
                connects: 1,
                connect_errors: 3,
                discards: u64::from(!close_first),
                ..PoolStats::default()
            }
        );
    }
    Ok(())
}

#[test]
fn revoked_warmups_settle_only_their_own_outstanding_dials()
-> Result<(), Box<dyn std::error::Error>> {
    let now = Instant::now();
    let mut pool = Pool::new(
        PoolConfig {
            min_size: 5,
            max_size: 5,
            ..PoolConfig::default()
        },
        1,
    )?;
    let mut turn = pool.enter(1).0;
    let failed = start_opening(&mut turn, now)?;
    let first = turn.warm_parallel(&failed).ok_or("missing first")?;
    let success = turn.warm_parallel(&failed).ok_or("missing success")?;
    let error = turn.warm_parallel(&failed).ok_or("missing error")?;
    let internal = turn.warm_parallel(&failed).ok_or("missing cancellation")?;
    let destroyed = turn
        .warm_parallel(&failed)
        .ok_or("missing destroyed dial")?;
    assert!(turn.connect_failed(first, &Failure::Error(())).is_empty());

    let cancelled = start_opening(&mut turn, now)?;
    let stale = turn
        .warm_parallel(&cancelled)
        .ok_or("missing cancelled dial")?;
    assert!(turn.cancel_parallel_open(cancelled, 0).is_empty());

    let current = start_opening(&mut turn, now)?;
    let live = turn.warm_parallel(&current).ok_or("missing live dial")?;
    assert!(turn.connect_failed(stale, &Failure::Error(())).is_empty());
    assert!(turn.connect_succeeded(success, entry(1, now)).is_err());
    assert!(turn.connect_failed(error, &Failure::Error(())).is_empty());
    assert!(
        turn.connect_failed(internal, &Failure::Cancelled)
            .is_empty()
    );
    // Only one ticket is left, even if the host overestimates destroyed sockets.
    assert!(turn.fail_parallel_open(failed, 4).is_empty());
    assert!(
        turn.connect_failed(destroyed, &Failure::Error(()))
            .is_empty()
    );
    let expected = PoolStats {
        connects: 1,
        connect_errors: 2,
        discards: 2,
        cancellations: 1,
        ..PoolStats::default()
    };
    assert_eq!(
        turn.snapshot(),
        (
            State::Opening,
            PoolStats {
                connecting: 1,
                total: 1,
                ..expected
            }
        )
    );
    assert!(turn.connect_succeeded(live, entry(2, now)).is_ok());
    for value in 3..=6 {
        let dial = turn.warm_parallel(&current).ok_or("lost new capacity")?;
        assert!(turn.connect_succeeded(dial, entry(value, now)).is_ok());
    }
    assert!(turn.finish_open(&current, now).is_some());
    assert_eq!(
        turn.snapshot(),
        (
            State::Open,
            PoolStats {
                connects: 6,
                idle: 5,
                total: 5,
                ..expected
            }
        )
    );
    Ok(())
}

#[test]
fn failed_sibling_tickets_cannot_cross_process_epochs() -> Result<(), Box<dyn std::error::Error>> {
    let now = Instant::now();
    let mut pool = Pool::new(
        PoolConfig {
            min_size: 4,
            ..PoolConfig::default()
        },
        1,
    )?;
    let mut turn = pool.enter(1).0;
    let owner = start_opening(&mut turn, now)?;
    let first = turn.warm_parallel(&owner).ok_or("missing first")?;
    let error = turn.warm_parallel(&owner).ok_or("missing error")?;
    let success = turn.warm_parallel(&owner).ok_or("missing success")?;
    let _remaining = turn.warm_parallel(&owner).ok_or("missing remaining")?;
    assert!(turn.connect_failed(first, &Failure::Error(())).is_empty());
    let mut child = pool.enter(2).0;
    let before = child.snapshot();
    assert!(child.connect_failed(error, &Failure::Error(())).is_empty());
    assert!(child.connect_succeeded(success, entry(1, now)).is_err());
    assert!(child.cancel_parallel_open(owner, 1).is_empty());
    assert_eq!(child.snapshot(), before);
    Ok(())
}

#[test]
fn opening_and_acquisition_share_admission_without_sharing_wait_stats() {
    let now = Instant::now();
    let mut pool = Pool::<u8, u8>::new(
        PoolConfig {
            max_waiting: Some(2),
            ..PoolConfig::default()
        },
        1,
    )
    .unwrap();
    let mut turn = pool.enter(1).0;
    let Some(Open::Start(owner)) = turn.try_open().unwrap() else {
        panic!()
    };
    assert!(turn.try_open().unwrap().is_none());
    let Open::Pending(follower) = turn.begin_open(now, || 1).unwrap() else {
        panic!()
    };
    assert!(turn.try_acquire(now, &mut Vec::new()).unwrap().is_none());
    let Acquire::Wait(waiter) = turn.acquire_with(now, &mut Vec::new(), || 2).unwrap() else {
        panic!()
    };
    assert!(matches!(
        turn.begin_open(now, || panic!()),
        Ok(Open::RejectWaitLimit)
    ));
    assert!(matches!(
        turn.acquire_with(now, &mut Vec::new(), || panic!()),
        Ok(Acquire::RejectWaitLimit)
    ));
    let stats = turn.snapshot().1;
    assert_eq!((stats.waiting, stats.waits, stats.rejections), (1, 1, 2));
    assert_eq!(turn.leave_queue(follower, now, Exit::Cancelled), Some(1));
    assert_eq!(turn.leave_queue(waiter, now, Exit::Cancelled), Some(2));
    assert!(turn.cancel_open(owner).is_empty());
}
