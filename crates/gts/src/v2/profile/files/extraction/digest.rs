// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! A common tree encoding for the independent plan and host traversals.

use super::{Entry, Metadata, Object};
use purrdf_hash::blake3;
use std::collections::TryReserveError;

/// Identifier and BLAKE3 derive-key context for the PF-files tree encoding.
pub const ALGORITHM: &str = "PurRDF PF-files BLAKE3 tree 1";

/// Incremental canonical tree digest. Feed the root (depth zero, empty name)
/// then all children in depth-first, bytewise component order. Names are UTF-8.
/// Each record starts with depth and name length as little-endian u64s, the
/// name bytes and a one-byte tag. Directories (0) and first regular names (1)
/// include mode (u32), seconds (i64) and nanoseconds (u32), little endian.
/// A first regular name adds the BLAKE3 digest of all bytes. Later names of
/// the same inode (2) reference its zero-based first regular ordinal as u64.
/// Symbolic links (3) carry a u64 length and the exact target bytes.
pub struct TreeDigest(blake3::Hasher);

impl std::fmt::Debug for TreeDigest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TreeDigest").finish_non_exhaustive()
    }
}

impl Default for TreeDigest {
    fn default() -> Self {
        Self(blake3::Hasher::new_derive_key(ALGORITHM))
    }
}

impl TreeDigest {
    fn bytes(&mut self, bytes: &[u8]) {
        purrdf_hash::frame::frame_le_with(bytes, &mut |part| {
            self.0.update(part);
        });
    }

    fn header(&mut self, depth: usize, name: &str, tag: u8) {
        self.0.update(&(depth as u64).to_le_bytes());
        self.bytes(name.as_bytes());
        self.0.update(&[tag]);
    }

    fn metadata(&mut self, meta: Metadata, default_mode: u32) {
        let (seconds, nanos) = meta.modified.unwrap_or_default();
        self.0
            .update(&meta.mode.unwrap_or(default_mode).to_le_bytes());
        self.0.update(&seconds.to_le_bytes());
        self.0.update(&nanos.to_le_bytes());
    }

    /// Append a directory, defaulting to private mode 0700 and the Unix epoch.
    pub fn directory(&mut self, depth: usize, name: &str, meta: Metadata) {
        self.header(depth, name, 0);
        self.metadata(meta, 0o700);
    }

    /// Append the first name for a file, defaulting to 0600 and the Unix epoch.
    pub fn regular(&mut self, depth: usize, name: &str, meta: Metadata, content: &[u8; 32]) {
        self.header(depth, name, 1);
        self.metadata(meta, 0o600);
        self.0.update(content);
    }

    /// Append another name of an already recorded regular file.
    pub fn hard_link(&mut self, depth: usize, name: &str, ordinal: u64) {
        self.header(depth, name, 2);
        self.0.update(&ordinal.to_le_bytes());
    }

    /// Append a symbolic link without interpreting its target or applying metadata.
    pub fn symbolic_link(&mut self, depth: usize, name: &str, target: &[u8]) {
        self.header(depth, name, 3);
        self.bytes(target);
    }

    /// Finish the complete tree.
    #[must_use]
    pub fn finish(self) -> [u8; 32] {
        *self.0.finalize().as_bytes()
    }
}

pub(super) fn planned(entries: &[Entry<'_>]) -> Result<[u8; 32], TryReserveError> {
    let mut tree = TreeDigest::default();
    let mut ordinals = Vec::new();
    ordinals.try_reserve_exact(entries.len())?;
    ordinals.resize(entries.len(), None);
    let mut next = 0;
    if entries.first().is_none_or(|entry| !entry.path.is_empty()) {
        tree.directory(0, "", Metadata::default());
    }
    // Both mappings preserve component order, including prefix relationships.
    for (index, entry) in entries.iter().enumerate() {
        let name = entry.path.last().map_or("", String::as_str);
        let depth = entry.path.len();
        match entry.object {
            Object::Directory => tree.directory(depth, name, entry.metadata),
            Object::SymbolicLink(target) => tree.symbolic_link(depth, name, target.as_bytes()),
            Object::Regular(_) | Object::HardLink(_) => {
                let source = if let Object::HardLink(i) = entry.object {
                    i
                } else {
                    index
                };
                if let Some(ordinal) = ordinals[source] {
                    tree.hard_link(depth, name, ordinal);
                } else {
                    let Object::Regular(bytes) = entries[source].object else {
                        unreachable!("preflight resolves every hard link to its regular source")
                    };
                    tree.regular(depth, name, entry.metadata, blake3::hash(bytes).as_bytes());
                    ordinals[source] = Some(next);
                    next += 1;
                }
            }
        }
    }
    Ok(tree.finish())
}
