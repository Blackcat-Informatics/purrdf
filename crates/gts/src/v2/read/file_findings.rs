// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::collections::TryReserveError;
use std::io::{self, Write};

use purrdf_lex::cbor::head;

use super::{
    FileEnd, FramingDamage, ItemRefusal, RdfGraph, Visibility, report_header::ReportHeader,
};
use crate::v2::fields::{push, write_option, write_uint};

pub(in crate::v2) const UNDELIMITABLE_INPUT: u64 = 8;
pub(in crate::v2) const TORN_TAIL: u64 = 9;

/// The extent of an input request that failed rather than delivering bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SourceReadFailure {
    /// File-relative start of the failed request.
    pub offset: u64,
    /// Number of bytes requested, not a count of bytes delivered.
    pub length: u64,
}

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
    /// The actual input request that failed.
    ReadFailed(SourceReadFailure),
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

impl thin_rust_error::StructuredError for FileFinding {
    thin_rust_error::error_visit! {
        EmptyInput=>"gts-v2-empty-file"{},
        NotThisFormat{length}=>"gts-v2-unknown-opener"{"length"=>ByteCount(*length as u128)},
        UnsupportedGeneration{length}=>"gts-v2-unsupported-generation"{"length"=>ByteCount(*length as u128)},
        Damage(damage)=>"gts-v2-file-damage"{"damage"=>Record(damage)},
        ItemCount(refusal)=>"gts-v2-file-item-count"{"refusal"=>Record(refusal)},
        ReadFailed(failure)=>"gts-v2-file-read-failed"{"extent"=>Record(failure)},
        RecoveryCapacity{offset,length,requested_total}=>"gts-v2-file-recovery-capacity"{
            "offset"=>ByteCount(*offset as u128),"length"=>ByteCount(*length as u128),"requested_total"=>ByteCount(u128::from(*requested_total)),
        },
    }
}
impl thin_rust_error::StructuredError for ItemRefusal {
    thin_rust_error::error_visit! {
        @record self {offset,boundary,length,limit,nesting}=>"gts-v2-item-refusal"{
            "offset"=>ByteCount(self.offset as u128),"boundary"=>ByteCount(self.boundary as u128),"length"=>ByteCount(self.length as u128),
            "limit"=>Unsigned(u128::from(self.limit)),"nesting"=>Boolean(self.nesting),
        }
    }
}

/// The file result of a whole read that did not open a segment.
#[derive(Clone, Copy, Debug)]
pub struct UnopenedFile<'keys> {
    pub(super) finding: FileFinding,
    pub(super) earlier_damage: Option<FramingDamage>,
    pub(super) recovery: Option<FileFinding>,
    pub(super) header: ReportHeader<'keys>,
    pub(super) charge: super::WholeReadCharge,
}

impl UnopenedFile<'_> {
    /// The initial dispatch or framing finding.
    #[must_use]
    pub const fn finding(self) -> FileFinding {
        self.finding
    }

    /// Independently undelimitable bytes received before a source failure.
    #[must_use]
    pub const fn framing_before_failure(self) -> Option<FramingDamage> {
        self.earlier_damage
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
            FileFinding::ItemCount(_) | FileFinding::ReadFailed(_) => FileEnd::NotRead,
            _ => FileEnd::NoCommit,
        }
    }

    /// Write the deterministic P7 file result, without its enclosing read record.
    ///
    /// # Errors
    /// Returns the sink error if the record cannot be written.
    pub fn write<W: Write + ?Sized>(self, sink: &mut W) -> io::Result<()> {
        write_unopened_result(
            sink,
            [
                Some(self.finding.into()),
                self.earlier_damage
                    .map(FileFinding::Damage)
                    .map(FileReportFinding::from),
                self.recovery.map(FileReportFinding::from),
            ],
            self.end(),
            u64::from(matches!(
                self.finding,
                FileFinding::Damage(FramingDamage::TornTail { .. })
            )),
        )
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

pub(in crate::v2) fn write_unopened_result<W: Write + ?Sized, const N: usize>(
    sink: &mut W,
    findings: [Option<FileReportFinding>; N],
    end: FileEnd,
    left_out: u64,
) -> io::Result<()> {
    let mut findings = findings.map(|entry| entry.map(FileReportFinding::wire_fields));
    findings.sort_unstable();
    sink.write_all(&[0x87, 2, 0x80])?;
    head::write_head(sink, 4, findings.iter().flatten().count() as u64)?;
    for finding in findings.into_iter().flatten() {
        finding.write(sink)?;
    }
    // No content digest and no suppressions before a segment opens.
    sink.write_all(&[0x81, 1])?;
    Visibility::default().write_read_result(sink)?;
    sink.write_all(&[end.wire_code()])?;
    write_uint(sink, left_out)
}

pub(in crate::v2) fn write_legacy_result<W: Write + ?Sized>(
    sink: &mut W,
    header: impl FnOnce(&mut W) -> io::Result<()>,
    bytes: &[u8],
) -> io::Result<()> {
    header(sink)?;
    sink.write_all(&[0x82, 1])?;
    head::write_bytes(sink, bytes)
}

/// File findings share wire fields across the whole and forward readers.
pub(in crate::v2) enum FileReportFinding {
    Empty,
    Foreign(u64),
    Unsupported(u64),
    Undelimitable(u64, u64),
    Torn(u64, u64),
    ReadFailed(u64, u64),
    ItemCount {
        offset: u64,
        length: u64,
        count: u64,
        nesting: bool,
    },
    RecoveryCapacity {
        offset: u64,
        length: u64,
        count: u64,
    },
}

impl From<FileFinding> for FileReportFinding {
    fn from(finding: FileFinding) -> Self {
        match finding {
            FileFinding::EmptyInput => Self::Empty,
            FileFinding::NotThisFormat { length } => Self::Foreign(length as u64),
            FileFinding::UnsupportedGeneration { length } => Self::Unsupported(length as u64),
            FileFinding::Damage(FramingDamage::Undelimitable { offset, length }) => {
                Self::Undelimitable(offset as u64, length as u64)
            }
            FileFinding::Damage(FramingDamage::TornTail { offset, length }) => {
                Self::Torn(offset as u64, length as u64)
            }
            FileFinding::ItemCount(refusal) => Self::ItemCount {
                offset: refusal.offset as u64,
                length: refusal.length as u64,
                count: refusal.limit.saturating_add(1),
                nesting: refusal.nesting,
            },
            FileFinding::ReadFailed(failure) => Self::ReadFailed(failure.offset, failure.length),
            FileFinding::RecoveryCapacity {
                offset,
                length,
                requested_total,
            } => Self::RecoveryCapacity {
                offset: offset as u64,
                length: length as u64,
                count: requested_total,
            },
        }
    }
}

impl From<crate::v2::forward::Tail> for FileReportFinding {
    fn from(tail: crate::v2::forward::Tail) -> Self {
        use crate::v2::forward::Tail;
        match tail {
            Tail::Undelimitable { offset, length } => Self::Undelimitable(offset, length),
            Tail::Torn { offset, length } => Self::Torn(offset, length),
            Tail::ReadFailed { offset, length } => Self::ReadFailed(offset, length),
            Tail::ItemCount {
                offset,
                length,
                count,
            } => Self::ItemCount {
                offset,
                length,
                count,
                nesting: false,
            },
            Tail::NestingDepth { offset, count, .. } => Self::ItemCount {
                offset,
                length: 1,
                count,
                nesting: true,
            },
        }
    }
}

impl FileReportFinding {
    pub(super) const fn wire_fields(self) -> WireFinding {
        let (code, reason, offset, length, count) = match self {
            Self::Empty => (1, None, None, None, None),
            Self::Foreign(length) => (2, None, Some(0), Some(length), None),
            Self::Unsupported(length) => (3, None, Some(0), Some(length), None),
            Self::Undelimitable(offset, length) => {
                (UNDELIMITABLE_INPUT, None, Some(offset), Some(length), None)
            }
            Self::Torn(offset, length) => (TORN_TAIL, None, Some(offset), Some(length), None),
            Self::ReadFailed(offset, length) => (10, None, Some(offset), Some(length), None),
            Self::ItemCount {
                offset,
                length,
                count,
                nesting,
            } => (
                20,
                Some(if nesting { 100 } else { 87 }),
                Some(offset),
                Some(length),
                Some(count),
            ),
            Self::RecoveryCapacity {
                offset,
                length,
                count,
            } => (20, Some(86), Some(offset), Some(length), Some(count)),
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
}

impl FileFinding {
    pub(super) fn wire_fields(self) -> WireFinding {
        FileReportFinding::from(self).wire_fields()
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
    /// P2 and P8 findings whose severity allows a P9 result to be accepted.
    /// An unrecognized code cannot establish that the result is admissible.
    pub(super) const fn prevents_conversion(self) -> bool {
        !matches!(self.code, 5 | 9 | 12 | 14 | 17..=20 | 25..=26 | 28..=30 | 32..=33
            | 35..=36 | 39 | 41..=44 | 48..=50 | 53)
    }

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

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum WireSubject {
    Code(u64, u64),
    Profile(u64, Option<u64>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct WireFinding {
    pub(super) code: u64,
    pub(super) reason: Option<u64>,
    pub(super) subject: Option<WireSubject>,
    pub(super) position: Option<u64>,
    pub(super) offset: Option<u64>,
    pub(super) length: Option<u64>,
    pub(super) count: Option<u64>,
}

impl WireFinding {
    pub(super) const fn exceeds_capacity(self) -> bool {
        self.code == 20
    }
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
    pub(super) const fn from_parity_finding(finding: &crate::v2::ParityFinding) -> Option<Self> {
        match finding.kind {
            crate::v2::ParityFindingKind::UnprotectedTail(length) => Some(Self {
                offset: finding.offset,
                length,
            }),
            _ => None,
        }
    }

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
    pub(in crate::v2) fn recovered_framing_damage(
        &self,
        resynchronizations: usize,
        parity_recoveries: usize,
    ) -> impl Iterator<Item = FramingDamage> + '_ {
        self.resynchronizations
            .iter()
            .take(resynchronizations)
            .filter_map(|resumption| resumption.damage)
            .chain(
                self.parity_recoveries
                    .iter()
                    .take(parity_recoveries)
                    .map(|resumption| resumption.damage),
            )
    }

    /// The request that ended this whole read, when the source failed.
    #[must_use]
    pub const fn source_read_failure(&self) -> Option<SourceReadFailure> {
        match self.failed_source {
            Some((failure, _)) => Some(failure),
            None => None,
        }
    }

    /// Return the R10 segment finding, which has no frame position.
    #[must_use]
    pub fn unprotected_tail(&self, segment: &super::SegmentExtent) -> Option<UnprotectedTail> {
        self.parity_findings
            .iter()
            .filter(|finding| segment.bytes.contains(&finding.offset))
            .find_map(UnprotectedTail::from_parity_finding)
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
            .recovered_framing_damage(self.resynchronizations.len(), self.parity_recoveries.len())
            .chain(self.framing_tail);
        let mut findings = Vec::new();
        for damage in damage {
            push(&mut findings, FileFinding::Damage(damage))?;
        }
        if let Some(refusal) = self.item_refusal {
            push(&mut findings, FileFinding::ItemCount(refusal))?;
        }
        if let Some(failure) = self.source_read_failure() {
            push(&mut findings, FileFinding::ReadFailed(failure))?;
        }
        findings.sort_unstable_by_key(|finding| finding.wire_fields());
        Ok(findings)
    }
}
