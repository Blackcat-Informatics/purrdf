// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Bounded emission: a document written to a sink one definition at a time is
//! the schema the materialized compilation builds, and holds less memory.

use purrdf_alloc_probe::{CountingAllocator, CurrentThreadWindow};
use purrdf_lex::json;
use purrdf_shapes::json_schema::{
    SchemaCompileError, SchemaCompileRequest, SchemaDocument, compile_schema_relation,
    stream_schema_relation,
};
use purrdf_testkit::prop::prelude::*;
use std::io::{self, Write};

#[path = "support/coverage_corpus.rs"]
mod coverage_corpus;

use coverage_corpus::Corpus;

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

fn control() -> purrdf_core::CanonicalizationControl<'static> {
    purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None)
}

fn streamed(request: &SchemaCompileRequest<'_>, document: SchemaDocument) -> (String, u64) {
    let mut sink = Vec::new();
    let done = stream_schema_relation(request, &mut control(), document, &mut sink)
        .expect("streamed emission");
    (String::from_utf8(sink).expect("UTF-8 document"), done.bytes)
}

fn arb_corpus() -> impl Strategy<Value = Corpus> {
    (1_usize..7, 1_usize..5).prop_flat_map(|(classes, properties)| {
        (
            Just(classes),
            Just(properties),
            prop::collection::vec(0_usize..16, classes),
            prop::collection::vec(prop::option::of(0_usize..16), properties),
            prop::collection::vec((0_usize..16, 0_usize..16), 0..9),
            prop::collection::vec(any::<bool>(), classes),
            any::<bool>(),
        )
            .prop_map(
                |(classes, properties, parents, domains, restrictions, shaped, datatype_range)| {
                    Corpus {
                        classes,
                        properties,
                        parents,
                        domains,
                        restrictions,
                        shaped,
                        external: false,
                        datatype_range,
                    }
                },
            )
    })
}

prop_test! {
    #![prop_config(Config::with_env_cases(48))]

    /// A streamed JSON Schema and a streamed OpenAPI document are the
    /// documents the materialized compilation builds, with the same losses and
    /// the same key: every definition, every shared field definition and every
    /// reference, in an order JSON does not distinguish. The byte count is the
    /// sink's length.
    #[test]
    fn streamed_documents_are_the_materialized_documents(corpus in arb_corpus()) {
        let fixture = corpus.fixture();
        let request = fixture.request();
        let built = compile_schema_relation(&request, &mut control()).expect("materialized");
        for (document, expected) in [
            (SchemaDocument::JsonSchema, &built.compiled.schema_json),
            (SchemaDocument::OpenApi, &built.compiled.openapi_json),
        ] {
            let mut sink = Vec::new();
            let done = stream_schema_relation(&request, &mut control(), document, &mut sink)
                .expect("streamed");
            let text = String::from_utf8(sink).expect("UTF-8");
            prop_assert_eq!(done.bytes, text.len() as u64);
            prop_assert_eq!(&done.key, &built.key);
            prop_assert_eq!(done.losses.entries(), built.compiled.losses.entries());
            prop_assert!(text.ends_with("}\n"));
            prop_assert_eq!(
                json::read(&text).expect("streamed JSON"),
                json::read(expected).expect("materialized JSON")
            );
            // The same definitions in the same count: a repeated key would
            // survive parsing as one member only if the reader dropped it.
            prop_assert_eq!(text.len(), expected.len());
        }
    }
}

/// A sink that accepts a stated number of bytes and then refuses.
struct Failing {
    room: usize,
}

impl Write for Failing {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.room < bytes.len() {
            return Err(io::Error::new(io::ErrorKind::StorageFull, "sink full"));
        }
        self.room -= bytes.len();
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A sink that refuses a write is reported as the sink's own failure with its
/// native cause; the same request into a sink with room succeeds.
#[test]
fn a_refusing_sink_is_reported_and_a_sink_with_room_is_not() {
    let fixture = Corpus::scaled(64).fixture();
    let request = fixture.request();
    let (text, _) = streamed(&request, SchemaDocument::JsonSchema);
    let refused = stream_schema_relation(
        &request,
        &mut control(),
        SchemaDocument::JsonSchema,
        &mut Failing {
            room: text.len() / 2,
        },
    )
    .expect_err("half the room refuses the document");
    let SchemaCompileError::Sink(cause) = refused else {
        panic!("expected a sink failure, found {refused:?}");
    };
    assert_eq!(cause.kind(), io::ErrorKind::StorageFull);
    let done = stream_schema_relation(
        &request,
        &mut control(),
        SchemaDocument::JsonSchema,
        &mut Failing { room: text.len() },
    )
    .expect("exactly enough room");
    assert_eq!(done.bytes, text.len() as u64);
}

/// The memory limit of a request bounds the relation alone for a streamed
/// document, since the schema is never held: a limit under the relation is
/// refused, and the limit the materialized path refuses for its emission
/// estimate is admitted.
#[test]
fn the_memory_limit_of_a_streamed_document_bounds_the_relation_only() {
    let fixture = Corpus::scaled(8).fixture();
    let refused = stream_schema_relation(
        &fixture.request().with_coverage_memory_limit(1 << 10),
        &mut control(),
        SchemaDocument::OpenApi,
        &mut Vec::new(),
    )
    .expect_err("a one KiB limit is under the relation");
    assert!(matches!(
        refused,
        SchemaCompileError::CoverageMemoryLimit {
            emission_bytes: 0,
            ..
        }
    ));
    let relation = match refused {
        SchemaCompileError::CoverageMemoryLimit { required, .. } => required,
        other => panic!("{other:?}"),
    };
    stream_schema_relation(
        &fixture.request().with_coverage_memory_limit(relation),
        &mut control(),
        SchemaDocument::OpenApi,
        &mut Vec::new(),
    )
    .expect("the relation's own size is admitted");
}

/// Writing a document a definition at a time holds less than building it: the
/// streamed peak, which includes the relation both forms build, is under the
/// materialized peak when the sink retains nothing.
#[test]
fn streaming_a_document_to_a_discarding_sink_peaks_below_materializing_it() {
    let fixture = Corpus::scaled(8).fixture();
    let request = fixture.request();
    let mut peaks = Vec::new();
    for document in [SchemaDocument::JsonSchema, SchemaDocument::OpenApi] {
        let window = CurrentThreadWindow::open();
        stream_schema_relation(&request, &mut control(), document, &mut io::sink())
            .expect("streamed");
        peaks.push(window.close().peak_working_bytes);
    }
    let window = CurrentThreadWindow::open();
    let built = compile_schema_relation(&request, &mut control()).expect("materialized");
    let materialized = window.close().peak_working_bytes;
    drop(built);
    for streamed_peak in peaks {
        assert!(
            streamed_peak < materialized,
            "streamed peak {streamed_peak} against materialized {materialized}"
        );
    }
}

/// One assembled relation emits every form, as the consumer that needs both
/// documents uses it: the materialized compilation and both streamed
/// documents come from the same assembly, and each is the schema
/// `compile_schema_relation` builds in one call.
#[test]
fn one_assembled_relation_emits_the_materialized_and_both_streamed_documents() {
    let fixture = Corpus::scaled(64).fixture();
    let request = fixture.request();
    let whole = compile_schema_relation(&request, &mut control()).expect("one call");
    let relation = request.assemble_relation(&mut control()).expect("assembly");
    assert_eq!(relation.key(), &whole.key);
    let compiled = relation.compile().expect("materialized from assembly");
    assert_eq!(compiled.schema_json, whole.compiled.schema_json);
    assert_eq!(compiled.openapi_json, whole.compiled.openapi_json);
    for (document, expected) in [
        (SchemaDocument::JsonSchema, &whole.compiled.schema_json),
        (SchemaDocument::OpenApi, &whole.compiled.openapi_json),
    ] {
        let mut sink = Vec::new();
        relation.stream(document, &mut sink).expect("streamed");
        let text = String::from_utf8(sink).expect("UTF-8");
        assert_eq!(
            json::read(&text).expect("streamed JSON"),
            json::read(expected).expect("materialized JSON")
        );
    }
}
