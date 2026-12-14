//! Bind the original quota reservation to the shared Arrow allocation.
#![deny(unsafe_code)]
use arrow_buffer::{ArrowNativeType, Buffer, MemoryPool, MemoryReservation};
use arrow_schema::DataType;
use sqlaero_core::memory::Reservation;
use std::sync::{Arc, Mutex};

pub(crate) struct ChargeToken {
    reservation: Mutex<Option<Reservation>>,
}
impl ChargeToken {
    pub(super) fn release_on_handover(&self) {
        self.reservation
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .take();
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
) -> (Buffer, Option<Arc<ChargeToken>>) {
    let buffer = Buffer::from_vec(vec);
    let token = reservation.filter(|_| buffer.capacity() != 0).map(|r| {
        let token = Arc::new(ChargeToken {
            reservation: Mutex::new(Some(r)),
        });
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
