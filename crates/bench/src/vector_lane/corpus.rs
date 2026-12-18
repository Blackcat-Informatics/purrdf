// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Measuring every path over one corpus and grading it.

use std::time::Instant;

use purrdf_core::DistanceMetric;
use purrdf_core::distance::{Arithmetic, Exact};
use purrdf_hnsw::{HnswIndex, Params, VectorMatrix};
use purrdf_sparql_eval::knn::Ranked;

use super::classify::{Class, Lists, classify, tolerance};
use super::error::{LaneError, LaneResult, with_capacity};
use super::measure::{
    ExactScan, Hnsw, PrefixRerank, Run, distance_hits, id_hits, peak_rss_kib, percentile,
    reset_peak_rss, run,
};
use super::report::{
    BoundaryTies, ClassCounts, CorpusReport, Latency, PathReport, Qualification, Recall,
};
use super::space::{Space, naive_cosine};

/// The depth every path is asked for and graded to.
pub const DEPTH: usize = 100;
const KS: [usize; 3] = [1, 10, 100];

/// The producer's ground truth: `train` row indexes and distances, `depth` per query.
pub struct Producer {
    /// Row indexes, query-major.
    pub ids: Vec<u32>,
    /// Stored distances, query-major.
    pub distances: Vec<f64>,
}

/// Search parameters, all stated in the report.
pub struct Settings {
    /// HNSW `M`.
    pub m: usize,
    /// HNSW `M0`.
    pub m0: usize,
    /// HNSW `ef_construction`.
    pub ef_construction: usize,
    /// HNSW `ef_search` values; each is a distinct index identity over one graph.
    pub ef_search: Vec<usize>,
    /// Prefix candidate depths.
    pub candidates: Vec<usize>,
    /// Every n-th query is timed for the paths whose results come from the worker pool.
    pub latency_stride: usize,
}

/// One corpus ready to measure.
pub struct Corpus<'a> {
    /// Label.
    pub label: &'a str,
    /// Full-width rows in search (artifact) order.
    pub full: &'a Space,
    /// Leading-prefix rows in the same order.
    pub prefix: &'a Space,
    /// Queries, row-major, full width.
    pub queries: &'a [f32],
    /// Search row to the corpus's own row identifier.
    pub order: &'a [u32],
    /// The same vectors indexed by identifier, for recomputing a returned row's distance.
    pub check: &'a Space,
    /// The producer's ground truth, when the corpus has one.
    pub producer: Option<&'a Producer>,
}

type Answers = Vec<Vec<(u32, f64)>>;

fn answers(run: &Run, order: &[u32]) -> Answers {
    run.results
        .iter()
        .map(|found| {
            found
                .iter()
                .map(|r: &Ranked| (order[r.row], r.distance))
                .collect()
        })
        .collect()
}

fn recalls(
    found: &Answers,
    truth_ids: &[u32],
    truth_distances: &[f64],
    depth: usize,
    tol: f64,
    by_distance: bool,
) -> Recall {
    let mut hits = [0_usize; 3];
    for (query, list) in found.iter().enumerate() {
        let ids: Vec<u32> = list.iter().map(|(id, _)| *id).collect();
        let truth = &truth_ids[query * depth..(query + 1) * depth];
        let dists = &truth_distances[query * depth..(query + 1) * depth];
        for (slot, k) in KS.iter().enumerate() {
            hits[slot] += if by_distance {
                distance_hits(list, dists, *k, tol)
            } else {
                id_hits(&ids, truth, *k)
            };
        }
    }
    let queries = found.len() as f64;
    Recall {
        k1: hits[0] as f64 / queries,
        k10: hits[1] as f64 / (queries * 10.0),
        k100: hits[2] as f64 / (queries * 100.0),
    }
}

/// Recompute every returned row's distance from the producer-order vectors and require the
/// reported bits. Every returned row is checked, including the exact scan's row beyond the
/// grading depth.
fn verify_entries(found: &Answers, queries: &[f32], check: &Space) -> LaneResult<u64> {
    let exact = Exact::resolve().map_err(|e| LaneError::engine("resolving exact arithmetic", e))?;
    let mut count = 0_u64;
    for (query, list) in found.iter().enumerate() {
        let vector = &queries[query * check.dims..(query + 1) * check.dims];
        for (id, reported) in list {
            let recomputed = check.distance(exact, vector, *id as usize)?;
            if recomputed.to_bits() != reported.to_bits() {
                return Err(LaneError::verification(
                    "identifier round trip",
                    format!(
                        "query {query}: identifier {id} was scored {reported} but its own row scores {recomputed}"
                    ),
                ));
            }
            count += 1;
        }
    }
    Ok(count)
}

struct Measured<'a> {
    name: String,
    parameters: String,
    candidate_depth: u64,
    rows: usize,
    index_bytes: u64,
    build_seconds: f64,
    peak_rss_kib: u64,
    build_peak_rss_kib: u64,
    run: &'a Run,
}

fn path_report(
    corpus: &Corpus<'_>,
    measured: &Measured<'_>,
    truth: (&[u32], &[f64], f64),
    exact_ids: Option<&[u32]>,
    failures: &mut Vec<String>,
) -> PathReport {
    let found = answers(measured.run, corpus.order);
    let identifier_checks = match verify_entries(&found, corpus.queries, corpus.check) {
        Ok(count) => count,
        Err(error) => {
            failures.push(format!("{}: {error}", measured.name));
            0
        }
    };
    let queries = found.len() as f64;
    let mut samples = measured.run.latencies_ns.clone();
    let us = |ns: u64| ns as f64 / 1000.0;
    let latency = Latency {
        samples: samples.len() as u64,
        p50_us: us(percentile(&mut samples, 50.0)),
        p90_us: us(percentile(&mut samples, 90.0)),
        p99_us: us(percentile(&mut samples, 99.0)),
        max_us: us(samples.last().copied().unwrap_or(0)),
    };
    let mean_evaluations = measured.run.evaluations as f64 / queries;
    PathReport {
        name: measured.name.clone(),
        parameters: measured.parameters.clone(),
        candidate_depth: measured.candidate_depth,
        queries: found.len() as u64,
        recall: recalls(&found, truth.0, truth.1, DEPTH, truth.2, false),
        tie_tolerant_recall: recalls(&found, truth.0, truth.1, DEPTH, truth.2, true),
        recall_vs_exact_scan: exact_ids
            .map(|ids| recalls(&found, ids, truth.1, DEPTH, truth.2, false)),
        mean_returned: found.iter().map(|l| l.len().min(DEPTH)).sum::<usize>() as f64 / queries,
        mean_distance_evaluations: mean_evaluations,
        evaluation_fraction: mean_evaluations / measured.rows as f64,
        latency,
        index_bytes: measured.index_bytes,
        build_seconds: measured.build_seconds,
        peak_rss_kib: measured.peak_rss_kib,
        build_peak_rss_kib: measured.build_peak_rss_kib,
        results_wall_seconds: measured.run.wall_seconds,
        identifier_checks,
    }
}

/// Re-score `queries` with the independent loop and require agreement up to boundary ties.
fn crosscheck(corpus: &Corpus<'_>, selected: &[usize], ours: &[Vec<Ranked>]) -> LaneResult<()> {
    let verdicts: Vec<LaneResult<()>> = purrdf_par::map(selected, |&query| {
        let vector = &corpus.queries[query * corpus.full.dims..(query + 1) * corpus.full.dims];
        // A full sort, not the selector the exact scan ranks with, so a fault in that selector
        // cannot reorder both lists alike.
        let mut independent: Vec<Ranked> =
            with_capacity(corpus.full.rows, "one cross-checked query's rows")?;
        independent.extend((0..corpus.full.rows).map(|row| Ranked {
            distance: naive_cosine(vector, corpus.full.row(row)),
            row,
        }));
        independent
            .sort_unstable_by(|a, b| a.distance.total_cmp(&b.distance).then(a.row.cmp(&b.row)));
        independent.truncate(DEPTH);
        let mine: Vec<usize> = ours[query].iter().take(DEPTH).map(|r| r.row).collect();
        if mine.len() != independent.len() {
            return Err(LaneError::verification(
                "exact scan agrees with an independent loop",
                format!(
                    "query {query}: the exact scan lists {} rows and the independent loop {}",
                    mine.len(),
                    independent.len()
                ),
            ));
        }
        for (position, (row, theirs)) in mine.iter().zip(&independent).enumerate() {
            let distance = naive_cosine(vector, corpus.full.row(*row));
            if (distance - theirs.distance).abs() > 1e-12 {
                return Err(LaneError::verification(
                    "exact scan agrees with an independent loop",
                    format!(
                        "query {query} position {position}: row {row} at {distance} versus {} at that position",
                        theirs.distance
                    ),
                ));
            }
        }
        Ok(())
    });
    verdicts.into_iter().collect()
}

#[allow(
    clippy::too_many_lines,
    reason = "one linear measurement sequence over one corpus"
)]
/// Measure the exact scan, HNSW and prefix/rerank paths over `corpus`.
///
/// # Errors
///
/// A [`LaneError`] when an engine refuses or the measurement cannot proceed. Deterministic
/// acceptance failures are returned in the second element so the report can still be written.
pub fn run_corpus(
    corpus: &Corpus<'_>,
    settings: &Settings,
) -> LaneResult<(CorpusReport, Vec<String>)> {
    let mut failures = Vec::new();
    let exact_handle =
        Exact::resolve().map_err(|e| LaneError::engine("resolving exact arithmetic", e))?;
    let dims = corpus.full.dims;
    let queries = corpus.queries.len() / dims;
    let tol = tolerance(dims);

    // Exact scan, one deeper than the grading depth so the boundary neighbour is visible.
    reset_peak_rss()?;
    let exact_run = run(
        &ExactScan {
            space: corpus.full,
            k: DEPTH + 1,
        },
        corpus.queries,
        dims,
        true,
        settings.latency_stride,
    )?;
    let exact_peak = peak_rss_kib()?;
    let exact_answers = answers(&exact_run, corpus.order);
    let mut boundary_ties = Vec::new();
    for k in KS {
        let (mut equal, mut near) = (0, 0);
        for list in &exact_answers {
            let (a, b) = (list[k - 1].1, list[k].1);
            equal += u64::from(a.to_bits() == b.to_bits());
            near += u64::from((b - a).abs() <= tol);
        }
        boundary_ties.push(BoundaryTies {
            k: k as u64,
            equal,
            within_tolerance: near,
        });
    }
    let exact_ids: Vec<u32> = exact_answers
        .iter()
        .flat_map(|l| l.iter().take(DEPTH).map(|(id, _)| *id))
        .collect();
    let exact_distances: Vec<f64> = exact_answers
        .iter()
        .flat_map(|l| l.iter().take(DEPTH).map(|(_, d)| *d))
        .collect();

    let (truth_ids, truth_distances, truth_tol, ground_truth): (&[u32], &[f64], f64, String) =
        match corpus.producer {
            Some(producer) => (
                &producer.ids,
                &producer.distances,
                tol,
                "the producer's exhaustive top-100 (neighbors, distances)".to_owned(),
            ),
            None => (
                &exact_ids,
                &exact_distances,
                0.0,
                "the exact scan itself (oracle)".to_owned(),
            ),
        };
    let vs_exact = corpus.producer.map(|_| exact_ids.as_slice());

    let qualification = match corpus.producer {
        Some(producer) => {
            let mut counts = ClassCounts::default();
            let (mut identical_lists, mut identical_sets, mut with_disputed, mut disputed) =
                (0_u64, 0_u64, 0_u64, 0_u64);
            let mut max_gap = 0.0_f64;
            let mut selected = Vec::new();
            for (query, list) in exact_answers.iter().enumerate() {
                let theirs = &producer.ids[query * DEPTH..(query + 1) * DEPTH];
                let theirs_d = &producer.distances[query * DEPTH..(query + 1) * DEPTH];
                let mine: Vec<u32> = list.iter().take(DEPTH).map(|(id, _)| *id).collect();
                let mine_d: Vec<f64> = list.iter().take(DEPTH).map(|(_, d)| *d).collect();
                identical_lists += u64::from(mine == theirs);
                let vector = &corpus.queries[query * dims..(query + 1) * dims];
                let found = classify(
                    &Lists {
                        producer_ids: theirs,
                        producer_distances: theirs_d,
                        ours_ids: &mine,
                        ours_distances: &mine_d,
                    },
                    tol,
                    |id| corpus.check.distance(exact_handle, vector, id as usize),
                )?;
                identical_sets += u64::from(found.is_empty());
                for (id, stored) in theirs.iter().zip(theirs_d) {
                    if let Some(at) = mine.iter().position(|m| m == id) {
                        max_gap = max_gap.max((stored - mine_d[at]).abs());
                    }
                }
                if !found.is_empty() {
                    with_disputed += 1;
                }
                // Every query whose list differs from the producer's in any way, plus a periodic
                // sample of agreeing ones, is re-scored independently.
                if mine != theirs || query % 100 == 0 {
                    selected.push(query);
                }
                disputed += found.len() as u64;
                for (_, class) in found {
                    match class {
                        Class::ExactTie => counts.exact_tie += 1,
                        Class::NearTie => counts.near_tie += 1,
                        Class::ArithmeticMode => counts.arithmetic_mode += 1,
                        Class::ProducerSide => counts.producer_side += 1,
                        Class::RealMiss => counts.real_miss += 1,
                    }
                }
            }
            if counts.real_miss > 0 {
                failures.push(format!(
                    "the exact scan omitted {} rows it scores strictly inside its boundary",
                    counts.real_miss
                ));
            }
            if let Err(error) = crosscheck(corpus, &selected, &exact_run.results) {
                failures.push(error.to_string());
            }
            Some(Qualification {
                queries: queries as u64,
                identical_lists,
                identical_sets,
                queries_with_disputed_rows: with_disputed,
                disputed_rows: disputed,
                classes: counts,
                tolerance: tol,
                max_distance_gap: max_gap,
                crosschecked_queries: selected.len() as u64,
                arithmetic: <Exact as Arithmetic>::ID.to_owned(),
                dispatch_path: format!("{:?}", exact_handle.path()),
            })
        }
        None => None,
    };

    let mut paths = Vec::new();
    let rows = corpus.full.rows;
    let measured = Measured {
        name: "exact scan".into(),
        parameters: format!(
            "every row scored, searched to k={} and graded at k={DEPTH}",
            DEPTH + 1
        ),
        candidate_depth: rows as u64,
        rows,
        index_bytes: 0,
        build_seconds: 0.0,
        peak_rss_kib: exact_peak,
        build_peak_rss_kib: 0,
        run: &exact_run,
    };
    paths.push(path_report(
        corpus,
        &measured,
        (truth_ids, truth_distances, truth_tol),
        vs_exact,
        &mut failures,
    ));

    // HNSW: one graph, a distinct declared ef_search per measured index.
    reset_peak_rss()?;
    let begun = Instant::now();
    let params = Params::new(
        settings.m,
        settings.m0,
        settings.ef_construction,
        settings.ef_search[0],
    )
    .map_err(|e| LaneError::engine("declaring HNSW parameters", e))?;
    let mut coordinates = with_capacity(corpus.full.data.len(), "the HNSW coordinate copy")?;
    coordinates.extend_from_slice(&corpus.full.data);
    let matrix = VectorMatrix::from_f32(rows, dims, coordinates)
        .map_err(|e| LaneError::engine("assembling the HNSW matrix", e))?;
    let mut index = HnswIndex::build(matrix, &DistanceMetric::Cosine, params)
        .map_err(|e| LaneError::engine("building the HNSW index", e))?;
    let build_seconds = begun.elapsed().as_secs_f64();
    let index_bytes = index.canonical_image().len() as u64;
    let build_peak = peak_rss_kib()?;
    for ef in &settings.ef_search {
        // Each setting's peak covers its own search with the graph resident, not the build or an
        // earlier setting's grading.
        reset_peak_rss()?;
        index = index
            .rebind_ef_search(*ef)
            .map_err(|e| LaneError::engine("rebinding ef_search", e))?;
        let hnsw_run = run(
            &Hnsw {
                index: &index,
                k: DEPTH,
            },
            corpus.queries,
            dims,
            false,
            1,
        )?;
        let measured = Measured {
            name: "HNSW".into(),
            parameters: format!(
                "M={} M0={} ef_construction={} ef_search={ef}",
                settings.m, settings.m0, settings.ef_construction
            ),
            candidate_depth: *ef as u64,
            rows,
            index_bytes,
            build_seconds,
            peak_rss_kib: peak_rss_kib()?,
            build_peak_rss_kib: build_peak,
            run: &hnsw_run,
        };
        paths.push(path_report(
            corpus,
            &measured,
            (truth_ids, truth_distances, truth_tol),
            vs_exact,
            &mut failures,
        ));
    }
    drop(index);

    for candidates in &settings.candidates {
        reset_peak_rss()?;
        let prefix_run = run(
            &PrefixRerank {
                prefix: corpus.prefix,
                full: corpus.full,
                candidates: *candidates,
                k: DEPTH,
            },
            corpus.queries,
            dims,
            true,
            settings.latency_stride,
        )?;
        let measured = Measured {
            name: "prefix/rerank (experimental control)".into(),
            parameters: format!(
                "prefix {} of {dims} coordinates, exact rerank",
                corpus.prefix.dims
            ),
            candidate_depth: *candidates as u64,
            rows,
            index_bytes: 0,
            build_seconds: 0.0,
            peak_rss_kib: peak_rss_kib()?,
            build_peak_rss_kib: 0,
            run: &prefix_run,
        };
        paths.push(path_report(
            corpus,
            &measured,
            (truth_ids, truth_distances, truth_tol),
            vs_exact,
            &mut failures,
        ));
    }

    Ok((
        CorpusReport {
            label: corpus.label.to_owned(),
            rows: rows as u64,
            dims: dims as u64,
            queries: queries as u64,
            ground_truth,
            qualification,
            boundary_ties,
            paths,
        },
        failures,
    ))
}
