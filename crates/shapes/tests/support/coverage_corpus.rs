// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The generated ontology the schema coverage tests and the allocation bench
//! share: a class tree, object properties that are domainless or have a
//! domain, existential restrictions that fan out to subclasses, direct shapes
//! on some classes, and a shaped class outside the caller namespace.
//!
//! One generator serves both, so the shape the bench measures is the shape the
//! equivalence property checks.

// The module is included into more than one target, and no single target uses
// every item; an unused-here item is used there.
#![allow(dead_code, unreachable_pub)]

use std::fmt::Write as _;
use std::sync::Arc;

use purrdf_rdf::RdfDataset;
use purrdf_shapes::json_schema::{Namespaces, SchemaCompileRequest, SchemaSurfaceMode};
use purrdf_shapes::shapes::{Shapes, from_dataset};

const PREFIXES: &str = r"
@prefix ex: <https://example.org/schema-bench/> .
@prefix sh: <http://www.w3.org/ns/shacl#> .
@prefix owl: <http://www.w3.org/2002/07/owl#> .
@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .
@prefix xsd: <http://www.w3.org/2001/XMLSchema#> .
";

/// The class, property and restriction counts of a large OWL 2 DL projection.
pub const FULL_CLASSES: usize = 2_132;
/// See [`FULL_CLASSES`].
pub const FULL_PROPERTIES: usize = 814;
/// See [`FULL_CLASSES`].
pub const FULL_RESTRICTIONS: usize = 3_258;

/// A generated ontology. Indexes are reduced modulo the class and property
/// counts when the ontology is written, so any value names a valid class.
#[derive(Debug, Clone)]
pub struct Corpus {
    pub classes: usize,
    pub properties: usize,
    /// The parent of each class, reduced below the class's own index.
    pub parents: Vec<usize>,
    /// The `rdfs:domain` class of each property, if any.
    pub domains: Vec<Option<usize>>,
    /// An existential restriction per entry: the class carrying it and the
    /// property it restricts. Its filler is derived from its position.
    pub restrictions: Vec<(usize, usize)>,
    /// Whether each class has a direct shape on one property.
    pub shaped: Vec<bool>,
    /// Whether a shape targets a class outside the caller namespace.
    pub external: bool,
    /// Whether every property is a datatype property whose range is one
    /// declared datatype, so each cell's property definition holds a datatype
    /// set.
    pub datatype_range: bool,
}

/// The parsed inputs of one [`Corpus`].
pub struct Fixture {
    pub shapes: Shapes,
    pub ontology: Arc<RdfDataset>,
    pub namespaces: Namespaces,
}

impl Corpus {
    /// The scale of a large OWL 2 DL projection divided by `divisor`: a binary
    /// class tree, domainless properties and scattered restrictions, so every
    /// restriction fans out to every subclass of its class.
    pub fn scaled(divisor: usize) -> Self {
        let classes = FULL_CLASSES / divisor;
        let properties = FULL_PROPERTIES / divisor;
        Self {
            classes,
            properties,
            parents: (0..classes)
                .map(|class| class.saturating_sub(1) / 2)
                .collect(),
            domains: vec![None; properties],
            restrictions: (0..FULL_RESTRICTIONS / divisor)
                .map(|restriction| (restriction * 7_919, restriction * 104_729))
                .collect(),
            shaped: vec![false; classes],
            external: false,
            datatype_range: false,
        }
    }

    /// The number of class/property cells of the ontology-complete relation
    /// over the classes the ontology declares.
    pub const fn cells(&self) -> usize {
        self.classes * self.properties
    }

    /// Parse the shapes and the ontology this corpus describes.
    pub fn fixture(&self) -> Fixture {
        let mut shapes = String::from(PREFIXES);
        for class in 0..self.classes {
            if self.shaped.get(class).copied().unwrap_or(false) {
                let _ = writeln!(
                    shapes,
                    "ex:Shape{class} a sh:NodeShape ; sh:targetClass ex:Class{class:04} ; \
                     sh:property [ sh:path ex:property{:04} ; sh:minCount 1 ] .",
                    class % self.properties
                );
            }
        }
        if self.external {
            let _ = writeln!(
                shapes,
                "ex:ShapeOutside a sh:NodeShape ; \
                 sh:targetClass <https://other.example.org/Outside> ; \
                 sh:property [ sh:path ex:property0000 ; sh:minCount 1 ] ."
            );
        }
        let mut ontology = String::from(PREFIXES);
        for class in 0..self.classes {
            let _ = writeln!(ontology, "ex:Class{class:04} a owl:Class .");
            if class > 0 {
                let parent = self.parents.get(class).copied().unwrap_or(0) % class;
                let _ = writeln!(
                    ontology,
                    "ex:Class{class:04} rdfs:subClassOf ex:Class{parent:04} ."
                );
            }
        }
        if self.datatype_range {
            let _ = writeln!(ontology, "ex:Code a rdfs:Datatype .");
        }
        for property in 0..self.properties {
            if self.datatype_range {
                let _ = writeln!(
                    ontology,
                    "ex:property{property:04} a owl:DatatypeProperty ; rdfs:range ex:Code ."
                );
                continue;
            }
            let _ = write!(ontology, "ex:property{property:04} a owl:ObjectProperty");
            if let Some(Some(domain)) = self.domains.get(property) {
                let _ = write!(
                    ontology,
                    " ; rdfs:domain ex:Class{:04}",
                    domain % self.classes
                );
            }
            let _ = writeln!(ontology, " .");
        }
        for (index, &(class, property)) in self.restrictions.iter().enumerate() {
            let _ = writeln!(
                ontology,
                "ex:Class{:04} rdfs:subClassOf [ a owl:Restriction ; \
                 owl:onProperty ex:property{:04} ; owl:someValuesFrom ex:Class{:04} ] .",
                class % self.classes,
                property % self.properties,
                (index * 31 + 1) % self.classes
            );
        }
        let shapes_dataset =
            purrdf_shapes::text_ingest::parse_turtle_to_dataset(&shapes, None).expect("shapes");
        Fixture {
            shapes: from_dataset(&shapes_dataset).expect("shapes graph"),
            ontology: purrdf_shapes::text_ingest::parse_turtle_to_dataset(&ontology, None)
                .expect("ontology"),
            namespaces: Namespaces::new(
                "ex",
                &[(
                    "ex".to_owned(),
                    "https://example.org/schema-bench/".to_owned(),
                )],
            )
            .expect("namespaces"),
        }
    }
}

impl Fixture {
    /// An ontology-complete request over this fixture.
    pub fn request(&self) -> SchemaCompileRequest<'_> {
        SchemaCompileRequest::new(
            &self.shapes,
            &self.namespaces,
            self.ontology.as_ref(),
            SchemaSurfaceMode::OntologyComplete,
        )
    }
}
