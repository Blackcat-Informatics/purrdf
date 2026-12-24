// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Independently selectable policy families share the census source walk.
mod domains;
mod exceptions;
pub(crate) mod fixtures;
mod shared;

fn under_target(path: &str) -> bool {
    path.split('/').any(|component| component == "target")
}

fn item(symbol: &str) -> &str {
    symbol.rsplit("::").next().unwrap_or(symbol)
}
mod grammar;
mod macros;
mod reports;
mod storage;

use crate::{
    ledger::Ledger,
    source::{Discovery, Disk, FileScopes, ModuleScope, Tree, Workspace},
};
use std::{collections::BTreeSet, path::Path, process::ExitCode};

const IRI: &str = "iri-resolver-singleton";
const TERMINALS: &str = "terminal-predicates";
const REWINDS: &str = "serializer-rewinds";
const THREADS: &str = "thread-locals";
const HASH: &str = "hash-domains";
const SHARED: &str = "shared-helpers";
const RULES: [&str; 6] = [IRI, TERMINALS, REWINDS, THREADS, HASH, SHARED];

struct Policy<'a> {
    ledger: &'a Ledger,
    selected: BTreeSet<&'a str>,
    tracked: shared::Tracked,
    domains: domains::Domains,
    grammar: grammar::Grammar,
    storage: storage::Storage,
    files: BTreeSet<String>,
    findings: Vec<String>,
}

impl Policy<'_> {
    fn scan(
        &mut self,
        path: &str,
        file: &syn::File,
        origins: Option<FileScopes>,
    ) -> Result<(), Discovery> {
        if !self.files.insert(path.to_owned()) {
            return Err(Discovery::Invalid {
                path: path.into(),
                message: "duplicate source read".into(),
            });
        }
        if self.tracked.sources.remove(path) {
            // Tracked sources outside the declared module graph are still
            // checked. Only those files start without a parent condition.
            let scopes = if let Some(scopes) = origins {
                scopes
            } else if let Some(scope) = ModuleScope::default().with_attrs(path, &file.attrs)? {
                let (dir, leaf) = path.rsplit_once('/').unwrap_or(("", path));
                let directory = if matches!(leaf, "lib.rs" | "main.rs" | "mod.rs") {
                    dir
                } else {
                    path.trim_end_matches(".rs")
                };
                FileScopes::from([(directory.into(), scope)])
            } else {
                FileScopes::new()
            };
            if self.selected.contains(SHARED) {
                self.tracked
                    .includes(path, file, &scopes, &mut self.findings);
            }
            self.domains.scan(path, file, scopes)?;
        }
        if !path
            .split('/')
            .any(|part| part.starts_with('.') || part == "node_modules")
        {
            self.grammar
                .scan(path, file, &self.selected, self.ledger, &mut self.findings);
        }
        self.storage.scan(
            path,
            file,
            self.selected.contains(THREADS),
            self.selected.contains(REWINDS),
            &mut self.findings,
        );
        Ok(())
    }

    fn extra(
        &mut self,
        tree: &dyn Tree,
        directory: &str,
        workspace: &mut Workspace,
    ) -> Result<(), Discovery> {
        for (entry, is_dir) in tree.list(directory)? {
            let path = if directory.is_empty() {
                entry.clone()
            } else {
                format!("{directory}/{entry}")
            };
            if is_dir {
                if (!entry.starts_with('.') && entry != "node_modules")
                    || path.starts_with("crates/") && self.selected.contains(THREADS)
                    || self.tracked.contains_source_under(&path)
                {
                    self.extra(tree, &path, workspace)?;
                }
            } else if Path::new(&path).extension().is_some_and(|ext| ext == "rs")
                && !self.files.contains(&path)
                && (!under_target(&path)
                    || self.tracked.sources.contains(&path)
                    || self.selected.contains(REWINDS) && storage::rewind_source(&path))
            {
                let source = workspace.counts.parse(&path, tree.read_source(&path)?)?;
                self.scan(&path, &source.syntax, None)?;
            }
        }
        Ok(())
    }
}

pub(crate) fn run(
    tree: &Disk,
    ledger: &Ledger,
    selected: &[String],
) -> Result<ExitCode, Box<dyn std::error::Error>> {
    if let [family, report] = selected
        && family == TERMINALS
        && matches!(report.as_str(), "--census" | "--census-refusals")
    {
        return Ok(reports::run(tree, report == "--census-refusals")?);
    }
    let mut rules = BTreeSet::new();
    let mut action = None;
    for name in selected {
        if matches!(name.as_str(), "--list" | "--write-readme") {
            if action.replace(name.as_str()).is_some() {
                return Err("give one domain action".into());
            }
            continue;
        }
        if !RULES.contains(&name.as_str()) {
            return Err(format!(
                "unknown source policy {name}. Expected {}",
                RULES.join(", ")
            )
            .into());
        }
        rules.insert(name.as_str());
    }
    if rules.is_empty() {
        rules.extend(RULES);
    }
    if action.is_some() && (rules.len() != 1 || !rules.contains(HASH)) {
        return Err("domain actions require hash-domains alone".into());
    }
    let mut policy = Policy {
        tracked: if rules.contains(SHARED) || rules.contains(HASH) {
            shared::Tracked::read(&tree.root)?
        } else {
            shared::Tracked::default()
        },
        domains: domains::Domains::default(),
        ledger,
        selected: rules,
        grammar: grammar::Grammar::default(),
        storage: storage::Storage::default(),
        files: BTreeSet::new(),
        findings: Vec::new(),
    };
    let mut workspace = Workspace::inspect(
        tree,
        policy.selected.contains(SHARED),
        &mut |path, file, scopes| policy.scan(path, file, scopes),
    )?;
    policy.findings.append(&mut workspace.errors);
    policy.extra(tree, "", &mut workspace)?;
    policy.grammar.finish(
        policy.selected.contains(IRI),
        policy.selected.contains(TERMINALS),
        ledger,
        &mut policy.findings,
    );
    policy.storage.finish(
        policy.selected.contains(THREADS),
        policy.selected.contains(REWINDS),
        &mut policy.findings,
    );
    if let Some(path) = policy.tracked.sources.first() {
        return Err(format!("{path}: git source absent from inventory").into());
    }
    if policy.selected.contains(HASH) || policy.selected.contains(SHARED) {
        let mut hits = Vec::new();
        policy.domains.finish(
            ledger,
            tree,
            policy.selected.contains(HASH),
            action,
            &mut hits,
            &mut policy.findings,
        )?;
        workspace.rule_hits.extend(hits);
    }
    if policy.selected.contains(SHARED) {
        shared::check(
            tree,
            ledger,
            &workspace,
            &policy.grammar,
            &policy.domains,
            &mut policy.findings,
        )?;
    }
    if !policy.findings.is_empty() {
        return Err(format!(
            "{} source policy findings:\n{}",
            policy.findings.len(),
            policy.findings.join("\n")
        )
        .into());
    }
    eprintln!(
        "source-policy: {} rules, {} files, {} source reads, {} syntax parses, {} capacity token scans",
        policy.selected.len(),
        policy.files.len(),
        workspace.counts.reads,
        workspace.counts.parses,
        workspace.capacity_sources.len()
    );
    Ok(ExitCode::SUCCESS)
}
