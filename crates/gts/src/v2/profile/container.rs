// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Structural checks of the declared container archive profile.

use std::collections::TryReserveError;

use crate::v2::profile::PropertyValues as _;
use crate::v2::{FileEnd, LiteralValue, Profile, RdfGraph, ReadError, Term, TermId, fields::push};
use crate::{FastMap, FastSet};

use super::{ProfileCheck, ProfileViolation};

pub(in crate::v2) mod facts;
mod late;
mod listing;

use facts::{Binding, Facts, Kind, Property, Subject, remember, slot};
pub use listing::ContainerListing;

macro_rules! checks {
    ($($(#[$meta:meta])* $name:ident = $code:literal, $label:literal);+ $(;)?) => {
        /// Structural check numbers of the container archive profile.
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
        #[repr(u8)]
        #[non_exhaustive]
        pub enum ContainerCheck { $($(#[$meta])* $name = $code),+ }

        impl ContainerCheck {
            /// The published label of this check.
            #[must_use]
            pub const fn label(self) -> &'static str {
                match self { $(Self::$name => $label),+ }
            }
        }
    };
}

checks! {
    /// An envelope or opened inner frame carries suppression.
    SuppressFrame = 1, "container_suppress_frame";
    /// An export lacks exactly one visible state binding.
    ExportState = 2, "container_export_state";
    /// The exports do not form a single chain.
    ExportChain = 3, "container_export_chain";
    /// An export has an invalid subject, property value or cardinality.
    ExportProperties = 4, "container_export_properties";
    /// An observation or a misplaced archive property is invalid.
    ObservationProperties = 5, "container_observation_properties";
    /// Separate observations name the same export and resource.
    ObservationDuplicate = 6, "container_observation_duplicate";
    /// An observation carries content its kind does not allow.
    KindContent = 7, "container_kind_content";
    /// More than one observation names a graph.
    GraphShared = 8, "container_graph_shared";
    /// No observation names a visible graph.
    GraphOrphan = 9, "container_graph_orphan";
    /// A resource graph shares a blank node with another scope.
    BlankShared = 10, "container_blank_shared";
    /// A live auxiliary observation names a non-live resource.
    DanglingAuxiliary = 11, "container_dangling_auxiliary";
    /// A live observation lists a member with no current observation.
    DanglingContainment = 12, "container_dangling_containment";
    /// A live resource is unreachable from the latest export roots.
    OutsideRoot = 13, "container_outside_root";
    /// A declaring segment also claims canonical form.
    CanonicalClaim = 14, "container_canonical_claim";
    /// An observation line was not included in its export state.
    ObservationLate = 15, "container_observation_late";
    /// A resource graph line was not included in its export state.
    GraphLate = 16, "container_graph_late";
    /// A blob binding or its declared bytes were not included in its export state.
    BlobLate = 17, "container_blob_late";
}

#[expect(
    clippy::result_large_err,
    reason = "preserve native replay failures without allocating on the refusal path"
)]
pub(super) fn evaluate(
    graph: &RdfGraph<'_>,
    findings: &mut Vec<ProfileViolation>,
    offset: usize,
) -> Result<(), ReadError> {
    let declarations = graph
        .profile_declarations
        .iter()
        .filter(|entry| entry.profile == Profile::Container);
    let Some(reporting) = declarations.clone().next_back().map(|entry| entry.segment) else {
        return Ok(());
    };
    let storage = |error: TryReserveError| ReadError {
        offset,
        failure: error.into(),
    };
    let mut emit = |segment, check, count| -> Result<(), TryReserveError> {
        if count != Some(0) {
            push(
                findings,
                ProfileViolation {
                    segment,
                    check: ProfileCheck::Container(check),
                    position: None,
                    offset: None,
                    length: None,
                    count,
                },
            )?;
        }
        Ok(())
    };
    emit(
        reporting,
        ContainerCheck::SuppressFrame,
        Some(graph.profile_suppressions),
    )
    .map_err(storage)?;
    for declaring in declarations.filter(|entry| entry.canonical_claimed) {
        emit(declaring.segment, ContainerCheck::CanonicalClaim, None).map_err(storage)?;
    }
    // A stopped whole read still knows which envelopes and headers it admitted.
    // It has no file fold against which to run the content checks.
    if graph.end == FileEnd::NotRead {
        return Ok(());
    }
    let facts = Facts::read(graph).map_err(storage)?;
    let counts = content_checks(graph, &facts).map_err(storage)?;
    let late_counts = late::checks(graph, &facts, offset)?;
    for (check, count) in counts.into_iter().chain(late_counts) {
        emit(reporting, check, Some(count as u64)).map_err(storage)?;
    }
    Ok(())
}

pub(in crate::v2) enum ArchiveTip {
    Empty,
    Latest(TermId),
    Undefined,
}

pub(in crate::v2) fn archive_tip(graph: &RdfGraph<'_>) -> Result<ArchiveTip, TryReserveError> {
    let facts = Facts::read(graph)?;
    let count = facts
        .subjects
        .values()
        .filter(|subject| subject.export)
        .count();
    if count == 0 {
        return Ok(ArchiveTip::Empty);
    }
    Ok(
        chain(&facts, count)?.map_or(ArchiveTip::Undefined, |order| {
            ArchiveTip::Latest(order.latest)
        }),
    )
}

fn content_checks(
    graph: &RdfGraph<'_>,
    facts: &Facts<'_>,
) -> Result<[(ContainerCheck, usize); 12], TryReserveError> {
    use ContainerCheck as C;

    let mut export_state = 0;
    let mut export_properties = 0;
    let mut observation_properties = 0;
    let mut kind_content = 0;
    for (&id, subject) in &facts.subjects {
        if subject.export {
            export_state += usize::from(!matches!(subject.binding, Binding::OneState(_)));
            export_properties += usize::from(
                !matches!(graph.rdf.term(id), Some(Term::Iri(_)))
                    || !properties_ok(graph, facts, subject, &EXPORT_PROPERTIES),
            );
        }
        observation_properties += usize::from(bad_observation(graph, facts, id, subject));
        if subject.observation
            && let Some(kind) = observation_kind(graph, subject)
        {
            kind_content += usize::from(!kind_content_ok(subject, kind));
        }
    }
    let export_count = facts
        .subjects
        .values()
        .filter(|subject| subject.export)
        .count();
    let order = chain(facts, export_count)?;
    let export_chain = if order.is_some() {
        0
    } else {
        export_count.max(1)
    };
    let observation_duplicate = duplicates(facts)?;
    let [graph_shared, graph_orphan, blank_shared] = graphs(facts)?;
    let [auxiliary, containment, outside] = if let Some(order) = order
        && export_properties == 0
        && observation_properties == 0
        && observation_duplicate == 0
    {
        current_checks(graph, facts, &order)?
    } else {
        [0; 3]
    };
    Ok([
        (C::ExportState, export_state),
        (C::ExportChain, export_chain),
        (C::ExportProperties, export_properties),
        (C::ObservationProperties, observation_properties),
        (C::ObservationDuplicate, observation_duplicate),
        (C::KindContent, kind_content),
        (C::GraphShared, graph_shared),
        (C::GraphOrphan, graph_orphan),
        (C::BlankShared, blank_shared),
        (C::DanglingAuxiliary, auxiliary),
        (C::DanglingContainment, containment),
        (C::OutsideRoot, outside),
    ])
}

#[derive(Clone, Copy)]
enum Range {
    Iri,
    Resource,
    Export,
    Kind,
    Time,
    Truth,
    Count,
    NonemptyOctets,
}

#[derive(Clone, Copy)]
enum Arity {
    One,
    Optional,
    Many,
}

type Rule = (Property, Range, Arity);
use Arity::{Many, One, Optional};
use Property as P;
use Range as R;

const EXPORT_PROPERTIES: [Rule; 5] = [
    (P::PreviousExport, R::Export, Optional),
    (P::Root, R::Iri, One),
    (P::RetrievedBy, R::Iri, One),
    (P::ExportedAt, R::Time, One),
    (P::Complete, R::Truth, One),
];

const OBSERVATION_PROPERTIES: [Rule; 15] = [
    (P::Export, R::Export, One),
    (P::Resource, R::Iri, One),
    (P::RetrievedIri, R::Iri, Optional),
    (P::Kind, R::Kind, One),
    (P::RetrievedAt, R::Time, One),
    (P::LastModified, R::Time, Optional),
    (P::MediaType, R::NonemptyOctets, Optional),
    (P::EntityTag, R::NonemptyOctets, Optional),
    (P::Graph, R::Resource, Optional),
    (P::Status, R::Count, Optional),
    (P::AuxiliaryFor, R::Iri, Optional),
    (P::RelationType, R::NonemptyOctets, Optional),
    (P::Contains, R::Iri, Many),
    (P::Parent, R::Iri, Optional),
    (P::ManagedPredicate, R::Iri, Many),
];

fn named_kind(file: &RdfGraph<'_>, term: TermId) -> Option<Kind> {
    let Term::Iri(iri) = file.rdf.term(term)? else {
        return None;
    };
    Kind::recognize(iri)
}

fn observation_kind(file: &RdfGraph<'_>, observation: &Subject) -> Option<Kind> {
    named_kind(file, observation.properties.one(P::Kind)?)
}

fn object_matches(file: &RdfGraph<'_>, facts: &Facts<'_>, id: TermId, range: Range) -> bool {
    match range {
        R::Iri => matches!(file.rdf.term(id), Some(Term::Iri(_))),
        R::Resource => matches!(file.rdf.term(id), Some(Term::Iri(_) | Term::Blank { .. })),
        R::Export => {
            matches!(file.rdf.term(id), Some(Term::Iri(_)))
                && facts
                    .subjects
                    .get(&id)
                    .is_some_and(|subject| subject.export)
        }
        R::Kind => named_kind(file, id).is_some(),
        R::Time => matches!(facts.values.get(&id), Some(LiteralValue::Time(..))),
        R::Truth => matches!(facts.values.get(&id), Some(LiteralValue::Boolean(_))),
        R::Count => matches!(facts.values.get(&id), Some(LiteralValue::Unsigned(_))),
        R::NonemptyOctets => {
            matches!(facts.values.get(&id), Some(LiteralValue::Octets(bytes)) if !bytes.is_empty())
        }
    }
}

fn properties_ok(
    file: &RdfGraph<'_>,
    facts: &Facts<'_>,
    subject: &Subject,
    rules: &[Rule],
) -> bool {
    rules.iter().all(|&(property, range, arity)| {
        let mut objects = subject.properties.objects(property);
        match arity {
            One => {
                objects
                    .next()
                    .is_some_and(|id| object_matches(file, facts, id, range))
                    && objects.next().is_none()
            }
            Optional => {
                objects
                    .next()
                    .is_none_or(|id| object_matches(file, facts, id, range))
                    && objects.next().is_none()
            }
            Many => objects.all(|id| object_matches(file, facts, id, range)),
        }
    })
}

fn bad_observation(file: &RdfGraph<'_>, facts: &Facts<'_>, id: TermId, subject: &Subject) -> bool {
    let misplaced = subject.properties.iter().any(|&(field, _)| {
        let export_field = subject.export && EXPORT_PROPERTIES.iter().any(|rule| rule.0 == field);
        let observation_field =
            subject.observation && OBSERVATION_PROPERTIES.iter().any(|rule| rule.0 == field);
        !(export_field || observation_field)
    });
    misplaced
        || subject.observation
            && (!object_matches(file, facts, id, R::Resource)
                || !properties_ok(file, facts, subject, &OBSERVATION_PROPERTIES)
                || subject.properties.count(P::RelationType)
                    != usize::from(subject.properties.count(P::AuxiliaryFor) != 0))
}

fn kind_content_ok(subject: &Subject, kind: Kind) -> bool {
    let graph = subject.properties.count(P::Graph);
    let status = subject.properties.count(P::Status);
    let contains = subject.properties.count(P::Contains);
    let media_type = subject.properties.count(P::MediaType);
    match kind {
        Kind::NonRdf => {
            graph == 0
                && status == 0
                && contains == 0
                && media_type != 0
                && subject.binding == Binding::OneBlob
        }
        _ if subject.binding != Binding::None => false,
        Kind::Rdf => graph == 1 && status == 0 && contains == 0,
        Kind::Container => graph <= 1 && status == 0,
        Kind::Unreadable => graph == 0 && status <= 1 && contains == 0,
        Kind::Absent => {
            graph == 0
                && status == 0
                && contains == 0
                && media_type == 0
                && subject.properties.count(P::EntityTag) == 0
                && subject.properties.count(P::LastModified) == 0
        }
    }
}

struct Order {
    latest: TermId,
    ranks: FastMap<TermId, usize>,
}

fn chain(facts: &Facts<'_>, count: usize) -> Result<Option<Order>, TryReserveError> {
    let mut first = None;
    let mut successors = FastMap::default();
    successors.try_reserve(count)?;
    for (&export, subject) in facts.subjects.iter().filter(|(_, subject)| subject.export) {
        match subject.properties.count(P::PreviousExport) {
            0 if first.is_none() => first = Some(export),
            1 => {
                let Some(previous) = subject.properties.one(P::PreviousExport) else {
                    return Ok(None);
                };
                if !facts
                    .subjects
                    .get(&previous)
                    .is_some_and(|subject| subject.export)
                    || successors.insert(previous, export).is_some()
                {
                    return Ok(None);
                }
            }
            _ => return Ok(None),
        }
    }
    let Some(mut latest) = first else {
        return Ok(None);
    };
    let mut ranks = FastMap::default();
    ranks.try_reserve(count)?;
    for rank in 0..count {
        ranks.insert(latest, rank);
        match successors.get(&latest) {
            Some(&next) => latest = next,
            None if rank + 1 == count => return Ok(Some(Order { latest, ranks })),
            None => return Ok(None),
        }
    }
    // The single successor walk exhausted the number of exports without an end.
    Ok(None)
}

fn duplicates(facts: &Facts<'_>) -> Result<usize, TryReserveError> {
    let mut pairs = FastMap::<(TermId, TermId), usize>::default();
    let mut count = 0;
    for subject in facts
        .subjects
        .values()
        .filter(|subject| subject.observation)
    {
        // A duplicate compares the observation's resource and export.
        // Other property failures do not make those values ambiguous.
        let (Some(resource), Some(export)) = (
            subject.properties.one(P::Resource),
            subject.properties.one(P::Export),
        ) else {
            continue;
        };
        let group = slot(&mut pairs, (resource, export))?;
        *group += 1;
        count += match *group {
            1 => 0,
            2 => 2,
            _ => 1,
        };
    }
    Ok(count)
}

#[derive(Default)]
struct Owner {
    observation: Option<TermId>,
    shared: bool,
}

fn graphs(facts: &Facts<'_>) -> Result<[usize; 3], TryReserveError> {
    let mut owners = FastMap::<TermId, Owner>::default();
    for (&id, subject) in facts
        .subjects
        .iter()
        .filter(|(_, subject)| subject.observation)
    {
        for graph in subject.properties.objects(P::Graph) {
            let owner = slot(&mut owners, graph)?;
            owner.shared |= *owner.observation.get_or_insert(id) != id;
        }
    }
    let shared = facts
        .subjects
        .values()
        .filter(|subject| {
            subject.observation
                && subject
                    .properties
                    .objects(P::Graph)
                    .any(|graph| owners[&graph].shared)
        })
        .count();
    let orphan = facts
        .graphs
        .iter()
        .filter(|graph| !owners.contains_key(*graph))
        .count();
    let mut blank_shared = FastSet::default();
    for &(blank, graph) in &facts.named_blanks {
        if !owners.contains_key(&graph) {
            continue;
        }
        let usage = &facts.blanks[&blank];
        let bad_mention = usage.graph_name_use && graph != blank;
        if usage.multiple_graphs || usage.other_default_use || bad_mention {
            remember(&mut blank_shared, blank)?;
        }
    }
    Ok([shared, orphan, blank_shared.len()])
}

struct Current<'a> {
    subject: &'a Subject,
    rank: usize,
    live: bool,
}

fn current_checks(
    graph: &RdfGraph<'_>,
    facts: &Facts<'_>,
    order: &Order,
) -> Result<[usize; 3], TryReserveError> {
    let mut current = FastMap::<TermId, Current<'_>>::default();
    for subject in facts
        .subjects
        .values()
        .filter(|subject| subject.observation)
    {
        let (Some(resource), Some(export), Some(kind)) = (
            subject.properties.one(P::Resource),
            subject.properties.one(P::Export),
            observation_kind(graph, subject),
        ) else {
            continue;
        };
        let Some(&rank) = order.ranks.get(&export) else {
            continue;
        };
        if current
            .get(&resource)
            .is_none_or(|previous| rank > previous.rank)
        {
            current.try_reserve(1)?;
            current.insert(
                resource,
                Current {
                    subject,
                    rank,
                    live: kind != Kind::Absent,
                },
            );
        }
    }
    let live = || current.iter().filter(|(_, entry)| entry.live);
    let auxiliary = live()
        .filter(|(_, entry)| {
            entry
                .subject
                .properties
                .one(P::AuxiliaryFor)
                .is_some_and(|target| current.get(&target).is_none_or(|other| !other.live))
        })
        .count();
    let containment = live()
        .filter(|(_, entry)| {
            entry
                .subject
                .properties
                .objects(P::Contains)
                .any(|target| !current.contains_key(&target))
        })
        .count();
    let outside = unreachable_live(facts, order, &current)?;
    Ok([auxiliary, containment, outside])
}

fn unreachable_live(
    facts: &Facts<'_>,
    order: &Order,
    current: &FastMap<TermId, Current<'_>>,
) -> Result<usize, TryReserveError> {
    let mut inward = FastMap::<TermId, Vec<TermId>>::default();
    for (&resource, entry) in current.iter().filter(|(_, entry)| entry.live) {
        for owner in entry
            .subject
            .properties
            .objects(P::Parent)
            .chain(entry.subject.properties.objects(P::AuxiliaryFor))
        {
            push(slot(&mut inward, owner)?, resource)?;
        }
    }
    let mut seen = FastSet::default();
    let mut pending = Vec::new();
    for root in facts.subjects[&order.latest].properties.objects(P::Root) {
        if remember(&mut seen, root)? {
            push(&mut pending, root)?;
        }
    }
    while let Some(resource) = pending.pop() {
        let listed = current
            .get(&resource)
            .into_iter()
            .flat_map(|entry| entry.subject.properties.objects(P::Contains));
        let inward = inward.get(&resource).into_iter().flatten().copied();
        for child in listed.chain(inward) {
            if current.get(&child).is_some_and(|entry| entry.live) && remember(&mut seen, child)? {
                push(&mut pending, child)?;
            }
        }
    }
    Ok(current
        .iter()
        .filter(|(id, entry)| entry.live && !seen.contains(id))
        .count())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v2::{Line, ReadCapacity, ReadGraph, read};

    #[test]
    fn malformed_optional_property_does_not_erase_a_shared_pair() {
        let input = include_bytes!(
            "../../../tests/fixtures/v2/PF-container/container-current-undefined-duplicate.bin"
        );
        let ReadGraph::Second(mut graph) = read(input, ReadCapacity::default()).unwrap() else {
            panic!("the frozen file is a container archive");
        };
        let property = graph
            .rdf
            .find_term(&Term::Iri(
                "https://w3id.org/gts/pf/container#resource".into(),
            ))
            .unwrap();
        let retrieved_iri = graph
            .rdf
            .intern_term(Term::Iri(
                "https://w3id.org/gts/pf/container#retrievedIri".into(),
            ))
            .unwrap();
        let (observation, original) = {
            let mut fixture_pairs = FastSet::default();
            let facts = Facts::read(&graph).unwrap();
            facts
                .subjects
                .iter()
                .find_map(|(&id, subject)| {
                    if !subject.observation {
                        return None;
                    }
                    let resource = subject.properties.one(P::Resource)?;
                    let export = subject.properties.one(P::Export)?;
                    (!fixture_pairs.insert((resource, export))).then_some((id, resource))
                })
                .expect("the fixture has a shared pair")
        };
        let alternate = graph
            .rdf
            .intern_term(Term::Iri("https://example.org/unshared-resource".into()))
            .unwrap();
        let non_iri = graph
            .rdf
            .intern_term(Term::Blank {
                segment: 0,
                label: (&b"invalid-retrieved-iri"[..]).into(),
            })
            .unwrap();
        let invalid = Line::Quad([observation, retrieved_iri, non_iri], None);
        graph.rdf.add_line(invalid).unwrap();
        let assess_overlap = |graph: &RdfGraph<'_>| {
            let mut emitted = Vec::new();
            evaluate(graph, &mut emitted, 0).unwrap();
            emitted
                .into_iter()
                .filter_map(|finding| match finding.check {
                    ProfileCheck::Container(
                        check @ (ContainerCheck::ObservationProperties
                        | ContainerCheck::ObservationDuplicate),
                    ) => Some((check, finding.count)),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        assert_eq!(
            assess_overlap(&graph),
            [
                (ContainerCheck::ObservationProperties, Some(1)),
                (ContainerCheck::ObservationDuplicate, Some(2))
            ],
        );

        let shared = Line::Quad([observation, property, original], None);
        graph.rdf.retain_visible_lines(|line| line != shared);
        graph
            .rdf
            .add_line(Line::Quad([observation, property, alternate], None))
            .unwrap();
        assert_eq!(
            assess_overlap(&graph),
            [(ContainerCheck::ObservationProperties, Some(1))],
        );

        graph.rdf.retain_visible_lines(|line| line != invalid);
        assert_eq!(assess_overlap(&graph), []);
    }
}
