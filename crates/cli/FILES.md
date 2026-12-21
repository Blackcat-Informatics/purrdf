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
Fresh publication requires an absent destination and atomic no-replace.
For replacement, use `inspect` under custody to obtain the old pin,
authorize that exact tree and supply its grant. Keep the original
and the journal until the new destination is durable and verified.
Inspection and recovery hash the stored symbolic link targets without
following them. A pin on the old tree establishes no confinement of its
targets. Check them independently before allowing any traversal.
The incoming plan checks confinement before construction.
Retain both trees on an uncertain outcome. After interruption use
`LinuxExchange::resume` with the pinned parent and journaled plan.
Recovery checks both complete trees before releasing the handles.
Keep a failed private construction for explicit inspection and cleanup.
