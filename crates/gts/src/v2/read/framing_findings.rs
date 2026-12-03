// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::collections::TryReserveError;
use std::io::{self, Write};

use purrdf_lex::cbor::head;

use super::{FramingDamage, ItemRefusal, RdfGraph};
use crate::v2::fields::{push, write_option};

/// A file-level framing finding from a whole read over a byte slice.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum FramingFinding {
    /// Torn or undelimitable input, including when the read resumed.
    Damage(FramingDamage),
    /// The unread suffix after the item-count ceiling.
    ItemCount(ItemRefusal),
}

impl FramingFinding {
    const fn wire_fields(self) -> (u64, Option<u64>, u64, u64, Option<u64>) {
        match self {
            Self::Damage(FramingDamage::Undelimitable { offset, length }) => {
                (8, None, offset as u64, length as u64, None)
            }
            Self::Damage(FramingDamage::TornTail { offset, length }) => {
                (9, None, offset as u64, length as u64, None)
            }
            Self::ItemCount(refusal) => (
                20,
                Some(87),
                refusal.offset as u64,
                refusal.length as u64,
                Some(refusal.limit.saturating_add(1)),
            ),
        }
    }

    /// Write the deterministic seven-field P7 finding record.
    ///
    /// # Errors
    /// Returns the sink error if the record cannot be written.
    pub fn write<W: Write + ?Sized>(self, sink: &mut W) -> io::Result<()> {
        let (code, reason, offset, length, count) = self.wire_fields();
        let uint = |sink: &mut W, value| head::write_head(sink, 0, value);
        head::write_head(sink, 4, 7)?;
        uint(sink, code)?;
        write_option(sink, reason, uint)?;
        sink.write_all(&[0x81, 1, 0x81, 1])?; // No subject or item position.
        write_option(sink, Some(offset), uint)?;
        write_option(sink, Some(length), uint)?;
        write_option(sink, count, uint)
    }
}

impl RdfGraph<'_> {
    /// Project whole-read framing findings for the file's P7 finding list.
    ///
    /// Findings share the framing step and have no item position, so the
    /// wire-field order here is the deterministic byte order. Equal records
    /// are retained.
    ///
    /// # Errors
    /// Returns the allocation failure if the findings cannot be retained.
    pub fn framing_findings(&self) -> Result<Vec<FramingFinding>, TryReserveError> {
        let damage = self
            .resynchronizations
            .iter()
            .filter_map(|resumption| resumption.damage)
            .chain(
                self.parity_recoveries
                    .iter()
                    .map(|resumption| resumption.damage),
            )
            .chain(self.framing_tail);
        let mut findings = Vec::new();
        for damage in damage {
            push(&mut findings, FramingFinding::Damage(damage))?;
        }
        if let Some(refusal) = self.item_refusal {
            push(&mut findings, FramingFinding::ItemCount(refusal))?;
        }
        findings.sort_unstable_by_key(|finding| finding.wire_fields());
        Ok(findings)
    }
}
