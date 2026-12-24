// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The conformance case inventory (`--conformance-cases`).
//!
//! The conformance matrix runs each suite and keeps its log in a shard result
//! file. The harnesses write one slice record per scope and one case record per
//! case into those logs ([`purrdf_testkit::cases`]). This mode reads every log
//! of a results directory and
//!
//! 1. gathers the records into one [`Inventory`], refusing a case reported
//!    twice in its slice;
//! 2. reconciles each matrix row's counts with the unique case identifiers of
//!    the slices that name the row;
//! 3. compares the inventory with the committed `docs/conformance-cases.tsv`,
//!    which catches a lost case, a double count and an origin change even when
//!    a total stays constant; and
//! 4. renders the release table committed in `docs/CONFORMANCE.md`.
//!
//! A row whose harness reports no records is counted by test function: its
//! libtest lines become the cases of one slice named for the row. The two
//! Python rows count test nodes of a language surface and are listed by their
//! row counts only.
//!
//! `--write` rewrites the committed inventory and the release table from the
//! run; `--export SLICE` prints one slice as the pinned replay export, after
//! its row reconciles, or carrying the body record `coverage` `unreconciled`
//! when the slice is a group slice or is reported apart, because no count of
//! its row establishes its case set.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;
use std::process::ExitCode;

use purrdf_lex::json;
use purrdf_testkit::cases::{
    CaseRecord, Grade, Inventory, Line, Pin, RowUnit, SliceRecord, Source, parse_line,
};

/// The shard result file format the matrix writes.
const RESULTS_FORMAT: &str = "purrdf-conformance-shard/1";
/// The shards of one matrix run, as `conformance-matrix.py` names them.
const SHARDS: [&str; 4] = ["core", "sparql", "shapes", "python"];
/// The committed inventory, relative to the workspace.
const INVENTORY: &str = "docs/conformance-cases.tsv";
/// Native cases used for the pinned peer comparison.
const SHACL_REPLAY: &str = "docs/conformance-peer/shacl-rec-2017-07-20/native.tsv";
/// Canonical output identities from the independent RDFC-1.0 implementation.
const RDFC_REPLAY: &str = "docs/conformance-peer/rdfc-1.0/rdf-canonize.tsv";
/// The document holding the generated release table.
const DOCUMENT: &str = "docs/CONFORMANCE.md";
/// The start of the generated block.
const BEGIN: &str = "<!-- BEGIN GENERATED: conformance-cases -->";
/// The end of the generated block.
const END: &str = "<!-- END GENERATED: conformance-cases -->";
/// Where a run writes what it computed, relative to the workspace.
const OUTPUT: &str = "target/conformance-cases";
/// The language surface the Python rows run on.
const SURFACE_PYTHON: &str = "python";

/// A row counted in pytest nodes on the Python surface.
struct PythonRow {
    /// The matrix row.
    row: &'static str,
    /// The slice its nodes form.
    slice: &'static str,
    /// The directory node files live in, relative to the workspace.
    base: &'static str,
    /// The manifest root of the cases.
    root: &'static str,
    /// The pinned revision of the suite.
    revision: &'static str,
    /// The dated specification or profile.
    profile: &'static str,
}

/// The rows the Python shard produces.
const PYTHON_ROWS: &[PythonRow] = &[
    PythonRow {
        row: "rdflib LSP drop-in gate",
        slice: "python/rdflib-gate",
        base: "bindings/python/tests/rdflib_suite/vendor",
        root: "bindings/python/tests/rdflib_suite/vendor",
        revision: "rdflib-7.6",
        profile: "rdflib-7.6",
    },
    PythonRow {
        row: "Python binding suite",
        slice: "python/binding-suite",
        base: "bindings/python",
        root: "bindings/python/tests",
        revision: "first-party",
        profile: "purrdf-python",
    },
];

/// What the mode does besides checking.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Action {
    /// Check the run against the committed inventory and release table.
    Check,
    /// Rewrite the committed inventory and release table from the run.
    Write,
    /// Print the replay export of one slice.
    Export(String),
}

/// One matrix row as a shard recorded it.
struct Row {
    name: String,
    source: String,
    passed: i64,
    xskip: i64,
    failed: i64,
    scoreboard_missing: bool,
    log: String,
}

/// Verify the source pins without running the conformance matrix.
pub(crate) fn check_sources(root: &Path) -> Result<ExitCode, String> {
    let root = root
        .canonicalize()
        .map_err(|error| format!("{}: {error}", root.display()))?;
    let text = std::fs::read_to_string(plain_file(&root, INVENTORY)?)
        .map_err(|error| format!("{INVENTORY}: {error}"))?;
    let inventory = Inventory::parse(&text).map_err(|error| format!("{INVENTORY}: {error}"))?;
    let (count, files) = verify_sources(&root, inventory.cases())?;
    println!("{INVENTORY}: verified {count} cases from {files} test sources");
    Ok(ExitCode::SUCCESS)
}

fn verify_sources<'a>(
    root: &Path,
    cases: impl Iterator<Item = &'a CaseRecord>,
) -> Result<(usize, usize), String> {
    let mut pins = BTreeMap::new();
    let mut count = 0;
    for case in cases {
        let path = case.manifest.as_str();
        let extension = Path::new(path).extension().and_then(|part| part.to_str());
        let required = match case.kind.as_str() {
            "pytest-node" => Some("py"),
            "test function" | "inventory-tripwire" => Some("rs"),
            _ => None,
        };
        if required.is_some() && required != extension {
            return Err(format!(
                "{INVENTORY}: {} case {} lacks its test source",
                case.slice, case.id
            ));
        }
        if !matches!(extension, Some("rs" | "py")) || (required.is_none() && case.digest.is_empty())
        {
            continue;
        }
        if case.digest.is_empty() {
            return Err(format!("{INVENTORY}: {path} lacks a source digest"));
        }
        if pins
            .insert(path, case.digest.as_str())
            .is_some_and(|old| old != case.digest)
        {
            return Err(format!(
                "{INVENTORY}: conflicting source digests for {path}"
            ));
        }
        count += 1;
    }
    if pins.is_empty() {
        return Err(format!("{INVENTORY}: no test sources"));
    }
    let mut stale = Vec::new();
    for (path, expected) in &pins {
        let bytes =
            std::fs::read(plain_file(root, path)?).map_err(|error| format!("{path}: {error}"))?;
        let actual = purrdf_testkit::vectors::sha256_hex(&bytes);
        if actual != *expected {
            stale.push(format!("{path} expects {expected}, found {actual}"));
        }
    }
    if !stale.is_empty() {
        return Err(format!(
            "{INVENTORY}: stale test sources\n{}\nRegrade the affected cases before updating their pins.",
            stale.join("\n")
        ));
    }
    Ok((count, pins.len()))
}

fn plain_file(root: &Path, relative: &str) -> Result<std::path::PathBuf, String> {
    let path = root.join(relative);
    let resolved = path
        .canonicalize()
        .map_err(|error| format!("{relative}: {error}"))?;
    if resolved != path || !resolved.starts_with(root) {
        return Err(format!(
            "{relative}: expected a plain file in the workspace"
        ));
    }
    if !resolved
        .metadata()
        .map_err(|error| format!("{relative}: {error}"))?
        .is_file()
    {
        return Err(format!("{relative}: expected a regular file"));
    }
    Ok(resolved)
}

/// Run the mode over `results`, a directory of shard result files.
pub(crate) fn run(root: &Path, results: &Path, action: &Action) -> Result<ExitCode, String> {
    let rows = read_rows(results)?;
    let mut findings: Vec<String> = Vec::new();
    let live = gather(&rows, root, &mut findings);
    if let Action::Export(slice) = action {
        return match export(&rows, &live, slice, &mut findings)? {
            Some(text) => {
                print!("{text}");
                Ok(ExitCode::SUCCESS)
            }
            None => report(&findings),
        };
    }
    for row in &rows {
        reconcile(row, &live, &mut findings);
    }
    let table = release_table(&live)?;
    let output = root.join(OUTPUT);
    std::fs::create_dir_all(&output).map_err(|error| format!("{}: {error}", output.display()))?;
    write(&output.join("cases.tsv"), &live.render())?;
    write(&output.join("release.md"), &table)?;

    let inventory_path = root.join(INVENTORY);
    let document_path = root.join(DOCUMENT);
    let document = std::fs::read_to_string(&document_path)
        .map_err(|error| format!("{}: {error}", document_path.display()))?;
    if *action == Action::Write {
        if !findings.is_empty() {
            return report(&findings);
        }
        // Both outputs are prepared, and the document's markers checked,
        // before either file is written, so a refusal leaves both as they were.
        let inventory = live.render();
        let updated = replace_block(&document, &table)?;
        write(&inventory_path, &inventory)?;
        write(&document_path, &updated)?;
        println!(
            "wrote {} slices and {} cases to {INVENTORY} and the release table to {DOCUMENT}",
            live.slices().len(),
            live.cases().count()
        );
        return Ok(ExitCode::SUCCESS);
    }
    match std::fs::read_to_string(&inventory_path) {
        Ok(text) => match Inventory::parse(&text) {
            Ok(committed) => {
                findings.extend(committed.drift(&live).iter().map(ToString::to_string));
            }
            Err(error) => findings.push(format!("{INVENTORY}: {error}")),
        },
        Err(error) => findings.push(format!(
            "{INVENTORY}: {error}; write it with `make conformance-cases-regenerate`"
        )),
    }
    // The replay retains its engine version. Every fixture, grade and
    // observation must still agree with the live Recommendation slice.
    let replay = std::fs::read_to_string(root.join(SHACL_REPLAY))
        .map_err(|error| format!("{SHACL_REPLAY}: {error}"))?;
    let native = Inventory::parse(&replay).map_err(|error| format!("{SHACL_REPLAY}: {error}"))?;
    if !native.cases().eq(live.cases_of("shacl10/w3c")) {
        findings.push(format!(
            "{SHACL_REPLAY}: the native cases differ from shacl10/w3c. Refresh the SHACL peer replay."
        ));
    }
    check_rdfc_peer(root, &live, &mut findings)?;
    match block_of(&document) {
        Some(committed) if committed == table => {}
        Some(_) => findings.push(format!(
            "{DOCUMENT}: the release table is stale; regenerate it with `make conformance-cases-regenerate`"
        )),
        None => findings.push(format!("{DOCUMENT}: no `{BEGIN}` block")),
    }
    if findings.is_empty() {
        println!(
            "OK: {} slices, {} cases; every row reconciles with the unique case identifiers; the inventory and the release table match",
            live.slices().len(),
            live.cases().count()
        );
        return Ok(ExitCode::SUCCESS);
    }
    report(&findings)
}

fn check_rdfc_peer(
    root: &Path,
    live: &Inventory,
    findings: &mut Vec<String>,
) -> Result<(), String> {
    let text = std::fs::read_to_string(root.join(RDFC_REPLAY))
        .map_err(|error| format!("{RDFC_REPLAY}: {error}"))?;
    let peer = Inventory::parse(&text).map_err(|error| format!("{RDFC_REPLAY}: {error}"))?;
    let expected = live
        .export("rdfc10/w3c")
        .map_err(|error| error.to_string())?;
    let mut slice = expected.slices()["rdfc10/w3c"].clone();
    "peer:rdf-canonize".clone_into(&mut slice.surface);
    "5.0.0".clone_into(&mut slice.engine);
    if peer.slices().len() != 1
        || peer.slices().get("rdfc10/w3c") != Some(&slice)
        || peer.coverage() != expected.coverage()
        || !peer.cases().eq(expected.cases())
    {
        findings.push(format!(
            "{RDFC_REPLAY}: the peer identity, canonical bytes or cases differ. Refresh the RDFC peer replay."
        ));
    }
    Ok(())
}

/// The rendered replay export of `slice`, or `None` when `findings` refuse it.
///
/// A peer replays exactly the exported cases, so the export of a slice that
/// counts in its row must hold every case the row reported: the row reconciles
/// first, and a lost case is a finding. A slice reported apart has no count to
/// reconcile with, and a group slice has only a count of groups, which a group
/// that lost cases still satisfies; each export carries the `coverage`
/// `unreconciled` record instead ([`Inventory::export`]). A finding from gathering the logs refuses either.
fn export(
    rows: &[Row],
    live: &Inventory,
    slice: &str,
    findings: &mut Vec<String>,
) -> Result<Option<String>, String> {
    if let Some(record) = live.slices().get(slice)
        && record.row_unit != RowUnit::Apart
    {
        for row in rows.iter().filter(|row| row.name == record.row) {
            reconcile(row, live, findings);
        }
    }
    if !findings.is_empty() {
        return Ok(None);
    }
    let export = live.export(slice).map_err(|error| error.to_string())?;
    Ok(Some(export.render()))
}

fn report(findings: &[String]) -> Result<ExitCode, String> {
    eprintln!(
        "helper-census --conformance-cases: {} finding(s)",
        findings.len()
    );
    for finding in findings {
        eprintln!("  {finding}");
    }
    Ok(ExitCode::FAILURE)
}

fn write(path: &Path, text: &str) -> Result<(), String> {
    std::fs::write(path, text).map_err(|error| format!("{}: {error}", path.display()))
}

/// Every row of the one matrix run in `results`, in row order.
///
/// The directory holds exactly one `<shard>.json` per name in [`SHARDS`] and
/// nothing else, each file records its own shard, and the row indices of all of
/// them are unique and run from zero without a gap. A missing shard, a stray
/// file, a mislabelled file and a gap or repeat in the row indices are refused
/// by name, so a partial run is never reconciled, checked or written as a whole
/// one. The files do not state how many rows the matrix has, so rows lost from
/// the end of the index range leave no gap here: which rows a shard owns, and
/// so the row count, is the matrix registry's to say, and
/// `conformance-matrix.py --from-results` checks that over the same directory.
fn read_rows(results: &Path) -> Result<Vec<Row>, String> {
    let mut entries: Vec<String> = std::fs::read_dir(results)
        .map_err(|error| format!("{}: {error}", results.display()))?
        .map(|entry| {
            entry
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .map_err(|error| format!("{}: {error}", results.display()))
        })
        .collect::<Result<_, _>>()?;
    entries.sort();
    let expected: Vec<String> = SHARDS.iter().map(|shard| format!("{shard}.json")).collect();
    let missing: Vec<&String> = expected
        .iter()
        .filter(|name| !entries.contains(name))
        .collect();
    let stray: Vec<&String> = entries
        .iter()
        .filter(|name| !expected.contains(name))
        .collect();
    if !missing.is_empty() || !stray.is_empty() {
        return Err(format!(
            "{}: a matrix run holds exactly {expected:?}; missing {missing:?}, unexpected \
             {stray:?}. Write every shard of one run into an empty directory",
            results.display()
        ));
    }
    let mut rows: Vec<(i64, Row)> = Vec::new();
    for shard in SHARDS {
        let file = results.join(format!("{shard}.json"));
        let text = std::fs::read_to_string(&file)
            .map_err(|error| format!("{}: {error}", file.display()))?;
        let document = json::read(&text).map_err(|error| format!("{}: {error}", file.display()))?;
        if document["format"].as_str() != Some(RESULTS_FORMAT) {
            return Err(format!("{}: not a `{RESULTS_FORMAT}` file", file.display()));
        }
        if document["shard"].as_str() != Some(shard) {
            return Err(format!(
                "{}: records shard {:?}, not `{shard}`",
                file.display(),
                document["shard"].as_str()
            ));
        }
        let list = document["rows"]
            .as_array()
            .ok_or_else(|| format!("{}: no rows", file.display()))?;
        for row in list {
            let text = |key: &str| {
                row[key]
                    .as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| format!("{}: a row has no `{key}`", file.display()))
            };
            let number = |key: &str| {
                row[key]
                    .as_i64()
                    .ok_or_else(|| format!("{}: a row has no `{key}`", file.display()))
            };
            rows.push((
                number("index")?,
                Row {
                    name: text("name")?,
                    source: text("source")?,
                    passed: number("passed")?,
                    xskip: number("xskip")?,
                    failed: number("failed")?,
                    scoreboard_missing: row["scoreboard_missing"].as_bool().ok_or_else(|| {
                        format!("{}: a row has no `scoreboard_missing`", file.display())
                    })?,
                    log: text("log")?,
                },
            ));
        }
    }
    rows.sort_by_key(|(index, _)| *index);
    for (position, (index, row)) in rows.iter().enumerate() {
        if i64::try_from(position).ok() != Some(*index) {
            return Err(format!(
                "{}: row `{}` has index {index} where the run's row {position} belongs; \
                 the row indices have a gap or a repeat",
                results.display(),
                row.name
            ));
        }
    }
    let mut seen = BTreeSet::new();
    for (_, row) in &rows {
        if !seen.insert(row.name.clone()) {
            return Err(format!("row `{}` appears twice", row.name));
        }
    }
    Ok(rows.into_iter().map(|(_, row)| row).collect())
}

/// The inventory of every row's log. A record counts for the row its slice
/// names, so a row whose log repeats another row's tests does not count them
/// twice. A case whose slice no row's log announces for its own row is counted
/// nowhere, so it is a finding rather than a silent drop.
fn gather(rows: &[Row], root: &Path, findings: &mut Vec<String>) -> Inventory {
    let names: BTreeSet<&str> = rows.iter().map(|row| row.name.as_str()).collect();
    let mut parsed: Vec<(&Row, Vec<Line>, BTreeSet<String>)> = Vec::with_capacity(rows.len());
    for row in rows {
        let mut own: Vec<Line> = Vec::new();
        for text in row.log.lines() {
            match parse_line(text) {
                Ok(Some(line)) => own.push(line),
                Ok(None) => {}
                Err(error) => findings.push(format!("row `{}`: {error}", row.name)),
            }
        }
        let kept: BTreeSet<String> = own
            .iter()
            .filter_map(|line| match line {
                Line::Slice(slice) if slice.row == row.name => Some(slice.id.clone()),
                _ => None,
            })
            .collect();
        parsed.push((row, own, kept));
    }
    let announced: BTreeSet<&str> = parsed
        .iter()
        .flat_map(|(_, _, kept)| kept.iter().map(String::as_str))
        .collect();
    let mut unannounced: BTreeSet<String> = BTreeSet::new();
    let mut lines: Vec<Line> = Vec::new();
    for (row, own, kept) in &parsed {
        for line in own {
            match line {
                Line::Slice(slice) if !names.contains(slice.row.as_str()) => {
                    findings.push(format!(
                        "slice {} names the unknown row `{}`",
                        slice.id, slice.row
                    ));
                }
                Line::Case(case) if !announced.contains(case.slice.as_str()) => {
                    unannounced.insert(format!(
                        "row `{}`: case {} names slice {}, which no row's log announces \
                         for its own row, so the case is counted nowhere",
                        row.name, case.id, case.slice
                    ));
                }
                _ => {}
            }
        }
        let counting = own.iter().any(|line| {
            matches!(line, Line::Slice(slice)
                if slice.row == row.name && slice.row_unit != RowUnit::Apart)
        });
        if !counting {
            lines.extend(
                if let Some(python) = PYTHON_ROWS.iter().find(|python| python.row == row.name) {
                    pytest_lines(row, python, root, findings)
                } else {
                    libtest_lines(row, root, findings)
                },
            );
        }
        lines.extend(
            own.iter()
                .filter(|line| match line {
                    Line::Slice(slice) => kept.contains(&slice.id),
                    Line::Case(case) => kept.contains(&case.slice),
                })
                .cloned(),
        );
    }
    findings.extend(unannounced);
    let (inventory, collected) = Inventory::collect(lines);
    findings.extend(collected.iter().map(ToString::to_string));
    inventory
}

/// Where the cases of a row counted by test function come from.
struct Derived {
    /// The matrix row.
    row: &'static str,
    /// The crates, relative to the workspace, whose test binaries the row runs.
    crates: &'static [&'static str],
    /// The manifest root the fixtures live under.
    root: &'static str,
    /// The pinned upstream revision, or `first-party`.
    revision: &'static str,
    /// The dated specification or profile.
    profile: &'static str,
}

/// The rows whose harness reports no case records and so count test functions.
const DERIVED: &[Derived] = &[
    Derived {
        row: "IRI (RFC 3987 / RFC 3986 resolution)",
        crates: &["crates/iri"],
        root: "crates/iri/tests",
        revision: "first-party",
        profile: "RFC-3987",
    },
    Derived {
        row: "RDF 1.2 canonicalization profile",
        crates: &["crates/rdf"],
        root: "vectors/rdf12-canon",
        revision: "first-party",
        profile: "rdfc12-v3",
    },
    Derived {
        row: "SPARQL embedding kNN (first-party)",
        crates: &["crates/purrdf"],
        root: "crates/purrdf/tests",
        revision: "first-party",
        profile: "purremb",
    },
    Derived {
        row: "HNSW approximate kNN (first-party)",
        crates: &["crates/hnsw", "crates/purrdf"],
        root: "crates",
        revision: "first-party",
        profile: "hnsw",
    },
    Derived {
        row: "ShEx syntax + ShExC/ShExJ round-trip",
        crates: &["crates/shex"],
        root: "crates/shex/tests",
        revision: "first-party",
        profile: "shex-2.1",
    },
];

/// The pin of `file`, an existing file of the workspace.
fn pin_of(file: &Path) -> Pin {
    purrdf_testkit::cases::pin(file)
}

/// The file `relative` names under `base`, when it is a plain relative path
/// naming an existing file. A name from a shard log is untrusted: a root, a
/// prefix or a parent component never reaches the filesystem.
fn contained(base: &Path, relative: &str) -> Option<std::path::PathBuf> {
    let plain = Path::new(relative)
        .components()
        .all(|component| matches!(component, std::path::Component::Normal(_)));
    let candidate = base.join(relative);
    (plain && candidate.is_file()).then_some(candidate)
}

// Pytest prints a bare node ID for a pass. In other outcomes the
// separator can also occur inside the final parameter list.
fn pytest_node(rest: &str, grade: Grade) -> Option<(&str, &str)> {
    if grade == Grade::Pass {
        return Some((rest, ""));
    }
    let (id, reason) = rest.split_once(" - ").unwrap_or((rest, ""));
    if !id.contains('[') {
        return Some((id, reason));
    }
    let mut ends = rest.match_indices("] - ");
    let Some((end, _)) = ends.next() else {
        return rest.ends_with(']').then_some((rest, ""));
    };
    ends.next()
        .is_none()
        .then(|| (&rest[..=end], &rest[end + "] - ".len()..]))
}

/// The slice and case records of a Python row, read from the `-rfExXsp`
/// short summary of its pytest run.
fn pytest_lines(
    row: &Row,
    python: &PythonRow,
    root: &Path,
    findings: &mut Vec<String>,
) -> Vec<Line> {
    let mut slice = SliceRecord::rust(
        python.slice,
        &row.name,
        "pytest test node",
        "test file",
        RowUnit::Case,
        env!("CARGO_PKG_VERSION"),
    );
    SURFACE_PYTHON.clone_into(&mut slice.surface);
    let mut lines = vec![Line::Slice(slice)];
    let source = Source {
        origin: &row.source,
        root: python.root,
        revision: python.revision,
        profile: python.profile,
    };
    let mut summary = row.log.lines();
    if !summary.any(|text| text.trim_matches('=').trim() == "short test summary info") {
        findings.push(format!("row `{}`: missing pytest short summary", row.name));
        return lines;
    }
    for text in summary {
        let Some((outcome, rest)) = text.split_once(' ') else {
            continue;
        };
        let (observed, grade) = match outcome {
            "PASSED" => ("passed", Grade::Pass),
            "XFAIL" => ("failed", Grade::Xfail),
            "XPASS" => ("passed", Grade::Xpass),
            "FAILED" => ("failed", Grade::Fail),
            "ERROR" => ("error", Grade::Fail),
            "SKIPPED" => ("skipped", Grade::Unattempted),
            _ => continue,
        };
        // A folded skip gives one source location for an entire group.
        // Even a group of one loses the parameterized node's identity.
        if outcome == "SKIPPED" && rest.starts_with('[') {
            findings.push(format!(
                "row `{}`: folded pytest skip lacks node identifiers. Run pytest with --no-fold-skipped",
                row.name
            ));
            continue;
        }
        let Some((id, why)) = pytest_node(rest, grade) else {
            findings.push(format!(
                "row `{}`: ambiguous pytest node in {text}",
                row.name
            ));
            continue;
        };
        let id = id.trim();
        let reason = match grade {
            Grade::Xfail if why.is_empty() => "strict expected failure",
            Grade::Unattempted if why.is_empty() => "skipped by pytest",
            _ => why,
        };
        let file = id
            .split("::")
            .next()
            .unwrap_or(id)
            .split(':')
            .next()
            .unwrap_or(id);
        let Some(manifest) = contained(&root.join(python.base), file) else {
            findings.push(format!(
                "row `{}`: node {id} names no file under {}",
                row.name,
                root.join(python.base).display()
            ));
            continue;
        };
        let record = CaseRecord::new(python.slice, &source, &pin_of(&manifest), id)
            .kind("pytest-node")
            .group(file)
            .observed(observed)
            .graded(grade, reason);
        lines.push(Line::Case(record));
    }
    lines
}

/// The slice identifier of a row counted by test function.
fn matrix_slice(row: &str) -> String {
    let mut slug = String::new();
    for character in row.chars() {
        if character.is_ascii_alphanumeric() {
            slug.push(character.to_ascii_lowercase());
        } else if !slug.ends_with('-') {
            slug.push('-');
        }
    }
    format!("matrix/{}", slug.trim_matches('-'))
}

/// `text` without ANSI control sequences: each `ESC [` parameter run and its
/// final byte (`0x40` to `0x7e`) are removed, and the rest is kept as written.
fn without_escapes(text: &str) -> String {
    let mut plain = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '\u{1b}' {
            plain.push(c);
            continue;
        }
        if chars.next() != Some('[') {
            continue;
        }
        for final_byte in chars.by_ref() {
            if ('\u{40}'..='\u{7e}').contains(&final_byte) {
                break;
            }
        }
    }
    plain
}

/// Whether `text` starts with a libtest outcome.
fn is_outcome(text: &str) -> bool {
    // A harness record printed straight after the outcome shares its line.
    let text = text.split("CONFORMANCE-").next().unwrap_or(text);
    ["ok", "FAILED", "ignored"].iter().any(|outcome| {
        text.strip_prefix(outcome)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with([' ', ',']))
    })
}

/// The slice and case records of a row counted by test function, read from
/// its libtest output.
fn libtest_lines(row: &Row, root: &Path, findings: &mut Vec<String>) -> Vec<Line> {
    let slice = matrix_slice(&row.name);
    let mut lines = vec![Line::Slice(SliceRecord::rust(
        &slice,
        &row.name,
        "test function",
        "test binary",
        RowUnit::Case,
        env!("CARGO_PKG_VERSION"),
    ))];
    let Some(provenance) = DERIVED.iter().find(|derived| derived.row == row.name) else {
        findings.push(format!(
            "row `{}` reports no case records and has no provenance in the derived-row table",
            row.name
        ));
        return Vec::new();
    };
    let source = Source {
        origin: &row.source,
        root: provenance.root,
        revision: provenance.revision,
        profile: provenance.profile,
    };
    let mut binaries: BTreeMap<String, usize> = BTreeMap::new();
    let mut current: Option<(String, String)> = None;
    let mut pending: std::collections::VecDeque<String> = std::collections::VecDeque::new();
    for raw in row.log.lines() {
        // Cargo colours its output when the job asks for colour, so a `Running`
        // line can arrive wrapped in SGR codes; the libtest format is the plain text.
        let plain = without_escapes(raw);
        let text = plain.trim();
        if let Some(rest) = text.strip_prefix("Running ") {
            let Some((path, binary)) = rest.split_once(" (") else {
                continue;
            };
            let name = binary
                .trim_end_matches(')')
                .rsplit('/')
                .next()
                .unwrap_or(binary);
            let name = name.rsplit_once('-').map_or(name, |(stem, _)| stem);
            let seen = binaries.entry(name.to_owned()).or_default();
            *seen += 1;
            let group = if *seen == 1 {
                name.to_owned()
            } else {
                format!("{name}#{seen}")
            };
            current = Some((path.trim().to_owned(), group));
            continue;
        }
        let Some((path, group)) = &current else {
            continue;
        };
        // A test whose harness prints records is announced as `test NAME ... `
        // and finished by a line of its own, so the outcome may come later.
        let outcome = if let Some(rest) = text.strip_prefix("test ") {
            let Some((name, outcome)) = rest.split_once(" ... ") else {
                continue;
            };
            if !is_outcome(outcome) {
                pending.push_back(name.to_owned());
                continue;
            }
            (name.to_owned(), outcome)
        } else if is_outcome(text) {
            let Some(name) = pending.pop_front() else {
                continue;
            };
            (name, text)
        } else {
            continue;
        };
        let (name, outcome) = outcome;
        let source_file = path.trim_start_matches("unittests ");
        let Some(pin) = provenance
            .crates
            .iter()
            .find_map(|krate| contained(&root.join(krate), source_file))
            .map(|candidate| pin_of(&candidate))
        else {
            findings.push(format!(
                "row `{}`: no crate of the derived-row table holds {source_file}",
                row.name
            ));
            continue;
        };
        let record = CaseRecord::new(&slice, &source, &pin, format!("{group}::{name}"))
            .kind("test function")
            .group(group.clone());
        let record = if outcome.starts_with("ok") {
            record.observed("passed")
        } else if outcome.starts_with("FAILED") {
            record
                .observed("failed")
                .graded(Grade::Fail, "the test failed")
        } else if outcome.starts_with("ignored") {
            record
                .observed("ignored")
                .graded(Grade::Skipped, "ignored by the test attribute")
        } else {
            continue;
        };
        lines.push(Line::Case(record));
    }
    lines
}

/// Compare `row`'s counts with its slices' unique case identifiers.
fn reconcile(row: &Row, inventory: &Inventory, findings: &mut Vec<String>) {
    if row.scoreboard_missing || row.failed < 0 {
        findings.push(format!(
            "row `{}` reported no scoreboard, so its counts cannot reconcile",
            row.name
        ));
        return;
    }
    let mut counted = [0_i64; 3];
    let mut groups: BTreeMap<&str, bool> = BTreeMap::new();
    let mut case_slices = 0;
    let mut group_slices = 0;
    for slice in inventory
        .slices()
        .values()
        .filter(|slice| slice.row == row.name)
    {
        match slice.row_unit {
            RowUnit::Apart => continue,
            RowUnit::Case => case_slices += 1,
            RowUnit::Group => group_slices += 1,
        }
        for case in inventory.cases_of(&slice.id) {
            let bad = matches!(case.grade, Grade::Fail | Grade::Xpass);
            match slice.row_unit {
                RowUnit::Case => match case.grade {
                    Grade::Pass => counted[0] += 1,
                    Grade::Xfail | Grade::Skipped => counted[1] += 1,
                    Grade::Fail | Grade::Xpass => counted[2] += 1,
                    Grade::Unattempted | Grade::Inapplicable => {}
                },
                RowUnit::Group | RowUnit::Apart => {
                    let entry = groups.entry(case.group.as_str()).or_insert(false);
                    *entry |= bad;
                }
            }
        }
    }
    let reported = [row.passed, row.xskip, row.failed];
    if case_slices > 0 && group_slices > 0 {
        findings.push(format!(
            "row `{}` mixes case and group slices; a row counts in one unit",
            row.name
        ));
    } else if case_slices > 0 {
        if counted != reported {
            findings.push(format!(
                "row `{}` reports pass/xfail+skip/fail {:?} but its unique case identifiers count {:?}",
                row.name, reported, counted
            ));
        }
    } else if group_slices > 0 {
        let total = i64::try_from(groups.len()).unwrap_or(i64::MAX);
        let failing =
            i64::try_from(groups.values().filter(|bad| **bad).count()).unwrap_or(i64::MAX);
        let expected = [total - failing, 0, failing];
        if expected[0] != reported[0] || reported[1] != 0 || failing != reported[2] {
            findings.push(format!(
                "row `{}` reports pass/xfail+skip/fail {:?} but its cases fall in groups that count {:?}",
                row.name, reported, expected
            ));
        }
    } else {
        findings.push(format!(
            "row `{}` has no slice that counts in its unit",
            row.name
        ));
    }
}

/// The release table: what each slice discovered, applied, attempted and
/// graded, where it comes from and why a case was not attempted.
fn release_table(inventory: &Inventory) -> Result<String, String> {
    let mut out = String::new();
    out.push_str("Counts by slice. A case is discovered when the harness reports it, applicable unless it is inapplicable, and attempted when it ran and was compared. Typed refusals are the attempted cases whose observed outcome is a refusal. The grade is independent of the observed outcome.\n\n");
    out.push_str("| Slice | Matrix row | Unit | Counted as | Discovered | Applicable | Attempted | Pass | Fail | XFAIL | XPASS | Skipped | Unattempted | Inapplicable | Typed refusals | Groups |\n");
    out.push_str("| --- | --- | --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |\n");
    for slice in inventory.slices().values() {
        let cases: Vec<&CaseRecord> = inventory.cases_of(&slice.id).collect();
        let count = |grade: Grade| cases.iter().filter(|case| case.grade == grade).count();
        let groups: BTreeSet<&str> = cases.iter().map(|case| case.group.as_str()).collect();
        let refusals = cases
            .iter()
            .filter(|case| case.grade.attempted() && case.observed.starts_with("refused"))
            .count();
        let _ = writeln!(
            out,
            "| `{}` | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} |",
            slice.id,
            cell(&slice.row),
            cell(&slice.unit),
            slice.row_unit.label(),
            cases.len(),
            cases.iter().filter(|case| case.grade.applicable()).count(),
            cases.iter().filter(|case| case.grade.attempted()).count(),
            count(Grade::Pass),
            count(Grade::Fail),
            count(Grade::Xfail),
            count(Grade::Xpass),
            count(Grade::Skipped),
            count(Grade::Unattempted),
            count(Grade::Inapplicable),
            refusals,
            groups.len(),
        );
    }

    geo_classes(&mut out, inventory)?;

    out.push_str("\nOrigins by slice: the suite, its manifest root, the pinned upstream revision and the dated specification or profile each case is graded under, with the case types and the language surface and engine version that ran them.\n\n");
    out.push_str("| Slice | Origin | Root | Revision | Profile | Case types | Group unit | Surface | Engine |\n");
    out.push_str("| --- | --- | --- | --- | --- | --- | --- | --- | --- |\n");
    for slice in inventory.slices().values() {
        let mut origins: BTreeMap<[&str; 4], BTreeSet<&str>> = BTreeMap::new();
        for case in inventory.cases_of(&slice.id) {
            origins
                .entry([&case.origin, &case.root, &case.revision, &case.profile])
                .or_default()
                .insert(&case.kind);
        }
        for (origin, kinds) in origins {
            let revision =
                if origin[2].len() == 40 && origin[2].bytes().all(|b| b.is_ascii_hexdigit()) {
                    &origin[2][..12]
                } else {
                    origin[2]
                };
            let _ = writeln!(
                out,
                "| `{}` | {} | `{}` | `{}` | {} | {} | {} | {} | {} |",
                slice.id,
                code(origin[0]),
                origin[1],
                revision,
                code(origin[3]),
                code(&kinds.into_iter().collect::<Vec<_>>().join(", ")),
                cell(&slice.group_unit),
                cell(&slice.surface),
                cell(&slice.engine),
            );
        }
    }

    out.push_str("\nCases not passed or failed, by reason.\n\n");
    out.push_str("| Slice | Grade | Reason | Cases |\n| --- | --- | --- | ---: |\n");
    let mut reasons: BTreeMap<(&str, Grade, &str), usize> = BTreeMap::new();
    for case in inventory.cases().filter(|case| case.grade.needs_reason()) {
        *reasons
            .entry((&case.slice, case.grade, &case.reason))
            .or_default() += 1;
    }
    for ((slice, grade, reason), count) in reasons {
        let _ = writeln!(
            out,
            "| `{slice}` | {} | {} | {count} |",
            grade.label(),
            cell(reason)
        );
    }

    out.push_str("\nDated probes: measurements this run did not take, with their own date and provenance.\n\n");
    out.push_str("| Slice | Probe | Cases |\n| --- | --- | ---: |\n");
    let mut probes: BTreeMap<(&str, &str), usize> = BTreeMap::new();
    for case in inventory.cases().filter(|case| !case.probe.is_empty()) {
        *probes.entry((&case.slice, &case.probe)).or_default() += 1;
    }
    for ((slice, probe), count) in probes {
        let _ = writeln!(out, "| `{slice}` | {} | {count} |", cell(probe));
    }

    Ok(out)
}

/// Count the attempted probes and distinct Annex A tests across adapters.
/// A datatype check and a query can exercise the same abstract test.
fn geo_classes(out: &mut String, inventory: &Inventory) -> Result<(), String> {
    let mut tests = BTreeMap::<u8, Vec<&CaseRecord>>::new();
    for case in inventory
        .cases()
        .filter(|case| case.slice.starts_with("geo/ogc-"))
    {
        let number = case
            .group
            .strip_prefix("A.")
            .and_then(|digits| digits.parse::<u8>().ok())
            .filter(|id| (1..=55).contains(id) && case.group == format!("A.{id}"))
            .ok_or_else(|| {
                format!(
                    "{} {} has invalid GeoSPARQL Annex A test `{}`",
                    case.slice, case.id, case.group
                )
            })?;
        if case.grade.attempted() {
            tests.entry(number).or_default().push(case);
        }
    }
    out.push_str("\n[GeoSPARQL 1.1 probes](GEOSPARQL-CONFORMANCE.md) by class. A test ID counts once if at least one probe ran. The denominator includes every abstract test in the class. These counts establish no whole-class claim.\n\n");
    out.push_str("| Class | Annex A tests | IDs exercised | Attempted | Pass | Fail | Typed refusals |\n| --- | --- | ---: | ---: | ---: | ---: | ---: |\n");
    for (name, start, end) in [
        ("Core", 1, 6),
        ("Topology vocabulary", 7, 9),
        ("Geometry", 10, 37),
        ("DGGS", 38, 45),
        ("Geometry topology", 46, 49),
        ("RDFS", 50, 52),
        ("Query rewrite", 53, 55),
    ] {
        let groups = tests.range(start..=end);
        let exercised = groups.clone().count();
        let cases = groups.flat_map(|(_, probes)| probes);
        let _ = writeln!(
            out,
            "| {name} | A.{start}–{end} | {exercised}/{} | {} | {} | {} | {} |",
            end - start + 1,
            cases.clone().count(),
            cases
                .clone()
                .filter(|case| case.grade == Grade::Pass)
                .count(),
            cases
                .clone()
                .filter(|case| case.grade == Grade::Fail)
                .count(),
            cases
                .filter(|case| case.observed.starts_with("refused"))
                .count(),
        );
    }
    Ok(())
}

/// `text` as one Markdown table cell.
fn cell(text: &str) -> String {
    text.replace('|', "\\|").replace('\n', " ")
}

/// `text` as one Markdown code span inside a table cell: identifiers and
/// dated profile names are data, not prose.
fn code(text: &str) -> String {
    format!("`{}`", text.replace('|', "\\|").replace('`', "'"))
}

/// The text between the block markers, without the surrounding blank lines.
fn block_of(document: &str) -> Option<String> {
    let start = document.find(BEGIN)? + BEGIN.len();
    let end = document[start..].find(END)? + start;
    Some(document[start..end].trim_start_matches('\n').to_owned())
}

/// `document` with the generated block replaced by `table`.
fn replace_block(document: &str, table: &str) -> Result<String, String> {
    let start = document
        .find(BEGIN)
        .ok_or_else(|| format!("{DOCUMENT}: no `{BEGIN}` marker"))?
        + BEGIN.len();
    let end = document[start..]
        .find(END)
        .ok_or_else(|| format!("{DOCUMENT}: no `{END}` marker"))?
        + start;
    Ok(format!(
        "{}\n{table}{}",
        &document[..start],
        &document[end..]
    ))
}

#[cfg(test)]
mod tests {
    use super::{Action, SHARDS, contained, run};
    use purrdf_testkit::cases::{
        CaseRecord, Coverage, Inventory, Pin, RowUnit, SLICE_MARKER, SliceRecord, Source,
    };
    use std::path::Path;
    use std::process::ExitCode;

    /// One shard result row: matrix row `index`, named `name`, reporting
    /// `passed` passes, whose log is `log`.
    fn row(index: u32, name: &str, passed: u32, log: &str) -> String {
        let escaped = log
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('\t', "\\t")
            .replace('\n', "\\n");
        format!(
            "{{\"index\":{index},\"name\":\"{name}\",\"source\":\"s\",\"passed\":{passed},\
             \"xskip\":0,\"failed\":0,\"scoreboard_missing\":false,\"log\":\"{escaped}\"}}"
        )
    }

    /// Write `dir/<file>.json` as a result file recording `shard` with `rows`.
    fn shard_file(dir: &Path, file: &str, shard: &str, rows: &str) {
        let text = format!(
            "{{\"format\":\"purrdf-conformance-shard/1\",\"shard\":\"{shard}\",\"rows\":[{rows}]}}"
        );
        std::fs::write(dir.join(format!("{file}.json")), text).expect("write the shard file");
    }

    /// One matrix run in `dir`: the first shard holds one row, reporting
    /// `passed` passes, whose log is `log`; every other shard holds no row.
    fn shards(dir: &Path, log: &str, passed: u32) {
        for (position, shard) in SHARDS.iter().enumerate() {
            let rows = if position == 0 {
                row(0, "Row", passed, log)
            } else {
                String::new()
            };
            shard_file(dir, shard, shard, &rows);
        }
    }

    /// The rendered export of `slice` from the run in `dir`, or `None` when
    /// the findings refuse it.
    fn exported(dir: &Path, slice: &str) -> Option<String> {
        let rows = super::read_rows(dir).expect("a whole run reads");
        let mut findings = Vec::new();
        let live = super::gather(&rows, Path::new("."), &mut findings);
        super::export(&rows, &live, slice, &mut findings).expect("the slice exports or is refused")
    }

    /// A results directory of its own, empty.
    fn results_dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("purrdf-cases-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("make the results directory");
        dir
    }

    /// Remove the shard files and the directory [`shards`] wrote.
    fn remove(dir: &Path) {
        for shard in SHARDS {
            std::fs::remove_file(dir.join(format!("{shard}.json"))).expect("remove a shard file");
        }
        std::fs::remove_dir(dir).expect("remove the results directory");
    }

    fn succeeded(code: ExitCode) -> bool {
        format!("{code:?}") == format!("{:?}", ExitCode::SUCCESS)
    }

    /// Two cases can pin one source. Neither an omitted pin nor a stale
    /// second claim for the same file may hide behind the first claim.
    #[test]
    fn test_sources_must_match_every_case() {
        let root = purrdf_testkit::paths::workspace_root!();
        let pin = super::pin_of(&root.join("crates/helper-census/src/main.rs"));
        let source = Source {
            origin: "unit",
            root: "crates",
            revision: "first-party",
            profile: "native",
        };
        let first = CaseRecord::new("demo", &source, &pin, "one").kind("test function");
        let mut second = CaseRecord::new("demo", &source, &pin, "two").kind("test function");
        let verify = |cases: &[&CaseRecord]| super::verify_sources(&root, cases.iter().copied());
        let inline =
            CaseRecord::new("demo", &source, &Pin::inline(&pin.path), "inline").kind("fixture");
        assert_eq!(verify(&[&first, &second, &inline]).unwrap(), (2, 1));
        second.digest = "0".repeat(64);
        assert!(verify(&[&second]).unwrap_err().contains("stale"));
        assert!(
            verify(&[&first, &second])
                .unwrap_err()
                .contains("conflicting")
        );
        second.digest.clear();
        assert!(
            verify(&[&second])
                .unwrap_err()
                .contains("lacks a source digest")
        );
        second.digest = pin.digest;
        second.manifest = "absent.rs".to_owned();
        assert!(verify(&[&second]).unwrap_err().contains("absent.rs"));
        second.kind = "inventory-tripwire".to_owned();
        second.manifest = "suite.ttl".to_owned();
        assert!(
            verify(&[&second])
                .unwrap_err()
                .contains("lacks its test source")
        );
        assert!(verify(&[]).unwrap_err().contains("no test sources"));
    }

    /// Multiple observations can cover one Annex A test, even when a
    /// successful observation is a refusal. An unknown test would vanish
    /// from every class denominator, so reporting it must fail.
    #[test]
    fn geo_classes_distinguish_abstract_tests_from_executions() {
        use purrdf_testkit::cases::Line;

        let source = Source {
            origin: "adapter",
            root: "r",
            revision: "first-party",
            profile: "GeoSPARQL 1.1",
        };
        let inventory = |test: &str| {
            let name = "geo/ogc-datatype";
            let probe = |id: &str, group: &str, result: &str| {
                Line::Case(
                    CaseRecord::new(name, &source, &Pin::inline("r/m"), id)
                        .kind("geometry API")
                        .group(group)
                        .observed(result),
                )
            };
            let (inventory, findings) = Inventory::collect([
                Line::Slice(SliceRecord::rust(
                    name,
                    "Row",
                    "validation",
                    "test",
                    RowUnit::Apart,
                    "e1",
                )),
                probe("valid", "A.17", "accepted"),
                probe("invalid", test, "refused:geo-wkt-syntax"),
            ]);
            assert!(findings.is_empty(), "{findings:?}");
            inventory
        };
        let table = super::release_table(&inventory("A.17")).expect("known test");
        assert!(table.contains("| Geometry | A.10–37 | 1/28 | 2 | 2 | 0 | 1 |"));
        let error = super::release_table(&inventory("A.56")).expect_err("outside Annex A");
        assert!(error.contains("A.56"), "{error}");
    }

    /// A name from a shard log reaches the filesystem only as a plain relative
    /// path under its fixture base: a parent or absolute name is refused even
    /// when the file it names exists, and a plain name of an existing file is
    /// accepted.
    #[test]
    fn a_log_name_reaches_only_a_plain_file_under_its_base() {
        let base = Path::new(env!("CARGO_MANIFEST_DIR"));
        assert!(contained(base, "Cargo.toml").is_some());
        assert!(contained(base, "../helper-census/Cargo.toml").is_none());
        assert!(contained(base, env!("CARGO_MANIFEST_DIR")).is_none());
        assert!(contained(base, "missing.rs").is_none());
    }

    /// Two parameters can skip on the same source line with the same reason.
    /// A folded summary cannot establish the identity of either test.
    #[test]
    fn skipped_parameters_need_individual_node_ids() {
        let python = &super::PYTHON_ROWS[1];
        let root = purrdf_testkit::paths::workspace_root!();
        let mut row = super::Row {
            name: python.row.to_owned(),
            source: "first-party".to_owned(),
            passed: 0,
            xskip: 2,
            failed: 0,
            scoreboard_missing: false,
            log: "=== short test summary info ===\nSKIPPED [2] tests/test_acceptance_matrix.py:124: offline".to_owned(),
        };
        let mut findings = Vec::new();
        let folded = super::pytest_lines(&row, python, &root, &mut findings);
        assert!(
            findings
                .iter()
                .any(|item| item.contains("folded pytest skip"))
        );
        assert!(
            !folded
                .iter()
                .any(|line| matches!(line, super::Line::Case(_)))
        );
        findings.clear();
        let node = "tests/test_acceptance_matrix.py::test_network";
        row.log = format!(
            "PASSED {node}[preamble]\n=== short test summary info ===\n\
             SKIPPED {node}[x - a] - offline\nSKIPPED {node}[x - b] - offline\n\
             PASSED {node}[x - c]"
        );
        let lines = super::pytest_lines(&row, python, &root, &mut findings);
        assert!(findings.is_empty(), "{findings:?}");
        let (inventory, errors) = Inventory::collect(lines);
        assert!(errors.is_empty(), "{errors:?}");
        assert_eq!(
            inventory
                .cases()
                .map(|case| (&case.id, case.grade, case.reason.as_str()))
                .collect::<Vec<_>>(),
            [
                (
                    &format!("{node}[x - a]"),
                    super::Grade::Unattempted,
                    "offline"
                ),
                (
                    &format!("{node}[x - b]"),
                    super::Grade::Unattempted,
                    "offline"
                ),
                (&format!("{node}[x - c]"), super::Grade::Pass, ""),
            ]
        );
        assert!(super::pytest_node("test[x] - y] - offline", super::Grade::Unattempted).is_none());
    }

    /// A libtest log that cargo coloured, as CI prints it, reads the same as
    /// the plain one: the test binary's `Running` line keeps its name.
    #[test]
    fn coloured_libtest_lines_read_as_plain_text() {
        let coloured = "\u{1b}[1m\u{1b}[92m     Running\u{1b}[0m tests/iri_suite.rs (target/x)";
        assert_eq!(
            super::without_escapes(coloured),
            "     Running tests/iri_suite.rs (target/x)"
        );
        assert_eq!(super::without_escapes("test a ... ok"), "test a ... ok");
    }

    /// `--export` refuses to hand a peer an inventory the logs did not
    /// produce whole: a malformed record line is a finding, and so is a log
    /// that lost a well-formed case record of a slice that counts in its row
    /// while the row still reports the case, rather than a silently shorter
    /// export. The same logs with every reported case export unmarked, and a
    /// slice reported apart from its row, which no count can reconcile,
    /// exports carrying the `coverage` `unreconciled` record rather than being
    /// refused.
    #[test]
    fn export_refuses_logs_that_do_not_account_for_the_row_and_exports_whole_ones() {
        let dir = results_dir("export");
        let slice = SliceRecord::rust("t/slice", "Row", "case", "group", RowUnit::Case, "e1");
        let aside = SliceRecord::rust("t/aside", "Row", "case", "group", RowUnit::Apart, "e1");
        let source = Source {
            origin: "o",
            root: "r",
            revision: "first-party",
            profile: "p",
        };
        let record = |slice: &str| {
            CaseRecord::new(slice, &source, &Pin::inline("r/m"), "a")
                .kind("k")
                .group("g")
                .line()
        };
        let case = record("t/slice");
        let beside = format!("{}{}", aside.line(), record("t/aside"));

        shards(&dir, &format!("{}{case}{beside}", slice.line()), 1);
        let whole = exported(&dir, "t/slice").expect("a whole log exports");
        assert!(!whole.contains("coverage"), "{whole}");
        let apart = exported(&dir, "t/aside").expect("an apart slice exports");
        let read = Inventory::parse(&apart).expect("the export reads back");
        assert_eq!(read.coverage(), Coverage::Unreconciled, "{apart}");
        assert_eq!(read.cases().count(), 1);
        assert!(succeeded(
            run(Path::new("."), &dir, &Action::Export("t/aside".to_owned()))
                .expect("the apart export runs")
        ));

        shards(&dir, &format!("{}{beside}", slice.line()), 1);
        assert_eq!(
            exported(&dir, "t/slice"),
            None,
            "a log that lost a reported case is refused"
        );

        shards(
            &dir,
            &format!("{}{case}{SLICE_MARKER}only-one-field\n", slice.line()),
            1,
        );
        assert_eq!(
            exported(&dir, "t/slice"),
            None,
            "a malformed record is refused"
        );

        remove(&dir);
    }

    /// A case record in a row's log whose slice no row announces for its own
    /// row is counted nowhere, so it is a finding naming the case. A case whose
    /// slice another row announces is that row's to count and stays silent.
    #[test]
    fn a_case_whose_slice_no_row_announces_is_a_finding() {
        let dir = results_dir("unannounced");
        let slice = SliceRecord::rust("t/slice", "Row", "case", "group", RowUnit::Case, "e1");
        let other = SliceRecord::rust("t/other", "Other", "case", "group", RowUnit::Case, "e1");
        let source = Source {
            origin: "o",
            root: "r",
            revision: "first-party",
            profile: "p",
        };
        let record = |slice: &str, id: &str| {
            CaseRecord::new(slice, &source, &Pin::inline("r/m"), id)
                .kind("k")
                .group("g")
                .line()
        };
        let findings_for = |stray: &str| {
            shards(
                &dir,
                &format!("{}{}{stray}", slice.line(), record("t/slice", "a")),
                1,
            );
            let second = SHARDS[1];
            let other_log = format!("{}{}", other.line(), record("t/other", "b"));
            shard_file(&dir, second, second, &row(1, "Other", 1, &other_log));
            let rows = super::read_rows(&dir).expect("a whole run reads");
            let mut findings = Vec::new();
            super::gather(&rows, Path::new("."), &mut findings);
            findings
        };

        let silent = findings_for(&record("t/other", "b"));
        assert_eq!(silent, Vec::<String>::new());

        let dropped = findings_for(&record("t/nowhere", "c"));
        assert_eq!(dropped.len(), 1, "{dropped:?}");
        assert!(
            dropped[0].contains("case c") && dropped[0].contains("t/nowhere"),
            "{dropped:?}"
        );

        remove(&dir);
    }

    /// `--write` checks the document's generated-block markers before it
    /// writes anything: a document without them is refused and the inventory
    /// is not written beside it; with them, both files are written.
    #[test]
    fn write_refuses_a_document_without_markers_before_writing_the_inventory() {
        let dir = results_dir("write");
        let root = results_dir("write-root");
        let docs = root.join("docs");
        std::fs::create_dir_all(&docs).expect("make the document directory");
        let slice = SliceRecord::rust("t/slice", "Row", "case", "group", RowUnit::Case, "e1");
        shards(&dir, &slice.line(), 0);
        let inventory = root.join(super::INVENTORY);
        let document = root.join(super::DOCUMENT);

        std::fs::write(&document, "no generated block\n").expect("write the document");
        let error = run(&root, &dir, &Action::Write).expect_err("a document without markers");
        assert!(error.contains("marker"), "{error}");
        assert!(!inventory.exists(), "the inventory is not written");

        std::fs::write(&document, format!("{}\n{}\n", super::BEGIN, super::END))
            .expect("write the document");
        assert!(succeeded(
            run(&root, &dir, &Action::Write).expect("a document with markers")
        ));
        assert!(inventory.exists(), "the inventory is written");
        assert!(
            std::fs::read_to_string(&document)
                .expect("read the document")
                .contains("Counts by slice"),
            "the release table is written"
        );

        for file in [
            inventory,
            document,
            root.join(super::OUTPUT).join("cases.tsv"),
            root.join(super::OUTPUT).join("release.md"),
        ] {
            std::fs::remove_file(file).expect("remove a written file");
        }
        for directory in [root.join(super::OUTPUT), root.join("target"), docs, root] {
            std::fs::remove_dir(directory).expect("remove a directory");
        }
        remove(&dir);
    }

    /// A results directory is one whole matrix run: a missing shard, a stray
    /// file, a file recording another shard and a gap or repeat in the row
    /// indices are refused by name; the complete set reads, including a second
    /// shard whose row takes the next index.
    #[test]
    fn a_partial_or_mixed_results_directory_is_refused() {
        let dir = results_dir("complete");
        let slice = SliceRecord::rust("t/slice", "Row", "case", "group", RowUnit::Case, "e1");
        let action = Action::Export("t/slice".to_owned());
        let root = Path::new(".");

        shards(&dir, &slice.line(), 0);
        assert!(succeeded(
            run(root, &dir, &action).expect("a whole run reads")
        ));

        let second = SHARDS[1];
        let other = SliceRecord::rust("t/other", "Other", "case", "group", RowUnit::Case, "e1");
        shard_file(&dir, second, second, &row(1, "Other", 0, &other.line()));
        assert!(succeeded(
            run(root, &dir, &action).expect("the next index in another shard reads")
        ));

        shard_file(&dir, second, SHARDS[0], &row(1, "Other", 0, &other.line()));
        let error = run(root, &dir, &action).expect_err("a mislabelled shard file is refused");
        assert!(
            error.contains(&format!("{second}.json")) && error.contains("records shard"),
            "{error}"
        );

        for index in [0, 2] {
            shard_file(&dir, second, second, &row(index, "Other", 0, &other.line()));
            let error =
                run(root, &dir, &action).expect_err("a repeated or skipped index is refused");
            assert!(error.contains("gap or a repeat"), "index {index}: {error}");
        }
        shards(&dir, &slice.line(), 0);

        let stray = dir.join("older.json");
        std::fs::write(&stray, "{}").expect("write a stray file");
        let error = run(root, &dir, &action).expect_err("a stray file is refused");
        assert!(error.contains("older.json"), "{error}");
        std::fs::remove_file(&stray).expect("remove the stray file");

        let last = dir.join(format!("{}.json", SHARDS[3]));
        std::fs::remove_file(&last).expect("remove one shard file");
        let error = run(root, &dir, &action).expect_err("a missing shard is refused");
        assert!(error.contains(SHARDS[3]), "{error}");

        shards(&dir, &slice.line(), 0);
        remove(&dir);
    }
}
