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
trailing tags. A task word is followed by a space or the line end, not a tab. A
priority cookie directly follows the task word, or the stars when there is
none, and needs no separator after it. Org's element parser also finds a
cookie later in the title and drops the words before it from the title;
PurRDF reads a cookie only in that first position, so the title keeps every
word. Tags are the last word when it is two colons around tag characters and
colons, so `:a::b:` is the tags `a`, an empty one and `b`. A list counter
(`[@3]`, `[@a]`, `[@start:3]`) may precede a checkbox. A planning keyword,
in any letter case, starts the line after a heading and needs no separator
after its colon. A directive is `#+` followed by a name without whitespace
and a colon. Whitespace in these names is Emacs whitespace syntax. A table.el table (border lines of plus and dash
runs, closed by a border line) is table text, and a `#+begin:` line with a closing `#+end:` line is a dynamic block. A commented heading keeps `COMMENT` in its title. The other
Org elements (fixed-width lines, babel calls, horizontal rules, clocks) are
text or directives of the matching shape.
The classification table `tests/data/boundaries.tsv` records what Org reads for these
forms and is checked row by row. A tag character is an Emacs `[:alnum:]` character (Unicode 16.0 general
category Letter, Mark, `Nd` or `Nl`) or one of `_@#%`, so a combining mark
belongs to a tag and a superscript or enclosed digit does not. A drawer name
character is a word constituent of the Org mode syntax table, `-` or `_`; the
enumerated set, with the Emacs and Org versions it was read from, is in
the crate source. A priority cookie holds one ASCII
letter of either case or a number from 0 to 64 without a leading zero.
Preserve drawer and logbook boundaries and property keys and values.
A heading closes the preceding drawer context. A property drawer is
recognized only directly after a heading or its planning line, or at the
start of the zeroth section, optionally after comment lines and with no
blank line or other element before it; the same lines elsewhere form a
generic drawer without identities. Every line between the opener and the end
must be a property line, a name between colons followed by a space or the end of
the line; otherwise the whole drawer is generic. An ID in a zeroth-section drawer names
the document, not a heading. A property name is the first word between its first and last
colon; a link has a nonempty path without brackets and, if present, a nonempty
description that runs to the first closing pair. A comment has a space or the
line end after its hash. Recognize table rows,
numeric and bullet list items, checkboxes, bracket links, attachment links,
citations and active or inactive date-shaped timestamps with simple
repeaters. Timestamp recognition is lexical. Validate calendar semantics
in the calendar application.

A block or drawer is an element only when its closing line appears before
the next heading, as in the Org element parser. An opener without one
is plain text, and a heading line is always a heading. A block opener
determines its matching case-insensitive end keyword, and inside a drawer
the end keyword must precede the drawer's own end line. Treat every line
inside a block as opaque. An unclosed bracket, citation or date bracket
does not stop recognition of later forms on its line. Never evaluate includes, links, macros, source blocks,
diary expressions or local variables. The profile provides structural
access to links, and exact coverage for the other forms and all other
syntax: a macro is text and a local-variables block is comment lines. It does not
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
batch of `Edit` values. Supply the exact base revision. Three operations
exist.

| Operation | Effect |
| --- | --- |
| `Replace` | Replace the spelling of a detail, or the content of a line without its ending, by a value without line breaks. The occurrence has the stated kind and parses as that kind afterwards. |
| `Insert` | Insert whole lines before a line ordinal, or at the end when the ordinal is the node count. Each line states its kind. Its parent is the stated line, or an earlier line of the same insertion. |
| `Remove` | Remove one whole line of the stated kind with its ending. |

Edits are in source order and do not overlap. Every byte outside the edited
ranges is copied unchanged, including the line endings of untouched lines.
Inserted lines use the ending that precedes them, else the first ending, else
the last, else LF. Inserting at the end of a document whose last line has no
ending first appends that ending. A byte order mark stays first. A heading
replacement keeps the star count and re-derives its state, priority, title
and tags; clearing a keyword or cookie through its detail rewrites the line,
and the first text of an empty title or property value gains the separators
it needs. Levels, property keys and ID details are protected. An edit keeps
the authored ID of every surviving heading and the document's own
zeroth-section ID, which other documents cite as a stable identity, never makes an ID value repeat
and never leaves a heading with more than one ID. An empty ID names nothing
and may be filled. Reparse the result and
require untouched lines and details to keep their kind, parent and spelling,
and edited and inserted occurrences to parse as stated. Details of a replaced
line may differ. Use a new revision for further edits. Retain the prior
revision on any failure.

Fresh authoring is separate: it creates a document from a draft graph and
never edits an existing one.

## Errors

Every refusal has its own typed variant, and no diagnostic carries document
text. Each fault reports its semantic fields through the structured error
protocol: the field name, task word position, limit name, and the stated and
found kinds.

| Error | Distinguishes |
| --- | --- |
| Profile | namespace length, namespace suffix, task count, zero limit, empty, overlong, whitespace-bearing and repeated task words; an invalid namespace IRI is an IRI error |
| Identity | empty, missing, repeated and zeroth-section authored IDs |
| Edit | unknown ordinal, wrong kind, line against detail, protected field or level change, line break, overlap, wrong order, changed, repeated or doubled ID, restructured untouched syntax and misparsed edited syntax |
| Graph | named graph, reifier and annotation isolation; each missing, conflicting, mistyped or noncanonical field; cover, count and statement mismatches; and each draft rule |
| Utf8 | the native cause: valid prefix length, and an incomplete or an invalid sequence |
| Integer | the carrier field and the native parse cause, syntax or range |
| Limit | bytes, nodes, depth and source IRI length |
| Stale | a base revision or profile that differs from the document's |
