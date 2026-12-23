<!-- SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca> -->
<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# Rete interchange for published RDF snapshots

A `.rete` file holds an RDF dataset in one immutable file that the upstream
`rete` reader queries over HTTP range requests. This document defines how a
published PurRDF dataset becomes a `.rete` file, what that file does and does
not claim, and which upstream reader it is qualified against.

## Scope

The export in `purrdf_rdf::rete_export` defines the mapping, graph selection,
loss policy, loss report and publication metadata. The reader qualification
below uses a test-local loopback host. Its measurements cover that fixture
and host only.

The [site host](../crates/cli/README.md#query-exports) calls the exporter
through `purrdf_validate::site::Release::publish`. It reconstructs the
lossless dump of the entire approved projection and checks both the dump
and the external builder output against the approved receipt. It serves
`/published/<output_digest>.rete` under the same origin and grant as the
native publication. Each read passes through `HttpObject::reply`. Remove
the export from the policy and reload to withdraw its routes.

The [live site example](../crates/cli/examples/serve_sites/export.rs)
uses the qualified reader with an empty cache for each query. It records
requests through a loopback proxy that supplies the site's virtual host,
compares the answers with the selected fold and exercises withheld ranges
and withdrawal. Run it separately from the reader qualification.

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
- A triple term nests to at most `RETE_MAX_TRIPLE_TERM_DEPTH` levels; a deeper
  one is refused. Only the triple terms of selected statements are spelled and
  counted against the byte limit of the request.
- A refusal for storage (`ReteExportError::Storage`) keeps the allocation
  failure as its source.
- `ReteDump::metadata` states, for a built `.rete` file, the digest of the GTS
  snapshot, the audience, the mapping version, the selection, the digest of
  the dump and the digest of the `.rete` bytes.

## Serving an export

Compute `ReteBinding::gts_digest` over the original GTS bytes with BLAKE3.
Keep the binding and loss report under the same grant as their source.
Build the dump with the qualified reader and retain `dump.metadata(&rete)?`
with the resulting bytes. Assign an immutable URL such as
`/public/release-a/graph.rete` only when every byte is public.
Serve it as `application/octet-stream` with the quoted output digest as
its strong ETag. Bind `HttpObject::new(&rete, &metadata.audience)`.
Check the URL and the current grant for that audience on every request.
Use `Cache-Control: private, no-store` for a restricted audience.
Never mount a source archive, working directory or private dump under
the public export path. Publish new versions at distinct URLs because
the reader can issue multiple requests without a validator.

## Mapping

| RDF 1.2 | dump |
| --- | --- |
| default-graph statement | `s p o .` |
| named-graph statement | `s p o g .`, with `g` an IRI |
| blank node | `_:b<n>`, where `n` counts the blank nodes of the dataset in term order; the label is the same under every graph selection, and blank nodes that differ in segment or label stay distinct |
| typed literal | `"lexical"^^<datatype>` |
| language literal | `"lexical"@tag`, with `--ltr` or `--rtl` for a base direction; the tag is written in the lower-case form PurRDF reads, because the reader keeps the case it is given |
| triple term | `<<( s p o )>>` as an object, nested to at most `RETE_MAX_TRIPLE_TERM_DEPTH` (64) levels |
| reifier and annotation | the `rdf:reifies` and annotation statements that the snapshot projection already holds as ordinary statements |
| named graph with no statement | no spelling: a lossless request refuses it, a projection that accepts `EmptyNamedGraph` drops it and counts it |

The data model cannot hold a triple term in subject position, so the mapping
has no class for it.

## Qualified reader

| | |
| --- | --- |
| Upstream | `caviri/rete`, tag `v0.8.1`, commit `4ac63d138981bbf541a25714918a73a146ffad34` |
| Reader | the `rete` command built unmodified from that commit with `cargo build --release --locked -p rete-cli` |
| Interchange contract | the upstream `docs/SPEC.md` and `docs/cli.md` at that commit: RDF 1.2 N-Quads, triple terms `<<( s p o )>>`, base directions, named graphs; the file the reader builds carries format version byte `0x08`, which the body of the specification describes, while its header table (section 4.1) still lists `0x07` as the version written |

The qualification case is `crates/rdf/tests/rete_qualification.rs`. It is
ignored in an ordinary run because it needs the upstream binary:

```text
PURRDF_RETE_CLI=/path/to/rete PURRDF_RETE_WORK=/path/to/empty/dir \
    cargo test -p purrdf-rdf --test rete_qualification -- --ignored
```

Three cases run, each from an empty cache against a local range host, and
compare the rows with PurRDF's answers over the published dataset. The first
exports a dataset with a named graph, blank nodes, nested triple terms and a
private neighbouring graph. The second exports six corpus datasets and compares
every statement in the default and the named graphs; between them they hold
typed literals, language literals, base directions, a reifier with its
annotation, nested triple terms, blank nodes and named graphs. The third
withholds ranges.

| Query | Result |
| --- | --- |
| named graph, default graph, multi-pattern join, triple-term pattern, triple-term count | rows equal PurRDF's |
| empty result | no rows on both sides |
| graph listing | the selected graph only |
| private neighbour | the published dataset has rows; the reader returns none. The case also searches the `.rete` bytes for the neighbour's IRIs, but that is no evidence of privacy, because the reader stores its term list compressed, with shared prefixes written once, so a term can be present while its full spelling is not; the graph listing and the neighbour query carry the check |

Observed reader behaviour, recorded in `report.txt`, `report-shapes.txt` and
`report-missing.txt` of the work directory:

- The reader keeps a language tag in the case it is written in (`EN-us` is
  answered as `EN-us`). PurRDF reads the tag in lower case, so the export
  writes it that way and the answers agree; the case checks both.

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

Hosts that fail to serve a range, each against a 441,356-byte file:

| Host | Reader outcome |
| --- | --- |
| serves the first range and answers `404` to every later one | a query the first range answers is answered correctly; a query that needs another range exits with `a range request failed ... results would be incomplete`, after repeated attempts at the failing range |
| answers `416` to every range | exits with `HTTP 416` after one `HEAD` and a second attempt at the opening range, and no rows |
| answers `206` with the right headers and half the body | exits with `response body closed before all bytes were read` after 3 attempts, and no rows |

A host that serves every range gets the right count from the same file.

## Unsupported and not claimed

- A blank node as a graph name. The export writes it under a selection of all
  graphs, but no case runs the reader on it.
- A plain string literal written bare as `xsd:string`. The export writes it
  that way, but no case runs the reader on it.
- A named graph with no statement. The dump has no spelling for it.
- Any claim that a `.rete` file is authenticated, signed or covered by a
  proof of the snapshot.
- Any reader other than the one in the table, and any other upstream format
  version.
- Deployment at a public endpoint. The qualification exposes only the
  selected `.rete` bytes on a local URL.
