<!-- SPDX-License-Identifier: CC-BY-4.0 -->
# Optimizing with `purrdf-stack`

The crate measures remaining stack and runs a computation on a stack of a
stated size. It is a guard, not a throughput feature; see the
[crate README](README.md) for the full contract.

## Automatic

- **Cheap hot-path check.** `is_low()` is one thread-local load, one
  subtraction and one comparison (README).
- **Cached floor.** A successful read of the thread's stack limit is cached per
  thread. A failed read is not cached and is retried by the next check.
- **No bundled C.** Native stack bounds come from
  the target's own C library at link time.
- **No OS read on `on_stack` threads.** A thread started by `on_stack` takes its
  floor from the request.

## Opt-in

- **`on_stack(bytes, f)`** runs `f` on a fresh thread with a stack of `bytes`
  natively, and inline under a floor `bytes` down on `wasm32`. Use it to give a
  deeply recursive pass a larger stack than the caller's thread has.
  `on_stack_scoped(bytes, f)` is the same for a closure that borrows from the
  caller (no `'static` bound).

  ```rust,ignore
  let out = purrdf_stack::on_stack_scoped(64 * 1024 * 1024, || deep_pass(&input))?;
  ```
- **`reserve(bytes)`** returns a `Reserve` guard that keeps bytes out of reach
  of every check on this thread while it lives. The free function
  `widen(bytes)` adds to the open reserve scopes as the computation runs (given
  back when the outermost scope closes), and the free functions `reserved()` and
  `scoped()` report them.
- **`walk(body)` / `walk_with_cause(body)` with `walk_is_low(construct)`** wrap a
  walk with no error channel: a level that finds the stack low stops
  descending and the scope reports the refusal.
- **`replace_floor` / `replace_context` with `Context::on_floor`** install the
  floor of a stack a host has switched onto (the wasm package does this).

## Maximum throughput

- Check once per recursion level with `is_low()`, not per node of work inside a
  level.
- Run one `on_stack` call around a whole pass rather than one per item: each
  native call starts a thread.
- On `wasm32` `on_stack` costs no thread, but a request larger than the stack
  left is refused with `StackError::ExceedsFloor`.

## Minimum memory

- A stack is reserved address space for the thread, so request only the size the
  pass needs. The crate's own state is a few `const` thread-local cells.
- `MARGIN_BYTES` is 128 KiB natively and 64 KiB on `wasm32`; it is held back
  from every guarded walk.

## Trade-offs

- A larger `on_stack` size removes the need to refuse deep inputs but commits
  more virtual stack per thread. A smaller size makes `StackError` or the
  guarded refusal reachable on deep inputs.
- Where the floor cannot be read, guards refuse (`is_low()` is `true`) rather
  than switch off, unless the thread was started by `on_stack`.
