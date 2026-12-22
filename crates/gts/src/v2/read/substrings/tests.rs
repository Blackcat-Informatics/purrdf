// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use core::cell::Cell;
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::num::NonZeroUsize;
use std::ops::Range;

use purrdf_core::canonical_labelling::{LabellingCapacity, Limit};

use super::*;
use crate::cose::{SigningKeyRef, composite};
use crate::v2::signature::{COMPOSITE, key_identifier};
use crate::v2::summary::{UnitFilter, unit_keys};
use crate::v2::{
    BlobIndexes, BlobSegmentOptions, CompositeSigning, FrameCompression, FrameField, HeldKey, Item,
    PackMember, SegmentWriter, StringIndex, SummaryLaw, read_with_limits_and_signature_inputs,
    write_indexed_blob_segment,
};

/// Query the exact verified occurrence from one whole read. A trusted negative
/// never requests its body, but a limit refusal and an untrusted negative do.
#[test]
fn whole_substring_selection_confirms_only_after_deciding_whether_to_scan() {
    let audience = b"authorized";
    let bytes = b"kayakayak".repeat(128);
    let signer = composite::SigningKey::from_bytes(&[42; 64]).unwrap();
    let public = signer.verifying_key().to_bytes();
    let key_id = key_identifier(COMPOSITE, &public);
    let signatures = SignatureInputs::new(
        vec![key_id],
        vec![HeldKey {
            key_id,
            algorithm: COMPOSITE,
            public_key: &public,
        }],
    );
    let file = write_indexed_blob_segment(
        &bytes,
        Vec::new(),
        BlobSegmentOptions {
            media_type: Some("text/plain"),
            compression: Some(FrameCompression::level(3).unwrap()),
            indexes: BlobIndexes::AllApplicable,
            law: SummaryLaw::ExclusionAttested,
            signers: &[SigningKeyRef::Composite(&signer)],
            signing: CompositeSigning::Deterministic,
            parity: true,
        },
    )
    .unwrap();
    let limits = ReadLimits::default();
    let read = WholeSubstringRead::read(&file, limits, &signatures, audience).unwrap();
    let [target] = read.occurrences(audience).collect::<Vec<_>>()[..] else {
        panic!("expected one exact direct blob");
    };
    assert!(matches!(read.blobs[0].bytes, Cow::Owned(_)));
    assert_eq!(
        target,
        SubstringTarget {
            segment: 0,
            position: 0,
            member: None,
            name: ValueName::of(&bytes),
        }
    );
    let fetched = Cell::new(0);
    let observe = |length| fetched.set(fetched.get() + length);
    let negative = read
        .search_observed(target, audience, b"yam", 1, |_| unreachable!(), observe)
        .unwrap();
    assert_eq!(negative.plan.decision, SubstringDecision::Exclude);
    assert_eq!(negative.plan.target, target);
    assert!(negative.plan.index_id.is_some());
    assert_eq!(negative.plan.signer, Some(key_id));
    assert_eq!(negative.coverage, SubstringCoverage::Excluded);
    assert_eq!(fetched.get(), 0);
    let unknown = read
        .search_observed(target, audience, b"yam", 0, |_| unreachable!(), observe)
        .unwrap();
    assert_eq!(unknown.plan.decision, SubstringDecision::Unknown);
    assert_eq!(unknown.plan.index_id, None);
    let body_bytes = bytes.len() as u64;
    assert_eq!(unknown.coverage, SubstringCoverage::Scanned { body_bytes });
    assert_eq!(fetched.get(), body_bytes);

    let short_budget = read.probe(target, audience, b"kayakayak", 4);
    assert_eq!(short_budget.decision, SubstringDecision::Unknown);
    assert_eq!(short_budget.index_id, None);
    let exact_budget = read.probe(target, audience, b"kayakayak", 7);
    assert_eq!(exact_budget.decision, SubstringDecision::Possible);
    assert_eq!(exact_budget.index_id, negative.plan.index_id);

    let mut offsets = Vec::new();
    let present = read
        .search(target, audience, b"kayak", 3, |offset| offsets.push(offset))
        .unwrap();
    assert_eq!(present.plan.decision, SubstringDecision::Possible);
    assert_eq!(present.plan.index_id, negative.plan.index_id);
    assert_eq!(present.plan.signer, None);
    assert!(
        offsets
            .into_iter()
            .eq((0..128).flat_map(|n| [9 * n, 9 * n + 4]))
    );

    let untrusted =
        WholeSubstringRead::read(&file, limits, &SignatureInputs::default(), audience).unwrap();
    let absent = untrusted
        .search_observed(target, audience, b"yam", 1, |_| unreachable!(), observe)
        .unwrap();
    assert_eq!(absent.plan.decision, SubstringDecision::Unknown);
    assert_eq!(absent.plan.index_id, negative.plan.index_id);
    assert_eq!(absent.plan.signer, None);
    assert_eq!(absent.coverage, SubstringCoverage::Scanned { body_bytes });
    assert_eq!(fetched.get(), 2 * body_bytes);

    let wrong_length = SubstringTarget {
        name: ValueName {
            length: body_bytes - 1,
            ..target.name
        },
        ..target
    };
    let incomplete = [
        read.search(wrong_length, audience, b"yam", 1, |_| unreachable!()),
        read.search(
            SubstringTarget {
                position: 1,
                ..target
            },
            audience,
            b"yam",
            1,
            |_| unreachable!(),
        ),
        read.search(target, b"other", b"yam", 1, |_| unreachable!()),
    ];
    for result in incomplete {
        let result = result.unwrap();
        assert_eq!(result.plan.decision, SubstringDecision::Unknown);
        assert_eq!(result.plan.index_id, None);
        assert_eq!(result.coverage, SubstringCoverage::Incomplete);
    }
    assert!(read.occurrences(b"other").next().is_none());

    let mut torn = file.clone();
    torn.push(0x5a);
    let torn = WholeSubstringRead::read(&torn, limits, &signatures, audience).unwrap();
    assert_eq!(
        torn.search(target, audience, b"yam", 1, |_| unreachable!())
            .unwrap()
            .coverage,
        SubstringCoverage::Incomplete,
    );

    let opener = Item::first(&file).unwrap().unwrap();
    let item = Item::first(&file[opener.bytes().len()..]).unwrap().unwrap();
    let frame = item.frame().unwrap().unwrap();
    let stored = frame.field(FrameField::Payload);
    let last = stored.as_ptr().addr() - file.as_ptr().addr() + stored.len() - 1;
    let mut damaged = file.clone();
    damaged[last] ^= 1;
    let ReadGraph::Second(recovery) =
        read_with_limits_and_signature_inputs(&damaged, limits, &signatures).unwrap()
    else {
        panic!("expected a generation 2 parity result");
    };
    assert_eq!(recovery.repaired.as_deref(), Some(file.as_slice()));
    let damaged = WholeSubstringRead::read(&damaged, limits, &signatures, audience).unwrap();
    let after_damage = damaged
        .search(target, audience, b"yam", 1, |_| unreachable!())
        .unwrap();
    assert_eq!(after_damage.plan.decision, SubstringDecision::Unknown);
    assert_eq!(after_damage.plan.index_id, None);
    assert_eq!(after_damage.coverage, SubstringCoverage::Incomplete);
}

/// Compare ordered direct decisions with transposed membership and compressed
/// runs of positive ordinals on verified filters in one read and audience.
#[test]
fn whole_substring_plans_match_transposed_and_compressed_postings() {
    let authorized = b"authorized";
    let units = [
        b"abcdefghijklmnopqrstuvwxyz".as_slice(),
        b"abcdefghijklmnopqrstuvwxyz".as_slice(),
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZ".as_slice(),
        b"abcdefghijklmnopqrstuvwxy!".as_slice(),
    ];
    let laws = [
        Some(SummaryLaw::ExclusionAttested),
        Some(SummaryLaw::ExclusionAttested),
        Some(SummaryLaw::Candidate),
        None,
    ];
    let signer = composite::SigningKey::from_bytes(&[42; 64]).unwrap();
    let public = signer.verifying_key().to_bytes();
    let key_id = key_identifier(COMPOSITE, &public);
    let trusted = SignatureInputs::new(
        vec![key_id],
        vec![HeldKey {
            key_id,
            algorithm: COMPOSITE,
            public_key: &public,
        }],
    );
    let mut writer = SegmentWriter::new_structural_indexed(Vec::new()).unwrap();
    let payload_bytes = units.iter().map(|body| body.len()).sum();
    let pack = writer
        .add_pack(
            &units.map(PackMember::Chunk),
            NonZeroUsize::new(payload_bytes).unwrap(),
        )
        .unwrap();
    let written: Vec<_> = units
        .iter()
        .zip(laws)
        .enumerate()
        .map(|(member, (body, law))| {
            law.map(|law| {
                let name = ValueName::of(body);
                let index = StringIndex {
                    target_position: pack.position,
                    member: Some(member as u64),
                    target_name: name.digest,
                    target_length: name.length,
                    law,
                    filter: UnitFilter::for_unit(body, 0).unwrap(),
                };
                let id = writer.add_string_index(&index).unwrap();
                (id, index.filter)
            })
        })
        .collect();
    writer
        .add_signed_commit_with_mode(
            &[SigningKeyRef::Composite(&signer)],
            CompositeSigning::Deterministic,
        )
        .unwrap();
    writer
        .close_indexed(Limit::new(0), &mut LabellingCapacity::new(0, 0))
        .unwrap();
    let file = writer.into_inner();
    let long_literal = vec![b'q'; 4096];
    let mut limits = ReadLimits::default();
    limits.second_generation.payload.decoded_bytes_per_frame = long_literal.len() as u64;
    let untrusted = SignatureInputs::default();
    for (inputs, signer_is_trusted) in [(&trusted, true), (&untrusted, false)] {
        let read = WholeSubstringRead::read(&file, limits, inputs, authorized).unwrap();
        let targets: Vec<_> = read.occurrences(authorized).collect();
        assert_eq!(targets.len(), units.len());
        for (ordinal, target) in targets.iter().enumerate() {
            assert_eq!(target.member, Some(ordinal as u64));
            assert_eq!(
                read.occurrence(*target)
                    .unwrap()
                    .index
                    .as_ref()
                    .map(|index| index.identifier),
                written[ordinal].as_ref().map(|(id, _)| *id),
            );
        }
        let negative = read.probe(targets[0], authorized, b"yam", 1);
        let expected = if signer_is_trusted {
            SubstringDecision::Exclude
        } else {
            SubstringDecision::Unknown
        };
        assert_eq!(negative.decision, expected);
        assert_eq!(negative.signer, signer_is_trusted.then_some(key_id));
        let candidate = read.probe(targets[2], authorized, b"yam", 1);
        assert_eq!(candidate.decision, SubstringDecision::Unknown);
        assert!(candidate.index_id.is_some());
        assert_eq!(
            read.probe(targets[2], authorized, b"ABC", 1).decision,
            SubstringDecision::Possible
        );

        let too_short = read.probe(targets[0], authorized, b"ab", 0);
        assert_eq!(too_short.decision, SubstringDecision::Unknown);
        assert_eq!(too_short.index_id, None);
        let at_limit = read.probe(targets[0], authorized, &long_literal, u64::MAX);
        assert_eq!(at_limit.index_id, written[0].as_ref().map(|(id, _)| *id));
        for literal in [
            b"ab".as_slice(),
            b"abcdefghijklmnopq",
            b"yam",
            b"ABC",
            &long_literal,
        ] {
            compare_posting_layouts(&read, &targets, &written, literal);
        }

        let mut short_limits = limits;
        short_limits
            .second_generation
            .payload
            .decoded_bytes_per_frame -= 1;
        let below_limit =
            WholeSubstringRead::read(&file, short_limits, inputs, authorized).unwrap();
        assert!(
            below_limit
                .occurrences(authorized)
                .eq(targets.iter().copied())
        );
        let long_refusal = below_limit.probe(targets[0], authorized, &long_literal, u64::MAX);
        assert_eq!(long_refusal.decision, SubstringDecision::Unknown);
        assert_eq!(long_refusal.index_id, None);
        compare_posting_layouts(&below_limit, &targets, &written, &long_literal);
    }
}

fn compare_posting_layouts(
    read: &WholeSubstringRead<'_>,
    targets: &[SubstringTarget],
    written: &[Option<(Digest, UnitFilter)>],
    literal: &[u8],
) {
    let audience = read.audience;
    let mut partitions = BTreeMap::<_, Vec<usize>>::new();
    for target in read.occurrences(audience) {
        let ordinal = usize::try_from(target.member.unwrap()).unwrap();
        assert_eq!(targets[ordinal], target);
        if let Some(index) = read.occurrence(target).unwrap().index.as_ref() {
            partitions
                .entry((index.attested, index.signer))
                .or_default()
                .push(ordinal);
        }
    }
    let keys = unit_keys(literal).unwrap();
    let work = u64::try_from(literal_probe_work(literal.len())).unwrap();
    let mut transposed = vec![None; targets.len()];
    let mut compressed = vec![None; targets.len()];
    let mut incomplete_postings = vec![None; targets.len()];
    for ordinals in partitions.values() {
        let columns: Vec<Vec<bool>> = keys
            .iter()
            .map(|&key| {
                ordinals
                    .iter()
                    .map(|&ordinal| written[ordinal].as_ref().unwrap().1.may_contain_key(key))
                    .collect()
            })
            .collect();
        let postings: Vec<_> = columns.iter().map(|column| posting_runs(column)).collect();
        let without_one_key = &postings[..postings.len().saturating_sub(1)];
        for (column_offset, &ordinal) in ordinals.iter().enumerate() {
            transposed[ordinal] = Some(columns.iter().all(|column| column[column_offset]));
            compressed[ordinal] = compressed_membership(&postings, keys.len(), column_offset);
            incomplete_postings[ordinal] =
                compressed_membership(without_one_key, keys.len(), column_offset);
        }
        if literal.len() == 17 && ordinals.as_slice() == [0, 1] {
            assert!(
                postings
                    .iter()
                    .all(|runs| { runs.len() == 1 && runs[0].start == 0 && runs[0].end == 2 })
            );
        }
    }
    let missing = SubstringTarget {
        member: Some(9),
        ..targets[0]
    };
    let order = [
        targets[1], targets[0], missing, targets[2], targets[0], targets[3],
    ];
    let probes: Vec<_> = order
        .into_iter()
        .enumerate()
        .map(|(index, target)| SubstringProbe {
            target,
            probe_limit: if index == 1 {
                work.saturating_sub(1)
            } else {
                work
            },
        })
        .collect();
    let direct = read
        .probe_plans(&probes, audience, literal, u64::MAX)
        .unwrap();
    for membership in [&transposed, &compressed, &incomplete_postings] {
        let cached: Vec<_> = probes
            .iter()
            .map(|probe| {
                let column = targets
                    .iter()
                    .position(|target| *target == probe.target)
                    .and_then(|ordinal| membership[ordinal]);
                cached_plan(read, *probe, audience, literal, column)
            })
            .collect();
        assert_eq!(cached, direct);
    }
    for membership in [&transposed, &compressed] {
        let populated = membership[0].unwrap();
        let probe = SubstringProbe {
            target: targets[0],
            probe_limit: work,
        };
        let refused = cached_plan(read, probe, b"other", literal, Some(populated));
        assert_eq!(
            refused,
            SubstringPlan {
                target: probe.target,
                decision: SubstringDecision::Unknown,
                index_id: None,
                signer: None,
            }
        );
    }
}

fn posting_runs(present: &[bool]) -> Vec<Range<usize>> {
    let mut runs: Vec<Range<usize>> = Vec::new();
    for (ordinal, &present) in present.iter().enumerate() {
        if !present {
            continue;
        }
        if let Some(run) = runs.last_mut()
            && run.end == ordinal
        {
            run.end = ordinal + 1;
        } else {
            runs.push(ordinal..ordinal + 1);
        }
    }
    runs
}

fn compressed_membership(
    postings: &[Vec<Range<usize>>],
    key_count: usize,
    ordinal: usize,
) -> Option<bool> {
    (postings.len() == key_count).then(|| {
        postings
            .iter()
            .all(|runs| runs.iter().any(|run| run.contains(&ordinal)))
    })
}

fn cached_plan(
    read: &WholeSubstringRead<'_>,
    probe: SubstringProbe,
    audience: &[u8],
    literal: &[u8],
    present: Option<bool>,
) -> SubstringPlan {
    let target = probe.target;
    let unknown = SubstringPlan {
        target,
        decision: SubstringDecision::Unknown,
        index_id: None,
        signer: None,
    };
    if audience != read.audience
        || literal.len() < 3
        || literal.len() as u64 > read.literal_limit
        || literal_probe_work(literal.len()) > u128::from(probe.probe_limit)
    {
        return unknown;
    }
    let Some(present) = present else {
        return read.probe(probe.target, audience, literal, probe.probe_limit);
    };
    let Some(index) = read
        .occurrence(target)
        .and_then(|occurrence| occurrence.index.as_ref())
    else {
        return unknown;
    };
    let signer = if !present && index.attested {
        index.signer
    } else {
        None
    };
    let decision = if present {
        SubstringDecision::Possible
    } else if signer.is_some() {
        SubstringDecision::Exclude
    } else {
        SubstringDecision::Unknown
    };
    SubstringPlan {
        target,
        decision,
        index_id: Some(index.identifier),
        signer,
    }
}
