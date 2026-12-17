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
//! | named-graph statement | `s p o g .`, `g` an IRI or a blank node |
//! | blank node | `_:b<n>`; `n` counts the blank nodes of the dataset in term order, so a blank node keeps its label under any graph selection and two blank nodes that differ in segment or label never merge |
//! | typed literal | `"lexical"^^<datatype>`, `xsd:string` written bare |
//! | language literal | `"lexical"@tag`, with `--ltr` or `--rtl` for a base direction |
//! | triple term | `<<( s p o )>>`, in object position and nested inside a triple term |
//! | reifier and annotation | the `rdf:reifies` and annotation statements the snapshot projection already holds as ordinary statements |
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

use std::collections::BTreeSet;
use std::fmt;

use purrdf_gts::v2::{Line, LiteralDirection, RdfFold, Term, TermId};
use purrdf_hash::{blake3, hex};
use purrdf_lex::term_syntax::{
    TRIPLE_TERM_CLOSE, TRIPLE_TERM_OPEN, write_blank, write_iri, write_literal,
};

use crate::gts::SnapshotDataset;
use crate::projections::GraphSelection;

/// The version of the mapping this module defines, recorded in every
/// [`ReteMetadata`]. A change to the dump a dataset produces changes it.
pub const RETE_MAPPING_VERSION: &str = "purrdf-rete-nquads-1";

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
    #[must_use]
    pub fn metadata(&self, rete: &[u8]) -> ReteMetadata {
        ReteMetadata {
            gts_digest: hex::encode(&self.binding.gts_digest),
            audience: self.binding.audience.clone(),
            mapping_version: RETE_MAPPING_VERSION.to_owned(),
            selection: self.selection.clone(),
            statements: self.statements,
            dump_digest: hex::encode(blake3::hash(self.nquads.as_bytes()).as_bytes()),
            output_digest: hex::encode(blake3::hash(rete).as_bytes()),
            lossless: self.loss.is_lossless(),
        }
    }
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
    /// The dump could not be stored.
    Storage,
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
            Self::Storage => f.write_str("the rete dump could not be stored"),
            Self::NotRdf => f.write_str("the dataset holds a line that is not an RDF statement"),
        }
    }
}

impl std::error::Error for ReteExportError {}

/// Export the selected graphs of a published dataset as a rete dump.
///
/// # Errors
/// [`ReteExportError::UnknownGraph`] when the selection names an undeclared
/// graph, [`ReteExportError::Unrepresentable`] when the selection holds a
/// shape the policy does not accept the loss of, and
/// [`ReteExportError::DumpTooLarge`] when the dump passes the byte limit.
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
        report.dropped.push(ReteLossEntry {
            class,
            count: empty_graphs,
        });
    }
    Ok(ReteDump {
        nquads: writer.out,
        statements: writer.statements,
        loss: report,
        binding: request.binding.clone(),
        selection: describe(&request.selection),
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
        let declared: BTreeSet<&str> = fold
            .lines()
            .filter_map(|line| match line {
                Line::Quad(_, graph) => graph,
                Line::EmptyGraph(graph) => Some(graph),
                _ => None,
            })
            .filter_map(|id| match fold.term(id) {
                Some(Term::Iri(iri)) => Some(iri.as_ref()),
                _ => None,
            })
            .collect();
        match named_graphs
            .iter()
            .find(|graph| !declared.contains(graph.as_str()))
        {
            Some(graph) => Err(ReteExportError::UnknownGraph(graph.clone())),
            None => Ok(()),
        }
    }
}

fn describe(selection: &GraphSelection) -> String {
    match selection {
        GraphSelection::All => "all".to_owned(),
        GraphSelection::Include {
            default_graph,
            named_graphs,
        } => {
            let mut text = String::from(if *default_graph { "default" } else { "named" });
            for graph in named_graphs {
                text.push(' ');
                text.push('<');
                text.push_str(graph);
                text.push('>');
            }
            text
        }
    }
}

/// The dump under construction.
struct Writer<'a> {
    fold: &'a RdfFold,
    out: String,
    limit: usize,
    statements: u64,
    /// The `_:b<n>` ordinal of each term, by term index; read for blank nodes.
    blanks: Vec<u64>,
    /// The spelling of each triple term, by term index; `None` for any other
    /// term.
    triples: Vec<Option<String>>,
}

impl<'a> Writer<'a> {
    fn new(fold: &'a RdfFold, limit: usize) -> Result<Self, ReteExportError> {
        let count = fold.terms().len();
        let mut blanks = Vec::new();
        blanks
            .try_reserve_exact(count)
            .map_err(|_| ReteExportError::Storage)?;
        let mut triples = Vec::new();
        triples
            .try_reserve_exact(count)
            .map_err(|_| ReteExportError::Storage)?;
        let mut next = 0_u64;
        for term in fold.terms() {
            blanks.push(next);
            next += u64::from(matches!(term, Term::Blank { .. }));
            triples.push(None);
        }
        let mut writer = Self {
            fold,
            out: String::new(),
            limit,
            statements: 0,
            blanks,
            triples,
        };
        writer.spell_triples()?;
        Ok(writer)
    }

    /// Spell every triple term once, in term order: a triple term's components
    /// precede it in the arena, so a nested triple term is spelled before the
    /// one that holds it and no spelling recurses.
    fn spell_triples(&mut self) -> Result<(), ReteExportError> {
        for (index, term) in self.fold.terms().enumerate() {
            let Term::Triple([s, p, o]) = term else {
                continue;
            };
            let mut text = String::from(TRIPLE_TERM_OPEN);
            for (part, subject) in [(*s, true), (*p, false), (*o, false)] {
                text.push(' ');
                self.spell(part, &mut text, subject)?;
            }
            text.push(' ');
            text.push_str(TRIPLE_TERM_CLOSE);
            self.triples[index] = Some(text);
        }
        Ok(())
    }

    /// Append the spelling of `id`. A triple term is never a subject.
    fn spell(&self, id: TermId, out: &mut String, subject: bool) -> Result<(), ReteExportError> {
        let term = self.fold.term(id).ok_or(ReteExportError::NotRdf)?;
        match term {
            Term::Iri(iri) => write_iri(iri, out),
            Term::Blank { .. } => {
                let ordinal = self.blanks.get(id.index()).ok_or(ReteExportError::NotRdf)?;
                write_blank(&format!("b{ordinal}"), out);
            }
            Term::Typed { lexical, datatype } => {
                let Some(Term::Iri(datatype)) = self.fold.term(*datatype) else {
                    return Err(ReteExportError::NotRdf);
                };
                write_literal(lexical, datatype, None, None, out);
            }
            Term::Language {
                lexical,
                language,
                direction,
            } => {
                let direction = direction.map(|direction| match direction {
                    LiteralDirection::LeftToRight => "ltr",
                    LiteralDirection::RightToLeft => "rtl",
                });
                write_literal(lexical, "", Some(language), direction, out);
            }
            Term::Triple(_) if !subject => {
                let text = self
                    .triples
                    .get(id.index())
                    .and_then(Option::as_deref)
                    .ok_or(ReteExportError::NotRdf)?;
                out.push_str(text);
            }
            _ => return Err(ReteExportError::NotRdf),
        }
        Ok(())
    }

    /// Append one statement.
    fn statement(
        &mut self,
        [s, p, o]: [TermId; 3],
        graph: Option<TermId>,
    ) -> Result<(), ReteExportError> {
        let mut line = String::new();
        self.spell(s, &mut line, true)?;
        for part in [p, o] {
            line.push(' ');
            self.spell(part, &mut line, false)?;
        }
        if let Some(graph) = graph {
            line.push(' ');
            self.spell(graph, &mut line, false)?;
        }
        line.push_str(" .\n");
        if line.len() > self.limit.saturating_sub(self.out.len()) {
            return Err(ReteExportError::DumpTooLarge { limit: self.limit });
        }
        self.out
            .try_reserve(line.len())
            .map_err(|_| ReteExportError::Storage)?;
        self.out.push_str(&line);
        self.statements += 1;
        Ok(())
    }
}
