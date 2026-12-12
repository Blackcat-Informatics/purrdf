<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# Optimizing `purrdf-slice`

This crate discovers slices from `manifest.ttl` files, inventories their artifacts with
content digests, analyzes term ownership and dependencies, and computes cache keys for
incremental pipelines. See the [README](README.md). It is I/O-bound tooling, not a hot-path
engine, and has no tuning options.

## Automatic

- **Prefix declarations.** The prefix lint shares one compiled
  `purrdf-regex` pattern across files. Its capture iterator reuses search
  scratch within each file.

- **Content-addressed artifacts.** Each artifact record carries a deterministic digest, so
  changed and unchanged inputs are told apart without comparing bytes.
- **Fixed-key maps.** Ownership analysis keeps its per-artifact facts in `FastMap`, never a
  randomly seeded map, so reports are deterministic.
- **Sorted traversal.** Artifacts iterate in sorted logical-path order, so the first physical
  origin recorded for a term is stable.
- **One-pass ownership analysis.** `OwnershipAnalyzer::analyze` parses each ownership-bearing
  artifact once and reuses its extracted facts for both the ownership table and the dependency
  graph; `benches/ownership.rs` profiles this over a dense fixture (24 slices of 24 terms) and
  is report-only.
- **Path-independent keys.** Cache keys hash IRIs, content digests and version strings, never
  directory names or runtime interner ids, so moving a slice's directory does not invalidate
  its keys.

## Opt-in

- **Incremental cache keys.** `source_unit_key`, `link_unit_key` and `product_unit_key` take a
  `Phase` and a `ToolchainContext`. `Phase::Reason` hashes the semantic digest and excludes raw
  bytes, so a comment-only edit that leaves the canonical RDF unchanged keeps the same key;
  `Phase::Shacl` is semantic too. `Phase::Parse`, `Phase::Syntax` and `Phase::Bundle` are
  byte-sensitive. `Reason`, `Shacl` and `Bundle` also fold the upstream dependency closure,
  so a dependency change invalidates even a `source_unit_key`.
- **Link units.** `link_units(&catalog, &edges)` collapses dependency cycles into one
  `LinkUnit` so a cycle reasons once as a union; `dependency_closure` and `product_unit` build
  closed units.
- **Parser options.** `OwnershipAnalyzer::with_parser_options(ParserOptions)` configures the
  property-function seam so relation predicates are not walked into the dependency graph.

```rust,ignore
use purrdf_slice::{OwnershipAnalyzer, Phase, SliceCatalog, SliceVocab, ToolchainContext,
                   source_unit_key};

let mut control = purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None);
let catalog = SliceCatalog::discover(std::path::Path::new("slices"),
    SliceVocab::for_namespace("https://example.org/vocab/"), &mut control)?;
let report = OwnershipAnalyzer::new(&catalog).analyze()?;
let toolchain = ToolchainContext::new("compiler-1", "profile-a");
// `edges` is the dependency edge list taken from `report`.
let key = source_unit_key(Phase::Reason, &catalog, &edges, slice_iri, &toolchain)?;
```

## Maximum throughput

- Run `discover` and `analyze` once per invocation and reuse the `SliceCatalog` and the
  `OwnershipReport`; the analyzer re-reads and re-parses every artifact on each `analyze` call.
- Store the `CacheKey` per slice and skip work when it is unchanged; choose the narrowest
  phase (`Reason` rather than `Parse`) so edits invisible to a phase do not rebuild it.
- Keep slices small and manifest-described; discovery cost grows with the number of manifests
  and artifacts.
- Use `SliceCatalog::from_slice_dir` to load one slice's `SliceRecord` instead of
  rediscovering the tree. `SliceCatalog::discover` loads slice directories in parallel on
  the `purrdf-par` pool and canonicalizes each RDF artifact under the caller's `CanonicalizationControl`;
  `SliceInventory::discover` selects the same physical inputs without canonicalizing them.

## Minimum memory

- `analyze` holds the parsed facts of every ownership-bearing artifact until the report is
  built; the crate has no streaming mode, so peak memory follows the repository's total
  ownership-bearing RDF.
- Analyze a subset catalog (built from fewer slices) when only part of the repository matters;
  note that ownership is judged over the catalog you supply.
- `SliceInventory::into_records` hands over the discovered `SliceInput` list by value, so a
  caller can consume it without cloning.

## Trade-offs

- Finer-grained keys (`source_unit_key`) rebuild less but store more keys; SCC and product
  keys fold whole closures and change whenever any member's input does.
- A subset catalog lowers memory but cannot detect cross-slice ownership conflicts outside it.
- The parallel phases run on the calling `purrdf-par` pool; see [choosing the thread count and pool](../../docs/HOW_TO_OPTIMIZE.md#choosing-the-thread-count-and-pool).
