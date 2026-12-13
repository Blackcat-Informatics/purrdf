// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Token boundaries of headings, planning, lists, keywords, comments and
//! drawers against the classification GNU Emacs 32.0.50 with Org 9.8.13 gives
//! the same documents. Each row of `data/boundaries.tsv` holds the one-based
//! line to classify, the escaped document and Org's classification of that
//! line, produced by Org's element parser and never edited by hand.

use purrdf_org::{Kind, analyze};

mod support;
use support::profile;

fn unescape(text: &str) -> String {
    let mut out = String::new();
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            out.push(match chars.next() {
                Some('t') => '\t',
                Some('n') => '\n',
                _ => '\\',
            });
        } else {
            out.push(c);
        }
    }
    out
}

fn escape(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace('\t', "\\t")
        .replace('\n', "\\n")
}

fn priority(cookie: &str) -> String {
    let inner = &cookie[2..cookie.len() - 1];
    match inner.as_bytes() {
        [b] if b.is_ascii_digit() => (b - b'0').to_string(),
        [b] => b.to_string(),
        _ => inner.to_owned(),
    }
}

/// The classification of the one-based line `line` of `text`.
fn classify(text: &str, line: usize) -> String {
    let doc = analyze("https://example.org/notebook", text.as_bytes(), &profile()).unwrap();
    let at = (0..doc.nodes().len())
        .filter(|&i| doc.nodes()[i].line)
        .nth(line - 1)
        .unwrap();
    let doc = &doc;
    let details = move || {
        (at + 1..doc.nodes().len())
            .take_while(move |&i| !doc.nodes()[i].line)
            .filter(move |&i| doc.nodes()[i].parent == Some(at))
            .map(move |i| (doc.nodes()[i].kind, doc.spelling(i).unwrap()))
    };
    match doc.nodes()[at].kind {
        Kind::Heading => {
            let find = |kind| details().find(|d| d.0 == kind).map(|d| d.1);
            let tags: Vec<&str> = details()
                .filter(|d| d.0 == Kind::Tag)
                .map(|d| d.1)
                .collect();
            format!(
                "H todo={} prio={} title={} tags=[{}]",
                find(Kind::Todo).unwrap_or("-"),
                find(Kind::Priority).map_or_else(|| "-".into(), priority),
                escape(find(Kind::Title).unwrap_or("")),
                tags.join(",")
            )
        }
        Kind::ListItem => {
            let box_ = match details().find(|d| d.0 == Kind::Checkbox).map(|d| d.1) {
                Some("[ ]") => "off",
                Some("[X]") => "on",
                Some(_) => "trans",
                None => "-",
            };
            format!("ITEM box={box_}")
        }
        Kind::Directive => "KW".into(),
        Kind::Comment => "COMMENT".into(),
        Kind::Planning => "PLAN".into(),
        Kind::Table => "TABLE".into(),
        Kind::Diary => "DIARY".into(),
        Kind::Drawer | Kind::Properties | Kind::Logbook => "DRAWER".into(),
        Kind::Property => "NODEPROP".into(),
        Kind::Text => "TEXT".into(),
        Kind::Blank => "BLANK".into(),
        Kind::Body => "BODY".into(),
        Kind::Source | Kind::Block => "BLOCK".into(),
        Kind::EndBlock | Kind::EndDrawer => "END".into(),
        other => format!("{other:?}").to_uppercase(),
    }
}

/// Every classification equals Org's, row by row.
#[test]
fn token_boundaries_match_org() {
    let rows = include_str!("data/boundaries.tsv");
    let mut wrong = Vec::new();
    let mut count = 0;
    for row in rows.lines() {
        let mut parts = row.splitn(3, '\t');
        let (line, text, expected) = (
            parts.next().unwrap(),
            parts.next().unwrap(),
            parts.next().unwrap(),
        );
        let text = unescape(text);
        let got = classify(&text, line.parse().unwrap());
        count += 1;
        if got != expected {
            wrong.push(format!("{}\torg {expected}\tcrate {got}", escape(&text)));
        }
    }
    assert!(count > 1000, "{count} rows");
    assert!(
        wrong.is_empty(),
        "{} of {count} rows differ from Org:\n{}",
        wrong.len(),
        wrong
            .iter()
            .take(40)
            .cloned()
            .collect::<Vec<_>>()
            .join("\n")
    );
}
