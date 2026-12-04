// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Workspace and ownership for one RDFC related-blank inventory.

use std::collections::BTreeMap;

use purrdf_lex::allocation::{Admission, Memory, OrderedTable, StorageError};

use super::HashHex;

/// The position paths of one slot's nested triple terms, written back to back
/// into one buffer and reused for every slot of a frame. A held entry is a blank
/// or triple term with the byte range of its path in `text`. The walk also
/// collects related occurrences under their hashes.
pub(super) struct RelationScratch<'m, 'grant, Id, S: Admission + ?Sized> {
    pub(super) text: String,
    pub(super) held: Vec<(Id, usize, usize)>,
    memory: &'m mut Memory<'grant, S>,
    admit_paths: bool,
    inventory: RelationInventory<Id>,
}

impl<'m, 'grant, Id, S: Admission + ?Sized> RelationScratch<'m, 'grant, Id, S> {
    pub(super) fn new(
        memory: &'m mut Memory<'grant, S>,
        admit_paths: bool,
        admit_inventory: bool,
    ) -> Self {
        Self {
            text: String::new(),
            held: Vec::new(),
            memory,
            admit_paths,
            inventory: if admit_inventory {
                RelationInventory::Admitted(OrderedTable::default())
            } else {
                RelationInventory::Native(BTreeMap::new())
            },
        }
    }

    /// Start a slot: the whole buffer is its root position path.
    pub(super) fn begin(&mut self, position: &str) -> Result<(), StorageError> {
        self.text.clear();
        self.held.clear();
        if self.admit_paths {
            self.memory.push_str(&mut self.text, position)
        } else {
            self.reserve_text(position.len())?;
            self.text.push_str(position);
            Ok(())
        }
    }

    /// Admit the combined copy and suffix before extending the same buffer.
    pub(super) fn child(
        &mut self,
        start: usize,
        end: usize,
        suffix: &str,
    ) -> Result<(usize, usize), StorageError> {
        let at = self.text.len();
        let additional = (end - start)
            .checked_add(suffix.len())
            .ok_or(StorageError::SizeOverflow)?;
        self.reserve_text(additional)?;
        self.text.extend_from_within(start..end);
        self.text.push_str(suffix);
        Ok((at, self.text.len()))
    }

    fn reserve_text(&mut self, additional: usize) -> Result<(), StorageError> {
        use purrdf_lex::allocation::growth_capacity;

        if self.admit_paths {
            let required = self
                .text
                .len()
                .checked_add(additional)
                .ok_or(StorageError::SizeOverflow)?;
            let capacity = growth_capacity::<u8>(self.text.capacity(), required)?;
            self.memory.reserve_string(&mut self.text, capacity)
        } else {
            // Without provider admission, let the native buffer grow in place.
            self.text
                .try_reserve(additional)
                .map_err(|_| StorageError::AllocationFailed)
        }
    }

    pub(super) fn hold(&mut self, entry: (Id, usize, usize)) -> Result<(), StorageError> {
        if self.admit_paths {
            self.memory.push(&mut self.held, entry)
        } else {
            purrdf_lex::walk::try_push(&mut self.held, entry)
                .map_err(|_| StorageError::AllocationFailed)
        }
    }

    pub(super) fn finish(self) -> Result<RelatedGroups<Id>, StorageError> {
        if self.admit_paths {
            let text = self.memory.release_string(self.text);
            let held = self.memory.release_vec(self.held);
            text.and(held)?;
        }
        Ok(match self.inventory {
            RelationInventory::Native(groups) => RelatedGroups::Native(groups.into_iter()),
            RelationInventory::Admitted(groups) => RelatedGroups::Admitted(groups),
        })
    }
}

enum RelationInventory<Id> {
    Native(BTreeMap<HashHex, Vec<Id>>),
    Admitted(OrderedTable<HashHex, Vec<Id>>),
}

impl<Id, S: Admission + ?Sized> RelationScratch<'_, '_, Id, S> {
    pub(super) fn record(&mut self, hash: HashHex, related: Id) -> Result<(), StorageError> {
        match &mut self.inventory {
            RelationInventory::Native(groups) => {
                purrdf_lex::walk::try_push(groups.entry(hash).or_default(), related)
                    .map_err(|_| StorageError::AllocationFailed)
            }
            RelationInventory::Admitted(groups) => {
                if let Some(bucket) = groups.get_mut(&hash) {
                    return self.memory.push(bucket, related);
                }
                let mut bucket = Vec::new();
                self.memory.push(&mut bucket, related)?;
                groups.insert(hash, bucket, self.memory)?;
                Ok(())
            }
        }
    }
}

pub(super) enum RelatedGroups<Id> {
    Native(std::collections::btree_map::IntoIter<HashHex, Vec<Id>>),
    Admitted(OrderedTable<HashHex, Vec<Id>>),
}

impl<Id> RelatedGroups<Id> {
    pub(super) fn next(&mut self) -> Option<(HashHex, Vec<Id>)> {
        match self {
            Self::Native(groups) => groups.next(),
            Self::Admitted(groups) => groups.pop_first(),
        }
    }

    pub(super) fn release(
        self,
        memory: &mut Memory<'_, impl Admission + ?Sized>,
    ) -> Result<(), StorageError> {
        if let Self::Admitted(mut groups) = self {
            // A memo hit can leave the whole inventory unused.
            for bucket in groups.values_mut() {
                memory.release_vec(std::mem::take(bucket))?;
            }
            groups.release(memory)?;
        }
        Ok(())
    }
}
