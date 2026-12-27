// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Layers: the first-party crate graph matches `layers.toml` exactly, and
//! the kernel ring-fence holds.
//!
//! A shared helper can live only where every caller reaches it, so the crate
//! graph decides where one implementation of a job may go. The `layers` check
//! compares the declared table with the graph Cargo resolves and fails on a
//! first-party normal edge no row allows (an edge to the root is allowed and
//! still listed, so the table stays exact), a member without a row, a row
//! naming no member unless it is `pending`, a listed edge the graph lost, a
//! pending edge or crate that now exists, a cycle in the declared graph
//! (pending edges included) and a crate in [`FORBID_UNSAFE_CRATES`] whose
//! `src/lib.rs` lacks `#![forbid(unsafe_code)]`.
//!
//! The `ring-fence` check counts every normal dependency on any target,
//! external packages included: a row with `external` depends only on its listed
//! `deps` and `external` packages, each of which it still uses. The root
//! depends on no workspace member, and its `external` names only `foundation`
//! packages that have no dependency of any kind. A foundation package is a
//! first-party crate of another repository, resolved from the registry, and
//! depends on nothing but foundation packages.
//!
//! `home-for A B …` names the common dependencies of the callers closest to
//! them over the declared graph, pending edges included; when they share
//! nothing else, the root.

use std::collections::{BTreeMap, BTreeSet};

use super::Outcome;
use super::evidence::{Error, Evidence, NORMAL, TomlTable};
use super::graph::Graph;
use crate::toml::Value;

/// Crates that hold no `unsafe` and must say so: directories under `crates/`.
const FORBID_UNSAFE_CRATES: [&str; 6] = ["rdf", "gts", "hnsw", "shapes", "slice", "purrdf"];
const FORBID_UNSAFE_ATTRIBUTE: &str = "#![forbid(unsafe_code)]";

/// The declared table.
#[derive(Debug, Default)]
pub(super) struct Layers {
    root: String,
    /// crate -> dependency -> pending
    deps: BTreeMap<String, BTreeMap<String, bool>>,
    pending_crates: BTreeSet<String>,
    /// First-party registry packages that depend only on one another.
    pub(super) foundation: BTreeSet<String>,
    /// ring-fenced crate -> the external packages it may depend on
    external: BTreeMap<String, BTreeSet<String>>,
}

/// Validate and read a parsed `layers.toml`.
pub(super) fn parse(document: &TomlTable) -> Result<Layers, String> {
    let unknown: Vec<&String> = document
        .keys()
        .filter(|key| !["root", "foundation", "crate"].contains(&key.as_str()))
        .collect();
    if !unknown.is_empty() {
        return Err(format!("unknown top-level keys: {unknown:?}"));
    }
    let Some(Value::Str(root)) = document
        .get("root")
        .filter(|root| !matches!(root, Value::Str(name) if name.is_empty()))
    else {
        return Err("`root` must name a crate".to_owned());
    };
    let Some(Value::Array(rows)) = document
        .get("crate")
        .filter(|rows| !matches!(rows, Value::Array(items) if items.is_empty()))
    else {
        return Err("there must be [[crate]] rows".to_owned());
    };
    let foundation = match document.get("foundation") {
        None => BTreeSet::new(),
        Some(value) => package_names(value).map_err(|error| format!("`foundation` {error}"))?,
    };
    let mut layers = Layers {
        root: root.clone(),
        foundation,
        ..Layers::default()
    };
    for row in rows {
        let Value::Table(row) = row else {
            return Err("a [[crate]] row must be a table".to_owned());
        };
        let name = match row.get("name") {
            Some(Value::Str(name)) if !name.is_empty() => name.clone(),
            _ => return Err("every row needs a `name`".to_owned()),
        };
        let extra: Vec<&String> = row
            .keys()
            .filter(|key| !["name", "pending", "deps", "external"].contains(&key.as_str()))
            .collect();
        if !extra.is_empty() {
            return Err(format!("row {name:?}: unknown keys {extra:?}"));
        }
        if layers.deps.contains_key(&name) {
            return Err(format!("`{name}` has two rows"));
        }
        match row.get("pending") {
            None => {}
            Some(Value::Bool(true)) => {
                layers.pending_crates.insert(name.clone());
            }
            Some(_) => return Err(format!("`{name}`: `pending` is `true` or absent")),
        }
        let Some(Value::Array(entries)) = row.get("deps") else {
            return Err(format!("`{name}` needs a `deps` array"));
        };
        let mut declared = BTreeMap::new();
        for entry in entries {
            let (dep, pending) = match entry {
                Value::Str(dep) => (dep.clone(), false),
                Value::Table(table)
                    if table.len() == 2
                        && table.contains_key("name")
                        && table.contains_key("pending") =>
                {
                    let Some(Value::Str(dep)) = table.get("name") else {
                        return Err(format!(
                            "`{name}`: a dep is a name or {{ name, pending = true }}"
                        ));
                    };
                    if table.get("pending") != Some(&Value::Bool(true)) {
                        return Err(format!(
                            "`{name}` -> `{dep}`: write a present edge as a plain name"
                        ));
                    }
                    (dep.clone(), true)
                }
                _ => {
                    return Err(format!(
                        "`{name}`: a dep is a name or {{ name, pending = true }}"
                    ));
                }
            };
            if dep == name {
                return Err(format!("`{name}` lists itself"));
            }
            if declared.insert(dep.clone(), pending).is_some() {
                return Err(format!("`{name}` lists `{dep}` twice"));
            }
        }
        layers.deps.insert(name.clone(), declared);
        if let Some(external) = row.get("external") {
            let packages =
                package_names(external).map_err(|error| format!("`{name}`: `external` {error}"))?;
            if name == *root
                && let Some(package) = packages.difference(&layers.foundation).next()
            {
                return Err(format!(
                    "the root `{name}` lists `{package}`, which is not a `foundation` package"
                ));
            }
            layers.external.insert(name, packages);
        }
    }
    match layers.deps.get(root) {
        None => return Err(format!("the root `{root}` needs a row")),
        Some(deps) if !deps.is_empty() => {
            return Err(format!(
                "the root `{root}` must depend on no workspace member"
            ));
        }
        Some(_) => {}
    }
    // The root is ring-fenced whether or not its row says so.
    layers.external.entry(root.clone()).or_default();
    for (name, declared) in &layers.deps {
        if let Some(dep) = declared.keys().find(|dep| !layers.deps.contains_key(*dep)) {
            return Err(format!("`{name}` lists `{dep}`, which has no row"));
        }
    }
    Ok(layers)
}

/// The distinct, nonempty package names of an array.
fn package_names(value: &Value) -> Result<BTreeSet<String>, &'static str> {
    let Value::Array(items) = value else {
        return Err("is an array of package names");
    };
    let mut packages = BTreeSet::new();
    for item in items {
        let Value::Str(package) = item else {
            return Err("is an array of package names");
        };
        if package.is_empty() {
            return Err("is an array of package names");
        }
        if !packages.insert(package.clone()) {
            return Err("lists a package twice");
        }
    }
    Ok(packages)
}

/// Every breach of the foundation rule: a listed package is resolved, comes
/// from outside the repository and depends only on listed packages, and one in
/// `rooted`, which the root depends on, has no dependency of any kind.
fn foundation_failures(
    foundation: &BTreeSet<String>,
    rooted: &BTreeSet<String>,
    graph: &Graph<'_>,
) -> Vec<String> {
    let mut found = Vec::new();
    for package in foundation {
        let mut resolved = false;
        for (position, _) in graph
            .names
            .iter()
            .enumerate()
            .filter(|(_, name)| **name == *package)
        {
            resolved = true;
            if !graph.external[position] {
                found.push(format!(
                    "FAIL: foundation package `{package}` is a path crate, not a registry package"
                ));
            }
            for (dep, _) in &graph.edges[position] {
                let dep = graph.names[*dep];
                if rooted.contains(package) {
                    found.push(format!(
                        "FAIL: foundation package `{package}`, which the root depends on, must have no dependency, but depends on `{dep}`; \
                         resolve a release of `{package}` without it, or drop the root's edge to `{package}`"
                    ));
                } else if !foundation.contains(dep) {
                    found.push(format!(
                        "FAIL: foundation package `{package}` may depend only on foundation packages, but depends on `{dep}`"
                    ));
                }
            }
        }
        if !resolved {
            found.push(format!(
                "FAIL: foundation package `{package}` is not in the resolved graph (STALE); remove it"
            ));
        }
    }
    found
}

/// (member names, first-party normal edges) of a resolved graph.
fn resolved_edges(graph: &Graph<'_>) -> (BTreeSet<String>, BTreeSet<(String, String)>) {
    let members = Graph::members(&graph.workspace)
        .map(|member| graph.names[member].to_owned())
        .collect();
    let edges = Graph::members(&graph.workspace)
        .flat_map(|member| {
            graph.edges[member]
                .iter()
                .filter(|(dep, kinds)| graph.workspace[*dep] && kinds & NORMAL != 0)
                .map(move |(dep, _)| (graph.names[member].to_owned(), graph.names[*dep].to_owned()))
        })
        .collect();
    (members, edges)
}

/// member name -> every package it depends on through a normal edge.
fn normal_dependencies(graph: &Graph<'_>) -> BTreeMap<String, BTreeSet<String>> {
    Graph::members(&graph.workspace)
        .map(|member| {
            (
                graph.names[member].to_owned(),
                graph.edges[member]
                    .iter()
                    .filter(|(_, kinds)| kinds & NORMAL != 0)
                    .map(|(dep, _)| graph.names[*dep].to_owned())
                    .collect(),
            )
        })
        .collect()
}

/// One cycle in the declared graph.
fn cycle(layers: &Layers) -> Option<Vec<String>> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum State {
        Open,
        Done,
    }
    let mut state: BTreeMap<&str, State> = BTreeMap::new();
    for start in layers.deps.keys() {
        if state.contains_key(start.as_str()) {
            continue;
        }
        // Each frame is a crate and its remaining dependencies, in order.
        let mut stack: Vec<(&str, Vec<&str>)> = Vec::new();
        let open = |name: &str| {
            layers.deps[name]
                .keys()
                .rev()
                .map(String::as_str)
                .collect::<Vec<_>>()
        };
        state.insert(start, State::Open);
        stack.push((start, open(start)));
        while let Some((name, pending)) = stack.last_mut() {
            let name = *name;
            let Some(dep) = pending.pop() else {
                state.insert(name, State::Done);
                stack.pop();
                continue;
            };
            match state.get(dep) {
                Some(State::Open) => {
                    let from = stack
                        .iter()
                        .position(|(frame, _)| *frame == dep)
                        .unwrap_or(0);
                    let mut found: Vec<String> = stack[from..]
                        .iter()
                        .map(|(frame, _)| (*frame).to_owned())
                        .collect();
                    found.push(dep.to_owned());
                    return Some(found);
                }
                Some(State::Done) => {}
                None => {
                    state.insert(dep, State::Open);
                    stack.push((dep, open(dep)));
                }
            }
        }
    }
    None
}

/// Every disagreement between the table and the resolved graph.
fn failures(
    layers: &Layers,
    members: &BTreeSet<String>,
    edges: &BTreeSet<(String, String)>,
) -> Vec<String> {
    let mut found = Vec::new();
    for name in members
        .iter()
        .filter(|name| !layers.deps.contains_key(*name))
    {
        found.push(format!(
            "FAIL: workspace member `{name}` has no [[crate]] row in layers.toml"
        ));
    }
    for name in layers
        .deps
        .keys()
        .filter(|name| !members.contains(*name) && !layers.pending_crates.contains(*name))
    {
        found.push(format!(
            "FAIL: layers.toml row `{name}` names no workspace member (STALE); remove it or mark it `pending = true`"
        ));
    }
    for name in layers.pending_crates.intersection(members) {
        found.push(format!(
            "FAIL: `{name}` is a workspace member now; drop `pending = true` from its row"
        ));
    }
    for (source, target) in edges {
        if layers
            .deps
            .get(source)
            .is_some_and(|declared| declared.contains_key(target))
        {
            continue;
        }
        if *target == layers.root {
            found.push(format!(
                "FAIL: `{source}` -> `{target}` is not listed; an edge to the root is always allowed, \
                 so add it to `{source}`'s row to keep the table exact"
            ));
        } else {
            found.push(format!(
                "FAIL: `{source}` -> `{target}` is a first-party normal edge layers.toml does not allow"
            ));
        }
    }
    for (source, declared) in &layers.deps {
        for (target, pending) in declared {
            let present = edges.contains(&(source.clone(), target.clone()));
            if *pending && present {
                found.push(format!(
                    "FAIL: `{source}` -> `{target}` exists now; write it as a present edge (drop `pending = true`)"
                ));
            } else if !*pending && !present && members.contains(source) {
                found.push(format!(
                    "FAIL: `{source}` -> `{target}` is listed but the graph has no such edge (STALE); \
                     remove it or mark it pending"
                ));
            }
        }
    }
    if let Some(found_cycle) = cycle(layers) {
        found.push(format!(
            "FAIL: the declared graph has a cycle: {}",
            found_cycle.join(" -> ")
        ));
    }
    found
}

/// The forbid-unsafe finding for one crate's `lib.rs`, if any.
fn forbid_unsafe_failure(name: &str, text: Result<&str, String>) -> Option<String> {
    match text {
        Err(error) => Some(format!(
            "FAIL: crates/{name}/src/lib.rs unreadable: {error}"
        )),
        Ok(text)
            if text
                .lines()
                .any(|line| line.trim() == FORBID_UNSAFE_ATTRIBUTE) =>
        {
            None
        }
        Ok(_) => Some(format!(
            "FAIL: crates/{name}/src/lib.rs must carry `{FORBID_UNSAFE_ATTRIBUTE}` (no unsafe policy)"
        )),
    }
}

/// Every breach of the kernel ring-fence.
fn ring_fence_failures(
    layers: &Layers,
    dependencies: &BTreeMap<String, BTreeSet<String>>,
) -> Vec<String> {
    let mut found = Vec::new();
    for (crate_name, external) in &layers.external {
        let Some(held) = dependencies.get(crate_name) else {
            if !layers.pending_crates.contains(crate_name) {
                found.push(format!(
                    "FAIL: ring-fenced `{crate_name}` is not a workspace member"
                ));
            }
            continue;
        };
        let declared = &layers.deps[crate_name];
        for name in held
            .iter()
            .filter(|name| !declared.contains_key(*name) && !external.contains(*name))
        {
            found.push(format!(
                "FAIL: ring-fenced `{crate_name}` depends on `{name}`, which its layers.toml row lists \
                 neither in `deps` nor in `external`"
            ));
        }
        for name in external.difference(held) {
            found.push(format!(
                "FAIL: ring-fenced `{crate_name}` lists `{name}` in `external` but no longer depends on it \
                 (STALE); remove it"
            ));
        }
    }
    found
}

/// Every crate `start` reaches over the declared graph, itself included.
fn reach<'a>(layers: &'a Layers, start: &'a str) -> BTreeSet<&'a str> {
    let mut seen = BTreeSet::from([start]);
    let mut stack = vec![start];
    while let Some(current) = stack.pop() {
        for dep in layers.deps[current].keys() {
            if seen.insert(dep.as_str()) {
                stack.push(dep);
            }
        }
    }
    seen
}

/// The common dependencies of `callers` closest to them.
pub(super) fn home_for(layers: &Layers, callers: &[String]) -> Result<Vec<String>, String> {
    let unknown: Vec<&str> = callers
        .iter()
        .filter(|name| !layers.deps.contains_key(*name))
        .map(String::as_str)
        .collect();
    if !unknown.is_empty() {
        return Err(format!("no layers.toml row for {}", unknown.join(", ")));
    }
    let mut common: Option<BTreeSet<&str>> = None;
    for caller in callers {
        let reached = reach(layers, caller);
        common = Some(match common {
            None => reached,
            Some(previous) => previous.intersection(&reached).copied().collect(),
        });
    }
    let common = common.unwrap_or_default();
    if common.is_empty() {
        return Ok(vec![layers.root.clone()]);
    }
    let reached: BTreeMap<&str, BTreeSet<&str>> = common
        .iter()
        .map(|name| {
            let mut below = reach(layers, name);
            below.remove(name);
            (*name, below)
        })
        .collect();
    Ok(common
        .iter()
        .filter(|name| {
            !common
                .iter()
                .any(|other| other != *name && reached[other].contains(*name))
        })
        .map(|name| (*name).to_owned())
        .collect())
}

/// The declared table, or the failure naming `layers.toml`.
pub(super) fn load(evidence: &mut Evidence) -> Result<Result<Layers, String>, Error> {
    let document = evidence.toml("layers.toml")?;
    Ok(parse(&document).map_err(|error| format!("FAIL: layers.toml: {error}")))
}

/// Compare the table with the resolved root graph.
pub(super) fn check(evidence: &mut Evidence) -> Result<Outcome, Error> {
    let layers = match load(evidence)? {
        Ok(layers) => layers,
        Err(failure) => return Ok(Outcome::failed(vec![failure])),
    };
    let metadata = evidence.metadata("Cargo.toml", false, None)?;
    let graph = Graph::new(
        &metadata,
        "`cargo metadata --locked --manifest-path Cargo.toml`",
    )?;
    let (members, edges) = resolved_edges(&graph);
    let mut found = failures(&layers, &members, &edges);
    for name in FORBID_UNSAFE_CRATES {
        let path = evidence.root().join("crates").join(name).join("src/lib.rs");
        let text = std::fs::read_to_string(&path).map_err(|error| error.to_string());
        found.extend(forbid_unsafe_failure(
            name,
            text.as_deref().map_err(Clone::clone),
        ));
    }
    if !found.is_empty() {
        return Ok(Outcome::failed(found));
    }
    let planned: usize = layers
        .deps
        .values()
        .map(|deps| deps.values().filter(|pending| **pending).count())
        .sum();
    Ok(Outcome::passed(format!(
        "layers: {} first-party normal edges across {} members match layers.toml ({planned} planned \
         edges, {} planned crates); {} crates forbid unsafe_code",
        edges.len(),
        members.len(),
        layers.pending_crates.len(),
        FORBID_UNSAFE_CRATES.len()
    )))
}

/// Every breach of the ring-fence and of the foundation rule in a resolved graph.
fn fence_findings(layers: &Layers, graph: &Graph<'_>) -> Vec<String> {
    let mut found = ring_fence_failures(layers, &normal_dependencies(graph));
    found.extend(foundation_failures(
        &layers.foundation,
        &layers.external[&layers.root],
        graph,
    ));
    found
}

/// Hold the kernel ring-fence over the resolved root graph.
pub(super) fn check_ring_fence(evidence: &mut Evidence) -> Result<Outcome, Error> {
    let layers = match load(evidence)? {
        Ok(layers) => layers,
        Err(failure) => return Ok(Outcome::failed(vec![failure])),
    };
    let metadata = evidence.metadata("Cargo.toml", false, None)?;
    let graph = Graph::new(
        &metadata,
        "`cargo metadata --locked --manifest-path Cargo.toml`",
    )?;
    let found = fence_findings(&layers, &graph);
    if !found.is_empty() {
        return Ok(Outcome::failed(found));
    }
    Ok(Outcome::passed(format!(
        "ring-fence: `{}` depends only on foundation packages with no dependency, and {} depend \
         only on one another; every runtime dependency of {} is listed in its layers.toml row",
        layers.root,
        layers
            .foundation
            .iter()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(", "),
        layers
            .external
            .keys()
            .map(String::as_str)
            .collect::<Vec<_>>()
            .join(", ")
    )))
}

const FIXTURE: &str = "root = \"r\"\n[[crate]]\nname = \"r\"\ndeps = []\n[[crate]]\nname = \"a\"\ndeps = [\"r\"]\n[[crate]]\nname = \"b\"\ndeps = [\"a\", { name = \"p\", pending = true }]\n[[crate]]\nname = \"c\"\ndeps = [\"b\"]\n[[crate]]\nname = \"p\"\npending = true\ndeps = []\n";

fn table(text: &str) -> Result<Layers, String> {
    crate::toml::parse(text)
        .map_err(|error| error.to_string())
        .and_then(|document| parse(&document))
}

fn names(items: &[&str]) -> BTreeSet<String> {
    items.iter().map(|item| (*item).to_owned()).collect()
}

fn fixture_edges(
    extra: &[(&str, &str)],
    without: Option<(&str, &str)>,
    members: &[&str],
) -> BTreeSet<(String, String)> {
    [("b", "a"), ("c", "b"), ("a", "r")]
        .iter()
        .chain(extra)
        .filter(|edge| {
            Some(**edge) != without && members.contains(&edge.0) && members.contains(&edge.1)
        })
        .map(|(source, target)| ((*source).to_owned(), (*target).to_owned()))
        .collect()
}

/// `check` over the graph Cargo resolves for a root `r` that depends on the
/// package `f` from `source`, which has the dependencies `deps`.
fn foundation_graph(
    source: &str,
    deps: &str,
    check: impl FnOnce(&Graph<'_>) -> Vec<String>,
) -> Option<Vec<String>> {
    let package = |id: &str, source: &str| {
        format!(
            r#"{{"id":"{id}","name":"{id}","version":"0.1.0","source":{source},"publish":null,"targets":[{{"name":"{id}","kind":["lib"],"test":true,"src_path":"/{id}/src/lib.rs"}}]}}"#
        )
    };
    let text = format!(
        r#"{{"workspace_members":["r"],"packages":[{},{},{}],"resolve":{{"nodes":[{{"id":"r","deps":[{{"pkg":"f","dep_kinds":[{{"kind":null,"target":null}}]}}]}},{{"id":"f","deps":[{deps}]}},{{"id":"x","deps":[]}}]}}}}"#,
        package("r", "null"),
        package("f", source),
        package("x", r#""registry""#),
    );
    let metadata =
        super::evidence::Metadata::parse(purrdf_lex::json::read(&text).ok()?, "fixture").ok()?;
    let graph = Graph::new(&metadata, "fixture").ok()?;
    Some(check(&graph))
}

/// The foundation findings for a registry package `f` with the dependencies
/// `deps`, when `listed` are the foundation packages and the root takes `rooted`.
fn foundation_fixture(
    source: &str,
    deps: &str,
    listed: &[&str],
    rooted: &[&str],
) -> Option<Vec<String>> {
    foundation_graph(source, deps, |graph| {
        foundation_failures(&names(listed), &names(rooted), graph)
    })
}

/// A metadata document whose member `a` carries a normal, a dev-only and a
/// build-only edge, and `c` an edge that is both normal and dev.
fn kinds_fixture() -> Option<BTreeMap<String, BTreeSet<String>>> {
    let package = |id: &str| {
        format!(
            r#"{{"id":"{id}","name":"{id}","version":"0.1.0","source":null,"publish":null,"targets":[{{"name":"{id}","kind":["lib"],"test":true,"src_path":"/{id}/src/lib.rs"}}]}}"#
        )
    };
    let dep = |id: &str, kinds: &str| format!(r#"{{"pkg":"{id}","dep_kinds":[{kinds}]}}"#);
    let normal = r#"{"kind":null,"target":null}"#;
    let text = format!(
        r#"{{"workspace_members":["r","a","b","c"],"packages":[{}],"resolve":{{"nodes":[{{"id":"r","deps":[]}},{{"id":"a","deps":[{},{}]}},{{"id":"b","deps":[{},{}]}},{{"id":"c","deps":[{},{}]}}]}}}}"#,
        ["r", "a", "b", "c"].map(package).join(","),
        dep("r", normal),
        dep("c", r#"{"kind":"dev","target":null}"#),
        dep("a", normal),
        dep("r", r#"{"kind":"build","target":null}"#),
        dep("b", normal),
        dep("a", &format!(r#"{normal},{{"kind":"dev","target":null}}"#)),
    );
    let metadata =
        super::evidence::Metadata::parse(purrdf_lex::json::read(&text).ok()?, "fixture").ok()?;
    let graph = Graph::new(&metadata, "fixture").ok()?;
    Some(normal_dependencies(&graph))
}

/// Seeded cases for every failure, the ring-fence and `home-for`.
pub(super) fn self_test_cases() -> Vec<(&'static str, bool)> {
    let Ok(layers) = table(FIXTURE) else {
        return vec![("layers: the fixture table parses", false)];
    };
    let all = ["r", "a", "b", "c"];
    let run = |edges: BTreeSet<(String, String)>, members: &[&str]| {
        failures(&layers, &names(members), &edges)
    };
    let has = |found: &[String], needle: &str| found.iter().any(|line| line.contains(needle));
    let unlisted_root = run(fixture_edges(&[("c", "r")], None, &all), &all);
    let with_p = ["r", "a", "b", "c", "p"];
    let pending_present = run(fixture_edges(&[("b", "p")], None, &with_p), &with_p);
    let home = |callers: &[&str]| {
        home_for(
            &layers,
            &callers
                .iter()
                .map(|name| (*name).to_owned())
                .collect::<Vec<_>>(),
        )
    };
    let fenced = table(&FIXTURE.replace(
        "name = \"a\"\ndeps = [\"r\"]",
        "name = \"a\"\ndeps = [\"r\"]\nexternal = [\"ext\"]",
    ));
    let held = |overrides: &[(&str, &[&str])]| {
        let mut map: BTreeMap<String, BTreeSet<String>> = [
            ("r", &[][..]),
            ("a", &["r", "ext"][..]),
            ("b", &["a"][..]),
            ("c", &["b"][..]),
        ]
        .iter()
        .map(|(name, deps)| ((*name).to_owned(), names(deps)))
        .collect();
        for (name, deps) in overrides {
            map.insert((*name).to_owned(), names(deps));
        }
        map
    };
    let fence = |overrides: &[(&str, &[&str])]| {
        fenced.as_ref().map_or_else(
            |_| Vec::new(),
            |fenced| ring_fence_failures(fenced, &held(overrides)),
        )
    };
    let rooted = table(
        &FIXTURE
            .replacen("root = \"r\"", "root = \"r\"\nfoundation = [\"f\"]", 1)
            .replacen(
                "name = \"r\"\ndeps = []",
                "name = \"r\"\ndeps = []\nexternal = [\"f\"]",
                1,
            ),
    );
    let refused_tables = [
        "root = \"r\"\n[[crate]]\nname = \"r\"\ndeps = []\nexternal = [\"ext\"]\n",
        "root = \"r\"\nfoundation = [\"f\", \"f\"]\n[[crate]]\nname = \"r\"\ndeps = []\nexternal = [\"f\"]\n",
        "root = \"r\"\n[[crate]]\nname = \"r\"\ndeps = []\n[[crate]]\nname = \"a\"\ndeps = []\nexternal = [\"x\", \"x\"]\n",
        "root = \"r\"\n[[crate]]\nname = \"r\"\ndeps = [\"a\"]\n[[crate]]\nname = \"a\"\ndeps = []\n",
        "root = \"r\"\n[[crate]]\nname = \"r\"\ndeps = []\n[[crate]]\nname = \"a\"\ndeps = [\"z\"]\n",
        "root = \"r\"\n[[crate]]\nname = \"r\"\ndeps = []\n[[crate]]\nname = \"a\"\ndeps = [{ name = \"r\", pending = false }]\n",
        "root = \"r\"\n[[crate]]\nname = \"r\"\ndeps = []\nlayer = 1\n",
    ];
    vec![
        (
            "layers: the declared graph, as resolved, passes",
            run(fixture_edges(&[], None, &all), &all).is_empty(),
        ),
        (
            "layers: an undeclared first-party edge fails",
            has(
                &run(fixture_edges(&[("c", "a")], None, &all), &all),
                "`c` -> `a`",
            ),
        ),
        (
            "layers: an unlisted edge to the root is asked to be listed",
            unlisted_root.len() == 1 && unlisted_root[0].contains("always allowed"),
        ),
        (
            "layers: a listed edge the graph lost is STALE",
            has(
                &run(fixture_edges(&[], Some(("c", "b")), &all), &all),
                "STALE",
            ),
        ),
        (
            "layers: a member with no row fails",
            has(
                &run(
                    fixture_edges(&[], None, &["r", "a", "b", "c", "x"]),
                    &["r", "a", "b", "c", "x"],
                ),
                "`x` has no",
            ),
        ),
        (
            "layers: a pending crate and edge that now exist must be flipped",
            has(&pending_present, "drop `pending = true` from its row")
                && has(&pending_present, "`b` -> `p` exists now"),
        ),
        (
            "layers: a declared cycle fails and the fixture has none",
            table(&FIXTURE.replace("deps = [\"r\"]", "deps = [\"r\", \"c\"]"))
                .is_ok_and(|cyclic| cycle(&cyclic).is_some())
                && cycle(&layers).is_none(),
        ),
        (
            "layers: home-for a caller and its dependency is the dependency",
            home(&["c", "a"]) == Ok(vec!["a".to_owned()]),
        ),
        (
            "layers: home-for two chained callers is the lower one",
            home(&["c", "b"]) == Ok(vec!["b".to_owned()]),
        ),
        (
            "layers: home-for a caller alone is itself",
            home(&["b"]) == Ok(vec!["b".to_owned()]),
        ),
        (
            "layers: home-for crates that share nothing else is the root",
            home(&["p", "a"]) == Ok(vec!["r".to_owned()]),
        ),
        (
            "layers: home-for an unknown crate is refused",
            home(&["a", "zz"]).is_err(),
        ),
        (
            "layers: a ring-fenced crate whose every dependency is listed passes",
            fenced.is_ok() && fence(&[]).is_empty(),
        ),
        (
            "layers: a ring-fenced crate with an unlisted external fails",
            has(
                &fence(&[("a", &["r", "ext", "other"])]),
                "depends on `other`",
            ),
        ),
        (
            "layers: an unfenced crate may take an external dependency",
            fenced.is_ok() && fence(&[("b", &["a", "other"])]).is_empty(),
        ),
        (
            "layers: a listed external the ring-fenced crate dropped is STALE",
            has(&fence(&[("a", &["r"])]), "STALE"),
        ),
        (
            "layers: a root with an unlisted runtime dependency fails the ring-fence",
            has(
                &fence(&[("r", &["ext"])]),
                "ring-fenced `r` depends on `ext`",
            ),
        ),
        (
            "layers: a root that lists a foundation package may depend on it and on nothing else",
            rooted.as_ref().is_ok_and(|rooted| {
                ring_fence_failures(rooted, &held(&[("r", &["f"]), ("a", &["r"])])).is_empty()
                    && has(
                        &ring_fence_failures(rooted, &held(&[("r", &["f", "ext"]), ("a", &["r"])])),
                        "ring-fenced `r` depends on `ext`",
                    )
            }),
        ),
        (
            "layers: a foundation package from the registry with no dependency passes",
            foundation_fixture(r#""registry""#, "", &["f"], &["f"]) == Some(Vec::new()),
        ),
        (
            "layers: a foundation package the root takes fails with a dependency of any kind",
            [r"null", r#""build""#].iter().all(|kind| {
                foundation_fixture(
                    r#""registry""#,
                    &format!(r#"{{"pkg":"x","dep_kinds":[{{"kind":{kind},"target":null}}]}}"#),
                    &["f", "x"],
                    &["f"],
                )
                .is_some_and(|found| has(&found, "must have no dependency"))
            }),
        ),
        (
            "layers: the ring-fence reads the resolved dependencies of the root's own dependency",
            {
                let fenced = table(
                    "root = \"r\"\nfoundation = [\"f\", \"x\"]\n[[crate]]\nname = \"r\"\ndeps = []\nexternal = [\"f\"]\n",
                );
                let findings = |deps: &str| {
                    fenced.as_ref().ok().and_then(|fenced| {
                        foundation_graph(r#""registry""#, deps, |graph| {
                            fence_findings(fenced, graph)
                        })
                    })
                };
                findings("") == Some(Vec::new())
                    && findings(r#"{"pkg":"x","dep_kinds":[{"kind":null,"target":null}]}"#)
                        .is_some_and(|found| {
                            found.len() == 1
                                && has(&found, "`f`, which the root depends on")
                                && has(&found, "but depends on `x`")
                        })
            },
        ),
        (
            "layers: another foundation package may depend on a foundation package and on nothing else",
            {
                let deps = r#"{"pkg":"x","dep_kinds":[{"kind":null,"target":null}]}"#;
                foundation_fixture(r#""registry""#, deps, &["f", "x"], &[]) == Some(Vec::new())
                    && foundation_fixture(r#""registry""#, deps, &["f"], &[])
                        .is_some_and(|found| has(&found, "only on foundation packages"))
            },
        ),
        (
            "layers: a foundation package that is a path crate or is absent fails",
            foundation_fixture("null", "", &["f"], &["f"])
                .is_some_and(|found| has(&found, "path crate"))
                && foundation_fixture(r#""registry""#, "", &["g"], &[])
                    .is_some_and(|found| has(&found, "STALE")),
        ),
        (
            "layers: normal edges count, dev-only and build-only edges do not",
            kinds_fixture()
                == Some(
                    [
                        ("r", &[][..]),
                        ("a", &["r"][..]),
                        ("b", &["a"][..]),
                        ("c", &["a", "b"][..]),
                    ]
                    .iter()
                    .map(|(name, deps)| ((*name).to_owned(), names(deps)))
                    .collect(),
                ),
        ),
        (
            "layers: malformed tables are refused",
            refused_tables.iter().all(|text| table(text).is_err()),
        ),
        (
            "layers: forbid-unsafe accepts the attribute and refuses a comment or a missing file",
            forbid_unsafe_failure("gts", Ok("#![forbid(unsafe_code)]\n")).is_none()
                && forbid_unsafe_failure("gts", Ok("// #![forbid(unsafe_code)]\n")).is_some()
                && forbid_unsafe_failure("slice", Err("missing".to_owned())).is_some(),
        ),
    ]
}
