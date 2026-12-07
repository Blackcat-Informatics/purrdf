<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# Optimizing `purrdf-glob`

Tuning guidance for compiled glob matching. The contract is in the
[README](README.md) and [SPEC.md](SPEC.md).

## Automatic

- **Allocation-free matching.** `CompiledGlob::match_literal`, `match_iri` and
  the set equivalents allocate nothing and use constant internal workspace.
- **Flat compiled storage.** Compilation validates and counts first, then
  admits exactly sized token and range arrays. Compile time is at most
  `O(P log P)` for `P` pattern bytes, with linear owned storage. No pattern text
  is retained.
- **Shared leading literals in a set.** In `CompiledGlobSet`, an adjacent
  pattern reuses the verified leading literal characters and path separators of
  the preceding one. Wildcards and classes end the shared run. Set work can fall
  below the sum of individual matches without changing the indices.
- **Deterministic work.** Repeated decisions on identical inputs cost identical
  work; the work meter is exact, not sampled.

## Opt-in

| Need | Call |
|---|---|
| One pattern | `CompiledGlob::compile(pattern, Mode::Path)` once, then `match_literal(text, max_work)` |
| Many patterns, every match | `CompiledGlobSet::compile(&patterns, mode)`, then `match_literal(text, max_work, &mut indices)` |
| IRI component | `match_iri(&iri, IriComponent::Path, max_work)` (also with a set) |
| Bounded compile memory | `compile_with_storage(.., storage)` with an `Admission` implementation |
| Work ceiling | the `max_work` argument; `u64::MAX` admits any count |
| Filesystem expansion | `CompiledGlobSet::expand_files(&mut source, max_work, storage)` over a `filesystem::Source` |

```rust,ignore
use purrdf_glob::{CompiledGlobSet, Mode};

let set = CompiledGlobSet::compile(&["src/**/*.rs", "docs/**"], Mode::Path)?;
let mut indices = vec![0usize; 2];        // one slot per pattern
for name in names {
    let report = set.match_literal(name, 10_000, &mut indices)?;
    // `report.indices` lists every matching pattern index, in order.
}
```

## Maximum throughput

- **Compile once, match many.** Compilation is where allocation happens; match
  calls reuse the plan and the caller's workspace.
- **Use a set for a pattern list, and keep patterns that share a literal prefix
  adjacent.** Only adjacent patterns share a prefix decision; non-adjacent
  sharing is not provided.
- **Put literal prefixes before wildcards.** A wildcard or class ends prefix
  sharing and the matcher can rescan suffixes on retry, so no linear-time
  guarantee is claimed; the work meter bounds the cost.
- **Reuse the index workspace** across calls.
- **Matching takes `&self`**, so one plan serves repeated calls. The crate does
  no threading itself.

## Minimum memory

- **Matching needs only the caller's index slice** (one slot per pattern).
- **Compile under an `Admission`** (`compile_with_storage`) to bound and account
  the physical storage of the plan; the default `Resident` has no logical cap.
- **Plans are uniquely owned** with no deep clone, so share by reference rather
  than copying.
- **File expansion** charges one budget for opens, directory reads and pattern
  work, with a memory account that covers scratch and results.

## Trade-offs

- A work ceiling turns pathological pattern and input pairs into an error rather
  than a long run. Set it above the legitimate cost; an exhausted run returns no
  decision.
- Sharing literal prefixes lowers work but changes the reported work figure
  (language `purrdf-glob-v2`), so recorded work counts from other versions do
  not compare.
- Admission accounting adds bookkeeping at compile time.

The repository holds no recorded glob timings, and the crate has no bench
target.
