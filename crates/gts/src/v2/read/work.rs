// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The work budget of a whole read: its two credits, the stage tags that name
//! a debit, and the `read_stopped` result of a read that ends at a failed
//! debit or at the caller's signal.
//!
//! A read holds one remaining value of each credit. The labelling credit
//! bounds the charges of the labelling debit schedule and the cryptographic
//! credit bounds the charges of the cryptographic schedule. A charge of one
//! class is debited only from the credit of its class, before the operation it
//! measures. The caller's signal is observed immediately before each debit and
//! at each stage boundary; a signal observed at the point of a failed debit is a
//! cancellation.

use core::fmt;

use purrdf_core::StopSignal;

use crate::v2::DIGEST_LENGTH;

/// The two credits of a read, each an unsigned 64-bit integer.
///
/// The default of each credit is `2^40` (1,099,511,627,776 units), a finite
/// ceiling chosen from the default read limits: the largest labelled weight a
/// read admits is `2^37` bytes over at most `2^26` lines per fold, so the
/// canonical-line-sequence charge of one such fold, `(1 + R(2^26))` times
/// `1 + ceil(size / 8)` summed over its lines, stays below `2^39`; the
/// cryptographic charges are bounded by `2^36` decoded bytes opened at one unit
/// per eight bytes, `2^26` items at 68 units a signature and the caller's key
/// lists. A nested read begins with the credit its outer read left.
///
/// A caller that wants no ceiling sets the field of the class, for example
/// `limits.work.labelling_units = u64::MAX`. A [`ReadLimits`](crate::v2::ReadLimits)
/// that does so is not finite, so [`ReadLimits::is_finite`](crate::v2::ReadLimits::is_finite)
/// is `false` and an authenticated import refuses it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ReadWork {
    /// The labelling credit `labelling_units`.
    pub labelling_units: u64,
    /// The cryptographic credit `cryptographic_units`.
    pub cryptographic_units: u64,
}

impl Default for ReadWork {
    fn default() -> Self {
        Self {
            labelling_units: 1 << 40,
            cryptographic_units: 1 << 40,
        }
    }
}

/// The credit that a failed debit names.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum BudgetResource {
    /// The labelling credit (code 0).
    Labelling = 0,
    /// The cryptographic credit (code 1).
    Cryptographic = 1,
}

/// The stage tag of a debit. A tag is stable and carries no order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(u8)]
#[non_exhaustive]
pub enum StageTag {
    /// The resolution of a key entry's segment key (cryptographic).
    SealedKeyResolution = 1,
    /// The decryption and commitment check of a sealed frame (cryptographic).
    SealedOpening = 2,
    /// The labelling run of a segment's own fold.
    OwnFoldLabelling = 3,
    /// The labelling run of the labelled set of the file.
    FoldLabelling = 4,
    /// The check of one signature (cryptographic).
    SignatureVerification = 5,
    /// The labelling run of the canonical check.
    CanonicalCheck = 6,
    /// Each labelling run of the converter outside compaction.
    ConverterLabelling = 7,
    /// The labelling run inside the converter's compaction.
    ConverterCompaction = 8,
    /// The canonicalization and validation of the caller's key inputs
    /// (cryptographic).
    KeyInputValidation = 9,
}

impl StageTag {
    /// The tag as the stage table assigns it.
    #[must_use]
    pub const fn code(self) -> u8 {
        self as u8
    }

    /// The credit that the stage debits.
    #[must_use]
    pub const fn resource(self) -> BudgetResource {
        match self {
            Self::SealedKeyResolution
            | Self::SealedOpening
            | Self::SignatureVerification
            | Self::KeyInputValidation => BudgetResource::Cryptographic,
            Self::OwnFoldLabelling
            | Self::FoldLabelling
            | Self::CanonicalCheck
            | Self::ConverterLabelling
            | Self::ConverterCompaction => BudgetResource::Labelling,
        }
    }
}

/// The result `read_stopped`: a failed debit or an observed signal. It carries
/// no labelling result, digest, map, guarantee, finding or partial outcome.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ReadStopped {
    /// A credit could not cover a debit: the resource and the stage tag.
    Budget {
        /// The credit that failed.
        resource: BudgetResource,
        /// The stage of the failed debit.
        stage: StageTag,
    },
    /// The caller's signal was observed.
    Cancelled,
}

/// The nested file whose read was stopped.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct StoppedChild {
    /// The blob name of the nested file.
    pub name: [u8; DIGEST_LENGTH],
    /// The depth at which it is read.
    pub depth: u8,
}

/// A read that ended before it gave a result.
///
/// `stopped` is the value the read returns. `stage` and `child` are the
/// diagnostic of the stop event, outside that value: `stage` is present for a
/// debit and for a tagged stage boundary and absent at an untagged boundary,
/// and `child` names the nested file whose read stopped, absent for a stop of
/// the outer read.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ReadStop {
    /// The unchanged `read_stopped` value.
    pub stopped: ReadStopped,
    /// The stage at which the stop was observed.
    pub stage: Option<StageTag>,
    /// The nested file that was being read.
    pub child: Option<StoppedChild>,
}

impl ReadStop {
    /// A stop of the outer read at the failed debit of `stage`.
    #[must_use]
    pub const fn budget(stage: StageTag) -> Self {
        Self {
            stopped: ReadStopped::Budget {
                resource: stage.resource(),
                stage,
            },
            stage: Some(stage),
            child: None,
        }
    }

    /// A stop of the outer read at an observed signal.
    #[must_use]
    pub const fn cancelled(stage: Option<StageTag>) -> Self {
        Self {
            stopped: ReadStopped::Cancelled,
            stage,
            child: None,
        }
    }
}

impl fmt::Display for ReadStop {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.stopped {
            ReadStopped::Budget { resource, stage } => write!(
                f,
                "the read ended at a failed {} debit in stage {}",
                match resource {
                    BudgetResource::Labelling => "labelling",
                    BudgetResource::Cryptographic => "cryptographic",
                },
                stage.code()
            ),
            ReadStopped::Cancelled => f.write_str("the read was cancelled by the caller"),
        }
    }
}

impl purrdf_hash::error::StructuredError for ReadStop {
    purrdf_hash::error_visit! {
        @record self { stopped, stage, child } => "gts-v2-read-stopped" {
            "cancelled" => Boolean(matches!(self.stopped, ReadStopped::Cancelled)),
            "resource" => Unsigned(match self.stopped {
                ReadStopped::Budget { resource, .. } => u128::from(resource as u8),
                ReadStopped::Cancelled => 0,
            }),
            "stage" => Unsigned(self.stage.map_or(0, |stage| u128::from(stage.code()))),
            "depth" => Unsigned(self.child.map_or(0, |child| u128::from(child.depth))),
        }
    }
}

/// Observe the caller's signal at a stage boundary.
///
/// # Errors
/// [`ReadStop`] with the result `cancelled` when the signal is set.
pub(crate) fn observe(
    stop: Option<&dyn StopSignal>,
    stage: Option<StageTag>,
) -> Result<(), ReadStop> {
    if stop.is_some_and(StopSignal::stopped) {
        Err(ReadStop::cancelled(stage))
    } else {
        Ok(())
    }
}

/// The remaining value of one credit during a read, and the caller's signal.
pub(crate) struct Credit<'a> {
    remaining: u64,
    stop: Option<&'a dyn StopSignal>,
}

impl<'a> Credit<'a> {
    pub(crate) const fn new(remaining: u64, stop: Option<&'a dyn StopSignal>) -> Self {
        Self { remaining, stop }
    }

    /// Observe the caller's signal at a stage boundary of `stage`.
    ///
    /// # Errors
    /// `cancelled` at an observed signal.
    pub(crate) fn observe(&self, stage: StageTag) -> Result<(), ReadStop> {
        observe(self.stop, Some(stage))
    }

    pub(crate) const fn remaining(&self) -> u64 {
        self.remaining
    }

    /// Debit `units` for `stage`: the signal is observed first, then the
    /// credit is checked, and a failed debit spends nothing.
    ///
    /// # Errors
    /// `cancelled` at an observed signal, `budget` for a charge above the
    /// remaining credit.
    pub(crate) fn debit(&mut self, units: u128, stage: StageTag) -> Result<(), ReadStop> {
        observe(self.stop, Some(stage))?;
        match u64::try_from(units) {
            Ok(units) if units <= self.remaining => {
                self.remaining -= units;
                Ok(())
            }
            _ => Err(ReadStop::budget(stage)),
        }
    }

    /// Debit the scan and the ordering of one offered key list: for each
    /// entry in caller order `1 + ceil(k / 8)` for its logical size `k`, then
    /// `R(m)` times the sum of those charges for `m` entries.
    ///
    /// # Errors
    /// As [`Self::debit`], at the first failed debit.
    pub(crate) fn debit_list(&mut self, sizes: &[u64], stage: StageTag) -> Result<(), ReadStop> {
        let mut sum = 0u128;
        for &size in sizes {
            let units = 1 + u128::from(size).div_ceil(8);
            self.debit(units, stage)?;
            sum += units;
        }
        let rounds = match sizes.len() {
            0 | 1 => 0,
            count => u128::from((count as u64 - 1).ilog2() + 1),
        };
        self.debit(rounds * sum, stage)
    }
}
