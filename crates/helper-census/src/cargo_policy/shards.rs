// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Test shards: CI partitions the workspace's test targets without changing
//! Cargo's feature unification, and the partition loses nothing.
//!
//! The Makefile's `test-shard` recipe runs every shard as a `--workspace`
//! command, the CI job runs every shard with `fail-fast: false`, the
//! integration patterns select each first character exactly once, and Cargo's
//! own target inventory holds no test-enabled bench or example the shards do
//! not run.

use std::cmp::Reverse;

use super::evidence::{BUILD, DEV, Error, Evidence, Metadata, NORMAL};
use super::graph::Graph;
use super::{Glob, Outcome};

/// The integration shards' first-character patterns, in shard order.
pub(super) const PATTERNS: [&str; 7] = [
    "[a-d]*", "[e-j]*", "[pq]*", "[!a-r]*", "[k-mo]*", "r*", "n*",
];
/// The examples the `doc` shard runs as tests.
const TEST_EXAMPLES: [&str; 4] = [
    "graphql_oracle_fixture",
    "typescript_oracle_fixture",
    "text_relevance",
    "museum_attributions",
];

fn integration_shards() -> impl Iterator<Item = String> {
    (1..=PATTERNS.len()).map(|index| format!("integration-{index}"))
}

fn shards() -> Vec<String> {
    ["lib".to_owned(), "doc".to_owned()]
        .into_iter()
        .chain(integration_shards())
        .collect()
}

fn patterns() -> Result<Vec<Glob>, Error> {
    PATTERNS.iter().map(|pattern| Glob::new(pattern)).collect()
}

/// Order every integration shard, including those with no known dependency.
/// A package's tests can use its direct dev dependencies, but those edges
/// do not propagate when another package depends on its library.
pub(super) fn integration_order(
    metadata: &Metadata,
    changed: &[String],
) -> Result<Vec<String>, Error> {
    let graph = Graph::new(metadata, "integration-order")?;
    let mut direct = vec![false; graph.ids.len()];
    for name in changed {
        let Some(index) = Graph::members(&graph.workspace).find(|&i| graph.names[i] == name) else {
            return Err(Error::Invariant(format!(
                "unknown workspace package `{name}`"
            )));
        };
        direct[index] = true;
    }
    let globs = patterns()?;
    let mut counts = [(0_usize, 0_usize); PATTERNS.len()];
    for i in Graph::members(&graph.workspace) {
        let dev = graph.edges[i]
            .iter()
            .filter_map(|&(dep, kinds)| (kinds & DEV != 0).then_some(dep));
        let closure = graph.reach(std::iter::once(i).chain(dev), NORMAL | BUILD, None);
        if !Graph::members(&closure).any(|dep| direct[dep]) {
            continue;
        }
        for target in &metadata.packages[i].targets {
            if target.kinds.iter().any(|kind| kind == "test") {
                for (glob, (own, affected)) in globs.iter().zip(&mut counts) {
                    if glob.matches(&target.name)? {
                        *own += usize::from(direct[i]);
                        *affected += 1;
                    }
                }
            }
        }
    }
    let mut ranked: Vec<_> = integration_shards().zip(counts).collect();
    ranked.sort_by_key(|&(_, score)| Reverse(score));
    Ok(ranked.into_iter().map(|(name, _)| name).collect())
}

/// The text from the line starting with `header` to the first later line
/// `ends` accepts.
fn block<'a>(text: &'a str, header: &str, ends: impl Fn(&str) -> bool) -> Option<&'a str> {
    let mut offset = 0;
    let mut start = None;
    for line in text.split_inclusive('\n') {
        match start {
            None if line.starts_with(header) => start = Some(offset),
            Some(begin) if ends(line) => return Some(&text[begin..offset]),
            _ => {}
        }
        offset += line.len();
    }
    start.map(|begin| &text[begin..])
}

fn wiring_problems(make: &str, workflow: &str) -> Vec<String> {
    let Some(recipe) = block(make, "test-shard:", |line| {
        line.starts_with(|first: char| first.is_ascii_lowercase()) && line.trim_end().contains(':')
    }) else {
        return vec!["Makefile has no test-shard target".to_owned()];
    };
    let mut commands = vec![
        "cargo test --workspace --exclude purrdf-python --locked --lib --bins".to_owned(),
        "cargo test --workspace --locked --doc".to_owned(),
        "cargo build --workspace --locked --examples --profile test".to_owned(),
        format!(
            "cargo test --workspace --locked {}",
            TEST_EXAMPLES
                .iter()
                .map(|name| format!("--example {name}"))
                .collect::<Vec<_>>()
                .join(" ")
        ),
    ];
    commands.extend(
        PATTERNS
            .iter()
            .map(|pattern| format!("cargo test --workspace --locked --test '{pattern}'")),
    );
    let mut errors: Vec<String> = commands
        .iter()
        .filter(|command| !recipe.contains(command.as_str()))
        .map(|command| format!("test-shard lacks {command}"))
        .collect();
    let Some(job) = block(workflow, "  test-shard:", |line| {
        line.strip_prefix("  ")
            .is_some_and(|rest| rest.starts_with(|first: char| !first.is_whitespace()))
    }) else {
        errors.push("CI has no test-shard job".to_owned());
        return errors;
    };
    let matrix = format!("shard: [{}]", shards().join(", "));
    for needle in [
        "fail-fast: false",
        matrix.as_str(),
        "make test-shard SHARD=${{ matrix.shard }}",
    ] {
        if !job.contains(needle) {
            errors.push(format!("CI test-shard lacks {needle}"));
        }
    }
    errors
}

fn target_problems(metadata: &Metadata, globs: &[Glob]) -> Result<Vec<String>, Error> {
    let mut errors = Vec::new();
    for package in &metadata.packages {
        if !metadata.workspace_members.contains(&package.id) {
            continue;
        }
        for target in &package.targets {
            let kind = |name: &str| target.kinds.iter().any(|kind| kind == name);
            if target.test
                && (kind("bench")
                    || (kind("example") && !TEST_EXAMPLES.contains(&target.name.as_str())))
            {
                errors.push(format!(
                    "{}::{} enables tests in {:?}; extend the shards",
                    package.name, target.name, target.kinds
                ));
            }
            if kind("test") {
                let mut matches = 0;
                for glob in globs {
                    matches += usize::from(glob.matches(&target.name)?);
                }
                if matches != 1 {
                    errors.push(format!(
                        "{} belongs to {matches} integration shards",
                        target.name
                    ));
                }
            }
            if package.name == "purrdf-python" && kind("cdylib") && target.test {
                errors.push("the excluded Python library now enables tests".to_owned());
            }
        }
    }
    Ok(errors)
}

/// Mutations of the real Makefile and workflow the wiring check must refuse.
fn refused_mutations(make: &str, workflow: &str) -> Vec<String> {
    let mut mutations = vec![
        (
            "a package-scoped shard",
            make.replace("--workspace", "-p purrdf"),
            workflow.to_owned(),
        ),
        (
            "a fail-fast matrix",
            make.to_owned(),
            workflow.replace("fail-fast: false", "fail-fast: true"),
        ),
        (
            "a narrowed pattern",
            make.replace("'[a-d]*'", "'[b-d]*'"),
            workflow.to_owned(),
        ),
    ];
    for name in TEST_EXAMPLES {
        mutations.push((
            "a dropped test example",
            make.replace(&format!(" --example {name}"), ""),
            workflow.to_owned(),
        ));
    }
    mutations
        .into_iter()
        .filter(|(_, make, workflow)| wiring_problems(make, workflow).is_empty())
        .map(|(label, _, _)| {
            format!("the shard wiring check accepts {label}; it can no longer fail")
        })
        .collect()
}

/// Check the shard wiring and Cargo's target inventory.
pub(super) fn check(evidence: &mut Evidence) -> Result<Outcome, Error> {
    let make = evidence.text("Makefile")?;
    let workflow = evidence.text(".github/workflows/ci.yaml")?;
    let metadata = evidence.no_deps()?;
    let globs = patterns()?;
    let mut errors = wiring_problems(&make, &workflow);
    errors.extend(target_problems(&metadata, &globs)?);
    if errors.is_empty() {
        errors.extend(refused_mutations(&make, &workflow));
    }
    if errors.is_empty() {
        return Ok(Outcome::passed(format!(
            "test-shards: {} feature-unified shards cover {} workspace members",
            shards().len(),
            metadata.workspace_members.len()
        )));
    }
    Ok(Outcome::failed(errors))
}

fn fixture(name: &str, kind: &str, test: bool) -> Option<Metadata> {
    let text = format!(
        r#"{{"workspace_members":["x"],"resolve":null,"packages":[{{"id":"x","name":"x","version":"1.0.0","source":null,"publish":null,"targets":[{{"name":"{name}","kind":["{kind}"],"test":{test},"src_path":"/x/src/lib.rs"}}]}}]}}"#
    );
    Metadata::parse(purrdf_lex::json::read(&text).ok()?, "fixture").ok()
}

/// The changed package comes before its test consumer. A dev edge does
/// not make the consumer's own dependents affected. Keep all other shards.
fn ordered_consumers() -> bool {
    let package = |id: &str| {
        format!(
            r#"{{"id":"{id}","name":"{id}","version":"1.0.0","source":null,"publish":null,"targets":[{{"name":"{id}","kind":["test"],"test":true,"src_path":"/{id}/tests/{id}.rs"}}]}}"#
        )
    };
    let text = format!(
        r#"{{"workspace_members":["n","r","p"],"packages":[{}],"resolve":{{"nodes":[
        {{"id":"n","deps":[]}},
        {{"id":"r","deps":[{{"pkg":"n","dep_kinds":[{{"kind":"dev"}}]}}]}},
        {{"id":"p","deps":[{{"pkg":"r","dep_kinds":[{{"kind":null}}]}}]}}
    ]}}}}"#,
        ["n", "r", "p"].map(package).join(",")
    );
    let Ok(value) = purrdf_lex::json::read(&text) else {
        return false;
    };
    let Ok(metadata) = Metadata::parse(value, "integration order fixture") else {
        return false;
    };
    integration_order(&metadata, &["n".to_owned()]).is_ok_and(|order| {
        order
            == [
                "integration-7",
                "integration-6",
                "integration-1",
                "integration-2",
                "integration-3",
                "integration-4",
                "integration-5",
            ]
    }) && integration_order(&metadata, &["missing".to_owned()]).is_err()
}

/// Each refusal beside the valid neighbour that must still pass.
pub(super) fn self_test_cases() -> Vec<(&'static str, bool)> {
    let Ok(globs) = patterns() else {
        return vec![("test-shards: every pattern compiles", false)];
    };
    let unique = (0_u8..128).all(|code| {
        let name = format!("{}case", char::from(code));
        globs
            .iter()
            .filter(|glob| glob.matches(&name).unwrap_or(false))
            .count()
            == 1
    });
    let problems = |name: &str, kind: &str, test: bool| {
        fixture(name, kind, test).and_then(|metadata| target_problems(&metadata, &globs).ok())
    };
    vec![
        (
            "test-shards: prioritize direct consumers without dropping unrelated shards or accepting unknown packages",
            ordered_consumers(),
        ),
        (
            "test-shards: every ASCII first character selects exactly one shard",
            unique,
        ),
        (
            "test-shards: a test-enabled example outside the doc shard is refused",
            problems("example", "example", true).is_some_and(|found| !found.is_empty()),
        ),
        (
            "test-shards: the same example with tests off passes",
            problems("example", "example", false).is_some_and(|found| found.is_empty()),
        ),
        (
            "test-shards: every example the doc shard runs passes",
            TEST_EXAMPLES
                .iter()
                .all(|name| problems(name, "example", true).is_some_and(|found| found.is_empty())),
        ),
        (
            "test-shards: a test-enabled bench is refused",
            problems("bench", "bench", true).is_some_and(|found| !found.is_empty()),
        ),
    ]
}
