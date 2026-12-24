// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The work budget of a whole read: the two credits shared by a Bundle and the
//! nested files of its breadth-first traversal (exact exhaustion, the failing
//! debit one unit short, repeated key schedules, the stage and nested file of
//! each stop, cancellation, and the credits each nested result states), and
//! the cryptographic and canonical-check charges of a single file, and the
//! cryptographic charges of a forward read of a file, stage by stage and for
//! every chunking of its bytes.

use std::sync::atomic::{AtomicU64, Ordering};

use purrdf_core::StopSignal;
use purrdf_gts::v2::sealing::{RecipientInput, SealingInputs, SegmentInput};
use purrdf_gts::v2::{
    BudgetResource, HeldKey, ReadFailure, ReadGraph, ReadLimits, ReadStop, ReadStopped, ReadWork,
    SignatureInputs, StageTag, StoppedChild, WholeFileRead, read_second_only_with_file_outcome,
    read_with_inputs,
};
use purrdf_hash::hex;
use purrdf_lex::{cbor, json};

#[path = "support/bundle.rs"]
mod bundle;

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
    inspect_bundle_work(None);
}

type BundleWorkFields = Vec<(&'static str, json::Value)>;

#[test]
#[ignore = "requires the authenticated external GTS suite"]
fn registry_three_nested_work_observations() {
    use purrdf_hash::sha2::Sha256;
    use std::io::Write as _;

    let setting = |key| {
        std::path::PathBuf::from(std::env::var_os(key).unwrap_or_else(|| panic!("set {key}")))
    };
    let root = setting("PURRDF_GTS_QUALIFICATION_VECTORS");
    let suite = hex::encode(&Sha256::digest(
        &std::fs::read(root.join("SHA256SUMS")).unwrap(),
    ));
    for (name, embedded) in [
        ("work.json", WORK.as_bytes()),
        ("bundle-read-order.bin", READ_ORDER),
        ("bundle-signed-file-whole.bin", SIGNED),
        ("bundle-signed-file-whole.json", SIGNED_CASE.as_bytes()),
    ] {
        assert_eq!(
            std::fs::read(root.join("PF-bundle").join(name)).unwrap(),
            embedded
        );
    }
    let measured = hex::encode(&Sha256::digest(WORK.as_bytes()));
    let mut rows = Vec::new();
    inspect_bundle_work(Some(&mut |index, mut fields| {
        fields.extend([
            (
                "id",
                json::Value::from(format!("PF-bundle/work.json#{index}").as_str()),
            ),
            ("suite_sha256", json::Value::from(suite.as_str())),
            ("input_sha256", json::Value::from(measured.as_str())),
        ]);
        rows.push(json::write_compact(&json::Value::object(fields)));
    }));
    assert_eq!(rows.len(), 11);
    let output = setting("PURRDF_GTS_QUALIFICATION_NESTED");
    let mut writer = std::io::BufWriter::new(std::fs::File::create_new(output).unwrap());
    for row in rows {
        writeln!(writer, "{row}").unwrap();
    }
    writer.flush().unwrap();
}

fn inspect_bundle_work(mut observe: Option<&mut dyn FnMut(usize, BundleWorkFields)>) {
    let manifest = json::read(SIGNED_CASE).unwrap();
    let held_bytes = held_key_bytes(&manifest);
    let work = json::read(WORK).unwrap();
    let cases = work["cases"].as_array().unwrap();
    assert_eq!(cases.len(), 11);
    for (index, case) in cases.iter().enumerate() {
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
            let (field, column) = match resource {
                BudgetResource::Labelling => ("child_labelling_credits", 0),
                BudgetResource::Cryptographic => ("child_cryptographic_credits", 1),
            };
            let stated: Vec<u64> = credits.iter().map(|credit| credit[column]).collect();
            assert_eq!(stated, numbers(&case[field]), "{label}");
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
            // The same deterministic read completes at this credit and
            // refuses its last debit one unit below it.
            let remaining = 0_u64;
            assert_eq!(case["remaining"].as_u64(), Some(remaining), "{label}");
            if let Some(observe) = observe.as_deref_mut() {
                let mut fields = vec![
                    (
                        field,
                        json::Value::array(stated.into_iter().map(json::Value::from)),
                    ),
                    ("remaining", json::Value::from(remaining)),
                ];
                if resource == BudgetResource::Labelling {
                    fields.push(("distinct_reads", json::Value::from(read.len() as u64)));
                }
                observe(index, fields);
            }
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
        let record = purrdf_testkit::error_capture::Capture::read(&stop);
        if let Some(child) = expected_child {
            assert!(
                matches!(record.child("child").field("name"), purrdf_hash::error::ErrorValue::Bytes(digest) if digest == child.name)
            );
        } else {
            assert!(matches!(
                record.field("child"),
                purrdf_hash::error::ErrorValue::Absent
            ));
        }
        if let ReadStopped::Budget { stage, .. } = stop.stopped {
            assert!(
                matches!(record.child("stopped").field("stage"),purrdf_hash::error::ErrorValue::Unsigned(value) if value == u128::from(stage.code()))
            );
        }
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
        if let Some(observe) = observe.as_deref_mut() {
            let child = stop.child.map_or(json::Value::Null, |child| {
                let ordinal = names
                    .iter()
                    .position(|name| *name == child.name)
                    .expect("stopped child was present in the native unrestricted run");
                json::Value::from(ordinal as u64 + 1)
            });
            let mut fields = vec![
                (
                    "stop",
                    json::Value::array(
                        stopped_value(stop.stopped)
                            .into_iter()
                            .map(json::Value::from),
                    ),
                ),
                ("child", child),
            ];
            if stop.stopped == ReadStopped::Cancelled {
                let stage = stop
                    .stage
                    .expect("the named cancellation boundary has a stage");
                fields.push((
                    "diagnostic_stage",
                    json::Value::array([
                        json::Value::from(2_u64),
                        json::Value::from(u64::from(stage.code())),
                    ]),
                ));
            }
            observe(index, fields);
        }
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

/// The inputs of a file with one sealed frame for one recipient and two
/// commits signed with one composite key: its key-input schedule (stage 9),
/// the unwrap (stage 1), the openings (stage 2) and the two verifications
/// (stage 5) are each charged, in that order.
struct SealedAndSigned {
    wire: Vec<u8>,
    verifying: Vec<u8>,
    key_id: [u8; 32],
    seed: [u8; 32],
    recipient: [u8; 32],
}

#[test]
fn bundle_cosigning_requires_an_authorized_complete_read_before_append() {
    use purrdf_gts::cose::{SigningKeyRef, composite};
    use purrdf_gts::v2::{
        CompositeSigning, Profile, append_cosigned_commit_with_inputs,
        append_cosigned_commit_with_mode, write_header,
    };

    let source = SealedAndSigned::new();
    let mut original = source.wire.clone();
    write_header(&mut original, Some(Profile::Bundle), None, None).unwrap();
    let signer = composite::SigningKey::from_bytes(&[17; 64]).unwrap();
    let signers = &[SigningKeyRef::Composite(&signer)];
    let mut file = original.clone();
    assert!(
        append_cosigned_commit_with_mode(&mut file, signers, CompositeSigning::Deterministic)
            .is_err()
    );
    assert_eq!(file, original);

    let keys = source.sealing();
    let signatures = source.signatures();
    let append = |file: &mut Vec<u8>, limits| {
        append_cosigned_commit_with_inputs(
            file,
            signers,
            CompositeSigning::Deterministic,
            limits,
            &signatures,
            Some(&keys),
        )
    };
    let mut limited = ReadLimits::default();
    limited.work.cryptographic_units = 0;
    assert!(append(&mut file, limited).is_err());
    assert_eq!(file, original);
    append(&mut file, ReadLimits::default()).unwrap();
    assert!(file.starts_with(&original) && file.len() > original.len());

    // An ordinary sealed member has no Bundle profile check of its own.
    let original = bundle::declared(&source.wire);
    let mut file = original.clone();
    assert!(matches!(
        append_cosigned_commit_with_mode(&mut file, signers, CompositeSigning::Deterministic),
        Err(purrdf_gts::v2::CoSignError::Write(
            purrdf_gts::v2::SegmentWriteError::IncompleteFold
        ))
    ));
    assert_eq!(file, original);
    append(&mut file, ReadLimits::default()).unwrap();
    assert!(file.starts_with(&original) && file.len() > original.len());
}

impl SealedAndSigned {
    fn new() -> Self {
        Self::build(false, false)
    }

    /// The file with public rows between two sealed runs.
    fn mixed() -> Self {
        Self::build(true, true)
    }

    /// The file with a second sealed frame after its first signed commit.
    fn repeated() -> Self {
        Self::build(true, false)
    }

    fn build(repeated: bool, mixed: bool) -> Self {
        use purrdf_gts::cose::SigningKeyRef;
        use purrdf_gts::v2::sealing::{RecipientSecretKey, SegmentKey};
        use purrdf_gts::v2::{Audience, CompositeSigning, RecipientWriter, WrapRecipient};

        let graph = |iri: &str| {
            use purrdf_gts::v2::{Line, RdfFold, Term};
            let mut fold = RdfFold::default();
            let id = fold.intern_term(Term::Iri(iri.into())).unwrap();
            fold.add_line(Line::EmptyGraph(id)).unwrap();
            fold
        };
        let seed = [0x53; 32];
        let secret = RecipientSecretKey::from_seed(&seed);
        let randomness = [0x23; 64];
        let recipients = [WrapRecipient {
            public: secret.public_key(),
            randomness: &randomness,
        }];
        let key = SegmentKey::from_bytes([0x5a; 32]);
        let audience = [0x33; 32];
        let signing = purrdf_gts::cose::composite::SigningKey::from_bytes(&[42; 64]).unwrap();
        let signers = [SigningKeyRef::Composite(&signing)];
        let mut writer = RecipientWriter::new(Vec::new()).unwrap();
        writer
            .add_audience(Audience {
                id: audience,
                context: b"release/1",
                key: &key,
                recipients: &recipients,
            })
            .unwrap();
        let mut uses = 0u64;
        writer
            .add_private_rdf(&audience, &graph("https://example.org/private"), || {
                uses += 1;
                Ok(uses - 1)
            })
            .unwrap();
        writer
            .add_signed_commit_with_mode(&signers, CompositeSigning::Deterministic)
            .unwrap();
        if mixed {
            writer
                .add_public_rdf(&graph("https://example.org/public"))
                .unwrap();
            writer
                .add_private_rdf(&audience, &graph("https://example.org/again"), || {
                    uses += 1;
                    Ok(uses - 1)
                })
                .unwrap();
        } else if repeated {
            writer
                .add_private_rdf(&audience, &graph("https://example.org/again"), || {
                    uses += 1;
                    Ok(uses - 1)
                })
                .unwrap();
        } else {
            writer
                .add_public_rdf(&graph("https://example.org/public"))
                .unwrap();
        }
        writer
            .add_signed_commit_with_mode(&signers, CompositeSigning::Deterministic)
            .unwrap();
        let wire = writer.into_inner();
        let ReadGraph::Second(discovered) = read_with_inputs(
            &wire,
            ReadLimits::default(),
            &SignatureInputs::default(),
            None,
        )
        .unwrap() else {
            panic!("the file is generation 2");
        };
        let key_id = discovered.signatures[0].checks[0].key_id;
        drop(discovered);
        Self {
            key_id,
            wire,
            verifying: signing.verifying_key().to_bytes().to_vec(),
            seed,
            recipient: secret.public_key().identifier(),
        }
    }

    /// The file with the stored identifier of the frame at `position`
    /// damaged: the frame is held until the next frame names its computed
    /// identifier, and heals.
    fn healed(&self, position: u64) -> Self {
        let sealing = self.sealing();
        let read = self.forward(&[], 1 << 20, &sealing);
        assert_eq!(read.stop, None);
        let (_, identifier) = read
            .identifiers
            .iter()
            .find(|(at, _)| *at == position)
            .expect("the frame has an identifier");
        let at = self
            .wire
            .windows(identifier.len())
            .position(|window| window == identifier)
            .expect("the frame stores its identifier");
        let mut wire = self.wire.clone();
        wire[at] ^= 1;
        Self {
            wire,
            verifying: self.verifying.clone(),
            key_id: self.key_id,
            seed: self.seed,
            recipient: self.recipient,
        }
    }

    fn signatures(&self) -> SignatureInputs<'_> {
        SignatureInputs::new(
            vec![self.key_id],
            vec![HeldKey {
                key_id: self.key_id,
                algorithm: 2,
                public_key: &self.verifying,
            }],
        )
    }

    fn sealing(&self) -> SealingInputs {
        SealingInputs::new(
            &[],
            &[RecipientInput {
                suite: 1,
                id: self.recipient,
                seed: &self.seed,
            }],
        )
        .unwrap()
    }

    /// The stage at which a whole read with the cryptographic credit `credit`
    /// stops, or `None` when it completes.
    fn whole(&self, credit: u64, sealing: &SealingInputs) -> Option<StageTag> {
        read_cryptographic(&self.wire, credit, &self.signatures(), Some(sealing))
            .err()
            .map(|stop| {
                let ReadStopped::Budget { stage, .. } = stop.stopped else {
                    panic!("no signal is given");
                };
                assert_eq!(stop.stopped, cryptographic(stage));
                stage
            })
    }

    /// A forward read of the file in the chunks that end at `cuts`, then an
    /// observation of the declared end, with the cryptographic credit
    /// `credit`.
    fn forward(&self, cuts: &[usize], credit: u64, sealing: &SealingInputs) -> ForwardRead {
        let work = ReadWork {
            cryptographic_units: credit,
            ..ReadWork::default()
        };
        self.forward_with(cuts, work, sealing)
    }

    /// A forward read of the file in the chunks that end at `cuts`, then an
    /// observation of the declared end, with the credits `work`.
    fn forward_with(&self, cuts: &[usize], work: ReadWork, sealing: &SealingInputs) -> ForwardRead {
        self.forward_stepped(cuts, work, sealing).0
    }

    /// As [`Self::forward_with`], and the index of the step that was refused:
    /// the chunk the failing feed took, or one past the last chunk for the
    /// observation of the declared end.
    fn forward_stepped(
        &self,
        cuts: &[usize],
        work: ReadWork,
        sealing: &SealingInputs,
    ) -> (ForwardRead, Option<usize>) {
        use purrdf_gts::v2::ReadCapacity;
        use purrdf_gts::v2::forward::{Event, ResultCursor, Stream};

        let mut stream = Stream::with_work(
            ReadCapacity::default(),
            work,
            self.signatures(),
            Some(sealing),
        );
        let mut read = ForwardRead::default();
        let stopped = |failure| match failure {
            ReadFailure::Stopped(stop) => {
                let ReadStopped::Budget { stage, .. } = stop.stopped else {
                    panic!("no signal is given");
                };
                assert_eq!(stop.stopped, cryptographic(stage));
                stage
            }
            other => panic!("unexpected failure {other:?}"),
        };
        let mut start = 0;
        for (step, end) in cuts.iter().copied().chain([self.wire.len()]).enumerate() {
            let fed = stream.feed(&self.wire[start..end], |event| {
                let position = match event {
                    Event::Frame {
                        position, offset, ..
                    } => {
                        read.frame_offsets.push((position, offset));
                        position
                    }
                    Event::Signatures { position, .. } | Event::Content { position, .. } => {
                        position
                    }
                    Event::Identifier(arrival, id) => {
                        read.identifiers.push((arrival.position, id));
                        arrival.position
                    }
                    Event::Arrival(arrival, _) => arrival.position,
                    Event::Fold(frame) => {
                        let position = frame.position;
                        read.folds.push(frame);
                        position
                    }
                    _ => return,
                };
                read.positions.push(position);
            });
            if let Err(failure) = fed {
                read.stop = Some(stopped(failure));
                return (read, Some(step));
            }
            start = end;
        }
        let refused = stream
            .result_delta(true, &mut ResultCursor::default(), |_| {})
            .err()
            .map(|failure| {
                read.stop = Some(stopped(failure));
                cuts.len() + 1
            });
        (read, refused)
    }
}

/// What a forward read delivered and the stage at which it stopped.
#[derive(Debug, Default, PartialEq)]
struct ForwardRead {
    /// The item position of every frame event, in delivery order.
    positions: Vec<u64>,
    /// The item position and byte offset of every settled frame.
    frame_offsets: Vec<(u64, u64)>,
    /// The settled frames, in delivery order.
    folds: Vec<purrdf_gts::v2::forward::FrameFoldResult>,
    /// The identifier delivered for each frame position.
    identifiers: Vec<(u64, [u8; 32])>,
    stop: Option<StageTag>,
}

/// The least cryptographic credit with which a whole read of the file
/// completes: the total of its debits.
fn whole_total(file: &SealedAndSigned, sealing: &SealingInputs) -> u64 {
    let (mut short, mut enough) = (0, 1 << 20);
    assert_eq!(file.whole(enough, sealing), None);
    while enough - short > 1 {
        let middle = short + (enough - short) / 2;
        if file.whole(middle, sealing).is_some() {
            short = middle;
        } else {
            enough = middle;
        }
    }
    enough
}

/// A forward read debits every charged stage at the amounts of the whole read
/// of the same frames and in the same order: for every credit from zero to
/// the total, both reads stop at the same stage or both complete. For each
/// stage, the largest credit that stops there is one unit short of its last
/// debit: the forward read stops at that stage and delivers no event of the
/// frame it stopped at, and one more unit gets it past the stage. The exact
/// total completes.
#[test]
fn a_forward_read_debits_each_stage_as_the_whole_read_does() {
    let file = SealedAndSigned::new();
    let sealing = file.sealing();
    let total = whole_total(&file, &sealing);
    let complete = file.forward(&[], total, &sealing);
    assert_eq!(complete.stop, None);
    let mut last_short = Vec::new();
    for credit in 0..total {
        let stage = file.whole(credit, &sealing).expect("a short credit stops");
        let forward = file.forward(&[], credit, &sealing);
        assert_eq!(forward.stop, Some(stage), "credit {credit}");
        match last_short.last_mut() {
            Some((last, at)) if *last == stage => *at = credit,
            _ => last_short.push((stage, credit)),
        }
    }
    let stages: Vec<StageTag> = last_short.iter().map(|(stage, _)| *stage).collect();
    assert_eq!(
        stages,
        [
            StageTag::KeyInputValidation,
            StageTag::SealedKeyResolution,
            StageTag::SealedOpening,
            StageTag::SignatureVerification,
        ]
    );
    for (stage, credit) in last_short {
        let short = file.forward(&[], credit, &sealing);
        assert_eq!(short.stop, Some(stage));
        let past = file.forward(&[], credit + 1, &sealing);
        assert_ne!(
            past.stop,
            Some(stage),
            "one more unit passes stage {stage:?}"
        );
        // The frame the read stopped at is the first settled frame of the
        // complete read that the short read did not deliver.
        let stopped_at = complete
            .folds
            .iter()
            .find(|frame| !short.positions.contains(&frame.position));
        match stage {
            StageTag::KeyInputValidation => assert_eq!(short.positions, [] as [u64; 0]),
            StageTag::SealedKeyResolution | StageTag::SealedOpening => {
                // The keys frame waits for the layout the first sealed frame
                // decides, so its result belongs to that frame's boundary.
                assert!(
                    short.folds.iter().all(|fold| fold.position != 1)
                        || short.positions.contains(&2),
                    "{stage:?}: the keys frame's result waits"
                );
                let frame = stopped_at.expect("a sealed frame stopped the read");
                assert_eq!(
                    frame.frame_type,
                    Some(purrdf_gts::v2::FrameType::Sealed as u64),
                    "{stage:?}"
                );
            }
            _ => {
                let frame = stopped_at.expect("a signed frame stopped the read");
                assert_eq!(frame.signatures.len(), 1);
            }
        }
        if let Some(frame) = stopped_at {
            assert!(
                short.positions.iter().all(|&at| at < frame.position),
                "{stage:?}: no event of the stopped frame or a later one"
            );
        }
    }
    assert_eq!(
        file.forward(&[], total - 1, &sealing).stop,
        Some(StageTag::SignatureVerification)
    );
}

/// The least credit with which a forward read of the file completes.
fn forward_total(file: &SealedAndSigned, sealing: &SealingInputs) -> u64 {
    (0..1 << 12)
        .find(|&credit| file.forward(&[], credit, sealing).stop.is_none())
        .expect("a bounded credit completes the read")
}

/// The stages at which a forward read stops as its credit grows from zero to
/// the total, each run of credits that stop at one stage counted once.
fn stop_stages(file: &SealedAndSigned, sealing: &SealingInputs) -> Vec<StageTag> {
    let mut stages = Vec::new();
    for credit in 0..forward_total(file, sealing) {
        let stage = file
            .forward(&[], credit, sealing)
            .stop
            .expect("a short credit stops");
        if stages.last() != Some(&stage) {
            stages.push(stage);
        }
    }
    stages
}

/// A scanned opener and all its following frames first appear inside one
/// complete lost byte string. The later opening precedes the earlier
/// signature only when the records first appear at the same boundary.
#[test]
fn a_recovered_segment_debits_all_openings_before_its_first_signature() {
    use purrdf_gts::v2::SegmentWriter;
    let mut source = SealedAndSigned::repeated();
    let sealing = source.sealing();
    let before_signature = (0..1 << 12)
        .find(|&credit| {
            source.forward(&[], credit, &sealing).stop == Some(StageTag::SignatureVerification)
        })
        .unwrap();
    let mut prefix = SegmentWriter::new(Vec::new()).unwrap().into_inner();
    let at = prefix.len() as u64 + 3;
    let mut body = SegmentWriter::append_resync(
        Vec::new(),
        at,
        std::num::NonZeroUsize::MIN,
        |bytes, opener| {
            bytes.extend_from_slice(opener);
            Ok(at + opener.len() as u64)
        },
    )
    .unwrap()
    .into_inner();
    body.extend_from_slice(&source.wire);
    cbor::head::write_bytes(&mut prefix, &body).unwrap();
    assert_eq!(prefix.len() - body.len(), at as usize);
    source.wire = prefix;
    for cuts in [&[][..], &[at as usize, source.wire.len() - 1]] {
        assert_eq!(
            source.forward(cuts, before_signature, &sealing).stop,
            Some(StageTag::SealedOpening)
        );
        assert_eq!(source.forward(cuts, 1 << 12, &sealing).stop, None);
    }
}

/// A boundary that decides two frames makes the openings of both before the
/// signature checks of either, in frame order: a held signed commit that the
/// next frame heals is verified after that sealed frame opens, and before the
/// following sealed frame opens. The held commit is charged once for its
/// stored identifier when it is held, and once for its computed identifier
/// when the sealed frame heals it.
#[test]
fn a_boundary_opens_both_frames_before_it_verifies_either() {
    let intact = SealedAndSigned::repeated();
    let sealing = intact.sealing();
    let healed = intact.healed(4);
    assert_eq!(
        stop_stages(&healed, &sealing),
        [
            StageTag::KeyInputValidation,
            StageTag::SealedKeyResolution,
            StageTag::SealedOpening,
            StageTag::SignatureVerification,
            StageTag::SealedOpening,
            StageTag::SignatureVerification,
            StageTag::SealedOpening,
            StageTag::SignatureVerification,
        ]
    );
}

/// A held sealed frame that the next frame heals delivers none of its events
/// before the debits of the frame that heals it: the signed commit that
/// follows is charged at its boundary, and a read that stops at its
/// verification has delivered neither the sealed frame nor the commit.
#[test]
fn a_held_sealed_frame_delivers_nothing_before_its_healing_frame_is_debited() {
    let healed = SealedAndSigned::repeated().healed(3);
    let sealing = healed.sealing();
    let total = forward_total(&healed, &sealing);
    let mut stopped_at_commit = 0;
    for credit in 0..total {
        let read = healed.forward(&[], credit, &sealing);
        // The held frame and its healing commit are delivered together or not at all.
        assert_eq!(
            read.positions.contains(&3),
            read.positions.contains(&4),
            "credit {credit} delivered the held sealed frame without its healing commit, or the reverse"
        );
        if read.stop == Some(StageTag::SignatureVerification) && !read.positions.contains(&4) {
            stopped_at_commit += 1;
        }
    }
    assert!(stopped_at_commit > 0, "a short credit stops at the commit");
    let whole = healed.forward(&[], total, &sealing);
    assert_eq!(whole.stop, None);
    assert!(whole.positions.contains(&3) && whole.positions.contains(&4));
}

/// A read that is refused at a debit of the boundary that settles a held frame
/// has delivered the events of neither frame: the frames of the boundary are
/// delivered together, or not at all, whatever credit the read had. The file
/// is fed in three steps, the bytes before the healing frame, the healing frame
/// and the rest, so the step that is refused is located by the feed and not by
/// what the callback delivered.
fn assert_settled_together(file: &SealedAndSigned, held: u64, healing: u64) {
    let sealing = file.sealing();
    let total = forward_total(file, &sealing);
    let work = |credit| ReadWork {
        cryptographic_units: credit,
        ..ReadWork::default()
    };
    let at_boundary = |stop: Option<StageTag>| {
        matches!(
            stop,
            Some(
                StageTag::SealedKeyResolution
                    | StageTag::SealedOpening
                    | StageTag::SignatureVerification
            )
        )
    };
    let ample = file.forward(&[], total, &sealing);
    let offset_of = |position: u64| {
        let (_, offset) = ample
            .frame_offsets
            .iter()
            .find(|(at, _)| *at == position)
            .expect("the frame is delivered");
        usize::try_from(*offset).expect("an offset of a small file")
    };
    // Three steps: the bytes before the healing frame, the healing frame, and
    // the rest, so a refusal of a later frame is not read as the boundary's.
    let cuts = [offset_of(healing), offset_of(healing + 1)];
    let mut stopped_at_healer = 0;
    for credit in 0..total {
        let (read, refused) = file.forward_stepped(&cuts, work(credit), &sealing);
        let delivered = (
            read.positions.contains(&held),
            read.positions.contains(&healing),
        );
        match refused {
            // Refused before the healing frame was fed, or at its boundary:
            // neither frame of the boundary is delivered.
            Some(0 | 1) => {
                assert_eq!(
                    delivered,
                    (false, false),
                    "credit {credit} was refused before the boundary settled and delivered a frame at {held} or {healing}"
                );
                if refused == Some(1)
                    && at_boundary(read.stop)
                    && read.positions.contains(&(held - 1))
                {
                    stopped_at_healer += 1;
                }
            }
            // The boundary settled: both frames are delivered together.
            _ => assert_eq!(
                delivered,
                (true, true),
                "credit {credit} settled the boundary and did not deliver both frames"
            ),
        }
    }
    assert!(
        stopped_at_healer > 0,
        "a short credit stops at the boundary of the healing frame"
    );
    let threshold = (0..=total)
        .find(|credit| {
            file.forward(&[], *credit, &sealing)
                .positions
                .contains(&healing)
        })
        .expect("the whole credit delivers the healing frame");
    let (below, refused) = file.forward_stepped(&cuts, work(threshold - 1), &sealing);
    assert_eq!(
        refused,
        Some(1),
        "one credit below the healer's debit is refused by the feed of the healing frame"
    );
    assert!(
        at_boundary(below.stop) && below.positions.contains(&(held - 1)),
        "one credit below the healer's debit stops at the boundary: {:?}",
        below.stop
    );
    assert!(
        !below.positions.contains(&held) && !below.positions.contains(&healing),
        "one credit below the healer's debit delivers neither frame"
    );
    let (exact, refused) = file.forward_stepped(&cuts, work(threshold), &sealing);
    assert!(
        !matches!(refused, Some(0 | 1)),
        "the exact threshold settles the boundary"
    );
    assert!(
        exact.positions.contains(&held) && exact.positions.contains(&healing),
        "the exact threshold delivers both frames"
    );
}

/// A held sealed frame that a sealed frame heals: one unit short of any debit
/// of their boundary stops the read before an event of either.
#[test]
fn a_held_sealed_frame_and_its_sealed_healer_are_debited_before_either_is_delivered() {
    assert_settled_together(&SealedAndSigned::repeated().healed(2), 2, 3);
}

/// A held critical row frame that a sealed frame heals, as above.
#[test]
fn a_held_critical_row_frame_and_its_sealed_healer_are_debited_before_either_is_delivered() {
    assert_settled_together(&SealedAndSigned::mixed().healed(6), 6, 7);
}

/// A held sealed frame's inner payload is charged to the read's decoded-byte
/// budget before the payload of the frame that heals it, as in a read of the
/// same frames in order: for every budget the healed file's frames are folded
/// or refused as the intact file's are.
#[test]
fn a_held_sealed_frame_is_charged_to_the_payload_budget_before_its_healer() {
    use purrdf_gts::v2::forward::Stream;
    use purrdf_gts::v2::{ReadCapacity, ReadWork};

    let intact = SealedAndSigned::repeated();
    let sealing = intact.sealing();
    let healed = intact.healed(2);
    let states = |file: &SealedAndSigned, budget: u64| {
        let mut capacity = ReadCapacity::default();
        capacity.payload.decoded_bytes_per_read = budget;
        let mut stream = Stream::with_work(
            capacity,
            ReadWork::default(),
            file.signatures(),
            Some(&sealing),
        );
        let mut states = Vec::new();
        stream
            .feed(&file.wire, |event| {
                if let purrdf_gts::v2::forward::Event::Fold(fold) = event {
                    states.push((fold.position, fold.state));
                }
            })
            .unwrap();
        states
    };
    use purrdf_gts::v2::forward::{FrameFold, OpaqueReason};
    let sealed = |states: &[(u64, FrameFold)]| {
        states
            .iter()
            .find(|(position, _)| *position == 2)
            .map(|(_, state)| *state)
    };
    let mut refused = 0;
    for budget in 0..2048 {
        let expected = states(&intact, budget);
        refused += usize::from(
            sealed(&expected) == Some(FrameFold::Opaque(OpaqueReason::ExceedsCapacity)),
        );
        assert_eq!(states(&healed, budget), expected, "budget {budget}");
    }
    assert!(refused > 0, "a small budget refuses the sealed frame");
    assert_eq!(
        sealed(&states(&intact, 2047)),
        Some(FrameFold::Folded),
        "a large enough budget folds the sealed frame"
    );
}

/// A keys frame that is held for its link is decided at the boundary of the
/// sealed frame that heals it, and its events and its layout result wait for
/// that boundary's debits: a read that stops at the sealed frame's key
/// resolution or opening delivers nothing of the keys frame.
#[test]
fn a_held_keys_frame_delivers_nothing_before_the_next_frame_is_debited() {
    let healed = SealedAndSigned::new().healed(1);
    let sealing = healed.sealing();
    let total = forward_total(&healed, &sealing);
    let mut stops = Vec::new();
    for credit in 0..total {
        let read = healed.forward(&[], credit, &sealing);
        let stage = read.stop.expect("a short credit stops");
        if matches!(
            stage,
            StageTag::SealedKeyResolution | StageTag::SealedOpening
        ) {
            // The keys frame is delivered with the sealed frame that heals
            // it, and only once that frame's debits are made.
            assert_eq!(
                read.positions.contains(&1),
                read.positions.contains(&2),
                "credit {credit}: the keys frame and its healing frame are delivered together or not at all"
            );
            stops.push((stage, read.positions.contains(&1)));
        }
    }
    assert!(stops.contains(&(StageTag::SealedKeyResolution, false)));
    assert!(stops.contains(&(StageTag::SealedOpening, false)));
    let whole = healed.forward(&[], total, &sealing);
    assert_eq!(whole.stop, None, "the exact credit completes the read");
    assert!(whole.positions.contains(&1) && whole.positions.contains(&2));
}

purrdf_testkit::prop_test! {
    #![prop_config(purrdf_testkit::prop::Config::with_cases(48))]

    /// The debits of a forward read do not depend on the chunks its bytes
    /// arrive in: for any chunking and any credit up to the total, the read
    /// stops at the same stage, or completes, and delivers the same frames
    /// as the read of one chunk.
    #[test]
    fn a_forward_read_debits_the_same_for_every_chunking(
        cuts in purrdf_testkit::prop::collection::vec(0..1usize << 16, 0..12),
        credit in 0..1u64 << 16,
    ) {
        static FILE: std::sync::OnceLock<(SealedAndSigned, u64)> = std::sync::OnceLock::new();
        let (file, total) = FILE.get_or_init(|| {
            let file = SealedAndSigned::new();
            let total = whole_total(&file, &file.sealing());
            (file, total)
        });
        let sealing = file.sealing();
        let mut cuts: Vec<usize> = cuts.iter().map(|cut| cut % file.wire.len()).collect();
        cuts.sort_unstable();
        let credit = credit % (total + 1);
        let whole = file.forward(&[], credit, &sealing);
        let chunked = file.forward(&cuts, credit, &sealing);
        purrdf_testkit::prop_assert_eq!(chunked, whole);
    }
}

/// A forward read runs no labelling, so it debits no labelling credit: with no
/// labelling credit at all it completes with the delivery of a read that has
/// plenty, while the whole read of the same file is refused at a labelling
/// stage, and a forward read short of cryptographic credit is still refused
/// at the key-input schedule (tag 9) and at the signature verification (tag 5).
#[test]
fn a_forward_read_debits_no_labelling_but_debits_the_cryptographic_stages() {
    let file = SealedAndSigned::new();
    let sealing = file.sealing();
    let total = whole_total(&file, &sealing);
    let ample = file.forward(&[], total, &sealing);
    assert_eq!(ample.stop, None);

    // The valid neighbour: no labelling credit, enough cryptographic credit.
    let no_labelling = ReadWork {
        labelling_units: 0,
        cryptographic_units: total,
    };
    assert_eq!(file.forward_with(&[], no_labelling, &sealing), ample);

    // The same file is refused by a whole read with no labelling credit, at a
    // labelling stage, so the forward read's completion is not an empty file.
    let mut limits = ReadLimits::default();
    limits.work.labelling_units = 0;
    let refused =
        read_second_only_with_file_outcome(&file.wire, limits, &file.signatures(), Some(&sealing))
            .expect_err("a whole read needs labelling credit");
    let ReadFailure::Stopped(stop) = refused.failure else {
        panic!("the whole read is stopped");
    };
    assert!(matches!(
        stop.stopped,
        ReadStopped::Budget {
            resource: BudgetResource::Labelling,
            ..
        }
    ));

    // The cryptographic neighbours are refused with ample labelling credit.
    assert_eq!(
        file.forward(&[], 0, &sealing).stop,
        Some(StageTag::KeyInputValidation)
    );
    assert_eq!(
        file.forward(&[], total - 1, &sealing).stop,
        Some(StageTag::SignatureVerification)
    );
}
