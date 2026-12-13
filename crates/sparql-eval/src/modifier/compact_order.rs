// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Exact, fixed-width ranks for direct dataset columns. A failed encoding
//! discards the selection before any row moves. Only infallible views and
//! side-effect-free slot reads may repeat on the general path.

use std::ops::Range;

use purrdf_core::{DatasetView, TermGuard, TermRef, ViewTermId};
use purrdf_sparql_algebra::OrderExpression;
use purrdf_xsd::XsdDatatype;

use super::{AdmittedVec, EvalCtx, EvalError, SolutionTerm};
use crate::solution::RowBag;

enum Encoding<I> {
    Integer(I, XsdDatatype),
    Iri(Vec<u8>),
}

pub(super) struct Column<I> {
    slot: usize,
    descending: bool,
    encoding: Encoding<I>,
}

impl<I: ViewTermId> Column<I> {
    fn new<D: DatasetView<Id = I> + Sync>(
        ctx: &EvalCtx<'_, D>,
        rows: &RowBag<I>,
        slot: usize,
        descending: bool,
    ) -> Result<Option<Self>, EvalError> {
        let Some(SolutionTerm::Existing(first)) = rows[0][slot] else {
            return Ok(None);
        };
        let last = match rows[rows.len() - 1][slot] {
            Some(SolutionTerm::Existing(id)) => Some(id),
            _ => None,
        };
        Self::from_ids(ctx, first, last, slot, descending)
    }

    pub(super) fn from_ids<D: DatasetView<Id = I> + Sync>(
        ctx: &EvalCtx<'_, D>,
        first: I,
        last: Option<I>,
        slot: usize,
        descending: bool,
    ) -> Result<Option<Self>, EvalError> {
        let resolve = |id| {
            ctx.dataset
                .resolve(id)
                .map_err(|error| ctx.workspace.source_error(error))
        };
        let encoding = match resolve(first)?.term() {
            TermRef::Literal { datatype, .. } => {
                let guard = resolve(datatype)?;
                let TermRef::Iri(iri) = guard.term() else {
                    return Ok(None);
                };
                let Some(kind) = XsdDatatype::from_iri(iri).filter(|kind| kind.is_integer_family())
                else {
                    return Ok(None);
                };
                Encoding::Integer(datatype, kind)
            }
            TermRef::Iri(iri) => {
                let Some(last) = last else {
                    return Ok(None);
                };
                let guard = resolve(last)?;
                let TermRef::Iri(other) = guard.term() else {
                    return Ok(None);
                };
                // Guess only the prefix length. Every candidate must prove the
                // same prefix and a suffix that fits exactly in one word.
                let length = iri.len().max(other.len()).saturating_sub(8);
                let Some(bytes) = iri.as_bytes().get(..length) else {
                    return Ok(None);
                };
                let mut prefix = crate::workspace::vector(length, "ORDER IRI prefix")?;
                prefix.extend_from_slice(bytes);
                Encoding::Iri(prefix)
            }
            _ => return Ok(None),
        };
        Ok(Some(Self {
            slot,
            descending,
            encoding,
        }))
    }

    pub(super) fn encode(&self, term: TermRef<'_, I>) -> Option<u64> {
        let word = match (&self.encoding, term) {
            (
                Encoding::Integer(id, kind),
                TermRef::Literal {
                    datatype, lexical, ..
                },
            ) if *id == datatype => {
                let integer = purrdf_xsd::numeric::read_integer_typed(lexical, *kind).ok()?;
                // Toggle the sign bit to order signed integers as unsigned words.
                i64::try_from(integer).ok()?.cast_unsigned() ^ (1 << 63)
            }
            (Encoding::Iri(prefix), TermRef::Iri(iri)) => {
                let suffix = iri.as_bytes().strip_prefix(prefix.as_slice())?;
                let mut bytes = [0; 8];
                bytes.get_mut(..suffix.len())?.copy_from_slice(suffix);
                // Zero padding sorts a proper prefix first and cannot alias
                // a longer suffix when each original byte is nonzero.
                if suffix.contains(&0) {
                    return None;
                }
                u64::from_be_bytes(bytes)
            }
            _ => return None,
        };
        Some(if self.descending { !word } else { word })
    }
}

pub(super) fn select<D: DatasetView + Sync>(
    ctx: &EvalCtx<'_, D>,
    rows: &RowBag<D::Id>,
    expressions: &[OrderExpression],
    linked: &[Option<crate::vm::Linked<'_, D::Id>>],
    page: Range<usize>,
) -> Result<Option<AdmittedVec<usize>>, EvalError> {
    let reversed = rows.len() - page.start < page.end;
    let mut columns = purrdf_core::SmallVec::<[Column<D::Id>; 8]>::new();
    for (link, expression) in linked.iter().zip(expressions) {
        let Some(slot) = link
            .as_ref()
            .and_then(|key| key.sole_variable_slot().flatten())
        else {
            return Ok(None);
        };
        // A repeated direct column can only be reached on an equal key.
        if columns.iter().any(|column| column.slot == slot) {
            continue;
        }
        let descending = matches!(expression, OrderExpression::Desc(_)) ^ reversed;
        let Some(column) = Column::new(ctx, rows, slot, descending)? else {
            return Ok(None);
        };
        columns.push(column);
    }
    let range = if reversed {
        rows.len() - page.end..rows.len() - page.start
    } else {
        page
    };
    // Trailing zero words compare equal. Keep the common one- and two-key
    // records dense without a separate code path for every wider layout.
    match columns.len() {
        1 => select_columns::<_, 1>(ctx, rows, &columns, range, reversed),
        2 => select_columns::<_, 2>(ctx, rows, &columns, range, reversed),
        3..=4 => select_columns::<_, 4>(ctx, rows, &columns, range, reversed),
        5..=8 => select_columns::<_, 8>(ctx, rows, &columns, range, reversed),
        _ => Ok(None),
    }
}

fn select_columns<D: DatasetView + Sync, const WIDTH: usize>(
    ctx: &EvalCtx<'_, D>,
    rows: &RowBag<D::Id>,
    columns: &[Column<D::Id>],
    page: Range<usize>,
    reversed: bool,
) -> Result<Option<AdmittedVec<usize>>, EvalError> {
    let keep = page.end;
    let capacity = if keep == 1 {
        0 // The boundary itself holds the winner.
    } else {
        keep.saturating_mul(2).min(rows.len())
    };
    #[cfg(test)]
    let comparisons = std::cell::Cell::new(0usize);
    #[cfg(test)]
    let mut admissions = 0;
    #[cfg(test)]
    let mut projections = 0;
    let mut compare = |left: &([u64; WIDTH], usize), right: &([u64; WIDTH], usize)| {
        #[cfg(test)]
        {
            comparisons.set(comparisons.get() + 1);
        }
        left.cmp(right)
    };
    let mut ranks = AdmittedVec::with_capacity(capacity, &ctx.growth)?;
    let mut boundary: Option<([u64; WIDTH], usize)> = None;
    let orient = |ordinal: usize| if reversed { !ordinal } else { ordinal };
    'rows: for (ordinal, row) in rows.iter().enumerate() {
        let mut keys = [0; WIDTH];
        for (index, column) in columns.iter().enumerate() {
            let Some(SolutionTerm::Existing(id)) = row[column.slot] else {
                return Ok(None);
            };
            let Some(value) = ctx
                .dataset
                .with_term(id, |term| column.encode(term))
                .map_err(|error| ctx.workspace.source_error(error))?
            else {
                return Ok(None);
            };
            #[cfg(test)]
            {
                projections += 1;
            }
            // Once the first key loses, no later variable can rescue the
            // candidate. Such keys need neither a read nor an encoding proof.
            if WIDTH > 1 && index == 0 && boundary.is_some_and(|worst| value > worst.0[0]) {
                #[cfg(test)]
                {
                    comparisons.set(comparisons.get() + 1);
                }
                continue 'rows;
            }
            keys[index] = value;
        }
        let candidate = (keys, orient(ordinal));
        if boundary
            .as_ref()
            .is_some_and(|worst| !compare(&candidate, worst).is_lt())
        {
            continue;
        }
        #[cfg(test)]
        {
            admissions += 1;
        }
        if keep == 1 {
            boundary = Some(candidate);
            continue;
        }
        ranks.push_reserved(candidate);
        if capacity == rows.len() {
            continue;
        }
        if ranks.len() == keep {
            boundary = ranks.iter().copied().max_by(&mut compare);
        } else if ranks.len() == capacity {
            let (_, worst, _) = ranks
                .as_mut_slice()
                .select_nth_unstable_by(keep - 1, &mut compare);
            boundary = Some(*worst);
            ranks.truncate(keep);
        }
    }
    let mut selected = if keep == 1 {
        boundary.as_mut_slice()
    } else {
        ranks.as_mut_slice()
    };
    // Near-full output gains little from partitioning and can lose an
    // existing ordered run. The entire input is already in the buffer.
    if page.len() > rows.len() - rows.len() / 8 {
        selected.sort_unstable_by(&mut compare);
        selected = &mut selected[page.clone()];
    } else {
        if selected.len() > keep {
            selected.select_nth_unstable_by(keep - 1, &mut compare);
            selected = &mut selected[..keep];
        }
        if page.start != 0 {
            selected.select_nth_unstable_by(page.start, &mut compare);
            selected = &mut selected[page.start..];
        }
        selected.sort_unstable_by(&mut compare);
    }
    if reversed {
        selected.reverse();
    }
    let mut order = AdmittedVec::with_capacity(page.len(), &ctx.growth)?;
    for &(_, ordinal) in selected.iter() {
        order.push_reserved(orient(ordinal));
    }
    #[cfg(test)]
    {
        super::ORDER_WINDOW_WORK.with(|work| {
            let (windows, previous, projected) = work.get();
            work.set((
                windows + 1,
                previous + comparisons.get(),
                projected + projections,
            ));
        });
        ADMISSIONS.with(|work| work.set((admissions, admissions - keep)));
    }
    Ok(Some(order))
}

#[cfg(test)]
std::thread_local! {
    pub(super) static ADMISSIONS: std::cell::Cell<(usize, usize)> =
        const { std::cell::Cell::new((0, 0)) };
}

#[cfg(test)]
mod tests {
    use crate::NativeSparqlEngine;
    use purrdf_core::{RdfDatasetBuilder, RdfLiteral, SparqlEngine, SparqlRequest, SparqlResult};

    /// Packed ranks must preserve equal numeric spellings, suffix ties,
    /// mixed directions and cycles in the selected destination range. A late
    /// outlier must discard all speculative ranks before any row can move.
    #[test]
    fn order_window_direct_columns_match_full_slices_and_fall_back_on_outliers() {
        let engine = NativeSparqlEngine::new();
        for outlier in [false, true] {
            let mut builder = RdfDatasetBuilder::new();
            let predicate = builder.intern_iri("https://example.org/rank").unwrap();
            for i in 0..256 {
                let suffix = if outlier && i == 207 {
                    "outside-the-prefix".to_owned()
                } else {
                    format!("{i:03}")
                };
                let subject = builder
                    .intern_iri(&format!("https://example.org/{suffix}"))
                    .unwrap();
                let lexical = match i {
                    207 if outlier => "9223372036854775808".to_owned(),
                    1 => i64::MIN.to_string(),
                    2 => i64::MAX.to_string(),
                    3 => "-0".to_owned(),
                    _ => (i * 7 % 19 - 9).to_string(),
                };
                let key = builder
                    .intern_literal(RdfLiteral::typed(
                        lexical,
                        purrdf_xsd::datatype::XSD_INTEGER,
                    ))
                    .unwrap();
                builder.push_quad(subject, predicate, key, None).unwrap();
            }
            let dataset = builder.freeze().unwrap();
            let run = |query: &str| {
                let result = engine
                    .query(
                        &dataset,
                        SparqlRequest {
                            query,
                            base_iri: None,
                            substitutions: &[],
                        },
                    )
                    .unwrap();
                let SparqlResult::Solutions { rows, .. } = result else {
                    panic!("SELECT must produce solution rows")
                };
                rows
            };
            for keys in [
                "?key",
                "DESC(?row)",
                "DESC(?key) ?row",
                "?key DESC(?row) ?a ?b ?c ?d ?e ?f",
            ] {
                let bindings = if keys.contains("?a") {
                    "BIND(?key AS ?a) BIND(?row AS ?b) BIND(?key AS ?c)
                     BIND(?row AS ?d) BIND(?key AS ?e) BIND(?row AS ?f)"
                } else {
                    ""
                };
                let text = format!(
                    "SELECT * WHERE {{ ?row <https://example.org/rank> ?key {bindings} }} ORDER BY {keys}"
                );
                let full = run(&text);
                for (start, length) in [(0, 1), (3, 9), (64, 65), (0, 255), (235, 8), (255, 3)] {
                    super::ADMISSIONS.with(|counter| counter.set((0, 0)));
                    super::super::top_k::STREAM_WORK.with(|work| work.set((0, 0, 0)));
                    super::super::ORDER_WINDOW_WORK.with(|work| work.set((0, 0, 0)));
                    let page = run(&format!("{text} LIMIT {length} OFFSET {start}"));
                    assert_eq!(page, full[start..(start + length).min(256)]);
                    let (seen, admitted, retained) =
                        super::super::top_k::STREAM_WORK.with(std::cell::Cell::get);
                    let keep = (start + length).min(256 - start);
                    if bindings.is_empty() && keep <= 32 {
                        assert_eq!(seen, 256);
                        assert_eq!(retained, keep);
                        assert!((keep..=seen).contains(&admitted));
                        continue;
                    }
                    let (admissions, evictions) = super::ADMISSIONS.with(std::cell::Cell::get);
                    assert_eq!(admissions != 0, !outlier, "{keys} {start} {length}");
                    if !outlier {
                        let (_, comparisons, evaluations) =
                            super::super::ORDER_WINDOW_WORK.with(|work| work.replace((0, 0, 0)));
                        assert_eq!(admissions - evictions, (start + length).min(256 - start));
                        eprintln!(
                            "{keys} offset={start} limit={length} evaluations={evaluations} comparisons={comparisons} admissions={admissions} evictions={evictions}"
                        );
                    }
                }
            }
        }
    }
}
