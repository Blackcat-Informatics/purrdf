<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# RDF interchange replay

All four peers preserve the six TriG statements and drop the explicit
empty graph on export. The same graph name without any declaration means
something different in a dataset. The replay checks the full inventory
and compares every returned dataset with a second fixture that omits
only the empty graph.

Run from the workspace root with a new output directory.

```sh
cargo run --locked -p purrdf-sparql-conformance --bin community-engines -- \
  replay-interchange crates/sparql-conformance/interchange .stage/interchange-report
```

[Wire images](wire.json) SHA-256 `03e81b5473aee2d3905bcf544f1770292c73ce3f3442d83c3a0e05b3f7659d2c`
holds 103 UTF-8 strings. Decode each JSON string without appending a newline.
The replay runs the native parser, serializer, query evaluator and comparison
on the captured exchanges. It rejects any change to a sent byte before
grading the peer's recorded answer. It writes `records.json` and `earl.nt`
for the peers. Of the 72 peer observations, 50 match. These comprise
38 of 48 query answers, 12 of 16 announcements and none of the eight
complete datasets. The remaining observations are 16 mismatches, two
malformed results and four unsupported inputs.

[N-Quads images](n-quads.json) SHA-256 `9698965f55e01f6aae5227f8e7ee75a3d284a2b953f297f373fe84d1d60e0e1b`
holds 68 additional UTF-8 strings. The native sender binary has SHA-256
`da3907ee332baa90bd7fc4e5d09c1b5e88de8f0697ae216d4acb32d6606220c1`.
The separate `n-quads/` reports grade the projected dataset and the
same queries against the [projection ledger](n-quads-triage.json).
All eight projected datasets match, including RDF4J exports that begin
with `VERSION "1.2"`. Of the 48 query answers, 38 match. RDF4J and
Comunica each return true for both absent graph names in both directions.
RDF4J also returns two malformed results.

The native `controls.json` report grades the four strict grammar refusals
as intended rejections. Its separate projection control checks that
PurRDF's current N-Quads output, saved as `projection.nq`, preserves
exactly the populated graphs and records the empty graph loss.
A completed replay requires the [disagreement ledger](triage.json) to
match every observed disagreement exactly. The EARL report retains failed
observations even when the ledger accounts for them.

## What each direction measures

The original `scope-empty.trig` fixture shares a blank node and one reifier
IRI across two named graphs. Each graph binds that IRI to a different
statement with a different note. The first contains a nested unasserted
triple term. The notes exercise mixed-case language tags and base direction.
The third graph is empty. `scope.trig` and `scope.nq` express the projection
onto the two populated graphs. N-Quads names graphs only on statement
rows. The native loss code is `empty-named-graph-dropped`. N-Triples and
Turtle carry one graph. Of these four formats, only TriG can carry the
complete fixture. The replay tests both directions in TriG and repeats
them in N-Quads with the projected input. Turtle and N-Triples participate
only in the announcement probes.

* In `pur-first`, PurRDF reads and writes the input. The peer reads
  those bytes, answers the six queries and exports the dataset. PurRDF
  reads the returned bytes and repeats the queries.
* In `peer-first`, the peer first reads and exports the original as
  `original`. PurRDF reads that export and sends the same format back. The peer
  answers the same queries and exports its resulting dataset.
* The keys under each peer and direction give the exact `sent`, `returned`
  and query response bytes. The native sender for TriG is PurRDF
  `3978e7b9ce6066995b48e68595675c9bd5270e83`.

Each pair gives the ASK answers for the empty and absent graph, respectively.
Only the first TriG column carries the explicit empty graph to the peer.
In the second TriG column the first export has already dropped that graph.
Both N-Quads columns measure only the populated graphs.

| Receiver and adapter | TriG PurRDF first | TriG peer first | N-Quads PurRDF first | N-Quads peer first | Ordered graph notes |
| --- | --- | --- | --- | --- | --- |
| Expected | true, false | false, false | false, false | false, false | Both rows |
| Jena 6.2.0 RIOT and ARQ | false, false | false, false | false, false | false, false | Both rows |
| RDF4J 6.1.0 Console memory store | true, true | true, true | true, true | true, true | Invalid direction in each run |
| Comunica query and N3 actors 5.6.1 with N3 2.13.12 | true, true | true, true | true, true | true, true | Both rows |
| Oxigraph through pyoxigraph 0.5.14 Store | false, false | false, false | false, false | false, false | Both rows |

The ASK for an asserted inner triple is false throughout. The bag query
returns four identical rows with an unbound second cell. The ordered
query sorts by distinct graph IRIs, so there are no ties. The CONSTRUCT
graph has one blank node with two edges to the graph names. The
`oracle/` entries hold the native answers on the full dataset. The
projection changes only the empty graph ASK. RDF4J writes `--ltr` in
place of `ltr`. The typed result reader reports a direction-token refusal.

The receiver probes `version.ttl`, `version.trig`, `version.nt` and
`version.nq` use the matching syntax announcements. Every peer accepts
`@version` in the Turtle and TriG fixtures. Jena and Oxigraph refuse
`VERSION` at the start of both line formats. Their refusal messages remain
in the captures. The other peers and PurRDF accept both line fixtures.

The dataset oracle uses a single global blank-node mapping and the full
canonical line sequence. The identity is `nested-refinement-labelling/1`,
presentation `line-sequence/1`, BLAKE3-256 with derive-key context
`nested-refinement-labelling 1 lines`. The full digest starts with
`b6590db5`, the projection with `04210d6c`. The replay checks both
complete values. The [independent RDFC-1.0 replay](../../../docs/CONFORMANCE.md#canonical-n-quads-peer-replay)
compares canonical N-Quads on its own admitted domain.

## Reproduce peer observations

Use a fresh directory per receiver and direction. Set `wire` to the
absolute path of the wire images and `adapters` to the adjacent
`adapters` directory. Set `key` to the peer and direction, for example
`jena/pur-first`. To obtain the initial peer export, extract
`scope-empty.trig` directly instead of the sent image.

```sh
mkdir inputs
jq -jr --arg k "$key/sent" '.[$k]' "$wire" > inputs/scope-empty.trig
for q in empty absent asserted bag scope shared
do
  jq -jr --arg k "$q.rq" '.[$k]' "$wire" > "inputs/$q.rq"
done
for ext in ttl trig nt nq
do
  jq -jr --arg k "version.$ext" '.[$k]' "$wire" > "inputs/version.$ext"
done
```

For the projected exchange, keep the six queries and use `n-quads.json`
for the sent image. Save that image as `inputs/scope.nq`. For the initial
export extract `scope.nq` from `wire.json`. Use the N-Quads file in
ARQ and RIOT with `--output=nquads` for RIOT. Use the same input in
Console and export to `returned.nq`.

Run the announcement probes separately from the exchange. For each
version file select the matching input and output format in RIOT or
use a fresh RDF4J repository and the matching file extension for both
load and export. The Python and JavaScript adapters select by extension.

Use [community acquisition](../../../corpora/community/engines/README.md)
for Jena and its JDK. Run `riot --output=trig inputs/scope-empty.trig`
and `arq --data=inputs/scope-empty.trig --query=inputs/bag.rq --results=json`.
Repeat ARQ for each query, selecting `--results=nt` for the graph result.
RIOT and ARQ use the same version. The graph result includes Turtle prefixes.

Use the [RDF4J SDK](https://download.eclipse.org/rdf4j/eclipse-rdf4j-6.1.0-sdk.zip)
with archive SHA-256 `e3ce9f36e512b0935618281e7a9ae1ad927aa3c064e52a08ae15638c5f67a9db`
on Temurin 25.0.5.1+2. In Console, create a memory repository named
`probe` and select strict evaluation mode. Run the following commands.

```text
open probe
load inputs/scope-empty.trig
export returned.trig
sparql INFILE="inputs/bag.rq" OUTFILE="bag.srj"
sparql INFILE="inputs/empty.rq"
sparql INFILE="inputs/absent.rq"
sparql INFILE="inputs/asserted.rq"
sparql INFILE="inputs/scope.rq" OUTFILE="scope.srj"
sparql INFILE="inputs/shared.rq" OUTFILE="shared.nt"
```

For Oxigraph install the CPython 3.13 manylinux 2.28 x86-64 wheel
for [pyoxigraph 0.5.14](https://pypi.org/project/pyoxigraph/0.5.14/)
with SHA-256 `28055a09ebdbb0b65af8c52dbf89d472cfae15336d6254004f1c4f839bb27bdb`.
For Comunica copy the two npm manifests and the JavaScript adapter
to the fresh directory. The lock pins the query engine, input
`@comunica/actor-rdf-parse-n3`, output `@comunica/actor-rdf-serialize-n3`
and the N3 store. The manifest overrides `domutils` to 4.1.2, because the
HTML parser the query engine requires admits only versions with published
advisories; the adapter reads no HTML. Each adapter uses the corresponding
host API.

```sh
python3 -B "$adapters/oxigraph_probe.py" oxigraph-output
cp "$adapters"/package*.json "$adapters/comunica_probe.cjs" .
npm ci --ignore-scripts --no-audit --no-fund
node comunica_probe.cjs comunica-output
```

## Specification revisions

The dataset contract is [RDF Concepts](https://www.w3.org/TR/2026/CRD-rdf12-concepts-20261116/#dfn-dataset-isomorphism).
The syntax revisions are [TriG](https://www.w3.org/TR/2026/WD-rdf12-trig-20261126/),
[Turtle](https://www.w3.org/TR/2026/WD-rdf12-turtle-20261218/),
[N-Triples](https://www.w3.org/TR/2026/CR-rdf12-n-triples-20261222/) and
[N-Quads](https://www.w3.org/TR/2026/WD-rdf12-n-quads-20261218/).
The answer contracts are [SPARQL Query](https://www.w3.org/TR/2026/WD-sparql12-query-20261211/#defn_evalGraph)
and [JSON Results](https://www.w3.org/TR/2026/WD-sparql12-results-json-20261217/#select-encode-terms).
