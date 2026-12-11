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

- JSON writes to the sink as events arrive. Reads and writes retain decoded
  member identities only while an object is open. Reads borrow names and text
  without escapes. Writes admit one retained copy per member name because the
  event borrow ends before the next member.
- CBOR validates source slices before borrowing strings. It buffers encoded
  compound members to write definite lengths and order maps by their encoded
  keys. Its output scratch grows with the compound's encoded size.

### Typed YAML

- The reader traverses the admitted Lex syntax arena and checks expansion
  before visiting aliases. Shared lexical scalar results are cached by original
  occurrence instead of copying an expanded tree. Numeric work and expanded
  node allowances cover the complete stream.
- The read account covers the Lex arena, Core scalar cache, adapter frame
  stack and key indexes. Input-backed text can borrow where its original
  bytes equal the decoded value.
- The writer buffers one complete document. Its allocation ceiling includes
  output, scalar spelling, keys and transparent frames. Model failures leave
  that document unsent, and sink failures report only the confirmed prefix.
