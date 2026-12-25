// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Bounded emission: a document written to a sink one definition at a time is
//! the schema the materialized compilation builds, and holds less memory.

use purrdf_lex::json;
use purrdf_shapes::json_schema::{
    SchemaCompileError, SchemaCompileRequest, SchemaDocument, compile_schema_relation,
    stream_schema_relation,
};
use purrdf_testkit::prop::prelude::*;
use std::io::{self, Write};
use thin_rust_alloc_probe::{CountingAllocator, CurrentThreadWindow};

#[path = "support/coverage_corpus.rs"]
mod coverage_corpus;

use coverage_corpus::Corpus;

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

fn streamed(request: &SchemaCompileRequest<'_>, document: SchemaDocument) -> (String, u64) {
    let mut sink = Vec::new();
    let done = stream_schema_relation(
        request,
        &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
        document,
        &mut sink,
    )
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
        let built = compile_schema_relation(&request, &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None)).expect("materialized");
        for (document, expected) in [
            (SchemaDocument::JsonSchema, &built.compiled.schema_json),
            (SchemaDocument::OpenApi, &built.compiled.openapi_json),
        ] {
            let mut sink = Vec::new();
            let done = stream_schema_relation(&request, &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None), document, &mut sink)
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
        &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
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
        &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
        SchemaDocument::JsonSchema,
        &mut Failing { room: text.len() },
    )
    .expect("exactly enough room");
    assert_eq!(done.bytes, text.len() as u64);
}

/// The memory limit of a request bounds the relation when it is assembled, so
/// a streamed document, which holds no schema, is refused only below the
/// relation: the limit at the relation's own size is admitted, and the same
/// limit refuses the materialized compilation, whose emission estimate does
/// not fit.
#[test]
fn a_streamed_document_is_admitted_at_the_relation_size_that_refuses_materializing() {
    let fixture = Corpus::scaled(8).fixture();
    let refused = stream_schema_relation(
        &fixture.request().with_coverage_memory_limit(1 << 10),
        &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
        SchemaDocument::OpenApi,
        &mut Vec::new(),
    )
    .expect_err("a one KiB limit is under the relation");
    let SchemaCompileError::CoverageMemoryLimit {
        required,
        emission_bytes: 0,
        ..
    } = refused
    else {
        panic!("expected the relation refusal, found {refused:?}");
    };
    let under = fixture.request().with_coverage_memory_limit(required - 1);
    assert!(matches!(
        stream_schema_relation(
            &under,
            &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
            SchemaDocument::OpenApi,
            &mut Vec::new()
        ),
        Err(SchemaCompileError::CoverageMemoryLimit {
            emission_bytes: 0,
            ..
        })
    ));
    let at_relation = fixture.request().with_coverage_memory_limit(required);
    stream_schema_relation(
        &at_relation,
        &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
        SchemaDocument::OpenApi,
        &mut Vec::new(),
    )
    .expect("the relation's own size is admitted for a streamed document");
    let materialized = compile_schema_relation(
        &at_relation,
        &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
    )
    .expect_err("the same limit leaves no room for the materialized schema");
    assert!(matches!(
        materialized,
        SchemaCompileError::CoverageMemoryLimit { emission_bytes, .. } if emission_bytes > 0
    ));
}

/// A request that selects the shaped surface and projects a value vocabulary
/// streams the same documents the materialized compilation builds, with the
/// vocabulary's enumeration definition and the reference to it.
#[test]
fn a_shaped_request_with_a_value_vocabulary_streams_its_enumeration() {
    const TURTLE: &str = r#"
        @prefix sh: <http://www.w3.org/ns/shacl#> .
        @prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
        @prefix v: <https://example.org/vocab/> .
        @prefix m: <https://example.org/marker/> .
        v:Stability a m:AbstractIndividualType .
        v:stable a v:Stability ; rdfs:label "Stable" ; rdfs:comment "A stable term." .
        v:deprecated a v:Stability .
        v:ThingShape a sh:NodeShape ;
            sh:targetClass v:Thing ;
            sh:property [ sh:path v:stability ; sh:class v:Stability ; sh:minCount 1 ] .
    "#;
    let dataset =
        purrdf_rdf::parse_dataset(TURTLE.as_bytes(), "text/turtle", None).expect("Turtle");
    let shapes = purrdf_shapes::shapes::from_dataset(&dataset).expect("shapes");
    let namespaces = purrdf_shapes::json_schema::Namespaces::new(
        "v",
        &[("v".to_owned(), "https://example.org/vocab/".to_owned())],
    )
    .expect("namespaces");
    let vocab = purrdf_shapes::json_schema::ValueVocab::new(
        "https://example.org/marker/AbstractIndividualType",
    );
    let projection = purrdf_shapes::json_schema::ValueVocabProjection {
        vocab: &vocab,
        ontology: dataset.as_ref(),
    };
    let request = SchemaCompileRequest::from_value_vocab_projection(
        &shapes,
        &namespaces,
        &projection,
        purrdf_shapes::json_schema::SchemaSurfaceMode::ShapedOnly,
    );
    let built = compile_schema_relation(
        &request,
        &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
    )
    .expect("materialized");
    assert!(
        built.compiled.schema_json.contains("\"StabilityEnum\""),
        "the fixture projects the enumeration"
    );
    let relation = request
        .assemble_relation(&mut purrdf_core::CanonicalizationControl::new(
            purrdf_core::CANON_CORPUS_POLICY,
            None,
        ))
        .expect("assembly");
    for (document, expected) in [
        (SchemaDocument::JsonSchema, &built.compiled.schema_json),
        (SchemaDocument::OpenApi, &built.compiled.openapi_json),
    ] {
        let mut sink = Vec::new();
        let done = relation.stream(document, &mut sink).expect("streamed");
        assert_eq!(done.losses.entries(), built.compiled.losses.entries());
        assert_eq!(
            json::read(&String::from_utf8(sink).expect("UTF-8")).expect("streamed JSON"),
            json::read(expected).expect("materialized JSON")
        );
    }
}

/// One format materialized alone is that format of the two-document
/// compilation, so the single-format comparison against a streamed document
/// compares the same text.
#[test]
fn one_materialized_document_is_its_half_of_the_compilation() {
    let fixture = Corpus::scaled(64).fixture();
    let request = fixture.request();
    let relation = request
        .assemble_relation(&mut purrdf_core::CanonicalizationControl::new(
            purrdf_core::CANON_CORPUS_POLICY,
            None,
        ))
        .expect("assembly");
    let both = relation.compile().expect("both documents");
    let json_schema = relation
        .compile_document(SchemaDocument::JsonSchema)
        .expect("JSON Schema alone");
    let openapi = relation
        .compile_document(SchemaDocument::OpenApi)
        .expect("OpenAPI alone");
    assert_eq!(json_schema.text, both.schema_json);
    assert_eq!(openapi.text, both.openapi_json);
    assert_eq!(json_schema.losses.entries(), both.losses.entries());
}

/// Writing a document a definition at a time holds less than building it. For
/// each format, the streamed peak (relation assembly plus the streamed write to
/// a discarding sink) is under the peak of the same format materialized (relation
/// assembly plus one held document string). Each streamed window is compared
/// only with its own format's baseline, so a regression that buffers one whole
/// document cannot hide behind a baseline that materializes both.
#[test]
fn streaming_a_document_to_a_discarding_sink_peaks_below_materializing_it() {
    let fixture = Corpus::scaled(8).fixture();
    let request = fixture.request();
    for document in [SchemaDocument::JsonSchema, SchemaDocument::OpenApi] {
        let window = CurrentThreadWindow::open();
        stream_schema_relation(
            &request,
            &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
            document,
            &mut io::sink(),
        )
        .expect("streamed");
        let streamed_peak = window.close().peak_working_bytes;

        let window = CurrentThreadWindow::open();
        let relation = request
            .assemble_relation(&mut purrdf_core::CanonicalizationControl::new(
                purrdf_core::CANON_CORPUS_POLICY,
                None,
            ))
            .expect("assembled");
        let held = relation.compile_document(document).expect("materialized");
        let materialized_peak = window.close().peak_working_bytes;
        drop(held);

        assert!(
            streamed_peak < materialized_peak,
            "{document:?}: streamed peak {streamed_peak} against materialized {materialized_peak}"
        );
    }
}

/// One assembled relation serves several emissions: emitting from it leaves
/// it as it was. Each later emission, a streamed document and a materialized
/// one, equals the document a fresh assembly gives, so an emission that
/// changed the relation would fail here.
#[test]
fn emitting_from_an_assembly_leaves_it_as_a_fresh_one() {
    let fixture = Corpus::scaled(64).fixture();
    let request = fixture.request();
    let fresh = compile_schema_relation(
        &request,
        &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
    )
    .expect("fresh assembly");
    let relation = request
        .assemble_relation(&mut purrdf_core::CanonicalizationControl::new(
            purrdf_core::CANON_CORPUS_POLICY,
            None,
        ))
        .expect("assembly");
    let mut json_schema = Vec::new();
    let mut openapi = Vec::new();
    relation
        .stream(SchemaDocument::JsonSchema, &mut json_schema)
        .expect("JSON Schema");
    relation
        .stream(SchemaDocument::OpenApi, &mut openapi)
        .expect("OpenAPI");
    let mut later_json_schema = Vec::new();
    relation
        .stream(SchemaDocument::JsonSchema, &mut later_json_schema)
        .expect("JSON Schema after OpenAPI");
    let later = relation
        .compile_document(SchemaDocument::OpenApi)
        .expect("materialized after streaming");
    assert_eq!(later.text, fresh.compiled.openapi_json);
    assert_eq!(
        json::read(&String::from_utf8(later_json_schema).expect("UTF-8"))
            .expect("later streamed JSON Schema"),
        json::read(&fresh.compiled.schema_json).expect("fresh JSON Schema")
    );
    assert_eq!(
        json::read(&String::from_utf8(json_schema).expect("UTF-8")).expect("streamed JSON Schema"),
        json::read(&fresh.compiled.schema_json).expect("fresh JSON Schema")
    );
    assert_eq!(
        json::read(&String::from_utf8(openapi).expect("UTF-8")).expect("streamed OpenAPI"),
        json::read(&fresh.compiled.openapi_json).expect("fresh OpenAPI")
    );
}
