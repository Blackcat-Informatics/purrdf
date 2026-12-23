// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use purrdf_lex::json::{self, Value};
use purrdf_shacl_conformance::{
    W3C_SUBSET_CASES, W3C_SUITE_COMMIT, W3cCase, file_iri, named, parse_turtle_file,
    report_grading::{RecGradingError, grade, grade_rec_report_graph, parse_rec_entry},
};
use purrdf_sparql_conformance::engines::{self, Adapter, Engine, EngineError, Engines};
use purrdf_testkit::cases::{
    self, CaseRecord, Coverage, DisagreementKind, Grade, Inventory, PeerAdapter, PeerOutcome,
};
use purrdf_testkit::vectors::sha256_hex;

use super::{read, write};

const SLICE: &str = "shacl10/w3c";
const ROOT: &str = "vectors/shacl";
const FREEZE: &str = "scripts/conformance-frozen/vectors-shacl.sha256";
const INVENTORY: &str = "docs/conformance-cases.tsv";
const PROFILE: &str = purrdf_shapes::ShaclProfile::REC_20170720.id();
const PEER_PROFILE: &str = "shacl-20170720";
const ARTIFACT_BYTES: usize = 1 << 20;

// Retain a readable prefix and the identity of the complete diagnostic.
fn retain_evidence(text: String, limit: usize) -> String {
    if text.len() <= limit {
        return text;
    }
    let prefix = &text[..text.floor_char_boundary(limit)];
    format!(
        "{prefix}… [truncated, SHA-256 {}]",
        sha256_hex(text.as_bytes())
    )
}

fn check_artifact_size(path: &Path, size: usize) -> Result<(), String> {
    if size > ARTIFACT_BYTES {
        return Err(format!(
            "{} exceeds the replay publication limit of {ARTIFACT_BYTES} bytes",
            path.display()
        ));
    }
    Ok(())
}

fn write_artifact(path: &Path, bytes: &[u8]) -> Result<(), String> {
    check_artifact_size(path, bytes.len())?;
    write(path, bytes)
}

struct Fixtures<'a> {
    root: PathBuf,
    pins: BTreeMap<&'a Path, &'a str>,
}

impl<'a> Fixtures<'a> {
    fn load(workspace: &Path, freeze: &'a str) -> Result<Self, EngineError> {
        let root = workspace.join(ROOT);
        if canonical_path(&root)? != root {
            return Err(EngineError::Pins(format!(
                "the suite root {} resolves elsewhere",
                root.display()
            )));
        }
        let mut pins = BTreeMap::new();
        for line in freeze.lines() {
            let (digest, path) = line.split_once("  ").ok_or_else(|| {
                EngineError::Pins(format!("invalid SHA-256 record in {FREEZE}: {line}"))
            })?;
            if pins.insert(Path::new(path), digest).is_some() {
                return Err(EngineError::Pins(format!(
                    "duplicate fixture pin in {FREEZE}: {path}"
                )));
            }
        }
        Ok(Self { root, pins })
    }

    fn check(&self, path: &Path) -> Result<(), EngineError> {
        let relative = path
            .strip_prefix(&self.root)
            .map_err(|_| EngineError::Pins(format!("{} is outside {ROOT}", path.display())))?;
        let digest = self.pins.get(relative).ok_or_else(|| {
            EngineError::Pins(format!("{} has no pin in {FREEZE}", relative.display()))
        })?;
        let resolved = canonical_path(path)?;
        if resolved != path {
            return Err(EngineError::Pins(format!(
                "{} resolves outside its pinned location",
                path.display()
            )));
        }
        let actual = engines::sha256_file(&resolved)?;
        if &actual != digest {
            return Err(EngineError::Digest {
                artifact: relative.display().to_string(),
                expected: (*digest).to_owned(),
                actual,
            });
        }
        Ok(())
    }

    fn case(&self, record: &CaseRecord, manifest: &Path) -> Result<W3cCase, EngineError> {
        if record.root != ROOT
            || record.origin != "W3C data-shapes"
            || record.revision != W3C_SUITE_COMMIT
            || record.profile != PROFILE
            || record.kind != "sht:Validate"
        {
            return Err(EngineError::Pins(
                "the record does not identify a W3C SHACL 2017 validation case".to_owned(),
            ));
        }
        self.check(manifest)?;
        let dataset = parse_turtle_file(manifest).map_err(EngineError::Pins)?;
        let entry = named(&format!("{}/{}", file_iri(&self.root), record.id));
        let case = parse_rec_entry(&dataset, &entry, manifest, &self.root)
            .map_err(EngineError::ShaclManifest)?;
        self.check(&case.data_path)?;
        self.check(&case.shapes_path)?;
        Ok(case)
    }
}

fn canonical_path(path: &Path) -> Result<PathBuf, EngineError> {
    path.canonicalize().map_err(|source| EngineError::Io {
        context: path.display().to_string(),
        source,
    })
}

struct Peer<'a> {
    engine: &'a Engine,
    fixtures: &'a Fixtures<'a>,
}

fn can_validate_rec(engine: &Engine) -> bool {
    engine.supports(PEER_PROFILE) && engine.performs("validation")
}

impl PeerAdapter for Peer<'_> {
    fn engine(&self) -> &str {
        &self.engine.name
    }

    fn version(&self) -> &str {
        &self.engine.label
    }

    fn run(&mut self, case: &CaseRecord, manifest: &Path) -> PeerOutcome {
        let evidence = |text| retain_evidence(text, 3072);
        let (observed, result) = match self.run_pinned(case, manifest) {
            Err(error) => {
                return PeerOutcome {
                    grade: Grade::Unattempted,
                    observed: "not-run".to_owned(),
                    reason: evidence(error.to_string()),
                };
            }
            Ok(Attempt::Inapplicable) => {
                return PeerOutcome {
                    grade: Grade::Inapplicable,
                    observed: "not-run".to_owned(),
                    reason: evidence(format!(
                        "{} does not declare validation under {PEER_PROFILE}",
                        self.engine.name
                    )),
                };
            }
            Ok(Attempt::Graded { observed, result }) => (observed, result),
        };
        let (grade, reason) = match result {
            Ok(()) => (Grade::Pass, String::new()),
            Err(error) => (
                Grade::Fail,
                error
                    .to_string()
                    .replace(&file_iri(&self.fixtures.root), ROOT),
            ),
        };
        PeerOutcome {
            grade,
            observed: evidence(observed),
            reason: evidence(reason),
        }
    }
}

enum Attempt {
    Inapplicable,
    Graded {
        observed: String,
        result: Result<(), Disagreement>,
    },
}

#[derive(Debug)]
enum Disagreement {
    Malformed(Box<purrdf::RdfDiagnostic>),
    Mismatch(RecGradingError),
    Refused(String),
    Failed { kind: String, exception: String },
}

impl std::fmt::Display for Disagreement {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Malformed(error) => write!(f, "malformed report: {error}"),
            Self::Mismatch(error) => error.fmt(f),
            Self::Refused(reason) => write!(f, "validation refused: {reason}"),
            Self::Failed { kind, exception } => {
                write!(f, "the engine returned {kind} ({exception})")
            }
        }
    }
}

impl std::error::Error for Disagreement {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Malformed(error) => Some(error.as_ref()),
            Self::Mismatch(error) => Some(error),
            _ => None,
        }
    }
}

impl Peer<'_> {
    fn run_pinned(&self, record: &CaseRecord, manifest: &Path) -> Result<Attempt, EngineError> {
        let case = self.fixtures.case(record, manifest)?;
        if !can_validate_rec(self.engine) {
            return Ok(Attempt::Inapplicable);
        }
        let path = |path: &'_ Path| {
            path.to_str()
                .map(Value::from)
                .ok_or_else(|| EngineError::Pins("a fixture path is not UTF-8".to_owned()))
        };
        let request = Value::object([
            ("kind", Value::from("validation")),
            ("profile", Value::from(PEER_PROFILE)),
            ("shapes", path(&case.shapes_path)?),
            (
                "shapes_base",
                Value::from(file_iri(&case.shapes_path).as_str()),
            ),
            (
                "data",
                Value::array([Value::object([
                    ("path", path(&case.data_path)?),
                    ("format", Value::from("turtle")),
                    ("base", Value::from(file_iri(&case.data_path).as_str())),
                ])]),
            ),
        ]);
        let reply = self.engine.invoke_bounded(&request)?;
        grade_reply(&self.engine.name, &case, &reply.value)
    }
}

fn grade_reply(engine: &str, case: &W3cCase, reply: &Value) -> Result<Attempt, EngineError> {
    let protocol = |detail: &str| EngineError::Protocol {
        engine: engine.to_owned(),
        detail: detail.to_owned(),
    };
    let kind = reply
        .get("kind")
        .and_then(Value::as_str)
        .ok_or_else(|| protocol("the engine reply has no kind"))?;
    let exception = reply
        .get("exception")
        .and_then(Value::as_str)
        .unwrap_or("unspecified");
    let reason = reply.get("reason").and_then(Value::as_str);
    let (observed, result) = match kind {
        "report" => {
            let conforms = reply
                .get("conforms")
                .and_then(Value::as_bool)
                .ok_or_else(|| protocol("the report reply has no conformance flag"))?;
            let observed = if conforms {
                "report:conforms"
            } else {
                "report:nonconforming"
            };
            let report = reply
                .get("payload")
                .and_then(|payload| payload.get("report"))
                .and_then(Value::as_str)
                .ok_or_else(|| protocol("the report reply has no N-Triples carrier"))?;
            let result = purrdf::parse_dataset(report.as_bytes(), "application/n-triples", None)
                .map_err(|error| Disagreement::Malformed(Box::new(error)))
                .and_then(|dataset| {
                    grade_rec_report_graph(case, &dataset, conforms).map_err(Disagreement::Mismatch)
                });
            (observed.to_owned(), result)
        }
        "refusal" | "engine-failure" if kind == "refusal" || exception == "ValidationFailure" => {
            let observed =
                reason.map_or_else(|| "refused".to_owned(), |code| format!("refused:{code}"));
            let result = grade(&case.expected, Err(reason.unwrap_or(exception).to_owned()))
                .map_err(Disagreement::Refused);
            (observed, result)
        }
        "unsupported" | "timeout" | "crash" | "engine-failure" => (
            kind.to_owned(),
            Err(Disagreement::Failed {
                kind: kind.to_owned(),
                exception: exception.to_owned(),
            }),
        ),
        _ => return Err(protocol(&format!("unknown reply kind {kind}"))),
    };
    Ok(Attempt::Graded { observed, result })
}

fn comparison(native: &Inventory, peer: &Inventory) -> Value {
    Value::array(
        cases::compare(native, peer)
            .disagreements
            .iter()
            .map(|item| {
                let kind = match item.kind {
                    DisagreementKind::Missing => "missing",
                    DisagreementKind::Provenance => "provenance",
                    DisagreementKind::PeerNotAttempted => "peer-not-attempted",
                    DisagreementKind::OursNotAttempted => "native-not-attempted",
                    DisagreementKind::Grade => "grade",
                };
                Value::object([
                    ("case", Value::from(item.id.as_str())),
                    ("kind", Value::from(kind)),
                    ("nativeObserved", Value::from(item.ours.0.as_str())),
                    ("nativeGrade", Value::from(item.ours.1.label())),
                    ("peerObserved", Value::from(item.peer.0.as_str())),
                    ("peerGrade", Value::from(item.peer.1.label())),
                    ("reason", Value::from(item.reason.as_str())),
                ])
            }),
    )
}

fn denominators(name: &str, inventory: &Inventory) -> String {
    let [pass, fail, xfail, xpass, skipped, unattempted, inapplicable] =
        Grade::ALL.map(|grade| inventory.cases().filter(|case| case.grade == grade).count());
    let refusals = inventory
        .cases()
        .filter(|case| case.observed.starts_with("refused"))
        .count();
    let attempted = pass + fail + xfail + xpass;
    let applicable = attempted + skipped + unattempted;
    format!(
        "{name}\t{}\t{applicable}\t{attempted}\t{pass}\t{fail}\t{xfail}\t{xpass}\t{skipped}\t{unattempted}\t{inapplicable}\t{refusals}\n",
        applicable + inapplicable
    )
}

fn verify_sources(workspace: &Path, identity: &Value) -> Result<(), String> {
    let pins = workspace.join("corpora/community/engines");
    let verify = |path: &Path, recorded: Option<&Value>| {
        let actual = engines::sha256_file(path).map_err(|error| error.to_string())?;
        if recorded.and_then(Value::as_str) != Some(actual.as_str()) {
            return Err(format!(
                "{} differs from the acquired engines' identity. Acquire the engines from this checkout.",
                path.display()
            ));
        }
        Ok(())
    };
    verify(&pins.join("pins.json"), identity.get("pinsSha256"))?;
    verify(
        &pins.join("pyshacl-requirements.lock"),
        identity.get("requirementsSha256"),
    )?;
    for shim in ["JenaAdapter.java", "pyshacl_adapter.py"] {
        verify(
            &pins.join("shims").join(shim),
            identity
                .get("shimSources")
                .and_then(|sources| sources.get(shim)),
        )?;
    }
    Ok(())
}

pub(super) fn run(workspace: &Path, engine_directory: &Path, output: &Path) -> Result<(), String> {
    let workspace = workspace
        .canonicalize()
        .map_err(|error| error.to_string())?;
    let freeze =
        String::from_utf8(read(&workspace.join(FREEZE))?).map_err(|error| error.to_string())?;
    let fixtures = Fixtures::load(&workspace, &freeze).map_err(|error| error.to_string())?;
    let native = Inventory::parse(
        &std::fs::read_to_string(workspace.join(INVENTORY)).map_err(|error| error.to_string())?,
    )
    .and_then(|inventory| inventory.export(SLICE))
    .map_err(|error| error.to_string())?;
    if native.coverage() != Coverage::Counted || native.cases().count() != W3C_SUBSET_CASES {
        return Err(format!(
            "the native inventory must cover all {W3C_SUBSET_CASES} standard cases"
        ));
    }

    let engines = Engines::load(engine_directory).map_err(|error| error.to_string())?;
    engines
        .verify(engine_directory)
        .map_err(|error| error.to_string())?;
    let identity = json::read_slice(
        &read(&engine_directory.join("identity.json"))?,
        json::Limits::DEFAULT,
    )
    .map_err(|error| error.to_string())?;
    verify_sources(&workspace, &identity)?;
    std::fs::create_dir(output).map_err(|error| format!("{}: {error}", output.display()))?;
    let mut scoreboard = String::from(
        "engine\tdiscovered\tapplicable\tattempted\tpassed\tfailed\txfail\txpass\tskipped\tunattempted\tinapplicable\trefusals\n",
    );
    scoreboard.push_str(&denominators("PurRDF", &native));
    let mut digests = BTreeMap::new();
    let mut publish = |name: String, bytes: &[u8]| {
        if digests.insert(name.clone(), sha256_hex(bytes)).is_some() {
            return Err(format!("duplicate replay artifact {name}"));
        }
        write_artifact(&output.join(name), bytes)
    };
    let mut attempted = false;
    for engine in &engines.engines {
        if engine.name.is_empty()
            || !engine
                .name
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.'))
        {
            return Err(format!("invalid engine name {:?}", engine.name));
        }
        if can_validate_rec(engine) {
            engines::probe_lexical_forms(engine, output).map_err(|error| error.to_string())?;
        }
        let mut adapter = Peer {
            engine,
            fixtures: &fixtures,
        };
        let peer =
            cases::replay(&native, &workspace, &mut adapter).map_err(|error| error.to_string())?;
        if let Some(case) = peer.cases().find(|case| case.grade == Grade::Unattempted) {
            return Err(format!(
                "{} did not attempt {}: {}",
                engine.name, case.id, case.reason
            ));
        }
        attempted |= peer.cases().any(|case| case.grade.attempted());
        publish(format!("{}.tsv", engine.name), peer.render().as_bytes())?;
        publish(
            format!("{}-comparison.json", engine.name),
            json::write_pretty(&comparison(&native, &peer)).as_bytes(),
        )?;
        scoreboard.push_str(&denominators(&engine.name, &peer));
    }
    if !attempted {
        return Err("no peer declared validation under the SHACL 2017 profile".to_owned());
    }
    publish("native.tsv".to_owned(), native.render().as_bytes())?;
    publish("scoreboard.tsv".to_owned(), scoreboard.as_bytes())?;
    let metadata = Value::object([
        ("slice", Value::from(SLICE)),
        ("upstreamRevision", Value::from(W3C_SUITE_COMMIT)),
        ("profile", Value::from(PROFILE)),
        ("engineProfile", Value::from(PEER_PROFILE)),
        ("freezeReceipt", Value::from(FREEZE)),
        (
            "freezeReceiptSha256",
            Value::from(sha256_hex(freeze.as_bytes()).as_str()),
        ),
        ("engineIdentity", identity),
        ("artifactSha256", Value::object(digests)),
    ]);
    write_artifact(
        &output.join("run.json"),
        json::write_pretty(&metadata).as_bytes(),
    )?;
    print!("{scoreboard}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        Coverage, FREEZE, Fixtures, Inventory, Path, PathBuf, SLICE, Value, W3C_SUBSET_CASES,
        comparison, denominators, json, sha256_hex,
    };

    const ARTIFACTS: &str = "docs/conformance-peer/shacl-rec-2017-07-20";

    fn workspace() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../..")
            .canonicalize()
            .expect("workspace exists")
    }

    #[test]
    fn replay_rejects_a_changed_companion_pin_even_when_the_manifest_matches() {
        let workspace = workspace();
        let freeze = std::fs::read_to_string(workspace.join(FREEZE)).expect("frozen receipt");
        let mut fixtures = Fixtures::load(&workspace, &freeze).expect("load frozen pins");
        let native = Inventory::parse(
            &std::fs::read_to_string(workspace.join(ARTIFACTS).join("native.tsv"))
                .expect("published slice"),
        )
        .expect("inventory verifies");
        let record = native
            .cases_of(SLICE)
            .find(|case| case.id == "core/path/path-complex-002")
            .expect("the case has separate data and shapes files");
        let manifest = workspace.join(&record.manifest);
        let case = fixtures
            .case(record, &manifest)
            .expect("all original pins agree");
        let companion = Path::new("core/path/path-complex-002-shapes.ttl");
        assert_eq!(case.shapes_path, fixtures.root.join(companion));
        fixtures.pins.insert(
            companion,
            "0000000000000000000000000000000000000000000000000000000000000000",
        );
        let error = fixtures
            .case(record, &manifest)
            .expect_err("check the companion's pin");
        assert!(
            matches!(error, super::EngineError::Digest { artifact, .. } if Path::new(&artifact) == companion)
        );
    }

    #[test]
    fn replay_retains_distinct_diagnostics_and_refuses_oversized_publication() {
        let retain = |text: &str| super::retain_evidence(text.to_owned(), 4);
        assert_eq!(retain("abcd"), "abcd");
        let first = retain("abcα");
        assert!(first.starts_with("abc…"));
        assert_ne!(first, retain("abcβ"));
        let path = Path::new("run.json");
        super::check_artifact_size(path, super::ARTIFACT_BYTES).unwrap();
        assert!(super::check_artifact_size(path, super::ARTIFACT_BYTES + 1).is_err());
    }

    #[test]
    fn published_peer_comparisons_account_for_the_entire_pinned_slice() {
        let workspace = workspace();
        let artifacts = workspace.join(ARTIFACTS);
        let read = |path: &Path| {
            use std::io::Read;
            let mut contents = String::new();
            std::fs::File::open(path)
                .expect("published replay file")
                .take(super::ARTIFACT_BYTES as u64 + 1)
                .read_to_string(&mut contents)
                .expect("UTF-8 replay file");
            assert!(contents.len() <= super::ARTIFACT_BYTES);
            contents
        };
        let native = Inventory::parse(&read(&artifacts.join("native.tsv"))).expect("native result");
        assert_eq!(native.coverage(), Coverage::Counted);
        assert_eq!(native.cases().count(), W3C_SUBSET_CASES);

        let scoreboard = read(&artifacts.join("scoreboard.tsv"));
        let metadata = json::read_slice(
            read(&artifacts.join("run.json")).as_bytes(),
            json::Limits::DEFAULT,
        )
        .expect("published replay identity");
        let files = [
            "jena-6.2.0-comparison.json",
            "jena-6.2.0.tsv",
            "native.tsv",
            "pyshacl-0.40.1-comparison.json",
            "pyshacl-0.40.1.tsv",
            "scoreboard.tsv",
        ];
        assert_eq!(
            artifacts.read_dir().expect("published files").count(),
            files.len() + 1
        );
        let receipt = metadata.get("artifactSha256").expect("artifact digests");
        let expected = Value::object(
            files.map(|name| (name, sha256_hex(read(&artifacts.join(name)).as_bytes()))),
        );
        assert_eq!(receipt, &expected);
        let freeze = read(&workspace.join(FREEZE));
        assert_eq!(
            metadata.get("freezeReceiptSha256").and_then(Value::as_str),
            Some(sha256_hex(freeze.as_bytes()).as_str())
        );
        // The acquisition receipt belongs to this published run. New executions
        // independently verify the checkout's current sources before launch.
        let identity = metadata
            .get("engineIdentity")
            .expect("peer engine identity");
        assert_eq!(
            sha256_hex(format!("{}\n", json::write_pretty(identity)).as_bytes()),
            "8058774fcdbe2af7ecbd2bccd91de9123fb5485a9375d50b50250c4d4c1ca0aa"
        );
        assert!(
            scoreboard
                .lines()
                .any(|line| line == denominators("PurRDF", &native).trim_end())
        );
        for name in ["jena-6.2.0", "pyshacl-0.40.1"] {
            let peer = Inventory::parse(&read(&artifacts.join(format!("{name}.tsv"))))
                .expect("peer inventory");
            assert_eq!(peer.coverage(), Coverage::Counted);
            assert_eq!(peer.cases().count(), W3C_SUBSET_CASES);
            assert!(peer.cases().all(|case| case.grade.attempted()));
            let comparison_path = artifacts.join(format!("{name}-comparison.json"));
            let recorded =
                json::read_slice(read(&comparison_path).as_bytes(), json::Limits::DEFAULT)
                    .expect("peer comparison");
            assert_eq!(recorded, comparison(&native, &peer));
            assert!(
                scoreboard
                    .lines()
                    .any(|line| line == denominators(name, &peer).trim_end())
            );
        }
    }
}
