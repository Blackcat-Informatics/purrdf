// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! P10 section 7 supplies primitive scan observations. Intern each symbolic
//! term byte for byte in a common dictionary, including blank labels.

use super::{Json, array, key_id, text, uint};
use crate::v2::snapshot::native::{
    NativeAnswer, NativeAnswerGrade, NativeGraphScope, NativePattern, ScanEvidence,
    compound::{self, Count, Limits, Pattern, Refusal, Scan, ScanSource, Slot, Step, Witness},
};
use crate::v2::snapshot::{ProjectionVariant, SnapshotError};
use core::num::NonZeroU64;

pub(super) const ENTRY: &str = "P10/snapshot-query-evidence/cases.json";

fn source(binding: &Json) -> ScanSource {
    assert_eq!(text(&binding["hash_algorithm"]), "blake3_256");
    assert_eq!(text(&binding["audience"]), "public");
    assert_eq!(uint(&binding["law"]), 1);
    ScanSource {
        state: key_id(&binding["state"]),
        variant: match text(&binding["variant"]) {
            "visible" => ProjectionVariant::Visible,
            "whole" => ProjectionVariant::Whole,
            v => panic!("unknown projection {v}"),
        },
        dataset: key_id(&binding["dataset_digest"]),
        manifest: key_id(&binding["snapshot"]),
    }
}

fn rank(terms: &mut Vec<String>, term: &Json) -> u64 {
    if matches!(term, Json::Null) {
        return 0;
    }
    let name = text(term);
    if let Some(index) = terms.iter().position(|t| t == name) {
        return index as u64 + 1;
    }
    terms.push(name.to_owned());
    terms.len() as u64
}

fn slots<'a>(terms: &mut Vec<String>, pattern: &'a Json) -> [Slot<'a>; 4] {
    let fields = array(pattern);
    assert_eq!(fields.len(), 4);
    std::array::from_fn(|i| match &fields[i] {
        Json::Null => Slot::DefaultGraph,
        Json::String(s) if s.starts_with('?') => Slot::Variable(s),
        v => Slot::Term(NonZeroU64::new(rank(terms, v)).unwrap()),
    })
}

fn matches(slots: [Slot<'_>; 4], request: NativePattern) -> bool {
    let [s, p, o, g] = slots;
    let graph = match g {
        Slot::Variable(_) => NativeGraphScope::NamedOnly,
        Slot::DefaultGraph => NativeGraphScope::Default,
        Slot::Key(_) => return false,
        Slot::Term(t) => NativeGraphScope::Named(t),
    };
    graph == request.graph
        && [s, p, o].map(|s| if let Slot::Term(t) = s { Some(t) } else { None }) == request.slots
}

fn primitive(
    scan: &Json,
    scope: ScanSource,
    terms: &mut Vec<String>,
) -> Result<Scan, SnapshotError> {
    let input = &scan["result"];
    let grade = match text(&input["kind"]) {
        "exact" => NativeAnswerGrade::Exact,
        "absent" => NativeAnswerGrade::Absent,
        "incomplete" => NativeAnswerGrade::Incomplete,
        "unsupported" => {
            assert_eq!(text(&input["reason"]), "order");
            NativeAnswerGrade::UnsupportedOrder
        }
        "failed" => {
            assert_eq!(text(&input["reason"]), "identity");
            return Err(SnapshotError::Identity);
        }
        v => panic!("unknown scan {v}"),
    };
    let rows = input
        .get("rows")
        .map_or(&[][..], array)
        .iter()
        .map(|row| {
            let row = array(row);
            assert_eq!(row.len(), 4);
            std::array::from_fn(|i| rank(terms, &row[i]))
        })
        .collect();
    let mut evidence = ScanEvidence::default();
    for block in array(&input["evidence"]) {
        evidence.verified.push(if text(block) == "manifest" {
            scope.manifest
        } else {
            super::decisions::symbol(block).digest
        });
    }
    for missing in input.get("missing").map_or(&[][..], array) {
        assert_eq!(text(&missing["reason"]), "withheld");
        evidence
            .missing
            .push(crate::v2::snapshot::native::MissingSnapshotBlock {
                location: super::decisions::symbol(&missing["block"]),
                capacity: false,
            });
    }
    Ok(Scan::Native(NativeAnswer {
        grade,
        rows,
        evidence,
    }))
}

fn output(
    query: &Json,
    answer: Result<compound::Solutions<'_>, Refusal>,
    terms: &[String],
    names: &[&str],
) -> Json {
    let proof = |ids: &[usize]| Json::array(ids.iter().map(|&i| Json::from(names[i])));
    let mapping = |row: &Witness<'_>| {
        Json::object(row.values().iter().map(|&(k, v)| {
            (
                k,
                Json::from(terms[usize::try_from(v.get() - 1).unwrap()].as_str()),
            )
        }))
    };
    let mut fields = vec![("consulted", Json::array(names.iter().copied()))];
    let kind = match answer {
        Err(Refusal::Binding) => {
            fields.push(("reason", Json::from("binding")));
            "unsupported"
        }
        Err(Refusal::Unsupported(i)) => {
            fields.push(("scan", Json::from(names[i])));
            "unsupported"
        }
        Err(Refusal::Failed(i, SnapshotError::Identity)) => {
            fields.push(("scan", Json::from(names[i])));
            "failed"
        }
        Err(e) => panic!("unexpected refusal: {e}"),
        Ok(rows) => {
            let decision = if query.get("ask").is_some() {
                rows.ask().map(|(value, scans)| {
                    fields.push(("value", Json::Bool(value)));
                    scans
                })
            } else {
                if query.get("count").is_some() {
                    let (key, n) = match rows.count() {
                        Count::Exact(n) => ("count", n),
                        Count::LowerBound(n) => ("lower_bound", n),
                    };
                    fields.push((key, Json::from(n as u64)));
                } else if rows.deciding().is_some() {
                    fields.push(("solutions", Json::array(rows.rows().iter().map(mapping))));
                } else {
                    fields.push((
                        "witnesses",
                        Json::array(rows.rows().iter().map(|row| {
                            Json::object([
                                ("solution", mapping(row)),
                                ("proof", proof(row.proof())),
                            ])
                        })),
                    ));
                    if !rows.undecided().is_empty() {
                        fields.push((
                            "undecided",
                            Json::array(rows.undecided().iter().map(mapping)),
                        ));
                    }
                }
                rows.deciding()
            };
            if let Some(indices) = decision {
                fields.push(("decided_by", proof(indices)));
                "exact"
            } else {
                "incomplete"
            }
        }
    };
    fields.push(("kind", Json::from(kind)));
    Json::object(fields)
}

pub(super) fn observe(case: &Json, document: &Json) -> Json {
    let scans = case["scans"].as_object().unwrap();
    let input = &case["query"];
    let query = input
        .get("ask")
        .or_else(|| input.get("count"))
        .unwrap_or(input);
    let projection = query.get("project");
    let body = projection.unwrap_or(query);
    let mut terms = Vec::new();
    let binding = |s: &Json| source(&document["bindings"][text(&s["binding"])]);
    let pattern = |terms: &mut Vec<String>, name: &str| {
        let scan = &scans[name];
        Pattern {
            source: binding(scan),
            slots: slots(terms, &scan["pattern"]),
        }
    };
    let mut steps = Vec::new();
    let mut second = None;
    let (first, correlated) = if let Some(join) = body.get("join") {
        let [left, right] = array(join) else {
            panic!("binary join")
        };
        let name = text(&right["scan"]);
        second = Some(name);
        steps.push(Step::Join(pattern(&mut terms, name)));
        (text(&left["scan"]), false)
    } else if let Some(scan) = body.get("scan") {
        (text(scan), false)
    } else {
        let (kind, expr) = body.as_object().unwrap().iter().next().unwrap();
        let name = text(&expr["outer"]["scan"]);
        let inner = Pattern {
            source: binding(&scans[name]),
            slots: slots(&mut terms, &expr["inner"]),
        };
        steps.push(match kind.as_str() {
            "bind_join" => Step::Bind(inner),
            "exists" => Step::Exists(inner),
            "not_exists" => Step::NotExists(inner),
            _ => panic!("unknown operator {kind}"),
        });
        (name, true)
    };
    let distinct = |q: &Json| q.get("distinct").is_some_and(|d| d.as_bool() == Some(true));
    let vars: Vec<_> = query
        .get("vars")
        .map_or(&[][..], array)
        .iter()
        .map(text)
        .collect();
    if projection.is_some() {
        steps.push(Step::Project {
            variables: &vars,
            distinct: distinct(input) || distinct(query),
        });
    }
    let mut consulted = Vec::new();
    let start = pattern(&mut terms, first);
    let limits = Limits {
        rows: 1024,
        scans: 1024,
        pairs: 1024,
    };
    let result = compound::evaluate(start, &steps, limits, |step, request| {
        let name = if step == 0 {
            first
        } else if correlated {
            scans
                .iter()
                .find(|(key, scan)| {
                    key.as_str() != first && matches(slots(&mut terms, &scan["pattern"]), request)
                })
                .expect("substituted scan")
                .0
                .as_str()
        } else {
            second.unwrap()
        };
        let scan = &scans[name];
        assert!(matches(slots(&mut terms, &scan["pattern"]), request));
        let scope = binding(scan);
        if correlated {
            assert_eq!(scope, start.source);
        }
        consulted.push(name);
        primitive(scan, scope, &mut terms)
    });
    output(input, result, &terms, &consulted)
}
