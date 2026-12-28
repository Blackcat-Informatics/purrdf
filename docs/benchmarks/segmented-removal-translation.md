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
again by a later source, and the head removes some declarations. What remains
then depends on the number of images. A single source with removals therefore
holds the rows that remain of the stack its cell names, and is compared with that
stack. Without removals the rows are the same at every depth. Each cell gives
before and after.

| Read | Sources | Removals | Read requests | Million instructions | Peak working bytes |
| --- | --- | --- | ---: | ---: | ---: |
| Bound reifiers | one head | no | 0 / 0 | 2.42 / 1.67 | 46,690 / 53,162 |
| Bound reifiers | one head | 1 image | 0 / 0 | 2.27 / 1.60 | 46,690 / 53,162 |
| Bound reifiers | one head | 4 images | 0 / 0 | 2.18 / 1.55 | 45,179 / 48,515 |
| Bound reifiers | one head | 16 images | 0 / 0 | 2.21 / 1.58 | 46,450 / 52,922 |
| Bound reifiers | one image | no | 7,032 / 7,032 | 47.32 / 45.17 | 263,826 / 270,298 |
| Bound reifiers | one image | 1 image | 6,544 / 6,464 | 44.05 / 41.61 | 262,219 / 268,691 |
| Bound reifiers | one image | 4 images | 6,752 / 6,720 | 45.23 / 43.15 | 261,910 / 265,246 |
| Bound reifiers | one image | 16 images | 6,560 / 6,560 | 44.12 / 42.22 | 262,920 / 268,871 |
| Bound reifiers | 1 image, head | no | 19,341 / 4,893 | 132.74 / 35.08 | 853,485 / 275,811 |
| Bound reifiers | 1 image, head | yes | 19,453 / 4,872 | 134.37 / 35.60 | 869,443 / 298,779 |
| Bound reifiers | 4 images, head | no | 57,008 / 13,727 | 401.77 / 98.84 | 1,651,903 / 506,239 |
| Bound reifiers | 4 images, head | yes | 61,880 / 13,930 | 436.63 / 101.78 | 1,651,903 / 543,736 |
| Bound reifiers | 16 images, head | no | 114,990 / 33,135 | 896.92 / 256.03 | 3,265,593 / 1,787,561 |
| Bound reifiers | 16 images, head | yes | 120,117 / 33,471 | 950.07 / 262.83 | 3,264,460 / 1,888,041 |
| Selected by a value | one head | no | 0 / 0 | 0.90 / 0.58 | 29,124 / 30,892 |
| Selected by a value | one head | 1 image | 0 / 0 | 0.80 / 0.54 | 29,124 / 30,892 |
| Selected by a value | one head | 4 images | 0 / 0 | 0.75 / 0.51 | 28,844 / 30,612 |
| Selected by a value | one head | 16 images | 0 / 0 | 0.74 / 0.50 | 28,844 / 30,612 |
| Selected by a value | one image | no | 448 / 416 | 4.73 / 3.64 | 57,212 / 58,980 |
| Selected by a value | one image | 1 image | 400 / 384 | 4.21 / 3.38 | 57,134 / 58,902 |
| Selected by a value | one image | 4 images | 448 / 432 | 4.44 / 3.62 | 57,224 / 58,992 |
| Selected by a value | one image | 16 images | 408 / 392 | 4.12 / 3.33 | 57,203 / 58,971 |
| Selected by a value | 1 image, head | no | 7,140 / 924 | 49.46 / 7.27 | 246,897 / 77,731 |
| Selected by a value | 1 image, head | yes | 5,775 / 917 | 40.70 / 7.48 | 245,673 / 81,585 |
| Selected by a value | 4 images, head | no | 26,313 / 5,117 | 185.50 / 36.52 | 846,801 / 263,957 |
| Selected by a value | 4 images, head | yes | 24,780 / 4,970 | 175.68 / 35.98 | 846,801 / 268,333 |
| Selected by a value | 16 images, head | no | 49,764 / 10,772 | 392.26 / 83.77 | 1,658,254 / 504,557 |
| Selected by a value | 16 images, head | yes | 42,898 / 10,671 | 343.88 / 84.53 | 1,655,450 / 528,749 |
| Ordinary pattern | one head | no | 0 / 0 | 1.01 / 0.94 | 42,969 / 49,441 |
| Ordinary pattern | one head | 1 image | 0 / 0 | 0.93 / 0.87 | 43,393 / 49,865 |
| Ordinary pattern | one head | 4 images | 0 / 0 | 0.91 / 0.85 | 43,427 / 46,763 |
| Ordinary pattern | one head | 16 images | 0 / 0 | 0.93 / 0.86 | 43,401 / 46,737 |
| Ordinary pattern | one image | no | 464 / 480 | 4.80 / 4.59 | 75,266 / 81,738 |
| Ordinary pattern | one image | 1 image | 368 / 368 | 4.05 / 3.78 | 74,918 / 81,390 |
| Ordinary pattern | one image | 4 images | 400 / 400 | 4.19 / 3.93 | 74,892 / 78,228 |
| Ordinary pattern | one image | 16 images | 384 / 384 | 4.13 / 3.86 | 74,845 / 78,181 |
| Ordinary pattern | 1 image, head | no | 4,221 / 2,191 | 29.70 / 16.08 | 257,564 / 168,206 |
| Ordinary pattern | 1 image, head | yes | 4,235 / 2,191 | 30.31 / 16.59 | 257,692 / 183,357 |
| Ordinary pattern | 4 images, head | no | 14,175 / 7,056 | 98.45 / 48.96 | 459,555 / 282,357 |
| Ordinary pattern | 4 images, head | yes | 15,491 / 8,407 | 108.48 / 59.08 | 460,132 / 491,093 |
| Ordinary pattern | 16 images, head | no | 23,795 / 13,970 | 181.36 / 106.41 | 875,334 / 542,670 |
| Ordinary pattern | 16 images, head | yes | 25,578 / 15,630 | 199.31 / 122.41 | 875,375 / 615,835 |
| Without a second note | one head | no | 0 / 0 | 0.80 / 0.49 | 26,238 / 28,006 |
| Without a second note | one head | 1 image | 0 / 0 | 0.59 / 0.42 | 26,238 / 28,006 |
| Without a second note | one head | 4 images | 0 / 0 | 0.66 / 0.42 | 26,238 / 28,006 |
| Without a second note | one head | 16 images | 0 / 0 | 0.66 / 0.42 | 26,238 / 28,006 |
| Without a second note | one image | no | 448 / 416 | 4.60 / 3.52 | 57,212 / 58,980 |
| Without a second note | one image | 1 image | 400 / 384 | 3.84 / 3.23 | 57,134 / 58,902 |
| Without a second note | one image | 4 images | 440 / 424 | 4.27 / 3.45 | 57,224 / 58,992 |
| Without a second note | one image | 16 images | 400 / 384 | 3.96 / 3.17 | 57,203 / 58,971 |
| Without a second note | 1 image, head | no | 7,084 / 896 | 48.54 / 6.86 | 245,134 / 75,472 |
| Without a second note | 1 image, head | yes | 5,726 / 896 | 39.85 / 7.12 | 243,903 / 79,142 |
| Without a second note | 4 images, head | no | 20,321 / 4,746 | 143.10 / 33.55 | 843,110 / 260,884 |
| Without a second note | 4 images, head | yes | 19,264 / 4,634 | 136.47 / 33.20 | 842,594 / 269,217 |
| Without a second note | 16 images, head | no | 33,323 / 10,107 | 265.29 / 78.30 | 1,639,415 / 485,577 |
| Without a second note | 16 images, head | yes | 30,075 / 10,009 | 243.62 / 78.94 | 866,981 / 527,427 |

Peak memory is higher in every single-source read, by 1.3% to 15.1%: the memo is
held beside a cache that is no smaller. It is also 6.7% higher for the ordinary
pattern over four images with removals. It is lower in the other 23 layered
reads, by 28.8% to 70.4%.

One read costs more requests: the ordinary pattern on one image without
removals, with 60 block reads in place of 58. The live-byte ceiling is not the
cause, because the peak is far below it. The repeated declaration probes keep
three blocks recently used. Without those probes the eight slots give the three
up between uses, which adds four block reads, and two reads of other blocks are
saved. With nine or more slots both builds read the same blocks.

## Share and order

The memo gives up its bytes before the cache evicts a block, so it takes no
memory from the cache. A sweep over `layered_` stacks with removals only sets the
share of the live-byte ceiling that it may hold. The sweep has four reads, 1, 4
and 16 images, 16 and 64 cache blocks, and ceilings from 64 KiB to 1,024 KiB in
steps of 16 KiB, which is 1,464 runs. Requests are the sum over the 899 runs that
every build completes. The build with no memo refuses one of the 900 runs that
complete before.

| Share of the ceiling | Runs that complete | Read requests | Refused, but complete without a memo |
| --- | ---: | ---: | ---: |
| Before | 900 | 1,646,007 | |
| No memo | 971 | 1,377,343 | 0 |
| An eighth | 1,097 | 1,085,732 | 4 |
| A quarter | 1,096 | 1,021,481 | 11 |
| A half | 1,108 | 1,011,165 | 0 |
| All of it | 1,108 | 1,011,165 | 0 |

A half is the least share that loses nothing. A smaller one starts over empty more
often and repeats lookups. Every refusal in the last column is a read of bound
reifiers over 16 images that needs request 8,193, where the request ledger
doubles its buffer and the ceiling has no room for that. In this sweep, no run
that completes before is refused with a memo of any share. That does not hold for stacks
without removals, which are not part of it, nor for every ceiling between its
steps, as the next section shows. With a half, 72 of the 899 runs make more
requests than before, because fewer lookups change which blocks were used last.

## Reads near the live-byte ceiling

A read that completes before can be refused at the same limits. The largest
measured case is the ordinary pattern over 16 images and a head, without removals
and with 64 cache blocks:

| Measure | Before / after |
| --- | ---: |
| Least live-byte ceiling that completes | 292,872 / 393,584 |
| Read requests with ample memory | 3,568 / 4,354 |
| Lookups by value with ample memory | 1,043 / 544 |

Fewer lookups change which blocks were used last, so more blocks are read again.
The request ledger doubles its buffer when it holds 4,096 requests. The read now
passes that number, and the ceiling must have room for the larger buffer.

The overall balance is in favor of the memo. A second sweep has 52 reads over 16
stacks with and without removals, 3, 8, 24 and 64 cache blocks, and 354 ceilings
from 24,000 to 1,595,736 bytes, which is 73,632 runs:

| Outcome | Runs |
| --- | ---: |
| Complete before | 31,062 |
| Complete after | 37,710 |
| Complete before and are refused after | 83 |

Of the 30,979 runs that complete in both builds, 882 make more requests than
before. The sum over all of them falls from 53,139,077 to 29,172,400 requests.
Every run that completes gives the same rows in the same order in both builds.

Two more costs apply under a tight ceiling:

- The memo is given up when a read or reservation needs its bytes. No fixed
  removal memo stands behind it, so later removal checks look terms up by value
  again. The ordinary rows of one image and a head, read with eight cache blocks,
  take 82 lookups before at every ceiling. After, they take 94 at 54,168 bytes, 86
  at 60,000 and 82 with ample memory. The least ceiling that completes rises from
  51,880 to 54,168 bytes, and at 56,208 bytes the read takes 108 requests in place
  of 72.
- The fixed charge of each operation is 184 bytes higher, 19,112 in place of
  18,928, so every read needs that much more before it reads its first block.

## Removal visibility

The `removal_visibility` row scans an ordinary stream of 1,024 rows with three
nonempty resident removal carriers and a newer reinsertion. No term except the
predicate and graph repeats, so most remembered translations serve one row.

| Measure | Before / after |
| --- | ---: |
| Million instructions | 174.72 / 121.12 |
| Allocation calls | 25,033 / 23,007 |
| Peak working bytes | 2,404,391 / 2,906,367 |

The memo is part of the higher peak. It is charged to the query's live-byte
ceiling, holds at most half of it, and is given up before a block is evicted or a
reservation is refused.

These counts do not establish an elapsed-time result or a throughput result for
Wasm.
