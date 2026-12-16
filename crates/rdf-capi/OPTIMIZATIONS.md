<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# Optimizing `purrdf-capi` (libpurrdf)

`purrdf-capi` is the C ABI over the native engine. The [README](./README.md) holds the
ownership, lifetime and thread-safety rules; the committed header
`include/purrdf.h` is the ABI contract. This file states what to prefer for speed and
for memory.

## Automatic

- The library calls the same Rust engine as every other surface, so its serializers
  and identities are byte-deterministic and its hot maps use the fixed-key hasher.
- A `PurrdfDataset` is frozen and shared by `Arc`. A `PurrdfCursor` pins that `Arc`,
  and pattern rows are pulled lazily from the selected core index rather than
  collected when the cursor opens.
- Term views (`PurrdfStr`, `PurrdfTermView`) borrow library memory. Nothing is copied
  across the boundary unless the caller copies it. The C side never frees a
  `PurrdfStr.ptr`.
- `PurrdfGraph` mutation is copy-on-write over a frozen dataset
  (`purrdf_graph_from_dataset`, `purrdf_graph_freeze`).
- A governed update that trips returns the exact dataset `Arc` with no mutation
  applied.

## Opt-in

- **Compile a JSON-LD context once.** `purrdf_jsonld_context_compile` returns an
  immutable `PurrdfJsonLdContext` that is `Send + Sync`. Pass it to
  `purrdf_serialize_jsonld_configured` for every serialization, then call
  `purrdf_jsonld_context_free`.
- **Stream serialization.** `purrdf_serialize_to_callback` produces the same bytes as
  `purrdf_serialize` but delivers them in chunks to a `PurrdfWriteCallback`. The
  pointer and length are valid only during the call, so a callback that keeps bytes
  copies them.
- **Governed queries.** `purrdf_query_governed` takes a `PurrdfQueryGovernors`
  (initialized by `purrdf_query_governors_init`) with `fuel`, `max_answers`,
  `max_intermediate_cells`, `max_scratch_bytes`, `max_remote_requests`,
  `max_udf_depth` and `deadline_millis` fields, and a `cancellation` field taking a
  `PurrdfCancellation` handle (`purrdf_cancellation_new`,
  `purrdf_cancellation_cancel`) that another thread can trip. A field takes effect
  only when its `PURRDF_GOVERNOR_FLAG_*` bit is set in `enabled` (for example
  `PURRDF_GOVERNOR_FLAG_CANCELLATION`).
- **GTS read limits.** `purrdf_gts_read_limits_init` fills a `PurrdfGtsReadLimits`
  with the finite defaults; `purrdf_from_gts_with_limits` reads under the limits you
  set.
- **Cheaper term crossing.** Use `PurrdfTermView` and the cursor-scoped `term_id`
  instead of `purrdf_term_to_ntriples` where you do not need the text form.

```c
/* Sketch: compile once, serialize many. Not compiled here. */
PurrdfJsonLdContext *ctx = NULL;
/* purrdf_jsonld_context_compile(options_bytes, options_len, &ctx, &err); */
/* for each dataset: purrdf_serialize_jsonld_configured(...ctx...); */
purrdf_jsonld_context_free(ctx);
```

## Maximum throughput

- Parse once into a `PurrdfDataset` and read it from many threads: the dataset is
  `Send + Sync`. Use one `PurrdfReasoner` per thread, since it is `Send` but not
  `Sync`.
- Pass whole buffers to `purrdf_parse` (bytes, length, media type) instead of feeding
  small pieces.
- Keep cursors and row cursors on one thread each; they are single-threaded.
- Reuse the compiled JSON-LD context handle across calls and threads.
- Read term views in place and copy only what must outlive the next
  `purrdf_cursor_next`.

## Minimum memory

- Free every handle, buffer, error and cursor exactly once with its matching `*_free`
  (`purrdf_dataset_free`, `purrdf_graph_free`, `purrdf_cursor_free`,
  `purrdf_rowcursor_free`, `purrdf_buffer_free`, `purrdf_error_free`). Freeing
  `NULL` is a no-op.
- Use `purrdf_serialize_to_callback` so the whole document is never one
  `PurrdfBuffer`.
- Use pattern cursors (`purrdf_quads_for_pattern`) instead of materializing every
  row. Note a cursor keeps the dataset alive after the dataset handle is freed.
- Set `max_answers`, `max_intermediate_cells` and `max_scratch_bytes` on queries
  (with their `enabled` bits), and
  tight `PurrdfGtsReadLimits` for untrusted containers.

## Trade-offs

Borrowed views avoid copies but are valid only until the next cursor call, so the
fast path forces the caller to copy what it keeps. Sharing a frozen dataset across
threads saves memory but requires exclusive access for `purrdf_update_governed`.
Governors bound work and memory at the cost of per-step accounting. Callback
serialization lowers peak memory and moves chunk handling into the caller.

There is no benchmark in this crate directory; no throughput number is stated here.

## Structured diagnostics

Projection and SHACL product refusals keep their native causes until the
C diagnostic boundary. Read the structured cause for field pointers and
operands. The success path does no diagnostic rendering.
