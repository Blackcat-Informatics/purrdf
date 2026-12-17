// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The writer of a `summary` frame (P5 §4.5).

use std::io::{self, Write};

use purrdf_lex::cbor::head;

use super::{Digest, FrameType, SegmentWriteError, SegmentWriter};
use crate::v2::fields::write_uint;
use crate::v2::snapshot::transport::REGISTRY;
use crate::v2::summary::{self, MEMBERSHIP, MembershipFilter, PAYLOAD_LIMIT, VALUE_RANGE};
use crate::v2::working::Working;
use crate::v2::{MalformedReason, WireError};

/// The law of a summary entry (P2 §9b).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SummaryLaw {
    /// The entry never authorizes an exclusion.
    Candidate = 1,
    /// The entry authorizes an exclusion under the reading rules of P7 §3.9a.
    ExclusionAttested = 2,
}

/// An endpoint of a value range, in the kinds a range admits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SummaryBound {
    /// A boolean; false precedes true.
    Boolean(bool),
    /// An unsigned integer.
    Unsigned(u64),
    /// A signed integer in the CBOR integer range.
    Integer(i128),
    /// A UTC instant from `0001-01-01T00:00:00Z` through
    /// `9999-12-31T23:59:59.999999999Z`.
    Time {
        /// Seconds since the Unix epoch.
        seconds: i64,
        /// Nanoseconds within the second.
        nanoseconds: u32,
    },
}

/// The bounds of the objects of one predicate over the covered frames.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ValueRange {
    /// The law of the entry.
    pub law: SummaryLaw,
    /// The term id of the predicate, an IRI of this segment.
    pub predicate: u64,
    /// The least object value.
    pub min: SummaryBound,
    /// The greatest object value.
    pub max: SummaryBound,
}

/// The filter of the terms occurring in the covered frames.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Membership {
    /// The law of the entry.
    pub law: SummaryLaw,
    /// The filter.
    pub filter: MembershipFilter,
}

/// A summary over an interval of the ordinary frames of a segment.
///
/// The interval starts at the zero-based ordinary position `first_frame` and
/// spans `frame_count` frames. An entry that is absent is not stated.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SegmentSummary {
    /// The ordinary position of the first covered frame.
    pub first_frame: u64,
    /// The number of covered frames.
    pub frame_count: u64,
    /// The value range, if stated.
    pub value_range: Option<ValueRange>,
    /// The membership filter, if stated.
    pub membership: Option<Membership>,
}

fn refused(reason: MalformedReason) -> SegmentWriteError {
    SegmentWriteError::Summary(WireError::new(reason, 0))
}

fn integer(out: &mut Vec<u8>, value: i128) -> Result<(), SegmentWriteError> {
    if let Ok(value) = u64::try_from(value) {
        head::push_head(out, head::UNSIGNED, value);
    } else if let Ok(argument) = u64::try_from(-1 - value) {
        head::push_head(out, head::NEGATIVE, argument);
    } else {
        return Err(refused(MalformedReason::OutOfRange));
    }
    Ok(())
}

fn bound(out: &mut Vec<u8>, bound: SummaryBound) -> Result<(), SegmentWriteError> {
    match bound {
        SummaryBound::Boolean(value) => {
            head::push_head(out, head::ARRAY, 2);
            head::push_head(out, head::UNSIGNED, 1);
            out.push(if value { 0xf5 } else { 0xf4 });
        }
        SummaryBound::Unsigned(value) => {
            head::push_head(out, head::ARRAY, 2);
            head::push_head(out, head::UNSIGNED, 2);
            head::push_head(out, head::UNSIGNED, value);
        }
        SummaryBound::Integer(value) => {
            head::push_head(out, head::ARRAY, 2);
            head::push_head(out, head::UNSIGNED, 3);
            integer(out, value)?;
        }
        SummaryBound::Time {
            seconds,
            nanoseconds,
        } => {
            head::push_head(out, head::ARRAY, 3);
            head::push_head(out, head::UNSIGNED, 4);
            integer(out, i128::from(seconds))?;
            head::push_head(out, head::UNSIGNED, u64::from(nanoseconds));
        }
    }
    Ok(())
}

const fn kind(bound: SummaryBound) -> u64 {
    match bound {
        SummaryBound::Boolean(_) => 1,
        SummaryBound::Unsigned(_) => 2,
        SummaryBound::Integer(_) => 3,
        SummaryBound::Time { .. } => 4,
    }
}

/// The deterministic payload of `summary`, at most the decoded bound.
fn payload(summary: &SegmentSummary) -> Result<Vec<u8>, SegmentWriteError> {
    let filter = summary
        .membership
        .as_ref()
        .map_or(0, |membership| membership.filter.as_bytes().len());
    let mut out = Vec::new();
    // The entries other than the filter are far below this allowance.
    out.try_reserve_exact(filter.saturating_add(256).min(PAYLOAD_LIMIT + 256))
        .map_err(io::Error::other)?;
    let entries =
        u64::from(summary.value_range.is_some()) + u64::from(summary.membership.is_some());
    head::push_head(&mut out, head::ARRAY, entries);
    if let Some(range) = &summary.value_range {
        head::push_head(&mut out, head::ARRAY, 3);
        head::push_head(&mut out, head::UNSIGNED, VALUE_RANGE);
        head::push_head(&mut out, head::UNSIGNED, range.law as u64);
        head::push_head(&mut out, head::ARRAY, 4);
        head::push_head(&mut out, head::UNSIGNED, range.predicate);
        // The datatype is that of the lower endpoint; a pair of two kinds is
        // refused at admission.
        head::write_text(&mut out, summary::datatype(kind(range.min)).unwrap_or(""))?;
        bound(&mut out, range.min)?;
        bound(&mut out, range.max)?;
    }
    if let Some(membership) = &summary.membership {
        let filter = &membership.filter;
        head::push_head(&mut out, head::ARRAY, 3);
        head::push_head(&mut out, head::UNSIGNED, MEMBERSHIP);
        head::push_head(&mut out, head::UNSIGNED, membership.law as u64);
        head::push_head(&mut out, head::ARRAY, 4);
        head::push_head(&mut out, head::UNSIGNED, filter.bits());
        head::push_head(&mut out, head::UNSIGNED, filter.hashes());
        head::write_bytes(&mut out, filter.seed())?;
        head::write_bytes(&mut out, filter.as_bytes())?;
    }
    Ok(out)
}

impl<W: Write> SegmentWriter<W> {
    /// Append a `summary` frame that states bounds over the ordinary frames
    /// `first_frame` through `first_frame + frame_count - 1`.
    ///
    /// The frame is ordinary, noncritical and non-transparent, stored
    /// directly, and has no fold contribution. Intervals of one segment are
    /// disjoint and increasing, and cover only frames before the summary. The
    /// writer judges the summary with the admission a reader applies to the
    /// same bytes, so it appends no summary frame that a reader refuses. A
    /// summary discloses its bounds and permits tests of guessed terms.
    ///
    /// A segment of this writer holds only clear frames: the sealed frames of
    /// a private segment come from [`RecipientWriter`](super::RecipientWriter),
    /// which declares registry version two and so cannot take a summary. The
    /// caller still decides which clear frames to cover. The comparison of the
    /// claims with the rows they cover is the caller's: the writer does not
    /// read the rows.
    ///
    /// # Errors
    /// Returns [`SegmentWriteError::SummaryRegistry`] for a segment below
    /// registry version three, [`SegmentWriteError::Summary`] for a summary a
    /// reader refuses at admission and a sink or allocation error otherwise.
    /// A pending term table is written before the summary is judged, because
    /// the predicate must name an earlier IRI; a refused summary writes no
    /// summary frame and leaves the writer usable.
    pub fn add_summary(&mut self, summary: &SegmentSummary) -> Result<Digest, SegmentWriteError> {
        if !self.references {
            return Err(SegmentWriteError::SummaryRegistry);
        }
        self.ensure_open()?;
        self.flush_pending_terms()?;
        let payload = payload(summary)?;
        let position = self.range.count().get() - 1;
        let mut content = [0_u8; 19];
        let mut cursor = &mut content[..];
        let (first, count) = (summary.first_frame, summary.frame_count);
        cursor.write_all(&[0x82])?;
        write_uint(&mut cursor, first)?;
        write_uint(&mut cursor, count)?;
        let used = 19 - cursor.len();
        let content = &content[..used];
        let mut intervals = self.summaries;
        summary::check(
            crate::v2::fields::Fields::new(content),
            &payload,
            position,
            REGISTRY,
            &mut intervals,
        )
        .map_err(|failure| match failure {
            // A registry three summary has no code a later registry holds.
            Working::Malformed(error) => SegmentWriteError::Summary(error),
            Working::Later(offset) => SegmentWriteError::Summary(WireError::new(
                MalformedReason::UnregisteredValue,
                offset,
            )),
        })?;
        let identifier = self.append(FrameType::Summary, &payload, |output| {
            output.write_all(content)
        })?;
        self.summaries = intervals;
        Ok(identifier)
    }
}
