---
name: purrdf-release
description: Prepare a purrdf release (version bump, changelog, release notes, pins, generated header, documentation refresh and preflight checks) and stop before tagging. Use when asked to prepare, check or cut a release version. Tagging and publishing belong to the repository owner.
---

# purrdf release preparation

The release flow is documented in `docs/RELEASE.md`. This skill is the
agent's part of it. The owner tags and publishes. An agent prepares and does
not tag.

## Before any step

1. Obtain explicit authorization for the exact version, the scope of the
   release, the target registries and the timing before creating any public
   release branch, pull request or version bump. Do not infer any of them from
   the tree, from an earlier attempt or from a peer message. Without that
   authorization, stop after read-only checks.
2. Confirm the tag is free: `git rev-parse --quiet --verify refs/tags/rust-v<version>`
   and `git ls-remote --tags origin` must both show no `rust-v`, `py-v` or
   `npm-v` tag for that version.
3. Work from an up-to-date `main` in a worktree under `.worktrees/`. Do not
   create a release branch or worktree for an unreleased minor version without
   an explicit instruction. A premature release branch was deleted in this
   repository for that reason.

## Preparation steps

1. `make bump VERSION=<version>`. It keeps the workspace, Python, npm and
   lockfile versions equal. Stop on any mismatch.
2. Re-key the version-keyed WatDiv pins in `scripts/benchmark-acquire.py`, then
   run its self-test. Re-measure the answer counts under the new binary and
   record the measurement. Do not carry old values forward.
3. `make bump` regenerates the committed C-ABI header, whose `PURRDF_MAJOR`, `PURRDF_MINOR` and `PURRDF_PATCH` come from the version (`make capi-header` repeats it); `make capi-check` fails while the header differs from the generated one.
4. Changelog: rename `## [Unreleased]` to the version and release date, and
   preserve hand-written migration notes. Use `make changelog` only for
   history-generated notes, and only after the bump.
5. Write `docs/releases/<version>.md` with the exact `# PurRDF <version>`
   heading. Run `python3 scripts/check-release-notes.py`.
6. Refresh the public-API documentation named in `docs/RELEASE.md` (the using
   guide, the optimization guide and the per-crate `OPTIMIZATIONS.md` files).
   Check it with `make book`.
7. New crates need registry records before tagging. See the bootstrap section of
   `docs/RELEASE.md`. Run `python3 scripts/check-doc-claims.py`.

## Checks before handoff

- `python3 scripts/check-versions.py` passes, and `VERSION` matches the tree.
- `python3 scripts/check-release-notes.py` passes.
- `make release-advisory-evidence` verifies a completed dependency-advisories
  run against the exact release checkout when evidence is available. Report
  the run it names. Every tag-triggered release workflow audits its source
  before publication.
- The working tree is clean and the release commit is ready. Commit through
  the normal hooks, with the repository's commit message style and no agent
  credits.
- Run the focused checks the changed files need. The owner runs `make release-tags`
  to start hosted qualification at the release commit. Supply its full hash
  with `RELEASE_COMMIT` to select it explicitly. Otherwise the command captures
  the fetched tip of `origin/main`.

## Handoff

Report to the owner: the version, the release commit, the checks run with their
exit statuses, the notes and changelog paths, and any blocker. Do not run
`git tag`, `git push` of a tag, or `make release-tags`. Tagging is the owner's
decision.
