---
name: purrdf-gate-preflight
description: Run the purrdf pre-commit checks before committing, recover from a hook failure without skipping any gate, and diagnose a build or gate that waits on a lock. Use before a commit, when a hook fails, when changed prose needs text or prose checks, or when a build or gate waits on a lock.
---

# purrdf gate preflight

## Before a commit

1. Format the changed Rust crates with `cargo fmt` and re-stage the result.
2. Run `text-check` on changed Markdown and `prose-check` on changed prose.
   Keep ordinary words, numbers and identifiers as they are.
3. Commit with the repository hooks enabled, through the normal commit path.
   The hook's build needs no shared lock; cargo serializes its own build
   directory.

`stagectl preflight` is a merge preflight over pull-request state. It is not a
commit step.

## When a hook fails

- Read the hook's own output and fix the cause in the code or the text.
  Re-stage and commit again.
- Never skip a hook. Every escape hatch for commit verification is
  forbidden, in every repository.
- If a change genuinely cannot pass, do not commit it. Report the failing
  gate and its output.
- An ad-hoc test run is not a substitute for the gate. The release profile
  treats warnings as errors.

## Known gap to report

The installed hook is `.githooks/pre-commit` (`core.hooksPath`). It runs
helper-census, the non-Rust ratchet, `rustfmt --check` on the staged snapshot
and the fast hygiene scripts. It does not call `text-check` or `prose-check`,
although `AGENTS.md` and the global engineering policy say the commit hook runs
them. Run both by hand on changed prose before committing, and report the gap.
Do not add the check to the hook from this skill.

## Locks and stuck work

- Ordinary managed builds and tests need no shared lock. Serialize only the
  merge, shared-output and measurement steps, each through its named lock.
  Keep every lock file, hook and gate as it is.
- Never nest `flock` inside a script that already runs under a lock. A nested
  call waits on its own parent. One session of this repository showed a 1h26m
  self-deadlock this way.
- Wrap long commands in `timeout` sized to the command. Send output to a file
  under `.stage/`, and record the tool's own exit status rather than one read
  through a pipe.
- To diagnose a stuck holder, inspect it read-only: `ps` with the PID, parent
  and command, and the process's `wchan`. Report the blocking PID, its command
  and its owner. Stop a process only with its owner's explicit go-ahead. Never
  kill by name pattern, and never remove a lock file by hand.
- After the holder ends, rerun the command and confirm its exit status.
