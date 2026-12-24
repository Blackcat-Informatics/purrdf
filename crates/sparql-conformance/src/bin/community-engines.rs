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
//!   `evidence.json` and `run.json`.
//! * `community-engines replay-shacl WORKSPACE ENGINE_DIRECTORY NEW_OUTPUT_DIRECTORY`
//!   replays the committed SHACL 2017 W3C case inventory through each engine.
//! * `community-engines replay-rdfc WORKSPACE PEER_DIRECTORY NEW_OUTPUT_DIRECTORY`
//!   saves the peer's canonical bytes and fails on any difference from the W3C files.
//! * `community-engines replay-interchange CAPTURE_DIRECTORY NEW_OUTPUT_DIRECTORY`
//!   verifies the sent bytes and grades captured dataset and query responses.
//!
//! A `run` first drives each adapter with the written integers `"01"` and `"1"`
//! and refuses an adapter that answers them as one value, before it reads the
//! corpus.
//!
//! The community corpus lane records disagreements as evidence. Its exit
//! status is nonzero only when acquisition or a run cannot complete, or when the
//! triage ledger misses a disagreement or names one that did not occur.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use purrdf_conformance_kit::outcome::{AssertorDescription, DescriptionTerm, to_earl};
use purrdf_iri::vocab::{earl, rdfs};
use purrdf_lex::json::{self, Value, record::ToJson};
use purrdf_sparql_conformance::community::{Corpus, earl_report};
use purrdf_sparql_conformance::engines::{self, Engine, EngineError, Engines, Triage};
use purrdf_testkit::vectors::sha256_hex;

#[path = "community-engines/interchange.rs"]
mod interchange;
#[path = "community-engines/rdfc_replay.rs"]
mod rdfc_replay;
#[path = "community-engines/shacl_replay.rs"]
mod shacl_replay;

const ASSERTED_BY: &str = "http://example.org/community/runner/community-engines";
const SUBJECT: &str = "http://example.org/community/subject/";

/// Writes `bytes` to `path`, and names the path in the error.
///
/// The helper-census tool keeps its own copy of this one-line write: neither
/// crate depends on the other, so no shared home serves both.
fn write(path: &Path, bytes: &[u8]) -> Result<(), String> {
    std::fs::write(path, bytes).map_err(|error| format!("{}: {error}", path.display()))
}

fn read(path: &Path) -> Result<Vec<u8>, String> {
    std::fs::read(path).map_err(|error| format!("{}: {error}", path.display()))
}

const ARTIFACT_BYTES: usize = 1 << 20;

fn io_at(path: &Path, source: std::io::Error) -> EngineError {
    EngineError::Io {
        context: path.display().to_string(),
        source,
    }
}

fn canonical_path(path: &Path) -> Result<PathBuf, EngineError> {
    path.canonicalize().map_err(|source| io_at(path, source))
}

// Retain a readable prefix and the identity of the complete diagnostic.
fn retain_evidence(text: String, limit: usize) -> String {
    if text.len() <= limit {
        return text;
    }
    let prefix = &text[..text.floor_char_boundary(limit)];
    format!(
        "{prefix}… [truncated, SHA-256 {}]",
        sha256_hex(text.as_bytes())
    )
}

fn check_artifact_size(path: &Path, size: usize) -> Result<(), EngineError> {
    if size > ARTIFACT_BYTES {
        return Err(io_at(
            path,
            std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!("artifact exceeds the replay publication limit of {ARTIFACT_BYTES} bytes"),
            ),
        ));
    }
    Ok(())
}

fn write_artifact(path: &Path, bytes: &[u8]) -> Result<(), EngineError> {
    check_artifact_size(path, bytes.len())?;
    std::fs::File::create_new(path)
        .and_then(|mut file| file.write_all(bytes))
        .map_err(|source| io_at(path, source))
}

fn native_slice(workspace: &Path, slice: &str) -> Result<purrdf_testkit::cases::Inventory, String> {
    let path = workspace.join("docs/conformance-cases.tsv");
    let input =
        std::fs::read_to_string(&path).map_err(|error| format!("{}: {error}", path.display()))?;
    purrdf_testkit::cases::Inventory::parse(&input)
        .and_then(|inventory| inventory.export(slice))
        .map_err(|error| error.to_string())
}

/// What every engine's run shares.
struct Shared<'a> {
    corpus: &'a Corpus,
    triage: &'a Triage,
    identity: &'a Value,
    corpus_sha256: &'a str,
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
        identity,
        corpus_sha256,
        output,
    } = *shared;
    let directory = output.join(engine.name.as_str());
    std::fs::create_dir(&directory).map_err(|error| format!("{}: {error}", directory.display()))?;
    let (totals, executions, evidence) = corpus.run_external(engine, control)?;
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
    write(
        &directory.join("evidence.json"),
        json::write_pretty(&Value::array(evidence.iter().map(|found| {
            Value::object([
                ("case", Value::from(found.case.as_str())),
                ("profile", Value::from(found.profile.as_str())),
                ("digest", Value::from(found.digest.as_str())),
                ("difference", Value::from(found.difference.as_str())),
            ])
        })))
        .as_bytes(),
    )?;
    if let Err(error) = triage.assign(engine.name.as_str(), &found) {
        return Ok((scoreboard, Some(error.to_string())));
    }
    write(
        &directory.join("run.json"),
        json::write_pretty(&Value::object([
            ("engine", Value::from(engine.name.as_str())),
            ("label", Value::from(engine.label.as_str())),
            ("corpusSha256", Value::from(corpus_sha256)),
            ("identity", identity.clone()),
        ]))
        .as_bytes(),
    )?;
    Ok((scoreboard, None))
}

fn run(corpus: &Path, engine_directory: &Path, triage: &Path, output: &Path) -> Result<(), String> {
    let engines = Engines::load(engine_directory).map_err(|error| error.to_string())?;
    engines
        .verify(engine_directory)
        .map_err(|error| error.to_string())?;
    let triage = Triage::parse(&read(triage)?).map_err(|error| error.to_string())?;
    triage
        .require_runs(engines.engines.iter().map(|engine| engine.name.as_str()))
        .map_err(|error| error.to_string())?;
    let identity = json::read_slice(
        &read(&engine_directory.join("identity.json"))?,
        json::Limits::DEFAULT,
    )
    .map_err(|error| error.to_string())?;
    std::fs::create_dir(output).map_err(|error| format!("{}: {error}", output.display()))?;
    for engine in &engines.engines {
        engines::probe_lexical_forms(engine, output).map_err(|error| error.to_string())?;
    }
    let corpus = Corpus::acquire(corpus)?;
    let corpus_sha256 = corpus.identity_sha256()?;
    let mut control =
        purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None);
    let shared = Shared {
        corpus: &corpus,
        triage: &triage,
        identity: &identity,
        corpus_sha256: &corpus_sha256,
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
        (Some("replay-shacl"), [workspace, engine_directory, output]) => {
            shacl_replay::run(workspace, engine_directory, output)
        }
        (Some("replay-rdfc"), [workspace, engine_directory, output]) => {
            rdfc_replay::run(workspace, engine_directory, output)
        }
        (Some("replay-interchange"), [directory, output]) => {
            interchange::run(directory, output).map_err(|error| error.to_string())
        }
        _ => {
            eprintln!(
                "usage: community-engines acquire PIN_DIRECTORY NEW_ENGINE_DIRECTORY\n       \
                 community-engines run CORPUS ENGINE_DIRECTORY TRIAGE_FILE NEW_OUTPUT_DIRECTORY\n       \
                 community-engines replay-shacl WORKSPACE ENGINE_DIRECTORY NEW_OUTPUT_DIRECTORY\n       \
                 community-engines replay-rdfc WORKSPACE PEER_DIRECTORY NEW_OUTPUT_DIRECTORY\n       \
                 community-engines replay-interchange CAPTURE_DIRECTORY NEW_OUTPUT_DIRECTORY"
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
