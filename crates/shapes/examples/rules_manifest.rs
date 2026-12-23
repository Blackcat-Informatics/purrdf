// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
//! Grade the December Rules manifest in a separate W3C data-shapes checkout.
use purrdf_hash::{hex, sha2::Sha256};
use purrdf_shacl_conformance::shacl12::{Body, external_rules};
use purrdf_shapes::srl::Draft;
use std::{
    collections::BTreeMap,
    fs,
    path::{Path, PathBuf},
    process::ExitCode,
};

#[path = "../tests/support/srl_grading.rs"]
mod srl_grading;

/// SHA-256 of the sorted sha256sum listing for the entire sparql-rl tree.
fn verify_suite(root: &Path) -> Result<(), Box<dyn std::error::Error>> {
    const EXPECTED: &str = "d533046309f29f89d1327c77c2a8c7235b50c3b73e41af6f10f169297bde124d";
    let mut files = BTreeMap::new();
    let mut directories = vec![root.to_owned()];
    while let Some(directory) = directories.pop() {
        for entry in fs::read_dir(directory)? {
            let entry = entry?;
            let path = entry.path();
            let kind = entry.file_type()?;
            if kind.is_dir() {
                directories.push(path);
            } else if kind.is_file() {
                let name = path
                    .strip_prefix(root)?
                    .to_str()
                    .ok_or("non-UTF-8 suite path")?
                    .replace(std::path::MAIN_SEPARATOR, "/");
                if name.contains(['\\', '\r', '\n']) {
                    return Err(format!("unexpected suite path {name:?}").into());
                }
                files.insert(name, path);
            } else {
                return Err(format!("unexpected suite entry {}", path.display()).into());
            }
        }
    }
    let mut listing = Sha256::new();
    for (name, path) in files {
        let digest = hex::encode(&Sha256::digest(&fs::read(path)?));
        listing.update(format!("{digest}  {name}\n").as_bytes());
    }
    let actual = hex::encode(&listing.finalize());
    if actual != EXPECTED {
        return Err(
            format!("Rules suite digest mismatch, expected {EXPECTED}, found {actual}").into(),
        );
    }
    Ok(())
}

fn main() -> Result<ExitCode, Box<dyn std::error::Error>> {
    let [path] = &*std::env::args_os().skip(1).collect::<Vec<_>>() else {
        return Err("usage: rules_manifest <shacl12-test-suite/tests>".into());
    };
    let root = PathBuf::from(path).canonicalize()?;
    verify_suite(&root.join("sparql-rl"))?;
    let cases = external_rules(&root);
    let mut counts = BTreeMap::new();
    let mut failures = 0;
    for case in &cases {
        let Body::Srl(tc) = &case.body else {
            return Err(format!("unexpected entry {}", case.id).into());
        };
        let (grade, observed) = srl_grading::run_srl(tc, Draft::December2026);
        *counts.entry(case.section.as_str()).or_insert(0) += 1;
        if let Err(error) = grade {
            failures += 1;
            eprintln!(
                "FAILED {} {} {observed} {error}",
                case.id,
                tc.ruleset.display()
            );
        }
    }
    println!("total {} failed {failures} {counts:?}", cases.len());
    let expected = BTreeMap::from([
        ("sparql-rl/syntax", 212),
        ("sparql-rl/wellformed", 86),
        ("sparql-rl/stratification", 21),
        ("sparql-rl/eval", 66),
        ("sparql-rl/eval2", 4),
        ("sparql-rl/examples", 5),
    ]);
    if counts != expected {
        return Err(format!("unexpected Rules manifest sections, expected {expected:?}").into());
    }
    Ok(if failures == 0 {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    })
}
