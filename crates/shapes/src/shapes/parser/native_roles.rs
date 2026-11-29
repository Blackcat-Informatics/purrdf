// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Replay admission for native roles whose availability changes by profile.

use std::sync::Arc;

use purrdf_rdf::FastSet;

use crate::PreparationRefusal;
use crate::expression::CustomFnKind;
use crate::model::{rdf, sh};
use crate::profile::ShaclProfile;
use crate::rules::{Rule, RuleGraph};
use crate::shapes::{Constraint, ModelOwner, Parser, Shapes, Target};
use crate::term::Term;

use super::shacl_instance::ShaclInstances;

type Roles = FastSet<(Term, &'static str)>;

impl Parser<'_> {
    /// Replaying source occurrence evidence does not recompile the model. Refuse
    /// either direction of a role mismatch before the retained model can run.
    pub(in crate::shapes) fn admit_native_replay(
        &self,
        source: &Shapes,
        retained_owner: &ModelOwner,
        retained_rules: &RuleGraph,
    ) -> Result<(), PreparationRefusal> {
        let templates: FastSet<Term> = self.declared_rule_templates().into_iter().collect();
        let mut instances = ShaclInstances::new(self.data, ShaclProfile::LEGACY);
        let mut collect = |owner: &ModelOwner, graph: &RuleGraph| {
            let mut roles = Roles::default();
            for shape in owner.definitions() {
                for target in &shape.targets {
                    match target {
                        Target::Where(_) => record(&mut roles, &shape.id, sh::TARGET_WHERE),
                        Target::ImplicitClass(_)
                            if crate::data::resolve_id(self.data, &shape.id)
                                .is_some_and(|id| instances.is_shape_class(id)) =>
                        {
                            record(&mut roles, &shape.id, sh::SHAPE_CLASS);
                        }
                        _ => {}
                    }
                }
                record_constraints(&mut roles, &shape.id, &shape.constraints);
                for property in &shape.property_shapes {
                    if property.values.is_some() {
                        record(&mut roles, &property.id, sh::VALUES);
                    }
                    if property.reification_required {
                        record(&mut roles, &property.id, sh::REIFICATION_REQUIRED);
                    }
                    if !property.reifier_shapes.is_empty() {
                        record(&mut roles, &property.id, sh::REIFIER_SHAPE);
                    }
                    record_constraints(&mut roles, &property.id, &property.constraints);
                }
                for attached in &shape.rules {
                    self.record_native_rule_roles(&mut roles, attached, &templates);
                }
            }
            for global in &graph.global_rules {
                self.record_native_rule_roles(&mut roles, global, &templates);
            }
            for set in &graph.rule_sets {
                roles.insert((Term::NamedNode(set.id.clone()), sh::RULE_SET));
            }
            for function in &owner.functions {
                let class = match function.kind {
                    CustomFnKind::ListParameter => sh::LIST_PARAMETER_EXPRESSION_FUNCTION,
                    CustomFnKind::NamedParameter => sh::NAMED_PARAMETER_EXPRESSION_FUNCTION,
                };
                roles.insert((Term::NamedNode(function.iri.clone()), class));
            }
            // Source replay governs authored RDF roles, not independent AST a
            // caller assembled with the same public constraint constructors.
            roles.retain(|(node, term)| match *term {
                sh::SHAPE_CLASS | sh::SPARQL_RULE_TEMPLATE => true,
                sh::RULE_SET => crate::data::resolve_id(self.data, node).is_some_and(|id| {
                    instances.is_instance(id, self.data.term_id_by_iri(sh::RULE_SET))
                }),
                sh::LIST_PARAMETER_EXPRESSION_FUNCTION
                | sh::NAMED_PARAMETER_EXPRESSION_FUNCTION => self.has_type(node, term),
                _ => self.first_object_of(node, term).is_some(),
            });
            roles
        };
        let desired = collect(&source.owner, &source.rules);
        let retained = collect(retained_owner, retained_rules);
        if let Some((node, term)) = desired.symmetric_difference(&retained).min_by(
            |(left, left_role), (right, right_role)| {
                crate::term::canonical_cmp(left, right).then(left_role.cmp(right_role))
            },
        ) {
            return Err(PreparationRefusal::IncompatibleNativeRole {
                profile: self.profile,
                node: Arc::new(node.clone()),
                term,
            });
        }
        Ok(())
    }

    fn record_native_rule_roles(&self, roles: &mut Roles, rule: &Rule, templates: &FastSet<Term>) {
        for (active, role) in [
            (rule.layer.is_some(), sh::LAYER),
            (rule.run_once, sh::RUN_ONCE),
            (!rule.processors.is_empty(), sh::RULE_PROCESSOR),
            (!rule.expected_predicates.is_empty(), sh::EXPECTED_PREDICATE),
            (
                !templates.is_empty()
                    && self
                        .objects_of(&rule.id, rdf::TYPE)
                        .iter()
                        .any(|ty| templates.contains(ty)),
                sh::SPARQL_RULE_TEMPLATE,
            ),
        ] {
            if active {
                record(roles, &rule.id, role);
            }
        }
    }
}

fn record(roles: &mut Roles, node: &Term, term: &'static str) {
    roles.insert((node.clone(), term));
}

fn record_constraints(roles: &mut Roles, id: &Term, constraints: &[Constraint]) {
    for constraint in constraints {
        let role = match constraint {
            Constraint::MemberShape(_) => sh::MEMBER_SHAPE,
            Constraint::MinListLength(_) => sh::MIN_LIST_LENGTH,
            Constraint::MaxListLength(_) => sh::MAX_LIST_LENGTH,
            Constraint::UniqueMembers(_) => sh::UNIQUE_MEMBERS,
            Constraint::RootClass(_) => sh::ROOT_CLASS,
            Constraint::SingleLine(_) => sh::SINGLE_LINE,
            Constraint::SomeValue(_) => sh::SOME_VALUE,
            Constraint::SubsetOf(_) => sh::SUBSET_OF,
            Constraint::UniqueValuesFor { .. } => sh::UNIQUE_VALUES_FOR,
            Constraint::NodeByExpression { .. } => sh::NODE_BY_EXPRESSION,
            _ => continue,
        };
        record(roles, id, role);
    }
}
