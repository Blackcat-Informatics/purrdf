// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Rust resource models from SHACL, and SHACL from a Rust resource mapping.
//!
//! Three contracts are held here. The emitted Rust source is byte-stable and
//! independent of the order of the caller's decisions. Every refusal of the
//! generator and of the shape emitter fails on the invalid input and succeeds
//! on its nearest valid neighbour. Refusals are identified through the
//! structured error inspection, never through rendered text.

use purrdf_core::{RdfDataset, RdfDatasetBuilder};
use purrdf_hash::error::{ErrorValue, ErrorVisitor, StructuredError};
use purrdf_rdf::resource::{Cardinality, Field, Mapping, ValueKind};
use purrdf_shapes::engine::parse_shapes;
use purrdf_shapes::json_schema::{Namespaces, SchemaCompileRequest, SchemaSurfaceMode};
use purrdf_shapes::rust_model::{
    ModelChoice, Representation, ResourceShapeBinding, RustModelError, compile_rust_models,
    emit_resource_shapes,
};
use purrdf_shapes::shapes::{Constraint, NodeKindValue, Path};
use purrdf_shapes::term::NamedNode;
use purrdf_xsd::XsdDatatype;

const BOOK: &str = "https://example.org/Book";
const PERSON: &str = "https://example.org/Person";
const RANK: &str = "https://example.org/rank";
const LIMIT: &str = "https://example.org/limit";
const AUTHOR: &str = "https://example.org/author";
const NAME: &str = "https://example.org/name";
const BOOK_SHAPE: &str = "https://example.org/BookShape";
const RANK_SHAPE: &str = "https://example.org/RankShape";
const LIMIT_SHAPE: &str = "https://example.org/LimitShape";

/// The stable code and reason of a refusal, read through error inspection.
#[derive(Default)]
struct Refusal<'a> {
    code: &'static str,
    reason: Option<&'a str>,
}

impl<'a> ErrorVisitor<'a> for Refusal<'a> {
    fn variant(&mut self, code: &'static str) {
        if self.code.is_empty() {
            self.code = code;
        }
    }

    fn value(&mut self, name: Option<&'static str>, value: ErrorValue<'a>) {
        if let (Some("reason"), ErrorValue::Text(reason)) = (name, value) {
            self.reason = Some(reason);
        }
    }

    fn begin_list(&mut self, _: Option<&'static str>, _: usize) {}
    fn end_list(&mut self) {}
    fn begin_record(&mut self, _: Option<&'static str>, _: &'static str) {}
    fn end_record(&mut self) {}
}

fn refusal(error: &RustModelError) -> (&'static str, Option<&str>) {
    let mut found = Refusal::default();
    error.visit(&mut found);
    (found.code, found.reason)
}

/// Assert that `rejected` fails with `code` and `reason`, and that `accepted`
/// succeeds.
fn assert_pair<T>(
    label: &str,
    code: &str,
    reason: &str,
    rejected: Result<T, RustModelError>,
    accepted: Result<T, RustModelError>,
) {
    match rejected {
        Ok(_) => panic!("{label}: the invalid input was accepted"),
        Err(error) => assert_eq!(
            refusal(&error),
            (code_static(code), Some(reason)),
            "{label}: wrong refusal"
        ),
    }
    if let Err(error) = accepted {
        panic!(
            "{label}: the valid neighbour was refused: {:?}",
            refusal(&error)
        );
    }
}

fn code_static(code: &str) -> &'static str {
    match code {
        "binding" => "shacl-rust-model-binding",
        "representation" => "shacl-rust-model-representation",
        other => panic!("unknown refusal family {other}"),
    }
}

// ---------------------------------------------------------------------------
// Emitting SHACL from a Rust mapping
// ---------------------------------------------------------------------------

/// One-field mapping emitted with the given node shape, shape and constraints.
fn emit_one(
    cardinality: Cardinality,
    value: ValueKind<'_>,
    node_shape: &str,
    shape: &str,
    constraints: &[Constraint],
) -> Result<std::sync::Arc<RdfDataset>, RustModelError> {
    let fields = [Field {
        name: "rank",
        predicate: RANK,
        cardinality,
        value,
    }];
    let mapping = Mapping::new(BOOK, &fields).expect("a valid mapping");
    emit_resource_shapes(
        &mapping,
        node_shape,
        &[ResourceShapeBinding {
            field: "rank",
            shape,
            constraints,
        }],
    )
}

fn integer() -> ValueKind<'static> {
    Field::literal::<i128>("rank", RANK, Cardinality::Scalar, XsdDatatype::Integer).value
}

fn reference() -> ValueKind<'static> {
    ValueKind::Reference { class: PERSON }
}

fn emit_constrained(
    cardinality: Cardinality,
    value: ValueKind<'_>,
    constraints: &[Constraint],
) -> Result<std::sync::Arc<RdfDataset>, RustModelError> {
    emit_one(cardinality, value, BOOK_SHAPE, RANK_SHAPE, constraints)
}

const BINDING: &str = "binding";

/// Shape identities, field and shape bookkeeping.
#[test]
fn emission_refuses_invalid_shape_identities_and_bindings() {
    let scalar = Cardinality::Scalar;
    assert_pair(
        "relative node shape",
        BINDING,
        "shape identity must be an absolute IRI",
        emit_one(scalar, integer(), "BookShape", RANK_SHAPE, &[]),
        emit_one(scalar, integer(), BOOK_SHAPE, RANK_SHAPE, &[]),
    );
    assert_pair(
        "relative property shape",
        BINDING,
        "shape identity must be an absolute IRI",
        emit_one(scalar, integer(), BOOK_SHAPE, "RankShape", &[]),
        emit_one(scalar, integer(), BOOK_SHAPE, RANK_SHAPE, &[]),
    );
    assert_pair(
        "property shape reusing the node shape",
        BINDING,
        "duplicate field or shape identity",
        emit_one(scalar, integer(), BOOK_SHAPE, BOOK_SHAPE, &[]),
        emit_one(scalar, integer(), BOOK_SHAPE, RANK_SHAPE, &[]),
    );

    let fields = [
        Field::literal::<i128>("rank", RANK, Cardinality::Scalar, XsdDatatype::Integer),
        Field::literal::<i128>("limit", LIMIT, Cardinality::Scalar, XsdDatatype::Integer),
    ];
    let mapping = Mapping::new(BOOK, &fields).expect("a valid mapping");
    let bind = |field, shape| ResourceShapeBinding {
        field,
        shape,
        constraints: &[],
    };
    let emit = |bindings: &[ResourceShapeBinding<'_>]| {
        emit_resource_shapes(&mapping, BOOK_SHAPE, bindings)
    };
    let complete = || emit(&[bind("rank", RANK_SHAPE), bind("limit", LIMIT_SHAPE)]);
    assert_pair(
        "two bindings sharing one shape",
        BINDING,
        "duplicate field or shape identity",
        emit(&[bind("rank", RANK_SHAPE), bind("limit", RANK_SHAPE)]),
        complete(),
    );
    assert_pair(
        "one field bound twice",
        BINDING,
        "duplicate field or shape identity",
        emit(&[bind("rank", RANK_SHAPE), bind("rank", LIMIT_SHAPE)]),
        complete(),
    );
    assert_pair(
        "a field without a binding",
        BINDING,
        "one shape identity per mapped field is required",
        emit(&[bind("rank", RANK_SHAPE)]),
        complete(),
    );
    assert_pair(
        "a binding naming no mapped field",
        BINDING,
        "the mapped field has no shape identity",
        emit(&[bind("rank", RANK_SHAPE), bind("other", LIMIT_SHAPE)]),
        complete(),
    );
}

/// Count bounds are checked against the Rust storage's own cardinality.
#[test]
fn emission_refuses_counts_the_storage_cannot_honor() {
    let integer = integer;
    let scalar =
        |constraints: &[Constraint]| emit_constrained(Cardinality::Scalar, integer(), constraints);
    let optional = |constraints: &[Constraint]| {
        emit_constrained(Cardinality::Optional, integer(), constraints)
    };
    let set =
        |constraints: &[Constraint]| emit_constrained(Cardinality::Set, integer(), constraints);

    assert_pair(
        "list cardinality",
        BINDING,
        "RDF list validity is not a direct property constraint",
        emit_constrained(Cardinality::List, integer(), &[]),
        emit_constrained(Cardinality::Set, integer(), &[]),
    );
    assert_pair(
        "a scalar admitting no value",
        BINDING,
        "authored count is wider than storage",
        scalar(&[Constraint::MinCount(0)]),
        scalar(&[Constraint::MinCount(1)]),
    );
    assert_pair(
        "an optional admitting two values",
        BINDING,
        "authored count is wider than storage",
        optional(&[Constraint::MaxCount(2)]),
        optional(&[Constraint::MaxCount(1)]),
    );
    assert_pair(
        "a repeated minimum",
        BINDING,
        "duplicate authored count bound",
        set(&[Constraint::MinCount(1), Constraint::MinCount(1)]),
        set(&[Constraint::MinCount(1)]),
    );
    assert_pair(
        "a repeated maximum",
        BINDING,
        "duplicate authored count bound",
        set(&[Constraint::MaxCount(2), Constraint::MaxCount(2)]),
        set(&[Constraint::MaxCount(2)]),
    );
    assert_pair(
        "a minimum above the maximum",
        BINDING,
        "inconsistent authored count",
        set(&[Constraint::MinCount(3), Constraint::MaxCount(2)]),
        set(&[Constraint::MinCount(2), Constraint::MaxCount(2)]),
    );
}

/// Class, node kind and comparison constraints stay on direct, absolute terms.
#[test]
fn emission_refuses_constraints_it_cannot_express_directly() {
    let class = |classes: Vec<NamedNode>| {
        emit_constrained(Cardinality::Set, reference(), &[Constraint::Class(classes)])
    };
    let one_class = || class(vec![NamedNode::new_unchecked(PERSON)]);
    assert_pair(
        "two classes in one constraint",
        BINDING,
        "expected one class per authored class constraint",
        class(vec![
            NamedNode::new_unchecked(PERSON),
            NamedNode::new_unchecked(BOOK),
        ]),
        one_class(),
    );
    assert_pair(
        "an empty class constraint",
        BINDING,
        "expected one class per authored class constraint",
        class(Vec::new()),
        one_class(),
    );
    assert_pair(
        "a relative class",
        BINDING,
        "authored class must be an absolute IRI",
        class(vec![NamedNode::new_unchecked("Person")]),
        one_class(),
    );

    let kind =
        |constraints: &[Constraint]| emit_constrained(Cardinality::Set, reference(), constraints);
    let iri = || Constraint::NodeKind(vec![NodeKindValue::Iri]);
    assert_pair(
        "two node kinds in one constraint",
        BINDING,
        "expected one authored node kind",
        kind(&[Constraint::NodeKind(vec![
            NodeKindValue::Iri,
            NodeKindValue::BlankNode,
        ])]),
        kind(&[iri()]),
    );
    assert_pair(
        "two node kind constraints",
        BINDING,
        "more than one authored node kind",
        kind(&[iri(), Constraint::NodeKind(vec![NodeKindValue::BlankNode])]),
        kind(&[iri()]),
    );
    assert_pair(
        "a literal node kind on a reference",
        BINDING,
        "node kind must stay within native resource references",
        kind(&[Constraint::NodeKind(vec![NodeKindValue::Literal])]),
        kind(&[iri()]),
    );
    assert_pair(
        "an unsupported graph constraint",
        BINDING,
        "unsupported authored graph constraint",
        emit_constrained(
            Cardinality::Set,
            integer(),
            &[Constraint::Datatype(vec![NamedNode::new_unchecked(
                "http://www.w3.org/2001/XMLSchema#integer",
            )])],
        ),
        emit_constrained(Cardinality::Set, integer(), &[]),
    );

    let comparison = |path: Path| {
        emit_constrained(
            Cardinality::Scalar,
            integer(),
            &[Constraint::LessThan(path)],
        )
    };
    let direct = || comparison(Path::Predicate(NamedNode::new_unchecked(LIMIT)));
    assert_pair(
        "a comparison over an inverse path",
        BINDING,
        "expected a direct comparison predicate",
        comparison(Path::Inverse(Box::new(Path::Predicate(
            NamedNode::new_unchecked(LIMIT),
        )))),
        direct(),
    );
    assert_pair(
        "a comparison over a relative predicate",
        BINDING,
        "comparison predicate must be an absolute IRI",
        comparison(Path::Predicate(NamedNode::new_unchecked("limit"))),
        direct(),
    );
}

// ---------------------------------------------------------------------------
// Generating Rust from SHACL
// ---------------------------------------------------------------------------

const PREFIXES: &str = "@prefix ex: <https://example.org/> .\n\
    @prefix sh: <http://www.w3.org/ns/shacl#> .\n\
    @prefix xsd: <http://www.w3.org/2001/XMLSchema#> .\n";

fn namespaces() -> Namespaces {
    Namespaces::new(
        "ex",
        &[("ex".to_owned(), "https://example.org/".to_owned())],
    )
    .expect("the example namespace resolves")
}

fn compile(
    body: &str,
    choices: &[ModelChoice<'_>],
    check: impl FnOnce(Result<String, RustModelError>),
) {
    let shapes = parse_shapes(&format!("{PREFIXES}{body}"), None).expect("valid shapes");
    let ontology = RdfDatasetBuilder::new()
        .freeze()
        .expect("an empty ontology");
    let namespaces = namespaces();
    let request = SchemaCompileRequest::new(
        &shapes,
        &namespaces,
        &ontology,
        SchemaSurfaceMode::ShapedOnly,
    );
    check(compile_rust_models(&request, choices).map(|models| models.source().to_owned()));
}

fn choose(predicate: &str, representation: Representation) -> ModelChoice<'_> {
    ModelChoice {
        class: BOOK,
        predicate,
        representation,
    }
}

/// Run one rejected and one accepted compile, asserting the refusal.
fn compile_pair(
    label: &str,
    code: &str,
    reason: &str,
    rejected: (&str, &[ModelChoice<'_>]),
    accepted: (&str, &[ModelChoice<'_>]),
) {
    let mut outcomes = Vec::new();
    compile(rejected.0, rejected.1, |result| outcomes.push(result));
    compile(accepted.0, accepted.1, |result| outcomes.push(result));
    let mut outcomes = outcomes.into_iter();
    let (Some(rejected), Some(accepted)) = (outcomes.next(), outcomes.next()) else {
        panic!("{label}: a compile did not run");
    };
    assert_pair(label, code, reason, rejected, accepted);
}

fn book_with(property: &str) -> String {
    format!(
        "ex:BookShape a sh:NodeShape ; sh:targetClass ex:Book ; sh:property ex:RankShape .\n\
         ex:RankShape sh:path ex:rank ; {property} .\n"
    )
}

/// A decision is unique, and every decision is used by a field.
#[test]
fn compilation_refuses_duplicate_and_unused_decisions() {
    let body = book_with("sh:datatype xsd:integer ; sh:maxCount 1");
    let signed = choose(RANK, Representation::SignedInteger);
    compile_pair(
        "a decision stated twice",
        BINDING,
        "duplicate representation decision",
        (&body, &[signed, signed]),
        (&body, &[signed]),
    );
    compile_pair(
        "a decision whose predicate has no field",
        BINDING,
        "no mapped field uses this decision",
        (
            &body,
            &[
                signed,
                choose("https://example.org/rnak", Representation::Text),
            ],
        ),
        (&body, &[signed]),
    );
}

/// A reference needs exactly one declared class that has a generated type.
#[test]
fn compilation_refuses_references_without_one_generated_class() {
    const REASON: &str = "a Rust reference needs one declared class with a generated type";
    let person = "ex:PersonShape a sh:NodeShape ; sh:targetClass ex:Person .\n";
    let reference = choose(RANK, Representation::Reference);
    let one = format!(
        "{person}{}",
        book_with("sh:class ex:Person ; sh:maxCount 1")
    );
    compile_pair(
        "a reference with no declared class",
        "representation",
        REASON,
        (&book_with("sh:maxCount 1"), &[reference]),
        (&one, &[reference]),
    );
    compile_pair(
        "a reference with two declared classes",
        "representation",
        REASON,
        (
            &format!(
                "{person}ex:BookShape2 a sh:NodeShape ; sh:targetClass ex:Book ; sh:property ex:Other .\n\
                 ex:Other sh:path ex:rank ; sh:class ex:Book ; sh:maxCount 1 .\n{}",
                book_with("sh:class ex:Person ; sh:maxCount 1")
            ),
            &[reference],
        ),
        (&one, &[reference]),
    );
    compile_pair(
        "a reference to a class with no generated type",
        "representation",
        REASON,
        (
            &book_with("sh:class ex:Ghost ; sh:maxCount 1"),
            &[reference],
        ),
        (&one, &[reference]),
    );
    compile_pair(
        "a reference over a datatype",
        "representation",
        REASON,
        (
            &book_with("sh:datatype xsd:integer ; sh:maxCount 1"),
            &[reference],
        ),
        (&one, &[reference]),
    );
}

/// A scalar needs one XSD datatype that its Rust storage represents.
#[test]
fn compilation_refuses_scalars_that_do_not_match_their_datatype() {
    const REASON: &str = "the Rust scalar does not match the declared datatype";
    let datatype = |name: &str| book_with(&format!("sh:datatype xsd:{name} ; sh:maxCount 1"));
    let pair = |label: &str, rejected: (&str, Representation), accepted: (&str, Representation)| {
        compile_pair(
            label,
            "representation",
            REASON,
            (&datatype(rejected.0), &[choose(RANK, rejected.1)]),
            (&datatype(accepted.0), &[choose(RANK, accepted.1)]),
        );
    };
    pair(
        "boolean storage over an integer",
        ("integer", Representation::Boolean),
        ("boolean", Representation::Boolean),
    );
    pair(
        "single precision over a double",
        ("double", Representation::Float),
        ("float", Representation::Float),
    );
    pair(
        "double precision over a float",
        ("float", Representation::Double),
        ("double", Representation::Double),
    );
    pair(
        "text over an integer",
        ("integer", Representation::Text),
        ("string", Representation::Text),
    );
    pair(
        "an integer over text",
        ("string", Representation::SignedInteger),
        ("int", Representation::SignedInteger),
    );
    pair(
        "unsigned storage over negative integers",
        ("negativeInteger", Representation::UnsignedInteger),
        ("nonNegativeInteger", Representation::UnsignedInteger),
    );
}

/// Datatypes declared by several shapes for one predicate must intersect in
/// exactly one XSD type.
#[test]
fn compilation_refuses_datatype_sets_that_do_not_reduce_to_one() {
    let twice = |second: &str| {
        format!(
            "{}ex:OtherShape a sh:NodeShape ; sh:targetClass ex:Book ; sh:property ex:Again .\n\
             ex:Again sh:path ex:rank ; sh:datatype xsd:{second} ; sh:maxCount 1 .\n",
            book_with("sh:datatype xsd:integer ; sh:maxCount 1")
        )
    };
    let signed = [choose(RANK, Representation::SignedInteger)];
    compile_pair(
        "disjoint datatypes on one predicate",
        "representation",
        "a Rust scalar needs one supported XSD datatype",
        (&twice("string"), &signed),
        (&twice("integer"), &signed),
    );
}

/// The emitted source is the contract of the generator: it is a byte-stable
/// golden, it does not depend on the order of the caller's decisions, and
/// local-name collisions get deterministic suffixes.
#[test]
fn generated_source_is_stable_and_order_independent() {
    let body = "ex:BookShape a sh:NodeShape ; sh:targetClass ex:Book ;\n\
            sh:property ex:RankShape, ex:LimitShape, ex:AuthorShape, ex:LabelOne, ex:LabelTwo .\n\
        ex:RankShape sh:path ex:rank ; sh:datatype xsd:integer ; sh:minCount 1 ; sh:maxCount 1 .\n\
        ex:LimitShape sh:path ex:limit ; sh:datatype xsd:nonNegativeInteger ; sh:maxCount 1 .\n\
        ex:AuthorShape sh:path ex:author ; sh:class ex:Person ; sh:minCount 1 ; sh:maxCount 1 .\n\
        ex:LabelOne sh:path ex:note-label ; sh:maxCount 1 .\n\
        ex:LabelTwo sh:path ex:note_label ; sh:maxCount 2 .\n\
        ex:PersonShape a sh:NodeShape ; sh:targetClass ex:Person ; sh:property ex:NameShape .\n\
        ex:NameShape sh:path ex:name ; sh:datatype xsd:string ; sh:maxCount 1 .\n";
    let choices = [
        choose(RANK, Representation::SignedInteger),
        choose(LIMIT, Representation::UnsignedInteger),
        choose(AUTHOR, Representation::Reference),
        ModelChoice {
            class: PERSON,
            predicate: NAME,
            representation: Representation::Text,
        },
    ];
    let mut reversed = choices;
    reversed.reverse();
    let mut sources = Vec::new();
    compile(body, &choices, |result| {
        sources.push(result.expect("the shapes compile"));
    });
    compile(body, &reversed, |result| {
        sources.push(result.expect("the shapes compile"));
    });
    assert_eq!(sources[0], sources[1], "decision order changed the source");
    purrdf_testkit::assert_golden!("rust_model_resources.golden.txt", &sources[0]);
}
