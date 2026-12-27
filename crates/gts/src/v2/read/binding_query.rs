// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Select folded blob bindings by first occurrence under P7 §3.9c.

use std::collections::TryReserveError;

use super::binding_sources::SourceIndexRead;
use crate::v2::fields::push;
use crate::v2::summary::probe_suppression_key;
use crate::v2::{
    BindingSourceProbe, RdfFold, ReadError, ReadFailure, ReferenceFold, Referent, ResolvedLeaf,
    SourceDecision, SourceIndexEntry, SourceIndexFamily, Suppression, TermId,
};
use purrdf_core::gallop::run_end;
use thin_rust_error::{ErrorValue, ErrorVisitor, StructuredError, visit_list};

/// Exact blob referent and inclusive limits for each reference index.
#[derive(Clone, Copy, Debug)]
pub struct BindingQuery {
    /// Digest in the blob arm of the referent.
    pub digest: [u8; 32],
    /// Maximum decoded bytes per posting probe. Zero forces a scan.
    pub payload_limit: u64,
    /// Maximum number of returned physical locations per probe.
    pub location_limit: u64,
}

/// Authenticated restriction applied to clear source occurrences.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct SourceRestriction {
    /// Segment, covered interval and identity of the verified index.
    pub index: SourceIndexEntry,
    /// Authenticated signer covering the complete prefix through the index.
    pub signer: [u8; 32],
    /// Physical locations including residuals before folding.
    pub locations: usize,
}

impl StructuredError for crate::v2::SummaryClaim {
    thin_rust_error::error_visit! {
        Verified=>"gts-summary-verified"{},
        Unverified=>"gts-summary-unverified"{},
        Contradicted=>"gts-summary-contradicted"{},
    }
}

impl StructuredError for crate::v2::SummaryLaw {
    thin_rust_error::error_visit! {
        Candidate=>"gts-summary-candidate"{},
        ExclusionAttested=>"gts-summary-exclusion-attested"{},
    }
}

impl StructuredError for SourceRestriction {
    thin_rust_error::error_visit! {
        @record self { index, signer, locations } => "gts-source-restriction" {
            "segment" => Unsigned(u128::from(self.index.segment)),
            "position" => Unsigned(u128::from(self.index.position)),
            "family" => Unsigned(self.index.family as u128),
            "revision"=>Unsigned(u128::from(self.index.revision)),
            "law"=>Record(&self.index.law),
            "comparison"=>Record(&self.index.comparison),
            "first_frame" => Unsigned(u128::from(self.index.first_frame)),
            "frame_count" => Unsigned(u128::from(self.index.frame_count)),
            "index" => Bytes(&self.index.identifier),
            "signer" => Bytes(&self.signer),
            "locations" => Unsigned(self.locations as u128),
        }
    }
}

/// Work and authority for one exact blob binding selection.
#[derive(Debug)]
#[non_exhaustive]
pub struct BindingCoverage {
    /// Requested blob referent, even for an empty answer.
    pub digest: [u8; 32],
    /// Distinct folded bindings checked after posting exclusions.
    pub examined: usize,
    /// Signed intervals used to narrow the binding search.
    pub restrictions: Vec<SourceRestriction>,
    /// Offset of the first frame carrying this exact blob suppression,
    /// including an unmatched selector. It does not prove a declaration exists.
    pub suppression_offset: Option<usize>,
    /// Distinct folded suppression entries checked after posting exclusions.
    pub suppressions_examined: usize,
    /// Signed intervals used to narrow the blob suppression search.
    pub suppression_restrictions: Vec<SourceRestriction>,
}

impl StructuredError for BindingCoverage {
    fn visit<'a>(&'a self, visitor: &mut dyn ErrorVisitor<'a>) {
        visitor.variant("gts-binding-coverage");
        visitor.value(Some("digest"), ErrorValue::Bytes(&self.digest));
        visitor.value(
            Some("examined"),
            ErrorValue::Unsigned(self.examined as u128),
        );
        if let Some(offset) = self.suppression_offset {
            visitor.value(
                Some("suppression_offset"),
                ErrorValue::Unsigned(offset as u128),
            );
        }
        visitor.value(
            Some("suppressions_examined"),
            ErrorValue::Unsigned(self.suppressions_examined as u128),
        );
        visit_list(
            visitor,
            Some("suppression_restrictions"),
            self.suppression_restrictions
                .iter()
                .map(|item| ErrorValue::Record(item)),
        );
        visit_list(
            visitor,
            Some("restrictions"),
            self.restrictions
                .iter()
                .map(|item| ErrorValue::Record(item)),
        );
    }
}

/// Visible bindings to the requested blob in first occurrence order.
#[derive(Debug)]
#[non_exhaustive]
pub struct BindingSelection {
    /// Handles in the read's RDF fold. A ground leaf without a name gives `None`.
    pub terms: Vec<Option<TermId>>,
    /// Evidence for this selection, including empty results.
    pub coverage: BindingCoverage,
}

impl BindingSelection {
    #[expect(clippy::result_large_err, reason = "preserve the native read failure")]
    pub(super) fn select(
        rdf: &RdfFold,
        references: &ReferenceFold,
        sources: Option<&SourceIndexRead<'_>>,
        query: BindingQuery,
    ) -> Result<Self, ReadError> {
        let mut terms = Vec::new();
        let mut coverage = BindingCoverage {
            digest: query.digest,
            examined: 0,
            restrictions: Vec::new(),
            suppression_offset: None,
            suppressions_examined: 0,
            suppression_restrictions: Vec::new(),
        };
        let referent = Referent::Blob(query.digest);
        let mut binding = |index: usize| {
            coverage.examined += 1;
            let entry = &references.bindings[index];
            if entry.referent == referent && !references.visible.hides_binding(index) {
                push(
                    &mut terms,
                    match &entry.term {
                        ResolvedLeaf::Named(term) => Some(*term),
                        ResolvedLeaf::Ground(_) => None,
                    },
                )?;
            }
            Ok(())
        };
        let mut suppression = |index: usize| {
            coverage.suppressions_examined += 1;
            let claim = &references.suppressions[index];
            if claim.entry == Suppression::Blob(query.digest) {
                coverage.suppression_offset = Some(claim.offset);
            }
            Ok(())
        };
        let (first_binding, first_suppression) = if let (Some(origins), Some(sources)) =
            (references.origins.as_deref(), sources)
            && query.payload_limit != 0
        {
            if origins.binding_offsets.len() != references.bindings.len()
                || origins.binding_ordinals.len() != references.bindings.len()
                || origins.suppression_ordinals.len() != references.suppressions.len()
            {
                return Err(ReadError {
                    offset: 0,
                    failure: ReadFailure::MissingContent,
                });
            }
            let mut bindings = Candidates {
                frames: &origins.binding_frames,
                records: &origins.binding_offsets,
                offset: |&at| at,
                ordinals: &origins.binding_ordinals,
                start: 0,
            };
            let mut suppressions = Candidates {
                frames: &origins.suppression_frames,
                records: &references.suppressions,
                offset: |claim| claim.offset,
                ordinals: &origins.suppression_ordinals,
                start: 0,
            };
            let probe = BindingSourceProbe::Referent(&referent);
            coverage.restrictions = bindings.select(
                sources,
                query,
                SourceIndexFamily::Binding,
                |segment, limits| probe.key(segment, limits),
                &mut binding,
            )?;
            coverage.suppression_restrictions = suppressions.select(
                sources,
                query,
                SourceIndexFamily::Suppression,
                |segment, limits| {
                    probe_suppression_key(rdf, Suppression::Blob(query.digest), segment, limits)
                },
                &mut suppression,
            )?;
            (bindings.start, suppressions.start)
        } else {
            (0, 0)
        };
        (first_binding..references.bindings.len())
            .try_for_each(binding)
            .map_err(ReadError::fold_allocation)?;
        (first_suppression..references.suppressions.len())
            .try_for_each(suppression)
            .map_err(ReadError::fold_allocation)?;
        Ok(Self { terms, coverage })
    }
}

impl SourceIndexRead<'_> {
    #[expect(clippy::result_large_err, reason = "preserve the native read failure")]
    pub(super) fn restrict<K: Into<crate::v2::summary::SourceKey>>(
        &self,
        family: SourceIndexFamily,
        payload_limit: u64,
        location_limit: u64,
        key: impl Fn(u64, crate::v2::ReadLimits) -> Result<Option<K>, TryReserveError>,
        mut visit: impl FnMut(SourceIndexEntry, &[[u64; 2]]) -> Result<(), TryReserveError>,
    ) -> Result<Vec<SourceRestriction>, ReadError> {
        let mut restrictions = Vec::new();
        let mut cached = None;
        let mut key_for_segment = |segment, limits| {
            if let Some((prior, encoded)) = cached
                && prior == segment
            {
                return Ok(encoded);
            }
            let encoded = key(segment, limits)?.map(Into::<crate::v2::summary::SourceKey>::into);
            cached = Some((segment, encoded));
            Ok(encoded)
        };
        for entry in self.entries() {
            let index = entry.index();
            if index.family != family || !entry.restricts() {
                continue;
            }
            let plan =
                self.select_retained(entry, payload_limit, location_limit, &mut key_for_segment)?;
            let (SourceDecision::Restrict, Some(signer)) = (plan.decision, plan.signer) else {
                continue;
            };
            push(
                &mut restrictions,
                SourceRestriction {
                    index,
                    signer,
                    locations: plan.locations.len(),
                },
            )
            .map_err(ReadError::fold_allocation)?;
            visit(index, &plan.locations).map_err(ReadError::fold_allocation)?;
        }
        Ok(restrictions)
    }
}

/// Folded records in first occurrence order. The offset and original ordinal
/// survive skipped entries and duplicate removal. Only clear frames have a
/// position in the posting domain. All other records stay in the scan.
struct Candidates<'a, T> {
    frames: &'a [((u64, u64), usize)],
    records: &'a [T],
    offset: fn(&T) -> usize,
    ordinals: &'a [usize],
    start: usize,
}

impl<T> Candidates<'_, T> {
    #[expect(clippy::result_large_err, reason = "preserve the native read failure")]
    fn select(
        &mut self,
        sources: &SourceIndexRead<'_>,
        query: BindingQuery,
        family: SourceIndexFamily,
        key: impl Fn(u64, crate::v2::ReadLimits) -> Result<Option<[u8; 32]>, TryReserveError>,
        mut examine: impl FnMut(usize) -> Result<(), TryReserveError>,
    ) -> Result<Vec<SourceRestriction>, ReadError> {
        sources.restrict(
            family,
            query.payload_limit,
            query.location_limit,
            key,
            |index, locations| self.visit(index, locations, &mut examine),
        )
    }

    fn visit(
        &mut self,
        index: SourceIndexEntry,
        locations: &[[u64; 2]],
        mut examine: impl FnMut(usize) -> Result<(), TryReserveError>,
    ) -> Result<(), TryReserveError> {
        let first = self
            .frames
            .partition_point(|&(key, _)| key < (index.segment, index.first_frame));
        let mut postings = locations.iter().peekable();
        for &((segment, position), offset) in &self.frames[first..] {
            if segment != index.segment || position - index.first_frame >= index.frame_count {
                break;
            }
            let before = run_end(self.records, self.start, |row| (self.offset)(row) < offset);
            (self.start..before).try_for_each(&mut examine)?;
            self.start = run_end(self.records, before, |row| (self.offset)(row) == offset);
            let mut cursor = before;
            while let Some(&[frame, ordinal]) = postings.next_if(|&&[p, _]| p <= position) {
                if frame != position {
                    continue;
                }
                cursor = run_end(&self.ordinals[..self.start], cursor, |&item| {
                    (item as u64) < ordinal
                });
                if cursor < self.start && self.ordinals[cursor] as u64 == ordinal {
                    examine(cursor)?;
                    cursor += 1;
                }
            }
        }
        Ok(())
    }
}

/// Dropping a duplicate in the second frame must leave the next
/// suppression at its original ordinal in the signed posting.
#[cfg(test)]
#[test]
fn signed_blob_suppression_keeps_the_wire_ordinal_after_a_duplicate() {
    use crate::cose::{SigningKeyRef, composite};
    use crate::v2::{
        AttachmentRead, CompositeSigning, HeldKey, PostingGroup, ReadCapacity, ReadGraph,
        ReadLimits, SegmentWriter, SignatureInputs, SourceIndex, SummaryLaw, read,
        summary::suppression_key,
    };

    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    let mut refs = ReferenceFold::default();
    let fold = RdfFold::default();
    let first = [4; 32];
    let next = [5; 32];
    refs.add_suppression(Suppression::Blob(first)).unwrap();
    writer.add_rdf_with_references(&fold, &refs).unwrap();
    refs.add_suppression(Suppression::Blob(next)).unwrap();
    writer.add_rdf_with_references(&fold, &refs).unwrap();
    let mut groups =
        [(first, 0, 0), (first, 1, 0), (next, 1, 1)].map(|(digest, position, ordinal)| {
            PostingGroup {
                key: suppression_key(&Suppression::Blob(digest)).to_vec(),
                position,
                ordinals: vec![ordinal],
            }
        });
    groups.sort_unstable_by(|a, b| (&a.key, a.position).cmp(&(&b.key, b.position)));
    writer
        .add_source_index(&SourceIndex {
            family: SourceIndexFamily::Suppression,
            law: SummaryLaw::ExclusionAttested,
            first_frame: 0,
            frame_count: 2,
            groups: groups.into(),
        })
        .unwrap();
    let signer = composite::SigningKey::from_bytes(&[43; 64]).unwrap();
    let public_key = signer.verifying_key().to_bytes();
    writer
        .add_signed_commit_with_mode(
            &[SigningKeyRef::Composite(&signer)],
            CompositeSigning::Deterministic,
        )
        .unwrap();
    let bytes = writer.into_inner();
    let ReadGraph::Second(graph) = read(&bytes, ReadCapacity::default()).unwrap() else {
        panic!("expected generation two")
    };
    let key_id = graph.signatures[0].checks[0].key_id;
    let keys = SignatureInputs::new(
        vec![key_id],
        vec![HeldKey {
            key_id,
            algorithm: 2,
            public_key: &public_key,
        }],
    );
    let read = AttachmentRead::read_indexed(&bytes, ReadLimits::default(), &keys, None, b"scope")
        .unwrap()
        .unwrap();
    for (index, digest) in [first, next].into_iter().enumerate() {
        let result = read
            .select_bindings(BindingQuery {
                digest,
                payload_limit: u64::MAX,
                location_limit: 2,
            })
            .unwrap();
        assert_eq!(result.coverage.suppressions_examined, 1);
        assert_eq!(result.coverage.suppression_restrictions.len(), 1);
        assert_eq!(
            result.coverage.suppression_offset,
            Some(graph.references.suppressions[index].offset)
        );
    }
}
