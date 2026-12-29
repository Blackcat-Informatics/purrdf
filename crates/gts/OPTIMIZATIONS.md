<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# Optimizing `purrdf-gts`

Tuning guidance for reading and writing GTS containers. The contract is in the
[README](README.md); the repository benchmark index is
[docs/BENCHMARKS.md](../../docs/BENCHMARKS.md).

## Automatic

- **Item refusals.** The reader and its lookahead keep the wire boundary,
  refused byte length and item limit inline. Strict materialization and
  state import expose these fields without rescanning the input.

- `v2::AttachmentRead` retains visible file lines, reference evidence,
  verified blobs and clear unit indexes together. It maps a declaration
  to its first verified body. Only an index for that exact occurrence
  can exclude a scan. Search a recipe over the verified reconstruction
  so a match can cross a chunk boundary. `read_indexed` also retains
  physical statement occurrences and all six source families. This
  shares one file read and term arena across attachment and statement
  probes. It retains the file offset of each clear binding and
  suppression frame with its ordinary position and segment. Distinct
  folded entries keep their first offset and encoded ordinal.
  Exact blob selection searches the binding and suppression intervals
  independently. Use the shared galloping search to skip runs omitted
  by authenticated postings. Check every residual, uncovered row and
  opened seal. An unmatched suppression keeps its own frame offset.
  Keep one slot per decoded definition for dictionary and typed value
  probes. Slots share the resolved terms and stored values of the fold.
  A temporary map from term handles to value positions lasts for the
  read. Authenticated postings skip nonmatching slots in clear frames.
  Compare candidate octets in full. Use `read` to omit these extra tables.

- A Files extraction plan borrows verified blob bytes and retains the
  mapped components and operation indices. Preflight holds seven name
  comparisons per sibling and releases those sets before construction.
  Hard links share one content digest per inode in each full traversal.

- **Parallel verification in the generation 1 reader.** `reader::read` and
  `read_with_options` recompute every frame's BLAKE3 content id in parallel
  across frames, and fold independent segments in parallel when no content-key
  resolver is supplied. Results are collected by position, so the graph and its
  diagnostics are identical to a sequential fold. On targets without threads
  the work runs inline.
- **Fixed-key hashing.** Internal maps use the workspace fixed-key hasher, with
  no per-process seed, so iteration is stable across runs.
- **Total, non-aborting reader.** Undecodable frames degrade to opaque nodes
  instead of failing the read, so one damaged frame does not discard the rest.
- **Borrowed blob content.** A streaming sink receives blob bytes as
  `BlobContent::Chunks` over the source buffer, or as a bounded reader, without
  concatenating them.
- **Deterministic writer.** The same input and parameters give the same bytes;
  compaction takes its timestamp as a parameter.
- **Shared recovery lookahead.** A failed item in `v2::forward::Stream` is
  decided once its 4 KiB resynchronization lookahead is held. When the item
  after it fails as well, its run takes over the walked lookahead and its
  buffer. The matcher stops at the end of the failed item unless a
  partial marker starts inside it. Only an unresolved candidate needs
  further bytes after the marker decision. Adjacent failures without
  candidates cost their own bytes plus one lookahead. When framing stays
  fixed, only a new frame can add cryptographic work at a later boundary.
  The live credit check processes each complete item boundary even
  when one feed crosses several. The window records the last possible
  frame start and the absolute offsets of complete resync markers.
  Each retained occurrence keeps its placement boundary and verdict.
  A partial candidate also keeps a framing cursor and up to 4 KiB of
  input. The window releases entries that precede the next run.
  Concurrent observations share a lock per occurrence. They reuse
  the place and identifier checks, apply their own byte boundary and
  pay the charge from their own remaining credit. A marker can expose
  a frame in the preceding passing item or the unfinished suffix.
  The last projection supplies the start of that range. A recovered
  suffix borrows the same marker index and spends credit only for
  the source boundary being observed. The whole reader and the
  forward projection can hold one passing frame until the next
  framing decision. An item no longer than the depth limit cannot
  contain a refusal inside an embedded candidate. For a longer
  frame the delay keeps its link out of the result if the scan stops
  inside it. A reference can borrow its checked payload during the
  decision without writing another copy to the target store.
  A live observation scans eligible complete items and undelimitable
  regions as it retains each item. It carries the current segment, links
  and decoded charges through intervening headers and frames. A subsequent
  loss includes the preceding item's interior unless the item healed or
  its interior has already been scanned. The framing rule for later
  item kinds depends on the opener and is independent of the finding
  the current reader reports. Only a declared end adds
  the trailing partial item to the search. Each scan uses the result's
  decoded budget and checks at most 104 prefix bytes before verifying the
  declared offset. Only a correctly placed candidate incurs a decoded
  charge. The structural walk then counts depth from the candidate root
  and stops at the first over-depth byte.
  The `gts_v2_forward_recovery` group in the `v2_streaming`
  benchmark measures a fresh reader at default capacity with 4 KiB feeds.
  It covers repeated one-byte items, repeated initial bytes of longer items,
  a committed segment before repeated zero bytes, and deterministic noise.
- **Paged query descriptors.** The writer shares the layout's ranked
  projection. It derives and sorts one family's rows at a time. The
  label family admits NFC scratch for both display and lowercase keys.
  The reachability family uses the core iterative component algorithm on
  the incident ranks. The writer holds at most 4,096 leaf addresses and
  64 index addresses. Each frame fits the encoded and decoded page limits.
  Certification compares every record with the independent projection.
  A certified token, label, domain or value lookup fetches only intersecting
  paths. Ordered value searches also visit the residual interval. A path
  check reads the complete component graph under the caller's row limit.
  Each visited component releases its outgoing edges during traversal.
- **Shard blank maps.** A single leaf already covers both directions.
  `SnapshotProjection::standalone_shards` writes the set and its
  descriptor pages to a byte-limited buffer. Members stay separate.
  Smaller leaves reduce individual reads and can add index levels.
  Publication and reconstruction reuse the translated ranks to check
  every local graph against the sorted global inventory, including
  empty graphs that no quad can identify.
  For a split map the writer sorts one member's transposed pairs at a
  time and writes a second tree when the frame limit admits a member
  with both roots at maximum width. This costs an additional pair per
  blank during construction and additional blocks on disk. Certification
  checks the inverse against the retained forward pairs by binary search.
  A certified global blank lookup visits just its inverse path. Without
  an inverse, a miss requires the complete forward map.
- **Snapshot descriptor discovery.** A primary lookup visits one page
  at each level. Local certification visits every catalog page once and
  retains one record per required primary entry, clearing its served bits
  as matching secondary entries arrive. `DescriptorLimits` bounds these
  records separately from the returned matches. The traversal stack holds at most
  15 pending siblings per level across at most 64 levels. With a matching
  local certificate, a clear class bit costs no catalog requests. A set
  bit visits the pages whose fences overlap that class, including the page
  immediately below its first key when the prefix crosses that fence.
  A 64-bit mask in the certificate records required classes affected by
  unsupported policy codes. A prefix scan therefore needs no primary
  reread to recover this information. Descriptor decisions borrow the
  native rows and report each finding without accumulating a second row set.
- **Summary comparison from retained facts.** A registry 3 whole or forward
  read keeps one fact per ordinary frame of a segment, recording its kind and
  whether the frame folded. The read retains the decoded rows of clear row
  frames. A segment summary is judged against those facts in one read. The cost is the retained rows of one segment,
  released with the segment. Inline values are retained by wire definition
  so a range check visits only its covered quads. The membership comparison
  reuses term and annotation digests across intervals. A single recorded
  position tells whether an earlier opaque frame prevents comparison.
  Only a complete read with a readable registry 3 opener in every segment
  authorizes summary, substring and source index selection. The whole reader
  checks its retained openers before granting access. The forward reader
  records any ineligible opener as it arrives, including at end of input.
  A verified prefix alone cannot authorize skipping data.
  For substring selection, discard all filters if an opener is ineligible
  or a total budget runs out. After final framing, exact scans remain
  available for verified clear units in readable registry 3 segments.
  These scans establish no claim about the rest of the file.
- **String index comparison without a second read.** A registry 3 whole read
  records, for each blob, chunk and pack member, its name and length, and tests
  every key of the unit it names against the filter in place, with no key set
  allocated. The forward read records the position and type of the direct
  payload and the checked range of each verified unit, including pack members
  and units reached through stored references. String-index comparison
  resolves those ranges through the same direct payload store as stored
  references. After comparing an admitted index, the forward read drops
  occurrence metadata through the index's target in position and member order.
  It retains later pack members and keeps direct payloads available through
  segment end. Substring selection copies the clear units it captures for the
  completed result. The read's decoded byte limit bounds the direct payload
  backing. A refused allocation returns an error.
- **Source index comparison from retained records.** In a registry 3 forward
  read, each admitted row frame records its column and run boundaries and
  original dictionary scope. Summary and source-index comparisons walk the
  verified payload from the direct store without retaining a second row
  buffer. The forward store keeps at most one comparison record for each
  admitted binding, suppression, term definition or blob declaration.
  The item and decoded-byte limits bound the number of records. Unavailable
  comparison records leave the corresponding claims unverified. The reader
  releases these records at segment end. A frame decided at the end of the
  input can resolve its terms through the settled prefix.
- **Source selection from settled reads.** The binding, statement, suppression,
  adjacency, dictionary and typed value selectors retain at most one
  directory entry per admitted index of the selected family.
  `SourceIndexRead` retains all six families in one directory for mixed
  probes. This keeps more postings live than a single family lookup.
  It shares the file read, signer checks and dictionary parent budget.
  Whole reads
  borrow verified posting payloads from the immutable image. Forward reads
  own the payloads used in verified comparisons, including after link healing
  or replay. The item and decoded-byte limits bound this retained evidence.
  Incomplete forward framing or a read-wide decoded or formed capacity
  refusal withholds the directory. A caller nesting limit below the wire
  limit is a typed read failure. Probes use retained evidence without
  reading source frame bodies or checking signatures again. Each entry
  keeps its comparison verdict so a scan can report a contradiction
  without a second read or a copy of the postings.
  External term probes admit each reachable definition once against the
  decoded size limit. Cached subtree heights check the nesting limit at
  each occurrence, including terms shared across query fields. The digest walk
  reuses component digests and borrows literal annotations from the query. Posting
  comparison and selection share tuple encoders. Suppression tuples stream
  into the digest and the same encoder measures their decoded charge.
  A prepared statement read retains admitted reifier and annotation
  occurrences and their suppression verdicts. Each selection walks the
  retained directory once, reads signed postings in physical row order and
  intersects only the covered ranges. It computes each statement probe
  key once per segment, where blank-node operands are scoped. A combined
  read checks the graph of each clear annotation once at preparation.
  It retains one graph handle per usable adjacency interval. A fixed
  predicate can then use the graph key, including the incoming edge
  key when the object resolves. Selection caches that key for each
  distinct graph in the current segment. Each interval still has its
  own payload and location limits. A mixed interval keeps the ordinary
  statement plan. The result retains the signer and size of each
  restriction and releases its posting list after intersection.
  The exact matcher visits the remaining occurrences, including gaps in
  coverage, and joins by resolved reifier. Visible selection discards
  suppressed rows before the join. Whole selection keeps their original
  counts and verdicts.
  Dictionary probes retain every physical alias of a definition and the
  locations of immediate parents and residual definitions. Selection retains
  matching and residual locations within the caller's location limit.
  For ancestor selection, each read keeps only verified physical triple
  mappings and the terms reachable from them. The decoded read limit caps
  the logical size of retained parent evidence. In a forward read, one
  candidate can use an additional allowance of that size while its final
  frame verdict is pending. When the verdict replaces an earlier record,
  its earlier charge is released before admitting the candidate. If the
  candidate does not fit, ancestor lookup scans and direct lookup can still
  use the verified postings. An allocator refusal while preparing a
  candidate returns an error. Both readers charge each index separately
  for its parent mappings and reachable terms. They copy these terms
  from the comparison arena, including terms from an earlier dictionary
  prefix. Repeated terms in separate indexes consume separate space.
  A later refusal leaves earlier evidence available.
  The walk visits each parent identity once, keeps its physical aliases, and
  charges each posting lookup against the shared payload limit.
  Typed value probes admit the encoded range before deriving ordered keys.
  Typed value comparison hashes each covered octet value once per index and
  retains a posting for every physical definition of that value.
  Selection includes residual definitions and keeps octet digests as candidates
  for exact byte comparison.
  A verified claim with no qualifying signature can prioritize those
  locations. A sealed,
  unverified or unavailable comparison leaves the full interval eligible for
  scanning.
- **Unit filters built once.** A unit's membership filter is built by peeling
  from the keys of the unit with a fixed seed and integer-only geometry, so
  the same unit gives the same filter bytes on every target.
- **Summary selection skips row bodies.** `SummaryRead` retains one record
  per verified row frame when requested by a whole read or a final forward
  observation. A completed read attaches the first qualifying signer to
  each summary in one pass through its signature checks. The filtered
  graph scan binds the summary to the original immutable image and checks
  row placement against the closing index. The stored row counts advance
  the graph directory without fetching excluded row bodies. A remaining
  reference into the excluded interval requires a full scan. Membership
  evidence borrows the stored payload and records the filter's extent.
  A comparison releases its decoded compressed payload before the next
  summary. Probing a verified, trusted compressed membership candidate
  decodes at most 65,536 bytes into temporary storage.

- **Private delivery.** The writer borrows the release while preparing
  the pack directory and stages a complete pack for sealing. A metered
  whole read retains an index and key identifier per opened blob member.
  Ordinary reads omit that table. The authenticated original supplies
  the inner input directly. The host must admit both reads and protect
  the retained plaintext. See [private delivery](STATE.md#deliver-an-intact-release).
- **Page membership.** A pinned lookup reads the opener, one decision
  and one page. Full directory verification fetches the other selected
  identifiers without their payloads. A compact proof trades those
  requests for at most two directory chunks and sixteen sibling values.
  The verifier retains one offset per coordinate in a single bank.
  A field with a separate presence page requires a second page check.
  See [page access](STATE.md#verify-one-page-or-field) for the trust
  and disclosure limits.
- **Observation evidence.** A release replay retains the selected
  segment's inert descriptors, binding positions and suppressed
  frame and IRI pairs for operation inspection. A generic graph read
  retains no extra program bytes. Each named commit stores its run's
  replay charge so a verifier can refuse work before reconstructing
  the selected state.
  Each verified blob and external declaration keeps one frame offset.
  The observation verifier indexes these positions by digest for the
  duration of the read and prefers the first committed occurrence.
  Pack members retain their original order.
  Verification walks the ordered frame, signature and durability
  records together. Repeated assertions keep their individual
  signatures even when the decoded P4 payload is shared. Retaining
  the complete carrier permits repeated independent judgments.
- **Guest execution.** Each invocation compiles a fresh program with a
  bounded operand stack and private storage. Wasm validation records
  branch destinations and the maximum operand depth of each function.
  Each call reserves space for its locals and operands in a shared
  vector. No compiled objects survive the invocation.
  A bitmap uses one bit per logical image byte to charge
  overlapping packed writes only once. The transaction retains the output
  and ordered intents until it verifies the durable decision. See the
  [invocation limits](STATE.md#invoke-a-released-operation).
- **Two banks for working state.** Each logical page has two physical
  slots. A transaction replaces only changed pages in their opposite
  banks and publishes one decision. Even a one-bit edit binds the
  whole image and the full directory digest. Independent recovery
  reads a stable file and authenticates both decisions and the winning
  pages. The host retains the previous selection across publication.
  See [working state](STATE.md) for resource accounting and limits.
  The `v2_state` benchmark reports in-memory reads, writes, hashes and
  allocation for aligned counters and packed status codes. Submission
  includes resetting the file to its initial bytes. The append comparison
  starts with verified immutable objects. The direct edit measures only
  the raw field store. No measurement includes durable storage latency.
- **Repeated publication.** With [continuous protection](STATE.md#reuse-verification-under-an-exclusive-fence),
  a writer can retain a verified file, image and directory in private
  memory. It reads both decisions and changed slots and hashes changed
  chunks and their ancestors. Budget the entire retained set. The first
  edit builds both trees and short images can cost more to retain than
  to verify again. The `v2_state` repeated edit cases compare full reads,
  establishment and continued use with simulated storage version checks.
  The simulation excludes the cost of providing storage protection.

## Opt-in

| Need | Call |
|---|---|
| Fold into a `Graph` | `reader::read(&bytes, allow_segments, expected_head)` |
| Untrusted input | `reader::read_with_limits(&bytes, options, GtsReadLimits::DEFAULT)` (generation 1) or `v2::read_with_limits(&bytes, ReadLimits::default())` (either generation) |
| No final union graph | `reader::read_to_sink` or `read_to_sink_with_options` with a `StreamingSink` |
| Read from a stream | `reader::read_to_sink_from_reader(reader, options, &mut sink)` and `read_to_sink_from_reader_with_limits` |
| Keep source term identity beside a legacy projection | Override the `ResolvedSink::emitted_row_source` and `ResolvedSink::resolved_triple_source` callbacks. Consumers own any extra storage. The defaults retain no additional state. |
| Write a log | `writer::Writer` (`add_quads`, `add_blob_owned`, `add_blob_transformed`, `into_bytes`) |
| Write a stream to a sink | `v2::SegmentWriter::new(sink)` (also `new_with_parity`, `new_live`) |
| Compress live generation 2 frames | `v2::SegmentWriter::new_live(sink)?.compressed(v2::FrameCompression::level(3)?)` (also on `new`, `new_with_parity`) |
| Close a direct blob with selected content indexes | `v2::write_indexed_blob_segment` accepts blob compression and parity choices and derives the requested substring and declaration indexes. The index frames use plain storage. |
| Author indexes for packed units | `SegmentWriter::add_pack` returns the ordinary frame position and the member digests in input order. Use these with `UnitFilter::for_unit` for blob and chunk members, and with `blob_declaration_key` for blob members. A structural writer retains one entry per packed unit, including identical digests, and allocates a temporary list to sort the entries at close. |
| Build a substring filter for a repeated payload | `UnitFilter::for_unit` retains distinct keys and sorts them before construction. Probing still charges every gram occurrence. |
| Plan a batch of substring probes on one completed read | `WholeSubstringRead::probe_plans` reuses the verified occurrence evidence. It charges each decision's encoded byte length without serializing the record or scanning the occurrence body. |
| Search verified clear units in one immutable image | `v2::WholeSubstringRead` retains the decoded blob and chunk bodies for standalone, compressed, referenced and packed occurrences. It borrows the admitted plain filters, shares a verified chunk body with recipe rebuilding, and can reuse equal packed chunk bytes across occurrences. An authenticated exclusion skips body access during a query. |
| Search after fragmented input | `WholeSubstringRead::read_forward` captures verified clear unit bodies and admitted filters during the normal forward pass and settles them at end of input. It retains an additional copy of a captured body while the forward reader can still use that body to compare an index. |
| Scan joins across verified clear units | `WholeSubstringRead::search_joined` accepts exact targets in the caller's logical order, including repeats. It resolves all targets before emitting results and carries one exact matcher across the unit bodies without concatenating them. `search_joined_visiting` allows a caller to refuse the scan before bytes are inspected or stop at the first offset beyond an output ceiling. |
| Append rows over a repeating vocabulary | `v2::SegmentWriter::new_live(sink)?.with_term_table(v2::TermTableBound::new(terms, bytes))?`, then `intern_term` and `add_lines` |
| Close an incrementally written segment with an index | `v2::SegmentWriter::new_indexed(sink)?` (also `new_indexed_with_parity`, `new_indexed_live`), append, then `close_indexed(limit, &mut capacity)`; sparse `read_range` then serves it |
| Skip attested row intervals in a closed segment | Complete `SummaryRead::read` or `SummaryRead::read_forward` with the original image and signature inputs, then call `scan` with a `SummaryGraphQuery`. |
| Read a few frames of a large generation 2 segment | `v2::SegmentWriter::new_live(sink)?.recording_positions()` then `take_frame_positions()`; later `v2::forward::read_frame_at(&mut source, offset, registry, capacity, emit)` (`read_frame_at_with` and a `FrameDictionary` for terms and row frames) |
| Verify a generation 2 stream without keeping payload bodies | `v2::forward::Stream::direct_only(capacity)` admits every frame with direct storage except one that compares against earlier payloads. Link, payload, unit and commit checks still run. The reader keeps verification state and the text of each term it reads, and releases earlier payload bodies. A stored reference, segment summary, string index, or source index of the statement or adjacency family stops the stream with a typed refusal. |
| List the segments and frames of a large unindexed generation 2 file | `v2::forward::walk_structure(&mut source, length, capacity, emit)`: heads and identifiers only, payloads skipped by seek |
| Store repeated payloads once in a generation 2 segment | `v2::SegmentWriter::new_reusing(sink, v2::PayloadReuse::new(entries, bytes))?` (or `reusing_payloads` before the first frame). `.with_filter(budget)` reserves space within `bytes` for a blocked Bloom filter. `.with_filter_reservation(budget)` keeps the same insertion limit with filter lookups disabled. `reuse_counters()` reports offered, lookups, reused, collisions and not-indexed frames. |
| Compress frames | `FrameOptions { transform, zstd_level, dict, .. }`; `WriterOptions { dicts, zstd_level, .. }` |
| Larger `zstd-rsyncable` units or window | `Writer::set_rsyncable_layout(RsyncableLayout::default().with_unit(n)?.with_window_log(w)?)` (also on `StreamWriter`; `codec::encode_chain_with_layout`; `MediumPlan::rsyncable_layout` in `purrdf-rdf`) |
| Reorder for delivery | `compact::compact_streamable(&data, CompactionParams { .. })` with a `DictPlan` / `DictStrategy` |
| Index for random access | `Writer::add_index`, `add_index_with_mmr` |
| Write a canonical segment from a fold | `v2::write_canonical_segment(&fold, &references, &[v2::CanonicalBlob::stored(bytes, media)], v2::FrameCompression::level(12)?, limit, &mut capacity, sink)` (one labelling pass; no read) |
| Compact a read at a chosen zstd level | `v2::compact_with(&graph, profile, v2::FrameCompression::level(n)?, limit, &mut capacity, sink)`; `v2::compact` is the level-12 form |
| Catalogue and reconcile sealed rolls | `v2::roll_set::CatalogueWriter::append_sealed` and `rebuild_catalogue` derive the receipt and event bounds from each unit's checked whole fold. The writer stages one catalogue segment before each append. The holder procedure requests whole-fold labelling for content bindings. |

```rust,ignore
use purrdf_gts::reader::{GtsReadLimits, ReadOptions, read_with_limits};

let graph = read_with_limits(&bytes, ReadOptions::new(true, None), GtsReadLimits::DEFAULT)?;
```

`GtsReadLimits::DEFAULT` caps input at 256 MiB, 1,000,000 items, 2,000,000
terms and 8,000,000 rows, among other fields; `GtsReadLimits::UNBOUNDED` is the
explicit trusted-input choice.

## Maximum throughput

- **Prefer `read` over a sink when you need a whole graph on many cores.** It is
  the path that fans out content-id hashing and segment folds. The sink readers
  walk frames one at a time on the calling thread.
- **Many segments parallelize; one segment mostly does not.** Segment folds run
  in parallel only for more than one segment and no content-key resolver, so a
  file split into independent segments reads faster than a single long log.
- **Pass owned buffers.** `Writer::add_blob_owned` avoids the clone that
  `add_blob` makes of the payload.
- **Pass a blob in parts.** `SegmentWriter::add_blob_parts` writes one blob frame
  from several slices without gathering them into a contiguous buffer when frame
  compression is off, so peak memory does not grow with the blob. It walks the
  parts three times (length and unit digest, payload digest, write), so the
  iterator must be cheap to clone. With compression on, the parts are gathered
  once because the compressor needs the whole payload.
- **Batch rows.** `add_quads`, `add_reifies` and `add_annot` take slices, so
  emit one frame per batch rather than per row.
- **Choose the transform deliberately.** A zstd-family transform trades CPU for
  size per frame; pick the level once in `WriterOptions::zstd_level` so frames
  and catalog agree. A pinned dictionary (`DictStrategy::Pinned`) skips
  training; `Trained` derives one from the pack's blobs.
- **Reuse a dictionary across frames** with `WriterOptions::dicts` and
  `FrameOptions::dict` for many small similar frames.

- **Compress live generation 2 frames when storage or transfer outweighs
  writer CPU.** `SegmentWriter::compressed(FrameCompression::level(n)?)` stores
  each payload of at least 64 bytes that saves more than 16 bytes as one
  independent zstd frame; parity frames and empty payloads stay plain, and the
  segment reads to the same fold and the same frame identifiers as its plain
  equivalent. One compressor and its output buffer live as long as the writer.
  A writer with a `Send` sink can move between threads with that workspace
  intact. The `gts_v2_live_compression` bench uses 4,000 log lines of about
  150 bytes, with 592 KB of payload and about 117 bytes of envelope and parity
  per frame. The whole segment is 1,062,373 bytes plain, 858,192 at levels 1
  and 3, 858,065 at levels 6 and 12,
  and 852,883 at level 19, so short records leave a level choice little to gain;
  larger records gain more. Writer time on a loaded host (report-only): plain
  11 ms, level 1 32 ms, level 3 34 ms, level 6 36 ms, level 12 42 ms, level 19
  68 ms. The bench reports allocations for the one-shot compressor and for the
  writer, but those rows measure different work, so this guide makes no claim
  that compressor reuse lowers allocations.

- **Write packs of a chosen size from a live writer.** `SegmentWriter::add_pack`
  writes one pack frame from caller members (`PackMember::Chunk` or
  `PackMember::Blob` with an opaque media label) and returns each member's
  unit digest with the pack frame's own offset and length, which exclude any
  parity frame or cadence commit written after it. The writer keeps no map from
  digest to frame; the caller keeps the returned digests with the offset. A
  chunk member has no declaration, so a whole read reports it as an
  unreferenced unit at information level and a forward or positioned read
  emits it by digest; a blob member is declared with its label and joins the
  graph's verified blobs. The member bytes may total at
  most the caller's `target_size`, which also bounds the pack's in-memory buffer;
  a larger total is refused with `PackTooLarge` and nothing is written. The
  canonical writer keeps its fixed 16 MiB cut. On the `gts_v2_live_packs` bench
  (4,000 log lines, 591,926 payload bytes) one blob frame per record stores
  1,106,373 bytes, and packs of 16, 256 and 4,096 records store 823,168, 801,586
  and 800,156 bytes. Packing removes about 77 bytes per record of frame
  envelope; about 52 bytes per record of directory entry and digest remain.
  Gains flatten once a pack holds a few hundred records. Writer time is
  report-only on a loaded host. A pack is non-canonical, and the canonical
  region and ordering rules do not apply to it.

- **Define each term once on a live generation 2 writer.**
  `SegmentWriter::with_term_table(TermTableBound)` holds a table of the terms the
  writer has defined. `intern_term` returns the identifier of a known term
  without writing it and gathers a new term into one `terms` frame of up to
  4,096 definitions; `add_lines` appends quads, reifier bindings, annotations and
  empty graphs by identifier, with no fold argument. Memory follows the distinct
  terms in the table, not the rows appended. `add_rdf` on the same writer
  re-defines every term of its fold, so a log-shaped workload uses `add_lines`.
  The table is emptied before it would exceed `TermTableBound::terms` entries
  or `bytes` retained bytes (the text or label of each entry plus a fixed
  allowance for bookkeeping, an estimate and not an allocator measurement), and
  a term that arrives afterwards is defined again. Every frame the table writes
  declares arrival order, which admits that second definition. Identifiers are
  never reused, so earlier handles stay valid. A bound below the working
  vocabulary makes every emptying re-define terms the rows still need, so set it
  above the vocabulary. On the `gts_v2_live_term_table` bench (a vocabulary of
  160 IRIs; rows are quads with a graph; the host had 32 CPUs and a load average
  near 32, release-optimized bench profile, counting allocator) the segment
  stores 10.57, 10.38, 10.92 and 11.03 bytes per row at 20,000, 200,000,
  2,000,000 and 8,000,000 rows. Peak working bytes are 482,557 at 20,000 and
  200,000 rows and 763,496 at 2,000,000 and 8,000,000 rows; the step
  coincides with the segment first exceeding one 4 MiB parity span; that parity
  causes it is an inference, not a measurement. The peak does not grow between 2,000,000 and 8,000,000 rows. Appending the same
  rows with one `add_rdf` fold per 1,000 rows stores 16.37 and 16.49 bytes per
  row at 20,000 and 200,000 rows, 1.55 to 1.59 times as much. Time is report-only
  on a loaded host: 3.5 ms for 20,000 rows through the table (which hashes four
  terms per row) against 3.1 ms through folds, so the table trades a small
  per-row cost for stored size and for not holding a fold.

- **Walk the structure of a file without reading payloads.**
  `v2::forward::walk_structure` lists the segments and frames of a seekable
  generation 2 file from frame heads and identifiers. It reads each frame's
  heads, content record, storage record, identifier and signature list and
  seeks over the payload, so the bytes read follow the frame and not its
  payload (the `v2_structure_walk` test reads the same bytes within sixteen
  per frame for payloads sixty-four times longer). It verifies the identifier
  chain from the opener and each commit's count and root, and it does not
  verify payload bytes; read a chosen segment fully for that. It issues small
  reads and a seek per element, so a buffered reader gains nothing.
- **Read selected frames by recorded offset.** A holder that records frame
  positions as it writes (`SegmentWriter::recording_positions`, drained with
  `take_frame_positions`) can keep its own look-aside index and read a frame
  back with `v2::forward::read_frame_at` instead of reading the segment around
  it. The call walks the CBOR heads of the one item to find its extent (string
  bodies are skipped by seek) and then reads exactly those bytes, so I/O and
  memory follow the frame; on the `v2_frame_positions` test a blob frame in a
  5 MiB segment costs at most three times its own length in bytes read; a
  pack of 4,269,762 bytes that follows sixteen MiB of a 22,410,666 byte
  compacted segment cost 4,269,826 bytes read, the pack's length plus 64 bytes,
  and the test bounds it at twice the pack's length.
  Recording keeps one 24-byte entry per frame until drained and nothing when
  not enabled; the writer always counts bytes, which costs one checked
  addition per sink write plus one per frame. The read verifies the frame's own digests only; chain position, commit
  coverage and segment findings still need a read of the segment.

## Minimum memory

- **Stream.** `read_to_sink_from_reader` consumes one CBOR item at a time and
  does not build the union graph, folded quads or blob payloads. It still keeps
  the segment-local term table and validation sidecars, so memory is not
  independent of segment graph complexity.
- **Move the term table out of memory.** `read_to_sink_with_dictionary` and
  `read_to_sink_from_reader_with_dictionary` (and their `_and_limits` forms)
  keep the segment-local terms in a caller-owned `dictionary::TermStorage` and
  deliver them through `StreamingSink::stored_term`, so the reader holds no
  resident term vector; frame buffers and validation sidecars remain.
  `dictionary::SpillingDictionary::new(resident, external, policy)` migrates
  resident terms to the host's external store before they pass
  `SpillPolicy::AtBytes(n)` live bytes, or uses the external store from the
  first entry with `SpillPolicy::External`. The engine opens no files; the host
  supplies the store.
- **Read generation 2 incrementally.** `v2::forward::Stream::new(ReadCapacity)`
  takes consecutive byte chunks through `feed` and reports arrivals as events.
  A `Stream` is at most 16 KiB inline: the per-frame capture, the open segment
  and the lost-byte run live behind admitted boxes, so many readers held at
  once cost little until they read. Recovery from a failed item replays retained
  bytes from a queue instead of by recursion, so the stack a read needs is one
  fixed call chain and does not grow with the input; a 256 KiB thread stack
  reads every hostile input family the same as a large one. A reader that
  resumes at a known segment boundary uses `Stream::starting_at` or
  `Stream::restart_at` instead of reading from offset zero, and
  `Stream::sealed_end` tells it when the bytes fed so far end on a committed
  segment.
- **Bound untrusted input** with `GtsReadLimits` (encoded input, items, frame
  and blob sizes, aggregate decoded bytes, terms, rows, metadata, diagnostics,
  work). `v2::ReadLimits` adds generation 2 capacity and nesting depth.
- **Write to a sink.** `v2::SegmentWriter<W>` writes to a caller-owned `Write`
  rather than building a `Vec`.
- **Reuse checked key identities.** Signature inputs retain one consistency
  result per distinct held key. Each read still pays the P7 key schedule.
  Repeated signatures reuse the result without hashing the public key again.
- **Reuse private snapshot setup.** An authorized `RecipientSession` retains
  its key table and checked first use for one immutable representation.
  When the manifest is the first seal, the cold read uses four requests
  and a warm read uses three. Both open the root, manifest and authority
  under the session's remaining credit. A changed grant prevents reuse.
- **Compare canonical storage on demand.** `RdfGraph::check_reference_storage`
  decodes admitted frames again and runs the caller's P7 reference encoder
  on payloads of at least 64 bytes. It streams reconstructed bytes into a
  comparison with the original segment. The comparison retains a frame,
  the parity recorder, item lengths and a verdict per checked segment.
  Reads without the encoder incur none of this work.
- **Write canonical output from the fold.** `v2::write_canonical_segment` labels
  and writes one fold with no intermediate segment or read. Direct writing and
  compaction hash the canonical order without retaining an expanded encoding
  for each line. The writer releases the admitted lines after constructing its
  output dictionary and index counts.
- **Compact a complete single-segment fold once.** Whole-file compaction labels
  the file fold once when the sole segment covers the read without omissions or
  recoveries. Other files still charge their own folds before the file fold.
  At one million rows, this reduces the compact phase's peak working allocation
  from 1,100 to 795 MiB on the log-shaped fixture and from 1,649 to 1,206 MiB
  on the quad-heavy fixture. Process resident high water falls from 1,908 to
  1,590 MiB and from 2,824 to 2,354 MiB, respectively. The direct path's peak
  working allocation is unchanged. Its allocations fall from 15 to 10 million
  on the log-shaped fixture and from 18 to 13 million on the quad-heavy fixture.

  The following million-row observations use the optimized benchmark profile,
  Rust 1.102 nightly, and Linux x86-64 on an AMD Ryzen AI Max+ 395. Host load
  varied between runs. The rates describe the recorded runs and do not
  establish a wall-clock speedup.

  | Fixture | Phase | Rows per second | Incremental working MiB | Process RSS MiB |
  | --- | --- | ---: | ---: | ---: |
  | Log | Direct canonical write | 200,887 | 795 | 1,228 |
  | Log | Plain write | 7,490,805 | 62 | 391 |
  | Log | Read | 528,931 | 598 | 1,022 |
  | Log | Compact | 171,166 | 795 | 1,590 |
  | Quad-heavy | Direct canonical write | 102,022 | 1,206 | 1,814 |
  | Quad-heavy | Plain write | 3,430,849 | 114 | 595 |
  | Quad-heavy | Read | 237,660 | 829 | 1,439 |
  | Quad-heavy | Compact | 67,372 | 1,206 | 2,354 |

  Set the row count with `PURRDF_BENCH_ROWS` for `v2_canonical_direct`. Its
  default comparison checks byte equality at the reference compression level.
  To measure resident high water, run the benchmark executable under a host
  process timer. Select `PURRDF_BENCH_FIXTURE=log` or `quad` and set
  `PURRDF_BENCH_THROUGH` to `canonical`, `write`, `read` or `compact`. Resident
  high water includes fixture construction and all prerequisites. The
  benchmark's allocation window isolates working storage for each phase.
- **Closing an incremental segment holds its fold.** A writer opened by
  `new_indexed`, `new_indexed_with_parity` or `new_indexed_live` mirrors each
  term definition, row and blob declaration it writes, because the closing
  index states the statistics and content digest of the segment's fold and the
  sink cannot be read back. Resident memory grows for the writer's life with: one fold term per
  distinct term, one `usize`-wide identifier-map entry per term definition
  (a definition after a table reset adds an entry), one line per distinct row,
  one entry per distinct blob with its media types (no blob bytes), one length
  per written frame (parity frames included), one graph-directory range at each
  change of graph between rows of a kind, one predicate count per distinct
  predicate identifier, and one type run at each change of frame type. None of
  it is bounded by a term table's bound, and `close_indexed` labels that fold with working memory proportional to it. A
  term a bounded table defines again folds to the one term. With parity the
  writer also holds the open span, up to four MiB, until close. `close_indexed`
  writes held-back definitions, a commit unless the last frame is one, then the
  index, the final span's parity frame, `offsets` and the locator, in that
  order. The full writer accepts RDF frames, whole blobs, external blob
  declarations, summaries, string and source indexes, and commits. A
  structural closing writer also accepts packs and writes no fold claim.
  Both refuse uncovered content before writing it. A writer that does not
  need a closing index uses `new`, `new_with_parity` or `new_live` and keeps
  no mirror.
- **Process blobs through the reader.** `BlobContent::reader` reads a payload
  without concatenating its chunks.
- **HTTP range reads.** The direct and HTTP transports share one request
  budget and reserve one exact output buffer per admitted range. A fixed
  length and strong validator let the host reject a changed representation
  before consuming a response body. The HTTP reader retains no response
  cache. Use the existing exact or suffix bootstrap according to the byte
  and request limits. On the serving side, `HttpObject` hashes the
  complete export once. Keep it for the lifetime of the immutable bytes.
  Each authorized response borrows a slice without copying its body.
- **Snapshot page sizes.** `benches/v2_native_snapshot.rs` records writer
  workspace, physical requests, decoded bytes and output allocations across page
  sizes and quad orders; use it to pick a page size for your access pattern.
- **Compound scans.** `snapshot::native::compound::evaluate` retains each
  consulted answer and one proof per observed mapping. An independent
  join bounds pair comparisons separately from output rows. It checks
  actual rank order on shared variables before merging. For ordered
  inputs the join advances through the right side by rank and replays
  each equal run for duplicate left bindings. This costs an order check
  on the input mappings and needs no second table. Unordered inputs
  retain the full pair charge. A correlated
  step keeps a table of the distinct substituted patterns and their
  witnesses until the step ends. A bind join retains all matching rows.
  Existence filters retain at most the first matching witness per pattern.
  A repeated substitution reuses even an incomplete result. Set the scan
  limit for the entire plan and keep the physical reader budget cumulative.
  Use the `repeated` cases in `benches/v2_native_snapshot.rs` to compare
  an independent join with a bind join over the same named graph.
  The `subject` case reports the pairs checked in an ordered self join.
  A distinct projection uses a set of borrowed mappings during reduction.
  `evaluate_shards` resolves constants only for consulted steps and
  keeps their deciding dictionary blocks with each scan. The reader
  shares its transport limits across dictionary, set and member reads.
  Repeated VALUES restrictions reuse the first scan and copy its
  matching witnesses with their original proof indices. A table of
  distinct restrictions stores the row range for each scan. Each
  consultation retains the substituted request and the intervals,
  publications and manifests of the members it tried. A proof index
  binds these to the scan answer even after projection. The reader
  records one range entry per attempt while composing a query.
  Cache hits consume an entry. The request ceiling independently
  bounds these entries and physical callbacks. Declared objects
  retain one record per nested carrier or external callback.
  Member and set transports exchange the same transcript buffer
  when translating ranks, including on a failed range. A failed query
  moves that buffer into `ShardFailure` alongside the original refusal.
  This keeps the error larger than a pointer but needs no allocation
  after a failed callback.

## Payload reuse

Payload reuse is off by default. The constructors `SegmentWriter::new_reusing`,
`new_with_parity_reusing` and `new_live_reusing` reserve the index before
writing the opener. Alternatively, call `reusing_payloads` on a fresh writer
before the first frame. The opener is identical for both choices and for
direct storage.
An elected writer indexes each eligible single-payload frame of at least 64
bytes (the compression threshold; a shorter payload is never smaller as a
reference) by frame type and the first 8 bytes of its payload digest. It
compares the full bytes before it writes a reference in place of the payload,
and writes the frame in full on any key collision.

The index admits at most `entries` distinct payloads under
`PayloadReuse::new(entries, bytes)`. The copy limit is `bytes` minus any
filter reservation. The writer stores a frame in full and counts it as not
indexed if either limit is reached during preparation or at insertion, when
an intervening frame such as a cadence commit may have taken room. The
table's slots are outside the copy and filter budget. `reuse_retained`
reports the copies and table slots as `index_bytes` and the actual filter
allocation as `filter_bytes`. Their sum is the full retained cost.

`with_filter(budget)` adds a blocked Bloom filter consulted before the
index lookup for each eligible payload. A negative answer skips that
lookup. The writer checks the table before inserting a written frame, to
preserve the first candidate for its key. The filter mixes the frame type and
digest prefix used by the index and probes one aligned 64-byte block. It takes
the smallest power-of-two block count whose best hash count meets
`FILTER_FALSE_POSITIVE_TARGET` (1%) at the entry bound, capped by the filter
budget and the byte bound. `filter_layout` reports the
chosen bytes, hash count and expected false-positive rate. A positive answer
for an absent payload costs one index probe and is counted as
`filter_false_positives`. Use `with_filter_reservation(budget)` to charge the
same planned bytes against the copy limit with zero filter allocation and
unchanged output. The default has zero reservation. Keep filter lookups
disabled for mostly repeated input, where the writer spends more time
consulting the filter than it saves in index probes.

The report-only bench `v2_payload_reuse` writes a log of 20,000 records
(2,400,467 payload bytes, with three in four drawn from 231 repeated status
lines) on a live writer. It gives both compressed reuse variants the same
64 KiB reservation within a 64 MiB bound, for a copy limit of 63.9375 MiB.
The earlier measurements below used a separate filter allowance outside the
64 MiB copy budget. They were collected on an AMD Ryzen AI MAX+ 395
(32 threads) using the `bench` profile. Write times are the central
estimates over 100 samples.

| Writer | Stored bytes | Reused | Index bytes | Peak working bytes | Write time |
|---|---|---|---|---|---|
| direct | 5,253,007 | 0 | 0 | 8,692,163 | 72.1 ms |
| zstd level 3 | 4,567,746 | 0 | 0 | 8,739,718 | 165.0 ms |
| reuse | 3,036,916 | 14,769 | 734,994 | 5,281,885 | 68.4 ms |
| reuse and zstd | 3,026,363 | 14,769 | 734,994 | 5,298,259 | 92.4 ms |
| reuse, zstd and a 64 KiB filter | 3,026,363 | 14,769 | 734,994 | 5,363,795 | 106.5 ms |

The bench in test mode on x86-64 reports 25,231 index probes with only the
reservation and 20,000 with the filter. Both variants send 448,274 bytes
through the compressor and retain 734,994 index bytes. The active filter
retains 65,536 bytes and reports zero false positives on the fixture. Its
five-hash layout has an expected false-positive rate of 2.31% at the
65,536-entry bound. The timing above shows the cost of consulting the
filter on this mostly repeated input.

Reading costs more allocation: the reader keeps direct payload
bytes until the end of their segment so a reference can resolve (borrowed for a
plain payload in the whole read, copied for a compressed payload and in the
forward reader). The general forward reader keeps these copies for every
registry 3 segment, whether or not it holds a reference. The writer's
reuse bounds do not limit them. Their size is at most the segment's charged decoded bytes, so
`PayloadCapacity::decoded_bytes_per_read`, 64 GiB by default, is their only
ceiling; a host with less memory lowers that limit. A caller whose input holds
no reference and no index over earlier payloads avoids the copies with
`Stream::direct_only`. An allocation the
allocator refuses is returned as a typed payload resource error. In the bench
the read of the reused segment makes 121,763 allocations against 106,988 for
the direct one. The sparse reader caches the verified eligible frames of a
registry 3 segment, held by value in fallibly reserved query storage, so no
frame is decoded or charged twice.

For single-segment extraction, `read_committed_blob` writes direct chunk
and blob targets to the caller's seekable spool. The reader keeps their
offsets and lengths and reuses those extents for recipe units. A reference
pays for a seek, a read and a digest check after its decoded length passes
the capacity checks. Other eligible payloads, including packs, still use
the forward reader's in-memory store. The spool trades scratch I/O for
a smaller heap requirement on large chunked blobs.

Generation 2 always uses registry 3. Readers need support for references
to verify reused payloads and support for the structural closing index
to answer indexed graph and member queries.

## Trade-offs

- For bindings, suppressions and snapshots larger than 1024 bytes, a
  structural walk checks the decoded payload before the content decoder
  reads it. Under a later registry the walk also covers CBOR grammars
  where a future tag can interrupt decoding. At depth 1025 the decoder
  judges only the preceding bytes, using the next term ID and summary
  interval from the segment prefix. A broken link precludes the content
  check. A forward read can repeat the structural walk when a witness
  fails to heal the link. Binary payloads have no CBOR root and incur no
  walk. Payloads of at most 1024 bytes cannot reach the refusal depth.
- `read_with_limits` first drives the input through the streaming fold and then,
  if every ceiling holds, materializes the graph, so admission costs an extra
  pass over the input. Use `read` only for input you trust.
- A sink that supplies `StreamingSink::frame_scratch` has every transformed
  non-blob frame (snapshot, terms, quads, reifies, annot, meta, suppress, index,
  opaque and unknown kinds) decoded straight into that scratch during the
  whole-read admission pass as well as the fold, then read back one row or entry
  at a time, so no allocation is sized to the decoded frame. Measured with
  `thin_rust_alloc_probe` on x86_64 Linux in the optimized test profile, a 1 GiB
  frame of zeros imports with a peak working set of 1.6 MB (the decoder window),
  against 1.08 GB resident. The cost is one extra decode of each such frame into
  caller scratch, and one scratch open and finish per transformed frame per pass,
  so a log of many small transformed frames pays that fixed cost per frame; write
  such a log untransformed or in larger frames. The small map frames (`meta`,
  `suppress`, `index`, `opaque`) materialize the value they retain. A scratch
  failure during admission, at open or while spooling, stops the read before the
  real drive with the failure as its native cause, so no callback precedes it. Without
  scratch, or with a content key, frames decode resident. Malformed CBOR inside a
  spooled frame is reported from the replay decoder, so its detail text can differ
  from the resident decoder's; the diagnostic code and frame index are the same.
  Spool mode also does not charge the malformed item's bytes to
  `total_decoded_bytes` or `largest_decoded_frame_bytes`, which the resident
  decoder does.
- Parallel verification uses more cores and transient memory to cut wall time;
  `read_to_sink` uses one thread and less memory.
- A larger `zstd-rsyncable` unit gives each frame more history to match against,
  at the price of coarser delta-transfer granularity: a change re-sends its whole
  unit. The default stays 65,536 bytes, and its output is byte-identical to the
  encoder with no layout. Window logs up to 27 are accepted because a reader
  refuses a larger window; a window above the unit has no effect, and a window
  below both the unit and 128 KiB cuts the blocks inside each frame to the window,
  leaving the frames and their cut points where they are. Neither setting
  is declared in the codec catalog, so a reader recovers them only by observing
  `codec::zstd_block_layout`. On `long_range_payload`, 8 MiB (8,388,608 bytes) of
  N-Quads-like rows whose subjects and objects recur far beyond 64 KiB, the stored
  size is 717,988 bytes at the default unit (and at 64 KiB with window log 27),
  713,890 at 1 MiB, 714,233 at 4 MiB and 718,201 at 4 MiB with window log 27, a
  gain of at most 0.57 percent on this corpus; the 4 MiB unit with window log 27
  stores slightly more than the default. Encode time was 21 to 27 ms and decode
  14 to 17 ms across the layouts, measured at a load average of about 56, so the
  timings orient and do not rank; `benches/authoring.rs` reports them.
- Compression and deterministic dictionary training cost CPU at write time and
  save space and bandwidth; dictionaries help most with many small, similar
  frames.
- The resource ceilings protect the host and refuse large valid archives; raise
  the specific field, not the whole contract.

The benchmark suites are `benches/authoring.rs` (zstd-rsyncable blocks and
layouts, `.nq.gz`
transport decoding, gzip encoding, snapshot emission, reader allocation counts),
`benches/v2_streaming.rs` (generation 2 streaming throughput and scratch
allocation across source read sizes), `benches/v2_native_snapshot.rs` and
`benches/rfc3339.rs` (RFC 3339 `modified` stamps). All are report-only, and the
repository holds no recorded figures for them in `docs/BENCHMARKS.md`.
- The parallel phases run on the calling `purrdf-par` pool; see [choosing the thread count and pool](../../docs/HOW_TO_OPTIMIZE.md#choosing-the-thread-count-and-pool).
- A Bundle read keeps the first rejected opener offset and registry, when
  known, alongside each nested report. Registry checks can inspect these
  records without retaining the nested graphs. Bundle authoring shares
  the source read limits across the tree and visits each distinct member
  once, even when the source itself declares no profile. Co-signing
  adds a whole read only when an opener declares a Bundle. A header
  walk alone cannot establish the registry of a nested file.
- A whole read holds two credits, `labelling_units` and `cryptographic_units` of
  `ReadLimits::work`, each a single remaining value shared by the outer file and
  every nested file it reads, so a nested file starts with what the files before
  it left. Each debit observes the caller's signal, supplied through
  `SignatureInputs::with_stop`, and checks the remaining value; a read with the
  credit of `u64::MAX` still makes those calls, and the cost of that is
  not measured. The caller key-input schedule is a function of the lists as
  offered, so a list with repeated entries pays for every repetition. The
  canonical check of a segment that claims the canonical form pays the labelling
  of its own fold a second time, as one debit and without a second run.
- P9 conversion charges a single labelling credit across the mapped
  source, compaction and all three runs of the result read. It keeps
  the size and weight limits of each read separate. The caller can
  cancel with `reader::convert_with_stop` at stage boundaries and
  before debits. A proof holder reads the result independently with
  the ordinary P7 stages.
- A forward read (`forward::Stream::with_work`) holds the cryptographic credit
  only, because it runs no labelling. It debits the key-input schedule when the
  stream is created, and the key resolutions, openings and signature checks of
  a frame at the item boundary that decides the frame, at the whole read's
  amounts and before any event of the frame is delivered. A held frame's
  signature records are charged at the boundary that holds it, for the subject
  its provisional link names; a healed frame is charged once more for its
  changed subject. When one boundary decides a held frame and the frame that
  heals it, the openings of both run before the signature checks of either,
  and a keys frame whose layout the new frame decides is delivered after those
  debits. A complete framing loss with both opening and signature keys
  requires a preliminary walk of the bounded recovery window. The walk
  charges openings in order and retains their outcomes in the projection
  ledger. The reporting walk reuses those outcomes before checking signatures.
  The preliminary walk holds direct payloads in memory to avoid appending
  them twice to an archive spool.
  The payload decoding of a held sealed frame is charged to the
  payload credit before the payload of the frame that heals it. A sealed frame
  opens only while content runs, and in a segment of a registry newer than the
  second the fold of a held frame can stop content on an enumeration that
  registry defines. There a sealed healing frame is decided with the stop the
  held frame's fold gives, found by running that fold's decoders on scratch
  copies of the dictionary, the declarations, the sealing state and the
  budgets, so the healing frame is opened, and its key resolutions and
  openings are charged, only when content still runs, as in the whole read,
  and every debit of both frames precedes the events of the held frame. Any
  other healing frame is decided first and takes the stopped verdict if the
  held frame's fold stops content; it has no opening, so none of its debits
  depends on the stop. A segment of the first two registries has no
  enumeration to stop on.
- Checked appends traverse Bundle members before writing to verify their
  registries. When the read stops early, a structural pass from the first
  opener checks declarations across P1 recovery windows. It uses the
  default decoded total for recovery candidates, retains per-frame parity
  limits and skips ordinary payload decoding. An incomplete Bundle check
  prevents publication.
- With `SignatureInputs::with_marks`, the whole reader orders byte targets by
  their first covered segment and keeps a running maximum end. Each
  segment needs one binary search over the intervals. Scope limits use
  separate counters that reset at each opener. A marked frame still spends
  its decoded bytes against the file total before any scope refusal.
- While a complete loss is pending, each item boundary charges the recovery
  prefix to the live credit, before the events of the boundary, and a failed
  debit ends the live read at that stage. The live credit keeps a ledger of
  operations, keyed by source record, stage, subject and cryptographic inputs,
  so an operation already in it is not charged again. A recovery projection
  charges a copy of the credit and returns what it spent, and the live
  credit takes it back with `resume` at each boundary of a pending loss, so a
  projection dropped afterwards keeps its charges. A projection of a declared
  end (`observe_end`, `result_delta`) charges a copy that the stream drops: it
  pays only the terminal work on top of what the boundaries paid, and the
  stream's remaining credit is unchanged by it.
- The ledger also holds the outcome of each evaluation a recovery projection
  made: the key a recipient wrap unwrapped, and the plaintext or the refusal
  of a sealed opening. A replay of the pending prefix therefore unwraps and
  decrypts each of them once however many boundaries the loss stays pending
  across. The plaintext copy is allocated fallibly, wiped when dropped and
  not printed by `Debug`; the live stream's own evaluations are not kept. The
  stream drops the whole ledger, plaintexts included, as soon as no frame is
  held and no loss is pending and no replay of read bytes is running, at the
  next item boundary or the end of a `feed`. While a loss is pending the
  ledger holds one plaintext per sealed frame the projections opened, and
  those frames lie inside the retained prefix, whose size the read already
  bounds.
