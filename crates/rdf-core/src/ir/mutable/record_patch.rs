// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::{borrow::Cow, collections::TryReserveError, ops::ControlFlow};

use purrdf_iri::IriReadError;
use purrdf_lex::allocation::{Memory, Resident, StorageError};

use crate::{
    RdfDiagnostic, TermValue,
    hash::{FastSet, table::HashTable},
    ir::NativeBuildError,
};

use super::{DeltaTermId, MutTermId, MutableDataset, QuadKey, RecordKey, RecordKind, RecordValues};

struct PreparedPatch {
    remove: Vec<RecordKey>,
    insert: Vec<RecordKey>,
    graph_rows: Option<(MutTermId, usize)>,
}

// The graph is common to the complete batch. Only an object may contain
// language tags, because physical record validation requires native resource
// subjects and IRI predicates.
struct PatchFact<'a> {
    kind: RecordKind,
    subject: &'a TermValue,
    predicate: &'a TermValue,
    object: Cow<'a, TermValue>,
}

impl<'a> PatchFact<'a> {
    fn new(record: &'a RecordValues) -> Result<Self, StorageError> {
        Ok(Self {
            kind: record.kind,
            subject: &record.quad.s,
            predicate: &record.quad.p,
            object: record.quad.o.language_identity()?,
        })
    }

    /// Table hash of this fact through fallible traversal scratch.
    fn try_hash(&self) -> Result<u64, StorageError> {
        Ok(crate::hash::hash_of(&(
            self.kind as u8,
            super::try_hash_of(self.subject)?,
            super::try_hash_of(self.predicate)?,
            super::try_hash_of(&self.object)?,
        )))
    }

    fn try_eq(&self, other: &Self) -> Result<bool, StorageError> {
        let same =
            |a: &TermValue, b: &TermValue| a.try_eq(b).map_err(|_| StorageError::AllocationFailed);
        Ok(self.kind == other.kind
            && same(self.subject, other.subject)?
            && same(self.predicate, other.predicate)?
            && same(&self.object, &other.object)?)
    }

    fn key(
        &self,
        subject: MutTermId,
        predicate: MutTermId,
        object: MutTermId,
        graph: Option<MutTermId>,
    ) -> RecordKey {
        RecordKey {
            kind: self.kind,
            quad: QuadKey {
                s: subject,
                p: predicate,
                o: object,
                g: graph,
            },
        }
    }
}

/// Distinct physical facts of one patch side, keyed by a fallible hash and
/// compared through fallible equality.
#[derive(Default)]
struct FactSet<'a>(HashTable<(u64, PatchFact<'a>)>);

impl<'a> FactSet<'a> {
    fn with_capacity(facts: usize) -> Result<Self, StorageError> {
        let mut table = HashTable::new();
        table
            .try_reserve(facts, |entry: &(u64, PatchFact<'a>)| entry.0)
            .map_err(|_| StorageError::AllocationFailed)?;
        Ok(Self(table))
    }

    fn contains(&self, hash: u64, fact: &PatchFact<'_>) -> Result<bool, StorageError> {
        for (stored, known) in self.0.iter_hash(hash) {
            if *stored == hash && known.try_eq(fact)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    fn insert(&mut self, hash: u64, fact: PatchFact<'a>) {
        // The input length bounds all insertions and was reserved up front.
        self.0.insert_unique(hash, (hash, fact), |entry| entry.0);
    }
}

/// Older value inserts may fold to one language identity on freeze.
#[derive(Default)]
struct DeltaAliases(HashTable<(u64, TermValue, Vec<DeltaTermId>)>);

impl DeltaAliases {
    fn add(&mut self, identity: TermValue, id: DeltaTermId) -> Result<(), StorageError> {
        let hash = super::try_hash_of(&identity)?;
        for (stored, known, ids) in self.0.iter_hash_mut(hash) {
            if *stored == hash
                && known
                    .try_eq(&identity)
                    .map_err(|_| StorageError::AllocationFailed)?
            {
                ids.try_reserve(1).map_err(allocation)?;
                ids.push(id);
                return Ok(());
            }
        }
        let mut ids = Vec::new();
        ids.try_reserve_exact(1).map_err(allocation)?;
        ids.push(id);
        self.0
            .try_reserve(1, |entry| entry.0)
            .map_err(|_| StorageError::AllocationFailed)?;
        self.0
            .insert_unique(hash, (hash, identity, ids), |entry| entry.0);
        Ok(())
    }

    fn get(&self, identity: &TermValue) -> Result<&[DeltaTermId], StorageError> {
        let hash = super::try_hash_of(identity)?;
        for (stored, known, ids) in self.0.iter_hash(hash) {
            if *stored == hash
                && known
                    .try_eq(identity)
                    .map_err(|_| StorageError::AllocationFailed)?
            {
                return Ok(ids);
            }
        }
        Ok(&[])
    }
}

impl MutableDataset {
    /// Apply a batch of explicit physical removals and insertions in one
    /// existing graph. Duplicate records on either side have no additional
    /// effect. An already-present insertion or absent removal changes no row.
    /// A named graph must contain a row before and after the batch.
    ///
    /// Fresh list identities must be distinct and absent from graph declarations
    /// and retained native terms, including triple components, literal datatypes
    /// and scoped blanks inside composite lexical forms. No row is reclassified.
    ///
    /// # Errors
    /// Refuses invalid records, a wrong or empty named graph, overlapping
    /// removal and insertion records, reused identities, or storage admission.
    /// A refusal changes neither physical membership nor retained term identity.
    pub fn apply_record_patch(
        &mut self,
        graph: Option<&TermValue>,
        remove: &[RecordValues],
        insert: &[RecordValues],
        fresh: &[TermValue],
    ) -> Result<(), NativeBuildError> {
        let checkpoint = self.delta.values.len();
        let prepared = match self.prepare_record_patch(graph, remove, insert, fresh) {
            Ok(prepared) => prepared,
            Err(error) => {
                self.delta.rollback(checkpoint);
                return Err(error);
            }
        };

        // The exact effective keys and the maximum growth of every affected
        // table were admitted together. Exact ordinary membership uses the
        // resident SPOG order, and the other roles probe their frozen ranges.
        // No graph declaration transition or lazy index construction runs.
        for key in prepared.remove {
            let changed = self.remove_record_rows(key);
            debug_assert!(changed);
            self.caller_remove(key);
            self.forget_classification(key);
        }
        for key in prepared.insert {
            let changed = self.insert_record_rows(key, None);
            debug_assert!(changed);
            self.caller_insert(key);
        }
        if let Some((graph, rows)) = prepared.graph_rows {
            self.graph_rows.insert(graph, rows);
        }
        Ok(())
    }

    fn prepare_record_patch(
        &mut self,
        graph: Option<&TermValue>,
        remove: &[RecordValues],
        insert: &[RecordValues],
        fresh: &[TermValue],
    ) -> Result<PreparedPatch, NativeBuildError> {
        let graph_id = graph
            .map(|name| {
                Self::check_graph_name(name)?;
                self.try_find_value(name)?
                    .ok_or_else(|| NativeBuildError::from(empty_graph()))
            })
            .transpose()?;
        self.check_patch_freshness(fresh)?;
        let aliases = if patch_touches_language(remove.iter().chain(insert))? {
            self.patch_delta_aliases()?
        } else {
            DeltaAliases::default()
        };

        let mut removed = Vec::new();
        let mut inserted = Vec::new();
        inserted.try_reserve(insert.len()).map_err(allocation)?;
        let mut removals = FactSet::with_capacity(remove.len())?;
        let mut additions = FactSet::with_capacity(insert.len())?;
        for record in insert {
            check_record_graph(record, graph)?;
            let fact = PatchFact::new(record)?;
            let hash = fact.try_hash()?;
            if additions.contains(hash, &fact)? {
                continue;
            }
            if !self
                .patch_existing_keys(&fact, &aliases, graph_id)?
                .any(|key| self.contains_record_key(key))
            {
                let quad = self
                    .key_of_terms(fact.subject, fact.predicate, &fact.object, graph)
                    .map_err(key_error)?;
                inserted.push(RecordKey {
                    kind: fact.kind,
                    quad,
                });
            }
            additions.insert(hash, fact);
        }
        for record in remove {
            check_record_graph(record, graph)?;
            let fact = PatchFact::new(record)?;
            let hash = fact.try_hash()?;
            if additions.contains(hash, &fact)? {
                return Err(RdfDiagnostic::error(
                    "rdf-ir-patch-overlap",
                    "the same physical record is both removed and inserted",
                )
                .into());
            }
            if !removals.contains(hash, &fact)? {
                for key in self.patch_existing_keys(&fact, &aliases, graph_id)? {
                    if self.contains_record_key(key) {
                        removed.try_reserve(1).map_err(allocation)?;
                        removed.push(key);
                    }
                }
                removals.insert(hash, fact);
            }
        }
        let graph_rows = graph_id
            .map(|id| self.patch_graph_rows(id, removed.len(), inserted.len()))
            .transpose()?;
        self.reserve_record_patch(&removed, &inserted, graph_rows.is_some())?;
        let graph_rows = graph_rows.filter(|_| !removed.is_empty() || !inserted.is_empty());
        Ok(PreparedPatch {
            remove: removed,
            insert: inserted,
            graph_rows,
        })
    }

    fn check_patch_freshness(&self, fresh: &[TermValue]) -> Result<(), NativeBuildError> {
        if fresh.is_empty() {
            return Ok(());
        }
        let mut blanks = Vec::new();
        let mut iris = FastSet::default();
        blanks.try_reserve(fresh.len()).map_err(allocation)?;
        iris.try_reserve(fresh.len()).map_err(allocation)?;
        for identity in fresh {
            Self::check_graph_name(identity)?;
            let unique = match identity {
                TermValue::Blank { label, scope } => {
                    blanks.push((label.as_str(), *scope));
                    true
                }
                TermValue::Iri(iri) => iris.insert(iri.as_str()),
                _ => false,
            };
            // `check_graph_name` admitted only an IRI or a blank, so the
            // `has_named_graph` hash, its term comparison and its frozen-table
            // lookup all visit one leaf, which the inline work list holds
            // without allocating. Widening `fresh` to other terms must make
            // that lookup fallible first.
            if !unique || self.try_find_value(identity)?.is_some() || self.has_named_graph(identity)
            {
                return Err(identity_in_use().into());
            }
        }
        let blank_count = blanks.len();
        blanks.sort_unstable();
        blanks.dedup();
        if blanks.len() != blank_count {
            return Err(identity_in_use().into());
        }
        let mut resident = Resident;
        let mut memory = Memory::new(&mut resident);
        if !blanks.is_empty()
            && self
                .visit_blank_identities_with_memory(
                    |label, scope| {
                        if blanks
                            .binary_search_by(|(known_label, known_scope)| {
                                (*known_label).cmp(label).then(known_scope.cmp(&scope))
                            })
                            .is_ok()
                        {
                            ControlFlow::Break(())
                        } else {
                            ControlFlow::Continue(())
                        }
                    },
                    &mut memory,
                )?
                .is_break()
        {
            return Err(identity_in_use().into());
        }
        if !iris.is_empty() {
            for term in &self.delta.values {
                if term
                    .visit_terms_with_memory(
                        |term, _| {
                            let iri = match term {
                                TermValue::Iri(iri) => Some(iri),
                                TermValue::Literal { datatype, .. } => Some(datatype),
                                _ => None,
                            };
                            Ok(if iri.is_some_and(|iri| iris.contains(iri.as_str())) {
                                ControlFlow::Break(())
                            } else {
                                ControlFlow::Continue(())
                            })
                        },
                        &mut memory,
                    )?
                    .is_break()
                {
                    return Err(identity_in_use().into());
                }
            }
        }
        Ok(())
    }

    // Older value-based insertions can leave a quoted or literal delta term
    // under a non-folded raw key. Its frozen view already folds the tag. Apply
    // the same law to only the matching physical records of this patch.
    fn patch_delta_aliases(&self) -> Result<DeltaAliases, StorageError> {
        let mut aliases = DeltaAliases::default();
        for (index, term) in self.delta.values.iter().enumerate() {
            if let Cow::Owned(identity) = term.language_identity()? {
                let id = DeltaTermId(u32::try_from(index).map_err(|_| StorageError::SizeOverflow)?);
                aliases.add(identity, id)?;
            }
        }
        Ok(aliases)
    }

    fn patch_existing_keys<'a>(
        &self,
        fact: &'a PatchFact<'_>,
        aliases: &'a DeltaAliases,
        graph: Option<MutTermId>,
    ) -> Result<impl Iterator<Item = RecordKey> + 'a, StorageError> {
        let positions = match self.try_find_value(fact.subject)? {
            Some(subject) => self
                .try_find_value(fact.predicate)?
                .map(|predicate| (subject, predicate)),
            None => None,
        };
        let canonical = self.try_find_value(&fact.object)?;
        let aliases = aliases
            .get(fact.object.as_ref())?
            .iter()
            .copied()
            .map(MutTermId::Delta);
        Ok(canonical
            .into_iter()
            .chain(aliases)
            .filter_map(move |object| {
                let (subject, predicate) = positions?;
                Some(fact.key(subject, predicate, object, graph))
            }))
    }

    fn patch_graph_rows(
        &self,
        graph: MutTermId,
        removed: usize,
        inserted: usize,
    ) -> Result<(MutTermId, usize), NativeBuildError> {
        let before = self
            .graph_rows
            .get(&graph)
            .copied()
            .unwrap_or_else(|| match graph {
                MutTermId::Base(id) => self.base.named_graph_row_count(id),
                MutTermId::Delta(_) => 0,
            });
        let after = before
            .checked_sub(removed)
            .and_then(|rows| rows.checked_add(inserted))
            .ok_or(StorageError::SizeOverflow)?;
        if before == 0 || after == 0 {
            return Err(empty_graph().into());
        }
        Ok((graph, after))
    }

    fn reserve_record_patch(
        &mut self,
        removed: &[RecordKey],
        inserted: &[RecordKey],
        named: bool,
    ) -> Result<(), StorageError> {
        let additions = inserted.len();
        let deletions = removed.len();
        // A removal can also suppress its previously reclassified sources.
        // Classification only changes the role, not the quad value, so there
        // are at most this many origins plus the directly removed key.
        let suppressions = deletions
            .checked_mul(RecordKind::ALL.len() + 1)
            .ok_or(StorageError::SizeOverflow)?;
        let added_ordinals = u64::try_from(additions).map_err(|_| StorageError::SizeOverflow)?;
        self.next_added_ord
            .checked_add(added_ordinals)
            .ok_or(StorageError::SizeOverflow)?;
        self.base
            .rdf_row_count()
            .checked_add(self.added.len())
            .and_then(|rows| rows.checked_add(additions))
            .ok_or(StorageError::SizeOverflow)?;
        self.added.try_reserve(additions).map_err(allocation)?;
        self.added_ord.try_reserve(additions).map_err(allocation)?;
        let reifiers = inserted
            .iter()
            .filter(|row| row.kind == RecordKind::Reifier)
            .count();
        self.added_reifiers
            .try_reserve(reifiers)
            .map_err(allocation)?;
        self.caller_added
            .try_reserve(additions)
            .map_err(allocation)?;
        self.added_values
            .try_reserve(additions)
            .map_err(allocation)?;
        self.suppressed.try_reserve(deletions).map_err(allocation)?;
        self.caller_suppressed
            .try_reserve(suppressions)
            .map_err(allocation)?;
        self.suppressed_values
            .try_reserve(deletions)
            .map_err(allocation)?;
        if named && (additions != 0 || deletions != 0) {
            self.graph_rows.try_reserve(1).map_err(allocation)?;
        }
        Ok(())
    }
}

fn check_record_graph(
    record: &RecordValues,
    graph: Option<&TermValue>,
) -> Result<(), NativeBuildError> {
    let same_graph = match (record.quad.g.as_ref(), graph) {
        (None, None) => true,
        (Some(a), Some(b)) => a.try_eq(b).map_err(|_| StorageError::AllocationFailed)?,
        _ => false,
    };
    if !same_graph {
        return Err(RdfDiagnostic::error(
            "rdf-ir-patch-graph",
            "a patch record names a different graph",
        )
        .into());
    }
    super::super::validate::validate_record_native(record)
}

fn patch_touches_language<'a>(
    records: impl Iterator<Item = &'a RecordValues>,
) -> Result<bool, StorageError> {
    let mut resident = Resident;
    let mut memory = Memory::new(&mut resident);
    for record in records {
        if record
            .quad
            .o
            .visit_terms_with_memory(
                |term, _| {
                    Ok(
                        if matches!(
                            term,
                            TermValue::Literal {
                                language: Some(_),
                                ..
                            }
                        ) {
                            ControlFlow::Break(())
                        } else {
                            ControlFlow::Continue(())
                        },
                    )
                },
                &mut memory,
            )?
            .is_break()
        {
            return Ok(true);
        }
    }
    Ok(false)
}

fn identity_in_use() -> RdfDiagnostic {
    RdfDiagnostic::error(
        "rdf-ir-patch-identity-in-use",
        "a fresh patch identity is already in use",
    )
}

fn empty_graph() -> RdfDiagnostic {
    RdfDiagnostic::error(
        "rdf-ir-patch-empty-graph",
        "a named graph must contain a row before and after a record patch",
    )
}

const fn allocation(_: TryReserveError) -> StorageError {
    StorageError::AllocationFailed
}

fn key_error(error: IriReadError) -> NativeBuildError {
    match error {
        IriReadError::Storage(error) => error.into(),
        lexical @ IriReadError::Lexical(_) => RdfDiagnostic::from(lexical).into(),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        MutableDataset, NativeBuildError, RecordKind, RecordValues, StorageError, TermValue,
    };
    use crate::{
        GraphExistenceMode, GraphMatchValue, QuadValues, RdfDatasetBuilder,
        ir::builder::LocalCapacity,
    };
    use purrdf_lex::allocation::CapacitySpace;

    const G: &str = "https://example.org/g";
    const S: &str = "https://example.org/s";
    const P: &str = "https://example.org/p";

    fn row(kind: RecordKind, object: &str) -> RecordValues {
        RecordValues {
            kind,
            quad: QuadValues::quad(
                TermValue::iri(S),
                TermValue::iri(P),
                TermValue::iri(object),
                TermValue::iri(G),
            ),
        }
    }

    #[test]
    fn late_delta_capacity_refusal_does_not_publish_the_first_record_or_its_term() {
        let old = row(RecordKind::Ordinary, "https://example.org/old");
        let new = row(RecordKind::Ordinary, "https://example.org/new");
        let another = row(RecordKind::Ordinary, "https://example.org/another");
        let mut builder = RdfDatasetBuilder::new();
        builder.push_record(&old).unwrap();
        let mut dataset = MutableDataset::new(builder.freeze().unwrap());
        let graph = TermValue::iri(G);
        let before = dataset.work_stats();
        dataset.delta.capacity = LocalCapacity::Reduced {
            terms: 1,
            text: u32::MAX,
            rows: u32::MAX,
        };
        let patch = [new, another];
        let error = dataset
            .apply_record_patch(Some(&graph), std::slice::from_ref(&old), &patch, &[])
            .unwrap_err();
        let NativeBuildError::Storage(StorageError::Capacity(capacity)) = error else {
            panic!("wrong native refusal: {error}");
        };
        assert_eq!(capacity.space, CapacitySpace::DeltaTerms);
        assert_eq!(capacity.attempted(), 2);
        assert_eq!(dataset.work_stats(), before);
        assert_eq!(dataset.delta.values.len(), 0);
        assert!(dataset.delta.index.is_empty());
        assert_eq!(dataset.added_len(), 0);
        assert_eq!(dataset.suppressed_len(), 0);
        assert_eq!(
            dataset
                .records_for_pattern(None, None, None, GraphMatchValue::Named(&graph))
                .unwrap(),
            std::slice::from_ref(&old)
        );

        dataset.delta.capacity = LocalCapacity::Reduced {
            terms: 2,
            text: u32::MAX,
            rows: u32::MAX,
        };
        dataset
            .apply_record_patch(Some(&graph), &[old], &patch, &[])
            .unwrap();
        assert_eq!(dataset.added_len(), 2);
        assert_eq!(dataset.suppressed_len(), 1);
        let rows = dataset
            .records_for_pattern(None, None, None, GraphMatchValue::Named(&graph))
            .unwrap();
        assert_eq!(rows.len(), 2);
        assert!(patch.iter().all(|row| rows.contains(row)));
    }

    #[test]
    fn freshness_includes_delta_only_nested_identities() {
        let old = row(RecordKind::Ordinary, "https://example.org/old");
        let mut builder = RdfDatasetBuilder::new();
        builder.push_record(&old).unwrap();
        let mut dataset = MutableDataset::new(builder.freeze().unwrap());
        let graph = TermValue::iri(G);
        let nested_blank = TermValue::Blank {
            label: "held".to_owned(),
            scope: crate::BlankScope(7),
        };
        let nested_iri = TermValue::iri("https://example.org/nested-predicate");
        let embedded_blank = TermValue::blank("embedded");
        let nested = RecordValues {
            kind: RecordKind::Ordinary,
            quad: QuadValues::quad(
                TermValue::iri(S),
                TermValue::iri(P),
                TermValue::Triple {
                    s: crate::TermBox::new(nested_blank.clone()),
                    p: crate::TermBox::new(nested_iri.clone()),
                    o: crate::TermBox::new(TermValue::typed_literal(
                        "[_:embedded]",
                        purrdf_cdt::CDT_LIST,
                    )),
                },
                graph.clone(),
            ),
        };
        assert!(dataset.insert_record(&nested).unwrap());
        let current = dataset.effective_count();
        for candidate in [
            nested_blank,
            nested_iri,
            embedded_blank,
            TermValue::iri(purrdf_cdt::CDT_LIST),
        ] {
            assert!(dataset.find_value(&candidate).is_none());
            let patch = [RecordValues {
                kind: RecordKind::Ordinary,
                quad: QuadValues {
                    o: candidate.clone(),
                    ..old.quad.clone()
                },
            }];
            let error = dataset
                .apply_record_patch(Some(&graph), &[], &patch, std::slice::from_ref(&candidate))
                .unwrap_err();
            assert!(
                matches!(error, NativeBuildError::Diagnostic(diag) if diag.code == "rdf-ir-patch-identity-in-use")
            );
            assert_eq!(dataset.effective_count(), current);
            assert!(dataset.find_value(&candidate).is_none());
        }
        let fresh = TermValue::Blank {
            label: "held".to_owned(),
            scope: crate::BlankScope(8),
        };
        let patch = [RecordValues {
            kind: RecordKind::Ordinary,
            quad: QuadValues {
                o: fresh.clone(),
                ..old.quad
            },
        }];
        dataset
            .apply_record_patch(Some(&graph), &[], &patch, &[fresh])
            .unwrap();
        assert_eq!(dataset.effective_count(), current + 1);
    }

    fn language_row(tag: &str) -> RecordValues {
        RecordValues {
            kind: RecordKind::Ordinary,
            quad: QuadValues::quad(
                TermValue::iri(S),
                TermValue::iri(P),
                TermValue::Literal {
                    lexical_form: "cat".to_owned(),
                    datatype: purrdf_iri::vocab::rdf::LANG_STRING.to_owned(),
                    language: Some(tag.to_owned()),
                    direction: None,
                },
                TermValue::iri(G),
            ),
        }
    }

    #[test]
    fn delta_language_aliases_resolve_to_the_same_patch_identity() {
        let anchor = row(RecordKind::Ordinary, "https://example.org/anchor");
        let mut builder = RdfDatasetBuilder::new();
        builder.push_record(&anchor).unwrap();
        let mut dataset = MutableDataset::new(builder.freeze().unwrap());
        let graph = TermValue::iri(G);

        assert!(dataset.insert_record(&language_row("EN")).unwrap());
        assert!(dataset.insert_record(&language_row("en")).unwrap());
        // A semantically present insertion must not append a third physical row.
        dataset
            .apply_record_patch(Some(&graph), &[], &[language_row("eN")], &[])
            .unwrap();
        assert_eq!(dataset.effective_count(), 3);

        dataset
            .apply_record_patch(
                Some(&graph),
                &[language_row("en")],
                &[language_row("Fr"), language_row("FR")],
                &[],
            )
            .unwrap();
        assert_eq!(dataset.effective_count(), 2);
        assert_eq!(dataset.added_len(), 1);
        let rows = dataset
            .records_for_pattern(None, None, None, GraphMatchValue::Named(&graph))
            .unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows.contains(&anchor));
        assert!(rows.contains(&language_row("fr")));
    }

    #[test]
    fn existing_graph_batch_validates_net_lifetime_and_only_touches_explicit_roles() {
        let old = row(RecordKind::Ordinary, "https://example.org/old");
        let new = row(RecordKind::Ordinary, "https://example.org/new");
        let annotation = RecordValues {
            kind: RecordKind::Annotation,
            quad: old.quad.clone(),
        };
        let graph = TermValue::iri(G);
        let mut empty_base = RdfDatasetBuilder::new();
        let declared = empty_base.intern_iri(G).unwrap();
        empty_base.declare_named_graph(declared).unwrap();
        let mut empty = MutableDataset::new(empty_base.freeze().unwrap());
        assert!(matches!(
            empty.apply_record_patch(Some(&graph), &[], std::slice::from_ref(&new), &[]),
            Err(NativeBuildError::Diagnostic(diag)) if diag.code == "rdf-ir-patch-empty-graph"
        ));
        assert!(empty.has_named_graph(&graph));
        assert_eq!(empty.effective_count(), 0);
        assert_eq!(empty.delta.values.len(), 0);

        for mode in [
            GraphExistenceMode::Implicit,
            GraphExistenceMode::RememberEmpty,
        ] {
            let mut builder = RdfDatasetBuilder::new();
            builder.push_record(&old).unwrap();
            let mut dataset =
                MutableDataset::new_with_graph_existence(builder.freeze().unwrap(), mode);
            let error = dataset
                .apply_record_patch(Some(&graph), std::slice::from_ref(&old), &[], &[])
                .unwrap_err();
            assert!(
                matches!(error, NativeBuildError::Diagnostic(diag) if diag.code == "rdf-ir-patch-empty-graph")
            );
            assert_eq!(dataset.effective_count(), 1);
            assert!(dataset.has_named_graph(&graph));
            dataset
                .apply_record_patch(
                    Some(&graph),
                    &[old.clone(), old.clone()],
                    &[new.clone(), new.clone(), annotation.clone()],
                    &[],
                )
                .unwrap();
            dataset
                .apply_record_patch(
                    Some(&graph),
                    std::slice::from_ref(&old),
                    std::slice::from_ref(&new),
                    &[],
                )
                .unwrap();
            let rows = dataset
                .records_for_pattern(None, None, None, GraphMatchValue::Named(&graph))
                .unwrap();
            assert_eq!(rows.len(), 2);
            assert!(rows.contains(&annotation));
            assert!(rows.contains(&new));
            assert_eq!(dataset.added_len(), 2);
            assert_eq!(dataset.suppressed_len(), 1);
        }
    }
}
