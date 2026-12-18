// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use purrdf_lex::json::{self, Value};
use purrdf_shacl_conformance::{
    W3C_SUBSET_CASES, W3C_SUITE_COMMIT, W3cCase, file_iri, named, parse_entry, parse_turtle_file,
    report_grading::{grade, grade_rec_report_graph},
};
use purrdf_sparql_conformance::engines::{self, Adapter, Engine, Engines};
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

struct Fixtures<'a> {
    root: PathBuf,
    pins: BTreeMap<&'a Path, &'a str>,
}

impl<'a> Fixtures<'a> {
    fn load(workspace: &Path, freeze: &'a str) -> Result<Self, String> {
        let root = workspace.join(ROOT);
        if root.canonicalize().map_err(|error| error.to_string())? != root {
            return Err(format!(
                "the suite root {} resolves elsewhere",
                root.display()
            ));
        }
        let mut pins = BTreeMap::new();
        for line in freeze.lines() {
            let (digest, path) = line
                .split_once("  ")
                .ok_or_else(|| format!("invalid SHA-256 record in {FREEZE}: {line}"))?;
            if pins.insert(Path::new(path), digest).is_some() {
                return Err(format!("duplicate fixture pin in {FREEZE}: {path}"));
            }
        }
        Ok(Self { root, pins })
    }

    fn check(&self, path: &Path) -> Result<(), String> {
        let relative = path
            .strip_prefix(&self.root)
            .map_err(|_| format!("{} is outside {ROOT}", path.display()))?;
        let digest = self
            .pins
            .get(relative)
            .ok_or_else(|| format!("{} has no pin in {FREEZE}", relative.display()))?;
        let resolved = path
            .canonicalize()
            .map_err(|error| format!("{}: {error}", path.display()))?;
        if resolved != path {
            return Err(format!(
                "{} resolves outside its pinned location",
                path.display()
            ));
        }
        let actual = engines::sha256_file(&resolved).map_err(|error| error.to_string())?;
        if &actual != digest {
            return Err(format!(
                "{} differs from its frozen SHA-256 {digest}",
                relative.display()
            ));
        }
        Ok(())
    }

    fn case(&self, record: &CaseRecord, manifest: &Path) -> Result<W3cCase, String> {
        if record.root != ROOT
            || record.origin != "W3C data-shapes"
            || record.revision != W3C_SUITE_COMMIT
            || record.profile != PROFILE
            || record.kind != "sht:Validate"
        {
            return Err("the record does not identify a W3C SHACL 2017 validation case".to_owned());
        }
        self.check(manifest)?;
        let dataset = parse_turtle_file(manifest)?;
        let entry = named(&format!("{}/{}", file_iri(&self.root), record.id));
        let case = parse_entry(&dataset, &entry, manifest, &self.root)
            .ok_or("the pinned manifest has no such sht:Validate entry")?;
        self.check(&case.data_path)?;
        self.check(&case.shapes_path)?;
        Ok(case)
    }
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
        self.run_pinned(case, manifest)
            .unwrap_or_else(|reason| PeerOutcome {
                grade: Grade::Unattempted,
                observed: "not-run".to_owned(),
                reason,
            })
    }
}

impl Peer<'_> {
    fn run_pinned(&self, record: &CaseRecord, manifest: &Path) -> Result<PeerOutcome, String> {
        let case = self.fixtures.case(record, manifest)?;
        if !can_validate_rec(self.engine) {
            return Ok(PeerOutcome {
                grade: Grade::Inapplicable,
                observed: "not-run".to_owned(),
                reason: format!(
                    "{} does not declare validation under {PEER_PROFILE}",
                    self.engine.name
                ),
            });
        }
        let path = |path: &'_ Path| {
            path.to_str()
                .map(Value::from)
                .ok_or("a fixture path is not UTF-8")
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
        let reply = self
            .engine
            .invoke(&request)
            .map_err(|error| error.to_string())?;
        let (observed, result) = grade_reply(&case, &reply.value)?;
        let (grade, reason) = match result {
            Ok(()) => (Grade::Pass, String::new()),
            Err(reason) => (
                Grade::Fail,
                reason.replace(&file_iri(&self.fixtures.root), ROOT),
            ),
        };
        Ok(PeerOutcome {
            grade,
            observed,
            reason,
        })
    }
}

fn grade_reply(case: &W3cCase, reply: &Value) -> Result<(String, Result<(), String>), String> {
    let kind = reply
        .get("kind")
        .and_then(Value::as_str)
        .ok_or("the engine reply has no kind")?;
    let exception = reply
        .get("exception")
        .and_then(Value::as_str)
        .unwrap_or("unspecified");
    let reason = reply.get("reason").and_then(Value::as_str);
    Ok(match kind {
        "report" => {
            let conforms = reply
                .get("conforms")
                .and_then(Value::as_bool)
                .ok_or("the report reply has no conformance flag")?;
            let observed = if conforms {
                "report:conforms"
            } else {
                "report:nonconforming"
            };
            let report = reply
                .get("payload")
                .and_then(|payload| payload.get("report"))
                .and_then(Value::as_str)
                .ok_or("the report reply has no N-Triples carrier")?;
            let result = purrdf::parse_dataset(report.as_bytes(), "application/n-triples", None)
                .map_err(|error| format!("malformed report: {error}"))
                .and_then(|dataset| grade_rec_report_graph(case, &dataset, conforms));
            (observed.to_owned(), result)
        }
        "refusal" | "engine-failure" if kind == "refusal" || exception == "ValidationFailure" => {
            let observed =
                reason.map_or_else(|| "refused".to_owned(), |code| format!("refused:{code}"));
            let result = grade(
                &case.expected,
                Err(format!(
                    "validation refused: {}",
                    reason.unwrap_or(exception)
                )),
            );
            (observed, result)
        }
        "unsupported" | "timeout" | "crash" | "engine-failure" => (
            kind.to_owned(),
            Err(format!("the engine returned {kind} ({exception})")),
        ),
        _ => return Err(format!("unknown reply kind {kind}")),
    })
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
    let fixtures = Fixtures::load(&workspace, &freeze)?;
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
        write(
            &output.join(format!("{}.tsv", engine.name)),
            peer.render().as_bytes(),
        )?;
        write(
            &output.join(format!("{}-comparison.json", engine.name)),
            json::write_pretty(&comparison(&native, &peer)).as_bytes(),
        )?;
        scoreboard.push_str(&denominators(&engine.name, &peer));
    }
    if !attempted {
        return Err("no peer declared validation under the SHACL 2017 profile".to_owned());
    }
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
    ]);
    write(&output.join("native.tsv"), native.render().as_bytes())?;
    write(&output.join("scoreboard.tsv"), scoreboard.as_bytes())?;
    write(
        &output.join("run.json"),
        json::write_pretty(&metadata).as_bytes(),
    )?;
    print!("{scoreboard}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        Coverage, FREEZE, Fixtures, INVENTORY, Inventory, Path, PathBuf, SLICE, Value,
        W3C_SUBSET_CASES, cases, comparison, denominators, json, sha256_hex, verify_sources,
    };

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
            &std::fs::read_to_string(workspace.join(INVENTORY)).expect("published inventory"),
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
        assert!(error.contains("path-complex-002-shapes.ttl differs from its frozen SHA-256"));
    }

    #[test]
    fn published_peer_comparisons_account_for_the_entire_pinned_slice() {
        let workspace = workspace();
        let artifacts = workspace.join("docs/conformance-peer/shacl-rec-2017-07-20");
        let read = |path: &Path| std::fs::read_to_string(path).expect("published replay file");
        let native = Inventory::parse(&read(&artifacts.join("native.tsv"))).expect("native result");
        assert_eq!(native.coverage(), Coverage::Counted);
        assert_eq!(native.cases().count(), W3C_SUBSET_CASES);
        let current = Inventory::parse(&read(&workspace.join(INVENTORY)))
            .and_then(|inventory| inventory.export(SLICE))
            .expect("current native inventory");
        assert!(cases::compare(&current, &native).disagreements.is_empty());

        let scoreboard = read(&artifacts.join("scoreboard.tsv"));
        let metadata = json::read_slice(
            read(&artifacts.join("run.json")).as_bytes(),
            json::Limits::DEFAULT,
        )
        .expect("published replay identity");
        let freeze = read(&workspace.join(FREEZE));
        assert_eq!(
            metadata.get("freezeReceiptSha256").and_then(Value::as_str),
            Some(sha256_hex(freeze.as_bytes()).as_str())
        );
        verify_sources(
            &workspace,
            metadata
                .get("engineIdentity")
                .expect("peer engine identity"),
        )
        .expect("recorded engine identity matches the pins");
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
