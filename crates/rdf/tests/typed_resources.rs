// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Typed resource identity, statement fidelity and operational read behavior.

use std::{error::Error, str::ParseBoolError, sync::Arc};

use purrdf_core::{
    BlankScope, DatasetView, GraphMatch, GraphSelector, QuadIds, RdfDataset, RdfStoreCapabilities,
    RdfTextDirection, RecordKind, TermId, TermRef, TermValue,
    term_fixture::{ProbeFault, RowBudget},
};
use purrdf_hash::error::{ErrorValue, ErrorVisitor, StructuredError};
use purrdf_iri::vocab::rdf;
use purrdf_model::Describe;
use purrdf_rdf::{
    NativeRdfFormat, SerializeGraph, parse_dataset,
    resource::{
        Cardinality, Fault, Field, FieldFault, Mapping, ModelLiteral, ReadError, ReadResource,
        ResourceModel, ResourceReader, ResourceRef, ResourceTerm, ResourceWriter, StatementLayer,
        ValueKind, read_resource, write_resource,
    },
    serialize_dataset,
};
use purrdf_testkit::error_capture::Capture;
use purrdf_xsd::XsdDatatype;

const BASE: &str = "https://example.org/";
const A: &str = "https://example.org/a";
const B: &str = "https://example.org/b";
const C: &str = "https://example.org/c";
const CLASS: &str = "https://example.org/Resource";
const SCORE: &str = "https://example.org/score";
const G: &str = "https://example.org/g";
const H: &str = "https://example.org/h";
const FORMAT: NativeRdfFormat = NativeRdfFormat::TriG;

const SCORE_FIELD: Field<'static> = Field {
    name: "score",
    predicate: SCORE,
    cardinality: Cardinality::Scalar,
    value: ValueKind::Literal {
        datatype: XsdDatatype::Integer,
        describe: i32::describe,
    },
};

const RICH_FIELDS: &[Field<'static>] = &[
    SCORE_FIELD,
    Field {
        name: "note",
        predicate: "https://example.org/note",
        cardinality: Cardinality::Optional,
        value: ValueKind::Native,
    },
    Field {
        name: "terms",
        predicate: "https://example.org/terms",
        cardinality: Cardinality::Set,
        value: ValueKind::Native,
    },
    Field {
        name: "members",
        predicate: "https://example.org/members",
        cardinality: Cardinality::List,
        value: ValueKind::Native,
    },
];

#[derive(Debug)]
struct Rich {
    score: ModelLiteral<i32>,
    note: Option<TermValue>,
    terms: Vec<TermValue>,
    members: Vec<TermValue>,
}

impl ResourceModel for Rich {
    fn read<D: DatasetView>(
        read: &mut ResourceReader<'_, D>,
    ) -> Result<Self, ReadError<D::ReadError>> {
        Ok(Self {
            score: read.scalar("score")?,
            note: read.optional("note")?,
            terms: read.set("terms")?,
            members: read.list("members")?,
        })
    }

    fn write(&self, write: &mut ResourceWriter<'_>) -> Result<(), Fault> {
        write.scalar("score", &self.score)?;
        write.optional("note", self.note.as_ref())?;
        write.set("terms", &self.terms)?;
        write.list("members", &self.members)
    }
}

fn iri(iri: &str) -> TermValue {
    TermValue::Iri(iri.to_owned())
}

fn named(iri_value: &str) -> GraphSelector {
    GraphSelector::Named(iri(iri_value))
}

fn source(body: &str) -> Arc<RdfDataset> {
    let prefix = format!(
        "@prefix ex: <{BASE}> .\n@prefix rdf: <{}> .\n@prefix xsd: <{}> .\n",
        rdf::NS,
        purrdf_xsd::XSD_NS,
    );
    parse_dataset(
        format!("{prefix}{body}").as_bytes(),
        FORMAT.media_type(),
        None,
    )
    .unwrap()
}

fn scoped_blank(ordinal: u32) -> TermValue {
    TermValue::Blank {
        label: "same".to_owned(),
        scope: BlankScope(ordinal),
    }
}

/// Canonical scalar mappings enforce the XML character domain and preserve
/// the selected XSD binary spelling across both directions.
#[test]
fn canonical_text_and_binary_keep_their_lexical_domains() {
    use purrdf_model::Bytes;
    let graph = GraphSelector::Default;
    let string =
        Field::literal::<String>("name", SCORE, Cardinality::Scalar, XsdDatatype::String).value;
    let character =
        Field::literal::<char>("name", SCORE, Cardinality::Scalar, XsdDatatype::String).value;
    for (ch, valid) in [
        ('\0', false),
        ('\u{1}', true),
        ('\u{fffd}', true),
        ('\u{fffe}', false),
    ] {
        let text = ch.to_string();
        let term = TermValue::simple_literal(&text);
        assert_eq!(
            String::from_term(term.clone(), string, &graph).is_ok(),
            valid
        );
        assert_eq!(char::from_term(term, character, &graph).is_ok(), valid);
        assert_eq!(text.to_term(string, &graph).is_ok(), valid);
        assert_eq!(ch.to_term(character, &graph).is_ok(), valid);
    }
    for (datatype, canonical, other) in [
        (XsdDatatype::HexBinary, "00FF", "00ff"),
        (XsdDatatype::Base64Binary, "AP8=", "AP8"),
    ] {
        let kind = Field::literal::<Bytes>("tag", SCORE, Cardinality::Scalar, datatype).value;
        let bytes = Bytes(vec![0, 255]);
        let term = TermValue::typed_literal(canonical, datatype.iri());
        assert_eq!(bytes.to_term(kind, &graph).unwrap().as_ref(), &term);
        assert_eq!(Bytes::from_term(term, kind, &graph).unwrap(), bytes);
        let invalid = TermValue::typed_literal(other, datatype.iri());
        assert!(Bytes::from_term(invalid, kind, &graph).is_err());
    }
}

#[test]
fn native_document_terms_validate_nested_identity_in_both_directions() {
    use purrdf_core::TermBox;
    use purrdf_model::{InputLimits, check_encoding, decode, encode, json::Json};
    use purrdf_rdf::resource::NativeTerm;
    let codec = Json::default();
    let triple = |s, p, o| {
        NativeTerm(TermValue::Triple {
            s: TermBox::new(s),
            p: TermBox::new(p),
            o: TermBox::new(o),
        })
    };
    for invalid in [
        triple(triple(iri(A), iri(SCORE), iri(B)).0, iri(SCORE), iri(B)),
        triple(iri(A), iri(SCORE), iri("relative")),
        triple(iri(A), scoped_blank(7), iri(B)),
        triple(TermValue::blank(""), iri(SCORE), iri(B)),
        triple(TermValue::simple_literal("s"), iri(SCORE), iri(B)),
        triple(
            iri(A),
            iri(SCORE),
            TermValue::Literal {
                lexical_form: "text".into(),
                datatype: rdf::DIR_LANG_STRING.into(),
                language: Some("en".into()),
                direction: None,
            },
        ),
    ] {
        assert!(check_encoding(&codec, &invalid).is_err());
    }
    let valid = triple(
        scoped_blank(7),
        iri(SCORE),
        triple(iri(A), iri(SCORE), iri(B)).0,
    );
    let mut bytes = Vec::new();
    encode(&codec, &valid, &mut bytes).unwrap();
    assert_eq!(
        decode::<NativeTerm>(
            &codec,
            &bytes,
            InputLimits {
                max_bytes: bytes.len()
            }
        )
        .unwrap(),
        valid
    );
}

const RICH_SOURCE: &str = r#"
ex:a a ex:Resource ; ex:score 17 ; ex:members () .
ex:g {
    ex:a a ex:Resource ; ex:score 5 ; ex:note "مرحبا"@ar--rtl ;
        ex:terms "007"^^xsd:nonNegativeInteger,
            <<( ex:b ex:p <<( ex:c ex:p ex:b )>> )>> ;
        ex:members ex:cell .
    ex:cell rdf:first ex:b ; rdf:rest (ex:c ex:b) .
    ex:observed rdf:reifies <<( ex:a ex:score 5 )>> ; ex:source ex:b .
    ex:quoted rdf:reifies <<( ex:a ex:score 8 )>> ; ex:source ex:c .
    ex:listClaim rdf:reifies <<( ex:a ex:members ex:cell )>> ; ex:source ex:b .
    ex:cellClaim rdf:reifies <<( ex:cell rdf:first ex:b )>> ; ex:source ex:c .
    ex:cellQuote rdf:reifies <<( ex:cell rdf:first ex:foreign )>> ; ex:source ex:b .
    ex:classClaim rdf:reifies <<( ex:a rdf:type ex:Resource )>> ; ex:source ex:c .
    ex:noteClaim rdf:reifies <<( ex:a ex:note "مرحبا"@ar--rtl )>> ; ex:source ex:b .
}
ex:h {
    ex:cell rdf:first ex:foreign ; rdf:rest rdf:nil .
    ex:quoted rdf:reifies <<( ex:a ex:score 8 )>> ; ex:source ex:foreign .
    ex:a ex:score 8 .
}
"#;

#[test]
fn typed_resource_and_statement_layer_survive_trig_without_asserting_the_quote() {
    let ds = source(RICH_SOURCE);
    let mapping = Mapping::new(CLASS, RICH_FIELDS).unwrap();
    let resource = ResourceRef::<Rich>::new(iri(A), named(G)).unwrap();
    let mut rich = read_resource(ds.as_ref(), &mapping, &resource)
        .unwrap()
        .unwrap();
    check_default_graph(ds.as_ref(), &mapping);
    let absent = ResourceRef::<Rich>::new(iri(A), named(H)).unwrap();
    assert!(absent.follow(ds.as_ref(), &mapping).unwrap().is_none());

    let expected_note = TermValue::Literal {
        lexical_form: "مرحبا".to_owned(),
        datatype: rdf::DIR_LANG_STRING.to_owned(),
        language: Some("ar".to_owned()),
        direction: Some(RdfTextDirection::Rtl),
    };
    let expected_raw = TermValue::Literal {
        lexical_form: "007".to_owned(),
        datatype: XsdDatatype::NonNegativeInteger.iri().to_owned(),
        language: None,
        direction: None,
    };
    assert_eq!(rich.value.score, ModelLiteral(5));
    assert_eq!(rich.value.note.as_ref(), Some(&expected_note));
    assert_eq!(rich.value.members, [iri(B), iri(C), iri(B)]);
    assert_eq!(rich.value.terms.len(), 2);
    assert!(rich.value.terms.contains(&expected_raw));
    let nested = rich
        .value
        .terms
        .iter()
        .find(|term| matches!(term, TermValue::Triple { o, .. } if matches!(&**o, TermValue::Triple { .. })))
        .unwrap()
        .try_clone()
        .unwrap();
    check_statements(&rich.statements);
    check_assertion_refusals(&mapping, &resource, &mut rich);

    rich.value
        .terms
        .extend([scoped_blank(7), scoped_blank(9), scoped_blank(7)]);
    check_fresh_construction(&mapping, &resource, &rich.value);
    let spines = rich.statements.list_spines();
    let [spine] = spines else {
        panic!("unexpected list spines: {spines:?}");
    };
    assert_eq!(spine.cells[0].identity, iri("https://example.org/cell"));
    assert_eq!(spine.cells[0].member, iri(B));
    assert_eq!(spine.cells[1].member, iri(C));

    rich.value.members.swap(0, 1);
    assert!(matches!(
        write_resource(&mapping, &resource, &rich.value, &rich.statements, |_, _| unreachable!()),
        Err(Fault::Field(failure)) if matches!(failure.kind, FieldFault::ListIdentity)
    ));
    rich.value.members.swap(0, 1);
    let written = write_resource(
        &mapping,
        &resource,
        &rich.value,
        &rich.statements,
        |_, _| unreachable!(),
    )
    .unwrap();
    let direct = resource.follow(&written, &mapping).unwrap().unwrap();
    assert_eq!(direct.value.terms.len(), 4);
    assert!(direct.value.terms.contains(&scoped_blank(7)));
    assert!(direct.value.terms.contains(&scoped_blank(9)));
    check_statements(&direct.statements);

    let bytes = serialize_dataset(&written, FORMAT.media_type(), SerializeGraph::Dataset).unwrap();
    let reparsed = parse_dataset(&bytes, FORMAT.media_type(), None).unwrap();
    let after = resource
        .follow(reparsed.as_ref(), &mapping)
        .unwrap()
        .unwrap();
    assert_eq!(after.value.score, ModelLiteral(5));
    assert_eq!(after.value.note, Some(expected_note));
    assert_eq!(after.value.members, [iri(B), iri(C), iri(B)]);
    assert!(after.value.terms.contains(&nested));
    assert!(after.value.terms.contains(&expected_raw));
    // TriG may rename blanks, but the distinct nodes must not collapse.
    assert_eq!(
        after
            .value
            .terms
            .iter()
            .filter(|term| matches!(term, TermValue::Blank { .. }))
            .count(),
        2
    );
    check_statements(&after.statements);
}

#[test]
fn quoted_nested_assertion_is_checked_in_its_exact_graph() {
    let ds = source(
        r"
        ex:g {
            ex:a a ex:Resource ; ex:score 5 ; ex:members () ;
                ex:terms <<( ex:b ex:p ex:c )>> .
            ex:observed rdf:reifies <<( ex:a ex:terms <<( ex:b ex:p ex:c )>> )>> .
            ex:quoted rdf:reifies <<( ex:a ex:terms <<( ex:c ex:p ex:b )>> )>> .
        }
        ex:h { ex:a ex:terms <<( ex:c ex:p ex:b )>> . }
    ",
    );
    let mapping = Mapping::new(CLASS, RICH_FIELDS).unwrap();
    let reference = ResourceRef::<Rich>::new(iri(A), named(G)).unwrap();
    let mut read = reference.follow(&ds, &mapping).unwrap().unwrap();
    let write = |read: &ReadResource<Rich>| {
        write_resource(
            &mapping,
            &reference,
            &read.value,
            &read.statements,
            |_, _| unreachable!(),
        )
    };
    let written = write(&read).unwrap();
    let reread = reference.follow(&written, &mapping).unwrap().unwrap();
    let original = &read.statements.reifications;
    let rebuilt = &reread.statements.reifications;
    assert_eq!(original.len(), 2);
    assert_eq!(rebuilt.len(), original.len());
    for (expected, actual) in original.iter().zip(rebuilt) {
        assert_eq!(actual.binding, expected.binding);
        assert_eq!(actual.binding.quad.g, Some(iri(G)));
        assert_eq!(
            actual.asserted,
            expected.binding.quad.s == iri("https://example.org/observed")
        );
    }

    for index in 0..read.statements.reifications.len() {
        let actual = read.statements.reifications[index].asserted;
        read.statements.reifications[index].asserted = !actual;
        assert!(matches!(
            write(&read),
            Err(Fault::AssertionStatus { binding, supplied, actual: found })
                if binding == index && found == actual && supplied != actual
        ));
        read.statements.reifications[index].asserted = actual;
    }
}

fn check_assertion_refusals(
    mapping: &Mapping<'_>,
    resource: &ResourceRef<Rich>,
    read: &mut ReadResource<Rich>,
) {
    let binding_index = |statements: &StatementLayer, id| {
        statements
            .reifications
            .iter()
            .position(|r| r.binding.quad.s == iri(id))
            .unwrap()
    };
    let class_binding = binding_index(&read.statements, "https://example.org/classClaim");
    let note_binding = binding_index(&read.statements, "https://example.org/noteClaim");
    read.statements.reifications[class_binding].asserted = false;
    let write = |read: &ReadResource<Rich>| {
        write_resource(
            mapping,
            resource,
            &read.value,
            &read.statements,
            |_, _| unreachable!(),
        )
    };
    assert!(matches!(
        write(read),
        Err(Fault::AssertionStatus { binding, supplied: false, actual: true })
            if binding == class_binding
    ));
    read.statements.reifications[class_binding].asserted = true;

    let note = read.value.note.take().unwrap();
    assert!(matches!(
        write(read),
        Err(Fault::AssertionStatus { binding, supplied: true, actual: false })
            if binding == note_binding
    ));
    read.value.note = Some(note);
}

fn check_default_graph(ds: &RdfDataset, mapping: &Mapping<'_>) {
    let default_ref = ResourceRef::<Rich>::new(iri(A), GraphSelector::Default).unwrap();
    let default = default_ref.follow(ds, mapping).unwrap().unwrap();
    assert_eq!(default.value.score, ModelLiteral(17));
    assert!(default.value.note.is_none());
    assert_eq!(default.value.members, []);
    let rebuilt = write_resource(
        mapping,
        &default_ref,
        &default.value,
        &default.statements,
        |_, _| unreachable!(),
    )
    .unwrap();
    let reread = default_ref.follow(&rebuilt, mapping).unwrap().unwrap();
    assert_eq!(reread.value.score, ModelLiteral(17));
    assert_eq!(reread.value.members, []);
}

fn check_fresh_construction(mapping: &Mapping<'_>, resource: &ResourceRef<Rich>, value: &Rich) {
    let empty = StatementLayer::default();
    let error =
        write_resource(mapping, resource, value, &empty, |_, _| Ok(scoped_blank(7))).unwrap_err();
    assert!(matches!(error, Fault::Field(failure) if matches!(failure.kind, FieldFault::ListCell)));

    let fresh = write_resource(mapping, resource, value, &empty, |_, index| {
        Ok(iri(&format!("{BASE}new-cell-{index}")))
    })
    .unwrap();
    let read = resource.follow(&fresh, mapping).unwrap().unwrap();
    assert_eq!(read.value.members, value.members);
    let [spine] = read.statements.list_spines() else {
        panic!("expected a single list spine");
    };
    assert_eq!(
        spine.cells[0].identity,
        iri("https://example.org/new-cell-0")
    );
}

#[test]
fn shared_list_rows_are_consistent_with_mapped_fields() {
    let fields = [
        SCORE_FIELD,
        Field {
            predicate: rdf::FIRST,
            ..RICH_FIELDS[1]
        },
        Field {
            predicate: rdf::REST,
            ..RICH_FIELDS[2]
        },
        RICH_FIELDS[3],
    ];
    let mapping = Mapping::new(CLASS, &fields).unwrap();
    let ds = source(
        "ex:g { ex:a a ex:Resource ; ex:score 5 ; ex:members ex:a ; rdf:first ex:b ; rdf:rest rdf:nil . }",
    );
    let reference = ResourceRef::<Rich>::new(iri(A), named(G)).unwrap();
    let mut read = reference.follow(&ds, &mapping).unwrap().unwrap();
    let write = |value: &Rich| {
        write_resource(
            &mapping,
            &reference,
            value,
            &read.statements,
            |_, _| unreachable!(),
        )
    };

    let written = write(&read.value).unwrap();
    let roundtrip = reference.follow(&written, &mapping).unwrap().unwrap();
    assert_eq!(roundtrip.value.note, Some(iri(B)));
    assert_eq!(roundtrip.value.terms, [iri(rdf::NIL)]);
    assert_eq!(roundtrip.value.members, [iri(B)]);
    assert_eq!(written.quad_count(), 5);

    for other in [Some(iri(C)), None] {
        read.value.note = other;
        assert!(matches!(
            write(&read.value),
            Err(Fault::Field(f)) if f.location.field == "note" && matches!(f.kind, FieldFault::ListIdentity)
        ));
    }
    read.value.note = Some(iri(B));
    read.value.terms.clear();
    assert!(matches!(
        write(&read.value),
        Err(Fault::Field(f)) if f.location.field == "terms" && matches!(f.kind, FieldFault::ListIdentity)
    ));

    let nil = ResourceRef::<Rich>::new(iri(rdf::NIL), named(G)).unwrap();
    read.value.members.clear();
    let write_nil = |value: &Rich| {
        write_resource(
            &mapping,
            &nil,
            value,
            &StatementLayer::default(),
            |_, _| unreachable!(),
        )
    };
    assert!(matches!(
        write_nil(&read.value),
        Err(Fault::Field(f)) if f.location.field == "note" && matches!(f.kind, FieldFault::ListIdentity)
    ));
    read.value.note = None;
    let empty = write_nil(&read.value).unwrap();
    let roundtrip = nil.follow(&empty, &mapping).unwrap().unwrap();
    assert_eq!(roundtrip.value.members, []);
}

#[test]
fn a_fresh_list_cell_conflicts_with_used_but_not_absent_predicate_identity() {
    let mapping = Mapping::new(CLASS, RICH_FIELDS).unwrap();
    let reference = ResourceRef::<Rich>::new(iri(A), named(G)).unwrap();
    let mut value = Rich {
        score: ModelLiteral(5),
        note: None,
        terms: Vec::new(),
        members: vec![iri(B)],
    };
    let candidate = RICH_FIELDS[1].predicate;
    let write = |value: &Rich| {
        write_resource(
            &mapping,
            &reference,
            value,
            &StatementLayer::default(),
            |_, _| Ok(iri(candidate)),
        )
    };
    let written = write(&value).unwrap();
    let reread = reference.follow(&written, &mapping).unwrap().unwrap();
    let [spine] = reread.statements.list_spines() else {
        panic!("missing list spine")
    };
    assert_eq!(spine.cells[0].identity, iri(candidate));
    value.note = Some(iri(C));
    assert!(matches!(
        write(&value),
        Err(Fault::Field(f)) if f.location.field == "members" && matches!(f.kind, FieldFault::ListCell)
    ));
}

fn check_statements(layer: &StatementLayer) {
    const CELL: &str = "https://example.org/cell";
    let integer = |value: &str| TermValue::Literal {
        lexical_form: value.to_owned(),
        datatype: XsdDatatype::Integer.iri().to_owned(),
        language: None,
        direction: None,
    };
    let note = TermValue::Literal {
        lexical_form: "مرحبا".to_owned(),
        datatype: rdf::DIR_LANG_STRING.to_owned(),
        language: Some("ar".to_owned()),
        direction: Some(RdfTextDirection::Rtl),
    };
    let expected = [
        (
            "https://example.org/cellClaim",
            true,
            C,
            CELL,
            rdf::FIRST,
            iri(B),
        ),
        (
            "https://example.org/cellQuote",
            false,
            B,
            CELL,
            rdf::FIRST,
            iri("https://example.org/foreign"),
        ),
        (
            "https://example.org/classClaim",
            true,
            C,
            A,
            rdf::TYPE,
            iri(CLASS),
        ),
        (
            "https://example.org/listClaim",
            true,
            B,
            A,
            RICH_FIELDS[3].predicate,
            iri(CELL),
        ),
        (
            "https://example.org/noteClaim",
            true,
            B,
            A,
            RICH_FIELDS[1].predicate,
            note,
        ),
        (
            "https://example.org/observed",
            true,
            B,
            A,
            SCORE,
            integer("5"),
        ),
        (
            "https://example.org/quoted",
            false,
            C,
            A,
            SCORE,
            integer("8"),
        ),
    ];
    assert_eq!(layer.reifications.len(), expected.len(), "{layer:?}");
    assert_eq!(layer.annotations.len(), expected.len(), "{layer:?}");
    for ((binding, annotation), (reifier, asserted, source, subject, predicate, object)) in layer
        .reifications
        .iter()
        .zip(&layer.annotations)
        .zip(expected)
    {
        assert_eq!(binding.binding.quad.s, iri(reifier));
        assert_eq!(binding.binding.kind, RecordKind::Reifier);
        assert_eq!(binding.binding.quad.p, iri(rdf::REIFIES));
        let TermValue::Triple { s, p, o } = &binding.binding.quad.o else {
            panic!("binding target must be a triple term");
        };
        assert_eq!(
            (&**s, &**p, &**o),
            (&iri(subject), &iri(predicate), &object)
        );
        assert_eq!(binding.binding.quad.g, Some(iri(G)));
        assert_eq!(binding.asserted, asserted);
        assert_eq!(annotation.kind, RecordKind::Annotation);
        assert_eq!(annotation.quad.s, iri(reifier));
        assert_eq!(annotation.quad.p, iri("https://example.org/source"));
        assert_eq!(annotation.quad.o, iri(source));
        assert_eq!(annotation.quad.g, Some(iri(G)));
    }
}

const NODE_FIELDS: &[Field<'static>] = &[
    SCORE_FIELD,
    Field {
        name: "next",
        predicate: "https://example.org/next",
        cardinality: Cardinality::Optional,
        value: ValueKind::Reference { class: CLASS },
    },
];

#[derive(Debug)]
struct Node {
    score: ModelLiteral<i32>,
    next: Option<ResourceRef<Self>>,
}

impl ResourceModel for Node {
    fn read<D: DatasetView>(
        read: &mut ResourceReader<'_, D>,
    ) -> Result<Self, ReadError<D::ReadError>> {
        Ok(Self {
            score: read.scalar("score")?,
            next: read.optional("next")?,
        })
    }

    fn write(&self, write: &mut ResourceWriter<'_>) -> Result<(), Fault> {
        write.scalar("score", &self.score)?;
        write.optional("next", self.next.as_ref())
    }
}

#[test]
fn references_follow_only_on_request_in_the_originating_graph() {
    assert!(
        ResourceRef::<Node>::from_term(
            iri(A),
            ValueKind::Reference { class: CLASS },
            &GraphSelector::Any
        )
        .is_err()
    );
    let ds = source(
        r"
ex:g {
    ex:a a ex:Resource ; ex:score 1 ; ex:next ex:c .
    ex:b a ex:Resource ; ex:score 2 ; ex:next ex:c .
    ex:c a ex:Resource ; ex:score 3 ; ex:next ex:a .
}
ex:h {
    ex:a a ex:Resource ; ex:score 10 ; ex:next ex:c .
    ex:c a ex:Resource ; ex:score 30, 31 .
}
",
    );
    let class_field = Field {
        predicate: rdf::TYPE,
        ..SCORE_FIELD
    };
    assert!(matches!(
        Mapping::new(CLASS, &[class_field]),
        Err(Fault::Mapping(_))
    ));
    let mapping = Mapping::new(CLASS, NODE_FIELDS).unwrap();
    let decode = |subject, graph| {
        ResourceRef::<Node>::new(iri(subject), named(graph))
            .unwrap()
            .follow(ds.as_ref(), &mapping)
            .unwrap()
            .unwrap()
            .value
    };
    for (root, expected) in [(A, 1), (B, 2)] {
        let from = decode(root, G);
        assert_eq!(from.score, ModelLiteral(expected));
        let shared = from.next.unwrap();
        assert_eq!(shared.subject(), &iri(C));
        assert_eq!(shared.graph(), &named(G));
        assert_eq!(shared.target_class(), Some(CLASS));
        let shared = shared.follow(ds.as_ref(), &mapping).unwrap().unwrap();
        assert_eq!(shared.value.score, ModelLiteral(3));
        let cycle = shared.value.next.unwrap();
        assert_eq!(cycle.subject(), &iri(A));
        assert_eq!(
            cycle
                .follow(ds.as_ref(), &mapping)
                .unwrap()
                .unwrap()
                .value
                .score,
            ModelLiteral(1)
        );
    }

    // A refused target does not prevent decoding the referring resource.
    let from = decode(A, H);
    assert_eq!(from.score, ModelLiteral(10));
    let foreign = ResourceRef::<Node>::new(iri(A), named(G)).unwrap();
    assert!(matches!(
        write_resource(&mapping, &foreign, &from, &StatementLayer::default(), |_, _| unreachable!()),
        Err(Fault::Field(failure)) if matches!(failure.kind, FieldFault::Value(_))
    ));
    let local = ResourceRef::<Node>::new(iri(A), named(H)).unwrap();
    let written = write_resource(
        &mapping,
        &local,
        &from,
        &StatementLayer::default(),
        |_, _| unreachable!(),
    )
    .unwrap();
    assert_eq!(
        local
            .follow(&written, &mapping)
            .unwrap()
            .unwrap()
            .value
            .next
            .unwrap()
            .subject(),
        &iri(C),
    );

    let error = from
        .next
        .unwrap()
        .follow(ds.as_ref(), &mapping)
        .unwrap_err();
    let ReadError::Resource(Fault::Field(failure)) = error else {
        panic!("missing field coordinates: {error}");
    };
    assert_eq!(failure.location.graph, named(H));
    assert_eq!(failure.location.subject, iri(C));
    assert_eq!(failure.location.predicate, SCORE);
    assert_eq!(failure.location.field, "score");
    assert!(matches!(
        failure.kind,
        FieldFault::Cardinality {
            expected: Cardinality::Scalar,
            actual: 2
        }
    ));
}

struct AbortField<'a> {
    dataset: &'a RdfDataset,
    predicate: TermId,
    budget: RowBudget,
}

impl DatasetView for AbortField<'_> {
    type Id = TermId;
    type ReadError = ProbeFault;
    type ProbePlan = ();
    type TermGuard<'a>
        = TermRef<'a, TermId>
    where
        Self: 'a;

    fn read_error(&self) -> Option<Self::ReadError> {
        self.budget.read_error()
    }

    fn resolve(&self, id: TermId) -> Result<Self::TermGuard<'_>, Self::ReadError> {
        self.checked_read(|this| this.dataset.resolve(id))
    }

    fn term_id_by_value(&self, value: &TermValue) -> Result<Option<TermId>, Self::ReadError> {
        self.checked_read(|this| this.dataset.term_id_by_value(value))
    }

    fn capabilities(&self) -> RdfStoreCapabilities {
        self.dataset.capabilities()
    }

    fn term_count(&self) -> u64 {
        DatasetView::term_count(self.dataset)
    }

    fn quads(&self) -> impl Iterator<Item = QuadIds> + '_ {
        self.dataset.quads()
    }

    fn probe_plan(&self, _: bool, _: bool, _: bool, _: GraphMatch) {}

    fn quads_for_pattern_with_plan(
        &self,
        (): &(),
        s: Option<TermId>,
        p: Option<TermId>,
        o: Option<TermId>,
        graph: GraphMatch,
    ) -> impl Iterator<Item = QuadIds> + '_ {
        self.quads_for_pattern(s, p, o, graph)
    }

    fn quads_for_pattern(
        &self,
        s: Option<TermId>,
        p: Option<TermId>,
        o: Option<TermId>,
        graph: GraphMatch,
    ) -> impl Iterator<Item = QuadIds> + '_ {
        self.dataset
            .quads_for_pattern(s, p, o, graph)
            .take_while(move |_| p != Some(self.predicate) || self.budget.spend())
    }
}

#[test]
fn iterator_stop_is_not_a_cardinality_conflict_or_a_successful_prefix() {
    let ds = source("ex:a a ex:Resource ; ex:score 5 . ex:b a ex:Resource ; ex:score 5, 6 .");
    let mapping = Mapping::new(CLASS, NODE_FIELDS).unwrap();
    let address = ResourceRef::<Node>::new(iri(A), GraphSelector::Default).unwrap();
    assert_eq!(
        address
            .follow(ds.as_ref(), &mapping)
            .unwrap()
            .unwrap()
            .value
            .score,
        ModelLiteral(5)
    );
    let address = ResourceRef::<Node>::new(iri(B), GraphSelector::Default).unwrap();
    let interrupted = AbortField {
        dataset: &ds,
        predicate: ds.as_ref().term_id_by_value(&iri(SCORE)).unwrap(),
        budget: RowBudget::new(1),
    };
    assert!(matches!(
        address.follow(&interrupted, &mapping),
        Err(ReadError::Dataset(ProbeFault(
            "the probe view exhausted its row budget"
        )))
    ));
}

#[test]
fn an_opaque_dataset_error_keeps_its_source_and_allows_outer_inspection() {
    struct Outer<'a>(&'a ReadError<ParseBoolError>);
    impl StructuredError for Outer<'_> {
        fn visit<'error>(&'error self, visitor: &mut dyn ErrorVisitor<'error>) {
            self.0.visit_outer(visitor);
        }
    }

    let cause = "neither true nor false".parse::<bool>().unwrap_err();
    let error = ReadError::Dataset(cause.clone());
    assert_eq!(
        error.source().unwrap().downcast_ref::<ParseBoolError>(),
        Some(&cause)
    );
    let outer = Outer(&error);
    let captured = Capture::read(&outer);
    assert_eq!(captured.code, "rdf-resource-dataset");
    assert!(matches!(
        captured.field("cause"),
        ErrorValue::Code("opaque")
    ));

    let error = ReadError::Resource(Fault::UnknownField("missing"));
    let outer = Outer(&error);
    let captured = Capture::read(&outer);
    assert_eq!(captured.code, "rdf-resource-read");
    let ErrorValue::Cause(field) = captured.field("cause") else {
        panic!("missing resource fault")
    };
    let captured = Capture::read(field);
    assert_eq!(captured.code, "rdf-resource-unknown-field");
    assert!(matches!(
        captured.field("field"),
        ErrorValue::Text("missing")
    ));
}
