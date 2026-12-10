# Optimizations: purrdf-model

## Current contract

- `Decode::decode` borrows from its input for `'de`. A decoder that needs no
  ownership allocates nothing for the values it returns.
- `Sink::write_all_bytes` retries short writes in a loop with no allocation.
- `ModelError` renders its path once at construction, so structured inspection
  borrows the text instead of building it per visit. This allocation happens
  only on the failure path.
- `ModelPath` is a `Vec` of segments; extending a path copies the existing
  segments. Encoders that descend deeply should hold one path and extend it
  per field, not rebuild it.

## Trade-offs

- Path extension allocates. It is paid on the error path only when the caller
  builds paths lazily; a bench of encode throughput with paths is still open.
- No optimization claim is made yet. Performance claims require the benches
  named in the crate guide, against the handwritten PurRDF baseline and an
  isolated Serde baseline.
