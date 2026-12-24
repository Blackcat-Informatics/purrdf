<!-- SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca> -->
<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# Native ownership and WASM execution

The exact package case `protocol and rule exceptions expose typed native fields to JavaScript`
in `cloudflare.test.mjs` checks that the protocol exception keeps its status,
name and parameter and that both exception types expose their nested native
fields through `nativeCauseJson`. Run this host case with
`node --test --test-name-pattern` against fresh `make wasm-pkg` output.
Native Rust tests cover the parser and rule checks.

The exact package case `positive world proofs preserve frozen native bytes and retained cause handles`
in `reasoning-positive-host.test.mjs` compares the answer, certificate, positive
proof and independent check report with the frozen native `positive-host.json`
vector. It exercises the retained positive handle, BigInt work counters, canonical
receipts, shared cancellation after the original JavaScript token is freed,
mutating-policy failure consuming the owner and retained native causes and receipts after
the wrappers are freed. Run only this named case with
`node --test --test-name-pattern` against fresh optimized package output.
Native Rust owns positive-update semantics, limits and proof validation.

The exact package case `query errors keep their code and receipt when optional records fail`
in `query.test.mjs` checks both the synchronous wasm-bindgen exception
and the JSPI rejection. A host refusal to parse either optional record
preserves the other record, the original code and the execution receipt.
The asynchronous rejection also retains the job evidence.

The exact package case `reasoning errors retain native handles across direct and query exports`
in `reasoning-host-error.test.mjs` checks actual JavaScript exception prototypes,
native-cause JSON properties and retained wasm-bindgen cause handles across direct,
synchronous query and asynchronous query exports. Handles remain readable after
the engine and dataset are freed. Run only this named case with
`node --test --test-name-pattern`; native Rust owns request grammar and reasoning
semantics.

The exact package case `an unusable base IRI exposes the native IRI error's fields`
in `codec-native-cause.test.mjs` checks that a refused base IRI crosses the
wasm-bindgen parse boundary with a native cause whose code begins with `iri` and
whose fields are present, and that a usable base parses the same document. Run only this named case with
`node --test --test-name-pattern` against the built package. Native Rust owns IRI
resolution; this selection verifies the host interface's error transport.

The exact packaged case `literal_component_native_error_transport` in
`roundtrip.test.mjs` exercises the checked and directional factory exports'
wasm-bindgen exception transport: unchanged plain `Error.message`, native code
and fields, and an independently retained cause after the throwing call ends.
Run only this named case with `node --test --test-name-pattern`. Native Rust
owns language grammar, component shape and their refusal/valid-neighbor cases.

The exact package case `document operation exports preserve byte transport and native error ownership`
in `document-expansion-interface.test.mjs` exercises the shipped expansion,
compaction, flattening and two-document framing exports
and actual wasm-bindgen byte-buffer imports, request-before-source/frame capture,
JSON string return transport and the existing retained native-cause owner.
Run only this named case with `node --test --test-name-pattern` against the built
package. Native Rust owns document semantics, request grammar and limit behavior;
this selection verifies the actual host interface and native error properties.

The exact packaged case `YAML source pair preserves owned bytes and rejects before bridge copy`
in `yaml-source.test.mjs` exercises captured JavaScript typed-array intrinsics,
admission before the host-to-native copy, the result/Dataset ownership transfer,
independent Uint8Array output and native-cause fields on caught host errors.
Shadowed length properties must never run; zero source admission and oversized
profile admission refuse before copying, and the same instance remains usable.
The native cause stays inspectable after the Dataset is freed. Source inspection
establishes copy ordering; this case checks the actual host imports and transport.
Run only this named case with `node --test --test-name-pattern` against the shipped
package. Native Rust owns YAML grammar, reconstruction and resource semantics.

The exact package case `configured YAML input crosses wasm-bindgen with native error records`
in `jsonld-configured.test.mjs` checks the appended text-options argument, the
preserved `rememberEmptyGraphs` slot, and native code/location records on real
JavaScript `Error` objects. Run only that named case for configured input.
Native Rust owns YAML grammar, selection and resource-account correctness.

The exact package case `configured Dataset serialization reuses compiled contexts`
in `jsonld-configured.test.mjs` checks options-string transport and the compiled
context class reference passed through wasm-bindgen to Dataset serialization.
The direct and reusable-context routes must return the same bytes and retain the
selected context. Run only that named case for these host-interface obligations.
Native Rust owns scalar compaction and the serialization policy matrix.

Native Rust owns general semantics, grammar, arithmetic, refusal, ownership and
conformance. A WASM build, 32-bit value, shared test runner, or historical
selection does not justify replaying an ordinary Rust suite on WASM.

WASM execution is restricted to actual platform dispatch/SIMD kernels,
shadow-stack floors, host imports/interfaces, and named frozen native byte or
digest identities. Every selection below has one of those obligations. Use exact
case filters. Never execute a whole mixed target merely because it has a WASM
runner. Keep the other cases in native coverage.

`make wasm` builds the release crates for `wasm32`. `make wasm-pkg-test` checks
the shipped JavaScript/Worker bindings and identity ABI; those are host-interface
checks. Assembly codegen remains the separate seven-configuration `make simd-asm`
claim. None of these substitutes for another.

`npm test` executes the package selections through
`helper-census --wasm-package-hosts`. Its executable inventory is
[`wasm_package.rs`](../crates/helper-census/src/wasm_package.rs): each exact title
must have its concrete obligation in this document. The runner passes anchored
name filters to Node and reads the complete JUnit report through the shared XML
reader. Every requested case must execute once and pass; missing, skipped,
duplicate or failed cases and unexpected executed cases refuse qualification.
Node failures and malformed reports also refuse qualification. Native scalar
and SIMD selections and assembled playground cases retain their own entry points.

The named `smoke:pack` probe installs the actual packed tarball in an independent
project. It checks exported package and Worker imports, relative WASM assets,
JavaScript class construction, native return-field transport, HTTP responses
and SARIF string transport. Native Rust owns canonicalization equivalence,
UPDATE rollback and SHACL conformance.

The package gate also retains these exact host cases. Their RDF fixtures supply
values for the JavaScript interfaces; native Rust owns the underlying query,
matching and validation semantics. The packed SARIF probe requires nonempty runs
and results so an empty JSON envelope cannot satisfy result transport.

| Target / exact case | Concrete host obligation |
| --- | --- |
| `gts-dataset.test.mjs` / `GTS dataset methods authenticate before publishing owned datasets` | The package returns owned GTS bytes, carries framing refusals across wasm-bindgen, and publishes a pinned signed dataset only with matching authentication evidence |
| `gts-summary.test.mjs` / `selectGtsSummaries follows the frozen plans and refuses unreadable input` | The package marshals the flat key tables and test operands across wasm-bindgen, returns the frozen plans with their segment ordinals, and preserves read refusals and inconsistent key columns as JavaScript errors |
| `gts-shards.test.mjs` / `GTS shard inputs admit byte views and return pinned evidence across WASM` | The package checks aggregate byte admission, copies immutable publications, bounds page transfers, checks BigInt workspace, returns exact publication and state pins, distinguishes fuel trips on the file fold and shard set from an incomplete bag after a member release, restores coverage through host ranges and retains the native transcript on callback exceptions |
| `gts-sources.test.mjs` / `GTS source plans preserve full-width coordinates and native read refusals` | The package admits the original byte view before copying, keeps source positions and locations as BigInts, returns frozen signer and index evidence, and preserves the native encoded-input refusal |
| `gts-state.test.mjs` / `GTS state ranges preserve host pins, charges and custody failures` | The package transports registry 3 pins, BigInt offsets and reservation tokens through synchronous callbacks. It returns owned bytes and preserves a thrown primitive and accumulated charges when a custody report fails. |
| `gts-statement-sources.test.mjs` / `GTS statement probes keep nested operands after the Wasm arena wrapper is freed` | The package retains exact operands for signed posting lookup and composed statement selection, preserves unbound probes, and transports visible and whole results with full-width coordinates and counts |
| `gts-substrings.test.mjs` / `GTS substring batches preserve BigInt targets and typed host refusals` | The package carries literal columns and full-width positions through wasm-bindgen and returns owned digest and offset arrays. Request counts, encoded input size and literal transfer size or shape are checked before copying, and native match refusals travel as JavaScript errors |
| `gts-joined-substrings.test.mjs` / `joined GTS substring columns preserve occurrence order across the WASM boundary` | The package checks occurrence rows, stream partitions and signature column shape before copying the target columns. Caller order and repetitions cross wasm-bindgen and return owned BigInt offsets. An aggregate match refusal retains its native diagnostic code |
| `gts-substring-plans.test.mjs` / `GTS substring plans enforce the frozen encoded decision grant through WASM` | The package checks the read item limit before copying request columns, preserves the ordered decision fields at the frozen exact-fit output limit, and throws with a native diagnostic code when the output limit is one byte short |
| `roundtrip.test.mjs` / `DatasetCore.add/delete chain (RDF/JS return-this)` | JavaScript mutation methods return the same dataset wrapper for chaining |
| `roundtrip.test.mjs` / `Term.equals does not consume its argument` | wasm-bindgen comparison borrows the supplied term handle, which remains usable afterward |
| `roundtrip.test.mjs` / `Quad.equals does not consume its argument` | wasm-bindgen comparison preserves the supplied quad handle for access and subsequent dataset insertion |
| `roundtrip.test.mjs` / `datasetToStream → streamToDataset round-trips via the Sink` | The package async iterable carries quad wrappers into the native streaming Sink |
| `cloudflare.test.mjs` / `a request to a bound origin goes through its binding; any other through fetch` | The Worker resolver dispatches through the configured service binding or Fetch implementation |
| `cloudflare.test.mjs` / `a non-2xx answer is a transport failure and its body is cancelled, unread` | A failed Fetch Response cancels its ReadableStream without pulling its body |
| `cloudflare.test.mjs` / `the cache answers a repeated cacheable request, and a different request is a miss` | Cache API Request keys, Response bodies and cache-control headers survive storage and reuse |
| `cloudflare.test.mjs` / `every request form answers` | Fetch GET, direct POST and form POST requests reach the endpoint and return query bodies or empty UPDATE responses |
| `cloudflare.test.mjs` / `each Accept is answered in its format, byte for byte what queryRaw writes` | HTTP content negotiation sets Content-Type and Vary and transports the selected serializer body |
| `cloudflare.test.mjs` / `refusal pair: a body over maxRequestBytes is a 413, by Content-Length, by streaming past it with none, or with a lying smaller one; the valid neighbour answers at exactly the limit` | Fetch body admission checks declared length before reading and enforces the running byte limit while streaming |
| `cloudflare.test.mjs` / `refusal pair: a resolveService that throws is a 500 with a correlation id, never the exception's own words; a healthy resolver is the 200 neighbour and the hook is never called for it` | JavaScript resolver exceptions become sanitized HTTP responses while the original error and matching correlation identity reach the host hook |

The packaged case `isomorphic refusal crosses the wasm boundary as a JavaScript
Error` in `canonicalization-host-error.test.mjs` exercises the wasm-bindgen
`JsError` construction/import and JavaScript exception prototype. It distinguishes
a caught host Error from a WASM trap, transports the finite bound `0` as text
into the error's canonicalization record, and keeps an owned native cause
readable after its dataset wrapper is freed. Its valid neighbour compares the
same 13-node circulant under the unlimited policy and succeeds. Native Rust owns
the underlying labelling-limit refusal semantics. Run only this named package
case for those host obligations.

The packaged case `an unsupported format crosses the wasm boundary as a JavaScript
Error` in `roundtrip.test.mjs` exercises the format resolver's wasm-only
`JsError` construction/import and the JavaScript exception name and message.
It uses an unregistered media type; native Rust owns format classification and
YAML-LD empty-stream semantics. Run only this named case for that host obligation.

The packaged case `a catalog denies an endpoint it does not list, before any host call`
in `async.test.mjs` exercises the network-profile decision across wasm-bindgen and JSPI.
A handler with an explicit `secure-v1` profile but no catalog is refused before
JavaScript runs; profile omission without a catalog preserves the v4 host behavior. The
listed neighbour with a catalog selects secure-v1 and crosses the host boundary once
with its ordered profile headers, credential, User-Agent and timeout. Native
`http_exchange` coverage owns the
fixed and variable `SERVICE`, `LOAD`, and visible-redirect authorization semantics. Run
only this named package case for the WASM host obligation.

The packaged case `wasm_shacl_apply_rules: maxStoredFacts reaches the evaluator
and names the host control` checks BigInt argument transport, a JavaScript Error
and its host-specific control name, and returned string ownership. Its fixture
has three input statements; native Rust owns capacity-scale correctness.

The exact package case `fixed state 64-bit fields cross the host boundary exactly as BigInt`
in `fixed-state.test.mjs` checks the `FixedState` host interface: the largest
unsigned and smallest signed 64-bit values cross wasm-bindgen exactly as
BigInt, lossy BigInt and number host values are refused with their code, and
a refused write leaves the image bytes unchanged. Run only this named case
with `node --test --test-name-pattern` against fresh `make wasm-pkg` output.
Native Rust owns layout validation, masked writes and every refusal.

The exact package case `a refused host value keeps its structured fields in the native cause`
in `fixed-state-native-cause.test.mjs` checks that a refused host integer, field identifier and
wrong-kind read each throw an error whose `nativeCauseJson` carries the native
variant code and its named fields, with the neighbouring valid reads answering
without a cause. The host values reach native Rust only through the JavaScript
boundary, so the case runs against fresh `make wasm-pkg` output with `node --test
--test-name-pattern`. Native Rust owns the declaration refusals and every other
field of the same error.

## Audited focused execution

The packaged case `CORS: preflight, echo and Vary with cors; no CORS header and a 405 OPTIONS without`
in `cloudflare.test.mjs` checks the HTTP host interface: allowed cross-origin
responses expose `Purrdf-Execution-Receipt` to browsers, including error responses,
while requests without CORS configuration receive no CORS headers.

These coordinate host cases also cover receipt transport: typed and raw payload
envelopes, effective values crossing wasm-bindgen, and low-level receipt handle
ownership. Native suites retain identity construction and RDF semantics.

The optimized package's `sync-coordinates.test.mjs` selects three host-interface
cases, and the assembled playground selects its named Worker case:

| Exact case | Concrete host obligation |
| --- | --- |
| `synchronous coordinates cross every query export and package output` | Every synchronous wrapper and direct positional signature transports exact strings and unsigned seeds through wasm-bindgen; supplied seeds avoid the host entropy import; the receipt's run identity, `Dataset#contentIdentity` and `Dataset#bindExecutionReceipt` cross the boundary, and a refused binding keeps its host code |
| `synchronous positional query coordinates reject lossy host values` | Every raw query export checks JavaScript strings and BigInt/number values through shared host readers; errors retain their host type/code |
| `synchronous omitted coordinates use fresh independent host defaults` | Omitted and null controls reach actual host clock/entropy imports per execution; independently supplied inputs suppress only their own default |
| `playground synchronous query messages forward exact coordinates and errors` | The assembled Worker's structured-clone message carries BigInts and exact strings into the synchronous package and returns host exceptions without mutating its dataset |

Run the three named package cases with `node --test --test-name-pattern` against
fresh `make wasm-pkg` output. Run only the named Worker case from
`docs/playground/smoke/sync-coordinates.test.mjs`, with `PLAYGROUND_OUT` naming the
`make playground` assembly, or a local host-test fixture containing unchanged
`engine.worker.mjs` and the actual package's `index.mjs`, `package.json` and `pkg/`
in the same copy layout. That fixture proves the Worker interface, not site
packaging or compiler/license provenance; the hosted Docs job must still pass
the complete playground gates. `sync-coordinates.types.ts` checks query and UPDATE
signatures without executing native semantics on WASM.

The optimized package's `async-coordinates.test.mjs` selects these host-interface
cases exactly; native Rust retains timestamp parsing and random-stream semantics:

| Exact package case | Concrete host obligation |
| --- | --- |
| `async coordinates cross every query kind and output alias` | JavaScript options reach all seven async operation kinds and typed/raw/context aliases; exact strings and unsigned BigInts cross wasm-bindgen; supplied seeds avoid the actual host entropy import |
| `async coordinates reject lossy host inputs and unsupported routes` | Checked JavaScript number/BigInt transport, host exceptions and explicit unsupported-interface refusal |
| `async coordinate owners survive real suspension and interleaved jobs` | JSPI suspension retains owned coordinates after options handles are freed and another job runs |
| `async jobs select omitted coordinates anew when validated options are reused` | Real host clock/entropy imports remain per-job defaults rather than retained validated-option state |
| `Cloudflare query coordinates reach negotiated output` | The shipped Worker request adapter forwards query options into negotiated output |

Run these named cases with `node --test --test-name-pattern` against the actual
`make wasm-pkg` output. The type-only `async-coordinates.types.ts` checks the
declarations without executing query semantics on WASM.

The optimized package's `shacl-recursion.test.mjs` selects two host-interface
cases. Native Rust owns fixed-point and change-scope semantics.

| Exact package case | Host obligation |
| --- | --- |
| `SHACL fixed-point text requests cross sync and async Wasm routes` | Whole-graph and change validators carry both modes and unsigned limits, return the expected verdicts, and preserve the owned change scope. |
| `SHACL fixed-point host refusals preserve native cause and unsigned limits` | Missing and zero limits retain their native causes. The request error carries the largest unsigned 64-bit value exactly across both routes. |

The exact package case `prepared SHACL fixed-point requests cross sync and async Wasm routes`
in `shacl-product-recursion.test.mjs` checks prepared packing, canonical receipt
ownership, both fixed-point request fields, admit and rebuild options, expected
identity refusal, and retained native recursion causes across the shipped exports.
It retains a compatibility call with default options. Native Rust owns
fixed-point evaluation, product integrity, and resource semantics.

The optimized package's `rule-coordinates.test.mjs` selects these host-interface
cases. Native rule suites own inference semantics; these selections verify only
JavaScript transport, ownership and JSPI behavior against the actual release package.

| Exact case | Host obligation |
| --- | --- |
| `rule coordinates cross synchronous async and low-level positional routes` | Raw and package rule exports carry checked coordinates through both rule carriers and dated XPath selections; constructors retain 10 and 13 arguments and async options retain their positions |
| `rule host coordinate refusals precede document parsing and preserve reuse` | Wrong JavaScript values fail at the boundary without poisoning the module; actual unsupported request variants reject coordinates before registration |
| `rule coordinate owners survive actual JSPI yields and interleaving` | Freed option handles and mutated JavaScript objects cannot change owned inputs across a measured nonzero JSPI yield or another job |
| `rule omitted coordinates retain independent host defaults` | Actual clock and entropy imports remain independent defaults; supplied zero suppresses host entropy |
| `rule supplied coordinates preserve signal cancellation and subsequent reuse` | AbortSignal interruption releases rule jobs and preserves subsequent execution |
| `playground rule messages forward coordinates and preserve dataset ownership` | The assembled Worker's structured-clone messages forward exact strings and BigInts, return refusals, and retain the dataset |

The existing `wasm-package` job executes the five package cases and
`rule-coordinates.types.ts`; the existing Docs job executes the named Worker
case in `docs/playground/smoke/rule-coordinates.test.mjs` with `PLAYGROUND_OUT`
pointing at its assembled Worker. Qualification requires those exact cases to
execute with nonzero counts and no skips against the current source artifact.
No additional package build or workflow is required. TypeScript checks the two
rule option positions and rejects coordinate-bearing validation/product options.

The optimized package's `update-coordinates.test.mjs` selects these six concrete
host-interface cases. Native UPDATE coverage owns random-stream algorithms,
timestamp semantics and transactional correctness; these cases verify the host
routes, ownership, continuation and publication boundaries that carry them.

| Exact package case | Concrete host obligation |
| --- | --- |
| `UPDATE coordinates cross every package raw and low-level host route` | Four package options objects, two positional exports and both asynchronous kinds carry exact strings and checked seeds through wasm-bindgen for each XPath selection, without host entropy reads |
| `UPDATE host coordinate errors precede mutation and release every claim` | JavaScript number/BigInt/string decoding refuses malformed host values without poisoning the module or leaking an asynchronous dataset claim |
| `UPDATE omitted coordinates reach independent host clock and entropy defaults` | Actual host imports remain independent defaults through synchronous and asynchronous wrappers |
| `UPDATE low-level coordinates survive suspension freed options and interleaved mutation` | Both JSPI UPDATE kinds retain owned values and request continuation after host options are freed, while another dataset is updated |
| `UPDATE supplied coordinates preserve asynchronous abort atomicity and reuse` | AbortSignal handling during actual SERVICE suspension publishes no staged mutation and releases the dataset claim |
| `Cloudflare UPDATE coordinates reach mutation and typed refusal responses` | The shipped endpoint forwards controls into UPDATE, returns 204 on application, and reports invalid endpoint configuration through the existing sanitized 500 response and typed internal diagnostic with unchanged data |

Run only these named cases with `node --test --test-name-pattern` against fresh
`make wasm-pkg` output. The existing exact
query-coordinate cases above protect the shared decoder and changed refusal
expectations; their Worker fixture is unchanged by UPDATE routing.

The UPDATE boundary also reuses these exact existing host cases, selected by name
from their mixed targets rather than running the targets wholesale:

| Target / exact case | Concrete host obligation |
| --- | --- |
| `async.test.mjs` / `dataset mutation during an async update is refused` | A host mutation while JSPI is suspended is detected before commit through the dataset generation boundary |
| `async.test.mjs` / `commitUpdate refuses a different dataset` | The low-level commit API refuses a different wasm-bindgen dataset identity |
| `async.test.mjs` / `refusal pair: an update begun while another update of the dataset is in flight is refused; a sequential one applies` | JavaScript concurrent UPDATE entry points preserve the dataset claim and release it for the next call |
| `governors.test.mjs` / `updateGoverned refuses maxAnswers rather than ignoring a ceiling the caller set` | The package forwards the unsupported host option and returns its named refusal |
| `governors.test.mjs` / `a cancelled token stops an UPDATE as an outcome` | The host cancellation-token handle crosses the positional UPDATE boundary and returns the governed outcome |

Semantic-only WASM jobs do not run in the segmented-storage, Datalog and
entailment workflows; their native jobs and test bodies carry them. Coordinate
jobs run the cases that need no host source, where a default clock or entropy
read is refused.

`chase-admission.test.mjs` exercises the package-only `maxChaseAnalysisWork`
option through the actual asynchronous OWL Direct query. Select
`source-bound OWL chase admits through the packaged host route` against fresh
`make wasm-pkg` output. The fixture is shared with the native governed
entailment test. It checks the same anonymous ASK answer and certificate
criterion and law, the unchanged default, and the typed zero-work refusal.

Runner preflight exercises planted failure, rejected flags and sealed host
imports. After preflight, `PURRDF_TEST_REQUIRE_EXACT=1` requires each named case
exactly once; missing, ignored, duplicate or skipped selections fail.

| Package / target | Build | Exact retained cases | Concrete obligation |
| --- | --- | --- | --- |
| `purrdf-gts` / `mmr_preimages` | scalar | `streamed_mmr_roots_preserve_frozen_proofs_and_variable_frame_ids` | Frozen native MMR root and proof bytes |
| `purrdf-rdf` / `turtle_chains` | scalar | `blank_chains_at_one_hundred_thousand`, `blank_chains_at_one_million` | Frozen native packed/Turtle/TriG byte receipts |
| `purrdf` / `knn_wasm_reassociated` | scalar | `the_reassociated_path_is_the_one_this_build_was_made_for` | Actual WASM backend dispatch |
| `purrdf-sparql-eval` / `stack_refusal` | scalar | `prepared_evaluation_refuses_the_actual_smaller_stack_without_poisoning_the_caller` | Actual WASM shadow-stack floor |
| `purrdf-core` / `model_traits` | scalar | `owned_term_walks_stay_inside_the_wasm_shadow_stack_floor` | Measured WASM shadow-stack floor and restoration |
| `purrdf-hnsw` / `wasm_reassociated` | scalar | `an_image_recorded_on_another_wasm_path_is_refused_by_name`, `the_image_records_the_path_and_shape_this_build_was_made_for` | Actual WASM arithmetic backend identity |
| `purrdf-columnar` / `golden_bytes` | scalar | `seeded_files_are_the_pinned_bytes` | Frozen native Parquet bytes |
| `purrdf-hash-conformance` / `blake3` | scalar | `required_backends_are_available` | Actual WASM backend availability |
| `purrdf-hash-conformance` / `digest_differential` | scalar | `sha2_portable_dispatch_preserves_the_frozen_boundary` | Portable SHA-2 dispatch and the frozen 129-byte digest identity |
| `purrdf-testkit` / `bench` | scalar | `the_store_options_are_refused_on_wasm32`, `a_measured_run_reports_its_estimates` | WASM host clock and unavailable filesystem |
| `purrdf-stack` / `on_stack` | scalar | `an_in_floor_request_runs`, `a_scoped_in_floor_request_borrows_the_caller_s_locals`, `an_over_floor_request_is_refused`, `an_over_floor_scoped_request_is_refused` | Actual WASM shadow-stack floor |
| `purrdf-deflate` / `deflate_conformance` | scalar | `selected_backend_is_reported` | Actual WASM codec backend dispatch |
| `purrdf-xsd` / `exact_wasm_determinism` | scalar | `the_transcript_digest_is_reproduced_on_this_target`, `large_binary_products_match_the_schoolbook_oracle` | Pinned native wide-arithmetic transcript digests |
| `purrdf-sparql-eval` / `query_coordinates` | scalar | `supplied_inputs_repeat_complete_results_without_host_reads`, `supplied_large_fraction_and_timezone_survive_repeated_now`, `prepared_executions_select_fresh_inputs_without_changing_the_plan`, `bounded_coordinate_owners_price_real_allocations_and_release_after_last_output` | No operating-system clock or entropy and no installed host source: a default read is refused on this target, so each context these cases create (materialised, prepared and bounded) must take the supplied inputs; a native run would read the operating system unnoticed |
| `purrdf-sparql-eval` / `host_source` | scalar | `the_installed_source_is_the_only_host_read_and_its_absence_is_a_typed_refusal` | The evaluator's host interface on a target with no operating system: with no source installed every entry point refuses a default clock or entropy read with the typed cause and runs with supplied inputs, an in-process `SERVICE` clause included; an installed source is the only read |
| `purrdf-sparql-eval` / `numeric_wasm_determinism` | scalar | `the_hand_answers_are_reproduced_on_this_target`, `the_numeric_transcript_digest_is_reproduced_on_this_target` | Pinned native numeric answers and transcript digest |
| `purrdf-text` / `wasm_determinism` | scalar | `the_sentence_boundaries_are_reproduced_on_this_target` | Pinned native UTF-8 segment bytes and offsets |
| `purrdf-shapes` / `rule_coordinates` | scalar | `shacl_queries_keep_time_and_distinct_reproducible_seeds_across_focus_nodes`, `parsed_rl_keeps_coordinates_on_both_carriers_and_restores_after_refusal` | No operating-system clock or entropy and no installed host source: every query a rule or constraint evaluates per focus node must receive the request's supplied inputs, since one that fell back to a default read is refused on this target and reads the operating system unnoticed natively |
| `purrdf-mime` / `lossless` | scalar | `production_rdf_round_trip_is_deterministic_for_original_and_broken_messages` | Pinned native MIME/transcoding byte transcript |
| `purrdf` / `knn_wasm_reassociated` | SIMD | `the_reassociated_path_is_the_one_this_build_was_made_for`, `the_reassociated_distance_is_within_the_error_bound_of_the_exact_one` | Actual WASM dispatch and SIMD kernel |
| `purrdf-hnsw` / `wasm_reassociated` | SIMD | `an_image_recorded_on_another_wasm_path_is_refused_by_name`, `the_image_records_the_path_and_shape_this_build_was_made_for` | Actual WASM arithmetic backend identity |
| `purrdf-hash-conformance` / `hex` | SIMD | `every_path_matches_portable` | Actual WASM SIMD hex kernel |
| `purrdf-hash-conformance` / `blake3` | SIMD | `required_backends_are_available`, `official_modes_and_extended_output`, `xof_large_output_and_seek_boundaries`, `derived_context_trees_match_across_backends`, `mixed_message_batch_simd_dispatch`, `random_inputs_cover_irregular_trees_and_alignment` | Actual WASM SIMD BLAKE3 kernels, including independent mixed-message batching |
| `purrdf-core` / `csv_scan_wasm` | SIMD | `every_kernel_agrees_with_the_per_byte_scan_at_every_alignment_and_length`, `every_kernel_agrees_with_the_per_byte_scan_over_seeded_inputs`, `the_target_explicit_kernel_is_among_those_compared` | Actual WASM SIMD CSV kernel |
| `purrdf-deflate` / `deflate_conformance` | SIMD | `selected_backend_is_reported`, `every_kernel_path_encodes_and_decodes_the_same_bytes`, `copy_kernels_match_portable`, `match_length_kernels_match_portable`, `hash_kernels_match_portable` | Actual WASM SIMD DEFLATE kernels |

## Other execution entry points

The geographic qualifier runs complete native targets, but on scalar/SIMD WASM
selects only the named records it compares against frozen native digests:

| Package / target | Exact WASM cases |
| --- | --- |
| `purrdf-geo` / `determinism` | `the_digest_is_the_pinned_golden`, `the_digest_does_not_move_between_runs` |
| `purrdf-geo-kernel` / `cells_determinism` | `public_grid_replay` |
| `purrdf-geo-kernel` / `geo_determinism` | `public_geo_capability_replay` |
| `purrdf-xsd` / `certified_numerical` | `certified_elementary_replay`, `directed_endpoint_product_replay` |

The geographic-errors workflow selects only `public_geo_capability_replay` on
WASM. Coordinate-inputs selects the same query/rule cases as the table.
The package JavaScript/TypeScript, identity transport, JSPI, Worker and playground
checks exercise shipped host interfaces. The runner fixture exercises actual
WASM imports, traps, rejected options and status propagation. Release/package
builds and assembly-only probes are not semantic test executions.

These exact package cases cover the heap driver's host boundaries:

| Target / exact case | Concrete host obligation |
| --- | --- |
| `sync-coordinates.test.mjs` / `synchronous positional query coordinates reject lossy host values` | Raw query and entailment argument positions preserve the clock and seed slots after the UDF depth options |
| `update-coordinates.test.mjs` / `UPDATE host coordinate errors precede mutation and release every claim` | Raw UPDATE argument positions preserve coordinate refusal and release the host dataset claim |
| `async-concurrency.test.mjs` / `a request as deep as the synchronous lane evaluates answers on a job's region` | Actual per-job shadow-stack bounds, floor refusal, idle-pointer restoration, reuse and nonzero JSPI suspension |
| `async-concurrency.test.mjs` / `a trap poisons every entry point of the instance, and jobs that fault without trapping poison nothing` | The existing armed WASM trap during async SERVICE handling poisons active and parked jobs and every exported surface; ordinary host faults leave the instance reusable |
| `panic-poison.test.mjs` / `a panic in a synchronous call poisons every entry point, and typed errors poison nothing` | An armed real WASM panic reaches the panic hook and linked poison gate, rejects suspended host jobs and gates every export; native coded JavaScript errors leave the instance usable |
| `trap-poison.test.mjs` / `a trap that is not a panic, in a synchronous call, poisons every entry point` | An armed real WASM trap unbalances the linked gate and the host observes permanent poisoning, while prior coded JavaScript errors preserve reuse |

Names such as `wasm_determinism` or `product_wasm` do not make their entire native
registration a WASM obligation. Unselected general tests remain native. Adding
exceptions by listing generic semantics in this document is forbidden: inspect
the actual platform branch or frozen native identity first.
