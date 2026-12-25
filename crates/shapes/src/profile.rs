// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Immutable SHACL law identities and purpose-aware SPARQL query admission.
//!
//! A dated identity describes a bundle of Core, SPARQL and XPath specifications.
//! [`ShaclProfile::admit_query`] checks the bundle's pre-binding restrictions on
//! parsed algebra. Executing a validation under that bundle additionally requires
//! its XPath law for Core patterns and SPARQL `REGEX`/`REPLACE`.

mod request;
pub use request::ProfileRequestError;

use std::fmt;

use purrdf_core::xsd_regex::xpath::{Limits, Profile};
use purrdf_sparql_algebra::Query;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Identity {
    #[default]
    Legacy,
    Recommendation,
    WorkingDraft,
    EditorsDraft,
    EditorsDraft20261106,
    EditorsDraft20261126,
}

/// An immutable, explicitly dated SHACL semantic law.
///
/// The default is [`Self::LEGACY`], which preserves the compatibility law.
/// Dated handles identify their exact Core, SPARQL and required XPath editions;
/// no unknown date is mapped to a nearby edition or to the default.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ShaclProfile(Identity);

/// The native roles added after the Recommendation. This list also bounds the
/// retained-source witness, without classifying or filtering the graph itself.
pub(crate) const LATER_NATIVE_ROLES: &[&str] = &{
    use crate::model::sh;
    [
        sh::MEMBER_SHAPE,
        sh::MIN_LIST_LENGTH,
        sh::MAX_LIST_LENGTH,
        sh::UNIQUE_MEMBERS,
        sh::REIFIER_SHAPE,
        sh::REIFICATION_REQUIRED,
        sh::ROOT_CLASS,
        sh::SINGLE_LINE,
        sh::SOME_VALUE,
        sh::SUBSET_OF,
        sh::UNIQUE_VALUES_FOR,
        sh::NODE_BY_EXPRESSION,
        sh::TARGET_WHERE,
        sh::VALUES,
        sh::SHAPE_CLASS,
        sh::LIST_PARAMETER_EXPRESSION_FUNCTION,
        sh::NAMED_PARAMETER_EXPRESSION_FUNCTION,
        sh::NODE_EXPRESSION_FUNCTION,
        sh::BODY_EXPRESSION,
        sh::RULE_SET,
        sh::HAS_RULE,
        sh::INCLUDES_RULE_SET,
        sh::RULE_PROCESSOR,
        sh::LAYER,
        sh::RUN_ONCE,
        sh::EXPECTED_PREDICATE,
        sh::SPARQL_RULE_TEMPLATE,
    ]
};

impl purrdf_hash::error::StructuredError for ShaclProfile {
    fn visit<'error>(&'error self, visitor: &mut dyn purrdf_hash::error::ErrorVisitor<'error>) {
        visitor.variant(match self {
            Self(Identity::Legacy) => "shacl-profile-legacy",
            Self(Identity::Recommendation) => "shacl-profile-rec-2017-07-20",
            Self(Identity::WorkingDraft) => "shacl-profile-wd-2026-09-18",
            Self(Identity::EditorsDraft) => "shacl-profile-ed-2026-10-16",
            Self(Identity::EditorsDraft20261106) => "shacl-profile-ed-2026-11-06",
            Self(Identity::EditorsDraft20261126) => "shacl-profile-ed-2026-11-26",
        });
    }
}

impl ShaclProfile {
    /// The existing compatibility law, including its frozen query restrictions.
    pub const LEGACY: Self = Self(Identity::Legacy);

    /// SHACL REC 2017-07-20, with the incorporated-errata XPath 2.0 law.
    ///
    /// SPARQL 1.1 references XPath 2.0's First Edition. The Second Edition named
    /// by [`Self::xpath_specification`] incorporates that edition's errata.
    pub const REC_20170720: Self = Self(Identity::Recommendation);

    /// SHACL Core WD 2026-09-17 and SPARQL WD 2026-09-18, with XPath 3.1.
    pub const WD_20260918: Self = Self(Identity::WorkingDraft);

    /// The SHACL 1.2 Core and SPARQL Extensions editor's drafts at the
    /// `w3c/data-shapes` commit `4cd469867a1cc6d2fff80e8a40723b26c695d67a`
    /// (committed 2026-10-16), with XPath 3.1.
    ///
    /// This is [`Self::WD_20260918`] plus the semantics first published after
    /// that working draft: node-expression `sh:deactivated` on SPARQL-based
    /// constraints and `sh:expression` constraints, the `owl:versionIRI` step of
    /// the SPARQL prefix path, the refusal of blank nodes as SPARQL-function
    /// arguments, and rule sets as `sh:entailment` values.
    pub const ED_20261016: Self = Self(Identity::EditorsDraft);

    /// The editor's drafts at W3C commit
    /// `40231dfb97c5b606d22ae733947c0d14b4f45c07` (2026-11-06).
    /// List-function arguments are evaluated in the caller's scope before the
    /// body runs; a shared run-once rule executes once per distinct focus node.
    pub const ED_20261106: Self = Self(Identity::EditorsDraft20261106);

    /// The editor's drafts at W3C commit
    /// `b59a977a336fd7e99a1312318923fc2ceaca7ba8` (2026-11-26).
    /// Shapes can condition validation of each focus node on other shapes.
    pub const ED_20261126: Self = Self(Identity::EditorsDraft20261126);

    /// The stable identifier accepted by [`Self::from_id`].
    #[must_use]
    pub const fn id(self) -> &'static str {
        match self.0 {
            Identity::Legacy => "legacy",
            Identity::Recommendation => "shacl-rec-2017-07-20",
            Identity::WorkingDraft => "shacl-wd-2026-09-18",
            Identity::EditorsDraft => "shacl-ed-2026-10-16",
            Identity::EditorsDraft20261106 => "shacl-ed-2026-11-06",
            Identity::EditorsDraft20261126 => "shacl-ed-2026-11-26",
        }
    }

    /// Decode one exact supported identifier.
    ///
    /// # Errors
    ///
    /// Returns [`UnsupportedProfile`] for every other spelling or date.
    pub fn from_id(id: &str) -> Result<Self, UnsupportedProfile> {
        match id {
            "legacy" => Ok(Self::LEGACY),
            "shacl-rec-2017-07-20" => Ok(Self::REC_20170720),
            "shacl-wd-2026-09-18" => Ok(Self::WD_20260918),
            "shacl-ed-2026-10-16" => Ok(Self::ED_20261016),
            "shacl-ed-2026-11-06" => Ok(Self::ED_20261106),
            "shacl-ed-2026-11-26" => Ok(Self::ED_20261126),
            _ => Err(UnsupportedProfile { id: id.to_owned() }),
        }
    }

    /// The dated Core specification; the compatibility law has no dated claim.
    #[must_use]
    pub const fn core_specification(self) -> Option<&'static str> {
        match self.0 {
            Identity::Legacy => None,
            Identity::Recommendation => Some("https://www.w3.org/TR/2017/REC-shacl-20170720/"),
            Identity::WorkingDraft => Some("https://www.w3.org/TR/2026/WD-shacl12-core-20260917/"),
            Identity::EditorsDraft => Some(
                "https://github.com/w3c/data-shapes/blob/4cd469867a1cc6d2fff80e8a40723b26c695d67a/shacl12-core/index.html",
            ),
            Identity::EditorsDraft20261106 => Some(
                "https://github.com/w3c/data-shapes/blob/40231dfb97c5b606d22ae733947c0d14b4f45c07/shacl12-core/index.html",
            ),
            Identity::EditorsDraft20261126 => Some(
                "https://github.com/w3c/data-shapes/blob/b59a977a336fd7e99a1312318923fc2ceaca7ba8/shacl12-core/index.html",
            ),
        }
    }

    /// The dated SPARQL extension specification.
    #[must_use]
    pub const fn sparql_specification(self) -> Option<&'static str> {
        match self.0 {
            Identity::Legacy => None,
            Identity::Recommendation => Some("https://www.w3.org/TR/2017/REC-shacl-20170720/"),
            Identity::WorkingDraft => {
                Some("https://www.w3.org/TR/2026/WD-shacl12-sparql-20260918/")
            }
            Identity::EditorsDraft => Some(
                "https://github.com/w3c/data-shapes/blob/4cd469867a1cc6d2fff80e8a40723b26c695d67a/shacl12-sparql/index.html",
            ),
            Identity::EditorsDraft20261106 => Some(
                "https://github.com/w3c/data-shapes/blob/40231dfb97c5b606d22ae733947c0d14b4f45c07/shacl12-sparql/index.html",
            ),
            Identity::EditorsDraft20261126 => Some(
                "https://github.com/w3c/data-shapes/blob/b59a977a336fd7e99a1312318923fc2ceaca7ba8/shacl12-sparql/index.html",
            ),
        }
    }

    /// Whether this is a SHACL 1.2 law: the working draft or the editor's draft
    /// that extends it. Every semantic the working draft states is shared by both.
    #[must_use]
    pub const fn is_shacl12(self) -> bool {
        matches!(
            self.0,
            Identity::WorkingDraft
                | Identity::EditorsDraft
                | Identity::EditorsDraft20261106
                | Identity::EditorsDraft20261126
        )
    }

    /// Whether the native admission path recognizes this IRI in its built-in role.
    ///
    /// This does not classify RDF triples. Call only from a native role reader,
    /// not from the asserted graph or a graph-declared component's parameter lookup.
    pub(crate) fn recognizes_native_role(self, iri: &str) -> bool {
        self != Self::REC_20170720 || !LATER_NATIVE_ROLES.contains(&iri)
    }

    /// Whether this spelling selects the all-rules entailment regime.
    pub(crate) fn reads_all_rules_entailment(self, iri: &str) -> bool {
        use crate::model::sh;

        match iri {
            sh::RULES_ENTAILMENT => self.is_shacl12() || self == Self::LEGACY,
            sh::RULES => self == Self::LEGACY,
            _ => false,
        }
    }

    /// Whether a data-graph `sh:shape` triple adds an explicit focus node.
    pub(crate) const fn reads_explicit_shape_targets(self) -> bool {
        matches!(self.0, Identity::Legacy) || self.is_shacl12()
    }

    /// Whether the engine reads the semantics first published after the working
    /// draft ([`Self::ED_20261016`]) under this law.
    ///
    /// The editor's draft reads them. The compatibility law reads everything the
    /// engine implements. The 2017 Recommendation and the working draft read
    /// exactly their own texts, which state none of them.
    #[must_use]
    pub(crate) const fn reads_editors_draft_semantics(self) -> bool {
        matches!(
            self.0,
            Identity::Legacy
                | Identity::EditorsDraft
                | Identity::EditorsDraft20261106
                | Identity::EditorsDraft20261126
        )
    }

    /// Whether the November draft's eager list arguments and shared run-once
    /// focus identity apply. Earlier dated laws and the default stay unchanged.
    pub(crate) const fn reads_november_draft_semantics(self) -> bool {
        matches!(
            self.0,
            Identity::EditorsDraft20261106 | Identity::EditorsDraft20261126
        )
    }

    /// Whether Core conditions apply to validation, separately from rule conditions.
    pub(crate) const fn reads_validation_conditions(self) -> bool {
        matches!(self.0, Identity::EditorsDraft20261126)
    }

    pub(crate) fn admit_validation_conditions(
        self,
        has_conditions: bool,
    ) -> Result<(), crate::ShapesError> {
        if has_conditions && !self.reads_validation_conditions() {
            return Err(crate::PreparationRefusal::UnsupportedValidationConditions(self).into());
        }
        Ok(())
    }

    /// The required native XPath law's exact specification.
    ///
    /// The 2017 Recommendation uses XPath 2.0 Second Edition's incorporated errata.
    /// The drafts use the XPath 3.1 Recommendation referenced by the SPARQL 1.2
    /// Working Draft of 20 August 2026.
    /// The compatibility law leaves regex selection to the caller.
    #[must_use]
    pub const fn xpath_specification(self) -> Option<&'static str> {
        match self.0 {
            Identity::Legacy => None,
            Identity::Recommendation => {
                Some("https://www.w3.org/TR/2010/REC-xpath-functions-20101214/")
            }
            Identity::WorkingDraft
            | Identity::EditorsDraft
            | Identity::EditorsDraft20261106
            | Identity::EditorsDraft20261126 => {
                Some("https://www.w3.org/TR/2017/REC-xpath-functions-31-20170321/")
            }
        }
    }

    /// The native XPath law required by this exact SHACL bundle.
    ///
    /// The compatibility law has no implicit native selection. The returned type
    /// is the compiler's own law identity, rather than a separate SHACL regex
    /// profile that could drift from it.
    #[must_use]
    pub const fn xpath_profile(self) -> Option<Profile> {
        match self.0 {
            Identity::Legacy => None,
            Identity::Recommendation => Some(Profile::Xpath20),
            Identity::WorkingDraft
            | Identity::EditorsDraft
            | Identity::EditorsDraft20261106
            | Identity::EditorsDraft20261126 => Some(Profile::Xpath31),
        }
    }

    /// Resolve the bundle's native XPath request and admit a caller override.
    ///
    /// A dated bundle selects its required law with [`Limits::default`] unless
    /// the caller supplies finite limits for that same law. Every supplied limit,
    /// including zero, is preserved. The compatibility law passes the explicit
    /// request through unchanged and selects no native law when it is absent.
    ///
    /// This resolves configuration only. The native compiler and every reused
    /// program still admit the current source, program and storage requirements,
    /// and each execution receives fresh runtime budgets.
    ///
    /// # Errors
    ///
    /// [`XPathProfileConflict`] when an override would replace the XPath law
    /// required by the selected dated bundle.
    pub fn resolve_xpath(
        self,
        selection: Option<(Profile, Limits)>,
    ) -> Result<Option<(Profile, Limits)>, XPathProfileConflict> {
        let Some(required) = self.xpath_profile() else {
            return Ok(selection);
        };
        match selection {
            Some((requested, _)) if requested != required => Err(XPathProfileConflict {
                profile: self,
                required,
                requested,
            }),
            Some(selection) => Ok(Some(selection)),
            None => Ok(Some((required, Limits::default()))),
        }
    }

    /// Audit a parsed query for its actual SHACL purpose.
    ///
    /// `parameters` contains the names, without `?`/`$`, of declared pre-bound
    /// parameters. Constraint/validator roles additionally supply their standard
    /// bindings; function/target-type roles supply only their parameters. A SELECT
    /// target produces `$this`, while its ASK inverse pre-binds `$this`.
    ///
    /// The audit visits nested patterns and expressions, including aggregate
    /// operands and EXISTS. It does not evaluate the query or admit a regex
    /// program. Successful query admission alone is no validation verdict.
    ///
    /// # Errors
    ///
    /// Returns a typed [`AdmissionRefusal`] for the first prohibited construct or
    /// a query form incompatible with `purpose`. `SERVICE` is refused under every
    /// law because PurRDF's SHACL execution is local and deterministic.
    pub fn admit_query(
        self,
        purpose: QueryPurpose,
        query: &Query,
        parameters: &[&str],
    ) -> Result<(), AdmissionRefusal> {
        crate::prebinding::admit(self, purpose, query, parameters.iter().copied())
    }
}

impl fmt::Display for ShaclProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.id())
    }
}

/// An identifier for which this engine has no named SHACL law.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnsupportedProfile {
    id: String,
}

impl UnsupportedProfile {
    /// The exact unsupported input, retained without normalization.
    #[must_use]
    pub fn id(&self) -> &str {
        &self.id
    }
}

impl fmt::Display for UnsupportedProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "unsupported SHACL profile {:?}", self.id)
    }
}

impl std::error::Error for UnsupportedProfile {}

impl purrdf_hash::error::StructuredError for UnsupportedProfile {
    purrdf_hash::error_visit! {
        @record self { id } => "shacl-unsupported-profile" { "id" => Text(&self.id) }
    }
}

/// An explicit regex override incompatible with the selected dated SHACL law.
///
/// Changing finite limits within the required law is compatible. This error
/// identifies a semantic-law conflict before parsing or execution can substitute
/// another law or fall back to compatibility behavior.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct XPathProfileConflict {
    profile: ShaclProfile,
    required: Profile,
    requested: Profile,
}

impl XPathProfileConflict {
    /// The dated SHACL bundle requiring this regex law.
    #[must_use]
    pub const fn profile(self) -> ShaclProfile {
        self.profile
    }

    /// The native XPath law required by that bundle.
    #[must_use]
    pub const fn required(self) -> Profile {
        self.required
    }

    /// The incompatible native XPath law supplied by the caller.
    #[must_use]
    pub const fn requested(self) -> Profile {
        self.requested
    }
}

impl fmt::Display for XPathProfileConflict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} requires {}, but the regex override requests {}",
            self.profile,
            self.required.name(),
            self.requested.name()
        )
    }
}

impl std::error::Error for XPathProfileConflict {}

impl purrdf_hash::error::StructuredError for XPathProfileConflict {
    purrdf_hash::error_visit! {
        @record self { profile, required, requested } => "shacl-xpath-profile-conflict" {
            "profile" => Record(&self.profile), "required" => Record(&self.required),
            "requested" => Record(&self.requested),
        }
    }
}

/// The admitted law, source occurrences and existing native execution home of
/// one immutable preparation/binding. No request is allocated for Legacy's
/// unselected path.
#[derive(Clone, Debug)]
pub(crate) struct Request {
    pub(crate) profile: ShaclProfile,
    native: Option<crate::xpath::Configuration>,
    sources: Option<std::sync::Arc<crate::shapes::ConstraintSources>>,
}

impl Request {
    pub(crate) const fn sources(
        &self,
    ) -> Option<&std::sync::Arc<crate::shapes::ConstraintSources>> {
        self.sources.as_ref()
    }

    pub(crate) fn admit(
        prepared: &crate::engine::PreparedShapes,
    ) -> Result<Option<Self>, crate::report::CompleteValidationError> {
        Self::admit_for(prepared, crate::shapes::SourcePurpose::Validation)
    }

    /// Govern a standalone rules operation whose model grammar is already
    /// admitted. Legacy source replay is carried by that grammar capability.
    pub(crate) fn run_rules<T>(
        shapes: &crate::shapes::Shapes,
        operation: impl FnOnce() -> Result<T, crate::report::CompleteValidationError>,
    ) -> Result<T, crate::report::CompleteValidationError> {
        if shapes.validation_options.shacl_profile == ShaclProfile::LEGACY
            && shapes.validation_options.xpath_regex.is_none()
        {
            return operation();
        }
        let prepared = crate::engine::PreparedShapes::new(std::sync::Arc::new(shapes.clone()));
        match Self::admit_for(&prepared, crate::shapes::SourcePurpose::Rules)? {
            Some(request) => request.run(operation),
            None => operation(),
        }
    }

    fn admit_for(
        prepared: &crate::engine::PreparedShapes,
        purpose: crate::shapes::SourcePurpose,
    ) -> Result<Option<Self>, crate::report::CompleteValidationError> {
        let options = &prepared.shapes().validation_options;
        let requested = options
            .shacl_profile
            .resolve_xpath(options.xpath_regex)
            .map_err(crate::report::CompleteValidationError::XPathProfile)?;
        let selection = if requested.is_some()
            && let Some(native) = crate::xpath::current()
        {
            options
                .shacl_profile
                .resolve_xpath(Some((native.profile, native.limits)))
                .map_err(crate::report::CompleteValidationError::XPathProfile)?
        } else {
            requested
        };
        let sources = if options.shacl_profile == ShaclProfile::LEGACY
            && purpose == crate::shapes::SourcePurpose::Rules
        {
            None
        } else {
            prepared
                .shapes()
                .admitted_sources(options.shacl_profile, purpose)?
        };
        if selection.is_none() && sources.is_none() {
            return Ok(None);
        }
        let native =
            selection.map(|(profile, limits)| prepared.xpath_configuration(profile, limits));
        if options.shacl_profile != ShaclProfile::LEGACY
            && let Some(configuration) = &native
        {
            configuration
                .admit_declared_patterns()
                .map_err(|error| crate::report::CompleteValidationError::XPath(Box::new(error)))?;
        }
        Ok(Some(Self {
            profile: options.shacl_profile,
            native,
            sources,
        }))
    }

    /// Carry this law through the existing query/native scopes, and defer error
    /// projection until the actual governor and typed source/report result agree.
    pub(crate) fn run<T>(
        &self,
        operation: impl FnOnce() -> Result<T, crate::report::CompleteValidationError>,
    ) -> Result<T, crate::report::CompleteValidationError> {
        let execute = || {
            let scope = crate::query_law::enter(self.profile, self.sources.as_ref());
            let outcome = operation();
            if let Some(state) = crate::sparql::current_governors()
                && let Some(error) = crate::report::CompleteValidationError::resource(&state)
            {
                return Err(match outcome {
                    Err(original) => error.with_rule_coordinates(original),
                    Ok(_) => error,
                });
            }
            let failure = scope
                .runtime
                .as_ref()
                .and_then(|runtime| runtime.take_failure());
            match outcome {
                Ok(value) => failure.map_or(Ok(value), |failure| Err(failure.into_public())),
                Err(error) if error.is_generic_execution() => Err(match failure {
                    Some(failure) => failure.into_public().with_rule_coordinates(error),
                    None => error,
                }),
                Err(error) => Err(error),
            }
        };
        match &self.native {
            Some(configuration) => configuration
                .run(execute)
                .map_err(crate::report::CompleteValidationError::from_native_run),
            None => execute(),
        }
    }
}

/// The role determining a query's pre-bound variables and permitted query form.
///
/// AF rules, functions and targets, and draft node expressions retain their own
/// role bindings. Choosing one of these roles audits pre-binding; declarations
/// and extension applicability are checked by their respective shape parsers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum QueryPurpose {
    /// An `sh:sparql` SELECT constraint, with `$this` pre-bound.
    SelectConstraint,
    /// A SELECT component validator, with `$this` and component parameters.
    SelectValidator,
    /// An ASK component validator, with `$this`, `$value` and parameters.
    AskValidator,
    /// An AF CONSTRUCT rule, with the focus node bound to `$this`.
    ConstructRule,
    /// A global CONSTRUCT rule, with only its template parameters pre-bound.
    ///
    /// SHACL 1.2 Inference Rules executes a global SPARQL rule without the
    /// initial focus-node binding used by a shape rule.
    GlobalConstructRule,
    /// An AF SELECT or ASK function body, with its parameters pre-bound.
    Function,
    /// An AF SELECT target type, with its parameters pre-bound.
    TargetType,
    /// An AF SELECT target that produces focus nodes without pre-binding `$this`.
    SelectTarget,
    /// An AF ASK target inverse, with the candidate `$this` pre-bound.
    AskTarget,
    /// A SELECT node expression, with the current `$this` pre-bound.
    SelectExpression,
    /// A scalar expression's generated SELECT, with `$this` pre-bound.
    ScalarExpression,
}

impl purrdf_hash::error::StructuredError for QueryPurpose {
    purrdf_hash::error_visit! {
        SelectConstraint => "shacl-query-select-constraint" {},
        SelectValidator => "shacl-query-select-validator" {},
        AskValidator => "shacl-query-ask-validator" {},
        ConstructRule => "shacl-query-construct-rule" {},
        GlobalConstructRule => "shacl-query-global-construct-rule" {},
        Function => "shacl-query-function" {},
        TargetType => "shacl-query-target-type" {},
        SelectTarget => "shacl-query-select-target" {},
        AskTarget => "shacl-query-ask-target" {},
        SelectExpression => "shacl-query-select-expression" {},
        ScalarExpression => "shacl-query-scalar-expression" {},
    }
}

impl QueryPurpose {
    pub(crate) fn accepts(self, query: &Query) -> bool {
        match self {
            Self::SelectConstraint
            | Self::SelectValidator
            | Self::TargetType
            | Self::SelectTarget
            | Self::SelectExpression
            | Self::ScalarExpression => matches!(query, Query::Select { .. }),
            Self::AskValidator | Self::AskTarget => matches!(query, Query::Ask { .. }),
            Self::ConstructRule | Self::GlobalConstructRule => {
                matches!(query, Query::Construct { .. })
            }
            Self::Function => matches!(query, Query::Select { .. } | Query::Ask { .. }),
        }
    }

    pub(crate) const fn binds_this(self) -> bool {
        !matches!(
            self,
            Self::Function | Self::TargetType | Self::SelectTarget | Self::GlobalConstructRule
        )
    }

    pub(crate) const fn binds_shape_context(self) -> bool {
        matches!(
            self,
            Self::SelectConstraint | Self::SelectValidator | Self::AskValidator
        )
    }
}

/// Why a query cannot be admitted under the selected pre-binding law.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum AdmissionReason {
    /// Contextual application algebra requires its dedicated preparation route.
    ContextualApplication,
    /// A MINUS pattern forbidden for this query role.
    Minus,
    /// A federated SERVICE pattern; remote execution is never admitted.
    Service,
    /// A VALUES clause forbidden wholly or because it mentions a pre-bound name.
    Values,
    /// Assignment to a potentially pre-bound variable.
    Assignment,
    /// A REC subquery omits a required potentially pre-bound variable.
    SubqueryProjection,
    /// The algebra has the wrong query form for its declared purpose.
    QueryForm,
}

impl purrdf_hash::error::StructuredError for AdmissionReason {
    purrdf_hash::error_visit! {
        ContextualApplication => "shacl-admission-contextual-application" {},
        Minus => "shacl-admission-minus" {},
        Service => "shacl-admission-service" {},
        Values => "shacl-admission-values" {},
        Assignment => "shacl-admission-assignment" {},
        SubqueryProjection => "shacl-admission-subquery-projection" {},
        QueryForm => "shacl-admission-query-form" {},
    }
}

/// A structured query-admission failure, separate from a data violation.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AdmissionRefusal {
    profile: ShaclProfile,
    purpose: QueryPurpose,
    reason: AdmissionReason,
    variable: Option<String>,
}

impl AdmissionRefusal {
    pub(crate) fn new(
        profile: ShaclProfile,
        purpose: QueryPurpose,
        reason: AdmissionReason,
        variable: Option<String>,
    ) -> Self {
        Self {
            profile,
            purpose,
            reason,
            variable,
        }
    }

    /// The law used for this audit.
    #[must_use]
    pub const fn profile(&self) -> ShaclProfile {
        self.profile
    }

    /// The role used to determine potential pre-bindings.
    #[must_use]
    pub const fn purpose(&self) -> QueryPurpose {
        self.purpose
    }

    /// The stable refusal category.
    #[must_use]
    pub const fn reason(&self) -> AdmissionReason {
        self.reason
    }

    /// The implicated variable, without its sigil, when the restriction names one.
    #[must_use]
    pub fn variable(&self) -> Option<&str> {
        self.variable.as_deref()
    }
}

impl fmt::Display for AdmissionRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let description = match self.reason {
            AdmissionReason::ContextualApplication => {
                "contextual application algebra requires its typed preparation route"
            }
            AdmissionReason::Minus => "MINUS is forbidden",
            AdmissionReason::Service => "SERVICE is forbidden",
            AdmissionReason::Values => "VALUES is forbidden",
            AdmissionReason::Assignment => {
                "assignment to a potentially pre-bound variable is forbidden"
            }
            AdmissionReason::SubqueryProjection => {
                "subquery omits a required potentially pre-bound variable"
            }
            AdmissionReason::QueryForm => "query form does not match its SHACL purpose",
        };
        write!(
            f,
            "{description} under {} for {:?}",
            self.profile, self.purpose
        )?;
        if let Some(variable) = &self.variable {
            write!(f, ": ?{variable}")?;
        }
        Ok(())
    }
}

impl std::error::Error for AdmissionRefusal {}

impl purrdf_hash::error::StructuredError for AdmissionRefusal {
    purrdf_hash::error_visit! {
        @record self { profile, purpose, reason, variable } => "shacl-admission-refusal" {
            "profile" => Record(&self.profile), "purpose" => Record(&self.purpose),
            "reason" => Record(&self.reason),
            "variable" => Value(self.variable.as_deref().map_or(
                purrdf_hash::error::ErrorValue::Absent, purrdf_hash::error::ErrorValue::Text)),
        }
    }
}
