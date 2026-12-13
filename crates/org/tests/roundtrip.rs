// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Verify the cover, authoring and revision laws using synthetic notebook edits.

use purrdf_org::{
    Edit, IdentityFault, Kind, Limits, OrgError, Profile, analyze, decode_document, project,
};

mod support;
use support::profile;

const BASE: &str = "https://example.org/org#";
const SOURCE: &str = "https://example.org/notebook";
const LIMITS: Limits = Limits {
    bytes: 65536,
    nodes: 4096,
    depth: 512,
};

const EMACS: &str = concat!(
    "\u{feff}#+title: Example\r\n# comment\r\n* TODO [#A] Find λ  :work:@desk:\r\n",
    "SCHEDULED: <2028-02-29 Tue ++1y> DEADLINE: <2028-03-01 Wed>\n",
    ":PROPERTIES:\n:ID: abc\n:CUSTOM: untouched\n:END:\n:LOGBOOK:\n",
    "- State \"TODO\" [2027-01-01 Fri]\n:END:\n** Find λ\n",
    "- [ ] [[attachment:scan.pdf]] [cite:@sample] [[id:abc][up]]\n",
    "| name | price |\r#+begin_src emacs-lisp\n(fake nil)\n(eval nil)\n#+end_src\n",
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
    .map(|(kind, value)| Edit::Replace {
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
}

fn line_kinds(text: &str) -> Vec<Kind> {
    let p = profile();
    let doc = analyze(SOURCE, text.as_bytes(), &p).unwrap();
    doc.nodes()
        .iter()
        .filter(|n| n.line)
        .map(|n| n.kind)
        .collect()
}

/// Block and drawer structure follows the Org element parser: an opener is an
/// element only when its closing line precedes the next heading, and a
/// property drawer only directly after a heading or its planning line. Each
/// unclosed or misplaced case sits beside the well-formed neighbour.
#[test]
fn blocks_and_drawers_need_a_closing_line_before_the_next_heading() {
    use Kind::*;
    for (text, expected) in [
        (
            "* A\n#+begin_quote\n* B\n** C\n",
            vec![Heading, Text, Heading, Heading],
        ),
        (
            "* A\n#+begin_quote\nq\n#+end_quote\n* B\n",
            vec![Heading, Block, Body, EndBlock, Heading],
        ),
        (
            "* A\n#+begin_src sh\n* B\n#+end_src\n",
            vec![Heading, Text, Heading, Directive],
        ),
        (
            "* A\n#+begin_src sh\n#+end_example\n#+END_SRC\n",
            vec![Heading, Source, Body, EndBlock],
        ),
        ("* A\n:note:\ntext\n* B", vec![Heading, Text, Text, Heading]),
        (
            "* A\n:note:\ntext\n:END:\n",
            vec![Heading, Drawer, Text, EndDrawer],
        ),
        (
            "* A\n:PROPERTIES:\n:ID: x\n* B\n",
            vec![Heading, Text, Text, Heading],
        ),
        (
            "* A\nCLOSED: [2024-01-02 Tue]\n:PROPERTIES:\n:ID: x\n:END:\n",
            vec![Heading, Planning, Properties, Property, EndDrawer],
        ),
        (
            "* A\ntext\n:PROPERTIES:\n:ID: x\n:END:\n",
            vec![Heading, Text, Drawer, Text, EndDrawer],
        ),
        (
            ":PROPERTIES:\n:ID: file-id\n:END:\n#+title: x\n* H\n",
            vec![Properties, Property, EndDrawer, Directive, Heading],
        ),
        (
            "# c\n# d\n:PROPERTIES:\n:ID: f\n:END:\n",
            vec![Comment, Comment, Properties, Property, EndDrawer],
        ),
        (
            "text\n:PROPERTIES:\n:ID: f\n:END:\n",
            vec![Text, Drawer, Text, EndDrawer],
        ),
        (
            "\n:PROPERTIES:\n:ID: f\n:END:\n",
            vec![Blank, Drawer, Text, EndDrawer],
        ),
        (
            "#+title: x\n:PROPERTIES:\n:ID: f\n:END:\n",
            vec![Directive, Drawer, Text, EndDrawer],
        ),
        (
            "* A\n# c\n:PROPERTIES:\n:ID: f\n:END:\n",
            vec![Heading, Comment, Drawer, Text, EndDrawer],
        ),
        (
            "* A\n:note:\n#+begin_src\n:END:\n#+end_src\n",
            vec![Heading, Drawer, Text, EndDrawer, Directive],
        ),
    ] {
        assert_eq!(line_kinds(text), expected, "{text:?}");
    }
}

/// A property drawer outside the heading position carries no identity, while
/// the same drawer directly under a heading does.
#[test]
fn only_a_property_drawer_under_its_heading_names_an_identity() {
    let p = profile();
    let id = |text: &str| {
        analyze(SOURCE, text.as_bytes(), &p)
            .unwrap()
            .heading("x")
            .map_err(|e| match e {
                OrgError::Identity(fault) => fault,
                other => panic!("{other}"),
            })
    };
    assert_eq!(id("* A\n:PROPERTIES:\n:ID: x\n:END:\n"), Ok(0));
    // A file-level ID names no heading.
    assert_eq!(
        id(":PROPERTIES:\n:ID: x\n:END:\n* A\n"),
        Err(IdentityFault::Unowned)
    );
    for text in [
        "* A\n:PROPERTIES:\n:ID: x\n* B\n",
        "* A\nbody\n:PROPERTIES:\n:ID: x\n:END:\n",
    ] {
        assert_eq!(id(text), Err(IdentityFault::Missing), "{text:?}");
    }
}

/// An unclosed bracket neither hides a later valid construct on its line nor
/// makes scanning quadratic.
#[test]
fn unclosed_brackets_do_not_stop_the_line() {
    let p = Profile::new(
        BASE,
        &[],
        Limits {
            bytes: 1 << 20,
            nodes: 1 << 20,
            depth: 8,
        },
    )
    .unwrap();
    let kinds = |text: &str| {
        analyze(SOURCE, text.as_bytes(), &p)
            .unwrap()
            .nodes()
            .iter()
            .filter(|n| !n.line)
            .map(|n| n.kind)
            .collect::<Vec<_>>()
    };
    assert_eq!(kinds("x [[ y <2024-01-02 Tue>"), [Kind::Timestamp]);
    assert_eq!(kinds("x [cite: y <2024-01-02 Tue>"), [Kind::Timestamp]);
    assert_eq!(
        kinds("x [2024-01-02 Tue <2024-01-02 Tue>"),
        [Kind::Timestamp]
    );
    assert_eq!(
        kinds("x [[a][b]] <2024-01-02 Tue>"),
        [Kind::Link, Kind::Timestamp]
    );
    let hostile = "[[".repeat(100_000);
    assert_eq!(kinds(&hostile).len(), 0);
    let mut openers = String::new();
    for i in 0..30_000 {
        openers.push_str("#+begin_n");
        openers.push_str(&i.to_string());
        openers.push('\n');
    }
    let doc = analyze(SOURCE, openers.as_bytes(), &p).unwrap();
    assert!(doc.nodes().iter().all(|n| n.kind == Kind::Text));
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
    for (bytes, resource) in [
        (b"* abc".as_slice(), "bytes"),
        (b"** a", "depth"),
        (b"* a\n\n", "bytes"),
    ] {
        assert!(
            matches!(analyze(SOURCE, bytes, &p), Err(OrgError::Limit(r, _)) if r == resource),
            "{bytes:?}"
        );
    }
    let p = Profile::new(BASE, &[], Limits { nodes: 2, ..LIMITS }).unwrap();
    assert!(analyze(SOURCE, b"x\ny", &p).is_ok());
    assert!(matches!(
        analyze(SOURCE, b"x\ny\nz", &p),
        Err(OrgError::Limit("nodes", 2))
    ));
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

/// Org word-constituent drawer names, property names with colons, links that
/// never span a bracket, and an empty property value that takes a value.
#[test]
fn drawer_property_and_link_forms_follow_org() {
    use Kind::*;
    assert_eq!(
        line_kinds("* A\n:ÄRGER:\nx\n:END:\n"),
        [Heading, Drawer, Text, EndDrawer]
    );
    assert_eq!(
        line_kinds("* A\n:PROPERTIES:\n:a:b: v\n:END:\n"),
        [Heading, Properties, Property, EndDrawer]
    );
    let p = profile();
    let kinds = |text: &str| {
        analyze(SOURCE, text.as_bytes(), &p)
            .unwrap()
            .nodes()
            .iter()
            .filter(|n| !n.line)
            .map(|n| n.kind)
            .collect::<Vec<_>>()
    };
    // The unclosed opener does not swallow the later link.
    assert_eq!(kinds("x [[ y [[a]] z"), [Link]);
    assert_eq!(kinds("x [[a][b]] [[c]]"), [Link, Link]);
    assert_eq!(kinds("x [[a][b [[c]]"), [Link]);
}

/// A property drawer needs every line between its opener and its end to be a
/// property line, as in Org; any other line makes a generic drawer whose
/// `:ID:` is no identity. The text round trips either way.
#[test]
fn a_property_drawer_holds_only_property_lines() {
    use Kind::*;
    let p = profile();
    for (text, kinds) in [
        (
            "* A\n:PROPERTIES:\nnote\n:ID: x\n:END:\n",
            vec![Heading, Drawer, Text, Text, EndDrawer],
        ),
        (
            "* A\n:PROPERTIES:\n\n:ID: x\n:END:\n",
            vec![Heading, Drawer, Blank, Text, EndDrawer],
        ),
        (
            "* A\n:PROPERTIES:\n# c\n:ID: x\n:END:\n",
            vec![Heading, Drawer, Comment, Text, EndDrawer],
        ),
        (
            "* A\n:PROPERTIES:\n:ID:x\n:ID: x\n:END:\n",
            vec![Heading, Drawer, Text, Text, EndDrawer],
        ),
        (
            "* A\n:PROPERTIES:\n  :ID: x\n:NAME+: v\n:EMPTY:\n:END:\n",
            vec![Heading, Properties, Property, Property, Property, EndDrawer],
        ),
    ] {
        assert_eq!(line_kinds(text), kinds, "{text:?}");
        let doc = analyze(SOURCE, text.as_bytes(), &p).unwrap();
        let data = project(&doc, &p).unwrap();
        assert_eq!(decode_document(&data, doc.id(), &p).unwrap(), text);
        assert_eq!(doc.heading("x").is_ok(), kinds[1] == Properties, "{text:?}");
    }
    // Many generic drawers stay linear.
    let wide = Profile::new(
        BASE,
        &[],
        Limits {
            bytes: 1 << 22,
            nodes: 1 << 20,
            depth: 8,
        },
    )
    .unwrap();
    let many = "* A\n:PROPERTIES:\nx\n:END:\n".repeat(20_000);
    assert!(analyze(SOURCE, many.as_bytes(), &wide).is_ok());
}

/// Links need a nonempty path and description, and a comment needs a space or
/// the end of the line after its hash.
#[test]
fn empty_link_parts_and_hash_without_space() {
    let p = profile();
    let details = |text: &str| {
        analyze(SOURCE, text.as_bytes(), &p)
            .unwrap()
            .nodes()
            .iter()
            .filter(|n| !n.line)
            .map(|n| n.kind)
            .collect::<Vec<_>>()
    };
    assert_eq!(details("x [[]] [[a][]] [[a][b]]"), [Kind::Link]);
    assert_eq!(
        line_kinds("#\tc\n# c\n#\n"),
        [Kind::Text, Kind::Comment, Kind::Comment]
    );
}

/// Whether the document holds a node of `kind` spelled `text`.
fn has(text: &str, kind: Kind, spelling: &str) -> bool {
    let doc = analyze("https://example.org/notebook", text.as_bytes(), &profile()).unwrap();
    (0..doc.nodes().len()).any(|i| doc.nodes()[i].kind == kind && doc.spelling(i) == Some(spelling))
}

/// Tags use Emacs `[:alnum:]`, which is Letter, Mark, `Nd` and `Nl`: a
/// combining mark and a letter number belong to a tag, a superscript and an
/// enclosed digit do not.
#[test]
fn tag_characters_are_the_emacs_alphanumerics() {
    for (tag, tagged) in [
        ("cafe\u{301}", true),
        ("caf\u{e9}", true),
        ("\u{2160}", true),
        ("a\u{663}", true),
        ("a_@#%", true),
        ("x\u{b2}", false),
        ("\u{2460}", false),
        ("a-b", false),
    ] {
        let text = format!("* T :{tag}:\n");
        assert_eq!(has(&text, Kind::Tag, tag), tagged, "{tag:?}");
        assert_eq!(has(&text, Kind::Title, "T"), tagged, "{tag:?}");
    }
}

/// Drawer names are the word constituents of the Org syntax table plus `-`
/// and `_`: superscripts, apostrophes, symbols and emoji belong to a name, and
/// the modifier letters and feminine ordinal that Emacs treats as punctuation
/// do not.
#[test]
fn drawer_names_are_org_word_constituents() {
    for (name, drawer) in [
        ("NOTE\u{301}", true),
        ("NOTE_a-b", true),
        ("NOTE\u{b2}", true),
        ("Bob's", true),
        ("a$b", true),
        ("a\u{b7}b", true),
        ("a\u{1f600}", true),
        ("NOTE@", false),
        ("a\u{aa}", false),
        ("a\u{2d0}", false),
        ("a\u{e46}", false),
        ("a\u{1fbf0}", false),
        ("a b", false),
    ] {
        let text = format!("* T\n:{name}:\nx\n:END:\n");
        let doc = analyze("https://example.org/notebook", text.as_bytes(), &profile()).unwrap();
        let found = (0..doc.nodes().len()).any(|i| doc.nodes()[i].kind == Kind::Drawer);
        assert_eq!(found, drawer, "{name:?}");
    }
}

/// A priority is one ASCII letter of either case or 0 to 64 without a
/// leading zero.
#[test]
fn priority_cookies_follow_org() {
    for (cookie, priority) in [
        ("A", true),
        ("a", true),
        ("0", true),
        ("64", true),
        ("65", false),
        ("01", false),
        ("AB", false),
        ("\u{e9}", false),
    ] {
        let text = format!("* [#{cookie}] x\n");
        assert_eq!(
            has(&text, Kind::Priority, &format!("[#{cookie}]")),
            priority,
            "{cookie:?}"
        );
    }
}
