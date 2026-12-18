// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The three search paths, one query runner, and the scores every path is graded by.

use std::time::Instant;

use purrdf_core::distance::{Arithmetic, Exact};
use purrdf_hnsw::HnswIndex;
use purrdf_sparql_eval::knn::Ranked;

use super::error::{LaneError, LaneResult};
use super::space::{Result2, Space};

/// One way of answering a query, with the scratch it reuses between queries.
pub trait Searcher: Sync {
    /// Per-thread reusable state.
    type Scratch: Send;
    /// A fresh scratch.
    fn scratch(&self) -> Self::Scratch;
    /// The nearest rows to `query`, nearest first, and the distance evaluations spent.
    ///
    /// # Errors
    ///
    /// A [`LaneError`] when the engine refuses.
    fn search(&self, scratch: &mut Self::Scratch, query: &[f32]) -> LaneResult<(Vec<Ranked>, u64)>;
}

/// Exhaustive scan of every row.
pub struct ExactScan<'a> {
    /// The rows.
    pub space: &'a Space,
    /// How many neighbours to return.
    pub k: usize,
}

impl Searcher for ExactScan<'_> {
    type Scratch = Vec<Result2>;
    fn scratch(&self) -> Self::Scratch {
        Vec::new()
    }
    fn search(&self, scratch: &mut Self::Scratch, query: &[f32]) -> LaneResult<(Vec<Ranked>, u64)> {
        let exact =
            Exact::resolve().map_err(|e| LaneError::engine("resolving exact arithmetic", e))?;
        Ok((
            self.space.top_k(exact, query, self.k, scratch)?,
            self.space.rows as u64,
        ))
    }
}

/// Exact scan of a leading prefix for `candidates` rows, then exact rerank in the full space.
pub struct PrefixRerank<'a> {
    /// The prefix rows.
    pub prefix: &'a Space,
    /// The full rows.
    pub full: &'a Space,
    /// Candidate depth taken from the prefix scan.
    pub candidates: usize,
    /// How many neighbours to return.
    pub k: usize,
}

impl Searcher for PrefixRerank<'_> {
    type Scratch = Vec<Result2>;
    fn scratch(&self) -> Self::Scratch {
        Vec::new()
    }
    fn search(&self, scratch: &mut Self::Scratch, query: &[f32]) -> LaneResult<(Vec<Ranked>, u64)> {
        let exact =
            Exact::resolve().map_err(|e| LaneError::engine("resolving exact arithmetic", e))?;
        let coarse =
            self.prefix
                .top_k(exact, &query[..self.prefix.dims], self.candidates, scratch)?;
        let mut reranked = Vec::with_capacity(coarse.len());
        for candidate in &coarse {
            reranked.push(Ranked {
                distance: self.full.distance(exact, query, candidate.row)?,
                row: candidate.row,
            });
        }
        reranked.sort_unstable();
        reranked.truncate(self.k);
        Ok((reranked, (self.prefix.rows + coarse.len()) as u64))
    }
}

/// The HNSW index.
pub struct Hnsw<'a> {
    /// The built index.
    pub index: &'a HnswIndex,
    /// How many neighbours to return.
    pub k: usize,
}

impl Searcher for Hnsw<'_> {
    type Scratch = Vec<f64>;
    fn scratch(&self) -> Self::Scratch {
        Vec::new()
    }
    fn search(&self, scratch: &mut Self::Scratch, query: &[f32]) -> LaneResult<(Vec<Ranked>, u64)> {
        scratch.clear();
        scratch.extend(query.iter().map(|value| f64::from(*value)));
        self.index
            .search_vector_work(scratch, self.k)
            .map_err(|e| LaneError::engine("searching the HNSW index", e))
    }
}

/// Everything one path produced over the query set.
pub struct Run {
    /// Per-query answers in artifact-row space.
    pub results: Vec<Vec<Ranked>>,
    /// Total distance evaluations.
    pub evaluations: u64,
    /// Latency samples, nanoseconds, one query at a time on one thread.
    pub latencies_ns: Vec<u64>,
    /// Wall seconds of the results pass.
    pub wall_seconds: f64,
}

/// Run `searcher` over `queries` (`rows x dims`).
///
/// With `parallel`, results come from the worker pool and latency from a sequential pass over
/// every `stride`-th query; otherwise one sequential pass times every query and `stride` must
/// be one.
///
/// # Errors
///
/// The first [`LaneError`] a search returned.
pub fn run<S: Searcher>(
    searcher: &S,
    queries: &[f32],
    dims: usize,
    parallel: bool,
    stride: usize,
) -> LaneResult<Run> {
    let rows: Vec<&[f32]> = queries.chunks_exact(dims).collect();
    let started = Instant::now();
    let mut latencies_ns = Vec::new();
    let answers: Vec<LaneResult<(Vec<Ranked>, u64)>> = if parallel {
        purrdf_par::map_init(
            &rows,
            || searcher.scratch(),
            |scratch, query| searcher.search(scratch, query),
        )
    } else {
        let mut scratch = searcher.scratch();
        rows.iter()
            .map(|query| {
                let begun = Instant::now();
                let answer = searcher.search(&mut scratch, query);
                latencies_ns.push(u64::try_from(begun.elapsed().as_nanos()).unwrap_or(u64::MAX));
                answer
            })
            .collect()
    };
    let wall_seconds = started.elapsed().as_secs_f64();
    let mut results = Vec::with_capacity(rows.len());
    let mut evaluations = 0_u64;
    for answer in answers {
        let (found, work) = answer?;
        evaluations += work;
        results.push(found);
    }
    if parallel {
        let mut scratch = searcher.scratch();
        for query in rows.iter().step_by(stride.max(1)) {
            let begun = Instant::now();
            searcher.search(&mut scratch, query)?;
            latencies_ns.push(u64::try_from(begun.elapsed().as_nanos()).unwrap_or(u64::MAX));
        }
    }
    Ok(Run {
        results,
        evaluations,
        latencies_ns,
        wall_seconds,
    })
}

/// The nearest-rank percentile of `samples` (sorted in place), `p` in percent.
#[must_use]
pub fn percentile(samples: &mut [u64], p: f64) -> u64 {
    samples.sort_unstable();
    if samples.is_empty() {
        return 0;
    }
    let rank = ((p / 100.0) * samples.len() as f64).ceil() as usize;
    samples[rank.saturating_sub(1).min(samples.len() - 1)]
}

/// Recall of `found` against `truth` (both `train` row indexes, nearest first) at `k`:
/// the number of the first `k` found rows that are among the first `k` truth rows.
#[must_use]
pub fn id_hits(found: &[u32], truth: &[u32], k: usize) -> usize {
    let wanted = &truth[..k.min(truth.len())];
    found
        .iter()
        .take(k)
        .filter(|id| wanted.contains(id))
        .count()
}

/// The tie-tolerant count: found rows among the first `k` whose own distance does not exceed
/// the truth's `k`-th distance by more than `tolerance`.
#[must_use]
pub fn distance_hits(
    found: &[(u32, f64)],
    truth_distances: &[f64],
    k: usize,
    tolerance: f64,
) -> usize {
    let Some(limit) = truth_distances.get(k.min(truth_distances.len()).wrapping_sub(1)) else {
        return 0;
    };
    found
        .iter()
        .take(k)
        .filter(|(_, d)| *d <= limit + tolerance)
        .count()
}

/// Peak resident set of this process since the last [`reset_peak_rss`], in KiB.
///
/// # Errors
///
/// [`LaneError::Io`] when `/proc/self/status` is unreadable, and [`LaneError::Shape`] when it
/// has no `VmHWM` line.
pub fn peak_rss_kib() -> LaneResult<u64> {
    let status = std::fs::read_to_string("/proc/self/status")
        .map_err(|e| LaneError::io("reading /proc/self/status", e))?;
    status
        .lines()
        .find_map(|line| line.strip_prefix("VmHWM:"))
        .and_then(|rest| rest.trim().strip_suffix("kB"))
        .and_then(|digits| digits.trim().parse().ok())
        .ok_or_else(|| LaneError::shape("/proc/self/status", "has no VmHWM line"))
}

/// Make the next [`peak_rss_kib`] the high-water mark of the phase that follows.
///
/// # Errors
///
/// [`LaneError::Io`] when the kernel refuses the reset.
pub fn reset_peak_rss() -> LaneResult<()> {
    std::fs::write("/proc/self/clear_refs", "5").map_err(|e| {
        LaneError::io(
            "resetting the peak resident set through /proc/self/clear_refs",
            e,
        )
    })
}
