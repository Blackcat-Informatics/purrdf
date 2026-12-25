<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# Optimizing `purrdf-mime`

Tuning guidance for the lossless MIME codec. This crate has no README; the
contract is in [SPEC.md](SPEC.md).

## Automatic

- **Transfer refusals.** A failed decode stores the decoder's native
  cause inline. Validation and digest computation borrow the unfolded field
  used by the RDF projection. An attachment refusal reads the unsupported
  token from that field and takes a fallible copy so it can outlive the
  document. If the field is malformed, the refusal keeps its full value.

- **Borrowed original octets.** `analyze` works over the caller's bytes. Headers,
  parts and structures are ranges into the source; `Header::raw` returns a
  source slice, and `Header::unfolded` copies only on request.
- **Iterative parsing.** Part depth uses flat work queues and indices, so it is
  independent of native stack size, and there are no compiled depth, count or
  size ceilings.
- **Analyze once, reuse.** Repeated part access and projection use the analyzed
  `Document` rather than parsing the source again (an allocation-counting test
  covers this).
- **Digest without retaining payloads.** Projection computes each attachment's
  content digest by visiting decoded bytes through a hasher, not by keeping the
  decoded payload.
- **Canonical span decoding.** `decode_document` checks each verbatim span
  with `purrdf_hash::hex::decode_canonical`. It rejects uppercase digits
  before allocating decoded bytes and avoids a second hex string for
  spelling comparison.
- **Malformed input is retained, not repaired.** Invalid syntax becomes typed
  `Problem` occurrences; nothing is rewritten or charset-guessed.

## Opt-in

| Need | Call |
|---|---|
| Structure only | `analyze(SourceDocument { id, bytes }, &profile)`; read `parts()`, `headers()`, `structures()`, `problems()` |
| RDF | `project(&document, &profile)` |
| One attachment's bytes | `Document::decoded_attachment(part)` (decodes on demand and returns bytes plus digest) |
| One part's original octets | `Document::part_cover(part)` |
| Resource ceilings | `Profile::new(name, vocabulary, Limits { source_bytes, headers, parts, depth, line_bytes })` with `Some(max)` per resource; `Limits::unbounded()` is memory-only admission |
| Verified read-back | `decode_document(&dataset, document, &profile)` |

```rust,ignore
use purrdf_mime::{Limits, Profile, SourceDocument, Vocabulary, analyze};

let limits = Limits { source_bytes: Some(32 << 20), headers: Some(10_000),
    parts: Some(1_000), depth: Some(16), line_bytes: Some(1 << 20) };
let profile = Profile::new("mail", Vocabulary::under("https://example.org/mime#")?, limits)?;
let doc = analyze(SourceDocument { id: "https://example.org/m1", bytes }, &profile)?;
```

Limits are part of the profile identity.

## Maximum throughput

- **Analyze once and keep the `Document`.** Pass it to `project` and
  `decoded_attachment` instead of re-analyzing.
- **Project only when you need RDF.** Header, part and structure inspection
  needs only `analyze`.
- **Decode only the attachments you use.** `decoded_attachment` decodes a single
  part; it is not run for every part by `analyze`.
- **One `Profile` for many messages.** Its identity is computed once at
  construction.
- **Parallelism.** None in the crate; messages are independent inputs.

## Minimum memory

- **Set every `Limits` field for untrusted mail.** The defaults of `unbounded`
  leave memory as the only limit.
- **Prefer `part_cover` and `Header::raw`** (source slices) to
  `Header::unfolded` and `decoded_attachment`, which allocate.
- **Drop the dataset** after use.
- **No streaming interface.** The message is one slice, and the model holds
  every header and part occurrence.

## Trade-offs

- Lossless retention (every header segment, parameter, duplicate and problem)
  costs memory proportional to message structure, in exchange for exact source
  reconstruction.
- Tight limits refuse large valid messages; they enter the profile identity, so
  results under different limits differ in identity.
- `decode_document` reparses and compares every asserted occurrence and metadata
  fact; use it only where the proof is needed.

Run `cargo run --locked --release -p purrdf-mime --example decode_alloc` to measure
the allocations, requested bytes, retained bytes and peak working bytes of
verified read-back. Both messages have three spans. Their binary bodies
contain one byte and 64 KiB respectively. The measurement excludes creation
of the input graph.
