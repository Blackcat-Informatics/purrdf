<!--
SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
-->
# Contributing to purrdf

Thanks for your interest in PurRDF. This repository holds the RDF 1.2 toolkit that
several downstream projects use as their data backbone: the Rust workspace, the
Python / WebAssembly / C bindings, the GTS transport engine, and the conformance
corpora that gate all of it. Issues and pull requests are welcome.

## Ways to contribute

- **Report a bug or request a feature** — open an issue with a minimal reproduction
  (ideally a small RDF document, SPARQL query, or failing conformance vector).
- **Fix a bug or add a feature** — open a pull request against `main`.
- **Improve the docs** — corrections and clarifications to the crate READMEs and
  [`docs/`](./docs/) are very welcome.

## Design constraints that PRs must respect

Read [AGENTS.md](./AGENTS.md) and the canonical
[Rust engineering guidelines](./docs/agents/RUST_GUIDELINES.md) before editing.
They define the complete repository contracts and focused verification policy.

- **No Cargo features.** Every consumer observes the same engine behavior, and
  no first-party package declares a feature; `helper-census --no-features`
  enforces the contract.
- **The kernel stays clean.** `purrdf-core` must not depend on PyO3. Preserve
  the root and foundation dependency ring fences declared in `layers.toml` and
  enforced by `make rdf-core-hygiene`.
- **Determinism.** Serializers and the GTS writer are byte-deterministic. A change
  that alters emitted bytes must update the affected goldens/vectors and explain why.
- **Conformance corpora are the contract.** W3C SPARQL, SHACL, RDFC-1.0 fixtures,
  and the frozen GTS vectors in [`vectors/`](./vectors/) must stay green. The GTS
  wire format itself is governed in
  [`gmeow-gts`](https://github.com/Blackcat-Informatics/gmeow-gts) — spec-level
  changes start there, not here.

## Development

Install Node.js and ensure `node` is on `PATH` before running the native Rust
tests. The pattern-emission conformance oracle executes Unicode ECMAScript in
Node; `make check`, `make test`, and `cargo test --workspace` require it. CI
installs Node.js 24 explicitly. The oracle is mandatory and does not skip when
Node is absent.

The host-only native profiling safety and Cargo configuration tests use the
workspace's owned temporary directories under Cargo's target directory. The
configuration absence probe reads from the filesystem root with an isolated
`CARGO_HOME` inside its fixture; it writes no files at the filesystem root.
That root must have no Cargo configuration, since clearing the environment and
selecting `CARGO_HOME` do not disable Cargo's ancestor discovery. Configured and
malformed configuration probes run inside their owned fixtures. Measured
profiling arms still require their task-owned `/opt` disk locations outside the
source tree; the execution and hosted reclamation entry points enforce them.

```bash
make doctor     # what this machine actually enforces (run when a gate prints SKIP)
make metadata   # regenerate + verify generated artifacts (loss matrices, queries)
make check      # fmt, build, tests, hygiene gates
make bench      # purrdf_testkit::bench benchmarks
make wasm-pkg   # build the ESM/wasm package
make capi-bundle # build libpurrdf, purrdf.h and purrdf.pc and the C tarball
```

Select focused checks for the behavior and consumers changed. Required hooks
and release gates still run fully. `make check`, `make conformance` and rustdoc
are separate lanes; a pass in one does not satisfy another required lane.
Completion alone does not require running every lane or repeating checks an
imminent hook will execute. Report the exact scope and any missing acceptance.

### A SKIP is not a pass

Several gates degrade to `SKIP` when a tool is missing locally and hard-fail in
CI instead. `make doctor` prints which ones are inert on your machine and why.
The distinction that matters most: if `rustup` is not on `PATH`, then
`rust-toolchain.toml`'s nightly channel is **not enforced locally at all** —
`cargo` resolves to whatever is on `PATH` — and `make wasm` can neither detect
nor install the `wasm32` target, so it skips silently. That is a different
situation from "the target is not installed", and `make doctor` says which one
you are in.

### Benchmarks

Benches are **report-only** and never gate; PurRDF asserts no speedups (see
`docs/BENCHMARKS.md`). They run weekly and on demand from
`.github/workflows/benchmarks.yaml`, not on every push.

`cargo bench --workspace` works. `bindings/python` sets `test = false` and
`bench = false` on its lib because a PyO3 `extension-module` cannot link as an
executable (it leaves the CPython API unresolved for the interpreter to supply
at `dlopen` time), and `test = false` does **not** disable the auto-generated
BENCH target. The benchmark workflow names crates individually.

`[profile.bench]` inherits `lto = "fat"` and `codegen-units = 1` from
`[profile.release]`, so a full bench build is slow; naming the crate you care
about is usually what you want:

```bash
cargo bench -p purrdf-sparql-eval --no-run --locked
```

### Reclaiming disk from stale cargo build directories

If this machine sets `[unstable] build-dir-new-layout` in `~/.cargo/config.toml`,
cargo keys each build directory on a hash of the **workspace path**, so every
worktree gets its own tree and those trees **outlive the worktree by design** —
nothing cleans them up when the worktree is deleted. On a checkout with heavy
branch or worktree churn they accumulate without bound and can fill the disk.

`scripts/sweep-cargo-build-dirs.sh` maps each hash directory back to the
workspace that created it and reports the ones whose workspace no longer exists.
It prints by default and deletes only with `--delete`:

```bash
bash scripts/sweep-cargo-build-dirs.sh            # report only
bash scripts/sweep-cargo-build-dirs.sh --delete   # remove orphans
```

## Versioning & releases

**Semantic versioning.** A breaking API change requires a **major** bump; a
**minor** bump is additive and API-compatible, and a **patch** bump is bugfix-only.
The crates.io crate
suite, the PyPI `purrdf` package, the npm `@blackcatinformatics/purrdf` package,
and the `CITATION.cff` citation record share **one** workspace version and ship in
lockstep — CI runs a version-coherence check that fails if the four sources
disagree.

**MSRV.** The supported floor is `rust-version` in `Cargo.toml` (**1.101**)
on the **stable** channel, and CI enforces it with a dedicated MSRV job. That floor
is what you build against as a consumer; it is unaffected by the toolchain
contributors run. Raising the MSRV is a notable, changelog-recorded change that
rides a minor bump and never ships in a patch release.

**Development toolchain.** `rust-toolchain.toml` names a **floating nightly** for
local work and ordinary CI gates, because nightly clippy and rustdoc carry lints stable
lacks and its default borrow checker is the stronger one — so a gate finding is a
real finding, not a channel artifact. It floats rather than naming a date because
a date would freeze that surface and turn every later sharpening into debt nobody
sees. The *source* uses
zero nightly (unstable) features: there are no `#![feature(...)]` attributes anywhere in the workspace
and adding one is rejected, which is exactly what the MSRV job proves on every PR.
Release artifacts are built on stable. If you have `rustup` installed, the pin
applies automatically; `helper-census --cargo-policy toolchain` (part of `make check`)
fails if a CI workflow ever drifts from it.

**Changelog.** Write **conventional-commit messages** (`type(scope): summary`, e.g.
`feat(sparql): ...`, `fix(gts): ...`) — they feed the generated changelog, so their
wording becomes the release notes.

Release mechanics (tag-driven trusted publishing, provenance, SBOMs) live in
[`docs/RELEASE.md`](./docs/RELEASE.md).

## Before you open a pull request

- Run the focused checks selected for the affected behavior and consumers, and
  all required hooks and release gates. Describe the executed scope accurately.
- Keep the inherited workspace lint table (pedantic + nursery) warning-free;
  CI denies warnings. Prefer fixing code over adding `#[allow]`; a justified
  allowance must be tightly scoped and explain its reason.
- Every source file must carry an SPDX `MIT OR Apache-2.0 OR MulanPSL-2.0` license header.
- Keep changes focused; describe **what** changed and **why** in the PR description.

## Licensing of contributions

Contributions to **purrdf** are accepted under **MIT OR Apache-2.0 OR
MulanPSL-2.0** and, under the
project CLA, under terms that permit separate proprietary/commercial licensing.

By submitting a contribution you agree to license it under the terms above. For the
dual-licensing reservation to extend to your contribution, you agree to license it to
Blackcat Informatics® Inc. under terms that permit relicensing, including under
proprietary terms.

Contributions are subject to the Blackcat Informatics® Inc.
[Individual Contributor License Agreement v2.0](https://gist.github.com/paudley/9dc0e45e79ad668b4c74b6c55a93e710).

Every pull request into `main` must pass CLA Assistant’s `license/cla` check.
This includes documentation changes and small fixes. If CLA Assistant asks
you to sign, follow the link on the pull request and sign in with GitHub.

Your signature covers contributions to Blackcat-Informatics repositories
whose contribution guides refer to this agreement when you submit your work.

See [`LICENSING.md`](./LICENSING.md) for the full licensing scheme and
[`docs/CONTRIBUTOR-AGREEMENTS.md`](./docs/CONTRIBUTOR-AGREEMENTS.md) for the
agreement text, the record of its acceptance and the commit from which a review
of provenance starts.

Contributors are responsible for the provenance and licensing of everything they
submit, regardless of the tools, methods or assistance used in its creation.

## Conduct

Be respectful and constructive — see [`CODE_OF_CONDUCT.md`](./CODE_OF_CONDUCT.md).
