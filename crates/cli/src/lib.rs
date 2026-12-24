// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The `purrdf` command-line interface.
//!
//! A single `Source → [transform] → Sink` pipeline with subcommands:
//!
//! * `glob` — match a literal or explicitly selected IRI lexical surface using a
//!   compiled Unicode glob and caller-stated work allowance;
//! * `convert` — transcode RDF between the native syntaxes and the pack container;
//! * `query` — evaluate a SPARQL query over an RDF or pack source;
//! * `update` — atomically apply a SPARQL UPDATE to an RDF source;
//! * `reason` — materialize an entailment regime's closure over a source graph;
//! * `entails` — decide whether a premise entails a conclusion, or answer a basic
//!   graph pattern's certain answers, under an entailment regime;
//! * `consistency` — decide whether an OWL-Direct ontology has a model at all;
//! * `validate` — decide a data graph against a SHACL shapes graph, emitting the W3C
//!   validation report (or its SARIF 2.1.0 projection);
//! * `shex` — decide RDF nodes against a ShEx 2.1 schema through a query shape map,
//!   emitting the ShapeMap specification's result shape map;
//! * `describe` — extract the Symmetric Concise Bounded Description of one or more
//!   resources;
//! * `shape` — print aggregate figures about a dataset as one JSON document;
//! * `project` — materialize a deterministic graph/tabular carrier archive;
//! * `lift` — reconstruct RDF from a strict bidirectional carrier;
//! * `pack` — operate on the binary pack container directly; its `verify` verb runs
//!   the full canonical-identity integrity check over a pack and prints the pack's
//!   digest. This is the SAME unconditional verification every read/reason path
//!   already performs when it opens a pack, surfaced as an explicit standalone verb —
//!   additive, never a substitute for that on-open check.
//! * `shacl` — write, corroborate and read back a PREPARED SHACL shapes product: the
//!   parse-and-compile work `validate` performs on every run, done once and written to a
//!   digest-chained container that `validate --shapes-product` restores. `pack` writes
//!   one, `verify` runs the codec's cold-path canonical certification over one, and
//!   `explain` decodes what one says it was compiled from without admitting it — see
//!   the `shacl` module for why an untrusted product is an admission boundary rather than a cache.
//! * `rules` — run the SHACL 1.2 rules of a shapes graph, or a SPARQL 1.2 RL rule set,
//!   over a data graph and write the inference graph, with the proof of every inferred
//!   triple under `--explain`;
//! * `node-expr` — evaluate one node expression of a shapes graph against a focus node;
//! * `shapes` — shapes-graph authoring tools; its `lint` verb certifies a shapes graph
//!   cold: the loader's verdict, the W3C `shacl-shacl.ttl` results and every function
//!   call's binding — see `shapes_tools`.
//!
//! `reason` and `entails` are the two halves of entailment and neither is the
//! other: `reason` computes a CLOSURE, which is what a caller wants who will go on
//! asking many questions of one premise, and `entails` decides ONE question, which
//! is not the membership test in that closure it looks like — see
//! the `entails` module for why. `consistency` is the question neither of those two can
//! answer: an inconsistent ontology has no closure for `reason` to materialize and
//! no closure for `entails` to decide a conclusion against, so it is its own
//! subcommand rather than a mode of either — see the `consistency` module.
//!
//! `validate` and `shex` are the two SHAPE languages, and neither is the other's
//! dialect: SHACL decides a data graph against target-selected focus nodes and answers
//! with an RDF validation report, while ShEx decides a caller-supplied `(node, shape)`
//! shape map and answers with a result shape map. Neither entails anything — see
//! the `validate` and `shex` modules for what each refuses rather than answering weakly.
//! `describe` is the one verb that transforms without deciding: it extracts a resource's
//! Symmetric Concise Bounded Description through the same `Describer` SPARQL `DESCRIBE`
//! evaluates to — see the `describe` module for why that earns a verb.
//!
//! plus the global `--loss-ledger` flag, which surfaces the machine-readable
//! loss ledger for a conversion, projection, or lift, and the `--report` flag the
//! four reasoning subcommands carry, which surfaces the reasoning certificate:
//! which rules fired, which constructs the run could not fully handle, what it
//! cost, and the contract hash of the calculus that produced the closure.
//!
//! Exit codes: the argument parser rejects a malformed command line with **2**; the pipeline maps
//! its own failures the same way — usage errors → **2**, every other runtime
//! failure → **1** (see `CliError` in the `error` module). Nothing is swallowed: the error's
//! message is printed to stderr and its category becomes the process exit code.
//! A `query` or `update` whose caller-set governor tripped is not a failure and exits
//! **3**. A query carries its certified answers on stdout; an update emits no dataset
//! because the mutation was not applied — see `CliOutcome` in the `error` module. `consistency`
//! reuses the same **3**, for the same reason, when its answer is `unknown`: the
//! hypertableau reached its round cap rather than saturating, and `true`/`false` both
//! exit **0** as decided verdicts. `validate` reuses it once more when a SHACL-SPARQL
//! governor stopped a validation, and writes NO report when it does — the engine
//! deliberately has no partial-report outcome, because every SHACL constraint is a
//! negative claim and a truncated solution bag cannot license one.
//!
//! A DECIDED negative verdict is never an exit code in this binary. A `false` ASK, a
//! `not-entailed` conclusion, an inconsistent ontology, a non-conforming SHACL data
//! graph and a nonconformant ShEx node all exit **0** and put the answer on stdout: the
//! run did exactly what it was asked to, and mapping "the answer is no" onto a failure
//! code would put it in the same bucket as a corrupt pack. `validate` and `shex` also
//! write their one-line verdict to **stderr**, unconditionally, so a shell can branch on
//! it without parsing the RDF or JSON artifact stdout must stay.
//!
//! Optimization guide: <https://blackcat-informatics.github.io/purrdf/guides/crates/cli.html>

mod argv_documents;
mod canonical;
mod cli;
mod consistency;
mod convert;
mod describe;
mod entails;
mod error;
#[cfg(target_os = "linux")]
pub mod files_host;
mod fingerprint;
mod format;
mod glob;
#[cfg(target_os = "linux")]
mod glob_host;
mod glob_rdf;
pub use glob_rdf::Failure as GlobRdfFailure;
mod document_expansion;
mod governors;
pub mod immutable;
mod ingest;
mod ledger;
#[cfg(target_os = "linux")]
pub mod mmap;
mod pack;
mod path_relation;
mod premise_imports;
mod projection;
mod query;
mod rdf_imports;
mod reason;
mod report;
mod serve;
mod shacl;
mod shape;
mod shape_suppress;
mod shapes_source;
mod shapes_tools;
mod shex;
mod sink;
mod snapshot_query;
mod source;
mod update;
mod validate;
mod word_id;

#[cfg(test)]
mod round_trip;
mod yaml_source;
pub use source::RawReadError;
pub use word_id::Failure as WordIdFailure;
pub use yaml_source::Failure as YamlSourceFailure;

// The one derivation of a filesystem input's RFC-8089 `file://` retrieval IRI, re-exported
// so the integration tests assert against the pipeline's own function instead of keeping a
// second transcription of it that can silently diverge per platform.
pub use crate::source::file_retrieval_iri;

use std::fs::File;
use std::io::Read as _;

use purrdf_rdf::{JsonLdContextLimits, JsonLdSerializeOptions};

use crate::cli::{
    Cli, CliRdfFormat, Command, ConsistencyArgs, ConvertArgs, DescribeArgs, DocumentCompactArgs,
    DocumentExpandArgs, DocumentFlattenArgs, DocumentFrameArgs, FingerprintArgs, GeoArgs, GlobArgs,
    GlobSetArgs, LiftArgs, NodeExprArgs, PackCommand, ProjectArgs, QueryArgs, ReasonArgs,
    ReportTarget, RulesArgs, ShaclCommand, ShapesCommand, ShexArgs, UpdateArgs, ValidateArgs,
};
use crate::error::{CliError, CliOutcome};
use crate::governors::GovernorFlags;

/// How a command line that does not run a command ends the process: help and version on
/// standard output with status 0, a usage error on standard error with status 2.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandLineExit {
    /// The process exit status.
    pub status: i32,
    /// The text for standard output.
    pub stdout: String,
    /// The text for standard error.
    pub stderr: String,
}

impl From<&purrdf_args::Outcome> for CommandLineExit {
    fn from(outcome: &purrdf_args::Outcome) -> Self {
        let (stdout, stderr) = match outcome {
            purrdf_args::Outcome::Help(text) | purrdf_args::Outcome::Version(text) => {
                (text.clone(), String::new())
            }
            purrdf_args::Outcome::HelpRequired(text) => (String::new(), text.clone()),
            purrdf_args::Outcome::Usage(error) => (String::new(), error.to_string()),
        };
        Self {
            status: outcome.exit_code(),
            stdout,
            stderr,
        }
    }
}

/// Reads `argv`, which excludes the program name, as a `purrdf` command line without
/// running it. Nothing is read from the environment or the filesystem.
///
/// # Errors
///
/// Returns how the process ends when the line asks for help or the version, or is refused
/// as a usage error.
pub fn check_command_line(argv: &[std::ffi::OsString]) -> Result<(), CommandLineExit> {
    cli::parse_argv(argv)
        .map(drop)
        .map_err(|outcome| CommandLineExit::from(&outcome))
}

/// Writes a parse outcome that ends the process and exits with its status.
fn exit_on_outcome(outcome: &purrdf_args::Outcome) -> ! {
    let exit = CommandLineExit::from(outcome);
    print!("{}", exit.stdout);
    eprint!("{}", exit.stderr);
    std::process::exit(exit.status)
}

/// The `purrdf` pipeline entry point: parse the command line, dispatch it, and map
/// the outcome to a process exit code.
///
/// The thin `main.rs` bin is exactly a call to this; keeping the whole pipeline in
/// the library is what makes it reachable by the crate's benchmarks (the pack input
/// path) and integration tests, not only by the binary.
pub fn run() {
    let parsed = match cli::parse_command_line() {
        Ok(parsed) => parsed,
        Err(outcome) => exit_on_outcome(&outcome),
    };
    match dispatch(&parsed) {
        // The ordinary success path returns, so stdout's own drop-time flush still
        // runs; every write the pipeline makes is already flushed by `sink::write_out`.
        Ok(CliOutcome::Complete) => {}
        // A tripped governor is not an error: the lane that tripped already wrote its
        // report to stderr; a query wrote its answers to stdout and an update wrote no
        // dataset. Only the exit code is left to carry.
        Ok(outcome) => std::process::exit(outcome.exit_code()),
        Err(error) => {
            eprintln!("purrdf: {error}");
            std::process::exit(error.exit_code());
        }
    }
}

/// Route a parsed command line to its subcommand, threading the decoded global
/// `--loss-ledger` target through.
///
/// Every arm but `query` and `update` reports [`CliOutcome::Complete`]: a governor bounds
/// a SPARQL evaluation or mutation, and the remaining subcommands run neither, so there
/// is no outcome of theirs a third exit code could describe.
/// The `--max-stored-facts` and `--max-join-steps` a materializing command states, with
/// the command line's own spelling for the knob a refusal names.
const fn cli_materialize_limits(
    max_stored_facts: Option<u64>,
    max_join_steps: Option<u64>,
    max_term_arena_bytes: Option<u64>,
) -> purrdf_validate::regime::MaterializeLimits {
    purrdf_validate::regime::MaterializeLimits {
        max_stored_facts,
        max_join_steps,
        max_term_arena_bytes,
        host: purrdf_validate::regime::RegimeHost::Cli,
    }
}

fn dispatch(cli: &Cli) -> Result<CliOutcome, CliError> {
    if matches!(cli.cmd, Command::Shape(_)) {
        refuse_shape_outputs(cli)?;
    }
    let mut canonical = canonical::Request::new(
        cli.canonical_search.as_deref(),
        cli.canonicalization_receipts.as_deref(),
    )?;
    let gts_read_limits = cli_gts_read_limits(cli)?;
    canonical.set_gts_read_limits(gts_read_limits);
    canonical.set_gts_authentication(cli_gts_authentication(cli, gts_read_limits)?);
    canonical.require_gts_capable_command(cli.cmd.accepts_gts_input())?;
    canonical.require_canonicalization_capable_command(cli.cmd.accepts_canonicalization())?;
    canonical.protect(&cli.canonical_paths())?;
    let result = dispatch_with_request(cli, &mut canonical);
    canonical.finish(result)
}

fn refuse_shape_outputs(cli: &Cli) -> Result<(), CliError> {
    if cli.canonical_search.is_some()
        || cli.canonicalization_receipts.is_some()
        || cli.loss_ledger.is_some()
        || cli.jsonld_options.is_some()
        || !cli.gts_trusted_key.is_empty()
        || cli.gts_expected_head.is_some()
        || cli.gts_signature_policy.is_some()
        || cli.gts_authentication_evidence
    {
        return Err(CliError::Usage(
            "shape accepts no receipt, loss ledger, JSON-LD or GTS authentication controls".into(),
        ));
    }
    Ok(())
}

fn cli_gts_read_limits(cli: &Cli) -> Result<source::GtsInputLimits, CliError> {
    use purrdf::gts::reader::GtsReadLimits;

    let snapshot = matches!(cli.cmd, Command::SnapshotQuery(_));
    let publication = snapshot || matches!(cli.cmd, Command::Serve(_));
    if publication
        && (cli.loss_ledger.is_some() || cli.jsonld_options.is_some() || cli.geo_profile.is_some())
    {
        return Err(CliError::Usage(
            "serve and snapshot-query accept no loss ledger, JSON-LD or geographic profile".into(),
        ));
    }
    if !publication && !cli.gts_safe_read && cli.gts_read_limit.is_empty() {
        return Ok(source::GtsInputLimits::default());
    }
    let mut limits = GtsReadLimits::DEFAULT;
    let mut requires_generation_one = false;
    let mut rows_override = false;
    let mut seen = Vec::with_capacity(cli.gts_read_limit.len());
    for setting in &cli.gts_read_limit {
        let Some((resource, raw_maximum)) = setting.split_once('=') else {
            return Err(CliError::Usage(format!(
                "--gts-read-limit expects RESOURCE=MAX, got {setting:?}"
            )));
        };
        if seen.contains(&resource) {
            return Err(CliError::Usage(format!(
                "--gts-read-limit names {resource:?} more than once"
            )));
        }
        let maximum = raw_maximum.parse::<usize>().map_err(|error| {
            CliError::Usage(format!(
                "--gts-read-limit {resource}: {raw_maximum:?} is not a host-sized unsigned decimal: {error}"
            ))
        })?;
        if raw_maximum != maximum.to_string() {
            return Err(CliError::Usage(format!(
                "--gts-read-limit {resource}: use canonical unsigned decimal, got {raw_maximum:?}"
            )));
        }
        if maximum == usize::MAX {
            return Err(CliError::Usage(format!(
                "--gts-read-limit {resource} must be finite"
            )));
        }
        if publication
            && !matches!(
                resource,
                "encoded-input-bytes" | "items" | "total-decoded-bytes" | "work"
            )
            && !(snapshot
                && matches!(
                    resource,
                    "encoded-frame-bytes" | "decoded-frame-bytes" | "metadata-entries" | "rows"
                ))
        {
            let extra = if snapshot {
                ", encoded-frame-bytes, decoded-frame-bytes, metadata-entries, rows"
            } else {
                ""
            };
            return Err(CliError::Usage(format!(
                "unsupported --gts-read-limit {resource} for this command. Supported resources are encoded-input-bytes, items, total-decoded-bytes, work{extra}"
            )));
        }
        match resource {
            "encoded-input-bytes" => limits.encoded_input_bytes = maximum,
            "items" => limits.items = maximum,
            "encoded-frame-bytes" => limits.encoded_frame_bytes = maximum,
            "decoded-frame-bytes" => limits.decoded_frame_bytes = maximum,
            "decoded-blob-bytes" => limits.decoded_blob_bytes = maximum,
            "total-decoded-bytes" => limits.total_decoded_bytes = maximum,
            "terms" => limits.terms = maximum,
            "rows" => {
                limits.rows = maximum;
                rows_override = true;
            }
            "metadata-entries" => limits.metadata_entries = maximum,
            "diagnostics" => limits.diagnostics = maximum,
            "work" => limits.work = maximum,
            _ => {
                return Err(CliError::Usage(format!(
                    "--gts-read-limit resource {resource:?} is unknown"
                )));
            }
        }
        requires_generation_one |= !matches!(
            resource,
            "encoded-input-bytes" | "items" | "total-decoded-bytes" | "rows"
        );
        seen.push(resource);
    }
    Ok(source::GtsInputLimits {
        legacy: limits,
        requires_generation_one,
        rows_override,
    })
}

fn cli_gts_authentication(
    cli: &Cli,
    limits: source::GtsInputLimits,
) -> Result<Option<purrdf::gts::AuthenticatedGtsPolicyV1>, CliError> {
    use purrdf::gts::{
        AuthenticatedGtsKeyAlgorithmV1, AuthenticatedGtsKeyV1, AuthenticatedGtsPolicyV1,
        AuthenticatedGtsSignaturePolicyV1, authenticated_gts_read_limits_v1,
    };

    let selected = !cli.gts_trusted_key.is_empty()
        || cli.gts_expected_head.is_some()
        || cli.gts_signature_policy.is_some()
        || cli.gts_authentication_evidence;
    if !selected {
        return Ok(None);
    }
    if cli.gts_signature_policy.as_deref() != Some("v1-all-trusted") {
        return Err(CliError::Usage(
            "authenticated GTS input requires --gts-signature-policy=v1-all-trusted".to_owned(),
        ));
    }
    if cli.gts_trusted_key.is_empty() {
        return Err(CliError::Usage(
            "authenticated GTS input requires at least one --gts-trusted-key".to_owned(),
        ));
    }
    if !cli.gts_authentication_evidence {
        return Err(CliError::Usage(
            "authenticated GTS input requires --gts-authentication-evidence".to_owned(),
        ));
    }
    if !cli.gts_safe_read {
        return Err(CliError::Usage(
            "authenticated GTS input requires --gts-safe-read so transport and parser limits are finite"
                .to_owned(),
        ));
    }
    let expected_head = cli.gts_expected_head.as_deref().ok_or_else(|| {
        CliError::Usage("authenticated GTS input requires --gts-expected-head".to_owned())
    })?;
    let expected_head_len = purrdf_hash::hex::decoded_len(expected_head).map_err(|error| {
        CliError::Usage(format!(
            "--gts-expected-head must be canonical lowercase hex: {error}"
        ))
    })?;
    if expected_head_len != 32 {
        return Err(CliError::Usage(
            "--gts-expected-head must contain exactly 32 bytes".to_owned(),
        ));
    }
    let mut decoded_expected_head = [0; 32];
    purrdf_hash::hex::decode_canonical_to_slice(expected_head, &mut decoded_expected_head)
        .map_err(|error| {
            CliError::Usage(format!(
                "--gts-expected-head must be canonical lowercase hex: {error}"
            ))
        })?;
    let mut resident = purrdf_lex::allocation::Resident;
    let mut memory = purrdf_lex::allocation::Memory::new(&mut resident);
    let mut keys = Vec::new();
    memory
        .reserve(&mut keys, cli.gts_trusted_key.len())
        .map_err(purrdf_core::RdfDiagnostic::from)?;
    for encoded in &cli.gts_trusted_key {
        let mut fields = encoded.split(':');
        let (Some(key_id), Some(algorithm), Some(public_key), None) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            return Err(CliError::Usage(format!(
                "--gts-trusted-key expects KEY_ID_HEX:ALGORITHM:PUBLIC_KEY_HEX, got {encoded:?}"
            )));
        };
        let algorithm = match algorithm {
            "ed25519" => AuthenticatedGtsKeyAlgorithmV1::Ed25519,
            "composite" => AuthenticatedGtsKeyAlgorithmV1::Composite,
            _ => {
                return Err(CliError::Usage(format!(
                    "--gts-trusted-key algorithm must be ed25519 or composite, got {algorithm:?}"
                )));
            }
        };
        let decode = |name: &str,
                      value: &str,
                      memory: &mut purrdf_lex::allocation::Memory<'_, _>| {
            let decoded_len = purrdf_hash::hex::decoded_len(value).map_err(|error| {
                CliError::Usage(format!(
                    "--gts-trusted-key {name} must be canonical lowercase hex: {error}"
                ))
            })?;
            let mut decoded = memory
                .collect(std::iter::repeat_n(0, decoded_len))
                .map_err(purrdf_core::RdfDiagnostic::from)?;
            purrdf_hash::hex::decode_canonical_to_slice(value, &mut decoded).map_err(|error| {
                CliError::Usage(format!(
                    "--gts-trusted-key {name} must be canonical lowercase hex: {error}"
                ))
            })?;
            Ok::<_, CliError>(decoded)
        };
        let key = AuthenticatedGtsKeyV1::new(
            decode("key identifier", key_id, &mut memory)?,
            algorithm,
            decode("public key", public_key, &mut memory)?,
        );
        memory
            .push(&mut keys, key)
            .map_err(purrdf_core::RdfDiagnostic::from)?;
    }
    let read_limits = authenticated_gts_read_limits_v1(limits.legacy);
    AuthenticatedGtsPolicyV1::new(
        keys,
        decoded_expected_head,
        AuthenticatedGtsSignaturePolicyV1::RequireAllTrusted,
        read_limits,
    )
    .map(Some)
    .map_err(CliError::AuthenticatedGtsPolicy)
}

fn dispatch_with_request(
    cli: &Cli,
    canonical: &mut canonical::Request,
) -> Result<CliOutcome, CliError> {
    if cli.geo_profile.is_some()
        && !matches!(
            &cli.cmd,
            Command::Geo(GeoArgs { .. })
                | Command::Query(QueryArgs { .. })
                | Command::Update(UpdateArgs { .. })
        )
    {
        return Err(CliError::Usage(
            "--geo-profile requires geo, query or update".to_owned(),
        ));
    }
    let geo = cli
        .geo_profile
        .as_ref()
        .map(|path| {
            let path = path
                .to_str()
                .ok_or_else(|| CliError::Usage("--geo-profile path is not UTF-8".to_owned()))?;
            let text = source::read_text(path, "geographic profile")?;
            purrdf_validate::geo::profile_from_str(&text)
                .map_err(|error| CliError::Usage(format!("--geo-profile: {error}")))
        })
        .transpose()?;
    let selected_geo = geo
        .as_ref()
        .unwrap_or(&purrdf_validate::geo::STANDARD_PROFILE);
    let ledger_target = cli.ledger_target();
    let jsonld_options = cli
        .jsonld_options
        .as_ref()
        .map(|path| {
            let limit = JsonLdContextLimits::default().max_options_bytes();
            let mut bytes = Vec::new();
            File::open(path)?
                .take(u64::try_from(limit).expect("options byte limit fits u64") + 1)
                .read_to_end(&mut bytes)?;
            if bytes.len() > limit {
                return Err(CliError::Runtime(format!(
                    "JSON-LD options document exceeds the {limit}-byte limit"
                )));
            }
            JsonLdSerializeOptions::from_json(&bytes).map_err(CliError::from)
        })
        .transpose()?;
    match &cli.cmd {
        Command::DocumentExpand(DocumentExpandArgs {
            request,
            input,
            output,
        })
        | Command::DocumentCompact(DocumentCompactArgs {
            request,
            input,
            output,
        })
        | Command::DocumentFlatten(DocumentFlattenArgs {
            request,
            input,
            output,
        }) => {
            let (operation, command) = match &cli.cmd {
                Command::DocumentExpand(DocumentExpandArgs { .. }) => (
                    purrdf_validate::document::Operation::Expand,
                    "document-expand",
                ),
                Command::DocumentCompact(DocumentCompactArgs { .. }) => (
                    purrdf_validate::document::Operation::Compact,
                    "document-compact",
                ),
                Command::DocumentFlatten(DocumentFlattenArgs { .. }) => (
                    purrdf_validate::document::Operation::Flatten,
                    "document-flatten",
                ),
                _ => unreachable!("the enclosing match selects document operations"),
            };
            cli::refuse_document_flags(
                &ledger_target,
                jsonld_options.as_ref(),
                &format!("{command} accepts no loss ledger"),
                &format!("{command} accepts no JSON-LD serialization options"),
            )?;
            document_expansion::run(operation, request, input, None, output, canonical)
        }
        Command::DocumentFrame(DocumentFrameArgs {
            request,
            input,
            frame,
            output,
        }) => {
            cli::refuse_document_flags(
                &ledger_target,
                jsonld_options.as_ref(),
                "document-frame accepts no loss ledger",
                "document-frame accepts no JSON-LD serialization options",
            )?;
            document_expansion::run(
                purrdf_validate::document::Operation::Frame,
                request,
                input,
                Some(frame),
                output,
                canonical,
            )
        }
        Command::YamlSource { command } => {
            cli::refuse_document_flags(
                &ledger_target,
                jsonld_options.as_ref(),
                "yaml-source accepts no loss ledger",
                "yaml-source accepts no JSON-LD options",
            )?;
            command.run(canonical)
        }
        Command::WordId { command } => {
            cli::refuse_document_flags(
                &ledger_target,
                jsonld_options.as_ref(),
                "word-id accepts no loss ledger",
                "word-id accepts no JSON-LD options",
            )?;
            word_id::run(command)?;
            Ok(CliOutcome::Complete)
        }
        Command::Fingerprint(FingerprintArgs {
            digest,
            symbols,
            max_bytes,
            max_work,
        }) => {
            cli::refuse_document_flags(
                &ledger_target,
                jsonld_options.as_ref(),
                "fingerprint presents a digest and has no RDF loss ledger",
                "fingerprint presents a digest and accepts no JSON-LD options",
            )?;
            fingerprint::run(digest, *symbols, *max_bytes, *max_work)?;
            Ok(CliOutcome::Complete)
        }
        Command::Shape(args) => {
            shape::run(args, canonical.gts_read_limits())?;
            Ok(CliOutcome::Complete)
        }
        Command::GlobRdf(args) => {
            cli::refuse_document_flags(
                &ledger_target,
                jsonld_options.as_ref(),
                "glob-rdf uses lossless Turtle or N-Triples and accepts no loss ledger",
                "glob-rdf accepts no JSON-LD options",
            )?;
            glob_rdf::run(args)?;
            Ok(CliOutcome::Complete)
        }
        Command::GlobFilesRdf(args) => {
            cli::refuse_document_flags(
                &ledger_target,
                jsonld_options.as_ref(),
                "glob-files-rdf uses lossless Turtle or N-Triples and accepts no loss ledger",
                "glob-files-rdf accepts no JSON-LD options",
            )?;
            glob_rdf::run_files(args)?;
            Ok(CliOutcome::Complete)
        }
        Command::GlobDescriptionRdf(args) => {
            cli::refuse_document_flags(
                &ledger_target,
                jsonld_options.as_ref(),
                "glob-description-rdf uses lossless Turtle or N-Triples and accepts no loss ledger",
                "glob-description-rdf accepts no JSON-LD options",
            )?;
            glob_rdf::run_description(args)?;
            Ok(CliOutcome::Complete)
        }
        Command::GlobSet(GlobSetArgs {
            value,
            patterns,
            mode,
            surface,
            max_work,
        }) => {
            cli::refuse_document_flags(
                &ledger_target,
                jsonld_options.as_ref(),
                "glob-set emits matching indices and has no RDF loss ledger",
                "glob-set emits matching indices and accepts no JSON-LD options",
            )?;
            glob::run_set(patterns, value, *mode, *surface, *max_work)?;
            Ok(CliOutcome::Complete)
        }
        Command::Glob(GlobArgs {
            pattern,
            value,
            mode,
            surface,
            max_work,
        }) => {
            cli::refuse_document_flags(
                &ledger_target,
                jsonld_options.as_ref(),
                "glob emits a match decision and has no RDF loss ledger",
                "glob emits a match decision and accepts no JSON-LD options",
            )?;
            glob::run(pattern, value, *mode, *surface, *max_work)?;
            Ok(CliOutcome::Complete)
        }
        Command::Geo(GeoArgs { input, output }) => {
            cli::refuse_document_flags(
                &ledger_target,
                jsonld_options.as_ref(),
                "geo emits a typed geographic record and has no RDF loss ledger",
                "geo emits a typed geographic record and accepts no JSON-LD options",
            )?;
            let text = source::read_text(input, "geographic request")?;
            let session = match geo {
                Some(profile) => purrdf_validate::geo::GeoSession::try_new(
                    profile,
                    purrdf::geo::ExecutionPolicy::geometry(),
                )
                .map_err(|error| CliError::Runtime(format!("geographic profile: {error}")))?,
                None => purrdf_validate::geo::GeoSession::default(),
            };
            let (response, success) = session
                .try_response(&text)
                .map_err(|error| CliError::Runtime(format!("geographic operation: {error}")))?;
            sink::write_out(output, response.as_bytes())?;
            if success {
                Ok(CliOutcome::Complete)
            } else {
                Err(CliError::Runtime(
                    "geographic operation refused; the typed response contains the reason"
                        .to_owned(),
                ))
            }
        }
        Command::Convert(ConvertArgs {
            yamlld_input_options,
            from,
            inputs,
            transport,
            to,
            base,
            entailment,
            rules,
            report,
            max_stored_facts,
            max_join_steps,
            max_term_arena_bytes,
            imports,
            import_yamlld_input_options,
            canonical: canonical_output,
            input,
            output,
        }) => convert::run(
            &convert::ConvertOptions {
                yamlld_input_options: yamlld_input_options.as_deref(),
                from: *from,
                to: *to,
                inputs,
                transport: transport.to_policy(),
                base: base.as_deref(),
                entailment: *entailment,
                rules: rules.as_deref(),
                limits: cli_materialize_limits(
                    *max_stored_facts,
                    *max_join_steps,
                    *max_term_arena_bytes,
                ),
                imports,
                import_yamlld_input_options,
                canonical: *canonical_output,
                jsonld_options: jsonld_options.as_ref(),
            },
            input,
            output,
            &ledger_target,
            &ReportTarget::decode(report.as_ref()),
            canonical,
        )
        .map(|()| CliOutcome::Complete),
        Command::Query(QueryArgs {
            yamlld_input_options,
            data,
            base,
            entailment,
            rules,
            report,
            imports,
            import_yamlld_input_options,
            max_stored_facts,
            max_join_steps,
            max_term_arena_bytes,
            results_format,
            fuel,
            deadline,
            max_answers,
            max_intermediate_cells,
            max_scratch_bytes,
            max_remote_requests,
            max_live_bytes,
            max_udf_depth,
            unlimited_udf_depth,
            no_ceiling,
            explain,
            aggregate_namespace,
            provenance_namespace,
            path_relation,
            xpath_regex,
            division,
            now,
            entropy_seed,
            content_identity,
            query,
        }) => query::run(
            &query::QueryOptions {
                yamlld_input_options: yamlld_input_options.as_deref(),
                geo: selected_geo,
                data,
                base: base.as_deref(),
                entailment: *entailment,
                rules: rules.as_deref(),
                imports,
                import_yamlld_input_options,
                limits: cli_materialize_limits(
                    *max_stored_facts,
                    *max_join_steps,
                    *max_term_arena_bytes,
                ),
                results_format: *results_format,
                query,
                governors: GovernorFlags {
                    fuel: *fuel,
                    deadline: *deadline,
                    max_answers: *max_answers,
                    max_intermediate_cells: *max_intermediate_cells,
                    max_scratch_bytes: *max_scratch_bytes,
                    max_remote_requests: *max_remote_requests,
                    max_live_bytes: *max_live_bytes,
                    max_udf_depth: *max_udf_depth,
                    unlimited_udf_depth: *unlimited_udf_depth,
                    no_ceiling: *no_ceiling,
                },
                explain: *explain,
                jsonld_options: jsonld_options.as_ref(),
                aggregate_namespace: aggregate_namespace.as_deref(),
                provenance_namespace: provenance_namespace
                    .as_ref()
                    .map(|(prefix, iri)| (prefix.as_str(), iri.as_str())),
                path_relations: path_relation,
                xpath_regex: *xpath_regex,
                division: division.unwrap_or_default(),
                now: now.as_deref(),
                entropy_seed: entropy_seed.as_deref(),
                content_identity: *content_identity,
            },
            &ledger_target,
            &ReportTarget::decode(report.as_ref()),
            canonical,
        ),
        Command::Update(UpdateArgs {
            yamlld_input_options,
            now,
            entropy_seed,
            data,
            from,
            output,
            to,
            base,
            fuel,
            deadline,
            max_intermediate_cells,
            max_scratch_bytes,
            max_remote_requests,
            max_udf_depth,
            unlimited_udf_depth,
            no_ceiling,
            aggregate_namespace,
            path_relation,
            xpath_regex,
            division,
            update,
            graph_existence,
        }) => update::run(
            &update::UpdateOptions {
                yamlld_input_options: yamlld_input_options.as_deref(),
                now: now.as_deref(),
                entropy_seed: entropy_seed.as_deref(),
                geo: selected_geo,
                data,
                from: *from,
                output,
                to: *to,
                base: base.as_deref(),
                update,
                graph_existence: *graph_existence,
                governors: GovernorFlags {
                    fuel: *fuel,
                    deadline: *deadline,
                    max_answers: None,
                    max_intermediate_cells: *max_intermediate_cells,
                    max_scratch_bytes: *max_scratch_bytes,
                    max_remote_requests: *max_remote_requests,
                    max_live_bytes: None,
                    max_udf_depth: *max_udf_depth,
                    unlimited_udf_depth: *unlimited_udf_depth,
                    no_ceiling: *no_ceiling,
                },
                jsonld_options: jsonld_options.as_ref(),
                aggregate_namespace: aggregate_namespace.as_deref(),
                path_relations: path_relation,
                xpath_regex: *xpath_regex,
                division: division.unwrap_or_default(),
            },
            &ledger_target,
            canonical,
        ),
        Command::Reason(ReasonArgs {
            yamlld_input_options,
            regime,
            rules,
            report,
            max_stored_facts,
            max_join_steps,
            max_term_arena_bytes,
            imports,
            import_yamlld_input_options,
            from,
            to,
            base,
            input,
            output,
        }) => reason::run(
            *regime,
            yamlld_input_options.as_deref(),
            rules.as_deref(),
            &cli_materialize_limits(*max_stored_facts, *max_join_steps, *max_term_arena_bytes),
            imports,
            import_yamlld_input_options,
            *from,
            *to,
            base.as_deref(),
            input,
            output,
            jsonld_options.as_ref(),
            &ledger_target,
            &ReportTarget::decode(report.as_ref()),
            canonical,
        )
        .map(|()| CliOutcome::Complete),
        Command::Entails {
            regime,
            premise,
            conclusion,
            pattern,
            verify,
            imports,
            import_yamlld_input_options,
            max_stored_facts,
            max_join_steps,
            max_term_arena_bytes,
            report,
            yamlld_input_options,
            conclusion_yamlld_input_options,
            from,
            base,
            output,
        } => entails::run(
            &entails::EntailsOptions {
                regime: *regime,
                premise,
                conclusion: conclusion.as_deref(),
                pattern: pattern.as_deref(),
                verify: *verify,
                imports,
                import_yamlld_input_options,
                limits: cli_materialize_limits(
                    *max_stored_facts,
                    *max_join_steps,
                    *max_term_arena_bytes,
                ),
                yamlld_input_options: yamlld_input_options.as_deref(),
                conclusion_yamlld_input_options: conclusion_yamlld_input_options.as_deref(),
                from: *from,
                base: base.as_deref(),
                jsonld_options: jsonld_options.as_ref(),
            },
            output,
            &ledger_target,
            &ReportTarget::decode(report.as_ref()),
            canonical,
        )
        .map(|()| CliOutcome::Complete),
        Command::Consistency(ConsistencyArgs {
            yamlld_input_options,
            proof,
            check_proof,
            step_cap,
            work_cap,
            imports,
            import_yamlld_input_options,
            from,
            base,
            input,
        }) => consistency::run(
            &consistency::ConsistencyOptions {
                yamlld_input_options: yamlld_input_options.as_deref(),
                input,
                imports,
                import_yamlld_input_options,
                from: *from,
                base: base.as_deref(),
                step_cap: *step_cap,
                work_cap: *work_cap,
                proof: *proof,
                check_proof: check_proof.as_deref(),
            },
            &ledger_target,
            jsonld_options.as_ref(),
            canonical,
        ),
        Command::Serve(args) => {
            serve::run(args, canonical.gts_read_limits().legacy).map(|()| CliOutcome::Complete)
        }
        Command::SnapshotQuery(query) => query
            .execute(canonical.gts_read_limits().legacy)
            .map(|()| CliOutcome::Complete),
        Command::Validate(ValidateArgs {
            yamlld_input_options,
            shapes_yamlld_input_options,
            shapes,
            shapes_product,
            expect_identity,
            rebuild,
            shapes_from,
            shapes_graph,
            shapes_base,
            import,
            import_yamlld_input_options,
            box_role_vocab,
            conformance_disallows,
            subclass_of_in_shapes_graph,
            from,
            base,
            changes,
            changes_removed,
            changes_yamlld_input_options,
            changes_removed_yamlld_input_options,
            changes_from,
            format,
            fuel,
            deadline,
            max_intermediate_cells,
            max_scratch_bytes,
            max_remote_requests,
            max_udf_depth,
            unlimited_udf_depth,
            no_ceiling,
            xpath_regex,
            shacl_profile,
            recursion,
            recursion_max_pairs,
            recursion_max_iterations,
            input,
            output,
        }) => validate::run(
            &validate::ValidateOptions {
                yamlld_input_options: yamlld_input_options.as_deref(),
                shapes_yamlld_input_options: shapes_yamlld_input_options.as_deref(),
                shacl_profile: shacl_profile.as_deref(),
                recursion: recursion.as_deref(),
                recursion_max_pairs: *recursion_max_pairs,
                recursion_max_iterations: *recursion_max_iterations,
                input,
                output,
                changes: changes.as_deref(),
                changes_removed: changes_removed.as_deref(),
                changes_yamlld_input_options: changes_yamlld_input_options.as_deref(),
                changes_removed_yamlld_input_options: changes_removed_yamlld_input_options
                    .as_deref(),
                changes_from: *changes_from,
                shapes: shapes.as_deref(),
                shapes_product: shapes_product.as_deref(),
                expect_identity: expect_identity.as_deref(),
                rebuild: *rebuild,
                shapes_from: *shapes_from,
                shapes_graph: shapes_graph.as_deref(),
                shapes_base: shapes_base.as_deref(),
                imports: import,
                import_yamlld_input_options,
                box_role_vocab: box_role_vocab.as_deref(),
                conformance_disallows,
                subclass_of_in_shapes_graph: *subclass_of_in_shapes_graph,
                from: *from,
                base: base.as_deref(),
                format: *format,
                governors: GovernorFlags {
                    fuel: *fuel,
                    deadline: *deadline,
                    // A validation answers with a report rather than an answer SEQUENCE, so
                    // there is nothing for `--max-answers` to bound and the flag is not
                    // offered — see `cli`'s module documentation.
                    max_answers: None,
                    max_intermediate_cells: *max_intermediate_cells,
                    max_scratch_bytes: *max_scratch_bytes,
                    max_remote_requests: *max_remote_requests,
                    max_live_bytes: None,
                    max_udf_depth: *max_udf_depth,
                    unlimited_udf_depth: *unlimited_udf_depth,
                    no_ceiling: *no_ceiling,
                },
                xpath_regex: *xpath_regex,
                jsonld_options: jsonld_options.as_ref(),
            },
            &ledger_target,
            canonical,
        ),
        Command::Shex(ShexArgs {
            schema,
            schema_from,
            imports,
            data,
            yamlld_input_options,
            from,
            base,
            xpath_regex,
            matcher_maximum_states,
            map,
            output,
        }) => shex::run(
            &shex::ShexOptions {
                schema,
                schema_from: *schema_from,
                imports,
                data,
                yamlld_input_options: yamlld_input_options.as_deref(),
                from: *from,
                base: base.as_deref(),
                xpath_regex: *xpath_regex,
                matcher_maximum_states: *matcher_maximum_states,
                map,
                output,
                jsonld_options: jsonld_options.as_ref(),
            },
            &ledger_target,
            canonical,
        )
        .map(|()| CliOutcome::Complete),
        Command::Describe(DescribeArgs {
            yamlld_input_options,
            iris,
            from,
            to,
            base,
            input,
            output,
        }) => describe::run(
            &describe::DescribeOptions {
                yamlld_input_options: yamlld_input_options.as_deref(),
                iris,
                from: *from,
                to: *to,
                base: base.as_deref(),
                input,
                output,
                jsonld_options: jsonld_options.as_ref(),
            },
            &ledger_target,
            canonical,
        )
        .map(|()| CliOutcome::Complete),
        Command::Project(ProjectArgs {
            yamlld_input_options,
            profile,
            config,
            assets,
            from,
            base,
            input,
            output,
        }) => projection::run_project(
            *profile,
            yamlld_input_options.as_deref(),
            config,
            assets.as_deref(),
            *from,
            base.as_deref(),
            input,
            output,
            jsonld_options.as_ref(),
            &ledger_target,
            canonical,
        )
        .map(|()| CliOutcome::Complete),
        Command::Lift(LiftArgs {
            profile,
            config,
            to,
            base,
            input,
            output,
        }) => projection::run_lift(
            *profile,
            config,
            *to,
            base.as_deref(),
            input,
            output,
            jsonld_options.as_ref(),
            &ledger_target,
            canonical,
        )
        .map(|()| CliOutcome::Complete),
        Command::Pack { command } => match command {
            PackCommand::Verify { input } => pack::verify(input, canonical),
        }
        .map(|()| CliOutcome::Complete),
        Command::Shacl { command } => match command {
            ShaclCommand::Pack {
                shapes,
                yamlld_input_options,
                shapes_from,
                base,
                import,
                import_yamlld_input_options,
                shapes_graph,
                box_role_vocab,
                out,
            } => shacl::pack(
                shapes,
                shapes_from.map_or(
                    purrdf_rdf::SourceFormat::Native(purrdf_rdf::NativeRdfFormat::Turtle),
                    CliRdfFormat::to_source_format,
                ),
                yamlld_input_options.as_deref(),
                base.as_deref(),
                import,
                import_yamlld_input_options,
                shapes_graph.as_deref(),
                box_role_vocab.as_deref(),
                out,
                canonical,
            ),
            ShaclCommand::Verify { input } => shacl::verify(input, canonical),
            ShaclCommand::Explain { input } => shacl::explain(input, canonical),
            ShaclCommand::Diff { a, b } => shacl::diff(a, b, canonical),
        }
        .map(|()| CliOutcome::Complete),
        Command::Rules(RulesArgs {
            now,
            entropy_seed,
            shapes,
            shapes_from,
            shapes_base,
            shapes_graph,
            rule_dataset_law,
            srl,
            srl_base,
            srl_draft,
            import,
            import_yamlld_input_options,
            check,
            explain,
            max_term_generating_rounds,
            max_generated_terms,
            max_stored_facts,
            max_join_steps,
            xpath_regex,
            from,
            yamlld_input_options,
            shapes_yamlld_input_options,
            to,
            base,
            input,
            output,
        }) => shapes_tools::run_rules(
            &shapes_tools::RulesOptions {
                now: now.as_deref(),
                entropy_seed: entropy_seed.as_deref(),
                shapes: shapes.as_deref(),
                shapes_from: *shapes_from,
                shapes_base: shapes_base.as_deref(),
                shapes_graph: shapes_graph.as_deref(),
                dataset_law: rule_dataset_law.map(cli::CliRuleDatasetLaw::law),
                srl: srl.as_deref(),
                srl_base: srl_base.as_deref(),
                srl_draft: srl_draft.0,
                imports: import,
                import_yamlld_input_options,
                check: check.map(cli::CliSrlCheckLevel::level),
                explain: ReportTarget::decode(explain.as_ref()),
                max_term_generating_rounds: *max_term_generating_rounds,
                max_generated_terms: *max_generated_terms,
                max_stored_facts: *max_stored_facts,
                max_join_steps: *max_join_steps,
                xpath_regex: *xpath_regex,
                from: *from,
                yamlld_input_options: yamlld_input_options.as_deref(),
                shapes_yamlld_input_options: shapes_yamlld_input_options.as_deref(),
                to: *to,
                base: base.as_deref(),
                input,
                output,
                jsonld_options: jsonld_options.as_ref(),
            },
            &ledger_target,
            canonical,
        )
        .map(|()| CliOutcome::Complete),
        Command::NodeExpr(NodeExprArgs {
            shapes,
            shapes_from,
            shapes_base,
            import,
            import_yamlld_input_options,
            expr,
            expr_at,
            expr_via,
            expr_turtle,
            expr_turtle_file,
            focus,
            scope,
            shacl_profile,
            xpath_regex,
            from,
            yamlld_input_options,
            shapes_yamlld_input_options,
            base,
            input,
            output,
        }) => shapes_tools::run_node_expr(
            &shapes_tools::NodeExprOptions {
                shapes,
                shapes_from: *shapes_from,
                shapes_base: shapes_base.as_deref(),
                imports: import,
                import_yamlld_input_options,
                expr: shapes_tools::ExprFlags {
                    expr: expr.as_deref(),
                    expr_at: expr_at.as_deref(),
                    expr_via,
                    expr_turtle: expr_turtle.as_deref(),
                    expr_turtle_file: expr_turtle_file.as_deref(),
                },
                focus,
                scope,
                shacl_profile: shacl_profile.as_deref(),
                xpath_regex: *xpath_regex,
                from: *from,
                yamlld_input_options: yamlld_input_options.as_deref(),
                shapes_yamlld_input_options: shapes_yamlld_input_options.as_deref(),
                base: base.as_deref(),
                input,
                output,
            },
            &ledger_target,
            jsonld_options.as_ref(),
            canonical,
        )
        .map(|()| CliOutcome::Complete),
        Command::Shapes { command } => match command {
            ShapesCommand::Lint {
                from,
                yamlld_input_options,
                base,
                import,
                import_yamlld_input_options,
                box_role_vocab,
                shapes_graph,
                input,
                output,
            } => shapes_tools::run_lint(
                &shapes_tools::LintOptions {
                    from: *from,
                    yamlld_input_options: yamlld_input_options.as_deref(),
                    base: base.as_deref(),
                    imports: import,
                    import_yamlld_input_options,
                    box_role_vocab: box_role_vocab.as_deref(),
                    shapes_graph: shapes_graph.as_deref(),
                    input,
                    output,
                },
                &ledger_target,
                jsonld_options.as_ref(),
                canonical,
            ),
        }
        .map(|()| CliOutcome::Complete),
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error as _;

    use purrdf_hash::error::ErrorValue;
    use purrdf_testkit::error_capture::Capture;

    use super::*;

    const VALID_AUTHENTICATED_GTS_KEY: &str = "d519e4273f46432028dcc1e5368194b2928c393f3ea5e9bea846df682976440f:ed25519:a6d2455ea3a5771aba9fcb037924114c92f9f325049f6b4269e739d9048bb869";

    fn authentication_cli(key: String) -> Cli {
        cli::parse_argv(
            &[
                "--gts-safe-read".to_owned(),
                "--gts-trusted-key".to_owned(),
                key,
                "--gts-expected-head".to_owned(),
                "00".repeat(32),
                "--gts-signature-policy=v1-all-trusted".to_owned(),
                "--gts-authentication-evidence".to_owned(),
                "convert".to_owned(),
                "input.gts".to_owned(),
                "output.nq".to_owned(),
            ]
            .map(std::ffi::OsString::from),
        )
        .expect("complete authentication arguments parse")
    }

    #[test]
    fn policy_usage_refusal_retains_structured_cause_and_valid_neighbor() {
        let malformed = format!("{}:ed25519:{}", "01".repeat(32), "ff".repeat(32));
        let cli = authentication_cli(malformed);
        let limits = cli_gts_read_limits(&cli).expect("safe read selects finite limits");
        let error = cli_gts_authentication(&cli, limits)
            .expect_err("an invalid Ed25519 point is a policy usage refusal");
        assert_eq!(error.exit_code(), 2);
        assert!(
            error
                .to_string()
                .starts_with("authenticated GTS V1 policy: error gts-authenticated-invalid-key:")
        );

        let diagnostic = error
            .source()
            .and_then(|cause| cause.downcast_ref::<purrdf_core::RdfDiagnostic>())
            .expect("the CLI refusal owns the original RDF diagnostic");
        let captured = Capture::read(diagnostic);
        assert_eq!(captured.code, "rdf-diagnostic");
        assert!(matches!(
            captured.field("code"),
            ErrorValue::Code("gts-authenticated-invalid-key")
        ));
        assert!(matches!(captured.field("detail"), ErrorValue::Text(_)));
        let native = Capture::read(
            diagnostic
                .native_cause()
                .expect("the RDF diagnostic retains the Ed25519 parser cause"),
        );
        assert_eq!(native.code, "ed25519-invalid-public-key");

        let cli = authentication_cli(VALID_AUTHENTICATED_GTS_KEY.to_owned());
        let limits = cli_gts_read_limits(&cli).expect("safe read selects finite limits");
        let policy = cli_gts_authentication(&cli, limits)
            .expect("the adjacent valid policy remains accepted")
            .expect("authentication is selected");
        assert_eq!(policy.trusted_keys().len(), 1);
    }
}
