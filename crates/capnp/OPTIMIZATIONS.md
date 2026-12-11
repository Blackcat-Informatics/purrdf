<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# Optimizing with `purrdf-capnp`

- Inspect a shallow term with the message alive if no independent RDF object
  needs to leave the read scope. Text is borrowed and reporting triple
  references does not walk their children.
- Import once when ownership or a native dataset is needed. The flat
  importer interns each wire term using the native builder. Repeated
  references do not copy an owned tree into the dataset.
- Write directly to a preallocated destination. The flat writer stages a
  reference map, native IDs and row coordinates, then reopens lexical text
  when copying it into the message.
- Use an independent nested representation when an existing schema requires
  it. The shared native fold bounds expansion. Shared flat references are
  not implicit in nested application builders.

## Measure allocator work

Run `cargo run --locked -p purrdf-capnp --example allocations` with the
workspace’s optimized development profile.
The executable measures a one-IRI message, thirty-two assertions with a
shared predicate and object, and thirty-two assertions with a shared
five-level triple term. Borrowed inspection opens its reader before the
measurement. Direct writing reserves its first destination segment before
the window. The owned-import window includes the surviving value.

The CSV reports allocation count, requested bytes, peak live span and
retained bytes. For the preallocated writer and shallow inspection, the
peak describes temporary working storage. In the owning path it includes
the result, so it bounds peak scratch from above. Subtracting the final
retained size from the peak does not give the scratch high-water mark.

On an AMD Ryzen AI Max+ 395 (`x86_64`) with the workspace development
profile (`opt-level = 3`), the probe gives the following values. All storage
columns are bytes. Destination segments reserved before the writing window
are not part of the reported peak.

| Fixture | Path | Frame | Allocations | Requested | Peak live | Retained |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| One IRI | Borrowed | 96 | 0 | 0 | 0 | 0 |
| One IRI | Owned | 96 | 7 | 255 | 203 | 23 |
| One IRI | Direct | 96 | 2 | 244 | 244 | 0 |
| Repeated terms | Borrowed | 2320 | 0 | 0 | 0 | 0 |
| Repeated terms | Owned | 2320 | 43 | 15829 | 6000 | 4670 |
| Repeated terms | Direct | 2320 | 14 | 8108 | 4176 | 0 |
| Nested triples | Borrowed | 2528 | 0 | 0 | 0 | 0 |
| Nested triples | Owned | 2528 | 43 | 16205 | 6192 | 4848 |
| Nested triples | Direct | 2528 | 17 | 8192 | 4176 | 0 |
