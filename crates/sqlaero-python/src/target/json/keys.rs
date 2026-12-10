//! Exact normalized JSON key acquisition, with no repr or JSON-text roundtrip.

use super::{Error, failure};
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

#[derive(Default)]
struct Text(String);

const INLINE_NAMES: usize = 4;
const EXACT_PREFIX_LIMIT: usize = 64;
type InlineNames = SmallVec<[String; INLINE_NAMES]>;
type EmittedNames = SmallVec<[Option<String>; INLINE_NAMES]>;
type EqualHash = SmallVec<[String; 1]>;

/// Small objects keep normalized names in place. The indexed path retains
/// one lookup per key for larger objects.
pub(super) enum Names {
    Inline(InlineNames),
    Indexed(HashMap<u64, EqualHash>, RandomState),
}

pub(super) enum Slot<'a> {
    Inline(&'a mut InlineNames),
    Indexed(Entry<'a, u64, EqualHash>),
}

impl Names {
    pub(super) fn new(length: usize) -> Self {
        if length <= INLINE_NAMES {
            return Self::Inline(SmallVec::new());
        }

        let seed = RandomState::new();
        Self::Indexed(HashMap::with_hasher(seed.clone()), seed)
    }

    pub(super) fn slot(
        &mut self,
        py: Python<'_>,
        name: &str,
        budget: Option<&dyn Checkpoint>,
    ) -> PyResult<Slot<'_>> {
        match self {
            Self::Inline(names) => Ok(Slot::Inline(names)),
            Self::Indexed(names, seed) => {
                let hash = hash(py, name, budget, seed)?;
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
        key: &str,
        budget: Option<&dyn Checkpoint>,
    ) -> PyResult<bool> {
        match self {
            Self::Inline(names) => {
                for name in names.iter() {
                    if same(py, name, key, budget)? {
                        return Ok(true);
                    }
                }
            }
            Self::Indexed(Entry::Occupied(bucket)) => {
                for name in bucket.get() {
                    if same(py, name, key, budget)? {
                        return Ok(true);
                    }
                }
            }
            Self::Indexed(Entry::Vacant(_)) => {}
        }
        Ok(false)
    }

    pub(super) fn keep(self, py: Python<'_>, key: String) -> PyResult<()> {
        match self {
            Self::Inline(names) => {
                // The object traversal retains the selected length. Every
                // earlier key occupies at most one inline slot.
                debug_assert!(names.len() < INLINE_NAMES);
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

/// Retain actual emitted names in case the live dictionary changes its keys.
pub(super) struct DictNames<'py> {
    length: usize,
    prefix: Option<SmallVec<[Bound<'py, PyAny>; INLINE_NAMES]>>,
    emitted: EmittedNames,
    names: Option<Names>,
}

impl<'py> DictNames<'py> {
    pub(super) fn new(length: usize) -> Self {
        Self {
            length,
            prefix: None,
            emitted: SmallVec::new(),
            names: None,
        }
    }

    pub(super) fn probe_prefix(
        &mut self,
        source: &Bound<'py, PyAny>,
        position: isize,
        key: &Bound<'py, PyAny>,
    ) -> PyResult<()> {
        let prefix =
            dict::exact_str_prefix(source, self.length, EXACT_PREFIX_LIMIT, position, key)?;
        if let Some(keys) = &prefix {
            self.emitted
                .try_reserve(keys.len())
                .map_err(|_| errors::memory_error(key.py()))?;
        }
        self.prefix = prefix;
        Ok(())
    }

    pub(super) fn has_unique_key(&self) -> bool {
        self.length == 1
    }

    pub(super) fn remember_exact(
        &mut self,
        index: usize,
        key: &Bound<'_, PyAny>,
    ) -> Option<&mut EmittedNames> {
        let expected = self.prefix.as_ref()?.get(index)?;
        // Probe reserved one name per verified position. Each is emitted at most once.
        expected.is(key).then_some(&mut self.emitted)
    }

    pub(super) fn normalized(
        &mut self,
        py: Python<'_>,
        budget: Option<&dyn Checkpoint>,
    ) -> PyResult<&mut Names> {
        let names = self.names.get_or_insert_with(|| Names::new(self.length));
        if let Some(prefix) = self.prefix.take() {
            // Backfill the names actually emitted, even if their keys have
            // disappeared from the live dictionary. This loop is outside the
            // lock and bounded even for empty names. Hashing checks long names
            // in chunks.
            crate::control::checkpoint(py, budget)?;
            for (key, name) in prefix.into_iter().zip(std::mem::take(&mut self.emitted)) {
                let name = match name {
                    Some(name) => name,
                    // The original exact short string is immutable and still owned.
                    None => read_text(key.cast::<PyString>()?, budget)?,
                };
                names.slot(py, &name, budget)?.keep(py, name)?;
            }
        }
        Ok(names)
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

#[inline]
pub(super) fn read_text(
    source: &Bound<'_, PyString>,
    budget: Option<&dyn Checkpoint>,
) -> PyResult<String> {
    let py = source.py();
    let mut output = Text::default();
    crate::input::unicode::write(source, &mut output, &(), budget, "utf-8", |error, _, _| {
        failure(py, error)
    })?;
    Ok(output.0)
}

pub(super) fn read(
    value: &Bound<'_, PyAny>,
    types: &crate::input::ScalarTypes,
    budget: Option<&dyn Checkpoint>,
) -> PyResult<String> {
    let py = value.py();
    let mut output = Text::default();
    match read_key(types, value, budget)? {
        Some(KeySource::Text(source)) => return read_text(source, budget),
        Some(KeySource::Signed(value)) => output
            .text_fragment(itoa::Buffer::new().format(value), &())
            .map_err(|error| failure(py, error))?,
        Some(KeySource::Unsigned(value)) => output
            .text_fragment(itoa::Buffer::new().format(value), &())
            .map_err(|error| failure(py, error))?,
        Some(KeySource::WideInteger(value)) => {
            integer::write(value, &mut output, &(), budget, |error| failure(py, error))?;
        }
        Some(KeySource::Uuid(value)) => output
            .text_fragment(
                sqlaero_transcode::identifier::UuidText::new(value).as_str(),
                &(),
            )
            .map_err(|error| failure(py, error))?,
        None => return Err(unsupported(py)),
    }
    Ok(output.0)
}

pub(super) fn hash(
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
