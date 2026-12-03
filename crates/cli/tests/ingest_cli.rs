// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! End-to-end coverage of `convert`'s INPUT ADMISSION contract: GTS bundles, an ordered
//! multi-source list merged by the deterministic dataset union, and gzip / zstd transport
//! on both files and stdin. Drives the real binary via `CARGO_BIN_EXE_purrdf`.
//!
//! Three properties are load-bearing throughout and each has its own test rather than
//! being assumed by the others:
//!
//! * a GTS file is read through the AUTHORITATIVE importer, so the same blank-node label
//!   in two segments stays two DISTINCT nodes, and the envelope material the RDF dataset
//!   cannot carry is reported with the counts the importer actually produced;
//! * a multi-source union is order-independent, collapses duplicate ground quads, and
//!   keeps each source's blank nodes in its own scope — while the SINGLE-source path is
//!   left byte-identical, because the union re-scopes blank nodes even for one input;
//! * a truncated or mis-declared transport stream fails closed, with no partial output
//!   file left behind.

use std::path::Path;

mod support;
use support::{path, run, run_with_input as run_with_stdin, stderr, write_file};

use purrdf_gts::model::Term;
use purrdf_gts::writer::Writer;

/// A default-graph N-Triples fixture. Shares one quad with [`SEED_RIGHT`] (so the union
/// has something to deduplicate) and carries a blank node labelled `_:b0` (so the
/// standardize-apart discipline has something to keep apart).
const SEED_LEFT: &str = concat!(
    "<http://example.org/s> <http://example.org/p> <http://example.org/shared> .\n",
    "<http://example.org/left> <http://example.org/p> \"left\" .\n",
    "<http://example.org/left> <http://example.org/rel> _:b0 .\n",
    "_:b0 <http://example.org/kind> \"left-node\" .\n",
);

/// The second fixture: the SAME shared quad, its own quad, and its own `_:b0`.
const SEED_RIGHT: &str = concat!(
    "<http://example.org/s> <http://example.org/p> <http://example.org/shared> .\n",
    "<http://example.org/right> <http://example.org/p> \"right\" .\n",
    "<http://example.org/right> <http://example.org/rel> _:b0 .\n",
    "_:b0 <http://example.org/kind> \"right-node\" .\n",
);

/// A third fixture in a DIFFERENT syntax, so a mixed-format list is exercised.
const SEED_THIRD_TRIG: &str = concat!(
    "<http://example.org/third> <http://example.org/p> \"third\" .\n",
    "<http://example.org/g> { <http://example.org/gs> <http://example.org/gp> \"g\" . }\n",
);

const AUTHENTICATED_GTS_HEX: &str = "87010201018101810181018b0209f5f4825820aed9c3796c4d24e1e9f62276ec6d12f473f7b556d4ce8c7722eb5bc91f69a511810118195820bf7c77ab6065e6df5cac5256b37a5f0b2072d6265d76819adbd25a4315a76af18101581961757468656e7469636174656420524446206361727269657258206a677f9e0065b7d4e626c5851133cbc4d2f1861ac7d5da1c0f4117a53c8163cf808b020ef4f482015820f733a13df0147a3b287b67766b9bffd703ffe388bdb11a51928507e429d677710058203509b2354ccb23077193aa8d11f579a6d31f8490068cb9663d801d4492379251810140582073a855b48ee9eceedb836f2f507ac31741bc9ffe8a795eeb36822a77d63b97908183015820d519e4273f46432028dcc1e5368194b2928c393f3ea5e9bea846df682976440f584072a5c12bf3715c6df5e3fb71f618335f8505beccaa95caac330e992e91a7c409fc63ddfc376072a72340c5e5b5c82957f9e7174f605461a3386b9eed94712305";
const AUTHENTICATED_GTS_HEAD: &str =
    "73a855b48ee9eceedb836f2f507ac31741bc9ffe8a795eeb36822a77d63b9790";
const AUTHENTICATED_GTS_KEY: &str = "d519e4273f46432028dcc1e5368194b2928c393f3ea5e9bea846df682976440f:ed25519:a6d2455ea3a5771aba9fcb037924114c92f9f325049f6b4269e739d9048bb869";

fn authenticated_v2_rows_fixture() -> (Vec<u8>, String, String) {
    use purrdf_gts::cose::{SigningKeyRef, composite::SigningKey};
    use purrdf_gts::v2::{Line, RdfFold, ReadCapacity, ReadGraph, SegmentWriter, Term};
    use purrdf_hash::hex::Lower;

    let mut fold = RdfFold::default();
    let predicate = fold
        .intern_term(Term::Iri("https://example.org/p".into()))
        .unwrap();
    for suffix in ["one", "two"] {
        let subject = fold
            .intern_term(Term::Iri(format!("https://example.org/{suffix}").into()))
            .unwrap();
        let object = fold
            .intern_term(Term::Iri(format!("https://example.org/o-{suffix}").into()))
            .unwrap();
        fold.add_line(Line::Quad([subject, predicate, object], None))
            .unwrap();
    }

    let signing_key = SigningKey::from_bytes(&[31; 64]).unwrap();
    let mut writer = SegmentWriter::new(Vec::new()).unwrap();
    writer.add_rdf(&fold).unwrap();
    let head = writer
        .add_signed_commit(
            &[SigningKeyRef::Composite(&signing_key)],
            purrdf_gts::v2::CompositeSigning::Deterministic,
        )
        .unwrap();
    let bytes = writer.into_inner();
    let ReadGraph::Second(graph) = purrdf_gts::v2::read(&bytes, ReadCapacity::default()).unwrap()
    else {
        panic!("the fixture uses GTS generation 2");
    };
    let key_id = graph.signatures[0].checks[0].key_id;
    let key = format!(
        "{}:composite:{}",
        Lower(&key_id),
        Lower(&signing_key.verifying_key().to_bytes())
    );
    (bytes, key, Lower(&head).to_string())
}

/// Write raw `bytes` to `dir/name`, returning the path.
fn write_bytes(dir: &Path, name: &str, bytes: &[u8]) -> String {
    let p = path(dir, name);
    std::fs::write(&p, bytes).expect("write fixture bytes");
    p
}

/// The RDFC-1.0 canonical N-Quads document of a source list, produced BY THE BINARY.
/// Byte-equality of two such documents is an isomorphism test.
fn canonical_of(dir: &Path, args: &[&str]) -> Vec<u8> {
    let canonical_receipt_dir = purrdf_testkit::temp_dir!().expect("canonical receipt directory");
    let canonical_receipt_1 = canonical_receipt_dir.path().join("request-1.json");

    let out = path(dir, "canonical.scratch.nq");
    let mut full: Vec<&str> = vec![
        "convert",
        "--canonical",
        "--canonical-search",
        "unlimited",
        "--canonicalization-receipts",
        canonical_receipt_1
            .to_str()
            .expect("UTF-8 canonical receipt path"),
    ];
    full.extend_from_slice(args);
    full.push(&out);
    let o = run(&full);
    assert!(o.status.success(), "canonicalizing failed: {}", stderr(&o));
    std::fs::read(&out).expect("read canonical scratch output")
}

/// gzip-frame `payload`.
fn gzip(payload: &[u8]) -> Vec<u8> {
    purrdf_deflate::gzip::compress(payload, purrdf_deflate::Level::DEFAULT)
}

/// zstd-frame `payload`.
fn zstd(payload: &[u8]) -> Vec<u8> {
    purrdf_zstd::encoding::compress_to_vec(
        payload,
        purrdf_zstd::encoding::CompressionLevel::Fastest,
    )
}

/// Prefix one valid zstd frame with a skippable frame whose payload produces no
/// decoded bytes.
fn zstd_with_skippable(payload: &[u8], skipped: usize) -> Vec<u8> {
    let skipped_len = skipped;
    let skipped = u32::try_from(skipped).expect("fixture skip length fits u32");
    let mut wrapped = 0x184D_2A50_u32.to_le_bytes().to_vec();
    wrapped.extend_from_slice(&skipped.to_le_bytes());
    wrapped.resize(wrapped.len() + skipped_len, 0x5a);
    wrapped.extend_from_slice(&zstd(payload));
    wrapped
}

// --------------------------------------------------------------------------------
// GTS fixtures
// --------------------------------------------------------------------------------

/// One GTS segment carrying `(:s :p object)`, `(_:label :kind object)`, and one inline
/// blob. Both segments of [`two_segment_gts`] use the SAME blank label deliberately.
fn gts_segment(object: &str, blank_label: &str, blob: &[u8]) -> Vec<u8> {
    let mut writer = Writer::new("purrdf.gts");
    writer.add_terms(&[
        Term::iri("http://example.org/s"),
        Term::iri("http://example.org/p"),
        Term::iri(object),
        Term::blank(blank_label),
        Term::iri("http://example.org/kind"),
    ]);
    writer.add_quads(&[(0, 1, 2, None), (3, 4, 2, None)]);
    writer.add_blob(blob, Some("text/plain"), None);
    writer.into_bytes()
}

/// A two-segment GTS file: a CBOR sequence of two independent segments, each with its own
/// blob and each labelling its blank node `_:b`.
fn two_segment_gts() -> Vec<u8> {
    let mut bytes = gts_segment("http://example.org/o1", "b", b"first-payload");
    bytes.extend_from_slice(&gts_segment(
        "http://example.org/o2",
        "b",
        b"second-payload",
    ));
    bytes
}

// --------------------------------------------------------------------------------
// (a) GTS input
// --------------------------------------------------------------------------------

/// A `.gts` source converts through the authoritative importer, with the format inferred
/// from the extension alone.
#[test]
fn gts_input_is_admitted_and_inferred_from_its_extension() {
    let dir = purrdf_testkit::temp_dir!().expect("tempdir");
    let dir = dir.path();
    let bytes = two_segment_gts();
    let gts = write_bytes(dir, "in.gts", &bytes);
    let out = path(dir, "out.nq");
    let input_limit = format!("encoded-input-bytes={}", bytes.len());

    let o = run(&[
        "--gts-safe-read",
        "--gts-read-limit",
        &input_limit,
        "convert",
        &gts,
        &out,
    ]);
    assert!(o.status.success(), "gts convert failed: {}", stderr(&o));

    let text = std::fs::read_to_string(&out).expect("read output");
    assert!(text.contains("<http://example.org/o1>"), "{text}");
    assert!(text.contains("<http://example.org/o2>"), "{text}");
    assert_eq!(
        text.lines().filter(|l| !l.trim().is_empty()).count(),
        4,
        "both segments' quads must survive: {text}"
    );
}

/// The CLI exposes the shared pinned-head law and never creates output after refusal.
#[test]
fn authenticated_gts_flags_publish_matching_evidence_only_after_acceptance() {
    let dir = purrdf_testkit::temp_dir!().expect("tempdir");
    let dir = dir.path();
    let bytes = purrdf_hash::hex::decode_canonical(AUTHENTICATED_GTS_HEX).unwrap();
    let gts = write_bytes(dir, "signed.gts", &bytes);
    let accepted = path(dir, "accepted.nq");
    let loss_ledger = path(dir, "authenticated-losses.json");
    let loss_ledger_flag = format!("--loss-ledger={loss_ledger}");
    let result = run(&[
        "--gts-safe-read",
        "--gts-trusted-key",
        AUTHENTICATED_GTS_KEY,
        "--gts-expected-head",
        AUTHENTICATED_GTS_HEAD,
        "--gts-signature-policy=v1-all-trusted",
        "--gts-authentication-evidence",
        &loss_ledger_flag,
        "convert",
        &gts,
        &accepted,
    ]);
    assert!(result.status.success(), "{}", stderr(&result));
    assert!(Path::new(&accepted).is_file());
    assert!(stderr(&result).contains(AUTHENTICATED_GTS_HEAD));
    assert!(stderr(&result).contains("\"generation\":\"v2\""));
    assert!(stderr(&result).contains("\"contract\":\"authenticated-gts-v1\""));
    assert!(stderr(&result).contains("\"signatures\":1"));
    assert!(stderr(&result).contains("\"trusted_keys_supplied\":1"));
    let losses = std::fs::read_to_string(loss_ledger).expect("read authenticated loss ledger");
    assert!(losses.contains("gts-segment-ledger-dropped"), "{losses}");
    assert!(losses.contains("gts-signature-records-dropped"), "{losses}");

    let refused = path(dir, "refused.nq");
    let result = run(&[
        "--gts-safe-read",
        "--gts-trusted-key",
        AUTHENTICATED_GTS_KEY,
        "--gts-expected-head",
        &"00".repeat(32),
        "--gts-signature-policy=v1-all-trusted",
        "--gts-authentication-evidence",
        "convert",
        &gts,
        &refused,
    ]);
    assert!(!result.status.success());
    assert!(stderr(&result).contains("differs from the caller-pinned head"));
    assert!(!Path::new(&refused).exists());

    let unbounded_output = path(dir, "unbounded.nq");
    let unbounded = format!("work={}", usize::MAX);
    let result = run(&[
        "--gts-safe-read",
        "--gts-read-limit",
        &unbounded,
        "--gts-trusted-key",
        AUTHENTICATED_GTS_KEY,
        "--gts-expected-head",
        AUTHENTICATED_GTS_HEAD,
        "--gts-signature-policy=v1-all-trusted",
        "--gts-authentication-evidence",
        "convert",
        &gts,
        &unbounded_output,
    ]);
    assert!(!result.status.success());
    assert!(stderr(&result).contains("must be finite"));
    assert!(!Path::new(&unbounded_output).exists());

    let encoded_output = path(dir, "encoded-admitted.nq");
    let exact_encoded = format!("encoded-input-bytes={}", bytes.len());
    let result = run(&[
        "--gts-safe-read",
        "--gts-read-limit",
        &exact_encoded,
        "--gts-trusted-key",
        AUTHENTICATED_GTS_KEY,
        "--gts-expected-head",
        AUTHENTICATED_GTS_HEAD,
        "--gts-signature-policy=v1-all-trusted",
        "--gts-authentication-evidence",
        "convert",
        &gts,
        &encoded_output,
    ]);
    assert!(result.status.success(), "{}", stderr(&result));
    assert!(Path::new(&encoded_output).is_file());

    let refused_work_output = path(dir, "work-refused.nq");
    let finite_work = format!("work={}", usize::MAX - 1);
    let result = run(&[
        "--gts-safe-read",
        "--gts-read-limit",
        &finite_work,
        "--gts-trusted-key",
        AUTHENTICATED_GTS_KEY,
        "--gts-expected-head",
        AUTHENTICATED_GTS_HEAD,
        "--gts-signature-policy=v1-all-trusted",
        "--gts-authentication-evidence",
        "convert",
        &gts,
        &refused_work_output,
    ]);
    assert!(!result.status.success());
    assert!(stderr(&result).contains("requires generation 1"));
    assert!(!Path::new(&refused_work_output).exists());
}

/// Authenticated generation 2 imports enforce the CLI's explicit row ceiling before output.
#[test]
fn authenticated_generation_two_rows_override_refuses_and_accepts_its_boundary() {
    let dir = purrdf_testkit::temp_dir!().expect("tempdir");
    let dir = dir.path();
    let (bytes, key, head) = authenticated_v2_rows_fixture();
    let gts = write_bytes(dir, "two-rows.gts", &bytes);

    let refused = path(dir, "rows-refused.nq");
    let result = run(&[
        "--gts-safe-read",
        "--gts-read-limit",
        "rows=1",
        "--gts-trusted-key",
        &key,
        "--gts-expected-head",
        &head,
        "--gts-signature-policy=v1-all-trusted",
        "--gts-authentication-evidence",
        "convert",
        &gts,
        &refused,
    ]);
    assert!(!result.status.success());
    let error = stderr(&result);
    assert!(
        error.contains("GTS read rows requires 2, limit 1"),
        "{error}"
    );
    assert!(!Path::new(&refused).exists());

    let accepted = path(dir, "rows-accepted.nq");
    let result = run(&[
        "--gts-safe-read",
        "--gts-read-limit",
        "rows=2",
        "--gts-trusted-key",
        &key,
        "--gts-expected-head",
        &head,
        "--gts-signature-policy=v1-all-trusted",
        "--gts-authentication-evidence",
        "convert",
        &gts,
        &accepted,
    ]);
    assert!(result.status.success(), "{}", stderr(&result));
    let output = std::fs::read_to_string(accepted).expect("read admitted RDF rows");
    assert_eq!(output.lines().count(), 2, "{output}");
}

/// Authentication controls refuse non-GTS commands before their ordinary output is created.
#[test]
fn authenticated_gts_policy_refuses_word_id_before_output() {
    let dir = purrdf_testkit::temp_dir!().expect("tempdir");
    let dir = dir.path();
    let input = write_file(dir, "digest.hex", &"00".repeat(32));
    let adjacent = path(dir, "ordinary.words");
    let result = run(&[
        "word-id", "encode", "--from", "hex", "--input", &input, "--output", &adjacent,
    ]);
    assert!(result.status.success(), "{}", stderr(&result));
    assert!(Path::new(&adjacent).is_file());

    let refused = path(dir, "authenticated.words");
    let result = run(&[
        "--gts-safe-read",
        "--gts-trusted-key",
        AUTHENTICATED_GTS_KEY,
        "--gts-expected-head",
        AUTHENTICATED_GTS_HEAD,
        "--gts-signature-policy=v1-all-trusted",
        "--gts-authentication-evidence",
        "word-id",
        "encode",
        "--from",
        "hex",
        "--input",
        &input,
        "--output",
        &refused,
    ]);
    assert!(!result.status.success());
    assert!(stderr(&result).contains("requires at least one resolved GTS input"));
    assert!(!Path::new(&refused).exists());
}

/// A resolved GTS premise import satisfies and consumes the selected authentication policy.
#[test]
fn authenticated_gts_policy_applies_to_resolved_premise_imports() {
    let dir = purrdf_testkit::temp_dir!().expect("tempdir");
    let dir = dir.path();
    let premise = write_file(
        dir,
        "premise.ttl",
        concat!(
            "@prefix owl: <http://www.w3.org/2002/07/owl#> .\n",
            "<https://example.org/premise> a owl:Ontology; ",
            "owl:imports <https://example.org/import> .\n",
        ),
    );
    let bytes = purrdf_hash::hex::decode_canonical(AUTHENTICATED_GTS_HEX).unwrap();
    let imported = write_bytes(dir, "import.gts", &bytes);
    let import = format!("https://example.org/import={imported}");
    let output = path(dir, "closed.nq");
    let result = run(&[
        "--gts-safe-read",
        "--gts-trusted-key",
        AUTHENTICATED_GTS_KEY,
        "--gts-expected-head",
        AUTHENTICATED_GTS_HEAD,
        "--gts-signature-policy=v1-all-trusted",
        "--gts-authentication-evidence",
        "convert",
        "--entailment",
        "rdfs",
        "--import",
        &import,
        &premise,
        &output,
    ]);
    assert!(result.status.success(), "{}", stderr(&result));
    assert!(Path::new(&output).is_file());
    assert_eq!(
        stderr(&result)
            .matches("\"contract\":\"authenticated-gts-v1\"")
            .count(),
        1
    );
}

/// An unused authentication policy withholds both the reasoned dataset and its report.
#[test]
fn unused_authenticated_gts_policy_withholds_reasoning_report() {
    let dir = purrdf_testkit::temp_dir!().expect("tempdir");
    let dir = dir.path();
    let input = write_file(
        dir,
        "native.ttl",
        concat!(
            "@prefix ex: <http://example.org/> .\n",
            "@prefix rdfs: <http://www.w3.org/2000/01/rdf-schema#> .\n",
            "ex:Dog rdfs:subClassOf ex:Animal .\n",
            "ex:rex a ex:Dog .\n",
        ),
    );

    let valid_output = path(dir, "ordinary-reason.nq");
    let valid_report = path(dir, "ordinary-reason.report");
    let valid_report_flag = format!("--report={valid_report}");
    let valid = run(&[
        "reason",
        "--regime",
        "rdfs",
        &valid_report_flag,
        &input,
        &valid_output,
    ]);
    assert!(valid.status.success(), "{}", stderr(&valid));
    assert!(Path::new(&valid_output).is_file());
    assert!(Path::new(&valid_report).is_file());

    let refused_output = path(dir, "authenticated-reason.nq");
    let refused_report = path(dir, "authenticated-reason.report");
    let refused_report_flag = format!("--report={refused_report}");
    let refused = run(&[
        "--gts-safe-read",
        "--gts-trusted-key",
        AUTHENTICATED_GTS_KEY,
        "--gts-expected-head",
        AUTHENTICATED_GTS_HEAD,
        "--gts-signature-policy=v1-all-trusted",
        "--gts-authentication-evidence",
        "reason",
        "--regime",
        "rdfs",
        &refused_report_flag,
        &input,
        &refused_output,
    ]);
    assert!(!refused.status.success());
    assert!(stderr(&refused).contains("requires at least one resolved GTS input"));
    assert!(!Path::new(&refused_output).exists());
    assert!(!Path::new(&refused_report).exists());
}

/// An unused authentication policy withholds canonical receipts as well as stdout.
#[test]
fn unused_authenticated_gts_policy_withholds_canonical_receipts() {
    let dir = purrdf_testkit::temp_dir!().expect("tempdir");
    let dir = dir.path();
    let input = write_file(
        dir,
        "consistent.ttl",
        "<http://example.org/s> <http://example.org/p> <http://example.org/o> .\n",
    );

    let valid_receipt = path(dir, "ordinary-receipts.json");
    let valid = run(&[
        "--canonical-search",
        "unlimited",
        "--canonicalization-receipts",
        &valid_receipt,
        "consistency",
        &input,
    ]);
    assert!(valid.status.success(), "{}", stderr(&valid));
    assert!(Path::new(&valid_receipt).is_file());

    let refused_receipt = path(dir, "authenticated-receipts.json");
    let refused = run(&[
        "--gts-safe-read",
        "--gts-trusted-key",
        AUTHENTICATED_GTS_KEY,
        "--gts-expected-head",
        AUTHENTICATED_GTS_HEAD,
        "--gts-signature-policy=v1-all-trusted",
        "--gts-authentication-evidence",
        "--canonical-search",
        "unlimited",
        "--canonicalization-receipts",
        &refused_receipt,
        "consistency",
        &input,
    ]);
    assert!(!refused.status.success());
    assert!(stderr(&refused).contains("requires at least one resolved GTS input"));
    assert_eq!(refused.stdout, Vec::<u8>::new());
    assert!(!Path::new(&refused_receipt).exists());
}

/// Check-only rules refuse unused policies before stdout; evaluated rules consume both.
#[test]
fn rules_check_refuses_policies_before_stdout_and_rules_run_accepts_controls() {
    let dir = purrdf_testkit::temp_dir!().expect("tempdir");
    let dir = dir.path();
    let rules = write_file(
        dir,
        "tag.srl",
        concat!(
            "PREFIX ex: <https://example.org/>\n",
            "RULE { ?x ex:tagged true } WHERE { ?x ex:p ?o }\n",
        ),
    );

    let ordinary = run(&["rules", "--srl", &rules, "--check"]);
    assert!(ordinary.status.success(), "{}", stderr(&ordinary));
    assert_ne!(ordinary.stdout, Vec::<u8>::new());

    let refused = run(&[
        "--gts-safe-read",
        "--gts-trusted-key",
        AUTHENTICATED_GTS_KEY,
        "--gts-expected-head",
        AUTHENTICATED_GTS_HEAD,
        "--gts-signature-policy=v1-all-trusted",
        "--gts-authentication-evidence",
        "rules",
        "--srl",
        &rules,
        "--check",
    ]);
    assert!(!refused.status.success());
    assert!(stderr(&refused).contains("requires at least one resolved GTS input"));
    assert_eq!(refused.stdout, Vec::<u8>::new());

    let unused_receipt = path(dir, "check-receipts.json");
    let refused = run(&[
        "--canonical-search",
        "unlimited",
        "--canonicalization-receipts",
        &unused_receipt,
        "rules",
        "--srl",
        &rules,
        "--check",
    ]);
    assert!(!refused.status.success());
    assert!(stderr(&refused).contains("performs no canonicalization"));
    assert_eq!(refused.stdout, Vec::<u8>::new());
    assert!(!Path::new(&unused_receipt).exists());

    let (bytes, key, head) = authenticated_v2_rows_fixture();
    let gts = write_bytes(dir, "rules.gts", &bytes);
    let output = path(dir, "inferred.pack");
    let receipt = path(dir, "rules-receipts.json");
    let accepted = run(&[
        "--gts-safe-read",
        "--gts-trusted-key",
        &key,
        "--gts-expected-head",
        &head,
        "--gts-signature-policy=v1-all-trusted",
        "--gts-authentication-evidence",
        "--canonical-search",
        "unlimited",
        "--canonicalization-receipts",
        &receipt,
        "rules",
        "--srl",
        &rules,
        "--to",
        "pack",
        &gts,
        &output,
    ]);
    assert!(accepted.status.success(), "{}", stderr(&accepted));
    assert_ne!(
        std::fs::read(output).expect("read inferred pack"),
        Vec::<u8>::new()
    );
    assert!(Path::new(&receipt).is_file());
}

/// A genuine GTS head refusal outranks unrelated undemanded receipt controls.
#[test]
fn gts_head_failure_precedes_undemanded_receipt_validation() {
    let dir = purrdf_testkit::temp_dir!().expect("tempdir");
    let dir = dir.path();
    let bytes = purrdf_hash::hex::decode_canonical(AUTHENTICATED_GTS_HEX).unwrap();
    let gts = write_bytes(dir, "signed.gts", &bytes);

    let refused_receipt = path(dir, "wrong-head-receipts.json");
    let wrong_head = "00".repeat(32);
    let refused = run(&[
        "--gts-safe-read",
        "--gts-trusted-key",
        AUTHENTICATED_GTS_KEY,
        "--gts-expected-head",
        &wrong_head,
        "--gts-signature-policy=v1-all-trusted",
        "--gts-authentication-evidence",
        "--canonical-search",
        "unlimited",
        "--canonicalization-receipts",
        &refused_receipt,
        "consistency",
        &gts,
    ]);
    let diagnostic = stderr(&refused);
    assert!(!refused.status.success());
    assert!(
        diagnostic.contains("differs from the caller-pinned head"),
        "{diagnostic}"
    );
    assert!(
        !diagnostic.contains("performs no canonicalization"),
        "{diagnostic}"
    );
    assert_eq!(refused.stdout, Vec::<u8>::new());
    assert!(!Path::new(&refused_receipt).exists());

    let valid_receipt = path(dir, "accepted-receipts.json");
    let accepted = run(&[
        "--gts-safe-read",
        "--gts-trusted-key",
        AUTHENTICATED_GTS_KEY,
        "--gts-expected-head",
        AUTHENTICATED_GTS_HEAD,
        "--gts-signature-policy=v1-all-trusted",
        "--gts-authentication-evidence",
        "--canonical-search",
        "unlimited",
        "--canonicalization-receipts",
        &valid_receipt,
        "consistency",
        &gts,
    ]);
    assert!(accepted.status.success(), "{}", stderr(&accepted));
    assert_ne!(accepted.stdout, Vec::<u8>::new());
    assert!(Path::new(&valid_receipt).is_file());
}

/// A selected GTS authentication policy must apply to at least one resolved source;
/// native and pack sources remain valid neighbours when an authenticated GTS is present.
#[test]
fn authenticated_gts_policy_refuses_noop_sources_and_accepts_a_mixed_gts_list() {
    let dir = purrdf_testkit::temp_dir!().expect("tempdir");
    let dir = dir.path();
    let native = write_file(
        dir,
        "native.nt",
        "<http://example.org/native> <http://example.org/p> <http://example.org/o> .\n",
    );

    let native_output = path(dir, "native-refused.nq");
    let result = run(&[
        "--gts-safe-read",
        "--gts-trusted-key",
        AUTHENTICATED_GTS_KEY,
        "--gts-expected-head",
        AUTHENTICATED_GTS_HEAD,
        "--gts-signature-policy=v1-all-trusted",
        "--gts-authentication-evidence",
        "convert",
        &native,
        &native_output,
    ]);
    assert!(!result.status.success());
    assert!(stderr(&result).contains("requires at least one resolved GTS input"));
    assert!(!Path::new(&native_output).exists());

    let pack = path(dir, "native.purrpck");
    let pack_receipt = path(dir, "pack-receipt.json");
    let seed = run(&[
        "convert",
        "--to",
        "pack",
        &native,
        &pack,
        "--canonical-search",
        "unlimited",
        "--canonicalization-receipts",
        &pack_receipt,
    ]);
    assert!(seed.status.success(), "pack seed failed: {}", stderr(&seed));
    let pack_output = path(dir, "pack-refused.nq");
    let result = run(&[
        "--gts-safe-read",
        "--gts-trusted-key",
        AUTHENTICATED_GTS_KEY,
        "--gts-expected-head",
        AUTHENTICATED_GTS_HEAD,
        "--gts-signature-policy=v1-all-trusted",
        "--gts-authentication-evidence",
        "convert",
        &pack,
        &pack_output,
    ]);
    assert!(!result.status.success());
    assert!(stderr(&result).contains("requires at least one resolved GTS input"));
    assert!(!Path::new(&pack_output).exists());

    let bytes = purrdf_hash::hex::decode_canonical(AUTHENTICATED_GTS_HEX).unwrap();
    let gts = write_bytes(dir, "signed-mixed.gts", &bytes);
    let mixed_output = path(dir, "mixed.nq");
    let result = run(&[
        "--gts-safe-read",
        "--gts-trusted-key",
        AUTHENTICATED_GTS_KEY,
        "--gts-expected-head",
        AUTHENTICATED_GTS_HEAD,
        "--gts-signature-policy=v1-all-trusted",
        "--gts-authentication-evidence",
        "convert",
        "--input",
        &native,
        &gts,
        &mixed_output,
    ]);
    assert!(
        result.status.success(),
        "mixed input failed: {}",
        stderr(&result)
    );
    assert_eq!(
        stderr(&result)
            .matches("\"contract\":\"authenticated-gts-v1\"")
            .count(),
        1,
        "evidence remains one record for the one authenticated GTS source"
    );
    let mixed = std::fs::read_to_string(&mixed_output).expect("read mixed output");
    assert!(mixed.contains("http://example.org/native"));
}

/// A transport wrapper is bounded while it inflates, before the decoded GTS
/// payload is retained or handed to the container reader.
#[test]
fn gts_safe_read_bounds_transport_expansion() {
    let dir = purrdf_testkit::temp_dir!().expect("tempdir");
    let dir = dir.path();
    let bytes = two_segment_gts();
    let wrapped = write_bytes(dir, "in.gts.gz", &gzip(&bytes));
    let admitted = path(dir, "admitted.nq");
    let exact = format!("encoded-input-bytes={}", bytes.len());
    let result = run(&["--gts-read-limit", &exact, "convert", &wrapped, &admitted]);
    assert!(result.status.success(), "{}", stderr(&result));
    assert!(Path::new(&admitted).is_file());

    let out = path(dir, "refused.nq");
    let input_limit = format!("encoded-input-bytes={}", bytes.len() - 1);

    let result = run(&["--gts-read-limit", &input_limit, "convert", &wrapped, &out]);
    assert!(!result.status.success());
    assert!(
        stderr(&result).contains("decoded GTS input exceeds"),
        "{}",
        stderr(&result)
    );
    assert!(!Path::new(&out).exists());
}

/// Raw compressed bytes are bounded before zstd consumes leading skippable
/// frames, including the exact admitted boundary and its adjacent refusal.
#[test]
fn gts_safe_read_bounds_transport_input_before_decoder_construction() {
    let dir = purrdf_testkit::temp_dir!().expect("tempdir");
    let dir = dir.path();
    let bytes = two_segment_gts();
    let wrapped_bytes = zstd_with_skippable(&bytes, bytes.len());
    let wrapped = write_bytes(dir, "in.gts.zst", &wrapped_bytes);

    let admitted = path(dir, "admitted.nq");
    let exact = format!("encoded-input-bytes={}", wrapped_bytes.len());
    let result = run(&[
        "--gts-safe-read",
        "--gts-read-limit",
        &exact,
        "convert",
        &wrapped,
        &admitted,
    ]);
    assert!(result.status.success(), "{}", stderr(&result));
    assert!(Path::new(&admitted).is_file());

    let refused = path(dir, "refused.nq");
    let adjacent = format!("encoded-input-bytes={}", wrapped_bytes.len() - 1);
    let result = run(&[
        "--gts-safe-read",
        "--gts-read-limit",
        &adjacent,
        "convert",
        &wrapped,
        &refused,
    ]);
    assert!(!result.status.success());
    assert!(
        stderr(&result).contains("encoded GTS transport input requires more"),
        "{}",
        stderr(&result)
    );
    assert!(!Path::new(&refused).exists());
}

/// THE CORRECTNESS PROPERTY OF THE AUTHORITATIVE IMPORTER: the same blank-node label in
/// two different segments names two DIFFERENT nodes, and both survive as distinct labels.
///
/// `import_gts_graph` folds every segment into one term table and would collapse these
/// two into one node; this is the test that says the CLI does not use it.
#[test]
fn gts_per_segment_blank_node_scope_is_preserved() {
    let dir = purrdf_testkit::temp_dir!().expect("tempdir");
    let dir = dir.path();
    let gts = write_bytes(dir, "in.gts", &two_segment_gts());
    let out = path(dir, "out.nq");

    let o = run(&["convert", &gts, &out]);
    assert!(o.status.success(), "gts convert failed: {}", stderr(&o));

    let text = std::fs::read_to_string(&out).expect("read output");
    let mut labels: Vec<&str> = text
        .lines()
        .filter_map(|line| line.strip_prefix("_:"))
        .filter_map(|rest| rest.split_whitespace().next())
        .collect();
    labels.sort_unstable();
    labels.dedup();
    assert_eq!(
        labels.len(),
        2,
        "the same `_:b` in two segments must stay two distinct nodes: {text}"
    );
}

/// The GTS envelope is REPORTED, with counts read off the bundle the importer returned.
///
/// The two segment records and the two blob references are material a GTS file carries
/// beside its hot graph and an RDF dataset has no place for; each is a ledger entry, and
/// the segment entry additionally carries the segment head ids as provenance. The
/// `bnode-scope-flatten` code is NOT among them, because that loss did not occur.
#[test]
fn gts_envelope_is_surfaced_in_the_loss_ledger_with_exact_counts() {
    let dir = purrdf_testkit::temp_dir!().expect("tempdir");
    let dir = dir.path();
    let gts = write_bytes(dir, "in.gts", &two_segment_gts());
    let out = path(dir, "out.nq");
    let ledger_path = path(dir, "ledger.json");
    let ledger_flag = format!("--loss-ledger={ledger_path}");

    let o = run(&["convert", &ledger_flag, &gts, &out]);
    assert!(o.status.success(), "gts convert failed: {}", stderr(&o));

    let ledger = std::fs::read_to_string(&ledger_path).expect("read ledger");
    let parsed = purrdf_lex::json::read(&ledger).expect("ledger JSON");
    // The values of the facts named `name` on the entry whose code is `code`.
    let facts = |code: &str, name: &str| -> Vec<purrdf_lex::json::Value> {
        let entry = parsed["losses"]
            .as_array()
            .expect("loss array")
            .iter()
            .find(|entry| entry["code"].as_str() == Some(code))
            .unwrap_or_else(|| panic!("{code} must be reported: {ledger}"));
        entry["detail"]
            .as_array()
            .expect("detail array")
            .iter()
            .filter(|detail| detail["name"].as_str() == Some(name))
            .map(|detail| detail["value"].clone())
            .collect()
    };
    let count = |code: &str| {
        let counts = facts(code, "count");
        assert_eq!(counts.len(), 1, "{code} carries one count: {ledger}");
        assert_eq!(counts[0]["kind"].as_str(), Some("count"), "{ledger}");
        counts[0]["count"].as_u64().expect("an unsigned count")
    };
    assert_eq!(
        count("gts-segment-ledger-dropped"),
        2,
        "the segment count must be the one the importer produced: {ledger}"
    );
    let heads = facts("gts-segment-ledger-dropped", "segment-head");
    assert_eq!(
        heads.len(),
        2,
        "the segment head ids are the provenance the envelope carried: {ledger}"
    );
    assert!(
        heads
            .iter()
            .all(|head| head["kind"].as_str() == Some("identifier")),
        "{ledger}"
    );
    assert_eq!(
        count("gts-blob-references-dropped"),
        2,
        "both blob references must be reported: {ledger}"
    );
    // Material the file did NOT carry is not claimed.
    for absent in [
        "gts-metadata-dropped",
        "gts-sidecar-resources-dropped",
        "gts-suppressions-dropped",
        "gts-opaque-nodes-dropped",
        "gts-signature-records-dropped",
    ] {
        assert!(
            !ledger.contains(absent),
            "an empty envelope table must not claim a loss (`{absent}`): {ledger}"
        );
    }
    // The scope-flattening loss belongs to the OTHER importer and did not happen here.
    assert!(
        !ledger.contains("bnode-scope-flatten"),
        "the event importer preserves scope; claiming otherwise would be a false loss: {ledger}"
    );
}

/// A GTS file that holds `"x"@EN-us` and `"x"@en-us` is two terms; the dataset holds one,
/// so `convert` reports the fold in the loss ledger, and a file whose tags are already
/// lower case reports none.
#[test]
fn gts_language_tag_case_fold_is_surfaced_in_the_loss_ledger() {
    use purrdf_gts::v2::{Line, RdfFold, Term as V2Term, rdf_segment_bytes};

    let v1_file = |tags: &[&str]| {
        let mut writer = Writer::new("purrdf.gts");
        let mut terms = vec![
            Term::iri("http://example.org/s"),
            Term::iri("http://example.org/p"),
        ];
        terms.extend(tags.iter().map(|tag| Term::lang_literal("x", *tag)));
        writer.add_terms(&terms);
        let quads: Vec<_> = (0..tags.len()).map(|i| (0, 1, 2 + i, None)).collect();
        writer.add_quads(&quads);
        writer.into_bytes()
    };
    let v2_file = |tags: &[&str]| {
        let mut fold = RdfFold::default();
        let s = fold
            .intern_term(V2Term::Iri("http://example.org/s".into()))
            .expect("subject");
        let p = fold
            .intern_term(V2Term::Iri("http://example.org/p".into()))
            .expect("predicate");
        for &tag in tags {
            let o = fold
                .intern_term(V2Term::Language {
                    lexical: "x".into(),
                    language: tag.into(),
                    direction: None,
                })
                .expect("language literal");
            fold.add_line(Line::Quad([s, p, o], None)).expect("quad");
        }
        rdf_segment_bytes(&fold).expect("committed v2 segment")
    };
    let ledger_of = |bytes: &[u8]| {
        let dir = purrdf_testkit::temp_dir!().expect("tempdir");
        let dir = dir.path();
        let gts = write_bytes(dir, "in.gts", bytes);
        let out = path(dir, "out.nq");
        let ledger_path = path(dir, "ledger.json");
        let ledger_flag = format!("--loss-ledger={ledger_path}");
        let o = run(&["convert", &ledger_flag, &gts, &out]);
        assert!(o.status.success(), "gts convert failed: {}", stderr(&o));
        std::fs::read_to_string(&ledger_path).expect("read ledger")
    };
    for write in [v1_file as fn(&[&str]) -> Vec<u8>, v2_file] {
        let variant = ledger_of(&write(&["EN-us", "en-us"]));
        assert!(variant.contains("language-tag-case-folded"), "{variant}");
        assert!(
            variant.contains("EN-us"),
            "the written tag is named: {variant}"
        );
        let lower = ledger_of(&write(&["en-us", "fr"]));
        assert!(!lower.contains("language-tag-case-folded"), "{lower}");
    }
}

/// Both output selectors write a committed v2 segment that the CLI reads back
/// with its RDF 1.2 structure and reported transport loss.
#[test]
fn gts_v2_round_trip_preserves_dataset_and_reports_segment_loss() {
    use purrdf_gts::v2::{FileEnd, ReadCapacity, ReadGraph, read};

    let dir = purrdf_testkit::temp_dir!().expect("tempdir");
    let dir = dir.path();
    let seed = write_file(
        dir,
        "seed.trig",
        "<https://example.org/g> { _:s <https://example.org/p> <<( _:s <https://example.org/p> _:o )>> . }\n\
         <https://example.org/empty> {}\n",
    );
    let inferred = path(dir, "out.gts");
    let explicit = path(dir, "out.bin");
    for args in [
        vec!["convert", &seed, &inferred],
        vec!["convert", "--to", "gts", &seed, &explicit],
    ] {
        let output = run(&args);
        assert!(output.status.success(), "{}", stderr(&output));
    }
    let bytes = std::fs::read(&inferred).expect("read GTS");
    assert_eq!(bytes, std::fs::read(&explicit).expect("read explicit GTS"));
    let ReadGraph::Second(graph) = read(&bytes, ReadCapacity::default()).expect("read v2") else {
        panic!("expected a GTS v2 file");
    };
    assert_eq!(graph.end, FileEnd::AtValidCommit);

    let ledger_path = path(dir, "ledger.json");
    let ledger_flag = format!("--loss-ledger={ledger_path}");
    let restored = path(dir, "restored.trig");
    let output = run(&["convert", &ledger_flag, &inferred, &restored]);
    assert!(output.status.success(), "{}", stderr(&output));
    let text = std::fs::read_to_string(&restored).expect("read restored TriG");
    assert!(text.contains("<https://example.org/empty>"), "{text}");
    assert_eq!(canonical_of(dir, &[&seed]), canonical_of(dir, &[&restored]));
    let ledger = std::fs::read_to_string(ledger_path).expect("read loss ledger");
    let parsed = purrdf_lex::json::read(&ledger).expect("ledger JSON");
    let losses = parsed["losses"].as_array().expect("loss array");
    assert_eq!(losses.len(), 1, "{ledger}");
    assert_eq!(
        losses[0]["code"].as_str(),
        Some("gts-segment-ledger-dropped")
    );
    assert_eq!(losses[0]["detail"][0]["value"]["count"].as_u64(), Some(1));

    let limited = path(dir, "limited.trig");
    let output = run(&["convert", "--gts-safe-read", &inferred, &limited]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(canonical_of(dir, &[&seed]), canonical_of(dir, &[&limited]));

    let exact = format!("encoded-input-bytes={}", bytes.len());
    let admitted = path(dir, "admitted.trig");
    let output = run(&["convert", "--gts-read-limit", &exact, &inferred, &admitted]);
    assert!(output.status.success(), "{}", stderr(&output));

    let short = format!("encoded-input-bytes={}", bytes.len() - 1);
    let refused = path(dir, "refused.trig");
    let output = run(&["convert", "--gts-read-limit", &short, &inferred, &refused]);
    assert!(!output.status.success());
    assert!(stderr(&output).contains("encoded GTS transport input requires more than"));
    assert!(!Path::new(&refused).exists());

    let output = run(&[
        "convert",
        "--gts-read-limit",
        "terms=2000000",
        &inferred,
        &refused,
    ]);
    assert!(!output.status.success());
    assert!(stderr(&output).contains("a GTS read limit override requires generation 1"));
    assert!(!Path::new(&refused).exists());

    let torn = write_bytes(dir, "torn.gts", &bytes[..bytes.len() - 1]);
    let absent = path(dir, "absent.trig");
    let output = run(&["convert", &torn, &absent]);
    assert!(!output.status.success(), "a torn GTS v2 file was admitted");
    assert!(stderr(&output).contains("the file ends inside an item"));
    assert!(!Path::new(&absent).exists());
}

#[test]
fn gts_v2_conversion_applies_suppression_and_reports_the_record_loss() {
    let dir = purrdf_testkit::temp_dir!().expect("tempdir");
    let dir = dir.path();
    let fixture = include_bytes!("../../gts/tests/fixtures/v2/P3/suppress-order-free.after.bin");
    let input = write_bytes(dir, "suppressed.gts", fixture);
    let restored = path(dir, "visible.nt");
    let ledger_path = path(dir, "losses.json");
    let ledger_flag = format!("--loss-ledger={ledger_path}");

    let output = run(&["convert", &ledger_flag, &input, &restored]);
    assert!(output.status.success(), "{}", stderr(&output));
    let text = std::fs::read_to_string(&restored).expect("read visible triples");
    assert_eq!(text.lines().count(), 1, "{text}");
    assert!(!text.contains("<http://e/p>"), "{text}");

    let ledger = std::fs::read_to_string(ledger_path).expect("read loss ledger");
    let parsed = purrdf_lex::json::read(&ledger).expect("ledger JSON");
    let loss = parsed["losses"]
        .as_array()
        .expect("loss array")
        .iter()
        .find(|entry| entry["code"].as_str() == Some("gts-v2-suppression-record-dropped"))
        .expect("suppression record omission");
    assert_eq!(loss["detail"][0]["value"]["count"].as_u64(), Some(1));
}

/// A corrupt GTS source fails closed: the authoritative importer hard-fails on a reader
/// diagnostic, and no partial output is written.
#[test]
fn corrupt_gts_input_fails_closed() {
    let dir = purrdf_testkit::temp_dir!().expect("tempdir");
    let dir = dir.path();
    let mut damaged = two_segment_gts();
    // Corrupt the middle of the first segment's frame chain.
    let midpoint = damaged.len() / 4;
    for byte in &mut damaged[midpoint..midpoint + 16] {
        *byte ^= 0xff;
    }
    let gts = write_bytes(dir, "bad.gts", &damaged);
    let out = path(dir, "out.nq");

    let o = run(&["convert", &gts, &out]);
    assert!(!o.status.success(), "a corrupt GTS file must fail closed");
    assert!(!stderr(&o).is_empty(), "the failure must be diagnosed");
    assert!(
        !Path::new(&out).exists(),
        "a failed read must not leave a partial output file"
    );
}

/// A GTS bundle arrives on STDIN under `--from gts`, and arrives GZIPPED on stdin too:
/// the two admissions compose, with the transport decided by the leading bytes and the
/// container by the explicit `--from` stdin has always required.
#[test]
fn a_gts_bundle_is_admitted_on_stdin_plain_and_compressed() {
    let raw = two_segment_gts();
    for bytes in [raw.clone(), gzip(&raw)] {
        let out = run_with_stdin(
            &["convert", "--from", "gts", "--to", "nquads", "-", "-"],
            &bytes,
        );
        assert!(
            out.status.success(),
            "gts on stdin failed: {}",
            stderr(&out)
        );
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(
            text.contains("<http://example.org/o1>") && text.contains("<http://example.org/o2>"),
            "{text}"
        );
    }
}

/// `--base` against a GTS source is refused by name, exactly as it is for a pack: both
/// containers store fully-resolved terms and have no relative-IRI syntax.
#[test]
fn base_with_a_gts_source_is_refused_by_name() {
    let dir = purrdf_testkit::temp_dir!().expect("tempdir");
    let dir = dir.path();
    let gts = write_bytes(dir, "in.gts", &two_segment_gts());
    let out = path(dir, "out.nq");

    let o = run(&["convert", "--base", "http://example.org/base/", &gts, &out]);
    assert!(!o.status.success(), "--base with a GTS source is refused");
    assert_eq!(o.status.code(), Some(2), "usage errors exit 2");
    assert!(stderr(&o).contains("--base"), "{}", stderr(&o));
    assert!(stderr(&o).contains("gts"), "{}", stderr(&o));
}

// --------------------------------------------------------------------------------
// (b) Multi-source union
// --------------------------------------------------------------------------------

/// Two sources merge, sharing quads deduplicate, and each source's blank nodes stay in
/// its own scope.
#[test]
fn two_sources_merge_with_dedup_and_per_source_blank_scopes() {
    let dir = purrdf_testkit::temp_dir!().expect("tempdir");
    let dir = dir.path();
    let left = write_file(dir, "left.nt", SEED_LEFT);
    let right = write_file(dir, "right.nt", SEED_RIGHT);
    let out = path(dir, "merged.nq");

    let o = run(&["convert", "--input", &right, &left, &out]);
    assert!(o.status.success(), "union convert failed: {}", stderr(&o));

    let text = std::fs::read_to_string(&out).expect("read merged output");
    // 4 + 4 source quads, minus the ONE ground quad both sources assert.
    assert_eq!(
        text.lines().filter(|l| !l.trim().is_empty()).count(),
        7,
        "duplicate ground quads collapse once: {text}"
    );
    assert_eq!(
        text.matches("<http://example.org/shared>").count(),
        1,
        "the shared quad appears exactly once: {text}"
    );
    assert!(text.contains("\"left\""), "{text}");
    assert!(text.contains("\"right\""), "{text}");

    // Both sources labelled their blank node `_:b0`; standardize-apart keeps them apart.
    let mut labels: Vec<&str> = text
        .lines()
        .filter_map(|line| line.strip_prefix("_:"))
        .filter_map(|rest| rest.split_whitespace().next())
        .collect();
    labels.sort_unstable();
    labels.dedup();
    assert_eq!(
        labels.len(),
        2,
        "each source's `_:b0` must stay its own node: {text}"
    );
    assert!(
        text.contains("\"left-node\"") && text.contains("\"right-node\""),
        "{text}"
    );
}

/// The union is DETERMINISTIC and ORDER-INDEPENDENT: the same list run twice is
/// byte-identical, and the two orderings canonicalize to the same document.
#[test]
fn the_union_is_deterministic_and_order_independent() {
    let dir = purrdf_testkit::temp_dir!().expect("tempdir");
    let dir = dir.path();
    let left = write_file(dir, "left.nt", SEED_LEFT);
    let right = write_file(dir, "right.nt", SEED_RIGHT);

    let a = path(dir, "a.nq");
    let b = path(dir, "b.nq");
    for out in [&a, &b] {
        let o = run(&["convert", "--input", &right, &left, out]);
        assert!(o.status.success(), "union failed: {}", stderr(&o));
    }
    assert_eq!(
        std::fs::read(&a).expect("a"),
        std::fs::read(&b).expect("b"),
        "the same merge run twice must be byte-identical"
    );

    assert_eq!(
        canonical_of(dir, &["--input", &right, &left]),
        canonical_of(dir, &["--input", &left, &right]),
        "the merge must canonicalize identically regardless of source order"
    );
}

/// A mixed-format, mixed-container list: Turtle + N-Triples + a pack + a GTS file, all
/// classified from their own extensions, all merged.
#[test]
fn a_mixed_format_source_list_is_admitted() {
    let canonical_receipt_dir = purrdf_testkit::temp_dir!().expect("canonical receipt directory");
    let canonical_receipt_1 = canonical_receipt_dir.path().join("request-1.json");
    let canonical_receipt_2 = canonical_receipt_dir.path().join("request-2.json");

    let dir = purrdf_testkit::temp_dir!().expect("tempdir");
    let dir = dir.path();
    let left = write_file(dir, "left.nt", SEED_LEFT);
    let third = write_file(dir, "third.trig", SEED_THIRD_TRIG);
    let gts = write_bytes(dir, "in.gts", &two_segment_gts());

    // Seed a pack from `left`, then merge a DIFFERENT text source with it.
    let pack = path(dir, "right.purrpck");
    let o = run(&[
        "convert",
        "--from",
        "ntriples",
        "--to",
        "pack",
        &left,
        &pack,
        "--canonical-search",
        "unlimited",
        "--canonicalization-receipts",
        canonical_receipt_1
            .to_str()
            .expect("UTF-8 canonical receipt path"),
    ]);
    assert!(
        o.status.success(),
        "seeding the pack failed: {}",
        stderr(&o)
    );

    let out = path(dir, "merged.nq");
    let o = run(&[
        "convert",
        "--input",
        &pack,
        "--input",
        &gts,
        &third,
        &out,
        "--canonical-search",
        "unlimited",
        "--canonicalization-receipts",
        canonical_receipt_2
            .to_str()
            .expect("UTF-8 canonical receipt path"),
    ]);
    assert!(
        o.status.success(),
        "mixed-format union failed: {}",
        stderr(&o)
    );

    let text = std::fs::read_to_string(&out).expect("read merged output");
    assert!(text.contains("\"third\""), "trig source present: {text}");
    assert!(
        text.contains("<http://example.org/g>"),
        "the named graph survives the merge: {text}"
    );
    assert!(text.contains("\"left\""), "pack source present: {text}");
    assert!(
        text.contains("<http://example.org/o1>") && text.contains("<http://example.org/o2>"),
        "both GTS segments present: {text}"
    );
}

/// A GTS source inside a MULTI-source list still reports its envelope.
#[test]
fn a_gts_source_in_a_list_still_reports_its_envelope() {
    let dir = purrdf_testkit::temp_dir!().expect("tempdir");
    let dir = dir.path();
    let left = write_file(dir, "left.nt", SEED_LEFT);
    let gts = write_bytes(dir, "in.gts", &two_segment_gts());
    let out = path(dir, "merged.nq");
    let ledger_path = path(dir, "ledger.json");
    let ledger_flag = format!("--loss-ledger={ledger_path}");

    let o = run(&["convert", &ledger_flag, "--input", &gts, &left, &out]);
    assert!(o.status.success(), "union failed: {}", stderr(&o));
    let ledger = std::fs::read_to_string(&ledger_path).expect("read ledger");
    assert!(
        ledger.contains("gts-segment-ledger-dropped"),
        "a GTS source in a list reports its envelope too: {ledger}"
    );
}

/// THE SINGLE-SOURCE PATH IS UNTOUCHED. `RdfDataset::union` re-scopes blank nodes even
/// for one input, so a one-source convert must never enter the merge lane: the blank
/// label the source wrote is the blank label the output carries.
#[test]
fn a_single_source_convert_is_not_routed_through_the_union() {
    let dir = purrdf_testkit::temp_dir!().expect("tempdir");
    let dir = dir.path();
    let seed = write_file(dir, "left.nt", SEED_LEFT);
    let out = path(dir, "out.nq");

    let o = run(&[
        "convert", "--from", "ntriples", "--to", "nquads", &seed, &out,
    ]);
    assert!(o.status.success(), "single-source convert: {}", stderr(&o));
    let text = std::fs::read_to_string(&out).expect("read output");
    assert!(
        text.contains("_:b0 "),
        "the source's own blank label survives an ordinary conversion: {text}"
    );
}

/// `--from` applies to EVERY source in the list, not only the first: it is one flag, and
/// a per-source override would need a per-source flag.
#[test]
fn an_explicit_from_applies_to_every_source_in_the_list() {
    let dir = purrdf_testkit::temp_dir!().expect("tempdir");
    let dir = dir.path();
    // Both files hold N-Triples under a misleading extension; `--from` decides both.
    let left = write_file(dir, "left.data", SEED_LEFT);
    let right = write_file(dir, "right.data", SEED_RIGHT);
    let out = path(dir, "merged.nq");

    let o = run(&[
        "convert", "--from", "ntriples", "--to", "nquads", "--input", &right, &left, &out,
    ]);
    assert!(
        o.status.success(),
        "one --from must cover the whole list: {}",
        stderr(&o)
    );
    let text = std::fs::read_to_string(&out).expect("read merged output");
    assert!(
        text.contains("\"left\"") && text.contains("\"right\""),
        "{text}"
    );
}

/// `-` names standard input, which can be consumed once: naming it twice is refused
/// rather than silently reading an empty second source.
#[test]
fn stdin_named_twice_in_a_source_list_is_refused() {
    let o = run(&[
        "convert", "--from", "ntriples", "--to", "nquads", "--input", "-", "-", "-",
    ]);
    assert!(!o.status.success(), "`-` twice must be refused");
    assert_eq!(o.status.code(), Some(2), "usage errors exit 2");
    assert!(
        stderr(&o).contains("exactly once"),
        "the refusal must say why: {}",
        stderr(&o)
    );
}

/// Every source in a list is resolved BEFORE any is read: an unreadable third entry
/// fails the run rather than writing a partial merge of the first two.
#[test]
fn an_unclassifiable_source_in_a_list_fails_before_anything_is_written() {
    let dir = purrdf_testkit::temp_dir!().expect("tempdir");
    let dir = dir.path();
    let left = write_file(dir, "left.nt", SEED_LEFT);
    let mystery = write_file(dir, "mystery.unknown", SEED_RIGHT);
    let out = path(dir, "merged.nq");

    let o = run(&["convert", "--input", &mystery, &left, &out]);
    assert!(!o.status.success(), "an unclassifiable source must fail");
    assert_eq!(o.status.code(), Some(2), "usage errors exit 2");
    assert!(
        !Path::new(&out).exists(),
        "nothing may be written when a later source cannot be classified"
    );
}

// --------------------------------------------------------------------------------
// (d) gzip / zstd transport
// --------------------------------------------------------------------------------

/// A gzip-wrapped file is detected, decoded, and its PAYLOAD extension classified —
/// `left.nt.gz` is N-Triples, not an unknown `gz` format.
#[test]
fn a_gzip_file_is_detected_decoded_and_classified_by_its_payload_extension() {
    let dir = purrdf_testkit::temp_dir!().expect("tempdir");
    let dir = dir.path();
    let gz = write_bytes(dir, "left.nt.gz", &gzip(SEED_LEFT.as_bytes()));
    let out = path(dir, "out.nq");

    let o = run(&["convert", "--to", "nquads", &gz, &out]);
    assert!(o.status.success(), "gzip convert failed: {}", stderr(&o));
    let text = std::fs::read_to_string(&out).expect("read output");
    assert!(text.contains("\"left\""), "{text}");
}

/// The same for zstd.
#[test]
fn a_zstd_file_is_detected_decoded_and_classified_by_its_payload_extension() {
    let dir = purrdf_testkit::temp_dir!().expect("tempdir");
    let dir = dir.path();
    let zst = write_bytes(dir, "left.nt.zst", &zstd(SEED_LEFT.as_bytes()));
    let out = path(dir, "out.nq");

    let o = run(&["convert", "--to", "nquads", &zst, &out]);
    assert!(o.status.success(), "zstd convert failed: {}", stderr(&o));
    let text = std::fs::read_to_string(&out).expect("read output");
    assert!(text.contains("\"left\""), "{text}");
}

/// Compressed STDIN is decoded from its leading bytes alone — stdin has no filename to
/// consult, so the magic-byte sniff is the whole decision.
#[test]
fn compressed_stdin_is_detected_from_its_leading_bytes() {
    for framed in [gzip(SEED_LEFT.as_bytes()), zstd(SEED_LEFT.as_bytes())] {
        let out = run_with_stdin(
            &["convert", "--from", "ntriples", "--to", "nquads", "-", "-"],
            &framed,
        );
        assert!(
            out.status.success(),
            "compressed stdin failed: {}",
            stderr(&out)
        );
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.contains("\"left\""), "{text}");
    }
}

/// A TRUNCATED compressed stream hard-fails with NO partial success: the decoder is
/// drained to completion, so the prefix it managed to inflate never reaches the parser
/// and no output file is written.
#[test]
fn a_truncated_compressed_stream_fails_closed_without_partial_output() {
    let dir = purrdf_testkit::temp_dir!().expect("tempdir");
    let dir = dir.path();

    for (name, framed) in [
        ("left.nt.gz", gzip(SEED_LEFT.as_bytes())),
        ("left.nt.zst", zstd(SEED_LEFT.as_bytes())),
    ] {
        let truncated = &framed[..framed.len() / 2];
        let input = write_bytes(dir, name, truncated);
        let out = path(dir, "out.nq");
        let _ = std::fs::remove_file(&out);

        let o = run(&["convert", "--to", "nquads", &input, &out]);
        assert!(
            !o.status.success(),
            "a truncated {name} must fail: {}",
            stderr(&o)
        );
        assert!(
            !Path::new(&out).exists(),
            "a truncated {name} must leave no partial output"
        );
    }
}

/// A stream whose bytes are garbage inside an intact-looking wrapper also fails closed.
#[test]
fn a_corrupt_compressed_stream_fails_closed() {
    let dir = purrdf_testkit::temp_dir!().expect("tempdir");
    let dir = dir.path();
    let mut framed = gzip(SEED_LEFT.as_bytes());
    let midpoint = framed.len() / 2;
    framed[midpoint] ^= 0xff;
    let input = write_bytes(dir, "left.nt.gz", &framed);
    let out = path(dir, "out.nq");

    let o = run(&["convert", "--to", "nquads", &input, &out]);
    assert!(!o.status.success(), "a corrupt gzip stream must fail");
    assert!(!Path::new(&out).exists(), "no partial output");
}

/// `--transport` explicitly SELECTS the encoding: naming the wrong one hard-fails rather
/// than silently falling back to the sniff, and `none` reads the bytes verbatim.
#[test]
fn transport_is_explicitly_selectable_and_a_mismatch_hard_fails() {
    let dir = purrdf_testkit::temp_dir!().expect("tempdir");
    let dir = dir.path();
    let gz = write_bytes(dir, "left.nt.gz", &gzip(SEED_LEFT.as_bytes()));
    let plain = write_file(dir, "plain.nt", SEED_LEFT);
    let out = path(dir, "out.nq");

    // The right encoding, named explicitly, works.
    let o = run(&[
        "convert",
        "--transport",
        "gzip",
        "--to",
        "nquads",
        &gz,
        &out,
    ]);
    assert!(o.status.success(), "explicit gzip failed: {}", stderr(&o));

    // The wrong encoding, named explicitly, fails rather than sniffing its way out.
    let _ = std::fs::remove_file(&out);
    let o = run(&[
        "convert",
        "--transport",
        "zstd",
        "--to",
        "nquads",
        &gz,
        &out,
    ]);
    assert!(!o.status.success(), "a declared-zstd gzip stream must fail");
    assert!(!Path::new(&out).exists(), "no partial output");

    // An encoding named over a stream that carries none also fails.
    let _ = std::fs::remove_file(&out);
    let o = run(&[
        "convert",
        "--transport",
        "gzip",
        "--from",
        "ntriples",
        "--to",
        "nquads",
        &plain,
        &out,
    ]);
    assert!(
        !o.status.success(),
        "a declared-gzip plain stream must fail"
    );

    // `none` reads the bytes verbatim: the gzip frame is then not valid N-Triples.
    let _ = std::fs::remove_file(&out);
    let o = run(&[
        "convert",
        "--transport",
        "none",
        "--from",
        "ntriples",
        "--to",
        "nquads",
        &gz,
        &out,
    ]);
    assert!(
        !o.status.success(),
        "`--transport none` must not decode a wrapped stream"
    );
}

/// A compressed source inside a MIXED multi-source list is decoded like any other.
#[test]
fn a_compressed_source_in_a_mixed_list_is_decoded() {
    let dir = purrdf_testkit::temp_dir!().expect("tempdir");
    let dir = dir.path();
    let plain = write_file(dir, "left.nt", SEED_LEFT);
    let gz = write_bytes(dir, "right.nt.gz", &gzip(SEED_RIGHT.as_bytes()));
    let out = path(dir, "merged.nq");

    let o = run(&["convert", "--input", &gz, &plain, &out]);
    assert!(o.status.success(), "mixed list failed: {}", stderr(&o));
    let text = std::fs::read_to_string(&out).expect("read output");
    assert!(
        text.contains("\"left\"") && text.contains("\"right\""),
        "{text}"
    );
}

/// A transport-suffixed OUTPUT name is refused BY NAME: this pipeline decodes on input
/// and never compresses on output, so writing plain bytes to `out.nt.gz` would be a file
/// whose name lies about its contents.
#[test]
fn a_transport_suffixed_output_is_refused_by_name() {
    let dir = purrdf_testkit::temp_dir!().expect("tempdir");
    let dir = dir.path();
    let seed = write_file(dir, "left.nt", SEED_LEFT);

    for name in ["out.nq.gz", "out.nq.zst"] {
        let out = path(dir, name);
        let o = run(&[
            "convert", "--from", "ntriples", "--to", "nquads", &seed, &out,
        ]);
        assert!(!o.status.success(), "`{name}` must be refused");
        assert_eq!(o.status.code(), Some(2), "usage errors exit 2");
        assert!(
            !Path::new(&out).exists(),
            "a refused target must leave no file behind"
        );
    }
}

/// A transport-wrapped PACK is refused by name rather than handed to the integrity
/// verifier as garbage: a pack is acquired immutably and verified in place, and decoding
/// it into a fresh buffer would discard exactly that guarantee.
#[test]
fn a_compressed_pack_source_is_refused_by_name() {
    let canonical_receipt_dir = purrdf_testkit::temp_dir!().expect("canonical receipt directory");
    let canonical_receipt_1 = canonical_receipt_dir.path().join("request-1.json");
    let canonical_receipt_2 = canonical_receipt_dir.path().join("request-2.json");

    let dir = purrdf_testkit::temp_dir!().expect("tempdir");
    let dir = dir.path();
    let seed = write_file(dir, "left.nt", SEED_LEFT);
    let pack = path(dir, "in.purrpck");
    let o = run(&[
        "convert",
        "--from",
        "ntriples",
        "--to",
        "pack",
        &seed,
        &pack,
        "--canonical-search",
        "unlimited",
        "--canonicalization-receipts",
        canonical_receipt_1
            .to_str()
            .expect("UTF-8 canonical receipt path"),
    ]);
    assert!(
        o.status.success(),
        "seeding the pack failed: {}",
        stderr(&o)
    );

    let packed = std::fs::read(&pack).expect("read pack");
    let wrapped = write_bytes(dir, "in.purrpck.gz", &gzip(&packed));
    let out = path(dir, "out.nq");

    let o = run(&[
        "convert",
        "--to",
        "nquads",
        &wrapped,
        &out,
        "--canonical-search",
        "unlimited",
        "--canonicalization-receipts",
        canonical_receipt_2
            .to_str()
            .expect("UTF-8 canonical receipt path"),
    ]);
    assert!(!o.status.success(), "a gzip-wrapped pack must be refused");
    assert!(
        stderr(&o).contains("gzip"),
        "the refusal must name the encoding: {}",
        stderr(&o)
    );
    assert!(!Path::new(&out).exists(), "no partial output");
}

/// An explicit `--transport` against a PACK source is refused by name: a pack never
/// reaches the transport decoder, so the flag would be accepted and never read.
#[test]
fn transport_against_a_pack_source_is_refused_by_name() {
    let canonical_receipt_dir = purrdf_testkit::temp_dir!().expect("canonical receipt directory");
    let canonical_receipt_1 = canonical_receipt_dir.path().join("request-1.json");
    let canonical_receipt_2 = canonical_receipt_dir.path().join("request-2.json");
    let canonical_receipt_3 = canonical_receipt_dir.path().join("request-3.json");

    let dir = purrdf_testkit::temp_dir!().expect("tempdir");
    let dir = dir.path();
    let seed = write_file(dir, "left.nt", SEED_LEFT);
    let pack = path(dir, "in.purrpck");
    let o = run(&[
        "convert",
        "--from",
        "ntriples",
        "--to",
        "pack",
        &seed,
        &pack,
        "--canonical-search",
        "unlimited",
        "--canonicalization-receipts",
        canonical_receipt_1
            .to_str()
            .expect("UTF-8 canonical receipt path"),
    ]);
    assert!(
        o.status.success(),
        "seeding the pack failed: {}",
        stderr(&o)
    );

    let out = path(dir, "out.nq");
    let o = run(&[
        "convert",
        "--transport",
        "gzip",
        "--to",
        "nquads",
        &pack,
        &out,
        "--canonical-search",
        "unlimited",
        "--canonicalization-receipts",
        canonical_receipt_2
            .to_str()
            .expect("UTF-8 canonical receipt path"),
    ]);
    assert!(!o.status.success(), "--transport on a pack must be refused");
    assert_eq!(o.status.code(), Some(2), "usage errors exit 2");
    assert!(stderr(&o).contains("--transport"), "{}", stderr(&o));

    // `auto` (the default) is still fine: it decodes nothing and refuses nothing.
    let o = run(&[
        "convert",
        "--to",
        "nquads",
        &pack,
        &out,
        "--canonical-search",
        "unlimited",
        "--canonicalization-receipts",
        canonical_receipt_3
            .to_str()
            .expect("UTF-8 canonical receipt path"),
    ]);
    assert!(
        o.status.success(),
        "the default must still work: {}",
        stderr(&o)
    );
}

// --------------------------------------------------------------------------------
// Threading: base, transforms and ledgers over every admission
// --------------------------------------------------------------------------------

/// `--base` is threaded into EVERY source of a list, not just the first.
#[test]
fn the_base_iri_is_threaded_into_every_source() {
    let dir = purrdf_testkit::temp_dir!().expect("tempdir");
    let dir = dir.path();
    let one = write_file(dir, "one.ttl", "<a> <http://example.org/p> \"one\" .\n");
    let two = write_file(dir, "two.ttl", "<b> <http://example.org/p> \"two\" .\n");
    let out = path(dir, "merged.nq");

    let o = run(&[
        "convert",
        "--base",
        "http://example.org/base/",
        "--input",
        &two,
        &one,
        &out,
    ]);
    assert!(o.status.success(), "based union failed: {}", stderr(&o));
    let text = std::fs::read_to_string(&out).expect("read output");
    assert!(text.contains("<http://example.org/base/a>"), "{text}");
    assert!(text.contains("<http://example.org/base/b>"), "{text}");
}

/// `--canonical` and `--entailment` run over the MERGED dataset, not only the first
/// source, and the merged canonical form is stable.
#[test]
fn the_transform_lane_runs_over_the_whole_source_list() {
    let dir = purrdf_testkit::temp_dir!().expect("tempdir");
    let dir = dir.path();
    let schema = write_file(
        dir,
        "schema.nt",
        "<http://example.org/Cat> \
         <http://www.w3.org/2000/01/rdf-schema#subClassOf> \
         <http://example.org/Animal> .\n",
    );
    let data = write_file(
        dir,
        "data.nt",
        "<http://example.org/tom> \
         <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> \
         <http://example.org/Cat> .\n",
    );
    let out = path(dir, "closure.nq");

    let o = run(&[
        "convert",
        "--entailment",
        "rdfs",
        "--to",
        "nquads",
        "--input",
        &data,
        &schema,
        &out,
    ]);
    assert!(o.status.success(), "entailed union failed: {}", stderr(&o));
    let text = std::fs::read_to_string(&out).expect("read output");
    assert!(
        text.contains(
            "<http://example.org/tom> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> \
                       <http://example.org/Animal>"
        ),
        "the closure must be over BOTH sources: {text}"
    );

    // `--canonical` over the merged list is stable across runs.
    assert_eq!(
        canonical_of(dir, &["--input", &data, &schema]),
        canonical_of(dir, &["--input", &data, &schema]),
        "canonical output over a merged list must be byte-stable"
    );
}

// --------------------------------------------------------------------------------
// Streaming the line-oriented codecs
// --------------------------------------------------------------------------------

/// A line-oriented document large enough that the source buffer the streaming lane
/// removes is a real quantity rather than a rounding error, and shaped so that the
/// statement layer's forward references cross every plausible read-buffer boundary:
/// reifiers are declared in one place and annotated far away.
fn streamable_nquads(rows: usize) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(rows * 160);
    out.push_str("# streaming fixture\n\n");
    for i in 0..rows {
        match i % 4 {
            0 => writeln!(
                out,
                "<http://example.org/s{}> <http://example.org/p{}> \
                 <http://example.org/o{}> <http://example.org/g{}> .",
                i % 313,
                i % 11,
                i % 307,
                i % 5
            ),
            // Multi-byte UTF-8, so a sequence straddles the 64 KiB read window.
            1 => writeln!(
                out,
                "<http://example.org/s{}> <http://example.org/label> \
                 \"\u{6f22}\u{5b57} \u{1f408} {i}\"@ja .",
                i % 313
            ),
            2 => writeln!(
                out,
                "_:r{} <http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies> \
                 <<( <http://example.org/a{}> <http://example.org/p{}> \
                 <http://example.org/c{}> )>> .",
                i % 97,
                i % 97,
                (i % 97) % 11,
                i % 97
            ),
            _ => writeln!(
                out,
                "_:r{} <http://example.org/confidence> \"0.{}\" .",
                (i + 50) % 97,
                i % 100
            ),
        }
        .expect("write row");
    }
    out
}

/// The streamed lane and the buffered lane must produce the SAME document.
///
/// The comparison is made across a syntax boundary the CLI itself draws: the same
/// content is offered as N-Quads (line-oriented → streamed) and as TriG (not
/// line-oriented → read whole), and both are canonicalized by the binary. Byte-equal
/// canonical output is an isomorphism proof that streaming changed nothing.
#[test]
fn a_streamed_line_source_and_a_buffered_source_agree() {
    let dir = purrdf_testkit::temp_dir!().expect("tempdir");
    let dir = dir.path();

    // TriG is a superset of N-Quads' default-graph statements for this fixture's
    // default-graph rows, so the same text is legal in both — but only the N-Quads
    // reading is streamed.
    let body = concat!(
        "<http://example.org/s> <http://example.org/p> \"o\" .\n",
        "<http://example.org/s> <http://example.org/q> \"\u{6f22}\u{5b57}\"@ja .\n",
        "_:r <http://www.w3.org/1999/02/22-rdf-syntax-ns#reifies> ",
        "<<( <http://example.org/a> <http://example.org/b> <http://example.org/c> )>> .\n",
        "_:r <http://example.org/confidence> \"0.9\" .\n",
    );
    let streamed = write_file(dir, "seed.nq", body);
    let buffered = write_file(dir, "seed.trig", body);

    assert_eq!(
        canonical_of(dir, &[&streamed]),
        canonical_of(dir, &[&buffered]),
        "the streamed line-oriented reading must equal the buffered reading"
    );
}

/// A large line-oriented source converts identically whether it arrives as a FILE or on
/// STDIN — the two open different streams and neither buffers the document.
#[test]
fn a_large_line_source_streams_identically_from_a_file_and_from_stdin() {
    let dir = purrdf_testkit::temp_dir!().expect("tempdir");
    let dir = dir.path();
    let body = streamable_nquads(12_000);
    assert!(
        body.len() > (1 << 20),
        "fixture must be larger than one read buffer's worth many times over, got {}",
        body.len()
    );
    let input = write_file(dir, "big.nq", &body);
    let from_file = path(dir, "from-file.nq");
    let from_stdin = path(dir, "from-stdin.nq");

    let o = run(&["convert", "--to", "nquads", &input, &from_file]);
    assert!(o.status.success(), "file convert failed: {}", stderr(&o));

    let o = run_with_stdin(
        &[
            "convert",
            "--from",
            "nquads",
            "--to",
            "nquads",
            "-",
            &from_stdin,
        ],
        body.as_bytes(),
    );
    assert!(o.status.success(), "stdin convert failed: {}", stderr(&o));

    assert_eq!(
        std::fs::read(&from_file).expect("read file output"),
        std::fs::read(&from_stdin).expect("read stdin output"),
        "a file source and a stdin source must stream to the same document"
    );
}

/// The streaming lane pulls THROUGH the transport decoder rather than after it: a
/// gzip/zstd line-oriented source on STDIN — where there is no filename to consult and
/// no seeking back — is sniffed from its leading bytes and decoded incrementally.
#[test]
fn a_compressed_line_source_streams_through_the_decoder_on_stdin() {
    let dir = purrdf_testkit::temp_dir!().expect("tempdir");
    let dir = dir.path();
    let body = streamable_nquads(4_000);
    let plain_out = path(dir, "plain.nq");

    let o = run_with_stdin(
        &[
            "convert", "--from", "nquads", "--to", "nquads", "-", &plain_out,
        ],
        body.as_bytes(),
    );
    assert!(o.status.success(), "plain stdin failed: {}", stderr(&o));
    let expected = std::fs::read(&plain_out).expect("read plain output");

    for (label, framed) in [
        ("gzip", gzip(body.as_bytes())),
        ("zstd", zstd(body.as_bytes())),
    ] {
        let out = path(dir, "framed.nq");
        let _ = std::fs::remove_file(&out);
        let o = run_with_stdin(
            &["convert", "--from", "nquads", "--to", "nquads", "-", &out],
            &framed,
        );
        assert!(o.status.success(), "{label} stdin failed: {}", stderr(&o));
        assert_eq!(
            std::fs::read(&out).expect("read framed output"),
            expected,
            "{label}-wrapped stdin must decode to the same document as the plain stream"
        );
    }
}

/// CRLF line endings and a final line with NO trailing newline survive the streamed
/// read, because the line reader reproduces `str::lines` exactly rather than
/// approximating it.
#[test]
fn crlf_and_a_missing_final_newline_survive_streaming() {
    let dir = purrdf_testkit::temp_dir!().expect("tempdir");
    let dir = dir.path();
    let lf = concat!(
        "# comment\n",
        "\n",
        "<http://example.org/s> <http://example.org/p> \"a\" .\n",
        "<http://example.org/s> <http://example.org/q> \"b\" .",
    );
    let crlf = lf.replace('\n', "\r\n");
    assert!(!lf.ends_with('\n') && !crlf.ends_with('\n'));

    let lf_path = write_file(dir, "lf.nt", lf);
    let crlf_path = write_file(dir, "crlf.nt", &crlf);
    assert_eq!(
        canonical_of(dir, &[&lf_path]),
        canonical_of(dir, &[&crlf_path]),
        "CRLF and LF documents must stream to the same dataset"
    );

    // And the same content on stdin, where the read boundaries fall differently.
    let out = path(dir, "stdin.nq");
    let o = run_with_stdin(
        &["convert", "--from", "nt", "--to", "nquads", "-", &out],
        crlf.as_bytes(),
    );
    assert!(o.status.success(), "crlf stdin failed: {}", stderr(&o));
    let text = std::fs::read_to_string(&out).expect("read output");
    assert!(text.contains("\"a\""), "first statement survived: {text}");
    assert!(
        text.contains("\"b\""),
        "the unterminated final statement survived: {text}"
    );
}

/// Invalid UTF-8 part-way through a streamed source fails the whole conversion and
/// leaves no partial output: streaming does not turn a hard failure into a short read.
#[test]
fn invalid_utf8_in_a_streamed_source_fails_closed() {
    let dir = purrdf_testkit::temp_dir!().expect("tempdir");
    let dir = dir.path();
    let mut bytes = b"<http://example.org/s> <http://example.org/p> \"a\" .\n".to_vec();
    bytes.extend_from_slice(b"<http://example.org/s> <http://example.org/q> \"");
    bytes.extend_from_slice(&[0xff, 0xfe]);
    bytes.extend_from_slice(b"\" .\n");
    let input = write_bytes(dir, "bad.nt", &bytes);
    let out = path(dir, "out.nq");

    let o = run(&["convert", "--to", "nquads", &input, &out]);
    assert!(
        !o.status.success(),
        "invalid utf-8 must fail the conversion"
    );
    assert!(
        !Path::new(&out).exists(),
        "invalid utf-8 must leave no partial output"
    );
}

/// Every verb that reads an RDF source — not just `convert` — reaches the streaming
/// lane, because they all share one source seam.
#[test]
fn the_streaming_lane_is_shared_by_every_reading_verb() {
    let dir = purrdf_testkit::temp_dir!().expect("tempdir");
    let dir = dir.path();
    let input = write_file(dir, "seed.nq", &streamable_nquads(2_000));

    let o = run(&[
        "query",
        "--data",
        &input,
        "SELECT (COUNT(*) AS ?n) WHERE { GRAPH ?g { ?s ?p ?o } }",
    ]);
    assert!(
        o.status.success(),
        "query over a streamed source: {}",
        stderr(&o)
    );

    let described = path(dir, "described.nq");
    let o = run(&[
        "describe",
        "--iri",
        "http://example.org/s0",
        &input,
        &described,
    ]);
    assert!(
        o.status.success(),
        "describe over a streamed source: {}",
        stderr(&o)
    );
}
