<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# Optimizing `purrdf-geo`

`purrdf-geo` is a compatibility facade. It re-exports `purrdf-geo-kernel` (`pub use
purrdf_geo_kernel::*`) and the evaluator's `functions` and `relation` modules from
`purrdf-sparql-eval`. It holds no geometry code of its own, so its performance is that of those
crates. See the [README](README.md).

## Automatic

Everything automatic lives in the kernel: exact rational coordinates and integer cell
arithmetic, with backends that must return identical bytes on native, portable wasm and SIMD
wasm. See the [kernel notes](../geo-kernel/OPTIMIZATIONS.md). The GeoSPARQL scalar functions run
inside the SPARQL evaluator and share its row loop (see the
[evaluator notes](../sparql-eval/OPTIMIZATIONS.md)).

## Opt-in

This crate has no opt-ins of its own. Reach the kernel's batch and prepared entry points
(`assign_batch`, `PreparedGeodesic`, `MetricContext::prepare_arithmetic`, `PointCellIndex`,
`GeoIndex`) through the facade paths or directly from `purrdf-geo-kernel`.

## Maximum throughput

- Each row that reaches a `geof:` call parses its geometry literal into exact rationals first.
  That ingest cost is paid per row regardless of the predicate; `benches/relate.rs` sweeps
  coordinate precision because the exact core is linear in operand limb count.
- A relate is quadratic in segment count in the noder, so ring size dominates: two 8-vertex
  boxes and two 256-vertex rings are different workloads in `benches/relate.rs`. Simplify
  rings or filter candidates by index or bounding test before an exact predicate.
- Fewer fraction digits in coordinates make ingest and arithmetic cheaper.
- GeoJSON reading goes through the shared JSON reader and builds the exact geometry model from
  its events (`benches/geojson_parse.rs`); parse a large `MultiPolygon` once and keep the value.

## Minimum memory

- Geometry values hold exact rationals, so large coordinate precision costs memory as well as
  time. Keep literals at the precision the data supports.
- Use the kernel's `ExecutionLimits` and caller-buffer entry points to bound workspace.

## Trade-offs

Exactness is not optional here: answers are exact or certified, and a resource or precision
limit refuses with a typed error instead of returning a false predicate. Speed comes from
reusing parsed and prepared values, not from relaxing the law.
