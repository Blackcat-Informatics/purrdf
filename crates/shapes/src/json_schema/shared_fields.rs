// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Reuse the value schema of an ontology property across its open classes.
//! Class-specific restrictions stay in their own fragments and the SHACL
//! properties of a shape always take precedence.

use super::{Ctx, SchemaSurface, SurfaceProperty, Value, unrestricted_property_schema};
use std::collections::{BTreeMap, BTreeSet};

/// Each property has one kind, range set, datatype set and functional flag
/// after propagation. Only owners and their restrictions vary by class.
#[derive(Default)]
pub(super) struct SharedFields {
    references: BTreeMap<String, String>,
}

impl SharedFields {
    /// Assign keys in IRI order, independently of shape and dataset order.
    /// A field present on one class can stay inline.
    pub(super) fn plan(surface: &SchemaSurface, ctx: &mut Ctx<'_>) {
        let mut seen = BTreeSet::new();
        let mut repeated = BTreeSet::new();
        for class in surface.classes.values() {
            for field in class.properties.values() {
                // An empty range projects to false. Both the scalar and
                // array forms cost less inline than a definition and refs.
                if field.restriction_owners.is_empty()
                    && !matches!(field.ranges.as_slice(), [range] if range.is_nothing())
                    && !seen.insert(&field.iri)
                {
                    repeated.insert(&field.iri);
                }
            }
        }
        // Type emitters capitalize words and can discard separators. Reserve
        // those spellings too, including derived names such as input types.
        let reserved: BTreeSet<usize> = ctx
            .emitted_defs
            .iter()
            .chain(&ctx.reserved_defs)
            .filter_map(|name| {
                let folded: String = name
                    .chars()
                    .flat_map(char::to_uppercase)
                    .filter(char::is_ascii_alphanumeric)
                    .collect();
                let suffix = folded.strip_prefix("ONTOLOGYFIELD")?;
                let digits = suffix.bytes().take_while(u8::is_ascii_digit).count();
                suffix[..digits].parse().ok()
            })
            .collect();
        let mut ordinal = 0;
        for iri in repeated {
            let key = loop {
                ordinal += 1;
                let candidate = format!("OntologyField{ordinal}");
                if !reserved.contains(&ordinal) && ctx.reserved_defs.insert(candidate.clone()) {
                    break candidate;
                }
            };
            ctx.fields.references.insert(iri.clone(), key);
        }
    }

    /// Keep a loss that names the class at the original field location.
    /// Shared fields have no class-local side effects or losses to replay.
    pub(super) fn schema(
        property: &SurfaceProperty,
        class_iri: &str,
        ctx: &mut Ctx<'_>,
        note: &str,
    ) -> Value {
        let Some(key) = ctx.fields.references.get(&property.iri) else {
            return unrestricted_property_schema(property, class_iri, ctx, note);
        };
        if ctx.catalog_defs.contains_key(key) {
            return reference(key);
        }
        let key = key.clone();
        let losses = ctx.loss_count();
        let schema = unrestricted_property_schema(property, class_iri, ctx, note);
        if ctx.loss_count() != losses {
            ctx.fields.references.remove(&property.iri);
            return schema;
        }
        let field = reference(&key);
        ctx.catalog_defs.insert(key, (schema, property.iri.clone()));
        field
    }
}

fn reference(key: &str) -> Value {
    let mut object = crate::json_model::Object::new();
    object.push("$ref", Value::String(format!("#/$defs/{key}")));
    Value::Object(object)
}
