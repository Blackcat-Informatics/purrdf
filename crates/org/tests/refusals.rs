// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Every refusal of the crate, each proved by an invalid case that must fail
//! with its own variant and a neighbouring valid case that must succeed.

use purrdf_core::{
    RdfLiteral, RdfQuad, RdfTerm,
    ir::{RdfDataset, RdfDatasetBuilder},
    vocab::rdf::TYPE,
};
use purrdf_org::{
    Document, Edit, EditFault, GraphFault, IdentityFault, Kind, Limits, NewLine, OrgError, Profile,
    ProfileFault, analyze, author, decode_document, project,
};
use purrdf_xsd::datatype::XSD_INTEGER;
use std::sync::Arc;

mod support;
use support::profile;

const BASE: &str = "https://example.org/org#";
const SOURCE: &str = "https://example.org/notebook";
const LIMITS: Limits = Limits {
    bytes: 65536,
    nodes: 4096,
    depth: 512,
};

// Profile::new refusals: each cause has its own variant, and the boundary
// value one step inside it is accepted.
#[test]
fn profile_refusals_name_their_cause() {
    let namespace = |len: usize| format!("https://example.org/{}/", "a".repeat(len - 21));
    let word = |len: usize| "w".repeat(len);
    let many: Vec<String> = (0..257).map(|i| format!("W{i}")).collect();
    let many: Vec<&str> = many.iter().map(String::as_str).collect();
    type Case<'a> = (&'a str, &'a [&'a str], Limits);
    let zero = |bytes, nodes, depth| Limits {
        bytes,
        nodes,
        depth,
    };
    let (long_ns, ok_ns) = (namespace(2049), namespace(2048));
    let (long_word, ok_word) = (word(129), word(128));
    let (long_words, ok_words) = ([long_word.as_str()], [ok_word.as_str()]);
    let cases: Vec<(Case<'_>, Result<(), ProfileFault>, Case<'_>)> = vec![
        (
            (long_ns.as_str(), &[], LIMITS),
            Err(ProfileFault::NamespaceLength),
            (ok_ns.as_str(), &[], LIMITS),
        ),
        (
            ("https://example.org/x", &[], LIMITS),
            Err(ProfileFault::NamespaceSuffix),
            ("https://example.org/x/", &[], LIMITS),
        ),
        (
            (BASE, many.as_slice(), LIMITS),
            Err(ProfileFault::TaskCount),
            (BASE, &many[..256], LIMITS),
        ),
        (
            (BASE, &[], zero(0, 1, 1)),
            Err(ProfileFault::ZeroLimit("bytes")),
            (BASE, &[], zero(1, 1, 1)),
        ),
        (
            (BASE, &[], zero(1, 0, 1)),
            Err(ProfileFault::ZeroLimit("nodes")),
            (BASE, &[], zero(1, 1, 1)),
        ),
        (
            (BASE, &[], zero(1, 1, 0)),
            Err(ProfileFault::ZeroLimit("depth")),
            (BASE, &[], zero(1, 1, 1)),
        ),
        (
            (BASE, &["A", ""], LIMITS),
            Err(ProfileFault::TaskEmpty(1)),
            (BASE, &["A", "B"], LIMITS),
        ),
        (
            (BASE, &long_words, LIMITS),
            Err(ProfileFault::TaskLength(0)),
            (BASE, &ok_words, LIMITS),
        ),
        (
            (BASE, &["A", "B C"], LIMITS),
            Err(ProfileFault::TaskWhitespace(1)),
            (BASE, &["A", "B_C"], LIMITS),
        ),
        (
            (BASE, &["A", "B", "A"], LIMITS),
            Err(ProfileFault::TaskDuplicate(2)),
            (BASE, &["A", "B", "a"], LIMITS),
        ),
    ];
    for ((base, tasks, limits), expected, (vbase, vtasks, vlimits)) in cases {
        let got = Profile::new(base, tasks, limits).map(|_| ());
        match (got, expected) {
            (Err(OrgError::Profile(f)), Err(e)) => assert_eq!(f, e),
            (other, e) => panic!("{other:?} for {e:?}"),
        }
        Profile::new(vbase, vtasks, vlimits).unwrap();
    }
    assert!(matches!(
        Profile::new("not-absolute/", &[], LIMITS),
        Err(OrgError::Iri(_))
    ));
}

// The source IRI limit and the source IRI syntax are separate refusals.
#[test]
fn source_iri_refusals() {
    let p = profile();
    let source = |len: usize| format!("https://example.org/{}", "s".repeat(len - 20));
    assert!(analyze(&source(8192), b"", &p).is_ok());
    assert!(matches!(
        analyze(&source(8193), b"", &p),
        Err(OrgError::Limit("source IRI", 8192))
    ));
    assert!(matches!(
        analyze("relative", b"", &p),
        Err(OrgError::Iri(_))
    ));
}

// Identity lookup distinguishes an empty, a missing and a repeated ID.
#[test]
fn identity_refusals() {
    let p = profile();
    let text = "* A\n:PROPERTIES:\n:ID: one\n:END:\n* B\n:PROPERTIES:\n:ID: two\n:END:\n* C\n:PROPERTIES:\n:ID: two\n:END:\n";
    let doc = analyze(SOURCE, text.as_bytes(), &p).unwrap();
    assert_eq!(doc.heading("one").unwrap(), 0);
    for (id, fault) in [
        ("", IdentityFault::Empty),
        ("none", IdentityFault::Missing),
        ("two", IdentityFault::Repeated),
    ] {
        assert!(
            matches!(doc.heading(id), Err(OrgError::Identity(f)) if f == fault),
            "{id:?}"
        );
    }
}

fn rewrite(data: &RdfDataset, change: impl Fn(&mut RdfQuad) -> bool) -> Arc<RdfDataset> {
    let mut b = RdfDatasetBuilder::new();
    for (i, q) in data.quads().enumerate() {
        let mut row = data.to_owned_quad(i, q);
        if change(&mut row) {
            b.push_owned_quad(&row).unwrap();
        }
    }
    b.freeze().unwrap()
}

type Change = Box<dyn Fn(&mut RdfQuad) -> bool>;

/// Replace the object of every statement with a carrier predicate.
fn on(name: &'static str, object: RdfTerm) -> Change {
    Box::new(move |q| {
        if q.predicate == format!("{BASE}{name}") {
            q.object = object.clone();
        }
        true
    })
}

fn graph_fault(result: Result<String, OrgError>) -> GraphFault {
    match result {
        Err(OrgError::Graph(f)) => f,
        other => panic!("{other:?}"),
    }
}

// A carrier must sit alone in the default graph: a named graph, a reifier and
// an annotation each refuse with their own variant, in both readers.
#[test]
fn carrier_isolation_refusals() {
    let p = profile();
    let doc = analyze(SOURCE, b"* TODO Inspect\n", &p).unwrap();
    let data = project(&doc, &p).unwrap();
    assert_eq!(
        decode_document(&data, doc.id(), &p).unwrap(),
        "* TODO Inspect\n"
    );
    assert_eq!(
        author(&RdfDatasetBuilder::new().freeze().unwrap(), SOURCE, &p).unwrap(),
        ""
    );
    let extra = |kind: &str| {
        let mut b = RdfDatasetBuilder::new();
        b.push_dataset(&data).unwrap();
        let (s, p, o) = (
            b.intern_iri("https://example.org/s").unwrap(),
            b.intern_iri("https://example.org/p").unwrap(),
            b.intern_iri("https://example.org/o").unwrap(),
        );
        match kind {
            "graph" => {
                let g = b.intern_iri("https://example.org/g").unwrap();
                b.push_quad(s, p, o, Some(g)).unwrap();
            }
            "reifier" => {
                let t = b.intern_triple(s, p, o).unwrap();
                b.push_reifier(s, t).unwrap();
            }
            _ => b.push_annotation(s, p, o).unwrap(),
        }
        b.freeze().unwrap()
    };
    for (kind, fault) in [
        ("graph", GraphFault::NamedGraph),
        ("reifier", GraphFault::Reifier),
        ("annotation", GraphFault::Annotation),
    ] {
        let data = extra(kind);
        assert_eq!(
            graph_fault(decode_document(&data, doc.id(), &p)),
            fault,
            "{kind}"
        );
        assert_eq!(graph_fault(author(&data, SOURCE, &p)), fault, "{kind}");
    }
}

// Each forged or damaged carrier statement is refused by the rule that
// governs it. The unmodified carrier decodes.
#[test]
fn forged_carrier_statements_name_their_rule() {
    let p = profile();
    let doc = analyze(SOURCE, b"* TODO Inspect\nnote\n", &p).unwrap();
    let data = project(&doc, &p).unwrap();
    let id = doc.id().to_owned();
    assert_eq!(
        decode_document(&data, &id, &p).unwrap(),
        "* TODO Inspect\nnote\n"
    );
    let local = |name: &str| format!("{BASE}{name}");
    // Statements added to an occurrence.
    for (field, fault) in [
        ("verbatim", GraphFault::ConflictingField("verbatim")),
        ("byteStart", GraphFault::ConflictingField("byteStart")),
        ("value", GraphFault::StatementCount),
        ("ordinal", GraphFault::StatementCount),
        ("parent", GraphFault::StatementCount),
        ("unexpected", GraphFault::StatementCount),
    ] {
        let mut b = RdfDatasetBuilder::new();
        b.push_dataset(&data).unwrap();
        let node = b.intern_iri(&[id.as_str(), "#", "0"].concat()).unwrap();
        let pred = b.intern_iri(&local(field)).unwrap();
        let forged = b.intern_literal(RdfLiteral::simple("forged")).unwrap();
        b.push_quad(node, pred, forged, None).unwrap();
        let forged = b.freeze().unwrap();
        assert_eq!(
            graph_fault(decode_document(&forged, &id, &p)),
            fault,
            "{field}"
        );
    }
    // Statements of the revision changed or removed.
    let cases: Vec<(&str, Change, GraphFault)> = vec![
        (
            "absent length",
            Box::new(|q| q.predicate != format!("{BASE}byteLength")),
            GraphFault::MissingTerm,
        ),
        (
            "one line without a start",
            {
                let dropped = std::cell::Cell::new(false);
                Box::new(move |q| {
                    q.predicate != format!("{BASE}byteStart") || dropped.replace(true)
                })
            },
            GraphFault::MissingField("byteStart"),
        ),
        (
            "noncanonical length",
            on(
                "byteLength",
                RdfTerm::Literal(RdfLiteral::typed("015", XSD_INTEGER)),
            ),
            GraphFault::NoncanonicalInteger("byteLength"),
        ),
        (
            "untyped length",
            on("byteLength", RdfTerm::Literal(RdfLiteral::simple("15"))),
            GraphFault::FieldType("byteLength"),
        ),
        (
            "length beyond the lines",
            on(
                "byteLength",
                RdfTerm::Literal(RdfLiteral::typed("99", XSD_INTEGER)),
            ),
            GraphFault::IncompleteCover,
        ),
        (
            "length within the lines",
            on(
                "byteLength",
                RdfTerm::Literal(RdfLiteral::typed("3", XSD_INTEGER)),
            ),
            GraphFault::ExcessCover,
        ),
        (
            "profile",
            on("profile", RdfTerm::Literal(RdfLiteral::simple("0"))),
            GraphFault::ProfileMismatch,
        ),
        (
            "digest",
            on("digest", RdfTerm::Literal(RdfLiteral::simple("zz"))),
            GraphFault::InvalidDigest,
        ),
        (
            "source",
            on("source", RdfTerm::Literal(RdfLiteral::simple("literal"))),
            GraphFault::SourceNotIri,
        ),
        (
            "unknown spelling",
            on("value", RdfTerm::Literal(RdfLiteral::simple("other"))),
            GraphFault::MissingReparsedTerm,
        ),
    ];
    for (name, change, fault) in cases {
        let changed = rewrite(&data, |q| change(q));
        assert_eq!(
            graph_fault(decode_document(&changed, &id, &p)),
            fault,
            "{name}"
        );
    }
    // Two details trade spellings: every term exists, one statement does not.
    let mut rows: Vec<RdfQuad> = data
        .quads()
        .enumerate()
        .map(|(i, q)| data.to_owned_quad(i, q))
        .collect();
    let values: Vec<usize> = (0..rows.len())
        .filter(|&i| rows[i].predicate == local("value"))
        .collect();
    let swapped = rows[values[0]].object.clone();
    rows[values[0]].object = std::mem::replace(&mut rows[values[1]].object, swapped);
    let mut b = RdfDatasetBuilder::new();
    for row in &rows {
        b.push_owned_quad(row).unwrap();
    }
    assert_eq!(
        graph_fault(decode_document(&b.freeze().unwrap(), &id, &p)),
        GraphFault::InconsistentStatement
    );
    // Damaged line text fails the digest of the shared cover law.
    let damaged = rewrite(&data, |q| {
        if q.predicate == local("verbatim")
            && q.object == RdfTerm::Literal(RdfLiteral::simple("* TODO Inspect\n"))
        {
            q.object = RdfTerm::Literal(RdfLiteral::simple("* DONE Inspect\n"));
        }
        true
    });
    assert!(matches!(
        decode_document(&damaged, &id, &p),
        Err(OrgError::Cover(_))
    ));
    // A revision the graph does not name, and a different profile.
    assert_eq!(
        graph_fault(decode_document(&data, "urn:purrdf:org:00", &p)),
        GraphFault::MissingTerm
    );
    let other = Profile::new(BASE, &["OTHER"], LIMITS).unwrap();
    assert_eq!(
        graph_fault(decode_document(&data, &id, &other)),
        GraphFault::ProfileMismatch
    );
    assert!(matches!(project(&doc, &other), Err(OrgError::Stale)));
}

fn draft(first: &str, ordinal: &str, extra: bool) -> Arc<RdfDataset> {
    let mut b = RdfDatasetBuilder::new();
    let root = b.intern_iri(SOURCE).unwrap();
    let link = b.intern_iri(&format!("{BASE}line")).unwrap();
    let ty = b.intern_iri(TYPE).unwrap();
    let order = b.intern_iri(&format!("{BASE}ordinal")).unwrap();
    let value = b.intern_iri(&format!("{BASE}value")).unwrap();
    for (kind, text, index) in [
        ("ListItem", "- [ ] check", ordinal),
        ("Heading", first, "0"),
    ] {
        let line = b.intern_iri(&format!("{SOURCE}#{kind}")).unwrap();
        let class = b.intern_iri(&format!("{BASE}{kind}")).unwrap();
        let number = b
            .intern_literal(RdfLiteral::typed(index, XSD_INTEGER))
            .unwrap();
        let body = b.intern_literal(RdfLiteral::simple(text)).unwrap();
        for (s, p, o) in [
            (root, link, line),
            (line, ty, class),
            (line, order, number),
            (line, value, body),
        ] {
            b.push_quad(s, p, o, None).unwrap();
        }
    }
    if extra {
        let (s, o) = (root, b.intern_iri("https://example.org/o").unwrap());
        b.push_quad(s, ty, o, None).unwrap();
    }
    b.freeze().unwrap()
}

// A fresh draft needs contiguous canonical ordinals, one line per value,
// the stated kinds and no extra statements, within the byte limit.
#[test]
fn draft_refusals() {
    let p = profile();
    assert_eq!(
        author(&draft("* TODO Draft", "1", false), SOURCE, &p).unwrap(),
        "* TODO Draft\n- [ ] check\n"
    );
    for (first, ordinal, extra, fault) in [
        ("not a heading", "1", false, GraphFault::RenderedTypeChanged),
        (
            "* title\n* injected",
            "1",
            false,
            GraphFault::LineBreakInValue,
        ),
        ("* ok", "0", false, GraphFault::NoncontiguousOrdinals),
        ("* ok", "2", false, GraphFault::NoncontiguousOrdinals),
        (
            "* ok",
            "01",
            false,
            GraphFault::NoncanonicalInteger("ordinal"),
        ),
        ("* ok", "1", true, GraphFault::DraftStatements),
    ] {
        assert_eq!(
            graph_fault(author(&draft(first, ordinal, extra), SOURCE, &p)),
            fault,
            "{first:?} {ordinal} {extra}"
        );
    }
    assert_eq!(
        graph_fault(author(
            &draft("* ok", "1", false),
            "https://example.org/other",
            &p
        )),
        GraphFault::MissingTerm
    );
    let small = Profile::new(
        BASE,
        &[],
        Limits {
            bytes: 12,
            ..LIMITS
        },
    )
    .unwrap();
    assert!(matches!(
        author(&draft("* TODO Draft", "1", false), SOURCE, &small),
        Err(OrgError::Limit("bytes", 12))
    ));
    assert!(author(&draft("* ok", "1", false), SOURCE, &p).is_ok());
}

const NOTEBOOK: &str =
    "* TODO Pay rent\n:PROPERTIES:\n:ID: x\n:CUSTOM: v\n:END:\nnote <2026-12-12 Sat +1w>\n* B\n";

fn replace(index: usize, kind: Kind, value: &str) -> Edit<'_> {
    Edit::Replace { index, kind, value }
}

fn remove<'a>(index: usize, kind: Kind) -> Edit<'a> {
    Edit::Remove { index, kind }
}

fn nth(doc: &Document<'_>, kind: Kind, n: usize) -> usize {
    (0..doc.nodes().len())
        .filter(|&i| doc.nodes()[i].kind == kind)
        .nth(n)
        .unwrap_or_else(|| panic!("no {kind:?} #{n}"))
}

fn edit_fault(doc: &Document<'_>, edits: &[Edit<'_>]) -> Result<(), (usize, EditFault)> {
    match doc.edit(doc.id(), edits, &profile()) {
        Ok(_) => Ok(()),
        Err(OrgError::Edit(at, fault)) => Err((at, fault)),
        Err(other) => panic!("{other:?}"),
    }
}

// Every edit refusal names its fault and the occurrence it concerns; the
// adjacent valid edit of the same notebook is applied.
#[test]
fn edit_refusals_name_their_fault() {
    let p = profile();
    let doc = analyze(SOURCE, NOTEBOOK.as_bytes(), &p).unwrap();
    let todo = nth(&doc, Kind::Todo, 0);
    let title = nth(&doc, Kind::Title, 0);
    let repeater = nth(&doc, Kind::Repeater, 0);
    let timestamp = nth(&doc, Kind::Timestamp, 0);
    let heading = nth(&doc, Kind::Heading, 0);
    let text = nth(&doc, Kind::Text, 0);
    let second = nth(&doc, Kind::Heading, 1);
    let end_drawer = nth(&doc, Kind::EndDrawer, 0);
    let properties = nth(&doc, Kind::Properties, 0);
    let one = |kind, text: &'static str| [NewLine { kind, text }];
    let heading_line = one(Kind::Heading, "* stolen");
    let text_line = one(Kind::Text, "second note");
    let wrong_kind = one(Kind::Heading, "plain text");
    let misplaced = one(Kind::Property, ":LATE: v");
    let ok_property = one(Kind::Property, ":NEW: v");
    let drawer = |id: &'static str| {
        [
            NewLine {
                kind: Kind::Properties,
                text: ":PROPERTIES:",
            },
            NewLine {
                kind: Kind::Property,
                text: id,
            },
            NewLine {
                kind: Kind::EndDrawer,
                text: ":END:",
            },
        ]
    };
    let repeated_id = drawer(":ID: x");
    let fresh_id = drawer(":ID: z");
    let multi = [
        NewLine {
            kind: Kind::Text,
            text: "ok",
        },
        NewLine {
            kind: Kind::Text,
            text: "line\nbreak",
        },
    ];
    type EditCase<'a> = (&'a str, Vec<Edit<'a>>, (usize, EditFault), Vec<Edit<'a>>);
    let cases: Vec<EditCase<'_>> = vec![
        (
            "unknown occurrence",
            vec![replace(9999, Kind::Todo, "DONE")],
            (9999, EditFault::UnknownOccurrence),
            vec![replace(todo, Kind::Todo, "DONE")],
        ),
        (
            "wrong kind",
            vec![replace(todo, Kind::Title, "DONE")],
            (todo, EditFault::WrongKind(Kind::Title, Kind::Todo)),
            vec![replace(title, Kind::Title, "Pay")],
        ),
        (
            "protected id",
            vec![replace(nth(&doc, Kind::Id, 0), Kind::Id, "y")],
            (nth(&doc, Kind::Id, 0), EditFault::Protected(Kind::Id)),
            vec![replace(nth(&doc, Kind::Value, 0), Kind::Value, "w")],
        ),
        (
            "protected key",
            vec![replace(nth(&doc, Kind::Key, 1), Kind::Key, "OTHER")],
            (nth(&doc, Kind::Key, 1), EditFault::Protected(Kind::Key)),
            vec![replace(nth(&doc, Kind::Value, 0), Kind::Value, "w")],
        ),
        (
            "protected level",
            vec![replace(nth(&doc, Kind::Level, 0), Kind::Level, "**")],
            (nth(&doc, Kind::Level, 0), EditFault::Protected(Kind::Level)),
            vec![replace(title, Kind::Title, "Pay")],
        ),
        (
            "heading replacement that changes the level",
            vec![replace(heading, Kind::Heading, "** TODO other")],
            (heading, EditFault::Protected(Kind::Level)),
            vec![replace(heading, Kind::Heading, "* TODO other")],
        ),
        (
            "id value changed through its line",
            vec![replace(
                nth(&doc, Kind::Property, 0),
                Kind::Property,
                ":ID: y",
            )],
            (nth(&doc, Kind::Id, 0), EditFault::IdentityChanged),
            vec![replace(
                nth(&doc, Kind::Property, 1),
                Kind::Property,
                ":CUSTOM: w",
            )],
        ),
        (
            "id key renamed",
            vec![replace(
                nth(&doc, Kind::Property, 0),
                Kind::Property,
                ":CUSTOM_ID: x",
            )],
            (nth(&doc, Kind::Id, 0), EditFault::IdentityChanged),
            vec![replace(
                nth(&doc, Kind::Property, 1),
                Kind::Property,
                ":CUSTOM: w",
            )],
        ),
        (
            "id line removed",
            vec![remove(nth(&doc, Kind::Property, 0), Kind::Property)],
            (nth(&doc, Kind::Id, 0), EditFault::IdentityChanged),
            vec![remove(nth(&doc, Kind::Property, 1), Kind::Property)],
        ),
        (
            "inserted id repeats an existing one",
            vec![Edit::Insert {
                before: doc.nodes().len(),
                under: Some(second),
                lines: &repeated_id,
            }],
            (doc.nodes().len() + 3, EditFault::RepeatedId),
            vec![Edit::Insert {
                before: doc.nodes().len(),
                under: Some(second),
                lines: &fresh_id,
            }],
        ),
        (
            "line break in a value",
            vec![replace(title, Kind::Title, "a\nb")],
            (title, EditFault::LineBreak),
            vec![replace(title, Kind::Title, "a b")],
        ),
        (
            "carriage return in a line",
            vec![replace(text, Kind::Text, "a\rb")],
            (text, EditFault::LineBreak),
            vec![replace(text, Kind::Text, "a b")],
        ),
        (
            "line break in an inserted line",
            vec![Edit::Insert {
                before: second,
                under: Some(heading),
                lines: &multi,
            }],
            (second, EditFault::LineBreak),
            vec![Edit::Insert {
                before: second,
                under: Some(heading),
                lines: &multi[..1],
            }],
        ),
        (
            "removal of a detail",
            vec![remove(todo, Kind::Todo)],
            (todo, EditFault::LineMismatch),
            vec![remove(text, Kind::Text)],
        ),
        (
            "insertion before a detail",
            vec![Edit::Insert {
                before: todo,
                under: Some(heading),
                lines: &text_line,
            }],
            (todo, EditFault::LineMismatch),
            vec![Edit::Insert {
                before: second,
                under: Some(heading),
                lines: &text_line,
            }],
        ),
        (
            "insertion under a detail",
            vec![Edit::Insert {
                before: second,
                under: Some(todo),
                lines: &text_line,
            }],
            (second, EditFault::LineMismatch),
            vec![Edit::Insert {
                before: second,
                under: Some(heading),
                lines: &text_line,
            }],
        ),
        (
            "insertion before an unknown ordinal",
            vec![Edit::Insert {
                before: 9999,
                under: None,
                lines: &text_line,
            }],
            (9999, EditFault::UnknownOccurrence),
            vec![Edit::Insert {
                before: doc.nodes().len(),
                under: Some(second),
                lines: &text_line,
            }],
        ),
        (
            "overlapping edits",
            vec![
                replace(timestamp, Kind::Timestamp, "<2026-12-12 Sat +1w>"),
                replace(repeater, Kind::Repeater, "+1m"),
            ],
            (repeater, EditFault::Overlap),
            vec![replace(repeater, Kind::Repeater, "+1m")],
        ),
        (
            "unordered edits",
            vec![
                replace(title, Kind::Title, "Pay"),
                replace(todo, Kind::Todo, "DONE"),
            ],
            (todo, EditFault::Unordered),
            vec![
                replace(todo, Kind::Todo, "DONE"),
                replace(title, Kind::Title, "Pay"),
            ],
        ),
        (
            "removal that orphans a drawer line",
            vec![remove(properties, Kind::Properties)],
            (nth(&doc, Kind::Property, 0), EditFault::Restructured),
            vec![remove(nth(&doc, Kind::Property, 1), Kind::Property)],
        ),
        (
            "inserted heading that takes over the note",
            vec![Edit::Insert {
                before: text,
                under: None,
                lines: &heading_line,
            }],
            (text, EditFault::Restructured),
            vec![Edit::Insert {
                before: second,
                under: Some(heading),
                lines: &text_line,
            }],
        ),
        (
            "tag injected through a title",
            vec![replace(title, Kind::Title, "Pay :hidden:")],
            (title, EditFault::Misparsed),
            vec![replace(title, Kind::Title, "Pay rent late")],
        ),
        (
            "line that reparses as another kind",
            vec![replace(text, Kind::Text, "* promoted")],
            (text, EditFault::Misparsed),
            vec![replace(text, Kind::Text, "promoted")],
        ),
        (
            "inserted line of the wrong kind",
            vec![Edit::Insert {
                before: second,
                under: Some(heading),
                lines: &wrong_kind,
            }],
            (second, EditFault::Misparsed),
            vec![Edit::Insert {
                before: second,
                under: Some(heading),
                lines: &text_line,
            }],
        ),
        (
            "inserted line under the wrong parent",
            vec![Edit::Insert {
                before: second,
                under: Some(properties),
                lines: &misplaced,
            }],
            (second, EditFault::Misparsed),
            vec![Edit::Insert {
                before: end_drawer,
                under: Some(properties),
                lines: &ok_property,
            }],
        ),
    ];
    for (name, bad, (at, fault), good) in cases {
        assert_eq!(edit_fault(&doc, &bad), Err((at, fault)), "{name}");
        assert_eq!(edit_fault(&doc, &good), Ok(()), "{name} (valid neighbour)");
    }
}

// A stale base or another profile, and the byte and node limits, refuse
// before and after the edit; one byte less is accepted.
#[test]
fn edit_base_and_limit_refusals() {
    let p = profile();
    let doc = analyze(SOURCE, b"* A\n", &p).unwrap();
    let title = nth(&doc, Kind::Title, 0);
    let grow = |value| Edit::Replace {
        index: title,
        kind: Kind::Title,
        value,
    };
    assert!(doc.edit(doc.id(), &[grow("B")], &p).is_ok());
    assert!(matches!(
        doc.edit("urn:purrdf:org:00", &[grow("B")], &p),
        Err(OrgError::Stale)
    ));
    let other = Profile::new(BASE, &["OTHER"], LIMITS).unwrap();
    assert!(matches!(
        doc.edit(doc.id(), &[grow("B")], &other),
        Err(OrgError::Stale)
    ));
    let tight = Profile::new(
        BASE,
        &[],
        Limits {
            bytes: 5,
            nodes: 3,
            depth: 4,
        },
    )
    .unwrap();
    let doc = analyze(SOURCE, b"* A\n", &tight).unwrap();
    assert_eq!(doc.edit(doc.id(), &[grow("BB")], &tight).unwrap(), "* BB\n");
    assert!(matches!(
        doc.edit(doc.id(), &[grow("BBB")], &tight),
        Err(OrgError::Limit("bytes", 5))
    ));
    // A longer text with room in bytes still stops at the node limit.
    let narrow = Profile::new(
        BASE,
        &[],
        Limits {
            bytes: 100,
            nodes: 3,
            depth: 4,
        },
    )
    .unwrap();
    let doc = analyze(SOURCE, b"* A\n", &narrow).unwrap();
    let note = [NewLine {
        kind: Kind::Text,
        text: "x",
    }];
    let insert = |lines| Edit::Insert {
        before: 3,
        under: Some(0),
        lines,
    };
    assert!(doc.edit(doc.id(), &[insert(&note[..0])], &narrow).is_ok());
    assert!(matches!(
        doc.edit(doc.id(), &[insert(&note)], &narrow),
        Err(OrgError::Limit("nodes", 3))
    ));
}

// Invalid UTF-8 keeps the native cause: an incomplete trailing sequence
// (no error length) differs from an invalid byte (error length one).
#[test]
fn invalid_utf8_keeps_its_cause() {
    use std::error::Error;
    let p = profile();
    assert!(analyze(SOURCE, "\u{c3}\u{a9}".as_bytes(), &p).is_ok());
    for (bytes, valid_up_to, error_len) in [(&b"a\xC3"[..], 1, None), (&b"a\xFF"[..], 1, Some(1))] {
        let err = analyze(SOURCE, bytes, &p).unwrap_err();
        let OrgError::Utf8(cause) = &err else {
            panic!("{err:?}")
        };
        assert_eq!(
            (cause.valid_up_to(), cause.error_len()),
            (valid_up_to, error_len)
        );
        assert!(err.to_string().ends_with("at byte 1"));
        assert!(
            err.source()
                .is_some_and(<dyn Error + 'static>::is::<std::str::Utf8Error>)
        );
    }
}

// An integer field that does not parse keeps its field name and the native
// parse cause, so syntax and range failures differ. A canonical value passes.
#[test]
fn integer_refusals_keep_their_cause() {
    use std::error::Error;
    use std::num::IntErrorKind;
    let p = profile();
    let doc = analyze(SOURCE, b"* TODO Inspect\n", &p).unwrap();
    let data = project(&doc, &p).unwrap();
    for (text, kind) in [
        ("abc", IntErrorKind::InvalidDigit),
        ("4294967296", IntErrorKind::PosOverflow),
    ] {
        let changed = rewrite(&data, |q| {
            on(
                "byteLength",
                RdfTerm::Literal(RdfLiteral::typed(text, XSD_INTEGER)),
            )(q)
        });
        let err = decode_document(&changed, doc.id(), &p).unwrap_err();
        let OrgError::Integer(field, cause) = &err else {
            panic!("{err:?}")
        };
        assert_eq!((*field, cause.kind()), ("byteLength", &kind), "{text}");
        assert!(
            err.source()
                .and_then(|s| s.downcast_ref::<std::num::ParseIntError>())
                .is_some_and(|c| c.kind() == &kind)
        );
    }
    let same = rewrite(&data, |q| {
        on(
            "byteLength",
            RdfTerm::Literal(RdfLiteral::typed("15", XSD_INTEGER)),
        )(q)
    });
    assert!(decode_document(&same, doc.id(), &p).is_ok());
}

const RENAMED: &str = "urn:purrdf:org:ffff";

// The decoder refuses a graph whose revision name is not the content address
// of the text it carries, a draft line whose type is not an IRI, and counts
// beyond the profile's byte and node limits. Each valid neighbour decodes.
#[test]
fn decoder_and_author_limit_and_identity_refusals() {
    let p = profile();
    let doc = analyze(SOURCE, b"* TODO Inspect\n", &p).unwrap();
    let data = project(&doc, &p).unwrap();
    let id = doc.id().to_owned();
    assert!(decode_document(&data, &id, &p).is_ok());
    // Revision name that is not the content address.
    let renamed = rewrite(&data, |q| {
        if q.subject == RdfTerm::iri(id.as_str()) {
            q.subject = RdfTerm::iri(RENAMED);
        }
        if q.object == RdfTerm::iri(id.as_str()) {
            q.object = RdfTerm::iri(RENAMED);
        }
        true
    });
    assert_eq!(
        graph_fault(decode_document(&renamed, RENAMED, &p)),
        GraphFault::RevisionMismatch
    );
    // Declared length above the byte limit.
    let long = rewrite(&data, |q| {
        if q.predicate == format!("{BASE}byteLength") {
            q.object = RdfTerm::Literal(RdfLiteral::typed("70000", XSD_INTEGER));
        }
        true
    });
    assert!(matches!(
        decode_document(&long, &id, &p),
        Err(OrgError::Limit("bytes", 65536))
    ));
    // More line statements than the node limit admits.
    let narrow = Profile::new(BASE, &[], Limits { nodes: 2, ..LIMITS }).unwrap();
    let two = analyze(SOURCE, b"x\ny", &narrow).unwrap();
    let two_data = project(&two, &narrow).unwrap();
    assert!(decode_document(&two_data, two.id(), &narrow).is_ok());
    let mut b = RdfDatasetBuilder::new();
    b.push_dataset(&two_data).unwrap();
    let node = b.intern_iri("https://example.org/extra").unwrap();
    let verbatim = b.intern_iri(&format!("{BASE}verbatim")).unwrap();
    let text = b.intern_literal(RdfLiteral::simple("z")).unwrap();
    b.push_quad(node, verbatim, text, None).unwrap();
    assert!(matches!(
        decode_document(&b.freeze().unwrap(), two.id(), &narrow),
        Err(OrgError::Limit("nodes", 2))
    ));
    // A draft line type that is not an IRI.
    let typed = draft("* ok", "1", false);
    assert!(author(&typed, SOURCE, &p).is_ok());
    let literal_type = rewrite(&typed, |q| {
        if q.predicate == TYPE {
            q.object = RdfTerm::Literal(RdfLiteral::simple("Heading"));
        }
        true
    });
    assert_eq!(
        graph_fault(author(&literal_type, SOURCE, &p)),
        GraphFault::LineTypeNotIri
    );
    // More draft lines than the node limit.
    let one = Profile::new(BASE, &[], Limits { nodes: 1, ..LIMITS }).unwrap();
    assert!(matches!(
        author(&draft("* ok", "1", false), SOURCE, &one),
        Err(OrgError::Limit("nodes", 1))
    ));
}

// A heading ends with at most one authored ID; the first ID of a heading
// without one is accepted.
#[test]
fn a_heading_never_gains_a_second_id() {
    let p = profile();
    let text = "* A\n:PROPERTIES:\n:ID: a\n:END:\n* B\n";
    let doc = analyze(SOURCE, text.as_bytes(), &p).unwrap();
    let end = nth(&doc, Kind::EndDrawer, 0);
    let properties = nth(&doc, Kind::Properties, 0);
    let second = [NewLine {
        kind: Kind::Property,
        text: ":ID: b",
    }];
    let other = [NewLine {
        kind: Kind::Property,
        text: ":OTHER: b",
    }];
    let insert = |lines| Edit::Insert {
        before: end,
        under: Some(properties),
        lines,
    };
    let fault = edit_fault(&doc, &[insert(&second)]).unwrap_err().1;
    assert_eq!(fault, EditFault::MultipleIds);
    assert_eq!(edit_fault(&doc, &[insert(&other)]), Ok(()));
    let b = nth(&doc, Kind::Heading, 1);
    let drawer = [
        NewLine {
            kind: Kind::Properties,
            text: ":PROPERTIES:",
        },
        NewLine {
            kind: Kind::Property,
            text: ":ID: b",
        },
        NewLine {
            kind: Kind::EndDrawer,
            text: ":END:",
        },
    ];
    let first = Edit::Insert {
        before: doc.nodes().len(),
        under: Some(b),
        lines: &drawer,
    };
    assert_eq!(edit_fault(&doc, &[first]), Ok(()));
}

// Every fault family reports its semantic fields through the visitor.
#[test]
fn structured_errors_expose_their_fields() {
    use purrdf_hash::error::{ErrorValue, ErrorVisitor, StructuredError};
    #[derive(Default)]
    struct Collect(Vec<String>);
    impl<'e> ErrorVisitor<'e> for Collect {
        fn variant(&mut self, code: &'static str) {
            self.0.push(format!("variant {code}"));
        }
        fn value(&mut self, name: Option<&'static str>, value: ErrorValue<'e>) {
            let shown = match value {
                ErrorValue::Code(c) => c.to_owned(),
                ErrorValue::Unsigned(n) => n.to_string(),
                ErrorValue::Record(r) | ErrorValue::Cause(r) => {
                    let mut inner = Self::default();
                    r.visit(&mut inner);
                    inner.0.join(",")
                }
                _ => String::from("other"),
            };
            self.0.push(format!("{}={shown}", name.unwrap_or("-")));
        }
        fn begin_list(&mut self, _: Option<&'static str>, _: usize) {}
        fn end_list(&mut self) {}
        fn begin_record(&mut self, _: Option<&'static str>, _: &'static str) {}
        fn end_record(&mut self) {}
    }
    let seen = |error: &OrgError| {
        let mut c = Collect::default();
        error.visit(&mut c);
        c.0
    };
    assert_eq!(
        seen(&OrgError::Profile(ProfileFault::TaskDuplicate(2))),
        [
            "variant org-profile",
            "fault=variant task-duplicate,position=2"
        ]
    );
    assert_eq!(
        seen(&OrgError::Profile(ProfileFault::ZeroLimit("nodes"))),
        [
            "variant org-profile",
            "fault=variant zero-limit,limit=nodes"
        ]
    );
    assert_eq!(
        seen(&OrgError::Graph(GraphFault::MissingField("byteLength"))),
        [
            "variant org-graph",
            "fault=variant missing-field,field=byteLength"
        ]
    );
    assert_eq!(
        seen(&OrgError::Edit(
            7,
            EditFault::WrongKind(Kind::Title, Kind::Todo)
        )),
        [
            "variant org-edit",
            "at=7",
            "fault=variant wrong-kind,stated=Title,found=Todo"
        ]
    );
    assert_eq!(
        seen(&OrgError::Edit(1, EditFault::Protected(Kind::Id))),
        [
            "variant org-edit",
            "at=1",
            "fault=variant protected,kind=Id"
        ]
    );
    assert_eq!(
        seen(&OrgError::Identity(IdentityFault::Repeated)),
        ["variant org-identity", "fault=variant repeated"]
    );
    assert_eq!(
        OrgError::Edit(7, EditFault::WrongKind(Kind::Title, Kind::Todo)).to_string(),
        "Org occurrence 7: stated kind Title but the occurrence is Todo"
    );
}

// The one-ID rule follows each heading through insertions and removals: a
// shifted ordinal neither hides a second ID nor raises a false refusal.
#[test]
fn one_id_rule_follows_shifted_headings() {
    let p = profile();
    let text = "* A\n:PROPERTIES:\n:ID: a1\n:ID: a2\n:END:\n* B\n:PROPERTIES:\n:ID: b1\n:END:\n";
    let doc = analyze(SOURCE, text.as_bytes(), &p).unwrap();
    let first = |kind| nth(&doc, kind, 0);
    let a = nth(&doc, Kind::Heading, 0);
    let b_end = nth(&doc, Kind::EndDrawer, 1);
    let b_props = nth(&doc, Kind::Properties, 1);
    let b2 = [NewLine {
        kind: Kind::Property,
        text: ":ID: b2",
    }];
    let other = [NewLine {
        kind: Kind::Property,
        text: ":OTHER: b",
    }];
    let drop_a = [
        remove(a, Kind::Heading),
        remove(first(Kind::Properties), Kind::Properties),
        remove(nth(&doc, Kind::Property, 0), Kind::Property),
        remove(nth(&doc, Kind::Property, 1), Kind::Property),
        remove(first(Kind::EndDrawer), Kind::EndDrawer),
    ];
    let insert = |lines| Edit::Insert {
        before: b_end,
        under: Some(b_props),
        lines,
    };
    let mut missed = drop_a.to_vec();
    missed.push(insert(&b2));
    assert_eq!(
        edit_fault(&doc, &missed).unwrap_err().1,
        EditFault::MultipleIds
    );
    let mut fine = drop_a.to_vec();
    fine.push(insert(&other));
    assert_eq!(edit_fault(&doc, &fine), Ok(()));
    let title = [NewLine {
        kind: Kind::Directive,
        text: "#+title: t",
    }];
    let shifted = Edit::Insert {
        before: a,
        under: None,
        lines: &title,
    };
    assert_eq!(edit_fault(&doc, &[shifted]), Ok(()));
}

// The ID of the zeroth-section drawer names the document and is protected
// like a heading's: removing it is refused, and a neighbouring edit that keeps
// it is applied.
#[test]
fn document_id_is_protected() {
    let p = profile();
    let text = ":PROPERTIES:\n:ID: file\n:OTHER: x\n:END:\n* H\n";
    let doc = analyze(SOURCE, text.as_bytes(), &p).unwrap();
    let id = nth(&doc, Kind::Property, 0);
    let other = nth(&doc, Kind::Property, 1);
    assert_eq!(
        edit_fault(&doc, &[remove(id, Kind::Property)])
            .unwrap_err()
            .1,
        EditFault::IdentityChanged
    );
    assert_eq!(edit_fault(&doc, &[remove(other, Kind::Property)]), Ok(()));
}

// A comment needs a space or the line end after its hash. The leading comment
// lets a zeroth-section property drawer carry the document ID; a hash and a
// tab is a paragraph, so the drawer is generic and names nothing.
#[test]
fn a_hash_and_tab_is_not_a_comment() {
    let p = profile();
    for (lead, protected) in [("# \n", true), ("#\n", true), ("#\t\n", false)] {
        let text = format!("{lead}:PROPERTIES:\n:ID: file\n:END:\n* H\n");
        let doc = analyze(SOURCE, text.as_bytes(), &p).unwrap();
        let drawer = (0..doc.nodes().len()).any(|i| doc.nodes()[i].kind == Kind::Id);
        assert_eq!(drawer, protected, "{lead:?}");
    }
}
