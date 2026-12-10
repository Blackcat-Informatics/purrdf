<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# purrdf-model-derive

The compiler-host implementation of the `Model` derive re-exported by
[`purrdf-model`](../model/README.md). It uses stable compiler token streams
and the shared hexadecimal digit decoder in [`purrdf-hash`](../hash/README.md).
The compiler-host dependency closure contains no third-party packages. Its
generated code uses the same typed value, record and description contracts as
hand-written application mappings.

See the runtime [derive guide](../model/README.md#derive-a-model) for supported
declarations, attribute meanings and a migration example.

```bash
cargo test -p purrdf-model --example derived_config
cargo test -p purrdf-model --doc
```

## License

Code: MIT OR Apache-2.0 OR MulanPSL-2.0. Documentation: CC-BY-4.0.
The crate offers (MIT OR Apache-2.0 OR MulanPSL-2.0) AND CC-BY-4.0.
