//! Immutable result metadata with native unique keys and lazy Python values.

use crate::connection::OpError;
use crate::py_util::{DirectUnicode, bool_obj, int_u64, once_try_init};
use crate::{errors, output};
use pyo3::class::gc::{PyTraverseError, PyVisit};
use pyo3::exceptions::{
    PyIndexError, PyKeyError, PyOverflowError, PyTypeError, PyUnicodeEncodeError,
};
use pyo3::prelude::*;
use pyo3::types::{PyBool, PyInt, PySlice, PyString, PyTuple};
use sqlaero_core::charset::{self, output::OutputCodec};
use sqlaero_core::error::ClientErrorCode;
use sqlaero_core::memory::{Buffer, MemoryError, Reservation, Scope};
use sqlaero_core::result::{
    keys::{KeyError, Keys, Name},
    text::{Columns as NativeColumns, Label},
};
use std::hash::{BuildHasher, RandomState};
use std::mem::size_of;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(usize)]
enum Attr {
    Key,
    Name,
    OriginalName,
    Table,
    OriginalTable,
    Database,
    TypeName,
    CollationName,
    CharsetName,
    Catalog,
    Names,
    Keys,
    Description,
    Index,
    TypeCode,
    ColumnLength,
    Precision,
    Scale,
    Unsigned,
    Zerofill,
    FractionalSeconds,
    CollationId,
    BinaryString,
    Enum,
    Set,
    Nullable,
    AutoIncrement,
    PrimaryKey,
    UniqueKey,
    NonUniqueKey,
    Flags,
    Decimals,
}

// A column occupies more bytes than there are attribute or label tags.
// A valid index into its contiguous native allocation therefore fits this key.
fn cache_key(index: usize, tag: usize) -> usize {
    const STRIDE: usize = 32;
    const _: () = assert!(size_of::<sqlaero_core::result::text::Column>() >= STRIDE);
    const _: () = assert!((Attr::Decimals as usize) < STRIDE);
    const _: () = assert!((Label::OriginalName as usize) < STRIDE);
    index * STRIDE + tag
}

// Append-only open addressing. No deletion or tombstones: every probe ends
// at the key or an empty slot, including during a resize.
struct Table<T> {
    slots: Buffer<Option<(usize, T)>>,
    used: usize,
    hash: RandomState,
}
impl<T> Table<T> {
    fn position(&self, key: usize) -> usize {
        let mask = self.slots.len() - 1;
        let mut pos = self.hash.hash_one(key) as usize & mask;
        while let Some((stored, _)) = &self.slots[pos] {
            if *stored == key {
                break;
            }
            pos = (pos + 1) & mask;
        }
        pos
    }
    fn find(&self, key: usize) -> Option<&T> {
        if self.used == 0 {
            return None;
        }
        self.slots[self.position(key)]
            .as_ref()
            .map(|(_, value)| value)
    }
    fn reserve_one(&mut self, scope: Option<&Arc<Scope>>) -> Result<(), MemoryError> {
        if self.used < self.slots.len() / 4 * 3 {
            return Ok(());
        }
        // Charge both allocations until the replacement is complete. No
        // fallible work remains when the first live entry is moved.
        let length = (self.slots.len() * 2).max(8);
        let mut slots = storage(scope);
        slots.reserve(length)?;
        for _ in 0..length {
            slots.push(None)?;
        }
        let mut old = std::mem::replace(&mut self.slots, slots);
        for slot in old.as_mut_slice() {
            if let Some((key, value)) = slot.take() {
                let pos = self.position(key);
                self.slots.as_mut_slice()[pos] = Some((key, value));
            }
        }
        Ok(())
    }
}

struct Cache<T>(Mutex<Table<T>>);
impl<T> Cache<T> {
    fn new() -> Self {
        Self(Mutex::new(Table {
            slots: Buffer::new(),
            used: 0,
            hash: RandomState::new(),
        }))
    }
    fn lock(&self, py: Python<'_>) -> PyResult<MutexGuard<'_, Table<T>>> {
        self.0.lock().map_err(|error| {
            drop(error.into_inner());
            internal(
                py,
                "immutable metadata cache was invalidated by a native failure",
            )
        })
    }
    // Only reference increments and native table operations run under the
    // guard. Construction, losing candidates and Python errors stay outside.
    fn get_or_init(
        &self,
        py: Python<'_>,
        scope: Option<&Arc<Scope>>,
        key: usize,
        copy: impl Fn(&T) -> T,
        make: impl FnOnce() -> PyResult<T>,
    ) -> PyResult<T> {
        if let Some(value) = self.lock(py)?.find(key) {
            return Ok(copy(value));
        }
        let value = make()?;
        let mut table = self.lock(py)?;
        if let Some(winner) = table.find(key) {
            return Ok(copy(winner));
        }
        if let Err(error) = table.reserve_one(scope) {
            drop(table);
            return Err(output::memory(py, error));
        }
        let pos = table.position(key);
        table.slots.as_mut_slice()[pos] = Some((key, copy(&value)));
        table.used += 1;
        Ok(value)
    }
}

struct NativeText {
    bytes: Buffer<u8>,
    _owner: Option<Reservation>,
}
enum KeyLabel<'a> {
    Borrowed(&'a [u8]),
    Decoded(Arc<NativeText>),
}

impl KeyLabel<'_> {
    fn bytes(&self) -> &[u8] {
        match self {
            Self::Borrowed(raw) => raw,
            Self::Decoded(text) => text.bytes.as_slice(),
        }
    }
}

struct KeyLabels<'a> {
    name: KeyLabel<'a>,
    database: KeyLabel<'a>,
    table: KeyLabel<'a>,
}

/// One execution-time metadata owner. It cannot retain a Cursor, Connection,
/// row buffer, or Python ColumnInfo/Columns object through its value caches.
pub(crate) struct Snapshot {
    raw: Option<Arc<NativeColumns>>,
    codec: OutputCodec,
    strict: bool,
    scope: Option<Arc<Scope>>,
    labels: Cache<Arc<NativeText>>,
    values: Cache<Py<PyAny>>,
    names: OnceLock<Py<PyAny>>,
    key_tuple: OnceLock<Py<PyAny>>,
    description: OnceLock<Py<PyAny>>,
    keys: OnceLock<Keys>,
    _owner: Option<Reservation>,
}
fn storage<T>(scope: Option<&Arc<Scope>>) -> Buffer<T> {
    scope.map_or_else(Buffer::new, Buffer::tracked)
}
fn internal(py: Python<'_>, message: &'static str) -> PyErr {
    errors::client(py, ClientErrorCode::InternalState, message)
}
fn wtf8<'py>(py: Python<'py>, data: &[u8]) -> PyResult<Bound<'py, PyString>> {
    crate::py_util::decode_unicode(py, data, DirectUnicode::Utf8, c"surrogatepass")
}
fn text_bytes(value: &Option<Arc<NativeText>>) -> &[u8] {
    value.as_ref().map_or(b"", |value| value.bytes.as_slice())
}

impl Snapshot {
    /// Share exactly the same lazily prepared key strings as Columns.keys.
    /// Call only when an actual dictionary row will be materialized.
    pub(crate) fn key_tuple<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyTuple>> {
        self.value(py, usize::MAX, Attr::Keys)?
            .cast_into()
            .map_err(Into::into)
    }
    /// Reuse only a previously prepared unique key for optional failure detail.
    /// This never prepares all keys or creates a Columns/ColumnInfo object.
    pub(crate) fn diagnostic_key<'py>(
        &self,
        py: Python<'py>,
        index: usize,
    ) -> Option<Bound<'py, PyString>> {
        let bytes = self.keys.get()?.get(index)?;
        wtf8(py, bytes).and_then(|text| text.repr()).ok()
    }
    pub(crate) fn new(
        py: Python<'_>,
        raw: Option<Arc<NativeColumns>>,
        codec: OutputCodec,
        strict: bool,
    ) -> PyResult<Arc<Self>> {
        let scope = raw.as_ref().map(|raw| Arc::clone(raw.scope()));
        let owner = scope
            .as_ref()
            .map(|scope| scope.charge(size_of::<Self>() + 2 * size_of::<usize>()))
            .transpose()
            .map_err(|error| output::memory(py, error))?;
        Ok(Arc::new(Self {
            raw,
            codec,
            strict,
            labels: Cache::new(),
            values: Cache::new(),
            names: OnceLock::new(),
            key_tuple: OnceLock::new(),
            description: OnceLock::new(),
            keys: OnceLock::new(),
            scope,
            _owner: owner,
        }))
    }
    fn len(&self) -> usize {
        self.raw.as_ref().map_or(0, |raw| raw.len())
    }
    fn label(
        &self,
        py: Python<'_>,
        index: usize,
        label: Label,
    ) -> PyResult<Option<Arc<NativeText>>> {
        let raw = self
            .raw
            .as_ref()
            .and_then(|raw| raw.label(index, label))
            .ok_or_else(|| internal(py, "column label ownership is unavailable"))?;
        if raw.is_empty() {
            return Ok(None);
        }
        self.labels
            .get_or_init(
                py,
                self.scope.as_ref(),
                cache_key(index, label as usize),
                Arc::clone,
                || self.decode_label(py, raw),
            )
            .map(Some)
    }
    fn decode_label(&self, py: Python<'_>, raw: &[u8]) -> PyResult<Arc<NativeText>> {
        let points = output::points(py, raw, self.codec, self.strict, self.scope.as_ref())?;
        let mut bytes = storage(self.scope.as_ref());
        bytes
            .reserve(points.len())
            .map_err(|error| output::memory(py, error))?;
        for point in points.iter().copied() {
            if let Some(point) = char::from_u32(point) {
                let mut array = [0; 4];
                bytes
                    .extend_from_slice(point.encode_utf8(&mut array).as_bytes())
                    .map_err(|error| output::memory(py, error))?;
            } else if (0xd800..=0xdfff).contains(&point) {
                bytes
                    .extend_from_slice(&[
                        0xe0 | (point >> 12) as u8,
                        0x80 | ((point >> 6) & 63) as u8,
                        0x80 | (point & 63) as u8,
                    ])
                    .map_err(|error| output::memory(py, error))?;
            } else {
                return Err(internal(
                    py,
                    "metadata decoder returned an invalid Unicode point",
                ));
            }
        }
        let owner = self
            .scope
            .as_ref()
            .map(|scope| scope.charge(size_of::<NativeText>() + 2 * size_of::<usize>()))
            .transpose()
            .map_err(|error| output::memory(py, error))?;
        Ok(Arc::new(NativeText {
            bytes,
            _owner: owner,
        }))
    }
    pub(crate) fn prepared_keys(&self, py: Python<'_>) -> Result<&Keys, OpError> {
        if let Some(keys) = self.keys.get() {
            return Ok(keys);
        }
        let keys = self.build_keys(py)?;
        Ok(once_try_init(&self.keys, || Ok(keys))?)
    }
    fn key_label(&self, py: Python<'_>, index: usize, label: Label) -> PyResult<KeyLabel<'_>> {
        let raw = self
            .raw
            .as_ref()
            .and_then(|columns| columns.label(index, label))
            .ok_or_else(|| internal(py, "column label ownership is unavailable"))?;
        // The immutable snapshot owns raw bytes through Keys::new. Borrow only
        // when decoding cannot change them or report a codec error.
        if raw.is_empty()
            || match self.codec {
                OutputCodec::Utf8(_) => std::str::from_utf8(raw).is_ok(),
                OutputCodec::Ascii(_) | OutputCodec::ByteValues(_) | OutputCodec::Utf8mb3 => {
                    raw.is_ascii()
                }
                _ => false,
            }
        {
            return Ok(KeyLabel::Borrowed(raw));
        }
        self.label(py, index, label)?
            .map(KeyLabel::Decoded)
            .ok_or_else(|| internal(py, "nonempty column label is unavailable"))
    }

    fn build_keys(&self, py: Python<'_>) -> Result<Keys, OpError> {
        // Prepare outside the publication boundary: label conversion and
        // signal handlers may execute Python. Every native candidate remains
        // charged to the snapshot's existing scope, including transient work.
        let mut owned = storage(self.scope.as_ref());
        owned
            .reserve(self.len())
            .map_err(|error| output::memory(py, error))?;
        for index in 0..self.len() {
            owned
                .push(KeyLabels {
                    name: self.key_label(py, index, Label::Name)?,
                    database: self.key_label(py, index, Label::Database)?,
                    table: self.key_label(py, index, Label::Table)?,
                })
                .map_err(|error| output::memory(py, error))?;
            if index % 256 == 0 {
                py.check_signals().map_err(OpError::Signal)?;
            }
        }
        let mut names = storage(self.scope.as_ref());
        names
            .reserve(self.len())
            .map_err(|error| output::memory(py, error))?;
        for item in owned.iter() {
            names
                .push(Name {
                    label: item.name.bytes(),
                    database: item.database.bytes(),
                    table: item.table.bytes(),
                })
                .map_err(|error| output::memory(py, error))?;
        }
        let scope = self.scope.as_ref();
        let keys = py
            .detach(|| Keys::new(&names, scope))
            .map_err(|error| match error {
                KeyError::Memory(error) => output::memory(py, error),
                KeyError::Invariant(message) => internal(py, message),
            })?;
        // Signals may arrive during detached duplicate-key resolution.
        // Handle them before publishing, while re-entry can still win.
        py.check_signals().map_err(OpError::Signal)?;
        Ok(keys)
    }
    fn cached<'py>(
        &self,
        py: Python<'py>,
        index: usize,
        attr: Attr,
        make: impl FnOnce() -> PyResult<Bound<'py, PyAny>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        self.values
            .get_or_init(
                py,
                self.scope.as_ref(),
                cache_key(index, attr as usize),
                |value| value.clone_ref(py),
                || make().map(Bound::unbind),
            )
            .map(|value| value.into_bound(py))
    }
    fn integer<'py>(
        &self,
        py: Python<'py>,
        index: usize,
        attr: Attr,
        value: u64,
    ) -> PyResult<Bound<'py, PyAny>> {
        let make = || int_u64(py, value).map(Bound::into_any);
        // CPython shares nonnegative integers through 256 inclusive.
        if value <= 256 {
            make()
        } else {
            self.cached(py, index, attr, make)
        }
    }
    fn value<'py>(&self, py: Python<'py>, index: usize, attr: Attr) -> PyResult<Bound<'py, PyAny>> {
        let slot = match attr {
            Attr::Names => &self.names,
            Attr::Keys => &self.key_tuple,
            Attr::Description => &self.description,
            _ => return self.column_value(py, index, attr),
        };
        let value = once_try_init(slot, || self.aggregate(py, attr).map(Bound::unbind))?;
        Ok(value.clone_ref(py).into_bound(py))
    }
    fn aggregate<'py>(&self, py: Python<'py>, attr: Attr) -> PyResult<Bound<'py, PyAny>> {
        if attr == Attr::Description && self.len() == 0 {
            return Ok(py.None().into_bound(py));
        }
        let mut values = Vec::new();
        values
            .try_reserve(self.len())
            .map_err(|_| errors::memory_error(py))?;
        for index in 0..self.len() {
            let value = match attr {
                Attr::Names => self.value(py, index, Attr::Name)?,
                Attr::Keys => self.value(py, index, Attr::Key)?,
                _ => crate::py_util::tuple_from_ready(
                    py,
                    [
                        self.value(py, index, Attr::Name)?,
                        self.value(py, index, Attr::TypeCode)?,
                        py.None().into_bound(py),
                        py.None().into_bound(py),
                        self.value(py, index, Attr::Precision)?,
                        self.value(py, index, Attr::Scale)?,
                        self.value(py, index, Attr::Nullable)?,
                    ],
                )?
                .into_any(),
            };
            values.push(value.unbind());
        }
        Ok(crate::py_util::tuple_from_ready_vec(py, values)?.into_any())
    }
    fn column_value<'py>(
        &self,
        py: Python<'py>,
        index: usize,
        attr: Attr,
    ) -> PyResult<Bound<'py, PyAny>> {
        let column = self
            .raw
            .as_ref()
            .and_then(|raw| raw.get(index))
            .ok_or_else(|| internal(py, "ColumnInfo has no matching native column"))?;
        let label = match attr {
            Attr::Name => Some(Label::Name),
            Attr::OriginalName => Some(Label::OriginalName),
            Attr::Table => Some(Label::Table),
            Attr::OriginalTable => Some(Label::OriginalTable),
            Attr::Database => Some(Label::Database),
            Attr::Catalog => Some(Label::Catalog),
            _ => None,
        };
        if let Some(label) = label {
            if attr != Attr::Name
                && self
                    .raw
                    .as_ref()
                    .and_then(|raw| raw.label(index, label))
                    .is_some_and(<[u8]>::is_empty)
            {
                return Ok(py.None().into_bound(py));
            }
            return self.cached(py, index, attr, || {
                let value = self.label(py, index, label)?;
                wtf8(py, text_bytes(&value)).map(Bound::into_any)
            });
        }
        let integer = |value| self.integer(py, index, attr, value);
        let boolean = |value| bool_obj(py, value).map(Bound::into_any);
        let optional = |value: Option<u32>| -> PyResult<Bound<'py, PyAny>> {
            match value {
                Some(value) => integer(u64::from(value)),
                None => Ok(py.None().into_bound(py)),
            }
        };
        let literal = |value: Option<&str>| -> PyResult<Bound<'py, PyAny>> {
            match value {
                Some(value) => self.cached(py, index, attr, || {
                    PyString::from_bytes(py, value.as_bytes()).map(Bound::into_any)
                }),
                None => Ok(py.None().into_bound(py)),
            }
        };
        match attr {
            Attr::Index => integer(index as u64),
            Attr::Key => self.cached(py, index, attr, || {
                wtf8(
                    py,
                    self.prepared_keys(py)?
                        .get(index)
                        .ok_or_else(|| internal(py, "column key is unavailable"))?,
                )
                .map(Bound::into_any)
            }),
            Attr::TypeCode => integer(u64::from(column.type_code)),
            Attr::TypeName => literal(column.type_name()),
            Attr::ColumnLength => integer(u64::from(column.column_length)),
            Attr::Precision => optional(column.precision()),
            Attr::Scale => optional(column.scale().map(u32::from)),
            Attr::Unsigned => boolean(column.is_unsigned()),
            Attr::Zerofill => boolean(column.is_zerofill()),
            Attr::FractionalSeconds => {
                optional(column.fractional_seconds_precision().map(u32::from))
            }
            Attr::CollationId => integer(u64::from(column.collation_id)),
            Attr::CollationName => {
                literal(charset::by_id(column.collation_id).map(|(collation, _)| collation.name))
            }
            Attr::CharsetName => {
                literal(charset::by_id(column.collation_id).map(|(_, charset)| charset.name))
            }
            Attr::BinaryString => boolean(column.is_binary_string()),
            Attr::Enum => boolean(column.is_enum()),
            Attr::Set => boolean(column.is_set()),
            Attr::Nullable => boolean(column.is_nullable()),
            Attr::AutoIncrement => boolean(column.is_auto_increment()),
            Attr::PrimaryKey => boolean(column.is_primary_key_part()),
            Attr::UniqueKey => boolean(column.is_unique_key_part()),
            Attr::NonUniqueKey => boolean(column.is_non_unique_key_part()),
            Attr::Flags => integer(u64::from(column.flags)),
            Attr::Decimals => integer(u64::from(column.decimals)),
            _ => Err(internal(py, "invalid metadata attribute action")),
        }
    }
    pub(crate) fn names<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyTuple>> {
        self.value(py, usize::MAX, Attr::Names)?
            .cast_into()
            .map_err(Into::into)
    }
    pub(crate) fn description<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        self.value(py, usize::MAX, Attr::Description)
    }
}

/// Immutable metadata for one result column. Unknown optional facts are None;
/// properties never query the server or inspect all result values.
#[pyclass(frozen, module = "sqlaero")]
pub(crate) struct ColumnInfo {
    snapshot: Arc<Snapshot>,
    index: usize,
}
/// Immutable ordered metadata with integer/slice access and exact unique-key
/// lookup. Its cached items own only their native metadata snapshot.
#[pyclass(frozen, module = "sqlaero")]
pub(crate) struct Columns {
    snapshot: Arc<Snapshot>,
    items: Cache<Py<ColumnInfo>>,
}
impl Columns {
    pub(crate) fn new(snapshot: Arc<Snapshot>) -> Self {
        Self {
            snapshot,
            items: Cache::new(),
        }
    }
    fn item(&self, py: Python<'_>, index: usize) -> PyResult<Py<ColumnInfo>> {
        self.items.get_or_init(
            py,
            self.snapshot.scope.as_ref(),
            index,
            |value| value.clone_ref(py),
            || {
                crate::py_util::py_new(
                    py,
                    ColumnInfo {
                        snapshot: Arc::clone(&self.snapshot),
                        index,
                    },
                )
            },
        )
    }
}
#[pyclass(name = "_ColumnsIterator", module = "sqlaero._sqlaero")]
struct ColumnsIterator {
    owner: Option<Py<Columns>>,
    position: AtomicUsize,
}

#[pymethods]
impl ColumnsIterator {
    fn __reduce__(&self, py: Python<'_>) -> PyResult<()> {
        crate::py_util::no_pickle(py, "_ColumnsIterator objects cannot be pickled")
    }

    fn __reduce_ex__(&self, py: Python<'_>, _protocol: &Bound<'_, PyAny>) -> PyResult<()> {
        self.__reduce__(py)
    }

    fn __iter__(slf: PyRef<'_, Self>) -> PyRef<'_, Self> {
        slf
    }

    fn __next__(&self, py: Python<'_>) -> PyResult<Option<Py<ColumnInfo>>> {
        let owner = self.owner.as_ref().ok_or_else(|| {
            errors::builtin_message::<pyo3::exceptions::PyRuntimeError>(
                py,
                "Columns iterator was released",
            )
        })?;
        let columns = owner.get();
        loop {
            let index = self.position.load(Ordering::Relaxed);
            if index >= columns.snapshot.len() {
                return Ok(None);
            }
            // The cache synchronizes publication. Only commit the index after
            // materialization succeeds, even if another reader raced us.
            let item = columns.item(py, index)?;
            if self
                .position
                .compare_exchange(index, index + 1, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
            {
                return Ok(Some(item));
            }
        }
    }

    fn __traverse__(&self, visit: PyVisit<'_>) -> Result<(), PyTraverseError> {
        visit.call(&self.owner)
    }

    fn __clear__(&mut self) {
        self.owner = None;
    }
}

#[pymethods]
impl Columns {
    fn __iter__(slf: &Bound<'_, Self>) -> PyResult<Py<ColumnsIterator>> {
        crate::py_util::py_new(
            slf.py(),
            ColumnsIterator {
                owner: Some(slf.clone().unbind()),
                position: AtomicUsize::new(0),
            },
        )
    }

    fn __reduce__(&self, py: Python<'_>) -> PyResult<()> {
        crate::py_util::no_pickle(py, "Columns objects cannot be pickled")
    }

    fn __reduce_ex__(&self, py: Python<'_>, _protocol: &Bound<'_, PyAny>) -> PyResult<()> {
        self.__reduce__(py)
    }

    fn __len__(&self) -> usize {
        self.snapshot.len()
    }
    fn __repr__<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyString>> {
        let message = errors::message(py, format_args!("Columns(len={})", self.snapshot.len()))?;
        PyString::from_bytes(py, message.as_bytes())
    }
    /// Actual ordered query labels, preserving AS and duplicates. Cached once;
    /// reading this property does not derive global unique lookup keys.
    #[getter]
    fn names<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyTuple>> {
        self.snapshot.names(py)
    }
    /// Unique exact keys in column order. Generated once without changing names
    /// or source labels. Dots are access labels, not reversible SQL paths.
    #[getter]
    fn keys<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyTuple>> {
        self.snapshot.key_tuple(py)
    }
    fn __getitem__<'py>(
        &self,
        py: Python<'py>,
        key: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, PyAny>> {
        if let Ok(slice) = key.cast::<PySlice>() {
            let slice = crate::py_util::slice_indices_no_bool(slice, self.snapshot.len() as isize)?;
            let mut values = Vec::new();
            values
                .try_reserve(slice.slicelength)
                .map_err(|_| errors::memory_error(py))?;
            let mut index = slice.start;
            for offset in 0..slice.slicelength {
                values.push(self.item(py, index as usize)?.into_any());
                if offset + 1 < slice.slicelength {
                    index += slice.step;
                }
            }
            return Ok(crate::py_util::tuple_from_ready_vec(py, values)?.into_any());
        }
        if key.is_instance_of::<PyString>() {
            let key = crate::py_util::unicode_from_object(key)?;
            let keys = self.snapshot.prepared_keys(py)?;
            let encoded;
            let bytes = match key.to_str() {
                Ok(value) => value.as_bytes(),
                Err(error) if error.is_instance_of::<PyUnicodeEncodeError>(py) => {
                    // SAFETY: the attached encoder copies this live Python key
                    // and returns a new owned bytes reference, or its exception.
                    encoded = unsafe {
                        Bound::<PyAny>::from_owned_ptr_or_err(
                            py,
                            pyo3::ffi::PyUnicode_AsEncodedString(
                                key.as_ptr(),
                                c"utf-8".as_ptr(),
                                c"surrogatepass".as_ptr(),
                            ),
                        )?
                    };
                    encoded.cast::<pyo3::types::PyBytes>()?.as_bytes()
                }
                Err(error) => return Err(error),
            };
            let index = keys
                .find(bytes)
                .ok_or_else(|| PyKeyError::new_err(key.clone().unbind()))?;
            return Ok(self.item(py, index)?.into_bound(py).into_any());
        }
        if key.is_instance_of::<PyInt>() && !key.is_instance_of::<PyBool>() {
            let mut index = match key.extract::<isize>() {
                Ok(value) => value,
                Err(error) if error.is_instance_of::<PyOverflowError>(py) => {
                    return Err(crate::errors::builtin_message::<PyIndexError>(
                        py,
                        "column index is out of range",
                    ));
                }
                Err(error) => return Err(error),
            };
            if index < 0 {
                index += self.snapshot.len() as isize;
            }
            if index < 0 || index as usize >= self.snapshot.len() {
                return Err(crate::errors::builtin_message::<PyIndexError>(
                    py,
                    "column index is out of range",
                ));
            }
            return Ok(self.item(py, index as usize)?.into_bound(py).into_any());
        }
        Err(crate::errors::builtin_message::<PyTypeError>(
            py,
            "Columns indexes must be integers, string keys or slices",
        ))
    }
}
macro_rules! attributes {
    ($(($name:ident, $attr:ident, $doc:literal)),* $(,)?) => {
        #[pymethods]
        impl ColumnInfo {
            fn __reduce__(&self, py: Python<'_>) -> PyResult<()> {
                crate::py_util::no_pickle(py, "ColumnInfo objects cannot be pickled")
            }

            fn __reduce_ex__(&self, py: Python<'_>, _protocol: &Bound<'_, PyAny>) -> PyResult<()> {
                self.__reduce__(py)
            }

            $(#[getter] #[doc=$doc] fn $name<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> { self.snapshot.value(py, self.index, Attr::$attr) })*
            fn __repr__<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyString>> {
                let message = errors::message(py, format_args!("ColumnInfo(index={})", self.index))?;
                PyString::from_bytes(py, message.as_bytes())
            }
        }
    }
}
attributes! {
    (index, Index, "Zero-based original position in this immutable query result."),
    (key, Key, "Unique exact lookup key. First access derives all snapshot keys."),
    (name, Name, "Actual query-visible label including AS; duplicates and empty labels remain."),
    (original_name, OriginalName, "Original source column name, or None when unavailable."),
    (table, Table, "Query-visible source table or alias, or None when unavailable."),
    (original_table, OriginalTable, "Original physical table name, or None when unavailable."),
    (database, Database, "Protocol source schema/database, or None when unavailable."),
    (type_code, TypeCode, "Actual integer MySQL protocol type code, including unknown codes."),
    (type_name, TypeName, "Known protocol type name, or None; this does not reconstruct original DDL."),
    (column_length, ColumnLength, "Server-declared display bytes, not actual length, characters or storage size."),
    (precision, Precision, "Reliable Decimal precision, or None; integer display width is not precision."),
    (scale, Scale, "Applicable numeric fractional digits, or None for unknown/special markers."),
    (is_unsigned, Unsigned, "Whether the actual unsigned flag applies to this numeric type."),
    (is_zerofill, Zerofill, "Whether the actual legacy zero-fill flag applies to this numeric type."),
    (fractional_seconds_precision, FractionalSeconds, "Declared temporal fractional digits 0-6, or None."),
    (collation_id, CollationId, "Complete actual protocol character_set/collation ID, including unknown IDs."),
    (collation_name, CollationName, "Catalog collation name for the actual ID, or None when unrecognized."),
    (charset_name, CharsetName, "Catalog charset for the actual collation, or None when unrecognized."),
    (is_binary_string, BinaryString, "Whether a string family uses binary encoding; textual _bin collations stay text."),
    (is_enum, Enum, "Whether actual type/flags report ENUM; values need not be single characters."),
    (is_set, Set, "Whether actual type/flags report SET; schema members are not queried."),
    (is_nullable, Nullable, "Inverse of actual NOT_NULL_FLAG; no value scan is performed."),
    (is_auto_increment, AutoIncrement, "Whether the actual protocol reports AUTO_INCREMENT_FLAG."),
    (is_primary_key_part, PrimaryKey, "Whether the protocol reports primary-key membership."),
    (is_unique_key_part, UniqueKey, "Reported unique-index membership; this column alone need not be unique."),
    (is_non_unique_key_part, NonUniqueKey, "Whether the protocol reports ordinary-index membership."),
    (flags, Flags, "Actual raw MySQL flag bits without inferred schema information."),
    (decimals, Decimals, "Actual raw decimals/fractional-second byte, including special markers."),
    (catalog, Catalog, "Actual validated protocol catalog, def."),
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlaero_core::memory::Pool;
    use sqlaero_core::protocol::CapabilityFlags;
    use sqlaero_core::result::text::{Receiver, Response};

    const LIMIT: usize = 65536;

    fn fixture(py: Python<'_>, scope: &Arc<Scope>) -> PyResult<Arc<Snapshot>> {
        let mut receiver = Receiver::new(
            CapabilityFlags::CLIENT_PROTOCOL_41 | CapabilityFlags::CLIENT_DEPRECATE_EOF,
            Arc::clone(scope),
            false,
        )
        .unwrap();
        receiver.push(&[2]).unwrap();
        for value in [256_u16, 514] {
            let mut field = b"\x03def\x00\x00\x00\x01v\x01v\x0c".to_vec();
            field.extend_from_slice(&value.to_le_bytes());
            field.extend_from_slice(&u32::from(value).to_le_bytes());
            field.push(3);
            field.extend_from_slice(&value.to_le_bytes());
            field.extend_from_slice(&[0, 0, 0]);
            receiver.push(&field).unwrap();
        }
        let Some(Response::Rows(result)) = receiver.push(b"\xfe\x00\x00\x02\x00\x00\x00").unwrap()
        else {
            return Err(internal(py, "missing test metadata"));
        };
        Snapshot::new(py, Some(result.rows.columns), OutputCodec::utf8(), true)
    }

    fn assert_limit(py: Python<'_>, error: PyErr) -> PyResult<()> {
        assert_eq!(
            error.value(py).getattr("code")?.extract::<u32>()?,
            ClientErrorCode::ResourceLimit as u32
        );
        Ok(())
    }

    #[test]
    fn iterator_retries_the_same_column_after_allocation_failure() -> PyResult<()> {
        Python::initialize();
        Python::attach(|py| {
            let scope = Scope::new(Pool::new(LIMIT), LIMIT).unwrap();
            let columns = crate::py_util::bound_new(py, Columns::new(fixture(py, &scope)?))?;
            let iterator = Columns::__iter__(&columns)?;
            let locals = crate::py_util::dict_new(py)?;
            locals.set_item("iterator", &iterator)?;
            py.run(
                c"
import _testcapi
start, stop = _testcapi.set_nomemory, _testcapi.remove_mem_hooks
advance = iterator.__next__
failure = None
start(0, 1)
try:
    advance()
except BaseException as exc:
    failure = type(exc)
finally:
    stop()
assert failure is MemoryError, failure
assert next(iterator).index == 0
",
                Some(&locals),
                None,
            )?;
            Ok(())
        })
    }

    #[test]
    fn immortal_scalar_reads_need_no_result_quota() -> PyResult<()> {
        Python::initialize();
        Python::attach(|py| {
            let scope = Scope::new(Pool::new(LIMIT), LIMIT).unwrap();
            let snapshot = fixture(py, &scope)?;
            let exhausted = scope.charge(LIMIT - scope.used()).unwrap();
            for attr in [
                Attr::Index,
                Attr::TypeCode,
                Attr::ColumnLength,
                Attr::Precision,
                Attr::Scale,
                Attr::Unsigned,
                Attr::Zerofill,
                Attr::FractionalSeconds,
                Attr::CollationId,
                Attr::BinaryString,
                Attr::Enum,
                Attr::Set,
                Attr::Nullable,
                Attr::AutoIncrement,
                Attr::PrimaryKey,
                Attr::UniqueKey,
                Attr::NonUniqueKey,
                Attr::Flags,
                Attr::Decimals,
                Attr::Table,
                Attr::Database,
            ] {
                snapshot.value(py, 0, attr)?;
            }
            assert!(
                snapshot
                    .integer(py, 0, Attr::Precision, 256)?
                    .is(snapshot.integer(py, 0, Attr::Precision, 256)?)
            );
            assert_eq!(scope.used(), LIMIT);
            assert_limit(py, snapshot.value(py, 0, Attr::Name).unwrap_err())?;
            drop(exhausted);
            let name = snapshot.value(py, 0, Attr::Name)?;
            assert!(name.is(snapshot.value(py, 0, Attr::Name)?));
            Ok(())
        })
    }

    #[test]
    fn large_integer_cache_retries_and_returns_quota() -> PyResult<()> {
        Python::initialize();
        let pool = Pool::new(LIMIT);
        Python::attach(|py| -> PyResult<()> {
            let scope = Scope::new(Arc::clone(&pool), LIMIT).unwrap();
            let empty = scope.used();
            let snapshot = fixture(py, &scope)?;
            let before = scope.used();
            let exhausted = scope.charge(LIMIT - before).unwrap();
            for attr in [Attr::Flags, Attr::ColumnLength, Attr::CollationId] {
                assert_limit(py, snapshot.value(py, 1, attr).unwrap_err())?;
            }
            // The core bounds actual DECIMAL precision at 65. Exercise the
            // same dispatch explicitly for a hypothetical wider precision.
            assert_limit(
                py,
                snapshot.integer(py, 1, Attr::Precision, 257).unwrap_err(),
            )?;
            drop(exhausted);
            assert_eq!(scope.used(), before);
            let flags = snapshot.value(py, 1, Attr::Flags)?;
            assert_eq!(flags.extract::<u16>()?, 514);
            let precision = snapshot.integer(py, 1, Attr::Precision, 257)?;
            assert!(scope.used() > before);
            let exhausted = scope.charge(LIMIT - scope.used()).unwrap();
            assert!(flags.is(snapshot.value(py, 1, Attr::Flags)?));
            assert!(precision.is(snapshot.integer(py, 1, Attr::Precision, 257)?));
            drop(exhausted);
            drop(snapshot);
            assert_eq!(scope.used(), empty);
            Ok(())
        })?;
        assert_eq!(pool.used(), 0);
        Ok(())
    }

    #[test]
    fn failed_resize_preserves_all_live_entries() -> PyResult<()> {
        Python::initialize();
        Python::attach(|py| {
            let scope = Scope::new(Pool::new(LIMIT), LIMIT).unwrap();
            let before = scope.used();
            let cache = Cache::new();
            let read = |index| {
                cache.get_or_init(py, Some(&scope), index, Arc::clone, || Ok(Arc::new(index)))
            };
            let first = read(0)?;
            for index in 1..6 {
                read(index)?;
            }
            let used = scope.used();
            let exhausted = scope.charge(LIMIT - used).unwrap();
            assert_limit(py, read(6).unwrap_err())?;
            assert!(Arc::ptr_eq(&first, &read(0)?));
            drop(exhausted);
            assert_eq!(scope.used(), used);
            let retried = read(6)?;
            assert!(Arc::ptr_eq(&retried, &read(6)?));
            assert!(Arc::ptr_eq(&first, &read(0)?));
            drop(cache);
            assert_eq!(scope.used(), before);
            Ok(())
        })
    }
}
