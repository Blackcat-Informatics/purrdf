// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The one emitter of `$defs` entries. A [`Definitions`] sink receives each
//! definition once, as it is produced, so the same emission fills the
//! materialized document map and writes the streamed documents a class at a
//! time.

use super::{
    Ctx, LITERAL_DEF_KEY, Map, NODE_EXPRESSION_TARGET_NOTE, Namespaces, SchemaCompileError,
    SchemaSurface, Shapes, Target, Value, WHERE_TARGET_NOTE, annotation_def, augment_object_schema,
    checked_literal_def, class_def_target_iri, compile_object_schema, fragment_key,
    fragment_schema, implicit_class_iri, json, node_def, open_surface_class_schema,
};
use std::collections::{BTreeMap, BTreeSet};

/// A destination for the definitions of one schema.
pub(super) trait Definitions {
    /// Whether a definition with `key` has been defined.
    fn contains(&self, key: &str) -> bool;

    /// Receive the definition `key`.
    ///
    /// # Errors
    ///
    /// A sink that writes as it receives returns the failure of its
    /// destination, and a key it has already written.
    fn define(&mut self, key: String, body: Value) -> Result<(), SchemaCompileError>;
}

/// The refusal of a second definition under a key. Class and fragment keys,
/// the reserved keys, the reserved shared-field keys and the catalog keys are
/// kept apart before and during emission, but the guarantee is not total: both
/// sinks refuse a repeated key the same way, rather than one overwriting what
/// the other rejects.
pub(super) fn repeated_key(key: String) -> SchemaCompileError {
    SchemaCompileError::DefinitionCollision {
        key,
        first: "the definition already emitted under this key".to_owned(),
        second: "the definition being added under this key".to_owned(),
    }
}

impl Definitions for Map<String, Value> {
    fn contains(&self, key: &str) -> bool {
        self.contains_key(key)
    }

    fn define(&mut self, key: String, body: Value) -> Result<(), SchemaCompileError> {
        if self.contains_key(&key) {
            return Err(repeated_key(key));
        }
        self.insert(key, body);
        Ok(())
    }
}

/// Define the class `class_iri` from the shape body `body`, unless an earlier
/// shape defined it. A class the ontology makes unsatisfiable has no instance
/// whatever else it states, and its definition is `false`; its body is still
/// built, because building it records the losses of its constructs.
fn define_shape_class<D: Definitions>(
    body: &Value,
    class_iri: &str,
    surface: Option<&SchemaSurface>,
    ctx: &mut Ctx<'_>,
    classes: &mut BTreeSet<String>,
    defs: &mut D,
) -> Result<(), SchemaCompileError> {
    let key = ctx.ns.def_key(class_iri);
    if classes.contains(&key) {
        return Ok(());
    }
    let class = surface.and_then(|surface| surface.classes.get(class_iri));
    let schema = augment_object_schema(body.clone(), class, class_iri, ctx);
    let schema = if class.is_some_and(|class| class.unsatisfiable) {
        json!(false)
    } else {
        schema
    };
    classes.insert(key.clone());
    defs.define(key, schema)
}

/// Emit every definition of a compilation into `defs`: one per class target of
/// an active node shape, the classes only the ontology surface names, the
/// shared `Annotation` and `Node` definitions, the value-vocabulary
/// enumerations, and, for an ontology surface, its restriction fragments and
/// the shared literal definition, then the catalog definitions the emission
/// referenced.
///
/// A class definition is complete when it is defined and nothing after it
/// reads it again, so a sink that writes may drop it at once.
///
/// # Errors
///
/// The failure of `defs`, a pattern that cannot be emitted, and a catalog
/// definition whose key an earlier definition holds.
pub(super) fn emit_definitions<D: Definitions>(
    shapes: &Shapes,
    ns: &Namespaces,
    vocab_enums: &BTreeMap<String, (String, Value)>,
    surface: Option<&SchemaSurface>,
    ctx: &mut Ctx<'_>,
    defs: &mut D,
) -> Result<(), SchemaCompileError> {
    // Keys of every class definition, in key order.
    let mut classes: BTreeSet<String> = BTreeSet::new();
    for shape in &shapes.node_shapes {
        if shape.deactivated {
            continue;
        }
        let body = compile_object_schema(shape, ctx);
        for target in &shape.targets {
            match target {
                Target::Class(class) => {
                    define_shape_class(&body, class.as_str(), surface, ctx, &mut classes, defs)?;
                }
                Target::ImplicitClass(term) => {
                    // The shape node is the class: representable as a
                    // definition keyed by the class itself, exactly like an
                    // explicit class target, and not a loss.
                    define_shape_class(
                        &body,
                        implicit_class_iri(term),
                        surface,
                        ctx,
                        &mut classes,
                        defs,
                    )?;
                }
                Target::Sparql { .. } => ctx.record(
                    "sh:SPARQLTarget",
                    &shape.id,
                    "SHACL-AF SPARQL target (sh:target/sh:SPARQLTarget) selects focus \
                     nodes via an arbitrary SPARQL query with no closed-world JSON \
                     Schema equivalent; the shape's SPARQL-selected instances are not \
                     enforced by the emitted schema",
                    &[],
                ),
                Target::Node(_) => ctx.record(
                    "sh:targetNode",
                    &shape.id,
                    "A shape targeted only via sh:targetNode selects specific focus \
                     nodes, not a class extension; it has no closed-world JSON Schema \
                     $def and its constraints are not enforced by the emitted schema.",
                    &[],
                ),
                Target::SubjectsOf(_) => ctx.record(
                    "sh:targetSubjectsOf",
                    &shape.id,
                    "A shape targeted only via sh:targetSubjectsOf selects focus nodes \
                     by a predicate's subject position, not a class extension; no \
                     closed-world JSON Schema $def can be keyed and its constraints are \
                     not enforced.",
                    &[],
                ),
                Target::ObjectsOf(_) => ctx.record(
                    "sh:targetObjectsOf",
                    &shape.id,
                    "A shape targeted only via sh:targetObjectsOf selects focus nodes \
                     by a predicate's object position, not a class extension; no \
                     closed-world JSON Schema $def can be keyed and its constraints are \
                     not enforced.",
                    &[],
                ),
                Target::NodeExpression(_) => {
                    ctx.record("sh:targetNode", &shape.id, NODE_EXPRESSION_TARGET_NOTE, &[]);
                }
                Target::Where(_) => ctx.record("sh:targetWhere", &shape.id, WHERE_TARGET_NOTE, &[]),
            }
        }
    }

    if let Some(surface) = surface {
        for (class_iri, class) in &surface.classes {
            let key = ns.def_key(class_iri);
            if classes.contains(&key) {
                continue;
            }
            debug_assert!(
                class.synthesized_open,
                "every non-synthesized surface class has an active SHACL target"
            );
            let open = class
                .synthesized_open
                .then(|| open_surface_class_schema(class, class_iri, ctx));
            // A subclass of `owl:Nothing` has no instance, whatever else it states.
            let schema = if class.unsatisfiable {
                Some(json!(false))
            } else {
                open
            };
            if let Some(schema) = schema {
                classes.insert(key.clone());
                defs.define(key, schema)?;
            }
        }
    }

    defs.define("Annotation".to_owned(), annotation_def())?;
    let class_names: Vec<String> = classes
        .iter()
        .filter(|key| *key != "Annotation")
        .cloned()
        .collect();
    // The `@type`-discriminated `Node` schema is built from the class names
    // alone, before any other definition exists, so that none is mistaken for
    // a class.
    defs.define("Node".to_owned(), node_def(&class_names, ns))?;
    for (key, definition) in vocab_enums.values() {
        defs.define(key.clone(), definition.clone())?;
    }
    if let Some(surface) = surface {
        for ((owner, property), fragment) in &surface.fragments {
            if !surface.classes.contains_key(owner) {
                continue;
            }
            if let Some(schema) = fragment_schema(
                owner,
                property.as_deref(),
                fragment,
                &surface.property_templates,
                ctx,
            ) {
                defs.define(fragment_key(ns, owner, property.as_deref()), schema)?;
            }
        }
        if ctx.literal_def_used {
            defs.define(LITERAL_DEF_KEY.to_owned(), checked_literal_def(ns))?;
        }
    } else {
        debug_assert!(
            !ctx.literal_def_used,
            "only the ontology surface reads OWL values"
        );
    }
    ctx.append_catalog_defs(defs)
}

/// The keys of the class targets of every active node shape, for the set of
/// definitions a `sh:class` reference may resolve to.
pub(super) fn shape_class_keys(shapes: &Shapes, ns: &Namespaces) -> BTreeSet<String> {
    shapes
        .node_shapes
        .iter()
        .filter(|shape| !shape.deactivated)
        .flat_map(|shape| &shape.targets)
        .filter_map(class_def_target_iri)
        .map(|iri| ns.def_key(iri))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The materialized sink refuses a second definition under a key and keeps
    /// the first, as the streamed sink does; a distinct key is still accepted.
    #[test]
    fn the_map_sink_refuses_a_repeated_key_and_accepts_a_distinct_one() {
        let mut defs: Map<String, Value> = Map::new();
        defs.define("A".to_owned(), json!(1)).expect("first");
        let refused = defs
            .define("A".to_owned(), json!(2))
            .expect_err("repeated key");
        assert!(matches!(
            refused,
            SchemaCompileError::DefinitionCollision { key, .. } if key == "A"
        ));
        assert_eq!(defs["A"], json!(1));
        defs.define("B".to_owned(), json!(3)).expect("distinct key");
    }
}
