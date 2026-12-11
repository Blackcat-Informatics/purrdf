// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Small-count suppression for the `shape` figures.
//!
//! A count of one to four prints as `"<5"`. Every printed count is also tied to others: a
//! total equals the sum of each of its breakdowns, and structural facts of an RDF 1.2 dataset
//! bound one count by others (a literal is the object of some statement, a parent is a blank
//! node, and so on). A reader who knows those ties can combine the printed figures, so the
//! figures are chosen together. Interval propagation rules out impossible values. A
//! bounded witness search must then exhibit concrete assignments that satisfy all
//! the modelled relations together. If it cannot, more figures are hidden.
//!
//! An exact count is a point, `"<5"` is `[1, 4]`, `"withheld"` is `[5, inf)` and `">=N"` is
//! `[N, inf)`. Each tie is a linear inequality over the counts, and an equality is two
//! inequalities. A hidden `"<5"` count is safe when its upper bound stays four and at least
//! three values remain possible for it, and a withheld or lower-bounded count when at least
//! two do.

/// A count below this prints as `"<5"` rather than exactly.
pub(crate) const SMALL_COUNT_THRESHOLD: u64 = 5;

/// No upper bound.
const INF: i128 = i128::MAX / 4;

/// The values a hidden `"<5"` count must keep possible.
const SMALL_KEEPS: u8 = 3;

/// The values a withheld or lower-bounded count must keep possible.
const LARGE_KEEPS: i128 = 2;

/// A printed count: exact, suppressed for being small, a lower bound, or withheld.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Count {
    Exact(u64),
    Small,
    AtLeast(u64),
    /// An exact count of at least the threshold, hidden so that the counts printed beside it
    /// do not pin a hidden one.
    Withheld,
    /// A count left out altogether, because no other form leaves a hidden count unpinned.
    Omitted,
}

impl Count {
    /// `count` as itself, or suppressed when it is one to four.
    pub(crate) const fn of(count: u64) -> Self {
        if count >= 1 && count < SMALL_COUNT_THRESHOLD {
            Self::Small
        } else {
            Self::Exact(count)
        }
    }

    pub(crate) const fn is_exact(self) -> bool {
        matches!(self, Self::Exact(_))
    }

    pub(crate) fn text(self) -> String {
        match self {
            Self::Exact(n) => n.to_string(),
            Self::Small => format!("\"<{SMALL_COUNT_THRESHOLD}\""),
            Self::AtLeast(n) => format!("\">={n}\""),
            Self::Withheld => "\"withheld\"".to_owned(),
            Self::Omitted => {
                "{\"status\":\"omitted\",\"reason\":\"small-counts-would-be-exposed\"}".to_owned()
            }
        }
    }

    /// The values the printed form allows.
    fn interval(self) -> (i128, i128) {
        match self {
            Self::Exact(n) => (i128::from(n), i128::from(n)),
            Self::Small => (1, i128::from(SMALL_COUNT_THRESHOLD) - 1),
            Self::Withheld => (i128::from(SMALL_COUNT_THRESHOLD), INF),
            Self::AtLeast(n) => (i128::from(n), INF),
            Self::Omitted => (1, INF),
        }
    }
}

fn exact_sum(cells: &[Count]) -> u64 {
    cells
        .iter()
        .map(|cell| match cell {
            Count::Exact(n) => *n,
            _ => 0,
        })
        .fold(0, u64::saturating_add)
}

/// One equation: the variable `total` is the sum of the variables `cells`.
#[derive(Clone)]
pub(crate) struct Sum {
    pub(crate) total: usize,
    pub(crate) cells: Vec<usize>,
}

/// One tie: the sum of `coefficient * variable` over `terms` is at most `limit`.
#[derive(Clone)]
pub(crate) struct Linear {
    terms: Vec<(i128, usize)>,
    limit: i128,
}

impl Linear {
    /// The tie `sum(lesser) + constant <= sum(greater)`, each side a list of
    /// `(coefficient, variable)`.
    pub(crate) fn at_most(
        lesser: &[(i128, usize)],
        constant: i128,
        greater: &[(i128, usize)],
    ) -> Self {
        let mut terms: Vec<(i128, usize)> = lesser.to_vec();
        terms.extend(greater.iter().map(|(c, v)| (-c, *v)));
        Self {
            terms,
            limit: -constant,
        }
    }
}

/// Every tie of `sums` as inequalities, followed by `ties`.
fn linearize(sums: &[Sum], ties: &[Linear]) -> Vec<Linear> {
    let mut all = Vec::new();
    for sum in sums {
        let cells: Vec<(i128, usize)> = sum.cells.iter().map(|&c| (1, c)).collect();
        all.push(Linear::at_most(&cells, 0, &[(1, sum.total)]));
        all.push(Linear::at_most(&[(1, sum.total)], 0, &cells));
    }
    all.extend(ties.iter().cloned());
    all
}

/// The interval each variable is confined to by every printed form and every tie, and whether
/// propagation reached its fixpoint within `passes`.
///
/// Each pass scans every tie once: it totals the least the whole sum can be and reads each
/// term's room from that total. A pass costs the number of terms over all ties, so the whole
/// costs at most `passes` times that.
fn derive(
    vars: &[(Count, u64)],
    constraints: &[Linear],
    passes: usize,
) -> (Vec<(i128, i128)>, bool) {
    let mut low: Vec<i128> = Vec::with_capacity(vars.len());
    let mut high: Vec<i128> = Vec::with_capacity(vars.len());
    for var in vars {
        let (l, h) = var.0.interval();
        low.push(l);
        high.push(h);
    }
    let mut converged = false;
    for _ in 0..passes {
        let mut changed = false;
        for constraint in constraints {
            // The least each term can contribute: a positive term at its lower bound and a
            // negative one at its upper bound, which is unbounded when that bound is open.
            let mut finite = 0_i128;
            let mut open = 0_usize;
            for &(a, v) in &constraint.terms {
                if a > 0 {
                    finite += a * low[v];
                } else if a < 0 {
                    if high[v] >= INF {
                        open += 1;
                    } else {
                        finite += a * high[v];
                    }
                }
            }
            for &(coefficient, variable) in &constraint.terms {
                if coefficient == 0 {
                    continue;
                }
                let (own_finite, own_open) = if coefficient > 0 {
                    (coefficient * low[variable], 0)
                } else if high[variable] >= INF {
                    (0, 1)
                } else {
                    (coefficient * high[variable], 0)
                };
                if open - own_open > 0 {
                    continue;
                }
                let bound = constraint.limit - (finite - own_finite);
                if coefficient > 0 {
                    let new_high = bound.div_euclid(coefficient);
                    if new_high < high[variable] {
                        high[variable] = new_high;
                        changed = true;
                    }
                } else {
                    let new_low = -bound.div_euclid(-coefficient);
                    if new_low > low[variable] {
                        low[variable] = new_low;
                        changed = true;
                    }
                }
            }
        }
        if !changed {
            converged = true;
            break;
        }
    }
    (low.into_iter().zip(high).collect(), converged)
}

/// The most passes propagation may take: a bound moves by at least one value per pass that
/// changes anything, and each of the `n` variables has at most a few useful moves.
fn pass_cap(variables: usize) -> usize {
    8 * (variables + 1)
}

/// Whether the figures pin `count` to fewer values than its printed form should leave.
fn pinned(count: Count, bound: (i128, i128)) -> bool {
    let values = bound.1.saturating_sub(bound.0).saturating_add(1);
    match count {
        Count::Exact(_) | Count::Omitted => false,
        Count::Small => {
            bound.1 < i128::from(SMALL_COUNT_THRESHOLD) - 1 || values < i128::from(SMALL_KEEPS)
        }
        Count::Withheld | Count::AtLeast(_) => values < LARGE_KEEPS,
    }
}

/// The variable locations for the maximum number of distinct ordinary quad rows.
#[derive(Clone, Copy)]
pub(crate) struct RowCapacity {
    pub(crate) quads: usize,
    pub(crate) iris: usize,
    pub(crate) blanks: usize,
    pub(crate) literals: usize,
    pub(crate) triples: usize,
    pub(crate) graphs: usize,
}

impl RowCapacity {
    pub(crate) fn maximum(self, values: &[u64]) -> u64 {
        // An asserted subject is an IRI or blank node, a predicate is an IRI,
        // and the object may additionally be a literal or triple term. The
        // graph is either named or the default.
        let subjects = values[self.iris].saturating_add(values[self.blanks]);
        let objects = subjects
            .saturating_add(values[self.literals])
            .saturating_add(values[self.triples]);
        subjects
            .saturating_mul(values[self.iris])
            .saturating_mul(objects)
            .saturating_mul(values[self.graphs].saturating_add(1))
    }
}

// A witness attempt has a fixed number of repairs and a fixed stack bound.
// Neither budget depends on an input count or the size of its interval.
const WITNESS_WORK: usize = 48;
const WITNESS_DEPTH: usize = 8;

struct Witness<'a> {
    bounds: &'a [(i128, i128)],
    constraints: &'a [Linear],
    rows: Option<RowCapacity>,
}

impl Witness<'_> {
    fn permits(&self, index: usize, value: u64) -> bool {
        let (low, high) = self.bounds[index];
        (low..=high).contains(&i128::from(value))
    }

    fn prove(&self, values: &mut [u64], index: usize, candidate: u64) -> bool {
        if !self.permits(index, candidate) {
            return false;
        }
        let original = std::mem::replace(&mut values[index], candidate);
        let mut locked = [index; WITNESS_DEPTH];
        let mut remaining = WITNESS_WORK;
        let result = self.repair(values, &mut locked, 1, &mut remaining);
        values[index] = original;
        result
    }

    fn repair(
        &self,
        values: &mut [u64],
        locked: &mut [usize; WITNESS_DEPTH],
        depth: usize,
        remaining: &mut usize,
    ) -> bool {
        if *remaining == 0 {
            return false;
        }
        *remaining -= 1;
        for tie in self.constraints {
            let total = tie
                .terms
                .iter()
                .try_fold(0_i128, |sum, &(coefficient, index)| {
                    sum.checked_add(coefficient.checked_mul(i128::from(values[index]))?)
                });
            let Some(total) = total else {
                return false;
            };
            if total > tie.limit {
                let Some(excess) = total.checked_sub(tie.limit) else {
                    return false;
                };
                return self.repair_linear(tie, excess, values, locked, depth, remaining);
            }
        }
        if let Some(rows) = self.rows
            && values[rows.quads] > rows.maximum(values)
        {
            return self.repair_rows(rows, values, locked, depth, remaining);
        }
        true
    }

    fn repair_linear(
        &self,
        tie: &Linear,
        excess: i128,
        values: &mut [u64],
        locked: &mut [usize; WITNESS_DEPTH],
        depth: usize,
        remaining: &mut usize,
    ) -> bool {
        for &(coefficient, index) in &tie.terms {
            if coefficient == 0 {
                continue;
            }
            let units = 1 + (excess - 1) / coefficient.abs();
            let current = i128::from(values[index]);
            let (low, high) = self.bounds[index];
            let value = if coefficient > 0 {
                current.saturating_sub(units).max(low)
            } else {
                current.saturating_add(units).min(high)
            };
            let Ok(value) = u64::try_from(value) else {
                continue;
            };
            if self.try_value(index, value, values, locked, depth, remaining) {
                return true;
            }
        }
        false
    }

    fn repair_rows(
        &self,
        rows: RowCapacity,
        values: &mut [u64],
        locked: &mut [usize; WITNESS_DEPTH],
        depth: usize,
        remaining: &mut usize,
    ) -> bool {
        let required = values[rows.quads];
        let maximum = rows.maximum(values);
        let minimum = u64::try_from(self.bounds[rows.quads].0).unwrap_or(0);
        if self.try_value(
            rows.quads,
            maximum.max(minimum),
            values,
            locked,
            depth,
            remaining,
        ) {
            return true;
        }
        for index in [
            rows.iris,
            rows.blanks,
            rows.literals,
            rows.triples,
            rows.graphs,
        ] {
            let original = values[index];
            let mut high = u64::try_from(self.bounds[index].1).unwrap_or(u64::MAX);
            if high <= original || locked[..depth].contains(&index) {
                continue;
            }
            // Find the first value that repairs this bound, or the best contribution
            // of this variable when the remaining dimensions must change as well.
            let mut low = original + 1;
            while low < high {
                let mid = low.midpoint(high);
                values[index] = mid;
                if rows.maximum(values) >= required {
                    high = mid;
                } else {
                    low = mid + 1;
                }
            }
            values[index] = original;
            if self.try_value(index, high, values, locked, depth, remaining) {
                return true;
            }
        }
        false
    }

    fn try_value(
        &self,
        index: usize,
        value: u64,
        values: &mut [u64],
        locked: &mut [usize; WITNESS_DEPTH],
        depth: usize,
        remaining: &mut usize,
    ) -> bool {
        if depth == WITNESS_DEPTH
            || *remaining == 0
            || locked[..depth].contains(&index)
            || value == values[index]
            || !self.permits(index, value)
        {
            return false;
        }
        locked[depth] = index;
        let original = std::mem::replace(&mut values[index], value);
        let result = self.repair(values, locked, depth + 1, remaining);
        values[index] = original;
        result
    }
}

/// Return the first count that lacks enough concrete alternative assignments.
///
/// The measured assignment is feasible. For each reported bucket, a probe
/// locks another value for that count and searches for a joint assignment
/// under the same printed bounds. Exhaustion is not evidence of feasibility.
fn uncertified(
    vars: &[(Count, u64)],
    bounds: &[(i128, i128)],
    constraints: &[Linear],
    rows: Option<RowCapacity>,
) -> Option<usize> {
    let mut values = vars.iter().map(|var| var.1).collect::<Vec<_>>();
    let witness = Witness {
        bounds,
        constraints,
        rows,
    };
    vars.iter()
        .enumerate()
        .position(|(index, &(count, truth))| match count {
            Count::Exact(_) | Count::Omitted => false,
            Count::Small => {
                let top = SMALL_COUNT_THRESHOLD - 1;
                if truth != top && !witness.prove(&mut values, index, top) {
                    return true;
                }
                let established = 1 + usize::from(truth != top);
                let needed = usize::from(SMALL_KEEPS) - established;
                let extra = (1..top)
                    .filter(|&value| value != truth && witness.prove(&mut values, index, value))
                    .take(needed)
                    .count();
                extra < needed
            }
            Count::AtLeast(_) | Count::Withheld => !(1..=4).any(|distance| {
                truth
                    .checked_add(distance)
                    .into_iter()
                    .chain(truth.checked_sub(distance))
                    .any(|value| witness.prove(&mut values, index, value))
            }),
        })
}

/// Hide the exact count `variable`: a small one as `"<5"` and any other as withheld.
fn hide(vars: &mut [(Count, u64)], variable: usize) {
    vars[variable].0 = if vars[variable].1 < SMALL_COUNT_THRESHOLD {
        Count::Small
    } else {
        Count::Withheld
    };
}

/// Choose how every variable prints so that no hidden one is pinned.
///
/// Each variable is its printed form and its true value; a variable in `fixed` keeps the form
/// it was given. Totals start as exact when every cell of every breakdown is exact and as the
/// lower bound the exact cells give otherwise; then exact non-zero counts are hidden, smallest
/// first and nearest the pinned count first, until no hidden count is pinned. Only the
/// variables in `candidates` may be hidden when it is given.
///
/// A count that cannot be hidden by any other form is left out (`Count::Omitted`), which
/// confines it to nothing; once every non-zero count is hidden or left out no tie can pin one, so
/// the search ends with nothing pinned whenever every variable may change. It returns `false`
/// only when a restriction (`fixed`, `candidates`) leaves a pinned count that cannot be changed,
/// and a caller that gets `false` must not print the figures as they stand.
#[must_use]
pub(crate) fn suppress(
    vars: &mut [(Count, u64)],
    sums: &[Sum],
    ties: &[Linear],
    fixed: &[usize],
    candidates: Option<&[usize]>,
    rows: Option<RowCapacity>,
) -> bool {
    suppress_within(
        vars,
        sums,
        ties,
        fixed,
        candidates,
        pass_cap(vars.len()),
        rows,
    )
}

/// [`suppress`] with propagation limited to `passes` per search step. A step whose propagation
/// does not reach its fixpoint is unsafe, since the intervals it gives are looser than a
/// reader's, so it leaves a hidden count out instead of trusting them.
fn suppress_within(
    vars: &mut [(Count, u64)],
    sums: &[Sum],
    ties: &[Linear],
    fixed: &[usize],
    candidates: Option<&[usize]>,
    passes: usize,
    rows: Option<RowCapacity>,
) -> bool {
    let mut settled: Vec<usize> = fixed.to_vec();
    for sum in sums.iter().rev() {
        if settled.contains(&sum.total) {
            continue;
        }
        settled.push(sum.total);
        let parts: Vec<Vec<Count>> = sums
            .iter()
            .filter(|other| other.total == sum.total)
            .map(|other| other.cells.iter().map(|&c| vars[c].0).collect())
            .collect();
        let truth = vars[sum.total].1;
        vars[sum.total].0 = if (1..SMALL_COUNT_THRESHOLD).contains(&truth) {
            Count::Small
        } else if parts.iter().flatten().all(|cell| cell.is_exact()) {
            Count::of(truth)
        } else {
            Count::AtLeast(
                parts
                    .iter()
                    .map(|cells| exact_sum(cells))
                    .max()
                    .unwrap_or(0),
            )
        };
    }
    let constraints = linearize(sums, ties);
    for _ in 0..=2 * vars.len() {
        let (bounds, converged) = derive(vars, &constraints, passes);
        let violation = if converged {
            (0..vars.len())
                .find(|&i| pinned(vars[i].0, bounds[i]))
                .or_else(|| uncertified(vars, &bounds, &constraints, rows))
        } else {
            // Not at a fixpoint: no interval can be trusted, so leave a hidden count out.
            (0..vars.len()).find(|&i| !matches!(vars[i].0, Count::Exact(_) | Count::Omitted))
        };
        let Some(violation) = violation else {
            return converged;
        };
        let hideable = |c: usize| {
            candidates.is_none_or(|only| only.contains(&c))
                && matches!(vars[c].0, Count::Exact(n) if n > 0)
        };
        let nearest = |from: &mut dyn Iterator<Item = &Linear>| {
            from.flat_map(|constraint| constraint.terms.iter().map(|term| term.1))
                .filter(|&c| hideable(c))
                .min_by_key(|&c| vars[c].1)
        };
        let Some(cell) = nearest(
            &mut constraints
                .iter()
                .filter(|c| c.terms.iter().any(|term| term.1 == violation)),
        )
        .or_else(|| nearest(&mut constraints.iter()))
        .or_else(|| {
            (0..vars.len())
                .filter(|&c| hideable(c))
                .min_by_key(|&c| vars[c].1)
        }) else {
            // Nothing exact is left to hide: leave the pinned count itself out.
            if fixed.contains(&violation)
                || !candidates.is_none_or(|only| only.contains(&violation))
            {
                return false;
            }
            vars[violation].0 = Count::Omitted;
            continue;
        };
        hide(vars, cell);
    }
    let (bounds, converged) = derive(vars, &constraints, passes);
    converged
        && !(0..vars.len()).any(|i| pinned(vars[i].0, bounds[i]))
        && uncertified(vars, &bounds, &constraints, rows).is_none()
}

/// Choose how every variable prints, whatever the ties: [`suppress`], and if that cannot reach a
/// state with nothing pinned (propagation never settles), leave out every count that is not
/// zero, which no tie can pin.
pub(crate) fn suppress_everywhere(
    vars: &mut [(Count, u64)],
    sums: &[Sum],
    ties: &[Linear],
    rows: RowCapacity,
) {
    suppress_everywhere_within(vars, sums, ties, pass_cap(vars.len()), Some(rows));
}

/// [`suppress_everywhere`] with propagation limited to `passes`.
fn suppress_everywhere_within(
    vars: &mut [(Count, u64)],
    sums: &[Sum],
    ties: &[Linear],
    passes: usize,
    rows: Option<RowCapacity>,
) {
    if !suppress_within(vars, sums, ties, &[], None, passes, rows) {
        for var in vars.iter_mut() {
            if !matches!(var.0, Count::Exact(0)) {
                var.0 = Count::Omitted;
            }
        }
    }
}

/// The interval each variable is confined to by everything printed, where propagation reached
/// its fixpoint; none otherwise.
pub(crate) fn confined(
    vars: &[(Count, u64)],
    sums: &[Sum],
    ties: &[Linear],
) -> Vec<(Option<u64>, Option<u64>)> {
    let (bounds, converged) = derive(vars, &linearize(sums, ties), pass_cap(vars.len()));
    bounds
        .into_iter()
        .map(|(low, high)| {
            if !converged {
                return (None, None);
            }
            (
                u64::try_from(low).ok(),
                (high < INF).then(|| u64::try_from(high).ok()).flatten(),
            )
        })
        .collect()
}

impl Linear {
    /// This tie with its limit replaced.
    #[cfg(test)]
    fn with_limit(mut self, limit: i128) -> Self {
        self.limit = limit;
        self
    }

    /// Whether the tie holds for `values` (the true count of each variable).
    #[cfg(test)]
    pub(crate) fn holds(&self, values: &[u64]) -> bool {
        self.terms
            .iter()
            .map(|&(coefficient, variable)| coefficient * i128::from(values[variable]))
            .sum::<i128>()
            <= self.limit
    }
}

#[cfg(test)]
mod tests {
    use super::{
        Count, Linear, Sum, derive, pinned, suppress, suppress_everywhere_within, suppress_within,
    };

    /// Two breakdowns of ten literals leave neither the hidden length bin nor the withheld
    /// integer count recoverable, and a literal count bounded by the statements that hold
    /// them is hidden rather than printed beside them.
    #[test]
    fn ties_between_printed_counts_do_not_pin_a_hidden_count() {
        // literals 6; statements 6; length bins 1 and 5; datatype cell integer 6.
        let mut vars = vec![
            (Count::of(6), 6),
            (Count::of(6), 6),
            (Count::of(1), 1),
            (Count::of(5), 5),
            (Count::of(6), 6),
        ];
        let sums = [
            Sum {
                total: 0,
                cells: vec![2, 3],
            },
            Sum {
                total: 0,
                cells: vec![4],
            },
        ];
        // literals <= statements
        let ties = [Linear::at_most(&[(1, 0)], 0, &[(1, 1)])];
        assert!(suppress(&mut vars, &sums, &ties, &[], None, None));
        let constraints = super::linearize(&sums, &ties);
        let (bounds, _) = derive(&vars, &constraints, super::pass_cap(vars.len()));
        for (index, var) in vars.iter().enumerate() {
            assert!(!pinned(var.0, bounds[index]), "{index}");
        }
        assert_eq!(vars[2].0, Count::Small);
    }

    /// Propagation that has not settled is not trusted: with too few passes the hidden counts
    /// are left out and the search reports failure, `suppress_everywhere` then leaves every
    /// non-zero count out, and with enough passes the same system keeps its withheld count.
    #[test]
    fn unsettled_propagation_leaves_counts_out_and_settled_propagation_keeps_them() {
        let system = || {
            vec![
                (Count::Withheld, 7),
                (Count::Small, 3),
                (Count::Exact(0), 0),
            ]
        };
        // x <= 10, so propagation changes a bound and needs a second pass to see it settle
        let ties = [Linear::at_most(&[(1, 0)], 0, &[]).with_limit(10)];
        let mut hurried = system();
        assert!(!suppress_within(
            &mut hurried,
            &[],
            &ties,
            &[],
            None,
            1,
            None
        ));
        assert_eq!(hurried[0].0, Count::Omitted);
        assert_eq!(hurried[1].0, Count::Omitted);
        let mut everywhere = system();
        suppress_everywhere_within(&mut everywhere, &[], &ties, 1, None);
        assert_eq!(everywhere[0].0, Count::Omitted);
        assert_eq!(everywhere[2].0, Count::Exact(0));
        let mut settled = system();
        assert!(suppress(&mut settled, &[], &ties, &[], None, None));
        assert_eq!(settled[0].0, Count::Withheld);
        let mut full = system();
        let passes = super::pass_cap(full.len());
        suppress_everywhere_within(&mut full, &[], &ties, passes, None);
        assert_eq!(full[0].0, Count::Withheld);
    }
}
