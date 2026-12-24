<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# Using PurRDF for fun and profit

This guide is the single entry point to what each PurRDF crate and binding is
for, the problem it solves inside PurRDF, and what it does for you outside
PurRDF, with no RDF dataset in sight. Every crate under `crates/` and every
directory under `bindings/` has exactly one entry below.

## What PurRDF is

PurRDF is the RDF 1.2 toolkit: one engine, one behavior, carried verbatim into
Rust, Python, WebAssembly and C. Triple terms, reifiers and annotations are
first-class everywhere, every codec is first party and byte-deterministic, and
every publishable crate builds for `wasm32-unknown-unknown`. There are no
semantic Cargo features, so a crate behaves the same for every consumer.

Many of the crates are useful without RDF. The foundations hash, compress,
sign, scan, normalize and measure bytes. The document covers read JSON, YAML,
TOML, Markdown and MIME messages without losing a byte. The geometry, search and
vector crates are standalone engines. Each entry's "Outside PurRDF" list names
the public items such a use relies on and what the caller supplies.

The uses listed in this guide are derived from source and documentation. They
were not compiled or run for this guide.

## How the crates layer

Dependencies run strictly downward; `layers.toml` is the authority on which
crate may depend on which, and each crate's `Cargo.toml` is the authority on
what it uses.

1. **Foundations.** `purrdf-hash` is the zero-dependency root. `purrdf-lex`
   (scanners, JSON, YAML, CBOR, XML, Unicode), `purrdf-iri`, `purrdf-xsd`,
   `purrdf-events`, `purrdf-cdt`, `purrdf-model`, `purrdf-stack`, `purrdf-par`, and the native
   `purrdf-deflate`, `purrdf-zstd`, `purrdf-ed25519` and `purrdf-aes` sit on it.
2. **Formats and containers.** `purrdf-gts` and the lossless document covers
   (`purrdf-json`, `purrdf-yaml`, `purrdf-toml`, `purrdf-markdown`,
   `purrdf-mime`, `purrdf-org`), plus `purrdf-jsonschema` and `purrdf-glob`.
3. **RDF core.** `purrdf-core` holds the interned dataset kernel,
   `purrdf-rdf` the codecs and adapters, `purrdf-columnar` the Parquet codec.
4. **Query and reasoning.** The SPARQL parser, evaluator and results writers,
   SHACL, ShEx, Datalog, entailment, slices, geometry, full-text search, vector
   search and retrieval fusion.
5. **Bindings and tools.** The `purrdf` umbrella crate, the string boundary
   `purrdf-validate`, the command line, the WebAssembly, C and Python surfaces,
   and the host tools.
6. **Development libraries and harnesses.** Allocation measurement, the test
   kit, conformance grading and the conformance suites.

## Choose a crate from your problem

| Your problem | Start with |
|---|---|
| Hash bytes, or keep a map's iteration order reproducible | [`purrdf-hash`](#purrdf-hash) |
| Map application types through independent document or RDF adapters | [`purrdf-model`](#purrdf-model) |
| Read and write checked fields of a fixed-layout state image in place | [`purrdf-model`](#purrdf-model) |
| Compress or decompress gzip, DEFLATE or Zstandard safely | [`purrdf-deflate`](#purrdf-deflate), [`purrdf-zstd`](#purrdf-zstd) |
| Sign and verify with Ed25519 | [`purrdf-ed25519`](#purrdf-ed25519) |
| Encrypt and authenticate bytes with AES-256-GCM or nonce-misuse-resistant AES-256-GCM-SIV | [`purrdf-aes`](#purrdf-aes) |
| Parse JSON, YAML, TOML, Markdown or a MIME message and keep every byte | [`purrdf-json`](#purrdf-json), [`purrdf-yaml`](#purrdf-yaml), [`purrdf-toml`](#purrdf-toml), [`purrdf-markdown`](#purrdf-markdown), [`purrdf-mime`](#purrdf-mime) |
| Validate a JSON document against a JSON Schema | [`purrdf-jsonschema`](#purrdf-jsonschema) |
| Match file paths against include and exclude patterns | [`purrdf-glob`](#purrdf-glob) |
| Parse, resolve or normalize IRIs and URLs | [`purrdf-iri`](#purrdf-iri) |
| Compare typed values such as decimals and dates exactly | [`purrdf-xsd`](#purrdf-xsd), [`purrdf-cdt`](#purrdf-cdt) |
| Stop recursion before the stack overflows | [`purrdf-stack`](#purrdf-stack) |
| Run work on several threads and get the single-thread answer | [`purrdf-par`](#purrdf-par) |
| Build, canonicalize and hash an RDF graph | [`purrdf-core`](#purrdf-core) |
| Convert between Turtle, TriG, N-Triples, N-Quads, RDF/XML and JSON-LD | [`purrdf-rdf`](#purrdf-rdf) |
| Ship a graph as Parquet or as a signed append-only file | [`purrdf-columnar`](#purrdf-columnar), [`purrdf-gts`](#purrdf-gts) |
| Exchange typed RDF 1.2 terms, datasets and queryable snapshots in Cap’n Proto messages | [`purrdf-capnp`](#purrdf-capnp) |
| Run SPARQL and write its results | [`purrdf-sparql-algebra`](#purrdf-sparql-algebra), [`purrdf-sparql-eval`](#purrdf-sparql-eval), [`purrdf-sparql-results`](#purrdf-sparql-results) |
| Validate data against shapes | [`purrdf-shapes`](#purrdf-shapes), [`purrdf-shex`](#purrdf-shex), [`purrdf-validate`](#purrdf-validate) |
| Run rules or reason over an ontology | [`purrdf-datalog`](#purrdf-datalog), [`purrdf-entail`](#purrdf-entail) |
| Index and search text with reproducible ranking | [`purrdf-text`](#purrdf-text), [`purrdf-retrieval`](#purrdf-retrieval) |
| Embed a deterministic vector index | [`purrdf-hnsw`](#purrdf-hnsw) |
| Geographic computation with exact geometry | [`purrdf-geo-kernel`](#purrdf-geo-kernel), [`purrdf-geo`](#purrdf-geo) |
| Organize an ontology repository into slices | [`purrdf-slice`](#purrdf-slice) |
| Use PurRDF from a shell, a browser, C or Python | [`purrdf-cli`](#purrdf-cli), [`purrdf-wasm`](#purrdf-wasm), [`purrdf-capi`](#purrdf-capi), [`purrdf` (Python package)](#purrdf-python-package) |
| Take the whole toolkit as one Rust dependency | [`purrdf`](#purrdf-umbrella-crate) |
| Report findings as SARIF | [`purrdf-validate`](#purrdf-validate) |
| Measure allocations, write goldens and properties, benchmark | [`purrdf-alloc-probe`](#purrdf-alloc-probe), [`purrdf-testkit`](#purrdf-testkit) |
| Grade a SPARQL or SHACL implementation against W3C-style suites | [`purrdf-conformance-kit`](#purrdf-conformance-kit) |
| Generate a reproducible benchmark corpus | [`purrdf-bench`](#purrdf-bench) |

## Crates

Each entry gives the intended use, why to pick the crate, its job inside
PurRDF, what it does outside PurRDF, the sibling crates it pairs with, and a
link to its performance page. Crate names are the package names; the directory
under `crates/` differs for a few, and the performance link names the directory.


## Foundations

### `purrdf-hash`

**What it is.** The workspace's zero-dependency digest leaf: BLAKE3, MD5, SHA-1, SHA-2, SHA-3, SHAKE, CRC-32, seeded `xxh64` and a fixed-key table hasher, plus the small specified kernels (hex, length framing, FNV-1a, and the SplitMix generator) every other crate shares.

**Why use it.** It has no runtime dependencies, its hashing paths allocate nothing, and it builds for `wasm32-unknown-unknown`. Output does not depend on the hardware path chosen at run time or on how the input is chunked, and `purrdf-hash-conformance` replays frozen vectors on every target. Its table hasher has a fixed key, so iteration order is the same on every run, which is what byte-deterministic output needs.

**Its job inside PurRDF.** It is the root of the dependency graph: nearly every crate in the workspace declares it, among them `purrdf-lex`, `purrdf-iri`, `purrdf-xsd`, `purrdf-core`, `purrdf-gts`, `purrdf-ed25519`, `purrdf-zstd`, and `purrdf-sparql-eval`. SPARQL `MD5()`, `SHA256()` and `SHA3-*()`, content identities, OpenPGP v4 fingerprints and Datalog derivation identities all compute through it.

**Outside PurRDF.**

- Fingerprint files or messages with `blake3::hash`, `blake3::keyed_hash` or `blake3::derive_key`; the caller supplies the bytes, a 32-byte key or a context string.
- Verify a download or archive checksum with `crc32::Crc32::checksum`, `sha2` or `sha3` digests, or the one-shot `digest` functions of the `md5`, `sha1`, `sha2` and `sha3` modules, comparing against a published value the caller supplies.
- Keep a `HashMap` with `fixed::FixedState` so that a program's iteration order and any output derived from it is reproducible between runs.

**Pairs with.** [`purrdf-lex`](#purrdf-lex) for the lexical layer built directly on it; [`purrdf-ed25519`](#purrdf-ed25519) for signatures over its digests; [`purrdf-zstd`](#purrdf-zstd) for the `xxh64` checksum; [`purrdf-core`](#purrdf-core) for the content identities built on it.

**Performance page.** [OPTIMIZATIONS](../crates/hash/OPTIMIZATIONS.md)

### `purrdf-model`

**What it is.** A format-independent mapping between application types and
typed value events, with public model descriptions and byte codec interfaces.

**Why use it.** A mapping does not depend on the query engine, choose a wire
format or allocate an intermediate document. Text and bytes can borrow from
the original input.

**Its job inside PurRDF.** Defines shared value shapes and provides typed
JSON, CBOR, YAML and [XML](../crates/model/XML.md) adapters over the native
lexical codecs. YAML reads single documents and complete streams under the
Lex Core profile. XML maps expanded names and ordered content.
These document adapters do not depend on the RDF engine. Its `layout` module
compiles a fixed state layout into one field-access table and reads and
writes masked, checked fields of a byte image; `purrdf-rdf` maps those fields
to canonical RDF terms through a resource mapping.

**Outside PurRDF.** Implement `Encode`, `Decode` and `Describe` for an
application type. Use `json::Json` for text-keyed records and maps,
`cbor::Cbor` for typed keys and distinct text and byte strings, and `yaml::Yaml`
for scalar map keys and located YAML errors. Use `xml::Xml` with an explicit
element layout. An independent `Codec` reads borrowed input and writes into a
caller-owned `Sink`. Compile a `layout::LayoutSpec` to address packed
counters, flags, codes and byte strings by field and index without parsing or
rebuilding the image. An umbrella-only consumer reaches the same APIs through
`purrdf::model`. Use `Bytes` for one binary scalar and `Vec<u8>` for a
sequence of integers. Apply `edit::Edit` changes through the JSON, TOML or
YAML document to insert nested fields, edit array members and keep unrelated
source bytes intact. For a sequence of documents, use `stream::Reader` and
`stream::Writer` with line or length
framing. Both support synchronous and asynchronous transports. For strict
JSON records with native constructors, use `json_record!` and
`json::write_record`.

**Pairs with.** [`purrdf-lex`](#purrdf-lex) for its native document grammars.

**Performance page.** [OPTIMIZATIONS](../crates/model/OPTIMIZATIONS.md)

### `purrdf-model-derive`

**What it is.** The host macro that generates typed model mappings for Rust
structs and enums from their declarations.

**Why use it.** The macro uses compiler token trees without a third-party parser.
Generated mappings preserve borrowed fields and write directly to the adapter.

**Its job inside PurRDF.** It generates the same runtime traits that an
application can implement by hand. It does not supply a wire codec.

**Outside PurRDF.** Import `Model` from the runtime crate and derive it on the
application type. A crate-path setting supports a renamed runtime dependency.
For a named record, `#[model(resource = ::purrdf::resource)]` also derives
the RDF resource mapping used by the SHACL Rust generator.

**Pairs with.** [`purrdf-model`](#purrdf-model) for the runtime traits.

**Performance page.** [OPTIMIZATIONS](../crates/model-derive/OPTIMIZATIONS.md)

### `purrdf-lex`

**What it is.** The lexical foundation under every PurRDF grammar: exact character classes, byte scanners, escapers, percent encoding, and readers and writers for JSON, YAML, CBOR and XML, plus Unicode normalization and shared structure macros.

**Why use it.** Each lexical law is written down once, with its specification cited. Character classes are exact in both directions, because they decide where tokens end. The JSON reader keeps number lexemes and member order, the readers and writers do not recurse on the machine stack, and the code contains no `unsafe` and builds for `wasm32-unknown-unknown`.

**Its job inside PurRDF.** Its one runtime dependency is `purrdf-hash`. The IRI parser, the text codecs, the SPARQL lexer and results writers, JSON-LD, JSON Schema and the GTS container all decide token boundaries with it. Most crates in the workspace declare it, and `purrdf-iri` re-exports `terminals`, `scan` and `json_escape` from it.

**Outside PurRDF.**

- Read and write JSON documents deterministically with `json::read`, `json::write_compact` and `json::write_pretty`; the caller supplies the text.
- Normalize user-visible text with `unicode::nfc` or `unicode::nfkc`, or percent-encode a URL component with `percent::encode` over a named set such as `UNRESERVED`.
- Encode a value as deterministic CBOR with `cbor::canonical`, or read YAML into the JSON data model with `yaml::read`, for configuration or signature preimages the caller defines.

**Pairs with.** [`purrdf-iri`](#purrdf-iri) for IRI parsing built on these terminals; [`purrdf-hash`](#purrdf-hash) for the digest root it depends on; [`purrdf-xsd`](#purrdf-xsd) for typed values that parse lexical forms with it; [`purrdf-rdf`](#purrdf-rdf) for the text codecs that scan with it.

**Performance page.** [OPTIMIZATIONS](../crates/lex/OPTIMIZATIONS.md)

### `purrdf-regex`

**What it is.** A Unicode regular expression engine for UTF-8 strings.

**Why use it.** Share a compiled program across workers, test for a match,
or read ordered captures as byte spans of the original string.

**Its job inside PurRDF.** The XSD and JSON Schema translators target this
engine. CSVW formats, SHACL templates and the prefix lint also use it.
Testkit builds its string generators from the same parsed patterns.

**Outside PurRDF.** Compile a pattern with `Regex::new`, check a string with
`is_match` or append replacement text from groups with `replace_with`.
The umbrella exposes the same types through `purrdf::regex`.

**Pairs with.** [`purrdf-core`](#purrdf-core) for XPath dialects and
[`purrdf-jsonschema`](#purrdf-jsonschema) for Unicode ECMA patterns.

**Performance page.** [OPTIMIZATIONS](../crates/regex/OPTIMIZATIONS.md)

### `purrdf-stack`

**What it is.** A measurement of how much stack the running thread has left, and a way to run a computation on a stack of a stated size.

**Why use it.** Running out of stack aborts the process natively and leaves memory in an unknown state on `wasm32-unknown-unknown`. This crate lets recursive code check first and refuse with a typed error: `remaining`, `try_remaining` and `is_low` read the floor, and `walk` stops a walk that has no error channel. The check is one thread-local load, one subtraction and one comparison. It needs no C toolchain and builds for `wasm32-unknown-unknown`.

**Its job inside PurRDF.** The SPARQL evaluator measures the stack against a plan's height before its recursive passes run. It is also a normal dependency of `purrdf-core`, `purrdf-shapes`, `purrdf-shex` and `purrdf-wasm`; many other crates use it in their tests.

**Outside PurRDF.**

- Guard any hand-written recursive-descent parser by calling `is_low` at each level and returning its own error instead of overflowing; the caller supplies the error type.
- Run a deeply recursive computation on a thread with a chosen stack size using `on_stack`, which refuses a request larger than the stack left on `wasm32`.
- Wrap a tree walk in `walk` so that a level that finds the stack low stops descending and the caller gets a refusal rather than a half-built result.

**Pairs with.** [`purrdf-sparql-eval`](#purrdf-sparql-eval) for the evaluator that measures plans with it; [`purrdf-shapes`](#purrdf-shapes) for recursive shape validation; [`purrdf-wasm`](#purrdf-wasm) for the wasm package that installs the stack floor; [`purrdf-lex`](#purrdf-lex) for the non-recursive walk structures that avoid the problem.

**Performance page.** [OPTIMIZATIONS](../crates/stack/OPTIMIZATIONS.md)

### `purrdf-par`

**What it is.** The workspace's one worker pool: fixed chunk plans (`map`, `map_chunks`, `for_each`, `for_each_until` and their stateful forms), `join`, an in-place ordered sort and `broadcast`, with an inline path on `wasm32-unknown-unknown`.

**Why use it.** Plan operations, `join` and the sort return what a single thread computes in a loop, whichever thread finishes first, and at every thread count when the callbacks do not observe the pool, so parallel output is reproducible byte for byte. Chunk boundaries are a pure function of the input length and chunk length, results land in per-chunk slots read back in order, and `join` and the sort allocate nothing once the pool has started. Workers are long-lived, so per-thread caches and a start handler's floating-point environment survive between plans. Its only dependency is `purrdf-hash`.

**Its job inside PurRDF.** The N-Triples and N-Quads parser, the GTS reader and BLAKE3 split, the SPARQL evaluator, SHACL validation, semi-naive Datalog, the HNSW build and search, and slice discovery all fan out through it.

**Outside PurRDF.**

- Parallelize a loop over a slice whose result must not depend on the host's core count, with `map_chunks` and a plan from `chunk_len_for_threads` given a fixed thread count.
- Run a library call on a pool of a chosen size with `Pool::new(n)` and `install`, or set the process default once with `Pool::builder().threads(n).build_default()`.
- Sort a large slice in parallel with `sort_unstable_by` and get the same arrangement of equal items at every thread count.

**Pairs with.** [`purrdf-sparql-eval`](#purrdf-sparql-eval), [`purrdf-shapes`](#purrdf-shapes) and [`purrdf-datalog`](#purrdf-datalog) for the engines that fan out through it; [`purrdf-hash`](#purrdf-hash) for the BLAKE3 entry point that takes its `join`; [`purrdf-alloc-probe`](#purrdf-alloc-probe) for whole-process allocation windows across its workers.

**Performance page.** [OPTIMIZATIONS](../crates/par/OPTIMIZATIONS.md)

### `purrdf-iri`

**What it is.** A pure-Rust IRI and URI library: RFC 3987 and RFC 3986 parsing, validation, reference resolution, normalization, CURIE handling, BCP 47 language tags, IDNA host names and the W3C vocabulary constants.

**Why use it.** It has no third-party dependency and builds for `wasm32-unknown-unknown`. Malformed input is a typed `IriError` rather than a degraded fallback. Normalization is idempotent and never changes what a relative reference resolves to, and the IDNA tables are generated from the vendored Unicode 17.0.0 database.

**Its job inside PurRDF.** Every text syntax resolves relative references through its `BaseIri` and `BaseScope`, and a relative reference with no base in scope is a hard error. Declared by `purrdf-core`, `purrdf-rdf`, `purrdf-sparql-algebra`, `purrdf-sparql-eval`, `purrdf-shapes`, `purrdf-shex`, `purrdf-gts`, `purrdf-slice` and others. The umbrella crate exposes it as `purrdf::iri`.

**Outside PurRDF.**

- Resolve links in any crawler or static-site tool with `parse` and `Iri::resolve`, supplying the base and the relative reference.
- Compare URLs for equality after `Iri::normalize`, or convert an internationalized address to its ASCII form with `Iri::to_uri`.
- Expand and contract compact names with `PrefixMap`, `expand_curie` and `contract`, over prefixes the caller supplies, or validate language tags with `langtag`.

**Pairs with.** [`purrdf-lex`](#purrdf-lex) for the terminals it re-exports; [`purrdf-xsd`](#purrdf-xsd) for the `anyURI` value space beside it; [`purrdf-core`](#purrdf-core) for the dataset that holds its terms; [`purrdf-rdf`](#purrdf-rdf) for the codecs that resolve through it.

**Performance page.** [OPTIMIZATIONS](../crates/iri/OPTIMIZATIONS.md)

### `purrdf-xsd`

**What it is.** The XSD 1.1 value spaces: lexical parsing, value equality and ordering, canonical lexical forms and SPARQL numeric promotion for numerics, temporal types, binary types, booleans, strings and `anyURI`.

**Why use it.** It has no third-party dependency and builds for `wasm32-unknown-unknown`. Term identity and value identity stay apart: `XsdValue` has no `Eq`, `Hash` or `Ord`, and `value_cmp` returning `None` means the values are genuinely incomparable (NaN, an indeterminate timezone, a partial-order duration). XSD 1.0 spellings are an explicit opt-in through `parse_xsd10`, not a feature flag.

**Its job inside PurRDF.** The SPARQL evaluator computes `FILTER` and `ORDER BY` with it while the dataset IR keeps literals lexical-verbatim. Declared by `purrdf-cdt`, `purrdf-core`, `purrdf-sparql-algebra`, `purrdf-sparql-eval`, `purrdf-shapes`, `purrdf-shex`, `purrdf-jsonschema`, `purrdf-gts` and others. The umbrella crate exposes it as `purrdf::xsd`.

**Outside PurRDF.**

- Validate and compare typed form fields or CSV columns with `parse` and `value_cmp`, for example `xsd:decimal` or `xsd:dateTime`, over text the caller supplies.
- Canonicalize binary payload text with `parse_hex`, `parse_base64`, `canonical_hex` and `canonical_base64`.
- Do exact decimal and integer work without floats through `parse_decimal` and `parse_integer`, supplying the lexical forms.

**Pairs with.** [`purrdf-cdt`](#purrdf-cdt) for composite values whose elements are XSD literals; [`purrdf-iri`](#purrdf-iri) for the IRI space beside `anyURI`; [`purrdf-sparql-eval`](#purrdf-sparql-eval) for the evaluator that uses its comparison; [`purrdf-lex`](#purrdf-lex) for the lexical layer it depends on.

**Performance page.** [OPTIMIZATIONS](../crates/xsd/OPTIMIZATIONS.md)

### `purrdf-cdt`

**What it is.** The SEP-0009 composite datatypes: `cdt:List` and `cdt:Map` lexical parsing, canonical spelling, comparison and ordering, as a standalone value layer.

**Why use it.** It scans iteratively under two published bounds, `MAX_ELEMENTS` and `MAX_LEXICAL_BYTES`, so a hostile lexical form yields a typed error with a byte offset instead of a stack overflow. `canonical_lexical` is byte-deterministic, `total_value_cmp` is a provably transitive order, and `list_equal` and `map_equal` keep the specification's partial, error-propagating semantics. It is `#![no_std]` plus `alloc`.

**Its job inside PurRDF.** It has no dependency on `purrdf-core` in either direction, which lets the kernel use it. Declared by `purrdf-core`, `purrdf-sparql-algebra`, `purrdf-sparql-eval` and `purrdf-sparql-conformance`; `purrdf-rdf` and `purrdf-conformance-kit` use it in tests. It builds on `purrdf-events`, `purrdf-iri`, `purrdf-xsd`, `purrdf-lex` and `purrdf-hash`.

**Outside PurRDF.**

- Parse an untrusted list or map literal with `parse_list`, `parse_map` or `parse_cdt` and reject it cleanly on the published bounds; the caller supplies the lexical string.
- Produce a stable text spelling of a nested value with `CdtValue::canonical_lexical`, for a cache key or a diff.
- Classify a literal against both the XSD and composite value spaces with `parse_literal`, which keeps the parsed, not-this-value-space and ill-typed outcomes distinct.

**Pairs with.** [`purrdf-xsd`](#purrdf-xsd) for the element value spaces; [`purrdf-events`](#purrdf-events) for the shared base-direction type; [`purrdf-sparql-eval`](#purrdf-sparql-eval) for evaluation of composite values; [`purrdf-core`](#purrdf-core) for the dataset that stores them.

**Performance page.** [OPTIMIZATIONS](../crates/cdt/OPTIMIZATIONS.md)

### `purrdf-events`

**What it is.** The zero-dependency RDF 1.2 streaming protocol: `RdfEventSource` pushes terms, quads, reifiers and annotations into an `RdfEventSink` without either side knowing the other's concrete types.

**Why use it.** One seam lets any parser feed any store or serializer. Forward references are allowed and resolve at `finish`, an unresolved reference is a hard error, ids are unique per drive, a sink can cancel without freezing partial state, and nested triple terms are depth-bounded by `MAX_TERM_NESTING_DEPTH`. Ill-typed literals are carried through rather than rejected at ingestion.

**Its job inside PurRDF.** It is the contract that the IR engine and the GTS container both depend on. Declared by `purrdf-core`, `purrdf-rdf`, `purrdf-gts`, `purrdf-cdt`, `purrdf-wasm` and the umbrella crate, which exposes it as `purrdf::events`.

**Outside PurRDF.**

- Implement `RdfEventSink` to count, filter or statistics-gather over a stream of quads without building a dataset; the caller supplies the sink logic and a source.
- Implement `RdfEventSource` over your own record format to feed any PurRDF sink, such as a dataset builder; the caller supplies the term and quad mapping.
- Use `EventTerm`, `EventQuad` and `EventTriple` as a store-neutral exchange shape between two services of your own.

**Pairs with.** [`purrdf-core`](#purrdf-core) for the IR sink; [`purrdf-gts`](#purrdf-gts) for the container that speaks the protocol; [`purrdf-rdf`](#purrdf-rdf) for the parsers that act as sources; [`purrdf-cdt`](#purrdf-cdt) for the shared direction type.

**Performance page.** [OPTIMIZATIONS](../crates/rdf-events/OPTIMIZATIONS.md)

### `purrdf-deflate`

**What it is.** A native DEFLATE (RFC 1951) and gzip (RFC 1952) codec: one-shot functions, a push-based streaming decoder and a `Read`/`Write` adapter pair.

**Why use it.** It decodes every gzip member and verifies each trailer (CRC-32 and `ISIZE`), refuses trailing garbage, and takes a byte limit that stops a decompression bomb at the first byte past it with a typed `Error::LimitExceeded`. The decoder holds about 128 KiB whatever the input. Encoding is deterministic: the output depends only on the input bytes and the `Level`, never on a clock, the processor or how the input is split across writes, and the gzip header is fixed (`MTIME` 0, `XFL` 0, `OS` 255). The same code builds for `wasm32-unknown-unknown`, and the push-based `feed` entry points suit a JavaScript stream callback.

**Its job inside PurRDF.** It serves the GTS `gzip` transform, gzip tar streams and the `.gz` transport decoder. `purrdf-gts`, `purrdf-columnar`, `purrdf-core` and `purrdf-shapes` depend on it, and `purrdf-cli` uses it as a dev-dependency.

**Outside PurRDF.**

- Compress build artifacts or logs reproducibly with `gzip::compress(bytes, Level::DEFAULT)`; identical input yields identical bytes, so the result can be content-hashed or cached. You supply the bytes.
- Accept untrusted uploads safely with `gzip::decompress_with_limit(data, limit)`, which refuses an oversized expansion with a typed error. You supply the limit.
- Stream a `.gz` from any source through `GzipReader::with_limit(reader, limit)` as an ordinary `std::io::Read`. You supply the reader and the limit.

**Pairs with.** [`purrdf-zstd`](#purrdf-zstd) for the other compression format the container uses; [`purrdf-gts`](#purrdf-gts) for the container that frames it; [`purrdf-hash`](#purrdf-hash) for the CRC-32 it is built on.

**Performance page.** [OPTIMIZATIONS](../crates/deflate/OPTIMIZATIONS.md)

### `purrdf-zstd`

**What it is.** A pure Rust Zstandard codec with frame decoding, encoding and FastCOVER dictionary training.

**Why use it.** It is one fixed product with no Cargo features: standard-library I/O, content checksums, dictionary training and scalar, SSE2, BMI2, AVX2, NEON, SVE and wasm SIMD kernels, selected by target predicates and native CPU detection. It needs no C toolchain, so it builds on the same targets as the rest of the workspace. Decoder and dictionary errors keep their original fields and causes and can be inspected through `purrdf_hash::error::StructuredError` without being rendered to text.

**Its job inside PurRDF.** GTS and Columnar use this one codec: `purrdf-gts` and `purrdf-columnar` depend on it, and `purrdf-cli` uses it in tests.

**Outside PurRDF.**

- Shrink any byte buffer with `encoding::compress_slice_to_vec(bytes, level)`, choosing the `CompressionLevel`, and restore it with a `decoding::FrameDecoder`. You supply the bytes.
- Train a shared dictionary for many small, similar records (log lines, JSON messages) with `dictionary::create_fastcover_dict_from_source`, then compress with an `encoding::EncoderDictionary`. You supply a representative sample stream.
- Size a frame before allocating with `decoding::frame_decompressed_bound(src)`, so an untrusted frame cannot request unbounded memory. You supply the frame bytes and your ceiling.

**Pairs with.** [`purrdf-deflate`](#purrdf-deflate) for gzip interchange; [`purrdf-gts`](#purrdf-gts) for the container that carries compressed frames; [`purrdf-columnar`](#purrdf-columnar) for Parquet tables that use it.

**Performance page.** [OPTIMIZATIONS](../crates/zstd/OPTIMIZATIONS.md)

### `purrdf-ed25519`

**What it is.** The one Ed25519 implementation (RFC 8032, pure Ed25519 with no context and no pre-hash), plus an X25519 function and two secret-handling helpers.

**Why use it.** Signing is deterministic (RFC 8032 section 5.1.6) and its secret-dependent work uses masked table selection, so no branch and no memory index depends on a secret. A `SigningKey` overwrites its seed, expanded scalar and nonce prefix on drop, and its `Debug` prints only the public key. Verification has one strict rule, `VerifyingKey::verify_strict`: it refuses non-canonical `S`, undecodable keys or `R`, and small-order keys, each with a typed `SignatureError`. It is tested against every RFC 8032 section 7.1 vector and the Project Wycheproof Ed25519 verification vectors. The crate forbids unsafe code, uses no clock, filesystem, threads or entropy (keys come from caller seeds) and builds for WebAssembly.

**Its job inside PurRDF.** The GTS COSE_Sign1 envelope, OpenPGP key import and the RDF packaging signatures sign and verify through it; `purrdf-gts` and `purrdf-rdf` depend on it.

**Outside PurRDF.**

- Sign a release manifest or a config bundle with `SigningKey::from_bytes(&seed)` and `sign`, then check it with `VerifyingKey::verify_strict`. You supply a 32-byte seed from your own CSPRNG or key store.
- Agree a shared secret with `x25519(&scalar, &coordinate)`. You supply the 32-byte scalar and the peer's coordinate.
- Compare MACs or tokens without timing leaks using `constant_time_eq`, and clear key material with `wipe_secret`. You supply the byte strings and buffers.

**Pairs with.** [`purrdf-hash`](#purrdf-hash) for the SHA-512 and base16 it relies on; [`purrdf-gts`](#purrdf-gts) for the signed container that uses it; [`purrdf-rdf`](#purrdf-rdf) for the packaging signatures.

**Performance page.** [OPTIMIZATIONS](../crates/ed25519/OPTIMIZATIONS.md)

### `purrdf-aes`

**What it is.** The one AES-256 authenticated-encryption implementation: AES-256-GCM (NIST SP 800-38D) and the nonce-misuse-resistant AES-256-GCM-SIV (RFC 8452), each with a 96-bit nonce and a 128-bit tag, sealing and opening a buffer in place.

**Why use it.** Every execution path computes the same bytes: AES-NI with carry-less multiplication on x86-64 (VAES on 256-bit vectors where the processor has it), the Armv8 crypto extensions on 64-bit Arm, and a bit-sliced portable path with no table lookups and no secret-dependent branch for everything else, WebAssembly included. The path is chosen once per process from the processor. A failed opening returns a typed error and leaves the buffer zeroed, so unauthenticated plaintext never escapes. Round keys, derived keys and hash-key powers are overwritten when their owner is dropped. It is tested against the NIST CAVP AES-256 vectors and RFC 8452 appendix C, and every path is compared with the portable one.

**Its job inside PurRDF.** The GTS COSE_Encrypt0 envelope, the recipient key wrap and the sealed frames of GTS version 2 encrypt through it; `purrdf-gts` depends on it.

**Outside PurRDF.**

- Seal a record with `Aes256Gcm::new(&key).encrypt_in_place_detached(&nonce, aad, &mut buffer)` and store the returned tag beside it. You supply a 32-byte key and a nonce that never repeats under that key.
- Seal under a nonce you cannot guarantee unique with `Aes256GcmSiv`, which discloses only whether the same message was sealed twice. You supply the key and a nonce.
- Pin a path with `Aes256Gcm::with_backend` to measure or to test a processor you target. You name the `Backend`.

**Pairs with.** [`purrdf-ed25519`](#purrdf-ed25519) for the constant-time comparison it checks tags with; [`purrdf-hash`](#purrdf-hash) for the path family and secret wiping; [`purrdf-gts`](#purrdf-gts) for the container that carries the ciphertext.

**Performance page.** [OPTIMIZATIONS](../crates/aes/OPTIMIZATIONS.md)


## Formats and containers

### `purrdf-capnp`

**What it is.** A Cap’n Proto boundary for RDF 1.2 terms, datasets, snapshots and
independently readable SPARQL result pages.

**Why use it.** Inspect terms while a message still owns the text, import
into a native dataset, or write to a builder without producing owned term
trees. The flat table shares repeated term references. Result pages keep
solution order and distinguish continuation from source completion.

**Its job inside PurRDF.** Supplies a portable schema and an adapter for
independently generated nested term representations. The native builder
validates terms and the evaluator supplies retained results and completion
evidence. A snapshot carries a complete pack in a Data field for direct
queries and optional independent RDF verification. The crate leaves RPC
to the application.

**Outside PurRDF.** Use [the transport guide](../crates/capnp/README.md) to
choose a borrowed, owned or direct builder operation.

**Pairs with.** [`purrdf-core`](#purrdf-core) for native dataset builders
and borrowed views, and [`purrdf-sparql-eval`](#purrdf-sparql-eval) for
retained results and SELECT cursors.

**Performance page.** [OPTIMIZATIONS](../crates/capnp/OPTIMIZATIONS.md)

### `purrdf-gts`

**What it is.** The GTS (Graph Transport Substrate) container engine: a single-file, content-addressed, append-only format for shipping RDF 1.2 graphs, and the binary blobs they reference, between systems.

**Why use it.** A GTS file is a CBOR Sequence of segments, each an append-only log of frames chained by BLAKE3 content id. The reader verifies the chain and folds it into a container graph, degrading undecodable frames to opaque nodes instead of aborting, so the reader is total. Generation 2 adds composite ML-DSA-65 and Ed25519 signatures, bounded reads (`v2::read_with_limits`), whole-file extension proofs, live and indexed segment writers, and archival certification with timestamp and revocation evidence. The format is shared with a Python reference oracle and gated against the same frozen conformance corpus.

**Its job inside PurRDF.** It is the transport format behind the GTS adapters in the codecs. `purrdf`, `purrdf-rdf` and `purrdf-slice` depend on it, and `purrdf-sparql-conformance` and the Python binding use it directly. It sits on top of [`purrdf-deflate`](#purrdf-deflate), [`purrdf-zstd`](#purrdf-zstd), [`purrdf-ed25519`](#purrdf-ed25519) and [`purrdf-aes`](#purrdf-aes).

**Outside PurRDF.**

- Ship a tamper-evident, append-only archive: build it with `writer::Writer`, read it back with `reader::read` and check it with `verify::verify_file`. You supply the terms or frames and any signing key.
- Plan a Files extraction with `v2::extraction::Archive`. Supply the complete registry 3 archive, mapping policy and reserved names. The plan binds the expected tree digest before host access.
- Convert a tar stream into a verified container with `from_tar::from_tar_bytes`. You supply the tar bytes and a `FromTarOptions`.
- Prove a frame belongs to a log using `mmr::prove_file` and `mmr::verify_proof`, which carry a Merkle-mountain-range proof. You supply the file bytes and the frame id.
- Skip row frames a scan cannot need: `v2::select_summaries` reads a registry 3 file once and returns, for a range, term or blank-node test, the interval each admitted segment summary covers and whether a trusted signature lets a scan skip it. You supply the file, the held and trusted keys and the test; a summary that is unverified, untrusted or contradicted by its frames yields a full scan.

**Pairs with.** [`purrdf-ed25519`](#purrdf-ed25519) for the signatures; [`purrdf-zstd`](#purrdf-zstd) and [`purrdf-deflate`](#purrdf-deflate) for frame compression; [`purrdf-rdf`](#purrdf-rdf) for the adapters that move datasets in and out.

**Performance page.** [OPTIMIZATIONS](../crates/gts/OPTIMIZATIONS.md)

### `purrdf-json`

**What it is.** An ordered JSON codec that carries a JSON document as RDF 1.2 and reconstructs its original bytes.

**Why use it.** Object member order, duplicate names, whitespace, escapes, number spellings and empty containers survive an RDF round trip. Every value occurrence has a kind, an RFC 6901 path, a parent, an ordinal and a byte span, and repeated paths keep distinct identities. Scalar text is the raw lexical span, and numbers never pass through a floating-point or bounded-integer conversion. `decode_document` reparses the bytes and rejects a graph whose paths or kinds were fabricated. The profile is always explicit: `Profile::standard()` or a caller's own vocabulary and bounds. It uses no files, clocks or randomness and builds for WebAssembly.

**Its job inside PurRDF.** It is a document cover exposed as `purrdf::json`; `purrdf` is its dependent. It builds on `purrdf-core` and on `purrdf-lex` for the JSON reader.

**Outside PurRDF.**

- Find duplicate keys or odd number spellings in a config file with `analyze(source, &profile)` and `Document::values()`, which report each value's `path()` and `span()`. You supply the file bytes and a `Profile`.
- Apply a byte-exact patch by editing only the span of one value found through `Value::span()`, leaving all other bytes untouched. You supply the replacement text.
- Lint untrusted JSON with the `Bounds` resource limits in a `Profile::new`. You supply the limits.

**Pairs with.** [`purrdf-jsonschema`](#purrdf-jsonschema) for validating the same documents; [`purrdf-toml`](#purrdf-toml) and [`purrdf-yaml`](#purrdf-yaml) for the sibling config carriers; [`purrdf-lex`](#purrdf-lex) for the parser it reuses.

**Performance page.** [OPTIMIZATIONS](../crates/json/OPTIMIZATIONS.md)

### `purrdf-yaml`

**What it is.** A YAML 1.2.2 source carrier: it describes original UTF-8 YAML presentation as RDF 1.2 metadata and reconstructs it strictly.

**Why use it.** It retains complex and repeated mapping keys, tags and merge candidates as presentation metadata, and keeps non-finite numeric spellings as lexical text. `cover_spans` is a complete partition of the source, so reconstruction cannot invent or lose bytes. `Bounds` gives separate phase ceilings for syntax, partition, projection and decoding, and `decode_stream` reparses and compares the whole selected metadata graph. The schema and profile are explicit, with no implicit namespace.

**Its job inside PurRDF.** It is exposed as `purrdf::yaml`. `purrdf` and `purrdf-validate` depend on it; the validate crate reads YAML sources through its `yaml_source` module.

**Outside PurRDF.**

- Check that a YAML file round-trips byte for byte before a tool rewrites it, using `analyze`, `encode` and `decode_stream`. You supply the file and a `Profile::standard()`.
- Reject a hostile YAML upload under explicit `Bounds` (syntax, partition, projection and decode accounts). You supply the ceilings.
- Walk the syntax tree through the re-exported `purrdf_yaml::syntax` to build an own linter. You supply the rules.

**Pairs with.** [`purrdf-json`](#purrdf-json) and [`purrdf-toml`](#purrdf-toml) for the other config formats; [`purrdf-validate`](#purrdf-validate) for reporting on YAML sources; [`purrdf-lex`](#purrdf-lex) for the YAML parser it owns.

**Performance page.** [OPTIMIZATIONS](../crates/yaml/OPTIMIZATIONS.md)

### `purrdf-toml`

**What it is.** TOML 1.1 authoring as a queryable RDF 1.2 document with exact source reconstruction.

**Why use it.** Scalar verbatim spans and maximal structure runs cover every byte, including comments, whitespace, CRLF, quotes and numeric spellings, while decoded values stay separate. `Document::nodes()` is a flat arena with typed values, parent, ordinal, spans, decoded keys and escaped paths; arrays of tables keep individual element identity and implicit, explicit, dotted and inline tables are distinguished. Parsing uses heap frames, so nested input and model destruction use no native call stack per level, and grammar errors carry byte, line and column locations. Application schemas and required keys remain the caller's concern.

**Its job inside PurRDF.** It is exposed as `purrdf::toml` and is used by `helper-census` to read the repository's own ledgers. `purrdf` and `helper-census` depend on it.

**Outside PurRDF.**

- Read a config file with comments preserved and located: `analyze(source, &profile)` then `Document::statements()` and `keys()`. You supply the bytes and a `Profile`.
- Read or write a Rust configuration as TOML: pass `purrdf_toml::typed::Toml` to `purrdf_model::decode` or `purrdf_model::encode`. You supply the application mapping and select its defaults.
- Make a one-field edit that leaves every other byte intact by splicing the span of one `Node`. You supply the new value text.
- Query jobs or settings with SPARQL after `project`; the README shows a query over `t:kind` and `t:key`. You supply the engine.

**Pairs with.** [`purrdf-json`](#purrdf-json) and [`purrdf-yaml`](#purrdf-yaml) for the sibling carriers; [`purrdf-jsonschema`](#purrdf-jsonschema) for validating converted values; [`purrdf-sparql-eval`](#purrdf-sparql-eval) for querying the projected graph.

**Performance page.** [OPTIMIZATIONS](../crates/toml/OPTIMIZATIONS.md)

### `purrdf-markdown`

**What it is.** A Markdown document turned into RDF 1.2 along the document's own structure: headings, numbered verses, paragraphs and citations, each addressable and readable back to the exact bytes.

**Why use it.** The unit is what the author wrote, and the byte bound acts only on a unit too large to stand alone. The crate is stand-off: the source bytes are never touched, and the typed `Document` from `analyze` answers byte-level questions the graph cannot, such as `unit_at`, `covering`, `units_under`, `span_relation` (the thirteen Allen relations) and `anchor` (an exact quote with prefix and suffix context). `unmatched_citations` and `malformed_rows` report what could not be lifted instead of dropping it. `render` is infallible because the document carries the profile it was admitted under. The whole law is written in the shipped SPEC.

**Its job inside PurRDF.** It is the Markdown document cover exposed as `purrdf::markdown`; `purrdf` depends on it, and it builds on `purrdf-core`.

**Outside PurRDF.**

- Cut a manual or scripture into citable pieces with `slice_markdown`. You supply the bytes and a `Profile`.
- Find the paragraph containing byte 4,821 with `Document::unit_at`, or all units under a heading with `units_under`. You supply the document and offset.
- Keep a highlight findable across revisions by storing the `ContentAnchor` from `Unit::anchor` (exact quote plus bounded prefix and suffix context, read through `prefix`, `exact` and `suffix`). You supply the later revision and the search that re-finds the quote.

**Pairs with.** [`purrdf-text`](#purrdf-text) for full-text search over the units; [`purrdf-retrieval`](#purrdf-retrieval) for ranked retrieval of them; [`purrdf-mime`](#purrdf-mime) for another byte-exact carrier.

**Performance page.** [OPTIMIZATIONS](../crates/markdown/OPTIMIZATIONS.md)

### `purrdf-org`

**What it is.** A lossless, bidirectional carrier for Org notebooks: every
line of a document is kept verbatim, with headings, planning, links,
properties and other fields exposed as an RDF graph.

**Why use it.** Keep the exact layout of an Org notebook while making
headings, planning, links, properties and other fields queryable.

**Its job inside PurRDF.** The `purrdf::org` facade exposes the Org
document carrier. The kernel checks coverage and content identity.

Choose a vocabulary and bounds with `Profile::new`.
Use `analyze` to inspect a document and `project` to store its graph.
Use `decode_document` to verify an existing revision, `Document::edit`
to change fields and `author` to turn a graph of typed lines into
new Org text.

**Pairs with.** [`purrdf-markdown`](#purrdf-markdown) for Markdown sources.

**Performance page.** [OPTIMIZATIONS](../crates/org/OPTIMIZATIONS.md)

### `purrdf-mime`

**What it is.** Lossless MIME-to-RDF over unchanged caller-owned octets: headers, parts, multipart structure and attachments of a message.

**Why use it.** The original octets, including malformed headers, folding, line endings, transfer spelling, preamble and epilogue, stay immutable; invalid syntax is kept as typed `Problem` occurrences and nothing is repaired or charset-guessed. Parsing is iterative over flat part indices, with no compiled depth, count or size ceiling; every maximum is the caller's `Limits`. `decoded_attachment` returns exact decoded bytes with a content digest. Reconstruction goes through the kernel's single byte-cover law, and `decode_document` validates the cover and metadata first.

**Its job inside PurRDF.** It is the MIME cover, exposed as `purrdf::mime`; `purrdf` is its dependent. It uses the kernel's `cover` module for byte reconstruction.

**Outside PurRDF.**

- Audit a mail message with `analyze(source, &profile)` and read `Document::headers()`, `parts()` and `problems()`. You supply the message bytes and a `Profile`.
- Extract an attachment with `Document::decoded_attachment(part)` and use its digest as a dedupe key. You supply the part index.
- Quote the exact bytes of a part with `part_cover` for an evidence record. You supply the part index.

**Pairs with.** [`purrdf-json`](#purrdf-json) for the same carrier law over JSON; [`purrdf-markdown`](#purrdf-markdown) for text bodies; [`purrdf-core`](#purrdf-core) for the cover and digest it uses.

**Performance page.** [OPTIMIZATIONS](../crates/mime/OPTIMIZATIONS.md)

### `purrdf-jsonschema`

**What it is.** A native JSON Schema validator for drafts 2020-12, 2019-09 and 07.

**Why use it.** Each schema resource is evaluated in the dialect its `$schema` names, with every vocabulary, dynamic and recursive references, unevaluated keywords, and the `flag`, `basic` and `detailed` output formats. Numbers are compared and divided exactly from the lexeme the document wrote, so `0.0075` is a multiple of `0.0001`. `pattern` is read as an ECMA-262 expression, including lookaround and backreferences, under a resource budget. Nothing is fetched; the caller registers meta-schemas, and a missing one is `SchemaError::MissingMetaschema`. The crate forbids unsafe code and builds for WebAssembly.

**Its job inside PurRDF.** It validates the JSON Schemas PurRDF emits from SHACL. `helper-census` depends on it, and `purrdf-rdf` and `purrdf-shapes` use it in tests.

**Outside PurRDF.**

- Validate API payloads or config files: register meta-schemas in `Metaschemas`, compile with `Registry::compile`, then call `Schema::is_valid`. You supply the meta-schema documents, the schema and the instance.
- Report failures in a standard shape with `Schema::evaluate(...).to_json(OutputFormat::Basic)`. You supply the instance.
- Turn format checks into assertions with `Registry::set_format_assertion`. You supply the registry setting.

**Pairs with.** [`purrdf-json`](#purrdf-json) for ordered documents to validate; [`purrdf-lex`](#purrdf-lex) for the `json::Value` it consumes; [`purrdf-xsd`](#purrdf-xsd) for exact number handling; [`purrdf-shapes`](#purrdf-shapes) for the SHACL it complements.

**Performance page.** [OPTIMIZATIONS](../crates/jsonschema/OPTIMIZATIONS.md)

### `purrdf-glob`

**What it is.** Compiled, anchored Unicode glob matching with ordered pattern sets and contained filesystem expansion.

**Why use it.** A compiled `CompiledGlob` matches without allocating, under a caller-chosen work allowance, so a hostile pattern or input cannot run unbounded: exhaustion is an error and no partial decision is published. `Mode::Path` stops ordinary wildcards at a slash while whole-component `**` crosses it; `Mode::Text` lets wildcards cross slashes. A `CompiledGlobSet` returns every matching index in order, duplicates kept, from one aggregate allowance. Syntax and storage refusals are distinct. The language and work law are versioned in the shipped SPEC.

**Its job inside PurRDF.** It is exposed as `purrdf::glob` and backs the `glob`, `glob-set` and `glob-files-rdf` CLI commands. `purrdf` depends on it, and it carries its own RDF plan description module.

**Outside PurRDF.**

- Filter paths against an include or exclude list with `CompiledGlobSet::compile(&patterns, Mode::Path)` and `match_literal`. You supply the patterns, the text, a work cap and an index buffer.
- Expand a directory with `CompiledGlobSet::expand_files`. You supply a root implementing `filesystem::Source`, a work cap and an `Admission` storage account.
- Match URL paths under the `purrdf glob` command with `--surface iri-path`. You supply an explicit mode and allowance.

**Pairs with.** [`purrdf-iri`](#purrdf-iri) for IRI components; [`purrdf-lex`](#purrdf-lex) for the allocation `Admission` it shares; [`purrdf-cli`](#purrdf-cli) for the command forms.

**Performance page.** [OPTIMIZATIONS](../crates/glob/OPTIMIZATIONS.md)


## RDF core

### `purrdf-core`

**What it is.** The ring-fenced RDF 1.2 kernel: the immutable value-interned dataset IR, the read contract over it, diagnostics, canonicalization, store traits, provenance and the loss ledger.

**Why use it.** Terms are stored once and addressed by copyable `TermId`s, with triple terms, reifiers, annotations and base-direction literals first-class. Canonicalization gives a byte-deterministic line sequence and a BLAKE3 digest, so two datasets are isomorphic exactly when their documents are equal. It never depends on PyO3 and builds for `wasm32-unknown-unknown`.

**Its job inside PurRDF.** It is the crate everything else builds on. Declared by `purrdf-rdf`, `purrdf-gts`, `purrdf-sparql-eval`, `purrdf-sparql-results`, `purrdf-shapes`, `purrdf-shex`, `purrdf-entail`, `purrdf-datalog`, `purrdf-columnar`, `purrdf-slice`, `purrdf-text`, `purrdf-retrieval` and `purrdf-validate`.

**Outside PurRDF.**

- Build a small graph in code with `RdfDatasetBuilder` and `freeze`, then hash it with `try_canonical_digest_view` to get a content identity the caller can store or compare.
- Compile an XPath 2.0 or 3.1 regular expression with `xsd_regex::xpath::compile`, supplying a `Profile`, the pattern, its flags and finite `Limits`, with no dataset involved.
- Use `FastMap` and `FastSet` as fixed-key, deterministic hash collections in any program that needs reproducible iteration.

**Pairs with.** [`purrdf-rdf`](#purrdf-rdf) for the text codecs the kernel leaves out; [`purrdf-events`](#purrdf-events) for streaming into the builder; [`purrdf-gts`](#purrdf-gts) for transport; [`purrdf-sparql-eval`](#purrdf-sparql-eval) for queries over the frozen dataset.

**Performance page.** [OPTIMIZATIONS](../crates/rdf-core/OPTIMIZATIONS.md)

### `purrdf-rdf`

**What it is.** The RDF 1.2 implementation layer: native codecs for Turtle, TriG, N-Triples, N-Quads, RDF/XML, TriX, HexTuples, JSON-LD and YAML-LD, plus OKF bundles, describe, visualization, GTS adapters, and graph, tabular and research-object carriers.

**Why use it.** The parsers and serializers are first party, byte-deterministic and RDF 1.2 throughout. Reifiers and annotations survive every star-capable round trip, and a star-incapable projection drops them loudly and records the count in the loss ledger. A malformed document is a typed `RdfDiagnostic`, with a source location where the codec can give one, never a partial parse. It builds for `wasm32-unknown-unknown`.

**Its job inside PurRDF.** It is the narrow waist between stores like the GTS container and consumers such as SHACL, SPARQL and reporting, and it re-exports `purrdf-core`. Declared by `purrdf-shapes`, `purrdf-slice`, `purrdf-validate`, `purrdf-cli`, `purrdf-shacl-conformance` and the umbrella crate; the document covers, `purrdf-shex` and `purrdf-geo` use it in tests.

**Outside PurRDF.**

- Convert a document between syntaxes with `parse_dataset` and `serialize_dataset`; the caller supplies the bytes and the media types.
- Use `parse_dataset_with_language_tag_forms` when sizing readers requires written tag counts as well as the folded dataset.
- Read or write Rust resources in the default graph or one named graph with
  `resource::Mapping`, `resource::read_resource` and `resource::write_resource`.
  The caller supplies class and predicate IRIs. Native terms preserve their
  lexical form and statement metadata, and typed references follow only on
  request.
- Open a typed resource for editing with `resource::open_resource_edit`.
  Apply its planned field changes to a mutable dataset. Changed field facts
  are checked against the dataset before publication, and original claims
  stay attached to their original statements.
- Render a graph as a deterministic SVG with `viz::render_dataset_svg` over a `VizSpec`, for documentation or review.
- Export a graph to a property-graph or research-object format such as GraphML or RO-Crate through its carrier APIs, with a loss ledger of what did not carry.
- Export a published GTS snapshot dataset as the RDF 1.2 N-Quads dump that `rete build` reads, with `rete_export::export_rete_dump`, under an explicit graph selection and loss policy; the interchange contract is in [the rete interchange document](RETE_INTERCHANGE.md).

**Pairs with.** [`purrdf-core`](#purrdf-core) for the dataset it parses into; [`purrdf-gts`](#purrdf-gts) for the container it adapts; [`purrdf-validate`](#purrdf-validate) for turning its diagnostics into SARIF; [`purrdf-shapes`](#purrdf-shapes) for validating what it parses.

**Performance page.** [OPTIMIZATIONS](../crates/rdf/OPTIMIZATIONS.md)

### `purrdf-columnar`

**What it is.** A byte-deterministic, bidirectional Parquet codec that maps an RDF 1.2 dataset and its content-addressed blob store onto exactly five flat tables: terms, quads, reifiers, annotations and blobs.

**Why use it.** A graph becomes files that DuckDB, DataFrame libraries and SQL engines read directly. The native writer controls page and group targets and per-column Zstandard levels, emits statistics and page indexes, and `write_to` streams incremental chunks. It builds for `wasm32-unknown-unknown`.

**Its job inside PurRDF.** It serves the columnar export stage. Declared by the umbrella crate, which exposes it as `purrdf::columnar`, and by the Python binding. It reads datasets through `purrdf-core`.

**Outside PurRDF.**

- Hand an analyst a Parquet snapshot of a graph by calling `write` or `write_with_options` over a dataset the caller has built or parsed, then query it in DuckDB.
- Stream a large export with `write_to` into a caller-supplied sink to keep the output incremental.
- Load the five tables back into a dataset with `read` over a `ParquetFiles` the caller supplies.

**Pairs with.** [`purrdf-core`](#purrdf-core) for the dataset it maps; [`purrdf-zstd`](#purrdf-zstd) for its column compression; [`purrdf-hash`](#purrdf-hash) for the `xxh64` Bloom filters; [`purrdf-gts`](#purrdf-gts) for the blob store it carries.

**Performance page.** [OPTIMIZATIONS](../crates/columnar/OPTIMIZATIONS.md)


## Query and reasoning

### `purrdf-datalog`

**What it is.** A deterministic, wasm-clean Datalog engine: a columnar relation store (`RelationStore`) and a stratified semi-naive fixpoint. A rule set is data, a table of clauses, not a hand-written loop.

**Why use it.** It carries no ambient I/O, wall clock or RNG, so the same program over the same facts gives the same result. It supports triple and quad shapes (`ClauseAtom<3>` and the default arity four), demand-driven queries (`demand::prepare_demanded`, `evaluate_demanded`), incremental maintenance of prepared demand, and execution governors with stop signals. Because the program is data, a consumer can hash it and recompute the hash.

**Its job inside PurRDF.** The rule substrate. `purrdf-entail` declares its RDF, RDFS, OWL 2 RL and D calculi as clause programs run here, which lets a reasoning report carry a contract hash of the program that ran. `purrdf-shapes` runs SHACL rules and SPARQL 1.2 RL rule sets on it. `purrdf-validate` and the umbrella `purrdf` crate also depend on it.

**Outside PurRDF.**

- A build tool can express dependency reachability (transitive closure over "depends on" facts) as rules and call `seminaive::evaluate`; you supply the facts and clauses.
- A policy engine can use `demand::prepare_demanded` to answer a single goal such as "may this user reach this resource" without computing the full model; you supply the rules and goal.
- An audit tool can store the clause program as data and compare its contract hash across runs to prove the same rules ran; you supply the program.

**Pairs with.** [purrdf-entail](#purrdf-entail) and [purrdf-shapes](#purrdf-shapes) are its two consumers in the toolkit; [purrdf-core](#purrdf-core) supplies the term dictionary; [purrdf-hash](#purrdf-hash) supplies the digests behind contract hashes.

**Performance page.** [OPTIMIZATIONS](../crates/datalog/OPTIMIZATIONS.md)

### `purrdf-sparql-algebra`

**What it is.** The SPARQL 1.1/1.2 front end: it parses query and update text into a PurRDF-owned, RDF 1.2-native algebra (`Query`/`GraphPattern`, `Update`/`GraphUpdateOperation`). It parses and builds algebra only; evaluation lives elsewhere.

**Why use it.** Every malformed or unsupported query is a typed `ParseError`, never a partial or silently degraded parse. It covers the four query forms, property paths, `GROUP BY` and aggregates, `EXISTS`, `VALUES`, the full update family and RDF 1.2 quoted triple terms, in pure Rust that builds for WebAssembly. It saves you from binding a C parser or writing a grammar.

**Its job inside PurRDF.** The parse stage of the query stack. `purrdf-sparql-eval` consumes its algebra; `purrdf-shapes`, `purrdf-retrieval`, `purrdf-slice`, the codec crate `purrdf-rdf` and the umbrella `purrdf` crate all list it as a dependency; `purrdf-text` and `purrdf-geo` use it in tests.

**Outside PurRDF.**

- A query gateway or linter can call `SparqlParser::parse_query` or `parse_update` on user text to reject malformed or disallowed operations before they reach any store; you supply the text and an optional base IRI.
- A query-rewriting tool can inspect the returned `Query` and `GraphPattern` trees (for example to enforce that every query names a `GRAPH`) and render the result back with `pattern_to_select_query`; you supply the rewrite rules.
- An editor or CI check can use `parse_query_with` and `ParserOptions` to validate queries embedded in a repository against the prefixes and property-function rules the project allows.

**Pairs with.** [purrdf-sparql-eval](#purrdf-sparql-eval) runs the parsed algebra; [purrdf-sparql-results](#purrdf-sparql-results) serializes what it returns; [purrdf-iri](#purrdf-iri) resolves the IRIs it parses; [purrdf-lex](#purrdf-lex) supplies its tokenizer scans.

**Performance page.** [OPTIMIZATIONS](../crates/sparql-algebra/OPTIMIZATIONS.md)

### `purrdf-geo-kernel`

**What it is.** The shared geometry engine: exact rational coordinates, WKT and GeoJSON carrier codecs, topology, certified geodesy, coordinate operations, buffers, hierarchical cells and covers, and reusable spatial indexes, independent of SPARQL.

**Why use it.** Decimal coordinates are read as exact rationals, so planar orientation, intersection, winding and DE-9IM decisions use integer and rational arithmetic rather than floats. Operations return typed refusals for precision, work, memory and reference-configuration limits rather than a false result. `make geo-determinism` replays frozen controls on native, portable wasm and SIMD wasm, so the same inputs give the same answers across targets.

**Its job inside PurRDF.** The geometry layer under GeoSPARQL. `purrdf-geo`, `purrdf-sparql-eval` and `purrdf-validate` depend on it.

**Outside PurRDF.**

- A mapping tool can call `wkt::parse` or `geojson::parse` to read geometry text into a `GeometryLiteral` and `wkt::write_exact` to write it back without rounding; you supply the text and a default `Crs`.
- A GIS data check can call `measure::area`, `measure::length` and `measure::distance` for exact planar results; you supply the parsed geometries.
- A cadastral or zoning tool can prepare two literals with `PreparedGeometry::from_literal` and call `atlas::relate` to get an intersection matrix for overlap and adjacency rules; you supply the literals, a `GeoProfile` and a `MetricContext`.

**Pairs with.** [purrdf-geo](#purrdf-geo) is its compatibility facade; [purrdf-sparql-eval](#purrdf-sparql-eval) registers its functions; [purrdf-retrieval](#purrdf-retrieval) ranks spatial results; [purrdf-xsd](#purrdf-xsd) supplies exact arithmetic.

**Performance page.** [OPTIMIZATIONS](../crates/geo-kernel/OPTIMIZATIONS.md)

### `purrdf-sparql-eval`

**What it is.** The native multiset SPARQL evaluator. It runs the algebra from `purrdf-sparql-algebra` over a `purrdf-core` `DatasetView`.

**Why use it.** It evaluates entirely in interned `TermId` space, so constants resolve once and solutions compare as integers. Time and entropy are caller-selectable (`QueryOptions::with_now`, `with_entropy_seed`), so a run is reproducible and carries a run identity over the query, parameters and effective coordinates. `prepare_query` produces a reusable `PreparedQuery`, and a governor can be charged across many queries. Property functions let text, geo and vector retrieval extend it.

**Its job inside PurRDF.** The execution stage. `purrdf-text`, `purrdf-retrieval`, `purrdf-shapes`, `purrdf-geo` and `purrdf-hnsw` depend on it, as do `purrdf-rdf`, `purrdf-validate`, the C, WebAssembly and Python bindings, and the `purrdf` command; `purrdf-toml`, `purrdf-json` and `purrdf-mime` use it in tests.

**Outside PurRDF.** It needs a `DatasetView`, so each use below supplies one built in memory.

- A configuration or inventory tool can load its own records into an in-memory dataset and use `prepare_query` once and run the `PreparedQuery` per request to get a typed query language over them; you supply the dataset and query text.
- A service can open a SELECT cursor with `open_select_cursor` (or `open_select_cursor_fallible_view` over a paged source) and call `write_results` to stream the answer as SPARQL Results JSON, XML, CSV or TSV with serialization overhead of one row (the cursor's own evaluation working set is separate); you supply the sink.
- A test harness can pin `QueryOptions::with_now` and `with_entropy_seed` to make queries that use `NOW()` and `RAND()` repeat byte for byte; you supply the fixed values.
- A service that runs many untrusted queries can use `query_prepared_governed_in_operation` to charge one governor across them; you supply the limits.

**Pairs with.** [purrdf-sparql-algebra](#purrdf-sparql-algebra) parses for it; [purrdf-sparql-results](#purrdf-sparql-results) serializes its answers; [purrdf-text](#purrdf-text) and [purrdf-geo](#purrdf-geo) plug into it as property functions; [purrdf-hnsw](#purrdf-hnsw) reuses its nearest-neighbour kernels.

**Performance page.** [OPTIMIZATIONS](../crates/sparql-eval/OPTIMIZATIONS.md)

### `purrdf-sparql-results`

**What it is.** The results boundary of the SPARQL stack. It turns a `SparqlResult` (SELECT solutions, ASK boolean or CONSTRUCT graph) into SPARQL Results JSON, XML, CSV or TSV, and reads JSON and XML results back. `SolutionsWriter` writes a SELECT one row at a time, so a caller holding rows from a cursor never builds a `SparqlResult`.

**Why use it.** Output is byte-deterministic, and the row-at-a-time writer produces the same bytes as the resident one. The support matrix is enforced: XML rejects CONSTRUCT graphs, and CSV and TSV reject ASK and CONSTRUCT, each as a typed `Error::Format`. A lossy projection is reported through `SerializeOutcome::provenance_dropped` rather than hidden. It adds a provenance extension anchored under a caller-supplied `ProvenanceNamespace`, so PurRDF mints no vocabulary.

**Its job inside PurRDF.** The output stage. `purrdf-sparql-eval`, `purrdf-validate`, the C and WebAssembly bindings, the `purrdf` command and `purrdf-conformance-kit` depend on it; `purrdf-text` and `purrdf-rdf` use it in tests.

**Outside PurRDF.**

- A web service can call `serialize` with `SparqlResultsFormat::Json` to answer SPARQL clients with the W3C wire format; you supply the `SparqlResult`.
- A service answering from a very large store can open a `purrdf-sparql-eval` SELECT cursor and call `write_results` on it, or drive `SolutionsWriter` row by row itself, to stream JSON, XML, CSV or TSV into a socket or file with serialization overhead of one row; you supply the cursor or the rows.
- A reporting tool can call `to_csv` or `to_tsv` to export query answers to spreadsheets with a defined, deterministic byte layout; you supply the result.
- A client can call `from_json` or `from_xml` to parse results returned by any other SPARQL endpoint into solutions; you supply the response bytes.

**Pairs with.** [purrdf-sparql-eval](#purrdf-sparql-eval) produces the results it writes; [purrdf-sparql-algebra](#purrdf-sparql-algebra) is the query side of the same stack; [purrdf-lex](#purrdf-lex) supplies its JSON and XML readers; [purrdf-iri](#purrdf-iri) handles the IRIs it reads.

**Performance page.** [OPTIMIZATIONS](../crates/sparql-results/OPTIMIZATIONS.md)

### `purrdf-shapes`

**What it is.** The native SHACL 1.2 validator and rules engine. It covers SHACL 1.2 Core, the SPARQL Extensions, Node Expressions and Inference Rules, and the SPARQL 1.2 RL rule language.

**Why use it.** It evaluates every constraint component the SHACL 1.2 vocabulary declares, plus the 1.2 targets, computed values and reifier shapes, on PurRDF's own IR and SPARQL engine with no external library. The older SHACL-AF spelling and the `shnex:` spelling parse to one representation. The engine core is free of PyO3 and links as a plain Rust library.

**Its job inside PurRDF.** The validation stage after parsing. `purrdf-validate`, `purrdf-shacl-conformance`, the Python binding, the WebAssembly binding and the umbrella `purrdf` crate depend on it; `purrdf-geo` and the `purrdf` command use it in tests. It runs its rules on `purrdf-datalog`.

**Outside PurRDF.**

- A data pipeline can run `validate_complete_dataset` as a quality gate on incoming records and fail the build on a violation report; you supply the data and a shapes graph.
- A rule author can use `purrdf_shapes::srl` to parse, check, stratify and run SPARQL 1.2 RL rule sets that derive new facts from data; you supply the rules.
- An LLM or ingestion workflow can treat extracted statements as claims and validate them against `PreparedShapes` before accepting them; you supply the shapes.
- A Rust service can generate typed resource models from its SHACL shapes with `rust_model::compile_rust_models`: you choose the storage of each field, and the generator refuses a field it cannot store faithfully at the original shape and path. Original SHACL validation stays available through `validate_resource_graph`.
- A Rust service that already has a resource mapping can emit its SHACL with `rust_model::emit_resource_shapes`; you supply the shape identities and any cross-field constraints.

**Pairs with.** [purrdf-shex](#purrdf-shex) is the alternative schema language; [purrdf-datalog](#purrdf-datalog) runs its rules; [purrdf-sparql-eval](#purrdf-sparql-eval) evaluates its SPARQL constraints; [purrdf-entail](#purrdf-entail) closes data before validation when you want inferred types.

**Performance page.** [OPTIMIZATIONS](../crates/shapes/OPTIMIZATIONS.md)

### `purrdf-shex`

**What it is.** The ShEx 2.1 engine: ShExC and ShExJ schema parsing, structural checks and shape-map validation over the `purrdf-core` dataset IR.

**Why use it.** It is gated against the vendored shexTest 2.1.0 suite (every attempted validation entry passes). Every malformed schema is a typed `ShexError`; matcher exhaustion is `ValidationError::MatcherWork`, never a conformance verdict, and `MatcherLimits` bound the work. Pattern law is selected explicitly (XPath F&O 2.0 or 3.1), and RDF 1.2 reifiers and annotations are part of a focus node's neighbourhood.

**Its job inside PurRDF.** The ShEx validation stage. Only the umbrella `purrdf` crate (as `purrdf::shex`) and the Python binding depend on it.

**Outside PurRDF.**

- A schema toolchain can call `parse_shexc` then `to_shexj` to convert ShEx between compact and JSON syntax; you supply the schema text.
- A schema review check can run `check_structure` to reject dangling references, label collisions and unstratified negation before a schema is published; you supply the parsed schema.
- A validation job can call `validate` or `XPathValidator::validate` with a shape map and `ValidationOptions` to bound matcher work; you supply the graph and shape map.

**Pairs with.** [purrdf-shapes](#purrdf-shapes) is the SHACL alternative; [purrdf-lex](#purrdf-lex) supplies its JSON layer; [purrdf-iri](#purrdf-iri) resolves its `BASE`; [purrdf-xsd](#purrdf-xsd) validates datatype lexical forms.

**Performance page.** [OPTIMIZATIONS](../crates/shex/OPTIMIZATIONS.md)

### `purrdf-entail`

**What it is.** Native, WebAssembly-clean entailment over the `RdfDataset` IR: RDF, RDFS, OWL 2 RL, datatype (D), OWL-Direct (open-world OWL DL) and RIF regimes behind one facade, with no external reasoner.

**Why use it.** `materialize(ds, plan)` always returns a closure and a `ReasoningReport`; the report is not optional, and it names the clauses that ran by contract hash. The OWL DL `Reasoner` returns each answer as a `Certified<T>` with a completeness certificate, and `Reasoner::with_proofs` adds a replayable proof. `RdfsSession` can pause and resume under cumulative limits. The crate also does module extraction (`extract_module`) and OWL 2 profile certification (`profile`).

**Its job inside PurRDF.** The inference stage. `purrdf-validate`, the `purrdf` command, `purrdf-sparql-conformance` and the umbrella `purrdf` crate depend on it. It evaluates its calculi on `purrdf-datalog`.

**Outside PurRDF.**

- An ontology maintainer can call `profile` on a draft ontology to learn whether it is provably in OWL 2 EL, QL, RL or DL before choosing a reasoner; you supply the ontology.
- A knowledge-base tool can call `Reasoner::new(ds)` for consistency checking and classification of a class hierarchy; you supply the axioms.
- A release step can call `extract_module` with a signature to cut a reusable fragment out of a large ontology; you supply the term set.

**Pairs with.** [purrdf-datalog](#purrdf-datalog) executes its rules; [purrdf-shapes](#purrdf-shapes) validates the closure; [purrdf-sparql-eval](#purrdf-sparql-eval) queries it; [purrdf-slice](#purrdf-slice) organizes the ontology it reasons over.

**Performance page.** [OPTIMIZATIONS](../crates/entail/OPTIMIZATIONS.md)

### `purrdf-slice`

**What it is.** The slice catalog for ontology and vocabulary repositories organized as `slices/<group>/<name>/` directories, each described by a `manifest.ttl`.

**Why use it.** Slice identity comes from the manifest, not the directory name. It checks that every declared term has exactly one owning slice, records dependency edges with evidence, rejects forbidden edges (extension slices may depend only on core) and offers machine-applicable fix suggestions. Artifacts get deterministic, content-addressed digests and cache keys. The vocabulary is yours: `SliceVocab` has no `Default`, so PurRDF fabricates no terms.

**Its job inside PurRDF.** The repository-structure stage for ontology work. `purrdf-shapes`, the Python binding and the umbrella `purrdf` crate depend on it.

**Outside PurRDF.**

- A vocabulary repository's CI can call `SliceCatalog::discover` with a `SliceVocab::for_namespace` of its own namespace to list slices and fail on a broken manifest; you supply the repository root and namespace.
- A documentation job can walk `records()` to build a per-slice index page; you supply the output template.
- An incremental build can use the artifact digests and cache keys to skip slices whose inputs did not change; you supply the cache store.

**Pairs with.** [purrdf-shapes](#purrdf-shapes) validates slice content; [purrdf-entail](#purrdf-entail) reasons over a slice set; [purrdf-iri](#purrdf-iri) handles the slice IRIs; [purrdf-hash](#purrdf-hash) provides the digests behind content addressing.

**Performance page.** [OPTIMIZATIONS](../crates/slice/OPTIMIZATIONS.md)

### `purrdf-hnsw`

**What it is.** A deterministic approximate-nearest-neighbour index: the HNSW algorithm with the random number generator removed. Levels and the build schedule are pure functions of the input.

**Why use it.** A rebuild over the same vectors reproduces the same graph, regardless of insertion order or thread count. The build keeps every row reachable and selects diverse neighbours. Distances use `purrdf_core::distance::Exact`, which gives the same bits on every target, and `HnswError::FloatEnvironment` refuses a thread whose float environment is not IEEE. The README states that two mature Rust HNSW crates were rejected because their level assignment draws from an entropy-seeded generator.

**Its job inside PurRDF.** The vector search stage that fills the PURREMB approximate-nearest-neighbour slot. It reuses `purrdf-sparql-eval`'s kernels, and only the umbrella `purrdf` crate depends on it.

**Outside PurRDF.**

- A search feature can build a `VectorMatrix` from embedding rows with `VectorMatrix::from_rows`, call `build`, and answer `search_vector` queries; you supply the vectors, a `DistanceMetric` and `Params`.
- A reproducible-build pipeline can rebuild an index from the same vectors, compare the `canonical_image` bytes, then reload a stored image with `HnswIndex::decode`; you supply the stored image and its matrix.
- A recommender can use `search_batch` to answer many nearest-row lookups in one call; you supply the row numbers.

**Pairs with.** [purrdf-sparql-eval](#purrdf-sparql-eval) owns the distance kernels it consumes; [purrdf-retrieval](#purrdf-retrieval) fuses vector results with text and spatial results; [purrdf-text](#purrdf-text) is the lexical producer; [purrdf-core](#purrdf-core) supplies the exact arithmetic.

**Performance page.** [OPTIMIZATIONS](../crates/hnsw/OPTIMIZATIONS.md)

### `purrdf-text`

**What it is.** The in-memory full-text index. It reads RDF 1.2 literals from a frozen dataset, analyzes them through an explicit Unicode and dictionary profile, and answers ranked queries with exact BM25F scores.

**Why use it.** Scoring uses base-10 fixed-point arithmetic with twelve fractional digits and no floating point (the crate denies `clippy::float_arithmetic`), so rankings are identical on every target. It offers scoped accent folding, English stemming, phrase and substring matching and a separate Han-character producer. It reaches SPARQL through the property-function seam under IRIs you supply; with none, configuration is a typed error. `TextIndexConfig::<GraphFree>::for_triples` indexes a graph-free corpus.

**Its job inside PurRDF.** The lexical producer. `purrdf-retrieval` and the umbrella `purrdf` crate depend on it; it depends on `purrdf-core`, `purrdf-sparql-eval`, `purrdf-xsd`, `purrdf-lex` and `purrdf-hash`.

**Outside PurRDF.** It reads a dataset, so each use supplies one built from your own records.

- A documentation site can put page titles and bodies into a dataset built with `TripleDatasetBuilder` as literals and use `TextIndex` to rank search hits reproducibly; you supply the records and an analyzer profile.
- A test suite can compare `rank_partition` scores exactly across platforms because the arithmetic is fixed-point; you supply the index, a partition and the query terms.
- A log or ticket search can build a `SurfaceIndex` with `from_texts` and call `substring_report` or `phonetic`; you supply the analyzer and the texts.

**Pairs with.** [purrdf-retrieval](#purrdf-retrieval) fuses its rankings with other producers; [purrdf-sparql-eval](#purrdf-sparql-eval) exposes it to queries; [purrdf-hnsw](#purrdf-hnsw) is the vector counterpart; [purrdf-lex](#purrdf-lex) supplies Unicode normalization.

**Performance page.** [OPTIMIZATIONS](../crates/text/OPTIMIZATIONS.md)

### `purrdf-retrieval`

**What it is.** The composition layer over ranked producers: pure-data retrieval plans with a canonical, domain-separated BLAKE3 identity, driven by caller-supplied producers, strata and weights.

**Why use it.** One request becomes one plan, then compiled units, ranked streams and a fused answer: `plan`, `compile`, `execute` and `fuse`, with `search` defined as their composition. The planner opens no store, file or clock; depths are derived from recorded inputs and `Plan::certify` rechecks them. Selectivity is parts per million, never a float, and a request term nobody can serve is reported as an `UnservedTerm`, never dropped.

**Its job inside PurRDF.** The top of the retrieval stack, combining lexical, vector, spatial, temporal, numeric and entity-seed producers. Only the umbrella `purrdf` crate depends on it; it depends on `purrdf-text`, `purrdf-sparql-eval` and `purrdf-sparql-algebra`.

**Outside PurRDF.**

- A search service can call `fuse` with a `FusionProfile` to merge ranked lists from separate engines into one answer; you supply the streams and weights.
- An explainability tool can use `plan` and `Plan::explain_depth` to show why a producer was selected or rejected; you supply the registry and `Statistics`.
- A cache layer can key results on the canonical identity of the plan; you supply the cache.

**Pairs with.** [purrdf-text](#purrdf-text) is the lexical producer; [purrdf-hnsw](#purrdf-hnsw) the vector one; [purrdf-geo-kernel](#purrdf-geo-kernel) the spatial one; [purrdf-sparql-eval](#purrdf-sparql-eval) executes its compiled units.

**Performance page.** [OPTIMIZATIONS](../crates/retrieval/OPTIMIZATIONS.md)

### `purrdf-geo`

**What it is.** The GeoSPARQL compatibility facade. It re-exports `purrdf-geo-kernel` through the established Rust paths and exposes the evaluator's `functions` and `relation` modules.

**Why use it.** Existing import paths keep working while the geometry lives in the kernel and registration lives in the evaluator. Standard WKT and GeoJSON use WGS 84 longitude and latitude, `GeoProfile` supplies extra references and coordinate-operation chains, and missing required configuration is a typed refusal. Argument errors follow SPARQL expression-error behavior.

**Its job inside PurRDF.** The GeoSPARQL entry point for Rust callers. Only the umbrella `purrdf` crate depends on it; it depends on `purrdf-geo-kernel` and `purrdf-sparql-eval`.

**Outside PurRDF.**

- A Rust service that already imports the facade can keep using its paths while calling the kernel's `wkt::parse` and `measure::area`; you supply geometry text.
- A GeoSPARQL endpoint can use the `functions` module's standard scalar registrations by installing the native SPARQL engine; you supply the dataset and query.
- A project with a custom reference system can supply a `GeoProfile` for its coordinate-operation chain rather than relying on a default; you supply the chain.

**Pairs with.** [purrdf-geo-kernel](#purrdf-geo-kernel) holds the implementation; [purrdf-sparql-eval](#purrdf-sparql-eval) executes the queries; [purrdf-sparql-algebra](#purrdf-sparql-algebra) parses them; [purrdf-retrieval](#purrdf-retrieval) combines spatial hits with other signals.

**Performance page.** [OPTIMIZATIONS](../crates/geo/OPTIMIZATIONS.md)


## Bindings and tools

### `purrdf` (umbrella crate)

**What it is.** The umbrella crate and the single dependency a downstream needs: it re-exports the RDF implementation at its root and every other published crate under a stable module such as `purrdf::sparql`, `purrdf::shapes`, `purrdf::gts` and `purrdf::columnar`.

**Why use it.** One dependency gives the whole toolkit with identical behavior in Rust, Python, WebAssembly and C. There are no Cargo feature flags, so every consumer gets the same byte-identical semantics, and anything a consumer legitimately imports is reachable from `purrdf` alone.

**Its job inside PurRDF.** It is the entry point for applications. Declared by `purrdf-cli`, `purrdf-wasm`, `purrdf-sparql-conformance` and the Python binding, which carry it into the command line, WebAssembly and Python.

**Outside PurRDF.**

- Add `purrdf` as the one dependency for a service that parses, validates and queries RDF, using `parse_dataset` and the `purrdf::sparql` and `purrdf::shapes` modules over data the caller supplies.
- Use `purrdf::iri`, `purrdf::xsd` and `purrdf::events` for the small foundations without reaching into sub-crates.
- Call `query_with_entailment` to query under a chosen entailment regime, supplying the query, the dataset and the regime.

**Pairs with.** [`purrdf-rdf`](#purrdf-rdf) for the codecs it re-exports; [`purrdf-sparql-eval`](#purrdf-sparql-eval) for queries; [`purrdf-shapes`](#purrdf-shapes) for validation; [`purrdf-gts`](#purrdf-gts) for transport.

**Performance page.** [OPTIMIZATIONS](../crates/purrdf/OPTIMIZATIONS.md)

### `purrdf-validate`

**What it is.** The SARIF 2.1.0 reporting boundary and the shared string-in, string-out layer that the C, WebAssembly and Python bindings route through.

**Why use it.** The kernel stays structured but SARIF-free; this crate maps diagnostics and SHACL results to a source-traced, byte-deterministic SARIF log through a hand-rolled model, with no heavyweight SARIF dependency. One implementation serves every host, so SHACL validation, entailment, regime materialization, rule application, and shapes linting behave the same in each. Missing `owl:imports` are refused with a typed error rather than validated without them, and a refusal never yields a partial conformance verdict. It also defines the four versioned secure profiles (hostile document ingestion, hostile query execution, offline reasoning, authenticated GTS import): finite budgets and a network policy a caller selects by identifier and version, the same on every host.

**Its job inside PurRDF.** It is the host boundary exposed as `purrdf::validate`. `purrdf`, `purrdf-cli`, `purrdf-capi`, `purrdf-wasm`, the Python binding and `purrdf-sparql-conformance` depend on it. It builds on `purrdf-shapes`, `purrdf-entail` and `purrdf-yaml`.

**Outside PurRDF.**

- Gate a CI job with `validate_to_sarif_string(shapes, None, data, &SarifOptions::default(), &[])`, which uploads straight to code scanning. You supply Turtle text for shapes and data.
- Certify a shapes file before release with `lint_shapes_ttl`. You supply the Turtle text.
- Admit an authorized site release with `site::Release::admit`. Supply the signed Files archive, publisher, policy, SHACL contract and read limits.
- Bound a hostile query with `SecureProfile::select("purrdf-secure-query-execution", 1)`, then `admit` and `governor_parts`. You supply any lowered budgets.
- Build SARIF from your own findings with `SarifLog::single_run` and `to_json_pretty`. You supply the run contents.

**Pairs with.** [`purrdf-shapes`](#purrdf-shapes) for the validation engine behind it; [`purrdf-entail`](#purrdf-entail) for the regimes it materializes; [`purrdf-yaml`](#purrdf-yaml) for YAML sources; [`purrdf-cli`](#purrdf-cli) for the command that prints its output.

**Performance page.** [OPTIMIZATIONS](../crates/validate/OPTIMIZATIONS.md)

### `purrdf-args`

**What it is.** The declarative command-line argument parser behind the `purrdf` command: each command is a `Spec` of `Arg` declarations, and one declaration drives parsing, `--help`, `--version` and the legal values of a usage error.

**Why use it.** It takes arguments as `OsString` from the caller and reads no environment variable, file or terminal, so the same arguments give the same outcome on every host, including `wasm32-unknown-unknown`. A refusal is a typed `Outcome` carrying the complete diagnostic. It has no dependencies and no procedural macro.

**Its job inside PurRDF.** It is the parser `purrdf-cli` declares its command tree with, so no argument-parsing package is linked. The crate is not published.

**Pairs with.** [`purrdf-cli`](#purrdf-cli) for the command tree declared with it.

**Performance page.** [OPTIMIZATIONS](../crates/args/OPTIMIZATIONS.md)

### `purrdf-cli`

**What it is.** The `purrdf` command runs RDF pipelines and serves approved assets from signed site archives.

**Why use it.** It is a thin shell over the same engines the libraries expose, so a shell script gets byte-for-byte the behavior of the Rust, Python, WebAssembly and C surfaces. It reads and writes nine native syntaxes plus the pack container, infers formats from extensions, uses `-` for stdin and stdout, and offers a global `--loss-ledger` flag that records what a conversion, projection or lift could not carry.

**Its job inside PurRDF.** It is the end-user binary of the workspace. No other workspace crate depends on it; it depends on `purrdf-rdf`, `purrdf-sparql-eval`, `purrdf-sparql-results`, `purrdf-entail`, `purrdf-validate` and the umbrella `purrdf` crate, it reads its own command line with the `purrdf-args` table-driven parser, so no argument-parsing package is linked, and it is native-only because it memory-maps pack files.

**Outside PurRDF.** The tool operates on files and provides a local HTTP listener.

- Run [`purrdf serve`](../crates/cli/README.md#serve) behind a trusted proxy to host separate site origins from one signed release.

- On Linux, use the library module `files_host` to stage a checked Files tree and recover an interrupted replacement. Supply a pinned parent, exclusive custody and durable storage for the journal.

- A build pipeline can run `purrdf convert` to normalize Turtle, N-Triples, JSON-LD or RDF/XML files to one deterministic syntax before diffing or hashing them; the user supplies the files.
- A data-quality job can run `purrdf validate` with a SHACL shapes file, or `purrdf shex` with a ShEx schema and shape map, and fail a build on a nonconforming graph.
- An analyst can run `purrdf query` with a SPARQL file against any supported source and choose the results format with `--results-format`.
- Use [`purrdf shape`](../crates/cli/README.md#shape) to share aggregate sizing figures without sharing RDF terms or source paths.

**Pairs with.** [`purrdf-shapes`](#purrdf-shapes) for the `validate` and `shapes lint` subcommands, [`purrdf-sparql-eval`](#purrdf-sparql-eval) for `query` and `update`, [`purrdf-entail`](#purrdf-entail) for `reason` and `entails`, [`purrdf-gts`](#purrdf-gts) for pack containers.

**Performance page.** [OPTIMIZATIONS](../crates/cli/OPTIMIZATIONS.md)

### `purrdf-wasm`

**What it is.** The `wasm32` build of the PurRDF engine, an in-memory RDF 1.2 store for browsers and Node, published to npm as `@blackcatinformatics/purrdf` and surfaced through the RDF/JS interfaces (`DataFactory`, `Dataset`, `Stream` and `Sink`).

**Why use it.** It runs the one engine in a JavaScript runtime with no server and no toolchain. Its `DataFactory` carries the RDF 1.2 terms that stock RDF/JS libraries lack: quoted triples through `quotedTriple` and base-direction literals through `directionalLiteral`. It also provides parse and serialize for several syntaxes, `Dataset.canonicalize()` and `Dataset.isomorphic(other)`, governed query evaluation with ceilings and a cancellation token, and SHACL validation entries.

**Its job inside PurRDF.** It is the WebAssembly surface of the umbrella `purrdf` crate. No workspace crate depends on it; the `wasm-link` tool rewrites its built module after `wasm-opt`, and the playground runs this build.

**Outside PurRDF.** It needs only a JavaScript host.

- A web page can call `Dataset.parse` and `Dataset.serialize` to convert user-supplied Turtle, TriG, N-Quads, RDF/XML or JSON-LD client-side.
- A test suite can compare two graphs for equality up to blank-node relabeling with `Dataset.isomorphic(other)`, or hash a graph's `Dataset.canonicalize()` output.
- A browser tool can run `QueryEngine.queryGoverned` over a user-supplied dataset with `fuel`, `deadlineMs` and `maxAnswers` ceilings, so a runaway query returns an outcome rather than freezing the tab.

**Pairs with.** [`wasm-link`](#wasm-link) for the post-link rewrite of the module, [`purrdf`](#purrdf-umbrella-crate) for the engine it compiles, [`purrdf-capi`](#purrdf-capi) for the sibling native host surface, [`purrdf-validate`](#purrdf-validate) for the string boundary.

**Performance page.** [OPTIMIZATIONS](../crates/rdf-wasm/OPTIMIZATIONS.md)

### `purrdf-capi`

**What it is.** `libpurrdf`, the C ABI of PurRDF: a `cdylib` and `staticlib` with a committed header `include/purrdf.h`, built directly with Cargo.

**Why use it.** It gives a C or FFI host the whole semantic engine through one shared library: parse and serialize, pattern iteration, copy-on-write mutation, SPARQL, SHACL, entailment and GTS container round-trip. It statically reuses `purrdf-gts`, so one library reads and writes `.gts` containers, and the committed header is the ABI contract that CI checks for drift. Errors carry codes and structured JSON through the `purrdf_error_*` functions, and results are caller-owned handles freed with `purrdf_buffer_free` and `purrdf_dataset_free`.

**Its job inside PurRDF.** It is the C surface of the engine, beside the Rust, Python and WebAssembly surfaces. No workspace crate depends on it, and it is never published to crates.io.

**Outside PurRDF.** It needs only a C toolchain and `pkg-config`.

- A C, C++, Go or Swift program can call `purrdf_parse` and `purrdf_quads_for_pattern` to read RDF into its own process.
- A service in any FFI-capable language can call `purrdf_project` to turn a graph into canonical LPG CSV, GraphML, CSVW or RO-Crate archives, supplying the profile-tagged JSON configuration.
- A tool can call `purrdf_from_gts_authenticated_v1` to admit a `.gts` file only after caller-pinned keys and an expected head pass.

**Pairs with.** [`purrdf-gts`](#purrdf-gts) for the container it links, [`purrdf-shapes`](#purrdf-shapes) for SHACL, [`purrdf-entail`](#purrdf-entail) for entailment, [`purrdf-wasm`](#purrdf-wasm) for the other host surface.

**Performance page.** [OPTIMIZATIONS](../crates/rdf-capi/OPTIMIZATIONS.md)

### `purrdf` (Python package)

**What it is.** The Python surface of PurRDF, installed with `pip install purrdf`; wheels bundle the native extension `purrdf_native` and need Python 3.13 or later.

**Why use it.** It brings the same byte-identical semantics as the other surfaces to Python, including triple terms, reifiers and base-direction literals that most incumbent libraries do not carry. One package covers `purrdf.parse` with `purrdf.RdfFormat`, a mutable `purrdf.Store`, SPARQL, SHACL through `purrdf.shapes`, ShEx through `purrdf.shex`, entailment regimes, description-logic services and graph, tabular and research-object projection carriers. Every codec is first-party with byte-deterministic output.

**Its job inside PurRDF.** It is the Python binding over the engine, built from the `purrdf-python` crate and published to PyPI rather than crates.io. The opt-in `purrdf-rdflib` shadow distribution re-exports its `purrdf.compat.rdflib` module.

**Outside PurRDF.** It needs only Python.

- A data-engineering script can call `purrdf.parse` with a `purrdf.RdfFormat` to read an RDF file, and `purrdf.to_json_ld` to publish it.
- A CI check can call `shapes.validate(shapes_ttl=..., data_nt=...)` and read the returned report.
- A catalog tool can use `purrdf.CompiledJsonLdContext` and `purrdf.serialize_jsonld` to emit JSON-LD under its own prefix map, supplying the options document.

**Pairs with.** [`purrdf-rdflib`](#purrdf-rdflib) for running `import rdflib` code on it, [`purrdf-shapes`](#purrdf-shapes) for the SHACL engine behind `purrdf.shapes`, [`purrdf-shex`](#purrdf-shex) for `purrdf.shex`, [`purrdf-entail`](#purrdf-entail) for the entailment regimes.

**Performance page.** [OPTIMIZATIONS](../bindings/python/OPTIMIZATIONS.md)

### `purrdf-rdflib`

**What it is.** A thin, pure-Python distribution that claims the top-level `rdflib` import name and re-exports `purrdf.compat.rdflib`, installed with `pip install purrdf[rdflib]`.

**Why use it.** Third-party code that does a literal `import rdflib` runs on PurRDF with no source change, for example `rdflib.Graph().parse(...)` and `from rdflib import URIRef, Literal`. It holds no engine code of its own.

**Its job inside PurRDF.** It is a compatibility shim over the `purrdf` Python package. It ships separately from the main wheel because it and the real `rdflib` must never share an environment, and PurRDF's own differential oracle needs the real one.

**Outside PurRDF.** It needs an environment without real `rdflib`.

- A team can switch an existing rdflib-based application to the native engine by installing the shadow, without editing imports.
- A container image for a legacy pipeline can ship the shadow so that every transitive `import rdflib` resolves to PurRDF.
- A migration can use the shadow first and then move hot paths to the native `purrdf` API.

**Pairs with.** [`purrdf` (Python package)](#purrdf-python-package) for the surface it re-exports.

**Performance page.** [OPTIMIZATIONS](../bindings/python-rdflib-shadow/OPTIMIZATIONS.md)

### `wasm-link`

**What it is.** The post-link rewriter of the PurRDF wasm package. It runs after `wasm-opt` on `purrdf_wasm_bg.wasm` and appends the code that makes two asynchronous-lane guarantees properties of the module itself.

**Why use it.** A resumed job runs on its own shadow-stack pointer, and an instance that trapped refuses every later call. Both are enforced structurally in the module's code rather than by the JavaScript around it. It uses a first-party binary reader that preserves original bytes, refuses unknown constructs, validates input and output with Binaryen 130's `wasm-opt`, and offers `--check` to prove an already-linked module still has every property.

**Its job inside PurRDF.** `make wasm-pkg` runs it last on the `purrdf-wasm` build. No crate depends on it and it is never published.

**Outside PurRDF.** It targets Rust-built wasm-bindgen modules.

- A project that runs several suspendable jobs on one wasm instance can use it to give each its own shadow-stack pointer; it needs a module that imports the suspend function and Binaryen on `PATH`.
- A release pipeline can run `--check` to verify that a shipped module still carries the poison gate.

**Pairs with.** [`purrdf-wasm`](#purrdf-wasm) for the module it rewrites, [`helper-census`](#helper-census) for the `--wasm-imports` check on built modules, [`purrdf-stack`](#purrdf-stack) for stack-size handling in computations, [`purrdf-testkit`](#purrdf-testkit) for the wasm test harness.

**Performance page.** [OPTIMIZATIONS](../crates/wasm-link/OPTIMIZATIONS.md)

### `helper-census`

**What it is.** The workspace's structural census and repository-hygiene tool, a host binary named `helper-census`.

**Why use it.** It finds functionality written more than once: isomorphic function bodies, thin forwarders, integer constants compared by value and hex tables. It checks them against `helpers-ledger.toml`, which names the one home of each shared job. The same binary hosts other gates as modes: `--cargo-policy` (the toolchain pin, effective build profiles, banned dependencies and the dependency ledger, the crate layering and ring-fence, and the CI test shards), `--no-features`, `--non-rust-ratchet`, `--glossary-gate`, `--workflow-security`, `--wasm-imports`, `--build-dir-sizes` (a report of compilation-unit artifact size per package), `--python-binding-tests`, `--check-job-homes` and `--self-test`.

**Its job inside PurRDF.** The source inventory serves `make check`, the commit hook and CI. Use `--source-policy` for shared helpers, hash domains, reference resolution, scanner terminals, serializer rewinds and thread locals. It is never published, and no crate depends on it as a library.

**Outside PurRDF.** It reads a Rust workspace plus its ledger.

- A Rust workspace can adopt `--check` with its own ledger to refuse a second copy of a shared helper.
- A repository can run `--non-rust-ratchet` with `--merge-base-with` to keep new tooling in Rust, or `--wasm-imports FILE` to prove a WebAssembly module imports nothing.
- A project can run `--workflow-security` to refuse mutable third-party actions in privileged CI jobs.
- A Cargo workspace can read its effective build profiles from Cargo's unit graph, as `--cargo-policy build-profiles` does, rather than trusting its manifest.

**Pairs with.** [`purrdf-hash`](#purrdf-hash) for the zero-dependency home of shared kernels it polices, [`purrdf-testkit`](#purrdf-testkit) for its own tests, [`wasm-link`](#wasm-link) for the sibling host build tool, [`purrdf-conformance-kit`](#purrdf-conformance-kit) for the sibling quality gates.

**Performance page.** [OPTIMIZATIONS](../crates/helper-census/OPTIMIZATIONS.md)

### `purrdf-bench`

**What it is.** Unpublished benchmark tooling that generates deterministic corpora: `bench-corpus` for the scale corpus, `lubm-corpus` for a native university workload and `lubm-check` for verifying one.

**Why use it.** Every IRI is minted from its index under a fixed seed across five deliberately adversarial classes (front-codable, long zero-padded numeric, raw-Han Chinese, host-scattered, very long), so no dictionary trick flatters a capacity claim. Shard `k` of `n` emits exactly its slice and the concatenation of all shards is byte-identical to one whole run. The corpus always contains RDF 1.2 reifier rows, typed and language-tagged literals and blank nodes, and `--manifest` reports the profile without generating data.

**Its job inside PurRDF.** It feeds the report-only scale-corpus lane (`scripts/scale-corpus.sh`, `make scale-corpus`). No workspace crate depends on it.

**Outside PurRDF.** It produces N-Quads and N-Triples that any loader can read.

- A team can generate a reproducible million-quad N-Quads file with `bench-corpus --quads 1000000 --iris 100000 --out corpus.nq` to test another triple store's import.
- A CI job can run shards in parallel (`--shard 3 --shards 16`) and pipe them into a loader through `SCALE_MODE=pipe`.
- A benchmarking project can run `lubm-corpus` for a university workload with a documented sampling law and a byte receipt.

**Pairs with.** [`purrdf-testkit`](#purrdf-testkit) for the benchmark harness that consumes such corpora, [`purrdf-envelope-probe`](#purrdf-envelope-probe) for memory measurement at scale, [`purrdf-rdf`](#purrdf-rdf) for the codecs that load the output, [`purrdf-sparql-eval`](#purrdf-sparql-eval) for queries over it.

**Performance page.** [OPTIMIZATIONS](../crates/bench/OPTIMIZATIONS.md)

### `purrdf-envelope-probe`

**What it is.** Unpublished capture tool for the small-deployment validation envelope: one binary that runs a fixed, deterministic workload set over the public PurRDF APIs at a named profile's scale and writes a JSON report.

**Why use it.** It measures what a small device would feel: allocator peaks, retained deltas, the OS high-water mark and governor evidence for codec round-trips, governed SPARQL (including a truncation case and its completing neighbor), SHACL, GTS and the pack tier. Wall time is recorded but never a pass criterion. The `roundtrip` workload carries a per-profile peak ceiling and the probe exits non-zero when it is exceeded, while a profile with no measured ceiling reports `null` rather than passing silently. Profiles include `smoke`, `wasm-browser`, `sbc-32-small`, `sbc-64` and `edge-gateway`.

**Its job inside PurRDF.** It backs the micro-hardware envelope design document. No workspace crate depends on it; it depends on `purrdf-alloc-probe`, `purrdf-core`, `purrdf-rdf`, `purrdf-sparql-eval` and `purrdf-shapes`.

**Outside PurRDF.** It is a pattern to copy.

- A team can reuse the approach of a fixed workload set, a named profile and a JSON report to capture memory peaks of its own service under a cgroup `MemoryMax`.
- A team can adopt the rule that a profile with a number must meet it, and one without a number says so, in its own acceptance reports.

**Pairs with.** [`purrdf-alloc-probe`](#purrdf-alloc-probe) for the allocation measurement it builds on, [`purrdf-bench`](#purrdf-bench) for scale corpora, [`purrdf-sparql-eval`](#purrdf-sparql-eval) for the governed queries it runs, [`purrdf-gts`](#purrdf-gts) for the container its `gts` workload exercises through the codec adapters.

**Performance page.** [OPTIMIZATIONS](../crates/envelope-probe/OPTIMIZATIONS.md)


## Development libraries and harnesses

### `purrdf-alloc-probe`

**What it is.** The workspace's counting allocator: a pass-through `GlobalAlloc` named `CountingAllocator`, with windows that bracket the region being measured, for tests, benches and examples.

**Why use it.** One instrument replaces hand-rolled copies that drift in what they count. `CurrentThreadWindow` counts the opening thread only, which is right under a concurrent test harness, and `WholeProcessWindow` counts every thread, which is right for parallel code. A `Measurement` reports allocation count, requested bytes, retained bytes and peak working bytes, never blended into one figure. It builds for `wasm32-unknown-unknown`.

**Its job inside PurRDF.** It serves the measurement stage of performance work. Its one normal dependent is `purrdf-envelope-probe`; most other crates, among them `purrdf-core`, `purrdf-rdf`, `purrdf-lex`, `purrdf-hash`, `purrdf-xsd`, `purrdf-sparql-eval` and `purrdf-shapes`, use it in tests and benches.

**Outside PurRDF.**

- Add it as a dev-dependency to assert that a hot function allocates nothing, with `CurrentThreadWindow::open`, `close` and a `Measurement` check; the caller registers `CountingAllocator` as the test binary's global allocator.
- Compare peak working bytes of two implementations of the same job with `WholeProcessWindow`, supplying the workload.
- Use `whole_process_report` or `report_peak` in a benchmark binary to print a labelled allocation report.

**Pairs with.** [`purrdf-testkit`](#purrdf-testkit) for the benchmark harness it sits beside; [`purrdf-bench`](#purrdf-bench) for scale measurements; [`purrdf-core`](#purrdf-core) for the allocation-admitted kernel it measures; [`purrdf-lex`](#purrdf-lex) for the lexical layer whose scanners it can measure.

**Performance page.** [OPTIMIZATIONS](../crates/alloc-probe/OPTIMIZATIONS.md)

### `purrdf-testkit`

**What it is.** The workspace's shared test and benchmark support, published and available to downstream projects as a dev-dependency.

**Why use it.** One crate replaces several test dependencies with deterministic ones. It offers byte-exact golden files through `assert_golden!` (regenerated only when `PURRDF_REGENERATE_GOLDEN=1`), unique temporary paths under `target/` through `temp_dir!` and `temp_file!`, self-hashing frozen differential vectors in `purrdf_testkit::vectors`, a libtest-compatible `harness = false` runner, property-based testing in `purrdf_testkit::prop` whose seeds derive from the test name and never from OS entropy, and a micro-benchmark harness in `purrdf_testkit::bench` with median, MAD and bootstrap intervals. The library builds for `wasm32-unknown-unknown`.

**Its job inside PurRDF.** Nearly every workspace crate uses it in tests; `helper-census`, `purrdf-hash-conformance` and `purrdf-sparql-conformance` depend on it as a normal dependency. Its one first-party dependency is `purrdf-hash`.

**Outside PurRDF.** It needs only a Rust project.

- A crate can call `assert_golden!("dir/name.txt", &text)` to pin a serializer's output against `tests/golden/dir/name.txt`.
- A library author can write a `prop_test!` property, then turn a printed hex failure into a regression test with `prop::replay`.
- A performance-sensitive crate can use `bench_group!` and `bench_main!` with `--save-baseline` and `--baseline` to compare runs without an external benchmarking dependency.

**Pairs with.** [`purrdf-hash`](#purrdf-hash) for its mixing and digests, [`purrdf-hash-conformance`](#purrdf-hash-conformance) for a vector-replay example, [`purrdf-conformance-kit`](#purrdf-conformance-kit) for grading, [`purrdf-bench`](#purrdf-bench) for corpora to benchmark against.

**Performance page.** [OPTIMIZATIONS](../crates/testkit/OPTIMIZATIONS.md)

### `purrdf-conformance-kit`

**What it is.** A portable library for grading conformance observations: it compares parsed RDF, SPARQL result sets and SHACL reports, and builds EARL reports with scoreboard summaries. Callers own acquisition, parsing and engine execution.

**Why use it.** A harness that compares result sets by hand tends to get blank nodes and duplicates wrong. The kit compares solution bags with multiplicity and blank-node correspondence (`bag::compare_solutions`), compares SHACL reports through contextual graph isomorphism (`report`), reads `mf:` manifests and strict lists through `manifest` and `graph::Reader`, and keeps resource and execution failures distinct from mismatches in `outcome`. A malformed input or exhausted comparison is a `GradeError`. It builds for native Rust and `wasm32-unknown-unknown`.

**Its job inside PurRDF.** `purrdf-sparql-conformance` depends on it and `purrdf-shapes` uses it in tests; it uses `purrdf-testkit` in its own tests.

**Outside PurRDF.** It needs your engine's outputs, already parsed.

- A team testing its own SPARQL or SHACL implementation can grade answers against expected result sets with `bag::compare_solutions` and `report::compare_graphs`.
- A project running a W3C-style `mf:` manifest corpus can enumerate cases with `manifest` and report the outcome with `outcome::grade`.
- A release job can render sorted, described EARL reports from typed observations.

**Pairs with.** [`purrdf-sparql-conformance`](#purrdf-sparql-conformance) for a harness built on it, [`purrdf-shacl-conformance`](#purrdf-shacl-conformance) for the SHACL corpora, [`purrdf-shapes`](#purrdf-shapes) for the engine it grades, [`purrdf-testkit`](#purrdf-testkit) for the test runner.

**Performance page.** [OPTIMIZATIONS](../crates/conformance-kit/OPTIMIZATIONS.md)

### `purrdf-hash-conformance`

**What it is.** Unpublished frozen-vector conformance suites and benchmarks for `purrdf-hash`.

**Why use it.** `purrdf-hash` is the zero-dependency root that `purrdf-testkit` itself depends on, so its vector replays cannot live in its own tests without a dependency cycle. This crate holds them: MD5, SHA-1, SHA-3 and CRC-32 differential checks, BLAKE3 streaming boundaries on every backend, base16 and RFC 4648 vectors, the table hasher's frozen vectors and statistical quality, the SplitMix and FNV-1a streams, and the little-endian length framing. It also has a benchmark of the table hasher's latency per key class and an `iri_corpus()` of the 1,000 most frequent IRIs in the repository's RDF corpora.

**Its job inside PurRDF.** It is the verification home for `purrdf-hash`. It depends on `purrdf-testkit`, and no crate depends on it.

**Outside PurRDF.** It is a template.

- A library with a hash or encoding kernel can copy its structure, a frozen vector file with a self-digest replayed through `purrdf_testkit::vectors`, to prove a rewrite agrees with the reference.
- A team can reuse the arrangement of a separate unpublished conformance crate to avoid a dev-dependency cycle.

**Pairs with.** [`purrdf-hash`](#purrdf-hash) for the code it verifies, [`purrdf-testkit`](#purrdf-testkit) for the vector format and runner, [`purrdf-conformance-kit`](#purrdf-conformance-kit) for grading harnesses, [`purrdf-bench`](#purrdf-bench) for corpora.

**Performance page.** [OPTIMIZATIONS](../crates/hash-conformance/OPTIMIZATIONS.md)

### `purrdf-shacl-conformance`

**What it is.** Unpublished shared SHACL corpus discovery, vocabulary fixtures and conformance grading, used by the Shapes and CLI integration tests.

**Why use it.** It is the one reader of the two SHACL corpora, the vendored W3C data-shapes suite (manifest-driven, reached through `mf:include` chains) and the first-party corpus (numbered case directories). Discovery is separated from grading, and the exact case counts `W3C_TOTAL_CASES` and `FIRST_PARTY_TOTAL_CASES` are asserted by the constructors, so a walker bug that shrinks the corpus panics instead of turning the harness greener. Its `report_grading` and `node_expr_grading` modules return verdicts without asserting them, and `shacl12` discovers the SHACL 1.2 suite through the same `walk_manifest`.

**Its job inside PurRDF.** `purrdf-shapes` and `purrdf-cli` use it in their tests. Nothing ships it.

**Outside PurRDF.** It reads PurRDF's own checkout.

- A team writing a SHACL engine can model its harness on the split between discovery and grading, with exact case counts asserted by the discovery code.
- A project with a manifest-driven corpus can copy the pattern of `walk_manifest` plus a drift-guard count.

**Pairs with.** [`purrdf-shapes`](#purrdf-shapes) for the engine it grades, [`purrdf-conformance-kit`](#purrdf-conformance-kit) for report comparison, [`purrdf-cli`](#purrdf-cli) for the second consumer, [`purrdf-sparql-conformance`](#purrdf-sparql-conformance) for the SPARQL counterpart.

**Performance page.** [OPTIMIZATIONS](../crates/shacl-conformance/OPTIMIZATIONS.md)

### `purrdf-sparql-conformance`

**What it is.** The native W3C SPARQL 1.0, 1.1 and 1.2 conformance harness: it discovers `mf:` test manifests, runs each case through `purrdf-sparql-eval` and compares the result with expected SPARQL Results, RDF result sets or canonical N-Quads.

**Why use it.** Expected failures are recorded in a registry and never skipped, and an expected failure that passes is a hard error, so the registry cannot rot. Literal comparison is exact except that numeric literals of the same datatype compare by value. A case's `mf:requires` features are modelled and an unknown one is refused. Federated `SERVICE` tests resolve through an in-memory `RemoteQuerySource`, with no network. The crate also grades 261 OWL 2 consistency cases against the OWL-Direct tableau and the OWL 2 RL entailment tests against the forward chase.

**Its job inside PurRDF.** It is the unpublished conformance crate for the SPARQL and entailment rows of the conformance matrix. It depends on `purrdf-sparql-eval` and `purrdf-conformance-kit`, and no crate depends on it.

**Outside PurRDF.** It runs against PurRDF's evaluator, but its structure transfers.

- A team building a SPARQL engine can reuse the `discover` and `run_manifest` design with an expected-failure ledger that fails on both regression and unexpected pass.
- A project vendoring an upstream test suite can follow its tripwire that accounts for every vendored file no manifest lists.

**Pairs with.** [`purrdf-sparql-eval`](#purrdf-sparql-eval) for the engine under test, [`purrdf-conformance-kit`](#purrdf-conformance-kit) for result grading, [`purrdf-entail`](#purrdf-entail) for the OWL lanes it grades, [`purrdf-shacl-conformance`](#purrdf-shacl-conformance) for the SHACL counterpart.

**Performance page.** [OPTIMIZATIONS](../crates/sparql-conformance/OPTIMIZATIONS.md)

## Making a crate quicker or smaller

[HOW_TO_OPTIMIZE](./HOW_TO_OPTIMIZE.md) is the guide to measuring and improving
performance across the workspace, and each entry above links the crate's own
`OPTIMIZATIONS.md` page through its "Performance page" line. Read the crate's
entry here first to decide which crate you want, then its performance page to
use it well.

## Keeping this guide true

This guide lists every crate under `crates/` and every directory under
`bindings/` exactly once. A change that adds, removes, renames or repurposes a
crate, or changes what a crate is for or can be used for, updates the entry in
the same change, and the release procedure in [RELEASE](./RELEASE.md) refreshes
every page before tagging.
