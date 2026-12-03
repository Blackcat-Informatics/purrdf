// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use super::rdf::RdfFrameSink;
use core::cmp::Ordering;
use std::io::{self, Write};

use crate::v2::fields::push;
use crate::v2::parity::RecordingWriter;
use crate::v2::references::LeafNode;
use crate::v2::{
    ContentLabelling, FrameType, Line, LiteralValue, RdfFold, RdfGraph, ReferenceFold,
    ResolvedLeaf, Row, RowOrder, Suppression, Term, TermId, TermOrder, ValueName,
};

use super::rdf::{BlankLabel, Definition, Form, line_kind, wire_row, write_value};
use super::{SegmentWriteError, SegmentWriter};

// The frame budget, row count, restart group and literal thresholds of P7 §4.2.
const TERM_BUDGET: u128 = 4_194_304;
pub(super) const ROW_COUNT: usize = 1_048_576;
const RESTART_GROUP: usize = 64;
const LEXICAL_THRESHOLD: usize = 1_048_576;
const OCTETS_THRESHOLD: usize = 524_288;
const ROW_KINDS: [FrameType; 4] = [
    FrameType::Quads,
    FrameType::ReifierBindings,
    FrameType::Annotations,
    FrameType::EmptyGraphs,
];

#[derive(Clone, Copy, Default)]
struct Slot<'a> {
    used: bool,
    depth: usize,
    wire_id: Option<u64>,
    value: Option<&'a LiteralValue>,
}

pub(in crate::v2) struct Dictionary<'a> {
    slots: Vec<Slot<'a>>,
    terms: Vec<Definition<'a>>,
    pub(super) values: Vec<(ValueName, &'a [u8])>,
}

impl<'a> Dictionary<'a> {
    pub(super) fn new(
        rdf: &'a RdfFold,
        references: &ReferenceFold,
        blank_label: impl Fn(u64, &'a [u8]) -> Result<BlankLabel<'a>, SegmentWriteError>,
    ) -> Result<Self, SegmentWriteError> {
        Self::build(rdf, references, blank_label, false)
    }

    pub(in crate::v2) fn for_delivery(
        graph: &'a RdfGraph<'_>,
        labels: Option<&ContentLabelling>,
    ) -> Result<Self, SegmentWriteError> {
        let Some(labels) = labels else {
            return Self::build(
                &graph.rdf,
                &graph.references,
                |_, label| Ok(BlankLabel::Stored(label)),
                true,
            );
        };
        Self::with_positions(&graph.rdf, &graph.references, labels, None)
    }

    pub(super) fn with_positions(
        rdf: &'a RdfFold,
        references: &ReferenceFold,
        labels: &ContentLabelling,
        scope: Option<u64>,
    ) -> Result<Self, SegmentWriteError> {
        let positions = labels.blank_positions(|ordinal, label| Ok((ordinal, label)))?;
        Self::new(rdf, references, |ordinal, label| {
            positions
                .get(&(scope.unwrap_or(ordinal), label))
                .copied()
                .map(BlankLabel::position)
                .ok_or(SegmentWriteError::IncompleteFold)
        })
    }

    fn build(
        rdf: &'a RdfFold,
        references: &ReferenceFold,
        blank_label: impl Fn(u64, &'a [u8]) -> Result<BlankLabel<'a>, SegmentWriteError>,
        source_order: bool,
    ) -> Result<Self, SegmentWriteError> {
        let (slots, _) = marked_slots(rdf, references)?;

        let count = slots.iter().filter(|slot| slot.used).count();
        let mut dictionary = Self {
            slots,
            terms: Vec::new(),
            values: Vec::new(),
        };
        dictionary
            .terms
            .try_reserve_exact(count)
            .map_err(io::Error::other)?;
        let mut iris = Vec::new();
        for (index, term) in rdf.terms().enumerate() {
            if dictionary.slots[index].used
                && let Term::Iri(text) = term
            {
                push(&mut iris, (text.as_ref(), index)).map_err(io::Error::other)?;
            }
        }
        iris.sort_unstable_by_key(|&(text, _)| text);
        for (text, index) in iris {
            dictionary.assign(index, Definition::Iri(text));
        }

        let mut literals_and_blanks = Vec::new();
        let mut triples = Vec::new();
        for (index, term) in rdf.terms().enumerate() {
            let slot = dictionary.slots[index];
            if !slot.used || slot.wire_id.is_some() {
                continue;
            }
            let definition = match term {
                Term::Iri(_) => unreachable!("used IRIs have already been assigned"),
                Term::Typed { lexical, datatype } => match slot.value {
                    Some(LiteralValue::Octets(octets)) if octets.len() >= OCTETS_THRESHOLD => {
                        Definition::ValueRef(dictionary.value(octets)?)
                    }
                    Some(value) => Definition::Value(value),
                    None => dictionary.literal(lexical, Form::Typed(dictionary.id(*datatype)?))?,
                },
                Term::Language {
                    lexical,
                    language,
                    direction,
                } => dictionary.literal(lexical, Form::language(language, *direction))?,
                Term::Blank { segment, label } => Definition::Blank(blank_label(*segment, label)?),
                Term::Triple(terms) => {
                    let depth = 1 + terms
                        .iter()
                        .map(|term| dictionary.slots[term.index()].depth)
                        .max()
                        .expect("the triple has three components");
                    dictionary.slots[index].depth = depth;
                    push(&mut triples, (depth, index, *terms)).map_err(io::Error::other)?;
                    continue;
                }
            };
            push(&mut literals_and_blanks, (index, definition)).map_err(io::Error::other)?;
        }
        literals_and_blanks.sort_unstable_by(|&(a, left), &(b, right)| {
            if source_order
                && let (Definition::Blank(left), Definition::Blank(right)) = (left, right)
            {
                // The array head is common. Shortest uints sort numerically, and
                // the definite byte-string head sorts by length before its bytes.
                let left = left.bytes();
                let right = right.bytes();
                let ordinal = |index| match rdf.term(TermId::from_index(index)) {
                    Some(Term::Blank { segment, .. }) => *segment,
                    _ => unreachable!("a blank definition comes from a blank term"),
                };
                return (ordinal(a), left.len(), left).cmp(&(ordinal(b), right.len(), right));
            }
            compare(left, right)
        });
        for (index, definition) in literals_and_blanks {
            dictionary.assign(index, definition);
        }

        triples.sort_unstable_by_key(|&(depth, _, _)| depth);
        let mut assigned = Vec::new();
        for depth in triples.chunk_by(|a, b| a.0 == b.0) {
            assigned
                .try_reserve_exact(depth.len())
                .map_err(io::Error::other)?;
            for &(_, index, [s, p, o]) in depth {
                let terms = [dictionary.id(s)?, dictionary.id(p)?, dictionary.id(o)?];
                assigned.push((terms, index));
            }
            assigned.sort_unstable();
            for &(terms, index) in &assigned {
                dictionary.assign(index, Definition::Triple(terms));
            }
            assigned.clear();
        }
        Ok(dictionary)
    }

    fn assign(&mut self, index: usize, definition: Definition<'a>) {
        self.slots[index].wire_id = Some(self.terms.len() as u64);
        self.terms.push(definition);
    }

    fn literal(
        &mut self,
        lexical: &'a str,
        form: Form<'a>,
    ) -> Result<Definition<'a>, SegmentWriteError> {
        Ok(if lexical.len() >= LEXICAL_THRESHOLD {
            Definition::LiteralRef(self.value(lexical.as_bytes())?, form)
        } else {
            Definition::Literal(lexical, form)
        })
    }

    fn value(&mut self, bytes: &'a [u8]) -> io::Result<ValueName> {
        let name = ValueName::of(bytes);
        push(&mut self.values, (name, bytes)).map_err(io::Error::other)?;
        Ok(name)
    }

    pub(in crate::v2) fn id(&self, term: TermId) -> Result<u64, SegmentWriteError> {
        self.slots
            .get(term.index())
            .and_then(|slot| slot.wire_id)
            .ok_or_else(|| foreign_term(term))
    }

    pub(in crate::v2) fn into_places(self) -> Result<Vec<Option<u64>>, io::Error> {
        let mut places = Vec::new();
        places
            .try_reserve_exact(self.slots.len())
            .map_err(io::Error::other)?;
        places.extend(self.slots.into_iter().map(|slot| slot.wire_id));
        Ok(places)
    }

    pub(in crate::v2) fn ordered_lines(&self, graph: &RdfGraph<'_>) -> io::Result<Vec<Line>> {
        let mut lines = Vec::new();
        for kind in ROW_KINDS {
            Self::append_rows(
                &graph.rdf,
                kind,
                &mut lines,
                |line| line,
                |line| self.wire(*line),
            )?;
        }
        Ok(lines)
    }

    fn wire(&self, line: Line) -> Row {
        wire_row(line, |term| {
            // Every line member was checked and marked before assigning IDs.
            self.slots[term.index()]
                .wire_id
                .expect("a line member has an assigned ID")
        })
    }

    fn append_rows<T>(
        rdf: &RdfFold,
        kind: FrameType,
        output: &mut Vec<T>,
        project: impl Fn(Line) -> T,
        wire: impl Fn(&T) -> Row,
    ) -> io::Result<()> {
        let start = output.len();
        for line in rdf.lines().filter(|&line| line_kind(line) == kind) {
            push(output, project(line)).map_err(io::Error::other)?;
        }
        output[start..].sort_unstable_by_key(|item| wire(item).order_key());
        Ok(())
    }

    pub(super) fn write_rdf<W: Write>(
        &self,
        rdf: &RdfFold,
        writer: &mut SegmentWriter<W>,
    ) -> Result<(), SegmentWriteError> {
        let mut start = 0;
        let mut weight = 0;
        for (index, &term) in self.terms.iter().enumerate() {
            let term_weight = weight_of(term)?;
            if start != index && weight + term_weight > TERM_BUDGET {
                self.write_terms(start, index, writer)?;
                start = index;
                weight = 0;
            }
            weight += term_weight;
        }
        if start < self.terms.len() {
            self.write_terms(start, self.terms.len(), writer)?;
        }

        let mut batch = Vec::new();
        for kind in ROW_KINDS {
            Self::append_rows(rdf, kind, &mut batch, |line| self.wire(line), |row| *row)?;
            for rows in batch.chunks(ROW_COUNT) {
                writer.write_row_batch(kind, rows, RowOrder::Canonical)?;
            }
            batch.clear();
        }
        Ok(())
    }

    fn write_terms<W: Write>(
        &self,
        start: usize,
        end: usize,
        writer: &mut SegmentWriter<W>,
    ) -> Result<(), SegmentWriteError> {
        writer.write_term_batch(
            &self.terms[start..end],
            start as u64,
            TermOrder::Canonical,
            RESTART_GROUP,
        )
    }
}

fn foreign_term(term: TermId) -> SegmentWriteError {
    SegmentWriteError::ReferenceTerm(crate::v2::FoldError::TermHandle(term))
}

fn mark(slots: &mut [Slot<'_>], term: TermId) -> Result<(), SegmentWriteError> {
    slots
        .get_mut(term.index())
        .ok_or_else(|| foreign_term(term))?
        .used = true;
    Ok(())
}

fn marked_slots<'a>(
    rdf: &'a RdfFold,
    references: &ReferenceFold,
) -> Result<(Vec<Slot<'a>>, bool), SegmentWriteError> {
    let mut slots = Vec::new();
    let count = rdf.terms().len();
    slots.try_reserve_exact(count).map_err(io::Error::other)?;
    slots.resize(count, Slot::default());
    let all_named = mark_roots(rdf, references, &mut slots)?;

    // A fold's arena defines every dependency before the term that uses it.
    for (index, term) in rdf.terms().enumerate().rev() {
        if !slots[index].used {
            continue;
        }
        match term {
            Term::Typed { datatype, .. } if slots[index].value.is_none() => {
                mark(&mut slots, *datatype)?;
            }
            Term::Triple(terms) => {
                for &term in terms {
                    mark(&mut slots, term)?;
                }
            }
            _ => {}
        }
    }
    Ok((slots, all_named))
}

/// Count the sized dictionary declarations of a constructed conversion
/// fold. Its references are term handles, so no reference leaf carries an
/// inline nested triple. Used arena entries match the canonical writer.
pub(super) fn constructed_term_size(
    rdf: &RdfFold,
    references: &ReferenceFold,
) -> Result<u128, SegmentWriteError> {
    let (slots, all_named) = marked_slots(rdf, references)?;
    if !all_named {
        return Err(SegmentWriteError::IncompleteFold);
    }
    Ok(rdf.terms().zip(slots).filter(|(term, slot)| {
        slot.used
            && (slot.value.is_some()
                || matches!(term, Term::Triple([_, _, object]) if matches!(rdf.term(*object), Some(Term::Triple(_)))))
    }).count() as u128)
}

fn mark_roots<'a>(
    rdf: &'a RdfFold,
    references: &ReferenceFold,
    slots: &mut [Slot<'a>],
) -> Result<bool, SegmentWriteError> {
    for line in rdf.lines() {
        let (terms, graph): (&[TermId], _) = match &line {
            Line::Quad(terms, graph) | Line::Annotation(terms, _, graph) => (terms, *graph),
            Line::ReifierBinding(terms, graph) => (terms, *graph),
            Line::EmptyGraph(graph) => (core::slice::from_ref(graph), None),
        };
        for term in terms.iter().copied().chain(graph) {
            mark(slots, term)?;
        }
    }
    for (term, value) in rdf.values() {
        mark(slots, *term)?;
        slots[term.index()].value = Some(value);
    }
    let mut all_named = true;
    let mut leaf = |leaf: &ResolvedLeaf| -> Result<(), SegmentWriteError> {
        all_named &= matches!(leaf, ResolvedLeaf::Named(_));
        leaf.visit(
            |node| {
                if let LeafNode::Term(term) = node {
                    mark(slots, term)?;
                }
                Ok(())
            },
            |cause| io::Error::other(cause).into(),
        )
    };
    for binding in &references.bindings {
        leaf(&binding.term)?;
    }
    for claim in &references.suppressions {
        let (terms, graph): (&[ResolvedLeaf], _) = match &claim.entry {
            Suppression::Term(term) | Suppression::Reifier(term) | Suppression::Graph(term) => {
                (core::slice::from_ref(term), None)
            }
            Suppression::Quad(terms, graph) | Suppression::Annotation(terms, graph) => {
                (terms, graph.as_ref())
            }
            Suppression::ReifierBinding(terms, graph) => (terms, graph.as_ref()),
            Suppression::Binding(binding) => (core::slice::from_ref(&binding.term), None),
            Suppression::Blob(_) => continue,
        };
        for term in terms.iter().chain(graph) {
            leaf(term)?;
        }
    }
    Ok(all_named)
}

fn weight_of(term: Definition<'_>) -> io::Result<u128> {
    let length = match term {
        Definition::Iri(text) | Definition::Literal(text, _) => text.len() as u128,
        Definition::Blank(label) => label.bytes().len() as u128,
        Definition::Value(value) => {
            let mut length = 0;
            write_value(
                &mut RecordingWriter {
                    sink: &mut io::sink(),
                    recorder: None,
                    length: Some(&mut length),
                },
                value,
            )?;
            u128::from(length)
        }
        Definition::Triple(_) | Definition::LiteralRef(..) | Definition::ValueRef(_) => 0,
    };
    Ok(length + 8)
}

fn compare(left: Definition<'_>, right: Definition<'_>) -> Ordering {
    match (left, right) {
        (Definition::Literal(a, af), Definition::Literal(b, bf)) => (a, af).cmp(&(b, bf)),
        (Definition::LiteralRef(a, af), Definition::LiteralRef(b, bf)) => {
            (a.digest, a.length, af).cmp(&(b.digest, b.length, bf))
        }
        (Definition::Value(a), Definition::Value(b)) => value_order(a).cmp(&value_order(b)),
        (Definition::ValueRef(a), Definition::ValueRef(b)) => {
            (a.digest, a.length).cmp(&(b.digest, b.length))
        }
        (Definition::Blank(a), Definition::Blank(b)) => a.bytes().cmp(b.bytes()),
        _ => kind_order(left).cmp(&kind_order(right)),
    }
}

const fn kind_order(definition: Definition<'_>) -> u8 {
    match definition {
        Definition::Iri(_) => 1,
        Definition::Literal(..) => 2,
        Definition::LiteralRef(..) => 3,
        Definition::Value(_) => 4,
        Definition::ValueRef(_) => 5,
        Definition::Blank(_) => 6,
        Definition::Triple(_) => 7,
    }
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum ValueOrder<'a> {
    Boolean(bool),
    Unsigned(u64),
    Integer(i128),
    Time(i64, u32),
    Octets(&'a [u8]),
}

fn value_order(value: &LiteralValue) -> ValueOrder<'_> {
    match value {
        LiteralValue::Boolean(value) => ValueOrder::Boolean(*value),
        LiteralValue::Unsigned(value) => ValueOrder::Unsigned(*value),
        LiteralValue::Integer(value) => ValueOrder::Integer(*value),
        LiteralValue::Time(seconds, nanoseconds) => ValueOrder::Time(*seconds, *nanoseconds),
        LiteralValue::Octets(bytes) => ValueOrder::Octets(bytes),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v2::{ReadLabellingLimits, ReadLimits, SignatureInputs, read_with_file_outcome};

    #[test]
    fn refused_delivery_compares_encoded_blank_names_not_raw_labels() {
        let mut writer = SegmentWriter::new(Vec::new()).expect("the header writes");
        writer
            .write_term_batch(
                &[
                    Definition::Iri("http://example.org/p"),
                    Definition::Iri("http://example.org/o"),
                    Definition::Blank(BlankLabel::Stored(b"aa")),
                    Definition::Blank(BlankLabel::Stored(b"b")),
                ],
                0,
                TermOrder::Arrival,
                1,
            )
            .expect("the source terms write");
        writer
            .write_row_batch(
                FrameType::Quads,
                &[Row::Quad([2, 0, 1], None), Row::Quad([1, 0, 3], None)],
                RowOrder::Unordered,
            )
            .expect("the source rows write");
        writer.add_commit().expect("the source closes");
        let source = writer.into_inner();
        let keys = SignatureInputs::default();
        let ranks = |lines_per_fold| {
            let limits = ReadLimits {
                labelling: Some(ReadLabellingLimits {
                    lines_per_fold,
                    ..ReadLabellingLimits::default()
                }),
                ..ReadLimits::default()
            };
            let result =
                read_with_file_outcome(&source, limits, &keys, None).expect("the source opens");
            let content = result
                .ordered_content()
                .expect("the content orders")
                .expect("the fold exists");
            [TermId::from_index(2), TermId::from_index(3)].map(|id| content.term_place(id))
        };
        // The byte-string heads (length 1 versus 2) decide before the label bytes.
        assert_eq!(ranks(1), [Some(3), Some(2)]);
        assert_eq!(ranks(2), [Some(2), Some(3)]);
    }
}
