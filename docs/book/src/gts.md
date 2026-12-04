<!--
SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
SPDX-License-Identifier: CC-BY-4.0
-->

# GTS Graph Transport

**GTS (Graph Transport Substrate)** is an ontology-independent binary
container and transport format for RDF 1.2 datasets and content-addressed
binary payloads. PurRDF hosts the reference Rust engine,
[`purrdf-gts`](https://docs.rs/purrdf-gts) (re-exported as `purrdf::gts`).

This chapter is a user-level tour. **The wire format itself is specified in
[`docs/GTS-SPEC.md`](https://github.com/Blackcat-Informatics/gmeow-gts/blob/main/docs/GTS-SPEC.md)
in `gmeow-gts`** — consult the spec for framing, fold semantics, registries, and conformance
classes; nothing here supersedes it.

## Generation 2 RDF graph transport

Use `purrdf_gts::v2::read_with_limits` with a finite `ReadLimits` for untrusted
generation detection and strict graph reading. Its `detection` field bounds
opener bytes, nesting, structural work and damaged-prefix recovery before any
generation is selected. The `first_generation` field carries the complete
`GtsReadLimits` contract into a generation 1 delegation, while
`second_generation` holds the established `ReadCapacity` for generation 2
payloads, formed text, rebuilt values and item count.
`second_generation_nesting_depth` bounds structural nesting in every
generation 2 item. Large datasets raise the applicable finite ceilings; the
nesting ceiling is independent of dataset size. The existing `read` entry
point preserves its trusted-input compatibility behavior.

Generation 1 input goes to the legacy reader and returns its graph and
diagnostics. Generation 2 input returns resolved RDF lines, typed values and
blob declarations. The reader interprets headers, resync openers at item
boundaries, RDF dictionary and row frames, chunks, whole blobs, recipes,
values, external declarations, packs and commits. It preserves RDF 1.2
triple terms, reifier bindings, directed language literals,
annotation multiplicities and empty named graphs. Readable rows and payloads
remain available when a row order claim or stored check disagrees with the
bytes. Unreadable and unsupported content returns a byte position and
reason. [Generation 2 specification](https://github.com/Blackcat-Informatics/gmeow-gts/tree/main/docs/v2)

Use `purrdf_rdf::gts_write::write_gts_v2` to send an RDF dataset to a
`std::io::Write` sink as one committed segment. `purrdf_gts::v2::SegmentWriter`
can also append resolved RDF folds, whole or chunked blobs, values and
external declarations to a caller-owned sink.

The generation 2 graph retains bindings and suppression records with the
whole RDF fold. `SegmentWriter::add_rdf_with_references` writes the fold
and its reference records together. Dataset-only loaders and the CLI use
the visible RDF lines, applying the suppression record before projection.
Rust callers can use `read_gts_v2_dataset` to inspect the whole fold
alongside the native dataset and the read evidence. Use `RdfGraph::read_state`
to read the fold of the run and commit named by a state binding. The
returned state's reference findings identify rejected binding and
suppression entries in otherwise folded frames.

Use `purrdf convert --to gts input.trig output.gts` to write a file from the
CLI. Python `RdfDataset` exposes `from_gts` and `to_gts_v2`. JavaScript's
WebAssembly `Dataset` exposes `fromGts` and `toGtsV2`. The corresponding C
functions are `purrdf_from_gts` and `purrdf_to_gts_v2`. These compatibility
dataset loaders accept both generations but do not authenticate signer identity.

Use `authenticated_import_gts_v1` in Rust, `RdfDataset.from_gts_authenticated_v1` in
Python, `Dataset.fromGtsAuthenticatedV1` in WebAssembly, or
`purrdf_from_gts_authenticated_v1` in C when signer identity is a security
requirement. Each surface requires caller-pinned key identifiers and public-key
material, the explicit V1 `v1-all-trusted` signature law, finite ceilings in
every read-limit dimension, and an exact 32-byte caller-pinned expected head.
Generation 1 accepts exactly one visible segment: its final signed chain head
binds every frame in that segment, while independent segment heads do not bind
a multi-segment file's membership or order. The
dataset and authentication evidence become available together only after every
policy check passes. File-embedded keys are transport metadata and never become
caller trust.

The CLI selects the same contract with repeatable
`--gts-trusted-key KEY_ID_HEX:ALGORITHM:PUBLIC_KEY_HEX`,
`--gts-signature-policy=v1-all-trusted`, `--gts-expected-head HEX`,
`--gts-safe-read`, and
`--gts-authentication-evidence`. Successful authenticated reads write one
evidence JSON record to standard error.

Use `--gts-safe-read` for untrusted CLI inputs in either generation. This
mode bounds raw transport bytes and decompressed input before parsing.
`--gts-read-limit encoded-input-bytes=MAX` sets both input bounds. The
reader applies the selected generation's parser limits, and further
`--gts-read-limit` resource overrides apply to generation 1.

## The container model, at a high level

The container model below describes generation 1.

A GTS file is a **CBOR Sequence of one or more append-only segments**. Each
segment is a deterministic CBOR header followed by deterministic CBOR frames
chained by **BLAKE3 content identifiers**. The logical dataset is obtained by
a **deterministic fold** over the segment sequence: quads, reifiers,
annotations, and binary blobs all become rows of the folded container graph.

Properties that fall out of this design:

- **Content-addressed and append-only** — history is never rewritten;
  suppression is itself an appended record. Multi-segment files compose by
  simple concatenation.
- **Partial readability, total reader** — the reader verifies the BLAKE3
  chain and folds what it can; undecodable frames (unknown codec, encrypted
  without a key) degrade to *opaque nodes* plus a diagnostic instead of
  aborting.
- **Binary payloads ride along** — the blobs a graph references travel in the
  same file, content-addressed like everything else.
- **RDF 1.2-native** — the spec formalizes the triple-term and `rdf:reifies`
  mapping, blank-node scoping, and multi-segment value union.

## Reading and writing from Rust

The Rust examples in this section use generation 1.

The container engine (`purrdf-gts`) owns the wire-format machinery — reader,
writer, fold, verify, COSE, trust policy:

```rust
use purrdf::gts::reader;
use purrdf::gts::{model::{Graph, Term}, writer::Writer};

let mut source = Graph::default();
source.terms.extend([
    Term::iri("https://example.org/alice"),
    Term::iri("https://example.org/knows"),
    Term::iri("https://example.org/bob"),
]);
source.quads.push((0, 1, 2, None));
let bytes = Writer::deterministic(&source, "example-profile")?.into_bytes();

// Fold GTS bytes into the container graph model, verifying the BLAKE3 chain.
let graph = reader::read(&bytes, /* allow_segments */ true, /* expected_head */ None);

// The fold is total: quads, reifiers, annotations, and blobs are all rows,
// and anything undecodable is preserved as an opaque node plus a diagnostic.
println!("{} quads, {} blobs", graph.quads.len(), graph.blobs.len());
assert_eq!(graph.quads.len(), 1);
assert!(graph.blobs.is_empty());
assert!(graph.diagnostics.is_empty());
assert_eq!(bytes, Writer::deterministic(&graph, "example-profile")?.into_bytes());
# Ok::<(), Box<dyn std::error::Error>>(())
```

The writer authors frames and produces **byte-deterministic single-segment
snapshots** (`Writer::deterministic`) — the GTS writer is under the same
determinism invariant as every PurRDF serializer.

### Streaming a log to a sink

`Writer` holds the whole log in memory. `writer::StreamWriter` frames the same
bytes into a destination the caller supplies, one frame at a time: any
`std::io::Write`, or a `FrameSink` (or a closure wrapped in `FnSink`) whose own
error type comes back unchanged in `StreamError::Sink`. `StreamWriter::new`
writes the header; each `add_frame_with_options` call encodes one frame, hands
it to the sink and returns its id, so memory is bounded by the largest frame
and not by the log. Both writers run one frame encoder, and for the same calls
their bytes are identical.

Bounded readers apply one cumulative `GtsReadLimits` contract. Slice entry
points first admit the complete CBOR sequence envelope, then preflight decoded
events before returning a materialized result. A transformed frame in that
preflight can retain up to the selected `decoded_frame_bytes` ceiling even when
the delivery sink supplies replay storage. Memory-constrained or
larger-than-heap consumers use `read_to_sink_from_reader_with_limits`, supply
`StreamingSink::frame_scratch`, treat events as provisional, and commit them
only after the function returns `Ok` **and** the returned diagnostics confirm
the complete log was accepted. A torn log or an expected-head mismatch rejects
the provisional events even though it is not a resource refusal. Large datasets
raise the applicable finite ceilings; they do not need the unbounded
trusted-input contract.

A long-lived log is a concatenation of segments, each a header and its frames.
`bytes_written()` counts only what one writer has written: it starts at the
header for `StreamWriter::new` and at zero for `StreamWriter::resume`, and is
never an offset in the file. So record the file offset at which each writer
starts, and after each frame that must survive keep `head()` and that starting
offset plus `bytes_written()`. After a restart, cut the file back to that sum
(not to `bytes_written()` alone, which would cut into earlier segments) and
call `StreamWriter::resume` with the stored head and the header's catalog
options: the chain continues with no earlier frame in memory. To start the next segment, put the previous
segment's head in the new header's `meta`.

Per frame, `add_frame_signing` chooses whether the installed Ed25519 signer
signs it (`FrameSigning::Installed` or `Unsigned`), so a round can sign its
last frame only; a signature never changes a frame id. Sealing takes the
caller's nonce in `Encrypt0Options`. `add_frame_from_reader` reads a payload of
a declared length from a reader: a clear payload is streamed in one pass,
holding one 128 KiB chunk, while a transformed or sealed payload is read whole
first, because its encoded length precedes it on the wire. A sealed payload
longer than AES-GCM's plaintext limit (just under 64 GiB) panics, as it does in
`Writer`.

If the sink fails, or a streamed payload's reader fails, part of a frame may be
in the destination: the writer refuses further frames, and `head()` and
`bytes_written()` stay at the last whole frame. Cut the destination back to
the offset at which this writer started plus `bytes_written()`, and resume
from `head()`. `index` footers and composite signatures are not streamed.

The `RdfDataset` import/export path lives one layer up: the umbrella crate's
`gts` module combines the container engine with the RDF-level adapter
(snapshot composition, content-chain verification), so RDF-facing GTS work
goes through `purrdf` directly.

## Indexed dictionary access

`purrdf_gts::reader::indexed` accepts a caller-owned `Read + Seek` source and
caller-owned `TermStorage`. Construct an `IndexedInput`, bind it to the actual
`DecodeCapabilities` and `LookupPolicy` in an `IndexedCatalog`, then retain that
catalog and storage in an `IndexedDictionary`. Opening these owners does not
scan the source. `get(TermKey)` discovers the requested segment and admits its
selected dictionary block through the original term decoder. Its result contains
the original admitted term lease and any selected-block diagnostics.

The source callback must report authoritative current snapshot ownership,
generation and length. Capability identity retains the same allocation as the
actual key resolver; policy identity retains the actual immutable options and
resource ceilings. Supply their `owner()` values in the callback's
`AccessBinding`. Replacing source bytes, rotating keys or changing policy must
change the corresponding owner or generation. These identities are checked
before retained metadata and term-cache entries are used. Rewrapping an old
store does not certify its previous bindings; warm reuse retains the verified
dictionary owner itself. Warm results retain the original diagnostics.

Cold discovery walks CBOR structure to locate the segment's latest index and
legal tail. It checks every present offset, type or dictionary locator against
observed frame boundaries and contributor coverage. Plain predecessor term
counts and reference projections skip lexical bodies; transformed predecessors
need their bounded decoder to establish those counts. Indirect quoted terms
require a separate explicit `prepare_reference_access(segment)` call. Preparation
authenticates all current-wire dictionary/snapshot contributors, including tails,
one bounded encoded frame at a time. It can read every dictionary frame's bytes;
it admits no raw terms, performs no RDF row fold and verifies no global trust
policy. An unprepared indirect lookup returns `ReferencePreparationRequired`
without poisoning the session, so the caller may prepare and retry.

Preparation retains contributor intervals and numeric term-reference projections
under the same combined metadata ceiling as catalogs and active resolution.
Each contributor is projected once; transformed contributors use the original
bounded payload decoder. Binding and cycle checks then read the retained
projections with the original source-prefix visibility and snapshot rebasing.
They do not rescan term bodies for every reifier row. Preparation can refuse
when this retained metadata would exceed the caller's ceiling.

Prepared indirect lookup inspects numeric reference projections and binding rows
in source order, including later legacy ambiguity. Row-position and recursion
checks use that metadata without loading unrelated raw term blocks or treating
their unadmitted lexical defects as global diagnostics. Selected dictionary
blocks are admitted through the original term decoder and retain every block
diagnostic, including defects on other terms in that same block. RDF interning
then follows the requested dependency closure. These
operations can require more work than the selected block alone. Buffered
prefetch may read unselected bytes, particularly for short adjacent values.
`work()` reports actual source reads, bytes, seeks, identity checks, frame hashes
and logical payload/capability decoder calls rather than an inferred selected-byte
count. `reference_projections` counts source term projections visited during
explicit preparation, including a visit refused by its metadata admission;
reading the retained projections does not add visits.
Encoded CBOR admission during preparation contributes its actual bytes and
hashes; it is separate from the logical payload-decoder call counter.

`purrdf_rdf::import_gts_indexed_term` resolves a selected term and its dependency
closure through the authoritative RDF importer callbacks. It returns a native
dataset handle and the term id owned by that handle. Each call uses fresh
destination resolution state, so ids from separate returned owners must not be
mixed. This operation does not import unrelated quad, reifier or annotation
rows and never initiates reference preparation implicitly. Full import and
N-Quads export remain explicit operations through the
existing forward reader and dictionary-backed importer/exporter APIs.

The frame byte ceilings and combined metadata ceiling cover the selected reader
windows, catalog, verification records and active resolution state. Raw term
allocations and escaped pins remain owned by caller storage; a lease reports its
retained bytes. The native RDF result is separate caller-owned output. Metadata
entry counts are not a process-memory bound.

Selective frame hashes and index coverage do not certify unvisited payloads or
global signatures. A requested `expected_head` produces
`FullVerificationRequired`; use the existing full-reader options for explicit
freshness verification. A footer without usable locators produces
`IndexUnavailable`, with no implicit full-reader fallback. Signature and trust
verification also remain explicit operations.

## Signing and encryption

Frames can be signed and encrypted with **COSE**; OpenPGP-based checks and a
trust-policy layer are also part of the engine. All cryptography is
**pure Rust** — no C toolchain, threads, or syscall dependencies — which is
what keeps the whole engine wasm-friendly. An encrypted frame you cannot
decrypt is simply an opaque node in the fold: the container remains readable.

## Rust-library-only: compaction certificates, proofs and keyring verification

Beyond reading, writing and folding, `purrdf-gts` and the umbrella's `gts`
module carry a verification stack that no other surface reaches — not the
CLI, Python, wasm or C:

- **Streamable compaction with a certificate** — `compact_streamable`
  rewrites an accretive log into one delivery-ordered segment (leading stream
  index, trailing offset footer, in-band dictionaries), and
  `compact_and_certify` / `verify_compaction` / `compose` bind a content
  projection so that the pre- and post-compaction containers fold to
  byte-identical canonical content; the verifier recomputes from the pre bytes
  with its own keyring. Compaction never changes content and mints no content
  signatures.
- **Generation 1 Merkle mountain range proofs** — `mmr::{root, prove, verify_proof,
  prove_file}` (`gts-mmr-proof-v1`), and `verify_content_chain`, which walks
  COSE signature → head replay → digest inclusion. There is no transparency
  log and no signed checkpoint service.
- **Generation 2 detached range proofs** — `v2::proof` writes and verifies
  inclusion, consistency and range records. A commitment pairs a root with
  its leaf count, including the opener. These proofs establish claims about
  effective identifiers under the supplied roots. They neither authenticate
  those roots nor verify payload bytes.
- **OpenPGP transport keys** — armored Ed25519 certificates and unencrypted
  secret keys (`parse_transport_key`, `parse_secret_signing_key`) with
  `verify_file_with_keyring` for rotation; other algorithms, encrypted keys
  and v5/v6 packets are rejected, and there is no keyring or revocation store.

Native unit tests cover file media-type mapping and tar/PAX serialization and
parsing. Frozen vectors and compaction/certification fixtures exercise additional
paths. These checks cover their stated cases; they do not establish complete
coverage of the files profile, nested GTS-in-blob reader, trust policies or ULID
behavior. The upstream `gmeow-gts` specification and frozen vectors remain the
format authority.

## Conformance vectors

GTS conformance is defined against a **frozen, language-neutral vector
corpus** (`vectors/` in the repository), shared **byte-exact** across the
sibling GTS engines in other languages. The vectors are never regenerated or
"fixed" in this repository — the format is governed in the
[`gmeow-gts`](https://github.com/Blackcat-Informatics/gmeow-gts) project,
alongside the specification and the other reference engines.

## The C ABI's star-layer round-trip

The GTS star-layer round-trip of a dataset containing quoted triples /
reifier bindings succeeds through the kernel
`to_gts` → `read_graph` → `import_gts_graph` path, the same as a star-free
round-trip; `crates/rdf-capi/tests/abi.rs`'s
`gts_star_roundtrip_preserves_the_statement_layer` pins it. See
[Getting Started: C](getting-started/c.md#gts-star-layer-round-trip).

## Related

- [`docs/GTS-SPEC.md`](https://github.com/Blackcat-Informatics/gmeow-gts/blob/main/docs/GTS-SPEC.md)
  in `gmeow-gts` — the normative wire format (version 1.0-rc1, wire-format major 1).
- [Slices, Mappings & Provenance](slices.md) — the RDF↔GTS loss ledger.
- [Getting Started: Python](getting-started/python.md#gts-relational-rows)
  — reading a container back as relational rows.
