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
reparses once. A sequence of individual edits reparses after each change.
