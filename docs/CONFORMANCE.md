<!-- SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca> -->
<!-- SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0 -->

# Conformance

Every PurRDF engine is gated by its official test suite. The suites are
vendored and **byte-frozen** in-repo — never hand-edited, and SHA-256-verified
on every `make check` by `scripts/check-corpus-frozen.py` so a silent content
edit fails the build. The harnesses assert **exact counts** in both directions
(a new failure breaks the build, and so does a silently-fixed expected-failure —
XPASS discipline), and every expected-failure ledger entry carries a precise
reason, so the ledgers double as roadmaps.

Native Rust owns the full semantic and conformance corpora. WASM compilation,
package/ABI qualification and focused execution are separate gates. The
`make wasm-test` lane selects named target-sensitive cases, with their exact
obligations and native owners documented in [WASM test ownership](WASM_TESTING.md).

## FixedHasher qualification

The default native tests replay the frozen FixedHasher vectors and check
dispatch and field handling. Run `make fixed-hasher-qualification` for the
full-scale portable avalanche, collision and distribution trials. On a host
with AES instructions, run
`RUSTFLAGS='-C target-feature=+aes' make fixed-hasher-aes-qualification` for
the portable and AES trials together. Both targets require every named case
to execute. Hosted CI runs portable qualification on x86-64 and Arm, and
both functions on AES-enabled Arm.

## GTS v2 native observations

Use the [pinned supplier suite](https://github.com/Blackcat-Informatics/gmeow-gts/blob/49b839649c3527ecccd380bbe4958fb6689c01a6/docs/GTS-CONFORMANCE.md).
Use absolute paths for `GTS`, `OUT` and `INPUTS`. Cargo runs the
observer from the crate directory. Set `GTS` to the supplier checkout
and `OUT` to a new directory under `.stage/`. Keep the expanded input
archive in a separate directory `INPUTS` that contains `vectors/v2`.

### Forward work, prefixes and indexed reads

Run `make gts-v2-forward GTS="$GTS" OUT="$OUT"` with Python 3.11 or later,
`zstd` and `jq`. This is the native CI comparison. It runs the pinned
supplier checker on 530 selected jobs from 100 descriptions. The
native harness compares 52 authority and discovery operations from three
descriptions, 39 admission jobs from 20 descriptions and 19 publication
operations from one description. These
selections have their own authenticated schedules. The P7 stream
entries cover three work-credit jobs and eleven prefix jobs. Treat these
14 results as diagnostics. File acceptance requires registry 3 in every
generation 2 segment, including recovered segments. The indexed
selection authenticates its own job list and measures every input digest.
The comparison rejects duplicate identities and missing fields.

| Entry | Jobs | Evidence |
| --- | ---: | --- |
| P1 payload references | 14 | Target resolution, capacity, parity and repair |
| P1 admission | 10 | First-item depth refusal, shallow typed failure, checked append and the recovery marker |
| P1 field positions and hash contexts | 50 | Field grammar, shortest representations, context labels and extended output |
| P1 and P9 generation dispatch | 9 | Unsupported versions, malformed maps, both generation claims and independent first-generation results |
| P2 file findings | 5 | Empty, foreign, torn, undelimitable and unsupported-generation inputs with exact finding bytes |
| P4 chunking and digests | 7 | Cut boundaries, end of input, gear table, unit and payload digests |
| P5 segment summaries | 18 | Claims, written term IDs and range selection |
| P5 string indexes | 26 | Twenty reads across both access modes and six key sets |
| P5 source indexes | 16 | All six families, checked locations, counts, trust and limits |
| P5 range roots and proofs | 56 | Prefix roots, inclusion and consistency proofs, an empty file extension, detached verification and findings |
| P5 parity | 4 | Field tables, matrix coefficients, two erased data shards and encoded span sizes |
| P6 signatures | 4 | Composite key identity, subject, message representative, deterministic signature and verification |
| P7 admission and records | 19 | Closing indexes, sealed storage, custody, append lineage, dedicated segments, empty input and two example declarations |
| P8 sealing | 31 | Standalone cipher, HMAC, key schedule, recipient key length and X-Wing known answers |
| P8 recipient snapshots | 34 | Source visibility, disclosure, delegated inline queries and reuse under fresh grants |
| P10 snapshot locators | 18 | Whole and forward reads of the specified prefixes and suffixes |
| P10 descriptor catalogs | 33 | Physical lookups, class discovery, scope checks, withheld blocks and request counts |
| P10 descriptor shapes | 43 | Page grammar, manifest fields, reference depth and admission |
| P10 descriptor decisions | 36 | Core results, advisory and required claims, binding, withheld evidence and count limits |
| P10 paged descriptors | 22 | Split keys, certified coverage, ordered residuals, paths, shard mappings, repeated bindings and visibility |
| P10 snapshot budgets | 20 | Physical requests, verified pins, missing extents, block and decoded byte limits for cold, observed and cached reads |
| P10 compound queries | 29 | Supplied primitive scans, proof sets, graph scopes, multiplicities, partial counts and correlated decisions |
| P10 standalone discovery | 6 | Reproduced publication, explicit and default selections, repacked leaf ranges and a linked invocation |
| P10 public authority | 46 | Manifest integrity, exact derivation grants, independent release selection and linked invocations |
| P10 descriptor witnesses | 10 | Display labels, lexical keys, tokens, scope, duplicate entries and posting lists |
| P12 directory boundaries | 5 | Directory digest, proof bytes, chunk length and sibling count for 31 to 4096 pages |
| P12 executable releases | 4 | Inert inspection, Wasm and Lua publication, absent code and unsupported runtime |
| P12 publication operations | 19 | Private release visibility, interrupted decisions, arithmetic, guest calls and resource limits |
| PF-files safe extraction | 22 | Component mapping, collisions, link order, metadata, resolution and publication decisions |
| PF-files publication | 8 | Simulated exchange failures, guarded reversal and authorized recovery of both orientations |
| PF-stream examples | 2 | Encoded stream and container profile findings |

The admission selection checks every requested field against the pinned
case or its authenticated companion. The first-item diagnostics and the
empty extension proof use files with no open segment. No diagnostic
qualifies an input as a registry 3 file. An empty file accepts an append.
Foreign and first-generation inputs leave the sink untouched. Verify
the emitted recovery marker against the supplied pattern. Check index
claims on both bytewise and whole-prefix feeds. Construct the signed
tail, sealed index and append examples locally with registry 3 and
collect their actual positions, deliveries and findings. Compare
visibility with and without the supplied snapshot key. Check that
forbidden inner storage stops before decompression or reference lookup.
Each dedicated segment starts a new run after a readable predecessor.
Neither a
profile finding encoded in isolation nor a documented reader declaration
qualifies a file or grants a capability.

The P8 recipient cases use the original source and private publication.
Each successful cold query makes four range requests. A warm query under
the same grant makes three. A change of principal or policy blocks reuse
before any further request. The comparison covers the inline manifest
and its nested registry 3 derivation. A successful range query alone
cannot establish the outer commitment.

For P10 authority, authenticate the manifest range and each signed
registry 3 segment. Check the direct signature and covering commit
before applying an independent grant. Treat state identifiers as
caller inputs. Compare 19 delegation cases, 13 checkpoint cases,
one combined case and 13 linked invocations. Check each invocation
against its source digest and arguments. Leave out the 19 local
reconstructions and the invocation for an appended publication.
Their required source prefixes cannot qualify under registry 3.

For standalone discovery, verify every segment and the closing
commit of the supplied layout before measuring cold access.
Reproduce the publication suffix from the single offer. Compare
the state selector with the default selection under both exact and
prefetched reads. Check the linked invocation against the measured
transport. Read the SPOG leaf in each packing and compare its ranks,
dataset digest and physical ranges. These checks establish publication
integrity and transport only. They do not certify the source fold.

For the detached P12 proofs, derive every identifier from its ordinal.
Verify the supplied proof against the computed directory digest and
compare its bytes with a fresh proof. These jobs have no GTS file,
generation or authority to validate.

For the paged cases, build the native projection from the supplied
dictionary and quads. Compare the physical blocks through the catalog
against the standalone segment. The publication supplies its own manifest
and authority comes from local reconstruction. Test withheld leaves,
altered fences and missing records separately. The symbolic fold and
join cases check the selected inputs and multiplicities. They make no
claim about host execution or general SPARQL coverage.

For P5, build every inclusion proof and every nonempty prefix consistency
proof from the supplied identifiers. Derive the old roots independently
of the expected proof array. Verify every constructed proof against the
given commitment. Authenticate detached inputs against the same suite
manifest and compare both the finding bytes and the named result.
The parity example uses the leading bytes of each zero-padded native
shard. Encode the parity, erase both specified columns and verify the
reconstructed data against the original shard digests.

The physical catalog cases supply layout segments. Authenticate their
digests in the suite manifest and append a local publication suffix to
a private copy. Count requests from the selected manifest onward.
Measure prefix-only results on a separate reader for the two omission
controls. A prefix scan alone cannot establish required discovery.

The abstract descriptor cases supply symbolic bindings, core rows
and verification or attestation results. Their P10 section 8.6 reader
implements descriptor revision 1 of kinds 1 through 4. Report other
revisions as unsupported in that invocation. Exercise the paged
capabilities separately under section 8.7. Both use the same native
decision rules. Required mode selects required claims only.
Accelerator mode skips those claims. The abstract input can include
a finding for a class outside the query. Only a serving class can
block the decision. The native tests check catalog discovery separately.
The abstract cases supply no evidence for a physical payload or signature.

Validate the opener of every generation 2 segment before using selection
evidence. A registry 3 reader declaration alone does not qualify a file.
Keep diagnostic comparisons of earlier inputs separate from acceptance.
For substring and source probes, take only the requested coordinates,
keys, literals and budgets from the case. Derive decisions, signers,
locations and charges from the native reader. Check exact offsets by
scanning independently of the filter.

The core entry points `Stream::core_with_work` and
`read_core_with_file_outcome` read generation 2 with registry 3 and no
application profiles. A generation 1 opener yields an unsupported-generation
finding. A readable segment with a profile yields a profile-not-checked
finding. Use `Stream::core_with_dispatch` for declarations that accept
either generation without application profiles. The ordinary readers
retain their generation and profile checks.
The observations use the core entry points to match the P7 input
declarations. The native encoder emits the complete report at each point.

The forward observer compares one-byte feeds with the widest feeds that
preserve observation points. The chunking case also uses seven-byte and
4,096-byte feeds. At each every-prefix boundary, a fresh reader declares
end and must reproduce both the live report and its ordered arrivals.
Prefix observations include the requested file, segment and frame
records. Observe the undelimitable first byte at both end declarations.
Work observations include the debits and terminal stops.

| Forward case | Cryptographic units spent | Outcome |
| --- | ---: | --- |
| Fragmentation with 633 credits | 566 | Stops at signature verification, stage 5 |
| Fragmentation with 634 credits | 634 | Completes |
| Pending signature with 708 credits | 708 | Completes after checking both subjects |

Two other pending signature rows and all three recovered sealed forward rows
carry historical registry declarations.

The separate forward observation file covers eight sealed credit settings
and two cancellation settings. The sealed stops match the frozen whole-read
stop records. A one-byte feed and a single-chunk feed give identical forward
observations.

| Sealed credits | Cryptographic units spent | First refused stage |
| ---: | ---: | --- |
| 0 | 0 | 9, key input |
| 643 | 576 | 9, key input |
| 644 or 681 | 644 | 1, key resolution |
| 682 or 703 | 682 | 2, sealed opening |
| 839 | 772 | 5, signature verification |
| 840 | 840 | Completes |

The cancellation signal stops the forward read at stage 9 before any
debit or arrival. The control with no signal completes.

All 11 current PF-bundle work-credit operations match the strict comparison.
The observations cover stops before and inside child reads, the credits
reported at child entry, and cancellation at the named child boundary.

### Supplemental and nested operations

Run these probes after the forward comparison. Keep their output separate
from the scheduled forward records.

```sh
export PURRDF_GTS_QUALIFICATION_VECTORS="$GTS/vectors/v2"
export PURRDF_GTS_QUALIFICATION_SUPPLEMENTAL="$OUT/observed-supplemental.json"
export PURRDF_GTS_QUALIFICATION_NESTED="$OUT/observed-nested.jsonl"
cargo test --locked -p purrdf-gts --lib -- --exact --ignored \
  v2::forward::session::qualification::supplemental::supplemental_registry_three_forward_work_observations
cargo test --locked -p purrdf-gts --test v2_work_budget \
  registry_three_nested_work_observations -- --exact --ignored
python3 -B "$GTS/scripts/check_v2_conformance.py" --scope current \
  --entry PF-bundle/work.json --compare "$OUT/observed-nested.jsonl"
```

### Whole-file comparison

The whole-file observer consumes the complete current JSONL schedule
as emitted by the pinned checker. It selects 2,443 whole reads with either generation claim,
no profiles, no simulated source failure and no requirement to hold
the reference encoder. The corpus specifies implicit declarations in
the record header. Selection reads only the declaration. The observer
executes the native reader on the measured bytes with the case's
capacities, work credits, signature inputs and sealing inputs.

Two P9 jobs also require `first_generation_result`. Run the native
first-generation reader separately on the entire input. Supply its
ordered diagnostic JSON as the companion result. The checker compares
these bytes with the diagnostic report inside the dispatched P7 envelope.
This includes any findings for trailing items in the mixed input.

```sh
python3 -B "$GTS/scripts/check_v2_conformance.py" --verify --inputs "$INPUTS"
python3 -B "$GTS/scripts/check_v2_conformance.py" --scope current --list > "$OUT/current.jsonl"
export PURRDF_GTS_QUALIFICATION_VECTORS="$GTS/vectors/v2"
export PURRDF_GTS_QUALIFICATION_INPUTS="$INPUTS"
export PURRDF_GTS_QUALIFICATION_JOBS="$OUT/current.jsonl"
export PURRDF_GTS_QUALIFICATION_OUTPUT="$OUT/whole.jsonl"
cargo test --locked -p purrdf-gts --lib -- --exact --ignored \
  v2::forward::session::qualification::whole::registry_three_whole_observations
python3 -B "$GTS/scripts/check_v2_conformance.py" --scope current \
  --inputs "$INPUTS" --compare "$OUT/whole.jsonl"
```

The final command compares against all 4,397 current jobs. The whole
selection alone leaves 1,954 missing records and returns a failure.
Inspect each reported mismatch separately. A successful observation
run proves execution only. The pinned comparison includes diagnostic
reads of earlier openers. Only generation 2 files with registry 3 in
every segment qualify as current output. Keep earlier declarations out
of writer acceptance even when the reader reproduces the recorded findings.

### Registry 3 storage comparisons

Run the 160 P4, P7 and P9 observations on x86-64. Export
`GTS_ZSTD_REFERENCE` with the absolute path of the executable built by the supplier's
[`scripts/zstd-reference.sh`](https://github.com/Blackcat-Informatics/gmeow-gts/blob/9f03004569002d8b9bf3669e0110e56f4e77c254/scripts/zstd-reference.sh).
The observer requires version 10507. Use the pinned corpus checkout
for `GTS`. The target creates a new `storage` directory under `OUT` and
authenticates the schedule for 133 descriptions. It selects four
P4 canonical outputs, ten P7 and P9 reads, 36 operations on raw
payloads and 110 P9 conversion jobs. It never opens the four P4 source
files as generation 2 inputs.

```sh
mkdir -p "$OUT"
make gts-v2-storage GTS="$GTS" OUT="$OUT/storage"
python3 -B "$GTS/scripts/check_v2_conformance.py" --scope current \
  --inputs "$INPUTS" --compare "$OUT/storage/storage.observed.jsonl"
```

The Rust test checks the 160 observations against the authenticated
records. The final command is a diagnostic over the entire schedule.
With this file alone it reports 4,237 missing records and exits 1.
Inspect field mismatches separately.

The selection includes the P4 declaration projections, P7 construction,
foreign and sealed reads, and the four combinations of converter and reader
encoder access in P9. Compare converter proof fields independently of
the reader's storage verdict. The raw operations check P4 chunk
boundaries and the P7 thresholds of 64 input bytes and a saving
greater than 16 bytes.

For each of 13 P7 frame positions, authenticate the decoded and stored
inputs, reproduce the storage choice and compare the exact stored bytes.
Decode compressed frames independently. Parity uses plain storage.
Reconstruct both 64 MiB terms payloads from their recipes. The repeated
letter case retains the stored frame. The generated alphabetic case
retains only its length and digest. These comparisons cover individual
payloads and make no claim about the enclosing file.

For P9 the input file supplies the first source. A group can also embed
additional first-generation sources in its conversion records. The
observer converts each input, verifies the proof against the reconstructed
registry 3 file and reports the measured bytes or stop. One grouped
case has an earlier registry in the first source. Seven other jobs
require the digest of a separate result file whose opener declares
registry 1. The selection excludes all eight jobs. Agreement with an
inline registry 3 result cannot qualify the separate file.

### Generic certification admission and explicit verification

The native P11 verifier applies the 40 negative input recipes, including
edits, grant changes, limits and checkpoints. The host trust provider
requires OpenSSL with the signature algorithms in the P11 fixtures. Use
`PURRDF_TEST_OPENSSL` to select its absolute path. The default is
`/usr/bin/openssl`. The observer checks local fixtures against the supplier
and hashes the edited input. It reports the verification status, the last
verified head and the relation to a supplied checkpoint. The four manifest
records include the verified signer certificates, prefix digests, timestamp
and head. Verify the prefix before the final carrier to obtain the parent.

All four manifest files start with a registry 1 segment. Their carrier
signatures cover the original bytes. The verifier retains that evidence
and reports each complete file as invalid. The same applies to two
checkpoint cases in the negative manifest. The two comparisons report
these disagreements with the pinned corpus. Run the admission check
independently of those results.

The generic reader runs all 17 admission recipes in both access modes.
The observer reports the first generic finding and any independent commit
finding from the whole read. It measures the explicit verifier's evidence
charge during both reads. For each of the three cases with malformed
cryptographic material, it joins the explicit status by negative job number
and checks the edited input digest and suite digest before reporting it.

```sh
export PURRDF_GTS_QUALIFICATION_CERTIFICATION="$OUT/certification.jsonl"
export PURRDF_GTS_QUALIFICATION_HEADS="$OUT/heads.jsonl"
export PURRDF_GTS_QUALIFICATION_ADMISSION="$OUT/admission.jsonl"
cargo test --locked -p purrdf-gts --test v2_certification -- --exact --ignored \
  registry_three_certification_observations
python3 -B "$GTS/scripts/check_v2_conformance.py" --scope current \
  --entry P11/negative.json --compare "$OUT/certification.jsonl"
python3 -B "$GTS/scripts/check_v2_conformance.py" --scope current \
  --entry P11/manifest.json --compare "$OUT/heads.jsonl"
cargo test --locked -p purrdf-gts --lib -- --exact --ignored \
  v2::certification::qualification::registry_three_admission_observations
python3 -B "$GTS/scripts/check_v2_conformance.py" --scope current \
  --entry P11/admission.json --compare "$OUT/admission.jsonl"
```

### Forward results and sparse queries

Use the same current schedule and verified inputs. The forward observer
runs 48 jobs that request only a final forward `read_result` and 42
additional core jobs that also request `stream_points`. The eleven prefix
jobs in the CI selection have separate output. Feed the full input up
to each requested boundary and then repeat with one-byte chunks. Compare
the arrival listing, report digest and requested finding and fold fields
at each point. At declared end include every segment, recovered opener,
earlier damage and charge refusal. The sparse observer executes the 99 range queries and the index admission case. For each
query, the host records every requested range including a failed request.
`RangeAnswer::charged` also includes charges for decompressed bytes.
The two index payloads in the admission case use the given type runs
with empty directories. This exercises the sparse claim check without
inventing file offsets for that case.

The full comparison reports a difference for `P7/stream-read-failed.json`.
The source fails at byte 17 for eight bytes. P7-52 requires the
undelimitable input finding from the point it occurs. Keep that finding
for the first 17 bytes and record the terminal read failure separately.
The frozen `failed_read_result` contains only the latter finding, so the
stream point digest differs too. The independent uninterrupted read
agrees. Keep all three fields in the comparison.

```sh
zstd -d --long=27 --output-dir-flat="$INPUTS/vectors/v2/P7" \
  "$GTS"/vectors/v2/P7/idx-*.bin.zst \
  "$GTS"/vectors/v2/P7/read__three-accesses-after-region.bin.zst
export PURRDF_GTS_QUALIFICATION_OUTPUT="$OUT/forward.jsonl"
cargo test --locked -p purrdf-gts --lib -- --exact --ignored \
  v2::forward::session::qualification::registry_three_forward_results
export PURRDF_GTS_QUALIFICATION_OUTPUT="$OUT/sparse.jsonl"
cargo test --locked -p purrdf-gts --lib -- --exact --ignored \
  v2::forward::session::qualification::sparse::registry_three_sparse_observations
```

The nine P5 collection operations use the requested probe and output limits.
Compare each successful batch with individual probes, then scan the
stream in logical order. An unavailable unit leaves coverage incomplete.
Report the collection input's probe limit even when the named source
case uses a different limit.

```sh
export PURRDF_GTS_QUALIFICATION_OUTPUT="$OUT/collection.jsonl"
cargo test --locked -p purrdf-gts --lib -- --exact --ignored \
  v2::forward::session::qualification::registry_three_collection_observations
```

To compare all observed jobs together, run

```sh
cat "$OUT/whole.jsonl" "$OUT/forward.jsonl" "$OUT/sparse.jsonl" "$OUT/work.observed.jsonl" \
  "$OUT/prefix.observed.jsonl" "$OUT/indexed.observed.jsonl" \
  "$OUT/recipient.observed.jsonl" "$OUT/authority.observed.jsonl" "$OUT/admission.observed.jsonl" \
  "$OUT/primitives.observed.jsonl" "$OUT/publication.observed.jsonl" \
  "$OUT/storage/storage.observed.jsonl" "$OUT/collection.jsonl" \
  "$OUT/observed-nested.jsonl" "$OUT/certification.jsonl" \
  "$OUT/heads.jsonl" "$OUT/admission.jsonl" > "$OUT/observed.jsonl"
python3 -B "$GTS/scripts/check_v2_conformance.py" --scope current \
  --inputs "$INPUTS" --compare "$OUT/observed.jsonl"
```

Compare all 4,397 current jobs. Count a job only when every requested
field agrees. Report missing jobs and every field that differs
for each mismatch. A missing job or differing field fails the comparison.
Keep file eligibility separate from the comparison count. The pinned
P6, P7 and P11 cases include earlier openers that prevent canonical
verification or certification.

## Single conformance matrix

The native Rust W3C harnesses **and** the Python rdflib drop-in gate are
reported together as one scoreboard: all suites green and reported in CI as a
single conformance matrix, with every gap skip-listed with a reason and never
silently passed. Run it locally:

```sh
make conformance            # aggregates every suite below into one table
```

The aggregator (`scripts/conformance-matrix.py`) runs each suite in a fixed
order, scrapes its own scoreboard line, and prints per-suite
**pass / xfail-or-skip / fail** counts with an overall **RED/GREEN** verdict. It
exits non-zero on any unexpected failure — a red run, an XPASS, or a stale
ledger key — and, under CI, appends the matrix to the job summary via
`$GITHUB_STEP_SUMMARY` (see the `conformance` job in
[`.github/workflows/ci.yaml`](../.github/workflows/ci.yaml)). It never mutates a
frozen vector or weakens a gate; it is a pure reporter over the existing
harnesses.

Last complete matrix snapshot — generated by `make conformance` and **drift-guarded in
CI** (the gate fails if this block is stale). Regenerate after a legitimate
change with `python3 scripts/conformance-matrix.py --write-doc`:

<!-- BEGIN GENERATED: conformance-matrix -->
| Suite | Source | Pass | XFail/Skip | Budget | Fail | Status |
| --- | --- | ---: | ---: | ---: | ---: | :---: |
| IRI (RFC 3987 / RFC 3986 resolution) | W3C IRI + RFC vectors | 29 | 0 | 0 | 0 | GREEN |
| RDFC-1.0 canonicalization | W3C rdf-canon | 6 | 0 | 0 | 0 | GREEN |
| RDF 1.2 canonicalization profile | purrdf-rdfc12 v3 (first-party) | 14 | 0 | 0 | 0 | GREEN |
| Syntax codecs (Turtle/TriG/NT/NQ/RDF-XML) | W3C rdf-tests | 264 | 0 | 0 | 0 | GREEN |
| SPARQL 1.0/1.1/1.2 evaluation (full corpus) | W3C `sparql10` + `sparql11` + `sparql12` + first-party | 1393 | 0 | 0 | 0 | GREEN |
| SPARQL 1.0 unlisted vendored files | W3C data-r2 files no upstream manifest lists | 1 | 0 | 0 | 0 | GREEN |
| SPARQL 1.0 sort order under RDF 1.2 | W3C data-r2 extended evaluation root | 1 | 0 | 0 | 0 | GREEN |
| SPARQL CONSTRUCT (first-party corpus) | purrdf-construct (first-party) | 29 | 0 | 0 | 0 | GREEN |
| SPARQL DESCRIBE (first-party corpus) | purrdf-describe (first-party) | 16 | 0 | 0 | 0 | GREEN |
| SPARQL CDT (SEP-0009, vendored corpus) | awslabs/SPARQL-CDTs | 658 | 0 | 0 | 0 | GREEN |
| SPARQL execution governors | purrdf-sparql-governors (first-party) | 57 | 0 | 0 | 0 | GREEN |
| SPARQL embedding kNN (first-party) | purrdf-embedding-knn (first-party) | 15 | 0 | 0 | 0 | GREEN |
| HNSW approximate kNN (first-party) | purrdf-hnsw (first-party) | 93 | 0 | 0 | 0 | GREEN |
| GeoSPARQL 1.1 determinism corpus | purrdf-geo (first-party; OGC 22-047r1) | 20 | 0 | 0 | 0 | GREEN |
| Entailment (OWL 2 DL consistency) | W3C OWL 2 test suite | 262 | 0 | 0 | 0 | GREEN |
| Entailment (OWL 2 RL, W3C entailment tests) | W3C OWL 2 entailment tests | 50 | 0 | 0 | 0 | GREEN |
| SHACL Core + SHACL-SPARQL | W3C data-shapes | 129 | 0 | 0 | 0 | GREEN |
| SHACL 1.2 (Core, SPARQL, node expressions, rules, SPARQL RL) | W3C `shacl12-test-suite` | 801 | 0 | 0 | 0 | GREEN |
| SHACL 1.2 unlisted vendored files | W3C `shacl12-test-suite` files no manifest includes | 1 | 0 | 0 | 0 | GREEN |
| SHACL (first-party corpus) | first-party frozen reports | 73 | 0 | 0 | 0 | GREEN |
| Community SHACL dated profiles (REC 2017 / WD 2026) | community-proposed corpus, agent-reviewed | 115 | 0 | 0 | 0 | GREEN |
| SHACL prepared-product equivalence | W3C data-shapes + `shacl12-test-suite` + first-party corpus | 468 | 0 | 0 | 0 | GREEN |
| XSD/XPath regExp (first-party corpus) | first-party, XSD G + F&O 5.6 | 292 | 0 | 0 | 0 | GREEN |
| SHACL Rules | DASH + first-party | 20 | 0 | 0 | 0 | GREEN |
| ShEx 2.1 validation | shexTest v2.1.0 | 1105 | 0 | 0 | 0 | GREEN |
| ShEx syntax + ShExC/ShExJ round-trip | shexTest v2.1.0 | 11 | 0 | 0 | 0 | GREEN |
| JSON Schema draft 2020-12 (official suite) | JSON-Schema-Test-Suite 5b0ee16 | 2342 | 0 | 0 | 0 | GREEN |
| JSON Schema draft 2019-09 (official suite) | JSON-Schema-Test-Suite 5b0ee16 | 2298 | 0 | 0 | 0 | GREEN |
| JSON Schema draft-07 (official suite) | JSON-Schema-Test-Suite 5b0ee16 | 1841 | 0 | 0 | 0 | GREEN |
| GTS transport (frozen vectors) | gmeow-gts frozen corpus, vectors/ | 38 | 1 | 1 | 0 | GREEN |
| rdflib LSP drop-in gate | rdflib 7.6 own tests | 79 | 7 | 7 | 0 | GREEN |
| Python binding suite | first-party (incl. compat differential vs rdflib) | 1597 | 4 | 4 | 0 | GREEN |
<!-- END GENERATED: conformance-matrix -->

The RDFLib row states the required scoreboard under native XSD string-subtype
value equality. The Python binding row counts the first-party suite, including
its RDFLib differential. The
[RDFLib migration table](book/src/interop/rdflib.md#case-by-case-behaviour)
links each ledgered case to its public behaviour and migration options.
Contextual SPARQL
semantics are checked by the Rust `rdflib_contextual` target. Focused Python
checks cover receiver dispatch, keyword extraction, term and result carriers,
exceptions and shadow imports; their totals do not refresh the broad-suite rows.

The `Budget` column is the ledger ratchet's committed ceiling (see
[Ledger discipline](#ledger-discipline)); the live `XFail/Skip` must equal it.
Six rows count harness test functions. The IRI, RDFC-1.0, RDF 1.2
canonicalization and ShEx syntax harnesses can exercise many fixtures
per function. The per-engine scoreboard below distinguishes those
fixtures from the functions that run them. The HNSW approximate kNN and
SPARQL embedding kNN rows count native test functions directly. The
embedding tests use PURREMB artifacts sealed in process and pinned literals.

A test-function tally is used only where it is **reproducible**, and that is a
gate rather than a preference. `GeoSPARQL 1.1 determinism corpus` was first
written as one, over `purrdf-geo`'s five integration binaries; it measured 33
on one machine and 37 on the CI runner from byte-identical source, and the
drift-guard went red for a reason that had nothing to do with GeoSPARQL. That
row now reports its **corpus geometries** — the fixture-level unit it actually
owns — checked against a pinned golden digest. A number that moves with the
build environment is not a measurement, which is the same principle
`_no_scoreboard` states from the other direction. Every
other row is already fixture-level — in particular the two SHACL first-party
rows, which scrape the harness's own per-fixture scoreboard (`SHAPES-CORPUS:`
and the rules tally) precisely so the matrix never reports a test-function
count. The XFail/Skip column is always a **ledgered**
number, never a silent skip (see [Ledger discipline](#ledger-discipline) and
[Known gaps](#known-gaps)).

## Case inventory

The matrix rows count in several units: manifest entries, vendored inputs,
executions, geometries and test functions. The case inventory states the unit of
every count and reconciles each row with unique case identifiers.

Each harness prints a slice record for every scope it grades and a case record
for every case. A line starting `CONFORMANCE-SLICE` names the slice, the matrix
row it reconciles with, what one case is, what the `group` field groups (the
alternate counting unit), whether the row counts cases or groups, and the
language surface and engine version that ran it. A line starting
`CONFORMANCE-CASE` carries the stable case identifier, the suite origin, the
manifest root, the pinned upstream revision (`first-party` for a corpus this
repository authors), the manifest file and its SHA-256, the case type (for
SPARQL the query or update form), the dated specification or profile the case
is graded under, its group, the observed engine outcome, the grade, the reason
and a dated probe. The writer and reader are `purrdf_testkit::cases`.

The observed outcome is what the engine did (accepted, a typed refusal, a
verdict). The grade is what the harness made of it:

| Grade | Meaning |
| --- | --- |
| `pass` | The case agreed with its expectation. |
| `fail` | The case disagreed and no ledger expects it to. |
| `xfail` | The case disagreed as a ledger entry expects; the reason is stated. |
| `xpass` | The case agreed although a ledger entry expects it to fail. |
| `skipped` | The case applies and was deliberately not graded; the reason is stated. |
| `unattempted` | The case applies and this run did not execute it; the reason is stated. |
| `inapplicable` | The case does not apply to the lane; the reason is stated. |

A case reported by a dated probe, such as an OWL 2 DL case the repository does
not vendor, carries the probe's own date and provenance in its `probe` field and
is never counted as an observation of the run.

`helper-census --conformance-sources` verifies every Rust and Python source
digest in the case inventory. The commit hook checks the staged snapshot.
Test functions and inventory checks must pin a Rust file. Pytest nodes
must pin a Python file. Each pinned source must be a plain file inside
the workspace with the recorded SHA-256. Other case kinds can name the
source of an inline fixture without a digest. Regrade the affected cases
when a test source changes. The source check does not run the matrix or
establish case coverage.

`helper-census --conformance-cases RESULTS_DIR` reads the shard results of a
matrix run and fails when

- the directory is not one whole run: it must hold exactly one result file per
  shard and nothing else, each naming its own shard, with row indices that
  start at zero and leave no gap;
- a case identifier appears twice in its slice (a double count);
- a row's pass, expected-failure-and-skip and failure counts differ from the
  unique case identifiers of the slices that name the row, so no row total can
  hide a duplicated or dropped case;
- the run differs from the committed `docs/conformance-cases.tsv` in a case
  that is lost or added, in a case whose origin, root, revision, manifest or
  manifest digest changed, or in a case whose observed outcome or grade changed,
  whatever the totals are; or
- the release table below is stale.

The RDFC-1.0 row counts six test functions. Five grade the 65 W3C
inputs, including the negative case. The sixth checks the inventory.
The checker reconciles both the total and the failing groups across
the two slices. Each JSON Schema draft also has a separate PurRDF
inventory check. It contributes one case to the matrix row, leaving
the upstream slice to count only tests declared by the suite.

A slice marked `apart` is reported
beside its row and is not part of its counts. A row whose harness reports no
records is counted by test function and takes its origin, revision and profile
from a table in the checker, with each test binary's source file pinned by
digest. The two Python rows read their pytest nodes from the short test summary
and record the `python` surface. Both runners request `--no-fold-skipped`
so each skip retains its node identifier and reason. A skipped node is
`unattempted`. The inventory preserves spaces and dashes in parameter
IDs. It rejects grouped skips and ambiguous separators between a
parameter and the reason.

Replay by a peer engine verifies each exported manifest against its pinned
digest before the case runs. A case with no digest to verify, such as an inline
fixture, is not replayed. A manifest path is relative to the workspace and has
no `..` component, and replay reads no manifest that resolves outside the
workspace through a symbolic link. The comparison of two results lists every
case they do not agree on: one that only one side holds; one whose records pin
different inputs or grade it as another case type or under another profile;
one the peer did not execute (with its reason, even when this engine did not
execute it either); one the peer executed and this engine did not; and one both
executed and graded differently.

After a legitimate change, regenerate the inventory and the release table from
one fresh, complete run:

```bash
make conformance-cases-regenerate
```

The target runs every shard into a new empty directory under `target/`, so no
result file of an earlier run can stand in for a shard that stopped. It stops at
a red shard, has `conformance-matrix.py --from-results` check the shard and row
set against the matrix registry, and only then rewrites the inventory and the
table.

The engine version is part of every slice record, so a release that bumps the
version regenerates the inventory.

<!-- BEGIN GENERATED: conformance-cases -->
Counts by slice. A case is discovered when the harness reports it, applicable unless it is inapplicable, and attempted when it ran and was compared. Typed refusals are the attempted cases whose observed outcome is a refusal. The grade is independent of the observed outcome.

| Slice | Matrix row | Unit | Counted as | Discovered | Applicable | Attempted | Pass | Fail | XFAIL | XPASS | Skipped | Unattempted | Inapplicable | Typed refusals | Groups |
| --- | --- | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| `codec/nquads` | Syntax codecs (Turtle/TriG/NT/NQ/RDF-XML) | manifest entry | case | 27 | 27 | 27 | 27 | 0 | 0 | 0 | 0 | 0 | 0 | 20 | 1 |
| `codec/ntriples` | Syntax codecs (Turtle/TriG/NT/NQ/RDF-XML) | manifest entry | case | 29 | 29 | 29 | 29 | 0 | 0 | 0 | 0 | 0 | 0 | 22 | 1 |
| `codec/rdfxml` | Syntax codecs (Turtle/TriG/NT/NQ/RDF-XML) | manifest entry | case | 31 | 31 | 31 | 31 | 0 | 0 | 0 | 0 | 0 | 0 | 2 | 1 |
| `codec/trig` | Syntax codecs (Turtle/TriG/NT/NQ/RDF-XML) | manifest entry | case | 67 | 67 | 67 | 67 | 0 | 0 | 0 | 0 | 0 | 0 | 11 | 3 |
| `codec/turtle` | Syntax codecs (Turtle/TriG/NT/NQ/RDF-XML) | manifest entry | case | 110 | 110 | 110 | 110 | 0 | 0 | 0 | 0 | 0 | 0 | 33 | 3 |
| `geo/determinism` | GeoSPARQL 1.1 determinism corpus | corpus geometry | case | 20 | 20 | 20 | 20 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 14 |
| `geo/ogc-datatype` | GeoSPARQL 1.1 determinism corpus | validation or refusal | apart | 4 | 4 | 4 | 4 | 0 | 0 | 0 | 0 | 0 | 0 | 3 | 3 |
| `geo/ogc-rewrite` | GeoSPARQL 1.1 determinism corpus | rewritten pattern | apart | 66 | 66 | 66 | 66 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 3 |
| `geo/ogc-scalar` | GeoSPARQL 1.1 determinism corpus | geographic query | apart | 14 | 14 | 14 | 14 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 11 |
| `geo/ogc-topology` | GeoSPARQL 1.1 determinism corpus | Cartesian query | apart | 80 | 80 | 80 | 80 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 4 |
| `geo/ogc-vocabulary` | GeoSPARQL 1.1 determinism corpus | asserted pattern | apart | 14 | 14 | 14 | 14 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 14 |
| `gts/frozen-vectors` | GTS transport (frozen vectors) | vector | case | 39 | 39 | 39 | 38 | 0 | 1 | 0 | 0 | 0 | 0 | 0 | 1 |
| `iri/rfc-vectors` | IRI (RFC 3987 / RFC 3986 resolution) | vector | apart | 79 | 79 | 79 | 79 | 0 | 0 | 0 | 0 | 0 | 0 | 18 | 5 |
| `jsonschema/draft2019-09` | JSON Schema draft 2019-09 (official suite) | suite test | case | 2297 | 2297 | 2297 | 2297 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 81 |
| `jsonschema/draft2019-09/inventory` | JSON Schema draft 2019-09 (official suite) | inventory check | case | 1 | 1 | 1 | 1 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 1 |
| `jsonschema/draft2020-12` | JSON Schema draft 2020-12 (official suite) | suite test | case | 2341 | 2341 | 2341 | 2341 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 83 |
| `jsonschema/draft2020-12/inventory` | JSON Schema draft 2020-12 (official suite) | inventory check | case | 1 | 1 | 1 | 1 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 1 |
| `jsonschema/draft7` | JSON Schema draft-07 (official suite) | suite test | case | 1840 | 1840 | 1840 | 1840 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 64 |
| `jsonschema/draft7/inventory` | JSON Schema draft-07 (official suite) | inventory check | case | 1 | 1 | 1 | 1 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 1 |
| `matrix/hnsw-approximate-knn-first-party` | HNSW approximate kNN (first-party) | test function | case | 93 | 93 | 93 | 93 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 9 |
| `matrix/iri-rfc-3987-rfc-3986-resolution` | IRI (RFC 3987 / RFC 3986 resolution) | test function | case | 29 | 29 | 29 | 29 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 3 |
| `matrix/rdf-1-2-canonicalization-profile` | RDF 1.2 canonicalization profile | test function | case | 14 | 14 | 14 | 14 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 1 |
| `matrix/shex-syntax-shexc-shexj-round-trip` | ShEx syntax + ShExC/ShExJ round-trip | test function | case | 11 | 11 | 11 | 11 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 3 |
| `matrix/sparql-embedding-knn-first-party` | SPARQL embedding kNN (first-party) | test function | case | 15 | 15 | 15 | 15 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 2 |
| `owl2/dl-consistency` | Entailment (OWL 2 DL consistency) | W3C OWL 2 census entry | case | 489 | 482 | 262 | 262 | 0 | 0 | 0 | 0 | 220 | 7 | 0 | 3 |
| `owl2/rl-entailment` | Entailment (OWL 2 RL, W3C entailment tests) | W3C OWL 2 census entry | case | 489 | 50 | 50 | 50 | 0 | 0 | 0 | 0 | 0 | 439 | 0 | 6 |
| `python/binding-suite` | Python binding suite | pytest test node | case | 1602 | 1602 | 1601 | 1597 | 0 | 4 | 0 | 0 | 1 | 0 | 0 | 97 |
| `python/rdflib-gate` | rdflib LSP drop-in gate | pytest test node | case | 86 | 86 | 86 | 79 | 0 | 7 | 0 | 0 | 0 | 0 | 0 | 21 |
| `rdfc10/inventory` | RDFC-1.0 canonicalization | inventory check | group | 1 | 1 | 1 | 1 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 1 |
| `rdfc10/w3c` | RDFC-1.0 canonicalization | vendored input | group | 65 | 65 | 65 | 65 | 0 | 0 | 0 | 0 | 0 | 0 | 1 | 5 |
| `rdfc12/profile-corpus` | RDF 1.2 canonicalization profile | manifest entry | apart | 26 | 26 | 26 | 26 | 0 | 0 | 0 | 0 | 0 | 0 | 7 | 2 |
| `shacl/community` | Community SHACL dated profiles (REC 2017 / WD 2026) | dated execution | case | 115 | 115 | 115 | 115 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 64 |
| `shacl/first-party-corpus` | SHACL (first-party corpus) | frozen report | case | 73 | 73 | 73 | 73 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 73 |
| `shacl/product-equivalence` | SHACL prepared-product equivalence | shapes graph | case | 476 | 468 | 468 | 468 | 0 | 0 | 0 | 0 | 0 | 8 | 0 | 5 |
| `shacl/rules` | SHACL Rules | rules case | case | 20 | 20 | 20 | 20 | 0 | 0 | 0 | 0 | 0 | 0 | 1 | 1 |
| `shacl10/af` | SHACL Core + SHACL-SPARQL | sht:Validate entry | case | 9 | 9 | 9 | 9 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 3 |
| `shacl10/proposed` | SHACL Core + SHACL-SPARQL | sht:Validate entry | apart | 1 | 1 | 1 | 1 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 1 |
| `shacl10/w3c` | SHACL Core + SHACL-SPARQL | sht:Validate entry | case | 120 | 120 | 120 | 120 | 0 | 0 | 0 | 0 | 0 | 0 | 7 | 11 |
| `shacl12/proposed` | SHACL 1.2 (Core, SPARQL, node expressions, rules, SPARQL RL) | manifest entry | apart | 13 | 13 | 13 | 13 | 0 | 0 | 0 | 0 | 0 | 0 | 2 | 2 |
| `shacl12/shacl-root` | SHACL 1.2 (Core, SPARQL, node expressions, rules, SPARQL RL) | manifest entry | case | 592 | 592 | 592 | 592 | 0 | 0 | 0 | 0 | 0 | 0 | 41 | 74 |
| `shacl12/sparql-rl` | SHACL 1.2 (Core, SPARQL, node expressions, rules, SPARQL RL) | manifest entry | case | 209 | 209 | 209 | 209 | 0 | 0 | 0 | 0 | 0 | 0 | 41 | 6 |
| `shacl12/unlisted` | SHACL 1.2 unlisted vendored files | manifest entry | case | 1 | 1 | 1 | 1 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 1 |
| `shex/syntax-corpus` | ShEx syntax + ShExC/ShExJ round-trip | fixture | apart | 2223 | 2223 | 2223 | 2222 | 0 | 1 | 0 | 0 | 0 | 0 | 113 | 3 |
| `shex/validation` | ShEx 2.1 validation | manifest entry | case | 1105 | 1105 | 1105 | 1105 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 1 |
| `sparql/cdt` | SPARQL CDT (SEP-0009, vendored corpus) | manifest entry | case | 658 | 658 | 658 | 658 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 1 |
| `sparql/community-query` | Community SHACL dated profiles (REC 2017 / WD 2026) | dated execution | apart | 15 | 15 | 15 | 15 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 15 |
| `sparql/construct` | SPARQL CONSTRUCT (first-party corpus) | manifest entry | case | 29 | 29 | 29 | 29 | 0 | 0 | 0 | 0 | 0 | 0 | 7 | 1 |
| `sparql/describe` | SPARQL DESCRIBE (first-party corpus) | manifest entry | case | 16 | 16 | 16 | 16 | 0 | 0 | 0 | 0 | 0 | 0 | 1 | 1 |
| `sparql/first-party` | SPARQL 1.0/1.1/1.2 evaluation (full corpus) | manifest entry | case | 90 | 90 | 90 | 90 | 0 | 0 | 0 | 0 | 0 | 0 | 13 | 5 |
| `sparql/governors` | SPARQL execution governors | pinned case | case | 57 | 57 | 57 | 57 | 0 | 0 | 0 | 0 | 0 | 0 | 2 | 4 |
| `sparql/w3c-sparql10` | SPARQL 1.0/1.1/1.2 evaluation (full corpus) | manifest entry | case | 482 | 482 | 482 | 482 | 0 | 0 | 0 | 0 | 0 | 0 | 50 | 29 |
| `sparql/w3c-sparql10-superseded` | SPARQL 1.0 sort order under RDF 1.2 | manifest entry | case | 1 | 1 | 1 | 1 | 0 | 0 | 0 | 0 | 0 | 0 | 0 | 1 |
| `sparql/w3c-sparql10-unlisted` | SPARQL 1.0 unlisted vendored files | vendored file | case | 20 | 1 | 1 | 1 | 0 | 0 | 0 | 0 | 0 | 19 | 0 | 4 |
| `sparql/w3c-sparql11` | SPARQL 1.0/1.1/1.2 evaluation (full corpus) | manifest entry | case | 552 | 552 | 552 | 552 | 0 | 0 | 0 | 0 | 0 | 0 | 61 | 29 |
| `sparql/w3c-sparql12` | SPARQL 1.0/1.1/1.2 evaluation (full corpus) | manifest entry | case | 269 | 269 | 269 | 269 | 0 | 0 | 0 | 0 | 0 | 0 | 83 | 10 |
| `xsd-regex/first-party` | XSD/XPath regExp (first-party corpus) | corpus line | case | 292 | 292 | 292 | 292 | 0 | 0 | 0 | 0 | 0 | 0 | 75 | 7 |

[GeoSPARQL 1.1 probes](GEOSPARQL-CONFORMANCE.md) by class. A test ID counts once if at least one probe ran. The denominator includes every abstract test in the class. These counts establish no whole-class claim.

| Class | Annex A tests | IDs exercised | Attempted | Pass | Fail | Typed refusals |
| --- | --- | ---: | ---: | ---: | ---: | ---: |
| Core | A.1–6 | 5/6 | 5 | 5 | 0 | 0 |
| Topology vocabulary | A.7–9 | 3/3 | 3 | 3 | 0 | 0 |
| Geometry | A.10–37 | 17/28 | 24 | 24 | 0 | 3 |
| DGGS | A.38–45 | 0/8 | 0 | 0 | 0 | 0 |
| Geometry topology | A.46–49 | 4/4 | 80 | 80 | 0 | 0 |
| RDFS | A.50–52 | 0/3 | 0 | 0 | 0 | 0 |
| Query rewrite | A.53–55 | 3/3 | 66 | 66 | 0 | 0 |

Origins by slice: the suite, its manifest root, the pinned upstream revision and the dated specification or profile each case is graded under, with the case types and the language surface and engine version that ran them.

| Slice | Origin | Root | Revision | Profile | Case types | Group unit | Surface | Engine |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| `codec/nquads` | `W3C rdf-tests` | `crates/rdf/tests/corpus/w3c` | `851911047ab1` | `rdf-1.2` | `negative-syntax, positive-syntax` | manifest | rust | 5.1.3 |
| `codec/ntriples` | `W3C rdf-tests` | `crates/rdf/tests/corpus/w3c` | `851911047ab1` | `rdf-1.2` | `negative-syntax, positive-syntax` | manifest | rust | 5.1.3 |
| `codec/rdfxml` | `W3C rdf-tests` | `crates/rdf/tests/corpus/w3c` | `851911047ab1` | `rdf-1.2` | `eval, negative-syntax` | manifest | rust | 5.1.3 |
| `codec/trig` | `W3C rdf-tests` | `crates/rdf/tests/corpus/w3c` | `851911047ab1` | `rdf-1.2` | `eval, negative-syntax, positive-syntax` | manifest | rust | 5.1.3 |
| `codec/turtle` | `W3C rdf-tests` | `crates/rdf/tests/corpus/w3c` | `851911047ab1` | `rdf-1.2` | `eval, negative-syntax, positive-syntax` | manifest | rust | 5.1.3 |
| `geo/determinism` | `purrdf-geo first-party; OGC 22-047r1` | `crates/geo-kernel/src` | `first-party` | `geosparql-1.1` | `wkt` | corpus | rust | 5.1.3 |
| `geo/ogc-datatype` | `Local probe from OGC GeoSPARQL 1.1 Annex A` | `crates/geo/examples/geo_digest` | `OGC 22-047r1` | `GeoSPARQL 1.1 default CRS84` | `geometry API` | Annex A test | rust | 5.1.3 |
| `geo/ogc-rewrite` | `JTS TestRelate` | `crates/geo/examples/geo_digest` | `6e95fe82feb9` | `GeoSPARQL 1.1 Cartesian default geometries` | `ASK` | Annex A test | rust | 5.1.3 |
| `geo/ogc-rewrite` | `Local geometry pair, GEOS relate` | `crates/geo/examples/geo_digest` | `GEOS 3.15.1` | `GeoSPARQL 1.1 Cartesian default geometries` | `ASK` | Annex A test | rust | 5.1.3 |
| `geo/ogc-scalar` | `Local probe from OGC GeoSPARQL 1.1 Annex A` | `crates/geo/examples/geo_digest` | `OGC 22-047r1` | `GeoSPARQL 1.1 WGS84 and inverse Web Mercator` | `SELECT` | Annex A test | rust | 5.1.3 |
| `geo/ogc-scalar` | `Natural Earth, PROJ 9.9.0 geod` | `crates/geo/examples/geo_digest` | `f1890d9f152c` | `GeoSPARQL 1.1 WGS84 and inverse Web Mercator` | `SELECT` | Annex A test | rust | 5.1.3 |
| `geo/ogc-scalar` | `OGC coordinate examples and PROJ` | `crates/geo/examples/geo_digest` | `PROJ 9.9.0` | `GeoSPARQL 1.1 WGS84 and inverse Web Mercator` | `SELECT` | Annex A test | rust | 5.1.3 |
| `geo/ogc-topology` | `JTS TestRelate` | `crates/geo/examples/geo_digest` | `6e95fe82feb9` | `GeoSPARQL 1.1 Cartesian WKT` | `SELECT` | Annex A test | rust | 5.1.3 |
| `geo/ogc-topology` | `Local geometry pair, GEOS relate` | `crates/geo/examples/geo_digest` | `GEOS 3.15.1` | `GeoSPARQL 1.1 Cartesian WKT` | `SELECT` | Annex A test | rust | 5.1.3 |
| `geo/ogc-vocabulary` | `Local probe from OGC GeoSPARQL 1.1 Annex A` | `crates/geo/examples/geo_digest` | `OGC 22-047r1` | `GeoSPARQL 1.1 asserted RDF` | `ASK` | Annex A test | rust | 5.1.3 |
| `gts/frozen-vectors` | `gmeow-gts frozen corpus` | `vectors` | `frozen` | `gts-fold` | `fold:default, fold:pre-segment` | vector | rust | 5.1.3 |
| `iri/rfc-vectors` | `RFC 3986 / RFC 3987 curated vectors` | `crates/iri/tests` | `curated` | `RFC-3987` | `invalid_iris_are_rejected, rfc3986_5_4_1_normal_examples, rfc3986_5_4_2_abnormal_examples, valid_iri_only, valid_uris_and_iris` | table | rust | 5.1.3 |
| `jsonschema/draft2019-09` | `json-schema-org/JSON-Schema-Test-Suite` | `crates/jsonschema/tests/suite` | `5b0ee1613e45` | `draft2019-09` | `format-test, output-test, validation-test` | suite file | rust | 5.1.3 |
| `jsonschema/draft2019-09/inventory` | `PurRDF JSON Schema inventory` | `crates/jsonschema/tests` | `first-party` | `draft2019-09` | `inventory-tripwire` | test function | rust | 5.1.3 |
| `jsonschema/draft2020-12` | `json-schema-org/JSON-Schema-Test-Suite` | `crates/jsonschema/tests/suite` | `5b0ee1613e45` | `draft2020-12` | `format-test, output-test, validation-test` | suite file | rust | 5.1.3 |
| `jsonschema/draft2020-12/inventory` | `PurRDF JSON Schema inventory` | `crates/jsonschema/tests` | `first-party` | `draft2020-12` | `inventory-tripwire` | test function | rust | 5.1.3 |
| `jsonschema/draft7` | `json-schema-org/JSON-Schema-Test-Suite` | `crates/jsonschema/tests/suite` | `5b0ee1613e45` | `draft7` | `format-test, validation-test` | suite file | rust | 5.1.3 |
| `jsonschema/draft7/inventory` | `PurRDF JSON Schema inventory` | `crates/jsonschema/tests` | `first-party` | `draft7` | `inventory-tripwire` | test function | rust | 5.1.3 |
| `matrix/hnsw-approximate-knn-first-party` | `purrdf-hnsw (first-party)` | `crates` | `first-party` | `hnsw` | `test function` | test binary | rust | 5.1.3 |
| `matrix/iri-rfc-3987-rfc-3986-resolution` | `W3C IRI + RFC vectors` | `crates/iri/tests` | `first-party` | `RFC-3987` | `test function` | test binary | rust | 5.1.3 |
| `matrix/rdf-1-2-canonicalization-profile` | `purrdf-rdfc12 v3 (first-party)` | `vectors/rdf12-canon` | `first-party` | `rdfc12-v3` | `test function` | test binary | rust | 5.1.3 |
| `matrix/shex-syntax-shexc-shexj-round-trip` | `shexTest v2.1.0` | `crates/shex/tests` | `first-party` | `shex-2.1` | `test function` | test binary | rust | 5.1.3 |
| `matrix/sparql-embedding-knn-first-party` | `purrdf-embedding-knn (first-party)` | `crates/purrdf/tests` | `first-party` | `purremb` | `test function` | test binary | rust | 5.1.3 |
| `owl2/dl-consistency` | `W3C OWL 2 test suite` | `crates/sparql-conformance/entailment-suite/w3c-owl2` | `w3c-2009-11-archive` | `REC-owl2-direct-semantics-20121211` | `otest:ConsistencyTest, otest:InconsistencyTest` | DL corpus disposition | rust | 5.1.3 |
| `owl2/dl-consistency` | `W3C OWL 2 test suite` | `crates/sparql-conformance/entailment-suite/w3c-owl2-rl` | `w3c-2009-11-archive` | `REC-owl2-direct-semantics-20121211` | `otest:ConsistencyTest, otest:InconsistencyTest, otest:ProfileIdentificationTest, untyped` | DL corpus disposition | rust | 5.1.3 |
| `owl2/rl-entailment` | `W3C OWL 2 test suite` | `crates/sparql-conformance/entailment-suite/w3c-owl2-rl` | `w3c-2009-11-archive` | `REC-owl2-profiles-20121211 (OWL 2 RL)` | `otest:ConsistencyTest, otest:InconsistencyTest, otest:NegativeEntailmentTest, otest:PositiveEntailmentTest, otest:ProfileIdentificationTest, untyped` | RL corpus disposition | rust | 5.1.3 |
| `python/binding-suite` | `first-party (incl. compat differential vs rdflib)` | `bindings/python/tests` | `first-party` | `purrdf-python` | `pytest-node` | test file | python | 5.1.3 |
| `python/rdflib-gate` | `rdflib 7.6 own tests` | `bindings/python/tests/rdflib_suite/vendor` | `rdflib-7.6` | `rdflib-7.6` | `pytest-node` | test file | python | 5.1.3 |
| `rdfc10/inventory` | `PurRDF RDFC inventory` | `crates/rdf/tests` | `first-party` | `REC-rdf-canon-20240521` | `inventory-tripwire` | test function | rust | 5.1.3 |
| `rdfc10/w3c` | `W3C rdf-canon` | `crates/rdf/tests/fixtures/rdfc` | `5ffaaa13c0e1` | `REC-rdf-canon-20240521` | `eval-sha256, eval-sha384, negative-poison` | test function | rust | 5.1.3 |
| `rdfc12/profile-corpus` | `purrdf-rdfc12 v3 (first-party)` | `vectors/rdf12-canon` | `first-party` | `rdfc12-v3` | `golden, refusal` | expectation | rust | 5.1.3 |
| `shacl/community` | `community-proposed corpus, agent-reviewed` | `corpora/community` | `first-party` | `shacl-20170720` | `rules, validation` | case | rust | 5.1.3 |
| `shacl/community` | `community-proposed corpus, agent-reviewed` | `corpora/community` | `first-party` | `shacl12-20260918` | `rules, validation` | case | rust | 5.1.3 |
| `shacl/first-party-corpus` | `first-party` | `crates/shapes/corpus` | `first-party` | `legacy` | `frozen validation report` | case directory | rust | 5.1.3 |
| `shacl/product-equivalence` | `RDFLib/pySHACL DASH tests` | `vectors/shacl` | `5b46638cadde` | `legacy` | `shapes graph` | corpus | rust | 5.1.3 |
| `shacl/product-equivalence` | `W3C data-shapes` | `vectors/shacl` | `b59a977a336f` | `legacy` | `shapes graph` | corpus | rust | 5.1.3 |
| `shacl/product-equivalence` | `W3C shacl12-test-suite, SHACL root` | `vectors/shacl12/tests` | `b59a977a336f` | `shacl-ed-2026-11-26` | `shapes graph` | corpus | rust | 5.1.3 |
| `shacl/product-equivalence` | `first-party` | `crates/shapes/corpus` | `first-party` | `legacy` | `shapes graph` | corpus | rust | 5.1.3 |
| `shacl/product-equivalence` | `first-party SHACL-AF seam` | `vectors/shacl` | `first-party` | `legacy` | `shapes graph` | corpus | rust | 5.1.3 |
| `shacl/rules` | `RDFLib/pySHACL DASH rules tests` | `vectors/shacl/af/rules` | `5b46638cadde` | `legacy` | `rules inference` | rules case | rust | 5.1.3 |
| `shacl/rules` | `first-party` | `vectors/shacl/af/rules` | `first-party` | `legacy` | `rules inference, rules refusal` | rules case | rust | 5.1.3 |
| `shacl10/af` | `RDFLib/pySHACL DASH tests` | `vectors/shacl` | `5b46638cadde` | `legacy` | `sht:Validate` | manifest section | rust | 5.1.3 |
| `shacl10/af` | `first-party SHACL-AF seam` | `vectors/shacl` | `first-party` | `legacy` | `sht:Validate` | manifest section | rust | 5.1.3 |
| `shacl10/proposed` | `W3C data-shapes (sht:proposed, not included)` | `vectors/shacl` | `b59a977a336f` | `legacy` | `sht:Validate` | manifest section | rust | 5.1.3 |
| `shacl10/w3c` | `W3C data-shapes` | `vectors/shacl` | `b59a977a336f` | `shacl-rec-2017-07-20` | `sht:Validate` | manifest section | rust | 5.1.3 |
| `shacl12/proposed` | `W3C shacl12-test-suite, SHACL root (sht:proposed)` | `vectors/shacl12/tests` | `b59a977a336f` | `shacl-ed-2026-11-26` | `sht:Validate` | manifest section | rust | 5.1.3 |
| `shacl12/shacl-root` | `W3C shacl12-test-suite, SHACL root` | `vectors/shacl12/tests` | `b59a977a336f` | `shacl-ed-2026-11-26` | `sht:EvalNodeExpr, sht:Infer, sht:Validate` | manifest section | rust | 5.1.3 |
| `shacl12/sparql-rl` | `W3C shacl12-test-suite, SPARQL 1.2 RL root` | `vectors/shacl12/tests` | `4cd469867a1c` | `sparql-1.2-rl` | `srlt:RulesEvalTest, srlt:RulesNegativeStratificationTest, srlt:RulesNegativeSyntaxTest, srlt:RulesNegativeWellFormednessTest, srlt:RulesPositiveStratificationTest, srlt:RulesPositiveSyntaxTest, srlt:RulesPositiveWellFormednessTest` | manifest section | rust | 5.1.3 |
| `shacl12/unlisted` | `W3C shacl12-test-suite (file no manifest includes)` | `vectors/shacl12/tests` | `b59a977a336f` | `shacl-ed-2026-11-26` | `sht:Infer` | manifest section | rust | 5.1.3 |
| `shex/syntax-corpus` | `shexTest` | `vectors/shexTest` | `v2.1.0` | `shex-2.1` | `negative-structure, negative-syntax, shexc-round-trip, shexc-schema, shexc-shexj-equality, shexj-ground-truth, shexj-round-trip` | directory | rust | 5.1.3 |
| `shex/validation` | `shexTest` | `vectors/shexTest` | `v2.1.0` | `shex-2.1` | `sht:ValidationFailure, sht:ValidationTest` | manifest | rust | 5.1.3 |
| `sparql/cdt` | `awslabs/SPARQL-CDTs` | `vectors/sparql-cdt` | `e0a746561ad6` | `SEP-0009 at e0a7465` | `mf:QueryEvaluationTest/ask, mf:QueryEvaluationTest/select` | manifest | rust | 5.1.3 |
| `sparql/community-query` | `community-proposed corpus, agent-reviewed` | `corpora/community` | `first-party` | `sparql11-query-over-rdf12` | `query-evaluation` | case | rust | 5.1.3 |
| `sparql/construct` | `first-party` | `crates/sparql-conformance/corpus/construct` | `first-party` | `WD-sparql12-query-20261119` | `mf:NegativeSyntaxTest/unparsed, mf:PositiveSyntaxTest/construct, mf:QueryEvaluationTest/construct` | manifest | rust | 5.1.3 |
| `sparql/describe` | `first-party` | `crates/sparql-conformance/corpus/describe` | `first-party` | `WD-sparql12-query-20261119` | `mf:NegativeSyntaxTest/unparsed, mf:PositiveSyntaxTest/describe, mf:QueryEvaluationTest/describe` | manifest | rust | 5.1.3 |
| `sparql/first-party` | `first-party` | `crates/sparql-conformance/suite/purrdf-extend` | `first-party` | `WD-sparql12-query-20261119` | `mf:NegativeSyntaxTest/unparsed, mf:PositiveSyntaxTest/select, mf:QueryEvaluationTest/ask, mf:QueryEvaluationTest/construct, mf:QueryEvaluationTest/select` | manifest | rust | 5.1.3 |
| `sparql/first-party` | `first-party` | `crates/sparql-conformance/suite/purrdf-list-functions` | `first-party` | `WD-sparql12-query-20261119` | `mf:QueryEvaluationTest/construct, mf:QueryEvaluationTest/select` | manifest | rust | 5.1.3 |
| `sparql/first-party` | `first-party` | `crates/sparql-conformance/suite/purrdf-property-functions` | `first-party` | `WD-sparql12-query-20261119` | `mf:QueryEvaluationTest/ask, mf:QueryEvaluationTest/select` | manifest | rust | 5.1.3 |
| `sparql/first-party` | `first-party` | `crates/sparql-conformance/suite/purrdf-smoke` | `first-party` | `WD-sparql12-query-20261119` | `mf:NegativeSyntaxTest/unparsed, mf:PositiveSyntaxTest/select, mf:QueryEvaluationTest/ask, mf:QueryEvaluationTest/select` | manifest | rust | 5.1.3 |
| `sparql/first-party` | `first-party` | `crates/sparql-conformance/suite/purrdf-update` | `first-party` | `WD-sparql12-update-20261125` | `mf:UpdateEvaluationTest/update` | manifest | rust | 5.1.3 |
| `sparql/governors` | `first-party` | `vectors/sparql-governors` | `first-party` | `WD-sparql12-query-20261119` | `aggregate, dataset, http, relation, user-function` | band | rust | 5.1.3 |
| `sparql/w3c-sparql10` | `W3C rdf-tests sparql10` | `crates/sparql-conformance/suite/w3c-sparql10` | `426c7df4b5d5` | `REC-rdf-sparql-query-20080115` | `mf:NegativeSyntaxTest/unparsed, mf:PositiveSyntaxTest/ask, mf:PositiveSyntaxTest/construct, mf:PositiveSyntaxTest/describe, mf:PositiveSyntaxTest/select, mf:QueryEvaluationTest/ask, mf:QueryEvaluationTest/construct, mf:QueryEvaluationTest/select` | manifest | rust | 5.1.3 |
| `sparql/w3c-sparql10-superseded` | `W3C rdf-tests sparql10` | `crates/sparql-conformance/suite/w3c-sparql10` | `426c7df4b5d5` | `WD-sparql12-query-20261119` | `mf:QueryEvaluationTest/select` | manifest | rust | 5.1.3 |
| `sparql/w3c-sparql10-unlisted` | `W3C rdf-tests sparql10` | `crates/sparql-conformance/suite/w3c-sparql10` | `426c7df4b5d5` | `REC-rdf-sparql-query-20080115` | `vendored file` | file role | rust | 5.1.3 |
| `sparql/w3c-sparql10-unlisted` | `W3C rdf-tests sparql10` | `crates/sparql-conformance/suite/w3c-sparql10` | `426c7df4b5d5` | `WD-sparql12-query-20261119` | `vendored file` | file role | rust | 5.1.3 |
| `sparql/w3c-sparql11` | `W3C rdf-tests sparql11` | `crates/sparql-conformance/suite/w3c-sparql11` | `426c7df4b5d5` | `REC-sparql11-query-20130321` | `mf:NegativeSyntaxTest/unparsed, mf:PositiveSyntaxTest/ask, mf:PositiveSyntaxTest/construct, mf:PositiveSyntaxTest/select, mf:QueryEvaluationTest/ask, mf:QueryEvaluationTest/construct, mf:QueryEvaluationTest/select` | manifest | rust | 5.1.3 |
| `sparql/w3c-sparql11` | `W3C rdf-tests sparql11` | `crates/sparql-conformance/suite/w3c-sparql11` | `426c7df4b5d5` | `REC-sparql11-update-20130321` | `mf:NegativeUpdateSyntaxTest/update, mf:PositiveUpdateSyntaxTest/update, mf:UpdateEvaluationTest/update` | manifest | rust | 5.1.3 |
| `sparql/w3c-sparql12` | `W3C rdf-tests sparql12` | `crates/sparql-conformance/suite/w3c-sparql12` | `426c7df4b5d5` | `WD-sparql12-query-20261119` | `mf:NegativeSyntaxTest/unparsed, mf:PositiveSyntaxTest/construct, mf:PositiveSyntaxTest/select, mf:QueryEvaluationTest/ask, mf:QueryEvaluationTest/construct, mf:QueryEvaluationTest/select` | manifest | rust | 5.1.3 |
| `sparql/w3c-sparql12` | `W3C rdf-tests sparql12` | `crates/sparql-conformance/suite/w3c-sparql12` | `426c7df4b5d5` | `WD-sparql12-update-20261125` | `mf:NegativeUpdateSyntaxTest/update, mf:PositiveUpdateSyntaxTest/update, mf:UpdateEvaluationTest/update` | manifest | rust | 5.1.3 |
| `xsd-regex/first-party` | `first-party, XSD Part 2 G and F&O 3.1 5.6` | `crates/rdf-core/corpus/xsd-regex` | `first-party` | `xsd-regexp` | `error, match, nomatch` | corpus file | rust | 5.1.3 |

Cases not passed or failed, by reason.

| Slice | Grade | Reason | Cases |
| --- | --- | --- | ---: |
| `gts/frozen-vectors` | xfail | the oracle spells anonymous entries as authored labels; the projection keeps them distinct | 1 |
| `owl2/dl-consistency` | unattempted | a consistency-shaped case the DL corpus does not vendor | 197 |
| `owl2/dl-consistency` | unattempted | the case has no RDF/XML premise for the DL probe | 23 |
| `owl2/dl-consistency` | inapplicable | census disposition not-a-consistency-test: not a consistency-shaped case | 7 |
| `owl2/rl-entailment` | inapplicable | census disposition direct-semantics-only | 5 |
| `owl2/rl-entailment` | inapplicable | census disposition no-rdfxml-premise | 3 |
| `owl2/rl-entailment` | inapplicable | census disposition not-an-entailment-test | 260 |
| `owl2/rl-entailment` | inapplicable | census disposition outside-rl-profile | 171 |
| `python/binding-suite` | xfail | PERMANENT FLOOR: the native interned IR stores every literal as (lexical, datatype, language) and normalizes a plain string to xsd:string, so parse() collapses a plain string and its explicit xsd:string sibling into one quad; re-expanding them would require per-term provenance retention in the native store, violating the RUST-FIRST / wasm-able interned-IR design | 1 |
| `python/binding-suite` | xfail | RDF 1.2 triple term has no rdflib 7.6 counterpart | 1 |
| `python/binding-suite` | xfail | SERVICE federation has no remote query source configured in the native engine, so a SERVICE clause is an evaluation hard-error rather than a federated fetch; wiring an HTTP result source into the engine is out of scope for the drop-in (SERVICE federation gap) | 1 |
| `python/binding-suite` | xfail | register_custom_function records a Python callable for API parity, but the native SPARQL engine evaluates in Rust and cannot call back into an arbitrary Python function, so a call-position IRI referencing the registered function is an evaluation hard-error rather than a dispatch to the Python callable (native custom-function gap) | 1 |
| `python/binding-suite` | unattempted | Skipped: SPARQLWrapper's live-query transport needs a running SPARQL endpoint; the offline acceptance environment has none, so only the rdflib-backed result-conversion path is exercised (see test_sparqlwrapper_result_conversion). Not a shim gap. | 1 |
| `python/rdflib-gate` | xfail | PurRDF compares xsd:string and xsd:normalizedString in their shared native character-sequence value space after whitespace replacement; RDFLib 7.6 requires Literal.eq to reject this cross-datatype equality. RDF term identity remains distinct. | 1 |
| `python/rdflib-gate` | xfail | PurRDF compares xsd:string and xsd:token in their shared native character-sequence value space after whitespace collapse; RDFLib 7.6 requires Literal.eq to reject this cross-datatype equality. RDF term identity remains distinct. | 1 |
| `python/rdflib-gate` | xfail | The misspelled projection returns two unbound rows in RDFLib 7.6 and zero rows in the PurRDF shadow. Inserting the missing space returns both bound group keys in each engine. | 1 |
| `python/rdflib-gate` | xfail | upstream uses relative URIRef('a')/('b%d')/('c%d') as throwaway names; PurRDF refuses a relative IRI as an RDF term (iri-relative-no-base) because the IR carries no base to resolve it against, while rdflib's URIRef is an unvalidated str subclass | 2 |
| `python/rdflib-gate` | xfail | upstream uses relative URIRef('a')/('b')/('c') as throwaway names; PurRDF refuses a relative IRI as an RDF term (iri-relative-no-base) because the IR carries no base to resolve it against, while rdflib's URIRef is an unvalidated str subclass | 2 |
| `shacl/product-equivalence` | inapplicable | the corpus declares the shapes graph a validation failure, so no product lane can compare it | 8 |
| `shex/syntax-corpus` | xfail | upstream corpus inconsistency: start2RefS2.shex constrains predicate <http://a.example/p2> but its frozen .json ground truth says <http://a.example/p1> | 1 |
| `sparql/w3c-sparql10-unlisted` | inapplicable | an orphan manifest whose anonymous untyped entries declare no test | 1 |
| `sparql/w3c-sparql10-unlisted` | inapplicable | named only by the orphan manifest, which declares no test | 7 |
| `sparql/w3c-sparql10-unlisted` | inapplicable | no manifest names this payload, so no case pairs it with a query and result | 11 |

Dated probes: measurements this run did not take, with their own date and provenance.

| Slice | Probe | Cases |
| --- | --- | ---: |
| `owl2/dl-consistency` | 2026-08-10 release-build probe, one process per case, 40 s ceiling; crates/sparql-conformance/entailment-suite/w3c-owl2-rl/PROVENANCE.md, census.tsv dl_probe | 197 |
<!-- END GENERATED: conformance-cases -->

`helper-census --conformance-cases RESULTS_DIR --export SLICE` prints one slice
as a digest-verified export: every case with its identifier, manifest, pinned
digest and expected grade. A slice whose row counts its cases exports only
after the row reconciles, so the export holds every case the row reported. A
slice whose row counts groups reconciles only its groups, and a slice marked
`apart` has no row count at all; neither count establishes that every case is
present, so such a slice exports with a `coverage` record of `unreconciled`,
which states that no count stands behind its case set. The record is part of
the file's body, so its digest covers it.
A peer engine replays an export through the
`purrdf_testkit::cases::PeerAdapter` interface; `replay` hands the adapter
absolute manifest paths, refuses a case whose manifest bytes differ from the pin
and grades it `unattempted`, and `compare` lists every case the two results do
not agree on, as described above. Both carry the export's coverage: the replayed
result keeps the record, and a comparison in which either side is unreconciled
is marked unreconciled, so an empty list of disagreements is agreement on the
cases compared and not on every case of the slice.

### Independent spatial checks

The [GeoSPARQL applicability table](GEOSPARQL-CONFORMANCE.md)
maps the public adapters to all 55 Annex A test identifiers. The
`geo/ogc-*` slices record vocabulary patterns, datatype and profile
refusals, geographic queries, Cartesian topology and query rewriting.
They run alongside the digest and each has its own denominator.
The digest row still counts only the 20 first-party geometries.

### Canonical N-Quads peer replay

The `rdfc10/w3c` slice compares **RDFC-1.0** on the N-Quads inputs
from the [W3C suite](../PROVENANCE.md) under the
[21 May 2024 Recommendation](https://www.w3.org/TR/2024/REC-rdf-canon-20240521/).
The comparison covers the canonical document on that input domain.
It excludes identifier maps, the RDF 1.2 overlay and the
[PurRDF 5.x BLAKE3 identity](MIGRATION-5.0.md).

The native harness and `rdf-canonize` parse each original input
independently. Both use SHA-256 for canonicalization except on
`test075`, which specifies SHA-384. Both outputs must equal the
expected N-Quads byte for byte, including order and final line feeds.
In both cases the inventory records SHA-256 of those exact bytes in
`canonicalized:sha256:<hex>`. The negative input `test074` requires
a work refusal. The JavaScript peer has a 100,000 iteration limit.
Only its explicit iteration refusal counts. A timeout, an output
limit, an abnormal exit or a parse failure cannot satisfy the case.

Install the peer from the checked lock with Node.js 18 or later and npm.
Use a new installation directory and a separate new output directory.
The runner uses GNU `timeout` with a 60 second deadline per case.

```bash
mkdir "$peer"
cp corpora/community/engines/rdfc-adapter/package{,-lock}.json "$peer/"
npm ci --prefix "$peer" --ignore-scripts --no-fund --no-audit
cargo run --locked -p purrdf-sparql-conformance --bin community-engines -- \
  replay-rdfc . "$peer" "$output"
```

The runner checks the installed manifests and the peer's reported
version. npm verifies the package archives during installation. The
runner saves each emitted document as `testNNN-rdfc10.nq` and the
per-case grades as `rdf-canonize.tsv`. Each output pipe admits up to
8 MiB and each saved file up to 1 MiB. A difference fails the replay
and leaves the emitted bytes beside the case records for inspection.
The group count in the matrix cannot prove input coverage. The export
keeps its `unreconciled` mark. The replay additionally checks all 65
inputs, their pins and the two special case assignments.

### SHACL Recommendation peer replay

The peer run replays the 120 W3C cases in `shacl10/w3c` under the
[SHACL Recommendation of 20 July 2017](https://www.w3.org/TR/2017/REC-shacl-20170720/).
The vendored W3C suite revision is
`b59a977a336fd7e99a1312318923fc2ceaca7ba8`. SHACL Advanced Features and the
unlisted proposed case have separate slices outside this Recommendation run.
Each case record pins the file that declares the expectation. When the shapes
or data live in companion files, replay checks each file against the frozen
corpus receipt. The same digest check covers inputs embedded in the declaring
file. [Suite freeze receipt](../scripts/conformance-frozen/vectors-shacl.sha256)

Replay passes only execution inputs to each peer process. The runner grades
the returned report against the manifest using the native harness's
conformance flag, result multiset and required message sets. A validation
refusal can satisfy `sht:Failure`. Native fixture read and Turtle parse
errors prevent execution. Processor errors, unrecognized peer failures,
crashes and timeouts fail the case. A peer refusal needs a reason code.
If an engine does not declare validation under the dated profile, its
case is inapplicable and the record names the missing capability.
Each top-level result in a serialized report must carry one focus node, one
severity IRI, and one source constraint component IRI. The result can also
carry one path, one value and one source shape. Replay parses paths in both
graphs and compares their SPARQL mappings within each result. The
[Recommendation's path mapping](https://www.w3.org/TR/2017/REC-shacl-20170720/#property-paths)
groups sequences and alternatives into the first step and the remaining list.
Blank node labels have no effect on this comparison. The native inventory
uses the existing SHACL harness, which compares blank result paths as
`_:`. Only the peer grades check the structure of those paths.

The replay limits standard output and standard error to 8 MiB each per
case. If either stream exceeds the limit, the runner drains the pipes,
records `OutputLimitExceeded` as an engine failure and continues with
the next case. It never grades a truncated reply. The preliminary lexical
probe uses the same limits. A failed probe stops the run before grading.

For an observation or reason longer than 3,072 bytes, the inventory keeps
a complete UTF-8 prefix of at most that length and the SHA-256 digest of
the full text. The grade uses the complete reply. The runner refuses
any output file larger than 1 MiB, including the final run receipt.

Before building path trees, the runner admits up to 4,096 path term
occurrences and 1 MiB of combined IRI and blank node label bytes across a
peer report. Each path root, operand and alternative list head counts once
per use, including every expansion of a shared subpath. Exceeding either
limit fails that case and leaves the remaining cases eligible to run.

Acquire the independent engines using the
[pinned acquisition commands](../corpora/community/engines/README.md), then
run the replay from the workspace root with a fresh output directory.

```bash
cargo run --locked -p purrdf-sparql-conformance --bin community-engines -- \
  replay-shacl . ENGINE_DIRECTORY NEW_OUTPUT_DIRECTORY
```

The run writes `native.tsv` and a case inventory for each peer.
`scoreboard.tsv` reconciles the grades and observed refusals with the case
IDs. Each peer's comparison lists its disagreements with PurRDF by case ID.
`run.json` records the suite and profile pins, the freeze receipt digest,
and the acquired engine identities. Its `artifactSha256` object binds each
inventory, comparison and scoreboard filename to the SHA-256 digest of its
exact bytes. Launch digests include absolute paths
and depend on the acquisition directory. Each new run checks the acquisition
against the current engine pins, dependency lock and adapter sources. The
published bundle test pins the digest of the acquisition's `identity.json`
for that run. Refresh that digest together with the complete replay bundle.
`make conformance-cases` checks every native case in the published replay
against the live Recommendation slice, including its inputs, grade and
observation. The replay keeps the engine version used for that run.

| Engine | Discovered | Applicable | Attempted | Pass | Fail | XFAIL | XPASS | Skipped | Unattempted | Inapplicable | Refusals |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| PurRDF 5.1.2 | 120 | 120 | 120 | 120 | 0 | 0 | 0 | 0 | 0 | 0 | 7 |
| Apache Jena 6.2.0 | 120 | 120 | 120 | 111 | 9 | 0 | 0 | 0 | 0 | 0 | 0 |
| pySHACL 0.40.1 | 120 | 120 | 120 | 117 | 3 | 0 | 0 | 0 | 0 | 0 | 7 |

The differences include validation refusals expected by the suite, result
multiset and conformance-flag mismatches, and exceptions. In
`core/path/path-sequence-002`, Apache Jena groups the first two steps as
`(p1/p2)/p3`. The expected three-member list maps to `p1/(p2/p3)`.
The peer run is report-only.
[Case inventories and per-engine comparisons](conformance-peer/shacl-rec-2017-07-20)

## Scoreboard (per engine)

| Engine | Suite | Result |
| --- | --- | --- |
| IRI (RFC 3987) | W3C IRI + RFC 3986 §5.4 resolution vectors | parse/validate/normalize/resolve, green |
| ShEx 2.1 validation | shexTest v2.1.0, `validation/` | **1,105 / 1,105** attempted · 0 xfail · 0 trait-skips (Import 32/32 + SemanticAction 22/22 now pass) |
| ShEx schemas (ShExC ∥ ShExJ) | shexTest v2.1.0, `schemas/` | **425/425** ShExC parse · **420/420** ShExJ round-trip · 419/420 ShExC≡ShExJ AST (1 upstream corpus bug, documented) |
| ShEx negative syntax | shexTest v2.1.0, `negativeSyntax/` | **99 / 99** rejected |
| ShEx negative structure | shexTest v2.1.0, `negativeStructure/` | **14 / 14** rejected |
| SHACL | W3C data-shapes `core/` + `sparql/` (120), `af/` (6 vendored DASH + 3 first-party) | **129 / 129** pass as approved · 0 ledgered |
| SHACL 1.2 | W3C `shacl12-test-suite`, `vectors/shacl12/tests/` | **801 / 801** pass · 0 ledgered expected failures, 0 spec-contradicted; 801 graded in the approved SHACL and Rules lanes; 815 discovered: 287 `sht:Validate`, 276 `sht:EvalNodeExpr`, 43 `sht:Infer`, 209 SPARQL 1.2 RL |
| SHACL 1.2 unlisted vendored files | the 1 file of `vectors/shacl12/tests/` no upstream manifest includes | **1 / 1** graded apart from the approved suite: 1 exactly as written · 0 with a proven delta |
| SHACL (first-party corpus) | `crates/shapes/corpus/` | **73 / 73** frozen expected reports |
| Community SHACL dated profiles | `corpora/community/shacl/` (64 cases) | **115 / 115** applicable dated executions (REC 2017: 57, WD 2026: 58) over 535 route observations · 0 unsupported · 0 ledgered |
| SHACL prepared-product equivalence | `vectors/shacl/` (129), the `sht:Validate` entries of `vectors/shacl12/tests/` (274), and `crates/shapes/corpus/` (73) | **468 / 468** cases agree across source, admitted-product and rebuilt-product lanes: 457 byte-identical N-Triples reports, including 408 with validation results, and 11 identical validation errors. The 8 declared load failures have no product to compare, giving 476 discovered cases. Each case uses its own dated law. Every failure must be declared by its fixture; the SHACL 1.2 load-refusal ledger is empty. This row checks product preservation; the SHACL rows grade correctness |
| XSD/XPath regExp (first-party corpus) | `crates/rdf-core/corpus/xsd-regex/` | **292 / 292** cases · 0 ledgered. The shared compatibility translation (`purrdf_core::xsd_regex::compile`) used by unselected `sh:pattern`, SPARQL `REGEX`/`REPLACE` and ShEx `PATTERN` is graded once. Explicit dated native programs have separate native Rust vectors; see [Dated native XPath programs](#dated-native-xpath-programs). Hand-derived from XML Schema Part 2 Appendix G and XPath F&O 3.1 §5.6 — there is **no** redistributable W3C suite for this language in isolation, so none is claimed. Seven construct groups: flags (including F&O §5.6.2's own four worked `x` examples verbatim), anchors and the wildcard, quantifiers (including F&O §5.6.1's reluctant forms), the multi-character escapes, the `Is`-prefixed block escapes, class subtraction, and the refused constructs. See "Known gaps" for the shared compiler's back-reference refusal, trailing-newline differences for both multiline anchors, and case-variant differences under `i`, and [the recognizer boundary and the liberal edges](#xsdxpath-regex-the-recognizer-boundary-and-the-liberal-edges) for what the compiler now rejects outright and what it deliberately accepts more liberally |
| Schema → SHACL | first-party exact/lossy/corruption/resource suites + locked language oracles | **5 / 5** production directions; exact emitted-schema recompilation or located closed-profile losses; no deferred reader |
| Syntax codecs | W3C rdf-tests `crates/rdf/tests/corpus/w3c/` | **264 / 264** round-trip (nquads 27, ntriples 29, rdfxml 31, trig 67, turtle 110) · 0 gaps. The RDF 1.2 `syntax/` + `eval/` sub-suites, plus the `iri/` sub-suite: the `IRI-resolution-01/02/07/08`, `IRIREF_datatype` and `IRI_with_*_numeric_escape` cases, which exist only in the RDF 1.1 Turtle/TriG suites upstream because RDF 1.2 publishes no base-resolution eval tests — this is the end-to-end half of the base-IRI contract `crates/iri/tests/` pins unit-by-unit against RFC 3986 §5.4 |
| JSON-LD 1.1 context lens | W3C JSON-LD 1.1 REC + first-party RDF 1.2 vectors | **73 / 73** applicable toRDF · **13 / 13** exact compaction · 0 gaps; frozen provenance and checksums |
| CSVW | W3C CSVW manifests, `crates/rdf/tests/fixtures/csvw-w3c/` | **270 / 270** RDF cases · **282 / 282** validation cases · 0 xfail; production output also accepted by locked `csvw==4.1.0` |
| OBO Graphs view | official OBO Graphs 0.3.2 JSON Schema | production advanced-object fixture accepted; deliberate node/chain corruptions rejected |
| Research-object carriers | five adversarial native fixtures plus shared semantic matrix | **5 / 5** native fixtures import with non-empty located ledgers · **25 / 25** shared-semantic source/target paths stabilize; Frictionless output validates against the vendored Data Package v1 schema |
| SPARQL 1.0/1.1/1.2 | full W3C `sparql10` (data-r2) + `sparql11` (query+update) + `sparql12` + entailment, via `purrdf-sparql-conformance` | **1393** pass · 0 typed xfail · 0 fail (all W3C `service` federation cases green; SPARQL 1.1 query+update fully vendored; SPARQL 1.2 RDF-star triple-term/reifier/annotation surface fully passing; the first-party `purrdf-property-functions` manifest walks the relation seam's access-pattern lattice, its multi-output and empty-argument-vector shapes, and a call driven by graph data, and — through a relation that declares only `bf` — mode restriction, a written order the feasibility pass must REORDER before it can run, a fully bound call served by subsumption, and the seam's two hard errors (an unregistered call IRI and a chain with no feasible total order), each pinned by the text of the diagnostic that names it; the relation tuples themselves are read out of a fixture graph via `MemoryRelation::from_graph` rather than written as Rust; the first-party `purrdf-extend` manifest additionally walks nine temporal arithmetic cases through the shipped stack — instant difference, instant plus a yearMonth duration, sum/mixed-subtype/scaled/ratio duration cases, a timezone-mix case whose SRX omits the binding rather than serializing an error, duration equality's totality, and a FILTER threshold — proving the SEP-0002 operator surface end to end rather than only at the crate boundary; the same manifest also walks six `LATERAL` (SEP-0006) cases — the SEP's own worked examples (including the scoping oracle proving Project-boundary narrowing, not mere textual substitution), a shared-variable-injection case, and the SEP's own legal/illegal scope-restriction pair; the same manifest also walks nine SEP-0007 `EXISTS`/`NOT EXISTS` cases through the shipped stack — a `GRAPH ?g` correlated through the definition path, the `OPTIONAL`-padding law proven both as `EXISTS` (always true) and its `NOT EXISTS` twin (always false), nested `EXISTS`/`NOT EXISTS` through filter-only groups without over-capturing the inner's own fresh variable, a correlated `LIMIT 1` sub-select only the per-row definition path answers correctly, a correlated variable occurring only in a `MINUS` right operand, and the Part 3 assignment restriction's illegal `BIND`, `VALUES`, and `SELECT`-list projection-target trio as negative syntax tests; nothing is ledgered: the results comparer reads two numeric literals of the same datatype by value, so the upstream fixtures' inconsistent spellings of a computed number no longer register) |
| SPARQL CONSTRUCT (first-party corpus) | first-party corpus, `crates/sparql-conformance/corpus/construct/` | **29 / 29** cases · 0 ledgered. Both `CONSTRUCT` forms, paired case for case — every one of the 10 triple-form evaluation cases has a `graph`-prefixed quad-form counterpart, and the corpus test checks the pairing rather than asserting it. The SPARQL 1.1 §16.2 **triple**-producing form (rewrite, `CONSTRUCT WHERE` short form, unbound-variable skip, the §16.2 subject rule on BOTH terms a subject position refuses — a literal AND an RDF 1.2 triple term, which annotated data puts in reach of an ordinary triple pattern — at BOTH depths it applies, the asserted subject and the subject of a triple term nested in an object (graded apart because an ill-formed asserted subject is refused downstream whatever the template rule says, while an ill-formed nested one is not: an engine enforcing the model only at the asserted level emits it at exit status zero into a document its own readers refuse to parse, and persists it on an `UPDATE` path), per-row blank freshness, a `GRAPH`-scoped `WHERE`, solution modifiers, and an RDF 1.2 reifier + annotation template) expects Turtle — so a statement that gained a graph term would stop matching — and the **quad**-producing `CONSTRUCT GRAPH <iri>` form expects N-Quads carrying a graph the template names on every line. Nine quad-form cases have no triple-form twin by nature: `graphReifierScope` pins the RDF 1.2 statement layer's **per-graph keying** — one reifier id, one annotation predicate, two graphs, an annotation in the graph that declares the reifier and an ordinary quad in the graph that does not — which needs two graphs to say anything at all, and 8 syntax verdicts grade the quad-template grammar itself, bounding it from **both** sides: 1 positive spelling that parses and 7 refused spellings established empirically against the parser — a missing, literal or blank-node graph name (the name is a `VarOrIri`), a nested `GRAPH` block or one missing its braces (a block body is a `TriplesTemplate`), a `GRAPH` block in the `CONSTRUCT` short form (whose one block is read twice, as template and as `WHERE` algebra), and a property path inside a `GRAPH` block (a template asserts triples, inside a block exactly as outside one) |
| SPARQL DESCRIBE (first-party corpus) | first-party corpus, `crates/sparql-conformance/corpus/describe/` | **16 / 16** cases · 0 ledgered. §16.4 leaves the description implementation-defined, so no vendored manifest grades a `DESCRIBE` — this corpus is the form's only conformance measurement, pinning the engine's documented **Symmetric Concise Bounded Description** clause by clause: outgoing edges, incoming edges, the blank-node closure, the RDF 1.2 statement layer (the reifiers whose reified triple's subject **or** object lies in the closure, and their annotations — measured on both sides of that disjunction, with the object side isolated on a term that is the subject of nothing and whose reified triple is unasserted, and composed with the blank closure through a blank reifier and a blank annotation object), the three target-resolution rules (concrete IRI, bound variable, `*`), that a non-IRI binding describes nothing, that an unmentioned subject is empty rather than an error, and that a described statement stays in the graph it came from at **every** layer — the base quad, the reifier declaration and the annotation alike. That last claim is carried by three cases read over **TriG** and expected as N-Quads, so every expected row pins a graph: the clause-4 cases above all read a default-graph-only fixture, whose graph-less expectations cannot observe where a described statement lands, only that it was selected. Those three fix the extractor's selection/emission split: a reifier declaration is selected by its reified triple's subject-or-object membership in the closure and by **nothing else** — graph membership takes no part in the selection — and is then re-emitted into the graph that declared it, so a declaration made in one graph about a triple asserted in another is kept, and kept where it was declared; and an annotation rides with the declaration it annotates rather than with the reifier resource, which one reifier id declared in two graphs, annotated in each under the same predicate, measures |
| SPARQL CDT (SEP-0009) | vendored `awslabs/SPARQL-CDTs`, `vectors/sparql-cdt/` | **658 / 658** cases · 0 ledgered. Six groups: the `cdt:List` and `cdt:Map` function libraries (287 + 196), the `UNFOLD` graph pattern (42), the `FOLD` aggregate (30), `ORDER BY` over composite values (27), and blank-node identity inside composite lexical forms (76). This is an **independent oracle**: until it ran, every claim about this engine's CDT behavior rested on tests written beside the implementation by the same hand, which grade the engine against itself. Read it together with the [lexical-space divergence](#sep-0009-lexical-space-purrdf-reads-two-forms-the-spec-does-not) below — a number in this column cannot express it, because upstream ships no vector that exercises it |
| Entailment (SPARQL regimes) | W3C `sparql11` `entailment/` group, via `purrdf-sparql-conformance` | **70 / 70** · 0 ledgered — RDF/RDFS/OWL-RL chase, open-world OWL-Direct via the SHOIQ(D) tableau, RIF-Core rule engine, and RDF-axiomatic predicate typing |
| Entailment (OWL 2 DL consistency) | vendored W3C OWL 2 test suite, `crates/sparql-conformance/entailment-suite/w3c-owl2/` | **262 / 262** agreeing verdicts · 0 typed-ledger divergences. The DL lane runs 262 of 482 upstream consistency cases (226 `otest:ConsistencyTest` + 36 `otest:InconsistencyTest`). Of the 220 cases outside this run, 197 have a [dated probe](../crates/sparql-conformance/entailment-suite/w3c-owl2-rl/PROVENANCE.md) and 23 lack an RDF/XML premise. |
| Entailment (OWL 2 RL, W3C entailment tests) | vendored W3C OWL 2 entailment corpus, `crates/sparql-conformance/entailment-suite/w3c-owl2-rl/` | **50 / 50** agreeing · 0 typed-ledger divergences · 0 unledgered · 0 stale. Negative lane **23 / 23**: **no unsoundness** — the chase never derived a triple W3C publishes as *not* entailed. Read that number with its composition, which the harness prints: **3 of the 23 are decided refutations** and **20 are named admissions** (5 `premise-outside-rl`, 10 `conclusion-outside-rl`, 5 `construct-not-read`). All 23 make the soundness observation the lane grades; 3 of them are additionally entitled to call it a proof of non-entailment. Positive lane **27 / 27**, and the typed-divergence ledger is EMPTY (0 schema-conclusion, 0 negative-conclusion, 0 construct-outside-rl, 0 imports-unresolved); **0 are actionable** (0 missing-rule) |
| Entailment rule tables | `purrdf-entail` `rules()` / `implemented()` | `OWL-RL` **78 / 78** (OWL 2 Profiles §4.3 Tables 4–9) · `RDFS` **18 / 18** · `RDF` **3 / 3** · `D` **5 / 5** (§4.3 Table 8). This is **rule-table coverage, not entailment conformance** — the two are measured separately, and the row above is the second one: on this vendored W3C corpus, the OWL 2 RL entailment tests score 27 of 27 positive and 23 of 23 negative. Neither column counts an **extension** — the one rule the `OWL-RL` lane fires that no specification table states (`ext-eq-diff-sym`, symmetry of `owl:differentFrom`) is `extensions(Regime::OwlRl)`, is in neither `rules()` nor `implemented()`, and is rendered on its own `extension` line in every report. Every materializable regime is rule-complete; the four existential rules (`rdfD1`, `rdfD1a`, `rdfs14`, `rdfs14a`) fire through the restricted chase and their surrogate blank nodes are withheld at the materialization boundary rather than answered. Per-rule detail is generated and drift-guarded: [`docs/book/src/entailment-rules.md`](book/src/entailment-rules.md) |
| SPARQL execution governors | first-party frozen corpus, `vectors/sparql-governors/` | **57 / 57** pinned cases · 0 ledgered. **49 of them are band cases**, and the enumeration is exactly this: a **zero**, a **boundary** (the ceiling IS the measured cost, and must be admitted) and an **over-bound** (the measured cost minus one, and must trip) for each of the six caller-settable numeric dimensions (fuel, answer rows, intermediate cells, scratch bytes, remote requests, UDF depth) = 18; the same three for a deterministic injected deadline signal = 3; the same three for the two *engine-observed* property-function charge points taken **together** = 3; a boundary and an over-bound each for the two RDF 1.2 reifier lanes (fuel, answer rows) = 4, plus all three for the CONSTRUCTed reification layer = 3; a boundary and an over-bound each for the three lanes that take that engine-observed pair **apart** = 6 — one isolating `property-function-invocation` (twelve invocations of a relation that emits nothing, so the band carries zero row charges), one isolating `property-function-row` (one invocation emitting twelve rows), and one driving 1200 rows, above the evaluator's fork threshold, where the metered measurement runs on the sequential chunk driver and the band on the parallel one, so the boundary itself is the parity claim; a boundary and an over-bound each for the two lanes that take the **aggregate** pair apart = 4 — one isolating `aggregate-invocation` (twelve aggregate expressions folding one implicit group whose input matches nothing, so the band carries zero accumulation charges) and one isolating `aggregate-accumulation` (one aggregate expression folding twelve rows into one implicit group, so the band carries exactly one invocation charge); and a boundary and an over-bound each for the two lanes that exercise a **registered custom aggregate** rather than a built-in = 4 — `aggregate-custom-fuel-*` folds the identical group shape `aggregate-accumulation-*` does through the custom path instead, so the two lanes' fuel is directly comparable (and is, byte for byte: 45 either way), and `aggregate-custom-scratch-bytes-*` drives 1200 rows into one implicit group, above the within-group chunk threshold, banding the custom accumulator's declared `ScratchBytes` state bound — the one dimension no built-in aggregate ever charges, and the one whose within-group chunk plan is now a pure function of the group's row count rather than of the host's thread count. The isolating lanes carry no `zero` member on purpose: a zero fuel ceiling trips before any relation or aggregate expression is resolved, so a zero band would pin a case in which the seam never fires. The schedule's third property-function point, `property-function-work`, is *reported* by the relation rather than counted by the evaluator, and every relation in this corpus is a scripted fixture with nothing to report — so it appears as `property-function-work 0` in each decomposition below and is banded by the surface that reports it non-zero — the embedding kNN relation, whose four governor cases are in the `SPARQL embedding kNN` row above — rather than here. The two additional temporal-exact fuel bands pin 21-place dateTime/dayTimeDuration arithmetic and SECONDS under profile v18, with the completing boundary and one-below refusal. The two numeric-default fuel bands pin full-scale terminating division, half-even repeating division and the changed tower charge under profile v17. Numeric boundaries are derived from `QueryGovernors::METERED`; deadline boundaries are derived from the complete run's stop-poll count; every boundary is re-derived on each run, never authored. The remaining 8 cases name seams rather than bands: the federated `SERVICE` transport seam (3), the property-function relation seam's deaf/cooperating pair (2), a fuel ceiling that lands **between** an invocation and its first row — host code entered, one row pulled, that row refused at admission (1), a real wall-deadline smoke case that pins only that a trip happened and named the deadline, which is the whole of what a time-dependent trip guarantees (1), and `exists-inner-counters` — an authored, generous fuel ceiling naming the `EXISTS`/`NOT EXISTS` evidence seam, exercising all three counters (`exists-probe-answered`, `exists-definition-answered`, `exists-inner-solutions-consumed`) at once with its `.charges` decomposition read straight off `explain_query`'s ledger, the same way the two aggregate-isolating lanes are (1). Each deterministic case pins its outcome discriminant, its certified rows and certificate class, and — recorded **separately**, so a schedule change that cut in the same place is still visible — what it spent; each relation case, the two aggregate-isolating cases, AND the two custom-aggregate lanes additionally pin the metered fuel decomposed **per charge point**, which is what makes the isolating lanes isolating rather than merely differently shaped. The two custom-aggregate lanes reach that decomposition through `NativeSparqlEngine::explain_query_with_options` (with `QueryOptions::aggregates` populated) — the injected-seam explain entry a REGISTERED custom aggregate needs, the exact counterpart the same entry (with `QueryOptions::property_functions` populated instead) is for a scripted relation |
| SPARQL embedding kNN | first-party, `crates/purrdf/tests/embedding_knn_e2e.rs` + `knn_wasm_determinism.rs` | **15 / 15** cases · 0 ledgered. Counts **test functions, not fixtures** — the lane grades a *seam*, not a document format, so it has no corpus: every fixture is a PURREMB artifact sealed in-process by `purrdf::embedding`'s own writer and reached only through query text. 12 are the e2e surface — rank order, an unregistered IRI reading as an ordinary triple pattern, join-back by basic graph pattern, the `LIMIT`-is-a-prefix law at every k, byte identity across two independently built artifacts, the true k-nearest of a crowded space, four governor cases pinning that the search is charged in proportion to the candidates **examined** rather than the rows returned, and two pinning the generation a space attests — one artifact under one binding attests one generation, and the same artifact under different term bindings attests a different one, because the map from a row to the term it stands for is a host argument and a matrix-only identity would call those two spaces the same index. Those four are why this row exists beside the governor row: `property-function-work` is *reported by the relation* rather than counted by the evaluator, and every relation in `vectors/sparql-governors/` is a scripted fixture with nothing to report, so this is the only surface that bands that charge point non-zero. The remaining three are native arithmetic pins, including cosine and squared-Euclidean lane trees: five neighbours and their exact `xsd:double` distance lexicals held as Rust literals rather than recomputed — a test that recomputes its expectation with the kernel under test agrees with any kernel at all — so a reassociated sum or a fused multiply-add that swaps two near-tied neighbours fails here rather than surfacing as a mystery reordering in a browser. These numeric expectations run natively; actual WASM dispatch and SIMD kernels are selected separately by `make wasm-test` |
| GeoSPARQL 1.1 determinism corpus | first-party, `purrdf_geo::determinism::CORPUS` | **20 / 20** geometries · 0 ledgered. Counts corpus geometries, not test functions. Their WKT/GeoJSON bytes, DE-9IM matrices, exact planar measures and IEEE encodings fold into the single `GOLDEN_DIGEST` in `crates/geo/tests/determinism.rs`; the conformance matrix compares the printed digest with that frozen source value. The polygon/mixed-collection length correction includes polygon boundaries and selects the greatest dimension-total; its deliberate byte change is documented beside the golden. This row grades deterministic planar output, not independent OGC semantic conformance or the geographic numerical corpus. No OGC GeoSPARQL conformance suite is vendored or claimed. The twelve first-party SHACL cases mirror the published validator using caller-selected `example.org` vocabulary; nine query-rewrite, nine scalar-function and four layout cases run separately in `make check`. The explicit carrier-only scalar adapter registers twelve construction/serialization refusals and checks representative named errors rather than plausible default answers. The standard geographic adapter additionally implements `transform`, `buffer` and `metricBuffer` through its selected operation/profile law; nine construction/serialization functions remain named hard errors. The neutral geographic kernel's numerical, geometry, cover, ownership and host cases are separate acceptance, not additional entries in this twenty-geometry row. Native digest execution, release WASM compilation and actual portable/SIMD geographic transcript execution are distinct checks (`make check`, `make wasm`, `make geo-determinism`). |
| RDFC-1.0 canonicalization | W3C fixtures, `crates/rdf/tests/fixtures/rdfc/` | **65** vectors (64 eval + 1 negative), green |
| rdflib drop-in (LSP) gate | rdflib 7.6 own vendored tests | Required current-gate scoreboard: **79** pass · 7 strict-xfail (ledgered) |
| Python binding suite | first-party, compat differential vs rdflib 7.6 included | **1597** pass · 4 strict-xfail (ledgered in the rdflib differential). Counts the first-party binding suite, including entailment, GTS, projections and shapes. The vendored suite reports its own row. |
| GTS transport | frozen cross-language vectors, `vectors/` | **38 / 39** folds match their committed `<id>.expected.json` byte-for-byte. The sole ledgered vector, `15b-anon-bnode-union`, differs only in anonymous blank-node spelling. Its N-Quads must be RDF-isomorphic and all other oracle fields must match exactly. The harness rejects any unlisted difference or stale ledger entry. This count excludes the signed corpus, whose differences the `signed_corpus` harness lists separately. |

The carried GTS fold count does not include the upstream
`13c-self-describing-triple-term` case. That oracle keeps two quads whose terms
resolve to the same triple. The engine collapses identical value rows as
specified by GTS version 1 sections 7.1 and 7.8.

The `signed_corpus` harness reads first-generation signed files and checks
status and reported key identifiers with and without the verification key.
The immutable local snapshot carries five expectations for header values
placed under registered labels. The harness asserts their exact invalid
outcomes and flags stale discrepancies. The
[migration corpus](https://github.com/Blackcat-Informatics/gmeow-gts/tree/49b839649c3527ecccd380bbe4958fb6689c01a6/vectors/signed)
uses private labels for those grammar cases. To qualify it, set
`PURRDF_GTS_SIGNED_VECTORS` to the archive's `vectors/signed` directory and
`PURRDF_GTS_SIGNED_REVISION` to its revision, then run
`cargo test --locked -p purrdf-gts --test signed_corpus -- --nocapture`.
The harness requires every case at the migration revision to agree. The
[supplemental supplier revision](https://github.com/Blackcat-Informatics/gmeow-gts/tree/4358f86ef368d446a6c5ac221276bf7d903f3e75/vectors/signed)
qualifies the eleven registered label cases for IV, Partial IV and
countersignature.

## Native YAML-LD Basic

The native YAML-LD reader targets the
[YAML-LD 1.0 Working Draft of 24 October 2026](https://www.w3.org/TR/2026/WD-yaml-ld-10-20261024/).
`yamlld_to_jsonld`, the YAML-LD codec and default dataset parsing share one
bytes-to-Basic-value adapter. `YamlLdOptions` exposes first-document selection
by default, `extract_all_scripts` for all documents, and explicit lexical and
semantic admission bounds. The selected value enters the existing JSON-LD
expander directly; it is not serialized and parsed again for RDF construction.
String conversion separately admits escaped JSON output and writer scratch
under `max_serialization_bytes`, in addition to the already admitted Basic
value. Direct RDF parsing does not serialize or spend that allowance. The byte
input ceiling is checked before UTF-8 decoding scans the input.

The native `native_codecs::jsonld::parse_yamlld_with_context` entry takes an
explicit `CompiledJsonLdContext` and `YamlLdOptions`. Compile the context with
`CompiledJsonLdContext::compile_with_registry` to supply initial terms, a caller
document IRI for relative identifiers and an immutable offline context registry.
Inline context and base directives use the shared JSON-LD engine; context lookup
does not acquire network or filesystem documents. YAML admission and first/all
selection remain controlled by the supplied options. The native
`yaml_mapping_keys::configured_yamlld_context_reaches_shared_expansion` case
checks this boundary. It does not qualify foreign context-input controls or the
pinned W3C expansion family.

Native offline registries accept mixed document formats through
`JsonLdContextRegistry::new_with_formats` and explicit
`JsonLdContextFormat::Json` or `JsonLdContextFormat::Yaml(YamlLdOptions)` tags.
The existing `new` constructor and foreign options schema retain strict JSON
decoding. Original document bytes retain the fixed registry and loaded-byte
ceilings; YAML admission controls and shared context compilation budgets also
apply. Relative context references, imports and scoped contexts resolve through
the same immutable registry. Context documents still require an `@context`
wrapper, and imports require its object form. All-document YAML selection
produces an array and therefore fails that wrapper requirement. Formats are
never inferred, and no network or filesystem documents are acquired. The native
`mixed_context_registry_reuses_yaml_admission_and_shared_resolution` case checks
mixed resolution and YAML input admission; it does not qualify the remaining
pinned context fixtures or foreign context-input controls.

The implementation applies the draft's document-loading and mapping-key
requirements in two phases. The complete stream must have valid YAML syntax,
acyclic document-local aliases, mapping/sequence/null roots and string mapping
keys. The mapping-key requirement is that each key is a scalar whose resolved
tag is `tag:yaml.org,2002:str`; decoded string identity also determines duplicate
keys. These checks apply to unselected documents. Deferred lexical key ingestion
preserves entries until that resolved identity can be checked.

Semantic construction then applies the draft's first-document or all-document
selection. Only selected values undergo Core scalar-tag validation, non-finite
number refusal and exact numeric materialization. Consequently a later mapping
with a non-finite or unsupported tagged value does not fail first-document
construction, while a later invalid key, root or cyclic alias does. This is the
native interpretation of loading the complete stream before constructing the
selected JSON-LD values; loading is not eager construction of every document.
Absent streams, explicit empty documents and resolved null roots contribute no
RDF statements. All-document arrays are traversed as document entries, including
nested arrays and null, while arrays inside JSON literals stay literal.

| Obligation | Native diagnostic |
| --- | --- |
| Invalid UTF-8 bytes | `invalid-encoding`, with the original byte index in its message and line/column in its location |
| A key does not resolve to a string scalar | `mapping-key-error` |
| Invalid YAML, duplicate keys, unsupported roots, cycles or selected scalar construction | `loading-document-failed` |
| Input, document, node, depth, numeric, allocation, output or physical storage exhaustion | Explicit `native-yaml-*` refusal retaining the typed YAML or storage cause |

The consuming Lex projection resumes the exact retained arena account,
including document metadata, and admits validation scratch, prepared values,
alias copies and final output while that arena is alive. One numeric account
covers global key/root classification and selected value construction. Prepared
alias targets produce independent JSON copies without materializing numeric
spellings again. Expanded selected nodes and collection depth are bounded;
unselected value graphs do not consume those construction bounds.

Native cases live in `crates/lex/tests/yaml_syntax.rs`,
`crates/rdf/tests/yaml_mapping_keys.rs` and
`crates/rdf/tests/relative_iri_base.rs`. They cover selection and phase refusals,
combined admission, native routing, JSON-LD entry arrays, explicit blank-label
sharing and anonymous alias copies. Their scope is the native Basic input path.

Native `expand_jsonld_with_context` and `expand_yamlld_with_context` return the
expanded JSON-LD document as an owned value array. JSON and YAML dataset parsing
use this same stage before context-free node-map construction and RDF lowering.
The stage implements ordinary document expansion from the
[JSON-LD 1.1 API Recommendation of 16 July 2020](https://www.w3.org/TR/2020/REC-json-ld11-api-20200716/#expansion-algorithm).
It preserves nested and repeated node objects, anonymous objects without minted
identifiers, list order, indexes, graph/reverse/included structure and original
JSON values, including `@json` payloads. RDF lexical conversion and node merging
occur afterward. Standard unmapped-property dropping applies; an undefined
property is not refused. Unmapped index metadata succeeds structurally and
is explicitly refused by RDF lowering; custom index mappings emit RDF properties.

`JsonLdExpansionLimits::max_allocation_bytes` controls a new, separate native
construction account, defaulting to 32 GiB. Output copies and working buffers
are admitted before allocation, with released scratch refunded after destruction.
The original decoded JSON/Basic value and native context/compiler/resolver state and native normalization scratch
remain outside this account. JSON input still has its existing 4 GiB, depth 128
and 33,554,432-value limits; YAML retains its explicit phase limits. This is not
a combined process-memory limit or the serializer's separate working envelope.
The native structural APIs accept explicit limits; ordinary dataset parsing
uses their default. Foreign signatures and input-options schemas are unchanged.

The native `configured_yamlld_context_reaches_shared_expansion` case includes an
expected structural oracle and native resource refusal. The full pinned Expand
inventory and the cases it qualifies are described below.

Native `flatten_jsonld_with_context` and `flatten_yamlld_with_context` implement
context-free flattening under sections 7.1 and 7.2 of the same Recommendation.
They accept a compiled input context and explicit expansion and flatten limits;
YAML also retains its existing Basic selection options. The result is an owned
JSON array, with graph and node records ordered lexically. No output context is
selected and no output compaction occurs. The shared expanded-JSON node map also
feeds actual RDF parsing, before typed RDF term conversion and materialization.
It merges identifiers per graph, extracts nested nodes, handles reverse/included
nodes, retains indexes with conflicting-index refusal, preserves empty named
graphs and list duplicates, and suppresses equivalent ordinary property values.
Node and value indexes remain in flattened output; list indexes are omitted as
section 7.2 requires. The shared map separately records semantic index presence
for RDF's explicit losslessness refusal, without inspecting opaque JSON payloads.
RDF numeric conversion follows section 8.2 by value, independently of equivalent
JSON number spellings. Integral magnitudes below `10^21` retain exact integer
lexicals unless explicitly typed as doubles; actual doubles use the native conversion.
Compaction permits raw JSON coercion only for a single unannotated payload under
an alias that does not force an outer array. Other property groups and annotated
values use existing typed lexical routes, while RDF lists retain their list form.
Original literal and opaque JSON values remain intact. Native triple wrappers
remain atomic terms, with annotations attached to their original occurrences;
annotation roots stay detached while their nested ordinary nodes retain graph scope.
Normative flattening remaps explicit and anonymous blank identifiers. The RDF
issuer preserves encoded label/scope identity and reserves original blank-label
strings, using the same deterministic traversal and fresh-label prefix. Incidental
anonymous numbering can change with the shared traversal order.

`JsonLdFlattenLimits::max_allocation_bytes` defaults explicitly to 32 GiB for
new node-map, issuer, comparison, work and output storage. Native allocations
are admitted before construction and scratch is destroyed before its refund.
Expanded input is retained under its separate account and is never refunded
against this allowance. Decoded input, compiler/resolver storage and later RDF
materialization remain separate; this is no combined operation-memory cap.
Dataset parsing uses the default flatten allowance. The native
`context_free_flattening_preserves_nodes_and_native_terms` case uses exact JSON
structures, JSON/YAML agreement and refusal/valid neighbors. Existing native RDF
lens and pinned ToRDF coverage exercise the shared production consumer. This
does not qualify the pinned Flatten fixture, which also needs output-context
compaction with `compactArrays: false`, or establish complete suite conformance.

The upstream YAML-LD corpus is pinned at repository revision
`fafcf7ae69d5e5cb7402e71dfd5cd2c03c18f29f`, the publication-day cutoff, under
[`vectors/yaml-ld`](../vectors/yaml-ld/PROVENANCE.md). Its unchanged manifest has
97 entries. The native `yaml_mapping_keys::pinned_w3c_normative_rdf_construction`
case selects all eleven normative positive `jld:ToRDFTest` entries, decoding the
actual `extractAllScripts` option and comparing native RDF construction with
pinned N-Quads by dataset isomorphism. It covers anchor-name independence,
shared explicit blank nodes across documents, mixed empty/nonempty streams,
standalone and zero-document streams, and leading/trailing empty documents.
The two informative Extended YAML ToRDF entries are explicitly excluded.

The native `yaml_mapping_keys::pinned_w3c_structural_expansion` case accounts
for all 80 Expand entries. It compares 32 positive cases against exact
expanded document structures and 22 negative cases against their expected
error codes and checks that each refusal has a source location. PurRDF uses
hyphens for the spaces in the two upstream error names. Contexts come from the
unchanged corpus through an explicit
offline registry. Nineteen expected successes refer to a remote YAML-LD
context document with a bare `@vocab` mapping. The
[JSON-LD Context Processing Algorithm](https://www.w3.org/TR/json-ld11-api/#context-processing-algorithm)
requires the remote document to contain `@context`. The harness records their
refusal separately and never counts them as passes or rewrites the fixture.
Four positives require HTML script loading and are inventoried separately.
Three informative Extended YAML entries are explicitly excluded. These
results do not establish complete YAML-LD Basic conformance.

Source-cover RDF export and strict reconstruction are implemented through the
`purrdf::yaml` facade and shared host boundary. Native
`crates/yaml/tests/roundtrip.rs` exercises lexical retention, cover integrity,
identity and reprojection. The existing `convert_cli` case
`yaml_source_exports_and_reconstructs_exact_bytes_with_explicit_bounds` drives
export/root-output/reconstruct through the executable, including explicit bounds
and exact original bytes. This lexical source workflow is independent of Basic
semantic construction; see [the codec documentation](book/src/concepts/codecs.md#exact-yaml-source-reconstruction).

Configured semantic input controls are delivered through the shared boundary,
foreign bindings and CLI reader roles documented in
[YAML input options](YAML_INPUT_OPTIONS.md). Focused native host cases cover the
CLI role forwarding and pre-acquisition refusals. Initial contexts and mixed
offline registry documents compile at the shared boundary with the effective
caller base. The native `configured_yamlld_input_context_preserves_rdf_base_and_admission`
case checks configured RDF, base metadata, registry admission and native base
compatibility. The `convert_cli::configured_yamlld_context_options_reach_retrieval_and_caller_bases`
case checks the existing options-file route and refusal output atomicity.
The existing `convert_cli`
cases `expanded_jsonld_and_yamlld_cli_bytes_are_frozen` and
`configured_jsonld_cli_modes_registry_yaml_and_errors_share_one_schema` pin
expanded output bytes and compare configured JSON-LD/YAML-LD canonical datasets.
These are scoped implementation checks, not a complete conformance verdict.
[Context and carrier documentation](book/src/concepts/jsonld.md#yaml-ld-semantic-translation)
distinguishes standard Basic processing from the RDF 1.2 carrier additions.

## Where the suites live

- `vectors/shexTest/` — the official ShEx suite pinned at tag `v2.1.0`
  (upstream `main` has drifted to 2.2-alpha `EXTENDS` tests, out of scope for
  ShEx 2.1). See its README for provenance.
- `vectors/shacl/` — the W3C SHACL test suite (`data-shapes-test-suite`),
  `core/` and `sparql/` manifests, plus the SHACL-AF corpus under
  `vectors/shacl/af/`. **No W3C SHACL-AF conformance suite exists**, so that
  corpus is part vendored and part first-party in BOTH halves: `af/` validation
  cases (6 vendored from pySHACL's DASH tests, 3 first-party) and the
  `af/rules/` inferred-graph fixtures (DASH `dash:InferencingTestCase` rules plus
  first-party cases) driving the SHACL Rules harness. Each half's README says
  which files are which, and records provenance.
- `vectors/shacl12/` — the W3C SHACL 1.2 vocabularies (`shacl.ttl`, `shnex.ttl`,
  `shnex-sparql.ttl`, `shacl-shacl.ttl`) and the whole `shacl12-test-suite`
  tree, vendored byte-exact from `w3c/data-shapes` at a pinned commit by
  `scripts/vendor-shacl12.py` and frozen by
  `scripts/conformance-frozen/vectors-shacl12.sha256`. Run by
  `crates/shapes/tests/w3c12_conformance.rs`; its `PROVENANCE.md` records the
  commit.
- `vectors/shacl-reports/` — the Working Group's SHACL 1.0 test inventory
  (`data-shapes-test-suite/reports/alltests.ttl`), copied byte-exact from
  `w3c/data-shapes` at commit `4cd46986` and frozen by
  `scripts/conformance-frozen/vectors-shacl-reports.sha256`. The SHACL 1.0
  harness checks its EARL report against the inventory's approved entries.
- `vectors/sparql-cdt/` — the SEP-0009 Composite Datatypes suite, vendored
  verbatim from `awslabs/SPARQL-CDTs` at commit `e0a7465` by
  `scripts/vendor-sparql-cdt.py` and frozen by
  `scripts/conformance-frozen/vectors-sparql-cdt.sha256`. Run by
  `crates/sparql-conformance/tests/cdt_corpus.rs` through the corpus's own
  `mf:include` aggregator, so a re-sync that adds a group is picked up with no
  edit. It lives under `vectors/` rather than `suite/` for the same reason the
  two query-form corpora live under `corpus/`: it reports its OWN matrix row
  instead of folding into the full-corpus tally.
- `vectors/sparql-governors/` — PurRDF's own frozen execution-governor corpus:
  54 cases pinning the outcome, the certified rows and the consumption of a
  governed query, byte-frozen and content-addressed as
  `purrdf_sparql_eval::GOVERNOR_CORPUS_DIGEST`. See its README for the band
  matrix and for what the corpus deliberately does not pin.
- `crates/shapes/corpus/` — PurRDF's own frozen SHACL corpus: 73 cases with
  byte-frozen expected reports, covering purrdf-specific behavior (reifier
  shapes, path forms, property pairs, qualified shapes, SHACL-AF
  `sh:expression`).
- `corpora/community/shacl/` — the community-proposed SHACL corpus: 64 cases with
  inline expected reports, run under each case's applicable dated profile,
  the SHACL Recommendation of 20 July 2017 (57 executions) and the SHACL 1.2
  SPARQL Working Draft of 18 September 2026 (58 executions). Each validation
  execution runs through the fresh, prepared and restored-product
  complete-report routes, and `crates/conformance-kit` compares every complete
  report with its expectation by graph isomorphism in source context, keeping
  `sh:sourceConstraint`, messages, details and path topology. Refusals are
  compared by their typed reason. A profile with no built-in dated law is
  counted as unsupported, apart from failures. The source-derived expectations
  and review records live in `corpora/community/reviews/`; no independent human
  review, external-engine certification or W3C approval is claimed.
- `corpora/community/sparql/` — fifteen community-proposed interaction and
  SERVICE cases. Every query runs through native execution and two reuses each
  of text-prepared and algebra-prepared plans: 75 route observations. The shared
  bag grader preserves exact headers, empty rows, multiplicity and one global
  scoped-blank bijection. SERVICE uses independently parsed local endpoint
  fixtures and the native offline resolver. The complete community catalog has
  79 cases, 130 case/profile executions and 610 route observations, reported
  separately by language and by actual profile/surface in EARL.
- `corpora/community/engines/` — the community corpus run through Apache Jena
  and pySHACL, pinned by digest and never vendored (`make community-engines`,
  report-only and outside `make check`). Each engine's run records every
  execution, an EARL report, and a triage of every disagreement with the
  specification clause that decides it; an execution under a profile an engine
  does not declare is counted as unsupported, never as a pass.
- `crates/rdf-core/corpus/xsd-regex/` — PurRDF's own XSD/XPath `regExp` corpus:
  292 cases across seven `.cases` files, grading
  `purrdf_core::xsd_regex::compile` — the shared compatibility translation
  used by unselected `sh:pattern`, SPARQL `REGEX`/`REPLACE` and ShEx `PATTERN`.
  Explicit dated native execution has separate native Rust vectors described
  under [Dated native XPath programs](#dated-native-xpath-programs).
  Hand-derived from XML Schema Part 2 Appendix G and XPath F&O 3.1
  §5.6; its README specifies the line format and cites the clause behind each
  group.
- `crates/shapes/src/schema_import.rs`, `crates/shapes/src/linkml/importer.rs`,
  and the Pydantic/TypeScript/GraphQL module tests — the five schema → SHACL
  reverse contracts, including deterministic exact recompilation, complete
  located loss profiles, corruption failures, fixed resource limits, and
  arbitrary-input panic guards. `crates/shapes/examples/schema_reverse.rs`
  exercises the public facade end to end.
- `crates/sparql-conformance/` — the native W3C SPARQL 1.0/1.1/1.2 harness
  plus first-party extension-function and standpoint suites. The frozen
  `suite/w3c-sparql10/` tree includes all 29 data-r2 groups, 482 cases, and
  the separate sort extension, every file under its upstream name. The
  extension's one case, `dawg-sort-11`, orders a simple literal before the
  `xsd:string` of the same spelling: RDF 1.2 makes them one term and SPARQL
  1.2 §15.1 has no such rule, so the `SPARQL 1.0 sort order under RDF 1.2`
  row grades it apart, asserting the SPARQL 1.2 order over the frozen
  result's exact terms. The root `manifest.ttl` only includes the 29 groups, so the
  runner treats it as an index and never runs the groups through it; native
  inventory tests compare its closure with discovery, require each case IRI
  exactly once, and account for every vendored file no upstream manifest
  lists (the `SPARQL 1.0 unlisted vendored files` row). Cases that declare
  `mf:requires` run with exactly the features they name; the one operator
  extension among them, `mf:KnownTypesDefault2Neq`, is the engine's
  per-request `QueryOptions::disjoint_language_strings`.
- `crates/sparql-conformance/corpus/construct/` and
  `crates/sparql-conformance/corpus/describe/` — the two first-party
  query-form corpora, run by `tests/construct_corpus.rs` and
  `tests/describe_corpus.rs`. They live under `corpus/` rather than `suite/`
  precisely so each reports its OWN matrix row instead of folding into the
  full-corpus tally, and both are byte-frozen by
  `scripts/conformance-frozen/sparql-conformance-corpus-*.sha256`.
- `crates/sparql-conformance/entailment-suite/w3c-owl2/` — the vendored W3C OWL 2 test
  suite, with a `profile.json` and premise for each selected consistency
  case. These inputs drive the DL consistency harness
  (`crates/sparql-conformance/tests/owl2_conformance.rs`). Its divergence ledger
  lives in `crates/sparql-conformance/src/owl2.rs` and is frozen by
  `scripts/conformance-frozen/sparql-conformance-w3c-owl2.sha256`.
- `crates/sparql-conformance/entailment-suite/w3c-owl2-rl/` — the vendored W3C
  OWL 2 **entailment** suite, fetched directly from
  <https://www.w3.org/2009/11/owl-test/all.rdf>: 50 cases (27 positive
  RL-profile RDF-Based entailments plus all 23 negative entailments), each a
  premise ontology with its conclusion or non-conclusion ontology, driving the
  OWL 2 RL chase harness
  (`crates/sparql-conformance/tests/owl2_rl_conformance.rs`). Its divergence
  ledger lives in `crates/sparql-conformance/src/owl2_rl.rs`. Alongside the
  cases sits `census.tsv`, one row per upstream `otest:TestCase` (489 rows)
  recording each case's disposition in *both* corpora plus, for the
  consistency-shaped cases the DL corpus excludes, what the tableau actually did
  with it — so no exclusion is silent. Both are frozen by
  `scripts/conformance-frozen/sparql-conformance-w3c-owl2-rl.sha256`.
- `crates/purrdf/tests/embedding_knn_e2e.rs` and
  `crates/purrdf/tests/knn_wasm_determinism.rs` — the embedding kNN lane.
  **There is no corpus directory**, deliberately: the lane grades the PURREMB
  kNN property-function seam, and its fixtures are PURREMB artifacts sealed
  in-process by `purrdf::embedding`'s writer rather than files on disk. The
  determinism cases' expectations are pinned Rust literals for the same reason
  frozen vectors would be — recomputing them with the kernel under test would
  agree with any kernel at all. These arithmetic probes run natively; `make wasm-test` selects the actual
  WASM dispatch and SIMD kernels.
- `purrdf_geo::determinism::CORPUS` and `crates/geo/tests/` — the GeoSPARQL 1.1
  lane, also with **no corpus directory** and, unlike every other row, **no
  vendored OGC suite**: the SHACL shapes are first-party `example.org` mirrors
  of the shipped OGC 22-047r1 validator (PurRDF mints no vocabulary IRIs, so the
  validator cannot be vendored verbatim). The corpus the matrix row counts is
  the 20 in-code geometries of `purrdf_geo::determinism::CORPUS`, and the pin is
  a single `u64` golden in `crates/geo/tests/determinism.rs`, folded over their
  serialized bytes. `crates/geo/examples/geo_digest.rs` prints the digest and
  the corpus size on two clean lines — an example rather than a test precisely
  so the native conformance matrix can read it without parsing a test runner's
  format. The matrix reads the golden out of the test source rather than
  restating it; the complete corpus executes in native Rust.
- `crates/rdf/tests/corpus/w3c/` — the W3C rdf-tests syntax corpus (Turtle,
  TriG, N-Triples, N-Quads, RDF/XML) driving the native-codec round-trip gate.
- `crates/rdf/tests/fixtures/jsonld-w3c-rec/` — the revision-pinned W3C JSON-LD 1.1
  REC vectors and manifest subset used by the shared context-lens harness.
- `crates/rdf/tests/fixtures/rdfc/` — the W3C rdf-canon (RDFC-1.0) vectors.
- `crates/rdf/tests/fixtures/csvw-w3c/` — the revision-pinned W3C CSVW RDF
  conversion and metadata-validation manifests. The harness asserts exact case
  and expected-result inventories with an empty XFAIL ledger.
- `crates/rdf/tests/fixtures/obographs-0.3.2/` — the official OBO Graphs 0.3.2
  JSON Schema closure, license/provenance evidence, and pinned hashes used by
  the independent production-output oracle.
- `crates/rdf/tests/fixtures/research-objects/` — adversarial Croissant 1.1,
  RO-Crate 1.3, DataCite 4.6, DCAT 3, and Frictionless Data Package v1 native
  fixtures/goldens plus complete caller-owned carrier configurations and the
  shared 5×5 semantic-transcode fixture. RO-Crate additionally has exact
  attached metadata and self-contained preview goldens, payload ownership/size
  rejection cases, and host-surface parity coverage.
- `crates/rdf/tests/fixtures/dataset-description/` — complete caller-owned
  DCAT RDF and VoID configurations, a multi-graph RDF 1.2 source, and an exact
  VoID Turtle golden. Tests cover every registered native syntax, bounded
  CONSTRUCT execution, mapped DCAT RDF, selected-graph statistics, partitions,
  longest-prefix linkset classification, insertion-order invariance, and exact
  resident/packed-view parity.
- `crates/iri/tests/` — the IRI/URI validity vectors and RFC 3986 §5.4
  resolution examples.
- `bindings/python/tests/rdflib_suite/vendor/` — rdflib 7.6's own tests,
  vendored verbatim and run against the PurRDF drop-in.
- `vectors/*.gts` + subdirs — the GTS conformance corpus (governed in
  [`gmeow-gts`](https://github.com/Blackcat-Informatics/gmeow-gts)). The 68
  files of the 34 upstream vectors at the top of `vectors/` are byte-identical
  to the upstream corpus, shared byte-exact with the other GTS engines, and
  byte-frozen (`scripts/conformance-frozen/vectors-flat.sha256`). The other ten
  files, five vectors, are this project's own generated files and are not
  frozen.

## Running them

```sh
make conformance                                      # the single matrix (all of the below + the rdflib gate)
make w3c-earl                                         # clean tree only: writes target/w3c-earl/purrdf-shacl-earl.ttl and purrdf-shacl12-earl.ttl (W3C_EARL_DIR overrides the directory)

cargo test -p purrdf-iri                               # IRI + RFC 3986 resolution
cargo test -p purrdf-shex                              # all four ShEx suites
cargo test -p purrdf-shapes --test w3c_conformance -- --nocapture   # W3C SHACL scoreboard
cargo test -p purrdf-shapes --test w3c12_conformance -- --nocapture # W3C SHACL 1.2 scoreboard
cargo test -p purrdf-shapes --test conformance         # the 73-case frozen corpus
cargo test -p purrdf-sparql-conformance --test community_conformance -- --nocapture # native community SHACL and queries
cargo run -p purrdf-shapes --example schema_reverse --locked        # all five schema readers
make pydantic-oracle linkml-oracle typescript-oracle graphql-oracle # independent schema runtimes
cargo test -p purrdf-sparql-conformance                # W3C SPARQL
cargo test -p purrdf-sparql-conformance --test governor_corpus      # frozen governor corpus
cargo test -p purrdf-sparql-conformance --test construct_corpus     # first-party CONSTRUCT corpus
cargo test -p purrdf-sparql-conformance --test describe_corpus      # first-party DESCRIBE corpus
cargo test -p purrdf --test embedding_knn_e2e --test knn_wasm_determinism  # embedding kNN lane
cargo run -p purrdf-geo --example geo_digest            # the geo determinism corpus digest (the matrix row)
cargo test -p purrdf-geo                               # the whole GeoSPARQL 1.1 lane (graded by `make check`)
make wasm-test                                        # focused WASM target probes (own gate)
cargo test -p purrdf-rdf                               # RDFC-1.0 + codec goldens
make projection-oracles                               # W3C CSVW + independent CSVW/OBO checks
cargo test -p purrdf-gts                               # GTS vectors
cd bindings/python && uv run pytest tests/test_rdflib_suite.py -q   # rdflib drop-in gate
```

`make check` runs the Rust suites as part of the workspace gate; `make pytest`
runs the Python gate; `make conformance` runs the conformance slices of both as
one reported matrix.

## Ledger discipline

A harness never skips silently. The four mechanisms:

1. **Exact totals** — each harness asserts the number of discovered tests, so
   corpus drift (a deleted or unreachable manifest entry) fails loudly.
2. **XFAIL ledgers** — known gaps are listed with a reason string; the
   harness asserts each still fails. Fixing one without removing its entry
   breaks the build ("XPASS"), which keeps the ledger honest.
3. **Trait skips (ShEx only)** — the mechanism to skip whole spec features by
   their manifest trait tags, counted exactly. The trait-skip list is
   **empty**: imports and semantic actions are now fully validated, so nothing
   is skipped.
4. **Monotone budget (ratchet)** — `scripts/conformance-baseline.json` records,
   per suite, the exact allowed count of ledgered gaps (the XFail/Skip column).
   The conformance gate (`scripts/conformance-matrix.py`) asserts each suite's
   live count **equals** its budget: a larger count (a regressed or
   newly-ledgered gap) fails RED, and a smaller count (a fixed gap) also fails
   RED until the budget is lowered to lock the gain in. The budget is
   authoritative and **may only ever be edited downward** — so a *fixed* gap
   legitimately requires a downward budget edit (the "shrink is also RED"
   behavior is by design, not a defect), and a raise must be justified in
   review. This is what makes "the skip list only shrinks" a mechanical
   guarantee rather than a convention.

The ledgers themselves (each entry = one node id + a concrete, self-describing
reason):

- `bindings/python/tests/xfail_ledger.toml` governs the first-party
  `purrdf.compat` differential against genuine RDFLib.
- `bindings/python/tests/rdflib_suite/xfail_ledger.toml` governs the drop-in
  gate that runs RDFLib's own vendored tests against the shadow package.
  Both suites treat an XPASS as a failure. The vendored runner also refuses
  ledger keys that match no collected test.
- The Rust harnesses embed their ledgers in-code (e.g. the SHACL `w3c_conformance`
  xfail table, the SPARQL `purrdf-sparql-conformance` `xfail` module, the codec
  allowlist) and assert each entry still fails.

## Known gaps

These are **tracked, never silent** — each is a ledgered xfail/skip, an open
issue, or a construct refused or pinned **by design**, with the evidence that
pins it named alongside it: a corpus case for a construct the engine refuses,
a unit test for a divergence no pattern could assert without asserting the
wrong answer. The third kind exists because not every gap can be a ledger
entry: a construct the engine rejects outright never reaches a suite to be
xfailed, and a divergence the engine answers *differently* has no pattern
whose acceptance could assert it without asserting the wrong answer. Either
way the matrix stays honest:

- **SPARQL 1.1 / 1.2 eval** — the full W3C SPARQL 1.1 **query + update**
  evaluation suites plus the SPARQL 1.2 / RDF-1.2 suite are vendored verbatim
  (`crates/sparql-conformance/suite/`, pinned commit `426c7df`) and every
  non-pass is a typed strict-xfail in `crates/sparql-conformance/src/xfail.rs`.
  The value-mismatch / property-path / update-semantics / cast / function /
  reifier surfaces all pass: XSD casts,
  numeric/string functions, property paths, UPDATE semantics, `CONSTRUCT WHERE`,
  grouping, EXISTS-over-GRAPH-var, and the SPARQL 1.2 triple-term / reifier /
  annotation surface (including graph-scoped reifiers). **All 7 W3C
  `service` federation cases pass** (via the lateral SERVICE seam), and so do
  all 47 cases of the verbatim `aggregates` group. The SPARQL evaluation corpus
  has **0 ledgered xfails**. The
  vendored fixtures spell a computed number inconsistently within one group
  (`"1050"` beside `"2.5E0"` for `xsd:double`, `"2.0"` beside `"2"` for an
  integer-valued `xsd:decimal`), so the results comparer reads two numeric
  literals of the SAME datatype by value, as Jena's does: the datatype must
  still match exactly, every other literal compares as an exact term, and NaN
  matches NaN, as result-set equivalence is term identity. Every
  entailment-regime case passes natively (see below).
- **Entailment** — the native `purrdf-entail` crate carries four reasoners: the
  RDF / RDFS / OWL-RL / D forward-materialization chase, which runs the regime's
  declared DL-clause program through `purrdf-datalog`'s semi-naive evaluator; the
  bare-`RDF` axiomatic predicate-typing rule; an open-world **OWL-Direct**
  Description-Logic reasoner (a SHOIQ(D) tableau answering instance/subsumption
  queries via classification + realization + query-directed materialization); and
  a **RIF-Core** rule engine. **All 70 W3C SPARQL entailment-regime cases pass**
  with zero ledgered residuals — RDF/RDFS/OWL-RL, OWL-Direct(DL), RIF-rule, and
  RDF-axiomatic.

  Two bounds remain, and both are reported rather than hidden:

  1. **Four of the 18 RDF + RDFS patterns answer a bounded question** — `rdfD1`,
     `rdfD1a`, `rdfs14`, `rdfs14a`. Each concludes about a *fresh* blank node.
     They FIRE: the restricted chase mints a frontier-addressed Skolem witness
     and closes under it, so `implemented(Rdfs)` is 18 of 18. What is bounded is
     the ANSWER — every conclusion mentioning a witness is withheld when the
     closure is materialized back, because a SPARQL entailment regime draws its
     answers from the scoping graph and a minted blank node is not in it. The run
     says so with a `Construct::Surrogate` boundary and a `completeness
     exact-within-boundaries` verdict rather than with a missing rule. `OWL-RL`
     fires all 78
     rules of OWL 2 Profiles §4.3 Tables 4–9, and `D` all five of Table 8; the
     value spaces Table 8 does not cover are reported as a
     `Construct::DatatypeValueSpace` boundary on the run. Every one of these
     numbers is machine-readable through `rules(regime)` / `implemented(regime)`
     and rendered into a drift-guarded document, so it cannot silently rot.
     These are counts of *rules implemented*, not of *entailments reached* —
     see gap 3 for what W3C's entailment tests say.
  2. **The OWL 2 DL row grades a subset of the W3C tests.** The
     tableau checks the satisfiability of each premise in the vendored
     `otest:ConsistencyTest` and `otest:InconsistencyTest` cases.
     Each verdict must agree with the published result.
     `purrdf_sparql_conformance::owl2::LEDGER` is empty. The empty-domain,
     empty bottom-role and finite cyclic class-definition cases run
     through the same tableau semantics as the other cases. Every
     disagreement and every stale ledger entry remains a hard failure.

     The W3C manifest
     (<https://www.w3.org/2009/11/owl-test/all.rdf>, 489 `otest:TestCase`
     nodes) holds **206 `otest:PositiveEntailmentTest` and 23
     `otest:NegativeEntailmentTest`** cases. The DL corpus retains the
     premise alone. The entailment tests in `entailment-suite/w3c-owl2-rl/`
     retain the conclusions needed to grade them.

     The DL corpus grades 262 of the **482** upstream consistency cases.
     The `OWL2-DL-EXCLUDED` line accounts for the other **220**.
     The [dated probe](../crates/sparql-conformance/entailment-suite/w3c-owl2-rl/PROVENANCE.md)
     covers **197** cases. The tableau decided 172 (108 consistent and
     64 inconsistent). The probe withheld 25 answers (20 reasoner refusals
     and 5 parse failures). Of the attempted cases, 0 reached the 40 s
     ceiling. The remaining 23 cases lack an RDF/XML premise and did
     not run. Only the graded cases contribute to the current verdicts.
  3. **OWL 2 RL entailment conformance is a different claim from `78 / 78`,
     and the space between them is now measured.** `78 / 78` is *rule-table
     coverage*: PurRDF implements every rule of OWL 2 Profiles §4.3 Tables 4–9.
     W3C's own OWL 2 RL entailment tests — 27 positive cases W3C places inside
     the RL profile under RDF-Based semantics, plus **all** 23 negative cases —
     are graded separately by the `Entailment (OWL 2 RL, W3C entailment tests)`
     row, through the forward chase.

     **The negative lane is 23 / 23: no unsoundness was found.** The chase never
     derived a triple W3C publishes as *not* entailed. That is a soundness
     result over every negative case, unfiltered by profile.

     **It is 23 agreements of two kinds, and the harness prints which.** Three of
     them — `new-feature-keys-004`, `webont-imports-002` and
     `webont-miscellaneous-301` — are *decided* non-entailments: the premise is
     inside the OWL 2 RL syntax **and** the non-conclusion is an assertional
     graph over named terms, so both halves of Theorem PR1's hypothesis hold and
     the closure's failure to contain it is a proof. The other 20 are
     *admissions*: the closure was computed and does not contain the
     non-conclusion — the soundness observation, in full — with nothing claimed
     beyond it and the missing entitlement named. 5 because the premise is
     outside the RL syntax, 10 because the non-conclusion is not an assertional
     graph over named terms, 5 because a lane recognized a construct of it and
     declined to read it.

     Both kinds agree, and that grading is correct rather than lenient:
     soundness is owed unconditionally, so an admission reports the graded claim
     in full. What the two differ in is *discriminating power* — a reasoner that
     derived nothing at all would score `negative 23 / 23` too, with every one of
     its agreements in an admission bucket and none in `refuted`. So the
     composition is printed on its own scoreboard line and pinned bucket by
     bucket, together with the names of the three refutations (a swap moves no
     count):

     ```text
     OWL2-RL-NEGATIVE: total 23 = refuted 3 + admitted 20 (premise-outside-rl 5, conclusion-outside-rl 10, construct-not-read 5, refutation-budget 0, freeze-budget 0, data-range-containment 0) + unsound 0 + withheld 0
     ```

     Print all three empty admission buckets. A case in `refutation-budget`
     or `freeze-budget` indicates an interrupted run and contributes no
     soundness evidence.

     The positive lane is **27 of 27**, and
     `purrdf_sparql_conformance::owl2_rl::LEDGER` is EMPTY — 0
     `schema-conclusion`, 0 `negative-conclusion`, 0 `construct-outside-rl`, 0
     `imports-unresolved`, and **0 are actionable** (0 `missing-rule`).

     **Which mechanism reached which agreement is printed, not inferred.** An
     empty ledger makes `50 / 50` a subtraction of zero from fifty, which is
     trivially correct and therefore says almost nothing; the split that is not
     trivially true is the harness's second scoreboard line, emitted beside the
     first on every run and pinned by
     `no_case_diverges_from_the_published_verdict`:

     ```text
     OWL2-RL-MECHANISMS: positive 27/27 negative 23/23 (refuted 3, admitted 20) strict-table 12/18 refutation 8/1 freeze 1/2 comprehension 2/2 reflexivity 1/0 data-range 3/0 composite 0/0 withheld 0
     ```

     Each pair is `<positive>/<negative>`; the negative pair carries the two-way
     form of the composition above, so no reader meets `negative 23/23` without
     meeting `refuted 3` beside it. The normative rule table
     (`strict-table`) reaches 12 positives on its own and reports the absence of
     18 of the 23 non-conclusions; the other five reach 15 positives between
     them. `composite` is the seventh mechanism — two or more of the others
     folded over one conclusion — and no vendored case needs it, which is why
     its column reads `0/0` and why the column is printed anyway.

     A **negative** count on one of the five is not an unsoundness and not a
     better score: none of them ever refutes. What a lane's name on a negative
     case reports is that the lane *recognized* a construct of the
     non-conclusion and *admitted* it could not read it, which reaches the
     caller as `undecided` naming the construct instead of as a refutation
     nothing tested. The five are `webont-class-005` (a complement class nested
     in a union operand), `webont-description-logic-902` and `-904` (an
     inclusion between two anonymous class expressions), `webont-i5-5-007` (a
     nested anonymous operand) and `webont-restriction-005` (a membership in an
     anonymous restriction).

     The lanes do not change the rule table. `rules(Regime::OwlRl)` and `implemented(Regime::OwlRl)` are
     the same 78, `extensions(Regime::OwlRl)` is the one `ext-eq-diff-sym`, and
     strict `Materialization::OwlRl` output is unaffected by the lanes.
     `purrdf_entail::entails()` reaches a conclusion seven ways, and five of the
     six are not matching:

     * **refutation** — a negative fact has no head anywhere in Tables 4–9 and
       never will, but seventeen of the seventy-eight rules conclude `false` and
       those seventeen *are* the profile's inconsistency calculus. Assert the
       conclusion's negation into the premise, re-run the same table over a
       premise whose consistency was established first, and the resulting
       inconsistency is the entailment. That is the whole
       `negative-conclusion` class, plus the two `owl:AllDifferent` cases, which
       *are* by OWL 2's own definition the conjunction of their `n(n−1)/2`
       pairwise inequalities;
     * **freeze-and-chase** — a property characteristic abbreviates a
       universally quantified Horn implication, decided by generalisation on
       constants: instantiate its body over constants the premise does not
       mention, re-run the table, and look for the head. `chain2trans1`'s head
       arrives through `prp-spo2`, one of the 78;
     * **comprehension** — a conclusion asserting that a CLASS EXISTS is
       licensed by the RDF-Based semantics' own comprehension conditions,
       subject to a typing side condition on the operands that is established
       against the premise's closure before anything is minted;
     * **reflexivity** — `owl:ReflexiveProperty` is outside the RL syntax and no
       rule states it. A rule that did would range over every resource, so the
       conclusion's own self-loops are instead read off the premise's reflexive
       typings, one lookup per conclusion triple. That is the whole
       `construct-outside-rl` class;
     * **datatype containment** — a property's declared `rdfs:range` datatypes
       intersect, and the intersection may be contained in one the premise never
       mentions. `xsd:byte ⊑ xsd:short` is not something a join over triples can
       discover, so it is decided over the XSD value spaces — three-valued, with
       the negative answer gated on the counterexample range being exactly
       decided, because a `bool` there would read "cannot say" as "not entailed".

     The last entry needed no mechanism at all. `webont-imports-011`'s premise
     `owl:imports` a support ontology the upstream manifest does not inline, so
     the vendored premise was not the whole premise and no reasoner could have
     reached the conclusion. That document is now vendored beside the cases, from
     W3C's own URL with its date and digest recorded, and supplied to the service
     as caller-owned configuration — the library still fetches nothing.

     None of the five adds a rule. `rules(Regime::OwlRl)` and
     `implemented(Regime::OwlRl)` are still exactly the same 78,
     `extensions(Regime::OwlRl)` is still the one `ext-eq-diff-sym`, and strict
     `Materialization::OwlRl` output is unchanged — so this moved the row
     34 → 50 without moving any inventory. Each arrives with its own
     `EntailmentWarrant` arm and its own checker, and every one of those
     checkers re-decides the claim without running a reasoner.

     The report has an `extension` line for one conclusion outside the tables. `a owl:differentFrom b` entails
     `b owl:differentFrom a` — sound, and shaped exactly like `prp-symp`, yet
     not among the 78 rules because Table 4's `owl:differentFrom` rules only
     ever conclude `false`. PurRDF states it as `ext-eq-diff-sym`, in a rule
     family declared to be OUTSIDE every specification table:
     `extensions(Regime::OwlRl)` names it, `rules()` and `implemented()` are
     still exactly the same 78 and name none of it, and every rendered report
     carries `extension ext-eq-diff-sym` so a caller that must act only on
     normative conclusions can tell. Both facts are still true at once, which is
     why the scoreboard reports rule-table coverage and entailment conformance
     as separate rows.
- **SHACL** — the harness discovers **129** `sht:Validate` entries and passes
  **129 / 129** as approved, with **0 ledgered xfails**: **120** from the W3C `core/` and `sparql/` suites,
  graded under the dated `shacl-rec-2017-07-20` profile (the Recommendation they test, and the law the
  published 2017 report names), plus **9** under `vectors/shacl/af/`, graded under the compatibility law. Of those 9, **6 are vendored** from pySHACL's
  DASH tests and **3 are first-party** cases authored for PurRDF against W3C
  "SHACL 1.2 Node Expressions", which the DASH corpus predates — there is
  **no W3C SHACL-AF conformance suite**, so no vendored suite grades that surface
  and none is claimed to. Both kinds are written in the same `sht:Validate`
  manifest format and are discovered and gated by
  `crates/shapes/tests/w3c_conformance.rs`; `vectors/shacl/af/README.md` says
  which files are which. `sparql/component/validator-001` passes by name, in
  this suite and in the SHACL 1.2 suite, with no import supplied: its
  `owl:imports <http://datashapes.org/dash>` sits on a node that is neither the
  document's own IRI nor an `owl:Ontology` (nor names one as its
  `owl:versionIRI`), so under OWL 2's mapping to RDF (§3.1.2) and SHACL 1.2 Core
  the triple is data, not an import, and the harness loads the case with an
  empty import table. `sparql/component/nodeValidator-001.ttl`, a vendored
  file no upstream manifest includes, carries an `sht:proposed` (not approved)
  entry; `w3c_shacl_proposed_unincluded_files` grades it with the same grader
  and reports it as **proposed, graded** (1 / 1), never among the approved
  passes. `sh:expression`, custom SPARQL constraint components,
  pre-binding semantics, and user-defined `sh:SPARQLFunction` calls are
  implemented and exercised; `sh:SPARQLTargetType` is implemented.
  **SHACL Rules** (`sh:rule` — both `sh:TripleRule` and
  `sh:SPARQLRule`, with `sh:condition`, `sh:layer`, `sh:order`, `sh:runOnce`
  and `sh:deactivated`) run as SHACL 1.2 Inference Rules specifies, on the
  `purrdf-datalog` rules engine that also runs SPARQL 1.2 RL, and the
  derivation is materialized as a new dataset (`base ⊎ derived`), leaving the
  input graph untouched. They are gated by a vendored pySHACL DASH rules corpus plus
  first-party fixtures under `vectors/shacl/af/rules/`, discovered by
  `crates/shapes/tests/rules_conformance.rs`, with the derived graph compared to
  the expected inferred graph by graph isomorphism.

  **Schema-import bidirectionality sign-off.** JSON Schema draft 2020-12 and
  LinkML 1.11 have native readers. Pydantic v2, TypeScript 7.0, and GraphQL
  September 2025 reverse only intact PurRDF-emitted packages because arbitrary
  source in those languages has no unique JSON acceptance relation. All five
  share caller-owned namespace/datatype configuration, deterministic lowering,
  fixed resource limits, and closed reverse-loss profiles. Supported emitted
  SHACL schemas recompile byte-exactly; accepted carrier-only or
  non-representable semantics are located and ledgered, never silently skipped.

  **SHACL-AF completeness sign-off.** Every SHACL-AF component is now
  implemented, with nothing remaining out of scope: SPARQL-based constraints and
  constraint components, user-defined functions (`sh:SPARQLFunction`), custom
  target types (`sh:SPARQLTargetType`), node expressions (including
  cartesian-product function-call argument evaluation), expression constraints
  (`sh:ExpressionConstraintComponent`), and SHACL Rules (`sh:TripleRule` /
  `sh:SPARQLRule`, AND rule sets).

- **SHACL 1.2** — the harness discovers all **815** entries of the vendored W3C
  `shacl12-test-suite`. The approved and Rules lanes grade **801** entries and **801 / 801**
  pass with an empty expected-failure ledger. The 815 are 287
  `sht:Validate`, 276 `sht:EvalNodeExpr` (output compared term for term, or a typed evaluation
  failure as declared), 43 `sht:Infer` (inferred graph compared by graph
  isomorphism) and 209 SPARQL 1.2 RL tests.
  The SHACL EARL covers the 592 approved entries reached from the SHACL root.
  The 13 proposed validation cases run and report separately, outside EARL and
  the approved scoreboard.
  The SHACL suite snapshot is `b59a977a336fd7e99a1312318923fc2ceaca7ba8`, graded under the
  explicit `shacl-ed-2026-11-26` law. It evaluates shape conditions, uses
  the current node-expression syntax and same-value semantics, and exposes
  the original named base graph to inference rules. It retains caller-scope
  list arguments and executes shared run-once rules once per focus node.
  Earlier profiles and compatibility defaults retain their own behavior.
  Node-expression evaluation failures are graded as declared;
  setup, processor and declaration failures cannot satisfy those expectations.
  The independent SPARQL Rules root at `4cd46986` selects `Draft::September2026`
  for the frozen grammar. It is outside the SHACL EARL. Native `srl_language`
  tests exercise the December default over quad and triple storage. Every negative Rules
  test must fail at the stage its type names. Discovery refuses unknown test
  types, unreached manifests, unlisted test nodes and duplicate identifiers.
  For the separate December replay, check out `w3c/data-shapes` at the
  [Rules suite revision](../PROVENANCE.md#sparql-rules) and run
  `cargo run --locked -p purrdf-shapes --example rules_manifest -- /path/to/data-shapes/shacl12-test-suite/tests`.
  The replay verifies all 538 files under `sparql-rl` by hashing the sorted
  SHA-256 listing of their relative paths and contents. It checks 394 entries
  across six sections with the same stage and
  inference graph comparisons as the frozen suite.
  A rule set is a
  SHACL instance of `sh:RuleSet` and nothing else: an IRI typed `sh:RuleSet`, whether it is
  declared by `sh:entailment`, by `RuleOptions::with_rule_set` or by `sh:includesRuleSet`.
  An untyped subject of `sh:hasRule` or `sh:includesRuleSet` is not a rule set (SHACL does
  no RDFS inference from their `rdfs:domain`), and an `sh:includesRuleSet` value that is
  not a declared rule set is refused when the shapes graph loads, not when the rules run.
  A shapes graph that declares `sh:RulesEntailment` or a rule set as `sh:entailment`
  answers `validate_change` with the whole graph and the reason `rules entailment`, since
  a derivation can create or retract a triple anywhere. One vendored file
  that no upstream manifest includes (`inference-rules/rdfs/rdfs1.ttl`) is
  graded exactly as written by a test of its own and reported apart from the
  approved suite, never counted among its passes. `core/property/reifierShape-001` and `-002` are
  graded as approved: §7.8.5's textual definition names both the triple term
  and the reifier `t`, and PurRDF follows the approved tests' reading, the value
  node as `sh:value`. In six node-expression entries the approved result spells a
  computed `xsd:decimal` as `"4.0"`, `"3.0"`, `"42.0"` and `"00"`. The specifications leave
  the lexical form of a computed literal to the processor, so PurRDF computes a decimal
  with a point and a fractional digit (`4.0`), and `SECONDS` as the seconds part
  of the lexical form of its argument, exactly as written (`00`, and `05.500` for
  `05.500`); all six are graded term for term
  against the approved result. The SPARQL 1.1 `seconds-01` test expects `"1"`, `"2"`,
  `"0"`, `"3"` for the fields `01`, `02`, `00`, `03` and is graded by value, so no
  spelling of `SECONDS` satisfies both suites term for term. A rule whose head
  templates a triple term containing a variable is a run-once rule (SPARQL 1.2
  RL, "Elements of the Abstract Syntax"), so the stratification tests whose head feeds its own body through
  such a template (`stratification-bad-06` and `-07`) are refused as
  unstratifiable. SPARQL 1.2 RL grammar
  rule [2] is implemented as written. Beside the suite,
  `crates/shapes/tests/vocabulary_import_invariance.rs` proves that merging the
  W3C SHACL 1.2 vocabularies into a shapes graph changes no report of three
  corpora, `crates/shapes/tests/spec_linker.rs` pins the gap between what the
  vocabularies declare and what the engine implements at zero, and
  `crates/shapes/tests/shacl_shacl_differential.rs` holds the parser's
  refusals to the verdicts of the specification's own `shacl-shacl.ttl`.
- **Compatibility XSD/XPath regex back-references.** The unselected
  `purrdf_core::xsd_regex::compile` translation uses
  `purrdf_regex::Regex` and refuses backreferences, naming the exact
  spelling. Explicit dated native programs execute backreferences under both
  selected laws. The compatibility refusal remains pinned by
  `crates/rdf-core/corpus/xsd-regex/rejected-constructs.cases` (four cases,
  including a multi-digit reference, which must be named whole rather than
  read as a reference plus a literal digit).
- **Compatibility XSD/XPath multiline anchors at a trailing newline.** XPath F&O 3.1
  §5.6.2 excludes the position after a final LF for both `^` and `$` under
  `m`. `purrdf-regex` includes it: on `"a\n"`, `^` matches positions `[0, 2]`
  instead of `[0]`, and `$` matches `[1, 2]` instead of `[1]`. The shared
  validator's unit test pins these existing engine behaviors. The dated native
  matcher and ECMA-262 emitter implement the XPath rules.
- **Compatibility XSD/XPath case variants under `i`.** XPath F&O 3.1 §5.6.2 defines case
  variants using equal full lower-case strings or equal full upper-case
  strings. `purrdf-regex` uses Unicode simple case folding. For example, both
  `i` and dotless `ı` uppercase to `I`, but the Rust validator's `^i$` under
  `i` rejects `ı`. The validator also folds `\p{Lu}` under `i`, which XPath
  leaves unaffected. Unit tests pin these existing validator differences. The
  dated native matcher uses generated full case variants. The ECMA-262 emitter
  implements the XPath rule: it writes each normal
  character's and character range's case variants into the pattern and leaves
  every escape unaffected.

### SHACL pattern emission

The JSON Schema and OpenAPI emitters translate `sh:pattern` and `sh:flags`
through `purrdf_core::xsd_regex::to_ecma_262`. The target is Unicode ECMA-262:
`RegExp(source, "u")`, following JSON Schema 2020-12 Core §6.4. Consumers must
use Unicode processing and must not add other flags. A bare schema string does
not prevent its validator from enabling Unicode mode.

The shared XSD scanner recognizes the source once. Normalized character sets
expand XML-name escapes, Unicode categories and blocks, and subtraction into
explicit scalar ranges. Wildcards and anchors retain XPath's meaning; `s`,
`m`, `x`, and `q` are incorporated into the emitted source. Under `q`, `s`,
`m`, and `x` have no effect, as XPath specifies. Every flag combination
containing `i` is written into the source as XPath case variants, since simple
case folding does not implement them. Unknown flags refuse. The emitter enforces the exact
multiline anchor rules, including the final newline exclusion; the separately
documented Rust-validator differences above remain specific to that validator. Source and output limits are hard errors.

`json_schema::compile`, `compile_with_value_vocab`, and `compile_schema` all
return `Result`. A pattern that cannot be translated returns
`SchemaCompileError::Pattern`; no schema with a weaker or unusable pattern is
returned. The obsolete pattern pass-through loss codes are no longer emitted
or declared. The native `pattern_emission` integration test executes production
JSON Schema patterns in Node's Unicode ECMAScript engine, with independent
acceptance cases and the exact multiline-anchor position rule. Node is a test
tool only; the runtime remains pure Rust and builds for wasm.

Pydantic emission checks the accepted language of its pattern grammar before
installing any runtime field constraint. Explicit scalar ranges, literals,
groups, and quantifiers shared by Unicode ECMA-262 and `purrdf-regex` are admitted.
Engine-specific escapes, shorthand classes, wildcard differences,
and unsupported assertions cause a typed `PydanticError`, including inside
nested schema positions. Compilation success alone is not semantic evidence.
The reverse schema importer uses the same proven grammar and translates
explicit Unicode escapes into XSD scalar ranges. Unsupported input returns
`SchemaImportError` instead of copying a foreign pattern into `sh:pattern`.

### Dated native XPath programs

`purrdf_core::xsd_regex::xpath` executes an explicitly selected
[XPath F&O 2.0 Second Edition (2010-12-14)](https://www.w3.org/TR/2010/REC-xpath-functions-20101214/#regex-syntax)
or [XPath F&O 3.1 (2017-03-21)](https://www.w3.org/TR/2017/REC-xpath-functions-31-20170321/#regex-syntax)
law. Both support backreferences, ordered captures and replacement; only the
3.1 law admits non-capturing groups and `q`. The native parser, matcher and
replacement modules carry dated grammar/matching vectors, invalid neighbors,
independent finite-language enumeration and resource-bound tests. Host-native
tests exercise the selected law through SPARQL, SHACL and ShEx. These are
first-party vectors, separate from the unchanged 292-case compatibility corpus.

The native program checks finite source, compiler, program-storage, matching
and output bounds. Resource and allocation refusal remains operational through
negation, alternate branches, cached programs and partial results. Successful
program reuse rechecks current source/storage admission, and matching receives
current finite limits. Replacement implements `FORX0003` for a pattern that
matches the empty string and `FORX0004` for malformed replacement text; the
empty-match check also preserves operational refusal. Unicode categories,
blocks and the non-transitive full-case-variant relation use generated Unicode
data. JSON Schema's ECMA-262 engine and its existing limits remain unchanged.

Both Recommendations define their syntax and semantics as those of XML Schema
Part 2 Second Edition with additions, so both laws recognize that edition's
block table (`\p{IsGreek}`, `\p{IsPrivateUse}`,
`\p{IsCombiningMarksforSymbols}` and the rest) beside the Unicode 17 block
names. A name in both with a different extent (`Specials`, `HangulSyllables`,
`CJKUnifiedIdeographsExtensionA`, `ArabicPresentationForms-B`) keeps the
edition's dated range under 2.0 and the Unicode 17 range under 3.1. A block
name in neither is invalid syntax (`FORX0002`): F&O 3.1 §5.6.1.5 requires
that, and the 2.0 law, whose base edition leaves the case undefined, applies
the same rule. For the same reason `\i` and `\c` are that edition's classes
under both laws: `Letter | '_' | ':'` and `NameChar` of XML 1.0 Second
Edition, so characters only later XML editions admit, such as U+0D7A and
U+10000, are outside them. The `x` flag removes whitespace outside character class
expressions under both laws; F&O 2.0 §7.6.1.1 and 3.1 §5.6.2 state the same
rule.

The core API and each host's README document the explicit selection doors.
Unselected entry points retain the compatibility behavior below. General
grammar, matching and host semantics run in native Rust; WASM compilation and
its target-sensitive obligations stay separate.

### XSD/XPath regex: the recognizer boundary and the liberal edges

Unselected `sh:pattern`, SPARQL `REGEX`/`REPLACE` and ShEx `PATTERN` compile
through the shared compatibility compiler (`purrdf_core::xsd_regex::compile`).
Two of its decisions move in
opposite directions and are recorded here because downstream consumers copy
`sh:pattern` text into other dialects and need both in view.

**What is now rejected — the recognizer.** The compiler recognizes the XML
Schema Part 2 Appendix G / XPath F&O 3.1 §5.6 grammar; it is not a pass-through
to `purrdf-regex`. A construct outside that grammar is a **named error**,
never silently accepted with engine-specific semantics. This is a deliberate
narrowing: before it, `(?i)` applied Rust's flag, `(?x)` smuggled
`ignore_whitespace` into the pattern body, `(?<name>…)` became a named capture,
and `\A`/`\z`/`\x41`/`\u{41}`/`\a`/`\f`/`\v` compiled as the Rust dialect's
constructs. The families refused by name:

* **Group constructs** — every `(?…` spelling other than the non-capturing
  group `(?:`: inline flags (`(?i)`, `(?x)`, `(?s)`, `(?m)`, `(?U)`, `(?u)`,
  `(?-…)`), lookaround (`(?=)`, `(?!)`, `(?<=)`, `(?<!)`), named groups
  (`(?<name>…)`, `(?P<name>…)`) and comments (`(?#…)`).
* **Non-grammar escapes** — `\b`/`\B`, `\0`, and every escape outside Appendix
  G's closed `SingleCharEsc` enumeration and the multi-character escapes
  (`\A`, `\z`, `\Z`, `\x41`, `\u{41}`, `\a`, `\f`, `\v`, `\e`, `\Q`, `\k<…>`,
  `\G`, `\h`, `\N`, `\R`, `\X`, and a bare `\p`/`\P`).
* **Class-interior Rust-isms** — a nested `[` that is not the operand of a
  `-[` subtraction, a leading `]` in a class, an unescaped `[`/`]` where the
  grammar has no production, and any content after a subtraction operand has
  closed (`charGroup ::= (posCharGroup | negCharGroup) ('-' charClassExpr)?`
  puts the subtraction last, so only the enclosing `]` may follow it).
  `&` and `~` are ordinary class members. The translator escapes them where
  `purrdf-regex` would interpret them as set operators.
* **Unicode scripts and other property keys** — `\p{…}` admits only Appendix
  G's closed general-category list and `Is`-prefixed Unicode block names; a
  script name (`Greek`), a `key=value`/`key:value` property key, and a
  `purrdf-regex` pseudo-property are refused, naming the construct.

**The liberal edges that remain.**

* `\$` is accepted and is **correct**: XPath F&O 3.1 §5.6.1 extends the XSD
  grammar, adding `^` and `$` as metacharacters and `\^`/`\$` to
  `SingleCharEsc`, and F&O is the governing dialect via SHACL §4.5.3 → SPARQL
  1.1 §17.4.3.14 → `fn:matches`.
* `\&` and `\~` are accepted although they are strictly **neither**
  `SingleCharEsc` **nor** `charClassEsc` in Appendix G. This is a deliberate
  liberal edge: each is emitted as an escape for its own literal character, so
  the acceptance is harmless, and refusing it would reject a
  defensively-escaped pattern. The first-party corpus pins `[a\&b]`/`[\~]`, and
  the vendored ShExTest corpus pins `\$` as its literal-dollar spelling. It is
  recorded as a decision, not an accident.
* Compatibility `fn:replace` does not implement F&O §5.6.2 `err:FORX0003`
  (the pattern matches a zero-length string); `err:FORX0004` (a malformed
  replacement string) is implemented. Dated native replacement implements both.

**The resource bounds.** Compilation is bounded by three named limits, each a
hard error rather than a truncation or a fallback:

| limit | value | why |
|---|---|---|
| `MAX_SOURCE_BYTES` | 64 KiB | bounds the source before the per-byte scan and before every `\i`/`\c` expands to a ~300-byte bracket class |
| `MAX_TRANSLATED_BYTES` | 1 MiB | checked after translation and before the engine, because translation is where amplification actually happens (a class-splice `\i` amplifies ~111×) |
| `MAX_FOLDED_CLASS_ESCAPES` | 32 | counts *in-class* `\i`/`\I`/`\c`/`\C` escapes under `i` because nested classes require their own fold before set operations |

### SEP-0009 lexical space: PurRDF reads two forms the spec does not

This one is not a gap in the usual sense — nothing here fails, and nothing here
is ledgered. It is a **deliberate divergence in the other direction**, recorded
because a scoreboard reading `658 / 658` would otherwise hide it completely.

SEP-0009 fixes the lexical space of `cdt:List` and `cdt:Map` with a grammar
whose `Element` production admits IRIs, blank nodes, literals and nested
composites. It admits **neither** an RDF 1.2 triple term (`<<( s p o )>>`)
**nor** a directional language-tagged literal (`"x"@en--ltr` / `--rtl`).
PurRDF's reader admits both, as list elements and as map values (never as a map
key — the key production is untouched).

**Why.** This toolkit's whole premise is that RDF 1.2 terms survive every
carrier it offers. Refusing to put a term type the data model defines into a
container the data model also defines is not an admissible outcome here; the
alternative would be a `cdt:List` that silently cannot hold half the term
model. The widened forms are also *only* emitted for values the published
grammar cannot express at all, so nothing PurRDF writes moves from one legal
spelling to another — a document acquires an extended form only when it
contains a term SEP-0009 has no spelling for.

**What it costs.** A conformant SEP-0009 reader handed one of those literals
**will call it ill-formed.** That is the honest statement of the risk, and no
argument in this repository changes it.

**The mitigation, and exactly what it proves.**
`crates/sparql-conformance/tests/cdt_lexical_divergence.rs` tokenizes every
corpus file this workspace ships (4,310 of them, across `vectors/`,
`crates/sparql-conformance/suite/`, `.../corpus/` and `.../entailment-suite/`)
with the production lexers, resolves each file's own prefix bindings, recovers
every `cdt:List`/`cdt:Map` literal (959 of them), and grades each one with
`purrdf_cdt::lexical_space`. Every single one lands inside the published space,
so **no vector anywhere here can distinguish PurRDF's reader from a strict
one.** The counts are pinned as exact equalities, not `>=`, so a recovery that
breaks or a corpus that shrinks turns the test red instead of quietly turning it
vacuous; that includes the count of files the lexer *refuses* (13, every one a
negative-syntax vector), each of which is text-checked for the SEP-0009
namespace rather than skipped. A positive control proves the grader is capable
of answering `PurrdfSuperset`.

**A second, opposite divergence, in the strict direction.** RDF 1.1 Concepts §5
makes an *ill-typed* literal — one whose lexical form is outside its datatype's
lexical space — a perfectly legal RDF term, and PurRDF honours that everywhere
else: `"abc"^^xsd:integer` parses, is stored, and round-trips. A composite
literal is the **one exception**. `"1"^^cdt:List` or `"[_:b, 42"^^cdt:List`
refuses the whole document with `cdt-literal-malformed`, on every codec.

The reason is specific to how embedded blank nodes are found: the label scanner
is lexical, not value-level, so it recovers `_:b` from an ill-formed form just
as readily as from a well-formed one. Admitting such a literal opaquely would
therefore put a half-bound scope in the dataset — the document's own `_:b`
bound to the document scope, the one inside the unparseable literal left raw —
and the canonicalizer and the evaluator's element accessors would then disagree
about which node `_:b` denotes, silently. Refusing the document is the
conservative resolution of that, and it is deliberate rather than incidental.

It is still a real asymmetry, and worth stating plainly rather than leaving for
a user to discover: a single corrupt composite literal makes an otherwise-valid
document unloadable, where a single corrupt `xsd:integer` does not. The
alternative design — admit the literal as ill-typed, and make the embedded-blank
scan value-level so an unparseable form names no blank node at all — is
coherent, costs a parse on every composite literal, and would change what
canonicalization sees. Both readings are defensible; this is the one PurRDF
ships today.

**And exactly what it does not.** Upstream ships no negative-syntax CDT
vector: all 658 entries the vendored SEP-0009 corpus declares are
`mf:QueryEvaluationTest`, so nothing it publishes could observe the divergence
in either direction. The broader claim above is what is established. What no test here does is compare
PurRDF against another SEP-0009 implementation.

### SHACL-AF node expressions: normative surface vs. owned extensions

An `sh:ExpressionConstraintComponent` passes for a value node iff the node
expression evaluates that node to exactly `{ true }` (the `"true"^^xsd:boolean`
value — a *value* check, not effective-boolean-value; a non-boolean result such
as `"5"^^xsd:integer` is a violation).

The node-expression kinds split into two tiers:

- **W3C-normative** (SHACL-AF Working Group Note): focus (`sh:this`), constant
  term, path (`sh:path`), filter-shape (`sh:filterShape` + `sh:nodes`),
  function-call, `sh:union`, `sh:intersection`. Function calls reach XSD
  constructor/cast IRIs, any purrdf-registered custom function (both via the
  `<iri>(…)` call form), user-defined `sh:SPARQLFunction` calls, and the
  XPath/XQuery-functions-namespace
  (`http://www.w3.org/2005/xpath-functions#…`) builtins lowered to their SPARQL
  1.1 keyword (e.g. `fn:string-length` → `STRLEN`, `fn:contains` → `CONTAINS`).
- **SHACL 1.2 Node Expressions kinds in the `sh:` spelling** — `sh:if`/`sh:then`/`sh:else`,
  the aggregations `sh:count`/`sh:distinct`/`sh:min`/`sh:max`/`sh:sum`, the
  paging/ordering wrappers `sh:orderby`/`sh:limit`/`sh:offset`, and `sh:exists`.
  Each is the same kind SHACL 1.2 Node Expressions defines in the `shnex:`
  namespace, evaluated by the same arm with that specification's semantics:
  `sh:if` takes `sh:then` only when its condition is the list `( true )` (no
  effective-boolean-value coercion), `sh:distinct` keeps first occurrences in
  input order, and `sh:orderby` names a per-element sort-**key** node expression
  (evaluated with each element as focus) whose FIRST output node is the key, an
  unbound key sorting first; direction is the separate boolean `sh:desc` flag,
  and descending is the ascending sequence reversed. Every kind declares the
  order-and-multiplicity contract its evaluation clause defines
  (`NodeExpr::sequence_contract`), and `crates/shapes/tests/node_expr_reference.rs`
  holds the evaluator to a clause-by-clause reference interpreter over generated
  expressions.
- **rdflib drop-in residuals** — 7 rdflib-suite + 4 compat-parity strict
  xfails. The vendored tests cover an invalid grouped projection, batch writes
  with relative IRIs, and value equality across `xsd:string`,
  `xsd:normalizedString` and `xsd:token`. The first-party differential covers
  triple terms, Python SPARQL callbacks, `SERVICE` and parsed string identity.

### GTS blob payloads: structure at fold, content on first request

A blob frame that declares its digest folds without decoding its payload: the
reader keeps the wire bytes and decodes them when the bytes or their size are
first requested. At fold it checks the payload's structure against the first
transform that would decode it, and a payload that fails becomes an opaque node
with a `DamagedFrame` diagnostic, as specification section 7.5 requires of an
undecodable payload. The check costs a walk of frame and block headers, never a
decode:

* `zstd` and `zstd-rsyncable`: every frame header is readable, every frame's
  block headers reach a last block inside the payload, a declared content
  checksum is present, and a dictionary id named by a frame header is the id of
  the catalog's dictionary for that transform.
* `gzip`: the payload begins with the gzip magic and is long enough for a header
  and trailer.
* Every other transform has no cheap structural check and stays lazy.

A payload whose structure is sound but whose content is not, such as a corrupt
block body, a wrong checksum or a wrong gzip length, still folds as a blob. The
first request for its bytes or size returns the typed codec failure, never a
panic. A blob without a declared digest is decoded at fold, because its digest
is computed from the decoded bytes, so this limit does not apply to it.

### GTS triple terms that state no triple: one identity per term

Section 7.3 gives each triple term that states no triple a distinct identity.
The scope rule also preserves the identity of each unresolved term.
Following section 7.1, projection creates a separate blank node for each
anonymous term entry. Sharing a node across a scope would merge statements
about different terms.

The projected node is fresh: it lives in a blank-node scope no document label
reaches, so a document blank node with the label `unbound_triple_N` is a
different node. This holds on every projection path, and a term whose `rf`
names a reifier no `reifies` row binds is projected the same way instead of
being refused.

## Comparison caveats

- The SHACL harness compares the result **multiset** on
  `(focusNode, resultPath, value, sourceConstraintComponent, severity,
  sourceShape)`, blank nodes compared as "a blank node"; every
  `sh:resultMessage` an expected result states is compared exactly; every
  nested `sh:detail` an expected result states is compared exactly, as a
  recursive multiset. A result that states no `sh:detail` is not graded on
  details: SHACL 1.2 Core §6.7.2.6 makes them optional ("Depending on the
  capabilities of the SHACL processor").
- ShEx logic-conformance (pass/fail parity) is the reported level, per suite
  convention; result-structure conformance is upstream-experimental.
- One shexTest schemas entry (`start2RefS2`) has a frozen ShExJ that
  contradicts its own ShExC source; the harness pins our (correct) reading
  and documents the divergence.
