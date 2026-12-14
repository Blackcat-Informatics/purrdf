// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The dependency paths of one package in a Cargo lock. An exception names one path, so a
//! finding is accepted only when every path that reaches the package has its own exception. A
//! package with more paths than a reviewer can judge one by one is refused.

use crate::toml::{self, Value};
use std::collections::{BTreeMap, BTreeSet};

/// The most dependency paths one package may have. Above it the audit fails, because an exception
/// per path no longer lets a reviewer judge each route.
const MAX_PATHS: usize = 128;
/// The most dependents the walk visits, so a pathological graph fails instead of running away.
const MAX_STEPS: usize = 1_000_000;

struct Package {
    name: String,
    version: String,
    dependencies: Vec<usize>,
}

/// Every dependency path of `name version`: each simple chain from a workspace root, rendered as
/// `root@version > ... > name@version`, so an exception covers exactly the route it names. Roots are the packages
/// without a registry or git source. More than [`MAX_PATHS`] paths is an error.
pub(crate) fn affected_paths(lock: &str, name: &str, version: &str) -> Result<Vec<String>, String> {
    let document = toml::parse(lock).map_err(|error| format!("Cargo lock: {error}"))?;
    let Some(Value::Array(entries)) = document.get("package") else {
        return Err("Cargo lock: no `package` array".to_owned());
    };
    let mut roots = Vec::new();
    let mut packages = Vec::new();
    let mut raw: Vec<Vec<&str>> = Vec::new();
    for entry in entries {
        let Value::Table(table) = entry else {
            return Err("Cargo lock: a package is not a table".to_owned());
        };
        let (Some(Value::Str(package)), Some(Value::Str(release))) =
            (table.get("name"), table.get("version"))
        else {
            return Err("Cargo lock: a package without a name and version".to_owned());
        };
        if !table.contains_key("source") {
            roots.push(packages.len());
        }
        raw.push(match table.get("dependencies") {
            None => Vec::new(),
            Some(Value::Array(list)) => list
                .iter()
                .map(|item| match item {
                    Value::Str(text) => Ok(text.as_str()),
                    _ => Err(format!(
                        "Cargo lock: a dependency of {package} is not a string"
                    )),
                })
                .collect::<Result<_, _>>()?,
            Some(_) => {
                return Err(format!(
                    "Cargo lock: dependencies of {package} are not an array"
                ));
            }
        });
        packages.push(Package {
            name: package.clone(),
            version: release.clone(),
            dependencies: Vec::new(),
        });
    }
    let mut by_name: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (index, package) in packages.iter().enumerate() {
        by_name.entry(package.name.clone()).or_default().push(index);
    }
    let mut resolved = Vec::with_capacity(packages.len());
    for (index, dependencies) in raw.iter().enumerate() {
        let mut edges = Vec::new();
        for dependency in dependencies {
            let mut words = dependency.split(' ');
            let wanted = words.next().unwrap_or_default();
            let release = words.next();
            let candidates: Vec<usize> = by_name
                .get(wanted)
                .into_iter()
                .flatten()
                .copied()
                .filter(|&candidate| {
                    release.is_none_or(|release| packages[candidate].version == release)
                })
                .collect();
            let [target] = candidates[..] else {
                return Err(format!(
                    "Cargo lock: the dependency `{dependency}` of {} does not name exactly one package",
                    packages[index].name
                ));
            };
            edges.push(target);
        }
        resolved.push(edges);
    }
    for (package, edges) in packages.iter_mut().zip(resolved) {
        package.dependencies = edges;
    }
    let targets: Vec<usize> = by_name
        .get(name)
        .into_iter()
        .flatten()
        .copied()
        .filter(|&index| packages[index].version == version)
        .collect();
    let [target] = targets[..] else {
        return Err(format!(
            "Cargo lock: {name} {version} is not locked exactly once"
        ));
    };
    let mut dependents: Vec<Vec<usize>> = vec![Vec::new(); packages.len()];
    for (index, package) in packages.iter().enumerate() {
        for &dependency in &package.dependencies {
            dependents[dependency].push(index);
        }
    }
    // Every simple chain from a workspace root, found by walking the dependents upward from the
    // package. A root that another root depends on starts a chain of its own and the walk goes on.
    let too_many = || {
        format!(
            "Cargo lock: {name} {version} is reached through more than {MAX_PATHS} dependency paths; an exception cannot name each one. Move to a fixed version instead of excepting it"
        )
    };
    let mut is_root = vec![false; packages.len()];
    for &root in &roots {
        is_root[root] = true;
    }
    let mut paths = BTreeSet::new();
    let mut on_chain = vec![false; packages.len()];
    let mut chain = vec![target];
    let mut cursor = vec![0_usize];
    on_chain[target] = true;
    let mut steps = 0_usize;
    let mut enter = true;
    while let Some(&node) = chain.last() {
        if enter && is_root[node] {
            let nodes: Vec<String> = chain
                .iter()
                .rev()
                .map(|&at| format!("{}@{}", packages[at].name, packages[at].version))
                .collect();
            paths.insert(nodes.join(" > "));
            if paths.len() > MAX_PATHS {
                return Err(too_many());
            }
        }
        enter = false;
        let top = chain.len() - 1;
        if let Some(&parent) = dependents[node].get(cursor[top]) {
            cursor[top] += 1;
            steps += 1;
            if steps > MAX_STEPS {
                return Err(too_many());
            }
            if !on_chain[parent] {
                on_chain[parent] = true;
                chain.push(parent);
                cursor.push(0);
                enter = true;
            }
        } else {
            on_chain[node] = false;
            chain.pop();
            cursor.pop();
        }
    }
    if paths.is_empty() {
        return Err(format!(
            "Cargo lock: {name} {version} is not reachable from any workspace root"
        ));
    }
    Ok(paths.into_iter().collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fmt::Write as _;

    const LOCK: &str = r#"
[[package]]
name = "app"
version = "1.0.0"
dependencies = ["parser", "renderer"]

[[package]]
name = "parser"
version = "1.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
dependencies = ["foo 1.2.3"]

[[package]]
name = "renderer"
version = "1.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
dependencies = ["foo 1.2.3", "foo 2.0.0"]

[[package]]
name = "foo"
version = "1.2.3"
source = "registry+https://github.com/rust-lang/crates.io-index"

[[package]]
name = "foo"
version = "2.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
"#;

    const TWO_ROOTS: &str = r#"
[[package]]
name = "app"
version = "1.0.0"
dependencies = ["parser"]

[[package]]
name = "server"
version = "1.0.0"
dependencies = ["parser"]

[[package]]
name = "parser"
version = "1.0.0"
source = "registry+https://github.com/rust-lang/crates.io-index"
dependencies = ["foo"]

[[package]]
name = "foo"
version = "1.2.3"
source = "registry+https://github.com/rust-lang/crates.io-index"
"#;

    #[test]
    fn a_shared_intermediate_reached_from_two_roots_yields_a_path_per_root() {
        assert_eq!(
            affected_paths(TWO_ROOTS, "foo", "1.2.3").expect("paths"),
            [
                "app@1.0.0 > parser@1.0.0 > foo@1.2.3",
                "server@1.0.0 > parser@1.0.0 > foo@1.2.3"
            ]
        );
    }

    #[test]
    fn each_route_to_a_vulnerable_package_needs_its_own_exception() {
        let entry = |path: &str| {
            format!(
                "[[exception]]\nadvisory = \"RUSTSEC-2099-0001\"\necosystem = \"crates.io\"\npackage = \"foo\"\nversion = \"1.2.3\"\nlockfile = \"Cargo.lock\"\ndependency_path = \"{path}\"\ncompensating_control = \"Only the command line reaches the parser.\"\nowner = \"release engineering\"\ngranted = \"2026-12-01\"\nexpires = \"2027-01-15\"\n\n"
            )
        };
        let today = crate::date::Day::parse("2026-12-12").expect("date");
        let finding = crate::findings::Finding {
            advisory: "RUSTSEC-2099-0001".to_owned(),
            aliases: Vec::new(),
            ecosystem: "crates.io".to_owned(),
            package: "foo".to_owned(),
            version: "1.2.3".to_owned(),
            lockfile: "Cargo.lock".to_owned(),
            paths: affected_paths(TWO_ROOTS, "foo", "1.2.3").expect("paths"),
        };
        let one_route =
            crate::exceptions::parse(&entry("app@1.0.0 > parser@1.0.0 > foo@1.2.3"), today)
                .expect("ledger");
        let mut used = vec![false; one_route.len()];
        assert_eq!(
            finding.unaccepted(&one_route, &mut used),
            ["server@1.0.0 > parser@1.0.0 > foo@1.2.3"],
            "an exception for one route does not accept the other"
        );
        let both = crate::exceptions::parse(
            &(entry("app@1.0.0 > parser@1.0.0 > foo@1.2.3")
                + &entry("server@1.0.0 > parser@1.0.0 > foo@1.2.3")),
            today,
        )
        .expect("ledger");
        let mut used = vec![false; both.len()];
        assert_eq!(finding.unaccepted(&both, &mut used), [] as [&str; 0]);
        assert_eq!(used, [true, true]);
    }

    /// A chain of `width` layers of two packages each, so the paths double per layer.
    fn ladder(layers: usize) -> String {
        let registry = "registry+https://github.com/rust-lang/crates.io-index";
        let mut lock = String::from(
            "[[package]]\nname = \"app\"\nversion = \"1.0.0\"\ndependencies = [\"a0\", \"b0\"]\n",
        );
        for layer in 0..layers {
            let next = if layer + 1 == layers {
                "\"foo\"".to_owned()
            } else {
                format!("\"a{0}\", \"b{0}\"", layer + 1)
            };
            for side in ["a", "b"] {
                write!(
                    lock,
                    "\n[[package]]\nname = \"{side}{layer}\"\nversion = \"1.0.0\"\nsource = \"{registry}\"\ndependencies = [{next}]\n"
                )
                .expect("a string accepts text");
            }
        }
        write!(
            lock,
            "\n[[package]]\nname = \"foo\"\nversion = \"1.2.3\"\nsource = \"{registry}\"\n"
        )
        .expect("a string accepts text");
        lock
    }

    #[test]
    fn more_paths_than_the_bound_fail_and_a_count_at_the_bound_succeeds() {
        // Seven layers give 2^7 = 128 paths, the bound; eight give 256.
        let at_bound = affected_paths(&ladder(7), "foo", "1.2.3").expect("at the bound");
        assert_eq!(at_bound.len(), MAX_PATHS);
        let error = affected_paths(&ladder(8), "foo", "1.2.3").expect_err("over the bound");
        assert!(error.contains("foo 1.2.3"), "{error}");
    }

    #[test]
    fn every_route_into_one_version_is_a_path_and_another_version_is_not_confused_with_it() {
        assert_eq!(
            affected_paths(LOCK, "foo", "1.2.3").expect("paths"),
            [
                "app@1.0.0 > parser@1.0.0 > foo@1.2.3",
                "app@1.0.0 > renderer@1.0.0 > foo@1.2.3"
            ]
        );
        assert_eq!(
            affected_paths(LOCK, "foo", "2.0.0").expect("paths"),
            ["app@1.0.0 > renderer@1.0.0 > foo@2.0.0"]
        );
    }

    #[test]
    fn an_absent_version_and_an_ambiguous_dependency_are_refused() {
        assert!(affected_paths(LOCK, "foo", "1.2").is_err());
        assert!(affected_paths(&LOCK.replace("\"foo 2.0.0\"", "\"foo\""), "foo", "1.2.3").is_err());
    }
}
