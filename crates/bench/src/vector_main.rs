// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The `vector-lane` command: acquire the pinned corpus, qualify the exact scan against the
//! producer's ground truth, and measure exact scan, HNSW and prefix/rerank on it and on an
//! uncorrelated control. Report-only; a deterministic acceptance failure exits non-zero.

mod vector_lane;

use std::ffi::OsString;
use std::fs;
use std::io::Write as _;
use std::path::PathBuf;
use std::process::{Command, ExitCode};

use purrdf_core::distance::{Arithmetic, Exact};
use purrdf_lex::json::record::ToJson;

use vector_lane::acquire::acquire;
use vector_lane::artifact;
use vector_lane::corpus::{Corpus, DEPTH, Producer, Settings, run_corpus};
use vector_lane::error::{LaneError, LaneResult};
use vector_lane::pins::Pins;
use vector_lane::report::{Report, markdown};
use vector_lane::space::Space;

const USAGE: &str =
    "Usage: vector-lane --arena DIR --out DIR --date UTC --profile TEXT [--max-queries N]";
/// The coarse prefix width of the experimental control.
const PREFIX_DIMS: u32 = 12;
/// Seeds of the uncorrelated control's two streams.
const SEED_ROWS: u64 = 0x5645_4354_4f52_0001;
const SEED_QUERIES: u64 = 0x5645_4354_4f52_0002;

struct Args {
    arena: PathBuf,
    out: PathBuf,
    date: String,
    profile: String,
    max_queries: Option<usize>,
}

/// Parse the command line. Directory arguments keep their native bytes; only the flags and the
/// textual values must be Unicode.
fn parse_args(args: &[OsString]) -> LaneResult<Args> {
    let usage = || LaneError::shape("the command line", USAGE);
    let text = |flag: &str, value: &OsString| {
        value
            .to_str()
            .map(str::to_owned)
            .ok_or_else(|| LaneError::shape(format!("the value of {flag}"), "is not valid Unicode"))
    };
    let (mut arena, mut out, mut date, mut profile, mut max_queries) =
        (None, None, None, None, None);
    let mut iter = args.iter();
    while let Some(flag) = iter.next() {
        let value = iter.next().ok_or_else(usage)?;
        match flag.to_str().ok_or_else(usage)? {
            "--arena" => arena = Some(PathBuf::from(value)),
            "--out" => out = Some(PathBuf::from(value)),
            "--date" => date = Some(text("--date", value)?),
            "--profile" => profile = Some(text("--profile", value)?),
            "--max-queries" => {
                let count: usize = text("--max-queries", value)?
                    .parse()
                    .map_err(|_| LaneError::shape("--max-queries", "is not a count"))?;
                if count == 0 {
                    return Err(LaneError::shape(
                        "--max-queries",
                        "must be a positive count",
                    ));
                }
                max_queries = Some(count);
            }
            _ => return Err(usage()),
        }
    }
    Ok(Args {
        arena: arena.ok_or_else(usage)?,
        out: out.ok_or_else(usage)?,
        date: date.ok_or_else(usage)?,
        profile: profile.ok_or_else(usage)?,
        max_queries,
    })
}

fn first_line_after(path: &str, key: &str) -> LaneResult<String> {
    let text = fs::read_to_string(path).map_err(|e| LaneError::io(format!("reading {path}"), e))?;
    text.lines()
        .find(|l| l.starts_with(key))
        .and_then(|line| line.split_once(':'))
        .map(|(_, value)| value.trim().to_owned())
        .ok_or_else(|| LaneError::shape(path, format!("has no `{key}` line")))
}

/// The host the report discloses; a lane that cannot name its host refuses to report.
fn host() -> LaneResult<String> {
    let kernel = fs::read_to_string("/proc/sys/kernel/osrelease")
        .map_err(|e| LaneError::io("reading /proc/sys/kernel/osrelease", e))?;
    let threads = std::thread::available_parallelism()
        .map_err(|e| LaneError::io("counting hardware threads", e))?;
    Ok(format!(
        "{}, {threads} hardware threads, {} memory, Linux {}",
        first_line_after("/proc/cpuinfo", "model name")?,
        first_line_after("/proc/meminfo", "MemTotal")?,
        kernel.trim()
    ))
}

/// The compiler the report discloses.
fn compiler() -> LaneResult<String> {
    let output = Command::new("rustc")
        .arg("--version")
        .output()
        .map_err(|e| LaneError::io("running rustc --version", e))?;
    if !output.status.success() {
        return Err(LaneError::shape(
            "rustc --version",
            format!("exited with {}", output.status),
        ));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn control_space(rows: usize, dims: usize, seed: u64) -> Vec<f32> {
    let mut state = seed;
    (0..rows * dims)
        .map(|_| purrdf_hash::mix::signed_unit_step_nonzero(&mut state, 0.25) as f32)
        .collect()
}

fn run(args: &Args) -> LaneResult<(Report, Vec<String>)> {
    let host = host()?;
    let compiler = compiler()?;
    let pins = Pins::committed()?;
    let (mut dataset, provenance) = acquire(&args.arena, &pins)?;
    let dims = dataset.dims;
    let queries = args
        .max_queries
        .map_or(dataset.test_rows, |n| n.min(dataset.test_rows));
    let exact = Exact::resolve().map_err(|e| LaneError::engine("resolving exact arithmetic", e))?;

    let built = artifact::build(
        &dataset,
        &pins.file_sha256,
        &pins.producer_revision,
        PREFIX_DIMS,
    )?;
    let artifact_path = args.arena.join("glove-25-angular.purremb");
    fs::write(&artifact_path, &built.bytes)
        .map_err(|e| LaneError::io(format!("writing {}", artifact_path.display()), e))?;
    let reopened_bytes = fs::read(&artifact_path)
        .map_err(|e| LaneError::io(format!("reading {}", artifact_path.display()), e))?;
    let reread = built.with_bytes(reopened_bytes);
    let reopened = artifact::reopen(&reread, &dataset)?;
    drop(reread);

    let producer = Producer {
        ids: dataset.neighbors[..queries * dataset.depth]
            .iter()
            .map(|id| {
                u32::try_from(*id)
                    .map_err(|_| LaneError::shape("neighbors", "holds a negative index"))
            })
            .collect::<LaneResult<_>>()?,
        distances: dataset.distances[..queries * dataset.depth]
            .iter()
            .map(|d| f64::from(*d))
            .collect(),
    };
    if dataset.depth != DEPTH {
        return Err(LaneError::shape(
            "neighbors",
            format!("depth {} is not {DEPTH}", dataset.depth),
        ));
    }
    let train_rows = dataset.train_rows;
    let check = Space::new(train_rows, dims, std::mem::take(&mut dataset.train), exact)?;
    let settings = Settings {
        m: 16,
        m0: 32,
        ef_construction: 200,
        ef_search: vec![16, 64, 128, 256, 512, 1024],
        candidates: vec![200, 1000, 5000],
        latency_stride: 50,
    };
    let glove = Corpus {
        label: "glove-25-angular",
        full: &reopened.full,
        prefix: &reopened.prefix,
        queries: &dataset.test[..queries * dims],
        order: &reopened.order,
        check: &check,
        producer: Some(&producer),
    };
    let mut failures = Vec::new();
    let (glove_report, glove_failures) = run_corpus(&glove, &settings)?;
    failures.extend(glove_failures);
    drop(reopened);
    drop(check);

    let control_rows = control_space(train_rows, dims, SEED_ROWS);
    let prefix_data: Vec<f32> = control_rows
        .chunks_exact(dims)
        .flat_map(|r| r[..PREFIX_DIMS as usize].iter().copied())
        .collect();
    let control_queries = control_space(queries, dims, SEED_QUERIES);
    let control_full = Space::new(train_rows, dims, control_rows, exact)?;
    let control_prefix = Space::new(train_rows, PREFIX_DIMS as usize, prefix_data, exact)?;
    let identity: Vec<u32> = (0..u32::try_from(train_rows)
        .map_err(|_| LaneError::shape("rows", "exceed u32"))?)
        .collect();
    let control = Corpus {
        label: "uniform control (same shape, seeded SplitMix64)",
        full: &control_full,
        prefix: &control_prefix,
        queries: &control_queries,
        order: &identity,
        check: &control_full,
        producer: None,
    };
    let (control_report, control_failures) = run_corpus(&control, &settings)?;
    failures.extend(control_failures);

    let report = Report {
        date: args.date.clone(),
        host,
        build: format!("{}, {compiler}", args.profile),
        corpus: format!(
            "{} ({}), producer revision {}, whole file {}",
            pins.corpus,
            pins.url,
            pins.producer_revision,
            if provenance.file_was_cached { "read from the arena" } else { "fetched by this run" }
        ),
        file_sha256: provenance.file_sha256,
        h5dump: provenance.h5dump_version,
        relevance: "Judged relevance is not measured: the corpus has no query or document judgments. Recall columns are nearest-neighbour recall against exhaustive ground truth.".into(),
        corpora: vec![glove_report, control_report],
    };
    Ok((report, failures))
}

fn main() -> ExitCode {
    let args: Vec<OsString> = std::env::args_os().skip(1).collect();
    let outcome = parse_args(&args).and_then(|parsed| {
        let (report, failures) = run(&parsed)?;
        fs::create_dir_all(&parsed.out)
            .map_err(|e| LaneError::io("creating the report directory", e))?;
        let json = purrdf_lex::json::write_pretty(&report.to_json());
        fs::write(parsed.out.join("report.json"), json)
            .map_err(|e| LaneError::io("writing report.json", e))?;
        let text = markdown(&report);
        fs::write(parsed.out.join("report.md"), &text)
            .map_err(|e| LaneError::io("writing report.md", e))?;
        let printed = std::io::stdout()
            .lock()
            .write_all(text.as_bytes())
            .map_err(|e| LaneError::io("writing the report to standard output", e));
        if failures.is_empty() {
            printed
        } else {
            // An acceptance failure outranks a closed standard output: the report files hold
            // the measurements, and the failure is what the exit status must carry.
            if let Err(error) = printed {
                eprintln!("vector-lane: {error}");
            }
            Err(LaneError::verification(
                "lane acceptance",
                failures.join("; "),
            ))
        }
    });
    match outcome {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("vector-lane: {error}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use super::parse_args;

    fn argv(max_queries: &str) -> Vec<OsString> {
        [
            "--arena",
            "a",
            "--out",
            "o",
            "--date",
            "d",
            "--profile",
            "release",
            "--max-queries",
            max_queries,
        ]
        .into_iter()
        .map(OsString::from)
        .collect()
    }

    /// A zero query limit would divide by zero in the recall and work means, so the binary
    /// refuses it; the positive neighbour is the same command line and still parses.
    #[test]
    fn a_zero_query_limit_is_refused_and_a_positive_one_parses() {
        assert!(parse_args(&argv("0")).is_err());
        assert_eq!(
            parse_args(&argv("5"))
                .expect("a positive limit")
                .max_queries,
            Some(5)
        );
    }

    /// The make target passes the report directory as raw bytes: a directory name that is not
    /// Unicode still parses, while a textual value that is not Unicode is refused, not a panic.
    #[cfg(unix)]
    #[test]
    fn a_non_unicode_directory_parses_and_a_non_unicode_date_is_refused() {
        use std::os::unix::ffi::OsStringExt;
        let raw = OsString::from_vec(vec![b'o', 0xff]);
        let mut args = argv("5");
        args[3] = raw.clone();
        assert_eq!(
            parse_args(&args).expect("a raw directory").out.as_os_str(),
            raw
        );
        let mut args = argv("5");
        args[5] = raw;
        assert!(parse_args(&args).is_err());
    }
}
