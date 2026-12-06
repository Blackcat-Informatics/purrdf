<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# Optimizing `purrdf-shex`

This crate parses ShEx 2.1 (ShExC and ShExJ) and validates a shape map over a frozen
`RdfDataset`. See the [README](README.md) for the contract.

## Automatic

- **Per-call shape precompilation.** Each `validate` call precompiles every reachable shape
  once (`Engine::new`, held behind an `Arc`) and checks the whole shape map against that
  preparation, so the cost is amortized over the map's focus nodes
  (`benches/prepared_validate.rs`).
- **Per-call pattern cache.** On the compatibility path (`validate`, `validate_with`), a
  `PATTERN` facet is compiled once per call and shared by every value node; a pattern that
  fails to compile memoizes its failure reason, which is cloned per node instead of
  recompiling (`benches/pattern_validate.rs`). A selected XPath law uses the one-program
  native cache described below instead.
- **Interned validation.** Matching runs in interned `TermId` space over the frozen dataset.
- **Iterative structure checks.** Negation stratification uses the workspace's iterative
  Tarjan SCC (`purrdf_core::graph::tarjan_scc`).

## Opt-in

- `XPathValidator::new(&schema)` keeps pattern state across fixed-map validations. Each
  `validate(&mut self, data, map, options, profile, limits)` call names its XPath `Profile`
  and `Limits`; the product retains at most one successful native program, never a finding or
  a failed compilation. A request for any other pattern, flags or profile compiles afresh and
  replaces it, so a schema with several distinct patterns recompiles whenever value nodes
  switch between them (`purrdf_core`'s `xpath::PatternCache`).
- `validate_with` and `ValidationOptions` select policy: `with_matcher_limits(MatcherLimits::new(n))`
  (default 200,000 states per ambiguous neighbourhood), `with_external_resolver`,
  `with_sem_acts`, `with_extern_start_acts`.
- `validate_with_xpath` and `validate_shape_map_with_xpath` select a native XPath law
  explicitly for one call.

```rust,ignore
use purrdf_shex::{ValidationOptions, MatcherLimits, validate_with};

let options = ValidationOptions::default().with_matcher_limits(MatcherLimits::new(1_000_000));
let result = validate_with(&schema, &data, &map, &options)?;
```

## Maximum throughput

- Put many focus nodes in one shape map and one `validate` call. The precompile and the
  pattern cache are per call, so one call per node repays both for every node.
- Share patterns across value nodes; a distinct pattern per node is a cache miss each time
  (the `distinct_patterns` control in `benches/pattern_validate.rs`).
- Reuse an `XPathValidator` across repeated fixed-map validations over the same schema; the
  reuse pays off for a schema with one `PATTERN`, since only one program is kept.
- Call `check_structure` once per schema, not per validation.
- Parse a schema once (`parse_shexc` or `parse_shexj`) and pass `&Schema`.

## Minimum memory

- The validator holds the whole `ResultShapeMap` and has no streaming result; split a very
  large shape map into several calls to bound the result size, at the price of repeating the
  precompile per call.
- `XPathValidator` retains at most one compiled pattern program.
- A lower `MatcherLimits` caps the states explored per ambiguous neighbourhood; exhaustion is
  `ValidationError::MatcherWork`, and the whole result map is discarded.

## Trade-offs

- Splitting maps saves result memory and loses amortization; one large map is the opposite.
- A larger matcher limit admits harder neighbourhoods and costs more work; a smaller limit
  turns them into refusals, not conformance verdicts.
- The crate documents no parallel validation.
