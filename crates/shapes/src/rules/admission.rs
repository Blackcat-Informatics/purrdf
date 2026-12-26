// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Original rule-set selection and processor operands.

use crate::ShapesError;
use crate::srl::CheckLevel;
use crate::term::{NamedNode, Term};
use purrdf_lex::allocation::{Memory, Resident};
use thin_rust_error::{ErrorValue, ErrorVisitor, StructuredError};

/// A refused rule source, check level, processor or rule set.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuleAdmissionError(Box<Failure>);

#[derive(Clone, Debug, PartialEq, Eq)]
enum Failure {
    Processor {
        subject: Term,
        processor: Term,
        rule_set: bool,
    },
    MissingSet(NamedNode),
    MissingSource,
    ConflictingSources,
    GraphOnSrl(String),
    ReservedBaseGraph {
        role: &'static str,
        iri: &'static str,
    },
    UnknownLevel(String),
}

impl ShapesError {
    fn admission(failure: Failure) -> Self {
        Memory::new(&mut Resident)
            .boxed(failure)
            .map_or_else(Self::Storage, |cause| {
                Self::RuleAdmission(RuleAdmissionError(cause))
            })
    }

    pub(crate) fn reserved_base_graph(role: &'static str, iri: &'static str) -> Self {
        Self::admission(Failure::ReservedBaseGraph { role, iri })
    }

    /// Refuse a request without a rule source, or report storage failure.
    pub fn missing_rule_source() -> Self {
        Self::admission(Failure::MissingSource)
    }

    /// Refuse simultaneous SHACL and SPARQL rule sources, or report storage failure.
    pub fn conflicting_rule_sources() -> Self {
        Self::admission(Failure::ConflictingSources)
    }

    /// Retain a shapes graph name supplied with SPARQL rules, or report storage failure.
    pub fn graph_on_srl(graph: &str) -> Self {
        Memory::new(&mut Resident)
            .string(graph)
            .map_or_else(Self::Storage, |name| {
                Self::admission(Failure::GraphOnSrl(name))
            })
    }

    /// Retain an unknown SPARQL rule check level, or report storage failure.
    pub fn unknown_check_level(level: &str) -> Self {
        Memory::new(&mut Resident)
            .string(level)
            .map_or_else(Self::Storage, |name| {
                Self::admission(Failure::UnknownLevel(name))
            })
    }
}

impl RuleAdmissionError {
    pub(super) fn processor(subject: Term, processor: Term, rule_set: bool) -> Self {
        Self(Box::new(Failure::Processor {
            subject,
            processor,
            rule_set,
        }))
    }
    pub(super) fn missing_set(iri: NamedNode) -> Self {
        Self(Box::new(Failure::MissingSet(iri)))
    }
}

impl std::fmt::Display for RuleAdmissionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0.as_ref() {
            Failure::MissingSource => {
                f.write_str("no rule source: name a SHACL shapes graph or a SPARQL 1.2 RL rule set")
            }
            Failure::ReservedBaseGraph { role, iri } => write!(
                f,
                "{role} graph <{iri}> conflicts with the reserved base graph"
            ),
            Failure::ConflictingSources => f.write_str(
                "two rule sources: a SHACL shapes graph and a SPARQL 1.2 RL rule set are two \
                 rule sets, and neither specification defines running them as one; name one",
            ),
            Failure::GraphOnSrl(_) => f.write_str(
                "a shapes-graph IRI names the graph a SHACL shapes graph's rules see the shapes \
                 graph under, and a SPARQL 1.2 RL rule set has no shapes graph; drop it, or run \
                 a SHACL shapes graph",
            ),
            Failure::UnknownLevel(name) => {
                write!(
                    f,
                    "`{name}` is not a SPARQL 1.2 RL check level; name one of "
                )?;
                for (index, level) in CheckLevel::ALL.into_iter().enumerate() {
                    if index != 0 {
                        f.write_str(", ")?;
                    }
                    write!(f, "`{level}`")?;
                }
                Ok(())
            }
            Failure::Processor {
                subject,
                processor,
                rule_set,
            } => {
                let kind = if *rule_set { "rule set" } else { "rule" };
                write!(
                    f,
                    "{kind} {subject} declares sh:ruleProcessor {processor}, which this rules engine \
                    has not been given a processor for; SHACL 1.2 Inference Rules: \"A rules \
                    engine that encounters rules or rule sets with a value for \
                    sh:ruleProcessor that they are unable to handle MUST report a failure\""
                )
            }
            Failure::MissingSet(iri) => write!(
                f,
                "rule set {} is not declared in the shapes graph (no sh:RuleSet of that IRI)",
                Term::NamedNode(iri.clone())
            ),
        }
    }
}

impl std::error::Error for RuleAdmissionError {}

impl StructuredError for RuleAdmissionError {
    fn visit<'e>(&'e self, visitor: &mut dyn ErrorVisitor<'e>) {
        match self.0.as_ref() {
            Failure::MissingSource => visitor.variant("shacl-rule-source-missing"),
            Failure::ReservedBaseGraph { role, iri } => {
                visitor.variant("shacl-rule-reserved-base-graph");
                visitor.value(Some("role"), ErrorValue::Code(role));
                visitor.value(Some("iri"), ErrorValue::Identifier(iri));
            }
            Failure::ConflictingSources => visitor.variant("shacl-rule-sources-conflict"),
            Failure::GraphOnSrl(graph) => {
                visitor.variant("srl-unexpected-shapes-graph");
                visitor.value(Some("graph"), ErrorValue::Identifier(graph));
            }
            Failure::UnknownLevel(level) => {
                visitor.variant("srl-unknown-check-level");
                visitor.value(Some("level"), ErrorValue::Text(level));
                visitor.begin_list(Some("allowed"), CheckLevel::ALL.len());
                for choice in CheckLevel::ALL {
                    visitor.value(None, ErrorValue::Code(choice.name()));
                }
                visitor.end_list();
            }
            Failure::Processor {
                subject,
                processor,
                rule_set,
            } => {
                visitor.variant(if *rule_set {
                    "shacl-rule-set-processor"
                } else {
                    "shacl-rule-processor"
                });
                visitor.value(Some("subject"), ErrorValue::Record(subject));
                visitor.value(Some("processor"), ErrorValue::Record(processor));
            }
            Failure::MissingSet(iri) => {
                visitor.variant("shacl-rule-set-missing");
                visitor.value(Some("iri"), ErrorValue::Identifier(iri.as_str()));
            }
        }
    }
}
