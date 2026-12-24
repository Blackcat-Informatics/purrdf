// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0
//! Regrade the original UTF-8 wire images. Every peer leg is a captured
//! exchange. Native parse, serialization, query and identity run on replay.

use std::{path::Path, sync::Arc};

use purrdf::{NativeRdfFormat, SerializeGraph, parse_dataset, serialize_dataset};
use purrdf_conformance_kit::outcome::{
    AssertorDescription, Observation, OutcomeKind, Record, grade, to_earl,
};
use purrdf_core::{
    CANON_CORPUS_POLICY, CanonicalizationControl, RdfDataset, SparqlEngine, SparqlRequest,
    SparqlResult, TermValue, datasets_isomorphic, try_canonical_digest_view,
};
use purrdf_iri::vocab::earl;
use purrdf_lex::json::{self, Value, record::ToJson};
use purrdf_sparql_conformance::{
    community::earl_report,
    compare::compare_results,
    engines::{self, Triage},
};
use purrdf_sparql_eval::NativeSparqlEngine;
use purrdf_sparql_results::{
    Error, ReadReason, ReadRefusal, ReadToken, from_json, from_json_boolean,
};
use purrdf_testkit::vectors::sha256_hex;

use super::{ASSERTED_BY, read, write_artifact};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const PEERS: [&str; 4] = ["jena", "rdf4j", "comunica", "oxigraph"];
const TRIG: &str = "application/trig";
const NQUADS: &str = "application/n-quads";
const QUERIES: [&str; 6] = ["empty", "absent", "asserted", "bag", "scope", "shared"];
const CAPTURE: &str = "03e81b5473aee2d3905bcf544f1770292c73ce3f3442d83c3a0e05b3f7659d2c";

struct Wire(Value);

impl Wire {
    fn text(&self, key: &str) -> Result<&str> {
        self.0
            .get(key)
            .and_then(Value::as_str)
            .filter(|v| !v.is_empty())
            .ok_or_else(|| format!("missing wire image {key}").into())
    }

    fn dataset(&self, key: &str, media: &str) -> Result<Arc<RdfDataset>> {
        Ok(parse_dataset(self.text(key)?.as_bytes(), media, None)?)
    }

    fn answer(&self, key: &str, peer: &str, query: &str) -> Result<SparqlResult> {
        let text = self.text(&format!("{key}/{query}"))?;
        let bytes = text.as_bytes();
        Ok(match query {
            "shared" => SparqlResult::Graph(
                parse_dataset(
                    bytes,
                    if peer == "jena" {
                        "text/turtle"
                    } else {
                        "application/n-triples"
                    },
                    None,
                )?
                .into(),
            ),
            "bag" | "scope" => {
                let parsed = from_json(bytes)?;
                SparqlResult::Solutions {
                    variables: parsed.variables,
                    rows: parsed.rows,
                    aux: purrdf_core::RdfDatasetBuilder::new().freeze()?.into(),
                }
            }
            _ if peer == "rdf4j" => SparqlResult::Boolean(
                text.trim_end()
                    .strip_prefix("Answer: ")
                    .ok_or("missing RDF4J console answer")?
                    .parse()?,
            ),
            _ => SparqlResult::Boolean(from_json_boolean(bytes)?),
        })
    }

    fn expected(&self, name: &str, full: bool) -> Result<SparqlResult> {
        if name == "empty" && !full {
            return Ok(SparqlResult::Boolean(false));
        }
        self.answer("oracle", "native", name)
    }

    fn native(&self, dataset: &Arc<RdfDataset>, full: bool) -> Result<()> {
        let mut control = CanonicalizationControl::new(CANON_CORPUS_POLICY, None);
        let engine = NativeSparqlEngine::new();
        for name in QUERIES {
            let result = engine.query(
                dataset,
                SparqlRequest {
                    query: self.text(&format!("{name}.rq"))?,
                    base_iri: None,
                    substitutions: &[],
                },
            )?;
            compare_results(
                &self.expected(name, full)?,
                &result,
                name == "scope",
                &mut control,
            )?;
        }
        Ok(())
    }
}

fn same(left: &RdfDataset, right: &RdfDataset) -> Result<bool> {
    let mut control = CanonicalizationControl::new(CANON_CORPUS_POLICY, None);
    let equal = datasets_isomorphic(left, right, &mut control)?;
    if equal
        != (try_canonical_digest_view(left, &mut control)?
            == try_canonical_digest_view(right, &mut control)?)
    {
        return Err("canonical line identity disagrees with dataset isomorphism".into());
    }
    Ok(equal)
}

fn require_same(name: &str, left: &RdfDataset, right: &RdfDataset) -> Result<()> {
    if !same(left, right)? {
        return Err(format!("{name} differs from its dataset oracle").into());
    }
    Ok(())
}

const SENDER: &str = "PurRDF 3978e7b9ce6066995b48e68595675c9bd5270e83";

fn adapter(surface: &str) -> &'static str {
    match surface {
        "jena" => {
            "Jena 6.2.0 RIOT and ARQ archive SHA-256 14c12ef4aa2f0078a473be4b10b015e0e0b85e767d6867e8581679de8fec3f6e"
        }
        "rdf4j" => {
            "RDF4J 6.1.0 Console memory SDK SHA-256 e3ce9f36e512b0935618281e7a9ae1ad927aa3c064e52a08ae15638c5f67a9db"
        }
        "comunica" => {
            "Comunica query and N3 actors 5.6.1 with N3 2.13.12 npm lock SHA-256 8f0b78d65fdd4065e6fb7de2ef3cb9246544b502bb6e2ca0cabf07bbf1d30c23"
        }
        "oxigraph" => {
            "pyoxigraph 0.5.14 Store wheel SHA-256 28055a09ebdbb0b65af8c52dbf89d472cfae15336d6254004f1c4f839bb27bdb"
        }
        _ => concat!("PurRDF ", env!("CARGO_PKG_VERSION")),
    }
}

fn record(surface: &str, name: &str, outcome: OutcomeKind, message: &str) -> Record {
    let observation = |kind, text: &str| Observation {
        kind,
        reason: None,
        message: text.to_owned(),
    };
    let expected = observation(OutcomeKind::Compared, "exact");
    let observed = observation(outcome, message);
    Record {
        case: format!("http://example.org/interchange/{name}"),
        profile: "rdf12".to_owned(),
        surface: surface.to_owned(),
        passed: grade(&expected, &observed).is_ok(),
        expected,
        observed,
        artifacts: vec![
            format!("sha256:{}", sha256_hex(message.as_bytes())),
            adapter(surface).to_owned(),
        ],
    }
}

const VERSION_FORMATS: [(&str, &str); 4] = [
    ("ttl", "text/turtle"),
    ("trig", TRIG),
    ("nt", "application/n-triples"),
    ("nq", "application/n-quads"),
];

fn versions(wire: &Wire, peer: &str, records: &mut Vec<Record>) -> Result<()> {
    for (ext, media) in VERSION_FORMATS {
        let name = format!("version.{ext}");
        let raw = wire.text(&name)?;
        let ordinary = raw.split_once('\n').ok_or("missing directive")?.1;
        let oracle = parse_dataset(ordinary.as_bytes(), media, None)?;
        let key = format!("{peer}/{name}");
        if matches!(peer, "jena" | "oxigraph") && matches!(ext, "nt" | "nq") {
            records.push(record(
                peer,
                &name,
                OutcomeKind::Unsupported,
                wire.text(&format!("{key}.refused"))?,
            ));
        } else {
            let actual = parse_dataset(wire.text(&key)?.as_bytes(), media, None)?;
            require_same(&key, &oracle, &actual)?;
            records.push(record(peer, &name, OutcomeKind::Compared, "exact"));
        }
    }
    Ok(())
}

struct Exchange<'a> {
    wire: &'a Wire,
    full: Arc<RdfDataset>,
    projection: Arc<RdfDataset>,
}

impl<'a> Exchange<'a> {
    fn open(wire: &'a Wire) -> Result<Self> {
        let mut control = CanonicalizationControl::new(CANON_CORPUS_POLICY, None);
        let full = wire.dataset("scope-empty.trig", TRIG)?;
        let projection = wire.dataset("scope.trig", TRIG)?;
        for (dataset, pinned) in [
            (
                &full,
                "b6590db50cb33d0ec0633603891681f1bbbf5d47dac662cd536c7cdc5be3f4b2",
            ),
            (
                &projection,
                "04210d6ce6f27ea69260461c52da8a06598690fd7efa6b0586f6451b9b8f647f",
            ),
        ] {
            if try_canonical_digest_view(dataset.as_ref(), &mut control)?.to_hex() != pinned {
                return Err(
                    "changed nested-refinement-labelling/1 line-sequence/1 BLAKE3 identity".into(),
                );
            }
        }
        let loss = purrdf::empty_named_graphs_dropped(
            full.as_ref(),
            NativeRdfFormat::NQuads,
            SerializeGraph::Dataset,
        )?;
        if !matches!(loss.as_slice(), [TermValue::Iri(iri)] if iri == "http://example.org/empty")
            || same(&full, &projection)?
        {
            return Err("expected one empty named graph projection".into());
        }
        wire.native(&full, true)?;
        Ok(Self {
            wire,
            full,
            projection,
        })
    }

    fn controls(&self, output: &Path) -> Result<()> {
        use purrdf::{
            ParseOptions, RdfProduction, SyntaxProfile, SyntaxRefusal, parse_dataset_with,
        };
        use std::error::Error as _;

        let bytes = serialize_dataset(
            self.full.as_ref(),
            "application/n-quads",
            SerializeGraph::Dataset,
        )?;
        let nq = parse_dataset(&bytes, "application/n-quads", None)?;
        let oracle = parse_dataset(
            self.wire.text("scope.nq")?.as_bytes(),
            "application/n-quads",
            None,
        )?;
        require_same("scope.nq", &self.projection, &oracle)?;
        require_same("current N-Quads projection", &oracle, &nq)?;
        let mut projection = record(
            "native",
            "n-quads/projection",
            OutcomeKind::Compared,
            "N-Quads drops http://example.org/empty",
        );
        let loss = purrdf_core::loss::LOSS_EMPTY_NAMED_GRAPH_DROPPED;
        projection.observed.reason = Some(loss.to_owned());
        projection.expected.reason = Some(loss.to_owned());
        projection
            .artifacts
            .push(format!("response-sha256:{}", sha256_hex(&bytes)));
        grade(&projection.expected, &projection.observed)?;
        let mut controls = vec![projection];
        for (ext, media) in VERSION_FORMATS {
            let name = format!("version.{ext}");
            let raw = self.wire.text(&name)?;
            let ordinary = raw.split_once('\n').ok_or("missing directive")?.1;
            let reference = parse_dataset(ordinary.as_bytes(), media, None)?;
            let native = parse_dataset(raw.as_bytes(), media, None)?;
            require_same(&name, &reference, &native)?;
            let options = ParseOptions {
                syntax: SyntaxProfile::Rdf11,
                ..ParseOptions::default()
            };
            let Err(error) = parse_dataset_with(raw.as_bytes(), media, None, &options) else {
                return Err(format!("strict grammar accepted {name}").into());
            };
            let cause = error
                .source()
                .and_then(|err| err.downcast_ref::<SyntaxRefusal>())
                .ok_or_else(|| error.to_string())?;
            let mut refusal = record(
                "native",
                &name,
                OutcomeKind::IntendedRejection,
                &error.to_string(),
            );
            if (cause.line, cause.column) != (1, 1) {
                return Err(format!("{name} refusal missed the announcement start").into());
            }
            "rdf11".clone_into(&mut refusal.profile);
            refusal.expected.kind = OutcomeKind::IntendedRejection;
            "reject version announcement".clone_into(&mut refusal.expected.message);
            refusal.expected.reason = Some(RdfProduction::VersionDirective.code().to_owned());
            refusal.observed.reason = Some(cause.production.code().to_owned());
            grade(&refusal.expected, &refusal.observed)?;
            refusal.passed = true;
            controls.push(refusal);
        }
        for item in &mut controls {
            item.artifacts.push(format!("wire-sha256:{CAPTURE}"));
        }
        write_artifact(&output.join("projection.nq"), &bytes)?;
        write_artifact(
            &output.join("controls.json"),
            json::write_pretty(&Value::array(controls.iter().map(ToJson::to_json))).as_bytes(),
        )?;
        Ok(())
    }

    fn direction(
        &self,
        capture: &Capture,
        peer: &str,
        direction: &str,
        records: &mut Vec<Record>,
    ) -> Result<()> {
        let key = format!("{peer}/{direction}");
        let native_first = direction == "pur-first";
        let media = capture.media;
        let wire = &capture.wire;
        let full = media == TRIG && native_first;
        let source = if full {
            self.full.clone()
        } else if native_first {
            self.wire.dataset("scope.nq", media)?
        } else {
            let original = wire.dataset(&format!("{peer}/original"), media)?;
            require_same(&key, &original, &self.projection)?;
            self.wire.native(&original, false)?;
            original
        };
        let sent = wire.dataset(&format!("{key}/sent"), media)?;
        require_same(&key, &source, &sent)?;
        let emitted = serialize_dataset(source.as_ref(), media, SerializeGraph::Dataset)?;
        if emitted != wire.text(&format!("{key}/sent"))?.as_bytes() {
            return Err(
                format!("{key} captured response is stale for current {media} bytes").into(),
            );
        }
        let replayed = parse_dataset(&emitted, media, None)?;
        require_same(&key, &sent, &replayed)?;
        let returned = wire.dataset(&format!("{key}/returned"), media)?;
        require_same(&key, &returned, &self.projection)?;
        self.wire.native(&returned, false)?;
        let mut dataset_record = record(
            peer,
            &format!("{direction}/dataset"),
            if media == TRIG {
                OutcomeKind::Mismatch
            } else {
                OutcomeKind::Compared
            },
            if media == NQUADS {
                "exact"
            } else if native_first {
                "return omits explicit empty graph"
            } else {
                "initial export omits explicit empty graph"
            },
        );
        let send = format!("sent-sha256:{}", sha256_hex(&emitted));
        dataset_record.artifacts.push(send.clone());
        for file in [format!("{peer}/original"), format!("{key}/returned")] {
            if native_first && file.ends_with("/original") {
                continue;
            }
            dataset_record.artifacts.push(format!(
                "{file}-sha256:{}",
                sha256_hex(wire.text(&file)?.as_bytes())
            ));
        }
        records.push(dataset_record);
        let mut control = CanonicalizationControl::new(CANON_CORPUS_POLICY, None);
        for query in QUERIES {
            let expected = self.wire.expected(query, full)?;
            let name = format!("{direction}/{query}");
            let actual = wire.answer(&key, peer, query);
            let (kind, message) = match actual {
                Err(e)
                    if matches!(e.downcast_ref::<Error>(), Some(Error::Format(ReadRefusal {
                    reason: ReadReason::Token { kind: ReadToken::Direction, token }, ..
                })) if token == "--ltr") =>
                {
                    (OutcomeKind::Malformed, "expected ltr, received --ltr")
                }
                Err(e) => return Err(e),
                Ok(value) => {
                    if let (SparqlResult::Boolean(left), SparqlResult::Boolean(right)) =
                        (&expected, &value)
                        && left != right
                    {
                        (
                            OutcomeKind::Mismatch,
                            if *left {
                                "expected true, received false"
                            } else {
                                "expected false, received true"
                            },
                        )
                    } else {
                        compare_results(&expected, &value, query == "scope", &mut control)?;
                        (OutcomeKind::Compared, "exact")
                    }
                }
            };
            let mut result = record(peer, &name, kind, message);
            result.artifacts.push(send.clone());
            result.artifacts.push(format!(
                "response-sha256:{}",
                sha256_hex(wire.text(&format!("{key}/{query}"))?.as_bytes())
            ));
            records.push(result);
        }
        Ok(())
    }
}

struct Capture {
    media: &'static str,
    digest: &'static str,
    sender: &'static str,
    wire: Wire,
}

impl Capture {
    fn open(
        path: &Path,
        media: &'static str,
        digest: &'static str,
        sender: &'static str,
    ) -> Result<Self> {
        let bytes = read(path)?;
        if sha256_hex(&bytes) != digest {
            return Err(format!("{media} interchange wire image digest mismatch").into());
        }
        Ok(Self {
            media,
            digest,
            sender,
            wire: Wire(json::read_slice(&bytes, json::Limits::DEFAULT)?),
        })
    }
}

pub(super) fn run(directory: &Path, output: &Path) -> Result<()> {
    let trig = Capture::open(&directory.join("wire.json"), TRIG, CAPTURE, SENDER)?;
    let nq = Capture::open(
        &directory.join("n-quads.json"),
        NQUADS,
        "9698965f55e01f6aae5227f8e7ee75a3d284a2b953f297f373fe84d1d60e0e1b",
        "PurRDF binary SHA-256 da3907ee332baa90bd7fc4e5d09c1b5e88de8f0697ae216d4acb32d6606220c1",
    )?;
    let exchange = Exchange::open(&trig.wire)?;
    report(&exchange, &trig, &directory.join("triage.json"), output)?;
    exchange.controls(output)?;
    report(
        &exchange,
        &nq,
        &directory.join("n-quads-triage.json"),
        &output.join("n-quads"),
    )
}

fn report(exchange: &Exchange<'_>, capture: &Capture, ledger: &Path, output: &Path) -> Result<()> {
    let triage = Triage::parse(&read(ledger)?)?;
    triage.require_runs(PEERS)?;
    let mut records = Vec::new();
    for peer in PEERS {
        let start = records.len();
        if capture.media == TRIG {
            versions(&capture.wire, peer, &mut records)?;
        }
        for direction in ["pur-first", "peer-first"] {
            exchange.direction(capture, peer, direction, &mut records)?;
        }
        for item in &mut records[start..] {
            if capture.media == NQUADS {
                item.case = item.case.replace("/interchange/", "/interchange/n-quads/");
                item.artifacts.push(format!("inputs-sha256:{CAPTURE}"));
            }
            item.artifacts
                .push(format!("wire-sha256:{}", capture.digest));
            item.artifacts.push(capture.sender.to_owned());
        }
        triage.assign(peer, &engines::disagreements(peer, &records[start..]))?;
    }
    let shared = if capture.media == NQUADS {
        format!(", shared inputs SHA-256 {CAPTURE}")
    } else {
        String::new()
    };
    let report = earl_report(
        &records,
        "http://example.org/interchange",
        AssertorDescription::new(ASSERTED_BY, vec![earl::ASSERTOR.to_owned()], Vec::new()),
        |_, surface| {
            vec![
                (
                    purrdf_iri::vocab::rdfs::LABEL.to_owned(),
                    purrdf_conformance_kit::outcome::DescriptionTerm::Text(
                        adapter(surface).to_owned(),
                    ),
                ),
                (
                    purrdf_iri::vocab::rdfs::COMMENT.to_owned(),
                    purrdf_conformance_kit::outcome::DescriptionTerm::Text(format!(
                        "{}, wire SHA-256 {}{shared}",
                        capture.sender, capture.digest
                    )),
                ),
            ]
        },
    )?;
    let dataset = to_earl(&report)?;
    std::fs::create_dir(output)?;
    write_artifact(
        &output.join("records.json"),
        json::write_pretty(&Value::array(records.iter().map(ToJson::to_json))).as_bytes(),
    )?;
    write_artifact(
        &output.join("earl.nt"),
        &serialize_dataset(
            dataset.as_ref(),
            "application/n-triples",
            SerializeGraph::Dataset,
        )?,
    )?;
    println!(
        "{} reports {} of {} peer observations matching",
        capture.media,
        records.iter().filter(|record| record.passed).count(),
        records.len()
    );
    Ok(())
}
