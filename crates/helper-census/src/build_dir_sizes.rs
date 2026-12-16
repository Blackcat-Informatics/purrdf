// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! `--build-dir-sizes DIR`: report the size of Cargo's compilation units.
//!
//! `DIR` is a Cargo build directory. Under it, `debug/build/<package>/<hash>/`
//! is one unit directory: the fingerprint and artifacts of one compilation
//! unit of one package, such as a library, a test binary or a build script.
//! The report lists, for each package, the number of unit
//! directories, their total size in bytes and the largest unit, so a profile
//! change that inflates this output shows as a number.
//!
//! The mode is report-only: it never fails on a size. It fails only when `DIR`
//! cannot be read or holds no `debug/build` tree, because a report of zero
//! over a directory that was never measured would read as a pass. Sizes are
//! the lengths of regular files; symbolic links are counted by their own
//! length and never followed.

use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Why a build directory could not be measured.
#[derive(Debug)]
enum Error {
    /// The directory holds no `debug/build` tree.
    NoBuildTree(PathBuf),
    /// A path could not be read.
    Io(PathBuf, io::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoBuildTree(tree) => write!(
                formatter,
                "{} is not a directory; give a Cargo build directory that holds debug/build",
                tree.display()
            ),
            Self::Io(path, source) => write!(formatter, "{}: {source}", path.display()),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::NoBuildTree(_) => None,
            Self::Io(_, source) => Some(source),
        }
    }
}

/// The measured unit directories of one package.
#[derive(Debug, PartialEq, Eq)]
struct Package {
    name: String,
    units: usize,
    bytes: u64,
    /// The largest unit's directory name and size; the first by name on a tie.
    largest: (String, u64),
}

/// The subdirectories of `path` as `(name, path)`, sorted by name.
fn directories(path: &Path) -> Result<Vec<(String, PathBuf)>, Error> {
    let io_error = |source| Error::Io(path.to_owned(), source);
    let mut found = Vec::new();
    for entry in fs::read_dir(path).map_err(io_error)? {
        let entry = entry.map_err(io_error)?;
        if entry.file_type().map_err(io_error)?.is_dir() {
            found.push((
                entry.file_name().to_string_lossy().into_owned(),
                entry.path(),
            ));
        }
    }
    found.sort();
    Ok(found)
}

/// The total length of the regular files and links below `unit`.
fn unit_bytes(unit: &Path) -> Result<u64, Error> {
    let mut total = 0u64;
    let mut pending = vec![unit.to_owned()];
    while let Some(directory) = pending.pop() {
        let io_error = |source| Error::Io(directory.clone(), source);
        for entry in fs::read_dir(&directory).map_err(io_error)? {
            let entry = entry.map_err(io_error)?;
            let kind = entry.file_type().map_err(io_error)?;
            if kind.is_dir() {
                pending.push(entry.path());
            } else {
                total = total.saturating_add(entry.metadata().map_err(io_error)?.len());
            }
        }
    }
    Ok(total)
}

/// Measure every package under `<dir>/debug/build`, ordered by descending
/// total size and then by name.
fn survey(dir: &Path) -> Result<Vec<Package>, Error> {
    let tree = dir.join("debug").join("build");
    if !tree.is_dir() {
        return Err(Error::NoBuildTree(tree));
    }
    let mut packages = Vec::new();
    for (name, package) in directories(&tree)? {
        let mut measured = Package {
            name,
            units: 0,
            bytes: 0,
            largest: (String::new(), 0),
        };
        for (unit_name, unit) in directories(&package)? {
            let bytes = unit_bytes(&unit)?;
            measured.units += 1;
            measured.bytes = measured.bytes.saturating_add(bytes);
            if measured.units == 1 || bytes > measured.largest.1 {
                measured.largest = (unit_name, bytes);
            }
        }
        if measured.units > 0 {
            packages.push(measured);
        }
    }
    packages.sort_by(|a, b| b.bytes.cmp(&a.bytes).then_with(|| a.name.cmp(&b.name)));
    Ok(packages)
}

/// The report: a total line, then one tab-separated line per package.
fn render(packages: &[Package]) -> String {
    let units: usize = packages.iter().map(|package| package.units).sum();
    let bytes: u64 = packages.iter().map(|package| package.bytes).sum();
    let mut rows = String::new();
    for package in packages {
        let (unit, largest) = &package.largest;
        for field in [
            package.name.as_str(),
            &package.units.to_string(),
            &package.bytes.to_string(),
            unit,
            &largest.to_string(),
        ] {
            rows.push_str(field);
            rows.push('\t');
        }
        rows.pop();
        rows.push('\n');
    }
    format!(
        "build-dir-sizes: {} packages, {units} units, {bytes} bytes\n\
         package\tunits\tbytes\tlargest-unit\tlargest-bytes\n{rows}",
        packages.len()
    )
}

/// `helper-census --build-dir-sizes DIR`.
pub(crate) fn run(args: &[String]) -> Result<(), String> {
    let [flag, dir] = args else {
        return Err("usage: helper-census --build-dir-sizes DIR".to_owned());
    };
    if flag != "--build-dir-sizes" {
        return Err("usage: helper-census --build-dir-sizes DIR".to_owned());
    }
    let packages = survey(Path::new(dir)).map_err(|error| error.to_string())?;
    print!("{}", render(&packages));
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{render, survey};
    use std::fs;
    use std::path::Path;

    fn file(root: &Path, relative: &str, length: usize) {
        let path = root.join(relative);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, vec![b'x'; length]).unwrap();
    }

    /// The report totals units, bytes and the largest unit per package, counts
    /// nested files, and orders packages by size.
    #[test]
    fn the_report_over_a_fixture_tree_is_byte_exact() {
        let dir = purrdf_testkit::TempDir::for_unit_test().unwrap();
        let root = dir.path();
        file(root, "debug/build/small/aaaa/out/one", 10);
        file(root, "debug/build/big/1111/fingerprint", 100);
        file(root, "debug/build/big/1111/out/nested/deep", 50);
        file(root, "debug/build/big/2222/out/blob", 400);
        // A loose file beside the units and a sibling profile are not units.
        file(root, "debug/build/loose.txt", 999);
        file(root, "release/build/other/ffff/out/x", 999);
        let report = render(&survey(root).unwrap());
        assert_eq!(
            report,
            "build-dir-sizes: 2 packages, 3 units, 560 bytes\n\
             package\tunits\tbytes\tlargest-unit\tlargest-bytes\n\
             big\t2\t550\t2222\t400\n\
             small\t1\t10\taaaa\t10\n"
        );
    }

    /// A directory with no `debug/build` tree is refused, and the same
    /// directory once the tree exists is measured, even when it is empty.
    #[test]
    fn a_directory_without_a_build_tree_is_refused() {
        let dir = purrdf_testkit::TempDir::for_unit_test().unwrap();
        let missing = dir.path().join("absent");
        let error = survey(&missing).unwrap_err().to_string();
        assert!(error.contains("debug/build"), "{error}");
        assert!(survey(dir.path()).is_err());
        fs::create_dir_all(dir.path().join("debug/build")).unwrap();
        assert_eq!(
            render(&survey(dir.path()).unwrap()),
            "build-dir-sizes: 0 packages, 0 units, 0 bytes\n\
             package\tunits\tbytes\tlargest-unit\tlargest-bytes\n"
        );
    }
}
