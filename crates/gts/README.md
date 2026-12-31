<!--
SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
-->

<p align="center">
  <a href="https://github.com/Blackcat-Informatics/purrdf">
    <img src="https://raw.githubusercontent.com/Blackcat-Informatics/purrdf/main/docs/purrdf-logo.svg" alt="PurRDF logo" width="120" height="120">
  </a>
</p>

# `purrdf-gts` — GTS Graph-Transport Container Engine

[![crates.io](https://img.shields.io/crates/v/purrdf-gts.svg)](https://crates.io/crates/purrdf-gts)
[![docs.rs](https://docs.rs/purrdf-gts/badge.svg)](https://docs.rs/purrdf-gts)
[![License](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0%20OR%20MulanPSL--2.0-blue.svg)](https://github.com/Blackcat-Informatics/purrdf/blob/main/LICENSE-MIT)
[![Repository](https://img.shields.io/badge/repo-Blackcat--Informatics%2Fpurrdf-181717.svg)](https://github.com/Blackcat-Informatics/purrdf)

`purrdf-gts` is the GTS (Graph Transport Substrate) container engine of the
PurRDF toolkit: a single-file, content-addressed, append-only format for
shipping RDF 1.2 graphs — and the binary blobs they reference — between
systems. A GTS file is a CBOR Sequence of segments, each an append-only log of
frames chained by BLAKE3 content id; the reader verifies the chain and folds
the log into a container graph, degrading undecodable frames to opaque nodes
instead of aborting — **the reader is total**.

Use `v2::read_with_limits` for bounded generation detection and graph
reading. `v2::SegmentWriter` writes generation 2 segments to a caller-owned
sink. The `reader` and `writer` modules below provide the generation 1
interfaces.

Use `v2::proof::file` to write or verify a whole-file extension proof from
generation 2 reads. A retained source receipt contains the observed segment
counts and heads and requires clean ordinary links. A present entry uses the
first valid commit covering the original head. This proves identifier
continuity, not payload integrity or trust in a signer.

Generation 2 commit and snapshot signatures use the ML-DSA-65 and Ed25519 composite.
Keep standalone Ed25519 pins for generation 1 in a separate trust policy. Every
generation 2 pin must identify a supported composite, including during a staged cutover.
Default signing methods draw fresh randomness for each signature from the host CSPRNG
configured on its key with `cose::composite::SigningKey::with_randomness`. A key imported
from bytes needs its callback supplied again. A missing or failed source is a signing error.
Pass a mutable
`writer::RandomnessProvider` to a `_with_mode` method for per-call hedging. Select
`v2::CompositeSigning::Deterministic` explicitly when fixed bytes are necessary.

Use `v2::certification::inspect` for an immutable archive, or supply the same inputs to
`Stream::new` and observe successive chunks. Select the archive, purpose, signing policy,
verification time, resource limits and optional checkpoint independently. The CNSA-algorithm
signing policy authenticates the SHA-512 prefix digest using ML-DSA-87. The archival policy
requires ML-DSA-87 and SLH-DSA-SHA2-256s, SHA-512 and SHA3-512 over the exact prefix,
an RFC 3161 timestamp, historical revocation evidence and the preceding carrier’s identity.

The report retains the last accepted head, infrastructure algorithms, digest and signer
checks, and the first fatal diagnostic. With a supplied checkpoint, require
`Report::matches_checkpoint` before accepting the complete candidate or advancing the
stored checkpoint. A torn renewal can retain a verified descendant and report
`Ancestor` while whole-file acceptance fails. A valid suffix starts with a new segment
opener immediately after a carrier commit. A complete non-opener there is invalid.

An authenticated retrospective revocation withdraws the contradicted history for this scan.
Persist that withdrawal and its authenticated evidence in rollback-protected trust storage
alongside the checkpoint. On future scans deny the withdrawn head and histories that rely
on it, including a restored prefix that omits the evidence. Keep this decision until an
independently authorized policy change resolves the withdrawal.
`Stream::into_prefix`, `Prefix::statement` and `Prefix::certify` construct and verify a
complete append. Serialize writers or publish the bytes with an atomic extent-and-head check.

Run the `verify_certification` example with the archive file, an independently trusted
configuration directory and a new private scratch directory. In `policy.json` set
`archive` to the 32-byte hex identity, `purpose`, `mode` to `aligned` or `archival`,
`verification_time` in Unix seconds, and `executable` to the absolute OpenSSL path.
List the allowed dotted OIDs in `infrastructure_algorithms`. Each grant in `ml`, `slh`
and `tsa` names a DER `certificate` and its direct `issuer`. Supply inclusive
`first_sequence` and `last_sequence`, inclusive Unix-time `not_before` and `not_after`,
or both intervals. The aligned policy uses independently supplied DER files in `aligned_crls`.
The archival policy requires `tsa_policy_der_oid` in hexadecimal. The default CRL age
limit is 86,400 seconds. Set `max_crl_age_seconds` to select another bound.
Elapsed CRL age includes UTC leap seconds. The verifier uses the published IERS
insertions in [IANA tzdb 2026f](https://data.iana.org/time-zones/tzdb-2026f/leap-seconds.list).
Continuous UTC takes effect on May 20, 2027 under
[CGPM Resolution 5 (2026)](https://www.bipm.org/en/cgpm-2026/resolution-5).
Only a published insertion can carry second 60.
An optional
`checkpoint` specifies `sequence`, `offset`, `length`, `sha512` and `sha3_512`.
`scan_bytes` bounds the complete input independently of the checkpoint extent.

### Qualifying an archival trust provider

Implement `Evidence` against the deployment’s independent trust configuration.
Return the exact authorized leaf, its direct issuer and the observed infrastructure OIDs
for each successful timestamp and signer check. Check the scope, role, key separation,
grant interval, path, clock and CRL freshness. Validate the TSA signature and time policy
for `timestamp`. In `predecessor`, recheck the two actual signer pins and TSA pin retained
with the preceding generation time using the successor’s authenticated CRLs. A proven
retrospective revocation has priority over inconclusive status for another prior authority.
Return `TrustKind::Invalid` for malformed or contradictory evidence, `Untrusted` for
unsatisfied trust, `Refused` for an unavailable operation or resource limit and `Revoked`
for authenticated retrospective revocation. The portable engine verifies the two detached
signatures and binds each returned certificate to the statement and its canonical CMS envelope.

Qualify a second provider with the same [conformance driver](tests/v2_certification.rs).
Replace the test’s trust constructor and grant adaptation with the provider’s own configuration.
Load role certificates, grant sequences, CRL limits and allowed OIDs from the
[positive manifest](tests/fixtures/v2/P11/manifest.json) independently of the input bytes.
Use the driver’s verification clock of 1798761600 Unix seconds (January 1, 2027 at
00:00 UTC). Apply it to aligned certificate and CRL checks and as the upper bound on
archival generation times. Individual recipes can override that clock.
Check the four carrier files, exact head extents and digests, signer roles, infrastructure
OIDs and fragmented reads. Each archive has a noncurrent source opener.
Keep the verified carrier evidence and reject the complete file. Apply all 40 [shared recipes](tests/fixtures/v2/P11/negative.json)
to their named source, including carrier replacements, byte edits, grant and infrastructure
overrides. Verify the recipe’s SHA-256 before calling the reader. Compare the status, retained
head and checkpoint relationship with the recorded values. The two recorded checkpoint successes also
fail whole-file acceptance because of the source opener. For the independent digest and
signature edits, check the affected component separately from the surviving component.

The generation 2 reader reports false canonical term and row order
declarations at their frame offsets and retains the decoded content.
It reports chunk declarations with no reference in their segment, including
individual members of a pack.

Use `v2::secure::observe_whole` or `v2::secure::SecureStream` for the P7
exact-object decision. Supply the required signer identifiers, acceptable
signature algorithms, verification keys and deployment trust. Pass the
segment or recipient keys needed to open sealed content. At a declared end, call
`SecureStream::observe(true)` after feeding the final bytes, then call `judge`
on the returned same-session observation and native read result. The whole-input
entry point returns the same pair directly. Supply the expected checkpoint issued
by the external authority. Pass `None` to judge the object consumed by the reader, or supply
separate candidate bytes to verify their length and digest against that
observation. Both access modes require a readable registry 3 opener in
every segment. An earlier opener fails integrity even if the signature
and checkpoint match. The result retains all six dimensions and their
ordered findings. The checkpoint covers nested files as blobs. It grants
no acceptance of their contents. Use a whole read to check each member
before relying on a Bundle. Forward access cannot establish that claim.

Every generation 2 writer declares registry 3, including a resync opener
after a torn tail. The opener contributes to every subsequent frame
identifier, commit and signature. Only files with registry 3 in every
segment qualify as current output. The diagnostic reader preserves the
original fields and findings. Use `RdfGraph::require_current_registry`
to check all observed registry declarations, including those in nested
Bundle files. Complete RDF projection, snapshot projection, co-signing,
orphan closure and compaction require registry 3 throughout. A bound
member with unavailable bytes prevents this check from succeeding.
Co-signing performs the P6 boundary walk first. For a Bundle it also
requires a complete view of the outer file and every nested member,
including ordinary files with sealed content. The default calls use the default read limits
without opening keys. Use `append_cosigned_commit_with_inputs` to supply
read limits, signature inputs and authorized opening keys for this check.
Orphan closure uses the supplied keys and shares its read budget
across the Bundle before labelling the closing segment. Certification
checks the openers in the certified byte stream. Check nested files
independently before using their contents.
Compacting a single segment checks the original file before writing.
Bundle authoring also checks the members when the source declares no
profile. The PF-bundle framing findings remain independent.
`read_core_with_dispatch` and `forward::Stream::core_with_dispatch`
read either generation without checking generation 2 profiles. A
declared Bundle needs a profile-enabled read
to establish the registry of its members. Use `read_with_file_outcome`
for that check even when the core read reports no nested files.
`read_state` describes the selected run alone.
Use `snapshot_projection` to check the source before replay and labelling.
For a historical canonical claim the reader compares registry 1 and 2
headers against the registry 1 construction. A registry 2 claim differs
at the header. The storage check uses the original opener and frame
chain, so storage can verify even when the header differs. Neither
comparison grants authority to write a segment.
A sparse answer describes only the requested range and cannot validate a file.
Before publishing a canonical file, ensure that both the active and
recovery validators accept registry 3. Keep the original bytes and trust
evidence until the replacement passes validation. Verify its own root
and any signatures and checkpoint required by the acceptance policy.

`v2::write_indexed_rdf_segment` writes a committed RDF segment in arrival
order with a closing index, parity, item offsets, and a locator. It labels
the fold under a caller-supplied capacity before writing the opener.

Use `v2::select_source_index` for a single binding, statement, suppression,
adjacency, dictionary or typed value lookup. For repeated probes across
families, open one `v2::SourceIndexRead` with `prepare` or
`prepare_forward`. Choose entries from `indexes` and call `select_index`
with the same audience. Only an entry of the requested family at the
specified segment and position can narrow a scan. Python exposes
`select_gts_source_index` and JavaScript exposes `selectGtsSourceIndex`.
Build term operands in one `GtsSourceTerms` arena. Use `binding-term`
in Python or `bindingTerm` in JavaScript for a literal or triple term.
A missing handle requires a scan and preserves the read findings. An index that contradicts the covered records also
requires a scan and reports finding 18 with reason 105. A valid signature
cannot repair the omission.

An order plan prioritizes occurrences. A restrict plan can exclude
occurrences only for the selected family, test, interval and authenticated
audience in the same immutable image. Scan uncovered intervals and
check residuals. Dictionary hits identify definitions. Verify row use
and visibility before returning a match or count.

Use `StatementMatches::restrictions` to inspect the signed postings
that narrowed a statement scan. Each entry identifies its interval,
test, signer and number of candidate locations. Zero locations rule
out the test only in that interval. In an indexed attachment read,
an adjacency entry can narrow an annotation test when all covered
clear annotations share one graph. Check sealed rows independently.

Use `v2::SegmentWriter::new_live` for the live stream profile. The writer
emits parity after each item that completes a full span and commits after
200 ordinary frames unless the caller commits sooner. Use
`v2::write_live_indexed_rdf_segment` to close an RDF stream with an index
and final parity. Declaring the stream profile when compacting does not
change the canonical frame order or insert additional commits.

Use `v2::append_container_export` to add one container archive export to
an empty byte vector or to a readable generation 2 archive. Supply the
export and observation fold, the export term handle, and any inline or
external blob declarations. The writer derives the previous export from
the stored history and returns both the commit named by the export and the
closing commit. Blob transport media text is independent of the archive
vocabulary's typed media octets. If validation rejects the append, the
destination bytes remain unchanged.

To list an archive, enable labelling on the whole read, obtain its
`OrderedContent`, and call `container_listing()`. Use `exports()` for the
export chain, `observations(export)` for each export's observation nodes, and
`contains_objects(observation)` or `managed_predicate_objects(observation)`
for its property values. Resolve the returned term handles in the same
ordered content. When the chain is invalid, the listing orders exports
by their dictionary positions.

Use `v2::forward::Stream` to feed consecutive byte chunks and receive
settled frame and content events. A `ResultCursor` tracks temporary frame
results and summary changes at the current prefix or a declared end.
Both readers check commit cadence and due parity placement when the header
declares the stream profile. The whole reader returns typed
`profile_violations`. In a forward read, retain settled `Event::Profile`
records and apply `PointChange::Profile` separately. When the cursor
withdraws a temporary finding, keep any settled finding at the same
segment, item position and check.
A generation 1 opener selects the legacy graph reader. If a large opener
extends beyond the retained prefix, supply the original immutable input to
`first_generation_graph_from` at a declared end or source failure. The
legacy reader receives the bytes through the observed point.
Use `RecipeEntries::replay` within a recipe arrival to write decoded units
in recipe order. Keep earlier verified units in caller-owned storage scoped
to the current segment. The replay also checks matching units within the
same pack. Supply scratch for one unit and accept output only after the
recipe digest and the required frame and commit checks pass.

Use `v2::forward::read_committed_blob` to extract one inline blob from a
single committed generation 2 segment with registry 3. It accepts plain
and GTS-conforming Zstandard payloads and follows same-segment references.
Supply independent scratch storage implementing `Read + Write + Seek + Send`,
a unit-index cap, frame and stream capacities, and a buffer for one unit.
Direct chunk and blob targets share spool space with verified recipe units.
Other eligible targets remain in memory within the decoded byte limit. Each recipe for the requested name consumes its declared length
from the rebuild budget. A successful return confirms those recipes,
the blob digest and the final commit. Forward parity checks follow P7.
A span ending within an item larger than `stored_bytes_per_frame` receives
the first two stages of the parity check. Keep destination bytes staged
until that return. The heap used for a streamed blob is bounded by the supplied
capacities. When framing arbitrary CBOR, the reader also tracks one count
per open indefinite-length container. Conforming GTS writers use definite lengths.

Use `v2::read_range` to fetch the rows of one graph or units of one digest
through a segment's closing index. Supply the file length, segment end, read
capacity, and a callback for exact byte ranges from an immutable source.
The answer verifies the fetched frames locally. Use a whole read to
establish whether the index omitted matching content, or when you need the
file's chain, committed content, or authentication.

A holder that keeps its own index beside a segment records frame positions as
it writes. Call `SegmentWriter::recording_positions` and drain
`take_frame_positions` after each append: each `FramePosition` carries the
frame's byte offset, length and type, equal to what a whole read assigns.
Later, `v2::forward::read_frame_at` reads the one frame at an offset from a
seekable source and verifies its own digests, at a cost that follows the frame
and not the segment. Pack, chunk and blob frames need no dictionary state;
terms and row frames go through `read_frame_at_with` and a
`v2::forward::FrameDictionary` that the caller fills by reading the segment's
terms frames in order. The read does not establish the frame's chain position,
commit coverage or any segment-level finding; use a whole read for those.

To find the segments of a large file whose frame positions were not
recorded, `v2::forward::walk_structure` walks a seekable source from frame
heads and identifiers alone and seeks over payloads. It lists each segment and
frame, including a segment an append writer opens with a resync opener,
verifies the identifier chain from the opener and each commit's count and
root, and reports a torn tail as `WalkEnd::InsideItem`. It does not verify
payload bytes, and the opener states no segment length, so a segment ends at
the next opener or the end of the input. Read the one segment you need fully
afterwards when payload integrity matters.

Use [working state](STATE.md) for an explicit generation 2 field edit.
`v2::state::Release` checks the immutable release and the field layout.
The host supplies fenced storage, a trusted head and any private epoch key.
Keep the working segment terminal. Export a verified image and manifest
to a separate immutable file before appending observations.

Use `v2::snapshot::SnapshotWriter` to append native layout blocks and publish a
catalog to a non-seekable sink. The caller supplies the immutable source's
current length and certified offers with their first eligible source positions.
Publication groups up to 16 consecutive keys per catalog page within the
writer's decoded frame limit. It checks the entire catalog and closing extent
before emitting pages. A sink error can leave a partial append. Keep the previous
immutable extent and pin addressable until the new publication is complete and
durable.
Use `append_derivation` or `append_checkpoint` to issue a complete signed
assertion segment that can also be distributed independently.
Use `SegmentWriter::add_snapshot_assertion` for a checkpoint or
certified derivation within an ordinary segment. The signature binds
the actual opener and the frame identifier binds the current predecessor.
An embedded assertion follows the segment's ordinary lineage and commit
cadence. Commit the range before claiming inclusion. Moving an assertion
to a different opener or predecessor requires a new signature.

For `check_freshness`, obtain the current release from an independent
channel that prevents rollback. Supply the actual opener for each
checkpoint. Only valid registry 3 checkpoints with the appropriate
grant can confirm or contradict that release. Resolve any unsupported
carrier that could change the selection before relying on
`Freshness::Current`. Inspect individual records with `AuthorityFrame::verify`.

`SnapshotReader::open` checks the publication at an immutable extent's end.
`BootstrapRead::Exact` fetches the locator and then its bounded segment.
`BootstrapRead::Prefetch` can fetch both in one logical suffix of up to 429
bytes. A declared P4 object charges the actual carrier or external ranges
required to serve it. Exact fallback retains any reads already charged.
`SnapshotReader::select` opens the default manifest directly or follows
catalog pages for a named state, dataset or manifest. Supply a trusted
publication pin to authenticate the inventory. Derivation and freshness each
require their own evidence. A missing range or exhausted budget returns an error.

For a private inline publication, use `RecipientVisibility::admit` on a
complete source read with the principal's own keys. Supply the history,
state, projection, audience and authorization generations independently.
Use `may_disclose_to` with every output key holder and every contributing
source grant, including the grants for hidden suppressions.

Bind `RecipientSession` to a confidential bootstrap, authenticated
registry 3 opener, immutable transport pin and delegated signer. Supply
the current grant to each `read_inline` call. Pass `None` on revocation
and discard the session when access changes. Keep request traces, errors
and results within the authorized audience. The reader checks a revision
one inline manifest without a descriptor catalog against the reconstructed
source and the signed derivation. Verify the complete file and outer
commitment separately before making either claim.

Use `SnapshotSelection::lookup_descriptor` for one kind and revision.
It returns a located claim. Use `DescriptorRef::read_payload` for the root
and `DescriptorBlock::read_child` for up to two nested references. Check
the grammar, policy codes and coverage of each supported descriptor before
using its data. For required discovery call `required_descriptors` with
the query class and `DescriptorLimits`. Bound the number of retained
required primaries and returned matches separately. The first traversal
verifies the full catalog and returns the matches and a certificate
for the manifest and catalog pins. Reuse it
for a class prefix or a certified clear bit. A withheld page or exhausted
budget leaves discovery incomplete. A failed request identifies the
deciding page. A capacity refusal during local certification identifies
the root. Core scans read no descriptor pages.
A catalog certificate verifies the routing and projection of required
entries. Before pruning, verify the payload and its refinement law under
the exact binding or authenticate an attestation of that law. Use
`DescriptorScope::covers` to check the scope of the attestation.

Use `SnapshotSelection::judge_descriptors` with the native answer for
the same query. Core-only mode reads no descriptors. Accelerator mode
skips required entries. Required mode discovers deciding entries for
the selected class and preserves missing evidence. The reader checks
the root payload pin. Supply the grammar and coverage checks for the
query through the inspection callback. A certified exclusion can prove
absence across the entire extent. A verified core match proves
existence even on a partial scan. A descriptor witness alone cannot.
The count includes the first verified row beyond the output limit in
its lower bound, even when discovery is incomplete. Keep that bound
separate from any certified interval. Contradictory evidence fails the
decision. The findings distinguish a withheld payload from a refusal
under the caller's limits.

A whole generation-two read records each verified catalog and its immutable
prefix length in `RdfGraph::snapshot_publications`. An incremental read emits
`forward::Event::SnapshotPublication` for the verified prefix when its closing
item arrives. Further items can invalidate the locator at a later extent. The native
metadata frames advance the ordinary P1 chain and P5 ranges. The RDF fold
retains the source data and its independently named earlier state. A misplaced
or false locator produces a storage finding. The registry coverage diagnostic
identifies segment registries above version 3.

The direct callback supplies exact immutable byte ranges. For a P4 blob,
`DeclaredSnapshot` takes its certified declaration and a resolver for the
first eligible unit occurrences. External storage also requires a caller-bound
location and immutable extent. A partial recipe read verifies its overlapping
units. For a partial external or recipe read, verify the native role, digest
and path against the caller's pin. All sources share the request, physical byte
and decoded byte allowances. `SnapshotBounds::range_output` bounds the logical
bytes assembled for one range across physical units. The per-frame encoded limit covers each closing root and commit, each
located native frame, and each enclosing P4 frame. Each requested role-2 block consumes one
additional block allowance. Read the actual counters through
`SnapshotReader::traffic`.

Use `HttpSnapshot::reader` for a static resource with an independently
known length and strong HTTP entity tag. Pass a host callback that sends
one conditional GET per `HttpRangeRequest` and returns an `HttpRangeResponse`
after bounded header parsing. Keep offsets as unsigned 64-bit integers.
Disable redirects, retries, decompression and body prefetch. Record each
range, validator, status and body transfer, including failed attempts.
The reader admits the requested bytes before calling the host. It
requires HTTP 206, the pinned tag, one exact Content-Range and the
matching Content-Length before reading any body. Use a fixed-length
single-range response without content or transfer coding. The host enforces HTTP
message framing. A changed validator or HTTP 412 fails identity.
HTTP 404 and 503 withhold the requested range. Withholding a required
leaf leaves the scan incomplete. Authenticate the publication pin,
manifest and derivation independently of the HTTP validator.

Use `HttpObject::new(bytes, audience)` to serve one immutable export.
A blank audience denies all requests. The authorization callback receives
the bound audience. Bind a distinct URL and authorization policy to each
audience and version. Supply bounded,
parsed GET or HEAD fields as `HttpRead`. Check the URL, audience and
current grants in the authorization callback on every request, including
HEAD. Apply that check before exposing any other metadata or redirects.
Set the body limit for each request. A stale If-Range selects the full
body and still obeys that limit. Send the reply without content coding.
Keep private responses out of shared caches. Withdraw the URL when its
grant expires. Never expose byte ranges of a mixed working archive.

For a static public export, place the standalone bytes under an immutable
name such as `/public/release-a/graph.gts`. Restrict the document root to
public exports. Disable content coding and directory listings. Send
`Content-Type: application/vnd.blackcat.gts+cbor-seq`, `Accept-Ranges: bytes`
and a strong ETag on successful reads. Share the URL, length, tag, source
selector, publication pin and grant through the trusted release channel.
A reader can check the tail locator with a conditional request.

```http
GET /public/release-a/graph.gts HTTP/1.1
Host: example.org
Range: bytes=1800-1810
If-Match: "release-a"
Accept-Encoding: identity
```

For a 1,811-byte object with this tag, expect status 206, the same ETag,
`Content-Range: bytes 1800-1810/1811` and `Content-Length: 11`.
Publish updates at new URLs. A client holding the old URL must read
the pinned version or encounter a withdrawal. Give a
[Rete export](../../docs/RETE_INTERCHANGE.md) its own URL and validator.

Use `HttpSnapshot::bind` to supply a member range input under the budget
of a shard scan. Bind the authorized extent and strong tag together.

Run `cargo run --locked -p purrdf-validate --example gts_snapshot_http` in a
source checkout to publish the registry 3 fixture and query a loopback
host from fresh processes. The embedded case appends the same publication
to its entirely public source. The registry 3 fixture shares the public
layout and deciding leaf with the supplier example. Its source state,
catalog and publication pins belong to the local fixture. The supplier
source opens under registry 1 and cannot certify this projection.
The publisher reconstructs the layout and signs a detached derivation
with a public test key. Never trust this key outside the fixture.
Each child receives the public key and
proof independently of HTTP. It requests the locator, close, catalog,
manifest and one SPOG leaf over HTTP. It checks the proof against the
expected selection and an explicit grant before reading the leaf.
The output pairs physical intervals with expected pins. It distinguishes
an exact match, verified absence, an unavailable deciding leaf, revoked
access and changed validators. The rank scan uses a historical selector
and makes no freshness claim. It needs no local snapshot or RDF source.
For the match, absence and unavailable cases, the child also opens
the public set under a strict RDF receipt pinned by the publishing
process. The reader needs no local source or member. Only HTTP supplies
the member dictionary and index for SPARQL ASK. The child
checks the query transcript against the requested ranges and requires an undecided ASK when the leaf is unavailable.

Append `-- export <new-directory>` to generate both fixtures for a
browser or Python client. The top level holds the standalone fixture.
The `embedded` directory has its own set and receipt bound to the
prefixed member. For each case, publish `member.gts` on a static range
host. Use the printed publication pin, length and quoted validator.
Supply `set.gts`, `receipt.bin` and `approval.json` as bytes to
`GtsShardSet.reopen` with the read limits. Transfer the approval and
printed values independently of the range host. Use core mode with
`PREFIX e: <https://example.org/> ASK { e:z e:p e:a }` for the positive
case and replace `e:a` with `e:p` for the negative case. Withhold bytes
255 through 344 for the standalone member or 641 through 730 for the
embedded member on the negative case to observe the incomplete result.

Use `SnapshotWriter::write_native_layout` with a named P10 bytewise
`SnapshotProjection` to write deterministic dictionary ranks, a named graph
inventory and sorted quad indexes. Supply the returned manifest location to the
publication writer. Page size, fanout and additional orders are writer choices.
The writer sorts the projected rows in memory. While emitting each sorted family
it retains one group of child addresses per directory height.
On a selected `NativeManifest`, `reconstruct` checks every
advertised family against the source. Supply the resulting derivation evidence
or an authorized certification to `check_derivation`. With the accepted binding,
`dictionary` resolves terms in either direction and enumerates named graphs,
including empty ones. For a quad pattern, `preferred_order` chooses an index
and `scan` returns the matching ranks and their completeness evidence.

Closing an indexed segment establishes neither a public projection nor a
shard member. To publish a closed segment, select the authorized commit
with `snapshot_projection`, then call `SnapshotWriter::write_native_layout`
and `publish`. Retain the publication pin, manifest, source state and
immutable extent. Reopen the member with `SnapshotReader::open` and
`select`. A private source needs independent authorization before any
public projection can be disclosed.

Use `SnapshotWriter::write_shard_set` to publish independently pinned members
in global rank intervals. The inventory writer retains one pending page per height
besides the member inputs and source indexes. `NativeShardSet::reconstruct` checks their source
projections, partition boundaries and blank mappings against the selected set.
The certified set exposes its global `dictionary` and `scan`. Missing deciding
members or blocks leave an incomplete result with its verified rows. A point scan
translates bound global terms through the deciding dictionary pages. Returned
rows need additional translations only for free slots. A forward blank map
orders pairs by local position. A form 3 map also indexes global positions.
Certification checks every inverse pair against the complete forward tree.
A bound blank, including one inside a triple term, uses the inverse when
present. Its absence excludes only that member. A missing deciding page
leaves the interval incomplete. Without an inverse, proving absence can
require every forward page.

Open the published set with `NativeShardSet::open` and call `inventory`
for the pattern. Its `ShardInventory` carries the selected `ShardMember`
records and any missing intervals. For SPARQL, pass the reconstructed
set proof to the RDF adapter's `StrictShardProjection::certify`.

To reuse a completed public P10 section 9 reconstruction, authenticate
the complete `CertifiedShardSet::receipt_prefix` and any application
payload with a trusted `SegmentedReceiptAuthority`. The 170-byte
PurRDF prefix begins with ASCII `PURRDFGS`, version byte 1 and the
projection byte (1 visible, 2 whole). Five 32-byte identifiers follow
in history, publication, state, dataset and manifest order.
`CertifiedShardSet::reopen` checks the prefix against the selected set
and returns the authenticated application payload. The authority must
attest the full reconstruction, including all member orders, graph
inventory, routing and blank mappings. A single member endorsement
cannot establish that result. This record lives outside the GTS file.

A PF-rollset catalogue describes files and their ordering bounds.
Use `v2::roll_set::CatalogueWriter::append_sealed` to derive each entry
from a closed unit. The whole reader checks the catalogue's member
records, ordinals, predecessors, declared digests and ordering datatype.
Use `read_catalogue` to obtain the checked entries. Supply member files
to `Catalogue::reconcile` to compare their actual identities with the
chosen bindings and check adjacent order.
Missing and inconclusive members remain distinct. A roll-set entry
alone supplies no P10 routing or query coverage.

Use `snapshot::native::compound::evaluate` to combine verified public
scans. Bind each pattern to an accepted layout or a certified shard set.
Answer each request with the matching native scan in the requested
graph, using the same transport limits throughout. Both layouts rank the
same projection in semantic term order. Use global shard ranks only.
The evaluator checks the binding before requesting the next scan and
checks the returned manifest before using a row.

An independent join reads its right side once. When both sides bind
a shared variable in ascending rank order, the join pairs equal runs.
It tests the remaining variables for each candidate and preserves the
input order and proof of each pair. Otherwise it tests the full product.
Use `candidate_pairs` to inspect the cumulative charge against `Limits::pairs`.
A bind join or existence
filter substitutes each outer solution into the inner pattern. Within
that step, equal substitutions in the same graph share a consultation.
Every outer mapping retains its own multiplicity and the index of the
shared evidence. Inspect `undecided` for mappings whose inner scan
could neither supply a witness nor establish absence. These mappings
survive later steps until a complete empty operand decides the join.
A missing range can leave a positive witness intact. Use `ask` for that
proof and `count` to distinguish a lower bound from an exact count.
Proof indices refer to the primitive answers in `scans`. Keep the
request and its certified selection alongside each answer for replay.

Both shard writers can emit form 3 for a split blank map, independently
of paged descriptor requests. P10 section 9 assigns that form to layout
revision 2. Verify that every reader can reconstruct the new set before
switching the publication pin. Keep the corresponding reader and member
pins available for as long as the publication is served. A reader that
lacks form 3 cannot use the forward root of such a member.

Use `write_native_with_pages` or `write_shard_set_with_pages` to include
one or more `PageRequest` values. A catalog holds at most one instance
of each family. The requests select label prefixes, token postings,
graph and predicate statistics, distinct subject and object domains,
ordered values or directed reachability. Select a graph and predicate
in the global dictionary for the last four families. Supply a complete
public projection to `SnapshotSelection::certify_pages`. The reader checks
every fence, parameter and row before issuing `CertifiedPages`. Check
the returned scope against the selection and public audience code 1 at use time.
Establish core derivation and freshness separately.

Pass the authenticated root to `CertifiedPages::scan` inside
`judge_descriptors`. A token or label prefix can span several leaves.
A domain miss excludes a bound term only for its exact role and scope.
Keep all residuals in a range and recheck the comparison before sorting
or slicing. Use the unfiltered records when the comparison promotes values.
Statistics guide planning only. `positive_path_candidate` checks the
component graph for one positive-length step or path. Verify candidates
against the source edges and handle zero-length alternatives separately.
A missing deciding page leaves a required invocation incomplete.
In accelerator mode the core scan can still decide the answer. Its
remaining budget reflects all attempted page requests, including
withheld pages. A fresh core-only query needs its own grant.

Use `v2::compact` to write canonical form 1 from a whole-file fold. It
preserves hidden content and blob declarations, reports typed refusals
before writing, and returns the source read's coverage alongside the outcome.
It uses PurRDF's native zstd encoder for stored payloads.
Use `v2::compact_segment` to compact a selected segment's own fold from
the same read, with segment-local references and blank-node scope.

The whole reader checks the Files profile against the visible file fold.
Use `OrderedContent::files_entries` to list entries by their exact path
components, with permissions and records in profile order. To author a Files
archive, pass the typed RDF, references and new blob bytes to
`v2::append_files_segment`. Removal needs term suppressions for the old entry
and its records, plus a replacement or retirement for each affected hard
link. A rejected append leaves the original bytes intact. Pass
`Some(Profile::Files)` to `v2::compact` to validate and write the Files profile
in canonical form.

For extraction, call `v2::extraction::Archive::read` and then `plan`
before opening a destination. Every generation 2 segment must use
registry 3. The plan requires a complete visible Files tree, all eleven
checks and verified bytes for each regular file. Choose exact UTF-8 or
reversible hexadecimal names for the entire tree. Supply any additional
reserved names up front. Only exact mapping admits explicitly enabled
symbolic links to confined, existing targets. The plan refuses special
objects, ownership changes, set-ID bits, extended attributes, archive
records and symbolic link metadata. An empty permission set means mode
zero. An implicit root uses mode 0700. Missing times use the Unix epoch.

`Plan::entries` keeps the path correspondence. `Plan::operations` orders
creation and metadata updates. `TreeDigest` defines the canonical encoding
for the expected tree and an independent walk of the host tree. A match
establishes construction fidelity. Decide authentication, currency and
deployment authority separately.

`v2::publication::publish` requires independent authority over the original
destination. It checks both trees before and after the atomic exchange.
A failed verification permits one reversal only after a fresh check of
both exchanged identities. A proved restoration is a refusal. On
`Indeterminate`, keep both names, handles, journal and observations.
Withhold dependent effects. Use `Replacement::recover` with independent
authority for the intended orientation. Accepting the new tree also
requires the replacement grant. Keep the displaced tree until explicit
commit. The [Linux adapter](../cli/FILES.md)
provides handle-relative construction and recovery.

The whole reader checks Bundle declarations in the visible default graph.
Nested files share the outer read's total allowances and are read once, by
depth and then by encoded blob name. Use `WholeFileRead::write_nested_results`
for the sidecar. Nested content is not part of the outer fold or its report.
With both generations enabled, a legacy dispatch charges the delimited
opener to the shared item allowance. The delegated legacy read uses its
own per-file limits and returns diagnostics without its fold.
Pass `Some(Profile::Bundle)` to `v2::compact` to write the canonical file
with a Bundle declaration. Compaction checks the declared members in
breadth-first order with one allowance from the source reader. Both
reader and writer count depth from the outer file. Authoring reports
insufficient capacity separately from an invalid file.

Call `v2::RdfGraph::label_content` on the original read result to obtain the
canonical lines, placements, statistics, and content digest of the file fold.
Labelling takes a caller-supplied work limit and size and weight capacities.
Held rows, bindings, and suppression entries leave the digest absent.
Call `v2::RdfGraph::label_read` for each segment's own digest and its closing
index comparisons as well as the file result. Labelling charges the same
weight budget for the segments in file order, then for the file fold.
Set `v2::ReadLimits::labelling` to collect this report during a whole read
with `v2::read_with_limits`. Retrieve it through `v2::RdfGraph::read_labelling`.
An item-limit refusal retains the observed segments without forming or
charging their folds. Its file labelling and segment digests are absent.
For a claimed canonical form, the segment report compares ordinary
frames and item placement against the canonical construction. It checks
the stored labels as a renaming of its own fold, compares the eligible
index digest, and reports the first difference.

Call `SignatureInputs::with_marks` for a whole read or call
`forward::Stream::honour_marks` before feeding bytes to apply hostile
marks. A scope mark limits its frames and the labelling of its own fold
and the file. A placed byte target limits file labelling and the own
folds whose frames overlap the range. It leaves frame checks unchanged.
Forward reads apply scope limits to payloads and formed terms. Sparse
access ignores marks. The default is to ignore them on every access.

The portable reader reports `EncoderNotHeld` when the storage comparison
would otherwise run. A host with the exact
[P7 reference encoder](https://github.com/Blackcat-Informatics/gmeow-gts/blob/main/docs/v2/P7.md#44-the-reference-encoder-and-the-bytes-claim)
can call `RdfGraph::check_reference_storage` on the original labelled
read. The host supplies the encoder for each eligible decoded payload.
The comparison covers the segment's own frames, parity, offsets and
locator. A storage difference leaves the fold and findings unchanged.
An encoder error leaves every segment result unchanged.

Use `v2::read_profile_with_dispatch` to select a single generation 2
profile while retaining first generation dispatch. The reader reports
other declared profiles as unchecked.

The crate owns the wire-format machinery:

- **`reader`** — chain-verified reading and deterministic folding of GTS bytes
  into the container graph model (quads, reifiers, annotations, blobs).
- **`writer`** — frame authoring and byte-deterministic single-segment
  snapshots (`Writer::deterministic`), with optional per-frame COSE signing,
  and streaming output to a caller's sink (`StreamWriter`): the same bytes one
  frame at a time, resumable from a stored previous-frame id.
- **`model`** — the folded transport-graph rows and fold diagnostics.
- **`verify`, `cose`, `openpgp`, `policy`** — integrity, signature, and
  trust-policy checks; encryption and signing use pure-Rust crypto, so the
  whole engine stays wasm-friendly.
- **`files`, `tar`, `stream`** — content/file transport helpers and streaming
  state.
- **`mldsa65`** — native pure-message ML-DSA-65 (FIPS 204), with seed key
  expansion, validated expanded-key import, deterministic signing, explicit
  caller-supplied hedged randomness and strict signature verification. The
  primitive's independent NIST fixtures are separate from the GTS wire corpus.
- **`mlkem1024`** — native ML-KEM-1024 (FIPS 203), with deterministic expansion
  of a caller-owned 64-byte `(d, z)` seed, explicit 32-byte encapsulation
  randomness, exact FIPS key/ciphertext encodings and implicit rejection.
  Private keys and shared secrets clear their owned storage on drop. Matrix
  sampling depends on public data; secret arithmetic uses fixed schedules.

### Exact tar source inventory

`tar::inventory::read` reads supplied **uncompressed** archive bytes with explicit
`Limits` and a caller's `purrdf_lex::allocation::Admission`. It returns a complete
immutable inventory or an original typed refusal. It performs no transport
detection, decompression, extraction or GTS serialization.

```rust
use purrdf_gts::tar::inventory::{self, Inventory, Limits};
use purrdf_lex::allocation::Resident;

fn checked_archive(uncompressed: &[u8]) -> Result<Inventory<'_>, inventory::Error> {
    let limits = Limits {
        source_bytes: 64 * 1024 * 1024,
        entries: 4096,
        metadata_bytes: 8 * 1024 * 1024,
        storage_bytes: 64 * 1024 * 1024,
        work: 64 * 1024 * 1024,
    };
    inventory::read(uncompressed, limits, &mut Resident)
}
```

`Name` keeps a USTAR prefix and name in separate original ranges; their effective
separator is one `/`. GNU long names/links and local/global PAX overrides retain
their exact originating bytes. Paths are neither normalized nor decoded lossily.
`Field::bytes` exposes original bytes, and `Field::utf8` reports its native cause
at the original range. Payloads borrow the original input. `records` includes
all physical GNU/PAX extension headers, and each member exposes its selected PAX
properties, including core keywords, rather than discarding them.

PAX size controls body boundaries before the next header is located. Global
values persist; local values belong to the next real member. Empty overrides
remove the applicable value. Both pending GNU fields are consumed by that member
even when PAX overrides them. Malformed selected numeric values, unsupported
record kinds or sparse framing, incomplete headers/bodies/padding, unfinished
extensions and missing end markers refuse. Two zero end blocks and only zero
trailing padding are required. Unknown ordinary PAX properties remain visible
as original metadata.
Keyword state uses admitted native ordered tables; selected properties are
merged in key order. Distinct ordinary keywords do not cause repeated full-table
scans in either import profile.

Limits admit source bytes, every physical nonzero header, extension body bytes,
owned metadata/record storage and logical scan/comparison/storage work. They do
not claim a universal allocator peak or include a caller's subsequent processing.
The strict path retains invalid path bytes until explicit UTF-8 conversion; it
never substitutes a legacy parser after refusal.
Failed inventory construction drops its partial owners before requesting a
refund of their original admission. A caller that refuses the refund retains
the reservation; the original parsing or resource error remains authoritative.

Buffered and seekable GTS import use the same framing and metadata core. Their
existing v4 options and output projection remain distinct from the evidence API:
legacy imports stop at the first zero header or header EOF, ignore partial next
headers and unused pending metadata, and skip padding without checking it.
They still refuse truncated member payloads. The strict inventory requires its
complete end markers and zero padding. Legacy seekable import requires no
end-relative seek.
Legacy paths retain replacement decoding and `./`/trailing-separator trimming.
The legacy timestamp projection keeps unsigned whole seconds, floors positive
fractions, and uses the original header timestamp for a valid negative PAX value
or a whole-second value outside `u64`.
The core validates the complete signed decimal spelling first; malformed values
never select header fallback. The inventory retains the exact selected timestamp
property without claiming that this GTS projection preserves its full precision.

For ML-KEM, construct `mlkem1024::DecapsulationKey::from_seed(&seed)`, obtain its
checked public key with `encapsulation_key()?`, then call
`public.encapsulate(&m)` to obtain `(ciphertext, shared_secret)`. The recipient
calls `private.decapsulate(&ciphertext)`. The caller supplies cryptographic
entropy and clears its own seeds, randomizers and exported private bytes.
The primitive adds no transport envelope or hybrid-recipient policy.

The P8 sealing primitives live in `v2::sealing`. A recipient derives
its X-Wing key pair with `RecipientSecretKey::from_seed`. Publish the
encapsulation key and keep the 32-byte seed private. Use
`RecipientPublicKey::try_from` on a byte slice to reject a length
other than 1216 before checking the key. The sender calls
`RecipientPublicKey::wrap` with the segment opener, independently assigned
segment key identifier, uniform segment key and fresh encapsulation randomness.
The recipient recovers the key with `RecipientSecretKey::unwrap_key` using
the same opener and key identifier.

`SegmentKey::seal_frame` takes a typed inner record, its segment address and a
callback that atomically reserves the next global use of the key. The callback
returns the zero-based use number. Reserve each use across all holders and files.
For every file sealed under one key, assign a distinct key context from a name
or counter the writer maintains independently of file content. Within a file,
segments that reuse both the key and the opener digest also need distinct contexts.
`SegmentKey::open_frame` takes the verified outer address, full commitment and
ciphertext. It authenticates the ciphertext, verifies the full commitment, then
checks the inner grammar, padding, type-specific fields and payload in that order
before calling the consumer. The enclosing reader supplies the decoded-byte
budget and enforces the failed-opening allowance across the read.

`v2::RecipientWriter` writes a registry 3 segment. Register an `Audience`
with its key and wrap recipients, write public RDF with `add_public_rdf` and
seal inventory rows with `add_private_rdf`. Each audience declaration appears
at its first use. Write public rows before private dictionary entries when
keyless readers need those rows. Independent audiences can use separate
segments so their dictionaries start at zero. `add_signed_commit` covers the
preceding history with the supplied signers.

`PrivatePack::from_payload` checks a P4 pack's directory, recipes, unit
digests and body lengths. Pass the checked packs to `add_private_packs` in
ordinal order. Submit every complete run in one call; do not split a run across
calls. A later batch under the same key starts only when its first pack would
exceed the preceding run's member limit. The writer cuts runs by the number of
chunk and blob members and places a sealed member index after each run's last pack.

Construct `SealingInputs` from direct segment keys, recipient seeds or both.
Pass the inputs to `v2::read_with_inputs` or `forward::Stream::with_inputs`
alongside the signature inputs. A keyless read still checks ciphertext, links,
commit roots and signatures. `read_state` returns a fold only for a commit
whose run the reader could verify and fold. The public fold and visibility
report show which history a keyless reader can use.

The forward reader checks private member-index placement with fixed storage
per segment key. The whole reader also compares an index's entries with its
covered packs and reports missing run indexes when it opened every seal under
that key.

Both this engine and its sibling implementations are gated against the same
frozen, language-neutral conformance vectors, byte-exact.

## Specification and conformance

The GTS wire format is governed in
[`gmeow-gts`](https://github.com/Blackcat-Informatics/gmeow-gts); PurRDF holds
no copy of it. The authoritative documents are:

- [`docs/GTS-SPEC.md`](https://github.com/Blackcat-Informatics/gmeow-gts/blob/main/docs/GTS-SPEC.md),
  the specification (document version 1.0-rc1, wire-format major version 1);
- [`docs/GTS-CONFORMANCE.md`](https://github.com/Blackcat-Informatics/gmeow-gts/blob/main/docs/GTS-CONFORMANCE.md),
  the conformance tiers, vector subsets and claim format;
- [`docs/GTS-THIRD-PARTY-IMPLEMENTER-GUIDE.md`](https://github.com/Blackcat-Informatics/gmeow-gts/blob/main/docs/GTS-THIRD-PARTY-IMPLEMENTER-GUIDE.md),
  the implementer guide.

`purrdf-gts` implements wire-format major version 1. The corpus carried in
`vectors/` is a subset of the current `gmeow-gts` corpus and lacks vectors
that the 1.0-rc1 corpus adds, so a result against the 1.0-rc1 corpus is not
recorded. The recorded result is against the carried corpus: all 39 frozen
vectors fold byte-exactly into their shipped `<id>.expected.json`, with no
ledgered divergence. The result is in the
GTS transport rows of
[`docs/CONFORMANCE.md`](https://github.com/Blackcat-Informatics/purrdf/blob/main/docs/CONFORMANCE.md),
produced by `crates/rdf/tests/gts_corpus_expected_fold.rs` and reported by
`make conformance`.

`cose::composite` supports the ML-DSA-65 + Ed25519 pairing pinned to
`draft-ietf-lamps-pq-composite-sigs-19` and
`draft-ietf-jose-pq-composite-sigs-04`. It uses the draft's requested COSE
algorithm `-58`, a provisional identifier whose final registration can change.
Both signature components are mandatory under one detached Sign1. The existing
Ed25519 contract retains its exact frozen bytes. Composite primary-source
known answers are independent IETF fixtures under `tests/composite/`; shared
cross-engine GTS composite vectors are not published in the captured corpus,
so no composite shared-engine interoperability claim follows from those tests.

Public COSE callers use `sign_id_hedged` with `SigningKeyRef::Composite`, a
dedicated composite key and fresh caller-provided 32-byte cryptographic
randomness for every signature. `sign_id_deterministic` is explicitly the
fixture variant. Component seeds must be fresh, independent and dedicated to
the composite; imports cannot detect reuse outside this crate. Private seed
encoding is ML-DSA seed followed by Ed25519 seed (64 bytes), public encoding
is 1984 bytes and signature encoding 3373 bytes. These portable APIs obtain
no ambient entropy and never silently replace failed signing with an output.

Both detached Sign1 parsers preserve the original protected bytes for
authentication. They require a supported protected algorithm, a null payload
and unambiguous header labels. They reject nested or wrong tags, trailing
items and unsupported critical instructions. The critical list can name
only supported labels present in the protected map. These are `alg` and,
for generic COSE, `kid`. Typed keys and `verify_sig_with_key` require
both composite halves.

For generic COSE, `parse_sign1` accepts an optional opaque byte string as
`kid` and rejects countersignature headers. Supplied-key verification
requires no identifier. The typed APIs distinguish absence from an empty
identifier. String conveniences accept text only.

For first-generation GTS, `parse_sign1_v1` requires a UTF-8 byte string as
`kid` in the unprotected header. It admits registered countersignature
structures as metadata. Their presence conveys no additional authentication.
`verify_v1_signatures` rejects malformed headers before key lookup. A sound
header with an unsupported algorithm or an unavailable key reports
`unverified` with its identifier.

### A note on `vectors/manifest*.json`'s `generated_by` field

The four vector manifests at the corpus root (`vectors/manifest.json`,
`manifest.core.json`, `manifest.profiles.json`, `manifest.transforms.json`)
each carry `"generated_by": "scripts/check_vector_manifest.py --write"`. No
such script exists in this repository, and `git log` over the manifests shows
no commit ever added one — the field names a generator that was never built
here. It is not corrected in place: the upstream vectors in `vectors/` are
governed by [`gmeow-gts`](https://github.com/Blackcat-Informatics/gmeow-gts) and
carried into this repository verbatim (ten files, five vectors, are this
project's own generated files), so they are hand-edited by nobody, in either
direction — not regenerated to "fix" the field, and not resynced from
upstream to match it. `scripts/check-corpus-frozen.py` byte-freezes the upstream
vectors at the top of this root (`vectors-flat.sha256`) but not the
manifests. The manifests are maintained by hand upstream and carried here
with the differences from upstream that `PROVENANCE.md` lists; the only
guarantee this repository makes over them is the review-time rule that nothing under `vectors/` is hand-edited
locally (AGENTS.md), not a machine-verified freeze gate.

## Usage

```sh
cargo add purrdf-gts
```

```rust
use purrdf_gts::reader;

// Fold GTS bytes into the container graph model, verifying the BLAKE3 chain.
let graph = reader::read(&bytes, /* allow_segments */ true, /* expected_head */ None);

// The fold is total: quads, reifiers, annotations, and blobs are all rows,
// and anything undecodable is preserved as an opaque node plus a diagnostic.
println!("{} quads, {} blobs", graph.quads.len(), graph.blobs.len());
```

RDF text formats and the `RdfDataset` import/export path deliberately live one
layer up: use the umbrella [`purrdf`](https://crates.io/crates/purrdf) crate
(its `gts` module combines this engine with the RDF-level adapter) for
RDF-facing GTS work.

## Part of PurRDF

This crate is one member of the [PurRDF](https://github.com/Blackcat-Informatics/purrdf)
workspace — an RDF 1.2 toolkit with native codecs, SPARQL, SHACL, ShEx,
entailment, and the GTS graph transport, carried into Python, WebAssembly, and
C (the GTS container itself reaches Python and C, not the wasm package). Most applications should depend on the umbrella
[`purrdf`](https://crates.io/crates/purrdf) crate; depend on `purrdf-gts`
directly only when you want the container engine alone.

There are deliberately no Cargo feature flags anywhere in the workspace. MSRV
follows the workspace `rust-version` (currently 1.101, stable toolchain only).

## License

Licensed under any one of the following, at your option:

- [MIT license](https://github.com/Blackcat-Informatics/purrdf/blob/main/LICENSE-MIT)
- [Apache License, Version 2.0](https://github.com/Blackcat-Informatics/purrdf/blob/main/LICENSE-APACHE)
- [Mulan Permissive Software License, Version 2 (MulanPSL-2.0)](https://github.com/Blackcat-Informatics/purrdf/blob/main/LICENSE-MULAN)
