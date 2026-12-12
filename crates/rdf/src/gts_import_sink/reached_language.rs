// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Written V1 spellings reached from emitted rows, before term identity folding.

use purrdf_core::RdfTextDirection;
use purrdf_core::hash::{reserve_table_with_memory, table::HashTable, table_storage_error};
use purrdf_gts::model::Triple3;
use purrdf_hash::fixed::hash_one;
use purrdf_lex::allocation::{Memory, Resident, StorageError};
use purrdf_lex::walk::WorkList;

use crate::language_tag_forms::LanguageTagCensus;

enum SourceTerm {
    Literal(String, String, Option<RdfTextDirection>),
    Triple(Triple3),
}

/// Keep only the current segment's spellings and resolved triple edges.
/// A spelling observed through a row enters the shared census once.
pub(super) struct ReachedLanguage<'a> {
    census: &'a mut LanguageTagCensus,
    segment: Option<u64>,
    terms: HashTable<(usize, SourceTerm)>,
}

impl<'a> ReachedLanguage<'a> {
    pub(super) fn new(census: &'a mut LanguageTagCensus) -> Self {
        Self {
            census,
            segment: None,
            terms: HashTable::new(),
        }
    }

    fn select(&mut self, segment: u64) {
        if self.segment != Some(segment) {
            self.terms.clear();
            self.segment = Some(segment);
        }
    }

    fn insert(
        &mut self,
        key: usize,
        term: SourceTerm,
        memory: &mut Memory<'_, Resident>,
    ) -> Result<(), StorageError> {
        let required = self
            .terms
            .len()
            .checked_add(1)
            .ok_or(StorageError::SizeOverflow)?;
        reserve_table_with_memory(&mut self.terms, required, |term| hash_one(&term.0), memory)?;
        self.terms
            .try_insert_unique_with_control(
                hash_one(&key),
                (key, term),
                |term, _| Ok(hash_one(&term.0)),
                memory,
            )
            .map_err(|failure| table_storage_error(&failure.cause))?;
        Ok(())
    }

    pub(super) fn literal(
        &mut self,
        segment: u64,
        key: usize,
        lexical: &str,
        tag: &str,
        direction: Option<RdfTextDirection>,
    ) -> Result<(), StorageError> {
        self.select(segment);
        let mut resident = Resident;
        let mut memory = Memory::resume(
            &mut resident,
            purrdf_core::hash::hash_table_retained_bound(&self.terms)
                .ok_or(StorageError::SizeOverflow)?,
        );
        let lexical = memory.string(lexical)?;
        let tag = memory.string(tag)?;
        self.insert(
            key,
            SourceTerm::Literal(lexical, tag, direction),
            &mut memory,
        )
    }

    pub(super) fn triple(
        &mut self,
        segment: u64,
        key: usize,
        children: Triple3,
    ) -> Result<(), StorageError> {
        self.select(segment);
        let mut resident = Resident;
        let mut memory = Memory::resume(
            &mut resident,
            purrdf_core::hash::hash_table_retained_bound(&self.terms)
                .ok_or(StorageError::SizeOverflow)?,
        );
        self.insert(key, SourceTerm::Triple(children), &mut memory)
    }

    pub(super) fn row(
        &mut self,
        segment: u64,
        terms: &[usize],
        graph: Option<usize>,
    ) -> Result<(), StorageError> {
        self.select(segment);
        let mut resident = Resident;
        let mut memory = Memory::new(&mut resident);
        let mut pending: WorkList<_, 8> = WorkList::new();
        for key in terms.iter().copied().chain(graph) {
            pending.try_push_admitted(key, &mut memory)?;
        }
        while let Some(key) = pending.pop() {
            let Ok(entry) = self.terms.find_entry(hash_one(&key), |term| term.0 == key) else {
                continue;
            };
            match entry.remove().0.1 {
                SourceTerm::Literal(lexical, tag, direction) => {
                    self.census.record(&lexical, &tag, direction)?;
                }
                SourceTerm::Triple(children) => {
                    for key in <[usize; 3]>::from(children) {
                        pending.try_push_admitted(key, &mut memory)?;
                    }
                }
            }
        }
        pending.release_admitted(&mut memory)
    }
}
