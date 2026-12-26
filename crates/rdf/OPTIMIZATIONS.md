<!-- SPDX-License-Identifier: CC-BY-4.0 -->
# Optimizing with `purrdf-rdf`

The codec and GTS-adapter layer over `purrdf-core`. Overview in the
[crate README](README.md). Benches in `benches/`: `native_codecs`,
`stream_parse_alloc`, `gts_ingest`, `flat_view_canon`, `archive_scope`, `segment_set` and others (report-only).

## Automatic

- **Projection diagnostics.** Attaching a path moves owned text.
  A borrowed path takes a fallible copy. If that copy fails, an existing
  storage failure keeps priority.

- **Visible attachments.** `gts::AttachmentView` charges one search
  per distinct selected digest. An exact blob selection retains one
  handle per matching binding and one record per applied interval
  for each binding or suppression probe.
  The relation retains one row per selected binding and one
  per offset. With `indexed` enabled, two ordinal arrays per relation
  support bound lookups in either direction. Ties retain source order.
  Disable indexing to omit those arrays and scan the complete bodies
  and relation rows. The query governor counts fence comparisons and
  candidate rows separately from the initial search budget. Statement
  predicates retain one witness per matched physical row and one count
  per matched annotation. Indexed selection uses authenticated statement
  and adjacency postings before joining the visible rows. It retains a
  fixed record per applied restriction, including empty postings.
  Dictionary and value predicates share the visible term projection.
  Keep one witness per matching definition with a visible use, including
  aliases. An exhaustive query checks every occurrence against the pattern.

- **CSVW patterns.** Table annotation visits one column at a time. The
  first component that needs a regular format compiles it. All rows and
  list components in that column share the result, including a compile
  error. The next column starts with no retained program. Field strings
  move into the output cells, but the source rows keep their field slots
  during annotation. This traversal trades row locality for a bound of one
  live format program regardless of table width. Measure a wide table with
  the `csvw_pattern_columns` case in the `projections` bench.

- **Source profiles.** Both grammars use the same chunk plan. The RDF 1.1
  profile checks source tokens before lowering. JSON-LD and YAML-LD locate a
  rejected member by replaying the source only on refusal. Compiled contexts
  retain a direction flag across imports, shadowing and nested scopes.
  RDF/XML uses one walk of the parsed elements for syntax checks and
  namespace declarations. An ordered table borrows explicit bindings from the
  XML document. Only the final bindings are copied. Both the table and the
  returned strings use fallible storage. The walk skips XML literal content.
  The default grammar skips the walk when the caller needs no prefixes.
- **Chunk-parallel N-Triples and N-Quads.** `parse_dataset` routes those two
  formats through a chunk-parallel tokenizer (`purrdf-par`) when the input is at least
  1 MiB; below that it stays sequential with no added overhead. Chunks are
  line-aligned, between 256 KiB and 4 MiB, and are rejoined in document order, so
  the dataset is byte-for-byte what the sequential path produces. Chunk size
  follows `purrdf_par::current_num_threads()`, so the parse runs on the calling
  pool; on `wasm32` the chunks run in order on the calling thread.
- **One lowering path.** Streaming, sequential and parallel parsing all call the
  same per-line grammar and the same lowering.
- **Deterministic output.** Serializers sort canonically, so the bytes do not
  depend on interning order.
- **Hot path stays zero-cost.** Span tracking is a separate monomorphization; the
  default path pays nothing for it.

## Opt-in

- **Resident publications.** `ShardArchive` reads each public file
  in full and verifies the set against independently selected sources.
  Certification holds the source projections together to check the
  partition. Repeated queries retain the publication bytes and proofs
  and release the source files and folds. Call `release_member` to free
  the bytes of one publication permanently. Resident scans lose that
  coverage. Use `view_with_members` to keep the local set and proof
  while paying for member range reads on each query. To fetch the set
  remotely too, supply range inputs directly to `ShardDatasetView`.

- **Reopening public sets.** A strict receipt stores one copy of each
  datatype IRI. Reopening hashes the whole resident set and looks up
  those IRIs under the bootstrap transport budget. No member or source
  file is needed until a query requests member ranges. Descriptor
  certification requires local source reconstruction.

- **Certified shard queries.** `ShardDatasetView::with_query_pages`
  trades additional descriptor reads for fewer member probes on a
  negative path, a bound domain miss or a narrow object range. Value
  candidates include the residual interval and require individual source
  witnesses in global SPOG order. Candidates occupy the admitted result
  buffer during verification. The per-probe row bound limits component
  records and ordered candidates. The component graph is native scan
  scratch outside the live workspace counter. Supplying the optional
  statistics certificate in accelerator mode reads its pages at setup
  and retains the frequencies and predicate lists against the workspace
  grant. Omit that certificate or use `FixedPlan` to skip the setup cost.
  Evidence queries retain certified domain exclusions with their bound
  role and rank. Required discovery also runs on a dictionary miss.
  Before a compound query reads any range, the view reserves one shared
  owner for a possible failure. The returned error and operation status
  share the original refusal and range transcript without copying either.

- **Repeated shard probes.** Accelerator mode retains complete probes
  by their three bound or free positions and exact graph scope. The
  per-probe row limit also bounds total retained rows across probes.
  Each empty result consumes one slot. Further probes that do not fit
  own their rows until the cursor closes. The table reserves a slot
  for each admitted probe. A cursor takes the stored buffer and its
  grant. The view shares one broad scan and one exact subject scan
  without a heap allocation. Sharing takes a lock on each read.
  Other concurrent scans can keep a separate copy for reuse if it
  fits. Closing the last reader returns its buffer to an empty slot.
  Required growth can evict the table and every idle buffer. Core
  mode avoids retention.
  Ordered joins use the ordinary cost plan, including certified
  characteristic sets when available. The first pattern in the query
  can therefore remain a dependent probe. Each such probe reads only
  the subjects reached by its driver. A self-join can
  share the active driver. When a complete arm is idle in the cache,
  the dependent cursor copies only the matching run in
  global SPOG order. The copy costs one row buffer but leaves the whole
  arm available for eviction. A cache miss requires a point read.
  Before opening an ordered join, bound each arm by the smaller of
  the manifest quad count and the per-probe row limit. Include spare
  capacity and buffer replacement. A tight workspace limit can select
  ordinary probes even for a selective query.
  Use `evidence.scans` to compare
  repeated work with the additional peak workspace.

- **Parse from a reader.** `parse_dataset_from_reader(reader, media_type, base)`
  consumes N-Triples, N-Quads and HexTuples one line at a time without holding the
  source text. Other formats are read to a buffer first.
- **Written language-tag census.** The `*_with_language_tag_forms` parse and
  GTS entry points retain exact written spellings in temporary deduplication
  storage and return only aggregate counts. The reader variants still stream
  line formats and legacy GTS. The legacy fold retains source keys for tagged
  spellings and resolved triple edges in only the active segment. Ordinary
  callers incur no census allocation, and the frozen dataset retains the
  same folded term identity.
- **Serialize to a writer.** `serialize_dataset_to_writer_with(&view,
  NativeRdfFormat, base, &SerializeOptions, &mut writer)` and
  `serialize_dataset_to_writer` write into a destination instead of building the
  finished document in memory. `SerializeOptions` has `selection`,
  `statement_layer` and `jsonld_options`.
- **Reuse a compiled JSON-LD context.** `CompiledJsonLdContext::compile` once, then
  `serialize_dataset_to_jsonld_with_context(&view, &context)` across many
  datasets (documented as the allocation-light overload).
- **Typed resource reads.** `resource::read_resource` uses the view's native
  graph and pattern operations without freezing the view or serializing it.
  Resident field reads use a warm graph-leading prefix when available and
  otherwise search the frozen subject and predicate prefix, without warming
  a secondary index. Component-indexed views probe reifiers for the
  distinct resource and list cell subjects. Other views scan the selected
  graph's reifier layer once. Reading owns the field values and statement
  layer. Writing stages complete fields and returns a fresh owned dataset.
  Reifier assertion checks use native IDs carried through freeze instead of
  looking up the quoted values again.
- **Typed field edits.** Open a resource for editing with
  `resource::open_resource_edit`. A plan checks the exact facts of changed
  fields and publishes only its admitted physical record changes to the
  mutable delta. Changing a list builds a new spine without rewriting shared
  old cells.
- **Layout field terms.** `resource::LayoutBinding` checks each assignment's
  datatype against its layout field once, then converts one term per access
  through the shared literal conversion. It holds no dataset and writes
  straight into the image; a byte string is decoded into one scratch buffer.
- **Governed parsing.** `parse_dataset_controlled` parses Turtle 1.2 or TriG
  under an `Admission` and a `Progress` for caller-owned storage, work and stop
  authority. It refuses every other format and always retains the source
  occurrences and spans.
- **Source spans.** `ParseOptions { track_source_spans: true, .. }` with
  `parse_dataset_with`; it costs memory and pins the sequential line pipeline.
  Leave it off unless diagnostics need locations.
- **Selected GTS blobs.** `import_gts_events_with_blobs` with `GtsBlobLimits`
  retains only the named payloads from one read;
  `import_gts_events_with_blobs_and_replay` adds caller-owned replay storage.
- **GTS composition from views.** `SnapshotBuilder::add_view_scoped` ingests a
  composite or delta view without first freezing it (the `gts_ingest` bench
  compares `flat`, `view` and `delta` variants).
- **Explicit encodings.** `parse_dataset_from_encoded_reader` with
  `EncodedReadOptions` (profile, limits, `line_bytes`, `workspace_bytes`) for GB 18030
  input.

```rust,ignore
use purrdf_rdf::{parse_dataset_from_reader, serialize_dataset_to_writer, NativeRdfFormat};

let file = std::fs::File::open("data.nq")?;
let ds = parse_dataset_from_reader(file, "application/n-quads", None)?;
let mut out = std::io::BufWriter::new(std::fs::File::create("out.nq")?);
serialize_dataset_to_writer(&*ds, NativeRdfFormat::NQuads, None, &mut out)?;
```

## Archive-sized segments

An archive segment is one scope of about 128 records, each its own named graph,
carried from a read dataset to a GTS file. `cargo bench -p purrdf-rdf --bench
archive_scope` reproduces it at 64,000 quads (2.4 to 2.8 MB encoded) and 512,000
quads (20 to 24 MB), through the shared harness, ten samples per row. Measured on
an AMD Ryzen AI Max+ 395 (32 threads), Linux 7.3, rustc nightly 2026-11-16, the
bench profile, with the host otherwise idle; medians:

| Step | 64,000 quads | 512,000 quads |
|---|---|---|
| `DatasetImporter` into a builder, then freeze | 37 ms | 402 ms |
| Write generation 1 (`to_gts`, `Writer::deterministic_owned`) | 404 ms | 3.08 s |
| Write generation 2 (`to_gts_v2`, `SegmentWriter`) | 34 ms | 293 ms |
| Read generation 1 (`read_gts_dataset`) | 383 ms | 2.88 s |
| Read generation 2 (`read_gts_dataset`) | 280 ms | 1.44 s |

- **Import is not the per-row cost.** The importer resolves each distinct source
  term once through its memo and interns it once, so a 512,000-quad scope imports
  in 0.4 s, about 0.8 microseconds per quad. The work is the hash and store of each distinct term, and
  it is paid once per term, not once per row. `DatasetImporter` over a resident
  `RdfDataset` has no cheaper public path to a builder, and none is needed: the
  segment writers take the `RdfDataset` directly, so a consumer that holds one
  skips the builder altogether. Time well beyond these figures is spent in the
  source view's `resolve` and row iteration, which the importer calls once per
  distinct term and once per row, so a view backed by a store pays the store's
  read cost there. Materialize the scope into one resident dataset first and
  import from that.
- **Generation 2 is the faster carrier for this workload.** It writes 10 times
  faster than generation 1 and reads 2 times faster at 512,000 quads, and its
  segments are 14 percent smaller. Use `to_gts_v2` and `write_gts_v2`; they write
  one committed canonical segment. Generation 2 writes terms in the dictionary's
  arrival order, so two imports of one scope write the same segment, while an
  import and its source may differ in bytes; generation 1 canonicalizes term
  order and writes the same bytes for both.
- **Remaining slow path.** The generation 1 writer costs about 6 microseconds per
  quad (`SnapshotBuilder` ingest, the term remap and CBOR terms in
  `Writer::deterministic_owned`) and its reader about the same. Its bytes are a
  frozen carrier, so the cost is documented, not changed. A producer with no
  generation 1 reader to serve writes generation 2.

## A set of segment files

Build a `SegmentSetIndex` while each generation 2 segment is closed
(`push_segment`). Store `encode()` beside the segments. Call `open_persisted`
with a seekable index reader and a `SegmentSource` for the bodies. Use the
returned set's `query_view` with the evaluator's fallible view entry point.
Segments must be quad-disjoint. The set keeps no overlap ledger.
An index checksum detects damage, not authorship. Before querying a foreign
seal, compare the index with the intended segment inventory. Use
`verify_parts` to check decoded metadata against every indexed segment.
Verification does not discover missing members of the inventory.

Opening reads and checks 89 bytes plus 88 bytes per segment, regardless of
the number of terms or rows. It verifies the directory against the physical
index length and reads no segment bodies. The first query view verifies and
decodes the entire metadata payload and merges page statistics before any
summary can admit or skip a segment. Subsequent operations reuse that
prepared metadata. Each operation decodes only the bodies it admits and
keeps them resident for that operation.

Use `cargo bench -p purrdf-rdf --bench segment_set` to compare directory
opening (`open_index`), opening plus first query preparation (`prepare_index`),
and cold and warm query paths on 64 segments of 2,000 quads. The bound query
admits one segment and the full scan admits all 64. The index stores two
source-directory records per row, so a cold query still pays a cost that
scales with index size. Keep the prepared set across selective queries to
amortize that cost.

## Maximum throughput

- Prefer N-Triples or N-Quads for bulk ingest of multi-megabyte documents: they
  are the only formats with the chunk-parallel path. Hand them to `parse_dataset`
  as one contiguous `&[u8]` of at least 1 MiB.
- Do not use `parse_dataset_from_reader` when you already hold the bytes; the
  buffered path is the one that parallelizes.
- Do not request span tracking on bulk loads.
- Batch many small documents into one larger N-Quads input rather than parsing
  thousands of tiny ones; small inputs never reach the parallel path.
- Compile JSON-LD contexts once and reuse them.

## Minimum memory

- Stream N-Triples, N-Quads or HexTuples with `parse_dataset_from_reader`. Peak
  residency drops from source text plus statements plus graph plus dataset to one
  line plus graph plus dataset; it is not constant-memory (the frozen dataset and
  the two-pass statement-layer fold remain resident).
- Serialize with the `*_to_writer*` functions to avoid holding the finished
  document; the emitter's graph is still proportional to the dataset.
- Turtle, TriG, RDF/XML, TriX, JSON-LD and YAML-LD are read to a buffer first;
  streaming gains nothing there.
- Use `GtsBlobLimits` and selected imports instead of importing every payload.
  These limits do not bound the RDF dataset or the codec working memory.
- When you frame a snapshot yourself, take its bytes with
  `SnapshotBuilder::into_snapshot_canonical_bytes` instead of encoding
  `snapshot_payload()`. No payload tree is built, and the builder's row tables
  are released before the bytes are written. The term dictionary stays until
  the method returns, beside the output buffer.

## Trade-offs

- Streaming trades the parallel path for lower source-side memory.
- Parallel parse trades CPU cores and chunk staging for wall time.
- A write failure to a writer may leave a prefix of the document written; the
  sink is not transactional.
- The parallel phases run on the calling `purrdf-par` pool; see [choosing the thread count and pool](../../docs/HOW_TO_OPTIMIZE.md#choosing-the-thread-count-and-pool).

## Resource mappings

Reuse a validated `Mapping` across subjects. Up to twelve fields need no
lookup allocation. Wider records use one permutation of field indices to
check predicate and name uniqueness, then retain it for binary search.
Readers resolve borrowed vocabulary IRIs. Opening an edit captures original
objects during field decoding, which avoids repeating the graph probes.
Canonical string reads check the XML character domain and move the
lexical buffer into the model. Fixed layouts look up validated table
text by reference and take ownership of decoded binary storage.

`NativeTerm` and `ResourceRef` use native terms in graph operations.
Their document representations require storage for a flat sequence of
term parts. Only an explicit follow operation reads the linked resource.

## Projection and visualization JSON

Fixed records use the model field index. Internally tagged variants read
the tag first and declare only the fields of the selected variant. The
compact writer borrows fields for projection packages, terms and visual
exports. Dynamic metadata can still require a JSON subtree. The byte limit
covers escaped output. A refusal retains the field pointer and its native
cause for inspection before rendering. Absolute IRI validation scans the
borrowed text. A choice between a URL and another representation uses the
allocation-free lexical verdict, so it needs no diagnostic storage.

## Rete dump export

The export keeps one vector with an entry per term of the import, the
blank-node ordinal, and one work stack. Only the terms a selected statement
uses are spelled: a triple term is written from its components by walking the
work stack, so nesting costs stack entries and no machine recursion, and
nesting past `RETE_MAX_TRIPLE_TERM_DEPTH` is refused. A triple term used by
several statements is spelled again for each, which costs time proportional to
the bytes written and saves a cached string per triple term of the import. The
dump grows through a sink that checks the caller's byte limit and reserves
fallibly before it appends, so a refusal keeps its cause and an export that
passes the limit returns no dump. A selection that names few graphs still scans
every line of the import once. `ReteDump::metadata` reserves each text
field fallibly, including exactly 64 digits for each digest.
