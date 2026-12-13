// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The dependency paths of one package in a Cargo lock. An exception names one path, so a
//! finding is accepted only when every path that reaches the package has its own exception.

use crate::toml::{self, Value};
use std::collections::{BTreeMap, BTreeSet, VecDeque};

struct Package {
    name: String,
    version: String,
    dependencies: Vec<usize>,
}

/// The reverse reachability of `name version`: for each distinct package that depends on it, the
/// shortest chain from a workspace root, rendered as `root > ... > name`. Roots are the packages
/// without a registry or git source.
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
    // Shortest chains from the roots, breadth first in lock order.
    let mut parent: Vec<Option<usize>> = vec![None; packages.len()];
    let mut reached = vec![false; packages.len()];
    let mut queue: VecDeque<usize> = VecDeque::new();
    for &root in &roots {
        reached[root] = true;
        queue.push_back(root);
    }
    while let Some(current) = queue.pop_front() {
        for &next in &packages[current].dependencies {
            if !reached[next] {
                reached[next] = true;
                parent[next] = Some(current);
                queue.push_back(next);
            }
        }
    }
    let chain = |mut node: usize| {
        let mut names = vec![packages[node].name.as_str()];
        while let Some(up) = parent[node] {
            names.push(packages[up].name.as_str());
            node = up;
        }
        names.reverse();
        names
    };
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
    let mut paths = BTreeSet::new();
    for (index, package) in packages.iter().enumerate() {
        if reached[index] && package.dependencies.contains(&target) {
            let mut names = chain(index);
            names.push(name);
            paths.insert(names.join(" > "));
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

    #[test]
    fn every_route_into_one_version_is_a_path_and_another_version_is_not_confused_with_it() {
        assert_eq!(
            affected_paths(LOCK, "foo", "1.2.3").expect("paths"),
            ["app > parser > foo", "app > renderer > foo"]
        );
        assert_eq!(
            affected_paths(LOCK, "foo", "2.0.0").expect("paths"),
            ["app > renderer > foo"]
        );
    }

    #[test]
    fn an_absent_version_and_an_ambiguous_dependency_are_refused() {
        assert!(affected_paths(LOCK, "foo", "1.2").is_err());
        assert!(affected_paths(&LOCK.replace("\"foo 2.0.0\"", "\"foo\""), "foo", "1.2.3").is_err());
    }
}
