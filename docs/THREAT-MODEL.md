<!-- SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca> -->
<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# PurRDF threat model

This document defines what PurRDF protects, from whom, at which boundary, and on what
evidence. [`SECURITY.md`](../SECURITY.md) says how to report a vulnerability; this
document says what counts as one. Each boundary names the contract that governs it and
links that contract instead of restating it.

A system that reasons over PurRDF output can act on a wrong answer that looks right. A
visible parse failure costs less than a silent mis-parse, an unsound "valid" verdict or an
answer presented as complete when it is not. The model therefore separates the claims PurRDF
makes and states which evidence supports each.

## 1. Scope

PurRDF is a library, a command and three language bindings over one engine. It runs inside
a host process. It has no network listener, no user account, no session and no principal.
The host supplies every capability the engine uses: bytes, keys, the clock, randomness,
network exchanges and storage. In scope:

- the Rust crates, the Python package, the WebAssembly package and the C library;
- the `purrdf` command;
- the release pipeline that produces the published crates and packages.

Out of scope: the host application, its operating system, its network, the custody of
signing and encryption keys, and any downstream ontology or service that consumes PurRDF.

## 2. Attacker capabilities

| Attacker | Controls | Does not control |
|---|---|---|
| Document author | The bytes of a document, schema, query, update, GTS container, JSON-LD context or shape graph that the host passes to PurRDF | The host's limits, profile choice, keys or vocabulary configuration |
| Remote peer | The response to an exchange that a host transport performs on behalf of a federated query | The decision to make the exchange, which belongs to the query and the host transport |
| Signer | A well-formed signature under a key the host does not trust | Which keys the host resolves as trusted |
| Local caller across a binding | Handle lifetimes, buffer sizes and call order across the C, Python and WebAssembly boundary | Memory safety of the engine's safe Rust |
| Supply-chain actor | A published dependency, a build input or a release workflow input | The pinned lock state and the release attestations once published |

PurRDF does not defend against an attacker who holds a trusted signing key, controls the
host process, or can modify the library after it is linked.

## 3. Assets

| Asset | Property that matters |
|---|---|
| Host availability | A hostile input cannot exhaust memory, time or stack beyond a finite budget the host chose |
| Host memory safety | Engine code is safe Rust; unsafe code is confined to FFI, SIMD and host imports |
| Dataset content | What the host reads back is what a verified source contained |
| Identities and digests | A canonical digest or content identifier names exactly one dataset or payload |
| Verdicts | A shape-validation, signature or completeness verdict is never more favourable than the evidence allows |
| Keys and plaintext | Signing and encryption keys are supplied by the host through typed key arguments, and the portable signing interfaces obtain no ambient entropy |
| Released artifacts | A published crate or package matches the source and workflow that produced it |

## 4. Trust boundaries

| Boundary | Untrusted side | Enforced by | Governing contract |
|---|---|---|---|
| Document ingestion | Bytes of Turtle, TriG, N-Triples, N-Quads, RDF/XML, JSON-LD, YAML, JSON, TOML, Markdown and JSON Schema | Codec scanners with typed refusals; per-codec limit records for JSON-LD expansion, context, flattening, compaction and framing; nesting and string ceilings in the shared JSON reader | [Conformance corpora](CONFORMANCE.md) and each codec crate's README |
| Query and update | SPARQL text and the data it ranges over | Caller-supplied governors: ceilings that decide an outcome and never an answer | [SPARQL governor profile](SPARQL-GOVERNOR-PROFILE.md) |
| Remote effects | The response of a federated exchange | An injected transport; the evaluator charges and polls before dispatch and inspects the outcome on return | [SPARQL governor profile](SPARQL-GOVERNOR-PROFILE.md), section 8 |
| GTS container | A GTS file or stream | Bounded read entry points with a finite read-limit record; strict envelope parsing; hash-chain verification | [`purrdf-gts` README](../crates/gts/README.md) |
| GTS signatures | A COSE signature and its protected header | One strict envelope parser; three verdicts: valid, unverified, invalid | [`purrdf-gts` README](../crates/gts/README.md) |
| GTS encryption | Ciphertext and its associated data | Authenticated encryption; keys supplied by the host | [`purrdf-gts` README](../crates/gts/README.md) |
| Native bindings | Calls across the C ABI, Python and WebAssembly | A caught panic becomes a status at the C boundary; handles and buffers have stated ownership | [`purrdf-capi` README](../crates/rdf-capi/README.md) |
| Caches and artifacts | Prepared products, generated files and stored digests | Content identities and byte-deterministic serializers | [Canonicalization profile](RDF12-CANON-PROFILE.md) |
| Release infrastructure | Dependencies, workflow inputs and publication credentials | Locked sources, an advisory gate on every tracked Cargo lock, trusted publishing, build-provenance attestations and an SBOM | [Release process](RELEASE.md) |

## 5. Claim classes

PurRDF makes six kinds of claim. Each is stated separately because evidence for one is not
evidence for another.

| Claim | Meaning | Established by | Not established by |
|---|---|---|---|
| Integrity | The bytes or dataset were not altered after they were produced | Hash-chain verification of a GTS log; a canonical digest equal to a pinned digest | A successful parse; a signature the host did not resolve |
| Authenticity | A named key produced the content | A signature that verifies under a key the host resolved and trusts | A well-formed signature under an unresolved key, which stays unverified; a key identifier that matches |
| Authorization | A principal may read, write or run something | The host's own access control | Anything inside PurRDF: it has no principal or policy model, so a valid signature or a conforming shape is never an authorization |
| Completeness | The result contains everything the input implied | The answer-completeness interval of a governed execution; an intact log from first frame to last | A result returned without the interval; a log whose tail the host never checked |
| Determinism | The same input and configuration give the same bytes | Byte-exact goldens and frozen vectors; fixed-key tables; no ambient entropy or clock in an output path | A governed quantity that depends on the clock, which the profile marks as such |
| Availability | The operation finishes within a stated budget | A finite caller-chosen budget, with the refusal typed when it trips | A legacy entry point that predates the budget records |

A shape-validation report is evidence about conformance to the shapes the host supplied. It
does not show that the data is true, that its source is authentic or that the data is
complete.

## 6. Which entry points suit hostile input

Hostile input needs a bounded entry point with limits the host sets. A bounded entry point
takes a limit record and refuses with a typed error when the input passes it. The GTS reader
offers finite defaults for ordinary imports. A legacy entry point that predates its limit
record keeps its unbounded contract, and a host does not use it on hostile bytes. Each
codec's README names its bounded entry points.

A host that ingests hostile input:

- selects a bounded entry point and states every limit instead of relying on a default;
- treats a typed refusal as a verdict that the input exceeded a budget, not as a parse
  failure of valid input;
- runs a query under a governor and reads the completeness interval with the rows;
- resolves signing keys itself and accepts only a valid verdict as authenticity.

## 7. Remote effects

A library call performs no network exchange of its own. A federated query reaches the network
only through a transport the host injects. The evaluator charges each request before dispatch
and checks the outcome when the call returns. A transport that ignores the stop signal is
still bounded per request, and it forfeits the positional-prefix claim of a partial result,
never the multiset bound. A host that must forbid remote effects supplies no transport.

## 8. Native bindings

The Rust crates are memory safe by construction. The C library catches an unwinding panic at
its boundary and returns a panic status; an aborting panic and any process abort are not
contained. Handle lifetime misuse and buffer ownership are documented per entry point. The
Python and WebAssembly bindings adapt inputs and ownership to the same engine; a refusal in
the engine is the refusal the binding reports.

## 9. Release infrastructure

Each published crate receives a build-provenance attestation, the package set receives an
SBOM and its attestation, and crates.io publication uses trusted publishing. Every tracked
Cargo lock is checked against a pinned, freshness-checked advisory snapshot on pull requests
and on a schedule. These controls establish where an artifact was built and which locked
components it contains. They do not establish that a dependency is free of a vulnerability
that no advisory describes, and they do not cover the Python, npm and release-tooling
dependency systems.

## 10. Secure profiles

Four versioned profiles compose the budgets the engine already has. Each carries finite
budgets, a network policy and a version, and is readable from the library
(`purrdf_validate::profile`) and from the Python (`secure_profiles`), WebAssembly
(`secureProfiles`) and C (`purrdf_secure_profiles`) surfaces, with the same identifiers,
versions, budgets and refusals. No profile applies by default: a caller selects one by
identifier and version.

| Profile | Boundary | Composes | Network policy |
|---|---|---|---|
| `purrdf-secure-document-ingestion` | Document ingestion | The JSON-LD source document limits (input bytes, depth, values, string bytes) with repeated member names refused, YAML-LD admission controls with aliases refused, the JSON-LD expansion allocation. A host selects it with the `secure_profile` member of a document request or of the RDF input options; the profile replaces the `yaml_ld` and `expansion` controls, and formats other than JSON-LD and YAML-LD take the input byte ceiling only | Denied |
| `purrdf-secure-query-execution` | Query and update | The SPARQL execution governors, every dimension named; an `UPDATE` takes the same ceilings without the answer cap | Catalog, deny by default |
| `purrdf-secure-offline-reasoning` | Offline reasoning | The entailment-regime stored-fact, join-step and term-arena limits | Denied |
| `purrdf-secure-gts-import` | GTS container, signatures | The GTS whole-read limits, finite in every dimension, beside the caller-pinned authenticated import | Denied |

A published budget is the largest value a caller may select under the profile. A request may
lower a budget and may not raise it, name an unknown budget, or select an unknown identifier
or version; each refusal has a stable code (`unknown-profile`, `unsupported-version`,
`unknown-budget`, `budget-above-ceiling`, `malformed-request`; the last has four typed causes in Rust). A profile names no wall
deadline, which is the host's clock. The query profile's network policy is the deny-by-default
host network profile: the caller lists each reachable destination and the host transport
enforces the resolved-address boundary.

Only the document ingestion profile is consumed by the operation it governs, through the
`secure_profile` member. Admitting the other three returns their limits and installs
nothing: the host passes the query ceilings to the governors of the query it runs and
configures that query's transport from the network profile, passes the reasoning limits to
the materialization it starts, and builds the authenticated import policy from the GTS read
limits beside its trusted keys and expected head. Admission alone bounds no execution and
is no evidence that a key, head or signature check ran.

## 11. Limits of this model

- A secure profile binds a boundary to named budgets only for a host that selects it
  (section 10 lists the four); a host that selects none chooses its own limits. For the
  query, reasoning and GTS profiles the host also passes the admitted limits to the
  operation it runs.
- The model describes what the library enforces. A host that bypasses a bounded entry point,
  trusts an unresolved key or discards a completeness interval is outside it.
