// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The `purrdf` command-line parser, a leaf crate that reads no environment or filesystem.
//!
//! Optimization guide: <https://blackcat-informatics.github.io/purrdf/guides/crates/args.html>
//!
//! Each command is declared once as data: a [`Spec`] of [`Arg`] declarations and, for a
//! subcommand group, a list of [`Variant`]s. The same declaration drives the walk over
//! the command line, the `--help` and `--version` text, the list of legal values in a
//! usage error, and the typed command a [`Node`] or [`Subcommands`] builds from the
//! parsed values.
//!
//! Parsing reads only its arguments. It never reads the environment, the filesystem or
//! the terminal, so the same arguments produce the same outcome on every host. A refusal
//! is an [`Outcome::Usage`] carrying the complete diagnostic; the binary writes it to
//! standard error and exits 2.

mod error;
mod help;
mod matches;
mod parse;
mod spec;

pub use error::{UsageError, UsageKind};
pub use matches::{ArgError, Matches, Occurrence, ValueChoice, parse_number};
pub use parse::{Meta, Outcome, parse, parse_spec};
pub use spec::{Arg, Check, Group, Kind, Node, Parsed, Spec, Subcommands, Variant};
