// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Classifying where the exact scan and the producer's ground truth disagree.
//!
//! The decision is a pure function of the two lists and the exact scan's own distance for each
//! disputed row, so it is deterministic and reproducible from the report.
//!
//! The producer stored single-precision distances computed in single precision. A cosine distance is
//! `1 - dot / (|a||b|)`, a quantity of magnitude at most 2, so it is reproducible in single
//! precision only up to the rounding of a `dims`-term dot product, two `dims`-term norms, one
//! quotient and one subtraction. Bounding each of the `dims + 2` -term roundings by one unit
//! roundoff `2^-24` of a unit-magnitude quantity, and taking four such terms, the tolerance is
//! `4 * (dims + 2) * 2^-24`. Two distances closer than that are not distinguishable by the
//! producer's arithmetic.

use std::collections::BTreeSet;

/// How one disputed row is explained.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Class {
    /// Its distance equals the exact scan's boundary distance bit for bit.
    ExactTie,
    /// Its distance is within the tolerance of the exact scan's boundary distance, or of the producer's when the two boundaries are themselves within the tolerance.
    NearTie,
    /// The producer's stored distance for it cannot be reproduced within the tolerance, so
    /// the two arithmetics rank it differently.
    ArithmeticMode,
    /// The producer's list omits a row the exact scan places strictly inside its boundary, or
    /// lists one the exact scan places strictly beyond its own boundary.
    ProducerSide,
    /// The exact scan omitted a row it scores strictly inside its own boundary.
    RealMiss,
}

/// The single-precision tolerance for cosine distance at `dims` coordinates.
#[must_use]
pub fn tolerance(dims: usize) -> f64 {
    4.0 * (dims as f64 + 2.0) * 2.0_f64.powi(-24)
}

/// One query's two lists. Identifiers are `train` row indexes.
pub struct Lists<'a> {
    /// The producer's neighbours, nearest first.
    pub producer_ids: &'a [u32],
    /// The producer's stored distances.
    pub producer_distances: &'a [f64],
    /// The exact scan's neighbours, nearest first.
    pub ours_ids: &'a [u32],
    /// The exact scan's distances.
    pub ours_distances: &'a [f64],
}

/// Classify every row in the symmetric difference of the two id sets.
///
/// `ours_distance` is the exact scan's distance to any `train` row.
///
/// # Panics
///
/// Panics if a list is empty or a distance list is shorter than its id list.
pub fn classify(
    lists: &Lists<'_>,
    tolerance: f64,
    mut ours_distance: impl FnMut(u32) -> f64,
) -> Vec<(u32, Class)> {
    let producer: BTreeSet<u32> = lists.producer_ids.iter().copied().collect();
    let ours: BTreeSet<u32> = lists.ours_ids.iter().copied().collect();
    let boundary_ours = *lists.ours_distances.last().expect("a non-empty exact list");
    let boundary_producer = *lists
        .producer_distances
        .last()
        .expect("a non-empty producer list");
    let mut found = Vec::new();
    for (&id, from_producer) in producer
        .difference(&ours)
        .map(|id| (id, true))
        .chain(ours.difference(&producer).map(|id| (id, false)))
    {
        let distance = ours_distance(id);
        let class = if distance.to_bits() == boundary_ours.to_bits() {
            Class::ExactTie
        } else if (distance - boundary_ours).abs() <= tolerance
            || ((distance - boundary_producer).abs() <= tolerance
                && (boundary_ours - boundary_producer).abs() <= tolerance)
        {
            Class::NearTie
        } else if from_producer {
            let stored = lists
                .producer_ids
                .iter()
                .position(|candidate| *candidate == id)
                .map(|at| lists.producer_distances[at]);
            if stored.is_some_and(|stored| (stored - distance).abs() > tolerance) {
                Class::ArithmeticMode
            } else if distance < boundary_ours {
                Class::RealMiss
            } else {
                Class::ProducerSide
            }
        } else if distance < boundary_producer {
            Class::ProducerSide
        } else {
            Class::RealMiss
        };
        found.push((id, class));
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lists<'a>(p: &'a [u32], pd: &'a [f64], o: &'a [u32], od: &'a [f64]) -> Lists<'a> {
        Lists {
            producer_ids: p,
            producer_distances: pd,
            ours_ids: o,
            ours_distances: od,
        }
    }

    /// A row whose distance equals the boundary is a tie, a row an ulp-scale amount away is a
    /// near-tie, and a row clearly inside our boundary that we omitted is a real miss.
    #[test]
    fn ties_near_ties_and_real_misses_are_told_apart() {
        let tol = tolerance(25);
        let ours = [1, 2];
        let od = [0.1, 0.2];
        let producer = [1, 9];
        let pd = [0.1, 0.2];
        let l = lists(&producer, &pd, &ours, &od);
        let producer_nearer = [0.1, 0.15];
        let miss_lists = lists(&producer, &producer_nearer, &ours, &od);
        let tie = classify(&l, tol, |_| 0.2);
        assert_eq!(
            tie.iter().find(|(id, _)| *id == 9).map(|c| c.1),
            Some(Class::ExactTie)
        );
        let near = classify(&l, tol, |_| 0.2 + tol / 2.0);
        assert!(near.iter().all(|(_, class)| *class == Class::NearTie));
        let miss = classify(&miss_lists, tol, |id| if id == 9 { 0.15 } else { 0.2 });
        assert_eq!(
            miss.iter().find(|(id, _)| *id == 9).map(|c| c.1),
            Some(Class::RealMiss)
        );
    }

    /// Identical lists have nothing to classify, the valid neighbour of every refusal above.
    #[test]
    fn agreeing_lists_have_no_disputed_rows() {
        let ids = [4, 5, 6];
        let d = [0.1, 0.2, 0.3];
        let l = lists(&ids, &d, &ids, &d);
        assert_eq!(classify(&l, tolerance(25), |_| 0.0).len(), 0);
    }
}
