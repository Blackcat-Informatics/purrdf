// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Native RDF and direct Cap’n Proto transport preserve their ownership boundaries.

use capnp::message::Builder;
use purrdf_capnp::{
    Dimension, Document, Error, Limits, Payload, Position, Term, Unpacked, VERSION, WriteError,
    import_datasets, import_term, rdf_capnp, write_dataset, write_term,
};
use purrdf_core::ir::{BlankScope, RdfDatasetBuilder, TermValue};
use purrdf_core::{RdfLiteral, datatype::XSD_INTEGER, vocab::rdf};
use purrdf_events::TextDirection;
use purrdf_hash::error::ErrorValue;
use purrdf_testkit::error_capture::Capture;

const NAMESPACE: &str = "https://example.org/";
const SUBJECT: &str = "https://example.org/subject";
const PREDICATE: &str = "https://example.org/predicate";
const GRAPH: &str = "https://example.org/graph";
const EMPTY: &str = "https://example.org/unoccupied";
const REIFIER: &str = "https://example.org/reifier";
const CDT_LIST: &str = "http://w3id.org/awslabs/neptune/SPARQL-CDTs/List";

fn source() -> RdfDatasetBuilder {
    let mut input = RdfDatasetBuilder::default();
    let subject = input.intern_iri(SUBJECT).unwrap();
    let predicate = input.intern_iri(PREDICATE).unwrap();
    let graph = input.intern_iri(GRAPH).unwrap();
    let empty = input.intern_iri(EMPTY).unwrap();
    let reifier = input.intern_iri(REIFIER).unwrap();
    let blank = input.intern_blank("same", BlankScope(7)).unwrap();
    let numeric = input
        .intern_literal(RdfLiteral::typed("01", XSD_INTEGER))
        .unwrap();
    let other_numeric = input
        .intern_literal(RdfLiteral::typed("1", XSD_INTEGER))
        .unwrap();
    let language = input
        .intern_literal(RdfLiteral::language_tagged("chat", "Fr"))
        .unwrap();
    let directed = input
        .intern_literal(RdfLiteral {
            lexical_form: "قط".into(),
            datatype: None,
            language: Some("ar".into()),
            direction: Some(TextDirection::Rtl),
        })
        .unwrap();
    let inner = input.intern_triple(subject, predicate, numeric).unwrap();
    let outer = input.intern_triple(blank, predicate, inner).unwrap();
    input.push_quad(subject, predicate, numeric, None).unwrap();
    input
        .push_quad(blank, predicate, outer, Some(graph))
        .unwrap();
    input
        .push_quad(subject, predicate, other_numeric, Some(graph))
        .unwrap();
    input
        .push_quad(blank, predicate, language, Some(graph))
        .unwrap();
    input
        .push_reifier_in_graph(reifier, outer, Some(graph))
        .unwrap();
    input
        .push_annotation_in_graph(reifier, predicate, directed, Some(graph))
        .unwrap();
    input.declare_named_graph(empty).unwrap();
    input
}

fn view_from_builder(message: &Builder<capnp::message::HeapAllocator>) -> Document<'_> {
    Document::from_reader(message.get_root_as_reader().unwrap(), Limits::default()).unwrap()
}

#[test]
fn dataset_wire_ids_resolve_values_and_preserve_each_graph_layer() {
    let original = source().freeze().unwrap();
    let mut first = Builder::new_default();
    let mut second = Builder::new_default();
    let receipt =
        write_dataset(original.as_ref(), &mut first.init_root(), Limits::default()).unwrap();
    assert!(receipt.terms > 8);
    write_dataset(
        original.as_ref(),
        &mut second.init_root(),
        Limits::default(),
    )
    .unwrap();
    let bytes = capnp::serialize::write_message_to_words(&first);
    assert_eq!(capnp::serialize::write_message_to_words(&second), bytes);
    let input = Unpacked::open(&bytes, Limits::default()).unwrap();
    let document = input.document().unwrap();
    assert!(matches!(document.payload(), Payload::Dataset));
    assert_eq!(document.terms().len() as usize, receipt.terms);
    let recovered = import_datasets([document], Limits::default()).unwrap();
    assert_eq!(recovered.quad_count(), 4);
    assert_eq!(recovered.named_graphs().count(), 2);
    let graph = recovered.term_id_by_iri(GRAPH).unwrap();
    let empty = recovered.term_id_by_iri(EMPTY).unwrap();
    assert!(recovered.named_graphs().any(|id| id == empty));
    let reifier = recovered.reifier_quads().next().unwrap();
    let annotation = recovered.annotation_quads().next().unwrap();
    assert_eq!((reifier.g, annotation.g), (Some(graph), Some(graph)));
    assert_eq!(reifier.s, annotation.s);
    assert_eq!(recovered.term_id_by_iri(REIFIER), Some(reifier.s));
    let expected = TermValue::Literal {
        lexical_form: "قط".into(),
        datatype: rdf::DIR_LANG_STRING.into(),
        language: Some("ar".into()),
        direction: Some(TextDirection::Rtl),
    };
    assert_eq!(recovered.term_value(annotation.o), expected);
    assert!(
        recovered
            .term_id_by_literal("chat", rdf::LANG_STRING, Some("fr"), None)
            .is_some()
    );
    let first = recovered
        .term_id_by_literal("01", XSD_INTEGER, None, None)
        .unwrap();
    let second = recovered
        .term_id_by_literal("1", XSD_INTEGER, None, None)
        .unwrap();
    assert_ne!(first, second);

    let asserted = recovered.quads().find(|row| row.g.is_none()).unwrap();
    assert_eq!(asserted.o, first);
    let expected_inner = recovered
        .term_id_by_triple(asserted.s, asserted.p, asserted.o)
        .unwrap();
    let TermValue::Triple { o, .. } = recovered.term_value(reifier.o) else {
        panic!("the reifier must target a triple term");
    };
    assert_eq!(*o, recovered.term_value(expected_inner));
    assert!(
        !recovered
            .quads()
            .any(|row| row.s == reifier.s || row.g == Some(empty))
    );
    assert!(recovered.quads().any(|row| row.o == reifier.o));
}

fn blank_graph(scope: u32, object: &str) -> Builder<capnp::message::HeapAllocator> {
    let mut message = Builder::new_default();
    let mut root = message.init_root::<rdf_capnp::message::Builder<'_>>();
    root.set_version(VERSION);
    let mut data = root.init_dataset();
    let mut terms = data.reborrow().init_terms(3);
    let mut blank = terms.reborrow().get(0).init_blank();
    blank.set_label("shared");
    blank.set_scope(scope);
    terms.reborrow().get(1).set_iri(PREDICATE);
    terms.get(2).set_iri(object);
    let mut statement = data.reborrow().init_asserted(1).get(0);
    statement.set_subject(1);
    statement.set_predicate(2);
    statement.set_object(3);
    data.init_named_graphs(1).set(0, 1);
    message
}

#[test]
fn independent_messages_do_not_share_ids_or_blank_scopes() {
    let first = blank_graph(41, "https://example.org/first");
    let second = blank_graph(41, "https://example.org/second");
    let joined = import_datasets(
        [view_from_builder(&first), view_from_builder(&second)],
        Limits::default(),
    )
    .unwrap();
    let rows: Vec<_> = joined.quads().collect();
    assert_eq!(rows.len(), 2);
    assert_ne!(rows[0].s, rows[1].s);
    assert_ne!(rows[0].o, rows[1].o);
    assert_eq!(rows[0].p, rows[1].p);
    let graphs: Vec<_> = joined.named_graphs().collect();
    for row in rows {
        assert!(graphs.contains(&row.s));
        assert!(
            matches!(joined.term_value(row.s), TermValue::Blank { label, .. } if label == "shared")
        );
    }
}

#[test]
fn composite_literal_blanks_follow_their_own_message_scope() {
    use purrdf_core::cdt_blank::{BlankBinding, cdt_embedded_blanks};
    use purrdf_core::ir::TermRef;
    let mut native = RdfDatasetBuilder::default();
    let scope = BlankScope(11);
    let subject = native.intern_blank("shared", scope).unwrap();
    let predicate = native.intern_iri(PREDICATE).unwrap();
    let object = native
        .intern_literal_bound(
            RdfLiteral::typed("[_:shared]", CDT_LIST),
            BlankBinding::Ambient(scope),
        )
        .unwrap();
    native.push_quad(subject, predicate, object, None).unwrap();
    let native = native.freeze().unwrap();
    let mut message = Builder::new_default();
    write_dataset(native.as_ref(), &mut message.init_root(), Limits::default()).unwrap();
    let document = view_from_builder(&message);
    let joined = import_datasets([document, document], Limits::default()).unwrap();
    assert_eq!(joined.quad_count(), 2);
    for row in joined.quads() {
        let TermRef::Blank { label, scope } = joined.resolve(row.s) else {
            panic!("blank subject");
        };
        let TermRef::Literal { lexical, .. } = joined.resolve(row.o) else {
            panic!("composite literal");
        };
        assert_eq!(
            cdt_embedded_blanks(lexical, CDT_LIST),
            [(label.into(), scope)]
        );
    }
}

fn triple_term(predicate: u32) -> Builder<capnp::message::HeapAllocator> {
    let mut message = Builder::new_default();
    let mut root = message.init_root::<rdf_capnp::message::Builder<'_>>();
    root.set_version(VERSION);
    let mut term = root.init_term();
    term.set_root(4);
    let mut rows = term.init_terms(4);
    rows.reborrow().get(0).set_iri(SUBJECT);
    rows.reborrow().get(1).set_iri(PREDICATE);
    let mut inner = rows.reborrow().get(2).init_triple();
    inner.set_subject(1);
    inner.set_predicate(2);
    inner.set_object(1);
    let mut outer = rows.get(3).init_triple();
    outer.set_subject(1);
    outer.set_predicate(predicate);
    outer.set_object(3);
    message
}

#[test]
fn declared_datatype_agrees_with_language_and_direction() {
    fn directed_literal(datatype: &str) -> Builder<capnp::message::HeapAllocator> {
        let mut message = Builder::new_default();
        let mut root = message.init_root::<rdf_capnp::message::Builder<'_>>();
        root.set_version(VERSION);
        let mut term = root.init_term();
        term.set_root(2);
        let mut rows = term.init_terms(2);
        rows.reborrow().get(0).set_iri(datatype);
        let mut literal = rows.get(1).init_literal();
        literal.set_lexical("chat");
        literal.set_datatype(1);
        literal.set_language("fr");
        literal.set_direction(purrdf_capnp::terms_capnp::Direction::Ltr);
        message
    }

    let valid = directed_literal(rdf::DIR_LANG_STRING);
    assert!(import_term(view_from_builder(&valid), Limits::default()).is_ok());
    let mismatched = directed_literal(rdf::LANG_STRING);
    assert!(matches!(
        import_term(view_from_builder(&mismatched), Limits::default()),
        Err(Error::Kind(Position::Datatype))
    ));
}

#[test]
fn a_shared_term_is_charged_by_expansion_and_checked_before_materialization() {
    let shared = triple_term(2);
    let document = view_from_builder(&shared);
    let close = Limits {
        expanded_nodes: 7,
        ..Limits::default()
    };
    let refused = Limits {
        expanded_nodes: 6,
        ..close
    };
    assert!(matches!(
        import_term(document, refused),
        Err(Error::Limit {
            dimension: Dimension::ExpandedNodes,
            used: 7,
            limit: 6
        })
    ));
    let term = import_term(document, close).unwrap();
    let TermValue::Triple { o, .. } = term else {
        panic!("a triple term");
    };
    assert!(matches!(*o, TermValue::Triple { .. }));

    let self_reference = triple_term(4);
    assert!(matches!(
        import_term(view_from_builder(&self_reference), close),
        Err(Error::Reference {
            position: Position::Predicate,
            reference: 4,
            maximum: 3
        })
    ));
    let wrong_kind = triple_term(3);
    assert!(matches!(
        import_term(view_from_builder(&wrong_kind), close),
        Err(Error::Kind(Position::Predicate))
    ));

    let terms = shared
        .get_root_as_reader::<rdf_capnp::message::Reader<'_>>()
        .unwrap();
    let rdf_capnp::message::Which::Term(terms) = terms.which().unwrap() else {
        panic!("one term payload");
    };
    let mut message = Builder::new_default();
    let mut envelope = message.init_root::<rdf_capnp::message::Builder<'_>>();
    envelope.set_version(VERSION);
    let mut dataset = envelope.init_dataset();
    dataset
        .set_terms(terms.unwrap().get_terms().unwrap())
        .unwrap();
    let mut rows = dataset.init_asserted(2);
    for (at, graph) in [0, 1].into_iter().enumerate() {
        let mut row = rows.reborrow().get(u32::try_from(at).unwrap());
        row.set_subject(1);
        row.set_predicate(2);
        row.set_object(4);
        row.set_graph(graph);
    }
    let shared_subtree = view_from_builder(&message);
    let close = Limits {
        expanded_nodes: 19,
        ..Limits::default()
    };
    let refused = Limits {
        expanded_nodes: 18,
        ..close
    };
    assert!(matches!(
        import_datasets([shared_subtree], refused),
        Err(Error::Limit {
            dimension: Dimension::ExpandedNodes,
            used: 19,
            limit: 18
        })
    ));
    let dataset = import_datasets([shared_subtree], close).unwrap();
    let rows: Vec<_> = dataset.quads().collect();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].o, rows[1].o);
}

#[test]
fn transport_limits_and_rdf_depth_have_separate_refusals() {
    let frame = capnp::serialize::write_message_to_words(&triple_term(2));
    let exact = Limits {
        bytes: frame.len(),
        ..Limits::default()
    };
    let short = Limits {
        bytes: frame.len() - 1,
        ..exact
    };
    assert!(matches!(
        Unpacked::open(&frame, short),
        Err(Error::Limit {
            dimension: Dimension::Bytes,
            ..
        })
    ));
    for denied in [
        Limits {
            traversal_words: 0,
            ..exact
        },
        Limits {
            transport_nesting: 0,
            ..exact
        },
    ] {
        assert!(matches!(
            Unpacked::open(&frame, denied).and_then(|reader| reader.document().map(|_| ())),
            Err(Error::Transport(_))
        ));
    }
    let opened = Unpacked::open(&frame, exact).unwrap();
    let document = opened.document().unwrap();
    assert!(matches!(
        import_term(
            document,
            Limits {
                working_bytes: 0,
                ..exact
            }
        ),
        Err(Error::Storage(
            purrdf_lex::allocation::StorageError::AdmissionFailed
        ))
    ));
    assert!(matches!(
        import_term(
            document,
            Limits {
                term_depth: 2,
                ..Limits::default()
            }
        ),
        Err(Error::Limit {
            dimension: Dimension::Depth,
            used: 3,
            limit: 2
        })
    ));
    assert!(
        import_term(
            document,
            Limits {
                term_depth: 3,
                ..Limits::default()
            }
        )
        .is_ok()
    );
}

#[test]
fn shallow_text_borrows_the_frame_and_invalid_text_keeps_its_cause() {
    let mut builder = Builder::new_default();
    let mut root = builder.init_root::<rdf_capnp::message::Builder<'_>>();
    root.set_version(VERSION);
    let mut term = root.init_term();
    term.set_root(1);
    term.init_terms(1).get(0).set_iri(NAMESPACE);
    let frame = capnp::serialize::write_message_to_words(&builder);
    let message = Unpacked::open(&frame, Limits::default()).unwrap();
    let document = message.document().unwrap();
    let Payload::Term(id) = document.payload() else {
        panic!("one term");
    };
    let Term::Iri(iri) = document.terms().term(id).unwrap() else {
        panic!("an IRI");
    };
    assert_eq!(iri, NAMESPACE);
    let start = frame.as_ptr().addr();
    assert!((start..start + frame.len()).contains(&iri.as_ptr().addr()));
    assert_eq!(
        import_term(document, Limits::default()).unwrap(),
        TermValue::Iri(NAMESPACE.into())
    );

    let mut root = builder
        .get_root::<rdf_capnp::message::Builder<'_>>()
        .unwrap();
    let mut term = root.reborrow().init_term();
    term.set_root(1);
    term.init_terms(1)
        .get(0)
        .set_iri(capnp::text::Reader(&[0xff]));
    assert!(matches!(
        import_term(view_from_builder(&builder), Limits::default()),
        Err(Error::Utf8(_))
    ));
}

#[test]
fn refusal_during_write_preflight_leaves_existing_builder_unmodified() {
    let dataset = source().freeze().unwrap();
    let root = dataset.term_id_by_iri(SUBJECT).unwrap();
    let mut builder = Builder::new_default();
    let mut target = builder.init_root::<rdf_capnp::message::Builder<'_>>();
    target.set_version(17);
    let too_small = Limits {
        nodes: 0,
        ..Limits::default()
    };
    let refused = write_term(dataset.as_ref(), root, &mut target, too_small)
        .expect_err("a zero node ceiling refuses the term");
    assert!(
        matches!(refused, WriteError::Preflight(Error::Limit { .. })),
        "{refused:?}"
    );
    let refusal = Capture::read(&refused);
    assert_eq!(refusal.code, "capnp-write-preflight");
    let limit = refusal.child("cause");
    assert_eq!(limit.code, "rdf-capnp-limit");
    assert!(matches!(
        limit.field("dimension"),
        ErrorValue::Code("nodes")
    ));
    assert!(matches!(limit.field("limit"), ErrorValue::Unsigned(0)));
    assert!(matches!(limit.field("used"), ErrorValue::Unsigned(used) if used >= 1));
    assert_eq!(target.reborrow().get_version(), 17);
    write_term(dataset.as_ref(), root, &mut target, Limits::default()).unwrap();
    assert_eq!(target.get_version(), VERSION);
}

#[test]
fn old_reader_accepts_added_fields_but_not_an_unknown_arm() {
    #[repr(align(8))]
    struct Aligned<const N: usize>([u8; N]);
    static ADDED: Aligned<{ include_bytes!("../schema/fixtures/added.bin").len() }> =
        Aligned(*include_bytes!("../schema/fixtures/added.bin"));
    static FUTURE: Aligned<{ include_bytes!("../schema/fixtures/future.bin").len() }> =
        Aligned(*include_bytes!("../schema/fixtures/future.bin"));
    let options = Limits::default();
    let added = Unpacked::open(&ADDED.0, options).unwrap();
    assert_eq!(
        import_term(added.document().unwrap(), options).unwrap(),
        TermValue::Iri(SUBJECT.into())
    );
    let unknown = Unpacked::open(&FUTURE.0, options).unwrap();
    assert!(matches!(unknown.document(), Err(Error::UnknownArm(_))));
    let mut unset = Builder::new_default();
    unset
        .init_root::<rdf_capnp::message::Builder<'_>>()
        .set_version(VERSION);
    assert!(matches!(
        Document::from_reader(unset.get_root_as_reader().unwrap(), options),
        Err(Error::Missing("message payload"))
    ));
}
