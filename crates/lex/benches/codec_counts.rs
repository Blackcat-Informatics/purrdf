// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Instruction and allocation counts for lexical codecs.
//! Run with `cargo bench -p purrdf-lex --bench codec_counts -- --counts`.

use std::hint::black_box;

use purrdf_lex::{json, json_escape, percent, unicode, xml};
use purrdf_testkit::bench::counter::{CountRows, CountWindow, run_prepared_count_rows};

#[global_allocator]
static ALLOCATOR: thin_rust_alloc_probe::CountingAllocator =
    thin_rust_alloc_probe::CountingAllocator;

const ROWS: &[&str] = &[
    "json_read",
    "json_read_unique",
    "json_check",
    "json_check_unique",
    "json_check_plain",
    "json_unescape_plain",
    "json_unescape_sparse",
    "json_unescape_dense",
    "percent_short",
    "percent_plain",
    "percent_sparse",
    "percent_dense",
    "percent_form",
    "percent_in_place",
    "percent_normalize",
    "nfc_ascii",
    "nfc_mixed",
    "nfc_cjk",
    "xml_single",
    "xml_prefixed",
];

fn json_work(row: &str, count: usize) -> u64 {
    let escaped = r#"{"items":[{"k\u0065y":"\u00e9 and \ud83d\ude00","items":[false,null]},true]}"#;
    let plain = r#"{"items":[{"key":"é and 😀","items":[false,null]},true]}"#;
    let input = if row == "json_check_plain" {
        plain
    } else {
        escaped
    };
    let limits = json::Limits {
        unique_members: row.ends_with("_unique"),
        ..json::Limits::DEFAULT
    };
    let read = row.starts_with("json_read");
    (0..count).fold(0, |witness, _| {
        let mut reader = json::Reader::new(black_box(input), limits);
        let width = if read {
            let value = reader.read_value().expect("valid tree");
            let json::Value::Array(items) = &value["items"] else {
                panic!("items array");
            };
            black_box(&value);
            items.len()
        } else {
            reader.check_value().expect("valid value").len()
        };
        reader.finish().expect("one document");
        witness + black_box(width) as u64
    })
}

fn run_row(row: &str, count: usize, measure: &CountWindow<'_>) -> (u64, String) {
    let clean = "abcdefghijklmnopqrstuvwxyz012345".repeat(16);
    let (input, decode): (String, fn(&str) -> usize) = match row {
        "json_unescape_plain" => (clean, unescape),
        "json_unescape_sparse" => (format!(r"{clean}\n{clean}"), unescape),
        "json_unescape_dense" => (r"\n\t\u00e9\ud83d\ude00".repeat(12), unescape),
        "percent_short" => ("a%2Fb".into(), percent_decode),
        "percent_plain" => (clean, percent_decode),
        "percent_sparse" => (format!("{clean}%2F{clean}"), percent_decode),
        "percent_dense" => ("%c3%a9%20plain".repeat(32), percent_decode),
        "percent_form" => (format!("{clean}+caf%c3%a9"), |input| {
            percent::decode_form(input).expect("valid form value").len()
        }),
        "percent_in_place" => {
            let input = format!("{clean}%2F{clean}").into_bytes();
            let mut output = input.clone();
            return measure(Box::new(|| {
                (0..count).fold(0, |witness, _| {
                    output.copy_from_slice(black_box(&input));
                    let width = percent::decode_in_place(&mut output).expect("valid percent input");
                    black_box(&output[..width]);
                    witness + width as u64
                })
            }));
        }
        "percent_normalize" => (format!("{clean}%7e%2f{clean}"), |input| {
            percent::normalize(input).len()
        }),
        "nfc_ascii" => (clean, is_nfc),
        "nfc_mixed" => ("une phrase avec déjà et café. 中文 ".repeat(16), is_nfc),
        "nfc_cjk" => ("漢字仮名交じり文".repeat(64), is_nfc),
        "xml_single" => (r#"<s xmlns:p="urn:p" p:id="a"/>"#.into(), xml_reader),
        "xml_prefixed" => (
            r#"<s xmlns:p="urn:p" xmlns:q="urn:q" p:id="a" q:id="b" p:class="c" body="d"/>"#.into(),
            xml_reader,
        ),
        _ => return measure(Box::new(|| json_work(row, count))),
    };
    measure(Box::new(|| {
        (0..count).fold(0, |witness, _| {
            witness + black_box(decode(black_box(&input))) as u64
        })
    }))
}

fn unescape(input: &str) -> usize {
    let output = json_escape::unescape(input).expect("valid JSON escapes");
    black_box(output.as_ref()).len()
}

fn percent_decode(input: &str) -> usize {
    let output = percent::decode(input).expect("valid percent escapes");
    black_box(output.as_ref()).len()
}

fn is_nfc(input: &str) -> usize {
    usize::from(unicode::is_nfc(input))
}

fn xml_reader(input: &str) -> usize {
    let mut reader = xml::Reader::new(input);
    let mut attributes = 0;
    loop {
        match reader.next().expect("valid XML") {
            xml::Event::Start(tag) => attributes += black_box(tag.attributes).len(),
            xml::Event::Eof => return attributes,
            _ => {}
        }
    }
}

fn main() {
    let spec = CountRows {
        bench: "lex_codec_counts",
        rows: ROWS,
        size: ("PURRDF_LEX_ROWS", 8192),
        samples: "PURRDF_LEX_COUNT_SAMPLES",
    };
    run_prepared_count_rows(&spec, &run_row, &|work| {
        thin_rust_alloc_probe::whole_process_report(work)
    });
}
