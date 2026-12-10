# purrdf-model

A standalone typed model and codec contract for PurRDF.

An application implements `Encode` and `Decode` for its own types and formats
without importing the umbrella crate or the query engine. Values decode from
borrowed input and encode into caller-owned sinks. Every failure is a
`ModelError` that names the model path where it occurred and keeps the original
cause.

## Build and test

```bash
cargo test -p purrdf-model
cargo clippy -p purrdf-model --all-targets -- -D warnings
```

## Dependencies

The only first-party dependency is `purrdf-hash`, the zero-dependency root, for
the `StructuredError` inspection trait. The crate has no external packages.

See `OPTIMIZATIONS.md` for the performance contract of the sink and decode
paths.

## License

Code: MIT OR Apache-2.0 OR MulanPSL-2.0. Documentation: CC-BY-4.0.
The crate offers (MIT OR Apache-2.0 OR MulanPSL-2.0) AND CC-BY-4.0.
