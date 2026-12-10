<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# Optimizing purrdf-model-derive

The derive runs on the compiler host. It scans compiler token trees and emits
model implementations without a third-party parsing or quotation package.
The macro's parser and emitter are not part of the application binary.

Generated record decoders keep typed field slots and consume each accepted
field directly from the adapter. A flattened child writes into the same
stream and receives fields routed by their names without a document tree.
Flattened names are checked for ambiguity before the mapping starts. Ordinary
records do not perform that runtime check because declaration-level names
are checked by the macro.

See the [runtime guide](../model/OPTIMIZATIONS.md) for value and path costs.
