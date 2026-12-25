<!--
SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
SPDX-License-Identifier: CC-BY-4.0
-->

# `purrdf-args` — the declarative argument parser behind the `purrdf` command

`purrdf-args` parses a command line from data. Each command is a `Spec` of `Arg`
declarations and, for a command group, a list of `Variant`s. The one declaration drives the
walk over the arguments, the `--help` and `--version` text, the legal values listed in a
usage error and the typed command a `Node` builds from the parsed values.

Parsing takes arguments as `&[OsString]` from the caller. It reads no environment variable,
no file and no terminal, and has one dependency, the dependency-free [`thin-rust-error`](https://crates.io/crates/thin-rust-error), so it builds for
`wasm32-unknown-unknown`. A refusal is an `Outcome::Usage` carrying the complete diagnostic;
the caller decides where to write it and which status to exit with.

`purrdf-cli` declares the `purrdf` command tree with it. The crate is not published.

Build and test it with `cargo test -p purrdf-args`; the repository gates are described in
the root `AGENTS.md`.
