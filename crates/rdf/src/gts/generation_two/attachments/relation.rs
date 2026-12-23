// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Binary fold relations retain the source order for every binding mask.

use std::ops::Range;
use std::sync::Arc;

use purrdf_core::TermValue;
use purrdf_lex::allocation::{Memory, Resident, StorageError};
use purrdf_sparql_eval::{
    AdmittedPfRow, BindingPattern, EvalError, NativeFnContext, PfArgs, PfArity, PfCursor, PfRow,
    PropertyFunction, Volatility, WorkspaceCapability, WorkspaceCursor, WorkspaceTerm,
};

const ARITY: PfArity = PfArity::new(1, 1);

struct Rows {
    pairs: Vec<[TermValue; 2]>,
    orders: Option<[Vec<usize>; 2]>,
}

pub(super) struct Relation {
    rows: Arc<Rows>,
    modes: [BindingPattern; 1],
}

impl Relation {
    pub(super) fn build(
        pairs: Vec<[TermValue; 2]>,
        indexed: bool,
        memory: &mut Memory<'_, Resident>,
    ) -> Result<Self, StorageError> {
        let orders = if indexed {
            let mut orders = [Vec::new(), Vec::new()];
            for (slot, order) in orders.iter_mut().enumerate() {
                memory.reserve(order, pairs.len())?;
                order.extend(0..pairs.len());
                purrdf_lex::walk::try_sort_unstable_by(order, |&a, &b| {
                    pairs[a][slot]
                        .try_cmp_with_memory(&pairs[b][slot], memory)
                        .map(|order| order.then(a.cmp(&b)))
                })?;
            }
            Some(orders)
        } else {
            None
        };
        Ok(Self {
            rows: Arc::new(Rows { pairs, orders }),
            modes: [ARITY.all_free_mode()],
        })
    }
}

impl PropertyFunction for Relation {
    fn volatility(&self) -> Volatility {
        Volatility::Stable
    }

    fn arity(&self) -> PfArity {
        ARITY
    }

    fn modes(&self) -> &[BindingPattern] {
        &self.modes
    }

    fn rows_per_invocation(&self, _: BindingPattern) -> u64 {
        self.rows.pairs.len() as u64
    }

    fn open<'a>(
        &self,
        args: &PfArgs<'_>,
        ceiling: Option<u64>,
    ) -> Result<Box<dyn PfCursor + 'a>, EvalError>
    where
        Self: 'a,
    {
        self.open_admitted(args, ceiling, WorkspaceCapability::resident())?
            .into_resident()
    }

    fn open_admitted<'a>(
        &self,
        args: &PfArgs<'_>,
        ceiling: Option<u64>,
        workspace: WorkspaceCapability,
    ) -> Result<WorkspaceCursor<'a>, EvalError>
    where
        Self: 'a,
    {
        if args.arity() != ARITY {
            return Err(EvalError::function(
                "a GTS attachment relation takes one term on each side",
            ));
        }
        let mut cursor = Cursor {
            rows: Arc::clone(&self.rows),
            workspace: workspace.clone(),
            range: 0..self.rows.pairs.len(),
            order: None,
            residual: [None, None],
            remaining: ceiling.unwrap_or(u64::MAX),
            work: 0,
        };
        for (slot, value) in args.flattened().enumerate() {
            let Some(value) = value else { continue };
            if let Some(orders) = &self.rows.orders
                && cursor.order.is_none()
            {
                let order = &orders[slot];
                let mut fence = |upper: bool| {
                    let mut lo = 0;
                    let mut hi = order.len();
                    while lo < hi {
                        let at = lo + (hi - lo) / 2;
                        cursor.work += 1;
                        let cmp = workspace.terms_cmp(&self.rows.pairs[order[at]][slot], value)?;
                        if cmp.is_lt() || (upper && cmp.is_eq()) {
                            lo = at + 1;
                        } else {
                            hi = at;
                        }
                    }
                    Ok::<_, EvalError>(lo)
                };
                cursor.range = fence(false)?..fence(true)?;
                cursor.order = Some(slot);
            } else {
                cursor.residual[slot] = Some(workspace.clone_term(value)?);
            }
        }
        WorkspaceCursor::new(cursor, &workspace, "GTS attachment cursor")
    }
}

struct Cursor {
    rows: Arc<Rows>,
    workspace: WorkspaceCapability,
    range: Range<usize>,
    order: Option<usize>,
    residual: [Option<WorkspaceTerm>; 2],
    remaining: u64,
    work: u64,
}

impl Cursor {
    fn pull(
        &mut self,
        meter: Option<&NativeFnContext<'_>>,
    ) -> Result<Option<AdmittedPfRow>, EvalError> {
        if self.remaining == 0 {
            return Ok(None);
        }
        for at in self.range.by_ref() {
            if let Some(context) = meter {
                if context.charge_work(1).is_err() {
                    return Err(EvalError::WorkspaceStopped);
                }
            } else {
                self.work += 1;
            }
            let index = match (&self.rows.orders, self.order) {
                (Some(orders), Some(slot)) => orders[slot][at],
                _ => at,
            };
            let pair = &self.rows.pairs[index];
            let matches = |slot: usize| match &self.residual[slot] {
                Some(value) => self.workspace.terms_equal(&pair[slot], value),
                None => Ok(true),
            };
            if matches(0)? && matches(1)? {
                self.remaining -= 1;
                let row = [
                    self.workspace.clone_term(&pair[0])?,
                    self.workspace.clone_term(&pair[1])?,
                ];
                return AdmittedPfRow::from_terms(row.into_iter(), &self.workspace).map(Some);
            }
        }
        Ok(None)
    }
}

impl PfCursor for Cursor {
    fn next(&mut self) -> Result<Option<PfRow>, EvalError> {
        self.next_admitted()?
            .map(AdmittedPfRow::try_into_resident)
            .transpose()
    }

    fn next_metered(&mut self, context: &NativeFnContext<'_>) -> Result<Option<PfRow>, EvalError> {
        self.pull(Some(context))?
            .map(AdmittedPfRow::try_into_resident)
            .transpose()
    }

    fn next_admitted(&mut self) -> Result<Option<AdmittedPfRow>, EvalError> {
        self.pull(None)
    }

    fn next_admitted_metered(
        &mut self,
        context: &NativeFnContext<'_>,
    ) -> Result<Option<AdmittedPfRow>, EvalError> {
        self.pull(Some(context))
    }

    // One unit per fence comparison or candidate row inspected.
    fn take_work(&mut self) -> u64 {
        core::mem::take(&mut self.work)
    }
}
