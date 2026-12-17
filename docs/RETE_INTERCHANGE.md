<!-- SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca> -->
<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# Rete interchange for published RDF snapshots

A `.rete` file holds an RDF dataset in one immutable file that the upstream
`rete` reader queries over HTTP range requests. This document defines how a
published PurRDF dataset becomes a `.rete` file, what that file does and does
not claim, and which upstream reader it is qualified against.

## Contract

- The native GTS snapshot stays the authenticated publication. A `.rete` file
  is a separately addressed representation derived from it. It carries no
  signature, no coverage claim and no proof of the snapshot, and no consumer
  may read one into it.
- The export takes a dataset the publication already filtered for its audience
  and an explicit graph selection (`GraphSelection`). It never reads an
  unselected graph into the output. A selection that names a graph the dataset
  does not declare is refused.
- `purrdf_rdf::rete_export::export_rete_dump` writes RDF 1.2 N-Quads and
  `rete build` builds the `.rete` file from them. The mapping is
  `RETE_MAPPING_VERSION`; a change to the bytes the export writes changes it.
- A lossless request refuses any shape the dump cannot spell. A projection
  names every class of loss it accepts in a `ReteLossPolicy`, and the
  `ReteLossReport` counts what was dropped, with the language tags and
  statements the snapshot reading had already folded.
- `ReteDump::metadata` states, for a built `.rete` file, the digest of the GTS
  snapshot, the audience, the mapping version, the selection, the digest of
  the dump and the digest of the `.rete` bytes.

## Mapping

| RDF 1.2 | dump |
| --- | --- |
| default-graph statement | `s p o .` |
| named-graph statement | `s p o g .`, with `g` an IRI or a blank node |
| blank node | `_:b<n>`, where `n` counts the blank nodes of the dataset in term order; the label is the same under every graph selection, and blank nodes that differ in segment or label stay distinct |
| typed literal | `"lexical"^^<datatype>`, with `xsd:string` written bare |
| language literal | `"lexical"@tag`, with `--ltr` or `--rtl` for a base direction |
| triple term | `<<( s p o )>>` as an object, nested to any depth |
| reifier and annotation | the `rdf:reifies` and annotation statements that the snapshot projection already holds as ordinary statements |
| named graph with no statement | no spelling: a lossless request refuses it, a projection that accepts `EmptyNamedGraph` drops it and counts it |

The data model cannot hold a triple term in subject position, so the mapping
has no class for it.

## Qualified reader

| | |
| --- | --- |
| Upstream | `caviri/rete`, tag `v0.8.1`, commit `4ac63d138981bbf541a25714918a73a146ffad34` |
| Reader | the `rete` command built unmodified from that commit with `cargo build --release --locked -p rete-cli` |
| Interchange contract | the upstream `docs/SPEC.md` and `docs/cli.md` at that commit: RDF 1.2 N-Quads, triple terms `<<( s p o )>>`, base directions, named graphs, stored format version `0x08` |

The qualification case is `crates/rdf/tests/rete_qualification.rs`. It is
ignored in an ordinary run because it needs the upstream binary:

```text
PURRDF_RETE_CLI=/path/to/rete PURRDF_RETE_WORK=/path/to/empty/dir \
    cargo test -p purrdf-rdf --test rete_qualification -- --ignored
```

It exports a published dataset with a named graph, blank nodes, nested triple
terms and a private neighbouring graph. It builds the `.rete` file, serves it
from a local range host, runs `rete sparql-url` from an empty cache and
compares the rows with PurRDF's answers over the whole published dataset.

| Query | Result |
| --- | --- |
| named graph, default graph, multi-pattern join, triple-term pattern, triple-term count | rows equal PurRDF's |
| empty result | no rows on both sides |
| graph listing | the selected graph only |
| private neighbour | the published dataset has rows; the reader returns none, and the neighbour's IRIs are absent from the `.rete` bytes |

Observed reader behaviour, recorded by the case in `report.txt` of its work
directory:

- A file smaller than the first range, 3,246 bytes here, is read in one
  request `Range: bytes=0-131071` and the whole file is transferred.
- A 441,356-byte file answers a single lookup in one such request of 131,072
  bytes.
- The reader sends no conditional header (`If-Range`, `If-Match`,
  `If-None-Match`) and does not use the `ETag` the host sends. A host that
  replaces the file between two ranges of one read is not detected through a
  validator; the reader's content digest is its only check.
- A host that ignores `Range` and answers `200` with the whole file gets the
  right answer. The reader reports the 131,072 bytes it kept, while the host
  transferred the whole file (441,356 bytes). The transferred size, not the
  reader's report, is the cost on such a host.

## Unsupported and not claimed

- A named graph with no statement. The dump has no spelling for it.
- Any claim that a `.rete` file is authenticated, signed or covered by a
  proof of the snapshot.
- Any reader other than the one in the table, and any other upstream format
  version.
- The range host of the snapshot publication. The qualification serves the
  file from its own host; the file served is the exported `.rete` only, and no
  GTS working file is reachable from it.
