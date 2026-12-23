<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# Optimizing `purrdf-yaml`

Tuning guidance for the YAML 1.2.2 source carrier. The contract is in the
[README](README.md) and [SPEC.md](SPEC.md).

## Automatic

- **One syntax arena.** `analyze` owns the existing lexer `SyntaxStream`; it
  builds no second syntax tree.
- **Borrowed source.** `SourceDocument { id, bytes }` is borrowed and the
  `Document<'a>` refers to it.
- **Shared cover law.** The byte partition (`Document::cover_spans`) is checked
  and reconstructed by the shared core cover code, with no private coverage
  checker in this crate.
- **No semantic processing.** Analysis does not run core scalar construction,
  YAML-LD processing or JSON-LD expansion; complex keys, tags and merge keys
  stay presentation metadata.
- **Reconstruction without serialization.** `decode_stream` compares the
  expected native RDF dataset to the selected graph by borrowed term lookups and
  admitted indexes; it does not serialize the expected dataset.

## Opt-in

| Need | Call |
|---|---|
| Presentation model only | `analyze(SourceDocument { id, bytes }, &profile)`; use `syntax()`, `cover_spans()`, `source_digest()` |
| Build RDF | `project(&document, &profile)` or `encode(source, &profile)` (returns an `RdfDataset` by value) |
| Per-phase limits | `Profile::new(..)` with `Bounds { syntax, max_cover_spans, max_partition_bytes, max_statements, max_payload_bytes, max_projection_bytes, max_decode_bytes }`; `Bounds::standard()` for the shipped values |
| Verified read-back | `decode_stream(..)` with the expected carrier root and profile |

```rust,ignore
use purrdf_yaml::{Bounds, Profile, SourceDocument, analyze};

let mut bounds = Bounds::standard();
bounds.max_partition_bytes = 8 << 20;   // each field is its own phase account
// pass `bounds` to Profile::new together with a name, version and Vocabulary.
```

Every ceiling is part of profile identity. Zero is a legitimate refusal policy.

## Maximum throughput

- **Analyze once, project once.** `project` takes the `Document`; `encode`
  repeats the analysis.
- **Stay at `analyze` when you need only syntax and the byte partition.**
  Projection is the phase that builds RDF, and its storage is accounted
  separately (`max_projection_bytes`).
- **Share one `Profile`.**
- **Parallelism.** None in the crate; schedule documents yourself.
- Input control for the YAML-LD route is documented in
  [YAML input options](../../docs/YAML_INPUT_OPTIONS.md); that route belongs to
  `purrdf_validate::rdf_input`, not to this carrier.

## Minimum memory

- **Set phase accounts to what you will admit.** The accounts are additive:
  `syntax` (whole source, occurrences, decoded text, parser state), then
  `max_partition_bytes`, `max_projection_bytes` and `max_decode_bytes`. They are
  not one combined allocation claim, so budget their sum for a full
  analyze, project and decode cycle.
- **Cap statements and payload.** `max_statements` and `max_payload_bytes`
  bound the metadata graph.
- **Drop the dataset** after use; the `Document` alone is the smaller artifact.
- **No streaming interface.** The whole source is one slice.

## Trade-offs

- A lossless carrier (comments, markers, line endings, spans, aliases, anchors)
  needs more memory than a value-only parse; the benefit is exact byte
  reconstruction.
- The standard bounds are large (128 MiB lexer storage, 512 MiB projection, 256
  MiB decode); lower them for untrusted input, at the cost of refusing big
  valid documents.
- Presentation changes alter the carrier identity but not the YAML-LD semantic
  dataset, so equal meaning does not mean equal identity.
- `decode_stream` reparses and compares the complete selected metadata, so use
  it only where the proof is needed.

The repository holds no recorded timings for this crate, and it has no bench
target.

## Typed source edits

`Document::edit` resolves changes against the original YAML occurrences.
An empty batch lends the original text. Extending a compact pair in a flow
sequence adds two insertions around the original pair. Its value remains
available for a simultaneous edit. A changed batch checks for overlap
before streaming replacements and untouched runs into one bounded buffer. The revised source is
analyzed under the same profile and decoded into the requested type before
it is returned. Use fresh encoding when presentation does not matter.
