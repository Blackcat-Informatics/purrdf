<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# Optimizing `purrdf-text`

This crate builds an in-memory full-text index over RDF literals and ranks with exact BM25F
fixed-point scores. See the [README](README.md) and the [ranking contract](RANKING.md).

## Automatic

- **Exact integer ranking.** Scores use base-10 fixed point with twelve fractional digits and a
  fixed-iteration integer logarithm; there is no floating point, so there is no faster
  approximate mode and answers match on every target.
- **ASCII bypass.** The analyzer carries ASCII text eight bytes at a time and runs the Unicode
  pipeline for no character of it; Latin text with accents breaks the bypass often, and
  mixed or CJK text runs the pipeline in full (`benches/analysis.rs` measures all four).
- **Bounded heap ranking.** A ranked search with a ceiling routes candidates through a binary
  heap of that size and never sorts the tail; the rows equal the full-sort rows.
- **Membership short-circuit.** `TextSearchRelation` decides, with one binary search per needle
  term over the term dictionary and the document's partition span, whether a bound document
  holds any needle term before it ranks anything (`benches/search.rs`).
- **Narrowed partitions.** `TextIndex::partitions_holding_subject` narrows a bound-subject
  query to the partitions the subject occupies.
- **Incremental update.** `with_delta` analyzes only changed documents; other documents keep
  their token buffers, gram positions and pronunciation codes.
- **Prepared IDFs.** `PreparedCorpus` binds IDFs to the corpus statistics once.

## Opt-in

- **Omit the surface index.** `TextIndexConfig::with_surface_index(false)` builds BM25F only,
  skipping substring and phonetic postings. `TextIndex::surface_index()` then returns `None`.
  Ranked scores and order are unchanged; index fingerprints differ from the default.
- **Graph-free corpus.** `TextIndexConfig::<GraphFree>::for_triples` stores subject/language
  keys without a graph coordinate.
- **Ranking profile.** `TextIndex::from_dataset_with_ranking` builds under an explicit
  `RankingProfile`; `with_ranking_profile` reweights or remaps an existing index from retained
  predicate-level token facts without re-tokenizing. `RankingProfile::with_field_populations()`
  normalizes sparse fields against their carriers.
- **Ceilings.** `score::select(index, needle, &filter, ceiling, partition_rank)` and
  `rank_partition(index, &partition, needle, limit)` take `Option` limits that bound the work,
  not only the output.
- **Delta updates.** `index.with_delta(&next_dataset, &added, &removed)`.

```rust,ignore
use purrdf_text::{TextIndex, TextIndexConfig};

// `predicates`, `graph` and `analyzer` are the caller's configuration.
let config = TextIndexConfig::new(predicates, graph, analyzer)?.with_surface_index(false);
let index = TextIndex::from_dataset(&dataset, &config)?;
```

## Maximum throughput

- Pass a ceiling to `select` or `rank_partition` whenever the caller needs the top rows.
- Restrict the query to one partition (bind the language and, for `GraphLanguage`, the graph)
  so only one corpus is ranked, and bind a rank position when you want one row per partition.
- Build once and update with `with_delta`; retained data is still visited (source collection,
  sorting, hashing and merges), so the update is not sublinear.
- Reweight with `with_ranking_profile` instead of rebuilding when only weights change.
- Query a bound document through the relation path, which checks membership before ranking.
- `benches/surface.rs` compares exact positional substring lookup with exhaustive lookup; use
  the positional path when the surface index is built.

## Minimum memory

- Build with `with_surface_index(false)` when substring and phonetic search are not needed.
- Prefer `GraphFree` for triple corpora; its graph coordinate occupies no storage.
- Apply a ceiling so the ranker holds a `k`-entry heap rather than every scored candidate.
- An index keeps a sorted row directory (digest and subject per selected source row) beside
  itself in memory. `with_delta` consumes the index; to keep an older snapshot, clone it
  first. The clone shares document, lexical, partition, side-index, character and surface
  storage rather than copying it.
- Document ids can change after an update; keep ids with their index generation.

## Trade-offs

- Omitting the surface index saves memory and build time and loses substring and phonetic
  search.
- Exact integer scoring costs more than floating point would and is the price of identical
  order across targets.
- A ceiling limits work only where the ranks it names are all that is needed; a per-partition
  rank is relative to one corpus, never global.
- No parallel build or query is documented in the crate's README.
