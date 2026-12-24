// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The registry three frame types the reader recognises (P1 section 3.1,
//! P2 section 9b, P7 `R11` and P12-4): `state_page`,
//! `executable`, `string_index` and `source_index`.
//!
//! A reader that declares registry three reads a valid file of that
//! registry without an unsupported-registry finding or a damaged frame, and
//! refuses the values the registry does not assign. Each refusal is paired
//! with the neighbouring valid value that must still read. The cases are
//! general semantics and run natively.

use purrdf_gts::v2::forward::{Event, FrameFold, Stream};
use purrdf_gts::v2::{
    FrameRecordFinding, Header, Item, LinkState, MalformedReason, PayloadRefusal, RdfGraph,
    ReadCapacity, ReadFailure, ReadGraph, UnknownFrameType, read,
};
use purrdf_lex::cbor::{self, Value, head};

const HEADER: [u8; 11] = [0x87, 1, 2, 3, 1, 0x81, 1, 0x81, 1, 0x81, 1];

const SUMMARY: u64 = 22;
const STATE_PAGE: u64 = 23;
const EXECUTABLE: u64 = 24;
const STRING_INDEX: u64 = 25;
const SOURCE_INDEX: u64 = 26;

/// A frame with its optional predecessors.
struct Frame {
    code: u64,
    critical: bool,
    transparent: bool,
    content: Value,
    payload: Vec<u8>,
    storage: Vec<u8>,
    signatures: Vec<u8>,
    /// The payload digest names other bytes than the payload.
    wrong_digest: bool,
    /// Frames that precede this one, which the frame may cover.
    lead: Vec<Self>,
}

impl Frame {
    fn new(code: u64, content: Value, payload: Vec<u8>) -> Self {
        Self {
            code,
            critical: false,
            transparent: code == STATE_PAGE,
            content,
            payload,
            storage: vec![0x81, 1],
            signatures: vec![0x80],
            wrong_digest: false,
            lead: Vec::new(),
        }
    }

    /// The bytes of this frame linked to `predecessor`, and its identifier.
    fn bytes(&self, predecessor: &[u8; 32]) -> (Vec<u8>, [u8; 32]) {
        let mut bytes = vec![0x8b, 2];
        head::write_head(&mut bytes, head::UNSIGNED, self.code).unwrap();
        bytes.extend([
            0xf4 + u8::from(self.critical),
            0xf4 + u8::from(self.transparent),
        ]);
        bytes.extend(cbor::encode(&self.content));
        head::write_head(&mut bytes, head::UNSIGNED, self.payload.len() as u64).unwrap();
        let mut covered = self.payload.clone();
        if self.wrong_digest {
            covered.push(0);
        }
        head::write_bytes(
            &mut bytes,
            &purrdf_hash::blake3::derive_key("gts2 payload", &covered),
        )
        .unwrap();
        let identity_end = bytes.len();
        bytes.extend_from_slice(&self.storage);
        head::write_bytes(&mut bytes, &self.payload).unwrap();
        head::write_bytes(&mut bytes, &[0; 32]).unwrap();
        bytes.extend_from_slice(&self.signatures);
        // The identity is hashed as P1 section 5.1 states it, so that a frame
        // whose content no registry types still carries its identifier.
        let mut hasher = purrdf_hash::blake3::Hasher::new_derive_key("gts2 frame");
        hasher.update(&[0x87, 0x58, 0x20]);
        hasher.update(predecessor);
        hasher.update(&bytes[2..identity_end]);
        let computed = *hasher.finalize().as_bytes();
        let end = bytes.len() - self.signatures.len();
        bytes[end - 32..end].copy_from_slice(&computed);
        (bytes, computed)
    }

    /// The file contains the opener, the leading frames and this frame, each linked
    /// to the one before.
    fn file(&self, registry: u8) -> Vec<u8> {
        assert!(matches!(registry, 3 | 4), "current or unknown future input");
        let mut file = HEADER.to_vec();
        file[3] = registry;
        let mut previous = Header::decode(Item::first(&file).unwrap().unwrap())
            .unwrap()
            .identifier()
            .unwrap();
        for frame in self.lead.iter().chain(core::iter::once(self)) {
            let (bytes, identifier) = frame.bytes(&previous);
            file.extend(bytes);
            previous = identifier;
        }
        file
    }
}

/// What a whole read says about the one frame of a file.
#[derive(Debug, PartialEq, Eq)]
struct Verdict {
    envelope: Option<MalformedReason>,
    content: Option<MalformedReason>,
    clean_segment: bool,
}

const CLEAN: Verdict = Verdict {
    envelope: None,
    content: None,
    clean_segment: true,
};

/// The link state and the frame of unknown type a whole read reports for the
/// one frame of a file, with the fold it gives.
#[derive(Debug, PartialEq, Eq)]
struct Standing {
    link: LinkState,
    unknown: Option<UnknownFrameType>,
    opaque: bool,
}

fn standing(file: &[u8]) -> Standing {
    let ReadGraph::Second(graph) = read(file, ReadCapacity::default()).unwrap() else {
        panic!("a generation 2 file")
    };
    let wire = graph.frame_wire.iter().next_back().unwrap();
    let unknown = graph
        .frame_envelope_findings(wire.segment, wire.position)
        .unwrap()
        .chain(
            graph
                .frame_content_findings(wire.segment, wire.position)
                .unwrap(),
        )
        .find_map(|finding| match finding {
            FrameRecordFinding::UnknownType(kind) => Some(kind),
            _ => None,
        });
    Standing {
        link: wire.link,
        unknown,
        opaque: matches!(wire.fold, FrameFold::Opaque(_)),
    }
}

fn judge(file: &[u8]) -> Verdict {
    let ReadGraph::Second(graph) = read(file, ReadCapacity::default()).unwrap() else {
        panic!("a generation 2 file")
    };
    let wire = graph.frame_wire.iter().next_back().unwrap();
    let (segment, position) = (wire.segment, wire.position);
    let malformed = |findings: Vec<FrameRecordFinding>| {
        findings.into_iter().find_map(|finding| match finding {
            FrameRecordFinding::Malformed(reason) => Some(reason),
            _ => None,
        })
    };
    Verdict {
        envelope: malformed(
            graph
                .frame_envelope_findings(segment, position)
                .unwrap()
                .collect(),
        ),
        content: malformed(
            graph
                .frame_content_findings(segment, position)
                .unwrap()
                .collect(),
        ),
        clean_segment: clean(&graph),
    }
}

/// Whether the last fixture frame passes the framing test (P1 section 6.7).
fn passes_framing(file: &[u8]) -> bool {
    let opener = Item::first(file).unwrap().unwrap();
    let header = Header::decode(opener).unwrap();
    let registry = header.registry_version();
    let mut predecessor = header.identifier().unwrap();
    let mut frames = &file[opener.bytes().len()..];
    loop {
        let item = Item::first(frames).unwrap().unwrap();
        frames = &frames[item.bytes().len()..];
        if frames.is_empty() {
            return item
                .passes_framing_test(Some((registry, &predecessor)), None)
                .unwrap();
        }
        predecessor = item
            .frame()
            .unwrap()
            .unwrap()
            .check_link(&predecessor, None, registry)
            .effective_identifier
            .unwrap();
    }
}

fn clean(graph: &RdfGraph<'_>) -> bool {
    graph.unsupported_registries.is_empty()
        && graph.frame_failures.is_empty()
        && graph.opaque_items.is_empty()
}

/// The fold state a forward read gives the one frame of a file.
fn forward_fold(file: &[u8]) -> FrameFold {
    forward_fold_chunked(file, file.len()).0
}

fn forward_fold_chunked(file: &[u8], chunk: usize) -> (FrameFold, Option<UnknownFrameType>) {
    let mut stream = Stream::new(ReadCapacity::default());
    let mut folds = Vec::new();
    let mut unknown = None;
    for bytes in file.chunks(chunk) {
        stream
            .feed(bytes, |event| {
                if let Event::Fold(frame) = event {
                    folds.push(frame.state);
                } else if let Event::UnknownContent { kind, .. } = event {
                    unknown = Some(kind);
                }
            })
            .unwrap();
    }
    (*folds.last().expect("the frame folds"), unknown)
}

/// P1 §6.3a keeps an earlier malformed tag. A future tag is only
/// judged after payload verification (P2-62), so depth can still refuse it.
#[test]
fn a_later_tag_does_not_hide_a_payload_depth_refusal() {
    use purrdf_gts::v2::forward::OpaqueReason;
    for (registry, tag, depth, reason) in [
        (3, 3, 1025, OpaqueReason::Malformed),
        (4, 0, 1025, OpaqueReason::Malformed),
        (4, 3, 1024, OpaqueReason::UnsupportedCritical),
        (4, 3, 1025, OpaqueReason::ExceedsCapacity),
    ] {
        // The run length follows the graph at depth four.
        let mut rows = vec![0x84, 0x81, 0x82, 0x81, tag];
        rows.extend(std::iter::repeat_n(0x81, depth - 4));
        rows.extend([0, 0x80, 0x80, 0x80]);
        // Suppression of a reifier binding has two term leaves and
        // a graph option. Its second option field stands at depth five.
        let mut suppress = vec![0x81, 0x82, 6, 0x83, 0x82, 1, 0, 0x82, 1, 1, 0x82, tag];
        suppress.extend(std::iter::repeat_n(0x81, depth - 5));
        suppress.push(0);
        // A recipe can meet a later media type option in its content
        // record before reaching the payload's first entry.
        let media = Value::Array(vec![Value::from(u64::from(tag))]);
        let recipe = Value::Array(vec![digest(), Value::from(2), media, Value::from(2)]);
        let mut entries = vec![0x81; depth - 1];
        entries.push(0);
        // Pack member kinds precede their declarations at depth four.
        let mut pack = vec![0x82, 0x81, 0x83, if tag == 0 { 0 } else { 5 }];
        pack.extend(std::iter::repeat_n(0x81, depth - 4));
        pack.extend([0, 0, 0x40]);
        for mut frame in [
            Frame::new(2, Value::Array(vec![Value::from(1), Value::from(1)]), rows),
            Frame::new(7, Value::Array(vec![Value::from(1)]), suppress),
            Frame::new(10, recipe, entries),
            Frame::new(13, Value::Array(vec![Value::from(1), Value::from(1)]), pack),
        ] {
            frame.critical = true;
            let file = frame.file(registry);
            let ReadGraph::Second(graph) = read(&file, ReadCapacity::default()).unwrap() else {
                panic!("a generation 2 file")
            };
            assert_eq!(graph.require_current_registry().is_ok(), registry == 3);
            let expected = FrameFold::Opaque(reason);
            assert_eq!(
                graph.frame_wire.first().unwrap().fold,
                expected,
                "frame type {}, registry {registry}, tag {tag}, depth {depth}",
                frame.code
            );
            let subject = (reason == OpaqueReason::UnsupportedCritical)
                .then_some(UnknownFrameType::Critical(frame.code));
            for chunk in [1, file.len()] {
                assert_eq!(
                    forward_fold_chunked(&file, chunk),
                    (expected, subject),
                    "type {}, registry {registry}, depth {depth}",
                    frame.code
                );
            }
        }
    }
}

/// Noncritical later values in content headers cannot stop a depth
/// refusal. State pages hold binary bytes with no CBOR depth.
#[test]
fn only_cbor_payloads_are_refused_when_the_header_uses_a_future_value() {
    use purrdf_gts::v2::forward::OpaqueReason;
    for (depth, expected) in [
        (1024, OpaqueReason::UnknownFrameType),
        (1025, OpaqueReason::ExceedsCapacity),
    ] {
        let mut bytes = vec![0x81; depth - 1];
        bytes.push(0);
        for mut frame in [
            string_index(2, 1),
            source_index(7, 1, 1),
            Descriptor::valid().frame(2),
            page(3, 0, 0, depth as u64, depth),
        ] {
            frame.payload.clone_from(&bytes);
            let file = frame.file(4);
            let ReadGraph::Second(graph) = read(&file, ReadCapacity::default()).unwrap() else {
                panic!("a generation 2 file")
            };
            let reason = if frame.code == STATE_PAGE {
                OpaqueReason::UnknownFrameType
            } else {
                expected
            };
            let fold = FrameFold::Opaque(reason);
            assert_eq!(
                graph.frame_wire.iter().next_back().unwrap().fold,
                fold,
                "type {} depth {depth}",
                frame.code
            );
            assert_eq!(forward_fold_chunked(&file, 1).0, fold);
        }
    }
}

/// P5-23a checks the interval and decoded size before a later summary
/// kind. Only a valid interval and size leave the depth refusal in place.
#[test]
fn summary_header_and_size_errors_precede_a_deep_future_entry() {
    use purrdf_gts::v2::forward::OpaqueReason;
    for (count, size, reason) in [
        (0, 1027, OpaqueReason::Malformed),
        (2, 1027, OpaqueReason::Malformed),
        (1, 65_537, OpaqueReason::Malformed),
        (1, 65_536, OpaqueReason::ExceedsCapacity),
    ] {
        let mut frame = summary();
        frame.lead.push(string_index(1, 1));
        frame.content = Value::Array(vec![Value::from(0), Value::from(count)]);
        frame.payload = vec![0x81, 0x83, 3, 1];
        frame.payload.resize(size - 1, 0x81);
        frame.payload.push(0);
        let file = frame.file(4);
        let ReadGraph::Second(graph) = read(&file, ReadCapacity::default()).unwrap() else {
            panic!("a generation 2 file")
        };
        let fold = FrameFold::Opaque(reason);
        assert_eq!(graph.frame_wire.iter().next_back().unwrap().fold, fold);
        assert_eq!(forward_fold_chunked(&file, 7).0, fold);
        drop(graph);
        if count == 2 {
            // A healing witness must not make the summary itself part of
            // the earlier interval against which coverage is checked.
            let mut file = file;
            let end = file.len() - 1;
            let head = file[end - 32..end].try_into().unwrap();
            file[end - 1] ^= 1;
            file.extend(string_index(1, 1).bytes(&head).0);
            let ReadGraph::Second(graph) = read(&file, ReadCapacity::default()).unwrap() else {
                panic!("generation 2")
            };
            assert_eq!(graph.frame_wire[1].link, LinkState::Healed);
            assert_eq!(graph.frame_wire[1].fold, fold);
            let mut stream = Stream::new(ReadCapacity::default());
            let mut observed = None;
            for part in file.chunks(1) {
                stream
                    .feed(part, |event| {
                        if let Event::Fold(event) = event
                            && event.position == 2
                        {
                            observed = Some(event.state);
                        }
                    })
                    .unwrap();
            }
            assert_eq!(observed, Some(fold));
        }
    }
}

/// P3-74 allows an earlier order or base violation to precede a depth refusal
/// only on a frame whose link admits the content record.
#[test]
fn only_linked_terms_judge_base_and_order_before_a_deep_future_block() {
    use purrdf_gts::v2::forward::{FrameFoldChange, PayloadVerdict, ResultCursor};
    use purrdf_gts::v2::{PayloadOutcome, PayloadUnchecked};
    let header = |base: u64, order: u64| {
        Value::Array(vec![
            Value::from(base),
            Value::Array(vec![Value::Array(vec![Value::from(1), Value::from(1)])]),
            Value::from(order),
            Value::from(1),
        ])
    };
    for (lead, base, order, prior) in [
        (false, 0, 0, Some(MalformedReason::UnregisteredValue)),
        (false, 1, 1, Some(MalformedReason::InconsistentCounts)),
        (false, 0, 1, None),
        (true, 1, 1, None),
    ] {
        let mut bytes = vec![0x82, 0x81, 0x82, 8];
        bytes.extend(std::iter::repeat_n(0x81, 1025 - 4));
        bytes.extend([0, 0x80]);
        let mut frame = Frame::new(1, header(base, order), bytes);
        frame.critical = true;
        if lead {
            // A failed block still reserves the declared ID.
            let mut preceding = Frame::new(1, header(0, 1), vec![0x80]);
            preceding.critical = true;
            frame.lead.push(preceding);
            frame.signatures = signed_by(2);
        }
        for broken in [false, true] {
            let mut file = frame.file(4);
            if broken {
                let last_identifier_byte = file.len() - frame.signatures.len() - 1;
                file[last_identifier_byte] ^= 1;
            } else if lead {
                // A signed witness heals the ID before judging its own term base.
                let prior_end = HEADER.len() + frame.lead[0].bytes(&[0; 32]).0.len();
                file[prior_end - 2] ^= 1;
            }
            let ReadGraph::Second(graph) = read(&file, ReadCapacity::default()).unwrap() else {
                panic!("a generation 2 file")
            };
            let wire = graph.frame_wire.iter().next_back().unwrap();
            if lead && !broken {
                assert_eq!(graph.frame_wire[0].link, LinkState::Healed);
            }
            let refused = broken || prior.is_none();
            assert_eq!(judge(&file).content, if broken { None } else { prior });
            let expected = if refused {
                PayloadOutcome::Unchecked(PayloadUnchecked::ExceedsCapacity)
            } else {
                PayloadOutcome::Verified
            };
            assert_eq!(wire.link == LinkState::Broken, broken);
            assert_eq!(wire.payload, expected);
            let mut stream = Stream::new(ReadCapacity::default());
            let mut verdict = None;
            for byte in file.chunks(1) {
                stream
                    .feed(byte, |event| {
                        if let Event::Fold(fold) = event {
                            verdict = Some(fold.checks.payload);
                        }
                    })
                    .unwrap();
            }
            stream
                .result_delta(true, &mut ResultCursor::default(), |change| {
                    if let FrameFoldChange::Set(fold) = change {
                        verdict = Some(fold.checks.payload);
                    }
                })
                .unwrap();
            let expected = if refused {
                PayloadVerdict::Unchecked(PayloadRefusal::NestingDepth)
            } else {
                PayloadVerdict::Verified
            };
            assert_eq!(verdict, Some(expected));
        }
    }
}

fn digest() -> Value {
    Value::Bytes(vec![7; 32])
}

/// A P4 pin: a blake3 qualified name and a byte length.
fn pin() -> Value {
    pin_of(1)
}

fn pin_of(algorithm: u64) -> Value {
    Value::Array(vec![
        Value::Array(vec![Value::from(algorithm), digest()]),
        Value::from(5),
    ])
}

fn page(revision: u64, bank: u64, coordinate: u64, slot: u64, payload: usize) -> Frame {
    Frame::new(
        STATE_PAGE,
        Value::Array(vec![
            Value::from(revision),
            digest(),
            pin(),
            Value::from(bank),
            Value::from(coordinate),
            Value::from(slot),
        ]),
        vec![0; payload],
    )
}

fn valid_page() -> Frame {
    page(2, 0, 0, 9, 9)
}

fn string_index(scheme: u64, law: u64) -> Frame {
    Frame::new(
        STRING_INDEX,
        Value::Array(vec![
            Value::from(0),
            Value::Array(vec![Value::from(1)]),
            Value::Array(vec![Value::from(1), digest()]),
            Value::from(4),
            Value::from(scheme),
            Value::from(law),
        ]),
        string_filter(),
    )
}

/// The smallest filter payload: segment length 4, one segment.
fn string_filter() -> Vec<u8> {
    let mut payload = vec![0x84, 0, 4, 1];
    head::write_bytes(&mut payload, &[0; 24]).unwrap();
    payload
}

/// A source index over the frame before it.
fn source_index(family: u64, revision: u64, law: u64) -> Frame {
    let mut frame = Frame::new(
        SOURCE_INDEX,
        Value::Array(vec![
            Value::from(family),
            Value::from(revision),
            Value::from(law),
            Value::from(0),
            Value::from(1),
        ]),
        vec![0x80],
    );
    frame.lead.push(string_index(1, 1));
    frame
}

fn summary() -> Frame {
    Frame::new(
        SUMMARY,
        Value::Array(vec![Value::from(0), Value::from(1)]),
        vec![0x80],
    )
}

fn parameter(label: &str, kind: &str, width: u64) -> Value {
    Value::Array(vec![
        Value::from(label),
        Value::from(kind),
        Value::from("one"),
        Value::from(width),
    ])
}

fn grant(id: u64, first: u64, count: u64) -> Value {
    Value::Array(vec![
        Value::from(id),
        Value::from(first),
        Value::from(count),
    ])
}

struct Descriptor {
    abi: u64,
    inputs: Vec<Value>,
    imports: Vec<&'static str>,
    reads: Vec<Value>,
}

impl Descriptor {
    fn valid() -> Self {
        Self {
            abi: 1,
            inputs: vec![parameter("a", "uint", 4), parameter("b", "bytes", 16)],
            imports: vec!["input", "output"],
            reads: vec![grant(1, 0, 4), grant(1, 4, 4), grant(2, 0, 1)],
        }
    }

    fn frame(&self, revision: u64) -> Frame {
        self.frame_with(revision, 1)
    }

    /// The descriptor with `algorithm` in its first executable pin.
    fn frame_with(&self, revision: u64, algorithm: u64) -> Frame {
        let record = Value::Array(vec![
            Value::from("https://example.org/operation"),
            Value::Array(vec![Value::from("https://example.org/code"), pin()]),
            Value::from("entry"),
            Value::from("wasm-core-1"),
            Value::from(self.abi),
            Value::Array(vec![Value::from("https://example.org/definition"), pin()]),
            pin_of(algorithm),
            pin(),
            Value::Array(self.inputs.clone()),
            Value::Array(vec![parameter("out", "object", 32)]),
            Value::Array(
                self.imports
                    .iter()
                    .map(|label| Value::from(*label))
                    .collect(),
            ),
            Value::Array(self.reads.clone()),
            Value::Array(vec![]),
            Value::Array(vec![Value::from("effect")]),
            Value::Array(vec![
                Value::from(1),
                Value::from(2),
                Value::from(3),
                Value::from(4),
                Value::from(5),
            ]),
        ]);
        Frame::new(
            EXECUTABLE,
            Value::Array(vec![Value::from(revision)]),
            cbor::encode(&record),
        )
    }
}

/// Protects P1 section 3.1 and P2 section 9b: a registry three file holding
/// each frame type the registry assigns after the closing indexes reads
/// with no unsupported-registry finding and no damaged frame, and every one
/// is `not_content`.
#[test]
fn a_registry_three_file_reads_each_assigned_frame_type_clean() {
    for (name, frame) in [
        ("state_page", valid_page()),
        ("executable", Descriptor::valid().frame(1)),
        ("string_index", string_index(1, 2)),
        ("source_index", source_index(6, 1, 1)),
    ] {
        let file = frame.file(3);
        assert_eq!(judge(&file), CLEAN, "{name}");
        assert_eq!(forward_fold(&file), FrameFold::NotContent, "{name}");
    }
}

/// Protects P2 section 7 and P1 section 5.1: a registry three reader refuses
/// an enumeration value the registry does not assign as a value violation,
/// which leaves the frame linked, and a segment of a later registry makes
/// the frame a frame of unknown type (P2-62).
#[test]
fn enumeration_values_above_the_registry_are_refused_only_at_registry_three() {
    for (name, code, valid, invalid) in [
        (
            "source family",
            SOURCE_INDEX,
            source_index(6, 1, 2),
            source_index(7, 1, 2),
        ),
        (
            "source revision",
            SOURCE_INDEX,
            source_index(1, 1, 1),
            source_index(1, 2, 1),
        ),
        (
            "source law",
            SOURCE_INDEX,
            source_index(1, 1, 2),
            source_index(1, 1, 3),
        ),
        (
            "string scheme",
            STRING_INDEX,
            string_index(1, 1),
            string_index(2, 1),
        ),
        (
            "string law",
            STRING_INDEX,
            string_index(1, 2),
            string_index(1, 3),
        ),
    ] {
        assert_eq!(judge(&valid.file(3)), CLEAN, "{name}: neighbour");
        // P7 R11 judges the value of a content record: a finding of the
        // frame's content step, not of its envelope.
        let refused = judge(&invalid.file(3));
        assert_eq!(refused.envelope, None, "{name}");
        assert_eq!(
            refused.content,
            Some(MalformedReason::UnregisteredValue),
            "{name}"
        );
        assert!(
            passes_framing(&invalid.file(3)),
            "{name}: the framing test excludes the rules of the frame type"
        );
        assert_eq!(
            standing(&invalid.file(3)).link,
            LinkState::Linked,
            "{name}: a value violation leaves the frame linked"
        );
        assert_eq!(
            standing(&invalid.file(4)),
            Standing {
                link: LinkState::Linked,
                unknown: Some(UnknownFrameType::Noncritical(code)),
                opaque: true,
            },
            "{name}: a later registry"
        );
        assert_eq!(
            standing(&valid.file(4)).unknown,
            None,
            "{name}: a later registry, assigned value"
        );
    }
}

/// P2-57 rejects a frame type above the last assignment in registry 3.
#[test]
fn frame_type_codes_follow_the_declared_registry() {
    let mut frame = string_index(1, 2);
    assert_eq!(judge(&frame.file(3)), CLEAN);
    frame.code = 27;
    assert_eq!(
        judge(&frame.file(3)).envelope,
        Some(MalformedReason::UnregisteredValue)
    );
}

/// Protects P1 section 3.1: the flags of the registry three types. A
/// working-state page is transparent and the rest are not; a flag that
/// differs from the registry column is a forbidden combination.
#[test]
fn registry_three_frame_flags_equal_the_registry_columns() {
    let mut page = valid_page();
    page.transparent = false;
    assert_eq!(
        judge(&page.file(3)).envelope,
        Some(MalformedReason::ForbiddenCombination)
    );
    let mut index = source_index(1, 1, 1);
    index.transparent = true;
    assert_eq!(
        judge(&index.file(3)).envelope,
        Some(MalformedReason::ForbiddenCombination)
    );
}

/// Protects P1 section 3.1: types 23 to 26 store their payload plainly and a
/// page carries no signature; a summary may store compressed.
#[test]
fn plain_storage_and_the_empty_signature_list_are_required_where_stated() {
    let mut compressed = vec![0x83, 2, 1];
    head::write_bytes(&mut compressed, &[0; 16]).unwrap();
    for (name, mut frame) in [
        ("state_page", valid_page()),
        ("string_index", string_index(1, 1)),
        ("source_index", source_index(1, 1, 1)),
        ("executable", Descriptor::valid().frame(1)),
    ] {
        frame.storage.clone_from(&compressed);
        assert_eq!(
            judge(&frame.file(3)).envelope,
            Some(MalformedReason::ForbiddenCombination),
            "{name}"
        );
    }
    let mut signed = valid_page();
    let mut list = vec![0x81, 0x83, 2];
    head::write_bytes(&mut list, &[7; 32]).unwrap();
    head::write_bytes(&mut list, &[9; 64]).unwrap();
    signed.signatures = list.clone();
    assert_eq!(
        judge(&signed.file(3)).envelope,
        Some(MalformedReason::ForbiddenCombination)
    );
    let mut index = string_index(1, 1);
    index.signatures = list;
    assert_eq!(
        judge(&index.file(3)).envelope,
        None,
        "an index can be signed"
    );
}

/// Protects P12-4: the content record of a `state_page` at `R11`, its bounds
/// and the equality of the slot length with the decoded length.
#[test]
fn a_state_page_content_is_judged_by_its_bounds_and_decoded_length() {
    let content = |frame: Frame| judge(&frame.file(3)).content;
    assert_eq!(
        content(page(1, 1, 4096, 65872, 65872)),
        None,
        "the largest slot"
    );
    assert_eq!(content(page(2, 0, 0, 9, 9)), None, "the smallest slot");
    for (name, frame, reason) in [
        (
            "revision 0",
            page(0, 0, 0, 9, 9),
            MalformedReason::OutOfRange,
        ),
        (
            "revision 3",
            page(3, 0, 0, 9, 9),
            MalformedReason::OutOfRange,
        ),
        ("bank 2", page(2, 2, 0, 9, 9), MalformedReason::OutOfRange),
        (
            "coordinate 4097",
            page(2, 0, 4097, 9, 9),
            MalformedReason::OutOfRange,
        ),
        ("slot 8", page(2, 0, 0, 8, 8), MalformedReason::OutOfRange),
        (
            "slot 65873",
            page(2, 0, 0, 65873, 65873),
            MalformedReason::OutOfRange,
        ),
        (
            "unequal",
            page(2, 0, 0, 10, 9),
            MalformedReason::InconsistentCounts,
        ),
    ] {
        assert_eq!(content(frame), Some(reason), "{name}");
    }
    assert_eq!(
        standing(&page(3, 0, 0, 9, 9).file(4)),
        Standing {
            link: LinkState::Linked,
            unknown: Some(UnknownFrameType::Noncritical(STATE_PAGE)),
            opaque: true,
        },
        "a later registry's revision makes the frame a frame of unknown type"
    );
    assert_eq!(
        standing(&valid_page().file(4)).unknown,
        None,
        "the neighbouring assigned revision"
    );
}

/// Protects P12-4 and P12-9: a malformed page is opaque in a forward read
/// and a valid one is not.
#[test]
fn a_forward_read_makes_a_malformed_working_state_frame_opaque() {
    use purrdf_gts::v2::forward::OpaqueReason;
    assert_eq!(
        forward_fold(&page(2, 2, 0, 9, 9).file(3)),
        FrameFold::Opaque(OpaqueReason::Malformed)
    );
    assert_eq!(
        forward_fold(&page(2, 1, 0, 9, 9).file(3)),
        FrameFold::NotContent
    );
    let mut descriptor = Descriptor::valid();
    descriptor.abi = 0;
    assert_eq!(
        forward_fold(&descriptor.frame(1).file(3)),
        FrameFold::Opaque(OpaqueReason::Malformed)
    );
}

/// Protects P12-4 and P12-9: the local checks of an `executable` descriptor.
/// Each refusal is paired with its valid neighbour.
#[test]
fn an_executable_descriptor_is_judged_by_its_local_rules() {
    let content =
        |descriptor: &Descriptor, revision| judge(&descriptor.frame(revision).file(3)).content;
    assert_eq!(content(&Descriptor::valid(), 1), None);
    assert_eq!(
        content(&Descriptor::valid(), 2),
        Some(MalformedReason::OutOfRange),
        "revision 2"
    );
    assert_eq!(
        content(&Descriptor::valid(), 0),
        Some(MalformedReason::OutOfRange)
    );
    let later = standing(&Descriptor::valid().frame(2).file(4));
    assert!(later.opaque, "a later revision is a frame of unknown type");
    assert!(
        matches!(later.unknown, Some(UnknownFrameType::Noncritical(code) | UnknownFrameType::Critical(code)) if code == EXECUTABLE)
    );
    assert_eq!(
        standing(&Descriptor::valid().frame(1).file(4)).unknown,
        None
    );

    let mut abi = Descriptor::valid();
    abi.abi = 0;
    assert_eq!(content(&abi, 1), Some(MalformedReason::OutOfRange), "ABI 0");

    let mut repeated = Descriptor::valid();
    repeated.inputs = vec![parameter("a", "uint", 4), parameter("a", "uint", 8)];
    assert_eq!(
        content(&repeated, 1),
        Some(MalformedReason::UnorderedOrRepeated),
        "repeated parameter label"
    );

    for (kind, width, reason) in [
        ("enum", 4, Some(MalformedReason::ForbiddenCombination)),
        ("uint", 3, Some(MalformedReason::OutOfRange)),
        ("object", 31, Some(MalformedReason::OutOfRange)),
        ("bytes", 0, Some(MalformedReason::OutOfRange)),
        ("bytes", 65536, None),
        ("object", 32, None),
        ("int", 8, None),
    ] {
        let mut typed = Descriptor::valid();
        typed.inputs = vec![parameter("a", kind, width)];
        assert_eq!(content(&typed, 1), reason, "{kind} of {width} bytes");
    }

    let mut unordered = Descriptor::valid();
    unordered.imports = vec!["output", "input"];
    assert_eq!(
        content(&unordered, 1),
        Some(MalformedReason::UnorderedOrRepeated),
        "imports out of order"
    );

    let mut overlapping = Descriptor::valid();
    overlapping.reads = vec![grant(1, 0, 4), grant(1, 3, 2)];
    assert_eq!(
        content(&overlapping, 1),
        Some(MalformedReason::UnorderedOrRepeated),
        "overlapping grants"
    );
    let mut empty = Descriptor::valid();
    empty.reads = vec![grant(1, 0, 0)];
    assert_eq!(
        content(&empty, 1),
        Some(MalformedReason::OutOfRange),
        "empty grant"
    );
    let mut adjacent = Descriptor::valid();
    adjacent.reads = vec![grant(1, 0, 4), grant(1, 4, 1), grant(3, 0, 1)];
    assert_eq!(content(&adjacent, 1), None, "adjacent grants are disjoint");
}

/// An opener and one top-level item that is not a frame: `depth - 1` open
/// arrays around an empty array, which stands at `depth`.
fn nested_item_file(depth: usize) -> Vec<u8> {
    let mut bytes = HEADER.to_vec();
    bytes.extend(std::iter::repeat_n(0x81, depth - 1));
    bytes.push(0x80);
    bytes
}

/// Protects P1 section 6.3a: a registry three reader decodes an item at depth
/// 1024 and refuses the first item at depth 1025 at its first byte, whatever
/// the caller's capacity. The refusal names the depth that failed and the
/// bound.
#[test]
fn the_nesting_bound_is_one_thousand_and_twenty_four() {
    use purrdf_gts::v2::{ReadLimits, read_with_limits};

    let within = nested_item_file(1024);
    let ReadGraph::Second(graph) = read(&within, ReadCapacity::default()).unwrap() else {
        panic!("a generation 2 file");
    };
    assert_eq!(
        graph.opaque_items.len(),
        1,
        "the item at depth 1024 is judged"
    );

    let refusal = |graph: ReadGraph<'_>| {
        let ReadGraph::Second(graph) = graph else {
            panic!("a generation 2 file");
        };
        assert!(
            graph.opaque_items.is_empty(),
            "the refused item is judged by no grammar"
        );
        let item = graph
            .item_refusal
            .expect("the read ends at the depth refusal");
        let error = graph
            .into_complete_rdf()
            .expect_err("the refused suffix precludes a complete fold");
        let fields = purrdf_testkit::error_capture::Capture::read(&error).child("failure");
        assert_eq!(fields.code, "gts-v2-read-nesting-bound");
        assert!(
            matches!(fields.field("boundary"),purrdf_hash::error::ErrorValue::ByteCount(value) if value==item.boundary as u128)
        );
        assert!(matches!(
            fields.field("length"),
            purrdf_hash::error::ErrorValue::ByteCount(1)
        ));
        item
    };
    let deep = nested_item_file(1025);
    let refused = refusal(read(&deep, ReadCapacity::default()).unwrap());
    assert!(refused.nesting);
    assert_eq!(
        refused.offset,
        HEADER.len() + 1024,
        "the first byte at depth 1025"
    );
    assert_eq!(
        refused.boundary,
        HEADER.len(),
        "the segment ends before its item"
    );
    assert_eq!((refused.length, refused.limit), (1, 1024));

    let mut limits = ReadLimits::default();
    limits.second_generation_nesting_depth = usize::MAX;
    let unlimited = refusal(read_with_limits(&deep, limits).unwrap());
    assert_eq!(
        unlimited, refused,
        "an unlimited capacity does not lift the format bound"
    );
}

/// Protects P2-62 for a forward read: a value a later registry assigns makes
/// the frame opaque as a frame of unknown type, and an assigned value does
/// not.
#[test]
fn a_forward_read_makes_a_later_registry_value_a_frame_of_unknown_type() {
    use purrdf_gts::v2::forward::OpaqueReason;
    for (name, later, assigned) in [
        ("string scheme", string_index(2, 1), string_index(1, 1)),
        (
            "source family",
            source_index(7, 1, 2),
            source_index(6, 1, 2),
        ),
        ("page revision", page(3, 0, 0, 9, 9), valid_page()),
        (
            "descriptor revision",
            Descriptor::valid().frame(2),
            Descriptor::valid().frame(1),
        ),
    ] {
        assert_eq!(
            forward_fold(&later.file(4)),
            FrameFold::Opaque(OpaqueReason::UnknownFrameType),
            "{name}"
        );
        assert_eq!(
            forward_fold(&assigned.file(4)),
            FrameFold::NotContent,
            "{name}: neighbour"
        );
    }
}

/// Protects P1 section 3.4 and 5.1: an identifier of the digest length is the
/// identifier whatever the form of its head, so a frame whose identifier is
/// an indefinite byte string is linked and carries the finding
/// `not_deterministic`, as its definite neighbour is linked and has none.
#[test]
fn an_indefinite_identifier_leaves_the_frame_linked() {
    let definite = string_index(1, 2).file(3);
    assert_eq!(standing(&definite).link, LinkState::Linked);
    assert_eq!(judge(&definite), CLEAN);

    let mut indefinite = definite;
    let end = indefinite.len() - string_index(1, 2).signatures.len();
    let identifier: Vec<u8> = indefinite[end - 32..end].to_vec();
    assert_eq!(indefinite[end - 34..end - 32], [0x58, 0x20]);
    let mut replaced = vec![0x5f, 0x58, 0x20];
    replaced.extend(&identifier);
    replaced.push(0xff);
    indefinite.splice(end - 34..end, replaced);
    assert_eq!(standing(&indefinite).link, LinkState::Linked);
    assert_eq!(
        judge(&indefinite).envelope,
        Some(MalformedReason::NotDeterministic)
    );
}

/// Protects P2-57 and P2-62: the judgement of a content value comes after the
/// whole envelope chain and only over a payload that verifies, so a frame
/// whose stored bytes fail their digest is damaged, never unregistered.
#[test]
fn a_content_value_is_judged_last_and_only_over_a_verified_payload() {
    let mut compressed = vec![0x83, 2, 1];
    head::write_bytes(&mut compressed, &[0; 16]).unwrap();
    let mut stored = string_index(2, 1);
    stored.storage = compressed;
    assert_eq!(
        judge(&stored.file(3)).envelope,
        Some(MalformedReason::ForbiddenCombination),
        "a storage violation precedes the value, as for scheme 1"
    );
    let mut neighbour = string_index(1, 1);
    neighbour.storage.clone_from(&stored.storage);
    assert_eq!(
        judge(&neighbour.file(3)).envelope,
        Some(MalformedReason::ForbiddenCombination)
    );

    let mut damaged = string_index(2, 1);
    damaged.wrong_digest = true;
    let verdict = judge(&damaged.file(3));
    assert_ne!(verdict.envelope, Some(MalformedReason::UnregisteredValue));
    assert_ne!(verdict.content, Some(MalformedReason::UnregisteredValue));
    let later = standing(&damaged.file(4));
    assert_eq!(
        later.unknown, None,
        "a damaged later-registry frame is not of unknown type"
    );
    assert_eq!(
        standing(&string_index(2, 1).file(4)).unknown,
        Some(UnknownFrameType::Noncritical(STRING_INDEX)),
        "the verified neighbour is"
    );
}

/// Protects P1 section 1.4 and P2-57, P2-62 for a pin algorithm: the value
/// zero and a value no version assigns are `unregistered_value`, and in a
/// segment of a later registry an unassigned value makes the frame of
/// unknown type. Algorithm 1 is the neighbour that must read.
#[test]
fn a_pin_algorithm_is_an_enumeration_of_its_own() {
    let state_page = |algorithm: u64| {
        Frame::new(
            STATE_PAGE,
            Value::Array(vec![
                Value::from(2),
                digest(),
                pin_of(algorithm),
                Value::from(0),
                Value::from(0),
                Value::from(9),
            ]),
            vec![0; 9],
        )
    };
    let named = |algorithm: u64| {
        let mut frame = string_index(1, 1);
        frame.content = Value::Array(vec![
            Value::from(0),
            Value::Array(vec![Value::from(1)]),
            Value::Array(vec![Value::from(algorithm), digest()]),
            Value::from(4),
            Value::from(1),
            Value::from(1),
        ]);
        frame
    };
    type Make<'a> = &'a dyn Fn(u64) -> Frame;
    let descriptor = |algorithm: u64| Descriptor::valid().frame_with(1, algorithm);
    for (name, make) in [
        ("state_page", &state_page as Make<'_>),
        ("executable", &descriptor as Make<'_>),
    ] {
        assert_eq!(judge(&make(1).file(3)), CLEAN, "{name}: neighbour");
        for algorithm in [0, 2] {
            let refused = judge(&make(algorithm).file(3));
            assert_eq!(
                refused.content,
                Some(MalformedReason::UnregisteredValue),
                "{name}: algorithm {algorithm}"
            );
        }
        assert_eq!(
            standing(&make(2).file(4)),
            Standing {
                link: LinkState::Linked,
                unknown: Some(UnknownFrameType::Noncritical(if name == "state_page" {
                    STATE_PAGE
                } else {
                    EXECUTABLE
                })),
                opaque: true,
            },
            "{name}: a later registry"
        );
        assert_eq!(
            judge(&make(0).file(4)).content,
            Some(MalformedReason::UnregisteredValue),
            "{name}: zero is assigned in no registry"
        );
    }
    // The qualified name of a `string_index` target is judged the same way.
    assert_eq!(judge(&named(1).file(3)), CLEAN);
    assert_eq!(
        judge(&named(0).file(3)).content,
        Some(MalformedReason::UnregisteredValue)
    );
    assert_eq!(
        standing(&named(2).file(4)).unknown,
        Some(UnknownFrameType::Noncritical(STRING_INDEX))
    );
}

/// The payload of a `snapshot` frame whose body holds `arrays` single-element
/// arrays around a scalar, after the two record bytes `prefix`.
fn snapshot_payload(prefix: [u8; 2], arrays: usize) -> Vec<u8> {
    let mut payload = prefix.to_vec();
    payload.extend(std::iter::repeat_n(0x81, arrays));
    payload.push(0);
    payload
}

/// Protects P1 section 6.3a SHALLOW FINDINGS for a `snapshot`: a role that
/// is not registered at payload byte 1 and a wrong record length at byte 0 are
/// decided before an item at depth 1025 and keep their own finding; the
/// payload whose first failure is the item at depth 1025 is refused for depth,
/// and one whose deepest item stands at depth 1024 reads.
#[test]
fn a_snapshot_pair_is_judged_before_the_depth_refusal() {
    use purrdf_gts::v2::{PayloadRefusal, ReadFailure};
    let outcome = |payload: Vec<u8>| {
        let file = Frame::new(19, Value::Array(vec![]), payload).file(3);
        let ReadGraph::Second(graph) = read(&file, ReadCapacity::default()).unwrap() else {
            panic!("a generation 2 file")
        };
        let depth = graph.frame_failures.iter().any(|failure| {
            matches!(
                failure.failure,
                ReadFailure::PayloadRefusal(PayloadRefusal::NestingDepth)
            )
        });
        (depth, judge(&file).envelope)
    };
    assert_eq!(
        outcome(snapshot_payload([0x82, 7], 1023)),
        (false, Some(MalformedReason::UnregisteredValue))
    );
    assert_eq!(
        outcome(snapshot_payload([0x83, 1], 1023)),
        (false, Some(MalformedReason::WrongLength))
    );
    assert_eq!(outcome(snapshot_payload([0x82, 1], 1023)), (true, None));
    assert_eq!(outcome(snapshot_payload([0x82, 1], 1022)), (false, None));
}

/// Protects the offset contract of `working.rs`: the first offending value of
/// a descriptor is reported at its offset in the frame, counted from the
/// frame's first byte, not in its payload.
#[test]
fn a_descriptor_violation_is_reported_at_its_offset_in_the_frame() {
    use purrdf_gts::v2::ReadFailure;
    let file = Descriptor::valid().frame_with(1, 0).file(3);
    let ReadGraph::Second(graph) = read(&file, ReadCapacity::default()).unwrap() else {
        panic!("a generation 2 file")
    };
    let offsets: Vec<usize> = graph
        .frame_failures
        .iter()
        .filter_map(|failure| match &failure.failure {
            ReadFailure::Wire(error) => Some(error.offset),
            _ => None,
        })
        .collect();
    assert_eq!(offsets.len(), 1);
    // The algorithm 0 stands in front of the digest's byte-string head.
    let expected = file.windows(3).position(|w| w == [0, 0x58, 0x20]).unwrap();
    assert_eq!(offsets[0] + HEADER.len(), expected);
}

/// Protects P1 section 6.7, test 3 and P1-100: every reader judges the framing
/// test as a reader of registry version 1 does, in the whole read and in the
/// forward read: the type-specific rules of a type above version 1 (flags,
/// plain storage, the empty signature list), the content of the codes 17 and
/// 18, a content no registry types and the link as version 1 computes it
/// never fail an item and stay findings of the frame, while a frame that breaks a version 1 envelope rule or content
/// shape fails the test.
#[test]
fn the_framing_test_judges_envelope_rules_as_registry_version_one() {
    let mut flags = summary();
    flags.transparent = true;
    let mut compressed = string_index(1, 1);
    let mut stored = vec![0x83, 2, 1];
    head::write_bytes(&mut stored, &[0; 16]).unwrap();
    compressed.storage = stored;
    let mut signed = valid_page();
    let mut list = vec![0x81, 0x83, 2];
    head::write_bytes(&mut list, &[7; 32]).unwrap();
    head::write_bytes(&mut list, &[9; 64]).unwrap();
    signed.signatures = list;
    for (name, frame) in [
        ("summary flags", flags),
        ("string_index storage", compressed),
        ("state_page signatures", signed),
    ] {
        for registry in [3, 4] {
            let file = frame.file(registry);
            assert!(
                passes_framing(&file),
                "{name}: a type above version 1 breaks no field rule of the test"
            );
        }
        assert_eq!(
            judge(&frame.file(3)).envelope,
            Some(MalformedReason::ForbiddenCombination),
            "{name}: the type's own finding stays"
        );
        // The forward read judges framing as the whole read does: the frame
        // keeps its place and folds opaque, and no loss opens around it.
        assert!(standing(&frame.file(3)).opaque, "{name}: whole read");
        assert!(
            matches!(forward_fold(&frame.file(3)), FrameFold::Opaque(_)),
            "{name}: forward read"
        );
    }
    // The test judges no rule of a type above version 1, whatever the registry
    // of the segment: the content of the codes 17 and 18 and of a summary that
    // no registry types is a closed value, and the link is the one a reader of
    // version 1 computes. The storage tags a later registry assigns are judged
    // in the test of the value of a later registry.
    for (name, frame) in [
        (
            "keys code with another content",
            Frame::new(17, Value::Array(vec![Value::from(0)]), vec![0x80]),
        ),
        (
            "sealed code with another content",
            Frame::new(18, Value::Array(vec![Value::from(0)]), vec![0x80]),
        ),
        (
            "summary with a content no registry types",
            Frame::new(SUMMARY, Value::Array(vec![Value::from(0)]), vec![0x80]),
        ),
    ] {
        for registry in [3, 4] {
            assert!(
                passes_framing(&frame.file(registry)),
                "{name}: registry {registry} breaks no field rule of version 1"
            );
        }
    }
    // The neighbour that must still fail: a type of version 1 whose content
    // is shaped otherwise than its grammar.
    let commit = |content| Frame::new(14, content, vec![0x80]);
    assert!(
        passes_framing(&commit(Value::Array(vec![Value::from(1), digest()])).file(3)),
        "a version 1 content of its shape passes the test"
    );
    assert!(
        !passes_framing(&commit(Value::Array(vec![Value::from(0)])).file(3)),
        "a version 1 content shape fails the test"
    );
    // A mismatched critical flag fails the framing test.
    let bindings = Frame::new(6, Value::Array(vec![Value::from(0)]), vec![0x80]);
    assert!(!passes_framing(&bindings.file(3)));
}

/// The stored compressed storage of a frame whose codec is `codec`.
fn compressed(codec: u8) -> Vec<u8> {
    let mut storage = vec![0x83, 2, codec];
    head::write_bytes(&mut storage, &[0; 16]).unwrap();
    storage
}

/// The one signature record of a frame of algorithm `algorithm`.
fn signed_by(algorithm: u8) -> Vec<u8> {
    let mut list = vec![0x81, 0x83, algorithm];
    head::write_bytes(&mut list, &[7; 32]).unwrap();
    head::write_bytes(&mut list, &[9; 64]).unwrap();
    list
}

/// P1 sections 6.7 and 2.7 keep future values in place during framing.
#[test]
fn a_value_of_a_later_registry_in_a_later_segment_does_not_fail_the_framing_test() {
    let with = |edit: &dyn Fn(&mut Frame)| {
        let mut frame = summary();
        edit(&mut frame);
        frame
    };
    let codec_two = with(&|frame| frame.storage = compressed(2));
    let algorithm_three = with(&|frame| frame.signatures = signed_by(3));
    let tag_three = with(&|frame| frame.storage = vec![0x82, 3, 0]);
    for (name, frame) in [
        ("codec 2", &codec_two),
        ("signature algorithm 3", &algorithm_three),
        ("storage tag 3", &tag_three),
    ] {
        for registry in [3, 4] {
            assert!(
                passes_framing(&frame.file(registry)),
                "{name}: registry {registry} segment, a reader of version 1 passes it"
            );
        }
    }
    // Assigned codec and algorithm.
    let assigned = with(&|frame| {
        frame.storage = compressed(1);
        frame.signatures = signed_by(2);
    });
    assert!(passes_framing(&assigned.file(3)), "assigned values pass");
    // Below the composite, no segment registers the algorithm.
    let below = with(&|frame| frame.signatures = signed_by(1));
    for registry in [3, 4] {
        assert!(
            !passes_framing(&below.file(registry)),
            "an algorithm below the composite fails in registry {registry}"
        );
    }
    // A registry 4 segment with a codec 2 frame reads clean in both readers.
    let file = codec_two.file(4);
    let ReadGraph::Second(graph) = read(&file, ReadCapacity::default()).unwrap() else {
        panic!("a generation 2 file")
    };
    // The frame passes framing, so only its payload is refused: this reader
    // does not implement codec 2, and no failure is a broken link.
    assert!(
        graph.frame_failures.iter().all(|error| matches!(
            error.failure,
            ReadFailure::PayloadRefusal(PayloadRefusal::UnknownCodec(2))
        )),
        "only the unimplemented codec is refused: {:?}",
        graph.frame_failures
    );
    assert!(
        graph.resynchronizations.is_empty() && graph.recovery_refusal.is_none(),
        "no resynchronization scan runs"
    );
    // `forward_fold` requires exactly one fold event: the frame is delivered
    // in place and no loss holds it.
    let _ = forward_fold(&file);
}
