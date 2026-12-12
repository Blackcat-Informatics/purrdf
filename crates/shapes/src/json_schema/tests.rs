// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use super::shape_body::{nil_list_schema, pattern_error_fact};
use super::*;
use crate::shapes::from_dataset;

const PREFIXES: &str = r"
    @prefix sh:    <http://www.w3.org/ns/shacl#> .
    @prefix xsd:   <http://www.w3.org/2001/XMLSchema#> .
    @prefix rdf:   <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
    @prefix rdfs:  <http://www.w3.org/2000/01/rdf-schema#> .
    @prefix meta: <https://example.org/meta/> .
";

/// The fixture namespace table: `meta` primary, plus the `logic` prefix
/// the cross-namespace tests declare. Nothing is hardcoded in library code
/// — these are DECLARED here exactly as a shapes document would.
fn fixture_ns() -> Namespaces {
    Namespaces::new(
        "meta",
        &[
            ("meta".to_owned(), "https://example.org/meta/".to_owned()),
            (
                "logic".to_owned(),
                "https://blackcatinformatics.ca/logic/".to_owned(),
            ),
        ],
    )
    .expect("fixture namespaces are valid")
}

fn plain_fixture(body: &str) -> (Shapes, ToolArgumentProfile, ToolSchemaLimits) {
    let dataset = crate::text_ingest::parse_turtle_to_dataset(&format!("{PREFIXES}{body}"), None)
        .expect("Turtle fixture");
    let options = crate::engine::ValidationOptions::default().with_recursion(
        crate::recursion::RecursionOptions {
            semantics: crate::recursion::RecursionSemantics::Gfp,
            max_pairs: 10_000,
            max_iterations: 10_000,
        },
    );
    let shapes = crate::shapes::from_dataset_with_options(
        &dataset,
        None,
        &[],
        None,
        None,
        &crate::ShapesImports::new(),
        &options,
    )
    .expect("shape fixture");
    let profile = ToolArgumentProfile {
        root_shape_iri: "https://example.org/meta/Args".into(),
        root_class_iri: "https://example.org/meta/Call".into(),
        fields: [
            ("Args", "customer", "customer_id"),
            ("Args", "limit", "limit"),
            ("Args", "children", "children"),
            ("Child", "name", "name"),
        ]
        .into_iter()
        .filter(|(_, predicate, _)| body.contains(&format!("meta:{predicate}")))
        .map(|(parent, predicate, member)| ToolFieldBinding {
            parent_shape_iri: format!("https://example.org/meta/{parent}"),
            predicate_iri: format!("https://example.org/meta/{predicate}"),
            implementation_property: member.into(),
        })
        .collect(),
    };
    (
        shapes,
        profile,
        ToolSchemaLimits {
            work: 100_000,
            bytes: 64_000_000,
            nodes: 1_000_000,
        },
    )
}

#[test]
fn plain_arguments_refuse_invalid_profiles_encodings_and_resource_limits() {
    let (shapes, profile, limits) = plain_fixture(
        r"meta:Args a sh:NodeShape; sh:targetClass meta:Call; sh:property [sh:path meta:customer; sh:datatype xsd:string; sh:maxCount 1].",
    );
    #[expect(
        clippy::result_large_err,
        reason = "assert the original public compiler error and native cause"
    )]
    let compile = |p: &ToolArgumentProfile, l: &ToolSchemaLimits| {
        compile_tool_arguments(&shapes, &fixture_ns(), p, l)
    };
    let valid = compile(&profile, &limits).expect("valid neighboring profile");
    assert!(validates(&valid.schema_json, &json!({"customer_id":"a"})));
    let mut invalid = profile.clone();
    invalid.root_class_iri.push('x');
    assert!(matches!(
        compile(&invalid, &limits),
        Err(ToolSchemaError::InvalidRoot { .. })
    ));
    invalid = profile.clone();
    invalid.fields.clear();
    assert!(matches!(
        compile(&invalid, &limits),
        Err(ToolSchemaError::IncompleteBinding { .. })
    ));
    invalid = profile.clone();
    invalid.fields.push(invalid.fields[0].clone());
    assert!(matches!(
        compile(&invalid, &limits),
        Err(ToolSchemaError::DuplicateBinding { .. })
    ));
    invalid = profile.clone();
    let mut collision = invalid.fields[0].clone();
    collision.predicate_iri.push_str("_other");
    invalid.fields.push(collision);
    assert!(matches!(
        compile(&invalid, &limits),
        Err(ToolSchemaError::AmbiguousBinding { .. })
    ));
    for resource in ["work", "bytes", "nodes"] {
        let mut small = limits;
        match resource {
            "work" => small.work = 0,
            "bytes" => small.bytes = 0,
            _ => small.nodes = 0,
        }
        assert!(
            matches!(compile(&profile, &small), Err(ToolSchemaError::Exhausted { resource: r, .. }) if r == resource)
        );
    }
    let (unsupported, profile, limits) = plain_fixture(
        r"meta:Args a sh:NodeShape; sh:targetClass meta:Call; sh:property [sh:path meta:customer; sh:datatype rdf:langString; sh:maxCount 1].",
    );
    assert!(matches!(
        compile_tool_arguments(&unsupported, &fixture_ns(), &profile, &limits),
        Err(ToolSchemaError::UnsupportedConstruct { .. })
    ));
    let inactive_body = "meta:Args a sh:NodeShape; sh:targetClass meta:Call; sh:property [sh:path meta:customer; sh:datatype xsd:string; sh:maxCount 1]; sh:property [sh:path [sh:inversePath meta:unused]; sh:datatype rdf:langString; sh:deactivated true].";
    let (inactive, profile, limits) = plain_fixture(inactive_body);
    let inactive_output = compile_tool_arguments(&inactive, &fixture_ns(), &profile, &limits)
        .expect("inactive unsupported property is ignored on an open shape");
    assert!(validates(
        &inactive_output.schema_json,
        &json!({"customer_id":"ok"})
    ));
    let (active, profile, limits) =
        plain_fixture(&inactive_body.replace("sh:deactivated true", "sh:deactivated false"));
    assert!(matches!(
        compile_tool_arguments(&active, &fixture_ns(), &profile, &limits),
        Err(ToolSchemaError::UnsupportedConstruct { .. })
    ));
    let oversized = "a".repeat(purrdf_core::xsd_regex::MAX_SOURCE_BYTES + 1);
    let body = format!(
        "meta:Args a sh:NodeShape; sh:targetClass meta:Call; sh:property [sh:path meta:customer; sh:datatype xsd:string; sh:maxCount 1; sh:pattern \"{oversized}\"]."
    );
    let (shapes, profile, mut limits) = plain_fixture(&body);
    limits.work = 1_000_000;
    let error = compile_tool_arguments(&shapes, &fixture_ns(), &profile, &limits)
        .expect_err("oversized source retains its regex refusal");
    assert!(matches!(
        &error,
        ToolSchemaError::Pattern { shape, property, cause: purrdf_core::xsd_regex::Ecma262Error::Source(_), .. }
            if shape.contains("https://example.org/meta/Args") && property == "customer_id"
    ));
    assert!(
        std::error::Error::source(&error)
            .and_then(|cause| cause.downcast_ref::<purrdf_core::xsd_regex::Ecma262Error>())
            .is_some()
    );
}

#[test]
fn plain_arguments_preserve_recursive_references_and_unmodeled_loss_locations() {
    let (shapes, mut profile, limits) = plain_fixture(
        r"
        meta:Args a sh:NodeShape; sh:targetClass meta:Call; sh:closed true;
            sh:property [sh:path meta:customer; sh:datatype xsd:string; sh:maxCount 1; sh:equals meta:other];
            sh:property [sh:path meta:children; sh:node meta:Args; sh:maxCount 3].
    ",
    );
    profile
        .fields
        .retain(|field| !field.parent_shape_iri.ends_with("Child"));
    let output = compile_tool_arguments(&shapes, &fixture_ns(), &profile, &limits)
        .expect("recursive plain compilation");
    assert!(validates(
        &output.schema_json,
        &json!({"customer_id":"a","children":[{"children":[{}]}]})
    ));
    assert!(!validates(
        &output.schema_json,
        &json!({"children":[{"unknown":true}]})
    ));
    assert!(output.schema_json.contains("$ref"));
    assert!(has_loss(
        &output.losses,
        "sh:equals",
        "<https://example.org/meta/Args>"
    ));
    assert!(
        !output
            .losses
            .entries()
            .iter()
            .any(|entry| entry.code == "sh:property")
    );
    let legacy = compile(&shapes, &fixture_ns()).expect("legacy compilation");
    assert!(legacy.schema_json.contains("@id"));
}

fn compile_ttl(body: &str) -> CompiledSchema {
    let ttl = format!("{PREFIXES}{body}");
    let dataset = crate::text_ingest::parse_turtle_to_dataset(&ttl, None).expect("Turtle parse");
    let shapes = from_dataset(&dataset).expect("shape parse");
    compile(&shapes, &fixture_ns()).expect("schema compilation")
}

#[test]
fn maximal_string_length_compiles_without_overflow_and_preserves_smaller_limits() {
    let instance = |text: &str| json!({ "@type": "meta:Thing", "meta:label": text });
    for (limit, accepted, rejected) in [
        (u64::MAX, "a string below the maximal length", None),
        (2, "猫🐈", Some("abc")),
        (0, "", Some("a")),
    ] {
        let compiled = compile_ttl(&format!(
            "meta:Shape a sh:NodeShape; sh:targetClass meta:Thing; \
             sh:property [sh:path meta:label; sh:datatype xsd:string; \
             sh:maxCount 1; sh:maxLength {limit}]."
        ));
        assert!(validates(&compiled.schema_json, &instance(accepted)));
        if let Some(rejected) = rejected {
            assert!(!validates(&compiled.schema_json, &instance(rejected)));
        }
        assert_eq!(compiled.losses.entries(), []);
    }
}

fn compile_ontology(
    shapes_body: &str,
    ontology_body: &str,
    mode: SchemaSurfaceMode,
) -> SchemaCompilation {
    let shapes_dataset = crate::text_ingest::parse_turtle_to_dataset(
        &format!("{PREFIXES}@prefix owl: <http://www.w3.org/2002/07/owl#> .\n{shapes_body}"),
        None,
    )
    .expect("shapes Turtle");
    let shapes = from_dataset(&shapes_dataset).expect("shapes graph");
    let ontology = crate::text_ingest::parse_turtle_to_dataset(
        &format!("{PREFIXES}@prefix owl: <http://www.w3.org/2002/07/owl#> .\n{ontology_body}"),
        None,
    )
    .expect("ontology Turtle");
    compile_schema(
        &SchemaCompileRequest::new(&shapes, &fixture_ns(), ontology.as_ref(), mode),
        &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
    )
    .expect("ontology schema compilation")
}

fn schema_of(c: &CompiledSchema) -> Value {
    purrdf_lex::json::read(&c.schema_json).expect("schema is valid JSON")
}

fn def<'a>(schema: &'a Value, name: &str) -> &'a Value {
    &schema["$defs"][name]
}

/// The node-reference alternative of a `sh:class` value schema without a
/// definition — beside `rdf:nil`'s empty list, which such a class admits
/// as it admits node references.
fn node_ref_alternative(schema: &Value) -> &Value {
    let alternatives = schema["anyOf"].as_array().expect("anyOf alternatives");
    assert!(
        alternatives
            .iter()
            .any(|alternative| alternative == &nil_list_schema()),
        "rdf:nil is admitted: {schema}"
    );
    alternatives
        .iter()
        .find(|alternative| alternative["required"] == json!(["@id"]))
        .expect("a node-reference alternative")
}

#[test]
fn primary_class_named_annotation_is_disambiguated_from_the_reserved_def() {
    // A caller (ontology) class whose bare local name collides with a
    // purrdf-RESERVED JSON-Schema `$def` key ("Annotation") must NOT hard-fail
    // the build (the pre-fix behavior was a `DefinitionCollision` panic): it is
    // keyed by its CURIE ("meta:Annotation") so the reserved definition survives.
    let schema = schema_of(&compile_ttl(
        r"
        meta:AnnotationShape a sh:NodeShape ;
            sh:targetClass meta:Annotation ;
            sh:property [ sh:path meta:label ; sh:maxCount 1 ] .",
    ));
    assert!(
        def(&schema, "meta:Annotation").is_object(),
        "the primary class meta:Annotation must be keyed by its CURIE, disambiguated \
         from the reserved key"
    );
    assert!(
        def(&schema, "Annotation").is_object(),
        "the purrdf-reserved Annotation $def must remain intact (not clobbered)"
    );
}

/// Whether `ledger` carries an entry matching BOTH `code` exactly AND
/// `subject` exactly (the shape/class IRI `Ctx::record`/`loss_entry` stored
/// on `location.subject`) — never a suffix match, so no migrated assertion
/// is weakened relative to the pre-ledger `l.shape_iri.ends_with(..)` checks.
/// Whether `ledger` records `code` concerning the IRI `subject` names,
/// written `<iri>`.
fn has_loss(ledger: &LossLedger, code: &str, subject: &str) -> bool {
    let iri = subject
        .strip_prefix('<')
        .and_then(|rest| rest.strip_suffix('>'))
        .expect("a loss subject is written <iri>");
    let subject = LossSubject::Term(LossTerm::Iri(iri.to_owned()));
    ledger
        .entries()
        .iter()
        .any(|e| e.code == code && e.subject == subject)
}

/// Validate a JSON-LD instance node against the emitted `schema_json` with an
/// independent JSON Schema (draft 2020-12) validator, returning whether
/// the instance is ACCEPTED.
///
/// This is the production-surface observation the acceptance criteria demand:
/// it exercises the exact string `CompiledSchema.schema_json` the way a
/// downstream consumer (e.g. gmeow-ontology) would, rather than asserting the
/// schema's JSON shape.
fn validates(schema_json: &str, instance: &Value) -> bool {
    emitted_schema(metaschemas(), schema_json)
        .expect("emitted schema compiles under draft 2020-12")
        .is_valid(instance)
        .expect("emitted schema evaluation completes")
}

/// The draft 2020-12 meta-schemas the emitted schema declares, from the
/// workspace's test data (`purrdf-jsonschema` carries none).
fn metaschemas() -> &'static purrdf_jsonschema::Metaschemas {
    static SET: std::sync::OnceLock<purrdf_jsonschema::Metaschemas> = std::sync::OnceLock::new();
    SET.get_or_init(|| {
        purrdf_jsonschema::Metaschemas::new(
            purrdf_testkit::jsonschema_metaschemas::DRAFT_2020_12
                .iter()
                .map(|&(uri, text)| {
                    let document: Value = purrdf_lex::json::read(text).expect("meta-schema JSON");
                    (uri, document)
                }),
        )
        .expect("the draft 2020-12 meta-schemas")
    })
}

/// Compile an emitted `schema_json` against `metaschemas`.
fn emitted_schema(
    metaschemas: &purrdf_jsonschema::Metaschemas,
    schema_json: &str,
) -> Result<purrdf_jsonschema::Schema, purrdf_jsonschema::SchemaError> {
    let schema_val: Value = purrdf_lex::json::read(schema_json).expect("schema is valid JSON");
    purrdf_jsonschema::Schema::from_document(metaschemas, "mem:///instance.schema.json", schema_val)
}

#[test]
fn emitted_schema_compiles_with_its_metaschema_and_names_it_when_absent() {
    let compiled = compile_ttl(
        r"
        meta:PersonShape a sh:NodeShape ;
            sh:targetClass meta:Person ;
            sh:property [ sh:path meta:name ; sh:maxCount 1 ] .",
    );
    emitted_schema(metaschemas(), &compiled.schema_json)
        .expect("compiles with the 2020-12 meta-schemas");
    let none = purrdf_jsonschema::Metaschemas::new(Vec::<(&str, Value)>::new())
        .expect("an empty set is a set");
    match emitted_schema(&none, &compiled.schema_json) {
        Err(purrdf_jsonschema::SchemaError::MissingMetaschema { metaschema, .. }) => {
            assert_eq!(metaschema, "https://json-schema.org/draft/2020-12/schema");
        }
        other => panic!("expected the missing meta-schema to be named, got {other:?}"),
    }
}

#[test]
#[should_panic(expected = "target class has no declared namespace prefix")]
fn unknown_namespace_target_class_hard_fails() {
    // A target class from an UNDECLARED namespace has no prefix CURIE to key
    // its `$defs`/discriminator by; the keying guard must reject it loudly.
    // A DECLARED non-primary prefix (e.g. logic:) is accepted —
    // see `logic_target_class_keyed_by_curie`.
    compile_ttl(
        r"
        @prefix ex: <https://example.org/> .
        ex:PersonShape a sh:NodeShape ;
            sh:targetClass ex:Person ;
            sh:property [ sh:path meta:name ; sh:minCount 1 ] .
    ",
    );
}

#[test]
fn ontology_request_returns_typed_target_key_errors_in_both_modes() {
    let shapes_dataset = crate::text_ingest::parse_turtle_to_dataset(
        &format!(
            "{PREFIXES}@prefix und: <https://undeclared.example/> .
         meta:Shape a sh:NodeShape ; sh:targetClass und:Person ."
        ),
        None,
    )
    .expect("shapes Turtle");
    let shapes = from_dataset(&shapes_dataset).expect("shapes graph");
    let ontology =
        crate::text_ingest::parse_turtle_to_dataset(PREFIXES, None).expect("ontology Turtle");

    for mode in [
        SchemaSurfaceMode::ShapedOnly,
        SchemaSurfaceMode::OntologyComplete,
    ] {
        let error = compile_schema(
            &SchemaCompileRequest::new(&shapes, &fixture_ns(), ontology.as_ref(), mode),
            &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
        )
        .expect_err("unknown target namespace must be typed");
        assert!(matches!(
            error,
            SchemaCompileError::Namespace { iri, .. }
                if iri == "https://undeclared.example/Person"
        ));
    }
}

#[test]
fn logic_target_class_keyed_by_curie() {
    // A non-primary but KNOWN-prefix target class (logic:) keys its `$defs` body
    // by the full CURIE and discriminates `@type` on that same CURIE, so a
    // closed-world logic node is enforced exactly like a primary-namespace node.
    let schema = schema_of(&compile_ttl(
        r"
        @prefix logic: <https://blackcatinformatics.ca/logic/> .
        logic:CandidateShape a sh:NodeShape ;
            sh:targetClass logic:FormalizationCandidate ;
            sh:property [ sh:path logic:candidateSourceHash ;
                          sh:minCount 1 ; sh:datatype xsd:string ] .
    ",
    ));
    // The body is keyed by the CURIE, not a bare local name.
    assert!(
        def(&schema, "logic:FormalizationCandidate").is_object(),
        "logic class must be keyed by its CURIE in $defs"
    );
    assert!(
        schema["$defs"]["FormalizationCandidate"].is_null(),
        "a logic class must NOT leak under a bare local-name key"
    );
    // The Node discriminator fires on the CURIE @type const and refs the CURIE key.
    let node = def(&schema, "Node");
    let conds = node["allOf"].as_array().expect("Node allOf");
    let fires = conds.iter().any(|c| {
        c["then"]["$ref"] == "#/$defs/logic:FormalizationCandidate"
            && c["if"]["properties"]["@type"]["anyOf"][0]["const"] == "logic:FormalizationCandidate"
    });
    assert!(
        fires,
        "Node must discriminate logic:FormalizationCandidate on its CURIE @type"
    );
}

#[test]
fn test_curie_compaction_and_local_name() {
    let ns = fixture_ns();
    assert_eq!(
        ns.compact_iri("https://example.org/meta/Person"),
        "meta:Person"
    );
    // Builtins are always merged in, even though the fixture never declares xsd.
    assert_eq!(
        ns.compact_iri("http://www.w3.org/2001/XMLSchema#integer"),
        "xsd:integer"
    );
    assert_eq!(
        ns.compact_iri("http://example.org/Foo"),
        "http://example.org/Foo"
    );
}

#[test]
fn test_namespaces_primary_and_def_key() {
    let ns = fixture_ns();
    assert!(ns.is_primary("https://example.org/meta/Person"));
    assert!(!ns.is_primary("https://blackcatinformatics.ca/logic/Claim"));
    assert_eq!(ns.primary_ns(), "https://example.org/meta/");
    // Primary → bare local name; other declared → CURIE; undeclared → full IRI.
    assert_eq!(ns.def_key("https://example.org/meta/Person"), "Person");
    assert_eq!(
        ns.def_key("https://blackcatinformatics.ca/logic/FormalizationCandidate"),
        "logic:FormalizationCandidate"
    );
    assert_eq!(
        ns.def_key("http://example.org/Foo"),
        "http://example.org/Foo"
    );
}

#[test]
fn test_namespaces_unresolved_primary_prefix_is_err() {
    let err = Namespaces::new("gmeow", &[]).expect_err("undeclared primary must fail");
    assert!(matches!(
        &err,
        NamespaceError::UndeclaredPrimary { prefix } if prefix == "gmeow"
    ));
    assert!(
        err.to_string().contains("gmeow") && err.to_string().contains("doc_prefixes"),
        "error must name the prefix and the fix, got {err:?}"
    );
    let namespaces = Namespaces::new(
        "ex",
        &[("ex".to_owned(), "https://example.org/".to_owned())],
    )
    .unwrap();
    let invalid = namespaces.expand_iri("ex:bad value").unwrap_err();
    drop(namespaces);
    let captured = purrdf_testkit::error_capture::Capture::read(&invalid);
    assert_eq!(captured.code, "namespace-invalid-iri");
    assert!(matches!(
        captured.field("input"),
        purrdf_hash::error::ErrorValue::Text("ex:bad value")
    ));
    assert!(matches!(
        captured.field("expanded"),
        purrdf_hash::error::ErrorValue::Text("https://example.org/bad value")
    ));
    assert!(
        std::error::Error::source(&invalid)
            .unwrap()
            .downcast_ref::<purrdf_iri::IriError>()
            .is_some()
    );
    assert_eq!(
        Namespaces::new("xsd", &[])
            .unwrap()
            .expand_iri("xsd:string")
            .unwrap(),
        XSD_STRING
    );
}

#[test]
fn test_namespaces_doc_declaration_wins_over_builtin() {
    // A document may rebind a builtin prefix name; the document wins.
    let ns = Namespaces::new(
        "xsd",
        &[(
            "xsd".to_owned(),
            "https://example.org/custom-xsd/".to_owned(),
        )],
    )
    .expect("rebound builtin");
    assert_eq!(ns.primary_ns(), "https://example.org/custom-xsd/");
    assert_eq!(
        ns.compact_iri("https://example.org/custom-xsd/int"),
        "xsd:int"
    );
    // The other builtins are still merged in.
    assert_eq!(
        ns.compact_iri("http://www.w3.org/ns/shacl#NodeShape"),
        "sh:NodeShape"
    );
}

#[test]
fn test_namespaces_context_object_carries_all_prefixes() {
    let ctx = fixture_ns().context_object();
    assert_eq!(ctx.get("meta"), Some(&json!("https://example.org/meta/")));
    assert_eq!(
        ctx.get("logic"),
        Some(&json!("https://blackcatinformatics.ca/logic/"))
    );
    assert_eq!(ctx.get("xsd"), Some(&json!(XSD_NS)));
    assert_eq!(ctx.get("sh"), Some(&json!(SH_NS)));
}

#[test]
fn caller_owned_namespaces_exclude_implicit_builtins() {
    let ns = Namespaces::new(
        "meta",
        &[
            ("meta".to_owned(), "https://example.org/meta/".to_owned()),
            ("aux".to_owned(), "https://example.org/aux/".to_owned()),
        ],
    )
    .expect("caller namespace declarations are valid");
    assert!(ns.is_caller_owned("https://example.org/meta/Person"));
    assert!(ns.is_caller_owned("https://example.org/aux/Claim"));
    assert!(!ns.is_caller_owned("http://www.w3.org/2002/07/owl#DatatypeProperty"));

    let explicit = Namespaces::new(
        "meta",
        &[
            ("meta".to_owned(), "https://example.org/meta/".to_owned()),
            ("owl".to_owned(), OWL_NS.to_owned()),
        ],
    )
    .expect("explicit builtin declaration is valid");
    assert!(explicit.is_caller_owned("http://www.w3.org/2002/07/owl#DatatypeProperty"));
}

#[test]
fn schema_compilation_key_covers_every_request_input() {
    let shapes_a_dataset = crate::text_ingest::parse_turtle_to_dataset(
        &format!("{PREFIXES}\nmeta:ThingShape a sh:NodeShape ; sh:targetClass meta:Thing ."),
        None,
    )
    .expect("shape graph A");
    let shapes_b_dataset = crate::text_ingest::parse_turtle_to_dataset(&format!(
        "{PREFIXES}\nmeta:ThingShape a sh:NodeShape ; sh:targetClass meta:Thing ; sh:closed true ."
    ), None)
    .expect("shape graph B");
    let shapes_a = from_dataset(&shapes_a_dataset).expect("parse shape graph A");
    let shapes_b = from_dataset(&shapes_b_dataset).expect("parse shape graph B");

    let ontology_a = crate::text_ingest::parse_turtle_to_dataset(
        r"
            @prefix owl: <http://www.w3.org/2002/07/owl#> .
            @prefix meta: <https://example.org/meta/> .
            meta:p a owl:DatatypeProperty .
        ",
        None,
    )
    .expect("ontology A");
    let ontology_a_shuffled = crate::text_ingest::parse_turtle_to_dataset(
        r"
            @prefix meta: <https://example.org/meta/> .
            @prefix owl: <http://www.w3.org/2002/07/owl#> .
            meta:p a owl:DatatypeProperty .
        ",
        None,
    )
    .expect("shuffled ontology A");
    let ontology_b = crate::text_ingest::parse_turtle_to_dataset(
        r"
            @prefix owl: <http://www.w3.org/2002/07/owl#> .
            @prefix meta: <https://example.org/meta/> .
            meta:q a owl:DatatypeProperty .
        ",
        None,
    )
    .expect("ontology B");

    let shaped = SchemaCompileRequest::new(
        &shapes_a,
        &fixture_ns(),
        ontology_a.as_ref(),
        SchemaSurfaceMode::ShapedOnly,
    )
    .compilation_key(&mut purrdf_core::CanonicalizationControl::new(
        purrdf_core::CANON_CORPUS_POLICY,
        None,
    ))
    .expect("shaped key");
    let shuffled = SchemaCompileRequest::new(
        &shapes_a,
        &fixture_ns(),
        ontology_a_shuffled.as_ref(),
        SchemaSurfaceMode::ShapedOnly,
    )
    .compilation_key(&mut purrdf_core::CanonicalizationControl::new(
        purrdf_core::CANON_CORPUS_POLICY,
        None,
    ))
    .expect("shuffled key");
    assert_eq!(shaped, shuffled, "RDF load order is not key material");
    assert_eq!(shaped.as_str().len(), 64);
    assert!(shaped.as_str().bytes().all(|byte| byte.is_ascii_hexdigit()));

    let complete = SchemaCompileRequest::new(
        &shapes_a,
        &fixture_ns(),
        ontology_a.as_ref(),
        SchemaSurfaceMode::OntologyComplete,
    )
    .compilation_key(&mut purrdf_core::CanonicalizationControl::new(
        purrdf_core::CANON_CORPUS_POLICY,
        None,
    ))
    .expect("complete key");
    assert_ne!(shaped, complete, "surface mode is key material");

    let changed_ontology = SchemaCompileRequest::new(
        &shapes_a,
        &fixture_ns(),
        ontology_b.as_ref(),
        SchemaSurfaceMode::ShapedOnly,
    )
    .compilation_key(&mut purrdf_core::CanonicalizationControl::new(
        purrdf_core::CANON_CORPUS_POLICY,
        None,
    ))
    .expect("changed ontology key");
    assert_ne!(
        shaped, changed_ontology,
        "ontology identity is key material"
    );

    let changed_shapes = SchemaCompileRequest::new(
        &shapes_b,
        &fixture_ns(),
        ontology_a.as_ref(),
        SchemaSurfaceMode::ShapedOnly,
    )
    .compilation_key(&mut purrdf_core::CanonicalizationControl::new(
        purrdf_core::CANON_CORPUS_POLICY,
        None,
    ))
    .expect("changed shapes key");
    assert_ne!(shaped, changed_shapes, "shapes identity is key material");

    let alternate_ns = Namespaces::new(
        "meta",
        &[
            ("meta".to_owned(), "https://example.org/meta/".to_owned()),
            ("extra".to_owned(), "https://example.org/extra/".to_owned()),
        ],
    )
    .expect("alternate namespaces");
    let changed_namespaces = SchemaCompileRequest::new(
        &shapes_a,
        &alternate_ns,
        ontology_a.as_ref(),
        SchemaSurfaceMode::ShapedOnly,
    )
    .compilation_key(&mut purrdf_core::CanonicalizationControl::new(
        purrdf_core::CANON_CORPUS_POLICY,
        None,
    ))
    .expect("changed namespace key");
    assert_ne!(
        shaped, changed_namespaces,
        "namespace config is key material"
    );

    let vocab = ValueVocab::new("https://example.org/meta/ValueVocabulary");
    let projection = ValueVocabProjection {
        vocab: &vocab,
        ontology: ontology_a.as_ref(),
    };
    let with_vocab = SchemaCompileRequest::from_value_vocab_projection(
        &shapes_a,
        &fixture_ns(),
        &projection,
        SchemaSurfaceMode::ShapedOnly,
    )
    .compilation_key(&mut purrdf_core::CanonicalizationControl::new(
        purrdf_core::CANON_CORPUS_POLICY,
        None,
    ))
    .expect("value-vocabulary key");
    assert_ne!(
        shaped, with_vocab,
        "value-vocabulary marker is key material"
    );
}

#[test]
fn coverage_report_json_canonicalizes_public_collection_order() {
    let provenance = SchemaCoverageProvenance {
        subject: "https://example.org/meta/p".to_owned(),
        predicate: rdfs::RANGE.to_owned(),
        object: "<http://www.w3.org/2001/XMLSchema#string>".to_owned(),
    };
    let property = |iri: &str| SchemaPropertyCoverage {
        property_iri: iri.to_owned(),
        declarations: vec!["rdfs:range".to_owned(), "owl:DatatypeProperty".to_owned()],
        outcomes: vec![SchemaCoverageStatus::IncludedUnshaped],
        classes: vec![SchemaClassPropertyCoverage {
            class_iri: "https://example.org/meta/Thing".to_owned(),
            synthesized_open_class: false,
            status: SchemaCoverageStatus::IncludedUnshaped,
            precision: SchemaCoveragePrecision::Exact,
            provenance: vec![provenance.clone()],
        }],
    };
    let forward = SchemaCoverageReport {
        mode: SchemaSurfaceMode::OntologyComplete,
        properties: vec![
            property("https://example.org/meta/a"),
            property("https://example.org/meta/z"),
        ],
    };
    let reverse = SchemaCoverageReport {
        mode: SchemaSurfaceMode::OntologyComplete,
        properties: vec![
            property("https://example.org/meta/z"),
            property("https://example.org/meta/a"),
        ],
    };
    assert_eq!(forward.to_json(), reverse.to_json());
    assert!(forward.to_json().ends_with('\n'));
}

#[test]
fn ontology_complete_compilation_emits_optional_open_carriers() {
    let compilation = compile_ontology(
        r"
            meta:PersonShape a sh:NodeShape ; sh:targetClass meta:Person ;
                sh:property [ sh:path meta:name ; sh:minCount 1 ; sh:datatype xsd:string ] .
        ",
        r"
            meta:Person a owl:Class .
            meta:EmailMessage a owl:Class .
            meta:resentDate a owl:DatatypeProperty ;
                rdfs:domain meta:EmailMessage ; rdfs:range xsd:dateTime .
            meta:resentMessageId a owl:DatatypeProperty ;
                rdfs:domain meta:EmailMessage ; rdfs:range rdfs:Literal .
            meta:messageCode a owl:DatatypeProperty, owl:FunctionalProperty ;
                rdfs:domain meta:EmailMessage ; rdfs:range xsd:string .
            meta:latestMessage a owl:ObjectProperty ;
                rdfs:domain meta:Person ; rdfs:range meta:EmailMessage .
        ",
        SchemaSurfaceMode::OntologyComplete,
    );
    let schema = schema_of(&compilation.compiled);
    let email = def(&schema, "EmailMessage");
    assert!(
        email.is_object(),
        "unshaped ontology class gets a carrier $def"
    );
    assert!(
        email.get("additionalProperties").is_none(),
        "carrier remains open"
    );
    assert!(
        email.get("required").is_none(),
        "ontology properties stay optional"
    );
    for property in [
        "meta:resentDate",
        "meta:resentMessageId",
        "meta:messageCode",
    ] {
        assert!(
            email["properties"][property].is_object(),
            "{property} must be present on the synthesized carrier"
        );
    }
    assert!(
        email["properties"]["meta:resentDate"]["anyOf"]
            .as_array()
            .is_some_and(|forms| forms.iter().any(|form| form["type"] == "array")),
        "non-functional property accepts multiple values"
    );
    assert_eq!(
        email["properties"]["meta:messageCode"]["$comment"],
        "Optional OWL/RDFS-derived property; owl:FunctionalProperty is represented as a scalar approximation."
    );
    // The class range's carrier, widened by a well-typed literal (OWL 2
    // RDF-Based Semantics): anyOf [carrier, literal].
    let latest_message = &def(&schema, "Person")["properties"]["meta:latestMessage"]["anyOf"][0]["anyOf"]
        [0]["anyOf"];
    assert!(
        latest_message
            .as_array()
            .is_some_and(|forms| forms.iter().any(|form| {
                form["$ref"] == "#/$defs/EmailMessage" && form["properties"]["@value"] == false
            })),
        "ontology class range retains the direct class definition reference"
    );

    let openapi: Value =
        purrdf_lex::json::read(&compilation.compiled.openapi_json).expect("OpenAPI is JSON");
    assert_surface_equivalence(&schema["$defs"], &openapi["components"]["schemas"]);
    assert_local_reference_closure(&openapi);
    assert!(validates(
        &compilation.compiled.schema_json,
        &json!({
            "@type": "meta:EmailMessage",
            "meta:resentDate": [{ "@value": "2026-07-17T00:00:00Z", "@type": "xsd:dateTime" }],
            "meta:resentMessageId": "message-1",
            "meta:messageCode": "code-1"
        })
    ));
    // An xsd:dateTime literal projects as its typed object; a bare string is
    // an xsd:string literal, outside the range.
    assert!(!validates(
        &compilation.compiled.schema_json,
        &json!({
            "@type": "meta:EmailMessage",
            "meta:resentDate": ["2026-07-17T00:00:00Z"]
        })
    ));
}

#[test]
fn ontology_request_shaped_only_is_legacy_byte_exact() {
    let shapes_dataset = crate::text_ingest::parse_turtle_to_dataset(
        &format!(
            "{PREFIXES}meta:PersonShape a sh:NodeShape ; sh:targetClass meta:Person ; \
         sh:property [ sh:path meta:name ; sh:datatype xsd:string ] ."
        ),
        None,
    )
    .expect("shapes Turtle");
    let shapes = from_dataset(&shapes_dataset).expect("shapes graph");
    let ontology = crate::text_ingest::parse_turtle_to_dataset(
        &format!(
            "{PREFIXES}@prefix owl: <http://www.w3.org/2002/07/owl#> . \
         meta:extra a owl:DatatypeProperty ."
        ),
        None,
    )
    .expect("ontology Turtle");
    let legacy = compile(&shapes, &fixture_ns()).expect("schema compilation");
    let requested = compile_schema(
        &SchemaCompileRequest::new(
            &shapes,
            &fixture_ns(),
            ontology.as_ref(),
            SchemaSurfaceMode::ShapedOnly,
        ),
        &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
    )
    .expect("shaped-only request");
    assert_eq!(legacy.schema_json, requested.compiled.schema_json);
    assert_eq!(legacy.openapi_json, requested.compiled.openapi_json);
    assert_eq!(
        legacy.losses.render_json(),
        requested.compiled.losses.render_json()
    );
}

#[test]
fn ontology_surface_preserves_direct_shacl_and_closed_shape_authority() {
    let compilation = compile_ontology(
        r"
            meta:PersonShape a sh:NodeShape ; sh:targetClass meta:Person ;
                sh:closed true ; sh:ignoredProperties ( meta:allowed ) ;
                sh:property [ sh:path meta:name ; sh:minCount 1 ; sh:datatype xsd:string ] .
        ",
        r"
            meta:Person a owl:Class .
            meta:name a owl:DatatypeProperty ; rdfs:domain meta:Person ; rdfs:range rdfs:Literal .
            meta:blocked a owl:DatatypeProperty ; rdfs:domain meta:Person .
            meta:allowed a owl:DatatypeProperty ; rdfs:domain meta:Person .
        ",
        SchemaSurfaceMode::OntologyComplete,
    );
    let schema = schema_of(&compilation.compiled);
    let person = def(&schema, "Person");
    assert_eq!(person["additionalProperties"], false);
    assert!(person["properties"]["meta:blocked"].is_null());
    assert_eq!(person["properties"]["meta:allowed"], true);
    assert!(
        person["required"]
            .as_array()
            .is_some_and(|required| required.contains(&json!("meta:name"))),
        "direct SHACL minCount remains authoritative"
    );
}

#[test]
fn ontology_range_union_and_conjunction_remain_load_bearing() {
    let compilation = compile_ontology(
        "",
        r"
            meta:A a owl:Class .
            meta:B a owl:Class .
            meta:Holder a owl:Class .
            meta:choice a owl:ObjectProperty ; rdfs:domain meta:Holder ;
                rdfs:range [ owl:unionOf ( meta:A meta:B ) ] .
            meta:both a owl:ObjectProperty ; rdfs:domain meta:Holder ;
                rdfs:range meta:A, meta:B .
        ",
        SchemaSurfaceMode::OntologyComplete,
    );
    let schema = schema_of(&compilation.compiled);
    let holder = def(&schema, "Holder");
    let choice = &holder["properties"]["meta:choice"]["anyOf"][0];
    assert_eq!(choice["anyOf"].as_array().map(Vec::len), Some(2));
    let both = &holder["properties"]["meta:both"]["anyOf"][0];
    assert_eq!(both["allOf"].as_array().map(Vec::len), Some(2));
}

#[test]
fn ontology_class_range_accepts_identifier_only_or_full_class_values() {
    let compilation = compile_ontology(
        r"
            meta:HolderShape a sh:NodeShape ; sh:targetClass meta:Holder .
            meta:RequiredShape a sh:NodeShape ; sh:targetClass meta:Required ;
                sh:property [ sh:path meta:name ; sh:minCount 1 ; sh:datatype xsd:string ] .
        ",
        r"
            meta:Holder a owl:Class .
            meta:Required a owl:Class .
            meta:target a owl:ObjectProperty, owl:FunctionalProperty ;
                rdfs:domain meta:Holder ; rdfs:range meta:Required .
        ",
        SchemaSurfaceMode::OntologyComplete,
    );
    let schema = schema_of(&compilation.compiled);
    let target = &def(&schema, "Holder")["properties"]["meta:target"];
    // anyOf [the class carrier, a well-typed literal (OWL 2 RDF-Based
    // Semantics)].
    let alternatives = target["anyOf"][0]["anyOf"]
        .as_array()
        .expect("node or class value");
    assert!(
        alternatives
            .iter()
            .any(|form| form["$ref"] == "#/$defs/Required"),
        "the full class definition remains directly referenced"
    );
    assert!(
        alternatives
            .iter()
            .any(|form| form["properties"]["@id"].is_object()),
        "the normal identifier-only node carrier remains available"
    );
    assert!(validates(
        &compilation.compiled.schema_json,
        &json!({
            "@type": "meta:Holder",
            "meta:target": { "@id": "https://example.org/meta/required-1" }
        })
    ));
    assert!(validates(
        &compilation.compiled.schema_json,
        &json!({
            "@type": "meta:Holder",
            "meta:target": { "meta:name": "complete value" }
        })
    ));
    // A literal object is no inline instance; a well-typed literal is a
    // value, an ill-typed one is not.
    assert!(validates(
        &compilation.compiled.schema_json,
        &json!({ "@type": "meta:Holder", "meta:target": 5 })
    ));
    assert!(!validates(
        &compilation.compiled.schema_json,
        &json!({
            "@type": "meta:Holder",
            "meta:target": { "@value": "abc", "@type": "xsd:integer" }
        })
    ));
}

#[test]
fn generic_properties_preserve_declared_custom_datatype_ranges() {
    let compilation = compile_ontology(
        "",
        r"
            meta:Holder a owl:Class .
            meta:Related a owl:Class .
            meta:Code a rdfs:Datatype .
            meta:Token a owl:DataRange .
            meta:code a rdf:Property ;
                rdfs:domain meta:Holder ; rdfs:range meta:Code .
            meta:token a rdf:Property ;
                rdfs:domain meta:Holder ; rdfs:range meta:Token .
            meta:mixed a rdf:Property ;
                rdfs:domain meta:Holder ;
                rdfs:range [ owl:unionOf ( meta:Code meta:Related ) ] .
        ",
        SchemaSurfaceMode::OntologyComplete,
    );
    let schema = schema_of(&compilation.compiled);
    let holder = def(&schema, "Holder");
    for property in ["meta:code", "meta:token"] {
        assert!(
            holder["properties"][property]
                .to_string()
                .contains("string"),
            "{property} retains its declared literal carrier"
        );
    }
    // A literal of a custom datatype projects as the typed object naming it.
    assert!(validates(
        &compilation.compiled.schema_json,
        &json!({
            "@type": "meta:Holder",
            "meta:code": { "@value": "C-1", "@type": "meta:Code" },
            "meta:token": { "@value": "T-1", "@type": "meta:Token" },
            "meta:mixed": { "@value": "literal branch", "@type": "meta:Code" }
        })
    ));
    // A bare string is an xsd:string literal, not one of them.
    assert!(!validates(
        &compilation.compiled.schema_json,
        &json!({ "@type": "meta:Holder", "meta:code": "C-1" })
    ));
    assert!(validates(
        &compilation.compiled.schema_json,
        &json!({
            "@type": "meta:Holder",
            "meta:mixed": { "@id": "https://example.org/meta/related-1" }
        })
    ));
}

#[test]
fn ontology_class_named_after_reserved_key_is_disambiguated() {
    // A caller (ontology) class named after a purrdf-RESERVED JSON-Schema `$def`
    // key ("Node") is a legitimate class, not a build failure: it is keyed by its
    // CURIE ("meta:Node") so the reserved definition survives. (Before the
    // reserved-key disambiguation this returned a DefinitionCollision typed error.)
    let shapes_dataset =
        crate::text_ingest::parse_turtle_to_dataset(PREFIXES, None).expect("empty shapes Turtle");
    let shapes = from_dataset(&shapes_dataset).expect("empty shapes graph");
    let ontology = crate::text_ingest::parse_turtle_to_dataset(
        &format!(
            "{PREFIXES}@prefix owl: <http://www.w3.org/2002/07/owl#> . \
         meta:Node a owl:Class ."
        ),
        None,
    )
    .expect("ontology Turtle");
    let compilation = compile_schema(
        &SchemaCompileRequest::new(
            &shapes,
            &fixture_ns(),
            ontology.as_ref(),
            SchemaSurfaceMode::OntologyComplete,
        ),
        &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
    )
    .expect("a class named after a reserved key is disambiguated, not a collision");
    let schema = schema_of(&compilation.compiled);
    assert!(
        def(&schema, "meta:Node").is_object(),
        "the ontology class meta:Node must be keyed by its CURIE, disambiguated from the reserved key"
    );
    assert!(
        def(&schema, "Node").is_object(),
        "the purrdf-reserved Node $def must remain intact (not clobbered)"
    );
}

#[test]
fn non_purrdf_primary_namespace_compiles() {
    // The downstream (gmeow) call pattern: a completely different primary
    // namespace, declared by the caller — nothing namespace-specific remains
    // in the emitter's keying, discrimination, or `$id`.
    let ttl = r"
        @prefix sh:    <http://www.w3.org/ns/shacl#> .
        @prefix xsd:   <http://www.w3.org/2001/XMLSchema#> .
        @prefix gmeow: <https://blackcatinformatics.ca/gmeow/> .
        gmeow:CatShape a sh:NodeShape ;
            sh:targetClass gmeow:Cat ;
            sh:property [ sh:path gmeow:name ; sh:minCount 1 ; sh:maxCount 1 ; sh:datatype xsd:string ] .
    ";
    let dataset = crate::text_ingest::parse_turtle_to_dataset(ttl, None).expect("Turtle parse");
    let shapes = from_dataset(&dataset).expect("shape parse");
    let ns = Namespaces::new(
        "gmeow",
        &[(
            "gmeow".to_owned(),
            "https://blackcatinformatics.ca/gmeow/".to_owned(),
        )],
    )
    .expect("gmeow namespaces");
    let schema = schema_of(&compile(&shapes, &ns).expect("schema compilation"));

    // Primary-namespace class keys its $def by bare local name.
    assert!(
        def(&schema, "Cat").is_object(),
        "gmeow class keyed by local name"
    );
    // The $id derives from the primary namespace.
    assert_eq!(
        schema["$id"],
        json!("https://blackcatinformatics.ca/gmeow/schema/instance.schema.json")
    );
    // The Node discriminator fires on the gmeow-prefixed @type const.
    let conds = def(&schema, "Node")["allOf"]
        .as_array()
        .expect("Node allOf");
    assert!(
        conds.iter().any(|c| {
            c["then"]["$ref"] == "#/$defs/Cat"
                && c["if"]["properties"]["@type"]["anyOf"][0]["const"] == "gmeow:Cat"
        }),
        "Node must discriminate gmeow:Cat"
    );
    // The property key compacts through the declared prefix.
    assert!(def(&schema, "Cat")["properties"]["gmeow:name"].is_object());
}

#[test]
fn external_object_class_projects_to_node_ref_not_string() {
    // Soundness: a value constrained by `sh:class` to an EXTERNAL (non-primary)
    // class is always an RDF node reference (`@id`), never a string literal.
    // The old projection emitted `{"type":"string"}`, which REJECTS valid
    // `{"@id":..}` instance data. It must project to a permissive node ref
    // (no dangling `$ref`, since external classes have no `$def`) while a
    // genuine `xsd:string` datatype value keeps its string projection.
    let schema = schema_of(&compile_ttl(
        r"
        @prefix math: <https://blackcatinformatics.ca/math/> .
        meta:BasisShape a sh:NodeShape ;
            sh:targetClass meta:BasisHolder ;
            sh:property [ sh:path meta:basis ; sh:maxCount 1 ; sh:class math:Basis ] ;
            sh:property [ sh:path meta:label ; sh:maxCount 1 ; sh:datatype xsd:string ] .
    ",
    ));
    let basis = node_ref_alternative(&def(&schema, "BasisHolder")["properties"]["meta:basis"]);
    // NOT the unsound string projection.
    assert_ne!(
        basis["type"],
        json!("string"),
        "external object class must NOT project to a string: {basis}"
    );
    // A permissive node reference: an object requiring `@id`.
    assert_eq!(
        basis["type"],
        json!("object"),
        "external object class projects to a node-ref object: {basis}"
    );
    assert!(
        basis["properties"]["@id"].is_object(),
        "node ref carries an @id property: {basis}"
    );
    assert!(
        basis["required"]
            .as_array()
            .is_some_and(|r| r.iter().any(|v| v == "@id")),
        "node ref requires @id: {basis}"
    );
    // The external-class provenance comment is preserved.
    assert!(
        basis["$comment"]
            .as_str()
            .is_some_and(|s| s.contains("external class")),
        "external-class comment preserved: {basis}"
    );
    // No dangling $ref to a nonexistent external $def.
    assert!(
        basis["$ref"].is_null(),
        "external class must NOT emit a dangling $ref: {basis}"
    );

    // Production surface: the value schema ACCEPTS an @id object and REJECTS a
    // bare string, verified with a trusted draft-2020-12 validator.
    let basis_json = crate::json_model::write_compact(basis);
    assert!(
        validates(
            &basis_json,
            &json!({ "@id": "https://blackcatinformatics.ca/x" })
        ),
        "external object class must accept an @id node reference"
    );
    assert!(
        !validates(&basis_json, &json!("https://blackcatinformatics.ca/x")),
        "external object class must reject a bare string literal"
    );

    // Guard against over-correction: a genuine xsd:string datatype value still
    // projects to a string (a bare-scalar string alternative), and the value
    // schema still accepts a plain string literal.
    let label = &def(&schema, "BasisHolder")["properties"]["meta:label"];
    assert_eq!(
        label,
        &json!({ "type": "string" }),
        "datatype xsd:string projects to exactly the bare string its literals project as"
    );
    let label_json = crate::json_model::write_compact(label);
    assert!(
        validates(&label_json, &json!("hello")),
        "datatype xsd:string must still accept a bare string literal"
    );
}

#[test]
fn test_required_from_min_count_and_array_vs_single() {
    let c = compile_ttl(
        r"
        meta:PersonShape a sh:NodeShape ;
            sh:targetClass meta:Person ;
            sh:property [ sh:path meta:name ; sh:minCount 1 ; sh:maxCount 1 ; sh:datatype xsd:string ] ;
            sh:property [ sh:path meta:nickname ; sh:datatype xsd:string ] .
        ",
    );
    let schema = schema_of(&c);
    let person = def(&schema, "Person");
    // required contains meta:name (minCount 1)
    let required = person["required"].as_array().expect("required array");
    assert!(required.iter().any(|v| v == "meta:name"));
    // name (maxCount 1) is a single value, NOT an array
    let name = &person["properties"]["meta:name"];
    assert_ne!(name["type"], json!("array"), "maxCount 1 → single value");
    // nickname (no maxCount, minCount<=1) accepts BOTH the bare single form
    // AND the array form: the projector emits a bare scalar for a single
    // value and an array only for multiple values, so the schema must accept
    // either or it would reject SHACL-conformant single-value data.
    let nickname = &person["properties"]["meta:nickname"];
    let alts = nickname["anyOf"]
        .as_array()
        .expect("no-maxCount property is an anyOf of single|array");
    assert_eq!(alts.len(), 2, "anyOf of single + array forms");
    assert!(
        alts.iter().any(|a| a["type"] == json!("array")),
        "one alternative is the array form: {alts:?}"
    );
    assert!(
        alts.iter().any(|a| a["type"] != json!("array")),
        "one alternative is the bare single form: {alts:?}"
    );
}

#[test]
fn test_datatype_type_and_format() {
    let c = compile_ttl(
        r"
        meta:EventShape a sh:NodeShape ;
            sh:targetClass meta:Event ;
            sh:property [ sh:path meta:at ; sh:maxCount 1 ; sh:datatype xsd:dateTime ] ;
            sh:property [ sh:path meta:count ; sh:maxCount 1 ; sh:datatype xsd:integer ] .
        ",
    );
    let schema = schema_of(&c);
    let event = def(&schema, "Event");
    // An xsd:dateTime literal projects as the typed object, never a bare
    // string (which is an xsd:string literal): `@type` is the datatype and
    // `@value` carries the format.
    let at = &event["properties"]["meta:at"];
    assert_eq!(
        at,
        &json!({
            "type": "object",
            "properties": {
                "@value": { "type": "string", "format": "date-time" },
                "@type": { "const": "xsd:dateTime" }
            },
            "required": ["@value", "@type"]
        })
    );
    assert!(validates(
        &crate::json_model::write_compact(at),
        &json!({ "@value": "2026-01-01T00:00:00Z", "@type": "xsd:dateTime" })
    ));
    assert!(!validates(
        &crate::json_model::write_compact(at),
        &json!("2026-01-01T00:00:00Z")
    ));
    // integer → the bare JSON integer, or the typed object of xsd:integer.
    let count = &event["properties"]["meta:count"];
    let count_alts = count["anyOf"].as_array().expect("anyOf");
    assert!(count_alts.iter().any(|alt| alt["type"] == json!("integer")));
    assert!(
        count_alts
            .iter()
            .any(|alt| alt["properties"]["@type"]["const"] == json!("xsd:integer"))
    );
    // The projection carries a numeric literal's datatype and lexical form
    // (a bare integer is exactly a canonical xsd:integer), so the datatype
    // is judged exactly and nothing is recorded.
    assert!(c.losses.is_empty(), "{}", c.losses.render_json());
    let count_json = crate::json_model::write_compact(count);
    for (value, valid) in [
        (json!(42), true),
        (json!({ "@value": "+42", "@type": "xsd:integer" }), true),
        (json!({ "@value": " 007 ", "@type": "xsd:integer" }), true),
        (json!({ "@value": "4.2", "@type": "xsd:integer" }), false),
        (json!({ "@value": "42", "@type": "xsd:int" }), false),
        (json!({ "@value": "42", "@type": "xsd:decimal" }), false),
    ] {
        assert_eq!(validates(&count_json, &value), valid, "{value}");
    }
}

#[test]
fn test_enum_from_sh_in() {
    let c = compile_ttl(
        r#"
        meta:ColorShape a sh:NodeShape ;
            sh:targetClass meta:Color ;
            sh:property [ sh:path meta:value ; sh:maxCount 1 ; sh:in ( "red" "green" "blue" ) ] .
        "#,
    );
    let schema = schema_of(&c);
    let value = &def(&schema, "Color")["properties"]["meta:value"];
    let en = value["enum"].as_array().expect("enum array");
    // sorted: blue, green, red
    assert_eq!(en.len(), 3);
    assert!(en.iter().any(|v| v == "red"));
    // Determinism: sorted ascending.
    let strs: Vec<&str> = en.iter().filter_map(|v| v.as_str()).collect();
    let mut sorted = strs.clone();
    sorted.sort_unstable();
    assert_eq!(strs, sorted, "enum must be sorted");
}

#[test]
fn sh_in_over_iris_uses_id_object_members() {
    // Regression: a `sh:in` list of IRIs must project members as `{"@id":iri}`
    // objects (the projector's encoding), NOT bare CURIE strings — otherwise a
    // projected instance value `{"@id":..}` fails the enum it should satisfy.
    let schema = schema_of(&compile_ttl(
        r"
        meta:StateShape a sh:NodeShape ;
            sh:targetClass meta:State ;
            sh:property [ sh:path meta:kind ; sh:maxCount 1 ;
                          sh:in ( meta:open meta:closed ) ] .
    ",
    ));
    assert_eq!(
        def(&schema, "State")["properties"]["meta:kind"]["enum"],
        json!([
            { "@id": "https://example.org/meta/closed" },
            { "@id": "https://example.org/meta/open" }
        ]),
        "IRI sh:in members are {{\"@id\":iri}} objects, sorted"
    );
}

#[test]
fn sh_in_over_iris_round_trips_through_projection() {
    // The production-surface proof: an instance projected via the instance
    // projector VALIDATES against the `sh:in`-derived schema. Before the fix
    // the bare-string enum rejected the projected `{"@id":..}` value.
    let ttl = format!(
        "{PREFIXES}\
         meta:StateShape a sh:NodeShape ;\n\
             sh:targetClass meta:State ;\n\
             sh:property [ sh:path meta:kind ; sh:maxCount 1 ;\n\
                           sh:in ( meta:open meta:closed ) ] .\n\
         meta:s1 a meta:State ; meta:kind meta:open ."
    );
    let dataset = crate::text_ingest::parse_turtle_to_dataset(&ttl, None).expect("parse");
    let shapes = from_dataset(&dataset).expect("shapes");
    let compiled = compile(&shapes, &fixture_ns()).expect("schema compilation");
    let node = crate::instance::project_subject(&dataset, &fixture_ns(), &meta_term("s1"));
    assert!(
        validates(&compiled.schema_json, &node),
        "a projected instance must validate against its own sh:in enum; projected = {node}"
    );
}

/// A pattern whose translation exceeds the byte limit is recorded with the
/// limit as a typed count, and an unsupported construct as its identifier:
/// no rendered error text is stored.
#[test]
fn a_pattern_without_a_translation_records_typed_facts_not_error_text() {
    let oversized = r"\\p{L}".repeat(1000);
    let c = compile_ttl(&format!(
        r#"
        meta:CodeShape a sh:NodeShape ;
            sh:targetClass meta:Code ;
            sh:property [ sh:path meta:code ; sh:maxCount 1 ; sh:pattern "{oversized}" ] .
        "#
    ));
    let entry = c
        .losses
        .entries()
        .iter()
        .find(|entry| entry.code == "sh:pattern")
        .expect("the untranslatable pattern is a recorded loss");
    assert_eq!(
        entry.detail,
        [
            purrdf_core::LossDetail::identifier("pattern", oversized.replace("\\\\", "\\")),
            purrdf_core::LossDetail::count(
                "translated-byte-limit",
                purrdf_core::xsd_regex::MAX_TRANSLATED_BYTES as u64
            ),
            purrdf_core::LossDetail::identifier("property", "meta:code"),
        ]
    );
    // The neighbouring valid pattern records no such loss.
    let valid = compile_ttl(
        r#"
        meta:CodeShape a sh:NodeShape ;
            sh:targetClass meta:Code ;
            sh:property [ sh:path meta:code ; sh:maxCount 1 ; sh:pattern "^[A-Z]+$" ] .
        "#,
    );
    assert!(
        valid
            .losses
            .entries()
            .iter()
            .flat_map(|e| &e.detail)
            .all(|d| d.name != "translated-byte-limit"),
        "{:?}",
        valid.losses
    );
    assert_eq!(
        pattern_error_fact(&purrdf_core::xsd_regex::Ecma262Error::Unsupported(
            "byte character classes"
        ))
        .detail(),
        purrdf_core::LossDetail::identifier("unsupported-construct", "byte character classes")
    );
}

#[test]
fn test_pattern() {
    let c = compile_ttl(
        r#"
        meta:CodeShape a sh:NodeShape ;
            sh:targetClass meta:Code ;
            sh:property [ sh:path meta:code ; sh:maxCount 1 ; sh:pattern "^[A-Z]+$" ] .
        "#,
    );
    let schema = schema_of(&c);
    let code = &def(&schema, "Code")["properties"]["meta:code"];
    assert_eq!(code["pattern"], json!("^(?:[A-Z])+$"));
}

#[test]
fn test_closed_additional_properties_false() {
    let c = compile_ttl(
        r"
        meta:ClosedShape a sh:NodeShape ;
            sh:targetClass meta:Sealed ;
            sh:closed true ;
            sh:ignoredProperties ( rdf:type ) ;
            sh:property [ sh:path meta:only ; sh:maxCount 1 ; sh:datatype xsd:string ] .
        ",
    );
    let schema = schema_of(&c);
    let sealed = def(&schema, "Sealed");
    assert_eq!(sealed["additionalProperties"], json!(false));
    // The single declared property key is present.
    assert!(sealed["properties"]["meta:only"].is_object());
    // `rdf:type` is projected as `@type`, never as a key of its own.
    assert!(sealed["properties"].get("rdf:type").is_none());
}

#[test]
fn test_not_class_accepts_own_instance() {
    // The reported reproduction: PersonShape carries
    // `sh:not [ sh:class meta:Organization ]`. A node typed only meta:Person
    // MUST be accepted by $defs/Person; a node ALSO typed meta:Organization
    // MUST be rejected (the constraint is preserved, not silently dropped).
    let c = compile_ttl(
        r"
        meta:PersonShape a sh:NodeShape ;
            sh:targetClass meta:Person ;
            sh:not [ sh:class meta:Organization ] .
        meta:OrganizationShape a sh:NodeShape ;
            sh:targetClass meta:Organization .
        ",
    );
    // Structure: Person's def carries an `allOf` negation of the
    // Organization @type discriminator — not a base-negating `not`.
    let schema = schema_of(&c);
    let person = def(&schema, "Person");
    let all_of = person["allOf"].as_array().expect("Person has an allOf");
    assert!(
        all_of
            .iter()
            .any(|e| e["not"]["properties"]["@type"]["anyOf"][0]["const"]
                == json!("meta:Organization")),
        "expected an allOf `not` over the meta:Organization @type discriminator, got {all_of:?}"
    );

    // Behaviour, on the production surface (validate against schema_json):
    assert!(
        validates(&c.schema_json, &json!({ "@type": "meta:Person" })),
        "a node typed only meta:Person must be ACCEPTED"
    );
    assert!(
        !validates(
            &c.schema_json,
            &json!({ "@type": ["meta:Person", "meta:Organization"] })
        ),
        "a node also typed meta:Organization must be REJECTED"
    );
}

#[test]
fn test_not_class_multi_disjoint() {
    // The owl:AllDisjointClasses projection: one shape carries SEVERAL
    // `sh:not [ sh:class … ]`. Each must become its own independent `allOf`
    // negation (no clobber), and an instance of the shape's own class is
    // accepted while an instance also carrying either disjoint class is
    // rejected.
    let c = compile_ttl(
        r"
        meta:PersonShape a sh:NodeShape ;
            sh:targetClass meta:Person ;
            sh:not [ sh:class meta:Organization ] ;
            sh:not [ sh:class meta:Event ] .
        meta:OrganizationShape a sh:NodeShape ;
            sh:targetClass meta:Organization .
        meta:EventShape a sh:NodeShape ;
            sh:targetClass meta:Event .
        ",
    );
    let schema = schema_of(&c);
    let person = def(&schema, "Person");
    let negated: Vec<Value> = person["allOf"]
        .as_array()
        .expect("Person has an allOf")
        .iter()
        .filter(|e| e.get("not").is_some())
        .map(|e| e["not"]["properties"]["@type"]["anyOf"][0]["const"].clone())
        .collect();
    assert!(
        negated.contains(&json!("meta:Organization")) && negated.contains(&json!("meta:Event")),
        "both disjoint classes must be negated independently, got {negated:?}"
    );

    assert!(
        validates(&c.schema_json, &json!({ "@type": "meta:Person" })),
        "a plain meta:Person must be ACCEPTED"
    );
    assert!(
        !validates(
            &c.schema_json,
            &json!({ "@type": ["meta:Person", "meta:Event"] })
        ),
        "a meta:Person also typed meta:Event must be REJECTED"
    );
}

#[test]
fn test_not_multi_conjunct_inner() {
    // A SINGLE `sh:not` whose inner is a multi-conjunct shape
    // (`sh:class meta:X ; sh:class meta:Y`). The inner is `X ∧ Y`, so
    // `sh:not` conforms iff a node fails AT LEAST ONE conjunct
    // (`¬(X ∧ Y)`), NOT `¬X ∧ ¬Y`. A node typed only meta:X must be
    // ACCEPTED (it fails the Y conjunct); a node typed both must be
    // REJECTED.
    let c = compile_ttl(
        r"
        meta:PersonShape a sh:NodeShape ;
            sh:targetClass meta:Person ;
            sh:not [ sh:class meta:X ; sh:class meta:Y ] .
        meta:XShape a sh:NodeShape ;
            sh:targetClass meta:X .
        meta:YShape a sh:NodeShape ;
            sh:targetClass meta:Y .
        ",
    );
    let schema = schema_of(&c);
    let person = def(&schema, "Person");
    let all_of = person["allOf"].as_array().expect("Person has an allOf");
    // Exactly ONE `{"not": {"allOf": […]}}` entry for this inner — the
    // conjunction is negated as a whole, NOT split into two independent
    // `{"not": …}` entries.
    let whole_conjunction_nots = all_of
        .iter()
        .filter(|e| e.get("not").and_then(|n| n.get("allOf")).is_some())
        .count();
    assert_eq!(
        whole_conjunction_nots, 1,
        "expected exactly one `not` over the inner's `allOf`, got {all_of:?}"
    );
    // No independent per-conjunct `{"not": {"properties": {"@type": …}}}`
    // entries were emitted for this inner.
    let independent_type_nots = all_of
        .iter()
        .filter(|e| e["not"]["properties"]["@type"].is_object())
        .count();
    assert_eq!(
        independent_type_nots, 0,
        "the multi-conjunct inner must NOT be split into per-conjunct negations, got {all_of:?}"
    );

    // Behaviour on the production surface. The `sh:not` lives in the Person
    // body, so instances must be typed meta:Person for it to apply (matching
    // the sibling `test_not_*` tests). The ADDED types drive the inner.
    assert!(
        validates(
            &c.schema_json,
            &json!({ "@type": ["meta:Person", "meta:X"] })
        ),
        "a node typed only meta:X (not meta:Y) fails the meta:Y conjunct, so \
         `not(X ∧ Y)` must ACCEPT it"
    );
    assert!(
        !validates(
            &c.schema_json,
            &json!({ "@type": ["meta:Person", "meta:X", "meta:Y"] })
        ),
        "a node typed both meta:X and meta:Y satisfies the inner, so \
         `not(X ∧ Y)` must REJECT it"
    );

    // A mixed class + property-shape inner: `X ∧ (has meta:p)`. `sh:not`
    // conforms iff a node fails at least one conjunct.
    let c2 = compile_ttl(
        r"
        meta:ThingShape a sh:NodeShape ;
            sh:targetClass meta:Thing ;
            sh:not [ sh:class meta:X ;
                     sh:property [ sh:path meta:p ; sh:minCount 1 ] ] .
        meta:XShape a sh:NodeShape ;
            sh:targetClass meta:X .
        ",
    );
    assert!(
        validates(
            &c2.schema_json,
            &json!({ "@type": ["meta:Thing", "meta:X"] })
        ),
        "typed meta:X but WITHOUT meta:p fails the property conjunct, so it \
         must be ACCEPTED"
    );
    assert!(
        !validates(
            &c2.schema_json,
            &json!({ "@type": ["meta:Thing", "meta:X"], "meta:p": "v" })
        ),
        "typed meta:X and WITH meta:p satisfies the inner, so it must be \
         REJECTED"
    );
}

#[test]
fn test_not_mixed_inner_records_loss() {
    // Rb1: an inner mixing `sh:class` with an off-allowlist node constraint
    // (`sh:nodeKind`) is NOT losslessly expressible. The whole `sh:not` must
    // become a recorded loss with no `not` emitted — the vacuous-negation bug
    // must NOT reappear via a "structural" fallback.
    let c = compile_ttl(
        r"
        meta:PersonShape a sh:NodeShape ;
            sh:targetClass meta:Person ;
            sh:not [ sh:class meta:Organization ; sh:nodeKind sh:IRI ] .
        ",
    );
    assert!(
        has_loss(
            &c.losses,
            "sh:not",
            "<https://example.org/meta/PersonShape>"
        ),
        "a mixed inner must record a sh:not loss on PersonShape, got {:?}",
        c.losses
    );
    let schema = schema_of(&c);
    let person = def(&schema, "Person");
    assert!(
        person.get("allOf").is_none() && person.get("not").is_none(),
        "no negation may be emitted for a non-expressible mixed inner, got {person:?}"
    );
    // The bug does not reappear: a plain Person still validates.
    assert!(
        validates(&c.schema_json, &json!({ "@type": "meta:Person" })),
        "a plain meta:Person must still be ACCEPTED (no vacuous rejection)"
    );
}

#[test]
fn test_not_undeclared_namespace_class_records_loss() {
    // F6: an inner `sh:class` in an UNDECLARED namespace compacts to a full
    // IRI that no instance's compacted @type can match — a silently
    // never-firing negation. It must be a recorded loss instead, never an
    // emitted (never-matching) const.
    let c = compile_ttl(
        r"
        @prefix ex: <https://example.org/> .
        meta:PersonShape a sh:NodeShape ;
            sh:targetClass meta:Person ;
            sh:not [ sh:class <http://unknown.example/Foo> ] .
        ",
    );
    assert!(
        has_loss(
            &c.losses,
            "sh:not",
            "<https://example.org/meta/PersonShape>"
        ),
        "an undeclared-namespace inner class must record a sh:not loss on PersonShape, got {:?}",
        c.losses
    );
    let schema = schema_of(&c);
    let person = def(&schema, "Person");
    assert!(
        person.get("allOf").is_none() && person.get("not").is_none(),
        "no never-matching negation may be emitted, got {person:?}"
    );
}

#[test]
fn test_not_structural_property_preserved() {
    // An expressible property-shape inner keeps a SOUND structural negation:
    // `sh:not [ sh:property [ sh:path meta:p ; sh:minCount 1 ] ]` rejects
    // nodes that HAVE meta:p and accepts nodes that lack it.
    let c = compile_ttl(
        r"
        meta:NoPShape a sh:NodeShape ;
            sh:targetClass meta:NoP ;
            sh:not [ sh:property [ sh:path meta:p ; sh:minCount 1 ] ] .
        ",
    );
    assert!(
        !has_loss(&c.losses, "sh:not", "<https://example.org/meta/NoPShape>"),
        "an expressible property-shape inner must NOT record a loss, got {:?}",
        c.losses
    );
    let schema = schema_of(&c);
    let nop = def(&schema, "NoP");
    assert!(
        nop["allOf"]
            .as_array()
            .is_some_and(|a| a.iter().any(|e| e.get("not").is_some())),
        "expected a structural `not` negation, got {nop:?}"
    );
    assert!(
        validates(&c.schema_json, &json!({ "@type": "meta:NoP" })),
        "a node WITHOUT meta:p must be ACCEPTED"
    );
    assert!(
        !validates(
            &c.schema_json,
            &json!({ "@type": "meta:NoP", "meta:p": "x" })
        ),
        "a node WITH meta:p must be REJECTED"
    );
}

#[test]
fn test_not_property_maxcount_records_loss() {
    // F1 (the vacuous-total false-reject, reintroduced via the property
    // path): a `sh:not`
    // property inner whose ONLY constraint is `sh:maxCount` is NOT faithfully
    // negatable — `compile_property` widens a bare maxCount to the permissive
    // base, so emitting a `not` would reject EVERY node of the target class (a
    // vacuous-total false-reject). It must route to a recorded loss instead.
    let c = compile_ttl(
        r"
        meta:MaxShape a sh:NodeShape ;
            sh:targetClass meta:MaxT ;
            sh:not [ sh:property [ sh:path meta:p ; sh:maxCount 1 ] ] .
        ",
    );
    assert!(
        has_loss(&c.losses, "sh:not", "<https://example.org/meta/MaxShape>"),
        "a bare-maxCount sh:not property inner must record a sh:not loss on MaxShape, got {:?}",
        c.losses
    );
    let schema = schema_of(&c);
    let maxt = def(&schema, "MaxT");
    assert!(
        !crate::json_model::write_compact(maxt).contains("\"not\""),
        "the vacuous-total `not` must be GONE from the def, got {maxt:?}"
    );
    // Behavioural: the sh:not is honestly DROPPED (a recorded loss), so the
    // total false-reject is gone — every node of the target class is accepted
    // regardless of how many values it has for meta:p.
    assert!(
        validates(
            &c.schema_json,
            &json!({ "@type": "meta:MaxT", "meta:p": ["a", "b"] })
        ),
        "a node with 2 values for meta:p must be ACCEPTED (sh:not[maxCount 1] must accept it)"
    );
    assert!(
        validates(
            &c.schema_json,
            &json!({ "@type": "meta:MaxT", "meta:p": "a" })
        ),
        "a node with 1 value for meta:p must be ACCEPTED"
    );
    assert!(
        validates(&c.schema_json, &json!({ "@type": "meta:MaxT" })),
        "a node with 0 values for meta:p must be ACCEPTED"
    );
}

#[test]
fn test_not_property_mincount_maxcount_records_loss() {
    // `sh:not [ sh:property [ sh:path meta:p ; sh:minCount 1 ; sh:maxCount 1 ] ]`:
    // the maxCount upper bound is not faithfully expressible under negation
    // (the `required` presence alone would reject nodes that HAVE the key,
    // which is unsound — SHACL's inner `1..1` fails for a node with 2 values,
    // so sh:not must ACCEPT it). Must route to a recorded loss, not a `not`.
    let c = compile_ttl(
        r"
        meta:ExactShape a sh:NodeShape ;
            sh:targetClass meta:ExactT ;
            sh:not [ sh:property [ sh:path meta:p ; sh:minCount 1 ; sh:maxCount 1 ] ] .
        ",
    );
    assert!(
        has_loss(&c.losses, "sh:not", "<https://example.org/meta/ExactShape>"),
        "a minCount+maxCount sh:not property inner must record a sh:not loss on ExactShape, got {:?}",
        c.losses
    );
    let schema = schema_of(&c);
    let exact = def(&schema, "ExactT");
    assert!(
        !crate::json_model::write_compact(exact).contains("\"not\""),
        "the vacuous `not` must be GONE from the def, got {exact:?}"
    );
    assert!(
        validates(
            &c.schema_json,
            &json!({ "@type": "meta:ExactT", "meta:p": ["a", "b"] })
        ),
        "a node with 2 values for meta:p must be ACCEPTED (no false-reject)"
    );
}

#[test]
fn test_not_property_datatype_records_loss() {
    // A value-restriction inner is NOT an exact complement under negation:
    // `sh:datatype`'s positive projection through `compile_property` widens
    // (typed-literal object form; array-type vacuity), so it routes to a
    // recorded loss rather than an unsound `not`.
    // `sh:not [ sh:property [ sh:path meta:p ; sh:datatype xsd:string ] ]`.
    let c = compile_ttl(
        r"
        meta:DtShape a sh:NodeShape ;
            sh:targetClass meta:DtT ;
            sh:not [ sh:property [ sh:path meta:p ; sh:datatype xsd:string ] ] .
        ",
    );
    assert!(
        has_loss(&c.losses, "sh:not", "<https://example.org/meta/DtShape>"),
        "a sh:datatype sh:not property inner must record a sh:not loss on DtShape, got {:?}",
        c.losses
    );
    let schema = schema_of(&c);
    let dtt = def(&schema, "DtT");
    assert!(
        !crate::json_model::write_compact(dtt).contains("\"not\""),
        "no `not` must be emitted for a dropped value-restriction negand, got {dtt:?}"
    );
    // The constraint is honestly DROPPED (recorded loss): a node WITH the
    // property is ACCEPTED regardless of value type — no false-reject.
    assert!(
        validates(
            &c.schema_json,
            &json!({ "@type": "meta:DtT", "meta:p": "hello" })
        ),
        "a node whose p is a string must be ACCEPTED (constraint dropped)"
    );
    assert!(
        validates(&c.schema_json, &json!({ "@type": "meta:DtT", "meta:p": 5 })),
        "a node whose p is a non-string must be ACCEPTED (constraint dropped)"
    );
}

#[test]
fn test_not_property_datatype_array_records_loss() {
    // The array cardinality path is likewise routed to a loss — no value
    // projection of `sh:datatype` is an exact complement under negation, so
    // an array-valued node must not be false-rejected.
    // `sh:not [ sh:property [ sh:path meta:p ; sh:datatype xsd:string ] ]`.
    let c = compile_ttl(
        r"
        meta:DtArrShape a sh:NodeShape ;
            sh:targetClass meta:DtArrT ;
            sh:not [ sh:property [ sh:path meta:p ; sh:datatype xsd:string ] ] .
        ",
    );
    assert!(
        has_loss(&c.losses, "sh:not", "<https://example.org/meta/DtArrShape>"),
        "a sh:datatype sh:not property inner must record a sh:not loss on DtArrShape, got {:?}",
        c.losses
    );
    let schema = schema_of(&c);
    let dtt = def(&schema, "DtArrT");
    assert!(
        !crate::json_model::write_compact(dtt).contains("\"not\""),
        "no `not` must be emitted for a dropped value-restriction negand, got {dtt:?}"
    );
    // Both an all-string array and a mixed array must be ACCEPTED (dropped).
    assert!(
        validates(
            &c.schema_json,
            &json!({ "@type": "meta:DtArrT", "meta:p": ["a", "b"] })
        ),
        "an all-string array node must be ACCEPTED (constraint dropped)"
    );
    assert!(
        validates(
            &c.schema_json,
            &json!({ "@type": "meta:DtArrT", "meta:p": ["a", 5] })
        ),
        "a mixed array node must be ACCEPTED (constraint dropped)"
    );
}

#[test]
fn test_not_property_nodekind_records_loss() {
    // A `sh:nodeKind` value restriction is not an exact complement under
    // negation (its `type`-tagged alternatives widen), so it routes to a
    // recorded loss: a node WITH the property is ACCEPTED.
    let c = compile_ttl(
        r"
        meta:NkShape a sh:NodeShape ;
            sh:targetClass meta:NkT ;
            sh:not [ sh:property [ sh:path meta:p ; sh:nodeKind sh:Literal ] ] .
        ",
    );
    assert!(
        has_loss(&c.losses, "sh:not", "<https://example.org/meta/NkShape>"),
        "a sh:nodeKind sh:not property inner must record a sh:not loss on NkShape, got {:?}",
        c.losses
    );
    let schema = schema_of(&c);
    let nk = def(&schema, "NkT");
    assert!(
        !crate::json_model::write_compact(nk).contains("\"not\""),
        "no `not` must be emitted for a dropped value-restriction negand, got {nk:?}"
    );
    assert!(
        validates(
            &c.schema_json,
            &json!({ "@type": "meta:NkT", "meta:p": "x" })
        ),
        "a node with p must be ACCEPTED (constraint dropped)"
    );
}

#[test]
fn test_not_property_languagein_records_loss() {
    // A `sh:languageIn` value restriction is not an exact complement under
    // negation, so it routes to a recorded loss: a node WITH the property is
    // ACCEPTED.
    let c = compile_ttl(
        r#"
        meta:LiShape a sh:NodeShape ;
            sh:targetClass meta:LiT ;
            sh:not [ sh:property [ sh:path meta:p ; sh:languageIn ( "en" ) ] ] .
        "#,
    );
    assert!(
        has_loss(&c.losses, "sh:not", "<https://example.org/meta/LiShape>"),
        "a sh:languageIn sh:not property inner must record a sh:not loss on LiShape, got {:?}",
        c.losses
    );
    let schema = schema_of(&c);
    let li = def(&schema, "LiT");
    assert!(
        !crate::json_model::write_compact(li).contains("\"not\""),
        "no `not` must be emitted for a dropped value-restriction negand, got {li:?}"
    );
    assert!(
        validates(
            &c.schema_json,
            &json!({ "@type": "meta:LiT", "meta:p": "x" })
        ),
        "a node with p must be ACCEPTED (constraint dropped)"
    );
}

#[test]
fn test_not_property_pattern_records_loss() {
    // F1 (value-restriction variant): `sh:pattern` projects a BARE
    // JSON-Schema `pattern` keyword with no `type` guard. JSON Schema applies
    // `pattern` only to strings and passes non-strings vacuously, so under
    // negation the scalar alternative is vacuously satisfied by an
    // array-valued node — widening the negand to false-reject EVERY array.
    // It must route to a recorded loss and emit NO `not`.
    let c = compile_ttl(
        r#"
        meta:PatShape a sh:NodeShape ;
            sh:targetClass meta:PatT ;
            sh:not [ sh:property [ sh:path meta:p ; sh:pattern "^A" ] ] .
        "#,
    );
    assert!(
        has_loss(&c.losses, "sh:not", "<https://example.org/meta/PatShape>"),
        "a sh:pattern sh:not property inner must record a sh:not loss on PatShape, got {:?}",
        c.losses
    );
    let schema = schema_of(&c);
    let pat = def(&schema, "PatT");
    assert!(
        !crate::json_model::write_compact(pat).contains("\"not\""),
        "the vacuous `not` must be GONE from the def, got {pat:?}"
    );
    // Behavioural (a real validator): the false-reject is gone — the constraint is
    // honestly dropped, so every array-valued node is ACCEPTED.
    assert!(
        validates(
            &c.schema_json,
            &json!({ "@type": "meta:PatT", "meta:p": ["Apple", "Banana"] })
        ),
        "a node with one violating value must be ACCEPTED (no false-reject)"
    );
    assert!(
        validates(
            &c.schema_json,
            &json!({ "@type": "meta:PatT", "meta:p": ["Apple"] })
        ),
        "a node whose values all match ^A must be ACCEPTED (loss dropped)"
    );
    assert!(
        validates(
            &c.schema_json,
            &json!({ "@type": "meta:PatT", "meta:p": ["Banana"] })
        ),
        "a node whose value violates ^A must be ACCEPTED (no false-reject)"
    );
}

#[test]
fn test_not_property_numeric_bound_records_loss() {
    // F1 (numeric-bound variant): `sh:minInclusive` projects a BARE
    // `minimum` keyword with no `type` guard; JSON Schema passes non-numbers
    // vacuously, so under negation an array-valued node is vacuously matched
    // and false-rejected. Must route to a recorded loss and emit NO `not`.
    let c = compile_ttl(
        r"
        meta:NumShape a sh:NodeShape ;
            sh:targetClass meta:NumT ;
            sh:not [ sh:property [ sh:path meta:p ; sh:minInclusive 10 ] ] .
        ",
    );
    assert!(
        has_loss(&c.losses, "sh:not", "<https://example.org/meta/NumShape>"),
        "a sh:minInclusive sh:not property inner must record a sh:not loss on NumShape, got {:?}",
        c.losses
    );
    let schema = schema_of(&c);
    let num = def(&schema, "NumT");
    assert!(
        !crate::json_model::write_compact(num).contains("\"not\""),
        "the vacuous `not` must be GONE from the def, got {num:?}"
    );
    // Behavioural (a real validator): a node with meta:p = [5] is ACCEPTED — the
    // false-reject is gone.
    assert!(
        validates(
            &c.schema_json,
            &json!({ "@type": "meta:NumT", "meta:p": [5] })
        ),
        "a node with meta:p = [5] must be ACCEPTED (no false-reject)"
    );
}

#[test]
fn test_not_property_hasvalue_records_loss() {
    // F1 (existential variant): `sh:hasValue V` is EXISTENTIAL — a node
    // conforms iff AT LEAST ONE value of p equals V. `compile_property`
    // projects it as a `const` (array `items: {const}`) conjunct, which
    // expresses the UNIVERSAL reading ("p absent, OR every value equals V").
    // Negating that universal projection is NOT negating the existential
    // constraint: it false-accepts a node carrying V alongside other values
    // and false-rejects a node with p absent. It must therefore route to a
    // recorded loss and emit NO `not`.
    let c = compile_ttl(
        r#"
        meta:HasValShape a sh:NodeShape ;
            sh:targetClass meta:Person ;
            sh:not [ sh:property [ sh:path meta:p ; sh:hasValue "boss" ] ] .
        "#,
    );
    assert!(
        has_loss(
            &c.losses,
            "sh:not",
            "<https://example.org/meta/HasValShape>"
        ),
        "a sh:hasValue sh:not property inner must record a sh:not loss on HasValShape, got {:?}",
        c.losses
    );
    let schema = schema_of(&c);
    let person = def(&schema, "Person");
    assert!(
        !crate::json_model::write_compact(person).contains("\"not\""),
        "the unsound `not` must be GONE from the def, got {person:?}"
    );
    // Behavioural (a real validator): the multivalue + absent cases that expose the
    // existential axis — single-value alone would NOT catch it. With the
    // constraint honestly dropped, the node is unconstrained by this sh:not,
    // so every case is ACCEPTED (no false-reject, no unsound `not`).
    assert!(
        validates(
            &c.schema_json,
            &json!({ "@type": "meta:Person", "meta:p": ["boss", "peon"] })
        ),
        "a node whose p carries \"boss\" alongside other values must be \
         ACCEPTED (was false-accepted by the unsound `not`; now a dropped loss)"
    );
    assert!(
        validates(&c.schema_json, &json!({ "@type": "meta:Person" })),
        "a node with p absent must be ACCEPTED (was false-rejected before)"
    );
    assert!(
        validates(
            &c.schema_json,
            &json!({ "@type": "meta:Person", "meta:p": ["boss"] })
        ),
        "a single-value node must be ACCEPTED (dropped loss)"
    );
}

#[test]
fn test_not_property_in_records_loss() {
    // `sh:in` value restriction is not an exact complement under negation
    // (IRI-member/enum encoding mismatch; array vacuity), so it routes to a
    // recorded loss: both an in-set and an out-of-set node are ACCEPTED
    // (the constraint is honestly dropped).
    // `sh:not [ sh:property [ sh:path meta:p ; sh:in ( "a" "b" ) ] ]`.
    let c = compile_ttl(
        r#"
        meta:InShape a sh:NodeShape ;
            sh:targetClass meta:InT ;
            sh:not [ sh:property [ sh:path meta:p ; sh:in ( "a" "b" ) ] ] .
        "#,
    );
    assert!(
        has_loss(&c.losses, "sh:not", "<https://example.org/meta/InShape>"),
        "a sh:in sh:not property inner must record a sh:not loss on InShape, got {:?}",
        c.losses
    );
    let schema = schema_of(&c);
    let it = def(&schema, "InT");
    assert!(
        !crate::json_model::write_compact(it).contains("\"not\""),
        "no `not` must be emitted for a dropped value-restriction negand, got {it:?}"
    );
    assert!(
        validates(
            &c.schema_json,
            &json!({ "@type": "meta:InT", "meta:p": "a" })
        ),
        "an in-set node must be ACCEPTED (constraint dropped)"
    );
    assert!(
        validates(
            &c.schema_json,
            &json!({ "@type": "meta:InT", "meta:p": "c" })
        ),
        "an out-of-set node must be ACCEPTED (constraint dropped)"
    );
}

#[test]
fn test_not_self_disjoint() {
    // Rb4: a (contradictory) self-disjoint shape must reject its own
    // instances soundly, without panic or dangling refs.
    let c = compile_ttl(
        r"
        meta:PersonShape a sh:NodeShape ;
            sh:targetClass meta:Person ;
            sh:not [ sh:class meta:Person ] .
        ",
    );
    assert!(
        !validates(&c.schema_json, &json!({ "@type": "meta:Person" })),
        "a self-disjoint Person must reject every Person instance"
    );
}

#[test]
fn test_not_class_without_nodeshape() {
    // Rb5: the negated class need not have its own NodeShape — the @type
    // discriminator needs no `$def`, so no `$ref` dangles.
    let c = compile_ttl(
        r"
        meta:PersonShape a sh:NodeShape ;
            sh:targetClass meta:Person ;
            sh:not [ sh:class meta:Ghost ] .
        ",
    );
    assert!(
        !has_loss(
            &c.losses,
            "sh:not",
            "<https://example.org/meta/PersonShape>"
        ),
        "a declared-namespace class needs no NodeShape to be negated, got {:?}",
        c.losses
    );
    assert!(
        validates(&c.schema_json, &json!({ "@type": "meta:Person" })),
        "a plain meta:Person must be ACCEPTED"
    );
    assert!(
        !validates(
            &c.schema_json,
            &json!({ "@type": ["meta:Person", "meta:Ghost"] })
        ),
        "a meta:Person also typed meta:Ghost must be REJECTED"
    );
}

#[test]
fn test_not_nodekind_records_loss_no_vacuous_not() {
    // `sh:not [ sh:nodeKind sh:Literal ]` is not losslessly expressible in
    // the object projection (a JSON-LD node is always an object, never a
    // literal), so the old emitter produced a `not` over the permissive base
    // that rejected EVERY node. The sound outcome is Option 2: record a loss
    // and emit no `not`.
    let c = compile_ttl(
        r"
        meta:NotShape a sh:NodeShape ;
            sh:targetClass meta:Thing ;
            sh:not [ sh:nodeKind sh:Literal ] .
        ",
    );
    assert!(
        has_loss(&c.losses, "sh:not", "<https://example.org/meta/NotShape>"),
        "sh:not over a non-expressible inner must record a loss on NotShape, got {:?}",
        c.losses
    );
    let schema = schema_of(&c);
    let thing = def(&schema, "Thing");
    assert!(
        thing.get("not").is_none(),
        "no `not` may be emitted for a non-expressible inner, got {:?}",
        thing.get("not")
    );
    assert!(
        thing["$comment"]
            .as_str()
            .unwrap_or_default()
            .contains("sh:not"),
        "expected a $comment noting the dropped sh:not, got {:?}",
        thing.get("$comment")
    );
}

#[test]
fn test_sparql_constraint_records_loss_and_comment() {
    let c = compile_ttl(
        r#"
        meta:SparqlShape a sh:NodeShape ;
            sh:targetClass meta:Guarded ;
            sh:sparql [
                sh:select "SELECT $this WHERE { $this <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <https://example.org/meta/Guarded> . }" ;
            ] .
        "#,
    );
    assert!(!c.losses.is_empty(), "sh:sparql must record a loss");
    assert!(
        has_loss(
            &c.losses,
            "sh:sparql",
            "<https://example.org/meta/SparqlShape>"
        ),
        "expected a sh:sparql loss on SparqlShape, got {:?}",
        c.losses
    );
    let loss = &c.losses.entries()[0];
    assert_eq!(loss.code, "sh:sparql");
    assert!(loss.note.contains("SPARQL"));
    // The affected schema carries a $comment noting the drop.
    let schema = schema_of(&c);
    let guarded = def(&schema, "Guarded");
    assert!(
        guarded["$comment"]
            .as_str()
            .unwrap_or("")
            .contains("sparql"),
        "expected a $comment noting the dropped sh:sparql, got {:?}",
        guarded["$comment"]
    );
}

#[test]
fn sparql_target_shape_records_loss_instead_of_silent_exclusion() {
    // own-it fix: a shape targeted ONLY via SHACL-AF `sh:target`/
    // `sh:SPARQLTarget` (an arbitrary SPARQL SELECT, not a class extension)
    // has no closed-world JSON-Schema equivalent and used to be excluded
    // from the compiled schema with NO recorded loss — a silent drop. It
    // must now surface a `sh:SPARQLTarget` loss on the shape's own subject
    // instead of vanishing quietly.
    let c = compile_ttl(
        r#"
        meta:GuardedShape a sh:NodeShape ;
            sh:target [
                a sh:SPARQLTarget ;
                sh:select "SELECT ?this WHERE { ?this <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <https://example.org/meta/Guarded> . }" ;
            ] ;
            sh:property [ sh:path meta:name ; sh:minCount 1 ; sh:datatype xsd:string ] .
        "#,
    );
    assert!(
        has_loss(
            &c.losses,
            "sh:SPARQLTarget",
            "<https://example.org/meta/GuardedShape>"
        ),
        "a SPARQL-targeted shape must record a sh:SPARQLTarget loss on its own subject, got {:?}",
        c.losses
    );
    // The shape carries no sh:targetClass, so (independent of the loss) it
    // emits no $def of its own — the point is that the exclusion is now
    // visible on the ledger rather than silent.
    let schema = schema_of(&c);
    assert!(
        schema["$defs"]["GuardedShape"].is_null(),
        "a SPARQL-only-targeted shape has no $defs entry keyed by its own id"
    );
}

#[test]
fn target_node_shape_records_loss_instead_of_silent_exclusion() {
    // A shape targeted ONLY via `sh:targetNode` selects specific
    // focus nodes, not a class extension — it used to be silently dropped
    // (no `$def`, no loss). It must now surface a `sh:targetNode` loss on
    // the shape's own subject.
    let c = compile_ttl(
        r"
        meta:PinnedShape a sh:NodeShape ;
            sh:targetNode meta:pinnedInstance ;
            sh:property [ sh:path meta:name ; sh:minCount 1 ; sh:datatype xsd:string ] .
        ",
    );
    assert!(
        has_loss(
            &c.losses,
            "sh:targetNode",
            "<https://example.org/meta/PinnedShape>"
        ),
        "a sh:targetNode-only shape must record a sh:targetNode loss on its own subject, \
         got {:?}",
        c.losses
    );
    ::purrdf_rdf::loss::assert_ledger_sound(&c.losses, "shacl", "json-schema");
    let schema = schema_of(&c);
    assert!(
        schema["$defs"]["PinnedShape"].is_null(),
        "a sh:targetNode-only shape has no $defs entry keyed by its own id"
    );
}

#[test]
fn target_subjects_of_shape_records_loss_instead_of_silent_exclusion() {
    // A shape targeted ONLY via `sh:targetSubjectsOf` selects focus
    // nodes by a predicate's subject position, not a class extension — it
    // used to be silently dropped. It must now surface a
    // `sh:targetSubjectsOf` loss on the shape's own subject.
    let c = compile_ttl(
        r"
        meta:AuthorShape a sh:NodeShape ;
            sh:targetSubjectsOf meta:wrote ;
            sh:property [ sh:path meta:name ; sh:minCount 1 ; sh:datatype xsd:string ] .
        ",
    );
    assert!(
        has_loss(
            &c.losses,
            "sh:targetSubjectsOf",
            "<https://example.org/meta/AuthorShape>"
        ),
        "a sh:targetSubjectsOf-only shape must record a sh:targetSubjectsOf loss on its \
         own subject, got {:?}",
        c.losses
    );
    ::purrdf_rdf::loss::assert_ledger_sound(&c.losses, "shacl", "json-schema");
    let schema = schema_of(&c);
    assert!(
        schema["$defs"]["AuthorShape"].is_null(),
        "a sh:targetSubjectsOf-only shape has no $defs entry keyed by its own id"
    );
}

#[test]
fn target_objects_of_shape_records_loss_instead_of_silent_exclusion() {
    // A shape targeted ONLY via `sh:targetObjectsOf` selects focus
    // nodes by a predicate's object position, not a class extension — it
    // used to be silently dropped. It must now surface a
    // `sh:targetObjectsOf` loss on the shape's own subject.
    let c = compile_ttl(
        r"
        meta:BookShape a sh:NodeShape ;
            sh:targetObjectsOf meta:wrote ;
            sh:property [ sh:path meta:title ; sh:minCount 1 ; sh:datatype xsd:string ] .
        ",
    );
    assert!(
        has_loss(
            &c.losses,
            "sh:targetObjectsOf",
            "<https://example.org/meta/BookShape>"
        ),
        "a sh:targetObjectsOf-only shape must record a sh:targetObjectsOf loss on its own \
         subject, got {:?}",
        c.losses
    );
    ::purrdf_rdf::loss::assert_ledger_sound(&c.losses, "shacl", "json-schema");
    let schema = schema_of(&c);
    assert!(
        schema["$defs"]["BookShape"].is_null(),
        "a sh:targetObjectsOf-only shape has no $defs entry keyed by its own id"
    );
}

#[test]
fn implicit_class_shape_emits_def_and_records_no_loss() {
    // The shape id being itself an `rdfs:Class` (no explicit
    // `sh:targetClass`) IS a genuine class extension — instances of the
    // shape's own class — so it must emit a `$def` exactly like an
    // explicit `sh:targetClass`, and NOT record a loss (a spurious loss
    // here would be unsound: the construct is not actually dropped).
    let c = compile_ttl(
        r"
        meta:Widget a rdfs:Class, sh:NodeShape ;
            sh:property [ sh:path meta:serial ; sh:minCount 1 ; sh:datatype xsd:string ] .
        ",
    );
    assert!(
        !has_loss(
            &c.losses,
            "sh:targetNode",
            "<https://example.org/meta/Widget>"
        ) && !has_loss(
            &c.losses,
            "sh:targetSubjectsOf",
            "<https://example.org/meta/Widget>"
        ) && !has_loss(
            &c.losses,
            "sh:targetObjectsOf",
            "<https://example.org/meta/Widget>"
        ) && !has_loss(
            &c.losses,
            "sh:SPARQLTarget",
            "<https://example.org/meta/Widget>"
        ),
        "an implicit-class target is representable as a $def; it must record no target \
         loss, got {:?}",
        c.losses
    );
    ::purrdf_rdf::loss::assert_ledger_sound(&c.losses, "shacl", "json-schema");
    let schema = schema_of(&c);
    // The class is primary-namespace, so it is keyed by its bare local name.
    let widget = def(&schema, "Widget");
    assert!(
        widget.is_object(),
        "the implicit class target must emit a $def keyed by its local name, got {schema}"
    );
    assert!(
        widget["properties"]["meta:serial"].is_object(),
        "the emitted $def must be the shape's real compiled body, not an empty stub: {widget}"
    );
    assert_eq!(
        widget["required"],
        json!(["meta:serial"]),
        "the compiled sh:minCount 1 constraint must survive into the emitted $def: {widget}"
    );
    // The $def is well-formed enough to appear as a valid @type discriminator
    // branch in the Node schema (mirrors an explicit sh:targetClass def).
    let node_conditionals = schema["$defs"]["Node"]["allOf"]
        .as_array()
        .expect("Node schema has an allOf discriminator list");
    assert!(
        node_conditionals.iter().any(|cond| cond["then"]["$ref"]
            .as_str()
            .is_some_and(|r| r == "#/$defs/Widget")),
        "the implicit-class $def must be wired into the @type discriminator, got {:?}",
        schema["$defs"]["Node"]
    );
}

#[test]
fn every_target_kind_either_emits_a_def_or_records_a_loss_never_silent() {
    // Core invariant, enforced directly: a shape targeted by any ONE of the
    // non-sh:targetClass/non-sh:target kinds must produce an observable
    // outcome — either a $def (ImplicitClass, including sh:ShapeClass) or a
    // loss (Node, NodeExpression, SubjectsOf, ObjectsOf, Where) — never
    // neither.
    let c = compile_ttl(
        r"
        meta:Widget a rdfs:Class, sh:NodeShape .
        meta:PinnedShape a sh:NodeShape ;
            sh:targetNode meta:pinnedInstance .
        meta:AuthorShape a sh:NodeShape ;
            sh:targetSubjectsOf meta:wrote .
        meta:BookShape a sh:NodeShape ;
            sh:targetObjectsOf meta:wrote .
        meta:QueriedShape a sh:NodeShape ;
            sh:targetNode [ sh:path meta:pins ] .
        meta:AdultShape a sh:NodeShape ;
            sh:targetWhere [ sh:class meta:Person ] .
        meta:Gadget a sh:ShapeClass .
        ",
    );
    let schema = schema_of(&c);

    // ImplicitClass — `rdfs:Class, sh:NodeShape` and `sh:ShapeClass` alike: a
    // $def, no loss.
    assert!(schema["$defs"]["Gadget"].is_object());
    assert!(!has_loss(
        &c.losses,
        "sh:targetNode",
        "<https://example.org/meta/Gadget>"
    ));
    assert!(schema["$defs"]["Widget"].is_object());
    assert!(!has_loss(
        &c.losses,
        "sh:targetNode",
        "<https://example.org/meta/Widget>"
    ));

    // Node / SubjectsOf / ObjectsOf: a loss, no $def keyed by the shape's own id.
    for (name, code, iri) in [
        (
            "PinnedShape",
            "sh:targetNode",
            "<https://example.org/meta/PinnedShape>",
        ),
        (
            "AuthorShape",
            "sh:targetSubjectsOf",
            "<https://example.org/meta/AuthorShape>",
        ),
        (
            "BookShape",
            "sh:targetObjectsOf",
            "<https://example.org/meta/BookShape>",
        ),
        (
            "QueriedShape",
            "sh:targetNode",
            "<https://example.org/meta/QueriedShape>",
        ),
        (
            "AdultShape",
            "sh:targetWhere",
            "<https://example.org/meta/AdultShape>",
        ),
    ] {
        assert!(
            schema["$defs"][name].is_null(),
            "{name} has no $def of its own (it is not a class extension)"
        );
        assert!(
            has_loss(&c.losses, code, iri),
            "{name} must record a {code} loss, got {:?}",
            c.losses
        );
    }
    ::purrdf_rdf::loss::assert_ledger_sound(&c.losses, "shacl", "json-schema");
}

#[test]
fn test_object_property_uses_ref() {
    let c = compile_ttl(
        r"
        meta:OrgShape a sh:NodeShape ;
            sh:targetClass meta:Organization ;
            sh:property [ sh:path meta:member ; sh:maxCount 1 ; sh:class meta:Person ] .
        meta:PersonShape a sh:NodeShape ;
            sh:targetClass meta:Person .
        ",
    );
    let schema = schema_of(&c);
    let member = &def(&schema, "Organization")["properties"]["meta:member"];
    // anyOf includes a node ref {"@id":..} and a $ref to #/$defs/Person.
    let alts = member["anyOf"].as_array().expect("anyOf");
    assert!(alts.iter().any(|a| a["$ref"] == json!("#/$defs/Person")));
    assert!(alts.iter().any(|a| a["properties"]["@id"].is_object()));
}

/// Walk every `$ref` string reachable from `schema` and assert it resolves
/// to an existing key under `$defs` — the general "zero dangling refs"
/// acceptance criterion, independent of which property happened to trigger
/// a given `$ref`.
fn assert_no_dangling_defs_refs(schema: &Value) {
    let defs = schema["$defs"].as_object().expect("$defs is an object");
    let mut stack: Vec<&Value> = vec![schema];
    while let Some(v) = stack.pop() {
        match v {
            Value::Object(map) => {
                if let Some(Value::String(r)) = map.get("$ref")
                    && let Some(key) = r.strip_prefix("#/$defs/")
                {
                    assert!(
                        defs.contains_key(key),
                        "dangling $ref: {r:?} has no matching $defs entry"
                    );
                }
                for val in map.values() {
                    stack.push(val);
                }
            }
            Value::Array(arr) => stack.extend(arr.iter()),
            _ => {}
        }
    }
}

#[test]
fn cross_namespace_local_name_twins_never_dangle_a_ref() {
    // Regression for the PASS-1/`$defs` keying mismatch: `emitted_defs` used
    // to be keyed by bare local name while the `$defs` map (and the
    // `emitted_defs` set, after this fix) are keyed by `Namespaces::def_key`
    // — bare local name for the PRIMARY namespace, full CURIE for any other
    // declared namespace. A primary class and a non-primary class sharing a
    // local name (here `meta:Distribution` vs `logic:Distribution`, mirroring
    // the real `gmeow:Distribution` / `math:Distribution` case) used to
    // collapse to the SAME `emitted_defs` entry even though only the
    // `logic:` twin has an actual NodeShape/`$def` — so a `sh:class` ref to
    // the shape-less `meta:` twin resolved as if it had a `$def` and wrote a
    // `#/$defs/Distribution` `$ref` that DANGLED (no such entry exists,
    // since `logic:Distribution` is keyed `logic:Distribution`, not
    // `Distribution`).
    let c = compile_ttl(
        r"
        @prefix logic: <https://blackcatinformatics.ca/logic/> .
        logic:DistributionShape a sh:NodeShape ;
            sh:targetClass logic:Distribution ;
            sh:property [ sh:path logic:mean ; sh:maxCount 1 ; sh:datatype xsd:decimal ] .
        meta:HolderShape a sh:NodeShape ;
            sh:targetClass meta:Holder ;
            sh:property [ sh:path meta:primaryDist ; sh:maxCount 1 ; sh:class meta:Distribution ] ;
            sh:property [ sh:path meta:logicDist ; sh:maxCount 1 ; sh:class logic:Distribution ] .
        ",
    );
    let schema = schema_of(&c);

    // (a) Both defs are present, under their CORRECT, DISTINCT keys.
    assert!(
        def(&schema, "logic:Distribution").is_object(),
        "the non-primary class keeps its CURIE-keyed $def"
    );
    assert!(
        schema["$defs"]["Distribution"].is_null(),
        "meta:Distribution has no NodeShape of its own; it must NOT leak a bare-local-name \
         $def borrowed from its logic: twin"
    );

    // (c) A ref to the shape-less primary twin does not dangle: it must
    // project to a permissive node-ref, never a `$ref`.
    let primary_dist =
        node_ref_alternative(&def(&schema, "Holder")["properties"]["meta:primaryDist"]);
    assert!(
        primary_dist["$ref"].is_null(),
        "meta:Distribution has no $def; a ref to it must not dangle a $ref: {primary_dist}"
    );
    assert_eq!(
        primary_dist["type"],
        json!("object"),
        "meta:Distribution projects to a permissive node-ref: {primary_dist}"
    );
    assert!(
        primary_dist["$comment"]
            .as_str()
            .is_some_and(|s| s.contains("no NodeShape")),
        "expected a $comment noting the missing NodeShape: {primary_dist}"
    );

    // The non-primary twin WITH a NodeShape resolves to its CURIE-keyed
    // `$def`, exactly like a primary class resolves to its local-name-keyed
    // `$def`.
    let logic_dist = &def(&schema, "Holder")["properties"]["meta:logicDist"];
    let alts = logic_dist["anyOf"].as_array().expect("anyOf");
    assert!(
        alts.iter()
            .any(|a| a["$ref"] == json!("#/$defs/logic:Distribution")),
        "logic:Distribution has a NodeShape; its ref must resolve to its CURIE-keyed $def: \
         {logic_dist}"
    );

    // (b) ZERO dangling `#/$defs/...` refs anywhere in the compiled schema.
    assert_no_dangling_defs_refs(&schema);

    // Production surface: the emitted schema actually compiles and
    // validates end-to-end under a real draft-2020-12 validator — proving
    // the colon-bearing `$defs` key + JSON-pointer `$ref` form (already used
    // elsewhere for non-primary target classes) is tolerated here too, not
    // just structurally present.
    assert!(
        validates(
            &c.schema_json,
            &json!({
                "@type": "meta:Holder",
                "meta:logicDist": { "@id": "https://example.org/meta/d1" }
            })
        ),
        "a Holder referencing a shaped logic:Distribution must validate"
    );
}

#[test]
fn test_annotation_def_present_and_root_envelope() {
    let c = compile_ttl(
        r"
        meta:PersonShape a sh:NodeShape ;
            sh:targetClass meta:Person ;
            sh:property [ sh:path meta:name ; sh:datatype xsd:string ] .
        ",
    );
    let schema = schema_of(&c);
    // $defs/Annotation exists.
    assert!(schema["$defs"]["Annotation"].is_object());
    // Root envelope keys.
    assert_eq!(
        schema["$schema"],
        json!("https://json-schema.org/draft/2020-12/schema")
    );
    assert!(schema["properties"]["@graph"].is_object());
    assert!(schema["anyOf"].is_array(), "root anyOf graph|bare-node");
    // Each node schema carries an @annotation key referencing the fragment.
    let person = def(&schema, "Person");
    assert_eq!(
        person["properties"]["@annotation"]["$ref"],
        json!("#/$defs/Annotation")
    );
}

#[test]
fn test_deactivated_shape_skipped() {
    let c = compile_ttl(
        r"
        meta:GoneShape a sh:NodeShape ;
            sh:targetClass meta:Gone ;
            sh:deactivated true ;
            sh:property [ sh:path meta:x ; sh:datatype xsd:string ] .
        ",
    );
    let schema = schema_of(&c);
    assert!(
        schema["$defs"]["Gone"].is_null(),
        "deactivated shape must not produce a $def"
    );
}

#[test]
fn test_openapi_embeds_components_schemas() {
    let c = compile_ttl(
        r"
        meta:PersonShape a sh:NodeShape ;
            sh:targetClass meta:Person ;
            sh:property [ sh:path meta:name ; sh:datatype xsd:string ] .
        ",
    );
    let openapi: Value = purrdf_lex::json::read(&c.openapi_json).expect("openapi JSON");
    assert_eq!(openapi["openapi"], json!("3.1.0"));
    assert!(openapi["components"]["schemas"]["Person"].is_object());
    assert!(openapi["paths"]["/entities/{id}"]["get"].is_object());
    // trailing newline convention
    assert!(c.openapi_json.ends_with("}\n"));
    assert_local_reference_closure(&openapi);
    assert_eq!(
        openapi["components"]["schemas"]["Person"]["properties"]["@annotation"]["$ref"],
        "#/components/schemas/Annotation"
    );
    assert_eq!(
        schema_of(&c)["$defs"]["Person"]["properties"]["@annotation"]["$ref"],
        "#/$defs/Annotation"
    );
}

/// Check the complete physical document, without following reference edges.
fn assert_local_reference_closure(document: &Value) {
    let mut pending = purrdf_lex::walk::WorkList::<_, 16>::new();
    pending.push(document);
    let mut references = 0;
    while let Some(value) = pending.pop() {
        match value {
            Value::Object(object) => {
                if let Some(reference) = object.get("$ref").and_then(Value::as_str)
                    && let Some(pointer) = reference.strip_prefix('#')
                {
                    assert!(document.pointer(pointer).is_some(), "dangling {reference}");
                    references += 1;
                }
                pending.extend(object.values());
            }
            Value::Array(items) => pending.extend(items.iter()),
            _ => {}
        }
    }
    assert!(references > 0, "the closure check must exercise references");
}

/// All emitted constraints agree; only document-local reference bases differ.
fn assert_surface_equivalence(schema: &Value, openapi: &Value) {
    let mut pending = purrdf_lex::walk::WorkList::<_, 16>::new();
    pending.push((schema, openapi));
    while let Some((left, right)) = pending.pop() {
        match (left, right) {
            (Value::Object(left), Value::Object(right)) => {
                assert_eq!(left.len(), right.len());
                for (key, value) in left.iter() {
                    let other = right.get(key).expect("same schema member");
                    if key == "$ref" {
                        assert_eq!(
                            value
                                .as_str()
                                .and_then(|text| text.strip_prefix("#/$defs/"))
                                .expect("JSON Schema reference base"),
                            other
                                .as_str()
                                .and_then(|text| text.strip_prefix("#/components/schemas/"))
                                .expect("OpenAPI reference base")
                        );
                    } else {
                        pending.push((value, other));
                    }
                }
            }
            (Value::Array(left), Value::Array(right)) => {
                assert_eq!(left.len(), right.len());
                pending.extend(left.iter().zip(right));
            }
            _ => assert_eq!(left, right),
        }
    }
}

#[test]
fn openapi_relocates_recursive_escaped_refs_without_rewriting_instance_data() {
    let literal = json!({ "$ref": "#/$defs/a~1b~0c" });
    let body = json!({
        "properties": {
            "next": { "$ref": "#/$defs/a~1b~0c" },
            "$ref": { "const": literal }
        },
        "allOf": [{ "if": { "type": "object" }, "then": { "$ref": "#/$defs/a~1b~0c" } }],
        "items": { "$ref": "#/$defs/a~1b~0c" },
        "const": literal,
        "enum": [literal],
        "default": literal,
        "examples": [literal]
    });
    let defs = Map::from([("a/b~c".to_owned(), body.clone())]);
    let openapi = openapi_doc(defs).expect("OpenAPI references");
    let emitted = &openapi["components"]["schemas"]["a/b~c"];
    assert_eq!(
        emitted["properties"]["next"]["$ref"],
        "#/components/schemas/a~1b~0c"
    );
    assert_eq!(
        emitted["allOf"][0]["then"]["$ref"],
        "#/components/schemas/a~1b~0c"
    );
    assert_eq!(emitted["items"]["$ref"], "#/components/schemas/a~1b~0c");
    for keyword in ["const", "enum", "default", "examples"] {
        assert_eq!(
            emitted[keyword], body[keyword],
            "{keyword} is instance data"
        );
    }
    assert_eq!(emitted["properties"]["$ref"]["const"], literal);
    // Literal `$ref` fields above are data rather than schema references;
    // exercise whole-document closure on the actual recursive schemas.
    let recursive = openapi_doc(Map::from([(
        "a/b~c".to_owned(),
        json!({
            "anyOf": [false, { "$ref": "#/$defs/a~1b~0c" }]
        }),
    )]))
    .expect("recursive OpenAPI references");
    assert_local_reference_closure(&recursive);
}

/// Recursively collect every `"$ref": "#/$defs/<name>"` `<name>` reachable
/// from a JSON value.
fn collect_def_refs(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::Object(map) => {
            if let Some(Value::String(r)) = map.get("$ref")
                && let Some(name) = r.strip_prefix("#/$defs/")
            {
                out.push(name.to_owned());
            }
            for child in map.values() {
                collect_def_refs(child, out);
            }
        }
        Value::Array(items) => {
            for child in items {
                collect_def_refs(child, out);
            }
        }
        _ => {}
    }
}

/// Self-consistency invariant: EVERY `#/$defs/<name>` ref the emitter writes
/// must resolve to an actually-emitted key in the top-level `$defs`. This is
/// the bug guard — an object property whose `sh:class` points at a
/// class with NO NodeShape must NOT emit a dangling `$ref`.
#[test]
fn every_ref_resolves() {
    // meta:Organization HAS a shape; meta:Ghost (the sh:class target of the
    // `haunts` property) has NONE — so no `$defs/Ghost` is emitted and a ref
    // to it would dangle. Also exercise sh:node (inline) and @annotation.
    let c = compile_ttl(
        r"
        meta:OrgShape a sh:NodeShape ;
            sh:targetClass meta:Organization ;
            sh:node [ sh:property [ sh:path meta:label ; sh:datatype xsd:string ] ] ;
            sh:property [ sh:path meta:member ; sh:maxCount 1 ; sh:class meta:Person ] ;
            sh:property [ sh:path meta:haunts ; sh:maxCount 1 ; sh:class meta:Ghost ] .
        meta:PersonShape a sh:NodeShape ;
            sh:targetClass meta:Person .
        ",
    );
    let schema = schema_of(&c);
    assert_local_reference_closure(&purrdf_lex::json::read(&c.openapi_json).expect("OpenAPI JSON"));

    // Collect the set of emitted $defs keys.
    let defs: BTreeSet<String> = schema["$defs"]
        .as_object()
        .expect("$defs object")
        .keys()
        .cloned()
        .collect();

    // Walk the ENTIRE schema and assert every $ref resolves.
    let mut refs = Vec::new();
    collect_def_refs(&schema, &mut refs);
    assert!(
        !refs.is_empty(),
        "expected at least the Annotation/class refs"
    );
    for name in &refs {
        assert!(
            defs.contains(name),
            "dangling $ref #/$defs/{name}: not an emitted def (have {defs:?})"
        );
    }

    // The Ghost class (no shape) must NOT have produced a $ref anywhere.
    assert!(
        !refs.iter().any(|r| r == "Ghost"),
        "a class with no NodeShape must not be $ref'd"
    );
    // …and the haunts property must carry the node-reference-only form with a
    // $comment noting Ghost has no shape.
    let haunts = node_ref_alternative(&def(&schema, "Organization")["properties"]["meta:haunts"]);
    let comment = haunts["$comment"].as_str().unwrap_or("");
    assert!(
        comment.contains("Ghost") && comment.contains("no NodeShape"),
        "expected a node-reference-only $comment for meta:Ghost, got {haunts:?}"
    );
    // The Person ref (class WITH a shape) is still present.
    assert!(refs.iter().any(|r| r == "Person"));

    // The discriminated Node schema is emitted and itself only $refs emitted
    // defs (the `if` consts are plain strings, not refs). Walk Node directly
    // and assert every ref it carries resolves.
    let node = def(&schema, "Node");
    assert!(node.is_object(), "expected a $defs/Node schema");
    let mut node_refs = Vec::new();
    collect_def_refs(node, &mut node_refs);
    for name in &node_refs {
        assert!(
            defs.contains(name),
            "Node carries a dangling $ref #/$defs/{name} (have {defs:?})"
        );
    }
    // Node references each emitted class def in a `then`, plus Annotation.
    assert!(node_refs.iter().any(|r| r == "Organization"));
    assert!(node_refs.iter().any(|r| r == "Person"));
    assert!(node_refs.iter().any(|r| r == "Annotation"));
    // …and never an unmodeled class.
    assert!(
        !node_refs.iter().any(|r| r == "Ghost"),
        "Node must not $ref an unmodeled class"
    );
}

#[test]
fn closed_world_rejects_incomplete_typed_node() {
    // A class with a required property: a node typed meta:Thing that is
    // missing meta:req must (structurally) be funnelled through Thing's
    // `then` and fail Thing's `required` — i.e. the discrimination exists and
    // Thing actually requires meta:req.
    let c = compile_ttl(
        r"
        meta:ThingShape a sh:NodeShape ;
            sh:targetClass meta:Thing ;
            sh:property [ sh:path meta:req ; sh:minCount 1 ; sh:maxCount 1 ; sh:datatype xsd:string ] .
        ",
    );
    let schema = schema_of(&c);

    // The discriminated Node schema exists.
    let node = def(&schema, "Node");
    assert!(node.is_object(), "expected a $defs/Node schema");

    // Node carries permissive @id/@type/@annotation.
    assert!(node["properties"]["@id"].is_object());
    assert!(node["properties"]["@type"].is_object());
    assert_eq!(
        node["properties"]["@annotation"]["$ref"],
        json!("#/$defs/Annotation")
    );

    // It carries an allOf conditional list.
    let conds = node["allOf"].as_array().expect("Node.allOf array");

    // Find the conditional whose `then` is the Thing ref.
    let thing_cond = conds
        .iter()
        .find(|c| c["then"]["$ref"] == json!("#/$defs/Thing"))
        .expect("a conditional whose then $refs #/$defs/Thing");

    // Its `if` requires @type and matches @type == "meta:Thing" both as a
    // bare const and as an array `contains`.
    let if_clause = &thing_cond["if"];
    assert_eq!(if_clause["required"], json!(["@type"]));
    let type_alts = if_clause["properties"]["@type"]["anyOf"]
        .as_array()
        .expect("@type discrimination anyOf");
    assert!(
        type_alts.iter().any(|a| a["const"] == json!("meta:Thing")),
        "expected a bare const meta:Thing branch, got {type_alts:?}"
    );
    assert!(
        type_alts
            .iter()
            .any(|a| a["type"] == json!("array") && a["contains"]["const"] == json!("meta:Thing")),
        "expected an array-contains meta:Thing branch, got {type_alts:?}"
    );

    // And Thing actually requires meta:req — so an incomplete node IS
    // rejected once routed through Thing's `then`.
    let thing = def(&schema, "Thing");
    let required = thing["required"].as_array().expect("Thing.required array");
    assert!(
        required.iter().any(|v| v == "meta:req"),
        "Thing must require meta:req, got {required:?}"
    );

    // Thing itself must NOT require @type (discrimination lives in Node).
    assert!(
        !required.iter().any(|v| v == "@type"),
        "per-class def must not require @type"
    );

    // The root envelope routes every node through Node.
    assert_eq!(
        schema["properties"]["@graph"]["items"]["$ref"],
        json!("#/$defs/Node")
    );
    let root_anyof = schema["anyOf"].as_array().expect("root anyOf");
    assert!(
        root_anyof
            .iter()
            .any(|b| b["$ref"] == json!("#/$defs/Node")),
        "bare-node root alternative must $ref Node"
    );
}

#[test]
fn test_determinism_byte_stable() {
    let body = r"
        meta:PersonShape a sh:NodeShape ;
            sh:targetClass meta:Person ;
            sh:property [ sh:path meta:name ; sh:minCount 1 ; sh:datatype xsd:string ] ;
            sh:property [ sh:path meta:age ; sh:maxCount 1 ; sh:datatype xsd:integer ] .
    ";
    let a = compile_ttl(body);
    let b = compile_ttl(body);
    assert_eq!(
        a.schema_json, b.schema_json,
        "schema output must be byte-stable"
    );
    assert_eq!(
        a.openapi_json, b.openapi_json,
        "openapi output must be byte-stable"
    );
    // pretty-printed (2-space) + trailing newline
    assert!(a.schema_json.ends_with("}\n"));
    assert!(a.schema_json.contains("\n  \""), "expected 2-space indent");
}

// ── Value-vocabulary enum $def projection ────────────────────────────────

/// The marker IRI a shapes document / consumer would declare for value
/// vocabularies. Caller-supplied; nothing is minted in library code.
const MARKER: &str = "https://blackcatinformatics.ca/logic/AbstractIndividualType";

/// Compile `body` (prefixed) WITH the value-vocabulary projection active
/// (marker = [`MARKER`], ontology = the same parsed dataset). The `logic:`
/// prefix (the fixture's non-primary vocabulary namespace) is declared here so
/// bodies can use `logic:` terms directly.
fn compile_vocab(body: &str) -> CompiledSchema {
    let compiled = try_compile_vocab(body).expect("schema compilation");
    let openapi = purrdf_lex::json::read(&compiled.openapi_json).expect("OpenAPI JSON");
    assert_local_reference_closure(&openapi);
    assert_surface_equivalence(
        &schema_of(&compiled)["$defs"],
        &openapi["components"]["schemas"],
    );
    compiled
}

fn try_compile_vocab(body: &str) -> Result<CompiledSchema, SchemaCompileError> {
    let ttl = format!("{PREFIXES}@prefix logic: <https://blackcatinformatics.ca/logic/> .\n{body}");
    let dataset = crate::text_ingest::parse_turtle_to_dataset(&ttl, None).expect("Turtle parse");
    let shapes = from_dataset(&dataset).expect("shape parse");
    let vocab = ValueVocab::new(MARKER);
    let projection = ValueVocabProjection {
        vocab: &vocab,
        ontology: dataset.as_ref(),
    };
    compile_with_value_vocab(&shapes, &fixture_ns(), Some(&projection))
}

#[test]
fn value_vocab_standalone_enum_def_even_when_unreferenced() {
    // A marked class with NO referencing property still projects a
    // `{Local}Enum` $def whose members are its sorted `{"@id":iri}` individuals.
    let schema = schema_of(&compile_vocab(
        r"
        logic:TermStability a logic:AbstractIndividualType .
        logic:stable       a logic:TermStability .
        logic:experimental a logic:TermStability .
        logic:deprecated   a logic:TermStability .
    ",
    ));
    assert_eq!(
        def(&schema, "TermStabilityEnum")["enum"],
        json!([
            { "@id": "https://blackcatinformatics.ca/logic/deprecated" },
            { "@id": "https://blackcatinformatics.ca/logic/experimental" },
            { "@id": "https://blackcatinformatics.ca/logic/stable" },
        ]),
        "members are the sorted individuals, encoded as {{\"@id\":iri}} objects"
    );
}

#[test]
fn value_vocab_enum_is_load_bearing_with_parallel_metadata_arrays() {
    // E1/E2: the `enum` keyword is ALWAYS present (never oneOf/const); member
    // symbol names ride `x-enum-varnames` and docs ride `x-enum-descriptions`,
    // aligned index-for-index to the sorted `enum` (rdfs:comment wins over label).
    let schema = schema_of(&compile_vocab(
        r#"
        logic:TermStability a logic:AbstractIndividualType .
        logic:stable       a logic:TermStability ; rdfs:label "Stable label" ; rdfs:comment "A stable term." .
        logic:experimental a logic:TermStability ; rdfs:comment "Experimental term." .
        logic:deprecated   a logic:TermStability .
    "#,
    ));
    let enum_def = def(&schema, "TermStabilityEnum");
    assert!(
        enum_def["enum"].is_array(),
        "the `enum` keyword is load-bearing"
    );
    assert!(
        enum_def.get("oneOf").is_none() && enum_def.get("const").is_none(),
        "a value-vocabulary $def never emits oneOf/const"
    );
    assert_eq!(
        enum_def["x-enum-varnames"],
        json!(["deprecated", "experimental", "stable"]),
        "varnames = sorted member local names, aligned to the enum"
    );
    assert_eq!(
        enum_def["x-enum-descriptions"],
        json!(["", "Experimental term.", "A stable term."]),
        "descriptions parallel to enum; comment wins over label; empty where absent"
    );
}

#[test]
fn value_vocab_metadata_free_omits_descriptions() {
    // A vocabulary whose members carry no doc emits `enum` + `x-enum-varnames`
    // but NO `x-enum-descriptions` (no empty parallel array).
    let schema = schema_of(&compile_vocab(
        r"
        logic:Color a logic:AbstractIndividualType .
        logic:red   a logic:Color .
        logic:green a logic:Color .
    ",
    ));
    let enum_def = def(&schema, "ColorEnum");
    assert!(enum_def["enum"].is_array());
    assert!(enum_def["x-enum-varnames"].is_array());
    assert!(
        enum_def.get("x-enum-descriptions").is_none(),
        "no descriptions array when no member has a doc"
    );
}

#[test]
fn value_vocab_enum_def_appears_in_both_surfaces() {
    // The enum $def (with its x-enum-* arrays) mirrors identically into the
    // OpenAPI `components/schemas` surface.
    let compiled = compile_vocab(
        r#"
        logic:Color a logic:AbstractIndividualType .
        logic:red   a logic:Color ; rdfs:comment "Red." .
        logic:green a logic:Color .
    "#,
    );
    let schema = schema_of(&compiled);
    let openapi: Value =
        purrdf_lex::json::read(&compiled.openapi_json).expect("openapi is valid JSON");
    assert_eq!(
        schema["$defs"]["ColorEnum"], openapi["components"]["schemas"]["ColorEnum"],
        "the enum $def is byte-identical across JSON Schema $defs and OpenAPI components/schemas"
    );
}

#[test]
fn value_vocab_output_is_byte_deterministic() {
    let body = r#"
        logic:TermStability a logic:AbstractIndividualType .
        logic:stable       a logic:TermStability ; rdfs:comment "Stable." .
        logic:deprecated   a logic:TermStability .
    "#;
    let a = compile_vocab(body);
    let b = compile_vocab(body);
    assert_eq!(
        a.schema_json, b.schema_json,
        "schema output must be byte-stable"
    );
    assert_eq!(
        a.openapi_json, b.openapi_json,
        "openapi output must be byte-stable"
    );
}

#[test]
fn value_vocab_description_selection_is_load_order_independent() {
    // A member with MULTIPLE rdfs:comment values, presented in two DIFFERENT
    // triple orders, yields the SAME (canonically-first) description — proving
    // sort-then-pick, not iteration-first.
    let order_a = compile_vocab(
        r#"
        logic:Color a logic:AbstractIndividualType .
        logic:red   a logic:Color ; rdfs:comment "Zeta" ; rdfs:comment "Alpha" .
    "#,
    );
    let order_b = compile_vocab(
        r#"
        logic:Color a logic:AbstractIndividualType .
        logic:red   a logic:Color ; rdfs:comment "Alpha" ; rdfs:comment "Zeta" .
    "#,
    );
    let desc_a = schema_of(&order_a)["$defs"]["ColorEnum"]["x-enum-descriptions"][0].clone();
    let desc_b = schema_of(&order_b)["$defs"]["ColorEnum"]["x-enum-descriptions"][0].clone();
    assert_eq!(
        desc_a,
        json!("Alpha"),
        "picks the canonically-first comment"
    );
    assert_eq!(desc_a, desc_b, "selection is independent of triple order");
}

#[test]
fn value_vocab_none_and_zero_match_equal_plain_compile() {
    // None == compile(); AND a marker that matches zero classes == compile()
    // (the realistic misconfiguration — wrong marker IRI — must not perturb output).
    let ttl = format!(
        "{PREFIXES}@prefix logic: <https://blackcatinformatics.ca/logic/> .\n{}",
        r"
        meta:CatShape a sh:NodeShape ;
            sh:targetClass meta:Cat ;
            sh:property [ sh:path meta:name ; sh:minCount 1 ] .
        logic:TermStability a logic:AbstractIndividualType .
        logic:stable a logic:TermStability .
    "
    );
    let dataset = crate::text_ingest::parse_turtle_to_dataset(&ttl, None).expect("Turtle parse");
    let shapes = from_dataset(&dataset).expect("shape parse");
    let plain = compile(&shapes, &fixture_ns()).expect("schema compilation");
    let none = compile_with_value_vocab(&shapes, &fixture_ns(), None).expect("schema compilation");
    assert_eq!(
        plain.schema_json, none.schema_json,
        "None must equal compile()"
    );
    assert_eq!(plain.openapi_json, none.openapi_json);

    let vocab = ValueVocab::new("https://example.org/meta/NoSuchMarker");
    let proj = ValueVocabProjection {
        vocab: &vocab,
        ontology: dataset.as_ref(),
    };
    let zero =
        compile_with_value_vocab(&shapes, &fixture_ns(), Some(&proj)).expect("schema compilation");
    assert_eq!(
        plain.schema_json, zero.schema_json,
        "a marker matching zero classes must equal compile()"
    );
}

#[test]
fn value_vocab_empty_records_loss_and_empty_enum() {
    let compiled = compile_vocab(
        r"
        logic:Empty a logic:AbstractIndividualType .
    ",
    );
    assert_eq!(
        schema_of(&compiled)["$defs"]["EmptyEnum"]["enum"],
        json!([]),
        "an empty vocabulary emits an empty enum"
    );
    assert!(
        has_loss(
            &compiled.losses,
            "value-vocabulary",
            "<https://blackcatinformatics.ca/logic/Empty>"
        ),
        "an empty vocabulary is recorded as a loss, not silently dropped, got {:?}",
        compiled.losses
    );
}

#[test]
fn value_vocab_blank_node_member_is_dropped_with_loss() {
    let compiled = compile_vocab(
        r"
        logic:HasBlank a logic:AbstractIndividualType .
        logic:named a logic:HasBlank .
        [] a logic:HasBlank .
    ",
    );
    assert_eq!(
        schema_of(&compiled)["$defs"]["HasBlankEnum"]["enum"],
        json!([{ "@id": "https://blackcatinformatics.ca/logic/named" }]),
        "the named member survives; the blank-node member is dropped"
    );
    assert!(
        has_loss(
            &compiled.losses,
            "value-vocabulary member",
            "<https://blackcatinformatics.ca/logic/HasBlank>"
        ),
        "the dropped blank-node member is recorded as a loss, got {:?}",
        compiled.losses
    );
}

#[test]
fn value_vocab_local_name_twins_hard_fail() {
    // Two vocab classes with the same local name in different declared
    // namespaces both key to `ColorEnum` — the collision guard must reject it.
    let result = try_compile_vocab(
        r"
        meta:Color  a logic:AbstractIndividualType .
        logic:Color a logic:AbstractIndividualType .
    ",
    );
    assert!(matches!(
        result,
        Err(SchemaCompileError::DefinitionCollision { .. })
    ));
}

#[test]
fn value_vocab_undeclared_namespace_class_hard_fails() {
    // A vocab class in a namespace the Namespaces table does not declare has
    // no prefix CURIE to key its `{Local}Enum` $def / members by.
    let result = try_compile_vocab(
        r"
        @prefix und: <https://undeclared.example/> .
        und:Foo a logic:AbstractIndividualType .
        und:bar a und:Foo .
    ",
    );
    assert!(matches!(result, Err(SchemaCompileError::Namespace { .. })));
}

#[test]
fn value_vocab_enum_key_class_def_key_clash_hard_fails() {
    // A vocab class `logic:Color` enum-keys to `ColorEnum`, which is the SAME
    // `$def` key a primary-namespace target class `meta:ColorEnum` receives
    // (local-name keyed) — the enum-key-vs-class-key clash guard must reject
    // it, distinct from both the twins guard and the undeclared-namespace
    // guard (both `logic:` and `meta:` are declared namespaces here).
    let result = try_compile_vocab(
        r"
        logic:Color a logic:AbstractIndividualType .
        logic:red   a logic:Color .

        meta:ColorEnumShape a sh:NodeShape ;
            sh:targetClass meta:ColorEnum ;
            sh:property [ sh:path meta:name ; sh:minCount 1 ] .
    ",
    );
    assert!(matches!(
        result,
        Err(SchemaCompileError::DefinitionCollision { .. })
    ));
}

#[test]
fn ontology_request_returns_typed_value_vocab_key_errors_in_both_modes() {
    const MARKER_IRI: &str = "https://example.org/marker/AbstractIndividualType";

    let shapes_dataset =
        crate::text_ingest::parse_turtle_to_dataset(PREFIXES, None).expect("empty shapes Turtle");
    let shapes = from_dataset(&shapes_dataset).expect("empty shapes graph");
    let vocab = ValueVocab::new(MARKER_IRI);

    let unknown = crate::text_ingest::parse_turtle_to_dataset(
        &format!(
            "{PREFIXES}
         @prefix marker: <https://example.org/marker/> .
         @prefix und: <https://undeclared.example/> .
         und:Color a marker:AbstractIndividualType ."
        ),
        None,
    )
    .expect("unknown-namespace vocabulary Turtle");
    let unknown_projection = ValueVocabProjection {
        vocab: &vocab,
        ontology: unknown.as_ref(),
    };
    for mode in [
        SchemaSurfaceMode::ShapedOnly,
        SchemaSurfaceMode::OntologyComplete,
    ] {
        let error = compile_schema(
            &SchemaCompileRequest::from_value_vocab_projection(
                &shapes,
                &fixture_ns(),
                &unknown_projection,
                mode,
            ),
            &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
        )
        .expect_err("unknown vocabulary namespace must be typed");
        assert!(matches!(
            error,
            SchemaCompileError::Namespace { iri, .. }
                if iri == "https://undeclared.example/Color"
        ));
    }

    let collision = crate::text_ingest::parse_turtle_to_dataset(
        &format!(
            "{PREFIXES}
         @prefix marker: <https://example.org/marker/> .
         @prefix aux: <https://example.org/aux/> .
         meta:Color a marker:AbstractIndividualType .
         aux:Color a marker:AbstractIndividualType ."
        ),
        None,
    )
    .expect("colliding vocabulary Turtle");
    let collision_namespaces = Namespaces::new(
        "meta",
        &[
            ("meta".to_owned(), "https://example.org/meta/".to_owned()),
            ("aux".to_owned(), "https://example.org/aux/".to_owned()),
        ],
    )
    .expect("collision namespace config");
    let collision_projection = ValueVocabProjection {
        vocab: &vocab,
        ontology: collision.as_ref(),
    };
    for mode in [
        SchemaSurfaceMode::ShapedOnly,
        SchemaSurfaceMode::OntologyComplete,
    ] {
        let error = compile_schema(
            &SchemaCompileRequest::from_value_vocab_projection(
                &shapes,
                &collision_namespaces,
                &collision_projection,
                mode,
            ),
            &mut purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None),
        )
        .expect_err("colliding vocabulary keys must be typed");
        assert!(matches!(
            error,
            SchemaCompileError::DefinitionCollision { key, .. } if key == "ColorEnum"
        ));
    }
}

// ── Referencing $ref (Task 3) ────────────────────────────────────────────

/// Compile with a SEPARATE ontology dataset and shapes dataset (both `logic:`
/// declared), so a `rdfs:range` declared shapes-side but absent ontology-side
/// still resolves via the union scan.
fn compile_split(ontology_body: &str, shapes_body: &str) -> CompiledSchema {
    let logic = "@prefix logic: <https://blackcatinformatics.ca/logic/> .\n";
    let onto = crate::text_ingest::parse_turtle_to_dataset(
        &format!("{PREFIXES}{logic}{ontology_body}"),
        None,
    )
    .expect("ontology Turtle parse");
    let shapes_ds = crate::text_ingest::parse_turtle_to_dataset(
        &format!("{PREFIXES}{logic}{shapes_body}"),
        None,
    )
    .expect("shapes Turtle parse");
    let shapes = from_dataset(&shapes_ds).expect("shape parse");
    let vocab = ValueVocab::new(MARKER);
    let projection = ValueVocabProjection {
        vocab: &vocab,
        ontology: onto.as_ref(),
    };
    let compiled = compile_with_value_vocab(&shapes, &fixture_ns(), Some(&projection))
        .expect("schema compilation");
    let openapi = purrdf_lex::json::read(&compiled.openapi_json).expect("OpenAPI JSON");
    assert_local_reference_closure(&openapi);
    assert_surface_equivalence(
        &schema_of(&compiled)["$defs"],
        &openapi["components"]["schemas"],
    );
    compiled
}

const STABILITY_VOCAB: &str = r"
    logic:TermStability a logic:AbstractIndividualType .
    logic:stable     a logic:TermStability .
    logic:deprecated a logic:TermStability .
";

#[test]
fn value_vocab_sh_class_single_emits_scalar_ref() {
    // sh:class → vocab, maxCount 1 ⇒ a bare scalar $ref to the enum $def.
    let schema = schema_of(&compile_vocab(&format!(
        "{STABILITY_VOCAB}
        meta:TermShape a sh:NodeShape ;
            sh:targetClass meta:Term ;
            sh:property [ sh:path meta:stability ; sh:class logic:TermStability ; sh:maxCount 1 ] ."
    )));
    assert_eq!(
        def(&schema, "Term")["properties"]["meta:stability"],
        json!({ "$ref": "#/$defs/TermStabilityEnum" }),
        "single-valued vocab property is a scalar $ref"
    );
    assert_no_dangling_defs_refs(&schema);
}

#[test]
fn value_vocab_sh_class_multi_wraps_ref_in_array() {
    // Multi-valued ⇒ anyOf[scalar $ref, array-of-$ref], cardinality preserved.
    let schema = schema_of(&compile_vocab(&format!(
        "{STABILITY_VOCAB}
        meta:TermShape a sh:NodeShape ;
            sh:targetClass meta:Term ;
            sh:property [ sh:path meta:stability ; sh:class logic:TermStability ] ."
    )));
    let prop = &def(&schema, "Term")["properties"]["meta:stability"];
    let alts = prop["anyOf"]
        .as_array()
        .expect("multi-valued property is anyOf");
    assert!(
        alts.contains(&json!({ "$ref": "#/$defs/TermStabilityEnum" })),
        "the bare scalar $ref is one alternative"
    );
    assert!(
        alts.iter().any(|a| a["type"] == json!("array")
            && a["items"] == json!({ "$ref": "#/$defs/TermStabilityEnum" })),
        "the array form wraps the same $ref in items"
    );
    assert_no_dangling_defs_refs(&schema);
}

#[test]
fn value_vocab_rdfs_range_open_property_emits_ref() {
    // A property with NO sh:class but a vocab rdfs:range ⇒ enum $ref.
    let schema = schema_of(&compile_vocab(&format!(
        "{STABILITY_VOCAB}
        meta:stability rdfs:range logic:TermStability .
        meta:TermShape a sh:NodeShape ;
            sh:targetClass meta:Term ;
            sh:property [ sh:path meta:stability ; sh:maxCount 1 ] ."
    )));
    assert_eq!(
        def(&schema, "Term")["properties"]["meta:stability"],
        json!({ "$ref": "#/$defs/TermStabilityEnum" }),
        "an open (no sh:class) property with a vocab range resolves to the enum $ref"
    );
    assert_no_dangling_defs_refs(&schema);
}

#[test]
fn value_vocab_rdfs_range_declared_shapes_side_still_resolves() {
    // The rdfs:range lives ONLY in the shapes dataset (not the ontology one);
    // the union scan must still find it.
    let schema = schema_of(&compile_split(
        STABILITY_VOCAB,
        r"
        meta:stability rdfs:range logic:TermStability .
        meta:TermShape a sh:NodeShape ;
            sh:targetClass meta:Term ;
            sh:property [ sh:path meta:stability ; sh:maxCount 1 ] .",
    ));
    assert_eq!(
        def(&schema, "Term")["properties"]["meta:stability"],
        json!({ "$ref": "#/$defs/TermStabilityEnum" }),
        "a shapes-side rdfs:range resolves via the ontology∪shapes union scan"
    );
}

#[test]
fn value_vocab_multi_range_is_conjunctive_and_deterministic() {
    // Multiple rdfs:range axioms are a conjunction, retained in stable
    // class-IRI order rather than reduced to one lexical winner.
    let forward = schema_of(&compile_vocab(
        r"
        logic:Alpha a logic:AbstractIndividualType .
        logic:a1    a logic:Alpha .
        logic:Beta  a logic:AbstractIndividualType .
        logic:b1    a logic:Beta .
        meta:choice rdfs:range logic:Alpha, logic:Beta .
        meta:ThingShape a sh:NodeShape ;
            sh:targetClass meta:Thing ;
            sh:property [ sh:path meta:choice ; sh:maxCount 1 ] .
    ",
    ));
    assert_eq!(
        def(&forward, "Thing")["properties"]["meta:choice"],
        json!({
            "allOf": [
                { "$ref": "#/$defs/AlphaEnum" },
                { "$ref": "#/$defs/BetaEnum" }
            ]
        }),
        "both declared ranges remain load-bearing"
    );

    // Reversed triple order (Beta declared before Alpha) must yield the
    // IDENTICAL winner — the tiebreak is by value, not by scan order.
    let reversed = schema_of(&compile_vocab(
        r"
        logic:Beta  a logic:AbstractIndividualType .
        logic:b1    a logic:Beta .
        logic:Alpha a logic:AbstractIndividualType .
        logic:a1    a logic:Alpha .
        meta:choice rdfs:range logic:Beta, logic:Alpha .
        meta:ThingShape a sh:NodeShape ;
            sh:targetClass meta:Thing ;
            sh:property [ sh:path meta:choice ; sh:maxCount 1 ] .
    ",
    ));
    assert_eq!(
        def(&reversed, "Thing")["properties"]["meta:choice"],
        def(&forward, "Thing")["properties"]["meta:choice"],
        "the conjunctive range order is independent of triple load order"
    );
}

#[test]
fn value_vocab_sh_class_wins_over_conflicting_range() {
    // E4 precedence: a non-vocab sh:class coexisting with a vocab rdfs:range
    // keeps the sh:class behavior and records a conflict loss (no enum $ref).
    let compiled = compile_vocab(&format!(
        "{STABILITY_VOCAB}
        meta:stability rdfs:range logic:TermStability .
        meta:TermShape a sh:NodeShape ;
            sh:targetClass meta:Term ;
            sh:property [ sh:path meta:stability ; sh:class meta:OtherNode ; sh:maxCount 1 ] ."
    ));
    let schema = schema_of(&compiled);
    let prop = def(&schema, "Term")["properties"]["meta:stability"].to_string();
    assert!(
        !prop.contains("TermStabilityEnum"),
        "an explicit sh:class wins; the range enum $ref is suppressed"
    );
    assert!(
        has_loss(
            &compiled.losses,
            "rdfs:range",
            "<https://example.org/meta/TermShape>"
        ),
        "the class/range conflict must be recorded as a loss on TermShape, got {:?}",
        compiled.losses
    );
    assert!(
        compiled
            .losses
            .entries()
            .iter()
            .any(|e| e.code == "rdfs:range" && e.note.contains("sh:class wins")),
        "the recorded rdfs:range loss must note that sh:class wins, got {:?}",
        compiled.losses
    );
    assert_no_dangling_defs_refs(&schema);
}

// ── Acceptance proofs (Task 4): round-trip + open-validator decoupling ────

/// The `meta:` term IRI for a fixture instance subject.
fn meta_term(local: &str) -> Term {
    Term::NamedNode(NamedNode::from(
        format!("https://example.org/meta/{local}").as_str(),
    ))
}

#[test]
fn value_vocab_projected_instance_round_trips_through_enum() {
    // Encoding AC: a projected instance carrying an ANCHOR individual validates
    // against the compiled enum $ref (both metadata-free and metadata-bearing —
    // the x-enum-* arrays are annotations and must not affect validation); a
    // NON-anchor value is rejected. This proves members use the {"@id":iri}
    // encoding (not bare strings) on the real projector + validator surfaces.
    for member_meta in ["", r#"; rdfs:comment "A stable term.""#] {
        let compiled = compile_vocab(&format!(
            "logic:TermStability a logic:AbstractIndividualType .
            logic:stable     a logic:TermStability {member_meta} .
            logic:deprecated a logic:TermStability .
            meta:TermShape a sh:NodeShape ;
                sh:targetClass meta:Term ;
                sh:property [ sh:path meta:stability ; sh:class logic:TermStability ; sh:maxCount 1 ] .
            meta:anchor    a meta:Term ; meta:stability logic:stable .
            meta:offanchor a meta:Term ; meta:stability logic:bogus ."
        ));
        // Re-parse the same document to project instances from it.
        let ttl = format!(
            "{PREFIXES}@prefix logic: <https://blackcatinformatics.ca/logic/> .\n\
             logic:TermStability a logic:AbstractIndividualType .\n\
             logic:stable a logic:TermStability {member_meta} .\n\
             meta:anchor a meta:Term ; meta:stability logic:stable .\n\
             meta:offanchor a meta:Term ; meta:stability logic:bogus ."
        );
        let dataset = crate::text_ingest::parse_turtle_to_dataset(&ttl, None).expect("parse");
        let anchor =
            crate::instance::project_subject(&dataset, &fixture_ns(), &meta_term("anchor"));
        let off =
            crate::instance::project_subject(&dataset, &fixture_ns(), &meta_term("offanchor"));
        assert!(
            validates(&compiled.schema_json, &anchor),
            "anchor instance must validate (member_meta={member_meta:?}); projected = {anchor}"
        );
        assert!(
            !validates(&compiled.schema_json, &off),
            "a non-anchor value must be rejected by the enum $ref"
        );
    }
}

#[test]
fn value_vocab_projection_leaves_the_live_validator_open() {
    // On an rdfs:range-associated OPEN property (no sh:class), a non-anchor
    // IRI value CONFORMS to the live SHACL validator, yet its projection is
    // REJECTED by the closed enum schema — proving the projection never closes
    // the validator. Also pins that no sh:in was injected into the shape IR.
    let ttl = format!(
        "{PREFIXES}@prefix logic: <https://blackcatinformatics.ca/logic/> .\n\
         logic:TermStability a logic:AbstractIndividualType .\n\
         logic:stable a logic:TermStability .\n\
         meta:stability rdfs:range logic:TermStability .\n\
         meta:TermShape a sh:NodeShape ;\n\
             sh:targetClass meta:Term ;\n\
             sh:property [ sh:path meta:stability ; sh:maxCount 1 ] .\n\
         meta:t1 a meta:Term ; meta:stability logic:bogus ."
    );
    let dataset = crate::text_ingest::parse_turtle_to_dataset(&ttl, None).expect("parse");
    let shapes = from_dataset(&dataset).expect("shapes");

    // No sh:in was introduced anywhere in the validating shape IR.
    let has_sh_in = shapes.node_shapes.iter().any(|s| {
        s.property_shapes.iter().any(|ps| {
            ps.constraints
                .iter()
                .any(|c| matches!(c, Constraint::In(_)))
        })
    });
    assert!(
        !has_sh_in,
        "the projection must not inject sh:in into the shape set"
    );

    // The live SHACL validator conforms the non-anchor value (open world).
    let report =
        crate::engine::validate_dataset(dataset.as_ref(), &shapes).expect("validation runs");
    assert!(
        report.conforms,
        "the open property conforms a non-anchor value in the live validator"
    );

    // The SAME value is rejected by the closed enum projection.
    let vocab = ValueVocab::new(MARKER);
    let proj = ValueVocabProjection {
        vocab: &vocab,
        ontology: dataset.as_ref(),
    };
    let compiled =
        compile_with_value_vocab(&shapes, &fixture_ns(), Some(&proj)).expect("schema compilation");
    let node = crate::instance::project_subject(&dataset, &fixture_ns(), &meta_term("t1"));
    assert!(
        !validates(&compiled.schema_json, &node),
        "the projection is closed: the non-anchor value fails the enum $ref"
    );
}
