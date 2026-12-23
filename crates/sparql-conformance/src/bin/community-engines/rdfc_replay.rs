// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Replay the W3C canonicalization inputs independently of PurRDF's parser.

use std::num::NonZeroU64;
use std::path::Path;

use purrdf_lex::json::Value;
use purrdf_sparql_conformance::engines::{Engine, EngineError};
use purrdf_testkit::cases::{self, CaseRecord, Grade, PeerAdapter, PeerOutcome};
use purrdf_testkit::vectors::sha256_hex;

use super::{canonical_path, io_at, native_slice, read, retain_evidence, write_artifact};

const SLICE: &str = "rdfc10/w3c";
const ROOT: &str = "crates/rdf/tests/fixtures/rdfc";
const VERSION: &str = "5.0.0";
const REVISION: &str = "5ffaaa13c0e19a2a2f9e60d0ecd9efaf3edab633";
const PROFILE: &str = "REC-rdf-canon-20240521";

struct Peer<'a> {
    engine: Engine,
    fixtures: &'a Path,
    output: &'a Path,
}

fn observation(output: Option<&[u8]>) -> String {
    output.map_or_else(
        || "refused:budget".to_owned(),
        |bytes| format!("canonicalized:sha256:{}", sha256_hex(bytes)),
    )
}

// The W3C manifest assigns the poison input and the alternate hash to
// specific cases. Totals alone cannot detect a change of assignment.
fn validate(case: &CaseRecord) -> Result<(), String> {
    let kind = match case.id.as_str() {
        "test074" => "negative-poison",
        "test075" => "eval-sha384",
        _ => "eval-sha256",
    };
    if !case.id.strip_prefix("test").is_some_and(|digits| {
        digits.len() == 3 && digits.bytes().all(|digit| digit.is_ascii_digit())
    }) || case.grade != Grade::Pass
        || case.root != ROOT
        || case.origin != "W3C rdf-canon"
        || case.revision != REVISION
        || case.profile != PROFILE
        || case.kind != kind
        || case.manifest != format!("{ROOT}/{}-in.nq", case.id)
    {
        return Err(format!(
            "invalid native canonicalization record {}",
            case.id
        ));
    }
    Ok(())
}

impl<'a> Peer<'a> {
    fn open(
        workspace: &Path,
        directory: &Path,
        fixtures: &'a Path,
        output: &'a Path,
    ) -> Result<Self, String> {
        let pins = workspace.join("corpora/community/engines");
        for name in ["package.json", "package-lock.json"] {
            if read(&pins.join("rdfc-adapter").join(name))? != read(&directory.join(name))? {
                return Err(format!("peer installation differs from pinned {name}"));
            }
        }
        let adapter = pins.join("shims/rdfc_adapter.cjs");
        let path = |file: &Path| {
            file.to_str()
                .map(str::to_owned)
                .ok_or_else(|| format!("peer path must be UTF-8: {}", file.display()))
        };
        let engine = Engine {
            name: "rdf-canonize".to_owned(),
            label: VERSION.to_owned(),
            program: "node".into(),
            args: vec![path(&adapter)?, path(directory)?],
            adapter,
            profiles: vec!["RDFC-1.0".to_owned()],
            operations: vec!["canonicalize".to_owned()],
            timeout_seconds: NonZeroU64::new(60).expect("positive timeout"),
        };
        Ok(Self {
            engine,
            fixtures,
            output,
        })
    }

    fn observe(&self, case: &CaseRecord, manifest: &Path) -> Result<PeerOutcome, EngineError> {
        if manifest != self.fixtures.join(format!("{}-in.nq", case.id)) {
            return Err(EngineError::Pins(format!(
                "fixture {} resolves elsewhere",
                case.id
            )));
        }
        let filename = format!("{}-rdfc10.nq", case.id);
        let golden = self.fixtures.join(&filename);
        let expected = if case.kind == "negative-poison" {
            if golden
                .try_exists()
                .map_err(|source| io_at(&golden, source))?
            {
                return Err(EngineError::Pins(format!(
                    "negative input has an unexpected {filename}"
                )));
            }
            None
        } else {
            if canonical_path(&golden)? != golden {
                return Err(EngineError::Pins(format!("{filename} resolves elsewhere")));
            }
            Some(std::fs::read(&golden).map_err(|source| io_at(&golden, source))?)
        };
        let reference = observation(expected.as_deref());
        if case.observed != reference {
            return Err(EngineError::Pins(format!(
                "native outcome differs from the W3C expectation for {}",
                case.id
            )));
        }
        let hash = match case.kind.as_str() {
            "eval-sha256" | "negative-poison" => "sha256",
            "eval-sha384" => "sha384",
            kind => {
                return Err(EngineError::Pins(format!(
                    "unexpected canonicalization case type {kind}"
                )));
            }
        };
        let input = std::fs::read_to_string(manifest).map_err(|source| io_at(manifest, source))?;
        let actual = sha256_hex(input.as_bytes());
        if actual != case.digest {
            return Err(EngineError::Digest {
                artifact: case.manifest.clone(),
                expected: case.digest.clone(),
                actual,
            });
        }
        let request = Value::object([
            ("input", Value::from(input.as_str())),
            ("hash", Value::from(hash)),
        ]);
        let reply = self.engine.invoke_bounded(&request)?;
        grade_reply(
            &reply.value,
            expected.as_deref(),
            &self.output.join(filename),
        )
    }
}

fn grade_reply(
    reply: &Value,
    expected: Option<&[u8]>,
    output: &Path,
) -> Result<PeerOutcome, EngineError> {
    let field = |name: &str| reply.get(name).and_then(Value::as_str);
    let protocol = |detail| EngineError::Protocol {
        engine: "rdf-canonize".to_owned(),
        detail,
    };
    if let Some(kind @ ("crash" | "timeout" | "engine-failure")) = field("kind") {
        return Ok(PeerOutcome {
            observed: kind.to_owned(),
            grade: Grade::Fail,
            reason: retain_evidence(field("message").unwrap_or(kind).to_owned(), 3072),
        });
    }
    if field("version") != Some(VERSION) {
        return Err(protocol(format!(
            "expected version {VERSION}, received {}",
            field("version").unwrap_or("no version")
        )));
    }
    let actual = match field("kind") {
        Some("budget") => None,
        Some("canonicalized") => {
            let bytes = field("output")
                .ok_or_else(|| protocol("missing canonical N-Quads".to_owned()))?
                .as_bytes();
            write_artifact(output, bytes)?;
            Some(bytes)
        }
        _ => {
            return Err(protocol(format!(
                "unexpected peer reply: {}",
                field("kind").unwrap_or("missing kind")
            )));
        }
    };
    let observed = observation(actual);
    let matches = actual == expected;
    Ok(PeerOutcome {
        observed,
        grade: if matches { Grade::Pass } else { Grade::Fail },
        reason: if matches {
            String::new()
        } else {
            format!("expected {}", observation(expected))
        },
    })
}

impl PeerAdapter for Peer<'_> {
    fn engine(&self) -> &str {
        &self.engine.name
    }

    fn version(&self) -> &str {
        VERSION
    }

    fn run(&mut self, case: &CaseRecord, manifest: &Path) -> PeerOutcome {
        self.observe(case, manifest)
            .unwrap_or_else(|error| PeerOutcome {
                observed: "not-run".to_owned(),
                grade: Grade::Unattempted,
                reason: retain_evidence(error.to_string(), 3072),
            })
    }
}

pub(super) fn run(workspace: &Path, directory: &Path, output: &Path) -> Result<(), String> {
    let workspace = canonical_path(workspace).map_err(|error| error.to_string())?;
    let fixtures = workspace.join(ROOT);
    if canonical_path(&fixtures).map_err(|error| error.to_string())? != fixtures {
        return Err(format!("{ROOT} resolves elsewhere"));
    }
    let native = native_slice(&workspace, SLICE)?;
    // The matrix counts groups. Check the input count and provenance here.
    let mut counts = [0; 3];
    for case in native.cases() {
        validate(case)?;
        match case.kind.as_str() {
            "eval-sha256" => counts[0] += 1,
            "eval-sha384" => counts[1] += 1,
            "negative-poison" => counts[2] += 1,
            other => return Err(format!("unexpected RDFC case type {other}")),
        }
    }
    if counts != [63, 1, 1] {
        return Err(format!(
            "expected 63 SHA-256, one SHA-384 and one negative case, got {counts:?}"
        ));
    }
    let mut peer = Peer::open(&workspace, directory, &fixtures, output)?;
    std::fs::create_dir(output).map_err(|error| format!("{}: {error}", output.display()))?;
    let results =
        cases::replay(&native, &workspace, &mut peer).map_err(|error| error.to_string())?;
    write_artifact(
        &output.join("rdf-canonize.tsv"),
        results.render().as_bytes(),
    )
    .map_err(|error| error.to_string())?;
    let comparison = cases::compare(&native, &results);
    if !comparison.disagreements.is_empty() {
        return Err(format!(
            "{} RDFC disagreements in {}",
            comparison.disagreements.len(),
            output.display()
        ));
    }
    println!("RDFC-1.0: 64 byte-identical canonical outputs and one matching work refusal");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{Grade, Path, VERSION, Value, grade_reply};

    #[test]
    fn only_a_pinned_iteration_refusal_satisfies_the_poison_case() {
        let output = Path::new("no-output-for-a-refusal");
        let reply = |kind: &str, version: &str| {
            Value::object([
                ("kind", Value::from(kind)),
                ("version", Value::from(version)),
            ])
        };
        let refusal = reply("budget", VERSION);
        assert_eq!(
            grade_reply(&refusal, None, output).unwrap().grade,
            Grade::Pass
        );
        assert_eq!(
            grade_reply(&refusal, Some(b""), output).unwrap().grade,
            Grade::Fail
        );
        assert!(grade_reply(&reply("budget", "unknown"), None, output).is_err());
        for kind in ["crash", "timeout", "engine-failure"] {
            let failure = grade_reply(&reply(kind, VERSION), None, output).unwrap();
            assert_eq!(failure.grade, Grade::Fail);
            assert_eq!(failure.observed, kind);
        }
    }
}
