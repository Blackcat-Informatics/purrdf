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
use purrdf_gts::v2::snapshot::SnapshotProjection;
use purrdf_gts::v2::{
    Line, LiteralDirection, RdfFold, RdfGraph, ReadCapacity, ReadError, ReadGraph, ReadLimits,
    SignatureInputs, Term, TermId as WireId, names_second_generation,
    read_with_limits_and_signature_inputs,
};
use purrdf_hash::error::NativeError;
use purrdf_lex::allocation::{CapacitySpace, Memory, Resident, StorageError, retain_native_cause};

use crate::gts_language_fold::{FoldSite, record_language_fold_loss};
use crate::{BlankScope, RdfDataset, RdfDatasetBuilder, RdfDiagnostic, RdfTextDirection, TermId};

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
purrdf_lex::variant_from!(GtsV2DatasetError { Read(ReadError), Native(RdfDiagnostic) });

impl purrdf_hash::error::StructuredError for GtsV2DatasetError {
    purrdf_hash::error_visit! {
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

impl purrdf_hash::error::StructuredError for GtsDatasetReadError {
    purrdf_hash::error_visit! {
        Legacy(cause) => "gts-dataset-legacy" { "cause" => Cause(cause) },
        GenerationTwo(cause) => "gts-dataset-generation-two" { "cause" => Cause(cause) },
    }
}

/// Whether the opening array prefix identifies the generation 2 reader.
///
/// This recognizes the opener by value. The selected reader still checks its
/// encoding and contents.
#[must_use]
pub fn has_gts_v2_opener(bytes: &[u8]) -> bool {
    names_second_generation(bytes)
}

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

fn read_diagnostic(cause: impl NativeError + 'static) -> RdfDiagnostic {
    let result = (|| {
        let mut resident = Resident;
        let mut memory = Memory::new(&mut resident);
        let diagnostic = RdfDiagnostic::try_error_with_memory("gts-v2-read", &cause, &mut memory)?;
        diagnostic.with_native_cause(retain_native_cause(cause)?, &mut memory)
    })();
    result.unwrap_or_else(RdfDiagnostic::from)
}

/// Read generation 2 and admit all its resolved lines into a native RDF dataset.
///
/// The dataset uses native RDF validation and RDF set semantics. The graph
/// carries the original GTS terms, annotation counts, values, declarations,
/// bindings, suppression records, and findings from partial reads.
/// # Errors
/// Returns a typed generation, GTS read or native RDF admission failure.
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
    let dataset = dataset_from_gts_v2_fold(&graph.rdf)?;
    Ok(GtsV2Dataset { dataset, graph })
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

/// A strict RDF 1.2 conversion of a bytewise GTS snapshot projection.
#[derive(Debug)]
#[non_exhaustive]
pub struct SnapshotDataset {
    /// Admitted RDF terms, distinct quads and explicitly empty named graphs.
    pub dataset: RdfDataset,
    /// Original and normalized language tags with their projection term indices.
    pub losses: LossLedger,
    /// Additional bytewise quads that normalize to the same RDF quad.
    pub coalesced_quads: usize,
}

/// Convert the projected import to RDF under P3 §10a.3.
/// Literal lexical forms are opaque, including for recognized datatypes.
///
/// # Errors
/// Returns a lexical diagnostic with its projected term index, or a storage failure.
pub fn dataset_from_gts_v2_snapshot(
    projection: &SnapshotProjection,
) -> Result<SnapshotDataset, RdfDiagnostic> {
    let mut losses = LossLedger::new();
    let mut resident = Resident;
    let mut memory = Memory::new(&mut resident);
    let builder = project_v2_builder(
        projection.import(),
        Some(&mut losses),
        AdmissionMode::Snapshot,
        &mut memory,
    )?;
    let dataset = builder.freeze_with_memory(&mut memory)?;
    Ok(SnapshotDataset {
        coalesced_quads: projection.quad_count() - dataset.quad_count(),
        dataset,
        losses,
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AdmissionMode {
    NativeFold,
    Snapshot,
}

fn project_v2_fold(
    fold: &RdfFold,
    losses: Option<&mut LossLedger>,
) -> Result<Arc<RdfDataset>, RdfDiagnostic> {
    let mut resident = Resident;
    let mut memory = Memory::new(&mut resident);
    project_v2_builder(fold, losses, AdmissionMode::NativeFold, &mut memory)?.freeze()
}

fn project_v2_builder(
    fold: &RdfFold,
    mut losses: Option<&mut LossLedger>,
    mode: AdmissionMode,
    memory: &mut Memory<'_, Resident>,
) -> Result<RdfDatasetBuilder, RdfDiagnostic> {
    let mut terms = match mode {
        AdmissionMode::NativeFold => used_terms(fold, memory)?,
        // The projection retains exactly the transitive closure of selected line terms.
        AdmissionMode::Snapshot => {
            memory.collect(core::iter::repeat_n(TermSlot::Needed, fold.terms().len()))?
        }
    };

    let mut builder = RdfDatasetBuilder::new();
    let mut scopes = FastMap::default();
    let mut label_text = String::new();
    for (index, term) in fold.terms().enumerate() {
        if !matches!(terms[index], TermSlot::Needed) {
            continue;
        }
        let native = match term {
            Term::Iri(iri) => builder.intern_iri_with_memory(iri, memory)?,
            Term::Blank { segment, label } => {
                let scope = blank_scope(&mut scopes, *segment)?;
                let capacity = label
                    .len()
                    .checked_mul(2)
                    .and_then(|len| len.checked_add(1))
                    .ok_or(StorageError::SizeOverflow)?;
                label_text.clear();
                memory.reserve_string(&mut label_text, capacity)?;
                label_text.push('b');
                purrdf_hash::hex::encode_into(label, &mut label_text);
                builder.intern_blank_with_memory(&label_text, scope, memory)?
            }
            Term::Typed { lexical, datatype } => {
                let Some(Term::Iri(datatype)) = fold.term(*datatype) else {
                    return Err(term_reference_error());
                };
                if mode == AdmissionMode::Snapshot {
                    builder.intern_literal_parts_with_memory(
                        lexical,
                        Some(datatype),
                        None,
                        None,
                        memory,
                    )?
                } else {
                    require_blank_free_cdt(lexical, datatype, memory)?;
                    builder.intern_literal_parts_bound_with_memory(
                        lexical,
                        Some(datatype),
                        None,
                        None,
                        BlankBinding::Ambient(BlankScope::DEFAULT),
                        memory,
                    )?
                }
            }
            Term::Language {
                lexical,
                language,
                direction,
            } => {
                if mode == AdmissionMode::Snapshot
                    && let Err(cause) = purrdf_iri::langtag::parse(language)
                {
                    let diagnostic = purrdf_core::LiteralComponentError::LanguageTag(cause)
                        .into_diagnostic_with_memory(memory)?;
                    return Err(at_projection_term(diagnostic, index, memory)?);
                }
                let direction = direction.map(|direction| match direction {
                    LiteralDirection::LeftToRight => RdfTextDirection::Ltr,
                    LiteralDirection::RightToLeft => RdfTextDirection::Rtl,
                });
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
                        memory,
                    )?;
                }
                builder.intern_literal_parts_with_memory(
                    lexical,
                    None,
                    Some(language),
                    direction,
                    memory,
                )?
            }
            Term::Triple([s, p, o]) => builder.intern_triple_with_memory(
                native_id(&terms, *s)?,
                native_id(&terms, *p)?,
                native_id(&terms, *o)?,
                memory,
            )?,
            _ => {
                return Err(RdfDiagnostic::error(
                    "gts-v2-native-term",
                    "the resolved GTS term has no native RDF term kind",
                ));
            }
        };
        if mode == AdmissionMode::Snapshot
            && let Err(error) = builder.check_term_identities_with_memory(memory)
        {
            return Err(at_projection_term(error.into(), index, memory)?);
        }
        terms[index] = TermSlot::Native(native);
    }
    memory.release_string(label_text)?;
    drop(scopes);
    for line in fold.lines() {
        let id = |id| native_id(&terms, id);
        let graph = |graph: Option<WireId>| graph.map(id).transpose();
        match line {
            Line::Quad([s, p, o], g) => {
                builder.push_quad_with_memory(id(s)?, id(p)?, id(o)?, graph(g)?, memory)?;
            }
            Line::ReifierBinding([r, t], g) => {
                builder.push_reifier_in_graph_with_memory(id(r)?, id(t)?, graph(g)?, memory)?;
            }
            Line::Annotation([r, p, o], _, g) => {
                builder.push_annotation_in_graph_with_memory(
                    id(r)?,
                    id(p)?,
                    id(o)?,
                    graph(g)?,
                    memory,
                )?;
            }
            Line::EmptyGraph(g) => builder.declare_named_graph_with_memory(id(g)?, memory)?,
            _ => return Err(line_error()),
        }
    }
    memory.release_vec(terms)?;
    Ok(builder)
}

fn at_projection_term(
    mut diagnostic: RdfDiagnostic,
    index: usize,
    memory: &mut Memory<'_, Resident>,
) -> Result<RdfDiagnostic, StorageError> {
    diagnostic.location =
        Some(memory.boxed(crate::RdfLocation::default().with_gts_term(index as u64))?);
    Ok(diagnostic)
}

#[derive(Clone, Copy)]
enum TermSlot {
    Unused,
    Needed,
    Native(TermId),
}

fn used_terms(
    fold: &RdfFold,
    memory: &mut Memory<'_, Resident>,
) -> Result<Vec<TermSlot>, RdfDiagnostic> {
    let mut terms = Vec::new();
    let count = fold.terms().len();
    memory.reserve(&mut terms, count)?;
    terms.resize(count, TermSlot::Unused);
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
    let used = used_terms(fold, &mut memory)?;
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
            Term::Typed { datatype, .. } => [Some(*datatype), None, None],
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
    segment: u64,
) -> Result<BlankScope, StorageError> {
    if let Some(&scope) = scopes.get(&segment) {
        return Ok(scope);
    }
    let scope = allocatable_scope(CapacitySpace::ImportBlankScopes, scopes.len() as u64 + 1)?;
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
    }
}
