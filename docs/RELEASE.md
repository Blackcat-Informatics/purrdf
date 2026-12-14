<!--
SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
SPDX-License-Identifier: CC-BY-4.0
-->

# Release Process

PurRDF publishes Rust crates to crates.io from the GitHub Actions workflow
`.github/workflows/release-cargo.yaml`.

The release lane follows the `gmeow-gts` cargo release pattern:

- release tags are `rust-v<version>`;
- every workspace crate version must match the tag version;
- the workflow uses pinned actions and no dependency cache in the privileged
  publish job;
- native verification, WebAssembly verification and audited artifact preparation
  run concurrently. Native and WebAssembly jobs keep separate compiler caches;
- crates are packaged before publication;
- the release crate set is checked on `wasm32-unknown-unknown`;
- each `.crate` package receives a GitHub build-provenance attestation;
- the package set receives an SPDX SBOM and SBOM attestation;
- crates.io publication uses Trusted Publishing through GitHub Actions OIDC,
  not a long-lived repository secret.

After the Cargo publisher succeeds, a read-only quickstart job checks the
facade crate's registry checksum and build provenance, then runs the Rust
programs from both tagged READMEs against that exact published version on
stable Rust. The run artifact retains the sources, lockfile and both results.
To check an older immutable release without publishing again, run
**Check the published Rust quickstart** from `main` with its `rust-v` tag.

## Dependency advisories

The [dependency advisory workflow](../.github/workflows/dependency-advisories.yaml)
audits every shipped lock and installed release tool on pull requests, on pushes
to `main`, daily, and as a prerequisite job of each release workflow. The
`advisory-gate` tool of `helper-census` inventories, checks and judges the
scanners' native reports.

- **Cargo locks.** Every tracked `Cargo.lock` is scanned by cargo-deny against a
  RustSec snapshot, with all features and no platform filter. Yanked versions
  come from the retained crates.io index records.
- **npm, Python and tool locks.** `package-lock.json`, `uv.lock`, uv script locks
  and hashed requirements files are scanned by osv-scanner offline, against a
  GitHub advisory database snapshot. Tracking a lock format with no advisory
  route (for example `yarn.lock`) fails the audit.
- **PyPI yanks.** `advisory-gate pypi-pins` lists every registry version that the
  uv locks and hashed requirements files pin. The audit reads the PyPI release
  record of each (the `yanked` state of the release and of its files) and fails
  on a yanked version or a pin without a record. npm has deprecation notices
  but no yank, so npm locks have no yank check.
- **Installed release tools.** [`.github/advisory-tools.toml`](../.github/advisory-tools.toml)
  maps each acquisition key of `release-downloads.tsv` to a package whose
  advisories are checked, or states why no advisory data exists. A release
  download missing from the ledger fails the audit.
- **Snapshots.** Both databases are pinned by commit (`RUSTSEC_REVISION`,
  `GHSA_REVISION`). A missing, mismatched or older-than-seven-days snapshot fails
  the run; move the pin to a reviewed upstream commit. A run for a tag judges
  snapshot age and exception expiry at the tag's tagger date instead of the
  current time, so every attempt and retry of one release, however late, agrees
  with the moment the version was authorized, while a tag cut after the pins
  expired fails at once. `make release-tags` creates annotated tags, and a tag
  without a tagger date fails the audit; a lightweight tag that was pushed before
  any publication is deleted locally and on `origin` and created again with
  `git tag -a`. Runs for a branch, pull request,
  schedule or dispatch use the current time.
- **Exceptions.** [`advisory-exceptions.toml`](../advisory-exceptions.toml) is the
  only way to accept a finding. Each entry names the advisory, package, version,
  lock, dependency path, compensating control, owner and grant date, and expires
  within 90 days. Pattern characters, expired entries and entries that no
  scanner reports fail the run. A Cargo finding is reached through every simple
  chain from a workspace root to the package, and each chain needs its own
  entry: an entry for one route does not accept another. A package with more
  than 128 such chains fails the audit; move to a fixed version instead.

The `advisory-evidence` Actions artifact retains the source revision, the lock
state digest, snapshot revisions, scanner versions and reports, the resolved
Cargo graphs, the registry records, the exception ledger and `evaluation.json`.

### Release preparation

The lock state digest covers the SHA-256 of every audited lock and the
installed tool inventory. `make release-tags` runs `make release-advisory-evidence`,
which requires a successful audit run of the exact `HEAD` commit and recomputes
the digest from the tree (`advisory-gate verify-evidence`); any difference
stops the release. Each tag-triggered release workflow also runs the audit on the tagged
commit before it publishes; the recovery paths that republish an earlier
qualified release do not.

The audit tooling, the exception ledger and the tool ledger always come from the
revision that runs the workflow; the audited source is checked out beside them
and is only read. A protected-`main` dispatch of the Python release with
`publish` enabled therefore audits the qualified 5.0.1 source with the gate and
ledgers of `main`. The locks that the audited source tracks are audited; the set
of locks that every checkout must ship is enforced on the revision that runs the
workflow.

## Cutting a release

The suite ships **one** version to crates.io, PyPI, and npm. Cutting a release
is a single coherent flow from `main`, using the version-coherence gate and the
`make` helpers so the three lanes can never drift:

```sh
# 1. Bump all three version sources in lockstep (fails unless they end up equal).
make bump VERSION=0.2.2

# 2. Re-key the version-keyed WatDiv pins in scripts/benchmark-acquire.py
# (every `.purrdf-<version>` suffix in WORKLOAD_PINS) to the bumped version. The
# self-test refuses a mismatch with Cargo.toml, so the lanes never report "no pin"
# for the binary they built. Re-measure the answer counts under the new binary
# rather than carrying the old values forward, and record the measurement.
python3 scripts/benchmark-acquire.py --self-test

# 3. The bump regenerated the committed C-ABI header (PURRDF_MAJOR, PURRDF_MINOR and
# PURRDF_PATCH come from the version); make capi-check fails while it differs from
# the header generated from the sources.
make capi-check

# 4. Complete the release notes, preserving existing migration guidance.
# Rename the Unreleased section to the bumped version and release date.
# Use make changelog only for history-generated notes (see below).
# Add the reviewed short summary at docs/releases/<version>.md.

# 5. Refresh the documentation that describes the public API (see below).

# 6. Review, then commit the bump, re-keyed pins, generated header, changelog, summary and
# refreshed documentation.
git add -A && git commit -m "chore(release): 0.2.2"

# 7. From an up-to-date main, run every release gate, then push all three tags.
make release-tags VERSION=0.2.2
```

Step 5 updates [USING_PURRDF_FOR_FUN_AND_PROFIT](./USING_PURRDF_FOR_FUN_AND_PROFIT.md),
[HOW_TO_OPTIMIZE](./HOW_TO_OPTIMIZE.md) and the per-crate `OPTIMIZATIONS.md` files the
two guides link, before the tag. Check that:

- every published crate and every directory under `bindings/` has exactly one entry in
  the using guide, and no entry names a crate that no longer exists;
- each entry's purpose, public items, dependents and pairings match the release's public
  API and `Cargo.toml` files, and every "Outside PurRDF" use names items that still exist;
- the optimization guide and each linked `OPTIMIZATIONS.md` describe the release's
  measured behavior, hot paths and benches, and every link between the pages resolves;
- `make book` renders them: it generates the guide pages of The PurRDF Book from those
  sources and fails on a link that cannot be rewritten, and `helper-census --crate-docs`
  fails when the book's table of contents or a crate-root documentation link does not
  match the packages. The book build is the check that the guides publish.

`make release-tags` refuses to run unless the working tree is clean, the branch
is `main` and synchronized with `origin/main`, `scripts/check-versions.py`
passes, `VERSION` matches the tree, the full changelog section and validated
reviewed summary exist, and none
of the three tags already exists locally or remotely. It then runs the Rust and
wasm workspace gate, the C-ABI header check, the native Python binding
suite, the optimized npm/wasm package tests, and `make w3c-earl`, which
regenerates the two W3C SHACL implementation reports for the commit about to be
tagged. Only after every
surface passes does it recheck the clean synchronized state and atomically push
`rust-v0.2.2`, `py-v0.2.2`, and `npm-v0.2.2` together. No tag is created before
the complete cross-surface preflight passes. Each tag triggers its own lane
(below); the cargo lane additionally publishes a GitHub Release using the
committed reviewed summary, with a link to the complete changelog.

The per-lane tag commands in the sections below remain valid for a single-lane
re-release, but the coherent path above is the default.

## Trusted Publisher Setup

Configure one crates.io Trusted Publisher entry per crate:

| Field | Value |
| --- | --- |
| Publisher | GitHub Actions |
| Owner | `Blackcat-Informatics` |
| Repository | `purrdf` |
| Workflow | `release-cargo.yaml` |
| Environment | `(none)` |

Use that same publisher configuration for these crates — the list below is the
one in [`scripts/release-crates.sh`](../scripts/release-crates.sh), which the
workflow, the bootstrap script and the crates.io preflight all source, and which
`scripts/check-doc-claims.py` checks this list against:

- `purrdf-alloc-probe`
- `purrdf-hash`
- `purrdf-regex`
- `purrdf-testkit`
- `purrdf-stack`
- `purrdf-par`
- `purrdf-lex`
- `purrdf-model-derive`
- `purrdf-model`
- `purrdf-events`
- `purrdf-iri`
- `purrdf-xsd`
- `purrdf-cdt`
- `purrdf-jsonschema`
- `purrdf-deflate`
- `purrdf-zstd`
- `purrdf-ed25519`
- `purrdf-aes`
- `purrdf-core`
- `purrdf-gts`
- `purrdf-geo-kernel`
- `purrdf-columnar`
- `purrdf-datalog`
- `purrdf-entail`
- `purrdf-sparql-algebra`
- `purrdf-sparql-results`
- `purrdf-sparql-eval`
- `purrdf-capnp`
- `purrdf-hnsw`
- `purrdf-text`
- `purrdf-retrieval`
- `purrdf-rdf`
- `purrdf-conformance-kit`
- `purrdf-markdown`
- `purrdf-mime`
- `purrdf-org`
- `purrdf-json`
- `purrdf-toml`
- `purrdf-yaml`
- `purrdf-slice`
- `purrdf-shapes`
- `purrdf-geo`
- `purrdf-shex`
- `purrdf-validate`
- `purrdf-glob`
- `purrdf`
- `purrdf-wasm`

The *order* of that list is gated too: `scripts/check-publish-order.py` proves
on every `make check` that it is a topological order of normal **and**
dev-dependencies, which is what lets `cargo publish` verify every crate — see
[Verification](#verification-is-on-and-why-it-was-off).

crates.io requires a crate to exist before a Trusted Publisher can be
configured for it, and refuses to create one from a Trusted Publishing token —
its publish handler answers `Trusted Publishing tokens do not support creating
new crates. Publish the crate manually, first`. Creating a record is therefore
the **only** thing an API token does in this release process; later versions
are published through Trusted Publishing.

### New crates: set up publishing before tagging

Create new crate records before cutting the release tags. This lets the
maintainer configure Trusted Publishing while the release checks run, so the
first tagged run can publish the complete workspace in dependency order.

1. Complete the real crate in the workspace at the intended release version.
   Separately, create an isolated package outside the workspace with the same
   crate name, version `0.0.0`, no dependencies, and an empty `#![no_std]`
   library. Include the normal license and repository metadata, and a README
   stating that this version creates the registry record and exposes no runtime
   API. Keep the workspace version and dependency requirements at the real
   release version; the isolated package is not part of the release source.
2. Prepare all isolated packages and inspect the retained archive receipts, then
   publish only missing records. The script verifies the entire set before its
   first upload; it refuses token publication to an existing record.

   ```sh
   bash scripts/bootstrap-crates-io.sh --prepare --output /tmp/purrdf-empty-check
   bash scripts/bootstrap-crates-io.sh --publish --output /tmp/purrdf-empty-publish
   ```

   Empty-package verification uses the installed Rust compiler and its Cargo
   executable; it installs or selects no other toolchain. The retained receipt
   records the compiler version. Functional release builds retain their separate
   stable-toolchain policy.

   Both commands use fresh directories outside the workspace. Publication uses
   `CARGO_REGISTRY_TOKEN` or `CARGO_TOKEN` without displaying its value. Normal
   package verification, native tests, wasm checks and exact empty-source and
   license-byte audits remain enabled.
3. On the new crate's crates.io **Settings** page, add the Trusted Publisher
   using the table above and enable **Require trusted publishing**. Repeat for
   every new crate. The publisher entry and the lock are separate requirements;
   the public record's `trustpub_only` field proves the lock, not the entry.
4. Once each record exists, remove it from `PURRDF_UNBOOTSTRAPPED_CRATES` in
   `scripts/release-crates.sh` and update the bootstrap status below. Commit
   those changes with the release preparation. Before tagging, require both
   checks to pass:

   ```sh
   python3 scripts/check-doc-claims.py
   bash scripts/check-crates-io-records.sh --require-all
   ```

5. Follow the normal release steps above. With the ledger empty and every
   publisher configured, the trusted lane publishes every functional crate
   version in one run, without pausing for token publication. The isolated
   `0.0.0` package needs no unreleased dependencies. Functional implementations
   are published only by the normal Trusted Publishing workflow.
6. After the functional release is published, set `new_crate` to its registered
   name and yank its `0.0.0` version using a token with the separate **yank**
   permission, with `CARGO_REGISTRY_TOKEN` already exported by the caller:

   ```sh
   : "${CARGO_REGISTRY_TOKEN:?a token with yank permission is required}"
   rustup run stable cargo yank --version 0.0.0 "$new_crate"
   ```

   Yanking prevents new dependency resolutions from choosing the bootstrap
   version while retaining the crate record and publisher settings. Keep those
   records; deleting a crate would undo the setup. Yank can be reversed with
   `cargo yank --undo --version 0.0.0 "$new_crate"`.

### Outstanding bootstrap: `purrdf-regex`, `purrdf-model-derive`, `purrdf-model`, `purrdf-capnp`, and `purrdf-org`

Five crates are in the release set above without crates.io records.
`purrdf-regex` is the **third** crate in the publish order.
`purrdf-model-derive` is the **eighth** crate in the publish order.
`purrdf-model` is the **ninth** crate in the publish order.
`purrdf-capnp` is the **twenty-eighth** crate in the publish order.
`purrdf-org` is the **thirty-sixth** crate in the publish order.
Create their empty registry records and configure Trusted Publishing before
cutting the release tag. The strict preflight verifies **Require trusted
publishing** on every release record (`trustpub_only=true`).

Each bootstrap record is an empty, dependency-free **0.0.0** version that
exposes no runtime API. The bootstrap script never publishes a functional
implementation and never token-republishes an existing record. After the
functional release, yank the empty versions while retaining the records and
publisher settings (step 6 above).

### Yanking bootstrap placeholders

* **Yank is a separate permission from publish.** A crate's required Trusted
  Publishing lock does not grant or deny
  yank — that needs an API token carrying the yank scope, and the release
  workflow's trusted session cannot do it. This step is always manual.
* **It is reversible** (`cargo yank --undo --version …`), which is what makes it
  the right tool here rather than a request to crates.io support.

For new crate records, use the upfront setup procedure above. It keeps
registry setup separate from the functional release and lets the first trusted
release run complete without a bootstrap interleave.


## Changelog and release notes

The changelog includes reviewed migration guidance and entries generated from
conventional-commit history by [git-cliff](https://git-cliff.org/), configured
in `cliff.toml`. Preserve existing hand-authored notes when preparing a release:
complete the entries and rename `## [Unreleased]` to the bumped version and
release date. Commit subjects do not capture all consumer migration steps.

`make changelog` regenerates the whole file and refuses to overwrite
hand-authored release notes. For history-generated notes, install the pinned
generator once:

```sh
cargo install git-cliff --version 2.13.1 --locked --no-default-features
```

When generating from history, run `make bump` **first**:
`make changelog` reads the just-bumped workspace version out of `Cargo.toml` and
passes it to git-cliff as `--tag rust-v<version>`, so the pending (still untagged)
commits are stamped under a real `## [<version>]` header instead of landing in
`## [Unreleased]`. The version being cut must already be the tree version when
you regenerate; the release guard requires exactly one matching full changelog
section alongside the short summary:

```sh
make changelog   # stamps the bumped version as the changelog release header,
                 # then re-checks that no #NNN tokens leaked
```

`cliff.toml` groups entries by conventional-commit type, treats the `rust-v*`
tags as the release boundaries, and strips every `#NNN` issue/PR token so the
committed changelog stays clean under the repository's issue-reference lint.
The generation is offline and order-stable: running `make changelog` twice on
the same history (at the same tree version) yields byte-identical output.

The GitHub Release notes are **not** regenerated at tag time. Complete and commit
`docs/releases/<version>.md` with the exact `# PurRDF <version>` heading, concise
consumer changes and links to the tagged full changelog, migration guidance and
registries. `scripts/check-release-notes.py` validates its workspace version,
visible prose and 64 KiB UTF-8 size ceiling before tags and before crate
publication. It copies the exact committed bytes, without truncation or a
fallback to the full history. The workflow makes no repository commits.

The GitHub Release is titled `PurRDF <version>` and hosts the Linux x86_64 GNU C
SDK tar, its license receipt, the Cargo archive license receipt, the text
lexicon data tar, the tagged source archive and its license receipt, and the two
W3C SHACL EARL reports, `purrdf-shacl-earl.ttl` (SHACL 2017) and
`purrdf-shacl12-earl.ttl` (SHACL 1.2). It also hosts the
[Linux CLI packages](#linux-cli-packages). The workflow generates the reports with
`make w3c-earl W3C_EARL_DIR=target/dist` on the tagged commit before writing
`SHA256SUMS`. The manifest hashes every other uploaded file, with one
sorted `<SHA-256>  <basename>` line per file. Preserve the full `CHANGELOG.md`
history and commit both notes sources **before** pushing the release tag.

`purrdf-source-<version>.tar.gz` carries the exact tree named by the Rust release
tag under one versioned directory. It uses the tagged commit's timestamps and
omits gzip's filename and timestamp. Untracked build products, local working
files and Git history are outside this archive. The source license receipt
binds the archive digest and commit to the tagged licensing inventory and checks the
first-party license texts, documentation grant, and licensing guidance against
the archive bytes. Vendored material retains its own notices and grants in the
tree. The workflow attests build provenance for both the archive and its
license receipt. The GitHub-generated source ZIP and tar.gz are separate and
are not covered by `SHA256SUMS`.

GitHub release immutability locks every asset when the release is published.
`scripts/publish-github-release.py` therefore creates or reuses a **draft**,
attaches the complete asset set, downloads and verifies its sizes, GitHub SHA-256
digests and the retained checksum manifest against the audited local files,
then publishes the draft. It checks that the remote tag resolves to the exact
workflow commit before uploading and again before publication. Only a literal
404 lookup permits creating a release; authentication and transport failures
stop the lane. An upload or verification failure leaves a draft for the same
tagged workflow to resume. See GitHub's
[immutable release procedure](https://docs.github.com/en/code-security/concepts/supply-chain-security/immutable-releases).

An already published release is verified **read-only** against its retained
checksum manifest and downloaded assets, rather than against a fresh rebuild.
Its tag identity, reviewed notes and complete tagged asset set must match.
Missing or corrupt assets fail the lane explicitly; the publisher never
deletes a release, recreates it or moves a tag to work around immutability.

Cargo publication separately waits until both the crates.io API and Cargo's
sparse index serve each exact **unyanked** version with matching checksums.
API visibility alone cannot prove a dependent package can resolve the new
version. This bounded propagation check also runs for versions an earlier
attempt already uploaded, so resumed publication cannot skip the evidence its
dependents need. Malformed identities, yanked versions and checksum mismatches
stop immediately; an index that has not propagated times out visibly.

### Typed model consumer checks

Qualify the model workflows from the `.crate` archives for the release
candidate, not from workspace path dependencies or a different cached release.
Verify each archive's digest and recorded source revision before extracting it
into a fresh directory. Point a separate consumer's dependencies at the
extracted packages and resolve the other PurRDF crates against the same
package set. Verify the resolved paths and run the consumer with a locked graph.
Review the [model migration guide](MIGRATION-5.0.md#adopting-the-model-derive)
against the same archive version.

- Run the [Rust-first configuration](../crates/model/examples/wire_config.rs)
  and [independent codec](../crates/model/examples/independent_codec.rs) as
  standalone consumers of `purrdf-model`. Build the same configurations for
  `wasm32-unknown-unknown`. Inspect `cargo tree -e normal,build --target all`
  and the lockfile. The runtime, its host derive and JSON/CBOR consumer must
  have no third-party Cargo packages.
- Run the [SHACL resource model example](examples/shacl-rust-model/README.md)
  as a consumer of the extracted `purrdf` package, following its archive
  instructions. Its build script compiles the caller's shapes into Rust, and
  its executable reads, follows a reference and writes a named graph with
  the generated types. Both the build dependency and the normal dependency
  must resolve to the same archive.
- Run the [RDF fidelity example](../crates/purrdf/examples/model_fidelity.rs)
  with only `purrdf` as a direct dependency. Assert that the plain-text
  mapping refuses the directional literal at its declared field and that
  the native mapping round-trips the value.
  Record third-party packages inherited by the actual RDF adapter and the
  umbrella separately from the standalone consumer.
- Run the [typed JSON comparison](examples/model-comparison/README.md)
  separately and save both the timing and allocation evidence with build
  and host conditions. Point the manifest's `purrdf-model`,
  `purrdf-testkit` and `purrdf-alloc-probe` paths at the extracted candidate
  archives, not at checkout directories, and confirm with `cargo metadata`
  that all three resolve to those archives before measuring. Its
  comparison-only dependencies must not appear in the release-package graphs.

## Linux CLI packages

The Rust release builds one static musl CLI for Linux `x86_64` and one for
Linux `aarch64`. Neither requires a dynamic loader or uses build-host CPU
extensions. The native Ubuntu 24.04 runners supply musl development and package
utilities from signed Ubuntu repositories. Rust uses a digest-pinned GNU-host
compiler and the matching verified musl target libraries. The workspace
release profile uses optimization level three. The build links the installed
static musl library and startup files, with the unwind archive taken from the
pinned Rust target sysroot.
The notice bundle retains the system musl copyright alongside the pinned
compiler's standard-library and unwind notices.

Choose the Debian or RPM package for a system-managed installation. Both
install `/usr/bin/purrdf` and `/usr/share/licenses/purrdf`. Use the `.tar.bz2` archive for unpacking under a
directory you control. It contains `bin/purrdf` and the complete notice bundle.
The standalone `.bz2` decompresses to the same executable without an archive
wrapper. Set its executable bit after decompressing and retain the matching
tarball for the license and runtime notices. The manifest and build provenance
bind all four formats for each architecture to the tagged release.

Package a local optimized musl build on the target Linux architecture with GNU
binutils, coreutils, tar, bzip2, diffutils, cpio, dpkg and RPM tools installed.
Use the workspace version, exact build target and source timestamp. Prepare the
resolved CLI dependency notices, Rust standard-library notices and the
copyright accompanying the musl library used to link the executable.

```sh
umask 022
mkdir -p target/cli-link
cp "$(rustc --print target-libdir --target "$target")/self-contained/libunwind.a" target/cli-link/
RUSTFLAGS="-C linker=musl-gcc -C link-self-contained=no -C link-arg=-static -L native=$PWD/target/cli-link" \
  cargo build --release --locked --target "$target" -p purrdf-cli --bin purrdf
python3 scripts/package-licenses.py --write --profile cli --recipient-root target/cli-recipient
notices=target/cli-recipient/licenses
python3 scripts/package-licenses.py --runtime-dir "$notices/runtime"
install -D -m 644 /usr/share/doc/musl/copyright "$notices/musl/COPYRIGHT"
rustc --edition 2024 -D warnings scripts/package-release-cli.rs -o target/package-release-cli
target/package-release-cli "$version" "$target" "target/$target/release/purrdf" \
  "$notices" target/cli-dist "$(git show -s --format=%ct HEAD)"
```

Use a native GNU-host compiler with the musl target installed and a new output path
for each assembly. The packager checks architecture, static linkage, executable
version and extracted payloads. Compare package bytes using the same input
binary, notices, source timestamp and versions of the packaging tools. The
release workflow also installs and removes each native package in a separate
empty root before accepting it. Changes to the packaging tools or release
wiring run the same read-only qualification workflow for both architectures
on pull requests, without tagging or publishing a release.

## Tag Release

After the release commit is on `main` and all Trusted Publisher entries exist,
push one release tag:

```sh
git tag -a rust-v0.1.5 -m "rust-v0.1.5"
git push origin rust-v0.1.5
```

The workflow refuses before publication if any release crate lacks its record
or publishing lock, or the bootstrap ledger has not been reconciled with the
registry. See [bootstrap status](#outstanding-bootstrap-purrdf-regex-purrdf-model-derive-purrdf-model-purrdf-capnp-and-purrdf-org).
The workflow publishes functional crates in the declared dependency order and
skips a version already present. Retry failed jobs with
`gh run rerun <run-id> --failed`. The publish job
uses the artifact from the successful preparation job in the same run. Its own
time budget starts when publication begins.

If an earlier tagged run completed verification and audit but stopped during
publication, resume from its retained artifact. Use the original run ID, tag
and stable Rust version reported by its install step:

```sh
gh workflow run release-cargo.yaml --ref main \
  -f tag="$tag" -f source_run="$run_id" -f toolchain="$rust_version"
```

The workflow checks the original run against the current remote tag. It
verifies the retained distribution and its provenance, then matches packages
from the exact tagged checkout against the retained crate audit. The trusted
publisher acquires its token after those checks. It continues in dependency
order and publishes the GitHub Release after the full crate set is available.

## PyPI Release

The two Python distributions are published by `.github/workflows/release-pypi.yaml`
from one `py-v<version>` source tag. The native `purrdf` distribution and the
`purrdf-rdflib` shadow distribution share the suite version and exact reciprocal
requirements. Build one source distribution per project and one universal
shadow wheel. The native wheels use the exact stable Rust version selected by
the release plan. On a release tag, the Linux x86-64 manylinux lane builds
from the qualified native source archive with `--locked`. Source archive
creation resolves the packaged workspace offline and checks that every
retained dependency matches its original pin. The other lanes build from
the locked release checkout.
Each lane checks the recipient notices before compiling and audits the
notice bytes inside the resulting wheel. The matrix covers Linux x86-64 and
64-bit Arm under manylinux 2.34 and musllinux 1.2, macOS Intel and Apple
silicon, and Windows x86-64 and 64-bit Arm.

Each native wheel uses the CPython 3.13 stable ABI. Its lane installs the exact
wheel and shadow wheel together on CPython 3.13, 3.14 and 3.15 in clean
environments. The shadow’s `rdflib` import must resolve to the native binding’s
classes. The release workflow verifies every candidate's provenance and SHA-256
digest before publishing `purrdf` ahead of `purrdf-rdflib` through separate OIDC
jobs. Build and attestation jobs run in the reusable
`qualify-python-release.yaml` workflow, whose job identity is separate from the
registered publisher in `release-pypi.yaml`.

Both publisher jobs install the official Twine, pypi-attestations and Sigstore
tools, including their HTTP dependencies, from the fully hash-locked
[`python-publisher-requirements.txt`](../scripts/python-publisher-requirements.txt)
into a fresh CPython 3.13 environment on Linux x86_64. The build precheck and
local Python artifact verifier use the same lock and
[`publish-python.py`](../scripts/publish-python.py). The separate CI publisher
job runs its maintained self-tests with the same tooling. These tests mock
identity, signing and upload; they do not request OIDC tokens or publish.

Publication validates the expected project, version, metadata and distribution
digests before authentication. The helper requires this repository’s release
workflow and ambient GitHub identity. It signs and verifies every basename and SHA-256
subject before invoking Twine’s native Trusted Publishing upload with adjacent
PyPI attestations. Missing identity or failed validation stops the job; a failed
main upload prevents the shadow job from running. A retry reads the published
filenames and digests, uploads only missing files, and checks the resulting
PyPI inventory. An unexpected filename or digest aborts publication.
Rerunning failed jobs in the original release run reuses the workflow revision
and the verified artifact bytes from that run.

To add wheels to 5.0.1, dispatch the release workflow from protected `main`.
The workflow compares the remote `py-v5.0.1` tag with the pinned commit and
builds all wheel candidates from that locked checkout. The dispatch rehearses
the build and verification by default. Enable `publish` to add the missing
wheels while preserving the four original PyPI files and their recorded
digests. A publishing dispatch first runs the dependency advisory audit on the
pinned commit with the gate and ledgers of the dispatching `main`, because that
commit predates them.
The backfill installs the already published shadow wheel in every platform
lane after verifying its pinned digest. Rehearsals have a separate concurrency
group from publication.

For an already qualified 5.0.1 backfill, enable `recover` to use the retained
artifacts instead of rebuilding. With `publish` off, the workflow verifies the
original aggregate and checks both live PyPI inventories without publishing
credentials. With both inputs enabled, it publishes only missing native wheels
after the same checks and leaves the shadow files unchanged. An unavailable
artifact or a mismatched digest stops recovery without a rebuild.

Configure a matching publisher separately for **each** PyPI project; use a
pending publisher if the project does not yet exist. The main project’s publisher
does not authorize publication of the shadow project. Configure each as:

| Field | Value |
| --- | --- |
| Project | `purrdf`, then separately `purrdf-rdflib` |
| Publisher | GitHub |
| Repository | `Blackcat-Informatics/purrdf` |
| Workflow | `release-pypi.yaml` |
| Environment | `(none)` |

The separate `purrdf-rdflib` Trusted Publisher uses this repository, workflow
and no-environment configuration.
Publisher configuration confirmation and a successful OIDC upload are separate
release receipts.

The Python extension wheel uses the workspace Rust `release` profile. That
profile enables portable high-optimization settings: `opt-level = 3`, fat LTO,
one codegen unit, and stripped symbols. It deliberately does not use
`target-cpu=native`, because PyPI wheels must stay portable beyond the GitHub
runner CPU.

After the release commit is on `main` and both project publishers are configured:

```sh
git tag -a py-v0.1.5 -m "py-v0.1.5"
git push origin py-v0.1.5
```

## npm Release

`release-npm.yaml` publishes the `@blackcatinformatics/purrdf` ESM/wasm
package (`crates/rdf-wasm/js/`) on `npm-v*` tags. The **first** publish is
bootstrapped by the `NPM_TOKEN` repository secret (a trusted publisher can
only be configured once the package exists); after that, configure the
trusted publisher on npmjs.com and delete the token + secret — the workflow
switches to **npm trusted publishing** (OIDC) automatically:

| Field | Value |
| --- | --- |
| Publisher | GitHub Actions |
| Organization or user | `Blackcat-Informatics` |
| Repository | `purrdf` |
| Workflow filename | `release-npm.yaml` |
| Environment | `(none)` |

The workflow verifies the tag against `crates/rdf-wasm/js/package.json`,
builds the wasm artifact with the pinned `wasm-bindgen-cli` and `wasm-opt`
(`make wasm-pkg`), installs the pinned npm dev tools with `npm ci`, runs
the npm package gate (`npm run check`:
TypeScript, Node, and packed-tarball smoke), packs the
tarball, attests provenance + SPDX SBOM, and publishes with `--access public`
(npm's own sigstore provenance is added automatically).

Use `make bump VERSION=x.y.z` to update the workspace, Python distributions,
JavaScript package and lockfiles together. The JavaScript package carries its
own version field, and the shared bump command keeps it coherent. For a separately
authorized single-lane publication, use the corresponding already-bumped version:

```sh
git tag -a npm-v0.1.5 -m "npm-v0.1.5"
git push origin npm-v0.1.5
```

## W3C SHACL implementation reports

Submit the EARL reports to the W3C data-shapes working group right after every
release that changes SHACL behavior. Starting with 4.0.0, this is the first
step after the release lanes finish. Reports may also be submitted from a
verified source commit between releases, including after a test-suite refresh;
neither a version bump nor a new package release is required.

1. Download `purrdf-shacl-earl.ttl` (SHACL 2017) and `purrdf-shacl12-earl.ttl`
   (SHACL 1.2) from the published GitHub Release and verify the build-provenance
   attestation of each one:

   ```sh
   VERSION=4.0.0
   gh release download "rust-v${VERSION}" --repo Blackcat-Informatics/purrdf \
     --pattern 'purrdf-shacl*-earl.ttl'
   gh attestation verify purrdf-shacl-earl.ttl --repo Blackcat-Informatics/purrdf
   gh attestation verify purrdf-shacl12-earl.ttl --repo Blackcat-Informatics/purrdf
   ```

   For a release submission, submit those exact bytes: they were produced on
   the tagged commit by `make w3c-earl`.

   For a source-commit submission, commit the suite, harness and any engine
   changes through the normal verification hooks, then run `make w3c-earl`
   from that clean commit. The command records the full source commit, the
   pinned W3C suite commit and the selected SHACL semantic profile in each
   report. Retain the generated files and the successful harness output.
   These are reports for that source commit, not replacement release assets.
2. Check each report's package version, full source commit, suite revision and
   semantic profile, and compare its pass counts with the harness output and
   [conformance scoreboard](./CONFORMANCE.md) at that same commit. Check the
   reports against the current W3C report page and test inventory; disclose
   any newer tests outside the report's pinned suite and every failed result.
3. Open a pull request to [`w3c/data-shapes`](https://github.com/w3c/data-shapes)
   that adds or replaces the PurRDF reports. Put them where that repository's
   implementation-report instructions say. Link the GitHub Release for release
   assets, or the exact source commit and reproduction command for reports
   generated between releases. A package version alone does not identify a
   source-commit build.
4. After the reports merge, record the accepted report locations in
   [CONFORMANCE.md](./CONFORMANCE.md).

## Verification

For a release with the checksummed source asset, use a local checkout that has
the release tag. Download the attached assets into an empty directory and verify
the manifest and the tagged workflow's attestations for the source and receipt:

```sh
VERSION=5.1.0
TAG="rust-v$VERSION"
REPO=Blackcat-Informatics/purrdf
SOURCE_COMMIT=$(git rev-parse --verify "refs/tags/$TAG^{commit}")
mkdir "purrdf-release-$VERSION"
cd "purrdf-release-$VERSION"
gh release download "$TAG" --repo "$REPO" --pattern '*'
sha256sum --strict --check SHA256SUMS
for asset in "purrdf-source-$VERSION.tar.gz" "purrdf-source-$VERSION.license-receipt.json"; do
  gh attestation verify "$asset" --repo "$REPO" \
    --signer-workflow "$REPO/.github/workflows/release-cargo.yaml" \
    --source-ref "refs/tags/$TAG" --source-digest "$SOURCE_COMMIT"
done
```

The archive can also be rebuilt from the tagged checkout with
`bash scripts/package-release-source.sh build "$SOURCE_COMMIT" "$VERSION" path/to/output-directory`.
Use the same Git and gzip implementations when comparing compressed bytes.

Download a published crate and verify its GitHub attestation:

```sh
VERSION=0.1.5
CRATE=purrdf
curl -L "https://crates.io/api/v1/crates/${CRATE}/${VERSION}/download" \
  -o "${CRATE}-${VERSION}.crate"
gh attestation verify "${CRATE}-${VERSION}.crate" \
  --repo Blackcat-Informatics/purrdf
```

Verify the SBOM predicate type for an attested crate:

```sh
gh attestation verify "${CRATE}-${VERSION}.crate" \
  --repo Blackcat-Informatics/purrdf \
  --predicate-type https://spdx.dev/Document/v2.3
```
