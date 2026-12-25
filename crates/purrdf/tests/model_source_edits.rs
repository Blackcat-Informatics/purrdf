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
        Edit::Insert(&[], "active", Scalar::Bool(true)),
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
        Edit::Insert(&[], "k\u{7f}", Scalar::Char('\u{7f}')),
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
            .edit::<Config>(&profile, &[Edit::Insert(&[], "active", Scalar::Bool(true))])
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
fn json_edit_refuses_a_duplicate_ancestor_before_selecting_its_child() {
    use purrdf::model::{OrderedMap, edit::Conflict};
    use std::error::Error;

    type Record = OrderedMap<String, OrderedMap<String, OrderedMap<String, u8>>>;
    let profile = json::Profile::standard().unwrap();
    let source = r#"{"a/b":{"left":{"old":1}},"a\u002fb":{"right":{"old":2}}}"#;
    let document = json::analyze(
        json::SourceDocument {
            id: ID,
            bytes: source.as_bytes(),
        },
        &profile,
    )
    .unwrap();
    let insert = Edit::Insert(&[Field("a/b"), Field("left")], "port", Scalar::Unsigned(9));
    let replace = Edit::Set(
        &[Field("a/b"), Field("left"), Field("old")],
        Scalar::Unsigned(9),
    );
    for change in [&insert, &replace] {
        let error = document
            .edit::<Record>(&profile, std::slice::from_ref(change))
            .unwrap_err();
        let conflict = error.source().unwrap().downcast_ref::<Conflict>().unwrap();
        assert_eq!(
            (conflict.at, conflict.other),
            (
                source.find("{\"left\"").unwrap(),
                source.find("{\"right\"").unwrap()
            )
        );
    }

    let adjacent = br#"{"a/b":{"left":{"old":1}},"b":{"right":{"old":2}}}"#;
    let document = json::analyze(
        json::SourceDocument {
            id: ID,
            bytes: adjacent,
        },
        &profile,
    )
    .unwrap();
    let (text, _) = document.edit::<Record>(&profile, &[insert]).unwrap();
    assert_eq!(
        text,
        r#"{"a/b":{"left":{"old":1,"port":9}},"b":{"right":{"old":2}}}"#
    );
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
        thin_rust_error::ErrorValue::ByteCount(11)
    ));
    assert!(matches!(
        limit.field("limit"),
        thin_rust_error::ErrorValue::ByteCount(10)
    ));
    let (_, text) = doc
        .edit::<String>(&profile, &[replace("\n\n\n\n")])
        .unwrap();
    assert_eq!(text, "\n\n\n\n");
}

#[derive(Model, Debug, PartialEq)]
#[model(crate = ::purrdf::model)]
struct Server {
    host: String,
    #[model(default)]
    port: Option<u16>,
}

#[derive(Model, Debug, PartialEq)]
#[model(crate = ::purrdf::model)]
struct Site {
    name: String,
    server: Server,
    items: Vec<Server>,
}

fn server(host: &str, port: Option<u16>) -> Server {
    Server {
        host: host.into(),
        port,
    }
}

#[test]
fn nested_insertion_and_array_member_insertion_keep_every_other_byte() {
    let by_server = [Edit::Insert(
        &[Field("server")],
        "port",
        Scalar::Unsigned(8080),
    )];
    let by_member = [Edit::Insert(
        &[Field("items"), Index(1)],
        "port",
        Scalar::Unsigned(9),
    )];
    let both = [
        Edit::Insert(&[Field("server")], "port", Scalar::Unsigned(8080)),
        Edit::Insert(&[Field("items"), Index(1)], "port", Scalar::Unsigned(9)),
    ];
    let expected = Site {
        name: "n".into(),
        server: server("h", Some(8080)),
        items: vec![server("a", None), server("b", Some(9))],
    };
    macro_rules! check {
        ($format:ident, $source:expr, $edited:expr, $decode:ident) => {{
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
            let (text, site) = document.edit::<Site>(&profile, &both).unwrap();
            assert_eq!(text, $edited);
            assert_eq!(site, expected);
            let revised = $format::analyze(
                $format::SourceDocument {
                    id: ID,
                    bytes: text.as_bytes(),
                },
                &profile,
            )
            .unwrap();
            assert_ne!(revised.id(), document.id());
            let cover = $format::project(&revised, &profile).unwrap();
            assert_eq!(
                $format::$decode(&cover, revised.id(), &profile).unwrap(),
                text
            );
            let (_, site) = document.edit::<Site>(&profile, &by_server).unwrap();
            assert_eq!(site.server.port, Some(8080));
            assert_eq!(site.items, [server("a", None), server("b", None)]);
            let (_, site) = document.edit::<Site>(&profile, &by_member).unwrap();
            assert_eq!(site.items[1].port, Some(9));
            assert_eq!(site.server.port, None);
            // A key the target already holds, and a target that is not a
            // mapping, are refused before any output exists.
            for refused in [
                Edit::Insert(&[Field("server")], "host", Scalar::Bool(true)),
                Edit::Insert(
                    &[Field("server"), Field("host")],
                    "port",
                    Scalar::Bool(true),
                ),
                Edit::Insert(&[Field("items")], "port", Scalar::Bool(true)),
                Edit::Insert(&[Field("missing")], "port", Scalar::Bool(true)),
            ] {
                assert!(document.edit::<Site>(&profile, &[refused]).is_err());
            }
        }};
    }
    check!(
        json,
        "{\"name\":\"n\", \"server\": {\"host\":\"h\" }, \"items\":[{\"host\":\"a\"}, {\"host\":\"b\"}]}\r\n",
        "{\"name\":\"n\", \"server\": {\"host\":\"h\" ,\"port\":8080}, \"items\":[{\"host\":\"a\"}, {\"host\":\"b\",\"port\":9}]}\r\n",
        decode_document
    );
    check!(
        toml,
        "# top\r\nname = \"n\"\r\n\r\n[server] # srv\r\nhost = \"h\"\r\n\r\n[[items]]\r\nhost = \"a\"\r\n\r\n[[items]]\r\nhost = \"b\"",
        "# top\r\nname = \"n\"\r\n\r\n[server] # srv\r\n\"port\" = 8080\r\nhost = \"h\"\r\n\r\n[[items]]\r\nhost = \"a\"\r\n\r\n[[items]]\r\n\"port\" = 9\r\nhost = \"b\"",
        decode_document
    );
    check!(
        yaml,
        "name: n\nserver:\n  host: h # note\nitems:\n  - host: a\n  - host: b\n",
        "name: n\nserver:\n  \"port\": 8080\n  host: h # note\nitems:\n  - host: a\n  - \"port\": 9\n    host: b\n",
        decode_stream
    );
}

#[test]
fn insertion_reaches_inline_and_flow_mappings_and_refuses_unextendable_targets() {
    use std::error::Error;
    let port = [Edit::Insert(
        &[Field("server")],
        "port",
        Scalar::Unsigned(1),
    )];
    let toml = toml::Profile::standard().unwrap();
    let analyze = |source: &'static str| {
        toml::analyze(
            toml::SourceDocument {
                id: ID,
                bytes: source.as_bytes(),
            },
            &toml,
        )
        .unwrap()
    };
    let (text, site) = analyze("name = 'n'\nserver = {host = 'h'}\nitems = []\n")
        .edit::<Site>(&toml, &port)
        .unwrap();
    assert_eq!(
        text,
        "name = 'n'\nserver = {\"port\" = 1, host = 'h'}\nitems = []\n"
    );
    assert_eq!(site.server, server("h", Some(1)));
    let (text, site) = analyze("  'server' . host = 'h' # row\r\nname = 'n'\r\nitems = []\r\n")
        .edit::<Site>(&toml, &port)
        .unwrap();
    assert_eq!(
        text,
        "  'server' . \"port\" = 1\r\n  'server' . host = 'h' # row\r\nname = 'n'\r\nitems = []\r\n"
    );
    assert_eq!(site.server, server("h", Some(1)));

    let (text, site) = analyze("items = [{site.host = 'h'}]\n")
        .edit::<InlineSite>(
            &toml,
            &[Edit::Insert(
                &[Field("items"), Index(0), Field("site")],
                "port",
                Scalar::Unsigned(2),
            )],
        )
        .unwrap();
    assert_eq!(text, "items = [{site.\"port\" = 2, site.host = 'h'}]\n");
    assert_eq!(site.items[0].site, server("h", Some(2)));

    let yaml = yaml::Profile::standard().unwrap();
    let analyze = |source: &'static str| {
        yaml::analyze(
            yaml::SourceDocument {
                id: ID,
                bytes: source.as_bytes(),
            },
            &yaml,
        )
        .unwrap()
    };
    let (text, site) = analyze("name: n\nserver: {host: h}\nitems: []\n")
        .edit::<Site>(&yaml, &port)
        .unwrap();
    assert_eq!(text, "name: n\nserver: {\"port\": 1, host: h}\nitems: []\n");
    assert_eq!(site.server.port, Some(1));
    for (source, expected) in [
        ("[host: h]", "[{\"port\": 1, host: h}]"),
        ("[{host: h}]", "[{\"port\": 1, host: h}]"),
        ("[? host: h]", "[{\"port\": 1, ? host: h}]"),
    ] {
        let (text, items) = analyze(source)
            .edit::<Vec<Server>>(
                &yaml,
                &[Edit::Insert(&[Index(0)], "port", Scalar::Unsigned(1))],
            )
            .unwrap();
        assert_eq!(text, expected);
        assert_eq!(items, [server("h", Some(1))]);
    }
    // A mapping shared through an alias would change two locations at once.
    let source = "base: &s {host: h}\nserver: *s\nname: n\nitems: []\n";
    let shared = analyze(source);
    let error = shared.edit::<Site>(&yaml, &port).unwrap_err();
    let conflict = error
        .source()
        .unwrap()
        .downcast_ref::<purrdf::model::edit::Conflict>()
        .unwrap();
    assert_eq!(
        (conflict.at, conflict.other),
        (source.find('&').unwrap(), source.find('*').unwrap())
    );
}

#[derive(Model)]
#[model(crate = ::purrdf::model)]
struct InlineSite {
    items: Vec<InlineMember>,
}

#[derive(Model)]
#[model(crate = ::purrdf::model)]
struct InlineMember {
    site: Server,
}

#[test]
fn toml_implied_parent_insertion_preserves_existing_dotted_writes() {
    #[derive(Model)]
    #[model(crate = ::purrdf::model)]
    struct Settings {
        parent: Parent,
    }

    #[derive(Model)]
    #[model(crate = ::purrdf::model)]
    struct Parent {
        branch: Branch,
    }

    #[derive(Model)]
    #[model(crate = ::purrdf::model)]
    struct Branch {
        nested: Server,
        #[model(default)]
        label: Option<String>,
        #[model(default)]
        port: Option<u16>,
    }

    let profile = toml::Profile::standard().unwrap();
    let insert = [Edit::Insert(
        &[Field("parent"), Field("branch")],
        "port",
        Scalar::Unsigned(81),
    )];
    for (source, edited, label) in [
        (
            "[parent.branch.nested] # retained\nhost = 'h'\n",
            "[parent.branch]\n\"port\" = 81\n[parent.branch.nested] # retained\nhost = 'h'\n",
            None,
        ),
        (
            "[parent.branch.nested]\nhost = 'h'\n[parent]\n  'branch' . label = 'keep'\n",
            "[parent.branch.nested]\nhost = 'h'\n[parent]\n  'branch' . \"port\" = 81\n  'branch' . label = 'keep'\n",
            Some("keep"),
        ),
    ] {
        let document = toml::analyze(
            toml::SourceDocument {
                id: ID,
                bytes: source.as_bytes(),
            },
            &profile,
        )
        .unwrap();
        let (text, value) = document.edit::<Settings>(&profile, &insert).unwrap();
        assert_eq!(text, edited);
        assert_eq!(value.parent.branch.nested, server("h", None));
        assert_eq!(value.parent.branch.label.as_deref(), label);
        assert_eq!(value.parent.branch.port, Some(81));
    }
}
