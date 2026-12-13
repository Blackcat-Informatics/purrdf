// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Locate and avoid narrowing a directional RDF literal to plain text.

use purrdf::{
    DatasetView, NativeRdfFormat, RdfTextDirection, SerializeGraph, TermValue,
    dataset_view::GraphSelector,
    iri::vocab::rdf,
    model::Describe,
    parse_dataset,
    resource::{
        Cardinality, Fault, Field, FieldFault, Mapping, ModelLiteral, ReadError, ResourceModel,
        ResourceReader, ResourceRef, ResourceTerm, ResourceWriter, ValueError, ValueKind,
        read_resource, write_resource,
    },
    serialize_dataset,
    xsd::XsdDatatype,
};

const CLASS: &str = "https://example.org/Entry";
const LABEL: &str = "https://example.org/label";
const GRAPH: &str = "https://example.org/directory";
const FORMAT: NativeRdfFormat = NativeRdfFormat::TriG;

struct Entry<T>(T);

impl<T: ResourceTerm> ResourceModel for Entry<T> {
    fn read<D: DatasetView>(
        reader: &mut ResourceReader<'_, D>,
    ) -> Result<Self, ReadError<D::ReadError>> {
        reader.scalar("label").map(Self)
    }

    fn write(&self, writer: &mut ResourceWriter<'_>) -> Result<(), Fault> {
        writer.scalar("label", &self.0)
    }
}

fn resource<T>(name: &str) -> Result<ResourceRef<Entry<T>>, Fault> {
    ResourceRef::new(
        TermValue::iri(name),
        GraphSelector::Named(TermValue::iri(GRAPH)),
    )
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let dataset = parse_dataset(
        r#"
        @prefix ex: <https://example.org/> .
        ex:directory {
            ex:plain a ex:Entry ; ex:label "hello" .
            ex:directional a ex:Entry ; ex:label "مرحبا"@ar--rtl .
        }
        "#
        .as_bytes(),
        FORMAT.media_type(),
        None,
    )?;
    let mut field = Field {
        name: "label",
        predicate: LABEL,
        cardinality: Cardinality::Scalar,
        value: ValueKind::Literal {
            datatype: XsdDatatype::String,
            describe: String::describe,
        },
    };
    let fields = [field];
    let text = Mapping::new(CLASS, &fields)?;
    let plain = resource::<ModelLiteral<String>>("https://example.org/plain")?;
    let plain_read =
        read_resource(dataset.as_ref(), &text, &plain)?.ok_or("plain label not found")?;
    let Entry(ModelLiteral(label)) = plain_read.value;
    assert_eq!(label, "hello");

    let directional = "https://example.org/directional";
    let refusal = resource::<ModelLiteral<String>>(directional)?;
    assert!(matches!(
        read_resource(dataset.as_ref(), &text, &refusal),
        Err(ReadError::Resource(Fault::Field(failure)))
            if failure.location.field == "label"
                && failure.location.predicate == LABEL
                && matches!(failure.kind, FieldFault::Value(ValueError::Representation))
    ));

    // The caller selects the native RDF term instead of dropping metadata.
    field.value = ValueKind::Native;
    let fields = [field];
    let native = Mapping::new(CLASS, &fields)?;
    let reference = resource::<TermValue>(directional)?;
    let kept = read_resource(dataset.as_ref(), &native, &reference)?
        .ok_or("directional label not found")?;
    assert_eq!(
        kept.value.0,
        TermValue::Literal {
            lexical_form: "مرحبا".to_owned(),
            datatype: rdf::DIR_LANG_STRING.to_owned(),
            language: Some("ar".to_owned()),
            direction: Some(RdfTextDirection::Rtl),
        }
    );
    let written = write_resource(
        &native,
        &reference,
        &kept.value,
        &kept.statements,
        |_, _| Err(Fault::Mapping("this mapping declares no lists")),
    )?;
    let bytes = serialize_dataset(&written, FORMAT.media_type(), SerializeGraph::Dataset)?;
    let restored = parse_dataset(&bytes, FORMAT.media_type(), None)?;
    let actual = read_resource(restored.as_ref(), &native, &reference)?
        .ok_or("directional label not restored")?;
    assert_eq!(actual.value.0, kept.value.0);
    Ok(())
}

#[test]
fn directional_literal_is_refused_for_text_and_kept_by_the_native_mapping()
-> Result<(), Box<dyn std::error::Error>> {
    main()
}
