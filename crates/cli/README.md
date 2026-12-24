<!--
SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
SPDX-License-Identifier: CC-BY-4.0
-->

<p align="center">
  <a href="https://github.com/Blackcat-Informatics/purrdf">
    <img src="https://raw.githubusercontent.com/Blackcat-Informatics/purrdf/main/docs/purrdf-logo.svg" alt="PurRDF logo" width="120" height="120">
  </a>
</p>

# `purrdf` — the PurRDF command-line interface

[![License](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0%20OR%20MulanPSL--2.0-blue.svg)](https://github.com/Blackcat-Informatics/purrdf/blob/main/LICENSE-MIT)
[![Repository](https://img.shields.io/badge/repo-Blackcat--Informatics%2Fpurrdf-181717.svg)](https://github.com/Blackcat-Informatics/purrdf)

`purrdf` is the native RDF 1.2 command-line tool of the PurRDF toolkit. It is a
thin, deterministic shell over the same engines the library exposes — the native
text/XML/JSON codecs, the pack container, the SPARQL 1.2 evaluator, and the
entailment closures — so anything the CLI does, it does with byte-for-byte the
same behavior as the Rust, Python, WebAssembly, and C surfaces.

The command runs file pipelines and hosts a signed release.

| Subcommand | Pipeline |
|---|---|
| [`geo`](#geo) | execute a geographic scalar, batch, conversion, cover or point-index request |
| [`convert`](#convert) | transcode RDF between syntaxes and the native pack container |
| [`yaml-source`](#yaml-source) | export YAML presentation as RDF and reconstruct its exact source bytes |
| [`query`](#query) | evaluate a SPARQL query over an RDF or pack data source |
| [`serve`](#serve) | serve selected site assets from an independently authorized release |
| [`snapshot-query`](#snapshot-query) | certify public shards and return SPARQL evidence |
| `update` | atomically apply a SPARQL UPDATE to an RDF source |
| [`reason`](#reason) | materialize an entailment regime's closure over a source graph |
| [`entails`](#entails) | decide whether a premise entails a conclusion, or answer a pattern's certain answers |
| [`consistency`](#consistency) | decide whether an OWL-Direct ontology has a model at all |
| [`validate`](#validate) | validate a data graph against a SHACL shapes graph |
| [`shex`](#shex) | validate RDF nodes against a ShEx 2.1 schema through a query shape map |
| [`describe`](#describe) | extract a resource's Symmetric Concise Bounded Description |
| [`project`](#project) | materialize a deterministic graph/tabular USTAR carrier |
| [`lift`](#lift) | reconstruct RDF from a strict bidirectional carrier |
| `pack` | verify a pack container's full canonical integrity |
| `shacl` | write, certify and inspect a prepared SHACL shapes product |
| [`rules`](#rules) | run SHACL 1.2 rules or a SPARQL 1.2 RL rule set and write the inference graph |
| [`node-expr`](#node-expr) | evaluate one SHACL node expression against a focus node |
| [`shapes lint`](#shapes-lint) | certify a shapes graph: loader verdict, `shacl-shacl.ttl` results, function bindings |

A single global flag, [`--loss-ledger`](#the-loss-ledger), surfaces the
machine-readable loss record for a conversion, projection, or lift.

> **This tool mints no vocabulary.** PurRDF is a carrier, not an ontology: every
> IRI in your data is yours. The `example.org` IRIs below are illustrative
> fixtures only.

## Installation

`purrdf` is a native-only binary (it memory-maps pack files, so it is never built
for `wasm32`). Build it from the workspace:

```sh
cargo build --release -p purrdf-cli
# the binary is `purrdf`:
./target/release/purrdf --help
```

## Formats

Nine native RDF syntaxes plus the native pack container are accepted anywhere a
format is named (`--from`, `--to`, `--results-format`, or inferred from a path):

| Token | Syntax | Filename extensions |
|---|---|---|
| `turtle` (`ttl`) | Turtle | `.ttl` |
| `trig` | TriG | `.trig` |
| `ntriples` (`nt`) | N-Triples | `.nt` |
| `nquads` (`nq`) | N-Quads | `.nq` |
| `rdfxml` (`rdf`, `xml`) | RDF/XML | `.rdf`, `.xml` |
| `trix` | TriX | `.trix` |
| `hextuples` (`hext`) | HexTuples | `.hext` |
| `jsonld` (`json-ld`) | JSON-LD | `.jsonld` |
| `yamlld` (`yaml-ld`) | YAML-LD | `.yamlld` |
| `pack` | PurRDF pack container | `.purrpck`, `.pack` |

**Format inference.** When `--from`/`--to` is omitted, the format is inferred
from the path's extension. An explicit `--from`/`--to` always wins over the
extension.

**stdin/stdout.** A path of `-` reads from stdin or writes to stdout. Because `-`
has no extension, it **requires** an explicit `--from` (for input) or `--to` (for
output). `convert` defaults both `IN` and `OUT` to `-`.

**The pack container.** A pack is PurRDF's native, lossless RDF 1.2 container. On
disk it is opened **read-only and memory-mapped**, verified end-to-end
(`verify_pack`, fail-closed), and handed to the engine zero-copy — no intermediate
materialization for `convert` passthroughs, `query`, or serialization. A pack
arriving on stdin is read into a buffer and verified the same way. A `pack → pack`
`convert` is a verified byte passthrough (no decode/re-encode churn).

## `geo`

```text
purrdf [--geo-profile PROFILE.json] geo [INPUT] [OUTPUT]
```

Execute a version-one geographic JSON request through the shared geographic
engine. Both positional paths default to `-` for stdin and stdout. Coordinates
are exact decimal strings. The default profile supplies standard `CRS84`
longitude/latitude coordinates and `WGS84` metric execution.

```sh
printf '%s\n' '{"version":1,"operation":"distance","a":{"longitude":"0","latitude":"0"},"b":{"longitude":"1","latitude":"0"}}' | purrdf geo
purrdf --geo-profile profile.json geo request.json response.json
```

The first request returns `111319.490793` in `result.metres`, together with its
identity and certificate. A profile explicitly supplies other coordinate
references, axis orders and named conversion chains; `--geo-profile` also applies
to `query` and `update`. For example, EPSG:4326 latitude/longitude input requires
an explicit registration. The [geographic profile and request specification](../../docs/GEO-PROFILE.md)
defines scalar, batch, geometry, hierarchy and reusable point-index records.

Success exits 0. A semantic refusal or invalid request record writes its canonical
JSON error to the selected output and exits 1. An operational failure, including
precision, work or memory exhaustion, exits 1 and preserves its original cause on
stderr without a response document. This keeps incomplete computations from
appearing as completed geographic results.

## `convert`

```text
purrdf convert [--from <F>] [--to <F>] [--base <IRI>] [--entailment <R>] [--import <IRI>=<FILE>]...
               [--canonical] [IN] [OUT]
```

Transcode a source into a target syntax or the pack container.

- `--from <F>` / `--to <F>` — input/output format overrides; inferred from the
  `IN`/`OUT` extension when omitted.
- `--base <IRI>` — base IRI for resolving relative IRIs while parsing, also
  threaded into the serializer as its base.
- `--entailment <R>` — materialize a regime's closure **in memory** before
  serializing (see [`reason`](#reason) for the seven regimes and their inputs).
- `--rules <FILE>` — the RIF-in-XML rule document `--entailment rif` runs;
  required by that regime and a usage error for any other.
- `--max-stored-facts <N>` / `--max-join-steps <N>` — the evaluation limits
  `--entailment` runs under, exactly as on [`reason`](#reason); each requires
  `--entailment`.
- `--import <IRI>=<FILE>` — repeatable; resolves one `owl:imports` of the premise
  (the merged sources) to a local document, exactly as on [`reason`](#reason), so
  `--entailment` closes the whole imports closure. Requires `--entailment`.
- `--canonical` — emit the canonical line-sequence N-Quads document instead of `--to`.
  Canonical output is **always** N-Quads, so `--canonical` overrides (and lets you
  omit) `--to`.

Transforms compose in a fixed order: entail first, then canonicalize.

```sh
# Turtle → N-Triples, formats inferred from the extensions.
purrdf convert people.ttl people.nt

# JSON-LD on stdin → Turtle on stdout (explicit formats required for `-`).
cat people.jsonld | purrdf convert --from jsonld --to turtle - -

# Pack a graph into the native lossless container, then unpack it.
purrdf --canonical-search unlimited --canonicalization-receipts canonicalization.json convert people.ttl people.purrpck
purrdf --canonical-search unlimited --canonicalization-receipts canonicalization.json convert people.purrpck restored.trig

# Emit canonical line-sequence N-Quads (no `--to` needed; canonical is always N-Quads).
purrdf --canonical-search unlimited --canonicalization-receipts canonicalization.json convert --canonical people.ttl people.nq

# Materialize the RDFS closure, then canonicalize it.
purrdf --canonical-search unlimited --canonicalization-receipts canonicalization.json convert --entailment rdfs --canonical people.ttl closure.nq

# Resolve relative IRIs against a base while converting.
purrdf convert --base http://example.org/ data.ttl data.nt
```

## `snapshot-query`

Run `purrdf snapshot-query request.json` to certify public P10 files and
return the [SPARQL witnesses](../rdf/README.md#sparql-witnesses) on standard
output. Supply a trusted JSON request with each field exactly once,
including the fields in each file record. This command reads every named file
and certifies every publication from its source. Relative paths resolve
in the working directory. The C interface takes the same request with
caller-owned buffers.

- `history` is the authorized 32-byte history identifier in lowercase hex.
  `projection` selects `visible` or `whole`.
- `files` lists the set first and its members next. Each record names the
  publication `file` and its original `source`. Pin the publication commit
  with `publication` and the source commit with `state`, both in lowercase hex.
- `query` holds the SPARQL text. `mode` selects `core`, `accelerator` or
  `required`. Use an empty `pages` array for core reads. For descriptors
  list consecutive groups of kind, graph rank, predicate rank and parameter
  as integers. Use kind 3 for statistics, 5 for domains, 6 for ordered
  values and 7 for paths. Graph zero selects the default graph. The
  parameter gives the frequency limit for statistics and the value kind
  for ordered values. Set it to zero for domains and paths.
- `workspace` bounds the range cache in bytes and `max_output` bounds
  the JSON result in bytes. The command uses finite GTS read defaults.
  Tagged integers in the response use decimal strings. Bytes use hex.

Both `snapshot-query` and `serve` use finite GTS read limits even without
`--gts-safe-read`. Override `encoded-input-bytes`, `items`,
`total-decoded-bytes` or `work` with `--gts-read-limit RESOURCE=MAX`.
The byte ceiling applies separately to the request and its combined file
inputs, or to the site archive and each export's combined source files.
Reloads retain the same limits. Site policy ceilings still apply.
Snapshot queries also accept `encoded-frame-bytes`, `decoded-frame-bytes`,
`metadata-entries` and `rows`.

## `serve`

```text
purrdf serve yoursocial.gts --policy host.json --port 8080
```

The listener binds IPv4 loopback. Port zero selects an available port.
Supply an independent policy and a single signed registry 3 Files segment.
The command checks every mount, including disabled ones, before accepting
traffic. It extracts no files and invokes no guest code.

### Origin and trust boundary

Terminate TLS at a trusted reverse proxy. Validate the authority against
the TLS origin and pass the exact lowercase host and original path. Use a
distinct registrable domain for each application and another for the personal
data server. Sibling subdomains can share cookies. Check public suffixes
in deployment policy. The listener only checks exact names and rejects
parent and child pairs. Give each browser application its own client ID and
host-only secure cookies. Keep identity, consent and signing services on
separate host-owned domains. Strip cookies, authorization and
forwarding headers. Disable shared caching, URL rewriting and compression.
Each public request uses the `public` grant. Private requests require Unix
domain sockets. Give each grant a fresh socket path in an absolute, trusted
directory accessible only to the service account. Authenticate each request
before proxying it to that socket. Access to the socket grants the role.
No forwarded header chooses a role. Remove stale socket names only after
the previous listener has stopped.

The public listener and each private listener handle up to four connections
each. Limit connections per origin at the proxy and buffer responses there
to isolate slow clients. Each connection has one five-second deadline from
acceptance through the last response write. Send one HTTP/1.1 GET or HEAD per connection. Use exactly one
Host field and at most one of each conditional or range field. Send no
request body. The server refuses service worker installation and denies
unknown host, path and audience combinations without a validator. It sets
a same-origin content policy and never emits a cookie.

### Host configuration

Supply a closed JSON record of at most 1 MiB. Repeated fields are invalid
at every level. All hex fields use lowercase.

- `public_key` holds the trusted composite public key in hex. `shapes` holds
  the Turtle SHACL contract. `max_body` bounds one response in bytes.
- `channels` lists records with `grant` and `socket`. Use an empty list for
  public-only operation.
- `policy` names `sha256` of the complete archive, `publisher` as the P6 key
  identifier, `commit` as the final commit identifier, `release` as the
  manifest IRI, `max_archive` and `max_staged` in bytes, `vocabulary` and
  `mounts`. The staged limit counts distinct site and client bodies.
- `vocabulary` maps `mount`, `origin`, `request`, `root`, `entry`, `client`,
  `file`, `media`, `algorithm`, `length` and `digest` to distinct predicate IRIs.
- Each mount gives its `iri`, logical `origin`, requested role `request`,
  lowercase ASCII DNS `authority` or null for a disabled mount, `root` and `entry` IRIs,
  `default_document` and `static_only` as booleans, a `client` pin and
  a `files` list. Only public sites with `static_only` set to true
  may share a client. Their content policy disables scripts.
  Use a fully specified host without a trailing dot or an IP address.
  Internationalized domain labels use their validated ASCII form, such as
  `xn--p1ai`.
  Each file gives one ASCII `leaf` and a `pin`. A pin contains `iri`,
  `media`, P4 `digest` and byte `length`. Only a declared default document
  exposes the entry at `/`.

For a sealed segment set `segment_id` to its hex key identifier. Pipe the
32 raw key bytes from protected storage to standard input at startup. Omit
`segment_id` for unsealed operation. Send one ASCII `r` byte on that pipe
after replacing the archive and policy, followed by the next 32 key bytes
for a keyed listener. A rejected candidate leaves the current routes active.
Restart for a change of listener, key mode or response limit. End of input
disables control while HTTP service continues.

### Query exports

Use the optional `exports` array to grant read access to complete projected
datasets. Select a source containing only the approved graph scope. Each
record supplies the following fields.

- `authority` and `audience` must match an enabled mount and role.
- `source` names a registry 3 file. Pin the file with `source_sha256`,
  its selected commit with `state` and the projected graph scope with
  `dataset`. Set `variant` to `visible` or `whole`. The latter includes
  suppressed lines and requires independent approval of those lines.
- `descriptors` lists page families in the four-integer groups
  used by [snapshot queries](#snapshot-query). Publications also accept
  `[1, 0, 0, 0]` for labels and `[2, 0, 0, 0]` for token postings.
  Use one group per kind or an empty array for the core layout.
  By default all requested families are required. Set `required` to
  false to publish them as accelerators. A missing posting then leaves
  the core answer intact. A required query reports incomplete coverage
  and identifies the missing block. Core reads skip the catalog.
- To partition a public export, supply `shards` with a positive
  `page_records` limit and nonempty `partitions` in ascending SPOG
  order. Each partition supplies its own `source`, `source_sha256`
  and `state` under the same `variant`. Give its exclusive `upper`
  bound as four global ranks in subject, predicate, object and graph
  order. Use graph rank zero for the default graph and `[]` for the
  last bound. Supply `blank_map` as alternating local and global
  blank positions starting at zero in ascending local order. Use
  `[]` for a member without blanks. The host checks complete coverage
  against the projected dataset before it activates any member.
- `max_bytes` caps the sum of source reads and separately caps the combined
  output representations including discovery. Each decoded frame has
  a 1 MiB ceiling.
- To include Rete, supply `rete` with a local builder output `path` and
  the qualified builder's `mapping_version`, `dump_digest` and
  `output_digest`. Both digests use BLAKE3. The host reproduces the
  lossless dump and checks the bytes against the approved receipt.

Retrieve `/published/<state>.<variant>.current.json` on the authorized
origin. It names the `publication` pin, `gts` digest and byte `length`.
Each entry in `members` provides these same fields and the local `state`.
Repeated intervals that use one member share a single discovery entry.
Each export counts that member once, even if a second export uses it.
For the selected object and each member, fetch
`/published/<gts>.gts` with that digest. When `metadata` is present,
fetch `/published/<metadata>.json` and use its `output_digest` for
`/published/<output_digest>.rete`. Each digest identifies the exact
representation bytes. Pin the quoted digest with If-Match on every GET.
The current record can change on reload. Omit an export to revoke its
routes for new requests. An admitted request finishes on the release
it selected.

Run the [site example](examples/serve_sites.rs) separately with Chromium on
PATH. Build the cold range reader with
`cargo build --locked -p purrdf-validate --example gts_snapshot_http`.
Set `PURRDF_GTS_READER` to that executable,
`PURRDF_RETE_CLI` to the [qualified reader](../../docs/RETE_INTERCHANGE.md),
`PURRDF_BIN` to the absolute path of the built command and
`PURRDF_SITE_EXAMPLES` to a private scratch directory containing
`sites-r1.gts`, `sites-r2.gts`, `sites-conflict.gts`, `sites.json` and
`validator.bin` from the
[pinned application inputs](../../PROVENANCE.md). Run
`cargo run --locked -p purrdf-cli --example serve_sites`.

## `query`

```text
purrdf query --data <file|pack> [--base <IRI>] [--entailment <R>] [--results-format <FMT>]
             [--fuel <N>] [--deadline <D>] [--max-answers <N>] [--max-intermediate-cells <N>]
             [--max-scratch-bytes <N>] [--max-remote-requests <N>] [--max-live-bytes <N>]
             [--no-ceiling] [--explain] [--path-relation <SPEC>]... [--xpath-regex <PROFILE>] '<SPARQL>'
```

Evaluate a SPARQL 1.2 query over a data source. The source is opened as a view (a
pack is queried **zero-copy**); the query text and the parsed data both resolve
relative IRIs against `--base`.

- `--data <file|pack>` — the data source (format inferred from its extension).
- `--base <IRI>` — base IRI applied to both the data parse and the query text.
  Without it, a file input resolves relative references against its own
  RFC 8089 `file://` retrieval IRI (RFC 3986 §5.1.3); stdin has no retrieval
  IRI, so a relative reference there is a hard error (`iri-relative-no-base`)
  unless the document declares a base or `--base` supplies one. An explicit
  `--base` always wins over the retrieval IRI; an in-document directive wins
  over both.
- `--path-relation <SPEC>` — register a **path-witness** property function,
  callable from predicate position as
  `?start <IRI> ( ?end ?pathId ?len ?step ?node ?edge )`. Unlike a property
  path, which answers only with the endpoint pair, it binds the derivation:
  one row per hop, with `?edge` the traversed statement as an RDF 1.2 triple
  term, so `GROUP BY ?pathId` with `ORDER BY ?step` reassembles the whole walk
  inside the query. `SPEC` is semicolon-separated `key=value` pairs —
  `iri=IRI;forward=IRI;inverse=IRI;min-hops=N;max-hops=N;max-paths-per-seed=N;max-expansions=N;mode=walk|shortest`
  — where `forward`/`inverse` may each repeat (at least one must appear) and
  every other key is mandatory. Supply both the relation IRI and the traversal
  bounds explicitly. `mode=walk` enumerates every simple-prefix witness and
  `mode=shortest` yields one shortest witness per reachable pair. Write `\;`
  for a literal semicolon inside an IRI. The flag is repeatable, is accepted
  by `update` too (snapshotted from the pre-update dataset, the state a
  `WHERE` clause matches), and beside `--entailment` the step is snapshotted
  over the closure the query is answered over.
- `--entailment <R>` — reconstruct an owned dataset, materialize the regime's
  closure in memory, and run the query over **the closure** (a pack is rebuilt for
  this; the zero-copy path is used only without `--entailment`).
- `--rules <FILE>` — the RIF-in-XML rule document `--entailment rif` runs;
  required by that regime and a usage error for any other.
- `--results-format <FMT>` — the result serialization (default `json`).
- `--xpath-regex <PROFILE>` — evaluate `REGEX` and `REPLACE` under a dated
  native XPath pattern law; see
  [Dated XPath pattern laws](#dated-xpath-pattern-laws---xpath-regex).

The **result shape** selects which half of `--results-format` is legal:

- **SELECT / ASK** produce solutions / a boolean → a SPARQL-results format:
  `json`, `xml`, `csv`, `tsv`.
- **CONSTRUCT / DESCRIBE** produce a graph → one of the nine RDF syntaxes
  (`turtle`, `trig`, `ntriples`, `nquads`, `rdfxml`, `trix`, `hextuples`,
  `jsonld`, `yamlld`).

A shape/format mismatch (e.g. SELECT solutions with `turtle`, or a CONSTRUCT graph
with `csv`) is a hard runtime error (exit 1). Results always go to stdout.

A **quad-template `CONSTRUCT`** (`CONSTRUCT { GRAPH ?g { … } }`, or the
whole-template `CONSTRUCT GRAPH <iri> { … }` shorthand) narrows that further. Only
six of the nine RDF syntaxes can carry a graph name — `trig`, `nquads`, `trix`,
`hextuples`, `jsonld`, `yamlld`. The other three (`turtle`, `ntriples`, `rdfxml`)
have no named-graph construct, and the single-graph serializers **drop** every
graph-scoped statement rather than folding it into the default graph. So a result
carrying any named graph, asked for one of those three, is a **usage refusal (exit
2)** whose stderr names the graphs, the format, and the quad-capable alternatives —
never a well-formed document silently missing what the query asked for. A mixed
template (default-graph triples plus named-graph quads) is refused as a whole for
the same reason; a result with only default-graph statements — every SPARQL 1.1
`CONSTRUCT`, every `DESCRIBE` — serializes to `turtle` unchanged.

### Execution governors

Six flags bound what one query is allowed to cost. Each is optional and each bounds
exactly the dimension it names; a dimension no flag names carries no ceiling, and a
query with no governor flag runs the ungoverned path unchanged. A governed run is
*metered*: a dimension no flag names is still charged, against a ceiling no run can
reach, so a `--deadline` is noticed inside a long-running operator as well as between
operators, and the trip report prints it as `unbounded`. `--no-ceiling` declines the
metering too — no ceiling and no accounting — and combines with `--deadline`; it is
refused (exit 2) beside a numeric ceiling or `--explain`.

| Flag | Bounds | Unit |
|---|---|---|
| `--fuel <N>` | abstract execution steps | the engine's charge schedule (`--explain` prints it) |
| `--deadline <D>` | wall-clock **evaluation** time | count+unit components over `ms`, `s`, `m`, `h` — `750ms`, `30s`, `1m30s`, `2h` |
| `--max-answers <N>` | the query form's **answer sequence** | solution rows for SELECT; **output statements** — triples plus RDF 1.2 reifier bindings and annotations — for CONSTRUCT/DESCRIBE |
| `--max-intermediate-cells <N>` | the largest intermediate bag | cells (`rows × columns`) |
| `--max-scratch-bytes <N>` | the per-query scratch arena | bytes |
| `--max-remote-requests <N>` | `SERVICE` requests | requests |
| `--max-live-bytes <N>` | evaluator workspace held live at once by a `SELECT` | bytes; the receipt reports the peak, and a lower ceiling stops with an incomplete answer |

Every ceiling is **inclusive**, so `0` is a valid one that trips at the first charge.
`--max-answers` is an operational ceiling and never `LIMIT`: `LIMIT` is query
semantics and applies before the cap is tested. `--max-intermediate-cells` is also
checked against the planner's *estimate* before evaluation begins, so a plan
predicted to exceed it is refused rather than started. On a raw query, `--deadline`
starts after the data and query have been read and parsed; with `--entailment`, it also
covers closure materialization. The evaluator observes it at operator entry and exit,
at logical charge points, and around a federated request; it is not a timeout on the
process. `--max-remote-requests` is
enforced and reported like any other ceiling, and this binary configures no
federation source, so a `SERVICE` clause fails — or, under `SILENT`, is the join
identity — before it can be charged.

**A tripped governor is not a failure.** The run did exactly what it was told, so it
exits **3** rather than 1, and it writes three things:

- **stdout** — the answers the run certified, in the requested `--results-format`, as
  a *well-formed document of that format*. `purrdf query … | jq` keeps working across
  a trip.
- **stderr** — the deterministic governor report: `tripped` (the governor), `detail`,
  `answers` (`certain` / `at-most` / `withheld`), `positional-prefix`, and the whole
  `consumed`/`limit` vector, one line each.
- **exit 3** — the only thing a shell can test to learn that the document on stdout is
  a partial answer.

The partial status is never marked in-band, because a marker would corrupt the
SPARQL-Results stream (or require inventing a non-W3C extension to four
serializations). `answers certain` licenses the rows as answers; `answers at-most`
licenses only the negative reading; `answers withheld` means no bound survived the
plan, so the command prints no rows. A `barrier` line identifies the algebra
operation that prevented a bound. The result may still contain answers.

`--entailment` accepts the same six flags. Every numeric ceiling bounds the SPARQL
evaluation over the completed closure. `--deadline` additionally reaches closure
materialization through its stop signal: a stopped closure returns no model and no
query result, while a completed closure is evaluated through the ordinary governed
query outcome. Numeric ceilings deliberately do not truncate a reasoning closure.

### Dated XPath pattern laws (`--xpath-regex`)

`--xpath-regex <PROFILE>` selects the law every pattern the run decides is
evaluated under. Six subcommands take it: `query` and `update` (SPARQL `REGEX`
and `REPLACE`), [`validate`](#validate) (`sh:pattern` with its `sh:flags`, and
`REGEX`/`REPLACE` in SHACL-SPARQL targets, constraints and functions),
[`shex`](#shex) (string-facet `PATTERN`s), [`rules`](#rules) (`REGEX`/`REPLACE`
in a `sh:SPARQLRule`, a SHACL-AF function, a node expression or a SPARQL 1.2 RL
filter or assignment, and `sh:pattern` in a rule's condition) and
[`node-expr`](#node-expr) (`sh:pattern` in a filter shape, and `REGEX`/`REPLACE`
in a function call or a SPARQL-based expression). [`shapes lint`](#shapes-lint)
does not: it certifies a shapes graph without compiling or matching any of its
patterns, so the flag is not offered there. `rules --check` evaluates nothing
and refuses the flag. `PROFILE` is a law's stable, edition-dated name:

| `PROFILE` | Law |
|---|---|
| `xpath-2.0-2010-12-14` | XPath and XQuery Functions and Operators 2.0 (Second Edition), 14 December 2010 |
| `xpath-3.1-2017-03-21` | XPath and XQuery Functions and Operators 3.1, 21 March 2017 |

Both laws admit backreferences (`^(a)\1$` matches `"aa"`); only 3.1 admits
non-capturing groups (`(?:…)`) and the `q` flag. The name is matched exactly —
no case folding, abbreviation or undated alias — and any other value is a usage
error (exit `2`) listing the accepted names. Without the flag, the
compatibility pattern engine runs exactly as before; it rejects backreferences.

A pattern the selected law does not define is handled as any invalid pattern
is on that surface: an expression error in SPARQL (so `REGEX` leaves a `BIND`
unbound and a `FILTER` drops the row), a finding of the declaring shape in
SHACL, and a failed facet in ShEx. The native law runs under its production
resource limits — a finite bound on the pattern's source bytes and on every
compiler, matcher and replacement resource. A pattern or match that exceeds one
is an **operational** refusal, never a non-match: the run fails (exit `1`)
naming the refused resource (for example `xpath-pattern-bytes`), `query` writes
no answers, `update` applies nothing and writes no dataset, `validate` and
`shex` write no report, `rules` writes no graph and `node-expr` no output.

```sh
# A backreference, which the compatibility engine refuses.
purrdf query --data people.ttl --xpath-regex xpath-3.1-2017-03-21 \
  'SELECT ?p WHERE { ?p <http://example.org/code> ?c FILTER(REGEX(?c, "^(.)\\1")) }'

# Validate every sh:pattern under the 2.0 law.
purrdf validate --shapes shapes.ttl --xpath-regex xpath-2.0-2010-12-14 data.ttl
```

### `--explain`

`--explain` prints what the engine does with the query and what it costs — the charge
schedule it was priced under (with the profile's identity and digest), one line per
algebra node with the planner's estimate beside the cardinality that materialized, the
cost-based join orders, and the per-dimension consumption — *instead of* the answers,
the way `EXPLAIN` replaces a result set. The output is byte-deterministic for a given
query, dataset and build. It is a plain-text rendering on stdout, so `--results-format`
— which names how *answers* serialize, and an explanation has none — does not apply to
it.

It **evaluates** the query to produce that, under the metering profile: every counter
engaged at a ceiling nothing can reach. That is why it refuses a governor flag or
`--entailment` (exit 2) rather than accepting one it cannot honor — a ceiling it
reported but did not enforce would be worse than no ceiling at all.

```sh
# Cap the answer sequence; read the certified prefix and the reason it stopped.
purrdf query --data people.ttl --max-answers 100 --results-format json \
  'SELECT ?p ?name WHERE { ?p <http://example.org/name> ?name }' > page.json
case $? in
  0) echo "complete" ;;
  3) echo "partial — see the governor report above" ;;
esac

# Bound a query three ways at once.
purrdf query --data people.ttl --fuel 5000000 --deadline 30s --max-intermediate-cells 1000000 \
  'SELECT * WHERE { ?s ?p ?o }'

# Explain the plan and its charge ledger instead of answering.
purrdf query --data people.ttl --explain \
  'SELECT ?name WHERE { ?p <http://example.org/knows> ?q . ?q <http://example.org/name> ?name }'
```

```sh
# SELECT → SPARQL Results JSON (the default).
purrdf query --data people.ttl \
  'SELECT ?name WHERE { ?p <http://example.org/name> ?name }'

# ASK → CSV.
purrdf query --data people.ttl --results-format csv \
  'ASK { ?p <http://example.org/name> "Alice" }'

# CONSTRUCT → Turtle (a graph result serialized through an RDF syntax).
purrdf query --data people.ttl --results-format turtle \
  'CONSTRUCT { ?p <http://example.org/label> ?name } WHERE { ?p <http://example.org/name> ?name }'

# Query a pack zero-copy (mmap'd, verified, no materialization).
purrdf --canonical-search unlimited --canonicalization-receipts canonicalization.json query --data people.purrpck --results-format tsv \
  'SELECT * WHERE { ?s ?p ?o } LIMIT 10'

# Query the RDFS closure rather than the raw graph.
purrdf query --data people.ttl --entailment rdfs \
  'SELECT ?type WHERE { <http://example.org/alice> a ?type }'
```

## `reason`

```text
purrdf reason --regime <R> [--rules <FILE>] [--max-stored-facts <N>] [--max-join-steps <N>]
              [--import <IRI>=<FILE>]... [--from <F>] [--to <F>] [--base <IRI>] [IN] [OUT]
```

Materialize an entailment regime's closure over the source graph and write it out.

- `--regime <R>` — the entailment regime to close under.
- `--rules <FILE>` — the RIF-in-XML rule document `--regime rif` runs; required by
  that regime and a usage error for any other (see below).
- `--max-stored-facts <N>` / `--max-join-steps <N>` — the evaluation limits of the
  `rdf`, `rdfs`, `owl-rl` and `d` regimes: the facts each graph's store may hold
  (default 4194304) and the candidate solutions the rules may enumerate (default
  1048576). A run past either fails (exit 1) naming the limit, the numbers and
  the flag, and writes no closure; a run inside them writes the closure larger limits
  would. `convert --entailment` takes the same two flags.
- `--from <F>` / `--to <F>` — input/output format overrides; inferred from the
  `IN`/`OUT` extension when omitted. `IN`/`OUT` default to `-` (stdin/stdout); a
  path of `-` has no extension, so it **requires** the matching explicit
  `--from`/`--to`.
- `--import <IRI>=<FILE>` — repeatable; resolves one `owl:imports` of the premise
  to a local document, followed transitively (see below). `--from` and `--base`
  apply to each `--import` document too.
- `--base <IRI>` — base IRI for the input parse, also threaded into the serializer.

**The premise is its `owl:imports` closure.** OWL 2 defines an ontology's imports
closure to *be* the ontology, so `reason` (and `convert --entailment`) close the
premise merged with every document its `owl:imports` name. **PurRDF fetches
nothing**: each `--import` pair resolves one ontology IRI to one local document. An
`owl:imports` no pair resolves, that does not name the premise document itself
(its `file://` retrieval IRI or `--base`), and whose ontology the premise does not
already hold, is refused by name (exit 1), with the pair that resolves it — never
closed as a smaller premise. A pair the closure never reaches is a usage error
(exit 2): it would be read and never used; when the premise does state that
`owl:imports` on a node that anchors nothing, the refusal says so. The imports read
are the ones `entails` and `validate` read (see [`entails`](#entails)). The report
of a run whose imports were resolved states `boundary ontology-import-resolved`. A
premise that imports nothing, with no pair, runs exactly as before — a pack over its
zero-copy view.

| `--regime` | Meaning | `--rules` |
|---|---|---|
| `simple` | Simple entailment (a faithful copy of the source) | — |
| `rdf` | RDF entailment | — |
| `rdfs` | RDFS entailment | — |
| `owl-rl` | OWL 2 RL entailment | — |
| `d` | Datatype entailment: Simple plus the five `dt-*` rules of OWL 2 Profiles §4.3 Table 8 | — |
| `owl-direct` | The SHOIQ(D) hypertableau's query-independent augmentation | — |
| `rif` | RIF-Core entailment under the rule document `--rules` names | **required** |

`rdfs` fires 18 of the 18 RDF + RDFS patterns; `owl-rl` fires all 78 rules of
OWL 2 Profiles §4.3 Tables 4–9. That is *rule-table coverage*, which is not
entailment conformance: on this vendored W3C corpus of OWL 2 RL entailment tests
this chase scores
**27 of 27 positive and 23 of 23 negative**, the latter meaning no unsoundness was
found. Both numbers are true and stating only the first is an overclaim; see
[`docs/CONFORMANCE.md`](https://github.com/Blackcat-Informatics/purrdf/blob/main/docs/CONFORMANCE.md).

One further rule fires under `owl-rl` that no specification table states:
`ext-eq-diff-sym`, symmetry of `owl:differentFrom`. It is counted in neither
number above, and every report names it on an `extension` line, so a run whose
conclusions must be strictly normative can be filtered from the report itself.
The per-rule table is generated from the library's own API and drift-guarded:
[`docs/book/src/entailment-rules.md`](https://github.com/Blackcat-Informatics/purrdf/blob/main/docs/book/src/entailment-rules.md).

**`--rules <FILE>` is a regime's own input, not an option.** `rif` entails under
the *caller's* rule set, which PurRDF does not declare, so it requires a normative
RIF-in-XML rule document; every other regime's rule table is the specification's,
so passing `--rules` to one is a **usage error** (exit 2) rather than a silently
discarded argument. The pipeline refuses `Import` directives inside the
document and reads only explicitly supplied files.

`owl-direct` needs no flag, and that is a statement rather than an omission. Its
extra input is a *query's* class expressions; `reason` and `convert` transform a
document and have no query, so what runs is the query-independent augmentation —
the classification, the realization, the entailed role assertions and the
`owl:sameAs` identifications the tableau decides about the ontology's own named
terms.

`convert --entailment` and `query --entailment` share this resolver and accept
`--rules` identically.

```sh
# Materialize the RDFS closure and write it as N-Triples.
purrdf reason --regime rdfs people.ttl closure.nt

# OWL 2 RL closure from stdin to stdout (explicit formats required for `-`).
cat ontology.ttl | purrdf reason --regime owl-rl --from ttl --to nt - -

# Every regime materializes, including the two `entails` refuses.
purrdf reason --regime owl-direct people.ttl out.ttl
echo $?   # 0
```

## `entails`

```text
purrdf entails --regime <R> --premise <FILE> (--conclusion <FILE> [--verify] | --pattern <FILE>)
               [--import <IRI>=<FILE>]... [--report[=PATH]] [--from <F>] [--base <IRI>] [OUT]
```

Decide a question about a premise, rather than compute everything it entails.

`reason` and `entails` are the two halves of entailment and neither is the other.
`reason` builds a **closure** — everything the premise entails, as a document —
which is what you want if you are going to ask many questions of one premise.
`entails` decides **one** question, and that is not the membership test in that
closure it looks like: a conclusion's blank nodes are existentials that have to be
*mapped*, an inconsistent premise entails everything, and a failure to find a
mapping means nothing at all unless the rule set is complete for the premise it
ran on. A conclusion can also be entailed while appearing nowhere in the closure
— see the mechanisms below.

- `--regime <R>` — the regime to decide under (see the refusal note below).
- `--premise <FILE>` — the premise document, or `-` for stdin.
- `--conclusion <FILE>` — a conclusion **graph**. The answer is a verdict.
- `--verify` — re-decide the warrant of an `entailed` verdict **without running a
  reasoner**, adding `warrant` and `verified` lines. Requires `--conclusion`.
- `--pattern <FILE>` — a **basic graph pattern**: N-Triples with `?name` (or
  `$name`) in any position, the **predicate** included. The answer is its *certain
  answers* — the substitutions the premise entails the pattern under, not the ones
  that happen to be in one closure. A pattern is not an RDF document, so its bytes
  go to the boundary untranscoded and `--from` says nothing about it. A predicate
  variable is projected like any other, and under `owl-rl` it also renders a
  `limit`: it ranges over the whole predicate vocabulary, including the schema
  predicates and the constructs the mechanisms beyond the rule table decide, and the
  closure the rows are drawn from holds neither. The one slot that admits no
  variable is a literal's **datatype**: `"5"^^?d` asks for a binding in a position
  that holds an IRI rather than a term, and is refused by name.
- `--import <IRI>=<FILE>` — repeatable; resolves one `owl:imports` the premise
  declares to one local document (see below).
- `--report[=PATH]` — the reasoning certificate, as `reason --report`.
- `--from <F>` / `--base <IRI>` — the input format override and parse base for the
  premise, the conclusion and every `--import` document.

`--conclusion` and `--pattern` conflict and exactly one is required. The answer
goes to `OUT` (default stdout) and the certificate to `--report`, so the two never
mix even when `OUT` is `-`.

**Three verdicts, never two.** `entailment not-entailed` is a *proof* — the
procedure was complete for this premise, so the absence of a mapping is the
absence of an entailment — and `entailment undecided` is what an incomplete
procedure says instead. Collapsing the second into the first would turn a
limitation of the library into a false statement about your data.

**Six mechanisms, and the answer names the one that reached it.** The first line
of every answer is `mechanism <name>`:

| `mechanism` | Reaches |
|---|---|
| `strict-table` | The regime's own rule table, run once. The only mechanism a `not-entailed` can carry: refuting needs the completeness half of a theorem, and only the table has one. |
| `refutation` | A **negative fact** (`owl:differentFrom`, membership in an `owl:complementOf` class). No head in OWL 2 Profiles §4.3 Tables 4–9 has that shape, so the seventeen `false`-concluding rules decide it instead. |
| `freeze` | A **schema axiom** (a property characteristic, an inclusion). Theorem PR1 of [OWL 2 Profiles §4.3](https://www.w3.org/TR/owl2-profiles/#Reasoning_in_OWL_2_RL_and_RDF_Graphs_using_Rules) (the completeness theorem for the OWL 2 RL rule table) claims completeness only for *assertional* conclusions, so an absent schema triple is not a fact about the premise — and that holds for an inclusion too, which Table 9's `scm-*` rules do conclude. |
| `comprehension` | An **anonymous class expression** the conclusion names, under the RDF-Based comprehension conditions. |
| `reflexivity` | A conclusion's **self-loops**, read off the premise's `owl:ReflexiveProperty` typings. `owl:ReflexiveProperty` is outside the OWL 2 RL syntax. |
| `data-range` | A **containment between value spaces** (`xsd:byte ⊑ xsd:short`), which no join over triples can discover. |
| `composite` | Two or more of the above, folded over one conclusion — a conclusion graph is a conjunction, so it can need a lane per half. The `constituent` lines name which. |

None of the five beyond `strict-table` adds a rule: `rules()`, `implemented()` and
`extensions()` are untouched by all of them, and a `reason` closure is byte-for-byte
what it was.

**Five regimes, and the other two are refused by name.** `--regime` takes the same
seven spellings `reason` does, because the accepted set is one vocabulary across
the binary. This question is served by five of them. `owl-direct` is directed by a
*query's* class expressions and `rif` entails under the *caller's* rule document,
and "premise, conclusion, regime" carries neither — so both are refused, naming
the regime (exit 1), rather than answered under a weaker regime and labelled with
the one you asked for. Both still **materialize**: `purrdf reason --regime
owl-direct` and `purrdf reason --regime rif --rules FILE` carry the input each is
defined by.

**`--import <IRI>=<FILE>` is configuration, not a fetch.** OWL 2 defines an
ontology's imports closure to *be* the ontology, so a premise carrying an
`owl:imports` this command was not handed is a different premise from the one you
asked about. **PurRDF fetches nothing and mints no vocabulary**, so each pair
resolves one ontology IRI to one local document; an `owl:imports` no pair resolves,
that does not name the premise document itself (its `file://` retrieval IRI or
`--base`), and whose ontology the premise does not already hold (`<X> a
owl:Ontology`, `<X> a sh:ShapesGraph`, or an `owl:versionIRI` naming it), is
refused by name (exit 1) rather than treated as an empty document, and a pair the
premise's closure never reaches is refused as unused (exit 2), as `validate` refuses
one. The `owl:imports` read are the ones `shapes lint` and `validate` read: on the premise
document's own IRI, on an `owl:Ontology` header, on a `sh:ShapesGraph`
(`sh:RulesGraph` and subclasses included), or on a node naming one of those as
its `owl:versionIRI`; an `owl:imports` on any other node — one that is only a
`sh:DataGraph` among them — is a premise triple. A
malformed pair (no `=`) is a usage error (exit 2) rather than a skipped import. The
IRI is everything before the *first* `=`.

**One stdin.** The premise, the question and each `--import` document may each be
`-`, and at most one of them may be: a process has a single standard input, so two
documents reading it would each get part of one. Two is a usage error naming both.

**No document flags.** `--loss-ledger` records what a conversion dropped and
`--jsonld-options` configures an RDF serializer; `entails` writes a verdict, so
both are refused (exit 2) rather than silently doing nothing. The documents it
reads cross into the boundary's N-Quads — the syntax that carries named graphs, the
RDF 1.2 statement layer and literal base direction — so that crossing loses nothing
from any of the nine, and a realized drop is refused rather than recorded.

```sh
# Does the ontology entail the conclusion under OWL 2 RL?
purrdf entails --regime owl-rl --premise ontology.ttl --conclusion claim.ttl
# mechanism strict-table
# entailment entailed

# A negative fact: entailed, and nowhere in the closure.
purrdf entails --regime owl-rl --premise family.ttl --conclusion different.ttl
# mechanism refutation
# entailment entailed

# Re-decide the warrant without running a reasoner.
purrdf entails --regime owl-rl --premise ontology.ttl --conclusion claim.ttl --verify
# … warrant present / verified true

# A premise that imports its schema, plus the certificate on stderr.
purrdf entails --regime owl-rl --premise ontology.ttl --conclusion claim.ttl \
  --import http://example.org/schema=schema.ttl --report

# The certain answers of a basic graph pattern.
purrdf entails --regime rdfs --premise people.ttl --pattern types.bgp
```

## `consistency`

```text
purrdf consistency [--step-cap <N>] [--work-cap <N>] [--from <F>] [--base <IRI>] [IN]
```

Decide whether an OWL-Direct ontology has a model at all. This is the one DL question
`reason` and `entails` cannot reach: `reason --regime owl-direct` **refuses** an
inconsistent ontology outright (an inconsistent knowledge base entails every triple, so
there is no closure to materialize), and `entails` decides a conclusion against a premise
that is presupposed to have a model. Neither can answer "does this ontology have a model
at all", because both are built on top of an answer to that question rather than able to
give it. `consistency` asks it directly, through the same string boundary the Python,
WebAssembly and C-ABI hosts already reach, so a verdict this binary prints is byte-for-byte
the verdict those three print for the same document.

- `--step-cap <N>` — narrows the per-decision **round** cap the ontology's own size already
  derives; `0` (the default) applies no narrowing and runs under the derived cap alone.
  This can only **tighten** the cap, never loosen it: a run this narrows into its cap
  answers `unknown`, never `false`.
- `--work-cap <N>` — narrows the per-decision **work** cap the ontology's own size already
  derives, on the same `0`-means-no-narrowing, tighten-only rule. It bounds what
  `--step-cap` structurally cannot: a round is a PASS over the completion graph rather than
  a unit of cost, so an ontology can make every round enormously more expensive without
  making the search take more rounds — one individual co-typed with several
  equivalence-defined classes does exactly that. This cap counts the matcher, scan, closure
  and clone work spent inside a round.
- `--from <F>` — input-format override; inferred from `IN`'s extension when omitted.
- `--base <IRI>` — base IRI for resolving relative IRIs while parsing the input.
- `IN` — the ontology, or `-` for stdin (which requires `--from`); defaults to `-`.

The boundary parses N-Quads (which accepts N-Triples unchanged), so a caller handing this
command Turtle, RDF/XML, JSON-LD or a verified pack crosses into it exactly as `entails`
crosses its premise: resolved through `--from`/the path's extension, parsed with the native
codecs, and re-serialized into N-Quads. That crossing is lossless by construction, and a
**realized** drop is refused rather than recorded, because a lossily transcoded ontology is
a different ontology and the verdict would be about that one.

The command writes the one-line verdict to standard output.

```text
consistency true | false | unknown
```

The full DL certificate follows the verdict on the same output stream.
It includes `completeness`, the reverse mapping's boundary list and eight
search-cost counters. The certificate always accompanies the verdict.
The `--report` option on the four materializing subcommands cannot redirect it.

| Certificate line | What it counts |
|---|---|
| `steps` | rounds spent, against the per-decision round cap |
| `budget` | the round cap the decision ran under (derived, or narrowed by `--step-cap`) |
| `work` | matcher, scan, closure and clone work spent, against the work cap |
| `work-budget` | the work cap the decision ran under (derived, or narrowed by `--work-cap`) |
| `decisions` | how many sub-decisions the run made |
| `peak-nodes` | the largest completion graph a decision built |
| `disjunctions` | how many times the `⊔`-rule case split |
| `peak-depth` | how deep that rule's branch stack got |

**No document flags.** `--loss-ledger` records what a conversion dropped and
`--jsonld-options` configures an RDF serializer; `consistency` writes a verdict plus a
certificate, neither of which is RDF, so both are refused (exit 2) rather than silently
doing nothing.

```sh
# An ordinary ontology decides well inside its derived budgets.
purrdf --canonical-search unlimited --canonicalization-receipts canonicalization.json consistency ontology.ttl
# consistency true
# completeness decided
# …

# Narrow the round cap to force an early `unknown` rather than let the search run to
# its derived budget.
purrdf --canonical-search unlimited --canonicalization-receipts canonicalization.json consistency --step-cap 1 ontology.ttl
echo $?   # 3

# A pack source: verified, then reverse-mapped into the tableau like any other input.
purrdf --canonical-search unlimited --canonicalization-receipts canonicalization.json consistency ontology.purrpck
```

## `validate`

```text
purrdf validate (--shapes <FILE> [--shapes-from <F>] [--shapes-graph <IRI>]
                 [--shapes-base <IRI>] [--import <IRI>=<FILE>]... [--box-role-vocab <NS>]
                 | --shapes-product <FILE> [--expect-identity <HEX>] [--rebuild])
                [--conformance-disallows <IRI>]... [--subclass-of-in-shapes-graph]
                [--changes <FILE>] [--changes-removed <FILE>] [--changes-from <F>]
                [--from <F>] [--base <IRI>] [--format <F>]
                [--fuel <N>] [--deadline <D>] [--max-intermediate-cells <N>]
                [--max-scratch-bytes <N>] [--max-remote-requests <N>] [--no-ceiling]
                [--xpath-regex <PROFILE>] [--shacl-profile <ID>] [IN] [OUT]
```

Validate an RDF data graph against a SHACL shapes graph — SHACL 1.2 Core,
SPARQL Extensions and Node Expressions, with the SHACL-AF 1.0 spellings, over
the same `purrdf-shapes` engine the Rust, Python, WebAssembly and C surfaces
reach.

**The answer is the W3C validation report.** The SHACL specification defines the
validation process to produce a validation *report* — an RDF graph of
`sh:ValidationResult` nodes under a `sh:ValidationReport` — and that graph is
what `--format` serializes, defaulting to `ntriples`. Being ordinary RDF, it
composes with the rest of this binary: a report can be queried, transcoded, or
itself validated.

| `--format` | Artifact |
|---|---|
| `ntriples` (default), `turtle`, `trig`, `nquads`, `rdfxml`, `trix`, `hextuples`, `jsonld`, `yamlld` | the SHACL results **graph** in that syntax |
| `sarif` | SARIF 2.1.0 JSON, for an editor or a code-scanning dashboard |

SARIF is a *projection* of the same report rather than a second answer: several
SHACL severities collapse onto SARIF's three levels (the verbatim severity IRI
survives only in a property bag) and the RDF term structure becomes strings.
That is exactly right for a CI consumer and exactly wrong as the artifact
everything else derives from — hence an opt-in, not the default. Both come from
one engine run and one writer (`purrdf_validate::report_to_sarif_string`, the
same one the WASM and C-ABI hosts use), so they can never disagree.

**The verdict is always on stderr.** stdout carries a well-formed RDF or SARIF
document, which it could not if the verdict were interleaved into it, so two
`key value` lines — `shacl conforms true|false` and `shacl results N` — go to
stderr on every run. A shell branches on those without parsing the artifact.
They are followed by one `shacl diagnostic RULE SHAPE` line per shape whose
`sh:in` or `sh:xone` list is empty (`in-minListLength`, `xone-minListLength`;
SHACL 1.2 Core Appendix A, "Each such list SHOULD have at least one member").
The diagnostic is reported on every run, beside the verdict and never inside it:
it changes neither the verdict nor the report. The SARIF format carries it as a
note-level notification in `invocations[0].toolExecutionNotifications`, and the
RDF report graph does not carry it, because SHACL defines no term for it.
`purrdf rules` writes the same lines after `rules inferred N`.

**Exit codes.** `0` whether the data conforms **or not** — both are decided
verdicts, exactly like `consistency true|false` and a `false` ASK; `1` for a
malformed document, an unsupported/structurally incomplete SHACL construct
(hard-failed, never silently skipped), or an unresolved `owl:imports`; `2` for a usage error; `3` when a
governor stopped the run — and then **no report is written at all**, because
every SHACL constraint is a negative claim and a truncated solution bag cannot
license a `conforms`.

**`--conformance-disallows <IRI>`** (repeatable) names the severities whose
results make the data non-conforming. Omitted, the set is SHACL's default:
`sh:Violation`, `sh:Warning` and `sh:Info` (`sh:Debug` and `sh:Trace` never
block). A non-default set is echoed in the report as `sh:conformanceDisallows`.

**`--subclass-of-in-shapes-graph`** is SHACL 1.2 Core §6.3's
`subClassOfInShapesGraph`: the shapes graph's `rdfs:subClassOf` triples are read,
in addition to the data graph's, wherever SHACL type decides class membership —
`sh:targetClass`, implicit class targets, `sh:class`, `sh:rootClass` and
`shnex:instancesOf` — so a class hierarchy kept beside the shapes reaches
instance data that states only `rdf:type`. Off by default, as the specification's
default is the data graph alone. Only class membership changes: the shapes
graph's triples do not become data-graph triples, and `rdf:type` is still read
from the data graph only. It applies on the `--shapes-product` route too.

`--shapes-product` restores a prepared product written by `purrdf shacl pack`
instead of parsing a shapes document, and `--changes` / `--changes-removed`
validate a change set incrementally; `purrdf validate --help` describes both.

**Inputs.** The data graph is any of the nine syntaxes or a verified pack,
resolved by `--from`/extension. The shapes graph is resolved by
`--shapes-from`/extension; Turtle takes the shared `parse_shapes` boundary (the
one that also recovers the document's `@prefix` map as the fallback prefix
environment for SHACL-AF `sh:select`), every other syntax is parsed by the
native codec. `--shapes-graph <IRI>` exposes the shapes graph to SHACL-SPARQL
paths as a named graph; there is no default IRI, because PurRDF mints no
vocabulary.

**Two documents, two bases.** `--base <IRI>` is the DATA graph's parse base
only. The shapes document parses under its own `file://` retrieval IRI, or
under `--shapes-base <IRI>` when given — the same flag `shacl pack --base` is,
so a document validated and a document packed parse identically. An `@base`
inside the shapes document still wins inside it, as Turtle specifies.
`--shapes-base` is also the shapes document's own IRI for `owl:imports`, and
it is refused against `--shapes-product` and against a container.

**`owl:imports` in the shapes graph.** PurRDF fetches nothing: `--import
<IRI>=<FILE>` (repeatable, followed transitively) resolves one imported
ontology to one local document. An `owl:imports` is an import only on the
shapes document's own IRI (its `file://` retrieval IRI, `--shapes-base` or
`@base`), on an `owl:Ontology` header, on a `sh:ShapesGraph` — every one the
document declares, `sh:RulesGraph` and classes declared `rdfs:subClassOf
sh:ShapesGraph` included — or on a node naming one of those as its
`owl:versionIRI`: OWL 2's ontology header, SHACL 1.2 Core's `sh:ShapesGraph`
and SHACL 1.2's `^owl:versionIRI?/owl:imports`. On any other node it is data:
a node that is only a `sh:DataGraph` ("owl:imports in the data graph is not
enacted", SHACL 1.2 Core §6.2) and SHACL's
`sh:prefixes/owl:imports*/sh:declare` prefix edges are such triples, `shapes
lint` lists them under `unanchored-imports`, and the W3C `prefixes-001` and
`validator-001` vectors validate as written. The data graph's own
`owl:imports` are never enacted. An import needs no pair when it names a
document already read — the shapes document's own IRI, or an `--import`
document — or a graph already in the shapes graph: `<X> a owl:Ontology`,
`<X> a sh:ShapesGraph`, or an ontology whose `owl:versionIRI` is `<X>`, as
when the W3C SHACL 1.2 vocabularies are merged into one document. Any other
unresolved
import is refused (exit `1`), naming each IRI, the `--import` pair that
resolves it, and — for a document that imports its own published IRI — the
`--shapes-base` that reads it under that IRI; a pair the closure never reaches
is a usage error (exit `2`). A closure that holds two versions of one series
(two graphs declaring one IRI with different `owl:versionIRI` values), or a graph
another declares `owl:incompatibleWith`, is ill-formed (SHACL 1.2 Core §1.3 and
§6.1, OWL 2 §3.4) and refused (exit `1`, `incompatible-import-versions`), naming
both graphs.

**`sh:shapesGraph` in the data graph.** SHACL 1.2 Core §6.4 lets a data graph
name the shapes graphs that validate it: `<G> a sh:DataGraph ; sh:shapesGraph
<S>`. Every such `<S>` — on a `sh:DataGraph` node, or on the data document's own
IRI (`--base`, or its `file://` retrieval IRI) — is resolved through the same
`--import` pairs, by the same rule (a version IRI, a graph already in the
shapes graph, the linked graph's own `owl:imports`), and unioned into the
`--shapes` graph; a pair only a link names is used, not unreached. A link no
pair resolves is refused (exit `1`, `unresolved-shapes-graph-link`) naming the
`--import` pair that resolves it, and a link value that is not an IRI is
refused as `invalid-shapes-graph-link`. A `sh:shapesGraph` on any other node is
data. `--shapes` stays required; an empty shapes document makes the linked
graphs the whole shapes graph. A `--shapes-product` was prepared before the
data graph existed and cannot take a graph in: a link it does not hold (its
base, a document it was packed with — the product records every `--import`
document its closure reached — or a graph it declares) is refused as
`unheld-shapes-graph-link`. A
`--changes` run whose change adds or retracts a link validates in full, and its
`shacl change-expansion everything` line says why.

```sh
# The results graph, N-Triples on stdout, verdict on stderr.
purrdf validate --shapes shapes.ttl data.ttl

# SARIF for CI.
purrdf validate --shapes shapes.ttl --format sarif data.ttl > results.sarif

# A verified pack data source and a Turtle report file.
purrdf --canonical-search unlimited --canonicalization-receipts canonicalization.json validate --shapes shapes.ttl --format turtle data.purrpck report.ttl

# Query the report the binary just produced.
purrdf validate --shapes shapes.ttl data.ttl report.nt
purrdf query --data report.nt --results-format csv \
  'SELECT ?focus WHERE { ?r <http://www.w3.org/ns/shacl#focusNode> ?focus }'

# Bound the SHACL-SPARQL paths; a trip writes no report and exits 3.
purrdf validate --shapes shapes.ttl --deadline 5s data.ttl

# Decide every pattern under the dated XPath F&O 3.1 law.
purrdf validate --shapes shapes.ttl --xpath-regex xpath-3.1-2017-03-21 data.ttl

# Validate under the SHACL 1.2 editor's-draft law the W3C test suite is graded under.
purrdf validate --shapes shapes.ttl --shacl-profile shacl-ed-2026-10-16 data.ttl
```

**SHACL law.** `--shacl-profile <ID>` selects one exact, dated SHACL law by its
stable id: `shacl-rec-2017-07-20` (the 2017 Recommendation), `shacl-wd-2026-09-18`
(the SHACL 1.2 working draft) or `shacl-ed-2026-10-16` (the data-shapes editor's
draft at the commit the W3C SHACL 1.2 test suite is taken from, the law the
PurRDF EARL report is graded under). The id is decoded once, exactly, by
`purrdf_validate::complete_profile`; an id it does not know (for example
`shacl-ed-2026-10-17`) is refused with its `unsupported-profile` status (exit 2),
and no nearby edition is substituted. A dated law carries its own XPath pattern
law, so `--xpath-regex` may name only that same law; naming another
(`--shacl-profile shacl-ed-2026-10-16 --xpath-regex xpath-2.0-2010-12-14`) is a
usage error (exit 2). The law applies to `--shapes`, to `--shapes-product` (a
prepared product stores no SHACL law; the restore takes it from the request, so
one product answers under any law its shapes graph is admitted under), to the
`--changes` lane and under the governors. Omitted, the compatibility law runs,
exactly as before this flag existed. Node-expression (`node-expr`) and SPARQL 1.2
RL records are law-independent and take no such flag.

**Pattern laws.** `--xpath-regex <PROFILE>` decides every pattern of the
validation — `sh:pattern` and SHACL-SPARQL `REGEX`/`REPLACE` alike — under a
[dated XPath pattern law](#dated-xpath-pattern-laws---xpath-regex). It applies to
`--shapes` and `--shapes-product` (a product needs no re-packing: the law is a
property of the evaluation, not of the prepared shapes), to the `--changes`
lane, and under the governors, which bound exactly what they bound without it.

## `rules`

```text
purrdf rules (--shapes <FILE> [--shapes-from <F>] [--shapes-base <IRI>]
                       [--shapes-graph <IRI>]
              | --srl <FILE> [--srl-base <IRI>] [--srl-draft <DRAFT>])
             [--import <IRI>=<FILE>]... [--explain[=<PATH>]]
             [--max-term-generating-rounds <N>] [--max-generated-terms <N>]
             [--max-stored-facts <N>] [--max-join-steps <N>]
             [--xpath-regex <PROFILE>]
             [--from <F>] [--to <F>] [--base <IRI>] [IN] [OUT]
```

Run a rule set over a data graph and write the **inference graph**: the triples
the rules inferred, and nothing else. The rule source is exactly one of
`--shapes`, whose SHACL 1.2 rules run (the shapes graph's default rule set), and
`--srl`, a SPARQL 1.2 RL rule set. A shapes graph and an SRL rule set are two
rule sets, and neither specification defines running them together, so naming
both is a usage error. Both frontends lower to the one rules engine every
PurRDF host reaches.

`--srl-draft` selects the grammar and variable scope for checks, inference
and imports. The default `2026-12-22` supports `GROUP`, `WHERE GROUND` and
`NOT GROUND`. Select `2026-09-19` for rules using `WHERE DATA` or `NOT DATA`.

`reason` writes a closure: the input plus everything entailed. `rules` writes
only what the rules added. SHACL 1.2 Inference Rules calls these "the inferred
triples", and SPARQL 1.2 RL's `infer` outputs exactly that graph. The graph is
serialized in `--to` in one canonical order, so two runs over the same inputs
write the same bytes. `rules inferred N` goes to stderr.

**`--shapes-graph <IRI>`** exposes the shapes graph to the SHACL-AF SPARQL rules
under that IRI, as `validate --shapes-graph` does: a `sh:SPARQLRule`'s
`$shapesGraph` is pre-bound to it and `GRAPH $shapesGraph { … }` reads the shapes
graph. Without it `$shapesGraph` is an ordinary variable; there is no default IRI,
because PurRDF mints no vocabulary. A relative value resolves against the shapes
document's base. A `--srl` rule set has no shapes graph, so the flag beside
`--srl` is a usage error (exit `2`).

An SRL file's retrieval IRI identifies the root during import resolution.
`--srl-base` changes how relative references resolve. Standard input remains
anonymous even with this option, so every import needs a matching table entry.

For a cycle that names the root by a public IRI, supply a wrapper containing
only `IMPORTS <https://example.org/root.srl>` on standard input or in a file.
Pass the local copy as `--import https://example.org/root.srl=root.srl` and
supply the other imports under their absolute IRIs. The loader reads each
document once, including the root. Use a `BASE` directive in the root if its
relative references need a different base. Check the import count with
`--check` before running inference.

**`--explain`** writes the proof of every inferred triple, to stderr (bare) or
to `PATH` (`--explain=PATH`), in the output's order:

```text
derived <http://example.org/a> <http://example.org/q> "1"^^<http://www.w3.org/2001/XMLSchema#integer> .
  rule _:srl-rule-0
  premise <http://example.org/a> <http://example.org/n> "1"^^<http://www.w3.org/2001/XMLSchema#integer> .
derived <http://example.org/d> <http://example.org/q> "2"^^<http://www.w3.org/2001/XMLSchema#integer> .
  data-block
```

Each block opens with `derived` and the conclusion. `rule` names the rule that
derived it, followed by one `premise` line for each fact its body matched, in
body order. A SHACL rule that runs as one producer over the whole graph lists no
premises. A global SPARQL rule whose query is a conjunctive pattern runs as rule
elements, and lists the facts its triple patterns matched. A SPARQL 1.2 RL data-block triple has `data-block` instead. Terms
are N-Triples 1.2 and keep the blank-node labels of the evaluation.

**`--max-term-generating-rounds <N>`** bounds the evaluation rounds that infer a
term the graph did not already hold, such as a computed literal. Omitted, the
limit is 16384 rounds. A counter stepping to 10,000 completes, and a counter with
no bound is refused in well under a second.

**`--max-generated-terms <N>`** bounds the terms inferred beyond the input's.
Omitted, the budget is `max(65536, 4 × N)` for `N` distinct terms in the data
graph (and in a SPARQL 1.2 RL rule set's data blocks). A rule set whose new terms
double every iteration reaches it within a few iterations.

**`--max-stored-facts <N>`** bounds the facts the evaluation store holds: the
data graph, a rule set's data and every inferred triple. Omitted, the limit is
4194304 facts, so a rule copying a predicate over 70,000 triples, or the
transitive closure of a thousand-node chain, completes.

**`--max-join-steps <N>`** bounds the candidate solutions the rule bodies
enumerate. Omitted, the limit is 1048576. It bounds a rule body that
enumerates far more candidates than it infers triples.

A run past any limit fails, and no graph is written. The error names the limit,
the numbers, the flag that raises it and, for the two term limits, the rules
that inferred a new term in the last iteration. PurRDF cannot prove that a rule
set diverges, so the error only says which limit it passed. A limit can only
refuse: a run it admits writes the inference graph any larger limit would.

**`--import <IRI>=<FILE>`** resolves the rule source's imports to local
documents: an `owl:imports` of the shapes graph (exactly as `validate --import`
does), or an `IMPORTS` of the SRL rule set. PurRDF fetches nothing. An import no
pair resolves is refused (exit `1`), and a pair nothing imports is a usage
error (exit `2`).

**`--check[=LEVEL]`** checks the `--srl` rule set and evaluates nothing: no
data graph is read and no rule runs. `LEVEL` is how far the check goes, each
level including the ones before it: `syntax` (the SPARQL 1.2 RL grammar, for the
rule set and every document its `--import` closure reads), `well-formed` (every
rule, imported ones included, is well formed) or `stratified` (the combined rule
set can be stratified). Bare `--check` is `--check=stratified`, which is every
static check a run applies before it evaluates. A rule set that passes writes one
summary line to stdout and exits `0`; one a check refuses exits `1` with an
error naming the stage. The imports resolve exactly as a run's do. `IN`, `OUT`,
`--from`, `--to`, `--base`, `--explain` and the four limits configure an
evaluation, so they are usage errors beside `--check`.

**Exit codes.** `0` when the rule set ran to completion, whether or not it
inferred anything, or passed `--check`. `1` for a malformed document, an
ill-formed or unstratifiable rule set, a `sh:ruleProcessor` this engine does not
handle, a rule that fails during execution, or a passed round limit. `2` for a
usage error.

```sh
# The SHACL rules of a shapes graph, N-Triples on stdout.
purrdf rules --shapes shapes.ttl --to ntriples data.ttl

# A SPARQL 1.2 RL rule set, with its proof in a file.
purrdf rules --srl closure.srl --explain=proof.txt --to turtle data.ttl inferred.ttl

# An untrusted rule set: fail fast rather than run long.
purrdf rules --srl untrusted.srl --max-term-generating-rounds 64 --to ntriples data.ttl

# Check a rule set without running it; --check=syntax asks the grammar alone.
purrdf rules --srl closure.srl --import https://example.org/lib=lib.srl --check
```

## `node-expr`

```text
purrdf node-expr --shapes <FILE> [--shapes-from <F>] [--shapes-base <IRI>]
                 [--import <IRI>=<FILE>]...
                 (--expr <IRI|_:LABEL>
                  | --expr-at <IRI|_:LABEL> --expr-via <IRI>...
                  | --expr-turtle <TURTLE> | --expr-turtle-file <FILE>)
                 --focus <TERM> [--scope <NAME>=<TERM>]...
                 [--xpath-regex <PROFILE>]
                 [--from <F>] [--base <IRI>] [IN] [OUT]
```

Evaluate one node expression of a shapes graph against a focus node of a data
graph. This is SHACL 1.2 Node Expressions' `evalExpr(expr, focusGraph,
focusNode, scope)`. The expression is parsed by the shapes parser itself, so its
custom-function calls, shape references and `sh:prefixes` bind exactly as they
would inside a shape. The output nodes go to `OUT`, one N-Triples 1.2 term per
line, in the order the expression's sequence semantics define.
`node-expr outputs N` goes to stderr.

The expression is named exactly one way:

- `--expr` is the expression node: an absolute IRI, or `_:LABEL` for a blank
  node the shapes document labels `_:LABEL`. An IRI that is the subject of no
  triple is a constant expression and evaluates to itself. A label the document
  never wrote is refused (exit `1`) rather than evaluated as the empty
  expression.
- `--expr-at NODE --expr-via PREDICATE...` names the node a walk reaches. It
  starts from `NODE` (an absolute IRI or `_:LABEL`) and follows each
  `--expr-via` predicate (an absolute IRI) in order. Every step must reach
  exactly one value. A step reaching none or several is refused (exit `1`),
  naming the step and the count. This is how an anonymous `[ … ]` expression
  is named: `--expr-at http://example.org/Label --expr-via
  http://www.w3.org/ns/shacl#values` is that property shape's `sh:values`
  expression. A W3C `sht:EvalNodeExpr` entry's expression is `--expr-at ENTRY
  --expr-via` `mf:action` `--expr-via` `sht:nodeExpr`, IRIs written in full.
- `--expr-turtle TURTLE` (or `--expr-turtle-file FILE`) gives the expression
  inline as a Turtle document, such as `'[ sh:path ex:name ] .'`. It is read
  under the shapes document's prefixes and base, and its own directives outrank
  them. It is merged into the shapes graph, so its shape references and function
  calls bind there, and its blank nodes are kept apart from the shapes
  document's. The expression is the document's one root: the blank node that is
  the subject of a triple and the object of none. No root, several roots, or a
  document that is not Turtle is refused (exit `1`).

The other flags:

- `--focus` is an absolute IRI or any N-Triples term, such as
  `'"-3"^^<http://www.w3.org/2001/XMLSchema#integer>'` or `_:b`. A blank node
  names the node the data document labels so.
- `--scope NAME=TERM` binds a variable that `shnex:var "NAME"` reads. The term
  is spelled as `--focus` is. A name bound twice, and the name `focusNode`,
  are refused: SHACL 1.2 resolves `shnex:var "focusNode"` to the focus node
  before it searches the scope, so neither binding could ever be read.

**Exit codes.** `0` when the expression evaluated, whether to nodes or to none.
`1` for a malformed document, an expression that does not parse or fails to
evaluate, an unknown blank-node label, a walk step reaching no value or several,
or an inline expression that is not Turtle or has no single root. `2` for a
usage error, including a malformed `--expr`, `--expr-at`, `--expr-via`,
`--focus` or `--scope` value, and a selector named twice or not at all.

```sh
purrdf node-expr --shapes shapes.ttl --expr http://example.org/Tag \
  --focus http://example.org/a data.ttl
purrdf node-expr --shapes shapes.ttl --expr _:suffix --focus http://example.org/a \
  --scope 'suffix="!"@en' data.ttl
purrdf node-expr --shapes shapes.ttl --expr-at http://example.org/Label \
  --expr-via http://www.w3.org/ns/shacl#values --focus http://example.org/a data.ttl
purrdf node-expr --shapes shapes.ttl --expr-turtle '[ sh:path ex:name ] .' \
  --focus http://example.org/a data.ttl
```

## `shapes lint`

```text
purrdf shapes lint [--from <F>] [--base <IRI>] [--import <IRI>=<FILE>]...
                   [--box-role-vocab <NS>] [--shapes-graph <IRI>] [FILE] [OUT]
```

Certify a shapes graph cold: everything PurRDF can say about it before any data
is validated, in one deterministic report. Validation never pays for this; the
verb is where it is paid, on request. The loader is configured by the same
`--import`, `--box-role-vocab` and `--shapes-graph` flags `validate` takes, so
the graph certified is the graph validation would use. The report has six
sections:

```text
load accepted
shacl-shacl 1
result <http://www.w3.org/ns/shacl#InConstraintComponent> focus <http://example.org/S> path <http://www.w3.org/ns/shacl#nodeKind> value _:… shape _:… severity <http://www.w3.org/ns/shacl#Violation> superseded list-valued-node-kind
functions 1
call native <http://www.w3.org/ns/shacl#SPARQLExprExpression> in sh:rule on <http://example.org/Tagger>
validators 1
alternative <http://www.w3.org/ns/shacl#MinCountConstraintComponent> <http://www.w3.org/ns/shacl#validator> <http://example.org/minCountAsk> sparql-ask superseded-by-native
unexecuted 0
diagnostics 0
unanchored-imports 1
unanchored <http://example.org/Other> <http://example.org/Target> document -
findings 0
clean true
```

- **`load`** is the loader's own verdict: `accepted`, or `refused` followed by
  the refusal (an unknown `sh:` term, an ill-typed parameter, an unresolved or
  duplicate function definition, and so on). A SHACL-SPARQL or SHACL-AF
  declaration that violates a syntax rule — an ASK validator under
  `sh:nodeValidator`, a parameter named `value`, a `sh:SPARQLFunction` without
  exactly one `sh:ask`/`sh:select` — is refused here whether or not any shape
  reaches it, and the refusal lists every such violation in the graph, each
  with its rule id (`[syntax rule nodeValidator-class]`). So is a query a shape
  executes that violates a pre-binding restriction (`[syntax rule
  pre-binding-limitations]`).
- **`shacl-shacl`** lists every result of validating the shapes graph, as data,
  against the W3C's `shacl-shacl.ttl`, the shapes graph for shapes graphs. The
  vendored file predates some SHACL 1.2 Core relaxations (`sh:closed
  sh:ByTypes`, a list-valued `sh:nodeKind`, a path-valued `sh:equals`, a
  node-expression `sh:targetNode`), so it flags some well-formed graphs. Such a
  result is marked `superseded NAME` and is not a finding. This applies only
  when the loader accepted the graph: over a refused graph, every result counts.
- **`functions`** names the implementation every node-expression function call
  binds to: `native` (a built-in the engine implements), `custom` (a
  `sh:bodyExpression` function the graph declares), `sparql-registered` (a
  `sh:SPARQLFunction`), or `host-extension` (an IRI the graph does not declare,
  resolved against the host's registry at evaluation). It reads `functions
  unavailable` when the loader refused the graph.
- **`validators`** lists every validator the graph declares for a built-in
  constraint component. Vocabularies such as DASH give SHACL Core components
  SPARQL validators; SHACL selects "one of the values" of a component's
  validators, and for a built-in the native implementation is the one that
  runs, so each declared validator is `superseded-by-native` and is never
  executed. These lines are not findings. It reads `validators unavailable`
  when the loader refused the graph.
- **`unexecuted`** lists every query the graph declares that violates a
  pre-binding restriction of SHACL 1.2 SPARQL Extensions, Appendix A (a
  `MINUS`, a `VALUES`, an `AS ?var` for a pre-bound variable) and that nothing
  executes: a validator of a built-in component, a validator of a custom
  component no use selects, or a `sh:SPARQLFunction` nothing calls. Appendix A
  requires a failure only for a query "executed with pre-bound variables", so
  the loader accepts these; each is a `violation` line naming the declaration,
  followed by its `error` lines, and each is a finding here. A declaration
  that violates a syntax rule never appears here: it refuses the load. It
  reads `unexecuted unavailable` when the loader refused the graph.
- **`diagnostics`** lists every mandatory diagnostic: a `diagnostic RULE SHAPE`
  line for each shape whose `sh:in` or `sh:xone` list is empty, `RULE` being the
  SHACL 1.2 Core syntax rule id `in-minListLength` or `xone-minListLength`
  ("Each such list SHOULD have at least one member"). The shapes graph is still
  well-formed — the approved W3C tests `core/node/in-002`, `in-003`, `xone-002`
  and `xone-003` validate it, and its validation report states
  `sh:shapesGraphWellFormed true` — but the rule constrains the author, so lint
  always reports it, whether or not the load succeeded, and each line is a
  finding. `shacl-shacl.ttl` warns about the same empty list (`sh:minListLength`
  on the `sh:in` / `sh:xone` path); that result is listed marked
  `diagnosed RULE` and is not counted a second time.
- **`unanchored-imports`** lists every `owl:imports` triple of the shapes
  graph's closure that is **not** an import, because its subject is no anchor of
  the document it occurs in. The anchors are the IRI the document was read
  under (`--base`, or for an imported document the IRI it was imported by), every
  `owl:Ontology` header, every `sh:ShapesGraph` (a `sh:RulesGraph`, or a class the
  document declares `rdfs:subClassOf sh:ShapesGraph`, included), and a node that
  names one of those as its `owl:versionIRI`. A node whose only graph role is
  `sh:DataGraph` cannot anchor an import. SHACL 1.2 Core treats such a triple
  as data. The loader skips document lookup and reports each triple on
  an `unanchored SUBJECT OBJECT document D` line, where `D` is `-` for the shapes
  document itself and the import IRI for an imported one. These lines are never
  findings: the triple may well be meant as data. They are listed so that an
  author who meant an import can see it is not one. The case the W3C flags is
  covered by `shacl-shacl`: its `shsh:DataGraphImportsShape` reports, at
  severity `sh:Info`, a `sh:DataGraph` that uses `owl:imports` without also
  being typed `owl:Ontology`, and that result is a finding like any other.

A report is clean when the loader accepted the graph, every `shacl-shacl`
result is superseded (an `sh:Info` result counts like any other), no
unexecuted query violates a pre-binding restriction and no mandatory diagnostic
applies. `unanchored-imports` never affects it.

The report goes to `OUT` either way, and `shapes lint clean true|false` and
`shapes lint findings N` always go to stderr.

**Exit codes** follow `shacl verify`, the other certify verb: `0` when the
report is clean, and `1` when it carries a finding, or for a document that does
not parse or an `owl:imports` no `--import` resolves. `2` for a usage error.
Unlike `validate`, a finding here is a refusal: `shapes lint` judges the shapes
graph itself, as a precondition of every validation run against it.

```sh
purrdf shapes lint shapes.ttl
purrdf shapes lint --import http://example.org/common=common.ttl shapes.ttl report.txt
```

## `shex`

```text
purrdf shex --schema <FILE> [--schema-from <shexc|shexj>] [--import <IRI=FILE>]…
            --data <FILE> [--from <F>] [--base <IRI>] [--xpath-regex <PROFILE>] MAP [OUT]
```

Validate RDF nodes against a **ShEx 2.1** schema through a query shape map. The
schema is ShExC or ShExJ (resolved by `--schema-from`, or from the `.shex` /
`.shexc` / `.shexj` / `.json` extension); `MAP` is the ShapeMap specification's
compact syntax, so a node is `<iri>` / `_:label` / a Turtle literal / a
triple-pattern selector (`{FOCUS <p> _}`, `{FOCUS a <C>}`, `{_ <p> FOCUS}`) and
a shape is `START` or `<label>`.

The answer is the ShapeMap specification's **result shape map**: a JSON array of
`{"node","shape","status","reason"?}` objects in the engine's own deterministic
order. That is `purrdf-shex`'s single rendered form, so there is no `--format`
to choose. As with `validate`, both verdicts exit `0` and the summary — `shex
conformant true|false`, `shex entries N`, `shex nonconformant N` — goes to
stderr.

**Three constructs are refused by name rather than answered weakly.** Each has a
documented library fallback that is honest as a *behavior* and a lie as a
printed *verdict*:

| Construct | Why it is refused (exit `1`) |
|---|---|
| an unresolved `IMPORT` | the imported labels would dangle, so the validated schema is not the one you wrote. Supply it with `--import IRI=FILE` — PurRDF fetches nothing. A pair the import closure never reaches is refused too, rather than read and unused. |
| an `EXTERNAL` shape | with no resolver it "fails every node" — a definite `nonconformant` derived from semantics nobody supplied. A resolver is host code, not a document. |
| a semantic action | the empty extension registry makes every action an *inert success*, which would report a conformance the check never granted. |

**RDF 1.2.** A triple term is an ordinary node: it matches an arc's object and
may be named as a focus node (`<< s p o >>` in the result map). The RDF 1.2
*statement layer* (a `{| … |}` reifier and its annotations) is read too: a
selector over an annotation predicate selects the reifier carrying it, and a
reifier focus node's neighbourhood is the union of its ordinary arcs, its
`rdf:reifies` arc, and its annotations. ShEx 2.1 predates RDF 1.2 and describes
only arcs; PurRDF extends the data model rather than inheriting the gap, so
`shex`, `validate` (SHACL) and `query` (SPARQL) all answer alike.

**Pattern laws.** `--xpath-regex <PROFILE>` decides every string-facet
`PATTERN` under a [dated XPath pattern law](#dated-xpath-pattern-laws---xpath-regex).
ShExJ hands the pattern and flag text over as written; ShExC keeps its own
concrete-syntax escape grammar, which has no `\1`, so a backreference is written
in ShExJ. A native resource refusal fails the whole shape map (exit `1`) and
writes no result shape map.

```sh
# One fixed association.
purrdf shex --schema user.shex --data data.ttl \
  '<http://example.org/alice>@<http://example.org/UserShape>'

# Every node typed ex:Person, selected by a query shape map.
purrdf shex --schema user.shex --data data.ttl \
  '{FOCUS a <http://example.org/Person>}@<http://example.org/UserShape>'

# A ShExJ schema with a caller-resolved IMPORT, over a verified pack.
purrdf --canonical-search unlimited --canonicalization-receipts canonicalization.json shex --schema user.shexj --import http://example.org/ages=ages.shex \
  --data data.purrpck '<http://example.org/alice>@<http://example.org/UserShape>'
```

## `describe`

```text
purrdf describe --iri <IRI>… [--from <F>] [--to <F>] [--base <IRI>] [IN] [OUT]
```

Extract the **Symmetric Concise Bounded Description** of one or more resources:
outgoing *and* incoming arcs, the transitive blank-node closure in both
directions, and the RDF 1.2 statement layer — the reifiers whose reified triple
touches the closure, together with their annotations. Named-node neighbours do
not expand. Several `--iri` values are described as one union subgraph.

This is the same `purrdf_core::describe::Describer` that SPARQL `DESCRIBE`
evaluates to in this engine, reached rather than re-derived: `purrdf describe
--iri X` and `purrdf query 'DESCRIBE <X>'` produce byte-identical output. It is
a verb of its own for three reasons an operator meets immediately —
`query`'s `--results-format` defaults to `json`, which is illegal for a graph
result, so the obvious `purrdf query --data d.ttl 'DESCRIBE <x>'` hard-fails,
while `describe` resolves `--to`/the `OUT` extension like `convert` does; a
resource is an argument rather than SPARQL text a script has to build around it;
and being an RDF-emitting verb, `--loss-ledger` and `--jsonld-options` apply
exactly as they do to `convert`.

Describing a subject the source does not mention yields an empty description and
exit `0` — a term may legitimately carry no asserted or incoming triples.
Nothing here infers, so there is no `--report`; describe the output of `purrdf
reason` if you want the description of a closure.

```sh
# A resource's full symmetric description, format from the OUT extension.
purrdf describe --iri http://example.org/alice data.ttl alice.ttl

# Two subjects as one union subgraph, on stdout.
purrdf describe --iri http://example.org/alice --iri http://example.org/bob \
  --to ntriples data.ttl

# From a verified pack (zero-copy) into the lossless pack container.
purrdf --canonical-search unlimited --canonicalization-receipts canonicalization.json describe --iri http://example.org/alice source.purrpck alice.purrpck

# A description carrying RDF 1.2 statement metadata into a star-incapable
# syntax: the dropped reifier rows are recorded, not lost silently.
purrdf --loss-ledger describe --iri http://example.org/alice --to rdfxml star.ttl
```

## `shape`

```text
purrdf shape [--from FORMAT] [--base IRI] [--no-labelling | --labelling-limit UNITS] [IN]
```

Print one JSON document of aggregate figures and no term spellings or input
paths. The figures help size a reader or container for a private dataset.
Accept native RDF text, GTS and verified pack input. Detect gzip and Zstandard
transport on text and GTS. A pack must arrive as immutable, unwrapped bytes.
Use `--from` for stdin or when the path has no known extension.

| Key | Figure |
| --- | --- |
| `counts` | Quads, distinct term IRIs and literals, blank nodes, named graphs, triple terms, reifiers and annotations |
| `max_triple_term_depth` | The deepest nesting of a triple term, zero if there is none |
| `blank_siblings` | Number of blank parents, maximum like group and histogram of the largest like group per blank parent |
| `literal_length_bytes_histogram` | The lexical-form UTF-8 length of each distinct literal |
| `datatypes` | Counts by named XSD datatype and one bucket for other datatypes. Language-tagged literals have their own count |
| `language_tags` | Folded tagged-literal and distinct-tag counts, plus distinct written variants by case |
| `canonical_labelling` | Lines, total encoded bytes and mean bytes per line in thousandths, or a typed refusal or omission |

Two blank children share a first-degree description when their incident quads
agree in direction, predicate, graph and far end, taking the parent as one
marked end, preserving a self-loop and making other blank ends anonymous. Repeated
descriptions of distinct incident quads remain distinct entries. The sibling
histogram uses quads, not reifier or annotation rows. The IRI count excludes
datatype IRIs that do not occur as RDF terms. The named datatype cells cover
the XSD value spaces PurRDF models and the names `language`, `Name`,
`NCName` and `NMTOKEN`. No other datatype names are printed.

`case_forms` counts each distinct combination of lexical text, written tag
and direction. A repeated literal does not count again, including across
graphs or GTS segments. A change in the written tag counts again even if the
dataset folds both spellings to the same term. Tags with no uppercase letter
are lower case, tags with uppercase and no lowercase letters are upper case,
and the rest are mixed. Text and GTS print identical figures for the same
dataset and written variants. A pack lacks written-tag provenance and reports
`{"status":"omitted","reason":"pack-holds-only-folded-tag"}` for that field.

The JSON schema version is `1`. Histogram bins cover zero, one, two through
three, four through seven, and successive powers of two. Only nonempty bins
print. The small-count threshold is five. One through four print as `"<5"`,
while zero and counts of at least five initially print exactly. A maximum or
depth can print exactly unless it would pin a hidden count.

The verb also withholds figures when published totals, histograms or statement
position bounds would let a reader recover a small count. The calculation
uses each printed form as an interval. A bounded check then looks for
concrete joint assignments under the aggregate constraints. A cell marked
`"<5"` retains at least three possibilities, including four. A withheld
cell or a lower-bounded total retains at least two. The literal totals constrain both
the length and datatype breakdowns. Every folded tagged literal has at
least one written variant and at most one in each of the all-lower and
all-upper classes. Parent counts and the minimum ordinary rows required
by the sibling groups constrain the histogram together. Distinct row
totals cannot exceed the combinations of permitted terms and graph slots.
If the bounded check cannot establish alternatives, related figures are
withheld or report `small-counts-would-be-exposed` as a typed omission. The labelling weight
prints when the canonical line count is already known from the printed
default-graph quad count. Named graphs, reifier subjects and annotation
occurrences do not disclose the extra line counts for those layers. Labelling
figures for fewer than five lines are also omitted.

The verb needs a resident dataset for distinct counts, sibling comparisons
and labelling. N-Triples, N-Quads and HexTuples stream decoded source lines.
Other text sources buffer the input first. Legacy GTS streams into its native
fold. Generation two buffers the input for its native fold. A pack is
verified and measured over the same immutable bytes.
Pack certification uses the engine's finite search budget and reconstructs
a temporary owned dataset to compute the canonical digest. That dataset
contributes to peak memory even with `--no-labelling`, which skips only
the report's canonical lines. The written-tag census uses temporary
storage proportional to the distinct lexical spellings. The aggregate
pass admits the term and blank-incidence indexes before growing them.

Output goes only to stdout. Receipt requests, loss ledgers, JSON-LD output
options and GTS authentication controls are not accepted by this verb.
Pack verification receipts remain internal. A read refusal names the
failure class without quoting the file path, source text or parser message.

## `project`

```text
purrdf project --profile <P> --config <PATH> [--from <F>] [--base <IRI>] [IN] [OUT]
```

Project an RDF syntax or verified pack source into one canonical USTAR archive.
The mandatory JSON configuration is tagged with the same profile and supplies
all vocabulary, package identity, resource limits, and processing policy. A
profile/config mismatch, an unknown field, or a breached limit is a hard error.

| Profile | Native view | Liftable |
| --- | --- | :---: |
| `lpg-csv` | Generic nodes/edges CSV | yes |
| `neo4j-csv` | Neo4j Admin Import CSV | yes |
| `open-cypher` | Closed deterministic `CREATE` grammar | yes |
| `graphml` | GraphML 1.0 | yes |
| `csvw-exact` | Exact RDF 1.2 CSVW table group | yes |
| `csvw-terms` | Caller-declared curated CSVW entity tables | no |
| `okf-terms` | Caller-declared OKF v0.1 concept bundle | no |
| `obo-graphs` | OBO Graphs 0.3.2 JSON | no |
| `skos` | SKOS Turtle concept-scheme view | no |
| `croissant-1.1` | Croissant 1.1 JSON-LD | yes |
| `ro-crate-1.3` | RO-Crate 1.3 JSON-LD | yes |
| `datacite-4.6` | DataCite 4.6 XML | yes |
| `dcat-3` | DCAT 3 JSON-LD research-object carrier | yes |
| `dcat-rdf` | Mapped or caller-CONSTRUCTed native DCAT RDF | no |
| `void` | VoID statistics, partitions, and linksets in native RDF | no |
| `frictionless-data-package-1` | Frictionless Data Package v1 JSON | yes |

A minimal generic LPG configuration is:

```json
{
  "profile": "lpg-csv",
  "config": {
    "rdf_type": "https://example.org/type",
    "scope": {"mode": "all"},
    "limits": {
      "max_artifacts": 16,
      "max_artifact_bytes": 1000000,
      "max_total_bytes": 4000000,
      "max_archive_bytes": 5000000,
      "max_term_depth": 16
    },
    "execution_limits": {
      "max_input_records": 1000,
      "max_model_records": 1000,
      "max_nodes": 1000,
      "max_edges": 1000
    }
  }
}
```

```sh
purrdf --loss-ledger=project.loss.json project \
  --profile lpg-csv --config lpg.json --from turtle \
  graph.ttl graph.tar
```

The archive bytes are deterministic for the same dataset and configuration.
LPG profiles retain exact RDF sideband for reconstruction, while the semantic
lowering into a property graph remains visible in the ledger. `csvw-exact` is
lossless. Curated CSVW/OKF terms, OBO Graphs, SKOS, native DCAT RDF, and VoID
are intentionally write-only views.

The two native RDF dataset-description profiles accept the same complete
caller-owned configurations in every host. `dcat-rdf` selects either the shared
mapped research-object model or a bounded whole-dataset CONSTRUCT. `void`
selects exact source graphs and emits bounded statistics, partitions, and
oriented linksets using caller-supplied role IRIs and dataset prefixes:

```sh
purrdf project --profile dcat-rdf --config dcat-rdf.json \
  --from trig source.trig dcat.tar
purrdf project --profile void --config void.json \
  --from trig source.trig void.tar
```

Runnable `example.org` inputs are in
`crates/rdf/tests/fixtures/dataset-description/`. The resulting archives contain
one `dcat.<extension>` or `void.<extension>` member selected by the configured
native syntax. `examples/dataset-descriptions.sh` executes both profiles twice
and verifies their archive bytes are identical.

## `lift`

```text
purrdf lift --profile <P> --config <PATH> --to <F> [--base <IRI>] [IN] [OUT]
```

Lift one canonical archive into a native RDF syntax. The accepted profiles are
`lpg-csv`, `neo4j-csv`, `open-cypher`, `graphml`, `csvw-exact`,
`croissant-1.1`, `ro-crate-1.3`, `datacite-4.6`, `dcat-3`, and
`frictionless-data-package-1`. The CLI does not offer curated CSVW terms,
`okf-terms`, OBO Graphs, SKOS, native DCAT RDF, or VoID as pretend reverse mappings;
`purrdf lift --profile okf-terms` is rejected instead of fabricating one. The
reader rejects non-canonical USTAR, unexpected members, malformed carrier data,
sideband inconsistencies, and resource-limit violations.

```sh
purrdf --loss-ledger=lift.loss.json lift \
  --profile lpg-csv --config lpg.json --to nquads \
  graph.tar restored.nq
```

Configuration and archive input may independently use `-`, but not
simultaneously because stdin cannot supply both byte streams. A complete
runnable round trip lives in `examples/projection-roundtrip.sh`.

## The loss ledger

`--loss-ledger` is a global flag that surfaces the machine-readable loss record
for a conversion, projection, or lift. The ledger is **always computed**; the
flag only controls where (if anywhere) it is written, via three states:

| Form | Effect |
|---|---|
| absent | silent — the ledger is not surfaced |
| `--loss-ledger` (bare) | render the ledger's JSON to **stderr** |
| `--loss-ledger=PATH` | write the ledger's JSON to **PATH** |

The `=PATH` spelling is required (the bare form takes no value), so the flag never
swallows a following subcommand or query string.

For syntax conversion, the ledger records both the **contract** losses inherent
to a `(source-codec → target-codec)` pair and the **realized** counts the
serializer actually dropped. Projection ledgers use the same versioned schema
but add stable source locations for graph/tabular semantic lowering. A pack
target, a `pack → pack` passthrough, canonical line-sequence N-Quads, and
`csvw-exact` are lossless, so their ledgers are empty.

```sh
# Convert to a star-incapable syntax and inspect what was dropped, on stderr.
purrdf --loss-ledger convert star-data.ttl plain.rdf

# Persist the ledger to a file alongside the output.
purrdf --loss-ledger=convert.loss.json convert star-data.ttl plain.trix
```

## Command-line grammar

The command line is read by one table-driven parser in `src/args`. Each subcommand, option
group and set of choices is declared once as data, and the same declaration drives parsing,
`--help`, `--version` and the legal values a usage error lists. The parser reads only the
arguments it is given: no environment, no file, no terminal, no colour, no suggestions. The
same arguments therefore yield the same text and status on every host.

- Options are long: `--name VALUE` or `--name=VALUE`. A value that begins with a hyphen is
  accepted only by an option declared to take one (`--now`, `--entropy-seed`); write any other
  such value after `--` or attach it with `=`. `--` makes every later word positional.
- An optional-value option (`--loss-ledger`, `--report`, `--explain`) takes its value only
  as `--name=VALUE`; a bare `--name` never consumes the next word.
- Global options (`--canonical-search`, `--gts-*`, `--loss-ledger`, `--jsonld-options`,
  `--geo-profile`) are accepted before and after the subcommand, and listed after a
  subcommand's own options in its help.
- `-h` prints each argument's first paragraph; `--help` and `help [COMMAND]` print every
  paragraph and describe each choice. `--version` prints `purrdf VERSION`, and on a
  subcommand `purrdf-COMMAND VERSION`.
- A usage error names the option, the offending value and the legal values, goes to standard
  error, and exits 2. A command that needs a subcommand and is given no argument prints its
  help to standard error and exits 2.

`purrdf_cli::check_command_line` reads a command line without running it, for hosts and tests.

## Exit codes

| Code | Meaning |
|---|---|
| `0` | success — including every **decided negative verdict** (see below) |
| `1` | runtime failure — a parse/serialize diagnostic, a pack-integrity failure, an I/O error, a result/shape mismatch, a pattern the [`--xpath-regex`](#dated-xpath-pattern-laws---xpath-regex) law refused on a resource limit, a refusal from the entailment boundary (an unserved regime, an unresolved `owl:imports`, an inconsistent premise), an unsupported or structurally incomplete SHACL construct, a ShEx schema whose semantics this boundary cannot supply (an unresolved `IMPORT`, an `EXTERNAL` shape, a semantic action), a [`rules`](#rules) run that fails or passes `--max-term-generating-rounds`, `--max-generated-terms`, `--max-stored-facts` or `--max-join-steps`, a `reason` or `convert --entailment` run that passes `--max-stored-facts` or `--max-join-steps`, or a [`shapes lint`](#shapes-lint) report with a finding |
| `2` | usage error — a malformed command line (the argument parser), or a pipeline usage error such as `-` without an explicit format, `--regime rif` without `--rules`, a malformed `--import` pair, two documents reading stdin, or a flag that names something the selected mode does not produce |
| `3` | a caller-set [execution governor](#execution-governors) stopped a `query`, an `update` or a [`validate`](#validate); or [`consistency`](#consistency) answered `unknown`. **Not a failure**: for `query`, the certified answers are on stdout and the governor report is on stderr; for `update` and `validate`, nothing was produced (a mutation is atomic and a truncated SHACL run cannot license a verdict) and the receipt is on stderr; for `consistency`, the verdict and the full certificate — including which cap it was — are on stdout as always |

On any failure the error's message is printed to stderr and its category becomes
the process exit code; nothing is swallowed.

**A decided "no" is not an exit code.** A `false` ASK, a `not-entailed`
conclusion, an inconsistent ontology, a non-conforming SHACL data graph and a
nonconformant ShEx node all exit `0` and put the answer on stdout. This
distinguishes a decided negative result from a failure to read the input.
The certify verbs are an exception. `shacl verify`, `shacl diff` and
`shapes lint` judge an ARTIFACT the rest of the pipeline depends on, so a
finding there is a refusal of that artifact and exits `1`. Because
[`validate`](#validate) and [`shex`](#shex) must keep stdout a well-formed RDF
or JSON document, each also writes its one-line verdict to **stderr** on every
run, so a shell can branch on conformance without parsing the artifact:

```sh
purrdf validate --shapes shapes.ttl data.ttl > report.nt 2> verdict.txt
grep -q 'shacl conforms true' verdict.txt || echo "shapes violated"
```

**Why a governor trip is its own code.** `1` would put a truncated answer in the same
bucket as a corrupt pack, so a pipeline could not tell "your query was cut short —
here is the certified prefix" from "your query failed and there is nothing to read".
`0` would be worse: a truncated answer reported as a complete one is silently wrong,
and every consumer downstream believes it. So a trip is neither, and it never travels
the error path — it is not printed with the `purrdf:` prefix, because nothing went
wrong.

There is still **no unsupported-regime exit code**, and that is a different question.
A third code used to classify the entailment-regime boundary *the CLI decided for
itself*; `purrdf-entail`'s `materialize` takes a `Materialization` — which carries each
regime's own input — so all seven **materialize** and the classification had nothing
left to classify. The two regimes [`entails`](#entails) does not serve are refused as
ordinary runtime failures (`1`) carrying the boundary's own diagnostic, which names the
regime: the CLI keeps no second list of which regimes that service serves, because a
second list is a second opinion. A budget trip is not a list the CLI keeps either — it
is an outcome the engine itself reports, in a type whose whole design says it is
neither a result nor an error, and an exit code is the only channel a process boundary
has for carrying that distinction.

## License

Licensed under any one of [MIT](https://github.com/Blackcat-Informatics/purrdf/blob/main/LICENSE-MIT),
[Apache-2.0](https://github.com/Blackcat-Informatics/purrdf/blob/main/LICENSE-APACHE),
or [MulanPSL-2.0](https://github.com/Blackcat-Informatics/purrdf/blob/main/LICENSE-MULAN), at your option.

Canonicalizing paths require both `--canonical-search POLICY` and
`--canonicalization-receipts DEST`. The policy is `unlimited` or canonical unsigned
decimal `u64` text, without leading zeros. There is no default. This includes PACK
input verification, PACK output, `convert --canonical`, `consistency` and SHACL
product creation or certification. Ordinary native RDF conversions need neither flag.
Policy-required reasoning services can return `[]` when the actual request needs
no canonical run; the array reports execution, rather than promising a search.

The receipt destination is separate from raw output. `-` writes its JSON array to
stderr. Every constituent run has an independent ceiling; the array states no
aggregate work limit. Exactly one finalized receipt array is emitted per request,
including when several constituent runs occur. Receipts are published before queued
reports and raw output, and on refusal.
Known input, import, raw-output and report aliases are refused before execution.
An evidence I/O refusal retains and reports any original native canonicalization
failure, and a failure to publish evidence prevents raw output publication.

## Configured YAML-LD input

`convert --yamlld-input-options PATH` reads the closed version-one Basic
configuration described in [YAML-LD input options](../../docs/YAML_INPUT_OPTIONS.md).
Every input must be YAML-LD, including during canonicalization or entailment.
Other commands reject this command-local flag. Existing output options remain
independent.

## `yaml-source`

`yaml-source` exports presentation metadata independently of semantic YAML-LD
conversion. Supply a named profile JSON file with an explicit name, version and
namespace:

```json
{"version":1,"name":"authored-yaml","profile_version":1,"vocabulary":"https://example.org/yaml#"}
```

```sh
purrdf yaml-source export --source-iri https://example.org/source --profile profile.json --root-output root.txt source.yaml metadata.nq
purrdf yaml-source reconstruct --root "$(cat root.txt)" --profile profile.json metadata.nq restored.yaml
```

Export writes lossless N-Quads. The stream root is an RDF subject in that graph;
`--root-output` optionally writes the same IRI plus a newline to a distinct named
file. Reconstruction requires that exact root and matching profile and writes
verified original bytes, including BOM, comments and line endings, without adding
a newline. Input and primary output accept `-`; profile and root output require
named files. Aliasing source, profile and output paths is refused. Source bytes
are read raw, including when a filename resembles a compressed format.

The existing file-identity guard supports comparisons of two existing files on
Unix. Other platforms refuse that comparison, including between an existing
profile and source input. Use both stdin and stdout and omit `--root-output` to
avoid paired existing-file comparisons. A new output destination alone still
requires comparing the existing profile and named input.

The profile's optional `bounds.syntax` accepts `max_input_bytes`,
`max_allocation_bytes`, `max_occurrences`, `max_depth`, `aliases` and
`max_documents`. Other bounds are `max_cover_spans`, `max_partition_bytes`,
`max_statements`, `max_payload_bytes`, `max_projection_bytes` and
`max_decode_bytes`. All numeric bounds are unsigned integer lexemes through
4,294,967,295; `aliases` is boolean. Omitted fields inherit the native defaults:
16 MiB input, 128 MiB lexical storage, 1,048,576 occurrences/documents, depth 128,
aliases enabled, 2,097,153 cover spans, 64 MiB partition, 2,097,152 statements,
512 MiB payload/projection each and 256 MiB decode storage.

Profile JSON acquisition is capped at 16 KiB; its decoder separately admits
128 KiB, four containers and 64 values. Native profile construction, source
acquisition, Lex, partition, projection, copied root and reconstruction phases
have separate ownership. Reconstruction's `--max-rdf-bytes` defaults to 64 MiB
and limits raw acquisition only; caller RDF/parser storage is outside native
decode admission. Export uses the existing streamed serializer, with its
proportional SerGraph/index and separate 64 KiB staging window. There is no
total output-byte or combined process-memory promise.
