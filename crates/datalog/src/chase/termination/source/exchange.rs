// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Exact exchangeable fibers of independent immutable selectors.

use super::support::ContentIndex;
use super::{Arity, ClauseAtom, DlClause, Meter, RelationStore, StoreShape, TermId, TermInterner};
use crate::chase::termination::{
    TerminationError,
    joint::source::{SeedObjectOrders, scan_seed},
};
use purrdf_hash::fixed::FixedState;
use purrdf_lex::allocation::{Admission, Memory, StorageError};
use purrdf_lex::walk::try_sort_unstable_by;
use std::hash::{BuildHasher, Hasher};
use std::ops::Range;

pub(super) struct Factor<'p> {
    pub(super) atom: usize,
    pivot: &'p str,
    support: Support<'p>,
}

enum Support<'p> {
    Unary(Vec<TermId>),
    Binary {
        secondary: &'p str,
        members: Vec<(TermId, usize)>,
        classes: Vec<Range<usize>>,
        terms: Vec<TermId>,
    },
}

impl Factor<'_> {
    pub(super) fn visit<A: Admission + ?Sized>(
        &self,
        memory: &mut Memory<'_, A>,
        meter: &mut Meter<'_>,
        mut emit: impl FnMut(
            &[(&str, TermId)],
            &mut Memory<'_, A>,
            &mut Meter<'_>,
        ) -> Result<(), TerminationError>,
    ) -> Result<(), TerminationError> {
        match &self.support {
            Support::Unary(members) => {
                for &member in members {
                    meter.charge(1)?;
                    emit(&[(self.pivot, member)], memory, meter)?;
                }
            }
            Support::Binary {
                secondary,
                members,
                classes,
                terms,
            } => {
                for &(member, class) in members {
                    for &value in &terms[classes[class].clone()] {
                        meter.charge(2)?;
                        emit(&[(self.pivot, member), (secondary, value)], memory, meter)?;
                    }
                }
            }
        }
        Ok(())
    }

    pub(super) fn release<A: Admission + ?Sized>(
        self,
        memory: &mut Memory<'_, A>,
    ) -> Result<(), StorageError> {
        match self.support {
            Support::Unary(members) => memory.release_vec(members),
            Support::Binary {
                members,
                classes,
                terms,
                ..
            } => {
                memory.release_vec(members)?;
                memory.release_vec(classes)?;
                memory.release_vec(terms)
            }
        }
    }
}

/// Select the first exported pivot in a fixed predicate/graph selector.
/// The pivot and its optional opposite variable must be absent from every
/// other immutable atom. Substitution of an exact member changes only this
/// selector's private bindings, so the remaining positive join is shared.
/// Variables from other selectors may still take any of the same RDF values.
pub(super) fn factor<'p, const N: usize, A: Admission + ?Sized>(
    rule: &'p DlClause<N>,
    immutable: &[bool],
    input: &RelationStore<TermInterner, N>,
    memory: &mut Memory<'_, A>,
    meter: &mut Meter<'_>,
    orders: &mut SeedObjectOrders,
) -> Result<Option<Factor<'p>>, TerminationError>
where
    Arity<N>: StoreShape<N>,
{
    let mut first = None;
    'selectors: for (index, (atom, &selected)) in rule.body().iter().zip(immutable).enumerate() {
        meter.charge(1)?;
        if !selected {
            continue;
        }
        for (slot, term) in atom.terms().iter().enumerate() {
            meter.charge(1)?;
            if let Some(variable) = term.variable()
                && super::exported(rule, immutable, variable, meter)?
            {
                first = Some((index, slot, variable));
                break 'selectors;
            }
        }
    }
    let Some((index, slot, variable)) = first else {
        return Ok(None);
    };
    let atom = &rule.body()[index];
    if !matches!(slot, 0 | 2)
        || atom
            .terms()
            .iter()
            .enumerate()
            .any(|(position, term)| !matches!(position, 0 | 2) && term.is_var())
    {
        return Ok(None);
    }
    let opposite = 2 - slot;
    let secondary = atom.terms()[opposite]
        .variable()
        .filter(|&name| name != variable);
    for (other, (atom, &selected)) in rule.body().iter().zip(immutable).enumerate() {
        meter.charge(1)?;
        if selected
            && other != index
            && (mentions(atom, variable) || secondary.is_some_and(|name| mentions(atom, name)))
        {
            return Ok(None);
        }
    }
    if let Some(secondary) = secondary
        && super::exported(rule, immutable, secondary, meter)?
    {
        // Both variables were first encountered in this atom, in slot order.
        let support = paired(
            input,
            atom,
            (slot, opposite),
            secondary,
            memory,
            meter,
            orders,
        )?;
        return Ok(Some(Factor {
            atom: index,
            pivot: variable,
            support,
        }));
    }

    let mut members = Vec::new();
    scan_seed(input, atom, memory, meter, orders, |row, memory, _| {
        memory.push(&mut members, row[slot])?;
        Ok(false)
    })?;
    // Preserve canonical projected order and collapse multiplicity caused by
    // a private, unexported variable on the opposite side of the selector.
    try_sort_unstable_by(&mut members, |a, b| {
        meter.charge(1)?;
        Ok::<_, TerminationError>(a.cmp(b))
    })?;
    meter.charge(members.len())?;
    members.dedup();
    if members.len() < 2 {
        memory.release_vec(members)?;
        return Ok(None);
    }
    Ok(Some(Factor {
        atom: index,
        pivot: variable,
        support: Support::Unary(members),
    }))
}

fn mentions<const N: usize>(atom: &ClauseAtom<N>, variable: &str) -> bool {
    atom.terms()
        .iter()
        .any(|term| term.variable() == Some(variable))
}

/// Each pivot keeps a reference to the class of its exact opposite-column
/// fiber, retaining every original equality and cross-column correlation.
fn paired<'p, const N: usize, A: Admission + ?Sized>(
    input: &RelationStore<TermInterner, N>,
    atom: &ClauseAtom<N>,
    (pivot, opposite): (usize, usize),
    secondary: &'p str,
    memory: &mut Memory<'_, A>,
    meter: &mut Meter<'_>,
    orders: &mut SeedObjectOrders,
) -> Result<Support<'p>, TerminationError>
where
    Arity<N>: StoreShape<N>,
{
    let mut pairs = Vec::new();
    scan_seed(input, atom, memory, meter, orders, |row, memory, _| {
        memory.push(&mut pairs, (row[pivot], row[opposite]))?;
        Ok(false)
    })?;
    try_sort_unstable_by(&mut pairs, |a, b| {
        meter.charge(1)?;
        Ok::<_, TerminationError>(a.cmp(b))
    })?;
    let mut classes: Vec<Range<usize>> = Vec::new();
    let mut terms = Vec::new();
    let mut members = Vec::new();
    let mut index = ContentIndex::default();
    for fiber in pairs.chunk_by(|a, b| a.0 == b.0) {
        let mut hash = FixedState::new().build_hasher();
        meter.charge(fiber.len())?;
        hash.write_usize(fiber.len());
        for &(_, value) in fiber {
            hash.write_u64(value.index());
        }
        let hash = hash.finish();
        let class = if let Some(class) = index.find(hash, meter, |class, meter| {
            let stored = &terms[classes[class].clone()];
            meter.charge(fiber.len())?;
            Ok(stored
                .iter()
                .copied()
                .eq(fiber.iter().map(|&(_, value)| value)))
        })? {
            class
        } else {
            let class = classes.len();
            let start = terms.len();
            for &(_, value) in fiber {
                memory.push(&mut terms, value)?;
            }
            memory.push(&mut classes, start..terms.len())?;
            index.insert(hash, class, memory, meter)?;
            class
        };
        memory.push(&mut members, (fiber[0].0, class))?;
    }
    index.release(memory)?;
    memory.release_vec(pairs)?;
    Ok(Support::Binary {
        secondary,
        members,
        classes,
        terms,
    })
}
