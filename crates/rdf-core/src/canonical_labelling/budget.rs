// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The labelling credit of a read and the debits made against it.
//!
//! A read holds one remaining value of the labelling credit. The engine debits
//! it at the events of the labelling debit schedule, each debit before the
//! operation it measures, and polls the caller's signal immediately before each
//! debit. A debit above the remaining value fails and spends nothing. No debit
//! changes a label, a digest, a map or a record: the credit decides whether a
//! run completes and nothing else.

use std::cell::Cell;

use crate::StopSignal;
use crate::governor::is_stopped;

/// Why a debit did not succeed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Spent {
    /// The charge exceeds the remaining credit.
    Exhausted,
    /// The caller's signal was observed at the point of the debit.
    Cancelled,
}

/// The remaining labelling credit of a read, and the caller's signal.
pub(crate) struct Meter<'a> {
    remaining: Cell<u64>,
    stop: Option<&'a dyn StopSignal>,
}

impl<'a> Meter<'a> {
    /// A meter holding `credit` units.
    pub(crate) const fn new(credit: u64, stop: Option<&'a dyn StopSignal>) -> Self {
        Self {
            remaining: Cell::new(credit),
            stop,
        }
    }

    /// The credit still unspent.
    pub(crate) fn remaining(&self) -> u64 {
        self.remaining.get()
    }

    /// Debit `units`. The signal is observed first, so a signal observed at the
    /// point of a failing debit is a cancellation. A charge of zero never
    /// fails.
    pub(crate) fn debit(&self, units: u128) -> Result<(), Spent> {
        if is_stopped(self.stop) {
            return Err(Spent::Cancelled);
        }
        match u64::try_from(units) {
            Ok(units) if units <= self.remaining.get() => {
                self.remaining.set(self.remaining.get() - units);
                Ok(())
            }
            _ => Err(Spent::Exhausted),
        }
    }
}

/// The debits of one run of a component: the meter, if the read has one, and
/// the sum of what this run debited through it.
pub(crate) struct Debits<'a> {
    meter: Option<&'a Meter<'a>>,
    spent: u128,
}

impl<'a> Debits<'a> {
    pub(crate) const fn new(meter: Option<&'a Meter<'a>>) -> Self {
        Self { meter, spent: 0 }
    }

    /// Whether the read is metered, so that a size is worth computing.
    pub(crate) const fn metered(&self) -> bool {
        self.meter.is_some()
    }

    /// Debit `units`, and count them in [`Self::spent`].
    pub(crate) fn debit(&mut self, units: u128) -> Result<(), Spent> {
        if let Some(meter) = self.meter {
            meter.debit(units)?;
            self.spent = self.spent.saturating_add(units);
        }
        Ok(())
    }

    /// Debit `units` without counting them.
    pub(crate) fn debit_uncounted(&self, units: u128) -> Result<(), Spent> {
        self.meter.map_or(Ok(()), |meter| meter.debit(units))
    }

    /// The sum of the counted debits.
    pub(crate) const fn spent(&self) -> u128 {
        self.spent
    }
}

/// `R(k)`: the rounds of a merge sort of `k` items, `ceil(log2 k)` for
/// `k >= 2` and `0` below.
pub(crate) const fn rounds(k: u64) -> u128 {
    if k <= 1 {
        0
    } else {
        // `k - 1 >= 1`, so the logarithm is defined.
        ((k - 1).ilog2() + 1) as u128
    }
}

/// `1 + ceil(size / 8)`: the charge of one item of logical size `size`.
pub(crate) const fn per_item(size: u128) -> u128 {
    1 + size.div_ceil(8)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sort_rounds_follow_the_ceiling_of_the_binary_logarithm() {
        let sorted: Vec<u128> = [0, 1, 2, 3, 4, 5, 8, 9].map(rounds).to_vec();
        assert_eq!(sorted, [0, 0, 1, 2, 2, 3, 3, 4]);
    }

    #[test]
    fn exact_credit_succeeds_and_one_unit_short_fails_without_spending() {
        let meter = Meter::new(5, None);
        assert_eq!(meter.debit(5), Ok(()));
        assert_eq!(meter.remaining(), 0);
        assert_eq!(meter.debit(0), Ok(()));
        let meter = Meter::new(4, None);
        assert_eq!(meter.debit(5), Err(Spent::Exhausted));
        assert_eq!(meter.remaining(), 4);
        assert_eq!(meter.debit(u128::MAX), Err(Spent::Exhausted));
    }
}
