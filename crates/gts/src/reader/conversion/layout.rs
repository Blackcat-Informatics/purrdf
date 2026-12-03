// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Segment-local observations of a generation 1 layout claim.

use crate::{
    FastSet,
    reader_layout::{covered_undescribed_blob, footer_matches},
    reader_rows::statement_positions,
    stream::DIGEST,
};

use super::{
    blobs::{Digest, digest_text},
    rows::Row,
    terms::{Failure, TermView},
};

#[derive(Default)]
pub(super) struct Layout {
    pub(super) offset: u64,
    described: FastSet<String>,
    first_undescribed: Option<u64>,
    footer: Option<bool>,
    prefix_violation: bool,
}

impl Layout {
    pub(super) fn new(offset: u64) -> Self {
        Self {
            offset,
            ..Self::default()
        }
    }

    pub(super) fn describe(&mut self, row: &Row, terms: TermView<'_>) -> Result<(), Failure> {
        let Row::Quad {
            terms: [s, p, o],
            graph,
        } = row
        else {
            return Ok(());
        };
        let (Some(subject), Some(predicate)) = (terms.layout(*s), terms.layout(*p)) else {
            return Ok(());
        };
        let graph_term = if let Some(id) = graph {
            let Some(graph) = terms.layout(*id) else {
                return Ok(());
            };
            Some(graph.kind)
        } else {
            None
        };
        if predicate.text != Some(DIGEST)
            || !statement_positions(subject.kind, predicate.kind, graph_term)
        {
            return Ok(());
        }
        let Some(value) = terms.layout(*o).and_then(|term| term.text) else {
            return Ok(());
        };
        if !self.described.contains(value) {
            let mut text = String::new();
            text.try_reserve_exact(value.len())?;
            text.push_str(value);
            self.described.try_reserve(1)?;
            self.described.insert(text);
        }
        Ok(())
    }

    pub(super) fn blob(&mut self, position: u64, digest: &Digest) {
        if self.first_undescribed.is_none() && !self.described.contains(&digest_text(digest)) {
            self.first_undescribed = Some(position);
        }
    }

    pub(super) fn footer(&mut self, position: u64, count: u64, head: &[u8], actual: Option<&[u8]>) {
        let adjacent = footer_matches(position, count, head, actual);
        let misplaced = self
            .first_undescribed
            .is_some_and(|blob| covered_undescribed_blob(blob, count, false));
        self.footer = Some(adjacent && !misplaced);
        // An adjacent replacement would cover at least this same blob.
        self.prefix_violation |= adjacent && misplaced;
    }

    pub(super) fn broken(&self, complete: bool) -> bool {
        self.prefix_violation || complete && self.footer != Some(true)
    }
}
