<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# Optimizing `purrdf-hnsw`

This crate builds a deterministic HNSW approximate nearest-neighbour index over a
`VectorMatrix`. See the [README](README.md) for the determinism and approximation contracts
and the measured recall and build-cost tables.

## Automatic

- **Round-structured parallel build.** Batches start at one row and double up to 2048; each
  round proposes against a frozen snapshot on the `purrdf-par` pool and the proposals merge canonically. The
  index is identical at any worker count, so parallelism is free of reproducibility cost. The
  schedule is part of artifact identity and is not a caller parameter.
- **Diverse neighbour selection.** The relative-neighbourhood condition keeps edges useful for
  navigation instead of keeping the nearest `M`.
- **Kernel dispatch.** Distances come from the exact kNN path's kernels
  (`purrdf_sparql_eval::knn::{Kernel, Ranked}`); the default `Exact` arithmetic gives the same
  bits on every target and dispatch path.
- **Reused search scratch.** `search_batch` maps queries on the pool with order preserved;
  each worker reuses its visited scratch, and each query gets its own distance memo.
- **Distance memo per query.** A search memoizes distances by candidate row.
- **Native determinism tests.** The two controls for the default image share
  one digest per test process. Each still reports and checks the pinned value
  when run alone. Serial insertion and each explicit worker pool build their
  own graphs.

## Opt-in

- **Reassociated arithmetic.** `build::<Reassociated>(matrix, &metric, params)` builds
  `HnswIndex<Reassociated>`, whose distances may reassociate sums and contract to fused
  multiply-add along the widest dispatch path the build resolves. It is a separate type,
  bound to its build shape and path; an image is refused on another path or build shape
  (`HnswError::ArithmeticPathUnavailable`, `HnswError::ArithmeticBuildMismatch`). The README
  states that near-tied candidates may link or rank differently from the exact index and that
  its recall is graded against the exact oracle.
- **Batch search.** `HnswIndex::search_batch(&query_rows, k)`.
- **Admitted search.** `search_rows_work_admitted(query_row, k, &WorkspaceCapability)` uses
  query-owned storage charged to the workspace instead of pooled resident scratch.
- **Work counting.** `search_rows_work` and `search_vector_work` return the number of distance
  evaluations beside the answer.
- **Persisted images.** `canonical_image()` and `HnswIndex::decode(matrix, bytes)` restore a
  graph without rebuilding; `guard::verify_rebuild(&guard, &matrix, &params)` rebuilds from
  the source matrix and answers whether a guarded payload matches.

```rust,ignore
use purrdf_hnsw::{build, Params, VectorMatrix};
use purrdf_core::DistanceMetric;
use purrdf_core::distance::Reassociated;

let params = Params::new(16, 32, 200, 64)?; // M, M0, ef_construction, ef_search
let index = build::<Reassociated>(matrix, &DistanceMetric::SquaredEuclidean, params)?;
let answers = index.search_batch(&query_rows, 10)?;
```

## Maximum throughput

- Search many queries together with `search_batch` instead of looping over `search_rows`.
- Persist `canonical_image()` and `decode` it at start-up; building is the dominant cost. The
  README's single-host samples at 4,096 dimensions: 5,000 rows 2.7 s, 50,000 rows 135.2 s,
  200,000 rows 501.2 s; wall-clock samples, not thresholds. The 1,000,000-row point is not
  measured. Re-measure them with `cargo bench -p purrdf --bench hnsw_build` and
  `cargo bench -p purrdf --bench hnsw_recall`; the harnesses live in the `purrdf` crate.
- Choose `ef_search` for the recall you need: at 50,000 rows by 4,096 dimensions, `k = 10`,
  an embedding-like corpus visited 362 rows per query at `ef = 16` (recall@10 0.9344) and
  1,093 (2.2%) at `ef = 128` (0.9984). Recall is a function of the corpus: the uniform control
  gave 0.5656 at `ef = 128`.
- `M`, `M0`, `ef_construction` and `ef_search` are index identity with no defaults and no
  query-time override; to change `ef_search` build a new index.
- Consider `Reassociated` when exact bit-for-bit distances across platforms are not needed.
  The README does not give a speed figure for it, so measure on your target.
- `search_rows_work` reports distance evaluations, the hardware-independent cost.

## Minimum memory

- The index owns its `VectorMatrix`, which dominates: the README reports about 30.5 GiB
  resident for the matrix alone at 1,000,000 rows by 4,096 dimensions, and a payload image of
  26.8 MiB at 50,000 rows and 107.2 MiB at 200,000 rows.
- Use `search_rows_work_admitted` to charge query buffers to a workspace and release them with
  the grants.
- Smaller `M` and `M0` give a smaller graph and image; this also changes recall and identity.
  This relation is general HNSW behavior, not a figure from this crate's docs.
- Build with fewer pool workers only to lower concurrent working memory; the result is
  unchanged.

## Trade-offs

- Higher `ef_construction` and `M` raise build cost and image size for better recall.
- Persisting an image saves rebuild time but binds the image to its matrix, parameters and (for
  `Reassociated`) dispatch path and build shape.
- Results are an offer of candidates, not a proof of absence; the exact kNN path stays the
  oracle.
- On `wasm32` the rounds run in order on the calling thread, so the build is slower but not different.
- The parallel phases run on the calling `purrdf-par` pool; see [choosing the thread count and pool](../../docs/HOW_TO_OPTIMIZE.md#choosing-the-thread-count-and-pool).
