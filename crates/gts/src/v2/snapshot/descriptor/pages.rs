// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! P10 §8.7. The catalog identifies a family. Its parameters and the
//! complete row sequence are part of the independently checked payload.

mod derive;
mod read;
#[cfg(test)]
pub(in crate::v2) mod witnesses;
mod write;
pub use write::PageRequest;
pub(in crate::v2::snapshot) use write::attach;

use super::{DescriptorEntry, DescriptorScope, SnapshotError, SnapshotLocation};
use crate::v2::fields::push;
use crate::v2::snapshot::native::SourceIndex;
use crate::v2::snapshot::{
    SnapshotProjection, SnapshotRangeInput, SnapshotReader, SnapshotSelection,
};
pub use read::PageFilter;

/// One paged descriptor and its parameters in the selected global dictionary.
/// Graph zero selects the default graph. Predicates must be IRI ranks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageFamily {
    /// Label keys and their least lexical representative.
    Labels,
    /// Distinct token and subject pairs.
    Tokens,
    /// Graph, predicate and maximum number of frequent objects (1 through 64).
    Statistics(u64, u64, u64),
    /// Graph and predicate for the subject and object domains.
    Domains(u64, u64),
    /// Graph, predicate and P3 ordered value kind (1 through 4).
    Values(u64, u64, u64),
    /// Graph and predicate for directed, positive-length reachability.
    Paths(u64, u64),
}

impl PageFamily {
    /// Catalog kind and revision.
    #[must_use]
    pub const fn codes(self) -> (u8, u8) {
        match self {
            Self::Labels => (1, 2),
            Self::Tokens => (2, 2),
            Self::Statistics(..) => (3, 2),
            Self::Domains(..) => (5, 1),
            Self::Values(..) => (6, 1),
            Self::Paths(..) => (7, 1),
        }
    }

    fn validate(self, source: &SourceIndex<'_>) -> Result<(), SnapshotError> {
        let (g, p) = match self {
            Self::Labels | Self::Tokens => return Ok(()),
            Self::Statistics(g, p, 1..=64)
            | Self::Values(g, p, 1..=4)
            | Self::Domains(g, p)
            | Self::Paths(g, p) => (g, p),
            _ => return Err(SnapshotError::Structure),
        };
        if (g != 0
            && source
                .graphs
                .binary_search_by_key(&g, |pair| pair.0)
                .is_err())
            || !matches!(
                source.key(p)?,
                crate::v2::snapshot::native::NativeTermKey::Iri(_)
            )
        {
            return Err(SnapshotError::Structure);
        }
        Ok(())
    }
}

// Coverage and exact class mask of a QS-16 primary.
pub(super) const fn policy(kind: u8, revision: u8) -> Option<(u64, u64)> {
    match (kind, revision) {
        (1, 2) => Some((1, 2)),
        (2, 2) => Some((1, 4)),
        (3, 2) => Some((3, 1)),
        (5 | 6, 1) => Some((1, 33)),
        (7, 1) => Some((1, 32)),
        _ => None,
    }
}

impl DescriptorEntry {
    pub(super) const fn paged_mismatch(self) -> bool {
        let d = self.descriptor;
        match policy(d.kind, d.revision) {
            Some((coverage, classes)) => d.coverage != coverage || self.classes != classes,
            None => false,
        }
    }
}

/// The sort key of a complete descriptor record. The order within each
/// family is the wire order, including the numeric tags for heterogeneous rows.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum PageKey {
    /// Normalized label key or token and subject.
    Text(String, u64),
    /// Quad, subject and object counts.
    Totals(u64, u64, u64),
    /// Object rank and frequency.
    Frequency(u64, u64),
    /// Complete sorted predicate list and number of subjects.
    Predicates(Vec<u64>, u64),
    /// Role (1 subject or 2 object) and rank.
    Domain(u64, u64),
    /// P5 value key, subject and object. All-zero keys require residual evaluation.
    Value([u8; 17], u64, u64),
    /// Node and least rank of its strongly connected component.
    Component(u64, u64),
    /// Directed edge between two distinct components.
    Edge(u64, u64),
    /// Component with a positive-length cycle.
    Cycle(u64),
}

/// One row. Only the label family carries a display string outside the key.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct PageRecord {
    /// Complete ordered key.
    pub key: PageKey,
    /// Least label for the key and subject, when applicable.
    pub label: Option<String>,
}

impl From<PageKey> for PageRecord {
    fn from(key: PageKey) -> Self {
        Self { key, label: None }
    }
}

/// Independent comparison of every row and fence for one catalog occurrence.
/// The evidence does not establish source freshness or a positive query answer.
#[derive(Clone, Copy, Debug)]
pub struct CertifiedPages {
    entry: DescriptorEntry,
    family: PageFamily,
    scope: DescriptorScope,
}

impl CertifiedPages {
    /// Exact selected scope of the comparison.
    #[must_use]
    pub const fn scope(self) -> DescriptorScope {
        self.scope
    }
    /// Family and parameters covered by this comparison.
    #[must_use]
    pub const fn family(self) -> PageFamily {
        self.family
    }
    /// Original catalog entry, including requirement and classes.
    #[must_use]
    pub const fn entry(self) -> DescriptorEntry {
        self.entry
    }
}

impl SnapshotSelection {
    /// Compare a paged primary and its full payload against the independent
    /// public projection for this selection. The local certificate binds
    /// P10's public audience (code 1).
    /// A missing descriptor or a semantic disagreement yields no certificate.
    ///
    /// # Errors
    /// Returns a binding error, malformed page or parameter, withheld extent,
    /// capacity refusal, storage failure or a transport error.
    pub fn certify_pages<R: SnapshotRangeInput>(
        &self,
        reader: &mut SnapshotReader<R>,
        source: &SnapshotProjection,
        family: PageFamily,
    ) -> Result<Option<CertifiedPages>, SnapshotError> {
        let binding = self.binding();
        if binding.state != *source.state()
            || binding.variant != source.variant()
            || self.dataset() != *source.dataset_digest()
        {
            return Err(SnapshotError::Selector);
        }
        let (kind, revision) = family.codes();
        let Some(entry) = self.lookup_descriptor(reader, kind, revision)? else {
            return Ok(None);
        };
        if !entry.known_policy() || entry.paged_mismatch() {
            return Err(SnapshotError::Structure);
        }
        let descriptor = entry.descriptor;
        let block = descriptor.read_payload(reader)?;
        if !family.matches_projection(reader, &block, source)? {
            return Ok(None);
        }
        let scope = DescriptorScope {
            state: binding.state,
            variant: binding.variant,
            audience: 1,
            dataset: self.dataset(),
            manifest: binding.manifest.digest,
            kind,
            revision,
            payload: descriptor.payload.digest,
            coverage: descriptor.coverage,
        };
        Ok(Some(CertifiedPages {
            entry,
            family,
            scope,
        }))
    }
}

impl PageFamily {
    pub(in crate::v2) fn matches_projection<R: SnapshotRangeInput>(
        self,
        reader: &mut SnapshotReader<R>,
        block: &super::DescriptorBlock,
        source: &SnapshotProjection,
    ) -> Result<bool, SnapshotError> {
        let ranked = SourceIndex::new(source)?;
        let mut expected = self.derive(&ranked)?.into_iter();
        let mut agrees = true;
        self.walk(reader, block, PageFilter::All, |row| {
            agrees &= expected.next().as_ref() == Some(&row);
            Ok(())
        })?;
        Ok(agrees && expected.next().is_none())
    }
}
