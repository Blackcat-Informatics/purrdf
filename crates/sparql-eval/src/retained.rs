// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Immutable operational publication with allocation and admission in one owner.

use purrdf_core::small::Shared;

use purrdf_core::{RdfDataset, SolutionRow, SparqlResult, TermValue};

use crate::EvalError;
use crate::QueryExplanation;

fn add(total: &mut u64, bytes: usize) -> Result<(), EvalError> {
    *total = total
        .checked_add(u64::try_from(bytes).map_err(|_| EvalError::WorkspaceBoundOverflow)?)
        .ok_or(EvalError::WorkspaceBoundOverflow)?;
    Ok(())
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct TermLayout {
    pub(crate) bytes: u64,
    pub(crate) nodes: usize,
}

pub(crate) fn term_layout(
    value: &TermValue,
    workspace: &crate::WorkspaceCapability,
) -> Result<TermLayout, EvalError> {
    let mut bytes = 0;
    let mut nodes = 0usize;
    let mut admission = None;
    let mut pending: purrdf_core::SmallVec<[&TermValue; 8]> = purrdf_core::smallvec![value];
    while let Some(value) = pending.pop() {
        nodes = nodes
            .checked_add(1)
            .ok_or(EvalError::WorkspaceBoundOverflow)?;
        match value {
            TermValue::Iri(iri) => add(&mut bytes, iri.capacity())?,
            TermValue::Blank { label, .. } => add(&mut bytes, label.capacity())?,
            TermValue::Literal {
                lexical_form,
                datatype,
                language,
                ..
            } => {
                add(&mut bytes, lexical_form.capacity())?;
                add(&mut bytes, datatype.capacity())?;
                add(&mut bytes, language.as_ref().map_or(0, String::capacity))?;
            }
            TermValue::Triple { s, p, o } => {
                add(&mut bytes, 3 * size_of::<TermValue>())?;
                let required = pending
                    .len()
                    .checked_add(3)
                    .ok_or(EvalError::WorkspaceBoundOverflow)?;
                if required > pending.capacity() {
                    let capacity = required
                        .checked_next_power_of_two()
                        .ok_or(EvalError::WorkspaceBoundOverflow)?;
                    let charge = capacity
                        .checked_mul(size_of::<&TermValue>())
                        .ok_or(EvalError::WorkspaceBoundOverflow)?;
                    let next = workspace.charge(
                        u64::try_from(charge).map_err(|_| EvalError::WorkspaceBoundOverflow)?,
                    )?;
                    pending
                        .try_reserve_exact(capacity - pending.len())
                        .map_err(|_| EvalError::AllocationFailed {
                            construct: "owned term layout walk",
                        })?;
                    admission = Some(next);
                }
                pending.extend([&**o, &**p, &**s]);
            }
        }
    }
    drop(pending);
    drop(admission);
    Ok(TermLayout { bytes, nodes })
}

pub(crate) fn result_bytes(
    result: &SparqlResult,
    workspace: &crate::WorkspaceCapability,
) -> Result<u64, EvalError> {
    let mut bytes = 0;
    match result {
        SparqlResult::Solutions {
            variables,
            rows,
            aux,
        } => {
            bytes = variable_bytes(variables, variables.capacity())?;
            add(
                &mut bytes,
                rows.capacity()
                    .checked_mul(size_of::<SolutionRow>())
                    .ok_or(EvalError::WorkspaceBoundOverflow)?,
            )?;
            for row in rows {
                bytes = bytes
                    .checked_add(row_bytes(row, workspace)?)
                    .ok_or(EvalError::WorkspaceBoundOverflow)?;
            }
            if !aux.retains_admission() {
                add(
                    &mut bytes,
                    aux.query_retained_bytes()
                        .ok_or(EvalError::WorkspaceBoundOverflow)?,
                )?;
            }
        }
        SparqlResult::Graph(graph) => {
            if !graph.retains_admission() {
                add(
                    &mut bytes,
                    graph
                        .query_retained_bytes()
                        .ok_or(EvalError::WorkspaceBoundOverflow)?,
                )?;
            }
        }
        SparqlResult::Boolean(_) => {}
    }
    Ok(bytes)
}

fn variable_bytes(variables: &[String], capacity: usize) -> Result<u64, EvalError> {
    let mut bytes = 0;
    add(
        &mut bytes,
        capacity
            .checked_mul(size_of::<String>())
            .ok_or(EvalError::WorkspaceBoundOverflow)?,
    )?;
    for variable in variables {
        add(&mut bytes, variable.capacity())?;
    }
    Ok(bytes)
}

fn row_bytes(row: &SolutionRow, workspace: &crate::WorkspaceCapability) -> Result<u64, EvalError> {
    let mut bytes = 0;
    add(
        &mut bytes,
        row.capacity()
            .checked_mul(size_of::<Option<TermValue>>())
            .ok_or(EvalError::WorkspaceBoundOverflow)?,
    )?;
    for value in row.iter().flatten() {
        bytes = bytes
            .checked_add(term_layout(value, workspace)?.bytes)
            .ok_or(EvalError::WorkspaceBoundOverflow)?;
    }
    Ok(bytes)
}

pub(crate) fn warm_result(result: &SparqlResult) -> Result<(), EvalError> {
    match result {
        SparqlResult::Solutions { aux, .. } => aux.warm_query_indexes(),
        SparqlResult::Graph(graph) => graph.warm_query_indexes(),
        SparqlResult::Boolean(_) => Ok(()),
    }
    .map_err(|_| EvalError::AllocationFailed {
        construct: "retained graph query index",
    })
}

pub(crate) trait RetainedLease: std::fmt::Debug + Send + Sync {}
impl<T: std::fmt::Debug + Send + Sync> RetainedLease for T {}

#[derive(Debug)]
struct Payload<T, L: ?Sized = dyn RetainedLease> {
    // Declaration order is deliberate: allocations die before their admission.
    value: T,
    lease: Box<L>,
    _control: crate::WorkspaceAllocation,
}

fn payload<T, L, Erased: ?Sized>(
    value: T,
    lease: L,
    workspace: &crate::WorkspaceCapability,
    erase: impl FnOnce(Box<L>) -> Box<Erased>,
) -> Result<Shared<Payload<T, Erased>>, EvalError> {
    let bytes = Shared::<Payload<T, Erased>>::allocation_layout()
        .size()
        .checked_add(size_of::<L>())
        .ok_or(EvalError::WorkspaceBoundOverflow)?;
    let control =
        workspace.charge(u64::try_from(bytes).map_err(|_| EvalError::WorkspaceBoundOverflow)?)?;
    let lease = purrdf_core::small::try_boxed(lease).map_err(|_| EvalError::AllocationFailed {
        construct: "retained lease owner",
    })?;
    Shared::try_new(Payload {
        value,
        lease: erase(lease),
        _control: control,
    })
    .map_err(|_| EvalError::AllocationFailed {
        construct: "retained payload owner",
    })
}

type AdmissionFailure = dyn std::error::Error + Send + Sync + 'static;

pub(crate) trait RetainedResultLease: RetainedLease {
    fn bounded_workspace(&self) -> Option<crate::WorkspaceCapability>;
    fn release_base(&self, bytes: u64) -> Result<(), EvalError>;
    fn take_failure(&self, inspect: &mut dyn FnMut(&AdmissionFailure));
}

impl<E: Clone + std::error::Error + Send + Sync + 'static> RetainedResultLease
    for crate::workspace::QueryWorkspace<E>
{
    fn bounded_workspace(&self) -> Option<crate::WorkspaceCapability> {
        self.is_bounded().then(|| self.capability())
    }

    fn release_base(&self, bytes: u64) -> Result<(), EvalError> {
        self.release_retained_base(bytes)
    }

    fn take_failure(&self, inspect: &mut dyn FnMut(&AdmissionFailure)) {
        if let Some(error) = self.take_failure() {
            inspect(&error);
        }
    }
}

// Interned graphs have no transferable SELECT storage or publication base.
impl RetainedResultLease for crate::WorkspaceCapability {
    fn bounded_workspace(&self) -> Option<Self> {
        None
    }

    fn release_base(&self, _: u64) -> Result<(), EvalError> {
        Err(EvalError::WorkspaceUnpriced("retained SELECT publication"))
    }

    fn take_failure(&self, _: &mut dyn FnMut(&AdmissionFailure)) {}
}

/// An operational receipt sharing the account that admits its published output.
/// Receipt cloning shares allocation; explicit copies through a borrow belong
/// to the caller, just like explicit copies of borrowed solution terms.
#[derive(Debug)]
pub struct RetainedEvidence<E> {
    storage: EvidenceStorage<E>,
}

#[derive(Debug)]
enum EvidenceStorage<E> {
    // A backend receipt already carries its own provider ownership. Keeping it
    // inline lets the first admission refusal be reported without allocating.
    Backend(E),
}

impl<E: Clone> Clone for RetainedEvidence<E> {
    fn clone(&self) -> Self {
        Self {
            storage: match &self.storage {
                EvidenceStorage::Backend(value) => EvidenceStorage::Backend(value.clone()),
            },
        }
    }
}

impl<E> RetainedEvidence<E> {
    /// Keep an already provider-owned receipt without a new engine allocation.
    pub(crate) const fn backend(evidence: E) -> Self {
        Self {
            storage: EvidenceStorage::Backend(evidence),
        }
    }
}

impl<E> std::ops::Deref for RetainedEvidence<E> {
    type Target = E;

    fn deref(&self) -> &E {
        match &self.storage {
            EvidenceStorage::Backend(value) => value,
        }
    }
}

/// Complete or certified partial query output whose allocation remains admitted
/// until its last shared owner dies. Cloning shares payload, never deep-copies it.
#[derive(Debug, Clone)]
pub struct RetainedSparqlResult {
    payload: Shared<Payload<SparqlResult, dyn RetainedResultLease>>,
}

impl purrdf_hash::error::StructuredError for RetainedSparqlResult {
    purrdf_hash::error_visit! {
        @record self { payload } => "sparql-retained-result" {
            "result" => Record(&self.payload.value),
        }
    }
}

impl RetainedSparqlResult {
    pub(crate) fn new(
        result: SparqlResult,
        lease: impl RetainedResultLease + 'static,
        workspace: &crate::WorkspaceCapability,
    ) -> Result<Self, EvalError> {
        Ok(Self {
            payload: payload(
                result,
                lease,
                workspace,
                |lease| -> Box<dyn RetainedResultLease> { lease },
            )?,
        })
    }

    /// Query form in the shared results vocabulary.
    #[must_use]
    pub fn query_form(&self) -> &'static str {
        self.payload.value.query_form()
    }

    /// Borrow the immutable projected names and rows. Explicit caller copies are
    /// caller-owned; the engine's shared output stays under this owner's lease.
    #[must_use]
    pub fn solutions(&self) -> Option<(&[String], &[SolutionRow])> {
        self.payload.value.solutions()
    }

    /// Borrow a CONSTRUCT/DESCRIBE graph without exposing its lease-free Arc.
    #[must_use]
    pub fn graph(&self) -> Option<&RdfDataset> {
        match &self.payload.value {
            SparqlResult::Graph(graph) => Some(graph),
            SparqlResult::Solutions { .. } | SparqlResult::Boolean(_) => None,
        }
    }

    /// Borrow the auxiliary dataset produced by list-building expressions.
    #[must_use]
    pub fn auxiliary_graph(&self) -> Option<&RdfDataset> {
        match &self.payload.value {
            SparqlResult::Solutions { aux, .. } => Some(aux),
            SparqlResult::Graph(_) | SparqlResult::Boolean(_) => None,
        }
    }

    /// The ASK answer, when this is an ASK result.
    #[must_use]
    pub fn boolean(&self) -> Option<bool> {
        match self.payload.value {
            SparqlResult::Boolean(answer) => Some(answer),
            SparqlResult::Solutions { .. } | SparqlResult::Graph(_) => None,
        }
    }

    /// Extract a solution carrier that retains the same admitted allocation.
    ///
    /// # Errors
    /// Returns the original owner for another query form.
    pub fn into_solutions(self) -> Result<RetainedSolutions, Self> {
        if self.solutions().is_some() {
            Ok(RetainedSolutions { result: self })
        } else {
            Err(self)
        }
    }
}

/// An immutable frozen graph whose shared original account survives every
/// shallow clone and extraction. Borrowed datasets expose no raw Arc escape.
#[derive(Debug, Clone)]
pub struct RetainedGraph {
    result: RetainedSparqlResult,
}

impl RetainedGraph {
    pub(crate) fn from_result(result: RetainedSparqlResult) -> Self {
        assert!(
            result.graph().is_some(),
            "graph carrier requires a graph result"
        );
        Self { result }
    }

    /// Borrow the immutable dataset while its original admission remains live.
    #[must_use]
    pub fn as_dataset(&self) -> &RdfDataset {
        self.result
            .graph()
            .expect("graph extraction preserves its query form")
    }

    /// Share the frozen dataset with its original physical admission owner.
    /// This shallow clone allocates no graph or shared control.
    #[must_use]
    pub fn dataset_handle(&self) -> purrdf_core::DatasetHandle {
        match &self.result.payload.value {
            SparqlResult::Graph(graph) => graph.clone(),
            SparqlResult::Solutions { .. } | SparqlResult::Boolean(_) => {
                unreachable!("retained graph preserves its query form")
            }
        }
    }

    /// Move the same original owner into the common result vocabulary.
    #[must_use]
    pub fn into_result(self) -> RetainedSparqlResult {
        self.result
    }
}

impl std::ops::Deref for RetainedGraph {
    type Target = RdfDataset;
    fn deref(&self) -> &Self::Target {
        self.as_dataset()
    }
}

/// Ownership-carrying extraction of a SELECT output.
#[derive(Debug, Clone)]
pub struct RetainedSolutions {
    result: RetainedSparqlResult,
}

/// Certified governed rows with the same retained ownership law as completion.
#[derive(Debug, Clone)]
pub struct RetainedPartialSparqlResult {
    result: RetainedSparqlResult,
    positional_prefix: bool,
}

impl purrdf_hash::error::StructuredError for RetainedPartialSparqlResult {
    purrdf_hash::error_visit! {
        @record self { result, positional_prefix } => "sparql-retained-partial-result" {
            "result" => Record(&self.result),
            "positional_prefix" => Boolean(self.positional_prefix),
        }
    }
}

impl RetainedPartialSparqlResult {
    pub(crate) const fn new(result: RetainedSparqlResult, positional_prefix: bool) -> Self {
        Self {
            result,
            positional_prefix,
        }
    }

    /// Borrow the admitted incomplete output, preserving its certificate.
    #[must_use]
    pub const fn result(&self) -> &RetainedSparqlResult {
        &self.result
    }

    /// Extract the owner without releasing the allocation's admission.
    #[must_use]
    pub fn into_result(self) -> RetainedSparqlResult {
        self.result
    }

    /// Whether the certified rows are the true answer's first rows, in order.
    #[must_use]
    pub const fn is_positional_prefix(&self) -> bool {
        self.positional_prefix
    }
}

impl RetainedSolutions {
    /// The immutable projection and solution bag.
    #[must_use]
    pub fn as_parts(&self) -> (&[String], &[SolutionRow]) {
        self.result
            .solutions()
            .expect("SELECT extraction preserves its query form")
    }

    /// Prepare to move variables and rows out of a uniquely owned SELECT result.
    /// A bounded result admits a temporary row-layout table before its first
    /// move. Ordinary borrowing and unbounded draining need no such table.
    ///
    /// # Errors
    /// Returns the unchanged result and a refusal if the payload is shared or
    /// preparation fails. A backend cause is available through
    /// [`Self::take_workspace_failure`].
    pub fn try_into_drain(
        mut self,
    ) -> Result<RetainedSolutionsDrain, (Self, RetainedDrainStartError)> {
        let Some(payload) = self.result.payload.get_mut() else {
            return Err((self, RetainedDrainStartError::Shared));
        };
        match DrainLayouts::prepare(payload) {
            Ok(layouts) => Ok(RetainedSolutionsDrain {
                layouts,
                solutions: self,
                next: 0,
            }),
            Err(error) => Err((self, RetainedDrainStartError::Preparation(error))),
        }
    }

    /// Supply the original backend cause of a stopped workspace, if any, to a
    /// visitor. The cause is taken once and the workspace stays stopped.
    pub fn take_workspace_failure(
        &self,
        mut inspect: impl FnMut(&(dyn std::error::Error + Send + Sync + 'static)),
    ) {
        self.result.payload.lease.take_failure(&mut inspect);
    }
}

/// Why a retained SELECT result could not be opened for draining.
#[derive(Debug)]
#[non_exhaustive]
pub enum RetainedDrainStartError {
    /// Another owner still shares the result, so moving its terms would require copying.
    Shared,
    /// The drain could not admit or compute its transfer layout.
    Preparation(EvalError),
}

impl purrdf_hash::error::StructuredError for RetainedDrainStartError {
    purrdf_hash::error_visit! {
        Shared => "sparql-retained-drain-shared" {},
        Preparation(error) => "sparql-retained-drain-preparation" {
            "cause" => Cause(error)
        }
    }
}

impl std::fmt::Display for RetainedDrainStartError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Shared => f.write_str("retained SELECT result is shared"),
            Self::Preparation(error) => write!(f, "cannot prepare retained SELECT drain: {error}"),
        }
    }
}

impl std::error::Error for RetainedDrainStartError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Shared => None,
            Self::Preparation(error) => Some(error),
        }
    }
}

#[derive(Debug)]
struct DrainLayouts {
    variables: u64,
    rows: Vec<u64>,
    _allocation: Option<crate::WorkspaceAllocation>,
}

impl DrainLayouts {
    fn prepare(
        payload: &Payload<SparqlResult, dyn RetainedResultLease>,
    ) -> Result<Option<Self>, EvalError> {
        let Some(workspace) = payload.lease.bounded_workspace() else {
            return Ok(None);
        };
        let SparqlResult::Solutions {
            variables, rows, ..
        } = &payload.value
        else {
            unreachable!("retained SELECT extraction preserves its query form");
        };
        let variables = variable_bytes(variables, variables.capacity())?;
        if workspace.has_failed() {
            return Err(EvalError::WorkspaceStopped);
        }
        if rows.is_empty() {
            return Ok(Some(Self {
                variables,
                rows: Vec::new(),
                _allocation: None,
            }));
        }
        let layout = std::alloc::Layout::array::<u64>(rows.len())
            .map_err(|_| EvalError::WorkspaceBoundOverflow)?;
        let allocation = workspace
            .charge(u64::try_from(layout.size()).map_err(|_| EvalError::WorkspaceBoundOverflow)?)?;
        let mut layouts = crate::workspace::vector(rows.len(), "retained SELECT row layouts")?;
        for row in rows {
            layouts.push(row_bytes(row, &workspace)?);
        }
        if workspace.has_failed() {
            return Err(EvalError::WorkspaceStopped);
        }
        Ok(Some(Self {
            variables,
            rows: layouts,
            _allocation: Some(allocation),
        }))
    }
}

/// Exclusive, ordered access to a retained SELECT result's owned rows.
/// Dropping the drain drops all variables and rows not transferred.
#[derive(Debug)]
pub struct RetainedSolutionsDrain {
    layouts: Option<DrainLayouts>,
    solutions: RetainedSolutions,
    next: usize,
}

impl RetainedSolutionsDrain {
    /// Borrow the auxiliary graph for terms constructed by the query.
    #[must_use]
    pub fn auxiliary_graph(&self) -> &RdfDataset {
        self.solutions
            .result
            .auxiliary_graph()
            .expect("exclusive SELECT drain retains its auxiliary graph")
    }

    fn payload(
        solutions: &mut RetainedSolutions,
    ) -> &mut Payload<SparqlResult, dyn RetainedResultLease> {
        // Only successful exclusive extraction constructs a drain, and it
        // never exposes or clones the retained result.
        solutions
            .result
            .payload
            .get_mut()
            .expect("exclusive SELECT drain")
    }

    /// Move the projected names to the caller, or return an empty list if
    /// already taken. Transferring the names does not allocate.
    ///
    /// # Errors
    /// Returns a workspace refusal before changing the result.
    pub fn take_variables(&mut self) -> Result<Vec<String>, EvalError> {
        let bytes = self.layouts.as_ref().map_or(0, |layout| layout.variables);
        let payload = Self::payload(&mut self.solutions);
        let SparqlResult::Solutions { variables, .. } = &mut payload.value else {
            unreachable!("retained SELECT extraction preserves its query form");
        };
        payload.lease.release_base(bytes)?;
        let variables = std::mem::take(variables);
        if let Some(layout) = &mut self.layouts {
            layout.variables = 0;
        }
        Ok(variables)
    }

    /// Move the next row in result order, without allocation or cloning.
    ///
    /// # Errors
    /// Returns a workspace refusal before changing the row or advancing the drain.
    pub fn next_row(&mut self) -> Result<Option<SolutionRow>, EvalError> {
        let next = self.next;
        let payload = Self::payload(&mut self.solutions);
        let SparqlResult::Solutions { rows, .. } = &mut payload.value else {
            unreachable!("retained SELECT extraction preserves its query form");
        };
        let Some(row) = rows.get_mut(next) else {
            return Ok(None);
        };
        let bytes = self.layouts.as_ref().map_or(0, |layout| layout.rows[next]);
        payload.lease.release_base(bytes)?;
        let row = std::mem::take(row);
        self.next += 1;
        Ok(Some(row))
    }

    /// Supply the original backend cause of a stopped workspace, if any, to a
    /// visitor. The cause is taken once and the workspace stays stopped.
    pub fn take_workspace_failure(
        &self,
        inspect: impl FnMut(&(dyn std::error::Error + Send + Sync + 'static)),
    ) {
        self.solutions.take_workspace_failure(inspect);
    }
}

/// A measured explanation and its independently owned retained admission.
#[derive(Debug, Clone)]
pub struct RetainedQueryExplanation {
    payload: Shared<Payload<QueryExplanation>>,
}

impl RetainedQueryExplanation {
    pub(crate) fn new(
        explanation: QueryExplanation,
        lease: impl RetainedLease + 'static,
        workspace: &crate::WorkspaceCapability,
    ) -> Result<Self, EvalError> {
        Ok(Self {
            payload: payload(
                explanation,
                lease,
                workspace,
                |lease| -> Box<dyn RetainedLease> { lease },
            )?,
        })
    }
}

impl std::ops::Deref for RetainedQueryExplanation {
    type Target = QueryExplanation;

    fn deref(&self) -> &Self::Target {
        &self.payload.value
    }
}

#[derive(Debug)]
struct DiagnosticPayload {
    // The physical payload dies before its original grant.
    value: purrdf_core::RdfDiagnostic,
    _allocation: crate::WorkspaceAllocation,
}

/// An immutable query diagnostic retaining its original allocation account.
/// Cloning shares payload; borrowing preserves code, location and presentation.
#[derive(Debug, Clone)]
pub struct RetainedDiagnostic {
    payload: Shared<DiagnosticPayload>,
}

/// Original native cause with its box and shared-control layout admitted before
/// either publication or optional presentation. The payload dies before its grant.
pub(crate) struct PreparedDiagnosticCause<E> {
    value: Box<E>,
    frame: crate::workspace::LexicalFrame,
}

impl<E: purrdf_hash::error::NativeError + 'static> PreparedDiagnosticCause<E> {
    pub(crate) fn new(
        value: E,
        mut frame: crate::workspace::LexicalFrame,
    ) -> Result<Self, EvalError> {
        let live = frame.admitted_bytes();
        let value = purrdf_lex::allocation::Memory::resume(&mut frame, live)
            .boxed(value)
            .map_err(|error| frame.storage_error(error, "query diagnostic cause"))?;
        let total = frame
            .admitted_bytes()
            .checked_add(
                purrdf_core::diagnostic::DiagnosticCause::allocation_layout::<
                    crate::WorkspaceAllocation,
                >()
                .size(),
            )
            .ok_or(EvalError::WorkspaceBoundOverflow)?;
        frame.resize_live(total)?;
        Ok(Self { value, frame })
    }

    pub(crate) fn publish(self) -> Result<purrdf_core::diagnostic::DiagnosticCause, EvalError> {
        let Self { value, frame } = self;
        let allocation = frame
            .into_allocation()
            .expect("native cause control has an original grant");
        let cause: Box<dyn purrdf_hash::error::NativeError> = value;
        purrdf_core::diagnostic::DiagnosticCause::try_from_admitted(cause, allocation).map_err(
            |_| EvalError::AllocationFailed {
                construct: "query diagnostic cause owner",
            },
        )
    }
}

impl RetainedDiagnostic {
    /// Retain an independently admitted native cause and its diagnostic under
    /// the original workspace. The cause owns all grants for its nested buffers.
    ///
    /// # Errors
    /// Returns the original admission, allocation or presentation failure.
    pub fn from_admitted_cause(
        code: &'static str,
        cause: impl purrdf_hash::error::NativeError + 'static,
        workspace: &crate::WorkspaceCapability,
    ) -> Result<Self, EvalError> {
        Self::from_native(
            cause,
            |_| code,
            crate::workspace::LexicalFrame::new(workspace),
        )
    }
    /// Retain the original evaluator failure independently of the rendered
    /// diagnostic. Explicit resident copies keep that original cause grant.
    pub(crate) fn from_evaluation(
        error: EvalError,
        workspace: &crate::WorkspaceCapability,
    ) -> Result<Self, EvalError> {
        Self::from_native(
            error,
            |cause| crate::engine::eval_diagnostic_code(cause, "native-sparql-query-eval"),
            crate::workspace::LexicalFrame::new(workspace),
        )
    }

    /// Keep a native cause and every buffer already admitted by its original
    /// producer frame. The same home also publishes ordinary query failures.
    pub(crate) fn from_native<E: purrdf_hash::error::NativeError + 'static>(
        cause: E,
        code: impl FnOnce(&E) -> &str,
        cause_frame: crate::workspace::LexicalFrame,
    ) -> Result<Self, EvalError> {
        let prepared = PreparedDiagnosticCause::new(cause, cause_frame)?;
        let mut report_frame = crate::workspace::LexicalFrame::new(prepared.frame.workspace());
        let rendered = purrdf_core::RdfDiagnostic::try_error_with_memory(
            code(&prepared.value),
            &prepared.value,
            &mut purrdf_lex::allocation::Memory::new(&mut report_frame),
        );
        let diagnostic = match rendered {
            Err(purrdf_lex::allocation::StorageError::FormattingFailed)
                if !prepared.frame.workspace().is_bounded() =>
            {
                // The failed renderer has dropped its temporary strings. Refund
                // their frame before publishing an explicit presentation refusal;
                // the prepared original cause and its grant remain untouched.
                report_frame = crate::workspace::LexicalFrame::new(prepared.frame.workspace());
                let refusal = EvalError::UnstableNativeDiagnostic;
                purrdf_core::RdfDiagnostic::try_error_with_memory(
                    crate::engine::eval_diagnostic_code(&refusal, "native-sparql-query-eval"),
                    &refusal,
                    &mut purrdf_lex::allocation::Memory::new(&mut report_frame),
                )
            }
            // Bounded rendering and actual sink/admission failures retain their
            // original operational refusal; none becomes a resident report.
            result => result,
        }
        .map_err(|error| report_frame.storage_error(error, "query diagnostic text"))?;
        let cause = prepared.publish()?;
        let admitted = report_frame.admitted_bytes();
        let diagnostic = diagnostic
            .with_native_cause(
                cause,
                &mut purrdf_lex::allocation::Memory::resume(&mut report_frame, admitted),
            )
            .map_err(|error| report_frame.storage_error(error, "query diagnostic attachment"))?;
        let mut diagnostic = Some(diagnostic);
        report_frame.finish_diagnostic(&mut diagnostic)
    }

    /// Transfer a diagnostic whose complete heap layout is already covered by
    /// allocation. The grant must also cover the concrete Shared control layout
    /// before invoking this allocation-first publication.
    pub(crate) fn from_admitted(
        value: purrdf_core::RdfDiagnostic,
        allocation: crate::WorkspaceAllocation,
    ) -> Result<Self, EvalError> {
        let original = DiagnosticPayload {
            value,
            _allocation: allocation,
        };
        let payload =
            Shared::try_new_with(|| original).map_err(|_| EvalError::AllocationFailed {
                construct: "retained diagnostic owner",
            })?;
        Ok(Self { payload })
    }

    /// Render borrowed native error fields through one original admission.
    /// The diagnostic text and code are allocated only after their concrete
    /// layouts are admitted; the control header is added before publication.
    pub fn render(
        code: &str,
        message: &(impl std::fmt::Display + ?Sized),
        workspace: &crate::WorkspaceCapability,
    ) -> Result<Self, EvalError> {
        let mut frame = crate::workspace::LexicalFrame::new(workspace);
        let value = {
            let mut memory = purrdf_lex::allocation::Memory::new(&mut frame);
            purrdf_core::RdfDiagnostic::try_error_with_memory(code, message, &mut memory)
        }
        .map_err(|error| frame.storage_error(error, "retained diagnostic text"))?;
        let total = frame
            .admitted_bytes()
            .checked_add(Self::control_bytes())
            .ok_or(EvalError::WorkspaceBoundOverflow)?;
        frame.resize_live(total)?;
        let allocation = frame
            .into_allocation()
            .expect("nonzero diagnostic control layout has its original grant");
        Self::from_admitted(value, allocation)
    }

    /// The resident public boundary keeps an already caller-owned diagnostic.
    /// Operational bounded paths must supply its original admitted producer owner.
    pub(crate) fn resident(value: purrdf_core::RdfDiagnostic) -> Result<Self, EvalError> {
        let allocation = crate::WorkspaceCapability::default().charge(0)?;
        Self::from_admitted(value, allocation)
    }

    pub(crate) fn control_bytes() -> usize {
        Shared::<DiagnosticPayload>::allocation_layout().size()
    }

    /// Borrow the immutable diagnostic; explicit caller copies use caller storage.
    #[must_use]
    pub fn diagnostic(&self) -> &purrdf_core::RdfDiagnostic {
        &self.payload.value
    }
}

impl std::ops::Deref for RetainedDiagnostic {
    type Target = purrdf_core::RdfDiagnostic;
    fn deref(&self) -> &Self::Target {
        self.diagnostic()
    }
}

impl std::fmt::Display for RetainedDiagnostic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self.diagnostic(), f)
    }
}

impl std::error::Error for RetainedDiagnostic {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(self.diagnostic())
    }
}

impl purrdf_hash::error::StructuredError for RetainedDiagnostic {
    purrdf_hash::error_visit! {
        @record self { payload } => "sparql-retained-diagnostic" {
            "cause" => Cause(self.diagnostic()),
        }
    }
}

impl PartialEq for RetainedDiagnostic {
    fn eq(&self, other: &Self) -> bool {
        self.diagnostic() == other.diagnostic()
    }
}
impl Eq for RetainedDiagnostic {}

#[cfg(test)]
mod query_cause_tests {
    use super::RetainedDiagnostic;
    use crate::EvalError;
    use crate::workspace::owned_row_regressions::account;
    use purrdf_hash::error::ErrorValue;
    use purrdf_testkit::error_capture::Capture;
    use std::sync::atomic::Ordering;

    #[derive(Debug)]
    struct RefusingFormatter;

    impl core::fmt::Display for RefusingFormatter {
        fn fmt(&self, _: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
            Err(core::fmt::Error)
        }
    }

    impl std::error::Error for RefusingFormatter {}

    impl purrdf_hash::error::StructuredError for RefusingFormatter {
        fn visit<'error>(&'error self, visitor: &mut dyn purrdf_hash::error::ErrorVisitor<'error>) {
            visitor.variant("bounded-formatter-refusal-control");
        }
    }

    #[test]
    fn refusing_formatter_keeps_original_grant_and_bounded_refusal() {
        let (workspace, ledger, base) = account(65_536);
        let capability = workspace.capability();
        let error = crate::RetainedNativeFailure::error(
            crate::NativeDiagnosticKind::Function,
            RefusingFormatter,
            &capability,
        );
        let report = crate::EvaluationFailure::Evaluation(error).into_diagnostic();
        assert_eq!(
            report.code,
            EvalError::UnstableNativeDiagnostic
                .diagnostic_code()
                .unwrap()
        );
        assert!(ledger.live.load(Ordering::Relaxed) > base);
        let copy = report.clone();
        drop(report);
        drop(capability);
        drop(workspace);
        assert!(ledger.live.load(Ordering::Relaxed) > 0);
        assert_eq!(
            Capture::read(&copy)
                .child("attachments")
                .child("native_cause")
                .child("cause")
                .child("cause")
                .code,
            "bounded-formatter-refusal-control"
        );
        drop(copy);
        assert_eq!(ledger.live.load(Ordering::Relaxed), 0);

        let (workspace, ledger, base) = account(65_536);
        let capability = workspace.capability();
        let window = purrdf_alloc_probe::CurrentThreadWindow::open();
        let error = crate::RetainedNativeFailure::error(
            crate::NativeDiagnosticKind::Function,
            RefusingFormatter,
            &capability,
        );
        assert!(matches!(
            RetainedDiagnostic::from_evaluation(error, &capability),
            Err(EvalError::UnstableNativeDiagnostic)
        ));
        assert_eq!(window.close().retained_bytes, 0);
        assert_eq!(ledger.live.load(Ordering::Relaxed), base);
        drop(capability);
        drop(workspace);
        assert_eq!(ledger.live.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn query_cause_survives_resident_copy_after_report_and_query_are_dropped() {
        let (workspace, ledger, base) = account(65_536);
        let capability = workspace.capability();
        let window = purrdf_alloc_probe::CurrentThreadWindow::open();
        let report = RetainedDiagnostic::from_evaluation(
            EvalError::AllocationFailed {
                construct: "original native allocation",
            },
            &capability,
        )
        .unwrap();
        let measured = window.close();
        let complete = ledger.live.load(Ordering::Relaxed);
        assert_eq!(
            measured.retained_bytes,
            i64::try_from(complete - base).unwrap()
        );
        assert!(complete > base);
        let copy = report.diagnostic().clone();
        let clone = copy.clone();
        assert_eq!(copy, *report.diagnostic());
        drop(report);
        let cause_only = ledger.live.load(Ordering::Relaxed);
        assert!(cause_only > base && cause_only < complete);
        drop(workspace);
        drop(capability);
        drop(copy);
        assert_eq!(ledger.live.load(Ordering::Relaxed), cause_only);
        let cause = Capture::read(&clone)
            .child("attachments")
            .child("native_cause");
        assert_eq!(cause.code, "sparql-eval-allocation-failed");
        assert!(matches!(
            cause.field("construct"),
            ErrorValue::Text("original native allocation")
        ));
        drop(clone);
        assert_eq!(ledger.live.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn query_cause_refuses_before_allocating_without_headroom() {
        let (initial, _, base) = account(65_536);
        drop(initial);
        let (workspace, ledger, _) = account(base);
        let capability = workspace.capability();
        let window = purrdf_alloc_probe::CurrentThreadWindow::open();
        let error = RetainedDiagnostic::from_evaluation(
            EvalError::AllocationFailed {
                construct: "original native allocation",
            },
            &capability,
        )
        .unwrap_err();
        assert_eq!(window.close().allocations, 0);
        assert!(matches!(error, EvalError::WorkspaceStopped));
        assert_eq!(ledger.live.load(Ordering::Relaxed), base);
        assert_eq!(workspace.take_failure().unwrap().identity, 7);
        drop(capability);
        drop(workspace);
        assert_eq!(ledger.live.load(Ordering::Relaxed), 0);
    }
}
