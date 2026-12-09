// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! End-to-end `project`/`lift` carrier coverage over the built CLI.

use std::path::Path;

mod support;
use support::{run, run_with_input as run_with_stdin};

use purrdf_hash::sha2::Sha256;
use purrdf_lex::json;
use purrdf_rdf::{ProjectionConfig, ProjectionPackage};

const ATTACHED_ARCHIVE_SHA256: &str =
    "d714b63370b0026a28281f605794520fd4d1bc388ae8e5fdd367c5152cb95f6b";

fn write(path: &Path, bytes: &[u8]) -> String {
    std::fs::write(path, bytes).expect("write fixture");
    path.to_str().expect("UTF-8 path").to_owned()
}

fn lpg_config() -> &'static [u8] {
    br#"{
  "profile": "lpg-csv",
  "config": {
    "rdf_type": "https://example.org/type",
    "scope": {"mode": "all"},
    "limits": {
      "max_artifacts": 16,
      "max_artifact_bytes": 1000000,
      "max_total_bytes": 4000000,
      "max_archive_bytes": 5000000,
      "max_term_depth": 16
    },
    "execution_limits": {
      "max_input_records": 1000,
      "max_model_records": 1000,
      "max_nodes": 1000,
      "max_edges": 1000
    }
  }
}"#
}

/// The archive receives the selected documents; input preflight precedes auxiliaries.
#[test]
fn configured_yamlld_input_reaches_project_archive() {
    use support::{code, stderr, stdout};
    let dir = purrdf_testkit::temp_dir!().expect("temporary inputs");
    let input = write(
        &dir.path().join("input.yamlld"),
        b"'@id': https://example.org/first\nhttps://example.org/p:\n  '@id': https://example.org/o\n---\n'@id': https://example.org/second\nhttps://example.org/p:\n  '@id': https://example.org/o\n",
    );
    let config = write(&dir.path().join("projection.json"), lpg_config());
    let options = write(
        &dir.path().join("all.json"),
        br#"{"version":1,"yaml_ld":{"extract_all_scripts":true}}"#,
    );
    for (controls, second) in [(None, false), (Some(options.as_str()), true)] {
        let archive = dir
            .path()
            .join(if second { "all.tar" } else { "first.tar" });
        let archive = archive.to_str().expect("UTF-8 archive path");
        let mut args = vec!["project", "--profile", "lpg-csv", "--config", &config];
        if let Some(controls) = controls {
            args.extend(["--yamlld-input-options", controls]);
        }
        args.extend([input.as_str(), archive]);
        let projected = run(&args);
        assert_eq!(code(&projected), 0, "{}", stderr(&projected));
        let lifted = run(&[
            "lift",
            "--profile",
            "lpg-csv",
            "--config",
            &config,
            "--to",
            "nquads",
            archive,
            "-",
        ]);
        assert_eq!(code(&lifted), 0, "{}", stderr(&lifted));
        assert!(stdout(&lifted).contains("<https://example.org/first>"));
        assert_eq!(
            stdout(&lifted).contains("<https://example.org/second>"),
            second
        );
    }

    let malformed = write(&dir.path().join("malformed.json"), b"{");
    let missing_config = dir.path().join("missing-projection.json");
    let missing_assets = dir.path().join("missing-assets.tar");
    let yaml = dir.path().join("missing.yamlld");
    let turtle = dir.path().join("missing.ttl");
    let output = write(&dir.path().join("output.tar"), b"unchanged destination");
    for (input, controls, status, diagnostic) in [
        (&yaml, malformed.as_str(), 1, "rdf-input-options"),
        (
            &turtle,
            options.as_str(),
            2,
            "requires every input to be YAML-LD",
        ),
    ] {
        let refused = run(&[
            "project",
            "--profile",
            "lpg-csv",
            "--config",
            missing_config.to_str().expect("UTF-8 config path"),
            "--assets",
            missing_assets.to_str().expect("UTF-8 assets path"),
            "--yamlld-input-options",
            controls,
            input.to_str().expect("UTF-8 input path"),
            &output,
        ]);
        assert_eq!(code(&refused), status, "{}", stderr(&refused));
        assert!(stderr(&refused).contains(diagnostic));
        assert_eq!(stdout(&refused), "");
        assert_eq!(std::fs::read(&output).unwrap(), b"unchanged destination");
    }
}

const TURTLE: &[u8] = b"@prefix ex: <https://example.org/> .\nex:s ex:p ex:o .\n";
const RESEARCH_SOURCE: &[u8] =
    include_bytes!("../../rdf/tests/fixtures/research-objects/carrier/shared.ttl");
const CSVW_TERMS_CONFIG: &[u8] = include_bytes!("../../rdf/tests/fixtures/csvw-terms.json");
const OKF_TERMS_CONFIG: &[u8] = include_bytes!("../../rdf/tests/fixtures/okf-terms.json");
const OKF_TERMS_SOURCE: &[u8] = include_bytes!("../../rdf/tests/fixtures/okf-terms.trig");
const DCAT_RDF_CONFIG: &[u8] =
    include_bytes!("../../rdf/tests/fixtures/dataset-description/dcat-rdf.json");
const VOID_CONFIG: &[u8] = include_bytes!("../../rdf/tests/fixtures/dataset-description/void.json");
const VOID_SOURCE: &[u8] =
    include_bytes!("../../rdf/tests/fixtures/dataset-description/void-source.trig");
const RESEARCH_CONFIGS: &[(&str, &[u8])] = &[
    (
        "croissant-1.1",
        include_bytes!("../../rdf/tests/fixtures/research-objects/carrier/croissant-1.1.json"),
    ),
    (
        "ro-crate-1.3",
        include_bytes!("../../rdf/tests/fixtures/research-objects/carrier/ro-crate-1.3.json"),
    ),
    (
        "datacite-4.6",
        include_bytes!("../../rdf/tests/fixtures/research-objects/carrier/datacite-4.6.json"),
    ),
    (
        "dcat-3",
        include_bytes!("../../rdf/tests/fixtures/research-objects/carrier/dcat-3.json"),
    ),
    (
        "frictionless-data-package-1",
        include_bytes!(
            "../../rdf/tests/fixtures/research-objects/carrier/frictionless-data-package-1.json"
        ),
    ),
];

fn attached_ro_crate_config() -> Vec<u8> {
    let mut config = json::read_slice(RESEARCH_CONFIGS[1].1, json::Limits::DEFAULT)
        .expect("RO-Crate configuration JSON");
    config["config"]["packaging"] = json::Value::from("attached");
    config.sort_keys();
    json::write_compact(&config).into_bytes()
}

fn attached_research_source() -> Vec<u8> {
    String::from_utf8(RESEARCH_SOURCE.to_vec())
        .expect("research fixture UTF-8")
        .replace("files/train.csv", "data/train.csv")
        .replace(
            "\"42\"^^<https://example.org/rdf/role-50>",
            "\"3\"^^<https://example.org/rdf/role-50>",
        )
        .into_bytes()
}

#[test]
fn project_is_byte_deterministic_and_lift_round_trips_with_ledgers() {
    let dir = purrdf_testkit::temp_dir!().expect("tempdir");
    let input = write(&dir.path().join("input.ttl"), TURTLE);
    let config = write(&dir.path().join("config.json"), lpg_config());
    let first = dir.path().join("first.tar");
    let second = dir.path().join("second.tar");
    let first_path = first.to_str().expect("first path");
    let second_path = second.to_str().expect("second path");

    let projected = run(&[
        "project",
        "--profile",
        "lpg-csv",
        "--config",
        &config,
        "--loss-ledger",
        &input,
        first_path,
    ]);
    assert!(
        projected.status.success(),
        "project failed: {}",
        String::from_utf8_lossy(&projected.stderr)
    );
    assert_eq!(projected.stdout, [] as [u8; 0]);
    let ledger: json::Value =
        json::read_slice(&projected.stderr, json::Limits::DEFAULT).expect("project ledger JSON");
    assert_eq!(ledger["schema_version"], 2);
    assert!(
        ledger["losses"]
            .as_array()
            .expect("loss array")
            .iter()
            .any(|entry| entry["code"] == "lpg-edge-semantics-lowered")
    );

    let repeated = run(&[
        "project",
        "--profile",
        "lpg-csv",
        "--config",
        &config,
        &input,
        second_path,
    ]);
    assert!(repeated.status.success());
    assert_eq!(
        std::fs::read(&first).expect("first archive"),
        std::fs::read(&second).expect("second archive")
    );

    let lifted = run(&[
        "lift",
        "--profile",
        "lpg-csv",
        "--config",
        &config,
        "--to",
        "nquads",
        "--loss-ledger",
        first_path,
        "-",
    ]);
    assert!(
        lifted.status.success(),
        "lift failed: {}",
        String::from_utf8_lossy(&lifted.stderr)
    );
    assert_eq!(
        String::from_utf8(lifted.stdout).expect("N-Quads"),
        "<https://example.org/s> <https://example.org/p> <https://example.org/o> .\n"
    );
    let ledger: json::Value =
        json::read_slice(&lifted.stderr, json::Limits::DEFAULT).expect("lift ledger JSON");
    assert_eq!(ledger["schema_version"], 2);
    assert_ne!(
        ledger["losses"].as_array().expect("loss array").as_slice(),
        [] as [json::Value; 0]
    );
}

/// `--base` resolves relative IRIs on parse; the native pack container stores
/// fully-resolved terms and has no relative-IRI syntax, so `--base` combined with
/// `--from pack` would otherwise be accepted by the argument parser and silently do nothing
/// (`source::run_over_input`'s pack arm never reads the base it is handed) — refused
/// by name instead.
#[test]
fn base_with_pack_from_is_refused_by_name() {
    let canonical_receipt_dir = purrdf_testkit::temp_dir!().expect("canonical receipt directory");
    let canonical_receipt_1 = canonical_receipt_dir.path().join("request-1.json");
    let canonical_receipt_2 = canonical_receipt_dir.path().join("request-2.json");

    let dir = purrdf_testkit::temp_dir!().expect("tempdir");
    let input = write(&dir.path().join("input.ttl"), TURTLE);
    let config = write(&dir.path().join("config.json"), lpg_config());
    let pack = dir.path().join("input.purrpck");
    let pack_path = pack.to_str().expect("pack path");

    let packed = run(&[
        "convert",
        "--from",
        "turtle",
        "--to",
        "pack",
        &input,
        pack_path,
        "--canonical-search",
        "unlimited",
        "--canonicalization-receipts",
        canonical_receipt_1
            .to_str()
            .expect("UTF-8 canonical receipt path"),
    ]);
    assert!(
        packed.status.success(),
        "seeding the source pack must succeed: {}",
        String::from_utf8_lossy(&packed.stderr)
    );

    let out = dir.path().join("out.tar");
    let projected = run(&[
        "project",
        "--profile",
        "lpg-csv",
        "--config",
        &config,
        "--from",
        "pack",
        "--base",
        "https://example.org/base/",
        pack_path,
        out.to_str().expect("out path"),
        "--canonical-search",
        "unlimited",
        "--canonicalization-receipts",
        canonical_receipt_2
            .to_str()
            .expect("UTF-8 canonical receipt path"),
    ]);
    assert!(
        !projected.status.success(),
        "--base with a pack --from source must be refused"
    );
    assert_eq!(projected.status.code(), Some(2), "usage errors exit 2");
    let stderr = String::from_utf8_lossy(&projected.stderr);
    assert!(
        stderr.contains("--base"),
        "the refusal must name --base: {stderr}"
    );
}

#[test]
fn stdin_stdout_paths_keep_binary_and_rdf_streams_clean() {
    let dir = purrdf_testkit::temp_dir!().expect("tempdir");
    let config = write(&dir.path().join("config.json"), lpg_config());
    let projected = run_with_stdin(
        &[
            "project",
            "--profile",
            "lpg-csv",
            "--config",
            &config,
            "--from",
            "turtle",
            "-",
            "-",
        ],
        TURTLE,
    );
    assert!(
        projected.status.success(),
        "project stdin failed: {}",
        String::from_utf8_lossy(&projected.stderr)
    );
    assert_eq!(projected.stderr, [] as [u8; 0]);
    assert!(projected.stdout.len() >= 1_536);

    let lifted = run_with_stdin(
        &[
            "lift",
            "--profile",
            "lpg-csv",
            "--config",
            &config,
            "--to",
            "turtle",
            "-",
            "-",
        ],
        &projected.stdout,
    );
    assert!(
        lifted.status.success(),
        "lift stdin failed: {}",
        String::from_utf8_lossy(&lifted.stderr)
    );
    assert_eq!(lifted.stderr, [] as [u8; 0]);
    let turtle = String::from_utf8(lifted.stdout).expect("Turtle");
    assert!(turtle.contains("https://example.org/s"));
}

/// `lift --base` is refused by name on a `--to` that can express no base directive, and
/// `project --base` on a `--from` whose grammar admits no relative IRI.
///
/// Each has exactly ONE leg — `lift` serializes and never parses RDF, `project` parses and
/// writes a carrier archive — so when that leg cannot take the base there is nowhere else
/// for it to go, and accepting it would be a flag read by nothing.
#[test]
fn a_base_neither_leg_can_spend_is_refused_by_name() {
    let dir = purrdf_testkit::temp_dir!().expect("tempdir");
    let input = write(&dir.path().join("input.ttl"), TURTLE);
    let config = write(&dir.path().join("config.json"), lpg_config());
    let archive = dir.path().join("carrier.tar");
    let archive_path = archive.to_str().expect("archive path");

    let projected = run(&[
        "project",
        "--profile",
        "lpg-csv",
        "--config",
        &config,
        &input,
        archive_path,
    ]);
    assert!(
        projected.status.success(),
        "seeding the carrier archive must succeed: {}",
        String::from_utf8_lossy(&projected.stderr)
    );

    let lifted = run(&[
        "lift",
        "--profile",
        "lpg-csv",
        "--config",
        &config,
        "--to",
        "ntriples",
        "--base",
        "https://example.org/",
        archive_path,
        "-",
    ]);
    assert_eq!(
        lifted.status.code(),
        Some(2),
        "lift --to ntriples --base must be a usage error: {}",
        String::from_utf8_lossy(&lifted.stderr)
    );
    let stderr = String::from_utf8_lossy(&lifted.stderr);
    assert!(
        stderr.contains("--base has no effect") && stderr.contains("the --to output"),
        "the refusal names the flag and the leg: {stderr}"
    );

    // `project` from an N-Triples source: the parse leg cannot resolve a relative IRI, and
    // a carrier archive has no base to write.
    let ntriples = write(
        &dir.path().join("input.nt"),
        b"<https://example.org/s> <https://example.org/p> <https://example.org/o> .\n",
    );
    let out = dir.path().join("out.tar");
    let projected = run(&[
        "project",
        "--profile",
        "lpg-csv",
        "--config",
        &config,
        "--base",
        "https://example.org/",
        &ntriples,
        out.to_str().expect("out path"),
    ]);
    assert_eq!(
        projected.status.code(),
        Some(2),
        "project --from ntriples --base must be a usage error: {}",
        String::from_utf8_lossy(&projected.stderr)
    );
    let stderr = String::from_utf8_lossy(&projected.stderr);
    assert!(
        stderr.contains("--base has no effect") && stderr.contains("the --from source"),
        "the refusal names the flag and the leg: {stderr}"
    );
}

/// `lift --base` is a SERIALIZER base, and the help now says exactly that — so the claim is
/// backed by an executable check rather than by prose.
///
/// `lift` reads a USTAR carrier archive and never parses RDF, so nothing about a parse leg,
/// a derived `file://` retrieval IRI, or a stdin relative-IRI error was ever true of it. What
/// IS true is the leg the flag actually feeds: the base directive the output syntax writes,
/// and the relativization against it.
#[test]
fn lift_base_is_written_as_the_output_documents_base_and_relativizes() {
    let dir = purrdf_testkit::temp_dir!().expect("tempdir");
    let input = write(&dir.path().join("input.ttl"), TURTLE);
    let config = write(&dir.path().join("config.json"), lpg_config());
    let archive = dir.path().join("carrier.tar");
    let archive_path = archive.to_str().expect("archive path");

    let projected = run(&[
        "project",
        "--profile",
        "lpg-csv",
        "--config",
        &config,
        &input,
        archive_path,
    ]);
    assert!(
        projected.status.success(),
        "seeding the carrier archive must succeed: {}",
        String::from_utf8_lossy(&projected.stderr)
    );

    let lifted = run(&[
        "lift",
        "--profile",
        "lpg-csv",
        "--config",
        &config,
        "--to",
        "turtle",
        "--base",
        "https://example.org/",
        archive_path,
        "-",
    ]);
    assert!(
        lifted.status.success(),
        "lift --base failed: {}",
        String::from_utf8_lossy(&lifted.stderr)
    );
    let turtle = String::from_utf8(lifted.stdout).expect("Turtle");
    assert!(
        turtle.contains("@base <https://example.org/> ."),
        "--base must be written as the output document's base:\n{turtle}"
    );
    assert!(
        !turtle.contains("<https://example.org/s>"),
        "a term under the base must be relativized rather than left absolute:\n{turtle}"
    );

    // The negative control: without `--base` there is no base directive at all — the flag
    // is what puts one there, so the assertion above is about the flag and not the syntax.
    let plain = run(&[
        "lift",
        "--profile",
        "lpg-csv",
        "--config",
        &config,
        "--to",
        "turtle",
        archive_path,
        "-",
    ]);
    assert!(
        plain.status.success(),
        "lift failed: {}",
        String::from_utf8_lossy(&plain.stderr)
    );
    assert!(
        !String::from_utf8_lossy(&plain.stdout).contains("@base"),
        "no base is invented for a lift that names none"
    );
}

#[test]
fn configured_jsonld_options_reach_lift_and_are_rejected_by_project() {
    let dir = purrdf_testkit::temp_dir!().expect("tempdir");
    let config = write(&dir.path().join("config.json"), lpg_config());
    let options = write(
        &dir.path().join("jsonld-options.json"),
        br#"{"version":1,"mode":"context","prefixes":{"ex":"https://example.org/"}}"#,
    );
    let archive = dir.path().join("graph.tar");
    let archive_path = archive.to_str().expect("archive path");
    let input = write(&dir.path().join("input.ttl"), TURTLE);
    let projected = run(&[
        "project",
        "--profile",
        "lpg-csv",
        "--config",
        &config,
        &input,
        archive_path,
    ]);
    assert!(projected.status.success());

    let lifted = run(&[
        "--jsonld-options",
        &options,
        "lift",
        "--profile",
        "lpg-csv",
        "--config",
        &config,
        "--to",
        "jsonld",
        archive_path,
        "-",
    ]);
    assert!(
        lifted.status.success(),
        "lift: {}",
        String::from_utf8_lossy(&lifted.stderr)
    );
    let json = String::from_utf8(lifted.stdout).expect("JSON-LD");
    assert!(json.contains("ex:s"));
    assert!(json.contains("ex:p"));

    let rejected = run(&[
        "--jsonld-options",
        &options,
        "project",
        "--profile",
        "lpg-csv",
        "--config",
        &config,
        &input,
        archive_path,
    ]);
    assert_eq!(rejected.status.code(), Some(2));
    assert!(
        String::from_utf8_lossy(&rejected.stderr)
            .contains("cannot be used with projection carrier output")
    );
}

#[test]
fn malformed_config_archive_and_double_stdin_fail_closed() {
    let dir = purrdf_testkit::temp_dir!().expect("tempdir");
    let input = write(&dir.path().join("input.ttl"), TURTLE);
    let bad_config = write(
        &dir.path().join("bad.json"),
        br#"{"profile":"lpg-csv","config":{"rdf_type":"https://example.org/type","limits":{"max_artifacts":16,"max_artifact_bytes":1000000,"max_total_bytes":4000000,"max_archive_bytes":5000000,"max_term_depth":16},"execution_limits":{"max_input_records":1000,"max_model_records":1000,"max_nodes":1000,"max_edges":1000}}}"#,
    );
    let output = run(&[
        "project",
        "--profile",
        "lpg-csv",
        "--config",
        &bad_config,
        &input,
        "-",
    ]);
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("configuration JSON"));
    assert!(String::from_utf8_lossy(&output.stderr).contains("scope"));

    let config = write(&dir.path().join("config.json"), lpg_config());
    let corrupt = write(&dir.path().join("corrupt.tar"), b"not an archive");
    let output = run(&[
        "lift",
        "--profile",
        "lpg-csv",
        "--config",
        &config,
        "--to",
        "turtle",
        &corrupt,
        "-",
    ]);
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("projection package error"));

    let output = run_with_stdin(
        &[
            "project",
            "--profile",
            "lpg-csv",
            "--config",
            "-",
            "--from",
            "turtle",
            "-",
            "-",
        ],
        lpg_config(),
    );
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stderr).contains("cannot both read from stdin"));
}

#[test]
fn all_research_object_profiles_project_lift_and_repeat_through_the_cli() {
    let dir = purrdf_testkit::temp_dir!().expect("tempdir");
    let input = write(&dir.path().join("research.ttl"), RESEARCH_SOURCE);
    for &(profile, config_bytes) in RESEARCH_CONFIGS {
        let config = write(&dir.path().join(format!("{profile}.json")), config_bytes);
        let first = dir.path().join(format!("{profile}-first.tar"));
        let second = dir.path().join(format!("{profile}-second.tar"));
        let first_path = first.to_str().expect("first archive path");
        let second_path = second.to_str().expect("second archive path");

        for output in [first_path, second_path] {
            let result = run(&[
                "project",
                "--profile",
                profile,
                "--config",
                &config,
                &input,
                output,
            ]);
            assert!(
                result.status.success(),
                "{profile} project failed: {}",
                String::from_utf8_lossy(&result.stderr)
            );
        }
        assert_eq!(
            std::fs::read(&first).expect("first archive"),
            std::fs::read(&second).expect("second archive"),
            "{profile} archive bytes"
        );

        let lifted = run(&[
            "lift",
            "--profile",
            profile,
            "--config",
            &config,
            "--to",
            "nquads",
            first_path,
            "-",
        ]);
        assert!(
            lifted.status.success(),
            "{profile} lift failed: {}",
            String::from_utf8_lossy(&lifted.stderr)
        );
        assert!(
            String::from_utf8(lifted.stdout)
                .expect("lifted N-Quads")
                .contains("https://example.org/datasets/cats"),
            "{profile} lifted dataset identity"
        );
    }
}

#[test]
fn dcat_rdf_projects_deterministically_and_remains_write_only_through_the_cli() {
    let dir = purrdf_testkit::temp_dir!().expect("tempdir");
    let input = write(&dir.path().join("source.ttl"), TURTLE);
    let config = write(&dir.path().join("dcat-rdf.json"), DCAT_RDF_CONFIG);
    let first = dir.path().join("first.tar");
    let second = dir.path().join("second.tar");
    let first_path = first.to_str().expect("first archive path");
    let second_path = second.to_str().expect("second archive path");

    for output in [first_path, second_path] {
        let result = run(&[
            "project",
            "--profile",
            "dcat-rdf",
            "--config",
            &config,
            &input,
            output,
        ]);
        assert!(
            result.status.success(),
            "dcat-rdf project failed: {}",
            String::from_utf8_lossy(&result.stderr)
        );
    }
    assert_eq!(
        std::fs::read(&first).expect("first archive"),
        std::fs::read(&second).expect("second archive")
    );

    let lifted = run(&[
        "lift",
        "--profile",
        "dcat-rdf",
        "--config",
        &config,
        first_path,
        "-",
    ]);
    assert_eq!(lifted.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&lifted.stderr).contains("invalid value 'dcat-rdf'"));
}

#[test]
fn void_projects_deterministically_and_remains_write_only_through_the_cli() {
    let dir = purrdf_testkit::temp_dir!().expect("tempdir");
    let input = write(&dir.path().join("source.trig"), VOID_SOURCE);
    let config = write(&dir.path().join("void.json"), VOID_CONFIG);
    let first = dir.path().join("first.tar");
    let second = dir.path().join("second.tar");
    let first_path = first.to_str().expect("first archive path");
    let second_path = second.to_str().expect("second archive path");

    for output in [first_path, second_path] {
        let result = run(&[
            "project",
            "--profile",
            "void",
            "--config",
            &config,
            "--from",
            "trig",
            &input,
            output,
        ]);
        assert!(
            result.status.success(),
            "VoID project failed: {}",
            String::from_utf8_lossy(&result.stderr)
        );
    }
    assert_eq!(
        std::fs::read(&first).expect("first archive"),
        std::fs::read(&second).expect("second archive")
    );

    let lifted = run(&[
        "lift",
        "--profile",
        "void",
        "--config",
        &config,
        first_path,
        "-",
    ]);
    assert_eq!(lifted.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&lifted.stderr).contains("invalid value 'void'"));
}

#[test]
fn attached_ro_crate_carries_payload_and_preview_through_the_cli() {
    let dir = purrdf_testkit::temp_dir!().expect("tempdir");
    let config_bytes = attached_ro_crate_config();
    let parsed = ProjectionConfig::from_json(&config_bytes).expect("attached configuration");
    let input = write(
        &dir.path().join("attached.ttl"),
        &attached_research_source(),
    );
    let config = write(&dir.path().join("attached.json"), &config_bytes);
    let assets =
        ProjectionPackage::from_artifacts(parsed.limits(), [("data/train.csv", b"cat".as_slice())])
            .expect("payload package")
            .to_ustar()
            .expect("payload archive");
    let assets = write(&dir.path().join("assets.tar"), &assets);
    let first = dir.path().join("attached-first.tar");
    let second = dir.path().join("attached-second.tar");
    for output in [&first, &second] {
        let result = run(&[
            "project",
            "--profile",
            "ro-crate-1.3",
            "--config",
            &config,
            "--assets",
            &assets,
            &input,
            output.to_str().expect("output path"),
        ]);
        assert!(
            result.status.success(),
            "attached project failed: {}",
            String::from_utf8_lossy(&result.stderr)
        );
    }
    let first_bytes = std::fs::read(&first).expect("first crate");
    assert_eq!(first_bytes, std::fs::read(&second).expect("second crate"));
    assert_eq!(
        format!("{}", purrdf_hash::hex::Lower(&Sha256::digest(&first_bytes))),
        ATTACHED_ARCHIVE_SHA256
    );
    let package =
        ProjectionPackage::from_ustar(&first_bytes, parsed.limits()).expect("attached package");
    assert_eq!(package.get("data/train.csv"), Some(b"cat".as_slice()));
    assert!(package.get("ro-crate-metadata.json").is_some());
    assert!(package.get("ro-crate-preview.html").is_some());

    let lifted = run(&[
        "lift",
        "--profile",
        "ro-crate-1.3",
        "--config",
        &config,
        "--to",
        "nquads",
        first.to_str().expect("crate path"),
        "-",
    ]);
    assert!(
        lifted.status.success(),
        "attached lift failed: {}",
        String::from_utf8_lossy(&lifted.stderr)
    );
    assert!(String::from_utf8_lossy(&lifted.stdout).contains("data/train.csv"));
}

#[test]
fn curated_csvw_terms_projects_deterministically_and_is_absent_from_lift() {
    let dir = purrdf_testkit::temp_dir!().expect("tempdir");
    let input = write(
        &dir.path().join("terms.ttl"),
        b"<https://example.org/term> <https://example.org/label> \"Term\" .\n",
    );
    let config = write(&dir.path().join("csvw-terms.json"), CSVW_TERMS_CONFIG);
    let first = dir.path().join("terms-first.tar");
    let second = dir.path().join("terms-second.tar");
    for output in [&first, &second] {
        let result = run(&[
            "project",
            "--profile",
            "csvw-terms",
            "--config",
            &config,
            &input,
            output.to_str().expect("archive path"),
        ]);
        assert!(
            result.status.success(),
            "CSVW terms project failed: {}",
            String::from_utf8_lossy(&result.stderr)
        );
    }
    assert_eq!(
        std::fs::read(&first).expect("first archive"),
        std::fs::read(&second).expect("second archive")
    );
    let lifted = run(&[
        "lift",
        "--profile",
        "csvw-terms",
        "--config",
        &config,
        first.to_str().expect("first path"),
        "-",
    ]);
    assert_eq!(lifted.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&lifted.stderr).contains("invalid value 'csvw-terms'"));
}

#[test]
fn curated_okf_terms_projects_the_shared_exact_bundle_and_is_absent_from_lift() {
    let dir = purrdf_testkit::temp_dir!().expect("tempdir");
    let input = write(&dir.path().join("okf-terms.trig"), OKF_TERMS_SOURCE);
    let config = write(&dir.path().join("okf-terms.json"), OKF_TERMS_CONFIG);
    let first = dir.path().join("okf-first.tar");
    let second = dir.path().join("okf-second.tar");
    let ledger = dir.path().join("okf-loss.json");
    let ledger_arg = format!("--loss-ledger={}", ledger.display());
    let first_result = run(&[
        &ledger_arg,
        "project",
        "--profile",
        "okf-terms",
        "--config",
        &config,
        "--from",
        "trig",
        &input,
        first.to_str().expect("first path"),
    ]);
    assert!(
        first_result.status.success(),
        "OKF terms project failed: {}",
        String::from_utf8_lossy(&first_result.stderr)
    );
    let second_result = run(&[
        "project",
        "--profile",
        "okf-terms",
        "--config",
        &config,
        "--from",
        "trig",
        &input,
        second.to_str().expect("second path"),
    ]);
    assert!(
        second_result.status.success(),
        "repeat OKF terms project failed: {}",
        String::from_utf8_lossy(&second_result.stderr)
    );
    let first_bytes = std::fs::read(&first).expect("first archive");
    assert_eq!(first_bytes, std::fs::read(&second).expect("second archive"));
    let parsed_config = ProjectionConfig::from_json(OKF_TERMS_CONFIG).expect("fixture config");
    let package = ProjectionPackage::from_ustar(&first_bytes, parsed_config.limits())
        .expect("canonical archive");
    assert_eq!(
        package
            .artifacts()
            .map(|(path, _)| path)
            .collect::<Vec<_>>(),
        [
            "classes/A.md",
            "classes/index.md",
            "index.md",
            "properties/B.md",
            "properties/index.md",
        ]
    );
    let loss_json = std::fs::read_to_string(ledger).expect("loss ledger");
    assert_eq!(loss_json.matches("named-graph-dropped").count(), 2);
    assert!(loss_json.contains("okf-non-profile-quad-dropped"));

    let lifted = run(&[
        "lift",
        "--profile",
        "okf-terms",
        "--config",
        &config,
        first.to_str().expect("first path"),
        "-",
    ]);
    assert_eq!(lifted.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&lifted.stderr).contains("invalid value 'okf-terms'"));
}
