//! Bounded C Data schema preparation at the attached source boundary.
//!
//! Names are separate complete provider facts. No C name or opaque metadata
//! is copied into positional native value types. Only a constant-size scalar
//! format is delegated to Arrow; structural traversal stays under Control.

use crate::control::Checkpoint;
use crate::errors;
use arrow_schema::{DataType, TimeUnit, ffi::FFI_ArrowSchema};
use pyo3::prelude::*;
use smallvec::SmallVec;
use std::ffi::{c_char, c_void};
use std::ptr;
use std::sync::Arc;

/// Own only source schema facts. Compound children stay in their fallibly
/// prepared Vec; they are not bulk-copied into a second immutable field table.
pub(crate) struct Field {
    pub(super) kind: Arc<Type>,
    _flags: i64,
}
pub(crate) enum Type {
    Scalar(DataType),
    Timestamp(TimeUnit, Option<String>),
    Struct(Vec<Field>),
    List(Field),
    LargeList(Field),
    FixedSizeList(Field, i32),
    Dictionary(DataType, Field),
}
#[derive(Clone, Copy)]
pub(crate) enum View<'a> {
    Scalar(&'a DataType),
    Timestamp(&'a TimeUnit, Option<&'a str>),
    Struct(&'a [Field]),
    List(&'a Field),
    LargeList(&'a Field),
    FixedSizeList(&'a Field, &'a i32),
    Dictionary(&'a DataType, &'a Field),
}
impl Field {
    pub(super) fn data_type(&self) -> View<'_> {
        self.kind.view()
    }
}
impl Type {
    pub(super) fn view(&self) -> View<'_> {
        match self {
            Self::Scalar(value) => View::Scalar(value),
            Self::Timestamp(unit, zone) => View::Timestamp(unit, zone.as_deref()),
            Self::Struct(value) => View::Struct(value),
            Self::List(value) => View::List(value),
            Self::LargeList(value) => View::LargeList(value),
            Self::FixedSizeList(value, width) => View::FixedSizeList(value, width),
            Self::Dictionary(key, value) => View::Dictionary(key, value),
        }
    }
}
impl<'a> View<'a> {
    pub(super) fn scalar(self) -> Option<&'a DataType> {
        if let Self::Scalar(value) = self {
            Some(value)
        } else {
            None
        }
    }
    pub(super) fn is_scalar(self, expected: &DataType) -> bool {
        self.scalar().is_some_and(|actual| actual == expected)
    }
}

#[derive(Clone, Copy)]
#[repr(C)]
struct Header {
    format: *const c_char,
    name: *const c_char,
    metadata: *const c_char,
    flags: i64,
    n_children: i64,
    children: *const *const Self,
    dictionary: *const Self,
    release: Option<unsafe extern "C" fn(*mut Self)>,
    private_data: *mut c_void,
}
const _: () = assert!(size_of::<Header>() == size_of::<FFI_ArrowSchema>());
const _: () = assert!(align_of::<Header>() == align_of::<FFI_ArrowSchema>());

pub(super) fn import(
    py: Python<'_>,
    source: &FFI_ArrowSchema,
    logical: &mut super::names::Source<'_>,
    budget: &dyn Checkpoint,
) -> PyResult<Field> {
    // SAFETY: the moved standard CPU export owns this complete public C ABI
    // tree until its release. Only copied headers cross control boundaries.
    let root = unsafe { ptr::from_ref(source).cast::<Header>().read() };
    build(py, root, &mut SmallVec::new(), logical, budget)
}

fn child(py: Python<'_>, node: &Header, index: usize) -> PyResult<Header> {
    // SAFETY: build validated this live header's child count and pointer span.
    let pointer = unsafe { node.children.add(index).read() };
    if pointer.is_null() {
        return Err(super::invalid(
            py,
            "Arrow schema contains a null child pointer",
        ));
    }
    // SAFETY: each child belongs to the live owning root, copied before any
    // signal, deadline or lifecycle check can invoke Python.
    Ok(unsafe { pointer.read() })
}

fn descend(
    py: Python<'_>,
    node: Header,
    edge: super::names::Edge,
    path: &mut SmallVec<[super::names::Edge; 8]>,
    logical: &mut super::names::Source<'_>,
    budget: &dyn Checkpoint,
) -> PyResult<Field> {
    path.try_reserve(1).map_err(|_| errors::memory_error(py))?;
    path.push(edge);
    let result = build(py, node, path, logical, budget);
    path.pop();
    result
}

fn build(
    py: Python<'_>,
    node: Header,
    path: &mut SmallVec<[super::names::Edge; 8]>,
    logical: &mut super::names::Source<'_>,
    budget: &dyn Checkpoint,
) -> PyResult<Field> {
    budget.bytes(py, 8)?;
    if path.len() >= 64 {
        return Err(errors::container_nesting(
            py,
            "Arrow schema exceeds 64 nested container levels",
        ));
    }
    if node.release.is_none() || node.format.is_null() {
        return Err(super::invalid(
            py,
            "Arrow schema is released or has no format",
        ));
    }
    if !node.metadata.is_null() {
        validate_metadata(py, node.metadata, budget)?;
    }
    let (bytes, length) = format(py, node.format, budget)?;
    let format = std::str::from_utf8(&bytes[..length])
        .map_err(|_| super::invalid(py, "Arrow schema format is not valid UTF-8"))?;
    let count = usize::try_from(node.n_children)
        .map_err(|_| super::invalid(py, "Arrow schema has a negative child count"))?;
    if count != 0 && node.children.is_null() {
        return Err(super::invalid(
            py,
            "Arrow schema is missing its child pointer array",
        ));
    }
    if count
        .checked_mul(size_of::<*const Header>())
        .is_none_or(|bytes| bytes > isize::MAX as usize)
    {
        return Err(super::invalid(
            py,
            "Arrow schema child pointer span exceeds the address range",
        ));
    }
    let mut dtype = match format {
        "+s" => {
            let mut fields = Vec::new();
            fields
                .try_reserve_exact(count)
                .map_err(|_| errors::memory_error(py))?;
            for index in 0..count {
                fields.push(descend(
                    py,
                    child(py, &node, index)?,
                    super::names::Edge::Field(index),
                    path,
                    logical,
                    budget,
                )?);
            }
            Type::Struct(fields)
        }
        "+l" | "+L" => {
            if count != 1 {
                return Err(super::invalid(
                    py,
                    "Arrow list schema must have exactly one child",
                ));
            }
            let field = descend(
                py,
                child(py, &node, 0)?,
                super::names::Edge::Value,
                path,
                logical,
                budget,
            )?;
            if format == "+l" {
                Type::List(field)
            } else {
                Type::LargeList(field)
            }
        }
        value if value.starts_with("+w:") => {
            if count != 1 {
                return Err(super::invalid(
                    py,
                    "Arrow fixed list schema must have exactly one child",
                ));
            }
            let width = value[3..]
                .parse::<i32>()
                .map_err(|_| super::invalid(py, "Arrow fixed list schema has an invalid width"))?;
            Type::FixedSizeList(
                descend(
                    py,
                    child(py, &node, 0)?,
                    super::names::Edge::Value,
                    path,
                    logical,
                    budget,
                )?,
                width,
            )
        }
        value if value.starts_with("ts") && value.as_bytes().get(3) == Some(&b':') => {
            if count != 0 {
                return Err(super::invalid(
                    py,
                    "Arrow timestamp schema cannot have children",
                ));
            }
            let unit = match value.as_bytes()[2] {
                b's' => TimeUnit::Second,
                b'm' => TimeUnit::Millisecond,
                b'u' => TimeUnit::Microsecond,
                b'n' => TimeUnit::Nanosecond,
                _ => {
                    return Err(super::invalid(
                        py,
                        "Arrow timestamp schema has an unsupported unit",
                    ));
                }
            };
            // The public C format loses everything after an embedded NUL.
            // Logical source metadata is length-bearing and authoritative;
            // an empty real name remains distinct from no timezone.
            let zone = logical
                .timezone(path, budget)?
                .map(|source| super::super::unicode::snapshot(&source, budget))
                .transpose()?;
            Type::Timestamp(unit, zone)
        }
        _ => {
            // Every admitted non-timestamp scalar format is a small canonical
            // parameter string. Unsupported structural/new formats never enter
            // Arrow's recursive importer or unbounded diagnostic formatting.
            if count != 0 || format.starts_with('+') {
                return Err(super::invalid(py, "unsupported Arrow C schema format"));
            }
            let mut scalar = node;
            scalar.format = bytes.as_ptr().cast();
            scalar.name = c"".as_ptr();
            scalar.metadata = ptr::null();
            scalar.children = ptr::null();
            scalar.dictionary = ptr::null();
            // SAFETY: this is a borrowed non-owning header with validated owned
            // UTF-8, no children or dictionary. It is never dropped as an FFI
            // owner; the constant-size scalar parser cannot traverse the root.
            let view = unsafe { &*ptr::from_ref(&scalar).cast::<FFI_ArrowSchema>() };
            Type::Scalar(DataType::try_from(view).map_err(|error| {
                errors::builtin_format::<pyo3::exceptions::PyTypeError>(py, format_args!("{error}"))
            })?)
        }
    };
    if !node.dictionary.is_null() {
        // SAFETY: a standard dictionary is another live schema under root.
        let dictionary = unsafe { node.dictionary.read() };
        let value = descend(
            py,
            dictionary,
            super::names::Edge::Value,
            path,
            logical,
            budget,
        )?;
        let Type::Scalar(key) = dtype else {
            return Err(super::invalid(
                py,
                "Arrow Dictionary key must be a scalar integer",
            ));
        };
        dtype = Type::Dictionary(key, value);
    }
    Ok(Field {
        kind: Arc::new(dtype),
        _flags: node.flags,
    })
}

fn format(
    py: Python<'_>,
    source: *const c_char,
    budget: &dyn Checkpoint,
) -> PyResult<([u8; 65], usize)> {
    // Include space for the terminator passed to Arrow's scalar parser.
    let mut output = [0; 65];
    let source = source.cast::<u8>();
    for index in 0..output.len() {
        // SAFETY: the owning C Schema guarantees a live NUL-terminated format.
        // Each prior byte was nonzero, so this read is at or before its NUL.
        let value = unsafe { source.add(index).read() };
        if value == 0 {
            budget.bytes(py, index + 1)?;
            return Ok((output, index));
        }
        output[index] = value;
        if index == 3 && output.starts_with(b"ts") && value == b':' {
            budget.bytes(py, 4)?;
            // SAFETY: the four non-NUL prefix bytes precede the live suffix.
            validate_timezone_format(py, unsafe { source.add(4) }, budget)?;
            return Ok((output, 4));
        }
    }
    Err(super::invalid(py, "Arrow schema format exceeds 64 bytes"))
}

fn validate_timezone_format(
    py: Python<'_>,
    mut source: *const u8,
    budget: &dyn Checkpoint,
) -> PyResult<()> {
    const WINDOW: usize = 1024;
    let mut bytes = [0; WINDOW];
    let mut pending = 0;
    loop {
        let mut length = pending;
        let mut ended = false;
        while length < bytes.len() {
            // SAFETY: the owning C Schema keeps the NUL-terminated suffix live.
            // Advance only after a non-NUL byte.
            let value = unsafe { source.read() };
            if value == 0 {
                ended = true;
                break;
            }
            bytes[length] = value;
            length += 1;
            // SAFETY: the current non-NUL byte has a successor in this format.
            source = unsafe { source.add(1) };
        }
        let valid = match std::str::from_utf8(&bytes[..length]) {
            Ok(_) => length,
            Err(error) if error.error_len().is_none() && !ended => error.valid_up_to(),
            Err(_) => return Err(super::invalid(py, "Arrow schema format is not valid UTF-8")),
        };
        budget.bytes(py, length - pending + usize::from(ended))?;
        if ended {
            return Ok(());
        }
        pending = length - valid;
        bytes.copy_within(valid..length, 0);
    }
}

fn validate_metadata(
    py: Python<'_>,
    metadata: *const c_char,
    budget: &dyn Checkpoint,
) -> PyResult<()> {
    let mut address = metadata.cast::<u8>();
    let count = metadata_length(py, &mut address)?;
    for index in 0..count {
        if index % 1024 == 0 {
            crate::control::check(py, budget)?;
        }
        let key_length = metadata_length(py, &mut address)?;
        let key_address = address;
        address = metadata_end(py, address, key_length)?;
        let value_length = metadata_length(py, &mut address)?;
        address = metadata_end(py, address, value_length)?;
        if key_length == b"ARROW:extension:name".len() {
            // SAFETY: C Data metadata provides length-prefixed byte regions;
            // only this bounded semantic key is read. Opaque values are skipped.
            let key = unsafe { std::slice::from_raw_parts(key_address, key_length) };
            if key == b"ARROW:extension:name" {
                return Err(super::invalid(
                    py,
                    "Arrow extension storage is outside the supported input contract",
                ));
            }
        }
    }
    Ok(())
}

fn metadata_end(py: Python<'_>, source: *const u8, length: usize) -> PyResult<*const u8> {
    let address = source
        .addr()
        .checked_add(length)
        .ok_or_else(|| super::invalid(py, "Arrow metadata address overflow"))?;
    Ok(source.with_addr(address))
}

fn metadata_length(py: Python<'_>, address: &mut *const u8) -> PyResult<usize> {
    let next = metadata_end(py, *address, size_of::<i32>())?;
    // SAFETY: standard C Data metadata stores native-endian int32 lengths;
    // it need not align them. The producer guarantees this record is live.
    let length = unsafe { address.cast::<i32>().read_unaligned() };
    *address = next;
    usize::try_from(length).map_err(|_| super::invalid(py, "Arrow metadata has a negative length"))
}

#[cfg(test)]
mod tests {
    use super::format;
    use crate::control::Control;
    use pyo3::Python;
    use std::ffi::CString;

    #[test]
    fn format_caps_scalar_and_drops_validated_timezone_suffix() {
        Python::initialize();
        Python::attach(|py| {
            let budget = Control::unlimited();
            let scalar = CString::new([b'a'; 64]).unwrap();
            let (bytes, length) = format(py, scalar.as_ptr(), &budget).unwrap();
            assert_eq!(&bytes[..length], scalar.as_bytes());
            assert_eq!(bytes[length], 0);

            let oversized = CString::new([b'a'; 65]).unwrap();
            let error = format(py, oversized.as_ptr(), &budget).unwrap_err();
            assert!(error.to_string().contains("format exceeds 64 bytes"));

            let prefix = "a".repeat(1023);
            let timestamp = CString::new(format!("tsn:{prefix}😀{prefix}")).unwrap();
            let (bytes, length) = format(py, timestamp.as_ptr(), &budget).unwrap();
            assert_eq!(&bytes[..=length], b"tsn:\0");

            let incomplete = CString::new([b't', b's', b'n', b':', 0xf0, 0x9f]).unwrap();
            let error = format(py, incomplete.as_ptr(), &budget).unwrap_err();
            assert!(error.to_string().contains("not valid UTF-8"));
        });
    }
}
