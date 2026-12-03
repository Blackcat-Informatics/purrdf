// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Offline P11 verifier using an explicit trust directory and a pinned head.
//! Pass a file, trusted configuration directory and new private scratch path.
//! The configuration directory contains root.der, the DER role certificates
//! referenced in policy.json, and a checkpoint obtained independently of the file.
#[path = "certification/openssl.rs"]
mod openssl;

use purrdf_gts::v2::certification::{Head, Limits, Mode, Policy, Stream};
use purrdf_hash::hex;
use purrdf_lex::json;
use std::{
    env, fs,
    io::Read,
    path::{Path, PathBuf},
};

fn run(file: &Path, config: &Path, scratch: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let data = json::read(&fs::read_to_string(config.join("policy.json"))?)?;
    let str_field = |field: &str| data[field].as_str().ok_or("missing string in policy");
    let uint = |field: &str| {
        data["checkpoint"][field]
            .as_u64()
            .ok_or("missing checkpoint number")
    };
    let hash = |field: &str| -> Result<[u8; 64], Box<dyn std::error::Error>> {
        Ok(hex::decode(
            data["checkpoint"][field]
                .as_str()
                .ok_or("missing checkpoint hash")?,
        )?
        .try_into()
        .map_err(|_| "invalid hash length")?)
    };
    let checkpoint = Head {
        sequence: uint("sequence")?,
        offset: uint("offset")?,
        length: uint("length")?,
        sha512: hash("sha512")?,
        sha3_512: hash("sha3_512")?,
    };
    let reference_time = data["verification_time"]
        .as_i64()
        .ok_or("missing verification time")?;
    let mode = match str_field("mode")? {
        "aligned" => Mode::Aligned,
        "archival" => Mode::Archival,
        _ => return Err("unknown policy".into()),
    };
    let scope = Policy {
        archive: hex::decode_32(str_field("archive")?).ok_or("invalid archive identity")?,
        purpose: str_field("purpose")?,
        mode,
        verification_time: reference_time,
    };
    let certs = |name: &str| -> Result<Vec<Vec<u8>>, Box<dyn std::error::Error>> {
        data[name]
            .as_array()
            .ok_or("missing grant list")?
            .iter()
            .map(|v| {
                Ok(fs::read(
                    config.join(v.as_str().ok_or("expected certificate path")?),
                )?)
            })
            .collect()
    };
    let root = fs::read(config.join("root.der"))?;
    let (tsa, tsa_policy) = if mode == Mode::Archival {
        (
            fs::read(config.join(str_field("tsa")?))?,
            hex::decode(str_field("tsa_policy_der_oid")?)?,
        )
    } else {
        (vec![], vec![])
    };
    let trust = openssl::Trust {
        operation: std::sync::Mutex::new(()),
        scope,
        now: reference_time,
        executable: Path::new("openssl"),
        scratch,
        issuer: &root,
        ml: certs("ml")?,
        slh: certs("slh")?,
        tsa: &tsa,
        tsa_policy: &tsa_policy,
    };
    let length = checkpoint
        .offset
        .checked_add(checkpoint.length)
        .ok_or("checkpoint extent overflow")?;
    let limits = Limits {
        bytes: length,
        items: 1_000_000,
        item_bytes: 64 << 20,
        links: 4096,
        evidence_bytes: 128 << 20,
        crls: 65536,
        crypto_operations: 12288,
    };
    let mut reader = Stream::new(scope, limits, &trust)?;
    let mut input = fs::File::open(file)?;
    let mut buffer = [0u8; 16384];
    loop {
        let n = input.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        reader.feed(&buffer[..n])?;
    }
    let report = reader.report()?;
    if !report.matches_checkpoint(&checkpoint) {
        return Err("file does not match the trusted head".into());
    }
    println!(
        "verified certification {} covering {} bytes",
        checkpoint.sequence, checkpoint.offset
    );
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let paths: Vec<PathBuf> = env::args_os().skip(1).map(PathBuf::from).collect();
    let [file, config, scratch] = paths.as_slice() else {
        return Err(
            "usage: verify_certification FILE TRUST_DIRECTORY NEW_SCRATCH_DIRECTORY".into(),
        );
    };
    let mut dir = fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut dir, 0o700);
    dir.create(scratch)?;
    let result = run(file, config, scratch);
    fs::remove_dir_all(scratch)?;
    result
}
