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
use purrdf_sparql_conformance::community::{Corpus, Evidence};
use purrdf_sparql_conformance::engines::{
    self, Adapter, Endpoint, Engine, EngineError, Engines, Pins, Reply, Triage, sha256_file,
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
    fn performs(&self, _operation: &str) -> bool {
        true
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
    execute_with_evidence(adapter, id, profile).0
}

fn execute_with_evidence(adapter: &Canned, id: &str, profile: &str) -> (Record, Option<Evidence>) {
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
    (execution.0.records[0].clone(), execution.1)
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

/// An engine that declares a profile and an operation and then replies
/// `unsupported` disagrees with the reviewed expectation, so triage must account
/// for it; an operation it does not declare is unsupported and never asked.
#[test]
fn an_unsupported_reply_to_a_declared_operation_is_a_disagreement() {
    let replying = Canned {
        declared: &["shacl-20170720"],
        reply: Box::new(|_| kind_reply("unsupported", None)),
    };
    let record = execute(&replying, "rule-optional", "shacl-20170720");
    assert_eq!(record.observed.kind, OutcomeKind::Mismatch);
    assert_eq!(engines::disagreements("canned", &[record]).len(), 1);

    struct NoRules(Canned);
    impl Adapter for NoRules {
        fn name(&self) -> &str {
            self.0.name()
        }
        fn supports(&self, profile: &str) -> bool {
            self.0.supports(profile)
        }
        fn performs(&self, operation: &str) -> bool {
            operation != "rules"
        }
        fn invoke(&self, _: &Value) -> Result<Reply, EngineError> {
            panic!("an undeclared operation must not reach the engine")
        }
    }
    let corpus = corpus();
    let cases = corpus.cases().expect("cases");
    let case = cases
        .iter()
        .find(|case| case.case.id == "rule-optional")
        .expect("the case is in the corpus");
    let mut control =
        purrdf_core::CanonicalizationControl::new(purrdf_core::CANON_CORPUS_POLICY, None);
    let (execution, _) = corpus
        .execute_external(
            case,
            "shacl-20170720",
            &NoRules(Canned {
                declared: &["shacl-20170720"],
                reply: Box::new(|_| kind_reply("unsupported", None)),
            }),
            &mut control,
        )
        .expect("the execution completes");
    assert_eq!(execution.records[0].observed.kind, OutcomeKind::Unsupported);
}

/// Two different wrong inference deltas are two different failures: each keeps its
/// own difference, so a ledger entry for one does not account for the other, and a
/// reply with no `result` is malformed rather than an empty delta.
#[test]
fn different_wrong_inference_deltas_have_different_evidence() {
    let delta = |text: &'static str| Canned {
        declared: &["shacl-20170720"],
        reply: Box::new(move |_| {
            Value::object([
                ("kind", Value::from("inferences")),
                ("result", Value::from(text)),
            ])
        }),
    };
    let (first, first_evidence) =
        execute_with_evidence(&delta(""), "rule-optional", "shacl-20170720");
    let (second, second_evidence) = execute_with_evidence(
        &delta("<http://example.org/s> <http://example.org/p> <http://example.org/o> .\n"),
        "rule-optional",
        "shacl-20170720",
    );
    assert_eq!(first.observed.kind, OutcomeKind::Mismatch);
    assert_eq!(second.observed.kind, OutcomeKind::Mismatch);
    let (first_evidence, second_evidence) = (
        first_evidence.expect("a mismatch keeps its difference"),
        second_evidence.expect("a mismatch keeps its difference"),
    );
    assert_ne!(first_evidence.digest, second_evidence.digest);
    assert!(
        second_evidence
            .difference
            .contains("<http://example.org/s> <http://example.org/p> <http://example.org/o>"),
        "{}",
        second_evidence.difference
    );
    let absent = Canned {
        declared: &["shacl-20170720"],
        reply: Box::new(|_| Value::object([("kind", Value::from("inferences"))])),
    };
    let record = execute(&absent, "rule-optional", "shacl-20170720");
    assert_eq!(record.observed.kind, OutcomeKind::Malformed);
}

fn copy_tree(from: &std::path::Path, to: &std::path::Path) {
    std::fs::create_dir_all(to).expect("directory");
    for entry in std::fs::read_dir(from).expect("read") {
        let entry = entry.expect("entry");
        let target = to.join(entry.file_name());
        if entry.file_type().expect("type").is_dir() {
            if entry.file_name() != "engines" {
                copy_tree(&entry.path(), &target);
            }
        } else {
            std::fs::copy(entry.path(), &target).expect("copy");
        }
    }
}

/// The corpus identity a saved run records follows the inventories, not only the
/// catalog: a changed inventory with an unchanged catalog is another corpus.
#[test]
fn the_corpus_identity_follows_the_inventories() {
    let source = purrdf_testkit::paths::workspace_root!().join("corpora/community");
    let directory = purrdf_testkit::temp_dir!("corpus-identity-").expect("directory");
    copy_tree(&source, directory.path());
    let identity = || {
        Corpus::acquire(directory.path())
            .expect("the copied corpus is admitted")
            .identity_sha256()
            .expect("identity")
    };
    let before = identity();
    assert_eq!(before, corpus().identity_sha256().expect("identity"));
    let inventory = directory.path().join("shacl/inventory.json");
    let mut bytes = std::fs::read(&inventory).expect("inventory");
    bytes.push(b'\n');
    std::fs::write(&inventory, bytes).expect("edit");
    assert_ne!(before, identity());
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

/// A declared SERVICE endpoint is answered from its own document; any other IRI that
/// reaches the endpoint is refused.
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
    assert!(
        declared.starts_with("HTTP/1.1 200"),
        "declared service not answered"
    );
    assert!(
        declared.contains("\"value\":\"v\""),
        "declared service body lacks the value"
    );
    let undeclared = http(
        &proxy,
        &format!(
            "GET http://example.org/service/b?query={query} HTTP/1.1\r\nHost: example.org\r\n\r\n"
        ),
    );
    assert!(
        undeclared.starts_with("HTTP/1.1 403"),
        "undeclared service not refused"
    );
    let audit = endpoint.finish().expect("finish");
    assert_eq!(audit.len(), 2);
}

/// The ledger neither misses a disagreement, keeps a case that no longer
/// disagrees, covers one twice, nor accepts a failure that changed its shape.
#[test]
fn the_ledger_must_account_exactly_for_the_disagreements() {
    let entry = |cases: &str| {
        format!(
            r#"{{"contractVersion":1,"entries":[{{"engine":"e","profile":"p","classification":"engine-defect",
            "clause":"https://www.w3.org/TR/x/#y","rationale":"why","cases":[{cases}]}}]}}"#
        )
    };
    let ledger =
        Triage::parse(entry(r#"{"case":"c1","difference":"d1"}"#).as_bytes()).expect("ledger");
    let found = |case: &str, difference: &str| engines::Disagreement {
        engine: "e".to_owned(),
        case: case.to_owned(),
        profile: "p".to_owned(),
        difference: difference.to_owned(),
    };
    assert!(ledger.assign("e", &[found("c1", "d1")]).is_ok());
    assert!(
        ledger
            .assign("e", &[found("c1", "d1"), found("c2", "d2")])
            .is_err()
    );
    assert!(ledger.assign("e", &[]).is_err());
    // The failure still exists but is no longer the one that was triaged.
    assert!(ledger.assign("e", &[found("c1", "other")]).is_err());
    let twice = Triage::parse(
        entry(r#"{"case":"c1","difference":"d1"},{"case":"c1","difference":"d1"}"#).as_bytes(),
    )
    .expect("ledger");
    assert!(twice.assign("e", &[found("c1", "d1")]).is_err());
    assert!(Triage::parse(entry("").as_bytes()).is_err());
}

/// A blank-node focus is graded through the correspondence between the report and
/// the source graphs: the right links pass and a link to the wrong source node does not.
#[test]
fn a_report_is_graded_through_its_blank_node_correspondence() {
    let report = "\
_:r <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://www.w3.org/ns/shacl#ValidationReport> .\n\
_:r <http://www.w3.org/ns/shacl#conforms> \"false\"^^<http://www.w3.org/2001/XMLSchema#boolean> .\n";
    let result = |id: &str, label: &str| {
        format!(
            "_:r <http://www.w3.org/ns/shacl#result> _:{id} .\n\
_:{id} <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <http://www.w3.org/ns/shacl#ValidationResult> .\n\
_:{id} <http://www.w3.org/ns/shacl#focusNode> _:{label} .\n\
_:{id} <http://www.w3.org/ns/shacl#value> _:{label} .\n\
_:{id} <http://www.w3.org/ns/shacl#resultSeverity> <http://www.w3.org/ns/shacl#Violation> .\n\
_:{id} <http://www.w3.org/ns/shacl#sourceShape> <http://example.org/Shape> .\n\
_:{id} <http://www.w3.org/ns/shacl#sourceConstraint> <http://example.org/Constraint> .\n\
_:{id} <http://www.w3.org/ns/shacl#sourceConstraintComponent> <http://www.w3.org/ns/shacl#SPARQLConstraintComponent> .\n"
        )
    };
    let directory = "shacl/empty-left-optional-blank-violating";
    let carrier = |file: &str| {
        let path = purrdf_testkit::paths::workspace_root!()
            .join("corpora/community")
            .join(directory)
            .join(file);
        let dataset = purrdf::parse_dataset(
            &std::fs::read(path).expect("the case file"),
            "text/turtle",
            Some(&format!(
                "{}{directory}/{file}",
                purrdf_sparql_conformance::community::BASE
            )),
        )
        .expect("the case file parses");
        String::from_utf8(
            purrdf::serialize_dataset(
                dataset.as_ref(),
                "application/n-triples",
                purrdf::SerializeGraph::Dataset,
            )
            .expect("serialize"),
        )
        .expect("utf-8")
    };
    let (data, shapes) = (carrier("manifest.ttl"), carrier("shapes.ttl"));
    // The blank node each record anchor points at, as the serializer labelled it.
    let label = |anchor: &str| {
        let prefix = format!("<http://example.org/{anchor}> <http://example.org/focus> _:");
        let line = data
            .lines()
            .find(|line| line.starts_with(&prefix))
            .expect("the anchor is in the data");
        line[prefix.len()..].trim_end_matches(" .").to_owned()
    };
    let (b, c, a) = (label("recordB"), label("recordC"), label("recordA"));
    let report = format!("{report}{}{}", result("x0", &b), result("x1", &c));
    let reply_with = |report: String, links: [(String, String); 2]| {
        let (data, shapes) = (data.clone(), shapes.clone());
        Canned {
            declared: &["shacl-20170720"],
            reply: Box::new(move |_| {
                let link = |(from, to): (String, String)| {
                    Value::object([
                        ("report_label", Value::from(from.as_str())),
                        ("source_role", Value::from("data")),
                        ("source_label", Value::from(to.as_str())),
                    ])
                };
                Value::object([
                    ("kind", Value::from("report")),
                    (
                        "payload",
                        Value::object([
                            ("report", Value::from(report.as_str())),
                            ("data", Value::from(data.as_str())),
                            ("shapes", Value::from(shapes.as_str())),
                            (
                                "correspondence",
                                Value::array(links.iter().cloned().map(link)),
                            ),
                        ]),
                    ),
                ])
            }),
        }
    };
    let reply = |links: [(String, String); 2]| reply_with(report.clone(), links);
    let id = "empty-left-optional-blank-violating";
    let record = execute(
        &reply([(b.clone(), b.clone()), (c.clone(), c.clone())]),
        id,
        "shacl-20170720",
    );
    assert!(record.passed, "{:?}", record.observed);
    // A result triple that differs is named under the result that holds it.
    let (_, other) = execute_with_evidence(
        &reply_with(
            report.replace("<http://example.org/Shape>", "<http://example.org/Other>"),
            [(b.clone(), b.clone()), (c.clone(), c.clone())],
        ),
        id,
        "shacl-20170720",
    );
    let other = other.expect("a mismatch keeps its difference").difference;
    assert!(
        other.contains("produced only x1: result 0: <http://www.w3.org/ns/shacl#sourceShape> <http://example.org/Other>"),
        "{other}"
    );
    // Two neighbours that are wrong in different ways: a focus linked to the source
    // node that does have a value, and a different focus linked to it.
    let (first, first_evidence) = execute_with_evidence(
        &reply([(b.clone(), a.clone()), (c.clone(), c.clone())]),
        id,
        "shacl-20170720",
    );
    assert_eq!(
        first.observed.kind,
        OutcomeKind::Mismatch,
        "{:?}",
        first.observed
    );
    let (second, second_evidence) =
        execute_with_evidence(&reply([(b.clone(), b), (c, a)]), id, "shacl-20170720");
    assert_eq!(
        second.observed.kind,
        OutcomeKind::Mismatch,
        "{:?}",
        second.observed
    );
    let (first_evidence, second_evidence) = (
        first_evidence.expect("a mismatch keeps its difference"),
        second_evidence.expect("a mismatch keeps its difference"),
    );
    // The difference names the source link that is wrong: the focus that should
    // stand for recordB's node stands for recordA's, which has a value.
    let link_line = |side: &str, record: &str| {
        first_evidence.difference.lines().any(|line| {
            line.starts_with(&format!("{side} only x1: link _:b"))
                && line.ends_with(&format!(
                    "reached from <http://example.org/{record}> by <http://example.org/focus>"
                ))
        })
    };
    assert!(
        link_line("expected", "recordB") && link_line("produced", "recordA"),
        "{}",
        first_evidence.difference
    );
    assert_ne!(first_evidence.digest, second_evidence.digest);
    // A ledger that recorded the first failure refuses the second.
    let ledger = Triage::parse(
        format!(
            r#"{{"contractVersion":1,"entries":[{{"engine":"e","profile":"shacl-20170720",
            "classification":"engine-defect","clause":"https://www.w3.org/TR/x/#y","rationale":"why",
            "cases":[{{"case":"{}","difference":"{}"}}]}}]}}"#,
            first.case, first_evidence.digest
        )
        .as_bytes(),
    )
    .expect("ledger");
    let observed = |digest: &str| engines::Disagreement {
        engine: "e".to_owned(),
        case: first.case.clone(),
        profile: "shacl-20170720".to_owned(),
        difference: digest.to_owned(),
    };
    assert!(
        ledger
            .assign("e", &[observed(&first_evidence.digest)])
            .is_ok()
    );
    assert!(
        ledger
            .assign("e", &[observed(&second_evidence.digest)])
            .is_err()
    );
}

/// An engine directory is refused when an adapter or the launch description
/// (program and arguments) is not the one recorded, and accepted when both are.
#[test]
fn an_adapter_or_launch_that_is_not_the_recorded_one_is_refused() {
    let directory = purrdf_testkit::temp_dir!("engine-identity-").expect("directory");
    let adapter = directory.path().join("adapter.py");
    std::fs::write(&adapter, "print('a')\n").expect("adapter");
    let engine = |args: Vec<String>| Engine {
        name: "e".to_owned(),
        label: "E".to_owned(),
        program: PathBuf::from("python3"),
        args,
        adapter: adapter.clone(),
        profiles: vec![],
        operations: vec![],
        timeout_seconds: std::num::NonZeroU64::MIN,
    };
    let recorded_args = vec!["-I".to_owned(), "adapter.py".to_owned()];
    let recorded = sha256_file(&adapter).expect("digest");
    std::fs::write(
        directory.path().join("identity.json"),
        format!(
            r#"{{"adapters":{{"e":"{recorded}"}},"launches":{{"e":"{}"}}}}"#,
            engine(recorded_args.clone()).launch_sha256()
        ),
    )
    .expect("identity");
    let verify = |args: Vec<String>| {
        Engines {
            engines: vec![engine(args)],
        }
        .verify(directory.path())
    };
    assert!(verify(recorded_args.clone()).is_ok());
    // The adapter bytes are untouched; only an argument names another script.
    assert!(matches!(
        verify(vec!["-I".to_owned(), "other.py".to_owned()]),
        Err(EngineError::Digest { .. })
    ));
    std::fs::write(&adapter, "print('changed')\n").expect("edit");
    assert!(matches!(
        verify(recorded_args),
        Err(EngineError::Digest { .. })
    ));
}

/// A description whose request limit is zero is refused, because `timeout(1)`
/// reads zero as no limit; the same description with a limit is accepted.
#[test]
fn a_zero_request_limit_is_refused() {
    let directory = purrdf_testkit::temp_dir!("engine-limit-").expect("directory");
    let description = |limit: u32| {
        format!(
            r#"{{"engines":[{{"name":"e","label":"E","program":"p","args":[],"adapter":"a",
            "profiles":[],"operations":[],"timeoutSeconds":{limit}}}]}}"#
        )
    };
    let path = directory.path().join(Engines::FILE);
    std::fs::write(&path, description(0)).expect("description");
    assert!(Engines::load(directory.path()).is_err());
    std::fs::write(&path, description(1)).expect("description");
    assert!(Engines::load(directory.path()).is_ok());
}

/// A ledger entry for an engine that is not in the run is refused; a ledger whose
/// engines all ran is accepted.
#[test]
fn a_triage_engine_with_no_run_is_refused() {
    let ledger = Triage::parse(
        br#"{"contractVersion":1,"entries":[{"engine":"e","profile":"p","classification":"engine-defect",
        "clause":"https://www.w3.org/TR/x/#y","rationale":"why","cases":[{"case":"c","difference":"d"}]}]}"#,
    )
    .expect("ledger");
    assert!(ledger.require_runs(["e", "other"]).is_ok());
    assert!(ledger.require_runs(["other"]).is_err());
}

/// Every committed engine run is fully triaged and its evidence is whole: the
/// disagreements its records show are exactly the ledger's entries for that
/// engine, each record's artifact is the digest of the difference kept in the
/// evidence, the scoreboard totals the records, and the run names the shims,
/// pins and lock that are committed.
#[test]
fn every_recorded_run_is_triaged() {
    let root = engines_root();
    let pins_bytes = std::fs::read(root.join("pins.json")).expect("pins");
    let pins = Pins::parse(&pins_bytes).expect("pins parse");
    let ledger = Triage::parse(&std::fs::read(root.join("triage.json")).expect("triage"))
        .expect("the ledger parses");
    let read = |path: PathBuf| {
        json::read_slice(&std::fs::read(path).expect("file"), json::Limits::DEFAULT).expect("json")
    };
    let text = |value: &Value, name: &str| {
        value
            .get(name)
            .and_then(Value::as_str)
            .unwrap_or_else(|| panic!("`{name}` is absent"))
            .to_owned()
    };
    let mut runs = 0;
    for entry in std::fs::read_dir(root.join("runs")).expect("runs") {
        let directory = entry.expect("entry").path();
        let name = directory
            .file_name()
            .expect("name")
            .to_string_lossy()
            .into_owned();
        let document = read(directory.join("records.json"));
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

        let evidence = read(directory.join("evidence.json"));
        let evidence = evidence.as_array().expect("an array of evidence");
        assert_eq!(
            evidence.len(),
            found.len(),
            "{name}: one difference per disagreement"
        );
        for item in evidence {
            let difference = text(item, "difference");
            let digest = hex_sha256(difference.as_bytes());
            assert_eq!(
                text(item, "digest"),
                digest,
                "{name}: the digest names the difference"
            );
            let (case, profile) = (text(item, "case"), text(item, "profile"));
            assert!(
                records.iter().any(|record| record.case == case
                    && record.profile == profile
                    && record.artifacts.contains(&format!("sha256:{digest}"))),
                "{name}: {case} under {profile} has no record carrying that difference"
            );
        }

        let scoreboard =
            std::fs::read_to_string(directory.join("scoreboard.txt")).expect("scoreboard");
        let count = |passed: bool, unsupported: bool| {
            records
                .iter()
                .filter(|record| {
                    (record.observed.kind == OutcomeKind::Unsupported) == unsupported
                        && (unsupported || record.passed == passed)
                })
                .count()
        };
        let total = format!(
            "executions 130 passed {} failed {} unsupported {}",
            count(true, false),
            count(false, false),
            count(false, true)
        );
        assert!(
            scoreboard
                .lines()
                .any(|line| line.contains(" TOTAL: ") && line.contains(&total)),
            "{name}: the scoreboard totals the records as `{total}`"
        );

        let run = read(directory.join("run.json"));
        assert_eq!(
            text(&run, "corpusSha256"),
            corpus().identity_sha256().expect("corpus digest"),
            "{name}: the run was taken against the committed corpus"
        );
        let identity = run.get("identity").expect("identity");
        assert_eq!(
            text(identity, "jenaArchiveSha256"),
            pins.jena.archive.sha256
        );
        assert_eq!(text(identity, "pinsSha256"), hex_sha256(&pins_bytes));
        assert_eq!(
            text(identity, "requirementsSha256"),
            pins.python.requirements_sha256
        );
        assert_eq!(text(identity, "jdkArchiveSha256"), pins.jdk.sha256);
        let shims = identity.get("shimSources").expect("shimSources");
        for file in ["JenaAdapter.java", "pyshacl_adapter.py"] {
            assert_eq!(
                text(shims, file),
                sha256_file(&root.join("shims").join(file)).expect("shim digest"),
                "{name}: {file} is the shim the run used"
            );
        }
        // The adapter that ran for pySHACL is the committed shim copied unchanged.
        let adapters = identity.get("adapters").expect("adapters");
        assert_eq!(
            text(adapters, "pyshacl-0.40.1"),
            text(shims, "pyshacl_adapter.py")
        );
        runs += 1;
    }
    assert_eq!(runs, 2, "the pySHACL and Jena runs are both recorded");
}

fn hex_sha256(bytes: &[u8]) -> String {
    purrdf_hash::hex::encode(&purrdf_hash::sha2::Sha256::digest(bytes))
}

/// The pySHACL adapter parses every source with RDFLib's literal normalization
/// off, so `"01"^^xsd:integer` and `"1"^^xsd:integer` stay two terms. This guards
/// the adapter's text, because running it needs the installed engine: the switch
/// is set to false, never set to true, and set before the first parse.
#[test]
fn the_pyshacl_adapter_keeps_lexical_forms_as_written() {
    let source = std::fs::read_to_string(engines_root().join("shims/pyshacl_adapter.py"))
        .expect("the adapter source");
    let switch = "rdflib.NORMALIZE_LITERALS = ";
    assert!(
        source.contains(&format!("{switch}False")),
        "the adapter must turn literal normalization off"
    );
    assert!(
        !source.contains(&format!("{switch}True")),
        "the adapter must never turn literal normalization on"
    );
    let off = source.find(&format!("{switch}False")).expect("the switch");
    let parses: Vec<usize> = source.match_indices(".parse(").map(|(at, _)| at).collect();
    assert!(!parses.is_empty(), "the adapter parses its sources");
    assert!(
        parses.iter().all(|&at| at > off),
        "every parse follows the switch"
    );
}
