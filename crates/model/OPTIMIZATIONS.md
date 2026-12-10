# Optimizations: purrdf-model

## Current contract

- `Decode::decode` borrows from its input for `'de` and returns the number of
  bytes the value occupies. A decoder that needs no ownership allocates nothing
  for the values it returns.
- `Sink::write_all_bytes` loops over short writes and retries interruptions
  without allocating. It refuses a sink that reports more bytes than offered
  with `InvalidData` rather than indexing past the slice.
- `ModelError` renders its path once at construction, so structured inspection
  borrows that text. The one allocation is paid when an error is built.
- `ModelPath` is a `Vec` of segments. Each `field`, `index` or `key` call copies
  the existing segments into a new path, so an encoder that descends a nested
  model allocates once per level. The current signatures take `&ModelPath`, and
  no in-place extension exists yet.

## Trade-offs

- Nested encoding allocates one path per level. The cost is measured by the
  encode bench named below; until that bench exists, the cost is stated, not
  quantified.
- The crate makes no throughput claim. A throughput claim requires the encode
  and decode benches against a handwritten PurRDF baseline and an isolated Serde
  baseline, with host and build conditions recorded.
