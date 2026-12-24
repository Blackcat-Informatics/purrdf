// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Releases for the P12 state operations, including the predecessor bound
//! by the migration and the checked closing index of each release.

use super::super::{
    Admission, Array, Bytes, Protection, RdfFold, ReadLimits, ReferenceFold, Release,
    SegmentWriter, Value, ValueName, absent, add_asset, assets, crate_layout, encode, meter, n,
    pin, text,
};
use super::{File, snapshot};
use crate::v2::{self, ReadCapacity, ReadGraph, state::Previous};

pub(super) fn prefix(label: &str, private: bool) -> (Vec<u8>, Admission) {
    let status = matches!(label, "packed" | "enum");
    let (schema, first_layout, image, dictionary) = assets(status);
    let definition = |epoch, layout: &[u8], migration: Value| {
        encode(&Array(vec![
            text("gts2 state"),
            n(1),
            Bytes(vec![if private { 0x12 } else { 0x11 }; 32]),
            n(epoch),
            pin(&schema),
            pin(layout),
            pin(&image),
            Array(if status {
                vec![n(256)]
            } else {
                vec![n(64), n(68)]
            }),
            if private && epoch > 0 {
                Array(vec![
                    text("private"),
                    Array(vec![n(2), Bytes(vec![0x20; 32])]),
                ])
            } else {
                Array(vec![text("clear"), absent()])
            },
            migration,
        ]))
    };
    let build = |def: &[u8], layout: &[u8], extra: &[(&str, &[u8])], previous| {
        let mut writer = SegmentWriter::new(Vec::new()).unwrap();
        let mut rdf = RdfFold::default();
        let mut links = ReferenceFold::default();
        let mut asset =
            |name: &str, data: &[u8]| add_asset(&mut writer, &mut rdf, &mut links, name, data);
        asset("schema", &schema);
        asset("initial", &image);
        asset("layout", layout);
        asset("definition", def);
        asset("policy", super::assertions::POLICY);
        if status {
            asset("dictionary", &dictionary);
        }
        for &(name, data) in extra {
            asset(name, data);
        }
        writer.add_rdf_with_references(&rdf, &links).unwrap();
        let release = writer.add_commit().unwrap();
        let bytes = close(&writer.into_inner());
        (
            bytes,
            Admission {
                release,
                definition: ValueName::of(def),
                previous,
            },
        )
    };
    let first = definition(0, &first_layout, absent());
    let (old, pins) = build(&first, &first_layout, &[], None);
    if status {
        return (old, pins);
    }
    let previous = Release::admit(&old, pins, ReadLimits::default(), &mut meter()).unwrap();
    let candidate = previous
        .initialize(Protection::Clear, &mut meter())
        .unwrap();
    let head = candidate
        .verify_installation(&previous, candidate.bytes(), None, &mut meter())
        .unwrap()
        .head();
    let old_snapshot = snapshot(&previous, &mut File::new(candidate.bytes(), &head), None);
    let [(_, data), (manifest, record)] = old_snapshot.objects();
    assert_eq!(data, image);
    let migration = encode(&Array(vec![pin(&first), pin(record), pin(&image)]));
    let layout = match label {
        "alias" => crate_layout(0, 32),
        "overflow" => crate_layout(16, u64::MAX),
        _ => first_layout,
    };
    let current = definition(1, &layout, Array(vec![n(2), pin(&migration)]));
    build(
        &current,
        &layout,
        &[
            ("previous", &first),
            ("prior-manifest", record),
            ("migration", &migration),
        ],
        Some(Previous {
            definition: pins.definition,
            manifest,
        }),
    )
}

fn close(observed: &[u8]) -> Vec<u8> {
    let mut bytes = observed.to_vec();
    assert_eq!(
        v2::close_orphan(
            &mut bytes,
            observed,
            ReadLimits::default(),
            &v2::SignatureInputs::default(),
            None,
            |sink, length, suffix| {
                assert_eq!(sink.len() as u64, length);
                sink.extend(suffix);
                Ok(true)
            }
        )
        .unwrap(),
        v2::OrphanClose::Closed
    );
    let ReadGraph::Second(graph) = v2::read(&bytes, ReadCapacity::default()).unwrap() else {
        panic!("expected generation 2")
    };
    graph.require_current_registry().unwrap();
    assert!(
        graph.frame_failures.is_empty()
            && graph.invalid_commits.is_empty()
            && graph.reference_findings.is_empty()
    );
    assert_eq!(graph.index_checks.len(), 1);
    let index = graph.index_checks[0].prefix.as_ref().unwrap();
    assert!(
        index.head_matches
            && index.root_matches
            && index.type_runs_match
            && index.graph_directory_matches == Some(true)
            && index.pack_members_match == Some(true)
    );
    drop(graph);
    bytes
}
