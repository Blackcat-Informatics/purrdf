// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The pin file: every external artifact an engine run depends on, by digest.

use purrdf_lex::json::{self, Value};

use super::EngineError;

/// One archive pinned by URL and SHA-256.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Archive {
    /// The released version label.
    pub version: String,
    /// The archive file name.
    pub archive: String,
    /// The one top-level directory the archive extracts to.
    pub directory: String,
    /// Where the archive is fetched from.
    pub url: String,
    /// The pinned SHA-256 of the archive.
    pub sha256: String,
}

/// The pinned Apache Jena distribution and the signature material that
/// authenticates it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JenaPin {
    /// The distribution archive.
    pub archive: Archive,
    /// The detached signature's URL.
    pub signature_url: String,
    /// The pinned SHA-256 of the detached signature.
    pub signature_sha256: String,
    /// The fingerprint that must have made the signature.
    pub signer: String,
    /// The release signing keys' URL.
    pub keys_url: String,
    /// The pinned SHA-256 of the keys file.
    pub keys_sha256: String,
}

/// The hash-locked Python engine set.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PythonPin {
    /// The engine label recorded in reports.
    pub engine: String,
    /// The lock file name, beside the pin file.
    pub requirements: String,
    /// The pinned SHA-256 of the lock file.
    pub requirements_sha256: String,
    /// The package index the lock's artifacts are fetched from.
    pub index: String,
}

/// Every pinned input of the engine lane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pins {
    /// The only platform the pinned JDK runs on.
    pub platform: String,
    /// Apache Jena.
    pub jena: JenaPin,
    /// The JDK Jena runs on.
    pub jdk: Archive,
    /// pySHACL with RDFLib and OWL-RL.
    pub python: PythonPin,
}

fn text(value: &Value, name: &str) -> Result<String, EngineError> {
    value
        .get(name)
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| EngineError::Pins(format!("`{name}` is absent or not a string")))
}

fn section<'a>(value: &'a Value, name: &str) -> Result<&'a Value, EngineError> {
    value
        .get(name)
        .ok_or_else(|| EngineError::Pins(format!("section `{name}` is absent")))
}

fn archive(value: &Value) -> Result<Archive, EngineError> {
    let archive = Archive {
        version: text(value, "version")?,
        archive: text(value, "archive")?,
        directory: text(value, "directory")?,
        url: text(value, "url")?,
        sha256: text(value, "sha256")?,
    };
    digest_form(&archive.sha256)?;
    Ok(archive)
}

fn digest_form(digest: &str) -> Result<(), EngineError> {
    if digest.len() == 64
        && digest
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
    {
        Ok(())
    } else {
        Err(EngineError::Pins(format!(
            "`{digest}` is not a lowercase SHA-256"
        )))
    }
}

impl Pins {
    /// Read the pin file.
    ///
    /// # Errors
    /// Refuses malformed JSON, an unknown contract version, a missing field or a
    /// digest that is not a lowercase SHA-256.
    pub fn parse(bytes: &[u8]) -> Result<Self, EngineError> {
        let root = json::read_slice(bytes, json::Limits::DEFAULT)
            .map_err(|error| EngineError::Pins(error.to_string()))?;
        if root.get("contractVersion").and_then(Value::as_u64) != Some(1) {
            return Err(EngineError::Pins("unknown contract version".to_owned()));
        }
        let jena = section(&root, "jena")?;
        let python = section(&root, "python")?;
        let pins = Self {
            platform: text(&root, "platform")?,
            jena: JenaPin {
                archive: archive(jena)?,
                signature_url: text(jena, "signatureUrl")?,
                signature_sha256: text(jena, "signatureSha256")?,
                signer: text(jena, "signer")?,
                keys_url: text(jena, "keysUrl")?,
                keys_sha256: text(jena, "keysSha256")?,
            },
            jdk: archive(section(&root, "jdk")?)?,
            python: PythonPin {
                engine: text(python, "engine")?,
                requirements: text(python, "requirements")?,
                requirements_sha256: text(python, "requirementsSha256")?,
                index: text(python, "index")?,
            },
        };
        digest_form(&pins.jena.signature_sha256)?;
        digest_form(&pins.jena.keys_sha256)?;
        digest_form(&pins.python.requirements_sha256)?;
        Ok(pins)
    }
}
