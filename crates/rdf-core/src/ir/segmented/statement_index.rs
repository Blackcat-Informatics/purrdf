// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Canonical source-local posting order shared by emission and certification.

use core::ops::Range;
use purrdf_lex::allocation::{Memory, Resident};

use super::SegmentedError;
use crate::{GlobalTermId, RdfDataset, StatisticsStream, TermId, TermRef};

pub(super) const WIDTH: usize = 29;
const TARGET: u8 = 0;
const ANNOTATION: u8 = 7;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Key {
    family: u8,
    terms: [u64; 3],
}

impl Key {
    pub(super) fn target(id: u64) -> Self {
        Self {
            family: TARGET,
            terms: [id, 0, 0],
        }
    }

    fn mask(base: u8, mask: u8, mut terms: [u64; 3]) -> Self {
        for (position, term) in terms.iter_mut().enumerate() {
            if mask & (1 << position) == 0 {
                *term = 0;
            }
        }
        Self {
            family: base + mask,
            terms,
        }
    }

    pub(super) fn annotation(
        predicate: Option<GlobalTermId>,
        object: Option<GlobalTermId>,
    ) -> Option<Self> {
        let mask = u8::from(predicate.is_some()) | (u8::from(object.is_some()) << 1);
        (mask != 0).then(|| {
            Self::mask(
                ANNOTATION,
                mask,
                [
                    predicate.map_or(0, GlobalTermId::index),
                    object.map_or(0, GlobalTermId::index),
                    0,
                ],
            )
        })
    }

    pub(super) fn components(terms: [Option<GlobalTermId>; 3]) -> Option<Self> {
        let mask = u8::from(terms[0].is_some())
            | (u8::from(terms[1].is_some()) << 1)
            | (u8::from(terms[2].is_some()) << 2);
        (mask != 0).then(|| {
            Self::mask(
                TARGET,
                mask,
                terms.map(|id| id.map_or(0, GlobalTermId::index)),
            )
        })
    }

    /// Every family contributes exactly one posting per row of its stream.
    pub(super) fn family_range(
        self,
        reifiers: u64,
        annotations: u64,
    ) -> Result<Range<u64>, SegmentedError> {
        let (start, rows) = if self.family <= ANNOTATION {
            (reifiers.checked_mul(u64::from(self.family)), reifiers)
        } else {
            let prior = reifiers.checked_mul(u64::from(ANNOTATION) + 1);
            let peers = annotations.checked_mul(u64::from(self.family - ANNOTATION - 1));
            (
                prior
                    .zip(peers)
                    .and_then(|(prior, peers)| prior.checked_add(peers)),
                annotations,
            )
        };
        let start = start.ok_or(SegmentedError::AddressExhausted)?;
        let end = start
            .checked_add(rows)
            .ok_or(SegmentedError::AddressExhausted)?;
        Ok(start..end)
    }

    pub(super) const fn target_id(self) -> Option<u64> {
        if self.family == TARGET {
            Some(self.terms[0])
        } else {
            None
        }
    }

    pub(super) fn stream(self) -> StatisticsStream {
        if self.family <= ANNOTATION {
            StatisticsStream::Reifiers
        } else {
            StatisticsStream::Annotations
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Posting {
    key: Key,
    ordinal: u32,
}

impl Posting {
    pub(super) fn decode(bytes: [u8; WIDTH]) -> Self {
        // The certified fixed record always includes these exact byte ranges.
        let terms = [1, 9, 17]
            .map(|offset| crate::bytes::read_u64_le(&bytes, offset).expect("fixed posting term"));
        Self {
            key: Key {
                family: bytes[0],
                terms,
            },
            ordinal: crate::bytes::read_u32_le(&bytes, 25).expect("fixed posting ordinal"),
        }
    }

    pub(super) const fn key(self) -> Key {
        self.key
    }

    pub(super) const fn ordinal(self) -> u64 {
        self.ordinal as u64
    }

    pub(super) fn encode(self) -> [u8; WIDTH] {
        let [s, p, o] = self.key.terms;
        let mut bytes = [0; WIDTH];
        bytes[0] = self.key.family;
        crate::bytes::put_u64_le(&mut bytes, 1, s).expect("fixed posting subject");
        crate::bytes::put_u64_le(&mut bytes, 9, p).expect("fixed posting predicate");
        crate::bytes::put_u64_le(&mut bytes, 17, o).expect("fixed posting object");
        crate::bytes::put_u32_le(&mut bytes, 25, self.ordinal).expect("fixed posting ordinal");
        bytes
    }
}

fn index(id: TermId, first: u64) -> Result<u64, SegmentedError> {
    first
        .checked_add(u64::from(id.raw() - 1))
        .ok_or(SegmentedError::AddressExhausted)
}

pub(super) fn count(dataset: &RdfDataset) -> Result<usize, SegmentedError> {
    dataset
        .reifiers()
        .count()
        .checked_mul(8)
        .zip(dataset.annotations().count().checked_mul(3))
        .and_then(|(reifiers, annotations)| reifiers.checked_add(annotations))
        .ok_or(SegmentedError::AddressExhausted)
}

/// The frozen reifier stream is ordered by (subject, target, graph) under
/// a single predicate. The annotation stream has full physical quad order.
/// Adding the same dictionary offset to all IDs keeps both orders unchanged.
pub(super) fn postings(
    dataset: &RdfDataset,
    first_term_index: u64,
    memory: &mut Memory<'_, Resident>,
) -> Result<Vec<Posting>, SegmentedError> {
    let mut output = Vec::new();
    memory.reserve(&mut output, count(dataset)?)?;
    for (ordinal, row) in dataset.reifier_quads().enumerate() {
        let ordinal = u32::try_from(ordinal).map_err(|_| SegmentedError::AddressExhausted)?;
        let TermRef::Triple { s, p, o } = dataset.resolve(row.o) else {
            return Err(SegmentedError::Corrupt("reifier target is not a triple"));
        };
        let first = first_term_index;
        let terms = [index(s, first)?, index(p, first)?, index(o, first)?];
        memory.push(
            &mut output,
            Posting {
                key: Key::target(index(row.o, first)?),
                ordinal,
            },
        )?;
        for mask in 1..=7 {
            memory.push(
                &mut output,
                Posting {
                    key: Key::mask(TARGET, mask, terms),
                    ordinal,
                },
            )?;
        }
    }
    for (ordinal, row) in dataset.annotation_quads().enumerate() {
        let ordinal = u32::try_from(ordinal).map_err(|_| SegmentedError::AddressExhausted)?;
        let first = first_term_index;
        let terms = [index(row.p, first)?, index(row.o, first)?, 0];
        for mask in 1..=3 {
            memory.push(
                &mut output,
                Posting {
                    key: Key::mask(ANNOTATION, mask, terms),
                    ordinal,
                },
            )?;
        }
    }
    output.sort_unstable();
    Ok(output)
}
