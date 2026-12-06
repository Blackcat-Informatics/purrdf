<!-- SPDX-License-Identifier: CC-BY-4.0 -->
# Optimizing with `purrdf-cdt`

Composite datatypes (`cdt:List`, `cdt:Map`). Overview in the
[crate README](README.md).

## Automatic

- **Iterative, bounded parsing.** `parse_list`, `parse_map` and `parse_cdt`
  scan without recursion. The element bound (`MAX_ELEMENTS`, `1 << 20`, one
  shared count over all nesting levels) is enforced as the scan proceeds,
  before the offending element is allocated. The byte bound
  (`MAX_LEXICAL_BYTES`, 64 MiB) is checked on the input and on the canonical
  form the result would have.
- **Cached measure.** Each `CdtValue` stores its element count and the exact
  byte length of its canonical form, so building values level by level is linear
  and `canonical_lexical_len(&value)` is a field read, not a walk.
- **Bounds are a type invariant.** Constructors return `Result`; a reader of a
  `CdtValue` does not re-check bounds.
- **Borrowed-input functions.** The `functions` module measures each prospective
  result from borrowed inputs and refuses before cloning anything.
- `no_std` plus `alloc`, so it builds for WebAssembly.

## Opt-in

- **Fallible storage.** `parse::try_parse_cdt(lexical, datatype, &mut storage)`
  takes a `memory::Storage` (a trait that extends `Admission`) and returns `ReadError`, which keeps
  a lexical diagnostic distinct from a `StorageError`. It returns the value and a
  `usize`; the caller must retain the storage admission with the value.
  `render::try_canonical_lexical` is the rendering counterpart.
- **Datatype dispatch once.** `parse_cdt(lexical, CdtDatatype)` avoids the IRI
  lookup that `parse_cdt_by_iri(lexical, iri)` does per call.
- **Total order for sorting.** `total_value_cmp`, `total_term_cmp` and
  `total_key_cmp` give a transitive syntactic order for `ORDER BY` and map key
  order; the spec comparisons (`list_equal`, `map_equal`, `list_less_than`,
  `map_less_than`) are partial and error-propagating.

```rust
use purrdf_cdt::{canonical_lexical, canonical_lexical_len, parse_list};

let value = parse_list("[1, 'two'@en, [ true ]]")?;
assert_eq!(canonical_lexical_len(&value), canonical_lexical(&value).len());
# Ok::<(), purrdf_cdt::CdtError>(())
```

## Maximum throughput

- Parse a literal once and keep the `CdtValue`; do not re-parse to compare or
  measure.
- Use `canonical_lexical_len` to size an output buffer before rendering.
- Use `total_value_cmp` for sorting rather than the partial comparisons, which
  can fail on incomparable values.
- Call the `list_*` or `map_*` function that matches the known shape instead of
  the generic `get`/`size`/`put` forms where you already know the datatype
  (the specialized names exist in `functions`).

## Minimum memory

- Prefer `try_parse_cdt` with a bounded `Storage` for untrusted literals.
- Inputs near `MAX_LEXICAL_BYTES` or `MAX_ELEMENTS` are refused with a typed
  `CdtError` carrying a byte offset; lower your own input cap earlier if you
  need a tighter ceiling.
- Each value caches its extent, which costs a small fixed amount per value in
  exchange for O(1) measurement.

## Trade-offs

The published bounds are fixed constants, not options: a valid literal larger
than either is refused. Total ordering is syntactic, so it is not the SPARQL
value ordering; use the spec comparisons when value semantics matter.
