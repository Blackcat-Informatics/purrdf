// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
//! SPARQL-RL §§6.4–6.5 group evaluation. Each invocation starts with the bound keys
//! of one outer solution. The inner sequence retains multiplicity until aggregation.

use super::{
    Arity, Engine, FastMap, FastSet, GuardCall, LoweredPosition, LoweredTriple, NamedNode, Row,
    RuleShape, RuleStore, Term, TermInterner, match_positions,
};
use crate::srl::{
    ir::Aggregate,
    lower::{Grouping, SequencePlan, Step, variable},
};
use crate::term::Literal;
use purrdf_datalog::id::RowId;
use purrdf_datalog::{
    cursor::LendingIterator,
    guard::{CallbackError, GuardRows},
    store::Bound,
};
use purrdf_lex::allocation::{Memory, Resident, StorageError};

struct Solution<'a> {
    row: Row<'a>,
    premises: Option<Vec<RowId>>,
}

fn count_distinct<T: Eq + std::hash::Hash>(
    values: impl Iterator<Item = Result<T, CallbackError>>,
) -> Result<usize, CallbackError> {
    let mut seen = FastSet::default();
    for value in values {
        let value = value?;
        if !seen.contains(&value) {
            seen.try_reserve(1)
                .map_err(|_| StorageError::AllocationFailed)?;
            seen.insert(value);
        }
    }
    Ok(seen.len())
}

fn binding<'a>(row: &'a Row<'_>, name: &str) -> Result<&'a Term, CallbackError> {
    row.get(name)
        .ok_or_else(|| format!("unbound group variable {name}").into())
}

impl<const N: usize> Engine<'_, '_, N>
where
    Arity<N>: RuleShape<N>,
{
    pub(super) fn sequence(
        &self,
        plan: &SequencePlan,
        call: &GuardCall<'_, TermInterner, N>,
        inputs: &[&str],
        charge: &mut dyn FnMut() -> bool,
        mut premises: Option<&mut Vec<Vec<RowId>>>,
    ) -> Result<GuardRows, CallbackError> {
        let mut seed = Row::default();
        for (name, value) in call.guard.inputs().iter().zip(inputs) {
            seed.insert(name, self.codec.try_term(value)?)?;
        }
        let mut rows = Vec::new();
        Resident::push(
            &mut rows,
            Solution {
                row: seed,
                premises: premises.is_some().then(Vec::new),
            },
        )?;
        for step in &plan.steps {
            let mut next = Vec::new();
            for mut solution in rows {
                match step {
                    Step::Pattern(pattern) => {
                        if !self
                            .probe(call.model, plan.base, pattern, &solution, &mut next, charge)?
                        {
                            return Ok(Vec::new());
                        }
                    }
                    Step::Expression {
                        query,
                        parameters,
                        inputs,
                        target,
                    } => {
                        if !charge() {
                            return Ok(Vec::new());
                        }
                        let args = Memory::new(&mut Resident).try_map(
                            parameters.iter().zip(inputs),
                            |(name, input), memory| {
                                Ok::<_, CallbackError>((
                                    memory.string(name)?,
                                    binding(&solution.row, input)?.try_clone()?,
                                ))
                            },
                        )?;
                        let dataset = self.empty.sparql_view();
                        if let Some(name) = target {
                            let prefix = format!("{}a{}_", self.mint_prefix, self.mint());
                            let Some(value) =
                                self.callback(crate::sparql::eval_scalar_query_view_minting(
                                    dataset, query, &args, &prefix,
                                ))?
                            else {
                                continue;
                            };
                            solution.row.insert(name, value)?;
                        } else if !matches!(self.callback(crate::sparql::eval_scalar_query_view(dataset, query, &args))?,
                            Some(Term::Literal(l)) if l.value() == "true")
                        {
                            continue;
                        }
                        Resident::push(&mut next, solution)?;
                    }
                }
            }
            rows = next;
        }
        if let Some(group) = &plan.group {
            rows = self.group(group, rows)?;
        }
        Memory::new(&mut Resident).try_map(rows, |solution, memory| {
            if let (Some(output), Some(ids)) = (&mut premises, solution.premises) {
                Resident::push(output, ids)?;
            }
            memory.try_map(call.guard.outputs(), |name, _| {
                Ok(self.codec.surface(binding(&solution.row, name)?).into())
            })
        })
    }

    fn probe<'n>(
        &self,
        model: &RuleStore<N>,
        base: bool,
        pattern: &'n LoweredTriple,
        solution: &Solution<'n>,
        next: &mut Vec<Solution<'n>>,
        charge: &mut dyn FnMut() -> bool,
    ) -> Result<bool, CallbackError> {
        let mut positions = [None; N];
        // The quad carrier can also hold an immutable mirror of the input.
        // Restrict the partition before opening a cursor so it is never scanned.
        if let Some(graph) = positions.get_mut(3) {
            let Some(id) = model.term_id(RuleStore::<4>::DEFAULT_GRAPH) else {
                return Ok(true);
            };
            *graph = Some(id);
        }
        for (slot, position) in positions.iter_mut().zip(&pattern.0) {
            let value = match position {
                LoweredPosition::Constant(term) => Some(term),
                LoweredPosition::Variable(name) => solution.row.get(name.as_str()),
                LoweredPosition::Triple(_) => None,
            };
            if let Some(value) = value {
                let Some(id) = model.term_id(&value.to_string()) else {
                    return Ok(true);
                };
                *slot = Some(id);
            }
        }
        let bound = match (positions[0], positions[2]) {
            (Some(s), Some(o)) => Bound::Both(s, o),
            (Some(s), None) => Bound::Subject(s),
            (None, Some(o)) => Bound::Object(o),
            _ => Bound::Any,
        };
        for partition in model.partitions_for(positions) {
            let mut cursor = partition.select(bound);
            while let Some((s, o, id)) = cursor.next() {
                let ids = partition.row(s, o);
                if !charge() {
                    return Ok(false);
                }
                let [s, p, o] = [ids[0], ids[1], ids[2]]
                    .map(|id| self.codec.try_term(model.interner().resolve(id)));
                let parts = [s?, p?, o?];
                if base && !self.originals.contains(&parts) {
                    continue;
                }
                let mut candidate = solution.row.try_clone()?;
                if match_positions(pattern, parts, &mut candidate)? {
                    let premises = if let Some(previous) = &solution.premises {
                        let mut ids = Vec::new();
                        for &source in previous {
                            Resident::push(&mut ids, source)?;
                        }
                        Resident::push(&mut ids, id)?;
                        Some(ids)
                    } else {
                        None
                    };
                    Resident::push(
                        next,
                        Solution {
                            row: candidate,
                            premises,
                        },
                    )?;
                }
            }
        }
        Ok(true)
    }

    fn group<'n>(
        &self,
        group: &'n Grouping,
        rows: Vec<Solution<'n>>,
    ) -> Result<Vec<Solution<'n>>, CallbackError> {
        let mut buckets = Vec::new();
        if group.keys.is_empty() {
            Resident::push(&mut buckets, (Row::default(), rows))?;
        } else {
            let mut indices = FastMap::default();
            for row in rows {
                let mut key = Row::default();
                for name in &group.keys {
                    key.insert(name, binding(&row.row, name)?.try_clone()?)?;
                }
                let index = if let Some(index) = indices.get(&key) {
                    *index
                } else {
                    let index = buckets.len();
                    indices
                        .try_reserve(1)
                        .map_err(|_| StorageError::AllocationFailed)?;
                    indices.insert(key.try_clone()?, index);
                    Resident::push(&mut buckets, (key, Vec::new()))?;
                    index
                };
                Resident::push(&mut buckets[index].1, row)?;
            }
        }
        let mut output = Vec::new();
        'bucket: for (mut key, rows) in buckets {
            for (name, aggregate) in &group.assignments {
                let Some(value) = self.aggregate(aggregate, &rows)? else {
                    continue 'bucket;
                };
                key.insert(name, value)?;
            }
            let mut premises = Vec::new();
            // Keep the authored pattern order across all solutions in the bucket.
            if let Some(ids) = rows.first().and_then(|s| s.premises.as_ref()) {
                for index in 0..ids.len() {
                    for row in &rows {
                        if let Some(ids) = &row.premises {
                            Resident::push(&mut premises, ids[index])?;
                        }
                    }
                }
            }
            Resident::push(
                &mut output,
                Solution {
                    row: key,
                    premises: Some(premises),
                },
            )?;
        }
        Ok(output)
    }

    fn aggregate(
        &self,
        aggregate: &Aggregate,
        rows: &[Solution<'_>],
    ) -> Result<Option<Term>, CallbackError> {
        if let Aggregate::Count {
            distinct,
            variable: operand,
        } = aggregate
        {
            let count = if !distinct {
                rows.len()
            } else if let Some(name) = operand {
                let name = variable(name);
                count_distinct(rows.iter().map(|solution| binding(&solution.row, &name)))?
            } else {
                count_distinct(rows.iter().map(|solution| Ok(&solution.row)))?
            };
            return Ok(Some(Term::Literal(Literal::new_typed_literal(
                count.to_string(),
                NamedNode::from(crate::model::xsd::INTEGER),
            ))));
        }
        let (function, name) = match aggregate {
            Aggregate::Min(name) => ("MIN", name),
            Aggregate::Max(name) => ("MAX", name),
            Aggregate::Sum(name) => ("SUM", name),
            Aggregate::Count { .. } => unreachable!("count returns above"),
        };
        let name = variable(name);
        let values = Memory::new(&mut Resident).try_map(rows, |solution, _| {
            Ok::<_, CallbackError>(binding(&solution.row, &name)?.try_clone()?)
        })?;
        self.callback(crate::sparql::eval_aggregate_view(
            self.empty.sparql_view(),
            function,
            &values,
        ))
    }
}
