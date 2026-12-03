// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use core::num::NonZeroU64;

use crate::v2::{DIGEST_LENGTH, Header, Lineage, LineageFinding, REGISTRY_VERSION, WireError};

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

    pub(super) const fn registry(self) -> Option<NonZeroU64> {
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
    pub(super) preceding_damage: Option<super::Tail>,
    /// File-relative ordinal.
    pub segment: u64,
    /// Offset of the first opener byte.
    pub offset: u64,
    /// Fields admitted by the opener grammar.
    pub state: OpenerState,
    /// Recovery evidence for a resynchronization opener.
    pub resync: Option<Resynchronization>,
    lineage_findings: [Option<LineageFinding>; 2],
}

impl SegmentOpener {
    pub(super) fn read(
        segment: u64,
        offset: u64,
        header: Header<'_>,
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
            state: OpenerState::from_header(header),
            resync,
            lineage_findings,
        }
    }

    pub(super) const fn skipped(segment: u64, offset: u64, state: OpenerState) -> Self {
        // An elided, well-formed header has a present lineage under an unavailable hash.
        Self {
            preceding_damage: None,
            segment,
            offset,
            state,
            resync: None,
            lineage_findings: [None; 2],
        }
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
            } if !crate::v2::profile::is_stream(profile) => Some(profile),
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
            } => super::PROFILE_CAPABILITIES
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
