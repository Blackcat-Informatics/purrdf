// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Exact frozen implications used to remove restricted dependency edges.

use core::cmp::Ordering;

use purrdf_lex::allocation::{Admission, Memory, Shared, StorageError};
use purrdf_lex::walk::try_sort_unstable_by;

use super::{
    Meter, SourcePosition, TerminationError,
    joint::{Constant, compare_name, constants, locate},
    same_name,
};
use crate::clause::{ClauseAtom, ClauseTerm, DlClause};
use crate::dictionary::{
    DictionaryError, DictionaryTerm, TermDictionary, compare_identity_terms, try_map_row,
};
use crate::seminaive::{
    EvalError, FrozenDecision, FrozenHead, FrozenProgram, FrozenReaders, frozen_closure_in,
};
use crate::store::{Arity, MetadataPreparation, RelationStore, StoreShape};

/// Why the frozen-implication dictionary refused a term.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum FrozenError {
    /// The implication refers to a term outside its constant domain.
    ForeignTerm,
    /// A frozen identity was asked for a lexical form, which it does not have.
    LexicalAccess,
}

impl core::fmt::Display for FrozenError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            Self::ForeignTerm => "the frozen implication refers to a term outside its domain",
            Self::LexicalAccess => "frozen identities have no lexical representation",
        })
    }
}

impl std::error::Error for FrozenError {}

type Constants<'p> = Shared<Vec<Constant<'p>>>;

struct Implication<'p, const N: usize>
where
    Arity<N>: StoreShape<N>,
{
    program: FrozenProgram<'p, N>,
    readers: FrozenReaders<u64>,
}

struct Domain<'p> {
    constants: Constants<'p>,
    end: u64,
}

impl Domain<'_> {
    fn identity(&self, term: DictionaryTerm<'_, u64>) -> Result<u64, FrozenError> {
        match term {
            DictionaryTerm::Id(id) if id < self.end => Ok(id),
            DictionaryTerm::Id(_) => Err(FrozenError::ForeignTerm),
            DictionaryTerm::Surface(surface) => {
                self.lookup_term(surface)?.ok_or(FrozenError::ForeignTerm)
            }
        }
    }
}

impl TermDictionary for Domain<'_> {
    type Id = u64;
    type Error = FrozenError;
    type Lexical<'a>
        = &'a str
    where
        Self: 'a;

    fn lookup_term(&self, surface: &str) -> Result<Option<u64>, FrozenError> {
        Ok(self
            .constants
            .binary_search(&Constant::surface(surface))
            .ok()
            .map(|index| index as u64))
    }

    fn resolve_term(&self, _: u64) -> Result<&str, FrozenError> {
        Err(FrozenError::LexicalAccess)
    }

    fn compare_terms(
        &self,
        left: DictionaryTerm<'_, u64>,
        right: DictionaryTerm<'_, u64>,
    ) -> Result<Ordering, FrozenError> {
        compare_identity_terms(left, right, |term| self.identity(term))
    }

    fn with_interned<T, const N: usize>(
        &mut self,
        terms: [DictionaryTerm<'_, u64>; N],
        validate: impl FnOnce(&Self, [u64; N]) -> Result<T, DictionaryError<FrozenError>>,
    ) -> Result<T, DictionaryError<FrozenError>> {
        let ids =
            try_map_row(terms, |term| self.identity(term)).map_err(DictionaryError::Source)?;
        validate(self, ids)
    }

    fn check_read(&self) -> Result<(), FrozenError> {
        Ok(())
    }
    fn term_count(&self) -> u64 {
        self.end
    }
    fn resident_bytes(&self) -> usize {
        0
    }
}

pub(super) struct Blocker<'p, const N: usize>
where
    Arity<N>: StoreShape<N>,
{
    program: &'p [DlClause<N>],
    compiled: Option<(Implication<'p, N>, Constants<'p>, usize)>,
    last_origin: Option<SourcePosition>,
    producer: Option<ClosedProducer<'p, N>>,
}

/// One exact Datalog model of just the producer's body and head, without
/// assumptions from any consumer. This is an under-approximation of every
/// frozen implication fed by that origin.
struct ClosedProducer<'p, const N: usize>
where
    Arity<N>: StoreShape<N>,
{
    facts: RelationStore<Domain<'p>, N>,
    id: u64,
    bytes: usize,
    extended: Option<ClosedPremise<'p, N>>,
}

struct ClosedPremise<'p, const N: usize>
where
    Arity<N>: StoreShape<N>,
{
    residual: Vec<[u64; N]>,
    facts: RelationStore<Domain<'p>, N>,
    bytes: usize,
}

impl<'p, const N: usize> ClosedProducer<'p, N>
where
    Arity<N>: StoreShape<N>,
{
    /// Residual premises are exact facts absent from the producer closure.
    /// Adding just these facts gives the same positive closure as adding the
    /// whole consumer body. Equal residuals relative to this fixed producer
    /// therefore share the actual frozen implication, even after a cache miss.
    fn extend<A: Admission + ?Sized>(
        &mut self,
        exe: &Implication<'p, N>,
        producer: &DlClause<N>,
        consumer: &DlClause<N>,
        frontier: &str,
        memory: &mut Memory<'_, A>,
        meter: &mut Meter<'_>,
    ) -> Result<Option<&RelationStore<Domain<'p>, N>>, TerminationError> {
        let (residual, end) = memory.try_scope(|memory| {
            let names = variable_names(consumer.body().iter(), memory, meter)?;
            let next = self.facts.interner().end;
            let end = next
                .checked_add(names.len() as u64)
                .ok_or(StorageError::SizeOverflow)?;
            let pin = |name: &str, meter: &mut Meter<'_>| {
                if same_name(name, frontier, meter)? {
                    Ok(self.id)
                } else {
                    Ok(next + find(&names, name, meter)? as u64)
                }
            };
            let mut rows = Vec::new();
            for atom in consumer.body() {
                let row = frozen_row(self.facts.interner(), atom, &pin, meter)?;
                let present = if row.iter().all(|&id| id < next)
                    && let Some(partition) = self.facts.partition_for(&row.map(Some))
                {
                    partition.contains_in(row[0], row[2], meter)?
                } else {
                    false
                };
                if !present {
                    memory.push(&mut rows, row)?;
                }
            }
            memory.release_vec(names)?;
            try_sort_unstable_by(&mut rows, |a, b| {
                meter.charge(N)?;
                Ok::<_, TerminationError>(a.cmp(b))
            })?;
            meter.charge(
                rows.len()
                    .checked_mul(N)
                    .ok_or(StorageError::SizeOverflow)?,
            )?;
            rows.dedup();
            Ok::<_, TerminationError>((rows, end))
        })?;
        if residual.is_empty() {
            // The smaller closure was already exact for this consumer body.
            memory.release_vec(residual)?;
            return Ok(None);
        }
        let hit = if let Some(prior) = &self.extended {
            if prior.facts.interner().end == end && prior.residual.len() == residual.len() {
                meter.charge(
                    residual
                        .len()
                        .checked_mul(N)
                        .ok_or(StorageError::SizeOverflow)?,
                )?;
                prior.residual == residual
            } else {
                false
            }
        } else {
            false
        };
        if hit {
            memory.release_vec(residual)?;
        } else {
            if let Some(prior) = self.extended.take() {
                let bytes = prior.bytes;
                drop(prior);
                memory.release_bytes(bytes)?;
            }
            let before = memory.admitted_bytes();
            let facts = memory.try_scope(|memory| {
                let constants = &self.facts.interner().constants;
                let mut facts = empty_store(constants, end, memory, meter)?;
                let atoms = || producer.body().iter().chain(producer.head_atoms());
                let names = variable_names(atoms(), memory, meter)?;
                let base = constants.len() as u64;
                seed(
                    &mut facts,
                    atoms(),
                    |name, meter| Ok(base + find(&names, name, meter)? as u64),
                    memory,
                    meter,
                )?;
                memory.release_vec(names)?;
                for &row in &residual {
                    insert_frozen(&mut facts, row, memory, meter)?;
                }
                close(exe, facts, memory, meter)
            })?;
            let bytes =
                memory.admitted_bytes() - before + residual.capacity() * size_of::<[u64; N]>();
            self.extended = Some(ClosedPremise {
                residual,
                facts,
                bytes,
            });
        }
        Ok(self.extended.as_ref().map(|closed| &closed.facts))
    }
}

impl<'p, const N: usize> Blocker<'p, N>
where
    Arity<N>: StoreShape<N>,
{
    pub(super) const fn new(program: &'p [DlClause<N>]) -> Self {
        Self {
            program,
            compiled: None,
            last_origin: None,
            producer: None,
        }
    }

    pub(super) fn blocks<A: Admission + ?Sized>(
        &mut self,
        origin: SourcePosition,
        carrier: SourcePosition,
        memory: &mut Memory<'_, A>,
        meter: &mut Meter<'_>,
    ) -> Result<bool, TerminationError> {
        if self.compiled.is_none() {
            let values = constants(self.program, memory, meter)?;
            memory.add_bytes(Constants::allocation_layout().size())?;
            let values = Shared::try_new(values).map_err(|_| StorageError::AllocationFailed)?;
            let before_program = memory.admitted_bytes();
            let program = meter.native(memory, |memory| {
                FrozenProgram::compile(self.program, memory)
            })?;
            let readers = FrozenReaders::new(
                &program,
                |surface, meter| {
                    let key = Constant::surface(surface);
                    let index = locate(&values, |candidate| candidate.compare(&key, meter))?;
                    let candidate = values.get(index).ok_or(TerminationError::InvalidEvidence)?;
                    if !candidate.compare(&key, meter)?.is_eq() {
                        return Err(TerminationError::InvalidEvidence);
                    }
                    Ok(index as u64)
                },
                memory,
                meter,
            )?;
            let program_bytes = memory.admitted_bytes() - before_program;
            self.compiled = Some((Implication { program, readers }, values, program_bytes));
        }
        let same_origin = self.last_origin == Some(origin);
        if !same_origin {
            self.release_producer(memory)?;
            self.last_origin = Some(origin);
        }
        let (exe, values, _) = self
            .compiled
            .as_ref()
            .ok_or(TerminationError::InvalidEvidence)?;
        let producer = &self.program[origin.clause];
        let consumer = &self.program[carrier.clause];
        let null = producer.head_disjuncts()[origin.disjunct].atoms()[origin.atom].terms()
            [origin.slot]
            .variable()
            .ok_or(TerminationError::InvalidEvidence)?;
        let frontier = consumer.body()[carrier.atom].terms()[carrier.slot]
            .variable()
            .ok_or(TerminationError::InvalidEvidence)?;

        // A first candidate uses the original implication directly. Once
        // several consumers need the same origin, one producer-only closure
        // can prove positive blockers for all single-frontier consumers.
        // Absence in that smaller model says nothing about the full premise.
        if same_origin && single_frontier(consumer, frontier, meter)? {
            if self.producer.is_none() {
                let start = memory.admitted_bytes();
                let (facts, id) = memory.try_scope(|memory| {
                    let atoms = || producer.body().iter().chain(producer.head_atoms());
                    let names = variable_names(atoms(), memory, meter)?;
                    let base = values.len() as u64;
                    let end = base
                        .checked_add(names.len() as u64)
                        .ok_or(StorageError::SizeOverflow)?;
                    let id = base + find(&names, null, meter)? as u64;
                    let mut facts = empty_store(values, end, memory, meter)?;
                    seed(
                        &mut facts,
                        atoms(),
                        |name, meter| Ok(base + find(&names, name, meter)? as u64),
                        memory,
                        meter,
                    )?;
                    memory.release_vec(names)?;
                    Ok::<_, TerminationError>((close(exe, facts, memory, meter)?, id))
                })?;
                self.producer = Some(ClosedProducer {
                    facts,
                    id,
                    bytes: memory.admitted_bytes() - start,
                    extended: None,
                });
            }
            let cached = self
                .producer
                .as_mut()
                .ok_or(TerminationError::InvalidEvidence)?;
            let before = memory.admitted_bytes();
            let found = memory.try_scope(|memory| {
                matched(
                    consumer,
                    carrier.clause,
                    &cached.facts,
                    &[frontier],
                    &[cached.id],
                    memory,
                    meter,
                )
            })?;
            memory.release_bytes(memory.admitted_bytes() - before)?;
            if found {
                return Ok(true);
            }
            let id = cached.id;
            let Some(extension) =
                cached.extend(exe, producer, consumer, frontier, memory, meter)?
            else {
                return Ok(false);
            };
            let before = memory.admitted_bytes();
            let found = memory.try_scope(|memory| {
                matched(
                    consumer,
                    carrier.clause,
                    extension,
                    &[frontier],
                    &[id],
                    memory,
                    meter,
                )
            })?;
            memory.release_bytes(memory.admitted_bytes() - before)?;
            return Ok(found);
        }

        let before = memory.admitted_bytes();
        let found = memory.try_scope(|memory| {
            let outer = variable_names(consumer.body().iter(), memory, meter)?;
            let producer_names = variable_names(
                producer.body().iter().chain(producer.head_atoms()),
                memory,
                meter,
            )?;
            let base = values.len() as u64;
            let producer_base = base
                .checked_add(outer.len() as u64)
                .ok_or(StorageError::SizeOverflow)?;
            let carrier_id = base + find(&outer, frontier, meter)? as u64;
            let end = producer_base
                .checked_add(producer_names.len() as u64)
                .ok_or(StorageError::SizeOverflow)?;
            let mut facts = empty_store(values, end, memory, meter)?;
            let pin_consumer =
                |name: &str, meter: &mut Meter<'_>| Ok(base + find(&outer, name, meter)? as u64);
            let pin_producer = |name: &str, meter: &mut Meter<'_>| {
                if same_name(name, null, meter)? {
                    Ok(carrier_id)
                } else {
                    Ok(producer_base + find(&producer_names, name, meter)? as u64)
                }
            };
            seed(
                &mut facts,
                consumer.body().iter(),
                pin_consumer,
                memory,
                meter,
            )?;
            seed(
                &mut facts,
                producer.body().iter().chain(producer.head_atoms()),
                pin_producer,
                memory,
                meter,
            )?;

            let closed = close(exe, facts, memory, meter)?;
            let mut ids = Vec::new();
            memory.reserve(&mut ids, outer.len())?;
            for id in base..producer_base {
                meter.charge(1)?;
                ids.push(id);
            }
            matched(
                consumer,
                carrier.clause,
                &closed,
                &outer,
                &ids,
                memory,
                meter,
            )
        })?;
        memory.release_bytes(memory.admitted_bytes() - before)?;
        Ok(found)
    }

    pub(super) fn release<A: Admission + ?Sized>(
        mut self,
        memory: &mut Memory<'_, A>,
    ) -> Result<(), StorageError> {
        self.release_producer(memory)?;
        if let Some((exe, values, program_bytes)) = self.compiled {
            drop(exe);
            let bytes = values.capacity() * size_of::<Constant<'_>>()
                + Constants::allocation_layout().size()
                + program_bytes;
            drop(values);
            memory.release_bytes(bytes)?;
        }
        Ok(())
    }

    pub(super) fn release_producer<A: Admission + ?Sized>(
        &mut self,
        memory: &mut Memory<'_, A>,
    ) -> Result<(), StorageError> {
        if let Some(cache) = self.producer.take() {
            let bytes = cache.bytes + cache.extended.as_ref().map_or(0, |extended| extended.bytes);
            drop(cache);
            memory.release_bytes(bytes)?;
        }
        self.last_origin = None;
        Ok(())
    }
}

fn single_frontier<const N: usize>(
    rule: &DlClause<N>,
    carrier: &str,
    meter: &mut Meter<'_>,
) -> Result<bool, TerminationError> {
    'terms: for term in rule.head_atoms().flat_map(ClauseAtom::terms) {
        meter.charge(1)?;
        let Some(name) = term.variable() else {
            continue;
        };
        if !same_name(name, carrier, meter)? {
            for existential in rule.existentials() {
                if same_name(existential, name, meter)? {
                    continue 'terms;
                }
            }
            return Ok(false);
        }
    }
    Ok(true)
}

fn empty_store<'p, const N: usize, A: Admission + ?Sized>(
    values: &Constants<'p>,
    end: u64,
    memory: &mut Memory<'_, A>,
    meter: &mut Meter<'_>,
) -> Result<RelationStore<Domain<'p>, N>, TerminationError>
where
    Arity<N>: StoreShape<N>,
{
    let constants = values.try_clone().map_err(|_| StorageError::SizeOverflow)?;
    let mut facts = RelationStore::with_dictionary(Domain { constants, end });
    let mut denial = None;
    let ready = MetadataPreparation::default()
        .resume(&mut facts, memory, |cost| allow(meter, cost, &mut denial))
        .map_err(|error| dictionary_failure(&error))?;
    if !ready {
        return Err(denial.unwrap_or(TerminationError::InvalidEvidence));
    }
    Ok(facts)
}

fn close<'p, const N: usize, A: Admission + ?Sized>(
    exe: &Implication<'p, N>,
    facts: RelationStore<Domain<'p>, N>,
    memory: &mut Memory<'_, A>,
    meter: &mut Meter<'_>,
) -> Result<RelationStore<Domain<'p>, N>, TerminationError>
where
    Arity<N>: StoreShape<N>,
{
    let allowance = meter.limits.work - meter.work;
    let closed = frozen_closure_in(
        &exe.program,
        &exe.readers,
        facts,
        allowance,
        meter.stop,
        memory,
    )
    .map_err(|error| refused(error, memory, meter))?;
    meter.record_spent(closed.budget().join_steps())?;
    Ok(closed.into_facts())
}

fn matched<const N: usize, A: Admission + ?Sized>(
    consumer: &DlClause<N>,
    clause: usize,
    closed: &RelationStore<Domain<'_>, N>,
    outer: &[&str],
    ids: &[u64],
    memory: &mut Memory<'_, A>,
    meter: &mut Meter<'_>,
) -> Result<bool, TerminationError>
where
    Arity<N>: StoreShape<N>,
{
    let head = FrozenHead::new(consumer, clause, outer, memory)?;
    let allowance = meter.limits.work - meter.work;
    let (spent, found) = head
        .probe(consumer, closed, ids, allowance, meter.stop, memory)
        .map_err(|error| refused(error, memory, meter))?;
    meter.record_spent(spent)?;
    match found {
        FrozenDecision::Complete(found) => Ok(found),
        FrozenDecision::Stopped => Err(TerminationError::Stopped { work: meter.work }),
        FrozenDecision::Refused => Err(meter.exhausted()),
    }
}

fn variable_names<'p, const N: usize, A: Admission + ?Sized>(
    atoms: impl Iterator<Item = &'p ClauseAtom<N>>,
    memory: &mut Memory<'_, A>,
    meter: &mut Meter<'_>,
) -> Result<Vec<&'p str>, TerminationError> {
    let mut names = Vec::new();
    for atom in atoms {
        for term in atom.terms() {
            meter.charge(1)?;
            if let Some(name) = term.variable() {
                memory.push(&mut names, name)?;
            }
        }
    }
    try_sort_unstable_by(&mut names, |a, b| compare_name(a, b, meter))?;
    let mut keep = usize::from(!names.is_empty());
    for read in 1..names.len() {
        if !same_name(names[keep - 1], names[read], meter)? {
            names[keep] = names[read];
            keep += 1;
        }
    }
    names.truncate(keep);
    Ok(names)
}

fn find(names: &[&str], name: &str, meter: &mut Meter<'_>) -> Result<usize, TerminationError> {
    let index = locate(names, |candidate| compare_name(candidate, name, meter))?;
    if let Some(candidate) = names.get(index)
        && same_name(candidate, name, meter)?
    {
        return Ok(index);
    }
    Err(TerminationError::InvalidEvidence)
}

fn seed<'p, const N: usize, A: Admission + ?Sized>(
    facts: &mut RelationStore<Domain<'_>, N>,
    atoms: impl Iterator<Item = &'p ClauseAtom<N>>,
    pin: impl Fn(&str, &mut Meter<'_>) -> Result<u64, TerminationError>,
    memory: &mut Memory<'_, A>,
    meter: &mut Meter<'_>,
) -> Result<(), TerminationError>
where
    Arity<N>: StoreShape<N>,
{
    for atom in atoms {
        let row = frozen_row(facts.interner(), atom, &pin, meter)?;
        insert_frozen(facts, row, memory, meter)?;
    }
    Ok(())
}

fn frozen_row<const N: usize>(
    domain: &Domain<'_>,
    atom: &ClauseAtom<N>,
    pin: &impl Fn(&str, &mut Meter<'_>) -> Result<u64, TerminationError>,
    meter: &mut Meter<'_>,
) -> Result<[u64; N], TerminationError> {
    try_map_row(atom.terms(), |term: &ClauseTerm| {
        meter.charge(1)?;
        if let Some(value) = Constant::of(term) {
            let index = locate(&domain.constants, |candidate| {
                candidate.compare(&value, meter)
            })?;
            let candidate = domain
                .constants
                .get(index)
                .ok_or(TerminationError::InvalidEvidence)?;
            if !candidate.compare(&value, meter)?.is_eq() {
                return Err(TerminationError::InvalidEvidence);
            }
            Ok(index as u64)
        } else {
            pin(
                term.variable().ok_or(TerminationError::InvalidEvidence)?,
                meter,
            )
        }
    })
}

fn insert_frozen<const N: usize, A: Admission + ?Sized>(
    facts: &mut RelationStore<Domain<'_>, N>,
    row: [u64; N],
    memory: &mut Memory<'_, A>,
    meter: &mut Meter<'_>,
) -> Result<(), TerminationError>
where
    Arity<N>: StoreShape<N>,
{
    let mut denial = None;
    let result = facts
        .insert_terms_until_in(row.map(DictionaryTerm::Id), memory, |cost| {
            allow(meter, cost, &mut denial)
        })
        .map_err(|error| dictionary_failure(&error))?;
    if result.is_break() {
        return Err(denial.unwrap_or(TerminationError::InvalidEvidence));
    }
    Ok(())
}

fn dictionary_failure(error: &DictionaryError<FrozenError>) -> TerminationError {
    match error {
        DictionaryError::Storage(cause) => TerminationError::Storage(*cause),
        DictionaryError::Source(cause) => TerminationError::FrozenDictionary(*cause),
    }
}

fn allow(meter: &mut Meter<'_>, cost: usize, denial: &mut Option<TerminationError>) -> bool {
    if let Err(reason) = meter.charge(cost) {
        *denial = Some(reason);
        false
    } else {
        true
    }
}

/// Maps an owned evaluation refusal to the analysis error. The refusal moves into its
/// box, which `memory` admits first, so a storage refusal replaces the typed cause
/// instead of an unaccounted allocation.
fn refused<A: Admission + ?Sized>(
    error: EvalError<FrozenError>,
    memory: &mut Memory<'_, A>,
    meter: &mut Meter<'_>,
) -> TerminationError {
    match error {
        EvalError::Storage(cause) => TerminationError::Storage(cause),
        EvalError::BudgetExhausted { report, .. } => {
            if let Err(refusal) = meter.record_spent(report.join_steps()) {
                return refusal;
            }
            meter.exhausted()
        }
        EvalError::Stopped { report } => {
            if let Err(refusal) = meter.record_spent(report.join_steps()) {
                return refusal;
            }
            TerminationError::Stopped { work: meter.work }
        }
        other => match memory.boxed(other) {
            Ok(cause) => TerminationError::FrozenClosure(cause),
            Err(refusal) => TerminationError::Storage(refusal),
        },
    }
}

impl thin_rust_error::StructuredError for FrozenError {
    thin_rust_error::error_visit! {
        ForeignTerm => "frozen-foreign-term" {},
        LexicalAccess => "frozen-lexical-access" {},
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chase::AnalysisLimits;
    use crate::clause::HeadDisjunct;
    use purrdf_lex::allocation::Resident;

    #[test]
    fn a_closed_producer_without_a_consumer_premise_does_not_refute_blocking() {
        const EDGE: &str = "https://example.org/edge";
        const REVERSE: &str = "https://example.org/reverse";
        const LICENSE: &str = "https://example.org/condition";
        let edge = |s, p, o| ClauseAtom::positive(ClauseTerm::var(s), p, ClauseTerm::var(o));
        let condition = |s| {
            ClauseAtom::positive(
                ClauseTerm::var(s),
                LICENSE,
                ClauseTerm::iri("https://example.org/yes"),
            )
        };
        let program = [
            DlClause::new(
                vec![HeadDisjunct::atom(edge("a", EDGE, "b"))],
                vec!["b".into()],
                vec![condition("a")],
            ),
            DlClause::new(
                vec![HeadDisjunct::atom(edge("x", REVERSE, "z"))],
                vec!["z".into()],
                vec![condition("x")],
            ),
            DlClause::datalog(
                edge("b", REVERSE, "a"),
                vec![edge("a", EDGE, "b"), condition("b")],
            ),
            DlClause::new(
                vec![HeadDisjunct::atom(edge("x", REVERSE, "z"))],
                vec!["z".into()],
                vec![edge(
                    "x",
                    "https://example.org/other-condition",
                    "unrelated",
                )],
            ),
        ];
        let at = |clause, head, slot| SourcePosition {
            clause,
            head,
            disjunct: 0,
            atom: 0,
            slot,
        };
        let mut resident = Resident;
        let mut memory = Memory::new(&mut resident);
        let mut meter = Meter {
            work: 0,
            limits: AnalysisLimits::default(),
            stop: None,
        };
        let mut blocker = Blocker::new(&program);
        // The isolated producer includes condition(a), but must not invent
        // condition(b). Only the added exact consumer premise enables the
        // deterministic inverse rule for this potential dependency.
        for _ in 0..3 {
            assert!(
                blocker
                    .blocks(at(0, true, 2), at(1, false, 0), &mut memory, &mut meter)
                    .unwrap()
            );
        }
        assert!(
            !blocker
                .blocks(at(0, true, 2), at(3, false, 0), &mut memory, &mut meter)
                .unwrap()
        );
        blocker.release(&mut memory).unwrap();
        assert_eq!(memory.admitted_bytes(), 0);
    }

    /// A frozen row naming an identity outside the constant domain refuses with
    /// the dictionary's own cause; an identity inside the domain is admitted.
    #[test]
    fn a_frozen_row_outside_the_constant_domain_keeps_the_dictionary_cause() {
        let values: Constants<'_> = Shared::try_new(Vec::new()).unwrap();
        let mut resident = Resident;
        let mut memory = Memory::new(&mut resident);
        let mut meter = Meter {
            work: 0,
            limits: AnalysisLimits::default(),
            stop: None,
        };
        let mut facts = empty_store::<4, _>(&values, 1, &mut memory, &mut meter).unwrap();
        insert_frozen(&mut facts, [0, 0, 0, 0], &mut memory, &mut meter).unwrap();
        assert_eq!(
            insert_frozen(&mut facts, [0, 0, 0, 5], &mut memory, &mut meter).unwrap_err(),
            TerminationError::FrozenDictionary(FrozenError::ForeignTerm)
        );
    }
}
