// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Byte persistence of a [`PageSummary`].
//!
//! The summary is written field by field. Decoding rebuilds the bit-packed vectors,
//! recomputes the sealed digest from the decoded counts and statistics, and refuses a
//! summary whose stored digest disagrees, so a decoded summary is internally
//! consistent by construction.

use super::{PageCounts, PageSummary};
use crate::annotation_range::ValueInterval;
use crate::ir::TermId;
use crate::ir::pack::bits::IntVector;
use crate::ir::paged::persist::{
    PartsCodecError, Reader, put_byte, put_bytes, put_usize, put_varint,
};
use crate::ir::statistics::LocalStatistics;
use purrdf_hash::hex::Digest32;

fn put_vector(out: &mut Vec<u8>, vector: &IntVector) -> Result<(), PartsCodecError> {
    put_usize(out, vector.len())?;
    for index in 0..vector.len() {
        put_varint(out, vector.get(index))?;
    }
    Ok(())
}

fn read_values(reader: &mut Reader<'_>, expected: usize) -> Result<Vec<u64>, PartsCodecError> {
    let len = reader.count()?;
    if len != expected {
        return Err(PartsCodecError::Malformed(
            "a summary vector disagrees with its page",
        ));
    }
    let mut values = Vec::new();
    values
        .try_reserve_exact(len)
        .map_err(|_| purrdf_lex::allocation::StorageError::AllocationFailed)?;
    for _ in 0..len {
        values.push(reader.varint()?);
    }
    Ok(values)
}

fn read_term(reader: &mut Reader<'_>, term_count: usize) -> Result<TermId, PartsCodecError> {
    let index = reader.usize()?;
    let malformed = || PartsCodecError::Malformed("a summary names a term outside the page");
    if index >= term_count {
        return Err(malformed());
    }
    TermId::from_index(u32::try_from(index).map_err(|_| malformed())?).map_err(|_| malformed())
}

impl PageSummary {
    /// Append this summary's persisted form.
    pub(crate) fn encode(&self, out: &mut Vec<u8>) -> Result<(), PartsCodecError> {
        put_bytes(out, self.snapshot_identity.as_bytes())?;
        for stream in &self.intervals {
            put_usize(out, stream.len())?;
            for interval in stream {
                put_usize(out, interval.predicate.index())?;
                match interval.endpoints {
                    None => put_byte(out, 0)?,
                    Some((low, high)) => {
                        put_byte(out, 1)?;
                        put_usize(out, low.index())?;
                        put_usize(out, high.index())?;
                    }
                }
            }
        }
        self.statistics.encode(out)?;
        put_usize(out, self.graphs.len())?;
        for graph in &self.graphs {
            put_usize(out, graph.index())?;
        }
        for vector in [
            &self.subject,
            &self.predicate,
            &self.object,
            &self.reifier,
            &self.annotation,
            &self.graph_base_rows,
            &self.graph_reifier_rows,
            &self.graph_annotation_rows,
        ] {
            put_vector(out, vector)?;
        }
        for rows in [
            self.default_base_rows,
            self.default_reifier_rows,
            self.default_annotation_rows,
            self.digest,
        ] {
            put_varint(out, rows)?;
        }
        Ok(())
    }

    /// Read a summary written by [`Self::encode`] for a page of `term_count` terms.
    ///
    /// # Errors
    /// Returns a typed refusal for a truncated or inconsistent encoding, including a
    /// stored digest that the decoded content does not reproduce.
    pub(crate) fn decode(
        reader: &mut Reader<'_>,
        term_count: usize,
    ) -> Result<Self, PartsCodecError> {
        let snapshot_identity = Digest32::new(reader.digest()?);
        let mut intervals: [Vec<ValueInterval<TermId>>; 2] = [Vec::new(), Vec::new()];
        for stream in &mut intervals {
            let count = reader.count()?;
            stream
                .try_reserve_exact(count)
                .map_err(|_| purrdf_lex::allocation::StorageError::AllocationFailed)?;
            for _ in 0..count {
                let predicate = read_term(reader, term_count)?;
                let endpoints = match reader.byte()? {
                    0 => None,
                    1 => Some((
                        read_term(reader, term_count)?,
                        read_term(reader, term_count)?,
                    )),
                    _ => return Err(PartsCodecError::Malformed("unknown interval flag")),
                };
                stream.push(ValueInterval {
                    predicate,
                    endpoints,
                });
            }
        }
        let statistics = LocalStatistics::decode(reader, term_count)?;
        let graph_count = reader.count()?;
        let mut graphs = Vec::new();
        graphs
            .try_reserve_exact(graph_count)
            .map_err(|_| purrdf_lex::allocation::StorageError::AllocationFailed)?;
        for _ in 0..graph_count {
            graphs.push(read_term(reader, term_count)?);
        }
        if graphs.windows(2).any(|pair| pair[0] >= pair[1]) {
            return Err(PartsCodecError::Malformed(
                "summary graphs are not strictly ascending",
            ));
        }
        let counts = PageCounts {
            subject: read_values(reader, term_count)?,
            predicate: read_values(reader, term_count)?,
            object: read_values(reader, term_count)?,
            reifier: read_values(reader, term_count)?,
            annotation: read_values(reader, term_count)?,
            graph_base: read_values(reader, graph_count)?,
            graph_reifier: read_values(reader, graph_count)?,
            graph_annotation: read_values(reader, graph_count)?,
            graphs: graphs.into_boxed_slice(),
            default_base_rows: reader.varint()?,
            default_reifier_rows: reader.varint()?,
            default_annotation_rows: reader.varint()?,
        };
        let digest = reader.varint()?;
        if counts.digest(&statistics) != digest {
            return Err(PartsCodecError::Malformed(
                "summary digest does not match its content",
            ));
        }
        Ok(Self {
            snapshot_identity,
            intervals,
            statistics,
            subject: IntVector::try_from_values(&counts.subject)?,
            predicate: IntVector::try_from_values(&counts.predicate)?,
            object: IntVector::try_from_values(&counts.object)?,
            reifier: IntVector::try_from_values(&counts.reifier)?,
            annotation: IntVector::try_from_values(&counts.annotation)?,
            graph_base_rows: IntVector::try_from_values(&counts.graph_base)?,
            graph_reifier_rows: IntVector::try_from_values(&counts.graph_reifier)?,
            graph_annotation_rows: IntVector::try_from_values(&counts.graph_annotation)?,
            graphs: counts.graphs,
            default_base_rows: counts.default_base_rows,
            default_reifier_rows: counts.default_reifier_rows,
            default_annotation_rows: counts.default_annotation_rows,
            digest,
        })
    }
}
