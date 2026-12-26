//! Allocation-bound native result quotas, shared without locking the wire.

use std::collections::TryReserveError;
use std::mem::size_of;
use std::ops::Deref;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

/// A real allocation or configured capacity failure, never an RSS estimate.
#[derive(Debug, thiserror::Error)]
pub enum MemoryError {
    /// This result and its still-owned metadata exceeded their own limit.
    #[error("native result requires {required} bytes, exceeding its {limit}-byte memory limit")]
    Result {
        /// Simultaneously managed native capacity required by this operation.
        required: usize,
        /// Configured per-result limit.
        limit: usize,
    },
    /// Other live results still own part of the connection's capacity.
    #[error(
        "connection native results require {required} bytes, exceeding the {limit}-byte total result memory limit"
    )]
    Total {
        /// Total simultaneous native capacity requested.
        required: usize,
        /// Configured per-connection limit.
        limit: usize,
    },
    /// The native allocator rejected the checked reservation.
    #[error("cannot allocate native result storage: {0}")]
    Allocation(#[from] TryReserveError),
}

/// One connection's aggregate native ownership. No result registry, background
/// worker or connection-command mutex is involved in local allocation/release.
pub struct Pool {
    limit: usize,
    used: AtomicUsize,
}
impl Pool {
    /// Create the connection's fixed aggregate bound.
    #[must_use]
    pub fn new(limit: usize) -> Arc<Self> {
        Arc::new(Self {
            limit,
            used: AtomicUsize::new(0),
        })
    }
    /// Read actual currently charged capacity, including live growth buffers.
    #[must_use]
    pub fn used(&self) -> usize {
        self.used.load(Ordering::Relaxed)
    }
    fn acquire(&self, bytes: usize) -> Result<(), MemoryError> {
        acquire(&self.used, bytes, self.limit).map_err(|required| MemoryError::Total {
            required,
            limit: self.limit,
        })
    }
    fn release(&self, bytes: usize) {
        self.used.fetch_sub(bytes, Ordering::Relaxed);
    }
}

const CONTROL_FRAME_LIMIT: usize = 4096;
#[cfg(test)]
thread_local! {
    pub(crate) static NEXT_CONTROL_FRAME_LIMIT: std::cell::Cell<Option<usize>> =
        const { std::cell::Cell::new(None) };
}

pub(crate) fn control_frame_buffer(length: usize) -> Result<Buffer<u8>, MemoryError> {
    #[cfg(not(test))]
    let limit = CONTROL_FRAME_LIMIT;
    #[cfg(test)]
    let limit = NEXT_CONTROL_FRAME_LIMIT
        .take()
        .unwrap_or(CONTROL_FRAME_LIMIT);
    let mut buffer = Buffer::new();
    if length > limit {
        return Err(MemoryError::Result {
            required: length,
            limit,
        });
    }
    buffer.values.try_reserve_exact(length)?;
    if buffer.capacity() > limit {
        return Err(MemoryError::Result {
            required: buffer.capacity(),
            limit,
        });
    }
    Ok(buffer)
}

/// A result's quota identity. Metadata and row storage share it, so exported
/// column snapshots keep only their own allocations alive after rows are gone.
pub struct Scope {
    pool: Arc<Pool>,
    limit: usize,
    used: AtomicUsize,
}
impl Scope {
    /// Reserve this scope's own native allocation before creating it.
    ///
    /// # Errors
    /// Returns the real per-result or connection bound that cannot be met.
    pub fn new(pool: Arc<Pool>, limit: usize) -> Result<Arc<Self>, MemoryError> {
        let own = size_of::<Self>() + 2 * size_of::<usize>();
        if own > limit {
            return Err(MemoryError::Result {
                required: own,
                limit,
            });
        }
        pool.acquire(own)?;
        Ok(Arc::new(Self {
            pool,
            limit,
            used: AtomicUsize::new(own),
        }))
    }
    /// Currently owned capacity for this result, not merely its payload length.
    #[must_use]
    pub fn used(&self) -> usize {
        self.used.load(Ordering::Relaxed)
    }
    /// Advisory snapshot for optional work. This reserves no capacity and
    /// cannot replace the quota checks on a subsequent real allocation.
    pub(crate) fn has_headroom(&self, bytes: usize) -> bool {
        self.headroom() >= bytes
    }

    fn headroom(&self) -> usize {
        self.limit
            .saturating_sub(self.used())
            .min(self.pool.limit.saturating_sub(self.pool.used()))
    }

    fn capacity_bytes<T>(&self, capacity: usize) -> Result<usize, MemoryError> {
        capacity
            .checked_mul(size_of::<T>())
            .ok_or(MemoryError::Result {
                required: usize::MAX,
                limit: self.limit,
            })
    }

    /// Charge a concrete allocation or fixed native owner.
    ///
    /// # Errors
    /// Returns a per-result/aggregate limit; a failed charge changes neither.
    pub fn charge(self: &Arc<Self>, bytes: usize) -> Result<Reservation, MemoryError> {
        self.acquire(bytes)?;
        Ok(Reservation {
            scope: Arc::clone(self),
            bytes,
        })
    }
    fn acquire(&self, bytes: usize) -> Result<(), MemoryError> {
        acquire(&self.used, bytes, self.limit).map_err(|required| MemoryError::Result {
            required,
            limit: self.limit,
        })?;
        if let Err(error) = self.pool.acquire(bytes) {
            self.used.fetch_sub(bytes, Ordering::Relaxed);
            return Err(error);
        }
        Ok(())
    }
    fn release(&self, bytes: usize) {
        self.used.fetch_sub(bytes, Ordering::Relaxed);
        self.pool.release(bytes);
    }
}
impl Drop for Scope {
    fn drop(&mut self) {
        self.pool
            .release(size_of::<Self>() + 2 * size_of::<usize>());
    }
}

fn acquire(counter: &AtomicUsize, bytes: usize, limit: usize) -> Result<(), usize> {
    counter
        .try_update(Ordering::Relaxed, Ordering::Relaxed, |old| {
            (bytes <= limit.saturating_sub(old)).then(|| old + bytes)
        })
        .map(|_| ())
        .map_err(|old| old.saturating_add(bytes))
}

/// Capacity credit owned for exactly as long as the corresponding allocation.
pub struct Reservation {
    scope: Arc<Scope>,
    bytes: usize,
}
impl Reservation {
    /// Borrow the same quota identity for a necessary dependent allocation.
    #[must_use]
    pub fn scope(&self) -> &Arc<Scope> {
        &self.scope
    }
    pub(crate) fn resize(&mut self, bytes: usize) -> Result<(), MemoryError> {
        if bytes > self.bytes {
            self.scope.acquire(bytes - self.bytes)?;
        } else if bytes < self.bytes {
            self.scope.release(self.bytes - bytes);
        }
        self.bytes = bytes;
        Ok(())
    }
}
impl Drop for Reservation {
    fn drop(&mut self) {
        if self.bytes != 0 {
            self.scope.release(self.bytes);
        }
    }
}

/// An owned Vec whose actual capacity is charged. Geometric growth uses one explicitly
/// allocated replacement, so old plus new capacities are both covered during
/// the real transient. The old allocation is freed before its credit returns.
pub struct Buffer<T> {
    // Drop order matters: release allocation before returning its quota.
    values: Vec<T>,
    charge: Option<Reservation>,
}
impl<T> Default for Buffer<T> {
    fn default() -> Self {
        Self {
            values: Vec::new(),
            charge: None,
        }
    }
}
impl<T> Buffer<T> {
    /// Untracked storage for protocol stages before result collection exists.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
    /// Empty result-owned storage; its first actual allocation is charged.
    #[must_use]
    pub fn tracked(scope: &Arc<Scope>) -> Self {
        Self {
            values: Vec::new(),
            charge: Some(Reservation {
                scope: Arc::clone(scope),
                bytes: 0,
            }),
        }
    }
    pub(crate) fn scope_ref(&self) -> Option<&Scope> {
        self.charge.as_ref().map(|charge| charge.scope.as_ref())
    }
    /// Actual owned capacity, including unused reserved slots.
    #[must_use]
    pub fn capacity(&self) -> usize {
        self.values.capacity()
    }
    /// Borrow the initialized values without exposing unchecked Vec mutation.
    #[must_use]
    pub fn as_slice(&self) -> &[T] {
        &self.values
    }
    /// Release initialized values while keeping the charged reusable capacity.
    pub fn clear(&mut self) {
        self.values.clear();
    }
    /// Shorten initialized data; this does not release allocated capacity.
    pub fn truncate(&mut self, length: usize) {
        self.values.truncate(length);
    }
    /// Borrow initialized data for bounded protocol reads.
    pub fn as_mut_slice(&mut self) -> &mut [T] {
        &mut self.values
    }

    /// Reserve exactly the missing slots, preferring an atomic replacement.
    ///
    /// # Errors
    /// Failures preserve initialized values. If tight quotas force in-place
    /// growth and excess capacity cannot be shed, the error leaves that real
    /// capacity fully charged until the allocation is released.
    pub fn reserve_exact(&mut self, additional: usize) -> Result<(), MemoryError> {
        if additional <= self.values.capacity() - self.values.len() {
            return Ok(());
        }
        let Some(charge) = &mut self.charge else {
            return Ok(self.values.try_reserve_exact(additional)?);
        };
        let required = self
            .values
            .len()
            .checked_add(additional)
            .ok_or(MemoryError::Result {
                required: usize::MAX,
                limit: charge.scope.limit,
            })?;
        let bytes = charge.scope.capacity_bytes::<T>(required)?;
        match charge.scope.charge(bytes) {
            Ok(pending) => return self.replace_capacity(required, pending),
            Err(error) if self.values.capacity() == 0 => return Err(error),
            Err(_) => (),
        }

        let previous = charge.bytes;
        charge.resize(bytes)?;
        if let Err(error) = self.values.try_reserve_exact(additional) {
            charge.resize(previous)?;
            return Err(error.into());
        }
        #[cfg(test)]
        tests::overallocate(&mut self.values);
        // Vec capacities for non-zero-sized elements fit in isize::MAX bytes.
        let actual = charge.scope.capacity_bytes::<T>(self.values.capacity())?;
        if actual == bytes || charge.resize(actual).is_ok() {
            return Ok(());
        }
        #[cfg(test)]
        let shrink = !tests::REFUSE_SHRINK.take();
        #[cfg(not(test))]
        let shrink = true;
        if shrink {
            self.values.shrink_to(required);
        }
        let actual = charge.scope.capacity_bytes::<T>(self.values.capacity())?;
        if let Err(error) = charge.resize(actual) {
            // In-place growth already consumed the old allocation. Record the
            // unavoidable excess on both ledgers so it blocks further growth.
            let excess = actual - charge.bytes;
            charge.scope.used.fetch_add(excess, Ordering::Relaxed);
            charge.scope.pool.used.fetch_add(excess, Ordering::Relaxed);
            charge.bytes = actual;
            return Err(error);
        }
        Ok(())
    }

    fn replace_capacity(
        &mut self,
        capacity: usize,
        mut pending: Reservation,
    ) -> Result<(), MemoryError> {
        let mut replacement = Vec::new();
        replacement.try_reserve_exact(capacity)?;
        #[cfg(test)]
        tests::overallocate(&mut replacement);
        pending.resize(pending.scope.capacity_bytes::<T>(replacement.capacity())?)?;
        replacement.append(&mut self.values);
        drop(std::mem::replace(&mut self.values, replacement));
        self.charge = Some(pending);
        Ok(())
    }

    /// Transfer the allocation and its credit. Keep the credit alive until the
    /// final owner of the allocation releases it.
    #[must_use]
    pub fn into_vec_and_reservation(self) -> (Vec<T>, Option<Reservation>) {
        (self.values, self.charge)
    }

    /// Reserve actual additional slots, with geometric growth when affordable.
    ///
    /// # Errors
    /// Returns the actual quota or allocation failure, preserving old values.
    #[inline]
    pub fn reserve(&mut self, additional: usize) -> Result<(), MemoryError> {
        if additional <= self.values.capacity() - self.values.len() {
            return Ok(());
        }
        self.grow_checked(additional)
    }

    fn grow_checked(&mut self, additional: usize) -> Result<(), MemoryError> {
        let Some(charge) = &self.charge else {
            self.values.try_reserve(additional)?;
            return Ok(());
        };
        let required = self
            .values
            .len()
            .checked_add(additional)
            .ok_or(MemoryError::Result {
                required: usize::MAX,
                limit: charge.scope.limit,
            })?;
        let exact = charge.scope.capacity_bytes::<T>(required)?;
        let target = required.max(self.values.capacity().saturating_mul(2).max(8));
        let pending = match charge.scope.charge(target.saturating_mul(size_of::<T>())) {
            Ok(pending) => pending,
            Err(_) if target > required => {
                let available = charge
                    .scope
                    .headroom()
                    .checked_div(size_of::<T>())
                    .unwrap_or(0);
                let mut candidate = self.capacity().midpoint(available).clamp(required, target);
                #[cfg(test)]
                let _competitor = tests::compete(&charge.scope);
                for _ in 0..8 {
                    if candidate == required {
                        break;
                    }
                    if let Ok(pending) = charge
                        .scope
                        .charge(candidate.saturating_mul(size_of::<T>()))
                    {
                        return self.replace_capacity(candidate, pending);
                    }
                    candidate = required.midpoint(candidate);
                }
                return self.replace_capacity(required, charge.scope.charge(exact)?);
            }
            Err(error) => return Err(error),
        };
        self.replace_capacity(target, pending)
    }
    /// Append one value after the same capacity check used by bulk writes.
    ///
    /// # Errors
    /// Returns the actual capacity or allocation failure.
    pub fn push(&mut self, value: T) -> Result<(), MemoryError> {
        self.reserve(1)?;
        self.values.push(value);
        Ok(())
    }
    /// Insert at a previously checked sorted-cache position.
    ///
    /// # Errors
    /// Returns the actual capacity or allocation failure.
    pub fn insert(&mut self, index: usize, value: T) -> Result<(), MemoryError> {
        self.reserve(1)?;
        self.values.insert(index, value);
        Ok(())
    }
}
impl<T: Clone> Buffer<T> {
    /// Append initialized values, charging a growth only at its real boundary.
    ///
    /// # Errors
    /// Returns the actual capacity or allocation failure.
    pub fn extend_from_slice(&mut self, values: &[T]) -> Result<(), MemoryError> {
        self.reserve(values.len())?;
        self.values.extend_from_slice(values);
        Ok(())
    }
    /// Initialize additional slots for an immediately following bounded read.
    ///
    /// # Errors
    /// Returns the actual capacity or allocation failure.
    pub fn resize(&mut self, length: usize, value: T) -> Result<(), MemoryError> {
        self.reserve(length.saturating_sub(self.values.len()))?;
        self.values.resize(length, value);
        Ok(())
    }
}
impl<T> Deref for Buffer<T> {
    type Target = [T];
    fn deref(&self) -> &Self::Target {
        &self.values
    }
}
impl<T: std::fmt::Debug> std::fmt::Debug for Buffer<T> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.values.fmt(formatter)
    }
}
impl<T: PartialEq> PartialEq<Vec<T>> for Buffer<T> {
    fn eq(&self, other: &Vec<T>) -> bool {
        self.values == *other
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    thread_local! {
        static EXTRA_SLOT: Cell<bool> = const { Cell::new(false) };
        pub(super) static REFUSE_SHRINK: Cell<bool> = const { Cell::new(false) };
        static COMPETING_BYTES: Cell<usize> = const { Cell::new(0) };
    }

    pub(super) fn overallocate<T>(values: &mut Vec<T>) {
        if EXTRA_SLOT.take() {
            values
                .try_reserve_exact(values.capacity() + 1 - values.len())
                .unwrap();
        }
    }

    pub(super) fn compete(scope: &Arc<Scope>) -> Option<Reservation> {
        let bytes = COMPETING_BYTES.take();
        (bytes != 0).then(|| scope.charge(bytes).unwrap())
    }

    const BASE: usize = size_of::<Scope>() + 2 * size_of::<usize>();

    #[test]
    fn fixed_budget_growth_is_logarithmic_through_the_last_affordable_slot() {
        for slots in [1280usize, 10_240, 163_840] {
            let limit = BASE + slots * size_of::<u32>();
            for (local, total) in [(limit, usize::MAX), (usize::MAX, limit)] {
                let pool = Pool::new(total);
                let scope = Scope::new(Arc::clone(&pool), local).unwrap();
                let mut values = Buffer::tracked(&scope);
                let mut changes = 0;
                for _ in 0..slots / 2 {
                    let before = values.capacity();
                    values.push(1u32).unwrap();
                    changes += u32::from(before != values.capacity());
                }
                assert!(changes <= slots.ilog2() + 1);
                assert_eq!(values.capacity(), slots / 2);
                assert!(values.push(2).is_err());
                assert_eq!(scope.used(), BASE + slots / 2 * size_of::<u32>());
                assert_eq!(pool.used(), scope.used());
            }
        }
        let scope = Scope::new(Pool::new(BASE), BASE).unwrap();
        let mut empty = Buffer::tracked(&scope);
        empty.push(()).unwrap();
        assert_eq!(scope.used(), BASE);
    }

    #[test]
    fn competing_charge_after_snapshot_forces_halving_or_exact_retry() {
        // From 1024 slots, the first midpoint is 1500. A concurrent owner
        // leaves either 1300 (second candidate 1262) or exactly 1025.
        for (remaining, expected) in [(1300, 1262), (1025, 1025)] {
            let scope = Scope::new(Pool::new(BASE + 3000), usize::MAX).unwrap();
            let mut values = Buffer::tracked(&scope);
            values.resize(1024, 1u8).unwrap();
            COMPETING_BYTES.set(3000 - 1024 - remaining);
            values.push(2).unwrap();
            assert_eq!(values.capacity(), expected);
            assert_eq!(scope.used(), BASE + expected);
            assert_eq!(scope.pool.used(), scope.used());
        }
    }

    #[test]
    fn exact_replacement_calibrates_before_publishing() {
        for old in [0, 2] {
            for extra in [0, 1] {
                let limit = BASE + old + 3 + extra;
                let scope = Scope::new(Pool::new(limit), limit).unwrap();
                let mut values = Buffer::tracked(&scope);
                values.reserve_exact(old).unwrap();
                values.resize(old, 7u8).unwrap();
                EXTRA_SLOT.set(true);
                let result = values.reserve_exact(3 - old);
                if extra == 0 {
                    assert!(matches!(result, Err(MemoryError::Result { .. })));
                    assert_eq!(values.capacity(), old);
                } else {
                    result.unwrap();
                    assert_eq!(values.capacity(), 4);
                }
                assert_eq!(values.as_slice(), &[7; 2][..old]);
                assert_eq!(scope.used(), BASE + values.capacity());
                assert_eq!(scope.pool.used(), scope.used());
            }
        }
    }

    #[test]
    fn exact_in_place_excess_is_shrunk_or_fully_charged_even_on_error() {
        for (local, total) in [(12, 64), (64, 12), (16, 16)] {
            for refuse in [false, true] {
                let pool = Pool::new(BASE + total);
                let scope = Scope::new(Arc::clone(&pool), BASE + local).unwrap();
                let mut values = Buffer::tracked(&scope);
                values.reserve_exact(2).unwrap();
                values.push(42u32).unwrap();
                EXTRA_SLOT.set(true);
                REFUSE_SHRINK.set(refuse && local.min(total) == 12);
                let result = values.reserve_exact(2);
                if local.min(total) == 16 {
                    result.unwrap();
                    assert_eq!(values.capacity(), 4);
                } else if refuse {
                    if local == 12 {
                        assert!(matches!(result, Err(MemoryError::Result { .. })));
                    } else {
                        assert!(matches!(result, Err(MemoryError::Total { .. })));
                    }
                    assert_eq!(values.capacity(), 4);
                    assert!(!scope.has_headroom(1));
                    assert!(scope.charge(1).is_err());
                    assert!(values.reserve(4).is_err());
                } else {
                    result.unwrap();
                    assert_eq!(values.capacity(), 3);
                }
                assert_eq!(values.as_slice(), &[42]);
                assert_eq!(scope.used(), BASE + values.capacity() * size_of::<u32>());
                assert_eq!(pool.used(), scope.used());
                drop(values);
                assert_eq!(scope.used(), BASE);
                drop(scope);
                assert_eq!(pool.used(), 0);
            }
        }
    }

    #[test]
    fn exact_growth_and_transfer_hold_only_the_requested_credit() {
        let pool = Pool::new(8192);
        let base = size_of::<Scope>() + 2 * size_of::<usize>();
        let scope = Scope::new(Arc::clone(&pool), base + 12).unwrap();
        let mut buffer = Buffer::tracked(&scope);
        buffer.reserve_exact(2).unwrap();
        buffer.push(42_u32).unwrap();
        buffer.reserve_exact(1).unwrap();
        assert_eq!(scope.used(), base + 8);
        buffer.reserve_exact(2).unwrap();
        for count in [3, usize::MAX / 2, usize::MAX] {
            assert!(buffer.reserve_exact(count).is_err());
            assert_eq!(scope.used(), base + 12);
            assert_eq!(buffer.capacity(), 3);
        }
        let address = buffer.as_ptr();
        let (values, credit) = buffer.into_vec_and_reservation();
        assert_eq!(address, values.as_ptr());
        assert_eq!(values, [42]);
        drop(values);
        assert_eq!(scope.used(), base + 12);
        drop(credit);
        assert_eq!(scope.used(), base);
        drop(scope);
        assert_eq!(pool.used(), 0);
        assert!(Buffer::<u8>::new().into_vec_and_reservation().1.is_none());
    }

    #[test]
    fn exact_allocation_error_returns_precharged_bytes() {
        let scope = Scope::new(Pool::new(usize::MAX), usize::MAX).unwrap();
        let mut buffer = Buffer::tracked(&scope);
        buffer.push(7_u8).unwrap();
        let used = scope.used();
        // One slot plus isize::MAX exceeds Vec's representable allocation.
        assert!(matches!(
            buffer.reserve_exact(isize::MAX as usize),
            Err(MemoryError::Allocation(_))
        ));
        assert_eq!(scope.used(), used);
        assert_eq!(buffer.as_slice(), [7]);
    }

    #[test]
    fn reserve_overflow_respects_the_actual_buffer_accounting() {
        let scope = Scope::new(Pool::new(8192), 1234).unwrap();
        let mut tracked = Buffer::tracked(&scope);
        tracked.push(1_u16).unwrap();
        for additional in [usize::MAX, usize::MAX / 2] {
            assert!(matches!(
                tracked.reserve(additional),
                Err(MemoryError::Result {
                    required: usize::MAX,
                    limit: 1234
                })
            ));
            assert_eq!(tracked.as_slice(), &[1]);
        }
        let mut untracked = Buffer::new();
        untracked.push(1_u16).unwrap();
        assert!(matches!(
            untracked.reserve(usize::MAX),
            Err(MemoryError::Allocation(_))
        ));
        assert_eq!(untracked.as_slice(), &[1]);
    }
    #[test]
    fn reportable_allocator_capacity_failure_is_not_a_quota_error_or_panic() {
        let mut bytes = Buffer::<u8>::new();
        // Vec rejects this impossible capacity before requesting host memory;
        // no machine-wide OOM or unsafe fault injection is involved.
        let error = bytes.reserve(usize::MAX).unwrap_err();
        assert!(matches!(&error, MemoryError::Allocation(_)));
        assert!(std::error::Error::source(&error).is_some());
        assert!(bytes.is_empty());
    }
    #[test]
    fn capacity_and_transient_growth_are_real_and_release_is_owned() {
        let pool = Pool::new(10_000);
        let scope = Scope::new(Arc::clone(&pool), 10_000).unwrap();
        let own = scope.used();
        let mut bytes = Buffer::tracked(&scope);
        bytes.extend_from_slice(&[1_u8; 9]).unwrap();
        assert_eq!(scope.used(), own + bytes.capacity());
        bytes.clear();
        assert_eq!(scope.used(), own + bytes.capacity());
        bytes.extend_from_slice(&[2_u8; 40]).unwrap();
        assert_eq!(scope.used(), own + bytes.capacity());
        drop(scope);
        assert_ne!(pool.used(), 0);
        drop(bytes);
        assert_eq!(pool.used(), 0);
    }
    #[test]
    fn an_old_result_can_block_growth_without_losing_either_result() {
        let pool = Pool::new(1024);
        let first = Scope::new(Arc::clone(&pool), 1024).unwrap();
        let second = Scope::new(Arc::clone(&pool), 1024).unwrap();
        let mut a = Buffer::tracked(&first);
        a.extend_from_slice(&[7_u8; 400]).unwrap();
        let mut b = Buffer::tracked(&second);
        assert!(b.extend_from_slice(&[8_u8; 600]).is_err());
        assert_eq!(a.as_slice(), &[7_u8; 400]);
        assert!(b.is_empty());
        drop(a);
        b.extend_from_slice(&[8_u8; 600]).unwrap();
        assert_eq!(b.len(), 600);
    }
    #[test]
    fn final_size_fitting_does_not_hide_a_real_transient_overflow() {
        let own = size_of::<Scope>() + 2 * size_of::<usize>();
        let pool = Pool::new(own + 70);
        let scope = Scope::new(Arc::clone(&pool), own + 70).unwrap();
        let mut buffer = Buffer::tracked(&scope);
        buffer.extend_from_slice(&[1_u8; 32]).unwrap();
        assert!(buffer.extend_from_slice(&[2_u8; 16]).is_err());
        assert_eq!(buffer.as_slice(), &[1_u8; 32]);
        assert_eq!(scope.used(), own + buffer.capacity());
    }
}
