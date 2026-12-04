// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Physical emission of a validated container export.

use std::io::{self, Write};

use crate::FastMap;
use crate::v2::profile::PropertyValues as _;
use crate::v2::{
    Binding, Line, RdfFold, ReferenceFold, Referent, ResolvedLeaf, Term, TermId, ValueName,
    fields::push,
    profile::container::facts::{Facts, Property},
};

use super::{Digest, ReferenceRecords, SegmentWriteError, SegmentWriter, rdf::RdfFrameSink};

mod archive;
pub use archive::{ContainerWriteError, append_container_export};

#[derive(Clone, Copy)]
enum BlobBody<'a> {
    Inline(&'a [u8]),
    External(ValueName),
}

/// One blob declaration and binding for an observation of the authored export.
///
/// Its optional transport label is independent of the observation's RDF
/// media-type octets. A declaration without a transport label preserves the
/// observation's octets, including octets that are not UTF-8.
#[derive(Clone, Copy)]
pub struct ContainerBlob<'a> {
    observation: TermId,
    body: BlobBody<'a>,
    media_type: Option<&'a str>,
}

impl std::fmt::Debug for ContainerBlob<'_> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut debug = formatter.debug_struct("ContainerBlob");
        debug
            .field("observation", &self.observation)
            .field("media_type", &self.media_type);
        match self.body {
            BlobBody::Inline(bytes) => debug.field("inline_length", &bytes.len()),
            BlobBody::External(name) => debug.field("external_name", &name),
        };
        debug.finish()
    }
}

impl<'a> ContainerBlob<'a> {
    /// Bind inline bytes to an observation handle from the authored fold.
    #[must_use]
    pub const fn inline(observation: TermId, bytes: &'a [u8], media_type: Option<&'a str>) -> Self {
        Self {
            observation,
            body: BlobBody::Inline(bytes),
            media_type,
        }
    }

    /// Bind an external blob name to an observation handle from the authored fold.
    #[must_use]
    pub const fn external(
        observation: TermId,
        name: ValueName,
        media_type: Option<&'a str>,
    ) -> Self {
        Self {
            observation,
            body: BlobBody::External(name),
            media_type,
        }
    }
}

struct Observation<'a> {
    id: TermId,
    rows: Vec<Line>,
    graph: Vec<Line>,
    blob: Option<ContainerBlob<'a>>,
}

struct PreparedExport<'a> {
    fold: RdfFold,
    id: TermId,
    observations: Vec<Observation<'a>>,
    export_rows: Vec<Line>,
}

/// The commits emitted by a successful append.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct ContainerExportCommits {
    /// The effective identifier bound to the export node as its state.
    pub state: Digest,
    /// The effective identifier of the commit after the export metadata and binding.
    pub closing: Digest,
}

#[expect(
    clippy::result_large_err,
    reason = "retain the shared typed archive error without allocating on refusal"
)]
fn prepare<'a>(
    fold: RdfFold,
    id: TermId,
    blobs: &[ContainerBlob<'a>],
) -> Result<PreparedExport<'a>, ContainerWriteError> {
    let facts = Facts::authoring(&fold)?;
    if !matches!(fold.term(id), Some(Term::Iri(_)))
        || !facts
            .subjects
            .get(&id)
            .is_some_and(|subject| subject.export)
        || facts
            .subjects
            .iter()
            .any(|(term, subject)| *term != id && subject.export)
    {
        return Err(ContainerWriteError::Export(id));
    }
    let mut ordered = Vec::new();
    for (&term, subject) in facts
        .subjects
        .iter()
        .filter(|(_, subject)| subject.observation)
    {
        let Some(Term::Iri(resource)) = subject
            .properties
            .one(Property::Resource)
            .and_then(|resource| fold.term(resource))
        else {
            return Err(ContainerWriteError::Observation(term));
        };
        if subject.properties.one(Property::Export) != Some(id)
            || subject.properties.count(Property::Graph) > 1
        {
            return Err(ContainerWriteError::Observation(term));
        }
        push(
            &mut ordered,
            (
                term,
                resource.as_bytes(),
                subject.properties.one(Property::Graph),
            ),
        )?;
    }
    ordered.sort_unstable_by(|left, right| left.1.cmp(right.1));
    if let Some(pair) = ordered.windows(2).find(|pair| pair[0].1 == pair[1].1) {
        return Err(ContainerWriteError::DuplicateResource {
            first: pair[0].0,
            second: pair[1].0,
        });
    }

    let mut observations = Vec::new();
    let mut positions = FastMap::default();
    let mut graphs = FastMap::default();
    observations.try_reserve(ordered.len())?;
    positions.try_reserve(ordered.len())?;
    graphs.try_reserve(ordered.len())?;
    for (position, (term, _, graph)) in ordered.into_iter().enumerate() {
        positions.insert(term, position);
        if let Some(graph) = graph
            && graphs.insert(graph, position).is_some()
        {
            return Err(ContainerWriteError::SharedGraph(graph));
        }
        observations.push(Observation {
            id: term,
            rows: Vec::new(),
            graph: Vec::new(),
            blob: None,
        });
    }

    let tail = observations.len();
    let owner = |term| {
        if term == id {
            Some(tail)
        } else {
            positions.get(&term).copied()
        }
    };
    let reifies = |triple| match fold.term(triple) {
        Some(Term::Triple([subject, _, _])) => owner(*subject),
        _ => None,
    };
    let mut reifiers = FastMap::<TermId, usize>::default();
    for line in fold.lines() {
        if let Line::ReifierBinding([reifier, triple], None) = line {
            let position = reifies(triple).ok_or(ContainerWriteError::Unowned(line))?;
            reifiers.try_reserve(1)?;
            let earlier = reifiers.entry(reifier).or_insert(position);
            *earlier = (*earlier).min(position);
        }
    }
    let mut export_rows = Vec::new();
    for line in fold.lines() {
        let default_owner = match line {
            Line::Quad([subject, _, _], None) => owner(subject),
            Line::ReifierBinding([_, triple], None) => reifies(triple),
            Line::Annotation([reifier, _, _], _, None) => reifiers.get(&reifier).copied(),
            Line::Quad(_, Some(graph))
            | Line::ReifierBinding(_, Some(graph))
            | Line::Annotation(_, _, Some(graph))
            | Line::EmptyGraph(graph) => {
                let position = *graphs
                    .get(&graph)
                    .ok_or(ContainerWriteError::Unowned(line))?;
                push(&mut observations[position].graph, line)?;
                continue;
            }
        }
        .ok_or(ContainerWriteError::Unowned(line))?;
        if default_owner == tail {
            push(&mut export_rows, line)?;
        } else {
            push(&mut observations[default_owner].rows, line)?;
        }
    }
    for (&graph, &position) in &graphs {
        if observations[position].graph.is_empty() {
            return Err(ContainerWriteError::MissingGraph(graph));
        }
    }
    for &blob in blobs {
        let observation = blob.observation;
        let position = *positions
            .get(&observation)
            .ok_or(ContainerWriteError::UnknownBlobObservation(observation))?;
        if observations[position].blob.replace(blob).is_some() {
            return Err(ContainerWriteError::DuplicateBlob(observation));
        }
    }
    Ok(PreparedExport {
        fold,
        id,
        observations,
        export_rows,
    })
}

fn write_export<W: Write>(
    export: &PreparedExport<'_>,
    mut writer: SegmentWriter<W>,
) -> Result<ContainerExportCommits, SegmentWriteError> {
    // Every row and binding uses the same dictionary. In particular, the
    // blank graph in an observation row is the name emitted in its graph rows.
    if export.fold.has_held_rows() || export.fold.annotation_width_exceeded() {
        return Err(SegmentWriteError::IncompleteFold);
    }
    writer.write_terms(&export.fold, 0)?;
    writer.term_base = export.fold.terms().len() as u128;
    for observation in &export.observations {
        writer.write_lines(|| observation.rows.iter().copied(), 0)?;
        writer.write_lines(|| observation.graph.iter().copied(), 0)?;
        if let Some(blob) = &observation.blob {
            let name = match blob.body {
                BlobBody::Inline(bytes) => writer.add_chunked_blob(bytes, blob.media_type)?,
                BlobBody::External(name) => {
                    writer.add_external_blob(name, blob.media_type)?;
                    name
                }
            };
            bind(&mut writer, observation.id, Referent::Blob(name.digest))?;
        }
    }
    let state = writer.add_commit()?;
    writer.write_lines(|| export.export_rows.iter().copied(), 0)?;
    bind(&mut writer, export.id, Referent::State(state))?;
    let closing = writer.add_commit()?;
    Ok(ContainerExportCommits { state, closing })
}

fn bind(
    writer: &mut SegmentWriter<impl Write>,
    id: TermId,
    referent: Referent,
) -> Result<(), SegmentWriteError> {
    let mut references = ReferenceFold::default();
    push(
        &mut references.bindings,
        Binding {
            term: ResolvedLeaf::Named(id),
            referent,
        },
    )
    .map_err(io::Error::other)?;
    ReferenceRecords::new(&references, |term| {
        u64::try_from(term.index()).map_err(|_| SegmentWriteError::DictionaryFull)
    })?
    .write(writer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v2::{
        ContainerCheck, FrameType, Header, Item, LiteralValue, Profile, ProfileCheck, ReadCapacity,
        ReadGraph, ReadLimits, TypedValue, read,
    };

    fn iri(fold: &mut RdfFold, iri: &str) -> TermId {
        fold.intern_term(Term::Iri(iri.into())).unwrap()
    }

    fn vocabulary(fold: &mut RdfFold, local: &str) -> TermId {
        iri(fold, &format!("https://w3id.org/gts/pf/container#{local}"))
    }

    fn authored_export<'a>(
        scope: &str,
        transport_media_type: Option<&'a str>,
    ) -> (RdfFold, TermId, [ContainerBlob<'a>; 1]) {
        let mut fold = RdfFold::default();
        let id = iri(&mut fold, &format!("https://example.org/{scope}/export"));
        let export_class = vocabulary(&mut fold, "Export");
        let root = iri(&mut fold, "https://example.org/0-root");
        let object = iri(&mut fold, "https://example.org/1-blob");
        let root_obs = iri(
            &mut fold,
            &format!("https://example.org/{scope}/observation/root"),
        );
        let blob_obs = iri(
            &mut fold,
            &format!("https://example.org/{scope}/observation/blob"),
        );
        let observation_class = vocabulary(&mut fold, "Observation");
        let type_ = iri(&mut fold, purrdf_iri::vocab::rdf::TYPE);
        let export = vocabulary(&mut fold, "export");
        let resource = vocabulary(&mut fold, "resource");
        let kind = vocabulary(&mut fold, "kind");
        let retrieved_at = vocabulary(&mut fold, "retrievedAt");
        let contains = vocabulary(&mut fold, "contains");
        let graph_property = vocabulary(&mut fold, "graph");
        let container = vocabulary(&mut fold, "ContainerResource");
        let non_rdf = vocabulary(&mut fold, "NonRdfResource");
        let media_type = vocabulary(&mut fold, "mediaType");
        let time = fold
            .intern_literal_value(TypedValue::Time {
                seconds: 0,
                nanoseconds: 0,
            })
            .unwrap();
        let media = fold
            .intern_literal_value(TypedValue::Octets(b"\xffx"))
            .unwrap();
        let truth = fold
            .intern_literal_value(TypedValue::Boolean(true))
            .unwrap();
        let graph = fold
            .intern_term(Term::Blank {
                segment: 0,
                label: b"graph".as_slice().into(),
            })
            .unwrap();
        let who = iri(&mut fold, "https://example.org/agent");
        let predicate = iri(&mut fold, "https://example.org/contains");
        let rows = |s, properties: &[(TermId, TermId)]| {
            properties
                .iter()
                .map(|&(p, o)| Line::Quad([s, p, o], None))
                .collect()
        };
        let export_rows = rows(
            id,
            &[
                (type_, export_class),
                (vocabulary(&mut fold, "root"), root),
                (vocabulary(&mut fold, "retrievedBy"), who),
                (vocabulary(&mut fold, "exportedAt"), time),
                (vocabulary(&mut fold, "complete"), truth),
            ],
        );
        let observations = vec![
            Observation {
                id: root_obs,
                rows: rows(
                    root_obs,
                    &[
                        (type_, observation_class),
                        (export, id),
                        (resource, root),
                        (kind, container),
                        (retrieved_at, time),
                        (contains, object),
                        (graph_property, graph),
                    ],
                ),
                graph: vec![Line::Quad([graph, predicate, object], Some(graph))],
                blob: None,
            },
            Observation {
                id: blob_obs,
                rows: rows(
                    blob_obs,
                    &[
                        (type_, observation_class),
                        (export, id),
                        (resource, object),
                        (kind, non_rdf),
                        (retrieved_at, time),
                        (media_type, media),
                    ],
                ),
                graph: Vec::new(),
                blob: Some(ContainerBlob::inline(
                    blob_obs,
                    b"archived",
                    transport_media_type,
                )),
            },
        ];
        let blob = [observations[1].blob.unwrap()];
        for observation in observations.into_iter().rev() {
            for line in observation.rows.into_iter().chain(observation.graph) {
                fold.add_line(line).unwrap();
            }
        }
        for line in export_rows {
            fold.add_line(line).unwrap();
        }
        (fold, id, blob)
    }

    #[test]
    fn named_export_state_contains_the_ordered_graph_and_blob_before_its_metadata() {
        let mut archive = Vec::new();
        let (fold, id, blob) = authored_export("first", None);
        let mut limits = ReadLimits::default();
        limits.second_generation.items = 1;
        assert!(matches!(
            append_container_export(&mut archive, fold, id, &blob, limits),
            Err(ContainerWriteError::History { .. })
        ));
        assert_eq!(archive, [] as [u8; 0]);

        let (fold, id, blob) = authored_export("first", None);
        let commits =
            append_container_export(&mut archive, fold, id, &blob, ReadLimits::default()).unwrap();
        let opener = Header::decode(Item::first(&archive).unwrap().unwrap()).unwrap();
        assert_eq!(opener.registry_version().get(), 1);
        assert_eq!(opener.profile().unwrap().get(), Profile::Container as u64);
        assert!(opener.canonical().is_none());
        let ReadGraph::Second(file) = read(&archive, ReadCapacity::default()).unwrap() else {
            panic!("expected generation 2 archive");
        };
        assert_eq!(file.profile_violations, []);
        let root = file
            .rdf
            .find_term(&Term::Iri(
                "https://example.org/first/observation/root".into(),
            ))
            .unwrap();
        let blob = file
            .rdf
            .find_term(&Term::Iri(
                "https://example.org/first/observation/blob".into(),
            ))
            .unwrap();
        let root_position = file
            .rdf
            .lines()
            .position(|line| matches!(line, Line::Quad([s, _, _], None) if s == root))
            .unwrap();
        let graph_position = file
            .rdf
            .lines()
            .position(|line| matches!(line, Line::Quad(_, Some(_))))
            .unwrap();
        let blob_position = file
            .rdf
            .lines()
            .position(|line| matches!(line, Line::Quad([s, _, _], None) if s == blob))
            .unwrap();
        assert!(root_position < graph_position && graph_position < blob_position);
        assert_eq!(
            file.frame_wire
                .iter()
                .map(|frame| frame.frame_type.unwrap())
                .collect::<Vec<_>>(),
            [
                FrameType::Terms,
                FrameType::Quads,
                FrameType::Quads,
                FrameType::Quads,
                FrameType::Blob,
                FrameType::Bindings,
                FrameType::Commit,
                FrameType::Quads,
                FrameType::Bindings,
                FrameType::Commit,
            ]
            .map(|kind| kind as u64)
        );
        let state = file.read_state(&commits.state).unwrap().unwrap();
        assert!(
            state
                .rdf
                .lines()
                .any(|line| matches!(line, Line::Quad(_, Some(_))))
        );
        assert!(
            state.rdf.values().iter().any(
                |(_, value)| matches!(value, LiteralValue::Octets(octets) if octets == b"\xffx")
            )
        );
        assert_eq!(state.blob_set.len(), 1);
        assert_eq!(
            state.blob_set[0].media_types,
            [] as [std::borrow::Cow<'_, str>; 0]
        );
        assert!(
            state
                .references
                .bindings
                .iter()
                .all(|b| matches!(b.referent, Referent::Blob(_)))
        );
        let closed = file.read_state(&commits.closing).unwrap().unwrap();
        assert!(
            closed
                .references
                .bindings
                .iter()
                .any(|b| b.referent == Referent::State(commits.state))
        );
    }

    #[test]
    fn incompatible_blob_update_leaves_prefix_unchanged_and_append_uses_its_own_registry() {
        let (fold, id, blob) = authored_export("first", None);
        let mut archive = Vec::new();
        let writer = SegmentWriter::open_registry(
            &mut archive,
            2,
            None,
            None,
            Some(Profile::Container),
            None,
        )
        .unwrap();
        write_export(&prepare(fold, id, &blob).unwrap(), writer).unwrap();
        let opener = Header::decode(Item::first(&archive).unwrap().unwrap()).unwrap();
        assert_eq!(opener.registry_version().get(), 2);
        let prefix = archive.clone();

        let (fold, id, blob) = authored_export("second", Some("application/octet-stream"));
        let refusal = append_container_export(&mut archive, fold, id, &blob, ReadLimits::default());
        assert!(matches!(refusal, Err(ContainerWriteError::Profile(finding))
            if finding.check == ProfileCheck::Container(ContainerCheck::BlobLate)));
        assert_eq!(archive, prefix);

        let (fold, id, blob) = authored_export("second", None);
        let commits =
            append_container_export(&mut archive, fold, id, &blob, ReadLimits::default()).unwrap();
        assert_eq!(&archive[..prefix.len()], prefix.as_slice());
        let opener =
            Header::decode(Item::first(&archive[prefix.len()..]).unwrap().unwrap()).unwrap();
        assert_eq!(opener.registry_version().get(), 1);

        let ReadGraph::Second(file) = read(&archive, ReadCapacity::default()).unwrap() else {
            panic!("expected generation 2 archive");
        };
        assert_eq!(file.profile_violations, []);
        let state = file.read_state(&commits.state).unwrap().unwrap();
        let closing = file.read_state(&commits.closing).unwrap().unwrap();
        assert!(
            state
                .references
                .bindings
                .iter()
                .all(|binding| !matches!(binding.referent, Referent::State(_)))
        );
        assert!(
            closing
                .references
                .bindings
                .iter()
                .any(|binding| binding.referent == Referent::State(commits.state))
        );
        let lookup = |iri: &str| file.rdf.find_term(&Term::Iri(iri.into())).unwrap();
        let first = lookup("https://example.org/first/export");
        let second = lookup("https://example.org/second/export");
        let previous = lookup(Property::PreviousExport.iri());
        assert!(
            file.rdf
                .contains_line(Line::Quad([second, previous, first], None))
        );
        let graph_segments = file
            .rdf
            .lines()
            .filter_map(|line| {
                let Line::Quad(_, Some(graph)) = line else {
                    return None;
                };
                let Some(Term::Blank { segment, .. }) = file.rdf.term(graph) else {
                    return None;
                };
                Some(*segment)
            })
            .collect::<Vec<_>>();
        assert_eq!(graph_segments, [0, 1]);
    }
}
