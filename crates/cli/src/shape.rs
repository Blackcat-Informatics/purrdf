// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Aggregate shape figures for one RDF dataset.
//!
//! Count only over the interned view and the optional parse-only written-tag
//! census. Suppression is calculated before rendering so the JSON writer
//! receives fixed schema keys, bounded counts and static diagnostic names.

use std::collections::{TryReserveError, hash_map::Entry};
use std::convert::Infallible;
use std::hash::Hash;

use purrdf::xsd::XsdDatatype;
use purrdf_core::canonical_labelling::{Limit, Refusal, Scope, ViewError, label_view};
use purrdf_core::{
    CanonicalizationControl, DatasetView, FastMap, FastSet, PackView, SearchPolicy, TermRef,
};
use purrdf_lex::allocation::string_with_reserve;
use purrdf_lex::walk::try_push;
use purrdf_rdf::{LanguageTagForms, SourceFormat};

use crate::cli::ShapeArgs;
use crate::error::CliError;
use crate::shape_suppress::{
    Count, Linear, RowCapacity, SMALL_COUNT_THRESHOLD, Sum, confined, suppress, suppress_everywhere,
};
use crate::source::InputView;
use crate::{format, sink, source};

/// The version of the document layout. A figure added, removed or renamed raises it.
const SCHEMA_VERSION: u64 = 1;

/// Run the `shape` subcommand.
///
/// Pack integrity is verified on the same immutable bytes used for measurement.
/// Verification receipts remain in memory and are not published.
///
/// # Errors
///
/// Every failure is reported by a fixed sentence that quotes nothing from the input, its
/// name, or the parser's message.
pub(crate) fn run(options: &ShapeArgs, limits: source::GtsInputLimits) -> Result<(), CliError> {
    let input = options.input.as_str();
    let source_format = format::resolve(options.from, input).map_err(|_| {
        CliError::Usage(
            "shape: the input format cannot be inferred; pass --from (no detail is printed, \
             because it could quote the input)"
                .to_owned(),
        )
    })?;
    let token = source_format.token();
    if options.base.is_some() && matches!(source_format, SourceFormat::Gts | SourceFormat::Pack) {
        return Err(CliError::Usage(
            "shape: --base has no effect on a GTS or pack input, whose terms are already \
             resolved; remove it"
                .to_owned(),
        ));
    }
    let labelling = if options.no_labelling {
        LabellingRequest::Disabled
    } else {
        LabellingRequest::Limit(options.labelling_limit.map_or(Limit::ENGINE, Limit::new))
    };
    let read_failure = || {
        CliError::Runtime(format!(
            "shape: the input could not be read as {token}; no detail is printed, because it \
             could quote the input"
        ))
    };
    let measured = match source_format {
        SourceFormat::Native(format) => {
            let (dataset, forms) =
                source::load_native_with_forms(input, format, options.base.as_deref())
                    .map_err(|_| read_failure())?;
            measure(&*dataset, labelling, CaseForms::Reported(forms))
        }
        SourceFormat::Gts => {
            let (dataset, forms) = source::load_gts_with_forms(input, limits).map_err(|error| {
                CliError::ShapeGtsRead {
                    resource: source::shape_gts_limit(&error),
                    original: Box::new(error),
                }
            })?;
            measure(&*dataset, labelling, CaseForms::Reported(forms))
        }
        SourceFormat::Pack => {
            let owner = source::acquire_pack_input(input).map_err(|error| match error {
                CliError::Usage(_) => CliError::Usage(
                    "shape: the pack cannot be read through a transport wrapper; decompress it first".into(),
                ),
                _ => read_failure(),
            })?;
            // Pack certification is separate from the optional report. Do not allow an
            // input to choose an unlimited canonical search through its container format.
            let mut verify =
                CanonicalizationControl::new(SearchPolicy::Finite(Limit::ENGINE.get()), None);
            let owner = source::verify_pack_input_with_control(owner, &mut verify)
                .map_err(|_| read_failure())?;
            let view = PackView::from_bytes(owner.as_bytes()).map_err(|_| read_failure())?;
            measure(&view, labelling, CaseForms::Omitted(PACK_OMISSION))
        }
        _ => return Err(read_failure()),
    }?;
    let document = measured.render();
    sink::write_out("-", document.as_bytes())
}

/// The reason a pack reports no case forms: it holds only the lower-cased tag.
const PACK_OMISSION: &str = "pack-holds-only-folded-tag";

/// The reason the case forms are not printed when printing them would expose a small count.
const SUPPRESSION_OMISSION: &str = "small-counts-would-be-exposed";

/// The written case forms of the language tags, or why a reader has none.
#[derive(Clone, Copy)]
enum CaseForms {
    Reported(LanguageTagForms),
    Omitted(&'static str),
}

/// Whether and how the canonical labelling figure is taken.
#[derive(Clone, Copy)]
enum LabellingRequest {
    /// Not taken.
    Disabled,
    /// Taken within this limit.
    Limit(Limit),
}

/// The class of a term, which is all the verb keeps of it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Class {
    Iri,
    Blank,
    Literal,
    Triple,
}

/// The classes of the datatype of a literal that is not language-tagged.
#[derive(Clone, Copy)]
enum Datatype {
    Named(&'static str),
    Other,
}

/// A histogram over the fixed power-of-two bins.
#[derive(Clone)]
struct Pow2 {
    bins: [u64; 65],
    largest: u64,
}

impl Pow2 {
    const fn new() -> Self {
        Self {
            bins: [0; 65],
            largest: 0,
        }
    }

    fn add(&mut self, value: u64) {
        let bin = if value == 0 {
            0
        } else {
            value.bit_width() as usize
        };
        self.bins[bin] += 1;
        self.largest = self.largest.max(value);
    }

    /// The non-empty bins, as `(min, max, count)` in ascending order.
    fn cells(&self) -> Vec<(u64, u64, u64)> {
        self.bins
            .iter()
            .enumerate()
            .filter(|(_, count)| **count != 0)
            .map(|(bin, &count)| {
                let (min, max) = bin_bounds(bin);
                (min, max, count)
            })
            .collect()
    }
}

/// The histogram cells as a JSON array.
fn render_cells(cells: &[(u64, u64, Count)], out: &mut String) {
    out.push('[');
    for (index, (min, max, count)) in cells.iter().enumerate() {
        if index != 0 {
            out.push(',');
        }
        put(
            out,
            format_args!("{{\"min\":{min},\"max\":{max},\"count\":{}}}", count.text()),
        );
    }
    out.push(']');
}

/// The inclusive bounds of histogram bin `bin`.
const fn bin_bounds(bin: usize) -> (u64, u64) {
    match bin {
        0 => (0, 0),
        64 => (1 << 63, u64::MAX),
        _ => (1 << (bin - 1), (1 << bin) - 1),
    }
}

/// Append formatted text to `out`.
fn put(out: &mut String, text: std::fmt::Arguments<'_>) {
    // INVARIANT: writing to a `String` never fails; the only error `write_fmt` can carry is
    // one the formatted value itself raises, and every value here is an integer or a literal.
    if std::fmt::Write::write_fmt(out, text).is_err() {
        unreachable!("a String accepts every formatted write");
    }
}

/// The canonical labelling figure.
enum Labelling {
    Disabled,
    Refused { name: &'static str, code: u8 },
    Labelled { lines: u64, bytes: u64 },
}

/// Every figure of a dataset.
struct Figures {
    quads: u64,
    iris: u64,
    literals: u64,
    blank_nodes: u64,
    named_graphs: u64,
    triple_terms: u64,
    reifiers: u64,
    annotations: u64,
    /// Whether every annotation is about a reifier that has a row of its own.
    annotations_bound: bool,
    max_triple_depth: u64,
    sibling_parents: u64,
    sibling_largest: Pow2,
    literal_lengths: Pow2,
    named_datatypes: Vec<(&'static str, u64)>,
    other_datatypes: u64,
    tagged_literals: u64,
    distinct_tags: u64,
    /// The written case forms of the language tags, where the reader saw them written.
    forms: CaseForms,
    labelling: Labelling,
}

/// One edge at a blank node, as it reads from that node.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct Edge<Id> {
    incoming: bool,
    predicate: Id,
    other: Other<Id>,
    graph: Option<Id>,
}

/// The far end of an [`Edge`], with unrelated blank nodes made anonymous.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Other<Id> {
    SelfLoop,
    Blank,
    Term(Id),
}

fn infallible<T>(result: Result<T, Infallible>) -> T {
    result.unwrap_or_else(|never| match never {})
}

/// Keep the standard fixed-key table's original refusal before opening a new entry.
/// An occupied entry does not need space, including when the table is full.
fn try_entry<K: Eq + Hash, V>(
    map: &mut FastMap<K, V>,
    key: K,
) -> Result<Entry<'_, K, V>, TryReserveError> {
    if map.len() == map.capacity() && !map.contains_key(&key) {
        map.try_reserve(1)?;
    }
    Ok(map.entry(key))
}

/// Take every figure of `view`.
fn measure<D: InputView>(
    view: &D,
    labelling: LabellingRequest,
    forms: CaseForms,
) -> Result<Figures, CliError> {
    let mut census = Census::default();
    let mut quads = 0_u64;
    for quad in view.quads() {
        quads += 1;
        census.reach(view, quad.s)?;
        census.reach(view, quad.p)?;
        census.reach(view, quad.o)?;
        if let Some(graph) = quad.g {
            census.reach(view, graph)?;
        }
    }
    let mut reifiers = FastSet::default();
    for quad in view.reifier_quads() {
        if !reifiers.contains(&quad.s) {
            reifiers.try_reserve(1)?;
            reifiers.insert(quad.s);
        }
        census.reach(view, quad.s)?;
        census.reach(view, quad.o)?;
        if let Some(graph) = quad.g {
            census.reach(view, graph)?;
        }
    }
    let mut annotations = 0_u64;
    // Every annotation of a dataset read from a syntax is about a reifier that has a row of its
    // own, and that reifier is already counted once under the reifiers. The builder does not
    // enforce it, so the figure is taken only when it holds.
    let mut annotations_bound = true;
    for quad in view.annotation_quads() {
        annotations += 1;
        annotations_bound &= reifiers.contains(&quad.s);
        census.reach(view, quad.s)?;
        census.reach(view, quad.p)?;
        census.reach(view, quad.o)?;
        if let Some(graph) = quad.g {
            census.reach(view, graph)?;
        }
    }
    let mut named_graphs = 0_u64;
    for graph in view.named_graphs() {
        named_graphs += 1;
        census.reach(view, graph)?;
    }

    let (sibling_parents, sibling_largest) = like_siblings(view, &census)?;
    let max_triple_depth = census.max_triple_depth()?;
    let count_class =
        |class: Class| census.classes.values().filter(|&&c| c == class).count() as u64;
    let mut named = Vec::new();
    named.try_reserve_exact(census.named_datatypes.len())?;
    named.extend(census.named_datatypes);
    named.sort_unstable();
    Ok(Figures {
        quads,
        iris: count_class(Class::Iri),
        literals: count_class(Class::Literal),
        blank_nodes: count_class(Class::Blank),
        named_graphs,
        triple_terms: count_class(Class::Triple),
        reifiers: reifiers.len() as u64,
        annotations,
        annotations_bound,
        max_triple_depth,
        sibling_parents,
        sibling_largest,
        literal_lengths: census.literal_lengths,
        named_datatypes: named,
        other_datatypes: census.other_datatypes,
        tagged_literals: census.tagged_literals,
        distinct_tags: census.tags.len() as u64,
        forms,
        labelling: label(view, labelling)?,
    })
}

/// The terms reached so far and what was read off each.
struct Census<Id> {
    classes: FastMap<Id, Class>,
    triples: FastMap<Id, [Id; 3]>,
    datatypes: FastMap<Id, Datatype>,
    literal_lengths: Pow2,
    named_datatypes: FastMap<&'static str, u64>,
    other_datatypes: u64,
    tagged_literals: u64,
    tags: FastSet<String>,
    pending: Vec<Id>,
}

impl<Id> Default for Census<Id> {
    fn default() -> Self {
        Self {
            classes: FastMap::default(),
            triples: FastMap::default(),
            datatypes: FastMap::default(),
            literal_lengths: Pow2::new(),
            named_datatypes: FastMap::default(),
            other_datatypes: 0,
            tagged_literals: 0,
            tags: FastSet::default(),
            pending: Vec::new(),
        }
    }
}

impl<Id: purrdf_core::ViewTermId> Census<Id> {
    /// Visit `root` and, when it is a triple term, everything inside it, once each.
    fn reach<D: DatasetView<Id = Id, ReadError = Infallible>>(
        &mut self,
        view: &D,
        root: Id,
    ) -> Result<(), TryReserveError> {
        if self.classes.contains_key(&root) {
            return Ok(());
        }
        try_push(&mut self.pending, root)?;
        while let Some(id) = self.pending.pop() {
            if self.classes.contains_key(&id) {
                continue;
            }
            let (class, datatype) = infallible(view.with_term(id, |term| self.classify(id, term)))?;
            self.classes.try_reserve(1)?;
            self.classes.insert(id, class);
            if let Some(datatype) = datatype {
                match self.datatype(view, datatype)? {
                    Datatype::Named(name) => {
                        *try_entry(&mut self.named_datatypes, name)?.or_insert(0) += 1;
                    }
                    Datatype::Other => self.other_datatypes += 1,
                }
            }
        }
        Ok(())
    }

    fn classify(
        &mut self,
        id: Id,
        term: TermRef<'_, Id>,
    ) -> Result<(Class, Option<Id>), TryReserveError> {
        Ok(match term {
            TermRef::Iri(_) => (Class::Iri, None),
            TermRef::Blank { .. } => (Class::Blank, None),
            TermRef::Literal {
                lexical,
                datatype,
                language,
                ..
            } => {
                self.literal_lengths.add(lexical.len() as u64);
                match language {
                    Some(tag) => {
                        self.tagged_literals += 1;
                        if !self.tags.contains(tag) {
                            self.tags.try_reserve(1)?;
                            self.tags
                                .insert(string_with_reserve(tag, String::try_reserve_exact)?);
                        }
                        (Class::Literal, None)
                    }
                    None => (Class::Literal, Some(datatype)),
                }
            }
            TermRef::Triple { s, p, o } => {
                self.triples.try_reserve(1)?;
                self.triples.insert(id, [s, p, o]);
                self.pending.try_reserve(3)?;
                self.pending.extend([s, p, o]);
                (Class::Triple, None)
            }
        })
    }

    fn datatype<D: DatasetView<Id = Id, ReadError = Infallible>>(
        &mut self,
        view: &D,
        id: Id,
    ) -> Result<Datatype, TryReserveError> {
        if let Some(datatype) = self.datatypes.get(&id) {
            return Ok(*datatype);
        }
        let datatype = infallible(view.with_term(id, |term| match term {
            TermRef::Iri(iri) => named_xsd(iri).map_or(Datatype::Other, Datatype::Named),
            _ => Datatype::Other,
        }));
        self.datatypes.try_reserve(1)?;
        self.datatypes.insert(id, datatype);
        Ok(datatype)
    }

    /// The deepest triple term: a triple term holding none has depth one.
    fn max_triple_depth(&self) -> Result<u64, TryReserveError> {
        let mut depth: FastMap<Id, u64> = FastMap::default();
        depth.try_reserve(self.triples.len())?;
        let mut stack = Vec::new();
        let mut deepest = 0;
        for &root in self.triples.keys() {
            if depth.contains_key(&root) {
                continue;
            }
            try_push(&mut stack, root)?;
            while let Some(&top) = stack.last() {
                if depth.contains_key(&top) {
                    stack.pop();
                    continue;
                }
                let parts = self.triples[&top];
                let previous = stack.len();
                for part in parts {
                    if self.triples.contains_key(&part) && !depth.contains_key(&part) {
                        try_push(&mut stack, part)?;
                    }
                }
                if previous == stack.len() {
                    let inner = parts
                        .into_iter()
                        .filter_map(|part| depth.get(&part).copied())
                        .max()
                        .unwrap_or(0);
                    depth.insert(top, inner + 1);
                    deepest = deepest.max(inner + 1);
                    stack.pop();
                }
            }
        }
        Ok(deepest)
    }
}

/// The local name of a named XSD datatype, or none for any other IRI.
///
/// The names are a closed list of W3C terms, so a printed name never carries data: the
/// value-space datatypes `purrdf_xsd` models, and the four further XSD datatypes RDF 1.1
/// Concepts lists as RDF-compatible (`language`, `Name`, `NCName`, `NMTOKEN`), which its
/// value space does not model.
fn named_xsd(iri: &str) -> Option<&'static str> {
    use purrdf::xsd::datatype::{XSD_LANGUAGE, XSD_NAME, XSD_NCNAME, XSD_NMTOKEN, XSD_NS};
    let known = XsdDatatype::from_iri(iri)
        .map(XsdDatatype::iri)
        .or_else(|| {
            [XSD_LANGUAGE, XSD_NAME, XSD_NCNAME, XSD_NMTOKEN]
                .into_iter()
                .find(|candidate| *candidate == iri)
        })?;
    known.strip_prefix(XSD_NS)
}

/// For each blank node with blank children, the size of its largest group of children that
/// share a first-degree description: the statements of the child read from the child, with
/// the parent and every other blank node left anonymous. Statements are the quads only.
fn like_siblings<D: DatasetView<ReadError = Infallible>>(
    view: &D,
    census: &Census<D::Id>,
) -> Result<(u64, Pow2), TryReserveError> {
    let blank = |id: &D::Id| census.classes.get(id) == Some(&Class::Blank);
    let mut children: FastMap<D::Id, Vec<D::Id>> = FastMap::default();
    let mut edges: FastMap<D::Id, Vec<Edge<D::Id>>> = FastMap::default();
    let mut parent_edges = FastMap::<_, Vec<_>>::default();
    for quad in view.quads() {
        for (near, far, incoming) in [(quad.s, quad.o, false), (quad.o, quad.s, true)] {
            if !blank(&near) {
                continue;
            }
            let far_blank = blank(&far);
            let edge = Edge {
                incoming,
                predicate: quad.p,
                other: if near == far {
                    Other::SelfLoop
                } else if far_blank {
                    Other::Blank
                } else {
                    Other::Term(far)
                },
                graph: quad.g,
            };
            try_push(try_entry(&mut edges, near)?.or_default(), edge)?;
            if far_blank && near != far {
                try_push(
                    try_entry(&mut parent_edges, (far, near))?.or_default(),
                    edge,
                )?;
                if !incoming {
                    try_push(try_entry(&mut children, near)?.or_default(), far)?;
                }
            }
        }
    }
    // A description with the parent marked is equivalent to the anonymous
    // multiset plus the sub-multiset that names that parent. Intern the former
    // once per child. A shared child then contributes only its parent-specific
    // edges on each comparison, not its whole incidence list.
    let mut signatures = FastMap::default();
    let mut by_child = FastMap::default();
    by_child.try_reserve(edges.len())?;
    for (child, mut description) in edges {
        description.sort_unstable();
        let next = signatures.len();
        by_child.insert(
            child,
            *try_entry(&mut signatures, description)?.or_insert(next),
        );
    }
    drop(signatures);
    let mut parents = 0_u64;
    let mut histogram = Pow2::new();
    for (parent, mut kids) in children {
        kids.sort_unstable();
        kids.dedup();
        let mut groups = FastMap::default();
        for kid in kids {
            // The quad that declares this child also added both lookup entries.
            let mut marked = parent_edges
                .remove(&(parent, kid))
                .expect("every child has an incoming edge from its parent");
            marked.sort_unstable();
            *try_entry(&mut groups, (by_child[&kid], marked))?.or_insert(0_u64) += 1;
        }
        parents += 1;
        histogram.add(groups.values().copied().max().unwrap_or(0));
    }
    Ok((parents, histogram))
}

/// The line weight of the canonical labelling, a typed refusal of the definition, or a
/// failure that is reported as one.
fn label<D: DatasetView<ReadError = Infallible>>(
    view: &D,
    request: LabellingRequest,
) -> Result<Labelling, CliError> {
    let LabellingRequest::Limit(limit) = request else {
        return Ok(Labelling::Disabled);
    };
    let failed = |what: &str| {
        CliError::Runtime(format!(
            "shape: the canonical labelling failed: {what}; no detail is printed, because it \
             could quote the input"
        ))
    };
    match label_view(view, &[], Scope::Dataset, limit, None) {
        Ok(labelling) => {
            let lines = &labelling.labelled().lines;
            Ok(Labelling::Labelled {
                lines: lines.len() as u64,
                bytes: lines.iter().map(|line| line.len() as u64).sum(),
            })
        }
        Err(ViewError::Refused(refusal)) => Ok(Labelling::Refused {
            name: match refusal {
                Refusal::Input { .. } => "input",
                Refusal::Graph { .. } => "graph",
                Refusal::Width { .. } => "width",
                Refusal::Limit { .. } => "limit",
            },
            code: refusal.code(),
        }),
        Err(ViewError::ForeignId) => Err(failed("a row names a term the view does not hold")),
        Err(ViewError::Storage(_)) => Err(failed("its working storage was refused")),
        Err(ViewError::Stopped) => Err(failed("it was stopped")),
        Err(ViewError::Read(never)) => match never {},
        Err(_) => Err(failed("an unclassified failure")),
    }
}

/// The printed counts of one document and the ties between them.
struct Plan {
    vars: Vec<(Count, u64)>,
    sums: Vec<Sum>,
    ties: Vec<Linear>,
    rows: RowCapacity,
    at: At,
}

/// Where each count sits in a [`Plan`].
struct At {
    quads: usize,
    iris: usize,
    literals: usize,
    blanks: usize,
    graphs: usize,
    triples: usize,
    reifiers: usize,
    annotations: usize,
    depth: usize,
    parents: usize,
    group: usize,
    tags: usize,
    lengths: usize,
    datatypes: usize,
    other: usize,
    tagged: usize,
    siblings: usize,
}

impl Figures {
    /// Every printed count and every tie between them, for the groups that are kept.
    ///
    /// The ties are facts of an RDF 1.2 dataset: the distinct literals are partitioned by length
    /// and by datatype, the parents by the size of their largest like group, and each
    /// literal is the object of a statement, an annotation or a triple term; a parent is a
    /// blank node with a statement of its own, and a group of like children needs that many
    /// blank nodes besides its parent; a triple term nests as deep as it has terms; an
    /// identifier occupies at most the positions of the statements that name it.
    fn plan(&self) -> Plan {
        let mut vars: Vec<(Count, u64)> = Vec::new();
        let push = |vars: &mut Vec<(Count, u64)>, printed: Count, truth: u64| {
            vars.push((printed, truth));
            vars.len() - 1
        };
        let counted = |n: u64| Count::of(n);
        let quads = push(&mut vars, counted(self.quads), self.quads);
        let iris = push(&mut vars, counted(self.iris), self.iris);
        let literals = push(&mut vars, counted(self.literals), self.literals);
        let blanks = push(&mut vars, counted(self.blank_nodes), self.blank_nodes);
        let graphs = push(&mut vars, counted(self.named_graphs), self.named_graphs);
        let triples = push(&mut vars, counted(self.triple_terms), self.triple_terms);
        let reifiers = push(&mut vars, counted(self.reifiers), self.reifiers);
        let annotations = push(&mut vars, counted(self.annotations), self.annotations);
        let depth = push(
            &mut vars,
            Count::Exact(self.max_triple_depth),
            self.max_triple_depth,
        );
        let parents = push(
            &mut vars,
            counted(self.sibling_parents),
            self.sibling_parents,
        );
        let group = push(
            &mut vars,
            Count::Exact(self.sibling_largest.largest),
            self.sibling_largest.largest,
        );
        let tags = push(&mut vars, counted(self.distinct_tags), self.distinct_tags);
        let lengths = vars.len();
        for cell in self.literal_lengths.cells() {
            push(&mut vars, counted(cell.2), cell.2);
        }
        let datatypes = vars.len();
        for (_, count) in &self.named_datatypes {
            push(&mut vars, counted(*count), *count);
        }
        let other = push(
            &mut vars,
            counted(self.other_datatypes),
            self.other_datatypes,
        );
        let tagged = push(
            &mut vars,
            counted(self.tagged_literals),
            self.tagged_literals,
        );
        let siblings = vars.len();
        let sibling_cells = self.sibling_largest.cells();
        for cell in &sibling_cells {
            push(&mut vars, counted(cell.2), cell.2);
        }
        let end = vars.len();

        let sums = vec![
            Sum {
                total: literals,
                cells: (lengths..datatypes).collect(),
            },
            Sum {
                total: literals,
                cells: (datatypes..siblings).collect(),
            },
            Sum {
                total: parents,
                cells: (siblings..end).collect(),
            },
        ];
        let one = |v: usize| (1, v);
        // An annotation adds its object and predicate, and its subject too unless that is a
        // reifier already counted under the reifiers.
        let (annotation_blanks, annotation_iris) = if self.annotations_bound {
            (1, 2)
        } else {
            (2, 3)
        };
        let mut ties = vec![
            // every literal is the object of a statement, an annotation or a triple term
            Linear::at_most(
                &[one(literals)],
                0,
                &[one(quads), one(annotations), one(triples)],
            ),
            // the datatype classes and the tagged literals are disjoint classes of literals,
            // and a tag is used by a tagged literal
            Linear::at_most(&[one(other), one(tagged)], 0, &[one(literals)]),
            Linear::at_most(&[one(tags)], 0, &[one(tagged)]),
            // a parent is a blank node with a statement of its own
            Linear::at_most(&[one(parents)], 0, &[one(blanks)]),
            Linear::at_most(&[one(parents)], 0, &[one(quads)]),
            // a triple term is nested as deep as its depth
            Linear::at_most(&[one(depth)], 0, &[one(triples)]),
            // Every graph name is an IRI or a blank node.
            Linear::at_most(&[one(graphs)], 0, &[one(iris), one(blanks)]),
            // blank nodes and identifiers occupy at most the positions that name them
            Linear::at_most(
                &[one(blanks)],
                0,
                &[
                    (2, quads),
                    (annotation_blanks, annotations),
                    (2, triples),
                    one(reifiers),
                    one(graphs),
                ],
            ),
            Linear::at_most(
                &[one(iris)],
                0,
                &[
                    (3, quads),
                    (annotation_iris, annotations),
                    (3, triples),
                    one(reifiers),
                    one(graphs),
                ],
            ),
        ];
        // a bin or a datatype that is printed has a member, whatever its count prints as
        for index in (lengths..datatypes)
            .chain(datatypes..other)
            .chain(siblings..end)
        {
            ties.push(Linear::at_most(&[], 1, &[one(index)]));
        }
        if !sibling_cells.is_empty() {
            // each parent of a bin has at least the bin's minimum of like children and a
            // statement to each
            let mut weighted: Vec<(i128, usize)> = sibling_cells
                .iter()
                .enumerate()
                .map(|(index, cell)| (i128::from(cell.0), siblings + index))
                .collect();
            // One group reaches the exact maximum. Its rows above the highest
            // bin's minimum also fit within the same ordinary row total.
            if let Some(highest) = sibling_cells.last() {
                weighted.push(one(group));
                ties.push(Linear::at_most(
                    &weighted,
                    -i128::from(highest.0),
                    &[one(quads)],
                ));
                ties.push(Linear::at_most(&[], i128::from(highest.0), &[one(group)]));
                ties.push(Linear::at_most(&[one(group)], -i128::from(highest.1), &[]));
            }
            ties.push(Linear::at_most(&[one(group)], 1, &[one(blanks)]));
            ties.push(Linear::at_most(&[one(group)], 0, &[one(quads)]));
        }
        Plan {
            vars,
            sums,
            ties,
            rows: RowCapacity {
                quads,
                iris,
                blanks,
                literals,
                triples,
                graphs,
            },
            at: At {
                quads,
                iris,
                literals,
                blanks,
                graphs,
                triples,
                reifiers,
                annotations,
                depth,
                parents,
                group,
                tags,
                lengths,
                datatypes,
                other,
                tagged,
                siblings,
            },
        }
    }

    /// The one JSON document, newline terminated.
    fn render(&self) -> String {
        // Choose every printed count together. A count that cannot be hidden by any other
        // form is left out, so the search ends with nothing pinned.
        let mut plan = self.plan();
        suppress_everywhere(&mut plan.vars, &plan.sums, &plan.ties, plan.rows);
        // A maximum that the printed histogram bounds already confine to one value gives
        // nothing away, so it prints as that value.
        let bounds = confined(&plan.vars, &plan.sums, &plan.ties);
        for index in [plan.at.depth, plan.at.group] {
            if let (Some(low), Some(high)) = bounds[index]
                && low == high
            {
                plan.vars[index].0 = Count::Exact(low);
            }
        }
        let at = &plan.at;
        let vars = &plan.vars;
        let printed = |index: usize| vars[index].0;
        let length_cells: Vec<(u64, u64, Count)> = self
            .literal_lengths
            .cells()
            .iter()
            .zip(&vars[at.lengths..])
            .map(|(cell, var)| (cell.0, cell.1, var.0))
            .collect();
        let sibling_cells: Vec<(u64, u64, Count)> = self
            .sibling_largest
            .cells()
            .iter()
            .zip(&vars[at.siblings..])
            .map(|(cell, var)| (cell.0, cell.1, var.0))
            .collect();
        let named: Vec<(&str, Count)> = self
            .named_datatypes
            .iter()
            .map(|(name, _)| *name)
            .zip(vars[at.datatypes..at.other].iter().map(|var| var.0))
            .collect();
        // Each folded tagged literal has at least one written variant. The case forms
        // partition the written variants, not the folded literals. They are chosen
        // against every figure
        // already printed, each held at its printed form, and only a form cell may be
        // withheld, so no other figure depends on them. When a hidden count would still be
        // pinned, the forms are not printed.
        let case_cells: Result<[Count; 3], &str> = match self.forms {
            CaseForms::Omitted(reason) => Err(reason),
            CaseForms::Reported(forms) => {
                let mut joint = plan.vars.clone();
                let form_at = joint.len();
                joint.extend([forms.lower, forms.upper, forms.mixed].map(|n| (Count::of(n), n)));
                let only_forms = [form_at, form_at + 1, form_at + 2];
                let mut ties = plan.ties.clone();
                ties.push(Linear::at_most(
                    &[(1, at.tagged)],
                    0,
                    &only_forms.map(|cell| (1, cell)),
                ));
                // A folded identity has at most one all-lower and one
                // all-upper spelling. Mixed spellings need not be unique.
                for cell in [form_at, form_at + 1] {
                    ties.push(Linear::at_most(&[(1, cell)], 0, &[(1, at.tagged)]));
                }
                let fixed: Vec<usize> = (0..form_at).collect();
                if suppress(
                    &mut joint,
                    &plan.sums,
                    &ties,
                    &fixed,
                    Some(&only_forms),
                    Some(plan.rows),
                ) {
                    Ok([joint[form_at].0, joint[form_at + 1].0, joint[form_at + 2].0])
                } else {
                    Err(SUPPRESSION_OMISSION)
                }
            }
        };
        let (quads, reifiers) = (printed(at.quads), printed(at.reifiers));
        let (annotations, named_graphs) = (printed(at.annotations), printed(at.graphs));
        let literals = printed(at.literals);
        let parents = printed(at.parents);
        let other = printed(at.other);
        let tagged = printed(at.tagged);

        let mut out = String::new();
        put(
            &mut out,
            format_args!(
                "{{\"schema_version\":{SCHEMA_VERSION},\"small_count_threshold\":{SMALL_COUNT_THRESHOLD},\"counts\":{{\"quads\":{},\"distinct_iris\":{},\"distinct_literals\":{},\"blank_nodes\":{},\"named_graphs\":{},\"triple_terms\":{},\"reifiers\":{},\"annotations\":{}}},\"max_triple_term_depth\":{},",
                quads.text(),
                printed(at.iris).text(),
                literals.text(),
                printed(at.blanks).text(),
                named_graphs.text(),
                printed(at.triples).text(),
                reifiers.text(),
                annotations.text(),
                printed(at.depth).text(),
            ),
        );
        put(
            &mut out,
            format_args!(
                "\"blank_siblings\":{{\"parents\":{},\"max_largest_like_group\":{},\"largest_like_group_histogram\":",
                parents.text(),
                printed(at.group).text(),
            ),
        );
        render_cells(&sibling_cells, &mut out);
        out.push_str("},\"literal_length_bytes_histogram\":");
        render_cells(&length_cells, &mut out);
        out.push_str(",\"datatypes\":{\"named_xsd\":{");
        for (index, (name, count)) in named.iter().enumerate() {
            if index != 0 {
                out.push(',');
            }
            put(&mut out, format_args!("\"{name}\":{}", count.text()));
        }
        out.push('}');
        put(
            &mut out,
            format_args!(
                ",\"other\":{}}},\"language_tags\":{{\"tagged_literals\":{},\"distinct_tags\":{},\"case_forms\":",
                other.text(),
                tagged.text(),
                printed(at.tags).text(),
            ),
        );
        match case_cells {
            Ok([lower, upper, mixed]) => put(
                &mut out,
                format_args!(
                    "{{\"status\":\"reported\",\"lower\":{},\"upper\":{},\"mixed\":{}}}",
                    lower.text(),
                    upper.text(),
                    mixed.text()
                ),
            ),
            Err(reason) => put(
                &mut out,
                format_args!("{{\"status\":\"omitted\",\"reason\":\"{reason}\"}}"),
            ),
        }
        out.push_str("},\"canonical_labelling\":");
        // Only ordinary default-graph rows have a one-to-one public count.
        // Distinct reifier subjects, annotation occurrences, and named graphs
        // do not disclose the numbers of bindings, annotation keys, and
        // empty graph declarations that the labeller actually emits.
        let lines_derivable = [reifiers, annotations, named_graphs] == [Count::Exact(0); 3];
        match &self.labelling {
            Labelling::Disabled => {
                out.push_str("{\"status\":\"omitted\",\"reason\":\"disabled\"}");
            }
            Labelling::Refused { name, code } => put(
                &mut out,
                format_args!("{{\"status\":\"refused\",\"refusal\":\"{name}\",\"code\":{code}}}"),
            ),
            Labelling::Labelled { lines, .. } if *lines < SMALL_COUNT_THRESHOLD => {
                out.push_str("{\"status\":\"omitted\",\"reason\":\"below-threshold\"}");
            }
            Labelling::Labelled { lines, .. }
                if !lines_derivable || quads != Count::Exact(*lines) =>
            {
                out.push_str("{\"status\":\"omitted\",\"reason\":\"derived-count-suppressed\"}");
            }
            Labelling::Labelled { lines, bytes } => {
                let mean_thousandths = u128::from(*bytes) * 1000 / u128::from(*lines);
                put(
                    &mut out,
                    format_args!(
                        "{{\"status\":\"labelled\",\"lines\":{lines},\"line_bytes_total\":{bytes},\"line_bytes_mean_thousandths\":{mean_thousandths}}}"
                    ),
                );
            }
        }
        out.push_str("}\n");
        out
    }
}

#[cfg(test)]
mod tests {
    use purrdf_core::{BlankScope, RdfDatasetBuilder, TermId};

    use super::{CaseForms, LabellingRequest, measure};

    /// Protects: every sum and every tie of the suppression system holds for the true counts of
    /// a dataset, whatever its shape, so no tie claims a bound the data can break. The datasets
    /// are small random mixes of quads, triple terms, reifier rows and annotations, some of
    /// them annotating a term that no reifier row binds.
    #[test]
    fn the_ties_hold_for_the_true_counts_of_small_random_datasets() {
        let mut state = 1_u64;
        let mut next = |bound: usize| {
            usize::try_from(purrdf_hash::mix::splitmix64_next(&mut state) % bound as u64)
                .expect("a small index")
        };
        let mut checked = 0;
        for _ in 0..400 {
            let mut builder = RdfDatasetBuilder::new();
            let mut terms: Vec<TermId> = Vec::new();
            for index in 0..3 {
                terms.push(
                    builder
                        .intern_iri(&format!("http://example.org/i{index}"))
                        .expect("an IRI"),
                );
            }
            for index in 0..5 {
                terms.push(
                    builder
                        .intern_blank(&format!("b{index}"), BlankScope::DEFAULT)
                        .expect("a blank node"),
                );
            }
            let predicate = terms[0];
            for _ in 0..next(15) {
                let (s, o) = (terms[next(terms.len())], terms[next(terms.len())]);
                match next(4) {
                    0 => builder.push_quad(s, predicate, o, None).expect("a quad"),
                    1 => {
                        let triple = builder.intern_triple(s, predicate, o).expect("a triple");
                        let reifier = terms[next(terms.len())];
                        builder.push_reifier(reifier, triple).expect("a reifier");
                    }
                    2 => builder
                        .push_annotation(terms[next(terms.len())], predicate, o)
                        .expect("an annotation"),
                    _ => {
                        let triple = builder.intern_triple(s, predicate, o).expect("a triple");
                        let outer = builder
                            .intern_triple(terms[next(terms.len())], predicate, triple)
                            .expect("a nested triple");
                        builder
                            .push_quad(s, predicate, outer, None)
                            .expect("a quad");
                    }
                }
            }
            let Ok(dataset) = builder.freeze() else {
                continue;
            };
            let figures = measure(
                &*dataset,
                LabellingRequest::Disabled,
                CaseForms::Omitted("none"),
            )
            .expect("figures");
            let plan = figures.plan();
            let truth: Vec<u64> = plan.vars.iter().map(|var| var.1).collect();
            assert!(truth[plan.rows.quads] <= plan.rows.maximum(&truth));
            for sum in &plan.sums {
                let cells: u64 = sum.cells.iter().map(|&cell| truth[cell]).sum();
                assert_eq!(truth[sum.total], cells, "a total is the sum of its cells");
            }
            for (index, tie) in plan.ties.iter().enumerate() {
                assert!(tie.holds(&truth), "tie {index} fails for {truth:?}");
            }
            checked += 1;
        }
        assert!(checked > 100, "enough datasets were built: {checked}");
    }
}
