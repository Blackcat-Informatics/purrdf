// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::io::{self, Write};

use purrdf_lex::cbor::head;

use super::{RangeAnswer, RangeContent, RangeQuery, RangeReason, RangeTarget};
use crate::v2::fields::write_option;
use crate::v2::read::report_header::{ReportAccess, write_capacity};

impl RangeAnswer<'_> {
    /// Write the deterministic P7 sparse answer record.
    ///
    /// The native rows, dictionary and unit bytes remain alongside the
    /// answer. This records the selection and local verification only.
    /// A failed holder read records its reason without serializing the
    /// host error or including partially fetched items.
    ///
    /// # Errors
    /// Returns the sink error if the record cannot be written.
    pub fn write_answer<W: Write + ?Sized>(&self, sink: &mut W) -> io::Result<()> {
        sink.write_all(&[0x87])?;
        uint(sink, self.registry_version)?;
        write_capacity(sink, self.capacity, self.labelling, ReportAccess::Sparse)?;
        write_query(sink, self.query)?;
        let reason = self.outcome.as_ref().err().copied();
        uint(sink, if reason.is_some() { 2 } else { 1 })?;
        write_option(sink, reason.map(reason_code), uint)?;
        write_option(sink, self.scope, |sink, scope| {
            sink.write_all(&[0x83])?;
            uint(sink, scope.header_offset)?;
            uint(sink, scope.index_offset)?;
            write_option(sink, scope.frame_count, uint)
        })?;
        match &self.outcome {
            Err(_) => sink.write_all(&[0x80]),
            Ok(RangeContent::Graph(graph)) => {
                head::write_head(sink, head::ARRAY, graph.rows.len() as u64)?;
                for row in &graph.rows {
                    write_item(
                        sink,
                        row.position,
                        None,
                        row.index,
                        row.by_reference,
                        row.visible,
                    )?;
                }
                Ok(())
            }
            Ok(RangeContent::Units(units)) => {
                head::write_head(sink, head::ARRAY, units.len() as u64)?;
                for unit in units {
                    write_item(sink, unit.position, unit.member, 0, false, None)?;
                }
                Ok(())
            }
        }
    }
}

fn write_query<W: Write + ?Sized>(sink: &mut W, query: RangeQuery<'_>) -> io::Result<()> {
    sink.write_all(&[0x83])?;
    uint(sink, query.segment_end)?;
    match query.target {
        RangeTarget::Graph(graph) => {
            sink.write_all(&[0x82, 1])?;
            write_option(sink, graph, head::write_text)?;
        }
        RangeTarget::Unit(digest) => {
            sink.write_all(&[0x82, 2])?;
            head::write_bytes(sink, digest)?;
        }
    }
    sink.write_all(&[0xf4 + u8::from(query.suppression)])
}

fn write_item<W: Write + ?Sized>(
    sink: &mut W,
    position: u64,
    member: Option<u64>,
    index: u64,
    by_reference: bool,
    visible: Option<bool>,
) -> io::Result<()> {
    sink.write_all(&[0x85])?;
    uint(sink, position)?;
    write_option(sink, member, uint)?;
    uint(sink, index)?;
    sink.write_all(&[0xf4 + u8::from(by_reference)])?;
    write_option(
        sink,
        visible.map(|visible| if visible { 1 } else { 2 }),
        uint,
    )
}

fn uint<W: Write + ?Sized>(sink: &mut W, value: u64) -> io::Result<()> {
    head::write_head(sink, head::UNSIGNED, value)
}

const fn reason_code(reason: RangeReason) -> u64 {
    match reason {
        RangeReason::Locator => 1,
        RangeReason::IndexItem => 2,
        RangeReason::Offsets => 3,
        RangeReason::Header => 4,
        RangeReason::Identifier => 5,
        RangeReason::Payload => 6,
        RangeReason::IndexClaims => 7,
        RangeReason::Sealed => 8,
        RangeReason::FrameType => 9,
        RangeReason::Contradiction => 10,
        RangeReason::Capacity => 11,
        RangeReason::Query => 12,
        RangeReason::Value => 13,
        RangeReason::Placement => 14,
        RangeReason::Read => 15,
    }
}
