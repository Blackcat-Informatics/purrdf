// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
//! P1 companion observations from the native report and authenticated bytes.
use super::{
    prefix::{array, optional, uint},
    text,
};
use purrdf_hash::hex;
use purrdf_lex::{
    cbor::{self, Value},
    json::Value as Json,
};
use std::io::Read as _;

pub(super) fn label(table: &Json, group: &str, n: u64) -> Json {
    Json::from(text(&table["enumerations"][group][n.to_string().as_str()]))
}

fn extent(input: &[u8], rec: &[Value]) -> (usize, usize) {
    let start = usize::try_from(uint(&rec[1])).unwrap();
    let length = usize::try_from(uint(&rec[2])).unwrap();
    assert!(start <= input.len() && length <= input.len() - start);
    (start, length)
}

fn item(input: &[u8], rec: &[Value]) -> Value {
    let (start, length) = extent(input, rec);
    let (record, used) = cbor::decode_prefix(&input[start..], cbor::Limits::DEFAULT).unwrap();
    assert!(used <= length);
    record
}

// Match the P1 §6.3a definition using the same structural framer for
// tags, maps and definite and indefinite arrays. The input is one root.
fn depth(input: &[u8]) -> usize {
    let mut low = 1;
    let mut high = 1024_usize;
    cbor::StructuralItem::parse(input, cbor::Limits { max_depth: high }).expect("valid root");
    while low < high {
        let mid = low + (high - low) / 2;
        match cbor::StructuralItem::parse(input, cbor::Limits { max_depth: mid }) {
            Ok(_) => high = mid,
            Err(error) if matches!(error.kind(), cbor::DecodeErrorKind::Depth { .. }) => {
                low = mid + 1;
            }
            Err(error) => panic!("invalid root: {error}"),
        }
    }
    low
}

fn wire_depth(mut bytes: &[u8]) -> usize {
    let mut result = 0;
    while !bytes.is_empty() {
        let (root, used) =
            cbor::structural_prefix(bytes, cbor::Limits { max_depth: 1024 }).unwrap();
        result = result.max(depth(root.encoded()));
        bytes = &bytes[used..];
    }
    result
}

fn payload_depth(record: &Value) -> usize {
    let envelope = array(record);
    let data = envelope[8].as_bytes().unwrap();
    match array(&envelope[7]) {
        [plain] if uint(plain) == 1 => depth(data),
        [compressed, codec, _] if uint(compressed) == 2 && uint(codec) == 1 => {
            let mut decoded = Vec::new();
            purrdf_zstd::decoding::FrameSequence::new(data, None)
                .and_then(|mut sequence| sequence.read_to_end(&mut decoded))
                .unwrap();
            depth(&decoded)
        }
        _ => panic!("unexpected payload storage"),
    }
}

#[derive(Clone, Copy)]
enum Location {
    Range,
    Offset,
    Length,
    Position,
}
fn finding(table: &Json, record: &Value, location: Location) -> Json {
    let [code, why, _, position, offset, length, count] = array(record) else {
        panic!("P2 finding")
    };
    let mut fields = Vec::new();
    for (name, number, include) in [
        ("position", position, true),
        (
            "offset",
            offset,
            matches!(location, Location::Range | Location::Offset),
        ),
        (
            "length",
            length,
            matches!(location, Location::Range | Location::Length),
        ),
        ("count", count, true),
    ] {
        if let Some(value) = optional(number).filter(|_| include) {
            fields.push((name, Json::from(value)));
        }
    }
    Json::array([
        label(table, "finding_code", uint(code)),
        optional(why).map_or(Json::Null, |code| label(table, "reason", code)),
        Json::object(fields),
    ])
}

pub(super) fn framing(table: &Json, name: &str, input: &[u8], file: &[Value]) -> Json {
    let findings = array(&file[2]);
    let location = match name {
        "locator-torn-end" => Location::Length,
        "ser-allocation" => Location::Offset,
        _ => Location::Range,
    };
    let mut fields = vec![(
        "file",
        Json::array(
            findings
                .iter()
                .map(|record| finding(table, record, location)),
        ),
    )];
    if name == "nesting-wire" && findings.is_empty() {
        fields.push(("greatest_depth", Json::from(wire_depth(input))));
    }
    if matches!(
        name,
        "nesting-wire" | "delimited-deep" | "ser-deep-list" | "torn-deep" | "undelimitable-deep"
    ) {
        fields.push(("end", label(table, "file_end", uint(&file[5]))));
    }
    Json::object(fields)
}

fn nested(table: &Json, name: &str, input: &[u8], file: &[Value]) -> Json {
    let binding = name == "bindings-leaf-deep";
    let segment = array(&array(&file[1])[usize::from(binding)]);
    let frames = array(&segment[16]);
    let frame = if binding {
        frames
            .iter()
            .map(array)
            .find(|f| optional(&f[3]) == Some(crate::v2::FrameType::Bindings as u64))
            .unwrap()
    } else {
        array(&frames[0])
    };
    let findings = array(&frame[10]);
    let payload = array(&frame[5]);
    let mut facts = vec![
        ("position", Json::from(uint(&frame[0]))),
        (
            "payload_state",
            label(table, "payload_state", uint(&payload[0])),
        ),
    ];
    let mut fields = Vec::new();
    if binding {
        facts.push(("segment", Json::from(uint(&segment[0]))));
    }
    let clean = !findings.iter().any(|v| optional(&array(v)[1]) == Some(100));
    if name == "nesting-payload" && uint(&payload[0]) == 1 {
        if optional(&frame[3]) == Some(crate::v2::FrameType::Blob as u64) {
            fields.push(("no_depth_finding", Json::from(clean)));
        } else {
            fields.push((
                "greatest_depth",
                Json::from(payload_depth(&item(input, frame))),
            ));
        }
    } else if let [tag, why] = array(&frame[8]) {
        assert_eq!(uint(tag), 3);
        facts.push(("opaque", label(table, "opaque_reason", uint(why))));
        let location =
            if binding || name == "nesting-precedence-shallow-unsupported-version-depth-refusal" {
                Location::Range
            } else {
                Location::Position
            };
        if let Some(first) = findings.first() {
            facts.push(("finding", finding(table, first, location)));
        }
        if name.ends_with("-typed-failure") {
            facts.push(("no_depth_finding", Json::from(clean)));
        }
        fields.push(("end", label(table, "file_end", uint(&file[5]))));
    }
    fields.push(("frame", Json::object(facts)));
    Json::object(fields)
}

fn boundary(input: &[u8], at: usize) -> Json {
    let mut start = 0;
    while start < at {
        let Ok((_, used)) =
            cbor::structural_prefix(&input[start..], cbor::Limits { max_depth: 1024 })
        else {
            break;
        };
        start += used;
    }
    let status = if start == at {
        "boundary_established"
    } else {
        "boundary_not_established"
    };
    Json::object([(
        "boundary_outcomes",
        Json::object([(at.to_string(), Json::from(status))]),
    )])
}

fn identifiers(mut input: &[u8]) -> (Vec<Vec<u8>>, Vec<u8>) {
    let mut ids = Vec::new();
    let mut head = None;
    while !input.is_empty() {
        let (record, used) = cbor::decode_prefix(input, cbor::Limits::DEFAULT).unwrap();
        let fields = array(&record);
        // A parity rewrite adds transparent frames. Only compare the
        // ordinary chain that names the segment head (P1 §§3.4, 5.2).
        if uint(&fields[0]) == 2 && !fields[3].as_bool().unwrap() {
            let id = fields[9].as_bytes().unwrap();
            head = Some(id.to_owned());
            ids.push(id.to_owned());
        }
        input = &input[used..];
    }
    (ids, head.unwrap())
}

fn resync_sizes(table: &Json, opener: &[Value], size: usize) -> Json {
    let mut fields = std::collections::BTreeMap::new();
    let mut fixed = size;
    let mut defects = 0;
    for mark in array(&opener[9]) {
        let row = array(mark);
        defects += usize::from(uint(&row[0]) == 2);
        let name = label(table, "reader_advisory_mark", uint(&row[0]));
        let length = cbor::encode(mark).len();
        fixed -= length;
        if let Some(previous) = fields.insert(text(&name).to_owned(), Json::from(length)) {
            assert_eq!(previous, Json::from(length));
        }
    }
    // P1, THE CAP AND THE COUNT. All 49 observed defects use
    // equal-width codes. The extra slot measures the cost of a separate
    // torn tail after 48 grouped findings.
    assert_eq!(defects, 49);
    assert!(size <= crate::v2::RESYNC_MAX_BYTES);
    fields.insert("torn_tail".to_owned(), fields["observed_defect"].clone());
    Json::object([
        ("size", Json::from(size)),
        ("fixed_part", Json::from(fixed)),
        ("sizes", Json::object(fields)),
    ])
}

fn resync(name: &str, input: &[u8], segment: &[Value]) -> Json {
    let record = item(input, segment);
    let opener = array(&record);
    assert_eq!(uint(&opener[0]), 5);
    let placed = array(&segment[3]);
    let marks = array(&opener[9]);
    let length = cbor::encode(&record).len();
    match name {
        "resync-offset-sizes" => Json::object([("length_expected", Json::from(length))]),
        "resync-minimal" => Json::object([(
            "identifier",
            Json::String(hex::encode(array(&segment[4])[1].as_bytes().unwrap())),
        )]),
        "resync-full" => Json::object([(
            "marks_applicable",
            Json::from(marks.len() - usize::try_from(uint(&placed[4])).unwrap()),
        )]),
        _ => {
            let mark = marks
                .iter()
                .map(array)
                .find(|m| uint(&m[0]) == 3)
                .expect("filler");
            let target = array(&mark[1]);
            let mut fields = vec![("filler", Json::from(uint(&target[2])))];
            if name == "resync-filler-one-call" {
                let at = uint(&segment[1]);
                assert_eq!(uint(&target[1]) + uint(&target[2]), at);
                assert_eq!(uint(&opener[7]), at);
                // This earlier registry supplies a landed prefix and no
                // write trace. Measure the tear through the append reader.
                // The registry 3 writer exercises call boundaries separately.
                let start = usize::try_from(uint(&target[1])).unwrap();
                let end = usize::try_from(at).unwrap();
                assert!(input[start..end].iter().all(|b| *b == 0));
                let keys = crate::v2::SignatureInputs::default();
                let read = crate::v2::read::read_for_append(
                    &input[..end],
                    start,
                    crate::v2::ReadLimits::default(),
                    &keys,
                    None,
                    None,
                )
                .unwrap();
                let filled = super::graph(&read).append_tail.filled.as_ref().unwrap();
                assert_eq!(filled.filler, end - start);
                fields.push(("landing_offset", Json::from(at)));
            }
            Json::object(fields)
        }
    }
}

pub(super) fn requested(job: &Json) -> bool {
    let id = text(&job["id"]);
    if id == "P3/bindings-leaf-deep.json#1" {
        return true;
    }
    if !id.starts_with("P1/") || super::admission::JOBS.contains(&id) {
        return false;
    }
    match super::array(&job["fields"]) {
        [only] if text(only) == "append_outcome" => true,
        [read, companion] => {
            text(read) == "read_result" && matches!(text(companion), "result" | "append_outcome")
        }
        [only] if text(only) == "result" => {
            id.starts_with("P1/boundary-hint-embedded.json#")
                || id == "P1/resync-writer-fits.json#0"
        }
        _ => false,
    }
}

fn append(table: &Json, case: &Json, bytes: &[u8]) -> Json {
    let failure = case.get("read").and_then(|read| read.get("read_failure"));
    let prefix = if let Some(range) = failure {
        assert_ne!(super::uint(&range["length"]), 0);
        &bytes[..usize::try_from(super::uint(&range["offset"])).unwrap()]
    } else {
        bytes
    };
    let code = crate::v2::AppendOutcome::inspect(prefix, failure.is_some()).unwrap() as u64;
    Json::object([
        ("outcome", label(table, "append_outcome", code)),
        ("code", Json::from(code)),
    ])
}

// P1 §2.1a calls for the item walk over the writer's original prefix.
// The read result on these inputs also includes any later recovery.
fn outcome(table: &Json, prefix: &[u8]) -> Json {
    let decision = crate::v2::AppendOutcome::inspect(prefix, false).unwrap();
    Json::object([("outcome", label(table, "append_outcome", decision as u64))])
}

fn continuation(frozen: &super::Frozen, case: &Json, input: &[u8]) -> Json {
    use crate::v2::FrameType;
    let (written, ends) = super::registry::with_read(case, input, |read| {
        let graph = super::graph(read);
        let boundaries: Vec<_> = graph
            .frame_wire
            .iter()
            .take(5)
            .map(|frame| frame.offset)
            .chain(std::iter::once(input.len()))
            .collect();
        let mut count = 0;
        for path in frozen.manifest.lines().filter_map(|line| {
            let (_, path) = line.split_once("  ").unwrap();
            path.starts_with("P1/continue-close.request-")
                .then_some(path)
        }) {
            let n = path
                .strip_prefix("P1/continue-close.request-")
                .unwrap()
                .strip_suffix(".bin")
                .unwrap()
                .parse::<usize>()
                .unwrap();
            assert_eq!(frozen.bytes(path), input[..boundaries[n]]);
            count += 1;
        }
        assert_eq!(count, boundaries.len());
        let frame = graph
            .frame_wire
            .iter()
            .find(|frame| frame.frame_type == Some(FrameType::Chunk as u64))
            .unwrap();
        let (chunk, _) =
            cbor::decode_prefix(&input[frame.offset..], cbor::Limits::DEFAULT).unwrap();
        assert_eq!(uint(&array(&array(&chunk)[7])[0]), 1);
        let result = crate::v2::writer::continued(&graph.rdf, array(&chunk)[8].as_bytes().unwrap());
        assert_eq!(result.1.len(), count);
        result
    })
    .unwrap();
    super::registry::with_read(case, &written, |read| {
        let graph = super::graph(read);
        graph.require_current_registry().unwrap();
        assert!(graph.frame_failures.is_empty() && graph.invalid_commits.is_empty());
        assert_eq!(graph.index_storage_findings.len(), 0);
        assert_eq!(graph.index_checks.len(), 1);
        assert!(graph.index_checks[0].prefix.is_ok());
        let check = graph.read_labelling().unwrap().segments[0]
            .closing_index
            .unwrap();
        assert!(check.statistics_match && check.content_digest_matches);
        let offsets: Vec<_> = graph
            .frame_wire
            .iter()
            .take(5)
            .map(|frame| frame.offset)
            .collect();
        assert_eq!(offsets, ends[..ends.len() - 1]);
    })
    .unwrap();
    Json::object([
        ("requests", Json::from(ends.len())),
        ("steps", Json::from(ends.len() - 1)),
    ])
}

pub(super) fn observe(
    frozen: &super::Frozen,
    table: &Json,
    job: &Json,
    case: &Json,
    bytes: &[u8],
) -> Vec<(&'static str, Json)> {
    let id = text(&job["id"]);
    let (name, index) = id.split_once('/').unwrap().1.split_once(".json#").unwrap();
    let mut fields = Vec::new();
    let report = (text(&super::array(&job["fields"])[0]) == "read_result").then(|| {
        let report =
            super::registry::report(case, bytes).unwrap_or_else(|stop| panic!("{id}: {stop:?}"));
        fields.push(("read_result", Json::String(hex::encode(&report))));
        report
    });
    if super::array(&job["fields"])
        .iter()
        .any(|key| text(key) == "append_outcome")
    {
        fields.push(("append_outcome", append(table, case, bytes)));
        return fields;
    }
    let value = match name {
        // The operation notes supply the offsets inside each item.
        "boundary-hint-embedded" => boundary(
            bytes,
            match index {
                "0" => 1,
                "1" => 13,
                _ => panic!("unknown boundary request {id}"),
            },
        ),
        "continue-close" => continuation(frozen, case, bytes),
        "resync-writer-fits" => {
            let opener = crate::v2::Item::first(bytes).unwrap().unwrap();
            crate::v2::Header::decode_resync(opener).unwrap();
            let record = cbor::decode_deterministic(bytes, cbor::Limits::DEFAULT).unwrap();
            let opener = array(&record);
            assert_eq!(uint(&opener[0]), 5);
            resync_sizes(table, opener, bytes.len())
        }
        "append-check-recovery-resumed" => outcome(table, bytes),
        _ => companion(frozen, table, name, bytes, &report.expect("P1 whole read")),
    };
    fields.push(("result", value));
    fields
}

fn companion(frozen: &super::Frozen, table: &Json, name: &str, input: &[u8], wire: &[u8]) -> Json {
    let report = cbor::decode_deterministic(wire, cbor::Limits::DEFAULT).unwrap();
    let file = array(&array(&report)[6]);
    let segments = array(&file[1]);
    let resync_opener = || {
        segments
            .iter()
            .map(array)
            .find(|s| uint(&array(&s[3])[0]) == 2)
            .expect("resync opener")
    };
    match name {
        "equal-heads-different-bytes" => {
            let (ids, head) = identifiers(input);
            let reference = frozen.bytes("P1/equal-heads-different-bytes.a.bin");
            Json::object([
                ("head", Json::String(hex::encode(&head))),
                (
                    "frame_identifiers_equal_to_a",
                    Json::from(ids == identifiers(&reference).0),
                ),
            ])
        }
        "append-segment-lineage" => {
            let record = item(input, array(segments.last().expect("segment")));
            let lineage = array(&array(&array(&record)[6])[1]);
            Json::object([
                (
                    "lineage_previous_head",
                    Json::String(hex::encode(lineage[0].as_bytes().unwrap())),
                ),
                ("lineage_ordinal", Json::from(uint(&lineage[1]))),
            ])
        }
        "resync-filler-first-item-torn" => {
            let before = usize::try_from(uint(&resync_opener()[1])).unwrap();
            outcome(table, &input[..before])
        }
        _ if name.starts_with("append-") || name.starts_with("resync-") => {
            resync(name, input, resync_opener())
        }
        "bindings-leaf-deep" => nested(table, name, input, file),
        _ if name.starts_with("nesting-") && name != "nesting-wire" => {
            nested(table, name, input, file)
        }
        _ => framing(table, name, input, file),
    }
}
