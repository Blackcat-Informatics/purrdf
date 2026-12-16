<!--
SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
-->
<p align="center">
  <a href="https://blackcatinformatics.ca/purrdf/">
    <img src="./docs/purrdf-logo.svg" alt="PurRDF logo — a black cat holding an RDF triple" width="128" height="128">
  </a>
</p>

<h1 align="center">PurRDF</h1>

<p align="center">
  <em>RDF 1.2, reasoning, retrieval, and graph transport — one Rust engine, shared across languages.</em>
</p>

<p align="center">
  <strong>One RDF engine. One behavior. Every language.</strong>
</p>

<p align="center">
  <a href="https://github.com/Blackcat-Informatics/purrdf/actions/workflows/ci.yaml"><img src="https://github.com/Blackcat-Informatics/purrdf/actions/workflows/ci.yaml/badge.svg" alt="CI"></a>
  <a href="https://crates.io/crates/purrdf"><img src="https://img.shields.io/crates/v/purrdf.svg?label=crates.io" alt="crates.io"></a>
  <a href="https://pypi.org/project/purrdf/"><img src="https://img.shields.io/pypi/v/purrdf.svg?label=PyPI" alt="PyPI"></a>
  <a href="https://www.npmjs.com/package/@blackcatinformatics/purrdf"><img src="https://img.shields.io/npm/v/%40blackcatinformatics%2Fpurrdf.svg?label=npm" alt="npm"></a>
  <a href="https://doi.org/10.67342/pkg8gpp4no/v1"><img src="https://img.shields.io/badge/DOI-10.67342%2Fpkg8gpp4no%2Fv1-blue" alt="DOI: 10.67342/pkg8gpp4no/v1"></a>
  <a href="./LICENSING.md"><img src="https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0%20OR%20MulanPSL--2.0-blue.svg" alt="License: MIT OR Apache-2.0 OR MulanPSL-2.0"></a>
  <img src="https://img.shields.io/badge/MSRV-1.98-orange.svg" alt="MSRV 1.98">
  <a href="https://coderabbit.com"><img src="https://img.shields.io/coderabbit/prs/github/Blackcat-Informatics/purrdf?utm_source=oss&utm_medium=github&utm_campaign=Blackcat-Informatics%2Fpurrdf&labelColor=171717&color=FF570A&link=https%3A%2F%2Fcoderabbit.ai&label=CodeRabbit+Reviews"></a>
</p>

<p align="center">
  <a href="https://blackcat-informatics.github.io/purrdf/playground/"><img src="https://img.shields.io/badge/RDF--1.2%20playground-try%20it%20live-brightgreen" alt="Try the RDF-1.2 playground in your browser"></a>
</p>

<p align="center">
  English · <a href="./README_zh.md">简体中文</a> ·
  <a href="https://blackcat-informatics.github.io/purrdf/zh-Hans/">中文手册</a>
</p>

---

PurRDF is a Rust toolkit for building applications around knowledge graphs.
It brings RDF 1.2, SPARQL, validation, reasoning, text and vector retrieval,
document codecs, and graph transport into one engine. Python, JavaScript /
WebAssembly, and C call that engine rather than reimplementing it.

A graph can carry statements about statements, multilingual literals, named
graphs, provenance, and linked binary content. PurRDF keeps those distinctions
through querying, validation and the carriers that can represent them; a
projection that loses information returns a located loss ledger.

**Version 5.0 makes canonical form and content identity collision-resistant
and gives network operations one caller-supplied exchange.** The default
canonical form labels blank nodes by nested colour refinement and hashes the
resulting line sequence with BLAKE3. The 4.x algorithm stays callable as
`purrdf_core::rdfc12`, where every stored 4.x digest recomputes (the
[migration guide](./docs/MIGRATION-5.0.md) names the one IRI-spelling exception).
Identities of row sets are BLAKE3 over sorted row digests, and a dataset's
content identity is computed only when a caller asks for it. `SERVICE` and `LOAD`
share one `HttpExchange`. A GTS reader projects a triple term that states no
triple as a fresh blank node, loss entries record typed occurrences, and an
unsupported signature algorithm verifies as `Unverified`. The logic engines,
document carriers, certified geodesy and operational storage below keep their
explicit, inspectable contracts.

**PurRDF 5.1.0 adds [GTS v2 dataset transport](#gts-v2-graph-transport)** in
Rust, Python, JavaScript/WebAssembly, C, and the CLI. It also adds the
November 26 SHACL 1.2 draft profile and exposes bounded recursive SHACL
validation through more language surfaces. See the
[5.1.0 release notes](./docs/releases/5.1.0.md) for details. Registry badges
and install commands refer to the versions available from each registry. Read the
[5.0 migration guide](./docs/MIGRATION-5.0.md) when moving from 4.x; the
[4.0 migration guide](./docs/MIGRATION-4.0.md) covers 3.x.

**One RDF engine. One behavior. Every language.** The language surfaces expose
different portions of the toolkit, described below. Every published Rust crate
also builds for `wasm32-unknown-unknown`.

[Try the browser playground](https://blackcat-informatics.github.io/purrdf/playground/)
· [Read the book](https://blackcat-informatics.github.io/purrdf/)
· [Rust API](https://docs.rs/purrdf)
· [Migrating to 5.0](./docs/MIGRATION-5.0.md)
· [Earlier guide: migrating to 4.0](./docs/MIGRATION-4.0.md)

## What you can build

| Job | PurRDF provides |
| --- | --- |
| Carry RDF 1.2 through an application | Interned datasets, triple terms, reifiers, annotations, directional literals and named graphs; native text codecs, canonicalization, diff and isomorphism. |
| Query and change a graph | SPARQL 1.1/1.2 query and Update, prepared execution, property paths, host extensions, resource governors and explain receipts. |
| Validate and derive knowledge | SHACL 1.2, ShEx 2.1, JSON Schema, incremental Datalog, certified existential chase, goal-directed ground resolution, OWL-Direct and RIF-Core. |
| Retrieve across several signals | Exact fixed-point BM25, GeoSPARQL predicates, exact embedding kNN, deterministic HNSW, and reciprocal-rank fusion with per-producer evidence. |
| Make a document queryable | Ordered JSON, structural Markdown, lossless TOML 1.1 and original-byte MIME covers with explicit profiles and verified reconstruction. |
| Exchange graph data | GTS containers with binary payloads; canonical five-table Parquet; graph, tabular and research-object projections with loss records. |
| Read an immutable snapshot under a budget | Certified segmented storage, authenticated range reads, pinned terms, sparse caches and shared workspace admission through the ordinary dataset/evaluator seams. |

Start with the [`purrdf`](./crates/purrdf/) facade in Rust. It exposes the RDF
surface at the root and the other engines as modules. Applications supply their
own vocabularies, extension registrations, network transports and embedding
models. Standard RDF vocabulary terms are built in; application namespaces are
explicit configuration.

## Logic engines

PurRDF supports both materializing consequences and answering a particular
goal. The shared [`datalog`](./crates/datalog/src/lib.rs) module is available
through the facade, alongside [`entail`](./crates/entail/) and
[`shapes`](./crates/shapes/). Programs, selected limits and semantic laws
participate in content identities so a result identifies the contract it ran.

**One rule representation, several execution strategies.** DL-clauses express
atomic, conjunctive, existential, disjunctive and inconsistency heads. The
stratified semi-naive evaluator, restricted existential chase and OWL-Direct
tableau consume their supported fragments and refuse unsupported forms
explicitly. Triple and quad programs use the same native machinery. Guards,
native filters and ordered schedules carry SHACL and SPARQL rule expressions
through the shared evaluator.

**Prepare once; maintain across changes.** Demand queries compile a goal and
its rules into a reusable program. Signed insertions and retractions update a
retained model, including recursive support and stratified negation, while
preserving original dictionary identities. Paused maintenance retains its work;
answers and net membership deltas become available at a completed transaction
boundary. Hosts select logical ceilings and storage admission explicitly.
Unstated fact, join and term-arena ceilings impose no logical cap; physical
storage and counter limits still apply. Term-generating rules have their own
declared limits. Resource refusal never masquerades as a complete model.

**Admit existential programs before execution.** The restricted chase checks
constant-refined weak acyclicity and binds prepared execution to the original
program and its termination certificate. Conjunctive heads share their
existential witnesses. A failed admission names the unsupported form or
termination obligation; it does not claim that every refused program diverges.
See the [chase contract](./crates/datalog/src/chase.rs).

**Ask a goal and inspect its proof.** Native backward resolution works over a
shared compound-term DAG with order-sorted unification and tabled evaluation.
Owned ground answers retain their structural bindings, original RDF values and
checking evidence after the working arena is released. Truth probes distinguish
established true, false or well-founded undefined from an unevaluated atom or
incomplete search. A partial search may establish a positive proof; it cannot
establish falsity merely because an answer has not appeared. Independent proof
checking binds the proof to the source, program, sorts and original run contract.
This is the shipped ground answer contract; symbolic residual answers and
higher-order execution are outside it. See
[resolution](./crates/datalog/src/resolve_fol.rs) and
[proof checking](./crates/datalog/src/resolve_fol/proof.rs).

**Use established RDF reasoning regimes.** RDF, RDFS, OWL 2 RL and datatype
materialization, open-world OWL-Direct services and RIF-Core sit above the native
engines. SHACL inference rules use the same ordered rule substrate. Python, C,
JavaScript and the CLI expose selected reasoning operations; the compound-term
construction, maintenance and structural proof APIs described above are Rust
APIs. The [reasoning guide](./docs/book/src/entailment.md) describes each regime
and its completion boundaries.

## Query, reason and retrieve together

A Rust host can join graph patterns with text search, spatial relations and
embedding neighbours in the same SPARQL evaluator. Register each relation under
a predicate IRI supplied by the application:

```sparql
PREFIX ex:  <https://example.org/>
PREFIX geo: <http://www.opengis.net/ont/geosparql#>

SELECT ?doc ?score ?distance WHERE {
  ?doc ex:search ( "harbour dredging" ?score ?rank ?lang ?matched ) .
  ?doc ex:locatedIn ?feature .
  ?feature geo:sfWithin ex:PortDistrict .
  ?doc ex:nearest ( ex:doc-42 5 ?distance )
}
ORDER BY ?rank
```

This query assumes the host has registered the text, spatial and vector
relations and supplied the coordinate-system configuration. An unregistered
predicate remains an ordinary RDF pattern.

- **Text:** [`purrdf-text`](./crates/text/) indexes RDF literals, including the
  annotation layer, with Unicode normalization, case folding and segmentation.
  BM25 scores use exact fixed-point arithmetic. Ranked search and term-occurrence
  relations support phrase and proximity composition in SPARQL. The index is
  resident and built over a frozen dataset. The default preserves lexical spelling;
  callers can select English stemming. Stop-word dictionaries and a separate query
  dialect are outside its surface.
- **Geometry:** [`purrdf-geo`](./crates/geo/) implements GeoSPARQL 1.1 topological
  predicates over exact rational WKT/GeoJSON geometry. Its shared
  [`geographic kernel`](./crates/geo-kernel/) supplies certified ellipsoidal
  geodesy, explicit coordinate-operation chains, buffers, overlays, hierarchical
  cells/covers and spatial indexes. The standard profile interprets `CRS84` and
  GeoJSON as WGS 84 longitude/latitude; other references, units and transformations
  require explicit registration. Numerical proof and resource policies produce
  completed values or typed refusals. The [geographic profile](./docs/GEO-PROFILE.md)
  specifies operation laws, coordinate grids and host request interfaces.
- **Vectors:** [PURREMB](./docs/PURREMB.md) carries caller-produced embeddings,
  their coordinates and derivation identities. Exact kNN supports cosine,
  negative dot and squared Euclidean distance. [`purrdf-hnsw`](./crates/hnsw/)
  adds an approximate index with deterministic levels, build scheduling and
  payload bytes under its default arithmetic. Approximate candidates never
  certify that no nearer row exists. PurRDF writes and reads embedding artifacts;
  it does not run a model to generate the vectors.
- **Fusion:** [`purrdf-retrieval`](./crates/retrieval/) plans a typed request,
  compiles it to per-producer SPARQL, executes it and fuses the ranked streams.
  Exact fixed-point reciprocal-rank fusion carries plan, fusion-law and evidence
  identities, per-stratum provenance, index-generation attestations and declared
  search fidelity. Unserved request terms and incomplete producers remain
  visible in the result. Producers, strata and weights are caller-supplied.

Default distance arithmetic pins the accumulation order across native and WASM
paths. Explicit `Reassociated` arithmetic permits different last bits in exchange
for different code generation; HNSW artifacts bind that choice to their recorded
build and execution path. Approximation and arithmetic are separate contracts.
See [embedding kNN](./docs/design/purrdf-embedding-knn.md),
[HNSW's recall and build evidence](./crates/hnsw/README.md),
[retrieval composition](./docs/design/purrdf-retrieval-ladder.md), and
[SIMD and arithmetic contracts](./docs/design/purrdf-simd.md).

These ranked producer integrations are Rust APIs, also usable by a Rust host
compiled to WASM. The shipped Python and npm packages expose data-shaped
property functions and path witnesses; they do not expose the text, spatial or
vector producer registrations.

## Documents, carriers and storage

**Documents can be graphs of themselves.**
[`purrdf-markdown`](./crates/markdown/SPEC.md) projects a specified Markdown
dialect into headings, paragraphs and other structural units over verbatim byte
spans. [`purrdf-json`](./crates/json/SPEC.md) records ordered JSON occurrences
and their byte cover. Both require explicit profiles, bind identity to the
profile's law and source bytes, and reconstruct the source byte for byte.
The Markdown dialect is specified by the codec; it is not a CommonMark parser.

[`purrdf-toml`](./crates/toml/) preserves TOML 1.1 authoring occurrences and
verifies reconstructed bytes by reparsing. [`purrdf-mime`](./crates/mime/)
keeps RFC 5322/MIME source bytes, ordered headers, nested parts and typed defects
in an immutable analyzed document. Attachment decoding and strict RDF
reconstruction use that original document. Editing its source requires a new
analysis. [`purrdf-yaml`](./crates/yaml/) covers original YAML presentation,
including ordered occurrences, tags and aliases in its acyclic source profile;
this source carrier is separate from YAML-LD semantic processing.
[`purrdf-glob`](./crates/glob/) compiles Unicode patterns over explicit
literal or IRI lexical surfaces with deterministic work refusal.

**Conversions account for loss.** Native codecs cover Turtle, TriG,
N-Triples, N-Quads, RDF/XML, TriX, HexTuples, JSON-LD and YAML-LD. The JSON-LD
context lens compiles reusable offline contexts; it supplies expansion,
compaction, derived-prefix modes and native JSON-LD/YAML-LD framing, with
caller-provided offline context registries, explicit policies and limits.
It installs no network loader. Graph and research-object projections
include Neo4j CSV, openCypher, GraphML, CSVW, OBO Graphs, SKOS, DCAT, VoID,
RO-Crate, Croissant, DataCite and Frictionless. Supported reversible carriers
retain RDF 1.2 through an exact sideband; lossy views report what was lost.
Loss entries record typed occurrences, a `site`, a `subject` and ordered `detail`
members, and the runtime ledger JSON is schema version 2. See [projections](./docs/book/src/concepts/projections.md) and the
[generated loss matrix](./generated/transcode-loss-matrix.json).

**One canonical columnar projection.**
[`purrdf-columnar`](./crates/columnar/) supplies the native five-table v1
contract: `terms`, `quads`, `reifiers`, `annotations` and `blobs`. Python's
SQLite, DuckDB and Parquet exporters use its canonical IDs and schema, retaining
scoped blanks, quoted terms, directions, empty named graphs and verified blobs.
GTS's append-order inspection IDs remain a separate authority.

**Two immutable storage paths.** Eager pack snapshots provide a front-coded
dictionary, bitmap indexes and content verification. [`SegmentedSession`](./crates/rdf-core/STORAGE.md) reads a certified persistent
representation through a host range provider, authenticates admitted blocks,
and shares a live ledger between sparse caches, pins, evidence and operator
workspace. It preserves global IDs across sealing and reopening; persisted
handles identify the exact snapshot.

Resident datasets retain compact four-byte term IDs, sixteen-byte quad rows
and borrowed term access. Operational reads use typed failures and pinned guards
through the same `DatasetView` seam. A storage failure discards the operation's
result at its final checkpoint. Bounded query admission covers a plain
variable-projected `SELECT` over a basic graph pattern; unpriced operational
forms return a typed refusal. Construction, full certification, host buffers
and caller-owned outputs have separate memory obligations. The kernel performs
no filesystem or network I/O. See the [storage contract](./crates/rdf-core/STORAGE.md)
and [4.0 migration guide](./docs/MIGRATION-4.0.md) for the exact boundaries and
stored-artifact rebuild requirements. `SegmentedBuilder` writes segmented image
format version 9 (`PURRSEG9`) with indexes for reifier and annotation lookups.
Version 7 and 8 images still certify and open.

Rust's `explain_query_fallible_view` measures the operational view directly and
returns its explanation with final storage evidence. Its options and stop-signal
variants share the query admission rule; a storage failure discards the entire
explanation, and a stop alone appears in the explanation's governor evidence.

### GTS v2 graph transport

Graph Transport Substrate (GTS) is a binary container for RDF 1.2 datasets and
content-addressed payloads. PurRDF's dataset loaders accept GTS v1 and v2.
The v2 dataset writers emit one committed segment. The dataset APIs return
the visible RDF after applying suppression records. Use the Rust container
API when you need the full fold, reference records, blob declarations, or
read evidence rather than just the dataset.

| Surface | Read GTS v1 or v2 | Write GTS v2 |
| --- | --- | --- |
| Rust | `purrdf::gts::read_gts_dataset` | `purrdf::gts_write::write_gts_v2` |
| Python | `RdfDataset.from_gts()` | `RdfDataset.to_gts_v2()` |
| JavaScript / WebAssembly | `Dataset.fromGts()` | `dataset.toGtsV2()` |
| C | `purrdf_from_gts` | `purrdf_to_gts_v2` |
| CLI | `purrdf convert --from gts` | `purrdf convert --to gts` |

```sh
purrdf convert --to gts input.trig output.gts
purrdf convert --from gts --to trig --gts-safe-read output.gts restored.trig
```

Use `--gts-safe-read` to bound input from either generation in the CLI. Rust
callers can supply their own limits with `purrdf::gts::v2::read_with_limits`.
The existing C `purrdf_to_gts` entry point still writes v1. See the
[GTS guide](./docs/book/src/gts.md#generation-2-rdf-graph-transport) and the
[GTS v2 specification](https://github.com/Blackcat-Informatics/gmeow-gts/tree/main/docs/v2).

### GTS v1 container behavior

The [v1 format](https://github.com/Blackcat-Informatics/gmeow-gts/blob/main/docs/GTS-SPEC.md)
uses chained CBOR segments with a deterministic fold, binary payloads, and
COSE signing and encryption. The transport vectors are shared with the
[authoritative GTS project](https://github.com/Blackcat-Informatics/gmeow-gts).
`purrdf_gts::writer::StreamWriter` frames a log into a caller's sink one frame at
a time, byte-identical to `Writer`.

**GTS reads project what a document states.** A triple term with neither `tt` nor
`rf`, and a term that reaches itself, state no triple. Every public path (the fold
view, dataset and graph import, the streaming importers and the N-Quads export)
projects such a term as a fresh blank node, `_:unbound_triple_{id}`, that no
document can name. A `reifies` row whose reifier is a literal or a quoted triple
is dropped with a `PositionConstraint` diagnostic. A blob whose payload cannot be
a stream of its codec folds as an opaque node with `DamagedFrame`. Reading a file
into a dataset folds language tags to lower case and reports each as a
`language-tag-case-folded` loss. Python's fold view raises `ValueError` for a
damaged file.

**Signature outcomes distinguish what was checked.** A COSE_Sign1 whose protected
header is not deterministically encoded is `Invalid`. A signature whose declared
algorithm this engine does not implement verifies as `SigStatus::Unverified`;
`Invalid` remains for a signature that was checked and failed or is malformed.
A caller that requires a verified signature accepts only `SigStatus::Valid`.
The certify callers refuse an unsupported algorithm at parse. The 68 `sigalg-*`
vectors of the signed corpus state a protected-header grammar that version 1 of
the GTS specification does not contain, so they are outside the conformance
statement.

## Canonical form and identity

**Canonical output is the nested-refinement labelling.** The default entry points
in Rust, Python, WebAssembly, C and the CLI route to the labelling
`nested-refinement-labelling` version 1. A search runs only on a cell that
refinement cannot split, a finite search bound is a typed `limit` refusal, and a
triple term nested in another lowers to one term node, so the lowered set grows
linearly with nesting. The canonical document is the canonical line sequence
spelled as N-Quads 1.2 with decimal blank-node labels (`_:0`, `_:1`); the
canonical digest is its 32-byte BLAKE3 digest and moves for every dataset. The
5.0 document writes U+FFFE and U+FFFF as `\uFFFE` and `\uFFFF`, as section 3 of
RDF 1.2 N-Quads requires. See
[canonical labelling of blank nodes](./docs/design/purrdf-canonical-labelling.md).

**The 4.x algorithm stays callable.** RDFC-1.0 remains a named entry point and the
W3C suite passes unchanged. The 4.x algorithm lives under `purrdf_core::rdfc12`
(also `purrdf_rdf::rdfc12`, profile version 3) as the read-side recompute of
stored digests. It writes U+FFFE and U+FFFF raw, as 4.0.2 did, so every stored
4.x digest recomputes; the one exception is an IRI holding U+007F or U+0080 to
U+009F that a caller's own `DatasetView` supplies. No writer records a 4.x digest
in a new artifact: PACK and PURREMB write format 2, GTS compaction certificates
carry `refold_canon`, and the readers accept both generations. See the
[profile](./docs/RDF12-CANON-PROFILE.md) and the
[migration guide](./docs/MIGRATION-5.0.md#stored-digests).

**Row-set identities are BLAKE3 over sorted row digests.** Content identities,
execution receipts, `SourceVersion::content_fingerprint`, text index source
fingerprints and generations, and surface generations no longer use an additive
sum that a party choosing rows can make collide. Values recorded by 4.x stop
matching and are recomputed from the data. `Multiset256::fingerprint` is
`accounting_check`, `GeoIndex::source_fingerprint` is a 32-byte digest, and
`TextIndex::with_delta` refuses a removal of a row the index does not hold
(`TextDeltaError::UnheldRemoval`).

**A content identity is computed on request.** No freeze, view construction or
query computes one; `ContentIdentified::content_identity` does, so the first
governed query on a fresh dataset does not hash every row. A host binds a query
receipt to a dataset's content with `query --content-identity` in the CLI,
`QuadStore.bind_execution_receipt` in Python, `Dataset#bindExecutionReceipt` in
WebAssembly, `purrdf_execution_receipt_bind` in C, and
`purrdf_validate::query::bind_execution_receipt(receipt, &view)` in Rust, which
takes a view that implements `ContentIdentified`. Host receipts carry
`runIdentity` and `readsFocusGraph`.

**Guards refuse instead of switching off.** An unreadable stack floor refuses
through `purrdf_stack::try_remaining` and `FloorError` rather than disabling the
guard. A `wasm32-unknown-unknown` module that links the evaluator without
`purrdf-wasm` installs a host clock and entropy source or supplies the query time
and seed, or the request is refused with `EvalError::HostSourceMissing`.
`Iri::normalize` keeps an encoded dot segment (`a/%2e/b`) and lower-cases a host
letter that percent-decoding exposes. `InferOptions::with_never_derive_declarations`
refuses an SRL rule that derives a protected predicate.

## Validation, reasoning and accountable execution

SHACL 1.2 covers Core, SPARQL Extensions, Node Expressions, Inference Rules
and SPARQL 1.2 RL, with SHACL-AF spellings mapped to the shared representation.
Reports are RDF datasets. ShEx 2.1 supplies ShExC/ShExJ schemas and validation,
including imports and semantic actions. Imports resolve from explicit host
registries. The Rust schema compiler also projects shapes into JSON Schema,
OpenAPI, Pydantic, LinkML, TypeScript and GraphQL, with coverage and loss reports;
those schema lanes are Rust-only.

Native [`JSON Schema`](./crates/jsonschema/) evaluates drafts 2020-12,
2019-09 and 07 with exact decimal numbers, dynamic/recursive references and
ECMA-262 patterns. Callers supply meta-schemas, resource registries and reference
policies. Resource exhaustion is a typed evaluation error, distinct from an
invalid instance. ShEx likewise distinguishes matcher refusal from a completed
validation result.

The entailment engine implements **all 78 OWL 2 RL rules** and all 18 RDF + RDFS
patterns. That is rule-table coverage, distinct from entailment conformance:
on the vendored W3C corpus the chase scores **27 of 27 positive and 23 of 23
negative**, the latter recording that no unsoundness was found. The additional
`ext-eq-diff-sym` rule is disclosed in reasoning reports and excluded from those
rule counts. OWL-Direct supplies an open-world SHOIQ(D) tableau and reasoning
services with certificates; a capped search returns `unknown`. RIF-Core and
entailment-aware SPARQL run alongside the materialization regimes. See
[the rule inventory](./docs/book/src/entailment-rules.md) and
[reasoning services](./docs/book/src/entailment.md).

Query governors bound execution and return evidence about a trip, including
which rows can be certified under non-monotone operators. Governed Update
commits entirely or not at all. Prepared execution and scoped callbacks reuse
the same evaluator. The charge schedule and the frozen 57-case governor corpus
are published in the [governor profile](./docs/SPARQL-GOVERNOR-PROFILE.md).
Structured diagnostics preserve stable codes and readable English, with named
parameters and exact logical anchors in JSON, SARIF and the C diagnostic record.

## Quickstart

PurRDF's first-party code is available under `MIT OR Apache-2.0 OR MulanPSL-2.0`.
See the [licensing guide](./LICENSING.md) for details.

### Rust

```sh
cargo add purrdf
```

The install command selects a published [PurRDF release](https://crates.io/crates/purrdf).
Cargo records the selected version in `Cargo.lock`.

```rust
use purrdf::{parse_dataset, serialize_dataset, SerializeGraph};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let source = r#"
        @prefix ex: <https://example.org/> .
        ex:alice ex:knows ex:bob .
    "#;
    let dataset = parse_dataset(source.as_bytes(), "text/turtle", None)?;
    assert_eq!(dataset.quad_count(), 1);
    let turtle = serialize_dataset(&dataset, "text/turtle", SerializeGraph::Dataset)?;
    let restored = parse_dataset(&turtle, "text/turtle", None)?;
    assert_eq!(restored.quad_count(), 1);
    Ok(())
}
```

Use the facade's `sparql`, `shapes`, `shex`, `datalog`, `entail`, `retrieval`,
`geo`, `columnar`, `json`, `yaml`, `toml`, `mime` and `markdown` modules as your
application grows.
[More Rust examples](./docs/book/src/getting-started/rust.md).

#### Track development

To build against current repository source, add the Git dependency.

```sh
cargo add purrdf --git https://github.com/Blackcat-Informatics/purrdf.git
```

### Python

```sh
pip install purrdf
```

```python
import purrdf

quads = purrdf.parse(
    '<https://example.org/alice> <https://example.org/name> "Alice" .',
    purrdf.RdfFormat.TURTLE,
)
print(quads)
```

Python 3.13+ wheels carry the native extension. `Store` exposes SPARQL and
Update; `shapes`, `shex` and `entail` expose validation and reasoning. Dataset
and GTS columnar export use the native projection.
[Python guide](./bindings/python/README.md).

An explicit compatibility layer is available at `purrdf.compat.rdflib`.
For applications that need the top-level `rdflib` import name:

```sh
pip install 'purrdf[rdflib]'
```

This installs the separate `purrdf-rdflib` distribution with a matching version.
Its `rdflib` package and genuine rdflib cannot share one environment; keep real
rdflib environments separate and omit the shadow extra there.

### JavaScript / WebAssembly

```sh
npm install @blackcatinformatics/purrdf
```

```javascript
import { ready, DataFactory, Dataset } from "@blackcatinformatics/purrdf";

await ready();
const f = new DataFactory();
const dataset = new Dataset();
dataset.add(f.quad(
  f.namedNode("https://example.org/alice"),
  f.namedNode("https://example.org/greeting"),
  f.directionalLiteral("مرحبا", "ar", "rtl"),
));
const restored = Dataset.parse(dataset.serialize("nquads"), "nquads");
console.log(restored.size, dataset.id.toString());
```

The RDF/JS-shaped API also exposes SPARQL, SHACL, reasoning, projections and
static RDF 1.2 SVG visualization. Asynchronous queries can use host-provided
`SERVICE` / `LOAD` resolvers through JSPI. Dataset identities and
generations are `bigint`; use decimal strings in JSON.
[JavaScript guide](./crates/rdf-wasm/js/README.md).

### C and CLI

[`libpurrdf`](./crates/rdf-capi/) exposes parse, serialize, iteration, mutation,
SPARQL, validation, reasoning and GTS through a panic-safe C ABI. `make capi-bundle`
builds the library directly with Cargo and prepares a relocatable
header/library distribution with recipient notices. The committed
[`purrdf.h`](./crates/rdf-capi/include/purrdf.h) is checked against generated output.

The [CLI](./crates/cli/) provides `convert`, `query`, `update`, `reason`,
`entails`, `consistency`, `validate`, `shex`, `describe`, `project`, `lift` and
`pack verify`. Build it from this repository; the CLI crate is not published
on crates.io. See [CLI usage](./crates/cli/README.md).

Every parsing surface accepts an explicit document base for relative IRIs.
An unresolved relative IRI is diagnosed when no explicit or in-document base
is available.
Network access is host-supplied: `SERVICE` and `LOAD` share one caller-supplied
`HttpExchange`, and `HttpGraphResolver` authorizes and admits every redirect hop
it follows when the host returns each redirect to it. Synchronous shipped
surfaces install no federation resolver, and the core ships no HTTP client.

## Crate map

| Crate | Role |
| --- | --- |
| [`purrdf`](./crates/purrdf/) | Start here: the umbrella facade. |
| [`purrdf-rdf`](./crates/rdf/) | Native RDF codecs, GTS adapters, projections and canonicalization. |
| [`purrdf-core`](./crates/rdf-core/) | Interned IR, read sessions, segmented storage, diagnostics, provenance, pack and PURREMB. |
| [`purrdf-sparql-algebra`](./crates/sparql-algebra/) | SPARQL parsing and algebra. |
| [`purrdf-sparql-eval`](./crates/sparql-eval/) | Query/Update evaluation, governors and extension seams. |
| [`purrdf-sparql-results`](./crates/sparql-results/) | Results JSON, XML, CSV and TSV. |
| [`purrdf-shapes`](./crates/shapes/) | SHACL validation/rules and schema compilation. |
| [`purrdf-shex`](./crates/shex/) | ShEx schemas and validation. |
| [`purrdf-datalog`](./crates/datalog/) | Semi-naive evaluation, incremental maintenance, prepared demand, existential chase and ground resolution. |
| [`purrdf-entail`](./crates/entail/) | Materialization, OWL-Direct and RIF-Core. |
| [`purrdf-text`](./crates/text/) | Exact fixed-point full-text search. |
| [`purrdf-geo`](./crates/geo/) | Exact GeoSPARQL geometry and relations. |
| [`purrdf-geo-kernel`](./crates/geo-kernel/) | Deterministic geometry, geodesy and spatial indexes shared by PurRDF hosts. |
| [`purrdf-hnsw`](./crates/hnsw/) | Deterministic approximate nearest-neighbour indexes. |
| [`purrdf-retrieval`](./crates/retrieval/) | Typed planning, execution and ranked fusion with evidence. |
| [`purrdf-columnar`](./crates/columnar/) | Canonical five-table Parquet codec. |
| [`purrdf-gts`](./crates/gts/) | Container, fold, verification and cryptography. |
| [`purrdf-markdown`](./crates/markdown/) | Structural Markdown codec. |
| [`purrdf-json`](./crates/json/) | Ordered JSON byte-cover codec. |
| [`purrdf-toml`](./crates/toml/) | Lossless TOML 1.1 model and verified RDF byte-cover codec. |
| [`purrdf-mime`](./crates/mime/) | Lossless original-byte MIME codec with ordered occurrences and shared cover verification. |
| [`purrdf-org`](./crates/org/) | Org notebooks with verified byte coverage, graph authoring and typed edits. |
| [`purrdf-glob`](./crates/glob/) | Compiled Unicode glob matching with explicit surfaces and metered execution. |
| [`purrdf-jsonschema`](./crates/jsonschema/) | Native JSON Schema drafts 2020-12, 2019-09 and 07. |
| [`purrdf-slice`](./crates/slice/) | Slice catalogs, artifact ownership and dependencies. |
| [`purrdf-validate`](./crates/validate/) | Shared validation, governor and diagnostic host boundary. |
| [`purrdf-iri`](./crates/iri/) | IRI/URI, language tags, base resolution and standard vocabularies. |
| [`purrdf-xsd`](./crates/xsd/) | XSD value spaces, exact numbers and temporal arithmetic. |
| [`purrdf-cdt`](./crates/cdt/) | SPARQL composite datatypes and their function library. |
| [`purrdf-events`](./crates/rdf-events/) | Ingestion protocol and the shared RDF 1.2 text-direction type. |
| [`purrdf-lex`](./crates/lex/) | Shared terminals, Unicode and JSON/YAML/CBOR/XML codecs. |
| [`purrdf-hash`](./crates/hash/) | Zero-dependency hashes and shared identity kernels. |
| [`purrdf-model`](./crates/model/) | Standalone typed mappings and codec interfaces. |
| [`purrdf-model-derive`](./crates/model-derive/) | Compiler-host derive for typed application mappings. |
| [`purrdf-deflate`](./crates/deflate/) | Native deterministic DEFLATE/gzip. |
| [`purrdf-zstd`](./crates/zstd/) | Native Zstandard frames and deterministic FastCOVER dictionary training. |
| [`purrdf-yaml`](./crates/yaml/) | Lossless YAML document model and RDF cover. |
| [`purrdf-ed25519`](./crates/ed25519/) | Ed25519 signing and strict verification. |
| [`purrdf-aes`](./crates/aes/) | AES-256-GCM and AES-256-GCM-SIV authenticated encryption. |
| [`purrdf-stack`](./crates/stack/) | Native/WASM stack admission. |
| [`purrdf-par`](./crates/par/) | Structured parallelism: pool, chunk plans, join and ordered sort. |
| [`purrdf-wasm`](./crates/rdf-wasm/) | Engine and ESM bindings for JavaScript. |
| [`purrdf-testkit`](./crates/testkit/) | Published development library: goldens, properties and benchmark harness. |
| [`purrdf-alloc-probe`](./crates/alloc-probe/) | Published development library: allocation measurement. |
| [`purrdf-conformance-kit`](./crates/conformance-kit/) | Published development library: conformance grading. |

The [Rust release order](docs/RELEASE.md#trusted-publisher-setup) lists
the crates for crates.io. The C ABI, CLI, Python extension,
conformance harnesses and benchmark tools live in the same workspace but are not
published as Cargo packages. Shared first-party lexical,
codec, hashing and signature foundations reduce the external dependency surface;
each shared job has one enforced home. There are no semantic Cargo features,
so an install-time feature selection cannot change the carrier's behavior.

## Evidence and performance

The [conformance scoreboard](./docs/CONFORMANCE.md) distinguishes official
suites, first-party corpora, approved divergences and untested boundaries.
SPARQL evaluation has **1393 passing**, 0 ledgered.
SHACL has **129/129 passing** on the vendored W3C SHACL 1.0 test suite, zero ledgered,
and **801/801 passing** on the vendored W3C SHACL 1.2 test suite.
That score combines 592 approved SHACL cases and 209 SPARQL Rules cases
under its independent Working Draft. The SHACL EARL covers the 592 approved
SHACL cases. The harness reports 13 proposed cases separately.

The following measurements cover the named corpora. They do not assert that
every possible input or every language surface has been exercised:

| Engine | Suite | Result |
| --- | --- | --- |
| ShEx 2.1 validation | shexTest v2.1.0 (`vectors/shexTest/`) | **1,105 / 1,105** attempted, 0 xfail |
| ShEx schemas / negative syntax / structure | shexTest v2.1.0 | **425/425 · 99/99 · 14/14** |
| SHACL | W3C data-shapes (`vectors/shacl/`) | **129 / 129** pass · 0 ledgered |
| SHACL 1.2 | W3C `shacl12-test-suite` (`vectors/shacl12/`) | **801 / 801** pass · 0 ledgered expected failures, 0 spec-contradicted; 1 unlisted vendored file graded apart |
| SHACL (first-party frozen corpus) | `crates/shapes/corpus/` | **73 / 73** |
| SHACL Rules | DASH + first-party (`vectors/shacl/af/rules/`) | **20 / 20** |
| Syntax codecs | W3C rdf-tests round-trip | **264 / 264** |
| JSON-LD 1.1 context lens | W3C JSON-LD 1.1 REC toRDF + compaction (`crates/rdf/tests/fixtures/jsonld-w3c-rec/`) | **73 / 73** applicable toRDF · **13 / 13** exact compaction |
| SPARQL 1.0/1.1/1.2 | full W3C `sparql10` (data-r2) + `sparql11` + `sparql12` + first-party, via `purrdf-sparql-conformance` | **1393** pass · 0 ledgered |
| SPARQL CDT (SEP-0009) | vendored `awslabs/SPARQL-CDTs` (`vectors/sparql-cdt/`) | **658 / 658**, 0 ledgered — see the lexical-space divergence in [`docs/CONFORMANCE.md`](./docs/CONFORMANCE.md) |
| SPARQL execution governors | first-party frozen corpus (`vectors/sparql-governors/`) | **57 / 57**, 0 ledgered |
| Entailment (SPARQL regimes) | W3C `sparql11` `entailment/` group | **70 / 70**, 0 ledgered |
| Entailment (OWL 2 DL consistency) | vendored W3C OWL 2 suite | **262 / 262** agreeing, 0 ledgered, 0 unledgered |
| Entailment (OWL 2 RL, W3C entailment tests) | vendored W3C OWL 2 entailment suite | **50 / 50** agreeing, 0 ledgered, 0 unledgered — negative lane **23 / 23** (no unsoundness), positive lane **27 / 27** |
| RDFC-1.0 | W3C canonicalization fixtures | **65** vectors (64 eval + 1 negative), green |
| RDF 1.2 canonicalization profile (`purrdf-rdfc12` version 3) | first-party vectors (`vectors/rdf12-canon/`) | **14 / 14** |
| GTS | frozen cross-language vectors (`vectors/`) | **38 / 39** fold byte-exactly into their committed expectation. One vector differs only in anonymous blank-node spelling and is checked for RDF isomorphism. The signed corpus is graded separately. |

Performance evidence is workload- and host-specific. The benchmark harness
records distributions and allocation evidence; `make bench` runs the native
microbenchmarks. Scale-corpus, LUBM and WatDiv comparison lanes are report-only
and need their documented inputs. Comparative runs need controlled machine
conditions, matched builds and preserved raw samples. Browser memory caps,
reader ledgers and physical-device limits establish different facts.
See [benchmark methodology](./docs/BENCHMARKS.md).

## Direction

PurRDF is growing into a foundation for applications that combine graph
reasoning, retrieval and document data across deployment sizes. The next gains
should make those capabilities easier to compose and carry into more workflows,
while keeping identities, resource limits and evidence explicit. The public
contracts and the implemented surfaces above are the basis for that growth.

## Documentation and development

- [The PurRDF Book](https://blackcat-informatics.github.io/purrdf/): language
  guides, concepts and engine contracts; also in
  [Simplified Chinese](https://blackcat-informatics.github.io/purrdf/zh-Hans/).
- [Browser playground](https://blackcat-informatics.github.io/purrdf/playground/):
  parse, query, validate, serialize and compare graphs locally in the browser.
- [Migration to 5.0](./docs/MIGRATION-5.0.md), [migration to 4.0](./docs/MIGRATION-4.0.md), [migration to 3.0](./docs/MIGRATION-3.0.md) and [changelog](./CHANGELOG.md).
- [GTS](https://github.com/Blackcat-Informatics/gmeow-gts/blob/main/docs/GTS-SPEC.md), [PURREMB](./docs/PURREMB.md),
  [RDF 1.2 canonicalization](./docs/RDF12-CANON-PROFILE.md),
  [canonical labelling of blank nodes](./docs/design/purrdf-canonical-labelling.md),
  [storage contracts](./crates/rdf-core/STORAGE.md) and
  [release process](./docs/RELEASE.md).
- [Shared job homes](./docs/SHARED-JOB-HOMES.md) lists the owner and entry
  points for each job in the helper ledger.

```sh
make metadata      # regenerate and verify projections and license bundles
make check         # formatting, clippy, build, tests and hygiene
make test-integration FIRST=purrdf-hnsw  # prioritize HNSW across all seven integration groups
make bench         # report-only microbenchmarks
make scale-corpus  # deterministic corpus generation
make lubm          # comparison lane; native Rust generator, pinned external ontology/queries
make watdiv        # comparison lane; frozen network dataset
```

For earlier local feedback, set `FIRST` to one or more space-separated workspace
package names. The integration groups with the most targets in those packages
run first, with consumer targets breaking ties. The library, documentation,
C ABI smoke and host gates remain separate.

Consumers need stable Rust **1.98** or newer. Contributors use the nightly
analysis toolchain declared in `rust-toolchain.toml`; the source uses no
nightly-only features. CI separately enforces the stable MSRV and builds every
published crate for WASM. Release artifacts use stable Rust.

The Cargo suite, Python distributions and npm package share one coordinated
version and follow semantic versioning. The C ABI is separately versioned;
its version is **0.22.0**, with signature checks and `purrdf_abi_version` at runtime.
See [contributing](./CONTRIBUTING.md) for the verified commit workflow.

PurRDF is developed by Blackcat Informatics® Inc. and is the library backbone
of [GMEOW](https://github.com/Blackcat-Informatics/gmeow-ontology).
[Extraction history and provenance](./PROVENANCE.md) record its relationship
to the [GTS project](https://github.com/Blackcat-Informatics/gmeow-gts).

## License

First-party code is offered under [MIT](./LICENSE-MIT),
[Apache License 2.0](./LICENSE-APACHE), or [MulanPSL-2.0](./LICENSE-MULAN),
at your option. Separately licensed documentation and third-party material
retain their own terms. Actual distribution archives include applicable full
texts, recipient notices and provenance inventories.
[Licensing guidance](./LICENSING.md) explains the scope and
[提供中文说明](./docs/LICENSING.zh-Hans.md).

If you use PurRDF in research, please cite [CITATION.cff](./CITATION.cff).
