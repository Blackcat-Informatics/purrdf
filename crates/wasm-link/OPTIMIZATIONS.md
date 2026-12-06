<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# Optimizing with `wasm-link`

`wasm-link` is a host build tool that runs after `wasm-opt` when the wasm package is
built. It is not a runtime path; a consumer of the package never calls it. See the
[README](./README.md). This file covers what affects its run and what its output
means for the package.

## Automatic

- It links the optimized `purrdf_wasm_bg.wasm`: it exports the shadow-stack pointer,
  routes calls of the suspending import through `$suspend`, wraps the run export so it
  starts on the region top its caller passes, and puts every exported function behind
  the poison gate.
- The binary reader decodes whole immediates, appends only the new functions, globals
  and types, and preserves the remaining original bytes, so the optimized code is not
  rewritten.
- It feeds `wasm-opt` through stdin and discards the output; it writes no temporary
  module. Input is written while diagnostics are drained to avoid pipe backpressure
  deadlocks.

## Opt-in

- `wasm-link --check module.wasm` verifies an already-linked module and changes nothing.
- `wasm-link --out PATH module.wasm` writes the linked module elsewhere; without it the
  input is rewritten in place.
- `--verbose` lists every export behind each gate variant (trapping, inert).

```sh
wasm-link --out linked.wasm module.wasm
```

## Maximum throughput and minimum memory

The tool runs once per package build, on one module, and the README states no
performance figure for it. Its cost is reading the module, the `wasm-opt` validation of
input and output, and the checker's regeneration of every injected body. Nothing in the
README or tests describes a throughput or memory option. `wasm-opt` (Binaryen 130) must
be on `PATH`; a missing tool is an error.

## Trade-offs

The post-link guarantees (stack, poison gate, no raw import references) are what the
package's asynchronous lane relies on, and they cost the validation passes above. Use
`--check` in a pipeline to re-verify without relinking.
