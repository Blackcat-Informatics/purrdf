// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Frozen PF-rollset verdicts through the ordinary whole reader.

use purrdf_gts::v2::{
    Profile, ProfileCheck, ReadCapacity, ReadGraph, RollSetCheck, read, write_header,
};

macro_rules! vector {
    ($name:literal) => {
        include_bytes!(concat!("fixtures/v2/PF-rollset/", $name, ".bin"))
    };
}

#[test]
fn the_whole_fold_is_judged_once_at_the_last_declaring_segment() {
    let mut bytes = vector!("rollset-check-1-order-datatype").to_vec();
    write_header(&mut bytes, Some(Profile::RollSet), None, None)
        .expect("the second opener declares the same profile");
    write_header(&mut bytes, None, None, None).expect("the final opener has no profile");
    let ReadGraph::Second(graph) =
        read(&bytes, ReadCapacity::default()).expect("the catalogue has three readable segments")
    else {
        panic!("the catalogue uses generation 2");
    };
    let [finding] = graph.profile_violations.as_slice() else {
        panic!("the whole fold has exactly one failed catalogue check");
    };
    assert_eq!(finding.segment, 1);
    assert_eq!(
        finding.check,
        ProfileCheck::RollSet(RollSetCheck::Catalogue)
    );
    assert_eq!(finding.count, Some(1));
}

#[test]
fn frozen_catalogues_report_only_the_first_failed_check_per_member() {
    let cases: &[(&str, &[u8], Option<RollSetCheck>)] = &[
        ("rollset-pass", vector!("rollset-pass"), None),
        (
            "rollset-check-1-order-datatype",
            vector!("rollset-check-1-order-datatype"),
            Some(RollSetCheck::Catalogue),
        ),
        (
            "rollset-check-2-file-digest",
            vector!("rollset-check-2-file-digest"),
            Some(RollSetCheck::Member),
        ),
        (
            "rollset-check-3-ordinal-gap",
            vector!("rollset-check-3-ordinal-gap"),
            Some(RollSetCheck::Ordinal),
        ),
        (
            "rollset-check-4-predecessor",
            vector!("rollset-check-4-predecessor"),
            Some(RollSetCheck::Predecessor),
        ),
        (
            "rollset-check-5-content-digest",
            vector!("rollset-check-5-content-digest"),
            Some(RollSetCheck::ContentDigest),
        ),
        (
            "rollset-check-6-order-type",
            vector!("rollset-check-6-order-type"),
            Some(RollSetCheck::OrderDatatype),
        ),
        (
            "rollset-hidden-statement.hidden",
            vector!("rollset-hidden-statement.hidden"),
            None,
        ),
        (
            "rollset-hidden-statement.visible",
            vector!("rollset-hidden-statement.visible"),
            Some(RollSetCheck::Member),
        ),
    ];
    for &(name, bytes, expected) in cases {
        let ReadGraph::Second(graph) =
            read(bytes, ReadCapacity::default()).expect("the fixture has valid GTS framing")
        else {
            panic!("{name} must read as generation 2");
        };
        assert!(
            graph.profile_capabilities.iter().any(|capability| {
                capability.profile == Profile::RollSet && capability.checks == 6
            }),
            "{name}"
        );
        assert!(graph.unchecked_profiles.is_empty(), "{name}");
        let mut findings = graph.profile_violations.iter();
        let actual = findings.next().map(|finding| {
            assert_eq!(finding.segment, 0, "{name}");
            assert_eq!(finding.position, None, "{name}");
            assert_eq!(finding.offset, None, "{name}");
            assert_eq!(finding.length, None, "{name}");
            assert_eq!(finding.count, Some(1), "{name}");
            finding.check
        });
        assert_eq!(actual, expected.map(ProfileCheck::RollSet), "{name}");
        assert!(findings.next().is_none(), "{name}");
    }
}
