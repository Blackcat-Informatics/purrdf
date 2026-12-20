// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! P7 §3.9d ordered probes and exact joined offsets.

use std::num::NonZeroUsize;

use super::{
    Json, Path, Sha256, array, digest, held_fields, hex, limits, load_json, signature_inputs,
    strings, text, uint, whole,
};
use crate::v2::frame::BODY_BYTES;
use crate::v2::{
    PackMember, ReadLimits, SegmentWriter, SignatureInputs, SubstringPlanBatchError,
    SubstringProbe, SubstringTarget, WholeSubstringRead,
};

pub(super) const ENTRY: &str = "P5/collection-search.json";

fn offsets(
    read: &WholeSubstringRead<'_>,
    targets: &[SubstringTarget],
    audience: &[u8],
    literal: &[u8],
    independent: bool,
) -> Option<Json> {
    let width = if independent { 1 } else { targets.len() };
    let mut hits = Vec::new();
    for stream in targets.chunks(width) {
        read.search_joined(stream, audience, literal, |at| {
            hits.push(Json::from(u64::try_from(at).unwrap()));
        })
        .unwrap()?;
    }
    Some(Json::array(hits))
}

// A null body is a requested occurrence outside the available pack.
// Keep the gap in stream order even when adjacent units exclude the literal.
fn inline(input: &Json, literal: &[u8]) -> Json {
    let bodies: Vec<_> = array(&input["unit_hex"])
        .iter()
        .map(|body| match body {
            Json::Null => None,
            value => Some(hex::decode(text(value)).unwrap()),
        })
        .collect();
    let members: Vec<_> = bodies
        .iter()
        .filter_map(Option::as_deref)
        .map(PackMember::Chunk)
        .collect();
    let length = bodies.iter().flatten().map(Vec::len).sum();
    let mut writer = SegmentWriter::new_structural_indexed(Vec::new()).unwrap();
    writer
        .add_pack(&members, NonZeroUsize::new(length).unwrap())
        .unwrap();
    writer.add_commit().unwrap();
    let bytes = writer.into_inner();
    let audience = Sha256::digest(&bytes);
    let read = WholeSubstringRead::read(
        &bytes,
        ReadLimits::default(),
        &SignatureInputs::default(),
        &audience,
    )
    .unwrap();
    let units: Vec<_> = read.occurrences(&audience).collect();
    assert_eq!(units.len(), members.len());
    let unavailable = SubstringTarget {
        member: Some(units.len() as u64),
        ..units[0]
    };
    let mut available = units.into_iter();
    let targets: Vec<_> = bodies
        .iter()
        .map(|body| match body {
            None => unavailable,
            Some(body) => {
                let unit = available.next().unwrap();
                assert_eq!(unit.name, crate::v2::ValueName::of(body));
                unit
            }
        })
        .collect();
    let independent = input
        .get("independent_streams")
        .is_some_and(|v| v.as_bool() == Some(true));
    match offsets(&read, &targets, &audience, literal, independent) {
        Some(hits) => Json::object([("offsets", hits)]),
        None => Json::object([("coverage", Json::from("incomplete"))]),
    }
}

fn ordered(root: &Path, input: &Json, literal: &[u8]) -> Json {
    let description = load_json(&root.join(strings::ENTRY));
    let source = array(&description["cases"])
        .iter()
        .find(|source| source["label"] == input["source_case"])
        .unwrap();
    let bytes = whole::input(root, &format!("P5/{}", text(&source["input_file"])));
    // The named source is separate from the collection job's primary input.
    assert_eq!(
        digest(&bytes),
        "ea14f3aa68a7bb50e410f500de46e0cd9db690aa0fa40376118b61bf37aa4d61"
    );
    let audience = Sha256::digest(&bytes);
    let keys = &source["read"];
    assert_eq!(uint(&keys["registry_version"]), crate::v2::REGISTRY_VERSION);
    let held: Vec<_> = array(&keys["held_keys"])
        .iter()
        .map(|key| hex::decode(text(held_fields(key)[2])).unwrap())
        .collect();
    let (second_generation, work, labelling) = limits(&source["capacity"]);
    let limits = ReadLimits {
        second_generation,
        work,
        labelling: Some(labelling),
        ..ReadLimits::default()
    };
    let read = WholeSubstringRead::read(&bytes, limits, &signature_inputs(keys, &held), &audience)
        .unwrap();
    let probe_limit = uint(&input["probe_limit"]);
    let probes: Vec<_> = array(&input["positions"])
        .iter()
        .map(|at| SubstringProbe {
            target: read
                .occurrences(&audience)
                .find(|target| target.position == uint(at))
                .unwrap(),
            probe_limit,
        })
        .collect();
    let limit = uint(&input["output_limit"]);
    let start = BODY_BYTES.get();
    let result = read.probe_plans(&probes, &audience, literal, limit);
    assert_eq!(BODY_BYTES.get(), start);
    let batch = match result {
        Ok(plans) => plans,
        Err(SubstringPlanBatchError::OutputLimit {
            attempted,
            limit: bound,
        }) => {
            assert_eq!(bound, limit);
            assert!(attempted > u128::from(limit));
            return Json::object([
                ("outcome", Json::from("limit")),
                ("returned_plans", Json::from(0_u64)),
            ]);
        }
        Err(error) => panic!("unexpected batch refusal {error:?}"),
    };
    assert_eq!(batch.len(), probes.len());
    let mut targets = Vec::new();
    let plans = Json::array(batch.into_iter().zip(probes).map(|(plan, probe)| {
        targets.push(probe.target);
        let before = BODY_BYTES.get();
        let direct = read.probe(probe.target, &audience, literal, probe.probe_limit);
        assert_eq!(plan, direct);
        strings::record(literal, probe.probe_limit, plan, BODY_BYTES.get() - before)
    }));
    let hits = offsets(&read, &targets, &audience, literal, false).unwrap();
    Json::object([("plans", plans), ("offsets", hits)])
}

pub(super) fn observe(root: &Path, case: &Json) -> Json {
    let input = &case["input"];
    let literal = hex::decode(text(&input["literal_hex"])).unwrap();
    if input.get("source_case").is_some() {
        ordered(root, input, &literal)
    } else {
        inline(input, &literal)
    }
}
