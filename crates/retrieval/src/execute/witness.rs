// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use crate::{ProtocolError, Term};
use purrdf_sparql_eval::{
    PfAttestation, RelationWitness, ServiceLevel, SharedWorkspace, WorkspaceCapability,
};

/// Evidence that a read disagrees with its declaration or its original receipt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WitnessError(Problem);

#[derive(Debug, Clone, PartialEq, Eq)]
enum Problem {
    Relations(RelationWitness),
    Generations(RelationWitness, usize),
    Incompleteness(RelationWitness, usize),
    Governor(purrdf_core::TrippedGovernor),
    Changed(SharedWorkspace<Change>),
    Evidence(String),
}

#[derive(Debug, PartialEq, Eq)]
struct Change {
    announced: PfAttestation,
    actual: PfAttestation,
    candidate: Option<Term>,
}

impl WitnessError {
    pub(super) const fn governor(tripped: purrdf_core::TrippedGovernor) -> Self {
        Self(Problem::Governor(tripped))
    }
    pub(super) const fn evidence(message: String) -> Self {
        Self(Problem::Evidence(message))
    }

    pub(crate) fn changed(
        announced: &PfAttestation,
        actual: &PfAttestation,
        candidate: Option<&Term>,
        workspace: &WorkspaceCapability,
    ) -> Result<Self, ProtocolError> {
        let change = Change {
            announced: announced.clone(),
            actual: actual.clone(),
            candidate: candidate
                .map(|term| term.clone_admitted(workspace))
                .transpose()
                .map_err(ProtocolError::NativeFailure)?,
        };
        SharedWorkspace::new_admitted(change, workspace)
            .map(|change| Self(Problem::Changed(change)))
            .map_err(ProtocolError::NativeFailure)
    }
}

impl purrdf_hash::error::StructuredError for WitnessError {
    fn visit<'e>(&'e self, visitor: &mut dyn purrdf_hash::error::ErrorVisitor<'e>) {
        use purrdf_hash::error::ErrorValue;
        match &self.0 {
            Problem::Relations(witness) => {
                visitor.variant("retrieval-witness-relations");
                visitor.value(Some("count"), ErrorValue::Unsigned(witness.len() as u128));
                visitor.begin_list(Some("relations"), witness.len());
                for (name, _) in witness.iter() {
                    visitor.value(None, ErrorValue::Iri(name));
                }
                visitor.end_list();
            }
            Problem::Generations(witness, count) | Problem::Incompleteness(witness, count) => {
                visitor.variant(if matches!(self.0, Problem::Generations(..)) {
                    "retrieval-witness-generations"
                } else {
                    "retrieval-witness-incompleteness"
                });
                visitor.value(Some("count"), ErrorValue::Unsigned(*count as u128));
                for (name, attested) in witness.iter() {
                    visitor.value(Some("relation"), ErrorValue::Iri(name));
                    let generations = attested
                        .generations
                        .iter()
                        .map(|generation| ErrorValue::Record(generation));
                    purrdf_hash::error::visit_list(visitor, Some("generations"), generations);
                    let reasons = attested
                        .incompleteness
                        .iter()
                        .map(|reason| ErrorValue::Message(reason.as_str()));
                    purrdf_hash::error::visit_list(visitor, Some("incompleteness"), reasons);
                }
            }
            Problem::Governor(tripped) => {
                visitor.variant("retrieval-witness-governor");
                visitor.value(Some("tripped"), ErrorValue::Record(tripped));
            }
            Problem::Changed(change) => {
                visitor.variant("retrieval-witness-changed");
                visitor.value(Some("announced"), ErrorValue::Record(&change.announced));
                visitor.value(Some("actual"), ErrorValue::Record(&change.actual));
                visitor.value(
                    Some("candidate"),
                    change
                        .candidate
                        .as_ref()
                        .map_or(ErrorValue::Absent, |term| ErrorValue::Record(term)),
                );
            }
            Problem::Evidence(message) => {
                visitor.variant("retrieval-witness-evidence");
                visitor.value(Some("message"), ErrorValue::Message(message));
            }
        }
    }
}
impl std::error::Error for WitnessError {}

impl std::fmt::Display for WitnessError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.0 {
            Problem::Relations(witness) if witness.is_empty()=>f.write_str("0 relations attested, but a compiled unit calls exactly one registered relation, so its run must attest exactly 1"),
            Problem::Relations(witness)=>write!(f,"{} relations attested, but a compiled unit binds exactly 1 producer",witness.len()),
            Problem::Generations(witness,count) | Problem::Incompleteness(witness,count)=>{
                // Both variants retain the sole entry that failed its cardinality check.
                let (relation,_)=witness.iter().next().expect("sole relation retained");
                if matches!(self.0,Problem::Incompleteness(..)){
                    write!(f,"relation {relation} attested {count} distinct incompleteness reasons, but one invocation can give at most 1")
                }else if *count==0 {
                    write!(f,"relation {relation} attested 0 index generations, but every recorded invocation contributes exactly 1, even when it declares nothing")
                }else{
                    write!(f,"relation {relation} attested {count} distinct index generations, but one invocation pins exactly 1: the index moved under the query")
                }
            }
            Problem::Governor(tripped)=>write!(f,"the run declined every ceiling, yet {tripped} stopped it"),
            Problem::Changed(change)=>if let Some(candidate)=&change.candidate{
                write!(f,"the read pinned {:?}, the lookup of {candidate} was answered under {:?}",change.announced,change.actual)
            }else{
                write!(f,"announced {:?} before the first row, settled {:?} when the read stopped",change.announced,change.actual)
            },
            Problem::Evidence(message)=>f.write_str(message),
        }
    }
}

pub(super) fn read_attestation(
    witness: &RelationWitness,
    empty_answer: bool,
) -> Result<PfAttestation, WitnessError> {
    if empty_answer && witness.is_empty() {
        return Ok(PfAttestation::UNDECLARED);
    }
    sole_attestation(witness)
}

/// Each compiled unit binds one producer and pins one generation. Chunking may
/// change invocation counts without changing the attestation.
pub(super) fn sole_attestation(witness: &RelationWitness) -> Result<PfAttestation, WitnessError> {
    let mut entries = witness.iter();
    let (Some((_, attested)), None) = (entries.next(), entries.next()) else {
        return Err(WitnessError(Problem::Relations(witness.clone())));
    };
    let mut generations = attested.generations.iter();
    let (Some(generation), None) = (generations.next(), generations.next()) else {
        return Err(WitnessError(Problem::Generations(
            witness.clone(),
            attested.generations.len(),
        )));
    };
    if attested.incompleteness.len() > 1 {
        return Err(WitnessError(Problem::Incompleteness(
            witness.clone(),
            attested.incompleteness.len(),
        )));
    }
    let service = attested
        .incompleteness
        .first()
        .map_or(ServiceLevel::Undeclared, |reason| {
            ServiceLevel::Incomplete {
                reason: reason.clone(),
            }
        });
    Ok(PfAttestation {
        generation: generation.clone(),
        service,
    })
}
