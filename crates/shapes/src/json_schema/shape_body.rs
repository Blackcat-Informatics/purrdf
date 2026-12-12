// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use super::*;

// ── Per-shape object schema ──────────────────────────────────────────────────

/// Compile a single node shape into a JSON Schema object schema (one `$defs`
/// body). Property shapes become `properties`; node-level logical/closed
/// constraints become `allOf`/`anyOf`/`oneOf`/`not`/`additionalProperties`.
pub(super) fn compile_object_schema(shape: &Shape, ctx: &mut Ctx<'_>) -> Value {
    if shape.deactivated {
        return json!({});
    }
    let previous = ctx.model.clone();
    if let Some(model) = &shape.owner {
        ctx.model = Some(Arc::clone(model));
    }
    let domain = ctx.model.clone();
    let result = if shape.owner.is_some()
        && shape.constraint_annotations.is_empty()
        && shape.deactivated_when.is_empty()
    {
        match shape.resolved_in(domain.as_deref()) {
            Ok(body) => compile_object_schema_in_model(body, ctx),
            Err(error) => {
                ctx.pattern_error
                    .get_or_insert_with(|| SchemaCompileError::Materialization(error.into()));
                json!({})
            }
        }
    } else {
        compile_object_schema_in_model(shape, ctx)
    };
    ctx.model = previous;
    result
}

fn compile_object_schema_in_model(shape: &Shape, ctx: &mut Ctx<'_>) -> Value {
    // "Deactivated shapes are ignored during validation": every node conforms to
    // a deactivated shape nested under `sh:and`/`sh:or`/`sh:xone`/`sh:node`/
    // `sh:someValue`, which the empty schema states exactly. (A deactivated
    // top-level shape gets no `$def` at all.)
    if shape.deactivated {
        return tool_arguments::emitted_json!(ctx; {});
    }
    let shape_text = tool_arguments::format_text(ctx, format_args!("{}", shape.id));
    let shape_iri = ShapeName {
        term: &shape.id,
        text: &shape_text,
    };
    if !tool_arguments::admit_object(shape, ctx) {
        return tool_arguments::emitted_json!(ctx; {});
    }

    let mut properties: Map<String, Value> = Map::new();
    let mut required: Vec<String> = Vec::new();
    let mut comments: Vec<String> = Vec::new();

    if ctx.tool.is_none() {
        // `@id` and `@type` are always allowed JSON-LD keywords.
        tool_arguments::insert!(ctx; &mut properties,
            "@id",
            tool_arguments::emitted_json!(ctx; { "type": "string" }),
        );
        tool_arguments::insert!(ctx; &mut properties,
            "@type",
            tool_arguments::emitted_json!(ctx; {
                "anyOf": [
                    { "type": "string" },
                    { "type": "array", "items": { "type": "string" } }
                ]
            }),
        );

        // The optional statement-metadata key on the node itself.
        tool_arguments::insert!(ctx; &mut properties,
            "@annotation",
            tool_arguments::emitted_json!(ctx; { "$ref": "#/$defs/Annotation" }),
        );
    }

    // Group property-shape constraints by JSON key. A node shape may carry
    // SEVERAL `sh:property` blocks for the SAME path (e.g. one `sh:minCount 1`
    // and one `sh:maxCount 1`), and their blank-node ids are randomly minted by
    // the RDF store — so iterating `property_shapes` directly and inserting per
    // shape would (a) be NON-DETERMINISTIC (last writer wins on a random order)
    // and (b) DROP one block's constraints. Merging the constraint lists per key
    // and compiling once is both order-independent and semantically complete.
    // `BTreeMap` keeps the emitted property order deterministic (sorted keys).
    // Each entry: compacted JSON key → (raw predicate IRI, merged constraints).
    // The raw IRI is retained so the value-vocabulary `rdfs:range` lookup can key
    // by predicate IRI (the compacted key would lose the namespace).
    let mut by_key: BTreeMap<String, (String, Vec<&Constraint>)> = BTreeMap::new();
    // Keys a `sh:closed true` object still permits although no value schema is
    // emitted for them: SHACL 1.2 Core §7.9.1 collects the permitted properties
    // from every `sh:property/sh:path` IRI, whatever the property shape's state.
    let mut permitted_keys: Vec<String> = Vec::new();
    let domain = ctx.model.clone();
    for view in shape.properties_in(domain.as_deref()) {
        let view = match view {
            Ok(view) => view,
            Err(error) => {
                ctx.pattern_error
                    .get_or_insert_with(|| SchemaCompileError::Materialization(error.into()));
                return tool_arguments::emitted_json!(ctx; {});
            }
        };
        let ps = view.property;
        if ctx.tool.is_some() && view.deactivated() {
            // A closed shape still permits its declared direct paths, even
            // when their constraints are inactive. Open shapes need no key.
            let closed = shape.constraints.iter().any(|c| {
                matches!(
                    c,
                    Constraint::Closed {
                        mode: ClosedMode::Declared,
                        ..
                    }
                )
            });
            if closed && let Path::Predicate(predicate) = &ps.path {
                tool_arguments::push!(ctx; &mut permitted_keys,tool_arguments::field_key(
                    ctx,
                    shape_iri.text,
                    predicate.as_str(),
                ));
            }
            continue;
        }

        // Only direct predicate paths shape outgoing JSON properties; inverse
        // and composite paths (sequence/alternative/closures) are dropped, and
        // the loss recorded.
        let Path::Predicate(pred) = &ps.path else {
            if !view.deactivated() {
                let path_text = tool_arguments::path_text(ctx, &ps.path);
                ctx.record(
                    "sh:path",
                    shape_iri.term,
                    "a property shape on a path that is not one predicate constrains no \
                     outgoing JSON property",
                    &[tool_arguments::Fact::Identifier("path", &path_text)],
                );
                tool_arguments::push!(ctx; &mut comments,tool_arguments::format!(ctx;
                    "the property shape on the path {path_text} was dropped (only direct \
                     predicate paths constrain outgoing JSON properties)"
                ));
            }
            continue;
        };
        let key = tool_arguments::field_key(ctx, shape_iri.text, pred.as_str());
        // "Deactivated shapes are ignored during validation": nothing to project,
        // and nothing dropped.
        if view.deactivated() {
            tool_arguments::push!(ctx; &mut permitted_keys,key);
            continue;
        }
        // SHACL 1.2 Core: the value nodes of a property shape with `sh:values` or
        // `sh:defaultValue` include "the output nodes of evalExpr(e, data graph,
        // focus node, {})" — nodes computed at validation, which a JSON document
        // does not carry. Projecting the shape's constraints onto the document's
        // own values would require (`sh:minCount`, `sh:hasValue`) what a computed
        // value supplies, so the property shape is dropped, and the loss recorded.
        if ps.values.is_some() || ps.default_value.is_some() {
            for (present, term) in [
                (ps.values.is_some(), "sh:values"),
                (ps.default_value.is_some(), "sh:defaultValue"),
            ] {
                if present {
                    ctx.record(
                        term,
                        shape_iri.term,
                        "a property shape's computed value nodes have no JSON Schema equivalent",
                        &[],
                    );
                }
            }
            tool_arguments::push!(ctx; &mut comments,tool_arguments::format!(ctx;
                "the property shape on {key} was dropped (its value nodes are computed by \
                 sh:values / sh:defaultValue, which a JSON document does not carry)"
            ));
            tool_arguments::push!(ctx; &mut permitted_keys,key);
            continue;
        }
        if !tool_arguments::admit_property_storage(&ps.constraints, ctx) {
            return tool_arguments::emitted_json!(ctx; {});
        }
        record_property_shape_losses(ps, shape_iri, &key, &mut comments, ctx);
        let enforced = enforced_constraints(
            &ps.constraints,
            &ps.constraint_annotations,
            view.severity(),
            shape_iri,
            Some(&key),
            &mut comments,
            ctx,
        );
        if !tool_arguments::resident(ctx, pred.as_str().len(), 1)
            || !tool_arguments::resident(ctx, size_of_val(enforced.as_slice()), enforced.len())
        {
            return tool_arguments::emitted_json!(ctx; {});
        }
        by_key
            .entry(key)
            .or_insert_with(|| (pred.as_str().to_owned(), Vec::new()))
            .1
            .extend(enforced);
    }

    for (key, (pred_iri, constraints)) in &by_key {
        let (value_schema, is_required) =
            compile_property_refs(constraints, shape_iri, key, pred_iri, ctx);
        if is_required {
            tool_arguments::push!(ctx; &mut required,tool_arguments::copy_text(ctx, key));
        }
        tool_arguments::insert!(ctx; &mut properties,&key, value_schema);
    }

    // ── Node-level constraints ──
    let mut all_of: Vec<Value> = Vec::new();
    let mut any_of: Vec<Value> = Vec::new();
    let mut one_of: Vec<Value> = Vec::new();
    let mut additional_properties_false = false;
    let mut closed_ignored: Vec<String> = Vec::new();
    let mut node_list = ListComponents::default();
    // The lexical-form constraints on the focus node, judged on its `@id`.
    let mut focus_lexical: Vec<Value> = Vec::new();

    let node_constraints = enforced_constraints(
        &shape.constraints,
        &shape.constraint_annotations,
        &shape.severity,
        shape_iri,
        None,
        &mut comments,
        ctx,
    );
    for c in node_constraints {
        match c {
            Constraint::Reference(target) => {
                tool_arguments::push!(ctx; &mut all_of,ctx.catalog_ref(target, None));
            }
            Constraint::PropertyReference(_) => {}
            Constraint::And(members) => {
                for m in members {
                    tool_arguments::push!(ctx; &mut all_of,compile_object_schema(m, ctx));
                }
            }
            Constraint::Or(members) => {
                for m in members {
                    tool_arguments::push!(ctx; &mut any_of,compile_object_schema(m, ctx));
                }
            }
            Constraint::Xone(members) => {
                for m in members {
                    tool_arguments::push!(ctx; &mut one_of,compile_object_schema(m, ctx));
                }
            }
            Constraint::Node(inner) => {
                tool_arguments::push!(ctx; &mut all_of,compile_object_schema(inner, ctx));
            }
            // SHACL 1.2 Core §7.8.3: "In node shapes, sh:someValue is equivalent
            // to using sh:node" — the one value node is the focus node itself.
            Constraint::SomeValue(inner) => {
                tool_arguments::push!(ctx; &mut all_of,compile_object_schema(inner, ctx));
            }
            Constraint::Not(inner) => match compile_negand(inner, ctx) {
                // The inner is losslessly expressible as the conjunction
                // `A ∧ B ∧ …` of its parts. SHACL's `sh:not` conforms iff a node
                // fails AT LEAST ONE conjunct — i.e. `¬(A ∧ B ∧ …)`, the negation
                // of the whole conjunction (De Morgan: `¬A ∨ ¬B ∨ …`), NOT each
                // conjunct negated independently (`¬A ∧ ¬B`, which is strictly
                // too narrow and false-rejects a node failing only one conjunct).
                // A single part negates directly; several parts negate their
                // `allOf`. Multiple SEPARATE `sh:not` constraints (the
                // `owl:AllDisjointClasses` projection) each still emit their own
                // independent `{"not": …}` entry, so they never clobber one
                // another.
                Some(mut parts) => {
                    let negand = if parts.len() == 1 {
                        parts.pop().expect("len == 1")
                    } else {
                        tool_arguments::emitted_json!(ctx; { "allOf": parts })
                    };
                    tool_arguments::push!(ctx; &mut all_of,tool_arguments::emitted_json!(ctx; { "not": negand }));
                }
                // Negative position is unsound to widen: an inner constraint the
                // object projection would silently drop turns `not` into a negation
                // of the permissive base — rejecting every node. Record the loss
                // and emit no `not` (the SHACL/JSON-Schema Option-2 outcome).
                None => {
                    ctx.record(
                        "sh:not",
                        shape_iri.term,
                        "sh:not inner shape is not losslessly expressible in the \
                         object projection; omitted rather than emitting a \
                         base-negating (vacuous) not",
                        &[],
                    );
                    tool_arguments::push!(ctx; &mut comments,
                        "a node-level sh:not was dropped (inner shape not soundly \
                         expressible in the object projection)"
                            .to_owned(),
                    );
                }
            },
            Constraint::Closed {
                ignored,
                mode: ClosedMode::Declared,
            } => {
                additional_properties_false = true;
                // The projection folds `rdf:type` into the always-declared `@type`
                // key and never emits it as a property, so ignoring it permits
                // nothing more; a second key for it would name no instance key.
                for n in ignored.iter().filter(|n| n.as_str() != rdf::TYPE) {
                    closed_ignored.push(tool_arguments::field_key(ctx, shape_iri.text, n.as_str()));
                }
            }
            // SHACL 1.2 Core §7.9.1: under `sh:ByTypes` the permitted properties are
            // those the value node's own `rdf:type` values collect, so which keys an
            // object may carry depends on the types each instance declares — a
            // closed key set no single object schema states. The object stays open,
            // and the widening is recorded.
            Constraint::Closed {
                mode: ClosedMode::ByTypes(_),
                ..
            } => {
                ctx.record(
                    "sh:closed sh:ByTypes",
                    shape_iri.term,
                    "a set of permitted properties chosen by each instance's own rdf:type \
                     values has no projection in an object schema's fixed key set",
                    &[],
                );
                tool_arguments::push!(ctx; &mut comments,
                    "a node-level sh:closed sh:ByTypes constraint was dropped (the permitted \
                     properties depend on each instance's types)"
                        .to_owned(),
                );
            }
            Constraint::Sparql { .. } => {
                ctx.record(
                    "sh:sparql",
                    shape_iri.term,
                    "SPARQL-AF constraint has no JSON Schema equivalent",
                    &[],
                );
                tool_arguments::push!(ctx; &mut comments,
                    "a node-level sh:sparql constraint was dropped (no JSON Schema equivalent)"
                        .to_owned(),
                );
            }
            Constraint::Expression { .. } => {
                ctx.record(
                    "sh:expression",
                    shape_iri.term,
                    "SHACL-AF expression constraint has no JSON Schema equivalent",
                    &[],
                );
                tool_arguments::push!(ctx; &mut comments,
                    "a node-level sh:expression constraint was dropped (no JSON Schema equivalent)"
                        .to_owned(),
                );
            }
            Constraint::NodeByExpression { .. } => {
                ctx.record(
                    "sh:nodeByExpression",
                    shape_iri.term,
                    "SHACL node-expression-computed node shapes have no JSON Schema equivalent",
                    &[],
                );
                tool_arguments::push!(ctx; &mut comments,
                    "a node-level sh:nodeByExpression constraint was dropped (no JSON Schema \
                     equivalent)"
                        .to_owned(),
                );
            }
            Constraint::Equals(path) => {
                record_pair_loss(ctx, &mut comments, "sh:equals", path, shape_iri, None);
            }
            Constraint::Disjoint(path) => {
                record_pair_loss(ctx, &mut comments, "sh:disjoint", path, shape_iri, None);
            }
            Constraint::SubsetOf(path) => {
                record_pair_loss(ctx, &mut comments, "sh:subsetOf", path, shape_iri, None);
            }
            Constraint::UniqueValuesFor { properties, .. } => {
                record_unique_values_loss(ctx, &mut comments, properties, shape_iri, None);
            }
            Constraint::LessThan(path) => {
                record_pair_loss(ctx, &mut comments, "sh:lessThan", path, shape_iri, None);
            }
            Constraint::LessThanOrEquals(path) => {
                record_pair_loss(
                    ctx,
                    &mut comments,
                    "sh:lessThanOrEquals",
                    path,
                    shape_iri,
                    None,
                );
            }
            // The SHACL 1.2 list components judge the focus node itself as an RDF
            // list: see `ListComponents::node_schema`.
            Constraint::MinListLength(_)
            | Constraint::MaxListLength(_)
            | Constraint::UniqueMembers(_)
            | Constraint::MemberShape(_) => node_list.add(c),
            Constraint::RootClass(_) => {
                ctx.record(
                    "sh:rootClass",
                    shape_iri.term,
                    "an rdfs:subClassOf* bound on the focus node has no JSON Schema equivalent",
                    &[],
                );
                tool_arguments::push!(ctx; &mut comments,
                    "a node-level sh:rootClass constraint was dropped (no JSON Schema equivalent)"
                        .to_owned(),
                );
            }
            // An object schema describes a node — an IRI or blank node, never a
            // literal, since no literal is the subject of a triple — and
            // `sh:singleLine` judges only literals, so on a node shape it holds of
            // every focus node the object schema describes: nothing to project and
            // nothing dropped.
            Constraint::SingleLine(_) => {}
            // A focus node is an IRI or a blank node — the subject of its
            // `rdf:type` triple, never a literal or a triple term — so a
            // constraint that only a literal can meet (a datatype, a language
            // tag, a range bound) fails for every focus node: the schema
            // admits none.
            Constraint::Datatype(_)
            | Constraint::LanguageIn(_)
            | Constraint::MinInclusive(_)
            | Constraint::MaxInclusive(_)
            | Constraint::MinExclusive(_)
            | Constraint::MaxExclusive(_) => {
                tool_arguments::push!(ctx; &mut all_of,tool_arguments::emitted_json!(ctx; false));
            }
            // The focus node's own identity is its `@id` (the full IRI, or a
            // blank-node label): its node kind, `sh:in` and `sh:hasValue` judge
            // it there.
            Constraint::NodeKind(kinds) => {
                let alternatives: Vec<Value> = kinds
                    .iter()
                    .filter_map(|kind| match kind {
                        NodeKindValue::Iri | NodeKindValue::IriOrLiteral => {
                            Some(tool_arguments::emitted_json!(ctx; { "pattern": IRI_ID_PATTERN }))
                        }
                        NodeKindValue::BlankNode | NodeKindValue::BlankNodeOrLiteral => {
                            Some(tool_arguments::emitted_json!(ctx; { "pattern": "^_:" }))
                        }
                        NodeKindValue::BlankNodeOrIri => {
                            Some(tool_arguments::emitted_json!(ctx; {}))
                        }
                        NodeKindValue::Literal | NodeKindValue::TripleTerm => None,
                    })
                    .collect();
                tool_arguments::push!(ctx; &mut all_of,focus_id_schema(match alternatives.len() {
                    0 => tool_arguments::emitted_json!(ctx; false),
                    1 => alternatives.into_iter().next().expect("one alternative"),
                    _ => tool_arguments::emitted_json!(ctx; { "anyOf": alternatives }),
                }));
            }
            Constraint::In(terms) => {
                let mut ids: Vec<Value> = terms.iter().filter_map(focus_id).collect();
                crate::term::sort_canonical(&mut ids);
                ids.dedup();
                tool_arguments::push!(ctx; &mut all_of,focus_id_schema(if ids.is_empty() {
                    tool_arguments::emitted_json!(ctx; false)
                } else {
                    tool_arguments::emitted_json!(ctx; { "enum": ids })
                }));
            }
            Constraint::HasValue(term) => {
                tool_arguments::push!(ctx; &mut all_of,focus_id_schema(
                    focus_id(term).map_or_else(|| json!(false), |id| json!({ "const": id })),
                ));
            }
            // `str()` of an IRI focus node is its `@id`; a blank focus node has
            // no lexical form and fails (see `LexicalConstraints`).
            Constraint::Pattern { regex, flags, .. } => {
                match purrdf_core::xsd_regex::to_ecma_262(regex, flags.as_deref().unwrap_or("")) {
                    Ok(pattern) => focus_lexical
                        .push(tool_arguments::emitted_json!(ctx; { "pattern": pattern })),
                    Err(
                        error @ (purrdf_core::xsd_regex::Ecma262Error::Unsupported(_)
                        | purrdf_core::xsd_regex::Ecma262Error::TooLarge),
                    ) => {
                        ctx.record(
                            "sh:pattern",
                            shape_iri.term,
                            "the pattern has no ECMA-262 translation",
                            &[
                                tool_arguments::Fact::Identifier("pattern", regex),
                                pattern_error_fact(&error),
                            ],
                        );
                        tool_arguments::push!(ctx; &mut comments,tool_arguments::format!(ctx;
                            "a node-level sh:pattern constraint was dropped (no ECMA-262 \
                             translation: {error})"
                        ));
                    }
                    Err(error) => {
                        if ctx.pattern_error.is_none() {
                            ctx.pattern_error = Some(SchemaCompileError::Pattern {
                                shape: shape_iri.text.to_owned(),
                                property: "@id".to_owned(),
                                reason: error.to_string(),
                            });
                        }
                    }
                }
            }
            Constraint::MinLength(n) => {
                focus_lexical.push(tool_arguments::emitted_json!(ctx; { "minLength": n }));
            }
            Constraint::MaxLength(n) => {
                focus_lexical.push(tool_arguments::emitted_json!(ctx; { "maxLength": n }));
            }
            // A class membership runs through the data graph's
            // `rdfs:subClassOf*` triples, which live on other `@graph` nodes: a
            // JSON Schema keyword judges only the instance location it applies
            // to and those beneath it, so none reaches them. `sh:minCount`,
            // `sh:maxCount`, `sh:uniqueLang` and `sh:qualifiedValueShape` are not
            // well-formed on a node shape, and a custom constraint component's
            // validator is a SPARQL query; each is dropped with its loss
            // recorded rather than skipped.
            Constraint::Class(_)
            | Constraint::MinCount(_)
            | Constraint::MaxCount(_)
            | Constraint::UniqueLang(true)
            | Constraint::QualifiedValueShape { .. }
            | Constraint::Component { .. } => {
                let term = constraint_term(c);
                let reason = if matches!(c, Constraint::Class(_)) {
                    "a class membership runs through rdfs:subClassOf* triples on other @graph \
                     nodes, which no JSON Schema keyword applied to this node reaches"
                } else {
                    "a constraint on the focus node itself has no projection in an object \
                     schema describing the node's properties"
                };
                ctx.record(term, shape_iri.term, reason, constraint_fact(c).as_slice());
                tool_arguments::push!(ctx; &mut comments,tool_arguments::format!(ctx;
                    "a node-level {term} constraint was dropped (no projection in an object schema)"
                ));
            }
            // `sh:uniqueLang false` checks nothing.
            Constraint::UniqueLang(false) => {}
        }
    }

    if node_list.present {
        tool_arguments::push!(ctx; &mut all_of,node_list.node_schema(shape_iri, ctx, &mut comments));
    }
    if !focus_lexical.is_empty() {
        let mut id = Map::new();
        id.insert(
            "type".to_owned(),
            tool_arguments::emitted_json!(ctx; "string"),
        );
        id.insert(
            "pattern".to_owned(),
            tool_arguments::emitted_json!(ctx; IRI_ID_PATTERN),
        );
        id.insert(
            "allOf".to_owned(),
            tool_arguments::emission_array!(ctx; focus_lexical),
        );
        tool_arguments::push!(ctx; &mut all_of,focus_id_schema(tool_arguments::map(ctx, id)));
    }

    // sh:closed: allow the ignored predicates, and the paths of the property
    // shapes that project no value schema, as declared keys too.
    if additional_properties_false {
        for k in closed_ignored.iter().chain(&permitted_keys) {
            if !properties.contains_key(k) {
                tool_arguments::insert!(ctx; &mut properties, k, tool_arguments::emitted_json!(ctx; true));
            }
        }
    }

    // Assemble.
    let mut obj: Map<String, Value> = Map::new();
    tool_arguments::insert!(ctx; &mut obj,
        "type",
        tool_arguments::emitted_json!(ctx; "object"),
    );

    tool_arguments::insert!(ctx; &mut obj,
        "properties",
        tool_arguments::map(ctx, properties),
    );

    if !required.is_empty() {
        required.sort();
        required.dedup();
        tool_arguments::insert!(ctx; &mut obj,
            "required",
            tool_arguments::emission_array!(ctx; required.into_iter().map(Value::String)),
        );
    }

    if additional_properties_false {
        tool_arguments::insert!(ctx; &mut obj,"additionalProperties", Value::Bool(false));
    }

    if !all_of.is_empty() {
        tool_arguments::insert!(ctx; &mut obj,"allOf", tool_arguments::emission_array!(ctx; all_of));
    }
    if !any_of.is_empty() {
        tool_arguments::insert!(ctx; &mut obj,"anyOf", tool_arguments::emission_array!(ctx; any_of));
    }
    if !one_of.is_empty() {
        tool_arguments::insert!(ctx; &mut obj,"oneOf", tool_arguments::emission_array!(ctx; one_of));
    }

    if !comments.is_empty() {
        comments.sort();
        comments.dedup();
        tool_arguments::insert!(ctx; &mut obj,
            "$comment",
            tool_arguments::emitted_json!(ctx; tool_arguments::join(ctx, &comments, "; ")),
        );
    }

    tool_arguments::map(ctx, obj)
}

// ── Per-property value schema ────────────────────────────────────────────────

/// Whether a value-level constraint is an EXACT complement under negation — the
/// only case in which a `sh:not` property inner may be emitted rather than
/// routed to a recorded loss.
///
/// Reduced to `sh:minCount` ALONE. Cardinality PRESENCE (`sh:minCount >= 1`) is
/// the sole value-level constraint whose positive projection is an exact
/// complement of the SHACL constraint under negation: it is expressed purely as
/// `required`, with NO value schema to widen. "Key present" is logically
/// equivalent to "the property has >= 1 value", so negating it is exactly "key
/// absent" ⟺ "< 1 value" — the SHACL complement.
///
/// Every VALUE constraint (`sh:datatype`, `sh:nodeKind`, `sh:in`,
/// `sh:languageIn`, `sh:pattern`, `sh:minLength`/`sh:maxLength`, the numeric
/// bounds `sh:minInclusive`/`sh:maxInclusive`/`sh:minExclusive`/`sh:maxExclusive`,
/// `sh:hasValue`) is deliberately excluded, because its positive projection
/// through [`compile_property`] is NOT an exact complement:
/// * Array/type vacuity — `sh:pattern`, the length bounds, the numeric bounds
///   and `sh:in` (a bare `enum` keyword) project to a JSON-Schema keyword that
///   applies only to its target primitive and passes vacuously for every other
///   type. For an array-valued node the scalar alternative is vacuously
///   satisfied, so under negation the negand widens to reject EVERY array-valued
///   node — a false-reject.
/// * Encoding mismatch — `sh:datatype`'s typed-literal object form projects an
///   instance encoding (`@type`-tagged objects) that does not line up
///   value-for-value with the negated instance, so the complement is not exact.
/// * Quantifier mismatch — `sh:hasValue` is EXISTENTIAL ("at least one value
///   equals `V`"), yet its `const` projection expresses the UNIVERSAL reading
///   ("p absent, OR every value equals `V`"). Negating the universal projection
///   is not negating the existential constraint; the two coincide only for a
///   single-value node, not in general.
///
/// So node-identity (`sh:class` → the shared `@type` [`type_discriminator`]) and
/// property presence (`sh:minCount >= 1` → `required`) are the ONLY two exact
/// projections under negation. Any other value constraint MUST route to a
/// recorded `sh:not` loss rather than an unsound `not`.
fn negand_value_constraint_ok(c: &Constraint) -> bool {
    matches!(c, Constraint::MinCount(_))
}

/// Whether a reifier annotation gives one of a shape's constraints a severity
/// outside `disallowed`, so that constraint need not decide conformance.
fn undecisive_annotation(
    annotations: &[ConstraintAnnotation],
    disallowed: &ConformanceDisallows,
) -> bool {
    annotations.iter().any(|annotation| {
        annotation
            .severity
            .as_ref()
            .is_some_and(|severity| !disallowed.contains(severity))
    })
}

/// Losslessly project the inner shape of a `sh:not` into the list of AND-conjunct
/// schemas — the parts whose conjunction `A ∧ B ∧ …` IS the inner (a node
/// conforms to the inner iff it satisfies EVERY part) — or `None` if any part of
/// the inner cannot be expressed exactly.
///
/// This function only returns the inner's conjuncts; it does NOT negate them.
/// The CALLER negates their conjunction as a whole (`¬(A ∧ B ∧ …)`), which is the
/// correct SHACL `sh:not` semantics — negating each part independently would be
/// strictly too narrow.
///
/// SOUND BY CONSTRUCTION: this is the polarity contract for negation. In negative
/// position every silently-dropped constraint *widens* the negand, so a single
/// unhandled construct turns the caller's assembled `{"not": …}` into a negation
/// of the permissive "any node" base — rejecting every node. This projector
/// therefore returns `Some(parts)` ONLY when it can express the whole inner, and
/// `None` (⇒ record a loss, emit no `not`) otherwise. It never drops-and-negates.
///
/// Expressible parts:
/// * node-level `sh:class X` ⇒ [`type_discriminator`] on `X`'s CURIE — but only
///   when `X` is in a declared namespace; an undeclared-namespace class would
///   compact to a full IRI that no instance's compacted `@type` can match (a
///   silently never-firing negation), so it is a loss instead.
/// * a direct-predicate `sh:property` whose ONLY constraints are `sh:minCount`
///   (with at least one n >= 1) ⇒ a `{properties, required}` conjunct expressing
///   pure PRESENCE via `required` (see [`negand_value_constraint_ok`]). A
///   property inner carrying ANY value constraint routes to a loss instead — no
///   value projection is an exact complement under negation.
///
/// Everything else (`sh:nodeKind`/`sh:datatype`/`sh:in`/… at node level, nested
/// `sh:not`/`sh:and`/`sh:or`/`sh:xone`/`sh:node`, non-predicate paths, nested or
/// reifier property shapes, an empty inner) ⇒ `None`.
fn compile_negand(inner: &Shape, ctx: &mut Ctx<'_>) -> Option<Vec<Value>> {
    compile_negand_guarded(inner, ctx, &mut ShapeProofStack::new())
}

fn compile_negand_guarded(
    inner: &Shape,
    ctx: &mut Ctx<'_>,
    active: &mut ShapeProofStack,
) -> Option<Vec<Value>> {
    if let Err(cause) = purrdf_stack::check_margin() {
        ctx.pattern_error.get_or_insert_with(|| {
            SchemaCompileError::Materialization(
                crate::PreparationRefusal::stack_guard(
                    "JSON Schema negated shape compilation",
                    cause,
                )
                .into(),
            )
        });
        return None;
    }
    let previous = ctx.model.clone();
    if let Some(model) = &inner.owner {
        ctx.model = Some(Arc::clone(model));
    }
    let identity = (
        ctx.model
            .as_ref()
            .map_or(0, |model| Arc::as_ptr(model).addr()),
        std::ptr::from_ref(inner).addr(),
    );
    // A complement needs a finite exact proof; revisiting a body is no proof
    // and does not select any recursive conformance assignment.
    if active.contains(&identity) {
        ctx.model = previous;
        return None;
    }
    active.push(identity);
    let result = compile_negand_body(inner, ctx, active);
    active.pop();
    ctx.model = previous;
    result
}

fn compile_negand_body(
    inner: &Shape,
    ctx: &mut Ctx<'_>,
    active: &mut ShapeProofStack,
) -> Option<Vec<Value>> {
    // An empty inner is the permissive base; negating it rejects everything.
    // Never emit a vacuous negation for it.
    if inner.constraints.is_empty() && inner.property_shapes.is_empty() {
        return None;
    }
    // A deactivated inner, or one whose results need not decide conformance (a
    // severity outside the default conformance-disallow set, on the shape or on
    // a reifier of one of its constraints), conforms where its constraints fail;
    // negating the constraints would reject nodes `sh:not` accepts.
    let disallowed = ConformanceDisallows::default();
    if inner.deactivated
        || !inner.deactivated_when.is_empty()
        || inner
            .constraint_annotations
            .iter()
            .any(|annotation| !annotation.deactivated_when.is_empty())
        || !disallowed.contains(&inner.severity)
        || undecisive_annotation(&inner.constraint_annotations, &disallowed)
    {
        return None;
    }

    let mut parts: Vec<Value> = Vec::new();

    // Node-level constraints: only `sh:class` is a losslessly-expressible
    // node-identity discriminator; anything else is not expressible in the
    // object projection and forces the whole negation to a loss.
    for c in &inner.constraints {
        if let Constraint::Reference(target) = c {
            let Some(model) = ctx.model.clone() else {
                ctx.pattern_error.get_or_insert_with(|| {
                    SchemaCompileError::Materialization(
                        crate::PreparationRefusal::UnboundReference.into(),
                    )
                });
                return None;
            };
            let definition = match model.definition_required(target) {
                Ok(definition) => definition,
                Err(error) => {
                    ctx.pattern_error
                        .get_or_insert_with(|| SchemaCompileError::Materialization(error.into()));
                    return None;
                }
            };
            parts.extend(compile_negand_guarded(definition, ctx, active)?);
            continue;
        }
        if matches!(c, Constraint::PropertyReference(_)) {
            continue;
        }
        // A class LIST is a disjunction, which one type discriminator cannot
        // state; only a single-class value is expressible here.
        let Constraint::Class(classes) = c else {
            return None;
        };
        if ctx.tool.is_some() {
            // Plain objects carry no RDF identity discriminator. Preserve this
            // negative RDF class condition through the original loss ledger.
            return None;
        }
        let [class] = classes.as_slice() else {
            return None;
        };
        if !ctx.ns.is_known(class.as_str()) {
            return None;
        }
        tool_arguments::push!(ctx; &mut parts,type_discriminator(&ctx.ns.compact_iri(class.as_str())));
    }

    // Property shapes: express only direct-predicate paths whose every value
    // constraint round-trips through `compile_property`.
    let inner_text = tool_arguments::format_text(ctx, format_args!("{}", inner.id));
    let inner_iri = ShapeName {
        term: &inner.id,
        text: &inner_text,
    };
    let model = ctx.model.clone();
    for view in inner.properties_in(model.as_deref()) {
        let view = match view {
            Ok(view) => view,
            Err(error) => {
                ctx.pattern_error
                    .get_or_insert_with(|| SchemaCompileError::Materialization(error.into()));
                return None;
            }
        };
        let ps = view.property;
        if view.deactivated()
            || !ps.deactivated_when.is_empty()
            || view
                .edge
                .is_some_and(|edge| !edge.deactivated_when.is_empty())
            || ps
                .constraint_annotations
                .iter()
                .any(|annotation| !annotation.deactivated_when.is_empty())
            || !disallowed.contains(view.severity())
            || undecisive_annotation(&ps.constraint_annotations, &disallowed)
            || !ps.property_shapes.is_empty()
            || !ps.reifier_shapes.is_empty()
            || ps.reification_required
            || ps.values.is_some()
            || ps.default_value.is_some()
        {
            return None;
        }
        let Path::Predicate(pred) = &ps.path else {
            return None;
        };
        if !ps.constraints.iter().all(negand_value_constraint_ok) {
            return None;
        }
        let key = tool_arguments::field_key(ctx, inner_iri.text, pred.as_str());
        // Presence-only negand (constraints are all `negand_value_constraint_ok`,
        // i.e. `sh:minCount`): the value-vocabulary `rdfs:range` enrichment is a
        // POSITIVE value projection and MUST NOT widen a negand (it would make the
        // emitted `not` reject the wrong nodes). Pass an empty predicate IRI so the
        // range lookup never fires here.
        let (value_schema, is_required) =
            compile_property(&ps.constraints, inner_iri, &key, "", ctx);
        // A property conjunct that neither requires the key nor restricts its
        // value matches every node (the permissive base); negating it would
        // reject all — the vacuous-not bug. Route such a bare/zero-cardinality
        // inner (only `sh:minCount 0`, or an empty constraint set) to a loss.
        let restricts_value = ps
            .constraints
            .iter()
            .any(|c| !matches!(c, Constraint::MinCount(_)));
        if !is_required && !restricts_value {
            return None;
        }
        let mut props: Map<String, Value> = Map::new();
        tool_arguments::insert!(ctx; &mut props,&key, value_schema);
        let mut obj: Map<String, Value> = Map::new();
        tool_arguments::insert!(ctx; &mut obj,"type", json!("object"));
        tool_arguments::insert!(ctx; &mut obj,"properties", tool_arguments::map(ctx, props));
        if is_required {
            tool_arguments::insert!(ctx; &mut obj,"required", json!([key]));
        }
        tool_arguments::push!(ctx; &mut parts,tool_arguments::map(ctx, obj));
    }

    if parts.is_empty() {
        return None;
    }

    // Deterministic order, independent of constraint-vector position.
    // The canonical sorter serializes each part once instead of on every
    // comparison.
    tool_arguments::sort_values(ctx, &mut parts);
    Some(parts)
}

/// The SHACL parameter a constraint is declared by — the loss code of a
/// constraint dropped whole.
pub(super) const fn constraint_term(constraint: &Constraint) -> &'static str {
    match constraint {
        Constraint::Reference(_) => "shape-reference",
        Constraint::PropertyReference(_) => "sh:property",
        Constraint::Class(_) => "sh:class",
        Constraint::Datatype(_) => "sh:datatype",
        Constraint::NodeKind(_) => "sh:nodeKind",
        Constraint::MinCount(_) => "sh:minCount",
        Constraint::MaxCount(_) => "sh:maxCount",
        Constraint::In(_) => "sh:in",
        Constraint::HasValue(_) => "sh:hasValue",
        Constraint::Pattern { .. } => "sh:pattern",
        Constraint::MinLength(_) => "sh:minLength",
        Constraint::MaxLength(_) => "sh:maxLength",
        Constraint::UniqueLang(_) => "sh:uniqueLang",
        Constraint::LanguageIn(_) => "sh:languageIn",
        Constraint::Not(_) => "sh:not",
        Constraint::Closed {
            mode: ClosedMode::Declared,
            ..
        } => "sh:closed",
        Constraint::Closed {
            mode: ClosedMode::ByTypes(_),
            ..
        } => "sh:closed sh:ByTypes",
        Constraint::MinInclusive(_) => "sh:minInclusive",
        Constraint::MaxInclusive(_) => "sh:maxInclusive",
        Constraint::MinExclusive(_) => "sh:minExclusive",
        Constraint::MaxExclusive(_) => "sh:maxExclusive",
        Constraint::And(_) => "sh:and",
        Constraint::Or(_) => "sh:or",
        Constraint::Xone(_) => "sh:xone",
        Constraint::Node(_) => "sh:node",
        Constraint::Sparql { .. } => "sh:sparql",
        Constraint::Equals(_) => "sh:equals",
        Constraint::Disjoint(_) => "sh:disjoint",
        Constraint::SubsetOf(_) => "sh:subsetOf",
        Constraint::LessThan(_) => "sh:lessThan",
        Constraint::LessThanOrEquals(_) => "sh:lessThanOrEquals",
        Constraint::QualifiedValueShape { .. } => "sh:qualifiedValueShape",
        Constraint::Expression { .. } => "sh:expression",
        Constraint::NodeByExpression { .. } => "sh:nodeByExpression",
        Constraint::MinListLength(_) => "sh:minListLength",
        Constraint::MaxListLength(_) => "sh:maxListLength",
        Constraint::UniqueMembers(_) => "sh:uniqueMembers",
        Constraint::MemberShape(_) => "sh:memberShape",
        Constraint::SingleLine(_) => "sh:singleLine",
        Constraint::RootClass(_) => "sh:rootClass",
        Constraint::SomeValue(_) => "sh:someValue",
        Constraint::UniqueValuesFor { .. } => "sh:uniqueValuesFor",
        Constraint::Component { .. } => "sh:ConstraintComponent",
    }
}

/// The typed fact for a pattern that has no ECMA-262 translation: the
/// unsupported construct, or the byte limit the translation exceeds.
pub(super) fn pattern_error_fact(
    error: &purrdf_core::xsd_regex::Ecma262Error,
) -> tool_arguments::Fact<'_> {
    use purrdf_core::xsd_regex::Ecma262Error;
    match error {
        Ecma262Error::Unsupported(construct) => {
            tool_arguments::Fact::Identifier("unsupported-construct", construct)
        }
        Ecma262Error::TooLarge => tool_arguments::Fact::Count(
            "translated-byte-limit",
            purrdf_core::xsd_regex::MAX_TRANSLATED_BYTES as u64,
        ),
        // The callers match exactly these two variants before recording.
        _ => unreachable!("only unsupported and oversized translations are recorded"),
    }
}

/// The fact naming a dropped constraint's custom component, when it is one: its
/// code alone does not say which.
fn constraint_fact(constraint: &Constraint) -> Option<tool_arguments::Fact<'_>> {
    match constraint {
        Constraint::Component { component, .. } => {
            Some(tool_arguments::Fact::Iri("component", component.as_str()))
        }
        _ => None,
    }
}

/// The severity a constraint's validation results carry: its reifier
/// annotation's `sh:severity` when the shapes graph states one, else the shape's.
fn constraint_severity<'a>(
    annotations: &'a [ConstraintAnnotation],
    index: usize,
    shape_severity: &'a Severity,
) -> &'a Severity {
    annotations
        .iter()
        .find(|annotation| annotation.constraint == AnnotatedConstraint::Constraint(index))
        .and_then(|annotation| annotation.severity.as_ref())
        .unwrap_or(shape_severity)
}

/// The constraints of a shape whose validation results decide conformance, in
/// declaration order; every other one is dropped and its loss recorded.
///
/// The schema states conformance under the default conformance-disallow set —
/// `sh:Violation`, `sh:Warning` and `sh:Info` (SHACL 1.2 Core) — for a report
/// that declares none. A constraint whose results carry any other severity
/// (`sh:Debug`, `sh:Trace`, a custom severity) never makes a node fail to
/// conform under that set, so enforcing it would reject conforming data; it is
/// dropped instead, with its loss recorded, since a caller disallowing that
/// severity would have it decide conformance.
fn enforced_constraints<'c>(
    constraints: &'c [Constraint],
    annotations: &[ConstraintAnnotation],
    shape_severity: &Severity,
    shape_iri: ShapeName<'_>,
    key: Option<&str>,
    comments: &mut Vec<String>,
    ctx: &mut Ctx<'_>,
) -> Vec<&'c Constraint> {
    let disallowed = ConformanceDisallows::default();
    let mut enforced = Vec::new();
    for (index, constraint) in constraints.iter().enumerate() {
        // Identity edges carry the referenced definition's severities. Filtering
        // the edge by its container would discard active child constraints.
        if matches!(
            constraint,
            Constraint::Reference(_) | Constraint::PropertyReference(_)
        ) {
            tool_arguments::push!(ctx; &mut enforced,constraint);
            continue;
        }
        let severity = constraint_severity(annotations, index, shape_severity);
        if disallowed.contains(severity) {
            tool_arguments::push!(ctx; &mut enforced,constraint);
            continue;
        }
        let term = constraint_term(constraint);
        let severity = severity.iri();
        let mut facts = vec![
            tool_arguments::Fact::Identifier("constraint", term),
            tool_arguments::Fact::Iri("severity", severity),
        ];
        if let Some(key) = key {
            facts.push(tool_arguments::Fact::Identifier("property", key));
        }
        ctx.record(
            "sh:severity",
            shape_iri.term,
            "a constraint whose results carry a severity outside the default \
             conformance-disallow set decides no conformance the schema states",
            &facts,
        );
        tool_arguments::push!(ctx; &mut *comments,match key {
            Some(key) => tool_arguments::format!(ctx;
                "a {term} constraint on property {key} was dropped (its severity <{severity}> \
                 does not decide conformance)"
            ),
            None => tool_arguments::format!(ctx;
                "a node-level {term} constraint was dropped (its severity <{severity}> does not \
                 decide conformance)"
            ),
        });
    }
    enforced
}

/// Whether an active property shape's emitted constraints exclude the unchecked
/// XMLLiteral branch. Count constraints apply here to the property's values;
/// member node shapes discard those counts before compiling a value schema.
pub(crate) fn property_excludes_xml(
    view: PropertyView<'_>,
    model: Option<&ModelOwner>,
) -> Result<bool, SchemaCompileError> {
    let property = view.property;
    if view.deactivated() || property.values.is_some() || property.default_value.is_some() {
        return Ok(false);
    }
    constraints_exclude_xml(
        &property.constraints,
        &property.constraint_annotations,
        view.severity(),
        XmlConstraintPosition::Property,
        &ConformanceDisallows::default(),
        model,
        &mut ShapeProofStack::new(),
    )
    .map_err(|error| SchemaCompileError::Materialization(error.into()))
}

type ShapeProofStack = purrdf_core::SmallVec<[(usize, usize); 8]>;

#[derive(Clone, Copy)]
enum XmlConstraintPosition {
    Property,
    Member,
}

/// Share the emitter's effective severity/annotation decision. Only constraints
/// that actually decide this projection's conformance can prove an exclusion.
fn constraints_exclude_xml(
    constraints: &[Constraint],
    annotations: &[ConstraintAnnotation],
    severity: &Severity,
    position: XmlConstraintPosition,
    disallowed: &ConformanceDisallows,
    model: Option<&ModelOwner>,
    active: &mut ShapeProofStack,
) -> Result<bool, crate::PreparationRefusal> {
    for (index, constraint) in constraints.iter().enumerate() {
        if (matches!(
            constraint,
            Constraint::Reference(_) | Constraint::PropertyReference(_)
        ) || disallowed.contains(constraint_severity(annotations, index, severity)))
            && constraint_excludes_xml(constraint, position, disallowed, model, active)?
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn member_excludes_xml(
    shape: &Shape,
    disallowed: &ConformanceDisallows,
    model: Option<&ModelOwner>,
    active: &mut ShapeProofStack,
) -> Result<bool, crate::PreparationRefusal> {
    purrdf_stack::check_margin().map_err(|cause| {
        crate::PreparationRefusal::stack_guard("JSON Schema XML exclusion proof", cause)
    })?;
    if shape.deactivated || !shape.deactivated_when.is_empty() {
        return Ok(false);
    }
    let model = shape.owner.as_deref().or(model);
    let identity = (
        model.map_or(0, |model| std::ptr::from_ref(model).addr()),
        std::ptr::from_ref(shape).addr(),
    );
    // Exclusion requires a finite witness. A repeated body supplies none; this
    // proof does not choose a recursive conformance assignment.
    if active.contains(&identity) {
        return Ok(false);
    }
    active.push(identity);
    let result = constraints_exclude_xml(
        &shape.constraints,
        &shape.constraint_annotations,
        &shape.severity,
        XmlConstraintPosition::Member,
        disallowed,
        model,
        active,
    );
    active.pop();
    result
}

/// A conservative proof over value constraints that the emitter actually keeps.
/// It annotates precision, rather than implementing another instance validator.
fn constraint_excludes_xml(
    constraint: &Constraint,
    position: XmlConstraintPosition,
    disallowed: &ConformanceDisallows,
    model: Option<&ModelOwner>,
    active: &mut ShapeProofStack,
) -> Result<bool, crate::PreparationRefusal> {
    Ok(match constraint {
        Constraint::Reference(target) => {
            let definition = model
                .ok_or(crate::PreparationRefusal::UnboundReference)?
                .definition_required(target)?;
            member_excludes_xml(definition, disallowed, model, active)?
        }
        Constraint::Datatype(datatypes) => datatypes
            .iter()
            .all(|datatype| datatype.as_str() != rdf::XML_LITERAL),
        Constraint::NodeKind(kinds) => kinds.iter().all(|kind| {
            !matches!(
                kind,
                NodeKindValue::Literal
                    | NodeKindValue::BlankNodeOrLiteral
                    | NodeKindValue::IriOrLiteral
            )
        }),
        Constraint::In(values) => values.iter().all(|value| {
            !matches!(value,
                Term::Literal(literal) if literal.datatype_str() == rdf::XML_LITERAL)
        }),
        Constraint::LanguageIn(_) => true,
        Constraint::MaxCount(0) => matches!(position, XmlConstraintPosition::Property),
        Constraint::Node(shape) => member_excludes_xml(shape, disallowed, model, active)?,
        Constraint::And(shapes) => {
            let mut witness = false;
            for shape in shapes {
                if member_excludes_xml(shape, disallowed, model, active)? {
                    witness = true;
                    break;
                }
            }
            witness
        }
        Constraint::Or(shapes) => {
            let mut all = true;
            for shape in shapes {
                if !member_excludes_xml(shape, disallowed, model, active)? {
                    all = false;
                    break;
                }
            }
            all
        }
        // Xone and negation are emitted only after their members' exactness and
        // projection-loss checks. Raw source membership cannot certify that
        // those checks retained the constraint, so it supplies no proof here.
        _ => false,
    })
}

/// Record what a property shape carries besides its constraints that its value
/// schema does not project: nested property shapes (`sh:property` on a property
/// shape, judging each value node's own properties), `sh:reifierShape` and
/// `sh:reificationRequired` (judging the reifiers of each value's triple, which
/// the projection does not attach to the value).
fn record_property_shape_losses(
    ps: &PropertyShape,
    shape_iri: ShapeName<'_>,
    key: &str,
    comments: &mut Vec<String>,
    ctx: &mut Ctx<'_>,
) {
    let active_nested = ps.property_shapes.iter().any(|nested| !nested.deactivated);
    let active_reifiers = ps.reifier_shapes.iter().any(|reifier| !reifier.deactivated);
    for (present, term, note) in [
        (
            active_nested,
            "sh:property",
            "a property shape nested under a property shape judges each value node's own \
             properties, which the value's node reference does not carry",
        ),
        (
            active_reifiers,
            "sh:reifierShape",
            "a reifier shape judges the reifiers of each value's triple, which the projected \
             value does not carry",
        ),
        (
            ps.reification_required,
            "sh:reificationRequired",
            "a requirement that each value's triple be reified has no projection in the value \
             schema",
        ),
    ] {
        if present {
            ctx.record(
                term,
                shape_iri.term,
                note,
                &[tool_arguments::Fact::Identifier("property", key)],
            );
            tool_arguments::push!(ctx; &mut *comments,tool_arguments::format!(ctx;
                "a {term} constraint on property {key} was dropped (no projection in its value \
                 schema)"
            ));
        }
    }
}

/// Record the loss of a property-pair constraint (SHACL 1.2 Core §7.6).
///
/// Every pair relates a property's values to the nodes a second property path
/// reaches from the same focus node — one IRI or any other path — and a JSON
/// Schema constrains each property on its own, so no pair has a projection here.
/// Each records the component's own code and a `$comment` naming what was
/// dropped, rather than vanishing from the schema.
fn record_pair_loss(
    ctx: &mut Ctx<'_>,
    comments: &mut Vec<String>,
    term: &'static str,
    path: &Path,
    shape_iri: ShapeName<'_>,
    key: Option<&str>,
) {
    let path_text = tool_arguments::path_text(ctx, path);
    let mut facts = vec![tool_arguments::Fact::Identifier("path", &path_text)];
    if let Some(key) = key {
        facts.push(tool_arguments::Fact::Identifier("property", key));
    }
    ctx.record(
        term,
        shape_iri.term,
        "a comparison of the values against the nodes another path reaches from the focus \
         node has no projection in this emitter",
        &facts,
    );
    tool_arguments::push!(ctx; &mut *comments,match key {
        Some(key) => tool_arguments::format!(ctx;
            "a {term} {path_text} constraint on property {key} was dropped (no projection in \
             this emitter)"
        ),
        None => tool_arguments::format!(ctx;
            "a node-level {term} {path_text} constraint was dropped (no projection in this \
             emitter)"
        ),
    });
}

/// Record the loss of one `sh:uniqueValuesFor` constraint, with a `$comment` naming
/// it.
///
/// SHACL 1.2 Core §7.9.5 compares a node's values against every OTHER target node
/// of the shape, and a JSON Schema judges one instance alone — `uniqueItems` is
/// uniqueness within one array, not across instances — so nothing is projected.
fn record_unique_values_loss(
    ctx: &mut Ctx<'_>,
    comments: &mut Vec<String>,
    properties: &[NamedNode],
    shape_iri: ShapeName<'_>,
    key: Option<&str>,
) {
    let mut names = Vec::new();
    for property in properties {
        tool_arguments::push!(ctx; &mut names,
            tool_arguments::format!(ctx; "<{}>", property.as_str()));
    }
    let listed = tool_arguments::join(ctx, &names, " ");
    let mut facts: Vec<tool_arguments::Fact<'_>> = properties
        .iter()
        .map(|property| tool_arguments::Fact::Iri("compared-property", property.as_str()))
        .collect();
    if let Some(key) = key {
        facts.push(tool_arguments::Fact::Identifier("property", key));
    }
    ctx.record(
        "sh:uniqueValuesFor",
        shape_iri.term,
        "a uniqueness condition on values across every target node of the shape has no \
         projection in a schema that judges one instance alone",
        &facts,
    );
    tool_arguments::push!(ctx; &mut *comments,match key {
        Some(key) => tool_arguments::format!(ctx;
            "a sh:uniqueValuesFor ({listed}) constraint on property {key} was dropped (no \
             projection in this emitter)"
        ),
        None => tool_arguments::format!(ctx;
            "a node-level sh:uniqueValuesFor ({listed}) constraint was dropped (no projection in \
             this emitter)"
        ),
    });
}

/// Compile one property shape's constraints into `(value_schema, is_required)`.
///
/// `value_schema` already accounts for cardinality: a single value when
/// `sh:maxCount 1`, otherwise an `array` wrapper with `minItems`/`maxItems`.
pub(super) fn compile_property(
    constraints: &[Constraint],
    shape_iri: ShapeName<'_>,
    key: &str,
    pred_iri: &str,
    ctx: &mut Ctx<'_>,
) -> (Value, bool) {
    let borrowed = tool_arguments::collect(ctx, constraints.iter());
    compile_property_refs(&borrowed, shape_iri, key, pred_iri, ctx)
}

fn compile_property_refs(
    constraints: &[&Constraint],
    shape_iri: ShapeName<'_>,
    key: &str,
    pred_iri: &str,
    ctx: &mut Ctx<'_>,
) -> (Value, bool) {
    tool_arguments::with_predicate(ctx, pred_iri, |ctx| {
        tool_arguments::numeric::with_scope(
            ctx,
            constraints,
            shape_iri.text,
            key,
            !pred_iri.is_empty(),
            |ctx| compile_property_refs_body(constraints, shape_iri, key, pred_iri, ctx),
        )
    })
}

fn compile_property_refs_body(
    constraints: &[&Constraint],
    shape_iri: ShapeName<'_>,
    key: &str,
    pred_iri: &str,
    ctx: &mut Ctx<'_>,
) -> (Value, bool) {
    if !tool_arguments::admit_property(constraints, shape_iri.text, key, ctx) {
        return (tool_arguments::emitted_json!(ctx; {}), false);
    }
    // The "scalar" value schema (a single value, pre-cardinality).
    let mut value: Map<String, Value> = Map::new();
    // One group of `anyOf` alternatives per value-type constraint
    // (`sh:datatype`, `sh:class`, `sh:nodeKind`, `sh:languageIn`, a
    // value-vocabulary range). A list value is a disjunction within its group;
    // the constraints themselves are conjunctive, so two groups are `allOf`.
    let mut groups: Vec<Vec<Value>> = Vec::new();
    // Every `sh:in` list; a value must be a member of each.
    let mut in_lists: Vec<Vec<Value>> = Vec::new();
    // The projected forms of a value that violates some constraint — the value
    // schema carries them under `not`.
    let mut rejected: Vec<Value> = Vec::new();
    // Every `sh:hasValue` term, projected: some value must be each one.
    let mut has_values: Vec<Value> = Vec::new();
    let mut patterns: Vec<String> = Vec::new();
    // The XSD/XPath source and flags of each translated pattern, for judging a
    // constant lexical form (`rdf:nil`'s IRI, `true`, `false`) at compile time.
    let mut sources: Vec<(&str, &str)> = Vec::new();
    let mut min_length: Option<u64> = None;
    let mut max_length: Option<u64> = None;
    let mut comments: Vec<String> = Vec::new();

    // Several property shapes on one path are merged, so every cardinality and
    // bound is the tightest of those declared.
    let mut min_count: Option<u64> = None;
    let mut max_count: Option<u64> = None;
    let mut single_line = false;
    let mut bounds: Vec<(Facet, &Term)> = Vec::new();
    let mut list = ListComponents::default();
    let admits = Admits::of(constraints);
    // The value schemas of the shape-based constraints at value position
    // (`sh:node`, `sh:and`, `sh:or`, `sh:xone`, `sh:not`): conjuncts every value
    // meets.
    let mut shape_conjuncts: Vec<Value> = Vec::new();
    // The value schemas of `sh:someValue`: existential, so they constrain the
    // values together — some value meets each.
    let mut some_values: Vec<Value> = Vec::new();

    // Value-vocabulary precedence (E4): whether ANY `sh:class` was present, and
    // the enum key emitted by a vocab-resolving `sh:class` (if any). Drives
    // whether the `rdfs:range` enum `$ref` applies after the loop.
    let mut had_any_class = false;
    let mut class_enum_key: Option<String> = None;

    for c in constraints {
        match c {
            Constraint::Reference(target) => {
                tool_arguments::push!(ctx; &mut shape_conjuncts,ctx.catalog_ref(target, Some((shape_iri, key))));
            }
            Constraint::PropertyReference(edge) => {
                if let Err(error) = ctx
                    .model
                    .as_ref()
                    .ok_or(crate::PreparationRefusal::UnboundReference)
                    .and_then(|model| model.property_definition(&edge.target))
                {
                    ctx.pattern_error
                        .get_or_insert_with(|| SchemaCompileError::Materialization(error.into()));
                    continue;
                }
                ctx.record("sh:property", shape_iri.term, "a value shape's property shapes judge the value's separate @graph node, beyond the projected value schema", &[]);
            }
            Constraint::MinCount(n) => min_count = Some(min_count.map_or(*n, |m| m.max(*n))),
            Constraint::MaxCount(n) => max_count = Some(max_count.map_or(*n, |m| m.min(*n))),
            // A SHACL list value is a disjunction (SHACL 1.2 Core §4.1.2): every
            // member contributes its alternative, and the alternatives are
            // emitted together as `anyOf`.
            Constraint::Datatype(datatypes) => {
                tool_arguments::push!(ctx; &mut groups,
                    tool_arguments::values!(ctx; datatypes.len(); datatypes
                        .iter()
                        .map(|dt| tool_arguments::datatype_schema(dt.as_str(), shape_iri, key, ctx))),
                );
            }
            Constraint::Class(classes) => {
                let mut alts: Vec<Value> = Vec::new();
                had_any_class = true;
                for c in classes {
                    if ctx.tool.is_some() {
                        tool_arguments::push!(ctx; &mut alts,tool_arguments::class_schema(c.as_str(), ctx));
                        continue;
                    }
                    // A `sh:class` pointing at a value-vocabulary class resolves to the
                    // enum `$ref` (projection-only), tightening the open node-ref to the
                    // anchor set WITHOUT touching the validating shape.
                    if let Some(enum_key) = ctx.value_vocab_enums.get(c.as_str()) {
                        alts.push(json!({ "$ref": format!("#/$defs/{enum_key}") }));
                        class_enum_key = Some(enum_key.clone());
                        continue;
                    }
                    // Resolve/emit by `def_key` — the SAME key the `$defs` map
                    // (built in `compile`) and `emitted_defs` (PASS 1, above) use.
                    // A bare local name would conflate a primary class with any
                    // non-primary class sharing its local name; `def_key` keeps
                    // them distinct (bare local name for the primary namespace,
                    // full CURIE — e.g. `math:Distribution` — for any other
                    // declared namespace), so the ref written here always matches
                    // an existing `$defs` entry or falls back to a permissive
                    // node-ref, never a dangling `$ref`.
                    // `rdf:nil` projects as the empty list, not a node
                    // reference, and may be an instance of any class the data
                    // graph types it with — its own `@graph` node carries that,
                    // as a node reference's does, so it is admitted as they are.
                    // A non-empty list's cells carry no `rdf:type` (see
                    // `crate::instance`), so it is an instance of no class.
                    tool_arguments::push!(ctx; &mut alts,nil_list_schema());
                    let def_key = ctx.ns.def_key(c.as_str());
                    let has_def = ctx.emitted_defs.contains(&def_key);
                    if ctx.ns.is_primary(c.as_str()) {
                        if has_def {
                            // The class has a NodeShape ⇒ a `$def` is emitted for it.
                            // Object property: a node ref OR the class `$ref`.
                            tool_arguments::push!(ctx; &mut alts,node_ref_schema());
                            tool_arguments::push!(ctx; &mut alts,tool_arguments::emitted_json!(ctx; { "$ref": tool_arguments::format!(ctx;"#/$defs/{def_key}") }));
                        } else {
                            // The class has NO NodeShape ⇒ no `$def` is emitted, so a
                            // `$ref` to it would dangle and make the schema
                            // uncompilable. Closed-world correct behaviour: instances
                            // reference such nodes by `@id` only; the node simply is
                            // not further constrained here. Emit the node-reference
                            // form WITHOUT the `$ref` branch.
                            let mut node_ref = node_ref_schema();
                            if let Value::Object(map) = &mut node_ref {
                                crate::json_model::insert_sorted(
                                    map,
                                    "$comment".to_owned(),
                                    tool_arguments::emitted_json!(ctx; tool_arguments::format!(ctx;
                                        "{} has no NodeShape; node reference only",
                                        ctx.ns.compact_iri(c.as_str())
                                    )),
                                );
                            }
                            tool_arguments::push!(ctx; &mut alts,node_ref);
                        }
                    } else if has_def {
                        // Non-primary class WITH a NodeShape ⇒ it DOES have a `$def`
                        // (keyed by its full CURIE — see `Namespaces::def_key`), so
                        // resolve to it exactly like a primary class, just under the
                        // CURIE key (e.g. `#/$defs/math:Distribution`). A JSON
                        // pointer reference segment does not need to escape `:`, so
                        // this pointer form is valid without further encoding.
                        tool_arguments::push!(ctx; &mut alts,node_ref_schema());
                        tool_arguments::push!(ctx; &mut alts,tool_arguments::emitted_json!(ctx; { "$ref": tool_arguments::format!(ctx;"#/$defs/{def_key}") }));
                    } else {
                        // External (non-primary) class with NO NodeShape: the value
                        // is still an RDF node reference, never a string literal, but
                        // a `$ref` would dangle (no `$def` for it), so emit the
                        // permissive node-reference form that accepts an `@id`
                        // object, keeping a `$comment` noting the external class.
                        let mut node_ref = node_ref_schema();
                        if let Value::Object(map) = &mut node_ref {
                            crate::json_model::insert_sorted(
                                map,
                                "$comment".to_owned(),
                                tool_arguments::emitted_json!(ctx; tool_arguments::format!(ctx;"external class {}", c.as_str())),
                            );
                        }
                        tool_arguments::push!(ctx; &mut alts,node_ref);
                    }
                }
                tool_arguments::push!(ctx; &mut groups,alts);
            }
            Constraint::NodeKind(kinds) => {
                if ctx.tool.is_some() {
                    // Plain literal carriers are selected after positive references.
                    continue;
                }
                let mut alts: Vec<Value> = Vec::new();
                // `rdf:nil` is an IRI projected as the empty list, and a
                // non-empty list's head cell a blank node projected as its
                // `@list` (see `crate::instance`).
                for nk in kinds {
                    match nk {
                        NodeKindValue::Literal => alts.extend(literal_schemas()),
                        NodeKindValue::Iri => {
                            tool_arguments::push!(ctx; &mut alts,iri_ref_schema());
                            tool_arguments::push!(ctx; &mut alts,nil_list_schema());
                        }
                        NodeKindValue::BlankNode => {
                            tool_arguments::push!(ctx; &mut alts,blank_ref_schema());
                            tool_arguments::push!(ctx; &mut alts,nonempty_list_schema());
                        }
                        NodeKindValue::BlankNodeOrIri => {
                            tool_arguments::push!(ctx; &mut alts,node_ref_schema());
                            tool_arguments::push!(ctx; &mut alts,any_list_schema());
                        }
                        NodeKindValue::IriOrLiteral => {
                            tool_arguments::push!(ctx; &mut alts,iri_ref_schema());
                            tool_arguments::push!(ctx; &mut alts,nil_list_schema());
                            alts.extend(literal_schemas());
                        }
                        NodeKindValue::BlankNodeOrLiteral => {
                            tool_arguments::push!(ctx; &mut alts,blank_ref_schema());
                            tool_arguments::push!(ctx; &mut alts,nonempty_list_schema());
                            alts.extend(literal_schemas());
                        }
                        NodeKindValue::TripleTerm => {
                            tool_arguments::push!(ctx; &mut alts,triple_ref_schema());
                        }
                    }
                }
                tool_arguments::push!(ctx; &mut groups,alts);
            }
            // The SHACL 1.2 list components (§4.9) each require every value to
            // be a SHACL list, then judge its members; see `ListComponents`.
            Constraint::MinListLength(_)
            | Constraint::MaxListLength(_)
            | Constraint::UniqueMembers(_)
            | Constraint::MemberShape(_) => list.add(c),
            Constraint::SingleLine(false) => {}
            // A line-break prohibition over literal lexical forms is exactly the
            // negation of `line_break_rejections` (see its documentation).
            Constraint::SingleLine(true) => single_line = true,
            Constraint::RootClass(_) => {
                ctx.record(
                    "sh:rootClass",
                    shape_iri.term,
                    "an rdfs:subClassOf* bound on class-valued values has no JSON Schema \
                     equivalent",
                    &[],
                );
                tool_arguments::push!(ctx; &mut comments,tool_arguments::format!(ctx;
                    "a sh:rootClass constraint on property {key} was dropped (no JSON Schema \
                     equivalent)"
                ));
            }
            // SHACL 1.2 Core §7.8.3: at least one value node conforms to the shape.
            Constraint::SomeValue(inner) => {
                if tool_arguments::numeric::requires_logical_proof(ctx) {
                    if let Some(mut schemas) = exact_member_schemas(
                        std::slice::from_ref(inner.as_ref()),
                        shape_iri,
                        key,
                        ctx,
                    ) {
                        if let Some(schema) = schemas.pop() {
                            tool_arguments::push!(ctx; &mut some_values,schema);
                        }
                    } else {
                        tool_arguments::numeric::refuse_logic(ctx, shape_iri.text, key);
                    }
                } else {
                    tool_arguments::push!(ctx; &mut some_values,compile_member_schema(inner, shape_iri, key, ctx));
                }
            }
            // Every value node conforms to the shape (§4.8.2) — or to every one
            // of the shapes (§4.6.2).
            Constraint::Node(inner) => {
                tool_arguments::push!(ctx; &mut shape_conjuncts,compile_member_schema(inner, shape_iri, key, ctx));
            }
            Constraint::And(members) => {
                for member in members {
                    tool_arguments::push!(ctx; &mut shape_conjuncts,compile_member_schema(member, shape_iri, key, ctx));
                }
            }
            // Every value node conforms to at least one of the shapes (§4.6.3). A
            // member schema that accepts more than its shape does keeps `anyOf`
            // accepting every conforming value.
            Constraint::Or(members) => {
                let alternatives: Vec<Value> = tool_arguments::values!(ctx; members.len(); members
                    .iter()
                    .map(|member| compile_member_schema(member, shape_iri, key, ctx)));
                tool_arguments::push!(ctx; &mut shape_conjuncts,tool_arguments::emitted_json!(ctx; { "anyOf": alternatives }));
            }
            // Every value node conforms to exactly one of the shapes (§4.6.4) —
            // `oneOf`'s exactly-one, but only over member schemas that accept
            // exactly the values their shapes accept: a wider member could make a
            // conforming value meet two, and `oneOf` reject it.
            Constraint::Xone(members) => match exact_member_schemas(members, shape_iri, key, ctx) {
                Some(alternatives) => {
                    tool_arguments::push!(ctx; &mut shape_conjuncts,tool_arguments::emitted_json!(ctx; { "oneOf": alternatives }));
                }
                None => {
                    ctx.record(
                        "sh:xone",
                        shape_iri.term,
                        "a member shape's value schema accepts values the shape does not, \
                             and exactly-one over a wider alternative can reject a conforming \
                             value",
                        &[],
                    );
                    tool_arguments::push!(ctx; &mut comments,tool_arguments::format!(ctx;
                        "a sh:xone constraint on property {key} was dropped (a member \
                             shape has no exact value schema)"
                    ));
                }
            },
            Constraint::In(terms) => {
                tool_arguments::push!(ctx; &mut in_lists,
                    tool_arguments::values!(ctx; terms.len(); terms
                        .iter()
                        .map(|t| tool_arguments::enum_value(t, ctx))),
                );
            }
            Constraint::HasValue(v) => {
                tool_arguments::push!(ctx; &mut has_values,tool_arguments::enum_value(v, ctx));
            }
            Constraint::Pattern { regex, flags, .. } => {
                let translation =
                    purrdf_core::xsd_regex::to_ecma_262(regex, flags.as_deref().unwrap_or(""));
                if translation.as_ref().err().is_some_and(|error| {
                    tool_arguments::pattern_resource_refusal(ctx, shape_iri.text, key, error)
                }) {
                    continue;
                }
                match translation {
                    Ok(pattern) => {
                        tool_arguments::push!(ctx; &mut patterns,pattern);
                        sources.push((regex.as_str(), flags.as_deref().unwrap_or("")));
                    }
                    // The pattern is valid but its translation exceeds the
                    // size bound (every flag, `i` included, has an exact
                    // ECMA-262 rewrite): emitting any other pattern would judge
                    // a different language, so none is, and the loss is
                    // recorded.
                    Err(
                        error @ (purrdf_core::xsd_regex::Ecma262Error::Unsupported(_)
                        | purrdf_core::xsd_regex::Ecma262Error::TooLarge),
                    ) => {
                        ctx.record(
                            "sh:pattern",
                            shape_iri.term,
                            "the pattern has no ECMA-262 translation",
                            &[
                                tool_arguments::Fact::Identifier("pattern", regex),
                                pattern_error_fact(&error),
                                tool_arguments::Fact::Identifier("property", key),
                            ],
                        );
                        tool_arguments::push!(ctx; &mut comments,tool_arguments::format!(ctx;
                            "a sh:pattern constraint on property {key} was dropped (no \
                             ECMA-262 translation: {error})"
                        ));
                    }
                    // A pattern outside the XSD/XPath language is a broken shape.
                    Err(error) => {
                        if ctx.pattern_error.is_none() {
                            ctx.pattern_error = Some(SchemaCompileError::Pattern {
                                shape: shape_iri.text.to_owned(),
                                property: key.to_owned(),
                                reason: error.to_string(),
                            });
                        }
                    }
                }
            }
            Constraint::MinLength(n) => min_length = Some(min_length.map_or(*n, |m| m.max(*n))),
            Constraint::MaxLength(n) => max_length = Some(max_length.map_or(*n, |m| m.min(*n))),
            Constraint::MinInclusive(t) => {
                tool_arguments::push!(ctx; &mut bounds,(Facet::MinInclusive, t));
            }
            Constraint::MaxInclusive(t) => {
                tool_arguments::push!(ctx; &mut bounds,(Facet::MaxInclusive, t));
            }
            Constraint::MinExclusive(t) => {
                tool_arguments::push!(ctx; &mut bounds,(Facet::MinExclusive, t));
            }
            Constraint::MaxExclusive(t) => {
                tool_arguments::push!(ctx; &mut bounds,(Facet::MaxExclusive, t));
            }
            Constraint::LanguageIn(tags) => {
                tool_arguments::push!(ctx; &mut groups,vec![lang_literal_schema(tags)]);
            }
            Constraint::Sparql { .. } => {
                ctx.record(
                    "sh:sparql",
                    shape_iri.term,
                    "SPARQL-AF constraint has no JSON Schema equivalent",
                    &[],
                );
                tool_arguments::push!(ctx; &mut comments,tool_arguments::format!(ctx;
                    "a sh:sparql constraint on property {key} was dropped (no JSON Schema equivalent)"
                ));
            }
            Constraint::Expression { .. } => {
                ctx.record(
                    "sh:expression",
                    shape_iri.term,
                    "SHACL-AF expression constraint has no JSON Schema equivalent",
                    &[],
                );
                tool_arguments::push!(ctx; &mut comments,tool_arguments::format!(ctx;
                    "a sh:expression constraint on property {key} was dropped (no JSON Schema equivalent)"
                ));
            }
            Constraint::NodeByExpression { .. } => {
                ctx.record(
                    "sh:nodeByExpression",
                    shape_iri.term,
                    "SHACL node-expression-computed node shapes have no JSON Schema equivalent",
                    &[],
                );
                tool_arguments::push!(ctx; &mut comments,tool_arguments::format!(ctx;
                    "a sh:nodeByExpression constraint on property {key} was dropped (no JSON \
                     Schema equivalent)"
                ));
            }
            // Every value node does not conform to the shape (§4.6.1) — `not` over
            // the shape's value schema, which must accept exactly the values the
            // shape does: under negation a wider schema rejects conforming values.
            Constraint::Not(inner) => {
                match exact_member_schemas(std::slice::from_ref(&**inner), shape_iri, key, ctx) {
                    Some(mut negand) => {
                        tool_arguments::push!(ctx; &mut shape_conjuncts,tool_arguments::emitted_json!(ctx; { "not": negand.remove(0) }));
                    }
                    None => {
                        ctx.record(
                            "sh:not",
                            shape_iri.term,
                            "the negated shape's value schema accepts values the shape does not, \
                             and negating a wider schema rejects conforming values",
                            &[],
                        );
                        tool_arguments::push!(ctx; &mut comments,tool_arguments::format!(ctx;
                            "a sh:not constraint on property {key} was dropped (its shape has no \
                             exact value schema)"
                        ));
                    }
                }
            }
            Constraint::Equals(path) => {
                record_pair_loss(ctx, &mut comments, "sh:equals", path, shape_iri, Some(key));
            }
            Constraint::Disjoint(path) => {
                record_pair_loss(
                    ctx,
                    &mut comments,
                    "sh:disjoint",
                    path,
                    shape_iri,
                    Some(key),
                );
            }
            Constraint::SubsetOf(path) => {
                record_pair_loss(
                    ctx,
                    &mut comments,
                    "sh:subsetOf",
                    path,
                    shape_iri,
                    Some(key),
                );
            }
            Constraint::UniqueValuesFor { properties, .. } => {
                record_unique_values_loss(ctx, &mut comments, properties, shape_iri, Some(key));
            }
            Constraint::LessThan(path) => {
                record_pair_loss(
                    ctx,
                    &mut comments,
                    "sh:lessThan",
                    path,
                    shape_iri,
                    Some(key),
                );
            }
            Constraint::LessThanOrEquals(path) => {
                record_pair_loss(
                    ctx,
                    &mut comments,
                    "sh:lessThanOrEquals",
                    path,
                    shape_iri,
                    Some(key),
                );
            }
            // `sh:uniqueLang false` checks nothing.
            Constraint::UniqueLang(false) => {}
            // A value node is projected as a node reference `{"@id": …}` (its own
            // properties live on its separate `@graph` node) or a literal, so the
            // value node's own closed property set has nothing in the value to
            // judge; a qualified count relates several values to a shape;
            // `sh:uniqueLang true` compares the language tags of several values,
            // which a schema constraining each value alone cannot; and a custom
            // constraint component's validator is a SPARQL query. Each is dropped,
            // its loss recorded.
            Constraint::UniqueLang(true)
            | Constraint::Closed { .. }
            | Constraint::QualifiedValueShape { .. }
            | Constraint::Component { .. } => {
                let term = constraint_term(c);
                let mut facts = vec![tool_arguments::Fact::Identifier("property", key)];
                facts.extend(constraint_fact(c));
                ctx.record(
                    term,
                    shape_iri.term,
                    "a constraint on a property's value nodes has no projection in its value \
                     schema",
                    &facts,
                );
                tool_arguments::push!(ctx; &mut comments,tool_arguments::format!(ctx;
                    "a {term} constraint on property {key} was dropped (no projection in its \
                     value schema)"
                ));
            }
        }
    }

    // Value-vocabulary `rdfs:range` path (E4 precedence): an explicit `sh:class`
    // always wins. Only a property with NO `sh:class` takes the range-derived enum
    // `$ref`; a `sh:class` that coexists with a value-vocabulary range records a
    // conflict loss (the range enum is suppressed).
    if let Some(range_keys) = ctx.predicate_ranges.get(pred_iri).cloned() {
        match (&class_enum_key, had_any_class) {
            (Some(class_key), _) => {
                // A vocab `sh:class` already emitted its enum `$ref`; it wins.
                if range_keys.iter().any(|range_key| range_key != class_key) {
                    let mut facts = vec![
                        tool_arguments::Fact::Iri("predicate", pred_iri),
                        tool_arguments::Fact::Identifier("class", class_key),
                    ];
                    facts.extend(
                        range_keys
                            .iter()
                            .map(|range| tool_arguments::Fact::Identifier("range", range)),
                    );
                    ctx.record(
                        "rdfs:range",
                        shape_iri.term,
                        "a predicate with a value-vocabulary sh:class has conflicting \
                         value-vocabulary rdfs:ranges; sh:class wins, range enum suppressed",
                        &facts,
                    );
                }
            }
            (None, true) => {
                // A non-vocab `sh:class` is present; it wins, range enum suppressed.
                let mut facts = vec![tool_arguments::Fact::Iri("predicate", pred_iri)];
                facts.extend(
                    range_keys
                        .iter()
                        .map(|range| tool_arguments::Fact::Identifier("range", range)),
                );
                ctx.record(
                    "rdfs:range",
                    shape_iri.term,
                    "a predicate with a sh:class has a value-vocabulary rdfs:range; sh:class \
                     wins, range enum suppressed",
                    &facts,
                );
            }
            (None, false) => {
                // Open vocabulary (no sh:class): every range is conjunctive.
                let mut refs: Vec<Value> = range_keys
                    .into_iter()
                    .map(|range_key| tool_arguments::emitted_json!(ctx; { "$ref": tool_arguments::format!(ctx;"#/$defs/{range_key}") }))
                    .collect();
                tool_arguments::push!(ctx; &mut groups,vec![if refs.len() == 1 {
                    refs.pop().expect("one range ref")
                } else {
                    tool_arguments::emitted_json!(ctx; { "allOf": refs })
                }]);
            }
        }
    }

    let number_carrier = tool_arguments::numeric::number_carrier(&groups, &shape_conjuncts, ctx);
    if ctx.tool.is_some() {
        for constraint in constraints {
            if !tool_arguments::step(ctx) {
                break;
            }
            if let Constraint::NodeKind(kinds) = constraint {
                tool_arguments::push!(ctx; &mut groups, vec![tool_arguments::node_kind_schema(kinds, number_carrier, ctx)]);
            }
        }
    }

    // `sh:in`: a value is a member of every list.
    if let Some((first, rest)) = in_lists.split_first() {
        let mut members: Vec<Value> = tool_arguments::values!(ctx; first.len(); first
            .iter()
            .filter(|member| rest.iter().all(|list| list.contains(member)))
            .map(|member| tool_arguments::emitted_json!(ctx; member)));
        tool_arguments::sort_values(ctx, &mut members);
        members.dedup();
        if members.is_empty() {
            // No term is in every list: no value conforms.
            tool_arguments::push!(ctx; &mut rejected,tool_arguments::emitted_json!(ctx; {}));
        } else {
            tool_arguments::insert!(ctx; &mut value,"enum", tool_arguments::emission_array!(ctx; members));
        }
    }

    // The list components: every value is a SHACL list. A list the projection
    // converts is its `{"@list": [...]}` object, judged here; one it keeps as
    // linked `@graph` nodes is a node reference, whose members no keyword of
    // this value's schema reaches (see `ListComponents::record_node_form_losses`).
    if list.present {
        tool_arguments::push!(ctx; &mut groups,vec![
            list.value_schema(shape_iri, key, ctx),
            node_ref_schema(),
        ]);
    }

    // The numeric range bounds (see `numeric_order`).
    if !bounds.is_empty() {
        compile_bounds(
            &bounds,
            constraints,
            admits,
            shape_iri,
            key,
            &mut value,
            &mut rejected,
            &mut comments,
            ctx,
        );
    }

    // A rejected form no group admits needs no rejecting: the groups already
    // reject it. Dropping those keeps the schema no wider and lets a consumer read
    // the positive keywords alone (an `xsd:string` value schema needs no rule
    // for a literal object it never admits).
    let admitted = groups.iter().filter(|alts| !alts.is_empty()).fold(
        ProjectedKinds::ALL,
        |admitted, alts| {
            admitted.intersect(alts.iter().fold(ProjectedKinds::NONE, |kinds, alt| {
                kinds.union(ProjectedKinds::of(alt))
            }))
        },
    );
    // The typed-literal `@type`s every `sh:datatype` admits, when one is
    // present: a typed rejection naming another `@type` rejects nothing the
    // value schema admits.
    let admitted_types: Option<BTreeSet<String>> = if ctx.tool.is_none() {
        constraints
            .iter()
            .filter_map(|constraint| match constraint {
                Constraint::Datatype(datatypes) => Some(
                    datatypes
                        .iter()
                        .map(|dt| ctx.ns.compact_iri(dt.as_str()))
                        .collect::<BTreeSet<String>>(),
                ),
                _ => None,
            })
            .reduce(|left, right| left.intersection(&right).cloned().collect())
    } else {
        None
    };
    let rejection_admissible = move |rejection: &Value| {
        !ProjectedKinds::of(rejection).intersect(admitted).is_empty()
            && admitted_types
                .as_ref()
                .is_none_or(|types| typed_rejection_reaches(rejection, types))
    };
    if list.present && !admitted.intersect(ProjectedKinds::NODE).is_empty() {
        list.record_node_form_losses(shape_iri, key, ctx, &mut comments);
    }

    // Normalize each group to one schema (its only alternative, or their
    // `anyOf`), in a stable order, de-duplicated.
    let mut group_schemas: Vec<Value> = tool_arguments::values!(ctx; groups.len(); groups
    .into_iter()
    .filter(|alts| !alts.is_empty())
    .map(|mut alts| {
        tool_arguments::sort_values(ctx, &mut alts);
        alts.dedup();
        if alts.len() == 1 {
            alts.remove(0)
        } else {
            tool_arguments::emitted_json!(ctx; { "anyOf": alts })
        }
    }));
    tool_arguments::sort_values(ctx, &mut group_schemas);
    group_schemas.dedup();
    if group_schemas.len() == 1 {
        // Fold the one group into the value map.
        match crate::json_model::into_object(group_schemas.pop().expect("one group schema")) {
            Ok(only) => {
                for (k, v) in only {
                    value.entry(k).or_insert(v);
                }
            }
            // A contradictory datatype group is the boolean false schema.
            // It must remain a conjunct when it cannot be folded into a map.
            Err(boolean) => {
                tool_arguments::insert!(ctx; &mut value, "allOf", tool_arguments::emitted_json!(ctx; [boolean]));
            }
        }
    } else if !group_schemas.is_empty() {
        tool_arguments::insert!(ctx; &mut value,"allOf", tool_arguments::emission_array!(ctx; group_schemas));
    }

    // The lexical-form constraints (see `lexical_form_rejections`).
    patterns.sort();
    patterns.dedup();
    let lexical = !patterns.is_empty() || min_length.is_some() || max_length.is_some();
    if let Some((first, rest)) = patterns.split_first() {
        tool_arguments::insert!(ctx; &mut value,
            "pattern",
            tool_arguments::emitted_json!(ctx; first),
        );
        for pattern in rest {
            tool_arguments::push!(ctx; &mut rejected,tool_arguments::emitted_json!(ctx; { "type": "string", "not": { "pattern": pattern } }));
        }
    }
    let carries_literals = ctx.tool.is_none();
    for pattern in patterns.iter().filter(|_| carries_literals) {
        tool_arguments::push!(ctx; &mut rejected,literal_value_rejection(
            tool_arguments::emitted_json!(ctx; { "not": { "pattern": pattern } }),
        ));
    }
    if let Some(n) = min_length {
        tool_arguments::insert!(ctx; &mut value,
            "minLength",
            tool_arguments::emitted_json!(ctx; n),
        );
        if n > 0 && ctx.tool.is_none() {
            tool_arguments::push!(ctx; &mut rejected,literal_value_rejection(
                tool_arguments::emitted_json!(ctx; { "maxLength": n - 1 }),
            ));
        }
    }
    if let Some(n) = max_length {
        tool_arguments::insert!(ctx; &mut value,
            "maxLength",
            tool_arguments::emitted_json!(ctx; n),
        );
        if let Some(next) = n.checked_add(1)
            && ctx.tool.is_none()
        {
            tool_arguments::push!(ctx; &mut rejected,literal_value_rejection(
                tool_arguments::emitted_json!(ctx; { "minLength": next }),
            ));
        }
    }
    if lexical {
        // "a validation result for each value node that is a blank node" — a
        // blank node reference or a non-empty list, whose head cell is one —
        // and a triple term has no lexical form (`str` is undefined on it)
        // either.
        if ctx.tool.is_none() {
            tool_arguments::push!(ctx; &mut rejected,blank_ref_schema());
            tool_arguments::push!(ctx; &mut rejected,nonempty_list_schema());
            tool_arguments::push!(ctx; &mut rejected,triple_ref_schema());
        }
        let lexical = LexicalConstraints {
            patterns: &patterns,
            sources: &sources,
            min_length,
            max_length,
        };
        if ctx.tool.is_none() {
            lexical.reject_violations(&mut rejected);
        } else if !admitted.intersect(ProjectedKinds::BOOLEAN).is_empty() {
            for (scalar, text) in [(true, "true"), (false, "false")] {
                if lexical.violated_by_admitted(text, shape_iri.text, key, ctx) {
                    tool_arguments::push!(ctx; &mut rejected, tool_arguments::emitted_json!(ctx; { "const": scalar }));
                }
            }
        }
        lexical.judge_integers(
            constraints,
            admits,
            shape_iri,
            key,
            &mut rejected,
            &mut comments,
            ctx,
        );
        lexical.judge_plain_numbers(
            constraints,
            shape_iri,
            key,
            &mut rejected,
            &mut comments,
            ctx,
        );
    }
    if single_line {
        if ctx.tool.is_some() {
            tool_arguments::push!(ctx; &mut rejected, tool_arguments::emitted_json!(ctx; { "type": "string", "pattern": LINE_BREAK_PATTERN }));
        } else {
            rejected.extend(line_break_rejections());
        }
    }
    rejected.retain(|rejection| {
        rejection_admissible(rejection)
            && (ctx.tool.is_none() || !tool_arguments::is_carrier_rejection(rejection))
    });
    if ctx.tool.is_some() && lexical && !admitted.intersect(ProjectedKinds::NODE).is_empty() {
        tool_arguments::push!(ctx; &mut rejected,tool_arguments::emitted_json!(ctx; { "type": "object" }));
    }
    if !rejected.is_empty() {
        tool_arguments::sort_values(ctx, &mut rejected);
        rejected.dedup();
        let negand = if rejected.len() == 1 {
            rejected.remove(0)
        } else {
            tool_arguments::emitted_json!(ctx; { "anyOf": rejected })
        };
        tool_arguments::insert!(ctx; &mut value,"not", negand);
    }

    if !comments.is_empty() {
        comments.sort();
        comments.dedup();
        tool_arguments::insert!(ctx; &mut value,
            "$comment",
            tool_arguments::emitted_json!(ctx; tool_arguments::join(ctx, &comments, "; ")),
        );
    }

    // A lone catalog reference is already the complete value schema. Wrapping
    // it in allOf allocates another container and makes downstream carriers
    // report an intersection loss for a plain reference.
    if value.is_empty()
        && shape_conjuncts.len() == 1
        && shape_conjuncts[0]
            .as_object()
            .is_some_and(|body| body.len() == 1 && body.contains_key("$ref"))
    {
        let mut reference = shape_conjuncts.pop().expect("one reference");
        value.extend(std::mem::take(
            reference.as_object_mut().expect("checked reference object"),
        ));
    }
    if !shape_conjuncts.is_empty() {
        let mut all = value
            .remove("allOf")
            .and_then(|value| crate::json_model::into_array(value).ok())
            .unwrap_or_default();
        all.extend(shape_conjuncts);
        tool_arguments::insert!(ctx; &mut value,"allOf", tool_arguments::emission_array!(ctx; all));
    }

    if ctx.tool.is_some() {
        value
            .entry("type".to_owned())
            .or_insert_with(|| tool_arguments::numeric::default_types(number_carrier, ctx));
    }
    // `sh:hasValue` is existential — some value is the term — so it constrains
    // the property's values together, never each one: a lone value must be the
    // term, and an array of values must contain it. `sh:someValue` is the same
    // quantifier over a shape: a lone value must meet its value schema, and an
    // array must contain one that does.
    tool_arguments::sort_values(ctx, &mut has_values);
    has_values.dedup();
    // Where one value is written unwrapped beside the array form of several (see
    // below), the value schema must reject an array itself — see
    // `rejects_arrays` — or an array of values would pass through the
    // single-value alternative with no member judged.
    let requires_value = !has_values.is_empty() || !some_values.is_empty();
    let floor = u64::from(requires_value);
    let single_beside_array = max_count != Some(1)
        && max_count.is_none_or(|n| n >= 1)
        && min_count.map_or(floor, |n| n.max(floor)) <= 1
        && ctx.tool.is_none();
    // Only a value schema or an array form that judges something can be bypassed:
    // an unconstrained value beside an unbounded array of unconstrained values
    // accepts every array either way.
    let judges = value.keys().any(|key| key != "$comment") || max_count.is_some() || requires_value;
    if single_beside_array && judges && !rejects_arrays(&tool_arguments::map(ctx, value.clone())) {
        tool_arguments::insert!(ctx; &mut value,
            "type",
            tool_arguments::emitted_json!(ctx; ["boolean", "number", "object", "string"]),
        );
    }
    let item = tool_arguments::clone_map(ctx, &value);
    match has_values.as_slice() {
        [] => {}
        [only] => {
            let constant = tool_arguments::emitted_json!(ctx; only);
            tool_arguments::insert!(ctx; &mut value,"const", constant);
        }
        several => {
            let consts: Vec<Value> = tool_arguments::values!(ctx; several.len(); several
                .iter()
                .map(|v| tool_arguments::emitted_json!(ctx; { "const": v })));
            tool_arguments::insert!(ctx; &mut value,"allOf", {
                let mut all = value
                    .remove("allOf")
                    .and_then(|value| crate::json_model::into_array(value).ok())
                    .unwrap_or_default();
                tool_arguments::extend(ctx, &mut all, consts);
                tool_arguments::emission_array!(ctx; all)
            });
        }
    }
    if !some_values.is_empty() {
        let mut all = value
            .remove("allOf")
            .and_then(|value| crate::json_model::into_array(value).ok())
            .unwrap_or_default();
        let cloned = tool_arguments::clone_values(ctx, &some_values);
        tool_arguments::extend(ctx, &mut all, cloned);
        tool_arguments::insert!(ctx; &mut value,"allOf", tool_arguments::emission_array!(ctx; all));
    }
    let single = tool_arguments::map(ctx, value);

    // `sh:hasValue` and `sh:someValue` require a value, so each implies
    // `sh:minCount 1`, stated as such so that the schema reads back as the
    // constraints it projects.
    if !has_values.is_empty() || !some_values.is_empty() {
        min_count = Some(min_count.map_or(1, |n| n.max(1)));
    }
    // Required iff minCount >= 1.
    let is_required = min_count.is_some_and(|n| n >= 1);

    // Cardinality wrapping: maxCount==1 → single; else array.
    //
    // JSON-LD convention (and the [`crate::instance`] projector's exact
    // behaviour): a property with a SINGLE value is emitted UNWRAPPED — a bare
    // scalar / `{"@id":..}` / `{"@value":..}` — and only multi-valued properties
    // are wrapped in a JSON array. So an array-cardinality property schema must
    // accept BOTH the bare single form and the array form, or it would reject
    // SHACL-conformant single-value data the projector legitimately emits.
    //
    // Soundness: accepting the bare single form is sound iff `minCount <= 1`. The
    // projector only emits the bare form when the data has EXACTLY ONE value;
    // such data conforms to SHACL only when `minCount <= 1` (a `minCount >= 2`
    // shape rejects single-value data, so no conforming document holds it). When
    // `minCount >= 2` we therefore keep the strict array form so the schema does
    // not admit data SHACL rejects.
    let schema = if max_count == Some(1) {
        if ctx.tool.is_some() && min_count.is_some_and(|n| n > 1) {
            tool_arguments::emitted_json!(ctx; false)
        } else {
            single
        }
    } else {
        let mut arr: Map<String, Value> = Map::new();
        tool_arguments::insert!(ctx; &mut arr,
            "type",
            tool_arguments::emitted_json!(ctx; "array"),
        );
        tool_arguments::insert!(ctx; &mut arr,"items", item);
        let mut contained: Vec<Value> = tool_arguments::values!(ctx; has_values.len(); has_values
            .iter()
            .map(|v| tool_arguments::emitted_json!(ctx; { "const": v })));
        tool_arguments::extend(ctx, &mut contained, some_values);
        match contained.as_slice() {
            [] => {}
            [only] => {
                let contained = tool_arguments::emitted_json!(ctx; only);
                tool_arguments::insert!(ctx; &mut arr,"contains", contained);
            }
            several => {
                tool_arguments::insert!(ctx; &mut arr,
                    "allOf",
                    tool_arguments::emission_array!(ctx;
                        several
                            .iter()
                            .map(
                                |schema| tool_arguments::emitted_json!(ctx; { "contains": schema }),
                            )
                            .collect::<Vec<_>>(),
                    ),
                );
            }
        }
        if let Some(n) = min_count
            && n > 0
        {
            tool_arguments::insert!(ctx; &mut arr,"minItems", tool_arguments::emitted_json!(ctx; n));
        }
        if let Some(n) = max_count {
            tool_arguments::insert!(ctx; &mut arr,"maxItems", tool_arguments::emitted_json!(ctx; n));
        }
        let array_form = tool_arguments::map(ctx, arr);

        // Both count bounds must admit one before adding the unwrapped form.
        // In particular, maxCount=0 cannot be bypassed by a bare single value.
        if single_beside_array {
            tool_arguments::emitted_json!(ctx; { "anyOf": [single, array_form] })
        } else {
            array_form
        }
    };

    (schema, is_required)
}

/// Whether `schema` rejects every JSON array — conservatively: `false` whenever
/// its keywords do not show it.
///
/// The projection writes one value unwrapped and several as an array (see
/// [`compile_property`]), and a lone value is never itself an array — a list is an
/// `{"@list": …}` object. A value schema that does not reject an array would let
/// the single-value alternative accept an array of values without its `items`
/// ever being judged: every keyword that tests only strings, numbers or objects
/// (`pattern`, a length, `not`) passes an array vacuously.
pub(super) fn rejects_arrays(schema: &Value) -> bool {
    let Some(object) = schema.as_object() else {
        return schema == &Value::Bool(false);
    };
    let not_array = |value: &Value| !value.is_array();
    if let Some(kind) = object.get("type") {
        match kind {
            Value::String(name) => return name != "array",
            Value::Array(names) => return names.iter().all(|name| name != "array"),
            _ => {}
        }
    }
    // Every definition this compiler emits is an object schema or an enumeration
    // of strings.
    if object
        .get("$ref")
        .and_then(Value::as_str)
        .is_some_and(|target| target.starts_with("#/$defs/"))
    {
        return true;
    }
    if object.get("const").is_some_and(not_array)
        || object
            .get("enum")
            .and_then(Value::as_array)
            .is_some_and(|values| values.iter().all(not_array))
    {
        return true;
    }
    let every = |key: &str| {
        object
            .get(key)
            .and_then(Value::as_array)
            .is_some_and(|branches| !branches.is_empty() && branches.iter().all(rejects_arrays))
    };
    every("anyOf")
        || every("oneOf")
        || object
            .get("allOf")
            .and_then(Value::as_array)
            .is_some_and(|branches| branches.iter().any(rejects_arrays))
}

/// The ECMA-262 pattern a lexical form containing a line break matches: one of
/// the four characters SHACL 1.2 Core §7.4.4 names — line feed, carriage return,
/// vertical tab and form feed — anywhere in the string.
const LINE_BREAK_PATTERN: &str = "[\\n\\r\\u000B\\u000C]";

/// Which kinds of projected value (see [`crate::instance`]) a schema can accept —
/// a bit per kind. Used to drop a rejection no conjunct can reach; it
/// over-approximates (a schema it cannot read accepts every kind), so a
/// rejection is never dropped that could apply.
#[derive(Clone, Copy, PartialEq, Eq)]
struct ProjectedKinds(u16);

impl ProjectedKinds {
    const NONE: Self = Self(0);
    const STRING: Self = Self(1);
    const NUMBER: Self = Self(1 << 1);
    const BOOLEAN: Self = Self(1 << 2);
    const IRI: Self = Self(1 << 3);
    const BLANK: Self = Self(1 << 4);
    const TYPED: Self = Self(1 << 5);
    const LANGUAGE: Self = Self(1 << 6);
    const TRIPLE: Self = Self(1 << 7);
    /// A non-empty list's `{"@list": [...]}` object.
    const LIST: Self = Self(1 << 8);
    /// `rdf:nil`'s `{"@list": []}` object.
    const NIL: Self = Self(1 << 9);
    /// A node reference.
    const NODE: Self = Self(Self::IRI.0 | Self::BLANK.0);
    const ALL: Self = Self(0x3ff);

    const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    const fn intersect(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }

    const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// The kind of one projected value.
    fn of_value(value: &Value) -> Self {
        match value {
            Value::String(_) => Self::STRING,
            Value::Number(_) => Self::NUMBER,
            Value::Bool(_) => Self::BOOLEAN,
            Value::Object(object) if object.contains_key("@list") => Self::LIST.union(Self::NIL),
            Value::Object(object) => match object.get("@id") {
                Some(Value::String(id)) if id.starts_with("_:") => Self::BLANK,
                Some(Value::String(_)) => Self::IRI,
                Some(_) => Self::TRIPLE,
                None if object.contains_key("@language") => Self::LANGUAGE,
                None => Self::TYPED,
            },
            Value::Null | Value::Array(_) => Self::ALL,
        }
    }

    /// The projected-value kinds `schema` can accept.
    fn of(schema: &Value) -> Self {
        let Some(object) = schema.as_object() else {
            return if schema == &Value::Bool(false) {
                Self::NONE
            } else {
                Self::ALL
            };
        };
        if object.contains_key("$ref") {
            return Self::ALL;
        }
        if let Some(branches) = object.get("anyOf").and_then(Value::as_array) {
            return branches
                .iter()
                .fold(Self::NONE, |kinds, branch| kinds.union(Self::of(branch)));
        }
        if let (1, Some(constant)) = (object.len(), object.get("const")) {
            return Self::of_value(constant);
        }
        let required = |key: &str| {
            object
                .get("required")
                .and_then(Value::as_array)
                .is_some_and(|names| names.iter().any(|name| name == key))
        };
        match object.get("type").and_then(Value::as_str) {
            Some("string") => Self::STRING,
            Some("integer" | "number") => Self::NUMBER,
            Some("boolean") => Self::BOOLEAN,
            Some("object") if required("@list") => {
                let members = &schema["properties"]["@list"];
                if members["maxItems"] == json!(0) {
                    Self::NIL
                } else if members["minItems"].as_u64().is_some_and(|n| n >= 1) {
                    Self::LIST
                } else {
                    Self::LIST.union(Self::NIL)
                }
            }
            Some("object") if required("@id") => match schema["properties"]["@id"]["type"].as_str()
            {
                Some("object") => Self::TRIPLE,
                Some("string") => match schema["properties"]["@id"]["pattern"].as_str() {
                    Some("^_:") => Self::BLANK,
                    Some(IRI_ID_PATTERN) => Self::IRI,
                    _ => Self::NODE,
                },
                _ => Self::NODE.union(Self::TRIPLE),
            },
            Some("object") if required("@language") => Self::LANGUAGE,
            Some("object") if required("@type") => Self::TYPED,
            Some("object") if required("@value") => Self::TYPED.union(Self::LANGUAGE),
            Some("object") => Self::NODE
                .union(Self::TRIPLE)
                .union(Self::TYPED)
                .union(Self::LANGUAGE)
                .union(Self::LIST)
                .union(Self::NIL),
            _ => Self::ALL,
        }
    }
}

/// The projected values `sh:singleLine true` rejects; the value schema carries
/// them under `not`.
///
/// SHACL 1.2 Core §7.4.4 judges only literal value nodes, by their lexical form.
/// In the projection (see [`crate::instance`]) a literal is either a bare JSON
/// string, whose lexical form is the string itself, or an object carrying its
/// lexical form in `@value`; a bare integer or boolean is the canonical lexical
/// form of an `xsd:integer` or `xsd:boolean`, which never contains a line
/// break; a node reference `{"@id": …}`, a list and a triple term's embedded
/// node `{"@id": {…}}` are not literals and are never judged. So a value
/// violates the constraint exactly when it is a string, or an object whose
/// `@value` is a string, that contains a line break — the two alternatives
/// here.
fn line_break_rejections() -> [Value; 2] {
    [
        json!({ "type": "string", "pattern": LINE_BREAK_PATTERN }),
        literal_value_rejection(json!({ "pattern": LINE_BREAK_PATTERN })),
    ]
}

/// The projected literal object — typed or language-tagged — whose `@value`,
/// its lexical form, is a string matching `lexical`: the object form of a value
/// a lexical-form constraint rejects.
fn literal_value_rejection(lexical: Value) -> Value {
    let mut at_value = Map::new();
    at_value.insert("type".to_owned(), json!("string"));
    if let Ok(lexical) = crate::json_model::into_object(lexical) {
        at_value.extend(lexical);
    }
    json!({
        "type": "object",
        "properties": { "@value": crate::json_model::object(at_value) },
        "required": ["@value"]
    })
}

/// The projected IRI — a node reference whose `@id` is the full IRI, never a
/// blank-node label — whose `@id` matches `id`: the IRI form of a value a
/// lexical-form constraint rejects (SHACL Core judges `str()` of an IRI, the
/// IRI itself).
fn iri_id_rejection(id: Value) -> Value {
    let mut at_id = Map::new();
    at_id.insert("type".to_owned(), json!("string"));
    at_id.insert("pattern".to_owned(), json!(IRI_ID_PATTERN));
    if let Ok(id) = crate::json_model::into_object(id) {
        at_id.extend(id);
    }
    json!({
        "type": "object",
        "properties": { "@id": crate::json_model::object(at_id) },
        "required": ["@id"]
    })
}

/// A JSON integer for a bound on the projected bare integers, clamped to the
/// range they occupy (`i64::MIN ..= u64::MAX`), where the clamp decides
/// nothing.
fn json_integer(value: i128) -> Value {
    let clamped = value.clamp(i128::from(i64::MIN), i128::from(u64::MAX));
    i64::try_from(clamped).map_or_else(
        |_| Value::from(u64::try_from(clamped).expect("clamped into u64")),
        Value::from,
    )
}

/// The lexical-form constraints of one property (`sh:pattern`,
/// `sh:minLength`, `sh:maxLength`), beyond the bare strings and literal objects
/// whose lexical forms the value schema judges with its own keywords.
struct LexicalConstraints<'a> {
    /// The translated ECMA-262 patterns.
    patterns: &'a [String],
    /// Each pattern's XSD/XPath source and flags.
    sources: &'a [(&'a str, &'a str)],
    min_length: Option<u64>,
    max_length: Option<u64>,
}

impl LexicalConstraints<'_> {
    fn violated_by_admitted(
        &self,
        lexical: &str,
        shape: &str,
        key: &str,
        ctx: &mut Ctx<'_>,
    ) -> bool {
        if ctx.tool.is_none() {
            return self.violated_by(lexical);
        }
        if !tool_arguments::step(ctx) {
            return false;
        }
        let length = lexical.chars().count() as u64;
        if self.min_length.is_some_and(|n| length < n)
            || self.max_length.is_some_and(|n| length > n)
        {
            return true;
        }
        for &(regex, flags) in self.sources {
            if !tool_arguments::pattern_input(ctx, regex, flags) {
                return false;
            }
            match purrdf_core::xsd_regex::compile(regex, flags) {
                Ok(compiled) if !compiled.is_match(lexical) => return true,
                Ok(_) => {}
                Err(cause) => {
                    tool_arguments::pattern_resource_refusal(
                        ctx,
                        shape,
                        key,
                        &purrdf_core::xsd_regex::Ecma262Error::Source(cause),
                    );
                    return false;
                }
            }
        }
        false
    }

    /// Whether the constant lexical form `lexical` violates a constraint, as
    /// validation decides it.
    fn violated_by(&self, lexical: &str) -> bool {
        let length = lexical.chars().count() as u64;
        self.min_length.is_some_and(|n| length < n)
            || self.max_length.is_some_and(|n| length > n)
            || self.sources.iter().any(|(regex, flags)| {
                purrdf_core::xsd_regex::compile(regex, flags)
                    .is_ok_and(|compiled| !compiled.is_match(lexical))
            })
    }

    /// Reject the IRIs, `rdf:nil` and the two boolean scalars whose lexical
    /// forms violate a constraint.
    ///
    /// An IRI's `@id` is the IRI itself, so each constraint judges it as it
    /// judges a string; `rdf:nil`'s IRI and the lexical forms `true` and
    /// `false` of the boolean scalars are constants, judged here.
    fn reject_violations(&self, rejected: &mut Vec<Value>) {
        for pattern in self.patterns {
            rejected.push(iri_id_rejection(json!({ "not": { "pattern": pattern } })));
        }
        if let Some(n) = self.min_length
            && n > 0
        {
            rejected.push(iri_id_rejection(json!({ "maxLength": n - 1 })));
        }
        if let Some(next) = self.max_length.and_then(|n| n.checked_add(1)) {
            rejected.push(iri_id_rejection(json!({ "minLength": next })));
        }
        if self.violated_by(RDF_NIL) {
            rejected.push(nil_list_schema());
        }
        for (scalar, lexical) in [(true, "true"), (false, "false")] {
            if self.violated_by(lexical) {
                rejected.push(json!({ "const": scalar }));
            }
        }
    }

    /// A finite admitted numeric domain has known canonical lexical forms.
    fn judge_plain_numbers(
        &self,
        constraints: &[&Constraint],
        shape: ShapeName<'_>,
        key: &str,
        rejected: &mut Vec<Value>,
        comments: &mut Vec<String>,
        ctx: &mut Ctx<'_>,
    ) {
        if !tool_arguments::numeric::requires_logical_proof(ctx) || self.sources.is_empty() {
            return;
        }
        let mut finite = finite_members(ctx, constraints, |term| {
            matches!(term,
            Term::Literal(literal) if tool_arguments::numeric::kind(literal.datatype_str()).is_some())
        });
        if finite.is_none()
            && constraints
                .iter()
                .any(|constraint| matches!(constraint, Constraint::MaxCount(1)))
        {
            let mut constants = Vec::new();
            for constraint in constraints {
                if !tool_arguments::step(ctx) {
                    return;
                }
                if let Constraint::HasValue(term) = constraint {
                    tool_arguments::push!(ctx; &mut constants, term);
                }
            }
            if !constants.is_empty() {
                finite = Some(constants);
            }
        }
        if let Some(members) = finite {
            for member in members {
                if let Term::Literal(literal) = member
                    && self.violated_by_admitted(literal.value(), shape.text, key, ctx)
                {
                    tool_arguments::push!(ctx; rejected,tool_arguments::emitted_json!(ctx; { "const": tool_arguments::enum_value(member, ctx) }));
                }
            }
        } else {
            ctx.record(
                "sh:pattern",
                shape.term,
                "a numeric lexical pattern requires original SHACL validation; JSON pattern \
                 applies only to strings",
                &[tool_arguments::Fact::Identifier("property", key)],
            );
            tool_arguments::push!(ctx; comments,tool_arguments::format!(ctx; "numeric lexical pattern on property {key} requires original SHACL validation"));
        }
    }

    /// Judge the bare integers — `xsd:integer` literals in canonical form,
    /// whose lexical form is the decimal numeral of the JSON number.
    ///
    /// A length bound is an interval of magnitudes, stated by `minimum` and
    /// `maximum`. A pattern is judged when an `sh:in` list makes the admissible
    /// integers finite, each one then judged as a constant; otherwise it has no
    /// JSON Schema statement: `pattern` applies to strings only, and the
    /// integers whose numerals a pattern matches — those starting with `1`,
    /// say: 1, 10–19, 100–199, … — form no finite union of the intervals and
    /// residue classes `minimum`, `maximum` and `multipleOf` state, so the loss
    /// is recorded.
    #[allow(clippy::too_many_arguments)]
    fn judge_integers(
        &self,
        constraints: &[&Constraint],
        admits: Admits,
        shape_iri: ShapeName<'_>,
        key: &str,
        rejected: &mut Vec<Value>,
        comments: &mut Vec<String>,
        ctx: &mut Ctx<'_>,
    ) {
        if ctx.tool.is_some() && !admits.integer {
            return;
        }
        // `L(k) ≤ m`, the canonical numeral's length, is `1 - 10^(m-1) ≤ k ≤
        // 10^m - 1` (`0 ≤ k ≤ 9` for `m = 1`); past 20 characters it holds of
        // every 64-bit integer.
        let at_most = |m: u64| -> Option<Option<(i128, i128)>> {
            match m {
                0 => None,
                1 => Some(Some((0, 9))),
                21.. => Some(None),
                _ => {
                    let exponent = u32::try_from(m).expect("m ≤ 20");
                    Some(Some((
                        1 - 10_i128.pow(exponent - 1),
                        10_i128.pow(exponent) - 1,
                    )))
                }
            }
        };
        if let Some(n) = self.min_length
            && n > 0
        {
            match at_most(n - 1) {
                None => {}
                Some(None) => {
                    tool_arguments::push!(ctx; &mut *rejected,tool_arguments::emitted_json!(ctx;{ "type": "integer" }));
                }
                Some(Some((low, high))) => {
                    tool_arguments::push!(ctx; &mut *rejected,tool_arguments::emitted_json!(ctx;{
                        "type": "integer",
                        "minimum": json_integer(low),
                        "maximum": json_integer(high)
                    }));
                }
            }
        }
        if let Some(n) = self.max_length {
            match at_most(n) {
                None => {
                    tool_arguments::push!(ctx; &mut *rejected,tool_arguments::emitted_json!(ctx;{ "type": "integer" }));
                }
                Some(None) => {}
                Some(Some((low, high))) => {
                    tool_arguments::push!(ctx; &mut *rejected,tool_arguments::emitted_json!(ctx;{
                        "type": "integer",
                        "not": { "minimum": json_integer(low), "maximum": json_integer(high) }
                    }));
                }
            }
        }
        if self.sources.is_empty() || !admits.integer {
            return;
        }
        let namespace = ctx.ns;
        let plain = ctx.tool.is_some();
        match finite_members(ctx, constraints, |term| {
            matches!(term, Term::Literal(literal)
                if literal.datatype_str() == XSD_INTEGER
                    && if plain { tool_arguments::scalar_term(term) } else { crate::instance::project_value(term, namespace).is_number() })
        }) {
            Some(members) => {
                for member in members {
                    if let Term::Literal(literal) = member
                        && self.violated_by_admitted(literal.value(), shape_iri.text, key, ctx)
                    {
                        tool_arguments::push!(ctx; &mut *rejected,tool_arguments::emitted_json!(ctx;{ "const": tool_arguments::enum_value(member, ctx) }));
                    }
                }
            }
            None => {
                ctx.record(
                    "sh:pattern",
                    shape_iri.term,
                    "the pattern is not checked on an xsd:integer value in canonical form, which \
                     the projection carries as a JSON number: JSON Schema's pattern judges \
                     strings only, and the integers whose numerals a pattern matches (those \
                     starting with 1: 1, 10-19, 100-199, ...) are no finite union of the \
                     intervals and residue classes minimum, maximum and multipleOf state",
                    &[],
                );
                tool_arguments::push!(ctx; &mut *comments,tool_arguments::format!(ctx;
                    "a sh:pattern constraint on property {key} is not checked on canonical \
                     xsd:integer values (JSON numbers)"
                ));
            }
        }
    }
}

/// The terms `admitted` accepts that every `sh:in` list of `constraints`
/// contains, when there is an `sh:in` list (the admissible values are then
/// finite); `None` when there is none.
fn finite_members<'a>(
    ctx: &mut Ctx<'_>,
    constraints: &[&'a Constraint],
    admitted: impl Fn(&Term) -> bool,
) -> Option<Vec<&'a Term>> {
    let mut first = None;
    let mut rest = Vec::new();
    for constraint in constraints {
        if !tool_arguments::step(ctx) {
            return None;
        }
        if let Constraint::In(terms) = constraint {
            if first.is_none() {
                first = Some(terms);
            } else {
                tool_arguments::push!(ctx; &mut rest, terms);
            }
        }
    }
    let first = first?;
    let mut members = Vec::new();
    for term in first {
        if !tool_arguments::step(ctx) {
            return None;
        }
        if !admitted(term) {
            continue;
        }
        let mut retained = true;
        for list in &rest {
            let mut found = false;
            for candidate in *list {
                if !tool_arguments::step(ctx) {
                    return None;
                }
                if candidate == term {
                    found = true;
                    break;
                }
            }
            if !found {
                retained = false;
                break;
            }
        }
        if retained {
            tool_arguments::push!(ctx; &mut members, term);
        }
    }
    members.dedup();
    Some(members)
}

/// Which literals the other constraints of a property leave admissible, where
/// a constraint's judgment of them needs more than their value schema states.
#[derive(Clone, Copy)]
struct Admits {
    /// An `xsd:integer` literal, projected in canonical form as a bare JSON
    /// integer.
    integer: bool,
    /// An `xsd:double` or `xsd:float` literal, projected as a typed-literal
    /// object.
    ieee: bool,
}

impl Admits {
    /// The literal kinds every constraint of `constraints` admits.
    fn of(constraints: &[&Constraint]) -> Self {
        let mut admits = Self {
            integer: true,
            ieee: true,
        };
        let ieee = |dt: &str| dt == XSD_DOUBLE || dt == XSD_FLOAT;
        for constraint in constraints {
            match constraint {
                Constraint::Datatype(datatypes) => {
                    admits.integer &= datatypes.iter().any(|dt| dt.as_str() == XSD_INTEGER);
                    admits.ieee &= datatypes.iter().any(|dt| ieee(dt.as_str()));
                }
                Constraint::LanguageIn(_) | Constraint::Class(_) => {
                    admits.integer = false;
                    admits.ieee = false;
                }
                Constraint::NodeKind(kinds) => {
                    let literal = kinds.iter().any(|kind| {
                        matches!(
                            kind,
                            NodeKindValue::Literal
                                | NodeKindValue::IriOrLiteral
                                | NodeKindValue::BlankNodeOrLiteral
                        )
                    });
                    admits.integer &= literal;
                    admits.ieee &= literal;
                }
                Constraint::In(terms) => {
                    admits.integer &= terms.iter().any(
                        |term| matches!(term, Term::Literal(l) if l.datatype_str() == XSD_INTEGER),
                    );
                    admits.ieee &= terms
                        .iter()
                        .any(|term| matches!(term, Term::Literal(l) if ieee(l.datatype_str())));
                }
                _ => {}
            }
        }
        admits
    }
}

/// A numeric range bound, as SPARQL compares a value with it.
enum RangeBound {
    /// A number (see [`numeric_order`]).
    Number(BoundNumberValue),
    /// An `xsd:dateTime`, `xsd:date` or `xsd:time` bound (see
    /// [`temporal_order`]).
    Temporal(temporal_order::Bound),
    /// Anything else: no value compares with it, so every value violates.
    Incomparable,
}

/// An owned [`BoundNumber`].
enum BoundNumberValue {
    Exact(Decimal),
    Double(f64),
    Float(f32),
}

impl BoundNumberValue {
    const fn as_bound(&self) -> BoundNumber<'_> {
        match self {
            Self::Exact(decimal) => BoundNumber::Exact(decimal),
            Self::Double(value) => BoundNumber::Double(*value),
            Self::Float(value) => BoundNumber::Float(*value),
        }
    }
}

/// Classify a range bound as validation does: an integer-family or decimal
/// literal by its exact value, a double or float by its IEEE value, a temporal
/// literal apart, and everything else — an ill-typed numeric literal included —
/// incomparable.
fn range_bound(term: &Term) -> RangeBound {
    let Term::Literal(literal) = term else {
        return RangeBound::Incomparable;
    };
    let lexical = purrdf_iri::terminals::trim_ws(literal.value());
    let Some(local) = literal.datatype_str().strip_prefix(XSD_NS) else {
        return RangeBound::Incomparable;
    };
    let number = match local {
        "decimal" => Decimal::parse(lexical, false).map(BoundNumberValue::Exact),
        "double" => purrdf_xsd::parse_double_xsd10(lexical)
            .ok()
            .map(BoundNumberValue::Double),
        "float" => purrdf_xsd::parse_float_xsd10(lexical)
            .ok()
            .map(BoundNumberValue::Float),
        "dateTime" | "date" | "time" => {
            let kind = temporal_order::Kind::from_local(local).expect("a temporal local name");
            return temporal_order::Bound::parse(kind, lexical)
                .map_or(RangeBound::Incomparable, RangeBound::Temporal);
        }
        _ => INTEGER_DATATYPES
            .iter()
            .find(|(name, _, _)| *name == local)
            .and_then(|(_, low, high)| {
                let value = Decimal::parse(lexical, true)?;
                let within = low
                    .is_none_or(|low| value >= Decimal::parse(low, true).expect("static bound"))
                    && high.is_none_or(|high| {
                        value <= Decimal::parse(high, true).expect("static bound")
                    });
                within.then_some(BoundNumberValue::Exact(value))
            }),
    };
    number.map_or(RangeBound::Incomparable, RangeBound::Number)
}

/// The patterns an integer-family or decimal datatype's lexical form must
/// match to be well-typed — the value space's bounds, as order patterns.
fn datatype_lexical_patterns(local: &str) -> Vec<String> {
    if local == "decimal" {
        return vec![order_pattern(&Threshold::All, false)];
    }
    let Some((_, low, high)) = INTEGER_DATATYPES.iter().find(|(name, _, _)| *name == local) else {
        return Vec::new();
    };
    let mut patterns = Vec::new();
    if let Some(low) = low {
        patterns.push(order_pattern(
            &Threshold::Cmp(
                numeric_order::Rel::Ge,
                Decimal::parse(low, true).expect("static bound"),
            ),
            true,
        ));
    }
    if let Some(high) = high {
        patterns.push(order_pattern(
            &Threshold::Cmp(
                numeric_order::Rel::Le,
                Decimal::parse(high, true).expect("static bound"),
            ),
            true,
        ));
    }
    if patterns.is_empty() {
        patterns.push(order_pattern(&Threshold::All, true));
    }
    patterns
}

/// A string schema requiring every pattern of `patterns`. Each conjunct
/// restates `"type": "string"`, which its string context already implies, so
/// a target that reads a conjunct on its own (a LinkML slot expression) gives
/// it its string carrier rather than a fallback.
fn patterns_schema(mut patterns: Vec<String>) -> Value {
    if patterns.len() == 1 {
        json!({ "type": "string", "pattern": patterns.remove(0) })
    } else {
        json!({
            "type": "string",
            "allOf": patterns
                .into_iter()
                .map(|pattern| json!({ "type": "string", "pattern": pattern }))
                .collect::<Vec<_>>()
        })
    }
}

/// Every numeric datatype's local name: the integer family, `decimal`, `double`
/// and `float`.
fn numeric_datatypes() -> impl Iterator<Item = &'static str> {
    INTEGER_DATATYPES
        .iter()
        .map(|(name, _, _)| *name)
        .chain(["decimal", "double", "float"])
}

/// Project the numeric range bounds of one property.
///
/// A bare integer compares with `minimum`/`maximum` over the integers the
/// bound admits ([`Threshold::integer_range`]); a typed-literal object of an
/// integer-family or decimal datatype compares by an order pattern on its
/// lexical form, which also holds it to the datatype's lexical and value space
/// (an ill-typed literal compares with nothing). A value that is not a number
/// — a string, a boolean, a node, a list, a language-tagged or non-numeric
/// typed literal — compares with no bound and is rejected.
///
/// An `xsd:double` or `xsd:float` typed literal is not judged: its lexical form
/// carries an exponent, and the forms whose value lies on one side of a bound
/// are no regular language — among `0.0…01E<n>` the value is at least 1
/// exactly when `n` exceeds the count of zeros, a comparison between a run's
/// length and a decimal numeral no finite automaton makes, and ECMA-262
/// backreferences, which repeat a captured substring, cannot make it either. So
/// no pattern states the bound; the loss is recorded (unless `sh:in` makes the
/// admissible doubles finite, when each is judged as a constant). A temporal
/// bound is judged exactly ([`temporal_bound_rejections`]); a bound that is
/// neither numeric nor temporal, or an ill-typed one, compares with nothing, so
/// every value violates it.
#[allow(clippy::too_many_arguments)]
fn compile_bounds(
    bounds: &[(Facet, &Term)],
    constraints: &[&Constraint],
    admits: Admits,
    shape_iri: ShapeName<'_>,
    key: &str,
    value: &mut Map<String, Value>,
    rejected: &mut Vec<Value>,
    comments: &mut Vec<String>,
    ctx: &mut Ctx<'_>,
) {
    if ctx.tool.is_some() {
        tool_arguments::numeric::compile_bounds(bounds, value, ctx, (shape_iri.text, key));
        return;
    }
    let mut numeric = false;
    let mut typed: Vec<Value> = Vec::new();
    let mut numbers: Vec<(Facet, BoundNumberValue)> = Vec::new();
    for &(facet, term) in bounds {
        match range_bound(term) {
            RangeBound::Temporal(bound) => {
                for rejection in temporal_bound_rejections(facet, &bound, ctx.ns) {
                    let rejection = with_bound_comment(rejection, facet, term);
                    if !rejected.contains(&rejection) {
                        rejected.push(rejection);
                    }
                }
            }
            RangeBound::Incomparable => {
                numeric = true;
                rejected.push(json!({}));
            }
            RangeBound::Number(number) => {
                numeric = true;
                let threshold = Threshold::for_bound(facet, number.as_bound());
                typed.extend(
                    typed_bound_rejections(&threshold, ctx.ns)
                        .into_iter()
                        .map(|rejection| with_bound_comment(rejection, facet, term)),
                );
                numbers.push((facet, number));
            }
        }
    }
    if !numeric {
        return;
    }
    match bare_integer_bounds(bounds) {
        BareIntegerBounds::None => rejected.push(json!({ "type": "integer" })),
        BareIntegerBounds::Range(low, high) => {
            if let Some(low) = low {
                value.insert("minimum".to_owned(), json_integer(low));
            }
            if let Some(high) = high {
                value.insert("maximum".to_owned(), json_integer(high));
            }
        }
    }
    rejected.extend(typed);
    rejected.extend(non_numeric_rejections(ctx.ns));
    if numbers.is_empty() || !admits.ieee {
        return;
    }
    let is_ieee = |term: &Term| matches!(term, Term::Literal(l) if l.datatype_str() == XSD_DOUBLE || l.datatype_str() == XSD_FLOAT);
    if let Some(members) = finite_members(ctx, constraints, is_ieee) {
        for member in members {
            if !ieee_member_satisfies(member, &numbers) {
                rejected.push(json!({ "const": term_enum_value(member, ctx.ns) }));
            }
        }
        return;
    }
    for (facet, _) in &numbers {
        let term_name = facet_term(*facet);
        ctx.record(
            term_name,
            shape_iri.term,
            "an xsd:double or xsd:float value is carried as its lexical form, and the forms on \
             one side of a bound are no regular language (among 0.0...01E<n> the value is at \
             least 1 exactly when n exceeds the count of zeros), so no pattern states the bound",
            &[],
        );
        comments.push(format!(
            "a {term_name} constraint on property {key} is not checked on xsd:double or \
             xsd:float values"
        ));
    }
    comments.dedup();
}

/// The values one temporal bound rejects: every value that is not a typed
/// literal of the bound's datatype (another datatype's, a string, a number, a
/// node, a list — none compares with it), and each of that datatype whose
/// lexical form is ill-typed or on the wrong side of the bound, as the order
/// pattern states it (see [`temporal_order`]).
fn temporal_bound_rejections(
    facet: Facet,
    bound: &temporal_order::Bound,
    ns: &Namespaces,
) -> Vec<Value> {
    let datatype = ns.compact_iri(&format!("{XSD_NS}{}", bound.kind().local()));
    let mut patterns = temporal_order::lexical_patterns(bound.kind());
    patterns.push(temporal_order::order_pattern(facet, bound));
    vec![
        json!({
            "not": {
                "type": "object",
                "properties": {
                    "@type": { "const": datatype },
                    "@value": { "type": "string" }
                },
                "required": ["@value", "@type"]
            }
        }),
        json!({
            "type": "object",
            "properties": {
                "@type": { "const": datatype },
                "@value": { "type": "string", "not": patterns_schema(patterns) }
            },
            "required": ["@value", "@type"]
        }),
    ]
}

/// The bare integers a property's numeric range bounds admit, as `minimum` and
/// `maximum` state them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum BareIntegerBounds {
    /// No integer satisfies every bound: a bare integer is rejected outright.
    None,
    /// The least and greatest integer every bound admits (`None` for unbounded).
    Range(Option<i128>, Option<i128>),
}

/// The bare integers `bounds` admit — the one computation both the compiler's
/// `minimum`/`maximum` and the reverse reader's check of them run. A temporal or
/// incomparable bound compares with no bare integer and constrains nothing here.
fn bare_integer_bounds(bounds: &[(Facet, &Term)]) -> BareIntegerBounds {
    let mut low: Option<i128> = None;
    let mut high: Option<i128> = None;
    for &(facet, term) in bounds {
        let RangeBound::Number(number) = range_bound(term) else {
            continue;
        };
        match Threshold::for_bound(facet, number.as_bound()).integer_range() {
            None => return BareIntegerBounds::None,
            Some((least, greatest)) => {
                if let Some(least) = least {
                    low = Some(low.map_or(least, |n| n.max(least)));
                }
                if let Some(greatest) = greatest {
                    high = Some(high.map_or(greatest, |n| n.min(greatest)));
                }
            }
        }
    }
    if low.zip(high).is_some_and(|(low, high)| low > high) {
        BareIntegerBounds::None
    } else {
        BareIntegerBounds::Range(low, high)
    }
}

/// The facet a range-bound constraint states, with its bound; `None` for any other
/// constraint.
fn range_facet(constraint: &Constraint) -> Option<(Facet, &Term)> {
    match constraint {
        Constraint::MinInclusive(term) => Some((Facet::MinInclusive, term)),
        Constraint::MinExclusive(term) => Some((Facet::MinExclusive, term)),
        Constraint::MaxInclusive(term) => Some((Facet::MaxInclusive, term)),
        Constraint::MaxExclusive(term) => Some((Facet::MaxExclusive, term)),
        _ => None,
    }
}

/// The SHACL term naming `facet`.
const fn facet_term(facet: Facet) -> &'static str {
    match facet {
        Facet::MinInclusive => "sh:minInclusive",
        Facet::MinExclusive => "sh:minExclusive",
        Facet::MaxInclusive => "sh:maxInclusive",
        Facet::MaxExclusive => "sh:maxExclusive",
    }
}

/// `rejection`, carrying the bound it states as its `$comment`: the facet's SHACL
/// term, one space, and the bound as an N-Triples term — `sh:minInclusive
/// "2020-01-01"^^<http://www.w3.org/2001/XMLSchema#date>`.
///
/// An order pattern is the bound's regular language, not its value, and several
/// bounds state one language (`< 150` and `≤ 149` admit the same integers). The
/// comment names which one this rejection was written from, so the reverse reader
/// recovers the bound itself; it believes the comment only when the rejections the
/// comment's bound projects to are exactly the ones it reads
/// ([`range_bound_rejections`]).
fn with_bound_comment(mut rejection: Value, facet: Facet, term: &Term) -> Value {
    if let Value::Object(object) = &mut rejection {
        crate::json_model::insert_sorted(
            object,
            "$comment".to_owned(),
            json!(format!("{} {term}", facet_term(facet))),
        );
    }
    rejection
}

/// The rejections a range-bound constraint projects to, each carrying its bound's
/// `$comment` — for an integer-family, decimal, double or float bound the typed
/// literals it rejects, for a temporal bound the values that are not of its
/// datatype and those on the wrong side of it — before the value schema's
/// datatypes narrow them. `None` for another constraint, or a bound nothing compares
/// with.
pub(crate) fn range_bound_rejections(
    constraint: &Constraint,
    ns: &Namespaces,
) -> Option<Vec<Value>> {
    let (facet, term) = range_facet(constraint)?;
    let rejections = match range_bound(term) {
        RangeBound::Number(number) => {
            typed_bound_rejections(&Threshold::for_bound(facet, number.as_bound()), ns)
        }
        RangeBound::Temporal(bound) => temporal_bound_rejections(facet, &bound, ns),
        RangeBound::Incomparable => return None,
    };
    Some(
        rejections
            .into_iter()
            .map(|rejection| with_bound_comment(rejection, facet, term))
            .collect(),
    )
}

/// Read a rejection's bound `$comment` ([`with_bound_comment`]) back as the
/// range-bound constraint it names; `None` when it names none.
pub(crate) fn range_bound_comment(comment: &str) -> Option<Constraint> {
    let (facet, term) = comment.split_once(' ')?;
    let term = crate::free_expression::parse_term(term).ok()?;
    if !matches!(term, Term::Literal(_)) {
        return None;
    }
    Some(match facet {
        "sh:minInclusive" => Constraint::MinInclusive(term),
        "sh:minExclusive" => Constraint::MinExclusive(term),
        "sh:maxInclusive" => Constraint::MaxInclusive(term),
        "sh:maxExclusive" => Constraint::MaxExclusive(term),
        _ => return None,
    })
}

/// Whether `constraint` is a range bound over a number (an integer-family,
/// decimal, double or float literal) — one `minimum` and `maximum` speak for.
pub(crate) fn is_numeric_range_bound(constraint: &Constraint) -> bool {
    range_facet(constraint)
        .is_some_and(|(_, term)| matches!(range_bound(term), RangeBound::Number(_)))
}

/// The bare integers the range bounds among `constraints` admit (see
/// [`BareIntegerBounds`]) — the reverse reader's check that the `minimum` and
/// `maximum` it read are the ones its recovered bounds state.
pub(crate) fn constraint_bare_integer_bounds(constraints: &[&Constraint]) -> BareIntegerBounds {
    let bounds: Vec<(Facet, &Term)> = constraints
        .iter()
        .filter_map(|constraint| range_facet(constraint))
        .collect();
    bare_integer_bounds(&bounds)
}

/// The typed literals of an integer-family or decimal datatype one bound
/// rejects: those whose lexical form is not a well-typed numeral in
/// `threshold`.
///
/// An integer-family literal compares by the integers the bound admits, so its
/// pattern is written from that range: two bounds admitting the same integers
/// (`< 150`, `≤ 149`) state one schema.
fn typed_bound_rejections(threshold: &Threshold, ns: &Namespaces) -> Vec<Value> {
    let integers = integer_order_patterns(threshold);
    numeric_datatypes()
        .filter(|local| !matches!(*local, "double" | "float"))
        .map(|local| {
            let mut patterns = if local == "decimal" {
                vec![order_pattern(threshold, false)]
            } else {
                integers.clone()
            };
            patterns.extend(datatype_lexical_patterns(local));
            patterns.sort();
            patterns.dedup();
            json!({
                "type": "object",
                "properties": {
                    "@type": { "const": ns.compact_iri(&format!("{XSD_NS}{local}")) },
                    "@value": { "type": "string", "not": patterns_schema(patterns) }
                },
                "required": ["@value", "@type"]
            })
        })
        .collect()
}

/// The typed-literal rejections the numeric range bounds among `constraints`
/// project to — the reverse reader's check that a rejection it reads is the
/// one its bounds state.
pub(crate) fn expected_typed_bound_rejections(
    constraints: &[Constraint],
    ns: &Namespaces,
) -> Vec<Value> {
    let mut out = Vec::new();
    for constraint in constraints {
        let Some((facet, term)) = range_facet(constraint) else {
            continue;
        };
        if let RangeBound::Number(number) = range_bound(term) {
            out.extend(typed_bound_rejections(
                &Threshold::for_bound(facet, number.as_bound()),
                ns,
            ));
        }
    }
    out
}

/// Whether a rejection can reach a typed literal whose `@type` is one of
/// `types` — always, unless it names its `@type` by `const` or excludes
/// `types` by `not`/`enum`.
pub(crate) fn typed_rejection_reaches(rejection: &Value, types: &BTreeSet<String>) -> bool {
    let at_type = &rejection["properties"]["@type"];
    if let Some(only) = at_type["const"].as_str() {
        return types.contains(only);
    }
    if let Some(excluded) = at_type["not"]["enum"].as_array() {
        return types
            .iter()
            .any(|dt| !excluded.iter().any(|value| value.as_str() == Some(dt)));
    }
    true
}

/// The order patterns of the integer numerals in `threshold`'s integer range.
fn integer_order_patterns(threshold: &Threshold) -> Vec<String> {
    let Some((low, high)) = threshold.integer_range() else {
        return vec![numeric_order::NOTHING.to_owned()];
    };
    let bound = |rel, value: i128| {
        order_pattern(
            &Threshold::Cmp(
                rel,
                Decimal::parse(&value.to_string(), true).expect("an integer numeral"),
            ),
            true,
        )
    };
    let mut patterns: Vec<String> = low
        .map(|low| bound(numeric_order::Rel::Ge, low))
        .into_iter()
        .chain(high.map(|high| bound(numeric_order::Rel::Le, high)))
        .collect();
    if patterns.is_empty() {
        patterns.push(order_pattern(&Threshold::All, true));
    }
    patterns
}

/// Whether the double or float literal `member` satisfies every bound, as
/// SPARQL compares them: both sides promoted to `xsd:double`.
fn ieee_member_satisfies(member: &Term, bounds: &[(Facet, BoundNumberValue)]) -> bool {
    let Term::Literal(literal) = member else {
        return false;
    };
    let lexical = purrdf_iri::terminals::trim_ws(literal.value());
    let value = if literal.datatype_str() == XSD_FLOAT {
        purrdf_xsd::parse_float_xsd10(lexical).ok().map(f64::from)
    } else {
        purrdf_xsd::parse_double_xsd10(lexical).ok()
    };
    let Some(value) = value else {
        return false;
    };
    bounds.iter().all(|(facet, bound)| {
        let bound = match bound {
            BoundNumberValue::Exact(decimal) => decimal.to_f64(),
            BoundNumberValue::Double(bound) => *bound,
            BoundNumberValue::Float(bound) => f64::from(*bound),
        };
        match facet {
            Facet::MinInclusive => value >= bound,
            Facet::MinExclusive => value > bound,
            Facet::MaxInclusive => value <= bound,
            Facet::MaxExclusive => value < bound,
        }
    })
}

/// The projected values no numeric bound compares with: a string, a bare
/// boolean, a node reference, a list, a triple term, a language-tagged literal
/// and a typed literal of a non-numeric datatype (SHACL Core: "values that
/// cannot be compared" violate).
fn non_numeric_rejections(ns: &Namespaces) -> Vec<Value> {
    let numeric: Vec<Value> = numeric_datatypes()
        .map(|local| json!(ns.compact_iri(&format!("{XSD_NS}{local}"))))
        .collect();
    vec![
        json!({ "type": "string" }),
        json!({ "type": "boolean" }),
        node_ref_schema(),
        any_list_schema(),
        triple_ref_schema(),
        json!({
            "type": "object",
            "properties": {
                "@value": { "type": "string" },
                "@language": { "type": "string" }
            },
            "required": ["@value", "@language"]
        }),
        json!({
            "type": "object",
            "properties": { "@value": {}, "@type": { "not": { "enum": numeric } } },
            "required": ["@value", "@type"]
        }),
    ]
}

// ── SHACL lists ──────────────────────────────────────────────────────────────

/// The SHACL 1.2 list components (§4.9) of one shape: `sh:minListLength`,
/// `sh:maxListLength`, `sh:uniqueMembers` and `sh:memberShape`.
///
/// Each requires every value node to be a SHACL list — "if v is not a SHACL
/// list there is a validation result", `sh:uniqueMembers false` included — and
/// then judges its members. The projection (see [`crate::instance`]) carries a
/// list JSON-LD 1.1 converts as `{"@list": [<members>]}`, so the members are a
/// JSON array: `minItems`, `maxItems`, `uniqueItems` and `items` judge them.
#[derive(Default)]
struct ListComponents<'s> {
    /// Whether any list component is present.
    present: bool,
    min: Option<u64>,
    max: Option<u64>,
    unique: bool,
    member_shapes: Vec<&'s Shape>,
    /// The loss codes of the components present, in a fixed order.
    terms: BTreeSet<&'static str>,
}

impl<'s> ListComponents<'s> {
    fn add(&mut self, constraint: &'s Constraint) {
        self.present = true;
        self.terms.insert(constraint_term(constraint));
        match constraint {
            Constraint::MinListLength(n) => self.min = Some(self.min.map_or(*n, |m| m.max(*n))),
            Constraint::MaxListLength(n) => self.max = Some(self.max.map_or(*n, |m| m.min(*n))),
            Constraint::UniqueMembers(unique) => self.unique |= *unique,
            Constraint::MemberShape(shape) => self.member_shapes.push(shape),
            _ => {}
        }
    }

    /// The schema every member must meet: the conjunction of the member
    /// shapes' value schemas, `None` without a member shape.
    fn member_schema(
        &self,
        shape_iri: ShapeName<'_>,
        key: &str,
        ctx: &mut Ctx<'_>,
    ) -> Option<Value> {
        let mut schemas: Vec<Value> = self
            .member_shapes
            .iter()
            .map(|shape| compile_member_schema(shape, shape_iri, key, ctx))
            .collect();
        tool_arguments::sort_values(ctx, &mut schemas);
        schemas.dedup();
        match schemas.len() {
            0 => None,
            1 => schemas.pop(),
            _ => Some(json!({ "allOf": schemas })),
        }
    }

    /// The array schema of a list's members, with the length bounds offset by
    /// `skipped` members judged elsewhere (the focus node's own `rdf:first`).
    ///
    /// `uniqueItems` compares items as JSON values, and the projection is
    /// injective on members: equal terms project equally, distinct terms
    /// distinctly — a member that is itself a list carries its head cell's
    /// label as `@index` (see [`crate::instance`]), so two distinct member
    /// lists with equal members differ.
    fn members_array(&self, member: Option<&Value>, skipped: u64) -> Value {
        let mut array = Map::new();
        array.insert("type".to_owned(), json!("array"));
        if let Some(n) = self.min.map(|n| n.saturating_sub(skipped))
            && n > 0
        {
            array.insert("minItems".to_owned(), json!(n));
        }
        if let Some(n) = self.max {
            array.insert("maxItems".to_owned(), json!(n.saturating_sub(skipped)));
        }
        if self.unique {
            array.insert("uniqueItems".to_owned(), json!(true));
        }
        if let Some(member) = member {
            array.insert("items".to_owned(), member.clone());
        }
        crate::json_model::object(array)
    }

    /// The value schema of a list value node: its `@list` object.
    fn value_schema(&self, shape_iri: ShapeName<'_>, key: &str, ctx: &mut Ctx<'_>) -> Value {
        let member = self.member_schema(shape_iri, key, ctx);
        let array = self.members_array(member.as_ref(), 0);
        list_value_schema(array)
    }

    /// Record that a list kept as linked `@graph` nodes is not judged.
    ///
    /// JSON-LD 1.1 §8.4.2 converts only well-formed lists (see
    /// [`crate::instance::ListIndex`]); a SHACL list with a cell that has
    /// another property, is referenced twice or is an IRI stays a node
    /// reference whose members hang off other `@graph` nodes. A JSON Schema
    /// keyword judges the instance location it applies to and those beneath it —
    /// `$ref` resolves schemas, never instance values — so no keyword reaches
    /// another node's `rdf:first`/`rdf:rest`, and none can count, compare or
    /// judge those members, or tell a list from a node that is none.
    fn record_node_form_losses(
        &self,
        shape_iri: ShapeName<'_>,
        subject: &str,
        ctx: &mut Ctx<'_>,
        comments: &mut Vec<String>,
    ) {
        for term in &self.terms {
            ctx.record(
                term,
                shape_iri.term,
                "a list the projection keeps as linked @graph nodes (a cell with another \
                 property, referenced twice, or an IRI) is not checked: its members hang off \
                 other @graph nodes, and a JSON Schema keyword judges only the instance \
                 location it applies to and those beneath it",
                &[],
            );
            comments.push(format!(
                "a {term} constraint on {subject} is not checked on a list kept as linked \
                 @graph nodes"
            ));
        }
    }

    /// The conjunct of a node shape whose focus node is itself the list.
    ///
    /// A focus node is a `@graph` node, never a converted cell (a converted
    /// cell has no `rdf:type`, so no class target reaches it): it is
    /// `rdf:nil` — `@id` the `rdf:nil` IRI, with no `rdf:first` or `rdf:rest` —
    /// or a cell carrying one `rdf:first` (a member) and one `rdf:rest`, whose
    /// value is the rest of the list: a `@list` object holding the remaining
    /// members, or a node reference to a tail kept as linked nodes.
    ///
    /// `sh:uniqueMembers` compares the focus node's own `rdf:first` with the
    /// members of its `rdf:rest`, two instance locations no JSON Schema keyword
    /// relates, so only the tail's members are held distinct; the rest is a
    /// recorded loss.
    fn node_schema(
        &self,
        shape_iri: ShapeName<'_>,
        ctx: &mut Ctx<'_>,
        comments: &mut Vec<String>,
    ) -> Value {
        let subject = "the focus node";
        let first = ctx.ns.compact_iri(rdf::FIRST);
        let rest = ctx.ns.compact_iri(rdf::REST);
        let member = self.member_schema(shape_iri, subject, ctx);
        let mut alternatives: Vec<Value> = Vec::new();
        if self.min.unwrap_or(0) == 0 {
            // A `false` property schema holds exactly when the key is absent.
            alternatives.push(json!({
                "type": "object",
                "properties": {
                    "@id": { "const": RDF_NIL },
                    first.clone(): false,
                    rest.clone(): false
                },
                "required": ["@id"]
            }));
        }
        if self.max != Some(0) {
            let tail = self.members_array(member.as_ref(), 1);
            // One `rdf:first` value: any projected value but an array (which
            // is several values).
            let single = json!({ "type": ["boolean", "number", "object", "string"] });
            let head = match member {
                Some(member) => json!({ "allOf": [single, member] }),
                None => single,
            };
            alternatives.push(json!({
                "type": "object",
                "properties": {
                    first.clone(): head,
                    rest.clone(): { "anyOf": [ list_value_schema(tail), node_ref_schema() ] }
                },
                "required": [first, rest],
                "not": {
                    "properties": { "@id": { "const": RDF_NIL } },
                    "required": ["@id"]
                }
            }));
        }
        if self.unique {
            ctx.record(
                "sh:uniqueMembers",
                shape_iri.term,
                "the focus node's own member (its rdf:first) is not compared with the members \
                 of its rdf:rest: no JSON Schema keyword relates two instance locations",
                &[],
            );
            comments.push(
                "a node-level sh:uniqueMembers constraint does not compare the focus node's \
                 rdf:first with its rdf:rest"
                    .to_owned(),
            );
        }
        self.record_node_form_losses(shape_iri, subject, ctx, comments);
        if alternatives.is_empty() {
            json!({ "not": {} })
        } else {
            json!({ "anyOf": alternatives })
        }
    }
}

/// The value schema one value node meets when it must conform to `shape` — a
/// list member under `sh:memberShape`, a property's value under `sh:node`,
/// `sh:and`, `sh:or`, `sh:xone`, `sh:not` or `sh:someValue`: the shape's
/// constraints, which judge the value itself, compiled as a property's single
/// value is.
///
/// The shape's own property shapes judge the value's properties, which a value's
/// node reference does not carry (the same bound on what a keyword reaches as
/// [`ListComponents::record_node_form_losses`] states), so they are recorded;
/// `sh:minCount` and `sh:maxCount`, which are not well-formed on a node shape,
/// are dropped with their loss recorded. A shape reached again through its own
/// value-position constraints is inlined once: its inner occurrence accepts any
/// value, recorded.
pub(super) fn compile_member_schema(
    shape: &Shape,
    shape_iri: ShapeName<'_>,
    key: &str,
    ctx: &mut Ctx<'_>,
) -> Value {
    let previous = ctx.model.clone();
    if let Some(model) = &shape.owner {
        ctx.model = Some(Arc::clone(model));
    }
    let result = compile_member_schema_in_model(shape, shape_iri, key, ctx);
    ctx.model = previous;
    result
}

fn compile_member_schema_in_model(
    shape: &Shape,
    shape_iri: ShapeName<'_>,
    key: &str,
    ctx: &mut Ctx<'_>,
) -> Value {
    if ctx.tool.is_some() {
        return tool_arguments::member_schema(shape, shape_iri, key, ctx);
    }
    if shape.deactivated {
        return json!({});
    }
    let identity = (
        ctx.model
            .as_ref()
            .map_or(0, |model| Arc::as_ptr(model).addr()),
        std::ptr::from_ref(shape).addr(),
    );
    if ctx.member_stack.contains(&identity) {
        ctx.record(
            "sh:node",
            shape_iri.term,
            "a shape reached again through its own value-position constraints cannot inline \
             itself, so the inner occurrence accepts any value",
            &[tool_arguments::Fact::Term("shape", &shape.id)],
        );
        return json!({});
    }
    ctx.member_stack.push(identity);
    let schema = compile_member_schema_body(shape, shape_iri, key, ctx);
    ctx.member_stack.pop();
    schema
}

/// The value schemas of `shapes`, each of which accepts exactly the values its
/// shape accepts — or `None` when one of them cannot.
///
/// Exact means: every constraint of the shape is one whose value schema is the
/// constraint's own test of a single value ([`value_constraint_exact`]), the shape
/// judges no properties of the value (which live on its own `@graph` node, see
/// [`compile_member_schema`]), its results decide conformance, and compiling it
/// records no loss. This is the precondition for `oneOf` and `not`, where a wider
/// schema would reject a conforming value.
fn exact_member_schemas(
    shapes: &[Shape],
    shape_iri: ShapeName<'_>,
    key: &str,
    ctx: &mut Ctx<'_>,
) -> Option<Vec<Value>> {
    let mut active = ShapeProofStack::new();
    let domain = ctx.model.clone();
    for shape in shapes {
        match value_shape_exact(shape, domain.as_deref(), &mut active, ctx, (shape_iri, key)) {
            Ok(true) => {}
            Ok(false) => return None,
            Err(error) => {
                ctx.pattern_error
                    .get_or_insert_with(|| SchemaCompileError::Materialization(error.into()));
                return None;
            }
        }
    }
    let before = ctx.loss_count();
    let schemas: Vec<Value> = tool_arguments::values!(ctx; shapes.len(); shapes
        .iter()
        .map(|shape| compile_member_schema(shape, shape_iri, key, ctx)));
    (ctx.loss_count() == before).then_some(schemas)
}

/// Whether `shape`, judging one value node, compiles to a value schema accepting
/// exactly the values that conform to it (see [`exact_member_schemas`]).
fn value_shape_exact(
    shape: &Shape,
    model: Option<&ModelOwner>,
    active: &mut ShapeProofStack,
    ctx: &mut Ctx<'_>,
    location: (ShapeName<'_>, &str),
) -> Result<bool, crate::PreparationRefusal> {
    if !tool_arguments::step(ctx) {
        return Ok(false);
    }
    purrdf_stack::check_margin().map_err(|cause| {
        crate::PreparationRefusal::stack_guard("JSON Schema exact value-shape proof", cause)
    })?;
    if shape.deactivated {
        // Every node conforms, and the value schema is `{}`.
        return Ok(true);
    }
    let model = shape.owner.as_deref().or(model);
    let identity = (
        model.map_or(0, |model| std::ptr::from_ref(model).addr()),
        std::ptr::from_ref(shape).addr(),
    );
    for entry in active.iter() {
        if !tool_arguments::step(ctx) || *entry == identity {
            return Ok(false);
        }
    }
    if !tool_arguments::resident(ctx, size_of::<(usize, usize)>(), 1) {
        return Ok(false);
    }
    active.push(identity);
    let source = ctx
        .tool
        .is_some()
        .then(|| tool_arguments::format_text(ctx, format_args!("{}", shape.id)));
    let location = source.as_deref().map_or(location, |text| {
        (
            ShapeName {
                term: &shape.id,
                text,
            },
            location.1,
        )
    });
    let disallowed = ConformanceDisallows::default();
    let result = tool_arguments::numeric::with_finite_scope(ctx, &shape.constraints, |ctx| {
        if !(disallowed.contains(&shape.severity)
            && !undecisive_annotation(&shape.constraint_annotations, &disallowed)
            && shape.deactivated_when.is_empty()
            && shape
                .constraint_annotations
                .iter()
                .all(|annotation| annotation.deactivated_when.is_empty())
            && shape
                .property_shapes
                .iter()
                .all(|nested| tool_arguments::step(ctx) && nested.deactivated))
        {
            return Ok(false);
        }
        for constraint in &shape.constraints {
            if !value_constraint_exact(
                constraint,
                &shape.constraints,
                model,
                active,
                ctx,
                location,
            )? {
                return Ok(false);
            }
        }
        Ok(true)
    });
    active.pop();
    result
}

/// Whether a node-shape constraint's value schema is exactly its test of one value
/// node: the value-type constraints `sh:datatype`, `sh:nodeKind`, `sh:in` and
/// `sh:hasValue`, and the shape-based constraints over shapes that are themselves
/// exact.
fn value_constraint_exact(
    constraint: &Constraint,
    siblings: &[Constraint],
    model: Option<&ModelOwner>,
    active: &mut ShapeProofStack,
    ctx: &mut Ctx<'_>,
    location: (ShapeName<'_>, &str),
) -> Result<bool, crate::PreparationRefusal> {
    if !tool_arguments::step(ctx) {
        return Ok(false);
    }
    if let Some(exact) = tool_arguments::exact_plain_constraint(
        constraint,
        siblings,
        ctx,
        (location.0.text, location.1),
    ) {
        return Ok(exact);
    }
    Ok(match constraint {
        Constraint::Reference(target) => {
            let definition = model
                .ok_or(crate::PreparationRefusal::UnboundReference)?
                .definition_required(target)?;
            value_shape_exact(definition, model, active, ctx, location)?
        }
        Constraint::PropertyReference(edge) => {
            let property = model
                .ok_or(crate::PreparationRefusal::UnboundReference)?
                .property_definition(&edge.target)?;
            edge.deactivated || property.deactivated
        }
        Constraint::Datatype(_)
        | Constraint::NodeKind(_)
        | Constraint::In(_)
        | Constraint::HasValue(_) => true,
        Constraint::Node(inner) | Constraint::Not(inner) | Constraint::SomeValue(inner) => {
            value_shape_exact(inner, model, active, ctx, location)?
        }
        Constraint::And(members) | Constraint::Or(members) | Constraint::Xone(members) => {
            let mut exact = true;
            for member in members {
                if !value_shape_exact(member, model, active, ctx, location)? {
                    exact = false;
                    break;
                }
            }
            exact
        }
        _ => false,
    })
}

/// [`compile_member_schema`] for a shape not already being compiled.
pub(super) fn compile_member_schema_body(
    shape: &Shape,
    shape_iri: ShapeName<'_>,
    key: &str,
    ctx: &mut Ctx<'_>,
) -> Value {
    if !tool_arguments::admit_property_storage(&shape.constraints, ctx) {
        return tool_arguments::emitted_json!(ctx; {});
    }
    let mut comments: Vec<String> = Vec::new();
    let enforced = enforced_constraints(
        &shape.constraints,
        &shape.constraint_annotations,
        &shape.severity,
        shape_iri,
        Some(key),
        &mut comments,
        ctx,
    );
    let mut constraints: Vec<&Constraint> = Vec::new();
    for constraint in enforced {
        if matches!(
            constraint,
            Constraint::MinCount(_) | Constraint::MaxCount(_)
        ) {
            let term = constraint_term(constraint);
            ctx.record(
                term,
                shape_iri.term,
                "a cardinality on a value shape (a node shape) is not well-formed and \
                 constrains nothing a value's schema states",
                &[],
            );
            tool_arguments::push!(ctx; &mut comments,tool_arguments::format!(ctx;
                "a {term} constraint on a value shape of {key} was dropped"
            ));
        } else if !matches!(constraint, Constraint::PropertyReference(_)) {
            tool_arguments::push!(ctx; &mut constraints,constraint);
        }
    }
    let mut has_properties = false;
    for view in shape.properties_in(ctx.model.as_deref()) {
        match view {
            Ok(view) => has_properties |= !view.deactivated(),
            Err(error) => {
                ctx.pattern_error
                    .get_or_insert_with(|| SchemaCompileError::Materialization(error.into()));
            }
        }
    }
    if has_properties {
        ctx.record(
            "sh:property",
            shape_iri.term,
            "a value shape's property shapes judge each value's own properties, which live on \
             the value's own @graph node, beyond a JSON Schema keyword's reach from the value",
            &[],
        );
        tool_arguments::push!(ctx; &mut comments,tool_arguments::format!(ctx;
            "the property shapes of a value shape of {key} were dropped"
        ));
    }
    let scalar_count = Constraint::MaxCount(1);
    tool_arguments::push!(ctx; &mut constraints,&scalar_count);
    let (mut schema, _) = compile_property_refs(&constraints, shape_iri, key, "", ctx);
    if !comments.is_empty()
        && let Value::Object(object) = &mut schema
    {
        comments.sort();
        comments.dedup();
        let comments = tool_arguments::join(ctx, &comments, "; ");
        let joined = match object.get("$comment").and_then(Value::as_str) {
            Some(existing) => tool_arguments::format!(ctx;"{existing}; {comments}"),
            None => comments,
        };
        if !tool_arguments::resident(ctx, "$comment".len(), 1) {
            return schema;
        }
        crate::json_model::insert_sorted(
            object,
            "$comment".to_owned(),
            tool_arguments::emitted_json!(ctx; joined),
        );
    }
    schema
}

/// A node object whose `@id` — the focus node's identity: its full IRI, or its
/// blank-node label — meets `id`.
fn focus_id_schema(id: Value) -> Value {
    let mut properties = Map::new();
    properties.insert("@id".to_owned(), id);
    let mut schema = Map::new();
    schema.insert(
        "properties".to_owned(),
        crate::json_model::object(properties),
    );
    schema.insert("required".to_owned(), json!(["@id"]));
    crate::json_model::object(schema)
}

/// The `@id` a focus node equal to `term` has: an IRI's full string or a blank
/// node's label; `None` for a literal or a triple term, which no focus node is.
fn focus_id(term: &Term) -> Option<Value> {
    match term {
        Term::NamedNode(node) => Some(json!(node.as_str())),
        Term::BlankNode(label) => Some(json!(format!("_:{label}"))),
        Term::Literal(_) | Term::Triple(_) => None,
    }
}

/// The projected form of a list: `{"@list": <members>}`.
fn list_value_schema(members: Value) -> Value {
    let mut properties = Map::new();
    properties.insert("@list".to_owned(), members);
    let mut schema = Map::new();
    schema.insert("type".to_owned(), json!("object"));
    schema.insert(
        "properties".to_owned(),
        crate::json_model::object(properties),
    );
    schema.insert("required".to_owned(), json!(["@list"]));
    crate::json_model::object(schema)
}

/// Any list, empty or not.
pub(super) fn any_list_schema() -> Value {
    list_value_schema(json!({ "type": "array" }))
}

/// `rdf:nil`: the empty list.
pub(super) fn nil_list_schema() -> Value {
    list_value_schema(json!({ "type": "array", "maxItems": 0 }))
}

/// A non-empty list, whose head cell is a blank node.
fn nonempty_list_schema() -> Value {
    list_value_schema(json!({ "type": "array", "minItems": 1 }))
}

// ── Datatype → JSON type/format mapping ──────────────────────────────────────

/// The value schema of a literal of datatype `dt_iri`: exactly the forms the
/// projection (see [`crate::instance`]) gives such a literal, holding the
/// lexical form to the datatype's lexical space where validation does.
///
/// * `xsd:string` — a bare JSON string, and only that.
/// * `xsd:integer` — a bare JSON integer (the canonical form) or the typed
///   object whose `@value` is an integer numeral; `xsd:boolean` — a bare JSON
///   boolean or the typed object whose `@value` is in the boolean lexical
///   space.
/// * Every other integer-family datatype, `xsd:decimal`, `xsd:double` and
///   `xsd:float` — the typed object whose `@value` is in its lexical space and,
///   for a bounded integer type, its value space: the projection carries none
///   of them as a bare number, so the datatype is told apart exactly.
/// * `rdf:langString` — the language-tagged object without `@direction` (a
///   `false` property schema);
///   `rdf:dirLangString` — the one with `@direction` `ltr` or `rtl`.
/// * Every other datatype — the typed-literal object whose `@type` is the
///   datatype, compacted as the projector compacts it (a bare string is an
///   `xsd:string` literal, never one of these).
pub(super) fn datatype_value_schema(dt_iri: &str, ns: &Namespaces) -> Value {
    if dt_iri == XSD_STRING {
        return json!({ "type": "string" });
    }
    if dt_iri == RDF_LANG_STRING {
        // A `false` property schema holds exactly when the key is absent.
        return json!({
            "type": "object",
            "properties": {
                "@value": { "type": "string" },
                "@language": { "type": "string" },
                "@direction": false
            },
            "required": ["@value", "@language"]
        });
    }
    if dt_iri == RDF_DIR_LANG_STRING {
        return json!({
            "type": "object",
            "properties": {
                "@value": { "type": "string" },
                "@language": { "type": "string" },
                "@direction": {
                    "enum": [RdfTextDirection::Ltr.as_str(), RdfTextDirection::Rtl.as_str()]
                }
            },
            "required": ["@value", "@language", "@direction"]
        });
    }
    let mut lexical = json!({ "type": "string" });
    let local = dt_iri.strip_prefix(XSD_NS);
    let scalar = match local {
        Some("boolean") => {
            crate::json_model::set_member(&mut lexical, "pattern", json!(BOOLEAN_LEXICAL_PATTERN));
            Some(json!({ "type": "boolean" }))
        }
        Some("integer") => {
            crate::json_model::set_member(
                &mut lexical,
                "pattern",
                json!(order_pattern(&Threshold::All, true)),
            );
            Some(json!({ "type": "integer" }))
        }
        Some(name) if INTEGER_DATATYPES.iter().any(|(n, _, _)| *n == name) => {
            lexical = patterns_schema(datatype_lexical_patterns(name));
            None
        }
        Some("decimal") => {
            crate::json_model::set_member(
                &mut lexical,
                "pattern",
                json!(order_pattern(&Threshold::All, false)),
            );
            None
        }
        Some("double" | "float") => {
            crate::json_model::set_member(&mut lexical, "pattern", json!(IEEE_LEXICAL_PATTERN));
            None
        }
        Some("dateTime" | "dateTimeStamp") => {
            crate::json_model::set_member(&mut lexical, "format", json!("date-time"));
            None
        }
        Some("date") => {
            crate::json_model::set_member(&mut lexical, "format", json!("date"));
            None
        }
        Some("time") => {
            crate::json_model::set_member(&mut lexical, "format", json!("time"));
            None
        }
        Some("anyURI") => {
            crate::json_model::set_member(&mut lexical, "format", json!("uri"));
            None
        }
        _ => None,
    };
    let typed = json!({
        "type": "object",
        "properties": {
            "@value": lexical,
            "@type": { "const": ns.compact_iri(dt_iri) }
        },
        "required": ["@value", "@type"]
    });
    match scalar {
        Some(scalar) => json!({ "anyOf": [scalar, typed] }),
        None => typed,
    }
}

/// The `xsd:double` and `xsd:float` lexical space (XSD 1.0, which spells
/// positive infinity `INF` only) after the `collapse` trim — what validation
/// accepts.
const IEEE_LEXICAL_PATTERN: &str = "^[\\t\\n\\r ]*(?:[+\\-]?(?:[0-9]+(?:\\.[0-9]*)?|\\.[0-9]+)(?:[eE][+\\-]?[0-9]+)?|-?INF|NaN)[\\t\\n\\r ]*$";

/// The `xsd:boolean` lexical space after the `collapse` whitespace facet trims
/// the four code points it names — what validation accepts.
const BOOLEAN_LEXICAL_PATTERN: &str = "^[\\t\\n\\r ]*(?:true|false|1|0)[\\t\\n\\r ]*$";

/// The projected forms of any literal: a bare string, number or boolean, or a
/// typed or language-tagged literal object.
fn literal_schemas() -> [Value; 4] {
    [
        json!({ "type": "string" }),
        json!({ "type": "number" }),
        json!({ "type": "boolean" }),
        typed_literal_schema(),
    ]
}

/// The `@id` pattern of an IRI's projection: any string but a blank-node label
/// (`_:…`), stated without lookahead.
const IRI_ID_PATTERN: &str = "^(?:[^_]|_(?:[^:]|$))";

/// The projected form of an IRI: a node reference whose `@id` is not a
/// blank-node label (`_:…`, the projection of a blank node).
fn iri_ref_schema() -> Value {
    json!({
        "type": "object",
        "properties": { "@id": { "type": "string", "pattern": IRI_ID_PATTERN } },
        "required": ["@id"]
    })
}

/// The projected form of an RDF 1.2 triple term: the JSON-LD-star embedded node,
/// whose `@id` is the object stating the triple.
fn triple_ref_schema() -> Value {
    json!({
        "type": "object",
        "properties": { "@id": { "type": "object" } },
        "required": ["@id"]
    })
}

/// The projected form of a blank node: a node reference whose `@id` is a
/// blank-node label.
fn blank_ref_schema() -> Value {
    json!({
        "type": "object",
        "properties": { "@id": { "type": "string", "pattern": "^_:" } },
        "required": ["@id"]
    })
}

/// The language-tagged-literal value schema for a `sh:languageIn` tag set.
///
/// Tags use RFC 4647 basic filtering, compared case-insensitively as
/// validation compares them: a value tag matches an entry iff it equals it or
/// extends it at a subtag boundary (`en` matches `EN-us`, not `eng`). Expressed
/// as a `pattern` on `@language` like `^(?:[eE][nN]|[fF][rR])(?:-.*)?$`, each
/// letter a two-case class (JSON Schema patterns carry no flags), and any other
/// character a `\u{…}` escape valid under ECMA-262's `u` flag.
fn lang_literal_schema(tags: &[String]) -> Value {
    let mut sorted: Vec<String> = tags
        .iter()
        .map(|tag| {
            let mut out = String::with_capacity(tag.len() * 4);
            for c in tag.chars() {
                if c.is_ascii_alphabetic() {
                    out.push('[');
                    out.push(c.to_ascii_lowercase());
                    out.push(c.to_ascii_uppercase());
                    out.push(']');
                } else if c.is_ascii_digit() || c == '-' {
                    out.push(c);
                } else {
                    write!(out, "\\u{{{:X}}}", u32::from(c)).expect("a String accepts every write");
                }
            }
            out
        })
        .collect();
    sorted.sort();
    sorted.dedup();
    let alternation = sorted.join("|");
    let pattern = format!("^(?:{alternation})(?:-.*)?$");
    json!({
        "type": "object",
        "properties": {
            "@value": { "type": "string" },
            "@language": { "type": "string", "pattern": pattern }
        },
        "required": ["@value", "@language"]
    })
}

// ── Term → JSON value helpers (must match instance.rs) ───────────────────────

/// The `sh:in` enum member value, matching EXACTLY what the projector emits for a
/// value of the same term.
///
/// Delegates to [`crate::instance::project_value`] — the single source of the
/// value encoding — so an `sh:in` member and the projected instance value it
/// constrains can never drift. In particular an IRI member is `{"@id": iri}`
/// (NOT a bare CURIE string): a projected node value is the object form, so a
/// bare-string enum would reject the very data the shape accepts.
pub(super) fn term_enum_value(term: &Term, ns: &Namespaces) -> Value {
    crate::instance::project_value(term, ns)
}
