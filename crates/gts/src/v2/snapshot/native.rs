// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Dictionary, named graph and sorted quad families of a P10 bytewise projection.

mod certify_set;
pub mod compound;
#[cfg(test)]
pub(in crate::v2) use certify_set::translate_key;
mod directory;
mod key;
mod lookup;
mod packing;
mod query;
mod rank_translation;
mod resolve;
mod shard_query;
mod shard_writer;
#[cfg(test)]
pub(in crate::v2) use shard_writer::inverse_blank_map;
mod shards;
mod source;
pub(super) use source::SourceIndex;
mod tree;

use std::io::{self, Write};

use super::{SnapshotError, SnapshotLocation, SnapshotSelection};
use crate::v2::fields::Fields;
pub use certify_set::CertifiedShardSet;
pub use directory::{MissingShard, ShardBound, ShardInterval, ShardInventory, ShardMember};
pub use key::{NativeLiteralForm, NativeTermKey, QuadOrder};
pub use packing::NativePacking;
pub(super) use packing::frame_error;
pub use query::{
    NativeAnswer, NativeAnswerGrade, NativeDictionary, NativeGraphScope, NativePattern,
};
pub use shard_query::ShardAnswer;
pub use shard_writer::ShardInput;
pub(in crate::v2::snapshot) use shards::ShardRoots;
pub use shards::{NativeShardSet, ShardSetIdentity};
pub use tree::{MissingSnapshotBlock, ScanEvidence};

const FAMILY_SLOTS: usize = 11;
const REQUIRED: usize = 6;
const MANIFEST_LIMIT: u64 = 4096;

#[derive(Clone, Copy, Debug)]
enum FamilyRoot<'a> {
    Located(SnapshotLocation),
    Inline(&'a [u8]),
}

/// Buffered frame bytes always grow fallibly, including a single large lexical form.
pub(super) struct BoundedBytes(pub(super) Vec<u8>, pub(super) usize);

impl Write for BoundedBytes {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > self.1.saturating_sub(self.0.len()) {
            return Err(io::Error::from(io::ErrorKind::FileTooLarge));
        }
        self.0.try_reserve(bytes.len()).map_err(io::Error::other)?;
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A verified native layout's family roots. Inline records borrow the checked manifest.
#[derive(Debug)]
pub struct NativeManifest<'a> {
    selection: &'a SnapshotSelection,
    roots: [Option<FamilyRoot<'a>>; FAMILY_SLOTS],
}

impl<'a> NativeManifest<'a> {
    /// Check the public layout revision, family set and all backward addresses.
    ///
    /// # Errors
    /// Reports inconsistent counts, an unsupported shape or an invalid child extent.
    pub fn open(selection: &'a SnapshotSelection) -> Result<Self, SnapshotError> {
        if selection.layout_revision() != 1 {
            return Err(SnapshotError::UnsupportedLayout(
                selection.layout_revision(),
            ));
        }
        let loc = selection.binding().manifest;
        if loc.decoded > MANIFEST_LIMIT {
            return Err(SnapshotError::Structure);
        }
        let mut fields = selection.root_fields();
        let n = fields.array()?;
        if !(REQUIRED as u64..=FAMILY_SLOTS as u64).contains(&n) {
            return Err(SnapshotError::Structure);
        }
        let mut roots = [None; FAMILY_SLOTS];
        let mut previous = None;
        for ordinal in 0..n {
            fields.record(2)?;
            let id = fields.uint()?;
            if previous.is_some_and(|last| id <= last)
                || (ordinal < REQUIRED as u64 && ordinal != id)
            {
                return Err(SnapshotError::Structure);
            }
            previous = Some(id);
            let slot = usize::try_from(id)
                .ok()
                .and_then(|i| roots.get_mut(i))
                .ok_or(SnapshotError::Structure)?;
            *slot = Some(if fields.remaining().first() == Some(&0x82) {
                fields.record(2)?;
                if fields.uint()? != 3 {
                    return Err(SnapshotError::Structure);
                }
                let start = fields.remaining();
                fields.closed_value()?;
                let width = start.len() - fields.remaining().len();
                let bytes = &start[..width];
                let count = Fields::new(bytes).array()?;
                let expected = selection.counts()[match id {
                    0 => 0,
                    1 => 2,
                    _ => 1,
                }];
                if count != expected {
                    return Err(SnapshotError::Structure);
                }
                FamilyRoot::Inline(bytes)
            } else {
                FamilyRoot::Located(SnapshotLocation::parse(&mut fields, loc.start)?)
            });
        }
        fields.finish()?;
        Ok(Self { selection, roots })
    }

    /// The state and extent that authenticated these roots.
    #[must_use]
    pub const fn selection(&self) -> &SnapshotSelection {
        self.selection
    }

    pub(super) fn all_inline(&self) -> bool {
        self.roots
            .iter()
            .flatten()
            .all(|root| matches!(root, FamilyRoot::Inline(_)))
    }

    #[cfg(test)]
    pub(in crate::v2) fn located_root(&self, order: QuadOrder) -> Option<SnapshotLocation> {
        match self.roots[order.family()]? {
            FamilyRoot::Located(location) => Some(location),
            FamilyRoot::Inline(_) => None,
        }
    }

    /// The quad access orders this particular layout carries.
    pub fn orders(&self) -> impl Iterator<Item = QuadOrder> + '_ {
        QuadOrder::ALL
            .into_iter()
            .filter(|order| self.roots[order.family()].is_some())
    }
}
