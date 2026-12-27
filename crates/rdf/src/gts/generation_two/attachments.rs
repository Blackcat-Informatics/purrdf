// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Caller-declared relations join visible metadata to attachment byte offsets.

mod relation;
mod statements;
#[cfg(test)]
mod tests;

use core::ops::ControlFlow;
use std::sync::Arc;

use purrdf_core::hash::reserve_map_with_memory;
use purrdf_core::ir::validate::validate_iri_with_memory;
use purrdf_core::{DatasetView, FastMap, LossLedger, SparqlRequest, SparqlResult, TermValue};
use purrdf_gts::reader::{GtsReadLimitError, GtsReadLimits};
use purrdf_gts::v2::{
    AttachmentRead, AttachmentStatus, BindingCoverage, BindingQuery, DefinitionQuery,
    DefinitionSelection, RdfFold, SignatureInputs, SubstringCoverage, SubstringPlan, TypedValue,
};
use purrdf_lex::allocation::{Memory, Resident};
use purrdf_sparql_eval::{
    ExtensionEnv, GovernedOutcome, NativeSparqlEngine, PropertyFunctionRegistry, QueryGovernors,
    QueryOptions,
};
use thin_rust_error::{ErrorValue, ErrorVisitor, StructuredError, visit_list};

use self::relation::Relation;
pub use self::statements::{StatementCoverage, StatementRelations, StatementWitness};
use super::{Projection, WireId, native_id, project_terms, read_diagnostic, term_reference_error};
use crate::gts::substrings::SearchBudget;
use crate::gts::{admit_gts_substring_input, authenticated_gts_read_limits_v1};
use crate::{RdfDataset, RdfDiagnostic};

/// One fixed literal search over the distinct visible bound blob names.
#[derive(Debug, Clone, Copy)]
pub struct AttachmentSearch<'a> {
    /// Predicate for (blob digest, zero-based decoded byte offset).
    pub iri: &'a str,
    /// Exact octets. An empty literal matches every boundary.
    pub literal: &'a [u8],
    /// Maximum filter tests per distinct blob.
    pub probe_limit: u64,
    /// Maximum total body bytes supplied to the matcher.
    pub max_bytes: usize,
    /// Maximum total offsets across distinct blobs.
    pub max_matches: usize,
}

/// Explicit host relations for a single visible file fold.
#[derive(Debug, Clone, Copy)]
pub struct AttachmentRelations<'a> {
    /// Predicate for (RDF term, lowercase hexadecimal digest as a simple literal).
    pub binding_iri: &'a str,
    /// Limit the binding and hit relations to one exact blob referent.
    /// An absent selection retains all visible bindings.
    pub binding: Option<BindingQuery>,
    /// Omit the search to inspect bindings even when a body is unavailable.
    pub search: Option<AttachmentSearch<'a>>,
    /// Join visible physical reifier and annotation occurrences to the same terms.
    pub statements: Option<StatementRelations<'a>>,
    /// Predicate from a visibly used term to each of its exact dictionary
    /// occurrences. Supply the operand fold and the term to match before conversion.
    pub dictionary: Option<(&'a str, &'a RdfFold, WireId)>,
    /// Predicate from a visibly used literal to its typed occurrences in
    /// the inclusive range. Both endpoints use the same stored kind.
    pub values: Option<(&'a str, [TypedValue<'a>; 2])>,
    /// Build ordered lookups and permit authenticated substring exclusions.
    /// Disable both to compare with exhaustive execution.
    pub indexed: bool,
}

/// Resolution and search evidence for one distinct visible binding target.
#[derive(Debug)]
pub struct AttachmentCoverage {
    /// Unit-domain digest named by the binding.
    pub digest: [u8; 32],
    /// Resolution against visible declarations in this file.
    pub status: AttachmentStatus,
    /// Exact coverage, absent for a metadata-only view.
    pub coverage: Option<SubstringCoverage>,
    /// Occurrence and signer supporting the probe when applicable.
    pub plan: Option<SubstringPlan>,
    /// Overlapping matches before any SPARQL join or slice.
    pub matches: usize,
}

impl StructuredError for AttachmentCoverage {
    fn visit<'a>(&'a self, visitor: &mut dyn ErrorVisitor<'a>) {
        visitor.variant("gts-attachment-coverage");
        visitor.value(Some("digest"), ErrorValue::Bytes(&self.digest));
        visitor.value(
            Some("status"),
            ErrorValue::Code(match self.status {
                AttachmentStatus::Verified => "verified",
                AttachmentStatus::Unavailable => "unavailable",
                AttachmentStatus::Undeclared => "undeclared",
            }),
        );
        let (coverage, bytes) = match self.coverage {
            None => ("unsearched", 0),
            Some(SubstringCoverage::Scanned { body_bytes }) => ("scanned", body_bytes),
            Some(SubstringCoverage::Excluded) => ("excluded", 0),
            Some(SubstringCoverage::Incomplete) => ("incomplete", 0),
        };
        visitor.value(Some("coverage"), ErrorValue::Code(coverage));
        visitor.value(Some("bytes"), ErrorValue::ByteCount(bytes.into()));
        visitor.value(Some("matches"), ErrorValue::Unsigned(self.matches as u128));
        if let Some(plan) = &self.plan {
            visitor.value(
                Some("segment"),
                ErrorValue::Unsigned(plan.target.segment.into()),
            );
            visitor.value(
                Some("position"),
                ErrorValue::Unsigned(plan.target.position.into()),
            );
            if let Some(member) = plan.target.member {
                visitor.value(Some("member"), ErrorValue::Unsigned(member.into()));
            }
            visitor.value(Some("decision"), ErrorValue::Code(plan.decision.as_str()));
            if let Some(index) = &plan.index_id {
                visitor.value(Some("index"), ErrorValue::Bytes(index));
            }
            if let Some(signer) = &plan.signer {
                visitor.value(Some("signer"), ErrorValue::Bytes(signer));
            }
        }
    }
}

/// Scope of the attachment inventory and work done to prepare the relations.
#[derive(Debug)]
pub struct AttachmentEvidence {
    /// Visible bindings whose term is named in this file.
    pub bindings: usize,
    /// Visible ground bindings without an RDF term. These cannot join the RDF relation.
    pub unanchored: usize,
    /// Examined bindings and signed restrictions for a requested blob.
    pub selection: Option<BindingCoverage>,
    /// Applied suppression frames without verified authentication.
    pub unauthenticated_suppress: u64,
    /// One entry for each digest in the named relation, in first binding order.
    pub targets: Vec<AttachmentCoverage>,
    /// Physical identities retained when statement predicates are declared.
    pub statements: Option<StatementCoverage>,
    /// Physical definitions with a visible use in the prepared view.
    pub dictionary: Option<DefinitionSelection>,
    /// Stored value occurrences with a visible use in the prepared view.
    pub values: Option<DefinitionSelection>,
}

impl StructuredError for AttachmentEvidence {
    fn visit<'a>(&'a self, visitor: &mut dyn ErrorVisitor<'a>) {
        visitor.variant("gts-attachment-evidence");
        if let Some(selection) = &self.selection {
            visitor.value(Some("selection"), ErrorValue::Record(selection));
        }
        visitor.value(
            Some("bindings"),
            ErrorValue::Unsigned(self.bindings as u128),
        );
        visitor.value(
            Some("unanchored"),
            ErrorValue::Unsigned(self.unanchored as u128),
        );
        visitor.value(
            Some("unauthenticated_suppress"),
            ErrorValue::Unsigned(self.unauthenticated_suppress.into()),
        );
        visit_list(
            visitor,
            Some("targets"),
            self.targets.iter().map(|entry| ErrorValue::Record(entry)),
        );
        if let Some(dictionary) = &self.dictionary {
            visitor.value(Some("dictionary"), ErrorValue::Record(dictionary));
        }
        if let Some(values) = &self.values {
            visitor.value(Some("values"), ErrorValue::Record(values));
        }
        if let Some(statements) = &self.statements {
            visitor.value(Some("statements"), ErrorValue::Record(statements));
        }
    }
}

/// Visible RDF and attachment relations sharing the same blank node scopes.
/// The relations add no RDF statements. Their scope is the complete file,
/// including any readable suffix, independent of the active SPARQL graph.
pub struct AttachmentView {
    dataset: Arc<RdfDataset>,
    env: ExtensionEnv<'static>,
    evidence: AttachmentEvidence,
    losses: LossLedger,
}

purrdf_hash::debug_non_exhaustive!(AttachmentView { evidence });

/// SPARQL answer together with the visible binding and search inventory.
#[derive(Debug)]
pub struct AttachmentAnswer<R = SparqlResult> {
    /// Complete result or a governed outcome carrying the answer bound.
    pub result: R,
    /// Coverage before SPARQL filtering, aggregation and pagination.
    pub evidence: AttachmentEvidence,
}

impl<R: StructuredError> StructuredError for AttachmentAnswer<R> {
    thin_rust_error::error_visit! {
        @record self { result, evidence } => "gts-attachment-answer" {
            "result" => Record(&self.result),
            "evidence" => Record(&self.evidence),
        }
    }
}

/// Read one public file and evaluate a query over explicitly declared relations.
/// The host authenticates the audience and supplies trust for index exclusions.
/// The read's decoded ceiling also caps the total search bytes. Its row
/// ceiling bounds each visible RDF, binding, definition, statement and offset table.
/// A smaller search budget takes precedence.
///
/// # Errors
/// Returns a read, projection, search or SPARQL diagnostic. No partial result
/// escapes an incomplete search.
pub fn query_gts_attachments(
    bytes: &[u8],
    audience: &[u8],
    limits: GtsReadLimits,
    signatures: &SignatureInputs<'_>,
    relations: AttachmentRelations<'_>,
    query: &str,
) -> Result<AttachmentAnswer, RdfDiagnostic> {
    let view = read_view(bytes, audience, limits, signatures, relations)?;
    Ok(AttachmentAnswer {
        result: view.query(query)?,
        evidence: view.evidence,
    })
}

/// Run SPARQL over the same bounded visible file fold as [query_gts_attachments].
/// Read limits cover preparation and every requested search. Governors
/// apply to SPARQL execution, including relation invocations. A trip
/// retains the answer bound, the governor receipt and file coverage.
///
/// # Errors
/// Returns a read, projection, search or query diagnostic. Incomplete
/// searches cannot supply even a partial SPARQL answer.
pub fn query_gts_attachments_governed(
    bytes: &[u8],
    audience: &[u8],
    limits: GtsReadLimits,
    signatures: &SignatureInputs<'_>,
    relations: AttachmentRelations<'_>,
    query: &str,
    governors: &QueryGovernors,
) -> Result<AttachmentAnswer<GovernedOutcome>, RdfDiagnostic> {
    let view = read_view(bytes, audience, limits, signatures, relations)?;
    let result = NativeSparqlEngine::new().query_governed_view(
        view.dataset(),
        request(query),
        &view.options(),
        governors,
    )?;
    Ok(AttachmentAnswer {
        result,
        evidence: view.evidence,
    })
}

fn request(query: &str) -> SparqlRequest<'_> {
    SparqlRequest {
        query,
        base_iri: None,
        substitutions: &[],
    }
}

fn read_view(
    bytes: &[u8],
    audience: &[u8],
    limits: GtsReadLimits,
    signatures: &SignatureInputs<'_>,
    mut relations: AttachmentRelations<'_>,
) -> Result<AttachmentView, RdfDiagnostic> {
    admit_gts_substring_input(bytes.len(), limits)?;
    if let Some(search) = &mut relations.search {
        if search.literal.len() > limits.total_decoded_bytes {
            return Err(RdfDiagnostic::error(
                "gts-attachment-literal",
                "attachment literal exceeds the decoded byte limit",
            ));
        }
        search.max_bytes = search.max_bytes.min(limits.total_decoded_bytes);
        search.max_matches = search.max_matches.min(limits.rows);
    }
    if let Some(selection) = &mut relations.binding {
        selection.payload_limit = selection
            .payload_limit
            .min(limits.total_decoded_bytes as u64);
        selection.location_limit = selection.location_limit.min(limits.rows as u64);
    }
    let prepare = if relations.statements.is_some()
        || relations.dictionary.is_some()
        || relations.values.is_some()
        || (relations.indexed && relations.binding.is_some())
    {
        AttachmentRead::read_indexed
    } else {
        AttachmentRead::read
    };
    let read = prepare(
        bytes,
        authenticated_gts_read_limits_v1(limits),
        signatures,
        None,
        audience,
    )
    .map_err(read_diagnostic)?
    .ok_or_else(|| {
        RdfDiagnostic::error(
            "gts-attachment-generation",
            "attachment queries require generation 2",
        )
    })?;
    let rows = read.rdf().lines().count();
    let bindings = read.bindings().filter(|(term, _)| term.is_some()).count();
    if rows.max(bindings) > limits.rows {
        return Err(crate::gts_core::read_limit_failure(
            GtsReadLimitError::rows(rows.max(bindings), limits),
        ));
    }
    AttachmentView::prepare_bounded(&read, &relations, Some(limits))
}

impl AttachmentView {
    /// Project visible lines and named bindings with one native term translation.
    /// Statement, dictionary and value relations require [`AttachmentRead::read_indexed`].
    /// A requested search visits each distinct selected digest once before evaluating
    /// SPARQL, even if a later join, filter or limit removes all its matches.
    ///
    /// # Errors
    /// Refuses invalid value ranges, invalid or duplicate relation IRIs, failed RDF admission, missing
    /// bodies for a requested search, exhausted budgets or allocation failures.
    pub fn prepare(
        read: &AttachmentRead<'_>,
        relations: AttachmentRelations<'_>,
    ) -> Result<Self, RdfDiagnostic> {
        Self::prepare_bounded(read, &relations, None)
    }

    fn prepare_bounded(
        read: &AttachmentRead<'_>,
        relations: &AttachmentRelations<'_>,
        limits: Option<GtsReadLimits>,
    ) -> Result<Self, RdfDiagnostic> {
        let mut resident = Resident;
        let memory = &mut Memory::new(&mut resident);
        let predicates = [
            Some(relations.binding_iri),
            relations.search.map(|search| search.iri),
            relations.statements.map(|pair| pair.occurrence_iri),
            relations.statements.map(|pair| pair.count_iri),
            relations.dictionary.map(|(iri, ..)| iri),
            relations.values.map(|(iri, _)| iri),
        ];
        for (at, predicate) in predicates.iter().enumerate() {
            let Some(iri) = predicate else { continue };
            validate_iri_with_memory(iri, memory)?;
            if predicates[..at].contains(predicate) {
                return Err(RdfDiagnostic::error(
                    "gts-attachment-relation",
                    "all declared GTS relation predicates must differ",
                ));
            }
        }
        let selected = if let Some(pair) = relations.statements {
            let matches = read
                .select_statements(
                    pair.operands,
                    pair.pattern,
                    if relations.indexed {
                        pair.payload_limit
                    } else {
                        0
                    },
                    pair.location_limit,
                )
                .map_err(read_diagnostic)?;
            if let Some(limits) = limits
                && matches.rows().len() > limits.rows
            {
                return Err(crate::gts_core::read_limit_failure(
                    GtsReadLimitError::rows(matches.rows().len(), limits),
                ));
            }
            Some((pair, matches))
        } else {
            None
        };
        let reifiers = selected
            .iter()
            .flat_map(|(_, matches)| matches.rows())
            .filter_map(statements::reifier);
        let selection = relations
            .binding
            .map(|mut query| {
                if !relations.indexed {
                    query.payload_limit = 0;
                }
                read.select_bindings(query).map_err(read_diagnostic)
            })
            .transpose()?;
        let selected_bindings = || {
            let scoped = selection.iter().flat_map(|selected| {
                selected
                    .terms
                    .iter()
                    .map(|&term| (term, selected.coverage.digest))
            });
            scoped.chain(
                read.bindings()
                    .take(if selection.is_some() { 0 } else { usize::MAX }),
            )
        };
        let mut losses = LossLedger::new();
        let projection = project_terms(
            read.rdf(),
            Some(&mut losses),
            None,
            0,
            selected_bindings()
                .filter_map(|(term, _)| term)
                .chain(reifiers),
            relations.dictionary.is_some() || relations.values.is_some(),
        )?;
        let mut evidence = AttachmentEvidence {
            bindings: 0,
            unanchored: 0,
            selection: None,
            unauthenticated_suppress: read.unauthenticated_suppress(),
            targets: Vec::new(),
            statements: None,
            dictionary: None,
            values: None,
        };
        let mut bindings = Vec::new();
        let mut seen = FastMap::default();
        for (term, digest) in selected_bindings() {
            let Some(term) = term else {
                evidence.unanchored += 1;
                continue;
            };
            let value = projection.relation_term(term, memory)?;
            let key = name(&digest, memory)?;
            memory.push(&mut bindings, [value, key])?;
            if !seen.contains_key(&digest) {
                let required = seen.len() + 1;
                reserve_map_with_memory(&mut seen, required, memory)?;
                seen.insert(digest, ());
                memory.push(
                    &mut evidence.targets,
                    AttachmentCoverage {
                        digest,
                        status: read.status(&digest),
                        coverage: None,
                        plan: None,
                        matches: 0,
                    },
                )?;
            }
        }
        drop(seen);
        evidence.selection = selection.map(|selection| selection.coverage);
        evidence.bindings = bindings.len();
        let mut registry = PropertyFunctionRegistry::new();
        for (target, relation) in [
            (
                &mut evidence.dictionary,
                relations
                    .dictionary
                    .map(|(iri, operands, term)| (iri, DefinitionQuery::Term(operands, term))),
            ),
            (
                &mut evidence.values,
                relations
                    .values
                    .map(|(iri, range)| (iri, DefinitionQuery::Values(range))),
            ),
        ] {
            let Some((iri, query)) = relation else {
                continue;
            };
            let payload = if relations.indexed {
                limits.map_or(u64::MAX, |cap| cap.total_decoded_bytes as u64)
            } else {
                0
            };
            let locations = limits.map_or(u64::MAX, |cap| cap.rows as u64);
            let mut selection = read
                .select_definitions(query, payload, locations)
                .map_err(read_diagnostic)?;
            selection.rows.retain(|row| {
                matches!(
                    projection.terms.get(row.term.index()),
                    Some(super::TermSlot::Native(_))
                )
            });
            if let Some(cap) = limits
                && selection.rows.len() > cap.rows
            {
                return Err(crate::gts_core::read_limit_failure(
                    GtsReadLimitError::rows(selection.rows.len(), cap),
                ));
            }
            let mut pairs = Vec::new();
            memory.reserve(&mut pairs, selection.rows.len())?;
            for (index, row) in selection.rows.iter().enumerate() {
                let term = projection.relation_term(row.term, memory)?;
                pairs.push([term, TermValue::integer(index as u64)]);
            }
            registry.register(
                memory.string(iri)?,
                Arc::new(Relation::build(pairs, relations.indexed, memory)?),
            );
            *target = Some(selection);
        }
        if let Some((pair, matches)) = selected {
            evidence.statements = Some(pair.register(
                matches,
                &projection,
                &mut registry,
                relations.indexed,
                memory,
            )?);
        }
        registry.register(
            memory.string(relations.binding_iri)?,
            Arc::new(Relation::build(bindings, relations.indexed, memory)?),
        );
        if let Some(search) = relations.search {
            let mut budget = SearchBudget::new(search.max_bytes, search.max_matches);
            let mut hits = Vec::new();
            let mut offsets = Vec::new();
            for target in &mut evidence.targets {
                offsets.clear();
                let result = read
                    .search_visiting(
                        &target.digest,
                        search.literal,
                        if relations.indexed {
                            search.probe_limit
                        } else {
                            0
                        },
                        |event| budget.visit(event, &mut offsets, memory),
                    )
                    .map_err(read_diagnostic)?;
                let (coverage, plan) = match result {
                    ControlFlow::Break(error) => return Err(error),
                    ControlFlow::Continue(answer) => answer,
                };
                target.coverage = Some(coverage);
                target.plan = plan;
                if coverage == SubstringCoverage::Incomplete {
                    return Err(RdfDiagnostic::error(
                        "gts-attachment-incomplete",
                        "a visible binding has no verified visible blob body",
                    ));
                }
                target.matches = offsets.len();
                for &offset in &offsets {
                    let hit = [name(&target.digest, memory)?, TermValue::integer(offset)];
                    memory.push(&mut hits, hit)?;
                }
            }
            registry.register(
                memory.string(search.iri)?,
                Arc::new(Relation::build(hits, relations.indexed, memory)?),
            );
        }
        let env = ExtensionEnv::over_relations(registry).map_err(read_diagnostic)?;
        Ok(Self {
            dataset: projection.dataset,
            env,
            evidence,
            losses,
        })
    }

    /// Visible RDF dataset for direct, prepared and governed execution.
    #[must_use]
    pub fn dataset(&self) -> &RdfDataset {
        &self.dataset
    }

    /// Use these options with this view's dataset for preparation and execution.
    #[must_use]
    pub fn options(&self) -> QueryOptions<'_, 'static> {
        QueryOptions::new().with_env(&self.env)
    }

    /// Coverage of every target, including complete negative searches.
    #[must_use]
    pub const fn evidence(&self) -> &AttachmentEvidence {
        &self.evidence
    }

    /// Losses from language-tag normalization in the RDF projection.
    #[must_use]
    pub const fn losses(&self) -> &LossLedger {
        &self.losses
    }

    /// Evaluate SPARQL over the visible dataset and declared relations.
    ///
    /// # Errors
    /// Returns the parser or evaluator diagnostic without partial results.
    pub fn query(&self, query: &str) -> Result<SparqlResult, RdfDiagnostic> {
        NativeSparqlEngine::new().query_with_options_view(
            self.dataset(),
            request(query),
            &self.options(),
        )
    }
}

impl Projection {
    fn relation_term(
        &self,
        term: WireId,
        memory: &mut Memory<'_, Resident>,
    ) -> Result<TermValue, RdfDiagnostic> {
        self.dataset.term_value_with_memory(
            native_id(&self.terms, term)?,
            memory,
            |_| term_reference_error(),
            |cause, _| RdfDiagnostic::from(cause),
        )
    }
}

fn name(digest: &[u8; 32], memory: &mut Memory<'_, Resident>) -> Result<TermValue, RdfDiagnostic> {
    let mut text = String::new();
    memory.reserve_string(&mut text, 2 * digest.len())?;
    purrdf_hash::hex::encode_into(digest, &mut text);
    Ok(TermValue::simple_literal(text))
}
