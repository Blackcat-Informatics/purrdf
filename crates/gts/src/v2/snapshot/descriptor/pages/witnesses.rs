// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! P10 §8.6 lexical witnesses share the paged descriptor key derivation.

use super::{PageFamily, PageKey, PageRecord, derive};
use purrdf_lex::json::Value as Json;

pub(in crate::v2) const ENTRY: &str = "P10/snapshot-descriptors/witnesses.json";

fn fields(row: &PageRecord) -> (&str, u64) {
    let PageKey::Text(key, subject) = &row.key else {
        panic!("text key")
    };
    (key, *subject)
}

fn reduce(input: &Json, labels: bool) -> Json {
    let mut rows = Vec::new();
    for pair in input.as_array().unwrap() {
        let [rank, lexical] = pair.as_array().unwrap().as_slice() else {
            panic!("rank and literal")
        };
        derive::text(
            &mut rows,
            rank.as_u64().unwrap(),
            lexical.as_str().unwrap(),
            labels,
        )
        .unwrap();
    }
    derive::canonicalize(&mut rows);
    if labels {
        Json::array(rows.iter().map(|row| {
            let (key, rank) = fields(row);
            Json::array([
                Json::from(key),
                Json::from(rank),
                Json::from(row.label.as_deref().unwrap()),
            ])
        }))
    } else {
        Json::array(
            rows.chunk_by(|a, b| fields(a).0 == fields(b).0)
                .map(|group| {
                    let key = fields(&group[0]).0;
                    Json::array([
                        Json::from(key),
                        Json::array(group.iter().map(|row| fields(row).1)),
                    ])
                }),
        )
    }
}

pub(in crate::v2) fn observe(doc: &Json, id: &str) -> Vec<(&'static str, Json)> {
    let (family, ordinal) = id.rsplit_once('#').unwrap().1.split_once('/').unwrap();
    let index = ordinal.parse::<usize>().unwrap();
    let group = &doc[family];
    if matches!(family, "entries" | "postings") {
        assert_eq!(index, 0);
        return vec![("expected", reduce(&group["input"], family == "entries"))];
    }
    let row = &group.as_array().unwrap()[index];
    if family == "scopes" {
        let (params, n) = PageFamily::Tokens.parameters();
        return vec![(
            "covers",
            Json::Bool(row["scope"] == Json::array(params[..n].iter().copied())),
        )];
    }
    let mut rows = Vec::new();
    derive::text(
        &mut rows,
        1,
        row["input"].as_str().unwrap(),
        family == "labels",
    )
    .unwrap();
    if family == "labels" {
        let [row] = rows.as_slice() else {
            panic!("single label")
        };
        vec![
            ("key", Json::from(fields(row).0)),
            ("label", Json::from(row.label.as_deref().unwrap())),
        ]
    } else {
        assert_eq!(family, "tokens");
        vec![("tokens", Json::array(rows.iter().map(|r| fields(r).0)))]
    }
}
