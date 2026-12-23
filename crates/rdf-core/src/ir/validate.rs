// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Pre-freeze structural validation for the immutable `RdfDataset` (C1).
//!
//! `validate` is invoked by [`RdfDatasetBuilder::freeze`] BEFORE any dataset is
//! materialized; on any failure it returns a precise [`RdfDiagnostic`] and freeze
//! HARD-fails (no degraded fallback, per the no-optionality doctrine). It enforces,
//! per the normative C0 contract (`docs/design/819-rdf-ir-dataflow.md`):
//!
//! - **Positional constraints (C0 / RDF 1.2):** a predicate MUST be an IRI; a graph
//!   name MUST be an IRI or a blank node (never a literal or a triple term); a
//!   subject MUST NOT be a literal. Triple terms may appear only in object position
//!   (and recursively as the components of another triple term).
//! - **Literal admissibility:** the first literal the interner refused (see
//!   [`RdfLiteral::validate_components`](crate::RdfLiteral::validate_components))
//!   — a datatype that disagrees with the language and base direction, or a
//!   language tag the BCP 47 grammar does not accept. The refusal keeps its
//!   originating diagnostic code, so a malformed tag reports `langtag-*`.
//! - **ID-reference validity:** every `TermId` referenced by any quad / reifier /
//!   annotation / named graph declaration is `< term_count()`, and a declared named
//!   graph obeys the graph-name rule above.
//! - **Triple-term acyclicity (C0.3):** the `Triple{s,p,o}` nesting graph is acyclic;
//!   a triple term MUST NOT (transitively) contain itself. Validation spends admitted
//!   heap storage rather than machine stack as term nesting grows.
//!
//! [`RdfDatasetBuilder::freeze`]: super::builder::RdfDatasetBuilder::freeze

use core::borrow::Borrow;

use super::builder::NativeBuildError;
use crate::RdfDiagnostic;
use purrdf_lex::allocation::{Admission, Memory, Resident};
use purrdf_lex::walk::WorkList;

use super::builder::RdfDatasetBuilder;
use super::term::{InternedTerm, TermId};

/// The RDF kind inspected by native and streamed positional validation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// An IRI resource.
    Iri,
    /// A scoped blank resource.
    Blank,
    /// A literal value.
    Literal,
    /// An RDF 1.2 triple term.
    Triple,
}

/// Validate a streamed statement's kinds through freeze's positional rules.
/// Referenced identifiers and nested terms must already have been resolved.
///
/// # Errors
/// Returns the same positional diagnostic codes as native dataset admission.
pub fn validate_statement_positions_with_memory<S: Admission + ?Sized>(
    subject: Kind,
    predicate: Kind,
    graph: Option<Kind>,
    memory: &mut Memory<'_, S>,
) -> Result<(), NativeBuildError> {
    memory.admission_mut().checkpoint(1)?;
    require_subject_kind_with_memory(subject, || "statement subject", ASSERTED_SUBJECT, memory)?;
    require_predicate_kind_with_memory(predicate, || "statement predicate", memory)?;
    if let Some(graph) = graph {
        require_graph_kind_with_memory(graph, || "statement graph", memory)?;
    }
    Ok(())
}

/// Validate streamed triple components through freeze's positional rules.
/// Referenced identifiers and object dependencies must already be resolved.
///
/// # Errors
/// Returns the same subject/predicate diagnostic codes as native triple admission.
pub fn validate_triple_positions_with_memory<S: Admission + ?Sized>(
    subject: Kind,
    predicate: Kind,
    memory: &mut Memory<'_, S>,
) -> Result<(), NativeBuildError> {
    memory.admission_mut().checkpoint(1)?;
    require_subject_kind_with_memory(
        subject,
        || "triple term subject",
        TRIPLE_COMPONENT_SUBJECT,
        memory,
    )?;
    require_predicate_kind_with_memory(predicate, || "triple term predicate", memory)
}

fn interned_kind(term: &InternedTerm) -> Kind {
    match term {
        InternedTerm::Iri(_) => Kind::Iri,
        InternedTerm::Blank { .. } => Kind::Blank,
        InternedTerm::Literal(_) => Kind::Literal,
        InternedTerm::Triple { .. } => Kind::Triple,
    }
}

/// The borrowed-value door onto the same positional and literal rules freeze
/// enforces. No temporary dataset or duplicate term table is constructed.
pub(crate) fn validate_record(record: &super::mutable::RecordValues) -> Result<(), RdfDiagnostic> {
    validate_record_native(record).map_err(RdfDiagnostic::from)
}

/// [`validate_record`] that keeps a storage refusal distinct from an invalid
/// record, for callers that return the native build error.
pub(crate) fn validate_record_native(
    record: &super::mutable::RecordValues,
) -> Result<(), NativeBuildError> {
    use super::term::TermValue;
    let value = |term: &TermValue| {
        validate_value_with_memory(term, &mut Memory::new(&mut Resident), &mut |_, _| Ok(()))
    };
    let q = &record.quad;
    let s = value(&q.s)?;
    let p = value(&q.p)?;
    let o = value(&q.o)?;
    let g = q.g.as_ref().map(value).transpose()?;
    require_subject_kind(s, || "record subject".to_owned(), ASSERTED_SUBJECT)?;
    require_predicate_kind(p, || "record predicate".to_owned())?;
    if let Some(g) = g {
        require_graph_kind(g, || "record graph".to_owned())?;
    }
    if record.kind == super::mutable::RecordKind::Reifier {
        if !matches!(&q.p, TermValue::Iri(iri) if iri == purrdf_iri::vocab::rdf::REIFIES) {
            return Err(diag(
                "rdf-ir-reifier-predicate",
                "a reifier record must use rdf:reifies",
            )
            .into());
        }
        require_reifier_target_with_memory(
            o,
            || "a reifier record",
            &mut Memory::new(&mut Resident),
        )?;
    }
    Ok(())
}

/// One borrowed-value fold for record and comparison admission.
pub(crate) fn validate_value_with_memory<'a, S: Admission + ?Sized>(
    term: &'a super::term::TermValue,
    memory: &mut Memory<'_, S>,
    visit: &mut impl FnMut(
        &'a super::term::TermValue,
        &mut Memory<'_, S>,
    ) -> Result<(), NativeBuildError>,
) -> Result<Kind, NativeBuildError> {
    use super::term::TermValue;
    crate::ir::try_fold_nested_with_memory(
        term,
        visit,
        |visit, term, memory| {
            memory.admission_mut().checkpoint(1)?;
            let kind = match term {
                TermValue::Iri(iri) => {
                    validate_iri_with_memory(iri, memory)?;
                    Kind::Iri
                }
                TermValue::Blank { .. } => Kind::Blank,
                TermValue::Literal {
                    lexical_form,
                    datatype,
                    language,
                    direction,
                } => {
                    validate_literal_with_memory(
                        lexical_form,
                        datatype,
                        language.as_deref(),
                        *direction,
                        memory,
                    )?;
                    Kind::Literal
                }
                TermValue::Triple { s, p, o } => {
                    return Ok(crate::Nested::Triple(&**s, &**p, &**o));
                }
            };
            visit(term, memory)?;
            Ok(crate::Nested::Leaf(kind))
        },
        |_, _, subject, predicate, _, memory| {
            require_subject_kind_with_memory(
                subject,
                || "triple term subject",
                TRIPLE_COMPONENT_SUBJECT,
                memory,
            )?;
            require_predicate_kind_with_memory(predicate, || "triple term predicate", memory)?;
            Ok(Kind::Triple)
        },
        |_, _, _| {},
        |cause, _| NativeBuildError::Storage(cause),
        memory,
    )
}

/// Validate an IRI through the native absolute-identity home and original account.
/// A returned diagnostic retains its buffers in `memory` until destruction.
/// # Errors
/// Returns original lexical, storage and caller-cancellation failures.
pub fn validate_iri_with_memory<S: Admission + ?Sized>(
    iri: &str,
    memory: &mut Memory<'_, S>,
) -> Result<(), NativeBuildError> {
    if let Err(cause) = super::absolute::check_absolute_with_memory(iri, memory) {
        let cause = match cause {
            purrdf_iri::IriReadError::Storage(cause) => return Err(cause.into()),
            purrdf_iri::IriReadError::Lexical(cause) => cause,
        };
        let bytes = cause.owned_text_bytes();
        let result = RdfDiagnostic::try_error_with_memory(cause.diagnostic_code(), &cause, memory);
        drop(cause);
        let cleanup = memory.release_bytes(bytes);
        let diagnostic = result?;
        cleanup?;
        return Err(diagnostic.into());
    }
    Ok(())
}

/// The shared borrowed literal boundary, with original physical ownership for
/// every diagnostic and composite-datatype parser/scanner allocation.
/// A returned diagnostic retains its buffers in `memory` until destruction.
/// # Errors
/// Returns original component, composite, storage and cancellation failures.
pub fn validate_literal_with_memory<S: Admission + ?Sized>(
    lexical_form: &str,
    datatype: &str,
    language: Option<&str>,
    direction: Option<crate::RdfTextDirection>,
    memory: &mut Memory<'_, S>,
) -> Result<(), NativeBuildError> {
    validate_iri_with_memory(datatype, memory)?;
    if let Err(cause) =
        crate::RdfLiteral::diagnose_components_with_memory(datatype, language, direction, memory)
    {
        let cause = match cause {
            purrdf_lex::control::ControlledError::Control(cause) => return Err(cause.into()),
            purrdf_lex::control::ControlledError::Native(cause) => cause,
        };
        return Err(cause.into_diagnostic_with_memory(memory)?.into());
    }
    match crate::cdt_blank::bind_cdt_blank_labels_with_memory(
        lexical_form,
        datatype,
        crate::cdt_blank::BlankBinding::Decoded(crate::blank_label::LabelAlphabet::BlankNodeLabel),
        memory,
    ) {
        Ok(std::borrow::Cow::Borrowed(_)) => Ok(()),
        Ok(std::borrow::Cow::Owned(text)) => {
            memory.release_string(text)?;
            Ok(())
        }
        Err(crate::cdt_blank::CdtBlankError::Storage(cause)) => Err(cause.into()),
        Err(cause) => Err(cause.into_diagnostic_with_memory(memory)?.into()),
    }
}

/// Validate a borrowed literal under its original storage and progress account.
/// Native component and composite-datatype rules are shared with builder validation.
/// The caller keeps the admission alive through any returned diagnostic.
/// # Errors
/// Returns the original native refusal or the caller's unchanged progress error.
pub fn validate_literal_with_control<
    S: Admission + ?Sized,
    C: purrdf_lex::control::Progress + ?Sized,
>(
    lexical_form: &str,
    datatype: &str,
    language: Option<&str>,
    direction: Option<crate::RdfTextDirection>,
    memory: &mut Memory<'_, S>,
    progress: &mut C,
) -> Result<(), purrdf_lex::control::ControlledError<NativeBuildError, C::Error>> {
    use purrdf_lex::control::{ControlledError, with_memory_control};
    let baseline = memory.admitted_bytes();
    let result = with_memory_control(memory, progress, |memory| {
        validate_literal_with_memory(lexical_form, datatype, language, direction, memory)
    });
    let retained = match &result {
        Err(ControlledError::Native(NativeBuildError::Diagnostic(error))) => error.retained_bytes(),
        _ => Some(0),
    };
    let Some(released) = retained
        .and_then(|bytes| baseline.checked_add(bytes))
        .and_then(|live| memory.admitted_bytes().checked_sub(live))
    else {
        // A retained native payload must fit its original live grant. Never
        // publish a diagnostic after this ownership invariant is violated.
        drop(result);
        if let Some(bytes) = memory.admitted_bytes().checked_sub(baseline) {
            let _ = memory.release_bytes(bytes);
        }
        return Err(ControlledError::Native(
            purrdf_lex::allocation::StorageError::SizeOverflow.into(),
        ));
    };
    let cleanup = memory.release_bytes(released);
    if result.is_ok() {
        cleanup.map_err(|cause| ControlledError::Native(cause.into()))?;
    }
    result
}

/// Validate the builder's accumulated structure. Returns `Ok(())` when the dataset
/// is structurally sound, or a precise [`RdfDiagnostic`] on the first violation.
pub(crate) fn validate(builder: &RdfDatasetBuilder) -> Result<(), RdfDiagnostic> {
    resident_validation(validate_with_memory(
        builder,
        &mut Memory::new(&mut Resident),
    ))
}

/// Memoized cycle-detection state for the term-reference graph.
#[derive(Clone, Copy, PartialEq, Eq)]
enum VisitState {
    Unvisited,
    /// On the current DFS stack — re-encountering it is a back edge (cycle).
    OnStack,
    /// Fully explored and proven acyclic — never re-walked.
    Done,
}

/// A subject position MUST be an IRI or a blank node; `triple_reason` says why a
/// triple term is refused where this subject stands.
///
/// Two positions carry the rule, one body checks both:
///
/// * an ASSERTED subject-like position — a quad subject, a reifier resource, an
///   annotation reifier ([`ASSERTED_SUBJECT`]). An asserted statement cannot have a
///   quoted triple as its subject (only an IRI/blank can be asserted about). This is
///   also the downstream contract: the owned-model conversions assume an asserted
///   subject is IRI/blank, so admitting a triple term here would let it reach an
///   `unreachable!` panic;
/// * the subject position WITHIN a quoted triple term ([`TRIPLE_COMPONENT_SUBJECT`]).
///   RDF 1.2's term model admits a triple term in exactly one nested position, the
///   OBJECT of another triple term; the legacy RDF-star spelling
///   `<< <<s p o>> p2 o2 >>` is not RDF 1.2 and is refused here. This is the term
///   model a PurRDF *reader* accepts, so the freeze gate and the codecs agree:
///   `purrdf-rdf`'s N-Triples/N-Quads statement validator rejects a nested
///   triple-term subject, so admitting one here would let the writers emit a
///   document the readers refuse.
fn require_subject_kind(
    kind: Kind,
    ctx: impl FnOnce() -> String,
    triple_reason: &str,
) -> Result<(), RdfDiagnostic> {
    resident_validation(require_subject_kind_with_memory(
        kind,
        ctx,
        triple_reason,
        &mut Memory::new(&mut Resident),
    ))
}

/// Why a triple term cannot be an asserted subject (see [`require_subject`]).
const ASSERTED_SUBJECT: &str = "an asserted statement cannot have a quoted triple as its subject";

/// Why a triple term cannot be a triple term's subject (see [`require_subject`]).
const TRIPLE_COMPONENT_SUBJECT: &str =
    "RDF 1.2 nests a triple term only in the OBJECT of another triple term";

/// A predicate MUST be an IRI.
fn require_predicate_kind(kind: Kind, ctx: impl FnOnce() -> String) -> Result<(), RdfDiagnostic> {
    resident_validation(require_predicate_kind_with_memory(
        kind,
        ctx,
        &mut Memory::new(&mut Resident),
    ))
}

/// A graph name MUST be an IRI or a blank node (never a literal or triple term).
fn require_graph_kind(kind: Kind, ctx: impl FnOnce() -> String) -> Result<(), RdfDiagnostic> {
    resident_validation(require_graph_kind_with_memory(
        kind,
        ctx,
        &mut Memory::new(&mut Resident),
    ))
}

fn kind_name(kind: Kind) -> &'static str {
    match kind {
        Kind::Iri => "an IRI",
        Kind::Blank => "a blank node",
        Kind::Literal => "a literal",
        Kind::Triple => "a triple term",
    }
}

/// Construct a structural-validation error diagnostic.
fn diag(code: &str, message: impl Into<String>) -> RdfDiagnostic {
    RdfDiagnostic::error(code, message)
}

fn resident_validation<T>(result: Result<T, NativeBuildError>) -> Result<T, RdfDiagnostic> {
    result.map_err(RdfDiagnostic::from)
}

const QUAD_SUBJECT_POSITION: usize = 0;
const QUAD_PREDICATE_POSITION: usize = 1;
const QUAD_OBJECT_POSITION: usize = 2;
const QUAD_GRAPH_POSITION: usize = 3;

struct QuadContext<const POSITION: usize>(usize);
impl<const POSITION: usize> core::fmt::Display for QuadContext<POSITION> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        let position = const { ["subject", "predicate", "object", "graph"][POSITION] };
        write!(f, "quad #{} {}", self.0, position)
    }
}

pub(crate) fn validate_with_memory<S: Admission + ?Sized>(
    builder: &RdfDatasetBuilder,
    memory: &mut Memory<'_, S>,
) -> Result<(), NativeBuildError> {
    memory.admission_mut().checkpoint(0)?;
    validate_rows_with_memory(
        builder,
        builder.quad_rows().iter(),
        builder.reifier_rows().iter().copied(),
        builder.annotation_rows().iter().copied(),
        memory,
    )
}

/// Validate carrier rows through the original positional and lexical rules.
/// Compact carriers project one row at a time; no quad table is built.
pub(super) fn validate_rows_with_memory<
    S: Admission + ?Sized,
    Q: Borrow<super::dataset::QuadRow>,
>(
    builder: &RdfDatasetBuilder,
    quads: impl IntoIterator<Item = Q>,
    reifiers: impl IntoIterator<Item = super::dataset::ReifierRow>,
    annotations: impl IntoIterator<Item = super::dataset::AnnotationRow>,
    memory: &mut Memory<'_, S>,
) -> Result<(), NativeBuildError> {
    let terms = builder.terms();
    let term_count = terms.len();

    // 0. The IR-boundary absoluteness invariant. Checked FIRST, and before any
    //    structural rule, because a relative IRI is a defect in the term's IDENTITY:
    //    every positional check below would report a downstream symptom of it.
    require_absolute_iris_with_memory(builder, memory)?;
    if let Some(cause) = builder.invalid_literal() {
        return Err(cause.into_diagnostic_with_memory(memory)?.into());
    }

    // 1. Every interned triple term references in-range ids, has an IRI predicate
    //    and a non-literal subject, and the whole nesting forest is acyclic.
    validate_triple_terms_with_memory(builder, term_count, memory)?;

    // 2. Every declared named graph names an in-range IRI or blank node, exactly as
    //    a quad's graph slot must: `RdfDataset::named_graphs` reports it as a graph.
    for (i, &graph) in builder.declared_graph_rows().iter().enumerate() {
        memory.admission_mut().checkpoint(1)?;
        let context = format_args!("named graph declaration #{i}");
        let term = check_id_in_range_with_memory(graph, terms, || context, memory)?;
        require_graph_name_with_memory(term, || context, memory)?;
    }

    // 3. Quad positional + id-reference validity.
    for (i, q) in quads.into_iter().enumerate() {
        memory.admission_mut().checkpoint(1)?;
        let q = q.borrow();
        let subject = check_id_in_range_with_memory(
            q.s,
            terms,
            || QuadContext::<QUAD_SUBJECT_POSITION>(i),
            memory,
        )?;
        let predicate = check_id_in_range_with_memory(
            q.p,
            terms,
            || QuadContext::<QUAD_PREDICATE_POSITION>(i),
            memory,
        )?;
        check_id_in_range_with_memory(
            q.o,
            terms,
            || QuadContext::<QUAD_OBJECT_POSITION>(i),
            memory,
        )?;
        let graph = if let Some(g) = q.g {
            Some(check_id_in_range_with_memory(
                g,
                terms,
                || QuadContext::<QUAD_GRAPH_POSITION>(i),
                memory,
            )?)
        } else {
            None
        };

        require_subject_with_memory(
            subject,
            || QuadContext::<QUAD_SUBJECT_POSITION>(i),
            ASSERTED_SUBJECT,
            memory,
        )?;
        require_iri_predicate_with_memory(
            predicate,
            || QuadContext::<QUAD_PREDICATE_POSITION>(i),
            memory,
        )?;
        if let Some(graph) = graph {
            require_graph_name_with_memory(
                graph,
                || QuadContext::<QUAD_GRAPH_POSITION>(i),
                memory,
            )?;
        }
    }

    // 4. Reifier id-reference validity; the reified target MUST be a triple term.
    for (i, (reifier, triple, graph)) in reifiers.into_iter().enumerate() {
        memory.admission_mut().checkpoint(1)?;
        let resource_context = format_args!("reifier #{i} resource");
        let target_context = format_args!("reifier #{i} target");
        let reifier = check_id_in_range_with_memory(reifier, terms, || resource_context, memory)?;
        let triple = check_id_in_range_with_memory(triple, terms, || target_context, memory)?;
        require_subject_with_memory(reifier, || resource_context, ASSERTED_SUBJECT, memory)?;
        if let Some(g) = graph {
            let graph_context = format_args!("reifier #{i} graph");
            let term = check_id_in_range_with_memory(g, terms, || graph_context, memory)?;
            require_graph_name_with_memory(term, || graph_context, memory)?;
        }
        let context = format_args!("reifier #{i}");
        require_reifier_target_with_memory(interned_kind(triple), || context, memory)?;
    }

    // 5. Annotation id-reference validity + predicate-is-IRI.
    for (i, (reifier, p, o, graph)) in annotations.into_iter().enumerate() {
        memory.admission_mut().checkpoint(1)?;
        let reifier_context = format_args!("annotation #{i} reifier");
        let predicate_context = format_args!("annotation #{i} predicate");
        let object_context = format_args!("annotation #{i} object");
        let reifier = check_id_in_range_with_memory(reifier, terms, || reifier_context, memory)?;
        let predicate = check_id_in_range_with_memory(p, terms, || predicate_context, memory)?;
        check_id_in_range_with_memory(o, terms, || object_context, memory)?;
        require_iri_predicate_with_memory(predicate, || predicate_context, memory)?;
        require_subject_with_memory(reifier, || reifier_context, ASSERTED_SUBJECT, memory)?;
        if let Some(g) = graph {
            let graph_context = format_args!("annotation #{i} graph");
            let term = check_id_in_range_with_memory(g, terms, || graph_context, memory)?;
            require_graph_name_with_memory(term, || graph_context, memory)?;
        }
    }

    Ok(())
}

/// Enforce the IR-boundary absoluteness invariant: no interned IRI term may be a
/// relative IRI reference. The builder records the verdict once per distinct IRI
/// at the store-once interner's miss path; freeze reads it without another walk.
/// The diagnostic code comes verbatim from IriError. Its Display already owns
/// remedy_hint, so adding the same hint as diagnostic detail would print it twice.
fn require_absolute_iris_with_memory<S: Admission + ?Sized>(
    builder: &RdfDatasetBuilder,
    memory: &mut Memory<'_, S>,
) -> Result<(), NativeBuildError> {
    let Some((iri, err)) = builder.relative_iri() else {
        return Ok(());
    };
    Err(diag_with_memory(
        err.diagnostic_code(),
        format_args!("IRI term {iri:?} cannot be interned into the RDF IR: {err}"),
        memory,
    ))
}

/// Validate every interned triple term: in-range components, IRI predicate,
/// IRI-or-blank subject, and global acyclicity (C0.3).
fn validate_triple_terms_with_memory<S: Admission + ?Sized>(
    builder: &RdfDatasetBuilder,
    term_count: usize,
    memory: &mut Memory<'_, S>,
) -> Result<(), NativeBuildError> {
    let terms = builder.terms();
    // First pass: per-triple positional + id-range checks. A triple term's subject is
    // an IRI or a blank node and its predicate is an IRI, exactly like an asserted
    // statement; only the OBJECT may nest another triple term.
    for raw in 0..term_count {
        memory.admission_mut().checkpoint(1)?;
        let id = TermId::from_index(raw as u32).expect("stored term index is representable");
        if let InternedTerm::Triple { s, p, o } = *builder.term(id) {
            let subject_context = format_args!("triple term #{raw} subject");
            let predicate_context = format_args!("triple term #{raw} predicate");
            let object_context = format_args!("triple term #{raw} object");
            let subject = check_id_in_range_with_memory(s, terms, || subject_context, memory)?;
            let predicate = check_id_in_range_with_memory(p, terms, || predicate_context, memory)?;
            check_id_in_range_with_memory(o, terms, || object_context, memory)?;
            require_subject_with_memory(
                subject,
                || subject_context,
                TRIPLE_COMPONENT_SUBJECT,
                memory,
            )?;
            require_iri_predicate_with_memory(predicate, || predicate_context, memory)?;
        }
    }

    // The positional pass proves that only an object's edge can reach another
    // triple term. Follow those chains iteratively, coloring the active path and
    // memoizing completed terms so shared suffixes are checked only once.
    let mut state = memory.collect(core::iter::repeat_n(VisitState::Unvisited, term_count))?;
    let result = (|| {
        for raw in 0..term_count {
            memory.admission_mut().checkpoint(1)?;
            let id = TermId::from_index(raw as u32).expect("stored term index is representable");
            if matches!(builder.term(id), InternedTerm::Triple { .. }) {
                check_acyclic_with_memory(builder, id, &mut state, memory)?;
            }
        }
        Ok(())
    })();
    let cleanup = memory.release_vec(state).map_err(NativeBuildError::Storage);
    result.and(cleanup)
}

/// Follow the validated object chain without consuming machine stack.
fn check_acyclic_with_memory<S: Admission + ?Sized>(
    builder: &RdfDatasetBuilder,
    mut id: TermId,
    state: &mut [VisitState],
    memory: &mut Memory<'_, S>,
) -> Result<(), NativeBuildError> {
    let mut path: WorkList<TermId, 16> = WorkList::new();
    let result = (|| {
        loop {
            memory.admission_mut().checkpoint(1)?;
            match state[id.index()] {
                VisitState::Done => break,
                VisitState::OnStack => {
                    return Err(diag_with_memory(
                        "rdf-ir-triple-cycle",
                        "triple term participates in a reference cycle (a triple cannot contain itself)",
                        memory,
                    ));
                }
                VisitState::Unvisited => {}
            }
            let InternedTerm::Triple { o, .. } = *builder.term(id) else {
                state[id.index()] = VisitState::Done;
                break;
            };
            path.try_push_admitted(id, memory)?;
            state[id.index()] = VisitState::OnStack;
            id = o;
        }
        while let Some(id) = path.pop() {
            state[id.index()] = VisitState::Done;
        }
        Ok(())
    })();
    let cleanup = path
        .release_admitted(memory)
        .map_err(NativeBuildError::Storage);
    result.and(cleanup)
}

/// Borrow an in-range term or reject its orphan reference with a precise diagnostic.
fn check_id_in_range_with_memory<'a, S: Admission + ?Sized, C: core::fmt::Display>(
    id: TermId,
    terms: &'a [InternedTerm],
    ctx: impl FnOnce() -> C,
    memory: &mut Memory<'_, S>,
) -> Result<&'a InternedTerm, NativeBuildError> {
    let Some(term) = terms.get(id.index()) else {
        let term_count = terms.len();
        return Err(diag_with_memory(
            "rdf-ir-term-out-of-range",
            format_args!(
                "{} references term #{} but only {term_count} terms are interned",
                ctx(),
                id.index(),
            ),
            memory,
        ));
    };
    Ok(term)
}

fn is_native_iri_or_blank(term: &InternedTerm) -> bool {
    matches!(term, InternedTerm::Iri(_) | InternedTerm::Blank { .. })
}

fn require_subject_with_memory<S: Admission + ?Sized, C: core::fmt::Display>(
    term: &InternedTerm,
    ctx: impl FnOnce() -> C,
    triple_reason: &str,
    memory: &mut Memory<'_, S>,
) -> Result<(), NativeBuildError> {
    if is_native_iri_or_blank(term) {
        return Ok(());
    }
    native_subject_failure_with_memory(term, ctx(), triple_reason, memory)
}

#[cold]
#[inline(never)]
fn native_subject_failure_with_memory<S: Admission + ?Sized, C: core::fmt::Display>(
    term: &InternedTerm,
    ctx: C,
    triple_reason: &str,
    memory: &mut Memory<'_, S>,
) -> Result<(), NativeBuildError> {
    require_subject_kind_with_memory(interned_kind(term), || ctx, triple_reason, memory)
}

/// A column role checked independently of the other fields of a row.
#[derive(Clone, Copy)]
pub(super) enum Position {
    Subject,
    TripleSubject,
    Predicate,
    Graph,
    ReifierTarget,
}

impl Position {
    pub(super) fn check(self, kind: Kind) -> Result<(), NativeBuildError> {
        let mut resident = Resident;
        let memory = &mut Memory::new(&mut resident);
        match self {
            Self::Subject => require_subject_kind_with_memory(
                kind,
                || "statement subject",
                ASSERTED_SUBJECT,
                memory,
            ),
            Self::TripleSubject => require_subject_kind_with_memory(
                kind,
                || "triple term subject",
                TRIPLE_COMPONENT_SUBJECT,
                memory,
            ),
            Self::Predicate => require_predicate_kind_with_memory(kind, || "predicate", memory),
            Self::Graph => require_graph_kind_with_memory(kind, || "graph name", memory),
            Self::ReifierTarget => require_reifier_target_with_memory(kind, || "a reifier", memory),
        }
    }
}

fn require_reifier_target_with_memory<S: Admission + ?Sized, C: core::fmt::Display>(
    kind: Kind,
    ctx: impl FnOnce() -> C,
    memory: &mut Memory<'_, S>,
) -> Result<(), NativeBuildError> {
    if kind == Kind::Triple {
        return Ok(());
    }
    Err(diag_with_memory(
        "rdf-ir-reifier-not-triple",
        format_args!(
            "{} must bind a triple term, but its target resolves to {}",
            ctx(),
            kind_name(kind)
        ),
        memory,
    ))
}

fn require_subject_kind_with_memory<S: Admission + ?Sized, C: core::fmt::Display>(
    kind: Kind,
    ctx: impl FnOnce() -> C,
    triple_reason: &str,
    memory: &mut Memory<'_, S>,
) -> Result<(), NativeBuildError> {
    match kind {
        Kind::Iri | Kind::Blank => Ok(()),
        Kind::Literal => Err(diag_with_memory(
            "rdf-ir-literal-subject",
            format_args!("{} must not be a literal", ctx()),
            memory,
        )),
        Kind::Triple => Err(diag_with_memory(
            "rdf-ir-triple-subject",
            format_args!("{} must be an IRI or blank node; {triple_reason}", ctx()),
            memory,
        )),
    }
}

fn require_iri_predicate_with_memory<S: Admission + ?Sized, C: core::fmt::Display>(
    term: &InternedTerm,
    ctx: impl FnOnce() -> C,
    memory: &mut Memory<'_, S>,
) -> Result<(), NativeBuildError> {
    if matches!(term, InternedTerm::Iri(_)) {
        return Ok(());
    }
    native_predicate_failure_with_memory(term, ctx(), memory)
}

#[cold]
#[inline(never)]
fn native_predicate_failure_with_memory<S: Admission + ?Sized, C: core::fmt::Display>(
    term: &InternedTerm,
    ctx: C,
    memory: &mut Memory<'_, S>,
) -> Result<(), NativeBuildError> {
    require_predicate_kind_with_memory(interned_kind(term), || ctx, memory)
}

fn require_predicate_kind_with_memory<S: Admission + ?Sized, C: core::fmt::Display>(
    kind: Kind,
    ctx: impl FnOnce() -> C,
    memory: &mut Memory<'_, S>,
) -> Result<(), NativeBuildError> {
    if !matches!(kind, Kind::Iri) {
        return Err(diag_with_memory(
            "rdf-ir-predicate-not-iri",
            format_args!(
                "{} must be an IRI, but resolves to {}",
                ctx(),
                kind_name(kind)
            ),
            memory,
        ));
    }
    Ok(())
}

fn require_graph_name_with_memory<S: Admission + ?Sized, C: core::fmt::Display>(
    term: &InternedTerm,
    ctx: impl FnOnce() -> C,
    memory: &mut Memory<'_, S>,
) -> Result<(), NativeBuildError> {
    if is_native_iri_or_blank(term) {
        return Ok(());
    }
    native_graph_failure_with_memory(term, ctx(), memory)
}

#[cold]
#[inline(never)]
fn native_graph_failure_with_memory<S: Admission + ?Sized, C: core::fmt::Display>(
    term: &InternedTerm,
    ctx: C,
    memory: &mut Memory<'_, S>,
) -> Result<(), NativeBuildError> {
    require_graph_kind_with_memory(interned_kind(term), || ctx, memory)
}

fn require_graph_kind_with_memory<S: Admission + ?Sized, C: core::fmt::Display>(
    kind: Kind,
    ctx: impl FnOnce() -> C,
    memory: &mut Memory<'_, S>,
) -> Result<(), NativeBuildError> {
    match kind {
        Kind::Iri | Kind::Blank => Ok(()),
        other => Err(diag_with_memory(
            "rdf-ir-graph-name-invalid",
            format_args!(
                "{} must be an IRI or blank node, but resolves to {}",
                ctx(),
                kind_name(other)
            ),
            memory,
        )),
    }
}

fn diag_with_memory<S: Admission + ?Sized>(
    code: &str,
    message: impl core::fmt::Display,
    memory: &mut Memory<'_, S>,
) -> NativeBuildError {
    match RdfDiagnostic::try_error_with_memory(code, &message, memory) {
        Ok(diagnostic) => NativeBuildError::Diagnostic(diagnostic),
        Err(error) => NativeBuildError::Storage(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::RdfLiteral;
    use crate::ir::RdfDatasetBuilder;

    /// Original work failures at each native literal checkpoint retain identity
    /// and release unpublished grammar/scanner/render buffers before returning.
    #[test]
    fn controlled_literal_preserves_native_diagnostics_and_refunds_every_stop_boundary() {
        use purrdf_lex::control::{ControlledError, Unmetered};
        let lexical = format!("[_:purrdfesc1_a, '[ _:a ]'^^<{}>]", purrdf_cdt::CDT_LIST);
        let mut resident = Resident;
        let mut memory = Memory::new(&mut resident);
        let mut checkpoints = 0usize;
        validate_literal_with_control(
            &lexical,
            purrdf_cdt::CDT_LIST,
            None,
            None,
            &mut memory,
            &mut |_| {
                checkpoints += 1;
                Ok::<_, usize>(())
            },
        )
        .unwrap();
        assert_eq!(memory.admitted_bytes(), 0);
        for stop_at in 0..checkpoints {
            let mut calls = 0;
            let failure = validate_literal_with_control(
                &lexical,
                purrdf_cdt::CDT_LIST,
                None,
                None,
                &mut memory,
                &mut |_| {
                    let index = calls;
                    calls += 1;
                    if index == stop_at {
                        Err(stop_at)
                    } else {
                        Ok(())
                    }
                },
            );
            assert!(
                matches!(failure, Err(ControlledError::Control(index)) if index == stop_at),
                "stop boundary {stop_at}"
            );
            assert_eq!(
                calls,
                stop_at + 1,
                "a failed callback is never polled again"
            );
            assert_eq!(memory.admitted_bytes(), 0, "stop boundary {stop_at}");
        }
        for lexical in ["[_:]", "[<https://example.org/%xy>]"] {
            let native = validate_literal_with_control(
                lexical,
                purrdf_cdt::CDT_LIST,
                None,
                None,
                &mut memory,
                &mut Unmetered,
            )
            .unwrap_err();
            let ControlledError::Native(NativeBuildError::Diagnostic(native)) = native else {
                panic!("native grammar diagnostic")
            };
            let bytes = native.retained_bytes().unwrap();
            let controlled = validate_literal_with_control(
                lexical,
                purrdf_cdt::CDT_LIST,
                None,
                None,
                &mut memory,
                &mut |_| Ok::<_, usize>(()),
            )
            .unwrap_err();
            let ControlledError::Native(NativeBuildError::Diagnostic(controlled)) = controlled
            else {
                panic!("same native grammar diagnostic")
            };
            assert_eq!(controlled.code, native.code);
            assert_eq!(controlled.message, native.message);
            assert_eq!(controlled.detail, native.detail);
            let bytes = bytes + controlled.retained_bytes().unwrap();
            assert_eq!(memory.admitted_bytes(), bytes);
            drop((native, controlled));
            memory.release_bytes(bytes).unwrap();
        }
        // Necessary error construction remains governed, including canonical
        // duplicate-key text and the native diagnostic's large quoted operand.
        let key = "k".repeat(300);
        let duplicate = format!("{{\"{key}\":null,\"{key}\":null}}");
        let relative = "relative".repeat(128);
        let malformed = format!("[<{relative}>]");
        for (lexical, datatype, language) in [
            (duplicate.as_str(), purrdf_cdt::CDT_MAP, None),
            (malformed.as_str(), purrdf_cdt::CDT_LIST, None),
            ("value", relative.as_str(), None),
            ("value", purrdf_iri::vocab::rdf::LANG_STRING, Some("en us")),
        ] {
            let mut checkpoints = 0;
            let failure = validate_literal_with_control(
                lexical,
                datatype,
                language,
                None,
                &mut memory,
                &mut |_| {
                    checkpoints += 1;
                    Ok::<_, usize>(())
                },
            )
            .unwrap_err();
            let ControlledError::Native(NativeBuildError::Diagnostic(diagnostic)) = failure else {
                panic!("native diagnostic is fully constructed");
            };
            let bytes = diagnostic.retained_bytes().unwrap();
            assert_eq!(memory.admitted_bytes(), bytes);
            if language.is_some() {
                assert_eq!(diagnostic.code, "langtag-terminal-primary-not-alpha");
                let original = diagnostic.native_cause().unwrap();
                let original = (original as &dyn std::error::Error)
                    .downcast_ref::<crate::LiteralComponentError>()
                    .unwrap();
                assert_eq!(
                    *original,
                    crate::LiteralComponentError::LanguageTag(
                        purrdf_iri::langtag::LanguageTagError::TerminalPrimaryNotAlpha
                    )
                );
            }
            drop(diagnostic);
            memory.release_bytes(bytes).unwrap();
            for stop_at in 0..checkpoints {
                let mut calls = 0;
                let failure = validate_literal_with_control(
                    lexical,
                    datatype,
                    language,
                    None,
                    &mut memory,
                    &mut |_| {
                        let index = calls;
                        calls += 1;
                        if index == stop_at {
                            Err(stop_at)
                        } else {
                            Ok(())
                        }
                    },
                );
                assert!(
                    matches!(failure, Err(ControlledError::Control(index)) if index == stop_at),
                    "diagnostic construction stop {stop_at}"
                );
                assert_eq!(calls, stop_at + 1);
                assert_eq!(
                    memory.admitted_bytes(),
                    0,
                    "diagnostic construction stop {stop_at}"
                );
            }
        }
        // Long datatype paths and relaxed private-use tags reach their actual
        // native classifiers, rather than succeeding after an outer estimate.
        let datatype = format!("https://example.org/{}", "a".repeat(2048));
        let language = format!("x-{}", "a".repeat(2048));
        for (datatype, language) in [
            (datatype.as_str(), None),
            (purrdf_iri::vocab::rdf::LANG_STRING, Some(language.as_str())),
        ] {
            let mut work = 0;
            let result = validate_literal_with_control(
                "value",
                datatype,
                language,
                None,
                &mut memory,
                &mut |units| {
                    work += units;
                    if work > 1024 { Err(99u8) } else { Ok(()) }
                },
            );
            assert!(matches!(result, Err(ControlledError::Control(99))));
            assert_eq!(memory.admitted_bytes(), 0);
        }
    }

    fn iri(b: &mut RdfDatasetBuilder, n: &str) -> TermId {
        b.intern_iri(&format!("http://example.org/{n}")).unwrap()
    }

    #[test]
    fn freeze_ok_on_well_formed_quad() {
        let mut b = RdfDatasetBuilder::new();
        let (s, p, o) = (iri(&mut b, "s"), iri(&mut b, "p"), iri(&mut b, "o"));
        b.push_quad(s, p, o, None).unwrap();
        assert!(b.freeze().is_ok());
    }

    /// Gate 3: a quad referencing an out-of-range term id hard-fails.
    #[test]
    fn freeze_err_on_out_of_range_term_id() {
        let mut b = RdfDatasetBuilder::new();
        let (s, p) = (iri(&mut b, "s"), iri(&mut b, "p"));
        // Forge an id past the interned count: never minted by this builder.
        let bogus = TermId::from_index((b.term_count() + 5) as u32)
            .expect("stored term index is representable");
        b.push_quad(s, p, bogus, None).unwrap();
        let err = b.freeze().expect_err("out-of-range object must fail");
        assert_eq!(err.code, "rdf-ir-term-out-of-range");
    }

    /// Gate 3: a literal in predicate position hard-fails.
    #[test]
    fn freeze_err_on_literal_predicate() {
        let mut b = RdfDatasetBuilder::new();
        let s = iri(&mut b, "s");
        let p_lit = b
            .intern_literal(RdfLiteral::simple("not-a-predicate"))
            .unwrap();
        let o = iri(&mut b, "o");
        b.push_quad(s, p_lit, o, None).unwrap();
        let err = b.freeze().expect_err("literal predicate must fail");
        assert_eq!(err.code, "rdf-ir-predicate-not-iri");
    }

    /// Gate 3: a literal in subject position hard-fails.
    #[test]
    fn freeze_err_on_literal_subject() {
        let mut b = RdfDatasetBuilder::new();
        let s_lit = b
            .intern_literal(RdfLiteral::simple("not-a-subject"))
            .unwrap();
        let p = iri(&mut b, "p");
        let o = iri(&mut b, "o");
        b.push_quad(s_lit, p, o, None).unwrap();
        let err = b.freeze().expect_err("literal subject must fail");
        assert_eq!(err.code, "rdf-ir-literal-subject");
    }

    /// Gate 3: a triple term in subject position hard-fails. RDF 1.2 admits a triple
    /// term only in object position; a triple subject would otherwise reach the owned-model
    /// boundaries that assume an IRI/blank subject and panic there.
    #[test]
    fn freeze_err_on_triple_term_subject() {
        let mut b = RdfDatasetBuilder::new();
        let (s, p, o) = (iri(&mut b, "s"), iri(&mut b, "p"), iri(&mut b, "o"));
        let triple = b.intern_triple(s, p, o).unwrap();
        // Use the triple term as the SUBJECT of an asserted quad.
        b.push_quad(triple, p, o, None).unwrap();
        let err = b.freeze().expect_err("triple-term subject must fail");
        assert_eq!(err.code, "rdf-ir-triple-subject");
    }

    /// The one subject rule names why a triple term is refused where it stands: as an
    /// asserted subject, and as the subject of a triple term. The neighbouring triple
    /// term in OBJECT position still freezes.
    #[test]
    fn a_triple_term_subject_is_refused_with_the_reason_of_its_position() {
        let mut b = RdfDatasetBuilder::new();
        let (s, p, o) = (iri(&mut b, "s"), iri(&mut b, "p"), iri(&mut b, "o"));
        let triple = b.intern_triple(s, p, o).unwrap();
        b.push_quad(triple, p, o, None).unwrap();
        let err = b
            .freeze()
            .expect_err("an asserted triple-term subject fails");
        assert_eq!(err.code, "rdf-ir-triple-subject");
        assert!(err.message.ends_with(ASSERTED_SUBJECT), "{}", err.message);

        let mut b = RdfDatasetBuilder::new();
        let (s, p, o) = (iri(&mut b, "s"), iri(&mut b, "p"), iri(&mut b, "o"));
        let inner = b.intern_triple(s, p, o).unwrap();
        let outer = b.intern_triple(inner, p, o).unwrap();
        b.push_quad(s, p, outer, None).unwrap();
        let err = b.freeze().expect_err("a nested triple-term subject fails");
        assert_eq!(err.code, "rdf-ir-triple-subject");
        assert!(
            err.message.ends_with(TRIPLE_COMPONENT_SUBJECT),
            "{}",
            err.message
        );

        let mut b = RdfDatasetBuilder::new();
        let (s, p, o) = (iri(&mut b, "s"), iri(&mut b, "p"), iri(&mut b, "o"));
        let inner = b.intern_triple(s, p, o).unwrap();
        let outer = b.intern_triple(s, p, inner).unwrap();
        b.push_quad(s, p, outer, None).unwrap();
        assert!(
            b.freeze().is_ok(),
            "a triple term as a triple term's object freezes"
        );
    }

    /// Gate 3: a cyclic triple term hard-fails. We build a self-referential triple by
    /// forging a triple term whose object id equals the triple term's own id.
    #[test]
    fn freeze_err_on_cyclic_triple_term() {
        let mut b = RdfDatasetBuilder::new();
        let s = iri(&mut b, "s");
        let p = iri(&mut b, "p");
        let o = iri(&mut b, "o");
        // The next interned term takes this id; make its object point back at itself.
        let self_id =
            TermId::from_index(b.term_count() as u32).expect("stored term index is representable");
        let _ = o; // keep `o` named for clarity though unused in the cyclic triple
        let cyclic = b.intern_triple(s, p, self_id).unwrap();
        assert_eq!(cyclic, self_id, "the forged self-id is the new triple's id");
        b.push_quad(s, p, cyclic, None).unwrap();
        let err = b.freeze().expect_err("cyclic triple term must fail");
        assert_eq!(err.code, "rdf-ir-triple-cycle");
    }

    #[test]
    fn freeze_err_on_literal_graph_name() {
        let mut b = RdfDatasetBuilder::new();
        let (s, p, o) = (iri(&mut b, "s"), iri(&mut b, "p"), iri(&mut b, "o"));
        let g_lit = b.intern_literal(RdfLiteral::simple("graph")).unwrap();
        b.push_quad(s, p, o, Some(g_lit)).unwrap();
        let err = b.freeze().expect_err("literal graph name must fail");
        assert_eq!(err.code, "rdf-ir-graph-name-invalid");
    }

    /// A declared named graph is held to the graph-name rules a quad's graph is: an
    /// id this builder never minted, and a literal or triple term, fail freeze with
    /// the diagnostic a quad's graph slot reports. The neighbouring declared-empty
    /// IRI and blank graphs still freeze, and still enumerate.
    #[test]
    fn freeze_checks_declared_named_graphs() {
        let mut b = RdfDatasetBuilder::new();
        let _ = iri(&mut b, "s");
        let bogus = TermId::from_index((b.term_count() + 5) as u32)
            .expect("stored term index is representable");
        b.declare_named_graph(bogus).unwrap();
        let err = b
            .freeze()
            .expect_err("an out-of-range declared graph must fail");
        assert_eq!(err.code, "rdf-ir-term-out-of-range");

        let mut b = RdfDatasetBuilder::new();
        let g_lit = b.intern_literal(RdfLiteral::simple("graph")).unwrap();
        b.declare_named_graph(g_lit).unwrap();
        let err = b.freeze().expect_err("a literal declared graph must fail");
        assert_eq!(err.code, "rdf-ir-graph-name-invalid");

        let mut b = RdfDatasetBuilder::new();
        let (s, p, o) = (iri(&mut b, "s"), iri(&mut b, "p"), iri(&mut b, "o"));
        let triple = b.intern_triple(s, p, o).unwrap();
        b.declare_named_graph(triple).unwrap();
        let err = b
            .freeze()
            .expect_err("a triple-term declared graph must fail");
        assert_eq!(err.code, "rdf-ir-graph-name-invalid");

        let mut b = RdfDatasetBuilder::new();
        let g = iri(&mut b, "g");
        let blank = b.intern_blank("b", crate::BlankScope::DEFAULT).unwrap();
        b.declare_named_graph(g).unwrap();
        b.declare_named_graph(blank).unwrap();
        let ds = b
            .freeze()
            .expect("declared-empty IRI and blank graphs freeze");
        assert_eq!(ds.named_graphs().count(), 2);
    }

    /// A reifier or annotation row whose graph slot names an id this builder never
    /// minted fails freeze with the out-of-range diagnostic, as a quad's does, rather
    /// than panicking in the graph-name check. The neighbouring in-range graph freezes.
    #[test]
    fn freeze_range_checks_statement_layer_graphs() {
        fn layered(
            graph: impl FnOnce(&RdfDatasetBuilder, TermId) -> TermId,
            annotation: bool,
        ) -> Result<std::sync::Arc<crate::RdfDataset>, RdfDiagnostic> {
            let mut b = RdfDatasetBuilder::new();
            let (s, p, o) = (iri(&mut b, "s"), iri(&mut b, "p"), iri(&mut b, "o"));
            let r = iri(&mut b, "r");
            let triple = b.intern_triple(s, p, o).unwrap();
            let g = iri(&mut b, "g");
            let g = graph(&b, g);
            if annotation {
                b.push_annotation_in_graph(r, p, o, Some(g)).unwrap();
            } else {
                b.push_reifier_in_graph(r, triple, Some(g)).unwrap();
            }
            b.freeze()
        }
        let forged = |b: &RdfDatasetBuilder, _| {
            TermId::from_index((b.term_count() + 5) as u32)
                .expect("stored term index is representable")
        };
        for annotation in [false, true] {
            let err = layered(forged, annotation)
                .expect_err("an out-of-range statement-layer graph must fail");
            assert_eq!(
                err.code, "rdf-ir-term-out-of-range",
                "annotation={annotation}"
            );
            assert!(
                layered(|_, g| g, annotation).is_ok(),
                "an in-range statement-layer graph freezes (annotation={annotation})"
            );
        }
    }

    #[test]
    fn freeze_err_on_reifier_target_not_triple() {
        let mut b = RdfDatasetBuilder::new();
        let r = iri(&mut b, "r");
        let not_triple = iri(&mut b, "x");
        b.push_reifier(r, not_triple).unwrap();
        let err = b
            .freeze()
            .expect_err("reifier target must be a triple term");
        assert_eq!(err.code, "rdf-ir-reifier-not-triple");
    }

    /// A nested-but-acyclic triple term freezes fine even several levels deep.
    /// Forward references exercise the active path; inner-first references
    /// exercise memoized suffixes. Neither order imposes a structural ceiling.
    #[test]
    fn deep_nesting_freezes_in_both_intern_orders_on_a_small_stack() {
        purrdf_stack::on_stack(128 * 1024, || {
            for levels in [16, 17, 129, 4096] {
                for outer_first in [false, true] {
                    let mut b = RdfDatasetBuilder::new();
                    let s = iri(&mut b, "s");
                    let p = iri(&mut b, "p");
                    let leaf = iri(&mut b, "o");
                    let root = if outer_first {
                        let base = b.term_count();
                        for level in 0..levels {
                            let o = if level + 1 < levels {
                                TermId::from_index(u32::try_from(base + level + 1).unwrap())
                                    .unwrap()
                            } else {
                                leaf
                            };
                            b.intern_triple(s, p, o).unwrap();
                        }
                        TermId::from_index(u32::try_from(base).unwrap()).unwrap()
                    } else {
                        let mut o = leaf;
                        for _ in 0..levels {
                            o = b.intern_triple(s, p, o).unwrap();
                        }
                        o
                    };
                    b.push_quad(s, p, root, None).unwrap();
                    let dataset = b.freeze().expect("finite acyclic terms freeze");
                    assert_eq!(dataset.quads().next().unwrap().o, root);
                    assert_eq!(dataset.term_count(), levels + 3);
                }
            }
        })
        .expect("the thread starts");
    }

    /// A long active path must still report a cycle, without a recursion guard
    /// obscuring the original malformed-reference diagnostic.
    #[test]
    fn a_deep_forward_cycle_retains_the_cycle_diagnostic() {
        purrdf_stack::on_stack(128 * 1024, || {
            let mut b = RdfDatasetBuilder::new();
            let s = iri(&mut b, "s");
            let p = iri(&mut b, "p");
            let base = b.term_count();
            let levels = 4096;
            for level in 0..levels {
                let next = base + (level + 1) % levels;
                let o = TermId::from_index(u32::try_from(next).unwrap()).unwrap();
                b.intern_triple(s, p, o).unwrap();
            }
            let root = TermId::from_index(u32::try_from(base).unwrap()).unwrap();
            b.push_quad(s, p, root, None).unwrap();
            // Admit the state table, then refuse the deep path's first spill.
            // The original allocation cause survives and all scratch is refunded.
            let mut ceiling =
                purrdf_lex::allocation::Ceiling(b.term_count() * size_of::<VisitState>());
            let mut memory = Memory::new(&mut ceiling);
            assert!(matches!(
                validate_triple_terms_with_memory(&b, b.term_count(), &mut memory),
                Err(NativeBuildError::Storage(
                    purrdf_lex::allocation::StorageError::AdmissionFailed
                ))
            ));
            assert_eq!(memory.admitted_bytes(), 0);
            assert_eq!(b.freeze().unwrap_err().code, "rdf-ir-triple-cycle");
        })
        .expect("the thread starts");
    }
}
