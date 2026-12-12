// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Opt-in written language forms, separate from native RDF term identity.

use std::ops::Range;

use purrdf_core::RdfTextDirection;
use purrdf_core::hash::{
    hash_table_retained_bound, table::HashTable, table_storage_error, try_reserve_table_with_memory,
};
use purrdf_hash::fixed::hash_one;
use purrdf_lex::allocation::{Memory, Resident, StorageError, growth_capacity};

/// Counts of distinct language-tagged literals by their written tag case.
///
/// The key is decoded lexical text, the exact written tag and base direction.
/// A repeat across statements, graphs or segments counts once. A distinct
/// written tag can count again even when the dataset folds it to the same term.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
#[non_exhaustive]
pub struct LanguageTagForms {
    /// Tags with no uppercase ASCII letter.
    pub lower: u64,
    /// Tags with uppercase and no lowercase ASCII letters.
    pub upper: u64,
    /// Tags with both uppercase and lowercase ASCII letters.
    pub mixed: u64,
}

#[derive(Debug)]
struct Spelling {
    lexical: Range<usize>,
    tag: Range<usize>,
    direction: Option<RdfTextDirection>,
    hash: u64,
}

#[derive(Debug, Default)]
pub(crate) struct LanguageTagCensus {
    text: String,
    entries: HashTable<Spelling>,
    counts: LanguageTagForms,
}

impl LanguageTagCensus {
    pub(crate) fn record_text_graph(
        &mut self,
        graph: &crate::native_codecs::ser_model::SerGraph,
    ) -> Result<(), StorageError> {
        for term in &graph.terms {
            if let (Some(tag), Some(lexical)) = (term.lang.as_deref(), term.value.as_deref()) {
                let direction = term
                    .direction
                    .as_deref()
                    .and_then(RdfTextDirection::from_str_token);
                self.record(lexical, tag, direction)?;
            }
        }
        Ok(())
    }

    pub(crate) fn record_literal(
        &mut self,
        literal: &crate::RdfLiteral,
    ) -> Result<(), StorageError> {
        if let Some(tag) = &literal.language {
            self.record(&literal.lexical_form, tag, literal.direction)?;
        }
        Ok(())
    }

    pub(crate) fn record(
        &mut self,
        lexical: &str,
        tag: &str,
        direction: Option<RdfTextDirection>,
    ) -> Result<(), StorageError> {
        let hash = hash_one(&(lexical, tag, direction));
        if self
            .entries
            .find(hash, |entry| {
                self.text[entry.lexical.clone()] == *lexical
                    && self.text[entry.tag.clone()] == *tag
                    && entry.direction == direction
            })
            .is_some()
        {
            return Ok(());
        }

        let count = match (
            tag.bytes().any(|byte| byte.is_ascii_uppercase()),
            tag.bytes().any(|byte| byte.is_ascii_lowercase()),
        ) {
            (false, _) => &mut self.counts.lower,
            (true, false) => &mut self.counts.upper,
            (true, true) => &mut self.counts.mixed,
        };
        let total = count.checked_add(1).ok_or(StorageError::SizeOverflow)?;
        let start = self.text.len();
        let tag_start = start
            .checked_add(lexical.len())
            .ok_or(StorageError::SizeOverflow)?;
        let end = tag_start
            .checked_add(tag.len())
            .ok_or(StorageError::SizeOverflow)?;
        let bytes = hash_table_retained_bound(&self.entries)
            .and_then(|bytes| bytes.checked_add(self.text.capacity()))
            .ok_or(StorageError::SizeOverflow)?;
        let required = self
            .entries
            .len()
            .checked_add(1)
            .ok_or(StorageError::SizeOverflow)?;
        let mut resident = Resident;
        let mut memory = Memory::resume(&mut resident, bytes);
        if end > self.text.capacity() {
            let capacity = growth_capacity::<u8>(self.text.capacity(), end)?;
            memory.reserve_string(&mut self.text, capacity)?;
        }
        try_reserve_table_with_memory(
            &mut self.entries,
            required,
            |entry, _| Ok(entry.hash),
            &mut memory,
        )?;
        self.entries
            .try_insert_unique_with_control(
                hash,
                Spelling {
                    lexical: start..tag_start,
                    tag: tag_start..end,
                    direction,
                    hash,
                },
                |entry, _| Ok(entry.hash),
                &mut memory,
            )
            .map_err(|failure| table_storage_error(&failure.cause))?;
        self.text.push_str(lexical);
        self.text.push_str(tag);
        *count = total;
        Ok(())
    }

    pub(crate) const fn forms(&self) -> LanguageTagForms {
        self.counts
    }
}
