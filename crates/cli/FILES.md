<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# Linux file tree publication

The Linux library module `files_host` accepts a
[generation 2 Files plan](../gts/README.md). Prepare `Extraction::new`
before opening the parent. Keep the request for its mapped paths and
random staging name. Each request can create a private directory once.
The adapter needs owner read access on regular files and owner read and
search access on directories for independent verification. An explicit
root must remain private. It fails early on unsupported modes and link
lengths.

Supply a `Custody` implementation that can exclude other writers to
the parent and both trees across construction, exchange and recovery.
It must check the host capabilities and persist the exact journal
outside both trees before exchange. An advisory lock alone cannot
exclude an uncooperative writer. Refuse the operation if these guarantees
are unavailable. The adapter uses Linux `openat2` and `renameat2` without
a path fallback. It exposes no shell command that assumes custody.

Call `run` with an open parent directory suitable for synchronization.

## Fresh publication

Fresh publication requires an absent destination and atomic no-replace.
Only `Outcome::Fresh` confirms the installation. On `Outcome::Unconfirmed`
retain the parent and staging handles, custody and the request. The rename
may have succeeded. Withhold dependent actions and cleanup.

The caller owns reconciliation after a fresh publication. The adapter
creates no journal for this operation. A restart loses the live handles.
If restart continuity is required, arrange independent durable evidence
before calling `run`. Bind the attempt to the parent, both names, mapping,
digest algorithm and expected digest. The host must also be able to
prove the staged identity and its continuity across the rename.
Refuse to start if the host cannot provide that evidence.

Under renewed custody verify the parent, both names and the independent
record. Require the staged identity at the destination, the staging name
absent, a successful parent synchronization and a matching complete tree
pin from `inspect` before accepting the installation. An occupied name
on retry or a matching digest alone cannot identify the attempt.
Keep an unproved outcome unresolved.

## Replacement

For replacement, use `inspect` under custody to obtain the old pin,
authorize that exact tree and supply its grant. Keep the original
and the journal until the new destination is durable and verified.
Inspection and recovery hash the stored symbolic link targets without
following them. A pin on the old tree establishes no confinement of its
targets. Check them independently before allowing any traversal.
The incoming plan checks confinement before construction.
Retain both trees on an uncertain outcome. Use `LinuxExchange::resume`
only for an interrupted replacement with the pinned parent and journaled plan.
This reconstructs a pending replacement. Call `Replacement::recover`
with an independent `RecoveryGrant` for the intended orientation.
To accept `Orientation::Replaced`, also supply the original
`ReplacementGrant`. Recovery checks both complete trees without
swapping them. Retain both trees and all available evidence while
the result remains `Publication::Indeterminate`.
Keep a failed private construction for explicit inspection and cleanup.
