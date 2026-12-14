// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The exact PyPI versions that the Python locks pin, and the yank state that the registry
//! reports for each. PyPI records a yank (PEP 592) on the release, so a pinned version is yanked
//! when the registry says so, and an unrecorded pin is a failure rather than a pass.

use crate::findings::Finding;
use crate::inventory::Kind;
use crate::toml::{self, Value};
use purrdf_lex::json::{self, Value as Json};
use std::collections::BTreeSet;

/// One pinned version in one lock.
pub(crate) type Pin = (String, String);

/// Every registry version that a `uv.lock`, uv script lock or hashed requirements file pins.
pub(crate) fn pins(kind: Kind, text: &str) -> Result<BTreeSet<Pin>, String> {
    match kind {
        Kind::Uv => uv_pins(text),
        Kind::Requirements => requirement_pins(text),
        Kind::Cargo | Kind::Npm => Err("not a Python lock".to_owned()),
    }
}

fn uv_pins(text: &str) -> Result<BTreeSet<Pin>, String> {
    let document = toml::parse(text).map_err(|error| format!("uv lock: {error}"))?;
    let Some(Value::Array(entries)) = document.get("package") else {
        return Err("uv lock: no `package` array".to_owned());
    };
    let mut found = BTreeSet::new();
    for entry in entries {
        let Value::Table(table) = entry else {
            return Err("uv lock: a package is not a table".to_owned());
        };
        // Workspace members and editable or virtual sources have no registry release.
        let from_registry = matches!(
            table.get("source"),
            Some(Value::Table(source)) if source.contains_key("registry")
        );
        if !from_registry {
            continue;
        }
        let (Some(Value::Str(name)), Some(Value::Str(version))) =
            (table.get("name"), table.get("version"))
        else {
            return Err("uv lock: a registry package without a name and version".to_owned());
        };
        found.insert((name.clone(), version.clone()));
    }
    Ok(found)
}

fn requirement_pins(text: &str) -> Result<BTreeSet<Pin>, String> {
    let mut found = BTreeSet::new();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with('-') {
            continue;
        }
        let requirement = line.split([' ', ';', '\\']).next().unwrap_or_default();
        let Some((name, version)) = requirement.split_once("==") else {
            return Err(format!("requirements: `{requirement}` is not an exact pin"));
        };
        let name = name.split('[').next().unwrap_or(name);
        if name.is_empty() || version.is_empty() {
            return Err(format!("requirements: `{requirement}` is not an exact pin"));
        }
        found.insert((name.to_owned(), version.to_owned()));
    }
    Ok(found)
}

/// Reads the retained registry records, one JSON object per line with `lockfile`, `name`,
/// `version` and a boolean `yanked`. Every pin of `expected` must have exactly one record; a
/// yanked record is a finding with the advisory identifier `YANKED`.
pub(crate) fn parse_records(
    records: &str,
    expected: &BTreeSet<(String, Pin)>,
) -> Result<Vec<Finding>, Vec<String>> {
    let mut seen = BTreeSet::new();
    let mut found = Vec::new();
    let mut problems = Vec::new();
    for line in records.lines().filter(|line| !line.trim().is_empty()) {
        let record = match json::read(line) {
            Ok(record) => record,
            Err(error) => {
                problems.push(format!("PyPI record: {error}"));
                continue;
            }
        };
        let field = |name: &str| record.get(name).and_then(Json::as_str);
        let (Some(lockfile), Some(name), Some(version), Some(yanked)) = (
            field("lockfile"),
            field("name"),
            field("version"),
            record.get("yanked").and_then(Json::as_bool),
        ) else {
            problems.push(
                "PyPI record without a lockfile, name, version and boolean `yanked`".to_owned(),
            );
            continue;
        };
        let key = (lockfile.to_owned(), (name.to_owned(), version.to_owned()));
        if !expected.contains(&key) {
            problems.push(format!(
                "PyPI record for {name} {version} in {lockfile}, which no lock pins"
            ));
        } else if !seen.insert(key) {
            problems.push(format!(
                "more than one PyPI record for {name} {version} in {lockfile}"
            ));
        } else if yanked {
            found.push(Finding {
                advisory: "YANKED".to_owned(),
                aliases: Vec::new(),
                ecosystem: "PyPI".to_owned(),
                package: name.to_owned(),
                version: version.to_owned(),
                lockfile: lockfile.to_owned(),
                paths: Vec::new(),
            });
        }
    }
    for (lockfile, (name, version)) in expected.difference(&seen) {
        problems.push(format!(
            "no PyPI registry record for {name} {version} pinned by {lockfile}; every pin must be checked"
        ));
    }
    if problems.is_empty() {
        Ok(found)
    } else {
        Err(problems)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const UV: &str = r#"
[[package]]
name = "purrdf"
version = "5.0.1"
source = { editable = "." }

[[package]]
name = "jinja2"
version = "3.1.6"
source = { registry = "https://pypi.org/simple" }
"#;

    fn expected() -> BTreeSet<(String, Pin)> {
        BTreeSet::from([(
            "uv.lock".to_owned(),
            ("jinja2".to_owned(), "3.1.6".to_owned()),
        )])
    }

    #[test]
    fn registry_pins_are_read_from_uv_and_hashed_requirements_and_nothing_else() {
        assert_eq!(
            pins(Kind::Uv, UV).expect("uv"),
            BTreeSet::from([("jinja2".to_owned(), "3.1.6".to_owned())])
        );
        let requirements = "# note\nhatchling==1.27.0 \\\n    --hash=sha256:abc\nuv[extra]==0.9.1 ; python_version>'3'\n";
        assert_eq!(
            pins(Kind::Requirements, requirements)
                .expect("requirements")
                .len(),
            2
        );
        assert!(
            pins(Kind::Requirements, "loose>=1.0\n").is_err(),
            "a range is not a pin"
        );
    }

    #[test]
    fn a_yanked_pinned_version_fails_and_a_neighbouring_live_version_passes() {
        let yanked = r#"{"lockfile":"uv.lock","name":"jinja2","version":"3.1.6","yanked":true}"#;
        let found = parse_records(yanked, &expected()).expect("parses");
        assert_eq!(found.len(), 1);
        assert_eq!(
            (found[0].advisory.as_str(), found[0].ecosystem.as_str()),
            ("YANKED", "PyPI")
        );
        let live = yanked.replace("true", "false");
        assert_eq!(parse_records(&live, &expected()).expect("clean"), []);
    }

    #[test]
    fn a_pin_without_a_registry_record_is_not_a_pass() {
        assert!(parse_records("", &expected()).is_err());
        let wrong = r#"{"lockfile":"uv.lock","name":"jinja2","version":"3.1.5","yanked":false}"#;
        assert!(parse_records(wrong, &expected()).is_err());
    }
}
