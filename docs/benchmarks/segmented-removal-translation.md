<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# Segmented stack memo

A stack query remembers term addresses, proven absences and reifier declarations
for each source. These rows of the `source_change_counts` bench measure it.
Before is a build in which only removal carriers keep a fixed number of recent
translations and every annotation row probes the layers for its declaration.

```bash
PURRDF_SOURCE_CHANGE_ROWS=1024 cargo bench -p purrdf-core --bench source_change_counts -- layered_ removal_visibility --counts
```

Measurements use a Ryzen AI Max+ 395 and Rust nightly `47a8f579a` with the
release-derived bench profile. Instruction counts are medians of three fresh
processes. Fixture construction is outside the measured window.

## Annotation reads

The `layered_` rows read 64 reifiers with up to four annotations each, spread
over sealed images and a resident head, with eight cache blocks. With removals,
each source after the first removes older annotations, half of them are written
again by a later source, and the head removes some declarations. The single
sources hold the rows that remain of the deepest stack. Each cell gives before
and after.

| Read | Sources | Removals | Read requests | Million instructions |
| --- | --- | --- | ---: | ---: |
| Bound reifiers | one head | no | 0 / 0 | 2.42 / 1.64 |
| Bound reifiers | one head | yes | 0 / 0 | 2.21 / 1.55 |
| Bound reifiers | one image | no | 7,032 / 7,032 | 47.32 / 45.11 |
| Bound reifiers | one image | yes | 6,560 / 6,560 | 44.11 / 42.17 |
| Bound reifiers | 1 image, head | no | 19,341 / 4,893 | 132.73 / 35.01 |
| Bound reifiers | 1 image, head | yes | 19,453 / 4,872 | 134.37 / 35.53 |
| Bound reifiers | 4 images, head | no | 57,008 / 13,727 | 401.76 / 98.69 |
| Bound reifiers | 4 images, head | yes | 61,880 / 13,930 | 436.61 / 101.61 |
| Bound reifiers | 16 images, head | no | 114,990 / 33,135 | 896.93 / 255.67 |
| Bound reifiers | 16 images, head | yes | 120,117 / 33,471 | 950.08 / 262.40 |
| Selected by a value | one head | no | 0 / 0 | 0.90 / 0.58 |
| Selected by a value | one head | yes | 0 / 0 | 0.74 / 0.49 |
| Selected by a value | one image | no | 448 / 416 | 4.73 / 3.63 |
| Selected by a value | one image | yes | 408 / 392 | 4.12 / 3.32 |
| Selected by a value | 1 image, head | no | 7,140 / 924 | 49.45 / 7.25 |
| Selected by a value | 1 image, head | yes | 5,775 / 917 | 40.70 / 7.46 |
| Selected by a value | 4 images, head | no | 26,313 / 5,117 | 185.50 / 36.47 |
| Selected by a value | 4 images, head | yes | 24,780 / 4,970 | 175.68 / 35.92 |
| Selected by a value | 16 images, head | no | 49,764 / 10,772 | 392.26 / 83.64 |
| Selected by a value | 16 images, head | yes | 42,898 / 10,671 | 343.88 / 84.38 |
| Ordinary pattern | one head | no | 0 / 0 | 1.01 / 0.92 |
| Ordinary pattern | one head | yes | 0 / 0 | 0.93 / 0.84 |
| Ordinary pattern | one image | no | 464 / 480 | 4.80 / 4.57 |
| Ordinary pattern | one image | yes | 384 / 384 | 4.12 / 3.84 |
| Ordinary pattern | 1 image, head | no | 4,221 / 2,191 | 29.70 / 16.04 |
| Ordinary pattern | 1 image, head | yes | 4,235 / 2,191 | 30.31 / 16.55 |
| Ordinary pattern | 4 images, head | no | 14,175 / 7,056 | 98.44 / 48.88 |
| Ordinary pattern | 4 images, head | yes | 15,491 / 8,407 | 108.48 / 58.98 |
| Ordinary pattern | 16 images, head | no | 23,795 / 13,970 | 181.36 / 106.24 |
| Ordinary pattern | 16 images, head | yes | 25,578 / 15,630 | 199.32 / 122.17 |
| Without a second note | one head | no | 0 / 0 | 0.80 / 0.48 |
| Without a second note | one head | yes | 0 / 0 | 0.66 / 0.41 |
| Without a second note | one image | no | 448 / 416 | 4.60 / 3.50 |
| Without a second note | one image | yes | 400 / 384 | 3.96 / 3.16 |
| Without a second note | 1 image, head | no | 7,084 / 896 | 48.54 / 6.84 |
| Without a second note | 1 image, head | yes | 5,726 / 896 | 39.85 / 7.09 |
| Without a second note | 4 images, head | no | 20,321 / 4,746 | 143.10 / 33.50 |
| Without a second note | 4 images, head | yes | 19,264 / 4,634 | 136.47 / 33.15 |
| Without a second note | 16 images, head | no | 33,323 / 10,107 | 265.29 / 78.18 |
| Without a second note | 16 images, head | yes | 30,075 / 10,009 | 243.62 / 78.79 |

One read costs more requests: the ordinary pattern on one image without
removals. The cache holds eight blocks, and fewer probes change which blocks it
keeps.

## Removal visibility

The `removal_visibility` row scans an ordinary stream of 1,024 rows with three
nonempty resident removal carriers and a newer reinsertion. No term except the
predicate and graph repeats, so most remembered translations serve one row.

| Measure | Before / after |
| --- | ---: |
| Million instructions | 174.72 / 120.07 |
| Allocation calls | 25,033 / 23,008 |
| Peak working bytes | 2,404,391 / 2,906,367 |

The memo is part of the higher peak. It is charged to the query's live-byte
ceiling, holds at most a quarter of it, and is given up before a reservation is
refused.

These counts do not establish an elapsed-time result or a throughput result for
Wasm.
