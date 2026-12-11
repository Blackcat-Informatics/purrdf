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
- **Streaming Unicode.** `unicode::is_nfc` streams the NFC against the input
  rather than building the normalized string.
- **XML egress.** `xml::escape::push_into` validates a value before emitting
  any bytes, and writes its clean runs without an allocation. Values with
  more references than fit in a small stack array rescan only the tail.
- **No `unsafe` in this crate's scanners or readers, and it builds for
  `wasm32-unknown-unknown`.**

## Opt-in

- **Your own byte class.** Build a `ByteClass` from a 256-entry table with
  `ByteClass::from_table` (see the README example) to get the same kernel over a
  writer's own delimiter set; `scan::find_byte` and `find_byte2` cover a single
  run-time needle.
- **Pull reading instead of a tree.** `json::Reader` (`next_event`, `next_key`,
  `next_item`, `skip_value`, `read_value`) lets a caller skip values it does not
  need; `skip_value` returns the byte range skipped.
- **Explicit bounds.** `json::Limits` (`max_depth`, `max_values`,
  `max_string_bytes`, `unique_members`), `yaml::Limits` (`max_depth`,
  `max_nodes`, `max_numeric_work`, `max_numeric_bytes`) and `cbor::Limits`
  (`max_depth`) bound a read. `json::Limits::DEFAULT` leaves values and string
  length unbounded; set them for untrusted input.
- **Admission-controlled reads.** The `*_with_memory` methods on the JSON
  reader (`next_event_with_memory`, `read_value_with_memory`, `skip_value_with_memory`)
  take an `allocation::Memory` over an `allocation::Admission` implementor, which
  can refuse growth; the refusal comes back through the reader's `Error`.
  Escaped strings that may exceed the decoded length limit are measured before
  the reader admits a decoded buffer. The admitted member index does not shift
  existing names on insertion.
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

- Tight `Limits` and admission accounting refuse valid large documents; the
  defaults are generous for depth only on JSON and CBOR, so untrusted input
  needs explicit values.
- The pull `Reader` is lower level than `read`: you track structure yourself in
  exchange for not materializing the tree.
- Exact terminal classes are deliberately not widened to Unicode properties,
  even where a broader test would be shorter; this is a correctness constraint,
  not a tuning knob.
