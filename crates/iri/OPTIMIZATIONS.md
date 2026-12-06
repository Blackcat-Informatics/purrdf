<!-- SPDX-License-Identifier: CC-BY-4.0 -->
# Optimizing with `purrdf-iri`

IRI parsing, resolution, normalization, CURIEs and IDNA. Overview in the
[crate README](README.md).

## Automatic

- **Table-driven validation.** `parse` validates components against const
  character-class lookup tables (the
  `parse` bench exercises this path).
- **Borrowed dot-segment removal.** RFC 3986 section 5.2.4 resolution walks a
  borrowed cursor without rebuilding a buffer per segment (bench `iri_resolve`
  comment).
- **Hard failures.** Malformed input is a typed `IriError`; there is no
  degraded fallback path to pay for.

## Opt-in

These entry points run the same grammar as `parse` but skip building an owned
`Iri`.

- **`absolute_verdict(s) -> Option<bool>`**: allocation-free. `Some(true)` is
  absolute, `Some(false)` a valid relative reference, `None` malformed.
- **`components(s) -> Option<Components<'_>>`**: borrowed scheme, authority,
  path, query and fragment slices; no normalization or decoding.
- **`is_absolute(s) -> Result<bool>`**: same grammar, keeps the typed error.
- **`BaseIri`** (`BaseIri::parse`, `BaseIri::resolve`): parse a base once and
  resolve many references against it; `BaseScope` tracks nested bases.
- **`*_with_memory`** variants (`parse_with_memory`, `Iri::resolve_with_memory`,
  `is_absolute_with_memory`) take a `purrdf_lex::allocation::Memory` over an
  `Admission`, so a caller can refuse growth with a typed `IriReadError`.

```rust
use purrdf_iri::{absolute_verdict, components, BaseIri};

assert_eq!(absolute_verdict("http://example.org/a"), Some(true));
assert_eq!(absolute_verdict("../a"), Some(false));
let parts = components("https://example.org/p?q=1#f").unwrap();
assert_eq!(parts.path, "/p");

let base = BaseIri::parse("http://example.org/a/b/c").unwrap();
assert_eq!(base.resolve("../d").unwrap().as_str(), "http://example.org/a/d");
```

## Maximum throughput

- Validate with `absolute_verdict` or `components` when you only need a verdict
  or slices: `parse` owns a copy of its input, which these skip.
- Parse a base once into `BaseIri` and reuse it across references.
- Call `normalize` only where equality under syntax normalization matters; it is
  idempotent, so normalizing already-normalized text is wasted work.
- Pass IRIs as `&str`; `Iri::as_str` and the component accessors return borrowed
  slices.

## Minimum memory

- Prefer `absolute_verdict`, `components` and `is_absolute` over `parse` for
  bulk validation; they retain no text.
- Keep `PrefixMap` to the prefixes you use. `expand_curie` and `contract`
  allocate a `String` per result, so intern or cache hot results yourself.
- Use the `*_with_memory` forms to bound live bytes.

## Trade-offs

`absolute_verdict` returns `None` without the diagnostic; use `parse` or
`is_absolute` when you must report why input was rejected. A shared `BaseIri`
holds one owned IRI for the life of the batch.
