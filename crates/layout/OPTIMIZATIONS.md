<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# Optimizations: purrdf-layout

## Current contract

- `Layout::compile_shared` allocates one shared owner for the compiled
  field table. Images and patches retain that owner without copying the
  table. Failure to allocate the owner returns a storage error.

- Compilation validates the whole layout once. The overlap check compares each
  pair of runs whose bounding intervals meet and decides a pair of
  progressions by congruence on the element indices, so its cost is quadratic
  in the number of runs and does not grow with the element count. A pair of
  interleaved arrays needs at most 2^22 candidate start differences. Above
  that, the shorter array is walked element by element against the other run,
  and compilation is refused only when both counts exceed 2^22. It holds no
  per-element storage.
- A field handle carries its access-table slot and the layout pin. A checked
  write compares the pin, bounds the index, checks the value's domain and
  stores through a masked read-modify-write of at most nine bytes. Enum codes
  and table values are found by binary search over sorted descriptor
  entries.
- Bulk and record writes check every value before the first store, so a
  refusal costs no rollback. A patch checks its writes when staged and
  applies them without further checks.
- `StateImage::open` refuses a noncanonical image by merging the fields'
  arithmetic progressions with one heap cursor per field or reserved region,
  and checking the bits between them. The work is proportional to the number
  of elements. It allocates only the cursors. It then reads every element of
  an enum or reference field and of a field governed by a presence map, since
  only those can hold a stored value that a read refuses; no other element is
  read.
- `Layout::read_parts` decodes one element from the bytes covering
  its span and the byte containing its presence bit, if any. This
  avoids allocating an image for an authenticated range read. The
  caller must bind both ranges to the same verified selection.

The layout spends space only on its declaration: the 132-byte pair fixture
holds 128 bytes of values and a 4-byte presence bitmap, and the 256-byte
status fixture packs 1000 two-bit codes into 250 bytes beside a 2-byte
counter and 4 reserved bytes. Neither has padding.

`cargo bench -p purrdf-layout --bench layout` measures compilation, open and
checked writes against the hand-written byte operations they replace.

A checked write reaches the store through the handle's table slot without
cloning the shared layout, and a byte-aligned access takes a whole-byte path
instead of the masked one. The bench reports the figures for the build and host
it runs on.

## Trade-offs

- The JSON declaration records read through the declared-order index of
  `purrdf-lex`: one pass over the object fills a slot per declared member,
  so decoding a record holds no name list and allocates only its values.
