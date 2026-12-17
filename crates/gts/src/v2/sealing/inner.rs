// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Deterministic P8 inner records and their independently admitted decoded payload.

use crate::v2::{
    FrameType, MalformedReason, PayloadBudget, PayloadRefusal, PayloadState, ReadFailure,
    SegmentCheckError, WireError,
};
use crate::v2::{REGISTRY_VERSION, fields::Fields, frame::ContentShape, payload};
use purrdf_lex::cbor::head;
use std::{borrow::Cow, io::Write, num::NonZeroU64};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
/// The inner types defined by registries 2 and 3.
pub enum InnerKind {
    /// Terms in this dictionary.
    Terms = 1,
    /// Quad rows.
    Quads = 2,
    /// Reifier bindings.
    ReifierBindings = 3,
    /// Annotations.
    Annotations = 4,
    /// Empty graph rows.
    EmptyGraphs = 5,
    /// Reference bindings.
    Bindings = 6,
    /// Suppression records.
    Suppress = 7,
    /// External object declaration.
    External = 8,
    /// Pack of private members.
    Pack = 9,
    /// Sealed index of private pack members.
    Members = 10,
    /// A snapshot block or root: empty content and the payload of a `snapshot`
    /// frame. Registry 3 assigns it.
    Snapshot = 11,
}
impl InnerKind {
    pub(in crate::v2) const fn frame(self) -> Option<FrameType> {
        Some(match self {
            Self::Terms => FrameType::Terms,
            Self::Quads => FrameType::Quads,
            Self::ReifierBindings => FrameType::ReifierBindings,
            Self::Annotations => FrameType::Annotations,
            Self::EmptyGraphs => FrameType::EmptyGraphs,
            Self::Bindings => FrameType::Bindings,
            Self::Suppress => FrameType::Suppress,
            Self::External => FrameType::External,
            Self::Pack => FrameType::Pack,
            Self::Snapshot => FrameType::Snapshot,
            Self::Members => return None,
        })
    }
    fn parse(code: u64, registry: NonZeroU64) -> Option<Self> {
        Some(match code {
            1 => Self::Terms,
            2 => Self::Quads,
            3 => Self::ReifierBindings,
            4 => Self::Annotations,
            5 => Self::EmptyGraphs,
            6 => Self::Bindings,
            7 => Self::Suppress,
            8 => Self::External,
            9 => Self::Pack,
            10 => Self::Members,
            11 if registry.get() >= 3 => Self::Snapshot,
            _ => return None,
        })
    }
    fn read_content(self, fields: &mut Fields<'_>) -> Result<(), WireError> {
        if let Some(kind) = self.frame() {
            ContentShape::read_prefix(kind, fields)
        } else {
            fields.record(2)?;
            fields.uint()?;
            fields.uint()?;
            Ok(())
        }
    }
}

/// One clear content record and decoded payload to seal. The writer encodes plain inner storage.
#[derive(Clone, Copy)]
pub struct InnerFrame<'a> {
    /// Registered inner frame family.
    pub kind: InnerKind,
    /// Complete deterministic CBOR content field.
    pub content: &'a [u8],
    /// The inner decoded bytes.
    pub payload: &'a [u8],
}
impl InnerFrame<'_> {
    /// Whether the content and the payload stand within the nesting bound a
    /// sealed inner record admits (P1 section 6.3a): the content one level
    /// below the authenticated root, the payload a root of its own.
    pub(in crate::v2) fn within_nesting(&self) -> bool {
        let limit = crate::v2::NESTING_LIMIT;
        payload::within_nesting(self.content, limit - 1)
            && payload::within_nesting(self.payload, limit)
    }

    pub(in crate::v2) fn encoded_size(
        content_length: usize,
        payload_length: usize,
    ) -> Result<usize, super::SealError> {
        // Array and tag, digest bytes, and plain storage have fixed widths.
        let overhead = 2 + 34 + 2 + 2 * head::head_len(payload_length as u64);
        payload_length
            .checked_add(content_length)
            .and_then(|n| n.checked_add(overhead))
            .ok_or(super::SealError::Length)
    }

    pub(in crate::v2) fn check_size(
        content_length: usize,
        payload_length: usize,
    ) -> Result<(), super::SealError> {
        super::cipher::padded_size(Self::encoded_size(content_length, payload_length)?)?;
        Ok(())
    }

    pub(in crate::v2) fn write(self, out: &mut impl Write) -> Result<(), super::SealError> {
        let mut content = Fields::new(self.content);
        self.kind.read_content(&mut content)?;
        content.finish()?;
        if let Some(kind) = self.kind.frame() {
            crate::v2::frame::check_type_length(kind, self.payload.len() as u64, 0)?;
        }
        out.write_all(&[0x86, self.kind as u8])?;
        out.write_all(self.content)?;
        head::write_head(out, head::UNSIGNED, self.payload.len() as u64)?;
        head::write_bytes(out, &payload::payload_digest(self.payload))?;
        out.write_all(&[0x81, 1])?;
        head::write_bytes(out, self.payload)?;
        Ok(())
    }
}

/// Private content authenticated by a P8 open, with grammar, padding and inner payload verified.
pub struct OpenedInner<'a> {
    /// Registered inner type.
    pub kind: InnerKind,
    /// Original inner content field.
    pub content: &'a [u8],
    /// Authenticated decoded bytes, borrowed for plain inner storage.
    pub payload: Cow<'a, [u8]>,
}

impl<'a> OpenedInner<'a> {
    /// Validate through P8 step nine. Report a resolved inner type before step ten can refuse it.
    ///
    /// # Errors
    /// Returns an inner grammar, padding, codec, integrity or resource refusal.
    pub(in crate::v2) fn decode(
        plain: &'a [u8],
        registry: NonZeroU64,
        budget: &mut PayloadBudget,
        resolved: impl FnOnce(Option<InnerKind>),
    ) -> Result<Self, ReadFailure> {
        let mut f = Fields::new(plain);
        f.record(6)?;
        let kind_at = f.offset();
        let code = f.uint()?;
        let kind = InnerKind::parse(code, registry);
        // P2-57: a code a later version assigns is `forbidden_combination` for
        // a reader that implements the declared version.
        if kind.is_none() && code == InnerKind::Snapshot as u64 && registry.get() < 3 {
            return Err(WireError::new(MalformedReason::ForbiddenCombination, kind_at).into());
        }
        if kind.is_none() && (code == 0 || registry.get() <= REGISTRY_VERSION) {
            return Err(WireError::new(MalformedReason::UnregisteredValue, kind_at).into());
        }
        let start = f.offset();
        if let Some(kind) = kind {
            kind.read_content(&mut f)?;
        } else if let Err(error) = f.closed_value() {
            // P1 section 6.3a: the refusal that lies first in wire order wins,
            // so a typed failure at a shallower item precedes a depth refusal
            // that follows it.
            let depth_at =
                payload::nesting_refusal_at(&plain[start..], super::super::NESTING_LIMIT - 1)
                    .map(|at| start + at);
            return Err(match depth_at {
                Some(at) if at <= error.offset => {
                    ReadFailure::PayloadRefusal(PayloadRefusal::NestingDepth)
                }
                _ => error.into(),
            });
        }
        let content = &plain[start..f.offset()];
        // P1 section 6.3a: the authenticated inner record is the root, so the
        // content of a type this reader does not know stands one level lower.
        // The depth is judged before the fields that follow it, so a later
        // field error cannot replace the nesting refusal.
        if kind.is_none() && !payload::within_nesting(content, super::super::NESTING_LIMIT - 1) {
            return Err(ReadFailure::PayloadRefusal(PayloadRefusal::NestingDepth));
        }
        let length_at = f.offset();
        let length = f.uint()?;
        let digest = f.fixed_bytes()?;
        let storage_at = f.offset();
        let storage = read_storage(&mut f, registry)?;
        let body_at = f.offset();
        let body = f.bytes()?;
        let n = f.offset();
        if super::cipher::padded_size(n).ok() != Some(plain.len())
            || f.remaining().iter().any(|b| *b != 0)
        {
            return Err(WireError::new(MalformedReason::Padding, n).into());
        }
        if let Some(kind) = kind.and_then(InnerKind::frame) {
            crate::v2::frame::check_type_length(kind, length, length_at)?;
        }
        // P8-66: a sealed snapshot is never compressed, and is not decompressed
        // to find out.
        if kind == Some(InnerKind::Snapshot) && !matches!(storage, InnerStorage::Plain) {
            return Err(WireError::new(MalformedReason::ForbiddenCombination, storage_at).into());
        }
        budget
            .charge_inner(length)
            .map_err(ReadFailure::PayloadRefusal)?;
        let data = match storage {
            InnerStorage::Plain => payload::check_plain(length, digest, body),
            InnerStorage::Compressed(payload::ZSTD)
                if payload::matches_zstd_header(length, body) =>
            {
                payload::decode_zstd(body, length, digest)
                    .map_err(|e| ReadFailure::Segment(SegmentCheckError::Payload(e)))?
            }
            InnerStorage::Compressed(payload::ZSTD) => {
                return Err(WireError::new(MalformedReason::CodecConstraint, body_at).into());
            }
            InnerStorage::Compressed(code) => {
                return Err(ReadFailure::PayloadRefusal(PayloadRefusal::UnknownCodec(
                    code,
                )));
            }
            InnerStorage::Unknown(tag) => {
                return Err(ReadFailure::PayloadRefusal(PayloadRefusal::UnknownStorage(
                    tag,
                )));
            }
        };
        let data = match kind.and_then(InnerKind::frame) {
            Some(frame) => {
                payload::nesting_refusal(frame as u64, Fields::new(content), data, registry)
            }
            None => data,
        };
        let payload = match data {
            PayloadState::Verified(data) => {
                // The resolved type is reported before step ten can refuse
                // the payload.
                resolved(kind);
                // P8-66, step 10: the pair, role and closed body of a snapshot.
                if kind == Some(InnerKind::Snapshot) {
                    crate::v2::snapshot::transport::payload_role(&data).map_err(|error| {
                        WireError::new(
                            error.reason,
                            body_at + head::head_len(data.len() as u64) + error.offset,
                        )
                    })?;
                }
                data
            }
            PayloadState::Damaged(cause) => return Err(ReadFailure::PayloadDamage(cause)),
            PayloadState::Unchecked(cause) => return Err(ReadFailure::PayloadRefusal(cause)),
        };
        let kind = kind.ok_or(ReadFailure::UnknownFrame(
            crate::v2::UnknownFrameType::Critical(18),
        ))?;
        Ok(Self {
            kind,
            content,
            payload,
        })
    }
}

enum InnerStorage {
    Plain,
    Compressed(u64),
    Unknown(u64),
}

fn read_storage(
    fields: &mut Fields<'_>,
    registry: NonZeroU64,
) -> Result<InnerStorage, ReadFailure> {
    let start = fields.offset();
    let count = fields.array()?;
    let wrong_length = WireError::new(MalformedReason::WrongLength, start);
    if count == 0 {
        return Err(wrong_length.into());
    }
    let tag_at = fields.offset();
    match fields.uint()? {
        1 if count == 1 => Ok(InnerStorage::Plain),
        2 if count == 2 => {
            let at = fields.offset();
            let code = fields.positive(MalformedReason::UnregisteredValue)?.get();
            if code != payload::ZSTD && registry.get() <= REGISTRY_VERSION {
                return Err(WireError::new(MalformedReason::UnregisteredValue, at).into());
            }
            Ok(InnerStorage::Compressed(code))
        }
        // Registry three assigns tag 3 to the outer storage only; the reader
        // that implements the declared version recognizes it here and
        // forbids it.
        3 if registry.get() <= REGISTRY_VERSION => {
            Err(WireError::new(MalformedReason::ForbiddenCombination, tag_at).into())
        }
        1 | 2 => Err(wrong_length.into()),
        tag if tag != 0 && registry.get() > REGISTRY_VERSION => {
            // P1 section 6.3a: the values after the tag stand one level below
            // the storage array, itself one level below the inner record, and
            // the refusal that lies first in wire order wins.
            let from = fields.offset();
            let rest = fields.remaining();
            let walked = (1..count).try_for_each(|_| fields.closed_value());
            let walked_len = fields.offset() - from;
            let bounded = if walked.is_ok() {
                &rest[..walked_len]
            } else {
                rest
            };
            let depth_at = payload::nesting_refusal_at(bounded, super::super::NESTING_LIMIT - 2)
                .map(|at| from + at);
            match (walked, depth_at) {
                (Err(error), Some(at)) if at > error.offset => Err(error.into()),
                (_, Some(_)) => Err(ReadFailure::PayloadRefusal(PayloadRefusal::NestingDepth)),
                (Err(error), None) => Err(error.into()),
                (Ok(()), None) => Ok(InnerStorage::Unknown(tag)),
            }
        }
        _ => Err(WireError::new(MalformedReason::UnregisteredValue, tag_at).into()),
    }
}

purrdf_hash::debug_non_exhaustive!(InnerFrame<'_> {});
purrdf_hash::debug_non_exhaustive!(OpenedInner<'_> {});

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v2::ReadCapacity;

    #[test]
    fn storage_extensions_preserve_the_wire_value_and_follow_the_grammar_and_capacity_checks() {
        let open = |storage: &[u8], version: u64, limit: u64| {
            let mut plain = vec![0x86, InnerKind::EmptyGraphs as u8, 0x81, 0, 1];
            head::write_bytes(&mut plain, &payload::payload_digest(&[0x80])).unwrap();
            plain.extend_from_slice(storage);
            head::write_bytes(&mut plain, &[0x80]).unwrap();
            plain.resize(super::super::cipher::padded_size(plain.len()).unwrap(), 0);
            let mut capacity = ReadCapacity::default().payload;
            capacity.decoded_bytes_per_read = limit;
            OpenedInner::decode(
                &plain,
                NonZeroU64::new(version).unwrap(),
                &mut PayloadBudget::new(capacity),
                |_| {},
            )
            .map(|inner| inner.payload.into_owned())
        };
        assert_eq!(open(&[0x81, 1], 2, 1).unwrap(), [0x80]);
        assert!(matches!(
            open(&[0x80], 3, 1),
            Err(ReadFailure::Wire(WireError {
                reason: MalformedReason::WrongLength,
                ..
            }))
        ));
        for storage in [&[0x82, 2, 19][..], &[0x82, 17, 0x80][..]] {
            assert!(matches!(
                open(storage, 3, 1),
                Err(ReadFailure::Wire(WireError {
                    reason: MalformedReason::UnregisteredValue,
                    ..
                }))
            ));
            assert!(matches!(
                open(storage, 4, 0),
                Err(ReadFailure::PayloadRefusal(PayloadRefusal::TotalDecoded(1)))
            ));
        }
        // Tag 3 belongs to the outer storage: the reader that implements the
        // declared version forbids it, and a later version keeps its value.
        assert!(matches!(
            open(&[0x82, 3, 0], 3, 1),
            Err(ReadFailure::Wire(WireError {
                reason: MalformedReason::ForbiddenCombination,
                ..
            }))
        ));
        assert!(matches!(
            open(&[0x82, 3, 0], 4, 1),
            Err(ReadFailure::PayloadRefusal(PayloadRefusal::UnknownStorage(
                3
            )))
        ));
        assert!(matches!(
            open(&[0x82, 2, 19], 4, 1),
            Err(ReadFailure::PayloadRefusal(PayloadRefusal::UnknownCodec(
                19
            )))
        ));
        assert!(matches!(
            open(&[0x82, 17, 0x80], 4, 1),
            Err(ReadFailure::PayloadRefusal(PayloadRefusal::UnknownStorage(
                17
            )))
        ));
        // P1 section 6.3a: the values of an unknown storage stand at depth 3
        // and below. A chain of 1022 singleton arrays around a leaf reaches
        // depth 1025 and is refused for its depth; 1021 reach depth 1024 and
        // keep the unknown tag. A scalar of the wrong type that comes first
        // keeps its typed failure.
        let storage = |arrays: usize, leaf: &[u8]| {
            let mut storage = vec![0x82, 4];
            storage.extend(vec![0x81; arrays]);
            storage.extend_from_slice(leaf);
            storage
        };
        assert!(matches!(
            open(&storage(1022, &[0]), 4, 1),
            Err(ReadFailure::PayloadRefusal(PayloadRefusal::NestingDepth))
        ));
        assert!(matches!(
            open(&storage(1021, &[0]), 4, 1),
            Err(ReadFailure::PayloadRefusal(PayloadRefusal::UnknownStorage(
                4
            )))
        ));
        assert!(matches!(
            open(&[0x83, 4, 0xf9, 0, 0, 0x81, 0], 4, 0),
            Err(ReadFailure::Wire(WireError {
                reason: MalformedReason::WrongType,
                ..
            }))
        ));
        assert!(matches!(
            open(&[0x82, 17, 0xf6], 4, 0),
            Err(ReadFailure::Wire(WireError {
                reason: MalformedReason::WrongType,
                ..
            }))
        ));
    }

    /// The content of an unknown inner type is judged for depth before the
    /// fields after it. A chain that is too deep is refused even when the
    /// length that follows it is not an integer; a neighbour within the bound
    /// keeps the ordinary length error.
    #[test]
    fn unknown_inner_content_depth_is_judged_before_later_fields() {
        let open = |arrays: usize| {
            let mut plain = vec![0x86, 12];
            plain.extend(vec![0x81; arrays]);
            plain.push(0);
            plain.extend_from_slice(&[0x61, 0x78]);
            plain.resize(super::super::cipher::padded_size(plain.len()).unwrap(), 0);
            OpenedInner::decode(
                &plain,
                NonZeroU64::new(4).unwrap(),
                &mut PayloadBudget::new(ReadCapacity::default().payload),
                |_| {},
            )
            .map(|inner| inner.payload.into_owned())
        };
        assert!(matches!(
            open(1023),
            Err(ReadFailure::PayloadRefusal(PayloadRefusal::NestingDepth))
        ));
        for arrays in [1022, 1021] {
            assert!(matches!(
                open(arrays),
                Err(ReadFailure::Wire(WireError {
                    reason: MalformedReason::WrongType,
                    ..
                }))
            ));
        }
    }

    #[test]
    fn content_shape_reports_the_earliest_typed_violation() {
        let plain = [0x86, InnerKind::Pack as u8, 0x83, 0, 0, 0x18, 0];
        let failure = OpenedInner::decode(
            &plain,
            NonZeroU64::MIN,
            &mut PayloadBudget::new(ReadCapacity::default().payload),
            |_| {},
        )
        .unwrap_err();
        assert!(matches!(
            failure,
            ReadFailure::Wire(WireError {
                reason: MalformedReason::WrongLength,
                offset: 2
            })
        ));
    }

    /// The plaintext of a sealed inner record, padded as the cipher would.
    fn plain(code: u8, content: &[u8], payload: &[u8], storage: &[u8]) -> Vec<u8> {
        let mut plain = vec![0x86, code];
        plain.extend_from_slice(content);
        head::write_head(&mut plain, head::UNSIGNED, payload.len() as u64).unwrap();
        head::write_bytes(&mut plain, &payload::payload_digest(payload)).unwrap();
        plain.extend_from_slice(storage);
        head::write_bytes(&mut plain, payload).unwrap();
        plain.resize(super::super::cipher::padded_size(plain.len()).unwrap(), 0);
        plain
    }

    fn open(plain: &[u8], registry: u64) -> Result<Vec<u8>, ReadFailure> {
        OpenedInner::decode(
            plain,
            NonZeroU64::new(registry).unwrap(),
            &mut PayloadBudget::new(ReadCapacity::default().payload),
            |_| {},
        )
        .map(|inner| inner.payload.into_owned())
    }

    fn reason(failure: ReadFailure) -> (MalformedReason, usize) {
        match failure {
            ReadFailure::Wire(error) => (error.reason, error.offset),
            other => panic!("a wire failure, not {other:?}"),
        }
    }

    /// P8-32: in a segment of a registry the reader implements, an inner type
    /// that the registry does not assign is unregistered; in a later segment
    /// it is an unknown critical inner type. The neighbour is an
    /// assigned inner type, which reads in the same segment.
    #[test]
    fn an_unassigned_inner_type_is_refused_only_where_the_reader_implements_the_registry() {
        const PLAIN: &[u8] = &[0x81, 1];
        let unassigned = plain(12, &[0x80], &[0x80], PLAIN);
        assert_eq!(
            reason(open(&unassigned, 3).unwrap_err()),
            (MalformedReason::UnregisteredValue, 1),
            "code 12 in a registry 3 segment"
        );
        assert!(
            matches!(
                open(&unassigned, 4),
                Err(ReadFailure::UnknownFrame(
                    crate::v2::UnknownFrameType::Critical(18)
                ))
            ),
            "code 12 in a later segment is an unknown critical type, not an unregistered value"
        );
        let assigned = plain(InnerKind::EmptyGraphs as u8, &[0x81, 0], &[0x80], PLAIN);
        assert_eq!(
            open(&assigned, 3).unwrap(),
            [0x80],
            "an assigned type reads"
        );
    }

    /// P1 section 6.3a: a content of an unknown inner type that stands deeper
    /// than the bound is refused for its depth, not for a wrong type that lies
    /// deeper still; a wrong type that comes first in wire order wins. The neighbour, a shallow content with the same wrong
    /// type, keeps its typed failure.
    #[test]
    fn an_over_deep_unknown_inner_value_is_refused_for_its_depth() {
        const PLAIN: &[u8] = &[0x81, 1];
        let float = [0xf9, 0, 0];
        let nested = |depth: usize| {
            let mut content = vec![0x81; depth];
            content.extend(float);
            content
        };
        let deep = plain(
            12,
            &nested(super::super::super::NESTING_LIMIT + 1),
            &[0x80],
            PLAIN,
        );
        assert!(matches!(
            open(&deep, 4),
            Err(ReadFailure::PayloadRefusal(PayloadRefusal::NestingDepth))
        ));
        let shallow = plain(12, &nested(3), &[0x80], PLAIN);
        assert_eq!(
            reason(open(&shallow, 4).unwrap_err()).0,
            MalformedReason::WrongType
        );
        // A typed failure at a shallow item precedes a depth refusal that
        // follows it in wire order.
        let mut shallow_first = vec![0x82, 0xf9, 0, 0];
        shallow_first.extend(vec![0x81; super::super::super::NESTING_LIMIT + 1]);
        shallow_first.push(0);
        let shallow_first = plain(12, &shallow_first, &[0x80], PLAIN);
        assert_eq!(
            reason(open(&shallow_first, 4).unwrap_err()).0,
            MalformedReason::WrongType,
            "the float comes before the over-deep array"
        );
    }

    /// P8-66: the resolved type of a sealed snapshot is reported before step
    /// ten refuses its payload, so the refusal is attributed to the snapshot.
    #[test]
    fn a_sealed_snapshot_is_resolved_before_its_payload_role_is_judged() {
        const PLAIN: &[u8] = &[0x81, 1];
        let resolved_by = |payload: &[u8]| {
            let plain = plain(11, &[0x80], payload, PLAIN);
            let mut resolved = None;
            let result = OpenedInner::decode(
                &plain,
                NonZeroU64::new(3).unwrap(),
                &mut PayloadBudget::new(ReadCapacity::default().payload),
                |kind| resolved = Some(kind),
            );
            (resolved, result.map(|inner| inner.payload.into_owned()))
        };
        let (resolved, result) = resolved_by(&[0x82, 9, 0x40]);
        assert_eq!(resolved, Some(Some(InnerKind::Snapshot)));
        assert_eq!(
            reason(result.unwrap_err()).0,
            MalformedReason::UnregisteredValue
        );
        let (resolved, result) = resolved_by(&[0x82, 1, 0x40]);
        assert_eq!(resolved, Some(Some(InnerKind::Snapshot)));
        assert_eq!(result.unwrap(), [0x82, 1, 0x40]);
    }

    /// The sealed snapshot of P8-66: empty content, stored plain, one pair
    /// with a registered role, and the code unassigned below registry 3.
    #[test]
    fn a_sealed_snapshot_is_judged_by_its_storage_then_its_pair() {
        const PLAIN: &[u8] = &[0x81, 1];
        let pair = [0x82, 1, 0x40];
        assert_eq!(
            open(&plain(11, &[0x80], &pair, PLAIN), 3).unwrap(),
            pair,
            "a role 1 pair is admitted"
        );
        // P2-57: a reader of registry 2 holds the code in a later version.
        assert_eq!(
            reason(open(&plain(11, &[0x80], &pair, PLAIN), 2).unwrap_err()).0,
            MalformedReason::ForbiddenCombination
        );
        assert_eq!(
            reason(open(&plain(12, &[0x80], &pair, PLAIN), 2).unwrap_err()).0,
            MalformedReason::UnregisteredValue,
            "the neighbouring unassigned code is unregistered"
        );
        // Step 8: compressed storage is refused, never decompressed.
        let compressed = [0x82, 2, payload::ZSTD as u8];
        assert_eq!(
            reason(open(&plain(11, &[0x80], &pair, &compressed), 3).unwrap_err()).0,
            MalformedReason::ForbiddenCombination
        );
        // Step 10: the role is registered, and a pair has two elements.
        assert_eq!(
            reason(open(&plain(11, &[0x80], &[0x82, 7, 0x40], PLAIN), 3).unwrap_err()).0,
            MalformedReason::UnregisteredValue
        );
        assert_eq!(
            reason(open(&plain(11, &[0x80], &[0x83, 1, 0x40, 0x40], PLAIN), 3).unwrap_err()).0,
            MalformedReason::WrongLength
        );
        // The content of a snapshot is the empty list.
        assert_eq!(
            reason(open(&plain(11, &[0x81, 0], &pair, PLAIN), 3).unwrap_err()).0,
            MalformedReason::WrongLength
        );
    }

    /// P1 section 6.3a: the decoded payload of a sealed snapshot is a root
    /// whose item at depth 1025 is refused, unless the pair fails first, and
    /// the content of an inner type this reader does not know stands one level
    /// below the inner record.
    #[test]
    fn a_sealed_inner_record_is_measured_from_its_own_root() {
        const PLAIN: &[u8] = &[0x81, 1];
        let nested = |prefix: &[u8], arrays: usize| {
            let mut bytes = prefix.to_vec();
            bytes.extend(std::iter::repeat_n(0x81, arrays));
            bytes.push(0);
            bytes
        };
        // The pair is depth 1; its body's deepest item stands at 1 + arrays + 1.
        let deepest_1024 = nested(&[0x82, 1], 1022);
        let deepest_1025 = nested(&[0x82, 1], 1023);
        assert_eq!(
            open(&plain(11, &[0x80], &deepest_1024, PLAIN), 3).unwrap(),
            deepest_1024
        );
        assert!(matches!(
            open(&plain(11, &[0x80], &deepest_1025, PLAIN), 3),
            Err(ReadFailure::PayloadRefusal(PayloadRefusal::NestingDepth))
        ));
        // A role 7 at byte 1 precedes the item at depth 1025.
        assert_eq!(
            reason(open(&plain(11, &[0x80], &nested(&[0x82, 7], 1023), PLAIN), 3).unwrap_err()).0,
            MalformedReason::UnregisteredValue
        );
        // An unknown inner type: its content is element 2 of the record.
        let unknown = |arrays: usize| open(&plain(12, &nested(&[], arrays), &[0x80], PLAIN), 4);
        assert!(matches!(
            unknown(1022),
            Err(ReadFailure::UnknownFrame(
                crate::v2::UnknownFrameType::Critical(18)
            ))
        ));
        assert!(matches!(
            unknown(1023),
            Err(ReadFailure::PayloadRefusal(PayloadRefusal::NestingDepth))
        ));
    }
}
