// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The independent-engine lane: its pins, its grading of engine replies, its
//! SERVICE endpoint and the triage ledger that must account for every recorded
//! disagreement. None of these needs an engine installed.

use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;

use purrdf_conformance_kit::outcome::{OutcomeKind, Record};
use purrdf_lex::json::record::FromJson;
use purrdf_lex::json::{self, Value};
use purrdf_sparql_conformance::community::Corpus;
use purrdf_sparql_conformance::engines::{
    self, Adapter, Endpoint, EngineError, Pins, Reply, Triage, sha256_file,
};

fn engines_root() -> PathBuf {
    purrdf_testkit::paths::workspace_root!().join("corpora/community/engines")
}

fn corpus() -> Corpus {
    Corpus::acquire(&purrdf_testkit::paths::workspace_root!().join("corpora/community"))
        .expect("the community corpus is admitted")
}

/// An engine that answers every request with one prepared reply.
struct Canned {
    declared: &'static [&'static str],
    reply: Box<dyn Fn(&Value) -> Value>,
}

impl Adapter for Canned {
    fn name(&self) -> &'static str {
        "canned"
    }
    fn supports(&self, profile: &str) -> bool {
        self.declared.contains(&profile)
    }
    fn invoke(&self, request: &Value) -> Result<Reply, EngineError> {
        Ok(Reply {
            value: (self.reply)(request),
        })
    }
}

fn kind_reply(kind: &str, reason: Option<&str>) -> Value {
    let mut members = vec![
        ("kind", Value::from(kind)),
        ("message", Value::from("canned")),
    ];
    if let Some(reason) = reason {
        members.push(("reason", Value::from(reason)));
    }
    Value::object(members)
}

fn execute(adapter: &Canned, id: &str, profile: &str) -> Record {
    let corpus = corpus();
    let cases = corpus.cases().expect("cases");
    let case = cases
        .iter()
        .find(|case| case.case.id == id)
        .expect("the case is in the corpus");
    let mut control =
        purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None);
    let execution = corpus
        .execute_external(case, profile, adapter, &mut control)
        .expect("the execution completes");
    execution.records[0].clone()
}

/// The pinned lock is the file that ships, so an install cannot silently follow
/// a different dependency set.
#[test]
fn the_pinned_lock_digest_is_the_shipped_lock() {
    let root = engines_root();
    let pins = Pins::parse(&std::fs::read(root.join("pins.json")).expect("pins")).expect("parse");
    assert_eq!(
        sha256_file(&root.join(&pins.python.requirements)).expect("lock digest"),
        pins.python.requirements_sha256
    );
    // The neighbouring invalid pin: a digest that is not lowercase SHA-256 text.
    let broken = std::fs::read_to_string(root.join("pins.json"))
        .expect("pins")
        .replacen(&pins.jdk.sha256, "E4446FF06A276155", 1);
    assert!(Pins::parse(broken.as_bytes()).is_err());
}

/// A declared refusal is graded as the refusal it names; the same corpus case
/// answered with a validation report is a mismatch, not a pass.
#[test]
fn a_report_where_a_refusal_is_required_is_not_a_pass() {
    let refusing = Canned {
        declared: &["shacl-20170720"],
        reply: Box::new(|_| kind_reply("refusal", Some("minus"))),
    };
    let record = execute(&refusing, "admission-minus-rec", "shacl-20170720");
    assert!(record.passed, "{:?}", record.observed);
    assert_eq!(record.observed.kind, OutcomeKind::IntendedRejection);

    let wrong_reason = Canned {
        declared: &["shacl-20170720"],
        reply: Box::new(|_| kind_reply("refusal", Some("service"))),
    };
    assert!(!execute(&wrong_reason, "admission-minus-rec", "shacl-20170720").passed);

    let reporting = Canned {
        declared: &["shacl-20170720"],
        reply: Box::new(|_| {
            Value::object([
                ("kind", Value::from("report")),
                ("payload", Value::object::<&str, Value>([])),
            ])
        }),
    };
    let record = execute(&reporting, "admission-minus-rec", "shacl-20170720");
    assert!(!record.passed);
    assert_eq!(record.observed.kind, OutcomeKind::Mismatch);
}

/// A profile an engine does not declare is reported as unsupported and never as
/// a pass, and the engine is not asked.
#[test]
fn an_undeclared_profile_is_unsupported_not_passed() {
    let engine = Canned {
        declared: &["sparql11-query-over-rdf12"],
        reply: Box::new(|_| panic!("an undeclared profile must not reach the engine")),
    };
    let record = execute(&engine, "admission-minus-rec", "shacl-20170720");
    assert_eq!(record.observed.kind, OutcomeKind::Unsupported);
    assert!(!record.passed);
}

/// A query bag is graded under the global blank-node bijection: the reviewed
/// result passes, and the same result with a row removed does not.
#[test]
fn an_engine_result_bag_is_graded_against_the_reviewed_bag() {
    let directory =
        purrdf_testkit::paths::workspace_root!().join("corpora/community/sparql/interactions");
    let expected = std::fs::read_to_string(directory.join("mixed-predicate-inverse-sequence.srj"))
        .expect("the reviewed result");
    let exact = expected.clone();
    let faithful = Canned {
        declared: &["sparql11-query-over-rdf12"],
        reply: Box::new(move |_| {
            Value::object([
                ("kind", Value::from("query-result")),
                ("result", Value::from(exact.as_str())),
            ])
        }),
    };
    let record = execute(
        &faithful,
        "mixed-predicate-inverse-sequence",
        "sparql11-query-over-rdf12",
    );
    assert!(record.passed, "{:?}", record.observed);

    let mut document = json::read(&expected).expect("srj");
    let rows = document
        .get_mut("results")
        .and_then(|results| results.get_mut("bindings"))
        .and_then(Value::as_array_mut)
        .expect("bindings");
    rows.pop();
    let short = json::write_compact(&document);
    let lossy = Canned {
        declared: &["sparql11-query-over-rdf12"],
        reply: Box::new(move |_| {
            Value::object([
                ("kind", Value::from("query-result")),
                ("result", Value::from(short.as_str())),
            ])
        }),
    };
    let record = execute(
        &lossy,
        "mixed-predicate-inverse-sequence",
        "sparql11-query-over-rdf12",
    );
    assert_eq!(record.observed.kind, OutcomeKind::Mismatch);
}

fn http(address: &str, request: &str) -> String {
    let mut stream = TcpStream::connect(address).expect("connect");
    stream.write_all(request.as_bytes()).expect("send");
    let mut reply = String::new();
    stream.read_to_string(&mut reply).expect("read");
    reply
}

/// A declared SERVICE endpoint is answered from its own document; any other IRI is
/// refused, so an engine cannot reach the network.
#[test]
fn the_endpoint_answers_declared_services_and_refuses_the_rest() {
    let document = purrdf::parse_dataset(
        b"<http://example.org/s> <http://example.org/p> \"v\" .",
        "text/turtle",
        None,
    )
    .expect("document");
    let endpoint = Endpoint::start(vec![("http://example.org/service/a".to_owned(), document)])
        .expect("start");
    let proxy = endpoint.proxy();
    let query = "SELECT%20%3Fo%20WHERE%20%7B%20%3Fs%20%3Fp%20%3Fo%20%7D";
    let declared = http(
        &proxy,
        &format!(
            "GET http://example.org/service/a?query={query} HTTP/1.1\r\nHost: example.org\r\n\r\n"
        ),
    );
    assert!(declared.starts_with("HTTP/1.1 200"), "{declared}");
    assert!(declared.contains("\"value\":\"v\""), "{declared}");
    let undeclared = http(
        &proxy,
        &format!(
            "GET http://example.org/service/b?query={query} HTTP/1.1\r\nHost: example.org\r\n\r\n"
        ),
    );
    assert!(undeclared.starts_with("HTTP/1.1 403"), "{undeclared}");
    let audit = endpoint.finish().expect("finish");
    assert_eq!(audit.len(), 2);
}

/// The ledger neither misses a disagreement nor keeps a case that no longer
/// disagrees.
#[test]
fn the_ledger_must_account_exactly_for_the_disagreements() {
    let ledger = Triage::parse(
        br#"{"contractVersion":1,"entries":[{"engine":"e","profile":"p","classification":"engine-defect",
        "clause":"https://www.w3.org/TR/x/#y","rationale":"why","cases":["c1"]}]}"#,
    )
    .expect("ledger");
    let found = |case: &str| engines::Disagreement {
        engine: "e".to_owned(),
        case: case.to_owned(),
        profile: "p".to_owned(),
    };
    assert!(ledger.assign("e", &[found("c1")]).is_ok());
    assert!(ledger.assign("e", &[found("c1"), found("c2")]).is_err());
    assert!(ledger.assign("e", &[]).is_err());
}

/// Every committed engine run is fully triaged: the disagreements its records
/// show are exactly the ledger's entries for that engine.
#[test]
fn every_recorded_run_is_triaged() {
    let root = engines_root();
    let ledger = Triage::parse(&std::fs::read(root.join("triage.json")).expect("triage"))
        .expect("the ledger parses");
    let mut runs = 0;
    for entry in std::fs::read_dir(root.join("runs")).expect("runs") {
        let directory = entry.expect("entry").path();
        let name = directory
            .file_name()
            .expect("name")
            .to_string_lossy()
            .into_owned();
        let document = json::read_slice(
            &std::fs::read(directory.join("records.json")).expect("records"),
            json::Limits::DEFAULT,
        )
        .expect("records json");
        let records: Vec<Record> = document
            .as_array()
            .expect("an array of records")
            .iter()
            .map(|record| Record::from_json(record).expect("a record"))
            .collect();
        assert_eq!(records.len(), 130, "{name}: one record per execution");
        let found = engines::disagreements(&name, &records);
        ledger
            .assign(&name, &found)
            .expect("the ledger accounts for the run");
        runs += 1;
    }
    assert_eq!(runs, 2, "the pySHACL and Jena runs are both recorded");
}
