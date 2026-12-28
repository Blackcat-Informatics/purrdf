// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The one reader of the `wasm-bindgen` release that `Cargo.lock` holds.
//!
//! The `wasm-bindgen` command and the library linked into a module must be the
//! same release. The workspace requirement is a lower bound, so the lock names
//! the release. Local scripts, make targets and the ledger check ask here:
//!
//! ```text
//! helper-census [--root DIR] --wasm-bindgen-release [--check "$(wasm-bindgen --version)"]
//! ```
//!
//! The command prints the locked release. With `--check` it also fails unless
//! the given `wasm-bindgen --version` output names that release.
//!
//! The hosted toolchain action builds nothing before it installs the command,
//! so it holds the name and digest of one release archive and reads the release
//! from that name. `helper-census --workflow-security` holds the recorded name
//! to the lock through [`check_archive_record`]. A change of the locked release
//! therefore also changes the archive name and digest in the action and in
//! `.github/release-downloads.tsv`.

use std::path::{Path, PathBuf};

use crate::toml::{self, Value};

/// The library package whose locked release the command must match.
pub(crate) const PACKAGE: &str = "wasm-bindgen";

/// The one release of `package` in the `Cargo.lock` text `lock`.
///
/// A lock that holds no release of the package, or several, names no release to
/// build with and is refused.
pub(crate) fn locked_release(lock: &str, package: &str) -> Result<String, String> {
    let document = toml::parse(lock).map_err(|error| format!("Cargo.lock: {error}"))?;
    let Some(Value::Array(entries)) = document.get("package") else {
        return Err("Cargo.lock holds no `[[package]]` entries".to_owned());
    };
    let mut releases: Vec<&str> = entries
        .iter()
        .filter_map(|entry| match entry {
            Value::Table(fields) => match (fields.get("name"), fields.get("version")) {
                (Some(Value::Str(name)), Some(Value::Str(version))) if name == package => {
                    Some(version.as_str())
                }
                _ => None,
            },
            _ => None,
        })
        .collect();
    releases.sort_unstable();
    releases.dedup();
    match releases.as_slice() {
        [release] => Ok((*release).to_owned()),
        [] => Err(format!("Cargo.lock holds no release of `{package}`")),
        several => Err(format!(
            "Cargo.lock holds several releases of `{package}` ({}); exactly one is required",
            several.join(", ")
        )),
    }
}

/// [`locked_release`] of the `Cargo.lock` of the workspace at `root`.
pub(crate) fn read_locked_release(root: &Path, package: &str) -> Result<String, String> {
    let path = root.join("Cargo.lock");
    let lock =
        std::fs::read_to_string(&path).map_err(|error| format!("{}: {error}", path.display()))?;
    locked_release(&lock, package)
}

/// Refuse a command whose `wasm-bindgen --version` output is not `release`.
pub(crate) fn check_command(output: &str, release: &str) -> Result<(), String> {
    let mut words = output.split_whitespace();
    let (Some(PACKAGE), Some(found)) = (words.next(), words.next()) else {
        return Err(format!(
            "`{}` is not the output of `wasm-bindgen --version`; Cargo.lock holds wasm-bindgen \
             {release}; install wasm-bindgen-cli {release}",
            output.trim()
        ));
    };
    if found == release {
        Ok(())
    } else {
        Err(format!(
            "the wasm-bindgen command is {found}, but Cargo.lock holds wasm-bindgen {release}; \
             install wasm-bindgen-cli {release}"
        ))
    }
}

/// The platform part of the archive name the hosted toolchain action installs.
/// The action reads the release as the text between the package and this part.
const ARCHIVE_PLATFORM: &str = "-x86_64-unknown-linux-musl.tar.gz";

/// Refuse a release-download record whose archive is not of the release that
/// the `Cargo.lock` text `lock` holds: the record's digest is of that archive.
///
/// The name is the package, the release and the platform part and nothing
/// else, so a pre-release of the locked release is another release.
pub(crate) fn check_archive_record(selector: &str, lock: &str) -> Result<(), String> {
    let release = locked_release(lock, PACKAGE)?;
    if selector
        .strip_prefix(PACKAGE)
        .and_then(|rest| rest.strip_prefix('-'))
        .and_then(|rest| rest.strip_prefix(release.as_str()))
        == Some(ARCHIVE_PLATFORM)
    {
        Ok(())
    } else {
        Err(format!(
            "archive `{selector}` is not of wasm-bindgen {release}, the release Cargo.lock holds; \
             record the archive of that release and its SHA-256"
        ))
    }
}

/// Run `--wasm-bindgen-release`.
pub(crate) fn run(args: &[String]) -> Result<(), String> {
    let mut root = None;
    let mut found = None;
    let mut rest = args.iter();
    while let Some(argument) = rest.next() {
        match argument.as_str() {
            "--wasm-bindgen-release" => {}
            "--root" => {
                root = Some(PathBuf::from(
                    rest.next().ok_or("--root needs a directory")?,
                ));
            }
            "--check" => {
                found = Some(
                    rest.next()
                        .ok_or("--check needs the output of `wasm-bindgen --version`")?,
                );
            }
            other => return Err(format!("unknown argument `{other}`")),
        }
    }
    let root = root.unwrap_or_else(|| purrdf_testkit::paths::workspace_root!());
    let release = read_locked_release(&root, PACKAGE)?;
    if let Some(found) = found {
        check_command(found, &release)?;
    }
    println!("{release}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{PACKAGE, check_archive_record, check_command, locked_release};

    fn lock(releases: &[&str]) -> String {
        let mut text =
            "version = 4\n\n[[package]]\nname = \"wasm-bindgen-shared\"\nversion = \"9.9.9\"\n"
                .to_owned();
        for release in releases {
            text.push_str("\n[[package]]\nname = \"wasm-bindgen\"\nversion = \"");
            text.push_str(release);
            text.push_str("\"\n");
        }
        text
    }

    /// The release every reader builds with is the lock's one, never a
    /// neighbouring package's, and a lock that names none or two is refused.
    #[test]
    fn the_locked_release_is_the_one_entry_of_the_package() {
        assert_eq!(
            locked_release(&lock(&["0.2.131"]), PACKAGE).as_deref(),
            Ok("0.2.131")
        );
        let none = locked_release(&lock(&[]), PACKAGE).expect_err("no release");
        assert!(none.contains("no release"), "{none}");
        let several = locked_release(&lock(&["0.2.131", "0.2.130"]), PACKAGE).expect_err("two");
        assert!(several.contains("0.2.130, 0.2.131"), "{several}");
    }

    /// A command of any release but the locked one is refused, a prefix of it
    /// included; the locked one is accepted, with or without a commit suffix.
    #[test]
    fn only_the_command_of_the_locked_release_is_accepted() {
        check_command("wasm-bindgen 0.2.131\n", "0.2.131").expect("the locked release");
        check_command("wasm-bindgen 0.2.131 (0a1b2c3d4)", "0.2.131").expect("with a commit");
        for other in [
            "wasm-bindgen 0.2.130",
            "wasm-bindgen 0.2.13",
            "wasm-bindgen 0.2.1310",
            "wasm-bindgen 0.2.131-beta",
            "other 0.2.131",
            "",
        ] {
            let refused = check_command(other, "0.2.131").expect_err(other);
            assert!(
                refused.contains("install wasm-bindgen-cli 0.2.131"),
                "{refused}"
            );
        }
    }

    /// The recorded archive digest belongs to the locked release.
    #[test]
    fn an_archive_record_of_another_release_is_refused() {
        let held = lock(&["0.2.131"]);
        check_archive_record(
            "wasm-bindgen-0.2.131-x86_64-unknown-linux-musl.tar.gz",
            &held,
        )
        .expect("the locked release");
        for stale in [
            "wasm-bindgen-0.2.130-x86_64-unknown-linux-musl.tar.gz",
            "wasm-bindgen-0.2.1310-x86_64-unknown-linux-musl.tar.gz",
            "wasm-bindgen-0.2.131-beta.1-x86_64-unknown-linux-musl.tar.gz",
            "${base}.tar.gz",
        ] {
            check_archive_record(stale, &held).expect_err(stale);
        }
    }
}
