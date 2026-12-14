// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Finite pages over an ordinary leaf. The selector owns only admitted
//! solutions. A rank is a comparison shortcut paired with the original
//! identity, so a late outlier can compare against every retained key.

use purrdf_core::{DatasetView, SmallVec, TermGuard, TermRef, TermValue, ViewTermId};
use purrdf_sparql_algebra::{Expression, Function, GraphPattern, OrderExpression, Variable};
use std::cmp::Ordering;

use super::{
    AdmittedVec, EvalCtx, EvalError, RetainedRow, SolutionSeq, SolutionTerm, VarSchema,
    compact_order::Column, owners,
};
use super::{LiteralKey, SortKey};
use crate::parsed_value::ParsedValue;
use crate::solution::Solution;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Operation {
    Direct,
    Text,
    Length,
    Digest,
}

fn operand(expr: &Expression) -> Option<(&Variable, Operation)> {
    let (expr, operation) = match expr {
        Expression::Variable(variable) => return Some((variable, Operation::Direct)),
        Expression::FunctionCall(function, args) if args.len() == 1 => match function {
            Function::StrLen => (&args[0], Operation::Length),
            Function::Sha256 => (&args[0], Operation::Digest),
            _ => (expr, Operation::Text),
        },
        _ => return None,
    };
    let Expression::FunctionCall(Function::Str, args) = expr else {
        return None;
    };
    let [Expression::Variable(variable)] = &args[..] else {
        return None;
    };
    Some((variable, operation))
}

struct Field<I> {
    slot: usize,
    descending: bool,
    operation: Operation,
    encoding: Option<Column<I>>,
    /// The projection of the retained key that candidates last lost to.
    pinned: Pin<I>,
}

/// A retained literal's owning projection. A run of candidates compared with one
/// retained key reuses it instead of copying and parsing the retained term for
/// every candidate; a long decimal would otherwise cost its length per row.
struct Pinned {
    value: crate::WorkspaceTerm,
    class: super::ValueClass,
    parsed: Option<ParsedValue>,
}

impl Pinned {
    /// The retained term's key, borrowing the stored value. `None` when the
    /// stored term is not a literal, which needs no cache to project cheaply.
    fn key(&self) -> Option<SortKey<'_, ParsedValue>> {
        let TermValue::Literal {
            lexical_form,
            datatype,
            language,
            ..
        } = &*self.value
        else {
            return None;
        };
        Some(SortKey::Literal(LiteralKey {
            class: self.class,
            value: self.parsed.clone(),
            datatype,
            language: language.as_deref(),
            lexical: lexical_form,
        }))
    }
}

/// The retained term the cache describes, with its projection when it is
/// worth keeping.
type Pin<I> = Option<(SolutionTerm<I>, Option<Pinned>)>;

fn pin_projection<D: DatasetView + Sync>(
    ctx: &EvalCtx<'_, D>,
    term: SolutionTerm<D::Id>,
) -> Result<Option<Pinned>, EvalError> {
    // Only a literal's parse is worth retaining. Other kinds project cheaply
    // on demand, so they are neither copied nor projected here.
    let literal = match term {
        SolutionTerm::Existing(id) => ctx
            .dataset
            .with_term(id, |value| matches!(value, TermRef::Literal { .. }))
            .map_err(|error| ctx.workspace.source_error(error))?,
        SolutionTerm::Computed(id) => {
            matches!(ctx.scratch.computed_value(id), TermValue::Literal { .. })
        }
    };
    if !literal {
        return Ok(None);
    }
    #[cfg(test)]
    PIN_PROJECTIONS.with(|count| count.set(count.get() + 1));
    let value = crate::expr::owned_value_of(ctx, term)?;
    let (class, parsed) = {
        let key = super::project_admitted(Some(&value), &ctx.growth)?;
        match key.key {
            SortKey::Literal(literal) => (literal.class, literal.value),
            _ => return Ok(None),
        }
    };
    Ok(Some(Pinned {
        value,
        class,
        parsed,
    }))
}

#[derive(Clone, Copy)]
enum Key<I> {
    Unbound,
    Direct(SolutionTerm<I>, Option<u64>),
    Integer(SolutionTerm<I>, i128),
    Text(SolutionTerm<I>),
    Length(usize),
    Digest([u8; 32]),
}

fn lexical<D: DatasetView + Sync, T>(
    ctx: &EvalCtx<'_, D>,
    term: SolutionTerm<D::Id>,
    inspect: impl FnOnce(Option<&str>) -> T,
) -> Result<T, EvalError> {
    match term {
        SolutionTerm::Existing(id) => ctx
            .dataset
            .with_term(id, |value| {
                inspect(match value {
                    TermRef::Literal { lexical, .. } | TermRef::Iri(lexical) => Some(lexical),
                    _ => None,
                })
            })
            .map_err(|err| ctx.workspace.source_error(err)),
        SolutionTerm::Computed(id) => Ok(inspect(match ctx.scratch.computed_value(id) {
            TermValue::Literal { lexical_form, .. } | TermValue::Iri(lexical_form) => {
                Some(lexical_form)
            }
            _ => None,
        })),
    }
}

impl<I: ViewTermId> Field<I> {
    #[inline]
    fn read<D: DatasetView<Id = I> + Sync>(
        &mut self,
        row: &[Option<SolutionTerm<I>>],
        ctx: &EvalCtx<'_, D>,
    ) -> Result<Key<I>, EvalError> {
        let Some(term) = row[self.slot] else {
            return Ok(Key::Unbound);
        };
        if self.operation == Operation::Direct {
            // Inline VALUES terms usually live in the query arena. Keep
            // exact integers there too, even beyond the compact i64 range.
            if let SolutionTerm::Computed(id) = term
                && let TermValue::Literal {
                    lexical_form,
                    datatype,
                    ..
                } = ctx.scratch.computed_value(id)
                && let Some(kind) = purrdf_xsd::XsdDatatype::from_iri(datatype)
                    .filter(|kind| kind.is_integer_family())
                && let Ok(value) = purrdf_xsd::numeric::read_integer_typed(lexical_form, kind)
            {
                return Ok(Key::Integer(term, value));
            }
            let mut word = None;
            if let SolutionTerm::Existing(id) = term {
                if self.encoding.is_none() {
                    self.encoding = Column::from_ids(ctx, id, Some(id), self.slot, false)?;
                }
                if let Some(column) = &self.encoding {
                    word = ctx
                        .dataset
                        .with_term(id, |value| column.encode(value))
                        .map_err(|error| ctx.workspace.source_error(error))?;
                }
            }
            return Ok(Key::Direct(term, word));
        }
        lexical(ctx, term, |text| {
            let Some(text) = text else {
                return Key::Unbound;
            };
            match self.operation {
                Operation::Text => Key::Text(term),
                Operation::Length => Key::Length(text.chars().count()),
                // Lowercase hexadecimal orders fixed-length digests by raw bytes.
                Operation::Digest => {
                    Key::Digest(purrdf_hash::sha2::Sha256::digest(text.as_bytes()))
                }
                Operation::Direct => unreachable!("direct keys use their original identity"),
            }
        })
    }
}

#[inline(never)]
fn with_projected<D: DatasetView + Sync, T>(
    ctx: &EvalCtx<'_, D>,
    term: SolutionTerm<D::Id>,
    inspect: impl FnOnce(&super::OwnedSortKey<'_>) -> Result<T, EvalError>,
) -> Result<T, EvalError> {
    #[cfg(test)]
    PROJECTED_TERMS.with(|count| count.set(count.get() + 1));
    let owner;
    let value = match term {
        SolutionTerm::Computed(id) => ctx.scratch.computed_value(id),
        SolutionTerm::Existing(_) => {
            owner = crate::expr::owned_value_of(ctx, term)?;
            &owner
        }
    };
    inspect(&super::project_admitted(Some(value), &ctx.growth)?)
}

/// Two stored triple terms in the projected total order: subject, predicate,
/// then object, the first unequal pair deciding and a nested pair walked the
/// same way. Components are read by identity, so neither whole term is copied
/// or projected; only a leaf pair that is not two IRIs is projected.
fn compare_stored_triples<D: DatasetView + Sync>(
    ctx: &EvalCtx<'_, D>,
    left: D::Id,
    right: D::Id,
) -> Result<Ordering, EvalError> {
    let resolve = |id| {
        ctx.dataset
            .resolve(id)
            .map_err(|error| ctx.workspace.source_error(error))
    };
    let mut frame = crate::workspace::LexicalFrame::new(&ctx.growth);
    let mut memory = purrdf_lex::allocation::Memory::new(&mut frame);
    let mut pending: purrdf_lex::walk::WorkList<_, 8> =
        purrdf_lex::walk::WorkList::with((left, right));
    while let Some((a, b)) = pending.pop() {
        if a == b {
            continue;
        }
        let order = match (resolve(a)?.term(), resolve(b)?.term()) {
            (
                TermRef::Triple {
                    s: sa,
                    p: pa,
                    o: oa,
                },
                TermRef::Triple {
                    s: sb,
                    p: pb,
                    o: ob,
                },
            ) => {
                for pair in [(oa, ob), (pa, pb), (sa, sb)] {
                    pending
                        .try_push_admitted(pair, &mut memory)
                        .map_err(|error| {
                            memory
                                .admission_mut()
                                .storage_error(error, "stored triple sort comparison")
                        })?;
                }
                continue;
            }
            (TermRef::Iri(x), TermRef::Iri(y)) => x.cmp(y),
            _ => with_projected(ctx, SolutionTerm::Existing(a), |x| {
                with_projected(ctx, SolutionTerm::Existing(b), |y| {
                    super::total_order_admitted(&x.key, &y.key, &ctx.growth)
                })
            })?,
        };
        if order != Ordering::Equal {
            return Ok(order);
        }
    }
    Ok(Ordering::Equal)
}

/// An IRI that outgrows the sampled suffix still has a borrowed total
/// order. Compare the whole strings without building two owned RDF values.
fn compare_direct<D: DatasetView + Sync>(
    ctx: &EvalCtx<'_, D>,
    left: SolutionTerm<D::Id>,
    right: SolutionTerm<D::Id>,
    retained: Option<&mut Pin<D::Id>>,
) -> Result<Ordering, EvalError> {
    if let (SolutionTerm::Existing(a), SolutionTerm::Existing(b)) = (left, right) {
        let resolve = |id| {
            ctx.dataset
                .resolve(id)
                .map_err(|error| ctx.workspace.source_error(error))
        };
        match (resolve(a)?.term(), resolve(b)?.term()) {
            (TermRef::Iri(x), TermRef::Iri(y)) => return Ok(x.cmp(y)),
            (
                TermRef::Literal {
                    lexical: x,
                    datatype: dx,
                    language: None,
                    ..
                },
                TermRef::Literal {
                    lexical: y,
                    datatype: dy,
                    language: None,
                    ..
                },
            ) if dx == dy && matches!(resolve(dx)?.term(), TermRef::Iri(super::XSD_STRING)) => {
                return Ok(x.cmp(y));
            }
            (TermRef::Triple { .. }, TermRef::Triple { .. }) => {
                return compare_stored_triples(ctx, a, b);
            }
            _ => {}
        }
    }
    if let Some(pin) = retained {
        if pin.as_ref().is_none_or(|(term, _)| *term != right) {
            *pin = Some((right, pin_projection(ctx, right)?));
        }
        if let Some((_, Some(pinned))) = pin
            && let Some(key) = pinned.key()
        {
            return with_projected(ctx, left, |a| {
                super::total_order_admitted(&a.key, &key, &ctx.growth)
            });
        }
    }
    with_projected(ctx, left, |a| {
        with_projected(ctx, right, |b| {
            super::total_order_admitted(&a.key, &b.key, &ctx.growth)
        })
    })
}

impl<I: ViewTermId> Key<I> {
    #[inline]
    fn compare<D: DatasetView<Id = I> + Sync>(
        &self,
        other: &Self,
        ctx: &EvalCtx<'_, D>,
        retained: Option<&mut Pin<I>>,
    ) -> Result<Ordering, EvalError> {
        Ok(match (self, other) {
            (Self::Unbound, Self::Unbound) => Ordering::Equal,
            (Self::Unbound, _) => Ordering::Less,
            (_, Self::Unbound) => Ordering::Greater,
            (Self::Direct(_, Some(a)), Self::Direct(_, Some(b))) => a.cmp(b),
            (Self::Direct(a, _), Self::Direct(b, _)) if a == b => Ordering::Equal,
            (Self::Integer(_, a), Self::Integer(_, b)) => a.cmp(b),
            (
                Self::Direct(a, _) | Self::Integer(a, _),
                Self::Direct(b, _) | Self::Integer(b, _),
            ) => compare_direct(ctx, *a, *b, retained)?,
            (Self::Text(a), Self::Text(b)) => {
                lexical(ctx, *a, |a| lexical(ctx, *b, |b| a.cmp(&b)))??
            }
            (Self::Length(a), Self::Length(b)) => a.cmp(b),
            (Self::Digest(a), Self::Digest(b)) => a.cmp(b),
            _ => return Err(EvalError::internal("ORDER column changed its projection")),
        })
    }
}

// A short sorted index occupies at most two 64-byte cache lines. An
// improving run needs one comparison and a contiguous shift per admission.
const SORTED_LIMIT: usize = 16;

/// A certified upper bound U on output rows is enough to retain a suffix.
/// For N actual rows, the page starts N - offset rows from the end, at
/// most U - offset. Final positions use N, including on a short last page.
pub(crate) struct Selection {
    offset: usize,
    end: usize,
    keep: usize,
    reverse: bool,
}

impl Selection {
    pub(crate) fn for_page(page: (usize, usize), upper: Option<usize>) -> Option<Self> {
        let (offset, limit) = page;
        let end = offset.checked_add(limit)?;
        let tail = upper.map_or(usize::MAX, |n| n.saturating_sub(offset));
        let keep = end.min(tail);
        // Large heaps pay for indirect comparisons on every replacement.
        // Keep them for sparse pages with a known population bound.
        if keep == 0
            || keep > 16_384
            || upper.is_some_and(|n| keep > n / 8)
            || (keep > 128 && upper.is_none_or(|n| keep > n / 32))
        {
            return None;
        }
        let reverse = tail < end;
        Some(Self {
            offset,
            end,
            keep,
            reverse,
        })
    }

    pub(crate) fn prefers_compact(&self, expressions: &[OrderExpression]) -> bool {
        // A run of improving compound keys can force a heap repair for
        // every row. The resident partition compares packed words in bulk.
        self.keep > 32
            && expressions.len() > 1
            && expressions.iter().all(|expr| {
                matches!(
                    expr,
                    OrderExpression::Asc(Expression::Variable(_))
                        | OrderExpression::Desc(Expression::Variable(_))
                )
            })
    }
}

pub(crate) struct TopK<I: ViewTermId> {
    fields: SmallVec<[Field<I>; 8]>,
    selection: Selection,
    seen: usize,
    heap: AdmittedVec<usize>,
    payload: AdmittedVec<Solution<I>>,
    ordinals: AdmittedVec<usize>,
    keys: AdmittedVec<Key<I>>,
    scratch: AdmittedVec<Key<I>>,
    #[cfg(test)]
    comparisons: std::cell::Cell<usize>,
    #[cfg(test)]
    reads: usize,
    #[cfg(test)]
    admissions: usize,
}

impl<I: ViewTermId> TopK<I> {
    pub(crate) fn new<D: DatasetView<Id = I> + Sync>(
        schema: &VarSchema,
        expressions: &[OrderExpression],
        selection: Selection,
        ctx: &EvalCtx<'_, D>,
    ) -> Result<Option<Self>, EvalError> {
        let reverse = selection.reverse;
        let mut fields = SmallVec::<[Field<I>; 8]>::new();
        for expr in expressions {
            let (OrderExpression::Asc(key) | OrderExpression::Desc(key)) = expr;
            let Some((variable, operation)) = operand(key) else {
                return Ok(None);
            };
            let Some(slot) = schema.index_of(variable) else {
                return Ok(None);
            };
            if fields
                .iter()
                .any(|field| field.slot == slot && field.operation == operation)
            {
                continue;
            }
            fields.push(Field {
                slot,
                descending: matches!(expr, OrderExpression::Desc(_)) ^ reverse,
                operation,
                encoding: None,
                pinned: None,
            });
        }
        let ws = &ctx.growth;
        // Cap speculation for selective probes. The population bound can
        // include many unrelated statements.
        let capacity = selection.keep.min(128);
        Ok(Some(Self {
            scratch: AdmittedVec::with_capacity(fields.len(), ws)?,
            keys: AdmittedVec::with_capacity(capacity * fields.len(), ws)?,
            fields,
            selection,
            seen: 0,
            heap: AdmittedVec::with_capacity(capacity, ws)?,
            payload: AdmittedVec::with_capacity(capacity, ws)?,
            ordinals: AdmittedVec::with_capacity(capacity, ws)?,
            #[cfg(test)]
            comparisons: std::cell::Cell::new(0),
            #[cfg(test)]
            reads: 0,
            #[cfg(test)]
            admissions: 0,
        }))
    }

    fn heap_parts<'a, D: DatasetView<Id = I> + Sync>(
        &'a mut self,
        ctx: &'a EvalCtx<'_, D>,
    ) -> (
        &'a mut [usize],
        impl FnMut(usize, usize) -> Result<Ordering, EvalError> + 'a,
    ) {
        let heap = self.heap.as_mut_slice();
        let fields = &self.fields;
        let keys = &self.keys;
        let ordinals = &self.ordinals;
        let reverse = self.selection.reverse;
        #[cfg(test)]
        let comparisons = &self.comparisons;
        (heap, move |left, right| {
            #[cfg(test)]
            comparisons.set(comparisons.get() + 1);
            let width = fields.len();
            for (index, field) in fields.iter().enumerate() {
                let order =
                    keys[left * width + index].compare(&keys[right * width + index], ctx, None)?;
                if !order.is_eq() {
                    return Ok(if field.descending {
                        order.reverse()
                    } else {
                        order
                    });
                }
            }
            let order = ordinals[left].cmp(&ordinals[right]);
            Ok(if reverse { order.reverse() } else { order })
        })
    }

    /// A driver with a strictly losing bound key prefix cannot contribute a
    /// winning extension. An unbound position gives no information.
    pub(crate) fn dominated<D: DatasetView<Id = I> + Sync>(
        &mut self,
        row: &[Option<SolutionTerm<I>>],
        ctx: &EvalCtx<'_, D>,
    ) -> Result<bool, EvalError> {
        if self.heap.len() < self.selection.keep || self.selection.reverse {
            return Ok(false);
        }
        let base = self.heap[0] * self.fields.len();
        for (i, field) in self.fields.iter_mut().enumerate() {
            if row[field.slot].is_none() {
                break;
            }
            let order = field.read(row, ctx)?.compare(
                &self.keys[base + i],
                ctx,
                Some(&mut field.pinned),
            )?;
            if !order.is_eq() {
                return Ok(order.is_gt() ^ field.descending);
            }
        }
        Ok(false)
    }

    #[inline]
    pub(crate) fn offer<D: DatasetView<Id = I> + Sync>(
        &mut self,
        row: &[Option<SolutionTerm<I>>],
        ctx: &EvalCtx<'_, D>,
    ) -> Result<(), EvalError> {
        let ordinal = self.seen;
        self.seen = ordinal
            .checked_add(1)
            .ok_or(EvalError::WorkspaceBoundOverflow)?;
        let full = self.heap.len() == self.selection.keep;
        let width = self.fields.len();
        let worst = if full { self.heap[0] } else { self.heap.len() };
        self.scratch.clear();
        let mut tied = full;
        #[cfg(test)]
        if tied {
            self.comparisons.set(self.comparisons.get() + 1);
        }
        for (i, field) in self.fields.iter_mut().enumerate() {
            let key = field.read(row, ctx)?;
            #[cfg(test)]
            {
                self.reads += 1;
            }
            if tied {
                let order =
                    key.compare(&self.keys[worst * width + i], ctx, Some(&mut field.pinned))?;
                if !order.is_eq() {
                    if order.is_gt() ^ field.descending {
                        return Ok(());
                    }
                    tied = false;
                }
            }
            self.scratch.push_reserved(key);
        }
        // A later ordinal loses a prefix tie and wins a suffix tie.
        if tied && !self.selection.reverse {
            return Ok(());
        }
        #[cfg(test)]
        {
            self.admissions += 1;
        }
        if full {
            self.payload.as_mut_slice()[worst].copy_from_slice(row);
            self.ordinals.as_mut_slice()[worst] = ordinal;
            self.keys.as_mut_slice()[worst * width..(worst + 1) * width]
                .copy_from_slice(&self.scratch);
        } else {
            self.payload.push(RetainedRow::resident_copy(row)?)?;
            self.ordinals.push(ordinal)?;
            for &key in &self.scratch {
                self.keys.push(key)?;
            }
            self.heap.push(worst)?;
        }
        if self.selection.keep > 1 {
            let sorted = self.selection.keep <= SORTED_LIMIT;
            let (heap, mut compare) = self.heap_parts(ctx);
            if sorted {
                if full {
                    heap.rotate_left(1);
                }
                let mut i = heap.len() - 1;
                while i > 0 && compare(heap[i - 1], heap[i])?.is_lt() {
                    heap.swap(i - 1, i);
                    i -= 1;
                }
            } else if full {
                owners::window_sift_down(heap, &mut compare)?;
            } else {
                owners::window_sift_up(heap, &mut compare)?;
            }
        }
        Ok(())
    }

    pub(crate) fn finish<D: DatasetView<Id = I> + Sync>(
        mut self,
        ctx: &EvalCtx<'_, D>,
    ) -> Result<AdmittedVec<RetainedRow<I>>, EvalError> {
        let page = if self.selection.reverse {
            self.seen.saturating_sub(self.selection.end)
                ..self.seen.saturating_sub(self.selection.offset)
        } else {
            self.selection.offset.min(self.seen)..self.selection.end.min(self.seen)
        };
        let mut output = AdmittedVec::with_capacity(page.len(), &ctx.growth)?;
        if !page.is_empty() {
            if self.selection.keep <= SORTED_LIMIT {
                self.heap.reverse();
            } else {
                let (heap, mut compare) = self.heap_parts(ctx);
                owners::sort_heap_page(heap, page.start, &mut compare)?;
            }
            let slots = &mut self.heap.as_mut_slice()[page];
            if self.selection.reverse {
                slots.reverse();
            }
            for &slot in slots.iter() {
                let row = std::mem::take(&mut self.payload.as_mut_slice()[slot]);
                output.push_reserved(RetainedRow::from_resident(row));
            }
        }
        #[cfg(test)]
        {
            super::ORDER_WINDOW_WORK.with(|work| {
                let (windows, comparisons, reads) = work.get();
                work.set((
                    windows + 1,
                    comparisons + self.comparisons.get(),
                    reads + self.reads,
                ));
            });
            STREAM_WORK.with(|work| work.set((self.seen, self.admissions, self.payload.len())));
        }
        Ok(output)
    }
}

#[cfg(test)]
std::thread_local! {
    /// Owning projections of a retained key built on this thread.
    static PIN_PROJECTIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
std::thread_local! {
    /// Candidate or retained terms projected for one comparison on this thread.
    static PROJECTED_TERMS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
std::thread_local! {
    pub(super) static STREAM_WORK: std::cell::Cell<(usize, usize, usize)> = const { std::cell::Cell::new((0,0,0)) };
}

pub(crate) fn select_leaf<D: DatasetView + Sync>(
    leaf: &GraphPattern,
    expressions: &[OrderExpression],
    page: (usize, usize),
    ctx: &mut EvalCtx<'_, D>,
) -> Result<Option<SolutionSeq<D::Id>>, EvalError> {
    if !(1..=8).contains(&expressions.len())
        || !super::unobserved_context(ctx)
        || ctx.growth.is_bounded()
        || ctx.row_ceiling().is_some()
        || ctx.expression_barrier.observed().is_some()
        || crate::expr::observes_numeric_cost(ctx)
        || crate::engine::Sequencing::for_view::<D>() != crate::engine::Sequencing::Free
        || ctx.window_bgp.is_some()
        || ctx.annotation_range.is_some()
        || expressions.iter().any(|expr| {
            let (OrderExpression::Asc(key) | OrderExpression::Desc(key)) = expr;
            operand(key).is_none()
        })
    {
        return Ok(None);
    }
    match leaf {
        GraphPattern::Bgp { patterns } if !patterns.is_empty() => {
            crate::bgp::select_page(patterns, expressions, page, ctx)
        }
        GraphPattern::Values {
            variables,
            bindings,
        } => {
            let Some(selection) = Selection::for_page(page, Some(bindings.len())) else {
                return Ok(None);
            };
            let mut source = super::ValuesRows::new(variables, ctx)?;
            let Some(mut top) = TopK::new(&source.schema, expressions, selection, ctx)? else {
                return Ok(None);
            };
            while let Some(row) = source.next(bindings, ctx)? {
                top.offer(&row, ctx)?;
            }
            let rows = top.finish(ctx)?;
            Ok(Some(SolutionSeq {
                schema: source.schema,
                rows: super::RowsBuilder::from_storage(rows, &ctx.growth).finish()?,
            }))
        }
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::{PIN_PROJECTIONS, PROJECTED_TERMS, STREAM_WORK};
    use crate::NativeSparqlEngine;
    use purrdf_core::{RdfDatasetBuilder, RdfLiteral, SparqlEngine, SparqlRequest, SparqlResult};

    #[test]
    fn order_window_lexical_keys_preserve_errors_unicode_and_short_suffixes() {
        let mut builder = RdfDatasetBuilder::new();
        let p = builder.intern_iri("https://example.org/p").unwrap();
        let q = builder.intern_iri("https://example.org/q").unwrap();
        for i in 0..128 {
            let subject = builder
                .intern_iri(&format!("https://example.org/{i}"))
                .unwrap();
            let key = match i % 4 {
                0 => builder.intern_iri("https://example.org/b").unwrap(),
                1 => builder.intern_literal(RdfLiteral::simple("猫🦀")).unwrap(),
                2 => builder.intern_literal(RdfLiteral::simple("abc")).unwrap(),
                _ => builder
                    .intern_blank("blank", purrdf_core::BlankScope::DEFAULT)
                    .unwrap(),
            };
            builder
                .push_quad(subject, if i < 125 { p } else { q }, key, None)
                .unwrap();
        }
        let dataset = builder.freeze().unwrap();
        let engine = NativeSparqlEngine::new();
        let run = |query: &str| {
            let SparqlResult::Solutions { rows, .. } = engine
                .query(
                    &dataset,
                    SparqlRequest {
                        query,
                        base_iri: None,
                        substitutions: &[],
                    },
                )
                .unwrap()
            else {
                panic!("SELECT solutions")
            };
            rows
        };
        for expression in ["?k", "STR(?k)", "DESC(STRLEN(STR(?k)))", "SHA256(STR(?k))"] {
            let text = format!(
                "SELECT ?s WHERE {{ ?s <https://example.org/p> ?k }} ORDER BY {expression} DESC(?s)"
            );
            let all = run(&text);
            for (offset, limit) in [(1, 6), (117, 4), (122, 7), (126, 1)] {
                STREAM_WORK.with(|work| work.set((0, 0, 0)));
                let page = run(&format!("{text} LIMIT {limit} OFFSET {offset}"));
                assert_eq!(page, all[offset.min(125)..(offset + limit).min(125)]);
                assert_eq!(STREAM_WORK.with(|work| work.get().0), 125);
            }
        }
    }

    /// A long negative decimal that keeps winning is projected once, not once per
    /// losing candidate, and the page is the exact one.
    #[test]
    fn order_window_projects_a_retained_long_decimal_once() {
        let mut builder = RdfDatasetBuilder::new();
        let p = builder.intern_iri("https://example.org/p").unwrap();
        let long = format!("-{}.5", "9".repeat(4096));
        for i in 0..200 {
            let subject = builder
                .intern_iri(&format!("https://example.org/{i:03}"))
                .unwrap();
            let lexical = if i == 0 {
                long.clone()
            } else {
                format!("{i}.25")
            };
            let value = builder
                .intern_literal(RdfLiteral::typed(
                    lexical,
                    purrdf_xsd::datatype::XSD_DECIMAL,
                ))
                .unwrap();
            builder.push_quad(subject, p, value, None).unwrap();
        }
        let dataset = builder.freeze().unwrap();
        let engine = NativeSparqlEngine::new();
        let run = |query: &str| {
            let SparqlResult::Solutions { rows, .. } = engine
                .query(
                    &dataset,
                    SparqlRequest {
                        query,
                        base_iri: None,
                        substitutions: &[],
                    },
                )
                .unwrap()
            else {
                panic!("SELECT solutions")
            };
            rows
        };
        let text = "SELECT ?v WHERE { ?s <https://example.org/p> ?v } ORDER BY ?v";
        let all = run(text);
        PIN_PROJECTIONS.with(|count| count.set(0));
        STREAM_WORK.with(|work| work.set((0, 0, 0)));
        let page = run(&format!("{text} LIMIT 1"));
        assert_eq!(page, all[..1]);
        assert_eq!(STREAM_WORK.with(|work| work.get().0), 200, "streamed");
        assert_eq!(PIN_PROJECTIONS.with(std::cell::Cell::get), 1);
    }

    /// Stored triple terms order subject, predicate, then object, a nested term
    /// componentwise, and equal terms by arrival. Pages equal the full sort's
    /// slice, and a page over IRI components projects no term at all.
    #[test]
    fn order_window_compares_stored_triple_terms_by_component() {
        let mut builder = RdfDatasetBuilder::new();
        let p = builder.intern_iri("https://example.org/p").unwrap();
        let iri = |builder: &mut RdfDatasetBuilder, local: String| {
            builder
                .intern_iri(&format!("https://example.org/{local}"))
                .unwrap()
        };
        for i in 0..120_usize {
            let subject = iri(&mut builder, format!("s{i:03}"));
            // Subjects and predicates collide often, so objects decide many pairs.
            let ts = iri(&mut builder, format!("a{}", (i * 7) % 5));
            let tp = iri(&mut builder, format!("b{}", (i * 11) % 3));
            // Every object is a nested term, so ties reach the nested components.
            let inner_subject = iri(&mut builder, format!("d{}", (i * 3) % 2));
            let inner_object = iri(&mut builder, format!("c{}", (i * 13) % 4));
            let to = builder
                .intern_triple(inner_subject, tp, inner_object)
                .unwrap();
            let key = builder.intern_triple(ts, tp, to).unwrap();
            builder.push_quad(subject, p, key, None).unwrap();
        }
        let dataset = builder.freeze().unwrap();
        let engine = NativeSparqlEngine::new();
        let run = |query: &str| {
            let SparqlResult::Solutions { rows, .. } = engine
                .query(
                    &dataset,
                    SparqlRequest {
                        query,
                        base_iri: None,
                        substitutions: &[],
                    },
                )
                .unwrap()
            else {
                panic!("SELECT solutions")
            };
            rows
        };
        for order in ["?k", "DESC(?k)"] {
            let text =
                format!("SELECT ?s ?k WHERE {{ ?s <https://example.org/p> ?k }} ORDER BY {order}");
            let all = run(&text);
            assert_eq!(all.len(), 120);
            for (offset, limit) in [(0, 1), (3, 5), (119, 1)] {
                PROJECTED_TERMS.with(|count| count.set(0));
                STREAM_WORK.with(|work| work.set((0, 0, 0)));
                let page = run(&format!("{text} LIMIT {limit} OFFSET {offset}"));
                assert_eq!(page, all[offset..offset + limit]);
                assert_eq!(STREAM_WORK.with(|work| work.get().0), 120, "streamed");
                assert_eq!(PROJECTED_TERMS.with(std::cell::Cell::get), 0);
            }
        }
    }

    #[test]
    fn order_window_prunes_only_losing_bound_prefixes_of_a_join() {
        let mut builder = RdfDatasetBuilder::new();
        let score = builder.intern_iri("https://example.org/score").unwrap();
        let item = builder.intern_iri("https://example.org/item").unwrap();
        for i in 0..64 {
            let subject = builder
                .intern_iri(&format!("https://example.org/{i:02}"))
                .unwrap();
            let value = builder
                .intern_literal(RdfLiteral::typed(
                    (i % 9).to_string(),
                    purrdf_xsd::datatype::XSD_INTEGER,
                ))
                .unwrap();
            builder.push_quad(subject, score, value, None).unwrap();
            for j in 0..12 {
                let child = builder
                    .intern_iri(&format!("https://example.org/item/{j:02}"))
                    .unwrap();
                builder.push_quad(subject, item, child, None).unwrap();
            }
        }
        let dataset = builder.freeze().unwrap();
        let engine = NativeSparqlEngine::new();
        let run = |query: &str| {
            let SparqlResult::Solutions { rows, .. } = engine
                .query(
                    &dataset,
                    SparqlRequest {
                        query,
                        base_iri: None,
                        substitutions: &[],
                    },
                )
                .unwrap()
            else {
                panic!("SELECT solutions")
            };
            rows
        };
        for order in ["?key", "?key DESC(?item)", "DESC(?item) ?key"] {
            let text = format!(
                "SELECT ?s ?item WHERE {{ ?s <https://example.org/score> ?key . ?s <https://example.org/item> ?item }} ORDER BY {order}"
            );
            let all = run(&text);
            STREAM_WORK.with(|work| work.set((0, 0, 0)));
            let page = run(&format!("{text} LIMIT 11 OFFSET 4"));
            assert_eq!(page, all[4..15]);
            let (seen, _, retained) = STREAM_WORK.with(std::cell::Cell::get);
            assert_eq!(retained, 15);
            if order.starts_with("?key") {
                assert!(seen < all.len());
            } else {
                assert_eq!(seen, all.len());
            }
        }
    }
}
