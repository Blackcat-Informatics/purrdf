<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# Optimizing `purrdf-geo-kernel`

This crate is the shared geometry engine: exact rational coordinates, WKT and GeoJSON codecs,
topology, geodesy, coordinate operations, cell grids and covers, and spatial indexes. See the
[README](README.md). Answers are exact or certified, so optimization here means reusing prepared
state and batching, never loosening the law.

## Automatic

- **Prepared SPARQL queries.** The shared `STANDARD_PROFILE` retains one query
  identity for all executions. This avoids hashing the same geographic laws
  for every SHACL focus node. Custom profiles still supply their own bindings
  and policy. Budgeted identity requests still charge for the full configuration.

- **Exact arithmetic.** Decimal coordinates parse to exact rationals; planar orientation,
  intersection, winding and DE-9IM decisions use integer and rational arithmetic. There is no
  fast-but-approximate mode to select.
- **Dispatch without answer change.** `make geo-determinism` runs the frozen planar, geodesy,
  operation, buffer, cover and index controls on native, portable wasm and SIMD wasm, and
  replays every available endpoint-product backend, so a faster backend must return the same
  bytes.
- **Integer cell hierarchy.** Grid assignment is integer arithmetic after the profile is prepared
  once per batch (`assign_batch` documents this).
- **Checked admission.** Resource use is admitted against `ExecutionLimits` before work; limits
  refuse rather than truncate, and an `ExecutionPolicy` never changes a completed output law.

## Opt-in

- **Caller-buffer batches.** `CubeHilbertQ62V1::assign_batch(&points, level, &mut output)`
  fills an equally sized slice (shape validated before any write).
  `PreparedGeodesic::distance_batch_borrowed`, `inverse_batch_borrowed` and `direct_batch_borrowed`
  take borrowed coordinate pairs and a caller output slice, avoiding a coordinate
  copy and a result `Vec`.
- **Prepared geodesics.** `PreparedGeodesic::prepare(reference, &mut context)` computes
  coefficients once; `prepare_point` plus `distance_from_prepared` reuse a fixed endpoint.
- **Reusable context.** `MetricContext::new(reference, policy)` with
  `prepare_arithmetic()` prepares immutable arithmetic once before a worker batch and returns a
  shareable handle.
- **Prepared geometry.** `PreparedGeometry` is an immutable inventory shared by metrics,
  topology and covers.
- **Spatial indexes.** `cells::PointCellIndex::new(..)` with `search_physical` and
  `search_reported`; `index::GeoIndex::from_dataset(..)` builds an index over a dataset.
- **Limits.** `ExecutionLimits::GEOMETRY` (131,072 output elements, 262,144 work items,
  64 MiB workspace, 128 iterations, 64 subdivision levels, 512 precision bits, 768 scratch
  destinations) is the fixed default; `ExecutionLimits::UNBOUNDED` removes ceilings.

```rust,ignore
use purrdf_geo_kernel::cells::{CellId, CubeHilbertQ62V1, NativeGridProfile};

let grid = CubeHilbertQ62V1::new(NativeGridProfile::Wgs84);
let mut cells = vec![CellId::root(grid.profile_id(), 0)?; points.len()];
grid.assign_batch(&points, 30, &mut cells)?;
```

## Maximum throughput

- Assign cells and compute geodesic distances in batches, with one reused output buffer sized
  to the batch (`benches/cells.rs` and `benches/geodesic.rs` sweep 1, 4, 16, 256 and 4,096).
- Prepare once: coefficients (`PreparedGeodesic::prepare`), arithmetic (`prepare_arithmetic`)
  and endpoint (`prepare_point`) are measured as separate costs in `benches/geodesic.rs`.
- Reuse one `MetricContext` per worker thread; a prepared arithmetic handle is shareable.
- Choose the coarsest cover level that meets the need; `level_for_max_edge_length` finds the
  level for a target edge length, and covers report complete resource and level receipts
  (`benches/covers.rs`).
- Use an index to prune pairs before running an exact predicate.
- Low-precision input is cheaper: the exact core is linear in rational limb count, so shorter
  decimal coordinates cost less, and ring size matters because the noder is quadratic in
  segment count (stated in the `purrdf-geo` bench, which also sweeps both).

## Minimum memory

- Use the caller-buffer entry points so output storage is one slice you control.
- Set `max_workspace_bytes` and `max_output_elements` in an `ExecutionPolicy` and read
  `retained_workspace_bytes()` on prepared values and index matches.
- `new_metered` / `*_metered` variants charge work to an observer and refuse on exhaustion.
- A point index retains its entries for the build; search the narrowest level that answers.

## Trade-offs

- Exactness trades time for determinism; shorter coordinates and smaller rings narrow the gap.
- Prepared state and indexes trade memory for per-call cost.
- Tight limits turn costly operations into typed refusals, never a false predicate result.
