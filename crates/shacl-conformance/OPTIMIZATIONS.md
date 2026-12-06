<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# Optimizing with `purrdf-shacl-conformance`

`purrdf-shacl-conformance` is unpublished conformance support that reads and grades the
two SHACL corpora for the Shapes and CLI integration tests. It is not a production path
and has no README; its contract is the crate documentation in `src/lib.rs`. This file
states what sets the cost of using it.

## Automatic

- Discovery of each corpus lives in one implementation, so every harness walks the same
  case set. The W3C and first-party corpora have exact case counts
  (`W3C_TOTAL_CASES`, `FIRST_PARTY_TOTAL_CASES`) that the constructors assert.
- The W3C corpus under `vectors/shacl/` is discovered through `mf:include` chains; the
  first-party corpus under `crates/shapes/corpus/` is discovered by `read_dir` over its
  numbered case directories. Corpora are frozen inputs and are never regenerated here.

## Opt-in

No option trades correctness for speed here. The caller chooses which corpus to walk and
which cases to grade; the crate asserts no verdict on its own, and a consumer that
discovers zero cases fails rather than passing.

## Maximum throughput

- Discover a corpus once per test process and reuse the discovered cases across
  harnesses that grade the same corpus.
- Grade independent cases on separate threads in the consuming harness.

## Minimum memory

- The manifest dataset does not outlive the walk, and the expected report for each case
  is read during discovery, per the crate documentation.
- Grade one case at a time and drop its data and report before the next.

## Trade-offs

Reading the expected report during discovery trades a larger discovery step for a
manifest dataset that is released early. Exact-count assertions make a partial walk
fail instead of looking green, so narrowing the walk is a development convenience that
the full gates do not accept. The crate holds no benchmark and states no throughput
figure.
