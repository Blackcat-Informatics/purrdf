<!-- SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca> -->
<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# Independent engines for the community corpus

The community corpus ([the corpus contract](../SPEC.md)) is run through two
independent engines, each pinned by digest. A disagreement with the reviewed
expectation is recorded with a triage that names where the fault lies and the
specification clause that decides it. The lane is report-only: it is outside
`make check`, and a disagreement never fails it.

| Engine | Pinned as | Reaches |
|---|---|---|
| Apache Jena 6.2.0 on Temurin 21.0.12+8 | archive SHA-256 in [pins.json](pins.json), Apache signature and release keys verified | SPARQL 1.1 over RDF 1.2, SHACL Recommendation of 20 July 2017 |
| pySHACL 0.40.1 with RDFLib 7.6.0 and OWL-RL 7.6.2 | [hash lock](pyshacl-requirements.lock), installed with hashes required | SPARQL 1.1 over RDF 1.2, SHACL Recommendation of 20 July 2017 |

Nothing of either engine is stored in this repository. The acquisition fetches
every artifact into a new directory, refuses any byte that does not have its
pinned SHA-256, verifies the Jena release signature against the pinned signer and
installs the Python packages only from the lock. The host needs `curl`, `tar`,
`gpg`, `uv`, `timeout`, a system Python and network access to the pinned origins.
The pinned JDK is a `linux-x86_64` artifact.

## Running it

```sh
make community-engines
```

The lane builds `community-engines`, acquires the engines into
`target/community-engines/engines`, runs every applicable case and profile and
writes `target/community-engines/results`. The two steps are also available
directly:

```sh
community-engines acquire corpora/community/engines NEW_ENGINE_DIRECTORY
community-engines run corpora/community NEW_ENGINE_DIRECTORY \
  corpora/community/engines/triage.json NEW_OUTPUT_DIRECTORY
```

Both output directories must not exist. The acquisition builds the engines in a
`.NAME.staging` directory beside `NAME` and renames it into place only after
`identity.json` and `engines.json` are written, so a failed acquisition leaves
no engine directory; it removes the staging directory and reports a removal
failure beside the failure that caused it. The run exits nonzero only when it
cannot complete or when the triage ledger fails to account exactly for the
disagreements observed.

## What an engine is asked

An engine adapter is a process that reads one JSON request from standard input
and writes one JSON reply to standard output. The request carries only inputs: the
operation kind, the profile, absolute paths and base IRIs of the data, shapes or
query, and the `host:port` of a loopback HTTP proxy. The reply is raw evidence: a
SPARQL Results JSON document, a validation report as N-Triples with the
source graphs and the blank-node correspondence, an inference delta, a refusal
with its stable reason, `unsupported`, or a crash. The adapters
([Jena](shims/JenaAdapter.java), [pySHACL](shims/pyshacl_adapter.py)) never read an
expected result. Comparison, capability decisions and the EARL report belong to
the runner, which grades with the same report, bag and blank-node-bijection
graders as the native routes.

SERVICE requests reach a loopback endpoint through the engine's ordinary HTTP
proxy settings: the runner sets every proxy variable (`http_proxy`, `https_proxy`
and `all_proxy` in both cases) to the endpoint and removes `no_proxy`. The endpoint
answers a declared endpoint IRI from that endpoint's independently parsed document
and refuses every other IRI with a 403. This is proxy routing, not a network
sandbox: an engine that ignores its proxy settings is not stopped by the runner.

An engine declares the profiles and the operations it implements in
`engines.json`. An execution under a profile or of an operation it does not
declare is recorded as unsupported, counted apart from passes and failures, and
not sent to the engine. An `unsupported` reply to a declared profile and
operation is a disagreement, not an unsupported execution. Both engines
implement the Recommendation of 20 July 2017 and no dated draft, so every
execution under the 18 September 2026 draft is unsupported for both. Jena does
not declare the SHACL-AF rules operation, so the two rule cases are unsupported
for Jena.

Seven of the 79 cases (the six `admission-*-draft` cases and `quoted-focus-optional`)
exist only under the 18 September 2026 draft. Neither engine is sent any of them;
their executions are recorded as unsupported, so the lane says nothing about how
either engine treats them.

## Results

[runs](runs) holds one directory per engine:

| File | Content |
|---|---|
| `records.json` | one graded record per execution: expected and observed outcome and reason; a failure carries the digest of its normalized difference as its artifact |
| `evidence.json` | the normalized difference behind each digest, with its case and profile |
| `earl.nt` | the same verdicts as EARL assertions, one subject per profile and surface |
| `scoreboard.txt` | executions passed, failed and unsupported per profile |
| `run.json` | the engine, the corpus digest and the identity of what ran |

The difference of a report is the lines only one side holds: the triples of each
result, listed under the result's position, and each link from a blank node of the
report to the source node it stands for, described by that node's named neighbours.
Results and other subjects are ordered by their blank-free content and then by
their canonical blank labels, computed with each link attached; blank nodes are
numbered by first occurrence in that order. The difference of a result bag is the
stated mismatch and the canonical N-Quads of the produced rows in the encoding the
comparison uses. A refusal or a crash keeps its stated mismatch.
Every blank node of a report, including one that occurs only inside a triple term,
has a canonical label, and the lister refuses a report in which one has none.
Text of the form `_:label` inside a literal, such as an engine's result message
naming its focus node, is listed with the canonical label when `label` is a blank
node of the report and as written otherwise. Two
answers that differ only in the labels an engine minted or in the order it wrote
them list the same in the cases the listing tests cover: a shared blank node in a
bag, results that share a nested blank node, and a blank node inside triple terms.

The corpus digest `corpusSha256` is the SHA-256 over the catalog, every suite
inventory and the review index, each named by its path and followed by its own
SHA-256. The identity in `run.json` holds the digests of `pins.json`, the lock,
both archives, the adapter that ran for each engine, each engine's launch
description (its program and every argument, each followed by a NUL) and the two
shim sources. The runner refuses to start when an adapter file or a launch
description in the engine directory is not the one the acquisition recorded. The Python adapter is copied into the engine directory, so an
edit to the source in this repository after acquisition does not change what runs.
A reused engine directory is verified on every run.

The test `every_recorded_run_is_triaged` ties each recorded run to the ledger, to
the digest of the corpus it was taken against, and to the committed pins,
lock and shims, so a run that no longer matches them fails.

## Triage

[triage.json](triage.json) holds one entry per decision. An entry names the engine,
the profile, the cases it covers, a classification, the specification clause that
decides it and the rationale. Each case carries the digest of the difference the
run observed:

- `purrdf-defect`: PurRDF departs from the clause.
- `engine-defect`: the engine departs from the clause.
- `specification-allowed`: the clause permits both behaviours.

The runner refuses a run in which a disagreement has no entry, a case has two
entries, an entry names a case that did not disagree, an entry's digest is not the
difference observed, or the ledger holds an engine that has no run. A disagreement is any
supported execution whose observed outcome is not the reviewed expected outcome.
PurRDF passes every execution of the corpus under its own routes, so each
disagreement here is a difference between an engine and the reviewed expectation.

## Licences and provenance

The engines run as separate processes and none of their code enters this
repository. Apache Jena is Apache-2.0, the Temurin JDK is GPL-2.0 with the
Classpath exception, pySHACL is Apache-2.0, RDFLib is BSD-3-Clause and OWL-RL
carries the W3C Software Notice and License. Sources and digests are recorded in
the repository's provenance document.

The adapters are the only non-Rust code of the lane. Each carries a `Why not Rust`
comment: only a JVM process can call Jena, and only a Python process can call
pySHACL and RDFLib.

## Adding an engine

Write an adapter that follows the request and reply protocol above, pin its
artifacts by digest in `pins.json`, extend the acquisition to install and describe
it in `engines.json`, run the lane and add a triage entry for each disagreement.
