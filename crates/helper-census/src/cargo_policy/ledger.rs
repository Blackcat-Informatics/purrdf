// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The allowed half: `dependency-ledger.toml`'s `[packages]` section.
//!
//! Every external package any committed `Cargo.lock` resolves has a row with
//! a category, a reason and metrics computed from the locked graphs: a direct
//! edge from a workspace member, the exclusive closure that cutting that edge
//! removes, reachability from published crates on the host and on
//! `wasm32-unknown-unknown`, a build script and a procedural macro. A name at
//! two versions in one lock needs a `duplicate_reason`.
//!
//! Every row also carries one census verdict: `distinct = "<reason>"`, or
//! `duplicates_native = "<crate::path>"` naming the first-party home that does
//! the package's job. A settled duplicate's home must resolve and the package
//! may not be a direct dependency of any member; `pending_native = true` is
//! accepted only while the home is absent. A row no member depends on
//! directly names the direct dependency whose closure keeps it as `holder`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::PathBuf;

use super::bans::{FUZZ_BANS, FUZZ_LOCK, FUZZ_ONLY, string};
use super::evidence::{
    BUILD, DEV, Error, Evidence, Metadata, NORMAL, TomlTable, WASM_TARGET, with_basename,
};
use super::graph::Graph;
use super::homes::{Homes, is_rust_path};
use crate::cargo_fuzz_policy;
use crate::toml::Value;

pub(super) const LEDGER: &str = "dependency-ledger.toml";
/// Everything above this line is authored and kept byte for byte by
/// `update-metrics`; everything below it is rendered.
const MARKER: &str = "# ==== [packages] — rendered by `cargo run -q --locked -p helper-census -- --cargo-policy update-metrics` ====";
const PREAMBLE: &str = "\
# Every external (non-workspace) package in every committed Cargo.lock, with
# why it stays. `category` and `reason` (and `duplicate_reason`, required when
# a name resolves at more than one version) are authored; `metrics` is computed
# from `cargo metadata --locked` and must match it exactly. This
# section is re-rendered by --update-metrics, so a comment written here is
# lost: put the rationale in `reason`.
#
# category: spec-codec | crypto | runtime | oracle | bench | binding for a
# direct dependency of a workspace member, transitive:<direct> for a package
# only reached through that direct dependency.
#
# Every row carries exactly one verdict on whether PurRDF does its job natively:
#   distinct          = DISTINCT: why no first-party code does this job.
#   duplicates_native = DUPLICATE: the first-party home, `crate::path`, that does
#                       this package's job. The home must resolve (a workspace
#                       library, then each `mod` down to a module or an item it
#                       declares), and the package may not be a direct
#                       dependency of any workspace member.
#   pending_native    = true on a DUPLICATE whose home does not exist yet; its
#                       first-party edges may stay until the home lands. Once
#                       the home resolves the flag is STALE and fails.
#   holder            = the direct dependency whose closure keeps the package in
#                       the graph; required when no workspace member depends on
#                       it directly, refused when one does.";
const UPDATE: &str = "`cargo run -q --locked -p helper-census -- --cargo-policy update-metrics`";
const DIRECT_CATEGORIES: [&str; 6] = [
    "spec-codec",
    "crypto",
    "runtime",
    "oracle",
    "bench",
    "binding",
];
const TRANSITIVE_PREFIX: &str = "transitive:";
const UNCATEGORIZED: &str = "UNCATEGORIZED";
const METRIC_KEYS: [&str; 6] = [
    "direct",
    "exclusive_closure",
    "release",
    "wasm",
    "build_script",
    "proc_macro",
];
const VERDICT_KEYS: [&str; 4] = ["distinct", "duplicates_native", "pending_native", "holder"];
const ALL_KINDS: u8 = NORMAL | BUILD | DEV;
const RELEASE_KINDS: u8 = NORMAL | BUILD;

/// One row of the ledger.
type Row = BTreeMap<String, Value>;
/// The `[packages]` table.
pub(super) type Packages = BTreeMap<String, Row>;

/// One package's computed metrics, one field per ledger metric key.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "each flag is an independent ledger metric rendered under its own key"
)]
struct Metrics {
    direct: bool,
    exclusive_closure: usize,
    release: bool,
    wasm: bool,
    build_script: bool,
    proc_macro: bool,
}

impl Metrics {
    fn value(self, key: &str) -> Value {
        match key {
            "exclusive_closure" => {
                Value::Int(i64::try_from(self.exclusive_closure).unwrap_or(i64::MAX))
            }
            "direct" => Value::Bool(self.direct),
            "release" => Value::Bool(self.release),
            "wasm" => Value::Bool(self.wasm),
            "build_script" => Value::Bool(self.build_script),
            _ => Value::Bool(self.proc_macro),
        }
    }

    fn table(self) -> Value {
        Value::Table(
            METRIC_KEYS
                .iter()
                .map(|key| ((*key).to_owned(), self.value(key)))
                .collect(),
        )
    }
}

/// What the committed locks and their resolved graphs say, merged.
#[derive(Debug, Default)]
pub(super) struct Facts {
    lock_package_count: usize,
    /// external name -> versions; a duplicate is two versions in ONE lock.
    versions: BTreeMap<String, BTreeSet<String>>,
    duplicated: BTreeSet<String>,
    metrics: BTreeMap<String, Metrics>,
    /// direct name -> the external names its closure reaches.
    closure_of_direct: BTreeMap<String, BTreeSet<String>>,
    reachable_ids: BTreeSet<String>,
    release_ids: BTreeSet<String>,
    wasm_ids: BTreeSet<String>,
    /// workspace library crate name -> its source roots.
    pub(super) lib_roots: BTreeMap<String, BTreeSet<PathBuf>>,
    /// The fuzz lock text whose locked graph the fuzz policy validated.
    pub(super) fuzz_lock: Option<String>,
}

fn package_tables(lock: &TomlTable) -> impl Iterator<Item = &BTreeMap<String, Value>> {
    let items: &[Value] = match lock.get("package") {
        Some(Value::Array(items)) => items,
        _ => &[],
    };
    items.iter().filter_map(|item| match item {
        Value::Table(table) => Some(table),
        _ => None,
    })
}

/// Fold one lock and its two resolved graphs into `facts`.
fn merge(facts: &mut Facts, lock: &TomlTable, full: &Graph<'_>, wasm: &Graph<'_>) {
    let mut versions: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    let mut count = 0;
    for package in package_tables(lock) {
        count += 1;
        if package.contains_key("source")
            && let (Some(name), Some(version)) =
                (string(package, "name"), string(package, "version"))
        {
            versions.entry(name).or_default().insert(version);
        }
    }
    facts.lock_package_count += count;
    for (name, found) in &versions {
        facts
            .versions
            .entry((*name).to_owned())
            .or_default()
            .extend(found.iter().map(|version| (*version).to_owned()));
        if found.len() > 1 {
            facts.duplicated.insert((*name).to_owned());
        }
    }
    let reachable = full.reach(Graph::members(&full.workspace), ALL_KINDS, None);
    let release = full.reach(Graph::members(&full.published), RELEASE_KINDS, None);
    let wasm_release = wasm.reach(Graph::members(&wasm.published), RELEASE_KINDS, None);
    let external_ids = |graph: &Graph<'_>, set: &[bool]| -> Vec<String> {
        (0..graph.ids.len())
            .filter(|position| set[*position] && graph.external[*position])
            .map(|position| graph.ids[position].to_owned())
            .collect()
    };
    facts.reachable_ids.extend(external_ids(full, &reachable));
    facts.release_ids.extend(external_ids(full, &release));
    facts.wasm_ids.extend(external_ids(wasm, &wasm_release));
    let direct: BTreeSet<&str> = Graph::members(&full.workspace)
        .flat_map(|member| full.edges[member].iter())
        .filter(|(dep, _)| full.external[*dep])
        .map(|(dep, _)| full.names[*dep])
        .collect();
    let names_in = |graph: &Graph<'_>, set: &[bool]| -> BTreeSet<String> {
        (0..graph.ids.len())
            .filter(|position| set[*position] && graph.external[*position])
            .map(|position| graph.names[position].to_owned())
            .collect()
    };
    let reachable_external = names_in(full, &reachable);
    for name in versions.keys() {
        let ids: Vec<usize> = (0..full.ids.len())
            .filter(|position| full.external[*position] && full.names[*position] == *name)
            .collect();
        let wasm_ids: Vec<usize> = (0..wasm.ids.len())
            .filter(|position| wasm.external[*position] && wasm.names[*position] == *name)
            .collect();
        let mut closure = 0;
        if direct.contains(name) {
            let kept = names_in(
                full,
                &full.reach(Graph::members(&full.workspace), ALL_KINDS, Some(name)),
            );
            closure = reachable_external.difference(&kept).count();
            let seeds = ids.iter().copied().filter(|id| {
                Graph::members(&full.workspace)
                    .any(|member| full.edges[member].iter().any(|(dep, _)| dep == id))
            });
            let own = names_in(full, &full.reach(seeds, ALL_KINDS, None));
            facts
                .closure_of_direct
                .entry((*name).to_owned())
                .or_default()
                .extend(own);
        }
        let computed = Metrics {
            direct: direct.contains(name),
            exclusive_closure: closure,
            release: ids.iter().any(|id| release[*id]),
            wasm: wasm_ids.iter().any(|id| wasm_release[*id]),
            build_script: ids.iter().any(|id| full.build_script[*id]),
            proc_macro: ids.iter().any(|id| full.proc_macro[*id]),
        };
        facts
            .metrics
            .entry((*name).to_owned())
            .and_modify(|previous| {
                // The same name in a second lock: a property held in any lock holds.
                previous.direct |= computed.direct;
                previous.exclusive_closure =
                    previous.exclusive_closure.max(computed.exclusive_closure);
                previous.release |= computed.release;
                previous.wasm |= computed.wasm;
                previous.build_script |= computed.build_script;
                previous.proc_macro |= computed.proc_macro;
            })
            .or_insert(computed);
    }
}

/// `(name, version, source)` of the fuzz-protected packages.
fn fuzz_coordinates<'a>(
    packages: impl Iterator<Item = (&'a str, &'a str, &'a str)>,
) -> Vec<(&'a str, &'a str, &'a str)> {
    let mut found: Vec<_> = packages
        .filter(|(name, _, _)| FUZZ_BANS.contains(name) || FUZZ_ONLY.contains(name))
        .collect();
    found.sort_unstable();
    found
}

fn lib_roots(metadata: &Metadata, roots: &mut BTreeMap<String, BTreeSet<PathBuf>>) {
    for package in metadata
        .packages
        .iter()
        .filter(|package| metadata.workspace_members.contains(&package.id))
    {
        for target in &package.targets {
            if target
                .kinds
                .iter()
                .any(|kind| kind == "lib" || kind == "rlib" || kind == "proc-macro")
            {
                roots
                    .entry(target.name.clone())
                    .or_default()
                    .insert(PathBuf::from(&target.src_path));
            }
        }
    }
}

/// The committed lockfiles, repository-relative.
pub(super) fn lockfiles(evidence: &mut Evidence) -> Result<Vec<String>, Error> {
    let tracked = evidence.tracked()?;
    Ok(with_basename(
        tracked.iter().map(String::as_str),
        "Cargo.lock",
    ))
}

/// Facts for every committed lockfile.
pub(super) fn collect(evidence: &mut Evidence) -> Result<Facts, Error> {
    let mut facts = Facts::default();
    for lock in lockfiles(evidence)? {
        let manifest = lock.strip_suffix("Cargo.lock").map_or_else(
            || "Cargo.toml".to_owned(),
            |directory| format!("{directory}Cargo.toml"),
        );
        let isolated = lock == FUZZ_LOCK;
        let raw = evidence.text(&lock)?;
        let metadata = evidence.metadata(&manifest, isolated, None)?;
        let parsed = evidence.toml(&lock)?;
        if isolated {
            let root = evidence.root().to_owned();
            cargo_fuzz_policy::validate(
                &metadata.raw,
                &root,
                &root.join(cargo_fuzz_policy::WORKSPACE),
            )
            .map_err(|cause| Error::Fuzz {
                lock: FUZZ_LOCK,
                cause,
            })?;
            let locked = fuzz_coordinates(package_tables(&parsed).map(|package| {
                (
                    string(package, "name").unwrap_or_default(),
                    string(package, "version").unwrap_or_default(),
                    string(package, "source").unwrap_or_default(),
                )
            }));
            let resolved = fuzz_coordinates(metadata.packages.iter().map(|package| {
                (
                    package.name.as_str(),
                    package.version.as_str(),
                    package.source.as_deref().unwrap_or_default(),
                )
            }));
            if locked != resolved {
                return Err(Error::Invariant(format!(
                    "{FUZZ_LOCK}: protected records differ from the validated package IDs"
                )));
            }
        }
        let origin = format!("`cargo metadata --locked --manifest-path {manifest}`");
        let full = Graph::new(&metadata, &origin)?;
        let wasm_metadata = evidence.metadata(&manifest, isolated, Some(WASM_TARGET))?;
        let wasm = Graph::new(
            &wasm_metadata,
            &format!("{origin} --filter-platform {WASM_TARGET}"),
        )?;
        if isolated {
            if evidence.fresh_text(&lock)? != *raw {
                return Err(Error::Invariant(format!(
                    "{FUZZ_LOCK} changed during locked graph validation"
                )));
            }
            facts.fuzz_lock = Some(raw.to_string());
        }
        merge(&mut facts, &parsed, &full, &wasm);
        lib_roots(&metadata, &mut facts.lib_roots);
    }
    Ok(facts)
}

/// The `[packages]` table of the ledger.
pub(super) fn packages(document: &TomlTable) -> Result<Packages, Error> {
    let mut rows = Packages::new();
    let Some(section) = document.get("packages") else {
        return Ok(rows);
    };
    let Value::Table(section) = section else {
        return Err(Error::Field {
            origin: LEDGER.to_owned(),
            field: "packages".to_owned(),
            expected: "a table",
        });
    };
    for (name, row) in section {
        let Value::Table(row) = row else {
            return Err(Error::Field {
                origin: LEDGER.to_owned(),
                field: format!("packages.{name}"),
                expected: "a table",
            });
        };
        rows.insert(name.clone(), row.clone());
    }
    Ok(rows)
}

fn toml_string(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len() + 2);
    escaped.push('"');
    for character in value.chars() {
        match character {
            '\\' => escaped.push_str("\\\\"),
            '"' => escaped.push_str("\\\""),
            '\n' => escaped.push_str("\\n"),
            '\t' => escaped.push_str("\\t"),
            '\r' => escaped.push_str("\\r"),
            control if control.is_control() => {
                escaped.extend(format!("\\u{:04X}", u32::from(control)).chars());
            }
            other => escaped.push(other),
        }
    }
    escaped.push('"');
    escaped
}

fn toml_value(value: &Value) -> String {
    match value {
        Value::Bool(flag) => flag.to_string(),
        Value::Int(number) => number.to_string(),
        Value::Str(text) => toml_string(text),
        Value::Array(items) => format!(
            "[{}]",
            items.iter().map(toml_value).collect::<Vec<_>>().join(", ")
        ),
        Value::Table(entries) => format!(
            "{{ {} }}",
            entries
                .iter()
                .map(|(key, value)| format!("{key} = {}", toml_value(value)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// The `[packages]` section, sorted by name, byte-identical per input.
fn render(packages: &Packages) -> String {
    let mut out = format!("{MARKER}\n{PREAMBLE}\n\n");
    for (name, entry) in packages {
        let bare = !name.is_empty()
            && name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'_' || byte == b'-');
        let key = if bare {
            name.clone()
        } else {
            toml_string(name)
        };
        let text = |key: &str, default: &str| string(entry, key).unwrap_or(default).to_owned();
        let _ = writeln!(out, "[packages.{key}]");
        let _ = writeln!(
            out,
            "category = {}",
            toml_string(&text("category", UNCATEGORIZED))
        );
        let _ = writeln!(out, "reason = {}", toml_string(&text("reason", "")));
        let duplicate = text("duplicate_reason", "");
        if !duplicate.is_empty() {
            let _ = writeln!(out, "duplicate_reason = {}", toml_string(&duplicate));
        }
        for key in VERDICT_KEYS {
            if let Some(value) = entry.get(key) {
                let _ = writeln!(out, "{key} = {}", toml_value(value));
            }
        }
        let metrics = match entry.get("metrics") {
            Some(Value::Table(metrics)) => METRIC_KEYS
                .iter()
                .filter_map(|key| {
                    metrics
                        .get(*key)
                        .map(|value| format!("{key} = {}", toml_value(value)))
                })
                .collect::<Vec<_>>()
                .join(", "),
            _ => String::new(),
        };
        let _ = writeln!(out, "metrics = {{ {metrics} }}");
        out.push('\n');
    }
    out.pop();
    out
}

/// The authored head of the ledger, everything above the marker. The marker
/// must occur exactly once: without it the whole file would be taken for the
/// head and the package tables appended a second time.
fn head(text: &str) -> Result<String, Error> {
    let count = text.matches(MARKER).count();
    let Some((head, _)) = text.split_once(MARKER).filter(|_| count == 1) else {
        return Err(Error::Invariant(format!(
            "{LEDGER} holds the section marker {count} times; restore the single line `{MARKER}` \
             above the rendered package tables before running update-metrics"
        )));
    };
    Ok(format!("{}\n\n", head.trim_end_matches('\n')))
}

/// (new table, skeleton names added, stale names kept). A vanished package's
/// row is kept and reported, never silently dropped.
fn updated(packages: &Packages, facts: &Facts) -> (Packages, Vec<String>, Vec<String>) {
    let mut result = Packages::new();
    let mut skeletons = Vec::new();
    let mut stale = Vec::new();
    let names: BTreeSet<&String> = packages.keys().chain(facts.versions.keys()).collect();
    for name in names {
        let Some(metrics) = facts.metrics.get(name) else {
            result.insert(name.clone(), packages[name].clone());
            stale.push(name.clone());
            continue;
        };
        let mut entry = packages.get(name).cloned().unwrap_or_else(|| {
            skeletons.push(name.clone());
            Row::from([
                ("category".to_owned(), Value::Str(UNCATEGORIZED.to_owned())),
                ("reason".to_owned(), Value::Str(String::new())),
            ])
        });
        entry.insert("metrics".to_owned(), metrics.table());
        result.insert(name.clone(), entry);
    }
    (result, skeletons, stale)
}

fn rendered_value(value: Option<&Value>) -> String {
    value.map_or_else(|| "absent".to_owned(), toml_value)
}

/// Every row's census verdict that is missing, malformed or false.
fn verdict_failures(
    packages: &Packages,
    facts: &Facts,
    resolves: &mut dyn FnMut(&str) -> Result<bool, Error>,
) -> Result<Vec<String>, Error> {
    let mut failures = Vec::new();
    for (name, entry) in packages
        .iter()
        .filter(|(name, _)| facts.versions.contains_key(*name))
    {
        let direct = facts
            .metrics
            .get(name)
            .is_some_and(|metrics| metrics.direct);
        let home = entry.get("duplicates_native");
        let distinct = entry.get("distinct");
        let pending = entry.get("pending_native");
        let holder = entry.get("holder");
        match (home, distinct) {
            (None, None) => failures.push(format!(
                "FAIL: `{name}` has no census verdict in dependency-ledger.toml; set `distinct = \"<reason>\"` or `duplicates_native = \"<crate::path>\"`"
            )),
            (Some(home), Some(_)) => failures.push(format!(
                "FAIL: `{name}` is both DISTINCT and a DUPLICATE of `{}`; keep the one verdict that is true",
                rendered_value(Some(home))
            )),
            _ => {}
        }
        if distinct.is_some_and(
            |distinct| !matches!(distinct, Value::Str(reason) if !reason.trim().is_empty()),
        ) {
            failures.push(format!("FAIL: `{name}` is DISTINCT with no reason"));
        }
        if pending.is_some_and(|pending| !matches!(pending, Value::Bool(_))) {
            failures.push(format!(
                "FAIL: `{name}` has a non-boolean pending_native ({})",
                rendered_value(pending)
            ));
        }
        if pending.is_some() && home.is_none() {
            failures.push(format!(
                "FAIL: `{name}` sets pending_native without duplicates_native; only a DUPLICATE can wait for its native home"
            ));
        }
        if let Some(home) = home {
            match home {
                Value::Str(path) if is_rust_path(path) => {
                    if pending == Some(&Value::Bool(true)) {
                        if resolves(path)? {
                            failures.push(format!(
                                "FAIL: `{name}` is pending_native, but its home `{path}` exists (STALE); drop pending_native and remove the package's first-party edges"
                            ));
                        }
                    } else if !resolves(path)? {
                        failures.push(format!(
                            "FAIL: `{name}` is a DUPLICATE of `{path}`, which does not resolve to first-party code; name the real home, or set pending_native = true while it is still to be written"
                        ));
                    } else if direct {
                        failures.push(format!(
                            "FAIL: `{name}` is a DUPLICATE of `{path}`, which exists, but a workspace member still depends on it directly; re-point those callers at the native home and remove the edge"
                        ));
                    }
                }
                _ => failures.push(format!(
                    "FAIL: `{name}` duplicates_native {} is not a Rust path `crate::module::item`",
                    rendered_value(Some(home))
                )),
            }
        }
        match holder {
            None if !direct => failures.push(format!(
                "FAIL: `{name}` is reached only transitively, so its row must name the direct dependency that keeps it: `holder = \"<package>\"`"
            )),
            Some(holder) if direct => failures.push(format!(
                "FAIL: `{name}` names holder `{}`, but a workspace member depends on it directly; a holder is only recorded once no first-party crate does",
                rendered_value(Some(holder))
            )),
            Some(holder) => {
                let reaches = matches!(holder, Value::Str(holder) if facts.closure_of_direct.get(holder).is_some_and(|closure| closure.contains(name)));
                if !reaches {
                    failures.push(format!(
                        "FAIL: `{name}` names holder `{}`, which is not a direct dependency whose closure reaches it",
                        rendered_value(Some(holder))
                    ));
                }
            }
            None => {}
        }
    }
    Ok(failures)
}

/// Resolved packages with no row, and rows no lock resolves.
fn presence_failures(packages: &Packages, facts: &Facts) -> Vec<String> {
    let mut failures = Vec::new();
    for (name, versions) in facts
        .versions
        .iter()
        .filter(|(name, _)| !packages.contains_key(*name))
    {
        failures.push(format!(
            "FAIL: `{name}` {versions:?} is resolved by a committed Cargo.lock but has no dependency-ledger.toml entry; run {UPDATE} and fill in its category, reason and verdict (or remove the dependency)"
        ));
    }
    for name in packages
        .keys()
        .filter(|name| !facts.versions.contains_key(*name))
    {
        failures.push(format!(
            "FAIL: dependency-ledger.toml lists `{name}`, which no committed Cargo.lock resolves any more; delete its entry"
        ));
    }
    failures
}

/// Every way the `[packages]` table disagrees with the resolved graphs.
fn ledger_failures(
    packages: &Packages,
    facts: &Facts,
    resolves: &mut dyn FnMut(&str) -> Result<bool, Error>,
) -> Result<Vec<String>, Error> {
    let mut failures = presence_failures(packages, facts);
    for (name, entry) in packages
        .iter()
        .filter(|(name, _)| facts.versions.contains_key(*name))
    {
        let metrics = facts.metrics.get(name).copied().unwrap_or_default();
        let category = string(entry, "category").unwrap_or_default();
        if category.is_empty() || category == UNCATEGORIZED {
            failures.push(format!(
                "FAIL: `{name}` is an uncategorized skeleton in dependency-ledger.toml; give it a category and a reason"
            ));
        } else if metrics.direct {
            if !DIRECT_CATEGORIES.contains(&category) {
                failures.push(format!(
                    "FAIL: `{name}` is a direct dependency of a workspace member, so its category must be one of {} (found `{category}`)",
                    DIRECT_CATEGORIES.join(", ")
                ));
            }
        } else if let Some(via) = category.strip_prefix(TRANSITIVE_PREFIX) {
            if !facts
                .closure_of_direct
                .get(via)
                .is_some_and(|closure| closure.contains(name))
            {
                failures.push(format!(
                    "FAIL: `{name}` is categorized {category}, but `{via}` is not a direct dependency whose closure reaches it"
                ));
            }
        } else {
            failures.push(format!(
                "FAIL: `{name}` is not a direct dependency of any workspace member, so its category must be transitive:<direct> (found `{category}`)"
            ));
        }
        if string(entry, "reason").is_none_or(|reason| reason.trim().is_empty()) {
            failures.push(format!(
                "FAIL: `{name}` has no reason in dependency-ledger.toml"
            ));
        }
        let duplicate_reason =
            string(entry, "duplicate_reason").is_some_and(|reason| !reason.trim().is_empty());
        if facts.duplicated.contains(name) && !duplicate_reason {
            let versions = &facts.versions[name];
            failures.push(format!(
                "FAIL: `{name}` resolves at {} versions {versions:?} in one lock with no `duplicate_reason` recorded",
                versions.len()
            ));
        }
        if !facts.duplicated.contains(name) && duplicate_reason {
            failures.push(format!(
                "FAIL: `{name}` records a duplicate_reason but resolves at a single version; delete the stale reason"
            ));
        }
        let computed = metrics.table();
        let recorded = entry
            .get("metrics")
            .cloned()
            .unwrap_or_else(|| Value::Table(BTreeMap::new()));
        if recorded != computed {
            let (Value::Table(recorded_map), Value::Table(computed_map)) = (&recorded, &computed)
            else {
                failures.push(format!(
                    "FAIL: `{name}` metrics is not a table; run {UPDATE}"
                ));
                continue;
            };
            let drifted: BTreeSet<&String> = recorded_map
                .keys()
                .chain(computed_map.keys())
                .filter(|key| recorded_map.get(*key) != computed_map.get(*key))
                .collect();
            failures.push(format!(
                "FAIL: `{name}` metrics drifted ({}): ledger says {}, the graph says {}; run {UPDATE}",
                drifted.iter().map(|key| key.as_str()).collect::<Vec<_>>().join(", "),
                toml_value(&recorded),
                toml_value(&computed)
            ));
        }
    }
    failures.extend(verdict_failures(packages, facts, resolves)?);
    Ok(failures)
}

/// The resolver over the facts' library roots.
fn resolver(facts: &Facts) -> Result<Homes<'_>, Error> {
    Homes::new(&facts.lib_roots)
}

/// The full ledger verdict and every helpers-ledger home resolving.
pub(super) fn failures(
    evidence: &mut Evidence,
    facts: &Facts,
) -> Result<(Vec<String>, usize), Error> {
    let document = evidence.toml(LEDGER)?;
    let packages = packages(&document)?;
    let mut homes = resolver(facts)?;
    let mut found = ledger_failures(&packages, facts, &mut |path| homes.resolves(path))?;
    let foundation = match super::layers::load(evidence)? {
        Ok(layers) => layers.foundation,
        Err(failure) => {
            found.push(failure);
            return Ok((found, packages.len()));
        }
    };
    let helpers = evidence.toml("helpers-ledger.toml")?;
    let jobs: &[Value] = match helpers.get("job") {
        Some(Value::Array(jobs)) => jobs,
        _ => &[],
    };
    for job in jobs {
        let Value::Table(job) = job else { continue };
        if let Some(Value::Str(package)) = job.get("home_package") {
            if !foundation.contains(package) || !facts.versions.contains_key(package) {
                found.push(format!(
                    "FAIL: the helpers-ledger home_package `{package}` is not a resolved `foundation` package of layers.toml"
                ));
            }
            continue;
        }
        let entries = match job.get("entry_points") {
            Some(Value::Array(entries)) => entries.as_slice(),
            _ => &[],
        };
        for home in job.get("home").into_iter().chain(entries) {
            let Value::Str(home) = home else { continue };
            if !homes.resolves(home)? {
                found.push(format!(
                    "FAIL: the helpers-ledger home `{home}` does not resolve under the native-home resolver the dependency verdicts use"
                ));
            }
        }
    }
    Ok((found, packages.len()))
}

/// Presence and census verdicts only.
pub(super) fn complete(evidence: &mut Evidence) -> Result<super::Outcome, Error> {
    let facts = collect(evidence)?;
    let document = evidence.toml(LEDGER)?;
    let packages = packages(&document)?;
    let mut homes = resolver(&facts)?;
    let mut found = presence_failures(&packages, &facts);
    found.extend(verdict_failures(&packages, &facts, &mut |path| {
        homes.resolves(path)
    })?);
    if !found.is_empty() {
        return Ok(super::Outcome::failed(found));
    }
    let rows: Vec<&Row> = packages
        .iter()
        .filter(|(name, _)| facts.versions.contains_key(*name))
        .map(|(_, row)| row)
        .collect();
    let duplicate = rows
        .iter()
        .filter(|row| row.contains_key("duplicates_native"))
        .count();
    let pending = rows
        .iter()
        .filter(|row| {
            row.contains_key("duplicates_native")
                && row.get("pending_native") == Some(&Value::Bool(true))
        })
        .count();
    let distinct = rows
        .iter()
        .filter(|row| row.contains_key("distinct") && !row.contains_key("duplicates_native"))
        .count();
    Ok(super::Outcome::passed(format!(
        "ledger-complete: all {} external packages carry a census verdict: {distinct} DISTINCT, {duplicate} DUPLICATE ({pending} awaiting their native home)",
        facts.versions.len()
    )))
}

/// Regenerate the metrics without dropping stale rows.
pub(super) fn update_metrics(evidence: &mut Evidence) -> Result<super::Outcome, Error> {
    let facts = collect(evidence)?;
    let text = evidence.text(LEDGER)?;
    let document = evidence.toml(LEDGER)?;
    let (rows, skeletons, stale) = updated(&packages(&document)?, &facts);
    let path = evidence.root().join(LEDGER);
    std::fs::write(&path, head(&text)? + &render(&rows))
        .map_err(|cause| Error::Write { path, cause })?;
    let mut lines: Vec<String> = skeletons
        .iter()
        .map(|name| format!("NEW: `{name}` added as an {UNCATEGORIZED} skeleton; categorize it"))
        .collect();
    lines.extend(stale.iter().map(|name| {
        format!("STALE: `{name}` is no longer resolved by any committed Cargo.lock; its entry was kept — delete it")
    }));
    lines.push(format!(
        "update-metrics: rewrote {} dependency-ledger.toml entries ({} new, {} stale)",
        rows.len(),
        skeletons.len(),
        stale.len()
    ));
    Ok(super::Outcome::passed(lines.join("\n")))
}

/// The graph counts.
pub(super) fn report(evidence: &mut Evidence) -> Result<super::Outcome, Error> {
    let facts = collect(evidence)?;
    let rows = [
        (
            "lockfile packages ([[package]], all committed locks)",
            facts.lock_package_count,
        ),
        (
            "external package names (union of committed locks)",
            facts.versions.len(),
        ),
        (
            "reachable external package ids (union of graphs)",
            facts.reachable_ids.len(),
        ),
        (
            "release graph (normal+build from published crates)",
            facts.release_ids.len(),
        ),
        ("wasm32-unknown-unknown release graph", facts.wasm_ids.len()),
        (
            "dev-only (reachable, outside every release graph)",
            facts.reachable_ids.difference(&facts.release_ids).count(),
        ),
    ];
    let width = rows.iter().map(|(label, _)| label.len()).max().unwrap_or(0);
    Ok(super::Outcome::passed(
        rows.iter()
            .map(|(label, value)| format!("{label:<width$}  {value:>4}"))
            .collect::<Vec<_>>()
            .join("\n"),
    ))
}

/// A miniature metadata document: published member `a`, unpublished member
/// `t`; `a` depends on `x` (which pulls `y`) and, dev-only, on `d` and `t`;
/// `t` depends on `m`, a proc macro with a build script. The wasm variant
/// drops `d`'s edge like a target filter would.
fn fixture_metadata(dev_on_wasm: bool, members: &[&str]) -> Option<Metadata> {
    let package = |id: &str, publish: &str, kinds: &[&str]| {
        let source = if id == "a" || id == "t" {
            "null"
        } else {
            "\"registry+fixture\""
        };
        let targets: Vec<String> = kinds
            .iter()
            .map(|kind| format!(r#"{{"name":"{id}","kind":["{kind}"],"test":true,"src_path":"/{id}/src/lib.rs"}}"#))
            .collect();
        format!(
            r#"{{"id":"{id}","name":"{id}","version":"1.0.0","source":{source},"publish":{publish},"targets":[{}]}}"#,
            targets.join(",")
        )
    };
    let dep = |id: &str, kind: &str| {
        format!(r#"{{"pkg":"{id}","dep_kinds":[{{"kind":{kind},"target":null}}]}}"#)
    };
    let mut a_deps = vec![dep("x", "null"), dep("t", "\"dev\"")];
    if dev_on_wasm {
        a_deps.push(dep("d", "\"dev\""));
    }
    let text = format!(
        r#"{{"workspace_members":[{}],"packages":[{}],"resolve":{{"nodes":[{{"id":"a","deps":[{}]}},{{"id":"t","deps":[{}]}},{{"id":"x","deps":[{}]}},{{"id":"y","deps":[]}},{{"id":"d","deps":[]}},{{"id":"m","deps":[]}}]}}}}"#,
        members
            .iter()
            .map(|member| format!("\"{member}\""))
            .collect::<Vec<_>>()
            .join(","),
        [
            package("a", "null", &["lib"]),
            package("t", "[]", &["lib"]),
            package("x", "null", &["lib"]),
            package("y", "null", &["lib", "custom-build"]),
            package("d", "null", &["lib"]),
            package("m", "null", &["proc-macro", "custom-build"]),
        ]
        .join(","),
        a_deps.join(","),
        dep("m", "null"),
        dep("y", "null"),
    );
    Metadata::parse(purrdf_lex::json::read(&text).ok()?, "fixture").ok()
}

/// Facts for a workspace whose member `a` depends directly on `p` v1 and on
/// `q`, while only `p` v2 (through `q`) reaches `leaf`.
fn two_version_facts() -> Option<Facts> {
    let package = |id: &str, name: &str, version: &str| {
        let source = if id == "a" {
            "null"
        } else {
            "\"registry+fixture\""
        };
        format!(
            r#"{{"id":"{id}","name":"{name}","version":"{version}","source":{source},"publish":null,"targets":[{{"name":"{name}","kind":["lib"],"test":true,"src_path":"/{id}/src/lib.rs"}}]}}"#
        )
    };
    let dep = |id: &str| format!(r#"{{"pkg":"{id}","dep_kinds":[{{"kind":null,"target":null}}]}}"#);
    let node = |id: &str, deps: &[&str]| {
        format!(
            r#"{{"id":"{id}","deps":[{}]}}"#,
            deps.iter().map(|id| dep(id)).collect::<Vec<_>>().join(",")
        )
    };
    let text = format!(
        r#"{{"workspace_members":["a"],"packages":[{}],"resolve":{{"nodes":[{}]}}}}"#,
        [
            package("a", "a", "0.1.0"),
            package("p1", "p", "1.0.0"),
            package("p2", "p", "2.0.0"),
            package("q", "q", "1.0.0"),
            package("leaf", "leaf", "1.0.0"),
        ]
        .join(","),
        [
            node("a", &["p1", "q"]),
            node("p1", &[]),
            node("q", &["p2"]),
            node("p2", &["leaf"]),
            node("leaf", &[]),
        ]
        .join(","),
    );
    let metadata = Metadata::parse(purrdf_lex::json::read(&text).ok()?, "fixture").ok()?;
    let mut lock = "version = 4\n\n[[package]]\nname = \"a\"\nversion = \"0.1.0\"\n".to_owned();
    for (name, version) in [
        ("p", "1.0.0"),
        ("p", "2.0.0"),
        ("q", "1.0.0"),
        ("leaf", "1.0.0"),
    ] {
        let _ = write!(
            lock,
            "\n[[package]]\nname = \"{name}\"\nversion = \"{version}\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n"
        );
    }
    let graph = Graph::new(&metadata, "fixture").ok()?;
    let mut facts = Facts::default();
    merge(&mut facts, &super::fixture_toml(&lock), &graph, &graph);
    Some(facts)
}

fn fixture_lock(extra: &[(&str, &str)]) -> TomlTable {
    let mut text = "version = 4\n".to_owned();
    for name in ["a", "t"] {
        let _ = write!(
            text,
            "\n[[package]]\nname = \"{name}\"\nversion = \"0.1.0\"\n"
        );
    }
    for (name, version) in ["x", "y", "d", "m"]
        .iter()
        .map(|name| (*name, "1.0.0"))
        .chain(extra.iter().copied())
    {
        let _ = write!(
            text,
            "\n[[package]]\nname = \"{name}\"\nversion = \"{version}\"\nsource = \"registry+https://github.com/rust-lang/crates.io-index\"\n"
        );
    }
    super::fixture_toml(&text)
}

fn fixture_facts(extra: &[(&str, &str)]) -> Option<Facts> {
    let full = fixture_metadata(true, &["a", "t"])?;
    let wasm = fixture_metadata(false, &["a", "t"])?;
    let mut facts = Facts::default();
    merge(
        &mut facts,
        &fixture_lock(extra),
        &Graph::new(&full, "fixture").ok()?,
        &Graph::new(&wasm, "fixture").ok()?,
    );
    Some(facts)
}

fn fixture_ledger(facts: &Facts) -> Packages {
    let (mut rows, _, _) = updated(&Packages::new(), facts);
    let set = |rows: &mut Packages, name: &str, fields: &[(&str, Value)]| {
        if let Some(row) = rows.get_mut(name) {
            for (key, value) in fields {
                row.insert((*key).to_owned(), value.clone());
            }
        }
    };
    let text = |value: &str| Value::Str(value.to_owned());
    set(
        &mut rows,
        "x",
        &[
            ("category", text("runtime")),
            ("reason", text("the fixture's direct runtime dependency")),
            ("distinct", text("no first-party code does x's job")),
        ],
    );
    set(
        &mut rows,
        "y",
        &[
            ("category", text("transitive:x")),
            ("reason", text("reached only through x")),
            ("distinct", text("internal to x")),
            ("holder", text("x")),
        ],
    );
    set(
        &mut rows,
        "d",
        &[
            ("category", text("oracle")),
            ("reason", text("the fixture's dev-only oracle")),
            ("duplicates_native", text("fixture_lex::oracle")),
            ("pending_native", Value::Bool(true)),
        ],
    );
    set(
        &mut rows,
        "m",
        &[
            ("category", text("runtime")),
            ("reason", text("the unpublished member's proc macro")),
            ("distinct", text("no first-party code does m's job")),
        ],
    );
    rows
}

const FIXTURE_HOMES: [&str; 2] = ["fixture_lex::scan::find_byte", "fixture_lex::scan"];

fn fixture_resolver(path: &str) -> Result<bool, Error> {
    Ok(FIXTURE_HOMES.contains(&path))
}

/// Edit one fixture row: `None` removes a key.
fn edited(packages: &Packages, edits: &[(&str, &str, Option<Value>)]) -> Packages {
    let mut packages = packages.clone();
    for (name, key, value) in edits {
        if let Some(row) = packages.get_mut(*name) {
            match value {
                Some(value) => {
                    row.insert((*key).to_owned(), value.clone());
                }
                None => {
                    row.remove(*key);
                }
            }
        }
    }
    packages
}

/// Each ledger and verdict refusal beside the neighbour that must pass.
pub(super) fn self_test_cases() -> Vec<(&'static str, bool)> {
    let (Some(facts), Some(injected), Some(duplicated)) = (
        fixture_facts(&[]),
        fixture_facts(&[("intruder", "0.1.0")]),
        fixture_facts(&[("y", "2.0.0")]),
    ) else {
        return vec![("ledger: the fixture graphs build", false)];
    };
    let packages = fixture_ledger(&facts);
    let ledger = |packages: &Packages, facts: &Facts| {
        ledger_failures(packages, facts, &mut fixture_resolver)
            .unwrap_or_else(|error| vec![error.to_string()])
    };
    let verdict = |edits: &[(&str, &str, Option<Value>)], needle: Option<&str>| {
        let found = verdict_failures(&edited(&packages, edits), &facts, &mut fixture_resolver)
            .unwrap_or_else(|error| vec![error.to_string()]);
        match needle {
            None => found.is_empty(),
            Some(needle) => found.iter().any(|message| message.contains(needle)),
        }
    };
    let has = |found: &[String], needle: &str| found.iter().any(|message| message.contains(needle));
    let text = |value: &str| Some(Value::Str(value.to_owned()));
    let expected = [
        (
            "x",
            Metrics {
                direct: true,
                exclusive_closure: 2,
                release: true,
                wasm: true,
                build_script: false,
                proc_macro: false,
            },
        ),
        (
            "y",
            Metrics {
                direct: false,
                exclusive_closure: 0,
                release: true,
                wasm: true,
                build_script: true,
                proc_macro: false,
            },
        ),
        (
            "d",
            Metrics {
                direct: true,
                exclusive_closure: 1,
                release: false,
                wasm: false,
                build_script: false,
                proc_macro: false,
            },
        ),
        (
            "m",
            Metrics {
                direct: true,
                exclusive_closure: 1,
                release: false,
                wasm: false,
                build_script: true,
                proc_macro: true,
            },
        ),
    ];
    let merged = fixture_metadata(true, &["a"]).and_then(|consumer| {
        let graph = Graph::new(&consumer, "fixture").ok()?;
        let local = graph
            .ids
            .iter()
            .position(|id| *id == "t")
            .is_some_and(|t| !graph.external[t]);
        let mut merged = fixture_facts(&[])?;
        merge(&mut merged, &fixture_lock(&[]), &graph, &graph);
        Some(
            local
                && (
                    merged.lock_package_count,
                    merged.reachable_ids.len(),
                    merged.release_ids.len(),
                    merged.wasm_ids.len(),
                ) == (12, 4, 2, 2),
        )
    });
    let ghost = {
        let mut ghost = packages.clone();
        ghost.insert(
            "ghost".to_owned(),
            Row::from([
                ("category".to_owned(), Value::Str("runtime".to_owned())),
                ("reason".to_owned(), Value::Str("gone".to_owned())),
            ]),
        );
        ghost
    };
    let reasoned = edited(
        &packages,
        &[(
            "y",
            "duplicate_reason",
            text("x's two majors resolve side by side"),
        )],
    );
    let drifted = {
        let mut metrics = facts.metrics["x"];
        metrics.wasm = false;
        edited(&packages, &[("x", "metrics", Some(metrics.table()))])
    };
    let (updated_rows, skeletons, stale) = updated(&ghost, &injected);
    let round_trip = crate::toml::parse(&render(&packages))
        .is_ok_and(|document| self::packages(&document).is_ok_and(|parsed| parsed == packages));
    let mut stale_home = facts_with_homes();
    let stale_home_held = stale_home.as_mut().is_some_and(|(facts, _directory)| {
        let packages = fixture_ledger(facts);
        let Ok(mut homes) = resolver(facts) else {
            return false;
        };
        let present = edited(
            &packages,
            &[(
                "d",
                "duplicates_native",
                text("fixture_lex::scan::find_byte"),
            )],
        );
        let absent = edited(
            &packages,
            &[(
                "d",
                "duplicates_native",
                text("fixture_lex::scan::find_bytes"),
            )],
        );
        verdict_failures(&present, facts, &mut |path| homes.resolves(path))
            .is_ok_and(|found| has(&found, "STALE"))
            && verdict_failures(&absent, facts, &mut |path| homes.resolves(path))
                .is_ok_and(|found| found.is_empty())
    });
    vec![
        (
            "ledger: fixture metrics are what the graph says",
            expected
                .iter()
                .all(|(name, metrics)| facts.metrics.get(*name) == Some(metrics)),
        ),
        (
            "ledger: fixture report counts are (6, 4, 2, 2)",
            (
                facts.lock_package_count,
                facts.reachable_ids.len(),
                facts.release_ids.len(),
                facts.wasm_ids.len(),
            ) == (6, 4, 2, 2),
        ),
        (
            "ledger: a second lock's shared ids union and a local path stays first-party",
            merged == Some(true),
        ),
        (
            "ledger: the complete fixture ledger passes",
            ledger(&packages, &facts).is_empty(),
        ),
        (
            "ledger: an unlisted resolved package fails",
            has(&ledger(&packages, &injected), "`intruder`"),
        ),
        (
            "ledger: a listed package no lock resolves fails",
            has(&ledger(&ghost, &facts), "`ghost`"),
        ),
        (
            "ledger: a duplicate version without a reason fails",
            has(&ledger(&packages, &duplicated), "duplicate_reason"),
        ),
        (
            "ledger: a duplicate version with a reason passes",
            ledger(&reasoned, &duplicated).is_empty(),
        ),
        (
            "ledger: a duplicate_reason with no duplicate fails",
            has(&ledger(&reasoned, &facts), "stale reason"),
        ),
        (
            "ledger: metrics drift fails",
            has(&ledger(&drifted, &facts), "drifted"),
        ),
        (
            "ledger: an uncategorized skeleton fails",
            has(
                &ledger(
                    &edited(&packages, &[("x", "category", text(UNCATEGORIZED))]),
                    &facts,
                ),
                "uncategorized",
            ),
        ),
        (
            "ledger: a wrong transitive owner fails",
            has(
                &ledger(
                    &edited(&packages, &[("y", "category", text("transitive:d"))]),
                    &facts,
                ),
                "closure reaches it",
            ),
        ),
        (
            "ledger: a direct category on a transitive row fails",
            has(
                &ledger(
                    &edited(&packages, &[("y", "category", text("runtime"))]),
                    &facts,
                ),
                "must be transitive",
            ),
        ),
        (
            "ledger: a transitive category on a direct row fails",
            has(
                &ledger(
                    &edited(&packages, &[("x", "category", text("transitive:x"))]),
                    &facts,
                ),
                "must be one of",
            ),
        ),
        (
            "ledger: update-metrics keeps a stale row and adds an UNCATEGORIZED skeleton",
            skeletons == ["intruder"]
                && stale == ["ghost"]
                && updated_rows.contains_key("ghost")
                && updated_rows
                    .get("intruder")
                    .and_then(|row| string(row, "category"))
                    == Some(UNCATEGORIZED),
        ),
        ("ledger: the rendered section round-trips", round_trip),
        (
            "ledger: carriage returns and control characters survive a rewrite",
            crate::toml::parse(&format!("k = {}\n", toml_string("a\rb\u{1}c\\d\"e"))).is_ok_and(
                |document| document.get("k") == Some(&Value::Str("a\rb\u{1}c\\d\"e".to_owned())),
            ),
        ),
        (
            "ledger: no verdict fails",
            verdict(&[("x", "distinct", None)], Some("no census verdict")),
        ),
        (
            "ledger: a DISTINCT reason passes",
            verdict(&[("x", "distinct", text("a reason"))], None),
        ),
        (
            "ledger: two verdicts fail",
            verdict(
                &[
                    ("x", "duplicates_native", text("fixture_lex::oracle")),
                    ("x", "pending_native", Some(Value::Bool(true))),
                ],
                Some("both DISTINCT"),
            ),
        ),
        (
            "ledger: an empty DISTINCT reason fails",
            verdict(
                &[("x", "distinct", text("  "))],
                Some("DISTINCT with no reason"),
            ),
        ),
        (
            "ledger: a settled DUPLICATE with no home fails",
            verdict(&[("d", "pending_native", None)], Some("does not resolve")),
        ),
        (
            "ledger: pending_native = false is a settled DUPLICATE",
            verdict(
                &[("d", "pending_native", Some(Value::Bool(false)))],
                Some("does not resolve"),
            ),
        ),
        (
            "ledger: a pending DUPLICATE with no home passes",
            verdict(&[("d", "pending_native", Some(Value::Bool(true)))], None),
        ),
        (
            "ledger: a settled DUPLICATE still depended on directly fails",
            verdict(
                &[
                    ("x", "distinct", None),
                    (
                        "x",
                        "duplicates_native",
                        text("fixture_lex::scan::find_byte"),
                    ),
                ],
                Some("still depends on it directly"),
            ),
        ),
        (
            "ledger: a settled DUPLICATE only a holder keeps passes",
            verdict(
                &[
                    ("y", "distinct", None),
                    (
                        "y",
                        "duplicates_native",
                        text("fixture_lex::scan::find_byte"),
                    ),
                ],
                None,
            ),
        ),
        (
            "ledger: pending_native with an existing home is STALE",
            verdict(
                &[("d", "duplicates_native", text("fixture_lex::scan"))],
                Some("STALE"),
            ),
        ),
        (
            "ledger: pending_native with a home still to be written passes",
            verdict(
                &[("d", "duplicates_native", text("fixture_lex::json"))],
                None,
            ),
        ),
        (
            "ledger: pending_native on a DISTINCT row fails",
            verdict(
                &[("x", "pending_native", Some(Value::Bool(true)))],
                Some("without duplicates_native"),
            ),
        ),
        (
            "ledger: a non-boolean pending_native fails",
            verdict(&[("d", "pending_native", text("yes"))], Some("non-boolean")),
        ),
        (
            "ledger: a home that is not a Rust path fails",
            verdict(
                &[("d", "duplicates_native", text("fixture lex::json"))],
                Some("is not a Rust path"),
            ),
        ),
        (
            "ledger: a transitive row with no holder fails",
            verdict(
                &[("y", "holder", None)],
                Some("must name the direct dependency"),
            ),
        ),
        (
            "ledger: a holder on a direct row fails",
            verdict(
                &[("x", "holder", text("d"))],
                Some("depends on it directly"),
            ),
        ),
        (
            "ledger: a holder that does not reach fails",
            verdict(
                &[("y", "holder", text("d"))],
                Some("not a direct dependency whose closure"),
            ),
        ),
        (
            "ledger: a holder closure is seeded by the directly depended version only",
            two_version_facts().is_some_and(|facts| {
                let reaches = |holder: &str| {
                    facts
                        .closure_of_direct
                        .get(holder)
                        .is_some_and(|closure| closure.contains("leaf"))
                };
                !reaches("p") && reaches("q")
            }),
        ),
        (
            "ledger: update-metrics refuses a missing or repeated marker and keeps one",
            head("authored\n").is_err()
                && head(&format!("{MARKER}\n{MARKER}\n")).is_err()
                && head(&format!("authored\n\n{MARKER}\ntables\n"))
                    .is_ok_and(|head| head == "authored\n\n"),
        ),
        (
            "ledger: the gate's own resolver finds a STALE pending home and accepts an absent one",
            stale_home_held,
        ),
    ]
}

/// Fixture facts whose library roots are a written crate tree.
fn facts_with_homes() -> Option<(Facts, purrdf_testkit::TempDir)> {
    let directory = purrdf_testkit::TempDir::for_unit_test().ok()?;
    let src = directory.path().join("lex/src");
    std::fs::create_dir_all(&src).ok()?;
    std::fs::write(src.join("lib.rs"), "pub mod scan;\n").ok()?;
    std::fs::write(
        src.join("scan.rs"),
        "pub fn find_byte(haystack: &[u8], needle: u8) -> Option<usize> { None }\n",
    )
    .ok()?;
    let mut facts = fixture_facts(&[])?;
    facts.lib_roots = BTreeMap::from([(
        "fixture_lex".to_owned(),
        BTreeSet::from([src.join("lib.rs")]),
    )]);
    Some((facts, directory))
}
