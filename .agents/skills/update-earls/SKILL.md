---
name: update-earls
description: Regenerate the purrdf W3C SHACL implementation reports (EARL) from a committed, clean HEAD after a SHACL conformance change, and verify that both reports name that commit. Use when a SHACL scoreboard, an approved-entry inventory or a SHACL ledger changes, or when an EARL report is requested.
---

# Update the SHACL EARL reports

The EARL reports are generated outputs. They are not hand-edited, and the
repository does not commit them. `make w3c-earl` writes them.

## Preconditions

1. The working tree is clean. `make w3c-earl` refuses a dirty tree, because
   each report names the commit it was produced from.
2. The change under report is committed. Commit through the normal hooks first.
3. The conformance counts are settled. Run the SHACL harnesses in
   `conformance-testing` first. An EARL written over a failing scoreboard
   reports that failure faithfully, but it is not a finished update.

## Regenerate

```sh
make w3c-earl
```

This runs `cargo test --locked -p purrdf-shapes --test w3c12_conformance --test w3c_conformance`
with `PURRDF_W3C_EARL_COMMIT` set to `git rev-parse HEAD`. It writes:

- `target/w3c-earl/purrdf-shacl-earl.ttl`
- `target/w3c-earl/purrdf-shacl12-earl.ttl`

`W3C_EARL_DIR` overrides the output directory. The target removes the two old
files before the run, and it fails if either new file is missing or empty.

## Verify

- Both files exist and are non-empty. The target checks this and fails
  otherwise.
- Each report names the committed HEAD in its metadata. Read the commit field
  and compare it with `git rev-parse HEAD`.
- The SHACL EARL's approved-entry count matches the inventory that the harness
  checks against. A mismatch is a failure of the harness, not a number to
  adjust by hand.

## Hard rules

- Never edit a generated `.ttl` by hand, and never copy a report from an
  earlier commit under a new name.
- Do not use an EARL report to raise a conformance budget or to clear an
  expected-failure entry. Those change only through `conformance-testing`.
- Report the output directory, the commit and both file sizes in the pull
  request.
