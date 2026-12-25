// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Pure SPARQL evaluation helpers for SHACL-AF, over the native engine.
//!
//! [`eval_target`] runs a `sh:SPARQLTarget` SELECT query and returns the bound
//! `?this` focus nodes. [`eval_sparql_constraint`] runs a `sh:SPARQLConstraint`
//! SELECT query with `$this`/`?this` pre-bound to the focus node and maps each
//! solution row to a [`ValidationResult`].
//!
//! Both run the [`NativeSparqlEngine`] over the borrowed `Arc<RdfDataset>` — there is
//! no materialized `Store`. Focus-node substitution
//! uses [`Prebinding`] — the borrowed-name
//! pre-binding list the evaluator's interned entry points take, so a validation
//! does not re-allocate the shape's variable names once per focus node.

pub(crate) mod coordinates;
mod operation;

pub(crate) use operation::QuerySite;
pub use operation::{OperationError, SyntaxError};

use std::cell::RefCell;
use std::marker::PhantomData;
use std::rc::Rc;
use std::sync::{Arc, LazyLock};

use ::purrdf_rdf::TermValue;
use ::purrdf_rdf::{DatasetView, FastMap, RdfDataset};
use purrdf_sparql_algebra::ParserOptions;
use purrdf_sparql_eval::{
    AggregateRegistry, BoundFunctionRegistry, ExtensionEnv, GovernorState, GraphResolver,
    InternedGoverned, InternedOutcome, InternedRequest, InternedSolutions, NativeSparqlEngine,
    Prebinding, PreparedExecution, PropertyFunctionRegistry, QueryOptions, ServiceResolver,
    StopCause, ValueAggregate, fold_values, order_values,
};

use crate::report::{Severity, ValidationResult};
use crate::term::{Literal, NamedNode, Term, term_value_into_native};

// ── Public API ────────────────────────────────────────────────────────────────

/// Execute a SHACL-AF `sh:SPARQLTarget` SELECT query against `dataset`.
///
/// The query **must** be a SELECT that binds `?this` in every solution row; any
/// other query form or a missing `?this` binding is a hard error.
///
/// `substitutions` pre-binds SPARQL variables (used for `sh:SPARQLTargetType`
/// parameter values). Each `(var_name, term)` pair is bound to `?var_name`.
///
/// The returned [`Vec<Term>`] is deduplicated and sorted by string representation
/// so the focus-node set is deterministic across runs.
///
/// # Errors
///
/// Returns `Err(String)` if execution fails, if the result is not a SELECT
/// (`Boolean` / `Graph` are rejected), or if any solution row has no `?this`
/// binding.
pub fn eval_target(
    dataset: &Arc<RdfDataset>,
    select: &str,
    substitutions: &[(String, Term)],
) -> Result<Vec<Term>, crate::error::ShapesError> {
    eval_target_view(dataset, select, substitutions)
}

/// Internal view-generic implementation of [`eval_target`].
pub(crate) fn eval_target_view<
    D: DatasetView<ReadError = std::convert::Infallible> + Sync + FocusGraphSource,
>(
    dataset: &D,
    select: &str,
    substitutions: &[(String, Term)],
) -> Result<Vec<Term>, crate::error::ShapesError> {
    eval_target_with_invocation_view(
        dataset,
        select,
        substitutions,
        crate::query_law::Invocation::without_parameters(
            crate::profile::QueryPurpose::SelectTarget,
        ),
    )
}

/// Execute the target role acquired from its exact shapes-source occurrence.
pub(crate) fn eval_target_with_invocation_view<
    D: DatasetView<ReadError = std::convert::Infallible> + Sync + FocusGraphSource,
>(
    dataset: &D,
    select: &str,
    substitutions: &[(String, Term)],
    invocation: crate::query_law::Invocation<'_>,
) -> Result<Vec<Term>, crate::error::ShapesError> {
    // The NAME borrows: a target's variable names are text out of the shapes
    // graph, already allocated there, and identical on every evaluation.
    let subs: Vec<Prebinding<'_>> = substitutions
        .iter()
        .map(|(name, term)| Prebinding {
            variable: name.as_str(),
            value: term.to_term_value(),
        })
        .collect();
    let mut nodes = run_select_generic_view(dataset, select, &subs, &[], invocation, |solutions| {
        let this_index = solutions.column("this");
        let mut nodes: Vec<Term> = Vec::with_capacity(solutions.len());
        for row in solutions.rows() {
            match this_index.and_then(|i| solutions.cell(row, i)) {
                Some(value) => nodes.push(term_value_into_native(value)),
                // Unprefixed: the `SPARQLTarget ` prefix is added by the one
                // `map_err` below, so both the engine's errors and this one are
                // spelled the same way for a reader.
                None => {
                    return Err("query produced a solution row with no ?this binding".to_owned());
                }
            }
        }
        Ok(nodes)
    })
    .map_err(|error| error.context("SPARQLTarget "))?;

    crate::term::sort_terms_canonical(&mut nodes);
    nodes.dedup();
    Ok(nodes)
}

/// Answer a SPARQL-based target's `sh:ask` for one node (SHACL Advanced Features
/// §3.1): the ASK runs with `$this` pre-bound to `focus`, under the SHACL-SPARQL
/// pre-binding rules, and its boolean is whether `focus` is in the target.
///
/// # Errors
///
/// Returns `Err(String)` if execution fails or the query is not an ASK.
pub(crate) fn eval_target_ask_view<
    D: DatasetView<ReadError = std::convert::Infallible> + Sync + FocusGraphSource,
>(
    dataset: &D,
    ask: &str,
    focus: &Term,
) -> Result<bool, crate::error::ShapesError> {
    let subs = [Prebinding {
        variable: "this",
        value: focus.to_term_value(),
    }];
    run_ask_with_shacl_prebinding_view(
        dataset,
        ask,
        &subs,
        crate::query_law::Invocation::without_parameters(crate::profile::QueryPurpose::AskTarget),
    )
}

/// Execute a SHACL-SPARQL constraint SELECT query for a single focus node,
/// mapping each solution row to a [`ValidationResult`].
///
/// `$this` is pre-bound to `focus`, and when known `$shapesGraph` and
/// `$currentShape` are pre-bound to `shapes_graph_iri` and `current_shape`, before
/// the query is run through the SHACL-specific pre-binding rewrite. Each solution
/// row produces exactly one result:
///
/// | SPARQL binding | `ValidationResult` field |
/// |---|---|
/// | `?path` | `result_path` (optional) |
/// | `?value` | `value` (optional) |
///
/// `component`, `source_shape` and `severity` are taken from the caller and are the
/// same for every row. `message` is taken from the caller but is rendered PER ROW:
/// SHACL-SPARQL §5.3.3 substitutes `{?var}`/`{$var}` templates from the solution's
/// own variable bindings, so two rows of the same constraint carry different text.
/// A placeholder naming a variable the solution does not bind is left verbatim.
///
/// Results are returned in solution order; the caller (engine) sorts the final
/// report deterministically.
///
/// # Errors
///
/// Returns `Err(String)` if execution fails or if the result is not a SELECT.
#[allow(clippy::too_many_arguments)] // Signature mirrors the SHACL-SPARQL parameter set.
pub fn eval_sparql_constraint(
    dataset: &Arc<RdfDataset>,
    focus: &Term,
    select: &str,
    component: &NamedNode,
    source_shape: &Term,
    severity: &Severity,
    messages: &[Literal],
    annotations: &[crate::shapes::ResultAnnotation],
    shapes_graph_iri: Option<&str>,
    current_shape: Option<&Term>,
) -> Result<Vec<ValidationResult>, crate::error::ShapesError> {
    // No id: this door takes an owned focus term from a caller who never resolved
    // one, so there is nothing to hand the id door. See [`bind_focus`].
    eval_sparql_constraint_view(
        dataset,
        focus,
        None,
        select,
        component,
        source_shape,
        severity,
        messages,
        annotations,
        shapes_graph_iri,
        current_shape,
        None,
    )
}

/// The report-mapping context of this actual SPARQL constraint occurrence.
#[derive(Clone, Copy)]
pub(crate) struct SparqlReportContext<'a> {
    pub(crate) capture: &'a crate::report::ReportCapture<'a>,
    pub(crate) source_constraint: Option<&'a Term>,
    pub(crate) bnode_mint_prefix: Option<&'a str>,
}

impl SparqlReportContext<'_> {
    pub(crate) fn dated(self) -> bool {
        self.capture.profile != crate::profile::ShaclProfile::LEGACY
    }

    /// The shared dated solution-to-report law used by constraints and SELECT
    /// validators: explicit failure wins; a literal row message has first priority.
    pub(crate) fn row_message(
        self,
        focus: &Term,
        failure: Option<TermValue>,
        message: Option<TermValue>,
    ) -> Result<Option<Literal>, String> {
        if !self.dated() {
            return Ok(None);
        }
        if let Some(TermValue::Literal {
            datatype,
            lexical_form,
            ..
        }) = failure
            && datatype == crate::model::xsd::BOOLEAN
            && matches!(purrdf_iri::terminals::trim_ws(&lexical_form), "true" | "1")
        {
            return Err(self.capture.semantic_failure(focus, self.source_constraint));
        }
        Ok(
            message.and_then(|message| match term_value_into_native(message) {
                Term::Literal(message) => Some(message),
                _ => None,
            }),
        )
    }
}

/// Internal view-generic implementation of [`eval_sparql_constraint`].
///
/// `focus_id` is `dataset`'s own id for `focus` when the caller holds one in THIS
/// view's id space, and `None` otherwise; [`bind_focus`] is what it reaches.
#[allow(clippy::too_many_arguments)] // Signature mirrors the SHACL-SPARQL parameter set.
pub(crate) fn eval_sparql_constraint_view<
    D: DatasetView<ReadError = std::convert::Infallible> + Sync + FocusGraphSource,
>(
    dataset: &D,
    focus: &Term,
    focus_id: Option<D::Id>,
    select: &str,
    component: &NamedNode,
    source_shape: &Term,
    severity: &Severity,
    messages: &[Literal],
    annotations: &[crate::shapes::ResultAnnotation],
    shapes_graph_iri: Option<&str>,
    current_shape: Option<&Term>,
    report: Option<SparqlReportContext<'_>>,
) -> Result<Vec<ValidationResult>, crate::error::ShapesError> {
    // Pre-bind `$this` to THIS focus node.
    // This MUST be per-focus substitution, not an unsubstituted run grouped by a free
    // `$this`: a constraint whose `$this` appears only inside a `FILTER NOT EXISTS`/
    // negation has no positive binding for `$this` when run unsubstituted, so the
    // unsubstituted query returns no rows and silently drops the violation. The parse
    // is memoized by the thread-local engine's plan cache, so per-focus evaluation
    // re-runs the plan, not the parse.
    //
    // The pre-bindings are written straight into a PREPARED handle's slots rather
    // than into a per-focus-node list: the parameter names are shape text, constant
    // across every focus node, and the query text is constant too, so a `&str` run
    // would re-hash the whole query to probe the plan cache and re-intern the same
    // names on every focus node. The handle is this worker's, checked out and put
    // back around the run, because focus nodes are fanned across the pool workers and
    // no single handle can span the focus set.
    let parameters = this_and_shape_context_names(shapes_graph_iri, current_shape);
    let bind = |execution: &mut ShaclExecution| {
        bind_focus(execution, 0, dataset, focus, focus_id)?;
        bind_shape_context(execution, 1, shapes_graph_iri, current_shape)?;
        Ok(())
    };
    let project = |solutions: &InternedSolutions<'_, '_, D>| {
        let path_index = solutions.column("path");
        let value_index = solutions.column("value");
        let dated = report.is_some_and(SparqlReportContext::dated);
        let message_index = dated.then(|| solutions.column("message")).flatten();
        let failure_index = dated.then(|| solutions.column("failure")).flatten();
        // The column of each result annotation's variable, resolved once per
        // solution set; empty (and allocation-free) for the common constraint that
        // declares none.
        let annotation_columns = annotation_columns(annotations, |name| solutions.column(name));

        // Message templating (§5.3.3) needs the solution's own bindings, so the
        // buffer is built once and refilled per row — and only when there is a
        // message to render, so the overwhelmingly common message-less constraint
        // pays nothing.
        let mut template_bindings: Vec<(String, Term)> = if !messages.is_empty() {
            Vec::with_capacity(solutions.variables().len() + 1)
        } else {
            Vec::new()
        };

        let mut out: Vec<ValidationResult> = Vec::with_capacity(solutions.len());
        for row in solutions.rows() {
            let failure = failure_index.and_then(|i| solutions.cell(row, i));
            let message = message_index.and_then(|i| solutions.cell(row, i));
            let row_message = report
                .map(|report| report.row_message(focus, failure, message))
                .transpose()?
                .flatten();
            let selected_messages = row_message.as_ref().map_or(messages, std::slice::from_ref);
            let result_path = path_index
                .and_then(|i| solutions.cell(row, i))
                .map(term_value_into_native);
            // SHACL-SPARQL result mapping (§5.3.1): sh:value is the solution's
            // ?value binding when present, otherwise the FOCUS NODE ($this).
            let value = value_index
                .and_then(|i| solutions.cell(row, i))
                .map(term_value_into_native)
                .or_else(|| Some(focus.clone()));
            // §5.3.3: render the message against THIS solution. The row's own
            // bindings come first so a projected `?this` wins; `$this` is added only
            // as a fallback because it is pre-bound above whether or not it is
            // projected. Nothing else is synthesized — in particular `{$value}` is
            // NOT filled from the focus-node default above, because that default is
            // a rule about `sh:value`, not a variable binding the solution actually
            // carries.
            //
            // This is also the ONE reader of every column, and the reason the
            // interned egress converts per cell rather than per row: a constraint
            // with no `sh:message` never asks for a cell it does not report.
            let messages = if selected_messages.is_empty() {
                Vec::new()
            } else {
                template_bindings.clear();
                for (index, var) in solutions.variables().iter().enumerate() {
                    if let Some(value) = solutions.cell(row, index) {
                        template_bindings
                            .push((var.as_str().to_owned(), term_value_into_native(value)));
                    }
                }
                if !template_bindings.iter().any(|(n, _)| n == "this") {
                    template_bindings.push(("this".to_owned(), focus.clone()));
                }
                crate::components::render_message_templates(selected_messages, &template_bindings)
            };
            // SHACL 1.2 SPARQL Extensions, "Annotation Properties": the solution's
            // binding of each annotation's variable, or its defaults when unbound.
            // `$this` is pre-bound whether or not the query projects it, so an
            // annotation reading `this` sees the focus node exactly as a message
            // template does.
            let annotations = crate::result_annotations::annotate(annotations, |name| {
                annotation_columns
                    .iter()
                    .find(|(variable, _)| *variable == name)
                    .and_then(|(_, column)| column.and_then(|i| solutions.cell(row, i)))
                    .map(term_value_into_native)
                    .or_else(|| (name == "this").then(|| focus.clone()))
            });
            out.push(ValidationResult {
                focus_node: focus.clone(),
                result_path,
                path_structure: None,
                value,
                source_constraint_component: component.clone(),
                source_shape: source_shape.clone(),
                severity: severity.clone(),
                messages,
                source_box_roles: vec![],
                path_box_roles: vec![],
                result_box_roles: vec![],
                attributions: vec![],
                details: vec![],
                annotations,
            });
        }
        Ok(out)
    };
    run_cached_select_with_shacl_prebinding_view(
        dataset,
        select,
        parameters,
        report.and_then(|report| report.bnode_mint_prefix),
        crate::query_law::Invocation::without_parameters(
            crate::profile::QueryPurpose::SelectConstraint,
        ),
        bind,
        project,
    )
    .map_err(|error| error.context("SPARQLConstraint "))
}

/// The solution-set column of every result annotation's variable, looked up with
/// `column`. Empty, and allocation-free, when there are no annotations.
pub(crate) fn annotation_columns(
    annotations: &[crate::shapes::ResultAnnotation],
    column: impl Fn(&str) -> Option<usize>,
) -> Vec<(&str, Option<usize>)> {
    annotations
        .iter()
        .filter_map(|annotation| annotation.variable.as_deref())
        .map(|variable| (variable, column(variable)))
        .collect()
}

/// Evaluate a single SPARQL scalar expression against `dataset`, with `args`
/// pre-bound as query variables.
///
/// The expression is wrapped in `SELECT ((<sparql_expr>) AS ?result) WHERE {}`
/// so it is evaluated exactly once (the empty `WHERE` yields a single solution
/// row). Each `(var_name, term)` in `args` is pre-bound to the query variable
/// `var_name` via the SAME substitution mechanism [`eval_sparql_constraint`]
/// uses for `$this`, so the expression may reference `?var_name`.
///
/// Returns:
/// - `Ok(Some(term))` when the single row bound `?result` (the expression
///   produced a value);
/// - `Ok(None)` when `?result` is unbound or no row was produced (a SPARQL
///   error/undef result — the correct SHACL-AF "no value" signal);
/// - `Err(String)` on an engine error, a non-SELECT result, or the impossible
///   case of more than one solution row.
///
/// # Errors
///
/// Returns `Err(String)` if execution fails, the result is not a SELECT, or the
/// query somehow yields more than one row.
pub fn eval_scalar_expr(
    dataset: &Arc<RdfDataset>,
    sparql_expr: &str,
    args: &[(String, Term)],
) -> Result<Option<Term>, crate::error::ShapesError> {
    eval_scalar_expr_view(dataset, sparql_expr, args)
}

/// Internal view-generic implementation of [`eval_scalar_expr`].
///
/// Assembles the wrapper query text and delegates to [`eval_scalar_query_view`].
/// Every in-crate caller is on the plan path and calls that directly with text
/// assembled once; this spelling exists for [`eval_scalar_expr`]'s published
/// signature, which takes a bare expression.
pub(crate) fn eval_scalar_expr_view<
    D: DatasetView<ReadError = std::convert::Infallible> + Sync + FocusGraphSource,
>(
    dataset: &D,
    sparql_expr: &str,
    args: &[(String, Term)],
) -> Result<Option<Term>, crate::error::ShapesError> {
    eval_scalar_query_view(dataset, &scalar_expr_query(sparql_expr), args)
}

/// Wrap a SPARQL scalar expression in the single-row SELECT that evaluates it.
///
/// The empty `WHERE` yields exactly one solution, so `?result` is bound to the
/// expression's single value (or left unbound on a SPARQL error). The text is a
/// function of the EXPRESSION alone, which is a constant of the node expression —
/// see [`eval_scalar_query_view`] for why that matters.
pub(crate) fn scalar_expr_query(sparql_expr: &str) -> String {
    format!("SELECT (({sparql_expr}) AS ?result) WHERE {{}}")
}

/// Evaluate a pre-assembled single-row scalar SELECT, with `args` pre-bound.
///
/// # Why the text is a parameter
///
/// The query text is a constant of the node expression: the callee IRI and the
/// argument arity are both fixed when the shapes graph is lowered. Assembling it
/// per CALL — which is what taking a bare expression here forced — put a `format!`
/// inside the cartesian-product loop over argument tuples in
/// [`crate::expression`], and made the engine's never-evicted plan cache hash a
/// freshly allocated key on every one of those calls. It is now assembled once, at
/// plan time, for the same reason the aggregate and order-by paths bypass query
/// text altogether.
pub(crate) fn eval_scalar_query_view<
    D: DatasetView<ReadError = std::convert::Infallible> + Sync + FocusGraphSource,
>(
    dataset: &D,
    select: &str,
    args: &[(String, Term)],
) -> Result<Option<Term>, crate::error::ShapesError> {
    let subs: Vec<Prebinding<'_>> = args
        .iter()
        .map(|(name, term)| Prebinding {
            variable: name.as_str(),
            value: term.to_term_value(),
        })
        .collect();
    run_select_generic_view(
        dataset,
        select,
        &subs,
        &[],
        crate::query_law::Invocation::with_bindings(
            crate::profile::QueryPurpose::ScalarExpression,
            args,
        ),
        project_scalar,
    )
    .map_err(|error| error.context("scalar expression "))
}

/// [`eval_scalar_query_view`], with every blank node the evaluation mints (`BNODE()`)
/// labelled `{bnode_mint_prefix}…` — how a caller that evaluates one expression many
/// times keeps each evaluation's fresh blank nodes distinct from every other's.
pub(crate) fn eval_scalar_query_view_minting<
    D: DatasetView<ReadError = std::convert::Infallible> + Sync + FocusGraphSource,
>(
    dataset: &D,
    select: &str,
    args: &[(String, Term)],
    bnode_mint_prefix: &str,
) -> Result<Option<Term>, crate::error::ShapesError> {
    let subs: Vec<Prebinding<'_>> = args
        .iter()
        .map(|(name, term)| Prebinding {
            variable: name.as_str(),
            value: term.to_term_value(),
        })
        .collect();
    run_query_view(
        dataset,
        select,
        &subs,
        &[],
        Some(bnode_mint_prefix),
        crate::query_law::Invocation::with_bindings(
            crate::profile::QueryPurpose::ScalarExpression,
            args,
        ),
        |outcome| project_solutions(outcome, project_scalar),
    )
    .map_err(|error| error.context("scalar expression "))
}

/// The single `?result` binding a scalar expression's wrapper SELECT produces.
///
/// Shared by the `&str` scalar door and both prepared ones, so "no row at all is a
/// degenerate/undef result" and "more than one row is a hard error" are one decision
/// rather than three copies of one.
fn project_scalar<D: DatasetView<ReadError = std::convert::Infallible> + Sync>(
    solutions: &InternedSolutions<'_, '_, D>,
) -> Result<Option<Term>, String> {
    if solutions.len() > 1 {
        return Err(format!(
            "produced {} solution rows (expected exactly one)",
            solutions.len()
        ));
    }
    let Some(row) = solutions.rows().first() else {
        // No row at all is a degenerate/undef result → no value.
        return Ok(None);
    };
    Ok(solutions
        .column("result")
        .and_then(|i| solutions.cell(row, i))
        .map(term_value_into_native))
}

/// [`eval_scalar_query_view`] on this worker's cached prepared handle.
///
/// The door for a scalar probe reached once per focus node from a loop the pool fans
/// across workers, where no single handle can span the focus set.
///
/// # Errors
///
/// As [`eval_scalar_query_view`].
pub(crate) fn eval_cached_scalar_query_view<
    D: DatasetView<ReadError = std::convert::Infallible> + Sync + FocusGraphSource,
>(
    dataset: &D,
    select: &str,
    parameters: &[&str],
    bind: impl FnOnce(&mut ShaclExecution) -> Result<(), String>,
) -> Result<Option<Term>, crate::error::ShapesError> {
    run_cached_select_with_shacl_prebinding_view(
        dataset,
        select,
        parameters,
        None,
        crate::query_law::Invocation::with_names(
            crate::profile::QueryPurpose::ScalarExpression,
            parameters,
        ),
        bind,
        project_scalar,
    )
    .map_err(|error| error.context("scalar expression "))
}

/// Run a SHACL 1.2 SPARQL-based node expression (SPARQL Extensions §6.1
/// `sh:select` / §6.2 `sh:sparqlExpr`) and return the bindings of its single
/// projected `variable`.
///
/// `bindings` pre-binds the focus node (`this`) and every scope variable through
/// the SAME [`Prebinding`] mechanism [`eval_scalar_expr`] uses
/// for its arguments — the specification's "focusNode pre-bound to variable
/// `$this` and scope variables pre-bound with matching names".
///
/// A solution row that leaves `variable` unbound contributes no output node (an
/// unbound projection is an absence, which is what an empty output list means);
/// a row that binds it contributes exactly that node. Solution ORDER is
/// preserved and duplicates are kept: §6.1 makes the query's own `ORDER BY` /
/// `LIMIT` the author's instrument, and sorting the answer here would destroy the
/// very thing they wrote.
///
/// # Errors
///
/// Returns `Err(String)` if execution fails, the result is not a SELECT, or the
/// query's result header does not carry `variable` at all (a shapes-load check
/// already established the projection, so this can only mean the header and the
/// projection disagree).
///
/// `declared` is every name the expression's context binds — `$this`, its scope
/// bindings and its function arguments — whether or not this call has a value for it
/// (an argument that produced no node is left unbound). It is what the grouping check
/// reads as pre-bound, the same set the load-time parse declared
/// ([`node_expression_prebound_names`]), so a query the load admitted is admitted here.
pub(crate) fn eval_select_nodes_view<
    D: DatasetView<ReadError = std::convert::Infallible> + Sync + FocusGraphSource,
>(
    dataset: &D,
    select: &str,
    variable: &str,
    bindings: &[(String, Term)],
    declared: &[&str],
    invocation: crate::query_law::Invocation<'_>,
) -> Result<Vec<Term>, crate::error::ShapesError> {
    let subs: Vec<Prebinding<'_>> = bindings
        .iter()
        .map(|(name, term)| Prebinding {
            variable: name.as_str(),
            value: term.to_term_value(),
        })
        .collect();
    run_select_generic_view(dataset, select, &subs, declared, invocation, |solutions| {
        let index = solutions.column(variable).ok_or_else(|| {
            format!("SELECT result has no ?{variable} column, but that is the projected variable")
        })?;
        Ok(solutions
            .rows()
            .iter()
            .filter_map(|row| solutions.cell(row, index).map(term_value_into_native))
            .collect())
    })
}

/// Evaluate a SPARQL set aggregate (`"MIN"` / `"MAX"` / `"SUM"`) over an explicit
/// list of operand `values`.
///
/// This keeps *all* SHACL-AF aggregation on the evaluator's own accumulators, so
/// numeric type-promotion and ordering match a `GROUP BY` fold exactly — there is
/// no parallel Rust numeric fold. The operands go to
/// [`purrdf_sparql_eval::fold_values`] as VALUES, not as text.
///
/// # Why not a query
///
/// The operands used to be serialized to N-Triples and spliced into a one-column
/// `VALUES` block, which imposed two limits that belonged to the string bridge
/// rather than to the aggregate. It could not carry a blank node or an RDF 1.2
/// triple term, because `VALUES` cannot spell them — so `sh:min`/`sh:max` over
/// triple terms hard-errored even though the comparator ranks them perfectly
/// well. And because the spliced text embedded the operand DATA, every call
/// minted a distinct key in the never-evicted plan cache, making memory grow with
/// the input instead of with the program. Calling the fold directly removes both,
/// and removes an `O(k)` query parse per evaluation with them.
///
/// The empty operand set needs no special case: the accumulators define it.
/// `SUM` of nothing is `0`^^`xsd:integer`; `MIN`/`MAX` of nothing is unbound
/// (`Ok(None)`).
///
/// # Errors
///
/// Returns a typed SHACL failure if `agg` is not one of `"MIN"`/`"MAX"`/`"SUM"`, if
/// the accumulator refuses an operand, or if operand or result storage is refused.
pub fn eval_aggregate(
    dataset: &Arc<RdfDataset>,
    agg: &str,
    values: &[Term],
) -> Result<Option<Term>, crate::error::ShapesError> {
    eval_aggregate_view(dataset, agg, values)
}

/// Internal view-generic implementation of [`eval_aggregate`].
///
/// `dataset` is unused — the fold is a function of the operand VALUES alone —
/// but the parameter stays so every SHACL-AF evaluation helper keeps one shape
/// and a caller does not have to remember which of them reads the graph.
pub(crate) fn eval_aggregate_view<
    D: DatasetView<ReadError = std::convert::Infallible> + Sync + FocusGraphSource,
>(
    _dataset: &D,
    agg: &str,
    values: &[Term],
) -> Result<Option<Term>, crate::error::ShapesError> {
    let aggregate = match agg {
        "MIN" => ValueAggregate::Min,
        "MAX" => ValueAggregate::Max,
        "SUM" => ValueAggregate::Sum,
        other => {
            return Err(format!("unsupported aggregate {other} (expected MIN/MAX/SUM)").into());
        }
    };
    let mut resident = purrdf_lex::allocation::Resident;
    let mut memory = purrdf_lex::allocation::Memory::new(&mut resident);
    let operands = memory.try_map(values, Term::try_to_term_value)?;
    let folded =
        fold_values(aggregate, &operands).map_err(|error| OperationError::aggregate(agg, error))?;
    folded
        .map(|value| crate::term::try_term_value_into_native(value, &mut memory))
        .transpose()
        .map_err(crate::error::ShapesError::Storage)
}

/// Order an explicit list of operand `values` by SPARQL `ORDER BY` *value*
/// semantics.
///
/// This keeps SHACL-AF `sh:orderby` on the evaluator's own comparator so
/// typed/numeric ordering matches a query's `ORDER BY` exactly — e.g.
/// `"2"^^xsd:integer` sorts BEFORE `"10"^^xsd:integer` (value order), unlike a
/// lexical `Term::to_string` sort — and so blank nodes and RDF 1.2 triple terms
/// order by the same total order every other term does (blank < IRI < literal <
/// triple, triples componentwise). The sort is stable, so DUPLICATES are
/// PRESERVED and equal-comparing values keep their input order.
///
/// See [`eval_aggregate`] for why the operands are handed to
/// [`purrdf_sparql_eval::order_values`] as values rather than spliced into a
/// `VALUES` block as text.
///
/// # Errors
///
/// Returns no error in the current implementation; the signature keeps
/// the fallible shape its callers already thread so a future comparator that can
/// refuse an operand does not become a breaking change.
pub fn eval_order(
    dataset: &Arc<RdfDataset>,
    values: &[Term],
    descending: bool,
) -> Result<Vec<Term>, crate::error::ShapesError> {
    eval_order_view(dataset, values, descending)
}

/// Internal view-generic implementation of [`eval_order`].
///
/// `dataset` is unused, for the reason given on [`eval_aggregate_view`].
pub(crate) fn eval_order_view<
    D: DatasetView<ReadError = std::convert::Infallible> + Sync + FocusGraphSource,
>(
    _dataset: &D,
    values: &[Term],
    descending: bool,
) -> Result<Vec<Term>, crate::error::ShapesError> {
    let operands: Vec<TermValue> = values.iter().map(Term::to_term_value).collect();
    Ok(order_values(operands, descending)
        .into_iter()
        .map(term_value_into_native)
        .collect())
}

// ── Internal helpers ──────────────────────────────────────────────────────────

thread_local! {
    /// A per-thread [`NativeSparqlEngine`] reused across SHACL-AF evaluations so its
    /// query plan cache memoizes each `sh:select`/`sh:SPARQLTarget` parse across the
    /// many focus-node calls of one validation (a fresh engine per call would re-parse
    /// every time — a per-focus blowup on the whole-ontology conformance shapes). Each focus worker
    /// reuses its own cache.
    ///
    /// That cache is keyed on more than the query text, and the difference is
    /// load-bearing rather than incidental: `PlanCache`'s key folds the base IRI, all
    /// three `ParserOptions` lists, and both registry fingerprints. This comment used
    /// to say `(base, query text)`, which would have made the cache a silent
    /// wrong-answer channel of exactly the kind the extension environment exists to
    /// close — a body parsed under one environment, served from the cache under
    /// another, with its relation calls already lowered to ordinary triple patterns.
    /// It was an under-description of the key, not a description of a narrower key;
    /// the key has always folded the options.
    static SPARQL_ENGINE: NativeSparqlEngine = NativeSparqlEngine::new();

    /// The SHACL-AF function registry (`sh:SPARQLFunction`) in scope for the current
    /// validation, set by [`enter_function_scope`]. `run_select_generic` reads it to decide
    /// whether a call-position IRI can resolve to a user function. Kept alongside the
    /// engine (this module's established thread-local pattern). Whole-bundle
    /// validation installs one guard per focus chunk, so every pool worker sees
    /// the same registry without shared mutation. Parallel FILTER workers inside
    /// the SPARQL engine do NOT read this — they receive the registry through
    /// `EvalCtx` (propagated in `fork_for_worker`).
    static CURRENT_FUNCTIONS: RefCell<Option<Arc<BoundFunctionRegistry>>> = const { RefCell::new(None) };

    /// The base parser options in scope for the current validation, set by
    /// [`enter_parser_options_scope`].
    ///
    /// The engine this module memoizes (`SPARQL_ENGINE`) is built once per thread and
    /// never reconfigured, so before this existed its `parser_options` were
    /// `ParserOptions::default()` for every SHACL query there has ever been — which
    /// meant `extension_fn_namespaces` and `property_fn_namespaces` were permanently
    /// EMPTY on this surface. A host could register a relation and have it resolve by
    /// exact IRI, but could not declare a NAMESPACE of relations, and could not spell
    /// an extension function in any SHACL construct at all. Carrying the options on
    /// the environment instead of on the engine is what makes them per-validation
    /// rather than per-thread.
    static CURRENT_PARSER_OPTIONS: RefCell<Option<Arc<ParserOptions>>> = const { RefCell::new(None) };

    /// The property-function registry in scope for the current validation, set by
    /// [`enter_property_function_scope`]. [`run_query_view`] snapshots it into the
    /// query options so a `sh:select`/`sh:ask` body whose predicate IRI sits under a
    /// configured property-function namespace resolves to a registered relation.
    /// The exact twin of [`CURRENT_FUNCTIONS`], for the exact same reasons: one guard
    /// per focus chunk, so every pool worker sees the same registry without shared
    /// mutation, and the evaluator's own parallel workers receive it through `EvalCtx`
    /// rather than by reading this thread-local.
    static CURRENT_PROPERTY_FUNCTIONS: RefCell<Option<Arc<PropertyFunctionRegistry<'static>>>> = const { RefCell::new(None) };

    /// The custom-aggregate registry in scope for the current validation, set by
    /// [`enter_aggregate_scope`]. [`run_query_view`] snapshots it into the query
    /// options so a `sh:select`/`sh:ask` body whose `GROUP BY` uses `AGG(<iri>, …)`
    /// resolves to a registered aggregate. The exact twin of
    /// [`CURRENT_PROPERTY_FUNCTIONS`], for the exact same reasons: one guard per
    /// focus chunk, so every pool worker sees the same registry without shared
    /// mutation, and the evaluator's own parallel per-group workers receive it
    /// through `EvalCtx` (propagated in `fork_for_worker`) rather than by reading
    /// this thread-local.
    static CURRENT_AGGREGATES: RefCell<Option<Arc<AggregateRegistry>>> = const { RefCell::new(None) };

    /// The execution governors in force for the current validation, set by
    /// [`enter_governor_scope`]. Every SPARQL query this module runs charges the state
    /// found here, and a validation with nothing installed runs exactly as it always did
    /// — no counters, no atomics, no cost.
    ///
    /// **One state for the whole validation, not one per query.** SHACL runs one query
    /// per focus node, so a per-query budget would silently hand an N-focus validation N
    /// times the ceiling its caller set. Governed focus validation runs serially in source
    /// order so scheduling cannot change which query trips or what the evidence consumed;
    /// the `Arc` still lets nested evaluator workers share the one operation-owned state.
    static CURRENT_GOVERNORS: RefCell<Option<Arc<GovernorState>>> = const { RefCell::new(None) };

    /// The `SERVICE` and `LOAD` sources in force for the current validation, set by
    /// [`enter_execution_scope`] together with the governors that bound them.
    ///
    /// Read only when [`CURRENT_GOVERNORS`] holds a state, so the ungoverned path —
    /// every synchronous validation — pays nothing for it: [`AmbientScopes::snapshot`]
    /// already read the governor slot and skips this one when it is empty. That is
    /// exact rather than an approximation, because [`enter_execution_scope`] is the
    /// only way to install sources and it installs a governor state beside them.
    static CURRENT_SOURCES: RefCell<Option<Arc<QuerySources>>> = const { RefCell::new(None) };

    /// The extension environment [`current_env`] last built, beside the registry handles
    /// it was built from. Module-level rather than inside [`current_env`] so
    /// [`replace_ambient_context`] can carry it with the scopes it memoizes.
    static CACHED_ENV: RefCell<Option<CachedEnv>> = const { RefCell::new(None) };

    /// The custom node-expression function call depth in force on this thread — the
    /// counter [`crate::expression::RecursionGuard::enter_call`] charges.
    ///
    /// It exists because a recursion can LEAVE this evaluator and come back: a
    /// custom function's body may be a `sh:select` node expression whose query calls
    /// the same function again through the SPARQL registration of SHACL 1.2 SPARQL
    /// Extensions §7.3. The fresh evaluation context that query builds would restart
    /// its own counter at zero, so the cycle would never reach any ceiling. Publishing
    /// the depth here and seeding it into
    /// [`QueryOptions::call_depth`](purrdf_sparql_eval::QueryOptions::call_depth) is
    /// what makes the chain finite.
    ///
    /// A plain `Cell<u32>`, not a registry: it is a COUNTER, so it has no staleness
    /// dimension and nothing about a graph is captured in it.
    static CURRENT_CALL_DEPTH: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
}

/// A dataset a SHACL query runs over that can also lend the frozen graph behind it.
///
/// The one thing SHACL 1.2 SPARQL Extensions §7.3 needs from the query's dataset
/// that [`DatasetView`] cannot express: a `focusGraph` an expression-bodied function
/// body can be evaluated against. `DatasetView` carries an associated `Id` type, so
/// `&dyn DatasetView` is not a legal type and the generic view cannot be erased
/// behind a trait object — but every backend SHACL actually queries is a frozen
/// [`RdfDataset`] behind one wrapper or another, and THAT is the erased handle.
///
/// The graph travels with the QUERY, which is what keeps it fresh: the rules fixpoint
/// rebuilds its dataset each round and runs that round's queries over it, so the
/// focus graph a function sees is the graph the calling query is reading, never a
/// snapshot captured when the shapes were loaded.
pub(crate) trait FocusGraphSource {
    /// The frozen graph behind this view, when there is one.
    fn focus_graph(&self) -> Result<Option<&Arc<RdfDataset>>, crate::error::ShapesError>;
}

impl FocusGraphSource for Arc<RdfDataset> {
    fn focus_graph(&self) -> Result<Option<&Self>, crate::error::ShapesError> {
        Ok(Some(self))
    }
}

impl FocusGraphSource for RdfDataset {
    /// A bare `&RdfDataset` borrow cannot produce the `Arc` that owns it, so a
    /// caller holding one supplies no focus graph and an expression-bodied function
    /// call over it is refused rather than answered. Every SHACL path that can call
    /// one passes the `Arc` (or the class-membership view over it) instead.
    fn focus_graph(&self) -> Result<Option<&Arc<Self>>, crate::error::ShapesError> {
        Ok(None)
    }
}

/// An RAII scope that installs `state` as the governor accounting for every SPARQL query
/// run on this thread for the duration of a validation, restoring the previous value on
/// drop (so nested validations compose). The twin of [`FunctionScope`].
#[must_use]
#[derive(Debug)]
pub struct GovernorScope {
    previous: Option<Arc<GovernorState>>,
    /// A thread-local restoration guard must be dropped on the thread where it
    /// was created; this marker makes that invariant compile-time enforced.
    _not_send: PhantomData<Rc<()>>,
}

impl Drop for GovernorScope {
    fn drop(&mut self) {
        let restore = self.previous.take();
        CURRENT_GOVERNORS.with(|slot| *slot.borrow_mut() = restore);
    }
}

/// Install `state` as the governor accounting for every SPARQL query this thread runs,
/// returning a guard that restores the previous state when dropped.
pub fn enter_governor_scope(state: Arc<GovernorState>) -> GovernorScope {
    let previous = CURRENT_GOVERNORS.with(|slot| slot.borrow_mut().replace(state));
    GovernorScope {
        previous,
        _not_send: PhantomData,
    }
}

/// The governor accounting installed on this thread, if a validation installed one.
///
/// Read on the orchestrating thread and handed to each focus worker's
/// [`enter_governor_scope`], because a thread-local is not visible from the workers a
/// thread forks.
#[must_use]
pub fn current_governors() -> Option<Arc<GovernorState>> {
    CURRENT_GOVERNORS.with(|slot| slot.borrow().clone())
}

/// The effect sources a validation's SPARQL may reach beyond the data graph: a
/// `SERVICE` clause's resolver and a `LOAD`'s.
///
/// Owned (`Arc`) rather than borrowed because they live in a thread-local slot for
/// the length of a validation, and `Send` because a suspended caller carries them in
/// its [`AmbientContext`] off the thread-local and back.
#[derive(Clone, Default)]
pub struct QuerySources {
    /// The `SERVICE` source, if any. Without one a non-`SILENT` `SERVICE` fails by
    /// name, exactly as it does on a validation that installed no sources.
    pub remote: Option<Arc<dyn ServiceResolver + Send + Sync>>,
    /// The `LOAD` source, if any.
    pub load: Option<Arc<dyn GraphResolver + Send + Sync>>,
}

impl std::fmt::Debug for QuerySources {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QuerySources")
            .field("remote", &self.remote.as_ref().map(|_| "<resolver>"))
            .field("load", &self.load.as_ref().map(|_| "<resolver>"))
            .finish()
    }
}

/// An RAII scope that installs a governor state and the effect sources it bounds for
/// the duration of a validation, restoring the previous values on drop.
///
/// The one door through which SHACL SPARQL reaches a `SERVICE` or `LOAD` source.
/// It installs the governors WITH the sources, never the sources alone, because a
/// remote call is the one place an evaluation can wait on something it does not
/// control, and the state is what carries the stop signal that call observes: a
/// source with no signal beside it would be an unbounded wait. It is also what keeps
/// the ungoverned path free — the sources' slot is read only when a governor state is
/// installed, and this is the only way to fill it.
///
/// A governed validation runs its focus nodes serially (see `validate_with_governors`),
/// so every query of the validation runs on the thread that holds this scope.
#[must_use]
#[derive(Debug)]
pub struct ExecutionScope {
    /// Held for its `Drop`, which restores the governor slot after this scope's own
    /// `Drop` has restored the sources' slot.
    _governors: GovernorScope,
    previous_sources: Option<Arc<QuerySources>>,
    /// A thread-local restoration guard must be dropped on the thread where it
    /// was created; this marker makes that invariant compile-time enforced.
    _not_send: PhantomData<Rc<()>>,
}

impl Drop for ExecutionScope {
    fn drop(&mut self) {
        let restore = self.previous_sources.take();
        CURRENT_SOURCES.with(|slot| *slot.borrow_mut() = restore);
    }
}

/// Install `state` as the governor accounting for every SPARQL query this thread runs,
/// and `sources` as the `SERVICE` and `LOAD` sources those queries reach, returning a
/// guard that restores both when dropped.
///
/// Whatever validation, change validation or rule application runs inside the scope is
/// governed by `state` — its focus nodes run serially and poll `state`'s stop signal
/// between them as well as inside every query — and resolves its `SERVICE` clauses
/// through `sources`. After it returns, [`GovernorState::tripped`] says whether the stop
/// signal (or a ceiling) ended it.
pub fn enter_execution_scope(state: Arc<GovernorState>, sources: QuerySources) -> ExecutionScope {
    let governors = enter_governor_scope(state);
    let previous_sources =
        CURRENT_SOURCES.with(|slot| slot.borrow_mut().replace(Arc::new(sources)));
    ExecutionScope {
        _governors: governors,
        previous_sources,
        _not_send: PhantomData,
    }
}

/// Every ambient scope this module keeps on the thread, taken off it as one value.
///
/// The ambient scopes are RAII guards over thread-locals, which assumes the guards
/// nest: the scope a validation installs is removed before the scope around it is.
/// A caller that suspends a validation mid-flight — a stack-switching runtime that
/// parks one validation's frames and runs another, or a synchronous call, before
/// resuming it — breaks that nesting, and without this the next caller on the thread
/// would read the suspended validation's governors, sources and registries as its own,
/// and the suspended one would resume under whatever the next caller left installed.
///
/// Such a runtime swaps the whole context at every suspension and resumption with
/// [`replace_ambient_context`], exactly as it swaps its stack context: each validation
/// then sees only the scopes it installed, and its guards restore values it installed,
/// in whatever order the validations finish. [`Self::default`] is the context of a
/// thread with no validation in progress.
///
/// Dated query admission and native XPath execution retain independent typed
/// request/cause slots. Swapping both preserves each owner's source admission or
/// regex selection and exact failure through suspension and nested restoration.
///
/// What is here, and what is deliberately not:
///
/// * the function, property-function and aggregate registries, the parser options, the
///   governor state, the effect sources and the custom-function call depth — every
///   installed scope — and the extension environment memoized from them, so a resumed
///   validation finds its own memo rather than rebuilding it;
/// * NOT the per-thread engine (its plan cache is borrowed only inside one planning
///   statement, which neither polls nor calls a resolver) and NOT the prepared-handle
///   cache (a running validation holds its handle checked OUT, so nothing another
///   caller does to the cache can reach it, and an entry prepared under another
///   environment is re-prepared at checkout rather than run).
#[derive(Default)]
pub struct AmbientContext {
    coordinates: Option<coordinates::Runtime>,
    functions: Option<Arc<BoundFunctionRegistry>>,
    parser_options: Option<Arc<ParserOptions>>,
    property_functions: Option<Arc<PropertyFunctionRegistry<'static>>>,
    aggregates: Option<Arc<AggregateRegistry>>,
    governors: Option<Arc<GovernorState>>,
    sources: Option<Arc<QuerySources>>,
    cached_env: Option<CachedEnv>,
    call_depth: u32,
    query_law: Option<Arc<crate::query_law::Runtime>>,
    native_xpath: Option<crate::xpath::Runtime>,
}

impl std::fmt::Debug for AmbientContext {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AmbientContext")
            .field("coordinates", &self.coordinates.is_some())
            .field("functions", &self.functions.is_some())
            .field("parser_options", &self.parser_options.is_some())
            .field("property_functions", &self.property_functions.is_some())
            .field("aggregates", &self.aggregates.is_some())
            .field("governors", &self.governors.is_some())
            .field("sources", &self.sources)
            .field("cached_env", &self.cached_env.is_some())
            .field("call_depth", &self.call_depth)
            .field("query_law", &self.query_law.is_some())
            .field("native_xpath", &self.native_xpath.is_some())
            .finish()
    }
}

impl AmbientContext {
    /// Whether this context has no scope installed — the context of a thread with no
    /// validation in progress.
    #[must_use]
    pub const fn is_idle(&self) -> bool {
        self.coordinates.is_none()
            && self.functions.is_none()
            && self.parser_options.is_none()
            && self.property_functions.is_none()
            && self.aggregates.is_none()
            && self.governors.is_none()
            && self.sources.is_none()
            && self.native_xpath.is_none()
            && self.call_depth == 0
            && self.query_law.is_none()
    }
}

/// Install `next` as this thread's ambient context and return the one it replaces.
/// See [`AmbientContext`].
pub fn replace_ambient_context(next: AmbientContext) -> AmbientContext {
    AmbientContext {
        coordinates: coordinates::replace(next.coordinates),
        functions: CURRENT_FUNCTIONS.with(|slot| slot.replace(next.functions)),
        parser_options: CURRENT_PARSER_OPTIONS.with(|slot| slot.replace(next.parser_options)),
        property_functions: CURRENT_PROPERTY_FUNCTIONS
            .with(|slot| slot.replace(next.property_functions)),
        aggregates: CURRENT_AGGREGATES.with(|slot| slot.replace(next.aggregates)),
        governors: CURRENT_GOVERNORS.with(|slot| slot.replace(next.governors)),
        sources: CURRENT_SOURCES.with(|slot| slot.replace(next.sources)),
        cached_env: CACHED_ENV.with(|slot| slot.replace(next.cached_env)),
        call_depth: CURRENT_CALL_DEPTH.with(|slot| slot.replace(next.call_depth)),
        query_law: crate::query_law::replace(next.query_law),
        native_xpath: crate::xpath::replace(next.native_xpath),
    }
}

/// The error a governed validation stops with when `state`'s stop signal fires between
/// two evaluations, rather than inside a query.
///
/// Its words are never the reported outcome: the governed entries read the TYPED trip
/// back off the state, which [`GovernorState::poll_stop`] latched, exactly as they do for
/// a trip inside a query. The message exists so the `Err` that unwinds the validation
/// names what happened if some caller reads it anyway.
pub(crate) fn stopped_between_evaluations(cause: StopCause) -> crate::error::ShapesError {
    crate::error::ProcessorFailure::Stopped(cause).into()
}

/// Poll the stop signal of `governors` — the state read once, before a loop, with
/// [`current_governors`] — and turn a fired signal into the error that unwinds the
/// validation. `None` (the ungoverned path) costs one branch.
pub(crate) fn poll_between_evaluations(
    governors: Option<&GovernorState>,
) -> Result<(), crate::error::ShapesError> {
    match governors.and_then(GovernorState::poll_stop) {
        Some(cause) => Err(stopped_between_evaluations(cause)),
        None => Ok(()),
    }
}

/// Evaluate the current SPARQL value law without adding a sameValue keyword.
pub(crate) fn compare_values(
    name: &'static str,
    comparison: purrdf_sparql_eval::ValueComparison,
    left: &Term,
    right: &Term,
) -> Result<bool, crate::error::ShapesError> {
    let governors = current_governors();
    poll_between_evaluations(governors.as_deref())?;
    purrdf_sparql_eval::compare_authored_values(comparison, governors.as_deref(), |memory| {
        memory.scope(|memory| {
            Ok((
                left.try_to_term_value(memory)?,
                right.try_to_term_value(memory)?,
            ))
        })
    })
    .map_err(|error| {
        governors
            .as_deref()
            .and_then(GovernorState::tripped)
            .map_or_else(
                || OperationError::value_comparison(name, error),
                |trip| crate::error::ProcessorFailure::Governor(trip).into(),
            )
    })?
    .ok_or_else(|| {
        OperationError::value_comparison(
            name,
            purrdf_sparql_eval::EvalError::Function(
                "the RDF values cannot be compared for equality".to_owned(),
            ),
        )
    })
}

/// Run one SHACL-driven SPARQL query against `dataset`, under this validation's governors
/// when one is installed.
///
/// The single place any SHACL path reaches the SPARQL engine. Collapsing the four callers
/// here is what makes governor inheritance a property of the *module* rather than of four
/// separately-remembered call sites: a new SHACL query path cannot be added that quietly
/// runs ungoverned, because there is nowhere else for it to run.
///
/// # A tripped governor is an error *here*
///
/// The evaluator is careful to report a trip as an outcome rather than a failure, because
/// a partial answer is useful to a caller who asked for one. A conformance verdict is not
/// such a caller. "This focus node has no violating solution" computed over a truncated
/// bag is indistinguishable from the same sentence computed over the whole bag, and
/// folding it into a report would produce a `conforms` that means nothing. So the trip
/// becomes an `Err` on the spot; the governed validation entry recovers the *typed* trip
/// from the shared state, which latched it, and reports that instead of a report.
///
/// # The door is an INTERNED one
///
/// `visit` is run inside the evaluation, on
/// [`purrdf_sparql_eval::InternedOutcome`] — the rows as the evaluator holds them,
/// over interned ids. It is not run on a [`purrdf_core::SparqlResult`], and that
/// is deliberate: building one copies every projected cell into an owned
/// `TermValue`, every row into a `Vec` and every variable name into a `String`,
/// then builds the auxiliary constructed-cell graph — and SHACL reads at most
/// three columns (`?this`, `?path`, `?value`) out of any of it, once per focus
/// node. Crossing that boundary per focus node threw away every interning gain the
/// evaluator had just made. An additive accessor on `SparqlResult` could not have
/// fixed it: `SparqlResult::Solutions` OWNS its rows, so the copy has already
/// happened by the time any accessor exists to be called.
///
/// `SparqlResult` is untouched and remains the egress for every generic
/// `SparqlEngine` consumer. SHACL is simply a different consumer, not a mode.
fn run_query_view<
    D: DatasetView<ReadError = std::convert::Infallible> + Sync + FocusGraphSource,
    R,
>(
    dataset: &D,
    query: &str,
    substitutions: &[Prebinding<'_>],
    declared_prebound: &[&str],
    bnode_mint_prefix: Option<&str>,
    invocation: crate::query_law::Invocation<'_>,
    visit: impl FnOnce(InternedOutcome<'_, '_, D>) -> Result<R, String>,
) -> Result<R, crate::error::ShapesError> {
    let scopes = AmbientScopes::snapshot()?;
    let request = InternedRequest {
        query,
        base_iri: None,
        substitutions,
    };
    let options = scopes.options(dataset, declared_prebound, bnode_mint_prefix)?;
    if let Some(law) = &scopes.query_law {
        let prepared = SPARQL_ENGINE
            .with(|engine| {
                engine.prepare_interned_request(
                    InternedRequest {
                        query,
                        base_iri: None,
                        substitutions,
                    },
                    &options,
                )
            })
            .map_err(crate::xpath::query_error)?;
        law.admit(invocation, prepared.source_query())?;
    }

    let Some(state) = scopes.governors.as_ref() else {
        return Ok(SPARQL_ENGINE
            .with(|engine| engine.query_interned_view(dataset, request, &options, visit))
            .map_err(crate::xpath::query_error)??);
    };

    let outcome = SPARQL_ENGINE
        .with(|engine| {
            engine.query_governed_interned_in_operation(dataset, request, &options, state, visit)
        })
        .map_err(crate::xpath::query_error)?;
    certify_governed(outcome)
}

/// Read a governed run's receipt and reduce it to the answer a conformance verdict
/// may be computed from, or to the reason it may not be.
///
/// Shared by the `&str` door ([`run_query_view`]) and the prepared one
/// ([`run_bound_view`]) rather than written out in each, because the two
/// conditions it refuses are exactly the two a second copy could quietly stop
/// checking. A `conforms` computed over a truncated bag, or over a relation that
/// declared its index was not whole, is not a verdict; both are refused here by
/// name.
fn certify_governed<R>(
    outcome: InternedGoverned<Result<R, String>>,
) -> Result<R, crate::error::ShapesError> {
    match outcome {
        InternedGoverned::Complete {
            value, relations, ..
        } => {
            // The governed lane RECORDS a relation that declared its index was not
            // whole, instead of refusing it at the seam the way the ungoverned lane
            // does, because its receipt has a slot to report it on — and this is where
            // that receipt is read. A conformance verdict computed over an index that
            // was not whole is not a verdict, for exactly the reason the truncated arm
            // below is not one, so the incompleteness is refused here by name rather
            // than discarded along with the receipt it rode in on.
            let incomplete: Vec<crate::error::IncompleteRelation> = relations
                .witness
                .iter()
                .flat_map(|(iri, attested)| {
                    attested.incompleteness.iter().map(move |reason| {
                        crate::error::IncompleteRelation {
                            iri: iri.to_owned(),
                            reason: reason.clone(),
                        }
                    })
                })
                .collect();
            if !incomplete.is_empty() {
                return Err(crate::error::ProcessorFailure::IncompleteRelation {
                    relations: incomplete,
                }
                .into());
            }
            value.map_err(crate::error::ShapesError::from)
        }
        InternedGoverned::BudgetExhausted(exhausted) => {
            Err(crate::error::ProcessorFailure::Governor(exhausted.tripped).into())
        }
    }
}

/// An absent [`BoundFunctionRegistry`] scope, as a place a `'static` borrow can name.
///
/// `static`, not a bare `&Registry::EMPTY` temporary: a `HashMap`-backed registry
/// carries drop glue, which blocks Rust's rvalue static promotion for a reference
/// that must outlive the statement that spells it.
static EMPTY_FUNCTIONS: BoundFunctionRegistry = BoundFunctionRegistry::EMPTY;

/// Every ambient scope a SHACL query runs under, read once.
///
/// The scopes are snapshotted (an `Arc` clone each) BEFORE evaluating, so no
/// `RefCell` borrow is held across the query: a `sh:sparql` body whose evaluation
/// re-enters SHACL validation (a nested shape / SHACL-AF function) installs its own
/// scopes via `borrow_mut`, which would panic ("already borrowed") if an outer
/// immutable borrow were still live.
///
/// A struct rather than a handful of locals because there are now TWO doors onto the engine
/// — the `&str` one and the prepared one — and the options they build must be the
/// same options. Reading the scopes in one place is what makes that a fact about the
/// type rather than a resemblance between two blocks.
///
/// The relation registry, the custom-aggregate registry and the parser options are
/// not held separately here: they are three components of ONE value, the
/// [`ExtensionEnv`] [`current_env`] derives and memoizes per thread, and a door that
/// held them apart is a door that can forget one of them. See that module's
/// documentation for why the separateness was the bug.
struct AmbientScopes {
    coordinate_recorder: Option<Arc<coordinates::Recorder>>,
    now: Option<Arc<purrdf_xsd::temporal::DateTime>>,
    /// The SHACL-AF function table in scope, if a validation installed one. Bound
    /// against `env` already — see [`bind_in_current_env`].
    functions: Option<Arc<BoundFunctionRegistry>>,
    /// The extension environment this query's text is interpreted relative to.
    env: Arc<ExtensionEnv<'static>>,
    /// The operation budget in force, if a validation installed one.
    governors: Option<Arc<GovernorState>>,
    /// The `SERVICE` and `LOAD` sources in force, if an execution scope installed them.
    /// Always `None` on an ungoverned run — see [`CURRENT_SOURCES`].
    sources: Option<Arc<QuerySources>>,
    /// The custom-function call depth, so a recursion that reaches SPARQL and comes
    /// back keeps counting instead of restarting at zero.
    call_depth: u32,
    query_law: Option<Arc<crate::query_law::Runtime>>,
    function_admission: Option<Arc<dyn purrdf_sparql_eval::UserFunctionAdmission>>,
    native_xpath: Option<crate::xpath::Configuration>,
}

impl AmbientScopes {
    /// Read every scope in force on this thread.
    ///
    /// Fallible where the rest of the snapshot is not, because deriving the
    /// environment asks every registered relation and aggregate to describe itself
    /// and a declaration that refuses is a configuration error rather than an empty
    /// environment. It is reported here, in the wording the engine's own failures
    /// carry, rather than swallowed into a run over a seam that was never wired.
    ///
    /// # Errors
    ///
    /// A typed native failure if the extension environment cannot be derived.
    fn snapshot() -> Result<Self, crate::error::ShapesError> {
        let governors = current_governors();
        // Sources exist only beside a governor state (see `CURRENT_SOURCES`), so the
        // ungoverned path does not touch their slot at all.
        let sources = if governors.is_some() {
            CURRENT_SOURCES.with(|slot| slot.borrow().clone())
        } else {
            None
        };
        let query_law = crate::query_law::current();
        let function_admission = query_law
            .as_ref()
            .map(crate::query_law::Runtime::function_admission);
        Ok(Self {
            coordinate_recorder: coordinates::recorder(),
            now: coordinates::now(),
            functions: CURRENT_FUNCTIONS.with(|slot| slot.borrow().clone()),
            env: current_env()?,
            governors,
            sources,
            call_depth: current_call_depth(),
            query_law,
            function_admission,
            native_xpath: crate::xpath::current(),
        })
    }

    /// The function registry this query resolves call-position IRIs against.
    ///
    /// The ambient thread-local scope is genuinely optional (no `sh:sparql` body has
    /// ever installed one); an absent scope and the canonical `EMPTY` registry are
    /// the SAME value for every purpose `QueryOptions` cares about (see
    /// `AggregateRegistry::EMPTY`'s docs), so there is no "empty but present" case to
    /// normalize away.
    fn functions(&self) -> &BoundFunctionRegistry {
        self.functions.as_deref().unwrap_or(&EMPTY_FUNCTIONS)
    }

    /// The [`QueryOptions`] a SHACL query over `dataset` runs under.
    fn options<'a, D: FocusGraphSource>(
        &'a self,
        dataset: &'a D,
        declared_prebound: &'a [&'a str],
        bnode_mint_prefix: Option<&'a str>,
    ) -> Result<QueryOptions<'a, 'a>, crate::error::ShapesError> {
        let functions = self.functions();
        // The graph THIS query is reading, handed to any expression-bodied
        // function it calls (SHACL 1.2 SPARQL Extensions §7.3). Per-query, so a
        // fixpoint round that rebuilt its dataset supplies the rebuilt one.
        let focus_graph = functions
            .requires_focus_graph()
            .then(|| dataset.focus_graph())
            .transpose()?
            .flatten();
        // A shapes graph's SPARQL runs over the data graph under validation. It
        // reaches a `SERVICE` or `LOAD` source only when the validation's caller
        // installed one through `enter_execution_scope`; otherwise none is
        // configured, and a non-`SILENT` `SERVICE` fails by name.
        let remote = self
            .sources
            .as_deref()
            .and_then(|sources| sources.remote.as_deref())
            .map(|remote| remote as &(dyn ServiceResolver + Sync));
        let load = self
            .sources
            .as_deref()
            .and_then(|sources| sources.load.as_deref())
            .map(|load| load as &(dyn GraphResolver + Sync));
        let options = QueryOptions::new()
            .with_functions(functions)
            .with_env(&self.env)
            .with_bnode_mint_prefix(bnode_mint_prefix)
            .with_focus_graph(focus_graph)
            .with_call_depth(self.call_depth)
            .with_remote(remote)
            .with_load(load)
            .with_declared_prebound(declared_prebound);
        let options = self
            .now
            .as_ref()
            .map_or(options, |now| options.with_now(now));
        let options =
            coordinates::next_seed().map_or(options, |seed| options.with_entropy_seed(seed));
        let options = self
            .coordinate_recorder
            .as_ref()
            .map_or(options, |recorder| {
                let options = options.with_coordinate_observer(recorder.as_ref());
                // The typed rule program binds parser-generated scalar closures.
                // Arbitrary external producers and remote sources require their own
                // caller certification, which a shapes model cannot manufacture.
                if options.remote.is_none()
                    && options.load.is_none()
                    && options.candidate_scope.is_none()
                    && options.property_functions().is_empty()
                    && options.aggregates().is_empty()
                {
                    recorder
                        .implementation_identity()
                        .map_or(options, |identity| {
                            options.with_implementation_identity(identity)
                        })
                } else {
                    options
                }
            });
        let options = self.native_xpath.as_ref().map_or(options, |configuration| {
            options.with_xpath_regex(configuration.profile, configuration.limits)
        });
        Ok(self
            .function_admission
            .as_ref()
            .map_or(options, |admission| {
                options.with_user_function_admission(admission)
            }))
    }

    /// The configuration a prepared plan's admission depends on, held so a handle
    /// can tell whether it is still running under it.
    fn plan_configuration(&self) -> PlanConfiguration {
        PlanConfiguration {
            env: Arc::clone(&self.env),
        }
    }
}

/// The environment a plan was ADMITTED under, kept beside the handle that holds it.
///
/// A prepared plan is only valid under the extension environment it was prepared
/// against: the environment is what decides which predicates are relation calls,
/// which table such a call resolves in, and what a `Custom` aggregate IRI resolves
/// to, so the evaluator refuses — correctly — to run a plan under an environment
/// that disagrees with the one it was admitted under.
///
/// That refusal is the reason this exists. A handle cached per worker outlives the
/// validation that minted it, and the next validation on that worker may install
/// different registries; a cache keyed on query text alone would hand that validation
/// a plan the evaluator then refuses, turning a query that should work into a hard
/// error. So the configuration travels WITH the handle, and a handle whose
/// configuration no longer matches is re-prepared rather than run — the refusal is
/// avoided by making the claim true again, not by suppressing it.
///
/// Compared by `Arc` identity rather than by value: an environment's registries are
/// not cheaply comparable, and the `Arc` is held here, so the pointer cannot be an
/// address a freed allocation has since handed to something else. Identity is
/// conservative in the safe direction — two structurally equal environments at
/// different addresses re-prepare, and answer identically. That direction is the
/// only one that matters here, because the evaluator's own guard compares
/// content-derived FINGERPRINTS rather than identity: a re-preparation this misses
/// would still be refused there, and a re-preparation this asks for needlessly
/// costs a parse rather than an answer.
///
/// Comparing the environment rather than the registries separately also closes a
/// gap: a change to the ambient parser options, which a registry-by-registry
/// comparison could not see at all, now re-prepares. It is conservative in the
/// other direction too — [`current_env`] memoizes ONE environment per thread, so a
/// nested validation that installs different registries and then restores them
/// leaves the outer validation building a fresh environment, and the handle
/// re-prepares although nothing it depends on changed. That is the same
/// re-preparation the cost note below describes, reached by one more route.
///
/// # What that costs, measured
///
/// One preparation per CHANGE of configuration, not one in total, because
/// [`PREPARED_EXECUTIONS`] holds a single handle per (query text, parameter list)
/// and a re-preparation replaces whatever was there. Two validations that share a
/// query text and run under different environments therefore re-parse and re-admit
/// that query on every alternation between them, and the replaced handle takes any
/// per-run state it had accumulated with it — including
/// `purrdf_sparql_eval`'s prebind memo, which is rebuilt from scratch afterwards.
/// Every `PreparedShapes` binding carries its own aggregate-registry `Arc`, so
/// "different environments" is the norm between two validators rather than an
/// unusual configuration.
///
/// Batched use never notices: a validation runs its query once per focus node, so
/// one re-preparation at a validator boundary amortizes over that validator's whole
/// focus set. What pays the full price is per-run alternation between two
/// configurations on one worker — two validators live at once, as a `sh:sparql`
/// body that re-enters validation produces. The cost there is a re-parse and
/// re-admission per run, which is strictly larger than the memo state it also
/// discards; a cache that kept one handle per configuration rather than one per
/// query text would close both, at the price of holding more caller environments
/// alive than the one this holds today.
struct PlanConfiguration {
    /// The extension environment in scope when the plan was admitted.
    env: Arc<ExtensionEnv<'static>>,
}

impl PlanConfiguration {
    /// Whether `scopes` still names the environment this plan was admitted under.
    fn still_current(&self, scopes: &AmbientScopes) -> bool {
        Arc::ptr_eq(&self.env, &scopes.env)
    }
}

/// A SHACL query prepared once, with its parameters bound and re-bound per run.
///
/// The handle behind [`run_bound_view`]. A `sh:sparql` body, a component
/// validator and a `sh:SPARQLRule` CONSTRUCT all run the SAME query text once per
/// focus node (or per value node, or per argument tuple), changing only the terms
/// pre-bound into it — which is precisely the shape
/// [`purrdf_sparql_eval::PreparedExecution`] exists for. Reaching the engine through
/// `&str` re-probed its plan cache per run, hashing the whole query text to be handed
/// back the same plan every time; reaching it through a handle parses and admits once
/// and binds a cell thereafter.
///
/// **This does not remove the per-run rewrite.** The pre-binding substitution still
/// clones the admitted algebra and rewrites it on every execution, because the handle
/// caches the plan rather than the substituted plan. What it removes is the query-text
/// hash and cache probe per run, the re-interning of the parameter NAMES, and the
/// per-run pre-binding list the `&str` door has to build.
pub(crate) struct ShaclExecution {
    /// The prepared plan and its parameter slots.
    execution: PreparedExecution,
    /// The registries `execution`'s plan was admitted under.
    prepared_under: PlanConfiguration,
    /// The shape-context names the plan was prepared with declared pre-bound
    /// ([`declared_shape_context`]).
    declared: &'static [&'static str],
}

impl ShaclExecution {
    /// Bind the parameter in `slot` to `value`.
    ///
    /// # Errors
    ///
    /// `Err(String)` if `slot` is not a declared parameter — a caller mistake about
    /// this query's own shape, refused rather than ignored.
    pub(crate) fn bind(&mut self, slot: usize, value: TermValue) -> Result<(), String> {
        self.execution.bind(slot, value).map_err(|e| e.to_string())
    }

    /// Bind the parameter in `slot` to the term `dataset` interns at `id`.
    ///
    /// The id door onto the same slot. A SHACL target resolves its focus nodes as
    /// term ids, so every `$this` binding used to pay for a `Term` and then a
    /// `TermValue` spelling of a term the dataset already holds — and the evaluator
    /// then hashed that spelling back to the very id it started from. This hands the
    /// id over instead.
    ///
    /// `dataset` must be the view this handle is about to be executed against, which
    /// is what makes the id meaningful; see
    /// [`purrdf_sparql_eval::PreparedExecution::bind_id`] for why that pairing cannot
    /// be deferred and [`crate::data::ShaclData::sparql_view_shares_core_ids`] for the
    /// one configuration in which a Core id must NOT be handed to it.
    ///
    /// # Errors
    ///
    /// `Err(String)` if `slot` is not a declared parameter — the identical refusal
    /// [`Self::bind`] gives — or if the term at `id` cannot become an algebra term.
    pub(crate) fn bind_id<D: DatasetView<ReadError = std::convert::Infallible>>(
        &mut self,
        slot: usize,
        dataset: &D,
        id: D::Id,
    ) -> Result<(), String> {
        self.execution
            .bind_id(slot, dataset, id)
            .map_err(|e| e.to_string())
    }

    /// Prepare `query` with `parameters` under the registries in `scopes`.
    ///
    /// The pre-binding rewrite binds a parameter in every property-function call in
    /// the query — an `OPTIONAL` arm, an unprojected sub-`SELECT`, an `EXISTS` body —
    /// so the plan admits calls there with the parameter bound.
    fn prepare(
        query: &str,
        parameters: &[&str],
        scopes: &AmbientScopes,
    ) -> Result<Self, crate::error::ShapesError> {
        debug_assert!(
            parameters_are_distinct(parameters),
            "a repeated parameter name has no single slot to bind and must fall back to the \
             `&str` door, which keeps a per-variable path for it"
        );
        let options = QueryOptions::new()
            .with_functions(scopes.functions())
            .with_env(&scopes.env)
            .with_declared_prebound(declared_shape_context(parameters, scopes));
        let execution = SPARQL_ENGINE
            .with(|engine| engine.prepare_execution(query, None, parameters, &options))
            .map_err(crate::xpath::query_error)?;
        Ok(Self {
            execution,
            prepared_under: scopes.plan_configuration(),
            declared: declared_shape_context(parameters, scopes),
        })
    }
}

/// Bind a focus node into `slot`: through the id door when this run's view is the
/// one the id was resolved against, and through the owned-term door otherwise.
///
/// One function rather than a conditional at each of the three validator entry
/// points, because the two doors must agree about what they bind and the cheapest
/// way to make them agree is to have one place choose. `focus_id` is `Some` exactly
/// when the caller holds an id in THIS view's id space — see
/// [`crate::data::ShaclData::sparql_view_shares_core_ids`], which is what the callers
/// ask before they fill it in.
///
/// The `None` arm is not a degraded path: a focus node that came from a
/// `sh:target`/`sh:targetNode` term, or from a SHACL-AF node expression, never had an
/// id, and the owned-term door is the correct and only door for it. What the two arms
/// differ in is cost, not answer.
///
/// # Errors
///
/// `Err(String)` if `slot` is not a declared parameter, or if the focus node cannot
/// become an algebra term.
pub(crate) fn bind_focus<D: DatasetView<ReadError = std::convert::Infallible>>(
    execution: &mut ShaclExecution,
    slot: usize,
    dataset: &D,
    focus: &Term,
    focus_id: Option<D::Id>,
) -> Result<(), String> {
    match focus_id {
        Some(id) => execution.bind_id(slot, dataset, id),
        None => execution.bind(slot, focus.to_term_value()),
    }
}

/// The shape-context names `parameters` leaves out: the ones this run has no value
/// for, because no shapes-graph IRI is set or no shape is current. Empty for a
/// parameter list without `$this`, which is no shape's query: a global
/// `sh:SPARQLRule` (run "without any pre-binding" but its template parameters) and a
/// node expression's scalar `$a0 …` probe pre-bind no shape context at all.
///
/// A shape's query — a `sh:sparql` constraint, a component validator, a shape rule —
/// always has `$this` among its parameters, and its absent shape-context names are
/// declared pre-bound anyway (`QueryOptions::declared_prebound`). A loader
/// declares the WHOLE shape context to the grouping check
/// ([`THIS_AND_SHAPE_CONTEXT`]), because whether a shapes-graph IRI is set is decided
/// per validation, not per shapes graph; so an evaluation that left an unvalued name
/// out would refuse a query its load admitted — a `$shapesGraph` read in an aggregate
/// projection, under an unnamed shapes graph. Declared, the name is one value for the
/// whole evaluation, unbound included, which is what SHACL-SPARQL makes it.
pub(crate) fn absent_shape_context(parameters: &[&str]) -> &'static [&'static str] {
    if !parameters.contains(&"this") {
        return &[];
    }
    match (
        parameters.contains(&"shapesGraph"),
        parameters.contains(&"currentShape"),
    ) {
        (true, true) => &[],
        (true, false) => &["currentShape"],
        (false, true) => &["shapesGraph"],
        (false, false) => &["shapesGraph", "currentShape"],
    }
}

/// The shape-context names a run declares pre-bound without a value: those of
/// [`absent_shape_context`], except under SHACL 1.2 SPARQL Extensions of
/// 18 September 2026, whose potentially pre-bound variables are `this`, `value` and
/// the parameters alone (Appendix A). There an unvalued `$shapesGraph` or
/// `$currentShape` is the query's own variable, which an assignment in the text binds.
fn declared_shape_context(parameters: &[&str], scopes: &AmbientScopes) -> &'static [&'static str] {
    if scopes
        .query_law
        .as_ref()
        .is_some_and(|law| law.profile().is_shacl12())
    {
        &[]
    } else {
        absent_shape_context(parameters)
    }
}

/// Whether `parameters` names every variable at most once.
///
/// A repeated name is the one pre-binding shape a handle cannot express: it has no
/// single slot to bind, so `prepare_execution` refuses it. The `&str` door SUPPORTS
/// it and has a defined answer — two seeds binding the same variable to different
/// terms are incompatible, so it keeps a per-variable path and yields the empty
/// solution.
///
/// A custom component really can produce one. Its `sh:parameter` local names are
/// checked at shapes load against a ban list holding `this`, `path`, `PATH` and
/// `value`, so those four never arrive — but `shapesGraph` and `currentShape` are not
/// on it, and SHACL pre-binds both around every validator. A parameter named either
/// reaches a validator's pre-binding list twice.
///
/// Every prepared call site therefore asks this FIRST and routes a repeated name back
/// to the `&str` door unchanged, so the handle never turns a query with a defined
/// answer into an error.
pub(crate) fn parameters_are_distinct(parameters: &[&str]) -> bool {
    parameters
        .iter()
        .enumerate()
        .all(|(index, name)| !parameters[..index].contains(name))
}

/// Run an already-bound `handle` against `dataset`, under this validation's governors
/// when one is installed.
///
/// The prepared twin of [`run_query_view`], and the ONLY place a prepared SHACL query
/// reaches the engine. It exists beside `run_query_view` rather than inside it because
/// the two doors take their plan and their bindings from different places, and it
/// routes through the same [`AmbientScopes`] and the same [`certify_governed`] so the
/// governed receipt, the registry snapshot and the trip refusal are literally the same
/// code on both.
///
/// `handle` must already carry this run's bindings. Binding is the CALLER's step
/// rather than this one's because a call site that runs the same query several times
/// over mostly-identical bindings — a component validator over a focus node's value
/// nodes, say — binds its invariant slots once and rewrites only the varying one per
/// run, and a bind callback here would force it to re-materialize every term every
/// time. What protects that is [`with_cached_execution`], which clears every slot at
/// CHECKOUT: a slot no one has written since is `None`, and the engine refuses to run
/// with a parameter unbound rather than answering from whatever a previous focus node
/// left there.
///
/// # Errors
///
/// `Err(String)` if the extension environment cannot be derived, if evaluation
/// fails, if a parameter is still unbound, or if the governed receipt says no
/// conformance verdict may be computed from this run.
fn run_bound_view<
    D: DatasetView<ReadError = std::convert::Infallible> + Sync + FocusGraphSource,
    R,
>(
    dataset: &D,
    handle: &mut ShaclExecution,
    bnode_mint_prefix: Option<&str>,
    invocation: crate::query_law::Invocation<'_>,
    visit: impl FnOnce(InternedOutcome<'_, '_, D>) -> Result<R, String>,
) -> Result<R, crate::error::ShapesError> {
    let scopes = AmbientScopes::snapshot()?;
    let options = scopes.options(dataset, &[], bnode_mint_prefix)?;
    if let Some(law) = &scopes.query_law {
        law.admit(invocation, handle.execution.query())?;
    }

    let Some(state) = scopes.governors.as_ref() else {
        return Ok(SPARQL_ENGINE
            .with(|engine| engine.execute(&mut handle.execution, dataset, &options, visit))
            .map_err(crate::xpath::query_error)??);
    };

    let outcome = SPARQL_ENGINE
        .with(|engine| {
            engine.execute_governed_in_operation(
                &mut handle.execution,
                dataset,
                &options,
                state,
                visit,
            )
        })
        .map_err(crate::xpath::query_error)?;
    certify_governed(outcome)
}

/// How many distinct query texts one worker keeps prepared.
///
/// The plan cache beside this one is keyed on query TEXT and never evicts, which is
/// correct for a fixed set of authored `sh:select` / `sh:ask` bodies and wrong for any
/// path that manufactures query text out of operand data. This cache is keyed the same
/// way and is reached from a path that DOES manufacture text — `$PATH` substitution
/// renders the shape's path into the query — so it is capped. Reaching the cap clears
/// rather than evicts, because the table is a memo of a pure preparation and losing it
/// costs re-preparation rather than a wrong answer.
const PREPARED_EXECUTION_CAP: usize = 1_024;

/// One cached handle: the parameter names it was prepared with, and the handle itself
/// when it is not checked out.
struct CachedExecution {
    /// The parameter names, in bind order. Owned, because the caller's names can be
    /// borrowed from text the caller itself minted.
    parameters: Box<[Box<str>]>,
    /// The handle, or `None` while a run holds it — see [`checkout_execution`].
    handle: Option<ShaclExecution>,
}

impl CachedExecution {
    /// Whether this entry was prepared with exactly `parameters`, in order.
    ///
    /// Compared against the BORROWED names, so a hit allocates nothing.
    fn declares(&self, parameters: &[&str]) -> bool {
        self.parameters.len() == parameters.len()
            && self
                .parameters
                .iter()
                .zip(parameters)
                .all(|(held, wanted)| &**held == *wanted)
    }
}

thread_local! {
    /// Prepared handles for the queries this worker runs, keyed by query text and
    /// parameter list.
    ///
    /// Per-worker for the same reason [`SPARQL_ENGINE`] is: SHACL fans focus nodes
    /// over the pool, a handle is `!Sync` by construction, and the engine a handle's
    /// plan belongs to is itself held per worker.
    ///
    /// Two levels rather than one composite key, because the key is a query text AND
    /// a parameter list and a hit must allocate nothing: `Box<str>: Borrow<str>` lets
    /// the outer map be probed by the borrowed text exactly as the evaluator's
    /// variable interner is, and the inner list is scanned with borrowed comparisons.
    /// A query text carries at most a handful of parameter shapes (the shape context
    /// is present or not), so the scan is over a vector of one or two.
    ///
    /// # The value is an `Option`, and that is the re-entrancy guarantee
    ///
    /// A `sh:sparql` body can re-enter SHACL validation, reach this module again, and
    /// probe this very map for the very query the outer call is mid-evaluation over.
    /// A cache that LENT its handle would hand the inner call a tree the outer call is
    /// still reading. So a run TAKES the handle out — the slot becomes `None` — and
    /// puts it back when it is done. An inner call finds `None`, reads it as a miss,
    /// and prepares its own handle; two handles for one query are simply two equal
    /// plans, and whichever is restored last is the one the next run finds.
    static PREPARED_EXECUTIONS: RefCell<FastMap<Box<str>, Vec<CachedExecution>>> =
        RefCell::new(FastMap::default());
}

/// Take this worker's handle for `(query, parameters)`, preparing one on a miss.
///
/// The `RefCell` borrow is released before preparation and before the caller runs:
/// nothing in this module may hold it across an evaluation.
fn checkout_execution(
    query: &str,
    parameters: &[&str],
    scopes: &AmbientScopes,
) -> Result<ShaclExecution, crate::error::ShapesError> {
    let cached = PREPARED_EXECUTIONS.with(|cache| {
        cache.borrow_mut().get_mut(query).and_then(|entries| {
            entries
                .iter_mut()
                .find(|entry| entry.declares(parameters))
                .and_then(|entry| entry.handle.take())
        })
    });
    let Some(mut handle) = cached else {
        // A fresh preparation starts with every slot `None` already.
        return ShaclExecution::prepare(query, parameters, scopes);
    };
    if !handle.prepared_under.still_current(scopes)
        || handle.declared != declared_shape_context(parameters, scopes)
    {
        return ShaclExecution::prepare(query, parameters, scopes);
    }
    // Every slot back to unbound, HERE, before the caller writes any of them. This is
    // what stops one focus node's term being answered for the next: a cached handle
    // still holds whatever the last checkout bound, and a caller that binds four slots
    // where the previous one bound five would otherwise run with a stale fifth. Clearing
    // at checkout makes that slot `None`, and the engine refuses an unbound parameter
    // rather than answering from it.
    handle.execution.unbind_all();
    Ok(handle)
}

/// Put `handle` back for the next run of `(query, parameters)`.
///
/// Called on BOTH the `Ok` and `Err` paths of a run: a handle dropped on the error
/// path would silently turn every later run of that query into a fresh preparation,
/// which is a performance defect that no test asserting an ANSWER could see.
///
/// Restoring into an existing slot allocates nothing; only a genuinely new
/// `(query, parameters)` pair owns its key.
fn restore_execution(query: &str, parameters: &[&str], handle: ShaclExecution) {
    PREPARED_EXECUTIONS.with(|cache| {
        let mut cache = cache.borrow_mut();
        if let Some(entries) = cache.get_mut(query) {
            if let Some(entry) = entries.iter_mut().find(|entry| entry.declares(parameters)) {
                entry.handle = Some(handle);
            } else {
                entries.push(CachedExecution {
                    parameters: own_parameters(parameters),
                    handle: Some(handle),
                });
            }
            return;
        }
        if cache.len() >= PREPARED_EXECUTION_CAP {
            cache.clear();
        }
        cache.insert(
            Box::from(query),
            vec![CachedExecution {
                parameters: own_parameters(parameters),
                handle: Some(handle),
            }],
        );
    });
}

/// The parameter names, owned, for a cache entry that is genuinely new.
fn own_parameters(parameters: &[&str]) -> Box<[Box<str>]> {
    parameters.iter().map(|name| Box::from(*name)).collect()
}

/// Check out this worker's handle for `(query, parameters)`, run `body` with it, and
/// put it back.
///
/// The entry for a call site that CANNOT hold a handle across its focus set — one
/// reached per focus node from a loop the pool fans across workers. `body` may run the
/// handle any number of times, which is what lets a validator that loops over a focus
/// node's value nodes bind its invariant slots ONCE and rewrite only the varying one
/// per run.
///
/// Every slot is unbound before `body` sees the handle; see [`checkout_execution`].
///
/// # Errors
///
/// `Err(String)` if the extension environment cannot be derived, if preparation
/// fails, or whatever `body` returns. The handle is restored on BOTH paths:
/// dropping it on the error path would silently turn every later run of that query
/// into a fresh preparation, a performance defect no test asserting an ANSWER could
/// see.
pub(crate) fn with_cached_execution<R>(
    query: &str,
    parameters: &[&str],
    body: impl FnOnce(&mut ShaclExecution) -> Result<R, crate::error::ShapesError>,
) -> Result<R, crate::error::ShapesError> {
    debug_assert!(
        parameters_are_distinct(parameters),
        "a repeated parameter name must fall back to the `&str` door"
    );
    let scopes = AmbientScopes::snapshot()?;
    let mut handle = checkout_execution(query, parameters, &scopes)?;
    let outcome = body(&mut handle);
    restore_execution(query, parameters, handle);
    outcome
}

/// [`run_bound_view`] once, over this worker's cached handle for
/// `(query, parameters)`.
///
/// The single-run shape of [`with_cached_execution`], for a call site that runs its
/// query exactly once per checkout: `bind` writes the slots, the run follows.
///
/// # Errors
///
/// As [`with_cached_execution`] and [`run_bound_view`].
#[allow(clippy::too_many_arguments)] // The prepared door needs its key, its options and its two callbacks.
fn run_cached_prepared_view<
    D: DatasetView<ReadError = std::convert::Infallible> + Sync + FocusGraphSource,
    R,
>(
    dataset: &D,
    query: &str,
    parameters: &[&str],
    bnode_mint_prefix: Option<&str>,
    invocation: crate::query_law::Invocation<'_>,
    bind: impl FnOnce(&mut ShaclExecution) -> Result<(), String>,
    visit: impl FnOnce(InternedOutcome<'_, '_, D>) -> Result<R, String>,
) -> Result<R, crate::error::ShapesError> {
    with_cached_execution(query, parameters, |handle| {
        bind(handle)?;
        run_bound_view(dataset, handle, bnode_mint_prefix, invocation, visit)
    })
}

/// Project a SELECT outcome through `project`, refusing any other query form.
///
/// A free function rather than a closure written out at each door, so the three
/// refusal wordings stay one wording however many doors there are.
fn project_solutions<'a, 'd, D: DatasetView<ReadError = std::convert::Infallible> + Sync, R>(
    outcome: InternedOutcome<'a, 'd, D>,
    project: impl FnOnce(&InternedSolutions<'a, 'd, D>) -> Result<R, String>,
) -> Result<R, String> {
    match outcome {
        InternedOutcome::Solutions(solutions) => project(&solutions),
        InternedOutcome::Boolean(_) => {
            Err("query must be a SELECT, got a boolean (ASK) result".to_owned())
        }
        InternedOutcome::Graph(_) => {
            Err("query must be a SELECT, got a graph (CONSTRUCT/DESCRIBE) result".to_owned())
        }
    }
}

/// Take an ASK outcome's boolean, refusing any other query form. See
/// [`project_solutions`].
// By value because this is passed AS a `FnOnce(InternedOutcome<'_, '_, D>) -> R`, the
// shape every run entry's `visit` has; a reference would not satisfy that bound.
#[allow(clippy::needless_pass_by_value)]
fn project_boolean<D: DatasetView<ReadError = std::convert::Infallible> + Sync>(
    outcome: InternedOutcome<'_, '_, D>,
) -> Result<bool, String> {
    match outcome {
        InternedOutcome::Boolean(answer) => Ok(answer),
        InternedOutcome::Solutions(_) => {
            Err("query must be an ASK, got a SELECT result".to_owned())
        }
        InternedOutcome::Graph(_) => {
            Err("query must be an ASK, got a graph (CONSTRUCT/DESCRIBE) result".to_owned())
        }
    }
}

/// Take a CONSTRUCT outcome's frozen graph, refusing any other query form. See
/// [`project_solutions`].
// By value for the same reason as [`project_boolean`].
#[allow(clippy::needless_pass_by_value)]
fn project_graph<D: DatasetView<ReadError = std::convert::Infallible> + Sync>(
    outcome: InternedOutcome<'_, '_, D>,
) -> Result<purrdf_sparql_eval::RetainedGraph, String> {
    match outcome {
        // Keep the original account with the shared frozen graph through rule
        // consumption; retaining copies no derived triples.
        InternedOutcome::Graph(graph) => graph.retain().map_err(|error| error.to_string()),
        InternedOutcome::Solutions(_) => {
            Err("query must be a CONSTRUCT, got a SELECT result".to_owned())
        }
        InternedOutcome::Boolean(_) => {
            Err("query must be a CONSTRUCT, got a boolean (ASK) result".to_owned())
        }
    }
}

/// Run a SELECT under SHACL-SPARQL pre-binding on this worker's cached handle.
///
/// For a call site reached per focus node from a loop the pool fans across workers,
/// where no single handle can span the focus set.
///
/// # Errors
///
/// As [`run_cached_prepared_view`], plus a non-SELECT result.
pub(crate) fn run_cached_select_with_shacl_prebinding_view<
    D: DatasetView<ReadError = std::convert::Infallible> + Sync + FocusGraphSource,
    R,
>(
    dataset: &D,
    select: &str,
    parameters: &[&str],
    bnode_mint_prefix: Option<&str>,
    invocation: crate::query_law::Invocation<'_>,
    bind: impl FnOnce(&mut ShaclExecution) -> Result<(), String>,
    project: impl FnOnce(&InternedSolutions<'_, '_, D>) -> Result<R, String>,
) -> Result<R, crate::error::ShapesError> {
    run_cached_prepared_view(
        dataset,
        select,
        parameters,
        bnode_mint_prefix,
        invocation,
        bind,
        |outcome| project_solutions(outcome, project),
    )
}

/// Run an ASK under SHACL-SPARQL pre-binding on an already-bound handle.
///
/// The door inside a [`with_cached_execution`] body, for a validator that runs its ASK
/// once per value node over slots it bound before the loop.
///
/// # Errors
///
/// As [`run_bound_view`], plus a non-ASK result.
pub(crate) fn run_bound_ask_with_shacl_prebinding_view<
    D: DatasetView<ReadError = std::convert::Infallible> + Sync + FocusGraphSource,
>(
    dataset: &D,
    handle: &mut ShaclExecution,
    invocation: crate::query_law::Invocation<'_>,
) -> Result<bool, crate::error::ShapesError> {
    run_bound_view(dataset, handle, None, invocation, project_boolean)
}

/// Run a CONSTRUCT under SHACL-SPARQL pre-binding on an already-bound handle.
///
/// `bnode_mint_prefix` is per-RUN rather than per-handle: a `sh:SPARQLRule` mints its
/// template blanks under a prefix derived from the focus node, and that prefix is
/// evaluation configuration, not part of the plan. One handle therefore serves a whole
/// focus set whose members each mint under their own prefix.
///
/// # Errors
///
/// As [`run_bound_view`], plus a non-CONSTRUCT result.
pub(crate) fn run_bound_construct_with_shacl_prebinding_view<
    D: DatasetView<ReadError = std::convert::Infallible> + Sync + FocusGraphSource,
>(
    dataset: &D,
    handle: &mut ShaclExecution,
    bnode_mint_prefix: Option<&str>,
    invocation: crate::query_law::Invocation<'_>,
) -> Result<purrdf_sparql_eval::RetainedGraph, crate::error::ShapesError> {
    run_bound_view(
        dataset,
        handle,
        bnode_mint_prefix,
        invocation,
        project_graph,
    )
}

/// An RAII scope that installs `registry` as the current SHACL-AF function table for
/// the duration of a validation, restoring the previous value on drop (so nested
/// validations compose). The engine holds this for the whole validation pass.
#[must_use]
#[derive(Debug)]
pub struct FunctionScope {
    previous: Option<Arc<BoundFunctionRegistry>>,
    /// A thread-local restoration guard must be dropped on the thread where it
    /// was created; this marker makes that invariant compile-time enforced.
    _not_send: PhantomData<Rc<()>>,
}

impl Drop for FunctionScope {
    fn drop(&mut self) {
        let restore = self.previous.take();
        CURRENT_FUNCTIONS.with(|slot| *slot.borrow_mut() = restore);
    }
}

/// The extension environment the ambient scopes describe: the relation registry a
/// lowered call resolves against and the aggregate registry a `Custom` aggregate is
/// admitted against, with this crate's base parser options.
///
/// An absent scope and the canonical empty registry are the same value here for the
/// same reason they are the same value in `run_query_view`'s options (this crate's
/// internal query seam) — there is one spelling of "nothing registered", not two.
///
/// # Errors
///
/// The original evaluator failure if a registered relation's or aggregate's
/// declaration methods panic.
pub fn current_env() -> Result<Arc<ExtensionEnv<'static>>, crate::error::ShapesError> {
    let relations = current_property_functions();
    let aggregates = current_aggregates();
    let options = current_parser_options();
    let hit = CACHED_ENV.with(|slot| {
        slot.borrow().as_ref().and_then(|cached| {
            cached.matching(relations.as_ref(), aggregates.as_ref(), options.as_ref())
        })
    });
    if let Some(env) = hit {
        return Ok(env);
    }

    // The registries are cloned out of their `Arc`s rather than shared into the
    // environment. A clone of either copies a map of `Arc<dyn …>` trait objects and
    // preserves its `RegistryId`, so the environment resolves every call to the
    // identical implementations the ambient scope holds — the clone is the same
    // registry instance for every purpose a plan's identity cares about.
    let env = Arc::new(
        ExtensionEnv::new(
            options
                .as_deref()
                .cloned()
                .unwrap_or_else(ParserOptions::default),
            relations
                .as_deref()
                .map_or(PropertyFunctionRegistry::EMPTY, Clone::clone),
            aggregates
                .as_deref()
                .map_or(AggregateRegistry::EMPTY, Clone::clone),
        )
        .map_err(OperationError::environment)?,
    );
    CACHED_ENV.with(|slot| {
        *slot.borrow_mut() = Some(CachedEnv {
            relations,
            aggregates,
            options,
            env: Arc::clone(&env),
        });
    });
    Ok(env)
}

/// The environment [`current_env`] last built, alongside the exact registry handles
/// it was built from.
///
/// Memoized because [`run_query_view`] asks once per query and a SHACL validation
/// issues one query per focus node, while the ambient registries change once per
/// validation at most. Building an environment clones both registries' maps and
/// derives the parse configuration; doing that per focus node would put a per-node
/// cost on the exact path the plan cache's reusable key buffer exists to keep
/// allocation-free.
struct CachedEnv {
    relations: Option<Arc<PropertyFunctionRegistry<'static>>>,
    aggregates: Option<Arc<AggregateRegistry>>,
    options: Option<Arc<ParserOptions>>,
    env: Arc<ExtensionEnv<'static>>,
}

impl CachedEnv {
    /// This entry's environment, if it was built from exactly these two handles.
    ///
    /// Compared by [`Arc::ptr_eq`] rather than by content, and that is sound
    /// precisely BECAUSE the entry holds the `Arc`s: a live strong reference keeps
    /// each allocation alive, so an address cannot be recycled underneath the
    /// comparison while the entry is cached — which is the hazard that makes pointer
    /// identity unusable in general.
    fn matching(
        &self,
        relations: Option<&Arc<PropertyFunctionRegistry<'static>>>,
        aggregates: Option<&Arc<AggregateRegistry>>,
        options: Option<&Arc<ParserOptions>>,
    ) -> Option<Arc<ExtensionEnv<'static>>> {
        fn same<T>(left: Option<&Arc<T>>, right: Option<&Arc<T>>) -> bool {
            match (left, right) {
                (None, None) => true,
                (Some(a), Some(b)) => Arc::ptr_eq(a, b),
                _ => false,
            }
        }
        (same(self.relations.as_ref(), relations)
            && same(self.aggregates.as_ref(), aggregates)
            && same(self.options.as_ref(), options))
        .then(|| Arc::clone(&self.env))
    }
}

/// Bind `shapes`' function bodies and validation request against the environment currently in
/// force — the only route from a parsed shapes graph's declarations to something
/// the evaluator will accept.
///
/// Binding is deliberately NOT done at shapes-load time. A `Shapes` value is parsed
/// once and validated many times, each validation under whatever relation registry
/// its caller installed; there is no single parse of a body that is correct for all
/// of them, and the parse that used to happen at load time was correct for none of
/// them that used a relation. It happens here, where the declarations and the
/// environment finally meet.
/// `shapes_graph` is the executing binding's graph placement, when supplied;
/// otherwise the parsed shapes' placement applies. The query still supplies its
/// own fresh focus graph. Raw SPARQL engine binding supplies no SHACL request.
///
/// Repeated calls under the same environment are cheap rather than wasteful: the
/// engine's plan cache is keyed on the body text and the environment's identity, so
/// the second bind of a body is a cache hit and reuses the first bind's prepared,
/// feasibility-ordered plan.
///
/// # Errors
///
/// A typed native diagnostic naming the function whose body failed to parse or to admit — a body
/// naming a declared-but-unregistered relation IRI, or one whose relation chain no
/// declared access mode can serve, fails HERE, once, rather than per row during
/// evaluation.
pub fn bind_in_current_env(
    shapes: &crate::shapes::Shapes,
    shapes_graph: Option<&str>,
) -> Result<Arc<BoundFunctionRegistry>, crate::error::ShapesError> {
    let functions = &shapes.functions;
    let shapes_graph = shapes_graph.or(shapes.shapes_graph.as_deref());
    // Nothing declared, nothing to bind — and an empty bound registry is compatible
    // with every environment, because it bound no body and so cannot have bound one
    // against the wrong one (see `BoundFunctionRegistry::EMPTY`).
    //
    // Taken BEFORE the environment is built, not after, and that is the whole point
    // of the exit: constructing an environment computes two registry fingerprints
    // and a content digest, and a shapes graph that declares no `sh:SPARQLFunction`
    // — which is most of them — must not pay for a seam it does not use. One shared
    // value rather than a fresh allocation per call, for the same reason every other
    // canonical empty registry in this workspace is shared.
    static EMPTY: LazyLock<Arc<BoundFunctionRegistry>> =
        LazyLock::new(|| Arc::new(BoundFunctionRegistry::EMPTY));
    if functions.is_empty() {
        return Ok(Arc::clone(&EMPTY));
    }
    let env = current_env()?;
    // The orchestration scope already owns this immutable binding. Reuse it in
    // focus chunks instead of cloning declarations and rescanning shape-class
    // edges per shape. Every match is about original owners and request law;
    // no data graph or conformance answer is retained here.
    if let Some(bound) = CURRENT_FUNCTIONS.with(|slot| {
        let slot = slot.borrow();
        let bound = slot.as_ref()?;
        let request = bound.owned_invocation_context::<FunctionRequest>()?;
        (request.matches(shapes, shapes_graph) && bound.admits(&env)).then(|| Arc::clone(bound))
    }) {
        return Ok(bound);
    }
    let mut effective = functions.as_ref().clone();
    if shapes
        .validation_options
        .shacl_profile
        .reads_november_draft_semantics()
        && let Some(bodies) = shapes.owner.list_function_bodies.get()
    {
        for (iri, weak) in bodies {
            if let Some(body) = weak.upgrade() {
                effective.set_expr_arity_if_same_body(
                    iri,
                    &body,
                    purrdf_sparql_eval::Arity::AtLeast(0),
                );
            }
        }
    }
    let bound = SPARQL_ENGINE
        .with(|engine| engine.bind_functions(effective, &env))
        .map_err(OperationError::binding)?;
    if !bound.requires_focus_graph()
        && shapes.validation_options.is_default()
        && shapes_graph.is_none()
    {
        return Ok(Arc::new(bound));
    }
    let subclasses = crate::engine::request_subclasses(shapes);
    Ok(Arc::new(bound.with_invocation_context(|registry| {
        FunctionRequest {
            registry: Arc::new(registry),
            declarations: Arc::downgrade(functions),
            shapes_source: Arc::downgrade(&shapes.shapes_dataset),
            request: shapes.validation_options.clone(),
            shapes_graph: shapes_graph.map(Arc::from),
            subclasses,
        }
    })))
}

/// The request is retained with the bound registry; the graph is supplied anew
/// by each query. Function declarations continue to retain their original model.
#[derive(Debug)]
pub(crate) struct FunctionRequest {
    registry: Arc<BoundFunctionRegistry>,
    declarations: std::sync::Weak<purrdf_sparql_eval::UserFunctionRegistry>,
    shapes_source: std::sync::Weak<RdfDataset>,
    pub(crate) request: crate::engine::ValidationRequest,
    shapes_graph: Option<Arc<str>>,
    subclasses: Option<Box<crate::data::ClassSupplement>>,
}

impl FunctionRequest {
    fn matches(&self, shapes: &crate::shapes::Shapes, graph: Option<&str>) -> bool {
        // Weak anchors preserve allocation identity without retaining the raw
        // shape acquisition. Its payload may drop when only bindings remain.
        self.declarations.as_ptr() == Arc::as_ptr(&shapes.functions)
            && self.shapes_source.as_ptr() == Arc::as_ptr(&shapes.shapes_dataset)
            && self.request.same_options(&shapes.validation_options)
            && self.shapes_graph.as_deref() == graph
    }
    pub(crate) fn enter(call: &purrdf_sparql_eval::ExprFnCall<'_>) -> Option<FunctionScope> {
        let context = call.invocation_context::<Self>()?;
        Some(enter_function_scope(Arc::clone(&context.registry)))
    }

    pub(crate) fn store(
        call: &purrdf_sparql_eval::ExprFnCall<'_>,
    ) -> Result<crate::data::ShaclData, crate::ShapesError> {
        let context = call.invocation_context::<Self>();
        let store = crate::data::ShaclData::new(
            Arc::clone(call.focus_graph),
            Arc::clone(call.focus_graph),
            None,
        )
        .with_shapes_graph(context.and_then(|context| context.shapes_graph.clone()));
        match context.and_then(|context| context.subclasses.as_deref()) {
            Some(subclasses) => subclasses.apply(&store, ::purrdf_rdf::ir::ViewLimits::default()),
            _ => Ok(store),
        }
    }

    pub(crate) fn guard(
        call: &purrdf_sparql_eval::ExprFnCall<'_>,
    ) -> crate::expression::RecursionGuard {
        let guard = crate::expression::RecursionGuard::with_depth(call.depth);
        match call.invocation_context::<Self>() {
            Some(context) => guard.with_request(&context.request),
            None => guard,
        }
    }
}

/// Install `registry` as the current SHACL-AF function table, returning a guard that
/// restores the previous table when dropped.
///
/// Takes a [`BoundFunctionRegistry`], not a [`purrdf_sparql_eval::UserFunctionRegistry`]: a function
/// body is SPARQL, so which of its predicate IRIs are calls to registered relations
/// is decided by the extension environment in force, and a registry that has not
/// been bound to one has no answer to that question. Requiring the bound form here
/// is what makes "installed but never bound" unrepresentable rather than a runtime
/// check somebody has to remember. Use [`bind_in_current_env`] to get one.
pub fn enter_function_scope(registry: Arc<BoundFunctionRegistry>) -> FunctionScope {
    let previous = CURRENT_FUNCTIONS.with(|slot| slot.borrow_mut().replace(registry));
    FunctionScope {
        previous,
        _not_send: PhantomData,
    }
}

/// An RAII scope that installs `registry` as the current property-function table for
/// the duration of a validation, restoring the previous value on drop (so nested
/// validations compose). The exact twin of [`FunctionScope`].
#[must_use]
#[derive(Debug)]
pub struct PropertyFunctionScope {
    previous: Option<Arc<PropertyFunctionRegistry<'static>>>,
    /// A thread-local restoration guard must be dropped on the thread where it
    /// was created; this marker makes that invariant compile-time enforced.
    _not_send: PhantomData<Rc<()>>,
}

impl Drop for PropertyFunctionScope {
    fn drop(&mut self) {
        let restore = self.previous.take();
        CURRENT_PROPERTY_FUNCTIONS.with(|slot| *slot.borrow_mut() = restore);
    }
}

/// Install `registry` as the current property-function table, returning a guard that
/// restores the previous table when dropped.
pub fn enter_property_function_scope(
    registry: Arc<PropertyFunctionRegistry<'static>>,
) -> PropertyFunctionScope {
    let previous = CURRENT_PROPERTY_FUNCTIONS.with(|slot| slot.borrow_mut().replace(registry));
    PropertyFunctionScope {
        previous,
        _not_send: PhantomData,
    }
}

/// The property-function table installed on this thread, if a validation installed
/// one.
///
/// Read on the orchestrating thread and handed to each focus worker's
/// [`enter_property_function_scope`], because a thread-local is not visible from the
/// threads a worker pool forks — the same reason [`current_governors`] exists.
#[must_use]
pub fn current_property_functions() -> Option<Arc<PropertyFunctionRegistry<'static>>> {
    CURRENT_PROPERTY_FUNCTIONS.with(|slot| slot.borrow().clone())
}

/// An RAII scope that installs `registry` as the current custom-aggregate table for
/// the duration of a validation, restoring the previous value on drop (so nested
/// validations compose). The exact twin of [`PropertyFunctionScope`].
#[must_use]
#[derive(Debug)]
pub struct AggregateScope {
    previous: Option<Arc<AggregateRegistry>>,
    /// A thread-local restoration guard must be dropped on the thread where it
    /// was created; this marker makes that invariant compile-time enforced.
    _not_send: PhantomData<Rc<()>>,
}

impl Drop for AggregateScope {
    fn drop(&mut self) {
        let restore = self.previous.take();
        CURRENT_AGGREGATES.with(|slot| *slot.borrow_mut() = restore);
    }
}

/// Install `registry` as the current custom-aggregate table, returning a guard that
/// restores the previous table when dropped.
pub fn enter_aggregate_scope(registry: Arc<AggregateRegistry>) -> AggregateScope {
    let previous = CURRENT_AGGREGATES.with(|slot| slot.borrow_mut().replace(registry));
    AggregateScope {
        previous,
        _not_send: PhantomData,
    }
}

/// An RAII scope that installs `options` as the base parser options for the duration
/// of a validation, restoring the previous value on drop (so nested validations
/// compose). The exact twin of [`AggregateScope`].
#[must_use]
#[derive(Debug)]
pub struct ParserOptionsScope {
    previous: Option<Arc<ParserOptions>>,
    /// A thread-local restoration guard must be dropped on the thread where it
    /// was created; this marker makes that invariant compile-time enforced.
    _not_send: PhantomData<Rc<()>>,
}

impl Drop for ParserOptionsScope {
    fn drop(&mut self) {
        let restore = self.previous.take();
        CURRENT_PARSER_OPTIONS.with(|slot| *slot.borrow_mut() = restore);
    }
}

/// Install `options` as the base parser options every SHACL SPARQL parse in this
/// validation reads, returning a guard that restores the previous value when dropped.
///
/// This is how a host declares a NAMESPACE — of relations
/// ([`ParserOptions::property_fn_namespaces`]) or of extension functions
/// ([`ParserOptions::extension_fn_namespaces`]) — to the SHACL surface. Registering a
/// relation is enough to have its exact IRI recognized; declaring a namespace is how a
/// host says "every IRI under this prefix is a call, and one I have not registered is
/// a hard error rather than a silent data triple".
///
/// The registry-derived exact IRIs and these caller-declared namespaces are UNIONED,
/// never conflated — see
/// [`ExtensionEnv::new`](purrdf_sparql_eval::ExtensionEnv::new) for why folding a
/// registered IRI in as a prefix would hijack an unrelated, merely-same-prefixed data
/// predicate.
pub fn enter_parser_options_scope(options: Arc<ParserOptions>) -> ParserOptionsScope {
    let previous = CURRENT_PARSER_OPTIONS.with(|slot| slot.borrow_mut().replace(options));
    ParserOptionsScope {
        previous,
        _not_send: PhantomData,
    }
}

/// The base parser options installed on this thread, if a validation installed any.
///
/// An absent scope and [`ParserOptions::default`] are the same value for every
/// purpose a parse cares about — neither declares a namespace — so there is one
/// spelling of "nothing declared, not two.
#[must_use]
pub fn current_parser_options() -> Option<Arc<ParserOptions>> {
    CURRENT_PARSER_OPTIONS.with(|slot| slot.borrow().clone())
}

/// The custom-aggregate table installed on this thread, if a validation installed
/// one.
///
/// Read on the orchestrating thread and handed to each focus worker's
/// [`enter_aggregate_scope`], because a thread-local is not visible from the
/// threads a worker pool forks — the same reason [`current_governors`] exists.
#[must_use]
pub fn current_aggregates() -> Option<Arc<AggregateRegistry>> {
    CURRENT_AGGREGATES.with(|slot| slot.borrow().clone())
}

/// An RAII scope that publishes the custom node-expression function call depth in
/// force on this thread, restoring the previous value on drop.
///
/// Installed around every custom-function body evaluation, so a `sh:select` body
/// inside that function starts its query at the depth the caller had reached rather
/// than at zero. See `CURRENT_CALL_DEPTH` for why the counter has to survive the
/// trip out of this evaluator and back.
#[must_use]
#[derive(Debug)]
pub struct CallDepthScope {
    previous: u32,
    /// A thread-local restoration guard must be dropped on the thread where it was
    /// created; this marker makes that invariant compile-time enforced.
    _not_send: PhantomData<Rc<()>>,
}

impl Drop for CallDepthScope {
    fn drop(&mut self) {
        let restore = self.previous;
        CURRENT_CALL_DEPTH.with(|slot| slot.set(restore));
    }
}

/// Publish `depth` as the custom-function call depth in force on this thread,
/// returning a guard that restores the previous depth when dropped.
pub fn enter_call_depth_scope(depth: u32) -> CallDepthScope {
    let previous = CURRENT_CALL_DEPTH.with(|slot| slot.replace(depth));
    CallDepthScope {
        previous,
        _not_send: PhantomData,
    }
}

/// The custom-function call depth in force on this thread (`0` outside any custom
/// function body).
#[must_use]
pub fn current_call_depth() -> u32 {
    CURRENT_CALL_DEPTH.with(std::cell::Cell::get)
}

/// Whether the selected law pre-binds the shape context at all. SHACL 1.2 SPARQL
/// Extensions of 18 September 2026 does not: its potentially pre-bound variables are
/// `this`, `value` and the parameters (Appendix A), so `$shapesGraph` and
/// `$currentShape` are the query's own variables there, valued or not. The
/// compatibility law and the 2017 Recommendation pre-bind both.
fn law_binds_shape_context() -> bool {
    crate::query_law::current().is_none_or(|law| !law.profile().is_shacl12())
}

/// The shape context the selected law pre-binds: as given, or none under a law that
/// pre-binds none ([`law_binds_shape_context`]). Every helper below reads the context
/// through this, so a name list and its value list cannot disagree.
fn bound_shape_context<'a, 't>(
    shapes_graph_iri: Option<&'a str>,
    current_shape: Option<&'t Term>,
) -> (Option<&'a str>, Option<&'t Term>) {
    if law_binds_shape_context() {
        (shapes_graph_iri, current_shape)
    } else {
        (None, None)
    }
}

/// Append the SHACL-SPARQL *shape context* pre-bindings — `$shapesGraph` and
/// `$currentShape` — to a substitution buffer the caller owns.
///
/// It is the CALLER's buffer, deliberately. These two bindings are constants of
/// the shape, so appending them inside the run helper meant re-allocating both
/// names, and copying every substitution the caller had already built, once per
/// focus node (or, on the custom-component ASK path, once per VALUE NODE). A
/// caller that runs the same query for many nodes now builds the whole
/// substitution list once and overwrites only the cells that actually vary.
pub(crate) fn push_shape_context(
    subs: &mut Vec<Prebinding<'_>>,
    shapes_graph_iri: Option<&str>,
    current_shape: Option<&Term>,
) {
    let (shapes_graph_iri, current_shape) = bound_shape_context(shapes_graph_iri, current_shape);
    if let Some(iri) = shapes_graph_iri {
        subs.push(Prebinding {
            variable: "shapesGraph",
            value: TermValue::Iri(iri.to_owned()),
        });
    }
    if let Some(shape) = current_shape {
        subs.push(Prebinding {
            variable: "currentShape",
            value: shape.to_term_value(),
        });
    }
}

/// `$this` and the shape-context names, the variables SHACL-SPARQL pre-binds around
/// a query that runs per focus node; the shape context alone is `[1..]`.
///
/// A loader declares them to the parser
/// (`SparqlParser::with_prebound_variables`) when it validates such a query, so the
/// grouping check reads them as the constants they are during evaluation.
pub(crate) const THIS_AND_SHAPE_CONTEXT: [&str; 3] = ["this", "shapesGraph", "currentShape"];

/// The names a node expression's query finds pre-bound when it runs: `$this` (the
/// focus node), and `scope` — the names the expression's context binds (`value` inside
/// an `sh:expression` constraint, a custom function's argument names inside its body,
/// a free evaluation's caller scope; see `Parser::node_expr_scope`).
///
/// Exactly the set the evaluation binds (`crate::expression`'s `NodeExpr::Select`
/// arm): a node expression runs with no shape context, so `$shapesGraph` and
/// `$currentShape` are not among them. A load-time parse declares exactly these to
/// the grouping check (`SparqlParser::with_prebound_variables`), so a query the load
/// admits is a query the evaluation admits, and one reading a name nothing binds is
/// refused at load exactly as it would be at evaluation.
pub(crate) fn node_expression_prebound_names(scope: &[String]) -> Vec<&str> {
    let mut names: Vec<&str> = vec![THIS_AND_SHAPE_CONTEXT[0]];
    names.extend(scope.iter().map(String::as_str));
    names
}

/// The shape-context parameter NAMES, appended in exactly the order
/// [`push_shape_context`] pushes their values.
///
/// The prepared door needs the name list before it has any values, and the two lists
/// must agree position for position or a run binds `$currentShape`'s term into
/// `$shapesGraph`'s slot. Kept immediately beside [`push_shape_context`] for that
/// reason, and checked against it by `shape_context_names_match_push_shape_context`.
pub(crate) fn push_shape_context_names(
    names: &mut Vec<&str>,
    shapes_graph_iri: Option<&str>,
    current_shape: Option<&Term>,
) {
    let (shapes_graph_iri, current_shape) = bound_shape_context(shapes_graph_iri, current_shape);
    if shapes_graph_iri.is_some() {
        names.push("shapesGraph");
    }
    if current_shape.is_some() {
        names.push("currentShape");
    }
}

/// The parameter names for a query whose pre-bindings are `$this` and the shape
/// context — the shape [`eval_sparql_constraint_view`] has.
///
/// Returned as one of four `'static` slices rather than built, because this is read
/// once per FOCUS NODE and building a two-element list there is the per-focus-node
/// allocation the prepared door exists to remove.
pub(crate) fn this_and_shape_context_names(
    shapes_graph_iri: Option<&str>,
    current_shape: Option<&Term>,
) -> &'static [&'static str] {
    let (shapes_graph_iri, current_shape) = bound_shape_context(shapes_graph_iri, current_shape);
    match (shapes_graph_iri.is_some(), current_shape.is_some()) {
        (false, false) => &["this"],
        (true, false) => &["this", "shapesGraph"],
        (false, true) => &["this", "currentShape"],
        (true, true) => &["this", "shapesGraph", "currentShape"],
    }
}

/// Bind the shape-context VALUES into `execution`, starting at `slot`, in exactly the
/// order [`push_shape_context_names`] declared their names.
///
/// Returns the next free slot, so a caller with trailing parameters can continue.
///
/// # Errors
///
/// `Err(String)` if a slot is not a declared parameter of `execution` — which means
/// the name list and the value list disagree, the one mistake this pairing exists to
/// make impossible.
pub(crate) fn bind_shape_context(
    execution: &mut ShaclExecution,
    mut slot: usize,
    shapes_graph_iri: Option<&str>,
    current_shape: Option<&Term>,
) -> Result<usize, String> {
    let (shapes_graph_iri, current_shape) = bound_shape_context(shapes_graph_iri, current_shape);
    if let Some(iri) = shapes_graph_iri {
        execution.bind(slot, TermValue::Iri(iri.to_owned()))?;
        slot += 1;
    }
    if let Some(shape) = current_shape {
        execution.bind(slot, shape.to_term_value())?;
        slot += 1;
    }
    Ok(slot)
}

/// Run a SELECT query and project its interned solutions through `project`.
///
/// A non-SELECT result is refused here rather than inside each caller, so the
/// three wordings stay one wording.
fn run_select_view<
    D: DatasetView<ReadError = std::convert::Infallible> + Sync + FocusGraphSource,
    R,
>(
    dataset: &D,
    select: &str,
    substitutions: &[Prebinding<'_>],
    declared_prebound: &[&str],
    invocation: crate::query_law::Invocation<'_>,
    project: impl FnOnce(&InternedSolutions<'_, '_, D>) -> Result<R, String>,
) -> Result<R, crate::error::ShapesError> {
    run_query_view(
        dataset,
        select,
        substitutions,
        declared_prebound,
        None,
        invocation,
        |outcome| project_solutions(outcome, project),
    )
}

/// Run a SELECT query over the dataset using the generic SPARQL `query` path
/// with variable substitutions, projecting its interned solutions.
///
/// This is the path used by SHACL-AF node expressions (scalar, aggregate,
/// order-by). It applies the one pre-binding rewrite every lane takes, and declares
/// `declared_prebound` to the parser as names the caller binds.
pub(crate) fn run_select_generic_view<
    D: DatasetView<ReadError = std::convert::Infallible> + Sync + FocusGraphSource,
    R,
>(
    dataset: &D,
    select: &str,
    substitutions: &[Prebinding<'_>],
    declared_prebound: &[&str],
    invocation: crate::query_law::Invocation<'_>,
    project: impl FnOnce(&InternedSolutions<'_, '_, D>) -> Result<R, String>,
) -> Result<R, crate::error::ShapesError> {
    run_select_view(
        dataset,
        select,
        substitutions,
        declared_prebound,
        invocation,
        project,
    )
}

/// Run a SELECT query over the dataset using SHACL-SPARQL pre-binding semantics,
/// projecting its interned solutions.
///
/// `substitutions` is the COMPLETE pre-binding list, shape context included; see
/// [`push_shape_context`] for why it is assembled by the caller.
pub(crate) fn run_select_with_shacl_prebinding_view<
    D: DatasetView<ReadError = std::convert::Infallible> + Sync + FocusGraphSource,
    R,
>(
    dataset: &D,
    select: &str,
    substitutions: &[Prebinding<'_>],
    bnode_mint_prefix: Option<&str>,
    invocation: crate::query_law::Invocation<'_>,
    project: impl FnOnce(&InternedSolutions<'_, '_, D>) -> Result<R, String>,
) -> Result<R, crate::error::ShapesError> {
    run_query_view(
        dataset,
        select,
        substitutions,
        &[],
        bnode_mint_prefix,
        invocation,
        |outcome| project_solutions(outcome, project),
    )
}

/// Run an ASK query using SHACL-SPARQL pre-binding semantics.
///
/// An ASK materializes NO rows on any path: the evaluator answers the boolean from
/// the emptiness of the solution bag and never crosses a cell into the egress
/// model. It still runs through [`run_query_view`] rather than beside it, because
/// the one-door property is about where SHACL may reach the engine, not about
/// which results are expensive.
///
/// `substitutions` is the COMPLETE pre-binding list, shape context included; see
/// [`push_shape_context`].
pub(crate) fn run_ask_with_shacl_prebinding_view<
    D: DatasetView<ReadError = std::convert::Infallible> + Sync + FocusGraphSource,
>(
    dataset: &D,
    ask: &str,
    substitutions: &[Prebinding<'_>],
    invocation: crate::query_law::Invocation<'_>,
) -> Result<bool, crate::error::ShapesError> {
    run_query_view(
        dataset,
        ask,
        substitutions,
        &[],
        None,
        invocation,
        project_boolean,
    )
}

/// The number of query plans this thread's SHACL engine has memoized.
///
/// The plan cache is keyed on query TEXT and never evicts, which is correct for
/// a fixed set of authored `sh:select` / `sh:ask` / CONSTRUCT bodies and wrong
/// for any path that manufactures query text out of operand data — that path
/// would grow the cache with the INPUT. Exposed so the aggregate/order-by
/// evaluation path can pin "manufactures no query text" as a test.
#[cfg(test)]
fn cached_plan_count() -> usize {
    SPARQL_ENGINE.with(NativeSparqlEngine::cached_plan_count)
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use ::purrdf_rdf::RdfDataset;

    use super::*;
    use crate::report::Severity;
    use crate::term::{Literal, NamedNode, Term};

    /// Build a tiny frozen dataset from a slice of N-Triples lines.
    fn dataset_from_ntriples(lines: &[&str]) -> Arc<RdfDataset> {
        let ntriples = lines.join("\n");
        if ntriples.is_empty() {
            return crate::text_ingest::parse_ntriples_to_dataset("").expect("empty dataset");
        }
        crate::text_ingest::parse_ntriples_to_dataset(&ntriples).expect("valid N-Triples")
    }

    fn named_term(iri: &str) -> Term {
        Term::NamedNode(NamedNode::new_unchecked(iri))
    }

    fn dummy_shape() -> Term {
        named_term("http://example.org/Shape")
    }

    fn dummy_component() -> NamedNode {
        NamedNode::new_unchecked("http://www.w3.org/ns/shacl#SPARQLConstraintComponent")
    }

    // ── the shape-context name/value pairing ─────────────────────────────────

    /// **The name list and the value list agree, position for position, in all four
    /// shapes the context can take.**
    ///
    /// [`push_shape_context`] pushes VALUES and [`push_shape_context_names`] pushes
    /// NAMES, for the `&str` door and the prepared door respectively. Nothing in the
    /// type system relates them: they are two functions that happen to contain the
    /// same two `if let`s in the same order. If one gains a pre-binding the other
    /// does not, or gains it in the other order, a prepared run binds
    /// `$currentShape`'s term into `$shapesGraph`'s slot and answers a query nobody
    /// wrote — silently, because both terms are perfectly valid IRIs and the query
    /// still runs.
    ///
    /// [`this_and_shape_context_names`] is the third spelling, four `'static` slices
    /// chosen by a match, and it must agree with both.
    #[test]
    fn shape_context_names_match_push_shape_context() {
        let shape = dummy_shape();
        let iri = "http://example.org/shapes-graph";
        for graph in [None, Some(iri)] {
            for current in [None, Some(&shape)] {
                let mut values: Vec<Prebinding<'_>> = Vec::new();
                push_shape_context(&mut values, graph, current);

                let mut names: Vec<&str> = Vec::new();
                push_shape_context_names(&mut names, graph, current);

                let pushed: Vec<&str> = values.iter().map(|sub| sub.variable).collect();
                assert_eq!(
                    pushed,
                    names,
                    "push_shape_context and push_shape_context_names disagree for \
                     (shapes_graph = {graph:?}, current_shape = {})",
                    current.is_some()
                );

                let combined = this_and_shape_context_names(graph, current);
                let mut expected: Vec<&str> = vec!["this"];
                expected.extend_from_slice(&names);
                assert_eq!(
                    combined,
                    expected.as_slice(),
                    "this_and_shape_context_names disagrees for (shapes_graph = \
                     {graph:?}, current_shape = {})",
                    current.is_some()
                );
            }
        }
    }

    /// **A repeated parameter name is detected, and a neighbouring distinct one is
    /// not.**
    ///
    /// The predicate every prepared call site consults before choosing its door. The
    /// false case is the one that matters: over-reporting a duplicate would route a
    /// perfectly ordinary component down the `&str` door forever, which nothing else
    /// here would notice.
    #[test]
    fn parameters_are_distinct_separates_a_repeat_from_a_neighbour() {
        assert!(parameters_are_distinct(&[]));
        assert!(parameters_are_distinct(&["this", "value", "flag"]));
        assert!(!parameters_are_distinct(&["this", "value", "value"]));
        assert!(!parameters_are_distinct(&["this", "value", "this"]));
        // A name that merely CONTAINS another is not a repeat.
        assert!(parameters_are_distinct(&["value", "values", "value2"]));
    }

    // ── eval_target ───────────────────────────────────────────────────────────

    #[test]
    fn eval_target_returns_foo_instances() {
        let dataset = dataset_from_ntriples(&[
            "<http://example.org/a> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://example.org/Foo> .",
            "<http://example.org/b> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://example.org/Foo> .",
            "<http://example.org/c> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://example.org/Bar> .",
        ]);

        let select = "SELECT ?this WHERE { ?this <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://example.org/Foo> }";
        let nodes = eval_target(&dataset, select, &[]).expect("eval_target must succeed");

        assert_eq!(nodes.len(), 2, "exactly two Foo instances");
        assert!(nodes.contains(&named_term("http://example.org/a")));
        assert!(nodes.contains(&named_term("http://example.org/b")));
        assert!(!nodes.contains(&named_term("http://example.org/c")));
        // Verify sorted order.
        let sorted = {
            let mut v = nodes.clone();
            crate::term::sort_terms_canonical(&mut v);
            v
        };
        assert_eq!(nodes, sorted, "result must be sorted");
    }

    #[test]
    fn eval_target_deduplicates() {
        let dataset = dataset_from_ntriples(&[]);
        let select =
            "SELECT ?this WHERE { VALUES ?this { <http://example.org/x> <http://example.org/x> } }";
        let nodes = eval_target(&dataset, select, &[]).expect("eval_target must succeed");
        assert_eq!(nodes.len(), 1, "duplicate binding must be deduped");
    }

    // ── eval_sparql_constraint ────────────────────────────────────────────────

    #[test]
    fn eval_sparql_constraint_self_reference() {
        let dataset = dataset_from_ntriples(&[
            "<http://example.org/self-node> <http://example.org/self> <http://example.org/self-node> .",
        ]);

        let select = "SELECT $this WHERE { $this <http://example.org/self> $this }";

        // Focus = the self-referencing node → one result.
        let focus_self = named_term("http://example.org/self-node");
        let results = eval_sparql_constraint(
            &dataset,
            &focus_self,
            select,
            &dummy_component(),
            &dummy_shape(),
            &Severity::Violation,
            &[],
            &[],
            None,
            None,
        )
        .expect("eval must succeed for self-referencing focus");
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].focus_node, focus_self);
        assert_eq!(results[0].severity, Severity::Violation);
        assert_eq!(results[0].result_path, None);
        // SHACL-SPARQL §5.3.1: no ?value binding ⇒ sh:value defaults to the
        // focus node ($this).
        assert_eq!(results[0].value, Some(focus_self));

        // Focus = an unrelated node → zero results.
        let focus_other = named_term("http://example.org/other");
        let results_other = eval_sparql_constraint(
            &dataset,
            &focus_other,
            select,
            &dummy_component(),
            &dummy_shape(),
            &Severity::Violation,
            &[],
            &[],
            None,
            None,
        )
        .expect("eval must succeed for non-matching focus");
        assert_eq!(results_other.len(), 0);
    }

    // ── sh:message templating on the sh:sparql path (SHACL-SPARQL §5.3.3) ─────
    //
    // `{$path}` / `{$value}` used to ship unsubstituted in
    // `sh:resultMessage` because the caller's message string was cloned once per
    // row while the row's own bindings sat unread. The substitution itself has
    // always existed (`components::substitute_message_templates`) — it was only
    // ever reached from the CUSTOM COMPONENT path, never from `sh:sparql`.
    //
    // Per AGENTS.md's refusal rule these tests pin BOTH directions: the
    // placeholders that must now resolve, and the neighbouring ones that must
    // still be left alone rather than blanked or refused.

    /// A three-line dataset whose subject carries two typed and one plain literal.
    fn message_template_dataset() -> Arc<RdfDataset> {
        dataset_from_ntriples(&[
            "<http://example.org/s> <http://www.w3.org/2000/01/rdf-schema#label> \"Stakeholder requirement\" .",
        ])
    }

    /// The reported constraint shape, reduced to its essentials:
    /// project `?path` and `?value`, and reference both from `sh:message`.
    const UNTYPED_LITERAL_SELECT: &str = "SELECT $this ?path ?value WHERE { \
         $this ?path ?value . FILTER(isLiteral(?value)) \
         FILTER(DATATYPE(?value) = <http://www.w3.org/2001/XMLSchema#string>) }";

    #[test]
    fn eval_sparql_constraint_message_substitutes_path_and_value() {
        let dataset = message_template_dataset();
        let focus = named_term("http://example.org/s");
        let message =
            "Property {$path} contains an untyped plain string literal: '{$value}'.".to_owned();

        let results = eval_sparql_constraint(
            &dataset,
            &focus,
            UNTYPED_LITERAL_SELECT,
            &dummy_component(),
            &dummy_shape(),
            &Severity::Violation,
            &[Literal::new_simple_literal(message.as_str())],
            &[],
            None,
            None,
        )
        .expect("eval must succeed");

        assert_eq!(results.len(), 1, "exactly one untyped literal");
        assert_eq!(
            results[0].messages.first().map(Literal::value),
            Some(
                "Property http://www.w3.org/2000/01/rdf-schema#label contains an untyped \
                 plain string literal: 'Stakeholder requirement'."
            ),
            "both {{$path}} and {{$value}} must be substituted from the solution"
        );
        // The verdict itself was never wrong; assert it did not move.
        assert_eq!(
            results[0].result_path,
            Some(named_term("http://www.w3.org/2000/01/rdf-schema#label"))
        );
        assert_eq!(results[0].severity, Severity::Violation);
    }

    #[test]
    fn eval_sparql_constraint_message_accepts_question_mark_sigil() {
        // §5.3.3 defines BOTH `{?var}` and `{$var}`. The reporter used `{$…}`;
        // a fix that only handled that sigil would silently keep half the bug.
        let dataset = message_template_dataset();
        let focus = named_term("http://example.org/s");
        let message = "value is '{?value}'".to_owned();

        let results = eval_sparql_constraint(
            &dataset,
            &focus,
            UNTYPED_LITERAL_SELECT,
            &dummy_component(),
            &dummy_shape(),
            &Severity::Violation,
            &[Literal::new_simple_literal(message.as_str())],
            &[],
            None,
            None,
        )
        .expect("eval must succeed");
        assert_eq!(
            results[0].messages.first().map(Literal::value),
            Some("value is 'Stakeholder requirement'")
        );
    }

    #[test]
    fn eval_sparql_constraint_message_substitutes_this_even_when_unprojected() {
        // `$this` is PRE-BOUND to the focus node before the query runs, so it is
        // available to the template whether or not the SELECT projects it.
        let dataset = message_template_dataset();
        let focus = named_term("http://example.org/s");
        let message = "focus {$this} failed".to_owned();

        let results = eval_sparql_constraint(
            &dataset,
            &focus,
            "SELECT ?value WHERE { $this ?path ?value }",
            &dummy_component(),
            &dummy_shape(),
            &Severity::Violation,
            &[Literal::new_simple_literal(message.as_str())],
            &[],
            None,
            None,
        )
        .expect("eval must succeed");
        assert_eq!(
            results[0].messages.first().map(Literal::value),
            Some("focus http://example.org/s failed"),
            "{{$this}} resolves from the pre-binding, not from the projection"
        );
    }

    #[test]
    fn eval_sparql_constraint_message_leaves_unbound_placeholder_verbatim() {
        // THE NEIGHBOURING VALID CASE. A placeholder naming a variable the
        // solution does not bind must survive untouched — not blanked, not
        // refused. `{$value}` is the sharp edge: `sh:value` DEFAULTS to the focus
        // node when `?value` is unbound (§5.3.1), and it would be easy to leak
        // that default into the message. It is a rule about the result field, not
        // a binding the solution carries, so the template must not see it.
        let dataset = message_template_dataset();
        let focus = named_term("http://example.org/s");
        let message = "unbound {$value}, absent {$nosuchvar}, literal {not-a-var}".to_owned();

        let results = eval_sparql_constraint(
            &dataset,
            &focus,
            "SELECT $this WHERE { $this ?p ?o }",
            &dummy_component(),
            &dummy_shape(),
            &Severity::Violation,
            &[Literal::new_simple_literal(message.as_str())],
            &[],
            None,
            None,
        )
        .expect("eval must succeed");

        assert_eq!(results.len(), 1);
        assert_eq!(
            results[0].messages.first().map(Literal::value),
            Some("unbound {$value}, absent {$nosuchvar}, literal {not-a-var}"),
            "unbound and non-variable placeholders are left exactly as authored"
        );
        // ... while the RESULT's sh:value still defaults to the focus node.
        assert_eq!(results[0].value, Some(focus));
    }

    #[test]
    fn eval_sparql_constraint_message_is_rendered_per_row() {
        // The defect in its purest form: one message string was cloned for every
        // row. Two rows binding different values must now carry different text.
        let dataset = dataset_from_ntriples(&[
            "<http://example.org/s> <http://example.org/p> \"first\" .",
            "<http://example.org/s> <http://example.org/p> \"second\" .",
        ]);
        let focus = named_term("http://example.org/s");
        let message = "saw {$value}".to_owned();

        let results = eval_sparql_constraint(
            &dataset,
            &focus,
            "SELECT ?value WHERE { $this <http://example.org/p> ?value }",
            &dummy_component(),
            &dummy_shape(),
            &Severity::Violation,
            &[Literal::new_simple_literal(message.as_str())],
            &[],
            None,
            None,
        )
        .expect("eval must succeed");

        assert_eq!(results.len(), 2);
        let mut rendered: Vec<&str> = results
            .iter()
            .map(|r| {
                r.messages
                    .first()
                    .map(Literal::value)
                    .expect("message present")
            })
            .collect();
        rendered.sort_unstable();
        assert_eq!(
            rendered,
            vec!["saw first", "saw second"],
            "each row renders against its OWN bindings"
        );
    }

    #[test]
    fn eval_sparql_constraint_message_without_template_is_passed_through() {
        // The overwhelmingly common case: a plain message must be byte-identical
        // to what shipped before this change.
        let dataset = message_template_dataset();
        let focus = named_term("http://example.org/s");
        let message = "Values must be typed.".to_owned();

        let results = eval_sparql_constraint(
            &dataset,
            &focus,
            UNTYPED_LITERAL_SELECT,
            &dummy_component(),
            &dummy_shape(),
            &Severity::Violation,
            &[Literal::new_simple_literal(message.as_str())],
            &[],
            None,
            None,
        )
        .expect("eval must succeed");
        assert_eq!(
            results[0].messages.first().map(Literal::value),
            Some("Values must be typed.")
        );
    }

    // ── eval_scalar_expr ──────────────────────────────────────────────────────

    #[test]
    fn eval_scalar_expr_strlen() {
        let dataset = dataset_from_ntriples(&[]);
        let result = eval_scalar_expr(&dataset, "STRLEN(\"abc\")", &[])
            .expect("scalar eval must succeed")
            .expect("bound result");
        assert_eq!(
            result,
            Term::Literal(Literal::new_typed_literal(
                "3",
                NamedNode::new_unchecked("http://www.w3.org/2001/XMLSchema#integer"),
            ))
        );
    }

    #[test]
    fn eval_scalar_expr_with_arg_substitution() {
        let dataset = dataset_from_ntriples(&[]);
        let arg = Term::Literal(Literal::new_typed_literal(
            "abcd",
            NamedNode::new_unchecked("http://www.w3.org/2001/XMLSchema#string"),
        ));
        let result = eval_scalar_expr(&dataset, "STRLEN(?a0)", &[("a0".to_owned(), arg)])
            .expect("scalar eval must succeed")
            .expect("bound result");
        assert_eq!(
            result,
            Term::Literal(Literal::new_typed_literal(
                "4",
                NamedNode::new_unchecked("http://www.w3.org/2001/XMLSchema#integer"),
            ))
        );
    }

    // ── eval_aggregate ────────────────────────────────────────────────────────

    fn int_lit(n: &str) -> Term {
        Term::Literal(Literal::new_typed_literal(
            n,
            NamedNode::new_unchecked("http://www.w3.org/2001/XMLSchema#integer"),
        ))
    }

    #[test]
    fn eval_aggregate_min_max_sum_over_integers() {
        let dataset = dataset_from_ntriples(&[]);
        let vals = [int_lit("1"), int_lit("2"), int_lit("3")];
        assert_eq!(
            eval_aggregate(&dataset, "MIN", &vals).expect("min"),
            Some(int_lit("1"))
        );
        assert_eq!(
            eval_aggregate(&dataset, "MAX", &vals).expect("max"),
            Some(int_lit("3"))
        );
        assert_eq!(
            eval_aggregate(&dataset, "SUM", &vals).expect("sum"),
            Some(int_lit("6"))
        );
    }

    #[test]
    fn eval_aggregate_empty_set() {
        let dataset = dataset_from_ntriples(&[]);
        // SUM of empty = xsd:integer 0; MIN/MAX of empty = unbound.
        assert_eq!(
            eval_aggregate(&dataset, "SUM", &[]).expect("sum empty"),
            Some(int_lit("0"))
        );
        assert_eq!(
            eval_aggregate(&dataset, "MIN", &[]).expect("min empty"),
            None
        );
        assert_eq!(
            eval_aggregate(&dataset, "MAX", &[]).expect("max empty"),
            None
        );
    }

    #[test]
    fn eval_aggregate_promotes_int_and_decimal() {
        let dataset = dataset_from_ntriples(&[]);
        let decimal = Term::Literal(Literal::new_typed_literal(
            "2.5",
            NamedNode::new_unchecked("http://www.w3.org/2001/XMLSchema#decimal"),
        ));
        let vals = [int_lit("1"), decimal];
        // 1 (int) + 2.5 (decimal) promotes to xsd:decimal 3.5.
        assert_eq!(
            eval_aggregate(&dataset, "SUM", &vals).expect("sum"),
            Some(Term::Literal(Literal::new_typed_literal(
                "3.5",
                NamedNode::new_unchecked("http://www.w3.org/2001/XMLSchema#decimal"),
            )))
        );
    }

    /// An RDF 1.2 triple term whose three components are the given IRIs.
    fn triple_term(s: &str, p: &str, o: &str) -> Term {
        Term::Triple(Box::new(crate::term::Triple::new(
            named_term(s),
            NamedNode::new_unchecked(p),
            named_term(o),
        )))
    }

    /// `MIN`/`MAX` rank a blank node and an RDF 1.2 triple term by the SAME total
    /// order every other term uses — blank < IRI < literal < triple — instead of
    /// refusing them.
    ///
    /// The refusal this replaces was never a property of the aggregate: it came
    /// from serializing operands into a SPARQL `VALUES` block, which cannot spell
    /// either kind. The comparator always could, so the capability asserted here
    /// is the one the evaluator had all along.
    #[test]
    fn eval_aggregate_ranks_blank_nodes_and_triple_terms() {
        let dataset = dataset_from_ntriples(&[]);
        let blank = Term::blank("b0");
        let iri = named_term("http://example.org/i");
        let literal = int_lit("7");
        let triple = triple_term(
            "http://example.org/s",
            "http://example.org/p",
            "http://example.org/o",
        );
        let vals = [triple.clone(), literal, iri, blank.clone()];

        assert_eq!(
            eval_aggregate(&dataset, "MIN", &vals).expect("min over mixed kinds"),
            Some(blank),
            "a blank node is the least term kind, so MIN is the blank node"
        );
        assert_eq!(
            eval_aggregate(&dataset, "MAX", &vals).expect("max over mixed kinds"),
            Some(triple),
            "a triple term is the greatest term kind, so MAX is the triple term"
        );
    }

    /// Two triple terms differing only in their object are ordered by that object,
    /// componentwise — the aggregate reaches INSIDE the RDF 1.2 term rather than
    /// treating every triple as one indivisible blob.
    #[test]
    fn eval_aggregate_orders_triple_terms_componentwise() {
        let dataset = dataset_from_ntriples(&[]);
        let low = triple_term(
            "http://example.org/s",
            "http://example.org/p",
            "http://example.org/a",
        );
        let high = triple_term(
            "http://example.org/s",
            "http://example.org/p",
            "http://example.org/b",
        );
        let vals = [high.clone(), low.clone()];
        assert_eq!(
            eval_aggregate(&dataset, "MIN", &vals).expect("min"),
            Some(low)
        );
        assert_eq!(
            eval_aggregate(&dataset, "MAX", &vals).expect("max"),
            Some(high)
        );
    }

    /// Evaluating the aggregate and the order-by over MANY DISTINCT operand sets
    /// adds nothing to the thread's query-plan cache.
    ///
    /// The cache is keyed on query text and never evicts, so a path that spliced
    /// the operands into a query would insert one permanent entry per distinct
    /// operand set — memory growing with the input data, not with the program.
    /// This asserts the count is unchanged across a hundred distinct sets, which
    /// is only possible if no query is issued at all.
    #[test]
    fn repeated_aggregate_and_order_evaluation_does_not_grow_the_plan_cache() {
        let dataset = dataset_from_ntriples(&[]);
        // Warm the thread-local engine with one real query so the baseline is a
        // populated cache rather than an empty one (an empty cache would pass this
        // test even if the count were being reset rather than left alone).
        eval_scalar_expr(&dataset, "STRLEN(\"warm\")", &[]).expect("warm-up query");
        let baseline = cached_plan_count();
        assert!(baseline > 0, "the warm-up query must have been cached");

        for i in 0..100u32 {
            let vals = [int_lit(&i.to_string()), int_lit(&(i + 1).to_string())];
            eval_aggregate(&dataset, "SUM", &vals).expect("sum");
            eval_aggregate(&dataset, "MIN", &vals).expect("min");
            eval_order(&dataset, &vals, false).expect("order");
        }

        assert_eq!(
            cached_plan_count(),
            baseline,
            "aggregate/order-by evaluation must issue no query, so it must add no plan-cache entry"
        );
    }

    #[test]
    fn eval_aggregate_rejects_unknown_agg() {
        let dataset = dataset_from_ntriples(&[]);
        let err = eval_aggregate(&dataset, "AVG", &[int_lit("1")]).unwrap_err();
        assert!(
            err.to_string().contains("unsupported aggregate"),
            "got: {err}"
        );
    }

    // ── eval_order ────────────────────────────────────────────────────────────

    #[test]
    fn eval_order_integers_by_value_not_lexical() {
        let dataset = dataset_from_ntriples(&[]);
        // Lexically "10" < "2", but by VALUE 2 < 10 — the engine must order by value.
        let vals = [int_lit("2"), int_lit("10")];
        assert_eq!(
            eval_order(&dataset, &vals, false).expect("asc order"),
            vec![int_lit("2"), int_lit("10")]
        );
        assert_eq!(
            eval_order(&dataset, &vals, true).expect("desc order"),
            vec![int_lit("10"), int_lit("2")]
        );
    }

    #[test]
    fn eval_order_preserves_duplicates() {
        let dataset = dataset_from_ntriples(&[]);
        let vals = [int_lit("2"), int_lit("2"), int_lit("10")];
        assert_eq!(
            eval_order(&dataset, &vals, false).expect("asc order"),
            vec![int_lit("2"), int_lit("2"), int_lit("10")],
            "ORDER BY over VALUES preserves one row per input (no DISTINCT)"
        );
    }

    #[test]
    fn eval_order_empty_is_empty() {
        let dataset = dataset_from_ntriples(&[]);
        assert_eq!(
            eval_order(&dataset, &[], false).expect("empty order"),
            [] as [_; 0]
        );
    }

    /// `sh:orderby` sorts a bag containing a blank node and an RDF 1.2 triple term
    /// into the SPARQL total order, ascending and descending, instead of refusing
    /// them — the capability half of the pair with
    /// `eval_aggregate_ranks_blank_nodes_and_triple_terms`.
    #[test]
    fn eval_order_ranks_blank_nodes_and_triple_terms() {
        let dataset = dataset_from_ntriples(&[]);
        let blank = Term::blank("b0");
        let iri = named_term("http://example.org/i");
        let literal = int_lit("7");
        let triple = triple_term(
            "http://example.org/s",
            "http://example.org/p",
            "http://example.org/o",
        );
        // Deliberately shuffled relative to the expected order.
        let vals = [literal.clone(), triple.clone(), blank.clone(), iri.clone()];

        assert_eq!(
            eval_order(&dataset, &vals, false).expect("ascending"),
            vec![blank.clone(), iri.clone(), literal.clone(), triple.clone()],
            "SPARQL orders term kinds blank < IRI < literal < triple"
        );
        assert_eq!(
            eval_order(&dataset, &vals, true).expect("descending"),
            vec![triple, literal, iri, blank],
            "descending is exactly the reverse of that total order"
        );
    }

    /// Triple terms sort componentwise (subject, then predicate, then object) and
    /// each component is itself ordered by the same total order — so a triple whose
    /// object is the smaller IRI sorts first even though its rendering is longer.
    #[test]
    fn eval_order_sorts_triple_terms_componentwise() {
        let dataset = dataset_from_ntriples(&[]);
        let a = triple_term(
            "http://example.org/s",
            "http://example.org/p",
            "http://example.org/aaa",
        );
        let b = triple_term(
            "http://example.org/s",
            "http://example.org/p",
            "http://example.org/b",
        );
        assert_eq!(
            eval_order(&dataset, &[b.clone(), a.clone()], false).expect("ascending"),
            vec![a, b]
        );
    }

    /// A blank node keeps ordering by its LABEL within the blank-node kind, so a
    /// bag of blanks is a stable, fully-determined sequence rather than an
    /// arbitrary one.
    #[test]
    fn eval_order_orders_blank_nodes_by_label() {
        let dataset = dataset_from_ntriples(&[]);
        let vals = [Term::blank("b2"), Term::blank("b0"), Term::blank("b1")];
        assert_eq!(
            eval_order(&dataset, &vals, false).expect("ascending"),
            vec![Term::blank("b0"), Term::blank("b1"), Term::blank("b2")]
        );
    }

    #[test]
    fn eval_scalar_expr_type_error_is_none() {
        let dataset = dataset_from_ntriples(&[]);
        // STRLEN of an integer is a type error → the projection expression is
        // an error → ?result is unbound → Ok(None).
        let result = eval_scalar_expr(&dataset, "STRLEN(1 + 2)", &[])
            .expect("scalar eval must succeed despite the SPARQL type error");
        assert_eq!(result, None);
    }

    // ── property functions in a SHACL body ────────────────────────────────────

    /// A relation that answers "is this value on the deny list?": invoked with its
    /// subject bound (mode `bf`), it emits one row naming the reason when the value is
    /// the banned literal, and nothing otherwise.
    ///
    /// Two things about it are load-bearing for the test below. It declares ONLY `bf`,
    /// so the query is evaluable at all only if the engine invokes it with its argument
    /// bound; and its argument is a LITERAL arriving from the atom before it, which
    /// reaches the call bound only if the dispatch reads the row itself — so a passing
    /// test is evidence it does.
    #[derive(Debug)]
    struct DenyListRelation {
        panic_arity: bool,
        modes: [purrdf_sparql_eval::BindingPattern; 1],
    }

    #[test]
    fn current_environment_retains_native_declaration_failure_after_scope_drop() {
        use purrdf_testkit::error_capture::Capture;
        use std::error::Error;

        let error = {
            let mut registry = PropertyFunctionRegistry::new();
            let mut relation = DenyListRelation::new();
            relation.panic_arity = true;
            registry.register("http://example.org/broken", Arc::new(relation));
            let _scope = enter_property_function_scope(Arc::new(registry));
            current_env().expect_err("a broken declaration must fail")
        };
        assert_eq!(error.failure_class(), crate::error::FailureClass::Processor);
        let native = error
            .source()
            .unwrap()
            .source()
            .unwrap()
            .downcast_ref::<purrdf_sparql_eval::EvalError>()
            .unwrap();
        let captured = Capture::read(&error).child("cause");
        assert_eq!(captured.code, "shapes-sparql-environment");
        assert_eq!(captured.child("cause").code, Capture::read(native).code);
        assert!(
            current_env().is_ok(),
            "the restored empty scope remains valid"
        );
    }

    #[test]
    fn function_binding_retains_original_diagnostic_after_declarations_drop() {
        use purrdf_sparql_eval::{TypeConstraint, UserFnBody, UserFunction};
        use purrdf_testkit::error_capture::Capture;
        use std::error::Error;

        let declared = |body: &str| {
            let mut shapes = crate::shapes::Shapes::default();
            Arc::make_mut(&mut shapes.functions).insert(
                "http://example.org/f",
                UserFunction {
                    params: Vec::new(),
                    required: 0,
                    body: Arc::from(body),
                    kind: UserFnBody::Select,
                    return_constraint: TypeConstraint::default(),
                },
            );
            shapes
        };
        let error = bind_in_current_env(&declared("SELECT WHERE {"), None)
            .expect_err("the malformed function body must fail");
        let native = error
            .source()
            .unwrap()
            .source()
            .unwrap()
            .downcast_ref::<purrdf_core::RdfDiagnostic>()
            .unwrap();
        assert_eq!(native.code, "native-sparql-query-parse");
        assert!(native.message.contains("http://example.org/f"));
        assert_eq!(
            error.failure_class(),
            crate::error::FailureClass::Evaluation
        );
        let captured = Capture::read(&error).child("cause");
        assert_eq!(captured.code, "shapes-sparql-function-binding");
        assert_eq!(captured.child("cause").code, Capture::read(native).code);
        bind_in_current_env(&declared("SELECT (1 AS ?value) WHERE {}"), None)
            .expect("the neighboring valid function body still binds");
    }

    impl DenyListRelation {
        fn new() -> Self {
            Self {
                panic_arity: false,
                modes: [purrdf_sparql_eval::BindingPattern::from_code("bf")],
            }
        }
    }

    impl purrdf_sparql_eval::PropertyFunction for DenyListRelation {
        fn volatility(&self) -> purrdf_sparql_eval::Volatility {
            purrdf_sparql_eval::Volatility::Stable
        }

        fn arity(&self) -> purrdf_sparql_eval::PfArity {
            assert!(!self.panic_arity, "native declaration failed");
            purrdf_sparql_eval::PfArity::new(1, 1)
        }

        fn modes(&self) -> &[purrdf_sparql_eval::BindingPattern] {
            &self.modes
        }

        fn rows_per_invocation(&self, _mode: purrdf_sparql_eval::BindingPattern) -> u64 {
            1
        }

        fn open<'cursor>(
            &self,
            args: &purrdf_sparql_eval::PfArgs<'_>,
            _ceiling: Option<u64>,
        ) -> Result<Box<dyn purrdf_sparql_eval::PfCursor + 'cursor>, purrdf_sparql_eval::EvalError>
        where
            Self: 'cursor,
        {
            let banned = matches!(
                args.get(0),
                Some(TermValue::Literal { lexical_form, .. }) if lexical_form == "banned"
            );
            let rows = if banned {
                let subject = args.get(0).cloned().expect("the bound subject");
                vec![vec![
                    subject,
                    TermValue::Literal {
                        lexical_form: "on the deny list".to_owned(),
                        datatype: "http://www.w3.org/2001/XMLSchema#string".to_owned(),
                        language: None,
                        direction: None,
                    },
                ]]
            } else {
                Vec::new()
            };
            Ok(Box::new(DenyListCursor { rows, next: 0 }))
        }
    }

    struct DenyListCursor {
        rows: Vec<purrdf_sparql_eval::PfRow>,
        next: usize,
    }

    impl purrdf_sparql_eval::PfCursor for DenyListCursor {
        fn next(
            &mut self,
        ) -> Result<Option<purrdf_sparql_eval::PfRow>, purrdf_sparql_eval::EvalError> {
            let row = self.rows.get(self.next).cloned();
            self.next += 1;
            Ok(row)
        }
    }

    /// A `sh:sparql` constraint whose body calls a property function actually INVOKES
    /// the relation: the violation fires for exactly the focus node whose value the
    /// relation reports, and not for the other one.
    ///
    /// The negative half is the point. A constraint whose body silently degraded — the
    /// predicate read as an ordinary data triple that matches nothing — would report
    /// zero violations and be indistinguishable from a conforming graph, which is the
    /// always-passing failure mode this test exists to forbid.
    #[test]
    fn a_sparql_constraint_body_invokes_a_registered_property_function() {
        let shapes_ttl = r#"
            @prefix ex: <http://example.org/> .
            @prefix sh: <http://www.w3.org/ns/shacl#> .
            ex:Shape a sh:NodeShape ;
                sh:targetClass ex:Thing ;
                sh:sparql ex:Constraint .
            ex:Constraint sh:select """
                SELECT $this ?value
                WHERE {
                    $this <http://example.org/tag> ?value .
                    ?value <http://example.org/pf/denied> ?why .
                }
            """ .
        "#;
        let shapes_dataset =
            crate::text_ingest::parse_turtle_to_dataset(shapes_ttl, None).expect("valid shapes");
        let prefixes = crate::text_ingest::parse_turtle_document(shapes_ttl, None)
            .expect("fixture parses")
            .prefixes;
        let shapes = crate::shapes::from_dataset_with_config(&shapes_dataset, &prefixes, None)
            .expect("parse shapes");

        let data = dataset_from_ntriples(&[
            "<http://example.org/n1> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> \
             <http://example.org/Thing> .",
            "<http://example.org/n1> <http://example.org/tag> \"ok\" .",
            "<http://example.org/n2> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> \
             <http://example.org/Thing> .",
            "<http://example.org/n2> <http://example.org/tag> \"banned\" .",
        ]);

        let mut registry = PropertyFunctionRegistry::new();
        registry.register(
            "http://example.org/pf/denied",
            Arc::new(DenyListRelation::new()),
        );
        let _scope = enter_property_function_scope(Arc::new(registry));

        let report = crate::engine::validate_dataset(data.as_ref(), &shapes).expect("validate");
        assert!(
            !report.conforms,
            "the relation reports the banned value, so the constraint must fire"
        );
        assert_eq!(
            report.results.len(),
            1,
            "exactly the focus node whose value the relation named: {:?}",
            report.results
        );
        assert_eq!(
            report.results[0].focus_node,
            named_term("http://example.org/n2")
        );
    }

    /// The same shapes and data with an EMPTY registry in scope: the seam is off, the
    /// predicate is ordinary data, and the constraint body matches nothing.
    ///
    /// The pair of tests is what makes each one mean something. This one shows the
    /// graph is NOT intrinsically violating, so the violation the test above reports can
    /// only have come from the relation actually running.
    #[test]
    fn an_empty_registry_leaves_the_constraint_body_s_predicate_as_ordinary_data() {
        let shapes_ttl = r#"
            @prefix ex: <http://example.org/> .
            @prefix sh: <http://www.w3.org/ns/shacl#> .
            ex:Shape a sh:NodeShape ;
                sh:targetClass ex:Thing ;
                sh:sparql ex:Constraint .
            ex:Constraint sh:select """
                SELECT $this ?value
                WHERE {
                    $this <http://example.org/tag> ?value .
                    ?value <http://example.org/pf/denied> ?why .
                }
            """ .
        "#;
        let shapes_dataset =
            crate::text_ingest::parse_turtle_to_dataset(shapes_ttl, None).expect("valid shapes");
        let prefixes = crate::text_ingest::parse_turtle_document(shapes_ttl, None)
            .expect("fixture parses")
            .prefixes;
        let shapes = crate::shapes::from_dataset_with_config(&shapes_dataset, &prefixes, None)
            .expect("parse shapes");
        let data = dataset_from_ntriples(&[
            "<http://example.org/n2> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> \
             <http://example.org/Thing> .",
            "<http://example.org/n2> <http://example.org/tag> \"banned\" .",
        ]);

        // With an EMPTY registry in scope the predicate is not a configured
        // property-function IRI at all, so the body reads it as data and matches
        // nothing — the seam is off, exactly as it is for every host that never
        // configured it.
        let _scope = enter_property_function_scope(Arc::new(PropertyFunctionRegistry::new()));
        let report = crate::engine::validate_dataset(data.as_ref(), &shapes).expect("validate");
        assert!(
            report.conforms,
            "with the seam off the predicate is ordinary data that matches nothing"
        );
    }

    #[test]
    fn eval_sparql_constraint_shapes_graph_and_current_shape() {
        let shapes_ttl = r#"
            @prefix ex: <http://example.org/> .
            @prefix sh: <http://www.w3.org/ns/shacl#> .
            ex:Shape a sh:NodeShape ;
                sh:targetNode ex:Node ;
                ex:prop 42 ;
                sh:sparql ex:Constraint .
            ex:Constraint sh:select """
                SELECT $this
                WHERE {
                    FILTER bound($shapesGraph)
                    GRAPH $shapesGraph {
                        FILTER bound($currentShape)
                        $currentShape ex:prop 42 .
                    }
                }
            """ .
        "#;
        let shapes_dataset =
            crate::text_ingest::parse_turtle_to_dataset(shapes_ttl, None).expect("valid shapes");
        let prefixes = crate::text_ingest::parse_turtle_document(shapes_ttl, None)
            .expect("fixture parses")
            .prefixes;
        let shapes = crate::shapes::from_dataset_with_config_and_graph(
            &shapes_dataset,
            &prefixes,
            None,
            Some("http://example.org/shapes".to_owned()),
        )
        .expect("parse shapes");

        let data = dataset_from_ntriples(&[
            "<http://example.org/Node> <http://example.org/p> <http://example.org/o> .",
        ]);
        let report =
            crate::engine::validate_dataset_with_shapes_graph(data.as_ref(), &shapes, None)
                .expect("validate");
        assert!(!report.conforms, "constraint must fire");
        assert_eq!(report.results.len(), 1);
        assert_eq!(
            report.results[0].focus_node,
            named_term("http://example.org/Node")
        );
    }

    // ── PlanConfiguration::still_current ─────────────────────────────────────

    /// The relation IRI both environments below register. Held fixed across the
    /// swap so the two environments differ ONLY in which registry instance answers
    /// it, never in which predicate is a call at all.
    const STILL_CURRENT_REL: &str = "http://example.org/still-current/flag";

    /// A relation whose DECLARATION never varies — arity, mode, volatility are
    /// identical for every instance — but whose one ROW does. Two registries built
    /// from this describe themselves identically to a content-only fingerprint;
    /// only the row tells them apart. That is deliberate: it is exactly the
    /// environment-swap shape [`PlanConfiguration`]'s own documentation calls out,
    /// and it is what makes this test depend on `still_current`'s `Arc::ptr_eq`
    /// rather than on some other, coarser signal a broken predicate could ride on.
    #[derive(Debug)]
    struct FixedRowRelation {
        modes: [purrdf_sparql_eval::BindingPattern; 1],
        row: Vec<TermValue>,
    }

    #[derive(Debug)]
    struct FixedRowCursor {
        rows: std::vec::IntoIter<purrdf_sparql_eval::PfRow>,
    }

    impl purrdf_sparql_eval::PfCursor for FixedRowCursor {
        fn next(
            &mut self,
        ) -> Result<Option<purrdf_sparql_eval::PfRow>, purrdf_sparql_eval::EvalError> {
            Ok(self.rows.next())
        }

        fn generation(&self) -> purrdf_sparql_eval::IndexGeneration {
            purrdf_sparql_eval::IndexGeneration::declared("still-current-test@1")
        }
    }

    impl purrdf_sparql_eval::PropertyFunction for FixedRowRelation {
        fn volatility(&self) -> purrdf_sparql_eval::Volatility {
            purrdf_sparql_eval::Volatility::Stable
        }

        fn arity(&self) -> purrdf_sparql_eval::PfArity {
            purrdf_sparql_eval::PfArity::new(1, 1)
        }

        fn modes(&self) -> &[purrdf_sparql_eval::BindingPattern] {
            &self.modes
        }

        fn rows_per_invocation(&self, _mode: purrdf_sparql_eval::BindingPattern) -> u64 {
            1
        }

        fn open<'cursor>(
            &self,
            _args: &purrdf_sparql_eval::PfArgs<'_>,
            _ceiling: Option<u64>,
        ) -> Result<Box<dyn purrdf_sparql_eval::PfCursor + 'cursor>, purrdf_sparql_eval::EvalError>
        where
            Self: 'cursor,
        {
            Ok(Box::new(FixedRowCursor {
                rows: vec![self.row.clone()].into_iter(),
            }))
        }
    }

    /// A fresh registry declaring [`STILL_CURRENT_REL`] with one row naming
    /// `flagged`. Each call returns a NEW `Arc`, so callers that want the SAME
    /// environment across two runs must hold one `Arc` and clone it, not call this
    /// twice — that distinction is exactly what `still_current`'s `Arc::ptr_eq`
    /// tests.
    fn still_current_registry(flagged: &str) -> Arc<PropertyFunctionRegistry<'static>> {
        let mut registry = PropertyFunctionRegistry::new();
        registry.register(
            STILL_CURRENT_REL.to_owned(),
            Arc::new(FixedRowRelation {
                modes: [purrdf_sparql_eval::BindingPattern::from_code("ff")],
                row: vec![
                    TermValue::Iri(flagged.to_owned()),
                    TermValue::Iri("http://example.org/still-current/yes".to_owned()),
                ],
            }),
        );
        Arc::new(registry)
    }

    /// Run `ASK { ?this <STILL_CURRENT_REL> ?why }` with `?this` pre-bound to
    /// `focus`, under `registry`, through the SAME prepared-handle door every SHACL
    /// validator reaches a cached [`ShaclExecution`] through
    /// ([`with_cached_execution`] → [`checkout_execution`] →
    /// [`PlanConfiguration::still_current`]). Not a shortcut around the code under
    /// test — the production call sites in `components.rs` and `rules.rs` differ
    /// from this only in which parameters they declare.
    fn still_current_ask(
        registry: Arc<PropertyFunctionRegistry<'static>>,
        focus: &str,
    ) -> Result<bool, crate::error::ShapesError> {
        let _scope = enter_property_function_scope(registry);
        let dataset = dataset_from_ntriples(&[]);
        let query = format!("ASK {{ ?this <{STILL_CURRENT_REL}> ?why }}");
        with_cached_execution(&query, &["this"], |execution| {
            execution.bind(0, TermValue::Iri(focus.to_owned()))?;
            run_bound_ask_with_shacl_prebinding_view(
                &dataset,
                execution,
                crate::query_law::Invocation::without_parameters(
                    crate::profile::QueryPurpose::AskValidator,
                ),
            )
        })
    }

    /// **The soundness-critical predicate behind the prepared-handle cache,
    /// exercised against a genuine environment swap on one worker.**
    ///
    /// `checkout_execution` caches one [`ShaclExecution`] per `(query text,
    /// parameters)` per worker thread (see [`PREPARED_EXECUTIONS`]), and
    /// [`PlanConfiguration::still_current`] is the only thing standing between a
    /// worker that validates under one extension environment and, on the very next
    /// call, under a different one, reusing the first environment's compiled plan
    /// for the second's run. Before this test, `rg` finds exactly two references to
    /// `still_current` in this crate: its definition and its one call site.
    ///
    /// The two environments register a relation built so a CONTENT-only comparison
    /// could not tell them apart ([`FixedRowRelation`]: identical IRI, arity, mode,
    /// volatility across both) — only the registered ROW differs, and only
    /// `still_current`'s `Arc::ptr_eq` on the environment itself can catch the swap
    /// before the wrong plan runs.
    ///
    /// The SAME query text runs four times on this one thread, alternating
    /// environments: A, A (same environment, same registry `Arc`, so `still_current`
    /// should report "current" and reuse the handle), B (a genuinely different
    /// registry `Arc`, so `still_current` should report "stale" and re-prepare), and
    /// A again (round-tripping back). Every answer is asserted, and each answer is a
    /// MEMBERSHIP fact only the currently-installed registry could supply — a run
    /// that silently kept the wrong plan would flip at least one of these from a
    /// distinguishing answer to its opposite, never merely to "nothing changed".
    #[test]
    fn still_current_reprepares_across_an_environment_change_on_one_worker() {
        let node_a = "http://example.org/still-current/a";
        let node_b = "http://example.org/still-current/b";
        let registry_a = still_current_registry(node_a);
        let registry_b = still_current_registry(node_b);

        // Environment A, checked for both candidate focus nodes.
        assert!(
            still_current_ask(Arc::clone(&registry_a), node_a).expect("environment A answers"),
            "environment A's one row names `.../a`"
        );
        assert!(
            !still_current_ask(Arc::clone(&registry_a), node_b).expect("environment A answers"),
            "`.../b` is not the row environment A's relation names"
        );

        // Environment B: a DIFFERENT registry `Arc`, run on the SAME worker
        // immediately after A — the exact alternation `still_current` exists to
        // catch. A wrongly-reused handle here would still be running A's plan.
        assert!(
            !still_current_ask(Arc::clone(&registry_b), node_a).expect("environment B answers"),
            "under environment B, `.../a` is no longer the flagged row"
        );
        assert!(
            still_current_ask(Arc::clone(&registry_b), node_b).expect("environment B answers"),
            "under environment B, the relation's one row now names `.../b`"
        );

        // And back to A, so the alternation is shown both ways rather than once.
        assert!(
            still_current_ask(Arc::clone(&registry_a), node_a)
                .expect("environment A answers again"),
            "swapping back to environment A must answer as environment A again"
        );
    }
}
