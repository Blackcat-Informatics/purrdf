// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Transactional publication of typed CONSTRUCT graphs into an existing builder.

use purrdf_core::{RdfDatasetBuilder, ResourceDimension, ValidatedRdfDatasetBuilder};

use super::{
    Arc, DatasetView, FallibleDatasetView, FallibleSparqlError, GovernedEvidence, GovernorState,
    NativeSparqlEngine, PreparedQuery, Query, QueryOptions, RdfDiagnostic, TermValue,
    ViewOperationStatus, apply_query_options, empty_result_for,
};

/// Work performed when a complete typed graph is appended to its destination.
/// These counters describe the operation, never the graph's content identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphBuildStats {
    /// Distinct statements staged, including reifier and annotation rows.
    pub statements: usize,
    /// Terms in the temporary validated builder.
    pub staged_terms: usize,
    /// Term payload bytes in the temporary builder.
    pub staged_payload_bytes: usize,
    /// New term payload bytes copied into the destination.
    pub copied_payload_bytes: usize,
    /// Frozen intermediate datasets created before the destination append.
    pub intermediate_freezes: usize,
    /// Successful shared-operation resource evidence, when a governor was supplied.
    pub governors: Option<crate::GovernorEvidence>,
}

/// Why a transactional graph build published no statements.
#[derive(Debug)]
#[expect(
    clippy::large_enum_variant,
    reason = "Typed budget refusal stays inline so reporting does not allocate after admission fails"
)]
pub enum GraphBuildError {
    /// Admission, substitution, evaluation or RDF validation failed.
    Query(RdfDiagnostic),
    /// A native control allocation failed before diagnostic publication.
    Evaluation(crate::EvalError),
    /// A shared operation governor stopped before complete publication.
    BudgetExhausted {
        /// The ceiling or stop signal that ended evaluation.
        tripped: crate::TrippedGovernor,
        /// The operation's accumulated resource evidence.
        evidence: crate::GovernorEvidence,
    },
}

/// A complete typed graph receipt paired with a fallible carrier's operation evidence.
pub type FallibleGraphBuildResult<E, V> =
    Result<(GraphBuildStats, GovernedEvidence<V>), FallibleSparqlError<E, GovernedEvidence<V>>>;

impl std::fmt::Display for GraphBuildError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Query(diagnostic) => std::fmt::Display::fmt(diagnostic, f),
            Self::Evaluation(error) => std::fmt::Display::fmt(error, f),
            Self::BudgetExhausted { tripped, .. } => {
                write!(f, "graph publication stopped: {tripped:?}")
            }
        }
    }
}

impl std::error::Error for GraphBuildError {}

impl thin_rust_error::StructuredError for GraphBuildError {
    thin_rust_error::error_visit! {
        Query(diagnostic) => "sparql-graph-build-query" { "cause" => Cause(diagnostic) },
        Evaluation(error) => "sparql-graph-build-evaluation" { "cause" => Cause(error) },
        BudgetExhausted { tripped, evidence } => "sparql-graph-build-budget-exhausted" {
            "tripped" => Record(tripped), "evidence" => Record(evidence),
        },
    }
}

thin_rust_error::variant_from!(GraphBuildError {
    Query(RdfDiagnostic),
});

impl NativeSparqlEngine {
    /// Evaluate a prepared CONSTRUCT and append its complete typed graph directly.
    ///
    /// Uses the ordinary CONSTRUCT template, blank freshness and projection-loss
    /// machinery. The destination receives no rows until evaluation and structural
    /// validation succeed. No intermediate dataset is frozen or serialized. Blank
    /// scopes carried by bindings are preserved. Minted blanks use a deterministic
    /// namespace disjoint from destination blanks, including previous appends;
    /// a caller's `bnode_mint_prefix` remains the prefix of that namespace.
    ///
    /// # Errors
    /// Refuses non-CONSTRUCT forms, registry mismatches and evaluation failures.
    /// On every error the destination remains untouched.
    #[expect(
        clippy::result_large_err,
        reason = "Typed budget refusal stays inline so reporting does not allocate after admission fails"
    )]
    pub fn construct_prepared_into_view<
        'd,
        D: DatasetView<ReadError = std::convert::Infallible> + Sync,
    >(
        &'d self,
        dataset: &'d D,
        prepared: &PreparedQuery,
        substitutions: &[(String, TermValue)],
        options: &QueryOptions<'d, 'd>,
        destination: &mut RdfDatasetBuilder,
    ) -> Result<GraphBuildStats, GraphBuildError> {
        let staged = self.stage_construct(
            dataset,
            prepared,
            substitutions,
            options,
            destination,
            None,
            super::Sequencing::Free,
        )?;
        publish(staged, destination, None)
    }

    /// Build a complete typed CONSTRUCT under an existing operation governor.
    ///
    /// Charges the same WHERE work and distinct output statement count as ordinary
    /// governed CONSTRUCT. Truncation and cancellation publish nothing, so callers
    /// can keep accumulating a graph transaction without exposing partial answers.
    ///
    /// # Errors
    /// Returns the typed governor trip or ordinary query failure. The destination
    /// is untouched on either path.
    #[allow(
        clippy::too_many_arguments,
        reason = "mirrors the prepared operation entry with an explicit publication destination"
    )]
    #[expect(
        clippy::result_large_err,
        reason = "Typed budget refusal stays inline so reporting does not allocate after admission fails"
    )]
    pub fn construct_prepared_in_operation_into_view<
        'd,
        D: DatasetView<ReadError = std::convert::Infallible> + Sync,
    >(
        &'d self,
        dataset: &'d D,
        prepared: &PreparedQuery,
        substitutions: &[(String, TermValue)],
        options: &QueryOptions<'d, 'd>,
        state: &Arc<GovernorState>,
        destination: &mut RdfDatasetBuilder,
    ) -> Result<GraphBuildStats, GraphBuildError> {
        let staged = self.stage_construct(
            dataset,
            prepared,
            substitutions,
            options,
            destination,
            Some(state),
            super::Sequencing::Free,
        )?;
        publish(staged, destination, Some(state.evidence()))
    }

    /// Build from an operationally fallible view, checking readiness before append.
    ///
    /// Operational failure takes precedence over a query error or governor trip.
    /// Evaluation is sequential for deterministic lazy-view request order. The
    /// destination is modified only after the final ready checkpoint.
    ///
    /// # Errors
    /// Returns the existing typed fallible-query error with shared-governor and
    /// dataset evidence; no error publishes any part of the graph.
    #[allow(
        clippy::too_many_arguments,
        clippy::result_large_err,
        reason = "retains the existing fallible operation contract and adds its destination"
    )]
    pub fn construct_prepared_fallible_in_operation_into_view<'d, D>(
        &'d self,
        dataset: &'d D,
        prepared: &PreparedQuery,
        substitutions: &[(String, TermValue)],
        options: &QueryOptions<'d, 'd>,
        state: &Arc<GovernorState>,
        destination: &mut RdfDatasetBuilder,
    ) -> FallibleGraphBuildResult<D::Error, D::Evidence>
    where
        D: FallibleDatasetView + Sync,
    {
        if let ViewOperationStatus::Failed { error, evidence } = dataset.operation_status() {
            return Err(FallibleSparqlError::Operational {
                error,
                evidence: GovernedEvidence::new(evidence, state.evidence()),
            });
        }
        let reporting = super::reserve_fallible_reporting(dataset).map_err(|error| {
            error.map_evidence(|evidence| GovernedEvidence::new(evidence, state.evidence()))
        })?;
        let workspace =
            super::reserve_fallible_execution(dataset, reporting.execution()).map_err(|error| {
                error.map_evidence(|evidence| GovernedEvidence::new(evidence, state.evidence()))
            })?;
        let publication = crate::user_fn::RefusalPublication::default();
        let options = publication
            .options(dataset, *options)
            .map_err(|diagnostic| {
                super::fallible_admission_failure(
                    dataset,
                    super::bounded_workspace::AdmissionError::Query(diagnostic),
                )
                .map_evidence(|evidence| GovernedEvidence::new(evidence, state.evidence()))
            })?;
        let mut capture = crate::QueryCoordinates::NotStarted;
        let evaluation = self.stage_construct_admitted(
            dataset,
            prepared,
            substitutions,
            &options,
            destination,
            Some(state),
            super::Sequencing::for_view::<D>(),
            &workspace,
            &mut capture,
        );
        if let Some(error) = workspace.take_failure() {
            return Err(super::fallible_admission_failure(
                dataset,
                super::bounded_workspace::AdmissionError::Operational(error),
            )
            .map_evidence(|view| {
                GovernedEvidence::new(view, state.evidence()).with_coordinates(capture.clone())
            }));
        }
        let result = match dataset.operation_status() {
            ViewOperationStatus::Failed { error, evidence } => {
                Err(FallibleSparqlError::Operational {
                    error,
                    evidence: GovernedEvidence::new(evidence, state.evidence())
                        .with_coordinates(capture.clone()),
                })
            }
            ViewOperationStatus::Ready { evidence } => {
                let evidence = GovernedEvidence::new(evidence, state.evidence())
                    .with_coordinates(capture.clone());
                let evaluation = evaluation
                    .and_then(|staged| publish(staged, destination, Some(state.evidence())));
                match evaluation {
                    Ok(stats) => Ok((stats, evidence)),
                    Err(error @ (GraphBuildError::Query(_) | GraphBuildError::Evaluation(_))) => {
                        let failure = match error {
                            GraphBuildError::Query(diagnostic) => diagnostic.into(),
                            GraphBuildError::Evaluation(error) => error.into(),
                            GraphBuildError::BudgetExhausted { .. } => {
                                unreachable!("matched a query failure")
                            }
                        };
                        super::finish_fallible_read::<D, ()>(
                            dataset,
                            Err(failure),
                            Some(&workspace),
                        )
                        .map_err(|error| {
                            error.map_evidence(|view| {
                                GovernedEvidence::new(view, state.evidence())
                                    .with_coordinates(capture.clone())
                            })
                        })
                        .map(|_| unreachable!("a native failure cannot publish a graph"))
                    }
                    Err(GraphBuildError::BudgetExhausted { tripped, .. }) => {
                        let (empty, _) = super::finish_fallible_read(
                            dataset,
                            empty_result_for(&prepared.query, &workspace.capability())
                                .map_err(super::EvaluationFailure::from),
                            Some(&workspace),
                        )
                        .map_err(|error| {
                            error.map_evidence(|view| {
                                GovernedEvidence::new(view, state.evidence())
                                    .with_coordinates(capture.clone())
                            })
                        })?;
                        let (result, _) =
                            super::retain_query_result(dataset, empty, Some(&workspace)).map_err(
                                |error| {
                                    error.map_evidence(|view| {
                                        GovernedEvidence::new(view, state.evidence())
                                            .with_coordinates(capture.clone())
                                    })
                                },
                            )?;
                        Err(FallibleSparqlError::BudgetExhausted {
                            tripped,
                            partial: crate::PartialAnswers::Certain(
                                crate::RetainedPartialSparqlResult::new(result, true),
                            ),
                            evidence,
                        })
                    }
                }
            }
        };
        publication.finish(result, |error| {
            matches!(error, FallibleSparqlError::Query { .. })
        })
    }

    #[allow(
        clippy::too_many_arguments,
        reason = "the shared staging body borrows its publication destination to choose fresh minted blank identities after admission"
    )]
    #[expect(
        clippy::result_large_err,
        reason = "Typed budget refusal stays inline so reporting does not allocate after admission fails"
    )]
    fn stage_construct<'d, D: DatasetView + Sync>(
        &'d self,
        dataset: &'d D,
        prepared: &PreparedQuery,
        substitutions: &[(String, TermValue)],
        options: &QueryOptions<'d, 'd>,
        destination: &RdfDatasetBuilder,
        state: Option<&Arc<GovernorState>>,
        sequencing: super::Sequencing,
    ) -> Result<StagedGraph, GraphBuildError> {
        let workspace = super::bounded_workspace::reserve(
            dataset,
            &prepared.query,
            !substitutions.is_empty(),
            options,
        )?;
        let publication = crate::user_fn::RefusalPublication::default();
        let options = publication.options(dataset, *options)?;
        let mut capture = crate::QueryCoordinates::NotStarted;
        let evaluation = self.stage_construct_admitted(
            dataset,
            prepared,
            substitutions,
            &options,
            destination,
            state,
            sequencing,
            &workspace,
            &mut capture,
        );
        publication.finish(evaluation, |error| {
            matches!(
                error,
                GraphBuildError::Query(_)
                    | GraphBuildError::Evaluation(crate::EvalError::FunctionAdmission(_))
            )
        })
    }

    /// Stage the complete graph under the caller's admitted guard. This body
    /// reads destination identities but leaves append and its final checkpoint
    /// to the ingress, so a failed run cannot modify the destination.
    #[allow(
        clippy::too_many_arguments,
        reason = "the one staging body keeps its destination, governor and sequencing under the admitted guard"
    )]
    #[expect(
        clippy::result_large_err,
        reason = "Typed budget refusal stays inline so reporting does not allocate after admission fails"
    )]
    fn stage_construct_admitted<'d, D: DatasetView + Sync>(
        &'d self,
        dataset: &'d D,
        prepared: &PreparedQuery,
        substitutions: &[(String, TermValue)],
        options: &QueryOptions<'d, 'd>,
        destination: &RdfDatasetBuilder,
        state: Option<&Arc<GovernorState>>,
        sequencing: super::Sequencing,
        workspace: &crate::workspace::QueryWorkspace<D::ReadError>,
        capture: &mut crate::QueryCoordinates,
    ) -> Result<StagedGraph, GraphBuildError> {
        let capability = workspace.capability();
        let prefix = crate::template::destination_mint_prefix_admitted(
            options.bnode_mint_prefix,
            |prefix| {
                destination.blank_identities().any(|(label, scope)| {
                    scope == purrdf_core::BlankScope::DEFAULT && label.starts_with(prefix)
                })
            },
            &capability,
        )
        .map_err(GraphBuildError::Evaluation)?;
        let options = QueryOptions {
            bnode_mint_prefix: prefix.as_deref().or(options.bnode_mint_prefix),
            ..*options
        };
        self.admit_construct(dataset, prepared, substitutions, &options, state, workspace)?;
        let substituted = if substitutions.is_empty() {
            None
        } else {
            Some(
                super::runtime_substitution(
                    &prepared.query,
                    crate::substitute::Prebindings::Owned(substitutions),
                    &capability,
                )
                .map_err(graph_evaluation_failure)?,
            )
        };
        let query = substituted
            .as_ref()
            .map_or(&prepared.query, |value| &value.query);
        let ctx = self
            .eval_ctx(dataset, workspace, &options)
            .map_err(GraphBuildError::Evaluation)?;
        let mut ctx = apply_query_options(ctx, &options).map_err(graph_evaluation_failure)?;
        if let Some(state) = state {
            ctx = ctx.with_governors(Arc::clone(state));
        }
        ctx.options.force_sequential |= sequencing == super::Sequencing::Sequential;
        *capture = crate::QueryCoordinates::started(
            &ctx.now,
            ctx.rng_state,
            options.now.is_some(),
            options.entropy_seed.is_some(),
        )
        .map_err(GraphBuildError::Evaluation)?;
        *capture = super::coordinates::capture_query(
            &ctx,
            prepared,
            crate::substitute::Prebindings::Owned(substitutions),
            &options,
            super::coordinates::Consumer::Retained,
        )
        .map_err(GraphBuildError::Evaluation)?;
        let evaluated = (|| {
            crate::eval::prepare_query_context(query, &mut ctx)?;
            let Query::Construct {
                template, pattern, ..
            } = query
            else {
                unreachable!("substitution preserves the admitted query form")
            };
            crate::construct::eval_construct_staged(template, pattern, &mut ctx)
        })();
        finish_staging(evaluated.map_err(GraphBuildError::Evaluation)?, state)
    }
    #[expect(
        clippy::result_large_err,
        reason = "Typed budget refusal stays inline so reporting does not allocate after admission fails"
    )]
    fn admit_construct<D: DatasetView + Sync>(
        &self,
        dataset: &D,
        prepared: &PreparedQuery,
        substitutions: &[(String, TermValue)],
        options: &QueryOptions<'_, '_>,
        state: Option<&Arc<GovernorState>>,
        workspace: &crate::workspace::QueryWorkspace<D::ReadError>,
    ) -> Result<(), GraphBuildError> {
        let capability = workspace.capability();
        let parameters = super::RequestParameters::of_admitted(
            crate::substitute::Prebindings::Owned(substitutions),
            options.declared_prebound,
            &capability,
        )
        .map_err(GraphBuildError::Evaluation)?;
        parameters
            .check_admitted(prepared, options, &capability)
            .map_err(graph_evaluation_failure)?;
        if !matches!(prepared.query, Query::Construct { .. }) {
            return Err(graph_evaluation_failure(
                super::EvaluationFailure::native_diagnostic(
                    "native-sparql-construct",
                    &"typed graph building requires a CONSTRUCT query",
                    &capability,
                ),
            ));
        }
        if let Some(state) = state {
            let _ = state.poll_stop();
            if let Some(tripped) = state.tripped() {
                return Err(GraphBuildError::BudgetExhausted {
                    tripped,
                    evidence: state.evidence(),
                });
            }
            let dimension = ResourceDimension::IntermediateCells;
            if state.is_engaged_in(dimension) {
                let context =
                    super::PlanSurveyContext::new(options, !substitutions.is_empty(), false);
                let forecast = self
                    .survey_plan_admitted(
                        dataset,
                        &prepared.query,
                        context,
                        crate::bgp::Estimates::for_state(Some(state)),
                        super::PlanSurveyMode::Admission,
                        workspace,
                    )
                    .map_err(GraphBuildError::Evaluation)?
                    .peak_cells();
                let judged = self
                    .judged_cells(
                        dataset,
                        &prepared.query,
                        context,
                        state,
                        forecast,
                        workspace,
                    )
                    .map_err(GraphBuildError::Evaluation)?;
                if let Some(tripped) = super::record_plan_refusal(state, judged) {
                    return Err(GraphBuildError::BudgetExhausted {
                        tripped,
                        evidence: state.evidence(),
                    });
                }
            }
        }
        Ok(())
    }
}

fn graph_evaluation_failure(error: super::EvaluationFailure) -> GraphBuildError {
    match error {
        super::EvaluationFailure::Diagnostic(error) => GraphBuildError::Query(error),
        super::EvaluationFailure::RetainedDiagnostic(error) => {
            GraphBuildError::Evaluation(crate::EvalError::RetainedDiagnostic(error))
        }
        super::EvaluationFailure::Evaluation(error) => GraphBuildError::Evaluation(error),
    }
}

struct StagedGraph {
    builder: ValidatedRdfDatasetBuilder,
    frame: crate::workspace::LexicalFrame,
}

#[expect(
    clippy::result_large_err,
    reason = "Typed budget refusal stays inline so reporting does not allocate after admission fails"
)]
fn finish_staging<I: purrdf_core::ViewTermId>(
    result: crate::construct::StagedConstruct<I>,
    state: Option<&Arc<GovernorState>>,
) -> Result<StagedGraph, GraphBuildError> {
    let crate::construct::StagedConstruct {
        builder: staged,
        frame,
        certificate,
        ..
    } = result;
    if let Some(state) = state
        && let Some(tripped) = state.tripped()
    {
        return Err(GraphBuildError::BudgetExhausted {
            tripped,
            evidence: state.evidence(),
        });
    }
    if let Some(certificate) = certificate {
        let state = state.expect("a truncation requires a governor");
        return Err(GraphBuildError::BudgetExhausted {
            tripped: certificate.tripped(),
            evidence: state.evidence(),
        });
    }
    if let Some(state) = state.filter(|state| state.is_engaged_in(ResourceDimension::AnswerRows)) {
        for _ in 0..staged.statement_count() {
            if let Err(tripped) = state.charge_final_output(ResourceDimension::AnswerRows, 1) {
                return Err(GraphBuildError::BudgetExhausted {
                    tripped,
                    evidence: state.evidence(),
                });
            }
        }
    }
    if let Some(state) = state {
        let _ = state.poll_stop();
        if let Some(tripped) = state.tripped() {
            return Err(GraphBuildError::BudgetExhausted {
                tripped,
                evidence: state.evidence(),
            });
        }
    }
    Ok(StagedGraph {
        builder: staged,
        frame,
    })
}

#[expect(
    clippy::result_large_err,
    reason = "Typed budget refusal stays inline so reporting does not allocate after admission fails"
)]
fn publish(
    staged: StagedGraph,
    destination: &mut RdfDatasetBuilder,
    governors: Option<crate::GovernorEvidence>,
) -> Result<GraphBuildStats, GraphBuildError> {
    let StagedGraph {
        builder: staged,
        frame: original,
    } = staged;
    let statements = staged.statement_count();
    let staged_terms = staged.term_count();
    let staged_payload_bytes = staged.payload_bytes();
    let copied_payload_bytes = if original.workspace().is_bounded() {
        let mut publication = crate::workspace::LexicalFrame::new(original.workspace());
        let copied = (|| {
            let mut memory = purrdf_lex::allocation::Memory::new(&mut publication);
            // Publication adopts the complete resident destination for this
            // transient workspace, as the former copied destination did. Its
            // existing buffers must be admitted before in-place growth/refund.
            memory.add_bytes(destination.native_buffer_bytes()?)?;
            destination.append_validated_with_memory(&staged, &mut memory)
        })();
        copied.map_err(|error| {
            GraphBuildError::Evaluation(
                publication.storage_error(error, "transactional graph append"),
            )
        })?
    } else {
        destination.append_validated(staged).map_err(|error| {
            GraphBuildError::Evaluation(
                original
                    .workspace()
                    .storage_error(error, "transactional graph append"),
            )
        })?
    };
    Ok(GraphBuildStats {
        statements,
        staged_terms,
        staged_payload_bytes,
        copied_payload_bytes,
        intermediate_freezes: 0,
        governors,
    })
}
