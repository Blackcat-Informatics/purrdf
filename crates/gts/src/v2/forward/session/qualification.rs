// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Native GTS observations for authenticated supplier jobs.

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
    ItemFindingChange, OpenerChange, PointChange, ResultCursor, SealNotice, SegmentOpener,
    SegmentProgress, SegmentProgressChange, SegmentRecoveryRefusal, StorageFinding,
    UncommittedFrameTail,
};
use crate::v2::parity::qualification as parity;
use crate::v2::sealing::qualification as sealing;
use crate::v2::{
    HeldKey, PayloadCapacity, ProfileViolation, RdfGraph, ReadCapacity, ReadGraph,
    ReadLabellingLimits, ReadStopped, ReadWork, SignatureInputs, WholeFileRead,
};

fn graph<'a, 'file>(file: &'a WholeFileRead<'file, '_>) -> &'a RdfGraph<'file> {
    let WholeFileRead::Opened(opened) = file else {
        panic!("opener")
    };
    let ReadGraph::Second(graph) = &opened.graph else {
        panic!("generation 2")
    };
    graph
}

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

fn held_fields(key: &Json) -> [&Json; 3] {
    match key.as_array().map(Vec::as_slice) {
        Some([id, algorithm, material]) => [id, algorithm, material],
        None => [&key["key_id"], &key["algorithm"], &key["public_key"]],
        _ => panic!("held key has an identifier, algorithm and public key"),
    }
}

fn signature_inputs<'a>(inputs: &Json, public_keys: &'a [Vec<u8>]) -> SignatureInputs<'a> {
    let held = array(&inputs["held_keys"])
        .iter()
        .zip(public_keys)
        .map(|(key, public_key)| {
            let [id, algorithm, _] = held_fields(key);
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
    segments: Vec<Segment>,
    listing: Vec<Json>,
}

#[derive(Clone, Default)]
struct Evidence {
    opener: Option<SegmentOpener>,
    progress: Option<SegmentProgress>,
    items: Vec<ItemFinding>,
    profiles: Vec<ProfileViolation>,
    storage: Vec<StorageFinding>,
    sealing: Vec<SealNotice>,
    refusal: Option<SegmentRecoveryRefusal>,
    tail: Option<UncommittedFrameTail>,
}

#[derive(Default)]
struct Segment {
    evidence: Evidence,
    frames: Vec<FrameFoldResult>,
}

fn segment(segments: &mut Vec<Segment>, ordinal: u64) -> &mut Segment {
    let ordinal = usize::try_from(ordinal).unwrap();
    if segments.len() <= ordinal {
        segments.resize_with(ordinal + 1, Segment::default);
    }
    &mut segments[ordinal]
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
                segment(&mut self.segments, opener.segment).evidence.opener = Some(opener);
            }
            Event::SegmentClosed(progress) => {
                segment(&mut self.segments, progress.segment())
                    .evidence
                    .progress = Some(progress);
            }
            Event::Fold(frame) | Event::FoldReplaced(frame) => put_frame(
                &mut segment(&mut self.segments, frame.segment).frames,
                frame,
            ),
            Event::ItemFinding(item) => segment(&mut self.segments, item.segment)
                .evidence
                .items
                .push(item),
            Event::Profile(profile) => segment(&mut self.segments, profile.segment)
                .evidence
                .profiles
                .push(profile),
            Event::SegmentRecoveryRefusal(refusal) => {
                segment(&mut self.segments, refusal.segment)
                    .evidence
                    .refusal = Some(refusal);
            }
            Event::Storage {
                segment: ordinal,
                finding,
            } => segment(&mut self.segments, ordinal)
                .evidence
                .storage
                .push(finding),
            Event::Sealing(notice) => segment(&mut self.segments, notice.key().0)
                .evidence
                .sealing
                .push(notice),
            Event::UncommittedTail {
                segment: ordinal,
                tail,
            } => segment(&mut self.segments, ordinal).evidence.tail = Some(tail),
            Event::Identifier(arrival, _)
            | Event::Arrival(arrival, _)
            | Event::IndexClaim(arrival, _, _) => {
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
        let dispatch = || {
            let mut bytes = Vec::new();
            assert!(
                stream
                    .write_dispatch_read_result(
                        end,
                        &[],
                        labelling,
                        |_, _| panic!("generation 2 only"),
                        &mut bytes,
                    )
                    .unwrap()
            );
            Ok(bytes)
        };
        if stream.dispatch_stopped {
            return dispatch();
        }
        let mut cursor = ResultCursor::default();
        let mut segments: Vec<_> = self
            .segments
            .iter()
            .map(|live| Segment {
                evidence: live.evidence.clone(),
                frames: live
                    .frames
                    .iter()
                    .map(|frame| frame.try_clone().unwrap())
                    .collect(),
            })
            .collect();
        let changes = stream
            .result_delta(end, &mut cursor, |change| {
                if let FrameFoldChange::Set(frame) = change {
                    put_frame(
                        &mut segment(&mut segments, frame.segment).frames,
                        frame.try_clone().unwrap(),
                    );
                }
            })
            .map_err(read_stop)?;
        let point = cursor.observed_point().expect("captured stream point");
        if point.segment_count == 0 {
            return dispatch();
        }
        let mut bytes = Vec::new();
        for change in changes.openers() {
            if let OpenerChange::Set(opener) = change {
                segment(&mut segments, opener.segment).evidence.opener = Some(opener);
            }
        }
        for change in changes.segments() {
            if let SegmentProgressChange::Set(progress) = change {
                segment(&mut segments, progress.segment()).evidence.progress = Some(progress);
            }
        }
        for change in changes.items() {
            if let ItemFindingChange::Set(item) = change {
                segment(&mut segments, item.segment)
                    .evidence
                    .items
                    .push(item);
            }
        }
        for change in changes.iter() {
            match change {
                PointChange::Profile {
                    finding,
                    present: true,
                } => segment(&mut segments, finding.segment)
                    .evidence
                    .profiles
                    .push(finding),
                PointChange::UncommittedTail {
                    segment: ordinal,
                    tail,
                } => segment(&mut segments, ordinal).evidence.tail = tail,
                PointChange::SegmentRecoveryRefusal(Some(refusal)) => {
                    segment(&mut segments, refusal.segment).evidence.refusal = Some(refusal);
                }
                PointChange::Sealing {
                    notice,
                    present: true,
                } => segment(&mut segments, notice.key().0)
                    .evidence
                    .sealing
                    .push(notice),
                PointChange::Storage(findings) => segments
                    .last_mut()
                    .unwrap()
                    .evidence
                    .storage
                    .extend(findings.into_iter().flatten()),
                PointChange::ProjectedStorage {
                    offset,
                    finding: Some(finding),
                } => {
                    let owner = segments
                        .iter_mut()
                        .rev()
                        .find(|s| s.evidence.opener.unwrap().offset <= offset)
                        .unwrap();
                    owner.evidence.storage.push(finding);
                }
                _ => {}
            }
        }
        let reports: Vec<_> = segments
            .iter()
            .enumerate()
            .map(|(index, record)| {
                let evidence = &record.evidence;
                let next = segments.get(index + 1).and_then(|s| s.evidence.opener);
                let end = next
                    .map_or(point.segment_end, |opener| opener.preceding_segment_end())
                    .unwrap();
                let mut report =
                    ForwardSegmentReport::new(evidence.opener.unwrap(), end, evidence.progress);
                report.next_opener = next;
                report.frames = &record.frames;
                report.items = &evidence.items;
                report.profiles = &evidence.profiles;
                report.storage = &evidence.storage;
                report.sealing = &evidence.sealing;
                report.uncommitted = evidence.tail;
                report.recovery_refusal = evidence.refusal;
                report
            })
            .collect();
        stream
            .write_segmented_read_result(&cursor, &reports, labelling, &mut bytes)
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
    failed_read: Option<Vec<u8>>,
}

#[derive(Clone, Copy)]
enum PointDetail {
    Work,
    Prefix,
    FreshPrefix,
}

fn feed_to(
    stream: &mut Stream<'_>,
    delivery: &mut Delivered,
    bytes: &[u8],
    chunk_size: usize,
) -> Result<(), ReadStopped> {
    // The terminal generation refusal has a P7 dispatch report. No
    // additional feed or segment projection is valid on that stream.
    if stream.dispatch_stopped {
        return Ok(());
    }
    for chunk in bytes.chunks(chunk_size) {
        match stream.feed(chunk, |event| delivery.accept(event)) {
            Ok(()) => {}
            Err(ReadFailure::Generation(_)) if stream.dispatch_stopped => break,
            Err(error) => return Err(read_stop(error)),
        }
    }
    Ok(())
}

fn replay(
    input: &[u8],
    case: &Json,
    chunk_size: usize,
    detail: PointDetail,
    implicit: Option<&cbor::Value>,
) -> Observation {
    assert_eq!(text(&case["capacity"]["access"]), "forward");
    let (capacity, work, labelling) = limits(&case["capacity"]);
    let inputs = case.get("read");
    let dispatch = inputs.is_some_and(|inputs| {
        assert_eq!(
            uint(&inputs["registry_version"]),
            crate::v2::REGISTRY_VERSION
        );
        match text(&inputs["readers"]) {
            "second_only" => false,
            "first_and_second" => true,
            other => panic!("unknown reader declaration {other}"),
        }
    });
    let keyed = inputs.filter(|read| {
        assert_eq!(
            read.get("held_keys").is_some(),
            read.get("trusted_keys").is_some()
        );
        read.get("held_keys").is_some()
    });
    let public_keys: Vec<_> = keyed.map_or_else(Vec::new, |inputs| {
        array(&inputs["held_keys"])
            .iter()
            .map(|key| hex::decode(text(held_fields(key)[2])).expect("held public key hex"))
            .collect()
    });
    let start = || {
        let signatures = match (keyed, implicit) {
            (Some(read), None) => signature_inputs(read, &public_keys),
            (None, Some(keys)) => whole::implicit_keys(keys),
            (None, None) if inputs.is_some() => SignatureInputs::default(),
            _ => panic!("missing or ambiguous P7 key inputs"),
        };
        if dispatch {
            Stream::core_with_dispatch(capacity, work, signatures, None)
        } else {
            Stream::core_with_work(capacity, work, signatures, None)
        }
    };
    let mut stream = start();
    let mut delivery = Delivered::default();
    let mut points = Vec::new();
    let mut boundaries = Vec::new();
    let mut position = 0;
    let mut encoded = Ok(Vec::new());
    let failure = inputs.and_then(|read| read.get("read_failure"));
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
        .and_then(|()| {
            if let Some(failure) = failure {
                let offset = uint(&failure["offset"]);
                assert!(at <= offset, "observation after a terminal read failure");
                if at == offset {
                    stream.read_failed(uint(&failure["length"]));
                }
            }
            delivery.report(&stream, end, labelling)
        });
        let report = match observed {
            Ok(report) => report,
            Err(stop) => {
                boundaries.push(work_record(&stream, at, None));
                encoded = Err(stop);
                break;
            }
        };
        if matches!(detail, PointDetail::FreshPrefix) {
            let mut fresh = start();
            let mut standalone = Delivered::default();
            feed_to(&mut fresh, &mut standalone, &input[..next], input.len())
                .expect("fresh native prefix feed");
            let independent = standalone
                .report(&fresh, true, labelling)
                .expect("fresh native prefix at declared end");
            assert!(
                report == independent,
                "fresh prefix at byte {at} differs from the live point (end={end})"
            );
            assert_eq!(delivery.listing, standalone.listing, "fresh prefix at {at}");
        }
        if !end && (points.is_empty() || next > position) {
            boundaries.push(work_record(
                &stream,
                at,
                (next < input.len()).then_some(report.as_slice()),
            ));
        }
        position = next;
        let mut fields = vec![
            ("at", Json::from(at)),
            ("end", Json::from(end)),
            ("listing", Json::array(delivery.listing.iter().cloned())),
            ("result_sha256", Json::from(digest(&report).as_str())),
        ];
        // The schedule names the output fields at each boundary.
        if !matches!(detail, PointDetail::Work) && point.get("segments").is_some() {
            fields.extend(prefix::details(&report));
        } else if point.get("tag").is_some() {
            let [tag, ..] = prefix::details(&report);
            fields.push(tag);
        }
        points.push(Json::object(fields));
        encoded = Ok(report);
    }
    let mut failed_read = None;
    if let Some(failure) = failure {
        assert_eq!(
            position as u64,
            uint(&failure["offset"]),
            "missing failure point"
        );
        failed_read = Some(encoded.expect("terminal read report"));
        // P7-52 ends the stream here. Read the complete input independently.
        let mut full = start();
        let mut history = Delivered::default();
        encoded = feed_to(&mut full, &mut history, input, chunk_size)
            .and_then(|()| history.report(&full, true, labelling));
    } else if encoded.is_ok() && position < input.len() {
        encoded = feed_to(&mut stream, &mut delivery, &input[position..], chunk_size)
            .and_then(|()| delivery.report(&stream, false, labelling));
        boundaries.push(work_record(&stream, input.len() as u64, None));
    }
    Observation {
        points,
        work: boundaries,
        listing: delivery.listing,
        encoded,
        failed_read,
    }
}

fn observe_result(root: &Path, entry: &str, job: &Json, case: &Json, bytes: &[u8]) -> Json {
    let access = text(&job["access"]);
    if entry == collection::ENTRY {
        assert_eq!(access, "operation");
        return collection::observe(root, case);
    }
    if entry == strings::ENTRY && access == "operation" {
        return strings::keys(case);
    }
    let inputs = &case["read"];
    assert_eq!(
        uint(&inputs["registry_version"]),
        crate::v2::REGISTRY_VERSION
    );
    let capacity = case.get("capacities_read").map_or_else(
        || &case["capacity"],
        |variants| {
            array(variants)
                .iter()
                .find(|input| text(&input["access"]) == access)
                .unwrap()
        },
    );
    assert_eq!(text(&capacity["access"]), access);
    let (second_generation, work, labelling) = limits(capacity);
    let limits = crate::v2::ReadLimits {
        second_generation,
        work,
        labelling: Some(labelling),
        ..crate::v2::ReadLimits::default()
    };
    let public_keys: Vec<_> = inputs.get("held_keys").map_or_else(Vec::new, |keys| {
        array(keys)
            .iter()
            .map(|key| hex::decode(text(held_fields(key)[2])).unwrap())
            .collect()
    });
    let keys = || {
        if inputs.get("held_keys").is_some() {
            signature_inputs(inputs, &public_keys)
        } else {
            assert!(inputs.get("trusted_keys").is_none());
            SignatureInputs::default()
        }
    };
    match entry {
        payload::ENTRY => {
            assert_eq!(public_keys.len(), 0, "reference probes have no keys");
            payload::observe(bytes, limits, case, access)
        }
        sources::ENTRY => sources::observe(access, case, bytes, limits, keys),
        strings::ENTRY => {
            let supplied = job["references"]
                .get("evidence_file")
                .map(|file| whole::input(root, text(file)));
            assert_eq!(supplied.is_some(), case.get("evidence_file").is_some());
            strings::observe(
                access,
                case,
                bytes,
                supplied.as_deref().unwrap_or(bytes),
                limits,
                keys,
            )
        }
        summary::ENTRY => summary::observe(access, case, bytes, limits, keys),
        _ => panic!("unexpected result entry {entry}"),
    }
}

fn observe_job(
    selection: Selection<'_>,
    frozen: &Frozen,
    job: &Json,
    suite: &str,
    case: &Json,
    inputs: Option<&whole::CoreInputs>,
    document: &Json,
) -> Json {
    let root = frozen.root.as_path();
    let id = text(&job["id"]);
    let (entry, _) = id.rsplit_once('#').expect("case entry and row");
    assert_eq!(text(&job["scope"]), "current");
    let access = text(&job["access"]);
    assert_eq!(text(&job["suite_sha256"]), suite);
    let supplemental_work = array(&job["fields"])
        .iter()
        .any(|field| text(field) == "result");
    let mut input = whole::input(root, text(&job["input_file"]));
    if entry == locator::ENTRY {
        locator::derive(&mut input, job, case);
    } else {
        assert!(job.get("recipe").is_none(), "{id}: source needs a recipe");
    }
    let measured = digest(&input);
    assert_eq!(measured, text(&job["input_sha256"]), "{id}");
    if storage::is_conversion(entry) {
        assert_eq!(access, "whole");
        return storage::conversions(entry, case, job, &input, suite, &measured);
    }
    if matches!(selection, Selection::Registry) {
        return registry::observe(frozen, job, suite, case, &input, &measured);
    }
    if matches!(entry, storage::CHUNKER | storage::CHOICE) {
        assert_eq!(access, "operation");
        assert_eq!(array(&job["fields"]), &[Json::from("result")]);
        return Json::object([
            ("id", job["id"].clone()),
            ("suite_sha256", Json::from(suite)),
            ("input_sha256", Json::from(measured)),
            ("result", storage::operation(entry, &input)),
        ]);
    }
    if entry == publication::ENTRY {
        return publication::observe(job, case, suite, &measured);
    }
    if entry == STATE_OPERATIONS {
        assert_eq!(access, "operation");
        assert_eq!(array(&job["fields"]), &[Json::from("result")]);
        assert_eq!(text(&job["input_file"]), entry);
        let result = crate::v2::state::observe_state_operation(case, |path| frozen.bytes(path));
        return Json::object([
            ("id", job["id"].clone()),
            ("suite_sha256", Json::from(suite)),
            ("input_sha256", Json::from(measured)),
            ("result", result),
        ]);
    }
    if entry == "P12/executables.json" {
        assert_eq!(access, "operation");
        assert_eq!(array(&job["fields"]), &[Json::from("result")]);
        return Json::object([
            ("id", job["id"].clone()),
            ("suite_sha256", Json::from(suite)),
            ("input_sha256", Json::from(measured)),
            ("result", crate::v2::state::observe_executable(case, &input)),
        ]);
    }
    if entry == "P12/working-state-evidence/boundaries.json" {
        assert_eq!(access, "operation");
        assert_eq!(
            array(&job["fields"]),
            &[Json::from("directory_digest"), Json::from("result")]
        );
        let (directory, result) = crate::v2::state::observe_directory(case, &input);
        return Json::object([
            ("id", job["id"].clone()),
            ("suite_sha256", Json::from(suite)),
            ("input_sha256", Json::from(measured)),
            ("directory_digest", Json::from(hex::encode(&directory))),
            ("result", result),
        ]);
    }
    if entry == "PF-files/safe-extraction.json" {
        assert_eq!(access, "operation");
        return Json::object([
            ("id", job["id"].clone()),
            ("suite_sha256", Json::from(suite)),
            ("input_sha256", Json::from(measured)),
            (
                "result",
                crate::v2::extraction::qualification::observe(case),
            ),
        ]);
    }
    if matches!(selection, Selection::Publication) || admission::JOBS.contains(&id) {
        return admission::observe(frozen, job, suite, case, &input, &measured);
    }
    if entry == crate::v2::snapshot::witnesses::ENTRY
        || entry == recipient::ENTRY
        || sealing::ENTRIES.contains(&entry)
    {
        assert_eq!(access, "operation");
        let mut fields = match entry {
            crate::v2::snapshot::witnesses::ENTRY => {
                crate::v2::snapshot::witnesses::observe(document, id)
            }
            recipient::ENTRY => recipient::observe(frozen, document, id),
            _ => sealing::observe(entry, case),
        };
        fields.extend([
            ("id", job["id"].clone()),
            ("suite_sha256", Json::from(suite)),
            ("input_sha256", Json::from(measured)),
        ]);
        return Json::object(fields);
    }
    if matches!(
        entry,
        crate::v2::snapshot::shapes::ENTRY | decisions::ENTRY | compound::ENTRY
    ) {
        assert_eq!(access, "operation");
        assert_eq!(array(&job["fields"]), &[Json::from("expected")]);
        let result = match entry {
            decisions::ENTRY => decisions::observe(case, document),
            compound::ENTRY => compound::observe(case, document),
            _ => Json::from(crate::v2::snapshot::shapes::observe(
                case,
                descriptors::BOUNDS,
            )),
        };
        return Json::object([
            ("id", job["id"].clone()),
            ("suite_sha256", Json::from(suite)),
            ("input_sha256", Json::from(measured)),
            ("expected", result),
        ]);
    }
    if entry == descriptors::ENTRY {
        return descriptors::observe(frozen, job, case, suite, &measured);
    }
    if entry == budget::ENTRY {
        assert_eq!(access, "operation");
        return budget::observe(frozen, document, case, job, &measured);
    }
    if entry == paged::ENTRY || parity::ENTRIES.contains(&entry) {
        assert_eq!(array(&job["fields"]), &[Json::from("result")]);
        let result = if entry == paged::ENTRY {
            assert_eq!(access, "operation");
            paged::observe(&document["projection"], &case["input"], &input)
        } else {
            parity::observe(entry, case)
        };
        return Json::object([
            ("id", job["id"].clone()),
            ("suite_sha256", Json::from(suite)),
            ("input_sha256", Json::String(measured)),
            ("result", result),
        ]);
    }
    if proofs::ENTRIES.contains(&entry) {
        assert_eq!(access, "operation");
        return proofs::observe(frozen, entry, job, case, suite, &measured);
    }
    if entry == locator::ENTRY {
        return locator::observe(root, job, suite, document, case, &input, &measured);
    }
    if matches!(
        entry,
        summary::ENTRY | payload::ENTRY | strings::ENTRY | sources::ENTRY | collection::ENTRY
    ) {
        return Json::object([
            ("id", job["id"].clone()),
            ("suite_sha256", Json::from(suite)),
            ("input_sha256", Json::String(measured)),
            ("result", observe_result(root, entry, job, case, &input)),
        ]);
    }
    if access == "sparse" {
        return sparse::observe(job, suite, case, &input, &measured);
    }
    if access == "whole" {
        if matches!(selection, Selection::Primitives)
            || entry.starts_with(storage::payloads::PREFIX)
        {
            assert!(matches!(array(&job["fields"]), [field] if text(field) == "result"));
            let result = match selection {
                Selection::Primitives => primitives::observe(entry, &input),
                Selection::Storage => {
                    storage::payloads::observe(frozen, entry, document, case, &input)
                }
                _ => panic!("unexpected standalone payload {id}"),
            };
            return Json::object([
                ("id", Json::from(id)),
                ("suite_sha256", Json::from(suite)),
                ("input_sha256", Json::String(measured)),
                ("result", result),
            ]);
        }
        return whole::observe(
            frozen,
            job,
            suite,
            case,
            &input,
            &measured,
            inputs.expect("whole inputs"),
        );
    }
    let inputs = inputs.map(|core| &core.keys);
    if array(&job["fields"]).len() == 1 {
        return direct_forward(
            job,
            suite,
            case,
            &input,
            &measured,
            inputs.expect("forward inputs"),
        );
    }
    assert_eq!(access, "forward", "{id}");
    let detail = if supplemental_work {
        PointDetail::Work
    } else if entry == "P7/stream-every-prefix.json" {
        PointDetail::FreshPrefix
    } else {
        PointDetail::Prefix
    };
    let wide = replay(&input, case, input.len(), detail, inputs);
    assert!(
        wide == replay(&input, case, 1, detail, inputs),
        "{id}: byte fragmentation changed the observation"
    );
    if id == "P7/stream-chunking.json#0" {
        for chunk_size in [7, 4096] {
            assert!(
                wide == replay(&input, case, chunk_size, detail, inputs),
                "{id}: {chunk_size}-byte chunks changed the observation"
            );
        }
    }
    let (result_field, result) = match wide.encoded {
        Ok(bytes) => ("read_result", bytes),
        Err(stop) => ("read_stopped", stop_record(stop)),
    };
    let mut fields = vec![
        ("id", Json::from(id)),
        ("suite_sha256", Json::from(suite)),
        ("input_sha256", Json::from(measured.as_str())),
        (result_field, Json::from(hex::encode(&result).as_str())),
        ("stream_points", Json::array(wide.points)),
    ];
    if let Some(failed) = wide.failed_read {
        fields.push(("failed_read_result", Json::String(hex::encode(&failed))));
    }
    if supplemental_work {
        fields.push((
            "result",
            Json::object([
                (
                    "chunk_sizes",
                    Json::array([Json::from(input.len() as u64), Json::from(1_u64)]),
                ),
                ("work_at_boundaries", Json::array(wide.work)),
                ("retained_listing", Json::array(wide.listing)),
            ]),
        ));
    }
    Json::object(fields)
}

/// Exercise the whole received prefix at declared end with both chunkings.
/// P7 §3.7 omits the reference encoder under forward access.
fn direct_forward(
    job: &Json,
    suite: &str,
    case: &Json,
    input: &[u8],
    measured: &str,
    keys: &cbor::Value,
) -> Json {
    let id = text(&job["id"]);

    let (limits, work, labelling) = limits(&case["capacity"]);
    let read = |width| {
        let mut stream = Stream::core_with_work(limits, work, whole::implicit_keys(keys), None);
        let mut delivery = Delivered::default();
        feed_to(&mut stream, &mut delivery, input, width)
            .unwrap_or_else(|error| panic!("{id}: {error:?}"));
        delivery
            .report(&stream, true, labelling)
            .unwrap_or_else(|error| panic!("{id}: {error:?}"))
    };
    let result = read(input.len().max(1));
    assert!(result == read(1), "{id}: fragmentation changes the result");
    Json::object([
        ("id", Json::from(id)),
        ("suite_sha256", Json::from(suite)),
        ("input_sha256", Json::from(measured)),
        ("read_result", Json::from(hex::encode(&result).as_str())),
    ])
}

#[test]
#[ignore = "requires the authenticated external GTS suite and current job list"]
fn registry_three_forward_results() {
    run_selection(Selection::DirectForward);
}

pub(super) const PREFIX_JOBS: &[&str] = &[
    "P7/stream-before-first-item.json#2",
    "P7/stream-chunking.json#0",
    "P7/stream-end-declared.json#0",
    "P7/stream-every-prefix.json#0",
    "P7/stream-every-prefix.json#1",
    "P7/stream-every-prefix.json#2",
    "P7/stream-prefix-guarantee.json#0",
    "P7/stream-prefix-guarantee.json#1",
    "P7/stream-prefix-guarantee.json#2",
    "P7/stream-prefix-guarantee.json#3",
    "P7/stream-prefix-guarantee.json#4",
];

fn forward_result(job: &Json) -> bool {
    if text(&job["access"]) != "forward" || PREFIX_JOBS.contains(&text(&job["id"])) {
        return false;
    }
    match array(&job["fields"]) {
        [field] => text(field) == "read_result",
        [result, points] => text(result) == "read_result" && text(points) == "stream_points",
        [result, points, failed] => {
            text(result) == "read_result"
                && text(points) == "stream_points"
                && text(failed) == "failed_read_result"
        }
        _ => false,
    }
}

pub(super) fn run_jobs(expected: &[&str]) {
    run_selection(Selection::Forward(expected));
}

#[derive(Clone, Copy)]
enum Selection<'a> {
    Forward(&'a [&'a str]),
    DirectForward,
    Whole,
    Storage,
    Recipient,
    Authority,
    Sparse,
    Indexed,
    Primitives,
    Publication,
    Admission,
    Collection,
    StateOperations,
    Registry,
}

fn settings(key: &str) -> PathBuf {
    PathBuf::from(std::env::var_os(key).unwrap_or_else(|| panic!("set {key}")))
}

struct Frozen {
    root: PathBuf,
    manifest: String,
    registry: std::sync::OnceLock<Json>,
}

impl Frozen {
    fn bytes(&self, relative: &str) -> Vec<u8> {
        let pin = self
            .manifest
            .lines()
            .filter_map(|line| line.split_once("  "))
            .find_map(|(pin, name)| (name == relative).then_some(pin))
            .expect("companion input has a suite digest");
        let bytes = whole::input(&self.root, relative);
        assert_eq!(digest(&bytes), pin, "{relative}");
        bytes
    }

    fn description(&self, name: &str) -> Json {
        json::read_slice(&self.bytes(name), json::Limits::DEFAULT)
            .expect("pinned suite description")
    }
}

fn vectors() -> (Frozen, String) {
    let root = settings("PURRDF_GTS_QUALIFICATION_VECTORS");
    let manifest = fs::read_to_string(root.join("SHA256SUMS")).expect("suite manifest");
    let suite = digest(manifest.as_bytes());
    assert_eq!(
        suite, "e0ad3732ea132de16ec281cae4d3ba6747034527bf879e078b2c848a90a9be13",
        "GTS suite manifest"
    );
    (
        Frozen {
            root,
            manifest,
            registry: std::sync::OnceLock::new(),
        },
        suite,
    )
}

const CURRENT: &str = "1299ac18eb816ab5c1cfb764b701a7252f43841cf34ad82626233457e2ea91d2";

fn schedule(key: &str, expected: Option<&str>) -> Vec<Json> {
    let jobs = fs::read_to_string(settings(key)).expect("qualification job list");
    if let Some(expected) = expected {
        assert_eq!(digest(jobs.as_bytes()), expected, "{key} JSONL schedule");
    }
    let jobs: Vec<_> = jobs
        .lines()
        .map(|line| json::read(line).expect("qualification job JSON"))
        .collect();
    let mut identities: Vec<_> = jobs.iter().map(|job| text(&job["id"])).collect();
    identities.sort_unstable();
    assert!(!identities.is_empty(), "empty job selection");
    assert!(
        identities.windows(2).all(|ids| ids[0] != ids[1]),
        "duplicate job"
    );
    jobs
}

#[test]
#[ignore = "requires the authenticated external GTS suite and selected job list"]
fn registry_three_indexed_observations() {
    run_selection(Selection::Indexed);
}

#[test]
#[ignore = "requires the authenticated external GTS suite and current job list"]
fn registry_three_collection_observations() {
    run_selection(Selection::Collection);
}

#[test]
#[ignore = "requires the authenticated external GTS suite and selected admission jobs"]
fn registry_three_admission_observations() {
    run_selection(Selection::Admission);
}

const INDEXED_JOBS: usize = 422;
const PRIMITIVE_JOBS: usize = 60;

#[test]
#[ignore = "requires the authenticated external GTS suite and primitive jobs"]
fn registry_three_primitive_observations() {
    run_selection(Selection::Primitives);
}

#[test]
#[ignore = "requires the authenticated external GTS suite and publication jobs"]
fn registry_three_publication_observations() {
    run_selection(Selection::Publication);
}

const STATE_OPERATIONS: &str = "P12/state-operations.json";

#[test]
#[ignore = "requires the authenticated external GTS suite and current job list"]
fn registry_three_state_operations_observations() {
    run_selection(Selection::StateOperations);
}

fn run_selection(selection: Selection<'_>) {
    let (frozen, suite) = vectors();
    if matches!(selection, Selection::Indexed) {
        paged::check_unicode(&frozen);
    }
    let jobs = schedule(
        "PURRDF_GTS_QUALIFICATION_JOBS",
        match selection {
            Selection::Indexed => {
                Some("74334afd1fc2318f3545055157b8b036a092d9a7c417dd2deb22aae61220526f")
            }
            Selection::Storage => {
                Some("cded3871913c9ac712a39d688827503fc992664b7c2885ebcfff01d1ccd429d4")
            }
            Selection::Recipient => {
                Some("8d45e79ee805537a87baaf2e6a12a0302e4ac1bf2196a83f2b2ba45ed895d380")
            }
            Selection::Authority => {
                Some("327b22b09d676d2d869c6b51666157080b3e719a15fcec746e4aeaeda7857056")
            }
            Selection::Admission => {
                Some("28b5bbf76909f25d563d735bc968f549fddb5d8a8182fb233dd25021b906fb5e")
            }
            Selection::Primitives => {
                Some("331a6cd68cc08d4e6bbf5f0384d97f857ec1f67c9a8390dda6aad62affeeb939")
            }
            Selection::Publication => {
                Some("e878c4df26f9560960d6dd548006e3ee8d68e94669430f49828545b4c4d9b68b")
            }
            Selection::Forward(_) => None,
            _ => Some(CURRENT),
        },
    );
    if let Selection::Forward(expected) = selection {
        let mut identities: Vec<_> = jobs.iter().map(|job| text(&job["id"])).collect();
        identities.sort_unstable();
        assert_eq!(identities, expected, "selected forward jobs");
    } else {
        assert_eq!(
            jobs.len(),
            match selection {
                Selection::Indexed => INDEXED_JOBS,
                Selection::Primitives => PRIMITIVE_JOBS,
                Selection::Storage => 26 + storage::CONVERSIONS + storage::payloads::ROWS,
                Selection::Recipient => 34,
                Selection::Authority => 85,
                Selection::Admission => 75,
                Selection::Publication => 45,
                _ => 4_397,
            },
            "current schedule"
        );
    }
    let output = settings("PURRDF_GTS_QUALIFICATION_OUTPUT");
    let mut writer = BufWriter::new(File::create_new(&output).expect("new observation output"));
    let mut count = 0;
    let mut differences = Vec::new();
    let mut failed = Vec::new();
    let mut description = None;
    let authority =
        matches!(selection, Selection::Authority).then(|| authority::Inputs::load(&frozen));
    for job in &jobs {
        let id = text(&job["id"]);
        let (entry, row) = id.rsplit_once('#').expect("case entry and row");
        match selection {
            Selection::Publication if text(&job["input_file"]) != entry => continue,
            Selection::Admission if !admission::JOBS.contains(&id) => continue,
            Selection::Collection if entry != collection::ENTRY => continue,
            Selection::StateOperations if entry != STATE_OPERATIONS => continue,
            Selection::Registry if !registry::selected(job) => continue,
            Selection::DirectForward if !forward_result(job) => continue,
            Selection::Whole if !whole::requested(job) => continue,
            Selection::Storage
                if text(&job["access"]) != "operation"
                    && !storage::READS.contains(&id)
                    && !entry.starts_with(storage::payloads::PREFIX)
                    && !storage::is_conversion(entry) =>
            {
                continue;
            }
            Selection::Sparse if text(&job["access"]) != "sparse" => continue,
            _ => {}
        }
        if !matches!(description, Some((name, _)) if name == entry) {
            description = Some((entry, frozen.description(entry)));
        }
        let (_, document) = description.as_ref().expect("loaded case description");
        if let Some(authority) = &authority {
            assert_eq!(text(&job["access"]), "operation");
            assert_eq!(text(&job["scope"]), "current");
            assert_eq!(text(&job["suite_sha256"]), suite);
            assert_eq!(text(&job["input_file"]), entry);
            let measured = digest(&frozen.bytes(entry));
            assert_eq!(text(&job["input_sha256"]), measured);
            let Some(mut fields) = authority::observe(authority, &frozen, job, document) else {
                continue;
            };
            assert!(
                fields
                    .iter()
                    .map(|(k, _)| *k)
                    .eq(array(&job["fields"]).iter().map(text))
            );
            fields.extend([
                ("id", job["id"].clone()),
                ("suite_sha256", Json::from(suite.as_str())),
                ("input_sha256", Json::from(measured)),
            ]);
            writeln!(writer, "{}", json::write_compact(&Json::object(fields)))
                .expect("write authority observation");
            count += 1;
            continue;
        }
        let case = if matches!(
            entry,
            crate::v2::snapshot::witnesses::ENTRY | recipient::ENTRY
        ) {
            document
        } else {
            let row = if let Some((row, access)) = row.split_once('/') {
                assert_eq!(access, text(&job["access"]), "{id}");
                row
            } else {
                row
            };
            &array(&document["cases"])[row.parse::<usize>().expect("numeric row")]
        };
        if matches!(selection, Selection::Registry)
            && whole::requested(job)
            && id != "P7/read__read-failed.json#0"
            && case
                .get("read")
                .and_then(|r| r.get("holds_reference_encoder"))
                .and_then(Json::as_bool)
                != Some(true)
        {
            continue;
        }
        let inputs = match selection {
            Selection::Storage if storage::READS.contains(&id) => {
                Some(whole::reader_inputs(case, true).expect("storage inputs"))
            }
            Selection::Whole | Selection::Indexed if whole::requested(job) => {
                let Some(inputs) = whole::reader_inputs(case, false) else {
                    continue;
                };
                Some(inputs)
            }
            Selection::DirectForward | Selection::Forward(_)
                if case.get("read").is_some_and(|read| {
                    read.get("readers").is_some() && read.get("profiles").is_none()
                }) && array(&job["fields"])
                    .iter()
                    .any(|field| text(field) == "stream_points") =>
            {
                None
            }
            Selection::DirectForward | Selection::Forward(_)
                if !array(&job["fields"])
                    .iter()
                    .any(|field| text(field) == "result") =>
            {
                let [readers, registry, profiles, capacity, marks, keys] = whole::declaration(case);
                if prefix::uint(&readers) != 1 || !prefix::array(&profiles).is_empty() {
                    continue;
                }
                assert_eq!(prefix::uint(&registry), crate::v2::REGISTRY_VERSION, "{id}");
                assert_eq!(prefix::array(&capacity)[10], cbor::Value::from(2_u8));
                assert_eq!(prefix::array(&marks), [cbor::Value::from(1_u8)]);
                Some(whole::CoreInputs {
                    readers: crate::v2::read::report_header::ReaderClaim::Core,
                    keys,
                })
            }
            _ => None,
        };
        let observe = || {
            observe_job(
                selection,
                &frozen,
                job,
                &suite,
                case,
                inputs.as_ref(),
                document,
            )
        };
        // Independent supplier jobs share immutable inputs. Report all failed
        // jobs in one run and never qualify a partial output.
        let observed = match std::panic::catch_unwind(observe) {
            Ok(row) => row,
            Err(cause) => {
                let message = if let Some(s) = cause.downcast_ref::<String>() {
                    s.clone()
                } else if let Some(s) = cause.downcast_ref::<&str>() {
                    (*s).to_owned()
                } else {
                    std::panic::resume_unwind(cause)
                };
                failed.push((id, message));
                continue;
            }
        };
        if matches!(
            selection,
            Selection::Storage | Selection::Admission | Selection::Publication
        ) {
            for field in array(&job["fields"]).iter().map(text) {
                let companion;
                let expected =
                    if entry == "P6/sign-composite-reproduce.json" && field == "value_sha256" {
                        let name = text(&job["references"]["value_file"]);
                        companion = Json::from(digest(&frozen.bytes(name)));
                        &companion
                    } else {
                        &case[field]
                    };
                if &observed[field] != expected {
                    differences.push((id, field));
                }
            }
        }
        writeln!(writer, "{}", json::write_compact(&observed)).expect("write observation");
        count += 1;
    }
    writer.flush().expect("flush observations");
    assert!(failed.is_empty(), "observation failures {failed:?}");
    assert_eq!(
        count,
        match selection {
            Selection::Forward(expected) => expected.len(),
            Selection::Whole => 2_443,
            Selection::Storage =>
                storage::READS.len() + 8 + storage::CONVERSIONS + storage::payloads::ROWS,
            Selection::Recipient => 34,
            Selection::Authority => 52,
            Selection::DirectForward => 90,
            Selection::Sparse => 100,
            Selection::Admission => admission::JOBS.len(),
            Selection::Publication => 19,
            Selection::Collection => 9,
            Selection::StateOperations => 62,
            Selection::Registry => 531,
            Selection::Primitives => PRIMITIVE_JOBS,
            Selection::Indexed => INDEXED_JOBS,
        },
        "selected observation count"
    );
    assert!(
        differences.is_empty(),
        "observation differences {differences:?}"
    );
}

#[test]
#[ignore = "requires the authenticated external GTS suite and a comparison job list"]
fn registry_three_forward_work_observations() {
    run_jobs(&[
        "P7/stream-budget-fragmentation.json#0",
        "P7/stream-budget-fragmentation.json#1",
        "P7/stream-pending-signature-budget.json#1",
    ]);
}

#[test]
#[ignore = "requires the authenticated external GTS suite and current job list"]
fn registry_three_registry_observations() {
    run_selection(Selection::Registry);
}

mod admission;
mod authority;
mod budget;
mod collection;
mod compound;
mod decisions;
mod dependencies;
mod descriptors;
mod discovery;
mod folds;
mod framing;
mod indexes;
mod locator;
mod lowering;
mod paged;
mod payload;
mod prefix;
mod primitives;
mod projection;
mod proofs;
mod publication;
mod recipient;
mod recovery;
mod registry;
mod seals;
mod signatures;
mod sources;
mod sparse;
mod storage;
mod strings;
mod summary;
mod supplemental;
mod whole;
