// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use core::num::NonZeroU64;

use crate::v2::fields::Fields;
use crate::v2::index::{
    DirectoryRange, check_statistics, read_content_digest, read_graph_entry, read_pack_member,
    read_type_run,
};
use crate::v2::{ContentError, DIGEST_LENGTH, FrameEnvelope, FrameField, Range};

/// Index claim delivered without comparison during forward access.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
#[non_exhaustive]
pub enum Claim {
    /// Run lengths of ordinary frame types.
    TypeRuns = 2,
    /// Graph-to-row directory.
    GraphDirectory = 3,
    /// Counts recorded by the index.
    Statistics = 4,
    /// Claimed digest of the folded content.
    ContentDigest = 6,
    /// Directory of pack members.
    PackMembers = 7,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
/// Claim compared against the observed index prefix.
#[non_exhaustive]
pub enum PrefixClaim {
    /// Number of covered ordinary frames.
    FrameCount,
    /// Identifier at the head of the covered prefix.
    Head,
    /// Root of the covered prefix.
    RangeRoot,
}

#[derive(Debug)]
pub(super) struct IndexChecks<'a> {
    pub(super) frame_count_matches: bool,
    pub(super) head_matches: bool,
    pub(super) range_root_matches: bool,
    /// The claims stated by the frame in claim order: a structural index
    /// states no statistics and no content digest.
    pub(super) unverified: [Option<(Claim, &'a [u8])>; 5],
}

impl IndexChecks<'_> {
    pub(super) fn mismatches(&self) -> [Option<PrefixClaim>; 3] {
        [
            (!self.frame_count_matches).then_some(PrefixClaim::FrameCount),
            (!self.head_matches).then_some(PrefixClaim::Head),
            (!self.range_root_matches).then_some(PrefixClaim::RangeRoot),
        ]
    }
}

pub(super) fn check<'a>(
    frame: &FrameEnvelope<'_>,
    payload: &'a [u8],
    (registry, structural): (NonZeroU64, bool),
    head: &[u8; DIGEST_LENGTH],
    range: &Range,
) -> Result<IndexChecks<'a>, ContentError> {
    let (count, claimed_head) = frame.read_field(FrameField::Content).count_and_digest()?;
    let claims = read_claims(payload, registry, structural)?;
    Ok(IndexChecks {
        frame_count_matches: count == range.count().get() - 1,
        head_matches: claimed_head == head,
        range_root_matches: *claims.range_root == range.root(),
        unverified: claims.unverified,
    })
}

pub(in crate::v2) struct Claims<'a> {
    range_root: &'a [u8; DIGEST_LENGTH],
    unverified: [Option<(Claim, &'a [u8])>; 5],
}

/// Check the index grammar independently of the prefix it describes.
pub(in crate::v2) fn read_claims(
    payload: &[u8],
    registry: NonZeroU64,
    structural: bool,
) -> Result<Claims<'_>, ContentError> {
    let mut fields = Fields::new(payload);
    fields.record(if structural { 4 } else { 6 })?;
    let runs = fields.offset();
    for _ in 0..fields.array()? {
        read_type_run(&mut fields, registry)?;
    }
    let graphs = fields.offset();
    for _ in 0..fields.array()? {
        let (_, count) = read_graph_entry(&mut fields, registry)?;
        for _ in 0..count {
            DirectoryRange::read(&mut fields, registry)?;
        }
    }
    let statistics = fields.offset();
    if !structural {
        check_statistics(&mut fields, None)?;
    }
    let root = fields.offset();
    let range_root = fields.fixed_bytes::<DIGEST_LENGTH>()?;
    let digest = fields.offset();
    if !structural {
        read_content_digest(&mut fields, registry)?;
    }
    let packs = fields.offset();
    for _ in 0..fields.array()? {
        read_pack_member(&mut fields)?;
    }
    let pack_end = fields.offset();
    fields.finish()?;
    Ok(Claims {
        range_root,
        unverified: [
            Some((Claim::TypeRuns, &payload[runs..graphs])),
            Some((Claim::GraphDirectory, &payload[graphs..statistics])),
            (!structural).then(|| (Claim::Statistics, &payload[statistics..root])),
            (!structural).then(|| (Claim::ContentDigest, &payload[digest..packs])),
            Some((Claim::PackMembers, &payload[packs..pack_end])),
        ],
    })
}

#[cfg(test)]
mod tests {
    use crate::v2::forward::result::{ContentFinding, FrameFoldChange, PointChange, ResultCursor};
    use crate::v2::forward::session::{Event, Stream};
    use crate::v2::{FrameType, Header, Item, PayloadOutcome, ReadCapacity};

    use super::*;
    use core::num::NonZeroU64;

    const REGISTRY: NonZeroU64 = NonZeroU64::new(crate::v2::REGISTRY_VERSION).unwrap();

    #[test]
    fn forward_only_reports_failed_observed_prefix_claims() {
        use crate::v2::FrameRecordFinding;

        for (bytes, expected) in [
            (
                include_bytes!("../../../tests/fixtures/v2/P5/index-each-claim.type_runs.bin")
                    .as_slice(),
                None,
            ),
            (
                include_bytes!("../../../tests/fixtures/v2/P5/index-each-claim.head.bin")
                    .as_slice(),
                Some(PrefixClaim::Head),
            ),
            (
                include_bytes!("../../../tests/fixtures/v2/P5/index-each-claim.range_root.bin")
                    .as_slice(),
                Some(PrefixClaim::RangeRoot),
            ),
            (
                include_bytes!("../../../tests/fixtures/v2/P7/canonical__check__first-difference__index.frame-count-one-too-high.bin")
                    .as_slice(),
                Some(PrefixClaim::FrameCount),
            ),
        ] {
            let mut offset = 0;
            let (index_offset, index_length) = loop {
                let item = Item::first(&bytes[offset..]).unwrap().unwrap();
                if let Some(frame) = item.frame().unwrap()
                    && frame.read_field(FrameField::FrameType).uint().unwrap()
                        == FrameType::Index as u64
                {
                    break (offset as u64, item.bytes().len() as u64);
                }
                offset += item.bytes().len();
            };
            let mut stream = Stream::new(ReadCapacity::default());
            let mut index_position = None;
            let mut mismatches = Vec::new();
            let mut unverified = Vec::new();
            let mut reported = None;
            for chunk in bytes.chunks(19) {
                stream
                    .feed(chunk, |event| match event {
                        Event::Frame {
                            segment,
                            position,
                            offset,
                            length,
                            frame_type,
                            payload,
                            ..
                        } if frame_type == Some(FrameType::Index as u64) => {
                            assert_eq!((segment, offset, length), (0, index_offset, index_length));
                            assert_eq!(payload, PayloadOutcome::Verified);
                            index_position = Some(position);
                        }
                        Event::IndexMismatch {
                            segment,
                            position,
                            claim,
                        } => {
                            assert_eq!((segment, Some(position)), (0, index_position));
                            mismatches.push(claim);
                        }
                        Event::IndexClaim(arrival, claim, bytes) => {
                            assert_eq!(Some(arrival.position), index_position);
                            assert_ne!(bytes, []);
                            unverified.push(claim as u8);
                        }
                        Event::Fold(frame) if frame.frame_type == Some(FrameType::Index as u64) => {
                            reported = Some(frame.index_read_findings().collect::<Vec<_>>());
                        }
                        _ => {}
                    })
                    .unwrap();
            }
            assert!(index_position.is_some());
            assert_eq!(mismatches, expected.as_slice());
            assert_eq!(unverified, [2, 3, 4, 6, 7]);
            let expected = expected.map(|claim| match claim {
                PrefixClaim::FrameCount | PrefixClaim::Head => FrameRecordFinding::IndexHeadMismatch,
                PrefixClaim::RangeRoot => FrameRecordFinding::IndexRangeRootMismatch,
            });
            assert_eq!(reported.as_deref(), Some(expected.as_slice()));
        }
    }

    #[test]
    fn prefix_and_eof_count_a_held_index_with_malformed_decoded_grammar() {
        use purrdf_lex::cbor::{Limits, decode};

        let bytes = include_bytes!("../../../tests/fixtures/v2/P5/index-intact.bin");
        let opener = Item::first(bytes).unwrap().unwrap();
        let mut predecessor = Header::decode(opener).unwrap().identifier().unwrap();
        let mut offset = opener.bytes().len();
        let index = loop {
            let item = Item::first(&bytes[offset..]).unwrap().unwrap();
            let frame = item.frame().unwrap().unwrap();
            if frame.read_field(FrameField::FrameType).uint().unwrap() == FrameType::Index as u64 {
                break frame;
            }
            predecessor = frame
                .check_link(&predecessor, None, REGISTRY)
                .effective_identifier
                .unwrap();
            offset += item.bytes().len();
        };
        let mut payload = index
            .read_field(FrameField::Payload)
            .bytes()
            .unwrap()
            .to_vec();
        payload[0] = 0x80;
        let mut damaged = index.bytes().to_vec();
        let payload_start = index.start(FrameField::Identifier) - payload.len();
        damaged[payload_start..payload_start + payload.len()].copy_from_slice(&payload);
        let digest = crate::v2::payload::payload_digest(&payload);
        let digest_end = index.start(FrameField::Storage);
        damaged[digest_end - digest.len()..digest_end].copy_from_slice(&digest);
        let frame = Item::first(&damaged)
            .unwrap()
            .unwrap()
            .frame()
            .unwrap()
            .unwrap();
        let identifier = frame
            .check_link(&predecessor, None, REGISTRY)
            .computed_identifier
            .unwrap();
        let identifier_end = index.start(FrameField::Signatures);
        damaged[identifier_end - identifier.len()..identifier_end].copy_from_slice(&identifier);

        let mut stream = Stream::new(ReadCapacity::default());
        stream.feed(&bytes[..offset], |_| {}).unwrap();
        stream.feed(&[0xf6], |_| {}).unwrap();
        stream
            .feed(&damaged, |event| {
                assert!(!matches!(event, Event::IndexClaim(..)));
            })
            .unwrap();
        let mut cursor = ResultCursor::default();
        let mut live = None;
        let mut sealed_report = Vec::new();
        let before = stream
            .result_delta(false, &mut cursor, |change| {
                if let FrameFoldChange::Set(frame) = change {
                    live = Some(frame.findings);
                    // Apply the reporter's independent late-layout notice to
                    // this native index record without changing its wire checks.
                    let notice = crate::v2::forward::SealNotice::ClearIndexLayout {
                        segment: frame.segment,
                        canonical_header: None,
                        earlier_indexes: true,
                    };
                    frame
                        .write_read_result_with_sealing(None, &[], &[notice], &mut sealed_report)
                        .unwrap();
                }
            })
            .unwrap();
        assert!(
            before
                .iter()
                .any(|change| change == PointChange::LeftOut(2))
        );
        let mut findings = Vec::new();
        let observed = stream
            .observe_end(&mut |frame| findings.push(frame.findings))
            .unwrap();
        assert_eq!(observed.point.left_out, 2);
        let [index] = findings.as_slice() else {
            panic!("only the index frame was held");
        };
        assert_eq!(live.as_ref(), Some(index));
        assert_eq!(index.wire, None);
        assert!(matches!(index.content, Some(ContentFinding::Malformed(_))));
        let record = decode(&sealed_report, Limits::default()).unwrap();
        let fields = record.as_array().unwrap();
        assert_eq!(fields[8], decode(&[0x82, 3, 2], Limits::default()).unwrap());
        let [layout] = fields[10].as_array().unwrap().as_slice() else {
            panic!("the late layout must replace the earlier content finding");
        };
        let fields = layout.as_array().unwrap();
        assert_eq!(fields[0], decode(&[7], Limits::default()).unwrap());
        assert_eq!(
            fields[1],
            decode(&[0x82, 2, 10], Limits::default()).unwrap()
        );
        let after = stream.result_delta(false, &mut cursor, |_| {}).unwrap();
        assert!(after.iter().next().is_none());
    }
}
