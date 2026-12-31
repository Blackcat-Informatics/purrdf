// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The answer restriction of the SPARQL entailment regimes, over a closure.
//!
//! A closure may hold blank nodes that its rules created. The regimes let such a node
//! witness a match and do not let a variable of a basic graph pattern bind to it: a
//! solution maps each variable to a term of the scoping graph or of the vocabulary. The
//! restriction is applied to the solutions of each basic graph pattern, before a join, a
//! projection or an aggregate reads them, and the closure keeps every triple.
//!
//! A blank node of the *query* is no variable, so it may still match a created node. A
//! solution that is kept keeps its multiplicity.

use std::collections::BTreeSet;
use std::sync::Arc;

use purrdf_core::{RdfDataset, TermValue};
use purrdf_sparql_algebra::{
    Expression, Flow, Function, GraphPattern, NamedNode, NodeRef, Query, SparqlParser, Variable,
    Visit, walk_pre_post,
};
use purrdf_sparql_eval::{Arity, UserFunctionRegistry, Volatility};

use crate::manifest::SparqlTestCase;
use crate::run::{self, RunFailure, RunOutcome};

/// The harness function that holds for a term a variable may bind to.
const IN_SCOPE: &str = "http://example.org/entailment/inScope";

/// Every blank node that `data` holds in a quad, a triple term, a reifier or an annotation.
/// A graph name is not collected: the answer restriction concerns the terms a pattern binds.
///
/// A reifier and an annotation are held apart from the quads, so their terms are read from
/// their own tables: a blank node that occurs only there is in scope too.
#[must_use]
pub fn blank_nodes(data: &RdfDataset) -> BTreeSet<TermValue> {
    let mut found = BTreeSet::new();
    for quad in data.quads() {
        collect_blank_nodes(&data.term_value(quad.s), &mut found);
        collect_blank_nodes(&data.term_value(quad.o), &mut found);
    }
    for (reifier, triple) in data.reifiers() {
        collect_blank_nodes(&data.term_value(reifier), &mut found);
        collect_blank_nodes(&data.term_value(triple), &mut found);
    }
    for (reifier, predicate, object) in data.annotations() {
        collect_blank_nodes(&data.term_value(reifier), &mut found);
        collect_blank_nodes(&data.term_value(predicate), &mut found);
        collect_blank_nodes(&data.term_value(object), &mut found);
    }
    found
}

/// Adds the blank nodes of `value` to `found`, descending into every triple term it holds.
fn collect_blank_nodes(value: &TermValue, found: &mut BTreeSet<TermValue>) {
    let mut pending = vec![value];
    while let Some(term) = pending.pop() {
        match term {
            TermValue::Triple { s, p, o } => pending.extend([&**s, &**p, &**o]),
            blank if blank.is_blank() => {
                found.insert(blank.clone());
            }
            _ => {}
        }
    }
}

/// Evaluate `case` over `closure`, where a variable of a basic graph pattern binds to no
/// blank node outside `scope`.
///
/// `scope` names its nodes as `closure` does.
///
/// # Errors
///
/// A [`RunFailure`] when the query does not parse, holds a form this rewrite does not
/// cover, or is refused by the engine.
pub fn evaluate_in_scope(
    case: &SparqlTestCase,
    query_text: &str,
    closure: &Arc<RdfDataset>,
    scope: &Arc<BTreeSet<TermValue>>,
) -> Result<RunOutcome, RunFailure> {
    let failed = |why: String| RunFailure::evaluation(format!("{}: {why}", case.iri));
    let mut query = SparqlParser::new()
        .with_base_iri(case.base.clone())
        .parse_query_with(query_text, &run::query_eval_parser_options())
        .map_err(|error| failed(error.to_string()))?;
    let (Query::Select { pattern, .. }
    | Query::Construct { pattern, .. }
    | Query::Describe { pattern, .. }
    | Query::Ask { pattern, .. }) = &mut query;
    restrict(pattern).map_err(failed)?;

    let mut functions = UserFunctionRegistry::default();
    let scope = Arc::clone(scope);
    functions.register_native(
        IN_SCOPE,
        Arity::Exact(1),
        Volatility::Stable,
        Arc::new(move |args| {
            let kept = args.iter().all(|term| in_scope(term, &scope));
            Ok(Some(TermValue::boolean(kept)))
        }),
    );
    let engine = run::query_eval_engine();
    let env = run::query_eval_env(case).map_err(failed)?;
    let functions = engine
        .bind_functions(functions, &env)
        .map_err(|error| failed(error.to_string()))?;
    let options = run::query_eval_options(case, &env).with_functions(&functions);
    let result = engine
        .prepare_algebra(query, &options)
        .and_then(|prepared| engine.query_prepared(closure, &prepared, &[], &options))
        .map_err(|error| failed(error.to_string()))?;
    Ok(RunOutcome::Eval {
        result,
        ordered: run::query_eval_is_ordered(query_text),
    })
}

/// Whether every blank node of `term` is in `scope`.
fn in_scope(term: &TermValue, scope: &BTreeSet<TermValue>) -> bool {
    let mut terms = vec![term];
    while let Some(term) = terms.pop() {
        match term {
            TermValue::Blank { .. } if !scope.contains(term) => return false,
            TermValue::Triple { s, p, o } => terms.extend([&**s, &**p, &**o]),
            _ => {}
        }
    }
    true
}

/// The variables of a basic graph pattern.
fn variables(pattern: &GraphPattern) -> BTreeSet<Variable> {
    let mut found = BTreeSet::new();
    walk_pre_post(NodeRef::Pattern(pattern), |visit, node| {
        if visit == Visit::Enter {
            node.for_each_variable(|variable| {
                found.insert(variable.clone());
            });
        }
        Flow::Descend
    });
    found
}

/// Put the restriction around every basic graph pattern of `root`.
///
/// A property path, inline data and a `BIND` keep their form: the regimes define only the
/// matching of basic graph patterns.
fn restrict(root: &mut GraphPattern) -> Result<(), String> {
    let mut exists = false;
    walk_pre_post(NodeRef::Pattern(root), |visit, node| {
        if visit == Visit::Enter && matches!(node, NodeRef::Expr(Expression::Exists(_))) {
            exists = true;
            return Flow::Stop;
        }
        Flow::Descend
    });
    if exists {
        return Err("the scope restriction does not cover EXISTS".to_owned());
    }
    let mut patterns = vec![root];
    while let Some(pattern) = patterns.pop() {
        match pattern {
            GraphPattern::Bgp { .. } => {
                let variables = variables(pattern);
                if variables.is_empty() {
                    continue;
                }
                let tests = variables.into_iter().map(|variable| {
                    Expression::FunctionCall(
                        Function::Custom(NamedNode::new_unchecked(IN_SCOPE)),
                        [Expression::Variable(variable)].into(),
                    )
                });
                for expr in tests {
                    let inner = std::mem::replace(
                        pattern,
                        GraphPattern::Bgp {
                            patterns: Vec::new(),
                        },
                    );
                    *pattern = GraphPattern::Filter {
                        expr,
                        inner: inner.into(),
                    };
                }
            }
            GraphPattern::Path { .. } | GraphPattern::Values { .. } => {}
            GraphPattern::Join { left, right }
            | GraphPattern::LeftJoin { left, right, .. }
            | GraphPattern::Lateral { left, right }
            | GraphPattern::Minus { left, right } => patterns.extend([&mut **left, &mut **right]),
            GraphPattern::Union { arms } => patterns.extend(arms.iter_mut()),
            GraphPattern::Filter { inner, .. }
            | GraphPattern::Graph { inner, .. }
            | GraphPattern::Extend { inner, .. }
            | GraphPattern::OrderBy { inner, .. }
            | GraphPattern::Project { inner, .. }
            | GraphPattern::ProjectStar { inner, .. }
            | GraphPattern::Distinct { inner }
            | GraphPattern::Reduced { inner }
            | GraphPattern::Slice { inner, .. }
            | GraphPattern::Group { inner, .. } => patterns.push(&mut **inner),
            _ => return Err("the scope restriction does not cover this pattern".to_owned()),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::blank_nodes;

    /// Counts the blank nodes in scope for a Turtle document.
    fn scope_size(turtle: &[u8]) -> usize {
        let data = purrdf::parse_dataset(turtle, "text/turtle", None).unwrap();
        let scope = blank_nodes(&data);
        assert!(scope.iter().all(purrdf_core::TermValue::is_blank));
        scope.len()
    }

    /// A blank node inside a triple term, one that is only an annotation's object, and the
    /// reifier an annotation creates are all in scope.
    #[test]
    fn blank_nodes_include_triple_term_members_and_annotation_terms() {
        let turtle = b"<http://example.org/s> <http://example.org/p> \
            <<( _:inside <http://example.org/q> <http://example.org/o> )>> .\n\
            <http://example.org/s> <http://example.org/p2> <http://example.org/o2> \
            {| <http://example.org/a> _:annotated |} .\n";
        // The two labelled blank nodes, plus the reifier that the annotation creates.
        assert_eq!(scope_size(turtle), 3);
    }

    /// A reifier that occurs in no quad is in scope too, next to the blank node in its triple
    /// term. A document with no blank node has an empty scope.
    #[test]
    fn a_bare_reifier_is_in_scope_and_a_ground_document_is_empty() {
        let bare = b"<< _:x <http://example.org/q> <http://example.org/o> ~ _:r >> .\n";
        assert_eq!(scope_size(bare), 2);
        let ground = b"<http://example.org/s> <http://example.org/p> <http://example.org/o> .\n";
        assert_eq!(scope_size(ground), 0);
    }
}
