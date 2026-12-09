//! Exact normalized JSON key acquisition, with no repr or JSON-text roundtrip.

use super::{Error, failure};
use crate::errors;
use crate::input::{control::Checkpoint, integer, primitive};
use pyo3::exceptions::PyTypeError;
use pyo3::prelude::*;
use smallvec::SmallVec;
use sqlaero_transcode::{
    buffer,
    value::{Consumer, ScalarRef},
};
use std::collections::HashMap;
use std::collections::hash_map::{Entry, RandomState};
use std::hash::{BuildHasher, Hasher};

#[derive(Default)]
struct Text(String);

pub(super) struct Key {
    pub(super) value: String,
    pub(super) hash: u64,
}

#[cfg(all(Py_3_15, Py_GIL_DISABLED))]
const INLINE_NAMES: usize = 4;
#[cfg(all(Py_3_15, Py_GIL_DISABLED))]
type InlineNames = SmallVec<[Key; INLINE_NAMES]>;
type EqualHash = SmallVec<[String; 1]>;

/// Small objects keep normalized names in place. The indexed path retains
/// one lookup per key for larger objects.
pub(super) enum Names {
    #[cfg(all(Py_3_15, Py_GIL_DISABLED))]
    Inline(InlineNames),
    Indexed(HashMap<u64, EqualHash>),
}

pub(super) enum Slot<'a> {
    #[cfg(all(Py_3_15, Py_GIL_DISABLED))]
    Inline(&'a mut InlineNames),
    Indexed(Entry<'a, u64, EqualHash>),
}

impl Names {
    pub(super) fn new(length: usize) -> Self {
        // Other supported runtimes retain the indexed representation.
        #[cfg(not(all(Py_3_15, Py_GIL_DISABLED)))]
        let _ = length;

        #[cfg(all(Py_3_15, Py_GIL_DISABLED))]
        if length <= INLINE_NAMES {
            return Self::Inline(SmallVec::new());
        }

        Self::Indexed(HashMap::new())
    }

    pub(super) fn slot(&mut self, py: Python<'_>, hash: u64) -> PyResult<Slot<'_>> {
        match self {
            #[cfg(all(Py_3_15, Py_GIL_DISABLED))]
            Self::Inline(names) => Ok(Slot::Inline(names)),
            Self::Indexed(names) => {
                names.try_reserve(1).map_err(|_| errors::memory_error(py))?;
                Ok(Slot::Indexed(names.entry(hash)))
            }
        }
    }
}

impl Slot<'_> {
    pub(super) fn contains(
        &self,
        py: Python<'_>,
        key: &Key,
        budget: Option<&dyn Checkpoint>,
    ) -> PyResult<bool> {
        match self {
            #[cfg(all(Py_3_15, Py_GIL_DISABLED))]
            Self::Inline(names) => {
                for name in names.iter().filter(|name| name.hash == key.hash) {
                    if same(py, &name.value, &key.value, budget)? {
                        return Ok(true);
                    }
                }
            }
            Self::Indexed(Entry::Occupied(bucket)) => {
                for name in bucket.get() {
                    if same(py, name, &key.value, budget)? {
                        return Ok(true);
                    }
                }
            }
            Self::Indexed(Entry::Vacant(_)) => {}
        }
        Ok(false)
    }

    pub(super) fn keep(self, py: Python<'_>, key: Key) -> PyResult<()> {
        match self {
            #[cfg(all(Py_3_15, Py_GIL_DISABLED))]
            Self::Inline(names) => {
                // The object traversal retains the selected length. Every
                // earlier key occupies at most one inline slot.
                debug_assert!(names.len() < INLINE_NAMES);
                names.push(key);
            }
            Self::Indexed(bucket) => {
                let names = bucket.or_default();
                names.try_reserve(1).map_err(|_| errors::memory_error(py))?;
                names.push(key.value);
            }
        }
        Ok(())
    }
}

impl Consumer for Text {
    type Context = ();
    type Error = Error;
    fn write(&mut self, value: ScalarRef<'_>, _: &()) -> Result<(), Error> {
        let ScalarRef::Text(text) = value else {
            return Err(Error::State(
                "key text acquisition received a different fact",
            ));
        };
        self.text_fragment(text, &())
    }
    fn integer_start(&mut self, negative: bool, _: Option<usize>, _: &()) -> Result<(), Error> {
        if negative {
            self.text_fragment("-", &())?;
        }
        Ok(())
    }
    fn integer_fragment(&mut self, ascii: &str, _: &()) -> Result<(), Error> {
        self.text_fragment(ascii, &())
    }
    fn integer_end(&mut self, _: &()) -> Result<(), Error> {
        Ok(())
    }
    fn decimal_start(
        &mut self,
        _: sqlaero_transcode::decimal::Header,
        _: &(),
    ) -> Result<Option<sqlaero_transcode::decimal::Layout>, Error> {
        Err(Error::Unsupported("Decimal object keys"))
    }
    fn decimal_fragment(&mut self, _: &str, _: &()) -> Result<(), Error> {
        Err(Error::Unsupported("Decimal object keys"))
    }
    fn decimal_end(&mut self, _: &()) -> Result<(), Error> {
        Err(Error::Unsupported("Decimal object keys"))
    }
    fn text_start(&mut self, _: Option<usize>, _: &()) -> Result<(), Error> {
        Ok(())
    }
    fn text_fragment(&mut self, text: &str, _: &()) -> Result<(), Error> {
        buffer::append_text(&mut self.0, text, usize::MAX)?;
        Ok(())
    }
    fn text_end(&mut self, _: &()) -> Result<(), Error> {
        Ok(())
    }
    fn bytes_start(&mut self, _: usize, _: &()) -> Result<(), Error> {
        Err(Error::Unsupported("binary object keys"))
    }
    fn bytes_fragment(&mut self, _: &[u8], _: &()) -> Result<(), Error> {
        Err(Error::Unsupported("binary object keys"))
    }
    fn bytes_end(&mut self, _: &()) -> Result<(), Error> {
        Err(Error::Unsupported("binary object keys"))
    }
}

pub(super) fn read(
    value: &Bound<'_, PyAny>,
    types: &crate::input::ScalarTypes,
    budget: Option<&dyn Checkpoint>,
    seed: &RandomState,
) -> PyResult<Key> {
    let py = value.py();
    let mut output = Text::default();
    match primitive::read(value)? {
        Some(primitive::Source::Text(source)) => crate::input::unicode::write(
            source,
            &mut output,
            &(),
            budget,
            "utf-8",
            |error, _, _| failure(py, error),
        )?,
        Some(primitive::Source::Native(ScalarRef::Signed(value))) => {
            output
                .text_fragment(itoa::Buffer::new().format(value), &())
                .map_err(|error| failure(py, error))?;
        }
        Some(primitive::Source::WideInteger { value, .. }) => {
            integer::write(value, &mut output, &(), budget, |error| failure(py, error))?;
        }
        None => {
            let numeric = if let Some(numpy) = types.numpy_types(py, budget)? {
                numpy.read_integer(value)?
            } else {
                None
            };
            if let Some(numeric) = numeric {
                let mut buffer = itoa::Buffer::new();
                let text = match numeric {
                    crate::input::numpy::NumpyScalar::Signed(value) => buffer.format(value),
                    crate::input::numpy::NumpyScalar::Unsigned(value) => buffer.format(value),
                    _ => return Err(unsupported(py)),
                };
                output
                    .text_fragment(text, &())
                    .map_err(|error| failure(py, error))?;
            } else if let Some(value) = types.uuid_value(value, budget)? {
                output
                    .text_fragment(
                        sqlaero_transcode::identifier::UuidText::new(value).as_str(),
                        &(),
                    )
                    .map_err(|error| failure(py, error))?;
            } else {
                return Err(unsupported(py));
            }
        }
        _ => return Err(unsupported(py)),
    }
    // Fixed chunk boundaries make the hash independent of source acquisition
    // fragments; neither a wide integer nor a long Unicode key is hashed in one
    // uninterruptible call. Random per-object keys resist chosen collisions.
    let mut hasher = seed.build_hasher();
    for fragment in output.0.as_bytes().chunks(crate::input::WORK_BYTES) {
        crate::input::control::bytes(py, budget, fragment.len())?;
        hasher.write(fragment);
    }
    Ok(Key {
        hash: hasher.finish(),
        value: output.0,
    })
}

/// Hash equality is only an index hint. Full native bytes decide equality.
pub(super) fn same(
    py: Python<'_>,
    left: &str,
    right: &str,
    budget: Option<&dyn Checkpoint>,
) -> PyResult<bool> {
    if left.len() != right.len() {
        return Ok(false);
    }
    for (left, right) in left
        .as_bytes()
        .chunks(crate::input::WORK_BYTES)
        .zip(right.as_bytes().chunks(crate::input::WORK_BYTES))
    {
        crate::input::control::bytes(py, budget, left.len())?;
        if left != right {
            return Ok(false);
        }
    }
    Ok(true)
}

fn unsupported(py: Python<'_>) -> PyErr {
    errors::builtin_message::<PyTypeError>(
        py,
        "JSON object keys must be actual str, int or UUID values; bool and automatic string conversion are not accepted",
    )
}
