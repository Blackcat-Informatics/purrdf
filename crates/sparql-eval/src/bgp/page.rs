// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Final BGP expansion for an unobserved ordered page. Keep the planner,
//! interior bags, and ordinary/virtual probe order of the unsliced query.

use super::{
    BgpPreparation, CompiledPattern, EvalCtx, EvalError, Expansion, ExpansionInput,
    ExpansionSource, GraphScope, Pos, QuadIds, RetainedRow, SolutionSeq, SolutionTerm,
    TriplePattern, compile_bgp, prepare_compiled_bgp, statement_layer, subject_merge,
};
use crate::modifier::top_k::{Selection, TopK};
use purrdf_core::{DatasetView, ViewTermId};
use purrdf_sparql_algebra::OrderExpression;
use std::ops::ControlFlow;

pub(crate) fn select_page<D: DatasetView + Sync>(
    patterns: &[TriplePattern],
    expressions: &[OrderExpression],
    page: (usize, usize),
    ctx: &EvalCtx<'_, D>,
) -> Result<Option<SolutionSeq<D::Id>>, EvalError> {
    if !matches!(
        ctx.active_dataset.scope_for(ctx.active_graph),
        GraphScope::One(_)
    ) {
        return Ok(None);
    }
    // Each statement yields at most one solution of a single unseeded
    // pattern. A join can multiply statements, so it has no such bound.
    let upper = if patterns.len() == 1 {
        ctx.dataset
            .source_statement_count()
            .map_err(|err| ctx.workspace.source_error(err))?
            .and_then(|n| usize::try_from(n).ok())
    } else {
        None
    };
    let Some(selection) = Selection::for_page(page, upper) else {
        return Ok(None);
    };
    if patterns.len() == 1 && selection.prefers_compact(expressions) {
        return Ok(None);
    }
    let program = compile_bgp(patterns, None, true, ctx)?;
    let Some(compiled) = &program.compiled else {
        return Ok(None);
    };
    if !compiled.iter().all(CompiledPattern::is_flat) {
        return Ok(None);
    }
    let Some(mut top) = TopK::new(&program.working, expressions, selection, ctx)? else {
        return Ok(None);
    };
    let mut order = None;
    if let Some(mut cursor) = subject_merge::start(&program, ctx, &mut order)? {
        while let Some(row) =
            cursor.next_matching(&program, ctx, |prefix| top.dominated(prefix, ctx))?
        {
            top.offer(&row, ctx)?;
        }
    } else {
        let stage = match prepare_compiled_bgp(&program, None, order, None, true, ctx)? {
            BgpPreparation::Complete(empty) => return Ok(Some(empty)),
            BgpPreparation::Final(stage) => stage,
        };
        let pattern = &compiled[stage.pattern];
        let mut cells: Option<super::Solution<D::Id>> = None;
        for row in &stage.rows {
            if compiled.len() > 1 && top.dominated(row, ctx)? {
                continue;
            }
            let input = ExpansionInput {
                pattern,
                row,
                scope: &stage.scope,
                plan: stage.plan,
                reifies: stage.reifies_id,
                unit_driven: true,
                windowed: false,
            };
            let mut expansion = Expansion::new(&input, ctx)?;
            let scratch = match &mut cells {
                Some(cells) => cells,
                None => cells.insert(RetainedRow::resident_copy(row)?),
            };
            let mut offer = |quad| {
                scratch.copy_from_slice(row);
                if bind_flat(pattern, &quad, scratch) {
                    top.offer(scratch, ctx)?;
                }
                Ok::<_, EvalError>(())
            };
            while let Some(source) = expansion.source(&input, ctx) {
                match source {
                    ExpansionSource::Ordinary {
                        plan: Some(plan),
                        bounds: [s, p, o],
                        graph,
                    } => {
                        ctx.dataset
                            .quads_for_pattern_with_plan(&plan, s, p, o, graph)
                            .try_for_each(&mut offer)?;
                    }
                    ExpansionSource::Virtual(probe) => {
                        let mut result = Ok(());
                        statement_layer::visit_quads_range(ctx.dataset, probe, None, |quad| {
                            result = offer(quad);
                            if result.is_err() {
                                ControlFlow::Break(())
                            } else {
                                ControlFlow::Continue(())
                            }
                        });
                        result?;
                    }
                    _ => {
                        return Err(EvalError::internal(
                            "ordered leaf lost its single-graph probe",
                        ));
                    }
                }
            }
        }
    }
    program.project(top.finish(ctx)?, &ctx.growth).map(Some)
}

/// The caller supplies a scratch copy of the driver. Repeated slots must
/// agree, including on virtual statements that still need residual checks.
#[inline]
pub(super) fn bind_flat<I: ViewTermId>(
    cp: &CompiledPattern<I>,
    quad: &QuadIds<I>,
    out: &mut [Option<SolutionTerm<I>>],
) -> bool {
    for (pos, id) in [(&cp.s, quad.s), (&cp.p, quad.p), (&cp.o, quad.o)] {
        #[cfg(test)]
        crate::expr::exists_work::note_pattern_binding();
        match pos {
            Pos::Slot(col) => {
                let value = SolutionTerm::Existing(id);
                if out[*col].is_some_and(|existing| existing != value) {
                    return false;
                }
                out[*col] = Some(value);
            }
            Pos::Bound(want) if *want != id => return false,
            Pos::Bound(_) => {}
            Pos::Triple(_) => unreachable!("flat pattern"),
        }
    }
    true
}
