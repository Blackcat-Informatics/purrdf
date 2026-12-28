// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The audited inventory: every tracked lock, every installed release tool, and the digest of
//! that exact state.

use crate::toml::{self, Value};
use crate::wasm_bindgen_release;
use purrdf_hash::{hex, sha2::Sha256};
use purrdf_lex::json::Value as Json;
use std::collections::BTreeSet;
use std::fs;
use std::path::Path;
use std::process::Command;

/// The locks every checkout ships; a missing one fails the audit.
const REQUIRED: [&str; 6] = [
    "Cargo.lock",
    "crates/capnp/codegen/Cargo.lock",
    "crates/gts/fuzz/Cargo.lock",
    "crates/jsonschema/tests/preserve_order_consumer/Cargo.lock",
    "bindings/python/uv.lock",
    "crates/rdf-wasm/js/package-lock.json",
];
/// Lock formats with no advisory route in the audit; tracking one is a failure until a route exists.
const UNROUTED: [&str; 12] = [
    "yarn.lock",
    "pnpm-lock.yaml",
    "poetry.lock",
    "Pipfile.lock",
    "pdm.lock",
    "go.sum",
    "Gemfile.lock",
    "composer.lock",
    "bun.lock",
    "bun.lockb",
    "packages.lock.json",
    "mix.lock",
];

/// How a lock is scanned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    /// Scanned by cargo-deny against RustSec.
    Cargo,
    /// A npm lock, scanned by osv-scanner.
    Npm,
    /// A uv lock or a uv script lock, scanned by osv-scanner.
    Uv,
    /// A hashed requirements file, scanned by osv-scanner.
    Requirements,
}

impl Kind {
    pub(crate) const fn label(self) -> &'static str {
        match self {
            Self::Cargo => "cargo",
            Self::Npm => "npm",
            Self::Uv => "uv",
            Self::Requirements => "requirements",
        }
    }

    /// The kind a manifest label names, the inverse of [`Self::label`].
    pub(crate) fn from_label(label: &str) -> Option<Self> {
        [Self::Cargo, Self::Npm, Self::Uv, Self::Requirements]
            .into_iter()
            .find(|kind| kind.label() == label)
    }

    /// The file name the scanner recognises this lock by.
    pub(crate) fn staged_name(self, path: &str) -> String {
        match self {
            Self::Cargo => "Cargo.lock".to_owned(),
            Self::Npm => "package-lock.json".to_owned(),
            Self::Uv => "uv.lock".to_owned(),
            Self::Requirements => base(path).to_owned(),
        }
    }
}

fn base(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// Classifies one tracked path: `Ok(None)` for a file that is not a lock.
pub(crate) fn classify(path: &str) -> Result<Option<Kind>, String> {
    let name = base(path);
    let python_lock = name.starts_with("pylock.")
        && Path::new(name)
            .extension()
            .is_some_and(|extension| extension.eq_ignore_ascii_case("toml"));
    if UNROUTED.contains(&name) || python_lock {
        return Err(format!(
            "{path}: no advisory route exists for this lock format; add one to the audit before tracking it"
        ));
    }
    Ok(match name {
        "Cargo.lock" => Some(Kind::Cargo),
        "package-lock.json" | "npm-shrinkwrap.json" => Some(Kind::Npm),
        "uv.lock" => Some(Kind::Uv),
        _ if name.ends_with(".py.lock") => Some(Kind::Uv),
        _ if name.ends_with("requirements.txt") => Some(Kind::Requirements),
        _ => None,
    })
}

/// The label prefix of a lock that the workflow's own revision consumes and that the audited
/// source carries differently or not at all.
const WORKFLOW_LABEL: &str = "workflow:";

/// One audited lock.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Lock {
    /// The label the audit reports the lock under; the repository-relative path of the file,
    /// behind [`WORKFLOW_LABEL`] when the lock is the workflow revision's copy of a path that
    /// the audited source also tracks.
    pub(crate) path: String,
    pub(crate) kind: Kind,
    pub(crate) sha256: String,
    /// Whether the file is read from the workflow's own revision, not the audited source.
    pub(crate) workflow: bool,
}

impl Lock {
    /// The repository-relative path of the file that the lock is read from.
    pub(crate) fn file(&self) -> &str {
        self.path.strip_prefix(WORKFLOW_LABEL).unwrap_or(&self.path)
    }
}

/// One installed release tool with an advisory route.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Tool {
    pub(crate) ecosystem: String,
    pub(crate) package: String,
    pub(crate) version: String,
}

/// The tracked files of a checkout.
pub(crate) fn tracked(root: &Path) -> Result<Vec<String>, String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(root)
        .args(["ls-files", "-z"])
        .output()
        .map_err(|error| format!("git ls-files: {error}"))?;
    if !output.status.success() {
        return Err(format!(
            "git ls-files failed: {}",
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    String::from_utf8(output.stdout)
        .map_err(|error| format!("git ls-files: non-UTF-8 path: {error}"))
        .map(|text| {
            text.split('\0')
                .filter(|path| !path.is_empty())
                .map(str::to_owned)
                .collect()
        })
}

/// Every lock among `paths`, digested, in path order. A path that is not a lock is skipped.
pub(crate) fn locks(root: &Path, paths: &[String]) -> Result<Vec<Lock>, String> {
    let mut found = Vec::new();
    for path in paths {
        let Some(kind) = classify(path)? else {
            continue;
        };
        let file = root.join(path);
        let metadata = fs::symlink_metadata(&file).map_err(|error| format!("{path}: {error}"))?;
        if !metadata.is_file() {
            return Err(format!("{path}: a lock must be an ordinary file"));
        }
        let bytes = fs::read(&file).map_err(|error| format!("{path}: {error}"))?;
        found.push(Lock {
            path: path.clone(),
            kind,
            sha256: hex::encode(&Sha256::digest(&bytes)),
            workflow: false,
        });
    }
    found.sort_by(|left, right| left.path.cmp(&right.path));
    Ok(found)
}

/// The bytes of `lock` as they were digested; a lock that changed since is refused, so the
/// staged copy is the content the recorded digest describes.
pub(crate) fn staged_bytes(root: &Path, lock: &Lock) -> Result<Vec<u8>, String> {
    let bytes =
        fs::read(root.join(lock.file())).map_err(|error| format!("{}: {error}", lock.path))?;
    if hex::encode(&Sha256::digest(&bytes)) != lock.sha256 {
        return Err(format!(
            "{}: the lock changed after it was digested; rerun the audit",
            lock.path
        ));
    }
    Ok(bytes)
}

/// The locks that the release downloads name and that the workflow's own revision installs from,
/// where the audited source does not carry the same file. A workflow that audits an earlier
/// source still installs its tooling from its own locks, so those are audited with the source's.
/// A lock the source also tracks under the same path with other content is kept under a
/// [`WORKFLOW_LABEL`] label.
pub(crate) fn workflow_locks(audited: &[Lock], workflow: &[Lock], downloads: &str) -> Vec<Lock> {
    let named: BTreeSet<&str> = downloads
        .lines()
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| {
            let columns: Vec<&str> = line.split('\t').collect();
            let [_, _, _, _, kind, value] = columns[..] else {
                return None;
            };
            matches!(kind, "lockfile" | "source-lock")
                .then(|| value.split('|').next().unwrap_or(value))
        })
        .collect();
    workflow
        .iter()
        .filter(|lock| lock.kind != Kind::Cargo && named.contains(lock.path.as_str()))
        .filter_map(
            |lock| match audited.iter().find(|own| own.path == lock.path) {
                Some(own) if own.sha256 == lock.sha256 => None,
                Some(_) => Some(Lock {
                    path: format!("{WORKFLOW_LABEL}{}", lock.path),
                    workflow: true,
                    ..lock.clone()
                }),
                None => Some(Lock {
                    workflow: true,
                    ..lock.clone()
                }),
            },
        )
        .collect()
}

/// Every lock of `root`, which must track each lock that a checkout ships.
pub(crate) fn required_locks(root: &Path) -> Result<Vec<Lock>, String> {
    let found = locks(root, &tracked(root)?)?;
    for required in REQUIRED {
        if !found.iter().any(|lock| lock.path == required) {
            return Err(format!("required lock {required} is missing or untracked"));
        }
    }
    Ok(found)
}

/// The tool inventory read from its ledger, checked against the release downloads. A tool with
/// `locked` takes its version from the release of that package in `root`'s `Cargo.lock`.
pub(crate) fn tools(
    root: &Path,
    ledger: &str,
    downloads: &str,
    locks: &[Lock],
) -> Result<Vec<Tool>, Vec<String>> {
    let document = toml::parse(ledger).map_err(|error| vec![format!("tool ledger: {error}")])?;
    let mut problems = Vec::new();
    let mut covered = BTreeSet::new();
    let mut scanned = BTreeSet::new();
    let table = |entry: &Value| -> Option<std::collections::BTreeMap<String, String>> {
        let Value::Table(fields) = entry else {
            return None;
        };
        fields
            .iter()
            .map(|(name, value)| match value {
                Value::Str(text) if !text.trim().is_empty() => Some((name.clone(), text.clone())),
                _ => None,
            })
            .collect()
    };
    let rows: &[Value] = match document.get("tool") {
        Some(Value::Array(rows)) => rows,
        _ => &[],
    };
    let rows_unscanned: &[Value] = match document.get("unscanned") {
        Some(Value::Array(rows)) => rows,
        _ => &[],
    };
    for key in document
        .keys()
        .filter(|key| !matches!(key.as_str(), "tool" | "unscanned"))
    {
        problems.push(format!("tool ledger: unknown top-level key `{key}`"));
    }
    for (index, row) in rows.iter().enumerate() {
        let Some(fields) = table(row) else {
            problems.push(format!(
                "tool #{}: every field must be a nonempty string",
                index + 1
            ));
            continue;
        };
        let get = |name: &str| fields.get(name).cloned().unwrap_or_default();
        let (key, ecosystem, package) = (get("key"), get("ecosystem"), get("package"));
        let pin = fields.get("pin");
        let locked = fields.get("locked");
        if fields.len() != 4 + usize::from(pin.is_some())
            || fields.contains_key("version") == locked.is_some()
            || (locked.is_some() && pin.is_some())
            || [&key, &ecosystem, &package]
                .iter()
                .any(|text| text.is_empty())
        {
            problems.push(format!(
                "tool #{}: expected key, ecosystem, package and either `locked` or `version` \
                 with an optional pin",
                index + 1
            ));
            continue;
        }
        let version = match locked {
            Some(name) => match wasm_bindgen_release::read_locked_release(root, name) {
                Ok(release) => release,
                Err(error) => {
                    problems.push(format!("tool `{key}`: {error}"));
                    continue;
                }
            },
            None => get("version"),
        };
        if !matches!(ecosystem.as_str(), "crates.io" | "npm" | "PyPI" | "Go") {
            problems.push(format!("tool `{key}`: unsupported ecosystem `{ecosystem}`"));
        }
        let literal = version.split('+').next().unwrap_or(&version);
        let rows: Vec<&str> = downloads
            .lines()
            .filter(|line| line.split('\t').nth(1) == Some(key.as_str()))
            .collect();
        let in_source = !rows.is_empty()
            && rows.iter().all(|line| {
                let source = line.split('\t').nth(2).unwrap_or_default();
                let text = fs::read_to_string(root.join(source)).unwrap_or_default();
                match pin {
                    Some(pin) => pinned(root, pin, literal, &text),
                    None => {
                        bound_version(line.split('\t').nth(3).unwrap_or_default(), &text, literal)
                    }
                }
            });
        if !in_source {
            problems.push(format!(
                "tool `{key}`: version {version} is not bound by its release download row or the source file that downloads it"
            ));
        }
        covered.insert(key);
        scanned.insert(Tool {
            ecosystem,
            package,
            version,
        });
    }
    for (index, row) in rows_unscanned.iter().enumerate() {
        match table(row) {
            Some(fields)
                if fields.len() == 2
                    && fields.contains_key("key")
                    && fields
                        .get("reason")
                        .is_some_and(|reason| reason.chars().count() >= 30) =>
            {
                covered.insert(fields["key"].clone());
            }
            _ => problems.push(format!(
                "unscanned #{}: expected a key and a reason of at least 30 characters",
                index + 1
            )),
        }
    }
    let mut keys = BTreeSet::new();
    for line in downloads
        .lines()
        .filter(|line| !line.starts_with('#') && !line.trim().is_empty())
    {
        let columns: Vec<&str> = line.split('\t').collect();
        let [name, key, _, _, kind, value] = columns[..] else {
            problems.push(format!("release downloads: malformed row `{line}`"));
            continue;
        };
        keys.insert(key.to_owned());
        if matches!(kind, "lockfile" | "source-lock") {
            let path = value.split('|').next().unwrap_or(value);
            if !locks.iter().any(|lock| lock.path == path) {
                problems.push(format!(
                    "release download `{name}`: lock {path} is not audited"
                ));
            }
        } else if !covered.contains(key) {
            problems.push(format!(
                "release download `{name}`: acquisition key `{key}` has no entry in the tool ledger"
            ));
        }
    }
    for key in covered.difference(&keys) {
        problems.push(format!("tool ledger: `{key}` names no release download"));
    }
    if problems.is_empty() {
        Ok(scanned.into_iter().collect())
    } else {
        Err(problems)
    }
}

/// Whether the downloading source reads its version from a pin and the pin holds `version`.
///
/// `pin` is `path|prefix`: the source `text` must contain `prefix`, which is how it reads the pin
/// at run time, and the file `path` below `root` must hold a line that starts with `prefix`
/// followed directly by the complete `version`.
fn pinned(root: &Path, pin: &str, version: &str, text: &str) -> bool {
    let Some((path, prefix)) = pin.split_once('|') else {
        return false;
    };
    let relative = Path::new(path);
    if prefix.is_empty()
        || !relative
            .components()
            .all(|part| matches!(part, std::path::Component::Normal(_)))
        || !text.contains(prefix)
    {
        return false;
    }
    fs::read_to_string(root.join(relative)).is_ok_and(|file| {
        file.lines().any(|line| {
            line.strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with(version) && has_version(rest, version))
        })
    })
}

/// Whether the acquisition `selector` installs `version`, read from the acquisition itself and
/// not from other text of its source file: a selector that names a variable (`npm-${NPM_VERSION}`)
/// is bound by that variable's definition in `text`; a selector that names the version carries
/// it; any other selector is bound by the version segment of the release URL in `text`.
fn bound_version(selector: &str, text: &str, version: &str) -> bool {
    let mut variables = Vec::new();
    let mut rest = selector;
    while let Some(start) = rest.find("${") {
        let Some(end) = rest[start..].find('}') else {
            return false;
        };
        variables.push(&rest[start + 2..start + end]);
        rest = &rest[start + end + 1..];
    }
    if !variables.is_empty() {
        return variables.iter().any(|name| defined_as(text, name, version));
    }
    if has_version(selector, version) {
        return true;
    }
    text.lines().any(|line| {
        line.contains("/download/")
            && line
                .split('/')
                .any(|segment| segment == version || segment.strip_prefix('v') == Some(version))
    })
}

/// Whether `text` defines the variable `name` as exactly `version` (`NAME: 1.2.3`,
/// `NAME=1.2.3` or `NAME := 1.2.3`).
fn defined_as(text: &str, name: &str, version: &str) -> bool {
    text.lines().any(|line| {
        let Some(rest) = line.trim_start().strip_prefix(name) else {
            return false;
        };
        let rest = rest.trim_start();
        let value = rest
            .strip_prefix(":=")
            .or_else(|| rest.strip_prefix(':'))
            .or_else(|| rest.strip_prefix('='));
        value.is_some_and(|value| value.trim().trim_matches(['"', '\'']) == version)
    })
}

/// Whether `text` holds `version` as a complete version, not as the front or tail of a longer
/// one: `0.13.1` is not found in `uv-0.13.10` or in `10.13.1`.
fn has_version(text: &str, version: &str) -> bool {
    text.match_indices(version).any(|(start, _)| {
        let before = text[..start].chars().rev().take(2).collect::<Vec<_>>();
        let after = text[start + version.len()..]
            .chars()
            .take(2)
            .collect::<Vec<_>>();
        let continues_before = match before[..] {
            [first, ..] if first.is_ascii_alphanumeric() && !first.is_ascii_alphabetic() => true,
            ['.', second, ..] => second.is_ascii_digit(),
            _ => false,
        };
        let continues_after = match after[..] {
            [first, ..] if first.is_ascii_alphanumeric() => true,
            ['.', second, ..] => second.is_ascii_digit(),
            _ => false,
        };
        !continues_before && !continues_after
    })
}

/// The digest of the exact audited state.
pub(crate) fn state(locks: &[Lock], tools: &[Tool]) -> String {
    let mut lines: Vec<String> = locks
        .iter()
        .map(|lock| format!("lock {} {}\n", lock.sha256, lock.path))
        .chain(tools.iter().map(|tool| {
            format!(
                "tool {} {} {}\n",
                tool.ecosystem, tool.package, tool.version
            )
        }))
        .collect();
    lines.sort();
    hex::encode(&Sha256::digest(lines.concat().as_bytes()))
}

fn purl(tool: &Tool) -> String {
    let (kind, name) = match tool.ecosystem.as_str() {
        "crates.io" => ("cargo", tool.package.clone()),
        "npm" => ("npm", tool.package.clone()),
        "PyPI" => ("pypi", tool.package.clone()),
        _ => ("golang", tool.package.clone()),
    };
    let version = tool.version.split('+').next().unwrap_or(&tool.version);
    format!("pkg:{kind}/{name}@{version}")
}

/// A CycloneDX document of the tools, for the scanner that reads SBOMs.
pub(crate) fn sbom(tools: &[Tool]) -> Json {
    Json::object([
        ("bomFormat", Json::from("CycloneDX")),
        ("specVersion", Json::from("1.5")),
        ("version", Json::from(1_i64)),
        (
            "components",
            tools
                .iter()
                .map(|tool| {
                    Json::object([
                        ("type", Json::from("library")),
                        ("name", Json::from(tool.package.as_str())),
                        (
                            "version",
                            Json::from(tool.version.split('+').next().unwrap_or(&tool.version)),
                        ),
                        ("purl", Json::from(purl(tool))),
                    ])
                })
                .collect(),
        ),
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_shipped_lock_family_is_routed_and_an_unrouted_format_is_refused() {
        for (path, kind) in [
            ("crates/gts/fuzz/Cargo.lock", Kind::Cargo),
            ("bindings/python/uv.lock", Kind::Uv),
            ("scripts/csvw_oracle.py.lock", Kind::Uv),
            ("crates/rdf-wasm/js/package-lock.json", Kind::Npm),
            ("scripts/python-build-requirements.txt", Kind::Requirements),
        ] {
            assert_eq!(classify(path), Ok(Some(kind)), "{path}");
        }
        assert_eq!(classify("scripts/python-build-requirements.in"), Ok(None));
        assert_eq!(classify("docs/lockfile.md"), Ok(None));
        assert!(classify("web/yarn.lock").is_err());
        assert!(classify("web/pnpm-lock.yaml").is_err());
        assert!(classify("pylock.toml").is_err(), "an unscanned Python lock");
        assert!(classify("pylock.dev.toml").is_err());
        assert_eq!(classify("pyproject.toml"), Ok(None));
    }

    #[test]
    fn a_release_download_without_a_tool_entry_or_with_a_stale_version_fails_the_audit() {
        let row = "uv\tuv-runtime\tnowhere.yml\tuv-0.13.10.tar.gz\tsha256\tabc\n";
        let tool = "[[tool]]\nkey = \"uv-runtime\"\necosystem = \"PyPI\"\npackage = \"uv\"\nversion = \"0.13.10\"\n";
        let root = Path::new("/nonexistent");
        let accepted = tools(root, tool, row, &[]).expect("a covered download passes");
        assert_eq!(accepted.len(), 1);
        assert!(tools(root, "", row, &[]).is_err(), "no ledger entry");
        assert!(
            tools(root, &tool.replace("0.13.10", "0.9.0"), row, &[]).is_err(),
            "stale version"
        );
        let overlapping = "uv\tuv-runtime\tnowhere.yml\tuv-0.13.10.tar.gz\tsha256\tabc\n";
        assert!(
            tools(root, &tool.replace("0.13.10", "0.13.1"), overlapping, &[]).is_err(),
            "0.13.1 is not the installed 0.13.10"
        );
        assert!(
            tools(root, &tool.replace("0.13.10", "3.13.10"), overlapping, &[]).is_err(),
            "3.13.10 is not the installed 0.13.10"
        );
        let two = format!("{row}uv\tuv-runtime\tnowhere.yml\tuv-0.13.10.zip\tsha256\tdef\n");
        assert!(
            tools(root, tool, &two, &[]).is_ok(),
            "every acquisition at the version"
        );
        let split = format!("{row}uv\tuv-runtime\tnowhere.yml\tuv-0.13.9.zip\tsha256\tdef\n");
        assert!(
            tools(root, tool, &split, &[]).is_err(),
            "one acquisition under the key is at another version"
        );
        let unscanned = "[[unscanned]]\nkey = \"uv-runtime\"\nreason = \"No advisory data is published for this tool at all.\"\n";
        assert_eq!(tools(root, unscanned, row, &[]).expect("explained"), []);
    }

    /// A locked tool's release is the lock's: the download record that names it
    /// passes, and a record left at another release is refused.
    #[test]
    fn a_locked_tool_takes_its_release_from_the_lock_and_binds_the_download_to_it() {
        let dir = std::env::temp_dir().join(format!("advisory-locked-{}", std::process::id()));
        fs::create_dir_all(&dir).expect("scratch directory");
        fs::write(
            dir.join("Cargo.lock"),
            "[[package]]\nname = \"t\"\nversion = \"0.2.131\"\n",
        )
        .expect("lock");
        let ledger = "[[tool]]\nkey = \"key\"\necosystem = \"crates.io\"\npackage = \"t-cli\"\nlocked = \"t\"\n";
        let row = "t\tkey\taction.yml\tt-0.2.131.tar.gz\tsha256\tabc\n";
        let accepted = tools(&dir, ledger, row, &[]).expect("the locked release");
        assert_eq!(accepted[0].version, "0.2.131");
        assert!(
            tools(&dir, ledger, &row.replace("0.2.131", "0.2.130"), &[]).is_err(),
            "the download record names another release"
        );
        assert!(
            tools(
                &dir,
                &ledger.replace("locked = \"t\"", "locked = \"u\""),
                row,
                &[]
            )
            .is_err(),
            "the lock holds no such package"
        );
        let both = format!("{ledger}version = \"0.2.131\"\n");
        assert!(
            tools(&dir, &both, row, &[]).is_err(),
            "two sources of one release"
        );
        // A pin that would hold on its own, so only naming two sources refuses it.
        fs::write(dir.join("Cargo.toml"), "t = 0.2.131\n").expect("pin file");
        fs::write(dir.join("action.yml"), "grep 't = ' Cargo.toml\n").expect("source");
        let pinned = format!("{ledger}pin = \"Cargo.toml|t = \"\n");
        assert!(tools(&dir, &pinned, row, &[]).is_err(), "a lock and a pin");
        let neither = ledger.replace("locked = \"t\"\n", "");
        assert!(
            tools(&dir, &neither, row, &[]).is_err(),
            "no source of a release"
        );
    }

    #[test]
    fn a_pinned_tool_is_bound_to_the_pin_its_source_reads_and_to_no_other_text() {
        let dir = std::env::temp_dir().join(format!("advisory-pin-{}", std::process::id()));
        fs::create_dir_all(&dir).expect("scratch directory");
        fs::write(
            dir.join("action.yml"),
            "wb=$(grep -oP 'tool = \"=\\K[0-9.]+' Cargo.toml)\n",
        )
        .expect("source");
        fs::write(
            dir.join("Cargo.toml"),
            "# tool = \"=0.2.9\"\ntool = \"=0.2.130\"\n",
        )
        .expect("pin file");
        let row = "t\tkey\taction.yml\tx\tsha256\tabc\n";
        let ledger = |version: &str, pin: &str| {
            format!(
                "[[tool]]\nkey = \"key\"\necosystem = \"crates.io\"\npackage = \"t\"\nversion = \"{version}\"\npin = \"{}\"\n",
                pin.replace('"', "\\\"")
            )
        };
        let pin = "Cargo.toml|tool = \"=";
        assert!(
            tools(&dir, &ledger("0.2.130", pin), row, &[]).is_ok(),
            "the pinned version"
        );
        assert!(
            tools(&dir, &ledger("0.2.131", pin), row, &[]).is_err(),
            "a version off the pin"
        );
        assert!(
            tools(&dir, &ledger("0.2.13", pin), row, &[]).is_err(),
            "a prefix of the pin"
        );
        assert!(
            tools(&dir, &ledger("0.2.9", pin), row, &[]).is_err(),
            "a comment is not the pin"
        );
        assert!(
            tools(&dir, &ledger("0.2.130", "Cargo.toml|other = \"="), row, &[]).is_err(),
            "the source does not read that pin"
        );
        assert!(
            tools(
                &dir,
                &ledger("0.2.130", "../Cargo.toml|tool = \"="),
                row,
                &[]
            )
            .is_err(),
            "a pin outside the checkout"
        );
    }

    #[test]
    fn a_variable_archive_is_bound_to_its_definition_and_not_to_other_text() {
        let dir = std::env::temp_dir().join(format!("advisory-var-{}", std::process::id()));
        fs::create_dir_all(&dir).expect("scratch directory");
        let row = "npm\tnpm\tflow.yaml\tnpm-${NPM_VERSION}.tgz\tsha256\tabc\n";
        let ledger = |version: &str| {
            format!(
                "[[tool]]\nkey = \"npm\"\necosystem = \"npm\"\npackage = \"npm\"\nversion = \"{version}\"\n"
            )
        };
        fs::write(
            dir.join("flow.yaml"),
            "# npm 11.6.4 was the previous release\nenv:\n  NPM_VERSION: 11.6.5\n",
        )
        .expect("source");
        assert!(
            tools(&dir, &ledger("11.6.5"), row, &[]).is_ok(),
            "the version the variable defines"
        );
        assert!(
            tools(&dir, &ledger("11.6.4"), row, &[]).is_err(),
            "a version that only a comment names"
        );
        let download = "uv\tuv\tflow.yaml\tuv-x86_64.tar.gz\tsha256\tabc\n";
        let uv = "[[tool]]\nkey = \"uv\"\necosystem = \"PyPI\"\npackage = \"uv\"\nversion = \"0.13.10\"\n";
        fs::write(
            dir.join("flow.yaml"),
            "curl https://example.org/releases/download/0.13.10/$artifact\n",
        )
        .expect("source");
        assert!(
            tools(&dir, uv, download, &[]).is_ok(),
            "the release URL segment"
        );
        fs::write(
            dir.join("flow.yaml"),
            "uv --version | grep 'uv 0.13.10'\ncurl https://example.org/releases/download/0.13.1/$artifact\n",
        )
        .expect("source");
        assert!(
            tools(&dir, uv, download, &[]).is_err(),
            "the URL names another version and the check text is not the acquisition"
        );
    }

    #[test]
    fn a_workflow_lock_is_audited_beside_the_source_and_never_in_its_place() {
        let lock = |path: &str, digest: &str| Lock {
            path: path.to_owned(),
            kind: Kind::Requirements,
            sha256: digest.to_owned(),
            workflow: false,
        };
        let downloads = "n\tk\tw.yaml\tuv pip sync\tlockfile\tscripts/b-requirements.txt\nn\tk\tw.yaml\tuv pip sync\tlockfile\tscripts/p-requirements.txt\n";
        let workflow = [
            lock("scripts/b-requirements.txt", "b"),
            lock("scripts/p-requirements.txt", "p"),
            lock("scripts/unnamed-requirements.txt", "u"),
        ];
        let source = [lock("scripts/p-requirements.txt", "old")];
        let added = workflow_locks(&source, &workflow, downloads);
        let labels: Vec<&str> = added.iter().map(|lock| lock.path.as_str()).collect();
        assert_eq!(
            labels,
            [
                "scripts/b-requirements.txt",
                "workflow:scripts/p-requirements.txt"
            ],
            "a lock the source lacks, and one it carries differently; an unnamed lock is not audited"
        );
        assert!(added.iter().all(|lock| lock.workflow));
        assert_eq!(added[1].file(), "scripts/p-requirements.txt");
        let same = [lock("scripts/p-requirements.txt", "p")];
        assert_eq!(
            workflow_locks(&same, &workflow, downloads).len(),
            1,
            "an identical copy is audited once"
        );
    }

    #[test]
    fn a_lock_that_changes_after_its_digest_is_not_staged() {
        let dir = std::env::temp_dir().join(format!("advisory-stage-{}", std::process::id()));
        fs::create_dir_all(&dir).expect("scratch directory");
        fs::write(dir.join("a.lock"), b"one").expect("lock");
        let lock = Lock {
            path: "a.lock".to_owned(),
            kind: Kind::Cargo,
            sha256: hex::encode(&Sha256::digest(b"one")),
            workflow: false,
        };
        assert_eq!(staged_bytes(&dir, &lock), Ok(b"one".to_vec()));
        fs::write(dir.join("a.lock"), b"two").expect("changed lock");
        assert!(staged_bytes(&dir, &lock).is_err());
    }

    #[test]
    fn the_state_digest_changes_with_a_lock_or_a_tool_and_ignores_order() {
        let lock = |path: &str, digest: &str| Lock {
            path: path.to_owned(),
            kind: Kind::Cargo,
            sha256: digest.to_owned(),
            workflow: false,
        };
        let tool = Tool {
            ecosystem: "PyPI".to_owned(),
            package: "uv".to_owned(),
            version: "0.13.10".to_owned(),
        };
        let base = state(
            &[lock("a", "1"), lock("b", "2")],
            std::slice::from_ref(&tool),
        );
        assert_eq!(
            base,
            state(
                &[lock("b", "2"), lock("a", "1")],
                std::slice::from_ref(&tool)
            )
        );
        assert_ne!(
            base,
            state(
                &[lock("a", "1"), lock("b", "3")],
                std::slice::from_ref(&tool)
            )
        );
        assert_ne!(base, state(&[lock("a", "1"), lock("b", "2")], &[]));
    }
}
