// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use super::Profile;
use super::parity::SPAN_BYTES;
use core::ops::Range;

pub(super) const COMMIT_CADENCE: u64 = 200;

pub(super) const fn is_stream(profile: core::num::NonZeroU64) -> bool {
    profile.get() == Profile::Stream as u64
}

/// A reader's supported prefix of one profile's numbered checks.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ProfileCapability {
    /// Profile whose checks the reader runs.
    pub profile: Profile,
    /// Highest numbered check run, including every lower-numbered check.
    pub checks: u8,
}

pub(super) const STREAM_CAPABILITY: ProfileCapability = ProfileCapability {
    profile: Profile::Stream,
    checks: 2,
};
/// Profile checks available to the ordinary whole-file reader.
pub const WHOLE_PROFILE_CAPABILITIES: &[ProfileCapability] = &[STREAM_CAPABILITY];

/// Check numbers in the live event stream profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
#[non_exhaustive]
pub enum StreamCheck {
    /// More than 200 ordinary frames without a valid commit.
    CommitInterval = 1,
    /// A due full span lacks usable parity at its required item position.
    ParityMissing = 2,
}

impl StreamCheck {
    /// The check's label in the live event stream profile.
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::CommitInterval => "stream_commit_interval",
            Self::ParityMissing => "stream_parity_missing",
        }
    }
}

/// Subject of a failed profile check.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[non_exhaustive]
pub enum ProfileCheck {
    /// Live event stream profile.
    Stream(StreamCheck),
}

impl ProfileCheck {
    /// Profile code in the subject of the finding.
    #[must_use]
    pub const fn profile(self) -> Profile {
        match self {
            Self::Stream(_) => Profile::Stream,
        }
    }

    /// Number of the failed check within the declared profile.
    #[must_use]
    pub const fn number(self) -> u64 {
        match self {
            Self::Stream(check) => check as u64,
        }
    }
}

/// A failed numbered profile check.
///
/// A profile violation has no separate reason. Each check defines which of
/// the location and count fields it uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ProfileViolation {
    /// Zero-based segment ordinal in the file.
    pub segment: u64,
    /// Profile and numbered check that failed.
    pub check: ProfileCheck,
    /// Item position in the segment, starting at its opener, when present.
    pub position: Option<u64>,
    /// Byte offset, when the check reports a byte location.
    pub offset: Option<u64>,
    /// Byte length, when the check reports a byte extent.
    pub length: Option<u64>,
    /// Number of elements identified by the check, when present.
    pub count: Option<u64>,
}

impl ProfileViolation {
    pub(super) const fn stream(
        segment: u64,
        check: StreamCheck,
        position: u64,
        count: u64,
    ) -> Self {
        Self {
            segment,
            check: ProfileCheck::Stream(check),
            position: Some(position),
            offset: None,
            length: None,
            count: Some(count),
        }
    }

    pub(super) const fn key(self) -> (u64, Option<u64>, ProfileCheck) {
        (self.segment, self.position, self.check)
    }
}

/// The current interval's check is provisional until a valid commit or EOF.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct Cadence {
    count: u64,
    first_excess: Option<u64>,
}

impl Cadence {
    pub(super) fn frame(
        &mut self,
        segment: u64,
        position: u64,
        valid_commit: bool,
    ) -> Option<ProfileViolation> {
        if valid_commit {
            return self.close(segment);
        }
        // A counted frame has a distinct positive position in this interval.
        self.count += 1;
        if self.count == COMMIT_CADENCE + 1 {
            self.first_excess = Some(position);
        }
        None
    }

    pub(super) fn finding(self, segment: u64) -> Option<ProfileViolation> {
        self.first_excess.map(|position| {
            ProfileViolation::stream(segment, StreamCheck::CommitInterval, position, self.count)
        })
    }

    pub(super) fn close(&mut self, segment: u64) -> Option<ProfileViolation> {
        std::mem::take(self).finding(segment)
    }
}

/// Only the last reaching item can accept parity.
#[derive(Clone, Copy, Debug, Default)]
pub(super) struct ParityCadence {
    reaching: Option<Reached>,
}

impl ParityCadence {
    /// Return a completed parity count. It becomes a finding only when a
    /// subsequent ordinary frame makes the preceding item's spans due.
    pub(super) fn advance(&mut self, position: u64, extent: Range<u64>) -> Option<(u64, u64)> {
        std::mem::replace(&mut self.reaching, Reached::new(position, extent))
            .and_then(Reached::missing)
    }

    pub(super) fn parity(&mut self, position: u64, span: Range<u64>) {
        if let Some(last) = &mut self.reaching {
            last.observe(position, span);
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Reached {
    position: u64,
    first: u64,
    count: u64,
    covered: u64,
}

impl Reached {
    fn new(position: u64, extent: Range<u64>) -> Option<Self> {
        let span = SPAN_BYTES as u64;
        let first = extent.start / span;
        let count = extent.end / span - first;
        (count != 0).then_some(Self {
            position,
            first,
            count,
            covered: 0,
        })
    }

    fn observe(&mut self, position: u64, span: Range<u64>) {
        let bytes = SPAN_BYTES as u64;
        let Some(slot) = position
            .checked_sub(self.position)
            .and_then(|distance| distance.checked_sub(1))
            .filter(|&slot| slot < self.count)
        else {
            return;
        };
        let start = (self.first + slot) * bytes;
        if span == (start..start + bytes) {
            self.covered += 1;
        }
    }

    fn missing(self) -> Option<(u64, u64)> {
        let count = self.count - self.covered;
        (count != 0).then_some((self.position, count))
    }
}
