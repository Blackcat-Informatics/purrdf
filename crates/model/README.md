<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# purrdf-model

A standalone typed model and codec contract for PurRDF.

An application implements `Encode`, `Decode` and `Describe` for its own types
without importing the umbrella crate or the query engine. Those mappings
exchange typed events with a format adapter and do not need an intermediate
document or dataset. The adapter decides how to represent typed map keys,
compound shapes and values it cannot carry.

A `Codec` reads from a borrowed slice and writes into a caller-owned `Sink`
or standard writer. The public decode function checks its input byte ceiling
before opening the reader. Format adapters define separate work, storage and
nesting limits as needed. Errors retain the model path and any native cause.
Output is not transactional. A failed write or finalization can leave a
prefix, including bytes accepted from the value that failed.

Use [the XML mapping guide](XML.md) for namespace-aware application documents.

## Build and test

```bash
cargo test -p purrdf-model --lib --example independent_codec
cargo run -p purrdf-model --example independent_codec
cargo clippy -p purrdf-model --all-targets -- -D warnings
```

## Dependencies

The normal dependency closure contains `purrdf-hash` for structured error
inspection and `purrdf-lex` for fallible storage. It contains no external
Cargo packages or build scripts.

Vectors map to sequences, including vectors of octets. Use a borrowed slice
or `Cow<[u8]>` for a binary scalar. For text, use a borrowed string slice
when the codec can borrow, `Cow<str>` when it may transform the input, or
`String` when the model owns the text.

The [independent codec example](examples/independent_codec.rs) implements a
borrowing application model and a separate binary codec using only the
public interfaces. It checks the input byte ceiling, retained output prefixes,
short writes and an incomplete record. See [the optimization guide](OPTIMIZATIONS.md)
for the performance contract.

## License

Code: MIT OR Apache-2.0 OR MulanPSL-2.0. Documentation: CC-BY-4.0.
The crate offers (MIT OR Apache-2.0 OR MulanPSL-2.0) AND CC-BY-4.0.
