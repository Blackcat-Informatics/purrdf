// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The memory bound and the compact forms of the schema coverage relation.
//!
//! The relation holds one cell per eligible class and catalogued property. A
//! caller-stated memory limit refuses an oversized request from the facts
//! alone, and the sparse and relation-only forms state the same decisions
//! without a copy of the provenance per cell.

use purrdf_shapes::json_schema::{
    SchemaCompileError, SchemaCompileRequest, SchemaSurfaceMode, compile_schema,
    compile_schema_relation,
};
use purrdf_testkit::prop::prelude::*;
use thin_rust_alloc_probe::{CountingAllocator, CurrentThreadWindow};

#[path = "support/coverage_corpus.rs"]
mod coverage_corpus;

use coverage_corpus::Corpus;

#[global_allocator]
static GLOBAL: CountingAllocator = CountingAllocator;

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
            any::<bool>(),
        )
            .prop_map(
                |(
                    classes,
                    properties,
                    parents,
                    domains,
                    restrictions,
                    shaped,
                    external,
                    datatype_range,
                )| Corpus {
                    classes,
                    properties,
                    parents,
                    domains,
                    restrictions,
                    shaped,
                    external,
                    datatype_range,
                },
            )
    })
}

prop_test! {
    #![prop_config(Config::with_env_cases(48))]

    /// The sparse form is the dense report stated compactly: expanding it
    /// yields exactly the dense rows, class by class and provenance by
    /// provenance, and the relation-only build compiles the same schemas under
    /// the same key as the build that also keeps the rows.
    #[test]
    fn sparse_coverage_expands_to_the_dense_rows_and_the_relation_alone_compiles_the_same(
        corpus in arb_corpus(),
    ) {
        let fixture = corpus.fixture();
        let request = fixture.request();
        let dense = request.coverage_report().expect("dense report");
        let sparse = request.sparse_coverage_report().expect("sparse report");
        prop_assert_eq!(&sparse.expand(), &dense);

        // A shaped class outside the caller namespace has coverage rows but no
        // schema key, so compilation refuses it.
        if corpus.external {
            return Ok(());
        }
        let full = compile_schema(&request, &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None)).expect("full compilation");
        let relation =
            compile_schema_relation(&request, &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None)).expect("relation compilation");
        // Skipping emission must preserve every decision and its provenance.
        prop_assert_eq!(&dense, &full.coverage);
        prop_assert_eq!(&relation.compiled.schema_json, &full.compiled.schema_json);
        prop_assert_eq!(&relation.compiled.openapi_json, &full.compiled.openapi_json);
        prop_assert_eq!(relation.key, full.key);
    }
}

/// The sparse form expands to the dense rows on the shape the allocation bench
/// measures, at an eighth of its scale: a class tree whose scattered
/// restrictions fan out to every subclass, over domainless properties.
#[test]
fn sparse_coverage_expands_to_the_dense_rows_on_the_bench_corpus() {
    let corpus = Corpus::scaled(8);
    assert_eq!(corpus.cells(), 266 * 101);
    let fixture = corpus.fixture();
    let request = fixture.request();
    let dense = request.coverage_report().expect("dense report");
    let sparse = request.sparse_coverage_report().expect("sparse report");
    assert!(
        sparse
            .properties()
            .iter()
            .map(|property| property.classes.len())
            .sum::<usize>()
            < dense
                .properties
                .iter()
                .map(|property| property.classes.len())
                .sum::<usize>(),
        "restrictions that fan out leave most cells at their property's default"
    );
    assert_eq!(sparse.expand(), dense);
}

/// A forest where every restriction fans out to subclasses and every class has
/// a direct shape on some property, so the cells differ in provenance.
fn restricted_corpus() -> Corpus {
    Corpus {
        classes: 6,
        properties: 4,
        parents: vec![0, 0, 0, 1, 1, 2],
        domains: vec![None, None, Some(1), None],
        restrictions: vec![(0, 0), (1, 1), (2, 0), (3, 3), (5, 1)],
        shaped: vec![true, false, false, true, false, false],
        external: false,
        datatype_range: false,
    }
}

/// A limit below the bytes the relation needs refuses the request, naming the
/// limit and the exact bytes needed, and a limit at that size builds the same
/// output the unbounded request builds. The neighbouring pair is the claim: a
/// refusal that also rejected the valid case would pass every other test.
#[test]
fn coverage_memory_limit_refuses_below_the_required_bytes_and_admits_at_them() {
    let fixture = restricted_corpus().fixture();
    let unbounded = fixture.request();
    let dense = unbounded.coverage_report().expect("unbounded dense report");
    let sparse = unbounded
        .sparse_coverage_report()
        .expect("unbounded sparse report");

    let required_by = |request: SchemaCompileRequest<'_>| match request
        .with_coverage_memory_limit(0)
        .coverage_report()
    {
        Err(SchemaCompileError::CoverageMemoryLimit {
            limit: 0,
            required,
            cells,
            provenance_bytes,
            emission_bytes: 0,
        }) => (required, cells, provenance_bytes),
        other => panic!("a zero limit must refuse with the required size: {other:?}"),
    };
    let (dense_required, cells, dense_provenance) = required_by(fixture.request());
    assert!(dense_required > 0 && dense_provenance > 0);
    assert_eq!(cells, 6 * 4);

    assert!(matches!(
        fixture
            .request()
            .with_coverage_memory_limit(dense_required - 1)
            .coverage_report(),
        Err(SchemaCompileError::CoverageMemoryLimit { limit, required, .. })
            if limit == dense_required - 1 && required == dense_required
    ));
    assert_eq!(
        fixture
            .request()
            .with_coverage_memory_limit(dense_required)
            .coverage_report()
            .expect("a limit at the required bytes admits the build"),
        dense
    );

    let sparse_required = match fixture
        .request()
        .with_coverage_memory_limit(0)
        .sparse_coverage_report()
    {
        Err(SchemaCompileError::CoverageMemoryLimit { required, .. }) => required,
        other => panic!("a zero limit must refuse the sparse form: {other:?}"),
    };
    assert!(
        sparse_required < dense_required,
        "interned provenance and shared cells need fewer bytes than dense rows"
    );
    assert!(matches!(
        fixture
            .request()
            .with_coverage_memory_limit(sparse_required - 1)
            .sparse_coverage_report(),
        Err(SchemaCompileError::CoverageMemoryLimit { required, .. }) if required == sparse_required
    ));
    assert_eq!(
        fixture
            .request()
            .with_coverage_memory_limit(sparse_required)
            .sparse_coverage_report()
            .expect("a limit at the required bytes admits the sparse build"),
        sparse
    );
}

/// The compile path counts the relation before building it and the schema it
/// emits before emitting it. A limit below the relation is refused with the
/// relation's bytes and no emitted schema; a limit one byte below the total is
/// refused naming the limit and the total; the total admits both entry points
/// with output, losses, key and coverage identical to the unbounded request.
/// The total includes at least the two documents the compilation returns.
#[test]
fn compile_path_limit_refuses_below_the_required_bytes_and_admits_at_them() {
    let fixture = restricted_corpus().fixture();
    let unbounded = compile_schema(
        &fixture.request(),
        &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
    )
    .expect("unbounded compile");
    let unbounded_relation = compile_schema_relation(
        &fixture.request(),
        &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
    )
    .expect("unbounded relation");
    let documents = unbounded.compiled.schema_json.len() + unbounded.compiled.openapi_json.len();

    let attempt = |limit: usize, relation_only: bool| {
        let request = fixture.request().with_coverage_memory_limit(limit);
        if relation_only {
            compile_schema_relation(
                &request,
                &mut purrdf_core::CanonicalizationControl::new(
                    purrdf_core::CANON_CORPUS_POLICY,
                    None,
                ),
            )
            .err()
        } else {
            compile_schema(
                &request,
                &mut purrdf_core::CanonicalizationControl::new(
                    purrdf_core::CANON_CORPUS_POLICY,
                    None,
                ),
            )
            .err()
        }
    };
    for relation_only in [false, true] {
        // Below the relation: refused before the relation is built, with no
        // schema counted.
        let Some(SchemaCompileError::CoverageMemoryLimit {
            required: relation_required,
            emission_bytes: 0,
            ..
        }) = attempt(0, relation_only)
        else {
            panic!("a zero limit must refuse the relation of the compile path");
        };
        // At the relation: the relation fits and the emitted schema does not.
        let Some(SchemaCompileError::CoverageMemoryLimit {
            required,
            emission_bytes,
            ..
        }) = attempt(relation_required, relation_only)
        else {
            panic!("the relation alone must not admit the emitted schema");
        };
        assert!(
            emission_bytes >= documents,
            "the emitted schema counts at least the documents returned: {emission_bytes} < {documents}"
        );
        assert_eq!(required, relation_required + emission_bytes);

        assert!(matches!(
            attempt(required - 1, relation_only),
            Some(SchemaCompileError::CoverageMemoryLimit { limit, required: again, .. })
                if limit == required - 1 && again == required
        ));
        let at = fixture.request().with_coverage_memory_limit(required);
        if relation_only {
            let admitted = compile_schema_relation(
                &at,
                &mut purrdf_core::CanonicalizationControl::new(
                    purrdf_core::CANON_CORPUS_POLICY,
                    None,
                ),
            )
            .expect("admitted");
            assert_eq!(
                admitted.compiled.schema_json,
                unbounded.compiled.schema_json
            );
            assert_eq!(
                admitted.compiled.openapi_json,
                unbounded.compiled.openapi_json
            );
            assert_eq!(admitted.compiled.losses, unbounded.compiled.losses);
            assert_eq!(admitted.key, unbounded_relation.key);
        } else {
            let admitted = compile_schema(
                &at,
                &mut purrdf_core::CanonicalizationControl::new(
                    purrdf_core::CANON_CORPUS_POLICY,
                    None,
                ),
            )
            .expect("admitted");
            assert_eq!(
                admitted.compiled.schema_json,
                unbounded.compiled.schema_json
            );
            assert_eq!(
                admitted.compiled.openapi_json,
                unbounded.compiled.openapi_json
            );
            assert_eq!(admitted.compiled.losses, unbounded.compiled.losses);
            assert_eq!(admitted.coverage, unbounded.coverage);
            assert_eq!(admitted.key, unbounded.key);
        }
    }
}

/// A compile refused at the relation bound never builds the relation: its peak
/// working bytes are a small fraction of the unbounded compile's, on the shape
/// the allocation bench measures at an eighth of its scale.
#[test]
fn compile_refused_at_the_relation_bound_allocates_no_cells() {
    let fixture = Corpus::scaled(8).fixture();
    let window = CurrentThreadWindow::open();
    let refused = compile_schema(
        &fixture.request().with_coverage_memory_limit(1 << 20),
        &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
    )
    .expect_err("a one MiB limit refuses the compile path");
    let refused_peak = window.close().peak_working_bytes;
    assert!(matches!(
        refused,
        SchemaCompileError::CoverageMemoryLimit {
            emission_bytes: 0,
            ..
        }
    ));

    let window = CurrentThreadWindow::open();
    let built = compile_schema(
        &fixture.request(),
        &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
    )
    .expect("unbounded compile");
    let built_peak = window.close().peak_working_bytes;
    drop(built);
    assert!(
        refused_peak.saturating_mul(20) < built_peak,
        "the refusal builds no cells: peak {refused_peak} against {built_peak}"
    );
}

/// A shaped-only build never admits an unshaped property into a class, so its
/// count holds no property definitions: the limit at its own required size is
/// admitted and one byte under is refused, and the same request in the
/// ontology-complete mode, which does build the definitions, needs more.
#[test]
fn shaped_only_limit_counts_only_what_that_mode_allocates() {
    let fixture = restricted_corpus().fixture();
    let shaped = || {
        SchemaCompileRequest::new(
            &fixture.shapes,
            &fixture.namespaces,
            fixture.ontology.as_ref(),
            SchemaSurfaceMode::ShapedOnly,
        )
    };
    let required_of = |request: SchemaCompileRequest<'_>| match compile_schema_relation(
        &request.with_coverage_memory_limit(0),
        &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
    ) {
        Err(SchemaCompileError::CoverageMemoryLimit {
            required,
            emission_bytes: 0,
            ..
        }) => required,
        other => panic!("a zero limit must refuse the relation: {other:?}"),
    };
    let required = required_of(shaped());
    assert!(
        required < required_of(fixture.request()),
        "a shaped-only build holds no property definitions"
    );

    let unbounded = compile_schema_relation(
        &shaped(),
        &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
    )
    .expect("unbounded");
    let admitted = compile_schema_relation(
        &shaped().with_coverage_memory_limit(required),
        &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
    )
    .expect("a limit at the required bytes admits the shaped-only build");
    assert_eq!(
        admitted.compiled.schema_json,
        unbounded.compiled.schema_json
    );
    assert_eq!(admitted.key, unbounded.key);
    assert!(matches!(
        compile_schema_relation(
            &shaped().with_coverage_memory_limit(required - 1),
            &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None)
        ),
        Err(SchemaCompileError::CoverageMemoryLimit { limit, required: again, .. })
            if limit == required - 1 && again == required
    ));

    // The dense entry point states its own bytes, and they admit it the same way.
    let dense_required = match compile_schema(
        &shaped().with_coverage_memory_limit(0),
        &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
    ) {
        Err(SchemaCompileError::CoverageMemoryLimit { required, .. }) => required,
        other => panic!("a zero limit must refuse the dense build: {other:?}"),
    };
    compile_schema(
        &shaped().with_coverage_memory_limit(dense_required),
        &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
    )
    .expect("a limit at the required bytes admits the dense shaped-only build");
    assert!(matches!(
        compile_schema(
            &shaped().with_coverage_memory_limit(dense_required - 1),
            &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None)
        ),
        Err(SchemaCompileError::CoverageMemoryLimit { .. })
    ));
}
