//! Bridge lazy JSON wrappers into the current MySQL value destination.

use super::{
    sink::{self, ParameterSink, TextBudget},
    text,
};
use crate::control::{self, Checkpoint};
use crate::errors;
use crate::input::ScalarTypes;
use crate::target::json::{self, Json, Utf8Sink};
use pyo3::prelude::*;
use sqlaero_core::bind::{Context, value::ValueError};
use sqlaero_core::charset::codec::CodecError;
use sqlaero_core::protocol::framing::WireError;
use sqlaero_core::protocol::prepared::Parameters;
use sqlaero_transcode::buffer::CapacityError;
use sqlaero_transcode::value::ScalarRef;

const COMPACT_MAX: usize = 256 * 1024;

/// Snapshot the destination before the first fragment. Count each new span
/// exactly once, including pending bytes that have not reached the request.
struct MysqlUtf8Sink<'a, D: ?Sized> {
    output: &'a mut D,
    context: &'a Context,
    bounds: TextBudget,
    encoded: usize,
    // Charged prefix of the pending UTF-8 fragment, maximum single action
    // before a flush, and reservation covered by that proof.
    settled: usize,
    allowance: usize,
    proved_reserved: usize,
    scratch: Vec<u8>,
    streaming: bool,
}

impl<D: ?Sized> MysqlUtf8Sink<'_, D> {
    fn required(&self, terminators: usize) -> (usize, usize) {
        let length = self.encoded.saturating_add(terminators);
        let (occupied, limit, overhead) = match self.bounds {
            TextBudget::Literal { occupied, limit } => (occupied, limit, 2),
            TextBudget::Prepared { occupied, limit } => {
                let wide = self.context.codec.name() != "utf8mb4" || length > COMPACT_MAX;
                (occupied, limit, Parameters::text_header_len(length, wide))
            }
            TextBudget::Discard => return (0, usize::MAX),
        };
        (
            occupied.saturating_add(overhead).saturating_add(length),
            limit,
        )
    }
}

impl<D: ParameterSink + ?Sized> Utf8Sink for MysqlUtf8Sink<'_, D> {
    type Error = ValueError;

    fn capacity_error(py: Python<'_>, error: CapacityError) -> PyErr {
        errors::wire(py, sqlaero_core::protocol::framing::WireError::from(error))
    }

    fn state_error(py: Python<'_>, message: &'static str) -> PyErr {
        errors::internal_state(py, message)
    }

    fn covers(&self, width: usize, reserved: usize) -> bool {
        self.allowance != 0 && width <= self.allowance && reserved <= self.proved_reserved
    }

    fn unsettled_start(&self) -> Option<usize> {
        (self.allowance != 0).then_some(self.settled)
    }

    fn refresh_window(&mut self, reserved: usize) -> Option<usize> {
        self.allowance = 0;
        self.proved_reserved = 0;
        let TextBudget::Literal { occupied, limit } = self.bounds else {
            return None;
        };
        if self.context.codec.name() != "utf8mb4" {
            return None;
        }
        // Two outer quotes, up to 64 closers and the longest minimum
        // continuation (comma, two escaped quotes, colon and zero).
        let available = limit
            .checked_sub(occupied)?
            .checked_sub(2)?
            .checked_sub(self.encoded)?
            .checked_sub(reserved)?
            .checked_sub(64 + 7)?;
        let end = self.settled.checked_add(available / 2)?;
        self.allowance = end.checked_sub(control::WORK_BYTES)?;
        self.proved_reserved = reserved;
        (self.allowance != 0).then_some(end)
    }

    fn numeric_room(&self) -> Option<usize> {
        (matches!(self.bounds, TextBudget::Literal { .. })
            && self.context.codec.name() == "utf8mb4")
            .then(|| self.buffer_limit().bytes)
    }

    fn buffer_limit(&self) -> json::BufferLimit {
        let (required, limit) = self.required(0);
        json::BufferLimit {
            limit,
            bytes: limit
                .saturating_sub(required)
                .saturating_mul(self.context.codec.max_utf8_bytes_per_encoded_byte()),
        }
    }

    fn measure(&mut self, mut delta: &str) -> Result<usize, ValueError> {
        let mut count = 0usize;
        let codec = self.context.codec;
        // A standalone escape has no packet quota. Skip the extra codec pass
        // when this sink can only fail on the eventual allocation or encoding.
        if matches!(
            self.bounds,
            TextBudget::Literal {
                limit: usize::MAX,
                ..
            } | TextBudget::Discard
        ) {
            return Ok(0);
        }
        while !delta.is_empty() {
            let end = delta.floor_char_boundary(delta.len().min(control::WORK_BYTES));
            let part = &delta[..end];
            let mut consumed = end;
            if matches!(self.bounds, TextBudget::Literal { .. })
                && let Some(length) =
                    codec.utf8_literal_fragment_len(part, self.context.no_backslash_escapes)
            {
                count = count.saturating_add(length);
                delta = &delta[end..];
                continue;
            }
            self.scratch.clear();
            let result = match self.bounds {
                TextBudget::Literal { .. } => codec.literal_fragment(
                    part,
                    &mut self.scratch,
                    self.context.no_backslash_escapes,
                    usize::MAX,
                ),
                TextBudget::Prepared { .. } if codec.name() == "utf8mb4" => {
                    count = count.saturating_add(part.len());
                    Ok(())
                }
                TextBudget::Prepared { .. } => codec.encode(part, &mut self.scratch, usize::MAX),
                TextBudget::Discard => return Ok(0),
            };
            // Unrepresentable input needs the complete document as the
            // UnicodeEncodeError owner. Keep charging its storage meanwhile.
            match result {
                Ok(()) => count = count.saturating_add(self.scratch.len()),
                Err(CodecError::Encode { offset, .. }) => {
                    // A codec can defer copying its last clean run until
                    // the entire run is valid. Recount just the valid prefix.
                    self.scratch.clear();
                    let prefix = &part[..offset];
                    if matches!(self.bounds, TextBudget::Literal { .. }) {
                        codec.literal_fragment(
                            prefix,
                            &mut self.scratch,
                            self.context.no_backslash_escapes,
                            usize::MAX,
                        )?;
                    } else {
                        codec.encode(prefix, &mut self.scratch, usize::MAX)?;
                    }
                    count = count.saturating_add(self.scratch.len()).saturating_add(1);
                    // Only the failing scalar lacks an encoded width. Resume
                    // measurement immediately, even within the same fragment.
                    consumed = offset + part[offset..].chars().next().map_or(1, char::len_utf8);
                }
                Err(error) => return Err(error.into()),
            }
            delta = &delta[consumed..];
        }
        Ok(count)
    }

    fn observe(&mut self, delta: &str, terminators: usize) -> Result<(), ValueError> {
        self.encoded = self.encoded.saturating_add(self.measure(delta)?);
        self.settled += delta.len();
        self.check(terminators)
    }

    fn check(&self, additional: usize) -> Result<(), ValueError> {
        let (required, limit) = self.required(additional);
        sink::minimum(Some(required), limit)?;
        Ok(())
    }

    fn should_flush(&self, length: usize) -> bool {
        self.context.codec.name() == "utf8mb4"
            && if !self.streaming && matches!(self.bounds, TextBudget::Prepared { .. }) {
                length > COMPACT_MAX
            } else {
                length >= control::WORK_BYTES
            }
    }

    fn flush(&mut self, fragment: &str, terminators: usize) -> Result<(), ValueError> {
        let suffix = fragment
            .get(self.settled..)
            .ok_or(WireError::Malformed("invalid charged JSON prefix"))?;
        // A finite utf8mb4 literal expands by at most two bytes per input byte.
        // Count both SQL quotes and all outstanding JSON obligations before
        // letting the destination do the only escape scan for this suffix.
        if let TextBudget::Literal { occupied, limit } = self.bounds
            && limit != usize::MAX
            && self.context.codec.name() == "utf8mb4"
            && self.should_flush(fragment.len())
            && let Some(worst) = suffix.len().checked_mul(2)
            && let Some(required) = occupied
                .checked_add(2)
                .and_then(|n| n.checked_add(self.encoded))
                .and_then(|n| n.checked_add(worst))
                .and_then(|n| n.checked_add(terminators))
            && required <= limit
        {
            self.write_fragment(fragment)?;
            // The destination received the entire fragment, including the
            // charged prefix. Rebase at the original offset and exclude the
            // opening SQL quote instead of charging the prefix twice.
            if self.streaming
                && let TextBudget::Literal {
                    occupied: after, ..
                } = self.output.text_budget(self.context)
                && let Some(encoded) = after.checked_sub(occupied).and_then(|n| n.checked_sub(1))
            {
                self.encoded = encoded;
                return Ok(());
            }
            return Err(WireError::Malformed("invalid JSON literal position").into());
        }
        self.observe(suffix, terminators)?;
        self.write_fragment(fragment)
    }

    fn write_fragment(&mut self, fragment: &str) -> Result<(), ValueError> {
        self.settled = 0;
        if !self.streaming {
            if !self.should_flush(fragment.len()) {
                return self.output.write(ScalarRef::Text(fragment), self.context);
            }
            self.output.text_start(None, self.context)?;
            self.streaming = true;
        }
        self.output.text_fragment(fragment, self.context)
    }

    fn into_python_error(py: Python<'_>, error: ValueError) -> PyErr {
        sink::failure(py, error)
    }
}

/// Serialize a wrapper as text using the current connection encoding.
#[inline(never)]
pub(crate) fn write<D: ParameterSink + ?Sized>(
    value: &Bound<'_, Json>,
    types: &ScalarTypes,
    output: &mut D,
    context: &Context,
    budget: Option<&dyn Checkpoint>,
) -> PyResult<()> {
    let py = value.py();
    let (data, allow_nan) = {
        let value = value.try_borrow()?;
        (value.data(py), value.allow_nan())
    };
    let local = control::Control::unlimited();
    let budget = budget.unwrap_or(&local as &dyn Checkpoint);
    let mut sink = MysqlUtf8Sink {
        bounds: output.text_budget(context),
        output,
        context,
        encoded: 0,
        settled: 0,
        allowance: 0,
        proved_reserved: 0,
        scratch: Vec::new(),
        streaming: false,
    };
    let tail = json::serialize_stream(data.bind(py), types, allow_nan, budget, &mut sink)?;
    control::checkpoint(py, Some(budget))?;
    if sink.streaming {
        return sink
            .output
            .text_fragment(&tail, context)
            .and_then(|()| sink.output.text_end(context))
            .map_err(|error| sink::failure(py, error));
    }
    if tail.is_empty() {
        return Ok(());
    }
    if context.codec.name() == "utf8mb4" {
        return sink::emit(sink.output, py, ScalarRef::Text(&tail), context);
    }
    text::text_utf8(py, &tail, sink.output, context, Some(budget))
}

#[test]
fn mysql_json_state_limit_and_allocation_have_distinct_errors() -> PyResult<()> {
    type Destination<'a> = MysqlUtf8Sink<'a, Parameters>;
    Python::initialize();
    Python::attach(|py| {
        let state = Destination::state_error(py, "incomplete document");
        let limit = Destination::capacity_error(
            py,
            CapacityError::Limit {
                required: 2,
                limit: 1,
            },
        );
        for (error, code) in [(state, 65547), (limit, 65538)] {
            assert_eq!(error.value(py).getattr("code")?.extract::<u32>()?, code);
        }
        let allocation = Vec::<u8>::new().try_reserve(usize::MAX).unwrap_err();
        let error = Destination::capacity_error(py, CapacityError::Allocation(allocation));
        assert!(
            error
                .value(py)
                .is_exact_instance_of::<pyo3::exceptions::PyMemoryError>()
        );
        Ok(())
    })
}
