// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::{fs, io, path::Path, process::Command};

const HEADER: &str = "// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>\n// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0\n\n";

fn generate(
    source_root: &str,
    schema: &str,
    directory: &Path,
    names: &[&str],
) -> Result<(), Box<dyn std::error::Error>> {
    fs::create_dir_all(directory)?;
    capnpc::CompilerCommand::new()
        .src_prefix(source_root)
        .file(schema)
        .output_path(directory)
        .run()?;
    for name in names {
        let file = directory.join(name);
        let content = fs::read_to_string(&file)?;
        fs::write(&file, [HEADER, &content].concat())?;
        let status = Command::new("rustfmt")
            .args(["--edition", "2024"])
            .arg(&file)
            .status()?;
        if !status.success() {
            return Err(io::Error::other(format!(
                "rustfmt failed for {}: {status}",
                file.display()
            ))
            .into());
        }
    }
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    if !Path::new("schema/terms.capnp").exists() {
        return Err(io::Error::other("run the generator from crates/capnp").into());
    }
    let generated = Path::new("src/generated");
    generate(
        "schema",
        "schema/snapshot.capnp",
        generated,
        &["snapshot_capnp.rs"],
    )?;
    generate(
        "schema/fixtures",
        "schema/fixtures/transfer.capnp",
        Path::new("examples/support/generated"),
        &["transfer_capnp.rs"],
    )?;
    generate("schema", "schema/rdf.capnp", generated, &["rdf_capnp.rs"])?;
    generate(
        "schema",
        "schema/terms.capnp",
        generated,
        &["terms_capnp.rs"],
    )?;
    generate(
        "schema",
        "schema/results.capnp",
        generated,
        &["results_capnp.rs"],
    )?;
    generate(
        "schema",
        "schema/nested.capnp",
        Path::new("examples/support/generated"),
        &["nested_capnp.rs"],
    )?;
    generate(
        "schema/fixtures",
        "schema/fixtures/sparrow-results.capnp",
        Path::new("examples/support/generated"),
        &["sparrow_results_capnp.rs"],
    )?;
    Ok(())
}
