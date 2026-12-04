// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Typed delivery of the whole-file fold in canonical dictionary order.

use std::io;

use crate::FastSet;
use crate::v2::fields::push;
use crate::v2::writer::{Dictionary, ReferenceRecords};
use crate::v2::{
    Binding, BlobEntry, Line, LiteralValue, RdfFold, RdfGraph, ReadGraph, ResolvedLeaf,
    SegmentWriteError, Suppression, Term, TermId, Visibility, WholeFileRead,
};

/// The readable content of a labelled whole-file fold, in delivery order.
///
/// The term handles still address the original fold. The order of the visible
/// members is the order of the complete lists with hidden members removed.
#[derive(Debug)]
pub struct OrderedContent<'graph, 'file> {
    graph: &'graph RdfGraph<'file>,
    places: Vec<Option<u64>>,
    lines: Vec<Line>,
    bindings: Vec<usize>,
    suppressions: Vec<usize>,
    values: Vec<usize>,
    graphs: Vec<Option<TermId>>,
}

impl<'file> WholeFileRead<'file, '_> {
    /// Deliver ordered content for an opened second-generation file.
    ///
    /// Returns no content for an unopened or first-generation file, or for
    /// an item refusal that prevented the whole-file fold.
    ///
    /// # Errors
    /// Returns a failure to plan the canonical order or to reserve storage.
    pub fn ordered_content(&self) -> Result<Option<OrderedContent<'_, 'file>>, SegmentWriteError> {
        match self {
            Self::Opened(file) => match &file.graph {
                ReadGraph::Second(graph) => graph.ordered_content(),
                ReadGraph::First(_) => Ok(None),
            },
            Self::Unopened(_) => Ok(None),
        }
    }
}

impl<'file> RdfGraph<'file> {
    /// Deliver the fold using the file labelling from this whole read.
    ///
    /// A labelling refusal selects source blank order. A successful labelling
    /// selects canonical positions even when held content withholds the digest.
    /// An item refusal prevents content delivery. Use the original graph
    /// from a read with labelling enabled.
    ///
    /// # Errors
    /// Returns a failure to plan the order, missing labelling evidence, or a
    /// storage reservation failure.
    pub fn ordered_content(&self) -> Result<Option<OrderedContent<'_, 'file>>, SegmentWriteError> {
        if self.item_refusal.is_some() {
            return Ok(None);
        }
        let report = self
            .read_labelling()
            .ok_or(SegmentWriteError::IncompleteFold)?;
        let labels = match &report.file {
            Ok(Some(labels)) => Some(labels),
            Err(_) => None,
            Ok(None) => return Ok(None),
        };
        let dictionary = Dictionary::for_delivery(self, labels)?;
        let lines = dictionary.ordered_lines(self)?;
        let references = ReferenceRecords::new(&self.references, |term| dictionary.id(term))?;
        let mut values = collect_indices(0..self.rdf.values().len())?;
        values.sort_unstable_by_key(|&index| {
            // Dictionary planning marks every VALUES literal before assigning its ID.
            dictionary
                .id(self.rdf.values()[index].0)
                .expect("a VALUES literal has an assigned ID")
        });
        let places = dictionary.into_places()?;
        let graphs = ordered_graphs(self, &lines, &places)?;
        Ok(Some(OrderedContent {
            graph: self,
            places,
            lines,
            bindings: collect_indices(references.binding_indices())?,
            suppressions: collect_indices(references.suppression_indices())?,
            values,
            graphs,
        }))
    }
}

impl<'graph, 'file> OrderedContent<'graph, 'file> {
    pub(in crate::v2) fn rdf(&self) -> &'graph RdfFold {
        &self.graph.rdf
    }

    /// List visible Files entries by their valid paths. Paths retain exact
    /// component octets. Entry and record ties use this delivery's term places,
    /// including when labelling was refused.
    ///
    /// # Errors
    /// Returns a storage failure or a missing term place in the dictionary.
    pub fn files_entries(&self) -> io::Result<Vec<crate::v2::FilesEntry<'graph>>> {
        crate::v2::profile::files::entries(self.graph, self)
    }

    /// The place of a term used by the fold, including terms used only in records.
    #[must_use]
    pub fn term_place(&self, term: TermId) -> Option<u64> {
        place(&self.places, term)
    }

    /// Resolve a term handle from this delivery.
    #[must_use]
    pub fn term(&self, id: TermId) -> Option<&'graph Term<'static>> {
        self.graph.rdf.term(id)
    }

    /// RDF lines, including hidden lines.
    #[must_use]
    pub fn lines(&self) -> &[Line] {
        &self.lines
    }

    /// The bindings of the fold, including hidden bindings.
    pub fn bindings(&self) -> impl ExactSizeIterator<Item = &'graph Binding<ResolvedLeaf>> + '_ {
        self.bindings
            .iter()
            .map(|&index| &self.graph.references.bindings[index])
    }

    /// The resolved entries of the suppression record.
    pub fn suppressions(
        &self,
    ) -> impl ExactSizeIterator<Item = &'graph Suppression<ResolvedLeaf>> + '_ {
        self.suppressions
            .iter()
            .map(|&index| &self.graph.references.suppressions[index].entry)
    }

    /// The blob set in qualified-name order, including hidden declarations.
    #[must_use]
    pub fn blobs(&self) -> &'graph [BlobEntry<'file>] {
        &self.graph.blob_set
    }

    /// The VALUES pairs in the order of their literals.
    pub fn values(&self) -> impl ExactSizeIterator<Item = &'graph (TermId, LiteralValue)> + '_ {
        self.values
            .iter()
            .map(|&index| &self.graph.rdf.values()[index])
    }

    /// The completeness of the delivered visible dataset.
    #[must_use]
    pub fn visibility(&self) -> Visibility {
        self.graph.visibility
    }

    /// Visible RDF lines in the same relative order as the full fold.
    pub fn visible_lines(&self) -> impl Iterator<Item = Line> + '_ {
        self.lines
            .iter()
            .copied()
            .filter(|&line| !self.graph.references.visible.hides_line(line))
    }

    /// Visible bindings in the same relative order as the full fold.
    pub fn visible_bindings(&self) -> impl Iterator<Item = &'graph Binding<ResolvedLeaf>> + '_ {
        self.bindings
            .iter()
            .copied()
            .filter(|&index| !self.graph.references.visible.hides_binding(index))
            .map(|index| &self.graph.references.bindings[index])
    }

    /// Visible blob declarations in the same relative order as the blob set.
    pub fn visible_blobs(&self) -> impl Iterator<Item = &'graph BlobEntry<'file>> + '_ {
        self.blobs()
            .iter()
            .filter(|blob| !self.graph.references.visible.hides_blob(&blob.name.digest))
    }

    /// Graphs carried by visible lines or declared by visible empty-graph lines.
    /// The default graph, represented by `None`, comes before named graphs.
    #[must_use]
    pub fn visible_graphs(&self) -> &[Option<TermId>] {
        &self.graphs
    }
}

fn collect_indices(indices: impl ExactSizeIterator<Item = usize>) -> io::Result<Vec<usize>> {
    let mut result = Vec::new();
    result
        .try_reserve_exact(indices.len())
        .map_err(io::Error::other)?;
    result.extend(indices);
    Ok(result)
}

fn place(places: &[Option<u64>], term: TermId) -> Option<u64> {
    places.get(term.index()).copied().flatten()
}

fn ordered_graphs(
    graph: &RdfGraph<'_>,
    lines: &[Line],
    places: &[Option<u64>],
) -> io::Result<Vec<Option<TermId>>> {
    let mut graphs = Vec::new();
    let mut seen = FastSet::default();
    for &line in lines {
        if graph.references.visible.hides_line(line) {
            continue;
        }
        let id = match line {
            Line::Quad(_, graph)
            | Line::ReifierBinding(_, graph)
            | Line::Annotation(_, _, graph) => graph,
            Line::EmptyGraph(graph) => Some(graph),
        };
        if !seen.contains(&id) {
            seen.try_reserve(1).map_err(io::Error::other)?;
            seen.insert(id);
            push(&mut graphs, id).map_err(io::Error::other)?;
        }
    }
    graphs.sort_unstable_by_key(|id| {
        id.map(|id| {
            // The dictionary includes every graph slot of the delivered lines.
            place(places, id).expect("a delivered graph has an assigned ID")
        })
    });
    Ok(graphs)
}
