// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Explicit offline trust for a deployment with a directly issuing CA. The
//! caller controls the OpenSSL executable, private scratch directory, clock,
//! root certificate, role assignments and timestamp policy.
use purrdf_gts::v2::certification::{
    CmsSuite, Evidence, Mode, Policy, SignerEvidence, TimestampEvidence,
};
use purrdf_hash::sha2::Sha512;
use std::{fs, io, path::Path, process::Command, sync::Mutex};

pub(crate) struct Trust<'a> {
    pub operation: Mutex<()>,
    pub scope: Policy<'a>,
    pub now: i64,
    pub executable: &'a Path,
    pub scratch: &'a Path,
    pub issuer: &'a [u8],
    pub ml: Vec<Vec<u8>>,
    pub slh: Vec<Vec<u8>>,
    pub tsa: &'a [u8],
    pub tsa_policy: &'a [u8],
}

impl Trust<'_> {
    fn run(&self, args: &[&str]) -> io::Result<Vec<u8>> {
        let output = Command::new(self.executable)
            .current_dir(self.scratch)
            .args(args)
            .output()?;
        if output.status.success() {
            Ok(output.stdout)
        } else {
            Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "OpenSSL {} failed: {}",
                    args[0],
                    String::from_utf8_lossy(&output.stderr)
                ),
            ))
        }
    }

    fn path(&self, leaf: &[u8], crls: &[&[u8]]) -> io::Result<()> {
        fs::write(self.scratch.join("root.der"), self.issuer)?;
        let mut ca = self.run(&["x509", "-inform", "DER", "-in", "root.der"])?;
        for crl in crls {
            fs::write(self.scratch.join("crl.der"), crl)?;
            ca.extend(self.run(&["crl", "-inform", "DER", "-in", "crl.der"])?);
        }
        fs::write(self.scratch.join("authorities.pem"), ca)?;
        fs::write(self.scratch.join("leaf.der"), leaf)?;
        self.run(&[
            "x509", "-inform", "DER", "-in", "leaf.der", "-out", "leaf.pem",
        ])?;
        Ok(())
    }

    fn check_scope(&self, policy: Policy<'_>) -> io::Result<()> {
        if self.scope.archive != policy.archive
            || self.scope.purpose != policy.purpose
            || self.scope.mode != policy.mode
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "archive, purpose or profile is outside the trust grant",
            ));
        }
        Ok(())
    }
}

impl Evidence for Trust<'_> {
    type Error = io::Error;
    fn timestamp(&self, input: TimestampEvidence<'_>) -> io::Result<&[u8]> {
        let _operation = self
            .operation
            .lock()
            .map_err(|_| io::Error::other("interrupted trust operation"))?;
        self.check_scope(input.scope)?;
        if input.time > self.now
            || input.policy_oid != self.tsa_policy
            || self.tsa.is_empty()
            || input.crls.is_empty()
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "untrusted timestamp time, policy, authority or revocation status",
            ));
        }
        self.path(self.tsa, input.crls)?;
        fs::write(self.scratch.join("stamp.der"), input.token)?;
        let time = input.time.to_string();
        // -nointern binds the signing key to the exact externally pinned TSA.
        // OpenSSL's timestampsign purpose checks critical, exclusive timeStamping.
        self.run(&[
            "cms",
            "-verify",
            "-cades",
            "-binary",
            "-inform",
            "DER",
            "-in",
            "stamp.der",
            "-nointern",
            "-certfile",
            "leaf.pem",
            "-purpose",
            "timestampsign",
            "-CAfile",
            "authorities.pem",
            "-no-CApath",
            "-no-CAstore",
            "-attime",
            &time,
            "-crl_check",
        ])?;
        Ok(self.tsa)
    }

    fn signer(&self, input: SignerEvidence<'_>) -> io::Result<&[u8]> {
        let _operation = self
            .operation
            .lock()
            .map_err(|_| io::Error::other("interrupted trust operation"))?;
        self.check_scope(input.policy)?;
        let (grants, other) = if input.suite == CmsSuite::SlhDsaSha2_256s {
            (&self.slh, &self.ml)
        } else {
            (&self.ml, &self.slh)
        };
        let mut found = grants
            .iter()
            .filter(|cert| &Sha512::digest(cert) == input.certificate);
        let cert = found.next().ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::PermissionDenied,
                "no grant for signer certificate",
            )
        })?;
        if found.next().is_some() || other.contains(cert) || cert == self.tsa || cert == self.issuer
        {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "signer certificate must have a unique, independent role",
            ));
        }
        let time = input.time.unwrap_or(self.now).to_string();
        self.path(cert, input.crls)?;
        let mut args = vec![
            "verify",
            "-CAfile",
            "authorities.pem",
            "-no-CApath",
            "-no-CAstore",
            "-purpose",
            "any",
            "-attime",
            &time,
        ];
        if input.policy.mode == Mode::Archival || !input.crls.is_empty() {
            args.push("-crl_check");
        }
        args.push("leaf.pem");
        self.run(&args)?;
        Ok(cert)
    }
}
