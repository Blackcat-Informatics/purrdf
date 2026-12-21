// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! P12 §9.1. A proof covers the one or two complete BLAKE3 chunks
//! containing the requested identifier in the selected directory.

use super::{Digest, Error, Meter, Resource, protection::Plain};
use crate::v2::{fields::Fields, rdf::UNIT_CONTEXT};
use purrdf_hash::{
    SecretArray,
    blake3::{DeriveKeyContext, left_subtree_len},
};
use purrdf_lex::cbor::head;
use std::ops::Range;

mod retained;
pub(super) use retained::Retained;

const CHUNK: usize = 1024;
pub(super) const MAX_PROOF: usize = 3072;
const LABEL: &str = "gts2 page proof";
const MAX_SIBLINGS: usize = 16;

pub(super) struct Interval {
    coordinate: usize,
    length: usize,
    target: usize,
    chunks: Range<usize>,
    siblings: usize,
}

impl Interval {
    pub(super) fn new(count: usize, coordinate: usize) -> Result<Self, Error> {
        if count > 4096 {
            return Err(Error::Capacity {
                resource: Resource::Pages,
                requested: count as u64,
            });
        }
        if coordinate >= count {
            return Err(Error::Invalid);
        }
        let bitmap = count.div_ceil(8);
        let length = bitmap + 32 * count;
        let target = bitmap + 32 * coordinate;
        let chunks = target / CHUNK * CHUNK..(target + 32).next_multiple_of(CHUNK).min(length);
        let siblings = count_siblings(&chunks, 0..length);
        if siblings > MAX_SIBLINGS || chunks.len() > 2 * CHUNK {
            return Err(Error::Invalid);
        }
        Ok(Self {
            coordinate,
            length,
            target,
            chunks,
            siblings,
        })
    }

    pub(super) fn verify(
        &self,
        encoded: &[u8],
        selection: &[u8],
        identifier: &Digest,
        expected: &Digest,
        meter: &mut Meter,
    ) -> Result<(), Error> {
        meter.debit(Resource::Input, encoded.len() as u64)?;
        if encoded.len() > MAX_PROOF {
            return Err(Error::Invalid);
        }
        meter.debit(Resource::Work, encoded.len() as u64)?;
        let mut fields = Fields::new(encoded);
        fields.record(5)?;
        if fields.text()? != LABEL {
            return Err(Error::Invalid);
        }
        if fields.uint()? != 1 {
            return Err(Error::Unsupported);
        }
        if fields.uint()? != self.coordinate as u64 {
            return Err(Error::Invalid);
        }
        let chunks = fields.bytes()?;
        if chunks.len() != self.chunks.len() || fields.array()? != self.siblings as u64 {
            return Err(Error::Invalid);
        }
        meter.debit(
            Resource::Decoded,
            (chunks.len() + self.siblings * 32) as u64,
        )?;
        let mut siblings = SecretArray::new([[0u8; 32]; MAX_SIBLINGS]);
        for entry in &mut siblings[..self.siblings] {
            *entry = *fields.fixed_bytes()?;
        }
        fields.finish()?;
        if selection.len() != self.target - 32 * self.coordinate {
            return Err(Error::Invalid);
        }
        let at = self.target - self.chunks.start;
        if &chunks[at..at + 32] != identifier
            || (self.chunks.start == 0 && !chunks.starts_with(selection))
        {
            return Err(Error::Invalid);
        }
        let mut supplied = siblings[..self.siblings].iter();
        let actual = self.digest(chunks, meter, &mut |_, _| {
            supplied.next().copied().ok_or(Error::Invalid)
        })?;
        if &actual != expected || supplied.next().is_some() {
            return Err(Error::Invalid);
        }
        Ok(())
    }

    pub(super) fn encode(
        &self,
        directory: &[u8],
        expected: &Digest,
        meter: &mut Meter,
    ) -> Result<Plain, Error> {
        if directory.len() != self.length {
            return Err(Error::Invalid);
        }
        let chunks = &directory[self.chunks.clone()];
        let length = 1
            + head::head_len(LABEL.len() as u64)
            + LABEL.len()
            + 1
            + head::head_len(self.coordinate as u64)
            + head::head_len(chunks.len() as u64)
            + chunks.len()
            + head::head_len(self.siblings as u64)
            + self.siblings * 34;
        if length > MAX_PROOF {
            return Err(Error::Invalid);
        }
        meter.debit(Resource::Work, length as u64)?;
        let mut proof = Plain(Vec::new());
        proof.0.try_reserve_exact(length)?;
        let output = &mut proof.0;
        head::write_head(output, head::ARRAY, 5)?;
        head::write_text(output, LABEL)?;
        head::write_head(output, head::UNSIGNED, 1)?;
        head::write_head(output, head::UNSIGNED, self.coordinate as u64)?;
        head::write_bytes(output, chunks)?;
        head::write_head(output, head::ARRAY, self.siblings as u64)?;
        let actual = self.digest(chunks, meter, &mut |range, tree| {
            // Omitted subtrees use the absolute offset and have no ROOT flag.
            let value = tree.subtree(directory, range)?;
            head::write_bytes(output, &value)?;
            Ok(value)
        })?;
        if &actual != expected || output.len() != length {
            return Err(Error::Invalid);
        }
        Ok(proof)
    }

    fn digest(
        &self,
        chunks: &[u8],
        meter: &mut Meter,
        omitted: &mut impl FnMut(Range<usize>, &mut Tree<'_>) -> Result<Digest, Error>,
    ) -> Result<Digest, Error> {
        meter.hash(UNIT_CONTEXT.len() as u64)?;
        let mut tree = Tree {
            context: DeriveKeyContext::new(UNIT_CONTEXT),
            meter,
        };
        if self.length <= CHUNK {
            tree.meter.hash(self.length as u64)?;
            return Ok(tree.context.derive(chunks));
        }
        self.visit(0..self.length, chunks, &mut tree, omitted)
    }

    // At most nine levels for the largest permitted directory.
    fn visit(
        &self,
        range: Range<usize>,
        chunks: &[u8],
        tree: &mut Tree<'_>,
        omitted: &mut impl FnMut(Range<usize>, &mut Tree<'_>) -> Result<Digest, Error>,
    ) -> Result<Digest, Error> {
        if disjoint(&self.chunks, &range) {
            return omitted(range, tree);
        }
        if range.len() <= CHUNK {
            let offset = range.start - self.chunks.start;
            return tree.leaf(&chunks[offset..offset + range.len()], range.start);
        }
        let root = range.len() == self.length;
        let (left, right) = split(range);
        let left = self.visit(left, chunks, tree, omitted)?;
        let right = self.visit(right, chunks, tree, omitted)?;
        tree.merge(&left, &right, root)
    }
}

fn split(range: Range<usize>) -> (Range<usize>, Range<usize>) {
    let middle = range.start + left_subtree_len(range.len() as u64) as usize;
    (range.start..middle, middle..range.end)
}

const fn disjoint(a: &Range<usize>, b: &Range<usize>) -> bool {
    a.end <= b.start || b.end <= a.start
}

fn count_siblings(wanted: &Range<usize>, range: Range<usize>) -> usize {
    if disjoint(wanted, &range) {
        return 1;
    }
    if range.len() <= CHUNK {
        return 0;
    }
    let (left, right) = split(range);
    count_siblings(wanted, left) + count_siblings(wanted, right)
}

struct Tree<'a> {
    context: DeriveKeyContext,
    meter: &'a mut Meter,
}

impl Tree<'_> {
    fn leaf(&mut self, data: &[u8], offset: usize) -> Result<Digest, Error> {
        self.meter.hash(data.len() as u64)?;
        self.context
            .subtree_chaining_value(data, offset as u64)
            .ok_or(Error::Invalid)
    }

    fn merge(&mut self, left: &Digest, right: &Digest, root: bool) -> Result<Digest, Error> {
        self.meter.hash(64)?;
        Ok(if root {
            *self.context.merge_subtrees_root(left, right).as_bytes()
        } else {
            self.context.merge_subtrees_non_root(left, right)
        })
    }

    fn subtree(&mut self, data: &[u8], range: Range<usize>) -> Result<Digest, Error> {
        if range.len() <= CHUNK {
            return self.leaf(&data[range.clone()], range.start);
        }
        let (left, right) = split(range);
        let left = self.subtree(data, left)?;
        let right = self.subtree(data, right)?;
        self.merge(&left, &right, false)
    }
}
