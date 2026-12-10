//! Serialize Python input as a UTF-8 JSON document or one MySQL text value.

use input::dict::{DictEntry, DictFacts};
use input::primitive::{self, Source};
use input::record::RecordCache;
use input::sequence::{Kind, Sequence};

mod keys;
mod output;
mod source;
use crate::control::Checkpoint;
use crate::{config, errors, input};
use input::cell::NativeFailure;
use input::json_wrapper::{Json, option};
use input::{ScalarTypes, integer};
use output::Output;
use pyo3::exceptions::{PyTypeError, PyValueError};
use pyo3::prelude::*;
#[cfg(Py_GIL_DISABLED)]
use pyo3::types::PyListMethods;
#[cfg(not(Py_GIL_DISABLED))]
use pyo3::types::{PyBool, PyBoolMethods};
use pyo3::types::{PyBytes, PyFloat, PyFloatMethods, PyInt, PyList};
use sqlaero_core::bind::Context;
use sqlaero_core::bind::value::{TextSink, ValueError};
use sqlaero_core::json::{Error, Options};
use sqlaero_transcode::diagnostic::{Coordinate, Path};
use sqlaero_transcode::number::FloatBuffer;
use sqlaero_transcode::value::{Consumer, ScalarRef};

fn failure(py: Python<'_>, error: impl Into<NativeFailure>) -> PyErr {
    error.into().python(py)
}

struct Serialize<'a, D: Consumer<Context = Context, Error = ValueError> + ?Sized = TextSink<'a>> {
    types: &'a ScalarTypes,
    options: Options,
    budget: Option<&'a dyn Checkpoint>,
    writer: Output<'a, D>,
    active: Vec<usize>,
    records: RecordCache<'a>,
    failure_located: bool,
    nodes: usize,
}

impl<D: Consumer<Context = Context, Error = ValueError> + ?Sized> Serialize<'_, D> {
    fn locate(&mut self, py: Python<'_>, error: &PyErr, path: &Path<'_>) {
        if !self.failure_located {
            errors::note_format(py, error, format_args!("while serializing JSON at {path}"));
            self.failure_located = true;
        }
    }

    fn value_at(&mut self, value: &Bound<'_, PyAny>, path: &Path<'_>) -> PyResult<()> {
        let result = self.value(value, path);
        if let Err(error) = &result {
            self.locate(value.py(), error, path);
        }
        result
    }

    fn value(&mut self, value: &Bound<'_, PyAny>, path: &Path<'_>) -> PyResult<()> {
        let py = value.py();
        if let Some(source) = primitive::read(value)? {
            return match source {
                Source::Native(value) => self
                    .writer
                    .write(value, &self.options)
                    .map_err(|error| failure(py, error)),
                Source::Text(source) => input::unicode::write(
                    source,
                    &mut self.writer,
                    &self.options,
                    self.budget,
                    "utf-8",
                    |error, _, _| failure(py, error),
                ),
                Source::WideInteger { value, overflow } => {
                    let streamed = integer::write_wide(
                        value,
                        overflow,
                        &mut self.writer,
                        &self.options,
                        self.budget,
                        |error| failure(py, error),
                    )?;
                    if streamed {
                        crate::control::checkpoint(py, self.budget)?;
                    }
                    Ok(())
                }
            };
        }
        // A wrapper cannot be a primitive. Reject it before provider probes
        // while keeping the common primitive path free of wrapper inspection.
        if value.is_exact_instance_of::<Json>() {
            return Err(errors::builtin_message::<PyTypeError>(
                py,
                "JSON wrappers cannot be serialized inside JSON; use wrapped.data explicitly",
            ));
        }
        if let Some(kind) = input::sequence::kind(value, self.types) {
            return self.container(value, kind, path);
        }
        // Reject active source identity before any provider preparation or
        // required protocol, just as on the common MySQL input boundary.
        if input::transparent::contains(py, &self.active, value.as_ptr() as usize, self.budget)? {
            return Err(errors::builtin_message::<PyValueError>(
                py,
                "JSON input contains a true cycle",
            ));
        }
        if self.typed(value, path)? {
            return Ok(());
        }
        if let Some(source) = input::scalar_source::read(self.types, value, true, self.budget)? {
            use input::scalar_source::Source;
            let native = match source {
                Source::Native(value) => value,
                Source::Decimal(value) => {
                    return self.types.decimal().read(value, self.budget, |source| {
                        input::decimal::consume(
                            py,
                            source,
                            &mut self.writer,
                            &self.options,
                            self.budget,
                            |error| failure(py, error),
                        )
                    });
                }
                Source::StructTime(value) => return self.struct_time(value, path),
                Source::Json(_) => {
                    return Err(errors::builtin_message::<PyTypeError>(
                        py,
                        "nested JSON wrappers are not supported",
                    ));
                }
            };
            return self
                .writer
                .write(native, &self.options)
                .map_err(|error| failure(py, error));
        }
        if let Some(source) = self.types.transparent(value, self.budget)? {
            if source.intersects(&self.active, self.budget)? {
                return Err(errors::builtin_message::<PyValueError>(
                    py,
                    "transparent JSON source contains a true cycle",
                ));
            }
            let previous = self.active.len();
            self.active
                .try_reserve(source.len())
                .map_err(|_| errors::memory_error(py))?;
            if let Err(error) =
                source.for_each_identity(self.budget, |identity| self.active.push(identity))
            {
                self.active.truncate(previous);
                return Err(error);
            }
            let result = self.value_at(source.payload(), path);
            self.active.truncate(previous);
            return result;
        }
        let detail = self.types.diagnostic(value)?;
        Err(errors::builtin_format::<PyTypeError>(
            py,
            format_args!("unsupported JSON input: {detail}"),
        ))
    }

    fn container(&mut self, value: &Bound<'_, PyAny>, kind: Kind, path: &Path<'_>) -> PyResult<()> {
        let py = value.py();
        let identity = value.as_ptr() as usize;
        if input::transparent::contains(py, &self.active, identity, self.budget)? {
            return Err(errors::builtin_message::<PyValueError>(
                py,
                "JSON input contains a true cycle",
            ));
        }
        self.active
            .try_reserve(1)
            .map_err(|_| errors::memory_error(py))?;
        self.active.push(identity);
        let record = if kind == Kind::Tuple {
            input::record::names(value, self.budget, &mut self.records)?
        } else {
            None
        };
        let object = kind == Kind::Dict || record.is_some();
        if object {
            self.writer.object_start()
        } else {
            self.writer.array_start()
        }
        .map_err(|error| failure(py, error))?;
        let (dict_items, sequence) = if kind == Kind::Dict {
            let items = input::dict::visit_entries(
                value,
                self.budget,
                |DictFacts { len, exact_dict }| keys::DictNames::new(value, len, exact_dict),
                |names, index, entry| {
                    let result = entry.and_then(
                        |DictEntry {
                             key,
                             value,
                             exact_str_key,
                         }| {
                            let names = names.as_mut().map_err(|error| error.clone_ref(py))?;
                            let name = keys::read(&key, self.types, self.budget)?;
                            if names.has_unique_key() {
                                return self.object_value(index, &name, &value, path);
                            }
                            if exact_str_key && let Some(slot) = names.remember_exact(index, &key) {
                                self.object_value(index, &name, &value, path)?;
                                *slot = Some(name);
                                return Ok(());
                            }
                            let names = names.normalized(py, self.budget)?;
                            self.object_entry(names, index, name, &value, path)
                        },
                    );
                    if let Err(error) = &result {
                        self.locate(py, error, &path.child(Coordinate::Key(index)));
                    }
                    result
                },
            )?;
            (Some(items), None)
        } else {
            let mut sequence = self.types.sequences.prepare(value, kind, self.budget)?;
            let length = sequence.len();
            let mut object_keys = record.as_ref().map(|_| keys::Names::new(length));
            let start = if length > 1
                && let Sequence::List(list) = &sequence
            {
                self.compact_list_prefix(list, length, path)?
            } else {
                0
            };
            for index in start..length {
                let entry = path.child(if object {
                    Coordinate::Key(index)
                } else {
                    Coordinate::Index(index)
                });
                let result = (|| {
                    if index.is_multiple_of(256) {
                        crate::control::checkpoint(py, self.budget)?;
                    }
                    let current = sequence.item(index, self.budget)?;
                    if let (Some(record), Some(names)) = (&record, &mut object_keys) {
                        let key = keys::read(&record.get(index)?, self.types, self.budget)?;
                        self.object_entry(names, index, key, &current, path)
                    } else {
                        self.value_at(&current, &entry)
                    }
                })();
                if let Err(error) = result {
                    self.locate(py, &error, &entry);
                    return Err(error);
                }
            }
            if let Sequence::Iterator(items) = &sequence {
                items.check_length().inspect_err(|error| {
                    self.locate(py, error, &path.child(Coordinate::Index(length)));
                })?;
            }
            (None, Some(sequence))
        };
        if object {
            self.writer.object_end()
        } else {
            self.writer.array_end()
        }
        .map_err(|error| failure(py, error))?;
        self.active.pop();
        // Release the final acquired value only after finishing its container.
        drop(sequence);
        drop(dict_items);
        Ok(())
    }

    fn compact_list_prefix(
        &mut self,
        list: &Bound<'_, PyList>,
        length: usize,
        path: &Path<'_>,
    ) -> PyResult<usize> {
        let py = list.py();
        for index in 0..length {
            let result = (|| {
                if index.is_multiple_of(256) {
                    crate::control::checkpoint(py, self.budget)?;
                }
                // SAFETY: the attached GIL build protects the checked live
                // list slot. Only callback-free work happens before we finish
                // reading an exact int or promote the item to an owned Bound.
                #[cfg(not(Py_GIL_DISABLED))]
                let item = unsafe {
                    let ptr = pyo3::ffi::PyList_GetItem(list.as_ptr(), index as isize);
                    if ptr.is_null() {
                        return Err(PyErr::fetch(py));
                    }
                    pyo3::Borrowed::from_ptr(py, ptr)
                };
                // The checked owning read keeps the live slot safe even if
                // another thread replaces it after acquisition.
                #[cfg(Py_GIL_DISABLED)]
                let held = list.get_item(index)?;
                #[cfg(Py_GIL_DISABLED)]
                let item = held.as_borrowed();
                if item.is_exact_instance_of::<PyInt>()
                    && let Some(Source::Native(ScalarRef::Signed(value))) = primitive::read(&item)?
                {
                    self.writer
                        .signed(value)
                        .map_err(|error| failure(py, error))?;
                    return Ok(true);
                }
                #[cfg(not(Py_GIL_DISABLED))]
                let held = item.to_owned();
                self.value_at(&held, &path.child(Coordinate::Index(index)))?;
                Ok(false)
            })();
            match result {
                Ok(true) => (),
                Ok(false) => return Ok(index + 1),
                Err(error) => {
                    self.locate(py, &error, &path.child(Coordinate::Index(index)));
                    return Err(error);
                }
            }
        }
        Ok(length)
    }

    fn object_entry(
        &mut self,
        names: &mut keys::Names,
        index: usize,
        name: String,
        source_value: &Bound<'_, PyAny>,
        path: &Path<'_>,
    ) -> PyResult<()> {
        let py = source_value.py();
        let key_slot = names.slot(py, &name, self.budget)?;
        if key_slot.contains(py, &name, self.budget)? {
            return Err(errors::builtin_format::<PyValueError>(
                py,
                format_args!("JSON object keys collide after normalization at entry {index}"),
            ));
        }
        self.object_value(index, &name, source_value, path)?;
        key_slot.keep(py, name)
    }

    fn object_value(
        &mut self,
        index: usize,
        name: &str,
        source_value: &Bound<'_, PyAny>,
        path: &Path<'_>,
    ) -> PyResult<()> {
        let py = source_value.py();
        if name.len() <= crate::control::WORK_BYTES {
            crate::control::bytes(py, self.budget, name.len())?;
            self.writer.key(name).map_err(|error| failure(py, error))?;
        } else {
            self.writer
                .key_start(name.len())
                .map_err(|error| failure(py, error))?;
            input::unicode::native_fragments(py, name, self.budget, |_, text| {
                self.writer
                    .text_fragment(text, &self.options)
                    .map_err(|error| failure(py, error))
            })?;
            self.writer
                .text_end(&self.options)
                .map_err(|error| failure(py, error))?;
        }
        let child = path.child(Coordinate::Field {
            name,
            ordinal: index,
        });
        self.value_at(source_value, &child)
    }

    fn struct_time(
        &mut self,
        source: &Bound<'_, pyo3::types::PyTuple>,
        path: &Path<'_>,
    ) -> PyResult<()> {
        let py = source.py();
        let identity = source.as_ptr() as usize;
        if input::transparent::contains(py, &self.active, identity, self.budget)? {
            return Err(errors::builtin_message::<PyValueError>(
                py,
                "JSON input contains a true cycle",
            ));
        }
        self.active
            .try_reserve(1)
            .map_err(|_| errors::memory_error(py))?;
        self.active.push(identity);
        self.writer
            .object_start()
            .map_err(|error| failure(py, error))?;
        for (index, name) in input::standard::STRUCT_FIELDS.iter().enumerate() {
            self.writer
                .key_start(name.len())
                .map_err(|error| failure(py, error))?;
            self.writer
                .text_fragment(name, &self.options)
                .map_err(|error| failure(py, error))?;
            self.writer
                .text_end(&self.options)
                .map_err(|error| failure(py, error))?;
            let child = path.child(Coordinate::Field {
                name,
                ordinal: index,
            });
            let value = input::standard::struct_field(source, index)?;
            self.value_at(&value, &child)?;
        }
        self.writer
            .object_end()
            .map_err(|error| failure(py, error))?;
        self.active.pop();
        Ok(())
    }
}

pub(crate) fn serialize(
    value: &Bound<'_, PyAny>,
    types: &ScalarTypes,
    allow_nan: bool,
    budget: Option<&dyn Checkpoint>,
) -> PyResult<String> {
    let local = crate::control::Control::unlimited();
    let budget = budget.unwrap_or(&local as &dyn Checkpoint);
    serialize_into(
        value,
        types,
        allow_nan,
        budget,
        Output::<TextSink<'_>>::buffered(),
    )
}

fn serialize_into<'a, D: Consumer<Context = Context, Error = ValueError> + ?Sized>(
    value: &Bound<'a, PyAny>,
    types: &'a ScalarTypes,
    allow_nan: bool,
    budget: &'a dyn Checkpoint,
    writer: Output<'a, D>,
) -> PyResult<String> {
    let py = value.py();
    let budget = Some(budget);
    crate::control::checkpoint(py, budget)?;
    let mut state = Serialize {
        types,
        options: Options { allow_nan },
        budget,
        writer,
        active: Vec::new(),
        records: RecordCache::new(py),
        failure_located: false,
        nodes: 0,
    };
    let root = Path::root("data");
    state.value_at(value, &root)?;
    if let Err(error) = crate::control::checkpoint(py, budget) {
        state.locate(py, &error, &root);
        return Err(error);
    }
    state.writer.finish().map_err(|error| {
        let error = failure(py, error);
        errors::note_format(py, &error, format_args!("while serializing JSON at {root}"));
        error
    })
}

enum ScalarFragment {
    #[cfg(not(Py_GIL_DISABLED))]
    Literal(&'static str),
    FiniteFloat(f64),
}

#[inline(never)]
fn stream_scalar_fragment<D: Consumer<Context = Context, Error = ValueError> + ?Sized>(
    py: Python<'_>,
    fragment: ScalarFragment,
    output: &mut D,
    context: &Context,
    budget: &dyn Checkpoint,
) -> PyResult<()> {
    crate::control::check(py, budget)?;
    let root = Path::root("data");
    let at_root = |error: PyErr| {
        errors::note_format(py, &error, format_args!("while serializing JSON at {root}"));
        error
    };
    let mut buffer;
    let text = match fragment {
        #[cfg(not(Py_GIL_DISABLED))]
        ScalarFragment::Literal(text) => text,
        ScalarFragment::FiniteFloat(value) => {
            buffer = FloatBuffer::new();
            buffer
                .format(value)
                .ok_or_else(|| at_root(failure(py, Error::NonFinite)))?
        }
    };
    crate::control::check(py, budget).map_err(at_root)?;
    output
        .text_fragment(text, context)
        .map_err(|error| at_root(failure(py, NativeFailure::Mysql(error))))
}

/// Serialize one lazy wrapper as text, never as source SQL or binary input.
#[inline(never)]
pub(crate) fn mysql<D: Consumer<Context = Context, Error = ValueError> + ?Sized>(
    value: &Bound<'_, Json>,
    types: &ScalarTypes,
    output: &mut D,
    context: &Context,
    budget: Option<&dyn Checkpoint>,
    text_output: bool,
) -> PyResult<()> {
    let py = value.py();
    let (data, allow_nan) = {
        let value = value.try_borrow()?;
        (value.data(py), value.allow_nan())
    };
    if context.codec.name() == "utf8mb4" && text_output {
        let local = crate::control::Control::unlimited();
        let budget = budget.unwrap_or(&local as &dyn Checkpoint);
        output
            .text_start(None, context)
            .map_err(|error| failure(py, NativeFailure::Mysql(error)))?;
        let data = data.bind(py);
        let exact_float = || data.cast_exact::<PyFloat>().ok().map(PyFloatMethods::value);
        #[cfg(Py_GIL_DISABLED)]
        let fragment = exact_float()
            .filter(|value| value.is_finite())
            .map(ScalarFragment::FiniteFloat);
        #[cfg(not(Py_GIL_DISABLED))]
        let fragment = if data.is_none() {
            Some(ScalarFragment::Literal("null"))
        } else if let Ok(value) = data.cast_exact::<PyBool>() {
            Some(ScalarFragment::Literal(if value.is_true() {
                "true"
            } else {
                "false"
            }))
        } else {
            exact_float().and_then(|value| {
                if value.is_finite() {
                    Some(ScalarFragment::FiniteFloat(value))
                } else {
                    allow_nan.then_some(ScalarFragment::Literal("null"))
                }
            })
        };
        if let Some(fragment) = fragment {
            // Emit a complete token with the same root checks and SQL writer.
            // The configured strict error still comes from the JSON writer.
            stream_scalar_fragment(py, fragment, output, context, budget)?;
        } else {
            serialize_into(
                data,
                types,
                allow_nan,
                budget,
                Output::streaming(output, context),
            )?;
        }
        crate::control::checkpoint(py, Some(budget))?;
        return output
            .text_end(context)
            .map_err(|error| failure(py, NativeFailure::Mysql(error)));
    }
    let text = serialize(data.bind(py), types, allow_nan, budget)?;
    // A native String is valid UTF-8 by construction. No whole-document scan
    // or Python JSON str/bytes is introduced before the target encodes it.
    input::unicode::text_utf8(py, &text, output, context, budget)
}

/// Return one complete compact UTF-8 JSON document as built-in bytes.
///
/// No Connection, SQL mode, SQL timeout or MySQL packet quota is consulted.
/// allow_nan is a keyword-only exact bool: True maps nonfinite float/Decimal
/// to null; False raises ValueError. Real missing values remain null. Pass
/// wrapped.data rather than JSON wrappers. Subclasses use actual base storage.
///
/// Decimal uses representation-preserving strings; temporal precision and
/// array/object/table structure follow the documented target policy.
/// Unsupported types raise TypeError; cycles, excessive output nesting and
/// colliding keys raise ValueError; actual surrogate codepoints raise
/// UnicodeEncodeError. Original source/signal exceptions propagate unchanged.
/// No partial document is returned.
///
/// Keep mutable/provider storage stable. Native work checks signals
/// cooperatively; necessary public source/ownership calls can be atomic.
/// This does not promise an instant cancellation delay.
#[pyfunction]
#[pyo3(pass_module, signature = (data, *, allow_nan=config::Argument::default()), text_signature = "($module, data, *, allow_nan=True)")]
pub(crate) fn json_dumps<'py>(
    module: &Bound<'py, PyModule>,
    data: &Bound<'py, PyAny>,
    allow_nan: config::Argument<'py>,
) -> PyResult<Bound<'py, PyBytes>> {
    let py = module.py();
    let owner = errors::attribute(module.as_any(), c"_scalar_types")?;
    let types = owner.extract::<PyRef<'_, ScalarTypes>>()?;
    let text = serialize(data, &types, option(allow_nan)?, None)?;
    Ok(crate::py_util::bytes_bounded(py, text.as_bytes(), None)?.cast_into::<PyBytes>()?)
}
