// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Observations from the native forward reader for the pinned work-credit jobs.

use std::fs::{self, File};
use std::io::{BufWriter, Write as _};
use std::path::{Path, PathBuf};

use purrdf_hash::{hex, sha2::Sha256};
use purrdf_lex::{
    cbor,
    json::{self, Value as Json},
};

use super::{Event, ReadFailure, Stream};
use crate::v2::forward::{
    Arrival, ArrivalFinality, ForwardSegmentReport, FrameFoldChange, FrameFoldResult, ItemFinding,
    PointChange, ResultCursor, SegmentOpener, SegmentProgressChange,
};
use crate::v2::{
    HeldKey, PayloadCapacity, ProfileViolation, ReadCapacity, ReadLabellingLimits, ReadStopped,
    ReadWork, SignatureInputs,
};

fn digest(bytes: &[u8]) -> String {
    hex::encode(&Sha256::digest(bytes))
}

fn array(value: &Json) -> &[Json] {
    value.as_array().expect("qualification array")
}

fn text(value: &Json) -> &str {
    value.as_str().expect("qualification text")
}

fn uint(value: &Json) -> u64 {
    value.as_u64().expect("qualification unsigned integer")
}

fn load_json(path: &Path) -> Json {
    let bytes = fs::read(path).unwrap_or_else(|error| panic!("{}: {error}", path.display()));
    json::read_slice(&bytes, json::Limits::DEFAULT).expect("fixture description")
}

fn limits(input: &Json) -> (ReadCapacity, ReadWork, ReadLabellingLimits) {
    let value = |field: &str| uint(&input[field]);
    (
        ReadCapacity {
            payload: PayloadCapacity {
                stored_bytes_per_frame: value("stored_bytes_per_frame"),
                decoded_bytes_per_frame: value("decoded_bytes_per_frame"),
                decoded_bytes_per_read: value("decoded_bytes_per_read"),
            },
            formed_bytes: value("formed_bytes_per_read"),
            rebuilt_bytes: value("rebuilt_bytes_per_read"),
            items: value("items_per_read"),
        },
        ReadWork {
            labelling_units: value("labelling_units"),
            cryptographic_units: value("cryptographic_units"),
        },
        ReadLabellingLimits {
            lines_per_fold: value("labelled_lines"),
            bytes_per_read: value("labelled_bytes_per_read"),
        },
    )
}

fn key_id(value: &Json) -> [u8; 32] {
    hex::decode(text(value))
        .expect("key identifier hex")
        .try_into()
        .expect("key identifier length")
}

fn signature_inputs<'a>(inputs: &Json, public_keys: &'a [Vec<u8>]) -> SignatureInputs<'a> {
    let held = array(&inputs["held_keys"])
        .iter()
        .zip(public_keys)
        .map(|(key, public_key)| {
            let [id, algorithm, _] = array(key) else {
                panic!("held key has an identifier, algorithm and public key");
            };
            HeldKey {
                key_id: key_id(id),
                algorithm: uint(algorithm),
                public_key,
            }
        })
        .collect();
    let trusted = array(&inputs["trusted_keys"]).iter().map(key_id).collect();
    SignatureInputs::new(trusted, held)
}

fn arrival_value(arrival: Arrival) -> Json {
    let finality = match arrival.finality {
        ArrivalFinality::Settled => Json::array([Json::from(1_u64)]),
        ArrivalFinality::Open(changes) => Json::array([
            Json::from(2_u64),
            Json::array(changes.iter().map(|change| Json::from(*change as u64))),
        ]),
    };
    Json::array([
        Json::from(arrival.kind as u64),
        Json::from(arrival.segment),
        Json::from(arrival.position),
        Json::from(arrival.index),
        Json::from(arrival.status as u64),
        finality,
    ])
}

#[derive(Default)]
struct Delivered {
    opener: Option<SegmentOpener>,
    frames: Vec<FrameFoldResult>,
    items: Vec<ItemFinding>,
    profiles: Vec<ProfileViolation>,
    listing: Vec<Json>,
}

fn put_frame(frames: &mut Vec<FrameFoldResult>, frame: FrameFoldResult) {
    match frames.binary_search_by_key(&frame.position, |frame| frame.position) {
        Ok(index) => frames[index] = frame,
        Err(index) => frames.insert(index, frame),
    }
}

impl Delivered {
    fn accept(&mut self, event: Event<'_>) {
        match event {
            Event::Opener(opener) => {
                assert!(
                    self.opener.replace(opener).is_none(),
                    "single-segment work fixture"
                );
            }
            Event::Fold(frame) | Event::FoldReplaced(frame) => put_frame(&mut self.frames, frame),
            Event::ItemFinding(item) => self.items.push(item),
            Event::Profile(profile) => self.profiles.push(profile),
            Event::Identifier(arrival, _) | Event::Arrival(arrival, _) => {
                self.listing.push(arrival_value(arrival));
            }
            _ => {}
        }
    }

    fn report(
        &self,
        stream: &Stream<'_>,
        end: bool,
        labelling: ReadLabellingLimits,
    ) -> Result<Vec<u8>, ReadStopped> {
        let mut cursor = ResultCursor::default();
        let mut frames: Vec<_> = self
            .frames
            .iter()
            .map(|frame| frame.try_clone().unwrap())
            .collect();
        let changes = stream
            .result_delta(end, &mut cursor, |change| {
                if let FrameFoldChange::Set(frame) = change {
                    put_frame(&mut frames, frame.try_clone().unwrap());
                }
            })
            .map_err(read_stop)?;
        let point = cursor.observed_point().expect("captured stream point");
        assert_eq!(point.segment_count, 1, "one segment in the selected inputs");
        let progress = changes.segments().find_map(|change| match change {
            SegmentProgressChange::Set(progress) => Some(progress),
            SegmentProgressChange::Remove(_) => None,
        });
        let opener = self.opener.expect("settled opener");
        let mut report =
            ForwardSegmentReport::new(opener, point.segment_end.expect("segment end"), progress);
        report.frames = &frames;
        report.items = &self.items;
        let mut profiles = self.profiles.clone();
        for change in changes.iter() {
            match change {
                PointChange::Profile {
                    finding,
                    present: true,
                } => profiles.push(finding),
                PointChange::UncommittedTail { segment: 0, tail } => report.uncommitted = tail,
                _ => {}
            }
        }
        report.profiles = &profiles;
        let mut bytes = Vec::new();
        stream
            .write_segmented_read_result(&cursor, &[report], labelling, &mut bytes)
            .expect("native forward report");
        Ok(bytes)
    }
}

fn read_stop(failure: ReadFailure) -> ReadStopped {
    match failure {
        ReadFailure::Stopped(stop) => stop.stopped,
        other => panic!("unexpected native read failure: {other}"),
    }
}

fn stop_record(stop: ReadStopped) -> Vec<u8> {
    let items = match stop {
        ReadStopped::Budget { resource, stage } => {
            vec![1, resource as u64, u64::from(stage.code())]
        }
        ReadStopped::Cancelled => vec![2],
    };
    cbor::encode(&cbor::Value::Array(
        items.into_iter().map(cbor::Value::from).collect(),
    ))
}

fn work_record(stream: &Stream<'_>, offset: u64, report: Option<&[u8]>) -> Json {
    let debits = stream.context.work.observed_debits();
    let units = debits.iter().map(|debit| debit.units).sum::<u64>();
    let mut fields = vec![
        ("at", Json::from(offset)),
        ("labelling_spent", Json::from(0_u64)),
        ("cryptographic_spent", Json::from(units)),
        (
            "debits",
            Json::array(debits.iter().map(|debit| {
                Json::array([
                    Json::from(debit.stage.resource() as u64),
                    Json::from(u64::from(debit.stage.code())),
                    Json::from(debit.kind),
                    Json::from(debit.units),
                ])
            })),
        ),
    ];
    if let Some(report) = report {
        fields.push(("read_result", Json::from(hex::encode(report).as_str())));
    }
    Json::object(fields)
}

#[derive(PartialEq, Eq)]
struct Observation {
    points: Vec<Json>,
    work: Vec<Json>,
    listing: Vec<Json>,
    encoded: Result<Vec<u8>, ReadStopped>,
}

fn feed_to(
    stream: &mut Stream<'_>,
    delivery: &mut Delivered,
    bytes: &[u8],
    chunk_size: usize,
) -> Result<(), ReadStopped> {
    for chunk in bytes.chunks(chunk_size) {
        stream
            .feed(chunk, |event| delivery.accept(event))
            .map_err(read_stop)?;
    }
    Ok(())
}

fn replay(input: &[u8], case: &Json, chunk_size: usize) -> Observation {
    assert_eq!(text(&case["capacity"]["access"]), "forward");
    let (capacity, work, labelling) = limits(&case["capacity"]);
    let inputs = &case["read"];
    assert_eq!(
        uint(&inputs["registry_version"]),
        crate::v2::REGISTRY_VERSION
    );
    let public_keys: Vec<_> = array(&inputs["held_keys"])
        .iter()
        .map(|key| hex::decode(text(&key[2])).expect("held public key hex"))
        .collect();
    let signatures = signature_inputs(inputs, &public_keys);
    let mut stream = Stream::with_work(capacity, work, signatures, None);
    let mut delivery = Delivered::default();
    let mut points = Vec::new();
    let mut boundaries = Vec::new();
    let mut position = 0;
    let mut encoded = Ok(Vec::new());
    for point in array(&case["stream_points"]) {
        let at = uint(&point["at"]);
        let end = point["end"].as_bool().expect("declared end flag");
        let next = usize::try_from(at).expect("input offset");
        let observed = feed_to(
            &mut stream,
            &mut delivery,
            &input[position..next],
            chunk_size,
        )
        .and_then(|()| delivery.report(&stream, end, labelling));
        let report = match observed {
            Ok(report) => report,
            Err(stop) => {
                boundaries.push(work_record(&stream, at, None));
                encoded = Err(stop);
                break;
            }
        };
        if !end && (points.is_empty() || next > position) {
            boundaries.push(work_record(
                &stream,
                at,
                (next < input.len()).then_some(report.as_slice()),
            ));
        }
        position = next;
        points.push(Json::object([
            ("at", Json::from(at)),
            ("end", Json::from(end)),
            ("listing", Json::array(delivery.listing.iter().cloned())),
            ("result_sha256", Json::from(digest(&report).as_str())),
        ]));
        encoded = Ok(report);
    }
    if encoded.is_ok() && position < input.len() {
        encoded = feed_to(&mut stream, &mut delivery, &input[position..], chunk_size)
            .and_then(|()| delivery.report(&stream, false, labelling));
        boundaries.push(work_record(&stream, input.len() as u64, None));
    }
    Observation {
        points,
        work: boundaries,
        listing: delivery.listing,
        encoded,
    }
}

fn observe_job(root: &Path, job: &Json, suite: &str) -> Json {
    let id = text(&job["id"]);
    let (entry, row) = id.rsplit_once('#').expect("case entry and row");
    let row = row.parse::<usize>().expect("numeric row");
    assert_eq!(text(&job["scope"]), "current");
    assert_eq!(text(&job["suite_sha256"]), suite);
    let description = load_json(&root.join(entry));
    let case = &array(&description["cases"])[row];
    let input = fs::read(root.join(text(&job["input_file"]))).expect("authenticated byte input");
    let measured = digest(&input);
    assert_eq!(measured, text(&job["input_sha256"]), "{id}");
    let whole = replay(&input, case, input.len());
    let fragmented = replay(&input, case, 1);
    assert!(
        whole == fragmented,
        "{id}: byte fragmentation changed the observation"
    );
    let (result_field, result) = match whole.encoded {
        Ok(bytes) => ("read_result", bytes),
        Err(stop) => ("read_stopped", stop_record(stop)),
    };
    Json::object([
        ("id", Json::from(id)),
        ("suite_sha256", Json::from(suite)),
        ("input_sha256", Json::from(measured.as_str())),
        (result_field, Json::from(hex::encode(&result).as_str())),
        ("stream_points", Json::array(whole.points)),
        (
            "result",
            Json::object([
                (
                    "chunk_sizes",
                    Json::array([Json::from(input.len() as u64), Json::from(1_u64)]),
                ),
                ("work_at_boundaries", Json::array(whole.work)),
                ("retained_listing", Json::array(whole.listing)),
            ]),
        ),
    ])
}

#[test]
#[ignore = "requires the authenticated external GTS suite and a comparison job list"]
fn registry_three_forward_work_observations() {
    let settings =
        |key| PathBuf::from(std::env::var_os(key).unwrap_or_else(|| panic!("set {key}")));
    let root = settings("PURRDF_GTS_QUALIFICATION_VECTORS");
    let jobs = fs::read_to_string(settings("PURRDF_GTS_QUALIFICATION_JOBS"))
        .expect("qualification job list");
    let suite = digest(&fs::read(root.join("SHA256SUMS")).expect("suite manifest"));
    let observations: Vec<_> = jobs
        .lines()
        .map(|line| {
            let job = json::read(line).expect("qualification job JSON");
            observe_job(&root, &job, &suite)
        })
        .collect();
    assert_eq!(observations.len(), 3, "three current forward work jobs");
    let output = settings("PURRDF_GTS_QUALIFICATION_OUTPUT");
    let mut writer = BufWriter::new(File::create_new(&output).expect("new observation output"));
    for observed in observations {
        writeln!(writer, "{}", json::write_compact(&observed)).expect("write observation");
    }
    writer.flush().expect("flush observations");
}

mod supplemental;
