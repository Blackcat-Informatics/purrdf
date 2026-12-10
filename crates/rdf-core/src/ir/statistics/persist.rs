// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Byte persistence of sealed page statistics for
//! [`PagePart::encode`](crate::ir::PagePart::encode).
//!
//! Only the sealed tables are written. The fingerprint, the statement count and the
//! source union are derived on decode by the same rules `freeze` applies, so a
//! decoded table cannot disagree with itself about them.

use purrdf_hash::multiset::Multiset256;
use purrdf_lex::allocation::{Memory, Resident};

use super::{
    Domain, Frequency, KindCount, LocalStatistics, Predicate, Relation, Scope, SourceDirectory,
    TermId,
};
use crate::StatisticsStream;
use crate::ir::paged::persist::{PartsCodecError, Reader, put_u128, put_usize, put_varint};
use crate::ir::source_directory::SourceRecord;
use crate::source::SourceSummary;

fn put_term(out: &mut Vec<u8>, term: TermId) {
    put_usize(out, term.index());
}

fn put_multiset(out: &mut Vec<u8>, set: &Multiset256) {
    out.extend_from_slice(set.sum());
    put_u128(out, set.population());
}

fn put_directory(out: &mut Vec<u8>, directory: &SourceDirectory) {
    put_usize(out, directory.len());
    for record in directory.records() {
        out.extend_from_slice(&record.digest);
        put_varint(out, u64::from(record.ordinal));
        out.push(record.stream as u8);
    }
}

fn read_term(reader: &mut Reader<'_>, term_count: usize) -> Result<TermId, PartsCodecError> {
    let index = reader.usize()?;
    if index >= term_count {
        return Err(PartsCodecError::Malformed(
            "statistics name a term outside the page",
        ));
    }
    let index = u32::try_from(index)
        .map_err(|_| PartsCodecError::Malformed("a page term index exceeds the id space"))?;
    TermId::from_index(index)
        .map_err(|_| PartsCodecError::Malformed("a page term index exceeds the id space"))
}

fn read_multiset(reader: &mut Reader<'_>) -> Result<Multiset256, PartsCodecError> {
    let sum = reader.digest()?;
    Ok(Multiset256::from_parts(sum, reader.u128()?))
}

fn read_directory(reader: &mut Reader<'_>) -> Result<SourceDirectory, PartsCodecError> {
    let count = reader.count()?;
    let mut records = Vec::new();
    records
        .try_reserve_exact(count)
        .map_err(|_| purrdf_lex::allocation::StorageError::AllocationFailed)?;
    for _ in 0..count {
        let digest = reader.digest()?;
        let ordinal = u32::try_from(reader.varint()?)
            .map_err(|_| PartsCodecError::Malformed("a source ordinal exceeds the row space"))?;
        let stream = match reader.byte()? {
            0 => StatisticsStream::Asserted,
            1 => StatisticsStream::Reifiers,
            2 => StatisticsStream::Annotations,
            _ => return Err(PartsCodecError::Malformed("unknown source stream")),
        };
        records.push(SourceRecord {
            digest,
            ordinal,
            stream,
        });
    }
    let mut resident = Resident;
    SourceDirectory::restore(records, &mut Memory::new(&mut resident))?.ok_or(
        PartsCodecError::Malformed("source directory is not ordered"),
    )
}

fn relation_code(relation: Relation) -> u8 {
    match relation {
        Relation::Asserted => 0,
        Relation::Reifiers => 1,
        Relation::Annotations => 2,
        Relation::Targets => 3,
    }
}

fn relation_from(code: u8) -> Result<Relation, PartsCodecError> {
    Ok(match code {
        0 => Relation::Asserted,
        1 => Relation::Reifiers,
        2 => Relation::Annotations,
        3 => Relation::Targets,
        _ => return Err(PartsCodecError::Malformed("unknown statistics relation")),
    })
}

impl LocalStatistics {
    /// Append this table's persisted form.
    pub(crate) fn encode(&self, out: &mut Vec<u8>) {
        put_usize(out, self.predicates.len());
        for entry in &self.predicates {
            out.push(relation_code(entry.key.0));
            match entry.key.1 {
                Scope::Any => out.push(0),
                Scope::Graph(None) => out.push(1),
                Scope::Graph(Some(graph)) => {
                    out.push(2);
                    put_term(out, graph);
                }
            }
            put_term(out, entry.key.2);
            put_varint(out, entry.rows);
            for set in [
                &entry.source.literals[0],
                &entry.source.literals[1],
                &entry.source.records,
            ] {
                put_multiset(out, set);
            }
            for domain in [entry.subjects, entry.objects] {
                put_usize(out, domain.offset);
                put_usize(out, domain.bytes);
                put_usize(out, domain.count);
            }
            match entry.frequencies {
                None => out.push(0),
                Some((offset, count)) => {
                    out.push(1);
                    put_usize(out, offset);
                    put_usize(out, count);
                }
            }
            out.push(u8::from(entry.unbounded_frequencies));
            put_usize(out, entry.kinds.0);
            put_usize(out, entry.kinds.1);
        }
        put_usize(out, self.domains.len());
        out.extend_from_slice(&self.domains);
        put_usize(out, self.frequencies.len());
        for value in &self.frequencies {
            put_term(out, value.object);
            put_varint(out, value.rows);
        }
        put_usize(out, self.kinds.len());
        for value in &self.kinds {
            out.push(value.kind);
            match value.datatype {
                None => out.push(0),
                Some(datatype) => {
                    out.push(1);
                    put_term(out, datatype);
                }
            }
            put_varint(out, value.rows);
        }
        put_directory(out, &self.directory);
        match &self.effective_directory {
            None => out.push(0),
            Some(directory) => {
                out.push(1);
                put_directory(out, directory);
            }
        }
    }

    /// Read a table written by [`Self::encode`] for a page of `term_count` terms.
    ///
    /// # Errors
    /// Returns a typed refusal for a truncated or inconsistent encoding.
    pub(crate) fn decode(
        reader: &mut Reader<'_>,
        term_count: usize,
    ) -> Result<Self, PartsCodecError> {
        let predicate_count = reader.count()?;
        let mut raw = Vec::new();
        raw.try_reserve_exact(predicate_count)
            .map_err(|_| purrdf_lex::allocation::StorageError::AllocationFailed)?;
        for _ in 0..predicate_count {
            let relation = relation_from(reader.byte()?)?;
            let scope = match reader.byte()? {
                0 => Scope::Any,
                1 => Scope::Graph(None),
                2 => Scope::Graph(Some(read_term(reader, term_count)?)),
                _ => return Err(PartsCodecError::Malformed("unknown statistics scope")),
            };
            let predicate = read_term(reader, term_count)?;
            let rows = reader.varint()?;
            let literals = [read_multiset(reader)?, read_multiset(reader)?];
            let records = read_multiset(reader)?;
            let mut domain = || -> Result<Domain, PartsCodecError> {
                Ok(Domain {
                    offset: reader.usize()?,
                    bytes: reader.usize()?,
                    count: reader.usize()?,
                })
            };
            let subjects = domain()?;
            let objects = domain()?;
            let frequencies = match reader.byte()? {
                0 => None,
                1 => Some((reader.usize()?, reader.usize()?)),
                _ => return Err(PartsCodecError::Malformed("unknown frequency flag")),
            };
            let unbounded_frequencies = match reader.byte()? {
                0 => false,
                1 => true,
                _ => return Err(PartsCodecError::Malformed("unknown frequency flag")),
            };
            let kinds = (reader.usize()?, reader.usize()?);
            raw.push(Predicate {
                key: (relation, scope, predicate),
                rows,
                source: SourceSummary { literals, records },
                subjects,
                objects,
                frequencies,
                unbounded_frequencies,
                kinds,
            });
        }
        if raw.windows(2).any(|pair| pair[0].key >= pair[1].key) {
            return Err(PartsCodecError::Malformed(
                "statistics predicates are not strictly ordered",
            ));
        }
        let domain_len = reader.count()?;
        let domains: Box<[u8]> = reader.take(domain_len)?.into();
        let frequency_count = reader.count()?;
        let mut frequencies = Vec::new();
        frequencies
            .try_reserve_exact(frequency_count)
            .map_err(|_| purrdf_lex::allocation::StorageError::AllocationFailed)?;
        for _ in 0..frequency_count {
            frequencies.push(Frequency {
                object: read_term(reader, term_count)?,
                rows: reader.varint()?,
            });
        }
        let kind_count = reader.count()?;
        let mut kinds = Vec::new();
        kinds
            .try_reserve_exact(kind_count)
            .map_err(|_| purrdf_lex::allocation::StorageError::AllocationFailed)?;
        for _ in 0..kind_count {
            let kind = reader.byte()?;
            if kind > 3 {
                return Err(PartsCodecError::Malformed("unknown term kind"));
            }
            let datatype = match reader.byte()? {
                0 => None,
                1 => Some(read_term(reader, term_count)?),
                _ => return Err(PartsCodecError::Malformed("unknown datatype flag")),
            };
            kinds.push(KindCount {
                kind,
                datatype,
                rows: reader.varint()?,
            });
        }
        for entry in &raw {
            for domain in [entry.subjects, entry.objects] {
                match domain.offset.checked_add(domain.bytes) {
                    Some(end) if end <= domains.len() => {}
                    _ => {
                        return Err(PartsCodecError::Malformed(
                            "a statistics domain leaves its table",
                        ));
                    }
                }
            }
            if let Some((offset, count)) = entry.frequencies {
                check_range(offset, count, frequencies.len())?;
            }
            check_range(entry.kinds.0, entry.kinds.1, kinds.len())?;
        }
        let directory = read_directory(reader)?;
        let effective_directory = match reader.byte()? {
            0 => None,
            1 => Some(read_directory(reader)?),
            _ => return Err(PartsCodecError::Malformed("unknown directory flag")),
        };

        let mut statement_count = 0_u128;
        for entry in &raw {
            if matches!(entry.key.1, Scope::Any) && entry.key.0 != Relation::Targets {
                statement_count = statement_count
                    .checked_add(u128::from(entry.rows))
                    .ok_or(PartsCodecError::Malformed("statement count overflows"))?;
            }
        }
        let mut source_union = Multiset256::default();
        let effective = effective_directory.as_ref().unwrap_or(&directory);
        for digest in effective.digests() {
            source_union
                .insert(digest)
                .map_err(|_| PartsCodecError::Malformed("source union overflows"))?;
        }
        let fingerprint = purrdf_hash::fixed::hash_one(&(&raw, &domains, &frequencies, &kinds));
        Ok(Self {
            predicates: raw.into_boxed_slice(),
            domains,
            frequencies: frequencies.into_boxed_slice(),
            kinds: kinds.into_boxed_slice(),
            fingerprint,
            directory,
            effective_directory,
            source_union,
            statement_count,
        })
    }
}

fn check_range(offset: usize, count: usize, limit: usize) -> Result<(), PartsCodecError> {
    match offset.checked_add(count) {
        Some(end) if end <= limit => Ok(()),
        _ => Err(PartsCodecError::Malformed(
            "a statistics range leaves its table",
        )),
    }
}
