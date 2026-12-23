// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! **The one `sht:Validate` grader** shared by the W3C SHACL 1.0 and SHACL 1.2
//! harnesses.
//!
//! Both suites spell a validation case the same way — an `mf:action` naming a
//! shapes graph and a data graph, and an `mf:result` that is either an expected
//! `sh:ValidationReport` or `sht:Failure` — so both are graded by this one
//! function. Two harnesses carrying two copies of the comparison would be free
//! to drift into two different meanings of "agrees with the manifest".
//!
//! ## Comparison contract
//!
//! The expected report is compared on the tuple
//! `(focusNode, resultPath, value, sourceConstraintComponent, severity,
//! sourceShape)` as a MULTISET, plus `sh:conforms`; see [`super::norm`] for the blank-node
//! normalization and the harness module docs for what is deliberately not
//! compared. `sht:Failure` means the input must be REJECTED: any `Err` from
//! loading or validation passes, a successful validation fails.
//!
//! Four parts of the expected report are more than a comparison:
//!
//! * its `sh:conformanceDisallows` values are the VALIDATION PARAMETER the case
//!   runs under ("the test framework needs to use the values of
//!   sh:conformanceDisallows from the mf:result", W3C
//!   `core/validation-reports/conformance-disallows-001`), so the case is
//!   validated with exactly that set, and the report must echo it back; and
//! * every `sh:resultMessage` it mentions must be carried by a produced result
//!   with the same tuple ("the test harness needs to preserve all
//!   sh:resultMessage triples that are mentioned in the 'expected' results
//!   graph", W3C `core/misc/message-001`). The comparison is EXACT: the produced
//!   result's message set — each literal with its language tag, direction and
//!   datatype — must equal the expected set. A result the expected report states
//!   no message for is not graded on messages; and
//! * every SHACL-SPARQL result annotation it mentions — a predicate of an
//!   expected result outside `rdf:type` and the SHACL namespaces — must be
//!   carried the same way: the produced result with the same tuple has EXACTLY
//!   the expected `(property, value)` set (SHACL 1.2 SPARQL Extensions,
//!   "Annotation Properties"); and
//! * every `sh:detail` it states is graded as a recursive multiset — see below.
//!
//! ## `sh:detail`
//!
//! SHACL 1.2 Core §6.7.2.6 makes nested results optional and
//! processor-dependent: "The property sh:detail may link a (parent) result with
//! one or more SHACL instances of sh:AbstractResult that can provide further
//! details about the cause of the (parent) result. Depending on the capabilities
//! of the SHACL processor, this may for example include violations of
//! constraints that have been evaluated as part of conformance checking via
//! sh:node." §6.6 says the same of conformance checking's own results, which
//! "typically do not end up in the same validation report (except perhaps as
//! values of sh:detail)".
//!
//! So the rule is exactly this:
//!
//! * an expected result that STATES `sh:detail` claims a distinct produced
//!   result with the same tuple whose details are EXACTLY the stated ones, as a
//!   multiset of the same tuple, recursively (each stated detail that itself
//!   states details is graded the same way). A missing, extra or different
//!   detail fails;
//! * an expected result that states NO `sh:detail` does not grade the produced
//!   result's details: "may", "depending on the capabilities of the SHACL
//!   processor" — a processor that carries details the approved report does not
//!   spell is conforming, and one that carries none is too.
//!
//! The claim is a maximum bipartite matching rather than a first-fit, so two
//! expected results with the same tuple cannot fail by claiming each other's
//! produced result.
//!
//! Every function here returns a verdict; none asserts one. The harness decides
//! what a verdict means against its ledger.

use std::fs;
use std::sync::Arc;

use purrdf_shapes::engine::ValidationOptions;
use purrdf_shapes::model::sh;
use purrdf_shapes::report::{
    CompleteValidationError, ConformanceDisallows, ValidationReport, ValidationResult,
};

use std::collections::BTreeSet;

use purrdf_shapes::term::Term;

use super::{Expected, ExpectedResult, Multiset, Tuple, W3cCase, file_iri, norm};

/// Failure to prepare a Recommendation expectation or grade a peer graph.
#[derive(Debug)]
pub enum RecGradingError {
    /// An invalid manifest, malformed report or difference from the expectation.
    Diagnostic(String),
    /// The original SHACL path parser failure, including native resource refusals.
    Path(Box<purrdf_shapes::ShapesError>),
    /// The strict RDF collection walk stopped at a malformed path cell.
    List(purrdf_core::collections::ListFault<purrdf_core::TermId>),
    /// The peer report exceeds the runner's path expansion allowance.
    PathLimit {
        /// Maximum occurrences of path terms and alternative list heads.
        terms: usize,
        /// Maximum cumulative bytes of IRI strings and blank node labels.
        bytes: usize,
    },
}

impl std::fmt::Display for RecGradingError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Diagnostic(reason) => f.write_str(reason),
            Self::Path(error) => error.fmt(f),
            Self::List(fault) => write!(
                f,
                "invalid result path list after {} members ({:?})",
                fault.members, fault.kind
            ),
            Self::PathLimit { terms, bytes } => write!(
                f,
                "peer result path expansion exceeds {terms} term occurrences or {bytes} label bytes"
            ),
        }
    }
}

impl std::error::Error for RecGradingError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Path(error) => Some(error.as_ref()),
            Self::Diagnostic(_) | Self::List(_) | Self::PathLimit { .. } => None,
        }
    }
}

type ValidationAttempt = Result<ValidationReport, CompleteValidationError>;

/// Read both graphs and the requested options before grading any refusal.
/// The outer error belongs to the fixture. Only the inner result comes
/// from SHACL admission or execution.
fn attempt_validation(tc: &W3cCase) -> Result<ValidationAttempt, String> {
    let shapes_text = fs::read_to_string(&tc.shapes_path)
        .map_err(|e| format!("cannot read shapes {}: {e}", tc.shapes_path.display()))?;
    let purrdf_shapes::text_ingest::TurtleDocument {
        dataset: shapes_dataset,
        prefixes: doc_prefixes,
        ..
    } = purrdf_shapes::text_ingest::parse_turtle_document(
        &shapes_text,
        Some(&file_iri(&tc.shapes_path)),
    )
    .map_err(|errors| {
        format!(
            "shapes graph parse error: {}",
            errors
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("; ")
        )
    })?;
    let data = if tc.data_path == tc.shapes_path {
        None
    } else {
        Some(
            super::parse_turtle_file(&tc.data_path)
                .map_err(|e| format!("data graph parse error: {e}"))?,
        )
    };
    let disallows = (!tc.conformance_disallows.is_empty())
        .then(|| ConformanceDisallows::from_iris(&tc.conformance_disallows))
        .transpose()
        .map_err(|e| format!("the expected report's sh:conformanceDisallows: {e}"))?;
    let shapes = if tc.profile == purrdf_shapes::profile::ShaclProfile::LEGACY {
        purrdf_shapes::shapes::from_dataset_with_base(
            &shapes_dataset,
            None,
            &doc_prefixes,
            None,
            tc.shapes_graph_iri.clone(),
            &purrdf_shapes::ShapesImports::new(),
        )
        .map_err(CompleteValidationError::Shapes)
    } else {
        purrdf_shapes::shapes::from_dataset_with_options(
            &shapes_dataset,
            None,
            &doc_prefixes,
            None,
            tc.shapes_graph_iri.clone(),
            &purrdf_shapes::ShapesImports::new(),
            &ValidationOptions::default().with_profile(tc.profile),
        )
    };
    Ok(shapes.and_then(|mut shapes| {
        if let Some(disallows) = disallows {
            shapes.set_validation_options(
                ValidationOptions::default()
                    .with_profile(tc.profile)
                    .with_conformance_disallows(disallows),
            );
        }
        purrdf_shapes::engine::validate_dataset_with_shapes_graph(
            data.as_deref().unwrap_or(&shapes_dataset),
            &shapes,
            tc.shapes_graph_iri.as_deref(),
        )
        .map_err(CompleteValidationError::Shapes)
    }))
}

/// Load both graphs and validate the data.
///
/// # Errors
/// Returns the fixture or validation diagnostic on failure.
pub fn validate_case(tc: &W3cCase) -> Result<ValidationReport, String> {
    attempt_validation(tc)?.map_err(|e| format!("validation error: {e}"))
}

fn is_refusal(mut error: &CompleteValidationError) -> bool {
    while let CompleteValidationError::RuleExecution { cause, .. } = error {
        error = cause;
    }
    match error {
        CompleteValidationError::Shapes(cause) => {
            cause.failure_class() != purrdf_shapes::FailureClass::Processor
        }
        CompleteValidationError::Admission(_) | CompleteValidationError::Semantic(_) => true,
        _ => false,
    }
}

/// The two report checks beyond the tuple multiset (see the module docs): the
/// requested conformance-disallow set is echoed, and every expected message is
/// carried.
fn grade_report_details(tc: &W3cCase, report: &ValidationReport) -> Result<(), String> {
    if !tc.conformance_disallows.is_empty() {
        let dataset = report
            .to_dataset()
            .map_err(|error| format!("report graph emission failed: {error}"))?;
        let echoed = purrdf_shapes::report::conformance_disallows_from_dataset(&dataset)
            .map_err(|e| format!("the report's own sh:conformanceDisallows: {e}"))?;
        let requested = ConformanceDisallows::from_iris(&tc.conformance_disallows)
            .map_err(|e| format!("the expected report's sh:conformanceDisallows: {e}"))?;
        if echoed != requested {
            return Err(format!(
                "the report echoes sh:conformanceDisallows {:?}, not the requested {:?}",
                echoed.iris(),
                requested.iris()
            ));
        }
    }
    // Each expected result that states messages claims one produced result with
    // the same tuple whose message set is EXACTLY the expected set; a claimed
    // result is not claimed twice, so two expected results need two produced ones.
    let carried = report
        .results
        .iter()
        .map(|r| {
            (
                result_tuple(r),
                r.messages
                    .iter()
                    .map(|m| super::message_key(&Term::Literal(m.clone())))
                    .collect(),
            )
        })
        .collect();
    grade_messages(&tc.expected_messages, carried)?;
    // The same claim for result annotations.
    let mut unclaimed: Vec<(Tuple, BTreeSet<(String, String)>)> = report
        .results
        .iter()
        .map(|r| {
            (
                result_tuple(r),
                r.annotations
                    .iter()
                    .map(|(property, value)| (format!("<{}>", property.as_str()), norm(value)))
                    .collect(),
            )
        })
        .collect();
    for (tuple, annotations) in &tc.expected_annotations {
        let Some(position) = unclaimed
            .iter()
            .position(|(produced, carried)| produced == tuple && carried == annotations)
        else {
            return Err(format!(
                "no produced result {tuple:?} carries exactly the expected result annotations \
                 {annotations:?}"
            ));
        };
        unclaimed.swap_remove(position);
    }
    grade_details(&tc.expected_details, &report.results)
}

fn grade_messages(
    expected: &[(Tuple, BTreeSet<String>)],
    mut unclaimed: Vec<(Tuple, BTreeSet<String>)>,
) -> Result<(), String> {
    for (tuple, messages) in expected {
        let Some(position) = unclaimed
            .iter()
            .position(|(produced, carried)| produced == tuple && carried == messages)
        else {
            let produced: Vec<&BTreeSet<String>> = unclaimed
                .iter()
                .filter(|(produced, _)| produced == tuple)
                .map(|(_, carried)| carried)
                .collect();
            return Err(format!(
                "no produced result {tuple:?} carries exactly the expected sh:resultMessage \
                 set {messages:?}; the results with that tuple carry {produced:?}"
            ));
        };
        unclaimed.swap_remove(position);
    }
    Ok(())
}

/// Read a validation case for peer replay, retaining the structure of each
/// expected result path independently of the manifest's blank node labels.
///
/// # Errors
/// Returns a diagnostic for a non-validation entry or an invalid path.
///
/// # Panics
/// Requires a well-formed frozen manifest as in [`super::parse_entry`].
pub fn parse_rec_entry(
    graph: &Arc<purrdf_rdf::RdfDataset>,
    entry: &Term,
    manifest: &std::path::Path,
    root: &std::path::Path,
) -> Result<W3cCase, RecGradingError> {
    let mut case = super::parse_entry(graph, entry, manifest, root).ok_or_else(|| {
        RecGradingError::Diagnostic("the pinned manifest has no such sht:Validate entry".to_owned())
    })?;
    if let Expected::Report { results, .. } = &mut case.expected {
        let report = super::object(graph, entry, super::mf::RESULT).ok_or_else(|| {
            RecGradingError::Diagnostic("validation entry lacks an expected report".to_owned())
        })?;
        (*results, case.expected_messages) = rec_results(graph, &report)?;
    }
    Ok(case)
}

type ResultMessages = Vec<(Tuple, BTreeSet<String>)>;

/// SHACL 2017 §2.3.1 maps a sequence or alternative to the first member
/// and the path of the remaining list. Preserve explicit left grouping.
fn mapped_path(mut path: purrdf_shapes::shapes::Path) -> String {
    use purrdf_shapes::shapes::Path;
    fn group(parts: &mut Vec<Path>, join: fn(Vec<Path>) -> Path) -> &mut Vec<Path> {
        while parts.len() > 2 {
            let tail = parts.split_off(parts.len() - 2);
            parts.push(join(tail));
        }
        parts
    }

    let mut pending = vec![&mut path];
    while let Some(node) = pending.pop() {
        match node {
            Path::Predicate(_) => {}
            Path::Inverse(child)
            | Path::ZeroOrMore(child)
            | Path::OneOrMore(child)
            | Path::ZeroOrOne(child) => pending.push(child),
            Path::Sequence(parts) => pending.extend(group(parts, Path::Sequence)),
            Path::Alternative(parts) => pending.extend(group(parts, Path::Alternative)),
        }
    }
    purrdf_shapes::path::path_to_sparql(&path)
}

/// Compare paths in their own result tuples, including when two results
/// differ only by path and only one of them requires a specific message.
fn rec_results(
    graph: &Arc<purrdf_rdf::RdfDataset>,
    report: &Term,
) -> Result<(Multiset, ResultMessages), RecGradingError> {
    let mut counts = Multiset::new();
    let mut messages = Vec::new();
    for result in super::objects(graph, report, sh::RESULT) {
        let mut tuple = super::expected_tuple(graph, &result);
        if let Some(path) = super::object(graph, &result, sh::RESULT_PATH) {
            let parsed = purrdf_shapes::shapes::parse_rec_path(graph, &path)
                .map_err(|error| RecGradingError::Path(Box::new(error)))?;
            tuple.1 = Some(mapped_path(parsed));
        }
        let carried = super::result_messages(graph, &result);
        if !carried.is_empty() {
            messages.push((tuple.clone(), carried));
        }
        *counts.entry(tuple).or_default() += 1;
    }
    Ok((counts, messages))
}

/// Grade a serialized report against a case from [`parse_rec_entry`].
///
/// Compare conformance, result tuples and any messages required by the manifest
/// using the same rules as the native harness. The graph must agree with the
/// caller's separately reported conformance flag.
///
/// # Errors
/// Refuses a malformed report, a mismatch, or a manifest requiring report
/// annotations, nested details or conformance-disallow parameters.
/// Refuses expansion beyond 4096 path term occurrences or 1 MiB of path
/// labels across the report. Each use of a shared path counts separately.
pub fn grade_rec_report_graph(
    case: &W3cCase,
    report: &Arc<purrdf_rdf::RdfDataset>,
    observed_conforms: bool,
) -> Result<(), RecGradingError> {
    if !case.conformance_disallows.is_empty()
        || !case.expected_annotations.is_empty()
        || !case.expected_details.is_empty()
    {
        return Err(RecGradingError::Diagnostic(
            "the manifest requires report fields outside this grader's profile".to_owned(),
        ));
    }
    let (root, conforms) = super::report_graph_root(report).map_err(RecGradingError::Diagnostic)?;
    if conforms != observed_conforms {
        return Err(RecGradingError::Diagnostic(
            "the report graph and the reply disagree on conformance".to_owned(),
        ));
    }
    PathAllowance::PEER.admit(report, &root)?;
    check_rec_result_fields(report, &root).map_err(RecGradingError::Diagnostic)?;
    let (results, carried) = rec_results(report, &root)?;
    grade(&case.expected, Ok((conforms, results))).map_err(RecGradingError::Diagnostic)?;
    grade_messages(&case.expected_messages, carried).map_err(RecGradingError::Diagnostic)
}

/// Bound expansion in ID space before the parser builds any owned paths.
/// A shared subpath costs its full expansion on every incoming edge.
#[derive(Clone, Copy)]
struct PathAllowance {
    terms: usize,
    bytes: usize,
}

impl PathAllowance {
    const PEER: Self = Self {
        terms: 4096,
        bytes: 1 << 20,
    };

    fn admit(self, graph: &purrdf_rdf::RdfDataset, root: &Term) -> Result<(), RecGradingError> {
        use purrdf_core::collections::SoleObject;
        use purrdf_core::{DatasetView as _, GraphMatch, TermRef};
        use purrdf_shapes::model::rdf;

        let root = purrdf_shapes::data::resolve_id(graph, root).ok_or_else(|| {
            RecGradingError::Diagnostic("unresolved validation report".to_owned())
        })?;
        let (Some(result), Some(path)) = (
            graph.term_id_by_iri(sh::RESULT),
            graph.term_id_by_iri(sh::RESULT_PATH),
        ) else {
            return Ok(());
        };
        let first = graph.term_id_by_iri(rdf::FIRST);
        let alternative = graph.term_id_by_iri(sh::ALTERNATIVE_PATH);
        let mut remaining = self;
        let mut pending = Vec::new();
        let mut schedule = |pending: &mut Vec<_>, id, list| {
            let (bytes, expand) = match graph.resolve(id) {
                TermRef::Iri(iri) => (iri.len(), list),
                TermRef::Blank { label, .. } => (label.len(), true),
                _ => {
                    return Err(RecGradingError::Diagnostic(
                        "a result path must be an IRI or blank node".to_owned(),
                    ));
                }
            };
            if remaining.terms == 0 || remaining.bytes < bytes {
                return Err(RecGradingError::PathLimit {
                    terms: self.terms,
                    bytes: self.bytes,
                });
            }
            remaining.terms -= 1;
            remaining.bytes -= bytes;
            if expand {
                pending.push((id, list));
            }
            Ok(())
        };

        for id in graph.objects(root, result, GraphMatch::Any) {
            match graph.sole_object(id, Some(path), GraphMatch::Any) {
                SoleObject::None => continue,
                SoleObject::Many => {
                    return Err(RecGradingError::Diagnostic(format!(
                        "a validation result may carry at most one <{}>",
                        sh::RESULT_PATH
                    )));
                }
                SoleObject::One(id) => schedule(&mut pending, id, false)?,
            }
            while let Some((node, list)) = pending.pop() {
                let head = graph.sole_object(node, first, GraphMatch::Any);
                if list || head != SoleObject::None {
                    for member in purrdf_shapes::constraints::walk_shacl_list(graph, node) {
                        let member = member.map_err(RecGradingError::List)?;
                        schedule(&mut pending, member, false)?;
                    }
                } else {
                    let mut edges =
                        graph.quads_for_pattern(Some(node), None, None, GraphMatch::Any);
                    let Some(edge) = edges.next() else {
                        // The path parser diagnoses an undefined blank node.
                        continue;
                    };
                    if edges.any(|other| (other.p, other.o) != (edge.p, edge.o)) {
                        return Err(RecGradingError::Diagnostic(
                            "a non-list path node must carry one distinct statement".to_owned(),
                        ));
                    }
                    schedule(&mut pending, edge.o, Some(edge.p) == alternative)?;
                }
            }
        }
        Ok(())
    }
}

/// Check the single-valued fields of SHACL Recommendation §3.6.2 before
/// the manifest tuple reducer supplies a default or selects one object.
fn check_rec_result_fields(report: &purrdf_rdf::RdfDataset, root: &Term) -> Result<(), String> {
    for result in super::objects(report, root, sh::RESULT) {
        if !purrdf_shapes::shapes::is_asserted_instance(report, &result, sh::VALIDATION_RESULT) {
            return Err("sh:result must be a SHACL instance of sh:ValidationResult".to_owned());
        }
        if super::objects(report, &result, sh::FOCUS_NODE).len() != 1 {
            return Err(format!(
                "a validation result must carry exactly one <{}>",
                sh::FOCUS_NODE
            ));
        }
        for predicate in [sh::SOURCE_CONSTRAINT_COMPONENT, sh::RESULT_SEVERITY] {
            if !matches!(
                super::objects(report, &result, predicate).as_slice(),
                [Term::NamedNode(_)]
            ) {
                return Err(format!(
                    "a validation result must carry exactly one IRI for <{predicate}>"
                ));
            }
        }
        for predicate in [sh::SOURCE_SHAPE, sh::VALUE] {
            if super::objects(report, &result, predicate).len() > 1 {
                return Err(format!(
                    "a validation result may carry at most one <{predicate}>"
                ));
            }
        }
    }
    Ok(())
}

/// Whether the produced result `p` carries the expected result `e`: the same
/// tuple and, when `e` states details, exactly those details (see the module
/// docs).
fn result_matches(e: &ExpectedResult, p: &ValidationResult) -> bool {
    e.tuple == result_tuple(p)
        && e.details
            .as_ref()
            .is_none_or(|details| details_match(details, &p.details))
}

/// Whether `produced` is EXACTLY the multiset `expected`: as many results, each
/// expected one carried by a distinct produced one.
fn details_match(expected: &[ExpectedResult], produced: &[ValidationResult]) -> bool {
    expected.len() == produced.len() && max_matching(expected, produced).0 == expected.len()
}

/// Maximum bipartite matching of `expected` into `produced` under
/// [`result_matches`] (augmenting paths): the matching size and, per expected
/// result, the produced result it claims.
fn max_matching(
    expected: &[ExpectedResult],
    produced: &[ValidationResult],
) -> (usize, Vec<Option<usize>>) {
    let edges: Vec<Vec<usize>> = expected
        .iter()
        .map(|e| {
            produced
                .iter()
                .enumerate()
                .filter(|(_, p)| result_matches(e, p))
                .map(|(j, _)| j)
                .collect()
        })
        .collect();
    let mut owner: Vec<Option<usize>> = vec![None; produced.len()];
    fn augment(
        i: usize,
        edges: &[Vec<usize>],
        owner: &mut [Option<usize>],
        seen: &mut [bool],
    ) -> bool {
        for &j in &edges[i] {
            if seen[j] {
                continue;
            }
            seen[j] = true;
            if owner[j].is_none_or(|k| augment(k, edges, owner, seen)) {
                owner[j] = Some(i);
                return true;
            }
        }
        false
    }
    let mut size = 0;
    for i in 0..expected.len() {
        let mut seen = vec![false; produced.len()];
        if augment(i, &edges, &mut owner, &mut seen) {
            size += 1;
        }
    }
    let mut claims = vec![None; expected.len()];
    for (j, i) in owner.iter().enumerate() {
        if let Some(i) = i {
            claims[*i] = Some(j);
        }
    }
    (size, claims)
}

/// Every expected result that states `sh:detail` claims a distinct produced
/// top-level result carrying exactly those details.
fn grade_details(expected: &[ExpectedResult], produced: &[ValidationResult]) -> Result<(), String> {
    let (size, claims) = max_matching(expected, produced);
    if size == expected.len() {
        return Ok(());
    }
    let mut lines = vec!["sh:detail mismatch:".to_owned()];
    for (e, claim) in expected.iter().zip(&claims) {
        if claim.is_some() {
            continue;
        }
        lines.push(format!(
            "  expected {:?} with details {}",
            e.tuple,
            render_expected_details(e.details.as_deref().unwrap_or_default())
        ));
        for p in produced.iter().filter(|p| result_tuple(p) == e.tuple) {
            lines.push(format!(
                "    a produced result with that tuple carries {}",
                render_produced_details(&p.details)
            ));
        }
    }
    Err(lines.join("\n"))
}

fn render_expected_details(details: &[ExpectedResult]) -> String {
    let items: Vec<String> = details
        .iter()
        .map(|d| match &d.details {
            None => format!("{:?}", d.tuple),
            Some(nested) => format!("{:?} {}", d.tuple, render_expected_details(nested)),
        })
        .collect();
    format!("[{}]", items.join(", "))
}

fn render_produced_details(details: &[ValidationResult]) -> String {
    let items: Vec<String> = details
        .iter()
        .map(|d| {
            if d.details.is_empty() {
                format!("{:?}", result_tuple(d))
            } else {
                format!(
                    "{:?} {}",
                    result_tuple(d),
                    render_produced_details(&d.details)
                )
            }
        })
        .collect();
    format!("[{}]", items.join(", "))
}

/// The comparison tuple of one produced result.
fn result_tuple(r: &ValidationResult) -> Tuple {
    (
        norm(&r.focus_node),
        r.result_path.as_ref().map(norm),
        r.value.as_ref().map(norm),
        format!("<{}>", r.source_constraint_component.as_str()),
        format!("<{}>", r.severity.iri()),
        norm(&r.source_shape),
    )
}

/// Multiset of comparison tuples the engine produced.
fn produced_multiset(report: &ValidationReport) -> Multiset {
    let mut multiset = Multiset::new();
    for r in &report.results {
        *multiset.entry(result_tuple(r)).or_insert(0) += 1;
    }
    multiset
}

/// Run `f`, reporting an engine panic as an `Err` verdict rather than aborting
/// the whole harness.
///
/// No known case panics; the guard stays so a regression reads as a FAIL with a
/// message instead of a harness abort that hides every later verdict.
pub fn no_panic<T>(f: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    match guarded(f) {
        Guarded::Returned(result) => result,
        Guarded::Panicked(message) => Err(message),
    }
}

/// What a guarded engine call did: it returned, or it panicked.
#[derive(Debug)]
pub enum Guarded<T> {
    /// The call returned this result.
    Returned(Result<T, String>),
    /// The call panicked; the message is `engine panicked: <payload>`.
    Panicked(String),
}

/// Run `f` as [`no_panic`] does, keeping a panic apart from a returned error,
/// so a caller can record that the engine panicked rather than refused, and so
/// a panic never satisfies an expected `sht:Failure`.
pub fn guarded<T>(f: impl FnOnce() -> Result<T, String>) -> Guarded<T> {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)).map_or_else(
        |payload| {
            let msg = payload
                .downcast_ref::<String>()
                .map(String::as_str)
                .or_else(|| payload.downcast_ref::<&str>().copied())
                .unwrap_or("<non-string panic payload>");
            Guarded::Panicked(format!("engine panicked: {msg}"))
        },
        Guarded::Returned,
    )
}

/// Grade one `sht:Validate` case to a pass (`Ok`) / fail-with-reason (`Err`).
pub fn run_validate_case(tc: &W3cCase) -> Result<(), String> {
    run_validate_case_observed(tc).0
}

/// Grade one case as [`run_validate_case`] does, and name what the engine did
/// independently of the grade: `report:conforms` or `report:nonconforming`
/// for a produced report and `refused` for a SHACL refusal. Only a refusal
/// can satisfy `sht:Failure`. Fixture errors (`not-run`), processor errors
/// (`engine-failure`) and panics (`panicked`) fail every expectation.
pub fn run_validate_case_observed(tc: &W3cCase) -> (Result<(), String>, &'static str) {
    grade_against_observed(tc, &tc.expected)
}

/// Grade one `sht:Validate` case against `expected` — the approved expectation,
/// or an amended one — with the [`grade`] comparison and the report details the
/// case itself asks for.
pub fn grade_against(tc: &W3cCase, expected: &Expected) -> Result<(), String> {
    grade_against_observed(tc, expected).0
}

/// Grade as [`grade_against`] does, and name what the engine did as
/// [`run_validate_case_observed`] names it.
pub fn grade_against_observed(
    tc: &W3cCase,
    expected: &Expected,
) -> (Result<(), String>, &'static str) {
    match guarded(|| attempt_validation(tc)) {
        Guarded::Panicked(message) => (Err(message), "panicked"),
        Guarded::Returned(Err(message)) => (Err(message), "not-run"),
        Guarded::Returned(Ok(Err(error))) if !is_refusal(&error) => {
            (Err(error.to_string()), "engine-failure")
        }
        Guarded::Returned(Ok(attempt)) => {
            let report = attempt.map_err(|error| error.to_string());
            let observed = observed_of(&report);
            (grade_report(tc, expected, report), observed)
        }
    }
}

/// What the engine did with a case: a conforming or a non-conforming report,
/// or a refusal.
const fn observed_of(report: &Result<ValidationReport, String>) -> &'static str {
    match report {
        Ok(report) if report.conforms => "report:conforms",
        Ok(_) => "report:nonconforming",
        Err(_) => "refused",
    }
}

/// Grade a produced report, or the refusal in its place, against `expected`.
fn grade_report(
    tc: &W3cCase,
    expected: &Expected,
    report: Result<ValidationReport, String>,
) -> Result<(), String> {
    grade(
        expected,
        report
            .as_ref()
            .map(|report| (report.conforms, produced_multiset(report)))
            .map_err(Clone::clone),
    )?;
    match report {
        Ok(report) => grade_report_details(tc, &report),
        Err(_) => Ok(()),
    }
}

/// Run the engine over one case and reduce its report to what [`grade`]
/// compares: `sh:conforms` and the result multiset. `Err` is a load or
/// validation error (or an engine panic).
pub fn produce(tc: &W3cCase) -> Result<(bool, Multiset), String> {
    no_panic(|| validate_case(tc)).map(|report| (report.conforms, produced_multiset(&report)))
}

/// Grade an engine outcome against an expectation — the one comparison both
/// harnesses use, split from [`produce`] so a harness that must grade against an
/// AMENDED expectation compares with exactly the same rule.
pub fn grade(expected: &Expected, outcome: Result<(bool, Multiset), String>) -> Result<(), String> {
    match (expected, outcome) {
        (Expected::Failure, Err(_)) => Ok(()),
        (Expected::Failure, Ok(_)) => {
            Err("suite expects sht:Failure but the engine validated successfully".to_owned())
        }
        (Expected::Report { .. }, Err(e)) => Err(e),
        (Expected::Report { conforms, results }, Ok((produced_conforms, produced))) => {
            if produced_conforms != *conforms {
                return Err(format!(
                    "conforms mismatch: produced={produced_conforms}, expected={conforms}"
                ));
            }
            if &produced != results {
                return Err(multiset_diff(results, &produced));
            }
            Ok(())
        }
    }
}

/// Human-readable multiset diff for the failure message.
fn multiset_diff(expected: &Multiset, produced: &Multiset) -> String {
    let mut lines = vec!["result multiset mismatch:".to_owned()];
    for (tuple, n) in expected {
        let have = produced.get(tuple).copied().unwrap_or(0);
        if have != *n {
            lines.push(format!("  expected x{n}, produced x{have}: {tuple:?}"));
        }
    }
    for (tuple, n) in produced {
        if !expected.contains_key(tuple) {
            lines.push(format!("  expected x0, produced x{n}: {tuple:?}"));
        }
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::{
        Expected, Guarded, PathAllowance, RecGradingError, grade, grade_rec_report_graph, guarded,
        parse_rec_entry,
    };
    use crate::{file_iri, named, w3c_root};

    #[test]
    fn peer_result_paths_compare_their_steps_without_blank_labels() {
        use std::fmt::Write as _;

        let root = w3c_root();
        let path = root.join("core/path/path-sequence-002.ttl");
        let source = std::fs::read_to_string(&path).expect("sequence fixture");
        let graph = |text: &str| {
            purrdf_rdf::parse_dataset(text.as_bytes(), "text/turtle", Some(&file_iri(&path)))
                .expect("valid Turtle")
        };
        let entry = named(&format!("{}/core/path/path-sequence-002", file_iri(&root)));
        let case = parse_rec_entry(&graph(&source), &entry, &path, &root).expect("sequence");
        let (before, tail) = source.split_once("sh:resultPath (").expect("path");
        let (_, after) = tail.split_once(')').expect("list end");
        let check = |replacement: &str| {
            let text = format!("{before}sh:resultPath {replacement}{after}");
            grade_rec_report_graph(&case, &graph(&text), false)
        };
        assert!(check("(ex:property1 (ex:property2 ex:property3))").is_ok());
        assert!(check("((ex:property1 ex:property2) ex:property3)").is_err());
        assert!(check("(ex:property2 ex:property1 ex:property3)").is_err());
        let malformed = check("[]").expect_err("the path lacks a definition");
        assert!(matches!(
            std::error::Error::source(&malformed)
                .and_then(|cause| cause.downcast_ref::<purrdf_shapes::ShapesError>()),
            Some(purrdf_shapes::ShapesError::Invalid(_))
        ));

        // Each pair reuses the previous list twice. The report stays small
        // while its tree grows past the replay allowance.
        let mut shared = format!("{before}sh:resultPath _:p12{after}");
        for index in 1..=12 {
            let prior = index - 1;
            writeln!(
                shared,
                "_:p{index} rdf:first _:p{prior} ; rdf:rest (_:p{prior}) ."
            )
            .unwrap();
        }
        shared.push_str("_:p0 sh:inversePath ex:property1 .");
        assert!(matches!(
            grade_rec_report_graph(&case, &graph(&shared), false),
            Err(RecGradingError::PathLimit { .. })
        ));
    }

    #[test]
    fn repeated_result_paths_share_the_report_allowance() {
        let check = |path: &str, terms, bytes| {
            let text = format!(
                "@prefix sh: <{}> . @prefix ex: <https://example.org/> .
                ex:report sh:result _:a, _:b .
                _:a sh:resultPath {path} . _:b sh:resultPath {path} .
                _:p sh:alternativePath (_:q _:q) . _:q sh:inversePath ex:n .
                ex:other {{ ex:report sh:result _:a . _:q sh:inversePath ex:n . }}",
                purrdf_shapes::model::sh::NS
            );
            let graph = purrdf_rdf::parse_dataset(text.as_bytes(), "application/trig", None)
                .expect("valid TriG");
            PathAllowance { terms, bytes }.admit(&graph, &named("https://example.org/report"))
        };
        // One alternative, its list head and two inverse/predicate pairs per use.
        assert!(check("_:p", 12, 1024).is_ok());
        assert!(matches!(
            check("_:p", 11, 1024),
            Err(RecGradingError::PathLimit { .. })
        ));
        let bytes = "https://example.org/n".len() * 2;
        assert!(check("ex:n", 2, bytes).is_ok());
        assert!(matches!(
            check("ex:n", 2, bytes - 1),
            Err(RecGradingError::PathLimit { .. })
        ));
    }

    #[test]
    fn peer_report_requires_explicit_result_fields() {
        let root = w3c_root();
        let path = root.join("core/misc/message-001.ttl");
        let source = std::fs::read_to_string(&path).expect("read the SHACL message fixture");
        let graph = |turtle: &str| {
            purrdf_rdf::parse_dataset(turtle.as_bytes(), "text/turtle", Some(&file_iri(&path)))
                .expect("valid Turtle")
        };
        let expected = graph(&source);
        let entry = named(&format!("{}/core/misc/message-001", file_iri(&root)));
        let case = parse_rec_entry(&expected, &entry, &path, &root).expect("validation entry");
        assert!(grade_rec_report_graph(&case, &expected, false).is_ok());
        let indirect = source.replace("rdf:type sh:ValidationResult", "rdf:type ex:Specific");
        let cycle = format!(
            "{indirect}\nex:Specific rdfs:subClassOf ex:General . ex:General rdfs:subClassOf ex:Specific ."
        );
        assert!(grade_rec_report_graph(&case, &graph(&cycle), false).is_err());
        let subclass = format!("{cycle}\nex:General rdfs:subClassOf sh:ValidationResult .");
        assert!(grade_rec_report_graph(&case, &graph(&subclass), false).is_ok());

        for (authored, replacement, diagnosis) in [
            ("rdf:type sh:ValidationResult ;", "", "SHACL instance"),
            (
                "sh:focusNode ex:InvalidNode ;",
                "",
                "must carry exactly one",
            ),
            (
                "sh:sourceConstraintComponent sh:DatatypeConstraintComponent ;",
                "",
                "must carry exactly one IRI",
            ),
            (
                "sh:resultSeverity sh:Violation ;",
                "",
                "must carry exactly one IRI",
            ),
            (
                "sh:resultSeverity sh:Violation ;",
                "sh:resultSeverity sh:Violation, sh:Warning ;",
                "must carry exactly one IRI",
            ),
            (
                "sh:resultSeverity sh:Violation ;",
                "sh:resultSeverity \"Violation\" ;",
                "must carry exactly one IRI",
            ),
            (
                "sh:value ex:InvalidNode ;",
                "sh:value ex:InvalidNode, ex:TestShape ;",
                "may carry at most one",
            ),
            (
                "sh:sourceShape ex:TestShape ;",
                "sh:sourceShape ex:TestShape, ex:InvalidNode ;",
                "may carry at most one",
            ),
            (
                "sh:value ex:InvalidNode ;",
                "sh:resultPath ex:first, ex:second ; sh:value ex:InvalidNode ;",
                "may carry at most one",
            ),
        ] {
            let malformed = graph(&source.replacen(authored, replacement, 1));
            let error = grade_rec_report_graph(&case, &malformed, false)
                .expect_err("malformed required field fails");
            assert!(error.to_string().contains(diagnosis), "{error}");
        }
    }

    /// An unreadable companion cannot satisfy a negative case, even if
    /// the shapes alone already violate a pre-binding restriction.
    #[test]
    fn an_expected_refusal_requires_readable_fixtures() {
        let mut case = crate::w3c_cases()
            .into_iter()
            .find(|case| case.id == "sparql/pre-binding/unsupported-sparql-001")
            .expect("pre-binding fixture");
        case.profile = purrdf_shapes::ShaclProfile::REC_20170720;
        assert_eq!(
            super::run_validate_case_observed(&case),
            (Ok(()), "refused")
        );
        let data = case.data_path.clone();
        case.data_path = data.with_extension("missing");
        assert!(matches!(
            super::run_validate_case_observed(&case),
            (Err(_), "not-run")
        ));
        case.data_path = data;
        case.shapes_path.set_extension("missing");
        assert!(matches!(
            super::run_validate_case_observed(&case),
            (Err(_), "not-run")
        ));
        let failure = purrdf_shapes::ProcessorFailure::Internal {
            what: "fixture".to_owned(),
        };
        let stopped =
            super::CompleteValidationError::Shapes(purrdf_shapes::ShapesError::Processor(failure));
        assert!(!super::is_refusal(&stopped));
    }

    /// A panic is kept apart from a returned error, so it can never stand in
    /// for the refusal an `sht:Failure` entry expects; a returned error still
    /// can.
    #[test]
    fn a_panic_is_not_a_refusal() {
        let panicked = guarded::<()>(|| panic!("boom"));
        assert!(
            matches!(&panicked, Guarded::Panicked(message) if message == "engine panicked: boom"),
            "{panicked:?}"
        );
        let refused = guarded::<()>(|| Err("refused".to_owned()));
        assert!(matches!(refused, Guarded::Returned(Err(_))), "{refused:?}");
        assert_eq!(grade(&Expected::Failure, Err("refused".to_owned())), Ok(()));
    }
}
