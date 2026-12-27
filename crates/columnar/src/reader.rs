// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Strict five-table columnar-to-RDF reconstruction.

use purrdf_core::QuadIds;
use std::collections::BTreeMap;
use std::str;
use std::sync::Arc;

use purrdf_core::langtag::is_identity_folded;
use purrdf_core::{
    BlankScope, ContentDigest, ContentStore, LossLedger, RdfDataset, RdfDatasetBuilder, RdfLiteral,
    RdfTextDirection, TermId,
};

use crate::column::Int64Column;
use crate::dictionary::{TermDictionary, TermRecord};
use crate::error::{ColumnarError, ReaderReason};
use crate::files::ParquetFiles;
use crate::ordinal::{ColumnarOrdinal, ColumnarOrdinalRead, ColumnarOrdinalValue, OrdinalCapture};
use crate::parquet::{ColumnValues, TableData, TableReader, bounded_row_capacity};
use crate::schema::Table;

#[cfg(test)]
use crate::parquet::read_table;

type QuadRow = (usize, usize, usize, Option<usize>);
type ReifierRow = (usize, usize, usize, usize, Option<usize>);

/// The result of a complete Parquet-to-RDF conversion.
#[derive(Debug, Clone)]
pub struct ColumnarRead {
    /// Reconstructed, structurally validated RDF 1.2 dataset.
    pub dataset: Arc<RdfDataset>,
    /// Reconstructed and digest-verified content-addressed payloads.
    pub blobs: ContentStore,
    /// Losses observed while reconstructing the dataset.
    pub losses: LossLedger,
}

/// Read PurRDF's exact five-table Parquet profile back into RDF and blob values.
///
/// This is deliberately not a general Parquet reader. In addition to validating
/// the physical file profile, it enforces the canonical dictionary and row order,
/// rejects dangling or contradictory references, verifies every blob digest, and
/// runs the reconstructed dataset through the kernel's structural validator.
///
/// # Errors
///
/// Returns [`ColumnarError`] for malformed Parquet, schema/profile drift, safety
/// physical size exhaustion, invalid UTF-8 or RDF term records, non-canonical ordering,
/// invalid references, blob digest mismatches, or RDF positional violations.
pub fn read(files: &ParquetFiles) -> Result<ColumnarRead, ColumnarError> {
    Ok(read_with_ordinals(files, &[])?.into_read())
}

/// Complete the same strict read while retaining only requested original rows.
///
/// Every file and row is validated even after all requests have been captured.
/// Original table indices are translated through the actual dictionary-to-kernel
/// map during reconstruction; reconstructed dataset iteration is never an ordinal.
///
/// # Errors
/// Returns the original strict-read failure, or a typed out-of-range request.
pub fn read_with_ordinals(
    files: &ParquetFiles,
    requested: &[ColumnarOrdinal],
) -> Result<ColumnarOrdinalRead, ColumnarError> {
    let mut capture = OrdinalCapture::new(requested);
    let dictionary = Dictionary::decode(TableReader::open(files.get(Table::Terms), Table::Terms)?)?;
    let mut builder = RdfDatasetBuilder::new();
    let ids = dictionary.intern_into(&mut builder)?;
    for (index, &id) in ids.iter().enumerate() {
        capture.capture(
            ColumnarOrdinal::Term(index as u64),
            ColumnarOrdinalValue::Term(id),
        );
    }
    let mut row_counts = [dictionary.records.len(), 0, 0, 0];
    for (index, named) in dictionary.named_graphs.iter().enumerate() {
        if *named {
            builder.declare_named_graph(ids[index])?;
        }
    }
    for (table_index, table) in [Table::Quads, Table::Reifiers, Table::Annotations]
        .into_iter()
        .enumerate()
    {
        let mut reader = TableReader::open(files.get(table), table)?;
        let mut offset = 0;
        let mut previous_quad = None;
        let mut previous_reifier = None;
        while let Some(group) = reader.next_group()? {
            if table == Table::Reifiers {
                for (index, row) in decode_reifier_rows(&group, &dictionary.named_graphs, offset)?
                    .into_iter()
                    .enumerate()
                {
                    advance_order(&mut previous_reifier, row, "reifier row order")?;
                    let (reifier, s, p, o, g) = row;
                    let triple = dictionary.triple_ids.get(&(s, p, o)).ok_or_else(|| {
                        ColumnarError::reader_malformed(
                            "reifier binding",
                            ReaderReason::MissingTriple,
                        )
                    })?;
                    capture.capture(
                        ColumnarOrdinal::Reifier((offset + index) as u64),
                        ColumnarOrdinalValue::Reifier {
                            reifier: ids[reifier],
                            triple: ids[*triple],
                            graph: g.map(|id| ids[id]),
                        },
                    );
                    builder.push_reifier_in_graph(
                        ids[reifier],
                        ids[*triple],
                        g.map(|id| ids[id]),
                    )?;
                }
            } else {
                for (index, row) in decode_quad_rows(&group, &dictionary.named_graphs, offset)?
                    .into_iter()
                    .enumerate()
                {
                    advance_order(&mut previous_quad, row, "quad-like row order")?;
                    let (s, p, o, g) = row;
                    let quad = QuadIds {
                        s: ids[s],
                        p: ids[p],
                        o: ids[o],
                        g: g.map(|id| ids[id]),
                    };
                    if table == Table::Quads {
                        capture.capture(
                            ColumnarOrdinal::Quad((offset + index) as u64),
                            ColumnarOrdinalValue::Quad(quad),
                        );
                        builder.push_quad(ids[s], ids[p], ids[o], g.map(|id| ids[id]))?;
                    } else {
                        capture.capture(
                            ColumnarOrdinal::Annotation((offset + index) as u64),
                            ColumnarOrdinalValue::Annotation(quad),
                        );
                        builder.push_annotation_in_graph(
                            ids[s],
                            ids[p],
                            ids[o],
                            g.map(|id| ids[id]),
                        )?;
                    }
                }
            }
            offset += group.row_count;
        }
        row_counts[table_index + 1] = offset;
    }
    let mut blobs = ContentStore::new();
    let mut reader = TableReader::open(files.get(Table::Blobs), Table::Blobs)?;
    let mut previous = None;
    let mut offset = 0;
    while let Some(group) = reader.next_group()? {
        let rows = group.row_count;
        decode_blobs_into(group, &mut blobs, &mut previous)
            .map_err(|error| at_offset(error, offset))?;
        offset += rows;
    }
    let dataset = builder.freeze().map_err(ColumnarError::Reconstruction)?;
    capture.row_counts(row_counts);
    capture.finish(ColumnarRead {
        dataset,
        blobs,
        losses: LossLedger::default(),
    })
}

fn advance_order<T: Ord + Copy>(
    previous: &mut Option<T>,
    row: T,
    context: &'static str,
) -> Result<(), ColumnarError> {
    if previous.is_some_and(|value| value >= row) {
        return Err(ColumnarError::reader_malformed(
            context,
            ReaderReason::RowOrder,
        ));
    }
    *previous = Some(row);
    Ok(())
}

/// Preserve table-global source coordinates when a group-local scalar refuses.
fn at_offset(mut error: ColumnarError, offset: usize) -> ColumnarError {
    if let ColumnarError::Reader { reason, .. } = &mut error {
        use ReaderReason::{
            DenseId, DigestCase, DigestOrder, DigestShape, DigestUtf8, DirectionWithoutLanguage,
            ExpectedNull, GraphId, GraphName, LanguageDatatype, LanguageTag, LiteralDatatype,
            MissingGraph, NamedGraphFlag, Null, RowUtf8, Scope, TermId, TermReference,
            UndeclaredGraph,
        };
        match reason {
            NamedGraphFlag { row, .. }
            | GraphName { row }
            | DenseId { row, .. }
            | Scope { row, .. }
            | LiteralDatatype { row }
            | LanguageTag { row, .. }
            | LanguageDatatype { row, .. }
            | DirectionWithoutLanguage { row }
            | DigestUtf8 { row, .. }
            | DigestShape { row, .. }
            | DigestCase { row, .. }
            | DigestOrder { row, .. }
            | Null { row }
            | RowUtf8 { row, .. }
            | TermId { row, .. }
            | TermReference { row, .. }
            | GraphId { row, .. }
            | MissingGraph { row, .. }
            | UndeclaredGraph { row, .. }
            | ExpectedNull { row } => *row += offset,
            _ => {}
        }
    } else if let ColumnarError::BlobContent { row, .. } = &mut error {
        *row += offset;
    }
    error
}

struct Dictionary {
    records: Vec<TermRecord>,
    postorder: Vec<usize>,
    named_graphs: Vec<bool>,
    triple_ids: BTreeMap<(usize, usize, usize), usize>,
}

impl Dictionary {
    fn decode(mut reader: TableReader<'_>) -> Result<Self, ColumnarError> {
        let total = reader.row_count();
        let mut records = Vec::new();
        let mut named_graphs = Vec::new();
        while let Some(data) = reader.next_group()? {
            let offset = records.len();
            let group = parse_term_records(&data, total, offset)
                .map_err(|error| at_offset(error, offset))?;
            let mut flags = int_column(&data, 10)?.rows();
            for (row, record) in group.iter().enumerate() {
                let global = offset + row;
                let flag = required_i64(flags.next_row(), global, "terms.named_graph")?;
                let named = match flag {
                    0 => false,
                    1 => true,
                    _ => {
                        return Err(ColumnarError::reader_malformed(
                            "terms.named_graph",
                            ReaderReason::NamedGraphFlag { row: global, flag },
                        ));
                    }
                };
                if named && !matches!(record, TermRecord::Iri(_) | TermRecord::Blank { .. }) {
                    return Err(ColumnarError::reader_malformed(
                        "terms.named_graph",
                        ReaderReason::GraphName { row: global },
                    ));
                }
                named_graphs.push(named);
            }
            records.extend(group);
        }
        let resolved = resolve_term_records(&records)?;
        for pair in resolved.identities.windows(2) {
            if !resolved.dictionary.compare(pair[0], pair[1]).is_lt() {
                return Err(ColumnarError::reader_malformed(
                    "term dictionary order",
                    ReaderReason::RowOrder,
                ));
            }
        }
        let triple_ids = records
            .iter()
            .enumerate()
            .filter_map(|(id, record)| match *record {
                TermRecord::Triple { s, p, o } => Some(((s, p, o), id)),
                _ => None,
            })
            .collect();
        Ok(Self {
            records,
            postorder: resolved.postorder,
            named_graphs,
            triple_ids,
        })
    }

    /// The DFS completion order matches the original dependency-first native
    /// interning sequence, including forward references in wire order.
    fn intern_into(&self, builder: &mut RdfDatasetBuilder) -> Result<Vec<TermId>, ColumnarError> {
        let mut ids = vec![None; self.records.len()];
        for &index in &self.postorder {
            let child = |index: usize| ids[index].expect("dependency already interned");
            let id = match &self.records[index] {
                TermRecord::Iri(iri) => builder.intern_iri(iri)?,
                TermRecord::Blank { label, scope } => builder.intern_blank(label, *scope)?,
                TermRecord::Literal {
                    lexical,
                    datatype,
                    language,
                    direction,
                } => {
                    let TermRecord::Iri(datatype) = &self.records[*datatype] else {
                        unreachable!("literal datatype already validated")
                    };
                    builder.intern_literal(RdfLiteral {
                        lexical_form: lexical.clone(),
                        datatype: Some(datatype.clone()),
                        language: language.clone(),
                        direction: *direction,
                    })?
                }
                TermRecord::Triple { s, p, o } => {
                    builder.intern_triple(child(*s), child(*p), child(*o))?
                }
            };
            ids[index] = Some(id);
        }
        Ok(ids
            .into_iter()
            .map(|id| id.expect("every record resolved"))
            .collect())
    }
}

/// One term row's nullable `INT64` cells, read from each column's rows in step.
#[derive(Debug, Clone, Copy)]
struct TermInts {
    datatype: Option<i64>,
    direction: Option<i64>,
    scope: Option<i64>,
    triple_s: Option<i64>,
    triple_p: Option<i64>,
    triple_o: Option<i64>,
}

fn parse_term_records(
    data: &TableData,
    term_count: usize,
    offset: usize,
) -> Result<Vec<TermRecord>, ColumnarError> {
    let mut ids = int_column(data, 0)?.rows();
    let mut kinds = int_column(data, 1)?.rows();
    let lex = bytes_column(data, 2)?;
    let mut datatypes = int_column(data, 3)?.rows();
    let languages = bytes_column(data, 4)?;
    let mut directions = int_column(data, 5)?.rows();
    let mut scopes = int_column(data, 6)?.rows();
    let mut triple_subjects = int_column(data, 7)?.rows();
    let mut triple_predicates = int_column(data, 8)?.rows();
    let mut triple_objects = int_column(data, 9)?.rows();
    let mut records = Vec::with_capacity(bounded_row_capacity(data.row_count));

    for row in 0..data.row_count {
        let id = ids.next_row();
        let kind = kinds.next_row();
        let ints = TermInts {
            datatype: datatypes.next_row(),
            direction: directions.next_row(),
            scope: scopes.next_row(),
            triple_s: triple_subjects.next_row(),
            triple_p: triple_predicates.next_row(),
            triple_o: triple_objects.next_row(),
        };
        let id = required_i64(id, row, "terms.id")?;
        if id != (offset + row) as i64 {
            return Err(ColumnarError::reader_malformed(
                "terms.id",
                ReaderReason::DenseId { row, id },
            ));
        }
        let kind = required_i64(kind, row, "terms.kind")?;
        records.push(match kind {
            0 => parse_iri_record(row, lex, languages, ints)?,
            1 => parse_literal_record(row, term_count, lex, languages, ints)?,
            2 => parse_blank_record(row, lex, languages, ints)?,
            3 => parse_triple_record(row, term_count, lex, languages, ints)?,
            _ => {
                return Err(ColumnarError::Unsupported {
                    context: "terms.kind",
                    value: kind,
                });
            }
        });
    }
    Ok(records)
}

fn parse_iri_record(
    row: usize,
    lex: &[Option<Vec<u8>>],
    languages: &[Option<Vec<u8>>],
    ints: TermInts,
) -> Result<TermRecord, ColumnarError> {
    ensure_null_i64(row, ints.datatype, "terms.datatype")?;
    ensure_null_bytes(row, languages, "terms.lang")?;
    ensure_null_i64(row, ints.direction, "terms.direction")?;
    ensure_null_i64(row, ints.scope, "terms.scope")?;
    ensure_null_i64(row, ints.triple_s, "terms.triple_s")?;
    ensure_null_i64(row, ints.triple_p, "terms.triple_p")?;
    ensure_null_i64(row, ints.triple_o, "terms.triple_o")?;
    Ok(TermRecord::Iri(required_utf8(lex, row, "terms.lex")?))
}

fn parse_literal_record(
    row: usize,
    term_count: usize,
    lex: &[Option<Vec<u8>>],
    languages: &[Option<Vec<u8>>],
    ints: TermInts,
) -> Result<TermRecord, ColumnarError> {
    ensure_null_i64(row, ints.scope, "terms.scope")?;
    ensure_null_i64(row, ints.triple_s, "terms.triple_s")?;
    ensure_null_i64(row, ints.triple_p, "terms.triple_p")?;
    ensure_null_i64(row, ints.triple_o, "terms.triple_o")?;
    let direction = match ints.direction {
        None => None,
        Some(0) => Some(RdfTextDirection::Ltr),
        Some(1) => Some(RdfTextDirection::Rtl),
        Some(value) => {
            return Err(ColumnarError::Unsupported {
                context: "terms.direction",
                value,
            });
        }
    };
    Ok(TermRecord::Literal {
        lexical: required_utf8(lex, row, "terms.lex")?,
        datatype: required_term_ref(ints.datatype, row, term_count, "terms.datatype")?,
        language: optional_utf8(languages, row, "terms.lang")?,
        direction,
    })
}

fn parse_blank_record(
    row: usize,
    lex: &[Option<Vec<u8>>],
    languages: &[Option<Vec<u8>>],
    ints: TermInts,
) -> Result<TermRecord, ColumnarError> {
    ensure_null_i64(row, ints.datatype, "terms.datatype")?;
    ensure_null_bytes(row, languages, "terms.lang")?;
    ensure_null_i64(row, ints.direction, "terms.direction")?;
    ensure_null_i64(row, ints.triple_s, "terms.triple_s")?;
    ensure_null_i64(row, ints.triple_p, "terms.triple_p")?;
    ensure_null_i64(row, ints.triple_o, "terms.triple_o")?;
    let scope = required_i64(ints.scope, row, "terms.scope")?;
    let scope = u32::try_from(scope).map_err(|cause| {
        ColumnarError::reader_malformed("terms.scope", ReaderReason::Scope { row, scope, cause })
    })?;
    Ok(TermRecord::Blank {
        label: required_utf8(lex, row, "terms.lex")?,
        scope: BlankScope(scope),
    })
}

fn parse_triple_record(
    row: usize,
    term_count: usize,
    lex: &[Option<Vec<u8>>],
    languages: &[Option<Vec<u8>>],
    ints: TermInts,
) -> Result<TermRecord, ColumnarError> {
    ensure_null_bytes(row, lex, "terms.lex")?;
    ensure_null_i64(row, ints.datatype, "terms.datatype")?;
    ensure_null_bytes(row, languages, "terms.lang")?;
    ensure_null_i64(row, ints.direction, "terms.direction")?;
    ensure_null_i64(row, ints.scope, "terms.scope")?;
    Ok(TermRecord::Triple {
        s: required_term_ref(ints.triple_s, row, term_count, "terms.triple_s")?,
        p: required_term_ref(ints.triple_p, row, term_count, "terms.triple_p")?,
        o: required_term_ref(ints.triple_o, row, term_count, "terms.triple_o")?,
    })
}

#[derive(Debug)]
struct ResolvedTerms {
    dictionary: TermDictionary,
    identities: Vec<usize>,
    postorder: Vec<usize>,
}

fn resolve_term_records(records: &[TermRecord]) -> Result<ResolvedTerms, ColumnarError> {
    let mut states = vec![0u8; records.len()];
    let mut values = vec![None; records.len()];
    let mut dictionary = TermDictionary::default();
    let mut postorder = Vec::with_capacity(records.len());
    for index in 0..records.len() {
        resolve_term_record(
            index,
            records,
            &mut states,
            &mut values,
            &mut dictionary,
            &mut postorder,
        )?;
    }
    let identities = values
        .into_iter()
        .collect::<Option<Vec<_>>>()
        .ok_or_else(|| {
            ColumnarError::reader_malformed("term dictionary", ReaderReason::UnresolvedTerm)
        })?;
    Ok(ResolvedTerms {
        dictionary,
        identities,
        postorder,
    })
}

/// Resolve term record `index`, memoised in `values` with `states` marking the records
/// being resolved (`1`) and resolved (`2`).
///
/// The walk runs over a work list of records being resolved: a record is entered by
/// first consulting `values`, then refusing a record already being resolved (a
/// cycle); a literal's datatype record is resolved fully before the literal is
/// checked, and a triple term's subject, predicate and object records each fully, in
/// that order, before the triple is assembled. Every record is memoised as soon as its
/// value exists, and the first refusal ends the walk.
fn resolve_term_record(
    index: usize,
    records: &[TermRecord],
    states: &mut [u8],
    values: &mut [Option<usize>],
    dictionary: &mut TermDictionary,
    postorder: &mut Vec<usize>,
) -> Result<usize, ColumnarError> {
    /// A record being resolved, and the values its dependencies resolved to so far.
    struct Frame {
        index: usize,
        record: TermRecord,
        resolved: Vec<usize>,
    }
    /// Enter record `index`: its memoised value, or a new frame for it.
    fn enter(
        index: usize,
        records: &[TermRecord],
        states: &mut [u8],
        values: &[Option<usize>],
    ) -> Result<Result<usize, Frame>, ColumnarError> {
        if let Some(value) = &values[index] {
            return Ok(Ok(*value));
        }
        if states[index] == 1 {
            return Err(ColumnarError::reader_malformed(
                "term dictionary",
                ReaderReason::CyclicTriple,
            ));
        }
        states[index] = 1;
        Ok(Err(Frame {
            index,
            record: records[index].clone(),
            resolved: Vec::new(),
        }))
    }
    let mut frames = match enter(index, records, states, values)? {
        Ok(value) => return Ok(value),
        Err(frame) => vec![frame],
    };
    loop {
        let frame = frames.last_mut().expect("a record is being resolved");
        let (dependencies, count) = frame.record.dependencies();
        if frame.resolved.len() < count {
            match enter(dependencies[frame.resolved.len()], records, states, values)? {
                Ok(value) => frame.resolved.push(value),
                Err(inner) => frames.push(inner),
            }
            continue;
        }
        let Frame {
            index,
            record,
            resolved,
        } = frames.pop().expect("a record is being resolved");
        let mut resolved = resolved.into_iter();
        let value = match record {
            TermRecord::Iri(iri) => TermRecord::Iri(iri),
            TermRecord::Literal {
                lexical,
                datatype: _,
                language,
                direction,
            } => {
                let datatype_id = resolved.next().expect("a literal's datatype is resolved");
                let TermRecord::Iri(datatype) = &dictionary.records[datatype_id] else {
                    return Err(ColumnarError::reader_malformed(
                        "terms.datatype",
                        ReaderReason::LiteralDatatype { row: index },
                    ));
                };
                if let Some(tag) = &language {
                    // Matching Some establishes that language is present;
                    // rejection moves its original string through the expect.
                    if tag.is_empty() || !is_identity_folded(tag) {
                        return Err(ColumnarError::reader_malformed(
                            "terms.lang",
                            ReaderReason::LanguageTag {
                                row: index,
                                language: language.expect("language was present"),
                            },
                        ));
                    }
                    let expected = RdfLiteral::language_datatype_iri(direction);
                    if datatype != expected {
                        return Err(ColumnarError::reader_malformed(
                            "terms.datatype",
                            ReaderReason::LanguageDatatype {
                                row: index,
                                actual: datatype.clone(),
                                expected,
                            },
                        ));
                    }
                } else if direction.is_some() {
                    return Err(ColumnarError::reader_malformed(
                        "terms.direction",
                        ReaderReason::DirectionWithoutLanguage { row: index },
                    ));
                }
                TermRecord::Literal {
                    lexical,
                    datatype: datatype_id,
                    language,
                    direction,
                }
            }
            TermRecord::Blank { label, scope } => TermRecord::Blank { label, scope },
            TermRecord::Triple { .. } => TermRecord::Triple {
                s: resolved.next().expect("a triple's subject is resolved"),
                p: resolved.next().expect("a triple's predicate is resolved"),
                o: resolved.next().expect("a triple's object is resolved"),
            },
        };
        states[index] = 2;
        let value = dictionary.intern(value);
        values[index] = Some(value);
        postorder.push(index);
        match frames.last_mut() {
            Some(parent) => parent.resolved.push(value),
            None => return Ok(value),
        }
    }
}

fn decode_quad_rows(
    data: &TableData,
    named_graphs: &[bool],
    offset: usize,
) -> Result<Vec<QuadRow>, ColumnarError> {
    let mut first = int_column(data, 0)?.rows();
    let mut second = int_column(data, 1)?.rows();
    let mut third = int_column(data, 2)?.rows();
    let mut graphs = int_column(data, 3)?.rows();
    let mut rows = Vec::with_capacity(bounded_row_capacity(data.row_count));
    for row in offset..offset + data.row_count {
        let (a, b, c, g) = (
            first.next_row(),
            second.next_row(),
            third.next_row(),
            graphs.next_row(),
        );
        rows.push((
            required_term_ref(a, row, named_graphs.len(), "row first term")?,
            required_term_ref(b, row, named_graphs.len(), "row second term")?,
            required_term_ref(c, row, named_graphs.len(), "row third term")?,
            optional_graph_ref(g, row, named_graphs)?,
        ));
    }
    ensure_strict_order(&rows, "quad-like row order")?;
    Ok(rows)
}

fn decode_reifier_rows(
    data: &TableData,
    named_graphs: &[bool],
    offset: usize,
) -> Result<Vec<ReifierRow>, ColumnarError> {
    let mut reifiers = int_column(data, 0)?.rows();
    let mut subjects = int_column(data, 1)?.rows();
    let mut predicates = int_column(data, 2)?.rows();
    let mut objects = int_column(data, 3)?.rows();
    let mut graphs = int_column(data, 4)?.rows();
    let mut rows = Vec::with_capacity(bounded_row_capacity(data.row_count));
    for row in offset..offset + data.row_count {
        let (r, s, p, o, g) = (
            reifiers.next_row(),
            subjects.next_row(),
            predicates.next_row(),
            objects.next_row(),
            graphs.next_row(),
        );
        rows.push((
            required_term_ref(r, row, named_graphs.len(), "reifiers.reifier")?,
            required_term_ref(s, row, named_graphs.len(), "reifiers.s")?,
            required_term_ref(p, row, named_graphs.len(), "reifiers.p")?,
            required_term_ref(o, row, named_graphs.len(), "reifiers.o")?,
            optional_graph_ref(g, row, named_graphs)?,
        ));
    }
    ensure_strict_order(&rows, "reifier row order")?;
    Ok(rows)
}

/// Verify every decoded payload, retaining its original digest cause and row.
fn decode_blobs_into(
    mut data: TableData,
    store: &mut ContentStore,
    previous: &mut Option<ContentDigest>,
) -> Result<(), ColumnarError> {
    // Preserve column-refusal order before splitting the independently owned
    // columns. The decoded payload moves into its final store after validation.
    bytes_column(&data, 0)?;
    bytes_column(&data, 1)?;
    let (digest_columns, payload_columns) = data.columns.split_at_mut(1);
    let ColumnValues::ByteArray(digests) = &mut digest_columns[0] else {
        unreachable!("digest column was checked above")
    };
    let ColumnValues::ByteArray(payloads) = &mut payload_columns[0] else {
        unreachable!("payload column was checked above")
    };
    for row in 0..data.row_count {
        let digest_bytes = required_bytes(digests, row, "blobs.digest")?;
        // This check proves digests[row] is Some. Only a returning refusal
        // branch takes that same cell, so each expect below has its original.
        let digest_text = match str::from_utf8(digest_bytes) {
            Ok(text) => text,
            Err(cause) => {
                let bytes = digests[row].take().expect("required digest is present");
                return Err(ColumnarError::reader_malformed(
                    "blobs.digest",
                    ReaderReason::DigestUtf8 { row, cause, bytes },
                ));
            }
        };
        let Some(digest) = ContentDigest::from_hex(digest_text) else {
            let bytes = digests[row].take().expect("required digest is present");
            return Err(ColumnarError::reader_malformed(
                "blobs.digest",
                ReaderReason::DigestShape { row, bytes },
            ));
        };
        // Parsing established exactly 64 ASCII hexadecimal digits.
        if digest_text.bytes().any(|byte| byte.is_ascii_uppercase()) {
            let bytes = digests[row].take().expect("required digest is present");
            return Err(ColumnarError::reader_malformed(
                "blobs.digest",
                ReaderReason::DigestCase { row, bytes },
            ));
        }
        if let Some(prior) = *previous
            && prior >= digest
        {
            return Err(ColumnarError::reader_malformed(
                "blob row order",
                ReaderReason::DigestOrder {
                    row,
                    previous: prior,
                    actual: digest,
                },
            ));
        }
        required_bytes(payloads, row, "blobs.bytes")?;
        let payload = payloads[row].take().expect("required payload is present");
        store
            .insert_checked(digest, payload)
            .map_err(|cause| ColumnarError::BlobContent { row, cause })?;
        *previous = Some(digest);
    }
    Ok(())
}

#[cfg(test)]
fn decode_blobs(data: TableData) -> Result<ContentStore, ColumnarError> {
    let mut store = ContentStore::new();
    decode_blobs_into(data, &mut store, &mut None)?;
    Ok(store)
}

fn int_column(data: &TableData, index: usize) -> Result<&Int64Column, ColumnarError> {
    match data.columns.get(index) {
        Some(ColumnValues::Int64(values)) => Ok(values),
        _ => Err(ColumnarError::reader_malformed(
            "table column",
            ReaderReason::ColumnType {
                table: data.table,
                column: index,
                expected: crate::PhysicalType::Int64,
            },
        )),
    }
}

fn bytes_column(data: &TableData, index: usize) -> Result<&[Option<Vec<u8>>], ColumnarError> {
    match data.columns.get(index) {
        Some(ColumnValues::ByteArray(values)) => Ok(values),
        _ => Err(ColumnarError::reader_malformed(
            "table column",
            ReaderReason::ColumnType {
                table: data.table,
                column: index,
                expected: crate::PhysicalType::ByteArray,
            },
        )),
    }
}

fn required_i64(
    value: Option<i64>,
    row: usize,
    context: &'static str,
) -> Result<i64, ColumnarError> {
    value.ok_or_else(|| ColumnarError::reader_malformed(context, ReaderReason::Null { row }))
}

fn required_bytes<'a>(
    column: &'a [Option<Vec<u8>>],
    row: usize,
    context: &'static str,
) -> Result<&'a [u8], ColumnarError> {
    column[row]
        .as_deref()
        .ok_or_else(|| ColumnarError::reader_malformed(context, ReaderReason::Null { row }))
}

fn required_utf8(
    column: &[Option<Vec<u8>>],
    row: usize,
    context: &'static str,
) -> Result<String, ColumnarError> {
    let value = required_bytes(column, row, context)?;
    str::from_utf8(value).map(str::to_owned).map_err(|cause| {
        ColumnarError::reader_malformed(context, ReaderReason::RowUtf8 { row, cause })
    })
}

fn optional_utf8(
    column: &[Option<Vec<u8>>],
    row: usize,
    context: &'static str,
) -> Result<Option<String>, ColumnarError> {
    column[row]
        .as_deref()
        .map(|value| {
            str::from_utf8(value).map(str::to_owned).map_err(|cause| {
                ColumnarError::reader_malformed(context, ReaderReason::RowUtf8 { row, cause })
            })
        })
        .transpose()
}

fn required_term_ref(
    value: Option<i64>,
    row: usize,
    term_count: usize,
    context: &'static str,
) -> Result<usize, ColumnarError> {
    let value = required_i64(value, row, context)?;
    let id = usize::try_from(value).map_err(|cause| {
        ColumnarError::reader_malformed(context, ReaderReason::TermId { row, value, cause })
    })?;
    if id >= term_count {
        return Err(ColumnarError::reader_malformed(
            context,
            ReaderReason::TermReference {
                row,
                id,
                term_count,
            },
        ));
    }
    Ok(id)
}

fn optional_graph_ref(
    value: Option<i64>,
    row: usize,
    named_graphs: &[bool],
) -> Result<Option<usize>, ColumnarError> {
    let Some(value) = value else {
        return Ok(None);
    };
    let graph = usize::try_from(value).map_err(|cause| {
        ColumnarError::reader_malformed(
            "graph reference",
            ReaderReason::GraphId { row, value, cause },
        )
    })?;
    if graph >= named_graphs.len() {
        return Err(ColumnarError::reader_malformed(
            "graph reference",
            ReaderReason::MissingGraph {
                row,
                id: graph,
                term_count: named_graphs.len(),
            },
        ));
    }
    if !named_graphs[graph] {
        return Err(ColumnarError::reader_malformed(
            "graph reference",
            ReaderReason::UndeclaredGraph { row, id: graph },
        ));
    }
    Ok(Some(graph))
}

fn ensure_null_i64(
    row: usize,
    value: Option<i64>,
    context: &'static str,
) -> Result<(), ColumnarError> {
    if value.is_some() {
        return Err(ColumnarError::reader_malformed(
            context,
            ReaderReason::ExpectedNull { row },
        ));
    }
    Ok(())
}

fn ensure_null_bytes(
    row: usize,
    column: &[Option<Vec<u8>>],
    context: &'static str,
) -> Result<(), ColumnarError> {
    if column[row].is_some() {
        return Err(ColumnarError::reader_malformed(
            context,
            ReaderReason::ExpectedNull { row },
        ));
    }
    Ok(())
}

fn ensure_strict_order<T: Ord>(values: &[T], context: &'static str) -> Result<(), ColumnarError> {
    if values.windows(2).any(|pair| pair[0] >= pair[1]) {
        return Err(ColumnarError::reader_malformed(
            context,
            ReaderReason::RowOrder,
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn decoded_blob_transfer_keeps_the_original_payload_without_size_growth() {
        let mut previous = None;
        for length in [1_024, 1_048_576] {
            let payload = vec![b'x'; length];
            let original = payload.as_ptr();
            let digest = ContentDigest::of(&payload);
            let data = TableData::new(
                Table::Blobs,
                vec![
                    ColumnValues::bytes(vec![Some(digest.to_hex().into_bytes())]),
                    ColumnValues::bytes(vec![Some(payload)]),
                ],
            )
            .unwrap();
            let window = thin_rust_alloc_probe::CurrentThreadWindow::open();
            let result = decode_blobs(data);
            let measured = window.close();
            let store = result.unwrap();
            let retained = store.get(&digest).unwrap();
            assert_eq!(retained.as_ptr(), original);
            assert_eq!(retained.len(), length);
            assert!(retained.iter().all(|byte| *byte == b'x'));
            assert!(measured.requested_bytes < length as u64);
            let traffic = (measured.allocations, measured.requested_bytes);
            eprintln!(
                "blob bytes={length}: allocations={}, requested={}",
                traffic.0, traffic.1
            );
            if let Some(previous) = previous {
                assert_eq!(
                    traffic, previous,
                    "payload length must not add allocator traffic"
                );
            }
            previous = Some(traffic);
        }
    }

    use purrdf_core::{
        BlankScope, DatasetView, RdfDatasetBuilder, RdfLiteral, RdfTextDirection,
        datasets_isomorphic,
    };

    use super::*;
    use crate::parquet::{Compression, write_table};
    use crate::writer::write;

    fn fixture() -> (Arc<RdfDataset>, ContentStore) {
        let mut builder = RdfDatasetBuilder::new();
        let subject = builder.intern_blank("subject", BlankScope(3)).unwrap();
        let predicate = builder.intern_iri("https://example.org/p").unwrap();
        let object = builder
            .intern_literal(RdfLiteral {
                lexical_form: "bonjour".to_owned(),
                datatype: None,
                language: Some("fr".to_owned()),
                direction: Some(RdfTextDirection::Ltr),
            })
            .unwrap();
        let graph = builder.intern_iri("https://example.org/graph").unwrap();
        let empty_graph = builder.intern_iri("https://example.org/empty").unwrap();
        builder.declare_named_graph(empty_graph).unwrap();
        builder
            .push_quad(subject, predicate, object, Some(graph))
            .unwrap();
        let triple = builder.intern_triple(subject, predicate, object).unwrap();
        let reifier = builder.intern_blank("reifier", BlankScope(3)).unwrap();
        builder
            .push_reifier_in_graph(reifier, triple, Some(graph))
            .unwrap();
        builder
            .push_annotation_in_graph(reifier, predicate, object, None)
            .unwrap();

        let scoped = builder
            .intern_blank("subject", BlankScope(3_000_000_001))
            .unwrap();
        builder.declare_named_graph(scoped).unwrap();
        let lexical_integer = builder
            .intern_literal(RdfLiteral::typed(
                "00017",
                "http://www.w3.org/2001/XMLSchema#integer",
            ))
            .unwrap();
        builder
            .push_quad(scoped, predicate, lexical_integer, None)
            .unwrap();
        let nested = builder.intern_triple(subject, predicate, triple).unwrap();
        builder
            .push_quad(subject, predicate, nested, Some(graph))
            .unwrap();
        let rtl = builder
            .intern_literal(RdfLiteral {
                lexical_form: "مرحبا".to_owned(),
                datatype: None,
                language: Some("ar".to_owned()),
                direction: Some(RdfTextDirection::Rtl),
            })
            .unwrap();
        builder.push_quad(subject, predicate, rtl, None).unwrap();

        let mut blobs = ContentStore::new();
        blobs.insert(b"first".to_vec());
        blobs.insert(b"second".to_vec());
        (builder.freeze().unwrap(), blobs)
    }

    #[test]
    fn full_conversion_round_trips_and_rewrites_identically() {
        let (dataset, mut blobs) = fixture();
        blobs.insert(Vec::new());
        blobs.insert((0..4097).map(|index| (index % 251) as u8).collect());
        // Compare the original model directly: blank labels/scopes, lexical
        // forms and all three RDF streams are values, never remapped local IDs.
        let state = |dataset: &RdfDataset| {
            let row = |quad: QuadIds<TermId>| {
                (
                    dataset.term_value(quad.s),
                    dataset.term_value(quad.p),
                    dataset.term_value(quad.o),
                    quad.g.map(|id| dataset.term_value(id)),
                )
            };
            let mut streams = [
                dataset.quads().map(&row).collect::<Vec<_>>(),
                dataset.reifier_quads().map(&row).collect(),
                dataset.annotation_quads().map(&row).collect(),
            ];
            for stream in &mut streams {
                stream.sort_unstable();
            }
            let mut graphs = dataset
                .named_graphs()
                .map(|id| dataset.term_value(id))
                .collect::<Vec<_>>();
            graphs.sort_unstable();
            (streams, graphs)
        };
        let original_state = state(&dataset);
        for (compression, encoding) in [
            (Compression::Uncompressed, crate::EncodingPolicy::Plain),
            (Compression::Uncompressed, crate::EncodingPolicy::Adaptive),
            (Compression::Zstd, crate::EncodingPolicy::Dictionary),
            (Compression::ZstdLevel(-5), crate::EncodingPolicy::Delta),
            (Compression::ZstdLevel(0), crate::EncodingPolicy::Adaptive),
            (Compression::ZstdLevel(22), crate::EncodingPolicy::Adaptive),
        ] {
            for (page_rows, group_rows) in [(1, 2), (2, 5), (65_536, 1_048_576)] {
                let options = crate::WriteOptions {
                    compression,
                    encoding,
                    bloom: Some(crate::BloomOptions::default()),
                    columns: vec![crate::ColumnOptions {
                        table: Table::Terms,
                        column: 0,
                        compression: Some(if compression == Compression::Uncompressed {
                            Compression::ZstdLevel(-5)
                        } else {
                            Compression::Uncompressed
                        }),
                        encoding: None,
                        bloom: None,
                    }],
                    page_rows,
                    row_group_rows: group_rows,
                    page_bytes: 32,
                    row_group_bytes: 256,
                    ..crate::WriteOptions::default()
                };
                let resident = crate::write_with_options(&*dataset, &blobs, &options).unwrap();
                let mut streamed: [Vec<u8>; 5] = std::array::from_fn(|_| Vec::new());
                let report = crate::write_to(&*dataset, &blobs, &options, |table, chunk| {
                    streamed[crate::files::table_index(table)].extend_from_slice(chunk);
                    Ok::<_, core::convert::Infallible>(())
                })
                .unwrap();
                let streamed = ParquetFiles::from_array(streamed);
                assert_eq!(resident.files, streamed);
                for ((table, bytes), report) in streamed.iter().zip(report.tables) {
                    assert_eq!(report.bytes, bytes.len() as u64, "{table:?}");
                }
                let restored = read(&streamed).unwrap();
                assert_eq!(state(&restored.dataset), original_state);
                assert_eq!(restored.blobs, blobs);
                assert!(restored.losses.is_empty());
            }
        }
        let encoded = write(&*dataset, &blobs, Compression::Zstd).unwrap();
        let decoded = read(&encoded.files).unwrap();
        assert!(
            datasets_isomorphic(
                &dataset,
                &decoded.dataset,
                &mut purrdf_core::CanonicalizationControl::new(
                    purrdf_core::CANON_CORPUS_POLICY,
                    None
                )
            )
            .unwrap()
        );
        assert_eq!(decoded.blobs, blobs);
        assert!(encoded.losses.is_empty());
        assert!(decoded.losses.is_empty());

        let graph_names: Vec<_> = decoded
            .dataset
            .named_graphs()
            .map(|id| match decoded.dataset.as_ref().resolve(id) {
                purrdf_core::TermRef::Iri(iri) => iri.to_owned(),
                purrdf_core::TermRef::Blank { .. } => "scoped blank graph".to_owned(),
                _ => panic!("fixture graph names are resources"),
            })
            .collect();
        assert_eq!(graph_names.len(), 3);
        assert!(graph_names.iter().any(|iri| iri.ends_with("/empty")));

        let rewritten = write(&*decoded.dataset, &decoded.blobs, Compression::Zstd).unwrap();
        assert_eq!(rewritten.files, encoded.files);
    }

    #[test]
    fn semantic_reader_rejects_non_dense_term_ids() {
        use purrdf_testkit::error_capture::Capture;
        use thin_rust_error::ErrorValue;

        let (dataset, blobs) = fixture();
        let encoded = write(&*dataset, &blobs, Compression::Uncompressed).unwrap();
        read(&encoded.files).unwrap();
        let mut array = encoded.files.into_array();
        let mut terms = read_table(&array[0], Table::Terms).unwrap();
        let ColumnValues::Int64(ids) = &mut terms.columns[0] else {
            panic!("terms.id is INT64");
        };
        ids.values_mut()[0] = i64::MAX;
        let ColumnValues::Int64(kinds) = &mut terms.columns[1] else {
            panic!("terms.kind is INT64");
        };
        kinds.values_mut()[0] = i64::MAX;
        array[0] = write_table(&terms, Compression::Uncompressed).unwrap();
        let files = ParquetFiles::from_array(array);
        let error = read(&files).unwrap_err();
        drop(files);
        drop(terms);
        let captured = Capture::read(&error);
        assert!(matches!(
            captured.field("context"),
            ErrorValue::Code("terms.id")
        ));
        let reason = captured.child("reason");
        assert_eq!(
            reason.code, "columnar-dense-id",
            "id refusal precedes the invalid kind"
        );
        assert!(matches!(reason.field("row"), ErrorValue::Unsigned(0)));
        assert!(
            matches!(reason.field("id"), ErrorValue::Signed(value) if value == i128::from(i64::MAX))
        );

        // Mutate decoded columns, so physical certification cannot mask the
        // original signed scope/reference or the reader's own refusal order.
        for (column, value, code, field) in [
            (6, i64::MAX, "columnar-scope", "scope"),
            (3, -1, "columnar-term-id", "value"),
            (3, i64::MAX, "columnar-term-reference", "id"),
            (10, i64::MAX, "columnar-named-graph-flag", "flag"),
        ] {
            let mut array = write(&*dataset, &blobs, Compression::Uncompressed)
                .unwrap()
                .files
                .into_array();
            let mut terms = read_table(&array[0], Table::Terms).unwrap();
            let ColumnValues::Int64(values) = &mut terms.columns[column] else {
                panic!("the selected column is INT64");
            };
            let row = values.rows().position(|value| value.is_some()).unwrap();
            values.values_mut()[0] = value;
            array[0] = write_table(&terms, Compression::Uncompressed).unwrap();
            let files = ParquetFiles::from_array(array);
            let error = read(&files).unwrap_err();
            drop(files);
            drop(terms);
            let captured = Capture::read(&error).child("reason");
            assert_eq!(captured.code, code);
            assert!(
                matches!(captured.field("row"), ErrorValue::Unsigned(actual) if actual == row as u128)
            );
            if field == "id" {
                assert!(
                    matches!(captured.field(field), ErrorValue::Unsigned(actual) if actual == value as u128)
                );
            } else {
                assert!(
                    matches!(captured.field(field), ErrorValue::Signed(actual) if actual == i128::from(value))
                );
            }
            if matches!(code, "columnar-scope" | "columnar-term-id") {
                assert_eq!(captured.child("cause").code, "integer-conversion-range");
                let reason = std::error::Error::source(&error).unwrap();
                assert!(reason.source().unwrap().is::<std::num::TryFromIntError>());
            }
        }
    }

    /// Reject changed payloads through their original row-bearing integrity cause.
    #[test]
    fn semantic_reader_rehashes_blob_payloads() {
        let (dataset, blobs) = fixture();
        let encoded = write(&*dataset, &blobs, Compression::Uncompressed).unwrap();
        let mut array = encoded.files.into_array();
        let mut blob_table = read_table(&array[4], Table::Blobs).unwrap();
        let ColumnValues::ByteArray(payloads) = &mut blob_table.columns[1] else {
            panic!("blobs.bytes is BYTE_ARRAY");
        };
        payloads[0].as_mut().unwrap().push(0xff);
        array[4] = write_table(&blob_table, Compression::Uncompressed).unwrap();
        let files = ParquetFiles::from_array(array);
        assert!(matches!(
            read(&files),
            Err(ColumnarError::BlobContent { row: 0, .. })
        ));
        assert!(matches!(
            read_with_ordinals(
                &files,
                &[ColumnarOrdinal::Term(0), ColumnarOrdinal::Quad(0)]
            ),
            Err(ColumnarError::BlobContent { row: 0, .. })
        ));

        let mut rows = [b"a", b"b"];
        rows.sort_by_key(|bytes| ContentDigest::of(*bytes));
        let group = |bytes: &[u8]| {
            TableData::new(
                Table::Blobs,
                vec![
                    ColumnValues::bytes(vec![Some(ContentDigest::of(bytes).to_hex().into_bytes())]),
                    ColumnValues::bytes(vec![Some(bytes.to_vec())]),
                ],
            )
            .unwrap()
        };
        let mut store = ContentStore::new();
        let mut previous = None;
        for bytes in rows {
            decode_blobs_into(group(bytes), &mut store, &mut previous).unwrap();
        }
        let error = at_offset(
            decode_blobs_into(group(rows[0]), &mut store, &mut previous).unwrap_err(),
            2,
        );
        let reason = purrdf_testkit::error_capture::Capture::read(&error).child("reason");
        assert_eq!(reason.code, "columnar-digest-order");
        assert!(
            matches!(error,ColumnarError::Reader{reason:ReaderReason::DigestOrder{row:2,previous,actual},..} if previous==ContentDigest::of(rows[1]) && actual==ContentDigest::of(rows[0]))
        );

        let digest = ContentDigest::of(b"digest case neighbor").to_hex();
        for (bytes, code) in [
            (vec![0xff; 64], "columnar-digest-utf8"),
            (vec![b'g'; 64], "columnar-digest-shape"),
            (
                digest.to_ascii_uppercase().into_bytes(),
                "columnar-digest-case",
            ),
        ] {
            let pointer = bytes.as_ptr();
            let expected = bytes.clone();
            let data = TableData::new(
                Table::Blobs,
                vec![
                    ColumnValues::bytes(vec![Some(bytes)]),
                    ColumnValues::bytes(vec![Some(Vec::new())]),
                ],
            )
            .unwrap();
            let window = thin_rust_alloc_probe::CurrentThreadWindow::open();
            let error = decode_blobs(data).unwrap_err();
            let measured = window.close();
            assert_eq!(measured.allocations, 0);
            assert_eq!(measured.requested_bytes, 0);
            let reason = purrdf_testkit::error_capture::Capture::read(&error).child("reason");
            assert_eq!(reason.code, code);
            assert!(
                matches!(reason.field("bytes"), thin_rust_error::ErrorValue::Bytes(bytes) if bytes == expected && bytes.as_ptr() == pointer)
            );
            if code == "columnar-digest-utf8" {
                assert_eq!(reason.child("cause").code, "std-utf8");
                let reason = std::error::Error::source(&error).unwrap();
                assert!(reason.source().unwrap().is::<str::Utf8Error>());
            }
        }
    }
}

#[cfg(test)]
mod term_walk_tests {
    //! The term-record resolution against its recursive reference, and deep on a
    //! 128 KiB thread. Re-interning a resolved value is the builder's own
    //! `TermFactory::intern_value`, tested beside it in `purrdf-core`.

    use purrdf_core::langtag::is_identity_folded;
    use purrdf_core::{BlankScope, RdfLiteral, RdfTextDirection, TermBox, TermValue};

    use super::{
        ColumnarError, ReaderReason, TermRecord, resolve_term_record, resolve_term_records,
    };
    use crate::dictionary::TermDictionary;

    fn reference_record(
        index: usize,
        records: &[TermRecord],
        states: &mut [u8],
        values: &mut [Option<TermValue>],
    ) -> Result<TermValue, ColumnarError> {
        if let Some(value) = &values[index] {
            return Ok(value.clone());
        }
        if states[index] == 1 {
            return Err(ColumnarError::reader_malformed(
                "term dictionary",
                ReaderReason::CyclicTriple,
            ));
        }
        states[index] = 1;
        let record = records[index].clone();
        let value = match record {
            TermRecord::Iri(iri) => TermValue::Iri(iri),
            TermRecord::Literal {
                lexical,
                datatype,
                language,
                direction,
            } => {
                let datatype = reference_record(datatype, records, states, values)?;
                let TermValue::Iri(datatype) = datatype else {
                    return Err(ColumnarError::reader_malformed(
                        "terms.datatype",
                        ReaderReason::LiteralDatatype { row: index },
                    ));
                };
                if let Some(tag) = &language {
                    if tag.is_empty() || !is_identity_folded(tag) {
                        return Err(ColumnarError::reader_malformed(
                            "terms.lang",
                            ReaderReason::LanguageTag {
                                row: index,
                                language: language.expect("language was present"),
                            },
                        ));
                    }
                    let expected = RdfLiteral::language_datatype_iri(direction);
                    if datatype != expected {
                        return Err(ColumnarError::reader_malformed(
                            "terms.datatype",
                            ReaderReason::LanguageDatatype {
                                row: index,
                                actual: datatype,
                                expected,
                            },
                        ));
                    }
                } else if direction.is_some() {
                    return Err(ColumnarError::reader_malformed(
                        "terms.direction",
                        ReaderReason::DirectionWithoutLanguage { row: index },
                    ));
                }
                TermValue::Literal {
                    lexical_form: lexical,
                    datatype,
                    language,
                    direction,
                }
            }
            TermRecord::Blank { label, scope } => TermValue::Blank { label, scope },
            TermRecord::Triple { s, p, o } => TermValue::Triple {
                s: TermBox::new(reference_record(s, records, states, values)?),
                p: TermBox::new(reference_record(p, records, states, values)?),
                o: TermBox::new(reference_record(o, records, states, values)?),
            },
        };
        states[index] = 2;
        values[index] = Some(value.clone());
        Ok(value)
    }

    /// A generated term-record table: records naming any record — cycles included — and
    /// literals whose datatype, tag and direction are sometimes inconsistent, so every
    /// refusal is met.
    fn generated(seed: u64) -> Vec<TermRecord> {
        let mut rng = purrdf_testkit::rng::SplitMix64::new(seed);
        let len = 1 + rng.below_usize(9);
        (0..len)
            .map(|index| match rng.below_usize(6) {
                0 => TermRecord::Iri(
                    [
                        "http://example.org/i",
                        purrdf_core::vocab::rdf::LANG_STRING,
                        purrdf_core::vocab::rdf::DIR_LANG_STRING,
                    ][index % 3]
                        .to_owned(),
                ),
                1 => TermRecord::Blank {
                    label: "b".to_owned(),
                    scope: BlankScope::DEFAULT,
                },
                2 | 3 => TermRecord::Literal {
                    lexical: "x".to_owned(),
                    datatype: rng.below_usize(len),
                    language: [None, Some("en"), Some("EN")][rng.below_usize(3)].map(str::to_owned),
                    direction: [None, Some(RdfTextDirection::Ltr)][rng.below_usize(2)],
                },
                _ => TermRecord::Triple {
                    s: rng.below_usize(len),
                    p: rng.below_usize(len),
                    o: rng.below_usize(len),
                },
            })
            .collect()
    }

    /// Every generated record table resolves — every record, in order — to exactly the
    /// values, the memo and the refusal the recursive reference reaches.
    /// A literal row naming `rdf:langString` with the given tag.
    fn language_literal_table(tag: &str) -> Vec<TermRecord> {
        vec![
            TermRecord::Iri(purrdf_core::vocab::rdf::LANG_STRING.to_owned()),
            TermRecord::Literal {
                lexical: "chat".to_owned(),
                datatype: 0,
                language: Some(tag.to_owned()),
                direction: None,
            },
        ]
    }

    #[test]
    fn a_language_tag_with_an_ascii_uppercase_letter_is_refused_as_non_canonical() {
        use purrdf_testkit::error_capture::Capture;
        use thin_rust_error::ErrorValue;

        let records = language_literal_table("en-GB");
        let refused = resolve_term_records(&records)
            .expect_err("an unfolded tag is not the canonical identity");
        drop(records);
        let reason = Capture::read(&refused).child("reason");
        assert!(matches!(
            reason.field("language"),
            ErrorValue::Text("en-GB")
        ));
        assert!(
            refused.to_string().contains("non-canonical language tag"),
            "{refused}"
        );

        let mut records = language_literal_table("en-gb");
        records[0] = TermRecord::Iri("https://example.org/original-datatype".to_owned());
        let refused = resolve_term_records(&records).unwrap_err();
        drop(records);
        let reason = Capture::read(&refused).child("reason");
        assert_eq!(reason.code, "columnar-language-datatype");
        assert!(matches!(
            reason.field("actual"),
            ErrorValue::Identifier("https://example.org/original-datatype")
        ));
        assert!(
            matches!(reason.field("expected"), ErrorValue::Identifier(iri) if iri == purrdf_core::vocab::rdf::LANG_STRING)
        );
    }

    #[test]
    fn an_identity_folded_language_tag_resolves() {
        let values = resolve_term_records(&language_literal_table("en-gb"))
            .expect("a folded tag is canonical");
        assert_eq!(
            values.dictionary.diagnostic_value(values.identities[1]),
            TermValue::Literal {
                lexical_form: "chat".to_owned(),
                datatype: purrdf_core::vocab::rdf::LANG_STRING.to_owned(),
                language: Some("en-gb".to_owned()),
                direction: None,
            }
        );
    }

    #[test]
    fn resolution_agrees_with_its_recursive_reference_on_generated_tables() {
        let (mut resolved, mut refused) = (0, 0);
        for seed in 0..500_u64 {
            let records = generated(seed);
            let n = records.len();
            let (mut states, mut values) = (vec![0u8; n], vec![None; n]);
            let mut dictionary = TermDictionary::default();
            let mut postorder = Vec::new();
            let (mut expected_states, mut expected_values) = (vec![0u8; n], vec![None; n]);
            let mut table_refused = false;
            for index in 0..n {
                let found = resolve_term_record(
                    index,
                    &records,
                    &mut states,
                    &mut values,
                    &mut dictionary,
                    &mut postorder,
                )
                .map(|id| dictionary.diagnostic_value(id));
                let expected: Result<TermValue, ColumnarError> =
                    reference_record(index, &records, &mut expected_states, &mut expected_values);
                assert_eq!(
                    format!("{found:?}"),
                    format!("{expected:?}"),
                    "seed {seed}, record {index}"
                );
                if found.is_err() {
                    refused += 1;
                    table_refused = true;
                    break;
                }
                resolved += 1;
                let actual_values: Vec<_> = values
                    .iter()
                    .map(|id| id.map(|id| dictionary.diagnostic_value(id)))
                    .collect();
                assert_eq!(
                    actual_values, expected_values,
                    "seed {seed}, record {index}"
                );
            }
            // The whole table resolves exactly when every record does, to every value.
            match resolve_term_records(&records) {
                Ok(whole) => {
                    assert!(!table_refused, "seed {seed}");
                    let expected: Vec<TermValue> = expected_values
                        .into_iter()
                        .map(|value| value.expect("resolved"))
                        .collect();
                    let actual: Vec<_> = whole
                        .identities
                        .iter()
                        .map(|&id| whole.dictionary.diagnostic_value(id))
                        .collect();
                    assert_eq!(actual, expected, "seed {seed}");
                }
                Err(_) => assert!(table_refused, "seed {seed}"),
            }
        }
        assert!(resolved > 0, "some generated record resolves");
        assert!(refused > 0, "some generated table is refused");
    }

    /// A record chain a thousand triple terms deep resolves on a thread whose whole
    /// stack is 128 KiB — more levels than a recursion could take there. Flat
    /// identity memoization retains one record and its edges per distinct term.
    #[test]
    fn a_deep_record_chain_resolves_on_a_128_kib_thread() {
        const LEVELS: usize = 1_000;
        purrdf_stack::on_stack(128 * 1024, || {
            let mut records = vec![
                TermRecord::Iri("http://example.org/s".to_owned()),
                TermRecord::Iri("http://example.org/p".to_owned()),
                TermRecord::Iri("http://example.org/o".to_owned()),
            ];
            for level in 0..LEVELS {
                records.push(TermRecord::Triple {
                    s: 0,
                    p: 1,
                    o: level + 2,
                });
            }
            let root = records.len() - 1;
            let (mut states, mut values) = (vec![0u8; records.len()], vec![None; records.len()]);
            let mut dictionary = TermDictionary::default();
            let mut postorder = Vec::new();
            let identity = resolve_term_record(
                root,
                &records,
                &mut states,
                &mut values,
                &mut dictionary,
                &mut postorder,
            )
            .expect("the chain resolves");
            assert_eq!(dictionary.records.len(), records.len());
            let value = dictionary.diagnostic_value(identity);
            assert_eq!(value, purrdf_core::term_fixture::triple_chain(LEVELS));
        })
        .expect("the thread starts");
    }
}
