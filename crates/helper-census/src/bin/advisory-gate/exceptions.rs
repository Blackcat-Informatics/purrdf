// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The advisory exception ledger: every accepted finding names its advisory, affected package and
//! dependency path, compensating control, owner and expiry. Blanket entries are refused.

use crate::date::Day;
use crate::toml::{self, Value};

/// The longest span one exception may cover, in days.
pub(crate) const MAX_SPAN_DAYS: i128 = 90;
const FIELDS: [&str; 10] = [
    "advisory",
    "ecosystem",
    "package",
    "version",
    "lockfile",
    "dependency_path",
    "compensating_control",
    "owner",
    "granted",
    "expires",
];
/// Identification fields; a pattern character in one would make the entry a blanket ignore.
const IDENTITY: [&str; 5] = ["advisory", "ecosystem", "package", "version", "lockfile"];
const MIN_CONTROL_CHARS: usize = 20;

/// One accepted finding.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Exception {
    pub(crate) advisory: String,
    pub(crate) ecosystem: String,
    pub(crate) package: String,
    pub(crate) version: String,
    pub(crate) lockfile: String,
    pub(crate) dependency_path: String,
    pub(crate) expires: Day,
}

/// Parses and validates the ledger as of `today`; every problem is reported.
pub(crate) fn parse(text: &str, today: Day) -> Result<Vec<Exception>, Vec<String>> {
    let root = toml::parse(text).map_err(|error| vec![format!("ledger: {error}")])?;
    let mut problems = Vec::new();
    for key in root.keys().filter(|key| key.as_str() != "exception") {
        problems.push(format!("ledger: unknown top-level key `{key}`"));
    }
    let entries: &[Value] = match root.get("exception") {
        None => &[],
        Some(Value::Array(entries)) => entries,
        Some(_) => {
            problems.push("ledger: `exception` must be an array of tables".to_owned());
            &[]
        }
    };
    let mut accepted = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        match check(entry, today) {
            Ok(exception) => accepted.push(exception),
            Err(found) => problems.extend(
                found
                    .into_iter()
                    .map(|problem| format!("exception #{}: {problem}", index + 1)),
            ),
        }
    }
    if problems.is_empty() {
        Ok(accepted)
    } else {
        Err(problems)
    }
}

fn check(entry: &Value, today: Day) -> Result<Exception, Vec<String>> {
    let Value::Table(table) = entry else {
        return Err(vec!["not a table".to_owned()]);
    };
    let mut problems = Vec::new();
    for key in table.keys().filter(|key| !FIELDS.contains(&key.as_str())) {
        problems.push(format!("unknown field `{key}`"));
    }
    let mut field = |name: &str| -> String {
        match table.get(name) {
            Some(Value::Str(text)) if !text.trim().is_empty() && text.trim() == text => {
                text.clone()
            }
            Some(Value::Str(_)) => {
                problems.push(format!("`{name}` is blank or has surrounding whitespace"));
                String::new()
            }
            Some(_) => {
                problems.push(format!("`{name}` must be a string"));
                String::new()
            }
            None => {
                problems.push(format!("missing `{name}`"));
                String::new()
            }
        }
    };
    let advisory = field("advisory");
    let ecosystem = field("ecosystem");
    let package = field("package");
    let version = field("version");
    let lockfile = field("lockfile");
    let path = field("dependency_path");
    let control = field("compensating_control");
    let _owner = field("owner");
    let granted_text = field("granted");
    let expires_text = field("expires");
    for name in IDENTITY {
        if let Some(Value::Str(text)) = table.get(name)
            && text.contains(['*', '?', '[', ']'])
        {
            problems.push(format!(
                "`{name}` contains a pattern character; name one exact value"
            ));
        }
    }
    if !advisory.is_empty() && advisory != "YANKED" && !advisory_shape(&advisory) {
        problems.push(
            "`advisory` must be an advisory identifier such as RUSTSEC-2024-0001 or GHSA-xxxx-xxxx-xxxx, or YANKED".to_owned(),
        );
    }
    if !lockfile.is_empty() && lockfile.rsplit('/').next() != Some("Cargo.lock") {
        problems.push(format!(
            "`lockfile` {lockfile} is not a Cargo lock; only a Cargo finding has a dependency path an exception can name, so a finding in any other lock is fixed by moving to a fixed version"
        ));
    }
    if !package.is_empty() {
        let last = path.rsplit(" > ").next();
        let versioned = format!("{package}@{version}");
        if last != Some(package.as_str()) && last != Some(versioned.as_str()) {
            problems.push(
                "`dependency_path` must be `root@version > ... > package@version` ending at the package"
                    .to_owned(),
            );
        }
    }
    if !path.is_empty() && !path.contains(" > ") {
        problems
            .push("`dependency_path` must name the path from the root, joined by ` > `".to_owned());
    }
    if !control.is_empty() && control.chars().count() < MIN_CONTROL_CHARS {
        problems.push(format!(
            "`compensating_control` needs at least {MIN_CONTROL_CHARS} characters of explanation"
        ));
    }
    let granted = Day::parse(&granted_text);
    let expires = Day::parse(&expires_text);
    if !granted_text.is_empty() && granted.is_none() {
        problems.push("`granted` must be a calendar date, YYYY-MM-DD".to_owned());
    }
    if !expires_text.is_empty() && expires.is_none() {
        problems.push("`expires` must be a calendar date, YYYY-MM-DD".to_owned());
    }
    let dates = if let (Some(granted), Some(expires)) = (granted, expires) {
        if granted > today {
            problems.push(format!("`granted` {} is in the future", granted.render()));
        }
        if expires < today {
            problems.push(format!(
                "expired on {}; fix the dependency or renew the exception with a new review",
                expires.render()
            ));
        }
        if expires <= granted || expires.0 - granted.0 > MAX_SPAN_DAYS {
            problems.push(format!(
                "`expires` must fall within {MAX_SPAN_DAYS} days after `granted`"
            ));
        }
        Some(expires)
    } else {
        None
    };
    match dates {
        Some(expires) if problems.is_empty() => Ok(Exception {
            advisory,
            ecosystem,
            package,
            version,
            lockfile,
            dependency_path: path,
            expires,
        }),
        _ => Err(problems),
    }
}

fn advisory_shape(text: &str) -> bool {
    text.contains('-')
        && text.starts_with(|first: char| first.is_ascii_uppercase())
        && text
            .chars()
            .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_alphanumeric() || byte == '-')
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fmt::Write as _;

    const TODAY: &str = "2026-12-12";

    fn entry(replace: &[(&str, &str)]) -> String {
        let mut fields = vec![
            ("advisory", "RUSTSEC-2099-0001"),
            ("ecosystem", "crates.io"),
            ("package", "foo"),
            ("version", "1.2.3"),
            ("lockfile", "Cargo.lock"),
            ("dependency_path", "purrdf@1.0.0 > bar@1.0.0 > foo@1.2.3"),
            (
                "compensating_control",
                "The parser is never reached from untrusted input.",
            ),
            ("owner", "release engineering"),
            ("granted", "2026-12-01"),
            ("expires", "2027-01-15"),
        ];
        for (name, value) in replace {
            fields
                .iter_mut()
                .find(|(field, _)| field == name)
                .expect("field")
                .1 = value;
        }
        let body = fields
            .iter()
            .fold(String::new(), |mut body, (name, value)| {
                let _ = writeln!(body, "{name} = \"{value}\"");
                body
            });
        format!("[[exception]]\n{body}")
    }

    fn today() -> Day {
        Day::parse(TODAY).expect("date")
    }

    #[test]
    fn a_complete_unexpired_entry_is_accepted_and_the_empty_ledger_is_valid() {
        assert_eq!(parse("", today()).expect("empty"), []);
        let accepted = parse(&entry(&[]), today()).expect("valid entry");
        assert_eq!(accepted[0].package, "foo");
        let nested = parse(
            &entry(&[("lockfile", "crates/gts/fuzz/Cargo.lock")]),
            today(),
        )
        .expect("a nested Cargo lock is still accepted");
        assert_eq!(nested[0].lockfile, "crates/gts/fuzz/Cargo.lock");
        assert_eq!(
            accepted[0].dependency_path,
            "purrdf@1.0.0 > bar@1.0.0 > foo@1.2.3"
        );
    }

    #[test]
    fn every_blanket_or_incomplete_shape_is_refused() {
        for (name, value) in [
            ("package", "*"),
            ("version", "1.*"),
            ("advisory", "rustsec-2099-0001"),
            ("lockfile", "package-lock.json"),
            ("lockfile", "Cargo.toml"),
            ("dependency_path", "foo"),
            ("dependency_path", "purrdf@1.0.0 > bar@1.0.0"),
            ("dependency_path", "purrdf@1.0.0 > foo@9.9.9"),
            ("compensating_control", "none"),
            ("owner", " "),
            ("expires", "2026-12-11"),
            ("expires", "2027-06-01"),
            ("granted", "2027-01-01"),
            ("expires", "2027-02-30"),
        ] {
            assert!(
                parse(&entry(&[(name, value)]), today()).is_err(),
                "{name}={value} must be refused"
            );
        }
        assert!(parse("[[exception]]\nadvisory = \"RUSTSEC-2099-0001\"\n", today()).is_err());
        assert!(parse(&format!("{}extra = \"x\"\n", entry(&[])), today()).is_err());
    }

    #[test]
    fn the_last_valid_day_and_a_yanked_exception_are_accepted() {
        parse(
            &entry(&[("expires", TODAY), ("granted", "2026-10-01")]),
            today(),
        )
        .expect("expires today");
        parse(&entry(&[("advisory", "YANKED")]), today()).expect("yanked package");
    }
}
