<!--
SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
SPDX-License-Identifier: CC-BY-4.0
-->

# Summary

[Introduction](introduction.md)

# Getting Started

- [Rust](getting-started/rust.md)
- [Python](getting-started/python.md)
  - [Python API guide](reference/python-api.md)
  - [Python API signatures](reference/python-api-signatures.md)
- [JavaScript / WebAssembly](getting-started/javascript.md)
- [C](getting-started/c.md)

# Concepts

- [The Interned Dataset IR](concepts/interned-dataset.md)
- [RDF 1.2 Features](concepts/rdf12.md)
- [RDF 1.2 Visualization](concepts/visualization.md)
- [Graph, Tabular & Research-Object Projections](concepts/projections.md)
- [Codecs & Determinism](concepts/codecs.md)
- [Base IRIs & Relative References](concepts/base-iris.md)
- [JSON-LD Contexts & Compaction](concepts/jsonld.md)
- [Canonicalization & Diff](concepts/canonicalization.md)

# SPARQL

- [Querying](sparql/querying.md)
- [Result Formats](sparql/results.md)
- [Full-Text Search](sparql/full-text.md)
- [GeoSPARQL](sparql/geosparql.md)
- [Embedding Nearest Neighbours](sparql/embedding-knn.md)

# Validation

- [SHACL](validation/shacl.md)
  - [Prepared Shapes Products](validation/shapes-products.md)
- [ShEx](validation/shex.md)

# Reasoning & Transport

- [Entailment](entailment.md)
  - [Entailment Rule Inventory](entailment-rules.md)
- [Datalog: the Fixpoint Engine](datalog.md)
- [GTS Graph Transport](gts.md)
- [Slices, Mappings & Provenance](slices.md)

# Interop

- [rdflib Compatibility](interop/rdflib.md)
- [RDF/JS in JavaScript](interop/rdfjs.md)

# Project

- [Design Rules & Invariants](project/design-rules.md)
- [Conformance & Testing](project/conformance.md)
- [Performance](project/performance.md)
- [Versioning & Releases](project/releases.md)
- [Diagnostic Code Reference](project/diagnostic-codes.md)

# Guides

- [Using PurRDF](guides/usage.md)
- [Optimizing PurRDF](guides/optimization.md)
  - [purrdf-aes](guides/crates/aes.md)
  - [purrdf-alloc-probe](guides/crates/alloc-probe.md)
  - [purrdf-args](guides/crates/args.md)
  - [purrdf-bench](guides/crates/bench.md)
  - [purrdf-cdt](guides/crates/cdt.md)
  - [purrdf-capnp](guides/crates/capnp.md)
  - [purrdf-cli](guides/crates/cli.md)
  - [purrdf-columnar](guides/crates/columnar.md)
  - [purrdf-conformance-kit](guides/crates/conformance-kit.md)
  - [purrdf-datalog](guides/crates/datalog.md)
  - [purrdf-deflate](guides/crates/deflate.md)
  - [purrdf-ed25519](guides/crates/ed25519.md)
  - [purrdf-entail](guides/crates/entail.md)
  - [purrdf-envelope-probe](guides/crates/envelope-probe.md)
  - [purrdf-geo](guides/crates/geo.md)
  - [purrdf-geo-kernel](guides/crates/geo-kernel.md)
  - [purrdf-glob](guides/crates/glob.md)
  - [purrdf-gts](guides/crates/gts.md)
  - [purrdf-hash](guides/crates/hash.md)
  - [purrdf-hash-conformance](guides/crates/hash-conformance.md)
  - [helper-census](guides/crates/helper-census.md)
  - [purrdf-hnsw](guides/crates/hnsw.md)
  - [purrdf-iri](guides/crates/iri.md)
  - [purrdf-json](guides/crates/json.md)
  - [purrdf-jsonschema](guides/crates/jsonschema.md)
  - [purrdf-lex](guides/crates/lex.md)
  - [purrdf-regex](guides/crates/regex.md)
  - [purrdf-markdown](guides/crates/markdown.md)
  - [purrdf-mime](guides/crates/mime.md)
  - [purrdf-org](guides/crates/org.md)
  - [purrdf-model](guides/crates/model.md)
  - [purrdf-model-derive](guides/crates/model-derive.md)
  - [purrdf-par](guides/crates/par.md)
  - [`purrdf`](guides/crates/purrdf.md)
  - [purrdf-rdf](guides/crates/rdf.md)
  - [purrdf-capi](guides/crates/rdf-capi.md)
  - [purrdf-core](guides/crates/rdf-core.md)
  - [purrdf-events](guides/crates/rdf-events.md)
  - [purrdf-wasm](guides/crates/rdf-wasm.md)
  - [purrdf-retrieval](guides/crates/retrieval.md)
  - [purrdf-shacl-conformance](guides/crates/shacl-conformance.md)
  - [purrdf-shapes](guides/crates/shapes.md)
  - [purrdf-shex](guides/crates/shex.md)
  - [purrdf-slice](guides/crates/slice.md)
  - [purrdf-sparql-algebra](guides/crates/sparql-algebra.md)
  - [purrdf-sparql-conformance](guides/crates/sparql-conformance.md)
  - [purrdf-sparql-eval](guides/crates/sparql-eval.md)
  - [purrdf-sparql-results](guides/crates/sparql-results.md)
  - [purrdf-stack](guides/crates/stack.md)
  - [purrdf-testkit](guides/crates/testkit.md)
  - [purrdf-text](guides/crates/text.md)
  - [purrdf-toml](guides/crates/toml.md)
  - [purrdf-validate](guides/crates/validate.md)
  - [wasm-link](guides/crates/wasm-link.md)
  - [purrdf-xsd](guides/crates/xsd.md)
  - [purrdf-yaml](guides/crates/yaml.md)
  - [purrdf-zstd](guides/crates/zstd.md)
  - [purrdf-python](guides/bindings/python.md)
  - [purrdf-rdflib](guides/bindings/python-rdflib-shadow.md)
