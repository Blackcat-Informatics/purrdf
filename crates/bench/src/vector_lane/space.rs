// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! A row-major `f32` space and the exhaustive cosine scan over it.
//!
//! The scan is the batch kernel and the `(distance, row)` total order the shipped exact
//! nearest-neighbour relation runs, called directly because that relation seeds a search from
//! a stored row and a held-out query is not one. Widening `f32` to `f64` is exact inside the
//! kernel, so scoring `f32` rows gives the bits scoring pre-widened rows gives.

use purrdf_core::distance::{Exact, Measure, NonFinite, Resolved, RowsRef};
use purrdf_sparql_eval::knn::{Ranked, best};

use super::error::{LaneError, LaneResult, reserve, with_capacity};

/// Rows, their width, their coordinates and their exact L2 norms.
#[derive(Debug)]
pub struct Space {
    /// Row count.
    pub rows: usize,
    /// Width.
    pub dims: usize,
    /// Row-major coordinates.
    pub data: Vec<f32>,
    /// PURREMB's normative L2 norm of every row.
    pub norms: Vec<f64>,
}

impl Space {
    /// Take ownership of `data` and compute every norm.
    ///
    /// # Errors
    ///
    /// [`LaneError::Shape`] when `data` is not `rows x dims`, and [`LaneError::Verification`]
    /// when a row has a zero norm, which cosine distance does not define.
    pub fn new(
        rows: usize,
        dims: usize,
        data: Vec<f32>,
        exact: Resolved<Exact>,
    ) -> LaneResult<Self> {
        if rows.checked_mul(dims) != Some(data.len()) || dims == 0 {
            return Err(LaneError::shape(
                "a space",
                format!("{} values are not {rows} x {dims}", data.len()),
            ));
        }
        let norms: Vec<f64> = data.chunks_exact(dims).map(|row| exact.norm(row)).collect();
        if let Some(zero) = norms.iter().position(|norm| *norm == 0.0) {
            return Err(LaneError::verification(
                "cosine is defined",
                format!("row {zero} has a zero norm, for which cosine distance is undefined"),
            ));
        }
        Ok(Self {
            rows,
            dims,
            data,
            norms,
        })
    }

    /// One row.
    #[must_use]
    pub fn row(&self, row: usize) -> &[f32] {
        &self.data[row * self.dims..(row + 1) * self.dims]
    }

    /// The `k` nearest rows to `query`, nearest first, by scoring every row.
    ///
    /// `scratch` is reused between calls so a scan allocates nothing per query.
    ///
    /// # Errors
    ///
    /// [`LaneError::Verification`] when a distance leaves the finite range.
    pub fn top_k(
        &self,
        exact: Resolved<Exact>,
        query: &[f32],
        k: usize,
        scratch: &mut Vec<Result2>,
    ) -> LaneResult<Vec<Ranked>> {
        let rows = RowsRef::new(&self.data, self.rows, self.dims, &self.norms)
            .ok_or_else(|| LaneError::shape("a space", "norms do not describe the rows"))?;
        scratch.clear();
        reserve(scratch, self.rows, "one query's exact distances")?;
        scratch.resize(self.rows, Ok(0.0));
        exact.distances(Measure::Cosine, query, exact.norm(query), rows, scratch);
        let mut scored = with_capacity(self.rows, "one query's ranked rows")?;
        for (row, distance) in scratch.iter().enumerate() {
            let distance = distance.as_ref().map_err(|cause| {
                LaneError::verification("finite distances", format!("row {row}: {cause:?}"))
            })?;
            scored.push(Ranked {
                distance: *distance,
                row,
            });
        }
        Ok(best(k, scored))
    }

    /// The exact distance from `query` to one stored row.
    ///
    /// # Errors
    ///
    /// [`LaneError::Verification`] when the distance leaves the finite range.
    pub fn distance(&self, exact: Resolved<Exact>, query: &[f32], row: usize) -> LaneResult<f64> {
        exact
            .distance(
                Measure::Cosine,
                query,
                exact.norm(query),
                self.row(row),
                self.norms[row],
            )
            .map_err(|cause| {
                LaneError::verification("finite distances", format!("row {row}: {cause:?}"))
            })
    }
}

/// The per-row outcome the batch kernel writes.
pub type Result2 = Result<f64, NonFinite>;

/// A plain sequential double-precision cosine distance, sharing no code with the kernels above.
///
/// It is the independent arithmetic the lane re-checks its exact scan against.
#[must_use]
pub fn naive_cosine(a: &[f32], b: &[f32]) -> f64 {
    let (mut dot, mut na, mut nb) = (0.0_f64, 0.0_f64, 0.0_f64);
    for (x, y) in a.iter().zip(b) {
        let (x, y) = (f64::from(*x), f64::from(*y));
        dot = x.mul_add(y, dot);
        na = x.mul_add(x, na);
        nb = y.mul_add(y, nb);
    }
    1.0 - dot / (na.sqrt() * nb.sqrt())
}
