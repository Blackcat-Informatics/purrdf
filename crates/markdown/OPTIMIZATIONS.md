<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# Optimizing `purrdf-markdown`

Tuning guidance for the structural Markdown slicer. The contract is in the
[README](README.md) and [SPEC.md](SPEC.md).

## Automatic

- **Stand-off model over borrowed bytes.** `analyze` returns a `Document<'a>`
  whose units, sections and anchors are ranges over the caller's bytes; quote,
  prefix and suffix are borrowed `&str` slices. The document's bytes are never
  touched.
- **One scalar-offset table** per document, so byte and scalar offsets convert
  without rescanning (`byte_to_scalar`, `scalar_to_byte`).
- **Content digest per unit** is computed once during analysis and stored
  (`Unit::digest`).
- **Deterministic output.** Claims are sorted bytewise per node and come in
  document order; the same bytes under the same profile give identical claims on
  every target. No clock, file or float is used.
- **Cover check in every build.** Analysis verifies that the spans it will emit
  decode back to the exact bytes, so a defect is refused at the seam.

## Opt-in

| Need | Call |
|---|---|
| Triples in one call | `slice_markdown(&doc, &profile)` |
| Keep the model, render later or never | `analyze(&doc, &profile)`, then `render(&document)` only if triples are needed |
| Admission limits on parsing | `analyze_with_limits(&doc, &profile, SyntaxLimits { .. })`; `SyntaxLimits::unbounded()` is what `analyze` uses |
| Parse once, project several profiles | `syntax(text, limits)` then `analyze_syntax(id, &syntax, &profile)` |
| Query without a graph | `Document::unit_at`, `covering`, `units_under`, `unmatched_citations`, `malformed_rows` |
| Unit size | `Profile { max_bytes, overlap, .. }`; defaults `DEFAULT_MAX_BYTES` (2048) and `DEFAULT_OVERLAP` (128); `max_bytes` must be at least `MIN_MAX_BYTES` (4) |
| Re-verify a hit | `unit_iri`, `citation_iri`, `verify_unit` |

```rust,ignore
use purrdf_markdown::{Profile, SourceDocument, SyntaxLimits, Vocabulary,
                      analyze_with_limits, syntax, analyze_syntax};

let text = std::str::from_utf8(bytes)?;
let limits = SyntaxLimits { source_bytes: 4 << 20, auxiliary_bytes: 64 << 20,
    work: 500_000_000, containers: 64, nesting: 64, link_part_bytes: 4096 };
let parsed = syntax(text, limits)?;                 // scan once
let doc_a = analyze_syntax("https://example.org/d", &parsed, &profile_a)?;
let doc_b = analyze_syntax("https://example.org/d", &parsed, &profile_b)?;
```

## Maximum throughput

- **Do not call `slice_markdown` and then `analyze`.** `slice_markdown` is
  `analyze` followed by `render`; keep the `Document` and call `render` on it.
- **Skip `render` when you need positions, not triples.** The benchmark
  separates `analyze`, `render` over a kept model, and `slice_markdown` because
  the projection is a pure function of the model.
- **Parse once for several profiles** with `syntax` plus `analyze_syntax`, which
  does not parse again.
- **Choose `max_bytes` for your consumer.** Fewer, larger units mean fewer
  nodes, digests and triples; the split law only acts on units over the bound.
- **Parallelism.** None in the crate; documents are independent and a caller can
  slice them concurrently.

## Minimum memory

- **Keep only the `Document`**, and drop the `Vec<Claim>` after writing it.
- **Bound untrusted input** with `analyze_with_limits`: `source_bytes`,
  `auxiliary_bytes` (live native storage), `work`, `containers`, `nesting` and
  `link_part_bytes`. A refusal publishes no partial syntax.
- **Smaller `max_bytes` multiplies units**, hence triples and digests, and the
  overlap re-includes up to `overlap` bytes per continuation.
- **No streaming interface.** The source is one UTF-8 slice.

## Trade-offs

- The profile is part of the identity. `max_bytes` and `overlap` decide unit
  boundaries, and with the profile name, version and dialect grammar they form
  `Profile::chunking_id`, under which every unit and section IRI is minted;
  changing any of them changes every unit IRI. Tuning the bound is a re-slice
  and a re-embed for consumers.
- A canon base mints IRIs for concordance anchors and validates every anchor
  across the whole table, at some analysis cost.
- Limits protect memory and refuse large documents; `analyze` itself imposes
  none.

`benches/slicer.rs` is a report-only profiling harness over a generated
document; it asserts no timings and the repository holds no recorded figures
for it.
