// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! File adapter to the shared public shard request.

use crate::{
    CliError,
    source::{acquire_document, read_snapshot_file},
};
use purrdf::gts::reader::GtsReadLimits;
use std::io::Write as _;
use thin_rust_args::{Arg, ArgError, Kind, Node, Parsed};

#[derive(Debug)]
pub(crate) struct Query {
    pub(crate) request: String,
}

impl Node for Query {
    fn args() -> Vec<Arg> {
        vec![
            Arg::new(
                "request",
                Kind::Positional,
                "REQUEST",
                "Trusted public shard request JSON path.",
            )
            .required(),
        ]
    }

    fn build(p: &Parsed) -> Result<Self, ArgError> {
        Ok(Self {
            request: p.matches.string("request")?,
        })
    }
}

impl Query {
    pub(crate) fn execute(&self, limits: GtsReadLimits) -> Result<(), CliError> {
        let request = acquire_document(&self.request, limits.encoded_input_bytes)?;
        let answer =
            purrdf_validate::shard_query::execute_shard_request(&request, limits, |name, left| {
                if name == "-" {
                    return Err(purrdf_core::RdfDiagnostic::error(
                        "gts-shard-file",
                        "supply a file path for every immutable input",
                    ));
                }
                read_snapshot_file(name, left)
            })
            .map_err(CliError::Diagnostic)?;
        std::io::stdout()
            .lock()
            .write_all(answer.as_bytes())
            .map_err(CliError::OutputIo)
    }
}
