// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Symbolic shard positions, per-file visibility and the distinctions lost
//! in a projected quad set. Segment-local handles never cross a join.

use super::{
    Json, Line, NonZeroU64, ProjectionVariant, RdfFold, ReadCapacity, ReadGraph, ReferenceFold,
    SegmentWriter, array, list, project, read, terms, triple, uint,
};
use crate::v2::{
    Binding, Referent, ResolvedLeaf, Suppression,
    snapshot::native::{NativeTermKey, inverse_blank_map, translate_key},
};

fn pairs(rows: &Json) -> Vec<(u64, u64)> {
    array(rows)
        .iter()
        .map(|r| (uint(&r[0]), uint(&r[1])))
        .collect()
}

fn translate(position: u64, map: &[(u64, u64)]) -> u64 {
    let Some(NativeTermKey::Blank(mapped)) =
        translate_key(NativeTermKey::Blank(position), map, &[])
    else {
        panic!("unmapped position")
    };
    mapped
}

fn maps(input: &Json, forward: &Json) -> Json {
    let inverse = inverse_blank_map(&pairs(forward)).unwrap();
    if let Some(supplied) = input.get("inverse") {
        return Json::object([("certified", inverse == pairs(supplied))]);
    }
    let position = translate(uint(&input["global_lookup"]), &inverse);
    Json::object([
        (
            "inverse",
            Json::array(inverse.into_iter().map(|pair| list(<[u64; 2]>::from(pair)))),
        ),
        ("local_position", Json::from(position)),
    ])
}

fn join(input: &Json) -> Json {
    let slot = usize::try_from(uint(&input["shared_slot"])).unwrap();
    let [left, right] = ["left", "right"].map(|name| {
        let side = usize::from(name == "right");
        let map = pairs(&input["member_local_to_global"][side]);
        array(&input[name])
            .iter()
            .map(|r| translate(uint(&r[slot]), &map))
            .collect::<Vec<_>>()
    });
    let mut joined = Vec::new();
    for l in left {
        joined.extend(right.iter().copied().filter(|&r| l == r));
    }
    joined.sort_unstable();
    Json::object([("global_subjects", list(joined))])
}

fn star(projection: &Json, input: &Json) -> Json {
    let mut bytes = Vec::new();
    let segments = array(&input["segments"]);
    for (i, rows) in segments.iter().enumerate() {
        let mut fold = RdfFold::default();
        let ids = terms(&mut fold, projection);
        for row in array(rows) {
            fold.add_line(Line::Quad(triple(&ids, row), None)).unwrap();
        }
        let mut refs = ReferenceFold::default();
        if i + 1 == segments.len()
            && let Some(row) = input.get("hide_quad")
        {
            refs.add_suppression(Suppression::Quad(
                triple(&ids, row).map(ResolvedLeaf::Named),
                None,
            ))
            .unwrap();
        }
        let mut writer = SegmentWriter::new(bytes).unwrap();
        writer.add_rdf_with_references(&fold, &refs).unwrap();
        writer.add_commit().unwrap();
        bytes = writer.into_inner();
    }
    let ReadGraph::Second(graph) = read(&bytes, ReadCapacity::default()).unwrap() else {
        panic!("generation 2")
    };
    graph.require_current_registry().unwrap();
    assert!(graph.frame_failures.is_empty());
    let mut dictionary = RdfFold::default();
    let ids = terms(&mut dictionary, projection);
    let ranks: Vec<_> = ids
        .iter()
        .map(|&id| graph.rdf.find_term(dictionary.term(id).unwrap()))
        .collect();
    let predicates: Vec<_> = array(&input["predicates"])
        .iter()
        .map(|p| ranks[usize::try_from(uint(p) - 1).unwrap()].unwrap())
        .collect();
    let subjects = |visible| {
        list(ranks.iter().enumerate().filter_map(|(i, &subject)| {
            let s = subject?;
            predicates
                .iter()
                .all(|p| {
                    graph.rdf.lines().any(|line| {
                        matches!(line,Line::Quad([a,b,_],None) if a==s && b==*p)
                            && (!visible || !graph.references.visible.hides_line(line))
                    })
                })
                .then_some(i as u64 + 1)
        }))
    };
    if input.get("hide_quad").is_some() {
        Json::object([
            ("visible_subjects", subjects(true)),
            ("whole_subjects", subjects(false)),
        ])
    } else {
        Json::object([("subjects", subjects(false))])
    }
}

fn carriers(projection: &Json, input: &Json) -> Json {
    let mut fold = RdfFold::default();
    let ids = terms(&mut fold, projection);
    let quad = triple(&ids, &input["quad"]);
    let annotation = triple(&ids, &input["annotation"]);
    fold.add_line(Line::Quad(quad, None)).unwrap();
    fold.add_line(Line::Annotation(annotation, NonZeroU64::MIN, None))
        .unwrap();
    let mut refs = ReferenceFold::default();
    if input["hide_annotation"].as_bool().unwrap() {
        refs.add_suppression(Suppression::Annotation(
            annotation.map(ResolvedLeaf::Named),
            None,
        ))
        .unwrap();
    }
    let (source, _) = project(&fold, &refs, ProjectionVariant::Visible);
    let rows = source.import().lines().map(|line| {
        let Line::Quad(slots, None) = line else {
            panic!("expected a default quad")
        };
        let ranks = slots.map(|id| {
            ids.iter()
                .position(|&other| fold.term(other) == source.import().term(id))
                .unwrap() as u64
                + 1
        });
        list(ranks.into_iter().chain([0]))
    });
    Json::object([("visible_quads", Json::array(rows))])
}

fn equivalent(projection: &Json, input: &Json) -> Json {
    let counts = &input["annotation_counts"];
    let [(a, fold_a), (b, fold_b)] = [0, 1].map(|i| {
        let mut fold = RdfFold::default();
        let ids = terms(&mut fold, projection);
        let row = if input["same_quad"].as_bool().unwrap() {
            0
        } else {
            i
        };
        let slots = triple(&ids, &projection["quads"][row]);
        fold.add_line(Line::Annotation(
            slots,
            NonZeroU64::new(uint(&counts[i])).unwrap(),
            None,
        ))
        .unwrap();
        let mut refs = ReferenceFold::default();
        let symbol = if input["distinct_referents"].as_bool().unwrap() {
            i
        } else {
            0
        };
        refs.bindings.push(Binding {
            term: ResolvedLeaf::Named(slots[0]),
            referent: Referent::Frame([u8::try_from(symbol + 1).unwrap(); 32]),
        });
        project(&fold, &refs, ProjectionVariant::Whole)
    });
    Json::object([
        ("equal_projection", a.dataset_digest() == b.dataset_digest()),
        ("equal_fold", fold_a == fold_b),
    ])
}

pub(super) fn observe(projection: &Json, input: &Json) -> Json {
    if let Some(forward) = input.get("forward") {
        maps(input, forward)
    } else if input.get("member_local_to_global").is_some() {
        join(input)
    } else if input.get("segments").is_some() {
        star(projection, input)
    } else if input.get("annotation_counts").is_some() {
        equivalent(projection, input)
    } else {
        carriers(projection, input)
    }
}
