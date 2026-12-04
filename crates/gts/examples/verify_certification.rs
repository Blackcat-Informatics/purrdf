// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Offline P11 verifier using an explicit trust directory and a pinned head.
//! Pass a file, trusted configuration directory and new private scratch path.
//! The trust directory holds policy.json, its DER trust material and the
//! optional checkpoint obtained independently of the file.
#[path = "certification/config.rs"]
mod config;
#[path = "certification/openssl.rs"]
mod openssl;

use purrdf_gts::v2::certification::{Head, Limits, Mode, Policy, Status, Stream};
use purrdf_hash::hex;
use purrdf_lex::json;
use std::{
    env, fs,
    io::{self, Read, Write},
    path::{Path, PathBuf},
};

fn run(file: &Path, config: &Path, scratch: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let data = json::read(&fs::read_to_string(config.join("policy.json"))?)?;
    let str_field = |field: &str| data[field].as_str().ok_or("missing string in policy");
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
    let trust = config::load(&data, config, scratch, scope)?;
    let limits = Limits {
        bytes: data
            .get("scan_bytes")
            .map(|v| v.as_u64().ok_or("scan_bytes must be an unsigned integer"))
            .transpose()?
            .unwrap_or(1 << 30),
        items: 1_000_000,
        item_bytes: 64 << 20,
        links: 4096,
        evidence_bytes: 1 << 20,
        crls: 65536,
        crypto_operations: 12288,
    };
    let mut reader = Stream::new(scope, limits, &trust)?;
    if data.get("checkpoint").is_some() {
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
        reader = reader.with_checkpoint(checkpoint)?;
    }
    let mut input = fs::File::open(file)?;
    let mut buffer = [0u8; 16384];
    loop {
        let n = input.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        if reader.feed(&buffer[..n]).is_err() {
            break;
        }
    }
    let report = reader.into_report();
    let mut out = io::stdout().lock();
    writeln!(
        out,
        "status {:?}, checkpoint {:?}",
        report.status, report.checkpoint
    )?;
    if let Some(head) = report.head {
        writeln!(
            out,
            "verified certification {} covering {} bytes",
            head.sequence, head.offset
        )?;
        writeln!(
            out,
            "carrier length {}, SHA-512 {}, SHA3-512 {}",
            head.length,
            hex::encode(&head.sha512),
            hex::encode(&head.sha3_512)
        )?;
    }
    if let Some(proof) = report.evidence {
        for (role, oid) in proof.infrastructure {
            writeln!(out, "{role} {oid}")?;
        }
    }
    writeln!(
        out,
        "digest checks {:?}, signer checks {:?}",
        report.checks.hashes, report.checks.signers
    )?;
    out.flush()?;
    if let Some(e) = report.failure {
        return Err(e.into());
    }
    if report.status != Status::Certified {
        return Err(format!("certification ended with {:?}", report.status).into());
    }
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
