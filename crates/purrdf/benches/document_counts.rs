// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Count document reads, writes and SHACL generation, excluding input setup.
#![allow(missing_docs)]
use purrdf_core::RdfDatasetBuilder;
use purrdf_model::{
    InputLimits, Model, decode, encode,
    xml::{Attribute, Child, Content, Element, Limits, Name, Xml},
    yaml::Yaml,
};
use purrdf_shapes::{
    engine::parse_shapes,
    json_schema::{Namespaces, SchemaCompileRequest, SchemaSurfaceMode},
    rust_model::compile_rust_models,
};
use purrdf_testkit::bench::counter::{CountRows, CountWindow, run_prepared_count_rows};
use purrdf_toml::typed::Toml;
use std::fmt::Write as _;
use thin_rust_alloc_probe::CountingAllocator;

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

#[derive(Model, Debug, PartialEq)]
struct Row {
    label: String,
    index: u32,
    active: bool,
}

#[derive(Model, Debug, PartialEq)]
struct Document {
    rows: Vec<Row>,
}

const fn name(local: &'static str) -> Name {
    Name {
        namespace: None,
        local,
    }
}

const ROOT: Element = Element::Record {
    name: name("rows"),
    attributes: &[],
    content: Content::Children(&[Child {
        field: "rows",
        repeated: true,
        element: &Element::Record {
            name: name("row"),
            attributes: &[
                Attribute {
                    field: "active",
                    name: name("active"),
                },
                Attribute {
                    field: "index",
                    name: name("index"),
                },
            ],
            content: Content::Text { field: "label" },
        },
    }]),
};

fn generate(size: usize, window: &CountWindow<'_>) -> (u64, String) {
    let mut source = String::from(
        "@prefix sh: <http://www.w3.org/ns/shacl#> . @prefix ex: <https://example.org/> . ex:Shape a sh:NodeShape ; sh:targetClass ex:Row",
    );
    for i in 0..size {
        write!(source, " ; sh:property [ sh:path ex:p{i} ; sh:maxCount 1 ]").unwrap();
    }
    source.push_str(" .");
    let shapes = parse_shapes(&source, None).unwrap();
    let ontology = RdfDatasetBuilder::new().freeze().unwrap();
    let ns = Namespaces::new("ex", &[("ex".into(), "https://example.org/".into())]).unwrap();
    let request = SchemaCompileRequest::new(&shapes, &ns, &ontology, SchemaSurfaceMode::ShapedOnly);
    let mut generated = None;
    let result = window(Box::new(|| {
        let models = generated.insert(compile_rust_models(&request, &[]).unwrap());
        models.source().len() as u64
    }));
    assert_eq!(
        generated
            .unwrap()
            .fields("https://example.org/Row")
            .unwrap()
            .len(),
        size
    );
    result
}

fn measure(row: &str, reading: bool, size: usize, window: &CountWindow<'_>) -> (u64, String) {
    let doc = Document {
        rows: (0..size)
            .map(|i| Row {
                label: "A & B".into(),
                index: u32::try_from(i).unwrap(),
                active: i % 2 == 0,
            })
            .collect(),
    };
    let mut buffer = Vec::new();
    let xml = Xml::new(&ROOT, Limits::default());
    let toml = Toml::default();
    let yaml = Yaml::default();
    let write = |buffer: &mut Vec<u8>| match row {
        "toml" => encode(&toml, &doc, buffer).unwrap(),
        "xml" => encode(&xml, &doc, buffer).unwrap(),
        "yaml" => {
            yaml.encode(&doc, buffer).unwrap();
        }
        _ => unreachable!(),
    };
    let read = |buffer: &[u8]| -> Document {
        let limits = InputLimits {
            max_bytes: buffer.len(),
        };
        match row {
            "toml" => decode(&toml, buffer, limits).unwrap(),
            "xml" => decode(&xml, buffer, limits).unwrap(),
            "yaml" => yaml.decode(std::str::from_utf8(buffer).unwrap()).unwrap(),
            _ => unreachable!(),
        }
    };
    if reading {
        write(&mut buffer);
        let mut restored = None;
        let result = window(Box::new(|| {
            restored.insert(read(&buffer)).rows.len() as u64
        }));
        assert_eq!(restored.unwrap(), doc);
        result
    } else {
        let result = window(Box::new(|| {
            write(&mut buffer);
            buffer.len() as u64
        }));
        assert_eq!(read(&buffer), doc);
        result
    }
}

fn main() {
    let spec = CountRows {
        bench: "document_counts",
        rows: &[
            "toml",
            "yaml",
            "xml",
            "read_toml",
            "read_yaml",
            "read_xml",
            "generate",
        ],
        size: ("PURRDF_DOCUMENT_ROWS", 256),
        samples: "PURRDF_DOCUMENT_SAMPLES",
    };
    run_prepared_count_rows(
        &spec,
        &|row, size, window| match row {
            "generate" => generate(size, window),
            _ => match row.strip_prefix("read_") {
                Some(codec) => measure(codec, true, size, window),
                None => measure(row, false, size, window),
            },
        },
        &|work| thin_rust_alloc_probe::whole_process_report(work),
    );
}
