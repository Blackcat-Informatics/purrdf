// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Focused sub-parsers for the SHACL shapes graph loader.

pub(crate) mod admission;
pub(crate) mod annotations;
pub(crate) mod cardinality;
pub(crate) mod closed_by_types;
pub(crate) mod custom_fn;
pub(crate) mod functions;
mod native_roles;
pub(crate) mod node_expr;
pub(crate) mod recursion;
pub(crate) mod rule_parse;
pub(crate) mod shacl_instance;
pub(crate) mod target_types;
pub(crate) mod wellformed;
