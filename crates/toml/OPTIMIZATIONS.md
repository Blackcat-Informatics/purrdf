<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# Optimizing `purrdf-toml`

Tuning guidance for the lossless TOML 1.1.0 codec. The contract is in the
[README](README.md) and [SPEC.md](SPEC.md).

## Automatic

- **Borrowed source.** `analyze` borrows the caller's bytes. The `Document`
  keeps a flat arena of typed nodes with source spans, so no per-node copy of
  the source is made.
- **Heap frames, not recursion.** Containers are parsed with heap frames and
  stored in a flat arena, so nested input and model destruction use no native
  call-stack frame per level.
- **Admission before work.** The source size is checked against the profile
  before parsing; node, depth and retained-model bounds are enforced during it,
  with byte, line and column locations in each refusal.
- **Writer admission matches the reader.** The typed writer sums the same
  retained-model charges the parser applies (`cost.rs`) and measures the
  document into a discarding sink before writing, so a document that the same
  `Bounds` would refuse to read, or that exceeds the output limit, writes no
  byte. The measuring pass doubles the emit walk, not the model storage.
- **One piece per escape.** A `\uXXXX` control escape reaches the sink as one
  six-byte piece, so a counting or bounded sink does one admission per escape.
- **Deterministic identity.** The document IRI is derived from source and
  profile; nothing reads the clock or randomness.

- **Typed keys.** The writer borrows declared record names that match
  the emitted key. Dynamic keys occupy admitted storage until the tree
  is released. Both forms count toward the reader's model budget.

## Opt-in

| Need | Call |
|---|---|
| Structure only | `analyze(SourceDocument { id, bytes }, &profile)`; read `nodes()`, `statements()`, `keys()`, `structure()` |
| Build RDF | `project(&document, &profile)`, or `encode` for analysis plus projection |
| Resource bounds | `Profile::new(name, version, vocabulary, Bounds { .. })`; `Bounds::standard()` is 16 MiB input, 1,048,576 nodes, depth 256, 256 MiB retained model |
| Verified read-back | `decode_document(&dataset, document.id(), &profile)` |
| Typed configuration | Pass `typed::Toml` to `purrdf_model::decode` or `purrdf_model::encode` |

```rust,ignore
use purrdf_toml::{Bounds, Profile, SourceDocument, Vocabulary, analyze};

let profile = Profile::new(
    "my-profile", 1, Vocabulary::standard()?,
    Bounds { max_source_bytes: 1 << 20, max_nodes: 50_000, max_depth: 32,
             max_model_bytes: 32 << 20 },
)?;
let model = analyze(SourceDocument { id: "https://example.org/a.toml", bytes }, &profile)?;
```

Bounds are part of profile identity.

## Maximum throughput

- **Analyze once.** Pass the same `Document` to `project`; calling `encode`
  after `analyze` parses the bytes twice.
- **Stay in the typed model when RDF is not needed.** `Document::nodes()`
  gives typed values, parents, ordinals, spans, decoded keys and paths without
  building a dataset.
- **Share one `Profile`.** Its identity is computed at construction.
- **Cap the model** with `max_nodes` and `max_depth` to stop pathological input
  early; refusal occurs during parsing.
- **Parallelism.** The crate does no threading; schedule documents yourself.

## Minimum memory

- **`max_model_bytes`** bounds retained model, path, key and scalar work;
  lower it for untrusted input. `max_source_bytes` rejects an oversized source
  before parsing.
- **Drop the dataset** after use; keep only the `Document` if the typed model
  suffices.
- **No streaming interface.** The whole source is one slice, and the model
  holds every node.
- **Key lookup.** The parser checks uniqueness and inserts a new table
  member in one tree lookup. The index retains one admitted key copy.
- **Typed encoding.** A flat value arena holds the model before keys are
  sorted and table headers are placed. The emitter writes into the caller's
  sink without keeping a second copy of the full TOML document.

## Trade-offs

- Losslessness (spans, key occurrences, declaration statements, distinct table
  origins) costs more memory than a values-only parse. Application schemas and
  unknown-field policy are left to the caller.
- Tight bounds protect memory and refuse large valid files; the bounds are in the
  identity, so different bounds give different document IRIs.
- `decode_document` reparses the reconstructed bytes and verifies the whole
  projected graph, so use it only where the proof is needed.

The repository holds no recorded TOML timings; there is no bench target in this
crate.

## Typed source edits

`Document::edit` resolves changes against the original TOML occurrences.
An empty batch lends the original text. A changed batch checks for overlap
before streaming replacements and untouched runs into one bounded buffer. The revised source is
analyzed under the same profile and decoded into the requested type before
it is returned. Use fresh encoding when presentation does not matter.
