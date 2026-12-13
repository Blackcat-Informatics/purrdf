---
name: repo-doc-update
description: Update purrdf documentation with a code change in the same change, including per-crate OPTIMIZATIONS.md guides, the crate guide, the book summary, rustdoc and Markdown prose, and check them with the repository's own tools. Use when a change adds, removes, renames or repurposes a crate, alters an optimization or performance trade-off, changes a public contract, or touches any Markdown.
---

# purrdf documentation update

`AGENTS.md` owns the rules. This skill is the checklist for applying them to a
change.

## Decide what must change

- **Optimization or trade-off** (an optimization, an opt-in, a memory or speed
  trade-off): update the crate's `OPTIMIZATIONS.md`. Update
  `docs/HOW_TO_OPTIMIZE.md` when its summary changes.
- **Crate added, removed, renamed or repurposed**: update
  `docs/USING_PURRDF_FOR_FUN_AND_PROFIT.md`. A new package also needs its
  `OPTIMIZATIONS.md`, a row in the crate table of `docs/HOW_TO_OPTIMIZE.md`, an
  entry in `docs/book/src/SUMMARY.md`, and a `//! Optimization guide:` link line
  in its crate root.
- **Public item behavior**: its rustdoc states the contract: what it does, the
  errors it returns, when it panics, and the invariants a caller must hold.
- **Any Markdown or prose**: keep it current-tense and state requirements
  directly.

## Never edit these

- The generated book pages under `docs/book/src/guides/`. Edit the source
  `OPTIMIZATIONS.md` or usage guide, then run `make book-guides`.
- Generated artifacts under `generated/`. Regenerate them with `make metadata`.

## Rules for the text

- No process references: no issue numbers, pull-request numbers, "per the
  issue", "will be fixed in", or development history in source, comments or
  documentation. Put that history on the forge.
- No tool or agent credits anywhere.
- No dated rulings, supersession chains or correction histories. Rewrite the
  passage and remove the obsolete guidance; Git records the change.
- Each fact has one home. State a fact about another repository only from that
  repository's governing document, and link to it.
- Changed Markdown passes `text-check`; changed prose passes `prose-check`.
  Keep ordinary words, numbers and identifiers as they are, and fix the text
  rather than the check.

## Verify

1. `helper-census --crate-docs` checks that every package ships its guide and
   that the crate table has one row per package, each linking its own guide.
2. `make book-guides` regenerates the guide pages. It fails on a link it cannot
   rewrite, so a failure is a real broken link.
3. `make book` builds the mdBook when the summary or the book pages changed.
4. `python3 scripts/check-doc-claims.py` checks the documentation claims the
   release process depends on. Run it when the crate guide or release-facing
   text changed.
5. `text-check` and `prose-check` on each changed Markdown file.

Report each command with its exit status. A check that was not run is not a
pass.
