// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The labelling credit of a whole read shared by a Bundle and its nested
//! files: exact exhaustion, the failing debit one unit short, the stage and the
//! nested file of each stop, and the signal observed at a debit.

use std::sync::atomic::{AtomicU64, Ordering};

use purrdf_core::StopSignal;
use purrdf_gts::v2::sealing::{RecipientInput, SealingInputs, SegmentInput};
use purrdf_gts::v2::{
    BudgetResource, HeldKey, ReadFailure, ReadGraph, ReadLimits, ReadStop, ReadStopped,
    SignatureInputs, StageTag, StoppedChild, WholeFileRead, read_second_only_with_file_outcome,
    read_with_inputs,
};
use purrdf_hash::hex;
use purrdf_lex::json;

const BUNDLE: &[u8] = include_bytes!("fixtures/v2/PF-bundle/bundle-read-order.bin");

/// The labelling cost of the outer file, then of its three nested files in
/// ascending order of their names.
const OUTER: u64 = 1230;
const CHILDREN: [u64; 3] = [24, 636, 24];

/// A signal that is observed at its `n`th poll and at every poll after it.
#[derive(Debug)]
struct StopAt {
    polls: AtomicU64,
    at: u64,
}

impl StopAt {
    const fn new(at: u64) -> Self {
        Self {
            polls: AtomicU64::new(0),
            at,
        }
    }
}

impl StopSignal for StopAt {
    fn stopped(&self) -> bool {
        self.polls.fetch_add(1, Ordering::Relaxed) + 1 >= self.at
    }
}

fn limits(labelling_units: u64) -> ReadLimits {
    let mut limits = ReadLimits::default();
    limits.work.labelling_units = labelling_units;
    limits
}

fn read(labelling_units: u64, stop: Option<&StopAt>) -> Result<Vec<[u8; 32]>, ReadStop> {
    let keys = stop.map_or_else(SignatureInputs::default, |stop| {
        SignatureInputs::default().with_stop(stop)
    });
    match read_second_only_with_file_outcome(BUNDLE, limits(labelling_units), &keys, None) {
        Ok(WholeFileRead::Opened(file)) => {
            let ReadGraph::Second(graph) = file.graph else {
                panic!("the Bundle is generation 2");
            };
            Ok(graph
                .nested_bundle_reads()
                .iter()
                .map(|nested| nested.digest)
                .collect())
        }
        Ok(_) => panic!("the Bundle opens"),
        Err(error) => match error.failure {
            ReadFailure::Stopped(stop) => Err(stop),
            other => panic!("unexpected failure {other:?}"),
        },
    }
}

fn budget(stage: StageTag) -> ReadStopped {
    ReadStopped::Budget {
        resource: BudgetResource::Labelling,
        stage,
    }
}

/// The outer file spends 1230 and its children 24, 636 and 24 in ascending
/// order of name, so 1914 completes and every smaller credit stops at the
/// first debit it cannot cover, naming the stage and the nested file.
#[test]
fn the_labelling_credit_is_shared_by_the_outer_file_and_its_nested_files() {
    let total: u64 = OUTER + CHILDREN.iter().sum::<u64>();
    assert_eq!(total, 1914);
    let names = read(total, None).expect("the exact credit completes");
    assert_eq!(names.len(), 3);
    let child = |index: usize| {
        Some(StoppedChild {
            name: names[index],
            depth: 1,
        })
    };
    let cases = [
        (OUTER - 1, StageTag::FoldLabelling, None),
        (OUTER, StageTag::OwnFoldLabelling, child(0)),
        (OUTER + CHILDREN[0] - 1, StageTag::FoldLabelling, child(0)),
        (OUTER + CHILDREN[0], StageTag::OwnFoldLabelling, child(1)),
        (
            OUTER + CHILDREN[0] + CHILDREN[1] - 1,
            StageTag::FoldLabelling,
            child(1),
        ),
        (
            OUTER + CHILDREN[0] + CHILDREN[1],
            StageTag::OwnFoldLabelling,
            child(2),
        ),
        (total - 1, StageTag::FoldLabelling, child(2)),
    ];
    for (credit, stage, nested) in cases {
        let stop = read(credit, None).expect_err("one unit short of a debit stops the read");
        assert_eq!(stop.stopped, budget(stage), "credit {credit}");
        assert_eq!(stop.stage, Some(stage), "credit {credit}");
        assert_eq!(stop.child, nested, "credit {credit}");
    }
}

/// A signal observed at the point of a failing debit is a cancellation, and
/// the stage of the stop is the stage of that debit.
#[test]
fn a_signal_at_the_point_of_a_failing_debit_cancels_instead_of_refusing() {
    let credit = OUTER + CHILDREN[0];
    // Count the polls of the read that fails at its first debit of child 2:
    // the failing debit is the last poll.
    let counter = StopAt::new(u64::MAX);
    assert!(read(credit, Some(&counter)).is_err());
    let polls = counter.polls.load(Ordering::Relaxed);
    let names = read(u64::MAX, None).unwrap();
    let stop = read(credit, Some(&StopAt::new(polls))).expect_err("the signal is observed");
    assert_eq!(stop.stopped, ReadStopped::Cancelled);
    assert_eq!(stop.stage, Some(StageTag::OwnFoldLabelling));
    assert_eq!(
        stop.child,
        Some(StoppedChild {
            name: names[1],
            depth: 1
        })
    );
    // One poll earlier the signal is observed before the previous debit.
    let earlier = read(credit, Some(&StopAt::new(polls - 1))).expect_err("stops earlier");
    assert_eq!(earlier.stopped, ReadStopped::Cancelled);
}

/// A read with the cryptographic credit `credit` of `bytes` under `keys`.
fn read_cryptographic(
    bytes: &[u8],
    credit: u64,
    keys: &SignatureInputs<'_>,
    sealing: Option<&SealingInputs>,
) -> Result<Vec<[u8; 32]>, ReadStop> {
    let mut limits = ReadLimits::default();
    limits.work.cryptographic_units = credit;
    match read_second_only_with_file_outcome(bytes, limits, keys, sealing) {
        Ok(WholeFileRead::Opened(file)) => {
            let ReadGraph::Second(graph) = file.graph else {
                panic!("the file is generation 2");
            };
            Ok(graph
                .nested_bundle_reads()
                .iter()
                .map(|nested| nested.digest)
                .collect())
        }
        Ok(_) => panic!("the file opens"),
        Err(error) => match error.failure {
            ReadFailure::Stopped(stop) => Err(stop),
            other => panic!("unexpected failure {other:?}"),
        },
    }
}

fn cryptographic(stage: StageTag) -> ReadStopped {
    ReadStopped::Budget {
        resource: BudgetResource::Cryptographic,
        stage,
    }
}

/// The caller key inputs of the frozen `bundle-signed-file-whole` case: two
/// trusted and two held composite keys.
fn signed_inputs<'a>(held_bytes: &'a [Vec<u8>], manifest: &json::Value) -> SignatureInputs<'a> {
    let read = &manifest["cases"][0]["read"];
    let id = |text: &json::Value| -> [u8; 32] {
        hex::decode(text.as_str().unwrap())
            .unwrap()
            .try_into()
            .unwrap()
    };
    let trusted = read["trusted_keys"]
        .as_array()
        .unwrap()
        .iter()
        .map(id)
        .collect();
    let held = read["held_keys"]
        .as_array()
        .unwrap()
        .iter()
        .zip(held_bytes)
        .map(|(key, public_key)| HeldKey {
            key_id: id(&key[0]),
            algorithm: 2,
            public_key,
        })
        .collect();
    SignatureInputs::new(trusted, held)
}

const SIGNED: &[u8] = include_bytes!("fixtures/v2/PF-bundle/bundle-signed-file-whole.bin");
const SIGNED_CASE: &str = include_str!("fixtures/v2/PF-bundle/bundle-signed-file-whole.json");

/// The two trusted and two held keys cost 1664 per invocation, and the two
/// signatures of the nested file cost 68 each, so the outer file spends 1664
/// and its nested file 1800: 3464 completes and each smaller credit stops at
/// the first debit it cannot cover, in the nested file.
#[test]
fn the_cryptographic_credit_is_shared_by_the_outer_file_and_its_nested_file() {
    let manifest = json::read(SIGNED_CASE).unwrap();
    let held_bytes: Vec<Vec<u8>> = manifest["cases"][0]["read"]["held_keys"]
        .as_array()
        .unwrap()
        .iter()
        .map(|key| hex::decode(key[2].as_str().unwrap()).unwrap())
        .collect();
    let keys = signed_inputs(&held_bytes, &manifest);
    let names = read_cryptographic(SIGNED, 3464, &keys, None).expect("the exact credit completes");
    assert_eq!(names.len(), 1);
    let child = Some(StoppedChild {
        name: names[0],
        depth: 1,
    });
    let cases = [
        // After the outer file's 1664, five units cannot cover the next scan.
        (1669, StageTag::KeyInputValidation),
        // The outer file's schedule takes the whole credit.
        (1664, StageTag::KeyInputValidation),
        // One unit short of the second signature of the nested file.
        (3463, StageTag::SignatureVerification),
    ];
    for (credit, stage) in cases {
        let stop = read_cryptographic(SIGNED, credit, &keys, None)
            .expect_err("a credit one debit short stops the read");
        assert_eq!(stop.stopped, cryptographic(stage), "credit {credit}");
        assert_eq!(stop.stage, Some(stage), "credit {credit}");
        assert_eq!(stop.child, child, "credit {credit}");
    }
}

/// A signal observed at the entry of the nested file's key schedule is a
/// cancellation of the tag 9 stage in that file, also where the credit would
/// have refused the next debit.
#[test]
fn a_signal_at_the_entry_of_a_nested_key_schedule_cancels_that_file() {
    let manifest = json::read(SIGNED_CASE).unwrap();
    let held_bytes: Vec<Vec<u8>> = manifest["cases"][0]["read"]["held_keys"]
        .as_array()
        .unwrap()
        .iter()
        .map(|key| hex::decode(key[2].as_str().unwrap()).unwrap())
        .collect();
    let counter = StopAt::new(u64::MAX);
    let keys = signed_inputs(&held_bytes, &manifest).with_stop(&counter);
    assert!(read_cryptographic(SIGNED, 1664, &keys, None).is_err());
    let polls = counter.polls.load(Ordering::Relaxed);
    // The last poll is the failing debit and the one before is the entry.
    let entry = StopAt::new(polls - 1);
    let keys = signed_inputs(&held_bytes, &manifest).with_stop(&entry);
    let stop = read_cryptographic(SIGNED, 1664, &keys, None).expect_err("the signal is observed");
    assert_eq!(stop.stopped, ReadStopped::Cancelled);
    assert_eq!(stop.stage, Some(StageTag::KeyInputValidation));
    assert_eq!(stop.child.map(|child| child.depth), Some(1));
}

fn hex32(text: &str) -> [u8; 32] {
    hex::decode(text).unwrap().try_into().unwrap()
}

/// One sealed frame under a direct segment key: the entry scan costs
/// `1 + ceil(69 / 8) = 10`, the opening of its 112 ciphertext bytes costs
/// `8 + 14 = 22`, and there is no unwrap.
#[test]
fn a_direct_segment_key_pays_its_scan_and_the_opening_and_no_unwrap() {
    const FILE: &[u8] = include_bytes!("fixtures/v2/P8/p8-aead.bin");
    let key: [u8; 32] = core::array::from_fn(|index| index as u8);
    let keys = SealingInputs::new(
        &[SegmentInput {
            id: [0x11; 32],
            key: &key,
        }],
        &[],
    )
    .unwrap();
    let signatures = SignatureInputs::default();
    read_cryptographic(FILE, 32, &signatures, Some(&keys)).expect("the exact credit completes");
    for (credit, stage) in [
        (31, StageTag::SealedOpening),
        (10, StageTag::SealedOpening),
        (9, StageTag::KeyInputValidation),
    ] {
        let stop = read_cryptographic(FILE, credit, &signatures, Some(&keys))
            .expect_err("a credit one debit short stops the read");
        assert_eq!(stop.stopped, cryptographic(stage), "credit {credit}");
    }
}

/// One recipient entry and one sealed frame: the entry scan `1 + ceil(70 / 8)
/// = 10`, the derivation of its public key `64 + 4 = 68`, the unwrap
/// `32 + 6 = 38` and the opening `8 + 14 = 22` come to 138.
#[test]
fn a_recipient_key_pays_its_derivation_its_unwrap_and_the_opening() {
    const FILE: &[u8] = include_bytes!("fixtures/v2/P8/p8-wrap-kat.bin");
    let seed: [u8; 32] = core::array::from_fn(|index| index as u8);
    let keys = SealingInputs::new(
        &[],
        &[RecipientInput {
            suite: 1,
            id: hex32("04daec4b3a41d304b3f412312ac806040c7e0e890233ec374dd133eb44788586"),
            seed: &seed,
        }],
    )
    .unwrap();
    let signatures = SignatureInputs::default();
    read_cryptographic(FILE, 138, &signatures, Some(&keys)).expect("the exact credit completes");
    for (credit, stage) in [
        (137, StageTag::SealedOpening),
        (115, StageTag::SealedKeyResolution),
        (77, StageTag::KeyInputValidation),
        (9, StageTag::KeyInputValidation),
    ] {
        let stop = read_cryptographic(FILE, credit, &signatures, Some(&keys))
            .expect_err("a credit one debit short stops the read");
        assert_eq!(stop.stopped, cryptographic(stage), "credit {credit}");
    }
}

/// The canonical check runs the labelling of the own fold again for a segment
/// that claims the canonical form: 691 for the own fold, 691 for the fold of
/// the file and 691 for the check. A file that does not claim it pays the first
/// two runs only.
#[test]
fn the_canonical_check_of_a_claiming_segment_pays_a_third_labelling() {
    fn stage_at(bytes: &[u8], credit: u64) -> Option<StageTag> {
        let mut limits = ReadLimits::default();
        limits.work.labelling_units = credit;
        match read_second_only_with_file_outcome(bytes, limits, &SignatureInputs::default(), None) {
            Ok(_) => None,
            Err(error) => match error.failure {
                ReadFailure::Stopped(stop) => stop.stage,
                other => panic!("unexpected failure {other:?}"),
            },
        }
    }
    const CLAIMING: &[u8] = include_bytes!(
        "fixtures/v2/P7/canonical__check__first-difference__content_digest.digest-of-zeros.bin"
    );
    const UNCLAIMING: &[u8] = include_bytes!("fixtures/v2/P7/canonical__check__not-claimed.bin");
    assert_eq!(stage_at(CLAIMING, 2073), None);
    assert_eq!(stage_at(CLAIMING, 2072), Some(StageTag::CanonicalCheck));
    assert_eq!(stage_at(CLAIMING, 1382), Some(StageTag::CanonicalCheck));
    assert_eq!(stage_at(CLAIMING, 1381), Some(StageTag::FoldLabelling));
    assert_eq!(stage_at(UNCLAIMING, 776), None);
    assert_eq!(stage_at(UNCLAIMING, 775), Some(StageTag::FoldLabelling));
}

/// The entry points that return a graph charge the caller key-input schedule of
/// the outer file as well: the two trusted and two held keys cost 1664, so a
/// credit of 1663 stops at tag 9 before any byte of the file is read, and a
/// credit that covers the whole read completes.
#[test]
fn the_graph_entry_point_charges_the_key_inputs_of_the_outer_file() {
    let manifest = json::read(SIGNED_CASE).unwrap();
    let held_bytes: Vec<Vec<u8>> = manifest["cases"][0]["read"]["held_keys"]
        .as_array()
        .unwrap()
        .iter()
        .map(|key| hex::decode(key[2].as_str().unwrap()).unwrap())
        .collect();
    let keys = signed_inputs(&held_bytes, &manifest);
    let read = |credit: u64| {
        let mut limits = ReadLimits::default();
        limits.work.cryptographic_units = credit;
        read_with_inputs(SIGNED, limits, &keys, None)
            .map(|_| ())
            .map_err(|error| error.failure)
    };
    assert!(read(3464).is_ok());
    let failure = read(1663).expect_err("the outer schedule is charged");
    let ReadFailure::Stopped(stop) = failure else {
        panic!("unexpected failure {failure:?}");
    };
    assert_eq!(stop.stopped, cryptographic(StageTag::KeyInputValidation));
    assert_eq!(stop.child, None);
}
