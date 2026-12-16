#![deny(unsafe_code)]

//! Immutable row geometries share independently owned WKB. Connection quota covers construction only.

use crate::config::Argument;
use crate::control::{self, Checkpoint, WORK_BYTES};
use crate::errors;
use crate::py_util::{
    bytes, float_f64, int_u64, once_try_init, tuple_from_ready_vec, tuple_from_values,
};
use pyo3::class::{PyTraverseError, PyVisit, basic::CompareOp};
use pyo3::exceptions::{PyOverflowError, PyTypeError, PyValueError};
use pyo3::prelude::*;
use pyo3::types::{PyBool, PyBytes, PyInt, PyString, PyType};
use sqlaero_core::memory::{Buffer, Scope};
use sqlaero_core::result::geometry::{
    ChildProgress, GeometryError, GeometryKind, MAX_GEOMETRY_DEPTH, ParsedGeometry, ScanProgress,
    WkbScanner, children, coordinate_sequences, scan_children,
};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::ops::Range;
use std::sync::{Arc, OnceLock};

/// A read-only MySQL geometry. Children share the parent's WKB without copying
/// bytes. Keeping even one child alive retains the entire row geometry's WKB.
#[pyclass(frozen, module = "sqlaero")]
pub(crate) struct Geometry {
    srid: u32,
    kind: GeometryKind,
    is_empty: bool,
    raw: Arc<Vec<u8>>,
    span: Range<usize>,
    coords_cache: OnceLock<Py<PyAny>>,
    geoms_cache: OnceLock<Py<PyAny>>,
}

fn scan_wkb(
    py: Python<'_>,
    mut scanner: Result<WkbScanner<'_>, GeometryError>,
    control: Option<&dyn Checkpoint>,
    map_err: impl Fn(GeometryError) -> PyErr,
) -> PyResult<ParsedGeometry> {
    // Borrow the inline depth stack in place, including across checkpoints.
    let scanner = scanner.as_mut().map_err(|error| map_err(*error))?;
    loop {
        match scanner.step(4096).map_err(&map_err)? {
            ScanProgress::Pending => control::checkpoint(py, control)?,
            ScanProgress::Complete(parsed) => return Ok(parsed),
        }
    }
}

pub(super) fn validate_mysql_field(
    py: Python<'_>,
    data: &[u8],
    control: Option<&dyn Checkpoint>,
) -> PyResult<ParsedGeometry> {
    let invalid = |error| match error {
        GeometryError::NestingDepth => {
            errors::container_nesting(py, "MySQL geometry exceeds the nesting limit")
        }
        GeometryError::Malformed => super::content(
            py,
            sqlaero_core::result::decode::ContentError("malformed MySQL geometry"),
        ),
    };
    let scanner = WkbScanner::new_mysql(data, MAX_GEOMETRY_DEPTH);
    scan_wkb(py, scanner, control, invalid)
}

impl Geometry {
    /// Charge the validated WKB through Python construction, then hand it to the caller.
    pub(super) fn from_validated<'py>(
        py: Python<'py>,
        parsed: ParsedGeometry,
        data: &[u8],
        scope: Option<&Arc<Scope>>,
        control: Option<&dyn Checkpoint>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let wkb = &data[parsed.wkb_offset..];
        let mut raw = scope.map_or_else(Buffer::new, Buffer::tracked);
        raw.reserve_exact(wkb.len())
            .map_err(|error| super::memory(py, error))?;
        for chunk in wkb.chunks(WORK_BYTES) {
            control::checkpoint(py, control)?;
            raw.extend_from_slice(chunk)
                .map_err(|error| super::memory(py, error))?;
        }
        let (bytes, reservation) = raw.into_vec_and_reservation();
        let object = Self::root(py, parsed, bytes)?;
        drop(reservation);
        Ok(object.into_any())
    }

    fn root(py: Python<'_>, parsed: ParsedGeometry, bytes: Vec<u8>) -> PyResult<Bound<'_, Self>> {
        Bound::new(
            py,
            Self {
                srid: parsed.srid,
                kind: parsed.kind,
                is_empty: parsed.is_empty,
                span: 0..bytes.len(),
                raw: Arc::new(bytes),
                coords_cache: OnceLock::new(),
                geoms_cache: OnceLock::new(),
            },
        )
    }

    fn from_input<'py>(data: &Bound<'py, PyAny>, srid: Option<u32>) -> PyResult<Bound<'py, Self>> {
        let py = data.py();
        let data = data
            .cast_exact::<PyBytes>()
            .map_err(|_| {
                errors::builtin_message::<PyTypeError>(
                    py,
                    if srid.is_some() {
                        "wkb must be exact bytes"
                    } else {
                        "raw must be exact bytes"
                    },
                )
            })?
            .as_bytes();
        let invalid = |error: GeometryError| {
            errors::builtin_format::<PyValueError>(py, format_args!("{error}"))
        };
        // Only pure WKB takes an external SRID. MySQL fields supply their own.
        let scanner = match srid {
            Some(_) => WkbScanner::new(data, MAX_GEOMETRY_DEPTH),
            None => WkbScanner::new_mysql(data, MAX_GEOMETRY_DEPTH),
        };
        let mut parsed = scan_wkb(py, scanner, None, invalid)?;
        if let Some(srid) = srid {
            parsed.srid = srid;
        }
        let wkb = &data[parsed.wkb_offset..];
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(wkb.len())
            .map_err(|_| errors::memory_error(py))?;
        for chunk in wkb.chunks(WORK_BYTES) {
            py.check_signals()?;
            bytes.extend_from_slice(chunk);
        }
        Self::root(py, parsed, bytes)
    }

    /// Borrow only this geometry's WKB, including for a view into a larger collection.
    pub(crate) fn srid_and_wkb(&self) -> (u32, &[u8]) {
        (self.srid, self.wkb_bytes())
    }

    fn wkb_bytes(&self) -> &[u8] {
        &self.raw[self.span.clone()]
    }
}

// Core iterators over rings and children have no exact length. Stage only
// final references so a count pass never has to rescan a whole subtree.
fn collect_tuple<'py, T>(
    py: Python<'py>,
    items: impl Iterator<Item = PyResult<T>>,
    mut make: impl FnMut(T) -> PyResult<Bound<'py, PyAny>>,
) -> PyResult<Bound<'py, PyAny>> {
    let mut values = Vec::new();
    for (index, item) in items.enumerate() {
        let item = item?;
        if index.is_multiple_of(256) {
            py.check_signals()?;
        }
        values
            .try_reserve(1)
            .map_err(|_| errors::memory_error(py))?;
        values.push(make(item)?.unbind());
    }
    tuple_from_ready_vec(py, values).map(Bound::into_any)
}

fn pair(py: Python<'_>, (x, y): (f64, f64)) -> PyResult<Bound<'_, PyAny>> {
    tuple_from_values(
        py,
        [x, y]
            .into_iter()
            .map(|n| float_f64(py, n).map(Bound::into_any)),
    )
    .map(Bound::into_any)
}

fn coordinates_for<'py>(
    py: Python<'py>,
    kind: GeometryKind,
    wkb: &[u8],
) -> PyResult<Bound<'py, PyAny>> {
    use GeometryKind::*;
    let mut sequences = coordinate_sequences(wkb);
    let missing = || errors::internal_state(py, "missing validated coordinate sequence");
    let line = |sequence: sqlaero_core::result::geometry::Coordinates<'_>| {
        tuple_from_values(
            py,
            sequence.pairs().enumerate().map(|(index, xy)| {
                if index.is_multiple_of(1024) {
                    py.check_signals()?;
                }
                pair(py, xy)
            }),
        )
        .map(Bound::into_any)
    };
    match kind {
        Point => pair(
            py,
            sequences
                .next()
                .and_then(|seq| seq.pairs().next())
                .ok_or_else(missing)?,
        ),
        LineString => line(sequences.next().ok_or_else(missing)?),
        Polygon => collect_tuple(py, sequences.map(Ok), line),
        MultiPoint | MultiLineString | MultiPolygon => {
            collect_tuple(py, children(wkb).map(Ok), |(child, range)| {
                coordinates_for(py, child, &wkb[range])
            })
        }
        GeometryCollection => Ok(py.None().into_bound(py)),
    }
}

fn extract_srid(value: &Bound<'_, PyAny>) -> PyResult<u32> {
    let py = value.py();
    if !value.is_instance_of::<PyInt>() || value.is_instance_of::<PyBool>() {
        return Err(errors::builtin_message::<PyTypeError>(
            py,
            "srid must be an int other than bool",
        ));
    }
    let out_of_range =
        || errors::builtin_message::<PyValueError>(py, "srid must be between 0 and 4294967295");
    let raw = value.extract::<u64>().map_err(|error| {
        if error.is_instance_of::<PyOverflowError>(py) {
            out_of_range()
        } else {
            error
        }
    })?;
    u32::try_from(raw).map_err(|_| out_of_range())
}

#[pymethods]
impl Geometry {
    /// Create a geometry from exact bytes containing two-dimensional OGC WKB.
    /// The SRID defaults to zero and must be a non-boolean int in 0..=4294967295.
    /// Validation checks structure only, preserving byte order and non-finite coordinates.
    #[classmethod]
    #[pyo3(signature = (wkb, srid = Argument::default()), text_signature = "($cls, /, wkb, srid=0)")]
    fn from_wkb<'py>(
        _cls: &Bound<'py, PyType>,
        wkb: &Bound<'py, PyAny>,
        srid: Argument<'py>,
    ) -> PyResult<Bound<'py, Self>> {
        // Validate here to avoid PyO3 interning diagnostic names on extraction failure.
        let srid = srid.0.as_ref().map(extract_srid).transpose()?.unwrap_or(0);
        Self::from_input(wkb, Some(srid))
    }

    /// Create a geometry from exact bytes containing a MySQL geometry field.
    /// Read one four-byte little-endian SRID followed by two-dimensional OGC WKB.
    /// Validation checks structure only, preserving byte order and non-finite coordinates.
    #[classmethod]
    fn from_raw<'py>(
        _cls: &Bound<'py, PyType>,
        raw: &Bound<'py, PyAny>,
    ) -> PyResult<Bound<'py, Self>> {
        Self::from_input(raw, None)
    }

    /// The spatial reference identifier of the original MySQL field.
    #[getter]
    fn srid<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyInt>> {
        int_u64(py, u64::from(self.srid))
    }

    /// The OGC geometry type name.
    #[getter]
    fn geometry_type<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyString>> {
        PyString::from_bytes(py, self.kind.as_str().as_bytes())
    }

    /// The original WKB bytes without the MySQL SRID prefix.
    #[getter]
    fn wkb<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        bytes(py, self.wkb_bytes())
    }

    /// Whether the entire geometry contains no coordinate pairs.
    #[getter]
    fn is_empty(&self) -> bool {
        self.is_empty
    }

    /// Immutable nested coordinate tuples, or None for a GeometryCollection.
    #[getter]
    fn coordinates<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let value = once_try_init(&self.coords_cache, || {
            coordinates_for(py, self.kind, self.wkb_bytes()).map(Bound::unbind)
        })?;
        Ok(value.bind(py).clone())
    }

    /// Immediate child geometries, or an empty tuple for a simple geometry.
    #[getter]
    fn geometries<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let wkb = self.wkb_bytes();
        let value = once_try_init(&self.geoms_cache, || {
            let children = scan_children(wkb, 256).filter_map(|event| match event {
                ChildProgress::Pending => py.check_signals().err().map(Err),
                ChildProgress::Child(kind, range, empty) => Some(Ok((kind, range, empty))),
            });
            collect_tuple(py, children, |(kind, range, is_empty)| {
                Bound::new(
                    py,
                    Self {
                        srid: self.srid,
                        kind,
                        is_empty,
                        raw: Arc::clone(&self.raw),
                        span: self.span.start + range.start..self.span.start + range.end,
                        coords_cache: OnceLock::new(),
                        geoms_cache: OnceLock::new(),
                    },
                )
                .map(Bound::into_any)
            })
            .map(Bound::unbind)
        })?;
        Ok(value.bind(py).clone())
    }

    fn __richcmp__(&self, other: &Bound<'_, PyAny>, op: CompareOp) -> Py<PyAny> {
        let py = other.py();
        let Ok(other) = other.cast::<Self>() else {
            return py.NotImplemented();
        };
        if !matches!(op, CompareOp::Eq | CompareOp::Ne) {
            return py.NotImplemented();
        }
        let other = other.get();
        let same = self.srid == other.srid && self.wkb_bytes() == other.wkb_bytes();
        PyBool::new(py, same == matches!(op, CompareOp::Eq))
            .to_owned()
            .into_any()
            .unbind()
    }

    fn __hash__(&self) -> isize {
        let mut hash = DefaultHasher::new();
        self.srid_and_wkb().hash(&mut hash);
        hash.finish() as isize
    }

    fn __repr__<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyString>> {
        let rendered = errors::message(
            py,
            format_args!(
                "Geometry(type='{}', srid={}, wkb_len={})",
                self.kind.as_str(),
                self.srid,
                self.span.len()
            ),
        )?;
        PyString::from_bytes(py, rendered.as_bytes())
    }

    // Frozen instances can only retain exact tuples, floats, None and strictly
    // smaller immutable descendants. No edge can point back to an ancestor.
    fn __traverse__(&self, visit: PyVisit<'_>) -> Result<(), PyTraverseError> {
        for value in [self.coords_cache.get(), self.geoms_cache.get()]
            .into_iter()
            .flatten()
        {
            visit.call(value)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{output, types::OutputTypes};
    use pyo3::types::PyDict;
    use sqlaero_core::error::ClientErrorCode;
    use sqlaero_core::memory::Pool;
    use sqlaero_core::result::{
        decode::{Options, Plan},
        geometry::MAX_GEOMETRY_DEPTH,
    };

    #[pyfunction]
    fn decode<'py>(py: Python<'py>, data: &[u8], limit: usize) -> PyResult<Bound<'py, PyAny>> {
        let scope = Scope::new(Pool::new(usize::MAX), limit).unwrap();
        let types = OutputTypes::new(
            py.import("decimal")?
                .getattr("Decimal")?
                .cast_into()?
                .unbind(),
        );
        let options = Options {
            decode_geometry: true,
            ..Options::default()
        };
        output::field(
            py,
            data,
            Plan::new(255, 0, 63, 0, options),
            &types,
            Some(&scope),
        )
    }

    #[pyfunction]
    fn shares_storage(parent: &Geometry, child: &Geometry) -> bool {
        Arc::ptr_eq(&parent.raw, &child.raw)
    }

    #[test]
    fn geometry_handover_releases_quota() -> PyResult<()> {
        Python::initialize();
        let held = Python::attach(|py| -> PyResult<_> {
            let pool = Pool::new(65536);
            let scope = Scope::new(pool.clone(), 65536).unwrap();
            let base = scope.used();
            // A collection containing one 64-point line.
            let mut data = vec![
                0, 0, 0, 0, 1, 7, 0, 0, 0, 1, 0, 0, 0, 1, 2, 0, 0, 0, 64, 0, 0, 0,
            ];
            data.resize(data.len() + 64 * 16, 0);
            let parsed =
                sqlaero_core::result::geometry::validate_mysql_geometry(&data, MAX_GEOMETRY_DEPTH)
                    .unwrap();
            let make = || Geometry::from_validated(py, parsed, &data, Some(&scope), None);
            let root = make()?;
            let child = root.getattr("geometries")?.get_item(0)?;
            assert_eq!(scope.used(), base);
            assert_eq!(pool.used(), base);
            let mut held = vec![root.unbind(), child.unbind()];
            for _ in 0..100 {
                held.push(make()?.unbind());
                assert_eq!(scope.used(), base);
            }
            let small = Scope::new(pool.clone(), 1024).unwrap();
            let e = Geometry::from_validated(py, parsed, &data, Some(&small), None).unwrap_err();
            assert_eq!(
                e.value(py).getattr("code")?.extract::<u32>()?,
                ClientErrorCode::ResourceLimit as u32
            );
            drop(small);
            let probe = crate::providers::AllocationProbe::new(py)?;
            let (result, ignored) = probe.run(0, make)?;
            assert!(
                !ignored
                    && result
                        .unwrap_err()
                        .is_instance_of::<pyo3::exceptions::PyMemoryError>(py)
            );
            assert_eq!(scope.used(), base);
            assert_eq!(pool.used(), base);
            drop(scope);
            assert_eq!(pool.used(), 0);
            Ok((held, pool))
        })?;
        let (objects, pool) = held;
        std::thread::spawn(move || Python::attach(|_| drop(objects)))
            .join()
            .unwrap();
        assert_eq!(pool.used(), 0);
        Ok(())
    }

    #[test]
    fn oom_geometry_public_values_preserve_memory_error() -> PyResult<()> {
        Python::initialize();
        Python::attach(|py| {
            let globals = PyDict::new(py);
            globals.set_item("decode", wrap_pyfunction!(decode, py)?)?;
            py.run(
                c"
import _testcapi, operator, struct
# Use two digits to bypass the CPython 3.14+ single-digit PyLong freelist.
g = decode(struct.pack('<IBIdd', 1 << 30, 1, 1, 1., 2.), 100000)
start, stop = _testcapi.set_nomemory, _testcapi.remove_mem_hooks
failures = []
for action in (operator.attrgetter('srid'), operator.attrgetter('geometry_type'),
               repr, operator.attrgetter('wkb')):
    expected = action(g)
    failure = None
    start(0, 1)
    try:
        action(g)
    except BaseException as exc:
        failure = type(exc)
    finally:
        stop()
    assert action(g) == expected
    failures.append(failure)
assert failures == [MemoryError] * 4, failures
",
                Some(&globals),
                None,
            )
        })
    }

    #[test]
    fn immutable_geometries_preserve_bytes_shapes_and_owners() -> PyResult<()> {
        Python::initialize();
        Python::attach(|py| {
            let globals = PyDict::new(py);
            globals.set_item("decode", wrap_pyfunction!(decode, py)?)?;
            globals.set_item("Geometry", py.get_type::<Geometry>())?;
            globals.set_item("shares_storage", wrap_pyfunction!(shares_storage, py)?)?;
            globals.set_item("depth", MAX_GEOMETRY_DEPTH)?;
            globals.set_item("content", ClientErrorCode::DecodeContent as u32)?;
            globals.set_item("nesting", ClientErrorCode::ContainerNesting as u32)?;
            globals.set_item("resource", ClientErrorCode::ResourceLimit as u32)?;
            py.run(c"
import gc, math, struct
def field(wkb, srid=4326, limit=1<<20):
    return decode(struct.pack('<I', srid) + wkb, limit)

def fails(wkb, code, limit=1<<20):
    try:
        field(wkb, limit=limit)
    except Exception as error:
        assert error.code == code, error
    else:
        raise AssertionError('unexpected geometry success')

for order in ('<', '>'):
    def word(n):
        return struct.pack(order+'I', n)
    def body(kind, *items):
        count = b'' if kind == 1 else word(len(items))
        return bytes([order == '<']) + word(kind) + count + b''.join(items)
    xy = (1.25, -2.5)
    pair = struct.pack(order+'dd', *xy)
    point = body(1, pair)
    line = body(2, pair, pair)
    polygon = body(3, word(1)+pair, word(0))
    multi = body(4, point)
    for wkb, name, coords, parts in [
        (point, 'Point', xy, ()),
        (line, 'LineString', (xy, xy), ()),
        (polygon, 'Polygon', ((xy,), ()), ()),
        (multi, 'MultiPoint', (xy,), (point,)),
        (body(5,line), 'MultiLineString', ((xy, xy),), (line,)),
        (body(6,polygon), 'MultiPolygon', (((xy,), ()),), (polygon,)),
        (body(7,multi,line), 'GeometryCollection', None, (multi,line)),
    ]:
        g = field(wkb)
        assert Geometry.from_wkb(wkb, 4326) == g
        assert Geometry.from_raw(struct.pack('<I', 4326) + wkb) == g
        assert g.geometry_type == name and g.srid == 4326 and g.wkb == wkb
        assert g.is_empty is False and not gc.get_referents(g)
        assert g.coordinates == coords and g.coordinates is g.coordinates
        assert len(gc.get_referents(g)) == 1
        children = g.geometries
        assert children is g.geometries and tuple(c.wkb for c in children) == parts
        assert all(c.srid == 4326 and shares_storage(g,c) and not c.is_empty for c in children)
        assert sorted(map(id,gc.get_referents(g))) == sorted(map(id,(g.coordinates, children)))
        same = field(wkb)
        assert same == g and not (same != g) and hash(same) == hash(g)
        assert same != field(wkb, 0) and same != field(body(7))
        assert g.__eq__(1) is NotImplemented and g.__ne__(1) is NotImplemented
        assert all(getattr(g,m)(same) is NotImplemented for m in ('__lt__','__gt__','__le__','__ge__'))
        assert repr(g) == f\"Geometry(type='{name}', srid=4326, wkb_len={len(wkb)})\"
        try:
            g.srid = 1
        except AttributeError:
            pass
        else:
            raise AssertionError('mutable geometry')
    child = g.geometries[0]
    del g, children
    gc.collect()
    assert child.geometries[0].wkb == point and child.geometries[0].coordinates == xy
    empty = [body(k) for k in range(2,8)]
    nested = field(body(7,*empty,body(3,word(0)),body(5,body(2)),body(7,body(7))))
    assert nested.is_empty and all(c.is_empty for c in nested.geometries)
    assert [c.coordinates for c in nested.geometries] == [(),(),(),(),(),None,((),),((),),None]
    nan = field(body(1,struct.pack(order+'dd',math.nan,0.0)))
    assert not nan.is_empty and math.isnan(nan.coordinates[0]) and nan == field(nan.wkb)
    fails(point[:-1], content)
    fails(point+b'!', content)
    fails(body(2,*([pair]*4096)), resource, 1024)
    deep = point
    for _ in range(depth):
        deep = body(7,deep)
    assert not field(deep).is_empty
    fails(body(7,deep), nesting)
", Some(&globals), None)
        })
    }

    #[test]
    fn factory_contract_and_child_borrow() -> PyResult<()> {
        Python::initialize();
        Python::attach(|py| {
            let globals = PyDict::new(py);
            globals.set_item("Geometry", py.get_type::<Geometry>())?;
            py.run(
                c"
import inspect, math, struct
def raises(expected, action, *args, **kwargs):
    try:
        action(*args, **kwargs)
    except expected:
        return
    raise AssertionError((action, expected))

class Bytes(bytes): pass
class Index:
    def __index__(self):
        raise AssertionError('unexpected index conversion')
class Int(int):
    __index__ = __int__ = Index.__index__

wkb, raw = Geometry.from_wkb, Geometry.from_raw
assert str(inspect.signature(wkb)) == '(wkb, srid=0)'
assert str(inspect.signature(raw)) == '(raw)'
point = struct.pack('>BIdd', 0, 1, math.nan, math.inf)
empty = struct.pack('<BII', 1, 7, 0)
assert wkb(point).srid == 0 and wkb(empty).is_empty
for srid in (4326, 3857, 3035, 2**32-1):
    data = struct.pack('<I', srid) + point
    g = raw(raw=data)
    assert g == wkb(wkb=point, srid=Int(srid))
    assert g.srid == srid and g.wkb == point
    assert g.srid.to_bytes(4, 'little') + g.wkb == data
    assert math.isnan(g.coordinates[0]) and g.coordinates[1] == math.inf
raises(TypeError, Geometry)
raises(TypeError, type, 'Derived', (Geometry,), {})
for value in (None, True, False, 1., Index()):
    raises(TypeError, wkb, point, value)
    raises(TypeError, wkb, point, srid=value)
for value in (-1, 2**32, 2**1024):
    raises(ValueError, wkb, point, value)
for build, valid in ((wkb, point), (raw, data)):
    for value in (None, Bytes(valid), bytearray(valid), memoryview(valid), Index()):
        raises(TypeError, build, value)
    for value in (b'', valid[:3], valid[:-1], valid+b'!'):
        raises(ValueError, build, value)
    prefix = b'' if build is wkb else data[:4]
    level = struct.pack('<BII', 1, 7, 1)
    assert build(prefix + level*64 + empty).is_empty
    raises(ValueError, build, prefix + level*65 + empty)
parent = wkb(struct.pack('<BII', 1, 7, 2) + empty + point, 3035)
child = parent.geometries[1]
del parent
",
                Some(&globals),
                None,
            )?;
            let child = globals
                .get_item("child")?
                .unwrap()
                .cast_into::<Geometry>()?;
            let point = globals.get_item("point")?.unwrap().cast_into::<PyBytes>()?;
            assert_eq!(child.get().srid_and_wkb(), (3035, point.as_bytes()));
            assert_eq!(Arc::strong_count(&child.get().raw), 1);
            Ok(())
        })
    }

    #[test]
    fn invalid_srid_under_allocation_failure() -> PyResult<()> {
        // The first extraction error can initialize PyO3's cached diagnostic names.
        // Keep every input and allocation offset cold.
        for index in 0..7 {
            for offset in -1..=8 {
                if !crate::in_fresh_process(
                    "output::geometry::tests::invalid_srid_under_allocation_failure",
                    &format!("srid-{index}-{offset}"),
                ) {
                    continue;
                }
                Python::initialize();
                return Python::attach(|py| {
                    let module = PyModule::new(py, "sqlaero._sqlaero")?;
                    crate::_sqlaero(&module)?;
                    let globals = PyDict::new(py);
                    globals.set_item("Geometry", module.getattr("Geometry")?)?;
                    globals.set_item("index", index)?;
                    globals.set_item("offset", offset)?;
                    py.run(
                        c"
import _testcapi, struct
build = Geometry.from_wkb
point = struct.pack('<BIdd', 1, 1, 2., 3.)
srid = (-1, 2**32, 2**64 - 1, 2**100, None, True, '0')[index]
if index < 4:
    expected, message = ValueError, 'srid must be between 0 and 4294967295'
else:
    expected, message = TypeError, 'srid must be an int other than bool'
start, stop = _testcapi.set_nomemory, _testcapi.remove_mem_hooks
failure = None
if offset < 0:
    start(0)
else:
    start(offset, offset + 1)
try:
    build(point, srid)
except BaseException as exc:
    failure = exc
finally:
    stop()
if type(failure) is not MemoryError:
    assert type(failure) is expected, failure
    assert str(failure) == message, failure
",
                        Some(&globals),
                        None,
                    )
                });
            }
        }
        Ok(())
    }

    #[test]
    fn factory_allocation_failure_preserves_memory_error() -> PyResult<()> {
        Python::initialize();
        Python::attach(|py| {
            let globals = PyDict::new(py);
            globals.set_item("Geometry", py.get_type::<Geometry>())?;
            py.run(
                c"
import _testcapi, struct
start, stop = _testcapi.set_nomemory, _testcapi.remove_mem_hooks
point = struct.pack('<BIdd', 1, 1, 2., 3.)
for build, data in ((Geometry.from_wkb, point), (Geometry.from_raw, bytes(4)+point)):
    expected = build(data)
    failure = None
    start(0, 1)
    try:
        build(data)
    except BaseException as exc:
        failure = type(exc)
    finally:
        stop()
    assert failure is MemoryError, failure
    assert build(data) == expected
",
                Some(&globals),
                None,
            )
        })
    }

    #[cfg(unix)]
    #[test]
    fn pending_scan_checks_sigint_before_invalid_tail() -> PyResult<()> {
        use std::process::Command;
        // Initialize Python on this test thread and isolate the process signal handler.
        const CHILD: &str = "SQLAERO_GEOMETRY_SIGNAL_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let output = Command::new(std::env::current_exe()?)
                .args([
                    "--exact",
                    "output::geometry::tests::pending_scan_checks_sigint_before_invalid_tail",
                    "--nocapture",
                ])
                .env(CHILD, "1")
                .output()?;
            assert!(output.status.success(), "{output:?}");
            assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
            return Ok(());
        }
        Python::initialize();
        Python::attach(|py| {
            py.run(
                c"import signal; signal.signal(signal.SIGINT, signal.default_int_handler)",
                None,
                None,
            )?;
            let mut rings = vec![1, 3, 0, 0, 0];
            rings.extend_from_slice(&65536_u32.to_le_bytes());
            rings.resize(rings.len() + 65536 * 4, 0);

            let mut tree = vec![0; 4]; // MySQL SRID
            let collection = |count: u32| {
                let mut header = [1, 7, 0, 0, 0, 0, 0, 0, 0];
                header[5..].copy_from_slice(&count.to_le_bytes());
                header
            };
            tree.extend_from_slice(&collection(1024));
            for _ in 0..1024 {
                for _ in 1..MAX_GEOMETRY_DEPTH {
                    tree.extend_from_slice(&collection(1));
                }
                tree.extend_from_slice(&collection(0));
            }
            for (mut data, srid) in [(rings, Some(0)), (tree, None)] {
                assert!(
                    Geometry::from_input(PyBytes::new(py, &data).as_any(), srid)?
                        .get()
                        .is_empty
                );
                // A check delayed until copying would see ValueError first.
                data.push(255);
                let input = PyBytes::new(py, &data);
                assert!(
                    Command::new("/bin/kill")
                        .arg("-INT")
                        .arg(std::process::id().to_string())
                        .status()?
                        .success()
                );
                let err = Geometry::from_input(input.as_any(), srid).err().unwrap();
                assert!(
                    err.is_instance_of::<pyo3::exceptions::PyKeyboardInterrupt>(py),
                    "{err}"
                );
            }
            Ok(())
        })
    }
}
