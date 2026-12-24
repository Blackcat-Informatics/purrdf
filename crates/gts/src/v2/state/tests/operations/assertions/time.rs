// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Create an offline policy 2 proof for the exact signed observation.
//! The host adapter receives public certificates and evidence. Synthetic
//! signing keys stay in memory and travel only over subprocess pipes.

use crate::observation_trust as openssl;
use crate::v2::{
    ReadLimits,
    certification::{self, Limits, Mode, Policy, Roles, SignedEvidence, Stream},
    state::{
        Charges, Meter, Release,
        observation::{Check, Report, Status, TimeProof},
    },
};
use purrdf_hash::{hex, sha2::Sha512, wipe_secret};
use std::{
    fs,
    io::Write,
    process::{Command, Stdio},
    time::{SystemTime, UNIX_EPOCH},
};

struct TestKey(Vec<u8>);

impl Drop for TestKey {
    fn drop(&mut self) {
        wipe_secret(&mut self.0);
    }
}

pub(super) fn examine(bytes: &[u8], release: &Release<'_>, check: &Check<'_>) -> Report {
    let scratch = purrdf_testkit::TempDir::for_unit_test().unwrap();
    let dir = scratch.path();
    let executable = std::env::var_os("PURRDF_TEST_OPENSSL").map_or_else(
        || std::path::PathBuf::from("/usr/bin/openssl"),
        std::path::PathBuf::from,
    );
    let run = |args: &[&str], input: &[u8]| {
        let mut child = Command::new(&executable)
            .args(args)
            .current_dir(dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child.stdin.take().unwrap().write_all(input).unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "OpenSSL {} failed with {}",
            args[0],
            output.status
        );
        output.stdout
    };
    let rsa = || {
        TestKey(run(
            &[
                "genpkey",
                "-algorithm",
                "RSA",
                "-pkeyopt",
                "rsa_keygen_bits:3072",
            ],
            &[],
        ))
    };
    let issuer = rsa();
    run(
        &[
            "req",
            "-new",
            "-x509",
            "-key",
            "/dev/stdin",
            "-sha512",
            "-subj",
            "/CN=Example Issuer",
            "-addext",
            "basicConstraints=critical,CA:TRUE",
            "-addext",
            "keyUsage=critical,keyCertSign,cRLSign",
            "-days",
            "30",
            "-out",
            "issuer.pem",
        ],
        &issuer.0,
    );
    let ca = run(&["x509", "-in", "issuer.pem", "-outform", "DER"], &[]);
    let ml = TestKey(run(&["genpkey", "-algorithm", "ML-DSA-87"], &[]));
    let slh = TestKey(run(&["genpkey", "-algorithm", "SLH-DSA-SHA2-256s"], &[]));
    let tsa = rsa();
    let grant = |name: &str, serial: &str, key: &[u8]| {
        run(
            &[
                "req",
                "-new",
                "-key",
                "/dev/stdin",
                "-subj",
                &format!("/CN=Example {name}"),
                "-out",
                "request.csr",
            ],
            key,
        );
        let usage = if name == "tsa" {
            "extendedKeyUsage=critical,timeStamping\n"
        } else {
            ""
        };
        fs::write(
            dir.join("ext.cnf"),
            format!(
                "basicConstraints=critical,CA:FALSE\nkeyUsage=critical,digitalSignature\n{usage}"
            ),
        )
        .unwrap();
        let file = format!("{name}.pem");
        run(
            &[
                "x509",
                "-req",
                "-in",
                "request.csr",
                "-CA",
                "issuer.pem",
                "-CAkey",
                "/dev/stdin",
                "-set_serial",
                serial,
                "-days",
                "10",
                "-sha512",
                "-extfile",
                "ext.cnf",
                "-out",
                &file,
            ],
            &issuer.0,
        );
        openssl::Grant {
            certificate: run(&["x509", "-in", &file, "-outform", "DER"], &[]),
            issuer: ca.clone(),
            first_sequence: Some(1),
            last_sequence: Some(1),
            not_before: None,
            not_after: None,
        }
    };
    let trust = openssl::Trust {
        operation: std::sync::Mutex::new(()),
        archive: [0x41; 32],
        purpose: "validation".into(),
        mode: Mode::Archival,
        executable: executable.clone(),
        scratch: dir.into(),
        ml: vec![grant("ml", "2", &ml.0)],
        slh: vec![grant("slh", "3", &slh.0)],
        tsa: vec![grant("tsa", "4", &tsa.0)],
        tsa_policy: vec![43, 6, 1, 4, 1, 0x81, 0xfd, 0x59, 1],
        aligned_crls: vec![],
        allowed: [
            "1.2.840.113549.1.1.1",
            "1.2.840.113549.1.1.13",
            "2.16.840.1.101.3.4.2.3",
            "2.16.840.1.101.3.4.2.1",
        ]
        .into_iter()
        .map(str::to_string)
        .collect(),
        max_crl_age_seconds: 86400,
    };
    trust.validate().unwrap();
    fs::write(dir.join("index"), b"").unwrap();
    fs::write(dir.join("ca.cnf"), "[ca]\ndefault_ca=example\n[example]\ndatabase=index\ncertificate=issuer.pem\ndefault_md=sha512\ndefault_crl_days=2\n").unwrap();
    run(
        &[
            "ca",
            "-gencrl",
            "-config",
            "ca.cnf",
            "-keyfile",
            "/dev/stdin",
            "-out",
            "status.pem",
        ],
        &issuer.0,
    );
    let crl = run(&["crl", "-in", "status.pem", "-outform", "DER"], &[]);
    let limits = Limits {
        bytes: 200_000,
        items: 256,
        item_bytes: 65536,
        links: 4,
        crls: 16,
        crypto_operations: 400,
        evidence_bytes: 200_000,
    };
    let at = i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs(),
    )
    .unwrap()
        + 300;
    let policy = Policy {
        archive: trust.archive,
        purpose: &trust.purpose,
        mode: Mode::Archival,
        verification_time: at,
    };
    let mut stream = Stream::new(policy, limits, &trust).unwrap();
    stream.feed(bytes).unwrap();
    let prefix = stream.into_prefix().unwrap();
    let roles = Roles {
        ml: Sha512::digest(&trust.ml[0].certificate),
        slh: Some(Sha512::digest(&trust.slh[0].certificate)),
    };
    let statement = prefix.statement(roles).unwrap();
    fs::write(dir.join("statement"), &statement).unwrap();
    let sign = |leaf: &str, md: &str, key: &[u8]| {
        run(
            &[
                "cms",
                "-sign",
                "-signer",
                leaf,
                "-inkey",
                "/dev/stdin",
                "-binary",
                "-md",
                md,
                "-no_signing_time",
                "-nosmimecap",
                "-in",
                "statement",
                "-outform",
                "DER",
            ],
            key,
        )
    };
    let a = sign("ml.pem", "shake256", &ml.0);
    let b = sign("slh.pem", "sha512", &slh.0);
    let signatures = [a.as_slice(), b.as_slice()];
    let crls = [crl.as_slice()];
    let imprint = certification::timestamp_imprint(&statement, &signatures, &crls);
    let digest = hex::encode(&imprint);
    fs::write(dir.join("serial"), "01\n").unwrap();
    fs::write(dir.join("tsa.cnf"),"[tsa]\ndefault_tsa=example\n[example]\nserial=serial\nsigner_cert=tsa.pem\ncerts=issuer.pem\nsigner_key=/dev/stdin\nsigner_digest=sha512\ndefault_policy=1.3.6.1.4.1.32473.1\ndigests=sha512\nordering=no\ntsa_name=no\ness_cert_id_chain=no\ness_cert_id_alg=sha512\n").unwrap();
    run(
        &[
            "ts", "-query", "-cert", "-sha512", "-digest", &digest, "-out", "query",
        ],
        &[],
    );
    let token = run(
        &[
            "ts",
            "-reply",
            "-config",
            "tsa.cnf",
            "-queryfile",
            "query",
            "-token_out",
        ],
        &tsa.0,
    );
    let evidence = SignedEvidence {
        signatures: &signatures,
        stamp: Some(&token),
        crls: &crls,
    };
    let suffix = prefix.certify(roles, &evidence, limits, &trust).unwrap();
    let mut archive = bytes.to_vec();
    archive.extend_from_slice(&suffix);
    let proof = TimeProof::verify(&archive, policy, limits, &trust, None).unwrap();
    assert_eq!(proof.report().status, certification::Status::Certified);
    assert_eq!(
        proof.report().head.as_ref().unwrap().offset,
        bytes.len() as u64
    );
    let check = Check {
        time: Some(&proof),
        at,
        ..*check
    };
    let mut meter = Meter::new(Charges {
        values: [1 << 28; 10],
    });
    let verify = |carrier: &[u8], meter: &mut Meter| {
        release
            .verify_observations(carrier, &check, ReadLimits::default(), meter)
            .unwrap()
    };
    let report = verify(&archive, &mut meter);
    assert!(report.accepts(0, false, true));
    assert_eq!(report.statements[0].claimed.unwrap().seconds, 0);
    assert_eq!(report.independent_time, Status::Verified);
    let other = verify(bytes, &mut meter);
    assert_eq!(other.independent_time, Status::Invalid);
    assert!(!other.accepts(0, false, true));
    report
}
