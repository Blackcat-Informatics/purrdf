// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use purrdf_lex::cbor::{StructuralPart, head};

use super::Generation;

/// P1 §2.3 consults the first top-level text key equal to "v", ignoring
/// occurrences inside other keys or values. The framer supplies member
/// boundaries even when a string or its argument spans several feeds.
#[derive(Debug)]
pub(in crate::v2) enum MapGeneration {
    Start,
    Tagged,
    Key,
    Text(&'static [u8]),
    OtherKey,
    OtherValue,
    Decided(Generation),
}

impl MapGeneration {
    pub(in crate::v2) fn candidate(input: &[u8]) -> Option<Self> {
        input
            .first()
            .and_then(|byte| matches!(byte >> 5, head::MAP | head::TAG).then_some(Self::Start))
    }

    pub(in crate::v2) fn observe(&mut self, part: StructuralPart<'_>) {
        match (&mut *self, part) {
            (
                Self::Start,
                StructuralPart::Head {
                    major: head::TAG,
                    argument: Some(crate::wire::SELF_DESCRIBE_TAG),
                    ..
                },
            ) => *self = Self::Tagged,
            (
                Self::Start | Self::Tagged,
                StructuralPart::Head {
                    major: head::MAP, ..
                },
            ) => *self = Self::Key,
            (Self::Start | Self::Tagged, StructuralPart::Head { .. }) => {
                *self = Self::Decided(Generation::Unrecognized);
            }
            (
                Self::Key | Self::OtherValue,
                StructuralPart::Head {
                    major,
                    outer_member: true,
                    ..
                },
            ) => {
                *self = if major == head::TEXT {
                    Self::Text(b"v")
                } else {
                    Self::OtherKey
                };
            }
            (
                Self::Text([]),
                StructuralPart::Head {
                    major,
                    argument,
                    outer_member: true,
                },
            ) => {
                *self = Self::Decided(match (major, argument) {
                    (head::UNSIGNED, Some(1)) => Generation::First,
                    (head::UNSIGNED, Some(version)) => Generation::Unsupported(version),
                    _ => Generation::Unrecognized,
                });
            }
            (
                Self::Text(_) | Self::OtherKey,
                StructuralPart::Head {
                    outer_member: true, ..
                },
            ) => *self = Self::OtherValue,
            (Self::Text(wanted), StructuralPart::StringBytes(bytes)) => {
                *self = wanted
                    .strip_prefix(bytes)
                    .map_or(Self::OtherKey, Self::Text);
            }
            _ => {}
        }
    }

    pub(in crate::v2) const fn generation(&self) -> Generation {
        match self {
            Self::Decided(generation) => *generation,
            _ => Generation::Unrecognized,
        }
    }
}
