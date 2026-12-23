// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The three shapes-graph tools beside `validate`: `rules`, `node-expr` and `shapes lint`.
//!
//! Each is a thin lane over one library entry point every other PurRDF host reaches too —
//! `purrdf_shapes::infer` / `purrdf_shapes::srl::infer`,
//! `purrdf_shapes::free_expression::evaluate` and `purrdf_shapes::lint::lint`, and for
//! `rules` and `node-expr` under `--xpath-regex` their selected-law twins
//! `purrdf_shapes::xpath::run_rules` and `purrdf_shapes::xpath::evaluate_free_expression` — so the
//! command line cannot disagree with Python, WebAssembly or the C ABI about what a rule
//! infers, what an expression evaluates to, or whether a shapes graph is well-formed. The
//! shapes document is read through [`crate::shapes_source`], the seam `validate` reads it
//! through, so `--import` folds the same `owl:imports` closure here as there.
//!
//! # `rules` writes the inference graph, not the closure
//!
//! `purrdf reason` materializes a CLOSURE — the input plus everything entailed. `rules`
//! writes the INFERENCE GRAPH, the triples the rule set inferred and nothing else: SHACL
//! 1.2 Inference Rules calls them "the inferred triples" and SPARQL 1.2 RL's `infer` is
//! defined to output exactly that graph. A caller who wants the union merges the two
//! documents; a caller who wants to know what the rules added would otherwise have to
//! subtract the input back out.
//!
//! # `shapes lint` exits like the certify verb it is
//!
//! A non-conforming `validate` exits **0**: the data graph is the thing judged, and "it does
//! not conform" is the answer. `shapes lint` judges the SHAPES graph, as a precondition of
//! every validation run against it, and a finding is a refusal of that graph — the position
//! `shacl verify` holds for a product that fails its certification. So a clean report
//! exits **0** and a report with a finding exits **1**, with the report written either way.

use purrdf::shapes::free_expression::{self, FreeExpression};
use purrdf::shapes::srl;
use purrdf::shapes::xpath::XPathValidationError;
use purrdf::shapes::{Inference, lint};
use purrdf_core::xsd_regex::xpath::{Limits, Profile};
use purrdf_rdf::{JsonLdSerializeOptions, SourceFormat};
use purrdf_validate::ExprSelector;

use crate::argv_documents::{
    ImportPair, ImportRole, import_readers, parse_import_pairs, refuse_shared_stdin,
    supplied_readers,
};
use crate::cli::{CliRdfFormat, LedgerTarget, ReportTarget, refuse_document_flags};
use crate::error::CliError;
use crate::rdf_imports::RdfImportPlan;
use crate::shapes_source::{
    read_shapes_document, resolve_shapes_graph, shapes_error, shapes_imports,
};
use crate::{format, ledger, report, sink, source};

/// The resolved `rules` flags.
pub(crate) struct RulesOptions<'a> {
    /// Raw supplied time, decoded before any rule or data source is read.
    pub(crate) now: Option<&'a str>,
    /// Raw supplied initial rule-sequence seed.
    pub(crate) entropy_seed: Option<&'a str>,
    /// `--shapes`: the shapes graph whose rules run, or `-`.
    pub(crate) shapes: Option<&'a str>,
    /// `--shapes-from`.
    pub(crate) shapes_from: Option<CliRdfFormat>,
    /// `--shapes-base`.
    pub(crate) shapes_base: Option<&'a str>,
    /// `--shapes-graph`: the IRI the shapes graph is exposed under to SPARQL rules.
    pub(crate) shapes_graph: Option<&'a str>,
    /// The explicit override for the SHACL SPARQL rule dataset law.
    pub(crate) dataset_law: Option<purrdf::shapes::RuleDatasetLaw>,
    /// `--srl`: the SPARQL 1.2 RL rule set, or `-`.
    pub(crate) srl: Option<&'a str>,
    /// `--srl-base`.
    pub(crate) srl_base: Option<&'a str>,
    /// Grammar and scoping law for the root and its imports.
    pub(crate) srl_draft: srl::Draft,
    /// `--import IRI=FILE`, repeatable: the rule source's imports.
    pub(crate) imports: &'a [String],
    /// Per-IRI YAML-LD controls for declared RDF imports.
    pub(crate) import_yamlld_input_options: &'a [String],
    /// `--check[=LEVEL]`: check the `--srl` rule set to this level and evaluate nothing.
    pub(crate) check: Option<srl::CheckLevel>,
    /// `--explain`: where the proof goes, if anywhere.
    pub(crate) explain: ReportTarget,
    /// `--max-term-generating-rounds`.
    pub(crate) max_term_generating_rounds: Option<u64>,
    /// `--max-generated-terms`.
    pub(crate) max_generated_terms: Option<u64>,
    /// `--max-stored-facts`.
    pub(crate) max_stored_facts: Option<u64>,
    /// `--max-join-steps`.
    pub(crate) max_join_steps: Option<u64>,
    /// `--xpath-regex`: the dated native XPath pattern law every pattern the rules decide
    /// is evaluated under. `None` keeps the compatibility pattern engine.
    pub(crate) xpath_regex: Option<Profile>,
    /// `--from`: the data-graph format override.
    pub(crate) from: Option<CliRdfFormat>,
    /// YAML-LD Basic options for the primary data graph only.
    pub(crate) yamlld_input_options: Option<&'a std::path::Path>,
    /// Independent YAML-LD Basic options for the root shapes document only.
    pub(crate) shapes_yamlld_input_options: Option<&'a std::path::Path>,
    /// `--to`: the output format override.
    pub(crate) to: Option<CliRdfFormat>,
    /// `--base`: the data graph's parse base and the output's base.
    pub(crate) base: Option<&'a str>,
    /// The data-graph path `IN`, or `-`.
    pub(crate) input: &'a str,
    /// The output path `OUT`, or `-`.
    pub(crate) output: &'a str,
    /// Explicit JSON-LD/YAML-LD serialization configuration for a JSON-LD/YAML-LD `--to`.
    pub(crate) jsonld_options: Option<&'a JsonLdSerializeOptions>,
}

/// The rule source `rules` runs, decided from the command line before anything is read.
enum RuleSource<'a> {
    /// A SHACL shapes graph, and the IRI `--shapes-graph` exposes it under.
    Shapes {
        path: &'a str,
        format: SourceFormat,
        base: Option<String>,
        shapes_graph: Option<String>,
    },
    /// A SPARQL 1.2 RL rule set.
    Srl { path: &'a str, base: Option<String> },
}

/// Run the `rules` subcommand.
pub(crate) fn run_rules(
    options: &RulesOptions<'_>,
    ledger_target: &LedgerTarget,
    canonical: &mut crate::canonical::Request,
) -> Result<(), CliError> {
    if options.shapes_yamlld_input_options.is_some()
        && (options.shapes.is_none() || options.srl.is_some() || options.check.is_some())
    {
        return Err(CliError::Usage(
            "--shapes-yamlld-input-options requires --shapes and conflicts with --srl and --check"
                .to_owned(),
        ));
    }
    if !options.import_yamlld_input_options.is_empty()
        && (options.shapes.is_none() || options.srl.is_some() || options.check.is_some())
    {
        return Err(CliError::Usage(
            "--import-yamlld-input-options requires --shapes and conflicts with --srl and --check"
                .to_owned(),
        ));
    }
    let coordinates =
        purrdf_validate::query::CoordinateInputs::from_parts(options.now, options.entropy_seed)
            .map_err(|error| {
                let flag = match &error {
                    purrdf_validate::query::CoordinateInputError::Now(_) => "--now",
                    purrdf_validate::query::CoordinateInputError::EntropySeed(_) => {
                        "--entropy-seed"
                    }
                    _ => "rule coordinates",
                };
                CliError::Usage(format!("{flag}: {error}"))
            })?;
    if options.shapes_graph.is_some() && options.shapes.is_none() {
        return Err(CliError::Usage(
            "--shapes-graph names the graph a SHACL shapes graph's rules see the shapes graph \
             under, and a --srl rule set has no shapes graph: drop --shapes-graph, or run a \
             --shapes graph"
                .to_owned(),
        ));
    }
    if let Some(level) = options.check {
        if options.yamlld_input_options.is_some() {
            return Err(CliError::Usage(
                "--check reads no data and cannot consume --yamlld-input-options".to_owned(),
            ));
        }
        if options.now.is_some() || options.entropy_seed.is_some() {
            return Err(CliError::Usage(
                "--check executes no rules and cannot consume --now or --entropy-seed".to_owned(),
            ));
        }
        return run_srl_check(options, level, ledger_target);
    }
    let srl_pairs = if options.srl.is_some() {
        parse_import_pairs(options.imports, ImportRole::RULE_SET)?
    } else {
        Vec::new()
    };
    let mut readers = vec![("IN".to_owned(), options.input)];
    readers.extend(supplied_readers(&[
        ("--shapes", options.shapes),
        ("--srl", options.srl),
    ]));
    readers.extend(import_readers(srl_pairs.iter().copied()));
    refuse_shared_stdin(&readers)?;
    let import_plan = RdfImportPlan::prepare(
        if options.shapes.is_some() {
            options.imports
        } else {
            &[]
        },
        options.import_yamlld_input_options,
        ImportRole::SHAPES_GRAPH,
        None,
    )?;
    let data_format = format::resolve(options.from, options.input)?;
    let input_options = options
        .yamlld_input_options
        .map(|path| source::read_yamlld_input_options(path, &[data_format]))
        .transpose()?;
    let shapes_input_options = options
        .shapes_yamlld_input_options
        .map(|controls| {
            let path = options.shapes.ok_or_else(|| {
                CliError::Usage("--shapes-yamlld-input-options requires --shapes".to_owned())
            })?;
            source::read_yamlld_input_options(
                controls,
                &[format::resolve(options.shapes_from, path)?],
            )
        })
        .transpose()?;
    let target_format = format::resolve_target(options.to, options.output, "the --to target")?;
    format::refuse_unconsumable_base(
        options.base,
        &[
            format::BaseUse::parse(data_format, "the --from data graph"),
            format::BaseUse::serialize(target_format, "the --to target"),
        ],
    )?;
    sink::validate_jsonld_options(target_format, options.jsonld_options)?;
    let rule_source = match (options.shapes, options.srl) {
        (Some(path), None) => {
            let format = format::resolve(options.shapes_from, path)?;
            let base = crate::validate::shapes_document_base(path, format, options.shapes_base)?;
            let shapes_graph = resolve_shapes_graph(options.shapes_graph, base.as_deref())?;
            RuleSource::Shapes {
                path,
                format,
                base,
                shapes_graph,
            }
        }
        (None, Some(path)) => RuleSource::Srl {
            path,
            base: srl_base(path, options.srl_base)?,
        },
        // the argument parser makes exactly one of the two required; reported rather than unwrapped,
        // because an unreachable panic in a CLI is a crash report.
        _ => {
            return Err(CliError::Usage(
                "exactly one of --shapes (a SHACL shapes graph) or --srl (a SPARQL 1.2 RL rule \
                 set) is required"
                    .to_owned(),
            ));
        }
    };

    let data = source::load_dataset(
        options.input,
        data_format,
        options.base,
        input_options.as_deref(),
        canonical,
    )?;
    let mut diagnostics: Vec<lint::MandatoryDiagnostic> = Vec::new();
    let limits = purrdf::shapes::RuleLimits {
        max_term_generating_rounds: options.max_term_generating_rounds,
        max_generated_terms: options.max_generated_terms,
        max_stored_facts: options.max_stored_facts,
        max_join_steps: options.max_join_steps,
    };
    let execution = coordinates.into_rule_options(&limits, cli_limit_knobs());
    let execution = match options.dataset_law {
        Some(law) => execution.with_dataset_law(law),
        None => execution,
    };
    let inference: Inference = match &rule_source {
        RuleSource::Shapes {
            path,
            format,
            base,
            shapes_graph,
        } => {
            let root = read_shapes_document(
                path,
                *format,
                base.as_deref(),
                "--shapes",
                shapes_input_options.as_deref(),
                canonical,
            )?;
            let table = shapes_imports(&root, &import_plan, canonical)?;
            let shapes = purrdf::shapes::shapes::from_dataset_with_base(
                &root.dataset,
                None,
                &root.prefixes,
                None,
                shapes_graph.clone(),
                &table,
            )
            .map_err(|error| {
                shapes_error(error, &format!("--shapes {path}"), &root, "--shapes-base")
            })?;
            diagnostics = shapes.mandatory_diagnostics().to_vec();
            rules_run(
                purrdf::shapes::RuleSource::Shapes(&shapes),
                data.as_ref(),
                &execution,
                options.xpath_regex,
                &format!("--shapes {path}"),
            )?
        }
        RuleSource::Srl { path, base } => {
            let document = check_srl(
                path,
                base.as_deref(),
                &srl_pairs,
                options.srl_draft,
                srl::CheckLevel::Stratified,
            )?
            .into_document();
            rules_run(
                purrdf::shapes::RuleSource::Srl(&document),
                data.as_ref(),
                &execution,
                options.xpath_regex,
                &format!("--srl {path}"),
            )?
        }
    };

    eprintln!(
        "purrdf-execution {}",
        purrdf_validate::query::rule_execution_receipt_json(inference.coordinates())
    );
    let inferred = inference.inferred_dataset()?;
    let ledger = sink::write_rdf(
        &*inferred,
        options.output,
        target_format,
        options.base,
        data_format.loss_codec_name(),
        options.jsonld_options,
        canonical,
    )?;
    eprintln!("rules inferred {}", inference.inferred().len());
    // A shapes graph's mandatory diagnostics — every empty `sh:in` / `sh:xone` list — as
    // every run reports them (`validate` writes the same lines); a SPARQL 1.2 RL rule set
    // has no shapes graph and none.
    for diagnostic in &diagnostics {
        eprintln!("shacl diagnostic {diagnostic}");
    }
    if options.explain.is_requested() {
        report::surface_rendered(&options.explain, &inference.proof_text(), canonical)?;
    }
    ledger::surface(ledger_target, &ledger)
}

/// Run `source` over `data`, under the `--xpath-regex` law when one was named
/// ([`purrdf::shapes::xpath::run_rules`]) and the compatibility pattern engine otherwise.
///
/// A refusal of the rule run itself is reported after `context`, the flag naming the rule
/// source, under either law; a refusal only the selected law raises — a native pattern
/// resource withheld, or a rule query's operational diagnostic — names the law instead.
fn rules_run(
    source: purrdf::shapes::RuleSource<'_>,
    data: &purrdf_core::RdfDataset,
    options: &purrdf::shapes::RuleOptions,
    xpath_regex: Option<Profile>,
    context: &str,
) -> Result<Inference, CliError> {
    let refusal = |error| {
        emit_rule_failure(&error);
        CliError::retain(|m| {
            Ok(CliError::RuleEvaluation {
                context: m.string(context)?,
                cause: m.boxed(error)?,
            })
        })
    };
    let Some(profile) = xpath_regex else {
        return purrdf::shapes::run_rules_with_options(source, data, options).map_err(refusal);
    };
    purrdf::shapes::xpath::run_rules_with_options(source, data, options, profile, Limits::new())
        .map_err(|error| {
            if let XPathValidationError::Shapes(error) = error {
                return refusal(error);
            }
            if let XPathValidationError::RuleExecution { coordinates, .. } = &error {
                eprintln!(
                    "purrdf-execution {}",
                    purrdf_validate::query::rule_execution_receipt_json(coordinates)
                );
            }
            xpath_regex_error(profile, error)
        })
}

fn emit_rule_failure(error: &purrdf::shapes::ShapesError) {
    if let Some(coordinates) = error.execution_coordinates() {
        eprintln!(
            "purrdf-execution {}",
            purrdf_validate::query::rule_execution_receipt_json(coordinates)
        );
    }
}

/// A refusal only the `--xpath-regex` law raises, as the runtime failure (exit 1) it
/// reports: the law's stable name, then the engine's own typed cause — the spelling
/// `validate --xpath-regex` gives the same refusal.
fn xpath_regex_error(profile: Profile, error: XPathValidationError) -> CliError {
    CliError::retain(|m| {
        Ok(CliError::RuleEvaluation {
            context: format!("--xpath-regex {}", profile.name()),
            cause: m.boxed(error)?,
        })
    })
}

/// The rule-evaluation limits' knobs, as this command spells them.
fn cli_limit_knobs() -> purrdf::shapes::LimitKnobs {
    purrdf::shapes::LimitKnobs::new(
        "--max-term-generating-rounds",
        "--max-generated-terms",
        "--max-stored-facts",
        "--max-join-steps",
    )
}

/// Read `path` (or stdin) as UTF-8 text.
fn utf8_text(path: &str, flag: &str) -> Result<String, CliError> {
    String::from_utf8(source::read_bytes(path)?)
        .map_err(|error| CliError::Runtime(format!("{flag} {path}: not UTF-8 text: {error}")))
}

/// The base a `--srl` rule set parses under: `--srl-base`, else the file's `file://`
/// retrieval IRI; stdin has none.
fn srl_base(path: &str, srl_base: Option<&str>) -> Result<Option<String>, CliError> {
    Ok(match srl_base {
        Some(base) => Some(base.to_owned()),
        None if path == "-" => None,
        None => Some(source::retrieval_base_iri(path)?),
    })
}

/// `rules --srl FILE --check[=LEVEL]`: check the rule set to `level` through the one
/// check-only entry point every PurRDF host exposes (`purrdf_shapes::srl::check`), with
/// the `--import` table a run would use, read no data graph, evaluate nothing, and write
/// the one-line summary to stdout.
fn run_srl_check(
    options: &RulesOptions<'_>,
    level: srl::CheckLevel,
    ledger_target: &LedgerTarget,
) -> Result<(), CliError> {
    refuse_text_report_flags("rules --check", ledger_target, options.jsonld_options)?;
    // the argument parser makes `--check` require `--srl`; reported rather than unwrapped, because an
    // unreachable panic in a CLI is a crash report.
    let Some(path) = options.srl else {
        return Err(CliError::Usage(
            "--check checks a SPARQL 1.2 RL rule set, and names none without --srl; a SHACL \
             shapes graph is checked with `purrdf shapes lint`"
                .to_owned(),
        ));
    };
    let pairs = parse_import_pairs(options.imports, ImportRole::RULE_SET)?;
    let base = srl_base(path, options.srl_base)?;
    let checked = check_srl(path, base.as_deref(), &pairs, options.srl_draft, level)?;
    println!("--srl {path}: {}", checked.summary());
    Ok(())
}

/// Read the `--srl` rule set and its `--import` pairs, and check it to `level` through
/// `purrdf_shapes::srl::check` — the static checks a run applies before it evaluates
/// ([`srl::CheckLevel::Stratified`]) and the check-only entry point alike, so `--check`
/// refuses exactly what a run refuses. Every pair's file is read and the table they make
/// is resolved exactly as the Python, WebAssembly and C hosts resolve theirs. An import no
/// pair names is refused (exit 1) with the pair that resolves it, and a pair the closure
/// never reaches is refused as unused (exit 2): it would be read and never used.
fn check_srl(
    path: &str,
    base: Option<&str>,
    pairs: &[ImportPair<'_>],
    draft: srl::Draft,
    level: srl::CheckLevel,
) -> Result<srl::CheckedRuleSet, CliError> {
    let text = utf8_text(path, "--srl")?;
    let texts = pairs
        .iter()
        .map(|pair| utf8_text(pair.path, &format!("--import {}", pair.iri)))
        .collect::<Result<Vec<String>, CliError>>()?;
    let table: Vec<(&str, &str)> = pairs
        .iter()
        .zip(&texts)
        .map(|(pair, text)| (pair.iri, text.as_str()))
        .collect();
    draft.check(&text, base, &table, level).map_err(|error| {
        let message = match &error {
            srl::SrlError::UnreachedImports { iris } => {
                let specs: Vec<&str> = pairs
                    .iter()
                    .filter(|pair| iris.iter().any(|unreached| unreached == pair.iri))
                    .map(|pair| pair.spec)
                    .collect();
                format!(
                    "--import {}: the rule set's import closure never reaches {}, so {} would be \
                 read and never used. Remove {}",
                    specs.join(" --import "),
                    iris.iter()
                        .map(|iri| format!("<{iri}>"))
                        .collect::<Vec<_>>()
                        .join(", "),
                    if iris.len() == 1 {
                        "this document"
                    } else {
                        "these documents"
                    },
                    if iris.len() == 1 {
                        "the pair"
                    } else {
                        "the pairs"
                    },
                )
            }
            srl::SrlError::Import {
                iri,
                cause: srl::ImportRefusal::MissingEntry,
            } => format!(
                "--srl {path}: SPARQL 1.2 RL import <{iri}> failed: no --import pair resolves \
                 it, and PurRDF fetches nothing the operator did not name; pass \
                 `--import {iri}=FILE`"
            ),
            other => format!("--srl {path}: {other}"),
        };
        CliError::retain(|m| {
            Ok(CliError::RuleCheck {
                path: m.string(path)?,
                message,
                cause: m.boxed(error)?,
            })
        })
    })
}

/// The resolved `node-expr` flags.
pub(crate) struct NodeExprOptions<'a> {
    /// `--shapes`: the shapes graph carrying the expression, or `-`.
    pub(crate) shapes: &'a str,
    /// `--shapes-from`.
    pub(crate) shapes_from: Option<CliRdfFormat>,
    /// `--shapes-base`.
    pub(crate) shapes_base: Option<&'a str>,
    /// `--import IRI=FILE`, repeatable.
    pub(crate) imports: &'a [String],
    /// Per-IRI YAML-LD controls for declared RDF imports.
    pub(crate) import_yamlld_input_options: &'a [String],
    /// The expression selector: `--expr`, `--expr-at`/`--expr-via`, `--expr-turtle` or
    /// `--expr-turtle-file`.
    pub(crate) expr: ExprFlags<'a>,
    /// `--focus`.
    pub(crate) focus: &'a str,
    /// `--scope NAME=TERM`, repeatable.
    pub(crate) scope: &'a [String],
    /// Explicit dated SHACL law for standalone node-expression evaluation.
    pub(crate) shacl_profile: Option<&'a str>,
    /// `--xpath-regex`: the dated native XPath pattern law every pattern the expression
    /// decides is evaluated under. `None` keeps the compatibility pattern engine.
    pub(crate) xpath_regex: Option<Profile>,
    /// `--from`.
    pub(crate) from: Option<CliRdfFormat>,
    /// YAML-LD Basic options for the primary data graph only.
    pub(crate) yamlld_input_options: Option<&'a std::path::Path>,
    /// Independent YAML-LD Basic options for the root shapes document only.
    pub(crate) shapes_yamlld_input_options: Option<&'a std::path::Path>,
    /// `--base`.
    pub(crate) base: Option<&'a str>,
    /// The data-graph path `IN`, or `-`.
    pub(crate) input: &'a str,
    /// The output path `OUT`, or `-`.
    pub(crate) output: &'a str,
}

/// The `node-expr` expression-selector flags, of which the argument parser admits exactly one form.
pub(crate) struct ExprFlags<'a> {
    /// `--expr`.
    pub(crate) expr: Option<&'a str>,
    /// `--expr-at`.
    pub(crate) expr_at: Option<&'a str>,
    /// `--expr-via`, repeatable, in order.
    pub(crate) expr_via: &'a [String],
    /// `--expr-turtle`.
    pub(crate) expr_turtle: Option<&'a str>,
    /// `--expr-turtle-file`.
    pub(crate) expr_turtle_file: Option<&'a str>,
}

impl ExprFlags<'_> {
    /// The flags as the operator wrote them, for a diagnostic's context.
    fn spelled(&self) -> String {
        if let Some(expr) = self.expr {
            return format!("--expr {expr}");
        }
        if let Some(node) = self.expr_at {
            let mut out = format!("--expr-at {node}");
            for predicate in self.expr_via {
                out.push_str(" --expr-via ");
                out.push_str(predicate);
            }
            return out;
        }
        if let Some(path) = self.expr_turtle_file {
            return format!("--expr-turtle-file {path}");
        }
        "--expr-turtle".to_owned()
    }
}

/// Run the `node-expr` subcommand.
pub(crate) fn run_node_expr(
    options: &NodeExprOptions<'_>,
    ledger_target: &LedgerTarget,
    jsonld_options: Option<&JsonLdSerializeOptions>,
    canonical: &mut crate::canonical::Request,
) -> Result<(), CliError> {
    let shacl_profile =
        purrdf_validate::requested_shacl_profile(options.shacl_profile, options.xpath_regex)
            .map_err(|error| CliError::Usage(error.to_string()))?;
    refuse_text_report_flags("node-expr", ledger_target, jsonld_options)?;
    refuse_shared_stdin(&[
        ("IN".to_owned(), options.input),
        ("--shapes".to_owned(), options.shapes),
    ])?;
    let data_format = format::resolve(options.from, options.input)?;
    let import_plan = RdfImportPlan::prepare(
        options.imports,
        options.import_yamlld_input_options,
        ImportRole::SHAPES_GRAPH,
        None,
    )?;
    let input_options = options
        .yamlld_input_options
        .map(|path| source::read_yamlld_input_options(path, &[data_format]))
        .transpose()?;
    format::refuse_unconsumable_base(
        options.base,
        &[format::BaseUse::parse(data_format, "the --from data graph")],
    )?;
    let shapes_format = format::resolve(options.shapes_from, options.shapes)?;
    let shapes_input_options = options
        .shapes_yamlld_input_options
        .map(|path| source::read_yamlld_input_options(path, &[shapes_format]))
        .transpose()?;
    let shapes_base =
        crate::validate::shapes_document_base(options.shapes, shapes_format, options.shapes_base)?;
    // Every argv term is decided before a document is read: a malformed one is the command
    // line's fault.
    let context = options.expr.spelled();
    let via: Vec<&str> = options.expr.expr_via.iter().map(String::as_str).collect();
    let argv_selector = match (
        options.expr.expr,
        options.expr.expr_at,
        options.expr.expr_turtle,
    ) {
        (Some(expr), _, _) => Some(ExprSelector::Node(expr)),
        (None, Some(node), _) => Some(ExprSelector::At { node, via: &via }),
        (None, None, Some(text)) => Some(ExprSelector::Turtle(text)),
        (None, None, None) => None,
    };
    let argv_selector = argv_selector
        .map(|selector| selector.parse())
        .transpose()
        .map_err(|error| CliError::Usage(format!("{context}: {error}")))?;
    if options.expr.expr_turtle_file == Some("-") {
        return Err(CliError::Usage(
            "--expr-turtle-file -: stdin is IN's or --shapes'; write the expression to a \
             file, or pass it with --expr-turtle"
                .to_owned(),
        ));
    }
    let focus = free_expression::parse_term(options.focus)
        .map_err(|error| CliError::Usage(format!("--focus {error}")))?;
    let scope = options
        .scope
        .iter()
        .map(|binding| {
            let (name, term) = purrdf_validate::parse_scope_binding(binding)
                .map_err(|error| CliError::Usage(format!("--scope {error}")))?;
            let term = free_expression::parse_term(term)
                .map_err(|error| CliError::Usage(format!("--scope {binding}: {error}")))?;
            Ok((name.to_owned(), term))
        })
        .collect::<Result<Vec<_>, CliError>>()?;

    let root_document = read_shapes_document(
        options.shapes,
        shapes_format,
        shapes_base.as_deref(),
        "--shapes",
        shapes_input_options.as_deref(),
        canonical,
    )?;
    let table = shapes_imports(&root_document, &import_plan, canonical)?;
    let data = source::load_dataset(
        options.input,
        data_format,
        options.base,
        input_options.as_deref(),
        canonical,
    )?;
    let selector = match (argv_selector, options.expr.expr_turtle_file) {
        (Some(selector), _) => selector,
        (None, Some(path)) => {
            let text = String::from_utf8(source::read_bytes(path)?).map_err(|error| {
                CliError::Runtime(format!(
                    "--expr-turtle-file {path}: not UTF-8 text: {error}"
                ))
            })?;
            ExprSelector::Turtle(&text)
                .parse()
                .map_err(|error| CliError::Usage(format!("{context}: {error}")))?
        }
        (None, None) => {
            return Err(CliError::Usage(
                "name the expression with --expr, --expr-at, --expr-turtle or \
                 --expr-turtle-file"
                    .to_owned(),
            ));
        }
    };
    let selected = selector
        .select(
            &root_document.dataset,
            &root_document.prefixes,
            root_document.loaded.last().map(String::as_str),
        )
        .map_err(|error| CliError::Runtime(format!("{context}: {error}")))?;
    let expression = FreeExpression {
        shapes: &selected.shapes,
        prefixes: &root_document.prefixes,
        root: &selected.root,
        data: data.as_ref(),
        focus: &focus,
        scope: &scope,
        imports: &table,
    };
    let refused = |error| shapes_error(error, &context, &root_document, "--shapes-base");
    let evaluated = match (shacl_profile, options.xpath_regex) {
        (Some(profile), _) => free_expression::evaluate_with_profile(&expression, profile)
            .map_err(|error| match error {
                XPathValidationError::Shapes(error) => refused(error),
                other => CliError::Runtime(format!("--shacl-profile {profile}: {other}")),
            })?,
        (None, None) => free_expression::evaluate(&expression).map_err(refused)?,
        (None, Some(profile)) => {
            purrdf::shapes::xpath::evaluate_free_expression(&expression, profile, Limits::new())
                .map_err(|error| match error {
                    XPathValidationError::Shapes(error) => refused(error),
                    other => xpath_regex_error(profile, other),
                })?
        }
    };
    let mut text = String::new();
    for term in &evaluated.outputs {
        text.push_str(&term.to_string());
        text.push('\n');
    }
    sink::write_out_with_request(options.output, text.as_bytes(), canonical)?;
    eprintln!("node-expr outputs {}", evaluated.outputs.len());
    // The shapes graph's mandatory diagnostics, which every run reports: one `shacl
    // diagnostic RULE SHAPE` line each, exactly as `validate` and `rules` print them. They
    // change no output — the shapes graph is well-formed — so they go to stderr beside the
    // count, never into the output document.
    for diagnostic in &evaluated.diagnostics {
        eprintln!("shacl diagnostic {diagnostic}");
    }
    Ok(())
}

/// The resolved `shapes lint` flags.
pub(crate) struct LintOptions<'a> {
    /// YAML-LD Basic options for the root shapes document only.
    pub(crate) yamlld_input_options: Option<&'a std::path::Path>,
    /// `--from`: the shapes-graph format override.
    pub(crate) from: Option<CliRdfFormat>,
    /// `--base`: the shapes document's base.
    pub(crate) base: Option<&'a str>,
    /// `--import IRI=FILE`, repeatable.
    pub(crate) imports: &'a [String],
    /// Per-IRI YAML-LD controls for declared RDF imports.
    pub(crate) import_yamlld_input_options: &'a [String],
    /// `--box-role-vocab`.
    pub(crate) box_role_vocab: Option<&'a str>,
    /// `--shapes-graph`.
    pub(crate) shapes_graph: Option<&'a str>,
    /// The shapes-graph path, or `-`.
    pub(crate) input: &'a str,
    /// The report path `OUT`, or `-`.
    pub(crate) output: &'a str,
}

/// Run the `shapes lint` subcommand.
pub(crate) fn run_lint(
    options: &LintOptions<'_>,
    ledger_target: &LedgerTarget,
    jsonld_options: Option<&JsonLdSerializeOptions>,
    canonical: &mut crate::canonical::Request,
) -> Result<(), CliError> {
    refuse_text_report_flags("shapes lint", ledger_target, jsonld_options)?;
    let format = format::resolve(options.from, options.input)?;
    let import_plan = RdfImportPlan::prepare(
        options.imports,
        options.import_yamlld_input_options,
        ImportRole::SHAPES_GRAPH,
        None,
    )?;
    let input_options = options
        .yamlld_input_options
        .map(|path| source::read_yamlld_input_options(path, &[format]))
        .transpose()?;
    let base = match format {
        SourceFormat::Native(native) => {
            source::effective_base(options.input, native, options.base)?
        }
        SourceFormat::Pack | SourceFormat::Gts => match options.base {
            None => None,
            Some(base) => {
                return Err(CliError::Usage(format!(
                    "--base {base}: the shapes input {} is a container, which stores resolved \
                     IRIs and has no document base to set. Drop --base, or give an RDF text \
                     document",
                    options.input
                )));
            }
        },
        _ => {
            return Err(format::unsupported_format(format, "the shapes input"));
        }
    };
    let shapes_graph = resolve_shapes_graph(options.shapes_graph, base.as_deref())?;
    let root = read_shapes_document(
        options.input,
        format,
        base.as_deref(),
        "shapes lint",
        input_options.as_deref(),
        canonical,
    )?;
    let table = shapes_imports(&root, &import_plan, canonical)?;
    let report = lint::lint(
        &root.dataset,
        &root.prefixes,
        options
            .box_role_vocab
            .map(purrdf::shapes::model::BoxRoleVocab::for_namespace),
        shapes_graph,
        &table,
    )
    .map_err(|error| shapes_error(error, "shapes lint", &root, "--base"))?;
    sink::write_out_with_request(options.output, report.render().as_bytes(), canonical)?;
    eprintln!("shapes lint clean {}", report.is_clean());
    eprintln!("shapes lint findings {}", report.findings());
    if report.is_clean() {
        return Ok(());
    }
    Err(CliError::Runtime(format!(
        "{}: the shapes graph carries {} finding(s) — see the report",
        options.input,
        report.findings()
    )))
}

/// Refuse the two global document flags, which name an RDF serialization a text-report
/// command does not run: an unrefused one would be accepted and silently do nothing.
fn refuse_text_report_flags(
    command: &str,
    ledger_target: &LedgerTarget,
    jsonld_options: Option<&JsonLdSerializeOptions>,
) -> Result<(), CliError> {
    refuse_document_flags(
        ledger_target,
        jsonld_options,
        &format!(
            "--loss-ledger records what an RDF serialization dropped, and `{command}` runs none: \
             its answer is line-oriented text. There is no ledger to surface"
        ),
        &format!(
            "--jsonld-options configures a JSON-LD/YAML-LD serializer, and `{command}` runs \
             none: its answer is line-oriented text, not JSON-LD"
        ),
    )
}
