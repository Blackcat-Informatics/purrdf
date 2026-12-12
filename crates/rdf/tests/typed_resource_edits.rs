// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Conflict-checked typed edits over native ordinary, reifier and annotation rows.

use std::sync::Arc;

use purrdf_core::{
    DatasetView, GraphMatchValue, GraphSelector, MutableDataset, NativeBuildError, QuadValues,
    RdfDataset, RdfDatasetBuilder, RecordKind, RecordValues, TermBox, TermValue, ViewLimits,
};
use purrdf_hash::error::ErrorValue;
use purrdf_iri::vocab::rdf;
use purrdf_model::Describe;
use purrdf_rdf::{
    NativeRdfFormat, SerializeGraph, parse_dataset,
    resource::{
        Cardinality, EditError, Fault, Field, FieldFault, Mapping, ModelLiteral, ReadError,
        ResourceModel, ResourceReader, ResourceRef, ResourceWriter, ValueKind, open_resource_edit,
    },
    serialize_dataset,
};
use purrdf_testkit::error_capture::Capture;
use purrdf_xsd::XsdDatatype;

const BASE: &str = "https://example.org/";
const CLASS: &str = "https://example.org/Book";
const AUTHOR_CLASS: &str = "https://example.org/Author";
const TITLE: &str = "https://example.org/title";
const A: &str = "https://example.org/a";
const B: &str = "https://example.org/b";
const AUTHOR: &str = "https://example.org/writer";
const G: &str = "https://example.org/g";
const H: &str = "https://example.org/h";
const EMPTY: &str = "https://example.org/empty";
const PRIOR: &str = "https://example.org/prior";
const REPLACEMENT: &str = "https://example.org/replacement";
const SOURCE: &str = "https://example.org/source";
const FORMAT: NativeRdfFormat = NativeRdfFormat::TriG;

const BOOK_FIELDS: &[Field<'static>] = &[
    Field {
        name: "title",
        predicate: TITLE,
        cardinality: Cardinality::Scalar,
        value: ValueKind::Literal {
            datatype: XsdDatatype::String,
            describe: String::describe,
        },
    },
    Field {
        name: "author",
        predicate: "https://example.org/author",
        cardinality: Cardinality::Scalar,
        value: ValueKind::Reference {
            class: AUTHOR_CLASS,
        },
    },
    Field {
        name: "score",
        predicate: "https://example.org/score",
        cardinality: Cardinality::Scalar,
        value: ValueKind::Native,
    },
];

#[derive(Debug)]
struct Author;

#[derive(Debug)]
struct Book {
    title: ModelLiteral<String>,
    author: ResourceRef<Author>,
    score: TermValue,
}

impl ResourceModel for Book {
    fn read<D: DatasetView>(
        reader: &mut ResourceReader<'_, D>,
    ) -> Result<Self, ReadError<D::ReadError>> {
        Ok(Self {
            title: reader.scalar("title")?,
            author: reader.scalar("author")?,
            score: reader.scalar("score")?,
        })
    }

    fn write(&self, writer: &mut ResourceWriter<'_>) -> Result<(), Fault> {
        writer.scalar("title", &self.title)?;
        writer.scalar("author", &self.author)?;
        writer.scalar("score", &self.score)
    }
}

fn parse(body: &str) -> Arc<RdfDataset> {
    let source = format!(
        "@prefix ex: <{BASE}> .\n@prefix rdf: <{}> .\n@prefix xsd: <{}> .\n{body}",
        rdf::NS,
        purrdf_xsd::XSD_NS
    );
    parse_dataset(source.as_bytes(), FORMAT.media_type(), None).unwrap()
}

const BOOK_SOURCE: &str = r#"
ex:g {
    ex:a a ex:Book ; ex:title "Old" ; ex:author ex:writer ; ex:score "007"^^xsd:integer ; ex:unmapped ex:keep .
    ex:b ex:author ex:writer .
    ex:writer a ex:Author .
    ex:prior rdf:reifies <<( ex:a ex:title "Old" )>> ; ex:source ex:original .
}
ex:h {
    ex:a ex:title "Other graph" .
    ex:prior rdf:reifies <<( ex:a ex:title "Other graph" )>> ; ex:source ex:other .
}
"#;

fn books() -> Arc<RdfDataset> {
    let original = parse(BOOK_SOURCE);
    let mut builder = RdfDatasetBuilder::new();
    builder.push_dataset(&original).unwrap();
    let empty = builder.intern_iri(EMPTY).unwrap();
    builder.declare_named_graph(empty).unwrap();
    builder.freeze().unwrap()
}

fn iri(value: &str) -> TermValue {
    TermValue::iri(value)
}

fn literal(lexical: &str, datatype: XsdDatatype) -> TermValue {
    TermValue::Literal {
        lexical_form: lexical.to_owned(),
        datatype: datatype.iri().to_owned(),
        language: None,
        direction: None,
    }
}

fn row(kind: RecordKind, s: &str, p: &str, o: TermValue, graph: &str) -> RecordValues {
    RecordValues {
        kind,
        quad: QuadValues::quad(iri(s), iri(p), o, iri(graph)),
    }
}

fn title(value: &str, graph: &str) -> RecordValues {
    row(
        RecordKind::Ordinary,
        A,
        TITLE,
        literal(value, XsdDatatype::String),
        graph,
    )
}

fn binding(subject: &str, asserted: &RecordValues) -> RecordValues {
    let q = &asserted.quad;
    let target = TermValue::Triple {
        s: TermBox::new(q.s.clone()),
        p: TermBox::new(q.p.clone()),
        o: TermBox::new(q.o.clone()),
    };
    RecordValues {
        kind: RecordKind::Reifier,
        quad: QuadValues {
            s: iri(subject),
            p: iri(rdf::REIFIES),
            o: target,
            g: q.g.clone(),
        },
    }
}

fn records(dataset: &MutableDataset) -> Vec<RecordValues> {
    let mut records = dataset
        .records_for_pattern(None, None, None, GraphMatchValue::Any)
        .unwrap();
    records.sort_unstable();
    records
}

#[test]
fn title_edit_preserves_unrelated_facts_and_physical_provenance_through_trig() {
    let base = books();
    let mut dataset = MutableDataset::new(Arc::clone(&base));
    let mapping = Mapping::new(CLASS, BOOK_FIELDS).unwrap();
    let address = ResourceRef::<Book>::new(iri(A), GraphSelector::Named(iri(G))).unwrap();
    let mut opened = open_resource_edit(base.as_ref(), &mapping, &address)
        .unwrap()
        .unwrap();
    assert_eq!(opened.value.author.subject(), &iri(AUTHOR));
    opened.value.title.0 = "New".to_owned();
    let plan = opened.plan(|_, _| unreachable!()).unwrap();
    assert_eq!(plan.ordinary_additions(), &[title("New", G)]);

    let before = records(&dataset);
    let new_binding = binding(REPLACEMENT, &title("New", G));
    let annotation = row(
        RecordKind::Annotation,
        REPLACEMENT,
        SOURCE,
        iri("https://example.org/verified"),
        G,
    );
    check_claim_refusals(&mut dataset, &plan, &before, &new_binding, &annotation);
    plan.apply(&mut dataset, &[new_binding.clone(), annotation.clone()])
        .unwrap();

    // Compare the complete physical set to an expected one-row ordinary patch
    // plus exactly the supplied provenance. Unrelated facts cannot disappear.
    let mut expected = before;
    expected.retain(|record| record != &title("Old", G));
    expected.extend([title("New", G), new_binding, annotation]);
    expected.sort_unstable();
    assert_eq!(records(&dataset), expected);
    assert!(dataset.has_named_graph(&iri(EMPTY)));
    let view = dataset.snapshot_view().unwrap();
    let bytes = serialize_dataset(&view, FORMAT.media_type(), SerializeGraph::Dataset).unwrap();
    let after = parse_dataset(&bytes, FORMAT.media_type(), None).unwrap();
    let reopened = address.follow(after.as_ref(), &mapping).unwrap().unwrap();
    assert_eq!(reopened.value.title.0, "New");
    assert_eq!(reopened.value.author.subject(), &iri(AUTHOR));
    assert_eq!(reopened.value.score, literal("007", XsdDatatype::Integer));
    assert_eq!(records(&MutableDataset::new(after)), expected);
}

fn check_claim_refusals(
    dataset: &mut MutableDataset,
    plan: &purrdf_rdf::resource::ResourceEditPlan<'_, Book>,
    before: &[RecordValues],
    new_binding: &RecordValues,
    annotation: &RecordValues,
) {
    let reused = binding(PRIOR, &title("New", G));
    assert_claim(
        &plan.apply(dataset, &[reused]).unwrap_err(),
        "a replacement reifier already owns statement metadata in this graph",
    );
    assert_eq!(records(dataset), before);

    // The native validator reaches this only after the ordinary replacement
    // and valid new binding have been staged, without publishing either.
    let invalid = RecordValues {
        quad: QuadValues {
            p: literal("not an IRI", XsdDatatype::String),
            ..annotation.quad.clone()
        },
        kind: RecordKind::Annotation,
    };
    assert!(matches!(
        plan.apply(dataset, &[new_binding.clone(), invalid]),
        Err(EditError::Native(_))
    ));
    assert_eq!(records(dataset), before);
    assert_eq!(dataset.added_len(), 0);
    assert_eq!(dataset.suppressed_len(), 0);
    assert!(dataset.has_named_graph(&iri(EMPTY)));
}

#[test]
fn stale_changes_are_localized_and_an_untouched_edit_needs_no_liveness_check() {
    let base = books();
    let mapping = Mapping::new(CLASS, BOOK_FIELDS).unwrap();
    let address = ResourceRef::<Book>::new(iri(A), GraphSelector::Named(iri(G))).unwrap();
    let open = || {
        open_resource_edit(base.as_ref(), &mapping, &address)
            .unwrap()
            .unwrap()
    };
    let untouched = open().plan(|_, _| unreachable!()).unwrap();
    assert!(untouched.is_empty());
    let mut empty = MutableDataset::new(parse(""));
    let prior_work = empty.work_stats();
    untouched.apply(&mut empty, &[]).unwrap();
    assert_eq!(empty.work_stats(), prior_work);

    let mut edit = open();
    edit.value.title.0 = "Planned".to_owned();
    let plan = edit.plan(|_, _| unreachable!()).unwrap();
    let mut conflicting = MutableDataset::new(Arc::clone(&base));
    assert!(conflicting.remove_record(&title("Old", G)));
    assert!(conflicting.insert_record(&title("Concurrent", G)).unwrap());
    let before = records(&conflicting);
    let Err(EditError::Resource(Fault::Field(conflict))) = plan.apply(&mut conflicting, &[]) else {
        panic!("expected a stale title");
    };
    assert_eq!(conflict.location.graph, GraphSelector::Named(iri(G)));
    assert_eq!(conflict.location.subject, iri(A));
    assert_eq!(conflict.location.field, "title");
    assert_eq!(conflict.location.predicate, TITLE);
    assert!(matches!(conflict.kind, FieldFault::Conflict));
    assert_eq!(records(&conflicting), before);

    // A newer fact on another declared field, and the same predicate in
    // another graph, do not make an unchanged title in the selected graph stale.
    let mut unrelated = MutableDataset::new(Arc::clone(&base));
    let old_score = row(
        RecordKind::Ordinary,
        A,
        "https://example.org/score",
        literal("007", XsdDatatype::Integer),
        G,
    );
    let new_score = row(
        RecordKind::Ordinary,
        A,
        "https://example.org/score",
        literal("7", XsdDatatype::Integer),
        G,
    );
    assert!(unrelated.remove_record(&old_score));
    assert!(unrelated.insert_record(&new_score).unwrap());
    let mut score_edit = open();
    score_edit.value.score = literal("8", XsdDatatype::Integer);
    let score_plan = score_edit.plan(|_, _| unreachable!()).unwrap();
    assert!(matches!(
        score_plan.apply(&mut unrelated, &[]),
        Err(EditError::Resource(Fault::Field(conflict)))
            if conflict.location.field == "score" && matches!(conflict.kind, FieldFault::Conflict)
    ));

    assert!(unrelated.remove_record(&title("Other graph", H)));
    let changed_elsewhere = title("Changed elsewhere", H);
    assert!(unrelated.insert_record(&changed_elsewhere).unwrap());
    plan.apply(&mut unrelated, &[]).unwrap();
    let after = records(&unrelated);
    assert!(after.contains(&new_score));
    assert!(after.contains(&changed_elsewhere));
    assert!(after.contains(&title("Planned", G)));
}

#[test]
fn case_only_language_edit_is_a_semantic_no_op() {
    let base = parse(&BOOK_SOURCE.replace(r#""007"^^xsd:integer"#, r#""cat"@en"#));
    let mapping = Mapping::new(CLASS, BOOK_FIELDS).unwrap();
    let address = ResourceRef::<Book>::new(iri(A), GraphSelector::Named(iri(G))).unwrap();
    let mut edit = open_resource_edit(base.as_ref(), &mapping, &address)
        .unwrap()
        .unwrap();
    let TermValue::Literal {
        language: Some(tag),
        ..
    } = &mut edit.value.score
    else {
        panic!("typed score must retain the supplied native language tag");
    };
    *tag = "EN".to_owned();
    let plan = edit.plan(|_, _| unreachable!()).unwrap();
    assert!(plan.is_empty());
    let mut current = MutableDataset::new(base);
    let before = current.work_stats();
    plan.apply(&mut current, &[]).unwrap();
    assert_eq!(current.work_stats(), before);
    assert_eq!(current.added_len(), 0);
    assert_eq!(current.suppressed_len(), 0);
}

const LIST_FIELDS: &[Field<'static>] = &[Field {
    name: "items",
    predicate: "https://example.org/items",
    cardinality: Cardinality::List,
    value: ValueKind::Native,
}];

#[derive(Debug)]
struct ListResource(Vec<TermValue>);

impl ResourceModel for ListResource {
    fn read<D: DatasetView>(
        reader: &mut ResourceReader<'_, D>,
    ) -> Result<Self, ReadError<D::ReadError>> {
        Ok(Self(reader.list("items")?))
    }

    fn write(&self, writer: &mut ResourceWriter<'_>) -> Result<(), Fault> {
        writer.list("items", &self.0)
    }
}

#[test]
fn changing_a_list_forks_its_spine_and_checks_the_shared_tail_for_staleness() {
    let base = parse(
        r"
ex:g {
    ex:a a ex:Book ; ex:items ex:headA .
    ex:b a ex:Book ; ex:items ex:headB .
    ex:headA rdf:first ex:one ; rdf:rest ex:tail .
    ex:headB rdf:first ex:two ; rdf:rest ex:tail .
    ex:tail rdf:first ex:shared ; rdf:rest rdf:nil .
}
",
    );
    let mapping = Mapping::new(CLASS, LIST_FIELDS).unwrap();
    let address = ResourceRef::<ListResource>::new(iri(A), GraphSelector::Named(iri(G))).unwrap();
    let open = || {
        open_resource_edit(base.as_ref(), &mapping, &address)
            .unwrap()
            .unwrap()
    };
    let duplicates = [
        iri("https://example.org/new"),
        iri("https://example.org/new"),
    ];
    let create_plan = |factory: fn(&Field<'_>, usize) -> Result<TermValue, Fault>| {
        let mut edit = open();
        edit.value.0 = duplicates.to_vec();
        edit.plan(factory).unwrap()
    };
    // One member reuses a retained cell; the other is fresh, so only the reuse
    // can be the cause of the refusal.
    let reused = create_plan(|_, i| {
        Ok(if i == 0 {
            iri("https://example.org/tail")
        } else {
            iri(&format!("{BASE}cell-{i}"))
        })
    });
    let plan = create_plan(|_, i| Ok(iri(&format!("{BASE}cell-{i}"))));
    let mut stale = MutableDataset::new(Arc::clone(&base));
    let shared = row(
        RecordKind::Ordinary,
        "https://example.org/tail",
        rdf::FIRST,
        iri("https://example.org/shared"),
        G,
    );
    assert!(stale.remove_record(&shared));
    let changed = row(
        RecordKind::Ordinary,
        "https://example.org/tail",
        rdf::FIRST,
        iri("https://example.org/moved"),
        G,
    );
    assert!(stale.insert_record(&changed).unwrap());
    assert!(
        matches!(plan.apply(&mut stale, &[]), Err(EditError::Resource(Fault::Field(conflict)))
        if conflict.location.field == "items" && matches!(conflict.kind, FieldFault::Conflict))
    );

    let mut valid = MutableDataset::new(base);
    let before = records(&valid);
    assert!(matches!(
        reused.apply(&mut valid, &[]),
        Err(EditError::Native(_))
    ));
    assert_eq!(records(&valid), before);
    plan.apply(&mut valid, &[]).unwrap();
    let current = valid.snapshot_view().unwrap();
    assert_eq!(
        address.follow(&current, &mapping).unwrap().unwrap().value.0,
        duplicates
    );
    let other = ResourceRef::<ListResource>::new(iri(B), GraphSelector::Named(iri(G))).unwrap();
    assert_eq!(
        other.follow(&current, &mapping).unwrap().unwrap().value.0,
        [
            iri("https://example.org/two"),
            iri("https://example.org/shared")
        ]
    );
    assert!(records(&valid).contains(&shared));
}

const CELL_FIELDS: &[Field<'static>] = &[
    LIST_FIELDS[0],
    Field {
        name: "first",
        predicate: rdf::FIRST,
        cardinality: Cardinality::Optional,
        value: ValueKind::Native,
    },
    Field {
        name: "rest",
        predicate: rdf::REST,
        cardinality: Cardinality::Optional,
        value: ValueKind::Native,
    },
    Field {
        name: "note",
        predicate: SOURCE,
        cardinality: Cardinality::Scalar,
        value: ValueKind::Native,
    },
];

#[derive(Debug)]
struct ListCellResource {
    items: Vec<TermValue>,
    first: Option<TermValue>,
    rest: Option<TermValue>,
    note: TermValue,
}

impl ResourceModel for ListCellResource {
    fn read<D: DatasetView>(
        reader: &mut ResourceReader<'_, D>,
    ) -> Result<Self, ReadError<D::ReadError>> {
        Ok(Self {
            items: reader.list("items")?,
            first: reader.optional("first")?,
            rest: reader.optional("rest")?,
            note: reader.scalar("note")?,
        })
    }

    fn write(&self, writer: &mut ResourceWriter<'_>) -> Result<(), Fault> {
        writer.list("items", &self.items)?;
        writer.optional("first", self.first.as_ref())?;
        writer.optional("rest", self.rest.as_ref())?;
        writer.scalar("note", &self.note)
    }
}

#[test]
fn mapped_cell_fields_cannot_rewrite_an_opened_spine() {
    let base = parse(
        r"
ex:g {
    ex:a a ex:Book ; ex:items ex:head ; rdf:first ex:tailItem ; rdf:rest rdf:nil ; ex:source ex:old .
    ex:b a ex:Book ; ex:items ex:head .
    ex:head rdf:first ex:firstItem ; rdf:rest ex:a .
}
",
    );
    let mapping = Mapping::new(CLASS, CELL_FIELDS).unwrap();
    let address =
        ResourceRef::<ListCellResource>::new(iri(A), GraphSelector::Named(iri(G))).unwrap();
    let open = || {
        open_resource_edit(base.as_ref(), &mapping, &address)
            .unwrap()
            .unwrap()
    };

    let mut edit = open();
    assert_eq!(edit.value.items.len(), 2);
    edit.value.first = Some(iri(REPLACEMENT));
    assert!(matches!(
        edit.plan(|_, _| unreachable!()),
        Err(Fault::Field(failure)) if failure.location.field == "first"
            && matches!(failure.kind, FieldFault::ListIdentity)
    ));

    let mut edit = open();
    edit.value.items = vec![iri(REPLACEMENT)];
    edit.value.rest = Some(iri(REPLACEMENT));
    assert!(matches!(
        edit.plan(|_, _| panic!("the conflict must precede fresh-cell generation")),
        Err(Fault::Field(failure)) if failure.location.field == "rest"
            && matches!(failure.kind, FieldFault::ListIdentity)
    ));

    let mut edit = open();
    let original_items = edit.value.items.clone();
    edit.value.items = vec![iri(REPLACEMENT)];
    edit.value.note = iri(PRIOR);
    let plan = edit
        .plan(|_, _| Ok(iri("https://example.org/fresh")))
        .unwrap();
    let mut dataset = MutableDataset::new(Arc::clone(&base));
    plan.apply(&mut dataset, &[]).unwrap();
    let view = dataset.snapshot_view().unwrap();
    let changed = address.follow(&view, &mapping).unwrap().unwrap().value;
    assert_eq!(changed.items, [iri(REPLACEMENT)]);
    assert_eq!(changed.note, iri(PRIOR));

    let shared = ResourceRef::<ListResource>::new(iri(B), GraphSelector::Named(iri(G))).unwrap();
    let shared_mapping = Mapping::new(CLASS, LIST_FIELDS).unwrap();
    let unchanged = shared.follow(&view, &shared_mapping).unwrap().unwrap();
    assert_eq!(unchanged.value.0, original_items);
}

#[test]
fn an_opened_empty_list_protects_its_terminator_in_the_selected_graph() {
    let base = parse(
        r"
ex:g { rdf:nil a ex:Book ; ex:items rdf:nil ; ex:source ex:old . }
ex:h { rdf:nil rdf:first ex:other . }
",
    );
    let mapping = Mapping::new(CLASS, CELL_FIELDS).unwrap();
    let address =
        ResourceRef::<ListCellResource>::new(iri(rdf::NIL), GraphSelector::Named(iri(G))).unwrap();
    let open = || {
        open_resource_edit(base.as_ref(), &mapping, &address)
            .unwrap()
            .unwrap()
    };
    let mut edit = open();
    assert_eq!(edit.value.items, Vec::<TermValue>::new());
    edit.value.first = Some(iri(REPLACEMENT));
    assert!(matches!(
        edit.plan(|_, _| unreachable!()),
        Err(Fault::Field(failure)) if failure.location.field == "first"
            && failure.location.graph == GraphSelector::Named(iri(G))
            && matches!(failure.kind, FieldFault::ListIdentity)
    ));

    let mut edit = open();
    edit.value.note = iri(PRIOR);
    let plan = edit.plan(|_, _| unreachable!()).unwrap();
    let mut dataset = MutableDataset::new(Arc::clone(&base));
    plan.apply(&mut dataset, &[]).unwrap();
    let view = dataset.snapshot_view().unwrap();
    let changed = address.follow(&view, &mapping).unwrap().unwrap().value;
    assert_eq!(changed.items, Vec::<TermValue>::new());
    assert_eq!(changed.first, None);
    assert_eq!(changed.note, iri(PRIOR));
    assert!(records(&dataset).contains(&row(
        RecordKind::Ordinary,
        rdf::NIL,
        rdf::FIRST,
        iri("https://example.org/other"),
        H,
    )));
}

const EDGE_FIELDS: &[Field<'static>] = &[CELL_FIELDS[1], CELL_FIELDS[2], CELL_FIELDS[3]];

#[derive(Debug)]
struct EdgeFields {
    first: Option<TermValue>,
    rest: Option<TermValue>,
    note: TermValue,
}

impl ResourceModel for EdgeFields {
    fn read<D: DatasetView>(
        reader: &mut ResourceReader<'_, D>,
    ) -> Result<Self, ReadError<D::ReadError>> {
        Ok(Self {
            first: reader.optional("first")?,
            rest: reader.optional("rest")?,
            note: reader.scalar("note")?,
        })
    }

    fn write(&self, writer: &mut ResourceWriter<'_>) -> Result<(), Fault> {
        writer.optional("first", self.first.as_ref())?;
        writer.optional("rest", self.rest.as_ref())?;
        writer.scalar("note", &self.note)
    }
}

#[test]
fn the_list_terminator_refuses_any_edge_even_without_a_list_field() {
    let base = parse(
        r"
ex:g {
    rdf:nil a ex:Book ; ex:source ex:old .
    ex:a a ex:Book ; ex:source ex:old .
    ex:b a ex:Book ; ex:items rdf:nil .
}
",
    );
    let mapping = Mapping::new(CLASS, EDGE_FIELDS).unwrap();
    let nil = ResourceRef::<EdgeFields>::new(iri(rdf::NIL), GraphSelector::Named(iri(G))).unwrap();
    let book = ResourceRef::<EdgeFields>::new(iri(A), GraphSelector::Named(iri(G))).unwrap();
    let open = |address| {
        open_resource_edit(base.as_ref(), &mapping, address)
            .unwrap()
            .unwrap()
    };
    let mut edit = open(&nil);
    edit.value.first = Some(iri(REPLACEMENT));
    assert!(matches!(
        edit.plan(|_, _| unreachable!()),
        Err(Fault::Field(failure)) if failure.location.field == "first"
            && matches!(failure.kind, FieldFault::ListIdentity)
    ));

    // The terminator keeps accepting an ordinary field, and another resource
    // keeps accepting a first edge.
    let mut edit = open(&nil);
    edit.value.note = iri(PRIOR);
    let mut dataset = MutableDataset::new(Arc::clone(&base));
    edit.plan(|_, _| unreachable!())
        .unwrap()
        .apply(&mut dataset, &[])
        .unwrap();
    let mut edit = open(&book);
    edit.value.first = Some(iri(REPLACEMENT));
    edit.plan(|_, _| unreachable!())
        .unwrap()
        .apply(&mut dataset, &[])
        .unwrap();

    // Removing an edge the terminator already carries repairs it and is valid.
    let broken = parse(
        r"
ex:g { rdf:nil a ex:Book ; rdf:first ex:stray ; ex:source ex:old . }
",
    );
    let mut edit = open_resource_edit(broken.as_ref(), &mapping, &nil)
        .unwrap()
        .unwrap();
    assert_eq!(edit.value.first, Some(iri("https://example.org/stray")));
    edit.value.first = None;
    let mut repaired = MutableDataset::new(Arc::clone(&broken));
    edit.plan(|_, _| unreachable!())
        .unwrap()
        .apply(&mut repaired, &[])
        .unwrap();
    assert!(
        !records(&repaired)
            .iter()
            .any(|record| record.quad.p == iri(rdf::FIRST))
    );

    // Clearing one of two stray edges is a partial repair and stays valid.
    let both = parse(
        r"
ex:g { rdf:nil a ex:Book ; rdf:first ex:stray ; rdf:rest ex:stray ; ex:source ex:old . }
",
    );
    let mut edit = open_resource_edit(both.as_ref(), &mapping, &nil)
        .unwrap()
        .unwrap();
    edit.value.first = None;
    let mut partial = MutableDataset::new(Arc::clone(&both));
    edit.plan(|_, _| unreachable!())
        .unwrap()
        .apply(&mut partial, &[])
        .unwrap();
    let rows = records(&partial);
    assert!(!rows.iter().any(|record| record.quad.p == iri(rdf::FIRST)));
    assert!(rows.iter().any(|record| record.quad.p == iri(rdf::REST)));

    // Swapping the stray edge for the other edge adds an edge, even though the
    // field that gained it is not the one that held the stray edge.
    let mut edit = open_resource_edit(broken.as_ref(), &mapping, &nil)
        .unwrap()
        .unwrap();
    edit.value.first = None;
    edit.value.rest = Some(iri(REPLACEMENT));
    assert!(matches!(
        edit.plan(|_, _| unreachable!()),
        Err(Fault::Field(failure)) if failure.location.field == "rest"
            && matches!(failure.kind, FieldFault::ListIdentity)
    ));
}

#[test]
fn apply_with_limits_uses_the_callers_snapshot_ceilings() {
    let base = books();
    let mapping = Mapping::new(CLASS, BOOK_FIELDS).unwrap();
    let address = ResourceRef::<Book>::new(iri(A), GraphSelector::Named(iri(G))).unwrap();
    let mut edit = open_resource_edit(base.as_ref(), &mapping, &address)
        .unwrap()
        .unwrap();
    edit.value.title.0 = "New".to_owned();
    let plan = edit.plan(|_, _| unreachable!()).unwrap();

    let tight = ViewLimits {
        max_rows: 1,
        ..ViewLimits::default()
    };
    let mut dataset = MutableDataset::new(Arc::clone(&base));
    let before = records(&dataset);
    assert!(matches!(
        plan.apply_with_limits(&mut dataset, &[], tight),
        Err(EditError::Native(_))
    ));
    assert_eq!(records(&dataset), before);

    plan.apply_with_limits(&mut dataset, &[], ViewLimits::default())
        .unwrap();
    assert!(records(&dataset).contains(&title("New", G)));
}

/// Assert a claim refusal carries exactly this reason.
fn assert_claim(error: &EditError, reason: &str) {
    let captured = Capture::read(error);
    assert_eq!(captured.code, "rdf-resource-edit-claim");
    assert!(matches!(captured.field("reason"), ErrorValue::Text(text) if text == reason));
}

#[test]
fn a_plan_refuses_a_resource_whose_class_assertion_is_gone_in_the_selected_graph() {
    let base = books();
    let mapping = Mapping::new(CLASS, BOOK_FIELDS).unwrap();
    let address = ResourceRef::<Book>::new(iri(A), GraphSelector::Named(iri(G))).unwrap();
    let mut edit = open_resource_edit(base.as_ref(), &mapping, &address)
        .unwrap()
        .unwrap();
    edit.value.title.0 = "New".to_owned();
    let plan = edit.plan(|_, _| unreachable!()).unwrap();

    // The class assertion survives only in another graph, which must not count.
    let class_in = |graph: &str| row(RecordKind::Ordinary, A, rdf::TYPE, iri(CLASS), graph);
    let mut gone = MutableDataset::new(Arc::clone(&base));
    assert!(gone.remove_record(&class_in(G)));
    assert!(gone.insert_record(&class_in(H)).unwrap());
    let before = records(&gone);
    let error = plan.apply(&mut gone, &[]).unwrap_err();
    assert!(matches!(error, EditError::ResourceMissing));
    assert_eq!(
        Capture::read(&error).code,
        "rdf-resource-edit-resource-missing"
    );
    assert_eq!(records(&gone), before);

    // Restoring the assertion in the selected graph lets the same plan apply.
    assert!(gone.remove_record(&class_in(H)));
    assert!(gone.insert_record(&class_in(G)).unwrap());
    plan.apply(&mut gone, &[]).unwrap();
    assert!(records(&gone).contains(&title("New", G)));
    let mut untouched = MutableDataset::new(base);
    plan.apply(&mut untouched, &[]).unwrap();
    assert!(records(&untouched).contains(&title("New", G)));
}

#[test]
fn claims_that_do_not_describe_an_added_assertion_are_refused_and_valid_claims_apply() {
    let base = books();
    let mapping = Mapping::new(CLASS, BOOK_FIELDS).unwrap();
    let address = ResourceRef::<Book>::new(iri(A), GraphSelector::Named(iri(G))).unwrap();
    let open = || {
        open_resource_edit(base.as_ref(), &mapping, &address)
            .unwrap()
            .unwrap()
    };
    let mut edit = open();
    edit.value.title.0 = "New".to_owned();
    let plan = edit.plan(|_, _| unreachable!()).unwrap();
    let untouched = open().plan(|_, _| unreachable!()).unwrap();

    let valid_binding = binding(REPLACEMENT, &title("New", G));
    let valid_annotation = row(
        RecordKind::Annotation,
        REPLACEMENT,
        SOURCE,
        iri("https://example.org/verified"),
        G,
    );
    let refused: [(&str, &[RecordValues]); 4] = [
        (
            "a replacement claim must name the selected graph",
            &[binding(REPLACEMENT, &title("New", H))],
        ),
        (
            "a replacement claim must target an added assertion",
            &[binding(REPLACEMENT, &title("Old", G))],
        ),
        (
            "an annotation must name a supplied replacement reifier",
            std::slice::from_ref(&valid_annotation),
        ),
        (
            "replacement claims must be reifier or annotation records",
            &[title("New", G)],
        ),
    ];
    let mut dataset = MutableDataset::new(Arc::clone(&base));
    let before = records(&dataset);
    for (reason, claims) in refused {
        let error = plan.apply(&mut dataset, claims).unwrap_err();
        assert_claim(&error, reason);
        assert_eq!(records(&dataset), before);
        assert_eq!((dataset.added_len(), dataset.suppressed_len()), (0, 0));
    }

    // An edit that changes nothing has no assertion for a claim to describe.
    let mut empty = MutableDataset::new(Arc::clone(&base));
    let error = untouched
        .apply(&mut empty, std::slice::from_ref(&valid_binding))
        .unwrap_err();
    assert_claim(&error, "an empty edit has no replacement targets");
    assert_eq!(records(&empty), before);
    untouched.apply(&mut empty, &[]).unwrap();

    plan.apply(
        &mut dataset,
        &[valid_binding.clone(), valid_annotation.clone()],
    )
    .unwrap();
    let after = records(&dataset);
    assert!(after.contains(&title("New", G)));
    assert!(after.contains(&valid_binding));
    assert!(after.contains(&valid_annotation));
}

#[test]
fn a_record_patch_refuses_overlap_and_a_foreign_graph_and_accepts_the_neighbouring_patch() {
    let base = books();
    let graph = iri(G);
    let mut dataset = MutableDataset::new(Arc::clone(&base));
    let before = records(&dataset);
    let old = title("Old", G);
    let new = title("New", G);
    let diagnostic = |result: Result<(), NativeBuildError>| match result {
        Err(NativeBuildError::Diagnostic(diag)) => diag.code,
        other => panic!("expected a patch diagnostic, got {other:?}"),
    };

    assert_eq!(
        diagnostic(dataset.apply_record_patch(
            Some(&graph),
            std::slice::from_ref(&old),
            std::slice::from_ref(&old),
            &[]
        )),
        "rdf-ir-patch-overlap"
    );
    assert_eq!(
        diagnostic(dataset.apply_record_patch(
            Some(&graph),
            &[],
            std::slice::from_ref(&title("New", H)),
            &[]
        )),
        "rdf-ir-patch-graph"
    );
    assert_eq!(
        diagnostic(dataset.apply_record_patch(
            Some(&graph),
            std::slice::from_ref(&title("Other graph", H)),
            &[],
            &[]
        )),
        "rdf-ir-patch-graph"
    );
    assert_eq!(records(&dataset), before);
    assert_eq!((dataset.added_len(), dataset.suppressed_len()), (0, 0));

    dataset
        .apply_record_patch(
            Some(&graph),
            std::slice::from_ref(&old),
            std::slice::from_ref(&new),
            &[],
        )
        .unwrap();
    let after = records(&dataset);
    assert!(after.contains(&new));
    assert!(!after.contains(&old));
}
