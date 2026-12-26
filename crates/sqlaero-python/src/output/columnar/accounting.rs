//! Keep quota with Arrow allocations and Polars copies until handover or final drop.
#![deny(unsafe_code)]
use super::{ColumnarPlan, RowSlice};
use crate::{control, errors};
use arrow_buffer::{ArrowNativeType, Buffer, MemoryPool, MemoryReservation};
use arrow_schema::DataType;
use pyo3::prelude::*;
use sqlaero_core::memory::Reservation;
use sqlaero_core::{
    protocol::binary,
    result::{text::RowBatch, value::RowEncoding},
    transport::deadline::IoBudget,
};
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
pub(super) fn estimate_polars_bridge_bytes(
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

#[derive(Clone, Copy, Default)]
pub(crate) struct RowCost {
    pub(crate) credit: usize,
    pub(crate) wire_bytes: usize,
    pub(crate) staging: usize,
}

/// Estimate delivery and framing independently. After invalid text, keep
/// scanning wire spans and leave content diagnostics to materialization.
pub(crate) fn estimate_row_cost(
    py: Python<'_>,
    plan: &ColumnarPlan,
    batch: &RowBatch,
    index: usize,
    budget: &IoBudget,
) -> PyResult<RowCost> {
    let cells = batch
        .row(index)
        .ok_or_else(|| errors::internal_state(py, "Missing first streaming row"))?;
    let mut wire_bytes = match batch.encoding {
        RowEncoding::Binary => {
            1 + binary::null_bitmap_len(cells.len()).map_err(|e| errors::wire(py, e))?
        }
        RowEncoding::Text => 0,
    };
    let mut invalid = false;
    let mut bytes = plan
        .bridge_descriptor_bytes()
        .unwrap_or(usize::MAX)
        .saturating_add(size_of::<RowSlice<'_>>());
    for (i, ((field, cell), column)) in plan
        .schema
        .fields()
        .iter()
        .zip(cells.fields)
        .zip(batch.columns.iter())
        .enumerate()
    {
        if i.is_multiple_of(64) {
            control::checkpoint(py, Some(budget))?;
        }
        let dtype = field.data_type();
        let raw = cell.get(cells.bytes).map_err(|e| errors::wire(py, e))?;
        let wire = binary::field_wire_len(batch.encoding, column.type_code, raw.map(<[u8]>::len))
            .map_err(|e| errors::wire(py, e))?;
        wire_bytes = wire_bytes.saturating_add(wire);
        if invalid {
            continue;
        }
        let mut children = 0usize;
        let payload = raw.unwrap_or_default();
        let width = match dtype {
            DataType::Binary => 8usize.saturating_add(payload.len()),
            DataType::Struct(_) => 12usize.saturating_add(payload.len().saturating_sub(4)),
            DataType::List(child) if child.data_type() == &DataType::Float32 => {
                children = payload.len() / 4;
                8usize.saturating_add(payload.len())
            }
            DataType::Utf8 | DataType::List(_) => {
                let set = matches!(dtype, DataType::List(_));
                let codec = plan.text_codec(i);
                let mut width = if set { 12usize } else { 8usize };
                let mut pos = 0;
                let mut checked = 0;
                if set && !payload.is_empty() {
                    children = 1;
                }
                while pos < payload.len() {
                    // The builder owns all content errors and row diagnostics.
                    let Ok((ch, end)) = codec.point(payload, pos) else {
                        invalid = true;
                        break;
                    };
                    if set && ch == ',' {
                        children += 1;
                    } else {
                        width = width.saturating_add(ch.len_utf8());
                    }
                    pos = end;
                    if pos - checked >= super::CHUNK_BYTES {
                        control::checkpoint(py, Some(budget))?;
                        checked = pos;
                    }
                }
                width.saturating_add(children.saturating_mul(4))
            }
            _ => dtype.primitive_width().unwrap_or(0),
        };
        if invalid {
            continue;
        }
        bytes = bytes.saturating_add(width);
        if raw.is_none() && !matches!(dtype, DataType::Null) {
            bytes = bytes.saturating_add(1);
        }
        if plan.target == crate::providers::ColumnarProvider::Polars {
            bytes = bytes.saturating_add(
                estimate_polars_bridge_bytes(dtype, 1, children).unwrap_or(usize::MAX),
            );
        }
    }
    // Frame and copy costs must belong to the same observed row. The
    // largest wire payload may transfer directly while a smaller one copies.
    let frame = if wire_bytes > sqlaero_core::protocol::framing::MAX_FRAME_PAYLOAD {
        wire_bytes.saturating_mul(2)
    } else {
        wire_bytes
    };
    Ok(RowCost {
        credit: bytes,
        staging: frame.saturating_add(RowBatch::staging_bytes(cells.len(), wire_bytes)),
        wire_bytes,
    })
}
