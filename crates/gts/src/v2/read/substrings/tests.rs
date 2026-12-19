// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use core::cell::Cell;
use std::borrow::Cow;

use super::*;
use crate::cose::{SigningKeyRef, composite};
use crate::v2::signature::{COMPOSITE, key_identifier};
use crate::v2::{
    BlobIndexes, BlobSegmentOptions, CompositeSigning, FrameCompression, FrameField, HeldKey, Item,
    SummaryLaw, read_with_limits_and_signature_inputs, write_indexed_blob_segment,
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
