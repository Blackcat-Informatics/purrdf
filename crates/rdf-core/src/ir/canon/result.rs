// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Immutable canonical output retained under its source's original admission.

use purrdf_lex::allocation::{SharedOwned, StorageError};
use std::ops::Range;

use super::ownership::SourceGrant;
use super::{CanonError, CanonPresentation};
use crate::{DatasetView, TermId, ViewTermId};

#[derive(Debug, PartialEq, Eq)]
struct Fields<Id> {
    nquads: String,
    labels: Box<[(Id, Range<usize>)]>,
    label_text: Box<str>,
}

/// The result of canonicalizing a dataset or a view of one.
///
/// Generic over the id type `Id` — the [`Id`](DatasetView::Id) of the view
/// that produced it — and **defaulted to [`TermId`]**, so the bare spelling
/// `Canonicalized` continues to name the `&RdfDataset` result everywhere.
/// Cloning shares the immutable payload and its original admission. Text and
/// labels are borrowed from this owner and cannot be detached by moving fields.
#[derive(Clone, Debug)]
pub struct Canonicalized<Id = TermId> {
    payload: SharedOwned<Fields<Id>>,
    presentation: Option<CanonPresentation>,
    /// Bytes admitted to the source's owned account for the payload, header
    /// included.
    retained: usize,
}

impl<Id: ViewTermId> Canonicalized<Id> {
    /// Bytes admitted to the source's owned account for this result and
    /// released with its last clone.
    pub(super) const fn retained_bytes(&self) -> usize {
        self.retained
    }

    /// The canonical document with a final line feed on each statement.
    ///
    /// Nested refinement writes statements in binary line order with
    /// decimal blank-node labels. The text omits empty graph declarations
    /// and non-statement records. Use [`crate::datasets_isomorphic`] to
    /// compare complete datasets.
    ///
    /// [`crate::canonical_rdfc10`] and [`crate::rdfc12`] sort and deduplicate
    /// text lines bytewise and use `_:c14nN` labels. The extended profile
    /// can render reifiers and annotations through reserved sentinel IRIs
    /// or as ordinary statements. The standard operation refuses both
    /// kinds of statement-layer rows.
    #[must_use]
    pub fn nquads(&self) -> &str {
        &self.payload.nquads
    }

    /// The statement presentation of [`Self::nquads`], or `None` for
    /// nested refinement. The extended profile reports
    /// [`CanonPresentation::Overlay`] or [`CanonPresentation::FlatAssertion`].
    /// [`crate::canonical_rdfc10`] reports [`CanonPresentation::FlatAssertion`].
    /// Retain the [`crate::CanonicalAttestation`] to distinguish algorithms,
    /// versions and hash choices.
    #[must_use]
    pub fn presentation(&self) -> Option<CanonPresentation> {
        self.presentation
    }

    /// Map each view-local blank identifier to its label without `_:`.
    /// Nested refinement uses decimal positions. The standard and extended
    /// profiles use labels such as `c14n0`. The labels are ASCII alphanumeric.
    /// Symmetric graphs can assign different labels to interchangeable
    /// blanks while producing the same canonical bytes.
    pub fn labels(&self) -> impl ExactSizeIterator<Item = (Id, &str)> {
        self.payload
            .labels
            .iter()
            .map(|(id, label)| (*id, &self.payload.label_text[label.clone()]))
    }

    /// The canonical label for one view-local blank id, without `_:`.
    #[must_use]
    pub fn label(&self, id: &Id) -> Option<&str> {
        self.payload
            .labels
            .binary_search_by_key(id, |(key, _)| *key)
            .ok()
            .map(|index| &self.payload.label_text[self.payload.labels[index].1.clone()])
    }

    /// Number of issued blank labels.
    #[must_use]
    pub fn label_count(&self) -> usize {
        self.payload.labels.len()
    }
}

impl<Id: ViewTermId> AsRef<str> for Canonicalized<Id> {
    fn as_ref(&self) -> &str {
        self.nquads()
    }
}

impl<Id: PartialEq> PartialEq for Canonicalized<Id> {
    fn eq(&self, other: &Self) -> bool {
        self.presentation == other.presentation && *self.payload == *other.payload
    }
}
impl<Id: Eq> Eq for Canonicalized<Id> {}

// Fields precede the grant on failed construction as well as in SharedOwned.
pub(super) struct ResultBuilder<Id, E> {
    nquads: String,
    labels: Vec<(Id, Range<usize>)>,
    label_text: String,
    presentation: Option<CanonPresentation>,
    grant: SourceGrant<E>,
}

impl<Id: ViewTermId, E: Send + Sync + 'static> ResultBuilder<Id, E> {
    pub(super) fn new<D: DatasetView<Id = Id, ReadError = E>>(
        view: &D,
        presentation: CanonPresentation,
    ) -> Result<Self, CanonError<E>> {
        Self::with_presentation(view, Some(presentation))
    }

    /// A builder for the document of the nested-refinement labelling, which
    /// has no separate statement presentation.
    pub(super) fn lines<D: DatasetView<Id = Id, ReadError = E>>(
        view: &D,
    ) -> Result<Self, CanonError<E>> {
        Self::with_presentation(view, None)
    }

    fn with_presentation<D: DatasetView<Id = Id, ReadError = E>>(
        view: &D,
        presentation: Option<CanonPresentation>,
    ) -> Result<Self, CanonError<E>> {
        Ok(Self {
            nquads: String::new(),
            labels: Vec::new(),
            label_text: String::new(),
            presentation,
            grant: SourceGrant::new(view)?,
        })
    }

    pub(super) fn reserve_text(&mut self, bytes: usize) -> Result<(), CanonError<E>> {
        self.grant
            .memory(|memory| memory.reserve_string(&mut self.nquads, bytes))
    }

    pub(super) fn append(&mut self, line: &str) -> Result<(), CanonError<E>> {
        self.grant
            .memory(|memory| memory.push_str(&mut self.nquads, line))
    }

    pub(super) fn reserve_labels(&mut self, count: usize) -> Result<(), CanonError<E>> {
        self.grant
            .memory(|memory| memory.reserve(&mut self.labels, count))
    }

    pub(super) fn reserve_label_text(&mut self, bytes: usize) -> Result<(), CanonError<E>> {
        self.grant
            .memory(|memory| memory.reserve_string(&mut self.label_text, bytes))
    }

    pub(super) fn decimal_label(&mut self, id: Id, position: u64) -> Result<(), CanonError<E>> {
        self.grant.memory(|memory| {
            let start = self.label_text.len();
            memory.append_text(&mut self.label_text, |out| {
                // Decimal formatting itself cannot fail; the admitted sink retains failures.
                let _ = write!(out, "{position}");
            })?;
            memory.push(&mut self.labels, (id, start..self.label_text.len()))
        })
    }

    /// Index an already issued label, then adopt its entire backing arena once.
    pub(super) fn issued_label(
        &mut self,
        id: Id,
        label: Range<usize>,
    ) -> Result<(), CanonError<E>> {
        self.grant
            .memory(|memory| memory.push(&mut self.labels, (id, label)))
    }

    pub(super) fn adopt_label_text(&mut self, text: String) -> Result<(), CanonError<E>> {
        self.grant
            .memory(|memory| memory.add_bytes(text.capacity()))?;
        self.label_text = text;
        Ok(())
    }

    /// Copy a label arena kept from an earlier run, at its exact length, for
    /// [`issued_label`](Self::issued_label) ranges into it.
    pub(super) fn copy_label_text(&mut self, text: &str) -> Result<(), CanonError<E>> {
        self.grant.memory(|memory| {
            memory.reserve_string(&mut self.label_text, text.len())?;
            memory.push_str(&mut self.label_text, text)
        })
    }

    pub(super) fn sort_issued_labels(&mut self) {
        self.labels.sort_unstable_by_key(|(id, _)| *id);
    }

    pub(super) fn finish(
        mut self,
        stop: Option<&dyn crate::StopSignal>,
    ) -> Result<Canonicalized<Id>, CanonError<E>> {
        let labels = self
            .grant
            .memory(|memory| memory.boxed_slice(self.labels))?;
        // Both paths reserve the exact label byte count, so freezing transfers
        // the string's original allocation rather than shrinking it.
        debug_assert_eq!(self.label_text.len(), self.label_text.capacity());
        let fields = Fields {
            nquads: self.nquads,
            labels,
            label_text: self.label_text.into_boxed_str(),
        };
        let bytes = SharedOwned::<Fields<Id>>::allocation_layout::<SourceGrant<E>>().size();
        self.grant.memory(|memory| memory.add_bytes(bytes))?;
        super::check_stop(stop).map_err(CanonError::with_read_error)?;
        let retained = self.grant.live();
        SharedOwned::try_from_admitted(fields, self.grant)
            .map(|payload| Canonicalized {
                payload,
                presentation: self.presentation,
                retained,
            })
            .map_err(|_| CanonError::Storage(StorageError::AllocationFailed))
    }
}
