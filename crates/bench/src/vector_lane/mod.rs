// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The vector-retrieval lane: nearest-neighbour measurement on an independently produced
//! embedding corpus, report-only.
//!
//! Host tooling only: it starts `curl` and `h5dump`, reads and writes files and times queries,
//! so it lives with the `vector-lane` binary and not in the portable library half.

#![allow(
    unreachable_pub,
    reason = "the modules belong to one binary; their items are the contract between its files"
)]

pub mod acquire;
pub mod artifact;
pub mod classify;
pub mod corpus;
pub mod error;
pub mod measure;
pub mod pins;
pub mod report;
pub mod space;
