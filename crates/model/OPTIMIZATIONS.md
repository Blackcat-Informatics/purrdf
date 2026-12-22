<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# Optimizations: purrdf-model

## Current contract

- A `ValueReader` can give the model borrowed text and bytes from the input.
  An adapter that transforms the data can transfer owned storage in the
  same events. Models exchange one event at a time, without a temporary tree.
- `Sink::write_all_bytes` loops over short writes and retries interruptions
  without allocating. It refuses a sink that reports more bytes than offered
  with `InvalidData` rather than indexing past the slice.
- Paths borrow their parent steps and do not allocate on descent. An error
  captures an owned path through shared fallible storage. Structured
  inspection borrows that path without rendering it.
- A model that needs owned text takes the codec's owned value directly or
  admits one copy of a borrowed value. Sequence mapping admits storage as
  elements arrive rather than reserving a count claimed by the input.
- Derived record decoders route input by name into typed field slots.
  Flattened children receive events without copying buffered records.
  The names and aliases of flattened records are checked before reading
  or writing the fields.

## Trade-offs

- Model events are dynamically dispatched. A codec's storage and work costs
  depend on its wire format and materialization policy.

### Typed JSON and CBOR

- JSON streams events to the sink. Each open object reserves four borrowed
  names inline and an ordered index for overflow and owned names. Static
  record fields use their model path when the emitted name matches exactly.
  Dynamic names retain a copy. Small records trade a larger frame for fewer
  allocations. Integer output uses a stack buffer.
- CBOR validates strings in place and retains a sparse array and map extent
  index instead of traversing each nested subtree again. Definite text and
  bytes still borrow the input. Record decoding shares the four inline name
  slots and overflow index with JSON. The writer links encoded pieces at compound
  close and compares map keys across those pieces in byte order. An output
  item is assembled once when ready to send to the sink. Scratch includes
  one growing byte arena, range links and the final contiguous sink buffer.

### External enums and maps

- The JSON, CBOR, YAML and TOML codecs wrap their readers and writers in the
  shared external enum adapter. It keeps one small frame per open compound so
  it can close a variant map after its payload, and it reads a variant's name
  before its payload with no buffering. The frames are admitted through the
  wrapped codec's document account, so the YAML and TOML ceilings cover them,
  and their buffer is released when the root value completes. Internal,
  adjacent and untagged tags would need buffered input and are refused.
- The ordered map is a balanced tree in one slot array, so each insertion
  admits the array growth before allocating and refuses with a typed storage
  error; the standard ordered map allocates a node per entry with no such
  refusal. The array doubles, so decoding allocates logarithmically often.
  It writes in its own key order with no sorting buffer.
- Hash maps have no mapping. Decoding untrusted keys into a hasher with a
  known seed allows chosen collisions with probing work quadratic in the entry count, and a
  random seed breaks byte determinism.

### Field and sequence storage

A fixed array admits space for the declared length once. A conflicting
wire count fails before allocation. An uncounted sequence must end after
the last array member. Record writers can use `ModelPath::retain_name`
to borrow an exact declared spelling and admit a copy of any other key.

### Typed XML

- The XML reader projects Lex's depth-bounded document into a flat model
  event sequence. Consecutive elements using the same static declaration
  share its layout checks. Verbatim attributes borrow the UTF-8 input.
  Normalized or transcoded values retain their decoded text.
  The writer stages model values so attributes can precede
  content in XML even when an application emits fields in another order.
  The model storage ceiling covers these buffers, and the writer sends
  escaped value fragments directly to the caller's sink. Static field names,
  Boolean spellings and the empty unit value borrow their storage.

### Typed YAML

- The reader traverses the admitted Lex syntax arena and checks expansion
  before visiting aliases. Shared lexical scalar results are cached by original
  occurrence instead of copying an expanded tree. Numeric work and expanded
  node allowances cover the complete stream.
- The read account covers the Lex arena, Core scalar cache, adapter frame
  stack and key indexes. Input-backed text can borrow where its original
  bytes equal the decoded value, including the payload of single and
  double quoted strings. Only alias occurrences need a target lookup.
- The writer buffers one complete document. Its allocation ceiling includes
  output, scalar spelling, keys, transparent frames and the adapter frame
  stack. Numbers use a 40-byte stack buffer. Text that needs no escapes
  goes directly into the admitted document buffer. Escaped text uses the
  Lex spelling rules under the remaining ceiling. Model failures leave the
  document unsent and sink failures report only the confirmed prefix.

### Fixed state layouts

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

`cargo bench -p purrdf-model --bench layout` measures compilation, open and
checked writes against the hand-written byte operations they replace.

A checked write reaches the store through the handle's table slot without
cloning the shared layout, and a byte-aligned access takes a whole-byte path
instead of the masked one. The bench reports the figures for the build and host
it runs on.

## Measure a borrowed JSON workload

The
[isolated comparison](https://github.com/Blackcat-Informatics/purrdf/blob/main/docs/examples/model-comparison/README.md)
uses the same JSON records, borrowed fields and fresh output buffers for the
derived, handwritten and external baseline mappings. It measures reads and
writes separately and keeps the counting allocator out of the timing binary.

The derived and handwritten mappings have identical allocation counts.
At 256 records each uses ten allocations to decode and fourteen to encode.
The external baseline uses seven and twelve respectively. The derived
decoder takes about four times as long as the external baseline on this
input.

`cargo bench -p purrdf-model --bench codec_allocs` checks round trips and
reports allocation counts, requested bytes, retained bytes and peak working
bytes separately for JSON and CBOR. The fixture defaults to 256 records.
Set `PURRDF_MODEL_ROWS` to vary the count. Append `-- --counts` on Linux
to collect retired user instructions through perf. The input, fixture and
round-trip comparison are outside each measurement window.

## Record transport and validation

The framed reader grows one reusable buffer up to the payload ceiling plus
framing. It scans only new bytes for LF through the Lex byte scanner and
compacts unread bytes when another read is needed. The writer retains one
frame so a short write or a cancelled asynchronous drain can resume at the
first unsent byte. Both can retain their largest buffer until dropped.
The codec's own storage bounds apply separately.

A strict JSON record indexes a borrowed object in a stack array with one
slot per declared name. Members in declaration order need one name check
each. A reordered member can require a linear search. Duplicate checks
remain in field order and the first unknown key stays in document order.
The compact writer borrows record fields and sequence elements. A custom
mapping can still supply a JSON value for a subtree. Borrowed compounds
have the same nesting ceiling as the default JSON reader. The writer checks
depth before descending and leaves sibling count independent of depth.

Run `cargo bench -p purrdf-model --bench bulk_counts -- --counts` to
measure contiguous column access. Byte-aligned columns of 8, 16, 32 and
64 bits dispatch once on width and byte order. The compiler can vectorize
the resulting slice operations. A bitwise reduction checks narrow integer
writes before the first store. On overflow a second pass finds the original
offending value. Strided and bit-packed columns keep the masked access path.

On a Ryzen AI Max+ 395 with the optimized benchmark profile, a contiguous
column of 4096 unsigned 16-bit values takes 1991 retired user instructions
to load and 2931 to validate and store. The scalar bulk loop takes 315937
and 557603 respectively in the same three-operation harness. Signed stores
use 3946 instructions compared with 565789 for the scalar loop.
Neither measurement includes fixture construction or any allocation calls.
