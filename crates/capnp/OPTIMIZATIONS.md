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

## Queryable snapshots

Choose typed graph pages for small one-time sends, streaming and peers
that inspect the RDF fields directly. Cache a prepared snapshot when a
complete dataset serves multiple requests. For 32 assertions, building and
sending the pack costs 134.9 µs, compared with 9.376 µs to send a page.
Each reuse of that pack costs 0.1893 µs. At these sender medians the
snapshot breaks even after 15 sends for 32 assertions and 22 sends for
one assertion. This compares one fresh send and the remaining cached
sends with a fresh page on every request. Independent RDF verification
costs another 112.1 µs on the larger snapshot. Budget that
operation separately whenever the canonical identity matters.

Run the comparison from the workspace root.

```sh
PURRDF_BENCH_HOME=.stage/snapshot-bench cargo run --locked -p purrdf-capnp --example snapshot_probe -- --bench --quick
```

The probe compares a single assertion with a dataset of 32 assertions
sharing a nested triple. The latter includes a directional literal, two
blank scopes, a reifier, an annotation and three graph names. Before
timing, the probe checks the complete repacked page against the source
pack and compares the ordered SELECT rows from all three views. Each page
is complete and contains only primary records. All frames use standard
unpacked framing and the default builder.

| Assertions | Pack bytes | Snapshot frame bytes | Page frame bytes | Page terms | Page records |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 1 | 781 | 816 | 256 | 3 | 1 |
| 32 | 1741 | 1776 | 3288 | 43 | 37 |

Both fresh and cached sends copy the pack once into Data and flatten the
frame once. With the destination segment already reserved, forwarding
copies 781 or 1741 bytes with zero allocations and zero heap scratch.
Writing the typed records into a reserved segment takes three allocations
and 340 bytes of scratch for one assertion. The larger page takes 17
allocations, 10160 requested bytes and 5200 bytes of peak scratch.

The table gives wall-time medians over ten samples on an AMD Ryzen AI
Max+ 395 running `x86_64-unknown-linux-gnu` with Rust 1.103.0 nightly
and the optimized development profile. Other builds shared the host,
with heavy disk activity during the run. Treat these crossover counts
as estimates for this workload. Allocation windows cover one
operation on the current thread. The live peak includes retained output
and bounds scratch from above. Storage columns are bytes.

| Assertions | Operation | Median µs | Allocations | Requested | Retained | Peak live |
| ---: | --- | ---: | ---: | ---: | ---: | ---: |
| 1 | Build and send | 7.439 | 123 | 16337 | 816 | 9853 |
| 1 | Send cached | 0.1098 | 3 | 9072 | 816 | 9072 |
| 1 | Send page | 0.4533 | 6 | 8852 | 256 | 8596 |
| 1 | Open Data | 1.227 | 7 | 899 | 708 | 708 |
| 1 | Open and drop snapshot frame | 1.332 | 8 | 915 | 0 | 724 |
| 1 | Import page | 3.791 | 23 | 2592 | 830 | 1500 |
| 1 | Snapshot first query | 15.83 | 36 | 9519 | 340 | 6436 |
| 1 | Page first query | 15.57 | 51 | 10664 | 340 | 6050 |
| 1 | Snapshot eight queries | 95.56 | 224 | 68832 | 0 | 5712 |
| 1 | Page eight queries | 89.64 | 216 | 64544 | 0 | 5216 |
| 1 | Verify pack | 5.089 | 32 | 3367 | 0 | 2531 |
| 32 | Build and send | 134.9 | 1458 | 173647 | 1776 | 62992 |
| 32 | Send cached | 0.1893 | 3 | 10032 | 1776 | 10032 |
| 32 | Send page | 9.376 | 20 | 21704 | 3288 | 13456 |
| 32 | Open Data | 15.74 | 54 | 9681 | 3615 | 4699 |
| 32 | Open and drop snapshot frame | 15.74 | 55 | 9697 | 0 | 4715 |
| 32 | Import page | 67.45 | 59 | 19983 | 8322 | 8419 |
| 32 | Snapshot first query | 78.38 | 690 | 85810 | 29163 | 36725 |
| 32 | Page first query | 131.7 | 694 | 93896 | 29163 | 40520 |
| 32 | Snapshot eight queries | 490.4 | 5080 | 608904 | 0 | 33094 |
| 32 | Page eight queries | 470.5 | 5072 | 590280 | 0 | 32070 |
| 32 | Verify pack | 112.1 | 1266 | 131811 | 0 | 60339 |

Opening Data retains a decoded dictionary and graph indexes alongside
the borrowed sections. The frame measurement also opens the transport
reader and drops the whole view inside the allocation window. First query
includes frame admission, snapshot opening or native page import, and an
ordered scan of all default graph bindings. The eight-query times cover
eight executions of that prepared query on an already open view. The
three-name inventory and membership scan allocates nothing and takes
22.47 ns on the larger snapshot.
