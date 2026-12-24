// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The one rules engine: SHACL rules and SPARQL 1.2 RL on `purrdf-datalog`.
//!
//! Every rule PurRDF executes is first a rule of the rule-set IR ([`ir`]). The IR is
//! lowered onto `purrdf-datalog`'s clause IR, scheduled — by the rules' declared
//! `sh:layer` / `sh:order` / `sh:runOnce` for SHACL rules, by SPARQL 1.2 RL's rule-level
//! stratification otherwise ([`purrdf_datalog::schedule::stratify_rules`]) — and
//! evaluated by that crate's ordered schedule
//! ([`purrdf_datalog::schedule::evaluate_scheduled`]). This module supplies what the
//! clause IR cannot say itself: what a SPARQL expression, a SHACL node expression or a
//! SPARQL CONSTRUCT means (the guard evaluator), and the SHACL layer-boundary actions
//! (expected derived triples, their reifiers, temporary triples).
//!
//! SPARQL 1.2 RL text (W3C Working Draft 22 December 2026,
//! <https://www.w3.org/TR/2026/WD-sparql12-rl-20261222/>) enters through [`parse`] /
//! [`parse_and_check`] — the §7 grammar, then §4.2 well-formedness and §4.4
//! stratification, each refusal typed by its stage ([`SrlError`]) — or [`check`], which
//! also resolves the `IMPORTS` closure from an import table and evaluates nothing, and is
//! evaluated by [`infer`], SPARQL 1.2 RL's "infer" operation.
//!
//! There is no second fixpoint anywhere in this crate: [`crate::rules`] holds the SHACL
//! rule model and the producers that execute one SHACL rule once, and nothing else.

pub mod ir;

mod depend;
mod document;
#[cfg(test)]
mod equivalence_tests;
pub(crate) mod eval;
mod identity;
mod lower;
pub(crate) mod reads;
pub(crate) mod sparql_rule;
mod syntax;

pub use document::{
    CheckLevel, CheckedRuleSet, ImportRefusal, ImportResolver, InferOptions, RuleLocation,
    RuleSetDocument, SrlError, SrlRule, Stratum, UNRESOLVED_IMPORT_MESSAGE, check, infer,
    infer_triples, infer_triples_until, infer_until, parse, parse_and_check,
};
pub use eval::{Explanation, Inference, InvalidTriple, evaluate};
pub use syntax::{GrammarRule, SyntaxRefusal};

/// SPARQL Rules grammar and scope law applied throughout an import closure.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Draft {
    /// The September grammar uses DATA as its base-graph qualifier.
    September2026,
    /// The December grammar uses GROUND and admits grouping.
    #[default]
    December2026,
}
