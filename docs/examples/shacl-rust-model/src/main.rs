// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::sync::Arc;

use purrdf::{
    GraphMatchValue, MutableDataset, NativeRdfFormat, RdfDataset, SerializeGraph, TermValue,
    dataset_view::GraphSelector,
    iri::vocab::sh,
    parse_dataset,
    resource::{
        Cardinality, Fault, Field, Mapping, NativeTerm, ResourceRef, ValueKind, open_resource_edit,
        read_resource, write_resource,
    },
    serialize_dataset,
    shapes::{
        engine::{PreparedShapes, parse_shapes},
        rust_model::{ResourceShapeBinding, emit_resource_shapes, validate_resource_graph},
        shapes::{Constraint, NodeKindValue, Path, from_dataset},
        term::{NamedNode, Term},
    },
    xsd::XsdDatatype,
};

pub mod generated {
    include!(concat!(env!("OUT_DIR"), "/resource_models.rs"));
}

const BOOK: &str = "https://example.org/Book";
const BOOK_ID: &str = "https://example.org/book";
const PERSON: &str = "https://example.org/Person";
const PERSON_ID: &str = "https://example.org/person";
const RANK: &str = "https://example.org/rank";
const LIMIT: &str = "https://example.org/limit";
const OFFSET: &str = "https://example.org/offset";
const AUTHOR: &str = "https://example.org/author";
const SELECTED: &str = "https://example.org/selected";
const OTHER: &str = "https://example.org/other";
const RANK_SHAPE: &str = "https://example.org/RankShape";
const TRIG: NativeRdfFormat = NativeRdfFormat::TriG;

#[derive(purrdf::model::Model)]
#[model(crate = ::purrdf::model, resource = ::purrdf::resource)]
struct Book {
    field_rank: i128,
    field_limit: i128,
    field_offset: Option<i128>,
    field_author: ResourceRef<generated::ModelPerson>,
    field_context: Vec<NativeTerm>,
    field_muted: Vec<NativeTerm>,
    field_note_label: Option<NativeTerm>,
    field_note_label_2: Vec<NativeTerm>,
}

/// A bound field can fit its physical slot and still fail the emitted shape.
fn check_layout(
    mapping: &Mapping<'_>,
    shapes: &PreparedShapes,
    input: &Arc<RdfDataset>,
) -> Result<(), Box<dyn std::error::Error>> {
    use purrdf::model::layout::{
        FieldSpec, InstanceId, KindSpec, Layout, LayoutSpec, PhysicalSpec, PlacementSpec,
        SchemaSpec, StateImage, Value,
    };
    use purrdf::resource::{LayoutBinding, TermFidelity};

    let assignments = [("rank", 1), ("limit", 2)];
    let layout = Arc::new(Layout::compile(LayoutSpec {
        schema: SchemaSpec {
            fields: assignments
                .map(|(name, id)| {
                    FieldSpec::new(id, name.into(), KindSpec::Signed { bits: 16 }, None)
                })
                .into(),
            records: vec![],
            dictionaries: vec![],
            tables: vec![],
        },
        physical: PhysicalSpec {
            size: 4,
            placements: assignments
                .map(|(_, field)| PlacementSpec {
                    field,
                    bit_offset: u64::from(field - 1) * 16,
                    stride_bits: 0,
                    big_endian: false,
                })
                .into(),
            reserved: vec![],
        },
    })?);
    let bound = LayoutBinding::new(mapping, &layout, &assignments)?;
    let mut image = StateImage::new(Arc::clone(&layout), InstanceId([1; 16]))?;
    let mut data = MutableDataset::new(Arc::clone(input));
    let graph = TermValue::iri(SELECTED);
    let mut read_field = |name: &'static str| -> Result<_, Box<dyn std::error::Error>> {
        let field = mapping
            .fields()
            .iter()
            .find(|f| f.name == name)
            .ok_or("missing field")?;
        let rows = data.records_for_pattern(
            Some(&TermValue::iri(BOOK_ID)),
            Some(&TermValue::iri(field.predicate)),
            None,
            GraphMatchValue::Named(&graph),
        )?;
        let [row]: [_; 1] = rows.try_into().map_err(|_| "expected a scalar field")?;
        bound.write(&mut image, name, 0, Some(&row.quad.o), TermFidelity::Exact)?;
        Ok(row)
    };
    let mut rank = read_field("rank")?;
    read_field("limit")?;
    assert_eq!(image.as_bytes(), [2, 0, 10, 0]);
    let selected = GraphSelector::Named(graph);
    for (value, conforms) in [(9, true), (10, false)] {
        image.write(layout.field(1)?, 0, Some(Value::Signed(value)))?;
        assert!(data.remove_record(&rank));
        rank.quad.o = bound.read(&image, "rank", 0)?.ok_or("missing rank")?;
        assert!(data.insert_record(&rank)?);
        let report = validate_resource_graph(&data.freeze()?, &selected, shapes)?;
        assert_eq!(report.conforms, conforms);
        if !conforms {
            assert!(report.results.iter().any(|result| {
                result.source_constraint_component.as_str() == sh::LESS_THAN_CONSTRAINT_COMPONENT
                    && matches!(&result.source_shape, Term::NamedNode(iri) if iri.as_str() == RANK_SHAPE)
            }));
        }
    }
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let input = parse_dataset(include_bytes!("../data.trig"), TRIG.media_type(), None)?;
    let selected = GraphSelector::Named(TermValue::iri(SELECTED));
    let other = GraphSelector::Named(TermValue::iri(OTHER));
    let wrong_class = GraphSelector::Named(TermValue::iri("https://example.org/wrongAuthorClass"));
    let original =
        PreparedShapes::new(Arc::new(parse_shapes(include_str!("../shapes.ttl"), None)?));
    let fields = [
        Field::literal::<i128>("rank", RANK, Cardinality::Scalar, XsdDatatype::Integer),
        Field::literal::<i128>("limit", LIMIT, Cardinality::Scalar, XsdDatatype::Integer),
        Field::literal::<i128>(
            "offset",
            OFFSET,
            Cardinality::Optional,
            XsdDatatype::NegativeInteger,
        ),
        Field {
            name: "author",
            predicate: AUTHOR,
            cardinality: Cardinality::Scalar,
            value: ValueKind::Reference { class: PERSON },
        },
        Field {
            name: "context",
            predicate: "https://example.org/context",
            cardinality: Cardinality::Set,
            value: ValueKind::Native,
        },
        Field {
            name: "muted",
            predicate: "https://example.org/muted",
            cardinality: Cardinality::Set,
            value: ValueKind::Native,
        },
        Field {
            name: "label_one",
            predicate: "https://example.org/note-label",
            cardinality: Cardinality::Optional,
            value: ValueKind::Native,
        },
        Field {
            name: "label_two",
            predicate: "https://example.org/note_label",
            cardinality: Cardinality::Set,
            value: ValueKind::Native,
        },
    ];
    let mapping = Mapping::new(BOOK, &fields)?;
    let ValueKind::Literal { datatype, describe } = mapping.fields()[0].value else {
        return Err("expected the declared literal model".into());
    };
    assert_eq!(datatype, XsdDatatype::Integer);
    println!("Declared rank model: {:?}", describe().shape);
    let ordering = Constraint::LessThan(Path::Predicate(NamedNode::new_unchecked(LIMIT)));
    let author_constraints = [
        Constraint::Class(vec![NamedNode::new_unchecked(PERSON)]),
        Constraint::NodeKind(vec![NodeKindValue::Iri]),
    ];
    let bindings = [
        ResourceShapeBinding {
            field: "rank",
            shape: RANK_SHAPE,
            constraints: &[ordering],
        },
        ResourceShapeBinding {
            field: "limit",
            shape: "https://example.org/LimitShape",
            constraints: &[],
        },
        ResourceShapeBinding {
            field: "offset",
            shape: "https://example.org/OffsetShape",
            constraints: &[],
        },
        ResourceShapeBinding {
            field: "author",
            shape: "https://example.org/AuthorShape",
            constraints: &author_constraints,
        },
        ResourceShapeBinding {
            field: "context",
            shape: "https://example.org/ContextShape",
            constraints: &[],
        },
        ResourceShapeBinding {
            field: "muted",
            shape: "https://example.org/MutedShape",
            constraints: &[],
        },
        ResourceShapeBinding {
            field: "label_one",
            shape: "https://example.org/LabelOne",
            constraints: &[],
        },
        ResourceShapeBinding {
            field: "label_two",
            shape: "https://example.org/LabelTwo",
            constraints: &[Constraint::MaxCount(2)],
        },
    ];
    let book_shape = emit_resource_shapes(&mapping, "https://example.org/BookShape", &bindings)?;
    let person_fields = [Field::literal::<String>(
        "name",
        "https://example.org/name",
        Cardinality::Optional,
        XsdDatatype::String,
    )];
    let person_shape = emit_resource_shapes(
        &Mapping::new(PERSON, &person_fields)?,
        "https://example.org/PersonShape",
        &[ResourceShapeBinding {
            field: "name",
            shape: "https://example.org/NameShape",
            constraints: &[],
        }],
    )?;
    let shapes = RdfDataset::union(&[&book_shape, &person_shape])?;
    let from_rust = PreparedShapes::new(Arc::new(from_dataset(&Arc::new(shapes))?));
    check_layout(&mapping, &from_rust, &input)?;
    for shapes in [&original, &from_rust] {
        assert!(validate_resource_graph(&input, &selected, shapes)?.conforms);
        let class_report = validate_resource_graph(&input, &wrong_class, shapes)?;
        assert!(!class_report.conforms);
        assert!(class_report.results.iter().any(|result| {
            matches!(&result.source_shape, Term::NamedNode(iri) if iri.as_str() == "https://example.org/AuthorShape")
                && result.source_constraint_component.as_str() == sh::CLASS_CONSTRAINT_COMPONENT
        }));
        let report = validate_resource_graph(&input, &other, shapes)?;
        assert!(!report.conforms);
        assert!(report.results.iter().any(|result| {
            matches!(&result.source_shape, Term::NamedNode(iri) if iri.as_str() == RANK_SHAPE)
                && matches!(&result.result_path, Some(Term::NamedNode(iri)) if iri.as_str() == RANK)
                && matches!(&result.focus_node, Term::NamedNode(iri) if iri.as_str() == BOOK_ID)
                && result.source_constraint_component.as_str() == sh::LESS_THAN_CONSTRAINT_COMPONENT
        }));
        assert!(report.results.iter().any(|result| {
            matches!(&result.source_shape, Term::NamedNode(iri) if iri.as_str() == "https://example.org/LabelTwo")
                && result.source_constraint_component.as_str() == sh::MAX_COUNT_CONSTRAINT_COMPONENT
        }));
    }

    let book_map = generated::ModelBook::mapping()?;
    let person_map = generated::ModelPerson::mapping()?;
    let reference =
        ResourceRef::<generated::ModelBook>::new(TermValue::iri(BOOK_ID), selected.clone())?;
    let book = read_resource(input.as_ref(), &book_map, &reference)?.ok_or("missing book")?;
    assert_eq!(book.value.field_rank.0, 2);
    assert_eq!(
        book.value.field_offset.as_ref().map(|value| value.0),
        Some(-1)
    );
    assert_eq!(book.value.field_note_label_2.len(), 2);
    assert_eq!(book.value.field_context.len(), 1);
    assert_eq!(
        book.value.field_author.subject(),
        &TermValue::iri(PERSON_ID)
    );
    let person = book
        .value
        .field_author
        .follow(input.as_ref(), &person_map)?
        .ok_or("missing shared author")?;
    assert_eq!(
        person
            .value
            .field_name
            .as_ref()
            .map(|literal| literal.0.as_str()),
        Some("Ada")
    );
    let no_list = |_: &Field<'_>, _| Err(Fault::Mapping("this model declares no list"));
    let second = ResourceRef::<generated::ModelBook>::new(
        TermValue::iri("https://example.org/second"),
        selected.clone(),
    )?
    .follow(input.as_ref(), &book_map)?
    .ok_or("missing second book")?;
    assert_eq!(
        second.value.field_author.subject(),
        book.value.field_author.subject()
    );
    let mut encoded = Vec::new();
    let json = purrdf::model::json::Json::default();
    purrdf::model::encode(&json, &book.value, &mut encoded)?;
    let decoded: Book = purrdf::model::decode(
        &json,
        &encoded,
        purrdf::model::InputLimits { max_bytes: 4096 },
    )?;
    assert_eq!(decoded.field_author.graph(), &selected);
    assert_eq!(decoded.field_context, book.value.field_context);
    let mut edit =
        open_resource_edit(input.as_ref(), &book_map, &reference)?.ok_or("missing book")?;
    edit.value.field_rank.0 = 3;
    let plan = edit.plan(no_list)?;
    let mut dataset = MutableDataset::new(Arc::clone(&input));
    let mut expected = dataset.records_for_pattern(None, None, None, GraphMatchValue::Any)?;
    assert!(expected.iter().any(
        |row| row.quad.s == TermValue::iri("https://example.org/prior")
            && matches!(row.quad.o, TermValue::Triple { .. })
    ));
    expected.retain(|row| {
        !(row.quad.s == TermValue::iri(BOOK_ID)
            && row.quad.p == TermValue::iri(RANK)
            && row.quad.g == Some(TermValue::iri(SELECTED)))
    });
    expected.extend_from_slice(plan.ordinary_additions());
    expected.sort_unstable();
    plan.apply(&mut dataset, &[])?;
    let mut records = dataset.records_for_pattern(None, None, None, GraphMatchValue::Any)?;
    records.sort_unstable();
    assert_eq!(records, expected);
    let updated = dataset.snapshot_view()?;
    let application = ResourceRef::<Book>::new(TermValue::iri(BOOK_ID), selected.clone())?
        .follow(&updated, &book_map)?
        .ok_or("missing edited book")?;
    assert_eq!(application.value.field_rank, 3);
    let written_book = write_resource(
        &book_map,
        &reference,
        &book.value,
        &book.statements,
        no_list,
    )?;
    let written_author = write_resource(
        &person_map,
        &book.value.field_author,
        &person.value,
        &person.statements,
        no_list,
    )?;
    let written = RdfDataset::union(&[&written_book, &written_author])?;
    let bytes = serialize_dataset(&written, TRIG.media_type(), SerializeGraph::Dataset)?;
    let restored = parse_dataset(&bytes, TRIG.media_type(), None)?;
    assert!(validate_resource_graph(&restored, &selected, &original)?.conforms);
    let read =
        read_resource(restored.as_ref(), &book_map, &reference)?.ok_or("missing restored book")?;
    assert_eq!(read.value.field_rank.0, 2);
    assert_eq!(
        read.value.field_offset.as_ref().map(|value| value.0),
        Some(-1)
    );
    assert_eq!(
        read.value.field_author.subject(),
        &TermValue::iri(PERSON_ID)
    );
    assert_eq!(read.value.field_author.graph(), &selected);
    assert_eq!(read.value.field_context, book.value.field_context);
    Ok(())
}
