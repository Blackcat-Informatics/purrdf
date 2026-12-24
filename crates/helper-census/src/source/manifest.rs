// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Cargo target declarations and conventional roots over the package inventory.
use super::inventory::{Discovery, Inventory, Tree};
use super::{TEST_TARGETS, join_normalised};
use crate::toml::{Value, parse_manifest};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

type Table = BTreeMap<String, Value>;
type Roots = Vec<(String, String)>;

pub(super) struct Manifest {
    pub package: String,
    pub shipping: Roots,
    pub tests: Roots,
}

pub(super) fn read(path: &str, source: &str) -> Result<Option<Table>, Discovery> {
    let document = parse_manifest(source).map_err(|cause| Discovery::Manifest {
        path: path.to_owned(),
        cause,
    })?;
    if matches!(document.get("workspace"), Some(Value::Table(_)))
        && !document.contains_key("package")
    {
        return Ok(None);
    }
    Ok(Some(document))
}

impl Manifest {
    pub(super) fn roots(
        tree: &dyn Tree,
        dir: &str,
        path: &str,
        document: &Table,
        inventory: &Inventory,
    ) -> Result<Self, Discovery> {
        let invalid = |message: String| Discovery::Invalid {
            path: path.to_owned(),
            message,
        };
        let field = |table: &Table, key: &str| match table.get(key) {
            Some(Value::Str(text)) if !text.is_empty() => Ok(Some(text.clone())),
            None => Ok(None),
            _ => Err(invalid(format!("expected a nonempty target {key}"))),
        };
        let Some(Value::Table(package)) = document.get("package") else {
            return Err(invalid(
                "expected a package or virtual workspace".to_owned(),
            ));
        };
        let name =
            field(package, "name")?.ok_or_else(|| invalid("missing package.name".to_owned()))?;
        let automatic = |kind: &str| match package.get(kind) {
            Some(Value::Bool(flag)) => Ok(*flag),
            None => Ok(true),
            _ => Err(invalid(format!("expected package.{kind} boolean"))),
        };
        let ident = |name: &str| name.replace('-', "_");
        let mut shipping = Vec::new();
        let root = |relative: &str| format!("{dir}/{relative}");
        let declared_root = |relative: &str| {
            let file = join_normalised(dir, relative)?;
            if !Path::new(&file).starts_with(dir) {
                return Err(invalid(format!(
                    "declared target {relative} leaves package {dir}"
                )));
            }
            Ok(file)
        };
        let exists = |relative: &str| inventory.contains(&root(relative));
        let package_name = &name;
        let target = |section: &str, table: &Table| -> Result<(String, String), Discovery> {
            let filename = field(table, "path")?;
            let name = field(table, "name")?
                .or_else(|| {
                    filename
                        .as_deref()
                        .and_then(|p| Path::new(p).file_stem())
                        .and_then(std::ffi::OsStr::to_str)
                        .map(str::to_owned)
                })
                .ok_or_else(|| invalid(format!("missing {section} name or path")))?;
            let directory = match section {
                "bin" => "src/bin",
                "bench" => "benches",
                "test" => "tests",
                _ => "examples",
            };
            let file = filename.unwrap_or_else(|| {
                let flat = format!("{directory}/{name}.rs");
                let nested = format!("{directory}/{name}/main.rs");
                if section == "bin" && name == *package_name && exists("src/main.rs") {
                    "src/main.rs".to_owned()
                } else if !exists(&flat) && exists(&nested) {
                    nested
                } else {
                    flat
                }
            });
            Ok((ident(&name), declared_root(&file)?))
        };
        match document.get("lib") {
            Some(Value::Table(lib)) => shipping.push((
                ident(&field(lib, "name")?.unwrap_or_else(|| name.clone())),
                declared_root(field(lib, "path")?.as_deref().unwrap_or("src/lib.rs"))?,
            )),
            Some(_) => return Err(invalid("expected a lib table".to_owned())),
            None if automatic("autolib")? && exists("src/lib.rs") => {
                shipping.push((ident(&name), root("src/lib.rs")));
            }
            None => {}
        }
        let declared = |section: &str| -> Result<Vec<(String, String)>, Discovery> {
            let Some(rows) = document.get(section) else {
                return Ok(Vec::new());
            };
            let Value::Array(rows) = rows else {
                return Err(invalid(format!("expected [[{section}]] tables")));
            };
            rows.iter()
                .map(|row| {
                    let Value::Table(table) = row else {
                        return Err(invalid(format!("expected [[{section}]] table")));
                    };
                    target(section, table)
                })
                .collect()
        };
        let mut bins = BTreeSet::new();
        for (target, file) in declared("bin")? {
            bins.insert(file.clone());
            shipping.push((target, file));
        }
        if automatic("autobins")? && exists("src/main.rs") && bins.insert(root("src/main.rs")) {
            shipping.push((ident(&name), root("src/main.rs")));
        }
        let mut tests = BTreeMap::<(String, &str), BTreeSet<String>>::new();
        for (directory, kind) in std::iter::once(("src/bin", "bin")).chain(TEST_TARGETS) {
            if !automatic(match directory {
                "src/bin" => "autobins",
                "tests" => "autotests",
                "benches" => "autobenches",
                _ => "autoexamples",
            })? {
                continue;
            }
            for (entry, is_dir) in tree.optional_directory(&root(directory))? {
                let (stem, file) = if is_dir {
                    (entry.as_str(), format!("{directory}/{entry}/main.rs"))
                } else if let Some(stem) = entry.strip_suffix(".rs") {
                    (stem, format!("{directory}/{entry}"))
                } else {
                    continue;
                };
                if !exists(&file) {
                    continue;
                }
                let file = root(&file);
                if kind == "bin" {
                    if bins.insert(file.clone()) {
                        shipping.push((ident(stem), file));
                    }
                } else {
                    tests.entry((file, kind)).or_default().insert(format!(
                        "{}::{kind}::{}",
                        ident(&name),
                        ident(stem)
                    ));
                }
            }
        }
        match package.get("build") {
            Some(Value::Str(file)) => {
                shipping.push((
                    format!("{}::build_script", ident(&name)),
                    declared_root(file)?,
                ));
            }
            Some(Value::Bool(false)) => {}
            Some(Value::Bool(true)) | None
                if exists("build.rs") || package.contains_key("build") =>
            {
                shipping.push((format!("{}::build_script", ident(&name)), root("build.rs")));
            }
            None => {}
            _ => return Err(invalid("expected package.build path or boolean".to_owned())),
        }
        let mut explicit = BTreeSet::new();
        for (section, kind) in [
            ("test", "test_crate"),
            ("bench", "bench_crate"),
            ("example", "example_crate"),
        ] {
            for (target, file) in declared(section)? {
                let key = (file, kind);
                let names = tests.entry(key.clone()).or_default();
                if explicit.insert(key) {
                    names.clear();
                }
                names.insert(format!("{}::{kind}::{target}", ident(&name)));
            }
        }
        Ok(Self {
            package: name,
            shipping,
            tests: tests
                .into_iter()
                .flat_map(|((file, _), names)| {
                    names.into_iter().map(move |name| (name, file.clone()))
                })
                .collect(),
        })
    }
}
