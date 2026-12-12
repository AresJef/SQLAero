//! Serialize Python input as a UTF-8 JSON document.

use input::dict::DictEntry;
use input::primitive::{self, Source};
use input::record::RecordCache;
use input::sequence::{Kind, RangeSource, Sequence};

mod keys;
mod output;
mod source;
pub(crate) mod wrapper;
use crate::control::Checkpoint;
use crate::{config, errors, input};
use input::{ScalarTypes, integer};
pub(crate) use output::Utf8Sink;
use output::{Output, OutputError};
use pyo3::exceptions::{PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyBytes, PyString};
use sqlaero_core::json::{Error, Options, scalar_token};
use sqlaero_transcode::diagnostic::{Coordinate, Path};
use sqlaero_transcode::number::{FloatBuffer, IntegerBuffer};
use sqlaero_transcode::value::{Consumer, ScalarRef};
pub(crate) use wrapper::{Json, option};

fn cycle_error(py: Python<'_>) -> PyErr {
    errors::builtin_message::<PyValueError>(py, "JSON input contains a true cycle")
}

fn failure(py: Python<'_>, error: Error) -> PyErr {
    output::json_error(py, error)
}

fn output_failure<S: Utf8Sink>(py: Python<'_>, error: impl Into<OutputError<S::Error>>) -> PyErr {
    error.into().python::<S>(py)
}

struct Serialize<'a, S: Utf8Sink> {
    types: &'a ScalarTypes,
    options: Options,
    budget: &'a dyn Checkpoint,
    writer: Output<'a, S>,
    active: Vec<usize>,
    records: RecordCache<'a>,
    failure_located: bool,
    nodes: usize,
}

impl<S: Utf8Sink> Serialize<'_, S> {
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
                    .map_err(|error| output_failure::<S>(py, error)),
                Source::Text(source) => input::unicode::write(
                    source,
                    &mut self.writer,
                    &self.options,
                    Some(self.budget),
                    "utf-8",
                    |error, _, _| output_failure::<S>(py, error),
                ),
                Source::WideInteger { value, overflow } => {
                    let streamed = integer::write_wide(
                        value,
                        overflow,
                        &mut self.writer,
                        &self.options,
                        Some(self.budget),
                        |error| output_failure::<S>(py, error),
                    )?;
                    if streamed {
                        crate::control::check(py, self.budget)?;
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
        // required protocol.
        if input::transparent::contains(
            py,
            &self.active,
            value.as_ptr() as usize,
            Some(self.budget),
        )? {
            return Err(cycle_error(py));
        }
        if self.typed(value, path)? {
            return Ok(());
        }
        if let Some(source) =
            input::scalar_source::read(self.types, value, true, Some(self.budget))?
        {
            use input::scalar_source::Source;
            let native = match source {
                Source::Native(value) => value,
                Source::Decimal(value) => {
                    return self
                        .types
                        .decimal()
                        .read(value, Some(self.budget), |source| {
                            input::decimal::consume(
                                py,
                                source,
                                &mut self.writer,
                                &self.options,
                                Some(self.budget),
                                |error| output_failure::<S>(py, error),
                            )
                        });
                }
                Source::StructTime(value) => return self.struct_time(value, path),
            };
            return self
                .writer
                .write(native, &self.options)
                .map_err(|error| output_failure::<S>(py, error));
        }
        if let Some(source) = self.types.transparent(
            value,
            self.budget,
            crate::input::transparent::UnwrapPolicy {
                stop_at_sequence: true,
                provider_source_precedes_enum: true,
                unwrap_numpy_object: false,
            },
        )? {
            if source.intersects(&self.active, Some(self.budget))? {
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
                source.for_each_identity(Some(self.budget), |identity| self.active.push(identity))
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
        if kind != Kind::Range
            && input::transparent::contains(py, &self.active, identity, Some(self.budget))?
        {
            return Err(cycle_error(py));
        }
        self.active
            .try_reserve(1)
            .map_err(|_| errors::memory_error(py))?;
        self.active.push(identity);
        let record = if kind == Kind::Tuple {
            input::record::names(value, Some(self.budget), &mut self.records)?
        } else {
            None
        };
        let object = kind == Kind::Dict || record.is_some();
        if object {
            self.writer.object_start()
        } else {
            self.writer.array_start()
        }
        .map_err(|error| output_failure::<S>(py, error))?;
        let (dict_items, sequence) = if kind == Kind::Dict {
            let items = input::dict::visit_entries(
                value,
                Some(self.budget),
                keys::Names::new,
                |names, index, entry| {
                    let result = entry.and_then(
                        |DictEntry {
                             key,
                             value: current,
                             exact_str_key,
                         }| {
                            let name = keys::EmittedKey::read(
                                key,
                                exact_str_key,
                                self.types,
                                Some(self.budget),
                            )?;
                            self.object_entry(names, index, name, current, path)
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
            let mut sequence = if kind == Kind::Range {
                match RangeSource::prepare(
                    value,
                    &self.active[..self.active.len() - 1],
                    Some(self.budget),
                    cycle_error,
                )? {
                    RangeSource::Native(integers) => {
                        self.range_chunk(py, integers, path)?;
                        self.writer
                            .array_end()
                            .map_err(|error| output_failure::<S>(py, error))?;
                        self.active.pop();
                        return Ok(());
                    }
                    RangeSource::Iterated(items) => Sequence::Iterator(items),
                }
            } else {
                self.types
                    .sequences
                    .prepare(value, kind, Some(self.budget))?
            };
            let length = sequence.len();
            let mut object_keys = record.as_ref().map(|_| keys::Names::new(length));
            let start = if length > 1
                && let Sequence::List(list) = &sequence
            {
                let mut other = None;
                let start = input::sequence::visit_compact_list_prefix(
                    list,
                    length,
                    Some(self.budget),
                    |value| {
                        self.writer
                            .signed(value)
                            .map_err(|error| output_failure::<S>(py, error))
                    },
                    |value| other = Some(value),
                )
                .map_err(|(index, error)| {
                    self.locate(py, &error, &path.child(Coordinate::Index(index)));
                    error
                })?;
                if let Some(value) = other {
                    self.value_at(&value, &path.child(Coordinate::Index(start - 1)))?;
                }
                start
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
                        crate::control::check(py, self.budget)?;
                    }
                    let current = sequence.item(index, Some(self.budget))?;
                    if let (Some(record), Some(names)) = (&record, &mut object_keys) {
                        let key = record.get(index)?;
                        let name = keys::EmittedKey::read(
                            &key,
                            key.cast_exact::<PyString>().ok(),
                            self.types,
                            Some(self.budget),
                        )?;
                        self.object_entry(names, index, name, &current, path)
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
        .map_err(|error| output_failure::<S>(py, error))?;
        self.active.pop();
        // Release the final acquired value only after finishing its container.
        drop(sequence);
        drop(dict_items);
        Ok(())
    }

    #[inline]
    fn object_entry<'py>(
        &mut self,
        names: &mut keys::Names<keys::EmittedKey<'py>>,
        index: usize,
        key: keys::EmittedKey<'py>,
        source_value: &Bound<'_, PyAny>,
        path: &Path<'_>,
    ) -> PyResult<()> {
        let py = source_value.py();
        let name = key.as_str()?;
        let Some(key_slot) = names.slot(py, name, Some(self.budget))? else {
            return self.object_value(index, name, source_value, path);
        };
        if key_slot
            .contains(|previous| keys::same(py, previous.as_str()?, name, Some(self.budget)))?
        {
            return Err(errors::builtin_format::<PyValueError>(
                py,
                format_args!("JSON object keys collide after normalization at entry {index}"),
            ));
        }
        self.object_value(index, name, source_value, path)?;
        key_slot.keep(py, key)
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
            crate::control::bytes(py, Some(self.budget), name.len())?;
            self.writer
                .key(name)
                .map_err(|error| output_failure::<S>(py, error))?;
        } else {
            self.write_key_fragments(py, name)?;
        }
        let child = path.child(Coordinate::Field {
            name,
            ordinal: index,
        });
        self.value_at(source_value, &child)
    }

    fn write_key_fragments(&mut self, py: Python<'_>, name: &str) -> PyResult<()> {
        self.writer
            .key_start(name.len())
            .map_err(|error| output_failure::<S>(py, error))?;
        input::unicode::native_fragments(py, name, Some(self.budget), |_, text| {
            self.writer
                .text_fragment(text, &self.options)
                .map_err(|error| output_failure::<S>(py, error))
        })?;
        self.writer
            .text_end(&self.options)
            .map_err(|error| output_failure::<S>(py, error))
    }

    fn struct_time(
        &mut self,
        source: &Bound<'_, pyo3::types::PyTuple>,
        path: &Path<'_>,
    ) -> PyResult<()> {
        let py = source.py();
        let identity = source.as_ptr() as usize;
        if input::transparent::contains(py, &self.active, identity, Some(self.budget))? {
            return Err(cycle_error(py));
        }
        self.active
            .try_reserve(1)
            .map_err(|_| errors::memory_error(py))?;
        self.active.push(identity);
        self.writer
            .object_start()
            .map_err(|error| output_failure::<S>(py, error))?;
        for (index, name) in input::standard::STRUCT_FIELDS.iter().enumerate() {
            self.writer
                .key(name)
                .map_err(|error| output_failure::<S>(py, error))?;
            let child = path.child(Coordinate::Field {
                name,
                ordinal: index,
            });
            let value = input::standard::struct_field(source, index)?;
            self.value_at(&value, &child)?;
        }
        self.writer
            .object_end()
            .map_err(|error| output_failure::<S>(py, error))?;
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
    crate::control::checkpoint(value.py(), Some(budget))?;
    serialize_checked(
        value,
        types,
        Options { allow_nan },
        budget,
        Output::buffered(),
    )
}

#[inline(never)]
fn serialize_checked<'a, S: Utf8Sink>(
    value: &Bound<'a, PyAny>,
    types: &'a ScalarTypes,
    options: Options,
    budget: &'a dyn Checkpoint,
    writer: Output<'a, S>,
) -> PyResult<String> {
    let py = value.py();
    let mut state = Serialize {
        types,
        options,
        budget,
        writer,
        active: Vec::new(),
        records: RecordCache::new(py),
        failure_located: false,
        nodes: 0,
    };
    let root = Path::root("data");
    state.value_at(value, &root)?;
    if let Err(error) = crate::control::checkpoint(py, Some(budget)) {
        state.locate(py, &error, &root);
        return Err(error);
    }
    state
        .writer
        .finish()
        .map_err(|error| at_root(py, output_failure::<S>(py, error)))
}

#[cold]
fn at_root(py: Python<'_>, error: PyErr) -> PyErr {
    let root = Path::root("data");
    errors::note_format(py, &error, format_args!("while serializing JSON at {root}"));
    error
}

/// Stream a complete document as bounded UTF-8 fragments.
#[inline]
pub(crate) fn serialize_stream<S: Utf8Sink>(
    value: &Bound<'_, PyAny>,
    types: &ScalarTypes,
    allow_nan: bool,
    budget: &dyn Checkpoint,
    sink: &mut S,
) -> PyResult<()> {
    let py = value.py();
    crate::control::checkpoint(py, Some(budget))?;
    let options = Options { allow_nan };
    let Some(Source::Native(scalar)) =
        primitive::read(value).map_err(|error| at_root(py, error))?
    else {
        return serialize_stream_checked(value, types, options, budget, sink);
    };
    if matches!(scalar, ScalarRef::Bytes(_)) {
        return serialize_stream_checked(value, types, options, budget, sink);
    }

    let mut integers = IntegerBuffer::new();
    let mut floats = FloatBuffer::new();
    let Some(token) = scalar_token(scalar, options, &mut integers, &mut floats)
        .map_err(|error| at_root(py, failure(py, error)))?
    else {
        return serialize_stream_checked(value, types, options, budget, sink);
    };
    crate::control::checkpoint(py, Some(budget)).map_err(|error| at_root(py, error))?;
    sink.write_fragment(token)
        .map_err(|error| at_root(py, S::into_python_error(py, error)))
}

#[inline(never)]
fn serialize_stream_checked<S: Utf8Sink>(
    value: &Bound<'_, PyAny>,
    types: &ScalarTypes,
    options: Options,
    budget: &dyn Checkpoint,
    sink: &mut S,
) -> PyResult<()> {
    serialize_checked(value, types, options, budget, Output::streaming(sink)).map(|_| ())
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
