// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::collections::TryReserveError;
use std::io::{self, Write};

use purrdf_lex::cbor::head;

use super::{
    FileEnd, FramingDamage, ItemRefusal, RdfGraph, Visibility, report_header::ReportHeader,
};
use crate::v2::fields::{push, write_option};

/// A file-level dispatch or framing finding from a whole read over a byte slice.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum FileFinding {
    /// The supplied slice has no bytes.
    EmptyInput,
    /// The first complete item is not a recognized opener and the read did not resume.
    NotThisFormat {
        /// The encoded length of the first item, not the length of the input.
        length: usize,
    },
    /// The first complete item declares an unsupported generation.
    UnsupportedGeneration {
        /// The encoded length of the opener.
        length: usize,
    },
    /// Torn or undelimitable input, including when the read resumed.
    Damage(FramingDamage),
    /// The unread suffix after the item-count ceiling.
    ItemCount(ItemRefusal),
    /// A recovery opener in a file with no segment exceeded the decoded budget.
    RecoveryCapacity {
        /// Original file offset of the refused candidate.
        offset: usize,
        /// Conservative charge for inspecting the candidate.
        length: usize,
        /// Total decoded charge that would have been used.
        requested_total: u64,
    },
}

/// The file result of a whole read that did not open a segment.
#[derive(Clone, Copy, Debug)]
pub struct UnopenedFile<'keys> {
    pub(super) finding: FileFinding,
    pub(super) recovery: Option<FileFinding>,
    pub(super) header: ReportHeader<'keys>,
}

impl UnopenedFile<'_> {
    /// The initial dispatch or framing finding.
    #[must_use]
    pub const fn finding(self) -> FileFinding {
        self.finding
    }

    /// A separately reported refusal to inspect an initial recovery opener.
    #[must_use]
    pub const fn recovery_finding(self) -> Option<FileFinding> {
        self.recovery
    }

    /// Where the file read stopped.
    #[must_use]
    pub const fn end(self) -> FileEnd {
        match self.finding {
            FileFinding::Damage(FramingDamage::TornTail { .. }) => FileEnd::Torn,
            FileFinding::Damage(FramingDamage::Undelimitable { .. }) => FileEnd::Undelimitable,
            FileFinding::ItemCount(_) => FileEnd::NotRead,
            _ => FileEnd::NoCommit,
        }
    }

    /// Write the deterministic P7 file result, without its enclosing read record.
    ///
    /// # Errors
    /// Returns the sink error if the record cannot be written.
    pub fn write<W: Write + ?Sized>(self, sink: &mut W) -> io::Result<()> {
        let left_out = u8::from(matches!(self.finding, FileFinding::Damage(_)));
        // The second-generation result has no segments. The dispatch or
        // framing finding has no position, so it precedes a recovery finding.
        sink.write_all(&[0x87, 2, 0x80, 0x81 + u8::from(self.recovery.is_some())])?;
        self.finding.write(sink)?;
        if let Some(recovery) = self.recovery {
            recovery.write(sink)?;
        }
        // The content digest is absent and visibility is complete with no suppressions.
        sink.write_all(&[0x81, 1])?;
        Visibility::default().write_read_result(sink)?;
        sink.write_all(&[self.end().wire_code(), left_out])
    }

    /// Write the whole P7 read record with the capabilities and inputs used.
    ///
    /// # Errors
    /// Returns the sink error if the record cannot be written.
    pub fn write_read_result<W: Write + ?Sized>(self, sink: &mut W) -> io::Result<()> {
        self.header.write(sink)?;
        self.write(sink)
    }
}

impl FileFinding {
    pub(super) const fn wire_fields(self) -> WireFinding {
        let (code, reason, offset, length, count) = match self {
            Self::EmptyInput => (1, None, None, None, None),
            Self::NotThisFormat { length } => (2, None, Some(0), Some(length as u64), None),
            Self::UnsupportedGeneration { length } => (3, None, Some(0), Some(length as u64), None),
            Self::Damage(FramingDamage::Undelimitable { offset, length }) => {
                (8, None, Some(offset as u64), Some(length as u64), None)
            }
            Self::Damage(FramingDamage::TornTail { offset, length }) => {
                (9, None, Some(offset as u64), Some(length as u64), None)
            }
            Self::ItemCount(refusal) => (
                20,
                Some(87),
                Some(refusal.offset as u64),
                Some(refusal.length as u64),
                Some(refusal.limit.saturating_add(1)),
            ),
            Self::RecoveryCapacity {
                offset,
                length,
                requested_total,
            } => (
                20,
                Some(86),
                Some(offset as u64),
                Some(length as u64),
                Some(requested_total),
            ),
        };
        WireFinding {
            code,
            reason,
            subject: None,
            position: if matches!(self, Self::RecoveryCapacity { .. }) {
                Some(0)
            } else {
                None
            },
            offset,
            length,
            count,
        }
    }

    /// Write the deterministic seven-field P7 finding record.
    ///
    /// # Errors
    /// Returns the sink error if the record cannot be written.
    pub fn write<W: Write + ?Sized>(self, sink: &mut W) -> io::Result<()> {
        self.wire_fields().write(sink)
    }
}

impl WireFinding {
    pub(super) fn write<W: Write + ?Sized>(self, sink: &mut W) -> io::Result<()> {
        let uint = |sink: &mut W, value| head::write_head(sink, 0, value);
        head::write_head(sink, 4, 7)?;
        uint(sink, self.code)?;
        write_option(sink, self.reason, uint)?;
        write_option(sink, self.subject, |sink, subject| match subject {
            WireSubject::Code(kind, value) => {
                head::write_head(sink, 4, 2)?;
                uint(sink, kind)?;
                uint(sink, value)
            }
            WireSubject::Profile(profile, check) => {
                head::write_head(sink, 4, 3)?;
                uint(sink, 4)?;
                uint(sink, profile)?;
                write_option(sink, check, uint)
            }
        })?;
        write_option(sink, self.position, uint)?;
        write_option(sink, self.offset, uint)?;
        write_option(sink, self.length, uint)?;
        write_option(sink, self.count, uint)
    }
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum WireSubject {
    Code(u64, u64),
    Profile(u64, Option<u64>),
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct WireFinding {
    pub(super) code: u64,
    pub(super) reason: Option<u64>,
    pub(super) subject: Option<WireSubject>,
    pub(super) position: Option<u64>,
    pub(super) offset: Option<u64>,
    pub(super) length: Option<u64>,
    pub(super) count: Option<u64>,
}

/// The ordinary stream bytes following a segment's final protected position.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct UnprotectedTail {
    /// Physical file offset of the first byte of the tail.
    pub offset: usize,
    /// Number of logical ordinary-stream bytes in the tail.
    pub length: usize,
}

impl UnprotectedTail {
    /// Write the deterministic P7 segment finding for this tail.
    ///
    /// # Errors
    /// Returns the sink error if the record cannot be written.
    pub fn write<W: Write + ?Sized>(self, sink: &mut W) -> io::Result<()> {
        self.wire_fields().write(sink)
    }

    pub(super) const fn wire_fields(self) -> WireFinding {
        WireFinding {
            code: 36,
            reason: None,
            subject: None,
            position: None,
            offset: Some(self.offset as u64),
            length: Some(self.length as u64),
            count: None,
        }
    }
}

impl RdfGraph<'_> {
    /// Return the R10 segment finding, which has no frame position.
    #[must_use]
    pub fn unprotected_tail(&self, segment: &super::SegmentExtent) -> Option<UnprotectedTail> {
        self.parity_findings
            .iter()
            .find_map(|finding| match finding.kind {
                crate::v2::ParityFindingKind::UnprotectedTail(length)
                    if segment.bytes.contains(&finding.offset) =>
                {
                    Some(UnprotectedTail {
                        offset: finding.offset,
                        length,
                    })
                }
                _ => None,
            })
    }

    /// Project whole-read framing findings for the file's P7 finding list.
    ///
    /// Findings share the framing step and have no item position, so the
    /// wire-field order here is the deterministic byte order. Equal records
    /// are retained.
    ///
    /// # Errors
    /// Returns the allocation failure if the findings cannot be retained.
    pub fn framing_findings(&self) -> Result<Vec<FileFinding>, TryReserveError> {
        let damage = self
            .resynchronizations
            .iter()
            .filter_map(|resumption| resumption.damage)
            .chain(
                self.parity_recoveries
                    .iter()
                    .map(|resumption| resumption.damage),
            )
            .chain(self.framing_tail);
        let mut findings = Vec::new();
        for damage in damage {
            push(&mut findings, FileFinding::Damage(damage))?;
        }
        if let Some(refusal) = self.item_refusal {
            push(&mut findings, FileFinding::ItemCount(refusal))?;
        }
        findings.sort_unstable_by_key(|finding| finding.wire_fields());
        Ok(findings)
    }
}
