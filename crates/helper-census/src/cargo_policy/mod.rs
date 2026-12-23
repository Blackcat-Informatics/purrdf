// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! `--cargo-policy`: the Cargo graph, manifest and build-policy checks.
//!
//! Each check is selectable by name, and naming none runs them all through
//! one [`evidence::Evidence`] owner, so an input two checks share (the root
//! graph, the no-dependency member list, a committed TOML file, the git
//! listing) is acquired and parsed once. The checks:
//!
//! * `toolchain`: the floating-nightly pin and every workflow's install step;
//! * `build-profiles`: the effective profile of every gate unit;
//! * `banned-deps`: the replaced packages on every lock and manifest edge, and
//!   the dependency ledger's rows, metrics and census verdicts;
//! * `ledger-complete`: presence and census verdicts only;
//! * `layers` and `ring-fence`: the declared crate graph and the kernel
//!   ring-fence;
//! * `test-shards`: the CI test partition.
//!
//! The commands `update-metrics`, `report`, `home-for CRATE…`, `integration-order CRATE…` and
//! `shared-helper-evidence` run alone.

mod bans;
mod evidence;
mod graph;
mod homes;
mod layers;
mod ledger;
mod profiles;
mod shards;
mod toolchain;

use std::path::PathBuf;
use std::process::ExitCode;
use std::rc::Rc;

use purrdf_glob::{CompiledGlob, Mode};
use purrdf_lex::json::{self, Value};

use evidence::{Error, Evidence};

/// What one check found.
pub(crate) struct Outcome {
    failures: Vec<String>,
    report: String,
}

impl Outcome {
    fn passed(report: String) -> Self {
        Self {
            failures: Vec::new(),
            report,
        }
    }

    const fn failed(failures: Vec<String>) -> Self {
        Self {
            failures,
            report: String::new(),
        }
    }
}

/// One `*`, `?` and `[…]` pattern over a single name.
pub(crate) struct Glob(CompiledGlob);

impl Glob {
    fn new(pattern: &str) -> Result<Self, Error> {
        CompiledGlob::compile(pattern, Mode::Text)
            .map(Self)
            .map_err(|cause| Error::Invariant(format!("glob {pattern}: {cause}")))
    }

    fn matches(&self, name: &str) -> Result<bool, Error> {
        self.0
            .match_literal(name, u64::MAX)
            .map(|report| report.matched)
            .map_err(|cause| Error::Invariant(format!("glob match of {name}: {cause}")))
    }
}

/// A selectable check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Check {
    Toolchain,
    BuildProfiles,
    BannedDeps,
    LedgerComplete,
    Layers,
    RingFence,
    TestShards,
}

impl Check {
    /// Every check, in the order the grouped run uses. `ledger-complete` is
    /// a subset of `banned-deps` and runs only when named.
    const GROUPED: [Self; 6] = [
        Self::Toolchain,
        Self::BuildProfiles,
        Self::BannedDeps,
        Self::Layers,
        Self::RingFence,
        Self::TestShards,
    ];

    fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "toolchain" => Self::Toolchain,
            "build-profiles" => Self::BuildProfiles,
            "banned-deps" => Self::BannedDeps,
            "ledger-complete" => Self::LedgerComplete,
            "layers" => Self::Layers,
            "ring-fence" => Self::RingFence,
            "test-shards" => Self::TestShards,
            _ => return None,
        })
    }

    const fn name(self) -> &'static str {
        match self {
            Self::Toolchain => "toolchain",
            Self::BuildProfiles => "build-profiles",
            Self::BannedDeps => "banned-deps",
            Self::LedgerComplete => "ledger-complete",
            Self::Layers => "layers",
            Self::RingFence => "ring-fence",
            Self::TestShards => "test-shards",
        }
    }

    fn run(self, evidence: &mut Evidence) -> Result<Outcome, Error> {
        match self {
            Self::Toolchain => toolchain::check(evidence),
            Self::BuildProfiles => profiles::check(evidence),
            Self::BannedDeps => banned_deps(evidence),
            Self::LedgerComplete => ledger::complete(evidence),
            Self::Layers => layers::check(evidence),
            Self::RingFence => layers::check_ring_fence(evidence),
            Self::TestShards => shards::check(evidence),
        }
    }
}

/// The ban on every lock and manifest edge, and the full ledger verdict.
fn banned_deps(evidence: &mut Evidence) -> Result<Outcome, Error> {
    let locks = ledger::lockfiles(evidence)?;
    if !locks.iter().any(|lock| lock == "Cargo.lock") {
        return Ok(Outcome::failed(vec![
            "FAIL: no committed root Cargo.lock found; the any-edge ban has nothing to read, which \
             is a broken gate rather than a clean workspace"
                .to_owned(),
        ]));
    }
    let facts = ledger::collect(evidence)?;
    let mut failures = Vec::new();
    for lock in &locks {
        let text = if lock == bans::FUZZ_LOCK {
            // The receipt compares against the file as it is now.
            Rc::from(evidence.fresh_text(lock)?)
        } else {
            evidence.text(lock)?
        };
        let parsed = evidence.toml(lock)?;
        failures.extend(bans::lock_failures(
            lock,
            &text,
            &parsed,
            facts.fuzz_lock.as_deref(),
        ));
    }
    let (manifest_failures, scanned) = bans::manifest_failures(evidence)?;
    failures.extend(manifest_failures);
    failures.extend(bans::coverage_failures(evidence, &scanned)?);
    failures.extend(bans::lock_coverage_failures(evidence, &locks)?);
    let (ledger_failures, rows) = ledger::failures(evidence, &facts)?;
    failures.extend(ledger_failures);
    if !failures.is_empty() {
        return Ok(Outcome::failed(failures));
    }
    Ok(Outcome::passed(format!(
        "banned-deps: none of the {} replaced dependencies re-entered the workspace ({} locks, {} \
         manifests); all {rows} external packages are in dependency-ledger.toml with current \
         metrics and census verdicts",
        bans::BANNED.len(),
        locks.len(),
        scanned.len()
    )))
}

/// The banned names and bench targets the shared helper policy
/// holds the helpers ledger's `replaces_external` and `bench` claims to.
fn shared_helper_evidence(evidence: &mut Evidence) -> Result<String, Error> {
    let (benches, banned) = bench_and_bans(evidence)?;
    Ok(json::write_compact(&Value::object([
        ("banned", Value::from(banned)),
        ("benches", Value::from(benches)),
    ])))
}

pub(crate) fn job_evidence(
    root: &std::path::Path,
) -> Result<(Vec<String>, Vec<&'static str>), String> {
    Evidence::new(root)
        .and_then(|mut evidence| bench_and_bans(&mut evidence))
        .map_err(|e| e.to_string())
}

fn bench_and_bans(evidence: &mut Evidence) -> Result<(Vec<String>, Vec<&'static str>), Error> {
    let metadata = evidence.metadata("Cargo.toml", false, None)?;
    let benches: Vec<String> = metadata
        .packages
        .iter()
        .filter(|package| metadata.workspace_members.contains(&package.id))
        .flat_map(|package| {
            package
                .targets
                .iter()
                .filter(|target| target.kinds.iter().any(|kind| kind == "bench"))
                .map(move |target| format!("{}:{}", package.name, target.name))
        })
        .collect();
    let banned: Vec<&str> = bans::BANNED.iter().map(|(name, _)| *name).collect();
    Ok((benches, banned))
}

/// What the arguments select.
enum Selection {
    Checks(Vec<Check>),
    UpdateMetrics,
    Report,
    HomeFor(Vec<String>),
    IntegrationOrder(Vec<String>),
    SharedHelperEvidence,
}

const USAGE: &str = "usage: helper-census [--root DIR] --cargo-policy \
[CHECK ... | update-metrics | report | home-for CRATE ... | integration-order CRATE ... | shared-helper-evidence]
checks: toolchain build-profiles banned-deps ledger-complete layers ring-fence test-shards
(no CHECK runs every check except ledger-complete, which banned-deps contains)";

fn parse(arguments: &[String]) -> Result<(Option<PathBuf>, Selection), String> {
    let mut root = None;
    let mut words = Vec::new();
    let mut rest = arguments.iter();
    while let Some(argument) = rest.next() {
        match argument.as_str() {
            "--cargo-policy" => {}
            "--root" => {
                root = Some(PathBuf::from(
                    rest.next().ok_or("--root needs a directory")?,
                ));
            }
            other => words.push(other.to_owned()),
        }
    }
    let selection = match words.first().map(String::as_str) {
        None => Selection::Checks(Check::GROUPED.to_vec()),
        Some("home-for") if words.len() > 1 => Selection::HomeFor(words[1..].to_vec()),
        Some("home-for") => return Err("home-for needs at least one crate".to_owned()),
        Some("integration-order") if words.len() > 1 => {
            Selection::IntegrationOrder(words[1..].to_vec())
        }
        Some("integration-order") => {
            return Err("integration-order needs at least one crate".to_owned());
        }
        Some(command @ ("update-metrics" | "report" | "shared-helper-evidence")) => {
            if words.len() != 1 {
                return Err(format!("{command} runs alone"));
            }
            match command {
                "update-metrics" => Selection::UpdateMetrics,
                "report" => Selection::Report,
                _ => Selection::SharedHelperEvidence,
            }
        }
        Some(_) => {
            let mut checks = Vec::new();
            for word in &words {
                let check = Check::parse(word).ok_or_else(|| format!("unknown check `{word}`"))?;
                if !checks.contains(&check) {
                    checks.push(check);
                }
            }
            Selection::Checks(checks)
        }
    };
    Ok((root, selection))
}

fn print_outcome(name: &str, outcome: Result<Outcome, Error>) -> bool {
    match outcome {
        Ok(outcome) if outcome.failures.is_empty() => {
            println!("OK: {}", outcome.report);
            true
        }
        Ok(outcome) => {
            eprintln!("cargo-policy {name} failed:");
            for failure in &outcome.failures {
                eprintln!("{failure}");
            }
            false
        }
        Err(error) => {
            eprintln!("cargo-policy {name}: {error}");
            false
        }
    }
}

/// Run the selected checks or command and report the evidence work.
pub(crate) fn run(arguments: &[String]) -> ExitCode {
    let (root, selection) = match parse(arguments) {
        Ok(parsed) => parsed,
        Err(error) => {
            eprintln!("helper-census --cargo-policy: {error}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let root = root.unwrap_or_else(|| purrdf_testkit::paths::workspace_root!());
    let mut evidence = match Evidence::new(&root) {
        Ok(evidence) => evidence,
        Err(error) => {
            eprintln!("helper-census --cargo-policy: {error}");
            return ExitCode::FAILURE;
        }
    };
    let passed = match selection {
        Selection::Checks(checks) => {
            let mut passed = true;
            for check in checks {
                passed &= print_outcome(check.name(), check.run(&mut evidence));
            }
            passed
        }
        Selection::UpdateMetrics => {
            print_outcome("update-metrics", ledger::update_metrics(&mut evidence))
        }
        Selection::Report => print_outcome("report", ledger::report(&mut evidence)),
        Selection::HomeFor(callers) => match layers::load(&mut evidence) {
            Ok(Ok(layers)) => match layers::home_for(&layers, &callers) {
                Ok(homes) => {
                    for home in homes {
                        println!("{home}");
                    }
                    true
                }
                Err(error) => {
                    eprintln!("FAIL: {error}");
                    false
                }
            },
            Ok(Err(failure)) => {
                eprintln!("{failure}");
                false
            }
            Err(error) => {
                eprintln!("cargo-policy home-for: {error}");
                false
            }
        },
        Selection::IntegrationOrder(changed) => match evidence
            .metadata("Cargo.toml", false, None)
            .and_then(|metadata| shards::integration_order(&metadata, &changed))
        {
            Ok(order) => {
                println!("{}", order.join(" "));
                true
            }
            Err(error) => {
                eprintln!("cargo-policy integration-order: {error}");
                false
            }
        },
        Selection::SharedHelperEvidence => match shared_helper_evidence(&mut evidence) {
            Ok(document) => {
                println!("{document}");
                true
            }
            Err(error) => {
                eprintln!("cargo-policy shared-helper-evidence: {error}");
                false
            }
        },
    };
    eprintln!("cargo-policy {}", evidence.counts());
    if passed {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

/// Parse a self-test fixture. A fixture that does not parse would otherwise
/// become an empty table and let a refusal case pass without testing anything,
/// so it stops the self-test.
///
/// # Panics
///
/// When `text` is not valid TOML.
#[allow(
    clippy::panic,
    reason = "a malformed self-test fixture must fail the gate, not pass it"
)]
pub(super) fn fixture_toml(text: &str) -> evidence::TomlTable {
    crate::toml::parse(text).unwrap_or_else(|error| {
        panic!(
            "self-test fixture is not valid TOML at line {}: {}\n{text}",
            error.line, error.message
        )
    })
}

/// Every seeded fixture case of the Cargo policy checks.
pub(crate) fn self_test_cases() -> Vec<(&'static str, bool)> {
    let mut cases = toolchain::self_test_cases();
    cases.extend(shards::self_test_cases());
    cases.extend(profiles::self_test_cases());
    cases.extend(layers::self_test_cases());
    cases.extend(bans::self_test_cases());
    cases.extend(homes::self_test_cases());
    cases.extend(ledger::self_test_cases());
    cases
}

#[cfg(test)]
mod tests {
    use super::fixture_toml;

    /// A malformed fixture stops the self-test; a well-formed neighbour parses.
    #[test]
    fn a_malformed_self_test_fixture_fails_instead_of_becoming_empty() {
        assert!(fixture_toml("[a]\nb = 1\n").contains_key("a"));
        let refused = std::panic::catch_unwind(|| fixture_toml("[a\nb = = 1\n"));
        assert!(refused.is_err());
    }
}
