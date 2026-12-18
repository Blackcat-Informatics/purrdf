// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The community corpus run through an independent engine.
//!
//! An engine receives execution inputs only, as one JSON request, and returns raw
//! evidence. Grading is this crate's: the same expected reports, result bags and
//! inference graphs the native routes are judged against, under one global
//! blank-node bijection. A profile the engine does not declare is recorded as
//! [`OutcomeKind::Unsupported`], never as a pass.

use std::fmt::Write as _;
use std::sync::Arc;

use purrdf_conformance_kit::outcome::{self, Observation, OutcomeKind, Record};
use purrdf_conformance_kit::report::{BlankCorrespondence, SourceRole};
use purrdf_conformance_kit::{GradeError, bag};
use purrdf_core::RdfDataset;
use purrdf_lex::json::Value;

use super::{
    Case, Corpus, Execution, ProducedReport, Selection, blank_labels, compare_produced,
    expected_observation, malformed, normalize_blank_labels, observation_of, read,
    report_difference,
};
use crate::engines::{Adapter, Declared, Endpoint};
use crate::run;

/// The normalized difference the grader found for one disagreement. The triage
/// ledger matches on its digest, and the committed run keeps the text so the
/// digest can be checked and read.
#[derive(Debug, Clone)]
pub struct Evidence {
    /// Case IRI.
    pub case: String,
    /// Catalog profile.
    pub profile: String,
    /// The SHA-256 of [`Self::difference`], also carried by the record.
    pub digest: String,
    /// The normalized difference from the reviewed expectation.
    pub difference: String,
}

fn text(value: &str) -> Value {
    Value::from(value)
}

fn pairs<const N: usize>(members: [(&str, Value); N]) -> Value {
    Value::object(members)
}

impl Corpus {
    fn source_json(&self, path: &std::path::Path, graph: Option<&str>) -> Result<Value, String> {
        let base = Self::artifact_iri(&self.relative(path)?);
        let mut members = vec![
            (
                "path",
                text(path.to_str().ok_or("a corpus path is not UTF-8")?),
            ),
            ("format", text("turtle")),
            ("base", text(&base)),
        ];
        if let Some(graph) = graph {
            members.push(("graph", text(graph)));
        }
        Ok(Value::object(members))
    }

    /// The request an engine receives for one case, and the SERVICE documents it
    /// may reach.
    fn external_request(
        &self,
        case: &Case<'_>,
        profile: &str,
    ) -> Result<(Value, Declared), String> {
        if case.case.kind == "query-evaluation" {
            let spec = self.query_case(case)?;
            let query_base = Self::artifact_iri(&self.relative(&spec.query)?);
            let mut data = spec
                .data
                .iter()
                .map(|path| self.source_json(path, None))
                .collect::<Result<Vec<_>, _>>()?;
            for (graph, path) in &spec.graph_data {
                data.push(self.source_json(path, Some(graph))?);
            }
            let services = spec
                .service_data
                .iter()
                .map(|(endpoint, path)| Ok((endpoint.clone(), self.query_document(path)?)))
                .collect::<Result<Vec<_>, String>>()?;
            let request = pairs([
                ("kind", text("query-evaluation")),
                ("profile", text(profile)),
                (
                    "query",
                    text(spec.query.to_str().ok_or("a query path is not UTF-8")?),
                ),
                ("base", text(&query_base)),
                ("data", Value::array(data)),
            ]);
            return Ok((request, services));
        }
        let shapes = case
            .case
            .shapes
            .as_deref()
            .ok_or("the shapes graph is absent")?;
        let shapes_path = self.path(case, shapes)?;
        let shapes_base = Self::artifact_iri(&self.relative(&shapes_path)?);
        let data = case
            .case
            .data
            .iter()
            .map(|input| self.source_json(&self.path(case, &input.path)?, None))
            .collect::<Result<Vec<_>, _>>()?;
        let request = pairs([
            ("kind", text(&case.case.kind)),
            ("profile", text(profile)),
            (
                "shapes",
                text(shapes_path.to_str().ok_or("a shapes path is not UTF-8")?),
            ),
            ("shapes_base", text(&shapes_base)),
            ("data", Value::array(data)),
        ]);
        Ok((request, Vec::new()))
    }

    /// Execute one case under one catalog profile through one engine.
    ///
    /// # Errors
    /// Refuses an unreadable corpus artifact or an engine that cannot be started
    /// or breaks the process protocol. An engine's own failure is a record.
    pub fn execute_external(
        &self,
        case: &Case<'_>,
        profile: &str,
        adapter: &dyn Adapter,
        control: &mut purrdf_core::CanonicalizationControl<'_>,
    ) -> Result<(Execution, Option<Evidence>), String> {
        let selection = self.select(profile)?;
        let expected = expected_observation(case.case);
        let surface = format!("engine/{}", adapter.name());
        let mut evidence = None;
        let undeclared = if !adapter.supports(profile) {
            Some(format!("the profile {profile}"))
        } else if !adapter.performs(&case.case.kind) {
            Some(format!("the operation {}", case.case.kind))
        } else {
            None
        };
        let observed = if let Some(missing) = undeclared {
            Observation {
                kind: OutcomeKind::Unsupported,
                reason: None,
                message: format!("{} does not declare {missing}", adapter.name()),
            }
        } else {
            let (mut request, services) = self.external_request(case, profile)?;
            let endpoint = Endpoint::start(services).map_err(|error| error.to_string())?;
            if let Value::Object(members) = &mut request {
                members.insert("proxy", text(&endpoint.proxy()));
            }
            let reply = adapter.invoke(&request);
            let audit = endpoint.finish().map_err(|error| error.to_string())?;
            let reply = reply.map_err(|error| error.to_string())?;
            let mut detail = None;
            let mut observed =
                self.observe_reply(case, &selection, &reply.value, control, &mut detail)?;
            if observed.kind != OutcomeKind::Compared && !audit.is_empty() {
                let _ = write!(
                    observed.message,
                    " [SERVICE requests: {}]",
                    audit.join("; ")
                );
            }
            if observed.kind != OutcomeKind::Unsupported
                && outcome::grade(&expected, &observed).is_err()
            {
                let difference = detail.unwrap_or_else(|| {
                    format!(
                        "{:?}: {}",
                        observed.kind,
                        normalize_blank_labels(&observed.message)
                    )
                });
                evidence = Some(difference);
            }
            observed
        };
        let passed = outcome::grade(&expected, &observed).is_ok();
        let evidence = evidence.map(|difference| Evidence {
            case: case.iri().to_owned(),
            profile: profile.to_owned(),
            digest: purrdf_hash::hex::encode(&purrdf_hash::sha2::Sha256::digest(
                difference.as_bytes(),
            )),
            difference,
        });
        let artifacts = evidence
            .iter()
            .map(|evidence| format!("sha256:{}", evidence.digest))
            .collect();
        let execution = Execution {
            kind: case.case.kind.clone(),
            case: case.iri().to_owned(),
            profile: profile.to_owned(),
            records: vec![Record {
                case: case.iri().to_owned(),
                profile: profile.to_owned(),
                surface,
                expected,
                observed,
                passed,
                artifacts,
            }],
        };
        Ok((execution, evidence))
    }

    fn observe_reply(
        &self,
        case: &Case<'_>,
        selection: &Selection,
        reply: &Value,
        control: &mut purrdf_core::CanonicalizationControl<'_>,
        detail: &mut Option<String>,
    ) -> Result<Observation, String> {
        let kind = reply.get("kind").and_then(Value::as_str).unwrap_or("");
        let message = || {
            let part = |name: &str| reply.get(name).and_then(Value::as_str).unwrap_or("");
            format!("{kind} {} {}", part("exception"), part("message"))
        };
        let with = |kind: OutcomeKind, reason: Option<String>, message: String| Observation {
            kind,
            reason,
            message,
        };
        Ok(match kind {
            "query-result" => self.observe_query_reply(case, reply, control, detail)?,
            "report" => self.observe_report_reply(case, selection, reply, control, detail)?,
            "inferences" => {
                // An empty string is a valid empty delta; an absent result is not.
                let parsed = match reply.get("result").and_then(Value::as_str) {
                    Some(delta) => {
                        purrdf::parse_dataset(delta.as_bytes(), "application/n-triples", None)
                            .map_err(|error| malformed(error.to_string()))
                    }
                    None => Err(malformed("the inference reply carries no string `result`")),
                };
                let produced = parsed.as_ref().ok().cloned();
                let observed = self.grade_inferences(case, parsed, control);
                // The canonical expected and produced deltas, so two different
                // wrong deltas never share one difference.
                if let (OutcomeKind::Mismatch, Some(produced)) = (observed.kind, produced) {
                    *detail = Some(format!(
                        "{}\n{}",
                        observed.message,
                        self.inference_difference(case, &produced, control)
                    ));
                }
                observed
            }
            "refusal" => with(
                OutcomeKind::IntendedRejection,
                reply
                    .get("reason")
                    .and_then(Value::as_str)
                    .map(str::to_owned),
                message(),
            ),
            // Only a declaration the engine lacks exempts a case from triage; an
            // engine that declares the profile and operation and then replies
            // `unsupported` disagrees with the reviewed expectation.
            "unsupported" => with(
                OutcomeKind::Mismatch,
                None,
                format!(
                    "the engine declared this operation and replied unsupported: {}",
                    message()
                ),
            ),
            "syntax-rejection" => with(
                OutcomeKind::Mismatch,
                None,
                format!("the engine rejected a valid query: {}", message()),
            ),
            "timeout" => with(OutcomeKind::ResourceExhausted, None, message()),
            _ => with(OutcomeKind::Crash, None, message()),
        })
    }

    /// The expected and the produced inference delta, each as canonical N-Quads;
    /// a delta that cannot be canonicalized is named as such.
    fn inference_difference(
        &self,
        case: &Case<'_>,
        produced: &RdfDataset,
        control: &mut purrdf_core::CanonicalizationControl<'_>,
    ) -> String {
        let listing =
            |dataset: &RdfDataset, control: &mut purrdf_core::CanonicalizationControl<'_>| {
                purrdf_core::try_canonicalize(dataset, control).map_or_else(
                    |error| format!("canonical form unavailable: {error}"),
                    |canonical| canonical.nquads().to_owned(),
                )
            };
        let expected = match self.inference_expected(case) {
            Ok(expected) => listing(&expected, control),
            Err(error) => format!("expected delta unavailable: {error}"),
        };
        format!(
            "expected delta, canonical:\n{expected}\nproduced delta, canonical:\n{}",
            listing(produced, control)
        )
    }

    fn observe_query_reply(
        &self,
        case: &Case<'_>,
        reply: &Value,
        control: &mut purrdf_core::CanonicalizationControl<'_>,
        detail: &mut Option<String>,
    ) -> Result<Observation, String> {
        let spec = self.query_case(case)?;
        let crate::manifest::ExpectedResult::Srj(expected_path) = &spec.expected else {
            return Err("query_case selects the native SRJ reader".to_owned());
        };
        let expected = purrdf_sparql_results::from_json(&read(expected_path)?)
            .map_err(|error| error.to_string())?;
        let text = std::fs::read_to_string(&spec.query).map_err(|error| error.to_string())?;
        let document = reply.get("result").and_then(Value::as_str).unwrap_or("");
        let produced = match purrdf_sparql_results::from_json(document.as_bytes()) {
            Ok(produced) => produced,
            Err(error) => {
                return Ok(Observation {
                    kind: OutcomeKind::Malformed,
                    reason: None,
                    message: format!("the engine's result is not SPARQL Results JSON: {error}"),
                });
            }
        };
        let ordered = run::query_eval_is_ordered(&text);
        let observation = observation_of(
            bag::compare_solutions(
                &expected.variables,
                &expected.rows,
                &produced.variables,
                &produced.rows,
                ordered,
                control,
            ),
            "complete query bag equals the reviewed expectation",
        );
        if observation.kind == OutcomeKind::Mismatch {
            // A listing that cannot be produced never replaces the established mismatch.
            let message = normalize_blank_labels(&observation.message);
            *detail = Some(
                match super::listing::rows_listing(
                    &produced.variables,
                    &produced.rows,
                    ordered,
                    control,
                ) {
                    Ok(rows) => format!("{message}\nproduced rows, canonical:\n{rows}"),
                    Err(error) => {
                        format!("{message}\nproduced rows, canonical unavailable: {error}")
                    }
                },
            );
        }
        Ok(observation)
    }

    fn observe_report_reply(
        &self,
        case: &Case<'_>,
        selection: &Selection,
        reply: &Value,
        control: &mut purrdf_core::CanonicalizationControl<'_>,
        detail: &mut Option<String>,
    ) -> Result<Observation, String> {
        let Selection::Supported(law) = selection else {
            return Err("a report reply needs a dated SHACL law".to_owned());
        };
        let expected = expected_observation(case.case);
        if expected.kind != OutcomeKind::Compared {
            return Ok(Observation {
                kind: OutcomeKind::Mismatch,
                reason: None,
                message: "the engine produced a report where the profile requires a refusal"
                    .to_owned(),
            });
        }
        let payload = reply
            .get("payload")
            .ok_or("the report reply carries no payload")?;
        let carrier = |name: &str| -> Result<Arc<RdfDataset>, GradeError> {
            let document = payload
                .get(name)
                .and_then(Value::as_str)
                .ok_or_else(|| malformed(format!("the payload has no `{name}` carrier")))?;
            purrdf::parse_dataset(document.as_bytes(), "application/n-triples", None)
                .map_err(|error| malformed(format!("{name}: {error}")))
        };
        let (shapes_dataset, _, _) = self.shapes_source(case)?;
        let graded = (|| {
            let report = carrier("report")?;
            let data = carrier("data")?;
            let shapes = carrier("shapes")?;
            let emitted = blank_labels(&report);
            let (data_labels, shape_labels) = (blank_labels(&data), blank_labels(&shapes));
            let links = payload
                .get("correspondence")
                .and_then(Value::as_array)
                .ok_or_else(|| malformed("the payload has no correspondence"))?
                .iter()
                .map(|link| {
                    let label = |name: &str| {
                        link.get(name)
                            .and_then(Value::as_str)
                            .ok_or_else(|| malformed(format!("a link has no `{name}`")))
                    };
                    let (role, labels) = match label("source_role")? {
                        "data" => (SourceRole::DataGraph, &data_labels),
                        "shapes" => (SourceRole::ShapesGraph, &shape_labels),
                        other => return Err(malformed(format!("unknown source role {other}"))),
                    };
                    Ok(BlankCorrespondence {
                        report: emitted
                            .get(label("report_label")?)
                            .cloned()
                            .ok_or_else(|| malformed("a link names an absent report blank"))?,
                        source_role: role,
                        source: labels
                            .get(label("source_label")?)
                            .cloned()
                            .ok_or_else(|| malformed("a link names an absent source blank"))?,
                    })
                })
                .collect::<Result<Vec<_>, GradeError>>()?;
            let produced = ProducedReport {
                dataset: &report,
                data: &data,
                shapes: &shapes,
                links,
            };
            let graded = compare_produced(case, *law, &shapes_dataset, &produced, control);
            if matches!(graded, Err(GradeError::Mismatch(_))) {
                *detail = Some(
                    match report_difference(case, &shapes_dataset, &produced, control) {
                        Ok(difference) => format!("mismatch\n{difference}"),
                        Err(error) => format!("mismatch\ndifference unavailable: {error}"),
                    },
                );
            }
            graded
        })();
        Ok(observation_of(
            graded,
            "the complete report equals the reviewed expectation",
        ))
    }

    /// Execute every applicable (case, profile) pair through one engine.
    ///
    /// # Errors
    /// As [`Self::cases`] and [`Self::execute_external`].
    pub fn run_external(
        &self,
        adapter: &dyn Adapter,
        control: &mut purrdf_core::CanonicalizationControl<'_>,
    ) -> Result<(super::Totals, Vec<Execution>, Vec<Evidence>), String> {
        let cases = self.cases()?;
        let mut executions = Vec::new();
        let mut evidence = Vec::new();
        for case in &cases {
            for profile in case
                .case
                .selected_profiles()
                .map_err(|error| error.to_string())?
            {
                let (execution, found) = self.execute_external(case, profile, adapter, control)?;
                executions.push(execution);
                evidence.extend(found);
            }
        }
        Ok((
            super::Totals::of(cases.len(), &executions),
            executions,
            evidence,
        ))
    }
}
