//! Structural validation and borrowed views of two-dimensional MySQL geometries.
#![deny(unsafe_code)]

use GeometryError::{Malformed, NestingDepth};
use std::ops::Range;

/// Maximum number of enclosing WKB containers, with the root at depth zero.
pub const MAX_GEOMETRY_DEPTH: usize = 64;

/// Standard two-dimensional WKB type codes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum GeometryKind {
    /// A single XY pair.
    Point = 1,
    /// A sequence of XY pairs.
    LineString = 2,
    /// A sequence of rings.
    Polygon = 3,
    /// A collection of points.
    MultiPoint = 4,
    /// A collection of line strings.
    MultiLineString = 5,
    /// A collection of polygons.
    MultiPolygon = 6,
    /// A collection with unrestricted child kinds.
    GeometryCollection = 7,
}

impl GeometryKind {
    /// Return the standard geometry name.
    #[must_use]
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::Point => "Point",
            Self::LineString => "LineString",
            Self::Polygon => "Polygon",
            Self::MultiPoint => "MultiPoint",
            Self::MultiLineString => "MultiLineString",
            Self::MultiPolygon => "MultiPolygon",
            Self::GeometryCollection => "GeometryCollection",
        }
    }

    fn child_kind(self) -> Option<Self> {
        match self {
            Self::MultiPoint => Some(Self::Point),
            Self::MultiLineString => Some(Self::LineString),
            Self::MultiPolygon => Some(Self::Polygon),
            _ => None,
        }
    }
}

/// Metadata for one validated MySQL field.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParsedGeometry {
    /// Little-endian spatial reference identifier.
    pub srid: u32,
    /// Root WKB type.
    pub kind: GeometryKind,
    /// Offset of the unmodified WKB, zero for pure WKB.
    pub wkb_offset: usize,
    /// True when no coordinate pairs occur anywhere in this geometry.
    pub is_empty: bool,
}

/// Structural errors kept distinct for the output boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum GeometryError {
    /// The configured nesting limit was exceeded.
    #[error("MySQL geometry exceeds the nesting limit")]
    NestingDepth,
    /// Invalid framing, byte order, type, count or extent.
    #[error("malformed MySQL geometry")]
    Malformed,
}

#[derive(Clone, Copy)]
enum Order {
    Little,
    Big,
}

impl Order {
    fn word(self, input: &mut &[u8]) -> Result<u32, GeometryError> {
        let (&bytes, rest) = input.split_first_chunk::<4>().ok_or(Malformed)?;
        *input = rest;
        Ok(match self {
            Self::Little => u32::from_le_bytes(bytes),
            Self::Big => u32::from_be_bytes(bytes),
        })
    }

    fn count(self, input: &mut &[u8], minimum: usize) -> Result<usize, GeometryError> {
        let n = self.word(input)? as usize;
        if n > input.len() / minimum {
            return Err(Malformed);
        }
        Ok(n)
    }

    fn number(self, bytes: [u8; 8]) -> f64 {
        match self {
            Self::Little => f64::from_le_bytes(bytes),
            Self::Big => f64::from_be_bytes(bytes),
        }
    }
}

fn header(input: &mut &[u8]) -> Result<(Order, GeometryKind), GeometryError> {
    let order = match input.split_off_first() {
        Some(0) => Order::Big,
        Some(1) => Order::Little,
        _ => return Err(Malformed),
    };
    let kind = match order.word(input)? {
        1 => GeometryKind::Point,
        2 => GeometryKind::LineString,
        3 => GeometryKind::Polygon,
        4 => GeometryKind::MultiPoint,
        5 => GeometryKind::MultiLineString,
        6 => GeometryKind::MultiPolygon,
        7 => GeometryKind::GeometryCollection,
        _ => return Err(Malformed),
    };
    Ok((order, kind))
}

/// One borrowed point, line string or polygon ring in wire order.
#[derive(Clone, Copy)]
pub struct Coordinates<'a> {
    order: Order,
    bytes: &'a [u8],
}

impl Coordinates<'_> {
    /// Iterate XY pairs without converting or normalizing coordinate values.
    pub fn pairs(&self) -> impl ExactSizeIterator<Item = (f64, f64)> + '_ {
        let (words, _) = self.bytes.as_chunks::<8>();
        let (pairs, _) = words.as_chunks::<2>();
        pairs
            .iter()
            .map(|[x, y]| (self.order.number(*x), self.order.number(*y)))
    }
}

fn sequence<'a>(
    input: &mut &'a [u8],
    order: Order,
    kind: GeometryKind,
) -> Result<Coordinates<'a>, GeometryError> {
    let count = if kind == GeometryKind::Point {
        1
    } else {
        order.count(input, 16)?
    };
    let bytes = input
        .split_off(..count.checked_mul(16).ok_or(Malformed)?)
        .ok_or(Malformed)?;
    Ok(Coordinates { order, bytes })
}

fn sequence_count(
    input: &mut &[u8],
    order: Order,
    kind: GeometryKind,
) -> Result<usize, GeometryError> {
    match kind {
        GeometryKind::Point | GeometryKind::LineString => Ok(1),
        GeometryKind::Polygon => order.count(input, 4),
        _ => Ok(0),
    }
}

/// Iterate the coordinate sequences of validated pure WKB. A point or line
/// yields one sequence, a polygon yields its rings, and containers use children.
pub fn coordinate_sequences(mut wkb: &[u8]) -> impl Iterator<Item = Coordinates<'_>> {
    header(&mut wkb).into_iter().flat_map(move |(order, kind)| {
        let count = sequence_count(&mut wkb, order, kind).unwrap_or(0);
        (0..count).map_while(move |_| sequence(&mut wkb, order, kind).ok())
    })
}

/// Result of one bounded scan window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScanProgress {
    /// More structure remains to be checked.
    Pending,
    /// One complete geometry has been validated.
    Complete(ParsedGeometry),
}

/// Allocation-free structural scanner. Discard the scanner after an error.
pub struct WkbScanner<'a> {
    input: &'a [u8],
    parsed: ParsedGeometry,
    stack: [(usize, Option<GeometryKind>); MAX_GEOMETRY_DEPTH],
    max_depth: usize,
    depth: usize,
    rings: usize,
    ring_order: Order,
}

impl<'a> WkbScanner<'a> {
    /// Read the root header and count of one pure WKB geometry.
    ///
    /// # Errors
    /// Rejects an invalid root or nesting beyond the configured limit.
    pub fn new(wkb: &'a [u8], max_depth: usize) -> Result<Self, GeometryError> {
        Self::from_body(wkb, max_depth, 0, 0)
    }

    fn from_body(
        mut wkb: &'a [u8],
        max_depth: usize,
        srid: u32,
        wkb_offset: usize,
    ) -> Result<Self, GeometryError> {
        let (order, kind) = header(&mut wkb)?;
        let mut scanner = Self {
            input: wkb,
            parsed: ParsedGeometry {
                srid,
                kind,
                wkb_offset,
                is_empty: true,
            },
            stack: [(0, None); MAX_GEOMETRY_DEPTH],
            max_depth,
            depth: 0,
            rings: 0,
            ring_order: order,
        };
        scanner.begin(order, kind)?;
        Ok(scanner)
    }

    /// Read a little-endian SRID followed by the root WKB header.
    ///
    /// # Errors
    /// Rejects a truncated SRID or invalid root.
    pub fn new_mysql(mut raw: &'a [u8], max_depth: usize) -> Result<Self, GeometryError> {
        let srid = Order::Little.word(&mut raw)?;
        Self::from_body(raw, max_depth, srid, 4)
    }

    fn begin(&mut self, order: Order, kind: GeometryKind) -> Result<(), GeometryError> {
        match kind {
            GeometryKind::Point | GeometryKind::LineString => {
                self.parsed.is_empty &= sequence(&mut self.input, order, kind)?.bytes.is_empty();
            }
            GeometryKind::Polygon => {
                self.rings = sequence_count(&mut self.input, order, kind)?;
                self.ring_order = order;
            }
            _ => {
                let count = order.count(&mut self.input, 9)?;
                if count != 0 {
                    if self.depth >= self.max_depth {
                        return Err(NestingDepth);
                    }
                    *self.stack.get_mut(self.depth).ok_or(NestingDepth)? =
                        (count, kind.child_kind());
                    self.depth += 1;
                }
            }
        }
        Ok(())
    }

    // Charge each ring, child and stack pop separately, even in empty trees.
    fn advance(&mut self, budget: &mut usize) -> Result<ScanProgress, GeometryError> {
        while *budget != 0 && (self.rings != 0 || self.depth != 0) {
            *budget -= 1;
            if self.rings != 0 {
                self.parsed.is_empty &=
                    sequence(&mut self.input, self.ring_order, GeometryKind::Polygon)?
                        .bytes
                        .is_empty();
                self.rings -= 1;
            } else {
                let (remaining, expected) = &mut self.stack[self.depth - 1];
                if *remaining == 0 {
                    self.depth -= 1;
                    continue;
                }
                *remaining -= 1;
                let (order, kind) = header(&mut self.input)?;
                if expected.is_some_and(|required| required != kind) {
                    return Err(Malformed);
                }
                self.begin(order, kind)?;
            }
        }
        if self.depth == 0 && self.rings == 0 {
            Ok(ScanProgress::Complete(self.parsed))
        } else {
            Ok(ScanProgress::Pending)
        }
    }

    /// Consume at most max_steps rings, child nodes or stack pops.
    ///
    /// # Errors
    /// Reports excessive nesting separately from malformed or trailing bytes.
    pub fn step(&mut self, mut max_steps: usize) -> Result<ScanProgress, GeometryError> {
        let progress = self.advance(&mut max_steps)?;
        if matches!(progress, ScanProgress::Complete(_)) && !self.input.is_empty() {
            return Err(Malformed);
        }
        Ok(progress)
    }

    fn finish(mut self) -> Result<ParsedGeometry, GeometryError> {
        loop {
            if let ScanProgress::Complete(parsed) = self.step(usize::MAX)? {
                return Ok(parsed);
            }
        }
    }
}

/// Validate exactly one pure WKB tree without interpreting coordinates.
///
/// # Errors
/// Reports excessive nesting separately from malformed or trailing bytes.
pub fn validate_wkb(wkb: &[u8], max_depth: usize) -> Result<ParsedGeometry, GeometryError> {
    WkbScanner::new(wkb, max_depth)?.finish()
}

/// Validate an SRID and exactly one WKB tree. Coordinates are opaque here.
///
/// # Errors
/// Reports excessive nesting separately from malformed or trailing bytes.
pub fn validate_mysql_geometry(
    raw: &[u8],
    max_depth: usize,
) -> Result<ParsedGeometry, GeometryError> {
    WkbScanner::new_mysql(raw, max_depth)?.finish()
}

/// Events from a bounded walk over a validated parent's direct children.
#[derive(Debug, PartialEq, Eq)]
pub enum ChildProgress {
    /// A full work window elapsed, even if its last step finished a child.
    Pending,
    /// Kind, parent-relative WKB span and emptiness of one complete child.
    Child(GeometryKind, Range<usize>, bool),
}

/// Scan validated pure WKB in windows shared across siblings. Iterator
/// exhaustion marks completion. A zero window is treated as one step.
pub fn scan_children(mut wkb: &[u8], window: usize) -> impl Iterator<Item = ChildProgress> {
    let length = wkb.len();
    let mut count = match header(&mut wkb) {
        Ok((_, GeometryKind::Point | GeometryKind::LineString | GeometryKind::Polygon))
        | Err(_) => 0,
        Ok((order, _)) => order.count(&mut wkb, 9).unwrap_or(0),
    };
    let window = window.max(1);
    let mut budget = window;
    let mut current = None;
    std::iter::from_fn(move || {
        if budget == 0 {
            budget = window;
            return Some(ChildProgress::Pending);
        }
        if count == 0 {
            return None;
        }
        if current.is_none() {
            // The parent already occupies one enclosing container.
            current = Some(WkbScanner::new(wkb, MAX_GEOMETRY_DEPTH - 1).ok()?);
            budget -= 1;
        }
        let scanner = current.as_mut()?;
        match scanner.advance(&mut budget).ok()? {
            ScanProgress::Pending => {
                budget = window;
                Some(ChildProgress::Pending)
            }
            ScanProgress::Complete(parsed) => {
                let start = length - wkb.len();
                wkb = scanner.input;
                current = None;
                count -= 1;
                Some(ChildProgress::Child(
                    parsed.kind,
                    start..length - wkb.len(),
                    parsed.is_empty,
                ))
            }
        }
    })
}

/// Iterate immediate children of validated pure WKB. Each range includes its
/// own order and type and is relative to the supplied slice, without an SRID.
pub fn children(wkb: &[u8]) -> impl Iterator<Item = (GeometryKind, Range<usize>)> {
    scan_children(wkb, usize::MAX).filter_map(|event| match event {
        ChildProgress::Child(kind, span, _) => Some((kind, span)),
        ChildProgress::Pending => None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use GeometryKind::*;

    fn word(n: u32, little: bool) -> [u8; 4] {
        if little {
            n.to_le_bytes()
        } else {
            n.to_be_bytes()
        }
    }

    fn wkb(kind: GeometryKind, little: bool, parts: &[&[u8]]) -> Vec<u8> {
        let mut bytes = vec![u8::from(little)];
        bytes.extend(word(kind as u32, little));
        if kind != Point {
            bytes.extend(word(parts.len() as u32, little));
        }
        for part in parts {
            bytes.extend_from_slice(part);
        }
        bytes
    }

    fn field(body: &[u8]) -> Vec<u8> {
        [4326_u32.to_le_bytes().as_slice(), body].concat()
    }

    #[test]
    fn sibling_windows_charge_headers_rings_and_pops() {
        use ChildProgress::{Child, Pending};
        let polygon = wkb(Polygon, false, &[&[0; 4][..]; 3]);
        let point = wkb(Point, true, &[&[0; 16]]);
        let nested = wkb(GeometryCollection, true, &[&polygon]);
        let root = wkb(
            GeometryCollection,
            false,
            &[&polygon, &point, &polygon, &nested],
        );
        let events = scan_children(&root, 5).collect::<Vec<_>>();
        assert_eq!(
            events,
            [
                Child(Polygon, 9..30, true),
                Child(Point, 30..51, false),
                Pending,
                Child(Polygon, 51..72, true),
                Pending,
                Child(GeometryCollection, 72..102, true),
                Pending,
            ]
        );
        assert_eq!(
            children(&root).collect::<Vec<_>>(),
            [
                (Polygon, 9..30),
                (Point, 30..51),
                (Polygon, 51..72),
                (GeometryCollection, 72..102),
            ]
        );
        let full = wkb(Polygon, true, &[&[0; 4][..]; 255]);
        let siblings = wkb(MultiPolygon, false, &[full.as_slice(); 256]);
        assert_eq!(
            scan_children(&siblings, 256)
                .filter(|e| *e == Pending)
                .count(),
            256
        );
    }

    #[test]
    fn child_prefix_counts_the_parent_but_not_an_empty_leaf() {
        for mut body in [
            wkb(Point, true, &[&[0; 16]]),
            wkb(GeometryCollection, false, &[]),
        ] {
            for _ in 0..64 {
                body = wkb(GeometryCollection, true, &[&body]);
            }
            let parsed = validate_wkb(&body, 64).unwrap();
            assert_eq!(
                scan_children(&body, 1).find(|e| *e != ChildProgress::Pending),
                Some(ChildProgress::Child(
                    GeometryCollection,
                    9..body.len(),
                    parsed.is_empty
                ))
            );
            let deep = wkb(GeometryCollection, true, &[&body]);
            assert_eq!(validate_wkb(&deep, 64), Err(NestingDepth));
            assert_eq!(children(&deep).next(), None);
        }
    }

    #[test]
    fn windows_bound_empty_rings_and_deep_empty_collections() {
        let empty = wkb(GeometryCollection, false, &[]);
        let polygon = wkb(Polygon, true, &vec![&[0; 4][..]; 100_000]);
        let mut tree = wkb(GeometryCollection, true, &vec![empty.as_slice(); 100_000]);
        for _ in 1..64 {
            tree = wkb(GeometryCollection, false, &[&tree]);
        }
        assert_eq!(
            validate_wkb(&wkb(GeometryCollection, true, &[&tree]), 64),
            Err(NestingDepth)
        );
        for body in [polygon, tree] {
            let parsed = validate_wkb(&body, 64).unwrap();
            assert_eq!(
                (parsed.srid, parsed.wkb_offset, parsed.is_empty),
                (0, 0, true)
            );
            let raw = field(&body);
            let mut scanner = WkbScanner::new_mysql(&raw, 64).unwrap();
            assert_eq!(scanner.step(0).unwrap(), ScanProgress::Pending);
            for _ in 0..999 {
                assert_eq!(scanner.step(100).unwrap(), ScanProgress::Pending);
            }
            assert_eq!(
                scanner.step(300).unwrap(),
                ScanProgress::Complete(ParsedGeometry {
                    srid: 4326,
                    wkb_offset: 4,
                    ..parsed
                })
            );
        }
    }

    #[test]
    fn all_kinds_preserve_local_order_and_child_ranges() {
        for le in [false, true] {
            let xy = [1.25_f64, -2.5].map(|n| if le { n.to_le_bytes() } else { n.to_be_bytes() });
            let pair = xy.as_flattened();
            let point = wkb(Point, le, &[pair]);
            let line = wkb(LineString, le, &[pair, pair]);
            // Deliberately short and unclosed rings are a topology concern.
            let ring = [word(1, le).as_slice(), pair].concat();
            let polygon = wkb(Polygon, le, &[&ring, &ring]);
            for (kind, body, sizes) in [
                (Point, &point, &[1][..]),
                (LineString, &line, &[2][..]),
                (Polygon, &polygon, &[1, 1][..]),
            ] {
                let parsed = validate_mysql_geometry(&field(body), 0).unwrap();
                assert_eq!(
                    parsed,
                    ParsedGeometry {
                        srid: 4326,
                        kind,
                        wkb_offset: 4,
                        is_empty: false
                    }
                );
                let mut sequences = coordinate_sequences(body);
                for &size in sizes {
                    let view = sequences.next().unwrap();
                    assert_eq!(view.pairs().len(), size);
                    assert!(view.pairs().all(|p| p == (1.25, -2.5)));
                }
                assert!(sequences.next().is_none());
                assert!(children(body).next().is_none());
            }
            for (kind, child_kind, child, bad) in [
                (MultiPoint, Point, &point, &line),
                (MultiLineString, LineString, &line, &polygon),
                (MultiPolygon, Polygon, &polygon, &point),
                (GeometryCollection, Point, &point, &point),
            ] {
                let body = wkb(kind, !le, &[child, child]);
                let raw = field(&body);
                let parsed = validate_mysql_geometry(&raw, 1).unwrap();
                assert_eq!(parsed.kind, kind);
                assert!(!parsed.is_empty);
                assert_eq!(
                    children(&body).collect::<Vec<_>>(),
                    [
                        (child_kind, 9..9 + child.len()),
                        (child_kind, 9 + child.len()..body.len())
                    ]
                );
                for (_, range) in children(&body) {
                    assert_eq!(&body[range], child);
                }
                for end in 0..raw.len() {
                    assert_eq!(validate_mysql_geometry(&raw[..end], 64), Err(Malformed));
                }
                if kind != GeometryCollection {
                    assert_eq!(
                        validate_mysql_geometry(&field(&wkb(kind, le, &[child, bad])), 64),
                        Err(Malformed)
                    );
                }
            }
            let multi = wkb(MultiPoint, !le, &[&point]);
            let collection = wkb(GeometryCollection, le, &[&multi, &polygon]);
            assert_eq!(
                validate_mysql_geometry(&field(&collection), 2)
                    .unwrap()
                    .kind,
                GeometryCollection
            );
            let mut iter = children(&collection);
            let (_, range) = iter.next().unwrap();
            assert_eq!(&collection[range], multi);
            let (_, range) = iter.next().unwrap();
            assert_eq!(&collection[range], polygon);
            assert!(iter.next().is_none());
        }
    }

    #[test]
    fn empty_counts_and_nan_are_valid_without_topology_checks() {
        for kind in [
            LineString,
            Polygon,
            MultiPoint,
            MultiLineString,
            MultiPolygon,
            GeometryCollection,
        ] {
            let body = wkb(kind, true, &[]);
            assert!(validate_mysql_geometry(&field(&body), 0).unwrap().is_empty);
            let nested = wkb(GeometryCollection, false, &[&body]);
            assert!(
                validate_mysql_geometry(&field(&nested), 1)
                    .unwrap()
                    .is_empty
            );
        }
        let point = wkb(
            Point,
            true,
            &[&f64::NAN.to_le_bytes(), &(-0.0_f64).to_le_bytes()],
        );
        assert!(!validate_mysql_geometry(&field(&point), 0).unwrap().is_empty);
        let (x, y) = coordinate_sequences(&point)
            .next()
            .unwrap()
            .pairs()
            .next()
            .unwrap();
        assert!(x.is_nan());
        assert_eq!(y.to_bits(), (-0.0_f64).to_bits());
    }

    #[test]
    fn depth_is_bounded_and_malformed_framing_is_rejected() {
        let mut nested = wkb(Point, true, &[&[0; 16]]);
        for _ in 0..MAX_GEOMETRY_DEPTH {
            nested = wkb(GeometryCollection, true, &[&nested]);
        }
        assert!(validate_mysql_geometry(&field(&nested), MAX_GEOMETRY_DEPTH).is_ok());
        assert_eq!(
            validate_mysql_geometry(&field(&nested), MAX_GEOMETRY_DEPTH - 1),
            Err(NestingDepth)
        );
        let deep = wkb(GeometryCollection, true, &[&nested]);
        assert_eq!(
            validate_mysql_geometry(&field(&deep), MAX_GEOMETRY_DEPTH),
            Err(NestingDepth)
        );
        let point = wkb(Point, true, &[&[0; 16]]);
        for code in [0, 8, 1001, 0x8000_0001, 0x4000_0001, 0x2000_0001] {
            let mut raw = field(&point);
            raw[5..9].copy_from_slice(&word(code, true));
            assert_eq!(validate_mysql_geometry(&raw, 64), Err(Malformed));
        }
        let mut raw = field(&point);
        raw[4] = 2;
        assert_eq!(validate_mysql_geometry(&raw, 64), Err(Malformed));
        raw[4] = 1;
        raw.push(0);
        assert_eq!(validate_mysql_geometry(&raw, 64), Err(Malformed));
        for kind in [LineString, Polygon, MultiPoint, GeometryCollection] {
            let mut raw = field(&wkb(kind, true, &[]));
            raw[9..].copy_from_slice(&u32::MAX.to_le_bytes());
            assert_eq!(validate_mysql_geometry(&raw, 64), Err(Malformed));
        }
    }
}
