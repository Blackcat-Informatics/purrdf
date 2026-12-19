// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use core::num::NonZeroUsize;

use purrdf_lex::json;

use super::writer;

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
