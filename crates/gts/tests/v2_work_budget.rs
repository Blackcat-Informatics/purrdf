// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The work budget of a whole read: the two credits shared by a Bundle and the
//! nested files of its breadth-first traversal (exact exhaustion, the failing
//! debit one unit short, repeated key schedules, the stage and nested file of
//! each stop, cancellation, and the credits each nested result states), and
//! the cryptographic and canonical-check charges of a single file.

use std::sync::atomic::{AtomicU64, Ordering};

use purrdf_core::StopSignal;
use purrdf_gts::v2::sealing::{RecipientInput, SealingInputs, SegmentInput};
use purrdf_gts::v2::{
    BudgetResource, HeldKey, ReadFailure, ReadGraph, ReadLimits, ReadStop, ReadStopped,
    SignatureInputs, StageTag, StoppedChild, WholeFileRead, read_second_only_with_file_outcome,
    read_with_inputs,
};
use purrdf_hash::hex;
use purrdf_lex::{cbor, json};

const READ_ORDER: &[u8] = include_bytes!("fixtures/v2/PF-bundle/bundle-read-order.bin");
const SIGNED: &[u8] = include_bytes!("fixtures/v2/PF-bundle/bundle-signed-file-whole.bin");
const SIGNED_CASE: &str = include_str!("fixtures/v2/PF-bundle/bundle-signed-file-whole.json");
const WORK: &str = include_str!("fixtures/v2/PF-bundle/work.json");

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

/// The capacity each nested result states, in `nested_results` order: the
/// labelling and the cryptographic credit at the entry of its read.
type ChildCredits = Vec<[u64; 2]>;

/// A whole read of `bytes` with `limits`, returning the names of the nested
/// results and their stated credits, or the stop that ended the read.
fn read_bundle(
    bytes: &[u8],
    limits: ReadLimits,
    keys: &SignatureInputs<'_>,
) -> Result<(Vec<[u8; 32]>, ChildCredits), ReadStop> {
    let outcome = match read_second_only_with_file_outcome(bytes, limits, keys, None) {
        Ok(outcome) => outcome,
        Err(error) => match error.failure {
            ReadFailure::Stopped(stop) => return Err(stop),
            other => panic!("unexpected failure {other:?}"),
        },
    };
    let mut sidecar = Vec::new();
    outcome
        .write_nested_results(&mut sidecar, |_| panic!("the file is generation 2"))
        .unwrap();
    let decoded = cbor::decode_deterministic(&sidecar, cbor::Limits::DEFAULT).unwrap();
    let mut names = Vec::new();
    let mut credits = Vec::new();
    for record in decoded.as_array().unwrap() {
        let [name, depth, result] = record.as_array().unwrap().as_slice() else {
            panic!("a nested result has a name, a depth and a result");
        };
        assert_eq!(depth, &cbor::Value::from(1_u64));
        let name = name.as_array().unwrap()[1].as_bytes().unwrap();
        names.push(name.try_into().unwrap());
        let capacity = result.as_array().unwrap()[3].as_array().unwrap();
        let credit = |index: usize| u64::try_from(capacity[index].as_integer().unwrap()).unwrap();
        credits.push([credit(2), credit(3)]);
    }
    Ok((names, credits))
}

fn held_key_bytes(manifest: &json::Value) -> Vec<Vec<u8>> {
    manifest["cases"][0]["read"]["held_keys"]
        .as_array()
        .unwrap()
        .iter()
        .map(|key| hex::decode(key[2].as_str().unwrap()).unwrap())
        .collect()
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

/// The `read_stopped` value of a stop, in the encoding of the work cases.
fn stopped_value(stop: ReadStopped) -> Vec<u64> {
    match stop {
        ReadStopped::Budget { resource, stage } => {
            vec![1, resource as u64, u64::from(stage.code())]
        }
        ReadStopped::Cancelled => vec![2],
    }
}

fn numbers(value: &json::Value) -> Vec<u64> {
    value
        .as_array()
        .unwrap()
        .iter()
        .map(|number| number.as_u64().unwrap())
        .collect()
}

/// Every case of the frozen work vectors: the bundle case with only its named
/// initial credit changed. The labelling credit of `bundle-read-order` is
/// shared by the outer file and its three nested files; the cryptographic
/// credit of `bundle-signed-file-whole` pays the offered key lists again for
/// the nested file. An exact credit completes, every nested result states the
/// credits left at its entry, and one unit less stops at the last debit. A
/// short credit stops at the first debit it cannot cover with the unchanged
/// `read_stopped` value, the stage and the nested file, and returns no result.
/// A signal observed at a debit or at the entry of a nested key schedule is a
/// cancellation of that stage in that file.
#[test]
fn every_work_case_shares_the_credits_across_the_nested_reads() {
    let manifest = json::read(SIGNED_CASE).unwrap();
    let held_bytes = held_key_bytes(&manifest);
    let work = json::read(WORK).unwrap();
    let cases = work["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 11);
    for case in cases {
        let label = case["label"].as_str().unwrap();
        let (bytes, signed) = match case["base"].as_str().unwrap() {
            "bundle-read-order" => (READ_ORDER, false),
            "bundle-signed-file-whole" => (SIGNED, true),
            other => panic!("unknown base case {other}"),
        };
        let keys = || {
            if signed {
                signed_inputs(&held_bytes, &manifest)
            } else {
                SignatureInputs::default()
            }
        };
        let base_keys = keys();
        // The bundle cases state both credits at 2^64 - 1.
        let mut limits = ReadLimits::default();
        limits.work.labelling_units = u64::MAX;
        limits.work.cryptographic_units = u64::MAX;
        let (names, _) = read_bundle(bytes, limits, &base_keys).expect("the base case completes");
        let (resource, credit) = match (
            case["labelling_units"].as_u64(),
            case["cryptographic_units"].as_u64(),
        ) {
            (Some(units), None) => {
                limits.work.labelling_units = units;
                (BudgetResource::Labelling, units)
            }
            (None, Some(units)) => {
                limits.work.cryptographic_units = units;
                (BudgetResource::Cryptographic, units)
            }
            _ => panic!("{label}: exactly one credit is named"),
        };
        if case["stop"].is_null() {
            let (read, credits) = read_bundle(bytes, limits, &base_keys)
                .unwrap_or_else(|stop| panic!("{label}: the exact credit completes: {stop}"));
            assert_eq!(read, names, "{label}");
            if let Some(distinct) = case["distinct_reads"].as_u64() {
                assert_eq!(read.len() as u64, distinct, "{label}");
            }
            let (field, index) = match resource {
                BudgetResource::Labelling => ("child_labelling_credits", 0),
                BudgetResource::Cryptographic => ("child_cryptographic_credits", 1),
            };
            let stated: Vec<u64> = credits.iter().map(|credit| credit[index]).collect();
            assert_eq!(stated, numbers(&case[field]), "{label}");
            assert_eq!(case["remaining"].as_u64(), Some(0), "{label}");
            match resource {
                BudgetResource::Labelling => limits.work.labelling_units = credit - 1,
                BudgetResource::Cryptographic => limits.work.cryptographic_units = credit - 1,
            }
            let short = read_bundle(bytes, limits, &base_keys)
                .expect_err("no credit is left after the last debit of the exact credit");
            // The last debit of the exact credit is the labelling of the last
            // file fold, or the second signature of the nested file.
            let stage = match resource {
                BudgetResource::Labelling => StageTag::FoldLabelling,
                BudgetResource::Cryptographic => StageTag::SignatureVerification,
            };
            assert_eq!(
                short.stopped,
                ReadStopped::Budget { resource, stage },
                "{label}"
            );
            assert_eq!(short.stage, Some(stage), "{label}");
            continue;
        }
        let expected_child = case["child"].as_u64().map(|child| StoppedChild {
            name: names[usize::try_from(child).unwrap() - 1],
            depth: 1,
        });
        let stop = if let Some(signal) = case["signal"].as_str() {
            // Count the polls of the read without a signal: its last poll is
            // the failing debit of the case, and the poll before the first
            // debit of a key schedule is the entry of that schedule.
            let counter = StopAt::new(u64::MAX);
            read_bundle(bytes, limits, &keys().with_stop(&counter))
                .expect_err("the case credit stops the read");
            let polls = counter.polls.load(Ordering::Relaxed);
            let at = if signal.starts_with("before first debit") {
                polls
            } else if signal.contains("key schedule entry") {
                polls - 1
            } else {
                panic!("{label}: unknown signal {signal}");
            };
            let signal = StopAt::new(at);
            read_bundle(bytes, limits, &keys().with_stop(&signal))
                .expect_err("the signal is observed")
        } else {
            read_bundle(bytes, limits, &base_keys).expect_err("the short credit stops the read")
        };
        assert_eq!(
            stopped_value(stop.stopped),
            numbers(&case["stop"]),
            "{label}"
        );
        assert_eq!(stop.child, expected_child, "{label}");
        let stage = match &case["diagnostic_stage"] {
            json::Value::Null => case["stop"].as_array().unwrap()[2].as_u64(),
            present => {
                let present = numbers(present);
                assert_eq!(present[0], 2, "{label}: the stage is present");
                Some(present[1])
            }
        };
        assert_eq!(
            stop.stage.map(|stage| u64::from(stage.code())),
            stage,
            "{label}"
        );
    }
}

/// A read with the cryptographic credit `credit` of `bytes` under `keys`.
fn read_cryptographic(
    bytes: &[u8],
    credit: u64,
    keys: &SignatureInputs<'_>,
    sealing: Option<&SealingInputs>,
) -> Result<(), ReadStop> {
    let mut limits = ReadLimits::default();
    limits.work.cryptographic_units = credit;
    match read_second_only_with_file_outcome(bytes, limits, keys, sealing) {
        Ok(WholeFileRead::Opened(file)) => {
            let ReadGraph::Second(_) = file.graph else {
                panic!("the file is generation 2");
            };
            Ok(())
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
