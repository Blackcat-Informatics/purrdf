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
    "record_narrow_scan",
    "record_narrow_indexed",
    "record_wide_scan",
    "record_wide_indexed",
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

/// A three-member record read by the member scan of `Record::new`.
struct Narrow {
    id: u64,
    label: Option<String>,
    flag: bool,
}

impl json::record::FromJson for Narrow {
    fn from_json(value: &json::Value) -> Result<Self, json::record::DecodeError> {
        let mut record = json::record::Record::new(value, "struct Narrow")?;
        let narrow = Self {
            id: record.required("id")?,
            label: record.optional("label")?,
            flag: record.required("flag")?,
        };
        record.deny_unknown()?;
        Ok(narrow)
    }
}

/// The same members, read through the declared-order index of `json_record!`.
struct NarrowIndexed {
    id: u64,
    label: Option<String>,
    flag: bool,
}

purrdf_lex::json_record!(impl FromJson for NarrowIndexed as "struct Narrow" {
    "id" => id: required,
    "label" => label: optional,
    "flag" => flag: required,
});

/// Ten members, past the six names the member scan keeps inline.
struct Wide {
    a: u64,
    b: u64,
    c: u64,
    d: u64,
    e: u64,
    f: Option<String>,
    g: Option<String>,
    h: bool,
    i: bool,
    j: Vec<u32>,
}

impl json::record::FromJson for Wide {
    fn from_json(value: &json::Value) -> Result<Self, json::record::DecodeError> {
        let mut record = json::record::Record::new(value, "struct Wide")?;
        let wide = Self {
            a: record.required("a")?,
            b: record.required("b")?,
            c: record.required("c")?,
            d: record.required("d")?,
            e: record.required("e")?,
            f: record.optional("f")?,
            g: record.optional("g")?,
            h: record.required("h")?,
            i: record.required("i")?,
            j: record.required("j")?,
        };
        record.deny_unknown()?;
        Ok(wide)
    }
}

/// The same members, read through the declared-order index of `json_record!`.
struct WideIndexed {
    a: u64,
    b: u64,
    c: u64,
    d: u64,
    e: u64,
    f: Option<String>,
    g: Option<String>,
    h: bool,
    i: bool,
    j: Vec<u32>,
}

purrdf_lex::json_record!(impl FromJson for WideIndexed as "struct Wide" {
    "a" => a: required,
    "b" => b: required,
    "c" => c: required,
    "d" => d: required,
    "e" => e: required,
    "f" => f: optional,
    "g" => g: optional,
    "h" => h: required,
    "i" => i: required,
    "j" => j: required,
});

fn record_work(row: &str, count: usize, narrow: &json::Value, wide: &json::Value) -> u64 {
    use json::record::FromJson;
    (0..count).fold(0, |witness, _| {
        let width = match row {
            "record_narrow_scan" => {
                let record = Narrow::from_json(black_box(narrow)).expect("valid record");
                black_box((&record.label, record.flag));
                record.id
            }
            "record_narrow_indexed" => {
                let record = NarrowIndexed::from_json(black_box(narrow)).expect("valid record");
                black_box((&record.label, record.flag));
                record.id
            }
            "record_wide_scan" => {
                let record = Wide::from_json(black_box(wide)).expect("valid record");
                black_box((&record.f, &record.g, record.h, record.i, &record.j));
                record.a + record.b + record.c + record.d + record.e
            }
            _ => {
                let record = WideIndexed::from_json(black_box(wide)).expect("valid record");
                black_box((&record.f, &record.g, record.h, record.i, &record.j));
                record.a + record.b + record.c + record.d + record.e
            }
        };
        witness + width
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
        _ if row.starts_with("record_") => {
            let narrow =
                json::read(r#"{"id":7,"label":"seven","flag":true}"#).expect("valid record");
            let wide = json::read(
                r#"{"a":1,"b":2,"c":3,"d":4,"e":5,"f":"six","g":null,"h":true,"i":false,"j":[1,2,3]}"#,
            )
            .expect("valid record");
            return measure(Box::new(|| record_work(row, count, &narrow, &wide)));
        }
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
