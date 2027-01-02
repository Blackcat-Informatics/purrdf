<!-- SPDX-License-Identifier: CC-BY-4.0 -->
# Optimizing with `purrdf-core`

The RDF 1.2 kernel: the interned dataset IR, `DatasetView`, canonicalization,
segmented snapshots and the shared fixed-key tables. Overview in the
[crate README](README.md); the snapshot format is in
[STORAGE.md](STORAGE.md); the canonical profile is in
[the canonical profile](../../docs/RDF12-CANON-PROFILE.md).

## Automatic

- **Ledger comparison.** `LossLedger::first_difference` compares
  entries directly. When insertion order or values differ it sorts two
  arrays of references by canonical key and insertion position. Only
  the first differing entries need owned copies.

- **Graph names.** `distinct_graph_names` keeps one term and one
  N-Triples spelling per distinct graph identifier while it sorts the
  names. The term preserves the original blank scope during inspection.
  Use `has_named_graphs` on a frozen result to stop at the first name
  without copying terms or rendering them.

- **Certified probes.** A dataset view can prove a bound positive path
  absent or narrow a planned quad scan with an object value range.
  Views without that evidence keep the original traversal and scan order.
  A separate `star_estimate` can rank joins on a shared subject. It
  supplies no bound for admission or exclusion. A view can also report
  `subject_join_headroom` so the evaluator can decline an ordered join
  before opening cursors. This estimate reserves no storage.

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
  are frozen. Snapshot publication translates referenced ids once and
  borrows delta terms. Source ids use a sparse map. Delta ids use an array
  when the slot count fits within four times the live row count and a sparse
  map otherwise, so deletions cannot force a large translation table.
  The array uses four temporary bytes per delta slot during replay. It can
  increase peak memory even when it reduces total bytes requested.
- **Mutable inserts.** The delta takes ownership of new values on the owned
  insert path, including spare string capacity. Each delta term carries an
  eight-byte hash so rollback can remove ids without walking nested terms
  again. A single automatically classified record for a subject and graph
  stays inline. A second distinct record promotes the group to a set.
- **Canonical labelling.** Both directions of the incidence graph use
  contiguous rows shared across initial searches. Splitting a cell moves only
  touched vertices. Untouched vertices keep their colour. The branch visit
  order still comes from source identifiers. Lowering reuses one token
  buffer for the rows and empty graphs of a view or a fold and for the
  caller's records of a view. The record lines of a fold and of a composite
  literal build their own vectors, and the records of nested terms share a
  second buffer. A dataset view also reuses one byte buffer for every leaf.
  The line set copies out each line at its own length and each new constant
  or node once. The check of empty graphs keeps one copy of each graph term
  that rows carry. The optimised engine orders the lines of a fresh start by
  comparing their tokens, so it builds no encoding for them. The reference
  engine builds one for each line. The twin test borrows each line as its
  key. Each labelled line and each list of certificate entries is reserved
  at its exact size, and the certificate of a component moves into the
  result. Labelling a view of 51,153 quads takes 325,419 allocations and
  requests 52,541,898 bytes when a few components hold most lines. It takes
  1,569,423 allocations and requests 157,176,578 bytes when 17,051 small
  components hold them.
- **Pack dictionaries.** The encoder stores scalar text in one arena and
  represents nested terms by child ids. Equal child tuples share an identity.
  A sorted sequence of tuples already gives canonical order. For unordered
  object chains, prefix doubling ranks twice as many levels per pass and
  stops when the ranks are distinct. If a view also nests a triple in the
  subject or predicate, comparison follows the first unequal child.
  The pack writer reuses the id translation across sections and builds
  contiguous predicate and object postings. Dictionary lookup borrows text
  and uses a work list for nested values. Bounded opening charges decoded
  front-coded text, memoizes triple depth and expanded size, and charges
  every use of a term in a row. The partition vector doubles as the
  named-graph index. Binary search selects a borrowed slice. Full scans
  use the boundary ranks to recover the pair and subject for each object,
  without cloning the partitions or boxing a cursor for each graph.
  Predicate and object probes decode postings as needed. Opening checks
  RDF positions on dictionary entries, partition maps and side columns
  without reconstructing the dataset. Both paths count distinct graph
  names that occur only in the statement layers. Only the reader sorts
  and retains this index. Membership checks search that index after a
  partition miss. Enumeration merges the two ordered streams without
  allocating a fresh set. Explicit verification reconstructs the RDF and
  runs canonicalization under its own control.
- **Term walks.** A resident fold or clone of a triple with three leaf
  components uses no traversal buffer. A consuming fold defers unboxing each
  child until the visit. Without progress controls it keeps up to sixteen
  pending steps inline. For one triple with leaf components it also keeps
  three answers inline when each fits in the size of a `TermValue`.
  Nested folds and larger answers start with three heap slots. Progress
  controls use heap buffers throughout to preserve checkpoints on pushes
  and relocations. The fold releases both scratch buffers on visitor failure.
- **Graph sizes.** Freezing an `RdfDataset` counts the quads of each graph, at four bytes
  for each named graph. `DatasetView::indexed_quad_count`, the row statistics and the choice
  between an index and a scan read these counts, so none of them builds an index or scans.
  A graph with more than a quarter of the quads is scanned when only the graph is bound. A
  view without indexed counts returns `None`, so consumers can avoid an extra scan.
- **One graph.** Where every quad is in one graph, an order that leads with the graph sorts
  the rows as the order without it does. The dataset reads the second and never builds the
  first, which keeps three of the five lazy orders, at four bytes per quad each, out of
  memory.
- **Lookup cost.** `DatasetView::lookup_reads_every_quad` says whether a lookup by subject
  or by object reads the whole view. The default is `true`, as the default
  `quads_for_pattern` filters every quad. A view with an index, or one that skips pages or
  blocks, answers `false`. `UnionDatasetView` and the ledger view keep the default.
- **Segmented term lookup.** A segmented image of format version 10 holds a hash index
  from terms to identifiers and one fence for each page of that index and of the
  dictionary. `SegmentedSession::open` reads the fences, not the index. A lookup of an IRI
  by value in a new session then reads one index page and one dictionary page, at 2,001
  terms and at 2,000,001, whatever the terms have in common. An absent IRI reads one page,
  and so does `resolve` of an identifier. A blank node costs the same as an IRI. A literal
  reads up to four pages, because its datatype is looked up first. A triple term reads up
  to two pages plus the cost of its components: eight for three IRIs, ten where the object
  is a literal.
  Intern the components of a triple term together, and they share dictionary pages.
  These counts assume that each encoded key fits one dictionary page. A wider key lies on
  overflow pages, and confirming it or resolving its identifier reads all of them besides:
  `ceil(key bytes / (block bytes - 5))` pages.
  The trade-off is the cost of opening, which follows the page count. Opening 2,000,001
  terms on 4096-byte pages of 32 terms reads 582,688 bytes, because every fence is loaded
  then, where version 9 reads 4,640. The session holds 604,148 live bytes at that size and
  33,652 at 2,001 terms, where version 9 takes about 25,000 at each size. More terms on a
  dictionary page mean fewer fences.
  A session that serves one lookup in a large image pays for all of its fences, so keep a
  session open across lookups.
  Versions 7 to 9 have no hash index and no fences. Their lookup by value binary-searches a
  sorted reverse index, so its page count grows with the dictionary. At 2,000,001 terms on
  4096-byte pages of 32 terms, version 9 reads up to 28 pages by value and 1 by identifier
  for short IRIs, and up to 340 and 17 for long ones.
- **Segmented visibility.** A physical row cannot match a removal if one of
  its terms is missing from the removal dictionary. The lookup skips the
  remaining columns on that carrier, and the same holds for every other source
  of a stack.
- **Segmented stack memo.** Within one query, `SegmentedStackQuery` remembers the
  address of a term in each source it searched, or its proven absence there. It
  also remembers whether a reifier is declared in a graph, and as of which
  sources it was. The first annotation of a reifier probes the reifier streams
  from the oldest source; further annotations of it probe none. A term not seen
  before is still looked up by value once in each source searched. A declaration
  is remembered whatever the number of separate spans of sources in which it
  lapsed, while the memo has room. The check itself holds eight spans without a
  reservation, which is enough for 16 images and a head. Further spans go to a
  list on the live-byte account that can evict a block. If the list has no room,
  the check gives the same answer and is not remembered. The same entries serve
  repeated reads, such as the inner pattern of a `FILTER NOT EXISTS`. The memo is
  charged to the query's live-byte ceiling and holds at most half of it, the least
  share that loses no answer in the
  [measured reads](../../docs/benchmarks/segmented-removal-translation.md) of
  stacks with removals. When it cannot grow, it starts over empty. A read or reservation that needs bytes
  takes the memo's before it evicts a block, so the memo's own bytes displace no
  block and refuse nothing. Fewer lookups do change which blocks were used last.
  A read can therefore fetch some blocks again. Those requests count against its
  request and I/O byte limits, and their records against its live-byte ceiling.
  A read that completes without the memo can therefore be refused at the same
  limits. The largest measured case is the ordinary pattern over 16 images and a
  head without removals, with 64 cache blocks. It takes 4,354 requests in place of
  3,568, the request ledger doubles its buffer at 4,096, and the least live-byte
  ceiling that completes rises from 292,872 to 393,584 bytes. Over 73,632 runs of
  52 reads on 16 stacks, 37,710 complete with the memo and 31,062 before it, and 83
  that completed before are refused. Give a query that runs close to its live-byte
  ceiling more room. Under a tight ceiling the memo is given up again and again,
  and removal checks then repeat lookups by value. The fixed charge of each
  operation is 184 bytes higher.
  Peak memory is higher where the memo saves few requests: by 1.3% to 15.1% in
  the measured reads of a single source, by 6.7% in one layered read, and by
  20.9% in a scan whose terms do not repeat, which pays for entries it uses once.
  It is lower in the other layered reads.
- **Segmented stack estimates.** `SegmentedStackQuery` answers two estimates.
  `cardinality_estimate` is what an admission decision compares with a ceiling:
  a layered stack counts its rows, and a single source takes an `Exact`
  statistic for an unbound subject, which reads no row block and includes the
  reifier and annotation rows of the pattern. `ranking_estimate` is what a
  planner with no ceiling uses. For an unbound subject it is the sum of the
  header statistics less the matching removal rows held in memory, floored at
  zero, and reads no row block. It counts shadowed, reifier and annotation rows,
  and counts a row that several layers repeat once for each, so it can choose
  another join order and spend more read requests. It is a bound in neither
  direction. Both estimates count a bound subject and a predicate and object
  pair without a tracked frequency. They also count an object under an unbound
  predicate, which the statistics do not narrow by. The two orders give equal
  solutions as a multiset; the sequence of rows, `LIMIT` and `OFFSET` without
  `ORDER BY`, `SAMPLE`, `GROUP_CONCAT` and the last digits of a `SUM` or `AVG`
  over floating-point values may differ. `join_domain_size` is the
  dictionary size of a single source. A `TripleRead` estimate is the length of
  its index range.
- **Exact dot products.** Updating sixteen lanes in place lets the compiler
  vectorize the widening products of two `f32` inputs. Each product and sum
  still rounds separately, with the same reduction tree and sequential tail.
- **Ordered XPath search.** When looking for a candidate start for captures,
  replacement or a Boolean choice, the matcher can scan bytes for one or two
  isolated ASCII characters. It does so on a long suffix only if the budget
  covers every byte. It charges one step per Unicode scalar examined. Close
  to the limit it checks one scalar at a time to preserve the first refusal.
  Direct Boolean literal searches charge for a cursor and bytes instead.
- **Composite views.** When matching a source term against an earlier
  dictionary, the view memoizes both matches and misses. An IRI, blank or
  literal needs no traversal stack. Triple terms use an iterative walk with
  pending children and partial answers, so nesting does not grow the call stack.
- **Provenance.** Each name, artifact path or sorted set of origin pairs
  lives in one dense column. The hash table stores typed ids. A hit compares
  the original value. Resizing rehashes the stored values. Moving a string
  or vector into the column also retains its spare capacity.
- **Import closure.** Linked roots stay borrowed until their first visit.
  A fixed-key set identifies repeats. The breadth-first queue determines
  document order and the ordered map supplies the unreached names.
- **View replay.** `DatasetImporter` reads each distinct source term from the
  view once and answers every repeat from its memo. A literal's datatype is
  read once per distinct datatype id and kept as an owned IRI, so a source
  whose reads are expensive pays one read per datatype and not one per
  distinct literal. The cache holds one map entry and one complete IRI per
  distinct datatype id, so its storage grows with the number of datatypes and
  the total bytes of their IRIs. It is released with the importer.
- **FnO output.** The N-Triples writer consumes quads in catalog order and
  appends to one string. The list link precedes the first cell. An empty
  list links directly to `rdf:nil`. The quad API collects the same sequence.
- **SSSOM TSV.** The writer borrows cells and writes each record into the
  output string. It retains the stable sort of row references and reuses a
  buffer for numeric confidence values.
- **Dataset isomorphism.** Compare complete canonical lines under one global
  blank-node assignment, including empty graph names. This retains the
  admitted lines of the first dataset while labelling the second. The strict
  RDFC-1.0 path screens the domain before labelling and streams digest output
  without interpreting blank labels inside typed literals.

- **Inspect a bounded fold.** `reference::inspect_fold` keeps the lowered
  lines, initial cells and labelled result together for small diagnostic
  inputs. Source entries borrow their constant bytes. Regular reads retain
  no copy of these partitions.
- **Digest without a document.** `try_canonical_digest_view` hashes the canonical
  line sequence with the document never built. For an already folded input,
  `canonical_labelling::digest_fold` returns placements and a canonical digest.
  It sorts line ordinals and reuses one encoding buffer instead of keeping
  every expanded canonical line.
- **Relabel and flatten a view in place.** `canonical_relabel_view` labels and
  rewrites any `DatasetView`, and `flat_default_graph_quads_view` streams its flat
  value quads, with no frozen copy of the view first. `canonical_relabel` and
  `RdfDataset::flat_default_graph_quads` delegate to them. With one removal and
  32 additions to a 4,608-row base, relabelling the view directly requests
  5,134,147 bytes in 20,705 allocations. Freezing first and relabelling the
  copy requests 6,181,749 bytes in 20,941 allocations. Both paths retain
  351,694 bytes. Labelling alone takes 20,031 allocations on either input.
- **Consume the input of a canonical relabel.**
  `ir::canon::canonical_relabel_consuming` takes the dataset by value and
  returns what `ir::canon::canonical_relabel` returns, byte for byte. It copies
  the issued labels out of the search state and drops that state, then moves
  the statement rows out of the input in segments of 65,536 rows and frees each
  segment as soon as its last row is replayed into the output. The term
  dictionary stays until the rewrite ends. Over 2,000,512 quads on a small term
  pool, with a 512-blank chain, the peak of live bytes falls from 97,307,120 to
  68,440,352 (29.7 percent), against an input of 32,151,102 bytes. Shrinking the input table at each cut
  makes the allocator see 1,723,077,857 requested bytes against 1,218,944,015
  for the borrowing run; allocation counts are
  4,746,333 against 4,746,266. Measured with `--bench consuming_relabel_alloc`
  on an AMD Ryzen AI Max+ 395, Linux 7.3.8, `bench` profile, one thread, the
  counting allocator of `thin-rust-alloc-probe` over the whole process. Use it when
  the caller owns the input and no longer needs it; a borrowing caller keeps
  `canonical_relabel`.

## Measurement

Run `cargo bench -p purrdf-core --bench view_relabel_alloc` for the comparison
above, and `cargo bench -p purrdf-core --bench consuming_relabel_alloc` for the
peak of a borrowing relabel against a consuming one. For the table, run `cargo bench -p purrdf-core --bench core_counts -- --counts`
at its default size of 256. The chain row uses
`PURRDF_LABELLING_COUNT_NODES=10000 cargo bench -p purrdf-core --bench canonical_labelling -- --counts chain`.
The dataset-view figures of the canonical labelling are the rows
`view_repeated_terms` and `view_small_components` of
`cargo bench -p purrdf-core --bench canonical_labelling`.
For the consuming fold and composite view use `PURRDF_CORE_ROWS=4096`
with `core_counts -- --counts consume compose`.
For visibility use `cargo bench -p purrdf-core --bench source_change_counts -- --counts removal_visibility`.
Inputs are ready before measurement. Instruction counts are medians of three runs.

| Workload | Allocations | Requested bytes | Peak working bytes | Retired instructions |
| --- | ---: | ---: | ---: | ---: |
| Insert 256 rows | 70 | 428,964 | 202,606 | 2,306,667 |
| Add 256 records in a patch | 1,058 | 371,369 | 276,381 | 3,900,382 |
| Publish a snapshot of 256 rows | 1,112 | 216,861 | 71,704 | 2,590,781 |
| Pack 256 rows | 4,865 | 842,517 | 176,416 | 6,315,498 |
| Look up 256 language literals | 0 | 0 | 16 | 452,534 |
| Encode a dictionary 256 levels deep | 317 | 141,366 | 73,048 | 493,588 |
| Write 256 SSSOM mappings | 16 | 43,198 | 22,664 | 380,530 |
| Consume a term 4,096 levels deep | 24 | 393,096 | 1,147,012 | 5,138,557 |
| Compose two copies of 4,096 rows | 42 | 1,247,452 | 763,024 | 11,077,192 |
| Check removal visibility for 2,048 rows | 50,866 | 10,531,304 | 4,325,059 | 259,642,081 |
| Label 10,000 nested triple terms | 220,319 | 43,268,487 | 23,624,005 | 295,842,993 |
| Register 256 distinct origins | 307 | 54,812 | 29,512 | 289,823 |
| Register 256 origins across four identities | 266 | 2,620 | 29,004 | 196,257 |
| Resolve 256 linked imports listed twice | 2,588 | 288,879 | 162,246 | 2,999,227 |
| Write 256 FnO functions as N-Triples | 11,295 | 1,200,007 | 393,646 | 5,475,016 |

The `core_counts` rows `freeze`, `compose`, `index_cold`, `index_warm`,
`stats_cold` and `stats_warm` isolate publication, shared composition, query
index construction and predicate statistics. Warm rows have the query
indexes available before measurement. The provenance fixtures supply owned
inputs before the window, so their release affects net live bytes.

Peak working bytes measure the span between the highest and lowest live
byte counts during the window. The lookup window frees the 16-byte benchmark
closure and makes no allocations.

For exact pair counts run `cargo bench -p purrdf-core --bench distance -- --counts`.
Each sample calls the resolved kernel 4,096 times on the timing fixture at width
384. Set `PURRDF_DOT_DIMS` to 768 or 1536 for the other widths. For XPath run
`cargo bench -p purrdf-core --bench xsd_regex -- --counts`. Each row measures
one warm search on the timing fixture of 1 MiB. The capture row uses ordered
search, the choice row tests two lead bytes and the literal row takes the direct
Boolean path. Set `PURRDF_DOT_SAMPLES` and `PURRDF_XPATH_SAMPLES` to 5 for
the following medians. The resolved dot path on this host uses AVX-512.

| Operation | Retired instructions |
| --- | ---: |
| Exact dot, two `f32` vectors | 1,216,981 |
| Exact dot, `f64` query and `f32` row | 1,020,378 |
| Exact dot, two `f64` vectors | 1,020,384 |
| Ordered capture search | 91,662,885 |
| Boolean choice search | 320,374,834 |
| Direct Boolean literal | 487,519 |
| Search without a lead | 2,141,430,510 |

The host uses an AMD Ryzen AI Max+ 395 running Linux `7.3.8-1-cachyos`.
The Cargo bench profile uses optimization level 3 and fat LTO with
`rustc 1.102.0-nightly (5df8c02af)` and LLVM 23.1.5. These measurements
describe the fixtures on this host. They impose no performance limits.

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
- **Summary refusals.** `PageSummaryError` keeps row positions, dictionary
  lengths and graph identifiers inline. Query and freeze failures can be
  inspected without constructing diagnostic text. A `PageFault` also keeps
  its provider-facing message.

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
- When you need a frozen subset of a union, use `RdfDataset::union_filtered`.
  Capture exclusions across sources in the predicate and inspect local term IDs
  with the source's `resolve`. Filtering precedes import, so the builder creates
  no unfiltered dataset. It keeps the ordinary per-source term remap. A source
  with reifiers and rejected assertions also needs one bit per quad and scratch
  for the bindings of one annotated resource. Binding checks search the sorted
  source quads by triple and graph.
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
  term through the view's guard and copies each declaration-only blank graph
  label once to order the continuation numbering.
- `LabellingCapacity::with_input_limits` bounds individual inputs by size
  and weight while retaining the cumulative byte count and work credit.
  A local weight refusal leaves later inputs eligible. The additional
  weight bound occupies one word and requires no allocation.
- A `LabellingCapacity` that carries a labelling credit (`with_credit`) meters
  the canonical labelling walk. Each event of the labelling debit schedule makes
  one observation of the caller's signal and one checked debit before the
  operation it measures, and a split or a sort debits its charge once for the
  whole operation, not once per element. The sizes a debit needs are computed
  only when the run is metered. The search-free pass counts consecutive
  equal certificates to debit exchange checks without materializing maps.
  Replaying that pass includes the same charge for the walk. A short
  credit or a caller signal requires individual checks during the walk.
  A run with no credit tests one `Option` per
  event and computes no size and observes no signal; the cost of that test is not
  measured. `charge_repeat` debits a run that is a function of an input already
  labelled, as the canonical check of a claiming segment is, without running the
  labelling again, so it costs one debit and observes the signal once, not at each
  event inside a second run. The metered cost of a run is not measured.
- Hash-table order is unspecified: determinism costs an explicit sort at egress.

## Borrowed vocabulary and graph placement

Use `DatasetView::find_iri` for repeated vocabulary probes. Native,
composite and delta views use the retained dictionaries. A custom backend
can use the default fallible owned lookup. `GraphPlacement::Selected`
restricts a source to one physical graph and exposes it as the default graph
without constructing a second dataset. When a composite cannot retain a
whole source, `CompositeSource::from_compact_graph` scans the three physical
tables and copies only the selected records and their reachable terms. Its
import memo grows with the selection. The projected source must fit the
retention limits before freezing and counts toward the composite totals.
