// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The writer-held term table of a live segment.
//!
//! A segment's dictionary is the sequence of its `terms` frames in file order,
//! and a row may name any identifier an earlier frame reserves. The table maps
//! each term the writer has defined to its identifier, so a term is emitted
//! once and every later row names it by identifier. When the table reaches its
//! bound it is emptied, and a term that arrives afterwards is defined again by
//! a frame that declares arrival order, the only order that admits a second
//! definition. Identifiers are never reused, so handles issued before the
//! emptying keep naming the definition they were issued for.

use core::num::{NonZeroU64, NonZeroUsize};
use std::io::{self, Write};

use purrdf_hash::fixed::hash_one;
use purrdf_lex::allocation::try_boxed;

use super::rdf::{BlankLabel, Definition, FRAME_ROWS, Form, RdfFrameSink};
use super::{SegmentWriteError, SegmentWriter};
use crate::FastMap;
use crate::v2::{FrameType, LiteralDirection, LiteralValue, Row, RowOrder, TermOrder, TypedValue};

/// The size at which a segment writer's term table is emptied.
///
/// The table is emptied before it would hold more than `terms` entries or
/// more than `bytes` retained bytes, which count each entry's text or label
/// and a fixed per-entry allowance for its bookkeeping. The table always holds
/// the term being interned, so a single term larger than `bytes` is retained
/// alone.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct TermTableBound {
    /// The most entries the table holds.
    pub terms: NonZeroUsize,
    /// The most retained bytes the table holds.
    pub bytes: NonZeroUsize,
}

impl TermTableBound {
    /// A bound of `terms` entries and `bytes` retained bytes.
    #[must_use]
    pub const fn new(terms: NonZeroUsize, bytes: NonZeroUsize) -> Self {
        Self { terms, bytes }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Class {
    Iri,
    Literal,
    Blank,
    Triple,
}

#[derive(Clone, Copy)]
enum Position {
    Any,
    Iri,
    Subject,
    Triple,
}

impl Position {
    const fn admits(self, class: Class) -> bool {
        match self {
            Self::Any => true,
            Self::Iri => matches!(class, Class::Iri),
            Self::Subject => matches!(class, Class::Iri | Class::Blank),
            Self::Triple => matches!(class, Class::Triple),
        }
    }
}

/// A term identifier issued by one segment writer's term table.
///
/// A handle names the definition it was issued for. It stays valid after the
/// table is emptied. A writer checks that the id is one its table has
/// reserved; it cannot tell a handle of another writer whose id falls in that
/// range.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct TermHandle {
    id: u64,
    class: Class,
}

impl TermHandle {
    /// The term identifier in the segment's dictionary.
    #[must_use]
    pub const fn id(self) -> u64 {
        self.id
    }
}

/// A term to define in a segment, with its dependencies named by handle.
#[derive(Clone, Copy, Debug, PartialEq)]
#[non_exhaustive]
pub enum LiveTerm<'a> {
    /// IRI text.
    Iri(&'a str),
    /// A blank node label, scoped to the segment. Equal labels name one node.
    ///
    /// Labels are the caller's, so a label equal to an eight-byte arrival
    /// label that `add_rdf` assigns on the same writer names the same node as
    /// that term and merges the two.
    Blank(&'a [u8]),
    /// A typed literal whose datatype is an IRI handle.
    Typed {
        /// Literal lexical form.
        lexical: &'a str,
        /// Handle of the datatype IRI.
        datatype: TermHandle,
    },
    /// A language literal.
    Language {
        /// Literal lexical form.
        lexical: &'a str,
        /// Language text in the original spelling.
        language: &'a str,
        /// Optional direction.
        direction: Option<LiteralDirection>,
    },
    /// A triple term of subject, predicate and object handles.
    Triple([TermHandle; 3]),
    /// A typed value stored in its generation 2 form.
    Value(TypedValue<'a>),
}

/// A line to append, with its terms named by handle.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum LiveLine {
    /// Subject, predicate and object, with an optional named graph.
    Quad([TermHandle; 3], Option<TermHandle>),
    /// Reifier and triple term, with an optional named graph.
    ReifierBinding([TermHandle; 2], Option<TermHandle>),
    /// Reifier, predicate and object, multiplicity and optional graph.
    Annotation([TermHandle; 3], NonZeroU64, Option<TermHandle>),
    /// An explicitly declared empty named graph.
    EmptyGraph(TermHandle),
}

#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Val<'a> {
    Boolean(bool),
    Unsigned(u64),
    Integer(i128),
    Time(i64, u32),
    Octets(&'a [u8]),
}

/// The identity of a term as the table compares and hashes it.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
enum Key<'a> {
    Iri(&'a str),
    Blank(&'a [u8]),
    Typed(&'a str, u64),
    Language(&'a str, &'a str, Option<LiteralDirection>),
    Triple([u64; 3]),
    Value(Val<'a>),
}

enum Owned {
    Iri(String),
    Blank(Vec<u8>),
    Typed(String, u64),
    Language(String, String, Option<LiteralDirection>),
    Triple([u64; 3]),
    Value(LiteralValue),
}

impl core::fmt::Debug for Owned {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("Owned")
    }
}

fn own_text(text: &str) -> io::Result<String> {
    let mut owned = String::new();
    owned
        .try_reserve_exact(text.len())
        .map_err(io::Error::other)?;
    owned.push_str(text);
    Ok(owned)
}

fn own_bytes(bytes: &[u8]) -> io::Result<Vec<u8>> {
    let mut owned = Vec::new();
    owned
        .try_reserve_exact(bytes.len())
        .map_err(io::Error::other)?;
    owned.extend_from_slice(bytes);
    Ok(owned)
}

impl Key<'_> {
    fn payload(&self) -> usize {
        match self {
            Self::Iri(text) | Self::Typed(text, _) => text.len(),
            Self::Blank(label) | Self::Value(Val::Octets(label)) => label.len(),
            Self::Language(lexical, language, _) => lexical.len() + language.len(),
            Self::Triple(_) | Self::Value(_) => 0,
        }
    }

    fn own(&self) -> io::Result<Owned> {
        Ok(match *self {
            Key::Iri(text) => Owned::Iri(own_text(text)?),
            Key::Blank(label) => Owned::Blank(own_bytes(label)?),
            Key::Typed(lexical, datatype) => Owned::Typed(own_text(lexical)?, datatype),
            Key::Language(lexical, language, direction) => {
                Owned::Language(own_text(lexical)?, own_text(language)?, direction)
            }
            Key::Triple(ids) => Owned::Triple(ids),
            Key::Value(value) => Owned::Value(match value {
                Val::Boolean(value) => LiteralValue::Boolean(value),
                Val::Unsigned(value) => LiteralValue::Unsigned(value),
                Val::Integer(value) => LiteralValue::Integer(value),
                Val::Time(seconds, nanoseconds) => LiteralValue::Time(seconds, nanoseconds),
                Val::Octets(bytes) => LiteralValue::Octets(own_bytes(bytes)?),
            }),
        })
    }
}

impl Owned {
    fn key(&self) -> Key<'_> {
        match self {
            Self::Iri(text) => Key::Iri(text),
            Self::Blank(label) => Key::Blank(label),
            Self::Typed(lexical, datatype) => Key::Typed(lexical, *datatype),
            Self::Language(lexical, language, direction) => {
                Key::Language(lexical, language, *direction)
            }
            Self::Triple(ids) => Key::Triple(*ids),
            Self::Value(value) => Key::Value(match value {
                LiteralValue::Boolean(value) => Val::Boolean(*value),
                LiteralValue::Unsigned(value) => Val::Unsigned(*value),
                LiteralValue::Integer(value) => Val::Integer(*value),
                LiteralValue::Time(seconds, nanoseconds) => Val::Time(*seconds, *nanoseconds),
                LiteralValue::Octets(bytes) => Val::Octets(bytes),
            }),
        }
    }

    fn definition(&self) -> Definition<'_> {
        match self {
            Self::Iri(text) => Definition::Iri(text),
            Self::Blank(label) => Definition::Blank(BlankLabel::Stored(label)),
            Self::Typed(lexical, datatype) => Definition::Literal(lexical, Form::Typed(*datatype)),
            Self::Language(lexical, language, direction) => {
                Definition::Literal(lexical, Form::language(language, *direction))
            }
            Self::Triple(ids) => Definition::Triple(*ids),
            Self::Value(value) => Definition::Value(value),
        }
    }
}

#[derive(Debug)]
struct Entry {
    owned: Owned,
    id: u64,
    next: Option<usize>,
}

const ENTRY_COST: usize = size_of::<Entry>() + 2 * size_of::<usize>() + 8;

/// The persistent term table and the definitions not yet written.
#[derive(Debug)]
pub(super) struct TermTable {
    bound: TermTableBound,
    entries: Vec<Entry>,
    buckets: FastMap<u64, usize>,
    pending: Vec<usize>,
    retained: usize,
    resets: u64,
}

impl TermTable {
    pub(super) fn new(bound: TermTableBound) -> Self {
        Self {
            bound,
            entries: Vec::new(),
            buckets: FastMap::default(),
            pending: Vec::new(),
            retained: 0,
            resets: 0,
        }
    }

    pub(super) const fn len(&self) -> usize {
        self.entries.len()
    }

    pub(super) const fn resets(&self) -> u64 {
        self.resets
    }

    fn find(&self, hash: u64, key: &Key<'_>) -> Option<&Entry> {
        let mut candidate = self.buckets.get(&hash).copied();
        while let Some(index) = candidate {
            let entry = &self.entries[index];
            if entry.owned.key() == *key {
                return Some(entry);
            }
            candidate = entry.next;
        }
        None
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.buckets.clear();
        self.retained = 0;
        self.resets += 1;
    }
}

const fn class_of(key: &Key<'_>) -> Class {
    match key {
        Key::Iri(_) => Class::Iri,
        Key::Blank(_) => Class::Blank,
        Key::Typed(..) | Key::Language(..) | Key::Value(_) => Class::Literal,
        Key::Triple(_) => Class::Triple,
    }
}

impl<W: Write> SegmentWriter<W> {
    /// Hold a term table that defines each term once and is emptied at `bound`.
    ///
    /// `intern_term` then returns the identifier of a term already defined
    /// without writing it, and `add_lines` appends rows that name terms by
    /// identifier. Memory grows with the distinct terms in the table, not with
    /// the rows appended. When the table reaches its bound it is emptied, and a
    /// term that arrives afterwards is defined again. Every frame the table
    /// writes declares arrival order, which admits a second definition.
    ///
    /// A writer that already holds a table keeps its entries, its pending
    /// definitions and its identifiers, and takes `bound` as the new bound; a
    /// table above a lowered bound is emptied at the next new term.
    ///
    /// # Errors
    /// Returns an error when the table cannot be allocated.
    pub fn with_term_table(mut self, bound: TermTableBound) -> Result<Self, SegmentWriteError> {
        match &mut self.live {
            Some(table) => table.bound = bound,
            None => {
                self.live = Some(try_boxed(TermTable::new(bound)).map_err(io::Error::other)?);
            }
        }
        Ok(self)
    }

    /// The entries the term table currently holds, or zero without a table.
    #[must_use]
    pub fn term_table_len(&self) -> usize {
        self.live.as_ref().map_or(0, |table| table.len())
    }

    /// The number of times the term table has been emptied at its bound.
    #[must_use]
    pub fn term_table_resets(&self) -> u64 {
        self.live.as_ref().map_or(0, |table| table.resets())
    }

    /// The identifier of `term`, defining it when the table does not hold it.
    ///
    /// A new definition is held until `add_lines`, `flush_terms`, `add_commit`
    /// or `add_rdf` writes it, or until 4,096 definitions have gathered.
    ///
    /// # Errors
    /// Returns an error when no term table was configured, a handle names an
    /// id this writer has not reserved or is not admitted by its position, a time value
    /// lies outside years 0001 through 9999, the identifiers are exhausted, or
    /// allocation or the sink fails. A sink failure prevents further appends.
    pub fn intern_term(&mut self, term: &LiveTerm<'_>) -> Result<TermHandle, SegmentWriteError> {
        self.ensure_open()?;
        self.with_table(|writer, table| writer.intern_in(table, term))
    }

    /// Write the definitions the table holds back.
    ///
    /// # Errors
    /// Returns an error when no term table was configured, or when the sink
    /// fails. A sink failure prevents further appends.
    pub fn flush_terms(&mut self) -> Result<(), SegmentWriteError> {
        self.ensure_open()?;
        self.with_table(Self::flush_in)
    }

    /// Append lines that name terms by handle.
    ///
    /// Pending definitions are written first. Lines are written as one frame
    /// per kind and 4,096 lines, in the order given within a kind, and the
    /// frames make no ordering claim. No line is written if any is refused.
    ///
    /// # Errors
    /// Returns an error when no term table was configured, a handle names an
    /// id this writer has not reserved or is not admitted by its position, or the sink
    /// fails. A sink failure prevents further appends.
    pub fn add_lines(&mut self, lines: &[LiveLine]) -> Result<(), SegmentWriteError> {
        self.ensure_open()?;
        self.with_table(|writer, table| {
            let reserved = writer.term_base + table.pending.len() as u128;
            for line in lines {
                check_line(*line, reserved)?;
            }
            writer.flush_in(table)?;
            let head = writer.head;
            let result = writer.write_lines_from(lines);
            if result.is_err() && writer.head != head {
                writer.head = None;
            }
            result
        })
    }

    pub(super) fn flush_pending_terms(&mut self) -> Result<(), SegmentWriteError> {
        if self.live.is_some() {
            self.flush_terms()?;
        }
        Ok(())
    }

    fn with_table<R>(
        &mut self,
        run: impl FnOnce(&mut Self, &mut TermTable) -> Result<R, SegmentWriteError>,
    ) -> Result<R, SegmentWriteError> {
        let mut table = self.live.take().ok_or(SegmentWriteError::TermTableAbsent)?;
        let result = run(self, &mut table);
        self.live = Some(table);
        result
    }

    fn intern_in(
        &mut self,
        table: &mut TermTable,
        term: &LiveTerm<'_>,
    ) -> Result<TermHandle, SegmentWriteError> {
        let reserved = self.term_base + table.pending.len() as u128;
        let key = match *term {
            LiveTerm::Iri(text) => Key::Iri(text),
            LiveTerm::Blank(label) => Key::Blank(label),
            LiveTerm::Typed { lexical, datatype } => {
                check(datatype, Position::Iri, reserved)?;
                Key::Typed(lexical, datatype.id)
            }
            LiveTerm::Language {
                lexical,
                language,
                direction,
            } => Key::Language(lexical, language, direction),
            LiveTerm::Triple([subject, predicate, object]) => {
                check_triple(subject, predicate, object, reserved)?;
                Key::Triple([subject.id, predicate.id, object.id])
            }
            LiveTerm::Value(value) => Key::Value(check_value(value)?),
        };
        let class = class_of(&key);
        let hash = hash_one(&key);
        if let Some(entry) = table.find(hash, &key) {
            return Ok(TermHandle {
                id: entry.id,
                class,
            });
        }
        let cost = key.payload() + ENTRY_COST;
        if !table.entries.is_empty()
            && (table.entries.len() >= table.bound.terms.get()
                || table.retained.saturating_add(cost) > table.bound.bytes.get())
        {
            self.flush_in(table)?;
            table.clear();
        } else if table.pending.len() >= FRAME_ROWS {
            self.flush_in(table)?;
        }
        let id = u64::try_from(self.term_base + table.pending.len() as u128)
            .map_err(|_| SegmentWriteError::DictionaryFull)?;
        let owned = key.own()?;
        table.entries.try_reserve(1).map_err(io::Error::other)?;
        table.buckets.try_reserve(1).map_err(io::Error::other)?;
        table.pending.try_reserve(1).map_err(io::Error::other)?;
        let index = table.entries.len();
        let next = table.buckets.insert(hash, index);
        table.entries.push(Entry { owned, id, next });
        table.pending.push(index);
        table.retained = table.retained.saturating_add(cost);
        Ok(TermHandle { id, class })
    }

    fn flush_in(&mut self, table: &mut TermTable) -> Result<(), SegmentWriteError> {
        if table.pending.is_empty() {
            return Ok(());
        }
        let first = u64::try_from(self.term_base).map_err(|_| SegmentWriteError::DictionaryFull)?;
        let mut definitions = Vec::new();
        definitions
            .try_reserve_exact(table.pending.len())
            .map_err(io::Error::other)?;
        definitions.extend(
            table
                .pending
                .iter()
                .map(|&index| table.entries[index].owned.definition()),
        );
        let head = self.head;
        let result = self.write_term_batch(&definitions, first, TermOrder::Arrival, 1);
        if result.is_err() && self.head != head {
            self.head = None;
        }
        result?;
        self.term_base += definitions.len() as u128;
        table.pending.clear();
        Ok(())
    }

    fn write_lines_from(&mut self, lines: &[LiveLine]) -> Result<(), SegmentWriteError> {
        let mut batch = Vec::new();
        batch
            .try_reserve(FRAME_ROWS.min(lines.len()))
            .map_err(io::Error::other)?;
        for kind in [
            FrameType::Quads,
            FrameType::ReifierBindings,
            FrameType::Annotations,
            FrameType::EmptyGraphs,
        ] {
            let mut rows = lines
                .iter()
                .filter(|line| line_frame(**line) == kind)
                .map(|line| row_of(*line));
            loop {
                batch.extend(rows.by_ref().take(FRAME_ROWS));
                if batch.is_empty() {
                    break;
                }
                self.write_row_batch(kind, &batch, RowOrder::Unordered)?;
                batch.clear();
            }
        }
        Ok(())
    }
}

fn check(handle: TermHandle, position: Position, reserved: u128) -> Result<(), SegmentWriteError> {
    if u128::from(handle.id) >= reserved {
        return Err(SegmentWriteError::TermHandle { id: handle.id });
    }
    if !position.admits(handle.class) {
        return Err(SegmentWriteError::TermPosition { id: handle.id });
    }
    Ok(())
}

fn check_triple(
    subject: TermHandle,
    predicate: TermHandle,
    object: TermHandle,
    reserved: u128,
) -> Result<(), SegmentWriteError> {
    check(subject, Position::Subject, reserved)?;
    check(predicate, Position::Iri, reserved)?;
    check(object, Position::Any, reserved)
}

fn check_graph(graph: Option<TermHandle>, reserved: u128) -> Result<(), SegmentWriteError> {
    graph.map_or(Ok(()), |graph| check(graph, Position::Subject, reserved))
}

fn check_line(line: LiveLine, reserved: u128) -> Result<(), SegmentWriteError> {
    match line {
        LiveLine::Quad([s, p, o], graph) | LiveLine::Annotation([s, p, o], _, graph) => {
            check_triple(s, p, o, reserved)?;
            check_graph(graph, reserved)
        }
        LiveLine::ReifierBinding([reifier, triple], graph) => {
            check(reifier, Position::Subject, reserved)?;
            check(triple, Position::Triple, reserved)?;
            check_graph(graph, reserved)
        }
        LiveLine::EmptyGraph(graph) => check(graph, Position::Subject, reserved),
    }
}

fn check_value(value: TypedValue<'_>) -> Result<Val<'_>, SegmentWriteError> {
    Ok(match value {
        TypedValue::Boolean(value) => Val::Boolean(value),
        TypedValue::Unsigned(value) => Val::Unsigned(value),
        TypedValue::Integer(value) => Val::Integer(value),
        TypedValue::Time {
            seconds,
            nanoseconds,
        } => {
            if seconds < EARLIEST_SECONDS {
                return Err(SegmentWriteError::TermTimeRange { seconds });
            }
            purrdf_xsd::rfc3339::format(seconds, nanoseconds)
                .map_err(SegmentWriteError::TermTime)?;
            Val::Time(seconds, nanoseconds)
        }
        TypedValue::Octets(bytes) => Val::Octets(bytes),
    })
}

/// Seconds from the epoch to 0001-01-01T00:00:00Z.
const EARLIEST_SECONDS: i64 = -62_135_596_800;

const fn line_frame(line: LiveLine) -> FrameType {
    match line {
        LiveLine::Quad(..) => FrameType::Quads,
        LiveLine::ReifierBinding(..) => FrameType::ReifierBindings,
        LiveLine::Annotation(..) => FrameType::Annotations,
        LiveLine::EmptyGraph(_) => FrameType::EmptyGraphs,
    }
}

fn row_of(line: LiveLine) -> Row {
    let id = |handle: TermHandle| handle.id;
    match line {
        LiveLine::Quad(terms, graph) => Row::Quad(terms.map(id), graph.map(id)),
        LiveLine::ReifierBinding(terms, graph) => Row::ReifierBinding(terms.map(id), graph.map(id)),
        LiveLine::Annotation(terms, count, graph) => {
            Row::Annotation(terms.map(id), count, graph.map(id))
        }
        LiveLine::EmptyGraph(graph) => Row::EmptyGraph(graph.id),
    }
}
