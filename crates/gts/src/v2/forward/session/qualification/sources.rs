// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! P5 source selection on retained postings across the six source families.

use core::num::NonZeroUsize;

use super::{
    Event, Json, Stream, array, hex, indexes::Indexes, key_id, summary::identifier, text, uint,
};
use crate::v2::forward::{LeafNode, RowValue, TermValue, TypedRow, Value};
use crate::v2::frame::BODY_BYTES;
use crate::v2::read::binding_sources::SourceIndexRead;
use crate::v2::summary::{
    AdjacencyKey, SourceKey, binding_term_key, component_source_key, definition_source_key,
    suppression_key, typed_source_key,
};
use crate::v2::{
    FrameType, Item, Line, LinkState, RdfFold, ReadGraph, ReadLimits, ResolvedLeaf,
    SignatureInputs, SourceIndexFamily as Family, SourcePlan, Suppression, SuppressionClaim,
    TermId, TypedValue, VisibleFold, read_with_limits_and_signature_inputs,
};

pub(super) const ENTRY: &str = "P5/source-index.json";
const AUDIENCE: &[u8] = b"qualified";

fn suppression(value: &Json) -> Suppression<[u8; 32]> {
    match uint(&value[0]) {
        3 => Suppression::Reifier(key_id(&value[1])),
        7 => {
            let [r, p, o, graph] = array(&value[1]) else {
                panic!("annotation tuple")
            };
            assert_eq!(array(graph), [Json::from(1_u64)]);
            Suppression::Annotation([key_id(r), key_id(p), key_id(o)], None)
        }
        tag => panic!("unsupported suppression {tag}"),
    }
}

fn key(test: &Json, limits: ReadLimits) -> (Family, SourceKey) {
    match test[0].as_str() {
        Some("term") => (Family::Binding, binding_term_key(&key_id(&test[1])).into()),
        Some("part") => (
            Family::Statement,
            component_source_key(uint(&test[1]), &key_id(&test[2])).into(),
        ),
        Some("hide") => (
            Family::Suppression,
            suppression_key(&suppression(&test[1])).into(),
        ),
        Some(name @ ("out" | "in")) => {
            let graph = hex::decode(text(&test[1])).unwrap();
            let predicate = key_id(&test[2]);
            let node = key_id(&test[3]);
            let digest = if name == "out" {
                AdjacencyKey::Outgoing(&graph, &predicate, &node)
            } else {
                AdjacencyKey::Incoming(&graph, &predicate, &node)
            }
            .digest();
            (Family::Adjacency, digest.into())
        }
        Some("def") => (
            Family::Dictionary,
            definition_source_key(&key_id(&test[1])).into(),
        ),
        None => {
            let range = [0, 1].map(|at| {
                assert_eq!(uint(&test[at][0]), 3);
                TypedValue::Integer(i128::from(test[at][1].as_i64().unwrap()))
            });
            (Family::TypedValue, typed_source_key(range, limits).unwrap())
        }
        other => panic!("unsupported source test {other:?}"),
    }
}

fn plan(value: &SourcePlan) -> Json {
    Json::array([
        Json::from(value.decision.label()),
        Json::from(value.first_frame),
        Json::from(value.frame_count),
        Json::array(
            value
                .locations
                .iter()
                .map(|pair| Json::array(pair.map(Json::from))),
        ),
        identifier(value.index_id),
        identifier(value.signer),
    ])
}

fn handle(term: &TermValue<'_>) -> TermId {
    let TermValue::Resolved(term) = term else {
        panic!("resolved source operand")
    };
    term.handle
}

#[derive(Default)]
struct Fold {
    commits: Vec<Json>,
    quads: u64,
    annotations: u64,
    visible: u64,
}

impl Fold {
    fn lines(&mut self, rdf: &RdfFold, visible: &VisibleFold) {
        for row in rdf.lines() {
            match row {
                Line::Quad(..) => self.quads += 1,
                Line::Annotation(_, count, _) => {
                    self.annotations += count.get();
                    if !visible.hides_line(row) {
                        self.visible += count.get();
                    }
                }
                _ => {}
            }
        }
    }

    fn whole(bytes: &[u8], limits: ReadLimits, keys: &SignatureInputs<'_>) -> Self {
        let ReadGraph::Second(graph) =
            read_with_limits_and_signature_inputs(bytes, limits, keys).unwrap()
        else {
            panic!("generation 2")
        };
        graph.require_current_registry().unwrap();
        let mut fold = Self::default();
        for wire in &graph.frame_wire {
            if wire.frame_type == Some(FrameType::Commit as u64) {
                assert_eq!(wire.link, LinkState::Linked);
                assert_eq!(
                    graph
                        .frame_commit_findings(wire.segment, wire.position)
                        .unwrap()
                        .count(),
                    0
                );
                let frame = Item::first(&bytes[wire.offset..])
                    .unwrap()
                    .unwrap()
                    .frame()
                    .unwrap()
                    .unwrap();
                fold.commits.push(Json::String(hex::encode(
                    &frame.stored_identifier().unwrap(),
                )));
            }
        }
        fold.lines(&graph.rdf, &graph.references.visible);
        fold
    }

    fn forward(bytes: &[u8], limits: ReadLimits, keys: SignatureInputs<'_>) -> Self {
        let mut stream = Stream::core_with_work(limits.second_generation, limits.work, keys, None);
        let mut terms = Vec::new();
        let mut rows = Vec::new();
        let mut claims = Vec::new();
        let mut fold = Self::default();
        for part in bytes.chunks(1) {
            stream
                .feed(part, |event| match event {
                    Event::Opener(opener) => {
                        assert!(opener.state.current());
                        assert_eq!(opener.segment, 0);
                    }
                    Event::Frame {
                        link,
                        commit: Some(commit),
                        ..
                    } => {
                        assert!(commit.valid);
                        fold.commits.push(Json::String(hex::encode(
                            &link.effective_identifier.unwrap(),
                        )));
                    }
                    Event::Arrival(_, Value::Term(local, Some(term))) => {
                        terms.push((local, handle(&term)));
                    }
                    Event::Arrival(_, Value::Row(RowValue::Typed(row))) => rows.push(match row {
                        TypedRow::Quad(parts, graph) => {
                            Line::Quad(parts.each_ref().map(handle), graph.as_ref().map(handle))
                        }
                        TypedRow::ReifierBinding(parts, graph) => Line::ReifierBinding(
                            parts.each_ref().map(handle),
                            graph.as_ref().map(handle),
                        ),
                        TypedRow::Annotation(parts, count, graph) => Line::Annotation(
                            parts.each_ref().map(handle),
                            count,
                            graph.as_ref().map(handle),
                        ),
                        TypedRow::EmptyGraph(term) => Line::EmptyGraph(handle(&term)),
                    }),
                    Event::Arrival(_, Value::Entry(entry)) => {
                        let entry = entry
                            .try_map(|leaf| {
                                let mut nodes = leaf.nodes();
                                let Some(LeafNode::Term(local)) = nodes.next() else {
                                    panic!("local reference")
                                };
                                assert!(nodes.next().is_none());
                                terms
                                    .iter()
                                    .find(|(id, _)| *id == local)
                                    .map(|(_, term)| ResolvedLeaf::Named(*term))
                                    .ok_or(local)
                            })
                            .unwrap();
                        claims.push(SuppressionClaim { offset: 0, entry });
                    }
                    _ => {}
                })
                .unwrap();
        }
        stream
            .result_delta(true, &mut super::ResultCursor::default(), |_| {})
            .unwrap();
        let (_, dictionary) = stream
            .segment
            .as_ref()
            .unwrap()
            .content
            .comparison_context();
        let mut rdf = RdfFold::default();
        for (index, term) in dictionary.terms().enumerate() {
            assert_eq!(
                rdf.intern_term(term.try_copy().unwrap()).unwrap().index(),
                index
            );
        }
        for row in rows {
            rdf.add_line(row).unwrap();
        }
        let visible = VisibleFold::apply(&rdf, &[], [], &claims).unwrap();
        fold.lines(&rdf, &visible);
        fold
    }
}

pub(super) fn observe<'a>(
    access: &str,
    case: &Json,
    bytes: &[u8],
    limits: ReadLimits,
    keys: impl Fn() -> SignatureInputs<'a>,
) -> Json {
    let label = text(&case["label"]);
    let frames = Indexes::read(bytes, limits, keys(), FrameType::SourceIndex, access);
    let directory = match access {
        "whole" => SourceIndexRead::prepare(bytes, limits, &keys(), None, AUDIENCE).unwrap(),
        "forward" => SourceIndexRead::prepare_forward(
            bytes,
            NonZeroUsize::MIN,
            limits,
            keys(),
            None,
            AUDIENCE,
        )
        .unwrap(),
        _ => panic!("unsupported source index access {access}"),
    };
    let mut verified: Vec<_> = directory
        .admitted_items()
        .filter_map(|(item, checked)| checked.then_some(item))
        .collect();
    verified.sort_unstable();
    let requested = if case
        .get("audience_changed")
        .is_some_and(|v| v.as_bool() == Some(true))
    {
        b"other".as_slice()
    } else {
        AUDIENCE
    };
    let bound = |field| case.get(field).map_or(65_536, uint);
    let mut cost = 0;
    let mut select = |item, test: &Json| {
        let (family, key) = key(test, limits);
        let start = BODY_BYTES.get();
        let answer = directory.probe_key(
            requested,
            family,
            item,
            bound("byte_limit"),
            bound("location_limit"),
            key,
        );
        cost += BODY_BYTES.get() - start;
        plan(&answer)
    };
    let mut fields = Vec::new();
    if label == "all-families" {
        // The case supplies the post-substitution test and item as inputs.
        let plans = array(&case["result"]["plans"]).iter().map(|request| {
            let item = uint(&request["item"]);
            let test = &request["test"];
            Json::object([
                ("item", Json::from(item)),
                ("test", test.clone()),
                ("plan", select(item, test)),
            ])
        });
        fields.push(("plans", Json::array(plans)));
        fields.push(("source_body_bytes_at_selection", Json::from(cost)));
        let fold = match access {
            "whole" => Fold::whole(bytes, limits, &keys()),
            "forward" => Fold::forward(bytes, limits, keys()),
            _ => unreachable!(),
        };
        fields.extend([
            ("commits", Json::array(fold.commits)),
            ("folded_quad_count", Json::from(fold.quads)),
            ("annotation_count", Json::from(fold.annotations)),
            ("visible_annotations", Json::from(fold.visible)),
        ]);
    } else if let Some(test) = case.get("test") {
        let item = case.get("item").map_or_else(|| frames.item(), uint);
        fields.push(("plan", select(item, test)));
        if label == "sealed-prefix" {
            let evidence = directory
                .admitted_items()
                .find(|(at, _)| *at == item)
                .unwrap();
            assert!(!evidence.1);
            assert_eq!(frames.problems.len(), 0);
            fields.push(("item", Json::from(item)));
            fields.push(("claim", Json::from("unverified")));
        }
    }
    if matches!(label, "signed-omissions" | "admission") {
        fields.push(("findings_by_item", frames.findings()));
    }
    if matches!(label, "all-families" | "signed-omissions" | "admission") {
        fields.push((
            "verified_items",
            Json::array(verified.into_iter().map(Json::from)),
        ));
    }
    Json::object(fields)
}
