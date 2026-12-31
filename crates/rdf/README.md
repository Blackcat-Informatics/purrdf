<!--
SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
-->

<p align="center">
  <a href="https://github.com/Blackcat-Informatics/purrdf">
    <img src="https://raw.githubusercontent.com/Blackcat-Informatics/purrdf/main/docs/purrdf-logo.svg" alt="PurRDF logo" width="120" height="120">
  </a>
</p>

# `purrdf-rdf` — RDF 1.2 Implementation Layer

[![crates.io](https://img.shields.io/crates/v/purrdf-rdf.svg)](https://crates.io/crates/purrdf-rdf)
[![docs.rs](https://docs.rs/purrdf-rdf/badge.svg)](https://docs.rs/purrdf-rdf)
[![License](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0%20OR%20MulanPSL--2.0-blue.svg)](https://github.com/Blackcat-Informatics/purrdf/blob/main/LICENSE-MIT)
[![Repository](https://img.shields.io/badge/repo-Blackcat--Informatics%2Fpurrdf-181717.svg)](https://github.com/Blackcat-Informatics/purrdf)

`purrdf-rdf` is the RDF 1.2 implementation layer of the PurRDF toolkit: the
narrow waist between transport/runtime stores (such as the GTS container) and
consumers like SHACL, SPARQL, and SARIF reporting. It depends on and re-exports
the ring-fenced [`purrdf-core`](https://crates.io/crates/purrdf-core) kernel
(the interned IR, diagnostics, store traits, `DatasetView`, provenance, and the
loss ledger) and adds what the kernel deliberately leaves out:

- **Native text codecs** — first-party parsers/serializers for Turtle, TriG,
  N-Triples, N-Quads, RDF/XML, TriX, and HexTuples, plus JSON-LD (star) and
  YAML-LD; parsing can optionally record a source-position span table for
  diagnostics.
- **Native OKF codec** — bidirectional Open Knowledge Format Markdown bundles
  over the RDF event seams, with caller-owned vocabulary, deterministic YAML,
  and an always-computed loss ledger.
- **RDF 1.2 statement layer** — reifier bindings and annotations survive every
  star-capable round-trip; star-incapable projections drop them *loudly*, with
  the realized count handed to the loss ledger.
- **Canonicalization** — `canonical_flat_nquads` and `try_canonicalize`
  render the nested-refinement labelling as N-Quads 1.2. Empty graph
  declarations participate in the binary line sequence and its digest
  but have no spelling in N-Quads. Use `canonical_rdfc10` for standard
  RDFC-1.0, `canonical_flat_nquads_with` for the flat version 3 profile
  and `rdfc12` for the other 4.x entry points.
- **GTS adapters** — import/export between `RdfDataset` and the
  [`purrdf-gts`](https://crates.io/crates/purrdf-gts) container, including
  snapshot composition and content-chain verification.
- **Describe & normalization** — per-subject Symmetric-CBD extraction and a
  review-friendly Turtle normalizer.
- **RDF 1.2 visualization** — a statement-centric projection, renderer-neutral
  semantic scene, deterministic layout, statement table, and self-contained SVG
  whose embedded JSON preserves assertions, triple terms, reifiers, annotations,
  graph context, dialect diagnostics, and element-to-model identities.
- **Graph, tabular, and research-object carriers** — deterministic LPG CSV,
  Neo4j CSV, openCypher, GraphML, exact and curated CSVW, OBO Graphs 0.3.2, SKOS,
  Croissant 1.1, RO-Crate 1.3, DataCite 4.6, DCAT 3, and Frictionless Data
  Package v1 over one caller-configured, resource-bounded archive API with an
  always-computed loss ledger.

The crate is PyO3-free, keeps
reporting structured but SARIF-free — callers translate `RdfDiagnostic`s into
SARIF via [`purrdf-validate`](https://crates.io/crates/purrdf-validate) — and
builds cleanly for `wasm32-unknown-unknown`.

## Usage

```sh
cargo add purrdf-rdf
```

```rust
use purrdf_rdf::{parse_dataset, serialize_dataset, SerializeGraph};

let turtle = br#"
    @prefix ex: <https://example.org/> .
    ex:cat ex:says "meow" .
"#;

// Parse into the frozen, value-interned RDF 1.2 dataset IR.
let ds = parse_dataset(turtle, "text/turtle", None).expect("valid Turtle");
assert_eq!(ds.quad_count(), 1);

// Serialize back out through any native codec — byte-deterministic output.
let nq = serialize_dataset(&ds, "application/n-quads", SerializeGraph::Dataset)
    .expect("serializes");
assert!(String::from_utf8(nq).unwrap().contains("meow"));
```

The visualization surface is available as `purrdf_rdf::viz` (and as
`purrdf::viz` through the umbrella crate):

```rust
use purrdf_rdf::viz::{VizRenderOptions, VizSpec, render_dataset_svg};

let document = render_dataset_svg(&ds, &VizSpec::default(), &VizRenderOptions::default())
    .expect("renders");
assert!(document.svg.contains("purrdf-viz-export"));
assert_eq!(document.export.model.statements.len(), 1);
```

`project_dataset` returns the semantic model alone, `project_dataset_export`
adds the scene, geometry, hashes, diagnostics, and SVG element index, and
`render_dataset_svg` emits deterministic SVG plus the same structured export.
Compact, exact incidence, and statement-table modes all derive from one model;
quotation never implies assertion, and reifier identity remains distinct from
the structural triple term.

Malformed input is a typed `RdfDiagnostic` with a source location where the
codec can provide one — never a silent partial parse.

### Restricting source syntax for attestations

RDF 1.2 is the default. Rust callers can select RDF 1.1 source syntax.
The language bindings retain the default grammar. Pass
`ParseOptions { syntax: SyntaxProfile::Rdf11, ..Default::default() }` to
`parse_dataset_with` or select the same profile in
`parse_dataset_from_reader_with_syntax` and `EncodedReadOptions::syntax`.
For controlled Turtle and TriG reads use `parse_dataset_controlled_with_syntax`.
For an offline JSON-LD context use
`native_codecs::jsonld::parse_jsonld_with_context_and_syntax`.

Turtle, TriG, N-Triples and N-Quads reject version announcements, triple
terms and literal directions. N-Triples and N-Quads require short
double-quoted literals in this profile. Turtle and TriG also reject reified triples,
reifiers and annotations. RDF/XML checks resolved attribute names outside
XML literal content. JSON-LD and YAML-LD check contexts and expanded names,
including aliases. TriX and HexTuples retain their ordinary grammar.
The resulting dataset uses the same native representation in both profiles.

`SyntaxRefusal` identifies the production, line and column. External compiled
contexts use zero for unavailable source coordinates. The parser checks
before discarding directives. A frozen dataset alone cannot establish the
source grammar. For the separate dataset check and reproducible digest
parameters see [canonical attestations](../../docs/RDF12-CANON-PROFILE.md#canonical-attestations).

### Open Knowledge Format bundles

OKF uses a deterministic in-memory bundle so the same API works on native and
`wasm32-unknown-unknown` targets. PurRDF never chooses a directory, archive, or
vocabulary for the caller: filesystem materialization is outside the codec, and
the namespace, document base, and recognized frontmatter keys are mandatory.

```rust
use purrdf_rdf::{
    DatasetSink, OkfBundle, OkfConfig, lift_okf_bundle, write_okf_bundle,
};

let config = OkfConfig::new(
    "https://example.org/okf#",
    "https://example.org/doc/",
    ["type", "title"],
)?;
let bundle = OkfBundle::from_documents([(
    "concept.md",
    "---\ntype: Concept\ntitle: Example\n---\nBody.\n",
)])?;

let mut sink = DatasetSink::new();
let read = lift_okf_bundle(&bundle, &config, &mut sink)?;
assert!(read.losses.is_empty());
let dataset = sink.into_dataset().expect("the lift finished the sink");

let written = write_okf_bundle(&dataset, &config)?;
assert!(written.losses.is_empty());
assert_eq!(written.documents, 1);
# Ok::<(), Box<dyn std::error::Error>>(())
```

The reader drives any `RdfEventSink`; the writer is itself an
`RdfDatasetVisitor`. Relative Markdown links preserve their exact RDF 1.2
reifier and occurrence annotations. RDF rows outside the configured OKF
profile are omitted only with deterministic, source-located `LossLedger`
entries; ambiguous profile data hard-fails.

### Graph, tabular, and research-object projection archives

All sixteen profiles use the same canonical USTAR package surface and strict,
profile-tagged configuration. PurRDF does not choose vocabulary, identity,
profile context, or resource limits for the caller.

| Profile | Project | Lift | Contract |
| --- | :---: | :---: | --- |
| `lpg-csv` | yes | yes | Generic nodes/edges CSV over the canonical LPG model |
| `neo4j-csv` | yes | yes | Neo4j Admin Import CSV over the same model |
| `open-cypher` | yes | yes | Injection-safe closed `CREATE` grammar |
| `graphml` | yes | yes | GraphML 1.0 with strict XML validation |
| `csvw-exact` | yes | yes | Lossless RDF 1.2 tables and CSVW metadata |
| `csvw-terms` | yes | no | Caller-declared scoped entity tables with located losses |
| `okf-terms` | yes | no | Caller-declared OKF v0.1 concept bundle with located losses |
| `obo-graphs` | yes | no | OBO Graphs 0.3.2 view with located losses |
| `skos` | yes | no | SKOS Turtle view with located losses |
| `croissant-1.1` | yes | yes | Croissant 1.1 through the shared research-object model |
| `ro-crate-1.3` | yes | yes | RO-Crate 1.3 metadata-only or attached payload package |
| `datacite-4.6` | yes | yes | Namespace-aware DataCite Metadata Schema 4.6 XML |
| `dcat-3` | yes | yes | DCAT 3 over the native offline JSON-LD engine |
| `frictionless-data-package-1` | yes | yes | Frictionless Data Package v1 JSON |

The LPG carriers include exact RDF sideband for reconstruction, while their
native property-graph interpretation remains a semantic lowering and is
therefore ledgered. `csvw-exact` preserves terms, graph placement, recursive
triple terms, reifier bindings, annotations, language, direction, and datatype
with an empty ledger. Curated CSVW/OKF terms, OBO Graphs, and SKOS are structurally
write-only: `LiftProfile` has no variants for them.

`csvw-terms` is a generic caller-authored entity-table lens, not an ontology
model. Its mandatory configuration explicitly selects source graphs, row
membership by type and subject IRI, ordered predicate columns, exact IRI or
literal facets, one/many cardinality, artifact identities, and all limits. Rows
and multivalues are canonically sorted; ambiguous single values and separator
collisions fail. Every unrepresented RDF 1.2 row receives a source-located loss
entry, including named-graph placement, empty graphs, reifiers, and annotations.
Use `csvw-exact` for archival or reverse mapping and `csvw-terms` for compact,
human-facing tables.

`okf-terms` is a generic caller-authored concept-document lens. Its mandatory
configuration supplies graph scope, category classifiers, paths, every standard
and extension field mapping, body/link layout, index prose, the in-band fidelity
declaration, and all limits. Concept documents carry OKF frontmatter; reserved
category/root `index.md` files are navigation Markdown without concept
frontmatter. Ambiguous categories, unsafe or colliding paths, incompatible
values, and limit breaches hard-fail. Uncarried RDF 1.2 rows receive located
losses.

LPG scope is mandatory. `LpgScope::all()` explicitly requests the complete
dataset; selective scope can include/exclude exact named graphs and predicates
and filter node/edge types. Independent input-record, model-record, node, edge,
artifact, body-byte, archive-byte, and term-depth limits fail before excess.
The direct `project_lpg_artifacts_to_sink` path emits transactional chunks no
larger than 16 KiB and reports structured progress. It retains the bounded,
canonically sorted selected LPG model but does not retain complete artifact
bodies or a USTAR archive; `project_archive` is the materializing convenience
path. The engine deliberately does not paginate an exactly reversible carrier.

The five research-object codecs share one typed semantic pivot. Their mandatory
configuration supplies every RDF role and identity plus each native context,
schema, controlled value, or profile identity. JSON-LD context interpretation
is offline and caller-complete; native readers reject drift and record every
unsupported construct in a located runtime ledger.

RO-Crate packaging is explicit. `metadata-only` preserves the single
`ro-crate-metadata.json` carrier. `attached` requires `RoCrateAssets` and
`project_archive_with_assets`; it emits that descriptor, a deterministic
self-contained `ro-crate-preview.html`, and every payload byte. Local File
identities own payload paths one-to-one. Missing, unowned, reserved, multiply
declared, or size-inconsistent payloads hard-fail, and the strict reader verifies
the preview against normalized metadata. All members remain bounded by caller
`ProjectionLimits` and canonically ordered in USTAR, so metadata, preview, and
whole-crate bytes are directly gateable.

```rust
use purrdf_rdf::{
    LiftProfile, LpgConfig, LpgExecutionLimits, LpgScope, ProjectionConfig,
    ProjectionLimits, ProjectionProfile, lift_archive, parse_dataset,
    project_archive,
};

let dataset = parse_dataset(
    b"<https://example.org/alice> <https://example.org/knows> <https://example.org/bob> .",
    "text/turtle",
    None,
)?;
let limits = ProjectionLimits::new(16, 1_000_000, 4_000_000, 5_000_000, 16)?;
let config = ProjectionConfig::LpgCsv(LpgConfig::new(
    "https://example.org/type",
    LpgScope::all(),
    limits,
    LpgExecutionLimits::new(1_000, 1_000, 1_000, 1_000)?,
)?);
let projected = project_archive(dataset.as_ref(), ProjectionProfile::LpgCsv, &config)?;
let lifted = lift_archive(&projected.archive, LiftProfile::LpgCsv, &config)?;
assert_eq!(lifted.dataset.quad_count(), 1);
# Ok::<(), Box<dyn std::error::Error>>(())
```

The runnable version is
[`examples/projection_archive.rs`](https://github.com/Blackcat-Informatics/purrdf/blob/main/crates/rdf/examples/projection_archive.rs).
All five research-object round trips are runnable in
[`examples/research_object_roundtrip.rs`](https://github.com/Blackcat-Informatics/purrdf/blob/main/crates/rdf/examples/research_object_roundtrip.rs).
Attached payload packaging is runnable in
[`examples/attached_ro_crate.rs`](https://github.com/Blackcat-Informatics/purrdf/blob/main/crates/rdf/examples/attached_ro_crate.rs).
The caller-configured classes/properties/individuals CSVW view is runnable in
[`examples/csvw_terms.rs`](https://github.com/Blackcat-Informatics/purrdf/blob/main/crates/rdf/examples/csvw_terms.rs).

## Maintainer authoring tools

Run these examples explicitly from the workspace to author frozen corpus files:

```sh
cargo run --locked --profile release -p purrdf-rdf --example capture-sparql-goldens
cargo run --locked --profile release -p purrdf-rdf --example gen-dict-vectors
cargo run --locked --profile release -p purrdf-rdf --example gen-streamable-vectors
```

`capture-sparql-goldens` captures native SPARQL outputs under
`crates/sparql-conformance/tests/goldens/`. `gen-dict-vectors` writes the
dictionary corpus vectors and their expected-fold JSON under `vectors/`.
`gen-streamable-vectors` reads the frozen `vectors/25-streamable-source.gts`
and writes its compacted vector and expected-fold JSON. The examples retain
their fixed authoring recipes and shared library helpers. Corpus paths resolve
from the RDF package manifest directory.

## Part of PurRDF

This crate is one member of the [PurRDF](https://github.com/Blackcat-Informatics/purrdf)
workspace — an RDF 1.2 toolkit with native codecs, SPARQL, SHACL, ShEx,
entailment and the GTS graph transport. Python, WebAssembly and C expose
GTS dataset readers and writers. Most applications should depend on the umbrella
[`purrdf`](https://crates.io/crates/purrdf) crate, which re-exports this entire
surface at its root and adds the SPARQL, SHACL, ShEx, and slice modules; depend
on `purrdf-rdf` directly only when you want the RDF layer alone.

There are deliberately no Cargo feature flags anywhere in the workspace. MSRV
follows the workspace `rust-version` (currently 1.101, stable toolchain only).

## Selected GTS imports with replay

`import_gts_events_with_blobs_and_replay` combines strict inline blob
selection with caller-owned storage for transformed frames and accepted
rows. The resolved quad ledger records accepted occurrences across
segments. The native builder reserves from that count, deduplicates the
rows and validates the RDF positions before publication. The returned
bundle includes the same envelope and loss ledger as the resident
selected import. A failed replay or unresolved selection returns no bundle.

## GTS composition errors

`SnapshotBuilder::add_dataset` and `add_dataset_scoped` return
`Result<(), GtsIngestError>`; view ingestion returns its original `IngestReport`
with the same error type. Source reads and readiness checkpoints retain their
native owned causes through borrowed structured inspection and standard error
sources. Retaining diagnostic storage may itself return `GtsIngestError::Storage`.
The error remains cloneable by sharing erased native causes; it no longer provides
value equality over heterogeneous native failures.

`UnrepresentableTerm` carries `OffendingTerm`, a bounded diagnostic snapshot
with original lexical, blank scope, language, direction and constituent evidence.
The traversal follows at most eight terms and marks deeper or cyclic paths with
`Cutoff`. This is not a complete RDF value: language-tagged literals retain the
original diagnostic policy of not following their datatype. Display renders this
single evidence tree, including its ellipsis. Failed ingestion rolls back and
poisons the builder; later ingestion and emission retain the original refusal.

`emit_gts` returns `GtsEmitError`, retaining native writer failures and typed
configuration operands. Retaining poison can return its explicit storage refusal.
Signing diagnostics retain field presence without secret bytes. Both relational projection doors return `RelationalProjectionError` with
the original blob digest and native codec cause; no partial rows are returned.
These public errors are non-exhaustive. Python keeps its existing `ValueError`
messages and attaches the native fields as `native_cause` and `native_cause_json`.

## Querying visible GTS attachments

Use `gts::query_gts_attachments` with the complete generation 2 file,
audience, read limits, signature inputs, declared relations and SPARQL.
The caller supplies distinct predicate IRIs. For example, declare
`urn:bind` for bindings and `urn:hit` for a search for the bytes
`aba`. This query finds the offsets for each selected attachment.

```sparql
SELECT ?file ?digest ?offset WHERE {
  ?document <urn:has> ?file .
  ?file <urn:bind> ?digest .
  ?digest <urn:hit> ?offset
} ORDER BY ?file ?offset
```

Use `gts::query_gts_attachments_governed` with an additional
`QueryGovernors` argument to meter SPARQL execution. Read limits
still cover preparation and the search for each distinct digest.
The outer evidence describes the file scan. The governed result
includes consumption, registered predicates and a separate record
for each relation invoked. A trip preserves its cause and the
partial answer bound. A missing body for a requested search
prevents evaluation.

The binding relation pairs each visible named term with its lowercase
hexadecimal blob digest as a simple literal. The search relation pairs
each distinct digest with its overlapping zero-based byte offsets as
integers. The same relations support starting with hits and joining
back to metadata. They add no quads. Their scope is the complete file,
including a readable uncommitted suffix. A graph clause scopes the RDF
patterns. It does not select a different file or a historical commit.

Set `AttachmentRelations::binding` to a `v2::BindingQuery` to select
one blob digest before building the binding and hit relations. Omit
the selection to include every visible binding. A selection leaves
the RDF dataset and statement relations unchanged. The inventory
counts only the selected bindings. Inspect `evidence.selection` for
the digest, examined binding count and authenticated restrictions.
The optional `suppression_offset` identifies the first frame carrying
an exact blob suppression even when there is no declaration to hide.
This selector leaves the bindings intact. The fields
`suppressions_examined` and `suppression_restrictions` describe that
lookup separately. Each restriction covers one source interval.
A low probe limit keeps that interval in the scan.

Set `AttachmentRelations::dictionary` to a predicate IRI, an operand
fold and a term handle for an exact source term. Set
`AttachmentRelations::values` to a predicate IRI and two inclusive
endpoints of the same stored kind. Use equal endpoints for octets.
Each predicate relates a visible term to the zero-based position of
its definition in `evidence.dictionary.rows` or `evidence.values.rows`.
Each row gives the original segment, frame position, ordinal and
sealing flag. Multiple definitions of one term keep separate rows.

A visible line or selected named binding supplies a use, including
inside a triple term. A datatype by itself supplies no separate use.
The value relation matches only typed storage forms. A lexical
definition can compare equal in a SPARQL filter without contributing
a stored value. Invalid endpoints fail the query. Insufficient probe
credit leaves the full interval in the scan.

Set `AttachmentRelations::statements` to a `StatementRelations` value
to join visible source occurrences from the same file. Choose the exact
binding components and annotation tests in one source term arena. The
first predicate relates a reifier to each matched physical row. The
second relates an annotation row to its original count. A binding row
has no count. With `urn:occurrence` and `urn:count` as these predicates,
this query returns each matching annotation and its attachment hits.

```sparql
SELECT ?row ?count ?offset WHERE {
  ?reifier <urn:occurrence> ?row .
  ?row <urn:count> ?count .
  ?reifier <urn:bind> ?digest .
  ?digest <urn:hit> ?offset
} ORDER BY ?row ?offset
```

Use `?row` as a zero-based index into `evidence.statements.rows` for
this answer. The record gives the segment, frame position, row ordinal,
sealing flag and optional annotation count. Occurrences remain separate
when the same RDF triple appears in several frames. The table precedes
SPARQL filtering and pagination. `evidence.statements.examined` counts
physical candidates inspected after any signed exclusions.
Inspect `evidence.statements.restrictions` for the index identifier,
signer, family, source interval, test and candidate count of each
exclusion. An empty posting covers only its own test and interval.
Other segments and sealed rows still participate in the join.

Omit the search to inspect unresolved bindings. The inventory reports
each target as verified, unavailable or undeclared. Suppression can
hide a declaration independently of a binding. Ground leaves with no
RDF term have a separate count. Declaring a search requires a verified
visible body for every selected named target before query execution. A missing
body stops the operation, including for negation and exact counts.
The byte-buffer API checks the row limit independently on visible
RDF lines, named bindings, each definition table, matched statement
occurrences and offsets.
The limit applies before SPARQL evaluation. The reader can examine
more physical rows than the query retains.
The record includes complete negative searches, the applicable index
and signer, scanned bytes, hit counts and the number of unauthenticated
suppression frames. The caller authenticates the audience. An index
signature alone does not authenticate the file.

For repeated execution, prepare `gts::AttachmentView` from
`gts::v2::AttachmentRead` in the umbrella crate. Use `read_indexed` when
declaring statement, dictionary or value predicates. Pair the view's `dataset()`
and `options()` for both preparation and governed execution. Inspect
`losses()` for language tag normalization. Use `indexed: false` to
compare against full body, statement and relation scans under identical visibility.

## Querying public GTS snapshot shards

Shard evidence records `public` as the audience of this access path.
The host authorizes every input and subsequent range read independently.

For complete byte buffers, call `gts::ShardArchive::certify`. Supply
the authorized history identifier, the visible or whole projection,
the set file and every member. Each `ShardFile` pairs a publication
with its original source. Supply identical publication bytes for
states that share a publication. Authorize the 32-byte publication
commit and source state independently of the supplied bytes. Only registry 3
files qualify. Certification checks each whole file, reconstructs the
selected state and verifies the partition and requested descriptors.
It establishes derivation. The application controls freshness.
Call `view` for each new request and pass it to the fallible evaluator.
The archive reports certification traffic separately from query reads.
Both counters exclude whole-file admission.

Python and JavaScript accept the same four integers per page family.
Use global ranks for the graph and predicate. Graph zero selects the
default graph. Supply at most one group per kind. An empty list
requests no page certificates.

| Kind | Family | Fourth integer |
| --- | --- | --- |
| 3 | Statistics | Frequent object limit from 1 through 64 |
| 5 | Domains | 0 |
| 6 | Ordered values | Value kind from 1 through 4 |
| 7 | Directed paths | 0 |

The field order is kind, graph, predicate, parameter. A requested
certificate must verify before the handle becomes available. Choose
`core`, `accelerator` or `required` for each query. The result record
contains the complete SPARQL answer and the evidence described below.
An operational failure publishes no rows.

`ShardQueries::query_governed` runs the same strict query in any of
the three page modes. Supply `QueryGovernors` to account for evaluator
work alongside the range workspace and transport limits. A complete
result or resource trip carries both receipts. A trip also records the
partial answer and its bound. A deadline, cancellation or missing
required input returns an error with the original cause.

### SPARQL witnesses

Use `purrdf_validate::shard_query::ShardPlan::prepare` for a basic graph
pattern under SELECT, SELECT DISTINCT, ASK or ungrouped COUNT(*).
The pattern can have one GRAPH scope and an outer FILTER with one
single-triple EXISTS or NOT EXISTS. It can join one VALUES table if all
columns appear together in a triple, including its graph position.
Each duplicate input contributes its own witnesses. UNDEF leaves the
variable free for that scan. Slots accept variables, IRIs and
literals, including directional strings. Variables can bind triple terms.
Other algebra, including explicit triple patterns inside terms, returns
`gts-shard-algebra`. Use the ordinary query method for that algebra.

Call `ShardQueries::query_evidence` with the plan, mode and range
workspace, or pass a fresh view and compound limits to
`ShardPlan::evaluate`. Choose `core` to scan the core indexes alone.
Each primitive is a pattern scan, including scans under ASK, EXISTS and
COUNT. Required descriptor discovery uses the pattern query class for those
scans. The composition derives existence and counts from their witnesses.
It does not invoke a count, existence or text descriptor directly.
In `accelerator` mode the fixed plan skips statistics at setup.
Use `ShardPageMode::FixedPlan` for the same behavior on a fresh view.
An unavailable optional domain page leaves
the core scan in charge. In `required` mode, discovery runs even on a
dictionary miss. Withheld required blocks leave the probe incomplete.
An unsupported required claim returns a typed error. A verified domain
exclusion can avoid a quad scan only for the selected graph, predicate
and bound role. Workspace covers range caches.
The row ceiling covers the VALUES table, each scan, intermediate bag
and undecided bag.
The work ceiling bounds scan consultations and candidate pairs separately.
The transcript and solution storage are outside the cache account.
This composition uses these limits directly. It does not charge the
SPARQL evaluator's governor schedule.

The result binds the exact UTF-8 query text by its BLAKE3 digest.
The step list includes skipped operations, even when an empty VALUES
table decides the answer without a probe. The result includes the
selection and traffic receipt and the observed bag. Each solution pairs variable names with global ranks and lists the
zero-based consultation indices supporting it. Each index selects a
request in `requests` and an answer in `scans`. The request names the
step, substituted slots and each member interval with its publication
and manifest. A dictionary miss can decide a request without starting
a quad scan. The request counts complete reuse and shared incomplete
probes separately. The ordered `reads` list associates each range
attempt with a consultation, publication, offset, length and physical
request count. The request limit bounds logical attempts including cache
hits and separately bounds physical callbacks. Direct inputs use the
logical interval. Declared objects list nested carrier and external
callbacks in `objects`, including unsuccessful attempts.
A served range can still fail verification. Inspect
`expected` for its parent pin and `verified` for the frame check.
The locator and close have no parent pin. A failed evidence query retains
attempted reads on the diagnostic cause, including when a later step
reaches the scan ceiling. In Python and JavaScript, an exception from
the range callback is chained to that diagnostic.
Each answer records verified digests,
missing extents and rows in subject, predicate, object, graph rank order.
Graph zero is the default graph. Keep the selection with every rank.
Distinct witnesses can have identical projected bindings. Consult
`complete` before treating a bag as exhaustive. An undecided correlation
remains separate. A positive ASK carries one witness proof. An empty partial
bag leaves ASK undecided and its count supplies only a lower bound.

After certification, `release_member` frees a member publication for
every state it serves. It returns false if those bytes are unavailable.
Restore resident bytes by certifying a fresh handle. The ordinary query method
fails if it needs that member. A core evidence query records its missing
interval. A range provider can withhold a block by returning `Ok(None)`.
Its authenticated location then identifies the missing block. A failed
read, invalid proof or exhausted resource limit returns a diagnostic.

### Range-backed views

Use `ShardArchive::receipt` after local certification to persist the strict
RDF result. Pin the exact bytes through an independent authority. Supply
that authority, the receipt, the authorized set identity and the set file
to `ShardArchive::reopen`. The authority must attest the complete strict
RDF result. A signature over a member or publication alone is insufficient.
The record starts with the [public reconstruction](../gts/README.md)
prefix. The strict extension contains ASCII `RDF12`, version byte 1,
the eight-byte big-endian set length, its 32-byte BLAKE3 digest, a
triple-term flag (0 or 1) and the distinct datatype IRIs in increasing
UTF-8 byte order, each terminated by a zero byte.

Reopening checks the exact file, resolves the datatype ranks and retains
core access only. Authorize currentness separately. Supply member ranges
as needed. Missing deciding blocks still prevent complete answers.

For Python and JavaScript, provide the approval as UTF-8 JSON bytes
from a trusted authority. The object contains `history`, `publication`,
`state`, `dataset`, `manifest` and `receipt_sha256` as lowercase hex
strings of 64 digits each. Supply `projection` as `visible` or `whole`.
The publication and manifest identify the set. The SHA-256 digest
covers the complete receipt including the strict extension. Never
derive the approval from untrusted download metadata. The encoded
input limit covers the set, receipt and approval together.

Call `ShardArchive::view_with_members` to reuse the local set and proof
while fetching every member through your resolver. Authorize the requested
publication for each operation. For HTTP, pass its pinned extent, strong
entity tag and conditional GET callback to `HttpSnapshot::bind`. The view
uses one transport budget across the local set and all member reads.
An unavailable member stays unavailable even when local bytes remain.

Call `gts::StrictShardProjection::certify` with the reconstructed native shard
set, its certificate, the selected P3 projection and a dictionary reader.
Certification checks strict RDF admission and requires the selected terms and
quad multiplicity to survive conversion exactly. The proof retains the binding
and literal datatype identities. The source fold can then be released.

Open a fresh `gts::ShardDatasetView` for each query with an immutable set
transport, a resolver for pinned member transports and `gts::ShardQueryLimits`.
Pass the view to `NativeSparqlEngine::query_fallible_view`. The result carries
the selected publication, cumulative physical and decoded traffic, and current
and peak charges for cache storage, materialized rows, term guards, retained
missing-data evidence and evaluator reservations. Native per-scan translation,
block and evidence scratch are outside this workspace counter. A withheld
deciding member yields an operational error identifying the missing partition.
If the remaining workspace cannot hold that evidence, the query reports a
capacity refusal.

For an indexed query, call `with_query_pages` on a fresh view. Supply
the same publication selection and the results of `certify_pages` for
the selected families. `ShardPageMode::Accelerator` uses optional pages.
`ShardPageMode::Required` verifies catalog discovery for each probe
class. A supported payload without a coverage certificate requires
a core scan. Missing deciding pages return their block identities
and distinguish capacity limits from withheld data. A view
opened without this call reads only the core. Inspect `evidence.pages`
for the first finding, descriptor work, negative probes and ordered
value candidates. Supplying a certified optional statistics page in
accelerator mode loads the frequent objects and characteristic sets
for join ordering. A characteristic set lists all predicates of a
subject in one graph. Withheld statistics leave the ordinary estimates
in place. Every candidate still requires the same source evidence.

Accelerator mode shares complete quad probes within one query. Each
input mapping retains its own results, including duplicate rows in
`VALUES`. An unbound position and a bound position use distinct probes.
Patterns with one shared subject can use the evaluator's ordered join
over two or more predicates. Dependent arms use the exact subject
from a cached probe or the selected members. A lookup in a wider
result shares a live batch or copies one subject from an idle batch. If the
cache cannot fit, the cursor keeps its own rows. Required workspace
can reclaim idle results. A query with a small row limit keeps ordinary
probes if the manifest cannot bound the entire arm within that limit.
The planner also keeps ordinary probes when the available workspace
cannot cover the estimated row buffers, cursors and bindings. A real
allocation failure during execution still stops the query.

Inspect `evidence.scans` alongside the transport counters. `started`
counts core quad scans and `rows` counts the rows they supplied before
SPARQL evaluation. `ordered` counts subject cursors including replays.
`reused` counts complete results served again without a new scan.
Value ranges and required descriptor checks always run independently.

The evaluator uses one graph at a time for a bound predicate path.
A path hit requires ordinary traversal. Domain checks cover bound
subjects and objects in the same graph. A direct conjunctive value
filter can select ordered object candidates and their lexical residuals.
The source supplies each quad, and the original expression decides the
filter before grouping, ordering or slicing.

## Selected GTS payloads

`import_gts_events_with_blobs` returns the native dataset and an explicitly
named set of archive payloads from a single read, so a consumer that needs a few
blob bodies no longer has to open the container a second time. Selectors name an
exact digest in the canonical `blake3:<hex>` spelling, or a final public `rep`
value — never an RDF predicate. Each selector must resolve to exactly one blob;
missing and ambiguous selections are terminal.

Retention is bounded by `GtsBlobLimits`, and the bounds are worth reading
precisely, because what they do *not* cover matters as much as what they do:

| bound | covers |
|---|---|
| `max_encoded_bytes` | one selected payload's on-wire bytes |
| `max_decoded_bytes` | one payload's decoded output, and every compression-chain intermediate |
| `max_total_decoded_bytes` | the sum retained across selected digests |
| `max_metadata_bytes` | one blob's CBOR public metadata |
| `max_frame_decoded_bytes` | one enclosing non-blob frame, which is how a `snapshot` reaches embedded blobs |

They do not bound the native RDF dataset, the input file, reader frame buffers,
or codec working memory.

A *payload* that exceeds one of the four payload bounds is refused, not fatal:
the import succeeds and the refusal is reported in
`GtsImportWithBlobs::refused`. `max_frame_decoded_bytes` is different, and
deliberately so — a refused frame loses RDF rows, so the dataset would no longer
be the one `import_gts_events` builds. Exceeding it fails the import with
`rdf-ir-gts-fold-diagnostic` rather than returning a silently truncated graph. A refused payload
still counts as a selection candidate, so a byte ceiling can never quietly
resolve an ambiguous selector by deleting one of the candidates. Naming a
refused payload fails with `rdf-ir-gts-blob-limit` describing the bound.

Two refusals are worth knowing about in advance. A payload refused before it
could be hashed has no identity, so it is matchable by representation but never
by digest. And selecting a blob the container declares as *external* — a
published digest with no payload field — returns `rdf-ir-gts-blob-external`:
its bytes live outside the file, so no inline read can produce them.

The envelope matches `import_gts_events` with one exception: a refused payload
appears as an opaque node with reason `over-budget` rather than a blob record,
because the digest that would identify it is only computable by performing the
decode the budget declined.

## License

Licensed under any one of the following, at your option:

- [MIT license](https://github.com/Blackcat-Informatics/purrdf/blob/main/LICENSE-MIT)
- [Apache License, Version 2.0](https://github.com/Blackcat-Informatics/purrdf/blob/main/LICENSE-APACHE)
- [Mulan Permissive Software License, Version 2 (MulanPSL-2.0)](https://github.com/Blackcat-Informatics/purrdf/blob/main/LICENSE-MULAN)
