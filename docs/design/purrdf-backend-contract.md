<!-- SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca> -->
<!-- SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0 -->

# PurRDF Backend Contract

This document is the authoritative statement of the invariants that any PurRDF
dataset backend — and the pluggable read seam layered over it — must honor. It
consolidates the normative contract that previously lived only as scattered
doc-comments in `purrdf-core`, and it adds the **G-clauses** governing the paged
storage layer.

The contract has two families of clauses:

- **C-clauses** describe the term-identity model and the read/write traits over a
  single dataset (`DatasetView`, `DatasetMut`, `RdfStoreCapabilities`).
- **G-clauses** describe the paged storage layer: a global, durable dictionary
  generation, the deterministic value-boundary rules by which quad-disjoint pages
  compose into one logical dataset, and the completeness boundary for providers
  that can fail after sealing.

All example IRIs use `example.org`. PurRDF mints no vocabulary IRIs; every
vocabulary term is caller-supplied configuration.

---

## C-clauses — term identity and the single-dataset seam

### C0 — Term identity is defined by the IR

Literal identity is defined by the IR, not by any backend (C0.1): the datatype is
always expanded (`xsd:string` for a plain literal, `rdf:langString` for a
language-tagged literal), the language tag is lowercased for the interning key,
base direction participates in identity, and the lexical spelling is preserved
verbatim. Blank-node scope participates in the interning key (C0.2): two blank
nodes from different scopes are distinct even with the same label, and two blank
nodes in the same scope with the same label are the same node. Triple terms are
identified structurally by their resolved `(s, p, o)` (C0.3).

#### C0.8 — `TermId` is dataset-local (the ring-fence the whole design honors)

`TermId` is an opaque term identity that is **local to exactly one frozen term
owner**, held by an `RdfDataset` or `TripleDataset`. It is deliberately:

- **not** `Serialize` / `Deserialize`,
- **not** merge-stable,
- **not** meaningful across independent term owners.

Any consumer that needs a durable identifier MUST resolve the `TermId` to its RDF
term value and retain the value — never the id. This is the ring-fence that the
entire backend design is built to honor: an id names a position in one frozen owner's
term table and nothing more. Even the low-level `TermId::index` /
`TermId::from_index` kernel API, which exposes the dense table index so the
sibling `purrdf` adapters (the canonical Turtle serializer in particular) can
address terms by position, is only meaningful against the single dataset whose
table holds that index.

Logical exhaustion returns `StorageError::Capacity(CapacityError)` before the
producer publishes a new identity. `CapacityError::new(space, attempted, limit)`
retains the named `space` and full `u128` counts; `attempted()` and `limit()`
return those counts, including requests beyond `u64::MAX`. The counts are stored
inline without heap allocation or a wide-alignment requirement on enclosing
operational errors. Numeric Debug, Display and Hash semantics are preserved.
Physical admission and allocation refusals remain separate storage errors.

At diagnostic host boundaries, the original storage cause is retained in the
`purrdf-diagnostic-v1` record. A capacity record names its `space` and carries
`attempted` and `limit` as decimal strings, preserving counts wider than a
JavaScript number. Python exposes the native record as `ValueError.diagnostic_json`
alongside `code`; the WASM package exposes its parsed form as `Error.diagnostic`
on both synchronous and asynchronous failures. Existing diagnostic presentation
fields retain their separate message-identity meaning. C Shapes entry points
return the additive `StorageError` status and preserve the native diagnostic
record through the existing error-JSON accessor.

#### The `Option<TermId>` niche (load-bearing P3a invariant)

`TermId` wraps a `NonZeroU32` holding `dense_index + 1`, so the all-zero bit
pattern is free for the `Option` niche. This makes `Option<TermId>` **4 bytes**,
not 8, which shrinks the quad row from 20 to 16 bytes — roughly 20% off the quad
table — because the absent-graph slot (`g: Option<TermId>`) needs no extra
discriminant word. Two compile-time assertions enforce it and fail the build if
the niche ever regresses:

```text
size_of::<TermId>()         == 4
size_of::<Option<TermId>>() == 4
```

The `+1` storage offset is confined to `index` / `from_index`; it never leaks
into `Hash` (which hashes the 0-based dense index, byte-identical to a plain
`TermId(u32)` derive) and never into `Ord`. The niche is therefore a pure memory
optimization with no observable effect on iteration order or sort order — a perf
change must not silently reorder any hash-iteration-dependent output.

### C1 — Frozen, validated dataset; single compile-time backend via static generics

The resident quad read view is the immutable, value-interned `RdfDataset`: a frozen,
validated dataset over which every read method is infallible. Backend selection is
**compile-time and static**. This is realized as **static generics**
(`impl DatasetView`, monomorphized), NOT dynamic dispatch: the `DatasetView`
methods return position-independent RPITIT iterators and are therefore
non-object-safe **by design**. Because a backend is resolved at compile time at
each query site, the trait carries no object-safety obligation and there is no
erased `&mut dyn` layer.

`DatasetView` is **open**: any crate may implement it, so an external
demand-paged or store-backed dataset can serve the query evaluator directly rather
than being materialized into a scratch `RdfDataset` first. Openness does not weaken
C0.8 — each implementer carries its **own** associated id type, and an id is only
ever meaningful within the view that minted it. `RdfDataset`'s id type is the
dataset-local `TermId`; the paged layer's is `GlobalTermId` (G0). The evaluator is
generic over the view's associated id, so the `RdfDataset` case monomorphizes to
exactly the concrete `TermId` code path.

### C2 / C3 / C6 — the `DatasetView` read contract

`DatasetView` is the static, allocation-free, id-based read view over an RDF
dataset. It yields `Copy` quad-id rows and borrowed, resolved quad references with
no per-quad allocation and no term-string clones. Its surface:

- `quads` — iterate every quad as `Copy` quad-id rows in dataset-local `TermId`s.
- `quad_refs` — iterate every quad as a borrowed, resolved quad reference (no
  allocation).
- `resolve(id)` — resolve a dataset-local `TermId` to its borrowed term reference.
- `quads_for_pattern(s, p, o, g)` — quads matching an optional `(s, p, o)` id
  pattern plus a three-way `GraphMatch` (any graph / the default graph / one named
  graph). The default implementation is an id-equality **linear scan** with no
  string resolution; a backend carrying access-pattern indexes overrides it with
  an indexed lookup that is byte-identical to the scan. Callers resolve term
  *values* to ids first via `term_id_by_value`.
- `term_id_by_value(value)` — resolve a term **value** to its dataset-local
  `TermId` **without minting**. A value interned nowhere in the view yields `None`:
  it names no term, so a structural walk keyed on a not-present IRI simply finds
  nothing. Absence is an empty match, never an error.
- `capabilities()` — the capability probe for this view's backing data (see C7).
- `len_hint()` — an optional quad-count hint.
- `indexed_quad_count(graph)` — the exact number of ordinary quads matching the
  graph selector, from metadata or index bounds. Return `None` if counting
  would require draining a stream. A first lookup may build a reusable index.
- `lookup_reads_every_quad()` — whether `quads_for_pattern` with only a subject or only
  an object reads every quad of the view. The default is `true`. A backend that overrides
  `quads_for_pattern` with an index overrides this with `false`; otherwise a property path
  with several bound starts can read the active graph where a few lookups suffice.
  To find its start nodes in a merged default graph, a path makes one lookup in each of its
  graphs, so a view without an index reads all its quads once for each graph. The
  evaluator checks for cancellation at the quads a lookup yields, and not at those the
  view filters out.

Statement-layer reads retain the same local identity and graph scope.
`reifier_quads_for_target` selects an exact triple term;
`reifier_quads_for_components` selects candidates for bound components of a
structural triple pattern; `annotation_quads_for_pattern` selects annotation
predicate/object bounds. The component default is a conservative graph-pruned
stream: the caller still performs structural unification. Native resident
carriers implement component ranges, and annotation ranges use their existing
row identities. A backend certifying statement order preserves that order
within a narrowed stream. `statement_indexes()` reports the access families a
view actually implements, separately from RDF capabilities; a wrapper forwards
both probes and this descriptor to advertise an inner index. EXPLAIN renders
unimplemented families as `scan-default`. Optional cheap statement cardinalities
are planner estimates, not output bounds or memory certificates. Operational
failures still latch the original session cause before guarded completion.

`statistics()` exposes optional immutable `SnapshotStatistics` in the view's
own identity space. Counts distinguish `Exact` from `UpperBound`; absent counts
are unknown. Native and compact resident views seal predicate/class, selected
predicate/object, object-category, reifier-target-predicate and distinct-domain
metadata at freeze. A provider's source and revision participate in retained
order-cache identity. The planner uses available predicate-specific domains for
join selectivity and keeps the existing fallback where they are unknown.
Paged views seal the same metadata into page headers independently of page
materialization. They translate local identities into the common dictionary
before sorting and unioning distinct domains; distinct counts are not summed.
Selected frequencies retain the resident selection policy, including complete
class frequencies. Queries read the sealed metadata without materializing pages
or allocating domain unions. Reconstructing an unchanged page set from its parts
shares the merged metadata; subsets and compaction rebuild it for their actual
dictionary and page set. Metadata source and revision can therefore differ from
a resident dataset containing the same statements, while counts and accuracy
remain comparable.
EXPLAIN's `statistics` section and `QueryExplanation::statistics()` record the
provider, revision and statistical inputs for each BGP pattern and graph scope,
including retained positive plans. Exact input counts do not make the joined
output estimate exact or turn it into an allocation certificate. Domain sizes
from overlapping streams are upper bounds unless their identities are unioned.

Complete stream totals also cover an unbound predicate. Subject restrictions and
object restrictions without a joint count retain an explicitly upper-bound
marginal. Structural object patterns use triple-valued object counts and reifier
target-predicate counts, including ordinary and annotation rows; tighter native
component ranges can lower the estimate. An unavailable statistic stays unknown.
These estimates do not authorize output allocation or certify an output bound.

Chronological paged and segmented views expose their physical-source evidence
through one shared combiner. A single uncut source retains its exact rows and
positional domain sizes. Across sources or removals, the physical population
bounds the effective set; duplicate suppression and tombstones are not guessed
away by subtraction. Ordinary and annotation populations are combined before
bounding either stream, since reifier changes can reclassify rows. A removal-only
head still invalidates exactness even when it has no physical page. Complete
pattern counts combine each physical stream once. Distinct domains in unrelated
source dictionaries remain unknown until a common-identity union is available;
their sizes are never added or presented as exact.

Segmented planning translates only bound probe values through its existing lazy
identity owner. Unbound stream counts read headers without minting terms. Native
head/removal revisions are frozen at publication; query opening and historical
snapshot copies do not traverse their dictionaries. Revisions include the pinned
source order and immutable metadata and do not change as the read cache warms.
Metadata point reads retain the source's original descriptor and failure checks.

Native rule planning consumes the same provider through
`purrdf_datalog::plan::Stratified::plan_with_statistics`. Its caller resolves
authored atoms into probes in the provider's identity space. Statistical counts
break ties after connectivity and binding preferences; the resulting executable
retains native join identities and authored proof-source order. Programs without
a provider retain the ordinary planning path.

The graph slot is stored as `g: Option<TermId>` where `None` is the default
graph. Because `Option<TermId>` alone cannot distinguish *any graph* from *the
default graph*, the read view uses the dedicated three-way `GraphMatch` enum, which
is deliberately exhaustive (a quad's graph is either the default or exactly one
named graph). Ordinary pattern iterators retain their infallible shape.
`quads_for_subject_predicate` uses the resident dataset's frozen subject and
predicate prefix or an already initialized graph-leading prefix without
warming a lazy permutation. The
`try_reifier_quads_for_components` probe reports a local storage refusal if
opening the resident component range cannot allocate its index. A lazy backend
whose read can fail implements `FallibleDatasetView`. Its iterators stop at the
first fault and its operation status becomes failed. Such a view is complete
only through the guarded execution boundary described by G7, never from
iterator exhaustion alone.

`annotation_quads_for_range` accepts ordered XSD value bounds, independently
inclusive or exclusive. These are semantic values, never ordered term IDs.
Paged summaries and authenticated segmented block summaries reject disjoint
annotation ranges before payload admission. Unknown or incomparable values remain
candidates. The evaluator pushes conjunctive bounds from an immediate BGP FILTER,
including its context's fixed `NOW()` value, and retains the exact FILTER as the
final semantic decision. It lends the bounds only while the reifier is unbound.
A bound reifier is read through its own lookup, which admits its page whatever
the page's value interval. Graph selection, reifier ownership and ordinary asserted
triples keep their existing semantics.

`ContentIdentified::content_identity` names immutable carrier content and graph
declarations. It is a capability apart from reading: no query, freeze or view
construction computes it. A carrier computes it on the first request and may seal
it for later ones; paged and segmented compositions bind certified layers,
chronology, removals and the visible head, and reading their identity does not
enumerate payload pages. A custom carrier that cannot certify content does not
implement the trait; statistics and process-local IDs are never substituted for
a content identity.

### C4 — `DatasetMut` mutates by value, not by id

`DatasetMut` is the write companion to `DatasetView` — the mutation surface a
copy-on-write or store-backed dataset exposes. Where `DatasetView` reads in
dataset-local `TermId`s, `DatasetMut` mutates by **value**: its `Quad` associated
type is an owned, dataset-independent quad, each component a term value.

The reason is C0.8. A mutable dataset that straddles a frozen base and an
in-memory delta has **no single id space** in which a caller could name a
brand-new term, so a term value is the only well-defined mutation identity. The
implementer resolves each value to its internal handle — a base hit, or a freshly
minted delta id. This is the precedent the paged layer's G-clauses follow: the
mutable dataset never widens `TermId`; it works in an internal tagged `MutTermId`
enum of `Base(TermId)` (an id into the frozen base) and `Delta(...)` (an index
into the delta's own small interner). A quad's term is bound to `Base` when the
base's `term_id_by_value` hits and to `Delta` when it misses. These tagged handles
are strictly internal; the outside world only ever sees frozen base `TermId`s
(pre-mutation) or post-freeze dense `TermId`s. A plain two-tier **numeric**
`TermId` — a single integer whose high range meant "delta" — would violate C0.8 by
implying one id space spanning two datasets, which is exactly why the segregation
is a tagged enum and never a numeric threshold.

`DatasetMut` operates on the **effective** set:

- `insert(quad)` / `remove(&quad)` return whether the effective set actually
  changed (a no-op returns `false`).
- `contains(&quad)` reflects the effective set after any sequence of mutations.
- `quads_for_pattern(s, p, o, g)` returns owned value-quads (the mutable view has
  no stable id space to borrow into across the base/delta boundary). Its graph
  filter is **value-based** (`GraphMatchValue`, not the read side's `TermId`-based
  `GraphMatch`), so a delta-only named graph — one introduced after branching, with
  no base `TermId` — is still expressible, consistent with the value-based
  `s`/`p`/`o` slots. The implementer resolves a filter value to its internal handle
  without minting; a value interned in neither base nor delta matches nothing.

`MutableDataset::apply_record_patch` applies explicit physical record changes
by value in one existing graph. A named graph must contain a row before and
after the patch. The operation admits record terms and all table growth before
publishing membership. On refusal it discards the attempted delta term suffix
without changing any existing record or reclassifying its physical role.

### C7 — capabilities

`RdfStoreCapabilities` is the capability probe a view exposes for its backing
data. Each field is an independent yes/no feature probe, not an encoded state
machine:

- `named_graphs` — quads outside the default graph are representable.
- `quoted_triples` — RDF 1.2 triple terms (quoted triples) are representable.
- `reifiers` — RDF 1.2 reifier bindings are representable.
- `annotations` — RDF 1.2 statement annotations are representable.
- `source_locations` — source/location context is preserved.
- `loss_records` — conversion-loss records are preserved.
- `lookaside` — structured non-triple lookaside material is preserved.

The plain-RDF baseline has every flag off.

---

## G-clauses — the paged storage layer

The paged layer composes many independently frozen **pages** into one logical
dataset. Each page is itself a frozen dataset with its own dataset-local `TermId`
space (C0.8 still holds inside a page). The G-clauses define the global identity
generation and the deterministic value-boundary rules by which pages compose.

### G0 — `GlobalTermId` is global and durable within one dictionary generation

`GlobalTermId` is a **global, durable** term identity within one dictionary
generation. It is distinct from `TermId`: where a `TermId` names a position in one
frozen dataset's local term table (C0.8), a `GlobalTermId` names a term in the
paged layer's shared dictionary and is stable across every page that participates
in the same generation. A `GlobalTermId` is only meaningful within the generation
that minted it; a compaction (G2) begins a new generation.

### G1 — no numeric cross-space translation; the map is built by value

There is **no numeric translation** between a page's local `TermId` space and the
`GlobalTermId` space. A page's local `TermId` maps to a `GlobalTermId` only through
a `PageTranslation` built by re-interning each of the page's term **values** into
the shared dictionary — the same by-value boundary that union, `push_dataset`, and
ingest remaps already use when they re-intern a foreign dataset's terms into a
fresh interner. `GlobalTermId` **never widens `TermId`**: it is a separate space,
not a superset id, so nothing is ever reinterpreted by bit-pattern or by numeric
range across the two spaces. The value is the only bridge, exactly as in C4.

### G2 — compaction renumbers survivors deterministically in canonical value order

Compaction renumbers surviving terms **deterministically in canonical `TermValue`
sort order**. The new `GlobalTermId` assignment is a **pure function of the set of
live term values** — it depends only on which term values survive and their
canonical order, and is independent of ingest history, page arrival order, or the
prior generation's numbering. Two compactions of the same live term-value set
produce byte-identical renumberings.

### G3 — pages are quad-disjoint in `GlobalTermId` space; freeze refuses overlap

Pages must be **quad-disjoint** in `GlobalTermId` space: no quad may appear in more
than one page once terms are mapped to their global ids. Freeze **refuses** with a
hard error if the pages are not disjoint. It **never silently dedups** an
overlapping quad — silent dedup would hide a construction error and make the
composed dataset depend on page ordering, so overlap is a rejected input, not a
condition the layer papers over.

Disjointness is enforced on **all three composed streams**, not only the base quads:
the primary quads and both RDF 1.2 side tables — the reifier bindings and the
annotation triples — are each concatenated across pages with no cross-page dedup, so
two pages that share a reifier binding or an annotation triple are refused exactly as
two that share a base quad. The refusal names which stream the duplicate is in.

### G4 — a `PageProvider` is deterministic and thread-safe

A `PageProvider` supplies page contents to the paged layer on demand. It must be
**deterministic within one `PageGeneration`**: repeated successful materializations
of the same `PageId` return an RDF-value-identical frozen dataset with the same
local term layout and byte charge. Dataset, generation, and charge are returned
atomically as one `PageMaterialization`; failure is a typed `PageFault`, not an
empty page. A provider changes its generation whenever page values, local term ids,
or byte charges change. It must also be `Send + Sync`, so the paged layer can be
shared across operations. Determinism at this seam is what makes query evidence,
egress order, and serialization reproducible.

Implement `PageProvider::materialize` for sealing, cold verification and queries.
Use `PageFault::provider_read` for a boxed read failure and
`PageFault::provider_native` for a cause that supports structured inspection.
Report a semantic mismatch with `PageFault::invalid_native`. Query admission
converts the same fault into `PagedQueryError`. A stacked read preserves the
stack page, source layer and original page alongside the source fault. A
checkpoint refusal identifies the source ordinal, including the prospective
ordinal when appending a layer.

### G5 — the shipped `PageProvider` is in-memory; durable tiers are external

The reference `PageProvider` shipped in `purrdf-core` is **in-memory**. A durable
disk-backed or memory-mapped tier belongs to the **external consumer**, not to any
published crate, because every published crate must stay
`wasm32-unknown-unknown`-clean: no filesystem, no threads, no wall-clock, no RNG.
The in-memory provider satisfies the G4 contract on every target, including
`wasm32`; a consumer that needs persistence implements the same deterministic,
`Send + Sync` `PageProvider` seam against its own storage tier. Cancellation
tokens, deadlines, filesystem I/O, key management, and clocks remain host-owned;
the provider only reports their typed outcomes to PurRDF.

### G6 — two construction paths: eager seal vs warm restart

`PagedDataset` offers two constructors with different cost and different guarantees:

- **`from_provider` (eager).** Materializes every page ONCE to fold its terms into the
  shared dictionary by value (G1) and to verify quad-disjointness (G3). This is the
  checked path and the reference way to build a paged dataset from raw pages — but its
  construction cost is `O(all pages)`, which for a very large store is exactly the scan
  the paged design exists to defer.
- **`from_parts` (warm restart).** Reconstitutes a dataset from a pre-built
  `GlobalDictionary` and per-page `PagePart`s (`to_parts` is the inverse) WITHOUT
  materializing any page — construction is `O(page count)`, not `O(all content)`. A
  store that has already sealed once and persisted its dictionary and translations
  reloads through this path. The persisted generation and page count must match the
  provider before construction succeeds. It does NOT re-verify G3 (it cannot without
  reading the pages); the caller warrants the parts came from a previously-disjoint
  seal.

The reference `PagedDataset` is a **demonstrator** backend: `from_provider`'s eager
seal means it does not itself build a dictionary incrementally at ingest. A consumer
whose working set exceeds what a single eager scan can afford builds its index
incrementally at ingest and reaches the evaluator either through `from_parts` (a warm
restart from that persisted index) or by implementing `DatasetView` directly (C1) —
the id-agnostic read seam serves the evaluator over any backend, not only this one.

A `PagePart` carries its page's `PageTranslation`, and the sealed page summary (G10)
is a private field of that translation. A warm restart therefore prunes identically to
an eager seal, reading no page, and `PagePart`'s own shape is unchanged.

### G7 — infallible and operationally fallible query surfaces are distinct

The ordinary `DatasetView` query entry points are for views whose reads cannot fail
after construction. This includes `RdfDataset`, an opened and validated `PackView`,
and a `PagedDataset` whose provider guarantees infallible re-materialization (the
shipped `InMemoryPageProvider`). They return the ordinary complete `SparqlResult`
or a query diagnostic and retain the evaluator's parallel fast path.

A `PagedDataset` backed by storage that can fail after sealing MUST instead create a
fresh operation-local `PagedQueryView` with `PagedDataset::query_view(limits)` and
pass it to `query_fallible_view` or `query_prepared_fallible_view`. These entry points
sample `FallibleDatasetView::operation_status` before evaluation and after result
materialization. Only a final ready checkpoint produces `CompleteSparqlResult`.
Provider failure, snapshot drift, budget exhaustion, cancellation, deadline, or
invalid data produces `FallibleSparqlError::Operational`; any internal partial rows
are discarded.

Use `try_value_of_typed`, `try_cell_typed` or `try_cell_owned_typed` to
materialize a result cell and retain its original lookup failure by value.
The diagnostic does not borrow the view or charge the workspace. A provider's
`DatasetView::visit_read_error` exposes its borrowed fields. A provider without
that visitor still retains its standard error source and reports it as opaque
to structured inspection. The owned cell keeps its ordinary payload admission
and returns a workspace error when that admission fails. The existing cell
accessors keep their diagnostics and admission behavior. An operation-aware
lookup records its provider fault in the operation, which preserves its first
recorded failure.

That discard is specific to **operational** failure, and it is not a blanket refusal
of partial results. A page that could not be read bounds nothing: what it held is
unknown, so the rows computed without it are neither a subset nor a superset of the
answer, and there is no statement that could honestly be attached to them. A
**governed** execution is the opposite case — every page it needed was read, and the
engine then declined work it was able to do — so what the rows in hand bound *is*
derivable, and the evaluation tier hands them back:
`NativeSparqlEngine::query_governed` returns `GovernedOutcome::BudgetExhausted`
carrying `PartialAnswers`, which is `Certain` (a certified lower bound), `AtMost` (a
certified upper bound), or `Unknown` — a named non-monotone barrier and, structurally,
no rows at all.

The invariant the old sentence was protecting survives in a stronger form: **a
truncated result is never returned in the shape of a complete one.** `SparqlResult`
and `CompleteSparqlResult` still mean "this is the answer"; a partial answer is
reachable only through a distinct outcome type and only while carrying the
certificate that says which of the two bounds it is. See
[`SPARQL-GOVERNOR-PROFILE.md`](../SPARQL-GOVERNOR-PROFILE.md).

Directly passing an operationally fallible provider-backed `PagedDataset` to an
ordinary query entry point violates this contract: iterator exhaustion is not proof
that unavailable pages contained no RDF facts.

### G8 — page and byte evidence is exact, operation-local, and deterministic

`PagedQueryLimits` applies inclusive ceilings to distinct pages admitted by one
operation. Equality with either ceiling succeeds; zero is a valid hard limit.
The view checks the page ceiling, then the byte ceiling, before asking the provider
to materialize a first-seen page. A cached re-read consumes no additional page or
bytes.

A page refused by the admission law (G10) is **not requested**, so it appears in no
evidence at all — that is what makes a graph-selective budget match the query's real
footprint rather than the dataset's size. The page set that law will admit is also
computable ahead of execution from sealed metadata, so a prediction can be asserted
against this receipt.

`PagedQueryEvidence` records the sealed generation, every first page request in
evaluation order (including a refused or failed request), the number of pages
successfully validated and admitted, and the sum of their sealed byte charges.
Failed or refused pages are requested but not consumed. The guarded evaluator runs
the operation sequentially, so the same snapshot, query, provider state, and limits
produce the same request order, totals, and terminal status. A genuinely empty
answer is therefore distinguishable from operational incompleteness: it is wrapped
in `CompleteSparqlResult` with final ready evidence.

Since the evaluation tier can now stop an execution that read every page it needed,
there is a **third** terminal state to keep distinguishable from those two, and it is
kept distinguishable by type: a governed truncation is
`GovernedOutcome::BudgetExhausted`, never `CompleteSparqlResult` and never
`FallibleSparqlError::Operational`. The two tiers share one vocabulary rather than
duplicating it — `PagedQueryLimits::to_resource_vector` projects this clause's page
and byte ceilings into the kernel `ResourceVector` whose remaining slots the
evaluation tier fills, and `TrippedGovernor` / `GovernorEvidence` are read by both —
so a consumer writes one budget renderer for the pair.

The exactness this clause claims for pages and bytes is claimed for the compute tier
**per dimension, not blanket**. Fuel, the answer cap and the intermediate-cell peak
are exact and reproducible in the same sense: parallel evaluation accumulates charges
chunk-locally and folds them in source-item order, so the trip point is a function of
`(snapshot, query, ceilings)` and not of the worker count. Scratch bytes and remote
requests are functions of the same fixed inputs. A **wall deadline is excluded from
that claim**: where elapsed time runs out is a property of the machine, so its smoke
case pins only that a trip happened and named the deadline. The separate injected
deadline matrix is driven by poll count and pins zero, boundary and over-bound receipts
in full. Page and byte evidence is untouched by this either way — it is exact because
the guarded evaluator runs the operation sequentially, which no governor changes.

### G9 — every operation is bound to its sealed snapshot

The provider generation, page count, per-page translation, capabilities, quad count,
and byte charge are certified at the eager seal or supplied by a checked warm
restart. On each first page admission, the guarded view verifies provider generation
before and after materialization and verifies the returned generation, byte charge,
term layout and values, quad count, and capabilities against the seal metadata.
Status checkpoints also verify generation even when a query reads no page.

Admission also re-derives the page's sealed summary digest and compares it, in every
build profile (G10); the explicitly paid certification pass that reads every page,
including those the admission law would skip, extends that same guarantee to the pages
no query touches and names the field that disagrees.

The first operational failure is sticky and no later read yields data. Provider,
stale-generation, cancellation, deadline, and invalid-data failures remain distinct;
page-budget and byte-budget exhaustion are separate query errors.

**The paging tier never reads a wall clock.** A host enforces cancellation or a
deadline and reports the corresponding typed `PageFault` from `materialize`. That is
what keeps this clause's admission path free of any time source: whether an operation
is still bound to its snapshot is decided by generation equality alone, so replaying
the same provider states in the same order reproduces the same verdicts on any
machine, at any speed. Nothing in the G-clauses is allowed to acquire a clock.

It is no longer true of PurRDF as a whole, and the sentence that said so has been
narrowed rather than deleted. The **evaluation** tier ships exactly one clock reader,
`purrdf_sparql_eval::governor::WallDeadline`, so that obtaining a deadline is not a
caller obligation — requiring every caller to hand-roll a `StopSignal` would leave two
callers with two different notions of "expired", which is the optionality this
document exists to refuse. It reads the installed host source's clock, and
`std::time::Instant` on a native build with none; on `wasm32-unknown-unknown` the
browser binding installs `Date.now()` and the evaluator itself imports nothing, so it
costs the wasm build nothing, and it latches: the first poll that observes expiry — or that observes the
clock stepping backwards behind the start snapshot, which on a steppable wall clock
would otherwise make a deadline un-trippable — sets a bit every later poll
short-circuits on. What that wall-clock reader deliberately does **not** carry is a
determinism claim: only its trip and named cause are pinned. A test-injected deadline
can report the same cause while remaining deterministic when its input is a poll count;
the profile keeps those two cases distinct.

### G10 — page admission is decided by an exact sealed summary, in local id space

A page is materialized only when it can **provably contribute a row**. The decision is
made from sealed metadata, before any provider call, on every read surface of the
paged layer.

#### What is sealed, and where it lives

Each page carries a `PageSummary`: the exact occurrence count of every local term id
in the base-quad subject, predicate and object positions and in each side table's
reifier column, the exact row count per named graph for all three composed streams,
and the same three counts for the default graph. Every count is a `u64`. A truncating
counter that wrapped to zero would authorize skipping a page that holds rows, which is
the failure this structure exists to prevent, so the width is part of the clause and
not an implementation detail.

The summary is a private field of `PageTranslation`, and `PageSummary::seal` is its
**sole producer**. That is deliberate: a summary authorizes skipping, so a hand-built
or mismatched one would be a silent-drop vector. Privacy plus a single producer makes
a wrong summary *unrepresentable* rather than merely validated after the fact. `seal`
additionally reconciles every accumulated count against the page's own independent
totals and fails hard on a mismatch. Because `PagePart` carries the translation, a
warm restart (G6) carries the summary with it and prunes identically to an eager seal,
with no page read and no change to `PagePart` itself.

#### Why local id space

Every count is keyed by the page's own **local** `TermId`, never by `GlobalTermId`.
Compaction (G2) renumbers only the global side of a translation; local id spaces and
quad tables are untouched. A locally-keyed summary is therefore invariant under
compaction, page subsetting and page eviction — it is carried verbatim, with no remap
pass and so no second numbering that can drift out of step with the first.

#### Why exact rather than probabilistic

The classical structure here is the zone map or the bloom filter, and every such
structure is approximate because a storage layer does not know the value dictionary
and must hash. This layer does: G1 already re-interns every page term by value at the
seal, so the exact positional occurrence set is known for free. The paged layer
therefore ships what a filter approximates — **zero false positives on any single
bound axis**, no hashing, no RNG, and no tuning parameter anywhere near a
byte-deterministic engine whose hashers are fixed-key by law.

#### The admission law

A page is skipped, and so never materialized and never charged, when any of:

- a bound subject is absent from the page **or** its exact subject-position count is zero;
- likewise for a bound predicate or object;
- `GraphMatch::Named(g)` and the page owns no base rows in `g`;
- `GraphMatch::Default` and the page owns no default-graph base rows.

`GraphMatch::Any` never skips on the graph axis, which is what leaves whole-dataset
scans byte-identical. Each clause is **exact**: it refuses only when no base quad on
that page can match that axis. Their conjunction is a **sound but not complete**
filter, as every zone map is — an admitted page may still yield nothing, which is
correct. The admission decision is reported as a named reason rather than a bare
absence, so a refusal can be asserted against the clause that produced it.

The predecessor predicate tested only whether a bound term appeared *anywhere* in a
page's term table. That is role-agnostic: a page mentioning a graph solely as a
subject, owning no row in it, was materialized for nothing.

#### Stream scoping is part of the law

Graph row counts are recorded **per stream**, and the base-quad count governs only
`quads_for_pattern`, which surfaces the base table exclusively. The reifier and
annotation streams carry their own graph slots and their own counts. A graph-scoped
read of either narrows on its own postings; sharing the base list would drop rows.
`reifier_quads` and `annotation_quads` are never graph-pruned, so a page whose only
content in `g` is a reifier row is correctly skipped for `quads_for_pattern` while
that row still reaches the evaluator through its own stream.

#### The dataset-level graph index

Alongside the per-page summaries, the layer derives an ascending graph-to-page index
in `GlobalTermId` space, with per-stream posting lists and default-graph lists. It is
**derived, never persisted**: every constructor rebuilds it as its last step from the
completed page slots, so page renumbering and global renumbering are both picked up
automatically and there is no second copy to fall out of step. Deriving it reads only
metadata the translations already carry, so a warm restart keeps its `O(page count)`
cost. A graph declared empty is a key with no postings rather than an absent key —
that distinction is what lets the composed `named_graphs` match a single dataset.

`named_graphs` is answered from this index, reading no page. On the operation-scoped
view it charges no page and no bytes, and it re-asserts the sticky-failure gate
explicitly: every other egress funnels through the page accessor, which refuses once a
terminal error has latched, so a metadata-only path must refuse too or it would leak
rows past exactly the barrier G9 establishes. Its order is ascending `GlobalTermId`,
which is intern order — page-arrival order, then within-page local order — and equals
canonical `TermValue` order only after a compaction. It is deterministic for a fixed
page presentation order and generation; it is not canonical, and this clause does not
claim it is.

#### Cost estimation is a function of the snapshot alone

Cardinality estimation reads the same sealed counts on both surfaces and materializes
nothing. It does **not** consult page residency. A residency-dependent estimate would
make plan choice depend on cache warmth, so the request sequence G8 treats as evidence
could differ between two runs of the same query against the same snapshot; the
estimate must be a function of `(snapshot, pattern)` and of nothing else. For a single
bound axis the result is exact rather than an upper bound.

The page set a pattern will admit is also available ahead of execution, computed from
sealed metadata with no materialization. That prediction pairs with the G8 receipt: a
consumer can size a budget before paying it, and a measurement can assert predicted
against actual rather than inferring narrowing from a low consumption count — which on
its own is indistinguishable from a query that simply found nothing.

#### Certification, and the asymmetry that places it

The summary authorizes skipping, so an under-reporting summary would skip a page
holding matching rows and return a short answer wrapped in a completeness certificate.
The asymmetry that shapes the guard: **a skipped page is never materialized**, so no
check can speak for a page nothing read. What a check at admission *can* speak for is
every page a read actually touches — and there it must be complete in both directions,
because the cheap sealed-metadata comparisons of G9 (term count, term values, quad
count, byte charge, capabilities) compare totals and leave the per-term and per-graph
row **split** unexamined, which is the very thing the pruning law reads.

A summary therefore seals, alongside its counts, a digest: one fixed-width value mixed
over every count the summary holds — the graph list, all five per-term columns, all
three per-graph columns, and the three default-graph scalars, each preceded by its
field tag and its length. The mixing function is written from fixed constants and
reads no address, clock, thread identity, or per-process hash seed, so the digest is
the same number on every run and every platform, `wasm32-unknown-unknown` included.
Every step of the mixer is a bijection, so a count that changes in one position always
changes the finished digest; a drift touching several positions collides only at the
rate the digest width allows.

Admission compares that digest **unconditionally, in every build profile**: it
re-derives the digest from the freshly materialized page and refuses when it differs
from the sealed one. Because the digest covers the row split, an under-reporting drift
— the page now holds more rows for a term or a graph than its summary claims — changes
it and is caught at admission, as a typed invalid-data fault on both surfaces (a page
fault on the direct dataset, the sticky terminal error on the operation-scoped view),
never an assertion: the content is provider-supplied, so it is refused, not aborted on.
Re-deriving a fresh page's counts costs one pass, which is irreducible — there is no
way to learn that a page holds more rows in a graph than it claims without counting
that graph's rows — but it costs only that pass: no summary is built and no
field-by-field comparison is made.

The explicitly paid counterpart materializes every page and certifies every summary in
full. It adds two things the admission check cannot: **reach**, because it reads pages
a pruning decision would have skipped, which is still the only way to certify a page no
query touches; and **detail**, because having re-derived the whole summary it names the
field that disagrees rather than only reporting that the digests do. A consumer
reloading a persisted warm restart calls it once, out of band, to prove the whole index
honest rather than paying a full scan on every restart — the same split the P-clauses
draw between opening a pack and verifying one. A consumer that warm-restarts from an
index it does not control and never certifies it no longer carries an under-reporting
risk on the pages it reads: those are certified as they are admitted, in release builds
as in debug ones. What it forgoes is advance notice about the pages it does not read.

---

### G11 — layered paged snapshots

`PagedStack` composes one or more independently sealed bases, chronological
sealed delta generations, and one mutable resident value head. G3 remains a
requirement within each sealed generation. Equal facts in different generations
are ordinary repeated ingestion and become one effective dataset fact. Each
generation's removal set suppresses every older occurrence; an addition in that
generation or a newer generation wins. In a mutable batch, insert/remove/insert
leaves the fact present. `insert`, `remove`, and `contains` return typed results:
unreadable lower storage is never reported as an absent or unchanged boolean.
An externally sealed delta can be appended only after the pending head is sealed,
so accepted mutations cannot silently change chronological position.

Each owned `PagedStackSnapshot` pins the ordered sealed source descriptors, copied
head values, head graph declarations, and per-layer value removals. Source
dictionaries remain independent. The snapshot rebuilds one private physical
dictionary and remaps translations by RDF value, retaining the original local
summary verbatim. Neither append nor snapshot materializes a lower page. Snapshot
work and retention are `O(all retained dictionary values + translation entries +
head and removal metadata)`, including recursively referenced term dependencies.
Repeated small publications can therefore accumulate quadratic metadata work.
Reuse a published immutable snapshot across queries. Mutable membership reuses
sealed routing metadata throughout a batch, checks head presence/removals first,
and creates a fresh I/O cache for each lower membership operation.

`query_view` supplies one guarded `FallibleDatasetView` with `GlobalTermId` IDs
local to that snapshot. All physical pages pass through the existing
`PagedQueryView` admission, certification, cache, byte/page limits, and first-fault
latch. Limits apply to the entire operation; there is no per-layer allowance.
The head is resident but is charged as one page and its deterministic reference
RDF byte size on first admission, once per operation. An empty head contributes
no page. Sealed head batches use the actual deterministic pack byte size instead.
Receipts share the exact immutable head/removal values and every original source
generation/page count, including zero-page sources; they also map each first
physical request to its chronological layer and original page, or the head.
Sealed depth is the descriptor count. Compaction timing and depth policy remain
consumer-owned, with no hidden ceiling or recursive per-layer call chain.

`snapshot_at(k)` publishes all initial bases and the first `k` sealed delta
generations through this same construction and query path, excluding the mutable
head. Removal-only deltas count as generations; zero selects the base snapshot.
`sealed_delta_count()` reports the latest selectable position, while a snapshot's
`sealed_depth()` includes its initial bases. An unavailable position is refused with requested
and available counts in `PagedStackSnapshotError`, while construction failures
retain their original `PagedStackError` cause. Only the selected source
descriptors, dictionaries, translations, removals and graph declarations are
retained. Later sources are neither checked nor owned by that snapshot, so their
drift cannot invalidate an earlier prefix. Selected-source drift retains the
ordinary G9 fault semantics. Publication has the metadata cost described above
for the selected prefix, and reads no lower page.

At every operation checkpoint, the composed provider checks every pinned source
generation and page count directly. A combined generation hash is never used as
proof of vector equality. Drift in a skipped or zero-page source refuses even a
constants-only operation. Source failures retain their typed causes and routing
addresses. After any terminal fault, further logical rows, head rows, point reads,
and named-graph metadata are gated by the same sticky latch. Partial internal rows
are not a complete answer; only final guarded readiness permits publication.

Logical candidate order is newest source first, annotation candidates before
ordinary candidates within a source, then original ascending page/in-page order.
The newest visible occurrence chooses a value row's physical type before logical
stream filtering; within one source, annotation typing takes precedence over a
duplicate ordinary occurrence. Thus a value row appears in at most one of the
logical ordinary/annotation streams. The virtual reifier stream retains native
IR behavior, which permits an equal physical ordinary or annotation row beside
that reifier binding. Explicit ordinary typing in a sealed source is retained
regardless of which generation holds a reifier declaration for its subject.
Partitioning ordinary rows and declarations across layers cannot turn those
ordinary rows into annotations. Mutable value input can still infer typing at
its write boundary; that inference is distinct from reading authored sealed rows.
A physical annotation becomes ordinary when an originally applicable
graph-scoped declaration was visible in that annotation's introduction prefix
and no effective declaration survives. Prefix visibility includes removals through
that source and excludes future sources. An explicit annotation introduced after
an older declaration was removed remains an orphan; a future declaration does
not retroactively change its original association. An explicit annotation with
no original declaration remains typed;
annotation-only pages are legitimate. Removing one of several declarations does
not demote the row. These classification decisions share the mutable-view home;
source-specific cursors retain their own indexed probes.

Physical summaries remain exact. Removals, duplicate suppression and stream
classification make effective cardinality estimates conservative upper bounds,
not exact logical counts. Ordinary and annotation reads probe both corresponding
physical streams, using exact local subject/graph counts and ordinary positional
counts. Side-table predicate/object presence is a conservative admission test,
followed by exact row filtering. Reifier presence is queried in the correct graph
through the same admitted physical page accessor. An annotation-only page cannot
be skipped merely because its ordinary count is zero. Named graphs with no
physical rows at sealing are remembered declarations; head declarations are
explicit. Row-bearing implicit graphs disappear after their final effective row
is removed. Determining their effective membership can require admitted reads
when removals exist; it is not always a free physical graph-index union.
Explicit writer declarations also survive `seal_head` while their graph is
populated: they remain separate immutable layer metadata and appear in the
snapshot receipt. `compact` returns a plain `PagedDataset` whose observable
contract is the current typed rows and named-graph membership. Only graphs empty
in that folded output have declaration-only carrier records; a populated graph's
earlier explicit/implicit lifetime distinction is not part of `DatasetView` and
is not encoded in the plain base. A consumer retaining that extra writer policy
across base replacement retains its declaration set separately.

`canonical_paged_seal` is the shared eager-seal/fold partitioner. It drains a
complete guarded RDF 1.2 view, resolves typed rows by value, and sorts records by
table (ordinary, reifier, annotation, declaration-only graph), then by the
`(subject, predicate, object, graph)` `TermValue` tuple; graph records sort by
graph value. A graph represented by any row needs no extra declaration record.
Each typed row or declaration-only graph consumes one record of the caller's
positive `NonZeroUsize` page bound. Consecutive sorted records form each page;
completely empty output has zero pages. Each page is reconstructed through the
native typed builder, validated and encoded with `PackBuilder`; its charge is
that actual carrier's byte length. Nested triples, datatype dependencies, blank
scopes and literal direction retain their values, and an annotation stays typed
even when its declaration falls on another output page. Checked G3 sealing and
canonical global dictionary remapping finish the new base. A failed checkpoint,
read, validation, capacity admission or encoder returns no partial artifact.

Compaction discards historical tombstones and older duplicate occurrences.
For equal effective typed rows, named-graph membership and page bound, it produces
identical ordered page carrier bytes and identical canonical global value IDs,
independent of source IDs, page boundaries and mutation history. Locations and
other non-RDF sidecars are outside `DatasetView` and remain consumer-owned.
Storage, commit-log reconstruction and atomic publication remain under G5.

### Sparse segmented publications

Before sealing, `SegmentedBuilder::statement_count()` reads the sum of the
distinct rows retained in the ordinary, reifier and annotation streams. Accepted
repeated pushes preserve that count, and named-graph declarations remain
separate. The count reads the original store-once tables in constant space;
successful sealing supplies structural RDF validation and certification.

`SegmentedStack` is the sparse alternative to the layered paged snapshot above.
Each immutable `SegmentedLayer` retains its original provider, authenticated
`SegmentedReceipt`, source-local dictionary, and frozen removal and explicit graph
declaration carriers. `SegmentedResidentHead` adopts the current frozen batch.
Creating these resident carriers certifies their maximum expanded term footprint
once. A subsequent `snapshot()` copies descriptor pointers and pins the existing
head and metadata owners; it does not traverse historical terms, rebuild a global
dictionary, copy removals, or read encoded row blocks.

Publishing a replacement descriptor list authenticates every successor header
under one cumulative read operation before changing the current list. Opening a
query also authenticates every source header and its page fences, including empty
sources, without loading their dictionaries or row tables. This route differs from decoding a
whole-load pack: selective reads fetch authenticated blocks through the shared
cache as needed. All sources share the same byte, cache, request and pin limits,
admitted working storage, and first typed failure. Resident head and metadata
lookups use that same operation for their touched-value work. Final readiness
checks every original descriptor again, including skipped sources and headers
already evicted from the cache. A failed operation cannot publish a partial answer.

`SegmentedStackQuery` implements `FallibleDatasetView` using query-local IDs.
Source-qualified handles distinguish equal local ordinals from different
dictionaries. Only touched values acquire query IDs; equality, scoped blanks,
composite literals and quoted terms use the original RDF value homes. Equal values
share an ID without rebuilding historical dictionaries. Forward resolution and
reverse lookup agree, including identities first touched through removal metadata.
The reported term count is the current touched namespace, not a fabricated sum
of source dictionary counts. The separate host-ID dataset interface retains the
host's original IDs; query-local native IDs do not impose an ordering on host IDs.

The effective view uses G11's chronological visibility and physical typing law
across ordinary, reifier and annotation streams. Newer removals suppress older
occurrences, while same-generation additions survive. Explicit empty graphs remain
declarations; implicit graphs disappear with their last effective row. Certified
empty physical streams are skipped before translating a bound pattern, without
skipping descriptor validation. Raw and prepared evaluator entries consume this
guarded view, preserving solution multiplicity and unbound cells.

A query remembers, for each source and term, the local address or the proven
absence, and for each reifier and graph, whether a declaration applies and as of
which sources one did. Lookups by value therefore follow the distinct terms and
sources a query touches, and the reifier streams are probed for the first
annotation of a reifier in a graph only. Both hold while the memo has room. It
is charged to the operation and holds at most half of the live-byte ceiling. It
is optional storage: when it cannot grow it starts over empty, and it gives its
bytes back before the operation evicts a block or refuses a reservation. A
residency refusal of the memo alone fails nothing. The memo does change which
blocks were used last, so the blocks a query reads again can differ. The request
and I/O byte limits count every such read, and the live-byte ceiling its record,
so a query can be refused at limits under which it completes without the memo.
Every other failure is the operation's failure. Only a completed lookup may
prove absence. A read or admission failure never enters the memo, and the
original operation and final descriptor checks still govern the result.
The [stack memo benchmark](../benchmarks/segmented-removal-translation.md)
records read requests, instructions, allocation traffic and peak memory.

Operation evidence retains the original publication identity and immutable prefix
of source-qualified requests. That identity compares original descriptor and
resident carrier owners; it is not a portable content digest. Returned term guards,
workspace reservations and retained evidence preserve their original ownership
and admission lifetimes after the query is dropped. Later head replacement or
source publication cannot mutate an old snapshot or evidence checkpoint.

Purge remains consumer-owned: encode successors for the affected sources, reuse
the untouched original layer owners, and pass the complete replacement list to
`publish`. Header refusal or descriptor drift leaves the old publication intact.
Old snapshots and evidence keep replaced providers alive until their final drop.
Physical erasure therefore requires releasing those retained owners as well as
publishing successor bytes that contain neither the removed lexical payload nor
its now-unused dependencies; a membership-only tombstone does not erase bytes.

---

## P-clauses — the pack backend (a read-only succinct `DatasetView`)

The pack codec is a THIRD `DatasetView` implementer alongside the frozen
`RdfDataset` (C1) and the paged layer (G-clauses): a **factory-built,
read-only, zero-copy** succinct encoding of a whole dataset into one
self-contained byte buffer. Where the paged layer composes many mutable pages
under one durable dictionary, a pack is a single immutable snapshot — the
shape a large reference corpus takes once it is done changing.

### P0 — `PackBuilder` writes, `PackView` reads; the split is total

`PackBuilder::build_bytes(&RdfDataset) -> Vec<u8>` is the **offline factory
writer**: a pure function of the source dataset's value content (no
hash-iteration order, wall-clock, or RNG reaches the output — two calls on the
same dataset produce byte-identical bytes) that encodes the value dictionary,
graph-partitioned bitmap-triples, and RDF 1.2 side-tables (reifiers,
annotations) into one fixed-layout container. A named graph the source declares
without any row is a zero-row partition of the bitmap-triples, so `PackView`'s
`named_graphs` lists it exactly as the source dataset does; a source without such
a graph writes the bytes it always wrote, and every format-version-1 reader
decodes either.

`PackView::from_bytes(&[u8]) -> Result<PackView<'_>, PackError>` is the
**borrowed, zero-copy reader**: it never allocates a copy of the section
bytes, decodes the dictionary once, and answers every `DatasetView` query
(`quads`, `quads_for_pattern`, `resolve`, `term_id_by_value`, reifier/
annotation reads, `example.org`-scoped list traversal, and so on) straight off
the borrowed sections. There is no write path back from a `PackView` to a
pack file, and no incremental append — a pack is built once, in full, and read
many times. A consumer that needs to keep adding data works against the
paged layer (G-clauses) or the mutable `RdfDataset` overlay (C4) and only
packs the result once it is ready to freeze for distribution or archival.

`PackView::from_bytes` fails closed at open time: magic, format version,
section count, each section's own SHA-256 (checked before that section's
bytes are handed to its decoder), each section's internal structural
validation, and the header's capability/term-count fields cross-checked
against the values recomputed from the decoded sections. A successfully
opened `PackView` therefore never panics on a later query.

### P1 — the certified-projection digest (`verify_pack`)

A pack's header stores a canonical-identity digest of the source dataset, computed
once at build time. The format version names the function that computed it. Version
`2`, which the writer emits, stores the 32-byte BLAKE3 digest of the dataset's canonical
line sequence, and that sequence holds a line for each declared empty graph, so a
declared empty graph changes this digest. Version `1`, which the reader still
accepts, stores the SHA-256 of the 4.x `purrdf-rdfc12` canonical N-Quads, which
cannot spell an empty graph. That value alone is trusted
data — nothing re-derives it from the pack's own sections when the file is
merely opened. `verify_pack(&[u8]) -> Result<PackDigest, PackError>` closes
that gap: it walks the opened `PackView` through the `DatasetView` seam,
RE-INTERNS every quad and every RDF 1.2 side-table row (reifier bindings,
statement annotations) into a fresh dataset, canonicalizes that
reconstruction with the function the pack's format version names, and compares the
two digests. Only a pack whose stored digest agrees
with its own independently-recomputed contents is a **certified read-only
projection** of its source dataset — this catches a tampered digest header
field that per-section SHA-256 integrity alone cannot see (the digest field
sits outside the section directory's coverage). `pack_digest` reads the
stored (unverified) header value only, for a caller that wants the claimed
digest without paying the reconstruction cost.

### P2 — the memory-mapped tier is the consumer's, per G5

Exactly as G5 draws the line for the paged layer's durable tiers, `purrdf-core`
never mmaps a pack file itself: `PackView::from_bytes` takes a **borrowed
`&[u8]`**, with no filesystem, threads, wall-clock, or RNG anywhere in the
codec, so it stays `wasm32-unknown-unknown`-clean. A native consumer that
wants to serve a pack larger than comfortably fits in heap memory `mmap`s the
file itself and hands the resulting slice to `PackView::from_bytes` — the pack
format's fixed, 8-byte-aligned section layout (see the container module's
on-disk layout docs) exists precisely so that slice can be read zero-copy,
without the codec ever knowing it is backed by a mapped file rather than a
`Vec<u8>`. `crates/rdf-core/tests/pack_mmap.rs` demonstrates exactly this
seam end to end: it is the only place in the crate's test suite that depends
on an mmap crate, gated off the `wasm32` target, and confined to
`[dev-dependencies]`.

---

## E-clauses — deterministic embedding companions

`.purremb` is a derived companion to one exact pack, not another
`DatasetView`. It carries model-specific vectors and lookup accelerators while
keeping the pack and its RDF identity authoritative and byte-for-byte
unchanged.

### E0 — source attachment is exact and independently certifiable

Every companion names both the complete source-pack SHA-256 and the pack's
independently recomputed certified RDF digest. Exact verification checks the source byte
length, digest, and pack structure. Certified verification additionally calls
the pack verifier, compares the certified RDF digest, checks the dataset target, and
validates every recognized source-local ordinal. Failure in either mode is a
hard mismatch. Equal RDF content never substitutes for unequal source bytes
because ordinals and byte attachment belong to the exact pack.

### E1 — vector meaning is a complete contract

A `VectorSpaceId` commits to the model, inference engine, tokenizer, execution
settings, subject projection, preprocessing, chunking, pooling, normalization,
truncation, scalar type, metric, dimension, and prefix postprocessing. Matching
dimensions alone do not establish compatibility. Fixed and Matryoshka families
share one rule: each effective leading prefix has a distinct identity, and a
matrix lookup is valid only for the exact `(TargetSetId, VectorSpaceId)` pair.

### E2 — text corpora and RDF 1.2 are first-class targets

Corpus targets form a content-addressed corpus–document–chunk hierarchy. Text
bytes stay external; the companion retains exact content digests, logical
identities, byte and Unicode-scalar spans, chunking contracts, hierarchy edges,
and family-scoped token spans. RDF targets use the single RDF 1.2 identity model
for datasets, graphs, statements, reifier bindings, annotations, directional
literals, blank nodes, and recursive triple terms. RDF-star input does not gain
a parallel identity dialect.

### E3 — the widest exact matrix is authoritative

PURREMB v1 stores finite, little-endian `f32` or `f64` rows, preserving signed
zero and rejecting NaN and infinity. A Matryoshka family stores its widest
matrix once. Shorter raw prefixes are zero-copy strided row views;
deterministic-L2 prefixes are calculated on demand using the specified fold.
Approximate indexes are opaque, rebuildable, guarded derivatives bound to one
exact matrix projection. Index bytes, loss contracts, and metadata never alter
source, target, family, matrix, projection, or RDF identity.

### E4 — borrowing and verification remain portable

`EmbeddingView` borrows a stable `&[u8]`; it owns no file, mapping, thread,
clock, RNG, model runtime, or ANN engine. Heap buffers, caller-owned immutable
mmaps, and WebAssembly linear memory use the same parser and accessors.
Structural open proves bounds and relationships. Full verification adds section
hashes, typed identities, finite-scalar scans, and projection digests, returning
a resident certificate tied to the exact allocation, range, length, and root.
The certificate assumes the underlying bytes remain immutable.

### E5 — deterministic framing is the interoperability boundary

Canonical writers sort all sets and records, use checked little-endian framing,
align every section to 64 bytes, require minimal zero padding, and bind the
directory and section hashes into one artifact root. The unordered builder and
bounded-memory sorted stream writer produce identical bytes from equal logical
input. Extension material is caller-supplied, byte-preserved, and either
understood or rejected according to its critical flag; PurRDF supplies no
vocabulary or policy defaults.

---

## Explicit graph-free resident storage

`TripleDataset` is an immutable RDF 1.2 carrier with three-coordinate asserted
rows, two-coordinate reifier bindings and three-coordinate annotations. Their
physical row widths are respectively 12, 8 and 12 bytes. The carrier shares the
native frozen term owner with `RdfDataset`; it retains no graph table, quad row
or graph sentinel. SPO is its stored order, with POS and OSP ordinal indexes
built on demand and separate indexes for statement metadata.

`TripleDatasetBuilder` has no graph argument. Converting an existing
`RdfDataset` transfers its lexical owner after checking every physical role
and declared graph. Any named graph, including an empty declaration, produces
`TripleReadError::NamedGraphsUnsupported`. Conversion never discards graph
information.

A frozen carrier opens an explicit fallible `TripleRead`. Each read operation
owns its sticky first failure, shared by its forks and returned guards; a fresh
read over the same immutable payload is independent. The existing view protocol
can expose transient default-graph quad coordinates, but these are not retained
storage. Named-graph support is checked before graph enumeration or missing-term
shortcuts. The SPARQL entry points preflight nested and prepared graph requests,
so an empty source or missing graph IRI cannot conceal an unsupported operation.

Flat canonical presentation uses the original fallible canonicalizer and digest
home. Its canonical bytes and digest have the same law as the equivalent
all-default quad input, including statement metadata; the overlay presentation
is a different choice. Text's explicit `GraphFree` corpus instead uses
subject/language documents and language-only partitions with distinct corpus,
index and retrieval-source identity domains. No graph field enters those
preimages.

Datalog's static arity-three shape stores three term positions and a
predicate-only partition key. Immutable Base reads are source metadata outside
the term row, and legal empty rule output is `NoOutput`, distinct from
inconsistency. The same compiler, joins, schedule, chase and proof machinery
also serves the unchanged four-position shape. Public SPARQL RL
`srl::infer_triples` returns `Inference<TripleDataset>`; `srl::infer` retains its
quad result.

## Determinism & wasm

Determinism in PurRDF comes from **id-sorting and BTree egress** and from applying
**canonical ordering before serialization** — never from hash iteration order. The
interners use the fixed-key `FixedHasher` rather than a randomized hasher (`wasm32` has no
entropy source, and ids are insertion-ordered), so hash-map iteration order is never a
source of observable order: every serializer and the GTS writer sort or fold
through ordered structures first. The `TermId` niche, `GraphMatch`, the by-value
mutation boundary (C4), and the by-value page translation (G1) all preserve this:
none of them lets a hasher's iteration order leak into output. Compaction's
canonical `TermValue` ordering (G2) is the paged-layer instance of the same rule.

Everything in `purrdf-core` — including the reference in-memory `PageProvider`
(G5) — stays `wasm32-unknown-unknown`-clean: no filesystem, threads, wall-clock, or
RNG. Storage tiers that need any of those live in the external consumer, behind the
same deterministic `PageProvider` seam.
