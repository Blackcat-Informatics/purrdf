// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Whole-factor execution: preconditions, mode discovery and authored head products.

use super::{FactorRelations, Product, Projection, filters, product, project_in, relations};
use crate::dictionary::{TermDictionary, TermIdentity};
use crate::id::TermId;
use crate::seminaive::{
    ArgShape, Delta, EvalError, JoinSnapshot, RoundBuffer, RoundSnapshot, RuleEntry, StepGovernor,
    delta_can_match, evidence::RuleEvidence,
};
use crate::store::{Arity, StoreShape};
use purrdf_core::evidence::EvidenceId;

#[derive(Debug)]
struct Products<I: TermIdentity, const N: usize>
where
    Arity<N>: StoreShape<N>,
{
    relations: FactorRelations<I, N>,
    sources: Vec<crate::seminaive::SourceRow<I, N>>,
    head: usize,
    projections: Option<Vec<Projection>>,
    anchor: usize,
    active: Option<product::Frame>,
}

#[derive(Debug)]
enum Phase<I: TermIdentity, const N: usize>
where
    Arity<N>: StoreShape<N>,
{
    Eligibility,
    Ground(Box<filters::Ground<I, N>>),
    Relations {
        frame: Box<relations::Frame<I, N>>,
        ground: Option<EvidenceId>,
    },
    Products(Products<I, N>),
    Complete,
}

/// The original factor rule and every pending winner, with no relation self-borrow.
/// The enclosing execution retains the unchanged program and evidence workspace.
#[derive(Debug)]
pub(in crate::seminaive) struct Frame<'r, I: TermIdentity = TermId, const N: usize = 4>
where
    Arity<N>: StoreShape<N>,
{
    phase: Phase<I, N>,
    buffer: RoundBuffer<'r, I, N>,
}

impl<'r, I: TermIdentity, const N: usize> Frame<'r, I, N>
where
    Arity<N>: StoreShape<N>,
{
    #[cfg(test)]
    pub(in crate::seminaive) fn new() -> Self {
        Self::with_buffer(RoundBuffer::new())
    }

    pub(in crate::seminaive) fn with_buffer(buffer: RoundBuffer<'r, I, N>) -> Self {
        Self {
            phase: Phase::Eligibility,
            buffer,
        }
    }

    pub(in crate::seminaive) fn is_complete(&self) -> bool {
        matches!(self.phase, Phase::Complete)
    }

    /// Pending output stays internal; the round owner decides publication and refusal.
    pub(in crate::seminaive) fn into_buffer(self) -> RoundBuffer<'r, I, N> {
        self.buffer
    }

    /// Advance the original phase, head and anchor before considering any later work.
    #[cfg(test)]
    pub(in crate::seminaive) fn advance<D: TermDictionary<Id = I>>(
        &mut self,
        entry: RuleEntry<'r, N>,
        snapshot: RoundSnapshot<'_, D, N>,
        governor: &mut StepGovernor<'_>,
        evidence: &mut Option<&mut dyn RuleEvidence<D, N>>,
    ) -> Result<(), EvalError<D::Error>> {
        self.advance_in(
            entry,
            snapshot,
            governor,
            evidence,
            &mut crate::allocation::JoinMemory::Resident,
        )
    }

    pub(in crate::seminaive) fn advance_in<D: TermDictionary<Id = I>>(
        &mut self,
        entry: RuleEntry<'r, N>,
        snapshot: RoundSnapshot<'_, D, N>,
        governor: &mut StepGovernor<'_>,
        evidence: &mut Option<&mut dyn RuleEvidence<D, N>>,
        storage: &mut crate::allocation::JoinMemory<'_, '_>,
    ) -> Result<(), EvalError<D::Error>> {
        snapshot
            .rel
            .interner()
            .check_read()
            .map_err(EvalError::Source)?;
        let join = JoinSnapshot {
            seed: snapshot.probe.map(|probe| &probe.seed),
            rel: snapshot.rel,
            delta: entry.delta,
            indexes: snapshot
                .delta_indexes
                .expect("the original round retains its delta indexes"),
        };
        while !governor.spent() {
            match &mut self.phase {
                Phase::Complete => break,
                Phase::Eligibility => {
                    let mut can_match = false;
                    for operator in entry.plan.operators() {
                        if delta_can_match(operator, join).map_err(EvalError::Source)? {
                            can_match = true;
                            break;
                        }
                    }
                    self.phase = if can_match {
                        Phase::Ground(storage.boxed(filters::Ground::new(
                            entry,
                            evidence.is_some(),
                            snapshot.probe.map(|probe| &probe.seed),
                            matches!(storage, crate::allocation::JoinMemory::Original(_)),
                        ))?)
                    } else {
                        Phase::Complete
                    };
                }
                Phase::Ground(frame) => {
                    frame.advance(entry, snapshot.rel, governor, evidence)?;
                    let Some((blocked, ground)) = frame.outcome() else {
                        break;
                    };
                    let Phase::Ground(frame) = std::mem::replace(&mut self.phase, Phase::Complete)
                    else {
                        unreachable!("the ground selection just completed")
                    };
                    storage.release_box(frame)?;
                    if !blocked {
                        let frame = relations::Frame::new_in(
                            entry.runtime.factors.len(),
                            entry.delta == Delta::all(snapshot.rel.row_slots()),
                            storage,
                        )?;
                        self.phase = Phase::Relations {
                            frame: storage.boxed(frame)?,
                            ground,
                        };
                    }
                }
                Phase::Relations { frame, .. } => {
                    frame.advance_in(entry, join, governor, evidence, storage)?;
                    if !frame.is_complete() {
                        break;
                    }
                    let Phase::Relations { mut frame, ground } =
                        std::mem::replace(&mut self.phase, Phase::Complete)
                    else {
                        unreachable!("the original mode discovery just completed")
                    };
                    let mut relations = frame.take_output();
                    storage.release_box(frame)?;
                    if relations.is_empty() {
                        storage.release(relations)?;
                        continue;
                    }
                    // Carry the round-wide signed premise once, through the same first
                    // factor witnesses used by the original product evidence law.
                    if let (Some(id), Some(owner)) = (ground, evidence.as_deref_mut()) {
                        for solution in &mut relations[0] {
                            solution.retain_negative(id, owner)?;
                        }
                    }
                    self.phase = Phase::Products(Products {
                        relations,
                        sources: Vec::new(),
                        head: 0,
                        projections: None,
                        anchor: 0,
                        active: None,
                    });
                }
                Phase::Products(state) => {
                    let Some(head) = entry.runtime.head.get(state.head) else {
                        let relations = std::mem::take(&mut state.relations);
                        let sources = std::mem::take(&mut state.sources);
                        self.phase = Phase::Complete;
                        storage.release(sources)?;
                        relations::release_relations(relations, storage)?;
                        continue;
                    };
                    if snapshot
                        .probe
                        .and_then(|probe| probe.target)
                        .is_some_and(|(head, _)| head != state.head)
                    {
                        state.head += 1;
                        continue;
                    }
                    if state.projections.is_none() {
                        let mut projections = Vec::new();
                        storage.reserve(&mut projections, state.relations.len())?;
                        for (factor, matches) in entry.runtime.factors.iter().zip(&state.relations)
                        {
                            let mut slots = [0; N];
                            let mut width = 0;
                            for argument in head {
                                if let ArgShape::Slot(slot) = argument
                                    && factor.has_slot(*slot)
                                    && !slots[..width].contains(slot)
                                {
                                    slots[width] = *slot;
                                    width += 1;
                                }
                            }
                            let slots = &mut slots[..width];
                            slots.sort_unstable();
                            projections.push(
                                project_in(
                                    matches,
                                    slots,
                                    snapshot,
                                    entry.delta,
                                    evidence.is_some(),
                                    storage,
                                )
                                .map_err(EvalError::from_dictionary)?,
                            );
                        }
                        state.projections = Some(projections);
                    }
                    let projections = state
                        .projections
                        .as_ref()
                        .expect("the authored head projection is retained");
                    if state.anchor == projections.len() {
                        let finished = state
                            .projections
                            .take()
                            .expect("the head projections just completed");
                        let bytes = finished.capacity() * size_of::<Projection>();
                        for projection in finished {
                            projection.release_in(storage)?;
                        }
                        storage.release_bytes(bytes)?;
                        state.head += 1;
                        state.anchor = 0;
                        continue;
                    }
                    let product = Product::new(
                        entry,
                        snapshot,
                        &state.relations,
                        projections,
                        state.head,
                        state.anchor,
                    );
                    if state.active.is_none() {
                        state.active = Some(product::Frame::new_in(&product.tables, storage)?);
                    }
                    let active = state
                        .active
                        .as_mut()
                        .expect("the anchor coordinates are retained");
                    active.advance_in(
                        &product,
                        &mut self.buffer,
                        governor,
                        evidence,
                        storage,
                        &mut state.sources,
                    )?;
                    if !active.is_complete() {
                        break;
                    }
                    state
                        .active
                        .take()
                        .expect("the anchor just completed")
                        .release_in(storage)?;
                    state.anchor += 1;
                }
            }
        }
        snapshot
            .rel
            .interner()
            .check_read()
            .map_err(EvalError::Source)
    }
}
