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
- Bound a result page separately from the query that produces it. A direct
  graph page stages local IDs and record coordinates, so repeated uses of a
  predicate or nested term do not copy a native tree per occurrence.
- Use a bounded page for cursor output. End-of-source certification belongs
  to the cursor, so an intermediate page does not claim the answer is final.
  Keep source order and retain explicit unbound slots for SELECT columns.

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

## Compare result framing

The [reference comparison](examples/reference_pages.rs) uses the published
`SparqlData` declaration and Cap’n Proto 1.5.0. Its fixture omits the
optional graph field for default-graph rows. The reference reader checks
that the absent field denotes the default graph and compares each ordered
quad by its resolved values.

| Reference workload | Per-occurrence terms | Shared terms | Per-occurrence bytes | Shared bytes |
| --- | ---: | ---: | ---: | ---: |
| One row | 3 | 3 | 272 | 272 |
| Thirty-two rows, one predicate and four objects | 96 | 37 | 6720 | 3640 |
| Thirty-two rows, distinct predicates and objects | 96 | 96 | 6720 | 6720 |

From the checkout, choose a scratch path and a row count. Set `distinct`
to `true` for the distinct control. The reference is not the result page
schema, so compare their sizes separately.

```sh
schema=crates/capnp/schema/fixtures/sparrow-results.capnp
scratch=.stage/result-reference
mkdir -p "$scratch"
count=32
distinct=false
for layout in occurrence shared; do
    cargo run --locked -p purrdf-capnp --example reference_pages -- emit "$count" "$distinct" "$layout" > "$scratch/$layout.txt"
    capnp encode "$schema" SparqlData < "$scratch/$layout.txt" > "$scratch/$layout.bin"
    capnp decode "$schema" SparqlData < "$scratch/$layout.bin" > "$scratch/$layout-decoded.txt"
done
cargo run --locked -p purrdf-capnp --example reference_pages -- compare "$count" "$distinct" "$scratch/occurrence.bin" "$scratch/shared.bin"
```

The [result page probe](examples/page_probe.rs) times encode and decode in
the shared benchmark harness on five fixtures. Encoding times framing and
building the complete page. Decoding times opening and materializing it.
The allocation CSV measures write overhead with a destination segment
already allocated, borrowed term inspection with a reader already open,
and native import with its result still alive. The owned peak bounds
scratch from above because it includes the result payload.

The occurrence layout control writes the same ordered IRI quads into the
same page schema without sharing. It bypasses term and page validation
and is not an alternative encoder. The comparison therefore includes
both admission and reference bookkeeping. Both layouts are decoded and
checked against the same source quads before timing.

```sh
PURRDF_BENCH_HOME=.stage/result-page-bench cargo run --locked -p purrdf-capnp --example page_probe -- --bench --quick
```

On an AMD Ryzen AI Max+ 395 (`x86_64`) with the optimized development
profile (`opt-level = 3`), the new page schema gives the following
allocation measurements. Sizes are in bytes. The borrowed inspection
allocates nothing on all five fixtures. The writer retains no scratch
when it returns.

| Workload | Frame bytes | Write allocations | Write requested bytes | Write scratch peak | Own allocations | Own requested bytes | Own live peak | Owned bytes retained |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| One row | 264 | 3 | 340 | 340 | 10 | 725 | 460 | 304 |
| All distinct | 5976 | 16 | 15900 | 8080 | 28 | 26524 | 12048 | 7024 |
| Repeated predicate | 4232 | 16 | 15900 | 8080 | 27 | 19544 | 9008 | 5161 |
| Repeated literal | 4552 | 16 | 15900 | 8080 | 28 | 23809 | 11088 | 5299 |
| Nested triple term | 3016 | 17 | 8672 | 4432 | 25 | 12984 | 6128 | 3313 |

With all values distinct, both layouts emit 5976 bytes. The occurrence
control allocates nothing after its destination segment is reserved, so
the production writer's sixteen allocations and peak scratch of 8080 bytes
measure the combined admission and reference bookkeeping above that
control. Sharing the predicate alone cuts the frame from 5720 to 4232
bytes.

The quick run uses ten timing samples per case. Medians below are in
microseconds. The all-distinct control takes 5.99 microseconds to encode
and frame, versus 23.85 for the production writer.

| Workload | Encode and frame | Open and materialize |
| --- | ---: | ---: |
| One row | 1.26 | 3.74 |
| All distinct | 23.85 | 66.80 |
| Repeated predicate | 22.38 | 56.30 |
| Repeated literal | 18.97 | 41.81 |
| Nested triple term | 16.58 | 27.33 |

In the one-predicate sweep the layouts tie on bytes at one row. Sharing
already saves bytes at two rows. It does not break even on encoding time
in the tested range of one to thirty-two rows against this unvalidated
control. These measurements cover framing for this schema and fixture,
without an RPC envelope.

| Rows | Distinct objects | Shared bytes | Occurrence bytes | Shared encode, µs | Occurrence encode, µs |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | 1 | 264 | 264 | 1.28 | 0.41 |
| 2 | 2 | 392 | 440 | 1.70 | 0.64 |
| 4 | 4 | 648 | 792 | 3.21 | 1.03 |
| 8 | 1 | 824 | 1496 | 4.40 | 1.65 |
| 16 | 4 | 1608 | 2904 | 8.13 | 3.01 |
| 32 | 4 | 2888 | 5720 | 14.90 | 5.23 |
