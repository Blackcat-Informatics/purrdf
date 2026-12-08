// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The memory bound and the compact forms of the schema coverage relation.
//!
//! The relation holds one cell per eligible class and catalogued property. A
//! caller-stated memory limit refuses an oversized request from the facts
//! alone, and the sparse and relation-only forms state the same decisions
//! without a copy of the provenance per cell.

use purrdf_shapes::json_schema::{
    SchemaCompileError, SchemaCompileRequest, compile_schema, compile_schema_relation,
};
use purrdf_testkit::prop::prelude::*;

#[path = "support/coverage_corpus.rs"]
mod coverage_corpus;

use coverage_corpus::Corpus;

fn control() -> purrdf_core::CanonicalizationControl<'static> {
    purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None)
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
                |(classes, properties, parents, domains, restrictions, shaped, external)| Corpus {
                    classes,
                    properties,
                    parents,
                    domains,
                    restrictions,
                    shaped,
                    external,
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
        prop_assert_eq!(sparse.expand(), dense);

        // A shaped class outside the caller namespace has coverage rows but no
        // schema key, so compilation refuses it.
        if corpus.external {
            return Ok(());
        }
        let full = compile_schema(&request, &mut control()).expect("full compilation");
        let relation =
            compile_schema_relation(&request, &mut control()).expect("relation compilation");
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
    let relation = compile_schema_relation(&unbounded, &mut control()).expect("unbounded relation");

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

    // The relation-only compilation states its own required bytes: one byte
    // less refuses it, and the stated bytes admit it with the same output.
    let relation_required = match compile_schema_relation(
        &fixture.request().with_coverage_memory_limit(0),
        &mut control(),
    ) {
        Err(SchemaCompileError::CoverageMemoryLimit { required, .. }) => required,
        other => panic!("a zero limit must refuse the relation-only build: {other:?}"),
    };
    assert!(matches!(
        compile_schema_relation(
            &fixture.request().with_coverage_memory_limit(relation_required - 1),
            &mut control()
        ),
        Err(SchemaCompileError::CoverageMemoryLimit { required, .. }) if required == relation_required
    ));
    let admitted = compile_schema_relation(
        &fixture
            .request()
            .with_coverage_memory_limit(relation_required),
        &mut control(),
    )
    .expect("a limit at the required bytes admits the relation-only build");
    assert_eq!(admitted.compiled.schema_json, relation.compiled.schema_json);
    assert_eq!(admitted.key, relation.key);
}

/// The compile path counts the schema it emits as well as the relation: a
/// limit one byte below the bytes needed refuses `compile_schema` and
/// `compile_schema_relation` before any schema is emitted, naming the limit and
/// the bytes needed, and the stated bytes admit them with output byte-identical
/// to the unbounded request. The bytes include at least the two documents the
/// compilation returns.
#[test]
fn compile_path_limit_refuses_below_the_required_bytes_and_admits_at_them() {
    let fixture = restricted_corpus().fixture();
    let unbounded = compile_schema(&fixture.request(), &mut control()).expect("unbounded compile");
    let unbounded_relation =
        compile_schema_relation(&fixture.request(), &mut control()).expect("unbounded relation");
    let documents = unbounded.compiled.schema_json.len() + unbounded.compiled.openapi_json.len();

    let refused = |limit: usize, relation_only: bool| {
        let request = fixture.request().with_coverage_memory_limit(limit);
        if relation_only {
            compile_schema_relation(&request, &mut control()).err()
        } else {
            compile_schema(&request, &mut control()).err()
        }
    };
    for relation_only in [false, true] {
        let Some(SchemaCompileError::CoverageMemoryLimit {
            required,
            emission_bytes,
            ..
        }) = refused(0, relation_only)
        else {
            panic!("a zero limit must refuse the compile path");
        };
        assert!(
            emission_bytes >= documents,
            "the emitted schema counts at least the documents returned: {emission_bytes} < {documents}"
        );
        assert!(required > emission_bytes);

        assert!(matches!(
            refused(required - 1, relation_only),
            Some(SchemaCompileError::CoverageMemoryLimit { limit, required: again, .. })
                if limit == required - 1 && again == required
        ));
        let at = fixture.request().with_coverage_memory_limit(required);
        let (schema, openapi, key) = if relation_only {
            let admitted = compile_schema_relation(&at, &mut control()).expect("admitted");
            (
                admitted.compiled.schema_json,
                admitted.compiled.openapi_json,
                admitted.key,
            )
        } else {
            let admitted = compile_schema(&at, &mut control()).expect("admitted");
            (
                admitted.compiled.schema_json,
                admitted.compiled.openapi_json,
                admitted.key,
            )
        };
        assert_eq!(schema, unbounded.compiled.schema_json);
        assert_eq!(openapi, unbounded.compiled.openapi_json);
        assert_eq!(key, unbounded_relation.key);
    }
}
