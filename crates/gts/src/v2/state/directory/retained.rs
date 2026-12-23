// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Protected P12 §9.2 tree for one exact message. Preorder puts the left
//! child immediately after its parent. A subtree of n leaves has 2n−1 nodes.

use super::{CHUNK, Digest, Error, Meter, Plain, Resource, Tree, UNIT_CONTEXT, split};
use purrdf_hash::blake3::DeriveKeyContext;
use std::ops::Range;

pub(in crate::v2::state) struct Retained {
    bytes: Plain,
    nodes: Vec<Digest>,
}

impl Drop for Retained {
    fn drop(&mut self) {
        purrdf_hash::wipe_secret(self.nodes.as_flattened_mut());
    }
}

fn count(length: usize) -> Result<usize, Error> {
    length
        .div_ceil(CHUNK)
        .checked_mul(2)
        .and_then(|twice| twice.checked_sub(1))
        .ok_or(Error::Overflow)
}

impl Retained {
    pub(in crate::v2::state) fn storage(length: usize) -> Result<usize, Error> {
        count(length)?
            .checked_mul(size_of::<Digest>())
            .and_then(|tree| length.checked_add(tree))
            .ok_or(Error::Overflow)
    }

    pub(in crate::v2::state) fn build(
        bytes: Plain,
        expected: &Digest,
        meter: &mut Meter,
    ) -> Result<Self, Error> {
        let n = count(bytes.0.len())?;
        meter.debit(Resource::Work, (n * size_of::<Digest>()) as u64)?;
        let mut nodes = Vec::new();
        nodes.try_reserve_exact(n)?;
        nodes.resize(n, [0; 32]);
        let mut retained = Self { bytes, nodes };
        let input = &retained.bytes.0;
        let mut tree = tree(meter)?;
        visit(
            &mut retained.nodes,
            input,
            0..input.len(),
            None,
            &mut tree,
            &mut |_, _| {},
        )?;
        if retained.root() != *expected {
            return Err(Error::Invalid);
        }
        Ok(retained)
    }

    pub(in crate::v2::state) fn bytes(&self) -> &[u8] {
        &self.bytes.0
    }

    pub(in crate::v2::state) fn root(&self) -> Digest {
        // Construction requires at least one leaf.
        self.nodes[0]
    }

    pub(in crate::v2::state) fn update(
        &mut self,
        next: &[u8],
        meter: &mut Meter,
        changed: &mut impl FnMut(Range<usize>, Digest),
    ) -> Result<Digest, Error> {
        if self.bytes.0.len() != next.len() {
            return Err(Error::Mismatch);
        }
        meter.debit(Resource::Work, next.len() as u64)?;
        let mut tree = tree(meter)?;
        let mut hashed = 0;
        visit(
            &mut self.nodes,
            next,
            0..next.len(),
            Some(&mut self.bytes.0),
            &mut tree,
            &mut |range, digest| {
                if range.len() <= CHUNK {
                    hashed += range.len();
                }
                changed(range, digest);
            },
        )?;
        // Charge the full message even when all its leaves were retained.
        if hashed == 0 {
            meter.reused(|logical| logical.hash(next.len() as u64))?;
        } else {
            meter.debit(Resource::Hashed, (next.len() - hashed) as u64)?;
        }
        Ok(self.root())
    }
}

fn tree(meter: &mut Meter) -> Result<Tree<'_>, Error> {
    meter.hash(UNIT_CONTEXT.len() as u64)?;
    Ok(Tree {
        context: DeriveKeyContext::new(UNIT_CONTEXT),
        meter,
    })
}

// Split only on BLAKE3 chunk boundaries. The byte range bounds recursion
// by the number of bits in usize, including a short rightmost chunk.
fn visit(
    nodes: &mut [Digest],
    input: &[u8],
    range: Range<usize>,
    mut previous: Option<&mut [u8]>,
    tree: &mut Tree<'_>,
    changed: &mut impl FnMut(Range<usize>, Digest),
) -> Result<bool, Error> {
    let (node, descendants) = nodes.split_first_mut().ok_or(Error::Invalid)?;
    let root = range.len() == input.len();
    *node = if range.len() <= CHUNK {
        let next = &input[range.clone()];
        if let Some(storage) = previous {
            let part = &mut storage[range.clone()];
            if part == next {
                return Ok(false);
            }
            tree.meter.debit(Resource::Work, next.len() as u64)?;
            part.copy_from_slice(next);
            tree.meter.copied(next.len() as u64);
        }
        if root {
            tree.meter.hash(next.len() as u64)?;
            tree.context.derive(next)
        } else {
            tree.leaf(next, range.start)?
        }
    } else {
        let (left, right) = split(range.clone());
        let (a, b) = descendants.split_at_mut(count(left.len())?);
        let left_changed = visit(a, input, left, previous.as_deref_mut(), tree, changed)?;
        let right_changed = visit(b, input, right, previous, tree, changed)?;
        if !left_changed && !right_changed {
            return Ok(false);
        }
        tree.merge(&a[0], &b[0], root)?
    };
    changed(range, *node);
    Ok(true)
}
