// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! SPARQL 1.2 RL documents: parse, check, resolve imports, stratify, infer.
//!
//! The four preparation stages of SPARQL 1.2 RL are four calls, each failing with its own
//! [`SrlError`] variant, so a caller — and the W3C harness — can tell a document the
//! grammar refuses from a rule set that is not well formed, from one that cannot be
//! stratified:
//!
//! 1. [`parse`] — §7 "SPARQL-RL Grammar": [`SrlError::Syntax`].
//! 2. [`RuleSetDocument::resolve_imports`] — §4.5 "Processing Imports":
//!    [`SrlError::Import`].
//! 3. [`RuleSetDocument::check_well_formed`] — §4.2 "Well-formedness Conditions":
//!    [`SrlError::WellFormedness`].
//! 4. [`RuleSetDocument::stratify`] — §4.4 "Stratification": [`SrlError::Stratification`].
//!
//! [`parse_and_check`] runs 1, 3 and 4 (a document with imports is not stratified until
//! they are resolved); [`check`] runs all four from an import table, well-formedness again
//! over the imported rules, and evaluates nothing. [`infer`] — "Infer is the operation that applies a rule set to
//! a given base graph and produces an inference graph containing inferred triples" —
//! runs 3 and 4 before §6 "Rule Set Evaluation".
//!
//! # Imports
//!
//! §4.5: "Reading documents from the web has security implications. Support for
//! importing rule sets is optional for SRL processors. Further, implementations MAY
//! provide partial support, such as supporting imports of certain rules sets and not
//! others, and possibly from a verified copy." PurRDF performs no I/O of its own (the
//! library is the same on every target, `wasm32` included), so a document's imports are
//! resolved through a caller-supplied [`ImportResolver`] — which may fetch, read a
//! verified copy, or decline an import it does not support — following the §B "Example
//! Imports Algorithm": each import URL is read once ("Processors MUST only import a rule
//! set once to avoid infinite loops when processing IMPORTS statements"), depth first,
//! and merged ("MR.rules = RS1.rules ∪ RS2.rules; MR.data = rdf_merge(RS1.data,
//! RS2.data)"). The §4.5 error conditions are each an [`SrlError::Import`]: "An
//! implementation that provides partial support MUST signal an error if it encounters an
//! import that it does not support" (the resolver declines), "An implementation MUST
//! signal an error if it can not resolve the import document, or if the document is not
//! syntactically valid". A document whose imports are not resolved is refused by
//! [`RuleSetDocument::stratify`] and [`infer`] with the same error, since its rule set is
//! not the one it declares.

use std::borrow::Cow;
use std::fmt;
use std::sync::Arc;

use ::purrdf_rdf::RdfDataset;
use purrdf_datalog::seminaive::EvalError;
use purrdf_iri::LineIndex;
use purrdf_lex::allocation::{Memory, Resident, StorageError};
use purrdf_lex::walk::WorkList;

use super::depend;
use super::eval::{self, Inference};
use super::ir::{DeclaredSchedule, ElementRule, IrRule, IrRuleBody, RuleSet, Scheduling};
use super::syntax;
use crate::data::ShaclData;
use crate::rules::RuleOptions;
use crate::shapes::Shapes;
use crate::term::{NamedNode, Term, Triple};

/// The failure associated with a SPARQL rule import IRI.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ImportRefusal {
    /// An unresolved document reached stratification.
    Unresolved,
    /// No entry supplies the requested rule set.
    MissingEntry,
    /// The key is a valid relative reference.
    RelativeKey,
    /// The import key is syntactically invalid.
    InvalidKey(Box<purrdf_iri::IriError>),
    /// The same IRI occurs twice in the table.
    DuplicateKey {
        /// Zero-based index of the first entry.
        first: usize,
        /// Zero-based index of the duplicate.
        duplicate: usize,
    },
    /// The caller's resolver declined the request with its own message.
    Resolver(String),
    /// The imported document failed to parse.
    Document(Box<SrlError>),
}

impl fmt::Display for ImportRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Unresolved => f.write_str(
                "the document's imports are not resolved; resolve them with \
                          RuleSetDocument::resolve_imports (SPARQL 1.2 RL §6.2: \"Evaluation \
                          of a rule set involves collecting all imported rule sets, building \
                          a single, combined rule set\")",
            ),
            Self::MissingEntry => f.write_str(UNRESOLVED_IMPORT_MESSAGE),
            Self::RelativeKey | Self::InvalidKey(_) => f.write_str(
                "an import-table key must be the absolute IRI an IMPORTS names; \
                 this one could never match one",
            ),
            Self::DuplicateKey { .. } => f.write_str(
                "the import table names this IRI twice, and one IRI names one \
                 rule set; keeping either would be a choice made for the caller",
            ),
            Self::Resolver(message) => f.write_str(message),
            Self::Document(cause) => cause.fmt(f),
        }
    }
}

thin_rust_error::error_sources!(ImportRefusal, patterns
    Self::InvalidKey(cause) => cause.as_ref(),
    Self::Document(cause) => cause.as_ref(),
);

impl thin_rust_error::StructuredError for ImportRefusal {
    thin_rust_error::error_visit! {
        Unresolved => "srl-import-unresolved" {},
        MissingEntry => "srl-import-missing-entry" {},
        RelativeKey => "srl-import-relative-key" {},
        InvalidKey(cause) => "srl-import-invalid-key" { "cause" => Cause(cause.as_ref()) },
        DuplicateKey { first, duplicate } => "srl-import-duplicate-key" {
            "first" => Unsigned(*first as u128), "duplicate" => Unsigned(*duplicate as u128),
        },
        Resolver(message) => "srl-import-resolver" { "message" => Message(message) },
        Document(cause) => "srl-import-document" { "cause" => Cause(cause.as_ref()) },
    }
}

/// Why a SPARQL 1.2 RL document was refused, by the stage that refused it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum SrlError {
    /// Original violated condition of a directly evaluated IR rule.
    RuleWellFormedness(super::ir::WellFormednessError),
    /// Original rule failure and its actual execution coordinates.
    Execution(Box<crate::rules::RuleExecutionError>),
    /// Original failure of the graph-free input operation.
    TripleSource(purrdf_core::TripleReadError),
    /// Data materialization or a shapes operation refused evaluation.
    Shapes(crate::error::ShapesError),
    /// The document is not a SPARQL-RL Document: §7 "A conforming SRL document is an RDF
    /// string that conforms to the grammar starting with the RuleSet production".
    Syntax {
        /// The import IRI for an imported document or the retrieval IRI for a root
        /// parsed with [`RuleSetDocument::parse_retrieved`]. An anonymous root has no IRI.
        document: Option<String>,
        /// Byte offset in the original document.
        offset: usize,
        /// 1-based line.
        line: u64,
        /// 1-based column.
        column: u32,
        /// What the grammar refused.
        cause: Box<syntax::SyntaxRefusal>,
    },
    /// An import could not be resolved (§4.5).
    Import {
        /// The import IRI.
        iri: String,
        /// Original refusal, including the resolver message or nested syntax failure.
        cause: ImportRefusal,
    },
    /// An import table ([`RuleSetDocument::resolve_import_table`]) supplies rule sets the
    /// import closure never names: each would be read and never used.
    UnreachedImports {
        /// The unreached table keys, in table order.
        iris: Vec<String>,
    },
    /// A rule is not well formed (§4.2).
    WellFormedness {
        /// The rule and its original document coordinates.
        rule: Box<RuleLocation>,
        /// The original violated condition and variable operands.
        cause: super::ir::WellFormednessError,
    },
    /// The rule set violates the stratification condition (§4.4.1): "there is no
    /// recursive dependency involving a closed dependency in the dependency graph".
    Stratification {
        /// The rule whose closed dependency lies in a cycle.
        rule: Box<RuleLocation>,
        /// The rule it depends on through that closed edge.
        depends_on: Box<RuleLocation>,
        /// The cycle, `rule -> depends_on -> … -> rule`, each rule named.
        cycle: Vec<RuleLocation>,
    },
    /// The rule set passed a rule-evaluation limit ([`InferOptions`]): the
    /// term-generating round limit, the generated-term budget, the stored-fact limit or
    /// the join-step limit. Names the limit, the numbers, the knob that raises it and, for
    /// the two term limits, the rules that inferred a new term in the last round.
    LimitExceeded(Box<crate::rules::RuleLimitExceeded>),
    /// Caller cancellation refused a complete inference result.
    Stopped {
        /// Original native stopped error, including consumed resources.
        cause: Box<EvalError>,
    },
    /// The dependency scheduler failed before it produced a stratification.
    Schedule(Box<EvalError>),
    /// Evaluation failed: a guard error, the fixed term-arena ceiling passed, or an
    /// inferred triple that is not an RDF triple.
    Evaluation {
        /// Why.
        message: String,
    },
}

impl thin_rust_error::StructuredError for SrlError {
    thin_rust_error::error_visit! {
        RuleWellFormedness(cause) => "srl-rule-well-formedness" { "cause" => Cause(cause) },
        Execution(cause) => "srl-execution" { "cause" => Cause(cause.as_ref()) },
        TripleSource(cause) => "srl-triple-source" { "cause" => Cause(cause) },
        Shapes(cause) => "srl-shapes" { "cause" => Cause(cause) },
        Syntax { document, offset, line, column, cause } => "srl-syntax" {
            "offset" => ByteCount(*offset as u128),
            "document" => Value(document.as_deref().map_or(thin_rust_error::ErrorValue::Absent, thin_rust_error::ErrorValue::Identifier)),
            "line" => Unsigned(u128::from(*line)), "column" => Unsigned(u128::from(*column)),
            "cause" => Cause(cause.as_ref()),
        },
        Import { iri, cause } => "srl-import" { "iri" => Identifier(iri), "cause" => Cause(cause) },
        UnreachedImports { iris } => "srl-unreached-imports" {
            "iris" => List(iris.iter().map(|iri| thin_rust_error::ErrorValue::Identifier(iri))),
        },
        WellFormedness { rule, cause } => "srl-well-formedness" {
            "rule" => Record(rule.as_ref()), "cause" => Cause(cause),
        },
        Stratification { rule, depends_on, cycle } => "srl-stratification" {
            "rule" => Record(rule.as_ref()), "depends_on" => Record(depends_on.as_ref()),
            "cycle" => List(cycle.iter().map(|rule| thin_rust_error::ErrorValue::Record(rule))),
        },
        LimitExceeded(cause) => "srl-limit-exceeded" { "cause" => Cause(cause.as_ref()) },
        Stopped { cause } => "srl-stopped" { "cause" => Cause(cause.as_ref()) },
        Schedule(cause) => "srl-schedule" { "cause" => Cause(cause.as_ref()) },
        Evaluation { message } => "srl-evaluation" { "message" => Message(message) },
    }
}

impl fmt::Display for SrlError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RuleWellFormedness(cause) => {
                write!(f, "SPARQL 1.2 RL evaluation failed: {cause}")
            }
            Self::Execution(error) => {
                let mut cause = error.cause.as_ref();
                while let crate::rules::RulesError::Execution(nested) = cause {
                    cause = nested.cause.as_ref();
                }
                match cause {
                    crate::rules::RulesError::LimitExceeded(limit) => {
                        write!(f, "SPARQL 1.2 RL evaluation failed: {limit}")
                    }
                    crate::rules::RulesError::WellFormedness(cause) => {
                        write!(f, "SPARQL 1.2 RL evaluation failed: {cause}")
                    }
                    crate::rules::RulesError::Shapes(crate::error::ShapesError::RuleTriple(
                        error,
                    )) => {
                        write!(f, "SPARQL 1.2 RL evaluation failed: {error}")
                    }
                    crate::rules::RulesError::Failed(message)
                    | crate::rules::RulesError::Schedule {
                        detail: message, ..
                    } => {
                        write!(f, "SPARQL 1.2 RL evaluation failed: {message}")
                    }
                    cause => cause.fmt(f),
                }
            }
            Self::Shapes(error) => error.fmt(f),
            Self::TripleSource(error) => error.fmt(f),
            Self::Syntax {
                document,
                offset: _,
                line,
                column,
                cause,
            } => match document {
                None => write!(
                    f,
                    "SPARQL 1.2 RL syntax error at line {line} column {column}: {cause}"
                ),
                Some(iri) => write!(
                    f,
                    "SPARQL 1.2 RL syntax error in <{iri}> at line {line} column {column}: {cause}"
                ),
            },
            Self::Import { iri, cause } => {
                write!(f, "SPARQL 1.2 RL import <{iri}> failed: {cause}")
            }
            Self::UnreachedImports { iris } => write!(
                f,
                "the SPARQL 1.2 RL rule set's import closure never reaches {}, so the import \
                 table's rule {} would be read and never used; remove {}",
                iris.iter()
                    .map(|iri| format!("<{iri}>"))
                    .collect::<Vec<_>>()
                    .join(", "),
                if iris.len() == 1 { "set" } else { "sets" },
                if iris.len() == 1 { "it" } else { "them" },
            ),
            Self::WellFormedness { rule, cause } => {
                write!(f, "SPARQL 1.2 RL {rule} is not well formed: {cause}")
            }
            Self::Stratification {
                rule,
                depends_on,
                cycle,
            } => {
                write!(
                    f,
                    "the SPARQL 1.2 RL rule set is not stratifiable: {rule} depends on {depends_on} \
                 through negation, grouping or a run-once rule, inside the cycle "
                )?;
                for member in cycle {
                    write!(f, "{member} -> ")?;
                }
                write!(
                    f,
                    "{rule} \
                 (SPARQL 1.2 RL §4.4.1: \"there is no recursive dependency involving a closed \
                 dependency in the dependency graph\")"
                )
            }
            Self::LimitExceeded(limit) => {
                write!(f, "SPARQL 1.2 RL evaluation failed: {limit}")
            }
            Self::Stopped { cause } => cause.fmt(f),
            Self::Schedule(cause) => write!(f, "SPARQL 1.2 RL evaluation failed: {cause}"),
            Self::Evaluation { message } => write!(f, "SPARQL 1.2 RL evaluation failed: {message}"),
        }
    }
}

impl std::error::Error for SrlError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Execution(error) => Some(error.as_ref()),
            Self::Shapes(error) => Some(error),
            Self::TripleSource(error) => Some(error),
            Self::Import { cause, .. } => Some(cause),
            Self::Syntax { cause, .. } => Some(cause.as_ref()),
            Self::WellFormedness { cause, .. } => Some(cause),
            Self::RuleWellFormedness(cause) => Some(cause),
            Self::LimitExceeded(error) => Some(error.as_ref()),
            Self::Stopped { cause } | Self::Schedule(cause) => Some(cause.as_ref()),
            _ => None,
        }
    }
}

impl From<SrlError> for crate::ShapesError {
    fn from(error: SrlError) -> Self {
        match error {
            SrlError::Execution(error) => Self::RuleExecution(error),
            SrlError::Shapes(error) => error,
            other => Memory::new(&mut Resident)
                .boxed(other)
                .map_or_else(Self::Storage, Self::Srl),
        }
    }
}

/// One rule of a document.
#[derive(Debug, Clone)]
pub struct SrlRule {
    location: RuleLocation,
    /// The rule.
    rule: ElementRule,
}

/// Identity and source coordinates of one rule in the combined rule set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleLocation {
    /// Zero-based index in the combined document before stratification.
    pub index: usize,
    /// Explicit rule IRI, absent for an anonymous rule.
    pub iri: Option<NamedNode>,
    /// The import IRI for an imported document or the retrieval IRI for a root
    /// parsed with [`RuleSetDocument::parse_retrieved`]. An anonymous root has no IRI.
    pub document: Option<String>,
    /// 1-based line of its `RULE` keyword.
    pub line: u64,
    /// 1-based column of its `RULE` keyword.
    pub column: u32,
}

impl RuleLocation {
    fn retain(&self, memory: &mut Memory<'_, Resident>) -> Result<Self, StorageError> {
        Ok(Self {
            index: self.index,
            iri: self
                .iri
                .as_ref()
                .map(|iri| memory.string(iri.as_str()).map(NamedNode::new_unchecked))
                .transpose()?,
            document: self
                .document
                .as_deref()
                .map(|iri| memory.string(iri))
                .transpose()?,
            line: self.line,
            column: self.column,
        })
    }

    fn retained_box(&self, memory: &mut Memory<'_, Resident>) -> Result<Box<Self>, StorageError> {
        let location = self.retain(memory)?;
        memory.boxed(location)
    }
}

impl thin_rust_error::StructuredError for RuleLocation {
    fn visit<'e>(&'e self, visitor: &mut dyn thin_rust_error::ErrorVisitor<'e>) {
        use thin_rust_error::ErrorValue;
        visitor.variant("srl-rule-location");
        visitor.value(Some("index"), ErrorValue::Unsigned(self.index as u128));
        visitor.value(
            Some("iri"),
            self.iri.as_ref().map_or(ErrorValue::Absent, |iri| {
                ErrorValue::Identifier(iri.as_str())
            }),
        );
        visitor.value(
            Some("document"),
            self.document
                .as_deref()
                .map_or(ErrorValue::Absent, ErrorValue::Identifier),
        );
        visitor.value(Some("line"), ErrorValue::Unsigned(u128::from(self.line)));
        visitor.value(
            Some("column"),
            ErrorValue::Unsigned(u128::from(self.column)),
        );
    }
}

impl fmt::Display for RuleLocation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.iri {
            Some(iri) => write!(f, "rule <{}> (", iri.as_str())?,
            None => f.write_str("the rule at ")?,
        }
        write!(f, "line {} column {}", self.line, self.column)?;
        if let Some(document) = &self.document {
            write!(f, " of <{document}>")?;
        }
        if self.iri.is_some() {
            f.write_str(")")?;
        }
        Ok(())
    }
}

impl SrlRule {
    /// The rule's IRI, when written: "A rule can be given a URI to help identify it."
    #[must_use]
    pub fn iri(&self) -> Option<&NamedNode> {
        self.location.iri.as_ref()
    }

    /// The rule, in the rule-set IR.
    #[must_use]
    pub fn rule(&self) -> &ElementRule {
        &self.rule
    }

    /// The rule named for a person: its IRI, else where it is written.
    #[must_use]
    pub fn describe(&self) -> String {
        self.location.to_string()
    }
}

/// A parsed SPARQL 1.2 RL rule set.
#[derive(Debug, Clone)]
pub struct RuleSetDocument {
    draft: super::Draft,
    /// The rules, in document order (imported rules after the importer's).
    rules: Vec<SrlRule>,
    /// "ruleset.data — The RDF graph formed by union of the data blocks in the rule set."
    data: Vec<[Term; 3]>,
    /// "ruleset.imports — The set of imports of a rule set", not yet resolved.
    imports: Vec<NamedNode>,
    /// The `VERSION` labels, in document order.
    versions: Vec<String>,
    /// The retrieval IRI that seeds the visited set for §B.
    location: Option<String>,
}

/// Reads an imported rule set: given an import IRI, the document's text, or why it
/// cannot be read or is not supported.
pub trait ImportResolver {
    /// The SPARQL-RL document at `iri`.
    ///
    /// # Errors
    ///
    /// The import is not supported, or its document cannot be read.
    fn resolve(&mut self, iri: &str) -> Result<String, String>;
}

impl<F: FnMut(&str) -> Result<String, String>> ImportResolver for F {
    fn resolve(&mut self, iri: &str) -> Result<String, String> {
        self(iri)
    }
}

/// One stratum of a stratification: "A stratification layer SL, is a pair of disjoint
/// sets of rules (SL.once, SL.general)".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stratum {
    /// The run-once rules, by index into [`RuleSetDocument::rules`], in document order.
    pub once: Vec<usize>,
    /// The general rules, by index, in document order.
    pub general: Vec<usize>,
}

/// Parse a SPARQL 1.2 RL document — the grammar only; see [`parse_and_check`].
///
/// `base` is the document's base IRI from outside it (SPARQL 1.2 RL §7.4: "Base URI from
/// the Encapsulating Entity", "Base URI from the Retrieval URI"); `None` leaves only its
/// own `BASE` directives, so a relative IRI before any is an error.
/// This base resolves references in an unnamed document. Use
/// [`RuleSetDocument::parse_retrieved`] when the document has a retrieval IRI.
///
/// # Errors
///
/// [`SrlError::Syntax`].
pub fn parse(text: &str, base: Option<&str>) -> Result<RuleSetDocument, SrlError> {
    parse_document(text, base, None, super::Draft::default())
}

/// Parse a SPARQL 1.2 RL document, check its rules are well formed, and — when it has no
/// imports — that it can be stratified.
///
/// # Errors
///
/// [`SrlError::Syntax`], [`SrlError::WellFormedness`], [`SrlError::Stratification`].
pub fn parse_and_check(text: &str, base: Option<&str>) -> Result<RuleSetDocument, SrlError> {
    let document = parse(text, base)?;
    document.check_well_formed()?;
    if document.imports.is_empty() {
        document.stratify()?;
    }
    Ok(document)
}

/// How far [`check`] takes a rule set: each level is one of SPARQL 1.2 RL's conformance
/// questions, and each includes the ones before it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CheckLevel {
    /// §7: "A conforming SRL document is an RDF string that conforms to the grammar
    /// starting with the RuleSet production" — the document and every document its
    /// `IMPORTS` closure reads. The question a W3C positive syntax test asks, "regardless
    /// of well-formedness and stratification".
    Syntax,
    /// [`Self::Syntax`], and §4.2: "A rule set is a well-formed rule set if and only if all
    /// rules of the rule set are well-formed rules" — the imported rules included.
    WellFormed,
    /// [`Self::WellFormed`], and §4.4: the combined rule set can be stratified. Every static
    /// check [`infer`] applies before it evaluates, so a rule set accepted at this level is
    /// one [`infer`] will not refuse before reading the base graph. The default.
    #[default]
    Stratified,
}

impl CheckLevel {
    /// Every level, in order.
    pub const ALL: [Self; 3] = [Self::Syntax, Self::WellFormed, Self::Stratified];

    /// The level's name, as every host spells it: `syntax`, `well-formed`, `stratified`.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Syntax => "syntax",
            Self::WellFormed => "well-formed",
            Self::Stratified => "stratified",
        }
    }

    /// The level [`Self::name`] spells, or `None`.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|level| level.name() == name)
    }

    /// What an accepted rule set is at this level, for [`CheckedRuleSet::summary`].
    const fn verdict(self) -> &'static str {
        match self {
            Self::Syntax => "is syntactically valid",
            Self::WellFormed => "is well formed",
            Self::Stratified => "is well formed and stratified",
        }
    }
}

impl fmt::Display for CheckLevel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// The static checks SPARQL 1.2 RL applies to a rule set before §6 "Rule Set Evaluation",
/// up to `level`, and nothing else: the §7 grammar, the §4.5 `IMPORTS` closure resolved
/// from `imports` (each imported document held to the grammar), then — from
/// [`CheckLevel::WellFormed`] — §4.2 well-formedness of every rule, imported ones
/// included, then — at [`CheckLevel::Stratified`] — §4.4 stratification of the combined
/// rule set. No base graph is read and no rule is evaluated.
///
/// This function uses [`super::Draft::December2026`] for the root and all imports,
/// as do Python `check_rules`, WebAssembly `shaclCheckRules` and C
/// `purrdf_shacl_check_rules`. For the same draft, base IRI, retrieval IRI and
/// imports, a rules run applies the same static checks at [`CheckLevel::Stratified`].
/// Use [`super::Draft::check_source`] to match a CLI run with an explicit
/// `--srl-draft` or a retrieval IRI for the root.
///
/// `base` is the rule set's base IRI from outside it, as [`parse`] takes it. `imports` is
/// the import table [`RuleSetDocument::resolve_import_table`] resolves the `IMPORTS`
/// closure from — the empty table still refuses a rule set that imports anything, and an
/// entry the closure never reaches is refused as unused.
///
/// # Errors
///
/// [`SrlError::Syntax`], [`SrlError::Import`], [`SrlError::UnreachedImports`],
/// [`SrlError::WellFormedness`], [`SrlError::Stratification`] — each naming the stage that
/// refused, so a caller can tell a document the grammar refuses from a rule set that is
/// ill formed from one that cannot be stratified.
pub fn check(
    text: &str,
    base: Option<&str>,
    imports: &[(&str, &str)],
    level: CheckLevel,
) -> Result<CheckedRuleSet, SrlError> {
    super::Draft::default().check(text, base, imports, level)
}

impl super::Draft {
    /// Apply this draft's grammar and scope rules to the root and its imports.
    ///
    /// # Errors
    /// Returns the same stage-specific errors as [`check`].
    pub fn check(
        self,
        text: &str,
        base: Option<&str>,
        imports: &[(&str, &str)],
        level: CheckLevel,
    ) -> Result<CheckedRuleSet, SrlError> {
        self.check_source(text, base, None, imports, level)
    }

    /// Check this draft with a separate retrieval identity for the root.
    /// The resolution base takes precedence over the retrieval IRI, which
    /// seeds the visited set even when a base overrides it. Without a
    /// retrieval IRI the root is anonymous.
    ///
    /// # Errors
    ///
    /// Returns the same stage-specific errors as [`Self::check`].
    pub fn check_source(
        self,
        text: &str,
        base: Option<&str>,
        retrieval: Option<&purrdf_iri::BaseIri>,
        imports: &[(&str, &str)],
        level: CheckLevel,
    ) -> Result<CheckedRuleSet, SrlError> {
        let location = retrieval.map(purrdf_iri::BaseIri::as_str);
        let document = parse_document(text, base.or(location), location, self)?;
        let (document, imported) = document.resolve_import_table_listing(imports)?;
        if level >= CheckLevel::WellFormed {
            document.check_well_formed()?;
        }
        let strata = if level >= CheckLevel::Stratified {
            Some(document.stratify()?)
        } else {
            None
        };
        Ok(CheckedRuleSet {
            level,
            document,
            imported,
            strata,
        })
    }
}

/// A SPARQL 1.2 RL rule set [`check`] accepted at its [`CheckLevel`]: parsed with its
/// imports resolved and combined, and — as the level asks — well formed and stratified.
#[derive(Debug, Clone)]
pub struct CheckedRuleSet {
    /// The level it was checked to.
    level: CheckLevel,
    /// The combined rule set, imports resolved.
    document: RuleSetDocument,
    /// The imported rule sets' IRIs, in the order §B read them.
    imported: Vec<String>,
    /// The stratification of the combined rule set, when the level asked for it.
    strata: Option<Vec<Stratum>>,
}

impl CheckedRuleSet {
    /// The level the rule set was checked to.
    #[must_use]
    pub const fn level(&self) -> CheckLevel {
        self.level
    }

    /// The combined rule set — the importer's rules, then every imported rule — which
    /// [`infer`] takes when the level was [`CheckLevel::Stratified`].
    #[must_use]
    pub fn document(&self) -> &RuleSetDocument {
        &self.document
    }

    /// The combined rule set, owned.
    #[must_use]
    pub fn into_document(self) -> RuleSetDocument {
        self.document
    }

    /// The IRIs of the imported rule sets, each once, in the order they were read.
    #[must_use]
    pub fn imported(&self) -> &[String] {
        &self.imported
    }

    /// The stratification layers of the combined rule set (§4.4.2), or `None` below
    /// [`CheckLevel::Stratified`], which does not stratify.
    #[must_use]
    pub fn strata(&self) -> Option<&[Stratum]> {
        self.strata.as_deref()
    }

    /// The one-line summary every host reports for an accepted rule set: the level it
    /// passed, the counts of rules, data-block triples, imported rule sets and (when
    /// stratified) strata, and the `VERSION` labels.
    #[must_use]
    pub fn summary(&self) -> String {
        fn plural(count: usize, one: &str, many: &str) -> String {
            format!("{count} {}", if count == 1 { one } else { many })
        }
        let versions = if self.document.versions.is_empty() {
            "no VERSION".to_owned()
        } else {
            use purrdf_lex::json_escape::{JsonEscapes, push_string};
            let mut labels = String::from("VERSION ");
            for (i, label) in self.document.versions.iter().enumerate() {
                if i > 0 {
                    labels.push_str(", ");
                }
                push_string(&mut labels, label, JsonEscapes::Controls);
            }
            labels
        };
        let mut counts = vec![
            plural(self.document.rules.len(), "rule", "rules"),
            plural(self.document.data.len(), "data triple", "data triples"),
            plural(
                self.imported.len(),
                "imported rule set",
                "imported rule sets",
            ),
        ];
        if let Some(strata) = &self.strata {
            counts.push(plural(strata.len(), "stratum", "strata"));
        }
        counts.push(versions);
        format!(
            "SPARQL 1.2 RL rule set {} (level {}): {}",
            self.level.verdict(),
            self.level.name(),
            counts.join(", ")
        )
    }
}

/// Options for [`infer`]: caller-selected time and entropy, the four rule-evaluation
/// limits, and how the host names their knobs.
#[derive(Debug, Clone)]
pub struct InferOptions {
    /// The limits, as the rules engine takes them.
    rules: RuleOptions,
}

impl Default for InferOptions {
    fn default() -> Self {
        Self {
            rules: RuleOptions::default().with_limit_knobs(crate::rules::LimitKnobs::new(
                "InferOptions::with_max_term_generating_rounds",
                "InferOptions::with_max_generated_terms",
                "InferOptions::with_max_stored_facts",
                "InferOptions::with_max_join_steps",
            )),
        }
    }
}

purrdf_lex::constructors! {
    impl InferOptions {
        pub(crate) fn from_rules(rules: RuleOptions) -> Self { .. };
    }
}

impl InferOptions {
    /// Select the exact evaluation time for every query in this inference.
    #[must_use]
    pub fn with_now(mut self, now: purrdf_xsd::temporal::DateTime) -> Self {
        self.rules = self.rules.with_now(now);
        self
    }

    /// Refuse the inference unless the program it executes derives none of the
    /// predicates `declarations` protect; the refusal is [`SrlError::Execution`].
    #[must_use]
    pub fn with_never_derive_declarations(
        mut self,
        declarations: purrdf_datalog::admission::NeverDeriveDeclarations,
    ) -> Self {
        self.rules = self.rules.with_never_derive_declarations(declarations);
        self
    }

    /// Select the reproducible query-seed sequence described by
    /// [`RuleOptions::with_entropy_seed`].
    #[must_use]
    pub fn with_entropy_seed(mut self, seed: u64) -> Self {
        self.rules = self.rules.with_entropy_seed(seed);
        self
    }

    /// Permit exactly `rounds` evaluation rounds that infer a term the evaluation graph
    /// did not hold. A general rule builds no blank node and assigns nothing, but it can
    /// build a triple term from a triple term it matched, every round; SPARQL 1.2 RL §C:
    /// "Applications should take care to limit the amount of computation and memory usage
    /// that can be caused by applying a SPARQL-RL rule set."
    ///
    /// The default and its reasoning are
    /// [`RuleOptions::with_max_term_generating_rounds`]'s; a run past the limit is
    /// refused as [`SrlError::Execution`] carrying the limit refusal.
    #[must_use]
    pub fn with_max_term_generating_rounds(mut self, rounds: u64) -> Self {
        self.rules = self.rules.with_max_term_generating_rounds(rounds);
        self
    }

    /// Permit exactly `terms` terms inferred beyond the input's; the default and its
    /// reasoning are [`RuleOptions::with_max_generated_terms`]'s, and a run past the
    /// budget is refused as [`SrlError::Execution`] carrying the limit refusal.
    #[must_use]
    pub fn with_max_generated_terms(mut self, terms: u64) -> Self {
        self.rules = self.rules.with_max_generated_terms(terms);
        self
    }

    /// Permit an evaluation store of exactly `facts` facts — the base graph, the data
    /// blocks and every inferred triple; the default and its reasoning are
    /// [`RuleOptions::with_max_stored_facts`]'s, and a run past the limit is refused as
    /// [`SrlError::Execution`] carrying the limit refusal.
    #[must_use]
    pub fn with_max_stored_facts(mut self, facts: u64) -> Self {
        self.rules = self.rules.with_max_stored_facts(facts);
        self
    }

    /// Permit exactly `steps` candidate solutions enumerated by the rule bodies; the
    /// default and its reasoning are [`RuleOptions::with_max_join_steps`]'s, and a run past
    /// the limit is refused as [`SrlError::Execution`] carrying the limit refusal.
    #[must_use]
    pub fn with_max_join_steps(mut self, steps: u64) -> Self {
        self.rules = self.rules.with_max_join_steps(steps);
        self
    }

    /// Name the limits' knobs as the host exposes them (see
    /// [`RuleOptions::with_limit_knobs`]).
    #[must_use]
    pub fn with_limit_knobs(mut self, knobs: crate::rules::LimitKnobs) -> Self {
        self.rules = self.rules.with_limit_knobs(knobs);
        self
    }
}

/// Apply a rule set to a base graph — the default graph of `base` — and return the
/// inference graph: SPARQL 1.2 RL §6, "Inputs: data graph G, called the base graph, and a
/// rule set RS. Output: an RDF graph GI of inferred triples".
///
/// # Errors
///
/// [`SrlError::Import`] for unresolved imports, [`SrlError::WellFormedness`],
/// [`SrlError::Stratification`], [`SrlError::Evaluation`], and [`SrlError::Execution`]
/// for a failure of the run, a passed limit included: its cause is the limit refusal.
pub fn infer(
    document: &RuleSetDocument,
    base: &RdfDataset,
    options: &InferOptions,
) -> Result<Inference, SrlError> {
    infer_until(document, base, options, None)
}

/// Infer with a borrowed cooperative stop signal, outside the program identity.
///
/// Document, source and admission errors retain their precedence. A stopped run
/// returns its native cause and usage, never a partially inferred graph.
///
/// # Errors
///
/// The errors of [`infer`], plus [`SrlError::Stopped`].
pub fn infer_until(
    document: &RuleSetDocument,
    base: &RdfDataset,
    options: &InferOptions,
    stop: Option<&dyn purrdf_core::StopSignal>,
) -> Result<Inference, SrlError> {
    document.check_well_formed()?;
    document.stratify()?;
    let projected = crate::engine::project_dataset(base).map_err(SrlError::Shapes)?;
    let data = ShaclData::new(Arc::clone(&projected), projected, None);
    eval::evaluate_with(
        &document.rule_set(),
        &data,
        &Shapes::default(),
        &options.rules,
        eval::Reexecution::Incremental,
        stop,
    )
    .map_err(|error| document.evaluation_error(error))
}

/// Apply parsed SPARQL 1.2 RL directly to a graph-free read operation.
///
/// The compiled clauses and store have three positions. The result retains compact
/// triple/reifier/annotation tables; no quad dataset is materialized.
///
/// # Errors
///
/// Preserves the input operation's original typed failure, then the same document,
/// stratification, guard and budget errors as [infer]. A fresh read operation is
/// required to retry after an input failure.
pub fn infer_triples(
    document: &RuleSetDocument,
    base: &purrdf_core::TripleRead<'_>,
    options: &InferOptions,
) -> Result<Inference<purrdf_core::TripleDataset>, SrlError> {
    infer_triples_until(document, base, options, None)
}

/// Graph-free inference with the same cooperative stop and usage contract.
///
/// # Errors
///
/// Original input failures and the errors of [`infer_until`].
pub fn infer_triples_until(
    document: &RuleSetDocument,
    base: &purrdf_core::TripleRead<'_>,
    options: &InferOptions,
    stop: Option<&dyn purrdf_core::StopSignal>,
) -> Result<Inference<purrdf_core::TripleDataset>, SrlError> {
    use purrdf_core::DatasetView as _;
    base.checked_read(|base| {
        document.check_well_formed()?;
        document.stratify()?;
        eval::evaluate_triples(&document.rule_set(), base, &options.rules, stop)
            .map_err(|error| document.evaluation_error(error))
    })
    .map_err(SrlError::TripleSource)?
}

impl RuleSetDocument {
    /// Preserve the one public rule-error mapping for both physical carriers.
    fn evaluation_error(&self, error: crate::rules::RulesError) -> SrlError {
        match error {
            crate::rules::RulesError::Execution(mut error) => {
                if let crate::rules::RulesError::LimitExceeded(limit) = error.cause.as_mut() {
                    limit.rename(|index| self.rules.get(index).map(SrlRule::describe));
                }
                SrlError::Execution(error)
            }
            crate::rules::RulesError::Shapes(error) => SrlError::Shapes(error),
            crate::rules::RulesError::LimitExceeded(mut limit) => {
                limit.rename(|index| self.rules.get(index).map(SrlRule::describe));
                SrlError::LimitExceeded(limit)
            }
            crate::rules::RulesError::Failed(message) => SrlError::Evaluation { message },
            crate::rules::RulesError::Schedule { cause, .. } => SrlError::Schedule(cause),
            crate::rules::RulesError::WellFormedness(cause) => SrlError::RuleWellFormedness(cause),
            crate::rules::RulesError::Stopped { cause } => SrlError::Stopped { cause },
        }
    }

    /// The rules, in document order.
    #[must_use]
    pub fn rules(&self) -> &[SrlRule] {
        &self.rules
    }

    /// The triples of the data blocks.
    #[must_use]
    pub fn data(&self) -> &[[Term; 3]] {
        &self.data
    }

    /// The imports not yet resolved.
    #[must_use]
    pub fn imports(&self) -> &[NamedNode] {
        &self.imports
    }

    /// The `VERSION` labels, in document order.
    #[must_use]
    pub fn versions(&self) -> &[String] {
        &self.versions
    }

    /// The rule set in the rule-set IR, scheduled by stratification.
    #[must_use]
    pub fn rule_set(&self) -> RuleSet<'static> {
        RuleSet {
            rules: self
                .rules
                .iter()
                .enumerate()
                .map(|(index, rule)| IrRule {
                    id: rule
                        .location
                        .iri
                        .clone()
                        .map_or_else(|| Term::blank(format!("srl-rule-{index}")), Term::NamedNode),
                    body: IrRuleBody::Elements(rule.rule.clone()),
                    schedule: DeclaredSchedule::default(),
                    expected_predicates: Vec::new(),
                })
                .collect(),
            data: self.data.clone(),
            scheduling: Scheduling::Stratified,
        }
    }

    /// SPARQL 1.2 RL §4.2: "A rule set is a well-formed rule set if and only if all rules
    /// of the rule set are well-formed rules."
    ///
    /// # Errors
    ///
    /// [`SrlError::WellFormedness`] naming the first ill-formed rule.
    pub fn check_well_formed(&self) -> Result<(), SrlError> {
        for rule in &self.rules {
            rule.rule.check_well_formed().map_err(|cause| {
                rule.location
                    .retained_box(&mut Memory::new(&mut Resident))
                    .map_or_else(SrlError::storage, |rule| SrlError::WellFormedness {
                        rule,
                        cause,
                    })
            })?;
        }
        Ok(())
    }

    /// The stratification of the (resolved) rule set: §4.4.2's algorithm over §4.3's
    /// dependency graph.
    ///
    /// # Errors
    ///
    /// [`SrlError::Import`] when imports are unresolved, [`SrlError::Stratification`]
    /// naming a closed dependency in a cycle and the cycle.
    pub fn stratify(&self) -> Result<Vec<Stratum>, SrlError> {
        if let Some(iri) = self.imports.first() {
            return Err(SrlError::import(iri.as_str(), ImportRefusal::Unresolved));
        }
        let schedule = depend::stratify(&self.rule_set()).map_err(|error| match error {
            EvalError::NonStratifiableRules {
                rule,
                depends_on,
                cycle,
            } => self
                .stratification_error(rule, depends_on, &cycle)
                .unwrap_or_else(SrlError::storage),
            EvalError::Storage(error) => SrlError::storage(error),
            other => Memory::new(&mut Resident)
                .boxed(other)
                .map_or_else(SrlError::storage, SrlError::Schedule),
        })?;
        Ok(schedule
            .layers()
            .iter()
            .map(|layer| Stratum {
                once: layer.once().iter().flatten().copied().collect(),
                general: layer.iterating().iter().flatten().copied().collect(),
            })
            .collect())
    }

    fn stratification_error(
        &self,
        rule: usize,
        depends_on: usize,
        cycle: &[usize],
    ) -> Result<SrlError, StorageError> {
        let mut resident = Resident;
        let mut memory = Memory::new(&mut resident);
        Ok(SrlError::Stratification {
            rule: self.rules[rule].location.retained_box(&mut memory)?,
            depends_on: self.rules[depends_on].location.retained_box(&mut memory)?,
            cycle: memory.try_map(cycle, |&index, memory| {
                self.rules[index].location.retain(memory)
            })?,
        })
    }

    /// Parse a document retrieved at `location` under the default draft.
    /// The location supplies its initial base. Import resolution treats that
    /// IRI as already visited, including after a local `BASE` directive.
    ///
    /// # Errors
    ///
    /// Returns the grammar and storage failures of [`parse`].
    pub fn parse_retrieved(text: &str, location: &purrdf_iri::BaseIri) -> Result<Self, SrlError> {
        let iri = location.as_str();
        parse_document(text, Some(iri), Some(iri), super::Draft::default())
    }

    /// Resolve the document's imports through `resolver`, depth first, each import read
    /// once — SPARQL 1.2 RL §B. An imported document is parsed with its import IRI as its
    /// base (§7.4, "the URL from which a particular SPARQL-RL document was retrieved"),
    /// its rules follow the importer's, and its data-block blank nodes are standardized
    /// apart ("rdf_merge").
    ///
    /// # Errors
    ///
    /// [`SrlError::Import`]: the resolver declines or fails, or an imported document is
    /// not a SPARQL-RL Document.
    pub fn resolve_imports(&self, resolver: &mut dyn ImportResolver) -> Result<Self, SrlError> {
        self.resolve_imports_listing(&mut |iri| {
            resolver.resolve(iri).map_err(ImportRefusal::Resolver)
        })
        .map(|(merged, _)| merged)
    }

    /// [`Self::resolve_imports`], also answering the IRIs of the rule sets it read, in
    /// the order it read them.
    fn resolve_imports_listing<T: AsRef<str>>(
        &self,
        resolver: &mut dyn FnMut(&str) -> Result<T, ImportRefusal>,
    ) -> Result<(Self, Vec<String>), SrlError> {
        let mut visited = Memory::new(&mut Resident)
            .try_map(&self.location, |iri, memory| memory.string(iri))
            .map_err(SrlError::storage)?;
        let preloaded = visited.len();
        let mut merged = Self {
            draft: self.draft,
            rules: self.rules.clone(),
            data: self.data.clone(),
            imports: Vec::new(),
            versions: self.versions.clone(),
            location: self.location.clone(),
        };
        resolve_into(&self.imports, &mut visited, resolver, &mut merged)?;
        visited.drain(..preloaded);
        Ok((merged, visited))
    }
}

/// Why an import no table entry names is unresolved — the text of the
/// [`SrlError::Import`] [`RuleSetDocument::resolve_import_table`] refuses it with.
pub const UNRESOLVED_IMPORT_MESSAGE: &str = "no import-table entry supplies the rule set it \
     names, and PurRDF fetches nothing it was not handed; supply that rule set's text under \
     this IRI";

impl RuleSetDocument {
    /// Resolve the document's imports from a caller-supplied TABLE of `(import IRI, rule
    /// set text)` pairs — the one route every PurRDF host resolves `IMPORTS` through.
    ///
    /// PurRDF fetches nothing (see [`ImportResolver`]), so the table is the whole of
    /// what an import can resolve to, followed transitively by [`Self::resolve_imports`]:
    /// an imported rule set's own `IMPORTS` are looked up in the same table, each IRI read
    /// once. A table entry must also be USED — an entry the closure never names would be
    /// read and never used, so it is refused rather than ignored.
    ///
    /// # Errors
    ///
    /// [`SrlError::Import`] for a table key that is not an absolute IRI or that the table
    /// names twice, for an import no entry names ([`UNRESOLVED_IMPORT_MESSAGE`]), and for
    /// an entry that is not a SPARQL-RL document; [`SrlError::UnreachedImports`] for
    /// entries the closure never names.
    pub fn resolve_import_table(&self, table: &[(&str, &str)]) -> Result<Self, SrlError> {
        self.resolve_import_table_listing(table)
            .map(|(merged, _)| merged)
    }

    /// [`Self::resolve_import_table`], also answering the IRIs of the rule sets it read.
    fn resolve_import_table_listing(
        &self,
        table: &[(&str, &str)],
    ) -> Result<(Self, Vec<String>), SrlError> {
        for (index, (iri, _)) in table.iter().enumerate() {
            match purrdf_iri::is_absolute(iri) {
                Ok(true) => {}
                Ok(false) => return Err(SrlError::import(iri, ImportRefusal::RelativeKey)),
                Err(error) => {
                    let cause = Memory::new(&mut Resident)
                        .boxed(error)
                        .map_err(SrlError::storage)?;
                    return Err(SrlError::import(iri, ImportRefusal::InvalidKey(cause)));
                }
            }
            if let Some(first) = table[..index]
                .iter()
                .position(|(earlier, _)| earlier == iri)
            {
                return Err(SrlError::import(
                    iri,
                    ImportRefusal::DuplicateKey {
                        first,
                        duplicate: index,
                    },
                ));
            }
        }
        let resolved = self.resolve_imports_listing(&mut |iri| {
            table
                .iter()
                .find_map(|&(key, text)| (key == iri).then_some(text))
                .ok_or(ImportRefusal::MissingEntry)
        })?;
        if resolved.1.len() != table.len() {
            let unused = table
                .iter()
                .filter(|&&(key, _)| !resolved.1.iter().any(|iri| iri == key));
            let iris = Memory::new(&mut Resident)
                .try_map(unused, |&(key, _), memory| memory.string(key))
                .map_err(SrlError::storage)?;
            return Err(SrlError::UnreachedImports { iris });
        }
        Ok(resolved)
    }
}

impl SrlError {
    fn storage(error: StorageError) -> Self {
        Self::Shapes(crate::ShapesError::Storage(error))
    }

    fn import(iri: &str, cause: ImportRefusal) -> Self {
        Memory::new(&mut Resident)
            .string(iri)
            .map_or_else(Self::storage, |iri| Self::Import { iri, cause })
    }
}

/// §B `imports(RS, V)`, merging into `merged`.
fn resolve_into<T: AsRef<str>>(
    imports: &[NamedNode],
    visited: &mut Vec<String>,
    resolver: &mut dyn FnMut(&str) -> Result<T, ImportRefusal>,
    merged: &mut RuleSetDocument,
) -> Result<(), SrlError> {
    let mut roots = imports.iter();
    let mut pending = WorkList::<NamedNode, 8>::new();
    let mut imported = 0usize;
    while let Some(import) = pending
        .pop()
        .map(Cow::Owned)
        .or_else(|| roots.next().map(Cow::Borrowed))
    {
        let iri = import.as_str();
        if visited.iter().any(|seen| seen == iri) {
            continue;
        }
        let mut resident = Resident;
        let mut memory = Memory::new(&mut resident);
        let key = memory.string(iri).map_err(SrlError::storage)?;
        memory.push(visited, key).map_err(SrlError::storage)?;
        let text = resolver(iri).map_err(|cause| SrlError::import(iri, cause))?;
        let document =
            parse_document(text.as_ref(), Some(iri), Some(iri), merged.draft).map_err(|error| {
                if matches!(error, SrlError::Shapes(crate::ShapesError::Storage(_))) {
                    return error;
                }
                Memory::new(&mut Resident)
                    .boxed(error)
                    .map_or_else(SrlError::storage, |cause| {
                        SrlError::import(iri, ImportRefusal::Document(cause))
                    })
            })?;
        imported += 1;
        // rdf_merge: the imported data's blank nodes are not the merged data's.
        let prefix = {
            let mut prefix = format!("import{imported}-");
            while merged
                .data
                .iter()
                .flatten()
                .any(|term| mentions_label_prefix(term, &prefix))
            {
                prefix.insert(0, 'x');
            }
            prefix
        };
        let offset = merged.rules.len();
        merged
            .rules
            .extend(document.rules.into_iter().map(|mut rule| {
                rule.location.index += offset;
                rule
            }));
        merged.data.extend(
            document
                .data
                .iter()
                .map(|triple| triple.each_ref().map(|term| prefix_blanks(term, &prefix))),
        );
        merged.versions.extend(document.versions);
        // Drain children before the next sibling. A repeated IRI belongs
        // to its first visit, even when a later sibling already names it.
        for child in document.imports.into_iter().rev() {
            pending
                .try_push_admitted(child, &mut memory)
                .map_err(SrlError::storage)?;
        }
    }
    Ok(())
}

/// Whether a blank-node label in `term` starts with `prefix`.
fn mentions_label_prefix(term: &Term, prefix: &str) -> bool {
    match term {
        Term::BlankNode(label) => label.starts_with(prefix),
        Term::Triple(inner) => {
            mentions_label_prefix(&inner.subject, prefix)
                || mentions_label_prefix(&inner.object, prefix)
        }
        Term::NamedNode(_) | Term::Literal(_) => false,
    }
}

/// `term` with every blank-node label prefixed.
fn prefix_blanks(term: &Term, prefix: &str) -> Term {
    match term {
        Term::BlankNode(label) => Term::blank(format!("{prefix}{label}")),
        Term::Triple(inner) => Term::Triple(Box::new(Triple {
            subject: prefix_blanks(&inner.subject, prefix),
            predicate: inner.predicate.clone(),
            object: prefix_blanks(&inner.object, prefix),
        })),
        Term::NamedNode(_) | Term::Literal(_) => term.clone(),
    }
}

/// Parse `text` under `base`, naming `document` in errors and rules.
fn parse_document(
    text: &str,
    base: Option<&str>,
    document: Option<&str>,
    draft: super::Draft,
) -> Result<RuleSetDocument, SrlError> {
    let lines = LineIndex::new(text);
    let parsed = syntax::parse(text, base, draft).map_err(|error| match error {
        syntax::SyntaxError::Storage(error) => SrlError::storage(error),
        syntax::SyntaxError::Refused { offset, cause } => {
            let position = lines.locate(text, offset);
            let mut resident = Resident;
            let mut memory = Memory::new(&mut resident);
            document
                .map(|iri| memory.string(iri))
                .transpose()
                .and_then(|document| {
                    memory.boxed(cause).map(|cause| SrlError::Syntax {
                        document,
                        offset,
                        line: position.line,
                        column: position.column,
                        cause,
                    })
                })
                .unwrap_or_else(SrlError::storage)
        }
    })?;
    let mut resident = Resident;
    let mut memory = Memory::new(&mut resident);
    let retain_document =
        |memory: &mut Memory<'_, Resident>| document.map(|iri| memory.string(iri)).transpose();
    Ok(RuleSetDocument {
        draft,
        rules: memory
            .try_map(
                parsed.rules.into_iter().enumerate(),
                |(index, rule), memory| {
                    let position = lines.locate(text, rule.offset);
                    Ok::<_, StorageError>(SrlRule {
                        location: RuleLocation {
                            index,
                            iri: rule.iri,
                            document: retain_document(memory)?,
                            line: position.line,
                            column: position.column,
                        },
                        rule: rule.rule,
                    })
                },
            )
            .map_err(SrlError::storage)?,
        data: parsed.data,
        imports: parsed.imports,
        versions: parsed.versions,
        location: retain_document(&mut memory).map_err(SrlError::storage)?,
    })
}

impl SrlError {
    /// Whether an original rule refusal is semantic or operational.
    #[must_use]
    pub const fn failure_class(&self) -> crate::error::FailureClass {
        match self {
            Self::Execution(error) => error.failure_class(),
            Self::Shapes(error) => error.failure_class(),
            Self::TripleSource(_) | Self::LimitExceeded(_) | Self::Stopped { .. } => {
                crate::error::FailureClass::Processor
            }
            Self::Syntax { .. }
            | Self::Import { .. }
            | Self::UnreachedImports { .. }
            | Self::WellFormedness { .. }
            | Self::RuleWellFormedness(_)
            | Self::Stratification { .. }
            | Self::Schedule(_)
            | Self::Evaluation { .. } => crate::error::FailureClass::Evaluation,
        }
    }
}
