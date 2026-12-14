//! Keep quota with Arrow allocations and Polars copies until handover or final drop.
#![deny(unsafe_code)]
use arrow_buffer::{ArrowNativeType, Buffer, MemoryPool, MemoryReservation};
use arrow_schema::DataType;
use sqlaero_core::memory::Reservation;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicUsize, Ordering},
};

/// Counts uncommitted reservations, independently of how many owners share them.
#[derive(Clone, Debug)]
pub(crate) struct LiveCharges(Arc<AtomicUsize>);

impl LiveCharges {
    pub(crate) fn new() -> Self {
        Self(Arc::default())
    }

    pub(crate) fn live_count(&self) -> usize {
        self.0.load(Ordering::Acquire)
    }
}

impl Default for LiveCharges {
    fn default() -> Self {
        Self::new()
    }
}

pub(crate) struct ChargeToken {
    reservation: Mutex<Option<Reservation>>,
    live: Option<Arc<AtomicUsize>>,
}

impl ChargeToken {
    pub(super) fn new(reservation: Reservation, live: Option<&LiveCharges>) -> Arc<Self> {
        let live = live.map(|counter| {
            counter.0.fetch_add(1, Ordering::AcqRel);
            debug_assert!(counter.live_count() > 0);
            counter.0.clone()
        });
        Arc::new(Self {
            reservation: Mutex::new(Some(reservation)),
            live,
        })
    }

    pub(super) fn release_on_handover(&self) {
        let mut slot = self
            .reservation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(reservation) = slot.take() {
            // Publish the decrement only after both scope and pool have been refunded.
            drop(reservation);
            if let Some(live) = &self.live {
                live.fetch_sub(1, Ordering::AcqRel);
            }
        }
    }
}

impl Drop for ChargeToken {
    fn drop(&mut self) {
        self.release_on_handover();
    }
}
impl std::fmt::Debug for ChargeToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ChargeToken")
    }
}
#[derive(Debug)]
struct SingleClaimPool(Arc<ChargeToken>);
#[derive(Debug)]
struct Claim {
    _owner: Arc<ChargeToken>,
    bytes: usize,
}
impl MemoryReservation for Claim {
    fn size(&self) -> usize {
        self.bytes
    }
    fn resize(&mut self, new_size: usize) {
        self.bytes = new_size;
    }
}
// Only used to attach one existing immutable allocation. No new quota is
// available through this adapter, and all admission happened before claim.
impl MemoryPool for SingleClaimPool {
    fn reserve(&self, size: usize) -> Box<dyn MemoryReservation> {
        Box::new(Claim {
            _owner: self.0.clone(),
            bytes: size,
        })
    }
    fn available(&self) -> isize {
        0
    }
    fn used(&self) -> usize {
        0
    }
    fn capacity(&self) -> usize {
        0
    }
}
pub(super) fn claim_buffer<T: ArrowNativeType>(
    vec: Vec<T>,
    reservation: Option<Reservation>,
    live: Option<&LiveCharges>,
) -> (Buffer, Option<Arc<ChargeToken>>) {
    let buffer = Buffer::from_vec(vec);
    let token = reservation.filter(|_| buffer.capacity() != 0).map(|r| {
        let token = ChargeToken::new(r, live);
        buffer.claim(&SingleClaimPool(token.clone()));
        token
    });
    (buffer, token)
}

/// Extra Polars conversion bytes for one column of one batch. The supported
/// lists have scalar children. Pass the actual flattened member count.
pub(crate) fn estimate_polars_bridge_bytes(
    dtype: &DataType,
    slots: usize,
    child_slots: usize,
) -> Option<usize> {
    match dtype {
        DataType::Utf8 | DataType::Binary => slots.checked_mul(16),
        DataType::Time64(_) => slots.checked_mul(8),
        DataType::List(field) => {
            slots
                .checked_add(1)?
                .checked_mul(8)?
                .checked_add(estimate_polars_bridge_bytes(
                    field.data_type(),
                    child_slots,
                    0,
                )?)
        }
        DataType::Struct(fields) => fields.iter().try_fold(0usize, |total, field| {
            total.checked_add(estimate_polars_bridge_bytes(
                field.data_type(),
                slots,
                child_slots,
            )?)
        }),
        _ => Some(0),
    }
}
