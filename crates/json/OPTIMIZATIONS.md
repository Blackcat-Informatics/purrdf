<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# Optimizing `purrdf-json`

Tuning guidance for the ordered JSON codec. The contract is in the
[README](README.md) and [SPEC.md](SPEC.md); measured results with their command
lines are in [MEASUREMENTS.md](MEASUREMENTS.md).

## Automatic

- **Borrowed source.** `analyze` borrows the caller's bytes and returns a
  `Document` that records value occurrences and structure runs as ranges. It
  does not copy source spans.
- **Single forward scan.** Parsing advances through the source once; there is no
  repeated character count from the start. Stored RFC 6901 pointer cost is the
  aggregate pointer length, bounded by the profile.
- **Raw lexical scalars.** Numbers never pass through a float or bounded
  integer, and strings are kept as raw lexical spans (`"\u0061"` and `"a"`
  stay different), so no unescaping or numeric conversion work happens.
- **Bounded nesting.** `Bounds::max_depth` (at most 128) caps container depth.
- **Deterministic output.** Content digests and document identity are fixed by
  source bytes and profile.

## Opt-in

| Need | Call |
|---|---|
| Validate and index only | `analyze(SourceDocument { id, bytes }, &profile)` and stop (no RDF is built) |
| Build RDF | `project(&document, &profile)`, or `encode(source, &profile)` for both steps |
| Bound memory and input | `Profile::new(name, version, vocabulary, Bounds { .. })`; `Bounds::standard()` is 16 MiB source, 1,048,576 values, depth 128, 64 MiB pointer text |
| Verified read-back | `decode_document(&dataset, document.id(), &profile)` |

```rust,ignore
use purrdf_json::{Bounds, Profile, SourceDocument, Vocabulary, analyze};

let profile = Profile::new(
    "my-profile", 1, Vocabulary::standard()?,
    Bounds { max_source_bytes: 1 << 20, max_values: 100_000, max_depth: 32,
             max_pointer_bytes: 8 << 20 },
)?;
let document = analyze(SourceDocument { id: "https://example.org/a.json", bytes }, &profile)?;
```

Bounds are part of the profile identity: changing one changes the profile and
document identities.

## Maximum throughput

- **Stop at `analyze` when you only need structure.** The recorded allocation
  probe on a 1,000-row, 140,799-byte input shows analyze at 12,040 allocations
  and 2,818,592 requested bytes, against 244,164 allocations and 47,602,291
  requested bytes for project (dev profile, as written in MEASUREMENTS.md).
- **Analyze once, project once.** `project` takes the existing `Document`; do
  not call `encode` after `analyze` on the same bytes, which parses again.
- **Reuse one `Profile`.** It is validated and hashed at construction; build it
  once and share it.
- **Expect RDF size to follow value count.** The recorded fixture projects
  12,002 value occurrences to 160,030 statements, and `max_values` caps a document
  at 1,048,576 occurrences.
- **Serialize with an explicit base.** Pass `Some(document.id())` as the base to
  `purrdf_rdf::serialize_dataset_to_format` for Turtle: MEASUREMENTS.md records the
  real-file corpus at 562,875,820 bytes with a base against
  1,753,595,985 with absolute IRIs.
- **Parallelism.** The crate does no threading; analyses of different documents
  share no state through the API, so a caller may schedule them itself.

## Minimum memory

- **`analyze` retains about 1.5 MB per 140 KB source** in the recorded fixture
  (1,507,529 retained bytes for 140,799 source bytes), roughly ten times the
  source for that dense small-value input; project's peak working set was
  14,843,936 bytes and decode's 16,100,758 on the same input.
- **Cap the work up front.** Set `max_source_bytes`, `max_values`,
  `max_depth` and `max_pointer_bytes` to what you will accept; `analyze` refuses
  an oversized source before parsing, and refusals are typed (`JsonError::Limit`).
- **Drop the dataset after use.** `project` and `encode` return an
  `Arc<RdfDataset>`; the dataset is the large artifact. Keep only the `Document`
  if you need structure.
- **No streaming interface.** The source must be a complete slice.

## Trade-offs

- A lossless raw-lexical model keeps every byte spelling queryable and
  reconstructable, at the cost of a larger graph than a value-only mapping
  (86.51 times source size as absolute Turtle in the recorded corpus, 27.77
  times with an explicit base).
- Tight bounds protect memory and refuse valid-but-large documents; loose
  bounds do the opposite. Both are part of identity, so documents processed under
  different bounds have different identities.
- `decode_document` re-parses the reconstructed bytes and checks every
  structural assertion, so verified read-back is far dearer than analysis: in
  the recorded 367-file run, decode took 5,886,341 microseconds against 130,284
  for analysis. Decode only when you need the proof.

Numbers above are from MEASUREMENTS.md: an x86-64 Linux host, the optimized
`dev` profile with debug assertions, on a shared host, and are observations, not
guarantees. The allocation figures come from
`cargo bench -p purrdf-json --bench ordered_json_alloc --profile dev` and the
corpus figures from `cargo bench -p purrdf-json --bench ordered_json_corpus
--profile dev -- /path/to/corpus`; run the latter on your own files to measure
your input. `--bench ordered_json` reports latency only.

## Typed source edits

`Document::edit` resolves changes against the original JSON occurrences.
An empty batch lends the original text. A changed batch checks for overlap
before streaming replacements and untouched runs into one bounded buffer. The revised source is
analyzed under the same profile and decoded into the requested type before
it is returned. Use fresh encoding when presentation does not matter.
