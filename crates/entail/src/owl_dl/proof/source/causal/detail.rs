// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Native support refusals and their borrowed payloads.

use super::{Input, RefutationReplay, slice};
use crate::owl_dl::{
    concept::Role,
    proof::CheckReport,
    roles::{LicenceError, source::Input as RoleInput},
};
use std::fmt;
use thin_rust_error::{ErrorValue, ErrorVisitor, StructuredError};

/// Evidence retained when a selected refutation lacks checked causal support.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CausalSupportDetail(pub(crate) Failure);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Failure {
    Recording,
    CurrentSupport,
    Undecided,
    Unclosed {
        replay: Box<RefutationReplay>,
        captured: usize,
    },
    Support {
        cause: slice::Error,
        merge: Option<usize>,
    },
}

impl fmt::Display for CausalSupportDetail {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            Failure::Recording => f.write_str("the selected run has no recorded native proof"),
            Failure::CurrentSupport => {
                f.write_str("causal recording requires checked current support")
            }
            Failure::Undecided => f.write_str("the selected run is undecided"),
            Failure::Unclosed { replay, captured } => {
                write!(f, "{replay:?}; captured clashes={captured}")
            }
            Failure::Support { cause, merge } => {
                if let Some(index) = merge {
                    write!(f, "merge {index}: ")?;
                }
                cause.fmt(f)
            }
        }
    }
}

impl std::error::Error for CausalSupportDetail {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        if let Failure::Support { cause, .. } = &self.0 {
            Some(cause)
        } else {
            None
        }
    }
}

impl StructuredError for CausalSupportDetail {
    fn visit<'error>(&'error self, visitor: &mut dyn ErrorVisitor<'error>) {
        self.0.visit(visitor);
    }
}

impl StructuredError for Failure {
    thin_rust_error::error_visit! {
        Recording => "owl-proof-no-recording" {},
        CurrentSupport => "owl-proof-no-current-support" {},
        Undecided => "owl-proof-undecided-run" {},
        Unclosed { replay, captured } => "owl-proof-unclosed-run" {
            "replay" => Record(replay.as_ref()), "captured" => Unsigned(*captured as u128),
        },
        Support { cause, merge } => "owl-proof-missing-support" {
            "cause" => Cause(cause),
            "merge" => Value(merge.map_or(ErrorValue::Absent, |index| ErrorValue::Unsigned(index as u128))),
        },
    }
}

impl StructuredError for RefutationReplay {
    thin_rust_error::error_visit! {
        @record self { checked_merges, branches, clashes, merges, data_clashes, unrecorded, checks } => "owl-proof-refutation-replay" {
            "checked_merges" => Unsigned(self.checked_merges as u128),
            "branches" => Unsigned(self.branches as u128),
            "clashes" => Unsigned(self.clashes as u128),
            "merges" => Unsigned(self.merges as u128),
            "data_clashes" => Unsigned(self.data_clashes as u128),
            "unrecorded" => Unsigned(self.unrecorded as u128),
            "checks" => Record(&self.checks),
        }
    }
}

impl StructuredError for CheckReport {
    thin_rust_error::error_visit! {
        @record self { attested, trusted, unattested, rests_on } => "owl-proof-check-report" {
            "attested" => Unsigned(self.attested as u128),
            "trusted" => Unsigned(self.trusted as u128),
            "unattested" => Unsigned(self.unattested as u128),
            "rests_on" => List(self.rests_on.iter().map(|entry| ErrorValue::Code(entry.as_str()))),
        }
    }
}

impl fmt::Display for slice::Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self, f)
    }
}

impl std::error::Error for slice::Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Storage(error) => Some(error),
            Self::RoleLicence(error) => Some(error),
            _ => None,
        }
    }
}

impl StructuredError for slice::Error {
    thin_rust_error::error_visit! {
        Storage(cause) => "owl-proof-slice-storage" { "cause" => Cause(cause) },
        Stopped => "owl-proof-slice-stopped" {},
        MissingFact => "owl-proof-slice-missing-fact" {},
        MissingPath => "owl-proof-slice-missing-path" {},
        MissingEffect => "owl-proof-slice-missing-effect" {},
        MissingKey(key) => "owl-proof-slice-missing-key" { "key" => Unsigned(*key as u128) },
        MissingMembership { key, individual } => "owl-proof-slice-missing-membership" {
            "key" => Unsigned(*key as u128), "individual" => Unsigned(u128::from(*individual)),
        },
        MissingClash => "owl-proof-slice-missing-clash" {},
        MissingInput(input) => "owl-proof-slice-missing-input" { "input" => Record(input) },
        MissingSyntax => "owl-proof-slice-missing-syntax" {},
        MissingSchema(schema) => "owl-proof-slice-missing-schema" { "schema" => Unsigned(*schema as u128) },
        UnexpectedSchema => "owl-proof-slice-unexpected-schema" {},
        RoleLicence(cause) => "owl-proof-slice-role-licence" { "cause" => Cause(cause) },
    }
}

impl fmt::Display for LicenceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(self, f)
    }
}

impl std::error::Error for LicenceError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        if let Self::Storage(cause) = self {
            Some(cause)
        } else {
            None
        }
    }
}

impl StructuredError for LicenceError {
    thin_rust_error::error_visit! {
        Storage(cause) => "owl-role-licence-storage" { "cause" => Cause(cause) },
        Stopped => "owl-role-licence-stopped" {},
        MissingTransition => "owl-role-licence-missing-transition" {},
        MissingInput(input) => "owl-role-licence-missing-input" { "input" => Record(input) },
        MissingOrder {sub, sup} => "owl-role-licence-missing-order" {
            "sub" => Record(sub), "sup" => Record(sup),
        },
    }
}

impl StructuredError for Input {
    thin_rust_error::error_visit! {
        Type(index) => "owl-input-type" { "index" => Unsigned(*index as u128) },
        Role(index) => "owl-input-role" { "index" => Unsigned(*index as u128) },
        Equality(index) => "owl-input-equality" { "index" => Unsigned(*index as u128) },
        Distinct(index) => "owl-input-distinct" { "index" => Unsigned(*index as u128) },
        Key(index) => "owl-input-key" { "index" => Unsigned(*index as u128) },
        Inverse(left,right) => "owl-input-inverse" { "left" => Unsigned(u128::from(*left)), "right" => Unsigned(u128::from(*right)) },
        SubRole {sub,sup} => "owl-input-sub-role" { "sub" => Unsigned(u128::from(*sub)), "sup" => Unsigned(u128::from(*sup)) },
        Transitive(role) => "owl-input-transitive" { "role" => Unsigned(u128::from(*role)) },
        Asymmetric(role) => "owl-input-asymmetric" { "role" => Unsigned(u128::from(*role)) },
        DisjointRole(left,right) => "owl-input-disjoint-role" { "left" => Unsigned(u128::from(*left)), "right" => Unsigned(u128::from(*right)) },
    }
}

impl StructuredError for RoleInput {
    thin_rust_error::error_visit! {
        Chain(index) => "owl-role-input-chain" { "index" => Unsigned(*index as u128) },
        Inclusion(sub,sup) => "owl-role-input-inclusion" { "sub" => Record(sub), "sup" => Record(sup) },
        Reflexive(role) => "owl-role-input-reflexive" { "role" => Record(role) },
    }
}

impl StructuredError for Role {
    thin_rust_error::error_visit! {
        Named(id) => "owl-role-named" { "id" => Unsigned(u128::from(*id)) },
        Inv(id) => "owl-role-inverse" { "id" => Unsigned(u128::from(*id)) },
    }
}
