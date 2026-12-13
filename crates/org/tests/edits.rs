// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Typed edits that model what Emacs Org and Orgzly-style clients do to a
//! notebook. Each result is compared byte for byte with the original text
//! changed only where the edit applies, so every untouched byte range,
//! including the line endings of untouched lines, is proved preserved.

use purrdf_org::{Document, Edit, Kind, NewLine, analyze};

mod support;
use support::profile;

const SOURCE: &str = "https://example.org/notebook";

/// The notebook with every line ended by `nl` and no final ending.
fn notebook(nl: &str) -> String {
    [
        "#+title: Notes",
        "* TODO Pay rent",
        ":PROPERTIES:",
        ":ID: rent",
        ":END:",
        "Call the landlord",
        "* TODO Water plants",
        "SCHEDULED: <2026-12-12 Sat +1w>",
        ":PROPERTIES:",
        ":ID: water",
        ":END:",
        "| plant | liters |",
        "| fern | 1 |",
        "#+begin_quote",
        "Keep it green",
        "#+end_quote",
        "* Archive",
        "last line",
    ]
    .join(nl)
}

const ENDINGS: [&str; 3] = ["\n", "\r\n", "\r"];

fn lines_of(doc: &Document<'_>) -> Vec<usize> {
    (0..doc.nodes().len())
        .filter(|&i| doc.nodes()[i].line)
        .collect()
}

/// Ordinal of the line that starts with `prefix`, after ordinal `from`.
fn line(doc: &Document<'_>, prefix: &str, from: usize) -> usize {
    lines_of(doc)
        .into_iter()
        .find(|&i| {
            i >= from
                && doc
                    .spelling(i)
                    .is_some_and(|s| s.strip_prefix('\u{feff}').unwrap_or(s).starts_with(prefix))
        })
        .unwrap_or_else(|| panic!("no line {prefix:?}"))
}

/// Ordinal of the first detail of `kind` owned by the line at `owner`.
fn detail(doc: &Document<'_>, owner: usize, kind: Kind) -> usize {
    (owner + 1..doc.nodes().len())
        .take_while(|&i| !doc.nodes()[i].line)
        .find(|&i| doc.nodes()[i].kind == kind)
        .unwrap_or_else(|| panic!("no {kind:?}"))
}

fn run(text: &str, edits: &[Edit<'_>]) -> String {
    let p = profile();
    let doc = analyze(SOURCE, text.as_bytes(), &p).unwrap();
    let out = doc.edit(doc.id(), edits, &p).unwrap();
    // The result is itself a valid revision.
    analyze(SOURCE, out.as_bytes(), &p).unwrap();
    out
}

/// Marking an item done sets its state and inserts a CLOSED planning line
/// directly under the heading, ahead of its property drawer.
#[test]
fn marking_done_inserts_a_closed_planning_line() {
    for nl in ENDINGS {
        let text = notebook(nl);
        let p = profile();
        let doc = analyze(SOURCE, text.as_bytes(), &p).unwrap();
        let heading = doc.heading("rent").unwrap();
        let drawer = line(&doc, ":PROPERTIES:", heading);
        let closed = [NewLine {
            kind: Kind::Planning,
            text: "CLOSED: [2026-12-12 Sat 09:00]",
        }];
        let out = run(
            &text,
            &[
                Edit::Replace {
                    index: detail(&doc, heading, Kind::Todo),
                    kind: Kind::Todo,
                    value: "DONE",
                },
                Edit::Insert {
                    before: drawer,
                    under: Some(heading),
                    lines: &closed,
                },
            ],
        );
        let expected = text
            .replacen("* TODO Pay rent", "* DONE Pay rent", 1)
            .replacen(
                &format!(":PROPERTIES:{nl}:ID: rent"),
                &format!("CLOSED: [2026-12-12 Sat 09:00]{nl}:PROPERTIES:{nl}:ID: rent"),
                1,
            );
        assert_eq!(out, expected);
        let after = analyze(SOURCE, out.as_bytes(), &p).unwrap();
        assert_eq!(after.heading("rent").unwrap(), heading);
    }
}

/// Completing a repeating task moves its repeating timestamp, adds a
/// `LAST_REPEAT` property inside the property drawer and starts a LOGBOOK
/// drawer with the state change.
#[test]
fn completing_a_repeating_task_logs_it() {
    for nl in ENDINGS {
        let text = notebook(nl);
        let p = profile();
        let doc = analyze(SOURCE, text.as_bytes(), &p).unwrap();
        let heading = doc.heading("water").unwrap();
        let props = line(&doc, ":PROPERTIES:", heading);
        let end = line(&doc, ":END:", props);
        let table = line(&doc, "| plant", end);
        let repeat = [NewLine {
            kind: Kind::Property,
            text: ":LAST_REPEAT: [2026-12-12 Sat 10:00]",
        }];
        let log = [
            NewLine {
                kind: Kind::Logbook,
                text: ":LOGBOOK:",
            },
            NewLine {
                kind: Kind::ListItem,
                text: "- State \"DONE\" from \"TODO\" [2026-12-12 Sat 10:00]",
            },
            NewLine {
                kind: Kind::EndDrawer,
                text: ":END:",
            },
        ];
        let out = run(
            &text,
            &[
                Edit::Replace {
                    index: detail(&doc, line(&doc, "SCHEDULED", heading), Kind::Timestamp),
                    kind: Kind::Timestamp,
                    value: "<2026-12-19 Sat +1w>",
                },
                Edit::Insert {
                    before: end,
                    under: Some(props),
                    lines: &repeat,
                },
                Edit::Insert {
                    before: table,
                    under: Some(heading),
                    lines: &log,
                },
            ],
        );
        let expected = text
            .replacen("<2026-12-12 Sat +1w>", "<2026-12-19 Sat +1w>", 1)
            .replacen(
                &format!(":ID: water{nl}:END:{nl}"),
                &format!(
                    ":ID: water{nl}:LAST_REPEAT: [2026-12-12 Sat 10:00]{nl}:END:{nl}\
                     :LOGBOOK:{nl}- State \"DONE\" from \"TODO\" [2026-12-12 Sat 10:00]{nl}:END:{nl}"
                ),
                1,
            );
        assert_eq!(out, expected);
    }
}

/// A note is appended below a section's body, before the next heading, and at
/// the end of a document whose last line has no ending, which gains the
/// document's own ending and nothing else.
#[test]
fn adding_notes_keeps_the_endings_of_untouched_lines() {
    for nl in ENDINGS {
        let text = notebook(nl);
        let p = profile();
        let doc = analyze(SOURCE, text.as_bytes(), &p).unwrap();
        let water = doc.heading("water").unwrap();
        let archive = line(&doc, "* Archive", 0);
        let note = [NewLine {
            kind: Kind::Text,
            text: "Fertilised the ferns.",
        }];
        let tail = [NewLine {
            kind: Kind::ListItem,
            text: "- ping",
        }];
        let out = run(
            &text,
            &[
                Edit::Insert {
                    before: archive,
                    under: Some(water),
                    lines: &note,
                },
                Edit::Insert {
                    before: doc.nodes().len(),
                    under: Some(archive),
                    lines: &tail,
                },
            ],
        );
        let expected = text
            .replacen(
                &format!("* Archive{nl}"),
                &format!("Fertilised the ferns.{nl}* Archive{nl}"),
                1,
            )
            .replace("last line", &format!("last line{nl}- ping{nl}"));
        assert_eq!(out, expected);
    }
}

/// Inserted lines take the ending that precedes them, so a notebook with mixed
/// endings gets the neighbouring ending and every other line is untouched.
#[test]
fn mixed_endings_are_preserved_and_followed() {
    let text = "\u{feff}* A\r\ntext\n* B\r";
    let p = profile();
    let doc = analyze(SOURCE, text.as_bytes(), &p).unwrap();
    let b = line(&doc, "* B", 0);
    let a = line(&doc, "* A", 0);
    let title = [NewLine {
        kind: Kind::Directive,
        text: "#+title: T",
    }];
    let note = [NewLine {
        kind: Kind::Text,
        text: "note",
    }];
    let out = run(
        text,
        &[
            Edit::Insert {
                before: a,
                under: None,
                lines: &title,
            },
            Edit::Insert {
                before: b,
                under: Some(a),
                lines: &note,
            },
        ],
    );
    assert_eq!(out, "\u{feff}#+title: T\r\n* A\r\ntext\nnote\n* B\r");
}

/// Changing a note body, a block body line and a table row replaces only the
/// content of that line and keeps its ending; the new text may add details.
#[test]
fn line_content_replacement_keeps_endings() {
    for nl in ENDINGS {
        let text = notebook(nl);
        let p = profile();
        let doc = analyze(SOURCE, text.as_bytes(), &p).unwrap();
        let rent = line(&doc, "Call the landlord", 0);
        let row = line(&doc, "| fern", 0);
        let body = line(&doc, "Keep it green", 0);
        let out = run(
            &text,
            &[
                Edit::Replace {
                    index: rent,
                    kind: Kind::Text,
                    value: "Paid the landlord on <2026-12-12 Sat>",
                },
                Edit::Replace {
                    index: row,
                    kind: Kind::Table,
                    value: "| fern | 2 |",
                },
                Edit::Replace {
                    index: body,
                    kind: Kind::Body,
                    value: "Keep it green and wet",
                },
            ],
        );
        let expected = text
            .replace("Call the landlord", "Paid the landlord on <2026-12-12 Sat>")
            .replace("| fern | 1 |", "| fern | 2 |")
            .replace("Keep it green", "Keep it green and wet");
        assert_eq!(out, expected);
    }
}

/// Removing a note, or a block with all its lines, deletes whole lines and
/// leaves the others byte for byte.
#[test]
fn removing_lines_and_blocks() {
    for nl in ENDINGS {
        let text = notebook(nl);
        let p = profile();
        let doc = analyze(SOURCE, text.as_bytes(), &p).unwrap();
        let open = line(&doc, "#+begin_quote", 0);
        let body = line(&doc, "Keep it green", open);
        let close = line(&doc, "#+end_quote", body);
        let note = line(&doc, "Call the landlord", 0);
        let out = run(
            &text,
            &[
                Edit::Remove {
                    index: note,
                    kind: Kind::Text,
                },
                Edit::Remove {
                    index: open,
                    kind: Kind::Block,
                },
                Edit::Remove {
                    index: body,
                    kind: Kind::Body,
                },
                Edit::Remove {
                    index: close,
                    kind: Kind::EndBlock,
                },
            ],
        );
        let expected = text
            .replacen(&format!("Call the landlord{nl}"), "", 1)
            .replacen(
                &format!("#+begin_quote{nl}Keep it green{nl}#+end_quote{nl}"),
                "",
                1,
            );
        assert_eq!(out, expected);
    }
}

/// Setting or clearing state, priority and tags, and changing the title of a
/// heading, replace the heading line at its level; the surrounding lines and
/// the heading's authored ID are untouched.
#[test]
fn heading_lines_take_state_priority_tags_and_links() {
    for nl in ["\n", "\r\n"] {
        let tail = format!("{nl}note{nl}");
        for (from, to) in [
            ("* Buy milk", "* TODO Buy milk"),
            ("* TODO Buy milk", "* Buy milk"),
            ("* TODO Buy milk", "* DONE Buy milk"),
            ("* Buy milk", "* Buy milk :home:errand:"),
            ("* Buy milk :home:", "* Buy milk"),
            ("* Buy milk", "* [#A] Buy milk"),
            ("* Buy milk", "* Buy [[https://example.org/m][milk]]"),
        ] {
            let text = format!("{from}{tail}");
            let out = run(
                &text,
                &[Edit::Replace {
                    index: 0,
                    kind: Kind::Heading,
                    value: to,
                }],
            );
            assert_eq!(out, format!("{to}{tail}"), "{from:?}");
        }
        let with_id = format!("* Buy milk{nl}:PROPERTIES:{nl}:ID: m{nl}:END:{nl}note{nl}");
        let p = profile();
        let doc = analyze(SOURCE, with_id.as_bytes(), &p).unwrap();
        let out = run(
            &with_id,
            &[Edit::Replace {
                index: 0,
                kind: Kind::Heading,
                value: "* NEXT [#B] Buy milk :home:",
            }],
        );
        assert_eq!(
            out,
            with_id.replacen("* Buy milk", "* NEXT [#B] Buy milk :home:", 1)
        );
        let after = analyze(SOURCE, out.as_bytes(), &p).unwrap();
        assert_eq!(after.heading("m").unwrap(), doc.heading("m").unwrap());
    }
}

/// Dropping a keyword or cookie through its own detail rewrites the heading
/// line, and giving an empty title its first text adds the separators.
#[test]
fn clearing_details_and_filling_an_empty_title() {
    let p = profile();
    let replace_detail = |text: &str, kind, value| {
        let doc = analyze(SOURCE, text.as_bytes(), &p).unwrap();
        let index = detail(&doc, 0, kind);
        run(text, &[Edit::Replace { index, kind, value }])
    };
    assert_eq!(
        replace_detail("* TODO Buy milk\nnote\n", Kind::Todo, ""),
        "* Buy milk\nnote\n"
    );
    assert_eq!(
        replace_detail("* TODO [#A] Buy milk\nnote\n", Kind::Priority, ""),
        "* TODO Buy milk\nnote\n"
    );
    assert_eq!(
        replace_detail("* TODO\nnote\n", Kind::Title, "Call"),
        "* TODO Call\nnote\n"
    );
    assert_eq!(
        replace_detail("* TODO :a:\nnote\n", Kind::Title, "Call"),
        "* TODO Call :a:\nnote\n"
    );
    assert_eq!(
        replace_detail("* TODO Buy\nnote\n", Kind::Title, "Sell"),
        "* TODO Sell\nnote\n"
    );
}

/// An empty property takes a value through its value detail, and a new
/// authored ID may be added to a heading without one.
#[test]
fn empty_property_value_and_new_identity() {
    let text = "* A\n:PROPERTIES:\n:KEY:\n:END:\n* B\n";
    let p = profile();
    let doc = analyze(SOURCE, text.as_bytes(), &p).unwrap();
    let key = line(&doc, ":KEY:", 0);
    let out = run(
        text,
        &[Edit::Replace {
            index: detail(&doc, key, Kind::Value),
            kind: Kind::Value,
            value: "v",
        }],
    );
    assert_eq!(out, "* A\n:PROPERTIES:\n:KEY: v\n:END:\n* B\n");
    let b = line(&doc, "* B", 0);
    let drawer = [
        NewLine {
            kind: Kind::Properties,
            text: ":PROPERTIES:",
        },
        NewLine {
            kind: Kind::Property,
            text: ":ID: b-id",
        },
        NewLine {
            kind: Kind::EndDrawer,
            text: ":END:",
        },
    ];
    let out = run(
        text,
        &[Edit::Insert {
            before: doc.nodes().len(),
            under: Some(b),
            lines: &drawer,
        }],
    );
    assert_eq!(out, format!("{text}:PROPERTIES:\n:ID: b-id\n:END:\n"));
    assert_eq!(
        analyze(SOURCE, out.as_bytes(), &p)
            .unwrap()
            .heading("b-id")
            .unwrap(),
        b
    );
}

/// A batch that edits or removes an unterminated last line and appends after
/// it, appending alone, and inserting into a document of only a byte order
/// mark all succeed with exact output.
#[test]
fn unterminated_last_line_and_bom_only_documents() {
    for nl in ["\n", "\r\n", "\r"] {
        let text = format!("* A{nl}last");
        let p = profile();
        let doc = analyze(SOURCE, text.as_bytes(), &p).unwrap();
        let last = line(&doc, "last", 0);
        let tail = [NewLine {
            kind: Kind::Text,
            text: "tail",
        }];
        let append = Edit::Insert {
            before: doc.nodes().len(),
            under: Some(0),
            lines: &tail,
        };
        let replace = Edit::Replace {
            index: last,
            kind: Kind::Text,
            value: "last2",
        };
        let remove = Edit::Remove {
            index: last,
            kind: Kind::Text,
        };
        assert_eq!(
            run(&text, &[replace, append]),
            format!("* A{nl}last2{nl}tail{nl}")
        );
        assert_eq!(run(&text, &[remove, append]), format!("* A{nl}tail{nl}"));
        assert_eq!(run(&text, &[append]), format!("* A{nl}last{nl}tail{nl}"));
    }
    let p = profile();
    let doc = analyze(SOURCE, "\u{feff}".as_bytes(), &p).unwrap();
    let note = [NewLine {
        kind: Kind::Text,
        text: "x",
    }];
    let out = doc
        .edit(
            doc.id(),
            &[Edit::Insert {
                before: 0,
                under: None,
                lines: &note,
            }],
            &p,
        )
        .unwrap();
    assert_eq!(out, "\u{feff}x\n");
}

/// An empty ID names nothing, so it can be filled in place by detail or by
/// line; a nonempty ID stays protected.
#[test]
fn an_empty_id_can_be_filled() {
    let text = "* A\n:PROPERTIES:\n:ID:\n:END:\n";
    let p = profile();
    let doc = analyze(SOURCE, text.as_bytes(), &p).unwrap();
    let id = line(&doc, ":ID:", 0);
    let by_detail = run(
        text,
        &[Edit::Replace {
            index: detail(&doc, id, Kind::Id),
            kind: Kind::Id,
            value: "a",
        }],
    );
    assert_eq!(by_detail, "* A\n:PROPERTIES:\n:ID: a\n:END:\n");
    let by_line = run(
        text,
        &[Edit::Replace {
            index: id,
            kind: Kind::Property,
            value: ":ID: a",
        }],
    );
    assert_eq!(by_line, by_detail);
    assert_eq!(
        analyze(SOURCE, by_line.as_bytes(), &p)
            .unwrap()
            .heading("a")
            .unwrap(),
        0
    );
}

/// Removing the first line of a document that starts with a byte order mark,
/// then inserting after it or appending, keeps the mark first and writes no
/// stray line ending.
#[test]
fn byte_order_mark_survives_removing_the_first_line() {
    for nl in ["\n", "\r\n"] {
        let p = profile();
        let note = [NewLine {
            kind: Kind::Text,
            text: "new",
        }];
        let text = format!("\u{feff}a{nl}b{nl}");
        let doc = analyze(SOURCE, text.as_bytes(), &p).unwrap();
        let second = line(&doc, "b", 0);
        let out = run(
            &text,
            &[
                Edit::Remove {
                    index: 0,
                    kind: Kind::Text,
                },
                Edit::Insert {
                    before: second,
                    under: None,
                    lines: &note,
                },
            ],
        );
        assert_eq!(out, format!("\u{feff}new{nl}b{nl}"));
        let single = format!("\u{feff}a{nl}");
        let doc = analyze(SOURCE, single.as_bytes(), &p).unwrap();
        let out = run(
            &single,
            &[
                Edit::Remove {
                    index: 0,
                    kind: Kind::Text,
                },
                Edit::Insert {
                    before: doc.nodes().len(),
                    under: None,
                    lines: &note,
                },
            ],
        );
        assert_eq!(out, format!("\u{feff}new{nl}"));
        // The same batch without the mark.
        let plain = format!("a{nl}b{nl}");
        let doc = analyze(SOURCE, plain.as_bytes(), &p).unwrap();
        let second = line(&doc, "b", 0);
        let out = run(
            &plain,
            &[
                Edit::Remove {
                    index: 0,
                    kind: Kind::Text,
                },
                Edit::Insert {
                    before: second,
                    under: None,
                    lines: &note,
                },
            ],
        );
        assert_eq!(out, format!("new{nl}b{nl}"));
    }
}

/// Orgzly Revived writes planning and drawers indented, aligns property
/// values with padding and keeps a blank line before the body. Marking an item
/// done inserts an indented CLOSED line and a property value is replaced in
/// place, leaving every other byte as it was.
#[test]
fn indented_orgzly_layout_edits() {
    for nl in ENDINGS {
        let text = [
            "* TODO Water plants",
            "  SCHEDULED: <2026-12-12 Sat>",
            "  :PROPERTIES:",
            "  :CREATED:  [2026-01-01 Thu 10:00]",
            "  :ID:       water",
            "  :END:",
            "",
            "  Use the can.",
            "",
        ]
        .join(nl);
        let p = profile();
        let doc = analyze(SOURCE, text.as_bytes(), &p).unwrap();
        let heading = doc.heading("water").unwrap();
        let drawer = line(&doc, "  :PROPERTIES:", heading);
        let created = line(&doc, "  :CREATED:", drawer);
        let out = run(
            &text,
            &[
                Edit::Replace {
                    index: detail(&doc, heading, Kind::Todo),
                    kind: Kind::Todo,
                    value: "DONE",
                },
                Edit::Replace {
                    index: line(&doc, "  SCHEDULED:", heading),
                    kind: Kind::Planning,
                    value: "  SCHEDULED: <2026-12-12 Sat> CLOSED: [2026-12-13 Sun 08:00]",
                },
                Edit::Replace {
                    index: detail(&doc, created, Kind::Value),
                    kind: Kind::Value,
                    value: "[2026-02-02 Mon 11:00]",
                },
            ],
        );
        let expected = text
            .replacen("* TODO", "* DONE", 1)
            .replacen(
                "<2026-12-12 Sat>",
                "<2026-12-12 Sat> CLOSED: [2026-12-13 Sun 08:00]",
                1,
            )
            .replacen("[2026-01-01 Thu 10:00]", "[2026-02-02 Mon 11:00]", 1);
        assert_eq!(out, expected);
        let after = analyze(SOURCE, out.as_bytes(), &p).unwrap();
        assert_eq!(after.heading("water").unwrap(), heading);
    }
}

/// Removing every line of a byte order mark document leaves the mark alone,
/// as the same removal leaves an empty plain document.
#[test]
fn byte_order_mark_survives_removing_every_line() {
    for (text, count) in [
        ("\u{feff}a", 1),
        ("\u{feff}a\n", 1),
        ("\u{feff}a\nb\n", 2),
        ("\u{feff}a\r\nb\r\n", 2),
    ] {
        let p = profile();
        let doc = analyze(SOURCE, text.as_bytes(), &p).unwrap();
        let all: Vec<Edit<'_>> = lines_of(&doc)
            .into_iter()
            .take(count)
            .map(|index| Edit::Remove {
                index,
                kind: Kind::Text,
            })
            .collect();
        assert_eq!(run(text, &all), "\u{feff}", "{text:?}");
        let plain = text.strip_prefix('\u{feff}').unwrap();
        let doc = analyze(SOURCE, plain.as_bytes(), &p).unwrap();
        let all: Vec<Edit<'_>> = lines_of(&doc)
            .into_iter()
            .map(|index| Edit::Remove {
                index,
                kind: Kind::Text,
            })
            .collect();
        assert_eq!(run(plain, &all), "", "{text:?}");
    }
}
