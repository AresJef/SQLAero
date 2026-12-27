//! Exact normalized JSON key acquisition, with no repr or JSON-text roundtrip.

use super::{Error, Utf8Sink, failure};
use crate::control::Checkpoint;
use crate::errors;
use crate::input::scalar_source::{KeySource, read_key};
use crate::input::{dict, integer};
use pyo3::exceptions::PyTypeError;
use pyo3::prelude::*;
use pyo3::types::PyString;
use smallvec::SmallVec;
use sqlaero_transcode::{
    buffer,
    value::{Consumer, ScalarRef},
};
use std::collections::HashMap;
use std::collections::hash_map::{Entry, RandomState};
use std::hash::{BuildHasher, Hasher};

struct Text(String, super::BufferLimit);

const INLINE_NAMES: usize = 4;
type InlineNames<T> = SmallVec<[T; INLINE_NAMES]>;
type EqualHash<T> = SmallVec<[T; 1]>;

/// Hold the normalized spelling already emitted, even if a callback removes its key.
pub(super) enum EmittedKey<'py> {
    ShortAscii(Bound<'py, PyString>),
    Owned(String),
}

impl<'py> EmittedKey<'py> {
    #[inline]
    pub(super) fn read<S: Utf8Sink>(
        limit: super::BufferLimit,
        key: &Bound<'py, PyAny>,
        exact_str: Option<&Bound<'py, PyString>>,
        types: &crate::input::ScalarTypes,
        budget: Option<&dyn Checkpoint>,
    ) -> PyResult<Self> {
        if let Some(text) = exact_str {
            if dict::short_ascii_key(text)?.is_some() {
                return Ok(Self::ShortAscii(text.clone()));
            }
            return read_text::<S>(limit, text, budget).map(Self::Owned);
        }
        read::<S>(limit, key, types, budget).map(Self::Owned)
    }

    #[inline]
    pub(super) fn as_str<S: Utf8Sink>(&self) -> PyResult<&str> {
        match self {
            Self::ShortAscii(key) => dict::short_ascii_key(key)?
                .ok_or_else(|| S::state_error(key.py(), "retained ASCII key no longer qualifies")),
            Self::Owned(name) => Ok(name),
        }
    }
}

/// Check only the names already emitted in this traversal.
pub(super) enum Names<T> {
    Unique,
    Inline(InlineNames<T>),
    Indexed(HashMap<u64, EqualHash<T>>, RandomState),
}

pub(super) enum Slot<'a, T> {
    Inline(&'a mut InlineNames<T>),
    Indexed(Entry<'a, u64, EqualHash<T>>),
}

impl<T> Names<T> {
    #[inline]
    pub(super) fn new(length: usize) -> Self {
        if length <= 1 {
            return Self::Unique;
        }
        if length <= INLINE_NAMES {
            return Self::Inline(SmallVec::new());
        }

        let seed = RandomState::new();
        Self::Indexed(HashMap::with_hasher(seed.clone()), seed)
    }

    #[inline]
    pub(super) fn slot(
        &mut self,
        py: Python<'_>,
        name: &str,
        budget: Option<&dyn Checkpoint>,
    ) -> PyResult<Option<Slot<'_, T>>> {
        match self {
            Self::Unique => Ok(None),
            Self::Inline(names) => Ok(Some(Slot::Inline(names))),
            Self::Indexed(names, seed) => {
                let hash = hash(py, name, budget, seed)?;
                names.try_reserve(1).map_err(|_| errors::memory_error(py))?;
                Ok(Some(Slot::Indexed(names.entry(hash))))
            }
        }
    }
}

impl<T> Slot<'_, T> {
    #[inline]
    pub(super) fn contains(&self, matches: impl Fn(&T) -> PyResult<bool>) -> PyResult<bool> {
        let candidates = match self {
            Self::Inline(names) => names.as_slice(),
            Self::Indexed(Entry::Occupied(bucket)) => bucket.get().as_slice(),
            Self::Indexed(Entry::Vacant(_)) => return Ok(false),
        };
        for name in candidates {
            if matches(name)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    #[inline]
    pub(super) fn keep(self, py: Python<'_>, key: T) -> PyResult<()> {
        match self {
            Self::Inline(names) => {
                names.try_reserve(1).map_err(|_| errors::memory_error(py))?;
                names.push(key);
            }
            Self::Indexed(bucket) => {
                let names = bucket.or_default();
                names.try_reserve(1).map_err(|_| errors::memory_error(py))?;
                names.push(key);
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
        buffer::append_text(&mut self.0, text, self.1.bytes)
            .map_err(|error| self.1.translate(error))?;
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

#[inline]
fn read_text<S: Utf8Sink>(
    limit: super::BufferLimit,
    source: &Bound<'_, PyString>,
    budget: Option<&dyn Checkpoint>,
) -> PyResult<String> {
    let py = source.py();
    let mut output = Text(String::new(), limit);
    crate::input::unicode::write(source, &mut output, &(), budget, "utf-8", |error, _, _| {
        failure::<S>(py, error)
    })?;
    Ok(output.0)
}

pub(super) fn read<S: Utf8Sink>(
    limit: super::BufferLimit,
    value: &Bound<'_, PyAny>,
    types: &crate::input::ScalarTypes,
    budget: Option<&dyn Checkpoint>,
) -> PyResult<String> {
    let py = value.py();
    let mut output = Text(String::new(), limit);
    match read_key(types, value, budget)? {
        Some(KeySource::Text(source)) => return read_text::<S>(limit, source, budget),
        Some(KeySource::Signed(value)) => output
            .text_fragment(itoa::Buffer::new().format(value), &())
            .map_err(|error| failure::<S>(py, error))?,
        Some(KeySource::Unsigned(value)) => output
            .text_fragment(itoa::Buffer::new().format(value), &())
            .map_err(|error| failure::<S>(py, error))?,
        Some(KeySource::WideInteger(value)) => {
            integer::write(value, &mut output, &(), budget, |error| {
                failure::<S>(py, error)
            })?;
        }
        Some(KeySource::Uuid(value)) => output
            .text_fragment(
                sqlaero_transcode::identifier::UuidText::new(value).as_str(),
                &(),
            )
            .map_err(|error| failure::<S>(py, error))?,
        None => return Err(unsupported(py)),
    }
    Ok(output.0)
}

fn hash(
    py: Python<'_>,
    name: &str,
    budget: Option<&dyn Checkpoint>,
    seed: &RandomState,
) -> PyResult<u64> {
    // Fixed chunk boundaries make the hash independent of source acquisition
    // fragments; neither a wide integer nor a long Unicode key is hashed in one
    // uninterruptible call. Random per-object keys resist chosen collisions.
    let mut hasher = seed.build_hasher();
    for fragment in name.as_bytes().chunks(crate::control::WORK_BYTES) {
        crate::control::bytes(py, budget, fragment.len())?;
        hasher.write(fragment);
    }
    Ok(hasher.finish())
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
        .chunks(crate::control::WORK_BYTES)
        .zip(right.as_bytes().chunks(crate::control::WORK_BYTES))
    {
        crate::control::bytes(py, budget, left.len())?;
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
