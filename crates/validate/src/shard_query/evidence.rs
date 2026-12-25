// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Lower the SPARQL fragment with P10 composition laws into certified shard probes.

use purrdf_core::{RdfDiagnostic, ViewOperationStatus};
use purrdf_gts::v2::snapshot::native::{
    NativeLiteralForm, NativeTermKey,
    compound::{Count, Driver, Limits, Pattern, ScanSource, Slot, Solutions, Step},
};
use purrdf_lex::allocation::{Memory, Resident};
use purrdf_rdf::gts::{ShardQueryEvidence, ShardScans};
use purrdf_sparql_algebra::{
    BaseDirection, Expression as Expr, GraphPattern as Graph, GroundTerm, Literal, NamedNode,
    NamedNodePattern, Query, TermPattern, TriplePattern, Variable,
};
use purrdf_sparql_eval::NativeSparqlEngine;
use thin_rust_error::{ErrorValue, StructuredError};

use super::refused;

/// A result scoped to the selected public set's global term ranks.
#[derive(Debug)]
pub enum ShardResult<'a> {
    /// Read bindings from the observed bag. Missing variables are unbound.
    Select(Vec<&'a str>),
    /// The Boolean and its deciding consultation indices, absent when undecided.
    Ask(Option<(bool, Vec<usize>)>),
    /// Output name and the exact count or an observed lower bound.
    Count(&'a str, Count),
}

impl StructuredError for ShardResult<'_> {
    thin_rust_error::error_visit! {
        Select(names) => "gts-select" {
            "variables" => List(names.iter().map(|name| ErrorValue::Text(name)))
        },
        Ask(answer) => "gts-ask" {
            "value" => Value(answer.as_ref().map_or(ErrorValue::Absent, |(v,_)| ErrorValue::Boolean(*v))),
            "deciding" => List(answer.as_ref().map_or(&[][..], |(_,indices)| indices.as_slice()).iter().map(|&index| ErrorValue::Unsigned(index as u128)))
        },
        Count(name, value) => "gts-count" {
            "variable" => Text(name),
            "exact" => Value(match value {Count::Exact(n)=>ErrorValue::Unsigned(*n as u128), Count::LowerBound(_)=>ErrorValue::Absent}),
            "lower_bound" => Value(match value {Count::LowerBound(n)=>ErrorValue::Unsigned(*n as u128), Count::Exact(_)=>ErrorValue::Absent})
        }
    }
}

/// A query answer, its verified witnesses and actual operation costs.
#[derive(Debug)]
pub struct ShardAnswer<'a> {
    /// BLAKE3 digest of the original SPARQL input in UTF-8.
    pub query_digest: [u8; 32],
    /// Operation for every step, including steps with no consultations.
    pub steps: &'a [&'static str],
    /// Requested projection, Boolean or count.
    pub result: ShardResult<'a>,
    /// Observed rows with proofs, undecided correlations and scan transcript.
    /// For ASK and COUNT this describes the input bag.
    pub solutions: Solutions<'a>,
    /// Selection, access counters and range workspace.
    pub evidence: ShardQueryEvidence,
}

impl StructuredError for ShardAnswer<'_> {
    thin_rust_error::error_visit! {
        @record self {query_digest, steps, result, solutions, evidence} => "gts-shard-answer" {
            "query_blake3" => Bytes(&self.query_digest),
            "steps" => List(self.steps.iter().map(|step| ErrorValue::Code(step))),
            "result" => Record(&self.result),
            "solutions" => Record(&self.solutions),
            "evidence" => Record(&self.evidence)
        }
    }
}

fn unsupported() -> RdfDiagnostic {
    RdfDiagnostic::error(
        "gts-shard-algebra",
        "expected SELECT, ASK or COUNT(*) over a basic graph pattern with optional GRAPH, one VALUES table bound by one triple and one EXISTS or NOT EXISTS triple",
    )
}

#[derive(Debug, Clone)]
enum Term {
    Default,
    Variable(Variable),
    Constant(Constant),
}

#[derive(Debug, Clone)]
enum Constant {
    Iri(NamedNode),
    Literal(Literal, Option<String>),
}

impl Term {
    fn named(value: &NamedNodePattern) -> Self {
        match value {
            NamedNodePattern::NamedNode(iri) => Self::Constant(Constant::Iri(iri.clone())),
            NamedNodePattern::Variable(var) => Self::Variable(var.clone()),
        }
    }

    fn parse(value: &TermPattern) -> Result<Self, RdfDiagnostic> {
        Ok(match value {
            TermPattern::NamedNode(iri) => Self::Constant(Constant::Iri(iri.clone())),
            TermPattern::Variable(var) => Self::Variable(var.clone()),
            TermPattern::Literal(lit) => Self::Constant(Constant::literal(lit)?),
            TermPattern::BlankNode(_) | TermPattern::Triple(_) => return Err(unsupported()),
        })
    }

    fn slot(&self) -> Slot<'_> {
        match self {
            Self::Default => Slot::DefaultGraph,
            Self::Variable(var) => Slot::Variable(var.as_str()),
            Self::Constant(value) => Slot::Key(value.key()),
        }
    }
}

impl Constant {
    fn literal(lit: &Literal) -> Result<Self, RdfDiagnostic> {
        let language = lit
            .language()
            .map(|tag| {
                purrdf_iri::langtag::identity_fold_with_memory(tag, &mut Memory::new(&mut Resident))
            })
            .transpose()?;
        Ok(Self::Literal(lit.clone(), language))
    }

    fn key(&self) -> NativeTermKey<'_> {
        match self {
            Self::Iri(iri) => NativeTermKey::Iri(iri.as_str()),
            Self::Literal(lit, lang) => {
                let (form, qualifier) = match lang {
                    None => (NativeLiteralForm::Typed, lit.datatype().as_str()),
                    Some(tag) => (
                        match lit.direction() {
                            None => NativeLiteralForm::Language,
                            Some(BaseDirection::Ltr) => NativeLiteralForm::LeftToRight,
                            Some(BaseDirection::Rtl) => NativeLiteralForm::RightToLeft,
                        },
                        tag.as_str(),
                    ),
                };
                NativeTermKey::Literal(lit.value(), form, qualifier)
            }
        }
    }
}

#[derive(Debug)]
struct Probe([Term; 4]);
impl Probe {
    fn new(t: &TriplePattern, graph: &Term) -> Result<Self, RdfDiagnostic> {
        Ok(Self([
            Term::parse(&t.subject)?,
            Term::named(&t.predicate),
            Term::parse(&t.object)?,
            graph.clone(),
        ]))
    }
    fn pattern(&self, source: ScanSource) -> Pattern<'_> {
        Pattern {
            source,
            slots: self.0.each_ref().map(Term::slot),
        }
    }
}

#[derive(Debug)]
enum Output {
    Ask,
    Count(Variable),
    Select(Vec<Variable>, bool),
}

fn output(query: &Query) -> Result<(Output, &Graph), RdfDiagnostic> {
    if !query.dataset().default.is_empty() || !query.dataset().named.is_empty() {
        return Err(unsupported());
    }
    let pattern = match query {
        Query::Ask { pattern, .. } => return Ok((Output::Ask, pattern)),
        Query::Select { pattern, .. } => pattern,
        _ => return Err(unsupported()),
    };
    let (project, distinct) = match pattern {
        Graph::Distinct { inner } => (inner.as_ref(), true),
        _ => (pattern, false),
    };
    let names = project.projected_names().ok_or_else(unsupported)?;
    let (Graph::Project { inner, .. } | Graph::ProjectStar { inner, .. }) = project else {
        return Err(unsupported());
    };
    if let Graph::Extend {
        inner,
        variable,
        expression: Expr::Variable(input),
    } = inner.as_ref()
        && let Graph::Group {
            inner,
            variables,
            aggregates,
        } = inner.as_ref()
        && let [(key, agg)] = aggregates.as_slice()
        && key == input
        && variables.is_empty()
        && agg.args().is_empty()
        && !agg.distinct
        && names.len() == 1
        && names.contains(variable)
    {
        return Ok((Output::Count(variable.clone()), inner.as_ref()));
    }
    let mut vars = Vec::new();
    vars.try_reserve_exact(names.len()).map_err(refused)?;
    vars.extend(names.iter().cloned());
    Ok((Output::Select(vars, distinct), inner.as_ref()))
}

fn basic(graph: &Graph) -> Result<(&[TriplePattern], Term), RdfDiagnostic> {
    let (body, scope) = match graph {
        Graph::Graph { name, inner } => (inner.as_ref(), Term::named(name)),
        _ => (graph, Term::Default),
    };
    let Graph::Bgp { patterns } = body else {
        return Err(unsupported());
    };
    Ok((patterns, scope))
}

/// Inline cells can restrict a mandatory scan when all their columns
/// occur in it. Then every result binds each column in global rank space.
fn align_values(
    first: &mut Probe,
    rest: &mut [Probe],
    variables: &[Variable],
    bindings: &[Vec<Option<GroundTerm>>],
) -> Result<Vec<[Option<Constant>; 4]>, RdfDiagnostic> {
    let covers = |probe: &Probe| {
        variables.iter().all(|name| {
            probe
                .0
                .iter()
                .any(|slot| matches!(slot, Term::Variable(v) if v == name))
        })
    };
    if !covers(first) {
        let index = rest.iter().position(covers).ok_or_else(unsupported)?;
        std::mem::swap(first, &mut rest[index]);
    }
    let columns = first.0.each_ref().map(|slot| match slot {
        Term::Variable(v) => variables.iter().position(|name| name == v),
        _ => None,
    });
    let mut values = Vec::new();
    values.try_reserve_exact(bindings.len()).map_err(refused)?;
    for row in bindings {
        let mut keys = [const { None }; 4];
        for (slot, index) in keys.iter_mut().zip(columns) {
            *slot = match index.and_then(|index| row[index].as_ref()) {
                None => None,
                Some(GroundTerm::NamedNode(iri)) => Some(Constant::Iri(iri.clone())),
                Some(GroundTerm::Literal(lit)) => Some(Constant::literal(lit)?),
                Some(GroundTerm::BlankNode(_) | GroundTerm::Triple(_)) => return Err(unsupported()),
            };
        }
        values.push(keys);
    }
    Ok(values)
}

/// A reusable evidence plan. Its variables never contain snapshot-local IDs.
#[derive(Debug)]
pub struct ShardPlan {
    query_digest: [u8; 32],
    steps: Vec<&'static str>,
    output: Output,
    first: Probe,
    values: Option<Vec<[Option<Constant>; 4]>>,
    rest: Vec<Probe>,
    exists: Option<(bool, Probe)>,
}

impl ShardPlan {
    /// Prepare SELECT (including DISTINCT), ASK or an ungrouped COUNT(*)
    /// over a nonempty basic graph pattern. The pattern may have a GRAPH
    /// scope and one outer FILTER with a single-triple EXISTS or NOT EXISTS.
    /// It can join one VALUES table whose columns all occur in one triple,
    /// including its graph position. UNDEF cells impose no restriction.
    /// Slots admit variables, IRIs and literals including directional text.
    ///
    /// # Errors
    /// Returns a query diagnostic, unsupported algebra or allocation refusal.
    pub fn prepare(query: &str) -> Result<Self, RdfDiagnostic> {
        let prepared = NativeSparqlEngine::new().prepare_query(query, None)?;
        prepared.admit_version()?;
        let (output, body) = output(prepared.query())?;
        let (outer, exists) = if let Graph::Filter { inner, expr } = body {
            let (positive, expr) = match expr {
                Expr::Not(expr) => (false, expr.as_ref()),
                _ => (true, expr),
            };
            let Expr::Exists(child) = expr else {
                return Err(unsupported());
            };
            let (patterns, scope) = basic(child)?;
            let [triple] = patterns else {
                return Err(unsupported());
            };
            (
                inner.as_ref(),
                Some((positive, Probe::new(triple, &scope)?)),
            )
        } else {
            (body, None)
        };
        let (outer, table) = if let Graph::Join { left, right } = outer {
            match (left.as_ref(), right.as_ref()) {
                (
                    Graph::Values {
                        variables,
                        bindings,
                    },
                    group,
                )
                | (
                    group,
                    Graph::Values {
                        variables,
                        bindings,
                    },
                ) => (group, Some((variables, bindings))),
                _ => return Err(unsupported()),
            }
        } else {
            (outer, None)
        };
        let (patterns, scope) = basic(outer)?;
        let (first, tail) = patterns.split_first().ok_or_else(unsupported)?;
        let mut first = Probe::new(first, &scope)?;
        let mut rest = Vec::new();
        rest.try_reserve_exact(tail.len()).map_err(refused)?;
        for triple in tail {
            rest.push(Probe::new(triple, &scope)?);
        }
        let values = table
            .map(|(vars, rows)| align_values(&mut first, &mut rest, vars, rows))
            .transpose()?;
        let mut steps = Vec::new();
        steps
            .try_reserve_exact(patterns.len() + usize::from(exists.is_some()))
            .map_err(refused)?;
        steps.push(if values.is_some() { "values" } else { "scan" });
        steps.resize(patterns.len(), "join");
        if let Some((positive, _)) = &exists {
            steps.push(if *positive { "exists" } else { "not-exists" });
        }
        Ok(Self {
            query_digest: *purrdf_hash::blake3::hash(query.as_bytes()).as_bytes(),
            steps,
            output,
            first,
            values,
            rest,
            exists,
        })
    }

    /// Execute over a fresh view. Rank bindings refer to the selected
    /// global dictionary, including blank nodes and nested triple terms.
    ///
    /// # Errors
    /// Returns a consulted failure or resource refusal. Withheld blocks
    /// and members retain their identities in the scan transcript.
    pub fn evaluate(
        &self,
        view: &impl ShardScans,
        limits: Limits,
    ) -> Result<ShardAnswer<'_>, RdfDiagnostic> {
        let source = view.scan_source();
        let mut steps = Vec::new();
        steps
            .try_reserve_exact(self.rest.len() + usize::from(self.exists.is_some()))
            .map_err(refused)?;
        steps.extend(
            self.rest
                .iter()
                .map(|probe| Step::Join(probe.pattern(source))),
        );
        if let Some((positive, probe)) = &self.exists {
            let pattern = probe.pattern(source);
            steps.push(if *positive {
                Step::Exists(pattern)
            } else {
                Step::NotExists(pattern)
            });
        }
        let mut keys = Vec::new();
        if let Some(values) = &self.values {
            if values.len() > limits.rows {
                return Err(refused(
                    purrdf_gts::v2::snapshot::SnapshotError::ValuesLimit {
                        attempted: values.len(),
                        limit: limits.rows,
                    },
                ));
            }
            keys.try_reserve_exact(values.len()).map_err(refused)?;
            for row in values {
                keys.push(row.each_ref().map(|cell| cell.as_ref().map(Constant::key)));
            }
        }
        let first = Driver {
            pattern: self.first.pattern(source),
            values: self.values.as_ref().map(|_| keys.as_slice()),
        };
        let mut solutions = view.compose(first, &steps, limits).map_err(refused)?;
        let result = match self.result(&mut solutions) {
            Ok(result) => result,
            Err(cause) => return Err(refused(solutions.refuse(cause))),
        };
        match view.operation_status() {
            ViewOperationStatus::Ready { evidence } => Ok(ShardAnswer {
                query_digest: self.query_digest,
                steps: &self.steps,
                result,
                solutions,
                evidence,
            }),
            ViewOperationStatus::Failed { error, .. } => Err(refused(error)),
        }
    }

    fn result(
        &self,
        solutions: &mut Solutions<'_>,
    ) -> Result<ShardResult<'_>, purrdf_gts::v2::snapshot::SnapshotError> {
        Ok(match &self.output {
            Output::Select(vars, distinct) => {
                let mut names = Vec::new();
                names.try_reserve_exact(vars.len())?;
                names.extend(vars.iter().map(Variable::as_str));
                solutions.project(&names, *distinct)?;
                ShardResult::Select(names)
            }
            Output::Ask => {
                let answer = solutions
                    .ask()
                    .map(|(value, proof)| {
                        let mut indices = Vec::new();
                        indices.try_reserve_exact(proof.len())?;
                        indices.extend_from_slice(proof);
                        Ok::<_, std::collections::TryReserveError>((value, indices))
                    })
                    .transpose()?;
                ShardResult::Ask(answer)
            }
            Output::Count(name) => ShardResult::Count(name.as_str(), solutions.count()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{Count, ShardPlan, ShardResult};
    use crate::shard_query::{ShardInputs, ShardQueries};
    use purrdf_gts::reader::GtsReadLimits;
    use purrdf_gts::v2::snapshot::native::compound::Scan;
    use purrdf_hash::hex::decode_32;
    use purrdf_lex::json;
    use purrdf_rdf::gts::ShardFile;
    use purrdf_sparql_eval::{
        GovernedFallibleOutcome, QueryGovernors, ResourceDimension, TrippedGovernor,
    };

    const WORKSPACE: u64 = 16_000_000;

    fn fixture() -> (ShardQueries, [u8; 32]) {
        let files = json::read_slice(
            include_bytes!("../../../rdf/tests/gts_shard_hosts.json"),
            json::Limits::DEFAULT,
        )
        .unwrap();
        let root =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../gts/tests/golden/snapshot");
        let mut inputs = ShardInputs::new(GtsReadLimits::DEFAULT);
        let mut release = None;
        for entry in files.as_array().unwrap() {
            let read = |key: &str| {
                std::fs::read(root.join(format!("{}.bin", entry[key].as_str().unwrap()))).unwrap()
            };
            let publication = decode_32(entry["publication"].as_str().unwrap()).unwrap();
            if entry["file"].as_str() == Some("right") {
                release = Some(publication);
            }
            inputs
                .add(ShardFile {
                    publication,
                    state: decode_32(entry["state"].as_str().unwrap()).unwrap(),
                    bytes: read("file"),
                    source: read("source"),
                })
                .unwrap();
        }
        (
            inputs.certify([77; 32], "visible", &[]).unwrap(),
            release.unwrap(),
        )
    }

    /// Conflicting instructions cannot select a different projection, file or
    /// receipt. Decode the entire request before asking the host for bytes.
    #[test]
    fn repeated_shard_fields_are_refused_before_reading_or_reopening() {
        use crate::shard_query::execute_shard_request;
        use purrdf_hash::{hex::Lower, sha2::Sha256};
        use purrdf_lex::json::record::DecodeError;

        let check = |error: purrdf_core::RdfDiagnostic, pointer: &str| {
            let cause: &dyn std::error::Error = error.native_cause().unwrap();
            let record = cause.downcast_ref::<DecodeError>().unwrap();
            assert_eq!(record.pointer(), pointer);
            assert!(record.message().contains("duplicate field"));
        };
        let (queries, _) = fixture();
        let id = queries.archive.identity();
        let files = include_str!("../../../rdf/tests/gts_shard_hosts.json");
        let request = format!(
            r#"{{"history":"{}","projection":"visible","files":{files},
            "query":"ASK {{ ?s ?p ?o }}","mode":"core","pages":[],
            "workspace":{WORKSPACE},"max_output":1000000}}"#,
            Lower(&id.history)
        );
        let limits = GtsReadLimits::DEFAULT;
        for (key, pointer) in [("projection", "/projection"), ("file", "/files/0/file")] {
            let name = format!(r#""{key}":"#);
            let duplicate = request.replacen(&name, &format!(r#"{name}"other",{name}"#), 1);
            check(
                execute_shard_request(duplicate.as_bytes(), limits, |_, _| {
                    panic!("read before admission")
                })
                .unwrap_err(),
                pointer,
            );
        }
        let root =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../gts/tests/golden/snapshot");
        execute_shard_request(request.as_bytes(), limits, |name, _| {
            Ok(std::fs::read(root.join(format!("{name}.bin"))).unwrap())
        })
        .unwrap();

        let receipt = queries.receipt().unwrap();
        let approval = format!(
            r#"{{"history":"{}","projection":"visible","publication":"{}","state":"{}",
            "dataset":"{}","manifest":"{}","receipt_sha256":"{}"}}"#,
            Lower(&id.history),
            Lower(&id.publication),
            Lower(&id.state),
            Lower(&id.dataset),
            Lower(&id.manifest),
            Lower(&Sha256::digest(&receipt))
        );
        let reopen = |text: &str| {
            ShardQueries::reopen(
                std::fs::read(root.join("set-complete.bin")).unwrap(),
                &receipt,
                text.as_bytes(),
                limits,
            )
        };
        let duplicate = approval.replace(
            r#""receipt_sha256":"#,
            r#""receipt_sha256":"other","receipt_sha256":"#,
        );
        check(reopen(&duplicate).unwrap_err(), "/receipt_sha256");
        assert_eq!(reopen(&approval).unwrap().archive.identity(), id);
    }

    #[test]
    fn complete_proofs_match_the_authorized_full_fold() {
        use purrdf_core::{DatasetView, SparqlResult, TermValue, ViewTermId};
        use purrdf_gts::fixture::visible_snapshot_projection;
        use purrdf_gts::v2::snapshot::native::compound::Slot;
        use purrdf_rdf::gts::dataset_from_gts_v2_fold;
        use purrdf_sparql_eval::{NativeSparqlEngine, QueryOptions};

        let (archive, _) = fixture();
        let source = visible_snapshot_projection(
            include_bytes!("../../../gts/tests/golden/snapshot/source.bin"),
            "9d48e70edd10babe11cd8a421fa810f636236aeb6a2a1f67bbf51b5dc8716d65",
        );
        let resident = dataset_from_gts_v2_fold(source.import()).unwrap();
        let view = archive.view("core", WORKSPACE).unwrap();
        let engine = NativeSparqlEngine::new();
        for body in [
            "SELECT ?g WHERE { GRAPH ?g { ?s ?p ?o } }",
            "SELECT ?p WHERE { ?s ?p ?s }",
            "SELECT DISTINCT ?v WHERE { ?s e:p ?x . ?x e:q ?v }",
            "SELECT ?s WHERE { ?s e:p ?x FILTER NOT EXISTS { ?s e:q e:tail } }",
            "SELECT ?v WHERE { VALUES ?v { e:tail UNDEF e:tail } ?s e:p ?x . ?x e:q ?v }",
            "SELECT (COUNT(*) AS ?n) WHERE { VALUES ?p { e:missing e:missing } ?s ?p ?x }",
            "ASK { ?s e:p ?x FILTER EXISTS { ?x e:q e:tail } }",
        ] {
            let text = format!("PREFIX e: <https://example.org/> {body}");
            let query = engine.prepare_query(&text, None).unwrap();
            let expected = engine
                .query_prepared(&resident, &query, &[], &QueryOptions::EMPTY)
                .unwrap();
            let plan = ShardPlan::prepare(&text).unwrap();
            let actual = archive.query_evidence(&plan, "core", WORKSPACE).unwrap();
            assert!(actual.solutions.deciding().is_some(), "{body}");
            match (actual.result, expected) {
                (
                    ShardResult::Select(names),
                    SparqlResult::Solutions {
                        variables, rows, ..
                    },
                ) => {
                    assert_eq!(names, variables);
                    let mut want: Vec<_> = rows
                        .iter()
                        .map(|row| {
                            let term = row[0].as_ref().unwrap();
                            view.term_id_by_value(term).unwrap().unwrap().encode()
                        })
                        .collect();
                    let mut got: Vec<_> = actual
                        .solutions
                        .rows()
                        .iter()
                        .map(|row| {
                            assert_eq!(row.values()[0].0, names[0]);
                            u128::from(row.values()[0].1.get())
                        })
                        .collect();
                    want.sort_unstable();
                    got.sort_unstable();
                    assert_eq!(got, want, "{body}");
                }
                (
                    ShardResult::Count(name, Count::Exact(n)),
                    SparqlResult::Solutions {
                        variables, rows, ..
                    },
                ) => {
                    assert_eq!(variables, [name]);
                    assert!(
                        matches!(&rows[0][0],Some(TermValue::Literal { lexical_form,.. }) if lexical_form == &n.to_string())
                    );
                    assert_eq!(actual.evidence.scans.started, 0);
                    assert_eq!(actual.evidence.scans.reused, 0);
                    assert_eq!(actual.solutions.requests()[0].reused, 1);
                    assert!(matches!(actual.solutions.scans(), [Scan::Native(_)]));
                }
                (ShardResult::Ask(Some((truth, _))), SparqlResult::Boolean(value)) => {
                    assert_eq!(truth, value);
                }
                other => panic!("{body} returned incompatible answers {other:?}"),
            }
            if body.contains("NOT EXISTS") {
                let [_, left, right] = actual.solutions.requests() else {
                    panic!("two distinct negative probes")
                };
                assert!(
                    matches!((left.slots[0],right.slots[0]),(Slot::Term(a),Slot::Term(b)) if a!=b)
                );
                assert!(!left.members.is_empty() && !right.members.is_empty());
            }
        }
        // Every host renders an answer's rows with these kind tags.
        let select = "SELECT ?v WHERE { ?x <https://example.org/q> ?v }";
        let answer = archive.query(select, "core", WORKSPACE).unwrap();
        let answer = crate::native_error::to_json(&answer).unwrap();
        let solutions = &answer["fields"]["result"]["value"]["fields"]["result"]["value"];
        let cell = &solutions["fields"]["rows"]["value"][0]["value"][0];
        assert_eq!(cell["kind"].as_str(), Some("record"));
        assert_eq!(cell["value"]["code"].as_str(), Some("rdf-term-iri"));
        assert_eq!(
            cell["value"]["fields"]["iri"]["kind"].as_str(),
            Some("identifier")
        );
    }

    #[test]
    fn strict_governors_distinguish_truncation_from_unavailable_coverage() {
        let (mut archive, pin) = fixture();
        let select = "SELECT ?s WHERE { ?s <https://example.org/p> ?x }";
        let governed = |limit| QueryGovernors::METERED.with_max_answers(limit);
        let complete = archive
            .query_governed(select, "core", WORKSPACE, &governed(2))
            .unwrap()
            .into_complete()
            .unwrap();
        assert_eq!(complete.result.solutions().unwrap().1.len(), 2);
        assert!(complete.evidence.view.traffic.requests > 0);
        assert!(matches!(
            archive
                .query_governed(select, "core", WORKSPACE, &governed(1))
                .unwrap(),
            GovernedFallibleOutcome::Incomplete {
                tripped: TrippedGovernor::Budget {
                    dimension: ResourceDimension::AnswerRows,
                    limit: 1,
                    ..
                },
                ..
            }
        ));
        assert!(archive.release_member(&pin));
        assert!(
            archive
                .query_governed(select, "core", WORKSPACE, &governed(2))
                .is_err()
        );
    }

    #[test]
    fn released_member_leaves_a_lower_bound_and_undecided_negation() {
        let (mut archive, pin) = fixture();
        let query = |body: &str| {
            ShardPlan::prepare(&format!("PREFIX e: <https://example.org/> {body}")).unwrap()
        };
        let empty = ["p", "q"]
            .map(|predicate| query(&format!("ASK {{ VALUES ?s {{}} ?s e:{predicate} ?x }}")));
        let [first, second] = empty
            .each_ref()
            .map(|plan| archive.query_evidence(plan, "core", WORKSPACE).unwrap());
        assert_ne!(first.query_digest, second.query_digest);
        for answer in [first, second] {
            assert_eq!(answer.steps, ["values"]);
            assert!(answer.solutions.requests().is_empty());
            assert!(matches!(answer.result, ShardResult::Ask(Some((false, _)))));
        }
        let join = query("SELECT ?x WHERE { ?s e:p ?x . ?x e:q e:tail }");
        let count = query("SELECT (COUNT(*) AS ?n) WHERE { ?s e:p ?x }");
        let ask = ShardPlan::prepare(
            r#"VERSION "1.2" PREFIX e: <https://example.org/> ASK { ?x e:q e:tail }"#,
        )
        .unwrap();
        assert!(ShardPlan::prepare(r#"VERSION "9.9" ASK { ?s ?p ?o }"#).is_err());
        let negative = query("SELECT ?s WHERE { ?s e:p ?x FILTER NOT EXISTS { ?x e:q e:tail } }");
        let full = archive.query_evidence(&join, "core", WORKSPACE).unwrap();
        let rows = full.solutions.rows();
        assert_eq!(full.solutions.count(), Count::Exact(2));
        assert_eq!(rows[0].values(), rows[1].values());
        assert_eq!(rows[0].values()[0].1.get(), 10);
        assert_eq!(rows[0].proof(), [0, 1]);
        // The complete resident fixture binds ?v to e:tail in both
        // mappings. A repeated driver and UNDEF each preserve both rows.
        let repeated = query(
            "SELECT ?v WHERE {
            VALUES ?v { e:tail UNDEF e:tail } ?s e:p ?x . ?x e:q ?v
            FILTER NOT EXISTS { ?x e:p ?v }
        }",
        );
        let allowed = archive.rows;
        archive.rows = 2;
        let Err(short) = archive.query_evidence(&repeated, "core", WORKSPACE) else {
            panic!("three driving rows cannot fit the two-row budget")
        };
        let cause: &dyn std::error::Error = short.native_cause().unwrap();
        assert!(matches!(
            cause.downcast_ref::<purrdf_gts::v2::snapshot::SnapshotError>(),
            Some(purrdf_gts::v2::snapshot::SnapshotError::ValuesLimit {
                attempted: 3,
                limit: 2
            })
        ));
        archive.rows = allowed;
        let joined = archive
            .query_evidence(&repeated, "core", WORKSPACE)
            .unwrap();
        let solutions = joined.solutions;
        assert_eq!(solutions.count(), Count::Exact(6));
        // Two distinct drivers, one independent join, one correlated probe.
        assert_eq!(solutions.scans().len(), 4);
        assert_eq!(joined.evidence.scans.reused, 6);
        assert!(
            solutions
                .rows()
                .iter()
                .all(|row| row.values() == solutions.rows()[0].values())
        );
        assert_eq!(solutions.rows()[0].proof(), solutions.rows()[4].proof());
        assert!(ShardPlan::prepare("SELECT * WHERE { VALUES ?outside { 7 } ?s ?p ?o }").is_err());
        assert!(matches!(
            archive
                .query_evidence(&count, "core", WORKSPACE)
                .unwrap()
                .result,
            ShardResult::Count("n", Count::Exact(2))
        ));
        assert!(matches!(
            archive
                .query_evidence(&ask, "core", WORKSPACE)
                .unwrap()
                .result,
            ShardResult::Ask(Some((true, _)))
        ));
        assert_eq!(
            archive
                .query_evidence(&negative, "core", WORKSPACE)
                .unwrap()
                .solutions
                .count(),
            Count::Exact(0)
        );
        assert!(archive.release_member(&pin));
        assert!(!archive.release_member(&pin));
        assert!(
            archive
                .query("ASK { ?s ?p ?o }", "core", WORKSPACE)
                .is_err()
        );
        let observed = archive.query_evidence(&count, "core", WORKSPACE).unwrap();
        assert!(matches!(
            observed.result,
            ShardResult::Count("n", Count::LowerBound(1))
        ));
        assert!(
            matches!(observed.solutions.scans(),[Scan::Shards(scan)] if scan.missing[0].publication==Some(pin) && scan.missing[0].block.is_none())
        );
        assert!(matches!(
            archive
                .query_evidence(&ask, "core", WORKSPACE)
                .unwrap()
                .result,
            ShardResult::Ask(None)
        ));
        let pending = archive
            .query_evidence(&negative, "core", WORKSPACE)
            .unwrap();
        assert_eq!(pending.solutions.undecided().len(), 1);
        let duplicate = query("ASK { VALUES ?p { e:q e:q } ?x ?p e:tail }");
        let withheld = archive
            .query_evidence(&duplicate, "core", WORKSPACE)
            .unwrap();
        assert!(matches!(withheld.result, ShardResult::Ask(None)));
        assert_eq!(withheld.evidence.scans.reused, 0);
        assert_eq!(withheld.solutions.requests()[0].shared_incomplete, 1);
        let unavailable = archive
            .query_evidence_ranges(&ask, "core", WORKSPACE, |_, _, _| Ok(None), |e, _| e)
            .unwrap();
        assert!(matches!(unavailable.result, ShardResult::Ask(None)));
        let short =
            archive.query_evidence_ranges(&ask, "core", WORKSPACE, |_, _, _| Ok(Some(0)), |e, _| e);
        assert!(short.is_err());
        let failed = archive.query_evidence_ranges(
            &ask,
            "core",
            WORKSPACE,
            |_, _, _| Err("object refused"),
            |e, cause| {
                assert!(e.native_cause().is_some());
                cause.unwrap()
            },
        );
        assert_eq!(failed.unwrap_err(), "object refused");
        assert!(pending.solutions.rows().is_empty());
        assert!(pending.solutions.deciding().is_none());
        assert!(ShardPlan::prepare("SELECT ?s WHERE { ?s ?p ?o } LIMIT 1").is_err());
    }
}
