<!--
SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
SPDX-License-Identifier: CC-BY-4.0
-->

# Getting Started: Rust

The single dependency a Rust downstream needs is the umbrella
[`purrdf`](https://crates.io/crates/purrdf) crate. It re-exports the RDF 1.2
implementation surface at its root and carries every other published crate
under a stable module (`purrdf::sparql`, `purrdf::shapes`, `purrdf::shex`,
`purrdf::gts`, `purrdf::entail`, `purrdf::validate`, `purrdf::slice`,
`purrdf::iri`, `purrdf::xsd`, `purrdf::events`) — anything a consumer
legitimately imports is reachable from `purrdf` alone, never by reaching into
a sub-crate.

```sh
cargo add purrdf
```

This example uses the published [PurRDF 5.0.1](https://crates.io/crates/purrdf/5.0.1).
The install command may select a newer release. Cargo records the selected
version in `Cargo.lock`.

PurRDF 5.x builds with stable Rust **1.98** or newer. Version 6 and the current
source need stable **1.101** or newer. By policy the code uses zero nightly
(unstable) features. The repository's own toolchain floats on nightly for its
sharper lints; see
[Versioning & Releases](../project/releases.md).

## Build, freeze, serialize, parse

```rust,ignore
use purrdf::{parse_dataset, serialize_dataset, RdfDatasetBuilder, RdfLiteral, SerializeGraph};

// Build a dataset in interned TermId space.
let mut b = RdfDatasetBuilder::new();
let alice = b.intern_iri("https://example.org/alice").unwrap();
let knows = b.intern_iri("http://xmlns.com/foaf/0.1/knows").unwrap();
let bob = b.intern_iri("https://example.org/bob").unwrap();
let name = b.intern_iri("http://xmlns.com/foaf/0.1/name").unwrap();
let hi = b.intern_literal(RdfLiteral::simple("Alice")).unwrap();
b.push_quad(alice, knows, bob, None).unwrap();
b.push_quad(alice, name, hi, None).unwrap();
let ds = b.freeze().expect("freeze");

// Serialize to any native codec and parse back, losslessly.
let ttl = serialize_dataset(&ds, "text/turtle", SerializeGraph::Dataset).unwrap();
let back = parse_dataset(&ttl, "text/turtle", None).unwrap();
assert_eq!(back.quad_count(), 2);
```

The builder→freeze split is the heart of the API: you intern terms and push
quads on a mutable `RdfDatasetBuilder`, then `freeze()` into an immutable,
indexed `RdfDataset` that every engine (SPARQL, SHACL, ShEx, entailment)
evaluates over. Interning and insertion return typed storage failures;
propagate those errors in application code rather than ignoring them.
See [The Interned Dataset IR](../concepts/interned-dataset.md).

## Parsing text directly

```rust,ignore
let turtle = r#"
    @prefix ex: <https://example.org/> .
    ex:cat ex:says "meow" .
"#;
let dataset = purrdf::parse_dataset(turtle.as_bytes(), "text/turtle", None)
    .expect("valid Turtle");
assert_eq!(dataset.quad_count(), 1);
```

Malformed input is a typed `RdfDiagnostic` with a source location where the
codec can provide one — never a silent partial parse.

## Reaching the other engines

Every engine hangs off the same facade. For example, the IRI layer, which has
no third-party dependency, and the ShEx schema layer:

```rust,ignore
let iri = purrdf::iri::parse("https://example.org/cat").expect("valid IRI");
assert_eq!(iri.as_str(), "https://example.org/cat");

let schema = purrdf::shex::parse_shexc(
    "PREFIX ex: <https://example.org/>\nex:Cat { ex:says . }",
    None,
).expect("valid ShExC");
```

## When to depend on a sub-crate instead

Most applications should stop at `purrdf`. The sub-crates
(`purrdf-core`, `purrdf-rdf`, `purrdf-columnar`, `purrdf-sparql-algebra`,
`purrdf-sparql-eval`, `purrdf-sparql-results`, `purrdf-cdt`, `purrdf-shapes`,
`purrdf-jsonschema`, `purrdf-shex`, `purrdf-gts`, `purrdf-datalog`,
`purrdf-entail`, `purrdf-geo`, `purrdf-text`, `purrdf-validate`, `purrdf-slice`,
`purrdf-iri`, `purrdf-lex`, `purrdf-xsd`, `purrdf-events`, `purrdf-hash`, `purrdf-wasm`) exist for
consumers that want exactly one engine — for example, a tool that only needs
IRI parsing can depend on `purrdf-iri` alone, whose dependencies are the
first-party lexical layer `purrdf-lex` and `thin-rust-error`. The crate
map is in the
[repository README](https://github.com/Blackcat-Informatics/purrdf#crate-map).

Every release crate builds cleanly for `wasm32-unknown-unknown`, so the same
Rust code paths work in native and wasm hosts.

## Track development

To build against current repository source, add the Git dependency.

```sh
cargo add purrdf --git https://github.com/Blackcat-Informatics/purrdf.git
```

## Next steps

- [The Interned Dataset IR](../concepts/interned-dataset.md) — how the IR works
  and why it is fast.
- [Graph, Tabular & Research-Object Projections](../concepts/projections.md) — deterministic LPG,
  CSVW, OBO Graphs, SKOS, and research-object carriers through the umbrella crate.
- [SPARQL: Querying](../sparql/querying.md) — running queries over a frozen
  dataset.
- [docs.rs/purrdf](https://docs.rs/purrdf) — the full API reference.
