// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Typed edits that model what Emacs Org and Orgzly-style clients do to a
//! notebook. Each result is compared byte for byte with the original text
//! changed only where the edit applies, so every untouched byte range,
//! including the line endings of untouched lines, is proved preserved.

use purrdf_org::{Document, Edit, Kind, Limits, NewLine, Profile, analyze};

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

/// Removing a note, or a drawer with all its lines, deletes whole lines and
/// leaves the others byte for byte.
#[test]
fn removing_lines_and_drawers() {
    for nl in ENDINGS {
        let text = notebook(nl);
        let p = profile();
        let doc = analyze(SOURCE, text.as_bytes(), &p).unwrap();
        let heading = doc.heading("rent").unwrap();
        let start = line(&doc, ":PROPERTIES:", heading);
        let id = line(&doc, ":ID:", start);
        let end = line(&doc, ":END:", id);
        let note = line(&doc, "Call the landlord", 0);
        let out = run(
            &text,
            &[
                Edit::Remove {
                    index: start,
                    kind: Kind::Properties,
                },
                Edit::Remove {
                    index: id,
                    kind: Kind::Property,
                },
                Edit::Remove {
                    index: end,
                    kind: Kind::EndDrawer,
                },
                Edit::Remove {
                    index: note,
                    kind: Kind::Text,
                },
            ],
        );
        let expected = text.replacen(
            &format!(":PROPERTIES:{nl}:ID: rent{nl}:END:{nl}Call the landlord{nl}"),
            "",
            1,
        );
        assert_eq!(out, expected);
    }
}
