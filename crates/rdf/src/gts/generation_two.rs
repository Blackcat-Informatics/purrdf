// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use core::fmt;
use std::borrow::Cow;
use std::sync::Arc;

use purrdf_core::blank_label::allocatable_scope;
use purrdf_core::cdt_blank::{
    BlankBinding, bind_cdt_blank_labels_with_memory, cdt_embedded_blanks_with_memory,
    is_cdt_datatype,
};
use purrdf_core::{FastMap, LossLedger};
use purrdf_gts::v2::{
    Line, LiteralDirection, RdfFold, RdfGraph, ReadCapacity, ReadError, ReadGraph, ReadLimits,
    SignatureInputs, Term, TermId as WireId, names_second_generation,
    read_with_limits_and_signature_inputs,
};
use purrdf_lex::allocation::{CapacitySpace, Memory, Resident, StorageError, retain_native_cause};
use thin_rust_error::NativeError;

use crate::gts_language_fold::{FoldSite, record_language_fold_loss};
use crate::{BlankScope, RdfDataset, RdfDatasetBuilder, RdfDiagnostic, RdfTextDirection, TermId};

mod attachments;
pub use attachments::{
    AttachmentAnswer, AttachmentCoverage, AttachmentEvidence, AttachmentRelations,
    AttachmentSearch, AttachmentView, StatementCoverage, StatementRelations, StatementWitness,
    query_gts_attachments, query_gts_attachments_governed,
};

/// A native RDF dataset and the transport graph that supplied its lines.
#[derive(Debug)]
#[non_exhaustive]
pub struct GtsV2Dataset<'a> {
    /// RDF content for native RDF operations.
    pub dataset: Arc<RdfDataset>,
    /// Exact resolved GTS terms, counts, declarations and read evidence.
    pub graph: RdfGraph<'a>,
}

/// A generation 2 read or native RDF admission failure.
#[derive(Debug)]
#[non_exhaustive]
pub enum GtsV2DatasetError {
    /// The GTS decoder could not produce a graph.
    Read(ReadError),
    /// This entry point requires a generation 2 file.
    FirstGeneration,
    /// The resolved lines could not be admitted into the native dataset.
    Native(RdfDiagnostic),
}

impl fmt::Display for GtsV2DatasetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read(cause) => cause.fmt(f),
            Self::FirstGeneration => f.write_str("the native GTS v2 reader requires generation 2"),
            Self::Native(cause) => cause.fmt(f),
        }
    }
}

purrdf_lex::error_source!(GtsV2DatasetError { Read, Native });
thin_rust_error::variant_from!(GtsV2DatasetError { Read(ReadError), Native(RdfDiagnostic) });

impl thin_rust_error::StructuredError for GtsV2DatasetError {
    thin_rust_error::error_visit! {
        Read(cause) => "gts-v2-dataset-transport" { "cause" => Cause(cause) },
        FirstGeneration => "gts-v2-dataset-first-generation" {},
        Native(cause) => "gts-v2-dataset-native" { "cause" => Cause(cause) },
    }
}

/// A complete native dataset load failed in the selected reader.
#[derive(Debug)]
#[non_exhaustive]
pub enum GtsDatasetReadError {
    /// Diagnostic from the original generation 1 loader.
    Legacy(RdfDiagnostic),
    /// Diagnostic from generation 2 transport checks or RDF admission.
    GenerationTwo(RdfDiagnostic),
}

impl fmt::Display for GtsDatasetReadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Legacy(diagnostic) | Self::GenerationTwo(diagnostic) => diagnostic.fmt(f),
        }
    }
}

purrdf_lex::error_source!(GtsDatasetReadError {
    Legacy,
    GenerationTwo
});

impl thin_rust_error::StructuredError for GtsDatasetReadError {
    thin_rust_error::error_visit! {
        Legacy(cause) => "gts-dataset-legacy" { "cause" => Cause(cause) },
        GenerationTwo(cause) => "gts-dataset-generation-two" { "cause" => Cause(cause) },
    }
}

/// Whether the opening array prefix identifies the generation 2 reader.
///
/// This recognizes the opener by value. The selected reader still checks its
/// encoding and contents.
/// Passing the first [`GTS_OPENER_PROBE_BYTES`] bytes is sufficient.
#[must_use]
pub fn has_gts_v2_opener(bytes: &[u8]) -> bool {
    names_second_generation(bytes)
}

/// The longest generation probe: a CBOR array head, item kind and generation
/// number, each at its widest nine-byte head encoding.
pub const GTS_OPENER_PROBE_BYTES: usize = 27;

/// Load the complete native RDF dataset of a GTS file.
///
/// A generation 2 opener selects the native v2 fold with default capacity and
/// no supplied signature keys, then projects the visible RDF lines. This is an
/// unauthenticated compatibility import: signatures and embedded keys do not
/// establish caller trust. Legacy and ambiguous openings use the bounded
/// generation 1 reader. Use
/// [`read_gts_v2_dataset`] to inspect the whole generation 2 fold and its
/// recovery evidence, including the readable prefix of a damaged file.
///
/// # Errors
/// Returns a legacy diagnostic, a generation 2 failure or a native RDF
/// admission diagnostic. An incomplete generation 2 fold is refused.
pub fn read_gts_dataset(bytes: &[u8]) -> Result<Arc<RdfDataset>, GtsDatasetReadError> {
    if has_gts_v2_opener(bytes) {
        let graph = read_v2_graph(bytes, ReadCapacity::default(), &SignatureInputs::default())
            .map_err(|cause| GtsDatasetReadError::GenerationTwo(read_diagnostic(cause)))?;
        let fold = graph
            .into_complete_rdf()
            .map_err(|cause| GtsDatasetReadError::GenerationTwo(read_diagnostic(cause)))?;
        dataset_from_gts_v2_fold(&fold).map_err(GtsDatasetReadError::GenerationTwo)
    } else {
        let bundle =
            super::read_graph_with_limits(bytes, true, purrdf_gts::reader::GtsReadLimits::DEFAULT)
                .and_then(crate::import_gts_graph)
                .map_err(GtsDatasetReadError::Legacy)?;
        Ok(bundle.dataset)
    }
}

pub(super) fn read_diagnostic(cause: impl NativeError + 'static) -> RdfDiagnostic {
    let result = (|| {
        let mut resident = Resident;
        let mut memory = Memory::new(&mut resident);
        let diagnostic = RdfDiagnostic::try_error_with_memory("gts-v2-read", &cause, &mut memory)?;
        diagnostic.with_native_cause(retain_native_cause(cause)?, &mut memory)
    })();
    result.unwrap_or_else(RdfDiagnostic::from)
}

/// Admit the resolved lines of a registry 3 read into a native RDF dataset.
///
/// The dataset uses native RDF validation and RDF set semantics. The graph
/// carries the original GTS terms, annotation counts, values, declarations,
/// bindings, suppression records, and findings from partial reads.
/// Use [`purrdf_gts::v2::read`] for diagnostics without RDF admission.
///
/// # Errors
/// Returns a generation, GTS read or native RDF admission failure.
/// Every observed opener must establish registry 3, including Bundle members.
#[expect(
    clippy::result_large_err,
    reason = "preserve the typed read failure without allocating on the refusal path"
)]
pub fn read_gts_v2_dataset<'a>(
    bytes: &'a [u8],
    capacity: ReadCapacity,
    inputs: &SignatureInputs<'_>,
) -> Result<GtsV2Dataset<'a>, GtsV2DatasetError> {
    let graph = read_v2_graph(bytes, capacity, inputs)?;
    graph.require_current_registry()?;
    let dataset = dataset_from_gts_v2_fold(&graph.rdf)?;
    Ok(GtsV2Dataset { dataset, graph })
}

/// Load the complete visible RDF of one generation 2 file under an explicit
/// [`ReadCapacity`], without retaining the decoded fold.
///
/// [`read_gts_v2_dataset`] keeps the graph, its terms and its read evidence beside
/// the dataset; this reader returns only the native dataset, so a caller that
/// needs the RDF alone holds nothing else once it returns. An incomplete fold is
/// refused, as in [`read_gts_dataset`].
/// # Errors
/// Returns a typed generation, GTS read or native RDF admission failure.
#[expect(
    clippy::result_large_err,
    reason = "preserve the typed read failure without allocating on the refusal path"
)]
pub fn read_gts_v2_rdf_dataset(
    bytes: &[u8],
    capacity: ReadCapacity,
    inputs: &SignatureInputs<'_>,
) -> Result<Arc<RdfDataset>, GtsV2DatasetError> {
    read_scoped_rdf_dataset(bytes, capacity, inputs, 0).map(|(dataset, _)| dataset)
}

/// The dataset of one file whose blank-node scopes are allocated after
/// `scope_base` earlier ones, with the number of scopes the file used.
#[expect(
    clippy::result_large_err,
    reason = "preserve the typed read failure without allocating on the refusal path"
)]
pub(super) fn read_scoped_rdf_dataset(
    bytes: &[u8],
    capacity: ReadCapacity,
    inputs: &SignatureInputs<'_>,
    scope_base: u64,
) -> Result<(Arc<RdfDataset>, u64), GtsV2DatasetError> {
    let fold = read_v2_graph(bytes, capacity, inputs)?
        .into_complete_rdf()
        .map_err(GtsV2DatasetError::Read)?;
    Ok(project_v2_fold_scoped(&fold, None, None, scope_base)?)
}

#[expect(
    clippy::result_large_err,
    reason = "preserve the typed read failure without allocating on the refusal path"
)]
fn read_v2_graph<'a>(
    bytes: &'a [u8],
    capacity: ReadCapacity,
    inputs: &SignatureInputs<'_>,
) -> Result<RdfGraph<'a>, GtsV2DatasetError> {
    let mut limits = ReadLimits::default();
    limits.second_generation = capacity;
    let ReadGraph::Second(graph) = read_with_limits_and_signature_inputs(bytes, limits, inputs)?
    else {
        return Err(GtsV2DatasetError::FirstGeneration);
    };
    Ok(graph)
}

/// Admit the resolved RDF lines of a GTS v2 fold into the native RDF model.
///
/// Preserves named and explicitly empty graphs, reifier bindings, annotation
/// statements, triple terms, literal direction and distinct blank identities.
/// # Errors
/// Returns a native RDF diagnostic for invalid data or failed storage
/// admission. Composite literals with embedded blank nodes require native
/// scope binding and are refused at this boundary.
pub fn dataset_from_gts_v2_fold(fold: &RdfFold) -> Result<Arc<RdfDataset>, RdfDiagnostic> {
    project_v2_fold(fold, None)
}

/// Admit a GTS v2 fold and report language tags normalized by native RDF.
///
/// The loss sites use file-wide resolved term indices. Callers can combine
/// these entries with information about the transport they projected.
/// # Errors
/// Returns a diagnostic if RDF admission or loss recording fails.
pub fn dataset_from_gts_v2_fold_with_losses(
    fold: &RdfFold,
) -> Result<(Arc<RdfDataset>, LossLedger), RdfDiagnostic> {
    let mut losses = LossLedger::new();
    let dataset = project_v2_fold(fold, Some(&mut losses))?;
    Ok((dataset, losses))
}

/// Project a GTS v2 RDF fold with losses and distinct written language tag forms.
///
/// # Errors
/// Returns RDF admission, loss recording or census storage diagnostics.
pub fn dataset_from_gts_v2_fold_with_language_tag_forms(
    fold: &RdfFold,
) -> Result<(Arc<RdfDataset>, LossLedger, crate::LanguageTagForms), RdfDiagnostic> {
    let mut losses = LossLedger::new();
    let mut census = crate::language_tag_forms::LanguageTagCensus::default();
    let (dataset, _) = project_v2_fold_scoped(fold, Some(&mut losses), Some(&mut census), 0)?;
    Ok((dataset, losses, census.forms()))
}

fn project_v2_fold(
    fold: &RdfFold,
    losses: Option<&mut LossLedger>,
) -> Result<Arc<RdfDataset>, RdfDiagnostic> {
    project_v2_fold_scoped(fold, losses, None, 0).map(|(dataset, _)| dataset)
}

fn project_v2_fold_scoped(
    fold: &RdfFold,
    losses: Option<&mut LossLedger>,
    census: Option<&mut crate::language_tag_forms::LanguageTagCensus>,
    scope_base: u64,
) -> Result<(Arc<RdfDataset>, u64), RdfDiagnostic> {
    let projected = project_terms(fold, losses, census, scope_base, [], false)?;
    Ok((projected.dataset, projected.scope_count))
}

struct Projection {
    dataset: Arc<RdfDataset>,
    scope_count: u64,
    terms: Vec<TermSlot>,
}

fn project_terms(
    fold: &RdfFold,
    mut losses: Option<&mut LossLedger>,
    mut census: Option<&mut crate::language_tag_forms::LanguageTagCensus>,
    scope_base: u64,
    roots: impl IntoIterator<Item = WireId>,
    preserve_uses: bool,
) -> Result<Projection, RdfDiagnostic> {
    let mut resident = Resident;
    let mut memory = Memory::new(&mut resident);
    let mut roots = roots.into_iter().peekable();
    let keep_terms = preserve_uses || roots.peek().is_some();
    let mut terms = used_terms(fold, roots, &mut memory)?;

    let mut builder = RdfDatasetBuilder::new();
    let mut scopes = FastMap::default();
    let mut label_text = String::new();
    for (index, term) in fold.terms().enumerate() {
        if !matches!(terms[index], TermSlot::Needed | TermSlot::Datatype) {
            continue;
        }
        let native = match term {
            Term::Iri(iri) => builder.intern_iri_with_memory(iri, &mut memory)?,
            Term::Blank { segment, label } => {
                let scope = blank_scope(&mut scopes, scope_base, *segment)?;
                let capacity = label
                    .len()
                    .checked_mul(2)
                    .and_then(|len| len.checked_add(1))
                    .ok_or(StorageError::SizeOverflow)?;
                label_text.clear();
                memory.reserve_string(&mut label_text, capacity)?;
                label_text.push('b');
                purrdf_hash::hex::encode_into(label, &mut label_text);
                builder.intern_blank_with_memory(&label_text, scope, &mut memory)?
            }
            Term::Typed { lexical, datatype } => {
                let Some(Term::Iri(datatype)) = fold.term(*datatype) else {
                    return Err(term_reference_error());
                };
                require_blank_free_cdt(lexical, datatype, &mut memory)?;
                builder.intern_literal_parts_bound_with_memory(
                    lexical,
                    Some(datatype),
                    None,
                    None,
                    BlankBinding::Ambient(BlankScope::DEFAULT),
                    &mut memory,
                )?
            }
            Term::Language {
                lexical,
                language,
                direction,
            } => {
                let direction = direction.map(|direction| match direction {
                    LiteralDirection::LeftToRight => RdfTextDirection::Ltr,
                    LiteralDirection::RightToLeft => RdfTextDirection::Rtl,
                });
                if let Some(census) = census.as_deref_mut() {
                    census.record(lexical, language, direction)?;
                }
                if let Some(losses) = losses.as_deref_mut() {
                    record_language_fold_loss(
                        losses,
                        lexical,
                        (language, direction),
                        FoldSite {
                            logical: "gts:v2-fold",
                            segment: None,
                            term: index as u64,
                        },
                        &mut memory,
                    )?;
                }
                builder.intern_literal_parts_with_memory(
                    lexical,
                    None,
                    Some(language),
                    direction,
                    &mut memory,
                )?
            }
            Term::Triple([s, p, o]) => builder.intern_triple_with_memory(
                native_id(&terms, *s)?,
                native_id(&terms, *p)?,
                native_id(&terms, *o)?,
                &mut memory,
            )?,
            _ => {
                return Err(RdfDiagnostic::error(
                    "gts-v2-native-term",
                    "the resolved GTS term has no native RDF term kind",
                ));
            }
        };
        // A datatype alone does not establish a visible occurrence of its IRI.
        if matches!(terms[index], TermSlot::Needed) {
            terms[index] = TermSlot::Native(native);
        }
    }
    memory.release_string(label_text)?;
    let scope_count = scopes.len() as u64;
    drop(scopes);
    for line in fold.lines() {
        let id = |id| native_id(&terms, id);
        let graph = |graph: Option<WireId>| graph.map(id).transpose();
        match line {
            Line::Quad([s, p, o], g) => {
                builder.push_quad_with_memory(id(s)?, id(p)?, id(o)?, graph(g)?, &mut memory)?;
            }
            Line::ReifierBinding([r, t], g) => {
                builder.push_reifier_in_graph_with_memory(
                    id(r)?,
                    id(t)?,
                    graph(g)?,
                    &mut memory,
                )?;
            }
            Line::Annotation([r, p, o], _, g) => {
                builder.push_annotation_in_graph_with_memory(
                    id(r)?,
                    id(p)?,
                    id(o)?,
                    graph(g)?,
                    &mut memory,
                )?;
            }
            Line::EmptyGraph(g) => builder.declare_named_graph_with_memory(id(g)?, &mut memory)?,
            _ => return Err(line_error()),
        }
    }
    if !keep_terms {
        memory.release_vec(std::mem::take(&mut terms))?;
    }
    Ok(Projection {
        dataset: builder.freeze()?,
        scope_count,
        terms,
    })
}

#[derive(Clone, Copy)]
enum TermSlot {
    Unused,
    Datatype,
    Needed,
    Native(TermId),
}

fn used_terms(
    fold: &RdfFold,
    roots: impl IntoIterator<Item = WireId>,
    memory: &mut Memory<'_, Resident>,
) -> Result<Vec<TermSlot>, RdfDiagnostic> {
    let mut terms = Vec::new();
    let count = fold.terms().len();
    memory.reserve(&mut terms, count)?;
    terms.resize(count, TermSlot::Unused);
    for id in roots {
        *terms.get_mut(id.index()).ok_or_else(term_reference_error)? = TermSlot::Needed;
    }
    mark_used_terms(fold, &mut terms)?;
    Ok(terms)
}

pub(crate) fn validate_v2_composites(fold: &RdfFold) -> Result<(), RdfDiagnostic> {
    if !fold
        .terms()
        .any(|term| matches!(term, Term::Iri(iri) if is_cdt_datatype(iri)))
    {
        return Ok(());
    }
    let mut resident = Resident;
    let mut memory = Memory::new(&mut resident);
    let used = used_terms(fold, [], &mut memory)?;
    for (slot, term) in used.iter().zip(fold.terms()) {
        if let (TermSlot::Needed, Term::Typed { lexical, datatype }) = (slot, term) {
            let Some(Term::Iri(datatype)) = fold.term(*datatype) else {
                return Err(term_reference_error());
            };
            if !is_cdt_datatype(datatype) {
                continue;
            }
            require_blank_free_cdt(lexical, datatype, &mut memory)?;
            let bound = bind_cdt_blank_labels_with_memory(
                lexical,
                datatype,
                BlankBinding::Ambient(BlankScope::DEFAULT),
                &mut memory,
            )?;
            if let Cow::Owned(text) = bound {
                memory.release_string(text)?;
            }
        }
    }
    memory.release_vec(used)?;
    Ok(())
}

fn require_blank_free_cdt(
    lexical: &str,
    datatype: &str,
    memory: &mut Memory<'_, Resident>,
) -> Result<(), RdfDiagnostic> {
    if cdt_embedded_blanks_with_memory(lexical, datatype, memory)?.is_empty() {
        Ok(())
    } else {
        Err(RdfDiagnostic::error(
            "gts-v2-native-cdt-blank",
            "a GTS composite literal with embedded blank nodes requires native scope binding",
        ))
    }
}

fn mark_used_terms(fold: &RdfFold, terms: &mut [TermSlot]) -> Result<(), RdfDiagnostic> {
    let mut mark = |id: WireId| {
        *terms.get_mut(id.index()).ok_or_else(term_reference_error)? = TermSlot::Needed;
        Ok::<(), RdfDiagnostic>(())
    };
    for line in fold.lines() {
        let (roots, graph) = match line {
            Line::Quad([s, p, o], graph) | Line::Annotation([s, p, o], _, graph) => {
                ([Some(s), Some(p), Some(o)], graph)
            }
            Line::ReifierBinding([r, t], graph) => ([Some(r), Some(t), None], graph),
            Line::EmptyGraph(graph) => ([None; 3], Some(graph)),
            _ => return Err(line_error()),
        };
        for id in roots.into_iter().chain([graph]).flatten() {
            mark(id)?;
        }
    }
    for (index, term) in fold.terms().enumerate().rev() {
        if !matches!(terms[index], TermSlot::Needed) {
            continue;
        }
        let dependencies = match term {
            Term::Typed { datatype, .. } => {
                let slot = terms
                    .get_mut(datatype.index())
                    .ok_or_else(term_reference_error)?;
                if matches!(slot, TermSlot::Unused) {
                    *slot = TermSlot::Datatype;
                }
                continue;
            }
            Term::Triple(terms) => terms.map(Some),
            _ => [None; 3],
        };
        for dependency in dependencies.into_iter().flatten() {
            *terms
                .get_mut(dependency.index())
                .ok_or_else(term_reference_error)? = TermSlot::Needed;
        }
    }
    Ok(())
}

fn native_id(terms: &[TermSlot], id: WireId) -> Result<TermId, RdfDiagnostic> {
    match terms.get(id.index()) {
        Some(TermSlot::Native(id)) => Ok(*id),
        _ => Err(term_reference_error()),
    }
}

fn blank_scope(
    scopes: &mut FastMap<u64, BlankScope>,
    scope_base: u64,
    segment: u64,
) -> Result<BlankScope, StorageError> {
    if let Some(&scope) = scopes.get(&segment) {
        return Ok(scope);
    }
    let scope = allocatable_scope(
        CapacitySpace::ImportBlankScopes,
        scope_base
            .checked_add(scopes.len() as u64 + 1)
            .ok_or(StorageError::SizeOverflow)?,
    )?;
    scopes
        .try_reserve(1)
        .map_err(|_| StorageError::AllocationFailed)?;
    scopes.insert(segment, scope);
    Ok(scope)
}

fn term_reference_error() -> RdfDiagnostic {
    RdfDiagnostic::error(
        "gts-v2-native-term-reference",
        "a resolved GTS term handle is unavailable",
    )
}

fn line_error() -> RdfDiagnostic {
    RdfDiagnostic::error(
        "gts-v2-native-line",
        "the resolved GTS line has no native RDF record kind",
    )
}

#[cfg(test)]
mod tests {
    use core::num::NonZeroU64;

    use purrdf_gts::v2::{FileEnd, SegmentWriter};

    use super::*;
    use crate::TermRef;

    #[test]
    fn generation_two_admits_only_used_composite_literals_with_native_grammar() {
        for (lexical, error_code) in [
            ("[1]", None),
            ("[_:local]", Some("gts-v2-native-cdt-blank")),
            ("[1,", Some("cdt-literal-malformed")),
        ] {
            let mut fold = RdfFold::default();
            let s = fold
                .intern_term(Term::Iri("https://example.org/s".into()))
                .unwrap();
            let p = fold
                .intern_term(Term::Iri("https://example.org/p".into()))
                .unwrap();
            let datatype = fold
                .intern_term(Term::Iri(purrdf_cdt::CDT_LIST.into()))
                .unwrap();
            fold.intern_term(Term::Typed {
                lexical: "[_:unused]".into(),
                datatype,
            })
            .unwrap();
            let o = fold
                .intern_term(Term::Typed {
                    lexical: lexical.into(),
                    datatype,
                })
                .unwrap();
            fold.add_line(Line::Quad([s, p, o], None)).unwrap();
            let mut writer = SegmentWriter::new(Vec::new()).unwrap();
            writer.add_rdf(&fold).unwrap();
            writer.add_commit().unwrap();
            let bytes = writer.into_inner();
            let result =
                read_gts_v2_dataset(&bytes, ReadCapacity::default(), &SignatureInputs::default());
            if let Some(code) = error_code {
                assert!(
                    matches!(result, Err(GtsV2DatasetError::Native(error)) if error.code == code)
                );
            } else {
                let decoded = result.unwrap();
                let row = decoded.dataset.quads().next().unwrap();
                assert!(matches!(
                    decoded.dataset.resolve(row.o),
                    TermRef::Literal { lexical: actual, .. } if actual == lexical
                ));
                assert!(matches!(decoded.graph.end, FileEnd::AtValidCommit));
            }
        }
    }

    #[test]
    fn generation_two_keeps_segment_blanks_distinct_and_retains_annotation_counts() {
        let mut fold = RdfFold::default();
        let s = fold
            .intern_term(Term::Blank {
                segment: 0,
                label: b"same".as_slice().into(),
            })
            .unwrap();
        let p = fold
            .intern_term(Term::Iri("https://example.org/p".into()))
            .unwrap();
        let o = fold
            .intern_term(Term::Iri("https://example.org/o".into()))
            .unwrap();
        let triple = fold.intern_term(Term::Triple([s, p, o])).unwrap();
        fold.add_line(Line::Quad([s, p, o], None)).unwrap();
        fold.add_line(Line::ReifierBinding([s, triple], None))
            .unwrap();
        let count = NonZeroU64::new(3).unwrap();
        fold.add_line(Line::Annotation([s, p, o], count, None))
            .unwrap();
        let mut writer = SegmentWriter::new(Vec::new()).unwrap();
        writer.add_rdf(&fold).unwrap();
        writer.add_commit().unwrap();
        let segment = writer.into_inner();
        let bytes = [segment.as_slice(), &segment].concat();
        let decoded =
            read_gts_v2_dataset(&bytes, ReadCapacity::default(), &SignatureInputs::default())
                .unwrap();
        let subjects: Vec<_> = decoded.dataset.quads().map(|row| row.s).collect();
        let [left, right] = subjects[..] else {
            panic!("both segments contribute a quad");
        };
        let TermRef::Blank { label, scope } = decoded.dataset.resolve(left) else {
            panic!("the first subject is blank");
        };
        assert_ne!(scope, BlankScope::DEFAULT);
        assert!(matches!(
            decoded.dataset.resolve(right),
            TermRef::Blank { label: other, scope: other_scope }
                if other == label && other_scope != scope && other_scope != BlankScope::DEFAULT
        ));
        assert_eq!(decoded.dataset.reifiers().count(), 2);
        assert_eq!(decoded.dataset.annotations().count(), 2);
        assert_eq!(
            decoded
                .graph
                .rdf
                .lines()
                .filter(|line| matches!(line, Line::Annotation(_, actual, _) if *actual == count))
                .count(),
            2
        );

        // A later registry 3 segment cannot qualify a foreign opener in the middle.
        let mut foreign = SegmentWriter::new(Vec::new()).unwrap().into_inner();
        foreign[3] = 4;
        let mixed = [segment.as_slice(), &foreign, &segment].concat();
        assert!(matches!(
            read_gts_v2_dataset(&mixed, ReadCapacity::default(), &SignatureInputs::default()),
            Err(GtsV2DatasetError::Read(cause))
                if cause.offset == segment.len()
                    && matches!(cause.failure, purrdf_gts::v2::ReadFailure::Registry(4))
        ));
    }
}
