// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use core::num::NonZeroU64;

use std::io::{self, Write};

use crate::v2::read::report_file::{write_opener_fields, write_resync_opener};
use crate::v2::{
    DIGEST_LENGTH, Header, Item, ItemKind, Lineage, LineageFinding, REGISTRY_VERSION, ResyncPast,
    ResyncReach, WireError,
};

use super::Resynchronization;

/// Fields that a forward reader establishes at an opener.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum OpenerState {
    /// Accepted header or resync opener under the held hash algorithm.
    Readable {
        /// Header registry version.
        registry: NonZeroU64,
        /// Hash algorithm named by the opener.
        hash_algorithm: NonZeroU64,
        /// Identifier of the original encoded opener.
        identifier: [u8; DIGEST_LENGTH],
        /// Declared profile, when present.
        profile: Option<NonZeroU64>,
        /// Declared canonical form, when present.
        canonical: Option<NonZeroU64>,
        /// Declared predecessor head and lineage ordinal.
        lineage: Option<Lineage<[u8; DIGEST_LENGTH]>>,
    },
    /// The grammar is valid and the named hash algorithm is unavailable.
    LinksUnavailable {
        /// Header registry version.
        registry: NonZeroU64,
        /// Hash algorithm named by the opener.
        hash_algorithm: NonZeroU64,
        /// Declared profile, when present.
        profile: Option<NonZeroU64>,
        /// Declared canonical form, when present.
        canonical: Option<NonZeroU64>,
        /// Declared ordinal of the lineage, when present.
        lineage_ordinal: Option<NonZeroU64>,
    },
    /// First grammar failure of the opener.
    Unreadable(WireError),
}

impl OpenerState {
    pub(in crate::v2) fn from_header(header: Header<'_>) -> Self {
        let registry = header.registry_version();
        let hash_algorithm = header.hash_algorithm();
        match header.identifier() {
            Some(identifier) => Self::Readable {
                registry,
                hash_algorithm,
                identifier,
                profile: header.profile(),
                canonical: header.canonical(),
                lineage: header.lineage().map(|lineage| Lineage {
                    previous_head: lineage
                        .previous_head
                        .try_into()
                        .expect("the held hash admits only fixed-width lineage digests"),
                    ordinal: lineage.ordinal,
                }),
            },
            None => Self::LinksUnavailable {
                registry,
                hash_algorithm,
                profile: header.profile(),
                canonical: header.canonical(),
                lineage_ordinal: header.lineage().map(|link| link.ordinal),
            },
        }
    }

    pub(in crate::v2) const fn current(self) -> bool {
        matches!(self, Self::Readable { registry, .. } if registry.get() == REGISTRY_VERSION)
    }

    pub(in crate::v2) const fn registry(self) -> Option<NonZeroU64> {
        match self {
            Self::Readable { registry, .. } | Self::LinksUnavailable { registry, .. } => {
                Some(registry)
            }
            Self::Unreadable(_) => None,
        }
    }
}

/// Judgement of one segment opener, including its findings at this input point.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SegmentOpener {
    /// Framing damage before a scanned opener, when it ended a damaged region.
    pub preceding_damage: Option<super::Tail>,
    /// Segment ordinal, counted from the first segment the stream reads; see
    /// [`Stream::starting_at`](crate::v2::forward::Stream::starting_at).
    pub segment: u64,
    /// Offset of the first opener byte.
    pub offset: u64,
    /// Number of bytes in the encoded opener item.
    pub length: u64,
    /// Fields admitted by the opener grammar.
    pub state: OpenerState,
    /// Recovery evidence for a resynchronization opener.
    pub resync: Option<Resynchronization>,
    lineage_findings: [Option<LineageFinding>; 2],
    unreadable_resync_displaced: Option<bool>,
    marks_ignored: u64,
    checks_stream: bool,
}

impl SegmentOpener {
    pub(super) fn read(
        segment: u64,
        (offset, length): (u64, u64),
        header: Header<'_>,
        readers: crate::v2::read::report_header::ReaderClaim,
        previous: Option<([u8; DIGEST_LENGTH], Option<u64>)>,
        resync: Option<Resynchronization>,
    ) -> Self {
        let (lineage_findings, _) = header.check_lineage(
            segment,
            previous.as_ref().map(|(head, ordinal)| (head, *ordinal)),
        );
        Self {
            preceding_damage: None,
            segment,
            offset,
            length,
            state: OpenerState::from_header(header),
            resync,
            lineage_findings,
            unreadable_resync_displaced: None,
            checks_stream: readers.checks_profiles()
                && header.profile().is_some_and(crate::v2::profile::is_stream),
            marks_ignored: header.resync().map_or(0, |decl| decl.marks_ignored),
        }
    }

    pub(super) fn skipped(
        segment: u64,
        (offset, length): (u64, u64),
        state: OpenerState,
        prefix: &[u8],
    ) -> Self {
        // An elided, well-formed header has a present lineage under an unavailable hash.
        Self {
            preceding_damage: None,
            segment,
            offset,
            length,
            state,
            resync: None,
            lineage_findings: [None; 2],
            unreadable_resync_displaced: matches!(
                Item::classify_prefix(prefix, NonZeroU64::MIN),
                Ok(ItemKind::Resync)
            )
            .then(|| crate::v2::header::resync_offset_from_prefix(prefix) != Some(offset)),
            marks_ignored: 0,
            checks_stream: false,
        }
    }

    /// Exclusive end of the preceding segment, if one precedes this opener.
    ///
    /// A torn item before a scanned resync opener does not extend that segment.
    #[must_use]
    pub const fn preceding_segment_end(&self) -> Option<u64> {
        if self.segment == 0 {
            return None;
        }
        Some(match self.preceding_damage {
            Some(super::Tail::Torn { offset, .. }) => offset,
            _ => self.offset,
        })
    }

    /// Write the five consecutive P7 segment fields from opener through profile.
    ///
    /// # Errors
    /// Returns the sink error if the fields cannot be written.
    pub fn write_read_result_fields<W: Write + ?Sized>(&self, sink: &mut W) -> io::Result<()> {
        if let Some(resync) = self.resync {
            write_resync_opener(
                sink,
                resync.reach,
                resync.declared_offset != self.offset,
                resync.past,
                self.marks_ignored,
            )?;
        } else if let Some(displaced) = self.unreadable_resync_displaced {
            write_resync_opener(sink, ResyncReach::Walked, displaced, ResyncPast::Absent, 0)?;
        } else {
            sink.write_all(&[0x81, 1])?;
        }
        write_opener_fields(sink, Some(self.state))
    }

    /// The unsupported registry version reported for this opener.
    #[must_use]
    pub fn unsupported_registry(self) -> Option<NonZeroU64> {
        self.state
            .registry()
            .filter(|version| version.get() > REGISTRY_VERSION)
    }

    /// Profile declared by a readable segment whose checks the reader did not run.
    #[must_use]
    pub const fn unchecked_profile(self) -> Option<NonZeroU64> {
        match self.state {
            OpenerState::Readable {
                profile: Some(profile),
                ..
            } if !self.checks_stream => Some(profile),
            _ => None,
        }
    }

    /// The implemented checks of the declared profile, when this opener is readable.
    #[must_use]
    pub fn profile_capability(self) -> Option<crate::v2::ProfileCapability> {
        match self.state {
            OpenerState::Readable {
                profile: Some(profile),
                ..
            } if self.checks_stream => super::PROFILE_CAPABILITIES
                .iter()
                .copied()
                .find(|capability| capability.profile as u64 == profile.get()),
            _ => None,
        }
    }

    /// Lineage findings in wire-field order.
    pub fn lineage_findings(self) -> impl Iterator<Item = LineageFinding> {
        self.lineage_findings.into_iter().flatten()
    }
}
