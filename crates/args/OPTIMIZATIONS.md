<!-- SPDX-License-Identifier: CC-BY-4.0 -->

# Optimizing `purrdf-args`

`purrdf-args` reads a command line for the `purrdf` command. See the
[README](./README.md) for the declaration model.

## Automatic

- **One table-driven walk.** A command is a `Spec` of argument declarations. Each
  argument word is matched against the declared option names in a single pass, with no
  procedural macro and no dependency beyond the standard library. The same declaration
  produces the help text, the version line, the legal values in a usage error and the
  typed command, so no second description of the command tree is built.
- **No environment or filesystem reads.** Parsing takes `&[OsString]` and returns a typed
  value or an `Outcome`; the same arguments produce the same result on every host,
  including `wasm32-unknown-unknown`.

## Opt-in

There is no flag. A caller that parses many command lines shares one `Spec` rather than
rebuilding it per call.

`parse_spec` measures zero vector operations and zero fused multiply-adds on every
configuration of the SIMD gate; the argument match is byte comparison, not a vector kernel.
`purrdf-cli` times the parser over its real command tree in `benches/command_line.rs`.
