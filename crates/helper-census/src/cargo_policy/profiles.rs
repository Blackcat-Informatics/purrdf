// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Build profiles: the gate compiles every unit at `opt-level = 3` with debug
//! assertions and overflow checks on, and no unit carries debug information.
//!
//! The check reads the profile Cargo resolved for every unit of the two
//! invocations the gates make, `cargo test --workspace` and
//! `cargo build --workspace`, through `--unit-graph`. It does not read the
//! manifest: `$CARGO_HOME/config.toml`, every `.cargo/config.toml` on the
//! upward walk (a home directory is on it), `CARGO_PROFILE_*` variables and
//! `--config` overrides can all outrank `Cargo.toml`, and only the resolved
//! value shows what the compiler was told. Strip settings are not asserted.
//! Debug information must resolve to none: Cargo links every integration test
//! under the selected profile, and DWARF in each of several hundred test
//! binaries multiplies the build directory. Symbol names survive without it.
//!
//! `run-custom-build` units execute build scripts and carry a synthetic
//! profile, so they are skipped; a build script's own compile unit is checked
//! like any other. `--unit-graph` is unstable, so a field it no longer has is
//! a named failure rather than a guess.

use std::collections::BTreeSet;

use purrdf_lex::json::Value;

use super::Outcome;
use super::evidence::{Error, Evidence, json_array, json_field, json_str};

const REQUIRED_OPT_LEVEL: &str = "3";
/// Resolved `debuginfo` values a unit may carry: Cargo writes no debug
/// information as the number `0`, or as `none`.
const ALLOWED_DEBUGINFO: [&str; 2] = ["0", "none"];
const INVOCATIONS: [&str; 2] = ["test", "build"];

fn short(package: &str) -> &str {
    package.rsplit_once('#').map_or(package, |(_, tail)| tail)
}

/// Every way `graph` breaks the profile contract, and its unit count.
fn audit(
    graph: &Value,
    members: &BTreeSet<String>,
    invocation: &str,
) -> Result<(Vec<String>, usize), Error> {
    let origin = format!("`cargo {invocation} --workspace --unit-graph`");
    let units = json_array(graph, "units", &origin, "")?;
    let mut findings = Vec::new();
    let mut seen = BTreeSet::new();
    for (index, unit) in units.iter().enumerate() {
        let at = format!("units[{index}].");
        let mode = json_str(unit, "mode", &origin, &at)?;
        let package = json_str(unit, "pkg_id", &origin, &at)?;
        seen.insert(package);
        if mode == "run-custom-build" {
            continue;
        }
        let profile = json_field(unit, "profile", &origin, &at)?;
        json_str(
            json_field(unit, "target", &origin, &at)?,
            "name",
            &origin,
            &format!("{at}target."),
        )?;
        let origin_kind = if members.contains(package) {
            "workspace member"
        } else {
            "dependency"
        };
        let label = format!("{} [{origin_kind}]", short(package));
        let profile_at = format!("{at}profile.");
        let opt = json_field(profile, "opt_level", &origin, &profile_at)?;
        let opt = opt.as_str().map_or_else(|| opt.to_string(), str::to_owned);
        if opt != REQUIRED_OPT_LEVEL {
            findings.push(format!(
                "{label}: opt-level {opt}, expected {REQUIRED_OPT_LEVEL}"
            ));
        }
        if json_field(profile, "debug_assertions", &origin, &profile_at)?.as_bool() != Some(true) {
            findings.push(format!("{label}: debug-assertions are OFF"));
        }
        if json_field(profile, "overflow_checks", &origin, &profile_at)?.as_bool() != Some(true) {
            findings.push(format!("{label}: overflow-checks are OFF"));
        }
        let debuginfo = json_field(profile, "debuginfo", &origin, &profile_at)?;
        let debuginfo = debuginfo
            .as_str()
            .map_or_else(|| debuginfo.to_string(), str::to_owned);
        if !ALLOWED_DEBUGINFO.contains(&debuginfo.as_str()) {
            findings.push(format!("{label}: debuginfo {debuginfo}, expected none"));
        }
    }
    for missing in members
        .iter()
        .filter(|member| !seen.contains(member.as_str()))
    {
        findings.push(format!(
            "{}: workspace member absent from the `cargo {invocation} --workspace` unit graph — \
             it is not being built at all",
            short(missing)
        ));
    }
    Ok((findings, units.len()))
}

/// Members first, duplicates collapsed, each group's tail counted.
fn summarize(findings: &[String]) -> Vec<String> {
    const LIMIT: usize = 25;
    let mut lines = Vec::new();
    for member_group in [true, false] {
        let mut seen = BTreeSet::new();
        let group: Vec<&String> = findings
            .iter()
            .filter(|finding| finding.contains("workspace member") == member_group)
            .filter(|finding| seen.insert(finding.as_str()))
            .collect();
        lines.extend(
            group
                .iter()
                .take(LIMIT)
                .map(|finding| format!("  {finding}")),
        );
        if group.len() > LIMIT {
            lines.push(format!(
                "  ... and {} more of the same kind",
                group.len() - LIMIT
            ));
        }
    }
    lines
}

/// Check the effective profile of every unit in both gate invocations.
pub(super) fn check(evidence: &mut Evidence) -> Result<Outcome, Error> {
    let members: BTreeSet<String> = evidence
        .no_deps()?
        .packages
        .iter()
        .map(|package| package.id.clone())
        .collect();
    let mut findings = Vec::new();
    let mut checked = 0;
    for invocation in INVOCATIONS {
        let graph = evidence.unit_graph(invocation)?;
        let (found, units) = audit(&graph, &members, invocation)?;
        findings.extend(found);
        checked += units;
    }
    if findings.is_empty() {
        return Ok(Outcome::passed(format!(
            "build-profiles: {checked} units across {} gate invocations build at opt-level \
             {REQUIRED_OPT_LEVEL} with debug-assertions and overflow-checks on and no debug \
             info ({} workspace members)",
            INVOCATIONS.len(),
            members.len()
        )));
    }
    let mut lines = vec![format!(
        "The gate is not being compiled the way it is supposed to be. Every unit must build at \
         opt-level {REQUIRED_OPT_LEVEL} with debug-assertions and overflow-checks ON and no debug \
         info:"
    )];
    lines.extend(summarize(&findings));
    lines.push(
        "These are the EFFECTIVE values Cargo resolved, not what Cargo.toml asks for. If \
         Cargo.toml already says the right thing, something is outranking it: a `[profile.*]` \
         table in $CARGO_HOME/config.toml or in any .cargo/config.toml on the walk up from this \
         workspace (your home directory is on that walk), a CARGO_PROFILE_* environment \
         variable, or a --config override."
            .to_owned(),
    );
    Ok(Outcome::failed(lines))
}

const MEMBER: &str = "path+file:///w/crates/shapes#purrdf-shapes@1.1.0";
const UMBRELLA: &str = "path+file:///w/crates/purrdf#1.1.0";
const DEPENDENCY: &str = "registry+https://github.com/rust-lang/crates.io-index#blake3@1.5.0";

struct Unit<'a> {
    package: &'a str,
    mode: &'a str,
    opt: &'a str,
    debug_assertions: bool,
    overflow_checks: bool,
    /// A number is written as a JSON number, anything else as a string.
    debuginfo: &'a str,
    target: &'a str,
}

const fn unit(package: &str) -> Unit<'_> {
    Unit {
        package,
        mode: "build",
        opt: REQUIRED_OPT_LEVEL,
        debug_assertions: true,
        overflow_checks: true,
        debuginfo: "0",
        target: "lib",
    }
}

fn graph(units: &[Unit<'_>]) -> Value {
    Value::object([(
        "units",
        units
            .iter()
            .map(|unit| {
                Value::object([
                    ("pkg_id", Value::from(unit.package)),
                    ("mode", Value::from(unit.mode)),
                    ("target", Value::object([("name", unit.target)])),
                    (
                        "profile",
                        Value::object([
                            ("opt_level", Value::from(unit.opt)),
                            ("debug_assertions", Value::from(unit.debug_assertions)),
                            ("overflow_checks", Value::from(unit.overflow_checks)),
                            (
                                "debuginfo",
                                unit.debuginfo
                                    .parse::<u64>()
                                    .map_or_else(|_| Value::from(unit.debuginfo), Value::from),
                            ),
                        ]),
                    ),
                ])
            })
            .collect::<Value>(),
    )])
}

/// Each rule in both directions, and schema drift as a named failure.
pub(super) fn self_test_cases() -> Vec<(&'static str, bool)> {
    let members: BTreeSet<String> = [MEMBER, UMBRELLA]
        .iter()
        .map(|id| (*id).to_owned())
        .collect();
    let findings =
        |units: &[Unit<'_>]| audit(&graph(units), &members, "test").map(|(found, _)| found);
    let refused = |units: &[Unit<'_>]| findings(units).is_ok_and(|found| !found.is_empty());
    let conforming = || [unit(MEMBER), unit(UMBRELLA), unit(DEPENDENCY)];
    let with = |extra: Unit<'static>| {
        let [a, b, c] = conforming();
        refused(&[a, b, c, extra])
    };
    let schema = |document: &str, missing: &str| {
        purrdf_lex::json::read(document).is_ok_and(|value| {
            matches!(audit(&value, &members, "test"), Err(error) if error.to_string().contains(missing))
        })
    };
    vec![
        (
            "build-profiles: the shipped configuration passes",
            findings(&conforming()).is_ok_and(|found| found.is_empty()),
        ),
        (
            "build-profiles: an unoptimized workspace member is caught",
            refused(&[
                Unit {
                    opt: "0",
                    ..unit(MEMBER)
                },
                unit(UMBRELLA),
                unit(DEPENDENCY),
            ]),
        ),
        (
            "build-profiles: an unoptimized dependency is caught",
            refused(&[
                unit(MEMBER),
                unit(UMBRELLA),
                Unit {
                    opt: "2",
                    ..unit(DEPENDENCY)
                },
            ]),
        ),
        (
            "build-profiles: the nameless umbrella package id reads as a member",
            findings(&[
                unit(MEMBER),
                Unit {
                    opt: "0",
                    ..unit(UMBRELLA)
                },
                unit(DEPENDENCY),
            ])
            .is_ok_and(|found| {
                found
                    .first()
                    .is_some_and(|first| first.contains("workspace member"))
            }),
        ),
        (
            "build-profiles: an unoptimized build-script compile unit is caught",
            with(Unit {
                opt: "0",
                target: "build-script-build",
                ..unit(DEPENDENCY)
            }),
        ),
        (
            "build-profiles: build-script and proc-macro compile units keep overflow checks",
            with(Unit {
                overflow_checks: false,
                target: "build-script-build",
                ..unit(DEPENDENCY)
            }) && with(Unit {
                overflow_checks: false,
                target: "proc-macro",
                ..unit(DEPENDENCY)
            }),
        ),
        (
            "build-profiles: runtime checks off on a member or a dependency are caught",
            refused(&[
                Unit {
                    debug_assertions: false,
                    ..unit(MEMBER)
                },
                unit(UMBRELLA),
                unit(DEPENDENCY),
            ]) && refused(&[
                Unit {
                    overflow_checks: false,
                    ..unit(MEMBER)
                },
                unit(UMBRELLA),
                unit(DEPENDENCY),
            ]) && refused(&[
                unit(MEMBER),
                unit(UMBRELLA),
                Unit {
                    debug_assertions: false,
                    ..unit(DEPENDENCY)
                },
            ]) && refused(&[
                unit(MEMBER),
                unit(UMBRELLA),
                Unit {
                    overflow_checks: false,
                    ..unit(DEPENDENCY)
                },
            ]),
        ),
        (
            "build-profiles: any debug info is caught, none passes",
            ["1", "2", "line-tables-only"].iter().all(|level| {
                refused(&[
                    Unit {
                        debuginfo: level,
                        ..unit(MEMBER)
                    },
                    unit(UMBRELLA),
                    unit(DEPENDENCY),
                ])
            }) && refused(&[
                unit(MEMBER),
                unit(UMBRELLA),
                Unit {
                    debuginfo: "2",
                    ..unit(DEPENDENCY)
                },
            ]) && findings(&[
                Unit {
                    debuginfo: "none",
                    ..unit(MEMBER)
                },
                unit(UMBRELLA),
                unit(DEPENDENCY),
            ])
            .is_ok_and(|found| found.is_empty()),
        ),
        (
            "build-profiles: a build-script execution unit is skipped, not refused",
            {
                let [a, b, c] = conforming();
                let run = Unit {
                    mode: "run-custom-build",
                    opt: "0",
                    overflow_checks: false,
                    ..unit(DEPENDENCY)
                };
                findings(&[a, b, c, run]).is_ok_and(|found| found.is_empty())
            },
        ),
        (
            "build-profiles: a workspace member missing from the graph is caught",
            refused(&[unit(MEMBER), unit(DEPENDENCY)]),
        ),
        (
            "build-profiles: unit-graph schema drift names the missing field",
            schema(r#"{"unit":[]}"#, "units")
                && schema(
                    r#"{"units":[{"mode":"build","target":{"name":"lib"}}]}"#,
                    "pkg_id",
                )
                && schema(
                    r#"{"units":[{"pkg_id":"d","mode":"build","target":{"name":"lib"}}]}"#,
                    "profile",
                )
                && schema(
                    r#"{"units":[{"pkg_id":"d","mode":"build","target":{"name":"lib"},"profile":{"debug_assertions":true,"overflow_checks":true}}]}"#,
                    "opt_level",
                )
                && schema(
                    r#"{"units":[{"pkg_id":"d","mode":"build","target":{"name":"lib"},"profile":{"opt_level":"3","debug_assertions":true,"overflow_checks":true}}]}"#,
                    "debuginfo",
                ),
        ),
    ]
}
