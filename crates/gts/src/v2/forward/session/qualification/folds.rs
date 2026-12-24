// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
//! The P3 worked examples use short names for lines in a diagnostic fold.
use purrdf_core::canonical_labelling::{LabellingCapacity, Limit};
use purrdf_hash::hex;
use purrdf_lex::json::Value as Json;

use crate::v2::{
    Authenticity, Line, LineageFinding, RdfGraph, ReadFailure, Referent, ResolvedLeaf,
    SuppressionKind, Term, TermId, Visibility, sealing::KeyFindingReason,
};

use super::{array, registry, text};

fn name(job: &Json) -> Option<&str> {
    text(&job["id"])
        .strip_prefix("P3/")?
        .split_once(".json#")
        .map(|(name, _)| name)
}

pub(super) fn requested(job: &Json) -> bool {
    let Some(example) = name(job) else {
        return false;
    };
    matches!(array(&job["fields"]), [read, result] if text(read)=="read_result" && text(result)=="result")
        && matches!(
            example,
            "artwork-revisions-sealed-notes"
                | "assertions-and-decision-keys"
                | "labelling-held-fold"
                | "labelling-weight-after-size"
                | "labelling-weight-example"
                | "labelling-weight-records"
                | "labelling-weight-segments"
                | "labelling-weight-witness"
                | "lowering-doubling"
                | "lowering-doubling-leaf"
                | "package-two-releases"
                | "replayed-segment-annotation"
                | "replayed-segment-blank-node"
                | "revised-belief-audit-link"
                | "segment-orders-three-independent"
                | "suppress-before-content-repeated"
                | "suppress-by-untrusted-party"
                | "two-licence-statements"
                | "terms-formed-witness"
                | "project__quad-lines"
        )
}

pub(super) fn short(graph: &RdfGraph<'_>, term: TermId) -> String {
    match graph.rdf.term(term).unwrap() {
        Term::Iri(iri) => iri.strip_prefix("http://e/").unwrap_or(iri).to_string(),
        Term::Blank { segment, label } => {
            format!("_:({segment}, {})", str::from_utf8(label).unwrap())
        }
        Term::Typed { lexical, datatype } => format!("{lexical:?}^^{}", short(graph, *datatype)),
        Term::Triple(slots) => {
            let [s, p, o] = slots.map(|id| short(graph, id));
            format!("<<{s} {p} {o}>>")
        }
        value => panic!("not a P3 shorthand term: {value:?}"),
    }
}

fn line_text(graph: &RdfGraph<'_>, line: Line, replay: bool) -> Json {
    Json::String(match line {
        Line::Quad(terms, graph_id) => {
            let [s, p, o] = terms.map(|id| short(graph, id));
            if let Some(id) = graph_id {
                format!("quad({s}, {p}, {o}, {})", short(graph, id))
            } else {
                format!("quad({s}, {p}, {o})")
            }
        }
        Line::ReifierBinding(pair, None) => {
            let [r, t] = pair.map(|id| short(graph, id));
            format!("reifier_binding({r}, {t})")
        }
        Line::Annotation(terms, count, None) => {
            let [r, p, o] = terms.map(|id| short(graph, id));
            if replay {
                format!("annotation({r}, {p}, {o}, count {count})")
            } else {
                format!("annotation({r}, {p}, {o}) x{count}")
            }
        }
        Line::EmptyGraph(id) => format!("empty_graph({})", short(graph, id)),
        other => panic!("unexpected shorthand line: {other:?}"),
    })
}

fn visible(graph: &RdfGraph<'_>, hidden: bool) -> Json {
    let mut lines: Vec<_> = graph
        .rdf
        .lines()
        .filter(|&line| graph.references.visible.hides_line(line) == hidden)
        .collect();
    // Group annotations by multiplicity, then by their three short names.
    lines.sort_by_cached_key(|&line| match line {
        Line::Annotation(terms, count, _) => {
            (2, count.get(), Some(terms.map(|id| short(graph, id))))
        }
        Line::ReifierBinding(ids, _) => (
            1,
            0,
            Some([short(graph, ids[0]), String::new(), String::new()]),
        ),
        _ => (0, 0, None),
    });
    Json::array(lines.into_iter().map(|line| line_text(graph, line, false)))
}

fn bindings(graph: &RdfGraph<'_>, numbered: bool) -> Json {
    Json::array(graph.references.bindings.iter().map(|binding| {
        let (ResolvedLeaf::Named(term), Referent::Blob(digest)) = (&binding.term, binding.referent)
        else {
            panic!("expected a named blob binding")
        };
        let rank = graph
            .blobs
            .iter()
            .position(|b| b.name.digest == digest)
            .unwrap()
            + 1;
        let name = short(graph, *term);
        Json::String(if numbered {
            format!("{name} -> blob N{rank}")
        } else {
            format!("{name} -> blob")
        })
    }))
}

fn authentication(graph: &RdfGraph<'_>) -> Json {
    Json::array(graph.segment_authentication.iter().map(|segment| {
        Json::from(match segment.authenticity {
            Authenticity::Authenticated => "authenticated",
            Authenticity::PartlyAuthenticated => "partly_authenticated",
            Authenticity::Unauthenticated => "unauthenticated",
        })
    }))
}

fn artwork(graph: &RdfGraph<'_>) -> Json {
    let sealed = match graph.visibility {
        Visibility::Incomplete {
            unopened_sealed, ..
        } => unopened_sealed,
        Visibility::Complete { .. } => 0,
    };
    let findings = graph.key_findings.iter().map(|(ordinal, finding)| {
        let KeyFindingReason::SegmentKeyNotHeld { count } = finding.reason else {
            panic!("unexpected P8 finding {finding:?}")
        };
        let first = graph
            .frame_wire
            .iter()
            .find(|frame| {
                frame.segment == *ordinal
                    && frame.frame_type == Some(crate::v2::FrameType::Sealed as u64)
            })
            .unwrap();
        assert_eq!(finding.position, first.position as u64);
        Json::String(format!(
            "segment_key_not_held at the first sealed frame of segment {ordinal}, count {count}"
        ))
    });
    Json::object([
        ("visible_lines", visible(graph, false)),
        ("hidden_lines", visible(graph, true)),
        ("bindings", bindings(graph, false)),
        ("unopened_sealed", Json::from(sealed)),
        ("findings", Json::array(findings)),
    ])
}

fn assertions(graph: &RdfGraph<'_>) -> Json {
    let reifiers = graph
        .rdf
        .lines()
        .filter(|l| matches!(l, Line::ReifierBinding(..)))
        .count();
    let mut counts: Vec<_> = graph
        .rdf
        .lines()
        .filter_map(|l| match l {
            Line::Annotation(_, count, _) => Some(count.get()),
            _ => None,
        })
        .collect();
    let annotations = counts.len();
    counts.sort_unstable();
    counts.dedup();
    Json::object([
        ("reifier_binding_lines", Json::from(reifiers as u64)),
        ("annotation_lines", Json::from(annotations as u64)),
        (
            "annotation_counts",
            Json::array(counts.into_iter().map(Json::from)),
        ),
        ("segment_authenticity", authentication(graph)),
    ])
}

fn lineage(graph: &RdfGraph<'_>, each: bool) -> Json {
    let mut findings = Vec::new();
    for entry in &graph.references.visible.unmatched {
        assert_eq!(entry.kind, SuppressionKind::Quad);
        assert!(
            graph
                .references
                .suppressions
                .iter()
                .any(|s| s.offset == entry.offset)
        );
        findings.push(Json::from(
            "suppression_unmatched/quad at the suppress frame",
        ));
    }
    let ordinals: Vec<_> = graph
        .lineage_findings
        .iter()
        .map(|&(offset, finding)| {
            assert_eq!(finding, LineageFinding::Begins);
            graph
                .segments_with_extents()
                .find(|s| s.bytes.start == offset)
                .unwrap()
                .ordinal
        })
        .collect();
    if each
        && !ordinals.is_empty()
        && ordinals
            .iter()
            .copied()
            .eq(graph.segments_with_extents().skip(1).map(|s| s.ordinal))
    {
        findings.push(Json::from("lineage_begins in each segment after the first"));
    } else if let [first, second] = ordinals.as_slice() {
        findings.push(Json::String(format!(
            "lineage_begins in segments {first} and {second}"
        )));
    } else {
        findings.extend(
            ordinals
                .into_iter()
                .map(|ordinal| Json::String(format!("lineage_begins in segment {ordinal}"))),
        );
    }
    Json::array(findings)
}

fn replay(graph: &RdfGraph<'_>, example: &str) -> Json {
    let lines = if example == "segment-orders-three-independent"
        && graph.segments_with_extents().count() == 3
    {
        Json::from(graph.rdf.lines().count() as u64)
    } else {
        Json::array(graph.rdf.lines().map(|line| line_text(graph, line, true)))
    };
    let mut result = vec![("lines", lines)];
    if graph.segments_with_extents().count() > 1 {
        result.push(("findings", lineage(graph, false)));
    }
    Json::object(result)
}

fn suppression(graph: &RdfGraph<'_>, example: &str) -> Json {
    let mut result = vec![("visible_lines", visible(graph, false))];
    if example != "suppress-before-content-repeated" || graph.segments_with_extents().count() > 1 {
        result.push(("hidden_lines", visible(graph, true)));
    }
    match example {
        "suppress-before-content-repeated" => {
            result.push((
                "record_entries",
                Json::from(graph.references.suppressions.len() as u64),
            ));
            result.push(("findings", lineage(graph, true)));
        }
        "suppress-by-untrusted-party" => {
            result.push(("segment_authenticity", authentication(graph)));
        }
        "revised-belief-audit-link" => {}
        _ => unreachable!(),
    }
    Json::object(result)
}

fn weight(graph: &RdfGraph<'_>, example: &str) -> Json {
    // Measure the requested fold on a fresh account. Its weight excludes
    // earlier debits to this file's account during the reported read.
    let mut capacity = LabellingCapacity::new(u64::MAX, u64::MAX);
    let mut folds = graph.own_segments();
    let segment = if example == "labelling-weight-after-size" {
        folds.nth(1)
    } else {
        folds.next()
    }
    .unwrap();
    let own = segment.fold(graph).unwrap();
    let _labels = own
        .label_content(Limit::ENGINE, &mut capacity)
        .unwrap()
        .unwrap();
    let key = match example {
        "labelling-weight-records" => "weight",
        "labelling-weight-segments" | "labelling-weight-after-size" => "W",
        _ => "fold_weight",
    };
    Json::object([(key, Json::from(capacity.total()))])
}

fn held(graph: &RdfGraph<'_>, input: &[u8]) -> Json {
    use crate::v2::{FrameField, FrameType, Header, Item, RowHeader};
    use purrdf_lex::cbor::{self, Value};
    let registry = Header::decode(Item::first(input).unwrap().unwrap())
        .unwrap()
        .registry_version();
    let mut frames = graph
        .frame_wire
        .iter()
        .filter(|f| f.frame_type == Some(FrameType::Quads as u64));
    let frame = frames.next().unwrap();
    assert!(frames.next().is_none());
    let envelope = Item::first(&input[frame.offset..])
        .unwrap()
        .unwrap()
        .frame()
        .unwrap()
        .unwrap();
    let header = RowHeader::read_verified(
        FrameType::Quads,
        envelope.read_field(FrameField::Content),
        registry,
    )
    .unwrap()
    .unwrap();
    let Value::Bytes(ref payload) =
        cbor::decode_deterministic(envelope.field(FrameField::Payload), cbor::Limits::DEFAULT)
            .unwrap()
    else {
        panic!("quads payload")
    };
    let decoded = header.decode(payload).unwrap();
    // Every written quad is distinct. The only discarded row class in
    // this frame is a held reference, as recorded by the reader.
    let distinct: std::collections::BTreeSet<_> =
        decoded.rows.iter().map(|row| row.order_key()).collect();
    assert_eq!(distinct.len(), decoded.rows.len());
    let rows = graph
        .frame_failures
        .iter()
        .find_map(|failure| match &failure.failure {
            ReadFailure::Rows(rows) if failure.offset == frame.offset => Some(rows),
            _ => None,
        })
        .unwrap();
    assert!(rows.opaque_term && !rows.position_constraint && !rows.forward_reference);
    let labels = graph
        .read_labelling()
        .unwrap()
        .file
        .as_ref()
        .unwrap()
        .as_ref()
        .unwrap();
    assert!(graph.rdf.has_held_rows() && labels.content_digest.is_none());
    let count = distinct.len() - graph.rdf.lines().count();
    Json::object([
        ("held_rows", Json::from(count as u64)),
        (
            "labelled_lines_of_what_it_holds",
            Json::from(labels.lines.len() as u64),
        ),
    ])
}

fn formed(graph: &RdfGraph<'_>) -> Json {
    let charge = graph
        .frame_failures
        .iter()
        .find_map(|f| match f.failure {
            ReadFailure::Content(crate::v2::ContentError::FormedCapacity(n)) => Some(n),
            _ => None,
        })
        .unwrap();
    Json::object([("charge", Json::from(charge))])
}

fn result(graph: &RdfGraph<'_>, input: &[u8], example: &str) -> Json {
    match example {
        "artwork-revisions-sealed-notes" => artwork(graph),
        "assertions-and-decision-keys" => assertions(graph),
        "two-licence-statements" => Json::object([
            ("visible_lines", visible(graph, false)),
            ("bindings", bindings(graph, false)),
            ("segment_authenticity", authentication(graph)),
        ]),
        "package-two-releases" => Json::object([
            ("bindings", bindings(graph, true)),
            ("blobs", Json::from(graph.blob_set.len() as u64)),
        ]),
        "replayed-segment-annotation"
        | "replayed-segment-blank-node"
        | "segment-orders-three-independent" => replay(graph, example),
        "revised-belief-audit-link"
        | "suppress-before-content-repeated"
        | "suppress-by-untrusted-party" => suppression(graph, example),
        "labelling-held-fold" => held(graph, input),
        "lowering-doubling" | "lowering-doubling-leaf" => {
            let labels = graph
                .read_labelling()
                .unwrap()
                .file
                .as_ref()
                .unwrap()
                .as_ref()
                .unwrap();
            assert!(labels.content_digest.is_none());
            let bytes = Json::from(input.len());
            let hash = Json::String(super::digest(input));
            if example.ends_with("-leaf") {
                assert!(graph.reference_findings.iter().any(|f| f.opaque_term));
                Json::object([("leaf_input_bytes", bytes), ("leaf_sha256", hash)])
            } else {
                assert!(graph.rdf.has_held_rows());
                let size = u64::try_from(graph.labelling_size().unwrap()).unwrap();
                Json::object([
                    ("terms_input_bytes", bytes),
                    ("terms_sha256", hash),
                    ("size", Json::from(size)),
                ])
            }
        }
        "terms-formed-witness" => formed(graph),
        "project__quad-lines" => {
            Json::object([("lines", Json::from(graph.rdf.lines().count() as u64))])
        }
        _ if example.starts_with("labelling-weight-") => weight(graph, example),
        _ => unreachable!(),
    }
}

// The result names the charge. The additional reads use the supplied
// grants to check which of the separate own and file folds were admitted.
fn weight_checks(read: &RdfGraph<'_>, example: &str, capacity: &Json, observed: &Json) {
    use crate::v2::ContentLabellingRefusal::Lowering;
    use purrdf_core::canonical_labelling::LoweringRefusal;
    let report = read.read_labelling().unwrap();
    if example == "labelling-weight-after-size" {
        let [first, second] = report.segments.as_slice() else {
            panic!("two segment folds")
        };
        assert!(matches!(
            &first.content_digest,
            Err(Lowering(LoweringRefusal::Size { .. }))
        ));
        assert!(matches!(&second.content_digest, Ok(Some(_))));
        assert!(matches!(
            &report.file,
            Err(Lowering(LoweringRefusal::Size { .. }))
        ));
        return;
    }
    let key = match example {
        "labelling-weight-segments" => "W",
        "labelling-weight-records" => "weight",
        _ => "fold_weight",
    };
    let own = super::uint(&observed[key]);
    let limit = super::uint(&capacity["labelled_bytes_per_read"]);
    // P3 §6.5 uses one weight account in segment order. In these
    // examples each own fold contributes equally to the file fold.
    let mut total = 0;
    let mut check = |weight: u64, result: Result<bool, &crate::v2::ContentLabellingRefusal>| {
        if total + weight <= limit {
            assert!(result.unwrap());
            total += weight;
        } else {
            let Err(Lowering(LoweringRefusal::Weight {
                weight: w,
                total: t,
                capacity: c,
            })) = result
            else {
                panic!("weight refusal")
            };
            assert_eq!((*w, *t, *c), (weight, total, limit));
        }
    };
    for segment in &report.segments {
        check(own, segment.content_digest.as_ref().map(Option::is_some));
    }
    check(
        own * report.segments.len() as u64,
        report.file.as_ref().map(Option::is_some),
    );
}

fn further_reads(
    primary: &RdfGraph<'_>,
    example: &str,
    case: &Json,
    input: &[u8],
    observed: &Json,
) {
    if example.starts_with("labelling-weight-") {
        weight_checks(primary, example, &case["capacity"], observed);
    }
    let Some(caps) = case.get("capacities_read") else {
        return;
    };
    assert!(array(caps).contains(&case["capacity"]));
    for capacity in array(caps).iter().filter(|cap| *cap != &case["capacity"]) {
        let mut request = case.clone();
        request["capacity"] = capacity.clone();
        registry::with_read(&request, input, |file| {
            let graph = super::graph(file);
            match example {
                "terms-formed-witness" => {
                    use crate::v2::{FrameType, forward::FrameFold};
                    let charge = super::uint(&observed["charge"]);
                    assert_eq!(
                        super::uint(&case["capacity"]["formed_bytes_per_read"]) + 1,
                        charge
                    );
                    assert_eq!(super::uint(&capacity["formed_bytes_per_read"]), charge);
                    let terms = graph
                        .frame_wire
                        .iter()
                        .find(|f| f.frame_type == Some(FrameType::Terms as u64))
                        .unwrap();
                    assert_eq!(terms.fold, FrameFold::Folded);
                    assert_eq!(graph.frame_failures.len(), 0);
                    assert_ne!(graph.rdf.terms().len(), 0);
                }
                "labelling-held-fold" => assert_eq!(&held(graph, input), observed),
                _ if example.starts_with("labelling-weight-") => {
                    weight_checks(graph, example, capacity, observed);
                }
                _ => panic!("additional capacities for {example}"),
            }
        })
        .unwrap();
    }
}

pub(super) fn observe(job: &Json, case: &Json, input: &[u8]) -> Vec<(&'static str, Json)> {
    registry::with_read(case, input, |file| {
        let graph = super::graph(file);
        let example = name(job).unwrap();
        let observed = result(graph, input, example);
        further_reads(graph, example, case, input, &observed);
        let mut wire = Vec::new();
        file.write_read_result(&mut wire, |_| panic!("generation 1"))
            .unwrap();
        vec![
            ("read_result", Json::String(hex::encode(&wire))),
            ("result", observed),
        ]
    })
    .unwrap()
}
