---
name: conformance-testing
description: Run the purrdf W3C and first-party conformance suites for a change, read their scoreboards, and keep the expected-failure ledgers and budgets honest. Use when a change touches a conformance-graded crate, when a suite count or ledger moves, or when a conformance gate fails.
---

# purrdf conformance testing

`docs/CONFORMANCE.md` is the contract for the suites. This skill is the
procedure for running them and for reading what they report.

## Select the suites

Run the harnesses that cover the crate you changed, with the commands listed
in `docs/CONFORMANCE.md` under "Running them". Examples:

- SPARQL: `cargo test -p purrdf-sparql-conformance`
- SHACL scoreboards: `cargo test -p purrdf-shapes --test w3c_conformance -- --nocapture`
  and `--test w3c12_conformance`
- ShEx: `cargo test -p purrdf-shex`
- RDFC-1.0 and codec goldens: `cargo test -p purrdf-rdf`
- GTS vectors: `cargo test -p purrdf-gts`

`make conformance` runs the whole matrix as one scoreboard, through
`scripts/conformance-matrix.py`. Run it when a change can move several suites,
or when a reviewer asks for the matrix. Run a single harness first when only one
suite is in play.

## Read the result

- Each harness asserts its exact discovered-test total. A count that moved means
  corpus drift: find the manifest entry that disappeared or became unreachable.
- Each known gap is an XFAIL entry with a reason. A harness that now passes a
  ledgered case fails with "XPASS". Remove the entry; do not weaken the check.
- `scripts/conformance-baseline.json` holds one exact budget per suite. The
  budget may only go down. A fixed gap requires a lower budget in the same
  change, and a new gap fails until it is ledgered with a reason.

## Hard rules

- Never regenerate or edit a frozen corpus or vector under `vectors/`, a W3C
  suite, or the first-party corpora to make a count match. A count that changed
  is a finding to report.
- Never raise a budget to absorb a regression. Fix the code or report the gap.
- A suite that could not run is not a pass. Report missing tools, skipped cases
  and zero selected cases as failures of the run.
- Record the exact command, its exit status and the scoreboard line in the
  pull request. Do not paraphrase a scoreboard from memory.
