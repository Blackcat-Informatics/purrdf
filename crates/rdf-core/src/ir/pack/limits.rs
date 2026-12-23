// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use purrdf_lex::allocation::{CapacityError, CapacitySpace, StorageError};

/// Independent admission ceilings for one pack. These count logical content,
/// not allocator capacity. Canonical search retains its own work control.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PackLimits {
    /// Exact pack bytes including the header, directory and padding.
    pub bytes: usize,
    /// Source handles during construction or dictionary entries on read.
    pub terms: usize,
    /// Decoded UTF-8 bytes of scalar terms, including language tags.
    pub text: usize,
    /// Combined base, reifier and annotation rows.
    pub rows: usize,
    /// Distinct named graphs, including declarations and side-only names.
    pub graphs: usize,
    /// Maximum nested triple depth. Scalars have depth zero.
    pub depth: usize,
    /// Sum of expanded term occurrences in all row coordinates and graph names.
    /// Each triple contributes itself plus each of its three subtrees.
    pub expanded: usize,
}

impl PackLimits {
    pub(super) const UNBOUNDED: Self = Self {
        bytes: usize::MAX,
        terms: usize::MAX,
        text: usize::MAX,
        rows: usize::MAX,
        graphs: usize::MAX,
        depth: usize::MAX,
        expanded: usize::MAX,
    };

    pub(super) fn check(self, space: CapacitySpace, amount: u128) -> Result<(), StorageError> {
        let limit = match space {
            CapacitySpace::PackBytes => self.bytes,
            CapacitySpace::PackTerms => self.terms,
            CapacitySpace::PackText => self.text,
            CapacitySpace::PackRows => self.rows,
            CapacitySpace::PackGraphs => self.graphs,
            CapacitySpace::PackDepth => self.depth,
            CapacitySpace::PackExpansion => self.expanded,
            _ => unreachable!("only pack dimensions reach this check"),
        };
        CapacityError::check(space, amount, limit as u128)?;
        Ok(())
    }
}

impl Default for PackLimits {
    fn default() -> Self {
        Self {
            bytes: 64 << 20,
            terms: 1_000_000,
            text: 64 << 20,
            rows: 1_000_000,
            graphs: 65_536,
            depth: 128,
            expanded: 8_000_000,
        }
    }
}

/// Admission shared by the base and side sections. A standalone column
/// reader has no enclosing dictionary or exact section extent.
pub(super) struct Rows<'a> {
    pub(super) limits: PackLimits,
    pub(super) dict: Option<&'a super::dict::PackDict>,
    count: u128,
}

impl<'a> Rows<'a> {
    pub(super) const fn new(limits: PackLimits, dict: &'a super::dict::PackDict) -> Self {
        Self {
            limits,
            dict: Some(dict),
            count: 0,
        }
    }

    pub(super) const fn standalone() -> Self {
        Self {
            limits: PackLimits::UNBOUNDED,
            dict: None,
            count: 0,
        }
    }

    pub(super) fn last_term(&self) -> u64 {
        self.dict.map_or(u64::MAX, super::dict::PackDict::n_terms)
    }

    pub(super) fn charge(&mut self, count: u64) -> Result<(), super::bits::PackBitsError> {
        self.count += u128::from(count);
        self.limits
            .check(CapacitySpace::PackRows, self.count)
            .map_err(super::bits::PackBitsError::Storage)
    }
}
