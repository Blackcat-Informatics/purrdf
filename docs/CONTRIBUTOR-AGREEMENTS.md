<!-- SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca> -->
<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# Contributor agreements

This document states the agreement under which contributions enter PurRDF,
where its acceptance is recorded, and the commit from which a review of
provenance starts. [`LICENSING.md`](../LICENSING.md) states the licenses and
[`CONTRIBUTING.md`](../CONTRIBUTING.md) the contribution rules.

## The agreement

The agreement is the Blackcat Informatics® Inc. Individual Contributor License
Agreement, Version 2.0. Its text is the GitHub Gist
[`9dc0e45e79ad668b4c74b6c55a93e710`](https://gist.github.com/paudley/9dc0e45e79ad668b4c74b6c55a93e710)
of the account `paudley`. The Gist has one revision,
`87df23151c0490bfc5f027fc0847d43c2724944a`, committed 2026-12-25T01:43:09Z.

## The record of acceptance

Acceptance is recorded by [CLA assistant](https://github.com/cla-assistant/cla-assistant),
in the instance at `cla-assistant.io`. The Gist is linked to the whole
`Blackcat-Informatics` organization and not to one repository.

What an acceptance covers is set by the agreement and not by that link. Its
Section 1 defines the Project as each repository under
`https://github.com/Blackcat-Informatics/` whose contribution guide refers to
the agreement at the time a contribution is submitted to that repository.
PurRDF's [`CONTRIBUTING.md`](../CONTRIBUTING.md) refers to it.

The service's documentation states the following.

- A contributor signs from within a pull request, and the service
  authenticates the signer with the signer's GitHub account.
- The service sets the status of the pull request when the contributor agrees.
- When the linked Gist changes, the service asks for a new signature on the
  next pull request.
- A repository owner can review the list of users who signed each version of
  the agreement, in the service's user interface, and can export that list as
  a `.csv` file.
- A bot account cannot sign. An owner can import the names of bot accounts so
  that their contributions pass without a signature.

The time of each signature and the revision each account accepted are held by
the service. They are read from its user interface or its export by an
administrator of the organization link, and are not copied here.

## Recorded acceptances

The service reports acceptance on a pull request as the commit status
`license/cla`. The statuses below are the evidence read from the repository.

| Account | Commit that carries the status | Status | Set at |
|---|---|---|---|
| `arne39` | `4e0db4f20aa2dabfb219509f0b55fca75bee74c5` | success, "Contributor License Agreement is signed." | 2026-12-25T22:23:01Z |
| `paudley` | `c765f760221bcd02f093086fc344a97a24d493d7` | success, "Contributor License Agreement is signed." | 2026-12-26T04:15:15Z |

A status shows that the account had signed when the status was set. It does
not show the time of the signature. The Gist had one revision at both times,
so the accepted text is that revision.

The account `paudley` is the account of the repository's owner. Its acceptance
covers its contributions from the start of the history.

## The provenance line

The line is commit `f9d8ceff8ce4fe4fde8966de9cc0a5e78ddefc2d` on `main`. It is
the first commit that carries work written outside the organization: a fix to
the annotation route of the SPARQL evaluator, its two tests, a bench group and
a text, contributed by the account `arne39` under the agreement above.

The merge is a squash, so the author field of that commit names the owner. The
origin of the work is recorded in the commit message and in the contributed
commits, whose head is `4e0db4f20aa2dabfb219509f0b55fca75bee74c5`.

A review of provenance starts at this line. From it on, each outside
contribution is a pull request with a `license/cla` status.

## The history before the line

`main` holds 7,614 commits before the line. Their author fields
(`git shortlog -sne`) read as follows.

| Author | Commits |
|---|---|
| The owner, under two spellings of one name with one address | 7,606 |
| `dependabot[bot]` | 7 |
| `coderabbitai[bot]` | 1 |

No commit before the line has a person other than the owner in its author
field, and no trailer block before the line names another person. Credits
written in the body of a commit message were not searched.

The eight commits of bot accounts are machine-made changes. No account signed
for them.

| Commit | Date | Account | Change |
|---|---|---|---|
| `a6e8e5b5f` | 2026-07-02 | `dependabot[bot]` | Versions in `bindings/python/pyproject.toml` and `bindings/python/uv.lock` |
| `3bd477ebf` | 2026-10-20 | `dependabot[bot]` | Versions in `bindings/python/uv.lock` |
| `edf7b7535` | 2026-10-20 | `dependabot[bot]` | Versions in `scripts/python-publisher-requirements.txt` |
| `d37c9e4f0` | 2026-10-29 | `dependabot[bot]` | Versions in `scripts/python-publisher-requirements.txt` |
| `30929fc04` | 2026-10-31 | `dependabot[bot]` | Versions in `scripts/python-publisher-requirements.txt` |
| `caf382449` | 2026-12-22 | `dependabot[bot]` | Versions in `bindings/python/uv.lock` |
| `87cd11ee5` | 2026-12-22 | `dependabot[bot]` | Versions in `scripts/python-publisher-requirements.txt` |
| `a1f2b509b` | 2026-10-27 | `coderabbitai[bot]` | Source code in four files of `crates/geo-kernel/src`: "fix(geo-kernel): Bound default WKT parsing resource costs" |
