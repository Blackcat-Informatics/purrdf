// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Match historical inputs to current jobs without changing the reader registry.

use super::{
    CURRENT, Json, Path, array, json, load_json, schedule, settings, text, vectors, whole,
};
use std::fs::File;
use std::io::{BufWriter, Write as _};

fn description(root: &Path, job: &Json) -> Json {
    let (path, index) = text(&job["id"]).rsplit_once('#').unwrap();
    let row = index.split('/').next().unwrap().parse::<usize>().unwrap();
    let document = load_json(&root.join(path));
    array(&document["cases"])[row].clone()
}

fn option<'a>(case: &'a Json, key: &str) -> Option<&'a Json> {
    case.get("read")
        .and_then(|read| read.get(key))
        .filter(|value| {
            !matches!(value, Json::Null) && !value.as_array().is_some_and(Vec::is_empty)
        })
}

fn comparison(root: &Path, old: &Json, current: &Json) -> &'static str {
    if old["fields"] != current["fields"] {
        return "different_fields";
    }
    if !array(&old["fields"])
        .iter()
        .any(|field| text(field) == "read_result")
    {
        return "requires_operation_comparison";
    }
    let old = description(root, old);
    let current = description(root, current);
    let [generation, _, profiles, capacity, marks, keys] = whole::declaration(&old);
    let [
        other_generation,
        _,
        other_profiles,
        other_capacity,
        other_marks,
        other_keys,
    ] = whole::declaration(&current);
    if generation != other_generation {
        return "different_generation";
    }
    if profiles != other_profiles {
        return "different_profiles";
    }
    if capacity != other_capacity {
        return "different_capacity";
    }
    if marks != other_marks {
        return "different_marks";
    }
    if keys != other_keys {
        return "different_signature_inputs";
    }
    if option(&old, "sealing_input") != option(&current, "sealing_input") {
        return "different_sealing_inputs";
    }
    if option(&old, "read_failure") != option(&current, "read_failure") {
        return "different_failure";
    }
    let encoder =
        |case| option(case, "holds_reference_encoder").is_some_and(|v| v.as_bool().unwrap());
    if encoder(&old) != encoder(&current) {
        return "different_encoder";
    }
    "matching_declaration"
}

/// A matching declaration only identifies a candidate for execution. All
/// requested companion observations still belong to the job.
#[test]
#[ignore = "requires authenticated current and historical GTS schedules"]
fn registry_three_counterparts() {
    let (root, suite) = vectors();
    let current = schedule("PURRDF_GTS_QUALIFICATION_JOBS", Some(CURRENT));
    let historical = schedule(
        "PURRDF_GTS_QUALIFICATION_HISTORICAL",
        Some("eb9fbcdccde01af6537517a150703ae569e42e6c9bfc94ae222ebd105731dffd"),
    );
    assert_eq!((historical.len(), current.len()), (637, 4_397));
    let output = settings("PURRDF_GTS_QUALIFICATION_OUTPUT");
    let mut writer = BufWriter::new(File::create_new(output).expect("new coverage output"));
    for old in &historical {
        let candidates = current.iter().filter(|job| {
            job["input_sha256"] == old["input_sha256"] && job["access"] == old["access"]
        });
        let row = Json::object([
            ("id", old["id"].clone()),
            ("suite_sha256", Json::from(suite.as_str())),
            ("input_sha256", old["input_sha256"].clone()),
            ("access", old["access"].clone()),
            (
                "candidates",
                Json::array(candidates.map(|job| {
                    Json::object([
                        ("id", job["id"].clone()),
                        ("comparison", Json::from(comparison(&root, old, job))),
                    ])
                })),
            ),
        ]);
        writeln!(writer, "{}", json::write_compact(&row)).unwrap();
    }
    writer.flush().unwrap();
}
