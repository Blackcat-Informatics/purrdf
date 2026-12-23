// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use super::{QuadIds, QuadRow, RdfDataset, TermId};
use purrdf_lex::allocation::{Memory, Resident, StorageError};

type Predicate<'a> = dyn FnMut(&RdfDataset, QuadIds) -> bool + 'a;

impl RdfDataset {
    /// Merge inputs as in [`Self::union`], selecting assertions before importing
    /// their terms. The predicate receives the source dataset and its local IDs
    /// once per ordinary quad, in input order and then frozen order. Use
    /// [`Self::resolve`] on that source to compare values across inputs.
    ///
    /// A binding follows its target assertion in the same source and graph.
    /// Reifications without a local assertion survive. An annotation is omitted
    /// only if all local bindings of its reifier in that graph are omitted.
    /// Named graph declarations survive even when the result graph is empty.
    ///
    /// # Errors
    /// Returns a diagnostic if storage, blank scope allocation or freeze fails.
    pub fn union_filtered(
        datasets: &[&Self],
        mut keep: impl FnMut(&Self, QuadIds) -> bool,
    ) -> Result<Self, crate::RdfDiagnostic> {
        Self::union_selected(datasets, Some(&mut keep))
    }

    pub(super) fn union_selected(
        datasets: &[&Self],
        mut keep: Option<&mut Predicate<'_>>,
    ) -> Result<Self, crate::RdfDiagnostic> {
        let mut builder = Self::agreed_builder(datasets);
        for &source in datasets {
            if let Some(predicate) = &mut keep {
                builder.push_selected(source, Some(&mut UnionSelection::new(predicate)))?;
            } else {
                builder.push_dataset(source)?;
            }
        }
        Ok(builder.validate()?.freeze_owned()?)
    }
}

/// Source-local decisions for a resident union. Annotations are ordered by
/// resource, so only one resource's graph membership needs to survive a probe.
pub(in crate::ir) struct UnionSelection<'a> {
    keep: &'a mut Predicate<'a>,
    rejected: Vec<u64>,
    resource: Option<TermId>,
    bindings: Vec<(Option<TermId>, bool)>,
}

impl<'a> UnionSelection<'a> {
    fn new(keep: &'a mut Predicate<'a>) -> Self {
        Self {
            keep,
            rejected: Vec::new(),
            resource: None,
            bindings: Vec::new(),
        }
    }

    pub(in crate::ir) fn keep_quad(
        &mut self,
        source: &RdfDataset,
        ordinal: usize,
        quad: QuadIds,
    ) -> Result<bool, StorageError> {
        let keep = (self.keep)(source, quad);
        if !keep && !source.reifiers.is_empty() {
            // The first exclusion pays one bit per source quad. A base-only
            // source or a keep-all predicate needs no decision storage.
            if self.rejected.is_empty() {
                let words = source.quad_count().div_ceil(64);
                Memory::new(&mut Resident).reserve(&mut self.rejected, words)?;
                self.rejected.resize(words, 0);
            }
            self.rejected[ordinal / 64] |= 1 << (ordinal % 64);
        }
        Ok(keep)
    }

    pub(in crate::ir) fn keep_binding(
        &self,
        source: &RdfDataset,
        target: TermId,
        g: Option<TermId>,
    ) -> bool {
        if self.rejected.is_empty() {
            return true;
        }
        let [s, p, o] = source.dictionary.triple_components(target);
        match source.quads.binary_search(&QuadRow { s, p, o, g }) {
            Ok(i) => self.rejected[i / 64] & (1 << (i % 64)) == 0,
            Err(_) => true,
        }
    }

    pub(in crate::ir) fn keep_annotation(
        &mut self,
        source: &RdfDataset,
        r: TermId,
        g: Option<TermId>,
    ) -> Result<bool, StorageError> {
        if self.rejected.is_empty() {
            return Ok(true);
        }
        if self.resource != Some(r) {
            self.bindings.clear();
            let start = source.reifiers.partition_point(|row| row.0 < r);
            for &(_, target, graph) in source.reifiers[start..].iter().take_while(|row| row.0 == r)
            {
                let retained = self.keep_binding(source, target, graph);
                Resident::push(&mut self.bindings, (graph, retained))?;
            }
            self.bindings.sort_unstable();
            self.resource = Some(r);
        }
        Ok(self.bindings.binary_search(&(g, false)).is_err()
            || self.bindings.binary_search(&(g, true)).is_ok())
    }
}
