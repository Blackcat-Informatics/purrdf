// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Evidence that every helper claim names a live definition and workload.
use super::{domains, grammar, item};
use crate::{
    census,
    ledger::Ledger,
    source::{self, Disk, Tree, Workspace},
    toml::Value,
};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use syn::{spanned::Spanned, visit::Visit};

#[derive(Default)]
pub(super) struct Tracked {
    pub(super) manifests: BTreeSet<String>,
    pub(super) sources: BTreeSet<String>,
}

impl Tracked {
    pub(super) fn contains_source_under(&self, directory: &str) -> bool {
        let prefix = format!("{directory}/");
        self.sources
            .range::<str, _>((
                std::ops::Bound::Included(prefix.as_str()),
                std::ops::Bound::Unbounded,
            ))
            .next()
            .is_some_and(|path| path.starts_with(&prefix))
    }

    pub(super) fn read(root: &Path) -> Result<Self, String> {
        let output = std::process::Command::new("git")
            .current_dir(root)
            .args([
                "ls-files",
                "-z",
                "--cached",
                "--others",
                "--exclude-standard",
                "--",
                "crates",
                "bindings",
            ])
            .output()
            .map_err(|e| format!("git ls-files: {e}"))?;
        if !output.status.success() {
            return Err(format!(
                "git ls-files: {}",
                String::from_utf8_lossy(&output.stderr)
            ));
        }
        let mut paths = Self::default();
        for path in std::str::from_utf8(&output.stdout)
            .map_err(|e| e.to_string())?
            .split_terminator('\0')
        {
            if let Some(dir) = path.strip_suffix("/Cargo.toml") {
                paths.manifests.insert(dir.into());
            } else if Path::new(path).extension().is_some_and(|ext| ext == "rs") {
                paths.sources.insert(path.into());
            }
        }
        Ok(paths)
    }

    pub(super) fn includes(
        &self,
        path: &str,
        file: &syn::File,
        scopes: &source::FileScopes,
        findings: &mut Vec<String>,
    ) {
        let directory = Path::new(path).parent().unwrap_or_else(|| Path::new(""));
        let package = directory
            .ancestors()
            .find(|p| p.to_str().is_some_and(|dir| self.manifests.contains(dir)));
        for (base, scope) in scopes {
            Includes {
                path,
                scope: scope.clone(),
                directory: base.clone(),
                explicit_base: directory.to_str(),
                package,
                findings,
            }
            .visit_file(file);
        }
    }
}

struct Includes<'a> {
    path: &'a str,
    scope: source::ModuleScope,
    directory: String,
    explicit_base: Option<&'a str>,
    package: Option<&'a Path>,
    findings: &'a mut Vec<String>,
}

impl Visit<'_> for Includes<'_> {
    fn visit_item_mod(&mut self, item: &syn::ItemMod) {
        let paths = match self.scope.module_paths(
            &self.directory,
            self.explicit_base.unwrap_or(&self.directory),
            item,
            self.path,
        ) {
            Ok(directory) => directory,
            Err(error) => {
                self.findings.push(format!(
                    "{}:{}: {error}",
                    self.path,
                    item.span().start().line
                ));
                return;
            }
        };
        for source::ModulePath {
            directory,
            explicit,
            scope,
        } in paths
        {
            if explicit
                && !self
                    .package
                    .is_some_and(|package| Path::new(&directory).starts_with(package))
            {
                self.findings.push(format!(
                    "{}:{}: #[path] {directory} leaves its crate {:?}",
                    self.path,
                    item.span().start().line,
                    self.package
                ));
            }
            if let Some((_, items)) = &item.content {
                let outer = std::mem::replace(&mut self.directory, directory);
                let enclosing = std::mem::replace(&mut self.scope, scope);
                let base = self.explicit_base.take();
                for child in items {
                    self.visit_item(child);
                }
                self.scope = enclosing;
                self.explicit_base = base;
                self.directory = outer;
            }
        }
    }
    fn visit_macro(&mut self, node: &syn::Macro) {
        super::macros::visit(self, node);
    }
}

fn sites(tree: &dyn Tree) -> Result<BTreeMap<String, BTreeSet<String>>, String> {
    const MANIFEST: &str = "scripts/simd-asm-manifest.toml";
    let text = tree.read(MANIFEST).map_err(|e| e.to_string())?;
    let document = crate::toml::parse_manifest(&text).map_err(|e| format!("{MANIFEST}: {e}"))?;
    let Some(Value::Array(rows)) = document.get("site") else {
        return Err(format!("{MANIFEST}: missing sites"));
    };
    let mut sites = BTreeMap::new();
    for row in rows {
        let Value::Table(site) = row else {
            return Err(format!("{MANIFEST}: invalid site"));
        };
        let Some(Value::Str(id)) = site.get("id") else {
            return Err(format!("{MANIFEST}: missing site id"));
        };
        let mut owners = BTreeSet::new();
        if let Some(Value::Array(measures)) = site.get("measure") {
            for measure in measures {
                let Value::Table(measure) = measure else {
                    return Err(format!("{MANIFEST}: invalid measure for {id}"));
                };
                let Some(Value::Str(owner)) = measure.get("crate") else {
                    return Err(format!("{MANIFEST}: missing crate for {id}"));
                };
                owners.insert(owner.clone());
            }
        }
        sites.insert(id.clone(), owners);
    }
    Ok(sites)
}

pub(super) fn check(
    tree: &Disk,
    ledger: &Ledger,
    workspace: &Workspace,
    grammar: &grammar::Grammar,
    domains: &domains::Domains,
    findings: &mut Vec<String>,
) -> Result<(), Box<dyn std::error::Error>> {
    let (benches, banned) = crate::cargo_policy::job_evidence(&tree.root)?;
    let sites = sites(tree)?;
    findings.extend(census::group_findings(workspace, ledger));
    let grouped: BTreeSet<_> = census::isomorphic_groups(workspace)
        .into_iter()
        .chain(census::shim_groups(workspace))
        .flat_map(|g| g.members)
        .map(|i| workspace.units[i].symbol.as_str())
        .collect();
    for job in &ledger.jobs {
        let id = &job.id;
        let home = match census::home(job, workspace) {
            Ok(home) => home,
            Err(error) => {
                findings.push(error);
                continue;
            }
        };
        let prefix = home.symbol.split("::").next().unwrap_or_default();
        let mut fail =
            |detail: String| findings.push(format!("helpers-ledger.toml job {id}: {detail}"));
        for point in &job.entry_points {
            if !census::reaches(job, workspace, point) {
                fail(format!("entry point {point} does not resolve"));
            }
        }
        for vector in &job.vectors {
            if !tree.root.join(vector).is_file() {
                fail(format!("missing vectors file {vector}"));
            }
        }
        for bench in &job.benches {
            if !benches.contains(bench) {
                fail(format!("unknown bench target {bench}"));
            }
        }
        for site in &job.sites {
            if !sites
                .get(site)
                .is_some_and(|owners| owners.len() == 1 && owners.contains(prefix))
            {
                fail(format!(
                    "site {site} must measure only {prefix} in scripts/simd-asm-manifest.toml"
                ));
            }
        }
        for dep in &job.replaces {
            if !banned.contains(&dep.as_str()) {
                fail(format!(
                    "replaces_external {dep} is absent from the Cargo ban list"
                ));
            }
        }
        let matches = census::matches(job, workspace, &home.package);
        for row in &job.variants {
            let Some(symbol) = workspace.resolve(&row.symbol) else {
                fail(format!("variant {} does not resolve", row.symbol));
                continue;
            };
            let def = &workspace.definitions[&symbol];
            if def.file != row.file {
                fail(format!(
                    "variant {symbol} is defined in {} instead of {}",
                    def.file, row.file
                ));
            }
            if !workspace
                .resolve(&row.anchor)
                .is_some_and(|name| workspace.definitions[&name].documented)
            {
                fail(format!(
                    "variant {symbol} needs documented anchor {}",
                    row.anchor
                ));
            }
            let live = match row.detector.as_str() {
                "isomorphic" => grouped.contains(symbol.as_str()),
                "forbidden" => matches.iter().any(|hit| {
                    hit.variant
                        && (hit.symbol == symbol
                            || hit.file == row.file && item(&hit.symbol) == item(&row.symbol))
                }),
                domains::BARE | domains::SHARED => {
                    domains.matched(&row.file, &row.detector, item(&row.symbol))
                }
                rule if grammar::IRI_RULES.contains(&rule) => grammar
                    .matched
                    .contains(&(row.file.clone(), row.detector.clone())),
                rule => {
                    fail(format!("unknown detector {rule}"));
                    continue;
                }
            };
            if !live {
                fail(format!(
                    "stale {} variant {symbol} at {}",
                    row.detector, row.file
                ));
            }
        }
        for fingerprint in &job.forbidden.fingerprints {
            if (fingerprint.starts_with("body:") || fingerprint.starts_with("shim:"))
                && !matches
                    .iter()
                    .any(|hit| hit.reasons.contains(&format!("fingerprint {fingerprint}")))
            {
                fail(format!("stale fingerprint {fingerprint}"));
            }
        }
        if !job.enforced && census::copies(&matches) == 0 {
            fail("no external copies remain. Set enforced = true".to_owned());
        }
        if job.enforced {
            for hit in matches {
                if !hit.in_home && !hit.variant {
                    fail(format!(
                        "{}:{} {} outside {}: {}",
                        hit.file,
                        hit.line,
                        hit.symbol,
                        home.symbol,
                        hit.reasons.join(", ")
                    ));
                }
            }
        }
    }
    Ok(())
}
