// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! File adapter to the shared public shard request.

use crate::{CliError, source::read_raw_bytes_bounded};
use purrdf::gts::reader::GtsReadLimits;
use purrdf_args::{Arg, ArgError, Kind, Node, Parsed};
use std::io::Write as _;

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
        let request =
            read_raw_bytes_bounded(&self.request, limits.encoded_input_bytes).map_err(|cause| {
                CliError::DocumentInput {
                    path: self.request.clone(),
                    cause,
                }
            })?;
        let answer =
            purrdf_validate::shard_query::execute_shard_request(&request, limits, |name, left| {
                if name == "-" {
                    return Err(purrdf_core::RdfDiagnostic::error(
                        "gts-shard-file",
                        "supply a file path for every immutable input",
                    ));
                }
                read_raw_bytes_bounded(name, left).map_err(|error| {
                    purrdf_validate::native_error::diagnostic("gts-shard-file", error, None)
                })
            })
            .map_err(CliError::Diagnostic)?;
        std::io::stdout()
            .lock()
            .write_all(answer.as_bytes())
            .map_err(CliError::OutputIo)
    }
}
