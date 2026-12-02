// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use super::tree::{Family, FamilyTree};
use super::{
    CertifiedShardSet, FamilyRoot, NativeDictionary, QuadOrder, SnapshotError, SnapshotLocation,
};
use crate::v2::fields::Fields;
use crate::v2::snapshot::{ProjectionVariant, SnapshotSelection};

#[derive(Debug, Clone, Copy)]
pub(in crate::v2::snapshot) struct ShardRoots {
    pub(super) order: QuadOrder,
    pub(super) dictionary: SnapshotLocation,
    pub(super) graphs: SnapshotLocation,
    pub(super) inventory: SnapshotLocation,
}

impl ShardRoots {
    pub(in crate::v2::snapshot) fn read(
        fields: &mut Fields<'_>,
        parent: u64,
    ) -> Result<Self, SnapshotError> {
        fields.record(4)?;
        Ok(Self {
            order: QuadOrder::from_code(fields.uint()?)?,
            dictionary: SnapshotLocation::parse(fields, parent)?,
            graphs: SnapshotLocation::parse(fields, parent)?,
            inventory: SnapshotLocation::parse(fields, parent)?,
        })
    }
}

/// Identity of a verified immutable shard set within one caller-selected public history.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShardSetIdentity {
    /// Caller-selected history.
    pub history: [u8; 32],
    /// The catalog's publication commit.
    pub publication: [u8; 32],
    /// Source state named by that publication.
    pub state: [u8; 32],
    /// Public visibility selection.
    pub variant: ProjectionVariant,
    /// Projected global dataset digest.
    pub dataset: [u8; 32],
    /// Role-2 set manifest digest.
    pub manifest: [u8; 32],
}

/// A revision-two native shard manifest carrying global dictionary and inventory roots.
#[derive(Debug)]
pub struct NativeShardSet {
    pub(super) identity: ShardSetIdentity,
    pub(super) counts: [u64; 3],
    pub(super) roots: ShardRoots,
}

impl NativeShardSet {
    pub(super) fn family(
        &self,
        family: Family,
        root: SnapshotLocation,
        count: u64,
    ) -> FamilyTree<'static> {
        FamilyTree {
            manifest: self.identity.manifest,
            root: FamilyRoot::Located(root),
            terms: self.counts[0],
            count,
            family,
        }
    }

    /// Open the set's global dictionary and named graph inventory under its certification.
    /// Its ranks apply to every partition and every result returned by this set.
    ///
    /// # Errors
    /// Returns a selector mismatch if the certificate belongs to another set or history.
    pub fn dictionary(
        &self,
        trust: &CertifiedShardSet,
    ) -> Result<NativeDictionary<'static>, SnapshotError> {
        if trust.identity() != self.identity {
            return Err(SnapshotError::Selector);
        }
        Ok(NativeDictionary {
            terms: self.family(Family::Terms, self.roots.dictionary, self.counts[0]),
            graphs: self.family(Family::Graphs, self.roots.graphs, self.counts[2]),
        })
    }

    /// Open the supplied revision-two selection under the history chosen by the caller.
    ///
    /// # Errors
    /// Returns an unsupported revision, malformed grammar or invalid child location.
    pub fn open(selection: &SnapshotSelection, history: [u8; 32]) -> Result<Self, SnapshotError> {
        if selection.layout_revision() != 2 {
            return Err(SnapshotError::UnsupportedLayout(
                selection.layout_revision(),
            ));
        }
        let binding = selection.binding();
        let mut fields = Fields::new(selection.manifest().body());
        fields.record(7)?;
        if fields.uint()? != 0 || fields.uint()? != 2 {
            return Err(SnapshotError::Structure);
        }
        let dataset = *fields.fixed_bytes()?;
        let counts = [fields.uint()?, fields.uint()?, fields.uint()?];
        let roots = ShardRoots::read(&mut fields, binding.manifest.start)?;
        fields.finish()?;
        Ok(Self {
            identity: ShardSetIdentity {
                history,
                publication: selection.publication(),
                state: binding.state,
                variant: binding.variant,
                dataset,
                manifest: binding.manifest.digest,
            },
            counts,
            roots,
        })
    }

    /// Declared global term, quad and named-graph counts, in that order.
    #[must_use]
    pub const fn counts(&self) -> [u64; 3] {
        self.counts
    }

    /// Selected immutable set, projection and history.
    #[must_use]
    pub const fn identity(&self) -> ShardSetIdentity {
        self.identity
    }
}
