// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Native operands for service proof disagreements.

use super::{ClaimSubject, DlAxiom, DlCompleteness, ProofAnswer, Verdict};
use crate::reasoner::SchemaObstruction;
use std::fmt::{self, Display};
use thin_rust_error::{ErrorValue, StructuredError};

impl ClaimSubject {
    pub(super) fn retain(&self) -> Result<Box<Self>, purrdf_lex::allocation::StorageError> {
        use purrdf_core::{OwnedTermFoldError, TermValue};
        use purrdf_lex::allocation::{Memory, Resident};
        let mut resident = Resident;
        let mut memory = Memory::new(&mut resident);
        let mut copy = |term: &TermValue| {
            term.try_clone_with_memory(&mut memory, |_| Ok::<_, std::convert::Infallible>(()))
                .map_err(|error| match error {
                    OwnedTermFoldError::Storage(error) => error,
                    OwnedTermFoldError::Visitor(never) => match never {},
                })
        };
        let subject = match self {
            Self::Consistent => Self::Consistent,
            Self::ClassSatisfiable { class } => Self::ClassSatisfiable {
                class: copy(class)?,
            },
            Self::Subsumption { sub, sup } => Self::Subsumption {
                sub: copy(sub)?,
                sup: copy(sup)?,
            },
            Self::Type { individual, class } => Self::Type {
                individual: copy(individual)?,
                class: copy(class)?,
            },
            Self::Axiom { axiom } => {
                let axiom = match axiom.as_ref() {
                    DlAxiom::SubClassOf { sub, sup } => DlAxiom::SubClassOf {
                        sub: copy(sub)?,
                        sup: copy(sup)?,
                    },
                    DlAxiom::EquivalentClasses { left, right } => DlAxiom::EquivalentClasses {
                        left: copy(left)?,
                        right: copy(right)?,
                    },
                    DlAxiom::DisjointClasses { left, right } => DlAxiom::DisjointClasses {
                        left: copy(left)?,
                        right: copy(right)?,
                    },
                    DlAxiom::ClassAssertion { individual, class } => DlAxiom::ClassAssertion {
                        individual: copy(individual)?,
                        class: copy(class)?,
                    },
                    DlAxiom::ObjectPropertyAssertion {
                        subject,
                        property,
                        object,
                    } => DlAxiom::ObjectPropertyAssertion {
                        subject: copy(subject)?,
                        property: copy(property)?,
                        object: copy(object)?,
                    },
                    DlAxiom::SameIndividual { left, right } => DlAxiom::SameIndividual {
                        left: copy(left)?,
                        right: copy(right)?,
                    },
                    DlAxiom::DifferentIndividuals { left, right } => {
                        DlAxiom::DifferentIndividuals {
                            left: copy(left)?,
                            right: copy(right)?,
                        }
                    }
                    DlAxiom::SubObjectPropertyOf { sub, sup } => DlAxiom::SubObjectPropertyOf {
                        sub: copy(sub)?,
                        sup: copy(sup)?,
                    },
                };
                Self::Axiom {
                    axiom: memory.boxed(axiom)?,
                }
            }
            Self::Module { digest } => Self::Module { digest: *digest },
        };
        memory.boxed(subject)
    }
}

impl StructuredError for ClaimSubject {
    thin_rust_error::error_visit! {
    Consistent => "owl-claim-consistent" {},
    ClassSatisfiable { class } => "owl-claim-class-satisfiable" {"class" => Record(class)},
    Subsumption { sub,sup } => "owl-claim-subsumption" {"sub" => Record(sub),"sup" => Record(sup)},
    Type { individual,class } => "owl-claim-type" {"individual" => Record(individual),"class" => Record(class)},
    Axiom { axiom } => "owl-claim-axiom" {"axiom" => Record(axiom.as_ref())},
    Module { digest } => "owl-claim-module" {"digest" => Bytes(digest)},
    }
}
impl StructuredError for DlAxiom {
    thin_rust_error::error_visit! {
    SubClassOf { sub,sup } => "owl-axiom-sub-class-of" {"sub" => Record(sub),"sup" => Record(sup)},
    EquivalentClasses { left,right } => "owl-axiom-equivalent-classes" {"left" => Record(left),"right" => Record(right)},
    DisjointClasses { left,right } => "owl-axiom-disjoint-classes" {"left" => Record(left),"right" => Record(right)},
    ClassAssertion { individual,class } => "owl-axiom-class-assertion" {"individual" => Record(individual),"class" => Record(class)},
    ObjectPropertyAssertion { subject,property,object } => "owl-axiom-object-property-assertion" {"subject" => Record(subject),"property" => Record(property),"object" => Record(object)},
    SameIndividual { left,right } => "owl-axiom-same-individual" {"left" => Record(left),"right" => Record(right)},
    DifferentIndividuals { left,right } => "owl-axiom-different-individuals" {"left" => Record(left),"right" => Record(right)},
    SubObjectPropertyOf { sub,sup } => "owl-axiom-sub-object-property-of" {"sub" => Record(sub),"sup" => Record(sup)},
    }
}

impl StructuredError for Verdict {
    thin_rust_error::error_visit! {
    True=>"owl-verdict-true"{},
    False=>"owl-verdict-false"{},
    Unknown=>"owl-verdict-unknown"{},
    }
}

impl StructuredError for DlCompleteness {
    thin_rust_error::error_visit! {
    Decided=>"owl-decided"{},
    DecidedWithinBoundaries=>"owl-decided-within-boundaries"{},
    BudgetExhausted=>"owl-budget-exhausted"{},
    StorageRefused=>"owl-storage-refused"{},
    }
}

/// The proof and its reported answer disagree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnswerDetail(pub(super) Answer);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Answer {
    Subject {
        at: usize,
        stated: Box<ClaimSubject>,
        reported: Box<ClaimSubject>,
    },
    Count {
        stated: usize,
        reported: usize,
    },
    Verdict {
        subject: Box<ClaimSubject>,
        verdict: Verdict,
        claims: usize,
        actual: Option<(Box<ClaimSubject>, Verdict)>,
    },
    Run {
        index: usize,
        stated: ProofAnswer,
        bound: ProofAnswer,
    },
    Absent {
        at: usize,
        run: usize,
    },
    Basis {
        at: usize,
        run: usize,
        expected: ProofAnswer,
        recorded: ProofAnswer,
    },
    Empty {
        at: usize,
    },
    Premises,
}

impl Display for AnswerDetail {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
            Answer::Subject {
                at,
                stated,
                reported,
            } => write!(
                f,
                "the proof establishes {stated:?} where the answer reports {reported:?} (canonical position {at})"
            ),
            Answer::Count { stated, reported } => write!(
                f,
                "the proof establishes {stated} claims and the answer reports {reported}"
            ),
            Answer::Verdict {
                subject, verdict, ..
            } => write!(
                f,
                "the proof's signed judgement does not report {subject:?} as {verdict:?}"
            ),
            Answer::Run {
                index,
                stated,
                bound,
            } => write!(
                f,
                "run {index} states answer {} but its trace is bound to {}",
                stated.as_str(),
                bound.as_str()
            ),
            Answer::Absent { at, run } => write!(f, "claim {at} names run {run}, which is absent"),
            Answer::Basis {
                at,
                run,
                expected,
                recorded,
            } => write!(
                f,
                "claim {at} rests on run {run} answering {}, but that run answered {}",
                expected.as_str(),
                recorded.as_str()
            ),
            Answer::Empty { at } => write!(f, "claim {at} is refuted by no run at all"),
            Answer::Premises => f.write_str(
                "prepared-clash assumptions are not the requested claim's refutation premises",
            ),
        }
    }
}

impl StructuredError for AnswerDetail {
    fn visit<'error>(&'error self, visitor: &mut dyn thin_rust_error::ErrorVisitor<'error>) {
        self.0.visit(visitor);
    }
}

impl StructuredError for Answer {
    thin_rust_error::error_visit! {
    Subject{at,stated,reported}=>"owl-subject-mismatch"{"at"=>Unsigned(*at as u128),"stated"=>Record(stated.as_ref()),"reported"=>Record(reported.as_ref())},
    Count{stated,reported}=>"owl-claim-count"{"stated"=>Unsigned(*stated as u128),"reported"=>Unsigned(*reported as u128)},
    Verdict{subject,verdict,claims,actual}=>"owl-claim-verdict"{
        "subject"=>Record(subject.as_ref()),"verdict"=>Record(verdict),"claims"=>Unsigned(*claims as u128),
        "actual_subject"=>Value(actual.as_ref().map_or(ErrorValue::Absent,|(actual,_)|ErrorValue::Record(actual.as_ref()))),
        "actual_verdict"=>Value(actual.as_ref().map_or(ErrorValue::Absent,|(_,actual)|ErrorValue::Record(actual))),
    },
    Run{index,stated,bound}=>"owl-run-binding"{"index"=>Unsigned(*index as u128),"stated"=>Code(stated.as_str()),"bound"=>Code(bound.as_str())},
    Absent{at,run}=>"owl-missing-run"{"at"=>Unsigned(*at as u128),"run"=>Unsigned(*run as u128)},
    Basis{at,run,expected,recorded}=>"owl-run-basis"{"at"=>Unsigned(*at as u128),"run"=>Unsigned(*run as u128),"expected"=>Code(expected.as_str()),"recorded"=>Code(recorded.as_str())},
    Empty{at}=>"owl-empty-refutation"{"at"=>Unsigned(*at as u128)},
    Premises=>"owl-prepared-clash-premises"{},
    }
}

/// A stopping receipt conflicts with the certificate or the recorded trace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceiptDetail(pub(super) Receipt);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Receipt {
    Missing {
        run: usize,
    },
    Truncated,
    Absent {
        run: usize,
    },
    Decided {
        run: usize,
        answer: ProofAnswer,
    },
    MissingCertificate,
    Obstruction {
        stated: Option<SchemaObstruction>,
        reported: Option<SchemaObstruction>,
    },
    Completeness {
        stated: DlCompleteness,
        reported: DlCompleteness,
    },
    Reading {
        field: &'static str,
        stated: u64,
        reported: u64,
    },
    Cancelled {
        stated: bool,
        reported: bool,
    },
    Boundaries {
        stated: Vec<String>,
        reported: Vec<&'static str>,
    },
    Cost {
        steps: u64,
        work: u64,
        session_steps: u64,
        session_work: u64,
    },
    Trace {
        field: &'static str,
        stated: usize,
        recorded: usize,
    },
}

impl Display for ReceiptDetail {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.0 {
Receipt::Missing{run}=>write!(f,"run {run} did not decide, and the proof carries no stopping receipt"),
Receipt::Truncated=>f.write_str("every run decided, but the recording was truncated, so the trace beside the answer is partial"),
Receipt::Absent{run}=>write!(f,"the receipt names run {run}, which is absent"),
Receipt::Decided{run,answer}=>write!(f,"the receipt names run {run} as the one that stopped, but that run answered {}",answer.as_str()),
Receipt::MissingCertificate=>f.write_str("the proof carries a stopping receipt, and no certificate accompanies it for the receipt to be a receipt of"),
Receipt::Obstruction{..}=>f.write_str("schema-preparation obstruction differs from the original certificate"),
Receipt::Completeness{stated,reported}=>write!(f,"the receipt states the completeness as {stated}, and the certificate reports {reported}"),
Receipt::Reading{field,stated,reported}=>write!(f,"the receipt states the {field} as {stated}, and the certificate reports {reported}"),
Receipt::Cancelled{stated,reported}=>write!(f,"the receipt states the cancellation flag as {stated}, and the certificate reports {reported}"),
Receipt::Boundaries{stated,reported}=>write!(f,"the receipt states the boundary set as {}, and the certificate reports {}",stated.join(","),reported.join(",")),
Receipt::Cost{..}=>f.write_str("the stopped run states a cost larger than the whole service's"),
Receipt::Trace{field,stated,recorded}=>write!(f,"the receipt states {stated} {field}, and the trace carries {recorded}"),
}
    }
}

impl StructuredError for ReceiptDetail {
    fn visit<'error>(&'error self, visitor: &mut dyn thin_rust_error::ErrorVisitor<'error>) {
        self.0.visit(visitor);
    }
}

impl StructuredError for Receipt {
    thin_rust_error::error_visit! {
    Missing{run}=>"owl-receipt-missing"{"run"=>Unsigned(*run as u128)},
    Truncated=>"owl-receipt-truncated"{},
    Absent{run}=>"owl-receipt-absent-run"{"run"=>Unsigned(*run as u128)},
    Decided{run,answer}=>"owl-receipt-decided-run"{"run"=>Unsigned(*run as u128),"answer"=>Code(answer.as_str())},
    MissingCertificate=>"owl-receipt-missing-certificate"{},
    Obstruction{stated,reported}=>"owl-receipt-obstruction"{"stated"=>Value(stated.as_ref().map_or(ErrorValue::Absent,|value|ErrorValue::Record(value))),"reported"=>Value(reported.as_ref().map_or(ErrorValue::Absent,|value|ErrorValue::Record(value)))},
    Completeness{stated,reported}=>"owl-receipt-completeness"{"stated"=>Record(stated),"reported"=>Record(reported)},
    Reading{field,stated,reported}=>"owl-receipt-reading"{"field"=>Code(field),"stated"=>Unsigned(u128::from(*stated)),"reported"=>Unsigned(u128::from(*reported))},
    Cancelled{stated,reported}=>"owl-receipt-cancellation"{"stated"=>Boolean(*stated),"reported"=>Boolean(*reported)},
    Boundaries{stated,reported}=>"owl-receipt-boundaries"{"stated"=>List(stated.iter().map(|value|ErrorValue::Text(value))),"reported"=>List(reported.iter().copied().map(ErrorValue::Code))},
    Cost{steps,work,session_steps,session_work}=>"owl-receipt-cost"{"steps"=>Unsigned(u128::from(*steps)),"work"=>Unsigned(u128::from(*work)),"session_steps"=>Unsigned(u128::from(*session_steps)),"session_work"=>Unsigned(u128::from(*session_work))},
    Trace{field,stated,recorded}=>"owl-receipt-trace"{"field"=>Code(field),"stated"=>Unsigned(*stated as u128),"recorded"=>Unsigned(*recorded as u128)},
    }
}
