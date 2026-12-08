// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! File-wide source and result folds over admitted generation 1 items.

use std::{borrow::Cow, convert::Infallible};

use purrdf_lex::cbor::{StructuralItem, head};

use crate::{
    FastSet,
    v2::{
        Binding, BlobEntry, ConstructedCanonical, Line, RdfFold, ReferenceFold, Referent,
        ResolvedLeaf, SegmentWriteError, SuppressionClaim, TermId,
    },
};

use super::{
    blobs::{Blobs, Declaration, Digest, DigestField, HeldDigests, Inline},
    fields::FrameKind,
    layout::Layout,
    metadata::carried,
    rdf_fold::{RdfKind, SourceRdf},
    rows::Row,
    segments::{MapFailure, MapResult, Segment},
    suppress::{BlobEntries, Directive, Targets, row_entry},
    terms::{Failure, Finding, SourceTerms, keep},
    values::{self, Vocabulary},
};

#[derive(Default)]
pub(super) struct SourceFile<'a> {
    segments: Vec<SourceSegment<'a>>,
    digests: HeldDigests,
}

struct SourceSegment<'a> {
    segment: Segment,
    frames: Vec<SourceFrame<'a>>,
}

struct SourceFrame<'a> {
    id: Digest,
    offset: u64,
    declarations: Vec<Declaration<'a>>,
}

pub(super) struct FrameInput<'a> {
    pub(super) id: Digest,
    pub(super) offset: u64,
    pub(super) position: u64,
    pub(super) kind: FrameKind,
    pub(super) fields: StructuralItem<'a>,
}

pub(super) struct FramePayload<'a, 'source> {
    pub(super) structure: Option<StructuralItem<'a>>,
    pub(super) inline: Option<Inline<'source>>,
}

pub(super) struct MappedFile<'a> {
    pub(super) rdf: RdfFold,
    pub(super) references: ReferenceFold,
    pub(super) blobs: Vec<(BlobEntry<'a>, Cow<'a, [u8]>)>,
    pub(super) witness: VisibilityWitness,
}

/// The projection does not decide visibility. Keep the source occurrences
/// and their result identities separate from the normalized result fold.
pub(super) struct VisibilityWitness {
    pub(super) digests: HeldDigests,
    pub(super) segments: Vec<SegmentWitness>,
    pub(super) blobs: Vec<BlobWitness>,
}

pub(super) struct SegmentWitness {
    node: TermId,
    pub(super) terms: SourceTerms,
    pub(super) mapped_terms: Vec<TermId>,
    pub(super) directives: Vec<Directive>,
    pub(super) frames: Vec<FrameWitness>,
}

pub(super) struct FrameWitness {
    pub(super) id: Digest,
    pub(super) offset: u64,
    pub(super) rows: Vec<(Row, Line)>,
    pub(super) blobs: Vec<BlobOccurrence>,
}

pub(super) struct BlobWitness {
    pub(super) digest: DigestField,
    pub(super) image: BlobEntries,
}

pub(super) struct BlobOccurrence {
    /// Index of the merged digest in the visibility witness.
    pub(super) index: usize,
    pub(super) held_bytes: bool,
}

type MappedBlob<'a> = (BlobEntry<'a>, Cow<'a, [u8]>);

impl MappedFile<'_> {
    pub(super) fn canonical<T, E>(
        &self,
        use_fold: impl FnOnce(ConstructedCanonical<'_>) -> Result<T, E>,
    ) -> Result<T, E>
    where
        E: From<SegmentWriteError>,
    {
        let mut declarations = Vec::new();
        declarations
            .try_reserve_exact(self.blobs.len())
            .map_err(std::io::Error::other)
            .map_err(SegmentWriteError::from)
            .map_err(E::from)?;
        declarations.extend(
            self.blobs
                .iter()
                .map(|(entry, bytes)| (entry, Some(bytes.as_ref()))),
        );
        use_fold(ConstructedCanonical {
            rdf: &self.rdf,
            references: &self.references,
            blobs: &declarations,
        })
    }
}

impl<'a> SourceFile<'a> {
    pub(super) fn header(
        &mut self,
        offset: u64,
        fields: StructuralItem<'_>,
    ) -> Result<(), Failure> {
        let segment = Segment::new(self.segments.len() as u64, offset, fields)?;
        self.segments.try_reserve(1)?;
        self.segments.push(SourceSegment {
            segment,
            frames: Vec::new(),
        });
        Ok(())
    }

    /// Fold a frame once its item extent, stored identifier and decoded
    /// payload are available. Determine semantic findings over the item.
    pub(super) fn frame(
        &mut self,
        frame: &FrameInput<'_>,
        payload: FramePayload<'_, 'a>,
        mut layout: Option<&mut Layout>,
    ) -> Result<(), Failure> {
        let segment = self.segments.last_mut().ok_or(Finding::FrameShape)?;
        let mut item = segment.segment.inspect(
            frame.kind,
            frame.offset,
            frame.fields,
            payload.structure,
            layout.as_deref_mut(),
        )?;
        let observe_layout = layout.is_some();
        let declarations = keep(&mut item.issue, read_blobs(frame, payload, layout, true))?;
        segment.segment.accept(item, frame.offset, observe_layout)?;
        let declarations = declarations.unwrap_or_default();
        self.digests.hold(frame.id)?;
        for declaration in &declarations {
            declaration.hold(&mut self.digests)?;
        }
        segment.frames.try_reserve(1)?;
        segment.frames.push(SourceFrame {
            id: frame.id,
            offset: frame.offset,
            declarations,
        });
        Ok(())
    }

    pub(super) fn evidence_rdf(&mut self) -> Option<&mut SourceRdf> {
        self.segments
            .last_mut()
            .map(|segment| &mut segment.segment.rdf)
    }

    pub(super) fn map(self) -> Result<MappedFile<'a>, MapFailure> {
        let mut digests = self.digests;
        let mut rdf = RdfFold::default();
        let mut vocabulary = Vocabulary::new(&mut rdf)?;
        let mut mapped = Vec::new();
        mapped
            .try_reserve_exact(self.segments.len())
            .map_err(Failure::from)?;
        for segment in self.segments {
            let result = segment.segment.map(&mut vocabulary)?;
            for directive in &result.directives {
                directive.hold(&mut digests)?;
            }
            mapped.push((result, segment.frames));
        }
        let mut source_blobs = Blobs::default();
        let mut segments = Vec::new();
        segments
            .try_reserve_exact(mapped.len())
            .map_err(Failure::from)?;
        for (segment, occurrences) in mapped {
            segments.push(segment_witness(
                segment,
                occurrences,
                &mut vocabulary,
                &digests,
                &mut source_blobs,
            )?);
        }
        let mut references = ReferenceFold::default();
        let (blobs, blob_images) = map_blobs(source_blobs, &mut vocabulary, &mut references)?;
        let witness = VisibilityWitness {
            digests,
            segments,
            blobs: blob_images,
        };
        map_directives(&witness, &mut vocabulary, &mut references)?;
        references.visible = crate::v2::VisibleFold::apply(
            &rdf,
            &references.bindings,
            blobs.iter().map(|(blob, _)| blob.name.digest),
            &references.suppressions,
        )
        .map_err(values::Failure::from)?;
        Ok(MappedFile {
            rdf,
            references,
            blobs,
            witness,
        })
    }
}

fn segment_witness<'a>(
    segment: MapResult,
    occurrences: Vec<SourceFrame<'a>>,
    vocabulary: &mut Vocabulary<'_>,
    digests: &HeldDigests,
    blobs: &mut Blobs<'a>,
) -> Result<SegmentWitness, MapFailure> {
    let mut rows = segment.statements.into_iter().peekable();
    let mut frames = Vec::new();
    frames
        .try_reserve_exact(occurrences.len())
        .map_err(Failure::from)?;
    for frame in occurrences {
        let mut affected = Vec::new();
        affected
            .try_reserve_exact(frame.declarations.len())
            .map_err(Failure::from)?;
        for declaration in frame.declarations {
            let held_bytes = declaration.has_bytes();
            affected.push(BlobOccurrence {
                index: blobs.observe(declaration, digests)?,
                held_bytes,
            });
        }
        let mut mapped_rows = Vec::new();
        if let Some(statements) = rows.next_if(|rows| rows.offset == frame.offset) {
            mapped_rows
                .try_reserve_exact(statements.rows.len())
                .map_err(Failure::from)?;
            for row in statements.rows {
                let line = vocabulary.row(&row, &segment.terms)?;
                mapped_rows.push((row, line));
            }
        }
        frames.push(FrameWitness {
            id: frame.id,
            offset: frame.offset,
            rows: mapped_rows,
            blobs: affected,
        });
    }
    Ok(SegmentWitness {
        node: segment.node,
        terms: segment.source_terms,
        mapped_terms: segment.terms,
        directives: segment.directives,
        frames,
    })
}

fn map_blobs<'a>(
    source_blobs: Blobs<'a>,
    vocabulary: &mut Vocabulary<'_>,
    references: &mut ReferenceFold,
) -> Result<(Vec<MappedBlob<'a>>, Vec<BlobWitness>), MapFailure> {
    let folded = source_blobs.finish()?;
    let mut images = Vec::new();
    let mut blobs = Vec::new();
    images
        .try_reserve_exact(folded.len())
        .map_err(Failure::from)?;
    for blob in folded {
        let node = vocabulary.blob(&blob)?;
        let image = BlobEntries {
            held: blob.held.as_ref().map(|(name, _)| *name),
            node,
        };
        images.push(BlobWitness {
            digest: blob.digest,
            image,
        });
        if let Some((name, bytes)) = blob.held {
            let mut media_types = Vec::new();
            if let Some(media) = blob.media_type {
                media_types.try_reserve_exact(1).map_err(Failure::from)?;
                media_types.push(Cow::Owned(media));
            }
            blobs.try_reserve(1).map_err(Failure::from)?;
            blobs.push((
                BlobEntry {
                    name,
                    present: true,
                    media_types,
                },
                bytes,
            ));
            if let Some(node) = node {
                references.bindings.try_reserve(1).map_err(Failure::from)?;
                references.bindings.push(Binding {
                    term: ResolvedLeaf::Named(node),
                    referent: Referent::Blob(name.digest),
                });
            }
        }
    }
    blobs.sort_unstable_by_key(|(blob, _)| blob.name.digest);
    Ok((blobs, images))
}

fn map_directives(
    witness: &VisibilityWitness,
    vocabulary: &mut Vocabulary<'_>,
    references: &mut ReferenceFold,
) -> Result<(), MapFailure> {
    let mut targets = Targets::default();
    for blob in &witness.blobs {
        targets
            .blob(&blob.digest, blob.image)
            .map_err(values::Failure::from)?;
    }
    for segment in &witness.segments {
        for frame in &segment.frames {
            if frame.rows.is_empty() && frame.blobs.is_empty() {
                continue;
            }
            let rows = frame.rows.iter().filter_map(|(_, line)| row_entry(*line));
            let blobs = frame.blobs.iter().flat_map(|blob| {
                let mut image = witness.blobs[blob.index].image;
                if !blob.held_bytes {
                    image.held = None;
                }
                image.entries()
            });
            targets
                .frame(frame.id, rows.chain(blobs))
                .map_err(values::Failure::from)?;
        }
    }
    let mut seen = FastSet::default();
    let mut selected = FastSet::default();
    for segment in &witness.segments {
        for directive in &segment.directives {
            let terms = &segment.mapped_terms;
            vocabulary.directive(directive, segment.node, terms, &witness.digests)?;
            for target in &directive.targets {
                targets
                    .append(&target.selection, terms, &witness.digests, &mut selected)
                    .map_err(values::Failure::from)?;
            }
            let frame = &segment.frames[directive.ordinal as usize];
            let offset = usize::try_from(frame.offset)
                .map_err(std::io::Error::other)
                .map_err(Failure::from)?;
            seen.try_reserve(selected.len()).map_err(Failure::from)?;
            for entry in selected.drain() {
                if seen.insert(entry) {
                    references
                        .suppressions
                        .try_reserve(1)
                        .map_err(Failure::from)?;
                    let Ok(entry) =
                        entry.try_map(|term| Ok::<_, Infallible>(ResolvedLeaf::Named(term)));
                    references
                        .suppressions
                        .push(SuppressionClaim { offset, entry });
                }
            }
        }
    }
    Ok(())
}

pub(super) fn observe_layout(
    rdf: &mut SourceRdf,
    frame: &FrameInput<'_>,
    payload: FramePayload<'_, '_>,
    layout: &mut Layout,
) -> Result<(), Failure> {
    if matches!(
        frame.kind,
        FrameKind::Terms | FrameKind::Quads | FrameKind::Snapshot
    ) && let Some(kind) = RdfKind::from_frame(frame.kind)
    {
        let item = rdf.inspect(kind, payload.structure, frame.offset, false, Some(layout))?;
        rdf.retain_evidence(item)?;
    }
    keep(&mut None, read_blobs(frame, payload, Some(layout), false))?;
    Ok(())
}

fn read_blobs<'a>(
    frame: &FrameInput<'_>,
    payload: FramePayload<'_, 'a>,
    mut layout: Option<&mut Layout>,
    collect: bool,
) -> Result<Vec<Declaration<'a>>, Failure> {
    match frame.kind {
        FrameKind::Snapshot => snapshot_blobs(payload.structure, frame.position, layout, collect),
        FrameKind::Blob if payload.structure.is_some() => Err(Finding::Payload.into()),
        FrameKind::Blob => {
            if let Some(layout) = &mut layout
                && let Some(inline) = &payload.inline
            {
                layout.blob(frame.position, &inline.digest);
            }
            let mut declarations = Vec::new();
            if collect {
                declarations.try_reserve(1)?;
                declarations.push(Declaration::frame(frame.fields, payload.inline)?);
            }
            Ok(declarations)
        }
        _ => Ok(Vec::new()),
    }
}

fn snapshot_blobs<'a>(
    snapshot: Option<StructuralItem<'_>>,
    position: u64,
    mut layout: Option<&mut Layout>,
    collect: bool,
) -> Result<Vec<Declaration<'a>>, Failure> {
    let Some(snapshot) = snapshot else {
        return Ok(Vec::new());
    };
    let Some(blobs) = snapshot.get("blobs")? else {
        return Ok(Vec::new());
    };
    let mut finding = None;
    let mut result = Vec::new();
    for entry in blobs.map().ok_or(Finding::Payload)? {
        let (key, bytes) = entry?;
        if bytes.major() != head::BYTES {
            keep::<()>(&mut finding, Err(Finding::FrameShape.into()))?;
            continue;
        }
        let bytes = carried(bytes)?
            .into_bytes()
            .map_err(|_| Finding::FrameShape)?;
        let inline = Inline::new(Cow::Owned(bytes));
        if let Some(layout) = &mut layout {
            layout.blob(position, &inline.digest);
        }
        if collect
            && let Some(declaration) = keep(&mut finding, Declaration::snapshot(key, inline))?
        {
            result.try_reserve(1)?;
            result.push(declaration);
        }
    }
    finding.map_or(Ok(result), |issue| Err(issue.into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        reader::{
            conversion::{
                ConversionItem, ConversionItems, ConversionPayload, SOURCE_LIMITS, catalog,
                decode_payload,
            },
            payload::FixedTransformAdmission,
        },
        v2::{ReadCapacity, ReadGraph, Suppression, ValueName, read},
        writer::Writer,
    };
    use purrdf_core::canonical_labelling::{LabellingCapacity, Limit};
    use purrdf_hash::{blake3, hex::Lower};
    use purrdf_lex::cbor::Value;

    #[test]
    fn suppressing_a_blob_frame_without_bytes_only_hides_its_merged_node() {
        let mut writer = Writer::new("generic");
        let dictionary = || {
            Value::Array(
                [(2_u64, "s"), (0, "urn:p"), (0, "urn:o")]
                    .map(|(kind, value)| {
                        Value::Map(vec![("k".into(), kind.into()), ("v".into(), value.into())])
                    })
                    .into(),
            )
        };
        let row = || Value::Array(vec![0_u64.into(), 1_u64.into(), 2_u64.into()]);
        writer.add_frame("terms", Some(dictionary()), None, None, None);
        writer.add_frame(
            "quads",
            Some(Value::Array(vec![row(), row()])),
            None,
            None,
            None,
        );
        writer.add_frame(
            "snapshot",
            Some(Value::Map(vec![
                ("terms".into(), dictionary()),
                ("quads".into(), Value::Array(vec![row()])),
            ])),
            None,
            None,
            None,
        );
        let content = b"held in a later frame";
        let digest = blake3::hash(content);
        let early = writer.add_frame(
            "blob",
            None,
            None,
            None,
            Some(Value::Map(vec![
                (
                    "digest".into(),
                    Value::Text(format!("blake3:{}", Lower(digest.as_bytes()))),
                ),
                ("rep".into(), "full".into()),
            ])),
        );
        writer.add_frame(
            "blob",
            Some(Value::Bytes(content.to_vec())),
            None,
            None,
            Some(Value::Map(vec![("mt".into(), "text/plain".into())])),
        );
        writer.add_frame(
            "suppress",
            Some(Value::Map(vec![(
                "targets".into(),
                Value::Array(vec![
                    Value::Map(vec![
                        ("kind".into(), "blob".into()),
                        ("digest".into(), "no matching declaration".into()),
                    ]),
                    Value::Map(vec![
                        ("kind".into(), "frame".into()),
                        ("id".into(), Value::Bytes(early)),
                    ]),
                ]),
            )])),
            None,
            None,
            None,
        );
        let source = writer.into_bytes();
        let mut file = SourceFile::default();
        let mut items = ConversionItems::new(&source);
        let mut codecs = crate::FastMap::default();
        while let Some(item) = items.next() {
            let ConversionItem::Complete {
                extent,
                fields,
                header,
                ..
            } = item
            else {
                panic!("writer emits complete items");
            };
            if header {
                file.header(extent.start, fields).unwrap();
                codecs = catalog(fields).unwrap();
            } else {
                let kind = fields.get("t").unwrap().unwrap().decode().unwrap();
                let kind = FrameKind::from_name(kind.as_text().unwrap()).unwrap();
                let payload = decode_payload(
                    fields,
                    &codecs,
                    kind == FrameKind::Blob,
                    &mut FixedTransformAdmission::new(4096),
                )
                .unwrap();
                let id = fields.get("id").unwrap().unwrap().decode().unwrap();
                let id = id.as_bytes().unwrap().try_into().unwrap();
                let (structure, inline) = match payload {
                    ConversionPayload::Inline(item) => (item, None),
                    ConversionPayload::Transformed(ref bytes) => (
                        Some(StructuralItem::parse(bytes, SOURCE_LIMITS).unwrap()),
                        None,
                    ),
                    ConversionPayload::Blob(bytes) => (None, Some(Inline::new(bytes))),
                };
                let frame = FrameInput {
                    id,
                    offset: extent.start,
                    position: 0,
                    kind,
                    fields,
                };
                file.frame(&frame, FramePayload { structure, inline }, None)
                    .unwrap();
            }
        }
        let mapped = file.map().unwrap();
        let segment = &mapped.witness.segments[0];
        let terms = segment.terms.entries();
        assert_eq!(terms.len(), 6);
        assert_eq!(terms[0].offset, segment.frames[0].offset);
        assert_eq!(terms[3].offset, segment.frames[2].offset);
        assert_eq!(terms[0].position, 0);
        assert_eq!(terms[3].position, 0);
        assert_ne!(segment.mapped_terms[0], segment.mapped_terms[3]);
        assert_eq!(segment.mapped_terms[1], segment.mapped_terms[4]);
        assert!(matches!(
            &segment.frames[1].rows[0],
            (Row::Quad { terms: [0, 1, 2], graph: None }, Line::Quad(ids, None))
                if ids.as_slice() == &segment.mapped_terms[..3]
        ));
        assert_eq!(segment.frames[1].rows.len(), 2);
        assert_eq!(segment.frames[1].rows[0], segment.frames[1].rows[1]);
        assert!(matches!(
            &segment.frames[2].rows[0],
            (Row::Quad { terms: [3, 4, 5], graph: None }, Line::Quad(ids, None))
                if ids.as_slice() == &segment.mapped_terms[3..]
        ));
        assert_eq!(
            segment.frames[3].blobs[0].index,
            segment.frames[4].blobs[0].index
        );
        assert!(!segment.frames[3].blobs[0].held_bytes);
        assert!(segment.frames[4].blobs[0].held_bytes);
        use super::super::suppress::Selection;
        let [unmatched, frame] = segment.directives[0].targets.as_slice() else {
            panic!("witness keeps targets in their original order");
        };
        assert!(
            matches!(&unmatched.selection, Selection::Blob(DigestField::Text(text)) if text == "no matching declaration")
        );
        assert!(
            matches!(&frame.selection, Selection::Frame(DigestField::Bytes(id)) if *id == segment.frames[3].id)
        );
        assert_eq!(mapped.blobs.len(), 1);
        assert_eq!(mapped.blobs[0].0.name, ValueName::of(content));
        let [binding] = mapped.references.bindings.as_slice() else {
            panic!("the held blob binds its declaration node once");
        };
        let [claim] = mapped.references.suppressions.as_slice() else {
            panic!("the no-bytes frame only names its merged declaration node");
        };
        assert!(matches!(&claim.entry, Suppression::Term(term) if term == &binding.term));
        let canonical = mapped
            .canonical(|fold| {
                let labels = fold.label(
                    Limit::new(u64::MAX),
                    &mut LabellingCapacity::new(u64::MAX, u64::MAX),
                )?;
                let compression = crate::v2::FrameCompression::level(crate::v2::CANONICAL_LEVEL)
                    .map_err(|error| SegmentWriteError::Io(std::io::Error::other(error)))?;
                fold.write(&labels, compression, Vec::new())
            })
            .unwrap();
        let ReadGraph::Second(reread) = read(&canonical, ReadCapacity::default()).unwrap() else {
            panic!("conversion writes generation 2");
        };
        assert_eq!(reread.blobs.len(), 1);
        assert_eq!(reread.blobs[0].bytes.as_ref(), content);
        assert_eq!(reread.references.suppressions.len(), 1);
        assert!(matches!(
            &reread.references.suppressions[0].entry,
            Suppression::Term(_)
        ));
    }
}
