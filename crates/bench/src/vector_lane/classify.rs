// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Classifying where the exact scan and the producer's ground truth disagree.
//!
//! The decision is a pure function of the two lists and the exact scan's own distance for each
//! disputed row, so it is deterministic and reproducible from the report.
//!
//! Both lists hold the same number of rows, so every row only one list holds has at least one
//! counterpart only the other list holds: the rows the two lists exchanged. A tie is judged
//! between a disputed row and those counterparts, never against a list's own boundary row,
//! because a row only the exact scan lists may itself be that boundary row.
//!
//! The producer stored single-precision distances computed in single precision. A cosine distance is
//! `1 - dot / (|a||b|)`, a quantity of magnitude at most 2. Its single-precision value carries the
//! rounding of a `dims`-term dot product, two `dims`-term norms, one quotient and one subtraction:
//! at most `dims + 2` roundings in each of four terms, each bounded by the unit roundoff `2^-24` of
//! a unit-magnitude quantity. The tolerance is therefore `4 * (dims + 2) * 2^-24`, and two distances
//! closer than that are not distinguishable by the producer's arithmetic.

use std::collections::BTreeSet;

use super::error::{LaneError, LaneResult};

/// How one disputed row is explained.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Class {
    /// It lies at the cutoff of the list that left it out, and its exact distance equals the
    /// exact distance of a row the other list holds in its place, bit for bit. For a row only
    /// the producer lists, the cutoff is the exact scan's last distance, matched bit for bit;
    /// for a row only the exact scan lists, it is the producer's last stored distance, matched
    /// within the tolerance.
    ExactTie,
    /// It lies within the tolerance of the cutoff of the list that left it out, and its exact
    /// distance is within the tolerance of the exact distance of a row the other list holds in
    /// its place.
    NearTie,
    /// A row only the producer lists, at or beyond the exact scan's cutoff, whose stored
    /// distance cannot be reproduced within the tolerance; or a row only the exact scan lists
    /// that lies beyond the producer's cutoff: the two arithmetics disagree about where the
    /// cutoff falls.
    ArithmeticMode,
    /// A row only the exact scan lists that lies strictly inside the producer's boundary, so the
    /// producer omitted a row inside its own cutoff, or a row only the producer lists that the
    /// exact scan places at or beyond its own boundary.
    ProducerSide,
    /// The exact scan omitted a row it scores strictly inside its own boundary. This outranks
    /// every other class: neither a tie at the same distance nor a disagreeing stored distance
    /// explains an exhaustive scan leaving out a row inside its own cutoff.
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
/// # Errors
///
/// A [`LaneError`] when `ours_distance` fails, when a list is empty or a distance list is shorter
/// than its id list, or when the two lists differ in length.
pub fn classify(
    lists: &Lists<'_>,
    tolerance: f64,
    mut ours_distance: impl FnMut(u32) -> LaneResult<f64>,
) -> LaneResult<Vec<(u32, Class)>> {
    let shape = |detail: &str| LaneError::shape("a disputed query's two lists", detail);
    if lists.producer_ids.len() != lists.ours_ids.len() {
        return Err(shape(
            "the producer's and the exact scan's lists differ in length",
        ));
    }
    if lists.producer_distances.len() < lists.producer_ids.len()
        || lists.ours_distances.len() < lists.ours_ids.len()
    {
        return Err(shape("a distance list is shorter than its id list"));
    }
    let (Some(&boundary_ours), Some(&boundary_producer)) =
        (lists.ours_distances.last(), lists.producer_distances.last())
    else {
        return Err(shape("a list is empty"));
    };
    let producer: BTreeSet<u32> = lists.producer_ids.iter().copied().collect();
    let ours: BTreeSet<u32> = lists.ours_ids.iter().copied().collect();
    let mut producer_only = Vec::new();
    for &id in producer.difference(&ours) {
        producer_only.push((id, ours_distance(id)?));
    }
    let mut ours_only = Vec::new();
    for &id in ours.difference(&producer) {
        ours_only.push((id, ours_distance(id)?));
    }
    let mut found = Vec::with_capacity(producer_only.len() + ours_only.len());
    for (rows, counterparts, from_producer) in [
        (&producer_only, &ours_only, true),
        (&ours_only, &producer_only, false),
    ] {
        // A swap is a tie only at the cutoff of the list that left the row out. The exact scan
        // is exhaustive in its own arithmetic, so a row it scores strictly inside its own cutoff
        // and did not return is a miss, whatever the producer stored or holds instead. The
        // producer's cutoff is in the producer's arithmetic, so an exact-scan-only row is at it
        // when within the tolerance.
        for &(id, distance) in rows {
            let tie_with = |exactly: bool| {
                counterparts.iter().any(|(_, other)| {
                    if exactly {
                        other.to_bits() == distance.to_bits()
                    } else {
                        (other - distance).abs() <= tolerance
                    }
                })
            };
            let class = if from_producer {
                let stored = lists
                    .producer_ids
                    .iter()
                    .position(|candidate| *candidate == id)
                    .map(|at| lists.producer_distances[at]);
                if distance < boundary_ours {
                    Class::RealMiss
                } else if distance.to_bits() == boundary_ours.to_bits() && tie_with(true) {
                    Class::ExactTie
                } else if distance - boundary_ours <= tolerance && tie_with(false) {
                    Class::NearTie
                } else if stored.is_some_and(|stored| (stored - distance).abs() > tolerance) {
                    Class::ArithmeticMode
                } else {
                    Class::ProducerSide
                }
            } else if (distance - boundary_producer).abs() <= tolerance && tie_with(true) {
                Class::ExactTie
            } else if (distance - boundary_producer).abs() <= tolerance && tie_with(false) {
                Class::NearTie
            } else if distance < boundary_producer {
                Class::ProducerSide
            } else {
                Class::ArithmeticMode
            };
            found.push((id, class));
        }
    }
    Ok(found)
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

    /// A swap between rows of bit-equal exact distance is a tie, a swap within the tolerance is a
    /// near-tie, and a row clearly inside our boundary that we omitted is a real miss. The exact
    /// scan's own boundary row is never a tie with itself: with its counterpart far away, the swap
    /// is not explained by a tie.
    #[test]
    fn ties_near_ties_and_real_misses_are_told_apart() {
        let tol = tolerance(25);
        let ours = [1, 2];
        let od = [0.1, 0.2];
        let producer = [1, 9];
        let pd = [0.1, 0.2];
        let l = lists(&producer, &pd, &ours, &od);
        let class_of = |found: &[(u32, Class)], id| found.iter().find(|c| c.0 == id).map(|c| c.1);
        let tie = classify(&l, tol, |_| Ok(0.2)).expect("well-formed lists");
        assert_eq!(class_of(&tie, 9), Some(Class::ExactTie));
        assert_eq!(class_of(&tie, 2), Some(Class::ExactTie));
        let near = classify(&l, tol, |id| {
            Ok(if id == 9 { 0.2 + tol / 2.0 } else { 0.2 })
        })
        .expect("well-formed lists");
        assert!(near.iter().all(|(_, class)| *class == Class::NearTie));
        let apart =
            classify(&l, tol, |id| Ok(if id == 9 { 0.5 } else { 0.2 })).expect("well-formed lists");
        assert!(
            apart
                .iter()
                .all(|(_, class)| !matches!(class, Class::ExactTie | Class::NearTie))
        );
        let producer_nearer = [0.1, 0.15];
        let miss_lists = lists(&producer, &producer_nearer, &ours, &od);
        let miss = classify(&miss_lists, tol, |id| Ok(if id == 9 { 0.15 } else { 0.2 }))
            .expect("well-formed lists");
        assert_eq!(class_of(&miss, 9), Some(Class::RealMiss));
    }

    /// A row the exact scan returned is never a real miss, whatever the producer's cutoff: an
    /// exact-scan-only row beyond the producer's stored cutoff is an arithmetic disagreement, as
    /// is a producer-only row beyond the exact cutoff whose stored distance we cannot reproduce.
    #[test]
    fn a_row_the_exact_scan_returned_is_never_a_real_miss() {
        let tol = tolerance(25);
        let ours = [1, 2];
        let od = [0.1, 0.4];
        let producer = [1, 9];
        let pd = [0.1, 0.2];
        let l = lists(&producer, &pd, &ours, &od);
        let found =
            classify(&l, tol, |id| Ok(if id == 9 { 0.5 } else { 0.4 })).expect("well-formed lists");
        let class_of = |id| found.iter().find(|c| c.0 == id).map(|c| c.1);
        assert_eq!(class_of(2), Some(Class::ArithmeticMode));
        assert_eq!(class_of(9), Some(Class::ArithmeticMode));
        assert!(found.iter().all(|(_, class)| *class != Class::RealMiss));
    }

    /// An omission strictly inside the exact scan's cutoff is a real miss even when a row the
    /// exact scan holds instead has the same distance, and even when the producer's stored
    /// distance disagrees with ours: neither a tie nor an arithmetic disagreement hides it.
    #[test]
    fn an_omission_inside_the_exact_cutoff_is_a_real_miss_whatever_else_holds() {
        let tol = tolerance(25);
        let ours = [1, 2, 3];
        let od = [0.1, 0.2, 0.3];
        let producer = [1, 9, 3];
        let class_of = |found: &[(u32, Class)], id| found.iter().find(|c| c.0 == id).map(|c| c.1);
        for stored in [0.2, 0.25] {
            let pd = [0.1, stored, 0.3];
            let l = lists(&producer, &pd, &ours, &od);
            let found = classify(&l, tol, |_| Ok(0.2)).expect("well-formed lists");
            assert_eq!(class_of(&found, 9), Some(Class::RealMiss));
            assert_eq!(class_of(&found, 2), Some(Class::ProducerSide));
        }
    }

    /// A failing distance is the lane's failure, not a row explained away.
    #[test]
    fn a_failing_distance_is_refused() {
        let l = lists(&[1, 9], &[0.1, 0.2], &[1, 2], &[0.1, 0.2]);
        let failed = classify(&l, tolerance(25), |_| {
            Err(LaneError::shape("a row", "no distance"))
        });
        assert!(failed.is_err());
    }

    /// Identical lists have nothing to classify, the valid neighbour of every refusal above.
    #[test]
    fn agreeing_lists_have_no_disputed_rows() {
        let ids = [4, 5, 6];
        let d = [0.1, 0.2, 0.3];
        let l = lists(&ids, &d, &ids, &d);
        assert_eq!(
            classify(&l, tolerance(25), |_| Ok(0.0))
                .expect("well-formed lists")
                .len(),
            0
        );
    }
}
