<!-- SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca> -->
<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# Org structural profile, version 1

## Terms and authority

A **source** is an absolute IRI of at most 8192 UTF-8 bytes that identifies
one notebook across revisions. A **revision** binds a source, a profile
and exact content. An **occurrence** is a zero-based position in a revision's
flat node sequence. An **authored ID** is the literal value of an ID property.
Only a unique ID owned by a heading permits ID lookup. Repeated titles
and IDs survive decoding. Use the source and revision together when
submitting a typed edit.

The caller supplies an absolute namespace ending in slash or hash, up
to 2048 bytes, and up to 256 ordered, distinct, case-sensitive task words
of 1 to 128 bytes without ASCII spaces, tabs or line endings. The three
positive u32 limits bound source bytes, occurrence count and heading level.
Frame fields with the shared little-endian length prefix. Hash with SHA-256.

| Identity | Preimage in order |
| --- | --- |
| Profile | Framed profile domain, framed namespace, each framed task word, then the three limits as little-endian u32 |
| Revision | Framed document domain, framed source, raw profile digest, raw content digest |

Use the registered Org domains in the [domain table](../hash/README.md).
Append the lowercase revision digest to `urn:purrdf:org:` for the revision
IRI. Append a hash and decimal ordinal to that IRI for each occurrence.
Preserve exact encoding and case in identifiers.

## Syntax and coverage

Accept UTF-8, including empty input, mixed LF, CRLF and CR, an initial
byte order mark and a final unterminated line. Line spans partition all
bytes. Ignore the initial byte order mark during recognition. A detail
occupies a half-open range inside the line. Preserve indentation,
punctuation and original endings even for unrecognized syntax.

Recognize unindented stars followed by a space as a heading. Its parent
is the nearest preceding open heading with fewer stars. Record the
level spelling, configured task word, priority cookie, title and individual
trailing tags. Recognize planning keywords on the immediately following
line. Preserve drawer and logbook boundaries and property keys and values.
A new heading closes the preceding drawer context. Recognize table rows,
numeric and bullet list items, checkboxes, bracket links, attachment links,
citations and active or inactive date-shaped timestamps with simple
repeaters. Timestamp recognition is lexical. Validate calendar semantics
in the calendar application.

The block opener determines its matching case-insensitive end keyword.
Treat every intervening line as opaque, through end of input for an
unterminated block. Never evaluate includes, links, macros, source blocks,
diary expressions or local variables. The profile provides structural
access to these forms and exact coverage for other syntax. It does not
implement an Org evaluator, inline markup nesting or a calendar engine.

## Exact carrier

Isolate one carrier in the default graph. Store provenance, annotations and
other documents separately. The following local terms use the supplied
namespace. Use RDF type for classes. Integers are canonical nonnegative
XSD integer spellings. All other literal values are XSD strings.

| Subject | Required facts |
| --- | --- |
| Revision | Type `Document`, `source` IRI, `profile` and `digest` as lowercase hexadecimal, `byteLength` |
| Occurrence | Type named by its public `Kind` variant, `ordinal`, `byteStart`, `byteEnd`, `parent` IRI, and one exact spelling |
| Physical line | Use `verbatim` for the spelling, including its ending |
| Detail | Use `value` for the spelling |

A root occurrence points to the revision. Descendants point to the
containing occurrence. Select the revision explicitly. Apply the kernel
cover law to physical lines and reparse the result. Require an exact match
against the entire regenerated projection. Reject missing, contradictory,
additional or named statements, including extra RDF 1.2 roles. Enforce
dataset admission at the caller boundary before opening the graph.

## Creation and edits

For a new notebook, supply an isolated graph with one `line` edge from
the source to each line resource. Each resource has exactly one RDF type
from the physical line kinds, one zero-based `ordinal` and one `value`
containing the spelling without a line ending. Use contiguous ordinals
in any statement order. An empty graph renders an empty document. Emit
one LF per line and reparse to verify every kind. Project the resulting
document to establish a revision.

For an existing revision, decode and analyze before applying an ordered
batch of `Edit` values. Supply the exact base revision, occurrence ordinal,
kind and new spelling. Preserve every byte outside selected fields. Reject
overlaps, out-of-order fields, line breaks, whole lines, IDs, property keys
and level edits. Require identical occurrence types and parents on reparse
and exact replacement spellings. Use a fresh draft for structural changes.
Retain the prior revision on any failure.
