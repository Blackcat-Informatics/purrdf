// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Range reads in the certified statement posting stream.

use core::ops::Range;

use super::super::statement_index::{Key, Posting, WIDTH};
use super::{SegmentedError, SegmentedSession, Stream, format};
use crate::{GlobalTermId, GraphMatch, QuadIds};

impl SegmentedSession {
    pub(in crate::ir::segmented) const fn has_statement_postings(&self) -> bool {
        self.header.statement_postings.is_some()
    }

    fn read_posting(&self, stream: Stream, position: u64) -> Result<Posting, SegmentedError> {
        self.fixed_record::<WIDTH>(stream, format::STATEMENT_POSTINGS, position)
            .map(Posting::decode)
    }

    fn posting_family(&self, stream: Stream, key: Key) -> Result<Range<u64>, SegmentedError> {
        let family = key.family_range(self.header.streams[1].rows, self.header.streams[2].rows)?;
        if family.end > stream.rows {
            return Err(SegmentedError::Corrupt(
                "posting family lies outside its directory",
            ));
        }
        Ok(family)
    }

    /// Exact target keys are dictionary ordinals. Use their position in the
    /// dictionary as a page hint, never as evidence of a matching rank.
    fn target_page_hint(&self, key: Key, family: &Range<u64>) -> Option<Range<u64>> {
        let per_page = (u64::from(self.header.block_bytes) - 9) / WIDTH as u64;
        let rows = family.end - family.start;
        if rows <= per_page {
            return None;
        }
        let offset = key.target_id()?.checked_sub(self.header.first_term_index)?;
        if offset >= self.header.terms {
            return None;
        }
        let relative = u128::from(offset) * u128::from(rows) / u128::from(self.header.terms);
        let index = family.start.checked_add(u64::try_from(relative).ok()?)?;
        let start = index / per_page * per_page;
        Some(start.max(family.start)..start.checked_add(per_page)?.min(family.end))
    }

    fn posting_start(
        &self,
        stream: Stream,
        key: Key,
        family: &Range<u64>,
    ) -> Result<u64, SegmentedError> {
        let mut search = family.clone();
        if let Some(page) = self.target_page_hint(key, family) {
            let first = self.read_posting(stream, page.start)?.key();
            if first >= key {
                // An equal first key can be a continuation from an earlier page.
                search.end = page.start;
            } else if self.read_posting(stream, page.end - 1)?.key() < key {
                search.start = page.end;
            } else {
                search = page;
            }
        }
        let relative = format::partition_point(search.end - search.start, |position| {
            Ok::<_, SegmentedError>(self.read_posting(stream, search.start + position)?.key() < key)
        })?;
        Ok(search.start + relative)
    }

    fn posting_range(&self, stream: Stream, key: Key) -> Result<Range<u64>, SegmentedError> {
        let family = self.posting_family(stream, key)?;
        let start = self.posting_start(stream, key, &family)?;
        let length = format::partition_point(family.end - start, |offset| {
            Ok::<_, SegmentedError>(self.read_posting(stream, start + offset)?.key() <= key)
        })?;
        Ok(start..start + length)
    }

    pub(in crate::ir::segmented) fn statement_posting_count(
        &self,
        key: Key,
    ) -> Result<u64, SegmentedError> {
        let count = || {
            let stream = self
                .header
                .statement_postings
                .ok_or(SegmentedError::Corrupt(
                    "indexed cardinality requested without its posting stream",
                ))?;
            self.posting_range(stream, key)
                .map(|range| range.end - range.start)
        };
        count().or_else(|error| self.fail(error))
    }

    pub(in crate::ir::segmented) fn indexed_statement_rows(
        &self,
        key: Key,
        graph: GraphMatch<GlobalTermId>,
    ) -> Option<impl Iterator<Item = QuadIds<GlobalTermId>> + '_> {
        let stream = self.header.statement_postings?;
        let search = || {
            let family = self.posting_family(stream, key)?;
            let start = self.posting_start(stream, key, &family)?;
            Ok(start..family.end)
        };
        let positions = search().or_else(|error| self.fail(error)).ok();
        // A failed search keeps the original failure latched and does not
        // return None, which is reserved for images without this stream.
        Some(
            positions
                .into_iter()
                .flatten()
                .map_while(move |position| {
                    // The certified order lets the reader stop at the first
                    // different key without seeking the far end of the run.
                    let posting = self
                        .read_posting(stream, position)
                        .or_else(|error| self.fail(error))
                        .ok()?;
                    if posting.key() != key {
                        return None;
                    }
                    self.row_at(key.stream(), posting.ordinal())
                        .or_else(|error| self.fail(error))
                        .ok()
                })
                .filter(move |row| graph.matches(row.g)),
        )
    }
}
