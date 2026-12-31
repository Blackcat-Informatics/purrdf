<!--
SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
SPDX-License-Identifier: CC-BY-4.0
-->

# Benchmarks

PurRDF's performance is **measured, never asserted** (AGENTS.md §4). Nothing in
this document is a test gate, and no number here is a guarantee: benchmarks are
report-only, timing-sensitive, and vary by host, CPU, allocator, and build
flags. Treat every figure as a host-dependent illustration you reproduce
locally — not a promise of "Nx faster."

One thing that is *not* a caveat any more: the profile under `cargo test`.
`[profile.dev]` builds this workspace, its dependencies, and its build
scripts/proc-macros at **opt-level 3** (with `debug-assertions` and
`overflow-checks` on, which the benches below do not disable), so a timing taken
from a test or an ad-hoc `cargo run` is measuring optimized code rather than the
unoptimized default it used to. It is still not a bench: `make bench` runs under
`bench`/`release`, which additionally carries fat LTO and `codegen-units = 1`.
Quote a bench-harness number, not a test's wall clock.

There are five benchmark layers. The third is not a timing layer at all: it
produces the *input* the other measurements are taken over, and it is here
because a capacity number whose corpus nobody can regenerate is a number nobody
can check. The last two are the only ones that measure PurRDF against *the
outside world*: the first three compare PurRDF to itself, and a workload the
literature already publishes numbers for is the one thing that cannot be tuned
to flatter.

Those two are not interchangeable, and they are not comparable with each other.
LUBM asks what an engine can **derive** — eleven of its fourteen queries have no
answers at all without an entailment regime. WatDiv asks how a planner copes
with query **shape and selectivity** over a deliberately skewed dataset, and
needs no inference whatsoever. A row from one lane set beside a row from the
other compares two different questions.

| Layer | What it measures | How to run |
| --- | --- | --- |
| **Rust bench suites** | The native engine hot paths — IR layout, codecs, SPARQL evaluation, SHACL validation, GTS authoring, and wasm wrapper overhead. | `make bench` |
| **Python compat harness** | `purrdf.compat.rdflib` (the native-backed drop-in) vs. the real `rdflib` 7.x, on the operations a drop-in user actually calls. | `make bench-python` |
| **Scale corpus** | Nothing, by itself. It *generates* the deterministic mixed corpus (`purrdf-scale-mixed-v1`) that a capacity capture is measured against, and reports what it produced. | `make scale-corpus` |
| **LUBM comparison workload** | The published LUBM generator, its 14 published queries, and the entailment regime each one needs — the workload the OWL knowledge-base literature compares engines on. | `make lubm` |
| **WatDiv comparison workload** | A digest-pinned frozen WatDiv dataset and the 20 published query templates, instantiated deterministically — the workload the RDF-store literature compares planners on. Pure BGP, no entailment. | `make watdiv` |
| **Vector retrieval workload** | Exact scan, HNSW and prefix/rerank nearest-neighbour recall, work and latency on the pinned independent `glove-25-angular` corpus and an uncorrelated control; the exact scan is qualified against the producer's ground truth. Not a relevance measurement. | `make vector-lane` |

A further lane, `make community-engines`, measures nothing: it runs the community
conformance corpus through pinned independent engines and triages each disagreement
(see [the engine runs](../corpora/community/engines/README.md)). It shares the
report-only posture and the lane laws of the others.

## Native-layer benchmarks (`purrdf_testkit::bench`)

The Rust benches are the source of truth for engine-level layout and algorithm
choices — the shipped design is whichever the bench numbers pick, not
whichever sounds fast (see README, "Fast by measurement, not by assertion").
They live under `crates/*/benches/`. The workspace registers 164 `[[bench]]`
targets in total; this section and the inventory table below document 41 of
them — the ones with a story worth telling about a hot path or a design
trade-off. The rest run under `make bench` like any other target and are
simply not narrated here:

- `crates/rdf-core/benches/ir_layout.rs` — AoS vs. SoA vs. predicate-adjacency
  IR layouts (allocation counts, high-water mark, end-to-end latency).
- `crates/rdf-core/benches/dataset_state_digest.rs` — complete-state identity
  construction over empty, ground, asymmetric, interchangeable and CDT states,
  two independently anchored blank-node sizes, branching triangle components,
  and identical-leaf cells with 256 and 4,096 blanks.
- `crates/rdf-core/benches/view_relabel.rs` and `view_relabel_alloc.rs` —
  canonical relabelling of a 32-row delta over a 4,608-row base: freezing the
  delta and relabelling the copy, against relabelling the view in place; timing
  and, in a counting-allocator process, allocation counts and bytes.
- `crates/rdf-core/benches/mutable.rs` — copy-on-write mutation paths.
- `crates/rdf-core/benches/intern_content_id.rs` — content-addressing
  recognition cost for ordinary vs. genuine content-id IRIs.
- `crates/rdf-core/benches/pack_index_compare.rs` — the shipped pack codec's
  FoQ posting indexes vs. an internal bitmap wavelet-matrix candidate.
- `crates/purrdf/benches/purremb.rs` — `.purremb` validation, resident
  reopen, target and prefix access, exact/two-stage retrieval, streaming write,
  64-bit floating-point access, and a one-million-chunk catalog.
- `crates/purrdf/benches/purremb_alloc.rs` — one-shot allocation traffic and
  live-byte high-water probes over the same deterministic `.purremb` fixtures.
- `crates/rdf-core/benches/csv.rs` — `purrdf_core::csv` read and write
  throughput over 1 MiB SSSOM-shaped TSV and CSVW-shaped CSV inputs, through
  the streaming reader, the CSVW table algorithm and the writer.
- `crates/rdf/benches/native_codecs.rs` — text/XML/JSON-LD codec throughput,
  including separate context compilation and expanded/caller/derived paths.
- `crates/rdf/benches/projections.rs` — RDF-to-LPG mapping, selective versus
  explicit-all scope, materialized-package versus direct-sink output for all
  four LPG carriers, carrier readers, exact CSVW write/read, OBO Graphs, SKOS,
  mapped/CONSTRUCT DCAT RDF, VoID generation, the shared research-object model,
  and all five research-object carriers, with per-operation allocation
  observations.
- `crates/sparql-algebra/benches/tokenize.rs` — SPARQL/Turtle lexer hot path
  (`IRIREF`, string literals, comments).
- `crates/shex/benches/pattern_validate.rs` — matched shared-valid,
  shared-invalid and distinct-pattern validation fixtures under compatibility
  and both explicit native XPath laws, including cold native calls and reused
  validator products with current finite limits.
- `crates/sparql-eval/benches/query_eval.rs` — end-to-end SPARQL SELECT
  evaluation over synthetic datasets. Its `annotation_filter` group joins the
  claims of one source to an annotation value under a `FILTER`, at two claim
  counts with the same number of matching rows.
- `crates/sparql-eval/benches/governed_eval.rs` — governor costs and fixed-length
  paths versus explicit triple expansion over typed-endpoint chains, including
  planning and execution with cold join-order caches.
- `crates/sparql-eval/benches/numeric_eval.rs` — end-to-end SPARQL numeric
  evaluation: in-range integer and decimal arithmetic, `ORDER BY`, `SUM`/`AVG`
  and `FILTER`, and values past machine words, ungoverned and governed. The
  in-range lanes now use the exact tower, so their names describe the inputs,
  not a separate arithmetic path. Each run checks its solution count and
  rejects query errors and governor trips. A historical comparison at
  `87382f718` placed the six in-range rows within 1.5% of their contemporary
  bounded baseline. The wide rows have no comparable baseline at that revision,
  where those literals did not parse.
- `crates/sparql-eval/benches/cost_based_bgp_planner.rs` — regression watch on
  the cost-based BGP join planner; the deterministic win over the retired
  structural heuristic is gated by the `bgp` unit tests (which count real
  intermediate rows) and by the differential corpus test in
  `crates/sparql-conformance/tests/cost_planner_corpus.rs`.
- `crates/sparql-eval/benches/exists_decorrelation.rs` — `FILTER NOT EXISTS`
  anti-join cost with and without the `exists_memo` decorrelation path, and
  nested correlated `FILTER EXISTS` at increasing depths (the per-row cost is
  pinned by operation counts in `nested_exists_gate`, not by these timings).
- `crates/sparql-eval/benches/path_range.rs` — a large exact path range, and
  `partOf+` over part trees with a constant start, alone and beside a triple
  pattern, a start or an end that another pattern binds, and every start or end
  bound. A fan of edges into one node exercises repeated starts and a single end
  with many predecessors.
- `crates/sparql-eval/benches/lateral_service.rs` — variable-endpoint
  `SERVICE ?g` evaluated as a LATERAL join vs. a fixed-IRI `SERVICE <ep>`.
- `crates/sparql-eval/benches/graph_constant_membership.rs` — constant and
  per-row graph membership over 10,000 named graphs on frozen, delta,
  composite and pack carriers.
- `crates/sparql-eval/benches/paged_cross_page_bgp.rs` — includes two exact
  filters over one warm resident graph at 1,024 and 65,536 subject candidates.
  Warm-up checks the full ordered intersection outside the timed window.
- `crates/shapes/benches/graph_membership.rs` — per-row named-graph membership
  through the SHACL data view on native and mutation-snapshot carriers.
- `crates/shapes/benches/pattern_validate.rs` — matched compatibility and dated
  native XPath pattern validation over shared preparations and data bindings,
  with cold and warm programs, current finite limits and long-literal neighbors.
- `crates/shapes/benches/validate.rs` — SHACL validation plus JSON Schema and
  LinkML import/lowering throughput and one-operation allocation traffic,
  including the change path's conforming-versus-violating contrast over one
  dataset and one binding.
- `crates/shapes/benches/schema_surface.rs` — complete ontology-aware schema
  compilation for shaped-only, sparse, dense, and restriction-bearing property
  surfaces, a thousand classes restricted on four shared properties, and three
  large ontologies: a subclass chain 4,000 deep, 16,000 classes on four shared
  properties, and a 50,000-class tree.
- `crates/shapes/benches/srl_closure.rs` — SPARQL 1.2 RL transitive closure
  through the public text API: the parse-and-check of the closure program, and
  `srl::infer` over chains of increasing length.
- `crates/shapes/benches/rules_base_load.rs` — allocation traffic and time of rule
  sets that read little of their base graph: validation with and without the rules
  regime, and a join whose results are new or already in the base graph.
- `crates/shapes/benches/shacl_product_reuse.rs` — the prepared-shapes product,
  phase by phase: the cold parse-and-prepare path a product replaces, the
  producer's encode, the three restore tiers (structural open, memo admit,
  memo-free rebuild), the reusable class-catalog derivation on its own, and the
  per-dataset bind and validate. Public API only, so the same file measures an
  earlier revision. Nothing in it compares two ids or asserts a speedup — a
  prepared product is a structural change and needs no threshold.
- `crates/shapes/benches/shacl_product_alloc.rs` — allocation traffic, retained
  bytes and peak working set for those same phases, plus the encoded artifact's
  length (the pipeline's intermediate bytes). The determinism fixture's artifact
  length is additionally an asserted constant in
  `crates/shapes/tests/product_determinism.rs`, so that byte-count fact does not
  live only in a bench log.
- `crates/shapes/benches/shared_views.rs` — native/shared and projected SHACL
  view costs, plus matched cold binding and warm Core/SELECT reports with
  compatibility or complete source evidence.
- `crates/entail/benches/chase.rs` — RDFS forward-materialization chase scaling
  (`materialize(ds, Regime::Rdfs)` end to end, so the declared clause program and
  `purrdf-datalog`'s semi-naive fixpoint are both inside the timed loop).
  The `owl_rl_refutation_shrink/named_role` rows exercise a default-world
  role clash with alternate default support and a duplicate row in a named
  graph. Each invocation shrinks the premises and checks the warrant. On
  x86-64 Linux with one worker, the median retired user instructions over
  three release-derived `--test --exact` processes fell from 4,846,099,435
  to 517,983,939 with 16 unrelated default rows and from 31,721,144,427 to
  1,572,299,223 with 64. These totals include harness and fixture setup.
  Named rows stay out of the default-world seed and the selected premises.
- `crates/entail/benches/classify.rs` — OWL-Direct classification latency over
  a synthetic `EL` terminology at three signature sizes, since classification
  cost is superlinear in the signature rather than in the axiom count.
- `crates/gts/benches/authoring.rs` — GTS container authoring.
- `crates/gts/benches/v2_native_snapshot.rs` — snapshot packing and graph-scoped range query costs.
- `crates/rdf-wasm/benches/query_engine_reuse.rs` — package-root
  `QueryEngine` reuse vs. fresh-engine construction.
- `crates/iri/benches/parse.rs` — IRI parse/validate hot path over a mixed
  character-class corpus.
- `crates/sparql-eval/benches/regex_eval.rs` — constant `REGEX`, constant
  `REPLACE` and per-row unique patterns over the same 1,000- and 10,000-row
  fixtures under compatibility routing and both dated native XPath laws;
  the long-literal group measures the compatibility literal prefilter.
- `crates/lex/benches/scan.rs` — the chunked byte-class scanners over a long
  clean run and a token-sized one, and the JSON string escaper in each of its
  four spellings over clean and stop-dense text.
- `crates/xsd/benches/exact.rs` — the arbitrary-precision numeric tower: its
  inline small-value path beside the public `XsdValue` operators, which now
  use the same exact tower. These rows do not compare with historical bounded
  arithmetic; that comparison requires a separate baseline checkout. It covers
  cost growth from 40 to 40,000 digits and decimal products at eighteen and
  twenty fractional digits, both with inline coefficients. The historical
  schoolbook and Karatsuba labels use nominal widths, not dispatch boundaries.
  The [asymmetric integer product report](benchmarks/asymmetric-integer-multiplication.md)
  records instruction and allocation observations for exact binary limb widths.
  The `rational_balanced` rows exercise
  reduction through the public rational constructor with operands of
  comparable widths. Each routine
  runs its body once under `--test`, so `perf stat -e instructions:u` of
  `--test --exact <id>`, less the same run selecting nothing, gives a
  setup-subtracted estimate that still includes differences in harness work.
  Use acknowledged in-workload counter windows for acceptance comparisons.

The exact benchmark's `xsd_exact_float_factory/{fractional,integral,extreme}`
rows exercise the public `Rational::from_f64` factory. Each row constructs
8,192 results from sixteen fixed inputs. Across the fixtures, these include
positive binary exponents, both zero signs and the subnormal/normal boundaries.
Expected canonical values
come through the exact decimal constructor outside measurement. The elapsed-time
rows include destruction of the previous iteration's outputs. Native instruction
windows exclude destruction: an empty output vector is reserved beforehand and
every result remains alive until counter close, full comparison and output to
the raw sample log. Three guarded warm-up calls precede each window.

On Linux, the following command collects ten fresh-process instruction samples
for each row and an empty control using the shared acknowledged counter protocol.
The report directory must be new and absolute. Raw counters, coverage metadata
and complete result logs remain in its sample directories; counts are not reduced
by subtracting the empty control. The separate allocation command uses the same
fixtures and retention boundary under the counting allocator, which is absent
from the instruction executable.

```bash
cargo bench -p purrdf-xsd --bench exact -- --float-factory-instructions "$PWD/target/float-factory-before"
cargo test --release -p purrdf-xsd --test exact_governance rational_float_factory_preserves_values_and_reports_allocations -- --exact --nocapture
```

Keep the benchmark source, fixtures and compilation profile identical between
the before and after measurements. These factory counts establish no query or
geographic performance result; geographic callers already use the canonical
binary constructor.

On native x86-64 Linux with `rustc 1.101.0-nightly`, the release-derived bench
profile and ten fresh-process instruction samples per row gave the following
medians. The before factory reduced dyadic fractions with GCD; the after factory
uses the canonical binary constructor, which keeps denominator one directly for
integral values. Allocation counts come from the separate release allocation
case, with all 8,192 outputs retained in both measurements.
The allocation window covers factory payloads; fixture data and the output
vector's storage are prepared beforehand.

| Fixture | Instructions/value before | After | Allocations/batch before | After |
| --- | ---: | ---: | ---: | ---: |
| Fractional | 768.5547 | 632.0552 | 0 | 0 |
| Integral | 601.6075 | 584.6097 | 2,048 | 2,048 |
| Extreme | 4,138.3177 | 763.5034 | 15,360 | 8,192 |

The largest empty control was 552 instructions, below 0.012% of the smallest
workload sample, with no subtraction. Extreme inputs' requested bytes fell from
2,048,000 to 1,081,344 per batch; their retained bytes and peak working bytes
both stayed at 1,081,344. Integral inputs retained and requested 98,304 bytes per
batch; fractional inputs required no heap allocation.

The `xsd_exact_reciprocal/{positive_compact,negative_minimum,wide}` rows use
the same acknowledged sample, collection and retained-output protocol for
`Rational::recip`. Each row repeats sixteen canonical nonzero inputs for 8,192
calls. Positive compact inputs include the inverse-flattening value
`298257223563/1000000000`; negative inputs include the minimum signed 128-bit
coefficient. Wide inputs use signed operands around powers of two at exponents
256 and 1,024, including integer and unit-numerator neighbours. Expected canonical
results come from the unchanged checked rational constructor before the window opens.
Reciprocal collection selects these rows separately from the float factory.

```bash
cargo bench -p purrdf-xsd --bench exact -- --reciprocal-instructions "$PWD/target/reciprocal-before"
cargo test --release -p purrdf-xsd --test exact_governance rational_reciprocal_preserves_values_and_reports_allocations -- --exact --nocapture
```

These counts measure the reciprocal operation. They establish no whole-query
or end-to-end geographic speedup.

On native x86-64 Linux with `rustc 1.101.0-nightly` and the release-derived bench
profile, ten fresh-process samples per row gave these median instructions per
call. The before operation recomputed GCD after swapping canonical operands;
the after operation preserves their existing coprimality and normalizes the sign
through the existing integer operation. Allocation counts come from the separate
release case with all 8,192 results retained.

| Reciprocal inputs | Instructions/call before | After | Allocations/batch before | After |
| --- | ---: | ---: | ---: | ---: |
| Positive compact | 402.9313 | 91.0549 | 0 | 0 |
| Negative/minimum | 612.9933 | 236.4924 | 0 | 0 |
| Wide | 123,303.4618 | 681.5124 | 38,912 | 12,288 |

The largest empty control was 520 instructions, below 0.070% of the smallest
workload sample, without subtraction. Wide inputs' requested bytes fell from
3,309,568 to 1,048,576 per batch; retained bytes stayed at 1,048,576 and peak
working bytes fell from 1,048,712 to 1,048,576.

The `xsd_exact_rational_rounding/{compact,wide_normal,boundary}` rows measure
public `Rational::to_f64` calls through the same shared counter runner. Each row
repeats sixteen canonical inputs for 8,192 calls. Compact inputs include zero,
signs and the minimum signed 128-bit coefficient. Wide normal ratios use operands
around powers of two at exponents 256 and 1,024. Signed boundary inputs cover
nearest-even halfway values, the subnormal grid, the normal boundary, the largest
finite value and overflow. The independent rational oracle supplies every expected
output bit pattern before measurement.

The complete scalar outputs remain in a preallocated bit buffer until counter
close and validation, then are written to the raw sample log. That buffer's
allocation is outside the window. Retained window payload is therefore zero;
the shared rounding kernel still allocates its required working destinations.

```bash
cargo bench -p purrdf-xsd --bench exact -- --rounding-instructions "$PWD/target/rounding-before"
cargo test --release -p purrdf-xsd --test exact_governance rational_float_rounding_preserves_bits_and_reports_allocations -- --exact --nocapture
```

On native x86-64 Linux with `rustc 1.101.0-nightly` and the release-derived bench
profile, ten fresh-process samples per row gave these median instructions per
call. The before conversion materialized outer absolute and binary-integer
copies; the after conversion borrows the original operands into the same rounding
body. Allocation counts come from the separate release case.

| Conversion inputs | Instructions/call before | After | Allocations/batch before | After |
| --- | ---: | ---: | ---: | ---: |
| Compact | 666.6810 | 590.1801 | 0 | 0 |
| Wide normal | 7,800.3068 | 7,163.8167 | 86,016 | 61,440 |
| Boundary | 5,005.0573 | 4,778.6845 | 52,224 | 43,008 |

The largest empty control was 407 instructions, below 0.009% of the smallest
workload sample, without subtraction. Wide normal inputs' requested bytes fell
from 7,340,032 to 5,308,416 per batch, and peak working bytes from 1,200 to 800.
Boundary inputs' requested bytes fell from 6,930,432 to 5,718,016 and peak working
bytes from 896 to 680. These counts establish no whole-query or geographic
performance result; `to_f32` shares the production body but is not measured here.

The admitted decimal rounding probe measures eight signed values on both
sides of a halfway point. Input construction and output validation sit
outside the acknowledged instruction and allocation windows. Each result
stays live through the close. At 128 places and above, the native power
builder forms a shorter power of five and shifts it to the same exact
power of ten. The complete rounding operation still includes division.

```bash
cargo bench -p purrdf-xsd --bench exact -- --decimal-round-instructions "$PWD/target/decimal-round"
cargo test --release -p purrdf-xsd --test exact_governance decimal_round_preserves_values_and_reports_allocations -- --exact --nocapture
```

On x86-64 Linux with `rustc 1.102.0-nightly (5df8c02af)`, ten fresh-process
samples gave the following median retired instructions per eight operations.
The empty window was 391 instructions in both builds. Every canonical
output matched. The allocation case retained zero bytes in each row.

| Fractional places | Instructions before | After | Heap requests before | After |
| --- | ---: | ---: | ---: | ---: |
| 8 | 4,048 | 4,004 | 0 | 0 |
| 4,000 | 9,145,277 | 4,619,522 | 1,688 | 1,200 |
| 40,000 | 818,668,452 | 397,535,340 | 16,848 | 11,864 |

Requested bytes fell from 1,458,048 to 758,400 at 4,000 places and
from 140,502,720 to 69,472,960 at 40,000 places. Peak working bytes
fell from 5,016 to 5,008 at 4,000 places and stayed at 49,864 at
40,000 places. These counts do not measure whole SPARQL queries.

The small decimal parse/render rows include canonical text's reservation of its
complete prepared length. The public allocation control
`canonical_decimal_reserves_one_exact_output_destination` in
`crates/xsd/tests/exact_governance.rs` checks one exact-sized output allocation,
including zero, normalized fractions, the minimum signed coefficient and long
fractional padding, in native execution.
The conversion to `f64` narrows proven small coefficients to signed 64-bit
integers before the existing exact-operand division. Zero, whole coefficients
and wider values retain their original routes; ratio conversion has a separate
cold frame. The correctly rounded kernels, `f32` path and bit-pattern oracles
are unchanged.

Inline decimal normalization tests divisibility by ten with an inverse multiply,
rotation and bound instead of remainders. Wide zero stripping retains the exact
quotient from that test rather than dividing again. Decimal multiplication widens
signed 64-bit coefficients before multiplying; other inline coefficients retain
the checked 128-bit product, and larger products use the existing limb kernels.
Rounded division keeps its machine-word quotient ahead of a cold general-integer
storage and admission frame. Caller-selected rounding remains visible through
the small entry; toward-zero division does not form an unused remainder or
half-distance. The exact-first half-even default and all general division
algorithms retain their original laws.

Decimal parsing and its lexical predicate share one validated borrowed
decomposition. Full grammar and the original fractional scale are checked
before trimming or coefficient conversion; small coefficients accumulate in a
native unsigned word and then widen into the same exact value. Wider conversion
retains its existing cold native path. Canonical rendering consumes the existing
Integer digit preparation and emits the prepared group widths at their one
shared home, without another output allocation.

Decimal group accumulation writes the initialized limbs of its admitted
destination directly and appends at most one carry limb. Power multiplication
borrows the input for the first nonzero chunk. The parse-only rows in
`xsd_exact_growth` measure parsing separately from rendering.

A native arithmetic-source comparison holds current hash/lex foundations
constant and retains all 1,024 results outside
each acknowledged instruction window. Fixed seeds and unchanged release/bench
profiles give these median instructions/value. Historical rows use ten
fresh-process samples. The parsing/rendering after figures pool two complete
ten-sample batches to resolve observed counter noise; both batches are retained.

The division rows compare against the source after the earlier normalization
and conversion improvements. Parsing/rendering pairs use the qualified division
source as their before baseline; other rows retain their historical before
figures.

| Production route | Before | After | Change |
| --- | ---: | ---: | ---: |
| Exact decimal addition | 172.1465 | 171.9121 | -0.14% |
| Exact decimal multiplication | 187.4795 | 159.2354 | -15.07% |
| Public decimal multiplication | 274.9604 | 248.7158 | -9.54% |
| Exact decimal division, scale eighteen/toward-zero | 363.1680 | 243.0713 | -33.07% |
| Public decimal division, exact-first half-even default | 598.2305 | 507.0273 | -15.25% |
| Exact decimal conversion to `f64` | 144.3599 | 102.8242 | -28.77% |
| Public decimal conversion to `f64` | 146.3594 | 104.8242 | -28.38% |
| Exact decimal parsing and canonical rendering | 2228.2852 | 1767.5596 | -20.68% |
| Public decimal parsing and canonical rendering | 2242.2852 | 1792.9961 | -20.04% |

Every returned answer is checked after measurement. The accompanying pooled
check gives exact division a median of 248905.5 total instructions per 1,024
values against 248905 before; the original total recurs in ten of twenty samples.
Every other non-parsing median equals its matched source baseline. All measured
allocation quantities are unchanged. Exact multiplication is 6.56% below the frozen historical bounded
source's 170.40625 instructions/value. Exact conversion to `f64` is 21.35% below
its original 130.734375 instructions/value reference. From the already optimized
normalization and conversion source, exact division falls from 363.16796875 to
243.0712890625 instructions/value, 3.13% below its frozen bounded reference of
250.9365234375. The public division row retains its distinct exact-first,
eighteen-digit half-even policy. The existing bench default-law rows are
unchanged; `decimal_div_scale18_toward_zero/exact` names the explicit policy.
The parsing/rendering baseline is 2228.28515625 instructions/value through the
tower and 2242.28515625 through the public route. Exact parsing/rendering reaches
1767.5595703125, 0.16% below its frozen bounded reference of 1770.3603515625.
That reference applies to the direct exact comparison; the public row preserves
its original wrapper and output law. These retained-output figures
include a common indirect call and exclude setup, validation and destruction;
they establish neither complete-query speed nor full bounded parity. General
semantics execute natively; portable release builds are a separate obligation.

**Logical numeric pricing in full queries.** Ungoverned expression arithmetic
and value rendering skip the cost estimate when no governor or worker journal
can observe it. Actual workspace admission is unchanged. The table reports
median retired user instructions from three one-worker native optimized test
profile runs of each query on the same 20,000-row fixture. Each process runs
one benchmark iteration. A no-match run of the same binary provides the setup
instruction count subtracted from its sample. This comparison uses the exact
tower on both sides and does not measure bounded parity.

| Query | Before | After | Change |
| --- | ---: | ---: | ---: |
| Integer arithmetic filter | 1,187,762,115 | 1,152,212,475 | −2.99% |
| Decimal arithmetic sum | 565,315,164 | 553,097,687 | −2.16% |
| Decimal order | 293,323,553 | 293,207,973 | −0.04% |
| Integer sum and average | 298,550,785 | 298,547,784 | −0.001% |
| Decimal sum and average | 329,183,350 | 329,059,700 | −0.04% |
| Comparison filter | 425,164,395 | 425,261,141 | +0.023% |

The arithmetic rows improve. The difference in the comparison filter is
smaller than the spread of repetitions for either build. Changes in the
remaining rows are below 0.05%. These are instruction counts, not timings.

`NativeSparqlEngine::explain_query` exposes the chosen BGP order as an ordered
list of triple-pattern strings, so callers can audit planner decisions without
running the query.

Run the default set with `make bench` (report-only; never part of `make check`).
Additional benches are run package-by-package, e.g.
`cargo bench -p purrdf-iri --bench parse`.

### The harness

Every timed bench runs on `purrdf_testkit::bench`, the workspace's own
harness (its rustdoc is the full reference). For each selected benchmark it
warms the routine up (3 s by default), times a fixed iteration count per sample
so the samples together last the measurement time (5 s, 100 samples by default,
never fewer than 10), and reports the **median** time per iteration with its
**MAD** and a **95% bootstrap percentile interval** of the median over 10 000
resamples. The bootstrap is seeded from the benchmark's id through
`purrdf_hash::mix`, so the same samples always give the same interval. Outliers
are counted by Tukey's fences on the interquartile range and kept; a declared
throughput is printed as a rate with the same interval.

The command line (after cargo's `--`):

| Option | Effect |
| --- | --- |
| *filter* | Run only benchmarks whose id (`group/function/parameter`) contains it; `--exact` requires equality |
| `--test` | Run each routine once and report `Success` or `FAILED`; nothing is measured or written (also what `cargo test --benches` gets) |
| `--list` | Print the selected ids |
| `--quick` | At most 10 samples, 0.5 s warm-up and 1 s measurement per benchmark, with the same statistics |
| `--save-baseline NAME` | Also record the estimates as baseline `NAME` (compared first against its previous contents) |
| `--baseline NAME` | Compare against baseline `NAME`; a benchmark without it fails the run |
| `--baseline-lenient NAME` | Compare against baseline `NAME` where it exists |
| `--noplot` | Accepted; no plot is ever drawn |

Any other option is refused by name with exit status 101. A comparison
bootstraps the relative change of the median and prints `Performance has
regressed.` when its whole interval lies above +1%, `Performance has
improved.` below −1%, `Change within noise threshold.` when it excludes zero
but not the ±1% band, and `No change in performance detected.` otherwise.

Each measured benchmark writes
`<store>/<group>[/<function>][/<parameter>]/<record>/estimates.json`, where the
store is `PURRDF_BENCH_HOME`, or else `purrdf-bench/` beside the
`CARGO_TARGET_TMPDIR` the bench was compiled with (`target/purrdf-bench/` in
cargo's default layout), `<record>` is `new`
for the latest run or a saved baseline's name, and each id component is one
path component (bytes outside `[A-Za-z0-9._-]`, and a leading `.`, are written
`%XX`). The file is one JSON object with exactly these members, in this order:

| Member | Meaning |
| --- | --- |
| `schema` | `1` |
| `unit` | `"ns"`; every time is nanoseconds per iteration |
| `median`, `mad` | The median of `samples` and its median absolute deviation (unscaled) |
| `ci_low`, `ci_high` | The median's bootstrap interval at `confidence` |
| `confidence`, `resamples` | `0.95` and `10000` |
| `iterations_per_sample` | The iteration count every sample timed |
| `samples` | Each sample's time per iteration, in collection order |
| `outliers` | `low_severe`, `low_mild`, `high_mild`, `high_severe` counts |
| `throughput` | `null`, or `{"kind": "bytes" \| "elements", "per_iteration": N}` |

On `wasm32-unknown-unknown` a bench binary can run in Node under
`scripts/wasm-test-runner.sh`; there is no file system, so the store options are
refused and estimates are printed, not written. `make wasm-test` selects the
bench harness's host-clock and store-refusal probes. General benchmark routines,
statistics, arguments and record semantics are tested natively. The exact
target obligations and native owners are in [WASM test ownership](WASM_TESTING.md).

### Fixed-work instruction and allocation counts

`governor_instructions` and `governor_allocations` share the numeric and row
fixtures with `numeric_eval` and `governed_eval`. They report counts through
`purrdf_testkit::bench::counter`. A bare invocation, `--test`, or the normal
`make bench` sweep runs full answer guards only; collecting counts requires
the explicit commands below. Cargo's `--bench` marker is accepted.

Instruction collection requires Linux `perf`, `mkfifo`, and permission to use
`instructions:u`. Each sample starts a fresh counter with `--no-scale`, disabled
until the query window opens. Both the raw CSV record and exact enabled/running
tuple are retained. Enabled and running must be equal, the displayed coverage
must be 100.00%, and the count must be positive. Missing control, unsupported
events, partial coverage, multiplexing, or inconsistent records fail the run.
Before query collection, `--coverage` verifies each already-created pool
worker with a fixed one-million-step kernel and checked result. Its completion
record binds every worker to the exact executable and worker count.

Fixture construction, pool initialization, three guarded warm-up calls, and
answer validation are outside each window. The normal-allocator instruction
binary counts five production calls and retains all five return values until
the counter closes. Numeric calls use public `query`/`query_governed`, including
parsing and planning. FILTER and BIND use their original public prepared-query
entrypoints, with preparation outside the window. A separate visible empty
control retains five dummy products with zero query calls; its largest raw
count must be at most 1% of the smallest workload sample. Counts are reported
without subtracting that control.

The allocation binary uses `CountingAllocator` and a whole-process window,
covering all workers. It measures one production call with its returned result
still alive at close. It reports allocation calls, cumulative requested bytes,
the signed retained-byte delta, and peak live bytes above the opening baseline.
This instrumentation is absent from instruction samples. Full typed answer bags,
all 5,000 exact grouped SUM values, and complete governor receipts are checked
after each window; guard failure rejects the sample.

Set one private report directory and a record name for the artifact being
measured. These commands collect ten samples per lane, with fixed work and the
same median, MAD, 95% seeded bootstrap intervals, and outlier treatment as the
timed harness:

```bash
export PURRDF_BENCH_HOME="$PWD/target/governor-counts"
for workers in 4 32; do
  cargo bench -p purrdf-sparql-eval --bench governor_instructions -- --coverage "$workers" candidate
  cargo bench -p purrdf-sparql-eval --bench governor_allocations -- --allocation-coverage "$workers"
  cargo bench -p purrdf-sparql-eval --bench governor_instructions -- --collect numeric ungoverned "$workers" candidate
  cargo bench -p purrdf-sparql-eval --bench governor_instructions -- --collect numeric metered "$workers" candidate
  cargo bench -p purrdf-sparql-eval --bench governor_allocations -- --collect numeric metered "$workers" candidate
done
```

The numeric lanes are `ungoverned`, `fuel`, `scratch`, and `metered`. Row cases
are `filter`, `bind`, and `same_term`, with lanes `ungoverned`, `stop_signal`, and
`fuel_and_stop_signal`; use the same commands with those case/lane names and
worker counts 1, 4, and 32. Run coverage once for each instruction executable
and worker count before collecting its lanes.

The `same_term` query selects 164 exact term matches from 16,384 input rows.
On x86-64 Linux, with one worker and the fat-LTO benchmark profile, input-order
selection masks retired a median 7,926,277 user instructions per prepared
query versus 19,319,648 for the row interpreter. Allocations moved from 426
to 422 and requested bytes from 1,392,790 to 1,390,118. Retained and peak
working bytes were unchanged at 22,433 and 988,096. Both modes checked the
entire typed answer. The observation covers the ungoverned, unbounded native
path and is an instruction and allocation comparison, not elapsed time.

Governed `same_term` workers retain the original row checkpoint and use
linked term identity after the first two admitted evaluations in each worker.
For the same prepared query on x86-64 Linux, ten fresh-process samples per
configuration gave these median retired user instructions per query.

| Governor | Workers | Before | After |
| --- | ---: | ---: | ---: |
| Stop signal | 1 | 24,439,613 | 14,384,271 |
| Fuel and stop signal | 1 | 25,613,458 | 15,574,499 |
| Stop signal | 4 | 24,726,520 | 14,673,768 |
| Fuel and stop signal | 4 | 25,904,231 | 15,863,059 |

Each pair kept identical typed answers and complete governor receipts.
Allocation calls and requested, retained and peak working bytes were
unchanged in all four pairs. The highest empty control in each configuration
stayed below one percent of the lowest measured workload sample. These counts
cover this resident query shape, not other predicates or elapsed time.

Bounded row loops use at least 64 rows per block and approximately 64 blocks
per worker when the input is large enough. Only finite fuel or scratch headroom
selects those blocks; stop-only and bookkeeping-only loops use normal chunks.
The compact charge log keeps each deferred entry at 24 bytes. The 64-row setting
puts requested bytes and peak memory below main in all tested numeric fuel and
scratch lanes at 1, 4 and 32 workers. It trades block setup against shorter-lived
worker allocations; both quantities are reported.

Grouped output now retains the original ordered worker buffers until fallible
typed admission consumes them. It avoids a full concatenated minted-row buffer;
checked sizing, first-error selection and ordered governor replay still use
their existing homes. Oversized input buffers are released rather than retained
in the result.

Against the flat-minted-buffer baseline, the 5,000-group numeric fixture requests
399,904, 399,592 and 396,904 fewer bytes per ungoverned query at 1, 4 and 32 workers.
Every numeric governor lane reduces requested bytes with identical retained
bytes and unchanged or lower median allocation-call counts. Original worker
capacity overlaps parent admission, so peak memory is an explicit tradeoff:
numeric median peak changes range from -329,780 to +259,096 bytes, with a largest
relative increase of 1.69%. Numeric instruction changes range from approximately
-0.016% to +0.082%. The public BIND controls preserve all four allocation
quantities; their instruction changes range from approximately -0.084% to
+0.365%. All quantities come from instruction and allocation measurements with
ten samples per lane, complete typed answers and governor receipts.

The hash-workload frontend projects the current testkit into each selected
production source graph. Its manifest generator binds the testkit hash dependency
to that same graph, and its receipt records the tooling identity. This lets
`--source` select revisions predating the shared counter without introducing a
second counter implementation or changing their production sources.

Schema 2 `estimates.json` records explicit count units, raw totals, calls per
sample, workers, selected-query/dataset/answer identity, retention boundary,
and bootstrap seed. Estimates are per production call; raw totals remain
available. Legacy elapsed records retain schema 1 and unit `ns`. CountReport
comparisons refuse different units, work counts, worker counts, fixtures, or
boundaries. Compare matching full governor receipts across artifacts as well.
Relative comparisons require positive baseline samples; signed or zero-baseline
retained-byte changes must be reported as absolute changes. These instruction
and allocation observations do not establish latency.

### Native benchmark inventory

This table documents 40 of the 164 `[[bench]]` targets registered across the
workspace's `Cargo.toml` files; the prose list above narrates most of them. It
is not a claim of completeness: `cargo bench -p <crate> --bench <name>` reaches
every registered target whether or not it has a row here.

| Bench | What it measures |
| --- | --- |
| `crates/rdf-core/benches/ir_layout.rs` | AoS / SoA / predicate-adjacency IR layout trade-offs (latency, allocations, peak RSS). |
| `crates/rdf-core/benches/dataset_state_digest.rs` | Complete-state identity construction over ten fixed native shapes; fixture preparation is outside timing, and no existing identity path changes. |
| `crates/rdf-core/benches/view_relabel.rs` | Canonical relabelling of a delta view: freeze-then-relabel against `canonical_relabel_view` over the view; report-only. |
| `crates/rdf-core/benches/view_relabel_alloc.rs` | Allocation count, requested and peak bytes of the same two paths in a counting-allocator process. |
| `crates/rdf-core/benches/mutable.rs` | Copy-on-write mutation paths on the immutable IR, and snapshot publication with named-graph enumeration (`mut_snapshot_graphs`): removals spread over many graphs, a `DROP` of a one-quad graph beside a large annotated base, and repeated snapshots after a `DROP` of a large graph; a mutable-layer declared graph drained row by row at 1k and 10k rows (`mut_declared_graph_removal`); empty graph creation, last-row removal, clearing and explicit withdrawal in implicit and remembered modes (`mut_graph_slots`); and snapshot publication of a delta of 1k, 20k and 200k added rows, retention check and freeze included (`snapshot_with_delta`). |
| `crates/rdf-core/benches/intern_content_id.rs` | Extra intern-time cost when content-addressing is enabled: prefix-miss baseline, prefix-hit decode, and side-table insert. |
| `crates/rdf-core/benches/pack_index_compare.rs` | Exact bytes, build latency, and unbound-subject query latency for the shipped FoQ posting indexes vs. a non-shipped bitmap wavelet matrix over the same pack adjacency. |
| `crates/purrdf/benches/purremb.rs` | Full validation and resident reopen over a 16,384 x 384 single-precision Matryoshka matrix; target/row/prefix access, exact and coarse-prefix/full-prefix top-10 retrieval, canonical streaming output, a 4,096 x 128 double-precision matrix, and a one-million-chunk hierarchy. |
| `crates/purrdf/benches/purremb_alloc.rs` | Allocation calls, requested bytes, retained-byte deltas, and live-byte high-water deltas for PURREMB fixture construction, verification, and streaming. |
| `crates/rdf-core/benches/csv.rs` | `purrdf_core::csv` throughput over 1 MiB inputs: an SSSOM-shaped TSV body read and written under `Dialect::SSSOM_TSV`, and a CSVW-shaped CSV table (quoted cells with commas, doubled quotes and line breaks) read by `Reader` and by `read_table`, and written. |
| `crates/rdf/benches/native_codecs.rs` | Throughput of the native Turtle, TriG, N-Triples, N-Quads, RDF/XML, and JSON-LD serializers/parsers; JSON-LD context compilation and expanded/caller/derived modes are reported separately. |
| `crates/rdf/benches/projections.rs` | Graph, tabular, dataset-description, and research-object mapping/carrier throughput plus LPG scope and materialized-package/direct-sink allocation comparisons over deterministic fixtures. |
| `crates/sparql-algebra/benches/tokenize.rs` | Lexer throughput on long IRI bodies, escaped string literals, and comment tails. |
| `crates/shex/benches/pattern_validate.rs` | Shared-valid, shared-invalid and distinct-pattern validation under compatibility and both dated native XPath laws, with cold calls and reused validators under current finite limits. |
| `crates/sparql-eval/benches/query_eval.rs` | End-to-end SPARQL SELECT latency including BGP joins, filters, and aggregates. |
| `crates/sparql-eval/benches/numeric_eval.rs` | End-to-end SPARQL numeric evaluation over 20,000 rows: in-range `xsd:integer`/`xsd:decimal` arithmetic in a `FILTER` and under `SUM`, whole-relation `ORDER BY`, `SUM`/`AVG` and constant comparisons (`numeric_eval_in_range`); a forty-digit column through `×`, `SUM`, `AVG` and `ORDER BY`, and six squarings of a hundred-digit integer ungoverned and under a fuel ceiling (`numeric_eval_exact`). |
| `crates/sparql-eval/benches/governed_eval.rs` | Governor cost comparisons and fixed-length paths versus explicit triple expansion over 16, 64, and 256 typed-endpoint chains. The linear-path cases prepare outside timing and use a fresh engine per sample, measuring planning plus execution with cold join-order caches; projected answers and their order must agree before sampling. |
| `crates/sparql-eval/benches/cost_based_bgp_planner.rs` | Planner regression watch: cost-based BGP ordering vs. the retired structural heuristic. |
| `crates/sparql-eval/benches/exists_decorrelation.rs` | `FILTER NOT EXISTS` inner-pattern re-evaluation and index-rebuild cost with/without memoization; nested correlated `FILTER EXISTS` cost by nesting depth. |
| `crates/sparql-eval/benches/path_range.rs` | A large exact range over coprime cycles, `partOf+` over 2,000 and 20,000 parts with a constant start, alone and beside a triple pattern, one start or end bound by another pattern, and every start or end bound. The fan has 4,095, 16,383 or 100,000 predecessors and four copies of each start in the repeated case. |
| `crates/sparql-eval/benches/lateral_service.rs` | `SERVICE ?g` LATERAL substitute-and-forward cost as the number of distinct endpoint bindings grows. |
| `crates/sparql-eval/benches/graph_constant_membership.rs` | Addressing named graphs by constant over 10,000 graphs: a graph that exists (`GRAPH <g> { ?s ?p ?o }`, one row), a phantom IRI that names no graph (no row), and one membership probe per row of `?s ?p ?o LATERAL { GRAPH ?o { ... } }`, on the frozen dataset, a delta snapshot, a composite view and a pack. |
| `crates/shapes/benches/graph_membership.rs` | The `LATERAL { GRAPH ?o { ... } }` membership-probe shape over 10,000 named graphs read through the SHACL data view, on a native source and a mutation snapshot. |
| `crates/shapes/benches/pattern_validate.rs` | Compatibility and both dated native XPath laws over matched shapes and literals, cold and warm native programs under current finite limits, plus long-literal pattern neighbors. |
| `crates/shapes/benches/validate.rs` | SHACL Core validation latency plus JSON Schema/LinkML → SHACL import/lowering throughput and allocation traffic on deterministic fixtures. |
| `crates/shapes/benches/schema_surface.rs` | canonical-identity-keyed shaped-only compilation and sparse/dense/restricted/shared-restriction ontology-complete class/property relation, class-expression manifest, and JSON Schema/OpenAPI emission, up to a 4,000-deep subclass chain and a 50,000-class tree. |
| `crates/shapes/benches/schema_surface_alloc.rs` | Allocation calls, requested, retained and peak bytes of the schema coverage relation on a generated ontology of 2,132 classes, 814 properties and 3,258 restrictions fanned out over a class tree: the dense report, the sparse report, the relation-only build, and a dense request refused by a memory limit. |
| `crates/shapes/benches/srl_closure.rs` | SPARQL 1.2 RL transitive closure: parse-and-check of the closure program, then `srl::infer` over chains of 16, 64, and 128 `:link` edges, asserting the `n(n + 1)/2` inferred triples. |
| `crates/shapes/benches/rules_base_load.rs` | Allocation calls, requested and peak bytes, and time over base graphs of 100,000 and 300,000 triples: validation without the rules regime and with a rule that reads no base triple, and a join over a tenth of the base graph that derives nine tenths of its size, once as new triples and once as triples it holds. |
| `crates/shapes/benches/shacl_product_reuse.rs` | Prepared-shapes product phases reported separately: cold parse-and-prepare, producer encode, structural open, memo admit, memo-free rebuild, the reusable class-catalog derivation, per-dataset binding, and evaluation. Report-only; no ratio or threshold is asserted. |
| `crates/shapes/benches/shacl_product_alloc.rs` | Allocation calls, requested bytes, retained-byte deltas, and live-byte high-water deltas for those same prepared-shapes-product phases, plus the encoded artifact's byte length. |
| `crates/shapes/benches/shared_views.rs` | Native/shared view validation and named-graph view construction; matched compatibility/complete Core and SELECT cold binding and warm reporting over 128 focus nodes, with product restoration outside cold-bind timing. |
| `crates/entail/benches/chase.rs` | RDFS materialization scaling on subclass chains, measured through the whole `materialize` path: clause-program lowering plus `purrdf-datalog`'s semi-naive fixpoint. |
| `crates/entail/benches/classify.rs` | OWL-Direct classification latency over a synthetic `EL` terminology at three signature sizes; classification cost is superlinear in the signature rather than the axiom count. |
| `crates/gts/benches/authoring.rs` | GTS container authoring: append, hash, and CBOR-log construction throughput. |
| `crates/gts/benches/v2_native_snapshot.rs` | Native snapshot writer workspace, physical requests, decoded bytes and output allocations across page sizes and quad orders. |
| `crates/rdf-wasm/benches/query_engine_reuse.rs` | Binding-level SELECT overhead for reused package-root `QueryEngine` instances vs. fresh construction. |
| `crates/iri/benches/parse.rs` | `purrdf_iri::parse` component validation across scheme, authority, path, query, and fragment classes. |
| `crates/sparql-eval/benches/regex_eval.rs` | Constant REGEX/REPLACE and per-row unique patterns over matched 1,000- and 10,000-row fixtures under compatibility and both dated native laws; compatibility literal-prefilter costs on long inputs. |
| `crates/lex/benches/scan.rs` | `purrdf_lex` byte-class scanners (`WS` trivia, `IRIREF` body, JSON string body, XML egress) over long and token-sized runs, and `purrdf_lex::json_escape` in its four spellings over clean and stop-dense text. |
| `crates/xsd/benches/exact.rs` | `purrdf_xsd::exact`: 1,024 integer and decimal `+`, `×`, `÷`, parse-and-render and `to_f64` operations inside `i128` through the tower and current `XsdValue` operators (`xsd_exact_small`); one `+`, `×`, `div_rem`, scale-18 decimal division, parse-and-render and `to_f64` at 40, 400, 4,000 and 40,000 digits (`xsd_exact_growth`); original schoolbook/Karatsuba rows whose width parameters count nine-digit groups, plus appended 160,000/320,000/640,000-digit transform-range products and standalone cached-power renders (`xsd_exact_karatsuba`); 1,024 exact products with inline coefficients whose scales sum to eighteen and to twenty (`scale18` and `scale20`) (`xsd_exact_fine_products`). |

### PURREMB companion format

The shared `crates/purrdf/benches/support/purremb.rs` module constructs three
deterministic fixtures without RNG, wall-clock values, local paths, or
process-specific canonical input. The timed and allocation processes consume
the exact same builders:

- a 16,384-row x 384-coordinate single-precision matrix (27,267,328-byte artifact)
  with one stored matrix and raw-32, deterministic-L2-64, and
  deterministic-L2-384 Matryoshka spaces;
- a 4,096-row x 128-coordinate double-precision matrix (4,722,368-byte artifact)
- exactly 1,000,000 digest-only chunk subjects distributed across 4,096
  retained document shards (217,642,688-byte artifact).

The single-precision coordinates are a pure function of each `TargetId`. Coordinates
after position 64 are correlated with the leading 64 coordinates, giving the
fixture a deliberate nested-space shape. The retrieval comparison excludes the
query row, obtains 128 candidates by an exact scan of the normalized
64-coordinate prefix, and reranks those candidates in the normalized
384-coordinate space. It reports recall@10 against an exact full-space top 10.
This measures the two-stage access pattern, not an ANN implementation: opaque
ANN engines and their quality remain outside the format.

“Full validation” times the complete structural-open, section/root hashing,
typed-identity, finite-scalar, and projection-recomputation path. The bytes are
already resident and the harness does not flush the operating-system page
cache, so this is a cold-validation-code-path proxy, not disk or object-store
latency. “Resident prevalidated reopen” applies a certificate to the same
immutable allocation and still performs structural validation. The streaming
measurement preallocates its output buffer and clones typed input during
the harness's untimed batch setup; the timed operation includes canonical
metadata encoding, layout, matrix streaming, all integrity/projection hashes,
and backpatching. A setup assertion requires its bytes to equal the unordered
builder output exactly.

Timed samples run in `purremb` with the normal process allocator. The
separate `purremb_alloc` executable installs a counting allocator and reports
allocation calls, cumulative requested bytes, retained-byte deltas, and the
maximum live-byte delta observed during selected operations. Keeping the
processes separate prevents the allocator's atomic accounting from changing the
timed workloads. “Peak working bytes” is an in-process allocator high-water
observation, not peak RSS, mapped-file residency, kernel page cache, or a memory
budget. Structural `EmbeddingView::from_bytes` remains borrowed; full
relation-completeness verification intentionally builds temporary relation
catalogs for the million-chunk fixture. The streaming observation includes the
27.3 MB caller-owned `Vec` sink; matrix processing itself retains one row buffer
and its digest states, and a file or network sink need not retain output bytes.

Run the exact fixtures, a timed short sample, or a reduced-catalog smoke pass
with:

```sh
cargo bench -p purrdf --bench purremb --locked -- --test
cargo bench -p purrdf --bench purremb --locked -- --quick
cargo bench -p purrdf --bench purremb_alloc --locked
PURREMB_CATALOG_SUBJECTS=10000 \
  cargo bench -p purrdf --bench purremb --locked -- --test
PURREMB_CATALOG_SUBJECTS=10000 \
  cargo bench -p purrdf --bench purremb_alloc --locked
```

The environment override is for local smoke testing only. Reported results use
the one-million default.

#### Representative PURREMB result

This `--quick` snapshot was measured on 2026-07-17 with rustc 1.96.1, Linux
7.1.3, and an AMD Ryzen AI MAX+ 395 (16 cores / 32 threads). The host reports
768 KiB L1d, 512 KiB L1i, 16 MiB L2, and 64 MiB L3 in aggregate. The 27.3 MB
single-precision artifact fits within aggregate L3. The 217.6 MB chunk catalog
exceeds that capacity. Both were resident in process memory. Values are Criterion point estimates
from one report-only run and are rounded. Sub-nanosecond target-by-row timing is
an optimized tight-loop observation, not an end-to-end request latency.

| Operation | Fixture | Time | Throughput where meaningful |
| --- | --- | ---: | ---: |
| full validation | 16,384 x 384 `f32` | 62.1 ms | 418 MiB/s |
| resident prevalidated reopen | 16,384 x 384 `f32` | 2.10 ms | 12.1 GiB/s |
| target by matrix row | 16,384 targets | 0.599 ns | — |
| target by `TargetId` | 16,384 targets | 35.3 ns | — |
| raw 32-coordinate prefix borrow | `f32` | 4.76 ns | — |
| deterministic-L2 64-coordinate prefix iteration | `f32` | 258 ns | — |
| native aligned 384-coordinate row borrow | `f32` | 2.05 ns | — |
| exact normalized 384-coordinate top-10 scan | 16,384 rows | 12.7 ms | 1.29 Mrow/s |
| exact 64-prefix candidates + 384-prefix top-10 rerank | 16,384 rows, 128 candidates | 5.90 ms | 2.77 Mrow/s |
| canonical streaming write | 27,267,328 bytes | 72.5 ms | 359 MiB/s |
| full validation | 4,096 x 128 `f64` | 7.78 ms | 579 MiB/s |
| native aligned 128-coordinate row borrow | `f64` | 1.54 ns | — |
| target by `TargetId` | 1,000,000 chunks | 42.1 ns | — |
| one document's relation range | 1,000,000 chunks / 4,096 documents | 497 ns | — |

The correlated synthetic Matryoshka fixture reported recall@10 = 1.000 after
64-coordinate retrieval and 384-coordinate reranking. That result demonstrates
the guard-correct two-stage path for this generator; it is not a model-quality
claim and must not be generalized to independently trained or uncorrelated
embeddings.

Representative allocator observations from the companion allocation process on
the same revision and host:

| Operation | Allocation calls | Requested bytes | Retained bytes | Peak working bytes |
| --- | ---: | ---: | ---: | ---: |
| build verified `f32` fixture plus retained input rows | 147,746 | 123,609,845 | 54,793,658 | 82,063,846 |
| full verification of relation-free `f32` fixture | 2 | 48 | 0 | 40 |
| complete canonical streaming write | 133 | 35,939,982 | 27,267,328 | 32,777,324 |
| build verified `f64` fixture | 37,113 | 17,756,475 | 4,722,368 | 9,447,684 |
| build one-million-chunk catalog | 5,028,985 | 1,895,285,731 | 217,642,688 | 548,434,988 |
| full verification of one-million-chunk catalog | 22 | 210,884,640 | 0 | 139,581,696 |

These observations are report-only. They establish reproducible workloads and
make regressions visible; they do not impose latency, throughput, recall, or
memory thresholds.

### Vector retrieval on an independent corpus

`make vector-lane` measures nearest-neighbour retrieval on data PurRDF did not
produce. The corpus is the ANN-Benchmarks `glove-25-angular` set: 1,183,514
GloVe Twitter word vectors of 25 `f32` coordinates, 10,000 held-out queries and
the producer's exhaustive top-100 (`neighbors`, `distances`) under the angular
metric. Its pins (URL, whole-file SHA-256, and SHA-256 of each raw
little-endian array as `h5dump -b LE` writes it) are committed in
`crates/bench/pins/glove-25-angular.json` and recorded in `PROVENANCE.md`. The
lane fetches the file with `curl` into an ignored arena under `target/`,
extracts the four arrays with the host `h5dump`, and refuses any digest that
differs from the pin; no HDF5 is parsed in Rust. It is report-only, outside
`make check`, and needs the network, `curl` and `h5dump`.

```sh
make vector-lane                                   # all 10,000 queries
make vector-lane VECTOR_MAX_QUERIES=200            # smoke run
make vector-lane VECTOR_ARENA=/big/arena VECTOR_OUT=/big/report
```

What the lane does, in order:

1. Writes the 1,183,514 train rows to a PURREMB artifact whose target
   identifiers are the train row index (PURREMB orders rows by target
   identifier, so artifact order is a permutation of the producer's), reopens
   and verifies it, decodes every row's identifier back out of the retained
   identity bytes, and requires each decoded row's stored coordinates to equal
   the producer's train row bit for bit. The artifact declares a two-prefix
   Matryoshka family (12 and 25 coordinates) under the cosine metric.
2. Qualifies the exhaustive scan against the producer's ground truth. The scan
   is the shipped batch kernel and `(distance, row)` total order of the exact
   nearest-neighbour relation, called on the 10,000 held-out queries because
   that relation seeds a search from a stored row and a held-out query is not
   one. The scan searches to depth 101 so the row beyond the 100th is visible,
   and is graded at 100. Every disagreement in the two top-100 sets is
   classified. The two lists hold the same number of rows, so each row only one
   list holds is judged against the rows the other list holds in its place. A
   row the producer lists and the scan scores strictly inside its own cutoff is
   a real miss, whatever else holds: the scan is exhaustive in its own
   arithmetic. Otherwise a row at the cutoff of the list that left it out is an
   exact tie (its exact distance equals one of theirs bit for bit) or a near-tie
   (within a tolerance of 4 x (25 + 2) x 2^-24, from the rounding of a
   single-precision dot product, two norms, a quotient and a subtraction). The
   rest are arithmetic-mode differences (the producer's stored distance cannot
   be reproduced within the tolerance, or a scan-only row lies beyond the
   producer's cutoff) or producer-side differences. A real miss fails the lane,
   as does any disagreement with an independent plain double-precision loop
   that ranks by a full sort. That loop runs on every query whose ordered list
   differs from the producer's and on every hundredth query. Ties are reported,
   not failed.
3. Measures, on the same rows and queries, the exact scan, HNSW
   (`M` 16, `M0` 32, `ef_construction` 200, `ef_search` swept over six values;
   one graph, each `ef_search` a distinct index identity) and prefix/rerank
   (exact scan of the leading 12 coordinates for 200, 1,000 or 5,000
   candidates, exact rerank on all 25). GloVe is not a Matryoshka model, so
   prefix/rerank is an experimental control. The control corpus is 1,183,514 x
   25 uniform vectors in [-1, 1) and 10,000 queries from the seeded SplitMix
   stream in `purrdf_hash::mix`, graded against its own exact scan with the
   same parameters.
4. Recomputes the distance of every returned identifier from the producer's own
   row and requires the reported bits, the exact scan's 101st row included; a
   mismatch fails the lane.

Recall here is nearest-neighbour recall against exhaustive ground truth. Judged
relevance is not measured: the corpus has no query or document judgments, so
nothing in this section is a relevance claim.

#### Representative vector-lane result

Measured 2026-12-18T13:52:35Z on an AMD RYZEN AI MAX+ 395 (32 hardware
threads, about 94 GiB memory) under Linux 7.3.8, `release` profile, rustc
1.102.0-nightly (2026-11-16). The exhaustive scan ran on the `Avx512f` dispatch
path under the `binary64-lane16-tree-v1` arithmetic. Latency is one query at a
time on one thread (HNSW over all 10,000 queries; exact scan and prefix/rerank
over every fiftieth, 200 queries); results come from the worker pool. Search
peak is the process high-water mark during that row's own search pass, reset
before it, with any index resident; build peak is the high-water mark from the
start of the HNSW graph build through its serialization. Timings are
single-host samples and report-only.

GloVe (`glove-25-angular`), 10,000 queries, recall against the producer's
top-100 (R@1, R@10, R@100):

| Path | Parameters | Candidate depth | R@1 | R@10 | R@100 | Evaluations per query | p50 / p90 / p99 / max (ms) | Index MiB | Build s | Build peak MiB | Search peak MiB |
| --- | --- | ---: | ---: | ---: | ---: | ---: | --- | ---: | ---: | ---: | ---: |
| exact scan | every row | 1,183,514 | 1.0000 | 1.0000 | 1.0000 | 1,183,514 | 29.00 / 43.63 / 70.24 / 74.55 | 0.0 | 0.0 | 0 | 2,299 |
| HNSW | `ef_search` 16 | 16 | 0.8408 | 0.7994 | 0.1576 | 551 | 0.14 / 0.21 / 0.39 / 3.60 | 634.7 | 133.8 | 4,016 | 3,389 |
| HNSW | `ef_search` 64 | 64 | 0.9533 | 0.9388 | 0.6328 | 1,356 | 0.35 / 0.51 / 0.86 / 2.13 | 634.7 | 133.8 | 4,016 | 3,404 |
| HNSW | `ef_search` 128 | 128 | 0.9786 | 0.9708 | 0.9291 | 2,293 | 0.61 / 0.82 / 1.21 / 2.95 | 634.7 | 133.8 | 4,016 | 3,423 |
| HNSW | `ef_search` 256 | 256 | 0.9896 | 0.9865 | 0.9668 | 3,967 | 1.13 / 1.50 / 2.08 / 8.31 | 634.7 | 133.8 | 4,016 | 3,462 |
| HNSW | `ef_search` 512 | 512 | 0.9956 | 0.9938 | 0.9855 | 6,926 | 2.19 / 3.07 / 4.32 / 16.20 | 634.7 | 133.8 | 4,016 | 3,541 |
| HNSW | `ef_search` 1024 | 1,024 | 0.9973 | 0.9966 | 0.9934 | 12,097 | 4.20 / 5.83 / 8.06 / 15.42 | 634.7 | 133.8 | 4,016 | 3,694 |
| prefix/rerank (control) | 12 of 25 coordinates | 200 | 0.6490 | 0.4449 | 0.2031 | 1,183,714 | 11.88 / 13.15 / 14.55 / 15.39 | 0.0 | 0.0 | 0 | 3,315 |
| prefix/rerank (control) | 12 of 25 coordinates | 1,000 | 0.8492 | 0.7155 | 0.4688 | 1,184,514 | 15.98 / 25.83 / 52.39 / 786.25 | 0.0 | 0.0 | 0 | 3,108 |
| prefix/rerank (control) | 12 of 25 coordinates | 5,000 | 0.9568 | 0.9032 | 0.7661 | 1,188,514 | 23.94 / 29.35 / 31.48 / 32.40 | 0.0 | 0.0 | 0 | 3,436 |

Uniform control, same shape and parameters, recall against its own exact scan:

| Path | Parameters | Candidate depth | R@1 | R@10 | R@100 | Evaluations per query | p50 / p90 / p99 / max (ms) | Index MiB | Build s | Build peak MiB | Search peak MiB |
| --- | --- | ---: | ---: | ---: | ---: | ---: | --- | ---: | ---: | ---: | ---: |
| exact scan | every row | 1,183,514 | 1.0000 | 1.0000 | 1.0000 | 1,183,514 | 21.61 / 24.53 / 32.65 / 35.81 | 0.0 | 0.0 | 0 | 3,356 |
| HNSW | `ef_search` 16 | 16 | 0.8097 | 0.6860 | 0.1600 | 714 | 0.17 / 0.22 / 1.50 / 36.01 | 634.7 | 192.6 | 3,671 | 3,043 |
| HNSW | `ef_search` 64 | 64 | 0.9819 | 0.9446 | 0.6397 | 1,946 | 0.49 / 0.59 / 0.96 / 10.65 | 634.7 | 192.6 | 3,671 | 3,057 |
| HNSW | `ef_search` 128 | 128 | 0.9973 | 0.9884 | 0.9123 | 3,530 | 0.70 / 0.96 / 1.20 / 14.19 | 634.7 | 192.6 | 3,671 | 3,054 |
| HNSW | `ef_search` 256 | 256 | 0.9997 | 0.9987 | 0.9779 | 6,496 | 1.22 / 1.71 / 2.00 / 34.36 | 634.7 | 192.6 | 3,671 | 2,986 |
| HNSW | `ef_search` 512 | 512 | 1.0000 | 0.9999 | 0.9969 | 11,909 | 3.10 / 4.77 / 10.26 / 839.22 | 634.7 | 192.6 | 3,671 | 2,708 |
| HNSW | `ef_search` 1024 | 1,024 | 1.0000 | 1.0000 | 0.9998 | 21,583 | 6.50 / 8.96 / 10.68 / 284.73 | 634.7 | 192.6 | 3,671 | 2,254 |
| prefix/rerank (control) | 12 of 25 coordinates | 200 | 0.3084 | 0.1702 | 0.0747 | 1,183,714 | 15.15 / 19.22 / 20.25 / 21.17 | 0.0 | 0.0 | 0 | 2,845 |
| prefix/rerank (control) | 12 of 25 coordinates | 1,000 | 0.6537 | 0.4409 | 0.2344 | 1,184,514 | 17.72 / 24.74 / 44.32 / 223.69 | 0.0 | 0.0 | 0 | 2,854 |
| prefix/rerank (control) | 12 of 25 coordinates | 5,000 | 0.9252 | 0.7968 | 0.5590 | 1,188,514 | 21.87 / 27.20 / 34.60 / 37.23 | 0.0 | 0.0 | 0 | 3,329 |

An HNSW search returns at most `ef_search` rows, so recall at 100 is bounded by
`ef_search` / 100 below 100; the rows at `ef_search` 16 and 64 are short answers,
not misranked ones. Evaluations count distance computations; prefix/rerank
counts the 12-coordinate scan of every row plus the rerank. The tie-tolerant
recall columns in the report (a returned row counts when its distance is within
the tolerance of the truth's k-th distance) differ from these by at most 0.0003.

Exact scan against the producer, 10,000 queries: 9,992 identical ordered lists,
9,999 identical sets. One query has disputed rows (two rows, one swap at the
100th boundary): two near-ties and no exact tie. There are no
arithmetic-mode differences, no producer-side differences and no real misses.
The largest gap between a producer-stored distance and the scan's distance for
the same row is 3.47e-8, against a tolerance of 6.44e-6. All 108 cross-checked
queries agree with the independent loop. Queries whose k-th and (k+1)-th exact
distances are within the tolerance (none are bit-equal): 6 at k=1, 32 at k=10
and 298 at k=100; the uniform control has 3, 22 and 179. Every one of the
returned identifier on every path (up to 1,010,000 for the exact scan, which
returns 101 rows per query, and 1,000,000 for each other path) mapped back to its
train row and reproduced its reported distance bit for bit.

Whole lane: 1,248.9 s wall time, including a release build and a cached,
digest-verified corpus; 4.0 GiB peak resident set.

### SHACL validation hot paths

The `shared_views` target also measures `shacl_complete_reports`: eight matched
cases for compatibility and complete reports, each with Core and SELECT
fixtures. The input has 128 target nodes in a named graph with RDF 1.2 statement
annotations. Both warmed bindings assert 128 results before timing. Cold binding
starts from an admitted prepared product; product restoration is untimed setup, and the
complete bind includes reconstruction of its source-occurrence metadata. Warm
report cases reuse their bound views and context. These rows measure the cost of
requested provenance, with no asserted speedup or timing threshold:

```sh
cargo bench --locked -p purrdf-shapes --bench shared_views -- shacl_complete_reports
```

The `validate` benchmark contains these deterministic SHACL workloads:

| Group | Fixed fixture and measured boundary |
| --- | --- |
| `shacl_validate/corpus_all` | All 73 committed first-party conformance cases, including text ingestion, shapes parsing, target resolution, constraint evaluation, and report assembly. |
| `shacl_focus_core` | 512, 1,024, 2,048, 3,000, 100,000, and 1,000,000 target nodes. Each node contributes four quads; the shapes exercise a 40-level asserted subclass hierarchy, pattern, datatype, and class constraints. |
| `shacl_focus_closed` | 512, 4,096, and 65,536 conforming target nodes under a `sh:closed` node shape with five simple-predicate property shapes carrying `sh:minLength`, `sh:maxLength`, `sh:nodeKind`, `sh:languageIn` and `sh:datatype`; every node also carries `rdf:type`, admitted only through `sh:ignoredProperties`, so the closed permitted-set probe runs on every outgoing triple of every focus node. |
| `shacl_focus_sparql` | 64, 512, and 4,096 target nodes with two quads per node and a caller-declared SHACL-SPARQL function. |
| `shacl_focus_unique_values_for` | 512, 4,096, and 65,536 conforming target nodes with three quads per node under `sh:uniqueValuesFor ( ex:notation ex:scheme )`, the cross-focus component whose verdict for one node depends on every other target node. The target set is grouped by value tuple once per validation, so the per-node cost is expected to stay flat across the sweep. |
| `shacl_focus_target_where` | 512, 4,096, and 65,536 target nodes, each with a notation, beside as many unrelated nodes, under `sh:targetWhere` in two resolutions: `narrowed`, where the where shape's `sh:class` bounds the candidates to the class's instances, and `full_scan`, the same condition behind a one-member `sh:or` the narrowing does not look inside, which checks every node of the graph against the shape. |
| `shacl_focus_computed_values` | 512, 4,096, and 65,536 conforming target nodes under one property shape with `sh:minCount 1` and `sh:datatype xsd:integer`, whose value nodes come from the path alone (`asserted`, the control every shape without computed values pays), from a `sh:values [ sh:path ex:width ]` node expression evaluated at each focus node (`values`), or from a `sh:defaultValue 1` added where nothing else produced a value (`default`). |
| `shacl_focus_sequence_operators` | 512, 4,096, and 65,536 target nodes, each carrying 8 or 24 `ex:tag` IRIs, under one `sh:expression` evaluated at every focus node whose operand is the node's tags concatenated with themselves: `distinct` keeps the first occurrences, `filter` keeps every member conforming to an IRI-kind shape (duplicates and order included), and `control` evaluates the path alone. The two tag counts sit either side of the length at which `shnex:distinct` stops scanning its output and hashes instead. |
| `shacl_focus_list_components` | 512, 4,096, and 65,536 target nodes whose one `ex:members` value is a SHACL list of 4 or 32 IRIs, under a property shape with `sh:minCount 1` plus one list component: `length` (`sh:minListLength`/`sh:maxListLength`), `unique` (`sh:uniqueMembers true`), or `member_shape` (`sh:memberShape` over an IRI-kind shape), beside a `control` row that constrains the same value node without walking its list. |
| `shacl_focus_closed_by_types` | The `shacl_focus_closed` fixture at the same sizes in its two closures: `closed_true` (`sh:closed true` with `rdf:type` ignored) and `by_types` (`sh:closed sh:ByTypes` on the class itself, whose permitted set is selected per focus node by its `rdf:type` values). |
| `shacl_rules_transitive_closure` | SHACL-AF rules closing an `ex:link` chain of 8, 16, or 32 nodes transitively into `ex:reaches` through `entail_dataset`; every measured iteration asserts the `n(n − 1)/2` inferred quads. |
| `shacl_focus_realtime` | One prepared 1,000,000-node snapshot (4,000,079 quads and 3,000,088 terms), a compatibility focus filter over one node, and id-native prepared requests containing 1, 8, 64, 512, or 4,096 focus nodes. Dataset and shapes preparation stays outside each request's timed loop. |
| `shacl_change_path_contrast` | One 1,000,000-node snapshot carrying both a conforming and a disjoint violating focus population, one binding, and id-native requests of 1, 8, 64, 512, or 4,096 focus nodes from each. Conformance is the only thing that differs between the two rows at a given size, so the deferred-materialization trade — a conforming request costs a constant, a violating one pays per violation — is visible as two columns. The violating side asserts one result per focus node, so a cheap row cannot be a row that stopped producing results. |
| `shacl_shapes_subclass_blank_chain` | `subClassOfInShapesGraph` on, over a shapes graph whose 256, 1,024, or 4,096 IRI classes all sit under one shared chain of as many blank nodes ending at the target class: `shared_chain`, the chain alone, and `cycle`, the chain closed back onto its first blank node. One data node typed with an entry class and missing the required property; every iteration asserts its one result. Measures the shapes-graph subclass supplement validation builds, whose blank-node frontiers are computed once per blank component rather than once per IRI class. |

Run the complete suite, one group, one large bulk case, or the largest bounded
request with:

```sh
cargo bench -p purrdf-shapes --bench validate --locked
cargo bench -p purrdf-shapes --bench validate --locked -- shacl_focus
cargo bench -p purrdf-shapes --bench validate --locked -- shacl_focus_core/1000000
cargo bench -p purrdf-shapes --bench validate --locked -- 'shacl_focus_realtime/prepared_ids/4096'
```

Appending `--test` performs a single-sample smoke run and prints the fixture,
thread, elapsed-time, allocation-call, and requested-byte probe. It is useful for
correctness and allocation inspection, not a substitute for the harness's sampled
estimates.

`PreparedValidator` is the realtime surface. Preparation owns the immutable
projected snapshot and parsed shapes, precomputes class closures and target
identities, and evaluates SHACL-SPARQL targets once. Callers that already hold
the projected snapshot should use `from_projected_dataset` and pass that exact
snapshot's own `FocusId` values — minted by that binding through `term_id` or
`affected_focus_node_ids` — to `validate_focus_node_ids`. The
compatibility focus-filter entry point must enumerate whole target sets before
discarding unrelated nodes and is intentionally retained as a comparison, not
as the realtime path. Publishing an overlay or replacement snapshot requires a
new prepared validator.

The production scheduler preserves serial semantics. At 1,024 or fewer focus
nodes it stays serial. Above that boundary, a multi-threaded build uses
fixed pool chunks with a 64-node minimum and approximately four chunks per worker.
Each chunk evaluates in canonical source order; chunk outputs are reduced in
that same order, so report bytes and the selected earliest hard error do not
depend on worker timing. Canonical focus sorting also stays serial below 4,096
nodes and uses deterministic stable parallel sorting for larger sets. Unit tests
force serial and parallel execution across every corpus case, 2- and 4-worker
pools, several chunk geometries, SHACL-AF user functions, and competing hard
errors; a separate test proves genuine four-worker participation.

The following selected one-operation probes were observed on 2026-07-20 with
rustc 1.97.1, Linux 7.1.4, 32 Rayon workers, and an AMD Ryzen AI MAX+ 395. They
are report-only host observations, rounded from the emitted probes:

| Operation | Earlier baseline | Current observation |
| --- | ---: | ---: |
| Whole-bundle Core validation, 1,000,000 focus nodes | 14.143 s | 339.85 ms |
| SHACL-SPARQL validation, 4,096 focus nodes | 1.892 s | 79.05 ms |
| Prepare the 1,000,000-node projected snapshot | not available | 2.31 ms; 119 allocation calls; 14,940 requested bytes |
| Prepared id-native validation, 4,096 focus nodes | not available | 1.352 ms |
| Compatibility focus filter, one retained node | not available | 266.93 ms |

The comparison records the workload evolution rather than promising a speedup:
reproduce it on the target deployment hardware, with the consumer's actual
shapes and affected-focus expansion, before choosing latency budgets.

### SHACL schema import

The `shacl_schema_import` group constructs a compact, deterministic draft
2020-12 document with 128 classes and 1,024 properties. Its mix covers scalar
facets, finite values, homogeneous arrays, requiredness, closure, and cyclic
local references. Fixture construction and caller-owned namespace/datatype
configuration remain outside the timed loop; the harness measures the complete
JSON parse, validation, ordered lowering, and loss-ledger path.

The `shacl_linkml_import` group derives one canonical LinkML 1.11 document from
the same source fixture before timing begins. It measures native document
validation, class/slot/type traversal, shared schema lowering, and reverse-loss
construction. Both groups assert the imported shape count in their warmup,
allocation probe, and measured loop so a failed or vacuous import cannot appear
as a speedup.

A counting global allocator also prints calls and requested bytes for one
warmed import. Those counters represent cumulative allocation traffic, not
retained or peak memory, and the benchmark is report-only: neither timing nor
allocation output is a CI threshold or performance promise.

The `linkml_slot_emission` group measures the forward name-planning boundary on
matched fixtures with the same class, slot count, requiredness, and constraint
payload. `safe` uses directly representable names, `rename` uses distinct unsafe
locals, and `collision` gives every unsafe local one sanitized stem while a safe
slot owns that stem. Each mode runs at 32, 1,024, and 60,000 slots (near the
65,536 per-class limit). Schema/config construction stays outside the timed
loop; warmup, one-operation allocation probe, and measured loop all assert the
expected rename and collision counts. Throughput is total source slots. The
printed allocation calls/requested bytes are traffic, not retained or peak
memory, and no speedup claim or gate is attached to them.

```sh
cargo bench -p purrdf-shapes --bench validate --locked -- shacl_schema_import
cargo bench -p purrdf-shapes --bench validate --locked -- shacl_schema_import --quick
cargo bench -p purrdf-shapes --bench validate --locked -- shacl_linkml_import
cargo bench -p purrdf-shapes --bench validate --locked -- shacl_linkml_import --quick
cargo bench -p purrdf-shapes --bench validate --locked -- linkml_slot_emission
cargo bench -p purrdf-shapes --bench validate --locked -- linkml_slot_emission --quick
```

### SHACL ontology schema surface

The `shacl_schema_surface` group keeps namespace configuration and parsed RDF
fixtures outside the timed loop. Each iteration measures the complete public
compilation contract: canonical input identities, property catalog, SCC-condensed
OWL/RDFS propagation, anonymous class-expression reading and projection, both
coverage manifests, JSON Schema, and OpenAPI. Eight fixed fixtures distinguish
128 shaped classes with 128 properties, a sparse 256 by 256 ontology relation,
a dense domainless 128 by 256 relation, and the same dense relation with four
anonymous superclass expressions per class (an existential, a universal, a
maximum cardinality, and a disjunction of two minimums), and 1,000 classes each
restricted by an existential on each of four shared, domainless object
properties, the shape that keeps coverage provenance honest: each restriction
axiom is provenance on its own class's rows only, so the work grows linearly
with the classes. The dense and
restricted fixtures differ only in those axioms, so their difference is the
cost of reading, inheriting, classifying, and projecting them. Three large
lanes follow:
- a subclass chain 4,000 deep, each class restricted by a minimum cardinality
  on one property, whose class closure holds 8 million memberships;
- the shared-restriction shape at 16,000 classes;
- a 50,000-class binary tree, the size of the Gene Ontology, each class with an
  existential on each of two properties to a scattered target.

Their measured times grow with the closure and the output, not faster. The
`ontology_schema_emitters` group times each language emitter (GraphQL,
TypeScript, Pydantic, LinkML) over the 400-class tree's compiled schema,
compiled once, untimed: definitions that reference each other in long chains,
on which the Pydantic emitter's negation audit was once exponential. The
restricted, shared-restriction and large fixtures are built inside their own
lanes, untimed, so the other lanes and the empty-filter baseline do not pay for
them. Inputs are
generated deterministically without RNG, time, or filesystem data.

The suite is report-only and carries no latency threshold. Run its compile and
single-sample smoke forms with:

```sh
cargo bench -p purrdf-shapes --bench schema_surface --locked --no-run
cargo bench -p purrdf-shapes --bench schema_surface --locked -- --test
```

### Graph, tabular, dataset-description, and research-object projections

`crates/rdf/benches/projections.rs` builds six deterministic `example.org`
datasets without RNG: a 600-quad general graph, a 12,000-quad graph split evenly
across 20 named graphs, a 600-quad OBO/OWL graph, an 800-quad SKOS source graph,
the 29-quad research-object intersection, and a 10-quad, four-graph VoID source.
The small canonical LPG projection contains 408 nodes plus edges. The large
scope comparison either retains all 20 graphs or scans the same trust boundary
while retaining one 600-quad graph. The harness measures complete
mapping/serialization/parser operations, all four large LPG
materialized-package/direct-sink pairs, mapped and bounded-CONSTRUCT DCAT RDF
archive generation over the research fixture, and VoID archive generation;
fixture construction and strict profile-config parsing stay outside timed
loops. A counting global allocator also reports calls and requested bytes for
representative single operations. Attached RO-Crate write/read cases include
payload validation, metadata, preview, canonical USTAR construction, and strict
lift validation. Those counts are cumulative allocation traffic, not retained
or peak memory.

Run it with:

```sh
cargo bench -p purrdf-rdf --bench projections --locked
cargo bench -p purrdf-rdf --bench projections --locked -- --quick
```

The following `--quick` snapshot was measured on 2026-07-16 with rustc 1.96.1,
Linux 7.1.3, and an AMD Ryzen AI MAX+ 395. Values are Criterion point estimates
from one report-only run and are rounded; they are observations, not gates or
performance promises.

| Operation | Input/output elements | Time | Throughput |
| --- | ---: | ---: | ---: |
| RDF → canonical LPG | 600 quads | 3.44 ms | 174 Kquad/s |
| generic CSV write | 408 nodes + edges | 2.00 ms | 204 Kelem/s |
| generic CSV read | 408 nodes + edges | 4.77 ms | 85.5 Kelem/s |
| Neo4j CSV write | 408 nodes + edges | 2.62 ms | 156 Kelem/s |
| Neo4j CSV read | 408 nodes + edges | 6.10 ms | 66.9 Kelem/s |
| openCypher write | 408 nodes + edges | 4.73 ms | 86.3 Kelem/s |
| openCypher read | 408 nodes + edges | 9.66 ms | 42.2 Kelem/s |
| GraphML write | 408 nodes + edges | 4.73 ms | 86.2 Kelem/s |
| GraphML read | 408 nodes + edges | 14.4 ms | 28.3 Kelem/s |
| exact CSVW write | 600 quads | 1.79 ms | 335 Kquad/s |
| exact CSVW read | 600 quads | 3.36 ms | 179 Kquad/s |
| OBO Graphs view | 600 quads | 611 µs | 982 Kquad/s |
| SKOS view | 800 quads | 1.41 ms | 569 Kquad/s |
| research-object common model | 29 quads | 27.59 µs | 1.051 Mquad/s |
| Croissant 1.1 write | 29 quads | 32.94 µs | 881 Kquad/s |
| Croissant 1.1 read | 29 quads | 69.83 µs | 415 Kquad/s |
| RO-Crate 1.3 write | 29 quads | 38.25 µs | 758 Kquad/s |
| RO-Crate 1.3 read | 29 quads | 72.14 µs | 402 Kquad/s |
| DataCite 4.6 write | 29 quads | 29.63 µs | 979 Kquad/s |
| DataCite 4.6 read | 29 quads | 45.34 µs | 640 Kquad/s |
| DCAT 3 write | 29 quads | 68.16 µs | 425 Kquad/s |
| DCAT 3 read | 29 quads | 115.38 µs | 251 Kquad/s |
| Frictionless Data Package v1 write | 29 quads | 31.69 µs | 915 Kquad/s |
| Frictionless Data Package v1 read | 29 quads | 60.43 µs | 480 Kquad/s |

Representative one-operation allocation traffic from the same run:

| Operation | Allocation calls | Requested bytes |
| --- | ---: | ---: |
| RDF → canonical LPG | 49,106 | 4,819,500 |
| generic CSV write | 29,893 | 2,841,024 |
| generic CSV read | 67,092 | 6,577,230 |
| exact CSVW write | 22,695 | 2,616,210 |
| exact CSVW read | 39,960 | 4,307,718 |
| OBO Graphs view | 17,295 | 2,328,323 |
| SKOS view | 38,273 | 4,129,381 |
| research-object common model | 898 | 81,277 |
| Croissant 1.1 write | 1,039 | 102,291 |
| Croissant 1.1 read | 2,437 | 277,705 |
| RO-Crate 1.3 write | 1,111 | 110,849 |
| RO-Crate 1.3 read | 2,637 | 294,742 |
| DataCite 4.6 write | 1,017 | 100,560 |
| DataCite 4.6 read | 1,493 | 216,383 |
| DCAT 3 write | 2,109 | 261,230 |
| DCAT 3 read | 3,524 | 435,850 |
| Frictionless Data Package v1 write | 1,025 | 99,013 |
| Frictionless Data Package v1 read | 2,183 | 259,794 |

The native dataset-description slice was measured separately on 2026-07-19
with rustc 1.97.1, Linux 7.1.4, and the same AMD Ryzen AI MAX+ 395. The
production archive path includes mapping or CONSTRUCT evaluation, native Turtle
serialization, package validation, and canonical USTAR encoding. Strict config
parsing remains outside the timed loop. The mapped and CONSTRUCT cases scan the
29-quad research-object source; the VoID case scans its 10 quads across the
default, data, alignment, and metadata graphs. Throughput is normalized to
source quads, while VoID's input limit additionally charges named-graph and RDF
1.2 statement-layer records.

| Operation | Archive bytes | Time | Throughput | Allocation calls | Requested bytes |
| --- | ---: | ---: | ---: | ---: | ---: |
| mapped DCAT RDF | 5,632 | 144.85 µs | 200.20 Kquad/s | 2,512 | 219,001 |
| CONSTRUCT DCAT RDF | 2,048 | 15.436 µs | 1.879 Mquad/s | 134 | 13,913 |
| VoID generation | 14,336 | 197.34 µs | 50.674 Kquad/s | 3,213 | 394,387 |

The attached RO-Crate slice was measured separately on 2026-07-19 with rustc
1.97.1, Linux 7.1.4, the same processor, and 10 Criterion samples. The fixture
is the 29-quad research object plus one three-byte payload:

| Operation | Time | Throughput | Allocation calls | Requested bytes |
| --- | ---: | ---: | ---: | ---: |
| RO-Crate 1.3 attached write | 48.42 µs | 599 Kquad/s | 1,153 | 123,470 |
| RO-Crate 1.3 attached read | 127.01 µs | 228 Kquad/s | 3,539 | 452,528 |

The large LPG scope and sink extension was measured on 2026-07-19 with rustc
1.97.1, Linux 7.1.4, and the same AMD Ryzen AI MAX+ 395. The fixture contains
12,000 quads split evenly across 20 named graphs. The selective case scans the
same 12,000-quad trust boundary and retains one 600-quad graph. The carrier rows
all project the explicit-all fixture; the sink is an in-process discard sink, so
the comparison includes encoding and callback dispatch but no storage I/O.

| Operation | Input policy | Time | Throughput over records scanned |
| --- | --- | ---: | ---: |
| Canonical LPG, explicit all | 20 graphs / 12,000 quads retained | 142.94 ms | 83.95 Kquad/s |
| Canonical LPG, selective | 12,000 quads scanned / 600 retained | 5.06 ms | 2.37 Mquad/s |
| Generic CSV package | explicit all / materialized | 193.85 ms | 61.90 Kquad/s |
| Generic CSV sink | explicit all / discard sink | 219.62 ms | 54.64 Kquad/s |
| Neo4j CSV package | explicit all / materialized | 248.10 ms | 48.37 Kquad/s |
| Neo4j CSV sink | explicit all / discard sink | 218.43 ms | 54.94 Kquad/s |
| openCypher package | explicit all / materialized | 257.62 ms | 46.58 Kquad/s |
| openCypher sink | explicit all / discard sink | 244.62 ms | 49.06 Kquad/s |
| GraphML package | explicit all / materialized | 306.88 ms | 39.10 Kquad/s |
| GraphML sink | explicit all / discard sink | 246.94 ms | 48.59 Kquad/s |

One-operation cumulative allocation traffic from that run was:

| Mapping scope | Allocation calls | Requested bytes |
| --- | ---: | ---: |
| Explicit all (20 graphs) | 1,150,971 | 119,746,351 |
| Selective (one graph) | 80,928 | 6,991,783 |

| Carrier | Package calls / bytes | Sink calls / bytes | Requested-byte reduction |
| --- | ---: | ---: | ---: |
| Generic CSV | 1,801,685 / 197,732,907 | 1,801,762 / 172,580,710 | 12.7% |
| Neo4j CSV | 1,918,106 / 207,065,143 | 1,918,131 / 181,972,457 | 12.1% |
| openCypher | 1,849,539 / 229,176,302 | 1,849,751 / 187,501,253 | 18.2% |
| GraphML | 1,957,891 / 254,192,805 | 1,958,303 / 185,519,770 | 27.0% |

These are allocation-traffic observations, not retained or peak-memory
measurements. Mapping the bounded canonical graph dominates the call count, and
chunk/progress dispatch can add small calls. The requested-byte reductions are
consistent with the direct sink avoiding complete artifact bodies and a USTAR
buffer; they do not imply that every sink is faster, as the generic CSV timing
demonstrates.

This baseline makes carrier/parser and allocation regressions visible without
asserting that any format should outrun another; their grammars and validation
work differ materially.

### Pack FoQ vs. bitmap wavelet matrix

The pack-index comparison is an internal format-selection experiment; the
wavelet matrix is not part of the library API or pack wire format. It stores one
rank/select bitmap per alphabet bit over each existing `Sp` and `So` sequence.
The FoQ comparand reproduces the shipped bit-packed offsets/counts and
delta-varint posting data. Both candidates retain the same `Sp`/`Bp`/`So`/`Bo`
adjacency, so the index-only and adjacency-plus-index totals are reported
separately.

Each deterministic row emits four `example.org` triples. The row contains a
dense predicate and object, bounded cyclic predicate/object families, and a
unique long-tail object. This supplies dense and sparse bindings for `(?,p,?)`,
`(?,?,o)`, and `(?,p,o)` without RNG. Tests compare both candidates with a plain
vector oracle and the real `PackView` results. The closed-form space model is
checked against materialized encodings at alphabet-width boundaries before it
is used for the 100-million and 1-billion-triple rows below.

Run the correctness test, a short timing sample, or the one-pass space/query
smoke mode with:

```sh
cargo test -p purrdf-core --test pack_index_compare --locked
cargo bench -p purrdf-core --bench pack_index_compare --locked -- --quick
cargo bench -p purrdf-core --bench pack_index_compare --locked -- --test
```

#### Representative space result

These exact encoded byte counts use the workload above. “Total” is the shared
adjacency plus the selected index; dictionary and outer pack framing are common
and excluded.

| triples | FoQ index | wavelet index | FoQ total | wavelet total |
| ---: | ---: | ---: | ---: | ---: |
| 65,536 | 280,221 | 263,162 | 490,485 | 473,426 |
| 262,144 | 1,102,389 | 1,139,034 | 2,008,717 | 2,045,362 |
| 1,048,576 | 4,480,461 | 4,912,570 | 8,367,653 | 8,799,762 |
| 100,000,000 | 489,959,547 | 571,486,284 | 935,662,769 | 1,017,189,506 |
| 1,000,000,000 | 5,284,861,054 | 6,230,470,670 | 10,116,892,394 | 11,062,502,010 |

At small sizes, 64-bit word rounding causes narrow ordering oscillations: an
exact scan through 1,048,576 rows finds 68 flips. The final flip in that scan is
from smaller to larger at 61,183 rows (244,732 triples); the wavelet index stays
larger through the rest of the scan and at both target-scale model points. At
the two requested large scales it uses 16.6% and 17.9% more index bytes;
including the shared adjacency, the complete structure is 8.7% and 9.3% larger.
This result applies to the concrete rank-directory bitmap representation
measured here, not to an RRR entropy-coded representation.

#### Representative timing result

This `--quick` snapshot was taken on 2026-07-14 with `rustc 1.96.1`, Linux
7.1.3, and an AMD Ryzen AI MAX+ 395 (16 cores / 32 threads). The query fixture is
262,144 triples. “Production” is the real `PackView` FoQ path; the isolated
columns remove dictionary/view overhead and are the direct index comparison.
Values are Criterion point estimates rounded to three significant figures.

| operation | production FoQ | isolated FoQ | isolated wavelet | wavelet / FoQ |
| --- | ---: | ---: | ---: | ---: |
| build complete pack / index | 336 ms | 12.5 ms | 7.21 ms | 0.58× |
| `(?,p,?)`, dense | 5.22 ms | 3.76 ms | 31.3 ms | 8.31× |
| `(?,?,o)`, dense | 671 µs | 76.3 µs | 45.0 ms | 590× |
| `(?,p,o)`, dense | 658 µs | 162 µs | 70.5 ms | 436× |
| `(?,p,?)`, sparse | 3.13 µs | 2.19 µs | 13.2 µs | 6.01× |
| `(?,?,o)`, sparse | 79.6 ns | 13.6 ns | 431 ns | 31.7× |
| `(?,p,o)`, sparse | 247 ns | 144 ns | 11.7 µs | 81.4× |

The bitmap wavelet matrix builds its isolated indexes about 42% faster, but it
is larger at the target scales and regresses every measured query shape. The
measured production decision is therefore to retain both FoQ posting indexes;
pack bytes and decoding behavior remain unchanged.

## Independent BLAKE3 messages

On Linux with a native instruction counter, run the fixed-work comparison
with a new receipts directory.

```bash
cargo bench --locked -p purrdf-hash-conformance --bench digests -- \
  --blake3-instructions .stage/blake3-instructions
```

Each row processes 16,384 deterministic messages and records three
unscaled `instructions:u` samples. The single and prepared derive-key
rows use the same input mutation, output width, and witness loop. Context
preparation is outside the counter. The grouped control and the batch
use the same sixteen inputs and output slots. The control hashes each
message individually and the batch calls the independent-message API.
The report retains every available named backend, the default dispatcher,
and the raw counter and witness receipts. It does not measure elapsed time.

The `derived` row calls `DeriveKeyContext::derive` once per message. The
`batch` row calls `hash_batch` in plain mode. The `default` label calls the
public dispatcher and does not identify the selected kernel.

With the x86-64 ABI on an AMD Ryzen AI Max+ 395 and
`rustc 1.102.0-nightly (5df8c02af)`, the default dispatcher gives the
following median userspace retired instructions per message. Both builds
use the same processor, compiler, release optimization, fixed work count,
and matching digest witnesses. The grouped control shows the cost of hashing
the same batch inputs individually on the current build.

| Bytes | Prior single | Single | Prepared derive-key | Grouped singles | Batch |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 16 | 993.03 | 395.03 | 395.03 | 392.63 | 237.88 |
| 32 | 991.03 | 393.03 | 393.03 | 390.63 | 235.88 |
| 63 | 991.03 | 393.03 | 393.03 | 390.63 | 235.88 |
| 64 | 991.03 | 393.03 | 393.03 | 390.63 | 235.88 |
| 65 | 2,015.03 | 844.03 | 844.03 | 841.63 | 295.88 |
| 100 | 2,008.03 | 837.03 | 837.03 | 834.63 | 295.88 |
| 128 | 2,008.03 | 837.03 | 837.03 | 834.63 | 295.88 |
| 256 | 3,884.03 | 1,519.03 | 1,519.03 | 1,516.63 | 425.88 |
| 512 | 7,636.03 | 2,883.03 | 2,883.03 | 2,880.63 | 673.88 |
| 1024 | 15,140.03 | 5,611.03 | 5,611.03 | 5,608.63 | 1,200.88 |
| 1025 | 17,032.03 | 16,459.03 | 16,459.05 | 16,456.63 | 1,428.07 |
| 2048 | 16,767.03 | 16,194.04 | 16,194.04 | 16,191.72 | 2,385.78 |
| 2049 | 17,814.03 | 17,241.05 | 17,241.08 | 17,238.73 | 2,613.78 |
| 3072 | 17,549.03 | 16,976.07 | 16,976.04 | 16,973.75 | 3,571.79 |
| 3073 | 17,007.05 | 16,434.04 | 16,434.04 | 16,431.53 | 3,795.59 |
| 4096 | 6,837.03 | 6,264.03 | 6,264.03 | 6,261.72 | 4,753.59 |

Among the forced paths, AVX2 had the lowest single-message count for the
sampled lengths through 1024 bytes. AVX-512 had the lowest count from 1025
through 4096 bytes on this host. It also had the lowest sampled batch counts.

When the x86-64 dispatcher detects both AVX-512 and AVX2, one-shot hashing
uses AVX2 through 1024 bytes and retains AVX-512 from 1025 through 4096
bytes. If AVX2 is selected without AVX-512, one-shot hashing uses the
four-lane SSE2 path from 1025 through 4096 bytes to avoid padding to eight
lanes. Batching uses the detected backend without these length overrides.

The default single call and a forced call have different feature checks, so
their total instruction counts need not match even for the same kernel. The
default plain and reused derive-key medians differ by less than 0.03
instruction per message at every measured length. For example, the default
32-byte single hash and reused derivation both retired about 393 instructions
per message.

To measure the 32-bit ABI on the same hardware, add
`--target i686-unknown-linux-gnu` before the bench arguments. For one chunk,
the dispatcher uses the detected SSE2 compressor when available. For two
chunks, it compresses each leaf with SSE2 and combines the two chaining
values. This avoids doing four lanes of leaf work for two chunks. The
portable compressor remains the fallback when SSE2 is unavailable.

The same host and compiler gave these medians for the 32-bit binary, in
userspace retired instructions per message. The prior column uses portable
compression for one chunk and four padded lanes for two.

| Bytes | Prior default | Current default | Current forced portable |
| ---: | ---: | ---: | ---: |
| 32 | 1,387.05 | 799.05 | 1,396.09 |
| 1024 | 21,444.08 | 11,643.06 | 21,455.07 |
| 1025 | 33,310.10 | 12,148.06 | 24,271.06 |
| 2048 | 33,015.09 | 22,356.07 | 44,243.07 |

The detected path retired fewer instructions than both alternatives at the
first byte of the second chunk and at each sampled block boundary through
two chunks. Across the full size matrix, prepared derivation did not add
more than 0.031 instruction per message in any measured row. These
measurements do not establish instruction counts for other
microarchitectures, `AArch64`, or Wasm. The named SIMD128 execution checks
digest parity, not hardware instruction counts.

## Python compat harness (`bench_compat.py`)

`bindings/python/benchmarks/bench_compat.py` times the shim and the genuine
`rdflib` **in one process** and prints a side-by-side table with the
purrdf/rdflib ratio. It is deliberately kept out of `make pytest` because it is
slow and timing-sensitive, but it is run in the separate, report-only
`benchmarks` workflow (`.github/workflows/benchmarks.yaml`). That workflow
produces `bench_compat.json` and uploads it alongside the bench-harness estimates.
It uses `continue-on-error: true`, so it never fails anything.

It runs on a **weekly schedule plus `workflow_dispatch`**, not on every push. A
~2 h report-only job on the per-push path burned a runner per commit for a
result nothing gates on, and — because it competed with the gating jobs for the
same shared runners — GitHub auto-cancelled a full run, so the numbers were not
collected either. A scheduled run on an uncontended runner is better data as
well as cheaper. To benchmark a specific branch, dispatch the workflow against
it rather than waiting for Sunday.

### Methodology

- **Corpus** — generated **deterministically** from the triple index. Each
  N-Triples line is a closed-form function of its integer index (`bench_compat.py`,
  `_triple_line`): no `random`, no wall-clock in the data. Three interleaved
  shapes (a typed integer literal, an `rdf:type`, and an object reference to a
  neighbouring subject) give BGP joins, filters, and aggregates real work. Every
  IRI is under `example.org` — PurRDF mints no vocabulary of its own. Because the
  corpus is a pure function of the size, both engines parse byte-identical input
  and successive runs are directly comparable.
- **Sizes** — 1,000 / 10,000 / 100,000 triples by default (`--sizes`).
- **Operations** — `parse` (N-Triples and Turtle), `serialize` (N-Triples and
  Turtle), two SPARQL SELECTs (a BGP+join, and a filter+aggregate `COUNT`/`AVG`),
  and triple-pattern iteration (`triples((None, None, None))`). The Turtle input
  is produced once by the real `rdflib` so both engines parse the same Turtle
  bytes.
- **Timing** — `time.perf_counter` only; several repetitions (`--repetitions`,
  default 5); we report **best-of** and **median** in milliseconds. Read-only
  operations (serialize/query/iterate) run against a pre-parsed graph so setup
  is not folded into the measurement.
- **Report** — a text table to stdout, plus optional machine-readable JSON via
  `--json path.json`.

### How to run

```sh
make bench-python
# or, for a quick pass and a JSON dump:
cd bindings/python
uv run python benchmarks/bench_compat.py --sizes 1000 10000 --repetitions 5 --json out.json
```

The `ratio (p/r)` column is `purrdf_ms / rdflib_ms`: **below 1.0 the shim is
faster; above 1.0 the real `rdflib` is faster** for that cell on that host.

### Representative results (host-dependent illustration)

The table below is a single run on the author's development machine
(Linux, `rdflib` 7.6.0, best-of-5, ms). **It is an illustration, not a
guarantee** — your numbers will differ. Reproduce with `make bench-python`.

| size | operation | purrdf ms | rdflib ms | ratio (p/r) |
| ---: | --- | ---: | ---: | ---: |
| 1,000 | parse_nt | 16.8 | 13.8 | 1.22 |
| 1,000 | parse_ttl | 17.5 | 30.4 | 0.58 |
| 1,000 | serialize_nt | 9.5 | 2.7 | 3.53 |
| 1,000 | serialize_ttl | 32.5 | 24.9 | 1.31 |
| 1,000 | query_bgp | 6.7 | 2.2 | 3.13 |
| 1,000 | query_agg | 7.1 | 8.4 | 0.85 |
| 1,000 | triples_scan | 5.5 | 0.7 | 8.20 |
| 10,000 | parse_nt | 178.6 | 93.5 | 1.91 |
| 10,000 | parse_ttl | 187.1 | 244.8 | 0.76 |
| 10,000 | serialize_nt | 64.9 | 34.3 | 1.89 |
| 10,000 | serialize_ttl | 214.3 | 195.6 | 1.10 |
| 10,000 | query_bgp | 41.7 | 4.9 | 8.47 |
| 10,000 | query_agg | 40.0 | 15.2 | 2.63 |
| 10,000 | triples_scan | 41.8 | 7.9 | 5.29 |
| 100,000 | parse_nt | 964.1 | 2081.3 | 0.46 |
| 100,000 | parse_ttl | 1429.9 | 3033.4 | 0.47 |
| 100,000 | serialize_nt | 825.0 | 210.2 | 3.93 |
| 100,000 | serialize_ttl | 2869.9 | 1947.1 | 1.47 |
| 100,000 | query_bgp | 488.1 | 36.4 | 13.42 |
| 100,000 | query_agg | 494.0 | 98.6 | 5.01 |
| 100,000 | triples_scan | 358.6 | 77.6 | 4.62 |

Reading this honestly, on this host and this run:

- **Bulk N-Triples/Turtle parsing** scales better in the shim — at 100k triples
  it parsed both formats roughly 2.1–2.2× faster than real `rdflib`, and it was
  already ahead on Turtle at every size.
- **Per-item operations that cross the Python↔native boundary once per result or
  per triple** — `serialize`, `triples()` iteration, and the SELECT queries —
  pay marshalling overhead in the shim, so real `rdflib` (which stays in pure
  Python objects) wins those cells here.

The takeaway is not a single multiplier but a shape: the shim's advantage is in
native bulk work, and its cost is boundary-crossing per Python object. Which
matters for *your* workload is exactly what `make bench-python` is for — run it
on your host with a corpus close to your data before drawing conclusions.

## Reified claims

Generate a reproducible default graph with the `reified-claims-v1` profile.
This example emits ten claims.

```sh
cargo run --locked -p purrdf-bench --bin bench-corpus -- --claims --seed 42 --quads 80 --iris 7
```

Each claim occupies eight consecutive N-Quads lines. The first binds a
unique reifier to a triple term. The other seven describe its standpoint,
producer, validity interval, observation tick, recording tick and confidence
in thousandths. The fields use the `https://example.org/` namespace.
The interval includes `validFrom` and excludes `validUntil`. Its width is
10,000 integer ticks. Observation and recording follow its start by one and
two ticks. The predicate weights for `from`, `to` and `mentions` are 7, 2 and
1. Subject and object indexes use the mixed profile's skewed draws.

Set `--quads` to a positive multiple of eight. Shards divide the line range
and can split a claim. Concatenate them in index order before parsing.
Record `--manifest` for each shard and digest the bytes consumed. The
manifest gives the global claim count and the shard's emitted line count.

### Bounded report

On Linux, run the following command under the shared measurement lock.
The four arguments are input lines, entity index space, seed and the
worker's address-space ceiling in bytes.

```sh
cargo run --locked -p purrdf-bench --example claims-report -- 8000 1000 42 1073741824
```

The launcher uses `prlimit` to set both limits and disable core dumps.
The worker starts the default PurRDF pool with one thread before ingest
so the host CPU count cannot determine how many thread stacks it reserves.
The worker verifies the limits in `/proc/self/limits` and resets its RSS
high-water mark before each phase. It reads the generated input once through
the N-Quads reader. The load window includes generation, hashing, parsing
and freezing. Each prepared `SELECT` admits up to a quarter of the process
limit in live bytes. `CONSTRUCT` and OWL RL use the process limit alone.
The segmented reader has a third of the limit, 1,024
cache slots, 1,024 pins, a million requests and a cumulative I/O limit of
16 times the address-space ceiling.

The three queries read the producer of claim zero, claims whose triple
term has the `from` predicate and claims valid at tick 500,000. The last
query joins validity bounds, standpoint and producer. The worker compares
ordered IRI digests and row counts for each query on the resident graph,
the reopened pack and the segmented image built from that pack. It rejects
empty answers. On the resident graph it also constructs the current claims
and their producers. OWL RL infers `source` from the `by` subproperty.
Joining the two classes through that inferred predicate must return the
same claims as the validity query.

Each `begin` record precedes the operation. A failed phase, a signal or a
missing final `verified_lines` record invalidates the run. The counting
allocator measures a whole-process window with the result still live.
Provider requests include proof reads. Block counts cover full 16 KiB
reads. Logical page touches count every 4 KiB interval intersected by
each request, including repeats. The resident graph and pack read memory
directly and issue no provider requests. These figures measure logical
reads, not device traffic.

Append a phase name from a `begin` record and a new directory under the
main checkout's `.stage/` to collect an instruction sample. The shared
testkit runs the worker under `perf stat` and enables the event only for
that phase. Keep the raw receipts and `workload.stdout` with the count.
The counter run must pass the same graph checks.

### Scale qualification

Run outside CI. Record the revision, compiler, build profile, target, host,
available memory, storage, seed, entity space and input digest. Choose an
address-space cap in bytes before launch. Set both the soft and hard
`RLIMIT_AS` of each worker to that value and verify it before ingest.
Refuse a missing or unenforced cap. Run one worker at a time so concurrent
loads cannot multiply the allowance. Stream input and retain only counts
and a digest of each answer in the reporting process.

Measure 100 million lines and one billion lines separately. The native
builder caps each local dictionary's text at `u32::MAX` bytes (4,294,967,295).
For seed 42 with one entity index per claim, the calculated text for one
billion lines is 11,491,611,239 bytes; the seed and entity space determine the
actual total. Record the text bytes of each run's largest local dictionary. A
run whose largest local dictionary exceeds the cap is recorded as refused at
that cap. Check the reifier count against one eighth of the input and the
annotation count against seven eighths. Compare answer counts and deterministic digests
across resident, packed and segmented views. Exercise subject lookup,
the `from` field in a triple term, a standpoint and validity range at a
fixed tick, a join across two linked classes and rule materialization of
the current view. Record each query and rule set with its input.

For load, seal, open and each query, report instructions, work counts,
allocation calls and requested, retained and peak bytes. Include resident
memory at open, peak resident memory per query, image bytes per format and
pages, blocks and bytes read. Report unavailable counters explicitly.
Record a failed run with the last completed phase, observed counts, cap,
exit status or signal and diagnostic evidence. A signal alone cannot
establish memory exhaustion. These are reporting requirements. The
generator alone establishes no capacity result.

## Scale corpus (`purrdf-scale-mixed-v1`)

The other two layers measure code. This one produces **input**: a deterministic,
shardable N-Quads corpus whose IRI shapes are deliberately adversarial, so a
capacity number measured over it cannot have been flattered by a corpus that
front-codes perfectly. It times nothing and gates nothing. What it gives a
reader is the ability to regenerate, byte for byte, the exact corpus a capacity
claim was measured over.

The generator is `crates/bench` (`bench-corpus`, unpublished tooling); the lane
that drives it across shards is `scripts/scale-corpus.sh`, run as
`make scale-corpus`. It is deliberately **not** part of `make bench`: the bench
suites are a different layer, and this one produces bytes rather than timings.

```sh
make scale-corpus                                   # stream 10^6 rows over 8 shards, keep nothing
make scale-corpus SCALE_QUADS=10000000 SCALE_SHARDS=32
make scale-corpus SCALE_MODE=files SCALE_OUT=/mnt/big/corpus
```

### Piping the corpus into a consumer

`SCALE_MODE=pipe` puts corpus bytes on standard output, so **nothing may share
that stream**. Run the lane script, from the repository root:

```sh
SCALE_MODE=pipe bash scripts/scale-corpus.sh | your-loader   # ordered whole run, nothing stored
SCALE_MODE=pipe SCALE_QUADS=10000000 SCALE_SHARDS=32 bash scripts/scale-corpus.sh | your-loader
```

That is the **documented pipe idiom**, and it is the same lane `make
scale-corpus` runs: every knob in the table below is read from the environment,
so `make` is doing nothing here but forwarding them. Skipping it is deliberate.
The payload is then byte-identical to an unsharded whole run on every GNU make
version, at every recursion depth, and from inside another `Makefile`'s recipe —
with **nothing for the caller to remember**.

`make scale-corpus ... SCALE_MODE=pipe` remains the right form **interactively**,
at a terminal, where a directory banner is a line you read rather than a line a
loader parses.

The reason the two differ, because the trap is easy to misdiagnose elsewhere:
whenever `-w`/`--print-directory` is in effect, `make` writes `make: Entering
directory '...'` (and a matching `Leaving directory` line) to standard output
before the recipe runs. That flag can be inherited explicitly via a propagated
`MAKEFLAGS`, but GNU make also turns it on **automatically** for any invocation
it detects as a sub-make — i.e. whenever `MAKELEVEL` in the environment is
already nonzero — regardless of what `MAKEFLAGS` says; the banner then reads
`make[1]: Entering directory ...` (the bracketed number is the recursion depth).
A real nested `$(MAKE)` shows an **empty `MAKEFLAGS` with `MAKELEVEL=1`**, and
the banner appears anyway, so checking `MAKEFLAGS` and finding it clean proves
nothing. Piped into a loader, that banner arrives as a corrupt first line the
loader cannot parse as a corpus row.

This repository's `Makefile` sets `MAKEFLAGS += --no-print-directory` at its
top, which cancels that automatic `-w` — **on GNU make 4.4 or newer**. It does
**not** on GNU make 4.3 or earlier, which decides `-w` at startup from the
inherited `MAKELEVEL`, before a single line of makefile text is read; the
assignment arrives too late, and no makefile-internal fix exists on those
versions. The version boundary matters in practice: ubuntu-24.04 runners ship
GNU make 4.3. So if you must pipe through `make` — this repository's or anyone
else's — pass the flag yourself, which is parsed alongside the automatic `-w`
and therefore works on every version:

```sh
make --no-print-directory scale-corpus SCALE_MODE=pipe | your-loader
$(MAKE) --no-print-directory some-lane | your-loader                   # from a wrapper Makefile
```

### Parameters

Every knob is an overridable `make` variable, in the same style as `BENCH_ARGS`.

| Variable | Default | Meaning |
| --- | --- | --- |
| `SCALE_QUADS` | `1000000` | Total rows across all shards. One slot emits exactly one line, so this is also the line count. |
| `SCALE_IRIS` | `100000` | The entity **index space**: entity IRIs are minted from indexes `0..iris`, drawn with a `sqrt`-CDF skew. A target, **not** an achieved distinct-entity count — see below. |
| `SCALE_SEED` | `1592642302` | The `splitmix64` seed folded into every derivation (the generator's own default, in decimal). |
| `SCALE_SHARDS` | `8` | How many independent shards the row sequence is cut into. |
| `SCALE_MODE` | `stream` | `stream` (parallel shards, each piped to a sink, nothing retained), `pipe` (ordered whole run on stdout), `files` (opt-in materialization). |
| `SCALE_OUT` | *(unset)* | Output directory; **required** by `SCALE_MODE=files`, which refuses to run without it. Absolute or relative; a relative path is relative to where the lane runs. |
| `SCALE_SINK` | *(unset)* | Replaces the built-in digest sink in `stream` mode with any command that reads standard input. |
| `SCALE_MANIFEST` | *(unset)* | Writes the manifest to this path instead of the mode's default destination. |
| `SCALE_BIN` | *(unset)* | A prebuilt `bench-corpus` to use instead of building one. Checked up front — a path that does not exist, is not a regular file, is not executable, or cannot produce the whole-run manifest fails the lane by name before any shard starts. |

Every knob above except `SCALE_SINK` is **passed through literally**. `make`
hands each one to the lane script as environment bytes rather than
interpolating it into a recipe line, so a path is used exactly as typed —
spaces, `$`, backticks and quotes are all just characters in a filename, none
of them is expanded, and no shell ever parses them. A path the lane cannot open
is a hard failure that quotes the bytes it used; the lane never writes
somewhere else and reports success. The same holds for the `LUBM_*` and
`WATDIV_*` knobs below.

`SCALE_SINK` is the one deliberate exception, because it **is** a command: it
replaces the built-in digest sink and is therefore executed by a shell. It is
syntax-checked once, before any shard runs, and a value that cannot be run
fails the lane with a diagnostic naming `SCALE_SINK` rather than a bare shell
error.

### What a capture records

A capture of this lane is **the manifest plus the digest of the output** —
neither half is evidence on its own. The manifest (`bench-corpus --manifest`,
emitted by every mode) **records**; it computes no digest of anything. It
carries the profile id, the seed, the quad and IRI parameters, the shard's row
range, the shard's exact `emitted_lines` count, and both mixes:

* `entity_class_mix_per_mille` over the entity **index space** (plain 400,
  numeric-long 200, chinese 200, irregular 150, very-long 50), and
* `row_mix_per_mille` over the **emitted rows** (entity-edge 500,
  plain-literal 150, zh-literal 100, typed-literal 100, long-text-literal 50,
  reified 60, blank-node 40).

Those are **different axes** and the key names say so. An entity's class is a
function of its *index*, and slots draw indexes under the `sqrt`-CDF skew, so
the class distribution measured over rows is not the pinned entity-space
distribution. A capture that recorded an unqualified "class mix" as its corpus
description would misreport what it measured.

The digest says which bytes were actually consumed. A manifest without a digest
describes a corpus nobody proved was produced; a digest without a manifest is a
number with no parameters attached.

### `--iris` is a target, not an achieved distinct count

`SCALE_IRIS` (the generator's `--iris`) is the size of the index space entities
are drawn from. It is **not** the number of distinct entities a run produced,
and no artifact this lane emits reports that number.

The achieved distinct-entity count is at most `min(iris, emitted_lines)` and in
practice well below both, because the skew concentrates draws on the head of
the space and because only some row kinds name two entities. Measured over the
emitted bytes at `--quads 200000 --iris 100000` with the default seed: the
corpus names **89,569** distinct entity IRIs against an index space of 100,000,
and only **75,548** of those ever appear in row-subject position. Which of
those two a "distinct entity count" means is itself a choice a claim has to
state.

Nothing here computes the achieved count on purpose: establishing it means
enumerating the corpus, which is exactly what streaming at full scale exists to
avoid — at 10^10 rows there is no pass over the output to spend. So a capacity
claim made from this lane **must name which number it is about**: the entity
index space that was configured (`iris`, recorded in the manifest), or a
distinct-entity count (which a consumer that ingested the stream can report,
and which is a different number).

### Density, and why full scale is streamed rather than stored

Measured, not estimated, at `--quads 2000000 --seed 31337` across a run of
`SCALE_IRIS` values: density is a **function of the index space**, not a
single number, because a larger entity space means longer indexes inside the
minted IRIs (the zero-padded numeric-long class and the host-scattered
irregular class both carry the index itself). That figure is a property of the
profile and its parameters rather than of the host — the same specification
produces the same bytes on every target.

| `SCALE_IRIS` | Bytes | Bytes per row |
| ---: | ---: | ---: |
| 10^5 | 351,119,043 | 175.560 |
| 10^6 | 354,824,007 | 177.412 |
| 10^7 | 357,694,926 | 178.847 |
| 10^8 | 360,269,245 | 180.135 |
| 10^9 | 362,774,790 | 181.387 |
| 10^10 | 365,534,901 | 182.767 |

The spread across those six decades of index space is **7.2 bytes per row**,
not "a byte or two" — roughly 1.4 bytes per row per decade of `SCALE_IRIS`.
The lane prints the density it actually observed on every run, so a change to
the mixes shows up in the report instead of silently invalidating this table.

The arithmetic that follows pairs each row count with an index space of the
same order of magnitude — the pairing a run sized to keep a meaningful,
non-repeating entity space would use — and applies that row's OWN measured
density rather than one flat number carried up from a smaller scale:

| Rows | `SCALE_IRIS` | Density (B/row) | Approximate N-Quads bytes |
| ---: | ---: | ---: | ---: |
| 10^6 | 10^6 | 177.412 | 177 MB |
| 10^9 | 10^9 | 181.387 | 181 GB |
| 10^10 | 10^10 | 182.767 | **1.83 TB** |

So a run at 10^10 rows over a 10^10-entity index space is a **1.83 TB**
corpus. That is an operator-driven, off-CI activity, and it should be
**streamed into whatever consumes it rather than stored**: `SCALE_MODE=pipe`
hands a loader the same bytes an unsharded run would have produced, and the
default `stream` mode hands each shard to a sink and keeps nothing at all.
Use `SCALE_MODE=files` with an explicit `SCALE_OUT` to retain the corpus on a
filesystem with enough space. CI runners lack the disk capacity for this run.

### Sharding: what is a property of the algorithm, and what is not

Every IRI is minted **purely from its index** under a fixed seed. Nothing in
shard `k` depends on anything shard `j` computed, so the shards are independent
processes over disjoint slices of one row sequence and need no coordination —
no shared dictionary, no ordering barrier, no merge step. That independence is a
property of the **algorithm**, and it holds at any scale, because it is a
statement about what the generator reads (an index) rather than about how big
the run is.

What has actually been *run* is a different and smaller claim, and the two
should not be confused. The driver runs shards concurrently, and byte-exact
stitching is verified at sizes a disk can hold: a whole unsharded run and a
sharded run of the same specification produce identical bytes, both through
`SCALE_MODE=pipe` and through `cat` of the `SCALE_MODE=files` output. A
10^10-row run over a 10^10-entity index space has a 1.83 TB storage
requirement and is nobody's smoke test; the table above is the honest reason
it is described as arithmetic rather than reported as a demonstration.

In `files` mode each shard is written as:

```
purrdf-scale-mixed-v1.seed<SEED>.quads<QUADS>.iris<IRIS>.shard-00003-of-00016.nq
```

The shard index and shard count are zero-padded to at least five digits (wider
counts widen the field), so the files sort lexicographically into shard order
and `cat <prefix>.shard-*.nq` reproduces a whole run byte for byte. The
whole-run manifest is written beside them as `<prefix>.manifest.json`, and each
shard gets its own `<shard>.manifest.json` recording that shard's row range.

That guarantee is only worth anything if a run that did not produce every shard
cannot claim it, so **any shard that fails fails the whole run**, in every mode.
The lane names the failing shards (`FAILED shards: 1`), exits non-zero, prints
no shard sizes and no byte-for-byte guarantee, and leaves no
`<shard>.manifest.json` certifying a shard whose corpus file was not written —
including one left behind by an earlier, successful run into the same
directory. A shard manifest is a certificate; it never outlives the shard it
certifies, and neither does the whole-run manifest: a failed run removes both,
and says so.

**Every mode counts what actually left the lane**, and the run fails unless that
count is the row count its manifest certifies. The manifest is produced by asking
the binary what it intends to emit, so on its own it is a claim; the count is the
evidence. In `stream` the built-in sink reports it, in `files` each shard file is
measured, and in `pipe` and under `SCALE_SINK` the payload is copied through a
counter on its way out — the two paths where the bytes leave for something
outside the lane, and where the only place to count them is in passing. A run
that delivers nothing, delivers less than the manifest says, or stops mid-row is
a failed run, and no manifest is published for it.

### What the corpus covers, and what it does not

It covers, at pinned shares: five IRI classes chosen to defeat a single
dictionary trick (front-codable plain, 36-digit zero-padded numerics beyond
machine integer widths, raw-Han Chinese, host-scattered irregular with
reserved-octet escapes, and very-long at ~628 bytes); entity-to-entity edges;
plain, language-tagged (`@zh`), long-text and `xsd:`-typed literals over four
datatypes with lexical forms valid for their datatype; blank nodes in subject
and object position; RDF 1.2 reifier rows binding a triple term; 8 predicates;
and a sixth of rows spread over 16 named graphs, drawn independently of row
kind so literals appear inside named graphs at the corpus-wide rate. The entity
draw is skewed (`sqrt`-CDF), so the corpus has hot subjects rather than a flat
distribution.

It does **not** cover: any workload. There is no query mix, no update stream,
no schema or shapes, and no ingest timing here — this layer generates bytes, and
the harness that consumes them is what records a capacity number. It is also a
single synthetic profile: its mixes are pinned constants chosen to be
adversarial, not a model of any real dataset's shape, and a corpus of your own
data remains the only thing that answers a question about your own data.

### Continuous integration

`.github/workflows/benchmarks.yaml` runs a **smoke** of this lane — 10^6 rows
(~177 MB) streamed through a digest with nothing retained — before the long
bench steps, so a generator that stopped working is reported in a minute rather
than after two hours. It is a liveness check on the generator and its driver,
not a measurement, and like everything else in that workflow it does not gate a
merge. Full scale never runs there: the runners do not have the disk, and a step
that wrote a large file would be a bug in this document's arithmetic, not a
better test.

## LUBM comparison workload

`make lubm` uses the original first-party Rust generator **`purrdf-lubm-native-v1`** under [its explicit sampling and byte profile](../crates/bench/LUBM_PROFILE.md). It implements the published university profile; it does not reproduce UBA random sequences or historical answers. No Java runtime, compiler, generator archive or Linux filename fix is used.

```sh
make lubm
make lubm LUBM_UNIVERSITIES=10
make lubm LUBM_SEED=7 LUBM_INDEX=2 LUBM_OUT=target/lubm-other
```

Only the external `univ-bench.owl` ontology and fourteen published queries are fetched by pinned digest into the repository-ignored cache. Neither carries a redistribution grant. Generated N-Triples, normalized queries and mechanically projected schema are build output; the original external ontology digest remains separate from the projected schema digest.

The lane validates every knob before acquisition or generation. Cargo builds fresh native tools and reports their actual executable paths. Each generation receipt binds profile, seed, university range, ontology, document base, sorted department names, byte lengths and BLAKE3 identities. The production verifier reads every actual payload with the RDF parser, checks exact inventory, checks every CLI-converted department against its source graph, and checks the aggregate against their complete union. It rechecks acceptance before and after query execution; failed runs revoke the graph acceptance certificate.

Q1 contains explicitly typed graduate students taking the original fixed `University0/Department0/GraduateCourse0` course. That target is never retargeted for a nonzero starting index, so correct Q1 answers can be empty. Q14 contains explicitly typed undergraduate students and must be nonempty. Both exact URI sets come from the parsed RDF graph, not generator counters or another SPARQL query. Actual JSON results use the native SPARQL result reader; malformed success is `BAD-RESULTS`, unsupported evaluation is `CANNOT-EXECUTE`, and duplicate, unbound, non-URI or incorrect oracle answers fail acceptance. Old UBA counts do not apply.

Every report names the generator profile, actual generator/CLI identities, receipt, graph acceptance, original/projected ontology, converted corpus and query-set digests, and each query regime and rung. Cite Y. Guo, Z. Pan and J. Heflin, “LUBM: A Benchmark for OWL Knowledge Base Systems”, *Journal of Web Semantics* 3(2), and identify this native profile when publishing results.

### Entailment regimes are part of the query, not metadata about it

This is the part of LUBM that is easiest to get quietly wrong.

LUBM **never asserts** `Student`, `Professor` or `Chair`. Those memberships are
derived — `univ-bench.owl` defines `Student` by `owl:intersectionOf`, makes
`subOrganizationOf` an `owl:TransitiveProperty`, and declares `hasAlumnus` the
`owl:inverseOf` of `degreeFrom`. So an engine that applies no inference answers
eleven of the fourteen queries `0`, instantly, and would **win** any comparison
that ignored the regime.

> **Compare two engines on a query only when both answered it under the same
> regime, over the same data.** A result count is meaningless without the regime
> it was produced under. That rule is printed in the lane's own report, next to
> the numbers it governs.

Each query's regime is taken from the canonical description in the *Journal of
Web Semantics* paper and corroborated against the axioms in `univ-bench.owl`:

| Query | Regime it requires | `--entailment` |
| --- | --- | --- |
| Q1, Q2, Q14 | No inference | *(none)* |
| Q3, Q4 | `subClassOf` | `rdfs` |
| Q5 | `subClassOf` + `subPropertyOf` | `rdfs` |
| Q6–Q10 | The derived `GraduateStudent`-to-`Student` membership | `owl-rl` |
| Q11 | Transitive property (`subOrganizationOf`) | `owl-rl` |
| Q12 | Realization of the defined class `Chair` | `owl-rl` |
| Q13 | `inverseOf` + `subPropertyOf` | `owl-rl` |

### The queries are normalised mechanically, and the normalisation is recorded

`queries-sparql.txt` predates the final SPARQL 1.1 Recommendation and does not
parse: it separates projection variables with commas, writes two IRIs without
angle brackets, separates one triple pattern's terms with commas, and binds
`ub:` to a 2004 draft namespace that no generated dataset has ever carried —
which is the dangerous one, because a query in the wrong namespace does not
fail, it silently answers zero.

`scripts/lubm-queries.py` fixes all of that with five numbered, mechanical rules
and writes `provenance.txt` recording **every application with its before and
after text**, so a reader can audit that each query still asks what Lehigh
published. Nothing is hand-rewritten. Its `--self-test` asserts the rules'
*scope* as well as their effect — that the comma rule touches Q7 and only Q7,
that no projection gained, lost or reordered a variable — because a
"normalisation" that quietly became a rewrite is the failure mode that would
make every number downstream worthless.

### The dataset ladder and explicit entailment budget

Every entailment probe and query receives the same `--max-join-steps` value,
selected by `LUBM_MAX_JOIN_STEPS` and recorded in the summary. The lane's default
is 100,000,000 steps; the CLI's ordinary target default remains unchanged. This
is a finite work budget, not a promise that every corpus size fits. The lane
probes each regime against progressively smaller rungs —
the full corpus, then one generated file, then a slice — and reports the first
that closes, printing the observed and permitted counts verbatim for each rung
that did not. The limit is therefore visible in the output rather than inferred
from a missing row.

Every reported row names the rung it was answered over, and the report states
the rule plainly: **a row count on a rung below `full` is not the complete native-profile
answer.** It is the answer over a strict subset, so a query whose matching
individuals fall outside that subset legitimately reports `0`. Those counts
establish that the regime works and what it costs; only `full` rows are
comparable against another engine over the same complete native-profile bytes.

### Parameters

| Knob | Default | Meaning |
|---|---|---|
| `LUBM_UNIVERSITIES` | `1` | Positive university count, at most the shared shell-safe signed-64 maximum. |
| `LUBM_INDEX` | `0` | Unsigned 64-bit first absolute university index; index plus count must fit. |
| `LUBM_SEED` | `0` | Unsigned 64-bit native seed, admitted and normalized in Rust. |
| `LUBM_ONTO` | `http://swat.cse.lehigh.edu/onto/univ-bench.owl` | Explicit schema identity; custom namespaces project the external TBox through the RDF model. |
| `LUBM_DOC_BASE` | `http://example.org/lubm/` | Absolute document base ending in `/`, without query or fragment. |
| `LUBM_ENTAIL_SLICE` | `3000` | Positive statement count in the smallest entailment rung, at most the shared shell-safe signed-64 maximum. |
| `LUBM_MAX_JOIN_STEPS` | `100000000` | Positive per-invocation entailment join-step budget, at most the shared shell-safe signed-64 maximum; applies equally to probes and measured queries. |
| `LUBM_OUT` | `target/lubm` | Output parent, absolute or relative to the repository root; it must be outside Git worktrees or covered by a tracked .gitignore. Each run reports a fresh child directory and preserves earlier artifacts. |
| `LUBM_BIN` | *(unset)* | Prebuilt `purrdf`; otherwise Cargo builds and reports the actual executable. |

Timing is report-only. A partial or unsupported row does not establish the complete workload. Only valid answers over the full corpus count as complete rows. This measures PurRDF, not another engine and not completeness of an entailment regime.

## WatDiv comparison workload

The **Waterloo SPARQL Diversity Test Suite** is the other workload the RDF-store
literature publishes numbers for, and it asks a different question from LUBM.
LUBM asks what an engine can *derive*. WatDiv asks how a planner copes with
query **shape and selectivity**: its 20 basic query templates are deliberately
spread across four structural families — three complex (`C`), five snowflake
(`F`), five linear (`L`) and seven star (`S`) — over a dataset whose predicate
and object distributions are deliberately skewed, so a planner that only handles
uniform data has nowhere to hide.

Run it with `make watdiv`. It is **report-only** — like every other layer here
it gates nothing, asserts nothing, and prints what it measured on the host it
ran on.

```sh
make watdiv                      # the frozen 10M dataset, seed 0
make watdiv WATDIV_SEED=7        # a DIFFERENT WORKLOAD, not a re-run
```

Cite, in anything derived from it — this one is not optional, see below:

> G. Aluç, O. Hartig, M. T. Özsu and K. Daudjee. "Diversified Stress Testing of
> RDF Data Management Systems." In *Proc. The Semantic Web - ISWC 2014 - 13th
> International Semantic Web Conference*, 2014, pages 197–212.

### Licence posture: citation-ware, so the citation is a condition of use

WatDiv's published terms are, in substance, that *provided you include a
citation to the ISWC 2014 paper, you are free to download and use the WatDiv
Data and Query Generator*, supplied "as is" with all use at your own risk.

That has two consequences and this repository observes both.

* The grant is a **use** grant, not a **redistribution** grant. So no WatDiv
  byte lives in this tree — not the toolkit, not the dataset, not the query
  templates — and neither do the queries the lane derives from those templates,
  because a query mechanically derived from a template is still derived from it.
  Everything is fetched by digest into `target/bench-artifacts/` and every file
  the lane writes is build output.
* **The citation is a condition, not a courtesy.** Publishing a number derived
  from this lane without that citation is using WatDiv outside the terms it was
  offered under. The lane prints the citation at the end of every run, and
  `provenance.txt` carries it too, so it travels with the numbers rather than
  living only here.

### The generator cannot be pinned, so a frozen output is pinned instead

This is the load-bearing difference from the LUBM lane, which *runs* its
generator.

Stock WatDiv v0.6 seeds itself from the wall clock and the operating system's
entropy source and exposes **no seed flag of any kind**: `src/model.cpp` builds
its Boost generator as `boost::mt19937(static_cast<unsigned>(time(0)))` and
calls `srand(time(NULL))` again inside the generator, `src/statistics.cpp` calls
`srand(time(NULL))`, and `src/volatility_gen.cpp` constructs an `mt19937` from
`random_device`. Two runs of the same binary over the same model file therefore
produce different data. (It would not build unmodified today in any case — it
calls `std::random_shuffle`, which C++17 removed.)

So **pinning the WatDiv tarball pins the generator's source and nothing else**.
Treating a WatDiv run as reproducible because its source tarball is pinned is a
false claim about the benchmark. The only reproducible WatDiv dataset is one
that was generated **once** and then itself pinned by digest — a frozen
*output*. Upstream publishes exactly those, and
`scripts/benchmark-acquire.py` pins one:

| | |
| --- | --- |
| Artifact | `watdiv.10M.tar.bz2` (contains `watdiv.10M.nt` and `saved.txt`) |
| Size | 58 558 746 bytes |
| SHA-256 | `1d0a8a4725c98974eb7347ce3e6d9cab44f9f40389589809674254151b745af6` |
| Triples | 10 916 457 |

**The generator is never built and never run here.** Upstream publishes no
checksum beside its frozen datasets, so that size and digest are *ours*, taken
from the bytes served on 2026-09-18 — exactly as the LUBM pins are ours. There
is no publisher checksum to cross-check them against, so the artifact's `md5`
field is `None` rather than invented.

Upstream also publishes `watdiv.100M.tar.bz2` and `watdiv.1000M.tar.bz2`. They
are **not** pinned. `WATDIV_SCALE` refuses them by name and says why: using one
means fetching and hashing it yourself and adding it to the artifact table. A
lane that quietly fell back to 10M would report a number for the wrong corpus
under the right name.

### Instantiation is deterministic here, which upstream's cannot be

A WatDiv template is not a query. Each carries `#mapping` directives and `%vN%`
placeholders that something must fill in:

```text
#mapping v1 wsdbm:Website uniform
SELECT ?v0 ?v2 ?v3 WHERE {
    ?v0  wsdbm:subscribes  %v1% .
    ?v2  sorg:caption      ?v3 .
    ?v0  wsdbm:likes       ?v2 .
}
```

Upstream's own instantiator draws from the same time-seeded generators, so its
query sets cannot be regenerated either — a published WatDiv number whose
queries came out of it is not reproducible by the person reading it.

Freezing the dataset fixes that, because it fixes the **candidate set** behind
every mapping: the candidates are a property of those exact bytes.
`scripts/watdiv-queries.py` therefore instantiates the placeholders itself, as a
pure function of the dataset and a seed:

1. Collect the candidates for each mapped type in **one pass** over the frozen
   dataset. WatDiv names its entities `<namespace><Type><decimal>`, so a
   candidate is a term in subject or object position whose IRI has exactly that
   shape. Nothing is inferred from `rdf:type`: WatDiv asserts a type triple for
   products and users but not for websites, topics or cities, so a type-triple
   rule would find candidates for some mappings and none for others.
2. Sort each set into a canonical order, by UTF-8 bytes, so the choice never
   depends on the order the file happened to mention a term in.
3. Select with **`splitmix64`** over `WATDIV_SEED` and a pinned per-mapping
   stream — the same arithmetic-only idiom `crates/bench/src/lib.rs` uses, with
   no RNG syscalls and no platform floats. Each mapping draws from its own
   stream, so no two are correlated and adding a template cannot shift another
   template's choice.
4. Record every choice — which template, which mapping, which candidate, and
   **out of how many** — in `provenance.txt`, together with the seed and the
   dataset digest.

The result is that **the same frozen dataset and the same seed reproduce the
queries byte for byte**, and the lane prints a digest over the emitted query set
so that is checkable rather than merely claimed. This is a deliberate
improvement on upstream's time-seeded instantiation, not a reimplementation of
it.

> **A query set from a different seed is a DIFFERENT WORKLOAD.** Two numbers
> taken under two seeds compare two workloads, not two engines. The seed is
> printed in the lane's summary next to the numbers it governs, for the same
> reason the LUBM lane prints each row's entailment regime.

`uniform` is implemented as *actually* uniform — the draw is rejected and
retaken when it lands in the short tail plain modulo would fold unevenly. At
these candidate counts the bias would have been below one part in 2⁴⁴ and
unobservable, but `uniform` is a claim the mappings make. **A distribution the
instantiator does not implement is a hard failure naming it**, never a silent
fallback to `uniform`: a fallback would emit a query set that looks fine, runs
fine, and is not the workload the template asked for.

### The candidate scrape is checked against the generator's own census

The frozen tarball ships `saved.txt` — the generator's own record of how many
entities of each type it emitted. Every scraped candidate set is cross-checked
against it, and a disagreement stops the run naming the type, the scraped count
and the declared count.

This matters more than it looks. An incomplete candidate set does not make
instantiation *fail*; it makes it quietly **biased**, and every query built from
it would be subtly the wrong query while every step still printed `OK`. All 17
declared types agree exactly on the pinned 10M dataset. A mapping naming a type
the census does not declare is likewise refused: its candidates could still be
scraped, but with nothing to check the scrape against the set would be
unverified rather than merely unusual.

### Pure BGP — no entailment, and that is not an omission

Every one of the 20 templates is a basic graph pattern: triple patterns and
nothing else. No `OPTIONAL`, no `UNION`, no `FILTER`, no `MINUS`, no `GRAPH`, no
subquery. WatDiv stresses structure and selectivity and needs no inference at
all, so **no entailment regime is chosen and none is used**.

The instantiator's `--self-test` *asserts* that emptiness rather than trusting
this paragraph, so a future template that smuggled in a `FILTER` would fail the
self-test instead of quietly changing what the lane measures. The lane's
`queries.tsv` carries a `regime` column that is always `-`, so the contrast is
visible in the data and not only in prose.

This is the exact opposite of the LUBM regime table above, and the two must not
be read across:

| | LUBM | WatDiv |
| --- | --- | --- |
| What it asks | What can be **derived** | How a planner handles **shape and selectivity** |
| Entailment | 11 of 14 queries have *no* answers without it | None, anywhere |
| Data | Generated per run from a pinned generator + seed | A digest-pinned **frozen output**; no generator is run |
| Queries | 14 published queries, mechanically normalised | 20 published templates, deterministically instantiated |
| Comparable with the other lane? | **No** | **No** |

### What the reported timings include

Each query is one process invocation, so its wall time includes opening the data
source — which at this scale dominates. Reporting that as query cost would be a
misleading number, so the lane **measures the open cost once** with a trivial
one-row probe and reports it, then prints both `TOTAL_MS` (process wall time,
open cost included) and `EVAL_MS` (the subtraction).

`EVAL_MS` is an *estimate*, and at this scale it is a small difference between
two large numbers on a host that is not quiet. Read it as an indication of where
the work is, not as a measurement of evaluation cost.

The dataset is loaded **through the CLI under test** into a native pack once per
run, and the 20 queries are answered against that pack. This is not an
optimization dodge: it is what a store does, and handing 20 queries the raw
N-Triples file would re-parse well over a gigabyte twenty times and measure the
parser rather than the planner.

### A vacuous run is a failure, not a fast one

Twenty basic graph patterns over ten million triples cannot all legitimately
match nothing. So the lane **hard-fails** if no query executed, and hard-fails
again if every query that executed returned zero rows — the shape a broken
prefix table, a failed load, or a broken instantiation takes, and the shape that
otherwise looks exactly like a very fast engine.

An *individual* zero is a real answer and is reported as one — and it is the
skew WatDiv exists to exercise, showing up. A property is concentrated on some
entities and absent from others, so a star pattern demanding several at once can
legitimately match nothing: on the pinned dataset, for instance, all 1 673
products typed `wsdbm:ProductCategory10` carry `wsdbm:hasGenre`, 1 016 carry
`sorg:description` and *none at all* carry `sorg:publisher`.

Those queries are listed by name under their own heading, and the report
distinguishes the two ways a zero arises. Where the query has a mapping, the
uniform draw landed on a candidate the rest of the pattern does not join with,
and `provenance.txt` says which candidate and out of how many. Where the query
has **no** mapping — the `MAPPINGS` column reads `0` — nothing was chosen at
all, and the zero is a fact about the published template over this corpus rather
than about anything this lane did.

### Parameters

Every knob is an overridable `make` variable, in the same style as `LUBM_*`.

| Variable | Default | Meaning |
| --- | --- | --- |
| `WATDIV_SCALE` | `10M` | Which pinned frozen dataset to use. Only `10M` is pinned; any other value is refused by name. |
| `WATDIV_SEED` | `0` | The instantiation seed. **Changing it changes the workload**, not just the run. |
| `WATDIV_OUT` | `target/watdiv` | Where the lane works. An absolute path is used verbatim; a relative one resolves against the repository root, so the default keeps everything the lane writes inside `target/` as build output. |
| `WATDIV_BIN` | *(unset)* | A prebuilt `purrdf` to use instead of building one. |

The extraction and the pack are each stamped with the digest of **the artifact a
later run will actually read**, not of the container it came out of. The extraction
stamp records the tarball's digest, the extracted corpus's and the census's, and
re-derives the last two on every reuse; the pack stamp records the corpus digest and
the binary's version, plus the pack's own digest, re-derived the same way. So a re-run
reuses them only when the bytes it is about to read are still the bytes that were
certified, and a stale artifact is a cache miss rather than a silent stale hit.

Keying a stamp on a container instead would say only that something was once built
here from those bytes — which is true of an artifact that has since been edited. Both
stamps were once keyed that way; see [the lane laws](design/purrdf-bench-lane-laws.md)
for why that is not the same claim.

**Give concurrent runs separate arenas.** Instantiation begins by deleting
`$WATDIV_OUT/queries`, so a second run starting while a first is partway through
its twenty queries rewrites the query set underneath it — and the first run's
printed rows would then belong to two different workloads. That is the most
expensive kind of wrong number, because nothing about it looks wrong. The lane
therefore re-digests the query set before the first query and again after the
last, and **hard-fails naming the collision** if it changed. Two runs at once
want two arenas: `make watdiv WATDIV_OUT=target/watdiv-$$`.

### What it covers, and what it does not

It covers a real, published, externally defined workload end to end: a frozen
dataset verified by digest, deterministic query instantiation with a full
provenance record, loading **through PurRDF's own CLI**, and evaluation of all
20 queries with per-query row counts and timings.

It does **not** cover: any other engine, WatDiv's `linear_incremental` and
`linear_mixed` studies (separate suites, deliberately excluded from the twenty),
or scales beyond the one pinned dataset. It is not a conformance check either —
that a query returned *n* rows is a measurement, not a claim that *n* is the
answer any other implementation would produce.

## Hosted Neoverse assembly compilation

The November 27, 2026 measurement used source
`a1b641b51b899ae64afa24fb88a9486dfa22aff0` on two separate Linux x86-64
hosted runners with four visible CPUs and Ubuntu image `20261122.9.1`. The
recorded build contexts were byte-identical, including the checkout path, Rust
nightly `2026-11-26`, Arm cross-toolchain, Cargo checksum settings, and gate
inputs. Each arm ran the same four release-profile Cargo graphs, including
benchmark consumers, for `aarch64-neoverse-v1`.
[Stock and seed run](https://github.com/Blackcat-Informatics/purrdf/actions/runs/46047659305/attempts/1) ·
[Restore and edit run](https://github.com/Blackcat-Informatics/purrdf/actions/runs/46053872903/attempts/1)

| Input | Checked gate time | Host compiler invocations | Arm compiler invocations |
| --- | ---: | ---: | ---: |
| Stock assembly evidence only | 2,455.91 s | 21 | 137 |
| Restored compiled outputs, unchanged source | 8.00 s | 0 | 0 |
| Restored compiled outputs, one-byte source edit | 137.54 s | 0 | 1 |

Each arm emitted a fresh successful report with all 116 checked cells equal.
The edit changed one byte in a comment in the measured Arm crate, preserving
the file's inode, length, and nanosecond modification time. The edited unit
recompiled and the source was restored afterward. The stock gate passed before
its job refused the initial restore for a receipt-context mismatch. The second
run restored the original seed with the matching context.

Packing the 366,284,309-byte seed took 6.72 s and uploading it took 2.64 s.
The resumed run downloaded the 366,284,447-byte artifact in 18.98 s, unwrapped
it in 1.27 s, and extracted the seed in 1.70 s. The recorded job times were
42 min 03 s and 4 min 11 s. The first job packed, uploaded, and tried
restoring the seed. The second includes the edit control. This measures Actions
artifact transport, not cache-service latency or ordinary matrix wall time.

Ordinary CI stores separate compiled outputs for `aarch64`,
`aarch64-neoverse-v1` and `x86_64-v4`. The lookup binds the compiler, runner
image, producer, manifests and build environment. Both Arm configurations
also bind the cross tools, packages and installed headers. Only exact hits
restore Cargo outputs together with their assembly receipts. Cargo checks
source content and the gate validates each receipt and produces a new report.
Every configuration can build independently on a miss.

Only successful jobs on pushes to main publish these caches. The other
configurations share parsed evidence across revisions for a given compiler
and parser. Pull requests also read the native library cache without
publishing their own copies. This limits pressure on the shared 10 GB
budget. Compare lookup, transfer and save times alongside compiler counts
and total runner time when evaluating cache turnover.
