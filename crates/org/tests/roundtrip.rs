// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Verify the cover, authoring and revision laws using synthetic notebook edits.

use purrdf_core::{
    RdfLiteral,
    ir::{RdfDataset, RdfDatasetBuilder},
    vocab::rdf::TYPE,
};
use purrdf_org::{
    Edit, Kind, Limits, OrgError, Profile, analyze, author, decode_document, project,
};
use purrdf_xsd::datatype::XSD_INTEGER;
use std::sync::Arc;

const BASE: &str = "https://example.org/org#";
const SOURCE: &str = "https://example.org/notebook";
const LIMITS: Limits = Limits {
    bytes: 65536,
    nodes: 4096,
    depth: 512,
};
fn profile() -> Profile<'static> {
    Profile::new(BASE, &["TODO", "NEXT", "DONE"], LIMITS).expect("profile")
}

const EMACS: &str = concat!(
    "\u{feff}#+title: Example\r\n# comment\r\n* TODO [#A] Find λ  :work:@desk:\r\n",
    "SCHEDULED: <2028-02-29 Tue ++1y> DEADLINE: <2028-03-01 Wed>\n",
    ":PROPERTIES:\n:ID: abc\n:CUSTOM: untouched\n:END:\n:LOGBOOK:\n",
    "- State \"TODO\" [2027-01-01 Fri]\n:END:\n** Find λ\n",
    "- [ ] [[attachment:scan.pdf]] [cite:@sample] [[id:abc][up]]\n",
    "| name | price |\r#+begin_src emacs-lisp\n* TODO fake\n(eval nil)\n#+end_src\n",
    "#+include: \"ignored\"\n%%(ignored)\n{{{macro}}}\n# Local Variables:\n# eval: (error)\n# End:"
);

#[test]
fn exact_reconstruction_and_typed_edits() {
    let p = profile();
    let doc = analyze(SOURCE, EMACS.as_bytes(), &p).unwrap();
    let graph = project(&doc, &p).unwrap();
    let recovered = decode_document(&graph, doc.id(), &p).unwrap();
    assert_eq!(recovered, EMACS);
    let doc = analyze(SOURCE, recovered.as_bytes(), &p).unwrap();
    assert!(doc.nodes().is_sorted_by_key(|node| node.span.start));
    let field = |kind| {
        doc.nodes()
            .iter()
            .position(|n| n.kind == kind)
            .expect("typed occurrence")
    };
    let heading = doc.heading("abc").unwrap();
    assert_eq!(
        doc.nodes()
            .iter()
            .filter(|n| n.kind == Kind::Heading)
            .map(|n| n.parent)
            .collect::<Vec<_>>(),
        [None, Some(heading)]
    );
    for kind in [
        Kind::Comment,
        Kind::Directive,
        Kind::Priority,
        Kind::Tag,
        Kind::Planning,
        Kind::Deadline,
        Kind::Logbook,
        Kind::Table,
        Kind::Source,
        Kind::Diary,
        Kind::Link,
        Kind::Attachment,
        Kind::Citation,
        Kind::ListItem,
    ] {
        field(kind);
    }
    let edits = [
        (Kind::Todo, "NEXT"),
        (Kind::Title, "Review λ"),
        (Kind::Repeater, ".+2m"),
        (Kind::Checkbox, "[X]"),
    ]
    .map(|(kind, value)| Edit {
        index: field(kind),
        kind,
        value,
    });
    let edited = doc.edit(doc.id(), &edits, &p).unwrap();
    assert_eq!(
        edited,
        EMACS
            .replacen("TODO", "NEXT", 1)
            .replacen("Find λ", "Review λ", 1)
            .replace("++1y", ".+2m")
            .replace("[ ]", "[X]")
    );
    let after = analyze(SOURCE, edited.as_bytes(), &p).unwrap();
    assert_eq!(after.heading("abc").unwrap(), heading);
    assert_ne!(after.id(), doc.id());
    assert!(matches!(
        after.edit(doc.id(), &edits, &p),
        Err(OrgError::Stale)
    ));
    let overlap = [
        Edit {
            index: field(Kind::Timestamp),
            kind: Kind::Timestamp,
            value: "<2028-02-29 Tue ++1y>",
        },
        Edit {
            index: field(Kind::Repeater),
            kind: Kind::Repeater,
            value: "+1m",
        },
    ];
    assert!(doc.edit(doc.id(), &overlap, &p).is_err());
    let doc = analyze(SOURCE, b"* Plain title", &p).unwrap();
    let title = doc
        .nodes()
        .iter()
        .position(|n| n.kind == Kind::Title)
        .unwrap();
    for value in ["title\n* another heading", "title :hidden:"] {
        assert!(
            doc.edit(
                doc.id(),
                &[Edit {
                    index: title,
                    kind: Kind::Title,
                    value
                }],
                &p
            )
            .is_err()
        );
    }
}

#[test]
fn mobile_rewrite_and_ambiguous_ids_preserve_the_originals() {
    let p = profile();
    let item = "* NEXT Example\n  :PROPERTIES:\n  :ID: shared\n  :END:\n";
    for text in [
        "",
        "\r\n",
        "* ",
        "😀\r* λ\n#+BEGIN_SRC\n** unfinished",
        item,
        &item.repeat(2),
    ] {
        let doc = analyze(SOURCE, text.as_bytes(), &p).unwrap();
        let data = project(&doc, &p).unwrap();
        assert_eq!(decode_document(&data, doc.id(), &p).unwrap(), text);
        assert_eq!(doc.heading("shared").is_ok(), text == item);
    }
}

#[test]
fn forged_fields_and_mixed_graphs_fail_closed() {
    let p = profile();
    let doc = analyze(SOURCE, b"* TODO Inspect\n", &p).unwrap();
    let data = project(&doc, &p).unwrap();
    for field in [
        "verbatim",
        "value",
        "ordinal",
        "parent",
        "byteStart",
        "unexpected",
    ] {
        let mut b = RdfDatasetBuilder::new();
        b.push_dataset(&data).unwrap();
        let node = b.intern_iri(&format!("{}#0", doc.id())).unwrap();
        let pred = b.intern_iri(&format!("{BASE}{field}")).unwrap();
        let forged = b.intern_literal(RdfLiteral::simple("forged")).unwrap();
        b.push_quad(node, pred, forged, None).unwrap();
        assert!(decode_document(&b.freeze().unwrap(), doc.id(), &p).is_err());
    }
    let mut b = RdfDatasetBuilder::new();
    for (i, q) in data.quads().enumerate() {
        let mut row = data.to_owned_quad(i, q);
        if row.predicate == format!("{BASE}value") {
            row.object = purrdf_core::RdfTerm::Literal(RdfLiteral::simple("other"));
        }
        b.push_owned_quad(&row).unwrap();
    }
    let forged = b.freeze().unwrap();
    assert_eq!(forged.quad_count(), data.quad_count());
    assert!(decode_document(&forged, doc.id(), &p).is_err());
    let other = Profile::new(BASE, &["OTHER"], LIMITS).unwrap();
    assert!(decode_document(&data, doc.id(), &other).is_err());
    assert!(project(&doc, &other).is_err());
    assert_eq!(
        decode_document(&data, doc.id(), &p).unwrap(),
        "* TODO Inspect\n"
    );
}

fn draft(first: &str, ordinal: &str) -> Arc<RdfDataset> {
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
    b.freeze().unwrap()
}

#[test]
fn fresh_draft_requires_complete_order_and_matching_syntax() {
    let p = profile();
    let small = Profile::new(
        BASE,
        &["TODO"],
        Limits {
            bytes: 12,
            ..LIMITS
        },
    )
    .unwrap();
    assert!(matches!(
        author(&draft("* TODO Draft", "1"), SOURCE, &small),
        Err(OrgError::Limit("bytes", 12))
    ));
    assert_eq!(
        author(&draft("* TODO Draft", "1"), SOURCE, &p).unwrap(),
        "* TODO Draft\n- [ ] check\n"
    );
    for (text, n) in [
        ("not a heading", "1"),
        ("* title\n* injected", "1"),
        ("* ok", "0"),
        ("* ok", "2"),
        ("* ok", "01"),
    ] {
        assert!(author(&draft(text, n), SOURCE, &p).is_err());
    }
}

#[test]
fn portable_bounds_are_inclusive_and_structure_is_iterative() {
    let p = Profile::new(
        BASE,
        &[],
        Limits {
            bytes: 4,
            nodes: 3,
            depth: 1,
        },
    )
    .unwrap();
    assert!(analyze(SOURCE, b"* ab", &p).is_ok());
    for bytes in [b"* abc".as_slice(), b"** a", b"* a\n\n", b"\xff"] {
        assert!(analyze(SOURCE, bytes, &p).is_err());
    }
    let p = Profile::new(BASE, &[], Limits { nodes: 2, ..LIMITS }).unwrap();
    assert!(analyze(SOURCE, b"x\ny", &p).is_ok());
    assert!(analyze(SOURCE, b"x\ny\nz", &p).is_err());
    let mut text = String::new();
    for n in 1..=256 {
        text.extend(std::iter::repeat_n('*', n));
        text.push_str(" heading\n");
    }
    let p = profile();
    let doc = analyze(SOURCE, text.as_bytes(), &p).unwrap();
    assert_eq!(
        decode_document(&project(&doc, &p).unwrap(), doc.id(), &p).unwrap(),
        text
    );
}
