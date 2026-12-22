// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! P10 authority operations over detached manifests and committed signed ranges.
//! State identifiers are independent inputs. These checks never import a source file.

use std::collections::BTreeMap;

use super::{Frozen, Json, array, digest, discovery, key_id, text, uint};
use crate::v2::{
    FileEnd, Header, Item, ReadCapacity, ReadGraph, SignatureInputs, read_with_signature_inputs,
    snapshot::{
        AuthorityRejection, CheckpointGrant, Derivation, Freshness, ManifestIntegrity,
        authority_tests::{checked_manifest, envelope, frame, with_keys, with_selection},
        check_derivation, check_freshness,
    },
};

pub(super) const ENTRY: &str = "P10/snapshot-authority/cases.json";
pub(super) const INVOCATIONS: &str = "P10/snapshot-query-evidence/invocations.json";

#[test]
#[ignore = "requires authenticated P10 authority, invocation and discovery jobs"]
fn registry_three_authority_observations() {
    super::run_selection(super::Selection::Authority);
}

// Authenticate the fixtures once, outside the measured operations. Keep only
// the requested range of each layout. Delegation must not inspect a data page.
pub(super) struct Inputs {
    materials: Json,
    manifests: BTreeMap<String, Vec<u8>>,
    segments: BTreeMap<String, Vec<u8>>,
}

impl Inputs {
    pub(super) fn load(frozen: &Frozen) -> Self {
        let materials = frozen.description("P10/snapshot-authority/materials.json");
        let manifests = materials["snapshots"]
            .as_object()
            .unwrap()
            .iter()
            .filter_map(|(name, item)| {
                manifest_range(frozen, item).map(|bytes| (name.clone(), bytes))
            })
            .collect();
        let segments = with_keys(&materials, |keys| {
            materials["envelopes"]
                .as_object()
                .unwrap()
                .iter()
                .map(|(name, record)| {
                    let length = uint(&record["authority_length"]);
                    assert!(length <= uint(&materials["capacity"]["authority_frame_bytes"]));
                    let bytes = envelope(&materials, name);
                    check_segment(&materials, record, &bytes, keys);
                    (name.clone(), bytes)
                })
                .collect()
        });
        Self {
            materials,
            manifests,
            segments,
        }
    }
}

fn check_segment(v: &Json, record: &Json, bytes: &[u8], keys: &SignatureInputs<'_>) {
    let ReadGraph::Second(graph) =
        read_with_signature_inputs(bytes, ReadCapacity::default(), keys).unwrap()
    else {
        panic!("expected a generation 2 authority segment")
    };
    graph.require_current_registry().unwrap();
    assert_eq!(graph.end, FileEnd::AtValidCommit);
    let proof = frame(bytes);
    let start = usize::try_from(uint(&record["authority_offset"])).unwrap();
    let length = usize::try_from(uint(&record["authority_length"])).unwrap();
    assert_eq!(proof.bytes, &bytes[start..start + length]);

    let mut direct = graph
        .signatures
        .iter()
        .filter(|s| s.offset == start)
        .flat_map(|s| &s.checks);
    let signature = direct.next().expect("direct authority signature");
    assert!(direct.next().is_none());
    assert!(signature.authenticated);
    assert_eq!(
        signature.key_id,
        key_id(&v["key_ids"][text(&record["key"])])
    );
}

fn manifest_range(frozen: &Frozen, item: &Json) -> Option<Vec<u8>> {
    let name = item["file"].as_str()?;
    let path = name.strip_prefix("../snapshot-native-layout/").map_or_else(
        || format!("P10/snapshot-authority/{name}"),
        |n| format!("P10/snapshot-native-layout/{n}"),
    );
    let data = frozen.bytes(&path);
    let offset = item.get("available_from").map_or(0, uint);
    if offset == 0 {
        // These layouts have a single opener followed only by ordinary
        // frames. Delimit the frames without decoding any page payload.
        let first = Item::first(&data).unwrap().unwrap();
        let header = Header::decode(first).unwrap();
        assert_eq!(header.registry_version().get(), crate::v2::REGISTRY_VERSION);
        let mut rest = &data[first.bytes().len()..];
        while !rest.is_empty() {
            let item = Item::first(rest).unwrap().unwrap();
            assert!(item.frame().unwrap().is_some());
            rest = &rest[item.bytes().len()..];
        }
    }
    let start = usize::try_from(uint(&item["manifest_offset"]) - offset).unwrap();
    let length = usize::try_from(uint(&item["manifest_length"])).unwrap();
    Some(data[start..start + length].to_vec())
}

type Fields = Vec<(&'static str, Json)>;

fn claim(inputs: &Inputs, keys: &SignatureInputs<'_>, row: &Json) -> Fields {
    let v = &inputs.materials;
    assert_eq!(row[3], Json::Bool(false));
    let item = &v["snapshots"][text(&row[1])];
    let limit = uint(&v["capacity"]["manifest_bytes"]);
    let raw = inputs
        .manifests
        .get(text(&row[1]))
        .map(|range| checked_manifest(range, limit));
    let proof = row[2].as_str().map(|name| frame(&inputs.segments[name]));
    let (integrity, derivation, reason) =
        with_selection(v, item, raw.as_deref(), |selected, grants| {
            let result = check_derivation(
                selected,
                raw.as_deref(),
                usize::try_from(limit).unwrap(),
                proof,
                keys,
                grants,
                None,
            )
            .unwrap();
            match (result.integrity, result.derivation) {
                (ManifestIntegrity::Missing, Derivation::Unestablished) => {
                    ("unavailable", "unestablished", "manifest_unavailable")
                }
                (ManifestIntegrity::Mismatch, Derivation::Unestablished) => {
                    ("mismatch", "unestablished", "manifest_identity")
                }
                (ManifestIntegrity::Verified, Derivation::Attested(_)) => {
                    ("verified", "attested", "delegated")
                }
                (ManifestIntegrity::Verified, Derivation::Unestablished) => {
                    ("verified", "unestablished", "no_attestation")
                }
                (ManifestIntegrity::Verified, Derivation::Rejected(AuthorityRejection::Grant)) => {
                    ("verified", "unestablished", "unauthorized_certifier")
                }
                (
                    ManifestIntegrity::Verified,
                    Derivation::Rejected(
                        AuthorityRejection::Binding
                        | AuthorityRejection::Purpose
                        | AuthorityRejection::RoleOrRevision
                        | AuthorityRejection::Wire(_),
                    ),
                ) => ("verified", "unestablished", "statement_mismatch"),
                other => panic!("unexpected delegation result {other:?}"),
            }
        });
    vec![
        ("integrity", Json::from(integrity)),
        ("derivation", Json::from(derivation)),
        ("reason", Json::from(reason)),
    ]
}

fn checkpoint(inputs: &Inputs, keys: &SignatureInputs<'_>, row: &Json) -> Fields {
    let v = &inputs.materials;
    let history = key_id(&v["history"]);
    let state = match text(&row[1]) {
        "base" => key_id(&v["source_state"]),
        "later" => key_id(&v["later_state"]),
        name => panic!("unknown state {name}"),
    };
    let grants: Vec<_> = array(&v["release_grants"])
        .iter()
        .map(|role| CheckpointGrant {
            history,
            signer: key_id(&v["key_ids"][text(role)]),
        })
        .collect();
    let records = array(&row[3]);
    let selector = row[2].as_u64();
    let capacity = usize::try_from(uint(&v["capacity"]["checkpoints"])).unwrap();
    let proofs = if selector.is_some() {
        assert!(records.len() <= capacity);
        records
            .iter()
            .map(|n| frame(&inputs.segments[text(n)]))
            .collect()
    } else {
        Vec::new()
    };
    let result =
        check_freshness(&history, &state, selector, &proofs, capacity, keys, &grants).unwrap();
    let (freshness, reason) = match result {
        Freshness::Current => ("current", "selected_state"),
        Freshness::Historical => ("historical", "earlier_release"),
        Freshness::DifferentState => ("different_state", "different_selected_state"),
        Freshness::NoReleaseSelector => ("unavailable", "no_release_selector"),
        Freshness::NoAuthorizedCheckpoint => ("unavailable", "no_authorized_checkpoint"),
        Freshness::ConflictingCheckpoints => ("conflict", "conflicting_checkpoints"),
        Freshness::SupersededSelector => ("conflict", "superseded_selector"),
        Freshness::CheckpointCapacity => panic!("checkpoint capacity"),
    };
    vec![
        ("freshness", Json::from(freshness)),
        ("reason", Json::from(reason)),
    ]
}

fn named<'a>(cases: &'a Json, group: &str, label: &str) -> &'a Json {
    array(&cases[group])
        .iter()
        .find(|r| text(&r[0]) == label)
        .unwrap()
}

fn invocation(cases: &Json, group: &str, label: &str, inputs: &Json) {
    let row = named(cases, group, label);
    match group {
        "derivations" => {
            assert_eq!(inputs["snapshot"], row[1]);
            assert_eq!(inputs["attestation"], row[2]);
            assert_eq!(inputs["request_local_check"], row[3]);
        }
        "checkpoints" => {
            assert_eq!(inputs["state"], row[1]);
            assert_eq!(inputs["selected_release"], row[2]);
            assert_eq!(inputs["records"], row[3]);
        }
        "combined" => {
            assert_eq!(
                text(&inputs["derivation"]),
                format!("derivations/{}", text(&row[1]))
            );
            assert_eq!(
                text(&inputs["checkpoint"]),
                format!("checkpoints/{}", text(&row[2]))
            );
        }
        _ => panic!("unknown authority invocation"),
    }
}

// Only standalone delegations and checkpoint selections can run without
// the original source reconstruction. Publication discovery has a separate input.
pub(super) fn observe(
    inputs: &Inputs,
    frozen: &Frozen,
    job: &Json,
    document: &Json,
) -> Option<Fields> {
    let (entry, index) = text(&job["id"]).split_once('#').unwrap();
    if entry == discovery::ENTRY {
        return discovery::observe(frozen, index, document).map(|field| vec![field]);
    }
    let linked;
    let (group, row, cases) = if entry == ENTRY {
        let (group, position) = index.split_once('/').unwrap();
        let cases = &document["cases"];
        (
            group,
            &cases[group][position.parse::<usize>().unwrap()],
            cases,
        )
    } else {
        assert_eq!(entry, INVOCATIONS);
        let case = &document["cases"][index.parse::<usize>().unwrap()];
        if text(&case["source"]) == "snapshot-publication/discovery.json" {
            return discovery::invocation(frozen, job, case)
                .map(|result| vec![("expected", result)]);
        }
        assert_eq!(text(&case["source"]), "snapshot-authority/cases.json");
        assert_eq!(text(&job["references"]["source"]), ENTRY);
        let data = frozen.bytes(ENTRY);
        assert_eq!(digest(&data), text(&case["source_sha256"]));
        linked = super::json::read_slice(&data, super::json::Limits::DEFAULT).unwrap();
        let cases = &linked["cases"];
        let (group, label) = text(&case["row"]).split_once('/').unwrap();
        invocation(cases, group, label, &case["inputs"]);
        (group, named(cases, group, label), cases)
    };
    let derivation = match group {
        "derivations" => Some(row),
        "combined" => Some(named(cases, "derivations", text(&row[1]))),
        "checkpoints" => None,
        _ => panic!("unknown authority group"),
    };
    if derivation.is_some_and(|d| d[3].as_bool().unwrap()) {
        return None;
    }
    let fields = with_keys(&inputs.materials, |keys| match group {
        "derivations" => claim(inputs, keys, row),
        "checkpoints" => checkpoint(inputs, keys, row),
        "combined" => {
            let cp = named(cases, "checkpoints", text(&row[2]));
            assert_eq!(text(&cp[1]), "base");
            claim(inputs, keys, derivation.unwrap())
                .into_iter()
                .chain(checkpoint(inputs, keys, cp))
                .filter(|(field, _)| *field != "reason")
                .collect()
        }
        _ => unreachable!(),
    });
    if entry == INVOCATIONS {
        let result = Json::object(fields);
        let case = &document["cases"][index.parse::<usize>().unwrap()];
        assert_eq!(result, case["expected"], "{index}");
        Some(vec![("expected", result)])
    } else {
        let start = if group == "combined" { 3 } else { 4 };
        for (i, (_, value)) in fields.iter().enumerate() {
            assert_eq!(*value, row[start + i], "{group}/{index}");
        }
        Some(fields)
    }
}
