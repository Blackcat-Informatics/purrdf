// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Exact value transpositions for a positive join's original and delta inputs.

use super::TermIdentity;
use purrdf_hash::fixed::FixedState;
use purrdf_lex::allocation::{Admission, Memory, StorageError};
use purrdf_lex::walk::try_sort_unstable_by;
use std::hash::BuildHasher;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct Row<I, const N: usize> {
    pub(super) terms: [I; N],
    pub(super) new: bool,
}

pub(super) fn transpose<I: Copy + Eq>(term: I, first: I, second: I) -> I {
    if term == first {
        second
    } else if term == second {
        first
    } else {
        term
    }
}

fn signature_row<I: TermIdentity, const N: usize>(
    row: Row<I, N>,
    hole: I,
) -> ([Option<I>; N], bool) {
    (
        row.terms.map(|term| (term != hole).then_some(term)),
        row.new,
    )
}

#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
struct Profile {
    rows: usize,
    sum: u64,
    parity: u64,
}

impl Profile {
    fn add(&mut self, hash: u64) {
        self.rows += 1;
        self.sum = self.sum.wrapping_add(hash);
        self.parity ^= hash;
    }

    fn excluding(self, mutual: Self) -> Self {
        Self {
            rows: self.rows - mutual.rows,
            sum: self.sum.wrapping_sub(mutual.sum),
            parity: self.parity ^ mutual.parity,
        }
    }
}

#[derive(Clone, Copy)]
struct Mutual {
    pair: (usize, usize),
    hashes: (u64, u64),
}

struct Support<'a, I, const N: usize> {
    rows: &'a [Row<I, N>],
    candidates: &'a [I],
    incidence: Vec<(usize, usize)>,
    offsets: Vec<usize>,
    profiles: Vec<Profile>,
    mutual: Vec<Mutual>,
}

impl<'a, I: TermIdentity, const N: usize> Support<'a, I, N> {
    fn build<A: Admission + ?Sized, E: From<StorageError>>(
        rows: &'a [Row<I, N>],
        candidates: &'a [I],
        memory: &mut Memory<'_, A>,
        charge: &mut impl FnMut(usize) -> Result<(), E>,
    ) -> Result<Self, E> {
        let mut profiles = Vec::new();
        memory.reserve(&mut profiles, candidates.len())?;
        profiles.resize(candidates.len(), Profile::default());

        let mut incidence = Vec::new();
        let mut mutual = Vec::new();
        let state = FixedState::new();
        // Arity is the stack bound. Repeated positions count as one incidence.
        for (index, row) in rows.iter().enumerate() {
            charge(N * (N + candidates.len().bit_width() as usize))?;
            let mut vertices = [None; N];
            let mut used = 0;
            for (position, &id) in row.terms.iter().enumerate() {
                if row.terms[..position].contains(&id) {
                    continue;
                }
                if let Ok(vertex) = candidates.binary_search(&id) {
                    charge(N)?;
                    let terms = row.terms.map(|term| (term != id).then_some(term));
                    let hash = state.hash_one((row.new, terms));
                    profiles[vertex].add(hash);
                    vertices[used] = Some((vertex, hash));
                    used += 1;
                    memory.push(&mut incidence, (vertex, index))?;
                }
            }

            // Emit each unordered pair once per original tuple. Separate
            // graphs and old/new rows retain their own exact incidences.
            for (at, &(first, first_hash)) in vertices[..used].iter().flatten().enumerate() {
                for &(second, second_hash) in vertices[at + 1..used].iter().flatten() {
                    charge(1)?;
                    let pair = if first < second {
                        Mutual {
                            pair: (first, second),
                            hashes: (first_hash, second_hash),
                        }
                    } else {
                        Mutual {
                            pair: (second, first),
                            hashes: (second_hash, first_hash),
                        }
                    };
                    memory.push(&mut mutual, pair)?;
                }
            }
        }

        let mut offsets = Vec::new();
        memory.reserve(
            &mut offsets,
            candidates
                .len()
                .checked_add(1)
                .ok_or(StorageError::SizeOverflow)?,
        )?;
        offsets.push(0);
        let mut end = 0;
        for profile in &mut profiles {
            charge(1)?;
            let start = end;
            end += profile.rows;
            offsets.push(end);
            profile.rows = start;
        }
        // Dense candidate ordinals already give us exact bucket sizes. Use
        // the counts as write cursors until each incidence is placed, so
        // ordering takes one placement per incidence and no extra buffer.
        for bucket in 0..profiles.len() {
            charge(1)?;
            while profiles[bucket].rows < offsets[bucket + 1] {
                charge(1)?;
                let source = profiles[bucket].rows;
                let vertex = incidence[source].0;
                let target = profiles[vertex].rows;
                incidence.swap(source, target);
                profiles[vertex].rows += 1;
            }
        }
        for (profile, range) in profiles.iter_mut().zip(offsets.windows(2)) {
            charge(1)?;
            profile.rows = range[1] - range[0];
        }
        Ok(Self {
            rows,
            candidates,
            incidence,
            offsets,
            profiles,
            mutual,
        })
    }

    /// Exact inclusion in one direction plus equal cardinalities proves
    /// equality in both directions. The transposition fixes all other rows.
    fn preserves<E>(
        &self,
        left: usize,
        right: usize,
        charge: &mut impl FnMut(usize) -> Result<(), E>,
    ) -> Result<bool, E> {
        if self.profiles[left].rows != self.profiles[right].rows {
            return Ok(false);
        }
        for &(_, index) in &self.incidence[self.offsets[left]..self.offsets[left + 1]] {
            charge(N * (1 + self.rows.len().bit_width() as usize))?;
            let original = self.rows[index];
            let terms = original
                .terms
                .map(|term| transpose(term, self.candidates[left], self.candidates[right]));
            if self.rows.binary_search(&Row { terms, ..original }).is_err() {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn signature_cmp<E>(
        &self,
        left: usize,
        right: usize,
        charge: &mut impl FnMut(usize) -> Result<(), E>,
    ) -> Result<core::cmp::Ordering, E> {
        charge(1)?;
        let left_hole = self.candidates[left];
        let right_hole = self.candidates[right];
        let left_rows = &self.incidence[self.offsets[left]..self.offsets[left + 1]];
        let right_rows = &self.incidence[self.offsets[right]..self.offsets[right + 1]];
        for (&(_, a), &(_, b)) in left_rows.iter().zip(right_rows) {
            charge(N)?;
            let result = signature_row(self.rows[a], left_hole)
                .cmp(&signature_row(self.rows[b], right_hole));
            if !result.is_eq() {
                return Ok(result);
            }
        }
        Ok(left_rows.len().cmp(&right_rows.len()))
    }

    fn classes<A: Admission + ?Sized, E: From<StorageError>>(
        mut self,
        memory: &mut Memory<'_, A>,
        charge: &mut impl FnMut(usize) -> Result<(), E>,
    ) -> Result<Vec<(I, I)>, E> {
        let mut order = Vec::new();
        let mut class = Vec::new();
        let n = self.candidates.len();
        charge(n)?;
        memory.reserve(&mut order, n)?;
        memory.reserve(&mut class, n)?;
        order.extend(0..n);
        class.extend(0..n);
        try_sort_unstable_by(&mut order, |&a, &b| {
            charge(1)?;
            Ok::<_, E>((self.profiles[a], a).cmp(&(self.profiles[b], b)))
        })?;
        for bucket in order.chunk_by_mut(|&a, &b| self.profiles[a] == self.profiles[b]) {
            charge(1)?;
            if bucket.len() < 2 {
                continue;
            }
            // Exact signatures remove every occurrence of the candidate.
            // Equality implies neither signature mentions the other
            // candidate, so its rows are precisely the single-sided rows
            // of a valid transposition. Co-occurring twins are handled below.
            for &vertex in bucket.iter() {
                charge(1)?;
                let hole = self.candidates[vertex];
                let rows = self.rows;
                let slice = &mut self.incidence[self.offsets[vertex]..self.offsets[vertex + 1]];
                try_sort_unstable_by(slice, |&(_, a), &(_, b)| {
                    charge(N)?;
                    Ok::<_, E>(signature_row(rows[a], hole).cmp(&signature_row(rows[b], hole)))
                })?;
            }
            // A truly exchangeable bucket needs only one exact comparison
            // per member. Only mixed buckets pay to order their signatures.
            let first = bucket[0];
            let mut homogeneous = true;
            for &vertex in &bucket[1..] {
                if !self.signature_cmp(first, vertex, charge)?.is_eq() {
                    homogeneous = false;
                    break;
                }
                connect(&mut class, first, vertex, charge)?;
            }
            if homogeneous {
                continue;
            }
            // A bucket has one common degree. Comparison sorting pays
            // at most that degree per comparison, never one probe per
            // previous class representative on a fingerprint collision.
            try_sort_unstable_by(bucket, |&a, &b| self.signature_cmp(a, b, charge))?;
            for pair in bucket.windows(2) {
                let (a, b) = (pair[0], pair[1]);
                if self.signature_cmp(a, b, charge)?.is_eq() {
                    connect(&mut class, a, b, charge)?;
                }
            }
        }
        memory.release_vec(order)?;

        // Co-occurring twins can have different raw profiles. Removing
        // their common rows exposes the necessary outside-profile equality.
        try_sort_unstable_by(&mut self.mutual, |a, b| {
            charge(1)?;
            Ok::<_, E>(a.pair.cmp(&b.pair))
        })?;
        for group in self.mutual.chunk_by(|a, b| a.pair == b.pair) {
            charge(1)?;
            let (left, right) = group[0].pair;
            if root(&mut class, left, charge)? == root(&mut class, right, charge)? {
                continue;
            }
            let (mut a, mut b) = (Profile::default(), Profile::default());
            for item in group {
                charge(1)?;
                a.add(item.hashes.0);
                b.add(item.hashes.1);
            }
            if self.profiles[left].excluding(a) == self.profiles[right].excluding(b)
                && self.preserves(left, right, charge)?
            {
                connect(&mut class, left, right, charge)?;
            }
        }

        let mut members = Vec::new();
        memory.reserve(&mut members, n)?;
        for index in 0..n {
            charge(1)?;
            let representative = root(&mut class, index, charge)?;
            members.push((self.candidates[representative], self.candidates[index]));
        }
        memory.release_vec(class)?;
        memory.release_vec(self.mutual)?;
        memory.release_vec(self.profiles)?;
        memory.release_vec(self.offsets)?;
        memory.release_vec(self.incidence)?;
        try_sort_unstable_by(&mut members, |a, b| {
            charge(1)?;
            Ok::<_, E>(a.cmp(b))
        })?;
        Ok(members)
    }
}

fn root<E>(
    parent: &mut [usize],
    mut vertex: usize,
    charge: &mut impl FnMut(usize) -> Result<(), E>,
) -> Result<usize, E> {
    while vertex != parent[vertex] {
        charge(1)?;
        parent[vertex] = parent[parent[vertex]];
        vertex = parent[vertex];
    }
    Ok(vertex)
}

fn connect<E>(
    parent: &mut [usize],
    left: usize,
    right: usize,
    charge: &mut impl FnMut(usize) -> Result<(), E>,
) -> Result<(), E> {
    let a = root(parent, left, charge)?;
    let b = root(parent, right, charge)?;
    // Composition of two proven transpositions yields the third.
    parent[a.max(b)] = a.min(b);
    Ok(())
}

/// Inputs are ascending exact sets. Members are ordered by original
/// representative and then original member, without rewriting any store ID.
pub(super) fn classify<
    I: TermIdentity,
    A: Admission + ?Sized,
    E: From<StorageError>,
    const N: usize,
>(
    rows: &[Row<I, N>],
    candidates: &[I],
    memory: &mut Memory<'_, A>,
    charge: &mut impl FnMut(usize) -> Result<(), E>,
) -> Result<Vec<(I, I)>, E> {
    memory.try_scope(|memory| {
        Support::build(rows, candidates, memory, charge)?.classes(memory, charge)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use purrdf_lex::allocation::Resident;

    #[test]
    fn forced_profile_collisions_still_match_exact_transpositions() {
        // Exhaust triples of absent, old and new edges over three candidate
        // values. This includes co-occurring twins and delta-role near misses.
        let candidates = [0_u64, 1, 2];
        let mut account = Resident;
        let mut memory = Memory::new(&mut account);
        let mut charge = |_| Ok::<_, StorageError>(());
        for mut code in 0..3_u32.pow(9) {
            let mut rows = Vec::new();
            for subject in candidates {
                for object in candidates {
                    let state = code % 3;
                    code /= 3;
                    if state != 0 {
                        rows.push(Row {
                            terms: [subject, 3, object, 4],
                            new: state == 2,
                        });
                    }
                }
            }
            let mut support = Support::build(&rows, &candidates, &mut memory, &mut charge).unwrap();
            // Emulate a hash that returns zero for every normalized row.
            // Both the whole support and the mutual subtraction must see
            // the same collision to leave exact verification responsible.
            for profile in &mut support.profiles {
                profile.sum = 0;
                profile.parity = 0;
            }
            for item in &mut support.mutual {
                item.hashes = (0, 0);
            }
            let actual = support.classes(&mut memory, &mut charge).unwrap();
            let mut expected = candidates.map(|member| {
                let representative = candidates
                    .into_iter()
                    .find(|&candidate| {
                        rows.iter().all(|row| {
                            let swapped = Row {
                                terms: row.terms.map(|term| transpose(term, candidate, member)),
                                ..*row
                            };
                            rows.binary_search(&swapped).is_ok()
                        })
                    })
                    .unwrap();
                (representative, member)
            });
            expected.sort_unstable();
            assert_eq!(actual, expected, "original rows {rows:?}");
            memory.release_vec(actual).unwrap();
            assert_eq!(memory.admitted_bytes(), 0);
        }
    }
}
