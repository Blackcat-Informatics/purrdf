// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use core::num::NonZeroUsize;

use purrdf_lex::json;

use super::{substring_fixture, substring_plan, writer};

/// Compare joined streaming, exhaustive offsets and private boundary bytes
/// on the frozen collection streams and independently searched pack members.
#[test]
fn whole_joined_substrings_follow_frozen_collection_streams() {
    use purrdf_gts::v2::{
        FrameCompression, PackMember, ReadLimits, SignatureInputs, SubstringTarget, ValueName,
        WholeSubstringRead,
    };

    let manifest = json::read(include_str!("../fixtures/v2/P5/collection-search.json")).unwrap();
    let audience = b"attachments";
    let mut cases = 0;
    for case in manifest["cases"].as_array().unwrap() {
        let label = case["label"].as_str().unwrap();
        let input = &case["input"];
        let Some(values) = input.get("unit_hex").and_then(json::Value::as_array) else {
            continue;
        };
        let bodies: Vec<_> = values
            .iter()
            .map(|value| match value {
                json::Value::Null => None,
                value => Some(purrdf_hash::hex::decode(value.as_str().unwrap()).unwrap()),
            })
            .collect();
        let literal = purrdf_hash::hex::decode(input["literal_hex"].as_str().unwrap()).unwrap();
        assert!(!literal.is_empty(), "{label}");
        let members: Vec<_> = bodies
            .iter()
            .filter_map(Option::as_deref)
            .map(PackMember::Chunk)
            .collect();
        let payload_bytes = bodies.iter().flatten().map(Vec::len).sum();
        let mut writer = writer(0).compressed(FrameCompression::level(3).unwrap());
        writer
            .add_pack(&members, NonZeroUsize::new(payload_bytes).unwrap())
            .unwrap();
        writer.add_commit().unwrap();
        let file = writer.into_inner();
        let checked = WholeSubstringRead::read(
            &file,
            ReadLimits::default(),
            &SignatureInputs::default(),
            audience,
        )
        .unwrap();
        let mut available = checked.occurrences(audience);
        let first = available.next().unwrap();
        let mut available = std::iter::once(first).chain(available);
        let missing = SubstringTarget {
            member: Some(members.len() as u64),
            ..first
        };
        let targets: Vec<_> = bodies
            .iter()
            .map(|body| {
                let Some(body) = body else { return missing };
                let target = available.next().unwrap();
                assert_eq!(target.name, ValueName::of(body), "{label}");
                target
            })
            .collect();
        assert!(available.next().is_none(), "{label}");

        let stream_len = if input
            .get("independent_streams")
            .and_then(json::Value::as_bool)
            .unwrap_or(false)
        {
            1
        } else {
            targets.len()
        };
        let mut offsets = Some(Vec::new());
        for (bodies, targets) in bodies.chunks(stream_len).zip(targets.chunks(stream_len)) {
            let mut matches = Vec::new();
            let scanned = checked
                .search_joined(targets, audience, &literal, |offset| {
                    matches.push(offset);
                })
                .unwrap();
            let exhaustive = exhaustive_collection_offsets(bodies, &literal);
            assert_eq!(scanned.is_some(), exhaustive.is_some(), "{label}");
            assert_eq!(scanned.map(|_| &matches), exhaustive.as_ref(), "{label}");
            let private =
                cached_collection_offsets(bodies, &literal, None).map(|(offsets, reads)| {
                    assert_eq!(reads, 0, "{label}");
                    offsets
                });
            assert_eq!(private, exhaustive, "{label}");
            if label == "short" {
                let (fallback, reads) =
                    cached_collection_offsets(bodies, &literal, Some(1)).unwrap();
                assert!(reads > 0, "the omitted edge requires original bytes");
                assert_eq!(Some(fallback), exhaustive, "{label}");
            } else if label == "missing-edge" {
                assert!(cached_collection_offsets(bodies, &literal, Some(1)).is_none());
            }
            if scanned.is_none() {
                assert!(matches.is_empty(), "{label}");
                offsets = None;
            } else if let Some(output) = &mut offsets {
                output.extend(matches);
            }
        }
        let result = &case["result"];
        let expected: Option<Vec<u128>> = result
            .get("offsets")
            .and_then(json::Value::as_array)
            .map(|offsets| {
                offsets
                    .iter()
                    .map(|offset| u128::from(offset.as_u64().unwrap()))
                    .collect()
            });
        if expected.is_none() {
            assert_eq!(result["coverage"].as_str(), Some("incomplete"));
        }
        assert_eq!(offsets, expected, "{label}");
        cases += 1;
    }
    assert_eq!(cases, 7);
}

fn exhaustive_collection_offsets(bodies: &[Option<Vec<u8>>], literal: &[u8]) -> Option<Vec<u128>> {
    let mut stream = Vec::new();
    for body in bodies {
        stream.extend_from_slice(body.as_deref()?);
    }
    Some(
        stream
            .windows(literal.len())
            .enumerate()
            .filter_map(|(offset, bytes)| (bytes == literal).then_some(offset as u128))
            .collect(),
    )
}

fn cached_collection_offsets(
    bodies: &[Option<Vec<u8>>],
    literal: &[u8],
    omitted_edge: Option<usize>,
) -> Option<(Vec<u128>, usize)> {
    const EDGE_BYTES: usize = 31;
    if !(2..=EDGE_BYTES + 1).contains(&literal.len()) {
        return exhaustive_collection_offsets(bodies, literal).map(|offsets| (offsets, 0));
    }
    let bodies: Vec<_> = bodies.iter().map(Option::as_deref).collect::<Option<_>>()?;
    let edges: Vec<_> = bodies
        .iter()
        .enumerate()
        .map(|(index, body)| {
            (omitted_edge != Some(index)).then(|| {
                let length = body.len().min(EDGE_BYTES);
                (
                    body[..length].to_vec(),
                    body[body.len() - length..].to_vec(),
                )
            })
        })
        .collect();
    let mut offsets = Vec::new();
    let mut base = 0;
    let mut fallback_reads = 0;
    for (index, &body) in bodies.iter().enumerate() {
        offsets.extend(
            body.windows(literal.len())
                .enumerate()
                .filter_map(|(start, bytes)| (bytes == literal).then_some(base + start as u128)),
        );
        let suffix = if let Some((_, suffix)) = &edges[index] {
            suffix.as_slice()
        } else {
            fallback_reads += 1;
            &body[body.len().saturating_sub(EDGE_BYTES)..]
        };
        let suffix_at = body.len() - suffix.len();
        for start in body.len().saturating_sub(literal.len() - 1)..body.len() {
            let Some(mut remaining) = literal.strip_prefix(&suffix[start - suffix_at..]) else {
                continue;
            };
            for (&next_body, edge) in bodies[index + 1..].iter().zip(&edges[index + 1..]) {
                let prefix = if let Some((prefix, _)) = edge {
                    prefix.as_slice()
                } else {
                    fallback_reads += 1;
                    &next_body[..next_body.len().min(EDGE_BYTES)]
                };
                let width = remaining.len().min(prefix.len());
                let Some(next) = remaining.strip_prefix(&prefix[..width]) else {
                    break;
                };
                remaining = next;
                if remaining.is_empty() {
                    offsets.push(base + start as u128);
                    break;
                }
            }
        }
        base += body.len() as u128;
    }
    Some((offsets, fallback_reads))
}

/// The pinned FX-114 cases compare the exact occurrence, decision, index,
/// signer and exact decoded hits under the supplied whole-read inputs.
#[test]
fn whole_substrings_follow_the_frozen_unit_plans() {
    use purrdf_gts::v2::{
        HeldKey, ReadLimits, SignatureInputs, SubstringCoverage, WholeSubstringRead,
    };
    use purrdf_hash::hex;
    let manifest = json::read(include_str!("../fixtures/v2/P5/string-index.json")).unwrap();
    let audience = b"attachments";
    let mut count = 0;
    for case in manifest["cases"].as_array().unwrap() {
        let label = case["label"].as_str().unwrap();
        let result = &case["result"];
        let Some(plans) = result.get("plans").and_then(json::Value::as_array) else {
            continue;
        };
        if label == "stale-recompression" {
            // The independent-object test covers replacement of the read image.
            continue;
        }
        let file = substring_fixture(case["input_file"].as_str().unwrap());
        let read = &case["read"];
        let digest = |value: &json::Value| hex::decode_32(value.as_str().unwrap()).unwrap();
        let held: Vec<_> = read
            .get("held_keys")
            .and_then(json::Value::as_array)
            .into_iter()
            .flatten()
            .map(|key| {
                (
                    digest(&key[0]),
                    key[1].as_u64().unwrap(),
                    hex::decode(key[2].as_str().unwrap()).unwrap(),
                )
            })
            .collect();
        let inputs = SignatureInputs::new(
            read.get("trusted_keys")
                .and_then(json::Value::as_array)
                .into_iter()
                .flatten()
                .map(digest)
                .collect(),
            held.iter()
                .map(|(key_id, algorithm, public_key)| HeldKey {
                    key_id: *key_id,
                    algorithm: *algorithm,
                    public_key,
                })
                .collect(),
        );
        let mut limits = ReadLimits::default();
        let capacity = &case["capacity"];
        let bound = |field: &str| {
            capacity[field]
                .as_u64()
                .unwrap_or_else(|| panic!("{label} has no {field}"))
        };
        let payload = &mut limits.second_generation.payload;
        payload.stored_bytes_per_frame = bound("stored_bytes_per_frame");
        payload.decoded_bytes_per_frame = bound("decoded_bytes_per_frame");
        payload.decoded_bytes_per_read = bound("decoded_bytes_per_read");
        limits.second_generation.items = bound("items_per_read");
        limits.second_generation.formed_bytes = bound("formed_bytes_per_read");
        limits.second_generation.rebuilt_bytes = bound("rebuilt_bytes_per_read");
        limits.work.labelling_units = bound("labelling_units");
        limits.work.cryptographic_units = bound("cryptographic_units");
        let checked = WholeSubstringRead::read(file, limits, &inputs, audience).unwrap();
        let mut targets = Vec::new();
        for (request, row) in plans.iter().enumerate() {
            let plan = substring_plan(&row["plan"]);
            let literal = hex::decode(row["literal_hex"].as_str().unwrap()).unwrap();
            let limit = row["probe_limit"].as_u64().unwrap();
            let mut hits = Vec::new();
            let search = checked
                .search(plan.target, audience, &literal, limit, |offset| {
                    hits.push(offset);
                })
                .unwrap();
            assert_eq!(search.plan, plan, "{label} request {request}");
            let coverage = match (plan.decision, label) {
                (purrdf_gts::v2::SubstringDecision::Exclude, _) => SubstringCoverage::Excluded,
                (_, "sealed-target") => SubstringCoverage::Incomplete,
                _ => SubstringCoverage::Scanned {
                    body_bytes: plan.target.name.length,
                },
            };
            assert_eq!(search.coverage, coverage, "{label} request {request}");
            if let Some(offsets) = result.get("scan_offsets").and_then(json::Value::as_array) {
                assert!(
                    hits.into_iter().eq(offsets[request]
                        .as_array()
                        .unwrap()
                        .iter()
                        .map(|offset| offset.as_u64().unwrap())),
                    "{label} request {request}"
                );
            }
            targets.push(plan.target);
            count += 1;
        }
        if label == "three-unit-join" {
            let item_limit = 16;
            limits.second_generation.items = item_limit;
            let collection = WholeSubstringRead::read(file, limits, &inputs, audience).unwrap();
            check_frozen_substring_plan_batches(&collection, plans, audience, item_limit);
        }
        if let Some(offsets) = result
            .get("stream_match_offsets")
            .and_then(json::Value::as_array)
        {
            let literal = hex::decode(plans[0]["literal_hex"].as_str().unwrap()).unwrap();
            let mut hits = Vec::new();
            let charged = checked
                .search_joined(&targets, audience, &literal, |offset| hits.push(offset))
                .unwrap();
            assert_eq!(charged, Some(3), "{label}");
            assert!(
                hits.into_iter().eq(offsets
                    .iter()
                    .map(|offset| u128::from(offset.as_u64().unwrap()))),
                "{label}"
            );
        }
    }
    assert_eq!(count, 20);
}

fn check_frozen_substring_plan_batches(
    checked: &purrdf_gts::v2::WholeSubstringRead<'_>,
    unit_rows: &[json::Value],
    audience: &[u8],
    item_limit: u64,
) {
    use purrdf_gts::v2::{SubstringPlanBatchError, SubstringProbe};

    let collection = json::read(include_str!("../fixtures/v2/P5/collection-search.json")).unwrap();
    let units: Vec<_> = unit_rows
        .iter()
        .map(|row| substring_plan(&row["plan"]).target)
        .collect();
    let mut cases = 0;
    for case in collection["cases"].as_array().unwrap() {
        let label = case["label"].as_str().unwrap();
        if !matches!(label, "ordered-repeat" | "short-output") {
            continue;
        }
        let input = &case["input"];
        assert_eq!(input["source_case"].as_str(), Some("three-unit-join"));
        let literal = purrdf_hash::hex::decode(input["literal_hex"].as_str().unwrap()).unwrap();
        let limit = input["output_limit"].as_u64().unwrap();
        let probe_limit = input["probe_limit"].as_u64().unwrap();
        let probes: Vec<_> = input["positions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|position| {
                let position = position.as_u64().unwrap();
                let target = units.iter().find(|unit| unit.position == position).unwrap();
                SubstringProbe {
                    target: *target,
                    probe_limit,
                }
            })
            .collect();
        assert_eq!(probes.len(), 6);
        let result = checked.probe_plans(&probes, audience, &literal, limit);
        if label == "ordered-repeat" {
            let expected: Vec<_> = case["result"]["plans"]
                .as_array()
                .unwrap()
                .iter()
                .map(|row| substring_plan(&row["plan"]))
                .collect();
            assert_eq!(limit, 732);
            assert_eq!(result.unwrap(), expected);

            let mut repeated: Vec<_> = probes
                .iter()
                .copied()
                .cycle()
                .take(usize::try_from(item_limit).unwrap())
                .collect();
            assert_eq!(
                checked
                    .probe_plans(&repeated, audience, &literal, u64::MAX)
                    .unwrap()
                    .len() as u64,
                item_limit,
            );
            repeated.push(probes[0]);
            assert!(matches!(
                checked.probe_plans(&repeated, audience, &literal, u64::MAX),
                Err(SubstringPlanBatchError::ItemLimit { attempted, limit })
                    if attempted == item_limit + 1 && limit == item_limit
            ));
        } else {
            assert_eq!(case["result"]["outcome"].as_str(), Some("limit"));
            assert_eq!(case["result"]["returned_plans"].as_u64(), Some(0));
            assert_eq!(limit, 731);
            assert!(matches!(
                result,
                Err(SubstringPlanBatchError::OutputLimit {
                    attempted: 732,
                    limit: 731
                })
            ));
        }
        cases += 1;
    }
    assert_eq!(cases, 2);
}
