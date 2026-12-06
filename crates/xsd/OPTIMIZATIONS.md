<!-- SPDX-License-Identifier: CC-BY-4.0 -->
# Optimizing with `purrdf-xsd`

XSD 1.1 value spaces, exact arithmetic and datatype ranges. Overview in the
[crate README](README.md). Benches: `lexical`, `exact` and `numerical`
(report-only, `cargo bench -p purrdf-xsd --bench <name>`).

## Automatic

- **Small-value fast path.** The exact tower (`exact`) keeps values inside
  `i128` on a small-value path; the `exact` bench compares it with the `XsdValue`
  operators and measures growth from 40 to 40 000 decimal digits.
- **Single-buffer canonical forms.** The `lexical` bench notes one exact-fit
  output buffer for `parse_decimal` with `canonical_lexical`, and one buffer for
  `canonical_double`. `normalize_whitespace_collapse` and
  `normalize_whitespace_replace` copy byte runs rather than pushing per `char`.
- **Exact stays exact.** Value comparison goes through `value_eq` and
  `value_cmp` with numeric promotion; no float substitutes for an exact result.

## Opt-in

- **Datatype by IRI, once.** `XsdDatatype::from_iri(iri) -> Option<Self>` does a
  namespace-prefix compare then a local-name match; resolve the datatype once
  per column or predicate, then call `parse(lexical, datatype)`.
  `parse_by_iri` does both in one call.
- **Memory-admitted parsing.** `value::try_parse_with_memory` (lexical, datatype, an `xsd10` flag, a `Memory`)
  and `value::try_parse_numeric` return storage and layout
  refusals separately from lexical invalidity, so a caller can bound live bytes.
- **Prepared coefficients.** `math::CoordinateMath::prepare_binary64()`
  returns a `PreparedBinary64` handle; the source says to share that immutable
  handle across workers instead of regenerating per worker. The bench also
  shows a batched `fixed_sin_cos` case.
- **XSD 1.0 lexical space.** `parse_xsd10` is an explicit function, not a mode
  that changes `parse`.
- **Float product kernels.** `math::FloatProductBackend` names equivalent
  implementations of outward double-precision products (portable, SSE2, AVX2,
  AVX-512, NEON, wasm `simd128`). A `CoordinateMath` starts on `Portable`, which
  the source keeps as the default because the complete prepared kernel measured
  faster there; `CoordinateMath::set_binary64_backend` forces another available
  path for one worker and refuses one this build or processor lacks. The
  `numerical_product_paths` bench compares them.

```rust,ignore
use purrdf_xsd::{parse, XsdDatatype};

let datatype = XsdDatatype::from_iri("http://www.w3.org/2001/XMLSchema#integer")
    .expect("an XSD datatype");
for lexical in ["1", "2", "3"] {
    let value = parse(lexical, datatype)?;
    // use value
}
```

## Maximum throughput

- Resolve `XsdDatatype` once and reuse it across literals of that datatype.
- Keep operands inside `i128` where the data allows: that is the small-value
  path; large operands cost grows with digit count per the `xsd_exact_growth` bench.
- Compare through `value_cmp` and `value_eq` on parsed values rather than
  parsing both sides repeatedly; parse once and keep the `XsdValue`.
- For numeric geometry, prepare once and share (above).

## Minimum memory

- Use `try_parse_with_memory` or `try_parse_numeric` to refuse an oversized
  numeric literal before it is built.
- Keep the lexical form verbatim and parse only when a value is needed; the RDF
  layer already stores literals lexical-verbatim beside the value space.
- A `PreparedBinary64` is a cached table: it trades memory for speed, so build
  it only when you will reuse it.

## Trade-offs

`XsdValue` implements neither `Eq`, `Hash` nor `Ord`, so it is not a map key:
use the lexical form or your own canonical key for hashing. Exact decimal and
integer arithmetic scales with operand size; use the bounded entry points for
untrusted literals.
