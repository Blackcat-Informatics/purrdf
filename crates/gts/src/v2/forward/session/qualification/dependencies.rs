// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Dependency order in P3 terms, suppression, state replay and P4 rebuilds.

use super::{Json, array, graph, hex, registry, storage, text};
use crate::v2::{
    FrameType, Item, Line, LinkState, RdfGraph, ReadFailure, RebuildResult, RebuildState, Term,
    ValueName, references::StateResolution,
};

fn document(job: &Json) -> &str {
    text(&job["id"])
        .split_once(".json#")
        .map_or("", |(name, _)| name)
}

pub(super) fn requested(job: &Json) -> bool {
    matches!(array(&job["fields"]), [a,b] if text(a)=="read_result" && text(b)=="result")
        && matches!(
            document(job),
            "P3/deltas-value-dependency"
                | "P3/state-rebuild-refused-capacity"
                | "P3/state-same-name-order-free"
                | "P3/state-signature-clean"
                | "P3/suppress-value-segment-order"
                | "P3/terms-literal-ref-value-after"
                | "P4/blob-name"
                | "P4/blobset-record-lines"
                | "P4/rebuild-incomplete-no-output"
                | "P4/rebuild-unit-after-recipe"
                | "P4/rebuild-unit-after-value"
        )
}

fn one<T>(items: &[T]) -> &T {
    let [item] = items else {
        panic!("expected one entry, found {}", items.len())
    };
    item
}

fn rebuild(result: &RebuildResult) -> Json {
    Json::from(match result.state {
        RebuildState::Verified => "verified",
        RebuildState::MissingUnit | RebuildState::BlobLength | RebuildState::BlobDigest => {
            "incomplete"
        }
        RebuildState::Refused { .. } => "refused",
    })
}

fn readable(read: &RdfGraph<'_>) -> bool {
    let value_missing = read.frame_failures.iter().any(|failure| {
        matches!(&failure.failure, ReadFailure::Definitions(defs) if !defs.missing_values.is_empty())
    });
    let literal = read
        .rdf
        .terms()
        .any(|term| matches!(term, Term::Typed { .. }));
    assert_ne!(
        literal, value_missing,
        "one literal reference in the supplied terms"
    );
    literal
}

fn dependency(read: &RdfGraph<'_>, example: &str) -> Json {
    let resolved = readable(read);
    let held = read
        .frame_failures
        .iter()
        .any(|failure| matches!(&failure.failure, ReadFailure::Rows(rows) if rows.opaque_term));
    assert_eq!(held, read.rdf.has_held_rows());
    assert_ne!(held, resolved);
    let mut lines = read.rdf.lines();
    let line = lines.next();
    assert!(lines.next().is_none());
    assert_eq!(line.is_some(), resolved);
    match example {
        "P3/deltas-value-dependency" => {
            if let Some(Line::Quad([s, p, o], None)) = line {
                let Term::Typed { lexical, .. } = read.rdf.term(o).unwrap() else {
                    panic!("literal reference")
                };
                let [s, p] = [s, p].map(|id| super::folds::short(read, id));
                return Json::object([(
                    "lines",
                    Json::array([Json::String(format!(
                        "quad({s}, {p}, literal_ref {lexical})"
                    ))]),
                )]);
            }
            assert!(held);
            // The reference in the third slot is unresolved. The two IRI
            // slots remain readable in this single three-IRI dictionary.
            let mut iris = read.rdf.terms().filter_map(|term| match term {
                Term::Iri(s) => Some(s.strip_prefix("http://e/").unwrap_or(s)),
                _ => None,
            });
            let s = iris.next().unwrap();
            let p = iris.next().unwrap();
            let terms = read
                .frame_wire
                .iter()
                .find(|f| f.frame_type == Some(FrameType::Terms as u64))
                .unwrap();
            let at = if read.segment_durability.len() > 1 {
                format!(" of segment {}", terms.segment)
            } else {
                String::new()
            };
            Json::object([
                ("lines", Json::array(std::iter::empty::<Json>())),
                (
                    "held",
                    Json::array([Json::String(format!("quad({s}, {p}, literal_ref)"))]),
                ),
                (
                    "findings",
                    Json::array([
                        Json::String(format!("missing_dependency/value at the terms frame{at}")),
                        Json::from("opaque_term at its quads frame"),
                    ]),
                ),
            ])
        }
        "P3/suppress-value-segment-order" => {
            let opaque_entry = read.reference_findings.iter().any(|r| r.opaque_term);
            assert_eq!(opaque_entry, held);
            if let Some(line) = line {
                Json::object([
                    ("term", Json::from("readable")),
                    (
                        "line",
                        Json::from(if read.references.visible.hides_line(line) {
                            "hidden"
                        } else {
                            "visible"
                        }),
                    ),
                ])
            } else {
                assert!(read.references.suppressions.is_empty());
                Json::object([
                    ("term", Json::from("unreadable")),
                    ("missing_dependency", Json::from("value")),
                    ("row_and_entry", Json::from("held")),
                    ("hidden", Json::from("nothing")),
                ])
            }
        }
        "P3/terms-literal-ref-value-after" => {
            if resolved {
                assert!(read.frame_failures.is_empty());
                Json::object([
                    ("terms", Json::from("readable")),
                    ("findings", Json::from("none")),
                ])
            } else {
                let labels = read
                    .read_labelling()
                    .unwrap()
                    .file
                    .as_ref()
                    .unwrap()
                    .as_ref()
                    .unwrap();
                let value = one(&read.rebuilds);
                assert!(value.is_value);
                Json::object([
                    ("missing_dependency", Json::from("value at the terms frame")),
                    ("opaque_term", Json::from("at the frame of the row")),
                    ("value_rebuild", rebuild(value)),
                    (
                        "content_digest",
                        Json::from(if labels.content_digest.is_some() {
                            "present"
                        } else {
                            "absent"
                        }),
                    ),
                ])
            }
        }
        _ => unreachable!(),
    }
}

pub(super) fn first_commit(read: &RdfGraph<'_>, input: &[u8]) -> ([u8; 32], usize) {
    let frame = read
        .frame_wire
        .iter()
        .find(|f| f.frame_type == Some(FrameType::Commit as u64))
        .unwrap();
    assert_eq!(frame.link, LinkState::Linked);
    let item = Item::first(&input[frame.offset..]).unwrap().unwrap();
    let id = item.frame().unwrap().unwrap().stored_identifier().unwrap();
    (id, frame.offset + frame.length)
}

fn named_segment(read: &RdfGraph<'_>, id: &[u8; 32]) -> Json {
    let StateResolution::Named(state) = read.state_resolution(id) else {
        panic!("no named state")
    };
    let replay = read.read_state(id).unwrap().unwrap();
    assert_eq!(replay.blobs.len(), 1);
    Json::from(state.location.commit.segment)
}

fn both_orders(read: &RdfGraph<'_>, case: &Json, input: &[u8]) -> Json {
    let (id, end) = first_commit(read, input);
    let (first, second) = input.split_at(end);
    let reversed = [second, first].concat();
    let current = named_segment(read, &id);
    let other = registry::with_read(case, &reversed, |file| {
        let reversed_read = graph(file);
        assert_eq!(first_commit(reversed_read, &reversed).0, id);
        named_segment(reversed_read, &id)
    })
    .unwrap();
    // Only the changed segment carries an invalid signature list.
    let fault = one(&read.frame_wire_findings);
    assert!(fault.malformed.is_some());
    let (control, changed) = match fault.segment {
        0 => (other, current),
        1 => (current, other),
        _ => panic!("two segments"),
    };
    Json::object([("control-first", control), ("changed-first", changed)])
}

fn state_report(read: &RdfGraph<'_>, id: &[u8; 32]) -> Json {
    let named = match read.state_resolution(id) {
        StateResolution::Named(_) => true,
        StateResolution::Unavailable => false,
        StateResolution::Missing => panic!("missing commit"),
    };
    assert_eq!(read.read_state(id).unwrap().is_some(), named);
    let values = Json::array(read.rebuilds.iter().map(|entry| {
        Json::array([
            entry.member.map_or(Json::Null, |i| Json::from(i as u64)),
            Json::array([rebuild(entry)]),
        ])
    }));
    Json::object([
        (
            "outcome",
            Json::from(if named { "named" } else { "unavailable" }),
        ),
        ("rebuilds", Json::array([values])),
    ])
}

fn both_capacities(read: &RdfGraph<'_>, case: &Json, input: &[u8]) -> Json {
    let [below, above] = array(&case["capacities_read"]) else {
        panic!("two rebuild grants")
    };
    assert_eq!(&case["capacity"], below);
    let (id, _) = first_commit(read, input);
    let mut higher = case.clone();
    higher["capacity"] = above.clone();
    let other = registry::with_read(&higher, input, |file| state_report(graph(file), &id)).unwrap();
    Json::object([("below", state_report(read, &id)), ("above", other)])
}

fn blob_names(read: &RdfGraph<'_>) -> Json {
    let name = |kind: &str, value: ValueName| {
        Json::array([
            Json::from(kind),
            Json::array([
                Json::from(crate::v2::BLAKE3_256),
                Json::String(hex::encode(&value.digest)),
            ]),
        ])
    };
    let mut values = Vec::new();
    for frame in &read.frame_wire {
        match frame.frame_type {
            Some(t) if t == FrameType::Blob as u64 => {
                let blob = read
                    .blobs
                    .iter()
                    .find(|blob| blob.offset == frame.offset)
                    .unwrap();
                values.push(name("blob", blob.name));
            }
            Some(t) if t == FrameType::Recipe as u64 => {
                let recipe = read
                    .rebuilds
                    .iter()
                    .find(|r| r.offset == frame.offset && !r.is_value)
                    .unwrap();
                values.push(name("recipe", recipe.name));
            }
            Some(t) if t == FrameType::External as u64 => {
                let ext = read
                    .external_blobs
                    .iter()
                    .find(|b| b.offset == frame.offset)
                    .unwrap();
                values.push(name("external", ext.name));
            }
            _ => {}
        }
    }
    Json::object([("names", Json::array(values))])
}

fn incomplete(read: &RdfGraph<'_>) -> Json {
    let recipe = one(&read.rebuilds);
    assert!(!recipe.is_value);
    let declaration = one(&read.blob_set);
    assert!(declaration.present && declaration.name == recipe.name);
    let bytes = read.blobs.iter().find(|blob| blob.name == recipe.name);
    Json::object([
        ("state", rebuild(recipe)),
        (
            "output",
            bytes.map_or(Json::Null, |blob| Json::String(hex::encode(&blob.bytes))),
        ),
        (
            "name_state",
            Json::from(if bytes.is_none() {
                "incomplete"
            } else {
                "verified"
            }),
        ),
    ])
}

fn recipe_check(read: &RdfGraph<'_>) -> Json {
    let recipe = one(&read.rebuilds);
    assert!(!recipe.is_value);
    let mut fields = vec![("recipe", rebuild(recipe))];
    if recipe.member.is_some() {
        assert!(
            read.frame_wire
                .iter()
                .any(|f| f.offset == recipe.offset && f.frame_type == Some(FrameType::Pack as u64))
        );
        assert!(
            !read
                .frame_wire
                .iter()
                .any(|f| f.frame_type == Some(FrameType::Chunk as u64))
        );
        fields.push(("note",Json::from("the recipe and the units are members of one pack: the unit and the declaration may be members of one pack")));
    }
    Json::object(fields)
}

pub(super) fn observe(job: &Json, case: &Json, input: &[u8]) -> Vec<(&'static str, Json)> {
    registry::with_read(case, input, |file| {
        let read = graph(file);
        let result = match document(job) {
            "P3/state-rebuild-refused-capacity" => both_capacities(read, case, input),
            "P3/state-same-name-order-free" => both_orders(read, case, input),
            "P3/state-signature-clean" => {
                let (id, _) = first_commit(read, input);
                assert!(read.read_state(&id).unwrap().is_some());
                Json::object([("identifier", Json::String(hex::encode(&id)))])
            }
            "P4/blob-name" => blob_names(read),
            "P4/blobset-record-lines" => {
                Json::object([("records", storage::blob_declaration_lines(read))])
            }
            "P4/rebuild-incomplete-no-output" => incomplete(read),
            "P4/rebuild-unit-after-recipe" => recipe_check(read),
            "P4/rebuild-unit-after-value" => Json::object([(
                "term",
                Json::from(if readable(read) {
                    "readable"
                } else {
                    "unreadable"
                }),
            )]),
            example => dependency(read, example),
        };
        let mut wire = Vec::new();
        file.write_read_result(&mut wire, |_| panic!("generation 1"))
            .unwrap();
        vec![
            ("read_result", Json::String(hex::encode(&wire))),
            ("result", result),
        ]
    })
    .unwrap()
}
