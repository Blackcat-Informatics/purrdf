<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# purrdf-http

The HTTP exchange a host supplies to PurRDF: one trait with its request,
response and failure types, and no HTTP client.

A host implements `HttpExchange` once. `purrdf-sparql-eval` uses it for
SPARQL `SERVICE` and `LOAD`. A program that evaluates no SPARQL depends on
this crate alone.

- `HttpExchangeRequest` carries the method, the target, two ordered runs of
  headers, the body, the timeout and the caller's stop signal (`HttpStop`).
- `HttpMethod` is `GET`, `POST`, `PUT`, `PATCH`, `DELETE` or `HEAD`. A host
  that does not carry out a method answers `HttpFailure::Denied` and sends
  nothing. The answer to a `HEAD` request has an empty body.
- `HttpOutcome` carries a response, an opaque redirect, a dataset the host
  holds or a diagnostic (`DatasetFailure`) when the host cannot freeze that
  dataset. `HttpFailure` says why there is no outcome. A host failure is
  never encoded as an HTTP status.
- A caller with a bounded memory budget asks `exchange_with_memory` first,
  then `workspace_certificate`, and refuses an exchange that offers neither
  before it is sent.

The crate reads no clock and no entropy, touches no file and starts no thread.
The host owns the network: name resolution, address policy, redirects, the
timeout and the response size limit.

## Build and test

```bash
cargo test -p purrdf-http
```

The crate builds for `wasm32-unknown-unknown` and has no Cargo features.
Its optimizations and trade-offs are in [OPTIMIZATIONS.md](OPTIMIZATIONS.md).

## License

Licensed under any one of the following, at your option:

- [MIT license](licenses/LICENSE-MIT)
- [Apache License, Version 2.0](licenses/LICENSE-APACHE)
- [Mulan Permissive Software License, Version 2 (MulanPSL-2.0)](licenses/LICENSE-MULAN)
