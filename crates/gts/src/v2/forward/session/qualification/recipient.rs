// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! P8 recipient visibility on the original selected source run.

use purrdf_core::canonical_labelling::{LabellingCapacity, Limit};

use super::{Frozen, Json, Selection, array, key_id, run_selection, text, uint};
use crate::v2::{
    Header, HeldKey, Item, Line, ReadGraph, ReadLimits, SignatureInputs, Term, read_with_inputs,
    sealing::{SealingInputs, SegmentInput},
    snapshot::{
        ProjectionError, ProjectionVariant, RecipientGrant, RecipientScope, RecipientSession,
        RecipientVisibility, SnapshotBounds, SnapshotProjection, SnapshotReader, may_disclose_to,
    },
};
use purrdf_hash::{hex, sha2::Sha256};

pub(super) const ENTRY: &str = "P8/snapshot-recipient/cases.json";

#[test]
#[ignore = "requires the authenticated external GTS suite and recipient job list"]
fn registry_three_recipient_observations() {
    run_selection(Selection::Recipient);
}

fn keys(materials: &Json, roles: &Json) -> SealingInputs {
    let held: Vec<_> = array(roles)
        .iter()
        .map(|role| {
            let record = &materials["segment_keys"][text(role)];
            (key_id(&record["id"]), key_id(&record["test_key"]))
        })
        .collect();
    let direct: Vec<_> = held
        .iter()
        .map(|(id, key)| SegmentInput { id: *id, key })
        .collect();
    SealingInputs::new(&direct, &[]).unwrap()
}

fn scope<'a>(materials: &Json, principal: &'a str, selector: &str) -> RecipientScope<'a> {
    RecipientScope {
        principal: principal.as_bytes(),
        history: key_id(&materials["history"]),
        state: key_id(&materials["source_selectors"][selector]),
        variant: ProjectionVariant::Visible,
        audience: key_id(&materials["audience"]),
        policy_generation: 1,
        source_key_generation: 1,
    }
}

fn source<'a>(
    frozen: &Frozen,
    credentials: &SealingInputs,
    selected: RecipientScope<'a>,
) -> Option<RecipientVisibility<'a>> {
    let bytes = frozen.bytes("P8/snapshot-recipient/source.bin");
    let ReadGraph::Second(graph) = read_with_inputs(
        &bytes,
        ReadLimits::default(),
        &SignatureInputs::default(),
        Some(credentials),
    )
    .unwrap() else {
        panic!("expected generation 2 source")
    };
    match RecipientVisibility::admit(
        &graph,
        selected,
        Limit::new(1 << 24),
        &mut LabellingCapacity::new(1 << 24, 1 << 26),
    ) {
        Ok(projection) => Some(projection),
        Err(ProjectionError::UnavailableState(_)) => None,
        Err(cause) => panic!("failed selected read: {cause}"),
    }
}

fn rows(projection: &SnapshotProjection) -> (Json, Json) {
    let rdf = projection.import();
    let mut subjects = Vec::new();
    let mut graphs = Vec::new();
    for line in rdf.lines() {
        let (id, names) = match line {
            Line::Quad([subject, _, _], None) => (subject, &mut subjects),
            Line::EmptyGraph(graph) => (graph, &mut graphs),
            _ => panic!("unexpected recipient source line"),
        };
        let Some(Term::Iri(iri)) = rdf.term(id) else {
            panic!("expected a named subject or graph")
        };
        names.push(iri.strip_prefix("https://example.org/").unwrap());
    }
    let sorted = |mut names: Vec<&str>| {
        names.sort_unstable();
        Json::array(names.into_iter().map(Json::from))
    };
    (sorted(subjects), sorted(graphs))
}

fn count(projection: &SnapshotProjection, subject: &str) -> u64 {
    let rdf = projection.import();
    let mut hits = 0;
    for line in rdf.lines() {
        if let Line::Quad([s, p, _], None) = line
            && let (Some(Term::Iri(name)), Some(Term::Iri(predicate))) = (rdf.term(s), rdf.term(p))
            && name.strip_prefix("https://example.org/") == Some(subject)
            && predicate == "https://example.org/p"
        {
            hits += 1;
        }
    }
    hits
}

fn publication(
    frozen: &Frozen,
    document: &Json,
    materials: &Json,
    case: &Json,
    cache: bool,
) -> Vec<(&'static str, Json)> {
    let principal = text(&case[0]);
    let authorized = |name: &str| {
        array(&document["release_policy"]["R"])
            .iter()
            .any(|p| text(p) == name)
    };
    let unavailable = || {
        vec![
            ("outcome", Json::from("unavailable")),
            ("count", Json::Null),
        ]
    };
    if !authorized(principal) {
        assert!(!cache);
        return unavailable();
    }
    let held = keys(materials, &document["keys"][principal]);
    let mut selected = scope(materials, principal, "final");
    if cache {
        selected.policy_generation = uint(&case[1]);
    }
    let Some(visibility) = source(frozen, &held, selected) else {
        assert!(!cache);
        return unavailable();
    };
    let file = frozen.bytes("P8/snapshot-recipient/publication.bin");
    let ReadGraph::Second(graph) = read_with_inputs(
        &file,
        ReadLimits::default(),
        &SignatureInputs::default(),
        Some(&held),
    )
    .unwrap() else {
        panic!("expected a generation 2 private publication")
    };
    graph.require_current_registry().unwrap();
    let header = Header::decode(Item::first(&file).unwrap().unwrap()).unwrap();
    let representation = Sha256::digest(&file);
    let issuer = key_id(&materials["certifier_key_id"]);
    let public = hex::decode(text(&materials["certifier_public_key"])).unwrap();
    let signatures = SignatureInputs::new(
        vec![issuer],
        vec![HeldKey {
            key_id: issuer,
            algorithm: crate::v2::signature::COMPOSITE,
            public_key: &public,
        }],
    );
    let grant = RecipientGrant {
        scope: selected,
        representation: &representation,
        header,
        key_generation: 1,
        issuer,
        families: &[0, 1, 2, 3, 4, 5],
        quad_count: 1,
        dataset: key_id(&materials["dataset_digest"]),
    };
    let packet = hex::decode(text(&materials["bootstrap"])).unwrap();
    let mut session = RecipientSession::new(
        grant,
        &packet,
        &held,
        &signatures,
        crate::v2::ReadWork::default(),
    )
    .unwrap();
    let bounds = SnapshotBounds {
        per_request: 16384,
        range_output: 16384,
        per_encoded_frame: 16384,
        per_frame: 16384,
        ..super::descriptors::BOUNDS
    };
    let fetch = |at, out: &mut [u8]| {
        let start = usize::try_from(at).unwrap();
        out.copy_from_slice(&file[start..start + out.len()]);
        Ok(Some(out.len()))
    };
    let mut reader = SnapshotReader::new(file.len() as u64, bounds, fetch);
    let projection = session
        .read_inline(&mut reader, Some(&grant), &visibility)
        .unwrap()
        .unwrap();
    assert_eq!(reader.traffic().requests, 4);
    if cache {
        let cold = reader.traffic();
        let next = text(&case[2]);
        let current = RecipientGrant {
            scope: RecipientScope {
                principal: next.as_bytes(),
                policy_generation: uint(&case[3]),
                ..selected
            },
            ..grant
        };
        let warm = session
            .read_inline(
                &mut reader,
                authorized(next).then_some(&current),
                &visibility,
            )
            .unwrap();
        assert_eq!(
            reader.traffic().requests,
            if warm.is_some() { 7 } else { 4 }
        );
        if warm.is_some() {
            // The last decode is the nested authority frame. A warm setup
            // still charges the sealed frames and their plaintext.
            let cost = reader.traffic().decoded - cold.decoded;
            for decoded in [cost - 1, cost] {
                let mut bounded = SnapshotReader::new(
                    file.len() as u64,
                    SnapshotBounds { decoded, ..bounds },
                    fetch,
                );
                let result = session.read_inline(&mut bounded, Some(&grant), &visibility);
                if decoded == cost {
                    assert!(result.unwrap().is_some());
                    assert_eq!(bounded.traffic().decoded, cost);
                } else {
                    let Err(crate::v2::snapshot::SnapshotError::PrivateBlock { location, cause }) =
                        result
                    else {
                        panic!("an incomplete query retains the authority pin")
                    };
                    assert_ne!(location.digest, [0; 32]);
                    assert!(matches!(
                        *cause,
                        crate::v2::snapshot::SnapshotError::Capacity
                    ));
                }
            }
        }
        return vec![("allowed", Json::from(warm.is_some()))];
    }
    let hits = count(projection, text(&case[1]));
    let outcome = if hits == 0 { "absent" } else { "exact" };
    vec![
        ("outcome", Json::from(outcome)),
        ("count", Json::from(hits)),
    ]
}

pub(super) fn observe(frozen: &Frozen, document: &Json, id: &str) -> Vec<(&'static str, Json)> {
    let (group, position) = id.split_once('#').unwrap().1.split_once('/').unwrap();
    let case = &array(&document[group])[position.parse::<usize>().unwrap()];
    let materials = frozen.description("P8/snapshot-recipient/materials.json");
    let credentials = |principal: &str| keys(&materials, &document["keys"][principal]);
    let allowed = match group {
        "private_queries" | "cache" => {
            return publication(frozen, document, &materials, case, group == "cache");
        }
        "source" => {
            let principal = text(&case[0]);
            let selected = scope(&materials, principal, text(&case[1]));
            let read = source(frozen, &credentials(principal), selected);
            let (subjects, graphs) = read
                .as_ref()
                .and_then(|r| r.projection(Some(selected)))
                .map_or((Json::Null, Json::Null), rows);
            return vec![("visible", subjects), ("suppressed", graphs)];
        }
        "output_candidates" => {
            let grants = |key: &str| {
                array(&document["release_policy"][key])
                    .iter()
                    .map(text)
                    .collect::<Vec<_>>()
            };
            may_disclose_to(&grants(text(&case[0])), &[&grants("A"), &grants("B")])
        }
        "visibility_reuse" => {
            let selected = scope(&materials, "reviewer", "final");
            let read = source(frozen, &credentials("reviewer"), selected).unwrap();
            let binding = |value: &Json, bound| match text(value) {
                "bound" => bound,
                "other" => [0; 32],
                _ => panic!("unexpected scope selector"),
            };
            let request = RecipientScope {
                history: binding(&case[2], selected.history),
                audience: binding(&case[3], selected.audience),
                policy_generation: uint(&case[4]),
                source_key_generation: uint(&case[5]),
                ..scope(&materials, "reviewer", text(&case[1]))
            };
            let grant = case[6].as_bool().unwrap().then_some(request);
            read.projection(grant).is_some()
        }
        _ => panic!("unknown recipient case"),
    };
    vec![("allowed", Json::from(allowed))]
}
