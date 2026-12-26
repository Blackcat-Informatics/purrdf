<!-- SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca> -->
<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# purrdf-toml

TOML 1.1 authoring as a queryable RDF 1.2 document with exact source
reconstruction. Like `purrdf-json` and `purrdf-markdown`, the codec first analyzes
an untouched source into a typed stand-off model, then projects that model into
the shared native RDF dataset. Scalar verbatim spans and maximal structure runs
cover every byte, including comments, whitespace, CRLF, quotes and numeric
spellings. Decoded semantic values remain separate from those original bytes.

## Typed configurations

Use `typed::Toml` with `purrdf_model::decode` and `purrdf_model::encode` to
exchange a Rust model as TOML without a source IRI or vocabulary. This path
uses the same TOML grammar, scalar validation and bounds as source analysis.
It writes new TOML rather than reconstructing the original presentation.

```rust
use purrdf_model::{Decode, Encode, InputLimits, ModelError, Sink, decode, encode};
use purrdf_toml::Bounds;
use purrdf_toml::typed::Toml;

/// The one byte ceiling of a configuration: `save` refuses a larger document
/// and `load` refuses a larger input, so a saved file always loads.
const CONFIG_BYTES: usize = 64 * 1024;

fn codec() -> Toml {
    Toml::new(Bounds {
        max_source_bytes: CONFIG_BYTES as u64,
        ..Bounds::standard()
    })
}

fn load<'de, T: Decode<'de>>(input: &'de [u8]) -> Result<T, ModelError> {
    decode(&codec(), input, InputLimits { max_bytes: CONFIG_BYTES })
}

fn save(value: &impl Encode, output: &mut impl Sink) -> Result<(), ModelError> {
    encode(&codec(), value, output)
}
```

Model fields use `typed::OffsetDateTime`, `LocalDateTime`, `LocalDate` or
`LocalTime` for temporal values. Their validated text keeps every fractional
digit and the distinction between local and offset values. Missing keys do
not produce events. Default a missing field to `None` in the application
mapping if absence is allowed. Encoding an absent option omits a record
field. It rejects null array elements and map entries at their model paths.
Empty tables and arrays retain their values.

An enum without a tag setting uses the external representation shared with
the JSON, CBOR and YAML model codecs. A unit variant is its name as a string,
`retry = "Never"`. Any other variant is a table with one key, the variant
name, whose value is the payload: the value of a newtype variant, an array for
a tuple variant and a table for a record variant. Fresh output writes dotted
keys, as in `"retry"."Backoff"."initial" = 100`, and input may use any TOML
spelling of the same tables, such as a `[retry.Backoff]` header.
The document root is a table, so a root enum value needs a payload variant.
Internal, adjacent and untagged enum representations are refused. Maps write
their text keys in sorted order. The
[typed configuration example](examples/typed_config.rs) takes one derived
configuration with an enum field and map fields through TOML, JSON and CBOR;
run it with `cargo run -p purrdf-toml --example typed_config`.

The native JSON and CBOR model codecs refuse temporal fields at their model
paths. Select an explicit representation in the application schema when
transferring a temporal value to either format. Preserve its kind and
validated spelling.

A standalone typed consumer uses `purrdf-model` and `purrdf-toml`. Apart from
the model, the TOML crate keeps its direct dependencies on `purrdf-core`,
`purrdf-hash`, `purrdf-lex`, `purrdf-xsd` and `thin-rust-error`. The transitive workspace
dependencies are `purrdf-cdt`, `purrdf-deflate`, `purrdf-events`,
`purrdf-iri`, `purrdf-regex` and `purrdf-stack`. The model's
`purrdf-model-derive` procedural macro runs on the compiler host and adds no
runtime library. The stack crate uses `libc` on Unix and `windows-sys` and
`windows-link` on Windows. These are the only third-party packages in the graph,
and the untyped TOML crate inherits them. There are no build-dependency
packages in this graph.

## Exact source reconstruction

```rust
use purrdf_toml::{Profile, SourceDocument, analyze, project, decode_document};

let profile = Profile::standard()?;
let source = SourceDocument {
    id: "https://example.org/ledger.toml",
    bytes: b"# authored ledger\r\n[[job]]\r\nid = 'native'\r\nenabled = true\r\n",
};
let model = analyze(source, &profile)?;
let graph = project(&model, &profile)?;
let restored = decode_document(&graph, model.id(), &profile)?;
assert_eq!(restored.as_bytes(), source.bytes);
# Ok::<(), purrdf_toml::TomlError>(())
```

The same API is available at `purrdf::toml`. `encode` combines analysis and
projection. Source analysis and reconstruction use an explicit profile. `Profile::standard()`
deliberately selects the shipped `https://w3id.org/purrdf/toml#` vocabulary;
`Profile::new` accepts a caller's name, version, vocabulary and resource bounds.
Changing any profile field changes its identity and the derived document IRI.

`Document::nodes()` is a flat arena with typed values, parent and ordinal,
source spans, decoded keys and escaped paths. Arrays of tables retain their
individual element identity; implicit, explicit, dotted and inline tables are
distinguished. `statements()` keeps authored declarations and assignments in
source order, `keys()` keeps every quoted/bare key occurrence, and `structure()`
iterates maximal gaps between scalar verbatim spans. Strings expose decoded
Unicode; integers, floating values, signed infinity/NaN and four date/time kinds
remain typed. Multiline string semantics normalize CRLF to LF; their source
spans and the decoded document retain the original line endings.

For example, query jobs and their identifiers from a projected ledger:

```sparql
PREFIX t: <https://w3id.org/purrdf/toml#>
SELECT ?id WHERE {
  ?job t:kind "table-element" .
  ?field t:parent ?job; t:key "id"; t:value ?id .
}
```

`decode_document` requires both the document IRI and expected profile. It reads
the selected source cover through `purrdf_core::cover::reconstruct`, reparses
those bytes and verifies the entire projected metadata graph. Correct bytes
with fabricated semantic values, paths, parentage, keys or declaration facts
are refused. Other selected-source revisions may coexist in the same dataset.
RDF 1.2 statement roles preserve set semantics without hiding conflicting facts.

Source, node, depth and retained model bounds are explicit; grammar and resource
refusals carry byte, line and column locations. Containers are parsed with heap
frames and stored in a flat arena, so nested input and model destruction consume
no native call-stack frame per level. The library uses no files, processes,
clocks or randomness and is built for WebAssembly alongside the release crates.
Application schemas, required keys and unknown-field policy belong to callers.

[SPEC.md](SPEC.md) defines the wire and identity contract.
[PROVENANCE.md](PROVENANCE.md) identifies the normative grammar and frozen
native conformance corpus. Run `cargo test -p purrdf-toml` for grammar, typed
values, native RDF round trips, real SPARQL queries and tampering acceptance.

## License

Licensed under any one of the following, at your option:

- [MIT license](licenses/LICENSE-MIT)
- [Apache License, Version 2.0](licenses/LICENSE-APACHE)
- [Mulan Permissive Software License, Version 2 (MulanPSL-2.0)](licenses/LICENSE-MULAN)
