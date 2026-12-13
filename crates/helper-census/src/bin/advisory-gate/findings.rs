// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Findings in the native reports of the advisory scanners, reduced to one shape.

use crate::exceptions::Exception;
use purrdf_lex::json::{self, Value};

/// One vulnerable or yanked package in one audited lock.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Finding {
    pub(crate) advisory: String,
    pub(crate) aliases: Vec<String>,
    pub(crate) ecosystem: String,
    pub(crate) package: String,
    pub(crate) version: String,
    pub(crate) lockfile: String,
}

impl Finding {
    pub(crate) fn excepted_by(&self, exception: &Exception) -> bool {
        (exception.advisory == self.advisory || self.aliases.contains(&exception.advisory))
            && exception.ecosystem == self.ecosystem
            && exception.package == self.package
            && exception.version == self.version
            && exception.lockfile == self.lockfile
    }

    pub(crate) fn describe(&self) -> String {
        format!(
            "{} {} {} {} in {}",
            self.advisory, self.ecosystem, self.package, self.version, self.lockfile
        )
    }
}

fn text<'a>(value: &'a Value, name: &str, context: &str) -> Result<&'a str, String> {
    value
        .get(name)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("{context}: missing string `{name}`"))
}

fn array<'a>(value: &'a Value, name: &str, context: &str) -> Result<&'a [Value], String> {
    value
        .get(name)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .ok_or_else(|| format!("{context}: missing array `{name}`"))
}

/// Reads an osv-scanner JSON report. `lockfile_of` maps each scanned source path back to the
/// tracked lock it was staged from; an unmapped source is a failure, never skipped.
pub(crate) fn parse_osv(
    report: &str,
    lockfile_of: &dyn Fn(&str) -> Option<String>,
) -> Result<Vec<Finding>, String> {
    let document = json::read(report).map_err(|error| format!("osv report: {error}"))?;
    let mut found = Vec::new();
    // osv-scanner omits `results` when nothing is vulnerable.
    let results = document.get("results").and_then(Value::as_array);
    for result in results.into_iter().flatten() {
        let path = result
            .get("source")
            .map(|source| text(source, "path", "osv source"))
            .transpose()?
            .ok_or("osv result without a source")?;
        let lockfile = lockfile_of(path)
            .ok_or_else(|| format!("osv report names `{path}`, which is not a staged lock"))?;
        for package in array(result, "packages", "osv result")? {
            let identity = package
                .get("package")
                .ok_or("osv package without identity")?;
            let (name, version, ecosystem) = (
                text(identity, "name", "osv package")?,
                text(identity, "version", "osv package")?,
                text(identity, "ecosystem", "osv package")?,
            );
            for vulnerability in array(package, "vulnerabilities", "osv package")? {
                found.push(Finding {
                    advisory: text(vulnerability, "id", "osv vulnerability")?.to_owned(),
                    aliases: vulnerability
                        .get("aliases")
                        .and_then(Value::as_array)
                        .into_iter()
                        .flatten()
                        .filter_map(|alias| alias.as_str().map(str::to_owned))
                        .collect(),
                    ecosystem: ecosystem.to_owned(),
                    package: name.to_owned(),
                    version: version.to_owned(),
                    lockfile: lockfile.clone(),
                });
            }
        }
    }
    Ok(found)
}

/// Reads the audit-compatible report of cargo-deny for one Cargo lock.
pub(crate) fn parse_cargo_deny(report: &str, lockfile: &str) -> Result<Vec<Finding>, String> {
    let document = json::read(report).map_err(|error| format!("cargo-deny report: {error}"))?;
    let list = document
        .get("vulnerabilities")
        .and_then(Value::as_array)
        .ok_or("cargo-deny report: missing the `vulnerabilities` array")?;
    list.iter()
        .map(|entry| {
            let advisory = entry
                .get("advisory")
                .ok_or("cargo-deny entry without advisory")?;
            let package = entry
                .get("package")
                .ok_or("cargo-deny entry without package")?;
            Ok(Finding {
                advisory: text(advisory, "id", "cargo-deny advisory")?.to_owned(),
                aliases: advisory
                    .get("aliases")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(|alias| alias.as_str().map(str::to_owned))
                    .collect(),
                ecosystem: "crates.io".to_owned(),
                package: text(package, "name", "cargo-deny package")?.to_owned(),
                version: text(package, "version", "cargo-deny package")?.to_owned(),
                lockfile: lockfile.to_owned(),
            })
        })
        .collect()
}

/// Reads the retained crates.io index records, one JSON object per line; a yanked version is a
/// finding with the advisory identifier `YANKED`.
pub(crate) fn parse_yanks(records: &str, lockfile: &str) -> Result<Vec<Finding>, String> {
    let mut found = Vec::new();
    for line in records.lines().filter(|line| !line.trim().is_empty()) {
        let record = json::read(line).map_err(|error| format!("registry record: {error}"))?;
        let yanked = record
            .get("yanked")
            .and_then(Value::as_bool)
            .ok_or("registry record without a boolean `yanked`")?;
        if yanked {
            found.push(Finding {
                advisory: "YANKED".to_owned(),
                aliases: Vec::new(),
                ecosystem: "crates.io".to_owned(),
                package: text(&record, "name", "registry record")?.to_owned(),
                version: text(&record, "version", "registry record")?.to_owned(),
                lockfile: lockfile.to_owned(),
            });
        }
    }
    Ok(found)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_cargo_deny_vulnerability_carries_its_advisory_aliases_and_locked_version() {
        let report = r#"{"vulnerabilities":[{"advisory":{"id":"RUSTSEC-2020-0071","aliases":["CVE-2020-26235"]},
            "package":{"name":"time","version":"0.1.43"}}],"warnings":{}}"#;
        let found = parse_cargo_deny(report, "Cargo.lock").expect("parses");
        assert_eq!(found[0].advisory, "RUSTSEC-2020-0071");
        assert_eq!(found[0].aliases, ["CVE-2020-26235"]);
        assert_eq!(
            parse_cargo_deny(r#"{"vulnerabilities":[]}"#, "Cargo.lock").expect("clean"),
            []
        );
        assert!(
            parse_cargo_deny("{}", "Cargo.lock").is_err(),
            "a report without the array is not clean"
        );
    }

    #[test]
    fn osv_findings_map_back_to_their_tracked_lock_and_an_empty_report_is_clean() {
        let report = r#"{"results":[{"source":{"path":"/s/1/uv.lock"},"packages":[
            {"package":{"name":"jinja2","version":"2.10","ecosystem":"PyPI"},
             "vulnerabilities":[{"id":"GHSA-h5c8-rqwp-cp95","aliases":["CVE-2024-22195"]}]}]}]}"#;
        let map = |path: &str| (path == "/s/1/uv.lock").then(|| "scripts/a.py.lock".to_owned());
        let found = parse_osv(report, &map).expect("parses");
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].lockfile, "scripts/a.py.lock");
        assert_eq!(parse_osv("{}", &map).expect("clean"), []);
        assert!(
            parse_osv(&report.replace("/s/1", "/x"), &map).is_err(),
            "unmapped source"
        );
    }

    #[test]
    fn only_yanked_registry_records_are_findings() {
        let records = r#"{"name":"a","version":"1.0.0","yanked":false}
{"name":"b","version":"2.0.0","yanked":true}"#;
        let found = parse_yanks(records, "Cargo.lock").expect("parses");
        assert_eq!(found.len(), 1);
        assert_eq!(
            (found[0].advisory.as_str(), found[0].package.as_str()),
            ("YANKED", "b")
        );
    }
}
