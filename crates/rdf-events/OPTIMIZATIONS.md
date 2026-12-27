<!-- SPDX-License-Identifier: CC-BY-4.0 -->
# Optimizing with `purrdf-events`

The event protocol between RDF sources and sinks. It depends only on
`thin-rust-error` (for error inspection) and has no engine of its own: performance
is a property of the source and sink you pair.
Overview in the [crate README](README.md).

## Automatic

- **Borrowed terms.** `EventTerm<'a>` holds `&'a str` slices (`Iri`, and `Blank`
  with a `label`), so a source can push terms without allocating per term.
- **Copy rows.** `EventQuad`, `EventTriple`, `EventTermId` and `ScopeId` are
  small `Copy` types; terms are declared once by id and rows reference ids.
- **Static dispatch.** `RdfEventSource::drive` is generic over
  `S: RdfEventSink + ?Sized`: a concrete sink is monomorphized with no virtual
  call; a `dyn RdfEventSink` is also accepted.
- **Forward references are resolved at `finish`**, so a source does not have to
  sort or pre-scan its input to declare terms first.

## Opt-in

- **Batch rows.** Call `RdfEventSink::quads(&[EventQuad])` instead of one
  `quad` per row. The default loops over `quad`; a sink may override it to
  amortize per-call work.
- **Skip forward-reference buffering.** A source can override
  `RdfEventSource::declares_before_reference()` to return `true`; a sink may use
  it to skip its forward-reference buffering. The default is `false`.
- **Ignore hints.** `prefix`, `base` and `location` default to a no-op
  `CONTINUE`. A sink that does not need them pays nothing; a source that does
  not need to send them should not.
- **Cancel early.** Return `ControlFlow::Break(())` from any event to stop the
  drive; the partial state is discarded.
- **Erased entry.** `drive_erased(&mut dyn RdfEventSink)` is for registries that
  hold only trait objects; prefer `drive` with a concrete sink.

```rust,ignore
use purrdf_events::{EventQuad, RdfEventSink, RdfEventSource};

fn push_all<S: RdfEventSource, K: RdfEventSink>(src: &S, sink: &mut K) {
    src.drive(sink).expect("drive"); // monomorphized; no dyn call
}
```

## Maximum throughput

- Declare each distinct term once and reference it by `EventTermId` in many rows.
- Send quads in batches through `quads`.
- If the source can declare every term before use, say so with
  `declares_before_reference`.
- Use a concrete sink type with `drive`, not `drive_erased`.
- Do not emit hints (`prefix`, `base`, `location`) the sink ignores.

## Minimum memory

- The protocol is a stream: a sink holds only what it chooses to. A counting or
  digesting sink (like the README's `QuadCounter`) retains nothing.
- Forward references force a sink to buffer unresolved rows until `finish`;
  declare terms before use (and report it) to avoid that buffer.
- Break the drive as soon as a sink has what it needs.
- Terms borrow from the source, so a sink that keeps a term must copy it.

## Trade-offs

Id-based rows minimize repeated text but require the source to assign and track
`EventTermId`s, and an id may be declared once per drive. Allowing forward
references makes sources simple but costs sinks a buffer unless
`declares_before_reference` is honored.
