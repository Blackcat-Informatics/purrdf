// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Local authorization and offline trust material for the P11 verification command.
use crate::openssl::{Grant, Trust};
use purrdf_gts::v2::certification::{Mode, Policy};
use purrdf_hash::hex;
use purrdf_lex::json::Value;
use std::{
    collections::BTreeSet,
    error::Error,
    fs::File,
    io::Read,
    path::{Path, PathBuf},
    sync::Mutex,
};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

fn local_der(directory: &Path, file: &Value, limit: usize) -> Result<Vec<u8>> {
    let path = directory.join(file.as_str().ok_or("expected DER filename")?);
    let mut bytes = Vec::new();
    File::open(&path)?
        .take(limit as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > limit {
        return Err(format!(
            "DER file exceeds the {limit}-byte evidence budget: {}",
            path.display()
        )
        .into());
    }
    Ok(bytes)
}

fn grants(data: &Value, name: &str, directory: &Path, required: bool) -> Result<Vec<Grant>> {
    let Some(list) = data.get(name) else {
        if required {
            return Err(format!("missing {name} grant list").into());
        }
        return Ok(Vec::new());
    };
    let values = list.as_array().ok_or("expected an array of grants")?;
    values
        .iter()
        .map(|row| {
            let uint = |key: &str| {
                row.get(key)
                    .map(|v| v.as_u64().ok_or("expected unsigned sequence endpoint"))
                    .transpose()
            };
            let time = |key: &str| {
                row.get(key)
                    .map(|v| v.as_i64().ok_or("expected signed Unix time endpoint"))
                    .transpose()
            };
            Ok(Grant {
                certificate: local_der(directory, &row["certificate"], 1 << 20)?,
                issuer: local_der(directory, &row["issuer"], 1 << 20)?,
                first_sequence: uint("first_sequence")?,
                last_sequence: uint("last_sequence")?,
                not_before: time("not_before")?,
                not_after: time("not_after")?,
            })
        })
        .collect()
}

pub(crate) fn load(
    data: &Value,
    directory: &Path,
    scratch: &Path,
    scope: Policy<'_>,
) -> Result<Trust> {
    let archival = scope.mode == Mode::Archival;
    let allowed = data["infrastructure_algorithms"]
        .as_array()
        .ok_or("supply allowed infrastructure OIDs")?
        .iter()
        .map(|v| {
            v.as_str()
                .map(str::to_owned)
                .ok_or("expected dotted algorithm OID")
        })
        .collect::<std::result::Result<BTreeSet<_>, _>>()?;
    let aligned_crls = match data.get("aligned_crls") {
        Some(values) => {
            let list = values.as_array().ok_or("expected DER CRL filename list")?;
            if list.len() > 16 {
                return Err("more than 16 external CRLs".into());
            }
            let mut result = Vec::with_capacity(list.len());
            let mut remaining = 1usize << 20;
            for file in list {
                let der = local_der(directory, file, remaining)?;
                remaining -= der.len();
                result.push(der);
            }
            result
        }
        None => Vec::new(),
    };
    let executable = PathBuf::from(
        data["executable"]
            .as_str()
            .ok_or("missing absolute OpenSSL executable path")?,
    );
    if !executable.is_absolute() {
        return Err("OpenSSL executable must be an absolute path".into());
    }
    let tsa_policy = if archival {
        hex::decode(
            data["tsa_policy_der_oid"]
                .as_str()
                .ok_or("missing timestamp policy OID")?,
        )?
    } else {
        Vec::new()
    };
    let trust = Trust {
        operation: Mutex::new(()),
        archive: scope.archive,
        purpose: scope.purpose.to_owned(),
        mode: scope.mode,
        executable,
        scratch: scratch.to_owned(),
        ml: grants(data, "ml", directory, true)?,
        slh: grants(data, "slh", directory, archival)?,
        tsa: grants(data, "tsa", directory, archival)?,
        tsa_policy,
        aligned_crls,
        allowed,
        max_crl_age_seconds: data
            .get("max_crl_age_seconds")
            .map(|v| v.as_u64().ok_or("invalid CRL age limit"))
            .transpose()?
            .unwrap_or(86_400),
    };
    trust.validate()?;
    Ok(trust)
}
