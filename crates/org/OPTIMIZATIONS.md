<!-- SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca> -->
<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# purrdf-org

Use `analyze` to inspect a notebook without allocating a dataset. Keep
the input alive while reading its borrowed slices. Physical lines and
their details share one indexed arena. Heading traversal uses an explicit
stack. Even a deeply nested outline drops without recursive destruction.

Choose `Limits` for source bytes, occurrences and heading depth. A short
line can carry many details. Enforce a separate admission limit on the
input dataset before decoding. Each occurrence adds six statements to
the five document statements. Exact verification holds the original
graph, reconstructed bytes and a second projection during comparison.

Batch disjoint edits in source order. A batch copies unchanged spans and
reparses once, then compares the reparse with the original in one pass
over the lines. A changed detail inside a line that has edited details
rescans the remaining edits, so a batch of many such edits costs time
quadratic in the batch size, bounded by the node limit. A sequence of individual edits reparses after each change.

The scanner finds the closing lines of blocks and drawers once per section
and keeps them in a sorted index, so an opener costs a binary search. A
document of many unclosed openers stays linear. The index holds one entry per
closing line of the current section and is dropped at the next heading.

An edit also checks authored IDs in one pass: it sorts the IDs of both
revisions and compares them by binary search.
