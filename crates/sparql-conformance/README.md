<!--
SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
-->

# purrdf-sparql-conformance

`purrdf-sparql-conformance` is the native W3C SPARQL 1.0/1.1/1.2 conformance harness. It
loads manifest files, runs each case through `purrdf-sparql-eval`, and compares
the result against SPARQL Results, RDF result sets or canonical graph goldens.

The [interchange replay](interchange/README.md) grades both directions of
TriG and N-Quads exchanges with four independent peers. It uses the
native query engine, typed result readers, disagreement ledgers and
EARL reporter.

The frozen SPARQL 1.0 data-r2 import contains 482 standard cases across 29
group manifests and one separately supplied sort extension, every file under
its upstream name. The native inventory proves that discovering those 29 groups
executes every one of the 482 cases exactly once. The extension's one case,
`dawg-sort-11`, is graded on its own against the SPARQL 1.2 order, which RDF
1.2 term identity makes the only reachable one. The root `manifest.ttl` only
includes the 29 groups, so `discover` sorts it as an index: the runner checks
its members are discovered and never runs them through it. A native tripwire
accounts for every vendored file no upstream manifest lists.
[Provenance](suite/w3c-sparql10/PROVENANCE.md) records the upstream commit,
verbatim payload policy and license.

Literal comparison is exact, except that two numeric literals of the same
datatype compare by value. A case's `mf:requires` features are modelled: the
harness runs it with exactly the features it names and refuses a feature it does
not model. A passing ledgered fixture fails as XPASS. Only manifests explicitly
declaring `mf:LaxCardinality` admit the reduced multiplicity of REDUCED results.

## Source Map

| Module | Responsibility |
| --- | --- |
| `manifest` / `paths` | Discover and parse test manifests. |
| `run` | Execute a modeled case against the native evaluator, and register the harness's property-function relations (their tuples are read out of `suite/purrdf-property-functions/relations.ttl`). |
| `mode_restricted` | A harness relation declaring only the `bf` access pattern, so the suite reaches mode restriction, subsumption, and the feasibility reorder. |
| `compare` | Compare SELECT/ASK/CONSTRUCT outputs — and grade the diagnostic of a case whose `mf:result` is a `.err` file, which expects the run to be refused. |
| `rs_resultset` | Read the older corpus's Turtle and RDF/XML SELECT/ASK result sets, including explicit row indices and entirely unbound rows. |
| `service` | Resolve federated SERVICE cases through in-memory data sources. |
| `community` | Grade the community corpus's SPARQL and SHACL cases against the reviewed expectations, on the native routes and on an external engine's replies. |
| `engines` | Pin, acquire and invoke independent engines (Jena, pySHACL) as separate processes, serve their SERVICE requests from a loopback proxy and triage their disagreements. The `community-engines` binary runs it; `make community-engines` is the report-only lane. |
| `xfail` | Record expected failures as hard-accounted registry entries. |

## Checks

```bash
cargo test --locked -p purrdf-sparql-conformance
RUSTDOCFLAGS="-D warnings" cargo doc --locked --no-deps -p purrdf-sparql-conformance
make conformance
cargo test --locked -p purrdf-sparql-conformance --test community_conformance --test community_engines
```

The `community_engines` test needs no engine installed: it grades canned engine replies, the
SERVICE endpoint and the committed runs against the triage ledger.
