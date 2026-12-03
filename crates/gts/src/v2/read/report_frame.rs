// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::io::{self, Write};

use purrdf_lex::cbor::head;

use crate::v2::fields::write_option;
use crate::v2::forward::{FrameFold, OpaqueReason};
use crate::v2::{
    FrameWireResult, LinkState, PayloadOutcome, PayloadUnchecked, RebuildResult, SignatureCheck,
    StoredState,
};

/// A link or stored-check finding at a retained frame's position.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum FrameRecordFinding {
    /// The frame has a broken link.
    ChainBreak,
    /// A later witness healed the link.
    HealedLink,
    /// The stored-byte check differed.
    StoredCheckMismatch,
}

/// Checked fields of a P7 frame record not supplied by its wire observation.
#[derive(Clone, Copy, Debug)]
pub struct FrameRecordParts<'a> {
    /// Verification results in signature-record order.
    pub signatures: &'a [SignatureCheck],
    /// The frame's final fold result.
    pub fold: FrameFold,
    /// Rebuild results in declaration or pack-member order.
    pub rebuilds: &'a [RebuildResult],
    /// Findings in P7 step and encoding order.
    pub findings: &'a [FrameRecordFinding],
}

impl FrameWireResult {
    /// Write a P7 frame record from its wire observation and checked parts.
    ///
    /// This encodes the supplied results without rechecking or refolding the
    /// frame. The caller supplies the findings in the order of P7 section 1.4.
    ///
    /// # Errors
    /// Returns a sink error if the record cannot be written.
    pub fn write_read_result<W: Write + ?Sized>(
        self,
        parts: FrameRecordParts<'_>,
        sink: &mut W,
    ) -> io::Result<()> {
        head::write_head(sink, 4, 11)?;
        write_uint(sink, self.position as u64)?;
        write_uint(sink, self.offset as u64)?;
        write_uint(sink, self.length as u64)?;
        write_option(sink, self.frame_type, write_uint)?;
        write_uint(
            sink,
            match self.link {
                LinkState::Linked => 1,
                LinkState::Healed => 2,
                LinkState::Broken => 3,
            },
        )?;
        sink.write_all(match self.payload {
            PayloadOutcome::Verified => &[0x81, 1],
            PayloadOutcome::Damaged => &[0x81, 2],
            PayloadOutcome::Unchecked(PayloadUnchecked::UnknownCodec) => &[0x82, 3, 1],
            PayloadOutcome::Unchecked(PayloadUnchecked::ExceedsCapacity) => &[0x82, 3, 2],
        })?;
        write_option(sink, self.stored, |sink, state| {
            write_uint(
                sink,
                match state {
                    StoredState::Matches => 1,
                    StoredState::Mismatch => 2,
                },
            )
        })?;
        head::write_head(sink, 4, parts.signatures.len() as u64)?;
        for signature in parts.signatures {
            signature.write_read_result(sink)?;
        }
        write_fold(sink, parts.fold)?;
        head::write_head(sink, 4, parts.rebuilds.len() as u64)?;
        for rebuild in parts.rebuilds {
            rebuild.write_read_result(sink)?;
        }
        head::write_head(sink, 4, parts.findings.len() as u64)?;
        for &finding in parts.findings {
            write_finding(sink, self, finding)?;
        }
        Ok(())
    }
}

fn write_uint<W: Write + ?Sized>(sink: &mut W, value: u64) -> io::Result<()> {
    head::write_head(sink, 0, value)
}

fn write_fold<W: Write + ?Sized>(sink: &mut W, fold: FrameFold) -> io::Result<()> {
    match fold {
        FrameFold::Folded => sink.write_all(&[0x81, 1]),
        FrameFold::NotContent => sink.write_all(&[0x81, 2]),
        FrameFold::Opaque(reason) => {
            let code = match reason {
                OpaqueReason::Damaged => 1,
                OpaqueReason::Malformed => 2,
                OpaqueReason::UnknownFrameType => 3,
                OpaqueReason::UnsupportedCritical => 4,
                OpaqueReason::Stopped => 5,
                OpaqueReason::ChainBreak => 6,
                OpaqueReason::ExceedsCapacity => 7,
                OpaqueReason::UnknownCodec => 8,
                OpaqueReason::MissingKey => 9,
            };
            sink.write_all(&[0x82, 3, code])
        }
    }
}

fn write_finding<W: Write + ?Sized>(
    sink: &mut W,
    wire: FrameWireResult,
    finding: FrameRecordFinding,
) -> io::Result<()> {
    let code = match finding {
        FrameRecordFinding::ChainBreak => 11,
        FrameRecordFinding::HealedLink => 12,
        FrameRecordFinding::StoredCheckMismatch => 14,
    };
    // These findings have no reason, subject or count.
    sink.write_all(&[0x87, code, 0x81, 1, 0x81, 1])?;
    write_option(sink, Some(wire.position as u64), write_uint)?;
    write_option(sink, Some(wire.offset as u64), write_uint)?;
    write_option(sink, Some(wire.length as u64), write_uint)?;
    sink.write_all(&[0x81, 1])
}
