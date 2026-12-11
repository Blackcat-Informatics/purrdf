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
- JSON writes to the sink as events arrive. Reads and writes retain decoded
  member identities only while an object is open. Reads borrow names and text
  without escapes. Writes admit one retained copy per member name because the
  event borrow ends before the next member.
- CBOR validates source slices before borrowing strings. It buffers encoded
  compound members to write definite lengths and order maps by their encoded
  keys. Its output scratch grows with the compound's encoded size.
