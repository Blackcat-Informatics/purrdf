<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# Optimizing `purrdf-jsonschema`

Tuning guidance for compiling and evaluating JSON Schema. The contract is in the
[README](README.md).

## Automatic

- **Compile once, evaluate many.** `Registry::compile` returns an owned
  `Schema` holding constants, patterns and the resolved reference graph. It
  outlives the registry and is `Send + Sync`, so one compiled schema serves many
  instances and threads.
- **Short-circuit verdicts.** `Schema::is_valid` computes the `flag` output
  "with every short cut the verdict allows" and records no output tree.
- **Shared meta-schema state.** A `Metaschemas` set holds the parsed
  meta-schema documents and their compiled validators behind an `Arc`; every
  registry created from it with `Registry::with_metaschemas` reuses them.
- **Regular patterns use `purrdf-regex`.** The parser counts groups once.
  Regular searches and the explicit stack for lookaround, backreferences,
  scoped modifiers and large counts share one `MatchLimits` budget.
  Unanchored literals and repeated literal witnesses search the admitted
  input prefix. A hit spends steps only through the end of the witness.
- **Heap work stack.** Evaluation depth costs heap, not thread stack, so deep
  instances do not grow the stack.
- **Exact numbers.** Numbers compare and divide exactly in decimal from their
  lexeme; no float rounding path.

## Opt-in

| Need | Call |
|---|---|
| Build the shared meta-schema set once | `Metaschemas::new(documents)` |
| One-document shorthand | `Schema::from_document(&metaschemas, uri, document)` |
| Verdict only | `Schema::is_valid` |
| Full output tree | `Schema::evaluate`, then `Output::to_json(OutputFormat::Basic)` (or `Flag`, `Detailed`) |
| Bound regex work | `EvaluationPolicy::default().with_pattern_limits(MatchLimits { steps, states })`, passed to `is_valid_with_policy` or `evaluate_with_policy` (or `is_valid_with_limits` with a `MatchLimits`) |
| Bound `$ref` chains | `EvaluationPolicy::with_reference_chain_limit(n)` (default `MAX_REF_CHAIN`, 250) |
| Assert formats | `Registry::set_format_assertion(true)` |
| Default dialect | `Registry::set_default_dialect` |

```rust,ignore
use purrdf_jsonschema::{EvaluationPolicy, Schema};
use purrdf_jsonschema::ecma::MatchLimits;

let schema = Schema::from_document(&metaschemas, "https://example.org/s.json", document)?;
let policy = EvaluationPolicy::default()
    .with_pattern_limits(MatchLimits { steps: 1_000_000, states: 4_096 })
    .with_reference_chain_limit(64);
for instance in &instances {
    if !schema.is_valid_with_policy(instance, policy)? { /* reject */ }
}
```

## Maximum throughput

- **Build `Metaschemas` once per process** and start every `Registry` from it.
  `benches/validate.rs` separates the set's build cost
  (`metaschemas/build`) from `from_document`, which does not pay it per call.
- **Compile each schema once**, reuse the `Schema`, and share it across threads
  with `Arc` or by reference.
- **Use `is_valid` on the hot path.** `evaluate` records the full output unit
  tree; take it only when you need error detail, for example after `is_valid`
  returns false.
- **Leave format assertion off** unless the format check is required: it is an
  annotation by default, and enabling it adds IDNA and address checks.
- **Avoid exotic patterns.** Lookaround and backreferences leave the regular path
  for the explicit-stack matcher.
- **Parallelism.** Fan instances out to threads over a shared `Schema`; the
  crate does not parallelize for you.

## Minimum memory

- **Compile once and drop the `Registry`.** The `Schema` owns what it needs, so
  the registry's documents can be released.
- **`is_valid` over `evaluate`.** The output tree is the larger artifact.
- **Set evaluation ceilings.** `MatchLimits` (default 10,000,000 steps and
  65,536 states) bound pattern memory and time; lower them for untrusted
  patterns. Exhaustion is an `EvaluationError`, never a guessed verdict.
- **No streaming.** Instances are `purrdf_lex::json::Value` trees held in memory.

## Trade-offs

- `evaluate` costs more than `is_valid` in time and memory in exchange for the
  `basic` and `detailed` formats.
- Format assertion buys correctness and costs CPU.
- Tight policy limits turn adversarial input into an error and can also refuse
  legitimate heavy patterns.
- Compile-time meta-schema validation makes the first use of a schema dearer and
  later evaluations cheap.

`benches/validate.rs` (report-only) measures `from_document/small`,
`from_document/ref_chain_256`, `metaschemas/build`, `is_valid/1k` and
`is_valid/tree_1000` (a 1,000-level recursive instance); the repository holds
no recorded figures for it.
