<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# purrdf-layout

Fixed state layouts for PurRDF: one compiled field-access table over a byte
image, with pinned schema and layout identities.

`purrdf_layout` compiles a logical schema and its physical placement
into one field-access table over a byte image. A `LayoutSpec` declares
fields, records, enum dictionaries, tables of immutable values and the bit
offset and stride of every field. `Layout::compile` validates the whole
declaration before any span exists: unique identifiers and names, resolved
dictionaries, tables and presence targets, widths of 1 to 64 bits, strides
that cover their elements, alignment of byte strings and big-endian fields,
spans inside the image without integer overflow, and no shared bit between
fields or reserved regions.

Shared bits are decided on the element arithmetic of each pair of runs, not by
visiting elements: two elements meet exactly when the difference of their
starts lies in a window of at most `width_a + width_b - 1` values and is a
multiple of the gcd of the two strides, and each such candidate difference is
solved as a linear congruence over the element indices. The refusal reports
the first shared bit and the occupant that starts earlier. The check compares
every pair of runs whose bounding intervals meet, so its cost is quadratic in
the number of runs and independent of the number of elements a run declares.
It does depend on element width: a pair of interleaved arrays may need at most
2^22 candidate differences, about `(width_a + width_b) / gcd(stride_a, stride_b)`.
A pair above that is decided element by element when its shorter array has at
most 2^22 elements. Only a pair that exceeds the limit on both counts is refused
with `LayoutError::OverlapCheckTooCostly`, naming the pair, the cheaper count and
the limit.
Strides that share a large factor, as aligned power-of-two strides do, stay far
below it whatever the element width.

A required enum field admits code zero and a required reference field has at
least one table entry, because a new image is all zero and each such field
must read back under its own layout. A presence map governs its field's
absence, so a governed field is exempt.

A field handle resolves an identifier once; with an element index it
addresses an exact bit span. `StateImage` reads and writes typed values
through those handles. Writes are masked: a two-bit code changes two bits of
one byte, and padding, reserved bits and neighbouring elements keep their
values. Every value is checked before the first byte changes, so a refused
scalar, bulk, record or patch write leaves the image unchanged.

Image bit `b` is bit `b % 8` of byte `b / 8`, from the least significant bit.
Integers are little-endian unless a byte-aligned field is declared big-endian.
Signed values are two's complement. Padding is zero in a canonical image and
an absent element stores zero; `StateImage::open` refuses bytes that are not
canonical. The domain has no floating-point kind: a measured quantity is a
scaled integer with a decimal exponent and a caller-supplied unit.

The schema pin and layout pin are BLAKE3 digests of the declaration, so a
release can pin them and `Layout::compile_pinned` refuses a changed
declaration. Handles and patches are bound to the layout pin, and patches to
the image epoch. Moving an image to another layout with `relayout` carries
compatible fields and advances the epoch. A scaled field is compatible only
when its unit identifier is unchanged, since the same count under another unit
has another meaning.

`StateImage::apply` refuses a patch staged against another instance or epoch,
and the refusal carries both complete epochs. `StateImage::as_bytes` borrows
the image and `StateImage::into_bytes` moves it out, so neither copies it.

The fixtures in `tests/layout.rs` publish the 132-byte pair image, the
256-byte two-bit status image and an image of every kind as hex goldens under
`tests/golden/`. `cargo bench -p purrdf-layout --bench layout` compares
checked writes with the hand-written byte operations they replace.

## JSON declarations

`RecordSpec`, `DictionarySpec`, `EntrySpec` and `RegionSpec` read and write
JSON as strict records through the record helpers of `purrdf-lex`: members in
declaration order, every member required, and a missing, repeated or
undeclared member refused.

## Build and test

```bash
cargo test -p purrdf-layout
cargo bench -p purrdf-layout --bench layout
```

The crate builds for `wasm32-unknown-unknown` and has no Cargo features.
Its optimizations and trade-offs are in [OPTIMIZATIONS.md](OPTIMIZATIONS.md).

## License

Licensed under any one of the following, at your option:

- [MIT license](licenses/LICENSE-MIT)
- [Apache License, Version 2.0](licenses/LICENSE-APACHE)
- [Mulan Permissive Software License, Version 2 (MulanPSL-2.0)](licenses/LICENSE-MULAN)
