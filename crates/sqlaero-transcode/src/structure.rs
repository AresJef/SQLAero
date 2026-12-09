//! Source shape facts; consumers decide parameter or document layout.

use std::num::NonZeroU64;
use std::sync::atomic::{AtomicU64, Ordering};

/// Nonreused identity for a dictionary whose index-to-text mapping stays stable.
/// Create a fresh identity whenever that mapping can change.
#[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct DictionaryId(NonZeroU64);

impl DictionaryId {
    /// Allocate a process-local identity, increasing in allocation order.
    /// Returns `None` at exhaustion, so the caller can use uncached text.
    pub fn new() -> Option<Self> {
        static LAST: AtomicU64 = AtomicU64::new(0);
        Self::allocate(&LAST)
    }

    /// Return the nonzero value of the identity.
    pub fn get(self) -> NonZeroU64 {
        self.0
    }

    fn allocate(last: &AtomicU64) -> Option<Self> {
        // The counter only allocates identities; it publishes no dictionary data.
        let previous = last
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |id| id.checked_add(1))
            .ok()?;
        NonZeroU64::new(previous.checked_add(1)?).map(Self)
    }
}

/// Logical shape prepared from a source, without a target binding decision.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Shape {
    /// One logical value with no outer container axis, including a plain 0D
    /// array. A payload container does not replan the original root layout.
    Scalar,
    /// A one-dimensional logical sequence, irrespective of physical chunks.
    Vector {
        /// Number of logical values, excluding physical chunk boundaries.
        length: usize,
    },
    /// One field-bearing record. Field count is not an outer array axis.
    Record {
        /// Number of actual fields, excluding name aliases.
        fields: usize,
    },
    /// A source with two actual row and column axes.
    Table {
        /// Actual number of rows, including rows with no columns.
        rows: usize,
        /// Actual number of columns, including schemas with no rows.
        columns: usize,
    },
    /// Native tensor axes beyond ordinary positional row layout, including
    /// multidimensional arrays of records. Axis lengths remain source facts;
    /// each consumer decides whether these axes have a target mapping.
    Tensor {
        /// Actual number of axes, without charging an invented output depth.
        dimensions: usize,
        /// Total logical cells, excluding physical layout and chunk boundaries.
        elements: usize,
    },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dictionary_id_exhaustion_preserves_the_last_id() {
        let last = AtomicU64::new(u64::MAX - 1);
        assert_eq!(DictionaryId::allocate(&last).unwrap().get().get(), u64::MAX);
        assert!(DictionaryId::allocate(&last).is_none());
        assert!(DictionaryId::allocate(&last).is_none());
        assert_eq!(last.load(Ordering::Relaxed), u64::MAX);
    }
}
