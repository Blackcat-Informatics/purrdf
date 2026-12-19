// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! PF-rollset checks over the visible default graph of the whole file.

use std::collections::TryReserveError;

use purrdf_iri::vocab::rdf;

use crate::v2::fields::push;
use crate::v2::roll_set::{CatalogueBinding, CatalogueMember};
use crate::v2::{FileEnd, Line, LiteralValue, Profile, RdfFold, RdfGraph, Term, TermId};
use crate::{FastMap, FastSet};

use super::{ProfileCheck, ProfileViolation, PropertyValues, slot};

const NS: &str = "https://w3id.org/gts/pf/rollset#";
pub(in crate::v2) const CATALOGUE: &str = "https://w3id.org/gts/pf/rollset#Catalogue";
pub(in crate::v2) const MEMBER: &str = "https://w3id.org/gts/pf/rollset#Member";

/// Structural check numbers of the rolled segment catalogue profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[repr(u8)]
#[non_exhaustive]
pub enum RollSetCheck {
    /// The unique catalogue lacks a single IRI ordering predicate or datatype.
    Catalogue = 1,
    /// A member lacks its link or one required value of the expected kind.
    Member = 2,
    /// A member ordinal is repeated or outside the member count.
    Ordinal = 3,
    /// A member has the wrong predecessor.
    Predecessor = 4,
    /// A member has the wrong content digest cardinality or kind for its binding.
    ContentDigest = 5,
    /// A bound lacks the catalogue's declared ordering datatype.
    OrderDatatype = 6,
}

impl RollSetCheck {
    const ALL: [Self; 6] = [
        Self::Catalogue,
        Self::Member,
        Self::Ordinal,
        Self::Predecessor,
        Self::ContentDigest,
        Self::OrderDatatype,
    ];
}

pub(super) fn evaluate(
    graph: &RdfGraph<'_>,
    findings: &mut Vec<ProfileViolation>,
) -> Result<(), TryReserveError> {
    let Some(reporting) = graph
        .profile_declarations
        .iter()
        .rev()
        .find(|entry| entry.profile == Profile::RollSet)
    else {
        return Ok(());
    };
    if graph.end == FileEnd::NotRead {
        return Ok(());
    }
    let counts = Facts::read(graph)?.checks()?;
    for (check, count) in RollSetCheck::ALL.into_iter().zip(counts) {
        if count != 0 {
            push(
                findings,
                ProfileViolation {
                    segment: reporting.segment,
                    check: ProfileCheck::RollSet(check),
                    position: None,
                    offset: None,
                    length: None,
                    count: Some(count as u64),
                },
            )?;
        }
    }
    Ok(())
}

macro_rules! properties {
    ($($property:ident => $local:literal),+ $(,)?) => {
        #[derive(Clone, Copy, PartialEq, Eq)]
        pub(in crate::v2) enum Property {
            $($property),+
        }

        impl Property {
            pub(in crate::v2) const fn iri(self) -> &'static str {
                match self {
                    $(Self::$property => concat!("https://w3id.org/gts/pf/rollset#", $local)),+
                }
            }

            fn from_iri(iri: &str) -> Option<Self> {
                Some(match iri.strip_prefix(NS)? {
                    $($local => Self::$property,)+
                    _ => return None,
                })
            }
        }
    };
}

properties! {
    OrderPredicate => "orderPredicate",
    OrderDatatype => "orderDatatype",
    Member => "member",
    Ordinal => "ordinal",
    Predecessor => "predecessor",
    Head => "head",
    FileDigest => "fileDigest",
    EntryCount => "entryCount",
    OrderMin => "orderMin",
    OrderMax => "orderMax",
    Binds => "binds",
    ContentDigest => "contentDigest",
}

#[derive(Default)]
struct Node {
    catalogue: bool,
    member: bool,
    properties: Vec<(Property, TermId)>,
    ordinal: Option<u64>,
}

struct Member<'a> {
    node: &'a Node,
    ordinal: u64,
    binding: CatalogueBinding,
    count: u64,
    head: TermId,
    file_digest: TermId,
    order: [TermId; 2],
}

#[derive(Debug)]
pub(in crate::v2) struct CatalogueIndex {
    pub(in crate::v2) node: TermId,
    pub(in crate::v2) order_predicate: TermId,
    pub(in crate::v2) order_datatype: TermId,
    pub(in crate::v2) members: Vec<CatalogueMember>,
}

/// Project the checked catalogue from its visible whole fold.
pub(in crate::v2) fn project(
    graph: &RdfGraph<'_>,
) -> Result<Option<CatalogueIndex>, TryReserveError> {
    let facts = Facts::read(graph)?;
    let Some((catalogue_id, catalogue, order_predicate, order_datatype)) = facts.catalogue() else {
        return Ok(None);
    };
    let mut members = Vec::new();
    members.try_reserve_exact(catalogue.properties.count(Property::Member))?;
    for (&id, node) in facts.nodes.iter().filter(|(_, node)| node.member) {
        let Some(member) = facts.member(node) else {
            return Ok(None);
        };
        push(
            &mut members,
            CatalogueMember {
                node: id,
                ordinal: member.ordinal,
                predecessor: node.properties.one(Property::Predecessor),
                head: member.head,
                file_digest: member.file_digest,
                entry_count: member.count,
                order: member.order,
                binding: member.binding,
                content_digest: node.properties.one(Property::ContentDigest),
            },
        )?;
    }
    members.sort_unstable_by_key(|member| member.ordinal);
    Ok(Some(CatalogueIndex {
        node: catalogue_id,
        order_predicate,
        order_datatype,
        members,
    }))
}

struct Facts<'a> {
    rdf: &'a RdfFold,
    nodes: FastMap<TermId, Node>,
    values: FastMap<TermId, &'a LiteralValue>,
}

impl<'a> Facts<'a> {
    fn read(graph: &'a RdfGraph<'_>) -> Result<Self, TryReserveError> {
        let rdf = &graph.rdf;
        let mut facts = Self {
            rdf,
            nodes: FastMap::default(),
            values: FastMap::default(),
        };
        facts.values.try_reserve(rdf.values().len())?;
        facts
            .values
            .extend(rdf.values().iter().map(|(id, value)| (*id, value)));
        for line in rdf.lines() {
            if let Line::Quad([subject, predicate, object], None) = line
                && !graph.references.visible.hides_line(line)
                && let Some(predicate) = facts.iri(predicate)
            {
                if predicate == rdf::TYPE {
                    match facts.iri(object) {
                        Some(CATALOGUE) => slot(&mut facts.nodes, subject)?.catalogue = true,
                        Some(MEMBER) => slot(&mut facts.nodes, subject)?.member = true,
                        _ => {}
                    }
                } else if let Some(property) = Property::from_iri(predicate) {
                    let node = slot(&mut facts.nodes, subject)?;
                    push(&mut node.properties, (property, object))?;
                }
            }
        }
        for node in facts.nodes.values_mut().filter(|node| node.member) {
            node.ordinal = node.properties.one(Property::Ordinal).and_then(|id| {
                match facts.values.get(&id)? {
                    LiteralValue::Unsigned(value) => Some(*value),
                    _ => None,
                }
            });
        }
        Ok(facts)
    }

    fn iri(&self, id: TermId) -> Option<&'a str> {
        match self.rdf.term(id)? {
            Term::Iri(text) => Some(text),
            _ => None,
        }
    }

    fn uint(&self, id: TermId) -> Option<u64> {
        match self.values.get(&id)? {
            LiteralValue::Unsigned(value) => Some(*value),
            _ => None,
        }
    }

    fn octets(&self, id: TermId) -> bool {
        matches!(self.values.get(&id), Some(LiteralValue::Octets(_)))
    }

    fn catalogue(&self) -> Option<(TermId, &Node, TermId, TermId)> {
        let mut catalogues = self.nodes.iter().filter(|(_, node)| node.catalogue);
        let (&id, catalogue) = catalogues.next()?;
        if catalogues.next().is_some() {
            return None;
        }
        let predicate = catalogue.properties.one(Property::OrderPredicate)?;
        self.iri(predicate)?;
        let datatype = catalogue.properties.one(Property::OrderDatatype)?;
        self.iri(datatype)?;
        Some((id, catalogue, predicate, datatype))
    }

    fn member<'b>(&self, node: &'b Node) -> Option<Member<'b>> {
        let props = &node.properties;
        let ordinal = node.ordinal?;
        let count = self.uint(props.one(Property::EntryCount)?)?;
        let head = props.one(Property::Head)?;
        let file_digest = props.one(Property::FileDigest)?;
        if !self.octets(head) || !self.octets(file_digest) {
            return None;
        }
        let order = [
            props.one(Property::OrderMin)?,
            props.one(Property::OrderMax)?,
        ];
        if !order.into_iter().all(|id| {
            matches!(
                self.rdf.term(id),
                Some(Term::Typed { .. } | Term::Language { .. })
            )
        }) {
            return None;
        }
        let binding = CatalogueBinding::from_iri(self.iri(props.one(Property::Binds)?)?)?;
        Some(Member {
            node,
            ordinal,
            binding,
            count,
            head,
            file_digest,
            order,
        })
    }

    fn checks(&self) -> Result<[usize; 6], TryReserveError> {
        let Some((_, catalogue, _, datatype)) = self.catalogue() else {
            return Ok([1, 0, 0, 0, 0, 0]);
        };
        let mut linked = FastSet::default();
        linked.try_reserve(catalogue.properties.count(Property::Member))?;
        linked.extend(catalogue.properties.objects(Property::Member));
        let declared = self.nodes.iter().filter(|(_, node)| node.member);
        let count = declared.clone().count();
        let mut members = Vec::new();
        let mut ordinals = FastMap::default();
        members.try_reserve_exact(count)?;
        ordinals.try_reserve(count)?;
        for (id, node) in declared {
            if linked.contains(id)
                && let Some(member) = self.member(node)
            {
                *ordinals.entry(member.ordinal).or_insert(0_usize) += 1;
                members.push(member);
            }
        }
        let mut failures = [0, count - members.len(), 0, 0, 0, 0];
        for member in members {
            let ordinal = member.ordinal;
            if ordinal == 0 || ordinal > count as u64 || ordinals.get(&ordinal) != Some(&1) {
                failures[RollSetCheck::Ordinal as usize - 1] += 1;
            } else if !self.predecessor(&member) {
                failures[RollSetCheck::Predecessor as usize - 1] += 1;
            } else if !self.content_digest(&member) {
                failures[RollSetCheck::ContentDigest as usize - 1] += 1;
            } else if !member.order.into_iter().all(|id| {
                matches!(self.rdf.term(id), Some(Term::Typed { datatype: actual, .. }) if *actual == datatype)
            }) {
                failures[RollSetCheck::OrderDatatype as usize - 1] += 1;
            }
        }
        Ok(failures)
    }

    fn predecessor(&self, member: &Member<'_>) -> bool {
        let props = &member.node.properties;
        if member.ordinal == 1 {
            return props.count(Property::Predecessor) == 0;
        }
        props
            .one(Property::Predecessor)
            .and_then(|id| self.nodes.get(&id))
            .filter(|node| node.member)
            .and_then(|node| node.ordinal)
            == Some(member.ordinal - 1)
    }

    fn content_digest(&self, member: &Member<'_>) -> bool {
        let props = &member.node.properties;
        if member.binding == CatalogueBinding::Content {
            props
                .one(Property::ContentDigest)
                .is_some_and(|id| self.octets(id))
        } else {
            props.count(Property::ContentDigest) == 0
        }
    }
}
