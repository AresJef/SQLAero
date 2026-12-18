//! Pool transitions driven by an injected monotonic clock.
use sqlaero_core::pool::*;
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
        let Open::Start(owner) = turn.begin_open().unwrap() else {
            panic!()
        };
        assert!(matches!(turn.begin_open(), Ok(Open::Pending)));
        let first = turn.warm(&owner).unwrap();
        assert!(turn.warm(&owner).is_none());
        assert!(turn.connected(first, Some(entry(1, now))).is_ok());
        assert!(!turn.finish_open(&owner));
        let second = turn.warm(&owner).unwrap();
        assert!(
            turn.connected(second, success.then(|| entry(2, now)))
                .is_ok()
        );
        if success {
            assert!(turn.finish_open(&owner));
            assert!(matches!(turn.begin_open(), Ok(Open::Ready)));
            assert!(pool.warn_on_drop());
        } else {
            assert_eq!(turn.abort_open(owner).len(), 1);
            assert_eq!(pool.state(), State::Created);
            assert!(!pool.warn_on_drop());
        }
    }
    assert_eq!(pool.stats().connect_errors, 1);
    assert_eq!(pool.stats().connects, 3);
    assert_eq!(pool.enter(1).0.close().len(), 2);
    assert!(pool.enter(1).0.close().is_empty());
    assert!(matches!(pool.enter(1).0.begin_open(), Ok(Open::Closed)));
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
            pool.enter(1)
                .0
                .leave_queue(ticket, now + Duration::from_millis(250), index == 0);
        }
        assert!(pool.enter(1).0.connected(dial, None).is_ok());
        assert_eq!(
            pool.stats(),
            PoolStats {
                waits: n as u64,
                wait_seconds: n as f64 * 0.25,
                timeouts: u64::from(n > 0),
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
    let (mut child, inherited) = pool.enter(2);
    assert_eq!(inherited.len(), 1);
    assert_eq!(child.epoch(), 1);
    assert!(matches!(
        child.acquire_queued(now, &mut Vec::new(), &mut Some(waiter)),
        Ok(Acquire::Closed)
    ));
    assert!(child.connected(dial, Some(entry(3, now))).is_err());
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
    let Open::Start(owner) = turn.begin_open().unwrap() else {
        panic!()
    };
    assert!(turn.warm(&owner).is_none());
    assert!(turn.finish_open(&owner));
    assert!(turn.take_notify_all());
    assert!(!turn.take_notify_all());
    let (slot, item) = checkout(&mut pool, now, 1);
    let Acquire::Connect(dial) = acquire(&mut pool, now) else {
        panic!()
    };
    let Acquire::Wait(waiter) = acquire(&mut pool, now) else {
        panic!()
    };
    let (mut turn, _) = pool.enter(1);
    assert!(turn.close().is_empty());
    assert!(turn.take_notify_all());
    assert!(matches!(
        turn.acquire_queued(now, &mut Vec::new(), &mut Some(waiter)),
        Ok(Acquire::Closed)
    ));
    assert!(turn.connected(dial, Some(entry(2, now))).is_err());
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
    assert!(pool.enter(1).0.connected(dial, None).is_ok());
    assert_eq!(pool.stats().total, 1);
    assert_eq!(pool.stats().expirations, 0);
}

#[test]
fn broadcasts_preserve_queue_admission_and_elapsed_time() {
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
    let Acquire::Wait(mut waiter) = acquire(&mut pool, now) else {
        panic!()
    };
    let mut expired = Vec::new();
    for tick in 1..5 {
        let retry = pool
            .enter(1)
            .0
            .acquire_queued(
                now + Duration::from_millis(tick),
                &mut expired,
                &mut Some(waiter),
            )
            .unwrap();
        let Acquire::Wait(original) = retry else {
            panic!()
        };
        waiter = original;
        assert_eq!(pool.stats().waiting, 1);
        assert_eq!(pool.stats().waits, 1);
        assert_eq!(pool.stats().rejections, 0);
    }
    pool.enter(1)
        .0
        .release(slot, Return::Idle(item, false), now, &mut expired)
        .unwrap();
    assert!(matches!(
        pool.enter(1).0.acquire_queued(
            now + Duration::from_millis(250),
            &mut expired,
            &mut Some(waiter)
        ),
        Ok(Acquire::Candidate(..))
    ));
    assert_eq!(pool.stats().waiting, 0);
    assert_eq!(pool.stats().wait_seconds, 0.25);
}
