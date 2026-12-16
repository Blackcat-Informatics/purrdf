// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use super::{
    AnonymousSupers, AxiomLevel, BTreeMap, BTreeSet, ClassAxiom, ClassExpressionFacts,
    ConjunctInfo, CoverageForm, DatatypeFacts, DatatypeScope, ExpressionTerm, Fragment,
    HIERARCHY_REASON, OWL_NOTHING, OWL_THING, OntologyExpression, OntologyPropertyKind,
    PropertyFacts, RestrictedProperty, Restriction, SHAPED_ONLY_REASON, SchemaClassExpressionAxiom,
    SchemaClassExpressionCoverage, SchemaClassExpressionReport, SchemaClassPropertyCoverage,
    SchemaCompileError, SchemaCompileRequest, SchemaCoverageClass, SchemaCoverageDecision,
    SchemaCoveragePrecision, SchemaCoverageProvenance, SchemaCoverageReport, SchemaCoverageStatus,
    SchemaExpressionComponent, SchemaExpressionOutcome, SchemaPropertyCoverage,
    SchemaSparseClassCoverage, SchemaSparseCoverageReport, SchemaSparsePropertyCoverage,
    SchemaSurface, SchemaSurfaceMode, ShapeClassInfo, SurfaceClass, SurfaceProperty,
    UNCARRIED_REASON, ValuePrecision, conjunct_infos, counts_exactly, enforce_limit, input_count,
    is_data_range, is_datatype, lowest_of, most_common_decision, nearest, plan_coverage,
    value_precision,
};

#[allow(
    clippy::too_many_lines,
    clippy::too_many_arguments,
    reason = "one pass over the property × class cells, each decision kept beside its row, \
              over the borrowed facts the pass reads"
)]
pub(super) fn assemble_surface(
    request: &SchemaCompileRequest<'_>,
    properties: BTreeMap<String, PropertyFacts>,
    shape_classes: &BTreeMap<String, ShapeClassInfo>,
    explicit_classes: BTreeSet<String>,
    datatype_facts: DatatypeFacts,
    supertypes: &BTreeMap<String, BTreeSet<String>>,
    class_axioms: &[ClassAxiom],
    form: CoverageForm,
    purpose: super::Purpose,
) -> Result<SchemaSurface, SchemaCompileError> {
    let emit = purpose == super::Purpose::Emit;
    let DatatypeFacts {
        declared: datatypes,
        prior: prior_datatypes,
        definitions: datatype_definitions,
        axioms: datatype_axioms,
        literal_disjoint,
    } = datatype_facts;
    let scope = DatatypeScope {
        names: &datatypes,
        definitions: &datatype_definitions,
    };
    let eligible_classes: Vec<String> = explicit_classes
        .into_iter()
        .filter(|class| request.namespaces().is_caller_owned(class))
        .collect();
    let shaped_classes: BTreeSet<String> = shape_classes.keys().cloned().collect();
    let eligible_class_set: BTreeSet<&str> = eligible_classes.iter().map(String::as_str).collect();
    let external_shaped_classes: Vec<&str> = shaped_classes
        .iter()
        .map(String::as_str)
        .filter(|class| !eligible_class_set.contains(class))
        .collect();
    let represented_classes: BTreeSet<String> = match request.mode() {
        SchemaSurfaceMode::ShapedOnly => shaped_classes.clone(),
        SchemaSurfaceMode::OntologyComplete => eligible_classes
            .iter()
            .cloned()
            .chain(shaped_classes.iter().cloned())
            .collect(),
    };

    let mut classes: BTreeMap<String, SurfaceClass> = represented_classes
        .iter()
        .map(|class| {
            (
                class.clone(),
                SurfaceClass {
                    synthesized_open: !shaped_classes.contains(class),
                    unsatisfiable: supertypes
                        .get(class)
                        .is_some_and(|types| types.contains(OWL_NOTHING)),
                    ..SurfaceClass::default()
                },
            )
        })
        .collect();
    let mut report_properties = Vec::new();
    let mut sparse_properties = Vec::new();
    input_count(
        "class/property coverage cells",
        properties.len().checked_mul(eligible_classes.len()),
    )?;

    let infos = conjunct_infos(class_axioms);
    let class_facts = class_expression_facts(class_axioms, &eligible_classes, supertypes, &infos)?;
    // A class carrying an expression empty by its form (`¬(≤1 p.owl:Nothing)`,
    // which is `¬owl:Thing`) admits no instance, as a subclass of
    // `owl:Nothing` does.
    for (class_iri, facts) in &class_facts {
        if facts
            .entries
            .iter()
            .any(|(_, conjunct)| conjunct.is_nothing())
            && let Some(class) = classes.get_mut(*class_iri)
        {
            class.unsatisfiable = true;
        }
    }
    let class_facts_by_index: Vec<Option<&ClassExpressionFacts<'_>>> = eligible_classes
        .iter()
        .map(|class| class_facts.get(class.as_str()))
        .collect();
    let open_flags: Vec<bool> = eligible_classes
        .iter()
        .map(|class| {
            classes
                .get(class)
                .is_some_and(|class| class.synthesized_open)
        })
        .collect();
    // The size of the coverage relation is known from the facts alone, before
    // any cell, row or per-property vector is allocated.
    let (provenance, plans, relation) = plan_coverage(
        request,
        form,
        &properties,
        &datatypes,
        &prior_datatypes,
        &eligible_classes,
        &class_facts_by_index,
        &external_shaped_classes,
        shape_classes,
        &class_facts,
        class_axioms,
    )?;
    let mut property_templates: BTreeMap<String, SurfaceProperty> = BTreeMap::new();
    let needs_templates = !class_facts.is_empty();
    let no_anonymous = AnonymousSupers::default();
    let mut statuses: BTreeMap<(String, String), SchemaCoverageStatus> = BTreeMap::new();
    let empty_ranged: BTreeSet<String> = properties
        .iter()
        .filter(|(_, facts)| {
            facts
                .ranges
                .iter()
                .any(|range| range.expression.is_nothing())
        })
        .map(|(iri, _)| iri.clone())
        .collect();

    let mut decisions: Vec<SchemaCoverageDecision> = Vec::new();
    if form != CoverageForm::Relation && !properties.is_empty() {
        decisions
            .try_reserve_exact(eligible_classes.len())
            .map_err(|_| SchemaCompileError::SizeOverflow {
                resource: "class/property coverage cells",
            })?;
    }
    for ((property_iri, facts), plan) in properties.into_iter().zip(&plans) {
        let mut template_taken = false;
        // Decided once per property rather than once per class.
        let caller_owned = request.namespaces().is_caller_owned(&property_iri);
        let kind = facts.kind();
        let mut datatype_iris = BTreeSet::new();
        if emit {
            for range in &facts.ranges {
                range.expression.named_members(&mut datatype_iris);
            }
        }
        if kind == OntologyPropertyKind::Object {
            datatype_iris.retain(|iri| prior_datatypes.contains(iri));
        } else {
            datatype_iris.retain(|iri| datatypes.contains(iri));
        }
        decisions.clear();
        let mut external_rows: Vec<SchemaSparseClassCoverage> = Vec::new();
        let mut outcomes = BTreeSet::new();
        // A range a value schema cannot state exactly (a restriction, a
        // complement, an enumeration of individuals) is projected as an open
        // node reference, like a named class range, but weaker than stated.
        // A range is reported as an approximation when its value schema
        // admits more than the range. An object property projects a named
        // datatype range as a node, as it always has, so only its anonymous
        // ranges are judged that way.
        // A range that admits no value is stated exactly (`false`), and so is
        // every restriction on the property then.
        let empty_range = facts
            .ranges
            .iter()
            .any(|range| range.expression.is_nothing());
        // Under the OWL 2 RDF-Based Semantics a property of any kind takes a
        // node or a well-typed literal. A range is stated as an approximation
        // where it admits a value whose membership no value schema decides: a
        // node under a data range (an IRI may denote a data value), a literal
        // under a class that is neither owl:Thing nor disjoint with
        // rdfs:Literal, and a range whose own value schema is approximate.
        let admits_unjudged_xml = !empty_range
            && !facts
                .ranges
                .iter()
                .any(|range| range.expression.excludes_literals(&literal_disjoint));
        let approximate_range = !empty_range
            && facts.ranges.iter().any(|range| {
                let expression = &range.expression;
                if is_data_range(expression, &datatypes) {
                    return true;
                }
                let mut named = BTreeSet::new();
                expression.named_members(&mut named);
                if named.iter().any(|iri| is_datatype(iri, &datatypes)) {
                    return true;
                }
                if !expression.is_thing() && !expression.excludes_literals(&literal_disjoint) {
                    return true;
                }
                !expression.is_named_skeleton()
                    && !matches!(value_precision(expression, scope), ValuePrecision::Exact)
            });
        // Membership in a domain beyond the named hierarchy is read
        // structurally, so an exclusion against one is not a proof.
        let undecided_domain = facts
            .domains
            .iter()
            .any(|domain| !domain.expression.is_named_skeleton());

        for (class_index, class_iri) in eligible_classes.iter().enumerate() {
            let shape_info = shape_classes.get(class_iri);
            // An ontology without anonymous class expressions has no facts.
            let class_expressions = class_facts_by_index[class_index];
            let has_shape = shape_info
                .is_some_and(|info| info.direct_properties.contains(property_iri.as_str()));
            // A class that a restriction on the property is asserted of carries
            // the property, whatever its declared domain: an instance with a
            // value is in the domain by RDFS, and one the restriction requires
            // a value of is in it by OWL.
            let restricted = class_expressions
                .is_some_and(|expressions| expressions.admitted.contains(property_iri.as_str()));
            // The restriction axioms of the nearest classes that own
            // restrictions on the property (this class, where it owns some):
            // each class's row names what it owns or the nearest owner it
            // references, so provenance grows with the restrictions, not with
            // the depth.
            let owners: &[&str] = class_expressions
                .and_then(|expressions| expressions.restriction_owners.get(property_iri.as_str()))
                .map_or(&[], Vec::as_slice);
            // A class referencing restriction owners adds their axioms; any
            // other cell's provenance is the property's own. Each distinct
            // record is stored once, and the cell holds its index.
            let provenance_id = plan.record_for(owners);

            let (status, precision) = if has_shape {
                (
                    SchemaCoverageStatus::HasShape,
                    if shape_info.is_some_and(|info| info.xml_excluded.contains(&property_iri)) {
                        SchemaCoveragePrecision::Exact
                    } else {
                        SchemaCoveragePrecision::RepresentationApproximation
                    },
                )
            } else if request.mode() == SchemaSurfaceMode::ShapedOnly {
                (
                    SchemaCoverageStatus::ExcludedShapedOnly,
                    SchemaCoveragePrecision::Exact,
                )
            } else if !caller_owned {
                (
                    SchemaCoverageStatus::ExcludedNamespace,
                    SchemaCoveragePrecision::Exact,
                )
            } else if !restricted
                && !facts.domains.iter().all(|domain| {
                    supertypes.get(class_iri).is_some_and(|types| {
                        domain.expression.matches_class(
                            types,
                            class_expressions
                                .map_or(&no_anonymous, |expressions| &expressions.anonymous),
                        )
                    })
                })
            {
                (
                    SchemaCoverageStatus::ExcludedDomain,
                    if undecided_domain {
                        SchemaCoveragePrecision::RepresentationApproximation
                    } else {
                        SchemaCoveragePrecision::Exact
                    },
                )
            } else if shape_info.is_some_and(|info| !info.closed_allows(&property_iri)) {
                (
                    SchemaCoverageStatus::ExcludedClosedShape,
                    SchemaCoveragePrecision::Exact,
                )
            } else {
                let restrictions = class_expressions
                    .and_then(|expressions| expressions.restrictions.get(property_iri.as_str()));
                let restricted_approximately =
                    restrictions.into_iter().flatten().any(|restriction| {
                        restriction_outcomes(restriction, scope, empty_range)
                            .iter()
                            .any(|(outcome, _)| *outcome != SchemaExpressionOutcome::Projected)
                    });
                // A self restriction, which no schema keyword states, and a
                // property whose values another class's restriction widens
                // to the other kind (OWL 2 Full) are approximations too.
                let self_restricted = class_expressions.is_some_and(|expressions| {
                    expressions.self_restricted.contains(property_iri.as_str())
                });
                // A range that admits no value states the cell exactly: no
                // value, widened or not, meets `false`.
                let precision = if !self_restricted
                    && (empty_range
                        || (facts.functional.is_empty()
                            && !restricted_approximately
                            && !approximate_range
                            && !admits_unjudged_xml))
                {
                    SchemaCoveragePrecision::Exact
                } else {
                    SchemaCoveragePrecision::RepresentationApproximation
                };
                if emit {
                    let class = classes
                        .get_mut(class_iri)
                        .expect("eligible complete-mode class has a surface entry");
                    class.properties.insert(
                        property_iri.clone(),
                        SurfaceProperty {
                            iri: property_iri.clone(),
                            kind,
                            ranges: facts
                                .ranges
                                .iter()
                                .map(|range| range.expression.clone())
                                .collect(),
                            datatype_iris: datatype_iris.clone(),
                            functional: !facts.functional.is_empty(),
                            provenance: provenance_id,
                            restrictions: restrictions.map_or_else(Vec::new, |set| {
                                set.iter().copied().cloned().collect()
                            }),
                            restriction_owners: owners
                                .iter()
                                .map(|&owner| owner.to_owned())
                                .collect(),
                        },
                    );
                    // Fragments need a template only where some class owns
                    // restrictions; an ontology without them pays nothing here.
                    if needs_templates && !template_taken {
                        template_taken = true;
                        let mut template = class.properties[&property_iri].clone();
                        template.restrictions.clear();
                        template.restriction_owners.clear();
                        property_templates.insert(property_iri.clone(), template);
                    }
                }
                (SchemaCoverageStatus::IncludedUnshaped, precision)
            };
            if class_expressions
                .is_some_and(|expressions| expressions.mentioned.contains(property_iri.as_str()))
            {
                statuses.insert((property_iri.clone(), class_iri.clone()), status);
            }
            if form == CoverageForm::Relation {
                continue;
            }
            outcomes.insert(status);
            decisions.push(SchemaCoverageDecision {
                status,
                precision,
                provenance: provenance_id,
            });
        }

        if form == CoverageForm::Relation {
            continue;
        }
        // A shaped class may intentionally live outside the caller-owned
        // ontology boundary; retain its direct-shape audit row because legacy
        // compilation still emits it.
        for &class_iri in &external_shaped_classes {
            if shape_classes[class_iri]
                .direct_properties
                .contains(&property_iri)
            {
                outcomes.insert(SchemaCoverageStatus::HasShape);
                external_rows.push(SchemaSparseClassCoverage {
                    class_iri: class_iri.to_owned(),
                    synthesized_open_class: false,
                    decision: SchemaCoverageDecision {
                        status: SchemaCoverageStatus::HasShape,
                        precision: if shape_classes[class_iri]
                            .xml_excluded
                            .contains(&property_iri)
                        {
                            SchemaCoveragePrecision::Exact
                        } else {
                            SchemaCoveragePrecision::RepresentationApproximation
                        },
                        provenance: plan.base,
                    },
                });
            }
        }
        if outcomes.is_empty() {
            outcomes.insert(if !caller_owned {
                SchemaCoverageStatus::ExcludedNamespace
            } else if request.mode() == SchemaSurfaceMode::ShapedOnly {
                SchemaCoverageStatus::ExcludedShapedOnly
            } else {
                SchemaCoverageStatus::ExcludedDomain
            });
        }
        let declarations: Vec<String> = facts.declarations.into_iter().collect();
        let outcomes: Vec<SchemaCoverageStatus> = outcomes.into_iter().collect();
        match form {
            CoverageForm::Dense => {
                let mut class_rows: Vec<SchemaClassPropertyCoverage> = Vec::new();
                class_rows
                    .try_reserve_exact(decisions.len() + external_rows.len())
                    .map_err(|_| SchemaCompileError::SizeOverflow {
                        resource: "class/property coverage rows",
                    })?;
                for ((class_iri, &synthesized_open_class), decision) in
                    eligible_classes.iter().zip(&open_flags).zip(&decisions)
                {
                    class_rows.push(SchemaClassPropertyCoverage {
                        class_iri: class_iri.clone(),
                        synthesized_open_class,
                        status: decision.status,
                        precision: decision.precision,
                        provenance: provenance.get(decision.provenance).to_vec(),
                    });
                }
                for row in external_rows {
                    class_rows.push(SchemaClassPropertyCoverage {
                        class_iri: row.class_iri,
                        synthesized_open_class: row.synthesized_open_class,
                        status: row.decision.status,
                        precision: row.decision.precision,
                        provenance: provenance.get(row.decision.provenance).to_vec(),
                    });
                }
                class_rows.sort_by(|left, right| left.class_iri.cmp(&right.class_iri));
                report_properties.push(SchemaPropertyCoverage {
                    property_iri,
                    declarations,
                    outcomes,
                    classes: class_rows,
                });
            }
            CoverageForm::Sparse => {
                let default = most_common_decision(&decisions);
                let mut exceptions: Vec<SchemaSparseClassCoverage> = external_rows;
                for ((class_iri, &synthesized_open_class), &decision) in
                    eligible_classes.iter().zip(&open_flags).zip(&decisions)
                {
                    if Some(decision) != default {
                        exceptions.push(SchemaSparseClassCoverage {
                            class_iri: class_iri.clone(),
                            synthesized_open_class,
                            decision,
                        });
                    }
                }
                exceptions.sort_by(|left, right| left.class_iri.cmp(&right.class_iri));
                sparse_properties.push(SchemaSparsePropertyCoverage {
                    property_iri,
                    declarations,
                    outcomes,
                    default,
                    classes: exceptions,
                });
            }
            CoverageForm::Relation => {}
        }
    }

    let (class_expressions, fragments) = class_expression_report(
        &ReportInputs {
            mode: request.mode(),
            class_axioms,
            class_facts: &class_facts,
            statuses: &statuses,
            supertypes,
            datatypes: scope,
            infos: &infos,
            empty_ranged: &empty_ranged,
        },
        &mut classes,
    )?;
    let class_expressions = with_axiom_level_components(class_expressions, &datatype_axioms);

    let sparse = (form == CoverageForm::Sparse).then(|| {
        SchemaSparseCoverageReport::new(
            request.mode(),
            provenance.records.clone(),
            eligible_classes
                .iter()
                .zip(&open_flags)
                .map(|(class_iri, &synthesized_open_class)| SchemaCoverageClass {
                    class_iri: class_iri.clone(),
                    synthesized_open_class,
                })
                .collect(),
            sparse_properties,
        )
    });
    let surface = SchemaSurface {
        classes,
        report: SchemaCoverageReport {
            mode: request.mode(),
            properties: report_properties,
        },
        form,
        relation,
        sparse,
        provenance,
        class_expressions,
        datatypes,
        datatype_definitions,
        fragments,
        property_templates,
        literal_disjoint,
    };
    surface.assert_conservation();
    Ok(surface)
}

/// The anonymous class axiom conjuncts each eligible class inherits: those
/// carried by the class itself and by every one of its superclasses.
fn class_expression_facts<'a>(
    class_axioms: &'a [ClassAxiom],
    eligible_classes: &'a [String],
    supertypes: &'a BTreeMap<String, BTreeSet<String>>,
    infos: &'a BTreeMap<usize, ConjunctInfo>,
) -> Result<BTreeMap<&'a str, ClassExpressionFacts<'a>>, SchemaCompileError> {
    let mut carried: BTreeMap<&str, Vec<(usize, &OntologyExpression)>> = BTreeMap::new();
    for (index, axiom) in class_axioms.iter().enumerate() {
        for (carrier, conjuncts) in &axiom.carriers {
            carried
                .entry(carrier.as_str())
                .or_default()
                .extend(conjuncts.iter().map(|conjunct| (index, conjunct)));
        }
    }
    let mut facts = BTreeMap::new();
    if carried.is_empty() {
        return Ok(facts);
    }
    let eligible: BTreeSet<&str> = eligible_classes.iter().map(String::as_str).collect();
    let no_supertypes = BTreeSet::new();
    let supers_of = |class: &str| supertypes.get(class).unwrap_or(&no_supertypes);
    let input_conjuncts = carried.values().try_fold(0_usize, |sum, entries| {
        input_count("input class conjuncts", sum.checked_add(entries.len()))
    })?;
    let assertion_bound = input_count(
        "inherited class-expression assertions",
        eligible_classes.len().checked_mul(input_conjuncts),
    )?;
    let mut assertions = 0_usize;
    for class_iri in eligible_classes {
        let Some(types) = supertypes.get(class_iri) else {
            continue;
        };
        // The eligible classes strictly above: a supertype in the class's own
        // equivalence cycle is not above it.
        let ancestors: BTreeSet<&str> = types
            .iter()
            .map(String::as_str)
            .filter(|&supertype| {
                supertype != class_iri
                    && eligible.contains(supertype)
                    && !supers_of(supertype).contains(class_iri)
            })
            .collect();
        let mut entries: BTreeSet<(usize, &OntologyExpression)> = BTreeSet::new();
        let mut owned: BTreeSet<(usize, &OntologyExpression)> = BTreeSet::new();
        // The ancestors no other ancestor is below, found once and only when
        // an ineligible carrier asks: every ancestor is above one of them, so
        // one of them reaches whatever any ancestor reaches.
        let mut lowest_ancestors: Option<Vec<&str>> = None;
        // Every class is a subclass of `owl:Thing`.
        for supertype in types
            .iter()
            .map(String::as_str)
            .chain(std::iter::once(OWL_THING))
        {
            let Some(list) = carried.get(supertype) else {
                continue;
            };
            entries.extend(list.iter().copied());
            // Owned when no eligible strict ancestor inherits it too: the
            // carrier is this class or in its cycle, or an ineligible carrier
            // (or `owl:Thing`) no eligible strict ancestor reaches.
            let owns = if supertype == OWL_THING {
                ancestors.is_empty()
            } else if eligible.contains(supertype) {
                !ancestors.contains(supertype)
            } else {
                !lowest_ancestors
                    .get_or_insert_with(|| lowest_of(&ancestors, &supers_of))
                    .iter()
                    .any(|&ancestor| supers_of(ancestor).contains(supertype))
            };
            if owns {
                owned.extend(list.iter().copied());
            }
        }
        if entries.is_empty() {
            continue;
        }
        // Each class holds references to the conjuncts it inherits, not
        // copies; the bound keeps that bookkeeping proportionate to the
        // ontology (a 50,000-class tree 15 deep with two restrictions per
        // class holds 1.5 million).
        assertions = input_count(
            "inherited class-expression assertions",
            assertions.checked_add(entries.len()),
        )?;
        enforce_limit(
            "inherited class-expression assertions",
            assertions,
            assertion_bound,
        )?;
        facts.insert(
            class_iri.as_str(),
            ClassExpressionFacts::new(entries.into_iter().collect(), owned, ancestors, infos),
        );
    }
    // The nearest owners of each restricted property, now that every class's
    // ownership is known.
    let mut owners: BTreeMap<&str, BTreeMap<&str, Vec<&str>>> = BTreeMap::new();
    for (&class_iri, class) in &facts {
        let mut per_property: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for &property in class.restrictions.keys() {
            let candidates: Vec<&str> = std::iter::once(class_iri)
                .chain(class.ancestors.iter().copied())
                .filter(|owner| {
                    facts
                        .get(owner)
                        .is_some_and(|facts| facts.owned_restrictions.contains_key(property))
                })
                .collect();
            per_property.insert(property, nearest(&candidates, &facts));
        }
        owners.insert(class_iri, per_property);
    }
    for (class_iri, per_property) in owners {
        if let Some(class) = facts.get_mut(class_iri) {
            class.restriction_owners = per_property;
        }
    }
    Ok(facts)
}

// ── Class-expression coverage ───────────────────────────────────────────────

const HAS_SHAPE_REASON: &str =
    "a direct SHACL property shape on this class is authoritative for the restricted property";
const NAMESPACE_REASON: &str =
    "the restricted property is outside the caller-declared vocabulary boundary";
const UNSATISFIED_SCOPE_REASON: &str = "the class does not satisfy the restricted property's rdfs:domain, \
     so the property is not emitted on it";
const CLOSED_REASON: &str =
    "an authoritative sh:closed shape on this class excludes the restricted property";
const INVERSE_REASON: &str = "a restriction on an inverse property constrains the nodes that \
     refer to the focus node, which a schema at the focus node cannot see";
const NARY_REASON: &str = "an n-ary data restriction relates the values of several properties, \
     which JSON Schema keywords cannot compare";
const HAS_SELF_REASON: &str = "owl:hasSelf requires the focus node to be its own value, an \
     identity between two instance locations that no JSON Schema keyword states";
const ONE_OF_REASON: &str = "the focus node's @id is restricted to the enumerated individuals; \
     without the unique-name assumption OWL also admits an IRI owl:sameAs one of them";
const ONE_OF_ANONYMOUS_REASON: &str =
    "an enumerated anonymous individual has no @id stable beyond one document";
const COMPLEMENT_REASON: &str = "@type must not include the complemented class; membership in it \
     entailed through other classes is not visible to the schema";
const EMPTY_COMPLEMENT_REASON: &str = "the complement of an expression every individual meets \
     admits none, so the class admits no instance";
const COMPLEMENT_EXPRESSION_REASON: &str = "the complement of a class expression whose projection \
     is approximate would reject conforming data, so no negation is projected";
const UNION_REASON: &str = "projected as anyOf over the members' property constraints, read \
     closed-world";
const UNION_ENTAILED_REASON: &str = "the class is a subclass of a member of the disjunction, so \
     the class hierarchy already entails it";
const UNION_NAMED_REASON: &str = "a disjunction with a named class member cannot be decided from \
     the focus node's own properties";
const UNION_PROPERTY_REASON: &str = "a disjunct restricts a property this class does not emit as \
     an ontology field, so the disjunction cannot be stated over the class's properties";
const UNION_MEMBER_REASON: &str =
    "a disjunct has no projection on the focus node, so the disjunction cannot be stated";
const DATA_RANGE_REASON: &str = "a data range in class position has no class projection";
const SOME_REASON: &str = "required, with one value in the filler: the projection reads OWL's \
     open-world existential closed-world";
const ALL_REASON: &str =
    "every value is held to the filler's value schema, which states it exactly";
const ALL_NOTHING_REASON: &str =
    "owl:Nothing admits no value, so the property is absent on every instance";
const SOME_NOTHING_REASON: &str =
    "the filler admits no value, so no instance meets the restriction and the class admits none";
const ALL_OBJECT_DATA_RANGE_REASON: &str = "every value is held to the data range's literals or is \
     a node: under the OWL 2 RDF-Based Semantics an IRI may denote a data value, which no \
     schema keyword judges";
const ALL_CLASS_REASON: &str = "every value is a node or a well-typed literal, as a class \
     rdfs:range is under the OWL 2 RDF-Based Semantics (a literal only where the class is not \
     disjoint with rdfs:Literal); the value's class membership is not visible at the value";
const ALL_APPROXIMATE_REASON: &str = "every value is held to the filler's value schema, which \
     admits more than the filler: a referenced node's class membership is not visible at the value";
const HAS_VALUE_REASON: &str = "required, with the value among the property's values: the \
     projection reads OWL's open-world existential closed-world";
const HAS_VALUE_ANONYMOUS_REASON: &str = "required; the anonymous individual has no stable @id, \
     so the value itself is not pinned";
const TRIVIAL_MIN_REASON: &str = "a minimum of zero constrains nothing";
const EMPTY_RANGE_REQUIRED_REASON: &str = "the property's range admits no value, so no instance \
     meets a restriction that needs one and the class admits none";
const EMPTY_RANGE_TRIVIAL_REASON: &str =
    "the property's range admits no value, so a restriction needing none holds of every instance";
const TRIVIAL_NOTHING_REASON: &str =
    "no value meets the empty qualifier, so a bound of no more values over it constrains nothing";
const MIN_REASON: &str = "required, with at least the minimum number of values: the projection \
     reads OWL's open-world minimum closed-world";
const QUALIFIED_MIN_REASON: &str = "required, with at least the minimum number of values in the \
     qualifier: the projection reads OWL's open-world minimum closed-world";
const MAX_REASON: &str = "at most the maximum number of values: the projection counts distinct \
     terms, a unique-name reading of OWL's maximum";
const QUALIFIED_MAX_REASON: &str = "at most the maximum number of values in the qualifier: the \
     projection counts distinct terms, a unique-name reading of OWL's maximum";
const ALL_RATIONAL_REASON: &str = "every value meets the data range, judged by value; a literal \
     typed owl:rational is admitted without judging whether its value is in the range";
const QUALIFIED_MAX_CLASS_REASON: &str = "counting the values in a class qualifier requires the \
     class membership of referenced nodes, which is not visible at the value, so the maximum is \
     not projected";
const EXACT_REASON: &str = "exactly the stated number of values: required, and counted over \
     distinct terms, a closed-world, unique-name reading of OWL's cardinality";
const QUALIFIED_EXACT_LOWER_REASON: &str = "the lower bound of the qualified cardinality is \
     projected as a required minimum, read closed-world";

/// The outcome of each part of one property restriction projected on a class
/// that emits the property.
pub(crate) fn restriction_outcomes(
    restriction: &Restriction,
    datatypes: DatatypeScope<'_>,
    empty_range: bool,
) -> Vec<(SchemaExpressionOutcome, &'static str)> {
    use SchemaExpressionOutcome::{Approximated, Projected, Unrepresented};
    match restriction {
        // A property whose range admits no value has none: a restriction
        // that needs one leaves the class no instance, and any other holds.
        Restriction::HasSelf => vec![(Unrepresented, HAS_SELF_REASON)],
        Restriction::SomeValues(_)
        | Restriction::HasValue(_)
        | Restriction::Min(1.., _)
        | Restriction::Exact(1.., _)
            if empty_range =>
        {
            vec![(Projected, EMPTY_RANGE_REQUIRED_REASON)]
        }
        _ if empty_range => vec![(Projected, EMPTY_RANGE_TRIVIAL_REASON)],
        // An empty filler is stated exactly: no value meets it.
        Restriction::SomeValues(filler) if filler.is_nothing() => {
            vec![(Projected, SOME_NOTHING_REASON)]
        }
        Restriction::Min(count, Some(qualifier)) if *count > 0 && qualifier.is_nothing() => {
            vec![(Projected, SOME_NOTHING_REASON)]
        }
        Restriction::Exact(count, Some(qualifier)) if *count > 0 && qualifier.is_nothing() => {
            vec![(Projected, SOME_NOTHING_REASON)]
        }
        Restriction::Max(_, Some(qualifier)) | Restriction::Exact(0, Some(qualifier))
            if qualifier.is_nothing() =>
        {
            vec![(Projected, TRIVIAL_NOTHING_REASON)]
        }
        Restriction::SomeValues(_) => vec![(Approximated, SOME_REASON)],
        Restriction::AllValues(filler) if filler.is_nothing() => {
            vec![(Projected, ALL_NOTHING_REASON)]
        }
        // A data-range filler also admits nodes, unjudged: under the OWL 2
        // RDF-Based Semantics an IRI may denote a data value.
        Restriction::AllValues(filler) if is_data_range(filler, datatypes.names) => {
            vec![(Approximated, ALL_OBJECT_DATA_RANGE_REASON)]
        }
        Restriction::AllValues(filler) => match value_precision(filler, datatypes) {
            ValuePrecision::Exact => vec![(Projected, ALL_REASON)],
            ValuePrecision::Judged => vec![(Approximated, ALL_RATIONAL_REASON)],
            ValuePrecision::ClassLike => vec![(Approximated, ALL_CLASS_REASON)],
            ValuePrecision::Approximate => vec![(Approximated, ALL_APPROXIMATE_REASON)],
        },
        Restriction::HasValue(value) => {
            if value.is_anonymous() {
                vec![(Approximated, HAS_VALUE_ANONYMOUS_REASON)]
            } else {
                vec![(Approximated, HAS_VALUE_REASON)]
            }
        }
        Restriction::Min(0, _) => vec![(Projected, TRIVIAL_MIN_REASON)],
        Restriction::Min(_, None) => vec![(Approximated, MIN_REASON)],
        Restriction::Min(_, Some(_)) => vec![(Approximated, QUALIFIED_MIN_REASON)],
        Restriction::Max(_, None) => vec![(Approximated, MAX_REASON)],
        Restriction::Max(_, Some(qualifier)) => {
            if counts_exactly(qualifier, datatypes) {
                vec![(Approximated, QUALIFIED_MAX_REASON)]
            } else {
                vec![(Unrepresented, QUALIFIED_MAX_CLASS_REASON)]
            }
        }
        Restriction::Exact(_, None) => vec![(Approximated, EXACT_REASON)],
        Restriction::Exact(count, Some(qualifier)) => {
            if counts_exactly(qualifier, datatypes) {
                vec![(Approximated, EXACT_REASON)]
            } else if *count == 0 {
                vec![(Unrepresented, QUALIFIED_MAX_CLASS_REASON)]
            } else {
                vec![
                    (Approximated, QUALIFIED_EXACT_LOWER_REASON),
                    (Unrepresented, QUALIFIED_MAX_CLASS_REASON),
                ]
            }
        }
    }
}

/// What one class's coverage decisions are, for classifying its inherited
/// conjuncts.
struct ConjunctContext<'c> {
    mode: SchemaSurfaceMode,
    class_iri: &'c str,
    /// The class's named supertypes, itself included.
    supertypes: &'c BTreeSet<String>,
    statuses: &'c BTreeMap<(String, String), SchemaCoverageStatus>,
    datatypes: DatatypeScope<'c>,
    /// The properties a range admits no value of (`owl:Nothing`, say).
    empty_ranged: &'c BTreeSet<String>,
}

impl ConjunctContext<'_> {
    fn status(&self, property_iri: &str) -> Option<SchemaCoverageStatus> {
        self.statuses
            .get(&(property_iri.to_owned(), self.class_iri.to_owned()))
            .copied()
    }

    /// Whether a disjunct is stated over the focus node's own properties, or
    /// the reason it is not.
    fn focus_projectable(&self, expression: &OntologyExpression) -> Result<(), &'static str> {
        match expression {
            OntologyExpression::Restriction(on, restriction) => {
                let Some(iri) = on.named() else {
                    return Err(UNION_MEMBER_REASON);
                };
                if self.status(iri) != Some(SchemaCoverageStatus::IncludedUnshaped) {
                    return Err(UNION_PROPERTY_REASON);
                }
                if restriction_outcomes(
                    restriction,
                    self.datatypes,
                    self.empty_ranged.contains(iri),
                )
                .iter()
                .any(|(outcome, _)| *outcome == SchemaExpressionOutcome::Unrepresented)
                {
                    return Err(UNION_MEMBER_REASON);
                }
                Ok(())
            }
            OntologyExpression::Union(members) | OntologyExpression::Intersection(members) => {
                members
                    .iter()
                    .try_for_each(|member| self.focus_projectable(member))
            }
            OntologyExpression::OneOf(members) if members.iter().all(ExpressionTerm::is_named) => {
                Ok(())
            }
            OntologyExpression::Complement(inner)
                if matches!(**inner, OntologyExpression::Named(_)) =>
            {
                Ok(())
            }
            OntologyExpression::Named(_) => Err(UNION_NAMED_REASON),
            _ => Err(UNION_MEMBER_REASON),
        }
    }

    /// The components one inherited conjunct reports, each flagged when the
    /// conjunct is projected on the focus node (as a class-level schema
    /// constraint rather than through a property).
    fn classify(
        &self,
        conjunct: &OntologyExpression,
        expression: &str,
    ) -> Vec<(SchemaExpressionComponent, bool)> {
        use SchemaExpressionOutcome::{Approximated, Excluded, Projected, Unrepresented};
        let restricted = match conjunct {
            OntologyExpression::Restriction(on, _) => on.named().map(str::to_owned),
            _ => None,
        };
        let component = |outcome, reason: &str| SchemaExpressionComponent {
            expression: expression.to_owned(),
            property_iri: restricted.clone(),
            outcome,
            reason: reason.to_owned(),
        };
        if self.mode == SchemaSurfaceMode::ShapedOnly {
            return vec![(component(Excluded, SHAPED_ONLY_REASON), false)];
        }
        match conjunct {
            OntologyExpression::Named(_) => vec![(component(Projected, HIERARCHY_REASON), false)],
            OntologyExpression::Restriction(on, restriction) => {
                let Some(iri) = on.named() else {
                    let reason = if matches!(on, RestrictedProperty::Many(_)) {
                        NARY_REASON
                    } else {
                        INVERSE_REASON
                    };
                    return vec![(component(Unrepresented, reason), false)];
                };
                let excluded = |reason| vec![(component(Excluded, reason), false)];
                match self.status(iri) {
                    Some(SchemaCoverageStatus::IncludedUnshaped) => restriction_outcomes(
                        restriction,
                        self.datatypes,
                        self.empty_ranged.contains(iri),
                    )
                    .into_iter()
                    .map(|(outcome, reason)| (component(outcome, reason), false))
                    .collect(),
                    Some(SchemaCoverageStatus::HasShape) => excluded(HAS_SHAPE_REASON),
                    Some(SchemaCoverageStatus::ExcludedNamespace) => excluded(NAMESPACE_REASON),
                    Some(SchemaCoverageStatus::ExcludedDomain) => {
                        excluded(UNSATISFIED_SCOPE_REASON)
                    }
                    Some(SchemaCoverageStatus::ExcludedClosedShape) => excluded(CLOSED_REASON),
                    Some(SchemaCoverageStatus::ExcludedShapedOnly) | None => {
                        excluded(SHAPED_ONLY_REASON)
                    }
                }
            }
            OntologyExpression::OneOf(members) => {
                if members.iter().all(ExpressionTerm::is_named) {
                    vec![(component(Approximated, ONE_OF_REASON), true)]
                } else {
                    vec![(component(Unrepresented, ONE_OF_ANONYMOUS_REASON), false)]
                }
            }
            // The complement of what every individual meets admits none.
            OntologyExpression::Complement(_) if conjunct.is_nothing() => {
                vec![(component(Projected, EMPTY_COMPLEMENT_REASON), false)]
            }
            OntologyExpression::Complement(inner) => {
                if matches!(**inner, OntologyExpression::Named(_)) {
                    vec![(component(Approximated, COMPLEMENT_REASON), true)]
                } else {
                    vec![(
                        component(Unrepresented, COMPLEMENT_EXPRESSION_REASON),
                        false,
                    )]
                }
            }
            OntologyExpression::Union(members) => {
                let no_anonymous = AnonymousSupers::default();
                if members.iter().any(|member| {
                    member.is_named_skeleton()
                        && member.matches_class(self.supertypes, &no_anonymous)
                }) {
                    return vec![(component(Projected, UNION_ENTAILED_REASON), false)];
                }
                match members
                    .iter()
                    .try_for_each(|member| self.focus_projectable(member))
                {
                    Ok(()) => vec![(component(Approximated, UNION_REASON), true)],
                    Err(reason) => vec![(component(Unrepresented, reason), false)],
                }
            }
            OntologyExpression::Intersection(members) => members
                .iter()
                .flat_map(|member| self.classify(member, &member.canonical()))
                .collect(),
            OntologyExpression::DatatypeRestriction(..)
            | OntologyExpression::DatatypeComplement(_) => {
                vec![(component(Unrepresented, DATA_RANGE_REASON), false)]
            }
        }
    }
}

/// Add each anonymous datatype definition to the manifest as an axiom whose
/// one component is the defining data range.
fn with_axiom_level_components(
    mut report: SchemaClassExpressionReport,
    axioms: &[AxiomLevel],
) -> SchemaClassExpressionReport {
    if axioms.is_empty() {
        return report;
    }
    // One axiom row per provenance: an axiom-level component joins the row
    // its provenance already has.
    let mut rows: BTreeMap<SchemaCoverageProvenance, SchemaClassExpressionAxiom> = report
        .axioms
        .drain(..)
        .map(|axiom| (axiom.provenance.clone(), axiom))
        .collect();
    for (provenance, components) in axioms {
        let row = rows
            .entry(provenance.clone())
            .or_insert_with(|| SchemaClassExpressionAxiom {
                provenance: provenance.clone(),
                components: Vec::new(),
                classes: Vec::new(),
            });
        row.components.extend(
            components
                .iter()
                .map(|component| in_mode(report.mode, component.clone())),
        );
        row.components.sort();
        row.components.dedup();
    }
    report.axioms = rows.into_values().collect();
    report
}

/// A component as `mode` carries it: shaped-only mode projects no ontology
/// axiom, so what would be projected or approximated is excluded there.
fn in_mode(
    mode: SchemaSurfaceMode,
    mut component: SchemaExpressionComponent,
) -> SchemaExpressionComponent {
    if mode == SchemaSurfaceMode::ShapedOnly
        && matches!(
            component.outcome,
            SchemaExpressionOutcome::Projected | SchemaExpressionOutcome::Approximated
        )
    {
        component.outcome = SchemaExpressionOutcome::Excluded;
        SHAPED_ONLY_REASON.clone_into(&mut component.reason);
    }
    component
}

/// The most fragments one fragment reaches through its chain of references.
/// A validator follows the chain at one instance location, and bounds it (the
/// purrdf-jsonschema validator stops past 250), so a hierarchy deeper than this
/// restarts the chain with a fragment that states its ancestors' restrictions
/// itself.
pub(crate) const MAX_FRAGMENT_CHAIN: usize = 64;

/// Keep every fragment's chain of references at most [`MAX_FRAGMENT_CHAIN`]
/// long. Visiting owners shallowest first, a fragment whose chain would grow
/// past the bound states the distinct restrictions (or disjunctions) of every
/// fragment it reaches, and references none. In a subclass chain, one
/// fragment in every [`MAX_FRAGMENT_CHAIN`] + 1 states the distinct
/// restrictions above it; the others reference their parent as before.
fn bound_fragment_chains(
    fragments: &mut Fragments,
    class_facts: &BTreeMap<&str, ClassExpressionFacts<'_>>,
) {
    let mut shallowest_first: Vec<(String, Option<String>)> = fragments.keys().cloned().collect();
    // A fragment's parents are strict ancestors of its owner, with fewer
    // ancestors of their own, so they come first.
    shallowest_first.sort_by_cached_key(|(owner, _)| {
        class_facts
            .get(owner.as_str())
            .map_or(0, |facts| facts.ancestors.len())
    });
    let mut chain: BTreeMap<(String, Option<String>), usize> = BTreeMap::new();
    for key in shallowest_first {
        let slot = &key.1;
        let length = 1 + fragments[&key]
            .parents
            .iter()
            .filter_map(|parent| chain.get(&(parent.clone(), slot.clone())).copied())
            .max()
            .unwrap_or(0);
        if length <= MAX_FRAGMENT_CHAIN {
            chain.insert(key, length);
            continue;
        }
        let mut restrictions: BTreeSet<Restriction> = BTreeSet::new();
        let mut disjunctions: BTreeSet<OntologyExpression> = BTreeSet::new();
        let mut reached: BTreeSet<String> = BTreeSet::new();
        let mut pending = vec![key.0.clone()];
        while let Some(owner) = pending.pop() {
            if !reached.insert(owner.clone()) {
                continue;
            }
            if let Some(fragment) = fragments.get(&(owner, slot.clone())) {
                restrictions.extend(fragment.restrictions.iter().cloned());
                disjunctions.extend(fragment.disjunctions.iter().cloned());
                pending.extend(fragment.parents.iter().cloned());
            }
        }
        if let Some(fragment) = fragments.get_mut(&key) {
            fragment.restrictions = restrictions.into_iter().collect();
            fragment.disjunctions = disjunctions.into_iter().collect();
            fragment.parents.clear();
        }
        chain.insert(key, 1);
    }
}

/// What the class-expression manifest is built from.
struct ReportInputs<'r, 'a> {
    mode: SchemaSurfaceMode,
    class_axioms: &'r [ClassAxiom],
    class_facts: &'r BTreeMap<&'a str, ClassExpressionFacts<'a>>,
    statuses: &'r BTreeMap<(String, String), SchemaCoverageStatus>,
    supertypes: &'r BTreeMap<String, BTreeSet<String>>,
    datatypes: DatatypeScope<'r>,
    infos: &'r BTreeMap<usize, ConjunctInfo>,
    empty_ranged: &'r BTreeSet<String>,
}

type Fragments = BTreeMap<(String, Option<String>), Fragment>;

/// Classify what each class owns, and each inherited restriction whose
/// outcome on the class differs from its owner's; route the class-level
/// projections onto the surface; build the fragments the classes reference;
/// and assemble the manifest. A class that inherits a component with its
/// owner's outcome has no row of its own for it: its row is its owner's,
/// reached through the class hierarchy, so the manifest grows with the
/// restrictions rather than with the depth.
#[allow(
    clippy::too_many_lines,
    reason = "one pass over every class's owned and inherited conjuncts"
)]
fn class_expression_report(
    inputs: &ReportInputs<'_, '_>,
    classes: &mut BTreeMap<String, SurfaceClass>,
) -> Result<(SchemaClassExpressionReport, Fragments), SchemaCompileError> {
    let ReportInputs {
        mode,
        class_axioms,
        class_facts,
        statuses,
        supertypes,
        datatypes,
        infos,
        empty_ranged,
    } = *inputs;
    let no_supertypes = BTreeSet::new();
    let mut per_axiom: Vec<BTreeMap<&str, BTreeSet<SchemaExpressionComponent>>> =
        vec![BTreeMap::new(); class_axioms.len()];
    let mut projected_disjunctions: BTreeMap<&str, Vec<OntologyExpression>> = BTreeMap::new();
    // The classes that state their disjunctions on their own definition
    // rather than through their owners' fragments.
    let mut inline_disjunctions: BTreeSet<&str> = BTreeSet::new();
    let mut cells = 0_usize;
    // The classes owning each inherited conjunct, in class order, so that a
    // class finds its first owning ancestor without scanning its ancestors.
    let mut owners_of: BTreeMap<(usize, &OntologyExpression), Vec<&str>> = BTreeMap::new();
    for (&class_iri, facts) in class_facts {
        for &entry in &facts.owned {
            owners_of.entry(entry).or_default().push(class_iri);
        }
    }
    let owner_of = |facts: &ClassExpressionFacts<'_>, axiom: usize, conjunct| {
        owners_of.get(&(axiom, conjunct)).and_then(|owners| {
            owners
                .iter()
                .copied()
                .find(|owner| facts.ancestors.contains(owner))
        })
    };
    for (&class_iri, facts) in class_facts {
        let context = ConjunctContext {
            mode,
            class_iri,
            supertypes: supertypes.get(class_iri).unwrap_or(&no_supertypes),
            statuses,
            datatypes,
            empty_ranged,
        };
        let mut focus: BTreeSet<OntologyExpression> = BTreeSet::new();
        let mut unrepresented: BTreeSet<String> = BTreeSet::new();
        // Whether an inherited disjunction classifies on this class otherwise
        // than on its owner, so that the owner's fragment cannot stand for it.
        let mut divergent = false;
        for &(axiom, conjunct) in &facts.entries {
            let owned = facts.owned.contains(&(axiom, conjunct));
            let record = owned
                || match conjunct {
                    // A disjunction the class's own hierarchy entails, though
                    // its owner's does not, differs from the owner's outcome.
                    OntologyExpression::Union(_) => {
                        owner_of(facts, axiom, conjunct).is_none_or(|owner| {
                            let owner_context = ConjunctContext {
                                mode,
                                class_iri: owner,
                                supertypes: supertypes.get(owner).unwrap_or(&no_supertypes),
                                statuses,
                                datatypes,
                                empty_ranged,
                            };
                            let outcomes = |components: Vec<(SchemaExpressionComponent, bool)>| {
                                components
                                    .into_iter()
                                    .map(|(component, _)| (component.outcome, component.reason))
                                    .collect::<Vec<_>>()
                            };
                            outcomes(context.classify(conjunct, ""))
                                != outcomes(owner_context.classify(conjunct, ""))
                        })
                    }
                    OntologyExpression::Restriction(on, _) => on.named().is_some_and(|property| {
                        let key = (property.to_owned(), class_iri.to_owned());
                        owner_of(facts, axiom, conjunct).is_none_or(|owner| {
                            statuses.get(&key)
                                != statuses.get(&(property.to_owned(), owner.to_owned()))
                        })
                    }),
                    _ => false,
                };
            if record && !owned && matches!(conjunct, OntologyExpression::Union(_)) {
                divergent = true;
            }
            let inline_focus = matches!(
                conjunct,
                OntologyExpression::OneOf(_) | OntologyExpression::Complement(_)
            );
            if !record && !inline_focus {
                continue;
            }
            let expression = infos
                .get(&std::ptr::from_ref(conjunct).addr())
                .map_or_else(|| conjunct.canonical(), |info| info.canonical.clone());
            for (component, on_focus) in context.classify(conjunct, &expression) {
                if on_focus {
                    if inline_focus {
                        focus.insert(conjunct.clone());
                    } else if owned {
                        projected_disjunctions
                            .entry(class_iri)
                            .or_default()
                            .push(conjunct.clone());
                    }
                }
                if !record {
                    continue;
                }
                if component.outcome == SchemaExpressionOutcome::Unrepresented {
                    unrepresented.insert(format!("{}: {}", component.expression, component.reason));
                }
                cells = input_count("class-expression coverage cells", cells.checked_add(1))?;
                per_axiom[axiom]
                    .entry(class_iri)
                    .or_default()
                    .insert(component);
            }
        }
        if divergent {
            // A fragment reference would enforce an inherited disjunction the
            // class reports differently (one a direct or closed SHACL shape
            // owns a property of, say), or omit one it projects although its
            // owner cannot. The class states its own disjunctions instead:
            // exactly those it projects on its focus node.
            inline_disjunctions.insert(class_iri);
            for &(_, conjunct) in &facts.entries {
                if matches!(conjunct, OntologyExpression::Union(_))
                    && context
                        .classify(conjunct, "")
                        .iter()
                        .any(|&(_, on_focus)| on_focus)
                {
                    focus.insert(conjunct.clone());
                }
            }
        }
        if let Some(class) = classes.get_mut(class_iri) {
            class.focus = focus.into_iter().collect();
            class.unrepresented = unrepresented.into_iter().collect();
        }
    }

    // The fragments each owner holds, each referencing the nearest owning
    // ancestors for the same slot.
    let mut fragments: Fragments = BTreeMap::new();
    for (&class_iri, facts) in class_facts {
        for (&property, owned) in &facts.owned_restrictions {
            let candidates: Vec<&str> = facts
                .ancestors
                .iter()
                .copied()
                .filter(|ancestor| {
                    class_facts
                        .get(ancestor)
                        .is_some_and(|facts| facts.owned_restrictions.contains_key(property))
                })
                .collect();
            let mut restrictions: Vec<Restriction> = owned
                .iter()
                .map(|&(_, restriction)| restriction.clone())
                .collect();
            restrictions.sort();
            restrictions.dedup();
            fragments.insert(
                (class_iri.to_owned(), Some(property.to_owned())),
                Fragment {
                    restrictions,
                    disjunctions: Vec::new(),
                    parents: nearest(&candidates, class_facts)
                        .into_iter()
                        .map(str::to_owned)
                        .collect(),
                },
            );
        }
        let candidates: Vec<&str> = std::iter::once(class_iri)
            .chain(facts.ancestors.iter().copied())
            .filter(|owner| projected_disjunctions.contains_key(owner))
            .collect();
        if inline_disjunctions.contains(class_iri) {
            continue;
        }
        if let Some(class) = classes.get_mut(class_iri) {
            class.disjunction_owners = nearest(&candidates, class_facts)
                .into_iter()
                .map(str::to_owned)
                .collect();
        }
    }
    for (&class_iri, disjunctions) in &projected_disjunctions {
        let candidates: Vec<&str> = class_facts.get(class_iri).map_or_else(Vec::new, |facts| {
            facts
                .ancestors
                .iter()
                .copied()
                .filter(|ancestor| projected_disjunctions.contains_key(ancestor))
                .collect()
        });
        let mut disjunctions = disjunctions.clone();
        disjunctions.sort();
        disjunctions.dedup();
        fragments.insert(
            (class_iri.to_owned(), None),
            Fragment {
                restrictions: Vec::new(),
                disjunctions,
                parents: nearest(&candidates, class_facts)
                    .into_iter()
                    .map(str::to_owned)
                    .collect(),
            },
        );
    }

    bound_fragment_chains(&mut fragments, class_facts);

    let mut axioms: BTreeMap<SchemaCoverageProvenance, SchemaClassExpressionAxiom> =
        BTreeMap::new();
    for (axiom, rows) in class_axioms.iter().zip(per_axiom) {
        let entry =
            axioms
                .entry(axiom.provenance.clone())
                .or_insert_with(|| SchemaClassExpressionAxiom {
                    provenance: axiom.provenance.clone(),
                    components: Vec::new(),
                    classes: Vec::new(),
                });
        entry.components.extend(
            axiom
                .uncarried
                .iter()
                .map(|component| in_mode(mode, component.clone())),
        );
        for (class_iri, components) in rows {
            entry.classes.push(SchemaClassExpressionCoverage {
                class_iri: class_iri.to_owned(),
                components: components.into_iter().collect(),
            });
        }
    }
    let mut axioms: Vec<SchemaClassExpressionAxiom> = axioms.into_values().collect();
    for axiom in &mut axioms {
        axiom.components.sort();
        axiom.components.dedup();
        axiom
            .classes
            .sort_by(|left, right| left.class_iri.cmp(&right.class_iri));
        let mut merged: Vec<SchemaClassExpressionCoverage> =
            Vec::with_capacity(axiom.classes.len());
        for class in std::mem::take(&mut axiom.classes) {
            match merged.last_mut() {
                Some(last) if last.class_iri == class.class_iri => {
                    last.components.extend(class.components);
                    last.components.sort();
                    last.components.dedup();
                }
                _ => merged.push(class),
            }
        }
        axiom.classes = merged;
        if axiom.classes.is_empty() && axiom.components.is_empty() {
            axiom.components.push(SchemaExpressionComponent {
                expression: axiom.provenance.object.clone(),
                property_iri: None,
                outcome: SchemaExpressionOutcome::Excluded,
                reason: UNCARRIED_REASON.to_owned(),
            });
        }
    }
    Ok((SchemaClassExpressionReport { mode, axioms }, fragments))
}
