<!-- SPDX-License-Identifier: CC-BY-4.0 -->
# Optimizing with `purrdf-core`

The RDF 1.2 kernel: the interned dataset IR, `DatasetView`, canonicalization,
segmented snapshots and the shared fixed-key tables. Overview in the
[crate README](README.md); the snapshot format is in
[STORAGE.md](STORAGE.md); the canonical profile is in
[the canonical profile](../../docs/RDF12-CANON-PROFILE.md).

## Automatic

- **Pattern searches.** The compatibility translator and `purrdf-regex`
  share a single parse for the matcher and the byte filter. XML name classes
  write their ranges directly into the translation and reuse the folded
  spelling under `i`. ECMA-to-XSD emission reuses the parsed expression
  that establishes grammar compatibility. Metered XPath tests recognize short literals,
  anchored prefixes and full-input runs with at most one variable count
  without building a search frontier. These scans use one cursor slot and
  hold no pending alternatives. Capture and replacement order still
  comes from the ordered machines.

- **Interning.** `RdfDatasetBuilder` stores every term once in a string arena;
  quad rows are copyable `TermId`s (four-byte ids, sixteen-byte quad rows).
  Duplicate rows are not stored twice.
- **Borrowed reads.** Resident `RdfDataset` guards are borrowed `TermRef` values
  with an `Infallible` error type, so reads allocate nothing.
- **Fixed-key tables.** `FastMap`, `FastSet`, `IdSet` and `FastHasher` use the
  fixed-key `purrdf-hash` hasher. Iteration order is unspecified; sort ids
  before any byte-stable output.
- **Static dispatch.** `DatasetView` is statically dispatched; views are read in
  place (a composite or delta view canonicalizes without building an
  `RdfDataset`).
- **Cheap snapshots.** `MutableDataset::snapshot_view()` returns a
  `DeltaDatasetView` sharing the base dictionary and indexes; only added rows
  are frozen.
- **Digest without a document.** `try_canonical_digest_view` hashes the canonical
  line sequence with the document never built. For an already folded input,
  `canonical_labelling::digest_fold` returns placements and a canonical digest.
  It sorts line ordinals and reuses one encoding buffer instead of keeping
  every expanded canonical line.
- **Relabel and flatten a view in place.** `canonical_relabel_view` labels and
  rewrites any `DatasetView`, and `flat_default_graph_quads_view` streams its flat
  value quads, with no frozen copy of the view first. `canonical_relabel` and
  `RdfDataset::flat_default_graph_quads` delegate to them. Over a delta of 32 rows
  on a 4,608-row base (`cargo bench -p purrdf-core --bench view_relabel_alloc`),
  relabelling the view allocated 9,957,142 bytes in 110,433 allocations against
  11,139,708 bytes in 111,115 for freezing the delta and relabelling the copy;
  both retain 351,694 bytes. The 1.18 MB and 682 allocations the view path does
  not pay are the freeze of the intermediate copy. The labelling alone allocates
  109,759 times over the view and over the copy, with 8,333,128 and 8,194,904
  bytes requested, so the labelling reads the view in place; what a relabel adds
  to it is the one output build and freeze. Measured on an AMD Ryzen AI Max+ 395
  (32 threads), Linux 7.3, rustc nightly 2026-11-16, the release bench profile,
  report only. Wall time under host load is not stable enough to state.

## Opt-in

- **Bulk replay with a known count.** `RdfDatasetBuilder::replay_quads(count,
  rows)` reserves the row buffer and deduplication index from the count before
  replay; `extend_quads` takes an iterator without a count.
- **Admission variants.** Most builder methods have a `*_with_memory` form (for
  example `freeze_with_memory`, `push_quad_with_memory`) taking a `Memory` over
  an `Admission`, so a caller can refuse growth with a typed error
  (`StorageError`, or `NativeBuildError` from `freeze_with_memory`).
- **Bound subject and predicate reads.** `DatasetView::quads_for_subject_predicate`
  uses the resident dataset's frozen SPOG prefix or a warm graph-leading
  prefix, without initializing a secondary index. `try_reifier_quads_for_components`
  exposes a resident
  reifier index allocation refusal separately from an operational view error.
- **Prepared canonical state.** `prepare_canon_view(view, request, &mut control)`
  returns a `PreparedCanon`; `try_canonicalize_prepared_view`,
  `try_digest_prepared_view`, `try_blake3_prepared_view` and
  `try_lines_digest_prepared_view` then produce the document or a digest without
  searching again over the same snapshot.
- **Canonicalization control.** `CanonicalizationControl::new(policy, stop)` with
  `SearchPolicy::Finite(u64)` or `Unlimited` and an optional `StopSignal`. The
  builders `with_rdfc_issuer_admission`, `with_rdfc_position_path_admission` and
  `with_rdfc_related_inventory_admission` admit more search scratch to the
  caller's account.
- **View limits.** `ViewLimits { max_sources, max_terms, max_rows,
  max_payload_bytes, max_auxiliary_bytes }` with
  `MutableDataset::snapshot_view_with_limits`.
- **Segmented snapshots.** `SegmentedBuilder` (`intern_batch`) seals a front-coded
  dictionary and row streams; `SegmentedSession` reopens it for sparse reads under
  explicit budgets (STORAGE.md).
- **Persisted page metadata.** `PagePart::seal` builds a closed page's translation
  and summary once; `PagePart::encode` and `GlobalDictionary::encode` write them
  and `PagePart::decode` and `GlobalDictionary::decode` read them back, so
  `PagedDataset::from_parts` opens a set of pages without decoding any page. The
  stored summary carries one source-directory record of 37 bytes per row, so the
  stored size grows with the row count of the page; reading it is cheaper than
  decoding the page but is not constant in the page size. Decoding recomputes the
  summary digest and the statistics fingerprint, and the admission digest check
  still certifies each page that is read.
- **Compiled-pattern reuse.** `xsd_regex::xpath::PatternCache` retains at most one
  successful compiled program and reuses it when the profile, source and flags
  match; it keeps no lookup table.

```rust,ignore
use purrdf_core::{RdfDatasetBuilder, RdfLiteral};

let mut b = RdfDatasetBuilder::new();
let s = b.intern_iri("https://example.org/s")?;
let p = b.intern_iri("https://example.org/p")?;
let o = b.intern_literal(RdfLiteral::simple("v"))?;
b.push_quad(s, p, o, None)?;
let ds = b.freeze()?;
```

## Maximum throughput

- Intern each term once and reuse the returned `TermId` across rows; do not
  re-intern per row.
- Use `replay_quads` when the source has a known row count.
- Keep one `RdfDataset` (via `freeze`) for read-heavy work; `freeze` is the
  explicit compaction boundary, so avoid calling it per small change. For repeated
  queries after small mutations, use `snapshot_view`.
- Compose independently parsed documents with `CompositeDatasetView::from_sources`
  instead of materializing a union; call `materialize()` only at an output
  boundary.
- Canonicalize once and reuse a `PreparedCanon` when you need several outputs
  (document and digests) of the same snapshot.
- Use `FastMap`/`FastSet` keyed by `TermId` for lookups; use `IdSet` for id
  membership.

## Minimum memory

- Ask for the digest, not the document: `try_canonical_digest_view` and the
  `*_digest_prepared_view` entries build no document. A provider limit chosen
  from a document run is an upper bound for the digest run over the same input
  (the canonical profile, section 6).
- Operate on views (`DeltaDatasetView`, `CompositeDatasetView`) and avoid
  `materialize()`: canonical identity, `canonical_relabel_view`,
  `flat_default_graph_quads_view` and `UnionDatasetView` all read a view directly.
- Set finite `ViewLimits` and a finite `SearchPolicy`; admit through the
  `*_with_memory` APIs where you must stay under a ceiling. Unlimited search
  makes no physical-memory containment claim.
- Use segmented snapshots for datasets that should not be resident; the reader
  admits live storage under explicit budgets.
- A `CanonicalizationControl` keeps one receipt per engine run (a composite
  operation keeps each constituent's), so a control reused across a long stream
  of operations grows; give each operation its own control or discard it.
- Drop a `PreparedCanon` when done: for the RDFC-1.0 family it holds the labels
  and line order, and for the default family the whole canonical document.

## Trade-offs

- A `PreparedCanon` trades memory for repeated-output speed.
- A finite `SearchPolicy` bounds work and returns `CanonError::BudgetExceeded`
  on a pathologically symmetric graph; it does not mean the graph is
  uncanonicalizable. `Unlimited` gives no ceiling.
- Delta and composite views avoid copying but add an indirection per read and
  retain their sources until dropped; `freeze` or `materialize` pays once for
  faster reads afterwards.
- `canonical_relabel_view` carries no source locations, which a view does not
  expose, as `materialize` carries none; it builds under the content addressing
  the view reports through `DatasetView::rewrite_builder`. `canonical_relabel`
  over a frozen dataset keeps its locations. The shared rewrite resolves each
  term through the view's guard rather than the dataset's inherent accessor, and
  copies the label of each declaration-only blank graph once to order the
  continuation numbering; the concrete path's cost change against the previous
  direct accessors was not benchmarked.
- Hash-table order is unspecified: determinism costs an explicit sort at egress.
