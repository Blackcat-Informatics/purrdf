// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The export boundary between a published RDF 1.2 dataset and a `.rete` file.
//!
//! A `.rete` file is built by the upstream `rete build` command from an RDF
//! dump, so the interchange this module defines is the dump: RDF 1.2 N-Quads
//! the upstream reader's builder reads without any option. The native GTS
//! snapshot is never altered or replaced; the `.rete` file is a separately
//! addressed representation whose [`ReteMetadata`] binds the digest of the
//! GTS snapshot it was derived from, the audience of the published dataset,
//! the mapping version and the digest of the output.
//!
//! # The mapping ([`RETE_MAPPING_VERSION`])
//!
//! | RDF 1.2 | dump |
//! | --- | --- |
//! | default-graph statement | `s p o .` |
//! | named-graph statement | `s p o g .`, `g` an IRI |
//! | blank node | `_:b<n>`; `n` counts the blank nodes of the dataset in term order, so a blank node keeps its label under any graph selection and two blank nodes that differ in segment or label never merge |
//! | typed literal | `"lexical"^^<datatype>` |
//! | language literal | `"lexical"@tag`, with `--ltr` or `--rtl` for a base direction |
//! | triple term | `<<( s p o )>>`, in object position and nested inside a triple term to at most [`RETE_MAX_TRIPLE_TERM_DEPTH`] levels |
//! | reifier and annotation | the `rdf:reifies` and annotation statements the snapshot projection already holds as ordinary statements |
//!
//! The export also writes a blank node as a graph name (under a selection of
//! all graphs) and an `xsd:string` literal bare; the reader qualification does
//! not run either, so neither is claimed.
//!
//! One shape of an RDF 1.2 dataset has no spelling in the dump: a named graph
//! that has no statement (N-Quads names a graph only on a statement). A
//! lossless request refuses it. A projection names each class of loss it
//! accepts in its [`ReteLossPolicy`], and the [`ReteLossReport`] counts what
//! was dropped. The model cannot hold a triple term as a subject, so no class
//! exists for it, and a dataset that holds one is refused as not RDF.
//!
//! # Graph selection
//!
//! The caller selects graphs explicitly with [`GraphSelection`]. A selection
//! that names a graph the dataset does not declare is refused, and a blank
//! graph name is exported only under [`GraphSelection::All`], since an IRI
//! cannot select it.

use std::collections::{BTreeSet, TryReserveError};
use std::fmt;

use purrdf_events::TextDirection;
use purrdf_gts::v2::{Line, LiteralDirection, RdfFold, Term, TermId};
use purrdf_hash::{blake3, hex};
use purrdf_lex::term_syntax::{
    TRIPLE_TERM_CLOSE, TRIPLE_TERM_OPEN, write_blank, write_iri, write_literal,
};
use purrdf_lex::text_out::TextOut;

use crate::gts::SnapshotDataset;
use crate::projections::GraphSelection;

/// The version of the mapping this module defines, recorded in every
/// [`ReteMetadata`]. A change to the dump a dataset produces changes it.
pub const RETE_MAPPING_VERSION: &str = "purrdf-rete-nquads-1";

/// The deepest nesting of triple terms the export spells. A triple term that
/// holds one triple term has depth 2.
pub const RETE_MAX_TRIPLE_TERM_DEPTH: usize = 64;

/// A shape of the dataset that the dump cannot spell.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[non_exhaustive]
pub enum ReteLossClass {
    /// A named graph with no statement: N-Quads names a graph on a statement.
    EmptyNamedGraph,
}

impl ReteLossClass {
    /// The stable machine code of the class.
    #[must_use]
    pub const fn code(self) -> &'static str {
        match self {
            Self::EmptyNamedGraph => "empty-named-graph",
        }
    }
}

/// The classes of loss a projection accepts. The empty policy is the lossless
/// request: any shape the dump cannot spell refuses the export.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReteLossPolicy {
    accepted: BTreeSet<ReteLossClass>,
}

impl ReteLossPolicy {
    /// The lossless request.
    #[must_use]
    pub const fn lossless() -> Self {
        Self {
            accepted: BTreeSet::new(),
        }
    }

    /// A projection that accepts the loss of each named class and no other.
    #[must_use]
    pub fn projecting(classes: impl IntoIterator<Item = ReteLossClass>) -> Self {
        Self {
            accepted: classes.into_iter().collect(),
        }
    }

    fn accepts(&self, class: ReteLossClass) -> bool {
        self.accepted.contains(&class)
    }
}

/// What the publication binds the `.rete` file to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReteBinding {
    /// The digest of the GTS snapshot the dataset was published from.
    pub gts_digest: [u8; 32],
    /// The audience the dataset was filtered for, as the publication names it.
    pub audience: String,
}

/// An export request: what to export, what loss it may take, what it is bound to.
#[derive(Clone, Debug)]
pub struct ReteExportRequest {
    /// The graphs to export.
    pub selection: GraphSelection,
    /// The classes of loss the export accepts.
    pub policy: ReteLossPolicy,
    /// The publication the dataset belongs to.
    pub binding: ReteBinding,
    /// The most bytes of dump the export may produce.
    pub max_dump_bytes: usize,
}

/// A count of what a projection dropped.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReteLossEntry {
    /// The class dropped.
    pub class: ReteLossClass,
    /// How many items of the class the selection held.
    pub count: u64,
}

/// What the export did not carry, with what the snapshot reading already lost.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReteLossReport {
    /// The dropped items of each class, in class order. A class with nothing
    /// dropped has no entry.
    pub dropped: Vec<ReteLossEntry>,
    /// Language tags the snapshot reading normalized to their identity form.
    pub language_tags_normalized: usize,
    /// Statements the snapshot reading coalesced into another statement.
    pub coalesced_quads: usize,
}

impl ReteLossReport {
    /// Whether the export carried the selected dataset without loss.
    #[must_use]
    pub fn is_lossless(&self) -> bool {
        self.dropped.is_empty()
    }
}

/// An exported dump and what it carries.
#[derive(Clone, Debug)]
pub struct ReteDump {
    nquads: String,
    statements: u64,
    loss: ReteLossReport,
    binding: ReteBinding,
    selection: String,
}

impl ReteDump {
    /// The RDF 1.2 N-Quads text `rete build` reads.
    #[must_use]
    pub fn nquads(&self) -> &str {
        &self.nquads
    }

    /// The number of statements in the dump.
    #[must_use]
    pub const fn statements(&self) -> u64 {
        self.statements
    }

    /// What the export dropped.
    #[must_use]
    pub const fn loss(&self) -> &ReteLossReport {
        &self.loss
    }

    /// The publication metadata of the `.rete` file built from this dump.
    ///
    /// # Errors
    /// Returns [`ReteExportError::Storage`] if a field cannot be allocated.
    pub fn metadata(&self, rete: &[u8]) -> Result<ReteMetadata, ReteExportError> {
        let digest = |bytes: &[u8; 32]| -> Result<String, TryReserveError> {
            let mut text = String::new();
            text.try_reserve_exact(2 * bytes.len())?;
            hex::encode_into(bytes, &mut text);
            Ok(text)
        };
        Ok(ReteMetadata {
            gts_digest: digest(&self.binding.gts_digest)?,
            audience: owned_text(&self.binding.audience)?,
            mapping_version: owned_text(RETE_MAPPING_VERSION)?,
            selection: owned_text(&self.selection)?,
            statements: self.statements,
            dump_digest: digest(blake3::hash(self.nquads.as_bytes()).as_bytes())?,
            output_digest: digest(blake3::hash(rete).as_bytes())?,
            lossless: self.loss.is_lossless(),
        })
    }
}

fn owned_text(text: &str) -> Result<String, ReteExportError> {
    purrdf_lex::allocation::string_with_reserve(text, String::try_reserve_exact)
        .map_err(ReteExportError::Storage)
}

/// The publication metadata of a `.rete` file. It binds the file to the GTS
/// snapshot, the audience and the mapping, and states whether the export was
/// lossless. It carries no claim about the authenticated identity of the
/// `.rete` file itself: that identity stays with the GTS snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ReteMetadata {
    /// BLAKE3 digest of the GTS snapshot, lowercase hex.
    pub gts_digest: String,
    /// The audience of the published dataset.
    pub audience: String,
    /// [`RETE_MAPPING_VERSION`] at export.
    pub mapping_version: String,
    /// A description of the graph selection exported.
    pub selection: String,
    /// The number of statements exported.
    pub statements: u64,
    /// BLAKE3 digest of the dump, lowercase hex.
    pub dump_digest: String,
    /// BLAKE3 digest of the `.rete` file, lowercase hex.
    pub output_digest: String,
    /// Whether the export dropped nothing.
    pub lossless: bool,
}

purrdf_lex::json_record!(impl ToJson for ReteMetadata {
    "gts_digest" => gts_digest,
    "audience" => audience,
    "mapping_version" => mapping_version,
    "selection" => selection,
    "statements" => statements,
    "dump_digest" => dump_digest,
    "output_digest" => output_digest,
    "lossless" => lossless,
});

/// A refused export.
#[derive(Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ReteExportError {
    /// The selection names a graph the dataset does not declare.
    UnknownGraph(String),
    /// The selection holds a shape the dump cannot spell and the policy does
    /// not accept its loss.
    Unrepresentable {
        /// The class of the shape.
        class: ReteLossClass,
        /// How many items of the class the selection holds.
        count: u64,
    },
    /// The dump would exceed the request's byte limit.
    DumpTooLarge {
        /// The limit of the request.
        limit: usize,
    },
    /// A triple term nests deeper than [`RETE_MAX_TRIPLE_TERM_DEPTH`].
    TripleTermTooDeep {
        /// The depth limit.
        limit: usize,
    },
    /// Storage for the dump could not be reserved. The allocation failure is
    /// the error's source.
    Storage(TryReserveError),
    /// The dataset holds a line or a term no RDF statement is made of.
    NotRdf,
}

impl fmt::Display for ReteExportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownGraph(graph) => {
                write!(
                    f,
                    "the selection names the graph <{graph}>, which the dataset does not declare"
                )
            }
            Self::Unrepresentable { class, count } => write!(
                f,
                "{count} item(s) of class `{}` have no spelling in the rete dump; request a projection that accepts the class",
                class.code()
            ),
            Self::DumpTooLarge { limit } => {
                write!(f, "the rete dump exceeds the limit of {limit} bytes")
            }
            Self::TripleTermTooDeep { limit } => {
                write!(f, "a triple term nests deeper than the limit of {limit}")
            }
            Self::Storage(_) => f.write_str("storage for the rete dump could not be reserved"),
            Self::NotRdf => f.write_str("the dataset holds a line that is not an RDF statement"),
        }
    }
}

purrdf_hash::error_sources!(ReteExportError, Storage);
purrdf_lex::variant_from!(ReteExportError { Storage(TryReserveError) });

impl purrdf_hash::error::StructuredError for ReteExportError {
    fn visit<'error>(&'error self, visitor: &mut dyn purrdf_hash::error::ErrorVisitor<'error>) {
        match self {
            Self::UnknownGraph(graph) => {
                visitor.variant("rete-unknown-graph");
                visitor.value(Some("graph"), purrdf_hash::error::ErrorValue::Text(graph));
            }
            Self::Unrepresentable { class, count } => {
                visitor.variant("rete-unrepresentable");
                visitor.value(
                    Some("class"),
                    purrdf_hash::error::ErrorValue::Code(class.code()),
                );
                visitor.value(
                    Some("count"),
                    purrdf_hash::error::ErrorValue::Unsigned(u128::from(*count)),
                );
            }
            Self::DumpTooLarge { limit } => {
                visitor.variant("rete-dump-too-large");
                visitor.value(
                    Some("limit"),
                    purrdf_hash::error::ErrorValue::Unsigned(*limit as u128),
                );
            }
            Self::TripleTermTooDeep { limit } => {
                visitor.variant("rete-triple-term-too-deep");
                visitor.value(
                    Some("limit"),
                    purrdf_hash::error::ErrorValue::Unsigned(*limit as u128),
                );
            }
            Self::Storage(cause) => {
                visitor.variant("rete-storage");
                visitor.value(Some("cause"), purrdf_hash::error::ErrorValue::Cause(cause));
            }
            Self::NotRdf => visitor.variant("rete-not-rdf"),
        }
    }
}

/// Export the selected graphs of a published dataset as a rete dump.
///
/// # Errors
/// [`ReteExportError::UnknownGraph`] when the selection names an undeclared
/// graph, [`ReteExportError::Unrepresentable`] when the selection holds a
/// shape the policy does not accept the loss of,
/// [`ReteExportError::DumpTooLarge`] when the dump passes the byte limit,
/// [`ReteExportError::TripleTermTooDeep`] when a selected triple term nests
/// deeper than [`RETE_MAX_TRIPLE_TERM_DEPTH`],
/// [`ReteExportError::Storage`] when storage cannot be reserved, keeping the
/// allocation failure as its source, and [`ReteExportError::NotRdf`] when the
/// dataset holds a line or a term no RDF statement is made of.
pub fn export_rete_dump(
    dataset: &SnapshotDataset<'_>,
    request: &ReteExportRequest,
) -> Result<ReteDump, ReteExportError> {
    export_fold(
        dataset.import(),
        (dataset.losses.entries().len(), dataset.coalesced_quads),
        request,
    )
}

/// The export of an admitted import, with what its reading already lost:
/// the language tags it normalized and the statements it coalesced.
fn export_fold(
    fold: &RdfFold,
    (language_tags_normalized, coalesced_quads): (usize, usize),
    request: &ReteExportRequest,
) -> Result<ReteDump, ReteExportError> {
    request.selection_checked(fold)?;
    let mut writer = Writer::new(fold, request.max_dump_bytes)?;
    let mut empty_graphs = 0_u64;
    for line in fold.lines() {
        match line {
            Line::Quad(parts, graph) => {
                if !request.selects(fold, graph) {
                    continue;
                }
                writer.statement(parts, graph)?;
            }
            Line::EmptyGraph(graph) => {
                if request.selects(fold, Some(graph)) {
                    empty_graphs += 1;
                }
            }
            _ => return Err(ReteExportError::NotRdf),
        }
    }
    let mut report = ReteLossReport {
        dropped: Vec::new(),
        language_tags_normalized,
        coalesced_quads,
    };
    if empty_graphs > 0 {
        let class = ReteLossClass::EmptyNamedGraph;
        if !request.policy.accepts(class) {
            return Err(ReteExportError::Unrepresentable {
                class,
                count: empty_graphs,
            });
        }
        report.dropped.try_reserve_exact(1)?;
        report.dropped.push(ReteLossEntry {
            class,
            count: empty_graphs,
        });
    }
    Ok(ReteDump {
        nquads: writer.out.text,
        statements: writer.statements,
        loss: report,
        binding: ReteBinding {
            gts_digest: request.binding.gts_digest,
            audience: owned_text(&request.binding.audience)?,
        },
        selection: describe(&request.selection)?,
    })
}

impl ReteExportRequest {
    fn selects(&self, fold: &RdfFold, graph: Option<TermId>) -> bool {
        match (&self.selection, graph) {
            (GraphSelection::All, _) => true,
            (GraphSelection::Include { default_graph, .. }, None) => *default_graph,
            (GraphSelection::Include { named_graphs, .. }, Some(id)) => {
                matches!(fold.term(id), Some(Term::Iri(iri)) if named_graphs.contains(iri.as_ref()))
            }
        }
    }

    /// Refuse a selection that names a graph the dataset does not declare.
    fn selection_checked(&self, fold: &RdfFold) -> Result<(), ReteExportError> {
        let GraphSelection::Include { named_graphs, .. } = &self.selection else {
            return Ok(());
        };
        // `names` is sorted, because the selection is an ordered set.
        let mut names: Vec<&str> = Vec::new();
        names
            .try_reserve_exact(named_graphs.len())
            .map_err(ReteExportError::Storage)?;
        names.extend(named_graphs.iter().map(String::as_str));
        let mut declared: Vec<bool> = Vec::new();
        declared
            .try_reserve_exact(names.len())
            .map_err(ReteExportError::Storage)?;
        declared.resize(names.len(), false);
        for line in fold.lines() {
            let graph = match line {
                Line::Quad(_, graph) => graph,
                Line::EmptyGraph(graph) => Some(graph),
                _ => None,
            };
            if let Some(Term::Iri(iri)) = graph.and_then(|id| fold.term(id))
                && let Ok(at) = names.binary_search(&iri.as_ref())
            {
                declared[at] = true;
            }
        }
        match declared.iter().position(|found| !found) {
            Some(at) => Err(ReteExportError::UnknownGraph(owned_text(names[at])?)),
            None => Ok(()),
        }
    }
}

fn describe(selection: &GraphSelection) -> Result<String, ReteExportError> {
    match selection {
        GraphSelection::All => owned_text("all"),
        GraphSelection::Include {
            default_graph,
            named_graphs,
        } => {
            let lead = if *default_graph { "default" } else { "named" };
            let size = named_graphs.iter().fold(lead.len(), |size, graph| {
                size.saturating_add(graph.len() + 3)
            });
            let mut text = String::new();
            text.try_reserve_exact(size)
                .map_err(ReteExportError::Storage)?;
            text.push_str(lead);
            for graph in named_graphs {
                text.push_str(" <");
                text.push_str(graph);
                text.push('>');
            }
            Ok(text)
        }
    }
}

/// Why the dump sink stopped taking text.
enum SinkFailure {
    Limit,
    Storage(TryReserveError),
}

/// The dump text under a byte limit. Growth is reserved before it happens, so
/// neither the limit nor an allocation failure leaves the sink half written
/// without a recorded cause.
struct Sink {
    text: String,
    limit: usize,
    failure: Option<SinkFailure>,
}

impl Sink {
    fn finish(&self) -> Result<(), ReteExportError> {
        match &self.failure {
            None => Ok(()),
            Some(SinkFailure::Limit) => Err(ReteExportError::DumpTooLarge { limit: self.limit }),
            Some(SinkFailure::Storage(cause)) => Err(ReteExportError::Storage(cause.clone())),
        }
    }
}

impl fmt::Write for Sink {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        TextOut::push_str(self, text);
        if self.failure.is_some() {
            Err(fmt::Error)
        } else {
            Ok(())
        }
    }
}

impl TextOut for Sink {
    fn push_str(&mut self, text: &str) {
        if self.failure.is_some() {
            return;
        }
        if text.len() > self.limit.saturating_sub(self.text.len()) {
            self.failure = Some(SinkFailure::Limit);
            return;
        }
        if let Err(cause) = self.text.try_reserve(text.len()) {
            self.failure = Some(SinkFailure::Storage(cause));
            return;
        }
        self.text.push_str(text);
    }

    fn push(&mut self, ch: char) {
        let mut buffer = [0_u8; 4];
        TextOut::push_str(self, ch.encode_utf8(&mut buffer));
    }

    fn failed(&self) -> bool {
        self.failure.is_some()
    }
}

/// One step of spelling a term without recursion.
enum Work {
    Term {
        id: TermId,
        depth: usize,
        subject: bool,
    },
    Text(&'static str),
}

/// The dump under construction.
struct Writer<'a> {
    fold: &'a RdfFold,
    out: Sink,
    statements: u64,
    /// The `_:b<n>` ordinal of each term, by term index; read for blank nodes.
    blanks: Vec<u64>,
    /// The pending steps of the term being spelled.
    stack: Vec<Work>,
}

impl<'a> Writer<'a> {
    fn new(fold: &'a RdfFold, limit: usize) -> Result<Self, ReteExportError> {
        let mut blanks = Vec::new();
        blanks
            .try_reserve_exact(fold.terms().len())
            .map_err(ReteExportError::Storage)?;
        let mut next = 0_u64;
        for term in fold.terms() {
            blanks.push(next);
            next += u64::from(matches!(term, Term::Blank { .. }));
        }
        Ok(Self {
            fold,
            out: Sink {
                text: String::new(),
                limit,
                failure: None,
            },
            statements: 0,
            blanks,
            stack: Vec::new(),
        })
    }

    fn push_work(&mut self, work: Work) -> Result<(), ReteExportError> {
        self.stack
            .try_reserve(1)
            .map_err(ReteExportError::Storage)?;
        self.stack.push(work);
        Ok(())
    }

    /// Append the spelling of `root`, a triple term spelled from the terms it
    /// holds and never as a subject. Only the terms a selected statement uses
    /// are spelled.
    fn spell(&mut self, root: TermId, subject: bool) -> Result<(), ReteExportError> {
        self.stack.clear();
        self.push_work(Work::Term {
            id: root,
            depth: 0,
            subject,
        })?;
        while let Some(work) = self.stack.pop() {
            let (id, depth, subject) = match work {
                Work::Text(text) => {
                    TextOut::push_str(&mut self.out, text);
                    self.out.finish()?;
                    continue;
                }
                Work::Term { id, depth, subject } => (id, depth, subject),
            };
            let term = self.fold.term(id).ok_or(ReteExportError::NotRdf)?;
            match term {
                Term::Iri(iri) => write_iri(iri, &mut self.out),
                Term::Blank { .. } => {
                    let ordinal = self.blanks.get(id.index()).ok_or(ReteExportError::NotRdf)?;
                    write_blank("b", &mut self.out);
                    // Writing to the sink records a refusal, read below.
                    let _ = fmt::Write::write_fmt(&mut self.out, format_args!("{ordinal}"));
                }
                Term::Typed { lexical, datatype } => {
                    let Some(Term::Iri(datatype)) = self.fold.term(*datatype) else {
                        return Err(ReteExportError::NotRdf);
                    };
                    write_literal(lexical, datatype, None, None, &mut self.out);
                }
                Term::Language {
                    lexical,
                    language,
                    direction,
                } => {
                    let direction = direction.map(|direction| {
                        match direction {
                            LiteralDirection::LeftToRight => TextDirection::Ltr,
                            LiteralDirection::RightToLeft => TextDirection::Rtl,
                        }
                        .as_str()
                    });
                    write_literal(lexical, "", Some(language), direction, &mut self.out);
                }
                Term::Triple([s, p, o]) if !subject => {
                    let depth = depth + 1;
                    if depth > RETE_MAX_TRIPLE_TERM_DEPTH {
                        return Err(ReteExportError::TripleTermTooDeep {
                            limit: RETE_MAX_TRIPLE_TERM_DEPTH,
                        });
                    }
                    // Written in order: open, " ", s, " ", p, " ", o, " ", close.
                    // The stack pops last-in first, so push them reversed.
                    TextOut::push_str(&mut self.out, TRIPLE_TERM_OPEN);
                    self.push_work(Work::Text(TRIPLE_TERM_CLOSE))?;
                    for (part, is_subject) in [(*o, false), (*p, false), (*s, true)] {
                        self.push_work(Work::Text(" "))?;
                        self.push_work(Work::Term {
                            id: part,
                            depth,
                            subject: is_subject,
                        })?;
                    }
                    self.push_work(Work::Text(" "))?;
                }
                _ => return Err(ReteExportError::NotRdf),
            }
            self.out.finish()?;
        }
        Ok(())
    }

    /// Append one statement.
    fn statement(
        &mut self,
        [s, p, o]: [TermId; 3],
        graph: Option<TermId>,
    ) -> Result<(), ReteExportError> {
        self.spell(s, true)?;
        for part in [p, o] {
            TextOut::push_str(&mut self.out, " ");
            self.spell(part, false)?;
        }
        if let Some(graph) = graph {
            TextOut::push_str(&mut self.out, " ");
            self.spell(graph, false)?;
        }
        TextOut::push_str(&mut self.out, " .\n");
        self.out.finish()?;
        self.statements += 1;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error as _;

    use purrdf_gts::v2::{Line, RdfFold, Term};

    use super::*;

    fn request(selection: GraphSelection) -> ReteExportRequest {
        ReteExportRequest {
            selection,
            policy: ReteLossPolicy::lossless(),
            binding: ReteBinding {
                gts_digest: [0; 32],
                audience: "public".to_owned(),
            },
            max_dump_bytes: 1 << 20,
        }
    }

    /// A fold with one statement whose object is a triple term nested `depth`
    /// deep, in the graph `graph` when one is given.
    fn nested(depth: usize, graph: Option<&str>) -> RdfFold {
        let mut fold = RdfFold::default();
        let mut iri = |text: &str| fold.intern_term(Term::Iri(text.to_owned().into())).unwrap();
        let (s, p, o) = (iri("urn:s"), iri("urn:p"), iri("urn:o"));
        let graph = graph.map(&mut iri);
        let mut object = o;
        for _ in 0..depth {
            object = fold.intern_term(Term::Triple([s, p, object])).unwrap();
        }
        fold.add_line(Line::Quad([s, p, object], graph)).unwrap();
        fold
    }

    /// The depth limit is a boundary: a triple term nested exactly to the limit
    /// is spelled and one level deeper is refused.
    #[test]
    fn a_triple_term_nested_to_the_limit_is_spelled_and_one_deeper_is_refused() {
        let all = request(GraphSelection::All);
        let at_limit =
            export_fold(&nested(RETE_MAX_TRIPLE_TERM_DEPTH, None), (0, 0), &all).unwrap();
        assert_eq!(
            at_limit.nquads().matches(TRIPLE_TERM_OPEN).count(),
            RETE_MAX_TRIPLE_TERM_DEPTH
        );
        assert_eq!(
            export_fold(&nested(RETE_MAX_TRIPLE_TERM_DEPTH + 1, None), (0, 0), &all).unwrap_err(),
            ReteExportError::TripleTermTooDeep {
                limit: RETE_MAX_TRIPLE_TERM_DEPTH
            }
        );
    }

    /// A term only an unselected graph uses is not spelled: its depth and its
    /// bytes charge nothing to a selection that leaves the graph out.
    #[test]
    fn a_term_of_an_unselected_graph_is_neither_spelled_nor_counted() {
        let fold = nested(RETE_MAX_TRIPLE_TERM_DEPTH + 1, Some("urn:private"));
        let default_only = GraphSelection::include(true, BTreeSet::new()).unwrap();
        let mut selected = request(default_only);
        selected.max_dump_bytes = 0;
        let dump = export_fold(&fold, (0, 0), &selected).unwrap();
        assert_eq!(dump.statements(), 0);
        assert_eq!(dump.nquads(), "");
        let all = request(GraphSelection::All);
        assert_eq!(
            export_fold(&fold, (0, 0), &all).unwrap_err(),
            ReteExportError::TripleTermTooDeep {
                limit: RETE_MAX_TRIPLE_TERM_DEPTH
            }
        );
    }

    /// A storage refusal keeps the allocation failure as its source; a refusal
    /// with no allocation behind it has none.
    #[test]
    fn storage_refusal_keeps_the_allocation_failure_as_its_source() {
        let cause = Vec::<u64>::new().try_reserve(usize::MAX).unwrap_err();
        let storage = ReteExportError::Storage(cause.clone());
        assert_eq!(storage.source().unwrap().to_string(), cause.to_string());
        assert!(ReteExportError::NotRdf.source().is_none());
    }
}
