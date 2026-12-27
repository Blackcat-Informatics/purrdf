<!-- SPDX-License-Identifier: CC-BY-4.0 -->
# Optimizing with `purrdf-lex`

The lexical layer: scanners, terminals, escapers, and the JSON, YAML, CBOR and
XML readers. Module detail is in the [crate README](README.md).

## Automatic

- **Branch-free chunked scanners.** Every scanner in `scan` walks input in
  sixteen-byte chunks, tests each byte against its class's compile-time runs by
  one subtraction and one comparison, and finds the first hit by a trailing-zero
  count. LLVM lowers this to packed byte compares on x86_64, `aarch64` and wasm
  `simd128`, and to scalar code elsewhere. No runtime dispatch is needed
  (README, "The scan kernel").
- **Borrowed results.** The JSON `Reader` yields events with byte offsets over
  borrowed text, and `Str::decode` returns a `Cow<'a, str>`, so strings without
  escapes need no allocation.
- **JSON validation.** `Reader::check_value` uses the reader's nesting stack
  and measures decoded UTF-8 lengths without materializing string values.
  It builds a name index only for objects under `unique_members`. Tree reads
  index the member slots directly, so even escaped keys need one owned copy.
- **Escape scanning.** JSON unescaping and percent decoding scan long runs
  with packed byte comparisons. Percent decoding starts at the first escape
  and moves clean runs together when earlier triplets shortened the output.
- **Unicode text keys.** Full lowercase and alphanumeric membership use
  the pinned character database. ASCII maps directly. Non-ASCII text uses
  sorted scalar mappings and property ranges. The lowercase iterator
  borrows expansions and preserves the original context for final sigma.
- **Admitted normalization.** `unicode::nfc_with_memory` copies definite
  NFC input directly into the admitted result. Other inputs need two
  scalar buffers and an index permutation for stable combining order.
  Scratch is released before the result leaves the call.
- **Unicode quick check.** `unicode::is_nfc` checks combining order and the
  Unicode `NFC_Quick_Check` property. A `Maybe` result triggers a streaming
  comparison that includes the last starter before the non-ASCII suffix.
- **XML attribute names.** Only prefixed attributes can introduce new
  collisions after namespace resolution. Up to sixteen prefixed attributes
  need no sorting buffer for this check. Larger sets use a sorted index.
- **XML egress.** `xml::escape::push_into` validates a value before emitting
  any bytes, and writes its clean runs without an allocation. Values with
  more references than fit in a small stack array rescan only the tail.
- **No `unsafe` in this crate's scanners or readers, and it builds for
  `wasm32-unknown-unknown`.**

- `yaml::unescaped_double_quoted_body` checks the default spelling of
  each character. Writers can copy a matching body between delimiters
  without staging a second string. The caller still bounds the output.

## Opt-in

- **Your own byte class.** Build a `ByteClass` from a 256-entry table with
  `ByteClass::from_table` (see the README example) to get the same kernel over a
  writer's own delimiter set; `scan::find_byte` and `find_byte2` cover a single
  run-time needle.
- **Pull reading instead of a tree.** `json::Reader` (`next_event`, `next_key`,
  `next_item`, `skip_value`, `check_value`, `read_value`) can return a value's
  byte range. Use `skip_value` for syntax alone and `check_value` to validate
  Unicode escapes, decoded lengths and member uniqueness as configured.
- **Explicit bounds.** `json::Limits` (`max_depth`, `max_values`,
  `max_string_bytes`, `unique_members`), `yaml::Limits` (`max_depth`,
  `max_nodes`, `max_numeric_work`, `max_numeric_bytes`) and `cbor::Limits`
  (`max_depth`) bound a read. `json::Limits::DEFAULT` leaves values and string
  length unbounded; set them for untrusted input.
- **Admission-controlled reads.** The `*_with_memory` methods on the JSON
  reader (`next_event_with_memory`, `read_value_with_memory`,
  `check_value_with_memory`, `skip_value_with_memory`)
  take an `allocation::Memory` over an `allocation::Admission` implementor, which
  can refuse growth; the refusal comes back through the reader's `Error`.
  Escaped strings that may exceed the decoded length limit are measured before
  the reader admits a decoded buffer. With progress controls enabled, validation
  decodes escaped text into scratch storage to preserve copy checkpoints.
- **Validate without building.** `cbor::validate_deterministic` checks a CBOR
  item without producing a `Value`; `cbor::borrowed_prefix` and
  `cbor::decode_prefix` work on a prefix of a larger buffer. Slice validation
  checks UTF-8 in place. `cbor::CompoundIndex` retains array and map extents
  for typed navigation without repeated subtree scans.
- **YAML multi-document.** `yaml::read_stream` with `StreamLimits` reads a
  stream under one aggregate account.

## Maximum throughput

- Pass whole `&str` or `&[u8]` inputs and let the scanners run over large
  slices; a per-byte loop in the caller defeats the chunking.
- Prefer the pull `Reader` and `skip_value` when only part of a document
  matters; build a `Value` only for what you keep.
- Use `scan` and `terminals` functions for token boundaries instead of
  `char`-class predicates over `chars()`.
- Reuse a `String` buffer with the escapers' `push_*` forms (for example
  `json_escape::push_string`) across records.

## Minimum memory

- Prefer the streaming `Reader` over `read`/`Value` for large JSON: depth is
  bounded by `max_depth`, and `Reader::stack_storage_bytes` reports its stack
  storage.
- Set `max_values`, `max_string_bytes` and the YAML `max_nodes` so a hostile
  document is refused instead of expanded (an alias bomb is refused before it is
  built).
- Use `cbor::validate_deterministic` when only a verdict is needed.
- The `Admission` hooks let a caller enforce a live-byte ceiling across a read.

## Trade-offs

- The Unicode quick check uses a read-only two-stage table. A combining
  sequence that requires composition can take both the quick check and the
  streaming path.
- Tight `Limits` and admission accounting refuse valid large documents; the
  defaults are generous for depth only on JSON and CBOR, so untrusted input
  needs explicit values.
- The pull `Reader` is lower level than `read`: you track structure yourself in
  exchange for not materializing the tree.
- Exact terminal classes are deliberately not widened to Unicode properties,
  even where a broader test would be shorter; this is a correctness constraint,
  not a tuning knob.

## Measure codec work

Run `cargo bench --locked -p purrdf-lex --bench codec_counts -- --counts` on
Linux with access to `perf` user-mode instruction counters. The benchmark
reports allocation calls, requested bytes, retained bytes and peak working
bytes for a batch. It drops each result inside the window. The shared counter
runner also frees its boxed callback there, so the retained delta includes
that one release. Use `PURRDF_LEX_ROWS` to set the batch size and
`PURRDF_LEX_COUNT_SAMPLES` to set the number of fresh processes per row.

## JSON member names

`MemberNames<N>` keeps the first N borrowed names inline. Escaped names
and overflow share the ordered index. Duplicate detection compares decoded
names across both stores. Use the default zero slots for large or deeply
nested objects where per-frame storage dominates.

## Strict JSON records

`json_record!` decodes every record through `json::record::index`: one pass
over the object fills a slot for each declared member, in declaration order,
so reading a field is a slot lookup and the record holds no list of names.
Field names are constant expressions for that reason. A repeated name is
refused when its field is read, and an undeclared member is refused after
every field, in document order.

The `record_narrow_*` and `record_wide_*` rows of the `codec_counts` bench
compare the index with a scan of the member list per field over 8192 rows. On
an x86_64 Linux host in the release bench profile, a three-field record costs
8192 allocations either way and 7,733,737 instructions indexed against
7,971,305 scanned. A ten-field record costs 16,384 allocations and 122,880
requested bytes indexed against 24,576 allocations and 1,695,744 bytes scanned,
and 22,004,337 instructions against 59,491,072.

The index provides borrowed field slots to the strict reader. A record
with a variant-dependent field set tracks six names inline and admits
overflow storage on demand. A caller-supplied allocation account still sees
all dynamic name storage. The borrowed JSON visitor exposes declared fields,
sequence members and text to a compact writer without cloning a value tree.
It renders a `Digest32` in a 64-byte stack buffer for the duration of the visit.
The `json-record-depth` capacity reports
the number of open borrowed containers.
