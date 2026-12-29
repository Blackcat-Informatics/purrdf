---
# SPDX-License-Identifier: CC-BY-4.0
name: purrdf-http-exchange
description: Implement a host HTTP exchange for PurRDF, including method policy, ordered headers and typed failures.
---

# Supply an HTTP exchange

Use `purrdf-http` when a host supplies the transport and the caller needs
the same request and response types as SPARQL `SERVICE` and `LOAD`.
The crate has no Cargo features. A closure can implement `HttpExchange`.

This in-memory host accepts only `DELETE`. It refuses other methods before
any operation takes place.

```rust
use purrdf_http::{
    HttpExchange, HttpExchangeRequest, HttpFailure, HttpMethod, HttpOutcome,
    HttpResponse, HttpStatus,
};

let exchange = |request: HttpExchangeRequest<'_>| -> Result<HttpOutcome, HttpFailure> {
    if request.method != HttpMethod::Delete {
        return Err(HttpFailure::Denied(format!(
            "this host does not carry out {}",
            request.method.as_str()
        )));
    }
    Ok(HttpOutcome::Response(HttpResponse::new(HttpStatus::OK, Vec::new())))
};
let outcome = exchange.exchange(HttpExchangeRequest {
    method: HttpMethod::Delete,
    target: "https://example.org/item",
    fixed_headers: &[],
    profile_headers: &[],
    body: &[],
    timeout: std::time::Duration::from_secs(10),
    stop: None,
});
assert!(matches!(outcome, Ok(HttpOutcome::Response(_))));
```

For a network host, enforce address policy, timeouts and response size
limits. Send every pair from `request.headers()` in order, including repeated
names. Preserve received HTTP statuses as responses. Return
`HttpFailure::Transport` when the exchange fails without a response.
Return an empty body for `HEAD`.

A bounded caller needs a host that implements `exchange_with_memory` or
states a peak byte bound through `workspace_certificate`. Run
`cargo test --locked -p purrdf-http` in the PurRDF workspace to check
the example, denied methods and memory refusal.
