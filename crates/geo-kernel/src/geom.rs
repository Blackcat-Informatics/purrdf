// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The geometry model: exact coordinates, the seven OGC geometry kinds, and the
//! coordinate reference system a literal was written in.
//!
//! # Coordinates are exact, and they never pass through a float
//!
//! Every ordinate is a [`Rat`] — an exact rational — built by reading the
//! literal's decimal text **directly** into a numerator and a denominator. There
//! is no `str::parse::<f64>()` anywhere on the ingest path, so a coordinate is
//! never rounded on the way in and two spellings of the same number
//! (`1.5`, `1.50`, `15e-1`) produce the identical value. Together with
//! [`crate::exact`]'s integer-only arithmetic this is the whole of the crate's
//! determinism argument: every geometric decision is a comparison of exact
//! rationals, integer arithmetic is fully specified by Rust on every target, and
//! so a native answer and a `wasm32-unknown-unknown` answer are equal by
//! construction rather than by luck.
//!
//! # Dimension is a property of the geometry, not of a coordinate
//!
//! WKT writes the dimension once, in the tag (`POINT Z (1 2 3)`), and it governs
//! every coordinate in the geometry — including a geometry with no coordinates at
//! all (`POINT Z EMPTY`). So [`Geometry`] carries a [`CoordDim`] beside its body
//! rather than letting each [`Coord`] decide for itself, and
//! [`Geometry::new`] refuses a body whose coordinates disagree with it. A model
//! that let one coordinate be `XY` and its neighbour `XYZ` would make
//! `geof:coordinateDimension` a question with no answer.
//!
//! # Structural validity is checked; geometric validity is not
//!
//! Construction refuses what the OGC Simple Features grammar refuses *structurally*
//! — a line with one point, an unclosed ring, a polygon ring with fewer than four
//! positions — because those are not geometries at all and every downstream
//! algorithm would have to invent a meaning for them. It deliberately does NOT
//! refuse a geometry that is merely *invalid*: a self-intersecting polygon, a ring
//! wound the wrong way, a line that doubles back. Those are well-formed geometries
//! that the specification has predicates *about* ([`crate::measure`]'s
//! `is_simple`), and refusing them at parse time would reject data a conforming
//! store is required to carry.

use core::fmt;

use crate::error::GeoError;
use crate::exact::Rat;

// ---------------------------------------------------------------------------
// Coordinate reference system
// ---------------------------------------------------------------------------

/// The coordinate reference system a geometry's ordinates are expressed in,
/// as the IRI that named it.
///
/// A name identifies carrier axes and source interpretation. Explicit planar
/// operations require matching carrier names. Geographic metrics resolve names
/// through [`crate::GeoProfile`], which validates declared references and actual
/// coordinate-operation chains before combining physical coordinates.
///
/// Standard WKT without a prefix and standard GeoJSON use OGC CRS84: WGS84
/// longitude/latitude. Every other carrier requires an explicit reference or
/// operation registration; a name never infers a datum change or projection.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Crs(purrdf_lex::allocation::SharedText);

impl thin_rust_error::StructuredError for Crs {
    thin_rust_error::error_visit! {
        @tuple self (_owner) => "coordinate-reference" { "iri" => Identifier(self.as_str()) }
    }
}

impl Crs {
    /// Actual owned identifier String capacity, excluding the enclosing value.
    /// Admission callers count it before retaining or copying the identifier.
    #[must_use]
    pub fn retained_text_bytes(&self) -> usize {
        self.0.owned_capacity()
    }

    /// The system named by `iri`.
    ///
    /// # Errors
    ///
    /// [`GeoError::CrsConfiguration`] if `iri` is empty. An empty IRI names no system and
    /// would make every CRS comparison below succeed against every other empty
    /// one, which is the silent-agreement failure this type exists to prevent.
    ///
    /// [`GeoError::CrsConfiguration`] if `iri` is not an absolute IRI reference: OGC
    /// 22-047r1's `wktLiteral` requirement is that the prefix be "a valid
    /// absolute IRI, as defined in [RFC 3987], enclosed in angled brackets", so a
    /// value with no scheme, or one carrying whitespace or control characters, is
    /// refused here rather than stored.
    ///
    /// Emptiness alone was not enough, and the gap was one space wide. `< >` and
    /// `< http://example.org/crs/planar >` were accepted verbatim, and each
    /// caused a failure that pointed somewhere else: the padded form never
    /// compares equal to the identical-looking declared system, so
    /// [`unit_of`](crate::vocab::GeoVocab::unit_of) reports a unit the caller
    /// plainly *did* declare as undeclared; and the writer re-emits the stored
    /// bytes, producing a `geo:wktLiteral` no conformant consumer can read.
    pub fn new(iri: impl Into<String>) -> Result<Self, GeoError> {
        let iri = iri.into();
        Self::validate(&iri, None)?;
        crate::carrier::resident_owned_text(iri).map(Self)
    }

    pub(crate) fn from_admitted(text: purrdf_lex::allocation::SharedText) -> Self {
        Self(text)
    }

    /// Read the same absolute-IRI law under an original native source account,
    /// then retain its immutable text through the native observer's owner.
    ///
    /// # Errors
    /// Preserves exact original IRI diagnostics and physical/source refusal.
    pub fn new_with_storage(
        iri: &str,
        observer: &mut dyn crate::MetricWorkObserver,
        storage: &crate::carrier::CarrierStorage<'_>,
    ) -> Result<Self, GeoError> {
        Self::validate(iri, Some(storage))?;
        observer.retain_text(iri).map(Self)
    }

    /// Only the crate's fixed official IRI declarations use this allocation-free
    /// constructor. Caller text always goes through the original IRI scanner.
    pub(crate) const fn declared_standard(iri: &'static str) -> Self {
        Self(purrdf_lex::allocation::SharedText::from_static(iri))
    }

    pub(crate) fn validate(
        iri: &str,
        storage: Option<&crate::carrier::CarrierStorage<'_>>,
    ) -> Result<(), GeoError> {
        use purrdf_iri::{IriError, IriReadError};
        // The same RFC 3987 scanner used by BaseIri, without a parsed source
        // copy. Its exact lexical cause stays in the original diagnostic.
        let result = crate::carrier::with_storage(storage, |memory| {
            memory.try_scope(|memory| {
                if iri.is_empty() {
                    return memory
                        .boxed(crate::CrsError::Empty)
                        .map(|cause| Some(GeoError::CrsConfiguration(cause)));
                }
                let error = match purrdf_iri::is_absolute_with_memory(iri, memory) {
                    Ok(true) => return Ok(None),
                    Ok(false) => IriError::NonAbsoluteBase(memory.string(iri)?),
                    Err(IriReadError::Lexical(error)) => error,
                    Err(IriReadError::Storage(error)) => return Err(error),
                };
                let cause = crate::CrsError::Iri {
                    iri: memory.string(iri)?,
                    cause: error,
                };
                memory
                    .boxed(cause)
                    .map(|cause| Some(GeoError::CrsConfiguration(cause)))
            })
        })
        .map_err(GeoError::Storage)?;
        match result {
            Some(error) => Err(error),
            None => Ok(()),
        }
    }

    /// The IRI, byte-exact.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Crs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

// ---------------------------------------------------------------------------
// Dimension
// ---------------------------------------------------------------------------

/// Which ordinates every coordinate of a geometry carries.
///
/// The four combinations OGC Simple Features admits: the two planar ordinates
/// always, plus an optional elevation `Z` and an optional measure `M`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub enum CoordDim {
    /// `x y` — the planar ordinates alone.
    #[default]
    Xy,
    /// `x y z` — with elevation.
    Xyz,
    /// `x y m` — with a measure but no elevation.
    Xym,
    /// `x y z m` — with both.
    Xyzm,
}

impl thin_rust_error::StructuredError for CoordDim {
    thin_rust_error::error_visit! {
        Xy => "coordinate-dimension-xy" {},
        Xyz => "coordinate-dimension-xyz" {},
        Xym => "coordinate-dimension-xym" {},
        Xyzm => "coordinate-dimension-xyzm" {},
    }
}

/// Each dimension's spellings, in declaration order: its name (`XYZ`) and its
/// WKT tag (`Z`). One table, so the two spellings of a dimension cannot drift.
const DIM_SPELLINGS: [(&str, &str); 4] = [("XY", ""), ("XYZ", "Z"), ("XYM", "M"), ("XYZM", "ZM")];

impl CoordDim {
    /// Whether an elevation ordinate is present.
    #[must_use]
    pub const fn has_z(self) -> bool {
        matches!(self, Self::Xyz | Self::Xyzm)
    }

    /// Whether a measure ordinate is present.
    #[must_use]
    pub const fn has_m(self) -> bool {
        matches!(self, Self::Xym | Self::Xyzm)
    }

    /// The number of ordinates one coordinate carries (2, 3 or 4).
    #[must_use]
    pub const fn ordinates(self) -> usize {
        2 + (self.has_z() as usize) + (self.has_m() as usize)
    }

    /// The dimension with the given optional ordinates present.
    #[must_use]
    pub const fn new(z: bool, m: bool) -> Self {
        match (z, m) {
            (false, false) => Self::Xy,
            (true, false) => Self::Xyz,
            (false, true) => Self::Xym,
            (true, true) => Self::Xyzm,
        }
    }

    /// The dimension's name as diagnostics spell it: `"XY"`, `"XYZ"`, `"XYM"` or
    /// `"XYZM"`, the OGC Simple Features (ISO 19125-1 §6.1.2.5) coordinate
    /// dimension names. The one spelling every geometry reader and writer uses
    /// when it reports a dimension mismatch.
    #[must_use]
    pub const fn name(self) -> &'static str {
        DIM_SPELLINGS[self as usize].0
    }

    /// The WKT dimension tag: `""`, `"Z"`, `"M"` or `"ZM"`.
    #[must_use]
    pub const fn wkt_tag(self) -> &'static str {
        DIM_SPELLINGS[self as usize].1
    }
}

// ---------------------------------------------------------------------------
// Coordinate
// ---------------------------------------------------------------------------

/// One position: two exact planar ordinates plus the optional elevation and
/// measure its geometry's [`CoordDim`] declares.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Coord {
    x: Rat,
    y: Rat,
    z: Option<Rat>,
    m: Option<Rat>,
}

impl thin_rust_error::StructuredError for Coord {
    thin_rust_error::error_visit! {
        @record self { x, y, z, m } => "coordinate" {
            "x" => Record(&self.x), "y" => Record(&self.y),
            "z" => Value(match &self.z {
                Some(value) => thin_rust_error::ErrorValue::Record(value),
                None => thin_rust_error::ErrorValue::Absent,
            }),
            "m" => Value(match &self.m {
                Some(value) => thin_rust_error::ErrorValue::Record(value),
                None => thin_rust_error::ErrorValue::Absent,
            })
        }
    }
}

impl Coord {
    /// A planar position.
    #[must_use]
    pub const fn xy(x: Rat, y: Rat) -> Self {
        Self {
            x,
            y,
            z: None,
            m: None,
        }
    }

    /// Move the planar ordinates without copying their original integer limbs.
    pub(crate) fn into_xy(self) -> (Rat, Rat) {
        (self.x, self.y)
    }

    /// Exchange planar carrier axes without copying limbs or changing storage.
    pub(crate) fn swap_xy(&mut self) {
        core::mem::swap(&mut self.x, &mut self.y);
    }

    /// A position with whichever optional ordinates are supplied.
    #[must_use]
    pub const fn new(x: Rat, y: Rat, z: Option<Rat>, m: Option<Rat>) -> Self {
        Self { x, y, z, m }
    }

    /// Copy original ordinates into admitted reusable destinations. Pooled
    /// ordinates share their original immutable owner without a new allocation.
    ///
    /// # Errors
    /// Refuses capacity or destination exhaustion without a detached fallback.
    pub fn copy_in(
        &self,
        scratch: &purrdf_xsd::integer::LimbScratch,
    ) -> Result<Self, purrdf_xsd::integer::LimbScratchError> {
        Ok(Self {
            x: self.x.copy_in(scratch)?,
            y: self.y.copy_in(scratch)?,
            z: self
                .z
                .as_ref()
                .map(|value| value.copy_in(scratch))
                .transpose()?,
            m: self
                .m
                .as_ref()
                .map(|value| value.copy_in(scratch))
                .transpose()?,
        })
    }

    pub(crate) fn detached_required_bytes(
        &self,
    ) -> Result<usize, purrdf_lex::allocation::StorageError> {
        [&self.x, &self.y]
            .into_iter()
            .chain(self.z.iter())
            .chain(self.m.iter())
            .try_fold(0_usize, |total, ordinate| {
                total
                    .checked_add(ordinate.detached_required_bytes()?)
                    .ok_or(purrdf_lex::allocation::StorageError::SizeOverflow)
            })
    }

    pub(crate) fn detached_with_memory<S: purrdf_lex::allocation::Admission + ?Sized>(
        &self,
        memory: &mut purrdf_lex::allocation::Memory<'_, S>,
    ) -> Result<Self, purrdf_lex::allocation::StorageError> {
        Ok(Self {
            x: self.x.detached_with_memory(memory)?,
            y: self.y.detached_with_memory(memory)?,
            z: self
                .z
                .as_ref()
                .map(|value| value.detached_with_memory(memory))
                .transpose()?,
            m: self
                .m
                .as_ref()
                .map(|value| value.detached_with_memory(memory))
                .transpose()?,
        })
    }

    pub(crate) fn publish_detached(
        &mut self,
        original: &purrdf_lex::allocation::SharedOwned<()>,
    ) -> Result<(), purrdf_lex::allocation::StorageError> {
        for value in [&mut self.x, &mut self.y]
            .into_iter()
            .chain(self.z.iter_mut())
            .chain(self.m.iter_mut())
        {
            value.publish_detached(original)?;
        }
        Ok(())
    }

    /// The first planar ordinate.
    #[must_use]
    pub const fn x(&self) -> &Rat {
        &self.x
    }

    /// The second planar ordinate.
    #[must_use]
    pub const fn y(&self) -> &Rat {
        &self.y
    }

    /// The elevation, when present.
    #[must_use]
    pub const fn z(&self) -> Option<&Rat> {
        self.z.as_ref()
    }

    /// The measure, when present.
    #[must_use]
    pub const fn m(&self) -> Option<&Rat> {
        self.m.as_ref()
    }

    /// This position's own dimension — which optional ordinates it actually
    /// carries, as opposed to the one its geometry declares.
    #[must_use]
    pub const fn dim(&self) -> CoordDim {
        CoordDim::new(self.z.is_some(), self.m.is_some())
    }

    /// Whether two positions agree on the **planar** ordinates alone.
    ///
    /// This is the equality every topological decision uses: OGC Simple Features
    /// topology is defined on the planar projection, so two positions that differ
    /// only in elevation or measure are the same point of the topological space.
    /// Full structural equality is [`PartialEq`], and the two are deliberately
    /// different functions so a caller cannot pick one by accident.
    #[must_use]
    pub fn same_planar(&self, other: &Self) -> bool {
        self.x == other.x && self.y == other.y
    }
}

/// A run of positions — a line's vertices, or a polygon ring.
///
/// A plain [`Vec`], deliberately, and this was measured rather than assumed. An
/// exact [`Coord`] is four arbitrary-precision rationals and is **384 bytes**
/// (see `crates/geo/tests/layout.rs`, which pins it), so a small-vector with an
/// inline capacity of four made every [`GeometryBody`] 1552 bytes — a `POINT`
/// carried a kilobyte and a half of unused ring storage, and a `Vec<Geometry>`
/// paid it per member. The inline storage bought nothing either: a sequence with
/// any positions at all is heap-allocated in the `Vec` case and would spill in
/// the small-vector case as soon as a ring exceeded a triangle. So the
/// indirection is the cheaper of the two, by a factor of four on the whole
/// model.
pub type CoordSeq = Vec<Coord>;

// ---------------------------------------------------------------------------
// Geometry
// ---------------------------------------------------------------------------

/// The seven geometry kinds OGC Simple Features names, as a tag with no payload.
///
/// Returned by `geof:geometryType` and used wherever a kind must be reported or
/// compared without carrying the geometry itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum GeometryKind {
    /// A single position.
    Point,
    /// A connected run of straight segments.
    LineString,
    /// One exterior ring and zero or more interior rings.
    Polygon,
    /// A set of points.
    MultiPoint,
    /// A set of line strings.
    MultiLineString,
    /// A set of polygons.
    MultiPolygon,
    /// A heterogeneous set of geometries.
    GeometryCollection,
}

/// Each kind's spellings, in declaration order: its uppercase WKT keyword (OGC
/// 06-103r4 §7) and its RFC 7946 §1.4 GeoJSON `type` member. One table, so the
/// two spellings of a kind cannot drift apart.
const KIND_SPELLINGS: [(&str, &str); 7] = [
    ("POINT", "Point"),
    ("LINESTRING", "LineString"),
    ("POLYGON", "Polygon"),
    ("MULTIPOINT", "MultiPoint"),
    ("MULTILINESTRING", "MultiLineString"),
    ("MULTIPOLYGON", "MultiPolygon"),
    ("GEOMETRYCOLLECTION", "GeometryCollection"),
];

impl GeometryKind {
    /// The uppercase WKT keyword for this kind.
    #[must_use]
    pub const fn wkt_keyword(self) -> &'static str {
        KIND_SPELLINGS[self as usize].0
    }

    /// The RFC 7946 GeoJSON `type` member for this kind.
    #[must_use]
    pub const fn geojson_type(self) -> &'static str {
        KIND_SPELLINGS[self as usize].1
    }
}

/// A polygon: its exterior ring first, then its interior rings in written order.
///
/// Every ring is **closed** — its last position repeats its first — and has at
/// least four positions, which [`Geometry::new`] enforces. An empty `rings`
/// vector is the empty polygon.
pub type Rings = Vec<CoordSeq>;

/// The coordinates of a geometry, discriminated by kind.
///
/// Constructed only through [`Geometry::new`], which is where the structural
/// checks live; the variants are public so that pattern matching over a geometry
/// is exhaustive and total in every consumer.
// MEASURED, not assumed — `crates/geo/tests/layout.rs` pins every number here.
// After `CoordSeq` was changed from an inline small-vector to a `Vec` (see its
// docs), the only large variant left is `Point`, at 392 bytes, because a `Coord`
// is four exact rationals and is 384 bytes by construction. Clippy's remaining
// advice is to box it. That is refused deliberately: a `POINT` whose ordinates
// fit an `Int`'s inline limbs — which is every coordinate a real dataset holds —
// currently allocates ZERO times, and boxing would put one allocation on the
// commonest geometry in the commonest corpus to move 384 bytes that the
// coordinate itself already occupies either way. The 4x waste was the sequence
// variants, and that is fixed; this residue is the size of the value.
#[allow(
    clippy::large_enum_variant,
    reason = "the Point variant's size is a Coord's, which is four exact rationals; boxing it \
              would add an allocation to the commonest geometry to relocate bytes the value \
              occupies regardless. Pinned by crates/geo/tests/layout.rs."
)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GeometryBody {
    /// A single position, or `None` for `POINT EMPTY`.
    Point(Option<Coord>),
    /// Two or more positions, or an empty sequence for `LINESTRING EMPTY`.
    LineString(CoordSeq),
    /// Closed rings, exterior first, or an empty vector for `POLYGON EMPTY`.
    Polygon(Rings),
    /// Zero or more member positions, each of which may itself be empty.
    MultiPoint(Vec<Option<Coord>>),
    /// Zero or more member line strings.
    MultiLineString(Vec<CoordSeq>),
    /// Zero or more member polygons.
    MultiPolygon(Vec<Rings>),
    /// Zero or more member geometries of any kind, including nested collections.
    GeometryCollection(Vec<Geometry>),
}

/// A geometry: a dimension every coordinate in it honours, and a body.
///
/// The coordinate reference system is NOT part of a geometry — it belongs to the
/// literal that carried it (see [`GeometryLiteral`]), because a
/// `GEOMETRYCOLLECTION`'s members share the collection's system and a nested
/// member carrying its own would be a contradiction the model should not be able
/// to express.
///
/// A collection nests as deep as its literal writes it — there is no depth bound —
/// so `Clone`, `PartialEq`, `Debug` and `Drop` are the iterative impls in
/// the `geom::tree` module, not the compiler's recursive glue, [`Geometry::is_empty`] and
/// [`Geometry::coords`] walk the members off a heap work list, and every answer the
/// crate derives from a whole tree is built by `tree::fold` bottom-up.
#[derive(Eq)]
pub struct Geometry {
    dim: CoordDim,
    body: GeometryBody,
}

#[cfg(test)]
pub(crate) mod arbitrary;
mod tree;

#[cfg(test)]
pub(crate) use tree::try_fold;

pub(crate) use tree::{
    FoldError, LeafCoords, copy_rings_with_memory, copy_sequence_with_memory, fold,
    try_fold_with_memory, visit_coords_with_memory_using, visit_coords_with_progress,
    visit_leaves_with_memory, visit_leaves_with_memory_using, visit_leaves_with_progress,
};

impl Geometry {
    /// A geometry of dimension `dim` with `body`, structurally checked.
    ///
    /// # Errors
    ///
    /// [`GeoError::GeometryShape`] when the body is not a geometry:
    ///
    /// * a coordinate whose own ordinates disagree with `dim`;
    /// * a `LineString` with exactly one position (a curve needs two ends);
    /// * a polygon ring with fewer than four positions, or whose last position
    ///   does not repeat its first;
    /// * a `GeometryCollection` member whose dimension differs from `dim`.
    ///
    /// It does **not** refuse a geometry that is merely invalid — a
    /// self-intersecting polygon, a ring wound either way, repeated consecutive
    /// positions — because those are well-formed geometries the specification has
    /// predicates about, and refusing them would reject data a conforming store
    /// must carry.
    pub fn new(dim: CoordDim, body: GeometryBody) -> Result<Self, GeoError> {
        Self::new_checked(dim, body, geometry_shape_error)
    }

    /// Keep the native structural diagnostic in its original retained account.
    /// Healthy constructors use the same checks without allocating a control.
    pub(crate) fn new_with_progress(
        dim: CoordDim,
        body: GeometryBody,
        progress: &mut crate::context::WorkProgress<'_>,
    ) -> Result<Self, GeoError> {
        Self::new_checked(dim, body, |error| {
            progress.retained_error(|_| Ok(geometry_shape_error(error)))
        })
    }

    fn new_checked(
        dim: CoordDim,
        body: GeometryBody,
        failure: impl FnOnce(GeometryShapeReason) -> GeoError,
    ) -> Result<Self, GeoError> {
        check_body(dim, &body).map_err(failure)?;
        Ok(Self { dim, body })
    }

    /// The dimension every coordinate in this geometry carries.
    #[must_use]
    pub const fn dim(&self) -> CoordDim {
        self.dim
    }

    /// The coordinates, discriminated by kind.
    #[must_use]
    pub const fn body(&self) -> &GeometryBody {
        &self.body
    }
    /// Move out the original dimension and body without cloning coordinates.
    /// The consumed wrapper retains an empty body for its iterative drop law.
    #[must_use]
    pub fn into_parts(mut self) -> (CoordDim, GeometryBody) {
        let body = core::mem::replace(&mut self.body, GeometryBody::GeometryCollection(Vec::new()));
        (self.dim, body)
    }

    /// This geometry's kind.
    #[must_use]
    pub const fn kind(&self) -> GeometryKind {
        match &self.body {
            GeometryBody::Point(_) => GeometryKind::Point,
            GeometryBody::LineString(_) => GeometryKind::LineString,
            GeometryBody::Polygon(_) => GeometryKind::Polygon,
            GeometryBody::MultiPoint(_) => GeometryKind::MultiPoint,
            GeometryBody::MultiLineString(_) => GeometryKind::MultiLineString,
            GeometryBody::MultiPolygon(_) => GeometryKind::MultiPolygon,
            GeometryBody::GeometryCollection(_) => GeometryKind::GeometryCollection,
        }
    }

    /// The empty geometry of this kind and dimension.
    #[must_use]
    pub fn empty(dim: CoordDim, kind: GeometryKind) -> Self {
        let body = match kind {
            GeometryKind::Point => GeometryBody::Point(None),
            GeometryKind::LineString => GeometryBody::LineString(CoordSeq::new()),
            GeometryKind::Polygon => GeometryBody::Polygon(Rings::new()),
            GeometryKind::MultiPoint => GeometryBody::MultiPoint(Vec::new()),
            GeometryKind::MultiLineString => GeometryBody::MultiLineString(Vec::new()),
            GeometryKind::MultiPolygon => GeometryBody::MultiPolygon(Vec::new()),
            GeometryKind::GeometryCollection => GeometryBody::GeometryCollection(Vec::new()),
        };
        Self { dim, body }
    }

    /// Whether this geometry is the empty set.
    ///
    /// A multi-geometry or collection is empty when it has no members **or** when
    /// every member is itself empty — `MULTIPOINT(EMPTY)` denotes the empty set
    /// exactly as `MULTIPOINT EMPTY` does, and reporting the first as non-empty
    /// would be a classification the geometry does not support.
    ///
    /// Walks nested collections off a heap work list, so it answers for a collection
    /// of any depth.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        let mut resident = purrdf_lex::allocation::Resident;
        self.is_empty_with_memory(&mut purrdf_lex::allocation::Memory::new(&mut resident))
            .expect("resident geometry emptiness walk allocation")
    }

    /// The same emptiness law with the original native work-list owner.
    ///
    /// # Errors
    /// Returns the first exact layout, allocator or admission refusal before
    /// extending the pending collection array.
    pub fn is_empty_with_memory<S: purrdf_lex::allocation::Admission + ?Sized>(
        &self,
        memory: &mut purrdf_lex::allocation::Memory<'_, S>,
    ) -> Result<bool, purrdf_lex::allocation::StorageError> {
        let result = visit_leaves_with_memory(self, memory, |geometry| {
            let empty = match &geometry.body {
                GeometryBody::Point(point) => point.is_none(),
                GeometryBody::LineString(coords) => coords.is_empty(),
                GeometryBody::Polygon(rings) => rings.is_empty(),
                GeometryBody::MultiPoint(points) => points.iter().all(Option::is_none),
                GeometryBody::MultiLineString(lines) => lines.iter().all(Vec::is_empty),
                GeometryBody::MultiPolygon(polygons) => polygons.iter().all(Vec::is_empty),
                GeometryBody::GeometryCollection(_) => unreachable!("only leaves are visited"),
            };
            if empty {
                core::ops::ControlFlow::Continue(())
            } else {
                core::ops::ControlFlow::Break(())
            }
        })?;
        Ok(result.is_continue())
    }

    /// Every position in this geometry, in written order.
    ///
    /// Ring closing positions are included, exactly as written — a consumer that
    /// wants each vertex once drops the last position of each ring itself, and one
    /// that wants a bounding box does not care.
    ///
    /// Nested collections are walked off a heap work list (`tree::Coords`);
    /// every leaf iterator borrows its original positions without a box.
    pub fn coords(&self) -> impl Iterator<Item = &Coord> + '_ {
        tree::Coords::new(self)
    }

    /// Visit those same positions under an original physical workspace.
    /// Ring closing positions and nested collection order are preserved.
    /// The pending array dies before its original layout is refunded, including
    /// an early visitor break.
    ///
    /// # Errors
    /// Returns checked layout, original admission or allocator refusal before
    /// the pending work list grows.
    pub fn visit_coords_with_memory<'a, S: purrdf_lex::allocation::Admission + ?Sized, B>(
        &'a self,
        memory: &mut purrdf_lex::allocation::Memory<'_, S>,
        visit: impl FnMut(&'a Coord) -> core::ops::ControlFlow<B>,
    ) -> Result<core::ops::ControlFlow<B>, purrdf_lex::allocation::StorageError> {
        tree::visit_coords_with_memory(self, memory, visit)
    }

    /// The number of positions [`Self::coords`] yields.
    #[must_use]
    pub fn coord_count(&self) -> usize {
        self.coords().count()
    }
}

/// The structural checks [`Geometry::new`] applies.
///
/// One level deep by construction: a collection's members are already geometries,
/// each checked when it was built, so a collection is checked only for its members'
/// dimensions and no walk descends into them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum GeometryShapeReason {
    /// A coordinate disagrees with the geometry's declared dimension.
    CoordinateDimension {
        /// Original declared dimension.
        declared: CoordDim,
        /// Original coordinate dimension.
        actual: CoordDim,
    },
    /// A member disagrees with the collection's declared dimension.
    CollectionDimension {
        /// Original collection dimension.
        declared: CoordDim,
        /// Original member dimension.
        actual: CoordDim,
    },
    /// A line has exactly one position.
    SinglePositionLine,
    /// A ring has fewer than four positions; retains its original count.
    ShortRing(usize),
    /// The final planar position does not repeat the first.
    OpenRing,
}

impl thin_rust_error::StructuredError for GeometryShapeReason {
    thin_rust_error::error_visit! {
        CoordinateDimension { declared, actual } => "geometry-coordinate-dimension" { "declared" => Record(declared), "actual" => Record(actual) },
        CollectionDimension { declared, actual } => "geometry-collection-dimension" { "declared" => Record(declared), "actual" => Record(actual) },
        SinglePositionLine => "geometry-single-position-line" {},
        ShortRing(count) => "geometry-short-ring" { "count" => Unsigned(*count as u128) },
        OpenRing => "geometry-open-ring" {},
    }
}

impl fmt::Display for GeometryShapeReason {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CoordinateDimension { declared, actual } => write!(
                formatter,
                "a {} geometry holds a {} coordinate; every coordinate of a geometry carries the \
                 dimension the geometry declares",
                declared.name(),
                actual.name(),
            ),
            Self::CollectionDimension { declared, actual } => write!(
                formatter,
                "a geometry collection declared {} but holds a {} member; WKT writes the \
                 dimension once and it governs every member",
                declared.name(),
                actual.name(),
            ),
            Self::SinglePositionLine => formatter.write_str(
                "a line string has either no positions (it is empty) or at least two; a single \
                 position is a point, not a curve",
            ),
            Self::ShortRing(count) => write!(
                formatter,
                "a polygon ring needs at least four positions (three corners and the repeat that \
                 closes it); this one has {count}",
            ),
            Self::OpenRing => formatter.write_str(
                "a polygon ring must close: its last position must repeat the first in the plane",
            ),
        }
    }
}

impl std::error::Error for GeometryShapeReason {}

/// Original geometry-model refusal and its carrier context.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct GeometryShapeError {
    /// Original model requirement that failed.
    pub reason: GeometryShapeReason,
    /// Whether materializing a well-formed GeoJSON value exposed this refusal.
    pub geojson_context: bool,
}
impl thin_rust_error::StructuredError for GeometryShapeError {
    thin_rust_error::error_visit! {
        @record self { reason, geojson_context } => "geometry-shape" {
            "reason" => Cause(&self.reason), "geojson_context" => Boolean(self.geojson_context)
        }
    }
}
impl fmt::Display for GeometryShapeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.geojson_context {
            f.write_str(
                "this geo:geoJSONLiteral is well-formed JSON but does not denote a geometry: ",
            )?;
        }
        fmt::Display::fmt(&self.reason, f)
    }
}
purrdf_lex::error_source!(GeometryShapeError, reason);

fn geometry_shape_error(reason: GeometryShapeReason) -> GeoError {
    GeoError::GeometryShape(GeometryShapeError {
        reason,
        geojson_context: false,
    })
}

fn check_body(dim: CoordDim, body: &GeometryBody) -> Result<(), GeometryShapeReason> {
    match body {
        GeometryBody::Point(point) => point.as_ref().map_or(Ok(()), |c| check_coord(dim, c)),
        GeometryBody::LineString(coords) => check_line(dim, coords),
        GeometryBody::Polygon(rings) => rings.iter().try_for_each(|ring| check_ring(dim, ring)),
        GeometryBody::MultiPoint(points) => points
            .iter()
            .flatten()
            .try_for_each(|c| check_coord(dim, c)),
        GeometryBody::MultiLineString(lines) => lines.iter().try_for_each(|l| check_line(dim, l)),
        GeometryBody::MultiPolygon(polygons) => polygons
            .iter()
            .flat_map(|p| p.iter())
            .try_for_each(|ring| check_ring(dim, ring)),
        GeometryBody::GeometryCollection(members) => members.iter().try_for_each(|member| {
            if member.dim == dim {
                Ok(())
            } else {
                Err(GeometryShapeReason::CollectionDimension {
                    declared: dim,
                    actual: member.dim,
                })
            }
        }),
    }
}

fn check_coord(dim: CoordDim, coord: &Coord) -> Result<(), GeometryShapeReason> {
    if coord.dim() == dim {
        return Ok(());
    }
    Err(GeometryShapeReason::CoordinateDimension {
        declared: dim,
        actual: coord.dim(),
    })
}

fn check_line(dim: CoordDim, coords: &CoordSeq) -> Result<(), GeometryShapeReason> {
    if coords.len() == 1 {
        return Err(GeometryShapeReason::SinglePositionLine);
    }
    coords.iter().try_for_each(|c| check_coord(dim, c))
}

fn check_ring(dim: CoordDim, ring: &CoordSeq) -> Result<(), GeometryShapeReason> {
    if ring.len() < 4 {
        return Err(GeometryShapeReason::ShortRing(ring.len()));
    }
    ring.iter().try_for_each(|c| check_coord(dim, c))?;
    let first = &ring[0];
    let last = &ring[ring.len() - 1];
    // Closure is decided on the PLANAR ordinates: OGC closes a ring in the plane,
    // and a ring whose endpoints differ only in elevation or measure is closed as
    // a ring while still carrying two distinct 3D positions. Refusing it would
    // reject data a conforming store must carry.
    if first.same_planar(last) {
        Ok(())
    } else {
        Err(GeometryShapeReason::OpenRing)
    }
}

// ---------------------------------------------------------------------------
// Literal
// ---------------------------------------------------------------------------

/// A geometry together with the coordinate reference system its ordinates are
/// expressed in — what a `geo:wktLiteral` or `geo:geoJSONLiteral` actually
/// denotes.
///
/// Every binary operation in this crate compares the two operands' systems and
/// refuses a mismatch. See [`Crs`] for why that is a refusal rather than a
/// conversion.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GeometryLiteral {
    crs: Crs,
    geometry: Geometry,
}

impl GeometryLiteral {
    /// A geometry expressed in `crs`.
    #[must_use]
    pub const fn new(crs: Crs, geometry: Geometry) -> Self {
        Self { crs, geometry }
    }

    /// The coordinate reference system.
    #[must_use]
    pub const fn crs(&self) -> &Crs {
        &self.crs
    }

    /// The geometry.
    #[must_use]
    pub const fn geometry(&self) -> &Geometry {
        &self.geometry
    }

    /// Take the geometry, dropping the system.
    #[must_use]
    pub fn into_geometry(self) -> Geometry {
        self.geometry
    }

    /// Check that `self` and `other` are expressed in the same system.
    ///
    /// # Errors
    ///
    /// [`GeoError::GeometryDomain`] retaining both systems when they differ. This crate
    /// reprojects nothing, so comparing coordinates across two systems would be
    /// arithmetic on numbers that do not describe the same space — the refusal is
    /// the only honest answer available to it.
    pub fn require_same_crs(&self, other: &Self) -> Result<(), GeoError> {
        self.require_same_crs_with_progress(other, &mut crate::context::WorkProgress::integer(None))
    }

    pub(crate) fn require_same_crs_with_progress(
        &self,
        other: &Self,
        progress: &mut crate::context::WorkProgress<'_>,
    ) -> Result<(), GeoError> {
        if self.crs == other.crs {
            return Ok(());
        }
        Err(crate::GeometryDomainError::crs_pair(
            &self.crs, &other.crs, progress,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Coord, CoordDim, CoordSeq, Crs, Geometry, GeometryBody, GeometryKind, GeometryLiteral,
        GeometryShapeError, GeometryShapeReason,
    };
    use crate::error::GeoError;
    use crate::exact::Rat;

    #[test]
    fn every_kind_has_its_wkt_keyword_and_geojson_type() {
        let kinds = [
            GeometryKind::Point,
            GeometryKind::LineString,
            GeometryKind::Polygon,
            GeometryKind::MultiPoint,
            GeometryKind::MultiLineString,
            GeometryKind::MultiPolygon,
            GeometryKind::GeometryCollection,
        ];
        assert_eq!(
            kinds.map(GeometryKind::wkt_keyword),
            [
                "POINT",
                "LINESTRING",
                "POLYGON",
                "MULTIPOINT",
                "MULTILINESTRING",
                "MULTIPOLYGON",
                "GEOMETRYCOLLECTION",
            ]
        );
        assert_eq!(
            kinds.map(GeometryKind::geojson_type),
            [
                "Point",
                "LineString",
                "Polygon",
                "MultiPoint",
                "MultiLineString",
                "MultiPolygon",
                "GeometryCollection",
            ]
        );
    }

    #[test]
    fn every_dimension_has_its_simple_features_name() {
        let names =
            [CoordDim::Xy, CoordDim::Xyz, CoordDim::Xym, CoordDim::Xyzm].map(CoordDim::name);
        assert_eq!(names, ["XY", "XYZ", "XYM", "XYZM"]);
    }

    fn r(value: i64) -> Rat {
        Rat::from_i64(value)
    }

    fn xy(x: i64, y: i64) -> Coord {
        Coord::xy(r(x), r(y))
    }

    fn seq(points: &[(i64, i64)]) -> CoordSeq {
        points.iter().map(|&(x, y)| xy(x, y)).collect()
    }

    fn crs() -> Crs {
        Crs::new("http://example.org/crs/planar").expect("a non-empty IRI")
    }

    // ---- CRS -------------------------------------------------------------

    #[test]
    fn a_crs_iri_must_be_an_absolute_iri_and_ordinary_ones_still_are() {
        use purrdf_testkit::error_capture::Capture;
        use thin_rust_error::ErrorValue;

        // Empty names no system.
        let empty = Crs::new("").unwrap_err();
        assert_eq!(
            Capture::read(&empty).child("cause").code,
            "crs-empty-identifier"
        );
        // Whitespace-padded. This is the one that mattered: it was accepted
        // verbatim, never compared equal to the identical-looking declared
        // system, and was re-emitted into an unreadable wktLiteral.
        for bad in [
            " ",
            "   ",
            " http://example.org/crs/planar ",
            "http://example.org/crs/a b",
            "not an iri at all",
            "{\"a\":1}",
            "crs/planar",
            "//example.org/crs",
            "1http://example.org/",
            "http://example.org/<x>",
            "https://example.org/%Q0",
        ] {
            let original = bad.to_owned();
            let error = Crs::new(original).unwrap_err();
            let cloned = error.clone();
            drop(error);
            let fields = Capture::read(&cloned).child("cause");
            assert_eq!(fields.code, "crs-invalid-identifier");
            assert!(matches!(fields.field("iri"), ErrorValue::Identifier(value) if value == bad));
            assert!(!cloned.is_expression_error());
            assert!(
                std::error::Error::source(&cloned)
                    .unwrap()
                    .source()
                    .is_some()
            );
            if bad == "https://example.org/%Q0" {
                assert_eq!(fields.child("cause").code, "iri-bad-percent-encoding");
            }
        }
        // The neighbouring VALID cases. This type still mints nothing and still
        // takes the caller's IRI byte-exactly; the check must not have narrowed
        // which real systems can be named.
        for good in [
            "http://example.org/crs/1",
            "https://example.org/crs/1",
            "urn:x:1",
            "urn:ogc:def:crs:OGC:1.3:CRS84",
            "http://www.opengis.net/def/crs/EPSG/0/4326",
            "x-custom.scheme+v2:anything/at#all?q=1",
        ] {
            assert_eq!(
                Crs::new(good)
                    .expect("an absolute IRI is accepted")
                    .as_str(),
                good,
                "{good:?} must be accepted byte-exactly"
            );
        }
    }

    #[test]
    fn a_crs_mismatch_is_refused_and_a_match_is_not() {
        let a = GeometryLiteral::new(crs(), Geometry::empty(CoordDim::Xy, GeometryKind::Point));
        let b = GeometryLiteral::new(
            Crs::new("http://example.org/crs/other").expect("iri"),
            Geometry::empty(CoordDim::Xy, GeometryKind::Point),
        );
        let error = a.require_same_crs(&b).unwrap_err();
        let mut progress = crate::context::WorkProgress::integer(None);
        let metered = a
            .require_same_crs_with_progress(&b, &mut progress)
            .unwrap_err();
        assert_eq!(error.original(), metered.original());
        // The neighbouring VALID case.
        assert!(a.require_same_crs(&a.clone()).is_ok());
        let first = a.crs().as_str().to_owned();
        let second = b.crs().as_str().to_owned();
        drop((a, b));
        for error in [error, metered] {
            let last = error.clone();
            drop(error);
            let fields = purrdf_testkit::error_capture::Capture::read(&last).child("cause");
            assert_eq!(fields.code, "geometry-crs-mismatch");
            assert!(
                matches!(fields.field("first"), thin_rust_error::ErrorValue::Identifier(value) if value == first)
            );
            assert!(
                matches!(fields.field("second"), thin_rust_error::ErrorValue::Identifier(value) if value == second)
            );
            assert!(last.is_expression_error());
            assert_eq!(
                last.detail(),
                format!(
                    "the two geometries are in different coordinate reference systems (<{first}> and <{second}>); purrdf-geo reprojects nothing, so it refuses rather than treating their ordinates as comparable"
                )
            );
        }
    }

    // ---- dimension -------------------------------------------------------

    #[test]
    fn the_dimension_tags_and_ordinate_counts_are_the_wkt_ones() {
        for (dim, tag, ordinates) in [
            (CoordDim::Xy, "", 2),
            (CoordDim::Xyz, "Z", 3),
            (CoordDim::Xym, "M", 3),
            (CoordDim::Xyzm, "ZM", 4),
        ] {
            assert_eq!(dim.wkt_tag(), tag);
            assert_eq!(dim.ordinates(), ordinates);
            assert_eq!(CoordDim::new(dim.has_z(), dim.has_m()), dim);
        }
    }

    #[test]
    fn a_coordinate_must_carry_its_geometrys_dimension() {
        let three_d = Coord::new(r(1), r(2), Some(r(3)), None);
        assert!(matches!(
            Geometry::new(CoordDim::Xy, GeometryBody::Point(Some(three_d.clone()))),
            Err(GeoError::GeometryShape(GeometryShapeError {
                reason: GeometryShapeReason::CoordinateDimension {
                    declared: CoordDim::Xy,
                    actual: CoordDim::Xyz
                },
                geojson_context: false
            }))
        ));
        // The neighbouring VALID case: the same coordinate under the dimension it
        // actually carries.
        assert!(Geometry::new(CoordDim::Xyz, GeometryBody::Point(Some(three_d))).is_ok());
    }

    // ---- structural checks, each with its valid neighbour -----------------

    #[test]
    fn a_one_position_line_is_refused_but_two_and_zero_are_not() {
        assert!(matches!(
            Geometry::new(CoordDim::Xy, GeometryBody::LineString(seq(&[(0, 0)]))),
            Err(GeoError::GeometryShape(GeometryShapeError {
                reason: GeometryShapeReason::SinglePositionLine,
                geojson_context: false
            }))
        ));
        assert!(
            Geometry::new(
                CoordDim::Xy,
                GeometryBody::LineString(seq(&[(0, 0), (1, 1)]))
            )
            .is_ok(),
            "two positions is the smallest curve"
        );
        assert!(
            Geometry::new(CoordDim::Xy, GeometryBody::LineString(CoordSeq::new())).is_ok(),
            "no positions is LINESTRING EMPTY"
        );
    }

    #[test]
    fn a_short_or_unclosed_ring_is_refused_but_a_closed_triangle_is_not() {
        let short = vec![seq(&[(0, 0), (1, 0), (0, 0)])];
        assert!(matches!(
            Geometry::new(CoordDim::Xy, GeometryBody::Polygon(short)),
            Err(GeoError::GeometryShape(GeometryShapeError {
                reason: GeometryShapeReason::ShortRing(3),
                geojson_context: false
            }))
        ));
        let unclosed = vec![seq(&[(0, 0), (1, 0), (0, 1), (2, 2)])];
        assert!(matches!(
            Geometry::new(CoordDim::Xy, GeometryBody::Polygon(unclosed)),
            Err(GeoError::GeometryShape(GeometryShapeError {
                reason: GeometryShapeReason::OpenRing,
                geojson_context: false
            }))
        ));
        // The neighbouring VALID case.
        let closed = vec![seq(&[(0, 0), (1, 0), (0, 1), (0, 0)])];
        assert!(Geometry::new(CoordDim::Xy, GeometryBody::Polygon(closed)).is_ok());
    }

    /// The structural checks must NOT reject a geometry that is merely invalid:
    /// a self-intersecting polygon and a line that doubles back are well-formed
    /// and a conforming store has to carry them.
    #[test]
    fn geometric_invalidity_is_not_a_structural_refusal() {
        let bowtie = vec![seq(&[(0, 0), (2, 2), (2, 0), (0, 2), (0, 0)])];
        assert!(
            Geometry::new(CoordDim::Xy, GeometryBody::Polygon(bowtie)).is_ok(),
            "a self-intersecting ring is a well-formed geometry with predicates about it"
        );
        let doubles_back = seq(&[(0, 0), (1, 0), (0, 0)]);
        assert!(Geometry::new(CoordDim::Xy, GeometryBody::LineString(doubles_back)).is_ok());
        let repeated = seq(&[(0, 0), (0, 0), (1, 1)]);
        assert!(
            Geometry::new(CoordDim::Xy, GeometryBody::LineString(repeated)).is_ok(),
            "repeated consecutive positions are legal"
        );
    }

    /// A ring closes in the PLANE: endpoints that differ only in elevation still
    /// close it, and refusing them would reject valid 3D data.
    #[test]
    fn a_ring_closes_on_the_planar_ordinates() {
        let ring: CoordSeq = [
            Coord::new(r(0), r(0), Some(r(0)), None),
            Coord::new(r(1), r(0), Some(r(1)), None),
            Coord::new(r(0), r(1), Some(r(2)), None),
            Coord::new(r(0), r(0), Some(r(9)), None),
        ]
        .into_iter()
        .collect();
        assert!(Geometry::new(CoordDim::Xyz, GeometryBody::Polygon(vec![ring])).is_ok());
    }

    #[test]
    fn a_collection_member_must_share_the_collections_dimension() {
        let flat = Geometry::new(CoordDim::Xy, GeometryBody::Point(Some(xy(1, 2)))).expect("point");
        assert!(matches!(
            Geometry::new(
                CoordDim::Xyz,
                GeometryBody::GeometryCollection(vec![flat.clone()])
            ),
            Err(GeoError::GeometryShape(GeometryShapeError {
                reason: GeometryShapeReason::CollectionDimension {
                    declared: CoordDim::Xyz,
                    actual: CoordDim::Xy
                },
                geojson_context: false
            }))
        ));
        // The neighbouring VALID case.
        assert!(Geometry::new(CoordDim::Xy, GeometryBody::GeometryCollection(vec![flat])).is_ok());
    }

    // ---- emptiness -------------------------------------------------------

    #[test]
    fn a_multi_geometry_of_empties_is_empty() {
        for kind in [
            GeometryKind::Point,
            GeometryKind::LineString,
            GeometryKind::Polygon,
            GeometryKind::MultiPoint,
            GeometryKind::MultiLineString,
            GeometryKind::MultiPolygon,
            GeometryKind::GeometryCollection,
        ] {
            let empty = Geometry::empty(CoordDim::Xy, kind);
            assert!(empty.is_empty(), "{kind:?} EMPTY is empty");
            assert_eq!(empty.kind(), kind);
            assert_eq!(empty.coord_count(), 0);
        }

        let multipoint_of_empty =
            Geometry::new(CoordDim::Xy, GeometryBody::MultiPoint(vec![None, None]))
                .expect("well formed");
        assert!(
            multipoint_of_empty.is_empty(),
            "MULTIPOINT(EMPTY, EMPTY) denotes the empty set exactly as MULTIPOINT EMPTY does"
        );

        let nested = Geometry::new(
            CoordDim::Xy,
            GeometryBody::GeometryCollection(vec![Geometry::empty(
                CoordDim::Xy,
                GeometryKind::GeometryCollection,
            )]),
        )
        .expect("well formed");
        assert!(nested.is_empty(), "emptiness recurses through collections");

        // The neighbouring NON-empty case, so the assertions above turn on
        // emptiness rather than on everything reporting empty.
        let one_point = Geometry::new(
            CoordDim::Xy,
            GeometryBody::MultiPoint(vec![None, Some(xy(1, 1))]),
        )
        .expect("well formed");
        assert!(!one_point.is_empty());
        assert_eq!(one_point.coord_count(), 1);
    }

    // ---- traversal -------------------------------------------------------

    #[test]
    fn coords_yields_every_position_in_written_order_including_ring_closures() {
        let polygon = Geometry::new(
            CoordDim::Xy,
            GeometryBody::Polygon(vec![
                seq(&[(0, 0), (4, 0), (4, 4), (0, 4), (0, 0)]),
                seq(&[(1, 1), (2, 1), (2, 2), (1, 1)]),
            ]),
        )
        .expect("closed rings");
        let seen: Vec<(&Rat, &Rat)> = polygon.coords().map(|c| (c.x(), c.y())).collect();
        assert_eq!(seen.len(), 9, "5 exterior + 4 interior, closures included");
        assert_eq!(*seen[0].0, r(0));
        assert_eq!(*seen[5].0, r(1), "the interior ring follows the exterior");

        let collection = Geometry::new(
            CoordDim::Xy,
            GeometryBody::GeometryCollection(vec![
                Geometry::new(CoordDim::Xy, GeometryBody::Point(Some(xy(7, 8)))).expect("point"),
                polygon,
            ]),
        )
        .expect("uniform dimension");
        assert_eq!(collection.coord_count(), 10);
        assert_eq!(
            *collection.coords().next().expect("first").x(),
            r(7),
            "collection members are walked in written order"
        );
    }

    #[test]
    fn the_keywords_are_the_serialization_ones() {
        assert_eq!(
            GeometryKind::MultiLineString.wkt_keyword(),
            "MULTILINESTRING"
        );
        assert_eq!(
            GeometryKind::MultiLineString.geojson_type(),
            "MultiLineString"
        );
        assert_eq!(
            GeometryKind::GeometryCollection.wkt_keyword(),
            "GEOMETRYCOLLECTION"
        );
        assert_eq!(
            GeometryKind::GeometryCollection.geojson_type(),
            "GeometryCollection"
        );
    }

    #[test]
    fn planar_equality_ignores_elevation_and_measure_but_structural_equality_does_not() {
        let a = Coord::new(r(1), r(2), Some(r(3)), Some(r(4)));
        let b = Coord::new(r(1), r(2), Some(r(9)), Some(r(9)));
        assert!(a.same_planar(&b));
        assert_ne!(a, b, "structural equality keeps every ordinate");
        let c = Coord::new(r(1), r(5), Some(r(3)), Some(r(4)));
        assert!(!a.same_planar(&c));
    }
}
