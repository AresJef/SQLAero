//! Immutable, finite little-endian binary32 values for MySQL VECTOR.
#![deny(unsafe_code)]

use crate::control::Control;
use crate::input::source::{PreparedSource, Shape};
use crate::input::{ScalarTypes, integer};
use crate::{call_output, errors, providers, py_util};
use pyo3::class::{PyTraverseError, PyVisit};
use pyo3::exceptions::{PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::pyclass::CompareOp;
use pyo3::sync::critical_section::with_critical_section;
use pyo3::types::{
    PyBool, PyBytes, PyCFunction, PyFloat, PyInt, PyList, PyString, PyTuple, PyType,
};
use sqlaero_core::result::vector::{
    MAX_VECTOR_DIMENSION, validate_write_bytes, validate_write_length,
};
use sqlaero_transcode::value::ScalarRef;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::{Arc, OnceLock};

/// Immutable vector of 1 to 16,383 finite float32 values.
///
/// Pass a Vector, a list or tuple of real numbers, an array.array of type
/// 'f' or 'd', or a one-dimensional real NumPy array. Booleans are excluded.
/// Equality and hashing use the little-endian bytes, including signed zero.
#[pyclass(frozen, module = "sqlaero")]
pub(crate) struct Vector {
    raw: Arc<Vec<u8>>,
    values_cache: OnceLock<Py<PyAny>>,
}

fn unsupported(py: Python<'_>) -> PyErr {
    errors::builtin_message::<PyTypeError>(
        py,
        "expected real integer or floating-point Vector data",
    )
}

fn nonfinite(py: Python<'_>) -> PyErr {
    errors::builtin_message::<PyValueError>(
        py,
        "Vector elements must be finite after conversion to float32",
    )
}

fn check_dimension(py: Python<'_>, length: usize) -> PyResult<()> {
    if !(1..=MAX_VECTOR_DIMENSION).contains(&length) {
        return Err(errors::builtin_message::<PyValueError>(
            py,
            "Vector dimension must be between 1 and 16383",
        ));
    }
    Ok(())
}

fn integer_word(value: &Bound<'_, PyInt>) -> PyResult<f32> {
    let py = value.py();
    let owner = integer::Export::new(value)?;
    let (negative, magnitude) = match owner.value()? {
        integer::Value::Compact(n) => (n < 0, u128::from(n.unsigned_abs())),
        integer::Value::Digits { negative, source } => {
            let failure = |error| integer::failure(py, error);
            if source.bit_len().map_err(failure)? > 128 {
                return Err(nonfinite(py));
            }
            (
                negative,
                source
                    .unsigned128()
                    .map_err(failure)?
                    .ok_or_else(|| nonfinite(py))?,
            )
        }
    };
    // Round the full unsigned magnitude once, including the upper half of u128.
    let word = magnitude as f32;
    Ok(if negative { -word } else { word })
}

fn numpy_word(py: Python<'_>, value: ScalarRef<'_>) -> PyResult<f32> {
    match value {
        ScalarRef::Signed(n) => Ok(n as f32),
        ScalarRef::Unsigned(n) => Ok(n as f32),
        ScalarRef::Float(n) => Ok(n as f32),
        _ => Err(unsupported(py)),
    }
}

fn registry(py: Python<'_>) -> PyResult<Bound<'_, ScalarTypes>> {
    let modules = providers::module_dict(py);
    let name = PyString::from_bytes(py, b"sqlaero._sqlaero")?;
    let module = providers::loaded_module(&modules, &name)?.ok_or_else(|| unsupported(py))?;
    let types = module
        .dict()
        .get_item(PyString::from_bytes(py, b"_scalar_types")?)?
        .ok_or_else(|| unsupported(py))?;
    Ok(types.cast_into::<ScalarTypes>()?)
}

fn immutable_native(typ: &Bound<'_, PyType>) -> PyResult<bool> {
    if !typ.is_exact_instance_of::<PyType>() {
        return Ok(false);
    }
    let flags: std::ffi::c_ulong = errors::attribute(typ, c"__flags__")?.extract()?;
    Ok(flags & pyo3::ffi::Py_TPFLAGS_IMMUTABLETYPE != 0)
}

// NumPy float64 inherits float. Check its native base even when the provider
// has been removed, without invoking a subclass's metaclass or conversion hooks.
fn numpy_float_base(value: &Bound<'_, PyFloat>) -> PyResult<bool> {
    if value.is_exact_instance_of::<PyFloat>() {
        return Ok(false);
    }
    let descriptor = errors::attribute(&value.py().get_type::<PyType>(), c"__dict__")?
        .get_item(PyString::from_bytes(value.py(), b"__mro__")?)?;
    let mro = errors::attribute(&descriptor, c"__get__")?.call1((value.get_type(),))?;
    for base in mro.cast_exact::<PyTuple>()?.iter() {
        let typ = base.cast::<PyType>()?;
        if typ.is(value.py().get_type::<PyFloat>()) {
            break;
        }
        if immutable_native(typ)? && typ.module()? == "numpy" {
            return Ok(true);
        }
    }
    Ok(false)
}

fn element(value: &Bound<'_, PyAny>) -> PyResult<f32> {
    let py = value.py();
    if value.is_instance_of::<PyBool>() {
        return Err(unsupported(py));
    }
    if let Ok(n) = value.cast::<PyInt>() {
        return integer_word(n);
    }
    if let Ok(n) = value.cast::<PyFloat>()
        && !numpy_float_base(n)?
    {
        return Ok(n.value() as f32);
    }
    let types = registry(py)?;
    let numpy = types
        .get()
        .numpy_types(py, None)?
        .ok_or_else(|| unsupported(py))?;
    let scalar = numpy.read(value, None)?.ok_or_else(|| unsupported(py))?;
    numpy_word(py, scalar.fact())
}

// Qualify the immutable native class before looking up any instance attribute.
// Recheck the import table after the spec probe, which may execute Python.
fn standard_array(value: &Bound<'_, PyAny>) -> PyResult<bool> {
    let py = value.py();
    let modules = providers::module_dict(py);
    let name = PyString::from_bytes(py, b"array")?;
    let Some(module) = providers::loaded_module(&modules, &name)? else {
        return Ok(false);
    };
    let typ = value.get_type();
    if !module.dict().get_item(&name)?.is_some_and(|t| t.is(&typ)) || !immutable_native(&typ)? {
        return Ok(false);
    }
    // A copied module dictionary can re-export the genuine class. The native
    // reconstruction function remains bound to its defining module.
    let key = PyString::from_bytes(py, b"_array_reconstructor")?;
    let Some(reconstructor) = module.dict().get_item(key)? else {
        return Ok(false);
    };
    let keys = providers::ImportKeys::new(py)?;
    Ok(reconstructor.is_exact_instance_of::<PyCFunction>()
        && errors::attribute(&reconstructor, c"__self__")?.is(&module)
        && typ.module()? == "array"
        && typ.name()? == "array"
        && keys.public_imports(&modules)?
        && !keys.initializing(&module)?
        && keys.public_imports(&modules)?
        && providers::loaded_module(&modules, &name)?.is_some_and(|current| current.is(&module))
        && module
            .dict()
            .get_item(&name)?
            .is_some_and(|current| current.is(&typ)))
}

impl Vector {
    /// Borrow the validated payload for the lifetime of this value.
    pub(crate) fn raw_bytes(&self) -> &[u8] {
        &self.raw
    }

    fn owned(raw: Vec<u8>) -> Self {
        // Only the fixed-size Arc control block uses an infallible allocation.
        Self {
            raw: Arc::new(raw),
            values_cache: OnceLock::new(),
        }
    }

    fn collect(
        py: Python<'_>,
        length: usize,
        mut read: impl FnMut(usize) -> PyResult<f32>,
    ) -> PyResult<Self> {
        check_dimension(py, length)?;
        let mut raw = Vec::new();
        raw.try_reserve_exact(length * 4)
            .map_err(|_| errors::memory_error(py))?;
        for index in 0..length {
            if index.is_multiple_of(1024) {
                py.check_signals()?;
            }
            let word = read(index)?;
            if !word.is_finite() {
                return Err(nonfinite(py));
            }
            raw.extend_from_slice(&word.to_le_bytes());
        }
        Ok(Self::owned(raw))
    }

    fn from_array(data: &Bound<'_, PyAny>) -> PyResult<Self> {
        let py = data.py();
        let code = errors::attribute(data, c"typecode")?.cast_into_exact::<PyString>()?;
        if code != "f" && code != "d" {
            return Err(unsupported(py));
        }
        // Only the exact built-in method runs here. No mutable buffer escapes
        // the short length check and copy, even when signals run during conversion.
        let copy = errors::attribute(data, c"tobytes")?;
        let snapshot = with_critical_section(data, || {
            check_dimension(py, data.len()?)?;
            copy.call0()
        })?
        .cast_into_exact::<PyBytes>()?;
        if code == "f" {
            let words = snapshot.as_bytes().as_chunks::<4>().0;
            Self::collect(py, words.len(), |i| Ok(f32::from_ne_bytes(words[i])))
        } else {
            let words = snapshot.as_bytes().as_chunks::<8>().0;
            Self::collect(py, words.len(), |i| Ok(f64::from_ne_bytes(words[i]) as f32))
        }
    }

    fn from_numpy(data: &Bound<'_, PyAny>) -> PyResult<Self> {
        let py = data.py();
        let control = Control::unlimited();
        let types = registry(py)?;
        let numpy = types
            .get()
            .numpy_types(py, Some(&control))?
            .ok_or_else(|| unsupported(py))?;
        let mut source = numpy
            .prepare_array(data, &control)?
            .ok_or_else(|| unsupported(py))?;
        let Shape::Vector { length } = source.shape() else {
            return Err(unsupported(py));
        };
        if !source.is_real_numeric() {
            return Err(unsupported(py));
        }
        Self::collect(py, length, |i| {
            let value = source
                .scalar_at(i, 0, &control)?
                .ok_or_else(|| unsupported(py))?;
            numpy_word(py, value.fact())
        })
    }
}

#[pymethods]
impl Vector {
    #[new]
    #[pyo3(signature = (data, /))]
    fn new(data: &Bound<'_, PyAny>) -> PyResult<Self> {
        let py = data.py();
        if let Ok(other) = data.cast::<Self>() {
            return Ok(Self {
                raw: Arc::clone(&other.get().raw),
                values_cache: OnceLock::new(),
            });
        }
        if let Ok(list) = data.cast_exact::<PyList>() {
            return Self::collect(py, list.len(), |i| element(&list.get_item(i)?));
        }
        if let Ok(tuple) = data.cast_exact::<PyTuple>() {
            return Self::collect(py, tuple.len(), |i| element(&tuple.get_item(i)?));
        }
        if standard_array(data)? {
            return Self::from_array(data);
        }
        Self::from_numpy(data)
    }

    /// Copy exact bytes containing finite little-endian float32 elements.
    #[classmethod]
    fn from_bytes(_cls: &Bound<'_, PyType>, raw: &Bound<'_, PyAny>) -> PyResult<Self> {
        let py = raw.py();
        let bytes = raw.cast_exact::<PyBytes>()?.as_bytes();
        validate_write_length(bytes.len()).map_err(|_| {
            errors::builtin_message::<PyValueError>(
                py,
                "Vector requires 4 to 65532 bytes in complete float32 words",
            )
        })?;
        validate_write_bytes(bytes).map_err(|_| nonfinite(py))?;
        let mut copy = Vec::new();
        copy.try_reserve_exact(bytes.len())
            .map_err(|_| errors::memory_error(py))?;
        copy.extend_from_slice(bytes);
        Ok(Self::owned(copy))
    }

    /// Number of float32 elements.
    #[getter]
    fn dimension(&self) -> usize {
        self.raw.len() / 4
    }

    fn __len__(&self) -> usize {
        self.dimension()
    }

    /// A copy of the little-endian float32 payload.
    #[getter]
    fn bytes(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        py_util::bytes(py, self.raw_bytes()).map(Bound::unbind)
    }

    /// The float32 values as a lazily cached tuple of Python floats.
    #[getter]
    fn values(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let value = py_util::once_try_init(&self.values_cache, || {
            let words = self.raw_bytes().as_chunks::<4>().0;
            let values = words.iter().enumerate().map(|(index, word)| {
                if index.is_multiple_of(1024) {
                    py.check_signals()?;
                }
                py_util::float_f64(py, f64::from(f32::from_le_bytes(*word))).map(Bound::into_any)
            });
            Ok(py_util::tuple_from_values(py, values)?.into_any().unbind())
        })?;
        Ok(value.clone_ref(py))
    }

    /// Return a read-only one-dimensional NumPy float32 array backed by owned bytes.
    fn to_numpy(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        let api = call_output::call_numpy_vector(py)?;
        let raw = py_util::bytes(py, self.raw_bytes())?;
        api.frombuffer
            .bind(py)
            .call1((raw, api.dtype.bind(py)))
            .map(Bound::unbind)
    }

    fn __richcmp__(&self, other: &Bound<'_, PyAny>, op: CompareOp) -> Py<PyAny> {
        let py = other.py();
        let Ok(other) = other.cast::<Self>() else {
            return py.NotImplemented();
        };
        if !matches!(op, CompareOp::Eq | CompareOp::Ne) {
            return py.NotImplemented();
        }
        let same = self.raw_bytes() == other.get().raw_bytes();
        PyBool::new(py, same == matches!(op, CompareOp::Eq))
            .to_owned()
            .into_any()
            .unbind()
    }

    fn __hash__(&self) -> isize {
        let mut hash = DefaultHasher::new();
        self.raw_bytes().hash(&mut hash);
        hash.finish() as isize
    }

    fn __repr__<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyString>> {
        let text = errors::message(py, format_args!("Vector(dimension={})", self.dimension()))?;
        PyString::from_bytes(py, text.as_bytes())
    }

    fn __traverse__(&self, visit: PyVisit<'_>) -> Result<(), PyTraverseError> {
        if let Some(value) = self.values_cache.get() {
            visit.call(value)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pyo3::types::PyDict;
    use std::ffi::CStr;

    // Give each probe its own import table and allocation hooks.
    fn run(name: &str, script: &CStr) -> PyResult<()> {
        if !crate::in_fresh_process(&format!("vector::tests::{name}"), name) {
            return Ok(());
        }
        Python::initialize();
        Python::attach(|py| {
            let module = PyModule::new(py, "sqlaero._sqlaero")?;
            crate::_sqlaero(&module)?;
            providers::module_dict(py).set_item("sqlaero._sqlaero", &module)?;
            let globals = PyDict::new(py);
            globals.set_item("Vector", module.getattr("Vector")?)?;
            globals.set_item("NotSupportedError", module.getattr("NotSupportedError")?)?;
            py.run(
                c"
import sys, struct, types
def rejects(error, action, *args):
    try:
        action(*args)
    except error as exc:
        return exc
    raise AssertionError((error, action))
def bits(data):
    return int.from_bytes(Vector(data).bytes, 'little')
",
                Some(&globals),
                None,
            )?;
            py.run(script, Some(&globals), None)
                .inspect_err(|err| err.print(py))
        })
    }

    #[test]
    fn shared_storage_and_independent_lazy_caches() -> PyResult<()> {
        Python::initialize();
        Python::attach(|py| {
            let data = PyTuple::new(py, [1, 2])?;
            let original = Bound::new(py, Vector::new(&data)?)?;
            let copy = Vector::new(&original)?;
            assert!(Arc::ptr_eq(&copy.raw, &original.get().raw));
            assert!(copy.values_cache.get().is_none());
            assert!(original.get().values_cache.get().is_none());
            drop(original);
            let values = copy.values(py)?;
            assert!(values.is(&copy.values(py)?));
            Ok(())
        })
    }

    #[test]
    fn integer_rounding_and_sequences() -> PyResult<()> {
        run(
            "integer_rounding_and_sequences",
            c"
from decimal import Decimal
class Number(int):
    def forbidden(self):
        raise AssertionError('overridden int conversion')
    __int__ = __float__ = bit_length = forbidden
class Real(float):
    def __float__(self):
        raise AssertionError('overridden float conversion')
for number, expected in [
    (1 << 127, 0x7f000000), (-(1 << 127), 0xff000000),
    ((1 << 128) - (1 << 104), 0x7f7fffff),
    (-((1 << 128) - (1 << 104)), 0xff7fffff),
    ((1 << 63) + (1 << 39) + 1, 0x5f000001),
    (-(1 << 63), 0xdf000000), (1, 0x3f800000),
]:
    assert bits([number]) == bits((Number(number),)) == expected
assert bits([Real(-1e-100)]) == 0x80000000
for n in ((1 << 128) - (1 << 103), 1 << 128, -(1 << 1024), 1e100,
          float('nan'), float('inf'), -float('inf')):
    rejects(ValueError, Vector, [n])
for value in (True, None, '1', b'1', Decimal(1), 1j):
    rejects(TypeError, Vector, [value])
for data in (range(1), {1}, {1:2}, '1', b'1', bytearray(4), memoryview(bytes(4)),
             iter([1]), type('L', (list,), {})([1]), type('T', (tuple,), {})((1,))):
    rejects(TypeError, Vector, data)
for data in ([], (), [1] * 16384):
    rejects(ValueError, Vector, data)
assert len(Vector([1] * 16383)) == 16383
rejects(TypeError, lambda: Vector(data=[1]))
",
        )
    }

    #[test]
    fn binary_and_value_semantics() -> PyResult<()> {
        run(
            "binary_and_value_semantics",
            c"
for raw in (b'', bytes(3), bytes(65536), bytes(100 * 1024 * 1024)):
    rejects(ValueError, Vector.from_bytes, raw)
for word in (0x7fc00000, 0x7f800000, 0xff800000):
    rejects(ValueError, Vector.from_bytes, struct.pack('<I', word))
for raw in (None, bytearray(4), memoryview(bytes(4)), type('B', (bytes,), {})(4)):
    rejects(TypeError, Vector.from_bytes, raw)
assert Vector.from_bytes(bytes(65532)).dimension == 16383
assert Vector.from_bytes(bytes([1,0,0,0])).values == (2.0**-149,)
a = Vector([-0.0])
b = Vector.from_bytes(struct.pack('<I', 0x80000000))
z = Vector([0])
assert a != z and a == b == Vector(a) and hash(a) == hash(b)
assert {a: 1}[b] == 1 and len({a,b,z}) == 2
assert a.__eq__(0) is a.__ne__(0) is NotImplemented
for op in (a.__lt__, a.__le__, a.__gt__, a.__ge__):
    assert op(b) is NotImplemented
assert repr(a) == 'Vector(dimension=1)' and len(a) == a.dimension == 1
assert a.values is a.values and type(a.values[0]) is float
assert struct.pack('<f', a.values[0]) == a.bytes
rejects(AttributeError, setattr, a, 'dimension', 3)
",
        )
    }

    #[test]
    fn standard_arrays_and_imports() -> PyResult<()> {
        run(
            "standard_arrays_and_imports",
            c"
assert 'numpy' not in sys.modules and 'array' not in sys.modules
assert Vector([1,2]).values == (1.,2.)
rejects(TypeError, Vector, object())
assert 'numpy' not in sys.modules and 'array' not in sys.modules
import array
for code in 'fd':
    assert Vector(array.array(code, [-0., 2])).bytes == struct.pack('<ff', -0., 2.)
    for data in ([], [float('nan')], [float('inf')], [0]*16384):
        rejects(ValueError, Vector, array.array(code, data))
for code in 'bBhil':
    rejects(TypeError, Vector, array.array(code, [1]))
class Sub(array.array):
    def __buffer__(self, flags):
        raise AssertionError
class Fake:
    typecode = 'f'
    @property
    def __class__(self):
        raise AssertionError
    def tobytes(self):
        raise AssertionError
rejects(TypeError, Vector, Sub('d',[1]))
rejects(TypeError, Vector, Fake())
real = array.array('f', [1])
array.__spec__._initializing = True
rejects(TypeError, Vector, real)
array.__spec__._initializing = False
fake = sys.modules['array'] = types.ModuleType('array')
fake.array = type('array', (Fake,), {'__module__':'array'})
rejects(TypeError, Vector, fake.array())
rejects(TypeError, Vector, real)
fake.__dict__.update(array.__dict__)
rejects(TypeError, Vector, real)
assert 'numpy' not in sys.modules
",
        )
    }

    #[test]
    fn numpy_inputs_and_lifetime() -> PyResult<()> {
        run(
            "numpy_inputs_and_lifetime",
            c"
import numpy as np, gc
class Double(np.float64):
    pass
values = [np.float64(1), Double(1), np.float32(2), np.int64(3), np.ones(1)]
assert Vector(values[-1]).values == (1.,)
np.__spec__._initializing = True
for value in values:
    rejects(TypeError, Vector, value if isinstance(value, np.ndarray) else [value])
np.__spec__._initializing = False
del sys.modules['numpy']
for value in values:
    rejects(TypeError, Vector, value if isinstance(value, np.ndarray) else [value])
sys.modules['numpy'] = np
for dtype in ('f2','f4','f8','i1','i2','i4','i8','u1','u2','u4','u8'):
    for end in ('<','>'):
        data = np.array([1,2,3,4,5], dtype=end+dtype)[::-2]
        assert Vector(data).values == (5.,3.,1.)
        assert Vector(list(data)).values == (5.,3.,1.)
for dtype, n, expected in [('i8', (1<<62)+(1<<38)+1, 0x5e800001),
                            ('u8', (1<<63)+(1<<39)+1, 0x5f000001)]:
    data = np.array([n], dtype=dtype)
    assert bits(data) == bits([data[0]]) == expected
for dtype in ('f2','f4','f8'):
    assert bits(np.array([-0.], dtype=dtype)) == 0x80000000
    rejects(ValueError, Vector, np.array([float('nan')],dtype=dtype))
for dtype in ('?', 'c8', 'M8[D]', 'm8[D]', 'O', 'S2', 'U2', [('x','i4')]):
    data = np.zeros(1, dtype=dtype)
    rejects(TypeError, Vector, data)
    if dtype != 'O':
        rejects(TypeError, Vector, [data[0]])
for data in (np.array(1), np.ones((1,1)), np.ma.array([1], mask=False)):
    rejects(TypeError, Vector, data)
for n in (0,16384):
    rejects(ValueError, Vector, np.zeros(n))
v = Vector([1,2,-0.])
a = v.to_numpy()
del v
gc.collect()
assert type(a) is np.ndarray and a.shape == (3,) and a.dtype == np.dtype('<f4')
assert type(a.base) is bytes and a.tobytes() == struct.pack('<fff',1,2,-0.)
assert not a.flags.writeable
rejects(ValueError, lambda: a.setflags(write=True))
",
        )
    }

    #[test]
    fn numpy_capabilities() -> PyResult<()> {
        run(
            "numpy_capabilities",
            c"
v = Vector([1])
sys.modules['numpy'] = None
assert rejects(ModuleNotFoundError, v.to_numpy).name == 'numpy'
np = sys.modules['numpy'] = types.ModuleType('numpy')
np.__version__ = '1.25.2'
assert rejects(NotSupportedError, v.to_numpy).code == 65556
np.__version__ = '1.26.0'
assert rejects(NotSupportedError, v.to_numpy).code == 65556
np.frombuffer = bytes
assert rejects(NotSupportedError, v.to_numpy).code == 65556
error = NotImplementedError('numpy','other')
def broken(dtype):
    raise error
np.dtype = broken
assert rejects(NotImplementedError, v.to_numpy) is error
",
        )
    }

    #[test]
    fn allocation_failure_and_cache_retry() -> PyResult<()> {
        run(
            "allocation_failure_and_cache_retry",
            c"
import _testcapi, operator
start, stop = _testcapi.set_nomemory, _testcapi.remove_mem_hooks
v = Vector([1,2,3])
for action, value in ((operator.attrgetter('values'), v), (operator.attrgetter('bytes'), v),
                      (repr, v), (Vector, v), (Vector.from_bytes, v.bytes)):
    failure = None
    start(0,1)
    try:
        action(value)
    except BaseException as exc:
        failure = type(exc)
    finally:
        stop()
    assert failure is MemoryError, (action, failure)
    assert action(value) == action(value)
assert v.values is v.values and v.values == (1.,2.,3.)
",
        )
    }
}
