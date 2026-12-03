// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Offline P11 evidence provider with an explicitly pinned direct issuer per grant.
#[path = "pki.rs"]
mod pki;

use purrdf_gts::v2::certification::{
    CmsSuite, Credential, Evidence, GenerationTime, Infrastructure, Mode, Policy, SignerEvidence,
    TimestampEvidence, TrustError, TrustKind, Verified,
};
use purrdf_hash::sha2::Sha512;
use std::{
    collections::BTreeSet,
    fs, io,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Mutex,
};

type Result<T> = std::result::Result<T, TrustError>;
fn error(kind: TrustKind, message: &'static str) -> TrustError {
    TrustError::new(kind, message)
}
fn io_error(cause: io::Error) -> TrustError {
    TrustError::from_native(TrustKind::Refused, cause)
}

pub(crate) struct Grant {
    pub certificate: Vec<u8>,
    pub issuer: Vec<u8>,
    pub first_sequence: Option<u64>,
    pub last_sequence: Option<u64>,
    pub not_before: Option<i64>,
    pub not_after: Option<i64>,
}

impl Grant {
    fn validate(&self) -> Result<()> {
        let sequence = match (self.first_sequence, self.last_sequence) {
            (Some(first), Some(last)) => first > 0 && first <= last,
            (None, None) => true,
            _ => false,
        };
        let time = match (self.not_before, self.not_after) {
            (Some(first), Some(last)) => first <= last,
            (None, None) => true,
            _ => false,
        };
        if !sequence || !time || self.first_sequence.is_none() && self.not_before.is_none() {
            return Err(error(
                TrustKind::Invalid,
                "grant requires a bounded inclusive sequence or UTC time interval",
            ));
        }
        Ok(())
    }
    fn check(&self, when: &GenerationTime, sequence: u64) -> Result<()> {
        self.validate()?;
        if self.first_sequence.is_some_and(|first| sequence < first)
            || self.last_sequence.is_some_and(|last| sequence > last)
            || self.not_before.is_some_and(|start| when.seconds < start)
            || self.not_after.is_some_and(|end| after(when, end))
        {
            return Err(error(
                TrustKind::Untrusted,
                "certificate outside the authorized interval",
            ));
        }
        Ok(())
    }
}

fn after(t: &GenerationTime, second: i64) -> bool {
    t.seconds > second || (t.seconds == second && (t.leap_second || !t.fraction.is_empty()))
}

pub(crate) struct Trust {
    pub operation: Mutex<()>,
    pub archive: [u8; 32],
    pub purpose: String,
    pub mode: Mode,
    pub executable: PathBuf,
    pub scratch: PathBuf,
    pub ml: Vec<Grant>,
    pub slh: Vec<Grant>,
    pub tsa: Vec<Grant>,
    pub tsa_policy: Vec<u8>,
    pub aligned_crls: Vec<Vec<u8>>,
    pub allowed: BTreeSet<String>,
    pub max_crl_age_seconds: u64,
}

impl Trust {
    pub(crate) fn validate(&self) -> Result<()> {
        if !self.executable.is_absolute() || !self.executable.is_file() {
            return Err(error(
                TrustKind::Refused,
                "supply an absolute path to the trusted OpenSSL executable",
            ));
        }
        if self.purpose.is_empty()
            || self.purpose.len() > 255
            || self.ml.is_empty()
            || self.allowed.is_empty()
            || self.mode == Mode::Archival
                && (self.slh.is_empty() || self.tsa.is_empty() || self.tsa_policy.is_empty())
        {
            return Err(error(
                TrustKind::Invalid,
                "incomplete certification trust policy",
            ));
        }
        if self.aligned_crls.len() > 16
            || self
                .aligned_crls
                .iter()
                .try_fold(0usize, |n, c| n.checked_add(c.len()))
                .is_none_or(|n| n > 1 << 20)
        {
            return Err(error(
                TrustKind::Refused,
                "external revocation evidence exceeds the profile limit",
            ));
        }
        let mut pins = BTreeSet::new();
        let mut assigned = BTreeSet::new();
        for grants in [&self.ml, &self.slh, &self.tsa] {
            let mut role_keys = BTreeSet::new();
            for grant in grants {
                grant.validate()?;
                let leaf = pki::certificate(&grant.certificate)?;
                if !pins.insert(Sha512::digest(&grant.certificate)) || assigned.contains(leaf.spki)
                {
                    return Err(error(
                        TrustKind::Invalid,
                        "a certificate or public key has conflicting role assignments",
                    ));
                }
                role_keys.insert(leaf.spki);
            }
            assigned.extend(role_keys);
        }
        Ok(())
    }

    fn scope(&self, policy: Policy<'_>) -> Result<()> {
        if self.archive != policy.archive
            || self.purpose != policy.purpose
            || self.mode != policy.mode
        {
            return Err(error(
                TrustKind::Untrusted,
                "archive, purpose or mode outside the trust grant",
            ));
        }
        Ok(())
    }

    fn grant<'a>(&self, grants: &'a [Grant], pin: &[u8; 64]) -> Result<&'a Grant> {
        let mut found = grants
            .iter()
            .filter(|g| &Sha512::digest(&g.certificate) == pin);
        let Some(grant) = found.next() else {
            return Err(error(
                TrustKind::Untrusted,
                "no grant for the authenticated certificate",
            ));
        };
        if found.next().is_some() {
            return Err(error(TrustKind::Untrusted, "ambiguous certificate grant"));
        }
        Ok(grant)
    }

    fn allow(&self, used: &Infrastructure) -> Result<()> {
        if used.iter().any(|(_, oid)| !self.allowed.contains(*oid)) {
            return Err(error(
                TrustKind::Untrusted,
                "infrastructure algorithm outside caller allow-list",
            ));
        }
        Ok(())
    }

    fn with_scratch<T>(&self, work: impl FnOnce(&Path) -> Result<T>) -> Result<T> {
        let _guard = self
            .operation
            .lock()
            .map_err(|_| error(TrustKind::Refused, "interrupted trust operation"))?;
        let dir = self.scratch.join("verification");
        let mut builder = fs::DirBuilder::new();
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(&dir).map_err(io_error)?;
        let result = work(&dir);
        fs::remove_dir_all(dir).map_err(io_error)?;
        result
    }

    fn run(&self, dir: &Path, args: &[&str], kind: TrustKind) -> Result<()> {
        if !self.executable.is_absolute() {
            return Err(error(
                TrustKind::Refused,
                "OpenSSL executable must be an absolute path",
            ));
        }
        let output = Command::new(&self.executable)
            .env_clear()
            .current_dir(dir)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .output()
            .map_err(io_error)?;
        let stderr = String::from_utf8_lossy(&output.stderr);
        if output.status.success()
            && (args[0] != "crl" || stderr.lines().any(|line| line == "verify OK"))
        {
            return Ok(());
        }
        let reason = stderr.to_ascii_lowercase();
        let kind = if [
            "algorithm not supported",
            "unsupported algorithm",
            "provider signature not supported",
            "operation not supported",
            "unknown option",
            "unknown cipher",
            "inner_evp_generic_fetch:unsupported",
        ]
        .iter()
        .any(|s| reason.contains(s))
        {
            TrustKind::Refused
        } else {
            kind
        };
        Err(TrustError::new(
            kind,
            format!(
                "OpenSSL {} failed ({}) {}",
                args[0],
                output.status,
                stderr.trim()
            ),
        ))
    }

    fn pem(&self, dir: &Path, der: &[u8], output: &str) -> Result<()> {
        fs::write(dir.join("certificate.der"), der).map_err(io_error)?;
        self.run(
            dir,
            &[
                "x509",
                "-inform",
                "DER",
                "-in",
                "certificate.der",
                "-out",
                output,
            ],
            TrustKind::Invalid,
        )
    }

    fn status(
        &self,
        dir: &Path,
        grant: &Grant,
        crls: &[&[u8]],
        when: &GenerationTime,
        prior: Option<&GenerationTime>,
    ) -> Result<Infrastructure> {
        let leaf = pki::certificate(&grant.certificate)?;
        let issuer = pki::certificate(&grant.issuer)?;
        if !issuer.ca || issuer.usage.is_none_or(|bits| bits & 0x06 != 0x06) {
            return Err(error(
                TrustKind::Untrusted,
                "direct issuer lacks CA, keyCertSign or cRLSign authority",
            ));
        }
        self.pem(dir, &grant.issuer, "issuer.pem")?;
        let mut selected = None;
        for &der in crls {
            let crl = pki::crl(der)?;
            if !crl.applicable(&issuer)? {
                continue;
            }
            let algorithm = crl.algorithm();
            if algorithm
                .as_ref()
                .is_ok_and(|oid| pki::signing_key(oid).is_some_and(|key| key != issuer.key))
            {
                continue;
            }
            let usage = algorithm
                .and_then(|oid| pki::signature_usage(issuer.key, oid, true))
                .and_then(|mut used| {
                    used.insert(("issuer_key", issuer.key));
                    self.allow(&used)?;
                    Ok(used)
                });
            let used = match usage {
                Ok(used) => used,
                // A chain can carry status records for unrelated issuing CAs.
                Err(_) if crl.issuer != issuer.subject => continue,
                Err(e) => return Err(e),
            };
            fs::write(dir.join("status.der"), der).map_err(io_error)?;
            // OpenSSL checks the CRL's issuer name and signature against this
            // exact trusted issuer. Names alone cannot distinguish rotated CAs.
            match self.run(
                dir,
                &[
                    "crl",
                    "-verify",
                    "-noout",
                    "-inform",
                    "DER",
                    "-in",
                    "status.der",
                    "-CAfile",
                    "issuer.pem",
                    "-no-CApath",
                    "-no-CAstore",
                ],
                TrustKind::Untrusted,
            ) {
                Ok(()) => {}
                Err(e) if e.kind == TrustKind::Untrusted => continue,
                Err(e) => return Err(e),
            }
            if selected.replace((crl, used)).is_some() {
                return Err(error(
                    TrustKind::Untrusted,
                    "multiple authenticated CRLs for a direct issuer",
                ));
            }
        }
        let (crl, used) = selected.ok_or_else(|| {
            error(
                TrustKind::Untrusted,
                "no authenticated CRL for the direct issuer",
            )
        })?;
        crl.status(&leaf, &issuer, when, prior, self.max_crl_age_seconds)?;
        Ok(used)
    }

    fn path(
        &self,
        dir: &Path,
        grant: &Grant,
        crls: &[&[u8]],
        when: &GenerationTime,
        sequence: u64,
    ) -> Result<Infrastructure> {
        grant.check(when, sequence)?;
        let leaf = pki::certificate(&grant.certificate)?;
        let issuer = pki::certificate(&grant.issuer)?;
        if leaf.ca
            || leaf.usage.is_some_and(|bits| bits & 0xc0 == 0)
            || [&leaf, &issuer]
                .into_iter()
                .any(|c| when.seconds < c.start || after(when, c.end))
        {
            return Err(error(
                TrustKind::Untrusted,
                "certificate validity or signing key usage does not cover the claim",
            ));
        }
        let mut used = pki::signature_usage(issuer.key, leaf.signature()?, false)?;
        self.allow(&used)?;
        used.extend(self.status(dir, grant, crls, when, None)?);
        self.pem(dir, &grant.certificate, "leaf.pem")?;
        // Both certificate validity intervals were checked at full timestamp
        // precision. Only this direct issuer is available for path building.
        self.run(
            dir,
            &[
                "verify",
                "-purpose",
                "any",
                "-partial_chain",
                "-no_check_time",
                "-CAfile",
                "issuer.pem",
                "-no-CApath",
                "-no-CAstore",
                "leaf.pem",
            ],
            TrustKind::Untrusted,
        )?;
        Ok(used)
    }
}

impl Evidence for Trust {
    fn aligned_crls(&self) -> &[Vec<u8>] {
        &self.aligned_crls
    }
    fn timestamp(&self, input: TimestampEvidence<'_>) -> Result<Credential<'_>> {
        self.scope(input.scope)?;
        if input.policy_oid != self.tsa_policy || after(input.time, input.scope.verification_time) {
            return Err(error(
                TrustKind::Untrusted,
                "timestamp time or policy outside the caller grant",
            ));
        }
        let grant = self.grant(&self.tsa, input.certificate)?;
        let leaf = pki::certificate(&grant.certificate)?;
        if !leaf.tsa {
            return Err(error(
                TrustKind::Untrusted,
                "TSA requires critical exclusive timeStamping EKU",
            ));
        }
        if input.signature_oid != leaf.key
            || !matches!(
                (leaf.key, input.digest_oid),
                (pki::RSA, pki::SHA256 | pki::SHA384 | pki::SHA512)
                    | (pki::ML, pki::SHA512 | pki::SHAKE256)
                    | (pki::SLH, pki::SHA512)
            )
        {
            return Err(error(
                TrustKind::Refused,
                "unsupported timestamp key, digest or signature combination",
            ));
        }
        let mut used = Infrastructure::from([
            ("tsa_key", leaf.key),
            ("tsa_signature", input.signature_oid),
            ("tsa_digest", input.digest_oid),
        ]);
        self.allow(&used)?;
        used.extend(self.with_scratch(|dir| {
            let path = self.path(dir, grant, input.crls, input.time, input.sequence)?;
            fs::write(dir.join("stamp.der"), input.token).map_err(io_error)?;
            self.run(
                dir,
                &[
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
                    "-partial_chain",
                    "-no_check_time",
                    "-CAfile",
                    "issuer.pem",
                    "-no-CApath",
                    "-no-CAstore",
                ],
                TrustKind::Invalid,
            )?;
            Ok(path)
        })?);
        Ok(Credential {
            certificate: &grant.certificate,
            issuer: &grant.issuer,
            infrastructure: used,
        })
    }

    fn signer(&self, input: SignerEvidence<'_>) -> Result<Credential<'_>> {
        self.scope(input.policy)?;
        let grants = if input.suite == CmsSuite::SlhDsaSha2_256s {
            &self.slh
        } else {
            &self.ml
        };
        let grant = self.grant(grants, input.certificate)?;
        let used =
            self.with_scratch(|dir| self.path(dir, grant, input.crls, input.time, input.sequence))?;
        Ok(Credential {
            certificate: &grant.certificate,
            issuer: &grant.issuer,
            infrastructure: used,
        })
    }

    fn predecessor(
        &self,
        policy: Policy<'_>,
        previous: &Verified,
        crls: &[&[u8]],
        when: &GenerationTime,
    ) -> Result<Infrastructure> {
        self.scope(policy)?;
        let ([ml, slh], Some(tsa), Some(prior)) = (
            previous.signers.as_slice(),
            previous.tsa.as_ref(),
            previous.timestamp.as_ref(),
        ) else {
            return Err(error(
                TrustKind::Invalid,
                "incomplete authenticated predecessor",
            ));
        };
        self.with_scratch(|dir| {
            let mut used = Infrastructure::new();
            let mut unknown = None;
            for (grants, pin) in [
                (&self.ml, &ml.certificate),
                (&self.slh, &slh.certificate),
                (&self.tsa, tsa),
            ] {
                match self
                    .grant(grants, pin)
                    .and_then(|g| self.status(dir, g, crls, when, Some(prior)))
                {
                    Ok(observed) => used.extend(observed),
                    Err(e) if e.kind == TrustKind::Revoked => return Err(e),
                    Err(e) => {
                        unknown.get_or_insert(e);
                    }
                }
            }
            unknown.map_or(Ok(used), Err)
        })
    }
}
