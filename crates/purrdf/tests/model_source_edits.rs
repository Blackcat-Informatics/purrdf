// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Typed edits preserve all source bytes outside the selected occurrences.
use purrdf::{
    json,
    model::{
        Model,
        PathStep::{Field, Index},
        Scalar,
        edit::Edit,
    },
    toml, yaml,
};
use std::borrow::Cow;

#[derive(Model, Debug, PartialEq)]
#[model(crate = ::purrdf::model)]
struct Config {
    name: String,
    keep: String,
    ports: Vec<u16>,
    #[model(default)]
    active: Option<bool>,
}

const ID: &str = "https://example.org/config";

#[test]
fn source_edits_reparse_and_retain_unrelated_spelling_and_line_endings() {
    let changes = [
        Edit::Set(&[Field("name")], Scalar::Text(Cow::Borrowed("new"))),
        Edit::Set(&[Field("ports"), Index(1)], Scalar::Unsigned(443)),
        Edit::Insert("active", Scalar::Bool(true)),
    ];
    let expected = Config {
        name: "new".into(),
        keep: "a".into(),
        ports: vec![80, 443],
        active: Some(true),
    };
    macro_rules! check {
        ($format:ident, $source:expr, $edited:expr, $digest:ident) => {{
            let profile = $format::Profile::standard().unwrap();
            let source = $source;
            let document = $format::analyze(
                $format::SourceDocument {
                    id: ID,
                    bytes: source.as_bytes(),
                },
                &profile,
            )
            .unwrap();
            let (unchanged, _) = document.edit::<Config>(&profile, &[]).unwrap();
            assert!(matches!(unchanged, Cow::Borrowed(_)));
            assert_eq!(unchanged, source);
            let bad_step = [Edit::Set(
                &[Field("ports"), Field("0")],
                Scalar::Unsigned(443),
            )];
            assert!(document.edit::<Config>(&profile, &bad_step).is_err());
            let (text, config) = document.edit::<Config>(&profile, &changes).unwrap();
            assert_eq!(text, $edited);
            assert_eq!(config, expected);
            let revised = $format::analyze(
                $format::SourceDocument {
                    id: ID,
                    bytes: text.as_bytes(),
                },
                &profile,
            )
            .unwrap();
            assert_ne!(document.id(), revised.id());
            assert_eq!(
                revised.$digest(),
                purrdf::ContentDigest::of(text.as_bytes())
            );
        }};
    }
    check!(
        json,
        " { \"name\":\"old\", \"keep\":\"\\u0061\", \"ports\":[80, 81]} \r\n",
        " { \"name\":\"new\", \"keep\":\"\\u0061\", \"ports\":[80, 443],\"active\":true} \r\n",
        digest
    );
    check!(
        toml,
        "# cfg\r\nname = 'old' # name\r\nkeep = \"\\u0061\"\r\nports = [80, 81]\r\n",
        "\"active\" = true\r\n# cfg\r\nname = \"new\" # name\r\nkeep = \"\\u0061\"\r\nports = [80, 443]\r\n",
        digest
    );
    check!(
        yaml,
        "# cfg\r\nname: old # name\r\nkeep: 'a'\r\nports: [80, 81]\r\n",
        "# cfg\r\n\"active\": true\r\nname: \"new\" # name\r\nkeep: 'a'\r\nports: [80, 443]\r\n",
        source_digest
    );
}

#[test]
fn toml_edits_escape_del_in_keys_and_values() {
    let profile = toml::Profile::standard().unwrap();
    let doc = toml::analyze(
        toml::SourceDocument {
            id: ID,
            bytes: b"name = 'old'\n",
        },
        &profile,
    )
    .unwrap();
    let changes = [
        Edit::Set(&[Field("name")], Scalar::Text(Cow::Borrowed("\u{7f}"))),
        Edit::Insert("k\u{7f}", Scalar::Char('\u{7f}')),
    ];
    let (text, _) = doc
        .edit::<purrdf::model::OrderedMap<String, String>>(&profile, &changes)
        .unwrap();
    assert_eq!(text, "\"k\\u007f\" = \"\\u007f\"\nname = \"\\u007f\"\n");
}

#[test]
fn yaml_insertion_preserves_mapping_properties_and_comments() {
    let profile = yaml::Profile::standard().unwrap();
    for (source, expected) in [
        (
            "!!map {name: old, keep: a, ports: []}",
            "!!map {\"active\": true, name: old, keep: a, ports: []}",
        ),
        (
            "&root # {comment}\rname: old\rkeep: a\rports: []\r",
            "&root # {comment}\r\"active\": true\rname: old\rkeep: a\rports: []\r",
        ),
    ] {
        let doc = yaml::analyze(
            yaml::SourceDocument {
                id: ID,
                bytes: source.as_bytes(),
            },
            &profile,
        )
        .unwrap();
        let (text, value) = doc
            .edit::<Config>(&profile, &[Edit::Insert("active", Scalar::Bool(true))])
            .unwrap();
        assert_eq!(text, expected);
        assert_eq!(value.active, Some(true));
    }
}

#[test]
fn duplicate_and_aliased_targets_report_both_positions_and_allow_a_neighbor() {
    use std::error::Error;
    let profile = json::Profile::standard().unwrap();
    let json = json::analyze(
        json::SourceDocument {
            id: ID,
            bytes: br#"{"a":1,"\u0061":2}"#,
        },
        &profile,
    )
    .unwrap();
    let error = json
        .edit::<u8>(&profile, &[Edit::Set(&[Field("a")], Scalar::Unsigned(3))])
        .unwrap_err();
    let conflict = error
        .source()
        .unwrap()
        .downcast_ref::<purrdf::model::edit::Conflict>()
        .unwrap();
    assert_eq!((conflict.at, conflict.other), (5, 16));
    let profile = yaml::Profile::standard().unwrap();
    let yaml = yaml::analyze(
        yaml::SourceDocument {
            id: ID,
            bytes: b"name: &n a\nkeep: *n\nports: [80]\n",
        },
        &profile,
    )
    .unwrap();
    for field in ["name", "keep"] {
        let error = yaml
            .edit::<Config>(&profile, &[Edit::Set(&[Field(field)], Scalar::Bool(false))])
            .unwrap_err();
        let conflict = error
            .source()
            .unwrap()
            .downcast_ref::<purrdf::model::edit::Conflict>()
            .unwrap();
        assert_eq!(conflict.other, 17);
    }
    let (text, value) = yaml
        .edit::<Config>(
            &profile,
            &[Edit::Set(
                &[Field("ports"), Index(0)],
                Scalar::Unsigned(443),
            )],
        )
        .unwrap();
    assert_eq!(text, "name: &n a\nkeep: *n\nports: [443]\n");
    assert_eq!(value.name, value.keep);

    let neighbor = yaml::analyze(
        yaml::SourceDocument {
            id: ID,
            bytes: b"keep: &n name\n*n : old\nports: [80]\n",
        },
        &profile,
    )
    .unwrap();
    let (_, config) = neighbor
        .edit::<Config>(
            &profile,
            &[Edit::Set(
                &[Field("ports"), Index(0)],
                Scalar::Unsigned(443),
            )],
        )
        .unwrap();
    assert_eq!(config.name, "old");
    assert_eq!(config.ports, [443]);
}

#[test]
fn conflicts_precede_replacement_and_escaped_bytes_count_against_the_limit() {
    use std::error::Error;
    let source = br#""12345678""#;
    let profile = json::Profile::new(
        "limited",
        1,
        json::Vocabulary::standard().unwrap(),
        json::Bounds {
            max_source_bytes: source.len() as u64,
            ..json::Bounds::standard()
        },
    )
    .unwrap();
    let doc = json::analyze(
        json::SourceDocument {
            id: ID,
            bytes: source,
        },
        &profile,
    )
    .unwrap();
    let replace = |text| Edit::Set(&[], Scalar::Text(Cow::Borrowed(text)));
    let error = doc
        .edit::<String>(&profile, &[replace(""), replace("")])
        .unwrap_err();
    assert!(
        error
            .source()
            .unwrap()
            .is::<purrdf::model::edit::Conflict>()
    );
    let error = doc
        .edit::<String>(&profile, &[replace("\n\n\n\n1")])
        .unwrap_err();
    let native = purrdf_testkit::error_capture::Capture::read(&error)
        .child("cause")
        .child("cause");
    assert_eq!(native.code, "std-io-native-cause");
    let limit = native.child("cause");
    assert_eq!(limit.code, "model-edit-output-limit");
    assert!(matches!(
        limit.field("attempted"),
        purrdf::error::ErrorValue::ByteCount(11)
    ));
    assert!(matches!(
        limit.field("limit"),
        purrdf::error::ErrorValue::ByteCount(10)
    ));
    let (_, text) = doc
        .edit::<String>(&profile, &[replace("\n\n\n\n")])
        .unwrap();
    assert_eq!(text, "\n\n\n\n");
}
