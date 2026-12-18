// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The report records, written as one JSON document and rendered as Markdown tables.

use std::fmt::Write as _;

/// Latency percentiles in microseconds over one thread, one query at a time.
#[derive(Debug, Clone, PartialEq)]
pub struct Latency {
    /// Number of timed queries.
    pub samples: u64,
    /// Median.
    pub p50_us: f64,
    /// 90th percentile.
    pub p90_us: f64,
    /// 99th percentile.
    pub p99_us: f64,
    /// Slowest.
    pub max_us: f64,
}
purrdf_model::json_record!(Latency as "latency" {
    "samples" => samples: required, "p50_us" => p50_us: required, "p90_us" => p90_us: required,
    "p99_us" => p99_us: required, "max_us" => max_us: required,
});

/// Recall at 1, 10 and 100.
#[derive(Debug, Clone, PartialEq)]
pub struct Recall {
    /// Fraction at depth 1.
    pub k1: f64,
    /// Fraction at depth 10.
    pub k10: f64,
    /// Fraction at depth 100.
    pub k100: f64,
}
purrdf_model::json_record!(Recall as "recall" {
    "k1" => k1: required, "k10" => k10: required, "k100" => k100: required,
});

/// One search path's measurements.
#[derive(Debug, Clone, PartialEq)]
pub struct PathReport {
    /// Path name.
    pub name: String,
    /// The search parameters, spelled out.
    pub parameters: String,
    /// Candidates the path considers before its final ranking, when it has such a stage.
    pub candidate_depth: u64,
    /// Queries answered.
    pub queries: u64,
    /// Row-identity recall against the ground truth.
    pub recall: Recall,
    /// Recall counting a row found when its distance does not exceed the truth's k-th
    /// distance by more than the tolerance.
    pub tie_tolerant_recall: Recall,
    /// Row-identity recall against the exact scan, when the ground truth is another list.
    pub recall_vs_exact_scan: Option<Recall>,
    /// Mean rows returned per query.
    pub mean_returned: f64,
    /// Mean distance evaluations per query.
    pub mean_distance_evaluations: f64,
    /// Mean evaluations as a fraction of the corpus rows.
    pub evaluation_fraction: f64,
    /// Single-thread latency.
    pub latency: Latency,
    /// Canonical index image bytes, zero for a path with no index.
    pub index_bytes: u64,
    /// Seconds spent building the index.
    pub build_seconds: f64,
    /// Peak resident set during this row's search pass, with any index resident, KiB.
    pub peak_rss_kib: u64,
    /// Peak resident set while building and serializing the index, KiB; zero for a path with
    /// no index.
    pub build_peak_rss_kib: u64,
    /// Wall seconds of the all-queries results pass.
    pub results_wall_seconds: f64,
    /// Returned entries whose identifier was mapped back and whose distance was recomputed
    /// from the producer's own row, bit for bit.
    pub identifier_checks: u64,
}
purrdf_model::json_record!(PathReport as "path report" {
    "name" => name: required, "parameters" => parameters: required,
    "candidate_depth" => candidate_depth: required, "queries" => queries: required,
    "recall" => recall: required, "tie_tolerant_recall" => tie_tolerant_recall: required,
    "recall_vs_exact_scan" => recall_vs_exact_scan: required,
    "mean_returned" => mean_returned: required,
    "mean_distance_evaluations" => mean_distance_evaluations: required,
    "evaluation_fraction" => evaluation_fraction: required, "latency" => latency: required,
    "index_bytes" => index_bytes: required, "build_seconds" => build_seconds: required,
    "peak_rss_kib" => peak_rss_kib: required,
    "build_peak_rss_kib" => build_peak_rss_kib: required,
    "results_wall_seconds" => results_wall_seconds: required,
    "identifier_checks" => identifier_checks: required,
});

/// Disagreements between the exact scan and the producer, by class.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ClassCounts {
    /// A disputed row at the cutoff of the list that left it out, whose exact distance equals,
    /// bit for bit, the exact distance of a row the other list holds in its place.
    pub exact_tie: u64,
    /// A disputed row within the tolerance of the cutoff of the list that left it out, whose
    /// exact distance is within the tolerance of the exact distance of a row the other list
    /// holds in its place.
    pub near_tie: u64,
    /// A producer-only row at or beyond the exact cutoff whose stored distance cannot be
    /// reproduced within the tolerance, or an exact-scan-only row beyond the producer's cutoff
    /// by more than the tolerance.
    pub arithmetic_mode: u64,
    /// An exact-scan-only row inside the producer's cutoff by more than the tolerance, or a
    /// producer-only row the exact scan places at or beyond its own cutoff with a reproducible
    /// stored distance and no tie.
    pub producer_side: u64,
    /// A producer-only row the exact scan omitted although it scores strictly inside the exact
    /// cutoff, whatever the other list holds or the producer stored. Never an exact-scan-only
    /// row.
    pub real_miss: u64,
}
purrdf_model::json_record!(ClassCounts as "class counts" {
    "exact_tie" => exact_tie: required, "near_tie" => near_tie: required,
    "arithmetic_mode" => arithmetic_mode: required, "producer_side" => producer_side: required,
    "real_miss" => real_miss: required,
});

/// The exact scan graded against the producer's ground truth.
#[derive(Debug, Clone, PartialEq)]
pub struct Qualification {
    /// Queries compared.
    pub queries: u64,
    /// Queries whose 100 ids agree in order.
    pub identical_lists: u64,
    /// Queries whose 100 ids agree as a set.
    pub identical_sets: u64,
    /// Queries with at least one disputed row.
    pub queries_with_disputed_rows: u64,
    /// Disputed rows, counting both directions.
    pub disputed_rows: u64,
    /// The classification of every disputed row.
    pub classes: ClassCounts,
    /// The tolerance used, from the single-precision rounding bound.
    pub tolerance: f64,
    /// The largest gap between the producer's stored distance and the exact scan's distance
    /// for the same row, over rows both lists name.
    pub max_distance_gap: f64,
    /// Queries re-scored by the independent double-precision loop.
    pub crosschecked_queries: u64,
    /// The arithmetic law of the exact scan.
    pub arithmetic: String,
    /// The dispatch path the kernel ran.
    pub dispatch_path: String,
}
purrdf_model::json_record!(Qualification as "qualification" {
    "queries" => queries: required, "identical_lists" => identical_lists: required,
    "identical_sets" => identical_sets: required,
    "queries_with_disputed_rows" => queries_with_disputed_rows: required,
    "disputed_rows" => disputed_rows: required, "classes" => classes: required,
    "tolerance" => tolerance: required, "max_distance_gap" => max_distance_gap: required,
    "crosschecked_queries" => crosschecked_queries: required,
    "arithmetic" => arithmetic: required, "dispatch_path" => dispatch_path: required,
});

/// Queries whose k-th and (k+1)-th exact distances cannot be told apart.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoundaryTies {
    /// The cut depth.
    pub k: u64,
    /// Queries whose two boundary distances are equal bit for bit.
    pub equal: u64,
    /// Queries whose two boundary distances differ by no more than the tolerance.
    pub within_tolerance: u64,
}
purrdf_model::json_record!(BoundaryTies as "boundary ties" {
    "k" => k: required, "equal" => equal: required, "within_tolerance" => within_tolerance: required,
});

/// One corpus and every path measured on it.
#[derive(Debug, Clone, PartialEq)]
pub struct CorpusReport {
    /// Corpus label.
    pub label: String,
    /// Indexed rows.
    pub rows: u64,
    /// Width.
    pub dims: u64,
    /// Queries.
    pub queries: u64,
    /// What the ground truth is.
    pub ground_truth: String,
    /// The exact scan against the producer, when there is a producer.
    pub qualification: Option<Qualification>,
    /// Boundary ties at k of 1, 10 and 100.
    pub boundary_ties: Vec<BoundaryTies>,
    /// Every path.
    pub paths: Vec<PathReport>,
}
purrdf_model::json_record!(CorpusReport as "corpus report" {
    "label" => label: required, "rows" => rows: required, "dims" => dims: required,
    "queries" => queries: required, "ground_truth" => ground_truth: required,
    "qualification" => qualification: required, "boundary_ties" => boundary_ties: required,
    "paths" => paths: required,
});

/// The whole lane report.
#[derive(Debug, Clone, PartialEq)]
pub struct Report {
    /// UTC time the lane started, as given by the caller.
    pub date: String,
    /// The disclosed host.
    pub host: String,
    /// Build profile and compiler.
    pub build: String,
    /// The corpus pins the run enforced.
    pub corpus: String,
    /// The pinned whole-file digest.
    pub file_sha256: String,
    /// The `h5dump` that extracted the arrays.
    pub h5dump: String,
    /// What the report does not measure.
    pub relevance: String,
    /// One report per corpus.
    pub corpora: Vec<CorpusReport>,
}
purrdf_model::json_record!(Report as "vector lane report" {
    "date" => date: required, "host" => host: required, "build" => build: required,
    "corpus" => corpus: required, "file_sha256" => file_sha256: required,
    "h5dump" => h5dump: required, "relevance" => relevance: required,
    "corpora" => corpora: required,
});

/// Render the report as Markdown tables.
#[must_use]
pub fn markdown(report: &Report) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "Host: {}\n\nBuild: {}\n\nDate: {}\n",
        report.host, report.build, report.date
    );
    for corpus in &report.corpora {
        let _ = writeln!(
            out,
            "### {} ({} rows x {}, {} queries; ground truth: {})\n",
            corpus.label, corpus.rows, corpus.dims, corpus.queries, corpus.ground_truth
        );
        let _ = writeln!(
            out,
            "| Path | Parameters | Candidates | R@1 | R@10 | R@100 | Tie-tolerant R@1/10/100 | Evaluations per query | p50 / p90 / p99 / max (ms) | Index MiB | Build s | Build peak MiB | Search peak MiB |"
        );
        let _ = writeln!(
            out,
            "| --- | --- | ---: | ---: | ---: | ---: | --- | ---: | --- | ---: | ---: | ---: | ---: |"
        );
        for p in &corpus.paths {
            let _ = writeln!(
                out,
                "| {} | {} | {} | {:.4} | {:.4} | {:.4} | {:.4} / {:.4} / {:.4} | {:.0} ({:.2}%) | {:.2} / {:.2} / {:.2} / {:.2} | {:.1} | {:.1} | {:.0} | {:.0} |",
                p.name,
                p.parameters,
                p.candidate_depth,
                p.recall.k1,
                p.recall.k10,
                p.recall.k100,
                p.tie_tolerant_recall.k1,
                p.tie_tolerant_recall.k10,
                p.tie_tolerant_recall.k100,
                p.mean_distance_evaluations,
                p.evaluation_fraction * 100.0,
                p.latency.p50_us / 1000.0,
                p.latency.p90_us / 1000.0,
                p.latency.p99_us / 1000.0,
                p.latency.max_us / 1000.0,
                p.index_bytes as f64 / 1_048_576.0,
                p.build_seconds,
                p.build_peak_rss_kib as f64 / 1024.0,
                p.peak_rss_kib as f64 / 1024.0,
            );
        }
        let _ = writeln!(out);
        for tie in &corpus.boundary_ties {
            let _ = writeln!(
                out,
                "- boundary at k={}: {} queries equal, {} within tolerance",
                tie.k, tie.equal, tie.within_tolerance
            );
        }
        if let Some(q) = &corpus.qualification {
            let _ = writeln!(
                out,
                "\nExact scan vs producer: {} queries, {} identical lists, {} identical sets, {} with disputed rows ({} rows): exact ties {}, near-ties {}, arithmetic-mode {}, producer-side {}, real misses {}; tolerance {:.3e}, largest distance gap {:.3e}; {} queries cross-checked; arithmetic {}, path {}.",
                q.queries,
                q.identical_lists,
                q.identical_sets,
                q.queries_with_disputed_rows,
                q.disputed_rows,
                q.classes.exact_tie,
                q.classes.near_tie,
                q.classes.arithmetic_mode,
                q.classes.producer_side,
                q.classes.real_miss,
                q.tolerance,
                q.max_distance_gap,
                q.crosschecked_queries,
                q.arithmetic,
                q.dispatch_path
            );
        }
        let _ = writeln!(out);
    }
    out
}
