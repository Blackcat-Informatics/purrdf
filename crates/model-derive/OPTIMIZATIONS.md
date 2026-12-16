<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# Optimizing purrdf-model-derive

## Automatic

The derive runs on the compiler host. It scans compiler token trees and emits
model implementations without a third-party parsing or quotation package.
The macro's parser and emitter are not part of the application binary.

The macro computes generic field bounds, recursive references and
borrowed lifetimes once per declaration. A declaration without generic
parameters skips field type tokenization for bounds.

## Opt-in

The derive has no optimization switches.

## Maximum throughput

Generated record decoders keep typed field slots and consume each accepted
field directly from the adapter. Ordinary records rely on the macro's
declaration-level name check and do not repeat it at runtime.

## Minimum memory

A flattened child writes into the same stream and receives fields routed by
their names without an intermediate document tree.

## Trade-offs

Flattened names are checked for ambiguity before the mapping starts. Checking
each spelling can visit multiple child records without retaining a name table.

See the [runtime guide](../model/OPTIMIZATIONS.md) for value and path costs.

## Resource mapping

Use `#[model(resource = ::purrdf::resource)]` on a named record to bind
its existing field names to an external mapping. Expansion dispatches directly
to each field's resource trait. No graph types enter the standalone runtime.
