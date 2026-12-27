// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Rust resource models from SHACL.
//!
//! Four contracts are held here. The emitted Rust source is byte-stable and
//! independent of the order of the caller's decisions. It names only the crate
//! paths the caller supplies. It compiles against a resource module the caller
//! writes. Every refusal of the generator fails on the invalid input and
//! succeeds on its nearest valid neighbour. Refusals are identified through the
//! structured error inspection, never through rendered text.

use purrdf_core::RdfDatasetBuilder;
use purrdf_shapes::engine::parse_shapes;
use purrdf_shapes::json_schema::{Namespaces, SchemaCompileRequest, SchemaSurfaceMode};
use purrdf_shapes::rust_model::{
    ModelChoice, ModelPaths, Representation, RustModelError, compile_rust_models,
};
use purrdf_testkit::error_capture::Capture;
use thin_rust_error::ErrorValue;

const BOOK: &str = "https://example.org/Book";
const PERSON: &str = "https://example.org/Person";
const RANK: &str = "https://example.org/rank";
const LIMIT: &str = "https://example.org/limit";
const AUTHOR: &str = "https://example.org/author";
const NAME: &str = "https://example.org/name";

/// The stable code and reason of a refusal, read through error inspection.
fn refusal(error: &RustModelError) -> (&'static str, Option<&str>) {
    let captured = Capture::read(error);
    let ErrorValue::Text(reason) = captured.field("reason") else {
        return (captured.code, None);
    };
    (captured.code, Some(reason))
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

const BINDING: &str = "binding";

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

/// The paths the generated golden source names.
const PATHS: ModelPaths<'static> = ModelPaths {
    derive: "::example_value::Model",
    model: "::example_value",
    resource: "::example_rdf::resource",
    xsd: "::example_xsd",
};

fn compile(
    body: &str,
    choices: &[ModelChoice<'_>],
    check: impl FnOnce(Result<String, RustModelError>),
) {
    compile_with(body, choices, &PATHS, check);
}

fn compile_with(
    body: &str,
    choices: &[ModelChoice<'_>],
    paths: &ModelPaths<'_>,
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
    check(compile_rust_models(&request, choices, paths).map(|models| models.source().to_owned()));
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

/// The generator has no default path: a missing or malformed path is refused
/// by its role, and the neighbouring call with every path supplied names only
/// those paths.
#[test]
fn generated_source_names_only_the_caller_paths() {
    let body = "ex:BookShape a sh:NodeShape ; sh:targetClass ex:Book ; sh:property ex:RankShape .\n\
        ex:RankShape sh:path ex:rank ; sh:datatype xsd:hexBinary ; sh:maxCount 1 .\n";
    let choices = [choose(RANK, Representation::Binary)];
    for (role, paths) in [
        (
            "derive",
            ModelPaths {
                derive: "",
                ..PATHS
            },
        ),
        (
            "model",
            ModelPaths {
                model: "::",
                ..PATHS
            },
        ),
        (
            "resource",
            ModelPaths {
                resource: "::a::",
                ..PATHS
            },
        ),
        (
            "xsd",
            ModelPaths {
                xsd: "a b",
                ..PATHS
            },
        ),
    ] {
        compile_with(body, &choices, &paths, |result| {
            let error = result.expect_err("a missing path is refused");
            assert!(
                matches!(&error, RustModelError::Binding { name, .. } if name == role),
                "{error:?}"
            );
        });
    }
    let paths = ModelPaths {
        derive: "::example_value::Model",
        model: "example_value",
        resource: "::example_rdf::resource",
        xsd: "::example_xsd",
    };
    compile_with(body, &choices, &paths, |result| {
        let source = result.expect("every path is supplied");
        assert!(!source.contains("purrdf"), "{source}");
        for path in [
            "#[derive(::example_value::Model)]",
            "#[model(crate = example_value, resource = ::example_rdf::resource)]",
            "::example_rdf::resource::ModelLiteral<example_value::Bytes>",
            "::example_rdf::resource::Field::literal::<example_value::Bytes>(",
            "::example_xsd::XsdDatatype::HexBinary",
        ] {
            assert!(source.contains(path), "{path} in {source}");
        }
    });
}

/// A caller path is a Rust `SimplePath`: a keyword segment is refused by its
/// role, while a raw identifier and a non-ASCII identifier are accepted and
/// written verbatim. The derive, written alone, must end in an identifier;
/// the model path may be `crate` alone.
#[test]
fn caller_paths_follow_the_rust_identifier_grammar() {
    let body = "ex:BookShape a sh:NodeShape ; sh:targetClass ex:Book ; sh:property ex:RankShape .\n\
        ex:RankShape sh:path ex:rank ; sh:datatype xsd:hexBinary ; sh:maxCount 1 .\n";
    let choices = [choose(RANK, Representation::Binary)];
    compile_with(
        body,
        &choices,
        &ModelPaths {
            model: "fn::x",
            ..PATHS
        },
        |result| {
            let error = result.expect_err("a keyword segment is refused");
            assert!(
                matches!(&error, RustModelError::Binding { name, .. } if name == "model"),
                "{error:?}"
            );
        },
    );
    compile_with(
        body,
        &choices,
        &ModelPaths {
            model: "r#fn::x",
            xsd: "::café_xsd",
            ..PATHS
        },
        |result| {
            let source = result.expect("raw and non-ASCII identifiers are paths");
            for path in ["r#fn::x::Bytes", "::café_xsd::XsdDatatype::HexBinary"] {
                assert!(source.contains(path), "{path} in {source}");
            }
        },
    );
    compile_with(
        body,
        &choices,
        &ModelPaths {
            derive: "crate",
            ..PATHS
        },
        |result| {
            let error = result.expect_err("a lone `crate` names no derive");
            assert!(
                matches!(&error, RustModelError::Binding { name, .. } if name == "derive"),
                "{error:?}"
            );
        },
    );
    compile_with(
        body,
        &choices,
        &ModelPaths {
            derive: "crate::x",
            model: "crate",
            ..PATHS
        },
        |result| {
            let source = result.expect("a derive under `crate` and a lone `crate` model");
            for text in ["#[derive(crate::x)]", "#[model(crate = crate,"] {
                assert!(source.contains(text), "{text} in {source}");
            }
        },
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

// ---------------------------------------------------------------------------
// Generated source compiled against a caller's own module
// ---------------------------------------------------------------------------

/// A complete resource module of the caller, with every item the generated
/// source names and nothing else from the generator's side.
#[expect(
    unreachable_pub,
    reason = "written as the public module a caller would supply"
)]
mod supplied {
    /// Stands at the derive position; see [`generated_models`].
    pub trait Model {
        /// The field names in declaration order.
        const NAMES: &'static [&'static str];
    }

    /// The model module's binary scalar.
    #[derive(Debug, PartialEq, Eq)]
    pub struct Bytes(pub Vec<u8>);

    pub mod resource {
        use purrdf_xsd::XsdDatatype;
        use std::marker::PhantomData;

        /// Any RDF term, kept in this module's own spelling.
        #[derive(Debug, PartialEq, Eq)]
        pub struct NativeTerm(pub String);

        /// A literal read into `T`.
        #[derive(Debug, PartialEq, Eq)]
        pub struct ModelLiteral<T>(pub T);

        /// A link to a separately stored `T`.
        #[derive(Debug, PartialEq, Eq)]
        pub struct ResourceRef<T> {
            pub iri: String,
            pub class: PhantomData<T>,
        }

        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum Cardinality {
            Scalar,
            Optional,
            Set,
        }

        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum ValueKind<'a> {
            Native,
            Literal {
                datatype: XsdDatatype,
                rust: &'static str,
            },
            Reference {
                class: &'a str,
            },
        }

        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub struct Field<'a> {
            pub name: &'a str,
            pub predicate: &'a str,
            pub cardinality: Cardinality,
            pub value: ValueKind<'a>,
        }

        /// The Rust types this module stores a literal in.
        pub trait Scalar {
            const RUST: &'static str;
        }

        macro_rules! scalars {
            ($($ty:ty),+) => {$(
                impl Scalar for $ty {
                    const RUST: &'static str = stringify!($ty);
                }
            )+};
        }
        scalars!(String, bool, i128, u128, f32, f64);
        impl Scalar for super::Bytes {
            const RUST: &'static str = "Bytes";
        }

        impl<'a> Field<'a> {
            pub const fn literal<T: Scalar>(
                name: &'a str,
                predicate: &'a str,
                cardinality: Cardinality,
                datatype: XsdDatatype,
            ) -> Self {
                Self {
                    name,
                    predicate,
                    cardinality,
                    value: ValueKind::Literal {
                        datatype,
                        rust: T::RUST,
                    },
                }
            }
        }

        #[derive(Debug)]
        pub struct Mapping<'a> {
            pub class: &'a str,
            pub fields: &'a [Field<'a>],
        }

        #[derive(Debug)]
        pub struct Fault;

        impl<'a> Mapping<'a> {
            pub fn new(class: &'a str, fields: &'a [Field<'a>]) -> Result<Self, Fault> {
                if class.is_empty() {
                    return Err(Fault);
                }
                Ok(Self { class, fields })
            }
        }
    }
}

/// The paths of the module above.
const SUPPLIED: ModelPaths<'static> = ModelPaths {
    derive: "crate::supplied::Model",
    model: "crate::supplied",
    resource: "crate::supplied::resource",
    xsd: "::purrdf_xsd",
};

/// Declare the generated items, with a trait implementation in place of the
/// derive. Only a procedural macro crate can define a derive and its `model`
/// attribute, and a test target cannot be one. Every other token of the
/// generated source reaches the compiler unchanged.
macro_rules! generated_models {
    ($(
        #[doc = $class_doc:literal]
        #[derive($derive:path)]
        #[model(crate = $model:path, resource = $resource:path)]
        pub struct $name:ident {
            $(#[doc = $field_doc:literal] pub $field:ident: $ty:ty,)*
        }
        impl $target:ident { $($body:tt)* }
    )*) => {$(
        #[doc = $class_doc]
        #[derive(Debug)]
        pub struct $name {
            $(#[doc = $field_doc] pub $field: $ty,)*
        }
        impl $derive for $name {
            const NAMES: &'static [&'static str] = &[$(stringify!($field)),*];
        }
        impl $target { $($body)* }
    )*};
}

#[expect(
    unreachable_pub,
    clippy::struct_field_names,
    reason = "the generator writes public items and names every field `field_*`"
)]
mod generated {
    include!("golden/rust_model_supplied.golden.txt");
}

/// Shapes that use every representation and every cardinality.
const EVERY_FORM: &str = "ex:BookShape a sh:NodeShape ; sh:targetClass ex:Book ; sh:property\n\
        [ sh:path ex:author ; sh:class ex:Person ; sh:minCount 1 ; sh:maxCount 1 ],\n\
        [ sh:path ex:editor ; sh:class ex:Person ],\n\
        [ sh:path ex:binary ; sh:datatype xsd:hexBinary ; sh:maxCount 1 ],\n\
        [ sh:path ex:digest ; sh:datatype xsd:base64Binary ; sh:minCount 1 ; sh:maxCount 1 ],\n\
        [ sh:path ex:flag ; sh:datatype xsd:boolean ; sh:maxCount 1 ],\n\
        [ sh:path ex:limit ; sh:datatype xsd:nonNegativeInteger ; sh:maxCount 1 ],\n\
        [ sh:path ex:note ],\n\
        [ sh:path ex:rank ; sh:datatype xsd:integer ; sh:minCount 1 ; sh:maxCount 1 ],\n\
        [ sh:path ex:ratio ; sh:datatype xsd:float ; sh:maxCount 1 ],\n\
        [ sh:path ex:title ; sh:datatype xsd:string ],\n\
        [ sh:path ex:weight ; sh:datatype xsd:double ; sh:maxCount 1 ] .\n\
    ex:PersonShape a sh:NodeShape ; sh:targetClass ex:Person .\n";

/// The caller supplies the resource module: generated source that uses every
/// representation and cardinality compiles against a module written here, and
/// each generated mapping reaches that module's own constructor.
#[test]
fn generated_source_compiles_against_a_module_the_caller_supplies() {
    use supplied::Model;
    use supplied::resource::{Cardinality, ModelLiteral, NativeTerm, ResourceRef, ValueKind};

    let choices = [
        choose(AUTHOR, Representation::Reference),
        choose("https://example.org/editor", Representation::Reference),
        choose("https://example.org/binary", Representation::Binary),
        choose("https://example.org/digest", Representation::Binary),
        choose("https://example.org/flag", Representation::Boolean),
        choose(LIMIT, Representation::UnsignedInteger),
        choose(RANK, Representation::SignedInteger),
        choose("https://example.org/ratio", Representation::Float),
        choose("https://example.org/title", Representation::Text),
        choose("https://example.org/weight", Representation::Double),
    ];
    // The file compiled above is exactly what the generator writes today.
    compile_with(EVERY_FORM, &choices, &SUPPLIED, |result| {
        let source = result.expect("the shapes compile");
        purrdf_testkit::assert_golden!(
            "rust_model_supplied.golden.txt",
            &format!("generated_models! {{\n{source}}}\n")
        );
    });

    let generated::ModelBook {
        field_author,
        field_binary,
        field_digest,
        field_editor,
        field_flag,
        field_limit,
        field_note,
        field_rank,
        field_ratio,
        field_title,
        field_weight,
    } = generated::ModelBook {
        field_author: ResourceRef {
            iri: "https://example.org/ada".to_owned(),
            class: std::marker::PhantomData::<generated::ModelPerson>,
        },
        field_binary: Some(ModelLiteral(supplied::Bytes(vec![0, 255]))),
        field_digest: ModelLiteral(supplied::Bytes(vec![7])),
        field_editor: Vec::new(),
        field_flag: Some(ModelLiteral(true)),
        field_limit: Some(ModelLiteral(u128::MAX)),
        field_note: vec![NativeTerm("_:0".to_owned())],
        field_rank: ModelLiteral(i128::MIN),
        field_ratio: Some(ModelLiteral(0.5_f32)),
        field_title: vec![ModelLiteral("Notes".to_owned())],
        field_weight: Some(ModelLiteral(0.5_f64)),
    };
    assert_eq!(field_author.iri, "https://example.org/ada");
    assert_eq!(field_author.class, std::marker::PhantomData);
    assert_eq!(
        field_binary,
        Some(ModelLiteral(supplied::Bytes(vec![0, 255])))
    );
    assert_eq!(field_digest, ModelLiteral(supplied::Bytes(vec![7])));
    assert!(field_editor.is_empty());
    assert_eq!(field_flag, Some(ModelLiteral(true)));
    assert_eq!(field_limit, Some(ModelLiteral(u128::MAX)));
    assert_eq!(field_note, [NativeTerm("_:0".to_owned())]);
    assert_eq!(field_rank, ModelLiteral(i128::MIN));
    assert_eq!(field_ratio, Some(ModelLiteral(0.5_f32)));
    assert_eq!(field_title, [ModelLiteral("Notes".to_owned())]);
    assert_eq!(field_weight, Some(ModelLiteral(0.5_f64)));

    let mapping = generated::ModelBook::mapping().expect("the module accepts the mapping");
    assert_eq!(mapping.class, BOOK);
    let names: Vec<&str> = mapping.fields.iter().map(|field| field.name).collect();
    assert_eq!(names, generated::ModelBook::NAMES);
    let seen: Vec<_> = mapping
        .fields
        .iter()
        .map(|field| {
            let kind = match field.value {
                ValueKind::Native => "native",
                ValueKind::Literal { rust, .. } => rust,
                ValueKind::Reference { class } => class,
            };
            (field.predicate, field.cardinality, kind)
        })
        .collect();
    assert_eq!(
        seen,
        [
            (AUTHOR, Cardinality::Scalar, PERSON),
            ("https://example.org/binary", Cardinality::Optional, "Bytes"),
            ("https://example.org/digest", Cardinality::Scalar, "Bytes"),
            ("https://example.org/editor", Cardinality::Set, PERSON),
            ("https://example.org/flag", Cardinality::Optional, "bool"),
            (LIMIT, Cardinality::Optional, "u128"),
            ("https://example.org/note", Cardinality::Set, "native"),
            (RANK, Cardinality::Scalar, "i128"),
            ("https://example.org/ratio", Cardinality::Optional, "f32"),
            ("https://example.org/title", Cardinality::Set, "String"),
            ("https://example.org/weight", Cardinality::Optional, "f64"),
        ]
    );
    let person = generated::ModelPerson::mapping().expect("the module accepts the mapping");
    assert_eq!((person.class, person.fields.len()), (PERSON, 0));
}
