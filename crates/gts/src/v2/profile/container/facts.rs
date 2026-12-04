// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! One index of the archive's visible typed dataset.

use std::collections::TryReserveError;

use purrdf_lex::walk::WorkList;

use crate::v2::{
    Line, LiteralValue, OrderedContent, RdfFold, RdfGraph, Referent, ResolvedLeaf, Term, TermId,
    fields::push,
};
use crate::{FastMap, FastSet};

macro_rules! iri {
    ($local:literal) => {
        concat!("https://w3id.org/gts/pf/container#", $local)
    };
}

macro_rules! properties {
    ($($variant:ident => $local:literal),+ $(,)?) => {
        #[derive(Clone, Copy, PartialEq, Eq)]
        pub(in crate::v2) enum Property { $($variant),+ }

        impl Property {
            pub(in crate::v2) const fn iri(self) -> &'static str {
                match self {
                    $(Self::$variant => iri!($local),)+
                }
            }

            fn recognize(value: &str) -> Option<Self> {
                match value {
                    $(iri!($local) => Some(Self::$variant),)+
                    _ => None,
                }
            }
        }
    };
}

properties! {
    PreviousExport => "previousExport",
    Root => "root",
    RetrievedBy => "retrievedBy",
    ExportedAt => "exportedAt",
    Complete => "complete",
    Export => "export",
    Resource => "resource",
    RetrievedIri => "retrievedIri",
    Kind => "kind",
    RetrievedAt => "retrievedAt",
    LastModified => "lastModified",
    MediaType => "mediaType",
    EntityTag => "entityTag",
    Graph => "graph",
    Status => "status",
    AuxiliaryFor => "auxiliaryFor",
    RelationType => "relationType",
    Contains => "contains",
    Parent => "parent",
    ManagedPredicate => "managedPredicate",
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Rdf,
    NonRdf,
    Container,
    Unreadable,
    Absent,
}

impl Kind {
    pub(super) fn recognize(value: &str) -> Option<Self> {
        match value {
            iri!("RdfResource") => Some(Self::Rdf),
            iri!("NonRdfResource") => Some(Self::NonRdf),
            iri!("ContainerResource") => Some(Self::Container),
            iri!("Unreadable") => Some(Self::Unreadable),
            iri!("Absent") => Some(Self::Absent),
            _ => None,
        }
    }
}

#[derive(Default)]
pub(in crate::v2) struct Subject {
    pub(in crate::v2) export: bool,
    pub(in crate::v2) observation: bool,
    pub(super) properties: Vec<(Property, TermId)>,
    pub(super) binding: Binding,
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Binding {
    #[default]
    None,
    OneBlob,
    OneState([u8; crate::v2::DIGEST_LENGTH]),
    OneOther,
    Several,
}

impl Binding {
    fn observe(&mut self, referent: Referent) {
        *self = if *self == Self::None {
            match referent {
                Referent::Blob(_) => Self::OneBlob,
                Referent::State(digest) => Self::OneState(digest),
                _ => Self::OneOther,
            }
        } else {
            Self::Several
        };
    }
}

impl Subject {
    pub(in crate::v2) fn objects(&self, field: Property) -> impl Iterator<Item = TermId> + '_ {
        self.properties
            .iter()
            .filter_map(move |&(key, value)| (key == field).then_some(value))
    }

    pub(in crate::v2) fn one(&self, field: Property) -> Option<TermId> {
        let mut objects = self.objects(field);
        let first = objects.next()?;
        objects.next().is_none().then_some(first)
    }

    pub(in crate::v2) fn count(&self, field: Property) -> usize {
        self.objects(field).count()
    }
}

#[derive(Default)]
pub(super) struct BlankUse {
    first_graph: Option<TermId>,
    pub(super) multiple_graphs: bool,
    pub(super) other_default_use: bool,
    pub(super) graph_name_use: bool,
}

#[derive(Default)]
pub(in crate::v2) struct Facts<'a> {
    pub(in crate::v2) subjects: FastMap<TermId, Subject>,
    pub(super) values: FastMap<TermId, &'a LiteralValue>,
    pub(super) graphs: FastSet<TermId>,
    pub(super) named_blanks: FastSet<(TermId, TermId)>,
    pub(super) blanks: FastMap<TermId, BlankUse>,
    visited_triples: FastSet<(Option<TermId>, TermId)>,
}

impl<'a> Facts<'a> {
    /// Lists need only the classes and ordering properties in visible default-graph quads.
    pub(super) fn listing(order: &OrderedContent<'_, '_>) -> Result<Self, TryReserveError> {
        let mut result = Self::default();
        for line in order.visible_lines() {
            if let Line::Quad(terms, None) = line {
                result.observe_property(order.rdf(), terms, |field| {
                    matches!(
                        field,
                        Property::PreviousExport
                            | Property::Export
                            | Property::Resource
                            | Property::Contains
                            | Property::ManagedPredicate
                    )
                })?;
            }
        }
        Ok(result)
    }

    pub(super) fn read(file: &'a RdfGraph<'_>) -> Result<Self, TryReserveError> {
        let lines = file
            .rdf
            .lines()
            .filter(|&line| !file.references.visible.hides_line(line));
        let mut result = Self::index(&file.rdf, lines)?;
        for (position, binding) in file.references.bindings.iter().enumerate() {
            if file.references.visible.hides_binding(position) {
                continue;
            }
            if let ResolvedLeaf::Named(id) = binding.term
                && let Some(subject) = result.subjects.get_mut(&id)
            {
                subject.binding.observe(binding.referent);
            }
        }
        Ok(result)
    }

    /// Index the staged export with all of its authored lines.
    pub(in crate::v2) fn authoring(rdf: &'a RdfFold) -> Result<Self, TryReserveError> {
        Self::index(rdf, rdf.lines())
    }

    fn index(rdf: &'a RdfFold, lines: impl Iterator<Item = Line>) -> Result<Self, TryReserveError> {
        let mut result = Self::default();
        result.values.try_reserve(rdf.values().len())?;
        result
            .values
            .extend(rdf.values().iter().map(|(id, value)| (*id, value)));
        for line in lines {
            result.observe_line(rdf, line)?;
        }
        // Only observations can name a graph. The type statement and the
        // name statement can appear in either order in the fold.
        for subject in result
            .subjects
            .values()
            .filter(|subject| !subject.observation)
        {
            for object in subject.objects(Property::Graph) {
                if let Some(usage) = result.blanks.get_mut(&object) {
                    usage.other_default_use = true;
                }
            }
        }
        Ok(result)
    }

    fn observe_line(&mut self, rdf: &RdfFold, line: Line) -> Result<(), TryReserveError> {
        match line {
            Line::Quad(terms @ [_, _, object], graph) => {
                let mention = if graph.is_none()
                    && self.observe_property(rdf, terms, |_| true)? == Some(Property::Graph)
                    && matches!(rdf.term(object), Some(Term::Blank { .. }))
                {
                    slot(&mut self.blanks, object)?.graph_name_use = true;
                    Some(object)
                } else {
                    None
                };
                self.observe_graph(rdf, graph, terms, mention)
            }
            Line::ReifierBinding(terms, graph) => self.observe_graph(rdf, graph, terms, None),
            Line::Annotation(terms, _, graph) => self.observe_graph(rdf, graph, terms, None),
            Line::EmptyGraph(graph) => self.observe_graph(rdf, Some(graph), [], None),
        }
    }

    fn observe_property(
        &mut self,
        rdf: &RdfFold,
        [subject, predicate, object]: [TermId; 3],
        include: impl FnOnce(Property) -> bool,
    ) -> Result<Option<Property>, TryReserveError> {
        let Some(Term::Iri(iri)) = rdf.term(predicate) else {
            return Ok(None);
        };
        if iri == purrdf_iri::vocab::rdf::TYPE
            && let Some(Term::Iri(class)) = rdf.term(object)
        {
            match class.as_ref() {
                iri!("Export") => slot(&mut self.subjects, subject)?.export = true,
                iri!("Observation") => slot(&mut self.subjects, subject)?.observation = true,
                _ => {}
            }
        }
        let Some(field) = Property::recognize(iri).filter(|&field| include(field)) else {
            return Ok(None);
        };
        push(
            &mut slot(&mut self.subjects, subject)?.properties,
            (field, object),
        )?;
        Ok(Some(field))
    }

    fn observe_graph(
        &mut self,
        rdf: &RdfFold,
        graph: Option<TermId>,
        terms: impl IntoIterator<Item = TermId>,
        mention: Option<TermId>,
    ) -> Result<(), TryReserveError> {
        if let Some(name) = graph {
            remember(&mut self.graphs, name)?;
        }
        for term in terms.into_iter().chain(graph) {
            if mention != Some(term) {
                self.observe_blanks(rdf, graph, term)?;
            }
        }
        Ok(())
    }

    fn observe_blanks(
        &mut self,
        rdf: &RdfFold,
        graph: Option<TermId>,
        term: TermId,
    ) -> Result<(), TryReserveError> {
        let mut pending = WorkList::<TermId, 8>::with(term);
        while let Some(id) = pending.pop() {
            match rdf.term(id) {
                Some(Term::Blank { .. }) => {
                    let usage = slot(&mut self.blanks, id)?;
                    if let Some(graph) = graph {
                        usage.multiple_graphs |= *usage.first_graph.get_or_insert(graph) != graph;
                        remember(&mut self.named_blanks, (id, graph))?;
                    } else {
                        usage.other_default_use = true;
                    }
                }
                Some(Term::Triple(children)) => {
                    if remember(&mut self.visited_triples, (graph, id))? {
                        for &child in children {
                            pending.try_push(child)?;
                        }
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }
}

pub(super) fn slot<K: Eq + std::hash::Hash + Copy, V: Default>(
    map: &mut FastMap<K, V>,
    key: K,
) -> Result<&mut V, TryReserveError> {
    if !map.contains_key(&key) {
        map.try_reserve(1)?;
    }
    Ok(map.entry(key).or_default())
}

pub(super) fn remember<K: Eq + std::hash::Hash>(
    set: &mut FastSet<K>,
    key: K,
) -> Result<bool, TryReserveError> {
    if set.contains(&key) {
        return Ok(false);
    }
    set.try_reserve(1)?;
    Ok(set.insert(key))
}
