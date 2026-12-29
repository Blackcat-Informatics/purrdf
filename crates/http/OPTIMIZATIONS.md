<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# Optimizations: purrdf-http

## Current contract

- A request borrows its target, headers and body from the caller, and the
  request and the stop signal are `Copy`. Building one allocates nothing.
- `HttpExchange::exchange_with_memory` lets a host build the response body in
  the caller's admitted memory, so a bounded caller charges the bytes that are
  allocated rather than a bound stated in advance.
- `HttpExchange::workspace_certificate` serves a host that cannot do that: the
  caller charges the certified peak before the exchange.

## Trade-offs

- The stop signal is a call through a borrowed function, so the host names no
  signal type of the caller. A host polls it where it waits, not per byte.
- A certificate is a bound, not a measurement. A generous one refuses work that
  would fit.
