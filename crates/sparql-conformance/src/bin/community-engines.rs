// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Run the community corpus through independent engines and retain the evidence.
//!
//! Usage:
//!
//! * `community-engines acquire PIN_DIRECTORY NEW_ENGINE_DIRECTORY` fetches the
//!   pinned engines by digest into a new directory.
//! * `community-engines run CORPUS ENGINE_DIRECTORY TRIAGE_FILE NEW_OUTPUT_DIRECTORY`
//!   runs every applicable case and profile through each acquired engine. Each
//!   engine gets a subdirectory with `records.json`, `earl.nt`, `scoreboard.txt`,
//!   `disagreements.json` and `run.json`.
//!
//! The lane is report-only: a disagreement is evidence, not a failure. The exit
//! status is nonzero only when acquisition or a run cannot complete, or when the
//! triage ledger misses a disagreement or names one that did not occur.

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use purrdf_conformance_kit::outcome::{AssertorDescription, DescriptionTerm, OutcomeKind, to_earl};
use purrdf_iri::vocab::{earl, rdfs};
use purrdf_lex::json::{self, Value, record::ToJson};
use purrdf_sparql_conformance::community::{Corpus, Execution, earl_report};
use purrdf_sparql_conformance::engines::{self, Engine, Engines, Triage, sha256_file};

const ASSERTED_BY: &str = "http://example.org/community/runner/community-engines";
const SUBJECT: &str = "http://example.org/community/subject/";

fn write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    std::fs::write(path, bytes).map_err(|error| format!("{}: {error}", path.display()))
}

fn read(path: &Path) -> Result<Vec<u8>, String> {
    std::fs::read(path).map_err(|error| format!("{}: {error}", path.display()))
}

/// What every engine's run shares.
struct Shared<'a> {
    corpus: &'a Corpus,
    triage: &'a Triage,
    native: &'a [Execution],
    identity: &'a Value,
    catalog_sha256: &'a str,
    output: &'a Path,
}

#[allow(clippy::too_many_lines, reason = "one linear evidence pipeline")]
fn run_engine(
    shared: &Shared<'_>,
    engine: &Engine,
    control: &mut purrdf_core::CanonicalizationControl<'_>,
) -> Result<(String, Option<String>), String> {
    let Shared {
        corpus,
        triage,
        native,
        identity,
        catalog_sha256,
        output,
    } = *shared;
    let directory = output.join(engine.name.as_str());
    std::fs::create_dir(&directory).map_err(|error| format!("{}: {error}", directory.display()))?;
    let (totals, executions) = corpus.run_external(engine, control)?;
    let records: Vec<_> = executions
        .iter()
        .flat_map(|execution| execution.records.iter().cloned())
        .collect();
    write(
        &directory.join("records.json"),
        json::write_pretty(&Value::array(records.iter().map(ToJson::to_json))).as_bytes(),
    )?;
    let report = earl_report(
        &records,
        &format!("{SUBJECT}{}", engine.name.as_str()),
        AssertorDescription::new(ASSERTED_BY, vec![earl::ASSERTOR.to_owned()], Vec::new()),
        |profile, surface| {
            vec![(
                rdfs::LABEL.to_owned(),
                DescriptionTerm::Text(format!(
                    "{}, profile {profile}, surface {surface}",
                    engine.label
                )),
            )]
        },
    )
    .map_err(|error| error.to_string())?;
    let dataset = to_earl(&report).map_err(|error| error.to_string())?;
    write(
        &directory.join("earl.nt"),
        &purrdf::serialize_dataset(
            dataset.as_ref(),
            "application/n-triples",
            purrdf::SerializeGraph::Dataset,
        )
        .map_err(|error| error.to_string())?,
    )?;
    let found = engines::disagreements(engine.name.as_str(), &records);
    let scoreboard = totals.lane_lines(&format!("ENGINE {}", engine.name));
    write(&directory.join("scoreboard.txt"), scoreboard.as_bytes())?;
    let assigned = match triage.assign(engine.name.as_str(), &found) {
        Ok(assigned) => assigned,
        Err(error) => return Ok((scoreboard, Some(error.to_string()))),
    };
    let rows = assigned.iter().map(|(key, entry)| {
        let observed = executions
            .iter()
            .find(|execution| execution.case == key.case && execution.profile == key.profile)
            .and_then(|execution| execution.records.first())
            .map_or(OutcomeKind::Unexecuted, |record| record.observed.kind);
        let native_passed = native
            .iter()
            .find(|execution| execution.case == key.case && execution.profile == key.profile)
            .is_some_and(Execution::passed);
        Value::object([
            ("case", Value::from(key.case.as_str())),
            ("profile", Value::from(key.profile.as_str())),
            ("observed", Value::from(format!("{observed:?}").as_str())),
            ("purrdfPassed", Value::from(native_passed)),
            ("classification", Value::from(entry.classification.token())),
            ("clause", Value::from(entry.clause.as_str())),
            ("rationale", Value::from(entry.rationale.as_str())),
        ])
    });
    write(
        &directory.join("disagreements.json"),
        json::write_pretty(&Value::array(rows)).as_bytes(),
    )?;
    let scoreboard = totals.lane_lines(&format!("ENGINE {}", engine.name.as_str()));
    write(&directory.join("scoreboard.txt"), scoreboard.as_bytes())?;
    write(
        &directory.join("run.json"),
        json::write_pretty(&Value::object([
            ("engine", Value::from(engine.name.as_str())),
            ("label", Value::from(engine.label.as_str())),
            ("corpusCatalogSha256", Value::from(catalog_sha256)),
            ("identity", identity.clone()),
        ]))
        .as_bytes(),
    )?;
    Ok((scoreboard, None))
}

fn run(corpus: &Path, engine_directory: &Path, triage: &Path, output: &Path) -> Result<(), String> {
    let engines = Engines::load(engine_directory).map_err(|error| error.to_string())?;
    let triage = Triage::parse(&read(triage)?).map_err(|error| error.to_string())?;
    let identity = json::read_slice(
        &read(&engine_directory.join("identity.json"))?,
        json::Limits::DEFAULT,
    )
    .map_err(|error| error.to_string())?;
    let catalog_sha256 =
        sha256_file(&corpus.join("catalog.json")).map_err(|error| error.to_string())?;
    let corpus = Corpus::acquire(corpus)?;
    std::fs::create_dir(output).map_err(|error| format!("{}: {error}", output.display()))?;
    let mut control =
        purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None);
    let (_, native) = corpus.run(&mut control)?;
    let shared = Shared {
        corpus: &corpus,
        triage: &triage,
        native: &native,
        identity: &identity,
        catalog_sha256: &catalog_sha256,
        output,
    };
    let mut refused = Vec::new();
    for engine in &engines.engines {
        let (scoreboard, unresolved) = run_engine(&shared, engine, &mut control)?;
        print!("{scoreboard}");
        refused.extend(unresolved);
    }
    if refused.is_empty() {
        Ok(())
    } else {
        Err(refused.join("\n"))
    }
}

fn main() -> ExitCode {
    let arguments: Vec<_> = std::env::args_os().skip(1).collect();
    let paths: Vec<PathBuf> = arguments.iter().skip(1).map(PathBuf::from).collect();
    let outcome = match (
        arguments.first().and_then(|word| word.to_str()),
        paths.as_slice(),
    ) {
        (Some("acquire"), [pins, destination]) => engines::acquire(pins, destination)
            .map(|_| ())
            .map_err(|error| error.to_string()),
        (Some("run"), [corpus, engine_directory, triage, output]) => {
            run(corpus, engine_directory, triage, output)
        }
        _ => {
            eprintln!(
                "usage: community-engines acquire PIN_DIRECTORY NEW_ENGINE_DIRECTORY\n       \
                 community-engines run CORPUS ENGINE_DIRECTORY TRIAGE_FILE NEW_OUTPUT_DIRECTORY"
            );
            return ExitCode::from(2);
        }
    };
    match outcome {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("community-engines: {error}");
            ExitCode::from(2)
        }
    }
}
