// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Binding-role invariants for non-distinguished match identities.
//!
//! A hidden variable is a match witness, not an expression input or an explicitly
//! observable output. Its identity may connect match positions across a generated
//! `UNION`, including internal `VALUES` bindings. Ordinary variables, pattern
//! blanks, concrete dataset blanks and template blanks keep their own contracts.
//! In particular, another internal NUL-prefixed namespace is not a match witness
//! merely because its name cannot be written in SPARQL.
//!
//! These borrowed checks establish roles in the supplied algebra. A lost intended
//! connection, a changed solution bag or incorrect runtime template allocation
//! requires transformation provenance or semantic evidence in addition to a tree.
//! Whole-tree role checks visit recursive children through the shared iterative
//! [`NodeRef`] walk. Source ownership and label-exposure visitors follow the
//! positive basic-graph-pattern spine over work lists as well; deeper input
//! consumes no additional machine stack.

use crate::walk::walk_pre_post_with_memory;
use core::fmt;
use purrdf_lex::allocation::{Admission, Memory, Resident, StorageError};

use crate::walk::{Flow, NodeRef, Visit, walk_pre_post};
use crate::{
    Expression, GraphPattern, NamedNodePattern, QuadPattern, Query, TermPattern, Variable,
};

/// The binding invariant a checker refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ScopeHazard {
    /// A non-distinguished match identity was named in an observable role.
    HiddenObservation,
}

/// The position that explicitly observes a non-distinguished identity.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ObserverRole {
    /// A `SELECT` projection variable.
    Projection,
    /// A `GROUP BY` variable.
    GroupKey,
    /// The output variable of an aggregate.
    AggregateOutput,
    /// A `BIND` output variable.
    BindTarget,
    /// The element output of `UNFOLD`.
    UnfoldElement,
    /// The companion output of `UNFOLD`.
    UnfoldCompanion,
    /// An expression variable reference.
    ExpressionRead,
    /// The variable tested by `BOUND`.
    BoundTest,
    /// A template triple's subject, including a nested triple term's subject.
    TemplateSubject,
    /// A template triple's predicate, including a nested triple term's predicate.
    TemplatePredicate,
    /// A template triple's object, including a nested triple term's object.
    TemplateObject,
    /// A template's graph-name variable.
    TemplateGraph,
    /// A named `DESCRIBE` variable target.
    DescribeTarget,
}

impl ObserverRole {
    /// A description of this observer position suitable for a diagnostic.
    pub const fn name(self) -> &'static str {
        match self {
            Self::Projection => "projection",
            Self::GroupKey => "group key",
            Self::AggregateOutput => "aggregate output",
            Self::BindTarget => "BIND target",
            Self::UnfoldElement => "UNFOLD element",
            Self::UnfoldCompanion => "UNFOLD companion",
            Self::ExpressionRead => "expression input",
            Self::BoundTest => "BOUND test",
            Self::TemplateSubject => "template subject",
            Self::TemplatePredicate => "template predicate",
            Self::TemplateObject => "template object",
            Self::TemplateGraph => "template graph",
            Self::DescribeTarget => "DESCRIBE target",
        }
    }
}

/// The part of a query in which a binding-role violation occurs.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ScopeRegion {
    /// The query's graph pattern, including expressions and subqueries.
    Pattern,
    /// An output template quad, including its nested triple terms and graph name.
    Template,
    /// An explicit `DESCRIBE` target.
    Description,
}

/// An address in borrowed algebra, independent of pointers and allocation order.
///
/// All indices are zero-based. `item` identifies a template quad or description
/// target, and is zero for a graph pattern. `node` is the owning node's preorder
/// index in the shared [`NodeRef`] walk. A template graph name is the synthetic
/// leaf immediately after its triple's walk; a description target uses node zero.
/// `slot` identifies the variable in an output list, or subject/predicate/object
/// position (`0`/`1`/`2`) in a template triple.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ScopeSite {
    /// The query region containing the violation.
    pub region: ScopeRegion,
    /// The template quad or description target index; zero for a graph pattern.
    pub item: usize,
    /// The deterministic preorder index of the node owning the variable.
    pub node: usize,
    /// The variable's position within the named observer role.
    pub slot: usize,
}

impl ScopeSite {
    pub(crate) const fn pattern(node: usize) -> Self {
        Self {
            region: ScopeRegion::Pattern,
            item: 0,
            node,
            slot: 0,
        }
    }

    const fn at_slot(mut self, slot: usize) -> Self {
        self.slot = slot;
        self
    }
}

/// A typed, actionable refusal of a binding-role invariant.
///
/// The identity is cloned only on refusal; a successful check borrows the tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScopeError {
    /// The violated invariant.
    pub hazard: ScopeHazard,
    /// The position that observes the hidden binding.
    pub role: ObserverRole,
    /// The deterministic address of that position.
    pub site: ScopeSite,
    /// The offending canonical binding identity, including its hidden category.
    pub identity: Variable,
}

impl ScopeError {
    /// The concrete correction required at this observer position.
    pub const fn action(&self) -> &'static str {
        match self.role {
            ObserverRole::Projection | ObserverRole::GroupKey | ObserverRole::AggregateOutput => {
                "Keep the witness in match positions and output only distinguished variables."
            }
            ObserverRole::BindTarget
            | ObserverRole::UnfoldElement
            | ObserverRole::UnfoldCompanion => "Allocate a distinguished output variable.",
            ObserverRole::ExpressionRead | ObserverRole::BoundTest => {
                "Use a distinguished variable for expression input."
            }
            ObserverRole::TemplateSubject | ObserverRole::TemplateObject => {
                "Use a distinguished result variable or a blank allocated by the template rule."
            }
            ObserverRole::TemplatePredicate => "Use a distinguished predicate variable or an IRI.",
            ObserverRole::TemplateGraph => "Use a distinguished graph variable or a named graph.",
            ObserverRole::DescribeTarget => "Describe a distinguished result variable.",
        }
    }
}

impl fmt::Display for ScopeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "a non-distinguished variable cannot be explicitly observed: {:?} in {} at {:?} item {} node {} slot {}; {}",
            self.identity,
            self.role.name(),
            self.site.region,
            self.site.item,
            self.site.node,
            self.site.slot,
            self.action(),
        )
    }
}

impl std::error::Error for ScopeError {}

/// Typed observer or physical working-storage refusal.
#[derive(Debug)]
pub enum ScopeValidationError {
    /// Original observer violation.
    Scope(ScopeError),
    /// Original native storage refusal.
    Storage(StorageError),
}
thin_rust_error::variant_from!(ScopeValidationError { Scope(ScopeError) });
thin_rust_error::variant_from!(ScopeValidationError { Storage(StorageError) });
impl fmt::Display for ScopeValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Scope(error) => error.fmt(f),
            Self::Storage(error) => error.fmt(f),
        }
    }
}
impl std::error::Error for ScopeValidationError {}

impl From<ScopeError> for crate::ParseError {
    fn from(error: ScopeError) -> Self {
        Self::syntax(crate::syntax_reason::SyntaxReason::Scope(error), 0)
    }
}

/// Check the match-witness observer contract in a graph pattern.
///
/// Match positions and internal match `VALUES` bindings may share hidden
/// identities, including across generated `UNION` arms. No ordinary variable-name
/// or term admission is performed by this identity-only check.
///
/// # Errors
/// Returns the first hidden observation in deterministic preorder.
pub fn validate_pattern(pattern: &GraphPattern) -> Result<(), ScopeError> {
    resident_scope(|memory| validate_pattern_with_memory(pattern, memory))
}

/// Check observer roles with before-growth native walk admission.
/// # Errors
/// Returns original observer violations or native storage refusal.
pub fn validate_pattern_with_memory<S: Admission + ?Sized>(
    pattern: &GraphPattern,
    memory: &mut Memory<'_, S>,
) -> Result<(), ScopeValidationError> {
    walk_nodes_with_memory(
        NodeRef::Pattern(pattern),
        |node, index, _| {
            check_node(node, ScopeSite::pattern(index)).map_err(ScopeValidationError::from)
        },
        memory,
    )
}

fn resident_scope(
    check: impl FnOnce(&mut Memory<'_, Resident>) -> Result<(), ScopeValidationError>,
) -> Result<(), ScopeError> {
    match check(&mut Memory::new(&mut Resident)) {
        Ok(()) => Ok(()),
        Err(ScopeValidationError::Scope(error)) => Err(error),
        Err(ScopeValidationError::Storage(error)) => panic!("resident observer storage: {error}"),
    }
}

/// Check a query's template or description targets, then its graph pattern.
///
/// # Errors
/// Returns a typed hidden observation with its query region and owning node.
pub fn validate_query(query: &Query) -> Result<(), ScopeError> {
    resident_scope(|memory| validate_query_with_memory(query, memory))
}

/// Check every output slot of one template quad, including quoted triple terms.
///
/// The template has item index zero when checked independently. A whole-query
/// check reports its actual quad index instead.
///
/// # Errors
/// Refuses a hidden identity in a template subject, predicate, object or graph.
pub fn validate_quad(quad: &QuadPattern) -> Result<(), ScopeError> {
    resident_scope(|memory| validate_quad_at_with_memory(quad, 0, memory))
}

/// The head checks shared by full structural admission and identity-only queries.
/// Check a query's observer contract through native working storage.
/// # Errors
/// Returns the original observer violation or physical refusal.
pub fn validate_query_with_memory<S: Admission + ?Sized>(
    query: &Query,
    memory: &mut Memory<'_, S>,
) -> Result<(), ScopeValidationError> {
    validate_query_head_with_memory(query, memory)?;
    validate_pattern_with_memory(query.pattern(), memory)
}

pub(crate) fn validate_query_head_with_memory<S: Admission + ?Sized>(
    query: &Query,
    memory: &mut Memory<'_, S>,
) -> Result<(), ScopeValidationError> {
    match query {
        Query::Construct { template, .. } => {
            for (index, quad) in template.iter().enumerate() {
                validate_quad_at_with_memory(quad, index, memory)?;
            }
        }
        Query::Describe { targets, .. } => {
            for (index, target) in targets.iter().enumerate() {
                if let NamedNodePattern::Variable(variable) = target {
                    check_identity(
                        variable,
                        ObserverRole::DescribeTarget,
                        ScopeSite {
                            region: ScopeRegion::Description,
                            item: index,
                            node: 0,
                            slot: 0,
                        },
                    )?;
                }
            }
        }
        Query::Select { .. } | Query::Ask { .. } => {}
    }
    Ok(())
}

fn validate_quad_at_with_memory<S: Admission + ?Sized>(
    quad: &QuadPattern,
    item: usize,
    memory: &mut Memory<'_, S>,
) -> Result<(), ScopeValidationError> {
    let mut next_node = 0;
    walk_nodes_with_memory(
        NodeRef::Triple(&quad.triple),
        |node, index, _| {
            next_node = index + 1;
            let site = ScopeSite {
                region: ScopeRegion::Template,
                item,
                node: index,
                slot: 0,
            };
            if let NodeRef::Triple(triple) = node {
                if let TermPattern::Variable(variable) = &triple.subject {
                    check_identity(variable, ObserverRole::TemplateSubject, site)?;
                }
                if let NamedNodePattern::Variable(variable) = &triple.predicate {
                    check_identity(variable, ObserverRole::TemplatePredicate, site.at_slot(1))?;
                }
                if let TermPattern::Variable(variable) = &triple.object {
                    check_identity(variable, ObserverRole::TemplateObject, site.at_slot(2))?;
                }
            }
            Ok::<_, ScopeValidationError>(())
        },
        memory,
    )?;
    if let Some(NamedNodePattern::Variable(variable)) = &quad.graph {
        check_identity(
            variable,
            ObserverRole::TemplateGraph,
            ScopeSite {
                region: ScopeRegion::Template,
                item,
                node: next_node,
                slot: 0,
            },
        )?;
    }
    Ok(())
}

/// A template's complete variable census, including quoted slots and graph name.
pub(crate) fn for_each_quad_variable(quad: &QuadPattern, mut visit: impl FnMut(&Variable)) {
    walk_pre_post(NodeRef::Triple(&quad.triple), |phase, node| {
        if phase == Visit::Enter {
            node.for_each_variable(&mut visit);
        }
        Flow::Descend
    });
    if let Some(NamedNodePattern::Variable(variable)) = &quad.graph {
        visit(variable);
    }
}

/// Apply the one identity rule to an observer node during another admission walk.
pub(crate) fn check_node(node: NodeRef<'_>, site: ScopeSite) -> Result<(), ScopeError> {
    match node {
        NodeRef::Pattern(GraphPattern::Project { variables, .. }) => {
            check_variables(variables, ObserverRole::Projection, site)?;
        }
        NodeRef::Pattern(GraphPattern::Group {
            variables,
            aggregates,
            ..
        }) => {
            check_variables(variables, ObserverRole::GroupKey, site)?;
            for (index, (variable, _)) in aggregates.iter().enumerate() {
                check_identity(variable, ObserverRole::AggregateOutput, site.at_slot(index))?;
            }
        }
        NodeRef::Pattern(GraphPattern::Extend { variable, .. }) => {
            check_identity(variable, ObserverRole::BindTarget, site)?;
        }
        NodeRef::Pattern(GraphPattern::Unfold {
            element, companion, ..
        }) => {
            check_identity(element, ObserverRole::UnfoldElement, site)?;
            if let Some(variable) = companion {
                check_identity(variable, ObserverRole::UnfoldCompanion, site)?;
            }
        }
        NodeRef::Expr(Expression::Variable(variable)) => {
            check_identity(variable, ObserverRole::ExpressionRead, site)?;
        }
        NodeRef::Expr(Expression::Bound(variable)) => {
            check_identity(variable, ObserverRole::BoundTest, site)?;
        }
        _ => {}
    }
    Ok(())
}

fn check_variables(
    variables: &[Variable],
    role: ObserverRole,
    site: ScopeSite,
) -> Result<(), ScopeError> {
    for (index, variable) in variables.iter().enumerate() {
        check_identity(variable, role, site.at_slot(index))?;
    }
    Ok(())
}

fn check_identity(
    variable: &Variable,
    role: ObserverRole,
    site: ScopeSite,
) -> Result<(), ScopeError> {
    if variable.is_hidden() {
        return Err(ScopeError {
            hazard: ScopeHazard::HiddenObservation,
            role,
            site,
            identity: variable.clone(),
        });
    }
    Ok(())
}

/// Numbered preorder over the same native traversal law.
pub(crate) fn walk_nodes_with_memory<'a, S, E>(
    root: NodeRef<'a>,
    mut check: impl FnMut(NodeRef<'a>, usize, &mut Memory<'_, S>) -> Result<(), E>,
    memory: &mut Memory<'_, S>,
) -> Result<(), E>
where
    S: Admission + ?Sized,
    E: From<StorageError>,
{
    let mut index = 0usize;
    let mut failure = None;
    walk_pre_post_with_memory(
        root,
        |phase, node, memory| {
            if phase == Visit::Enter {
                if let Err(error) = check(node, index, memory) {
                    failure = Some(error);
                    return Ok(Flow::Stop);
                }
                index = index.checked_add(1).ok_or(StorageError::SizeOverflow)?;
            }
            Ok(Flow::Descend)
        },
        memory,
    )?;
    match failure {
        Some(error) => Err(error),
        None => Ok(()),
    }
}

// Source basic-graph-pattern ownership and exposure are shared with evaluation.

/// Whether `pattern` is a node joining two pieces of one basic graph pattern.
#[must_use]
pub fn joins_blank_scope(pattern: &GraphPattern) -> bool {
    match pattern {
        GraphPattern::Join { .. } => true,
        GraphPattern::Lateral { right, .. } => {
            matches!(&**right, GraphPattern::PropertyFunction(_))
        }
        _ => false,
    }
}

/// The leaves under the spine rooted at `pattern`, in written order.
///
/// A work list stands in for the recursion: a spine node's operands are pushed right
/// first, so the left pops first and the leaves come out left to right, however tall
/// the spine.
pub fn spine_leaves<'a>(pattern: &'a GraphPattern, out: &mut Vec<&'a GraphPattern>) {
    let mut resident = Resident;
    let mut memory = Memory::new(&mut resident);
    spine_leaves_with_memory(pattern, out, &mut memory).expect("resident spine storage");
}

/// Collect written-order spine leaves with native storage admission.
/// # Errors
/// Returns checked native working/output buffer refusal.
pub fn spine_leaves_with_memory<'a, S: Admission + ?Sized>(
    pattern: &'a GraphPattern,
    out: &mut Vec<&'a GraphPattern>,
    memory: &mut Memory<'_, S>,
) -> Result<(), StorageError> {
    visit_spine_leaves_with_memory(
        pattern,
        &mut |leaf, memory| -> Result<bool, StorageError> {
            memory.push(out, leaf)?;
            Ok(false)
        },
        memory,
    )?;
    Ok(())
}

/// Visit leaves in their original written order.
pub fn visit_spine_leaves<'a>(
    pattern: &'a GraphPattern,
    test: &mut impl FnMut(&'a GraphPattern) -> bool,
) -> bool {
    visit_spine_leaves_with_memory(
        pattern,
        &mut |leaf, _| Ok::<_, StorageError>(test(leaf)),
        &mut Memory::new(&mut Resident),
    )
    .expect("resident spine traversal")
}

/// The same written-order spine walk under original storage admission.
/// # Errors
/// Returns original visitor or physical working-storage refusal.
pub fn visit_spine_leaves_with_memory<'a, S, E>(
    pattern: &'a GraphPattern,
    test: &mut impl FnMut(&'a GraphPattern, &mut Memory<'_, S>) -> Result<bool, E>,
    memory: &mut Memory<'_, S>,
) -> Result<bool, E>
where
    S: Admission + ?Sized,
    E: From<StorageError>,
{
    let mut pending = crate::worklist::WorkList::<_, 8>::with(pattern);
    let mut found = false;
    while let Some(node) = pending.pop() {
        match node {
            GraphPattern::Join { left, right } | GraphPattern::Lateral { left, right }
                if joins_blank_scope(node) =>
            {
                pending.try_push_admitted(&**right, memory)?;
                pending.try_push_admitted(&**left, memory)?;
            }
            _ => {
                if test(node, memory)? {
                    found = true;
                    break;
                }
            }
        }
    }
    pending.release_admitted(memory)?;
    Ok(found)
}

/// Which identities a source-blank exposure walk includes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LabelSource {
    /// Ordinary existential blank labels local to a pattern leaf.
    Raw,
    /// Canonical hidden identities preserving a source block's blank labels.
    Carried,
    /// Both ordinary and carried identities.
    All,
}

/// Visit exposed leaf labels under the original identity rule.
pub fn visit_leaf_labels<'a>(
    leaf: &'a GraphPattern,
    source: LabelSource,
    visit: &mut impl FnMut(&'a str) -> bool,
) -> bool {
    visit_leaf_labels_with_memory(
        leaf,
        source,
        &mut |label, _| Ok::<_, StorageError>(visit(label)),
        &mut Memory::new(&mut Resident),
    )
    .expect("resident leaf-label traversal")
}

/// The same raw/carried exposure rule with admitted spill storage.
/// # Errors
/// Returns original visitor or physical storage refusal.
pub fn visit_leaf_labels_with_memory<'a, S, E>(
    leaf: &'a GraphPattern,
    source: LabelSource,
    visit: &mut impl FnMut(&'a str, &mut Memory<'_, S>) -> Result<bool, E>,
    memory: &mut Memory<'_, S>,
) -> Result<bool, E>
where
    S: Admission + ?Sized,
    E: From<StorageError>,
{
    let mut pending = crate::worklist::WorkList::<_, 8>::with((leaf, source));
    let mut found = false;
    'nodes: while let Some((node, source)) = pending.pop() {
        match node {
            GraphPattern::Bgp { patterns } => {
                for triple in patterns {
                    if visit_term_labels_with_memory(&triple.subject, source, visit, memory)?
                        || visit_term_labels_with_memory(&triple.object, source, visit, memory)?
                    {
                        found = true;
                        break 'nodes;
                    }
                }
            }
            GraphPattern::Path {
                subject, object, ..
            } => {
                if visit_term_labels_with_memory(subject, source, visit, memory)?
                    || visit_term_labels_with_memory(object, source, visit, memory)?
                {
                    found = true;
                    break;
                }
            }
            GraphPattern::PropertyFunction(call) => {
                for term in call.subject_args.iter().chain(&call.object_args) {
                    if visit_term_labels_with_memory(term, source, visit, memory)? {
                        found = true;
                        break 'nodes;
                    }
                }
            }
            GraphPattern::Join { left, right } => {
                pending.try_push_admitted((&**right, source), memory)?;
                pending.try_push_admitted((&**left, source), memory)?;
            }
            GraphPattern::Union { arms } if source != LabelSource::Raw => {
                for arm in arms.iter().rev() {
                    pending.try_push_admitted((arm, LabelSource::Carried), memory)?;
                }
            }
            _ => {}
        }
    }
    pending.release_admitted(memory)?;
    Ok(found)
}

/// Visit term labels, subject before object at each quoted level.
pub fn visit_term_labels<'a>(
    term: &'a TermPattern,
    source: LabelSource,
    visit: &mut impl FnMut(&'a str) -> bool,
) -> bool {
    visit_term_labels_with_memory(
        term,
        source,
        &mut |label, _| Ok::<_, StorageError>(visit(label)),
        &mut Memory::new(&mut Resident),
    )
    .expect("resident term-label traversal")
}

/// The same native term exposure walk with before-growth storage admission.
/// # Errors
/// Returns original visitor or physical storage refusal.
pub fn visit_term_labels_with_memory<'a, S, E>(
    term: &'a TermPattern,
    source: LabelSource,
    visit: &mut impl FnMut(&'a str, &mut Memory<'_, S>) -> Result<bool, E>,
    memory: &mut Memory<'_, S>,
) -> Result<bool, E>
where
    S: Admission + ?Sized,
    E: From<StorageError>,
{
    let mut pending = crate::worklist::WorkList::<_, 8>::with(term);
    let mut found = false;
    while let Some(term) = pending.pop() {
        match term {
            TermPattern::BlankNode(blank) if source != LabelSource::Carried => {
                if visit(blank.as_str(), memory)? {
                    found = true;
                    break;
                }
            }
            TermPattern::Variable(variable) if source != LabelSource::Raw => {
                if let Some(label) = variable.source_blank_label()
                    && visit(label, memory)?
                {
                    found = true;
                    break;
                }
            }
            TermPattern::Triple(triple) => {
                pending.try_push_admitted(&triple.object, memory)?;
                pending.try_push_admitted(&triple.subject, memory)?;
            }
            TermPattern::NamedNode(_)
            | TermPattern::BlankNode(_)
            | TermPattern::Literal(_)
            | TermPattern::Variable(_) => {}
        }
    }
    pending.release_admitted(memory)?;
    Ok(found)
}

impl thin_rust_error::StructuredError for ScopeHazard {
    thin_rust_error::error_visit! {
        HiddenObservation => "scope-hazard-hidden-observation" {},
    }
}

impl thin_rust_error::StructuredError for ObserverRole {
    thin_rust_error::error_visit! {
        Projection => "observer-projection" {},
        GroupKey => "observer-group-key" {},
        AggregateOutput => "observer-aggregate-output" {},
        BindTarget => "observer-bind-target" {},
        UnfoldElement => "observer-unfold-element" {},
        UnfoldCompanion => "observer-unfold-companion" {},
        ExpressionRead => "observer-expression-read" {},
        BoundTest => "observer-bound-test" {},
        TemplateSubject => "observer-template-subject" {},
        TemplatePredicate => "observer-template-predicate" {},
        TemplateObject => "observer-template-object" {},
        TemplateGraph => "observer-template-graph" {},
        DescribeTarget => "observer-describe-target" {},
    }
}

impl thin_rust_error::StructuredError for ScopeRegion {
    thin_rust_error::error_visit! {
        Pattern => "scope-region-pattern" {},
        Template => "scope-region-template" {},
        Description => "scope-region-description" {},
    }
}

impl thin_rust_error::StructuredError for ScopeSite {
    thin_rust_error::error_visit! {
        @record self { region, item, node, slot } => "scope-site" {
            "region" => Record(&self.region),
            "item" => Unsigned(self.item as u128),
            "node" => Unsigned(self.node as u128),
            "slot" => Unsigned(self.slot as u128),
        }
    }
}

impl thin_rust_error::StructuredError for ScopeError {
    thin_rust_error::error_visit! {
        @record self { hazard, role, site, identity } => "scope" {
            "hazard" => Record(&self.hazard),
            "role" => Record(&self.role),
            "site" => Record(&self.site),
            "identity" => Text(self.identity.as_str()),
        }
    }
}

impl thin_rust_error::StructuredError for ScopeValidationError {
    thin_rust_error::error_visit! {
        Scope(cause) => "scope-validation-scope" { "cause" => Cause(cause) },
        Storage(cause) => "scope-validation-storage" { "cause" => Cause(cause) },
    }
}
