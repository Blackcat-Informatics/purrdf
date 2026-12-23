// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Graph-partitioned succinct bitmap-triples: an HDT-style two-level
//! adjacency (subject → predicates → objects)
//! plus FoQ ("Focus on Querying") auxiliary indexes, answering all 8
//! `(s, p, o)` bound/unbound pattern shapes without ever decompressing a whole
//! partition.
//!
//! # Graph partitioning
//!
//! The dataset's quads are partitioned by graph: **partition 0 is always the
//! default graph** (`g == None`), even when it holds zero triples, so
//! [`GraphMatch::Default`] always has a well-defined (possibly empty) target.
//! Every distinct named graph gets its own partition, stored **strictly
//! ascending by graph unified id** after partition 0 — this is both the on-disk
//! order and the [`GraphMatch::Any`] union order (`partition 0 first, then named
//! graphs ascending`), so iteration order is deterministic byte-for-byte.
//!
//! A named graph the source declares without giving it any row — no base quad,
//! no reifier row, no annotation row — is carried as a **zero-row partition**:
//! the same well-formed empty partition the default graph can always be, so every
//! version-1 reader decodes it and lists it among
//! [`TriplesRef::named_graph_ids`]. A graph that owns statement-layer rows but no
//! base quad gets no partition; the side tables name it (see
//! [`super::side`]). Consequently a source with no declaration-only graph writes
//! exactly the partitions it wrote before declarations were carried.
//!
//! # Per-partition local numbering
//!
//! Role numbering in [`super::dict::PackDict`] is global (one unified id space
//! for the whole dataset), but a single partition typically touches only a small
//! subset of it. Each partition therefore mints its OWN dense local numbering:
//! the distinct subjects / predicates / objects **used in that partition** are
//! each mapped, in ascending unified-id order, to a contiguous local id
//! `[0..n)`. The three `local -> unified` maps are stored as monotonically
//! increasing [`IntVector`]s, so `unified -> local` is a binary search over the
//! map (implemented by the private `local_lookup` helper below) — no separate
//! reverse map is stored.
//!
//! # Two-level adjacency (Sp / Bp / So / Bo)
//!
//! A partition's triples are sorted by `(local_s, local_p, local_o)` and encoded
//! as two adjacency lists:
//!
//! - **Sp** — the sequence of `local_p`, grouped by `local_s` (subjects visited
//!   in local order, each subject's predicates ascending and de-duplicated).
//!   **Bp** is a boundary bitmap, the same length as `Sp`, using the **mark-last**
//!   convention: bit `i` is `1` iff `Sp[i]` is the LAST predicate of its
//!   subject's group. Subject `s`'s slice is therefore
//!   `[select1(s == 0 ? -1 : s - 1) + 1, select1(s) + 1)` (the first term
//!   omitted when `s == 0`), and the subject owning `Sp` position `i` is
//!   `rank1(i)` (the count of subject-groups already closed before `i`).
//! - **So** — the sequence of `local_o`, grouped by EACH `Sp` position (i.e. by
//!   distinct `(local_s, local_p)` pair, ascending and de-duplicated within the
//!   pair). **Bo** uses the identical mark-last convention over `So`, so an `Sp`
//!   position's object slice is found exactly like a subject's `Sp` slice above,
//!   substituting `Bo`/`So` for `Bp`/`Sp`.
//!
//! This two-level structure alone answers every SUBJECT-LED shape natively:
//! `(s,?,?)`, `(s,p,?)`, `(s,p,o)`, and the full scan `(?,?,?)`.
//!
//! # FoQ auxiliary indexes
//!
//! Two more indexes make the remaining (unbound-subject) shapes equally cheap:
//!
//! - **Predicate index** — for each local predicate id, the ascending list of
//!   `Sp` POSITIONS where it occurs (each position identifies one `(s, p)`
//!   pair). Delta-encoded (see [`super::bits::write_delta_list`]) with a
//!   per-predicate byte-offset/length pair, so a lookup is one indexed slice,
//!   not a scan.
//! - **Object index** — for each local object id, the ascending list of `Sp`
//!   POSITIONS (i.e. `(s, p)` pairs) that reach it, encoded identically. Because
//!   `So` groups are de-duplicated per `(s, p)` pair and every stored triple is
//!   already unique (dataset-level dedup, C0.5), one object-index entry
//!   corresponds to EXACTLY one triple — so an object's index-entry COUNT is
//!   also its exact triple count (used by
//!   [`TriplesRef::cardinality_upper_bound`]).
//!
//! # Per-shape access path
//!
//! | Pattern      | Path                                                          |
//! |--------------|----------------------------------------------------------------|
//! | `(s,p,o)`    | subject-led: `Sp` slice for `s`, binary-search `p`, then binary-search `o` in that position's `So` slice |
//! | `(s,p,?)`    | subject-led: same, then yield the whole `So` slice              |
//! | `(s,?,o)`    | subject-led: walk `s`'s whole `Sp` slice, binary-search `o` in each position's `So` slice |
//! | `(s,?,?)`    | subject-led: walk `s`'s whole `Sp` slice and every position's `So` slice |
//! | `(?,p,o)`    | decode the SHORTER of the predicate index for `p` and the object index for `o` (both ascending `Sp`-position lists, lengths read from their count vectors): keep an object-index position whose `Sp` entry is `p`, or a predicate-index position whose `So` slice holds `o` (binary search) |
//! | `(?,p,?)`    | predicate index for `p`: for each position, derive the subject via `rank1` on `Bp` and yield the whole `So` slice |
//! | `(?,?,o)`    | object index for `o`: for each position, derive `(s, p)` via `rank1`/`Sp.get`  |
//! | `(?,?,?)`    | full scan: every local subject, its whole `Sp` slice, every position's whole `So` slice |
//!
//! # Serialization
//!
//! [`Triples::encode`] builds the whole self-contained on-disk buffer (format
//! version byte, partition count, then each partition length-framed); [`Triples::to_bytes`]
//! returns it. [`TriplesRef::from_bytes`] is the borrowed, zero-copy reader: the
//! `Sp`/`Bp`/`So`/`Bo` arrays and the FoQ index bytes all alias directly into the
//! caller's buffer (no allocation, no copy) — only the small per-partition
//! bookkeeping (one sorted vector of partition descriptors) is
//! owned. `from_bytes` fails closed: every structural invariant (ascending local
//! maps, in-range `Sp`/`So` entries, boundary-bitmap popcounts, FoQ delta-list
//! decodability/ordering/range) is validated once at open time, so a query never
//! panics on a successfully-opened buffer.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use purrdf_hash::frame::frame_le;

use crate::TermLookupError;
use crate::dataset_view::{DatasetView, GraphMatch};

use super::bits::{
    BitVec, DeltaListRef, IntVector, IntVectorRef, PackBitsError, RankSelectRef, bits_for,
    read_header_u64, write_delta_list,
};
use super::dict::{PackDict, PackTermId};
use crate::hash::FastMap;

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Why decoding a [`Triples`] byte buffer failed: the pack codecs' one decode
/// error. Every section decoder reads the same bit-packed primitives and fails in
/// the same two ways (a header promising bytes the buffer lacks, or an
/// inconsistent header), so it reports [`PackBitsError`] itself; which section
/// refused is the container's variant, not a second error type.
pub type PackTriplesError = PackBitsError;

// ---------------------------------------------------------------------------
// Small owned-vector helpers shared by every FoQ/local-map builder.
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Encoding: dataset+dict -> per-partition triple lists -> byte blocks.
// ---------------------------------------------------------------------------

/// The on-disk format version [`Triples::encode`] writes and
/// [`TriplesRef::from_bytes`] requires.
const TRIPLES_FORMAT_VERSION: u8 = 1;

/// Resolve `id`'s unified [`PackTermId`] via `dict`'s single id-space lookup
/// (`id_by_value` — see [`super::dict`]'s module docs: one unified id per
/// distinct value, regardless of role), memoized per view-local id so repeated
/// subjects/predicates/objects/graph names in the quad scan cost one
/// value resolution + lookup each, not one per quad. Used for every quad
/// component — `s`, `p`, `o`, and `g` alike — since the dictionary no longer
/// splits predicates into a separate id space.
fn resolve_unified<D: DatasetView>(
    view: &D,
    dict: &PackDict,
    cache: &mut FastMap<D::Id, PackTermId>,
    id: D::Id,
) -> Result<PackTermId, TermLookupError<D::ReadError>> {
    if let Some(&u) = cache.get(&id) {
        return Ok(u);
    }
    let value = view.term_value(id)?;
    let u = dict.id_by_value(&value).expect(
        "PackDict::encode covers every role a quad component can play (incl. the \
         graph-name amendment), so every quad's s/p/o/g term resolves here",
    );
    cache.insert(id, u);
    Ok(u)
}

/// Contiguous posting lists. Counts become write cursors, then exclusive
/// ends. Positions arrive in increasing order as required by the delta codec.
struct Postings {
    ends: Vec<usize>,
    positions: Vec<u64>,
}

impl Postings {
    fn new(keys: usize) -> Self {
        Self {
            ends: vec![0; keys],
            positions: Vec::new(),
        }
    }

    fn allocate(&mut self) {
        let mut total = 0;
        for count in &mut self.ends {
            total += std::mem::replace(count, total);
        }
        self.positions.resize(total, 0);
    }

    fn push(&mut self, key: usize, pos: u64) {
        let cursor = &mut self.ends[key];
        self.positions[*cursor] = pos;
        *cursor += 1;
    }

    fn encode(self) -> (Vec<u8>, Vec<u64>, Vec<u64>) {
        let mut data = Vec::with_capacity(self.positions.len());
        let mut offsets = Vec::with_capacity(self.ends.len());
        let mut counts = Vec::with_capacity(self.ends.len());
        let mut start = 0;
        for end in self.ends {
            offsets.push(data.len() as u64);
            counts.push((end - start) as u64);
            write_delta_list(&mut data, &self.positions[start..end]);
            start = end;
        }
        (data, offsets, counts)
    }
}

/// Encode ONE partition's already-collected `(s_uni, p_uni, o_uni)` triples into
/// its self-contained byte block. `graph_id` is `None` for the default-graph
/// partition (stored as the `0` sentinel — safe since unified ids are 1-based)
/// and `Some(unified graph id)` for a named-graph partition.
///
/// Field order (see the [module docs](self) for what each holds):
/// `graph_id_or_zero: u64`, `n_triples: u64`, `local_s`, `local_p`, `local_o`
/// (each an [`IntVector`]), `sp` (`IntVector`), `bp` ([`RankSelect`]), `so`
/// (`IntVector`), `bo` (`RankSelect`), `pred_offsets`/`pred_counts`/`pred_totals`
/// (each an `IntVector`), `pred_index_data_len: u64` + bytes,
/// `obj_offsets`/`obj_counts` (each an `IntVector`), `obj_index_data_len: u64` +
/// bytes.
fn encode_partition(graph_id: Option<PackTermId>, triples: &[(u64, u64, u64)]) -> Vec<u8> {
    let mut s_set: Vec<u64> = triples.iter().map(|t| t.0).collect();
    s_set.sort_unstable();
    s_set.dedup();
    let mut p_set: Vec<u64> = triples.iter().map(|t| t.1).collect();
    p_set.sort_unstable();
    p_set.dedup();
    let mut o_set: Vec<u64> = triples.iter().map(|t| t.2).collect();
    o_set.sort_unstable();
    o_set.dedup();

    // Translate every triple to (local_s, local_p, local_o) and sort — triples
    // are already unique (dataset-level dedup, C0.5, is per-graph so this holds
    // within one partition), so `dedup` after sorting is a defensive no-op.
    let mut sorted: Vec<(u64, u64, u64)> = triples
        .iter()
        .map(|&(s, p, o)| {
            (
                s_set
                    .binary_search(&s)
                    .expect("s came from this triple list") as u64,
                p_set
                    .binary_search(&p)
                    .expect("p came from this triple list") as u64,
                o_set
                    .binary_search(&o)
                    .expect("o came from this triple list") as u64,
            )
        })
        .collect();
    sorted.sort_unstable();
    sorted.dedup();

    let n_p = p_set.len();
    let n_o = o_set.len();
    let mut sp = IntVector::with_width(bits_for(n_p.saturating_sub(1) as u64));
    let mut bp = BitVec::new();
    let mut so = IntVector::with_width(bits_for(n_o.saturating_sub(1) as u64));
    let mut bo = BitVec::new();

    // Count each posting before scattering. Each (s, p) group contributes
    // one predicate position and one position per distinct object.
    let mut predicates = Postings::new(n_p);
    let mut objects = Postings::new(n_o);
    for group in sorted.chunk_by(|a, b| (a.0, a.1) == (b.0, b.1)) {
        predicates.ends[group[0].1 as usize] += 1;
        for &(_, _, o) in group {
            objects.ends[o as usize] += 1;
        }
    }
    predicates.allocate();
    objects.allocate();
    let mut pred_totals: Vec<u64> = vec![0; n_p];

    let mut i = 0usize;
    while i < sorted.len() {
        let s = sorted[i].0;
        let mut j = i;
        while j < sorted.len() && sorted[j].0 == s {
            let p = sorted[j].1;
            let sp_pos = sp.len() as u64;
            sp.push(p);
            predicates.push(p as usize, sp_pos);

            let mut k = j;
            while k < sorted.len() && sorted[k].0 == s && sorted[k].1 == p {
                let o = sorted[k].2;
                so.push(o);
                objects.push(o as usize, sp_pos);
                pred_totals[p as usize] += 1;
                let last_in_pair_group =
                    k + 1 == sorted.len() || sorted[k + 1].0 != s || sorted[k + 1].1 != p;
                bo.push(last_in_pair_group);
                k += 1;
            }
            let last_for_subject = k == sorted.len() || sorted[k].0 != s;
            bp.push(last_for_subject);
            j = k;
        }
        i = j;
    }

    let local_s = IntVector::from_values(&s_set);
    let local_p = IntVector::from_values(&p_set);
    let local_o = IntVector::from_values(&o_set);

    let (pred_index_data, pred_offsets, pred_counts) = predicates.encode();
    let (obj_index_data, obj_offsets, obj_counts) = objects.encode();

    let mut out = Vec::new();
    out.extend_from_slice(&graph_id.unwrap_or(0).to_le_bytes());
    out.extend_from_slice(&(sorted.len() as u64).to_le_bytes());
    out.extend_from_slice(&local_s.to_bytes());
    out.extend_from_slice(&local_p.to_bytes());
    out.extend_from_slice(&local_o.to_bytes());
    out.extend_from_slice(&sp.to_bytes());
    out.extend_from_slice(&bp.freeze().to_bytes());
    out.extend_from_slice(&so.to_bytes());
    out.extend_from_slice(&bo.freeze().to_bytes());
    out.extend_from_slice(&IntVector::from_values(&pred_offsets).to_bytes());
    out.extend_from_slice(&IntVector::from_values(&pred_counts).to_bytes());
    out.extend_from_slice(&IntVector::from_values(&pred_totals).to_bytes());
    frame_le(&mut out, &pred_index_data);
    out.extend_from_slice(&IntVector::from_values(&obj_offsets).to_bytes());
    out.extend_from_slice(&IntVector::from_values(&obj_counts).to_bytes());
    frame_le(&mut out, &obj_index_data);
    out
}

/// The owned, self-contained encoded form of the whole graph-partitioned
/// bitmap-triples structure, built by [`Triples::encode`]. Not itself
/// queryable — [`to_bytes`](Self::to_bytes) hands the buffer to
/// [`TriplesRef::from_bytes`], the zero-copy queryable reader (see the
/// [module docs](self)).
#[derive(Debug, Clone)]
pub struct Triples {
    bytes: Vec<u8>,
}

impl Triples {
    /// Scan `view`'s quads, partition them by graph (partition 0 = default
    /// graph, always present even if empty; each named graph gets its own
    /// partition, stored ascending by graph unified id, and each declaration-only
    /// graph of [`DatasetView::named_graphs`] a zero-row one), and build each
    /// partition's bitmap-triples + FoQ indexes. `dict` resolves every quad
    /// component — subject, predicate, object, and graph name alike — to its
    /// single unified [`PackTermId`] via [`PackDict::id_by_value`] (see
    /// [`super::dict`]'s module docs: this dictionary mints ONE id per distinct
    /// value, regardless of role) — `dict` MUST be the dictionary built from
    /// this exact `view` (via [`PackDict::encode`]), so every reference
    /// resolves; see the [module docs](self).
    ///
    /// Reads the [`DatasetView`] seam only, so a frozen dataset, a delta, a
    /// composite and a selection over one all partition through this same body.
    /// Partition order is the unified graph id's, which is a function of the
    /// graph names' canonical value order alone — never of the view's own ids.
    ///
    /// # Panics
    ///
    /// Panics (via the internal resolver's `expect`) if `dict` was not built
    /// from `view` (a quad component has no unified id) — a caller-side
    /// contract violation, not a data-dependent error.
    #[must_use]
    pub fn encode<D: DatasetView<ReadError = std::convert::Infallible>>(
        dict: &PackDict,
        view: &D,
    ) -> Self {
        Self::try_encode(dict, view).expect("a validated resident view resolves its own terms")
    }

    /// Encode a read session without publishing a partial source.
    ///
    /// # Errors
    /// Returns the source's typed read refusal or an invalid source term.
    pub fn try_encode<D: DatasetView>(
        dict: &PackDict,
        view: &D,
    ) -> Result<Self, TermLookupError<D::ReadError>> {
        let mut cache = FastMap::default();
        Self::encode_using(view, |id| resolve_unified(view, dict, &mut cache, id))
            .map(|bytes| Self { bytes })
    }

    pub(super) fn encode_using<D: DatasetView>(
        view: &D,
        mut resolve: impl FnMut(D::Id) -> Result<PackTermId, TermLookupError<D::ReadError>>,
    ) -> Result<Vec<u8>, TermLookupError<D::ReadError>> {
        view.checked_read(|view| {
            let mut default_triples: Vec<(u64, u64, u64)> = Vec::new();
            let mut named: BTreeMap<PackTermId, Vec<(u64, u64, u64)>> = BTreeMap::new();

            for q in view.quads() {
                let s_uni = resolve(q.s)?;
                let p_uni = resolve(q.p)?;
                let o_uni = resolve(q.o)?;
                match q.g {
                    None => default_triples.push((s_uni, p_uni, o_uni)),
                    Some(g) => {
                        let g_uni = resolve(g)?;
                        named.entry(g_uni).or_default().push((s_uni, p_uni, o_uni));
                    }
                }
            }

            // Declaration-only graphs: a named graph the view addresses that owns no
            // row of any kind gets a zero-row partition, the same well-formed empty
            // partition the default graph has always been allowed to be. A graph that
            // owns statement-layer rows but no base quad is NOT given one — the side
            // tables already name it, and leaving it out keeps every pack without a
            // declaration-only graph byte-identical to what the writer produced before
            // declarations were carried.
            let mut declared: Vec<PackTermId> = Vec::new();
            for g in view.named_graphs() {
                let g_uni = resolve(g)?;
                if !named.contains_key(&g_uni) {
                    declared.push(g_uni);
                }
            }
            if !declared.is_empty() {
                let mut side_graphs: BTreeSet<PackTermId> = BTreeSet::new();
                for g in view
                    .reifier_quads()
                    .filter_map(|q| q.g)
                    .chain(view.annotation_quads().filter_map(|q| q.g))
                {
                    side_graphs.insert(resolve(g)?);
                }
                for g_uni in declared {
                    if !side_graphs.contains(&g_uni) {
                        named.entry(g_uni).or_default();
                    }
                }
            }

            let mut out = Vec::new();
            out.push(TRIPLES_FORMAT_VERSION);
            out.extend_from_slice(&(1 + named.len() as u64).to_le_bytes());

            let default_bytes = encode_partition(None, &default_triples);
            frame_le(&mut out, &default_bytes);

            for (&g_uni, triples) in &named {
                let bytes = encode_partition(Some(g_uni), triples);
                frame_le(&mut out, &bytes);
            }

            Ok(out)
        })
        .map_err(TermLookupError::Read)?
    }

    /// The serialized byte buffer [`TriplesRef::from_bytes`] reads.
    #[must_use]
    pub fn to_bytes(&self) -> Vec<u8> {
        self.bytes.clone()
    }
}

// ---------------------------------------------------------------------------
// Borrowed, zero-copy partition reader.
// ---------------------------------------------------------------------------

/// A borrowed, zero-copy view of one partition's bitmap-triples + FoQ indexes,
/// parsed by [`PartitionRef::from_bytes`]. `Copy` (every field either is a
/// borrowed `*Ref` reader or fits in a machine word), so partition-local helper
/// functions take it BY VALUE — letting closures capture an owned copy tied to
/// the buffer's lifetime `'a` without holding a live borrow of the parent
/// [`TriplesRef`].
#[derive(Debug, Clone, Copy)]
struct PartitionRef<'a> {
    /// `None` for the default-graph partition; `Some(unified graph id)` for a
    /// named-graph partition.
    graph_id: Option<PackTermId>,
    /// The partition's total triple count (== `so.len()`).
    n_triples: u64,
    /// Local subject id -> unified id, ascending.
    local_s: IntVectorRef<'a>,
    /// Local predicate id -> unified id, ascending.
    local_p: IntVectorRef<'a>,
    /// Local object id -> unified id, ascending.
    local_o: IntVectorRef<'a>,
    /// `Sp`: local predicate ids, grouped by subject.
    sp: IntVectorRef<'a>,
    /// `Bp`: mark-last boundary bitmap over `sp`.
    bp: RankSelectRef<'a>,
    /// `So`: local object ids, grouped by `Sp` position (i.e. by `(s, p)` pair).
    so: IntVectorRef<'a>,
    /// `Bo`: mark-last boundary bitmap over `so`.
    bo: RankSelectRef<'a>,
    /// Predicate index: per local predicate id, the byte offset into
    /// `pred_index_data` where its delta-encoded `Sp`-position list starts.
    pred_offsets: IntVectorRef<'a>,
    /// Predicate index: per local predicate id, its delta-list element count.
    pred_counts: IntVectorRef<'a>,
    /// Predicate index: per local predicate id, its EXACT total triple count
    /// (sum of `So`-group sizes across its `Sp` positions) — used by
    /// [`TriplesRef::cardinality_upper_bound`] for `(?,p,?)`.
    pred_totals: IntVectorRef<'a>,
    /// The predicate index's concatenated delta-list bytes.
    pred_index_data: &'a [u8],
    /// Object index: per local object id, the byte offset into `obj_index_data`.
    obj_offsets: IntVectorRef<'a>,
    /// Object index: per local object id, its delta-list element count — which,
    /// because each entry corresponds to exactly one triple (see the
    /// [module docs](self)), is ALSO its exact triple count.
    obj_counts: IntVectorRef<'a>,
    /// The object index's concatenated delta-list bytes.
    obj_index_data: &'a [u8],
}

/// Verify `map`'s stored values are strictly ascending — the invariant
/// `local_lookup`'s binary search (and the ascending-order guarantees the FoQ
/// indexes rely on) depend on.
fn assert_strictly_ascending(
    map: IntVectorRef<'_>,
    what: &'static str,
) -> Result<(), PackTriplesError> {
    let mut prev: Option<u64> = None;
    for i in 0..map.len() {
        let cur = map.get(i);
        if let Some(p) = prev
            && cur <= p
        {
            return Err(PackTriplesError::Malformed(what));
        }
        prev = Some(cur);
    }
    Ok(())
}

/// Verify every value in `vec` is `< bound` — validates that `Sp`/`So` entries
/// address a real local predicate/object id.
fn assert_in_range(
    vec: IntVectorRef<'_>,
    bound: usize,
    what: &'static str,
) -> Result<(), PackTriplesError> {
    for i in 0..vec.len() {
        if vec.get(i) >= bound as u64 {
            return Err(PackTriplesError::Malformed(what));
        }
    }
    Ok(())
}

/// Sum every value in `vec` (used to cross-check FoQ index bookkeeping against
/// `sp.len()`/`so.len()`). Returns `None` on `u64` overflow rather than
/// panicking (debug builds) or silently wrapping (release builds) — `vec`
/// comes straight from an untrusted pack, so an adversarial vector whose
/// values overflow when summed must fail closed instead of risking a wrapped
/// total that coincidentally passes its caller's cross-check.
fn sum_int_vector(vec: IntVectorRef<'_>) -> Option<u64> {
    (0..vec.len()).try_fold(0u64, |acc, i| acc.checked_add(vec.get(i)))
}

/// Validate and, implicitly, fully decode ONE FoQ index's delta-list bytes: for
/// every local id `i`, the list at `offsets.get(i)` must decode `counts.get(i)`
/// values, ascending, each `< position_bound`, with the byte span from one
/// offset to the next (or to `data.len()` for the last) consumed EXACTLY (no
/// gap, no overlap, no trailing garbage). Run once at [`PartitionRef::from_bytes`]
/// time so a later query never has to propagate a decode error through the
/// infallible `pattern`/`all_quads` iterators.
fn validate_delta_index(
    data: &[u8],
    offsets: IntVectorRef<'_>,
    counts: IntVectorRef<'_>,
    boundaries: RankSelectRef<'_>,
    totals: Option<IntVectorRef<'_>>,
    contains: impl Fn(u64, usize, usize, usize) -> bool,
) -> Result<(), PackTriplesError> {
    let n = offsets.len();
    if (n == 0 && !data.is_empty()) || (n != 0 && offsets.get(0) != 0) {
        return Err(PackTriplesError::Malformed(
            "triples: unreferenced index prefix",
        ));
    }
    let mut prev_offset = 0u64;
    for i in 0..n {
        let offset = offsets.get(i);
        if i > 0 && offset < prev_offset {
            return Err(PackTriplesError::Malformed(
                "triples: foq index offsets are not ascending",
            ));
        }
        prev_offset = offset;
        let count = usize::try_from(counts.get(i))
            .map_err(|_| PackTriplesError::Malformed("triples: posting count exceeds usize"))?;
        let mut total = 0u64;
        let offset_usize = usize::try_from(offset)
            .map_err(|_| PackTriplesError::Malformed("triples: foq index offset exceeds usize"))?;
        let slice = data.get(offset_usize..).ok_or(PackTriplesError::Malformed(
            "triples: foq index offset out of range",
        ))?;
        let mut list = DeltaListRef::new(slice, count);
        let mut last: Option<u64> = None;
        for item in &mut list {
            let v = item?;
            if let Some(l) = last
                && v <= l
            {
                return Err(PackTriplesError::Malformed(
                    "triples: foq index positions are not ascending",
                ));
            }
            if v >= boundaries.total_ones() as u64 {
                return Err(PackTriplesError::Malformed(
                    "triples: foq index position out of range",
                ));
            }
            let (start, end) =
                boundaries
                    .mark_last_range(v as usize)
                    .ok_or(PackTriplesError::Malformed(
                        "triples: missing posting group",
                    ))?;
            if !contains(i as u64, v as usize, start, end) {
                return Err(PackTriplesError::Malformed(
                    "triples: posting disagrees with primary rows",
                ));
            }
            total += (end - start) as u64;
            last = Some(v);
        }
        if totals.is_some_and(|values| values.get(i) != total) {
            return Err(PackTriplesError::Malformed(
                "triples: predicate total disagrees with primary rows",
            ));
        }
        let consumed = list.consumed_len();
        let next_boundary = if i + 1 < n {
            usize::try_from(offsets.get(i + 1)).map_err(|_| {
                PackTriplesError::Malformed("triples: foq index offset exceeds usize")
            })?
        } else {
            data.len()
        };
        if offset_usize + consumed != next_boundary {
            return Err(PackTriplesError::Malformed(
                "triples: foq index list length disagrees with the next offset",
            ));
        }
    }
    Ok(())
}

impl<'a> PartitionRef<'a> {
    /// Parse one [`encode_partition`]-produced byte block. Returns the parsed
    /// partition and the number of leading bytes of `bytes` it consumed — the
    /// caller (`TriplesRef::from_bytes`) checks that equals `bytes.len()`
    /// exactly (no trailing garbage inside a partition's own framed span).
    ///
    /// # Errors
    ///
    /// [`PackTriplesError`] on any truncation or structural inconsistency (see
    /// the [module docs](self) for what is validated).
    fn from_bytes(
        bytes: &'a [u8],
        rows: &mut super::limits::Rows<'_>,
    ) -> Result<(Self, usize), PackTriplesError> {
        let mut pos = 0usize;
        let graph_id_raw = read_header_u64(bytes, &mut pos)?;
        let graph_id = if graph_id_raw == 0 {
            None
        } else {
            Some(graph_id_raw)
        };
        let n_triples = read_header_u64(bytes, &mut pos)?;
        rows.charge(n_triples)?;

        let local_s = IntVectorRef::from_bytes(&bytes[pos..])?;
        pos += local_s.serialized_len();
        let local_p = IntVectorRef::from_bytes(&bytes[pos..])?;
        pos += local_p.serialized_len();
        let local_o = IntVectorRef::from_bytes(&bytes[pos..])?;
        pos += local_o.serialized_len();
        let sp = IntVectorRef::from_bytes(&bytes[pos..])?;
        pos += sp.serialized_len();
        let bp = RankSelectRef::from_bytes(&bytes[pos..])?;
        pos += bp.serialized_len();
        let so = IntVectorRef::from_bytes(&bytes[pos..])?;
        pos += so.serialized_len();
        let bo = RankSelectRef::from_bytes(&bytes[pos..])?;
        pos += bo.serialized_len();
        let pred_offsets = IntVectorRef::from_bytes(&bytes[pos..])?;
        pos += pred_offsets.serialized_len();
        let pred_counts = IntVectorRef::from_bytes(&bytes[pos..])?;
        pos += pred_counts.serialized_len();
        let pred_totals = IntVectorRef::from_bytes(&bytes[pos..])?;
        pos += pred_totals.serialized_len();
        let pred_data_len = super::bits::read_size(bytes, &mut pos)?;
        let end = pos
            .checked_add(pred_data_len)
            .ok_or(PackTriplesError::Malformed(
                "triples: index length overflow",
            ))?;
        let pred_index_data = bytes.get(pos..end).ok_or(PackTriplesError::Truncated {
            needed: end,
            found: bytes.len(),
        })?;
        pos += pred_data_len;
        let obj_offsets = IntVectorRef::from_bytes(&bytes[pos..])?;
        pos += obj_offsets.serialized_len();
        let obj_counts = IntVectorRef::from_bytes(&bytes[pos..])?;
        pos += obj_counts.serialized_len();
        let obj_data_len = super::bits::read_size(bytes, &mut pos)?;
        let end = pos
            .checked_add(obj_data_len)
            .ok_or(PackTriplesError::Malformed(
                "triples: index length overflow",
            ))?;
        let obj_index_data = bytes.get(pos..end).ok_or(PackTriplesError::Truncated {
            needed: end,
            found: bytes.len(),
        })?;
        pos += obj_data_len;

        // -- Structural validation (fail-closed) ---------------------------
        if [local_s, local_p, local_o, sp, so]
            .iter()
            .any(|v| v.len() as u64 > n_triples)
        {
            return Err(PackTriplesError::Malformed(
                "triples: column exceeds row count",
            ));
        }
        assert_strictly_ascending(local_s, "triples: local_s map is not strictly ascending")?;
        assert_strictly_ascending(local_p, "triples: local_p map is not strictly ascending")?;
        assert_strictly_ascending(local_o, "triples: local_o map is not strictly ascending")?;
        // Ordered maps let us validate every global id at their endpoints.
        // The adjacency columns below address only these maps.
        for column in [local_s, local_p, local_o] {
            if !column.is_empty()
                && (column.get(0) == 0 || column.get(column.len() - 1) > rows.last_term())
            {
                return Err(PackTriplesError::Malformed(
                    "triples: local map references an unknown term",
                ));
            }
        }

        if bp.len() != sp.len() {
            return Err(PackTriplesError::Malformed(
                "triples: bp length disagrees with sp",
            ));
        }
        if bo.len() != so.len() {
            return Err(PackTriplesError::Malformed(
                "triples: bo length disagrees with so",
            ));
        }
        if so.len() as u64 != n_triples {
            return Err(PackTriplesError::Malformed(
                "triples: so length disagrees with n_triples",
            ));
        }
        for bitmap in [bp, bo] {
            if !bitmap.is_empty() && bitmap.rank1(bitmap.len() - 1) == bitmap.total_ones() {
                return Err(PackTriplesError::Malformed(
                    "triples: missing final group boundary",
                ));
            }
        }
        if bp.total_ones() != local_s.len() {
            return Err(PackTriplesError::Malformed(
                "triples: bp popcount disagrees with the subject count",
            ));
        }
        if bo.total_ones() != sp.len() {
            return Err(PackTriplesError::Malformed(
                "triples: bo popcount disagrees with the (s,p)-pair count",
            ));
        }
        assert_in_range(
            sp,
            local_p.len(),
            "triples: sp entry addresses no local predicate",
        )?;
        assert_in_range(
            so,
            local_o.len(),
            "triples: so entry addresses no local object",
        )?;

        if pred_offsets.len() != local_p.len()
            || pred_counts.len() != local_p.len()
            || pred_totals.len() != local_p.len()
        {
            return Err(PackTriplesError::Malformed(
                "triples: predicate index length disagrees with local_p",
            ));
        }
        if obj_offsets.len() != local_o.len() || obj_counts.len() != local_o.len() {
            return Err(PackTriplesError::Malformed(
                "triples: object index length disagrees with local_o",
            ));
        }
        if sum_int_vector(pred_counts) != Some(sp.len() as u64) {
            return Err(PackTriplesError::Malformed(
                "triples: predicate index counts do not sum to sp.len()",
            ));
        }
        if sum_int_vector(pred_totals) != Some(n_triples) {
            return Err(PackTriplesError::Malformed(
                "triples: predicate index totals do not sum to n_triples",
            ));
        }
        if sum_int_vector(obj_counts) != Some(so.len() as u64) {
            return Err(PackTriplesError::Malformed(
                "triples: object index counts do not sum to so.len()",
            ));
        }
        // Binary search requires strictly increasing ids within each group.
        for (column, boundaries) in [(sp, bp), (so, bo)] {
            for i in 1..column.len() {
                if column.get(i - 1) >= column.get(i)
                    && boundaries.rank1(i - 1) == boundaries.rank1(i)
                {
                    return Err(PackTriplesError::Malformed("triples: unordered group"));
                }
            }
        }
        // Strictly increasing postings and matching total counts give exact
        // coverage once every entry is bound to its own primary row.
        validate_delta_index(
            pred_index_data,
            pred_offsets,
            pred_counts,
            bo,
            Some(pred_totals),
            |id, pos, _, _| sp.get(pos) == id,
        )?;
        validate_delta_index(
            obj_index_data,
            obj_offsets,
            obj_counts,
            bo,
            None,
            |id, _, start, end| binary_search_range(so, start, end, id).is_some(),
        )?;

        Ok((
            Self {
                graph_id,
                n_triples,
                local_s,
                local_p,
                local_o,
                sp,
                bp,
                so,
                bo,
                pred_offsets,
                pred_counts,
                pred_totals,
                pred_index_data,
                obj_offsets,
                obj_counts,
                obj_index_data,
            },
            pos,
        ))
    }
}

// ---------------------------------------------------------------------------
// Partition-local query primitives (all operate on a `PartitionRef` BY VALUE).
// ---------------------------------------------------------------------------

/// Binary-search `map` (ascending) for `unified`, returning its local index.
fn local_lookup(map: IntVectorRef<'_>, unified: PackTermId) -> Option<u64> {
    let mut lo = 0usize;
    let mut hi = map.len();
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        match map.get(mid).cmp(&unified) {
            Ordering::Less => lo = mid + 1,
            Ordering::Greater => hi = mid,
            Ordering::Equal => return Some(mid as u64),
        }
    }
    None
}

/// Binary-search `vec[start..end)` (ascending within that range) for `target`.
fn binary_search_range(
    vec: IntVectorRef<'_>,
    start: usize,
    end: usize,
    target: u64,
) -> Option<usize> {
    let mut lo = start;
    let mut hi = end;
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        match vec.get(mid).cmp(&target) {
            Ordering::Less => lo = mid + 1,
            Ordering::Greater => hi = mid,
            Ordering::Equal => return Some(mid),
        }
    }
    None
}

/// Subject `local_s`'s slice `[start, end)` into `sp` (mark-last convention over
/// `bp` — see the [module docs](self)).
fn subject_slice(part: &PartitionRef<'_>, local_s: u64) -> (usize, usize) {
    part.bp
        .mark_last_range(local_s as usize)
        .expect("dense local subject numbering guarantees a bp boundary bit per subject")
}

/// `Sp` position `sp_pos`'s object slice `[start, end)` into `so` (identical
/// mark-last convention over `bo`, substituting `Sp`-position for subject).
fn sp_pair_slice(part: &PartitionRef<'_>, sp_pos: u64) -> (usize, usize) {
    part.bo
        .mark_last_range(sp_pos as usize)
        .expect("every sp position has a bo boundary bit")
}

/// The local subject id owning `Sp` position `sp_pos` (the count of
/// subject-groups already closed strictly before it).
fn subject_of(part: &PartitionRef<'_>, sp_pos: u64) -> u64 {
    part.bp.rank1(sp_pos as usize) as u64
}

/// The exact triple count for subject `local_s`: the union of its per-predicate
/// `So` slices is itself contiguous (triples are visited subject-major during
/// encoding), so this is one subtraction after two `select1` calls — no walk.
fn subject_triple_count(part: &PartitionRef<'_>, local_s: u64) -> usize {
    let (start, end) = subject_slice(part, local_s);
    if start == end {
        return 0;
    }
    let (o_first_start, _) = sp_pair_slice(part, start as u64);
    let (_, o_last_end) = sp_pair_slice(part, (end - 1) as u64);
    o_last_end - o_first_start
}

/// Decode a FoQ index's delta list for local id `local_id`, lazily, already
/// validated at [`PartitionRef::from_bytes`] time (so every `.expect` here is a
/// broken-invariant bug, not a data-dependent error).
fn foq_list<'a>(
    data: &'a [u8],
    offsets: IntVectorRef<'_>,
    counts: IntVectorRef<'_>,
    local_id: u64,
) -> impl Iterator<Item = u64> + 'a {
    let count = counts.get(local_id as usize) as usize;
    let offset = offsets.get(local_id as usize) as usize;
    DeltaListRef::new(&data[offset..], count)
        .map(|r| r.expect("validated at PartitionRef::from_bytes time"))
}

impl<'a> PartitionRef<'a> {
    /// Each object completes one triple. Rank counts the preceding complete
    /// groups, first to find its pair, then to find the pair's subject.
    fn rows(&self) -> impl Iterator<Item = (u64, u64, u64)> + use<'a> {
        let Self { sp, bp, so, bo, .. } = *self;
        (0..so.len()).map(move |i| {
            let pair = bo.rank1(i);
            (bp.rank1(pair) as u64, sp.get(pair), so.get(i))
        })
    }

    fn unified(&self, (s, p, o): (u64, u64, u64)) -> (u64, u64, u64, Option<u64>) {
        (
            self.local_s.get(s as usize),
            self.local_p.get(p as usize),
            self.local_o.get(o as usize),
            self.graph_id,
        )
    }
}

/// Iterate one partition's triples, as LOCAL `(local_s, local_p, local_o)`
/// rows, matching the unified-id pattern `(s, p, o)` (each `None` = unbound). A
/// bound axis whose unified id has no local id in this partition yields nothing
/// (no partial match is possible). Dispatches to the access path documented in
/// the [module docs](self) table, based on which axes are bound.
fn partition_rows<'a>(
    part: &PartitionRef<'a>,
    s: Option<PackTermId>,
    p: Option<PackTermId>,
    o: Option<PackTermId>,
) -> Box<dyn Iterator<Item = (u64, u64, u64)> + Send + 'a> {
    let local_s = match s {
        Some(u) => match local_lookup(part.local_s, u) {
            Some(l) => Some(l),
            None => return Box::new(std::iter::empty()),
        },
        None => None,
    };
    let local_p = match p {
        Some(u) => match local_lookup(part.local_p, u) {
            Some(l) => Some(l),
            None => return Box::new(std::iter::empty()),
        },
        None => None,
    };
    let local_o = match o {
        Some(u) => match local_lookup(part.local_o, u) {
            Some(l) => Some(l),
            None => return Box::new(std::iter::empty()),
        },
        None => None,
    };
    // Own a fresh copy (cheap: `PartitionRef` is `Copy`) for the closures below
    // to move into the returned `Box<dyn Iterator + 'a>` — they must outlive this
    // call, which a borrow of the `&PartitionRef<'a>` parameter cannot.
    let part = *part;

    match (local_s, local_p, local_o) {
        (Some(ls), Some(lp), Some(lo)) => {
            let (start, end) = subject_slice(&part, ls);
            let found = binary_search_range(part.sp, start, end, lp).and_then(|i| {
                let (ostart, oend) = sp_pair_slice(&part, i as u64);
                binary_search_range(part.so, ostart, oend, lo)
            });
            Box::new(found.map(|_| (ls, lp, lo)).into_iter())
        }
        (Some(ls), Some(lp), None) => {
            let (start, end) = subject_slice(&part, ls);
            let (ostart, oend) = binary_search_range(part.sp, start, end, lp)
                .map_or((0, 0), |i| sp_pair_slice(&part, i as u64));
            Box::new((ostart..oend).map(move |oi| (ls, lp, part.so.get(oi))))
        }
        (Some(ls), None, Some(lo)) => {
            let (start, end) = subject_slice(&part, ls);
            Box::new((start..end).filter_map(move |i| {
                let p = part.sp.get(i);
                let (ostart, oend) = sp_pair_slice(&part, i as u64);
                binary_search_range(part.so, ostart, oend, lo).map(|_| (ls, p, lo))
            }))
        }
        (Some(ls), None, None) => {
            let (start, end) = subject_slice(&part, ls);
            Box::new((start..end).flat_map(move |i| {
                let p = part.sp.get(i);
                let (ostart, oend) = sp_pair_slice(&part, i as u64);
                (ostart..oend).map(move |oi| (ls, p, part.so.get(oi)))
            }))
        }
        (None, Some(lp), Some(lo)) => {
            // The answer is the `Sp` positions both FoQ lists hold, and either list
            // alone can decide it: an object-index position is in the predicate list
            // exactly when `Sp` holds `lp` there, and a predicate-index position is in
            // the object list exactly when `lo` is in that position's `So` slice. So
            // only the SHORTER list is decoded, each entry is tested, and the
            // positions come out ascending, as a merge of the two would give them.
            // The lengths are rarely alike: on the WatDiv and LUBM query sets one
            // list was at least 32 times the other in 1,090 of 1,520 calls, and a
            // merge decoded every entry of the long list to answer them.
            let p_count = part.pred_counts.get(lp as usize);
            let o_count = part.obj_counts.get(lo as usize);
            if o_count <= p_count {
                Box::new(
                    foq_list(part.obj_index_data, part.obj_offsets, part.obj_counts, lo)
                        .filter(move |&pos| part.sp.get(pos as usize) == lp)
                        .map(move |pos| (subject_of(&part, pos), lp, lo)),
                )
            } else {
                Box::new(
                    foq_list(
                        part.pred_index_data,
                        part.pred_offsets,
                        part.pred_counts,
                        lp,
                    )
                    .filter(move |&pos| {
                        let (ostart, oend) = sp_pair_slice(&part, pos);
                        binary_search_range(part.so, ostart, oend, lo).is_some()
                    })
                    .map(move |pos| (subject_of(&part, pos), lp, lo)),
                )
            }
        }
        (None, Some(lp), None) => {
            let positions = foq_list(
                part.pred_index_data,
                part.pred_offsets,
                part.pred_counts,
                lp,
            );
            Box::new(positions.flat_map(move |pos| {
                let ls = subject_of(&part, pos);
                let (ostart, oend) = sp_pair_slice(&part, pos);
                (ostart..oend).map(move |oi| (ls, lp, part.so.get(oi)))
            }))
        }
        (None, None, Some(lo)) => {
            let positions = foq_list(part.obj_index_data, part.obj_offsets, part.obj_counts, lo);
            Box::new(positions.map(move |pos| {
                let ls = subject_of(&part, pos);
                let lp = part.sp.get(pos as usize);
                (ls, lp, lo)
            }))
        }
        (None, None, None) => Box::new(part.rows()),
    }
}

/// A cheap (`O(1)`/`O(log n)`, index-sizes-only) upper bound on the number of
/// rows [`partition_rows`] would yield for the same pattern — see
/// [`TriplesRef::cardinality_upper_bound`].
fn partition_upper_bound(
    part: &PartitionRef<'_>,
    s: Option<PackTermId>,
    p: Option<PackTermId>,
    o: Option<PackTermId>,
) -> usize {
    let local_s = s.map(|u| local_lookup(part.local_s, u));
    let local_p = p.map(|u| local_lookup(part.local_p, u));
    let local_o = o.map(|u| local_lookup(part.local_o, u));
    if local_s == Some(None) || local_p == Some(None) || local_o == Some(None) {
        return 0;
    }
    let local_s = local_s.flatten();
    let local_p = local_p.flatten();
    let local_o = local_o.flatten();

    match (local_s, local_p, local_o) {
        (Some(ls), Some(lp), Some(_)) => {
            let (start, end) = subject_slice(part, ls);
            usize::from(binary_search_range(part.sp, start, end, lp).is_some())
        }
        (Some(ls), Some(lp), None) => {
            let (start, end) = subject_slice(part, ls);
            binary_search_range(part.sp, start, end, lp).map_or(0, |i| {
                let (os, oe) = sp_pair_slice(part, i as u64);
                oe - os
            })
        }
        (Some(ls), None, Some(_)) => {
            let (start, end) = subject_slice(part, ls);
            end - start
        }
        (Some(ls), None, None) => subject_triple_count(part, ls),
        (None, Some(lp), Some(lo)) => {
            let pred_groups = part.pred_counts.get(lp as usize) as usize;
            let obj_triples = part.obj_counts.get(lo as usize) as usize;
            pred_groups.min(obj_triples)
        }
        (None, Some(lp), None) => part.pred_totals.get(lp as usize) as usize,
        (None, None, Some(lo)) => part.obj_counts.get(lo as usize) as usize,
        (None, None, None) => part.n_triples as usize,
    }
}

// ---------------------------------------------------------------------------
// TriplesRef — the borrowed, queryable, zero-copy reader.
// ---------------------------------------------------------------------------

/// The borrowed, zero-copy, queryable form of a graph-partitioned bitmap-triples
/// buffer, opened via [`from_bytes`](Self::from_bytes). Partition 0 is always
/// the default graph (possibly empty); every other partition is a named graph,
/// stored strictly ascending by graph unified id. See the [module docs](self)
/// for the two-level adjacency, the FoQ indexes, and the per-shape access path.
#[derive(Debug, Clone)]
pub struct TriplesRef<'a> {
    /// Partition 0 = default graph; partitions `[1..]` = named graphs, ascending
    /// by graph unified id (also the [`GraphMatch::Any`] union order).
    partitions: Vec<PartitionRef<'a>>,
}

impl<'a> TriplesRef<'a> {
    /// Parse [`Triples::to_bytes`]'s output. Zero-copy: every `Sp`/`Bp`/`So`/`Bo`
    /// array and every FoQ index's bytes alias `bytes` directly.
    ///
    /// # Errors
    ///
    /// [`PackTriplesError`] on truncation or any structural inconsistency (see
    /// the [module docs](self); every invariant is checked once, here, so a
    /// later query never panics on a successfully-opened buffer).
    pub fn from_bytes(bytes: &'a [u8]) -> Result<Self, PackTriplesError> {
        Self::open(bytes, &mut super::limits::Rows::standalone())
    }

    pub(super) fn open(
        bytes: &'a [u8],
        rows: &mut super::limits::Rows<'_>,
    ) -> Result<Self, PackTriplesError> {
        let version = *bytes.first().ok_or(PackTriplesError::Truncated {
            needed: 1,
            found: 0,
        })?;
        if version != TRIPLES_FORMAT_VERSION {
            return Err(PackTriplesError::Malformed(
                "triples: unsupported format version",
            ));
        }
        let mut pos = 1usize;
        let partition_count = super::bits::read_size(bytes, &mut pos)?;
        if partition_count == 0 {
            return Err(PackTriplesError::Malformed(
                "triples: missing the mandatory default-graph partition",
            ));
        }
        rows.limits
            .check(
                purrdf_lex::allocation::CapacitySpace::PackGraphs,
                (partition_count - 1) as u128,
            )
            .map_err(PackTriplesError::Storage)?;
        // Each partition needs its length, graph and triple count, even when empty.
        if partition_count > (bytes.len() - pos) / 24 {
            return Err(PackTriplesError::Malformed(
                "triples: partition count exceeds input",
            ));
        }
        let mut partitions = Vec::new();
        partitions.try_reserve_exact(partition_count).map_err(|_| {
            PackTriplesError::Storage(purrdf_lex::allocation::StorageError::AllocationFailed)
        })?;
        for idx in 0..partition_count {
            let plen = super::bits::read_size(bytes, &mut pos)?;
            let end = pos.checked_add(plen).ok_or(PackTriplesError::Malformed(
                "triples: partition length overflow",
            ))?;
            let pbytes = bytes.get(pos..end).ok_or(PackTriplesError::Truncated {
                needed: end,
                found: bytes.len(),
            })?;
            let (partition, consumed) = PartitionRef::from_bytes(pbytes, rows)?;
            if consumed != pbytes.len() {
                return Err(PackTriplesError::Malformed(
                    "triples: partition block has trailing garbage",
                ));
            }
            if idx == 0 {
                if partition.graph_id.is_some() {
                    return Err(PackTriplesError::Malformed(
                        "triples: partition 0 must be the default graph",
                    ));
                }
            } else if partition.graph_id.is_none() {
                return Err(PackTriplesError::Malformed(
                    "triples: only partition 0 may be the default graph",
                ));
            }
            pos += plen;
            partitions.push(partition);
        }
        if rows.dict.is_some() && pos != bytes.len() {
            return Err(PackTriplesError::Malformed(
                "triples: trailing section bytes",
            ));
        }

        if !partitions.is_sorted_by(|a, b| a.graph_id < b.graph_id) {
            return Err(PackTriplesError::Malformed(
                "triples: named-graph partitions are not strictly ascending by graph id",
            ));
        }

        Ok(Self { partitions })
    }

    /// The adjacency lists can only reference terms in these local maps.
    /// Check a shared subject or predicate once per partition.
    pub(super) fn check_positions<E>(&self, dict: &PackDict) -> Result<(), super::PackError<E>> {
        use crate::ir::validate::Position;
        for part in &self.partitions {
            for (ids, role) in [
                (part.local_s, Position::Subject),
                (part.local_p, Position::Predicate),
            ] {
                dict.check_column(ids, role)?;
            }
        }
        Ok(())
    }

    /// Select the partitions `g` addresses, in the fixed deterministic order
    /// (`Any` = partition 0 then named graphs ascending; `Default` = just
    /// partition 0; `Named` = just that one partition, or none if absent).
    fn selected_partitions(&self, g: GraphMatch<PackTermId>) -> &[PartitionRef<'a>] {
        match g {
            GraphMatch::Default => &self.partitions[..1],
            GraphMatch::Named(gid) => self
                .partitions
                .binary_search_by_key(&Some(gid), |p| p.graph_id)
                .map_or(&[], |i| &self.partitions[i..=i]),
            GraphMatch::Any => &self.partitions,
        }
    }

    /// Every quad matching the unified-id pattern `(s, p, o)` (each `None` =
    /// unbound) and `g`, as `(s_uni, p_uni, o_uni, g_uni)` rows (`g_uni` is
    /// `None` for a default-graph row). Iterates without decompressing any
    /// partition it does not need to touch — see the [module docs](self) for
    /// the access path chosen per pattern shape.
    pub fn pattern(
        &self,
        s: Option<PackTermId>,
        p: Option<PackTermId>,
        o: Option<PackTermId>,
        g: GraphMatch<PackTermId>,
    ) -> impl Iterator<Item = (PackTermId, PackTermId, PackTermId, Option<PackTermId>)> + '_ {
        self.selected_partitions(g)
            .iter()
            .flat_map(move |part| partition_rows(part, s, p, o).map(move |row| part.unified(row)))
    }

    /// Every quad in every partition (default graph first, then named graphs
    /// ascending by graph id) — equivalent to
    /// `pattern(None, None, None, GraphMatch::Any)`.
    pub fn all_quads(
        &self,
    ) -> impl Iterator<Item = (PackTermId, PackTermId, PackTermId, Option<PackTermId>)> + '_ {
        self.partitions
            .iter()
            .flat_map(|part| part.rows().map(move |row| part.unified(row)))
    }

    /// Every named graph partition's unified id, ascending: each graph that owns a
    /// base quad and each declaration-only graph. Graphs that own only
    /// statement-layer rows have no partition; `PackView`'s
    /// [`DatasetView::named_graphs`](crate::DatasetView::named_graphs) adds them
    /// from the side tables.
    pub fn named_graph_ids(&self) -> impl Iterator<Item = PackTermId> + '_ {
        self.partitions.iter().filter_map(|part| part.graph_id)
    }

    /// Whether [`named_graph_ids`](Self::named_graph_ids) yields `graph`: one lookup in
    /// the graph-to-partition index.
    pub(crate) fn has_named_graph(&self, graph: PackTermId) -> bool {
        !self
            .selected_partitions(GraphMatch::Named(graph))
            .is_empty()
    }

    /// A cheap (`O(partitions)` × `O(1)`/`O(log n)` per partition, derived only
    /// from index SIZES — never a materialized count) upper bound on
    /// [`pattern`](Self::pattern)'s row count for the same arguments. For cost
    /// ranking only (`cardinality_estimate`), never an exact `COUNT`.
    #[must_use]
    pub fn cardinality_upper_bound(
        &self,
        s: Option<PackTermId>,
        p: Option<PackTermId>,
        o: Option<PackTermId>,
        g: GraphMatch<PackTermId>,
    ) -> usize {
        self.selected_partitions(g)
            .iter()
            .map(|part| partition_upper_bound(part, s, p, o))
            .sum()
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn in_range_postings_must_point_to_their_own_predicate_and_object() {
        let valid = encode_partition(None, &[(1, 2, 3), (1, 4, 5)]);
        let parse = |bytes: &[u8]| {
            PartitionRef::from_bytes(bytes, &mut super::super::limits::Rows::standalone()).map(
                |(part, _)| {
                    [part.pred_index_data, part.obj_index_data]
                        .map(|data| data.as_ptr() as usize - bytes.as_ptr() as usize)
                },
            )
        };
        let unknown = encode_partition(None, &[(0, 2, 3), (1, 4, 5)]);
        assert!(matches!(
            parse(&unknown),
            Err(PackTriplesError::Malformed(
                "triples: local map references an unknown term"
            ))
        ));
        for start in parse(&valid).unwrap() {
            let mut swapped = valid.clone();
            swapped.swap(start, start + 1);
            assert!(matches!(
                parse(&swapped),
                Err(PackTriplesError::Malformed(
                    "triples: posting disagrees with primary rows"
                ))
            ));
        }
    }
    use crate::ir::pack::dict::PackDict;
    use crate::{RdfDataset, RdfDatasetBuilder, TermValue};

    fn iri(name: &str) -> TermValue {
        TermValue::iri(format!("http://example.org/{name}"))
    }

    /// Encode `dataset` end-to-end (dict + triples) and open the borrowed
    /// reader over freshly-serialized bytes — the standard test fixture path.
    fn build_and_open(dataset: &RdfDataset) -> (PackDict, Vec<u8>) {
        let dict_bytes = PackDict::encode(dataset).to_bytes();
        let dict = PackDict::open(&dict_bytes).expect("dict opens");
        let triples_bytes = Triples::encode(&dict, dataset).to_bytes();
        (dict, triples_bytes)
    }

    #[test]
    fn single_subject_single_predicate_single_object_partition() {
        // The minimal non-empty partition: one triple. Boundary convention check
        // (subject with exactly one predicate group, predicate with exactly one
        // object) at the smallest possible scale.
        let mut b = RdfDatasetBuilder::new();
        let s = b.intern_iri("http://example.org/s").unwrap();
        let p = b.intern_iri("http://example.org/p").unwrap();
        let o = b.intern_iri("http://example.org/o").unwrap();
        b.push_quad(s, p, o, None).unwrap();
        let dataset = b.freeze().expect("valid dataset");

        let (dict, bytes) = build_and_open(&dataset);
        let triples = TriplesRef::from_bytes(&bytes).expect("opens");

        let s_id = dict.id_by_value(&iri("s")).expect("present");
        let p_id = dict.predicate_id_by_value(&iri("p")).expect("present");
        let o_id = dict.id_by_value(&iri("o")).expect("present");

        let rows: Vec<_> = triples.pattern(None, None, None, GraphMatch::Any).collect();
        assert_eq!(rows, vec![(s_id, p_id, o_id, None)]);

        // Every one of the 8 shapes on this single triple.
        assert_eq!(
            triples
                .pattern(Some(s_id), Some(p_id), Some(o_id), GraphMatch::Any)
                .count(),
            1
        );
        assert_eq!(
            triples
                .pattern(Some(s_id), Some(p_id), None, GraphMatch::Any)
                .count(),
            1
        );
        assert_eq!(
            triples
                .pattern(Some(s_id), None, Some(o_id), GraphMatch::Any)
                .count(),
            1
        );
        assert_eq!(
            triples
                .pattern(Some(s_id), None, None, GraphMatch::Any)
                .count(),
            1
        );
        assert_eq!(
            triples
                .pattern(None, Some(p_id), Some(o_id), GraphMatch::Any)
                .count(),
            1
        );
        assert_eq!(
            triples
                .pattern(None, Some(p_id), None, GraphMatch::Any)
                .count(),
            1
        );
        assert_eq!(
            triples
                .pattern(None, None, Some(o_id), GraphMatch::Any)
                .count(),
            1
        );
        assert_eq!(
            triples.pattern(None, None, None, GraphMatch::Any).count(),
            1
        );
    }

    #[test]
    fn multi_predicate_subject_groups_boundaries_correctly() {
        // "s" has two predicates, each with two objects: exercises the Bp/Bo
        // mark-last boundary convention across a group with >1 member.
        let mut b = RdfDatasetBuilder::new();
        let s = b.intern_iri("http://example.org/s").unwrap();
        let p1 = b.intern_iri("http://example.org/p1").unwrap();
        let p2 = b.intern_iri("http://example.org/p2").unwrap();
        let o1 = b.intern_iri("http://example.org/o1").unwrap();
        let o2 = b.intern_iri("http://example.org/o2").unwrap();
        let o3 = b.intern_iri("http://example.org/o3").unwrap();
        let o4 = b.intern_iri("http://example.org/o4").unwrap();
        b.push_quad(s, p1, o1, None).unwrap();
        b.push_quad(s, p1, o2, None).unwrap();
        b.push_quad(s, p2, o3, None).unwrap();
        b.push_quad(s, p2, o4, None).unwrap();
        let dataset = b.freeze().expect("valid dataset");

        let (dict, bytes) = build_and_open(&dataset);
        let triples = TriplesRef::from_bytes(&bytes).expect("opens");

        let s_id = dict.id_by_value(&iri("s")).expect("present");
        let p1_id = dict.predicate_id_by_value(&iri("p1")).expect("present");
        let p2_id = dict.predicate_id_by_value(&iri("p2")).expect("present");

        assert_eq!(
            triples
                .pattern(Some(s_id), Some(p1_id), None, GraphMatch::Any)
                .count(),
            2
        );
        assert_eq!(
            triples
                .pattern(Some(s_id), Some(p2_id), None, GraphMatch::Any)
                .count(),
            2
        );
        assert_eq!(
            triples
                .pattern(Some(s_id), None, None, GraphMatch::Any)
                .count(),
            4
        );
    }

    #[test]
    fn empty_default_graph_with_only_named_graph_quads() {
        // The default-graph partition (0) must still exist and be queryable
        // (empty), while a named graph carries all the data.
        let mut b = RdfDatasetBuilder::new();
        let s = b.intern_iri("http://example.org/s").unwrap();
        let p = b.intern_iri("http://example.org/p").unwrap();
        let o = b.intern_iri("http://example.org/o").unwrap();
        let g = b.intern_iri("http://example.org/g").unwrap();
        b.push_quad(s, p, o, Some(g)).unwrap();
        let dataset = b.freeze().expect("valid dataset");

        let (dict, bytes) = build_and_open(&dataset);
        let triples = TriplesRef::from_bytes(&bytes).expect("opens");

        assert_eq!(
            triples
                .pattern(None, None, None, GraphMatch::Default)
                .count(),
            0
        );
        let g_id = dict
            .id_by_value(&iri("g"))
            .expect("graph-name term present");
        assert_eq!(
            triples
                .pattern(None, None, None, GraphMatch::Named(g_id))
                .count(),
            1
        );
        assert_eq!(
            triples.pattern(None, None, None, GraphMatch::Any).count(),
            1
        );
        assert_eq!(triples.named_graph_ids().collect::<Vec<_>>(), vec![g_id]);
    }

    #[test]
    fn absent_unified_id_yields_no_rows() {
        let mut b = RdfDatasetBuilder::new();
        let s = b.intern_iri("http://example.org/s").unwrap();
        let p = b.intern_iri("http://example.org/p").unwrap();
        let o = b.intern_iri("http://example.org/o").unwrap();
        b.push_quad(s, p, o, None).unwrap();
        let dataset = b.freeze().expect("valid dataset");

        let (dict, bytes) = build_and_open(&dataset);
        let triples = TriplesRef::from_bytes(&bytes).expect("opens");

        // A unified id from a SEPARATE dictionary/dataset addresses nothing here.
        let mut other = RdfDatasetBuilder::new();
        let other_s = other.intern_iri("http://example.org/nowhere").unwrap();
        let other_p = other.intern_iri("http://example.org/p").unwrap();
        let other_o = other.intern_iri("http://example.org/o").unwrap();
        other.push_quad(other_s, other_p, other_o, None).unwrap();
        let other_dataset = other.freeze().expect("valid dataset");
        let other_dict =
            PackDict::open(&PackDict::encode(&other_dataset).to_bytes()).expect("opens");
        let absent_id = other_dict
            .id_by_value(&iri("nowhere"))
            .expect("present in the other dict");
        // `absent_id` is unified id 1 in ITS dict; whether or not it happens to
        // collide numerically with a real id in `dict`, it must not resolve to
        // "nowhere" in `triples` — the true guarantee is the id-not-found path:
        let never_used = dict.n_terms() + 1;
        assert_eq!(
            triples
                .pattern(Some(never_used), None, None, GraphMatch::Any)
                .count(),
            0
        );
        let _ = absent_id; // silence unused-binding lints while keeping the setup documented
    }

    #[test]
    fn cardinality_upper_bound_never_undershoots_actual_rows() {
        let mut b = RdfDatasetBuilder::new();
        let s1 = b.intern_iri("http://example.org/s1").unwrap();
        let s2 = b.intern_iri("http://example.org/s2").unwrap();
        let p = b.intern_iri("http://example.org/p").unwrap();
        let o1 = b.intern_iri("http://example.org/o1").unwrap();
        let o2 = b.intern_iri("http://example.org/o2").unwrap();
        b.push_quad(s1, p, o1, None).unwrap();
        b.push_quad(s1, p, o2, None).unwrap();
        b.push_quad(s2, p, o1, None).unwrap();
        let dataset = b.freeze().expect("valid dataset");

        let (dict, bytes) = build_and_open(&dataset);
        let triples = TriplesRef::from_bytes(&bytes).expect("opens");
        let p_id = dict.predicate_id_by_value(&iri("p")).expect("present");
        let o1_id = dict.id_by_value(&iri("o1")).expect("present");

        for (s, p, o) in [
            (None, None, None),
            (None, Some(p_id), None),
            (None, None, Some(o1_id)),
            (None, Some(p_id), Some(o1_id)),
        ] {
            let actual = triples.pattern(s, p, o, GraphMatch::Any).count();
            let bound = triples.cardinality_upper_bound(s, p, o, GraphMatch::Any);
            assert!(
                bound >= actual,
                "bound {bound} < actual {actual} for ({s:?},{p:?},{o:?})"
            );
        }
    }

    #[test]
    fn to_bytes_round_trips_via_from_bytes() {
        let mut b = RdfDatasetBuilder::new();
        let s = b.intern_iri("http://example.org/s").unwrap();
        let p = b.intern_iri("http://example.org/p").unwrap();
        let o = b.intern_iri("http://example.org/o").unwrap();
        b.push_quad(s, p, o, None).unwrap();
        let dataset = b.freeze().expect("valid dataset");
        let dict = PackDict::open(&PackDict::encode(&dataset).to_bytes()).expect("opens");
        let encoded = Triples::encode(&dict, &dataset);
        let bytes_a = encoded.to_bytes();
        let bytes_b = encoded.to_bytes();
        assert_eq!(bytes_a, bytes_b, "to_bytes is deterministic");
        let a = TriplesRef::from_bytes(&bytes_a).expect("opens");
        let b_ref = TriplesRef::from_bytes(&bytes_b).expect("opens");
        let rows_a: Vec<_> = a.pattern(None, None, None, GraphMatch::Any).collect();
        let rows_b: Vec<_> = b_ref.pattern(None, None, None, GraphMatch::Any).collect();
        assert_eq!(rows_a, rows_b);
    }

    /// `sum_int_vector` is the private cross-check helper `PartitionRef::from_bytes`
    /// uses to verify a FoQ index's per-entry counts add up to the expected total
    /// (e.g. `pred_counts` summing to `sp.len()`). Built directly from an
    /// [`IntVector`]/[`IntVectorRef`] pair (rather than round-tripped through a
    /// whole encoded pack) because a REAL pack's counts vectors are always sized
    /// off actual (small) triple counts, so no realistic dataset can ever push
    /// their sum past `u64::MAX` — this unit test constructs the overflow
    /// directly, at the width-64 ceiling the format allows, to prove the helper
    /// itself fails closed rather than panicking or wrapping. The end-to-end
    /// byte-tamper proof that a pack whose stored counts overflow is REJECTED
    /// (not merely that this helper returns `None`) lives in
    /// `tests/pack_triples.rs`'s
    /// `from_bytes_rejects_a_triples_index_whose_counts_overflow`.
    #[test]
    fn sum_int_vector_returns_none_on_overflow() {
        let mut v = IntVector::with_width(64);
        v.push(u64::MAX);
        v.push(u64::MAX);
        let bytes = v.to_bytes();
        let vec_ref = IntVectorRef::from_bytes(&bytes).expect("valid int_vector encoding");
        assert_eq!(
            sum_int_vector(vec_ref),
            None,
            "two u64::MAX entries must overflow, not wrap, when summed"
        );
    }

    #[test]
    fn sum_int_vector_returns_some_correct_sum_when_not_overflowing() {
        let mut v = IntVector::with_width(64);
        v.push(3);
        v.push(4);
        v.push(5);
        let bytes = v.to_bytes();
        let vec_ref = IntVectorRef::from_bytes(&bytes).expect("valid int_vector encoding");
        assert_eq!(sum_int_vector(vec_ref), Some(12));
    }

    #[test]
    fn from_bytes_rejects_truncated_input() {
        let mut b = RdfDatasetBuilder::new();
        let s = b.intern_iri("http://example.org/s").unwrap();
        let p = b.intern_iri("http://example.org/p").unwrap();
        let o = b.intern_iri("http://example.org/o").unwrap();
        b.push_quad(s, p, o, None).unwrap();
        let dataset = b.freeze().expect("valid dataset");
        let dict = PackDict::open(&PackDict::encode(&dataset).to_bytes()).expect("opens");
        let bytes = Triples::encode(&dict, &dataset).to_bytes();
        let err = TriplesRef::from_bytes(&bytes[..bytes.len() - 1]).unwrap_err();
        assert!(matches!(
            err,
            PackTriplesError::Truncated { .. } | PackTriplesError::Malformed(_)
        ));
    }

    /// Merge both complete FoQ lists as the oracle for [`partition_rows`].
    fn merge_intersect_rows(part: &PartitionRef<'_>, lp: u64, lo: u64) -> Vec<(u64, u64, u64)> {
        let p_positions: Vec<_> = foq_list(
            part.pred_index_data,
            part.pred_offsets,
            part.pred_counts,
            lp,
        )
        .collect();
        let o_positions: Vec<_> =
            foq_list(part.obj_index_data, part.obj_offsets, part.obj_counts, lo).collect();
        let mut common = Vec::new();
        let (mut i, mut j) = (0usize, 0usize);
        while i < p_positions.len() && j < o_positions.len() {
            match p_positions[i].cmp(&o_positions[j]) {
                Ordering::Less => i += 1,
                Ordering::Greater => j += 1,
                Ordering::Equal => {
                    common.push(p_positions[i]);
                    i += 1;
                    j += 1;
                }
            }
        }
        common
            .into_iter()
            .map(|pos| (subject_of(part, pos), lp, lo))
            .collect()
    }

    #[test]
    fn predicate_object_probe_of_the_shorter_list_equals_the_merge_intersect() {
        // Two partitions whose lists are skewed both ways: a dense predicate that
        // reaches every object, predicates that reach one object each, an object
        // every subject reaches through several predicates, and objects reached
        // once. Every (local predicate, local object) pair of each partition is
        // compared with the merge, rows and order.
        let mut b = RdfDatasetBuilder::new();
        let graph = b.intern_iri("http://example.org/g").unwrap();
        let dense = b.intern_iri("http://example.org/dense").unwrap();
        let hub = b.intern_iri("http://example.org/hub").unwrap();
        let preds: Vec<_> = (0..9)
            .map(|k| b.intern_iri(&format!("http://example.org/p{k}")).unwrap())
            .collect();
        let objs: Vec<_> = (0..13)
            .map(|k| b.intern_iri(&format!("http://example.org/o{k}")).unwrap())
            .collect();
        for s in 0..300_usize {
            let subject = b.intern_iri(&format!("http://example.org/s{s}")).unwrap();
            let g = (s % 4 == 3).then_some(graph);
            b.push_quad(subject, dense, objs[s % 13], g).unwrap();
            b.push_quad(subject, dense, hub, g).unwrap();
            b.push_quad(subject, preds[s % 9], hub, g).unwrap();
            if s % 37 == 0 {
                b.push_quad(subject, preds[s % 5], objs[s % 7], g).unwrap();
            }
            if s % 101 == 0 {
                b.push_quad(subject, preds[8], objs[12], g).unwrap();
            }
        }
        let dataset = b.freeze().expect("valid dataset");
        let (_dict, bytes) = build_and_open(&dataset);
        let triples = TriplesRef::from_bytes(&bytes).expect("opens");

        let (mut object_side, mut predicate_side, mut hits) = (0, 0, 0);
        for part in &triples.partitions {
            for lp in 0..part.local_p.len() as u64 {
                for lo in 0..part.local_o.len() as u64 {
                    let p_count = part.pred_counts.get(lp as usize);
                    let o_count = part.obj_counts.get(lo as usize);
                    if o_count <= p_count {
                        object_side += 1;
                    } else {
                        predicate_side += 1;
                    }
                    let expected = merge_intersect_rows(part, lp, lo);
                    hits += expected.len();
                    let local_p = Some(part.local_p.get(lp as usize));
                    let local_o = Some(part.local_o.get(lo as usize));
                    let actual: Vec<_> = partition_rows(part, None, local_p, local_o).collect();
                    assert_eq!(
                        actual, expected,
                        "partition {:?}, p {lp}, o {lo}",
                        part.graph_id
                    );
                }
            }
        }
        assert_eq!(triples.partitions.len(), 2);
        // Both probes ran, and the pairs were not all empty.
        assert!(
            object_side > 0 && predicate_side > 0,
            "{object_side} / {predicate_side}"
        );
        assert!(hits > 0);
    }
}
