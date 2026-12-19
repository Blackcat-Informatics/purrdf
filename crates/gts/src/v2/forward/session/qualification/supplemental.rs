// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Separate forward observations on the frozen whole-read inputs for sealing
//! and cancellation. These observations have no supplier forward-job identity.

use std::sync::atomic::{AtomicU64, Ordering};

use purrdf_core::StopSignal;

use super::{
    BufWriter, Delivered, File, Json, Path, PathBuf, ReadFailure, ResultCursor, SignatureInputs,
    Stream, array, digest, fs, hex, json, key_id, limits, signature_inputs, stop_record, text,
    uint, work_record,
};
use crate::v2::sealing::{RecipientInput, SealingInputs};
use crate::v2::{Header, Item, ReadCapacity, ReadStop, ReadWork, StageTag};
use std::io::Write as _;

const SEALED: &str = "P7/read__budget__sealed-example";
const CANCELLED: &str = "P7/read__budget__cancelled";

struct Frozen<'a> {
    root: &'a Path,
    manifest: String,
}

impl Frozen<'_> {
    fn bytes(&self, relative: &str) -> Vec<u8> {
        let pin = self
            .manifest
            .lines()
            .filter_map(|line| line.split_once("  "))
            .find_map(|(pin, name)| (name == relative).then_some(pin))
            .expect("supplemental input has a suite digest");
        let bytes = fs::read(self.root.join(relative)).expect("frozen supplemental input");
        assert_eq!(digest(&bytes), pin, "{relative}");
        bytes
    }

    fn description(&self, base: &str) -> Json {
        json::read_slice(&self.bytes(&format!("{base}.json")), json::Limits::DEFAULT)
            .expect("pinned supplemental description")
    }
}

#[derive(Debug)]
struct SecondObservation(AtomicU64);

impl StopSignal for SecondObservation {
    fn stopped(&self) -> bool {
        self.0.fetch_add(1, Ordering::Relaxed) != 0
    }
}

#[derive(Debug, PartialEq, Eq)]
struct ForwardProbe {
    stop: Option<ReadStop>,
    work: Json,
    arrivals: Vec<Json>,
}

fn run(
    input: &[u8],
    capacity: ReadCapacity,
    work: ReadWork,
    signatures: SignatureInputs<'_>,
    sealing: Option<&SealingInputs>,
    chunk: usize,
) -> ForwardProbe {
    let mut stream = Stream::with_work(capacity, work, signatures, sealing);
    let mut delivery = Delivered::default();
    let result = input
        .chunks(chunk)
        .try_for_each(|bytes| stream.feed(bytes, |event| delivery.accept(event)))
        .and_then(|()| stream.result_delta(true, &mut ResultCursor::default(), |_| {}));
    let stop = match result {
        Ok(_) => None,
        Err(ReadFailure::Stopped(stop)) => Some(stop),
        Err(other) => panic!("unexpected supplemental read failure: {other}"),
    };
    ForwardProbe {
        stop,
        work: work_record(&stream, stream.point(false).position, None),
        arrivals: delivery.listing,
    }
}

impl ForwardProbe {
    fn record(self, fixture: &str, label: &str, bytes: &[u8], work: ReadWork) -> Json {
        let opener = Item::first(bytes)
            .expect("well-framed fixture")
            .expect("fixture opener");
        let segment = Header::decode(opener)
            .expect("fixture header")
            .registry_version()
            .get();
        let mut fields = vec![
            ("source_fixture", Json::from(fixture)),
            ("scenario", Json::from(label)),
            ("access", Json::from("forward")),
            (
                "reader_registry_version",
                Json::from(crate::v2::REGISTRY_VERSION),
            ),
            ("segment_registry_version", Json::from(segment)),
            ("input_sha256", Json::from(digest(bytes).as_str())),
            ("labelling_credit", Json::from(work.labelling_units)),
            ("cryptographic_credit", Json::from(work.cryptographic_units)),
            ("work", self.work),
            ("arrivals", Json::array(self.arrivals)),
        ];
        if let Some(stop) = self.stop {
            fields.push((
                "read_stopped",
                Json::from(hex::encode(&stop_record(stop.stopped)).as_str()),
            ));
            if let Some(stage) = stop.stage {
                fields.push(("stage", Json::from(u64::from(stage.code()))));
            }
        }
        Json::object(fields)
    }
}

fn sealed(frozen: &Frozen<'_>) -> Vec<Json> {
    let fixture = format!("{SEALED}.json");
    let description = frozen.description(SEALED);
    let bytes = frozen.bytes(&format!("{SEALED}.bin"));
    array(&description["cases"])
        .iter()
        .map(|case| {
            let label = text(&case["label"]);
            let (capacity, work, _) = limits(&case["capacity"]);
            let read = &case["read"];
            let public_keys: Vec<_> = array(&read["held_keys"])
                .iter()
                .map(|key| hex::decode(text(&key[2])).expect("held public key"))
                .collect();
            let inputs = &read["sealing_input"];
            assert_eq!(array(&inputs["segment_keys"]), [] as [Json; 0]);
            let [recipient] = array(&inputs["recipient_keys"]) else {
                panic!("the sealed example has one recipient");
            };
            let seed = key_id(&recipient["seed"]);
            let sealing = SealingInputs::new(
                &[],
                &[RecipientInput {
                    suite: uint(&recipient["suite"]),
                    id: key_id(&recipient["recipient_key_id"]),
                    seed: &seed,
                }],
            )
            .expect("authored recipient");
            let signatures = || signature_inputs(read, &public_keys);
            let whole = run(
                &bytes,
                capacity,
                work,
                signatures(),
                Some(&sealing),
                bytes.len(),
            );
            let fragmented = run(&bytes, capacity, work, signatures(), Some(&sealing), 1);
            assert_eq!(whole, fragmented, "{label}");
            let expected_stop = &case["read_stopped"];
            if expected_stop.is_null() {
                assert!(whole.stop.is_none(), "{label}");
            } else {
                let stop = whole.stop.expect("frozen credit threshold stops the read");
                assert_eq!(
                    hex::encode(&stop_record(stop.stopped)),
                    text(expected_stop),
                    "{label}"
                );
            }
            if label == "credit-0" {
                assert_eq!(whole.arrivals, [] as [Json; 0]);
                assert_eq!(uint(&whole.work["cryptographic_spent"]), 0);
            }
            if label == "credit-840" {
                assert_eq!(
                    uint(&whole.work["cryptographic_spent"]),
                    uint(&case["result"]["cryptographic_total"])
                );
            }
            whole.record(&fixture, label, &bytes, work)
        })
        .collect()
}

fn cancellation(frozen: &Frozen<'_>) -> Vec<Json> {
    let fixture = format!("{CANCELLED}.json");
    let description = frozen.description(CANCELLED);
    let [signalled, control] = array(&description["cases"]) else {
        panic!("the cancellation fixture has two cases");
    };
    assert_eq!(
        text(&signalled["read"]["signal"]),
        "observed at the first debit"
    );
    let bytes = frozen.bytes(&format!("{CANCELLED}.bin"));
    let (capacity, signal_work, _) = limits(&signalled["capacity"]);
    let signal = SecondObservation(AtomicU64::new(0));
    let stopped = run(
        &bytes,
        capacity,
        signal_work,
        SignatureInputs::default().with_stop(&signal),
        None,
        bytes.len(),
    );
    assert_eq!(
        stopped.stop,
        Some(ReadStop::cancelled(Some(StageTag::KeyInputValidation)))
    );
    assert_eq!(stopped.arrivals, [] as [Json; 0]);
    assert_eq!(uint(&stopped.work["cryptographic_spent"]), 0);
    let (capacity, work, _) = limits(&control["capacity"]);
    let continued = run(
        &bytes,
        capacity,
        work,
        SignatureInputs::default(),
        None,
        bytes.len(),
    );
    assert!(continued.stop.is_none());
    vec![
        stopped.record(&fixture, "signal-observed", &bytes, signal_work),
        continued.record(&fixture, "no-signal", &bytes, work),
    ]
}

#[test]
#[ignore = "requires the authenticated external GTS suite"]
fn supplemental_registry_three_forward_work_observations() {
    let settings =
        |key| PathBuf::from(std::env::var_os(key).unwrap_or_else(|| panic!("set {key}")));
    let root = settings("PURRDF_GTS_QUALIFICATION_VECTORS");
    let manifest = fs::read_to_string(root.join("SHA256SUMS")).expect("suite manifest");
    let suite = digest(manifest.as_bytes());
    let frozen = Frozen {
        root: &root,
        manifest,
    };
    let mut cases = sealed(&frozen);
    cases.extend(cancellation(&frozen));
    assert_eq!(
        cases.len(),
        10,
        "eight sealed credits and two cancellation inputs"
    );
    let observed = Json::object([
        ("suite_sha256", Json::from(suite.as_str())),
        ("observations", Json::array(cases)),
    ]);
    let output = settings("PURRDF_GTS_QUALIFICATION_SUPPLEMENTAL");
    let mut writer = BufWriter::new(File::create_new(&output).expect("new supplemental output"));
    writeln!(writer, "{}", json::write_pretty(&observed)).expect("write supplemental output");
    writer.flush().expect("flush supplemental observations");
}
