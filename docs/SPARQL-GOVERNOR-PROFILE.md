<!-- SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca> -->
<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# `purrdf-sparql-governors` — SPARQL Execution Governor Profile

English | [简体中文（profile v31）](SPARQL-GOVERNOR-PROFILE.zh-Hans.md)

**Profile identifier:** `purrdf-sparql-governors` &nbsp;·&nbsp; **Profile version:** 31

Every value in this document is readable from the library rather than only from
here — `purrdf_sparql_eval::GOVERNOR_PROFILE_ID`, `GOVERNOR_PROFILE_VERSION`,
`GOVERNOR_PROFILE_DIGEST`, `GOVERNOR_CORPUS_DIGEST`, `CHARGE_SCHEDULE`,
`STOP_POLL_FUEL` — so a consumer can assert that the build it linked is the
profile it pinned rather than trusting prose.

## Abstract

This profile specifies what a **caller-supplied execution ceiling** costs, when it
trips, which ceiling wins when several trip at once, and what a caller may do with
the rows an execution had already reached when it did. It is the contract behind
`NativeSparqlEngine::query_governed`, `update_governed` and their view-taking
siblings, and behind the governor surfaces exposed to Python, JavaScript/wasm, C and
the `purrdf` CLI.

A budget is a number about *one* charge schedule. Pinning the identity of that
schedule is what makes the number mean the same thing to two parties, which is why
this profile is versioned and content-digested at all.

All example IRIs use `example.org`. PurRDF mints no vocabulary IRIs; the profile
identifier below is a bare token precisely so nothing can dereference it, assert
with it, or mistake it for an ontology.

## 1. Determinism: what is claimed, and what is not

Stated first, because it is the fact a consumer is most likely to over-read.

| Governed quantity | Deterministic? |
|---|---|
| `fuel` | **yes** |
| `answer-rows` (the answer cap) | **yes** |
| `intermediate-cells` (the cardinality / cell ceiling) | **yes** |
| `scratch-bytes` | yes — a function of the same fixed inputs |
| `remote-requests` | yes — a function of the same fixed inputs |
| `udf-depth` | yes — maximum logical invocation depth under the supplied policy |
| `live-bytes` | yes — a function of the prepared query, the view and the ceiling; the first execution of a prepared query also admits its lazily built state, so measure the peak on a repeat run |
| **the wall deadline** | **NO. No determinism is claimed for it.** |

"Deterministic" here means: the same query over the same data under the same
ceilings consumes exactly the same amount and trips at exactly the same point,
independent of worker count, thread scheduling, hash seed, machine and build
profile. Parallel evaluation preserves it because charges are accumulated
chunk-locally — one record per input row, no atomics, nothing shared — and folded
in **source-item order**, so the reported trip point is a pure function of
`(query, data, ceilings)`. A chunk-granular fold would have made it a function of
`purrdf_par::current_num_threads()` instead, which is the failure that fold exists to
prevent.

A **wall deadline is excluded by name**. Where elapsed time runs out is a property
of the machine, not of the query, so no trip point, row count or cost is
reproducible for it and none is published. The normative corpus of §11 separates
that reader from the stop-poll schedule: three injected-deadline cases use a
deterministic poll count and pin zero, boundary and over-bound receipts in full;
the wall-deadline smoke case pins only that a trip happened and named the deadline.
It has no expected rows or cost because a time-dependent trip point has none to
publish honestly.

A **cancellation is not a clock**, so cancellation cases are pinned in full.

## 2. A governor changes an outcome, never an answer

This is the invariant the whole profile rests on.

> A ceiling never changes the query's complete answer. It changes which certified
> interval, if any, can be returned before that answer is complete.

A ceiling therefore is not semantic optionality and is not a Cargo feature by
another name. It decides whether the caller receives the complete answer or one of
three typed interval outcomes: `Certain` contains only proven answers, `AtMost`
contains every answer but may also contain candidates not yet excluded, and
`Unknown` exposes no rows. Different ceilings may expose different intervals; none
changes the complete answer or labels an uncertified row as one.

Two structural rules keep that from decaying into "sometimes you get a wrong
answer":

* **A truncated result is never returned in the shape of a complete one.** A
  governed call carries its certificate in a separate outcome. The typed resource
  trip travels in `GovernedOutcome::BudgetExhausted` or
  `GovernedFallibleOutcome::Incomplete`. `CompleteSparqlResult` certifies a
  complete answer after the source's final ready checkpoint.
* **A genuine evaluation error outranks every governor** (§6). Reporting an
  exhausted budget for a query that could not have been answered at all would hand
  a caller a partial answer to a question that has none.

An **ungoverned** query uses the caller's `QueryOptions` depth policy, which
defaults to 32. `QueryGovernors::UNBOUNDED` declines accounting and removes the
logical UDF depth limit. `QueryGovernors::METERED` engages every counter and
retains the default depth limit of 32 while leaving the other dimensions without
reachable ceilings. Use a caller-selected larger depth or remove that limit
explicitly when measuring deeper recursion. Read the completed result's evidence
to choose real ceilings; no timing equivalence is asserted between these paths.

## 3. The governed dimensions

`purrdf_core::ResourceDimension`, in declaration order. The labels are a pinned
contract: the frozen corpus records them as case discriminants, so renaming one is
a breaking change rather than a cosmetic edit.

| Label | Bounds | Accumulation | Caller-settable |
|---|---|---|---|
| `fuel` | abstract execution steps, priced by §4 | sum | yes |
| `answer-rows` | what the query commits to its **answer sequence** | sum | yes |
| `intermediate-cells` | the largest single intermediate bag, in `rows × columns` | **max** | yes |
| `scratch-bytes` | computed-term arenas, identity reservations and explicitly charged retained aggregate buffers/state | sum | yes |
| `remote-requests` | requests issued to a federated endpoint | sum | yes |
| `udf-depth` | nesting depth of user-defined function invocation | **max** | yes — defaults to 32; explicitly removable |
| `pages` | distinct pages a demand-paging operation may admit | sum | via `PagedQueryLimits` |
| `bytes` | provider-reported byte charges of admitted pages | sum | via `PagedQueryLimits` |
| `live-bytes` | evaluator workspace bytes simultaneously admitted by a native prepared `SELECT` | **peak** | yes — `with_max_live_bytes`, native prepared `SELECT` only |

Three dimensions are maxima rather than totals, for the same reason in three shapes.
`intermediate-cells` bounds how large *one* operator instance's bag may get —
summing it would make a long cheap query indistinguishable from a single
catastrophic cross product, which is the failure it exists to stop. `udf-depth` is
a *depth*: a query calling a function a thousand times at depth one has reached
depth one, not depth one thousand. `live-bytes` is a *level*: workspace that is
admitted and released again is not held at once, so its consumption is the largest
total ever held simultaneously.

`udf-depth` is an inclusive logical invocation limit. Ordinary query options and
`METERED` default to 32: depth 32 is admitted and depth 33 is refused. Rust callers
select a finite limit with `with_max_udf_depth` or remove it with
`without_udf_depth_limit`. The shared host decoder accepts `max_udf_depth` and
`unlimited_udf_depth`; supplying both is a typed conflict. `no_ceiling` removes
the depth limit with the other resource ceilings and rejects a simultaneous finite
depth. The evaluator retains suspended UDF work on the heap; removing the logical
limit does not remove memory admission, cancellation or physical stack checks at
host callbacks.

### 3.1 `answer-rows` is an operational cap, never `LIMIT`

`LIMIT` is query semantics and applies **before** the cap is tested. The cap
denominates the query form's own answer sequence, because that is what the caller
receives:

| Form | One unit is |
|---|---|
| `SELECT` | one solution row |
| `CONSTRUCT`, `DESCRIBE` | one **output statement** — an ordinary triple, an RDF 1.2 reifier binding, or an annotation |
| `ASK` | nothing; a boolean has no sequence to bound |

A graph form is not counted in solution rows. One `CONSTRUCT` row can instantiate a
whole template and one `DESCRIBE` row can pull in an entire concise bounded
description, so a caller who capped such a query at a thousand and received a
hundred thousand statements would have no governor at all.

### 3.2 Ceilings are inclusive, and zero is valid

Consumption **equal** to a ceiling is admitted; only consumption that would exceed
it trips. Zero is a valid ceiling and trips on the first charged unit of work. This
is the same reading `PagedQueryLimits` documents for the I/O tier, and it is why the
corpus's `boundary` band (ceiling = the metered cost) must **complete** while its
`over-bound` band (ceiling = the metered cost minus one) must trip.

Charging saturates at `u64::MAX` rather than overflowing: an arithmetic panic in a
resource meter would turn an exhausted budget into a crash.

Each scratch arena charges its own deterministic growth: separately charged aggregate
buffers/state and other arenas cannot serve as its watermark. A repeated checkpoint
charges no byte twice. Clear/replacement and independently evaluated copies start their
own accounting; a different execution receipt accounts retained values independently.
The arena proxy sums each owned value's lexical/IRI payload plus 32 bytes per term;
identity reservations likewise charge the retained label's bytes plus 32.

Ordinary computed output is checkpointed at commit, after its
exact arena growth is knowable. Reported consumption can exceed the ceiling by that
growth. Pre-admitting `CONCAT`, `REPLACE`, aggregate and extension-function
output would require guessing bytes before the value exists.

Concrete source-input reservations and each fresh blank mint checkpoint immediately.
A stateful user-function child retains and charges its own reservation copy. Exhaustion
remains a typed governor outcome: incomplete expression rows and template/list/SERVICE
output are withheld, and an UPDATE request aborts its staged mutations before publication.
These checkpoints stop additional allocation after the first trip; they do not undo a
certified WHERE prefix reached before that trip.

### 3.3 `live-bytes` is a measured peak, not a charge

`live-bytes` is not a `CHARGE_SCHEDULE` point and consumes no fuel. A native prepared
`SELECT` admits its evaluator workspace through the host's reservation; with a
`live-bytes` ceiling set, the same account also enforces the inclusive ceiling over the
bytes held at one time, and the receipt reports the granted peak as that dimension's
consumption. A grow that would pass the ceiling is refused and leaves the peak
unchanged, so a ceiling equal to the reported peak completes and a ceiling one byte
below it trips. Allocation-bearing work runs sequentially while the ceiling is engaged,
because simultaneous owners must be priced in one order.

A trip is a typed incomplete outcome. Surviving rows carry a certified bound when
one is available. Otherwise the completeness is `Unknown` and names the algebra
node that withheld them. A cursor whose ceiling cannot admit its startup
workspace still opens with its result schema intact and settles as truncated; a stop
signal already latched is reported in preference to the ceiling, as §6 orders. The host's own
reservation continues to admit the allocations that publish the typed outcome after a
trip. Caller-owned input, plan storage and the host's own allocations lie outside the
measure.

The governed query-text entry prepares its `SELECT` before applying the ceiling.
The ceiling yields a configuration error for other query forms and entry points
without a per-call SELECT workspace.
`METERED` alone leaves the account disengaged, so the dimension reads zero unless a
caller sets a ceiling.

## 4. The charge schedule (normative)

`fuel` is a count of **observable evaluation events**. Every point costs one unit,
which is deliberate: a schedule whose costs are all `1` makes fuel a quantity a
caller can reason about and a corpus can pin, rather than a weighted score whose
units mean nothing outside this build.

| Charge point (`CHARGE_SCHEDULE` label) | Cost | Charged once per |
|---|---:|---|
| `algebra-node-entry` | 1 | algebra node entered during evaluation |
| `committed-output-row` | 1 | row committed to an operator's output |
| `bgp-candidate-quad` | 1 | candidate quad examined while matching a basic graph pattern |
| `path-frontier-expansion` | 1 | property-path frontier node expanded |
| `row-expression-evaluation` | 1 | expression evaluated over one row (per row, not per sub-expression, so the cost is stable across planner changes); in addition, one per binary `u64` limb operation of every `xsd:integer`/`xsd:decimal` operation that runs on the arbitrary-precision tower — arithmetic, comparison, the unary functions, a cast, the rendering of a result, a `SUM`/`AVG`/`MIN`/`MAX`/`ORDER BY`/statistical fold over such values, and decimal division under every policy — charged with the operation's own cost bound (computed from the operand sizes alone) before the operation runs |
| `user-function-invocation` | 1 | user-defined function invocation |
| `remote-request-issued` | 1 | request issued to a remote endpoint |
| `remote-row-ingested` | 1 | row ingested from a remote endpoint's response |
| `update-mutated-quad` | 1 | quad inserted into, or removed from, the store by SPARQL `UPDATE` |
| `property-function-invocation` | 1 | invocation of a host-supplied property-function relation (one `open`, over one driving row) |
| `property-function-row` | 1 | row a property-function relation emitted and this engine accepted |
| `aggregate-invocation` | 1 | `(group, aggregate expression)` pair folded — the fold's init/finish overhead |
| `aggregate-accumulation` | 1 | value folded into a group's running aggregate state |
| `exists-probe-answered` | 1 | memoized-probe evaluation answering an `EXISTS`/`NOT EXISTS` filter |
| `exists-definition-answered` | 1 | per-row-definition evaluation of an `EXISTS`/`NOT EXISTS` inner — once per distinct restriction of the row to the inner's correlated variables, never once per outer row |
| `exists-inner-solutions-consumed` | 1 | row the definition path's inner materialized before its first-witness stop |
| `property-function-work` | 1 | unit of internal work a property-function relation performed and reported through `PfCursor::take_work` — the unit is the relation's own (a candidate examined, a posting decoded), because the engine cannot see inside host code to define one |
| `native-function-work` | 1 | documented internal work chunk a native extension kernel performs; its work observer admits and charges the chunk before execution and polls the caller's stop condition between chunks |

`update-mutated-quad` is the only point outside the query evaluator and the only one
no algebra node raises. It exists because `CLEAR ALL`, `MOVE`, `COPY`, `ADD`, `LOAD`
and the `DATA` forms do work proportional to the **store**, not to the request text,
and none of that work enters the evaluator: without it a caller could set every
ceiling and still have `CLEAR ALL` run to completion over a hundred million quads
reporting zero consumption. It is charged **before** the quads are applied, per
operation, so an operation whose mutation would breach the ceiling makes no mutation
rather than a truncated one.

The two `property-function-*` points are the second half of the same argument for the
second producer whose bag size an outside party picks. A property-function call invokes
host code from predicate position and ingests whatever rows that relation chooses to
emit, so without them a call's whole cost would ride the generic per-node accounting —
one `algebra-node-entry` in and one `committed-output-row` per committed row out.
Those generic points already count committed rows and entered nodes, but do not
separately identify relation invocations and accepted source rows. The dedicated
points make those two events explicit; relation-specific internal work is priced
separately below.

* `property-function-invocation` is charged **after** the call's admission refusals (an
  arity mismatch, an access pattern no declared mode serves) and immediately before the
  relation is entered — the same placement `user-function-invocation` uses, and for the
  same reason: a refused invocation evaluated nothing, and charging for work that never
  happened would make the schedule a description of the query text rather than of the
  execution.
* `property-function-row` is charged in emission order through the same governed ingest
  core `remote-row-ingested` is charged through: after the intermediate-cell ceiling is
  observed and before the row is interned. Charging in row order is what makes the
  ingested bag a positional prefix of the relation's output, which is what lets a
  truncation certificate describe it. A row the call *filters* — one disagreeing with a
  bound argument position, or with an earlier occurrence of a repeated variable — is
  never admitted and so never charged; it is an ordinary non-match, already accounted for
  by the invocation that asked.

Admission control prices the selected physical execution. Its predicted peak is a
**maximum** over recorded operator peaks. An eligible positive right operand of an
ordinary `JOIN` receives the left bag's row forecast and certain binding mask; its
output already includes driver multiplicity and is not multiplied by that bag again.
`OPTIONAL` forecasts one driver occurrence at a time, then prices accumulated output
as the driver count times the per-occurrence match count, at least one for padding,
with the width of both operand schemas. Disjoint operands retain their factor-once
plan.

A property-function node contributes `rows_per_invocation(mode) × driving_rows`
rows of `columns` = the relation's flattened arity, where `driving_rows` is the row count
predicted for the call's immediate left arm, following supported wrappers and chain
spines, and `1` when that arm has no forecast. `rows_per_invocation` is read for the
access pattern the call is *actually* invoked in, which the feasibility-ordering pass
has already fixed by the time the survey runs. An over-estimate costs a caller an
answer and can never hand them a wrong one; an under-estimate changes nothing,
because the live cell ceiling is still in force.

Where the fuel went is readable per algebra node: `explain_query` runs under
`METERED` and returns a `QueryExplanation` whose ledger decomposes the single fuel
total per node and per charge point, beside the cost planner's estimate for each
basic graph pattern.

Request `explain_query_with_bounds` to certify output bounds separately
from the existing cost estimates. This opt-in explanation prints
`output-upper-bound` beside the cost estimate. The bound is in solution
rows for the surveyed input bag, not the sum across repeated invocations.
Basic graph pattern bounds multiply conservative candidate populations
from the view, including reifier and annotation rows. Positive joins and
unions compose those bounds without using heuristic selectivity. If runtime
graph selection or input bindings can change the schedule, the explanation
does not certify an intermediate bag from the survey. Missing metadata,
unverified schedules, and overflow yield `unknown`, not a synthetic count.
The bound does not replace the intermediate-cell admission estimate.

The explanation also reports `statement-indexes`: the exact view's available
reifier-target, triple-component and annotation-value access families. `range`
means that view implements the indexed probe; `scan-default` means it retains
the graph-pruned scanning default. This is availability, not a claim that an
unbound probe selected a key range. Wrappers report the access they actually
forward, rather than inheriting a capability from a hidden inner dataset.

The two `aggregate-*` points are the third half of the same argument, for the third
producer whose per-group work an outside party — the data, not the plan — sizes: an
aggregate, built-in or a registered custom aggregate alike, folds a group's rows into
one answer, and without a dedicated pair of points that fold rode the generic
per-node accounting exactly as an unpriced property-function call once did — one
`algebra-node-entry` in and one `committed-output-row` per group out, which prices a
`GROUP_CONCAT` folding a million rows into one group exactly as it prices one folding
ten.

* `aggregate-invocation` is charged once per `(group, aggregate expression)` pair,
  from the one dispatch site in the evaluator that decides whether a given aggregate
  expression folds through a built-in's internal state machine or through a
  registered custom aggregate's accumulator — so a caller's budget prices the two
  identically, and a `SELECT` naming several aggregate expressions over the same
  `GROUP BY` charges this point once per expression per group, independent of how
  many rows any group holds.
* `aggregate-accumulation` is charged once per value the fold path would pass to its
  `step` — a built-in's argument expression evaluating to a bound term, or every
  position of a custom aggregate's argument tuple being bound — charged **before**
  the `DISTINCT` deduplication check that may go on to discard it. Producing and
  inspecting the value is the work this point prices, and that work already happened
  by the time a duplicate is discarded; `COUNT(DISTINCT ?x)` folding a million
  duplicates of one value therefore charges this point a million times even though
  the underlying accumulator's `step` runs once. `COUNT(*)` takes no argument
  expression at all and so charges this point once per row unconditionally, rather
  than never.

A row whose argument expression is honestly unbound is not a value either point
counts beyond the invocation that already ran: the argument produced no bound
value for `aggregate-accumulation` to price.

## 5. The stop signal, and the one clock read

A deadline and a cancellation are the same primitive — `StopSignal`, a host-supplied
`poll() -> Option<StopCause>` — and differ only in the cause reported.

**Implementations MUST latch.** Once `poll` returns `Some(cause)` it must return the
same cause forever. A signal that can un-trip is not a governor: a query that
observed its deadline at one charge point and a clear signal at the next would
resume past that deadline, and the caller who set it would be told the query
completed inside a budget it had already blown through.

Two implementations ship:

* `CancellationFlag` — a shareable monotone bit a host can flip from any thread.
  Latching by construction; build a new flag per query rather than resetting one.
* `WallDeadline` — the profile's **one clock reader**. It is shipped so that
  obtaining a deadline is not a caller obligation: making every caller hand-roll a
  signal would leave two callers with two different notions of "expired", which is
  the optionality this profile refuses everywhere else.

`WallDeadline` is target-split — `std::time::Instant` natively, the host's `Date.now()`
on `wasm32-unknown-unknown` — so the wasm target remains supported. The wasm half is
demonstrated by an executed Node round-trip against a real module rather than by a
green cross-compile.

It latches on **either** `now >= deadline` **or** `now < start`. The second
disjunct is the *rewind rule*: on wasm the clock is a wall clock and is
NTP-steppable, and a backwards step would make a naive `now >= deadline` test
un-trippable — a silent failure in which a query outlives a budget the caller
believes is enforced. An observed rewind is treated as expiry, never as recovered
budget, because the engine cannot distinguish a small clock correction from a large
one. The rule is enforced on both targets from one predicate.

The signal is observed on algebra-node entry and exit, at every logical charge point
when fuel is not engaged, every **`STOP_POLL_FUEL` = 4093** units when fuel is
engaged, at a ceiling crossing, and around a federated request. The exit checkpoint
is load-bearing: it prevents a signal that fires inside the final operator from being
reported as complete merely because no next node exists. The interval is a build
constant, never a knob — a caller-tunable poll interval would make the exact charge
point at which an injected deadline is observed part of caller configuration. It is
prime, is not a power of two and is not a round decimal, which reduces alignment
with common round-number ceilings. It does not guarantee coprimality with every
caller-selected ceiling. `STOP_POLL_FUEL` is part of the pinned identity (§10) because it
bounds the charged-work interval between periodic polls.

Reminder, because it is the point of §1: the wall-clock measurement in this section
is non-deterministic. The polling schedule itself is deterministic and is frozen by
the injected-deadline matrix.

## 6. Precedence (normative)

When several governors are true at the **same charge point**, the winner is fixed by
`TrippedGovernor::precedence_rank`, lower winning. The order lives beside the kernel
type so every tier resolves a simultaneous trip identically, and the match that
assigns ranks is wildcard-free so a new governor cannot be added without being
ranked.

1. A genuine `EvalError` — **outranks every governor**, and is compared where
   evaluation results are combined rather than inside the rank function.
2. `Stopped { cause: Cancelled }` — an explicit cancellation is a decision.
3. `Stopped { cause: Deadline }` — a deadline signal fired; the wall implementation
   is elapsed-time based, while a caller may inject a deterministic signal.
4. Every `Refused { .. }`, in this dimension order: `IntermediateCells`, `Fuel`,
   `AnswerRows`, `ScratchBytes`, `RemoteRequests`, `UdfDepth`, `Pages`, `Bytes`,
   `LiveBytes`. An
   **admission refusal** is decided before the first charge, so it is the earliest
   verdict any numeric governor can reach and the one that explains why nothing ran.
5. Every `Budget { .. }`, in the same dimension order. `IntermediateCells` leads
   because it defends against unrecoverable allocation failure; `Pages` and `Bytes`
   belong to the demand-paging tier and normally surface as that tier's own typed
   error, but remain ranked here so the shared order is total.

Because the stop signal is polled every `STOP_POLL_FUEL` units, fuel can cross its
ceiling *between* polls. The rule is therefore: at each charge point, resolve in
precedence order over the conditions **already true at that point**, never over
conditions that might become true later.

### 6.1 `Refused` is a distinct verdict from `Budget`

`TrippedGovernor::Refused` reports a ceiling refused at **admission**, because the
planner's estimate for an operation already exceeded it — so nothing ran and nothing
was consumed. It is a separate variant on purpose: folding it into `Budget` would put
an *estimate* in the `consumed` slot of an evidence vector every other dimension
fills with measurements, i.e. a receipt saying a query spent what it was merely
predicted to spend.

A refusal never claims completeness. An over-estimate therefore costs a caller an
answer they could have had; it can never cost them a wrong one.

## 7. The answer-completeness interval

A resource trip returns `BudgetExhausted` for an infallible view or `Incomplete`
for a fallible view that reaches a final ready checkpoint. The fallible outcome
retains the answer bound, its allocated result storage and both receipts.
Source, allocator, evaluator and engine control failures return typed errors.
Host cancellation and deadlines return typed stop errors on the fallible
route. Complete-only graph publication rejects a governor trip before publishing.
`PartialAnswers` represents three answer bounds.

| Arm | What is proven | What it licenses |
|---|---|---|
| `Certain(rows)` | a certified **lower** bound: every row here is an answer | admitting the rows as answers; the query may have more |
| `AtMost(rows)` | a certified **upper** bound: every answer is here, but some rows here may not be answers | **only the negative reading** — a row absent from this result is definitively not an answer |
| `Unknown(barrier)` | neither bound survived to the root | no rows. The `NonMonotoneBarrier` identifies the algebra node where the bound failed |

The certificate is computed by a static analysis over the algebra, in terms of
**prefix**-monotonicity rather than subset-monotonicity. That distinction is
load-bearing: `Slice(0, 1)` is not subset-monotone, so a subset certificate would
license emitting `b` for a query whose only answer is `a`.

### 7.1 The positional-prefix bit

`PartialSparqlResult::is_positional_prefix()` carries the further fact the rows
themselves do not: whether they are the true output's **first** rows, in order. This
is a relation to the complete output, not by itself a timing promise. Under a
deterministic governor, re-running the same query and snapshot with a larger ceiling
returns these rows first, so a caller can page by raising that ceiling. A wall
deadline is not deterministic: even a longer duration may stop sooner on another
run, which must therefore be treated as fresh.

When it does not, the rows are a sound sub-bag (or super-bag) whose *positions* mean
nothing. `ORDER BY` costs it; so does truncating the **right** input of a left-major
hash join, or the **left** arm of a `UNION`, both of which remove rows from the
middle of the output rather than from its end.

### 7.2 The schema of a partial result

A complete result reports the columns the query produces. A partial result reports
the columns of the evaluated branches. When the **left** arm of `JOIN`, `OPTIONAL`, `LATERAL` or
`UNION` truncates, only the left arm's columns are reported. The right arm is
deliberately never evaluated — starting a fresh subtree after the budget is spent is
unbounded work a governor must not license — and this engine chooses column *order*
during evaluation, so the right arm's columns are not derivable without doing the
work that was just refused. No row is affected; only the reported column list is
narrower, and a caller that diffs column lists across the complete and partial paths
must expect that.

Completed UNION arms can certify a prefix even when a later arm supplies no
bound. A live workspace refusal while assembling the concatenated result can
leave the first nonempty committed arm as a separately retained prefix.

### 7.3 `UPDATE` has no partial arm, structurally

`GovernedUpdateOutcome` is deliberately not `GovernedOutcome`. A partial *mutation*
is not a certifiable thing: an `INSERT`/`DELETE` that landed halfway and was reported
as "budget exhausted" is not an incomplete result, it is a corrupt store, and the
corruption is silent because every later query answers confidently from it.

So the trip arm carries the governor and the evidence and **structurally nothing
else** — there is no field partial mutations could be read out of, because there are
none. A tripped request leaves the caller's dataset handle exactly as it found it.

The mutable branch is frozen into a private handle, then the same request state
polls its stop signal before the sole assignment that publishes that handle.
Bulk named-graph declaration withdrawal also polls before each base or added
declaration, so even an empty-only DROP can stop between entries. These checkpoints
do not price graph metadata as quad mutations; the row fuel schedule is unchanged.

### 7.4 Entailment regimes are governed in two halves

Phase two — the SPARQL evaluation over the materialized closure — is governed
completely, and a trip there is an ordinary `BudgetExhausted` with certified partial
answers. Phase one — materializing the closure — honours the **stop signal and
nothing else**, and that is a semantic boundary rather than an omission: a numeric
ceiling on a reasoning run is a charge schedule, and a caller-settable one would mean
two callers materializing the same regime over the same data get different closures.
A stop signal has no such property — the closure either finishes bit-for-bit as it
would have with no signal attached, or the run ends with `ClosureStopped` and nothing
at all. See `purrdf_datalog::stop` for the full argument.

## 8. The federated transport seam

`HttpExchangeRequest::stop` can only be honoured by a transport capable of abandoning a call
it is already inside, and nothing forces a host to write one. Ignoring it is a
supported implementation, and the contract is stated for both cases:

* A transport that **ignores** `stop` is still bounded at **per-request
  granularity**, never unboundedness: the evaluator polls the signal and charges the
  request before dispatch, and inspects the outcome the moment the call returns.
* What a deaf transport loses is the **positional-prefix claim**. An honouring
  transport *abandons* the exchange, so the rows in hand are still the true output's
  first rows and retain the relation needed for deterministic resumption. A deaf
  transport *completes* the exchange and has its response discarded, so rows are
  missing from the middle of the answer rather than from its end, and the claim is
  withdrawn.
* The multiset bound survives either way — the certificate is `Certain` in both — so
  the loss is resumability, never soundness.

Both readings are pinned by the corpus's `service-*-transport-*` cases, which record
the exact number of exchanges the transport was asked to perform. That count is the
observation separating "the request was prevented" from "the request was made and its
answer discarded", which no governor evidence can distinguish.

### 8.1 The property-function relation seam

`PfCursor::next` is likewise handed no signal it is obliged to read, and a relation that
blocks forever inside one `next` degrades the stop-check granularity to one call. The
contract is stronger here than for a transport, because a relation's output is a row
**stream** rather than one atomic exchange:

* The evaluator polls the stop signal before opening a cursor and between successive
  pulls, and every emitted row crosses the per-row admission point on its way into the
  bag. That point is itself a bounded-work checkpoint, so a fired signal is observed
  there whether or not the relation ever looked at it.
* A deaf relation is therefore bounded **per row**, not merely per invocation: its extra
  row is pulled and then refused at admission rather than ingested.
* The consequence is pinned by the corpus's `property-function-*-relation-cancel-mid-invocation`
  pair, which fires the caller's flag at the identical pull through a cursor that abandons
  the invocation and one that ignores the signal entirely: the two answers are
  **byte-identical**, certificate included. Reading the signal inside an invocation is an
  optimisation, never the thing that makes the query bounded.

Both cases in that pair carry `positional-prefix=false`, and that is not the deaf/
cooperating distinction leaking through — the corpus drives the call laterally
(`?s ex:p ?m . ?s ex:pf:emit ?x`, the driving pattern joined to the call through
`LATERAL`), so the call's own emission order is not the joined output's order. A
truncation that originates inside a laterally-driven call therefore bounds the answer
from below without being able to say where in the answer the cut fell, and the licence
is withdrawn for that structural reason, independent of whether the cursor was deaf or
cooperating. The standalone shape — where the call IS the node directly under the
projection, so its own order and the output's order coincide — keeps the licence; see
the `property-function-first-row-fuel-ceiling` case and `property-fn-eval`'s own
truncation test for that half.

`rows_per_invocation` is a separate obligation and it is an **honesty contract**, not a
hint: admission control refuses a plan whose declared bound already breaches the cell
ceiling, so a bound that under-states reality turns an admission decision into a wrong
one. A genuinely unbounded generator declares `u64::MAX`.

## 9. Evidence

`GovernorEvidence` is returned on the **complete** path as well as the exhausted one,
because "completed, cost N fuel, peak M cells" is how a caller sizes a budget in the
first place. It carries consumption per dimension, the ceilings in force (echoed, so
the evidence is self-describing), and the governor that stopped the execution or
`None`.

Governor state is **operation-local**. Build one per execution: consumption is
cumulative, so a state shared across queries would drain one query's budget into the
next and produce an intermittent, essentially undiscoverable bug.

## 10. Profile identity (normative)

| Constant | Value / how to read it |
|---|---|
| `GOVERNOR_PROFILE_ID` | `purrdf-sparql-governors` |
| `GOVERNOR_PROFILE_VERSION` | `31` |
| `GOVERNOR_PROFILE_DIGEST` | derived — see below |
| `STOP_POLL_FUEL` | `4093` |

The digest is **derived, not declared**. A hand-maintained "remember to bump it when
costs move" convention is a rule enforced by discipline, which is to say not
enforced: the one time it is forgotten, a consumer's pinned identity silently
describes a schedule that no longer exists and every budget sized against it is
wrong. Hashing the table means a schedule change *cannot* keep the old identity.

It is the lowercase-hex SHA-256 of a line-oriented preimage: the profile identifier,
then the profile version, then one `label\tcost` line per `CHARGE_SCHEDULE` entry in
table order, every line `\n`-terminated. Tab and newline cannot occur in a label, so
no entry encodes two ways and no two distinct schedules encode alike. A consumer can
therefore recompute it from this document alone:

```sh
{ printf 'purrdf-sparql-governors\n31\n'
  printf '%s\t1\n' algebra-node-entry committed-output-row bgp-candidate-quad \
    path-frontier-expansion row-expression-evaluation user-function-invocation \
    remote-request-issued remote-row-ingested update-mutated-quad \
    property-function-invocation property-function-row \
    aggregate-invocation aggregate-accumulation \
    exists-probe-answered exists-definition-answered \
    exists-inner-solutions-consumed property-function-work native-function-work
} | sha256sum
# a113e6e53c612781ff3e127ec228ec8a18a11cbb2f34175684620c1426c9e9a7
```

PurRDF derives this identity with `purrdf_hash::sha2::Sha256`. The digest
needs no host entropy and is reproducible on every target, including
`wasm32-unknown-unknown`.

**What pinning the identity means.** The id and version say *which* schedule was
agreed; the digest says *exactly what that schedule is*. Together they make a fuel
number portable: two parties holding the same triple are talking about the same
events priced the same way. They say nothing about which cases were run to
demonstrate it — that is §11's job.

## 11. Normative vector corpus

The corpus is `vectors/sparql-governors/` and is **frozen**: every payload byte is
covered by a SHA-256 manifest checked on every build (`scripts/check-corpus-frozen.py`),
so a silently edited expectation fails rather than passes. It is run by
`crates/sparql-conformance/tests/governor_corpus.rs` and appears on the scoreboard in
[`CONFORMANCE.md`](./CONFORMANCE.md). See the corpus's own `README.md` for the case
inventory and file formats.

Each reproducible case pins **three** records, and keeping them apart is deliberate:

1. the **outcome discriminant**, in the kernel's own `TrippedGovernor::label`
   vocabulary;
2. the **certified rows and their certificate class** (`certain` / `at-most` /
   `unknown`, plus the positional-prefix bit);
3. **what the execution spent**, recorded independently of the rows.

A property-function or aggregate case pins a **fourth**: the metered fuel decomposed
*per charge point*, read off the per-node ledger. Fuel is one number and v5 put two
charge points inside it for the property-function seam, and v6 put two more inside it
for the aggregate fold, so a band alone cannot tell a schedule that moved one point in
a pair from one that moved the other.

The third is the one easy to omit and impossible to reconstruct afterwards: a corpus
pinning only rows could not detect a charge-schedule change that happened to cut in
the same place — the answer would be unchanged, the receipt would not, and every
budget sized against the old schedule would be silently wrong while the corpus stayed
green.

The wall-deadline smoke case is the deliberate exception: it has only the outcome
discriminant because rows and spend depend on elapsed time. Across the corpus there
are 57 cases total, of which 49 form zero, boundary, or over-bound lanes and the
remaining 8 are transport, relation, charge-seam, `EXISTS`-evidence, and wall-clock
cases.

Boundaries are **measured, never authored**. For each caller-settable dimension the
corpus carries a `zero` ceiling (must trip), a ceiling equal to the metered cost (must
**complete**, because ceilings are inclusive) and one below it (must trip); the
harness re-measures under `METERED` and re-derives that relation on every run rather
than trusting the numbers in the file.

Three of the band lanes exist to separate the two *engine-observed* property-function
charge points — `property-function-invocation` and `property-function-row`, the two the
evaluator counts for itself — from each other rather than to cover a dimension. (v8's
`property-function-work` is the third point and is not banded here: it is *reported* by
the relation, and every relation in this corpus is a scripted fixture that reports
nothing, so each of these bands carries `property-function-work 0`. The point that does
report it is exercised where a relation with real internal work lives — the embedding
kNN surface's own charge tests.) One lane drives many invocations of a relation
that emits nothing (so its band carries zero row charges), one drives a single
invocation emitting many rows, and one drives 1200 rows — above the evaluator's fork
threshold. That last one is where the parallel-invariance claim of §1 becomes a
frozen vector rather than prose: `METERED` engages the intermediate-cell counter,
while a band case sets fuel alone. A bookkeeping row bound whose outer solution-vector
layout is unrepresentable permits the same parallel driver; a reachable cell bound
retains bounded sequential production. Accounting and forecast admission remain
engaged in either case. A boundary exactly equal to the measurement and an over-bound
one unit below it must still reproduce the same charges and source-order trip.

Two more band lanes separate the two aggregate charge points from each other the same
way: `aggregate-invocation-fuel-*` folds twelve aggregate expressions over one implicit
group whose input matches nothing (so its band carries zero accumulation charges), and
`aggregate-accumulation-fuel-*` folds one aggregate expression over one implicit group
holding twelve rows (so its band carries exactly one invocation charge). Both fixtures
fold their single group to completion well inside the boundary ceiling, so the
over-bound ceiling — one unit below it — lands on the generic per-node
`committed-output-row` charge for the group's own already-computed row rather than
inside the fold itself: the row is reported at both boundary and over-bound, `complete`
at the former and a certified positional-prefix `budget-exhausted` at the latter.

### 11.1 The corpus digest, and how to pin it

```text
GOVERNOR_CORPUS_DIGEST = 37f39553602ecd25cd6da06d4b602dd443369f349fc2e58636a810e840df6186
```

It is the SHA-256 of the corpus freeze manifest, which in turn covers every payload
byte. Defining it over the manifest rather than over a bespoke traversal means a
consumer reproduces it with one command and without running any of this crate's code
— a digest only its author can compute is not one anybody can independently check:

```sh
sha256sum scripts/conformance-frozen/vectors-sparql-governors.sha256
```

The library derives the same value and the harness compares them, so the corpus
cannot change without the constant being re-pinned in the same commit.

**What this digest does and does not certify.** It pins the *evidence*, not the
behaviour: two builds agreeing on it agree about which cases and which expected
numbers were on the table, which is what makes a disagreement about behaviour
legible. Behaviour itself is pinned by `GOVERNOR_PROFILE_DIGEST`, and the corpus is
what demonstrates that a build implements it.

## 12. Versioning

`GOVERNOR_PROFILE_VERSION` is incremented by any change that could **move the point
at which a caller's budget trips**:

* a change to `CHARGE_SCHEDULE` — a point added, removed, renamed, or repriced;
* a change to the precedence order of §6;
* a change to the inclusive-boundary rule of §3.2;
* a change to how many charged events a given query performs, even when the schedule
  itself is byte-identical;
* a change to stop checkpoints, including metadata-only work and final UPDATE
  publication, even when numeric costs are unchanged.

A change that cannot move a charge — a refactor, a clearer diagnostic — does not
increment it. That restraint is what makes the number worth pinning.

| Version | What moved |
|---|---|
| 1 | the initial schedule |
| 2 | schedule byte-identical; an expression-embedded `EXISTS` stopped being re-evaluated once per pool chunk, so its fuel stopped depending on the machine's thread count |
| 3 | schedule byte-identical; the answer cap and `LIMIT` are pushed down the certified prefix-monotone spine, so a leaf under a row ceiling stops scanning at the ceiling instead of materialising its whole output. Also adds `Refused` and applies the answer cap to `CONSTRUCT`/`DESCRIBE` output statements |
| 4 | the first version whose schedule is **not** byte-identical: `update-mutated-quad` is appended, because SPARQL `UPDATE` became governable and a mutation is work a budget must be able to bound. No *query* charges it |
| 5 | `property-function-invocation` and `property-function-row` are appended, because the evaluator gained a second producer whose bag size an outside party picks: a host-supplied relation invoked from predicate position. Admission control also learns to price a call from the relation's declared row bound. No query without a registered property function charges either point |
| 6 | `aggregate-invocation` and `aggregate-accumulation` are appended, because the evaluator's third such producer — an aggregate, built-in or a registered custom aggregate alike — folds a group's rows into one answer, and that fold's init/finish and per-value work rode the generic per-node accounting until now. Both points are charged from the one dispatch site that decides which kind of fold a given aggregate expression names, so a built-in and a custom aggregate over the same group shape cost the same fuel. No query without an aggregate charges either point |
| 7 | `exists-probe-answered`, `exists-definition-answered`, and `exists-inner-solutions-consumed` are appended, because existence evaluation's strategy choice became an observable event: one memoized-probe evaluation, one per-row-definition evaluation (charged once per distinct restriction of the row to the inner's correlated variables, never once per outer row), and one row the definition path's inner materialized before its first-witness stop. The three make the probe/definition split and its witness cost readable off the evidence rather than inferred, which is what lets a ceiling be sized against the strategy a query actually takes. No query without an `EXISTS`/`NOT EXISTS` filter charges any of the three |
| 8 | `property-function-work` is appended, because v5 priced a host relation by the two quantities the *engine* can see — invocations driven and rows accepted — and for a generator relation neither is where the work is: a nearest-neighbour search examining a million vectors to return five rows charged six units, pricing a million distance computations exactly as it priced a six-row table scan. The count comes from the relation itself through `PfCursor::take_work`, the only party that can see inside its own search, and it is *spent* rather than merely recorded — so over-reporting exhausts the reporter's own caller, and under-reporting (the default, zero) can cost a receipt precision but never costs soundness, because every other ceiling stays in force unchanged. No relation written against v5's seam charges it |
| 9 | schedule byte-identical; the per-row loops of `FILTER`, `BIND`, `UNFOLD` and every aggregate pass one checkpoint: a trip already latched is observed before the next row, `UNFOLD` admits a row before it ingests it, work is reported to the stop poll exactly once, and a loop forked across threads admits only the rows the remaining fuel covers and commits them in source order, so it trips on the row, spends the fuel and keeps the prefix the sequential loop does. Charge order inside those loops, and where polls fall in forked loops, move |
| 10 | fuel schedule byte-identical; each scratch arena charges its own retention independently of aggregate buffers/state and child arenas, so an unrelated scratch charge cannot hide later computed values. Concrete identity registration, fresh blank mints and stateful child reservation copies checkpoint scratch growth immediately. Incomplete expression/template/list/SERVICE output is withheld and staged UPDATE publication is aborted on a trip. Scratch consumption and the point at which a scratch ceiling trips can move |
| 11 | fuel schedule byte-identical; eligible positive operands of ordinary joins receive incoming bindings, replacing independent-relation work with indexed candidate visits and carried rows. OPTIONAL evaluates its positive right operand per driver occurrence, moving node-entry counts and row-charge order; eligible correlated EXISTS/NOT EXISTS uses native restrictions and the first-witness definition path, moving candidate and existence-evidence charges. Carried columns change intermediate-cell widths, and admission forecasts the seeded plan with relation-local join domains. Complete answers keep their scope and bag multiplicity; fuel totals and budget-cut points can move |
| 12 | fuel schedule and query charges byte-identical; governed UPDATE polls before each bulk named-graph declaration withdrawal and after freezing its private branch before publication. Metadata-only work and the final publication boundary can observe a stop earlier, while declarations remain distinct from charged quad mutations |
| **13** | The schedule is unchanged; what `row-expression-evaluation` counts and when a scratch ceiling trips move, because `xsd:integer` and `xsd:decimal` became exact at every size: an operation on a value past machine words runs on the arbitrary-precision tower, where one product of two million-digit integers is billions of limb operations, and a value of one-digit coefficient can have a million-digit rendering (squaring `0.1` doubles its scale). Priced by one `row-expression-evaluation` like any expression, a chain of squarings could run until memory ran out under every ceiling. Every tower operation — arithmetic, comparison, unary functions, casts, the rendering of a result, `SUM`/`AVG`/`MIN`/`MAX`/`ORDER BY` and the statistical aggregates over such values, and any division under a non-default policy — now charges `row-expression-evaluation` once per base-`1e9` limb operation of its own cost bound, computed from the operand sizes alone, and admits its working bytes against the scratch-byte ceiling (refused when they would not fit beside everything already minted; not added to the running total), before it runs. Machine-word operands charge nothing extra, so a query whose numbers fit machine words buys exactly the execution it bought under v12. The charges reach the governor in evaluation order on every host: a governed `FILTER`, `BIND`, `GROUP BY` or `OPTIONAL` filter can fork under fuel/scratch ceilings when no other caller-set ceiling prevents it, each worker records every charge its rows, groups or left rows make from inside their evaluation (fuel, explicit scratch, transient working sets and the arena's growth, each admitted against the headroom at the fork), and the ordered commit makes them again in source order on the evaluation's own context, counting the workers' mints into its arena as it goes. Trips, consumption and answers are therefore those of the loops run in order (as the `wasm32` build runs them) at every thread count, and as there a trip inside an expression withholds its enclosing bag. A caller's fuel or scratch ceiling selects small blocks its workers take in input order; the workers share one running total of their spend, minted bytes included, and every worker stops once that total passes the headroom, the commit then tripping where the in-order loop does or finishing the loop in order from the first item a worker stopped at, so what a loop holds past its ceiling is about one headroom plus each worker's unreported sharing interval and row in flight. Stop-only and unlimited metering use normal chunks with the same ordered accounting. Cell accounting and forecast admission remain engaged even when the common row-ceiling helper discards a bound whose outer solution-vector layout is unrepresentable. Reachable cell limits keep bounded sequential production; bookkeeping-only cells permit eligible native and CLI `--fuel` OPTIONAL filters to fork, with fallible output reservation and ordered concatenation. Historically, on 4,400 rows of 3,125-digit integers raised to the 32nd power (about 1.75 MB of scratch per row; 67 MB to load the data), peak memory is 130, 231 and 284 MB on 1, 8 and 32 threads under a 100,000,000-byte ceiling, and 438, 505 and 536 MB under a 400,000,000-byte one. A forked loop of v12 dropped the terms its workers minted and did not keep (a query's constants, intermediate values), so it charged less scratch than the same loop run in order: `SELECT (UCASE("abc") AS ?u) {}` charges 148 bytes (74 under v12) and the `concat` corpus cases 465 (353), `exists-inner-counters` charges 153 (76), and a custom aggregate's scratch over-bound certifies the in-order fold's (empty) prefix |
| **14** | The schedule is unchanged. Exact arithmetic uses the workspace's shared binary `u64` integer engine. Numeric costs account for eight-byte limbs, multiplication and division working storage, and the decimal parsing/rendering base conversions. Admission reads constant-time binary size bounds; an uncertain decimal digit bound cannot trigger an exact-exponent shortcut. Machine-word dispatch and its inline `i128` operations remain unchanged. Remeasure arbitrary-precision fuel and scratch ceilings against the regenerated corpus. |
| **15** | The schedule is unchanged. Evidence-bearing `EXISTS`/`NOT EXISTS` retains the original body and every alternative witness rather than using the ordinary definition path's synthetic first-witness `Slice`; node/output charges follow the actual body. |
| **16** | Appends `native-function-work`. A native extension kernel admits its physical storage and charges its documented internal work chunks through the same caller's governor, polling between chunks. The previous seventeen labels retain their order and unit costs. Queries without these native calls retain their schedule. Remeasure ceilings for the selected kernel and profile. |
| **17** | The schedule is unchanged. Default exact-branch division now keeps a terminating quotient at its full scale and otherwise rounds to eighteen fractional digits, half to even. Its tower work and AVG's final division can move fuel and scratch cut points even for operands that previously took the bounded numeric path. Remeasure numeric ceilings against the new default. |
| **18** | The schedule is unchanged. Exact-only numeric values and exact temporal seconds flow through admitted evaluator arithmetic, comparison, timezone adjustment and rendering. Those operations now charge their arbitrary-precision work and retained scratch rather than the former bounded or zero-cost path. Remeasure fuel and scratch ceilings for numeric and temporal queries, including unchanged answers. |
| **19** | The schedule is unchanged. Native structural reifier probes narrow bound triple components before emitting BGP candidates, removing unrelated candidate charges. Annotation predicate/object ranges reduce physical rows visited while preserving emitted candidates. Statement-row estimates participate in join planning. Remeasure fuel, scratch and intermediate cut points for statement queries; complete RDF answers retain their bag multiplicity. |
| **20** | The schedule is unchanged. Snapshot-bound predicate/class counts, positional distinct domains and structural statement statistics guide dynamic-programming and greedy join ordering. Chronological stores distinguish conservative physical bounds from exact effective counts. Changed orders move candidate, intermediate and scratch charges; remeasure ceilings against representative queries even when complete answers are unchanged. |
| **21** | The schedule is unchanged. A decimal an operator, function or aggregate computes is rendered with a decimal point and a fractional digit (`4.0`), and `SECONDS` returns the seconds field of the lexical form with its leading zero (`05.5`, `00`). The longer text moves scratch charges and pinned costs; remeasure scratch ceilings even when numeric values are unchanged. |
| **22** | The schedule is unchanged. `SECONDS` copies the seconds field of its argument's lexical form as written (`05.500`) instead of rendering the parsed value, so it charges the bytes of that field and no decimal rendering work. Unary plus returns its operand term as written and charges nothing. The render charge of a computed whole decimal wider than the inline representation prices its `.0`, two bytes more than before. Remeasure fuel and scratch ceilings even when answers are unchanged. |
| **23** | Charge labels and prices are unchanged. Logical UDF depth is caller-settable: ordinary queries and `METERED` default to 32; `UNBOUNDED` or explicit removal eliminates that limit. Suspended functions and operators retain admitted continuations on the heap. Remeasure scratch and truncation boundaries against the regenerated corpus, and explicitly select a larger or unlimited depth when measuring deep recursion. |
| **24** | The schedule is unchanged. `live-bytes` joins the governed dimensions: a native prepared `SELECT` run under a live-byte ceiling admits its evaluator workspace against an inclusive ceiling, runs allocation-bearing work sequentially and reports the granted peak; a trip is a typed incomplete outcome. A query that sets no live-byte ceiling charges and trips exactly as under v23. Size a ceiling from the peak a repeat execution reports. |
| **25** | The charge schedule is unchanged. Cartesian joins check the host stop signal before admitting each product row. Governed SELECT cursors can deliver committed UNION rows before starting the next arm when the intermediate-cell ceiling is unbounded. |
| **26** | The charge schedule is unchanged. When the merged UNION width is fixed by the algebra, governed SELECT cursors apply the finite intermediate-cell ceiling as committed rows arrive. Completed UNION arms can certify a prefix when later work exhausts the governor. |
| **27** | The charge schedule is unchanged. With a finite cell limit, SELECT cursors can stop a UNION of basic graph patterns, property paths, joins, GRAPH and OPTIONAL before opening later arms. The merged width includes columns hidden by an outer projection. DISTINCT and REDUCED remove internal blank columns within their own operands. Each remaining column counts once across all arms. |
| **28** | The charge schedule is unchanged. A property path between two variables whose endpoint a join, `OPTIONAL` or `MINUS` binds starts its walk at the bound nodes instead of every node of the active scope, so it charges path frontier expansions for those nodes alone. Fuel and its cut points move for such queries even when the answer is unchanged; remeasure fuel ceilings for queries that join a path. |
| **29** | The charge schedule is unchanged. A property path whose endpoint a join, `OPTIONAL` or `MINUS` binds is walked from the bound nodes, and that walk is charged for its own edges and lookups. Under a live-byte ceiling no path is walked back from a bound object. A view whose lookups each read every quad (`DatasetView::lookup_reads_every_quad`) finds the bound starts of a zero-length step in one read, which charges each quad. Fuel and its cut points move for such queries even when the answer is unchanged; remeasure fuel ceilings for queries that join a path or take a zero-length step. |
| **30** | The charge schedule is unchanged. Triple patterns joined to a property path with one fixed end can be looked up at the nodes the path reaches, so they charge those lookups alone instead of every row they match in the active graph. Fuel, its cut points and the sequence of rows without `ORDER BY` move for such queries; remeasure fuel ceilings for queries that join triple patterns to a path. |
| **31** | The charge schedule is unchanged. An `ASK` stops at its first solution, and a `SELECT` that ends in a `LIMIT` stops at its last row where the pattern needs no order, grouping or duplicate check. Such a query charges the candidates and rows it reads instead of those of the whole pattern. Under a fuel ceiling each candidate is charged as it is read, and the stop signal is polled at other points. Fuel, intermediate cells, scratch and their cut points move for such queries even when the answer is unchanged. Rows are formed in blocks, and a block can reach a scratch ceiling earlier, so fewer rows can be kept. Remeasure fuel, cell and scratch ceilings for `ASK` and `LIMIT` queries. Under a live-byte ceiling such a `SELECT` reads the whole pattern; an `ASK` with a live-byte ceiling is refused with a configuration error, as under earlier versions. Where a stop or ceiling makes a property path miss a row, the path ends before the next one if a `LIMIT` or `OFFSET` above it selects by position, and its rows are certified as a positional prefix. Elsewhere the rows after the missing one are kept, and the rows are certified as answers without a position. |

Version **15** keeps the charge schedule unchanged. Evidence-bearing
`EXISTS`/`NOT EXISTS` evaluates the original body, retaining every alternative
witness and algebra nodes whose normalization could discard declarations. It
does not enter the ordinary definition path's synthetic first-witness `Slice`;
node-entry and output charges describe the body actually executed. In the two
pinned empty property-function cases, the answer, provider invocation, scratch
and output charges stay unchanged, while fuel falls from 11 to 10 because one
synthetic node is no longer entered. An installed but unused relation registry
does not select this execution path. Remeasure evidence-bearing queries' fuel
ceilings and stop cut points.

### 12.1 What a consumer must re-verify when the version moves

A version bump is not a drop-in upgrade, and the list is short because each item is
a thing a pinned number can silently stop meaning:

1. **Re-read `GOVERNOR_PROFILE_VERSION`** and confirm it now reads `31` — the version
   this section describes, and the one every other step below re-verifies against —
   then **re-read `GOVERNOR_PROFILE_DIGEST`** and confirm it matches the schedule you
   intend to price against. If the digest moved but the version did not, the build is
   lying and must be rejected rather than reconciled.
2. **Re-measure every fuel ceiling** under `QueryGovernors::METERED`, against your own
   representative queries. A ceiling sized against the previous version was sized
   against work this build may no longer do (v3, v11), may now do (v4, v5, v6, v7, v8, v13),
   or does in another order (v9, v11). **Re-measure intermediate-cell ceilings too:**
   v11 carries incoming columns and forecasts seeded execution and relation-local join
   domains. **Re-measure scratch ceilings too:** v10 counts
   retention independently and checkpoints concrete identity allocation immediately,
   and v13 admits the working bytes of every arbitrary-precision operation.
   Size a `live-bytes` ceiling from the peak a repeat execution of the same prepared
   query reports (v24). Do not scale the old number.
3. **Re-check ceilings you sized at or near a boundary.** Ceilings are inclusive, so a
   ceiling that was exactly the metered cost completed; after a bump it may be one
   short.
4. **Re-read `GOVERNOR_CORPUS_DIGEST`** and re-run the corpus against the linked
   build. A profile version without corpus evidence is a claim, not a receipt.
   The frozen corpus excludes bound path endpoints. For that case, run
   `cargo test --locked -p purrdf-sparql-eval --test bound_path_endpoints repeated_starts_and_one_shared_end_keep_multiplicity_and_order -- --exact`.
   The reverse walk from one end with 63 predecessors completes at 257 fuel
   units and stops at 256.
5. **Re-check any simultaneous-trip handling** if §6 moved: which governor a caller
   sees for a query that breaches two ceilings at once is part of this contract.
6. **Re-check caller-defined stop checkpoints.** Cartesian joins poll between
   product rows. Cursors can stop a UNION on its first row beyond the
   intermediate-cell ceiling when the merged width is fixed by the algebra.
7. **Nothing needs re-verifying for the wall deadline**, because nothing was
   guaranteed about it in the first place (§1). Do not treat a changed deadline trip
   point as a regression.

`answer-rows`, `intermediate-cells`, `scratch-bytes` and `remote-requests` ceilings
are *usually* unaffected by a version bump, because they denominate results rather
than events — but "usually" is not a guarantee, and step 2's re-measurement covers
them at no extra cost.

## 13. What a consumer pins

| Field | Source |
|---|---|
| profile id | `purrdf_sparql_eval::GOVERNOR_PROFILE_ID` → `purrdf-sparql-governors` |
| profile version | `purrdf_sparql_eval::GOVERNOR_PROFILE_VERSION` → `31` |
| profile digest | `purrdf_sparql_eval::GOVERNOR_PROFILE_DIGEST` (§10) |
| stop-poll interval | `purrdf_sparql_eval::STOP_POLL_FUEL` → `4093` |
| corpus digest | `purrdf_sparql_eval::GOVERNOR_CORPUS_DIGEST` (§11.1) |
| release | the tagged release the above were read from |

The profile id, version, schedule digest and stop-poll interval travel together on
every `QueryExplanation` as a `ProfileIdentity`, so two builds that disagree about
what a query costs cannot produce explanations that look comparable. The corpus
digest is read separately from `GOVERNOR_CORPUS_DIGEST`: it identifies the external
evidence set, not the execution that produced one explanation. The release identifies
the published artifact carrying both.

Running the corpus of §11 against a linked build turns that pin into a receipt. What
it does **not** turn into a receipt is the wall deadline — deliberately, and for the
last time: determinism is claimed for fuel, the answer cap, the cardinality/cell
ceiling, and injected poll-count signals; it is **not** claimed for elapsed time.
