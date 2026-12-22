// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The writers of a `string_index` (P5-23d) and a `source_index` (P5-23g).
//!
//! Both frames are stored plainly, so neither is compressed or referenced.

use std::io::{self, Write};

use purrdf_lex::cbor::head;

use super::summary::{SummaryLaw, refused};
use super::{
    Buffer, Digest, FrameType, SegmentWriteError, SegmentWriter, StoredForm, payload_digest,
};
use crate::v2::fields::{Fields, write_option, write_uint};
use crate::v2::snapshot::transport::REGISTRY;
use crate::v2::summary::{self, UnitFilter, head_length, head_length_wide};
use crate::v2::working::Working;
use crate::v2::{BLAKE3_256, MalformedReason, WireError};

/// A filter over the keys of one unit occurrence (P5-23d).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StringIndex {
    /// The ordinary position of the blob, chunk or pack the occurrence is in.
    pub target_position: u64,
    /// The pack member, absent for a blob or a chunk.
    pub member: Option<u64>,
    /// The name of the occurrence: its `H_ctx(unit, bytes)` digest.
    pub target_name: Digest,
    /// The length of the occurrence in bytes.
    pub target_length: u64,
    /// The law of the index.
    pub law: SummaryLaw,
    /// The filter of the occurrence's keys.
    pub filter: UnitFilter,
}

/// The `source_index_family` of a posting group (P2 §9b).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SourceIndexFamily {
    /// Terms, referents and declarations.
    Binding = 1,
    /// Reifier targets and annotations.
    Statement = 2,
    /// Hiding selectors.
    Suppression = 3,
    /// Graph-scoped edges and empty graphs.
    Adjacency = 4,
    /// Definitions and triple components.
    Dictionary = 5,
    /// Ordered typed definitions and residuals.
    TypedValue = 6,
}

/// The ordinals of one key at one ordinary position.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PostingGroup {
    /// The posting key: 32 bytes, or 17 in the typed value family.
    pub key: Vec<u8>,
    /// The ordinary position of the source frame.
    pub position: u64,
    /// The zero-based ordinals within the frame, strictly increasing.
    pub ordinals: Vec<u64>,
}

/// Posting groups over an interval of the ordinary frames of a segment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SourceIndex {
    /// The family of the groups.
    pub family: SourceIndexFamily,
    /// The law of the index.
    pub law: SummaryLaw,
    /// The ordinary position of the first covered frame.
    pub first_frame: u64,
    /// The number of covered frames.
    pub frame_count: u64,
    /// The groups, ascending by key then position.
    pub groups: Vec<PostingGroup>,
}

fn string_index_payload(filter: &UnitFilter) -> Result<Vec<u8>, SegmentWriteError> {
    let mut out = Buffer::default();
    head::write_head(&mut out, head::ARRAY, 4)?;
    write_uint(&mut out, filter.seed())?;
    write_uint(&mut out, filter.segment_length())?;
    write_uint(&mut out, filter.segment_count())?;
    head::write_bytes(&mut out, filter.fingerprints())?;
    Ok(out.0)
}

fn string_index_content(index: &StringIndex) -> io::Result<Vec<u8>> {
    let mut out = Buffer::default();
    head::write_head(&mut out, head::ARRAY, 6)?;
    write_uint(&mut out, index.target_position)?;
    write_option(&mut out, index.member, |out, member| {
        write_uint(out, member)
    })?;
    head::write_head(&mut out, head::ARRAY, 2)?;
    write_uint(&mut out, BLAKE3_256)?;
    head::write_bytes(&mut out, &index.target_name)?;
    write_uint(&mut out, index.target_length)?;
    write_uint(&mut out, 1)?;
    write_uint(&mut out, index.law as u64)?;
    Ok(out.0)
}

/// Encode one group deterministically: a list of differences unless a bitmap
/// is strictly shorter.
fn group(out: &mut Buffer, group: &PostingGroup) -> Result<(), SegmentWriteError> {
    let ([base, .., last] | [base @ last]) = group.ordinals.as_slice() else {
        return Err(refused(MalformedReason::WrongLength));
    };
    let mut list = head_length(group.ordinals.len() as u64 - 1);
    for pair in group.ordinals.windows(2) {
        let [before, after] = pair else {
            continue;
        };
        if after <= before {
            return Err(refused(MalformedReason::UnorderedOrRepeated));
        }
        list += head_length(after - before);
    }
    let bytes = u128::from(last - base) / 8 + 1;
    let bitmap = head_length_wide(bytes) + bytes;
    head::write_head(out, head::ARRAY, 5)?;
    head::write_bytes(out, &group.key)?;
    write_uint(out, group.position)?;
    write_uint(out, *base)?;
    if bitmap < list {
        out.write_all(&[0xf5])?;
        let size = usize::try_from(bytes).map_err(io::Error::other)?;
        let mut bits = Vec::new();
        bits.try_reserve_exact(size).map_err(io::Error::other)?;
        bits.resize(size, 0_u8);
        for ordinal in &group.ordinals {
            let offset = ordinal - base;
            bits[(offset / 8) as usize] |= 1 << (offset % 8);
        }
        head::write_bytes(out, &bits)?;
    } else {
        out.write_all(&[0xf4])?;
        head::write_head(out, head::ARRAY, group.ordinals.len() as u64 - 1)?;
        for pair in group.ordinals.windows(2) {
            if let [before, after] = pair {
                write_uint(out, after - before)?;
            }
        }
    }
    Ok(())
}

fn source_index_payload(index: &SourceIndex) -> Result<Vec<u8>, SegmentWriteError> {
    let mut out = Buffer::default();
    head::write_head(&mut out, head::ARRAY, index.groups.len() as u64)?;
    for entry in &index.groups {
        group(&mut out, entry)?;
    }
    Ok(out.0)
}

fn failure(failure: &Working) -> SegmentWriteError {
    match *failure {
        Working::Malformed(error) => SegmentWriteError::Summary(error),
        // A registry three frame has no code a later registry holds.
        Working::Later(offset) => {
            SegmentWriteError::Summary(WireError::new(MalformedReason::UnregisteredValue, offset))
        }
    }
}

impl<W: Write> SegmentWriter<W> {
    /// Append a `string_index` frame (P5-23d).
    ///
    /// The frame is ordinary, noncritical and non-transparent, stored plainly
    /// and contributes nothing to the fold. Indexes of one segment are in
    /// strictly increasing order of target position, then member. The writer
    /// judges the frame with the admission a reader applies to the same bytes.
    /// The caller names the occurrence and builds the filter from its bytes;
    /// the writer does not read the target. An index discloses the keys of
    /// its unit and permits tests of guessed bytes.
    ///
    /// # Errors
    /// Returns [`SegmentWriteError::Summary`] for a frame a
    /// reader refuses at admission and a sink or allocation error otherwise.
    /// An admission refusal leaves the index order unchanged and the writer
    /// usable. It may flush pending term definitions before checking the
    /// index. The refused index frame itself is not written.
    pub fn add_string_index(&mut self, index: &StringIndex) -> Result<Digest, SegmentWriteError> {
        self.ensure_open()?;
        self.flush_pending_terms()?;
        let payload = string_index_payload(&index.filter)?;
        let content = string_index_content(index)?;
        let mut state = self.summaries;
        summary::check_string_index(Fields::new(&content), &payload, REGISTRY, &mut state)
            .map_err(|error| failure(&error))?;
        let identifier = self.append_plain(FrameType::StringIndex, &payload, &content)?;
        self.summaries = state;
        Ok(identifier)
    }

    /// Append a `source_index` frame (P5-23g).
    ///
    /// The frame is ordinary, noncritical and non-transparent, stored plainly
    /// and contributes nothing to the fold. Intervals of one family are
    /// disjoint and increasing and cover only frames before the index. Each
    /// group is written as a difference list unless a bitmap is strictly
    /// shorter. The writer judges the frame with the admission a reader
    /// applies to the same bytes and does not derive the groups from the
    /// records they cover.
    ///
    /// # Errors
    /// As [`Self::add_string_index`].
    pub fn add_source_index(&mut self, index: &SourceIndex) -> Result<Digest, SegmentWriteError> {
        self.ensure_open()?;
        self.flush_pending_terms()?;
        let payload = source_index_payload(index)?;
        let mut content = Vec::new();
        content.try_reserve_exact(40).map_err(io::Error::other)?;
        content.push(0x85);
        write_uint(&mut content, index.family as u64)?;
        write_uint(&mut content, 1)?;
        write_uint(&mut content, index.law as u64)?;
        write_uint(&mut content, index.first_frame)?;
        write_uint(&mut content, index.frame_count)?;
        let position = self.range.count().get() - 1;
        let mut state = self.summaries;
        summary::check_source_index(
            Fields::new(&content),
            &payload,
            position,
            REGISTRY,
            &mut state,
        )
        .map_err(|error| failure(&error))?;
        let identifier = self.append_plain(FrameType::SourceIndex, &payload, &content)?;
        self.summaries = state;
        Ok(identifier)
    }

    fn append_plain(
        &mut self,
        frame_type: FrameType,
        payload: &[u8],
        content: &[u8],
    ) -> Result<Digest, SegmentWriteError> {
        self.check_distribution_size(
            frame_type,
            crate::v2::FrameField::DecodedLength,
            payload.len() as u64,
        )?;
        self.append_stored(
            frame_type,
            core::iter::once(payload),
            payload.len() as u64,
            &payload_digest(payload),
            StoredForm::Plain,
            |output| output.write_all(content),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v2::LiteralValue;
    use crate::v2::forward::{Event, FrameFold, Stream};
    use crate::v2::summary::{SummaryClaim, TermKey};
    use crate::v2::writer::rdf::{Definition, Form, RdfFrameSink};
    use crate::v2::writer::summary::{Membership, SegmentSummary, SummaryBound, ValueRange};
    use crate::v2::{
        FrameRecordFinding, ReadCapacity, ReadGraph, Row, RowOrder, Term, TermOrder, read,
    };
    use purrdf_hash::sha2::Sha256;

    const S: &str = "https://example.org/s";
    const P: &str = "https://example.org/p";
    const DATATYPE: &str = "https://example.org/datatype";

    /// The key of the tuple of a text and byte strings.
    fn framed(tag: &str, parts: &[&[u8]]) -> Vec<u8> {
        let mut out = Vec::new();
        head::write_head(&mut out, head::ARRAY, 1 + parts.len() as u64).unwrap();
        head::write_text(&mut out, tag).unwrap();
        for part in parts {
            head::write_bytes(&mut out, part).unwrap();
        }
        Sha256::digest(&out).to_vec()
    }

    /// The residual key of the families that hash a tuple.
    fn residual() -> Vec<u8> {
        Sha256::digest(&[0x80]).to_vec()
    }

    fn digest(iri: &str) -> [u8; 32] {
        TermKey::Iri(iri).digest()
    }

    /// A segment of the IRIs `s`, `p` and a datatype, a tag 5 definition and
    /// a tag 7 definition, and a quads frame at ordinary position `rows`
    /// with one row that uses the tag 5 definition and one that does not.
    struct Segment {
        writer: SegmentWriter<Vec<u8>>,
        terms: u64,
        rows: u64,
    }

    fn segment() -> Segment {
        let mut writer = SegmentWriter::new(Vec::new()).unwrap();
        let lexical = writer.add_value(b"a lexical form held by a value").unwrap();
        let octets = writer.add_value(b"octets held by a value").unwrap();
        let terms = writer.range.count().get() - 1;
        writer
            .write_term_batch(
                &[
                    Definition::Iri(S),
                    Definition::Iri(P),
                    Definition::Iri(DATATYPE),
                    Definition::LiteralRef(lexical, Form::Typed(2)),
                    Definition::ValueRef(octets),
                ],
                0,
                TermOrder::Arrival,
                1,
            )
            .unwrap();
        let rows = writer.range.count().get() - 1;
        writer
            .write_row_batch(
                FrameType::Quads,
                &[Row::Quad([0, 1, 3], None), Row::Quad([0, 1, 2], None)],
                RowOrder::Unordered,
            )
            .unwrap();
        Segment {
            writer,
            terms,
            rows,
        }
    }

    fn group(key: Vec<u8>, position: u64, ordinals: &[u64]) -> PostingGroup {
        PostingGroup {
            key,
            position,
            ordinals: ordinals.to_vec(),
        }
    }

    fn indexed_segment(
        mut segment: Segment,
        family: SourceIndexFamily,
        mut groups: Vec<PostingGroup>,
    ) -> Vec<u8> {
        groups.sort_by(|a, b| (&a.key, a.position).cmp(&(&b.key, b.position)));
        let index = SourceIndex {
            family,
            law: SummaryLaw::Candidate,
            first_frame: segment.terms,
            frame_count: segment.rows + 1 - segment.terms,
            groups,
        };
        segment.writer.add_source_index(&index).unwrap();
        segment.writer.add_commit().unwrap();
        segment.writer.into_inner()
    }

    /// The whole read finding and forward claim of the source index.
    fn source_claim(file: &[u8]) -> (bool, Option<SummaryClaim>) {
        let ReadGraph::Second(graph) = read(file, ReadCapacity::default()).unwrap() else {
            panic!("a generation 2 file")
        };
        let wire = graph
            .frame_wire
            .iter()
            .find(|wire| wire.frame_type == Some(26))
            .unwrap();
        let failed = graph
            .frame_content_findings(wire.segment, wire.position)
            .unwrap()
            .any(|finding| finding == FrameRecordFinding::SourceIndex);
        let mut claim = None;
        Stream::new(ReadCapacity::default())
            .feed(file, |event| {
                if let Event::Fold(frame) = event
                    && frame.frame_type == Some(26)
                {
                    claim = frame.findings.index_claim;
                }
            })
            .unwrap();
        (failed, claim)
    }

    fn judged(
        segment: Segment,
        family: SourceIndexFamily,
        groups: Vec<PostingGroup>,
    ) -> (bool, Option<SummaryClaim>) {
        source_claim(&indexed_segment(segment, family, groups))
    }

    const VERIFIED: (bool, Option<SummaryClaim>) = (false, Some(SummaryClaim::Verified));
    const CONTRADICTED: (bool, Option<SummaryClaim>) = (true, Some(SummaryClaim::Contradicted));

    /// Protects P5-23g for the adjacency family: a row that uses a tag 5
    /// definition takes the residual key alone, and a row that does not
    /// keeps its three keys. A residual at another ordinal and no residual
    /// are false claims.
    #[test]
    fn a_row_using_a_by_reference_term_has_the_residual_key_alone() {
        let (s, p, o) = (digest(S), digest(P), digest(DATATYPE));
        let adjacency = SourceIndexFamily::Adjacency;
        let rows = segment().rows;
        let stated = |residual_at: Option<u64>| {
            let mut groups = vec![
                group(framed("out", &[&[], &p, &s]), rows, &[1]),
                group(framed("in", &[&[], &p, &o]), rows, &[1]),
                group(framed("pred", &[&[], &p]), rows, &[1]),
            ];
            if let Some(at) = residual_at {
                groups.push(group(residual(), rows, &[at]));
            }
            groups
        };
        assert_eq!(judged(segment(), adjacency, stated(Some(0))), VERIFIED);
        assert_eq!(judged(segment(), adjacency, stated(Some(1))), CONTRADICTED);
        assert_eq!(judged(segment(), adjacency, stated(None)), CONTRADICTED);
    }

    /// A graph-specific posting must never remove a matching annotation
    /// in another graph. A single graph can prove a predicate absent.
    #[test]
    fn statement_predicates_restrict_only_the_covered_graph() {
        use crate::cose::{SigningKeyRef, composite};
        use crate::v2::{
            CompositeSigning, HeldKey, ReadLimits, SignatureInputs, StatementPattern,
            StatementQuery, StatementQueryRead,
        };
        use core::num::NonZeroU64;

        let signer = composite::SigningKey::from_bytes(&[43; 64]).unwrap();
        let public = signer.verifying_key().to_bytes();
        let (s, p, o) = (digest(S), digest(P), digest(DATATYPE));
        for mixed in [false, true] {
            let mut writer = SegmentWriter::new(Vec::new()).unwrap();
            writer
                .write_term_batch(
                    &[
                        Definition::Iri(S),
                        Definition::Iri(P),
                        Definition::Iri(DATATYPE),
                        Definition::Triple([0, 1, 2]),
                    ],
                    0,
                    TermOrder::Arrival,
                    1,
                )
                .unwrap();
            writer
                .write_row_batch(
                    FrameType::ReifierBindings,
                    &[Row::ReifierBinding([0, 3], None)],
                    RowOrder::Unordered,
                )
                .unwrap();
            let mut rows = Vec::new();
            let mut groups = Vec::new();
            for (graph, key) in [(None, &[][..]), (Some(2), o.as_slice())]
                .into_iter()
                .take(1 + usize::from(mixed))
            {
                let ordinal = rows.len() as u64;
                rows.push(Row::Annotation([0, 1, 2], NonZeroU64::MIN, graph));
                for posting in [
                    framed("out", &[key, &p, &s]),
                    framed("in", &[key, &p, &o]),
                    framed("pred", &[key, &p]),
                ] {
                    groups.push(group(posting, 2, &[ordinal]));
                }
            }
            writer
                .write_row_batch(FrameType::Annotations, &rows, RowOrder::Unordered)
                .unwrap();
            groups.sort_unstable_by(|a, b| a.key.cmp(&b.key));
            writer
                .add_source_index(&SourceIndex {
                    family: SourceIndexFamily::Adjacency,
                    law: SummaryLaw::ExclusionAttested,
                    first_frame: 2,
                    frame_count: 1,
                    groups,
                })
                .unwrap();
            writer
                .add_signed_commit_with_mode(
                    &[SigningKeyRef::Composite(&signer)],
                    CompositeSigning::Deterministic,
                )
                .unwrap();
            let file = writer.into_inner();
            assert_eq!(source_claim(&file), VERIFIED);
            let ReadGraph::Second(graph) = read(&file, ReadCapacity::default()).unwrap() else {
                panic!("generation 2 expected")
            };
            let key_id = graph.signatures[0].checks[0].key_id;
            let trust = SignatureInputs::new(
                vec![key_id],
                vec![HeldKey {
                    key_id,
                    algorithm: 2,
                    public_key: &public,
                }],
            );
            let source =
                StatementQueryRead::read(&file, ReadLimits::default(), &trust, None, b"public")
                    .unwrap()
                    .unwrap();
            for (iri, found) in [(P, true), (DATATYPE, false)] {
                let query = StatementQuery {
                    operands: &graph.rdf,
                    pattern: StatementPattern {
                        annotation_predicate: Some(
                            graph.rdf.find_term(&Term::Iri(iri.into())).unwrap(),
                        ),
                        ..StatementPattern::default()
                    },
                    include_hidden: false,
                    payload_limit: u64::MAX,
                    location_limit: 2,
                };
                let indexed = source.select(query).unwrap();
                let exhaustive = source
                    .select(StatementQuery {
                        payload_limit: 0,
                        ..query
                    })
                    .unwrap();
                assert_eq!(indexed.rows(), exhaustive.rows());
                assert_eq!(indexed.rows().len(), if found { 1 + rows.len() } else { 0 });
                assert_eq!(indexed.restrictions().len(), usize::from(!mixed));
                assert_eq!(
                    indexed.examined_rows() < exhaustive.examined_rows(),
                    !mixed && !found
                );
            }
        }
    }

    /// Protects P5-23g for the dictionary family: a definition of tag 5 or 7
    /// takes the residual key alone and the other definitions keep their
    /// own. A residual that omits one of the two is a false claim.
    #[test]
    fn dictionary_source_keeps_by_reference_definitions_in_residual_locations() {
        use crate::v2::{
            DictionarySourceProbe, DictionarySourceRead, RdfFold, ReadLimits, SignatureInputs,
            SourceDecision, Term, TripleComponent,
        };

        let terms = segment().terms;
        let dictionary = SourceIndexFamily::Dictionary;
        let stated = |residual: &[u64]| {
            let mut groups: Vec<_> = [S, P, DATATYPE]
                .iter()
                .enumerate()
                .map(|(at, iri)| group(framed("def", &[&digest(iri)]), terms, &[at as u64]))
                .collect();
            groups.push(group(residual_key(), terms, residual));
            groups
        };
        fn residual_key() -> Vec<u8> {
            residual()
        }
        let file = indexed_segment(segment(), dictionary, stated(&[3, 4]));
        assert_eq!(source_claim(&file), VERIFIED);
        assert_eq!(judged(segment(), dictionary, stated(&[4])), CONTRADICTED);

        let audience = b"example";
        let sources = DictionarySourceRead::read(
            &file,
            ReadLimits::default(),
            &SignatureInputs::default(),
            None,
            audience,
        )
        .unwrap();
        let index = sources.indexes(audience).next().unwrap();
        let mut fold = RdfFold::default();
        let subject = fold.intern_term(Term::Iri(S.into())).unwrap();
        let datatype = fold.intern_term(Term::Iri(DATATYPE.into())).unwrap();
        let lexical = fold
            .intern_term(Term::Typed {
                lexical: "a lexical form held by a value".into(),
                datatype,
            })
            .unwrap();
        let lookup = |term, limit| {
            sources
                .select(
                    index,
                    audience,
                    &fold,
                    DictionarySourceProbe::Definition(term),
                    u64::MAX,
                    limit,
                )
                .unwrap()
        };
        let subject_hits = lookup(subject, 3);
        assert_eq!(subject_hits.decision, SourceDecision::Order);
        assert_eq!(subject_hits.locations, [[terms, 0], [terms, 3], [terms, 4]]);
        let lexical_hits = lookup(lexical, 2);
        assert_eq!(lexical_hits.decision, SourceDecision::Order);
        assert_eq!(lexical_hits.locations, [[terms, 3], [terms, 4]]);
        assert_eq!(lookup(subject, 2).decision, SourceDecision::Scan);
        let ancestors = sources
            .select_ancestors(
                index,
                audience,
                &fold,
                (TripleComponent::Object, lexical),
                u64::MAX,
                2,
            )
            .unwrap();
        assert_eq!(ancestors.decision, SourceDecision::Scan);
        assert_eq!(ancestors.locations, [] as [[u64; 2]; 0]);
    }

    /// Parent traversal keeps physical aliases while following their common
    /// term identity to the next level.
    #[test]
    fn dictionary_source_ancestors_keep_physical_parent_aliases() {
        use crate::v2::summary::component_source_key;
        use crate::v2::{
            DictionarySourceRead, RdfFold, ReadLimits, SignatureInputs, SourceDecision, Term,
            TripleComponent,
        };

        let mut writer = SegmentWriter::new(Vec::new()).unwrap();
        writer
            .write_term_batch(
                &[
                    Definition::Iri(S),
                    Definition::Iri(P),
                    Definition::Iri(DATATYPE),
                    Definition::Triple([0, 1, 2]),
                    Definition::Triple([0, 1, 2]),
                    Definition::Triple([0, 1, 3]),
                ],
                0,
                TermOrder::Arrival,
                1,
            )
            .unwrap();
        let (s, p, o) = (digest(S), digest(P), digest(DATATYPE));
        let parent = TermKey::Triple([s, p, o]).digest();
        let grandparent = TermKey::Triple([s, p, parent]).digest();
        let mut groups = vec![
            group(framed("def", &[&s]), 0, &[0]),
            group(framed("def", &[&p]), 0, &[1]),
            group(framed("def", &[&o]), 0, &[2]),
            group(framed("def", &[&parent]), 0, &[3, 4]),
            group(framed("def", &[&grandparent]), 0, &[5]),
            group(component_source_key(0, &s).to_vec(), 0, &[3, 4, 5]),
            group(component_source_key(1, &p).to_vec(), 0, &[3, 4, 5]),
            group(component_source_key(2, &o).to_vec(), 0, &[3, 4]),
            group(component_source_key(2, &parent).to_vec(), 0, &[5]),
        ];
        groups.sort_by(|a, b| a.key.cmp(&b.key));
        writer
            .add_source_index(&SourceIndex {
                family: SourceIndexFamily::Dictionary,
                law: SummaryLaw::Candidate,
                first_frame: 0,
                frame_count: 1,
                groups,
            })
            .unwrap();
        writer.add_commit().unwrap();
        let file = writer.into_inner();
        let audience = b"example";
        let read = DictionarySourceRead::read(
            &file,
            ReadLimits::default(),
            &SignatureInputs::default(),
            None,
            audience,
        )
        .unwrap();
        let index = read.indexes(audience).next().unwrap();
        let mut query = RdfFold::default();
        let leaf = query.intern_term(Term::Iri(DATATYPE.into())).unwrap();
        let plan = read
            .select_ancestors(
                index,
                audience,
                &query,
                (TripleComponent::Object, leaf),
                u64::MAX,
                3,
            )
            .unwrap();
        assert_eq!(plan.decision, SourceDecision::Order);
        assert_eq!(plan.locations, [[0, 3], [0, 4], [0, 5]]);
    }

    /// Protects P5-23g for the typed value family: only a tag 7 definition
    /// contributes, as 17 zero bytes. A tag 5 definition contributes
    /// nothing, so stating it is a false claim.
    #[test]
    fn typed_value_source_selection_preserves_the_tag_seven_residual() {
        use crate::v2::{
            ReadLimits, SignatureInputs, SourceDecision, TypedValue, TypedValueSourceRead,
        };

        let terms = segment().terms;
        let typed = SourceIndexFamily::TypedValue;
        let stated = |ordinal: u64| vec![group(vec![0; 17], terms, &[ordinal])];
        let file = indexed_segment(segment(), typed, stated(4));
        assert_eq!(source_claim(&file), VERIFIED);
        assert_eq!(judged(segment(), typed, stated(3)), CONTRADICTED);

        let audience = b"example";
        let sources = TypedValueSourceRead::read(
            &file,
            ReadLimits::default(),
            &SignatureInputs::default(),
            None,
            audience,
        )
        .unwrap();
        let index = sources.indexes(audience).next().unwrap();
        let octets = TypedValue::Octets(b"octets held by a value");
        let plan = sources
            .select(index, audience, [octets; 2], u64::MAX, 1)
            .unwrap();
        assert_eq!(
            (plan.decision, plan.locations),
            (SourceDecision::Order, vec![[terms, 4]])
        );
        let plan = sources
            .select(
                index,
                audience,
                [octets, TypedValue::Octets(b"other")],
                u64::MAX,
                1,
            )
            .unwrap();
        assert_eq!(plan.decision, SourceDecision::Scan);
        let plan = sources
            .select(index, audience, [octets; 2], u64::MAX, 0)
            .unwrap();
        assert_eq!(plan.decision, SourceDecision::Scan);
    }

    /// Protects P5-23b and P5-23c. An admitted tag 5 definition contradicts a
    /// range when named as its predicate or used as a matching quad's object.
    /// An undeclared tag 5 definition leaves the corresponding range unverified.
    /// The matching inline value verifies the range independently, even
    /// when a row with a different predicate has a missing object.
    #[test]
    fn range_distinguishes_admitted_and_unavailable_reference_terms() {
        use SummaryClaim::{Contradicted, Unverified, Verified};

        let mut writer = SegmentWriter::new(Vec::new()).unwrap();
        let text = "a lexical form held by a value";
        let lexical = writer.add_value(text.as_bytes()).unwrap();
        let zero = LiteralValue::Integer(0);
        let dense: Vec<_> = (1..=128).map(LiteralValue::Integer).collect();
        let mut definitions = vec![
            Definition::Iri(S),
            Definition::Iri(P),
            Definition::Iri(DATATYPE),
            Definition::LiteralRef(lexical, Form::Typed(2)),
            Definition::Value(&zero),
        ];
        definitions.extend(dense.iter().map(Definition::Value));
        let other_predicate = definitions.len() as u64;
        definitions.push(Definition::Iri("https://example.org/other-predicate"));
        let undeclared = definitions.len() as u64;
        definitions.push(Definition::LiteralRef(
            crate::v2::ValueName {
                length: lexical.length + 1,
                ..lexical
            },
            Form::Typed(2),
        ));
        writer
            .write_term_batch(&definitions, 0, TermOrder::Arrival, 1)
            .unwrap();
        let missing = definitions.len() as u64;
        let by_reference = Row::Quad([0, 1, 3], None);
        let inline = Row::Quad([0, 1, 4], None);
        let missing_match = Row::Quad([0, 1, missing], None);
        let missing_other = Row::Quad([0, other_predicate, missing], None);
        let missing_reference = Row::Quad([0, 1, undeclared], None);
        let cases: [(&[Row], u64); 8] = [
            (&[by_reference], 1),
            (&[inline], 1),
            (&[by_reference, missing_match], 1),
            (&[missing_match, by_reference], 1),
            (&[inline, missing_other], 1),
            (&[inline], 3),
            (&[inline], undeclared),
            (&[missing_reference], 1),
        ];
        let first = writer.range.count().get() - 1;
        for (rows, _) in cases {
            writer
                .write_row_batch(FrameType::Quads, rows, RowOrder::Unordered)
                .unwrap();
        }
        for (offset, (_, predicate)) in cases.into_iter().enumerate() {
            writer
                .add_summary(&SegmentSummary {
                    first_frame: first + offset as u64,
                    frame_count: 1,
                    value_range: Some(ValueRange {
                        law: SummaryLaw::Candidate,
                        predicate,
                        min: SummaryBound::Integer(0),
                        max: SummaryBound::Integer(0),
                    }),
                    membership: Some(Membership {
                        law: SummaryLaw::Candidate,
                        filter: summary::MembershipFilter::new(64, 1, [0; 8]).unwrap(),
                    }),
                })
                .unwrap();
        }
        writer.add_commit().unwrap();
        let file = writer.into_inner();
        let ReadGraph::Second(graph) = read(&file, ReadCapacity::default()).unwrap() else {
            panic!("a generation 2 file")
        };
        let by_reference_frame = graph
            .frame_wire
            .iter()
            .find(|frame| frame.frame_type == Some(FrameType::Quads as u64))
            .unwrap();
        assert_eq!(by_reference_frame.fold, FrameFold::Folded);
        assert!(
            graph
                .rdf
                .terms()
                .any(|term| { matches!(term, Term::Typed { lexical, .. } if lexical == text) })
        );
        let mut exact = ReadCapacity::default();
        exact.payload.decoded_bytes_per_read = graph
            .frame_wire
            .iter()
            .filter_map(|frame| frame.decoded_length)
            .sum();
        let ReadGraph::Second(graph) = read(&file, exact).unwrap() else {
            panic!("the generation 2 file fits the exact decoded limit")
        };
        let claims: Vec<_> = graph
            .summaries()
            .iter()
            .map(|evidence| [evidence.range_claim(), evidence.membership_claim()])
            .collect();
        let expected = [
            (Contradicted, Unverified),
            (Verified, Contradicted),
            (Unverified, Unverified),
            (Unverified, Unverified),
            (Verified, Unverified),
            (Contradicted, Contradicted),
            (Unverified, Contradicted),
            (Unverified, Unverified),
        ]
        .map(|(range, membership)| [Some(range), Some(membership)]);
        assert_eq!(claims, expected);
        let mut forward = Vec::new();
        Stream::new(exact)
            .feed(&file, |event| {
                if let Event::Fold(frame) = event
                    && frame.frame_type == Some(FrameType::Summary as u64)
                {
                    forward.push(frame.findings.summary_claims);
                }
            })
            .unwrap();
        assert_eq!(forward, expected);
    }
}
