#![deny(unsafe_code)]

//! Immutable row geometries share independently owned WKB. Connection quota covers construction only.

use crate::control::{self, Checkpoint, WORK_BYTES};
use crate::errors;
use crate::py_util::{
    bytes, float_f64, int_u64, once_try_init, tuple_from_ready_vec, tuple_from_values,
};
use pyo3::class::{PyTraverseError, PyVisit, basic::CompareOp};
use pyo3::prelude::*;
use pyo3::types::{PyBool, PyInt, PyString};
use sqlaero_core::memory::{Buffer, Scope};
use sqlaero_core::result::geometry::{
    GeometryKind, ParsedGeometry, children, coordinate_sequences,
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
        let object = Bound::new(
            py,
            Self {
                srid: parsed.srid,
                kind: parsed.kind,
                is_empty: parsed.is_empty,
                raw: Arc::new(bytes),
                span: 0..wkb.len(),
                coords_cache: OnceLock::new(),
                geoms_cache: OnceLock::new(),
            },
        )?;
        drop(reservation);
        Ok(object.into_any())
    }

    fn wkb_bytes(&self) -> &[u8] {
        &self.raw[self.span.clone()]
    }
}

// Core iterators over rings and children have no exact length. Stage only
// final references so a count pass never has to rescan a whole subtree.
fn collect_tuple<'py, T>(
    py: Python<'py>,
    items: impl Iterator<Item = T>,
    mut make: impl FnMut(T) -> PyResult<Bound<'py, PyAny>>,
) -> PyResult<Bound<'py, PyAny>> {
    let mut values = Vec::new();
    for (index, item) in items.enumerate() {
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
        Polygon => collect_tuple(py, sequences, line),
        MultiPoint | MultiLineString | MultiPolygon => {
            collect_tuple(py, children(wkb), |(child, range)| {
                coordinates_for(py, child, &wkb[range])
            })
        }
        GeometryCollection => Ok(py.None().into_bound(py)),
    }
}

// Only validated trees reach this walk, so recursion is bounded by the core
// depth limit. A polygon with rings or a collection with children can be empty.
fn empty(py: Python<'_>, wkb: &[u8]) -> PyResult<bool> {
    for (index, sequence) in coordinate_sequences(wkb).enumerate() {
        if index != 0 && index.is_multiple_of(256) {
            py.check_signals()?;
        }
        if sequence.pairs().len() != 0 {
            return Ok(false);
        }
    }
    for (index, (_, range)) in children(wkb).enumerate() {
        if index.is_multiple_of(256) {
            py.check_signals()?;
        }
        if !empty(py, &wkb[range])? {
            return Ok(false);
        }
    }
    Ok(true)
}

#[pymethods]
impl Geometry {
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
            collect_tuple(py, children(wkb), |(kind, range)| {
                Bound::new(
                    py,
                    Self {
                        srid: self.srid,
                        kind,
                        is_empty: empty(py, &wkb[range.clone()])?,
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
        (self.srid, self.wkb_bytes()).hash(&mut hash);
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
g = decode(struct.pack('<IBIdd', 4326, 1, 1, 1., 2.), 100000)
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
}
