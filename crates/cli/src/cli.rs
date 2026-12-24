// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The command tree: the `purrdf` binary's argument model.
//!
//! One pipeline of subcommands ([`Command`]), with global document, geographic and
//! explicit canonical-search policy/receipt flags. Each subcommand, option group and value
//! enumeration is declared once in [`purrdf_args`]; the declaration drives parsing, `--help`
//! and the legal values a usage error lists. The format / regime / results-format choices
//! are [`ValueChoice`] implementations, and each choice carries a total conversion into its
//! library counterpart.
//!
//! ## The `--loss-ledger` tri-state
//!
//! `--loss-ledger` is an optional-value global flag whose three states are encoded
//! as `Option<Option<PathBuf>>`:
//!
//! * absent → `None` — do not surface the ledger.
//! * `--loss-ledger` (bare) → `Some(None)` — render the ledger to **stderr**.
//! * `--loss-ledger=PATH` → `Some(Some(PATH))` — write the ledger to **PATH**.
//!
//! `require_equals` forces the `=PATH` spelling so the optional value never
//! greedily swallows a following positional (e.g. a subcommand or a query string),
//! keeping the three states unambiguous.
//!
//! ## `--report`, the same tri-state for the reasoning certificate
//!
//! Every entailment entry point in `purrdf-entail` hands back a
//! [`ReasoningReport`](purrdf_entail::ReasoningReport) with its closure: which rules fired
//! and how often, which constructs the run could not fully handle and why, what the run
//! cost, and the contract hash of the calculus that produced it. `--report` is the surface
//! that carries it to an operator, decoded exactly like `--loss-ledger` into a
//! [`ReportTarget`]. Without it a CLI closure is a document with no provenance: nothing
//! distinguishes "closed under every rule the regime defines" from "closed under a subset,
//! over the default graph, with the named graphs untouched".
//!
//! It is a per-subcommand flag rather than a global one, because exactly four subcommands
//! can reason (`reason` and `entails` always, `convert` and `query` under `--entailment`). A
//! global flag would be accepted by `project` and `lift`, which run no reasoner, and would
//! then have to do nothing — a silent no-op being precisely the shape this repository
//! refuses. For the same reason `convert --report` / `query --report` WITHOUT `--entailment`
//! is a usage error rather than an empty file. `validate`, `shex` and `describe` carry no
//! `--report` for exactly that reason: SHACL and ShEx conformance are decided WITHOUT
//! entailment (neither engine closes the data graph under any regime), and a Symmetric CBD
//! is a bounded walk over asserted quads — none of the three infers anything, so there is no
//! reasoning certificate for the flag to carry.
//!
//! ## The `query` governor flags
//!
//! Six flags — `--fuel`, `--deadline`, `--max-answers`, `--max-intermediate-cells`,
//! `--max-scratch-bytes`, `--max-remote-requests` — carry the engine's execution governors
//! to the command line, and they are `query`'s alone for the reason `--report` is not
//! global: they bound a SPARQL evaluation, and a subcommand that runs none would have
//! nothing to enforce them over. Each is `Option`, and `None` names no ceiling on that
//! dimension: a governed run starts from
//! [`QueryGovernors::METERED`](purrdf_sparql_eval::QueryGovernors::METERED), which charges
//! every dimension against a ceiling nothing can reach. `--no-ceiling` asks for
//! [`QueryGovernors::UNBOUNDED`](purrdf_sparql_eval::QueryGovernors::UNBOUNDED) instead and
//! is refused beside a numeric ceiling; [`GovernorFlags`](crate::governors::GovernorFlags)
//! is where they are decoded. A trip exits **3** rather than failing — see
//! [`CliOutcome`](crate::error::CliOutcome).
//!
//! `--explain` sits beside them and takes none of them: it measures a run rather than
//! bounding one, so accepting a ceiling it cannot enforce would be a governor that governs
//! nothing. The refusal is written where the reason can be given, in
//! [`query`](crate::query), rather than as a bare conflict.
//!
//! `--entailment` DOES take them. All six bound the SPARQL evaluation over the materialized
//! closure, exactly as they bound one over a raw view; `--deadline` alone additionally bounds
//! computing the closure, because a stop signal changes no answer while a caller-settable
//! numeric ceiling on a reasoning run would change the closure itself. That split is stated
//! on `--entailment`'s own help — an operator meets it at the flag rather than in a refusal
//! after the fact — and argued in [`query`](crate::query).
//!
//! ## `validate`'s five governors, and the sixth it does not take
//!
//! `validate` reaches `purrdf_shapes::engine::validate_dataset_with_governors`, whose budget
//! bounds every SPARQL path ONE validation decomposes into — `sh:SPARQLTarget` resolution,
//! each `sh:sparql` constraint, each SHACL-AF node expression — against a single
//! [`QueryGovernors`](purrdf_sparql_eval::QueryGovernors). So five of the six flags carry
//! over unchanged. `--max-answers` does not: it bounds the ANSWER SEQUENCE a caller asked
//! for, and a validation's answer is a conformance report rather than a row sequence. Every
//! solution a SHACL constraint query produces is an internal intermediate, which is what
//! `--max-intermediate-cells` already bounds — so `validate` omits `--max-answers` for the
//! same reason `update` does, rather than accepting it and quietly re-interpreting it as a
//! per-constraint row cap.
//!
//! ## `--xpath-regex`, on the six subcommands that can honour it
//!
//! `--xpath-regex PROFILE` selects a dated native XPath pattern law
//! ([`Profile`], decoded by [`XPathRegexParser`]) for every pattern a run decides. It is
//! per-subcommand for the reason `--report` is: `query`, `update`, `validate`, `shex`,
//! `rules` and `node-expr` each reach a library entry point that takes the selection, and
//! a global flag would be accepted by commands that decide no pattern and then do
//! nothing. `shapes lint` certifies a shapes graph without compiling or matching any of
//! its patterns, so it carries no flag. Absent, every surface keeps the compatibility
//! pattern engine.

use purrdf_args::{
    Arg, ArgError, Group, Kind, Node, Parsed, Spec, Subcommands, ValueChoice, Variant, parse_number,
};
use std::path::PathBuf;

use purrdf_core::xsd_regex::xpath::Profile;
use purrdf_entail::Regime;
use purrdf_rdf::{
    JsonLdSerializeOptions, LiftProfile, NativeRdfFormat, ProjectionProfile, SourceFormat,
    TransportEncoding,
};
use purrdf_sparql_results::SparqlResultsFormat;

use crate::error::CliError;
use crate::source::TransportPolicy;

/// Validate a `--base` value at the ARGUMENT boundary.
///
/// A base IRI must be absolute (RFC-3986 §5.1), and the commonest mistake is pasting a
/// filesystem path — which is a relative reference, not an IRI. Checking here means that
/// is a usage error naming the fix, instead of a codec diagnostic surfacing much
/// later from somewhere that no longer knows the value came from `--base`.
fn parse_base_iri(raw: &str) -> Result<String, String> {
    match purrdf_iri::BaseIri::parse(raw) {
        Ok(base) => Ok(base.as_str().to_owned()),
        Err(error) => Err(format!(
            "a base IRI must be absolute (with a scheme): {error}.{}",
            path_shaped_hint(raw)
        )),
    }
}

/// The `did you mean …?` half of a rejected `--base`, for a value shaped like a filesystem
/// path.
///
/// The suggestion is DERIVED, never spliced. The previous version built it by trimming the
/// leading dots off the argument and prefixing `file://`, which named a directory the
/// operator did not write: `./vocab/` suggested `file:///vocab/`, and `../vocab/` suggested
/// the same thing, because `trim_start_matches` strips every leading dot. A diagnostic that
/// confidently names the wrong fix is worse than one that names none, so a dot-relative
/// value is RESOLVED through the same [`crate::source::retrieval_base_iri`] the pipeline
/// derives a retrieval IRI with, and a value that does not resolve gets the rule and no
/// path-specific suggestion at all.
fn path_shaped_hint(raw: &str) -> String {
    match path_shaped_base(raw) {
        Some(iri) => format!(" did you mean `{iri}`?"),
        // A relative path is not a base IRI and, unresolved, there is no honest absolute
        // spelling to offer for it — so state the rule and stop.
        None if is_relative_path(raw) => {
            " a relative filesystem path is not a base IRI, and this one does not resolve \
             against the working directory: pass an absolute `file://` IRI."
                .to_owned()
        }
        None => String::new(),
    }
}

/// The absolute `file://` IRI a path-shaped `--base` value denotes, or `None` when the value
/// is not path-shaped or cannot be resolved.
fn path_shaped_base(raw: &str) -> Option<String> {
    if is_relative_path(raw) {
        let mut iri = crate::source::retrieval_base_iri(raw).ok()?;
        // A DIRECTORY base ends in `/`. RFC-3986 §5.2.4 resolution replaces a base's last
        // segment, so `file:///x/vocab` and `file:///x/vocab/` are different bases and only
        // the second is the directory the operator named.
        if !iri.ends_with('/') && std::path::Path::new(raw).is_dir() {
            iri.push('/');
        }
        return Some(iri);
    }
    is_absolute_path(raw).then(|| crate::source::file_iri_for_absolute_path(raw))
}

/// Whether `raw` is a DOT-RELATIVE filesystem path — one whose meaning depends on the
/// working directory, so nothing but the filesystem can say which IRI it denotes.
fn is_relative_path(raw: &str) -> bool {
    raw.starts_with('.')
}

/// Whether `raw` is an ABSOLUTE filesystem path in this platform's spelling: a POSIX
/// `/path`, a Windows UNC `\\host\share`, or a Windows drive path `C:\dir` / `C:/dir`.
///
/// An absolute path needs no filesystem lookup to name its IRI, which is what lets the
/// suggestion stand for a path that does not exist yet.
fn is_absolute_path(raw: &str) -> bool {
    if raw.starts_with('/') || raw.starts_with(r"\\") {
        return true;
    }
    let mut chars = raw.chars();
    matches!(
        (chars.next(), chars.next(), chars.next()),
        (Some(drive), Some(':'), Some('\\' | '/')) if drive.is_ascii_alphabetic()
    )
}

/// The `purrdf` command-line interface.
#[derive(Debug)]
pub(crate) struct Cli {
    pub(crate) cmd: Command,
    pub(crate) canonical_search: Option<String>,
    pub(crate) canonicalization_receipts: Option<PathBuf>,
    pub(crate) gts_safe_read: bool,
    pub(crate) gts_read_limit: Vec<String>,
    pub(crate) gts_trusted_key: Vec<String>,
    pub(crate) gts_expected_head: Option<String>,
    pub(crate) gts_signature_policy: Option<String>,
    pub(crate) gts_authentication_evidence: bool,
    #[allow(clippy::option_option)]
    pub(crate) loss_ledger: Option<Option<PathBuf>>,
    pub(crate) jsonld_options: Option<PathBuf>,
    pub(crate) geo_profile: Option<PathBuf>,
}

impl Node for Cli {
    fn args() -> Vec<Arg> {
        vec![
Arg::new("canonical_search", Kind::Value, "CANONICAL_SEARCH", "Exact canonical search policy (a bound on the labelling engine's work): unlimited or canonical unsigned decimal u64, with no default.")
                .long("canonical-search")
                .global()
                .requires(&["canonicalization_receipts"]),
Arg::new("canonicalization_receipts", Kind::Value, "DEST", "Required canonical-search evidence destination; '-' writes stderr.")
                .long("canonicalization-receipts")
                .global()
                .requires(&["canonical_search"])
                .binary(),
Arg::new("gts_safe_read", Kind::Switch, "GTS_SAFE_READ", "Bound GTS input and transport expansion before parsing either generation.")
                .long("gts-safe-read")
                .global(),
Arg::new("gts_read_limit", Kind::Multiple, "RESOURCE=MAX", "Override a bounded GTS read ceiling as `RESOURCE=MAX`. Each override\nselects bounded reading. Repeat for multiple resources. Both generations\naccept `encoded-input-bytes`, `items` and `total-decoded-bytes`.\nAuthenticated generation 2 reads also accept `rows`. Both `serve` and\n`snapshot-query` accept `work`. `snapshot-query` also accepts `rows`,\n`encoded-frame-bytes`, `decoded-frame-bytes` and `metadata-entries`.\nGeneration 1 accepts all of these resources plus `decoded-blob-bytes`,\n`terms` and `diagnostics`.")
                .long("gts-read-limit")
                .global(),
Arg::new("gts_trusted_key", Kind::Multiple, "KEY_ID_HEX:ALGORITHM:PUBLIC_KEY_HEX", "Caller-pinned GTS key as `KEY_ID_HEX:ALGORITHM:PUBLIC_KEY_HEX`.\nRepeat for key rotation. `ALGORITHM` is `ed25519` or `composite`.")
                .long("gts-trusted-key")
                .global(),
Arg::new("gts_expected_head", Kind::Value, "GTS_EXPECTED_HEAD", "Exact expected final GTS chain head as canonical lowercase hex.\nAuthenticated generation 1 accepts exactly one visible segment.")
                .long("gts-expected-head")
                .global(),
Arg::new("gts_signature_policy", Kind::Value, "POLICY", "Authenticated GTS signature law. The supported V1 value is `v1-all-trusted`.")
                .long("gts-signature-policy")
                .global(),
Arg::new("gts_authentication_evidence", Kind::Switch, "GTS_AUTHENTICATION_EVIDENCE", "Write authenticated GTS evidence as one JSON record to standard error.")
                .long("gts-authentication-evidence")
                .global(),
Arg::new("loss_ledger", Kind::Optional, "PATH", "Surface the conversion/projection loss ledger: bare writes it to stderr,\n`--loss-ledger=PATH` writes it to PATH.")
                .long("loss-ledger")
                .global()
                .binary(),
Arg::new("jsonld_options", Kind::Value, "PATH", "Versioned JSON options document for configured JSON-LD/YAML-LD output.\nThe selected output must be JSON-LD or YAML-LD; otherwise the option is\nrejected instead of ignored.")
                .long("jsonld-options")
                .global()
                .binary(),
Arg::new("geo_profile", Kind::Value, "PATH", "Strict version-one geographic profile for geo, query, and update.\nOmitting it selects the declared standard `CRS84` profile.")
                .long("geo-profile")
                .global()
                .binary(),
        ]
    }

    fn subcommands() -> Option<Vec<Variant>> {
        Some(<Command as Subcommands>::variants())
    }

    fn build(p: &Parsed) -> Result<Self, ArgError> {
        let m = &p.matches;
        Ok(Self {
            cmd: <Command as Subcommands>::build(p.subcommand()?)?,
            canonical_search: m.opt_string("canonical_search")?,
            canonicalization_receipts: m.opt_path("canonicalization_receipts"),
            gts_safe_read: m.flag("gts_safe_read"),
            gts_read_limit: m.strings("gts_read_limit")?,
            gts_trusted_key: m.strings("gts_trusted_key")?,
            gts_expected_head: m.opt_string("gts_expected_head")?,
            gts_signature_policy: m.opt_string("gts_signature_policy")?,
            gts_authentication_evidence: m.flag("gts_authentication_evidence"),
            loss_ledger: m.opt_opt_path("loss_ledger"),
            jsonld_options: m.opt_path("jsonld_options"),
            geo_profile: m.opt_path("geo_profile"),
        })
    }
}

/// The identity of the `purrdf` command: its name, its version and its description.
pub(crate) const META: purrdf_args::Meta = purrdf_args::Meta {
    name: "purrdf",
    version: env!("CARGO_PKG_VERSION"),
    about: "PurRDF: convert, query, update, reason, decide entailment, decide consistency, \
            validate with SHACL or ShEx, describe a resource, project, and lift RDF 1.2 data",
};

/// Parses the process's command line into the `purrdf` command.
///
/// # Errors
///
/// Returns the outcome that ends the process: help, version, or a usage error.
pub(crate) fn parse_command_line() -> Result<Cli, purrdf_args::Outcome> {
    let argv: Vec<std::ffi::OsString> = std::env::args_os().skip(1).collect();
    parse_argv(&argv)
}

/// Parses `argv`, which excludes the program name, into the `purrdf` command.
///
/// # Errors
///
/// Returns the outcome that ends the process: help, version, or a usage error.
pub(crate) fn parse_argv(argv: &[std::ffi::OsString]) -> Result<Cli, purrdf_args::Outcome> {
    purrdf_args::parse::<Cli>(argv, &META)
}

/// Where (if anywhere) the loss ledger should be surfaced — the decoded form of
/// the `--loss-ledger` tri-state flag.
#[derive(Debug, Clone)]
pub(crate) enum LedgerTarget {
    /// The flag was absent: do not surface the ledger.
    Silent,
    /// Bare `--loss-ledger`: render the ledger to stderr.
    Stderr,
    /// `--loss-ledger=PATH`: write the ledger to PATH.
    File(PathBuf),
}

impl LedgerTarget {
    /// Whether the operator asked for the loss ledger at all — the same
    /// tri-state-collapsing query [`ReportTarget::is_requested`] answers for
    /// `--report`.
    pub(crate) const fn is_requested(&self) -> bool {
        !matches!(self, Self::Silent)
    }
}

/// Refuse the two GLOBAL document flags on a command that runs no RDF serializer.
///
/// `--loss-ledger` records what a serialization dropped and `--jsonld-options` configures
/// a JSON-LD/YAML-LD serializer. the argument parser accepts both on every subcommand, so on a command
/// that serializes no RDF an unrefused one would be accepted and silently do nothing,
/// the no-op this toolkit refuses everywhere else. Each command supplies the prose that
/// says why the flag has nothing to act on there (`ledger_refusal`, `jsonld_refusal`);
/// the refusal itself, a usage error (exit 2) checked ledger first, is this one body.
pub(crate) fn refuse_document_flags(
    ledger_target: &LedgerTarget,
    jsonld_options: Option<&JsonLdSerializeOptions>,
    ledger_refusal: &str,
    jsonld_refusal: &str,
) -> Result<(), CliError> {
    if ledger_target.is_requested() {
        return Err(CliError::Usage(ledger_refusal.to_owned()));
    }
    if jsonld_options.is_some() {
        return Err(CliError::Usage(jsonld_refusal.to_owned()));
    }
    Ok(())
}

/// Where (if anywhere) the reasoning report should be surfaced — the decoded form of the
/// `--report` tri-state flag, with the same three states as [`LedgerTarget`].
#[derive(Debug, Clone)]
pub(crate) enum ReportTarget {
    /// The flag was absent: do not surface the report.
    Silent,
    /// Bare `--report`: render the report to stderr, leaving stdout for the data.
    Stderr,
    /// `--report=PATH`: write the report to PATH.
    File(PathBuf),
}

impl ReportTarget {
    /// Decode the raw `--report` tri-state.
    ///
    /// A free function over the flag rather than a method on [`Cli`], because `--report` is
    /// carried by the three subcommands that can reason rather than globally by the root
    /// command.
    #[allow(
        clippy::option_option,
        reason = "the parser's encoding of an optional-value flag; this is the one place it is decoded"
    )]
    pub(crate) fn decode(flag: Option<&Option<PathBuf>>) -> Self {
        match flag {
            None => Self::Silent,
            Some(None) => Self::Stderr,
            Some(Some(path)) => Self::File(path.clone()),
        }
    }

    /// Whether the operator asked for a report at all.
    pub(crate) const fn is_requested(&self) -> bool {
        !matches!(self, Self::Silent)
    }
}

impl Cli {
    /// Decode the raw `--loss-ledger` tri-state into a [`LedgerTarget`].
    pub(crate) fn ledger_target(&self) -> LedgerTarget {
        match &self.loss_ledger {
            None => LedgerTarget::Silent,
            Some(None) => LedgerTarget::Stderr,
            Some(Some(path)) => LedgerTarget::File(path.clone()),
        }
    }
}

/// Slash interpretation for the compiled glob command.
#[derive(Debug, Clone, Copy)]
pub(crate) enum GlobMode {
    Text,
    Path,
}

impl ValueChoice for GlobMode {
    const NAMES: &'static [&'static str] = &["text", "path"];

    fn from_choice(raw: &str) -> Option<Self> {
        match raw {
            "text" => Some(Self::Text),
            "path" => Some(Self::Path),
            _ => None,
        }
    }
}

/// Explicit lexical input selection for the compiled glob command.
#[derive(Debug, Clone, Copy)]
pub(crate) enum GlobSurface {
    Literal,
    Iri,
    IriScheme,
    IriAuthority,
    IriPath,
    IriQuery,
    IriFragment,
}

impl ValueChoice for GlobSurface {
    const NAMES: &'static [&'static str] = &[
        "literal",
        "iri",
        "iri-scheme",
        "iri-authority",
        "iri-path",
        "iri-query",
        "iri-fragment",
    ];

    fn from_choice(raw: &str) -> Option<Self> {
        match raw {
            "literal" => Some(Self::Literal),
            "iri" => Some(Self::Iri),
            "iri-scheme" => Some(Self::IriScheme),
            "iri-authority" => Some(Self::IriAuthority),
            "iri-path" => Some(Self::IriPath),
            "iri-query" => Some(Self::IriQuery),
            "iri-fragment" => Some(Self::IriFragment),
            _ => None,
        }
    }
}

/// Execute an RDF-authored ordered plan against one original RDF object.
#[derive(Debug)]
pub(crate) struct GlobRdfArgs {
    pub plan: String,
    pub input: String,
    pub options: GlobPlanOptions,
    pub input_subject: String,
    pub input_predicate: String,
}

impl Node for GlobRdfArgs {
    fn args() -> Vec<Arg> {
        let mut args = vec![
            Arg::new(
                "plan",
                Kind::Positional,
                "PLAN",
                "Source-backed RDF plan document.",
            )
            .required(),
            Arg::new(
                "input",
                Kind::Positional,
                "INPUT",
                "RDF input document containing the selected object.",
            )
            .required(),
            Arg::new(
                "input_subject",
                Kind::Value,
                "INPUT_SUBJECT",
                "Absolute IRI of the subject selecting the original input object.",
            )
            .long("input-subject")
            .required(),
            Arg::new(
                "input_predicate",
                Kind::Value,
                "INPUT_PREDICATE",
                "Absolute IRI of the predicate selecting the original input object.",
            )
            .long("input-predicate")
            .required(),
        ];
        let rest = args.split_off(2);
        args.extend(<GlobPlanOptions as Node>::spec().args);
        args.extend(rest);
        args
    }

    fn build(p: &Parsed) -> Result<Self, ArgError> {
        let m = &p.matches;
        Ok(Self {
            plan: m.string("plan")?,
            input: m.string("input")?,
            options: <GlobPlanOptions as Node>::build(p)?,
            input_subject: m.string("input_subject")?,
            input_predicate: m.string("input_predicate")?,
        })
    }
}

/// Execute a path-mode RDF plan against a contained directory tree.
#[derive(Debug)]
pub(crate) struct GlobFilesRdfArgs {
    pub plan: String,
    pub directory: PathBuf,
    pub options: GlobPlanOptions,
    pub directory_iri: String,
    pub directory_predicate: String,
    pub file_predicate: String,
}

impl Node for GlobFilesRdfArgs {
    fn args() -> Vec<Arg> {
        let mut args = vec![
            Arg::new(
                "plan",
                Kind::Positional,
                "PLAN",
                "Source-backed RDF plan document.",
            )
            .required(),
            Arg::new(
                "directory",
                Kind::Positional,
                "DIRECTORY",
                "Directory to enumerate without following symbolic links.",
            )
            .required()
            .binary(),
            Arg::new(
                "directory_iri",
                Kind::Value,
                "DIRECTORY_IRI",
                "Caller-owned absolute IRI identifying the directory.",
            )
            .long("directory-iri")
            .required(),
            Arg::new(
                "directory_predicate",
                Kind::Value,
                "DIRECTORY_PREDICATE",
                "Caller-owned predicate linking the evaluation to its directory IRI.",
            )
            .long("directory-predicate")
            .required(),
            Arg::new(
                "file_predicate",
                Kind::Value,
                "FILE_PREDICATE",
                "Caller-owned predicate linking the evaluation to each file result.",
            )
            .long("file-predicate")
            .required(),
        ];
        let rest = args.split_off(2);
        args.extend(<GlobPlanOptions as Node>::spec().args);
        args.extend(rest);
        args
    }

    fn build(p: &Parsed) -> Result<Self, ArgError> {
        let m = &p.matches;
        Ok(Self {
            plan: m.string("plan")?,
            directory: m.opt_path("directory").unwrap_or_default(),
            options: <GlobPlanOptions as Node>::build(p)?,
            directory_iri: m.string("directory_iri")?,
            directory_predicate: m.string("directory_predicate")?,
            file_predicate: m.string("file_predicate")?,
        })
    }
}

#[derive(Debug)]
pub(crate) struct GlobPlanOptions {
    pub root: String,
    pub evaluation: String,
    pub vocabulary: Vec<String>,
    pub from: CliNativeRdfFormat,
    pub to: CliNativeRdfFormat,
    pub max_work: u64,
}

impl Node for GlobPlanOptions {
    fn args() -> Vec<Arg> {
        vec![
            Arg::new(
                "root",
                Kind::Value,
                "ROOT",
                "Absolute IRI identifying the plan resource.",
            )
            .long("root")
            .required(),
            Arg::new(
                "evaluation",
                Kind::Value,
                "EVALUATION",
                "Caller-owned absolute IRI for this evaluation.",
            )
            .long("evaluation")
            .required(),
            Arg::new(
                "vocabulary",
                Kind::Multiple,
                "VOCABULARY",
                "Explicit role=IRI vocabulary mapping; every role is required.",
            )
            .long("vocabulary")
            .required(),
            Arg::new(
                "from",
                Kind::Value,
                "FROM",
                "Input document syntax: turtle or ntriples.",
            )
            .long("from")
            .required()
            .choice::<CliNativeRdfFormat>(),
            Arg::new(
                "to",
                Kind::Value,
                "TO",
                "Output syntax: turtle or ntriples.",
            )
            .long("to")
            .required()
            .choice::<CliNativeRdfFormat>(),
            Arg::new(
                "max_work",
                Kind::Value,
                "MAX_WORK",
                "Aggregate matching work allowance; refusal emits no RDF result.",
            )
            .long("max-work")
            .required()
            .checked(|raw| parse_number::<u64>(raw).map(drop)),
        ]
    }

    fn build(p: &Parsed) -> Result<Self, ArgError> {
        let m = &p.matches;
        Ok(Self {
            root: m.string("root")?,
            evaluation: m.string("evaluation")?,
            vocabulary: m.strings("vocabulary")?,
            from: m.choice_req::<CliNativeRdfFormat>("from")?,
            to: m.choice_req::<CliNativeRdfFormat>("to")?,
            max_work: m.parsed_req("max_work", parse_number::<u64>)?,
        })
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum GlobDescriptionAction {
    Create,
    Verify,
}

impl ValueChoice for GlobDescriptionAction {
    const NAMES: &'static [&'static str] = &["create", "verify"];

    fn from_choice(raw: &str) -> Option<Self> {
        match raw {
            "create" => Some(Self::Create),
            "verify" => Some(Self::Verify),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum GlobDescriptionLaw {
    Blake3V1,
}

impl ValueChoice for GlobDescriptionLaw {
    const NAMES: &'static [&'static str] = &["blake3-v1"];

    fn from_choice(raw: &str) -> Option<Self> {
        match raw {
            "blake3-v1" => Some(Self::Blake3V1),
            _ => None,
        }
    }
}

/// Create or verify a portable compiled-plan description.
#[derive(Debug)]
pub(crate) struct GlobDescriptionRdfArgs {
    pub action: GlobDescriptionAction,
    pub plan: String,
    pub root: String,
    pub description: String,
    pub description_class: String,
    pub digest_predicate: String,
    pub law: GlobDescriptionLaw,
    pub vocabulary: Vec<String>,
    pub from: CliNativeRdfFormat,
    pub to: CliNativeRdfFormat,
}

impl Node for GlobDescriptionRdfArgs {
    fn args() -> Vec<Arg> {
        vec![
            Arg::new("action", Kind::Positional, "ACTION", "")
                .required()
                .choice::<GlobDescriptionAction>(),
            Arg::new("plan", Kind::Positional, "PLAN", "").required(),
            Arg::new(
                "root",
                Kind::Value,
                "ROOT",
                "Absolute IRI of the authored plan.",
            )
            .long("root")
            .required(),
            Arg::new(
                "description",
                Kind::Value,
                "DESCRIPTION",
                "Absolute IRI of the separate compiled description.",
            )
            .long("description")
            .required(),
            Arg::new(
                "description_class",
                Kind::Value,
                "DESCRIPTION_CLASS",
                "Caller vocabulary class for the description.",
            )
            .long("description-class")
            .required(),
            Arg::new(
                "digest_predicate",
                Kind::Value,
                "DIGEST_PREDICATE",
                "Caller vocabulary predicate for the digest literal.",
            )
            .long("digest-predicate")
            .required(),
            Arg::new(
                "law",
                Kind::Value,
                "LAW",
                "Explicit digest and framing version.",
            )
            .long("law")
            .required()
            .choice::<GlobDescriptionLaw>(),
            Arg::new(
                "vocabulary",
                Kind::Multiple,
                "VOCABULARY",
                "Explicit role=IRI mappings for all authored plan roles.",
            )
            .long("vocabulary")
            .required(),
            Arg::new("from", Kind::Value, "FROM", "")
                .long("from")
                .required()
                .choice::<CliNativeRdfFormat>(),
            Arg::new("to", Kind::Value, "TO", "")
                .long("to")
                .required()
                .choice::<CliNativeRdfFormat>(),
        ]
    }

    fn build(p: &Parsed) -> Result<Self, ArgError> {
        let m = &p.matches;
        Ok(Self {
            action: m.choice_req::<GlobDescriptionAction>("action")?,
            plan: m.string("plan")?,
            root: m.string("root")?,
            description: m.string("description")?,
            description_class: m.string("description_class")?,
            digest_predicate: m.string("digest_predicate")?,
            law: m.choice_req::<GlobDescriptionLaw>("law")?,
            vocabulary: m.strings("vocabulary")?,
            from: m.choice_req::<CliNativeRdfFormat>("from")?,
            to: m.choice_req::<CliNativeRdfFormat>("to")?,
        })
    }
}

/// The pipeline subcommands.
#[derive(Debug)]
pub(crate) enum Command {
    Serve(ServeArgs),
    SnapshotQuery(crate::snapshot_query::Query),
    DocumentExpand(DocumentExpandArgs),
    DocumentCompact(DocumentCompactArgs),
    DocumentFlatten(DocumentFlattenArgs),
    DocumentFrame(DocumentFrameArgs),
    YamlSource {
        command: crate::yaml_source::Command,
    },
    WordId {
        command: crate::word_id::Command,
    },
    Fingerprint(FingerprintArgs),
    Shape(ShapeArgs),
    GlobRdf(GlobRdfArgs),
    GlobFilesRdf(GlobFilesRdfArgs),
    GlobDescriptionRdf(GlobDescriptionRdfArgs),
    GlobSet(GlobSetArgs),
    Glob(GlobArgs),
    Geo(GeoArgs),
    Convert(ConvertArgs),
    Query(QueryArgs),
    Update(UpdateArgs),
    Reason(ReasonArgs),
    Entails {
        import_yamlld_input_options: Vec<String>,
        regime: CliRegime,
        premise: String,
        yamlld_input_options: Option<PathBuf>,
        conclusion_yamlld_input_options: Option<PathBuf>,
        conclusion: Option<String>,
        pattern: Option<String>,
        verify: bool,
        imports: Vec<String>,
        max_stored_facts: Option<u64>,
        max_join_steps: Option<u64>,
        max_term_arena_bytes: Option<u64>,
        #[allow(clippy::option_option)]
        report: Option<Option<PathBuf>>,
        from: Option<CliRdfFormat>,
        base: Option<String>,
        output: String,
    },
    Consistency(ConsistencyArgs),
    Project(ProjectArgs),
    Lift(LiftArgs),
    Validate(ValidateArgs),
    Shex(ShexArgs),
    Describe(DescribeArgs),
    Pack {
        command: PackCommand,
    },
    Shacl {
        command: ShaclCommand,
    },
    Rules(RulesArgs),
    NodeExpr(NodeExprArgs),
    Shapes {
        command: ShapesCommand,
    },
}

impl Subcommands for Command {
    fn variants() -> Vec<Variant> {
        vec![
            Variant { name: "snapshot-query", summary: "Certify a public shard set and return SPARQL witnesses.", details: "Read one trusted request with file names and immutable pins. Return structured evidence JSON on standard output.", spec: crate::snapshot_query::Query::spec() },
            Variant { name: "serve", summary: "Serve a verified site release on a loopback listener.", details: "Require an independent JSON policy, publisher and SHACL contract. Read any declared segment key from the host pipe. A reload replaces the complete release only after verification.", spec: ServeArgs::spec() },
            Variant { name: "document-expand", summary: "Expand JSON-LD/YAML-LD document structure without creating an RDF dataset.", details: "Expand JSON-LD/YAML-LD document structure without creating an RDF dataset.", spec: <DocumentExpandArgs as Node>::spec() },
            Variant { name: "document-compact", summary: "Compact JSON-LD/YAML-LD document structure under an explicit output context.", details: "Compact JSON-LD/YAML-LD document structure under an explicit output context.", spec: <DocumentCompactArgs as Node>::spec() },
            Variant { name: "document-flatten", summary: "Flatten JSON-LD/YAML-LD, optionally compacting under an output context.", details: "Flatten JSON-LD/YAML-LD, optionally compacting under an output context.", spec: <DocumentFlattenArgs as Node>::spec() },
            Variant { name: "document-frame", summary: "Frame original source and frame documents without constructing an RDF dataset.", details: "Frame original source and frame documents without constructing an RDF dataset.", spec: <DocumentFrameArgs as Node>::spec() },
            Variant { name: "yaml-source", summary: "Export and reconstruct exact YAML presentation through RDF metadata.", details: "Export and reconstruct exact YAML presentation through RDF metadata.", spec: Spec { args: Vec::from([

]), groups: Vec::new(), subcommands: Some(<crate::yaml_source::Command as Subcommands>::variants()) } },
            Variant { name: "word-id", summary: "Convert complete checked BLAKE3 word identities with explicit formats.", details: "Convert complete checked BLAKE3 word identities with explicit formats.", spec: Spec { args: Vec::from([

]), groups: Vec::new(), subcommands: Some(<crate::word_id::Command as Subcommands>::variants()) } },
            Variant { name: "fingerprint", summary: "Present a full BLAKE3 identity with native emoji, spoken labels and randomart.", details: "Present a full BLAKE3 identity with native emoji, spoken labels and randomart.", spec: <FingerprintArgs as Node>::spec() },
            Variant { name: "shape", summary: "Print aggregate figures of an RDF dataset as one JSON document.", details: "Print aggregate figures without term spellings or input paths. Counts from one through four are bucketed.", spec: <ShapeArgs as Node>::spec() },
            Variant { name: "glob-rdf", summary: "Execute an RDF-authored plan and emit its description and membership provenance.", details: "Execute an RDF-authored plan and emit its description and membership provenance.", spec: <GlobRdfArgs as Node>::spec() },
            Variant { name: "glob-files-rdf", summary: "Expand an RDF-authored path plan within a Linux directory and emit provenance.", details: "Expand an RDF-authored path plan within a Linux directory and emit provenance.", spec: <GlobFilesRdfArgs as Node>::spec() },
            Variant { name: "glob-description-rdf", summary: "Create or verify a versioned compiled RDF glob description.", details: "Create or verify a versioned compiled RDF glob description.", spec: <GlobDescriptionRdfArgs as Node>::spec() },
            Variant { name: "glob-set", summary: "Return every matching index from an ordered compiled pattern set.", details: "Return every matching index from an ordered compiled pattern set.", spec: <GlobSetArgs as Node>::spec() },
            Variant { name: "glob", summary: "Match one complete literal or explicitly selected IRI surface.", details: "Match one complete literal or explicitly selected IRI surface.", spec: <GlobArgs as Node>::spec() },
            Variant { name: "geo", summary: "Execute a strict geographic scalar, batch, conversion, cover or index request.", details: "Execute a strict geographic scalar, batch, conversion, cover or index request.", spec: <GeoArgs as Node>::spec() },
            Variant { name: "convert", summary: "Convert RDF between syntaxes, and to/from the native pack container.", details: "Convert RDF between syntaxes, and to/from the native pack container.", spec: <ConvertArgs as Node>::spec() },
            Variant { name: "query", summary: "Evaluate a SPARQL query over an RDF or pack data source.", details: "Evaluate a SPARQL query over an RDF or pack data source.", spec: <QueryArgs as Node>::spec() },
            Variant { name: "update", summary: "Apply a SPARQL UPDATE and serialize the resulting RDF dataset.", details: "Apply a SPARQL UPDATE and serialize the resulting RDF dataset.", spec: <UpdateArgs as Node>::spec() },
            Variant { name: "reason", summary: "Materialize an entailment regime's closure over a source graph.", details: "Materialize an entailment regime's closure over a source graph.", spec: <ReasonArgs as Node>::spec() },
            Variant { name: "entails", summary: "Decide whether a premise entails a conclusion under an entailment regime.", details: "Decide whether a premise entails a conclusion under an entailment regime.", spec: Spec { args: Vec::from([
Arg::new("import_yamlld_input_options", Kind::Multiple, "IRI=PATH", "Independent YAML-LD Basic options for one premise RDF import; repeatable.")
                .long("import-yamlld-input-options")
                .requires(&["imports"]),
Arg::new("regime", Kind::Value, "REGIME", "The entailment regime to decide under. Five of the seven are served;\n`owl-direct` and `rif` are each defined by an input this question does\nnot carry, and the boundary refuses them by name.")
                .long("regime")
                .required()
                .choice::<CliRegime>(),
Arg::new("premise", Kind::Value, "FILE", "The premise document `FILE`, or `-` for stdin (which requires `--from`).")
                .long("premise")
                .required(),
Arg::new("yamlld_input_options", Kind::Value, "PATH", "Bounded YAML-LD Basic input options for the premise only.")
                .long("yamlld-input-options")
                .binary(),
Arg::new("conclusion_yamlld_input_options", Kind::Value, "PATH", "Independent YAML-LD Basic input options for the conclusion only.")
                .long("conclusion-yamlld-input-options")
                .requires(&["conclusion"])
                .conflicts(&["pattern"])
                .binary(),
Arg::new("conclusion", Kind::Value, "FILE", "The conclusion graph `FILE`, or `-` for stdin. The answer is a verdict:\n`entailed`, `not-entailed` (a proof), or `undecided`.")
                .long("conclusion")
                .required_unless("pattern")
                .conflicts(&["pattern"]),
Arg::new("pattern", Kind::Value, "FILE", "A basic graph pattern `FILE` (N-Triples with `?name` in any position,\nthe predicate included), or `-` for stdin. The answer is its certain\nanswers. A pattern is not an RDF document, so its bytes are handed to\nthe boundary untranscoded and `--from` says nothing about it.")
                .long("pattern"),
Arg::new("verify", Kind::Switch, "VERIFY", "Re-decide the warrant of an `entailed` verdict WITHOUT running a\nreasoner, adding `warrant` and `verified` lines to the answer.")
                .long("verify")
                .conflicts(&["pattern"]),
Arg::new("imports", Kind::Multiple, "IRI=FILE", "An `owl:imports` the premise declares, resolved to a local document:\nrepeatable, `IRI=FILE`. PurRDF fetches nothing, so an import no pair\nresolves, that does not name the premise document itself (its `file://`\nretrieval IRI or `--base`), and whose ontology the premise does not already\nhold (`<X> a owl:Ontology`, `<X> a sh:ShapesGraph`, or an `owl:versionIRI`\nnaming it), is refused by name rather than treated as an empty document. The\npremise's imports are the `owl:imports` on its own IRI, on an `owl:Ontology`\nheader, on a `sh:ShapesGraph` (`sh:RulesGraph` and subclasses included), or on a\nnode naming one of those as its `owl:versionIRI`; any other is a premise triple.\nThe IRI half must be ABSOLUTE — it is matched against the premise's\n`owl:imports` objects, which are — and a relative or malformed one is\nrefused by name here rather than surfacing as an unresolved import\nattributed to the premise's data.")
                .long("import"),
Arg::new("max_stored_facts", Kind::Value, "N", "Permit exactly `N` facts in each evaluation store the question is answered with —\nthe premise's closure and every re-chase a mechanism beyond the rule table runs —\nfor the `rdf`, `rdfs`, `owl-rl` and `d` regimes; one more fails the run (exit 1)\nnaming the limit and the numbers. Omitted, no logical ceiling is applied. The limit\ncan only refuse: a run it admits answers exactly as a larger limit would.")
                .long("max-stored-facts")
                .checked(|raw| parse_number::<u64>(raw).map(drop)),
Arg::new("max_join_steps", Kind::Value, "N", "Permit exactly `N` join steps — candidate solutions the rule bodies enumerate —\nin each of those evaluations; one more fails the run (exit 1).\nOmitted, no logical ceiling is applied.")
                .long("max-join-steps")
                .checked(|raw| parse_number::<u64>(raw).map(drop)),
Arg::new("max_term_arena_bytes", Kind::Value, "BYTES", "Permit exactly `BYTES` bytes of interned term spellings in each evaluation\nstore for the `rdf`, `rdfs`, `owl-rl` and `d` regimes; one more fails the run\n(exit 1) naming the limit and the numbers. Omitted, no logical ceiling is applied.")
                .long("max-term-arena-bytes")
                .checked(|raw| parse_number::<u64>(raw).map(drop)),
Arg::new("report", Kind::Optional, "PATH", "Surface the reasoning certificate: bare writes it to stderr,\n`--report=PATH` writes it to PATH.")
                .long("report")
                .binary(),
Arg::new("from", Kind::Value, "FROM", "Input format override for the premise, the conclusion and every\n`--import` document; inferred from each path's extension when omitted.")
                .long("from")
                .choice::<CliRdfFormat>(),
Arg::new("base", Kind::Value, "IRI", "Base IRI for resolving relative IRIs while parsing those documents. A\nPARSE base only: the answer is a verdict rather than a document, and each\ninput crosses the entailment boundary as N-Quads, whose grammar can\nexpress no base directive.")
                .long("base")
                .checked(|raw| parse_base_iri(raw).map(drop)),
Arg::new("output", Kind::Positional, "OUT", "Answer path `OUT`, or `-` for stdout.")
                .default_value("-"),
]), groups: Vec::new(), subcommands: None } },
            Variant { name: "consistency", summary: "Decide whether an OWL-Direct ontology has a model.", details: "Decide whether an OWL-Direct ontology has a model.\n\nThe one DL service `reason`/`entails` cannot reach: both require a closure or a\nconclusion to exist, and an INCONSISTENT ontology has neither — it entails every\ntriple, so `reason --regime owl-direct` refuses it and `entails` has no closure to\ndecide a conclusion against. `consistency` asks the question directly, through\n[`purrdf_validate::regime::consistency_to_string`], the same string boundary the\nPython, WebAssembly and C-ABI hosts already reach.\n\nPrints two things to stdout, always: the one-line verdict (`consistency true |\nfalse | unknown`), then the full DL certificate — completeness, the reverse\nmapping's boundary list, and the search-cost counters (`steps`, `budget`, `work`,\n`work-budget`, `decisions`, `peak-nodes`, `disjunctions`, `peak-depth`). Unlike `--report` on the\nfour materializing subcommands, the certificate here is not optional and not\nredirectable: this command answers exactly one question, and the certificate is\nthe ONLY evidence of how completely the tableau answered it — hiding it behind a\nflag would restore the \"the reasoner says no\" ambiguity the certificate exists to\nremove, for the one caller — running this command by hand and reading the search's\nown completeness off it — who most needs it in hand by default.\n\nExit codes: **0** for `true` OR `false` — both are DECIDED verdicts, and a decided\n`false` is not a failure of this command any more than a `false` ASK answer is a\nfailure of `query`. **3** for `unknown`, exactly like a `query` a governor cut\nshort: the certificate's `completeness budget-exhausted` line says a hypertableau\nrun reached its round cap OR its work cap before saturating, so the run stopped\nincomplete rather than failed, and the exit code carries that distinction to a\nshell the same way it does for a tripped query. Which cap it was is read off the\ncertificate: an exhausted run has `steps` at `budget` or `work` at `work-budget`.", spec: <ConsistencyArgs as Node>::spec() },
            Variant { name: "project", summary: "Project RDF into a deterministic graph, tabular, or research-object USTAR carrier.", details: "Project RDF into a deterministic graph, tabular, or research-object USTAR carrier.", spec: <ProjectArgs as Node>::spec() },
            Variant { name: "lift", summary: "Lift a strict bidirectional graph, tabular, or research-object carrier into RDF.", details: "Lift a strict bidirectional graph, tabular, or research-object carrier into RDF.", spec: <LiftArgs as Node>::spec() },
            Variant { name: "validate", summary: "Validate an RDF data graph against a SHACL shapes graph.", details: "Validate an RDF data graph against a SHACL shapes graph.\n\nThe answer is the W3C SHACL **validation report** — the artifact the SHACL\nspecification defines the validation process to produce — serialized through\n`--format` into any of the nine native RDF syntaxes, or projected into SARIF 2.1.0\nfor an editor or a code-scanning dashboard. Both come from the SAME\n`purrdf_shapes::engine` run and the SAME `purrdf_validate` writer the Python,\nWebAssembly and C-ABI hosts reach; there is no CLI-local validator and no CLI-local\nSARIF mapping.\n\nExit codes: **0** whether the data CONFORMS or does not — both are decided verdicts,\nexactly as `consistency true|false` and a `false` ASK are, and the report on stdout is\nthe answer either way. **1** for a malformed data or shapes document, for an\nunsupported SHACL construct (the engine hard-fails rather than skipping it), and for\nan `owl:imports` in the shapes graph or a data-graph `sh:shapesGraph` link that is\nunresolved (see `--import`). **2** for\na usage error. **3** when a `--fuel`/`--deadline`/`--max-*` ceiling stopped the run:\nthe engine returns no partial report by design (every SHACL constraint is a negative\nclaim, so a truncated solution bag and a complete empty one read identically), so\nstdout carries NOTHING and stderr carries the governor report.\n\nThe one-line verdict (`shacl conforms true|false`) and the result count are ALWAYS\nwritten to stderr, followed by one `shacl diagnostic RULE SHAPE` line per shape with\nan empty `sh:in` or `sh:xone` list (a mandatory diagnostic that changes neither the\nverdict nor the report), so a shell learns the answer without parsing the artifact on\nstdout — and stdout stays a well-formed RDF or SARIF document, which it could not if\nthe verdict were interleaved into it.", spec: <ValidateArgs as Node>::spec() },
            Variant { name: "shex", summary: "Validate RDF nodes against a ShEx 2.1 schema through a query shape map.", details: "Validate RDF nodes against a ShEx 2.1 schema through a query shape map.\n\nThe answer is the ShapeMap specification's **result shape map**: a JSON array of\n`{\"node\",\"shape\",\"status\",\"reason\"?}` objects, one per resolved association, in the\nengine's own deterministic order (query selectors de-duplicate and sort by term\nstring). That is `purrdf_shex`'s single rendered form, so there is no `--format`\nchoice to make and no second renderer to disagree with it.\n\nExit codes: **0** whether every association CONFORMS or none does. **1** for a\nmalformed schema, a schema that violates the spec §5.7 structural requirements, an\nunresolved `IMPORT`, an `EXTERNAL` shape with no semantics to decide against, a\nmalformed shape map, or an unreadable data graph. **2** for a usage error. There is no\n**3**: the ShEx engine takes no execution governors.\n\nThe one-line verdict (`shex conformant true|false`) and the entry counts are ALWAYS\nwritten to stderr, for the reason `validate`'s are.", spec: <ShexArgs as Node>::spec() },
            Variant { name: "describe", summary: "Extract the Symmetric Concise Bounded Description of one or more resources.", details: "Extract the Symmetric Concise Bounded Description of one or more resources.\n\nThe SCBD is what `purrdf_core::describe` computes and what SPARQL `DESCRIBE` returns\nin this engine — one authority, reached here through the same `Describer` rather than\nre-derived. It is symmetric (incoming links as well as outgoing), closes blank nodes\ntransitively in both directions, and carries the RDF 1.2 statement layer: the reifiers\nwhose reified triple touches the closure, and their annotations.\n\nA dedicated verb rather than sugar over `query \"DESCRIBE <iri>\"`, for three reasons an\noperator meets immediately. The SPARQL route's `--results-format` defaults to `json`,\nwhich is illegal for a graph result — so the obvious `purrdf query --data d.ttl\n'DESCRIBE <x>'` HARD-FAILS, while `describe` resolves `--to`/the `OUT` extension\nexactly as `convert` and `reason` do. It takes IRIs as ARGUMENTS, so a script naming\na resource does not have to build SPARQL text around it. And being an RDF-emitting\nverb, `--loss-ledger` and `--jsonld-options` apply to it exactly as they do to\n`convert` — a description whose statement layer cannot survive the target syntax\nrecords the drop instead of losing it silently.", spec: <DescribeArgs as Node>::spec() },
            Variant { name: "pack", summary: "Pack container utilities.", details: "Pack container utilities.", spec: Spec { args: Vec::from([

]), groups: Vec::new(), subcommands: Some(<PackCommand as Subcommands>::variants()) } },
            Variant { name: "shacl", summary: "Prepared SHACL shapes-product utilities.", details: "Prepared SHACL shapes-product utilities.\n\nA shapes graph is parsed, analyzed and compiled before a single focus node is\nlooked at, and that work is identical on every validation of the same document.\n`shacl pack` does it once and writes the result as a prepared product; `validate\n--shapes-product` restores it instead of re-parsing. `verify` and `explain` are the\nadmission surface for those bytes — a product that comes back from disk is\nuntrusted, and both verbs report a refusal's DIMENSION so a caller can tell a\ncorrupt cache from a stale artifact from their own misconfiguration.", spec: Spec { args: Vec::from([

]), groups: Vec::new(), subcommands: Some(<ShaclCommand as Subcommands>::variants()) } },
            Variant { name: "rules", summary: "Run a rule set over a data graph and write the INFERENCE GRAPH: the SHACL 1.2 rules of a shapes graph (`--shapes`), or a SPARQL 1.2 RL rule set (`--srl`).", details: "Run a rule set over a data graph and write the INFERENCE GRAPH: the SHACL 1.2 rules\nof a shapes graph (`--shapes`), or a SPARQL 1.2 RL rule set (`--srl`).\n\nThe output is the inferred triples alone — SHACL 1.2 Inference Rules' \"inferred\ntriples\", SPARQL 1.2 RL's \"graph GI of inferred triples\" — never the data graph they\nwere inferred from, serialized in the `--to` syntax in one canonical order, so two\nruns with the same supplied coordinates and inputs write identical bytes. Both frontends lower to the one\nrules engine every PurRDF host reaches (`purrdf_shapes::infer`,\n`purrdf_shapes::srl::infer`).\n\nExit codes: **0** when the rule set ran to completion, whether it inferred anything\nor not. **1** for a malformed data graph, shapes graph or rule set; a rule set that is\nill-formed or cannot be stratified; a `sh:ruleProcessor` this engine does not handle;\na rule that fails during execution; a rule set that holds or enumerates more than\n`--max-stored-facts` or `--max-join-steps` permits; and a rule set that passes\n`--max-term-generating-rounds` or `--max-generated-terms` — SHACL 1.2 Inference Rules\nlets an engine \"report a failure after a pre-configured maximum iteration count has\nbeen exceeded\", and this one does, writing no graph. **2** for a usage error.\n\nThe count of inferred triples is always written to stderr as `rules inferred N`.\n\n`--check` runs no rule: it applies every static check SPARQL 1.2 RL defines to the\n`--srl` rule set — the grammar, the `IMPORTS` closure resolved from `--import`,\nwell-formedness and stratification — reads no data graph, and writes one summary line\nto stdout. It exits **0** when the rule set passes, **1** when a check refuses it\n(naming the stage), and **2** for a usage error or an `--import` pair the closure\nnever reaches, exactly as a run would.", spec: <RulesArgs as Node>::spec() },
            Variant { name: "node-expr", summary: "Evaluate ONE node expression of a shapes graph against a focus node of a data graph — SHACL 1.2 Node Expressions' `evalExpr(expr, focusGraph, focusNode, scope)`.", details: "Evaluate ONE node expression of a shapes graph against a focus node of a data graph\n— SHACL 1.2 Node Expressions' `evalExpr(expr, focusGraph, focusNode, scope)`.\n\nThe expression is a node of the shapes graph, parsed by the shapes parser itself,\nso its custom-function calls, shape references and SPARQL prefixes bind exactly as\nthey would inside a shape. The answer is the expression's output nodes, one\nN-Triples 1.2 term per line, in the order its sequence semantics define.\n\nThe expression is named exactly one way. `--expr` names the node itself.\n`--expr-at NODE --expr-via PREDICATE…` names the node a walk reaches from a named\nnode, each step reaching exactly one value — how an anonymous `[ … ]` expression is\nnamed: `--expr-at ex:S --expr-via sh:values` (IRIs written in full) is `ex:S`'s\n`sh:values` expression, and a W3C `sht:EvalNodeExpr` entry's expression is\n`--expr-at ENTRY --expr-via mf:action --expr-via sht:nodeExpr`. `--expr-turtle` and\n`--expr-turtle-file` give the expression inline, as a Turtle document read under\nthe shapes document's prefixes and base and merged into the shapes graph; the\nexpression is its one root, the blank node that is the subject of a triple and the\nobject of none.\n\nExit codes: **0** when the expression evaluated, whether to nodes or to none.\n**1** for a malformed shapes graph or data graph, an expression that does not parse\nor fails to evaluate, an expression blank node the shapes document never labelled,\na walk step reaching no value or several, and an inline expression that is not\nTurtle or has no single root. **2** for a usage error, including a selector term\nthat is not one. The output count is always written to stderr as `node-expr\noutputs N`, followed by one `shacl diagnostic RULE SHAPE` line per shape of the\nshapes graph's `owl:imports` closure with an empty `sh:in` or `sh:xone` list — the\nmandatory diagnostic every run reports, exactly as `validate` and `rules` print it.\nA diagnostic changes no output and no exit code.", spec: { let mut spec = <NodeExprArgs as Node>::spec(); spec.groups.push(Group { ids: &["expr", "expr_at", "expr_turtle", "expr_turtle_file"], required: true }); spec } },
            Variant { name: "shapes", summary: "Shapes-graph authoring tools.", details: "Shapes-graph authoring tools.", spec: Spec { args: Vec::from([

]), groups: Vec::new(), subcommands: Some(<ShapesCommand as Subcommands>::variants()) } },
        ]
    }

    fn build(p: &Parsed) -> Result<Self, ArgError> {
        match p.name {
            "document-expand" => Ok(Self::DocumentExpand(<DocumentExpandArgs as Node>::build(
                p,
            )?)),
            "document-compact" => Ok(Self::DocumentCompact(<DocumentCompactArgs as Node>::build(
                p,
            )?)),
            "document-flatten" => Ok(Self::DocumentFlatten(<DocumentFlattenArgs as Node>::build(
                p,
            )?)),
            "document-frame" => Ok(Self::DocumentFrame(<DocumentFrameArgs as Node>::build(p)?)),
            "yaml-source" => Ok(Self::YamlSource {
                command: <crate::yaml_source::Command as Subcommands>::build(p.subcommand()?)?,
            }),
            "word-id" => Ok(Self::WordId {
                command: <crate::word_id::Command as Subcommands>::build(p.subcommand()?)?,
            }),
            "fingerprint" => Ok(Self::Fingerprint(<FingerprintArgs as Node>::build(p)?)),
            "shape" => Ok(Self::Shape(<ShapeArgs as Node>::build(p)?)),
            "glob-rdf" => Ok(Self::GlobRdf(<GlobRdfArgs as Node>::build(p)?)),
            "glob-files-rdf" => Ok(Self::GlobFilesRdf(<GlobFilesRdfArgs as Node>::build(p)?)),
            "glob-description-rdf" => Ok(Self::GlobDescriptionRdf(
                <GlobDescriptionRdfArgs as Node>::build(p)?,
            )),
            "glob-set" => Ok(Self::GlobSet(<GlobSetArgs as Node>::build(p)?)),
            "glob" => Ok(Self::Glob(<GlobArgs as Node>::build(p)?)),
            "geo" => Ok(Self::Geo(<GeoArgs as Node>::build(p)?)),
            "convert" => Ok(Self::Convert(<ConvertArgs as Node>::build(p)?)),
            "query" => Ok(Self::Query(<QueryArgs as Node>::build(p)?)),
            "update" => Ok(Self::Update(<UpdateArgs as Node>::build(p)?)),
            "reason" => Ok(Self::Reason(<ReasonArgs as Node>::build(p)?)),
            "entails" => {
                let m = &p.matches;
                Ok(Self::Entails {
                    import_yamlld_input_options: m.strings("import_yamlld_input_options")?,
                    regime: m.choice_req::<CliRegime>("regime")?,
                    premise: m.string("premise")?,
                    yamlld_input_options: m.opt_path("yamlld_input_options"),
                    conclusion_yamlld_input_options: m.opt_path("conclusion_yamlld_input_options"),
                    conclusion: m.opt_string("conclusion")?,
                    pattern: m.opt_string("pattern")?,
                    verify: m.flag("verify"),
                    imports: m.strings("imports")?,
                    max_stored_facts: m.parsed("max_stored_facts", parse_number::<u64>)?,
                    max_join_steps: m.parsed("max_join_steps", parse_number::<u64>)?,
                    max_term_arena_bytes: m.parsed("max_term_arena_bytes", parse_number::<u64>)?,
                    report: m.opt_opt_path("report"),
                    from: m.choice::<CliRdfFormat>("from")?,
                    base: m.parsed("base", parse_base_iri)?,
                    output: m.string("output")?,
                })
            }
            "consistency" => Ok(Self::Consistency(<ConsistencyArgs as Node>::build(p)?)),
            "project" => Ok(Self::Project(<ProjectArgs as Node>::build(p)?)),
            "lift" => Ok(Self::Lift(<LiftArgs as Node>::build(p)?)),
            "serve" => Ok(Self::Serve(ServeArgs::build(p)?)),
            "snapshot-query" => Ok(Self::SnapshotQuery(crate::snapshot_query::Query::build(p)?)),
            "validate" => Ok(Self::Validate(<ValidateArgs as Node>::build(p)?)),
            "shex" => Ok(Self::Shex(<ShexArgs as Node>::build(p)?)),
            "describe" => Ok(Self::Describe(<DescribeArgs as Node>::build(p)?)),
            "pack" => Ok(Self::Pack {
                command: <PackCommand as Subcommands>::build(p.subcommand()?)?,
            }),
            "shacl" => Ok(Self::Shacl {
                command: <ShaclCommand as Subcommands>::build(p.subcommand()?)?,
            }),
            "rules" => Ok(Self::Rules(<RulesArgs as Node>::build(p)?)),
            "node-expr" => Ok(Self::NodeExpr(<NodeExprArgs as Node>::build(p)?)),
            "shapes" => Ok(Self::Shapes {
                command: <ShapesCommand as Subcommands>::build(p.subcommand()?)?,
            }),
            other => Err(ArgError(format!("unknown subcommand '{other}'"))),
        }
    }
}

impl Command {
    /// Whether this command has a production path that can resolve a GTS source.
    pub(crate) const fn accepts_gts_input(&self) -> bool {
        matches!(
            self,
            Self::Convert(_)
                | Self::Query(_)
                | Self::Update(_)
                | Self::Reason(_)
                | Self::Entails { .. }
                | Self::Consistency(_)
                | Self::Project(_)
                | Self::Validate(_)
                | Self::Shex(_)
                | Self::Describe(_)
                | Self::Rules(RulesArgs { check: None, .. })
                | Self::NodeExpr(_)
                | Self::Shapes { .. }
                | Self::Shacl {
                    command: ShaclCommand::Pack { .. }
                }
        )
    }

    /// Whether this command mode can perform a canonical run.
    pub(crate) const fn accepts_canonicalization(&self) -> bool {
        self.accepts_gts_input()
            || matches!(
                self,
                Self::Pack {
                    command: PackCommand::Verify { .. }
                } | Self::Shacl {
                    command: ShaclCommand::Verify { .. }
                }
            )
    }
}

/// The arguments of the `document-expand` subcommand.
#[derive(Debug)]
pub(crate) struct DocumentExpandArgs {
    pub request: String,
    pub input: String,
    pub output: String,
}

impl Node for DocumentExpandArgs {
    fn args() -> Vec<Arg> {
        vec![
            Arg::new(
                "request",
                Kind::Value,
                "REQUEST",
                "Closed version-one request JSON path, or - for standard input.",
            )
            .long("request")
            .required(),
            Arg::new(
                "input",
                Kind::Positional,
                "INPUT",
                "Original source path, or - for standard input.",
            )
            .required(),
            Arg::new(
                "output",
                Kind::Positional,
                "OUTPUT",
                "Expanded JSON destination, or - for standard output.",
            )
            .required(),
        ]
    }

    fn build(p: &Parsed) -> Result<Self, ArgError> {
        let m = &p.matches;
        Ok(Self {
            request: m.string("request")?,
            input: m.string("input")?,
            output: m.string("output")?,
        })
    }
}

/// The arguments of the `document-compact` subcommand.
#[derive(Debug)]
pub(crate) struct DocumentCompactArgs {
    pub request: String,
    pub input: String,
    pub output: String,
}

impl Node for DocumentCompactArgs {
    fn args() -> Vec<Arg> {
        vec![
            Arg::new(
                "request",
                Kind::Value,
                "REQUEST",
                "Closed version-one request JSON path, or - for standard input.",
            )
            .long("request")
            .required(),
            Arg::new(
                "input",
                Kind::Positional,
                "INPUT",
                "Original source path, or - for standard input.",
            )
            .required(),
            Arg::new(
                "output",
                Kind::Positional,
                "OUTPUT",
                "Compacted JSON destination, or - for standard output.",
            )
            .required(),
        ]
    }

    fn build(p: &Parsed) -> Result<Self, ArgError> {
        let m = &p.matches;
        Ok(Self {
            request: m.string("request")?,
            input: m.string("input")?,
            output: m.string("output")?,
        })
    }
}

/// The arguments of the `document-flatten` subcommand.
#[derive(Debug)]
pub(crate) struct DocumentFlattenArgs {
    pub request: String,
    pub input: String,
    pub output: String,
}

impl Node for DocumentFlattenArgs {
    fn args() -> Vec<Arg> {
        vec![
            Arg::new(
                "request",
                Kind::Value,
                "REQUEST",
                "Closed version-one request JSON path, or - for standard input.",
            )
            .long("request")
            .required(),
            Arg::new(
                "input",
                Kind::Positional,
                "INPUT",
                "Original source path, or - for standard input.",
            )
            .required(),
            Arg::new(
                "output",
                Kind::Positional,
                "OUTPUT",
                "Flattened JSON destination, or - for standard output.",
            )
            .required(),
        ]
    }

    fn build(p: &Parsed) -> Result<Self, ArgError> {
        let m = &p.matches;
        Ok(Self {
            request: m.string("request")?,
            input: m.string("input")?,
            output: m.string("output")?,
        })
    }
}

/// Operator inputs for one loopback site host.
#[derive(Debug)]
pub(crate) struct ServeArgs {
    pub archive: String,
    pub policy: String,
    pub port: u16,
}

impl Node for ServeArgs {
    fn args() -> Vec<Arg> {
        vec![
            Arg::new(
                "archive",
                Kind::Positional,
                "ARCHIVE",
                "Signed site release.",
            )
            .required(),
            Arg::new(
                "policy",
                Kind::Value,
                "FILE",
                "Independent site policy JSON.",
            )
            .long("policy")
            .required(),
            Arg::new(
                "port",
                Kind::Value,
                "PORT",
                "Public IPv4 loopback port. Zero requests an assigned port.",
            )
            .long("port")
            .required(),
        ]
    }
    fn build(p: &Parsed) -> Result<Self, ArgError> {
        let m = &p.matches;
        Ok(Self {
            archive: m.string("archive")?,
            policy: m.string("policy")?,
            port: m
                .string("port")?
                .parse()
                .map_err(|_| ArgError("invalid listener port".into()))?,
        })
    }
}

/// The arguments of the `document-frame` subcommand.
#[derive(Debug)]
pub(crate) struct DocumentFrameArgs {
    pub request: String,
    pub input: String,
    pub frame: String,
    pub output: String,
}

impl Node for DocumentFrameArgs {
    fn args() -> Vec<Arg> {
        vec![
            Arg::new(
                "request",
                Kind::Value,
                "REQUEST",
                "Closed version-one request JSON path, or - for standard input.",
            )
            .long("request")
            .required(),
            Arg::new(
                "input",
                Kind::Positional,
                "INPUT",
                "Original source path, or - for standard input.",
            )
            .required(),
            Arg::new(
                "frame",
                Kind::Positional,
                "FRAME",
                "Original frame path, or - for standard input.",
            )
            .required(),
            Arg::new(
                "output",
                Kind::Positional,
                "OUTPUT",
                "Framed JSON destination, or - for standard output.",
            )
            .required(),
        ]
    }

    fn build(p: &Parsed) -> Result<Self, ArgError> {
        let m = &p.matches;
        Ok(Self {
            request: m.string("request")?,
            input: m.string("input")?,
            frame: m.string("frame")?,
            output: m.string("output")?,
        })
    }
}

// The arguments of the `Fingerprint` subcommand, kept out of the enum so the
// derive-generated builder functions stay small in an unoptimized build.
#[derive(Debug)]
pub(crate) struct FingerprintArgs {
    pub digest: String,
    pub symbols: usize,
    pub max_bytes: usize,
    pub max_work: u64,
}

impl Node for FingerprintArgs {
    fn args() -> Vec<Arg> {
        vec![
            Arg::new(
                "digest",
                Kind::Value,
                "DIGEST",
                "Complete 64-digit hexadecimal digest; either case is accepted.",
            )
            .long("digest")
            .required(),
            Arg::new(
                "symbols",
                Kind::Value,
                "SYMBOLS",
                "Positive number of emoji and corresponding spoken labels.",
            )
            .long("symbols")
            .required()
            .checked(|raw| parse_number::<usize>(raw).map(drop)),
            Arg::new(
                "max_bytes",
                Kind::Value,
                "MAX_BYTES",
                "Inclusive live UTF-8 rendering-storage allowance.",
            )
            .long("max-bytes")
            .required()
            .checked(|raw| parse_number::<usize>(raw).map(drop)),
            Arg::new(
                "max_work",
                Kind::Value,
                "MAX_WORK",
                "Inclusive native parse, scan and output-copy work allowance.",
            )
            .long("max-work")
            .required()
            .checked(|raw| parse_number::<u64>(raw).map(drop)),
        ]
    }

    fn build(p: &Parsed) -> Result<Self, ArgError> {
        let m = &p.matches;
        Ok(Self {
            digest: m.string("digest")?,
            symbols: m.parsed_req("symbols", parse_number::<usize>)?,
            max_bytes: m.parsed_req("max_bytes", parse_number::<usize>)?,
            max_work: m.parsed_req("max_work", parse_number::<u64>)?,
        })
    }
}

#[derive(Debug)]
pub(crate) struct ShapeArgs {
    pub from: Option<CliRdfFormat>,
    pub base: Option<String>,
    pub no_labelling: bool,
    pub labelling_limit: Option<u64>,
    pub input: String,
}

impl Node for ShapeArgs {
    fn args() -> Vec<Arg> {
        vec![
            Arg::new("from", Kind::Value, "FORMAT", "Input format override.")
                .long("from")
                .choice::<CliRdfFormat>(),
            Arg::new(
                "base",
                Kind::Value,
                "IRI",
                "Base IRI for relative input references.",
            )
            .long("base"),
            Arg::new(
                "no_labelling",
                Kind::Switch,
                "NO_LABELLING",
                "Omit the canonical labelling figure.",
            )
            .long("no-labelling"),
            Arg::new(
                "labelling_limit",
                Kind::Value,
                "UNITS",
                "Bound the search for the canonical labelling figure.",
            )
            .long("labelling-limit")
            .conflicts(&["no_labelling"])
            .checked(|value| parse_number::<u64>(value).map(drop)),
            Arg::new(
                "input",
                Kind::Positional,
                "IN",
                "Input path, or - for stdin.",
            )
            .default_value("-"),
        ]
    }

    fn build(p: &Parsed) -> Result<Self, ArgError> {
        let m = &p.matches;
        Ok(Self {
            from: m.choice::<CliRdfFormat>("from")?,
            base: m
                .opt_string("base")?
                .map(|base| {
                    parse_base_iri(&base)
                        .map_err(|_| ArgError("shape: --base requires an absolute IRI".into()))
                })
                .transpose()?,
            no_labelling: m.flag("no_labelling"),
            labelling_limit: m.parsed("labelling_limit", parse_number::<u64>)?,
            input: m.string("input")?,
        })
    }
}

// The arguments of the `GlobSet` subcommand, kept out of the enum so the
// derive-generated builder functions stay small in an unoptimized build.
#[derive(Debug)]
pub(crate) struct GlobSetArgs {
    pub value: String,
    pub patterns: Vec<String>,
    pub mode: GlobMode,
    pub surface: GlobSurface,
    pub max_work: u64,
}

impl Node for GlobSetArgs {
    fn args() -> Vec<Arg> {
        vec![
            Arg::new(
                "value",
                Kind::Positional,
                "VALUE",
                "Verbatim literal value or IRI reference.",
            )
            .required(),
            Arg::new(
                "patterns",
                Kind::Multiple,
                "PATTERNS",
                "Source pattern, repeatable; order and duplicate occurrences survive.",
            )
            .long("pattern"),
            Arg::new(
                "mode",
                Kind::Value,
                "MODE",
                "Treat slashes as ordinary text or path-component boundaries.",
            )
            .long("mode")
            .required()
            .choice::<GlobMode>(),
            Arg::new(
                "surface",
                Kind::Value,
                "SURFACE",
                "Select the literal or an exact lexical component of a parsed IRI.",
            )
            .long("surface")
            .required()
            .choice::<GlobSurface>(),
            Arg::new(
                "max_work",
                Kind::Value,
                "MAX_WORK",
                "Aggregate work allowance; exhaustion publishes no result.",
            )
            .long("max-work")
            .required()
            .checked(|raw| parse_number::<u64>(raw).map(drop)),
        ]
    }

    fn build(p: &Parsed) -> Result<Self, ArgError> {
        let m = &p.matches;
        Ok(Self {
            value: m.string("value")?,
            patterns: m.strings("patterns")?,
            mode: m.choice_req::<GlobMode>("mode")?,
            surface: m.choice_req::<GlobSurface>("surface")?,
            max_work: m.parsed_req("max_work", parse_number::<u64>)?,
        })
    }
}

// The arguments of the `Glob` subcommand, kept out of the enum so the
// derive-generated builder functions stay small in an unoptimized build.
#[derive(Debug)]
pub(crate) struct GlobArgs {
    pub pattern: String,
    pub value: String,
    pub mode: GlobMode,
    pub surface: GlobSurface,
    pub max_work: u64,
}

impl Node for GlobArgs {
    fn args() -> Vec<Arg> {
        vec![
            Arg::new(
                "pattern",
                Kind::Positional,
                "PATTERN",
                "Unicode pattern in the purrdf-glob-v2 language.",
            )
            .required(),
            Arg::new(
                "value",
                Kind::Positional,
                "VALUE",
                "Verbatim literal value or IRI reference.",
            )
            .required(),
            Arg::new(
                "mode",
                Kind::Value,
                "MODE",
                "Treat slashes as ordinary text or path-component boundaries.",
            )
            .long("mode")
            .required()
            .choice::<GlobMode>(),
            Arg::new(
                "surface",
                Kind::Value,
                "SURFACE",
                "Select the literal or an exact lexical component of a parsed IRI.",
            )
            .long("surface")
            .required()
            .choice::<GlobSurface>(),
            Arg::new(
                "max_work",
                Kind::Value,
                "MAX_WORK",
                "Maximum deterministic work units; exhaustion publishes no decision.",
            )
            .long("max-work")
            .required()
            .checked(|raw| parse_number::<u64>(raw).map(drop)),
        ]
    }

    fn build(p: &Parsed) -> Result<Self, ArgError> {
        let m = &p.matches;
        Ok(Self {
            pattern: m.string("pattern")?,
            value: m.string("value")?,
            mode: m.choice_req::<GlobMode>("mode")?,
            surface: m.choice_req::<GlobSurface>("surface")?,
            max_work: m.parsed_req("max_work", parse_number::<u64>)?,
        })
    }
}

// The arguments of the `Geo` subcommand, kept out of the enum so the
// derive-generated builder functions stay small in an unoptimized build.
#[derive(Debug)]
pub(crate) struct GeoArgs {
    pub input: String,
    pub output: String,
}

impl Node for GeoArgs {
    fn args() -> Vec<Arg> {
        vec![
            Arg::new(
                "input",
                Kind::Positional,
                "INPUT",
                "Request JSON source; `-` reads standard input.",
            )
            .default_value("-"),
            Arg::new(
                "output",
                Kind::Positional,
                "OUTPUT",
                "Canonical response; `-` writes stdout. Operational failures use stderr.",
            )
            .default_value("-"),
        ]
    }

    fn build(p: &Parsed) -> Result<Self, ArgError> {
        let m = &p.matches;
        Ok(Self {
            input: m.string("input")?,
            output: m.string("output")?,
        })
    }
}

// The arguments of the `Convert` subcommand, kept out of the enum so the
// derive-generated builder functions stay small in an unoptimized build.
#[derive(Debug)]
pub(crate) struct ConvertArgs {
    pub import_yamlld_input_options: Vec<String>,
    pub yamlld_input_options: Option<PathBuf>,
    pub from: Option<CliRdfFormat>,
    pub inputs: Vec<String>,
    pub transport: CliTransport,
    pub to: Option<CliRdfFormat>,
    pub base: Option<String>,
    pub entailment: Option<CliRegime>,
    pub rules: Option<PathBuf>,
    #[allow(clippy::option_option)]
    pub report: Option<Option<PathBuf>>,
    pub max_stored_facts: Option<u64>,
    pub max_join_steps: Option<u64>,
    pub max_term_arena_bytes: Option<u64>,
    pub imports: Vec<String>,
    pub canonical: bool,
    pub input: String,
    pub output: String,
}

impl Node for ConvertArgs {
    fn args() -> Vec<Arg> {
        vec![
Arg::new("import_yamlld_input_options", Kind::Multiple, "IRI=PATH", "Independent YAML-LD Basic options for one premise RDF import; repeatable.")
                .long("import-yamlld-input-options")
                .requires(&["imports", "entailment"]),
Arg::new("yamlld_input_options", Kind::Value, "PATH", "Closed version-one YAML-LD Basic input-options JSON file.")
                .long("yamlld-input-options")
                .binary(),
Arg::new("from", Kind::Value, "FROM", "Input format override; inferred from each input's extension when omitted.\nApplies to EVERY source in the list, including each `--input`.")
                .long("from")
                .choice::<CliRdfFormat>(),
Arg::new("inputs", Kind::Multiple, "PATH", "An ADDITIONAL input source, repeatable. The effective ordered source list\nis the positional `IN` followed by each `--input` in the order written;\ntwo or more sources are merged with the deterministic dataset union, under\na separate blank-node scope per source.")
                .long("input"),
Arg::new("transport", Kind::Value, "ENCODING", "How a gzip/zstd transport wrapper around each input is handled: `auto`\nsniffs the leading bytes then the filename suffix, `none` reads the bytes\nverbatim, and `gzip`/`zstd` decode under exactly that encoding. A\ntruncated or corrupt stream is always a hard failure, never a short read.")
                .long("transport")
                .default_value("auto")
                .choice::<CliTransport>(),
Arg::new("to", Kind::Value, "TO", "Output format override; inferred from the output extension when omitted.")
                .long("to")
                .choice::<CliRdfFormat>(),
Arg::new("base", Kind::Value, "IRI", "Base IRI, on BOTH legs of the conversion. A relative IRI in the input\nresolves against it while parsing, and a target syntax that can write a\nbase directive (turtle, trig, rdfxml, jsonld, yamlld) emits it as the\noutput document's base and relativizes against it; a target that cannot\n(ntriples, nquads, trix, hextuples) writes absolute IRIs. When omitted, a\nfilesystem input still parses under its own `file://` retrieval IRI —\nstdin has none, so a relative IRI there is an error — and no base is\nwritten on output.")
                .long("base")
                .checked(|raw| parse_base_iri(raw).map(drop)),
Arg::new("entailment", Kind::Value, "REGIME", "Materialize an entailment regime's closure in memory before\nserializing (applied before `--canonical`).")
                .long("entailment")
                .choice::<CliRegime>(),
Arg::new("rules", Kind::Value, "FILE", "RIF-in-XML rule document for `rif`; required by that regime and\nrefused for every other (their rule table is the specification's).")
                .long("rules")
                .binary(),
Arg::new("report", Kind::Optional, "PATH", "Surface the reasoning report for `--entailment`: bare writes it to\nstderr, `--report=PATH` writes it to PATH. Requires `--entailment`.")
                .long("report")
                .binary(),
Arg::new("max_stored_facts", Kind::Value, "N", "Permit exactly `N` facts in each evaluation store — one per graph of the input,\nholding its triples, the regime's axioms and every conclusion — for the `rdf`,\n`rdfs`, `owl-rl` and `d` regimes; one more fails the run (exit 1) naming the limit\nand the numbers. Omitted, no logical ceiling is applied. The limit can only refuse:\na run it admits writes exactly the closure a larger limit would.")
                .long("max-stored-facts")
                .requires(&["entailment"])
                .checked(|raw| parse_number::<u64>(raw).map(drop)),
Arg::new("max_join_steps", Kind::Value, "N", "Permit exactly `N` join steps — candidate solutions the rule bodies enumerate —\nfor the `rdf`, `rdfs`, `owl-rl` and `d` regimes; one more fails the run (exit 1)\nnaming the limit and the numbers. Omitted, no logical ceiling is applied.")
                .long("max-join-steps")
                .requires(&["entailment"])
                .checked(|raw| parse_number::<u64>(raw).map(drop)),
Arg::new("max_term_arena_bytes", Kind::Value, "BYTES", "Permit exactly `BYTES` bytes of interned term spellings while materializing the\n`rdf`, `rdfs`, `owl-rl` or `d` closure; one more fails the run (exit 1) naming\nthe limit and the numbers. Omitted, no logical ceiling is applied.")
                .long("max-term-arena-bytes")
                .requires(&["entailment"])
                .checked(|raw| parse_number::<u64>(raw).map(drop)),
Arg::new("imports", Kind::Multiple, "IRI=FILE", "An `owl:imports` the premise declares, resolved to a local document:\nrepeatable, `IRI=FILE`, followed transitively. OWL 2 defines an ontology's\nimports closure to BE the ontology, so the `--entailment` closure is\nmaterialized over the premise — the merged sources — with every imported document. PurRDF fetches nothing: an\n`owl:imports` no pair resolves, that does not name the premise document itself\n(a source's `file://` retrieval IRI or `--base`), and whose ontology the premise does\nnot already hold, is refused by name (exit 1), and a pair the closure never\nreaches is refused as unused (exit 2). The premise's imports are the\n`owl:imports` on its own IRI, on an `owl:Ontology` header, on a\n`sh:ShapesGraph`, or on a node naming one of those as its `owl:versionIRI`; any\nother is a premise triple. The IRI half must be ABSOLUTE.")
                .long("import")
                .requires(&["entailment"]),
Arg::new("canonical", Kind::Switch, "CANONICAL", "Emit the canonical line-sequence N-Quads instead of `--to`. Canonical output is\nalways N-Quads, so `--to` may be omitted — and is REFUSED (not silently\nignored) when named beside `--canonical`, since it would otherwise be\naccepted and never read. Combine with `--entailment` to canonicalize the\nclosure.")
                .long("canonical"),
Arg::new("input", Kind::Positional, "IN", "First input path `IN`, or `-` for stdin (which requires `--from`). Every\n`--input` is appended AFTER this one.")
                .default_value("-"),
Arg::new("output", Kind::Positional, "OUT", "Output path `OUT`, or `-` for stdout (which requires `--to`).")
                .default_value("-"),
        ]
    }

    fn build(p: &Parsed) -> Result<Self, ArgError> {
        let m = &p.matches;
        Ok(Self {
            import_yamlld_input_options: m.strings("import_yamlld_input_options")?,
            yamlld_input_options: m.opt_path("yamlld_input_options"),
            from: m.choice::<CliRdfFormat>("from")?,
            inputs: m.strings("inputs")?,
            transport: m.choice_req::<CliTransport>("transport")?,
            to: m.choice::<CliRdfFormat>("to")?,
            base: m.parsed("base", parse_base_iri)?,
            entailment: m.choice::<CliRegime>("entailment")?,
            rules: m.opt_path("rules"),
            report: m.opt_opt_path("report"),
            max_stored_facts: m.parsed("max_stored_facts", parse_number::<u64>)?,
            max_join_steps: m.parsed("max_join_steps", parse_number::<u64>)?,
            max_term_arena_bytes: m.parsed("max_term_arena_bytes", parse_number::<u64>)?,
            imports: m.strings("imports")?,
            canonical: m.flag("canonical"),
            input: m.string("input")?,
            output: m.string("output")?,
        })
    }
}

// The arguments of the `Query` subcommand, kept out of the enum so the
// derive-generated builder functions stay small in an unoptimized build.
// Each bool is an independent command-line switch, not a state machine.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug)]
pub(crate) struct QueryArgs {
    pub import_yamlld_input_options: Vec<String>,
    pub yamlld_input_options: Option<PathBuf>,
    pub data: String,
    pub base: Option<String>,
    pub entailment: Option<CliRegime>,
    pub rules: Option<PathBuf>,
    #[allow(clippy::option_option)]
    pub report: Option<Option<PathBuf>>,
    pub imports: Vec<String>,
    pub max_stored_facts: Option<u64>,
    pub max_join_steps: Option<u64>,
    pub max_term_arena_bytes: Option<u64>,
    pub results_format: Option<QueryFormat>,
    pub fuel: Option<u64>,
    pub deadline: Option<std::time::Duration>,
    pub max_answers: Option<u64>,
    pub max_intermediate_cells: Option<u64>,
    pub max_scratch_bytes: Option<u64>,
    pub max_remote_requests: Option<u64>,
    pub max_live_bytes: Option<u64>,
    pub max_udf_depth: Option<u64>,
    pub unlimited_udf_depth: bool,
    pub no_ceiling: bool,
    pub explain: bool,
    pub aggregate_namespace: Option<String>,
    pub provenance_namespace: Option<(String, String)>,
    pub path_relation: Vec<crate::path_relation::PathRelationSpec>,
    pub xpath_regex: Option<Profile>,
    pub division: Option<purrdf_sparql_eval::DivisionPolicy>,
    pub now: Option<String>,
    pub entropy_seed: Option<String>,
    pub content_identity: bool,
    pub query: String,
}

impl Node for QueryArgs {
    fn args() -> Vec<Arg> {
        vec![
Arg::new("import_yamlld_input_options", Kind::Multiple, "IRI=PATH", "Independent YAML-LD Basic options for one premise RDF import; repeatable.")
                .long("import-yamlld-input-options")
                .requires(&["imports", "entailment"]),
Arg::new("yamlld_input_options", Kind::Value, "PATH", "Closed version-one YAML-LD Basic input-options JSON file, for --data only.\nPremise imports keep their default input policy.")
                .long("yamlld-input-options")
                .binary(),
Arg::new("data", Kind::Value, "DATA", "Data-source path (format inferred from its extension). A pack file is\nqueried zero-copy (unless `--entailment` forces materialization).")
                .long("data")
                .required(),
Arg::new("base", Kind::Value, "IRI", "Base IRI for resolving relative IRIs while parsing the data AND in the\nquery text. A CONSTRUCT/DESCRIBE graph written through an RDF\n`--results-format` that can express a base (turtle, trig, rdfxml, jsonld,\nyamlld) is additionally serialized under it; a SPARQL-results\nserialization has no base surface to carry one.")
                .long("base")
                .checked(|raw| parse_base_iri(raw).map(drop)),
Arg::new("entailment", Kind::Value, "REGIME", "Materialize an entailment regime's closure in memory before querying\n(the query then runs over the closure, not the raw view). Combines with\nevery governor flag: the ceilings bound the QUERY over the closure, and\n`--deadline` additionally bounds computing the closure itself. The query\ngovernors never become limits on the reasoning run; `--max-stored-facts`,\n`--max-join-steps` and `--max-term-arena-bytes` are its limits. Like every\nevaluation limit they can only refuse, never truncate a closure. A deadline that expires while the\nclosure is still being computed prints the governor report, writes no rows,\nand exits 3.")
                .long("entailment")
                .choice::<CliRegime>(),
Arg::new("rules", Kind::Value, "FILE", "RIF-in-XML rule document for `rif`; required by that regime and\nrefused for every other (their rule table is the specification's).")
                .long("rules")
                .binary(),
Arg::new("report", Kind::Optional, "PATH", "Surface the reasoning report for `--entailment`: bare writes it to\nstderr, `--report=PATH` writes it to PATH. Requires `--entailment`.")
                .long("report")
                .binary(),
Arg::new("imports", Kind::Multiple, "IRI=FILE", "An `owl:imports` the data declares, resolved to a local document:\nrepeatable, `IRI=FILE`, followed transitively. OWL 2 defines an ontology's\nimports closure to BE the ontology, so the `--entailment` closure the query\nruns over is materialized over the data merged with every imported document.\nPurRDF fetches nothing: an `owl:imports` no pair resolves, that does not name\nthe data document itself (its `file://` retrieval IRI or `--base`), and whose\nontology the data does not already hold, is refused by name (exit 1), and a\npair the closure never reaches is refused as unused (exit 2). The data's\nimports are the `owl:imports` on its own IRI, on an `owl:Ontology` header, on a\n`sh:ShapesGraph`, or on a node naming one of those as its `owl:versionIRI`; any\nother is a data triple. The IRI half must be ABSOLUTE; each document's format\nis inferred from its extension.")
                .long("import")
                .requires(&["entailment"]),
Arg::new("max_stored_facts", Kind::Value, "N", "Permit exactly `N` facts in each evaluation store the `--entailment` closure is\ncomputed in, for the `rdf`, `rdfs`, `owl-rl` and `d` regimes; one more fails the\nrun (exit 1) naming the limit and the numbers. Omitted, no logical ceiling is\napplied. The limit can only refuse: a run it admits answers over exactly the\nclosure a larger limit would.")
                .long("max-stored-facts")
                .requires(&["entailment"])
                .checked(|raw| parse_number::<u64>(raw).map(drop)),
Arg::new("max_join_steps", Kind::Value, "N", "Permit exactly `N` join steps — candidate solutions the rule bodies enumerate —\nwhile the `--entailment` closure is computed, for the `rdf`, `rdfs`, `owl-rl` and\n`d` regimes; one more fails the run (exit 1). Omitted, no logical ceiling is applied.")
                .long("max-join-steps")
                .requires(&["entailment"])
                .checked(|raw| parse_number::<u64>(raw).map(drop)),
Arg::new("max_term_arena_bytes", Kind::Value, "BYTES", "Permit exactly `BYTES` bytes of interned term spellings while materializing the\n`rdf`, `rdfs`, `owl-rl` or `d` closure; one more fails the run (exit 1) naming\nthe limit and the numbers. Omitted, no logical ceiling is applied.")
                .long("max-term-arena-bytes")
                .requires(&["entailment"])
                .checked(|raw| parse_number::<u64>(raw).map(drop)),
Arg::new("results_format", Kind::Value, "RESULTS_FORMAT", "Result serialization: a SPARQL-results format (json/xml/csv/tsv, its media\ntype, or `srj`, in any case) for SELECT/ASK, or an RDF syntax\n(turtle/trig/…) for CONSTRUCT/DESCRIBE. Defaults to `json` when omitted. `None` here (the flag genuinely\nabsent, not merely defaulted) is load-bearing: it is what lets\n`--explain` tell \"the operator asked for a serialization\" apart from\n\"nothing was named\" and refuse the former (see\n`crate::query::refuse_unenforceable_combinations`) rather than\nsilently ignore it.")
                .long("results-format")
                .checked(|raw| parse_query_format(raw).map(drop))
                .possible(query_format_names),
Arg::new("fuel", Kind::Value, "UNITS", "Bound the query's abstract execution steps. The unit is the engine's own\ncharge schedule, which `--explain` prints, so a fuel budget is comparable\nonly against the same schedule. The ceiling is inclusive, and `0` is a valid\none that trips at the first charge. A trip prints the answers it certified\nand exits 3.")
                .long("fuel")
                .checked(|raw| parse_number::<u64>(raw).map(drop)),
Arg::new("deadline", Kind::Value, "DURATION", "Bound the query's wall-clock EVALUATION time: a run of count+unit components\nover `ms`, `s`, `m`, `h` (`750ms`, `30s`, `1m30s`, `2h`). The budget starts\nwhen evaluation starts — reading and parsing the data source happen before\nit — and the engine observes it when it enters an algebra node, so an\nevaluation overruns it by at most one operator rather than being killed\nmid-step. This is not a timeout on the process.")
                .long("deadline")
                .checked(|raw| crate::governors::parse_deadline(raw).map(drop)),
Arg::new("max_answers", Kind::Value, "ROWS", "Bound the ANSWER SEQUENCE: solution rows for SELECT, output statements for\nCONSTRUCT/DESCRIBE (an ASK boolean has no sequence to bound). This is an\noperational ceiling and never `LIMIT`: `LIMIT` is query semantics and applies\nbefore this is tested. Inclusive.")
                .long("max-answers")
                .checked(|raw| parse_number::<u64>(raw).map(drop)),
Arg::new("max_intermediate_cells", Kind::Value, "CELLS", "Bound the largest INTERMEDIATE solution bag, in cells (rows × columns) — the\nceiling that actually bounds allocation. Compared against the largest single\nbag rather than a running total, and a plan whose ESTIMATED peak already\nexceeds it is refused before evaluation starts.")
                .long("max-intermediate-cells")
                .checked(|raw| parse_number::<u64>(raw).map(drop)),
Arg::new("max_scratch_bytes", Kind::Value, "BYTES", "Bound the bytes value-constructing operations mint into the per-query scratch\narena, which grow independently of any row or cell count.")
                .long("max-scratch-bytes")
                .checked(|raw| parse_number::<u64>(raw).map(drop)),
Arg::new("max_remote_requests", Kind::Value, "REQUESTS", "Bound the requests issued to a remote or federated endpoint by a `SERVICE`\nclause. The ceiling is enforced and reported like any other; this binary\nconfigures no federation source, so a `SERVICE` clause fails — or, under\n`SILENT`, is the join identity — before it can be charged.")
                .long("max-remote-requests")
                .checked(|raw| parse_number::<u64>(raw).map(drop)),
Arg::new("max_live_bytes", Kind::Value, "BYTES", "Bound the evaluator workspace bytes a native prepared SELECT holds live at\nonce, inclusive. The report names the peak granted; a ceiling below the peak\nstops the query with a typed incomplete outcome. Refused for a query form\nother than SELECT.")
                .long("max-live-bytes")
                .checked(|raw| parse_number::<u64>(raw).map(drop)),
Arg::new("max_udf_depth", Kind::Value, "DEPTH", "Bound logical user-function depth. The default is thirty-two.")
                .long("max-udf-depth")
                .conflicts(&["unlimited_udf_depth", "explain"])
                .checked(|raw| parse_number::<u64>(raw).map(drop)),
Arg::new("unlimited_udf_depth", Kind::Switch, "UNLIMITED_UDF_DEPTH", "Remove the logical user-function depth ceiling.")
                .long("unlimited-udf-depth")
                .conflicts(&["max_udf_depth", "explain"]),
Arg::new("no_ceiling", Kind::Switch, "NO_CEILING", "Decline every ceiling AND all accounting: the query runs as if no governor\nexisted, rather than metered against ceilings nothing can reach (the base every\ngoverned run otherwise starts from). Combines with `--deadline`, which is a stop\nsignal rather than a ceiling; refused beside any numeric ceiling, and beside\n`--explain`, which meters by definition.")
                .long("no-ceiling")
                .conflicts(&["explain"]),
Arg::new("explain", Kind::Switch, "EXPLAIN", "Print what the engine does with the query and what it costs — the charge\nschedule it was priced under, the per-node ledger with the planner's estimate\nbeside the cardinality that materialized, the cost-based join orders, and the\nper-dimension consumption — INSTEAD of the query's answers. The query is\nevaluated to produce it, under the metering profile: every counter engaged at\na ceiling nothing can reach. The rendering is plain text, so it is refused\nbeside every flag that names something about the ANSWERS: a governor flag,\n`--entailment`, `--results-format` (which serialization to use),\n`--loss-ledger` (which lossy transcode to report), and `--jsonld-options`\n(which JSON-LD/YAML-LD serializer to configure) — none of which this lane\ncan honor.")
                .long("explain"),
Arg::new("aggregate_namespace", Kind::Value, "IRI", "Register purrdf's first-party statistical aggregate set (`MEDIAN`,\n`PERCENTILE`, `STDDEV`, `STDDEV_POP`, `VARIANCE`, `VAR_POP`, `MODE`, `FIRST`,\n`LAST`, `TOPK`) under this IRI namespace, so the query text can call\n`AGG(<{NAMESPACE}NAME>, args…)`, e.g. `AGG(<https://ex.example/agg#MEDIAN>,\n?x)`. There is no default namespace (PurRDF mints no vocabulary IRIs of its\nown) — omit this flag and every one of the ten names is an ordinary\nunregistered custom-aggregate IRI, refused at parse time exactly as before.\nThis is the CLOSED, namespace-only statistical set; it carries no surface for\nan arbitrary caller-defined aggregate, which is host Rust closures that cannot\ncross this command-line boundary as a string.")
                .long("aggregate-namespace"),
Arg::new("provenance_namespace", Kind::Value, "PREFIX=IRI", "Anchor the additive `purrdf` provenance extension under `PREFIX=IRI`\n(e.g. `prov=https://example.org/ns/prov#`) on a SPARQL-results JSON/XML\n`--results-format`. PurRDF mints no vocabulary IRIs of its own — there is no\ndefault namespace, and omitting this flag emits pure-W3C output exactly as\nbefore it existed. `PREFIX` must be a valid XML NCName (neither `xml` nor\n`xmlns`) and `IRI` must be an absolute IRI; CSV/TSV have no extension point,\nso this flag is REFUSED (not silently ignored) when combined with\n`--results-format csv`/`tsv`. Read the extension back with\n`purrdf_sparql_results::provenance_from_json`/`provenance_from_xml` under the\nSAME namespace.")
                .long("provenance-namespace")
                .checked(|raw| crate::query::parse_provenance_namespace(raw).map(drop)),
Arg::new("path_relation", Kind::Multiple, "SPEC", "Register a PATH-WITNESS relation under `iri=`, callable from predicate\nposition as `?start <IRI> ( ?end ?pathId ?len ?step ?node ?edge )`. Repeatable:\none flag registers one relation. Unlike a property path, which answers only\nwith the endpoint pair, this binds the DERIVATION — one row per hop, carrying\nthe traversed statement as a first-class RDF 1.2 term — so `GROUP BY ?pathId`\nwith `ORDER BY ?step` reassembles the whole walk inside the query language.\n\nThe value is semicolon-separated `key=value` pairs:\n`iri=IRI;forward=IRI;inverse=IRI;min-hops=N;max-hops=N;max-paths-per-seed=N;max-expansions=N;mode=walk|shortest`.\n`forward`/`inverse` build the hop's ordered alternation of directed predicates\nand may each repeat; at least one must appear. Every other key is MANDATORY and\nhas NO default: PurRDF mints no vocabulary IRIs of its own, so the relation IRI\nis caller-supplied and there is no default namespace, and a traversal envelope\nthis binary invented would be a limit the operator never read — a zero-hop path\nhas no witness and an unbounded depth is a stack-overflow abort. `mode=walk`\nenumerates every simple-prefix witness (exponential in the worst case);\n`mode=shortest` yields one shortest witness per reachable pair (polynomial).\n\n`;` is legal inside an IRI, so the separator is escapable: write `\\;` for a\nliteral semicolon and `\\\\` for a literal backslash. Any other backslash escape\nis refused rather than passed through, so a typo cannot become a predicate that\nregisters and then silently matches nothing.\n\nBeside `--entailment`, the step is snapshotted over the CLOSURE — the dataset\nthe query is answered over — so a regime that DERIVES a quad under the step's\npredicate widens the walk exactly as it widens a `p+` in the same query. The\none refused pairing is `--entailment owl-direct` on an ontology whose\nrestricted chase mints existential witnesses; the refusal names itself and the\nregimes that accept it.")
                .long("path-relation")
                .checked(|raw| crate::path_relation::parse_path_relation(raw).map(drop)),
Arg::new("xpath_regex", Kind::Value, "PROFILE", "Evaluate `REGEX` and `REPLACE` under a DATED native XPath pattern law, named by\nits stable edition-dated name: `xpath-2.0-2010-12-14` (XPath F&O 2.0 Second\nEdition) or `xpath-3.1-2017-03-21` (XPath F&O 3.1). Both laws admit\nbackreferences; only 3.1 admits non-capturing groups and the `q` flag. A pattern\nthe selected law does not define is an expression error, exactly as any other\ninvalid pattern is. A pattern or match that exceeds the native law's production\nresource limits fails the whole query (exit 1) naming the refused resource; it is\nnever an unbound value, a `false` or a dropped row. Omitted, the compatibility\npattern engine runs, exactly as before this flag existed. The name is matched\nexactly, and any other value is a usage error listing the accepted names.")
                .long("xpath-regex")
                .checked(|raw| parse_xpath_regex(raw).map(drop))
                .possible(xpath_regex_names),
Arg::new("division", Kind::Value, "POLICY", "The precision of an `xsd:integer`/`xsd:decimal` quotient, for `/`, `AVG` and\nthe statistical aggregates alike. `exact` answers every quotient with a finite\ndecimal expansion exactly and leaves one without (`1 / 3`) unbound, an\nexpression error (`err:FOAR0002`, reported on stderr by a governed run); `N`\nkeeps `N` fractional\ndigits truncated toward zero, and `N:ROUNDING` rounds them instead\n(`toward-zero`, `away-from-zero`, `floor`, `ceiling`, `half-even`,\n`half-away-from-zero`, `half-toward-zero`, `half-ceiling`, `half-floor`).\nOmitted, exact when terminating or eighteen digits rounded half to even.")
                .long("division")
                .checked(|raw| crate::query::parse_division(raw).map(drop)),
Arg::new("now", Kind::Value, "XSD_DATE_TIME", "Supply the exact `xsd:dateTime` returned by NOW(), including its fraction\nand timezone. Omitted, execution samples the host clock.")
                .long("now")
                .allow_hyphen(),
Arg::new("entropy_seed", Kind::Value, "U64", "Supply the unsigned 64-bit seed for RAND(), UUID() and STRUUID().\nZero is valid. Omitted, execution samples host entropy.")
                .long("entropy-seed")
                .allow_hyphen(),
Arg::new("content_identity", Kind::Switch, "CONTENT_IDENTITY", "Bind the `purrdf-execution` receipt on stderr to the data's content: it then\nalso carries `contentIdentity`, a digest of every row of the data source, and\n`executionIdentity`, which binds the run identity to it. Omitted, the receipt\ncarries the run identity only and the data is never hashed. A run that cannot\nhave an execution identity (`--aggregate-namespace` or `--path-relation` call\ncode nothing certifies) prints its receipt, writes no result and exits 2.\nRefused beside `--entailment`, whose closure is not the data source.")
                .long("content-identity")
                .conflicts(&["entailment"]),
Arg::new("query", Kind::Positional, "QUERY", "The SPARQL query text.")
                .required(),
        ]
    }

    fn build(p: &Parsed) -> Result<Self, ArgError> {
        let m = &p.matches;
        Ok(Self {
            import_yamlld_input_options: m.strings("import_yamlld_input_options")?,
            yamlld_input_options: m.opt_path("yamlld_input_options"),
            data: m.string("data")?,
            base: m.parsed("base", parse_base_iri)?,
            entailment: m.choice::<CliRegime>("entailment")?,
            rules: m.opt_path("rules"),
            report: m.opt_opt_path("report"),
            imports: m.strings("imports")?,
            max_stored_facts: m.parsed("max_stored_facts", parse_number::<u64>)?,
            max_join_steps: m.parsed("max_join_steps", parse_number::<u64>)?,
            max_term_arena_bytes: m.parsed("max_term_arena_bytes", parse_number::<u64>)?,
            results_format: m.parsed("results_format", parse_query_format)?,
            fuel: m.parsed("fuel", parse_number::<u64>)?,
            deadline: m.parsed("deadline", crate::governors::parse_deadline)?,
            max_answers: m.parsed("max_answers", parse_number::<u64>)?,
            max_intermediate_cells: m.parsed("max_intermediate_cells", parse_number::<u64>)?,
            max_scratch_bytes: m.parsed("max_scratch_bytes", parse_number::<u64>)?,
            max_remote_requests: m.parsed("max_remote_requests", parse_number::<u64>)?,
            max_live_bytes: m.parsed("max_live_bytes", parse_number::<u64>)?,
            max_udf_depth: m.parsed("max_udf_depth", parse_number::<u64>)?,
            unlimited_udf_depth: m.flag("unlimited_udf_depth"),
            no_ceiling: m.flag("no_ceiling"),
            explain: m.flag("explain"),
            aggregate_namespace: m.opt_string("aggregate_namespace")?,
            provenance_namespace: m.parsed(
                "provenance_namespace",
                crate::query::parse_provenance_namespace,
            )?,
            path_relation: m
                .parsed_vec("path_relation", crate::path_relation::parse_path_relation)?,
            xpath_regex: m.parsed("xpath_regex", parse_xpath_regex)?,
            division: m.parsed("division", crate::query::parse_division)?,
            now: m.opt_string("now")?,
            entropy_seed: m.opt_string("entropy_seed")?,
            content_identity: m.flag("content_identity"),
            query: m.string("query")?,
        })
    }
}

// The arguments of the `Update` subcommand, kept out of the enum so the
// derive-generated builder functions stay small in an unoptimized build.
#[derive(Debug)]
pub(crate) struct UpdateArgs {
    pub yamlld_input_options: Option<PathBuf>,
    pub now: Option<String>,
    pub entropy_seed: Option<String>,
    pub data: String,
    pub from: Option<CliRdfFormat>,
    pub output: String,
    pub to: Option<CliRdfFormat>,
    pub base: Option<String>,
    pub fuel: Option<u64>,
    pub deadline: Option<std::time::Duration>,
    pub max_intermediate_cells: Option<u64>,
    pub max_scratch_bytes: Option<u64>,
    pub max_remote_requests: Option<u64>,
    pub max_udf_depth: Option<u64>,
    pub unlimited_udf_depth: bool,
    pub no_ceiling: bool,
    pub aggregate_namespace: Option<String>,
    pub path_relation: Vec<crate::path_relation::PathRelationSpec>,
    pub xpath_regex: Option<Profile>,
    pub division: Option<purrdf_sparql_eval::DivisionPolicy>,
    pub graph_existence: purrdf_core::GraphExistenceMode,
    pub update: String,
}

impl Node for UpdateArgs {
    fn args() -> Vec<Arg> {
        vec![
Arg::new("yamlld_input_options", Kind::Value, "PATH", "Closed version-one YAML-LD Basic input-options JSON file, for --data only.")
                .long("yamlld-input-options")
                .binary(),
Arg::new("now", Kind::Value, "XSD_DATE_TIME", "Exact supplied `xsd:dateTime` for every WHERE operation's `NOW()`.\nOmitted, native host-clock behavior is unchanged.")
                .long("now")
                .allow_hyphen(),
Arg::new("entropy_seed", Kind::Value, "U64", "Initial seed for one random stream across this UPDATE request.\nZero is a supplied seed; omitted, native entropy behavior is unchanged.")
                .long("entropy-seed")
                .allow_hyphen(),
Arg::new("data", Kind::Value, "DATA", "Input dataset path; format is inferred from its extension unless `--from` is set.")
                .long("data")
                .required(),
Arg::new("from", Kind::Value, "FROM", "Input format override, required when `--data -` reads stdin.")
                .long("from")
                .choice::<CliRdfFormat>(),
Arg::new("output", Kind::Value, "OUTPUT", "Output path, or `-` for stdout (the default).")
                .long("output")
                .default_value("-"),
Arg::new("to", Kind::Value, "TO", "Output format override, required when `--output -` writes stdout.")
                .long("to")
                .choice::<CliRdfFormat>(),
Arg::new("base", Kind::Value, "IRI", "Base IRI for parsing the data and the UPDATE request, and for the\nmutated dataset on the way out: a `--to` syntax that can express a base\n(turtle, trig, rdfxml, jsonld, yamlld) writes it and relativizes against\nit.")
                .long("base")
                .checked(|raw| parse_base_iri(raw).map(drop)),
Arg::new("fuel", Kind::Value, "UNITS", "Bound abstract execution steps. Inclusive; zero trips on the first charge.")
                .long("fuel")
                .checked(|raw| parse_number::<u64>(raw).map(drop)),
Arg::new("deadline", Kind::Value, "DURATION", "Wall-clock UPDATE budget (`750ms`, `30s`, `1m30s`, `2h`). A trip applies\nnothing, writes no dataset, prints its receipt, and exits 3.")
                .long("deadline")
                .checked(|raw| crate::governors::parse_deadline(raw).map(drop)),
Arg::new("max_intermediate_cells", Kind::Value, "CELLS", "Bound the largest intermediate solution bag in cells (rows × columns).")
                .long("max-intermediate-cells")
                .checked(|raw| parse_number::<u64>(raw).map(drop)),
Arg::new("max_scratch_bytes", Kind::Value, "BYTES", "Bound bytes minted into the per-request scratch arena.")
                .long("max-scratch-bytes")
                .checked(|raw| parse_number::<u64>(raw).map(drop)),
Arg::new("max_remote_requests", Kind::Value, "REQUESTS", "Bound remote/federated requests issued while computing the mutation.")
                .long("max-remote-requests")
                .checked(|raw| parse_number::<u64>(raw).map(drop)),
Arg::new("max_udf_depth", Kind::Value, "DEPTH", "Bound logical user-function depth. The default is thirty-two.")
                .long("max-udf-depth")
                .conflicts(&["unlimited_udf_depth"])
                .checked(|raw| parse_number::<u64>(raw).map(drop)),
Arg::new("unlimited_udf_depth", Kind::Switch, "UNLIMITED_UDF_DEPTH", "Remove the logical user-function depth ceiling.")
                .long("unlimited-udf-depth")
                .conflicts(&["max_udf_depth"]),
Arg::new("no_ceiling", Kind::Switch, "NO_CEILING", "Decline every ceiling AND all accounting, rather than metering the mutation\nagainst ceilings nothing can reach. Combines with `--deadline`; refused beside\nany numeric ceiling.")
                .long("no-ceiling"),
Arg::new("aggregate_namespace", Kind::Value, "IRI", "Register purrdf's first-party statistical aggregate set under this IRI\nnamespace — identical to `query --aggregate-namespace`, reachable from a\n`DELETE`/`INSERT … WHERE` clause through a nested `SELECT … GROUP BY`, which\nis the only place SPARQL UPDATE's grammar admits an aggregate. Omit it and\nevery one of the ten names stays an unregistered custom-aggregate IRI.")
                .long("aggregate-namespace"),
Arg::new("path_relation", Kind::Multiple, "SPEC", "Register a path-witness relation — identical to `query --path-relation`, and\nreachable from a `DELETE`/`INSERT … WHERE` clause, which is a triple-pattern\ncontext exactly as a query's is. The relation is snapshotted from the\nPRE-update dataset, which is the same state the `WHERE` clause matches.")
                .long("path-relation")
                .checked(|raw| crate::path_relation::parse_path_relation(raw).map(drop)),
Arg::new("xpath_regex", Kind::Value, "PROFILE", "Evaluate `REGEX` and `REPLACE` in the request's `WHERE` clauses and templates\nunder a dated native XPath pattern law — identical to `query --xpath-regex`. A\nnative resource refusal fails the request (exit 1) and applies nothing; omitted,\nthe compatibility pattern engine runs.")
                .long("xpath-regex")
                .checked(|raw| parse_xpath_regex(raw).map(drop))
                .possible(xpath_regex_names),
Arg::new("division", Kind::Value, "POLICY", "The precision of an `xsd:integer`/`xsd:decimal` quotient in the request's\n`WHERE` clauses and expressions — identical to `query --division`. Omitted,\nexact when terminating or eighteen digits rounded half to even.")
                .long("division")
                .checked(|raw| crate::query::parse_division(raw).map(drop)),
Arg::new("graph_existence", Kind::Value, "MODE", "Named-graph lifetime: remember-empty retains empty slots until DROP;\nimplicit withdraws a graph when its last physical row is removed.")
                .long("graph-existence")
                .default_value("remember-empty")
                .checked(|raw| crate::update::parse_graph_existence(raw).map(drop)),
Arg::new("update", Kind::Positional, "UPDATE", "The SPARQL UPDATE text.")
                .required(),
        ]
    }

    fn build(p: &Parsed) -> Result<Self, ArgError> {
        let m = &p.matches;
        Ok(Self {
            yamlld_input_options: m.opt_path("yamlld_input_options"),
            now: m.opt_string("now")?,
            entropy_seed: m.opt_string("entropy_seed")?,
            data: m.string("data")?,
            from: m.choice::<CliRdfFormat>("from")?,
            output: m.string("output")?,
            to: m.choice::<CliRdfFormat>("to")?,
            base: m.parsed("base", parse_base_iri)?,
            fuel: m.parsed("fuel", parse_number::<u64>)?,
            deadline: m.parsed("deadline", crate::governors::parse_deadline)?,
            max_intermediate_cells: m.parsed("max_intermediate_cells", parse_number::<u64>)?,
            max_scratch_bytes: m.parsed("max_scratch_bytes", parse_number::<u64>)?,
            max_remote_requests: m.parsed("max_remote_requests", parse_number::<u64>)?,
            max_udf_depth: m.parsed("max_udf_depth", parse_number::<u64>)?,
            unlimited_udf_depth: m.flag("unlimited_udf_depth"),
            no_ceiling: m.flag("no_ceiling"),
            aggregate_namespace: m.opt_string("aggregate_namespace")?,
            path_relation: m
                .parsed_vec("path_relation", crate::path_relation::parse_path_relation)?,
            xpath_regex: m.parsed("xpath_regex", parse_xpath_regex)?,
            division: m.parsed("division", crate::query::parse_division)?,
            graph_existence: m
                .parsed_req("graph_existence", crate::update::parse_graph_existence)?,
            update: m.string("update")?,
        })
    }
}

// The arguments of the `Reason` subcommand, kept out of the enum so the
// derive-generated builder functions stay small in an unoptimized build.
#[derive(Debug)]
pub(crate) struct ReasonArgs {
    pub import_yamlld_input_options: Vec<String>,
    pub yamlld_input_options: Option<PathBuf>,
    pub regime: CliRegime,
    pub rules: Option<PathBuf>,
    #[allow(clippy::option_option)]
    pub report: Option<Option<PathBuf>>,
    pub max_stored_facts: Option<u64>,
    pub max_join_steps: Option<u64>,
    pub max_term_arena_bytes: Option<u64>,
    pub imports: Vec<String>,
    pub from: Option<CliRdfFormat>,
    pub to: Option<CliRdfFormat>,
    pub base: Option<String>,
    pub input: String,
    pub output: String,
}

impl Node for ReasonArgs {
    fn args() -> Vec<Arg> {
        vec![
Arg::new("import_yamlld_input_options", Kind::Multiple, "IRI=PATH", "Independent YAML-LD Basic options for one premise RDF import; repeatable.")
                .long("import-yamlld-input-options")
                .requires(&["imports"]),
Arg::new("yamlld_input_options", Kind::Value, "PATH", "Closed version-one YAML-LD Basic input-options JSON file, for primary IN only.\nImports keep their current input controls and existing --from policy.")
                .long("yamlld-input-options")
                .binary(),
Arg::new("regime", Kind::Value, "REGIME", "The entailment regime to close under.")
                .long("regime")
                .required()
                .choice::<CliRegime>(),
Arg::new("rules", Kind::Value, "FILE", "RIF-in-XML rule document for `rif`; required by that regime and\nrefused for every other (their rule table is the specification's).")
                .long("rules")
                .binary(),
Arg::new("report", Kind::Optional, "PATH", "Surface the reasoning report: bare writes it to stderr,\n`--report=PATH` writes it to PATH.")
                .long("report")
                .binary(),
Arg::new("max_stored_facts", Kind::Value, "N", "Permit exactly `N` facts in each evaluation store — one per graph of the input,\nholding its triples, the regime's axioms and every conclusion — for the `rdf`,\n`rdfs`, `owl-rl` and `d` regimes; one more fails the run (exit 1) naming the limit\nand the numbers. Omitted, no logical ceiling is applied. The limit can only refuse:\na run it admits writes exactly the closure a larger limit would.")
                .long("max-stored-facts")
                .checked(|raw| parse_number::<u64>(raw).map(drop)),
Arg::new("max_join_steps", Kind::Value, "N", "Permit exactly `N` join steps — candidate solutions the rule bodies enumerate —\nfor the `rdf`, `rdfs`, `owl-rl` and `d` regimes; one more fails the run (exit 1)\nnaming the limit and the numbers. Omitted, no logical ceiling is applied.")
                .long("max-join-steps")
                .checked(|raw| parse_number::<u64>(raw).map(drop)),
Arg::new("max_term_arena_bytes", Kind::Value, "BYTES", "Permit exactly `BYTES` bytes of interned term spellings in each evaluation\nstore for the `rdf`, `rdfs`, `owl-rl` and `d` regimes; one more fails the run\n(exit 1) naming the limit and the numbers. Omitted, no logical ceiling is applied.")
                .long("max-term-arena-bytes")
                .checked(|raw| parse_number::<u64>(raw).map(drop)),
Arg::new("imports", Kind::Multiple, "IRI=FILE", "An `owl:imports` the premise declares, resolved to a local document:\nrepeatable, `IRI=FILE`, followed transitively. OWL 2 defines an ontology's\nimports closure to BE the ontology, so the closure is materialized over the\npremise merged with every imported document. PurRDF fetches nothing: an\n`owl:imports` no pair resolves, that does not name the premise document itself\n(its `file://` retrieval IRI or `--base`), and whose ontology the premise does\nnot already hold, is refused by name (exit 1), and a pair the closure never\nreaches is refused as unused (exit 2). The premise's imports are the\n`owl:imports` on its own IRI, on an `owl:Ontology` header, on a\n`sh:ShapesGraph`, or on a node naming one of those as its `owl:versionIRI`; any\nother is a premise triple. The IRI half must be ABSOLUTE.")
                .long("import"),
Arg::new("from", Kind::Value, "FROM", "Input format override (the input and every `--import` document); inferred from\neach path's extension when omitted.")
                .long("from")
                .choice::<CliRdfFormat>(),
Arg::new("to", Kind::Value, "TO", "Output format override; inferred from the output extension when omitted.")
                .long("to")
                .choice::<CliRdfFormat>(),
Arg::new("base", Kind::Value, "IRI", "Base IRI, on BOTH legs. A relative IRI in the input resolves against it\nwhile parsing, and a target syntax that can write a base directive\n(turtle, trig, rdfxml, jsonld, yamlld) emits it as the closure document's\nbase and relativizes against it. When omitted, a filesystem input still\nparses under its own `file://` retrieval IRI; stdin has none, so a\nrelative IRI there is an error.")
                .long("base")
                .checked(|raw| parse_base_iri(raw).map(drop)),
Arg::new("input", Kind::Positional, "IN", "Input path `IN`, or `-` for stdin (which requires `--from`).")
                .default_value("-"),
Arg::new("output", Kind::Positional, "OUT", "Output path `OUT`, or `-` for stdout (which requires `--to`).")
                .default_value("-"),
        ]
    }

    fn build(p: &Parsed) -> Result<Self, ArgError> {
        let m = &p.matches;
        Ok(Self {
            import_yamlld_input_options: m.strings("import_yamlld_input_options")?,
            yamlld_input_options: m.opt_path("yamlld_input_options"),
            regime: m.choice_req::<CliRegime>("regime")?,
            rules: m.opt_path("rules"),
            report: m.opt_opt_path("report"),
            max_stored_facts: m.parsed("max_stored_facts", parse_number::<u64>)?,
            max_join_steps: m.parsed("max_join_steps", parse_number::<u64>)?,
            max_term_arena_bytes: m.parsed("max_term_arena_bytes", parse_number::<u64>)?,
            imports: m.strings("imports")?,
            from: m.choice::<CliRdfFormat>("from")?,
            to: m.choice::<CliRdfFormat>("to")?,
            base: m.parsed("base", parse_base_iri)?,
            input: m.string("input")?,
            output: m.string("output")?,
        })
    }
}

// The arguments of the `Consistency` subcommand, kept out of the enum so the
// derive-generated builder functions stay small in an unoptimized build.
#[derive(Debug)]
pub(crate) struct ConsistencyArgs {
    pub import_yamlld_input_options: Vec<String>,
    pub yamlld_input_options: Option<PathBuf>,
    pub proof: bool,
    pub check_proof: Option<PathBuf>,
    pub step_cap: u32,
    pub work_cap: u32,
    pub imports: Vec<String>,
    pub from: Option<CliRdfFormat>,
    pub base: Option<String>,
    pub input: String,
}

impl Node for ConsistencyArgs {
    fn args() -> Vec<Arg> {
        vec![
Arg::new("import_yamlld_input_options", Kind::Multiple, "IRI=PATH", "Independent YAML-LD Basic options for one premise RDF import; repeatable.")
                .long("import-yamlld-input-options")
                .requires(&["imports"]),
Arg::new("yamlld_input_options", Kind::Value, "PATH", "Closed version-one YAML-LD Basic input-options JSON file, for primary IN only.\nImports keep their current input controls and existing --from policy.")
                .long("yamlld-input-options")
                .binary(),
Arg::new("proof", Kind::Switch, "PROOF", "Also record the run's PROOF TERM and print it after the certificate.\n\nOpt-in, and it costs what it records: the completion graph of every tableau run\nthe decision made. Without it nothing is recorded and the run is exactly the one\nthis command has always made — the verdict and the certificate are byte-identical\neither way, because recording is an observation the reasoner makes of itself\nrather than a lever it reads.\n\nThe document is a `purrdf-dl-proof 1` block: a header derived from the term, then\nthe term's own canonical bytes as lowercase hex. `--check-proof` verifies one.")
                .long("proof"),
Arg::new("check_proof", Kind::Value, "PATH", "CHECK a `purrdf-dl-proof 1` document at PATH against THIS ontology, this question\nand this run's own answer, printing a `purrdf-dl-proof-check 1` report.\n\nNothing about the check trusts the producer: the ontology is the one named on this\ncommand line, the question is re-derived here, and the claims are read out of this\nrun's own answer. A proof for a different ontology, or a proof of a different\nanswer, is refused. A document reading `availability not-recorded` is refused too,\nby name — an answer nobody asked to record is never presented as a verified one.")
                .long("check-proof")
                .binary(),
Arg::new("step_cap", Kind::Value, "N", "Narrow the per-decision round cap the ontology's own size already derives;\n`0` (the default) applies no narrowing and runs under the derived cap alone.\nThis can only TIGHTEN the cap, never loosen it — mirrors the `step_cap`\nparameter [`purrdf_validate::regime::consistency_to_string`] takes, so a\ncaller narrowing here narrows the exact same knob the Python/WASM/C-ABI hosts\ndo. A run this narrows into its cap answers `unknown` (exit 3) rather than\n`false`, never the reverse.")
                .long("step-cap")
                .default_value("0")
                .checked(|raw| parse_number::<u32>(raw).map(drop)),
Arg::new("work_cap", Kind::Value, "N", "Narrow the per-decision WORK cap the ontology's own size already derives; `0`\n(the default) applies no narrowing and runs under the derived cap alone. Like\n`--step-cap` this can only TIGHTEN, and it mirrors the `work_cap` parameter\n[`purrdf_validate::regime::consistency_to_string`] takes.\n\nIt bounds what `--step-cap` structurally cannot. A round is a PASS over the\ncompletion graph rather than a unit of cost, so an ontology can make every\nround enormously more expensive without making the search take more rounds —\none individual co-typed with several equivalence-defined classes does exactly\nthat, and used to grind while the certificate reported a few percent of the\nround budget. This cap counts the matcher, scan, closure and clone work\nitself, and a run that reaches it answers `unknown` (exit 3) with `work` equal\nto `work-budget` in its certificate.")
                .long("work-cap")
                .default_value("0")
                .checked(|raw| parse_number::<u32>(raw).map(drop)),
Arg::new("imports", Kind::Multiple, "IRI=FILE", "An `owl:imports` the ontology declares, resolved to a local document:\nrepeatable, `IRI=FILE`, followed transitively. OWL 2 defines an ontology's\nimports closure to BE the ontology, so consistency is decided for the ontology\nmerged with every imported document, and the certificate names\n`ontology-import-resolved`. PurRDF fetches nothing: an `owl:imports` no pair\nresolves, that does not name the input document itself (its `file://` retrieval\nIRI or `--base`), and whose ontology the input does not already hold, is refused\nby name (exit 1) rather than decided over a smaller ontology, and a pair the\nclosure never reaches is refused as unused (exit 2). The input's imports are the\n`owl:imports` on its own IRI, on an `owl:Ontology` header, on a\n`sh:ShapesGraph`, or on a node naming one of those as its `owl:versionIRI`; any\nother is an ontology triple. The IRI half must be ABSOLUTE. `--proof` records,\nand `--check-proof` checks, a proof over that merged ontology.")
                .long("import"),
Arg::new("from", Kind::Value, "FROM", "Input format override (the input and every `--import` document); inferred from\neach path's extension when omitted.")
                .long("from")
                .choice::<CliRdfFormat>(),
Arg::new("base", Kind::Value, "IRI", "Base IRI for resolving relative IRIs while parsing the input. A PARSE\nbase only: this command answers with a verdict and a certificate rather\nthan a document, so there is no serializer for one to reach.")
                .long("base")
                .checked(|raw| parse_base_iri(raw).map(drop)),
Arg::new("input", Kind::Positional, "IN", "Input path `IN`, or `-` for stdin (which requires `--from`).")
                .default_value("-"),
        ]
    }

    fn build(p: &Parsed) -> Result<Self, ArgError> {
        let m = &p.matches;
        Ok(Self {
            import_yamlld_input_options: m.strings("import_yamlld_input_options")?,
            yamlld_input_options: m.opt_path("yamlld_input_options"),
            proof: m.flag("proof"),
            check_proof: m.opt_path("check_proof"),
            step_cap: m.parsed_req("step_cap", parse_number::<u32>)?,
            work_cap: m.parsed_req("work_cap", parse_number::<u32>)?,
            imports: m.strings("imports")?,
            from: m.choice::<CliRdfFormat>("from")?,
            base: m.parsed("base", parse_base_iri)?,
            input: m.string("input")?,
        })
    }
}

// The arguments of the `Project` subcommand, kept out of the enum so the
// derive-generated builder functions stay small in an unoptimized build.
#[derive(Debug)]
pub(crate) struct ProjectArgs {
    pub yamlld_input_options: Option<PathBuf>,
    pub profile: CliProjectionProfile,
    pub config: String,
    pub assets: Option<String>,
    pub from: Option<CliRdfFormat>,
    pub base: Option<String>,
    pub input: String,
    pub output: String,
}

impl Node for ProjectArgs {
    fn args() -> Vec<Arg> {
        vec![
Arg::new("yamlld_input_options", Kind::Value, "PATH", "Closed version-one YAML-LD Basic input-options JSON file, for primary IN only.\nProjection configuration and assets keep their existing input policy.")
                .long("yamlld-input-options")
                .binary(),
Arg::new("profile", Kind::Value, "PROFILE", "Closed projection carrier profile.")
                .long("profile")
                .required()
                .choice::<CliProjectionProfile>(),
Arg::new("config", Kind::Value, "PATH", "Profile-tagged mandatory JSON configuration path, or `-` for stdin.")
                .long("config")
                .required(),
Arg::new("assets", Kind::Value, "PATH", "Canonical payload-only USTAR path for attached RO-Crate output.")
                .long("assets"),
Arg::new("from", Kind::Value, "FROM", "Input RDF/pack format override; inferred from the input extension when omitted.")
                .long("from")
                .choice::<CliRdfFormat>(),
Arg::new("base", Kind::Value, "IRI", "Base IRI for resolving relative IRIs while parsing input RDF. A PARSE\nbase only: the output is a carrier archive rather than an RDF document,\nso no serializer leg reads it.")
                .long("base")
                .checked(|raw| parse_base_iri(raw).map(drop)),
Arg::new("input", Kind::Positional, "IN", "Input path `IN`, or `-` for stdin (which requires `--from`).")
                .default_value("-"),
Arg::new("output", Kind::Positional, "OUT", "Canonical USTAR output path `OUT`, or `-` for stdout.")
                .default_value("-"),
        ]
    }

    fn build(p: &Parsed) -> Result<Self, ArgError> {
        let m = &p.matches;
        Ok(Self {
            yamlld_input_options: m.opt_path("yamlld_input_options"),
            profile: m.choice_req::<CliProjectionProfile>("profile")?,
            config: m.string("config")?,
            assets: m.opt_string("assets")?,
            from: m.choice::<CliRdfFormat>("from")?,
            base: m.parsed("base", parse_base_iri)?,
            input: m.string("input")?,
            output: m.string("output")?,
        })
    }
}

// The arguments of the `Lift` subcommand, kept out of the enum so the
// derive-generated builder functions stay small in an unoptimized build.
#[derive(Debug)]
pub(crate) struct LiftArgs {
    pub profile: CliLiftProfile,
    pub config: String,
    pub to: CliNativeRdfFormat,
    pub base: Option<String>,
    pub input: String,
    pub output: String,
}

impl Node for LiftArgs {
    fn args() -> Vec<Arg> {
        vec![
Arg::new("profile", Kind::Value, "PROFILE", "Bidirectional carrier profile; OBO Graphs and SKOS are intentionally absent.")
                .long("profile")
                .required()
                .choice::<CliLiftProfile>(),
Arg::new("config", Kind::Value, "PATH", "Profile-tagged mandatory JSON configuration path, or `-` for stdin.")
                .long("config")
                .required(),
Arg::new("to", Kind::Value, "TO", "Native RDF output syntax.")
                .long("to")
                .required()
                .choice::<CliNativeRdfFormat>(),
Arg::new("base", Kind::Value, "IRI", "Base IRI the RDF SERIALIZER writes as the output document's base and\nrelativizes against, on a `--to` syntax that can express one (turtle,\ntrig, rdfxml, jsonld, yamlld). `lift` reads a USTAR carrier archive\nrather than an RDF document, so there is no parse leg for a base to feed\nand no `file://` retrieval IRI is derived for the input.")
                .long("base")
                .checked(|raw| parse_base_iri(raw).map(drop)),
Arg::new("input", Kind::Positional, "IN", "Canonical USTAR input path `IN`, or `-` for stdin.")
                .default_value("-"),
Arg::new("output", Kind::Positional, "OUT", "RDF output path `OUT`, or `-` for stdout.")
                .default_value("-"),
        ]
    }

    fn build(p: &Parsed) -> Result<Self, ArgError> {
        let m = &p.matches;
        Ok(Self {
            profile: m.choice_req::<CliLiftProfile>("profile")?,
            config: m.string("config")?,
            to: m.choice_req::<CliNativeRdfFormat>("to")?,
            base: m.parsed("base", parse_base_iri)?,
            input: m.string("input")?,
            output: m.string("output")?,
        })
    }
}

// The arguments of the `Validate` subcommand, kept out of the enum so the
// derive-generated builder functions stay small in an unoptimized build.
// Each bool is an independent command-line switch, not a state machine; the fields
// were already these switches when they sat inline in the enum variant.
#[allow(clippy::struct_excessive_bools)]
#[derive(Debug)]
pub(crate) struct ValidateArgs {
    pub import_yamlld_input_options: Vec<String>,
    pub yamlld_input_options: Option<PathBuf>,
    pub shapes_yamlld_input_options: Option<PathBuf>,
    pub shapes: Option<String>,
    pub shapes_product: Option<String>,
    pub expect_identity: Option<String>,
    pub rebuild: bool,
    pub shapes_from: Option<CliRdfFormat>,
    pub shapes_graph: Option<String>,
    pub shapes_base: Option<String>,
    pub import: Vec<String>,
    pub box_role_vocab: Option<String>,
    pub conformance_disallows: Vec<String>,
    pub subclass_of_in_shapes_graph: bool,
    pub from: Option<CliRdfFormat>,
    pub base: Option<String>,
    pub changes: Option<String>,
    pub changes_yamlld_input_options: Option<PathBuf>,
    pub changes_removed: Option<String>,
    pub changes_removed_yamlld_input_options: Option<PathBuf>,
    pub changes_from: Option<CliRdfFormat>,
    pub format: ValidateFormat,
    pub fuel: Option<u64>,
    pub deadline: Option<std::time::Duration>,
    pub max_intermediate_cells: Option<u64>,
    pub max_scratch_bytes: Option<u64>,
    pub max_remote_requests: Option<u64>,
    pub max_udf_depth: Option<u64>,
    pub unlimited_udf_depth: bool,
    pub no_ceiling: bool,
    pub xpath_regex: Option<Profile>,
    pub shacl_profile: Option<String>,
    pub recursion: Option<String>,
    pub recursion_max_pairs: Option<u64>,
    pub recursion_max_iterations: Option<u64>,
    pub input: String,
    pub output: String,
}

impl Node for ValidateArgs {
    fn args() -> Vec<Arg> {
        vec![
Arg::new("import_yamlld_input_options", Kind::Multiple, "IRI=PATH", "Independent YAML-LD Basic options for one declared RDF import; repeatable.")
                .long("import-yamlld-input-options")
                .requires(&["import", "shapes"])
                .conflicts(&["shapes_product"]),
Arg::new("yamlld_input_options", Kind::Value, "PATH", "Closed version-one YAML-LD Basic input-options JSON file, for primary IN only.\nShapes, products, imports and change documents keep their existing policy.")
                .long("yamlld-input-options")
                .binary(),
Arg::new("shapes_yamlld_input_options", Kind::Value, "PATH", "Independent YAML-LD Basic input options for the root shapes document only.")
                .long("shapes-yamlld-input-options")
                .requires(&["shapes"])
                .conflicts(&["shapes_product"])
                .binary(),
Arg::new("shapes", Kind::Value, "FILE", "The SHACL shapes graph `FILE`, or `-` for stdin (which requires `--shapes-from`).\nExactly one of this and `--shapes-product` is required: they are two spellings of\nthe same input, a document to parse or a preparation to restore.")
                .long("shapes")
                .required_unless("shapes_product")
                .conflicts(&["shapes_product"]),
Arg::new("shapes_product", Kind::Value, "FILE", "A PREPARED SHACL product `FILE` written by `purrdf shacl pack`, restored instead of\nparsing a shapes document. The product carries its own shapes graph, the base it was\nparsed under, its prefix map, its `sh:shapesGraph` IRI and its box-role vocabulary, so\n`--shapes-from`, `--shapes-graph`, `--shapes-base`, `--import` and\n`--box-role-vocab` name a parse that does not happen here and are refused by name\nrather than accepted and ignored.\n\nThe bytes are UNTRUSTED: the product's stage id, profile and full input binding are\nchecked before any of it reaches the validator, and a mismatch is refused on a named\ndimension (written to stderr as `shacl dimension <label>`) rather than validated\nunder the wrong configuration. `purrdf shacl explain` reads that binding back\nwithout admitting it.")
                .long("shapes-product"),
Arg::new("expect_identity", Kind::Value, "HEX", "Require `--shapes-product` to be the product whose INPUT BINDING is `HEX` — the\n64 hexadecimal digits `purrdf shacl explain` prints on its `identity-digest`\nline, passed back unchanged. The restore is refused before anything is decoded\nwhen the product carries a different binding, so a consumer that names the\nwrong file learns it here instead of receiving a well-formed report about a\nshapes graph nobody asked about.\n\nEverything else `--shapes-product` checks is a question about THIS PROCESS —\nits build, its registries, its class analysis. This is the one question about\nthe artifact, and only the caller can ask it: the product cannot know which\nproduct was wanted. Without it the wrong product validates silently.\n\nRefused against `--shapes`: a shapes DOCUMENT has no prepared binding to\nrequire, and a flag whose whole job is to fail closed must never be the flag\nthat silently did nothing.")
                .long("expect-identity"),
Arg::new("rebuild", Kind::Switch, "REBUILD", "Restore `--shapes-product` from its carried shapes DATASET, re-deriving the\npreparation rather than admitting its memo — the forward-compatibility path\nfor a stage id this build does not recognize.\n\nWithout this flag, `--shapes-product` refuses such a product on `shacl\ndimension stage-id` and names this flag as the remedy on stderr. With it, no\nRDF text is parsed and no file other than the product itself is read: the\nshapes dataset travels inside the product under its own digests, and this\nre-derives the shapes graph from it.\n\nAlso accepted, and does the identical work, when the product's stage id IS\none this build knows — rebuilding a CURRENT product re-derives from the same\ncarried dataset admission would restore a memo of, so the two routes reach\nthe byte-identical report. This flag is a second DOOR onto one product, never\na second, divergent answer.\n\nComposes with `--expect-identity`: the two ask different questions — which\nrestore strategy to use, and which artifact was meant — and both are\nanswered in full. The expectation is still checked FIRST, exactly as it is\nwithout this flag, so a product that is not the one required is refused on\n`shapes-graph` before anything is re-derived; `--rebuild` bypasses the memo,\nnever the binding a caller required.\n\nRefused against `--shapes`: a shapes DOCUMENT has no memo to skip and no\ncarried dataset to re-derive from — it is parsed on this run either way.")
                .long("rebuild"),
Arg::new("shapes_from", Kind::Value, "SHAPES_FROM", "Shapes-graph format override; inferred from the shapes path's extension when\nomitted. Whatever the syntax, the shapes DOCUMENT's own declarations travel with\nits graph: the prefix map its codec recorded — Turtle's and TriG's\n`@prefix`/`PREFIX`, RDF/XML's `xmlns` — is the fallback prefix environment for\nSHACL-SPARQL and SHACL-AF queries, and the base it declares (`@base`, a root\n`xml:base`, a JSON-LD `@base`) is its own IRI for `owl:imports`. So the same\nshapes graph written in Turtle, TriG or RDF/XML validates identically. A syntax\nthat declares no prefixes (N-Triples, N-Quads, TriX, HexTuples, JSON-LD, YAML-LD,\na pack, GTS) has no fallback, and its queries declare their own `sh:prefixes`.")
                .long("shapes-from")
                .choice::<CliRdfFormat>(),
Arg::new("shapes_graph", Kind::Value, "IRI", "Expose the shapes graph to SHACL-SPARQL paths as a named graph under this IRI,\noverriding a `sh:shapesGraph` the shapes document declares. PurRDF mints no\nvocabulary IRIs, so there is no default: without this flag and without a\n`sh:shapesGraph` declaration the shapes graph is simply not exposed. A relative\nvalue resolves against the shapes document's own base — the same base the\n`sh:shapesGraph` it overrides would resolve against — and is refused when the\nshapes graph has none (stdin, or a container).")
                .long("shapes-graph"),
Arg::new("shapes_base", Kind::Value, "IRI", "Base IRI the SHAPES document's relative IRI references resolve against, in place\nof its `file://` retrieval IRI — the same flag `shacl pack --base` is, for the\nshapes document `validate --shapes` parses. It is also the shapes document's own\nIRI for `owl:imports`: an import of it names the document being read, so it needs\nno `--import`. An `@base` inside the document still wins over it there, as Turtle\nspecifies. `--shapes-graph` resolves against it too. Stdin has no retrieval IRI,\nso this is the only base a `--shapes -` document can have.\n\nRefused against `--shapes-product`, which recorded the base it was packed under,\nand against a pack or GTS shapes container, which stores resolved IRIs and has no\nbase to set.")
                .long("shapes-base")
                .checked(|raw| parse_base_iri(raw).map(drop)),
Arg::new("import", Kind::Multiple, "IRI=FILE", "Resolve an `owl:imports` in the shapes graph to a LOCAL document: the ontology\nIRI the shapes document imports, then the file that is it. Repeatable, and\nfollowed transitively — an imported document's own `owl:imports` are resolved\nfrom the same table. PurRDF ships no HTTP client and fetches nothing, so an\nimport is only ever the document the operator named. An import of the shapes\ndocument's own IRI (`--shapes-base`, its `file://` retrieval IRI, or `@base`), of a\ngraph already IN the shapes graph (`<X> a owl:Ontology`, `<X> a sh:ShapesGraph`,\nor an ontology whose `owl:versionIRI` is `<X>`) needs no pair. Only an\n`owl:imports` on the shapes document's own IRI, on an `owl:Ontology` header, on a\n`sh:ShapesGraph` (`sh:RulesGraph` and subclasses included), or on a node naming\none of those as its `owl:versionIRI` is an import; on any other node it is data (a\nnode that is only a `sh:DataGraph`, and SHACL's\n`sh:prefixes/owl:imports*/sh:declare` prefix edges, among them). The data\ngraph's own `owl:imports` are never enacted. Any import no pair resolves\nis refused by name (exit 1) rather than validated as if the shapes graph were\ncomplete, and a pair the closure never reaches is refused as unused (exit 2).\n\nThe same pairs resolve the DATA graph's `sh:shapesGraph` links (SHACL 1.2 Core\nsection 6.4): a `sh:shapesGraph` on the data document's own IRI (`--base` or its\n`file://` retrieval IRI) or on a `sh:DataGraph` node names a graph that is folded\ninto the shapes graph exactly as an import is — version IRI, own `owl:imports`\nand all — or refused by name (exit 1). On any other node it is data. A\n`--shapes-product` cannot take a graph in, so a link it does not hold is refused.")
                .long("import"),
Arg::new("box_role_vocab", Kind::Value, "NS", "The caller-supplied graph-box role vocabulary NAMESPACE — the SAME namespace\n`purrdf shacl pack --box-role-vocab` records, deriving the six term IRIs\n`purrdf_shapes::model::BoxRoleVocab::for_namespace` mints by concatenation\n(`graphBoxRole`, `boxABox`, `boxTBox`, `boxRBox`, `boxCBox`, `boxConfigBox`).\nPurRDF mints no vocabulary IRIs, so there is no default: without this flag\nthe box-role annotation feature is simply INACTIVE — shapes parse fine, and\nno role annotation is collected or stamped on a validation result.\n\nRefused against `--shapes-product`: a product already recorded the\nvocabulary (or its deliberate absence) it was packed under, which its\nidentity binds, so it cannot be changed without re-preparing. Pass\n`--box-role-vocab` to `purrdf shacl pack` instead, and re-pack.")
                .long("box-role-vocab"),
Arg::new("conformance_disallows", Kind::Multiple, "IRI", "A severity IRI in the conformance-disallow set: a result whose severity is in\nthe set makes the data non-conforming — the report's `sh:conforms` and every\nnested `sh:node` / `sh:not` / `sh:and` / `sh:or` / `sh:xone` /\n`sh:qualifiedValueShape` check alike — and a result whose severity is not in it\nis reported without blocking. Repeatable; the set is exactly the IRIs named.\nOmitted, the set is SHACL's default, `sh:Violation`, `sh:Warning` and\n`sh:Info` (`sh:Debug` and `sh:Trace` are \"not a constraint violation\"). A\nnon-default set is echoed in the report as `sh:conformanceDisallows`. Each\nvalue must be an absolute IRI, for example\n`http://www.w3.org/ns/shacl#Violation`; any IRI is a severity, so a custom\none blocks exactly when it is named here.")
                .long("conformance-disallows"),
Arg::new("subclass_of_in_shapes_graph", Kind::Switch, "SUBCLASS_OF_IN_SHAPES_GRAPH", "SHACL 1.2 Core §6.3's `subClassOfInShapesGraph`: read the shapes graph's\n`rdfs:subClassOf` triples, in addition to the data graph's, wherever SHACL\ntype decides class membership — `sh:targetClass`, implicit class targets,\n`sh:class`, `sh:rootClass` and `shnex:instancesOf`. Off by default, as the\nspecification's default is the data graph alone. Only class membership\nchanges: the shapes graph's triples do not become data-graph triples, and\n`rdf:type` triples are still read from the data graph only.")
                .long("subclass-of-in-shapes-graph"),
Arg::new("from", Kind::Value, "FROM", "Data-graph format override; inferred from the input extension when omitted.")
                .long("from")
                .choice::<CliRdfFormat>(),
Arg::new("base", Kind::Value, "IRI", "Base IRI for resolving relative IRIs while parsing the DATA graph. The shapes\ngraph is a separate document and resolves against its OWN `file://` retrieval\nIRI, `--shapes-base`, or its own `@base`, so this flag never silently retargets\nit. A PARSE\nbase only: the validation report is a graph the engine mints with absolute\nterms, and it is serialized with no base rather than under this one.")
                .long("base")
                .checked(|raw| parse_base_iri(raw).map(drop)),
Arg::new("changes", Kind::Value, "FILE", "The rows ADDED to `IN`: the insert half of a change set, as a document in any\ninput syntax. Naming either half takes this run down the INCREMENTAL lane —\nthe engine expands the change into the focus nodes whose verdict it can move\nand re-validates only those, instead of validating the merged graph whole.\n\n**The report then describes the AFFECTED focus nodes, not the whole graph.**\n`shacl conforms true` on this lane means the change introduced no violation,\nnot that `IN` plus the change conforms — a pre-existing violation at a node\nthe change cannot reach is not re-reported, which is the entire saving. For\nthose affected nodes the results are identical, and in the identical order, to\nwhat a full validation of the merged graph reports about them.\n\nA shapes graph that reads through SPARQL query text has no bounded change\nfootprint, and such a run validates the merged graph in FULL rather than\nunder-reporting. Which of the two happened is always written to stderr as a\n`shacl change-expansion bounded N` or `shacl change-expansion everything\n<reason>` line, so the scope of a verdict is never guessed at.\n\nWith neither half named, this command behaves exactly as it did before the\nflag existed.")
                .long("changes"),
Arg::new("changes_yamlld_input_options", Kind::Value, "PATH", "Independent YAML-LD Basic input options for this change document only.")
                .long("changes-yamlld-input-options")
                .requires(&["changes"])
                .binary(),
Arg::new("changes_removed", Kind::Value, "FILE", "The rows REMOVED from `IN`: the retract half of a change set, and the reason\n`--changes` alone would be half of one — a SHACL verdict moves when a row\nleaves the graph just as readily as when one joins it.\n\nComposes with `--changes`: a change set may add rows, remove rows, or both,\nand the expansion covers every focus node either direction can move. A row\nnamed here that `IN` does not carry retracts nothing, which is a no-op rather\nthan an error — the same contract `remove` carries everywhere else in PurRDF.\n\nTakes the identical incremental lane `--changes` does; see it for what the\nresulting report does and does not describe.")
                .long("changes-removed"),
Arg::new("changes_removed_yamlld_input_options", Kind::Value, "PATH", "Independent YAML-LD Basic input options for this change document only.")
                .long("changes-removed-yamlld-input-options")
                .requires(&["changes_removed"])
                .binary(),
Arg::new("changes_from", Kind::Value, "CHANGES_FROM", "Change-document format override for `--changes` and `--changes-removed`;\ninferred from each path's extension when omitted. Both halves are read as the\nsame syntax, because they are two halves of one change set.\n\nRefused when neither half is named: there would be no document for it to\nlabel, and a format flag that silently named nothing is the no-op this\npipeline refuses everywhere else.")
                .long("changes-from")
                .choice::<CliRdfFormat>(),
Arg::new("format", Kind::Value, "FORMAT", "How to serialize the validation report: an RDF syntax for the SHACL results\ngraph (the default, `ntriples`), or `sarif` for SARIF 2.1.0 JSON.")
                .long("format")
                .default_value("ntriples")
                .choice::<ValidateFormat>(),
Arg::new("fuel", Kind::Value, "UNITS", "Bound the abstract execution steps every SHACL-SPARQL and SHACL-AF path in the\nvalidation charges, against ONE budget for the whole run. Inclusive; `0` trips at\nthe first charge. Core constraint evaluation reads the IR directly and charges\nnothing, so a shapes graph with no SPARQL in it validates under any budget.")
                .long("fuel")
                .checked(|raw| parse_number::<u64>(raw).map(drop)),
Arg::new("deadline", Kind::Value, "DURATION", "Wall-clock VALIDATION budget (`750ms`, `30s`, `1m30s`, `2h`). A trip writes no\nreport, prints the governor receipt to stderr, and exits 3.")
                .long("deadline")
                .checked(|raw| crate::governors::parse_deadline(raw).map(drop)),
Arg::new("max_intermediate_cells", Kind::Value, "CELLS", "Bound the largest intermediate solution bag, in cells (rows × columns), across\nevery SPARQL path the validation runs.")
                .long("max-intermediate-cells")
                .checked(|raw| parse_number::<u64>(raw).map(drop)),
Arg::new("max_scratch_bytes", Kind::Value, "BYTES", "Bound the bytes minted into the per-validation scratch arena.")
                .long("max-scratch-bytes")
                .checked(|raw| parse_number::<u64>(raw).map(drop)),
Arg::new("max_remote_requests", Kind::Value, "REQUESTS", "Bound the requests a `SERVICE` clause in a SHACL-SPARQL constraint issues.")
                .long("max-remote-requests")
                .checked(|raw| parse_number::<u64>(raw).map(drop)),
Arg::new("max_udf_depth", Kind::Value, "DEPTH", "Bound logical user-function depth. The default is thirty-two.")
                .long("max-udf-depth")
                .conflicts(&["unlimited_udf_depth"])
                .checked(|raw| parse_number::<u64>(raw).map(drop)),
Arg::new("unlimited_udf_depth", Kind::Switch, "UNLIMITED_UDF_DEPTH", "Remove the logical user-function depth ceiling.")
                .long("unlimited-udf-depth")
                .conflicts(&["max_udf_depth"]),
Arg::new("no_ceiling", Kind::Switch, "NO_CEILING", "Decline every ceiling AND all accounting, rather than metering the validation\nagainst ceilings nothing can reach. Combines with `--deadline`; refused beside\nany numeric ceiling.")
                .long("no-ceiling"),
Arg::new("xpath_regex", Kind::Value, "PROFILE", "Evaluate every pattern the validation decides — `sh:pattern` (with its\n`sh:flags`), and `REGEX`/`REPLACE` in SHACL-SPARQL targets, constraints and\nfunctions — under a dated native XPath pattern law: `xpath-2.0-2010-12-14` or\n`xpath-3.1-2017-03-21`, named exactly. Both admit backreferences; only 3.1 admits\nnon-capturing groups and the `q` flag. A pattern the selected law does not\ndefine is reported as it always is, as a finding of the shape that declares it.\nA pattern or match that exceeds the native law's production resource limits\nfails the run (exit 1) with no report. Applies to `--shapes` and\n`--shapes-product` alike, and to the `--changes` lane. Omitted, the\ncompatibility pattern engine runs, exactly as before this flag existed.")
                .long("xpath-regex")
                .checked(|raw| parse_xpath_regex(raw).map(drop))
                .possible(xpath_regex_names),
Arg::new("shacl_profile", Kind::Value, "ID", "Validate under one exact, dated SHACL law, named by its stable id:\n`shacl-rec-2017-07-20` (the 2017 Recommendation), `shacl-wd-2026-09-18` (the\nSHACL 1.2 working draft) or `shacl-ed-2026-10-16` (the data-shapes editor's draft\nthe W3C SHACL 1.2 test suite is graded under). The id is decoded once, exactly,\nby `purrdf_validate::complete_profile`; an id it does not know is refused with\nits `unsupported-profile` status (exit 2), never mapped to a nearby edition.\nA dated law carries its own XPath pattern law, so `--xpath-regex` may only name\nthat same law: `--shacl-profile shacl-ed-2026-10-16 --xpath-regex xpath-2.0-2010-12-14`\nis a usage error (exit 2). Applies to `--shapes` and `--shapes-product` alike\n(a product stores no SHACL law; the restore takes it from this request) and to\nthe `--changes` lane. Omitted, the compatibility law runs, exactly as before this\nflag existed.")
                .long("shacl-profile"),
Arg::new("recursion", Kind::Value, "MODE", "Select least (`lfp`) or greatest (`gfp`) fixed-point SHACL recursion.\nRequires both recursion limits. With all three flags omitted, recursive\nshapes are refused. Applies to shapes documents, products and changes.")
                .long("recursion"),
Arg::new("recursion_max_pairs", Kind::Value, "COUNT", "Maximum number of shape and focus-node pairs in recursive validation.")
                .long("recursion-max-pairs")
                .checked(|raw| parse_number::<u64>(raw).map(drop)),
Arg::new("recursion_max_iterations", Kind::Value, "COUNT", "Maximum number of fixed-point iterations in recursive validation.")
                .long("recursion-max-iterations")
                .checked(|raw| parse_number::<u64>(raw).map(drop)),
Arg::new("input", Kind::Positional, "IN", "Data-graph path `IN`, or `-` for stdin (which requires `--from`).")
                .default_value("-"),
Arg::new("output", Kind::Positional, "OUT", "Report path `OUT`, or `-` for stdout (the default).")
                .default_value("-"),
        ]
    }

    fn build(p: &Parsed) -> Result<Self, ArgError> {
        let m = &p.matches;
        Ok(Self {
            import_yamlld_input_options: m.strings("import_yamlld_input_options")?,
            yamlld_input_options: m.opt_path("yamlld_input_options"),
            shapes_yamlld_input_options: m.opt_path("shapes_yamlld_input_options"),
            shapes: m.opt_string("shapes")?,
            shapes_product: m.opt_string("shapes_product")?,
            expect_identity: m.opt_string("expect_identity")?,
            rebuild: m.flag("rebuild"),
            shapes_from: m.choice::<CliRdfFormat>("shapes_from")?,
            shapes_graph: m.opt_string("shapes_graph")?,
            shapes_base: m.parsed("shapes_base", parse_base_iri)?,
            import: m.strings("import")?,
            box_role_vocab: m.opt_string("box_role_vocab")?,
            conformance_disallows: m.strings("conformance_disallows")?,
            subclass_of_in_shapes_graph: m.flag("subclass_of_in_shapes_graph"),
            from: m.choice::<CliRdfFormat>("from")?,
            base: m.parsed("base", parse_base_iri)?,
            changes: m.opt_string("changes")?,
            changes_yamlld_input_options: m.opt_path("changes_yamlld_input_options"),
            changes_removed: m.opt_string("changes_removed")?,
            changes_removed_yamlld_input_options: m
                .opt_path("changes_removed_yamlld_input_options"),
            changes_from: m.choice::<CliRdfFormat>("changes_from")?,
            format: m.choice_req::<ValidateFormat>("format")?,
            fuel: m.parsed("fuel", parse_number::<u64>)?,
            deadline: m.parsed("deadline", crate::governors::parse_deadline)?,
            max_intermediate_cells: m.parsed("max_intermediate_cells", parse_number::<u64>)?,
            max_scratch_bytes: m.parsed("max_scratch_bytes", parse_number::<u64>)?,
            max_remote_requests: m.parsed("max_remote_requests", parse_number::<u64>)?,
            max_udf_depth: m.parsed("max_udf_depth", parse_number::<u64>)?,
            unlimited_udf_depth: m.flag("unlimited_udf_depth"),
            no_ceiling: m.flag("no_ceiling"),
            xpath_regex: m.parsed("xpath_regex", parse_xpath_regex)?,
            shacl_profile: m.opt_string("shacl_profile")?,
            recursion: m.opt_string("recursion")?,
            recursion_max_pairs: m.parsed("recursion_max_pairs", parse_number::<u64>)?,
            recursion_max_iterations: m.parsed("recursion_max_iterations", parse_number::<u64>)?,
            input: m.string("input")?,
            output: m.string("output")?,
        })
    }
}

// The arguments of the `Shex` subcommand, kept out of the enum so the
// derive-generated builder functions stay small in an unoptimized build.
#[derive(Debug)]
pub(crate) struct ShexArgs {
    pub schema: String,
    pub schema_from: Option<CliShexFormat>,
    pub imports: Vec<String>,
    pub data: String,
    pub yamlld_input_options: Option<PathBuf>,
    pub from: Option<CliRdfFormat>,
    pub base: Option<String>,
    pub xpath_regex: Option<Profile>,
    pub matcher_maximum_states: u64,
    pub map: String,
    pub output: String,
}

impl Node for ShexArgs {
    fn args() -> Vec<Arg> {
        vec![
Arg::new("schema", Kind::Value, "FILE", "The ShEx schema `FILE`, or `-` for stdin (which requires `--schema-from`).")
                .long("schema")
                .required(),
Arg::new("schema_from", Kind::Value, "SCHEMA_FROM", "Schema syntax override; inferred from the schema path's extension when omitted\n(`.shex`/`.shexc` → `shexc`, `.json`/`.shexj` → `shexj`).")
                .long("schema-from")
                .choice::<CliShexFormat>(),
Arg::new("imports", Kind::Multiple, "IRI=FILE", "An `IMPORT` the schema declares, resolved to a local document: repeatable,\n`IRI=FILE`. PurRDF fetches nothing, so an import no pair resolves is refused by\nname rather than treated as an empty schema — and a pair the schema's import\nclosure never reaches is refused too, rather than silently unused. Each imported\ndocument's syntax is inferred from its own extension. The IRI half must be\nABSOLUTE — it is matched against the schema's `IMPORT` IRIs, which are, and it is\nthe base its document parses under — and a relative or malformed one is refused\nagainst the argument before any document is opened.")
                .long("import"),
Arg::new("data", Kind::Value, "DATA", "Data-graph path, or `-` for stdin (which requires `--from`).")
                .long("data")
                .required(),
Arg::new("yamlld_input_options", Kind::Value, "PATH", "Bounded YAML-LD Basic input options for the data graph only.")
                .long("yamlld-input-options")
                .binary(),
Arg::new("from", Kind::Value, "FROM", "Data-graph format override; inferred from `--data`'s extension when omitted.")
                .long("from")
                .choice::<CliRdfFormat>(),
Arg::new("base", Kind::Value, "IRI", "Base IRI for the relative IRIs of the DATA graph and the MAP. It OVERRIDES the\ndata graph's own `file://` retrieval IRI, and it is the only base the MAP can\never have (a shape map is command-line text, so it has no retrieval IRI) — which\nis why this flag is never inert here and never refused, even against a pack or\nGTS data source that cannot spend it. NOT the schema's: `--schema` is an independent\ndocument and resolves its relative IRIs — in BOTH syntaxes, since ShExJ is a\nJSON-LD dialect whose IRI-valued members are document-relative exactly as ShExC's\nIRIREFs are — against its own `file://` retrieval IRI, or its `BASE` directive.\nEach `--import`ed document likewise resolves against the import IRI.")
                .long("base")
                .checked(|raw| parse_base_iri(raw).map(drop)),
Arg::new("xpath_regex", Kind::Value, "PROFILE", "Evaluate every ShEx string-facet `PATTERN` (`/…/flags` in ShExC, `pattern` and\n`flags` in ShExJ) under a dated native XPath pattern law: `xpath-2.0-2010-12-14`\nor `xpath-3.1-2017-03-21`, named exactly. Both admit backreferences; only 3.1\nadmits non-capturing groups and the `q` flag. A pattern the selected law does not\ndefine fails its facet, as it always does. A pattern or match that exceeds the\nnative law's production resource limits fails the whole shape map (exit 1), with\nno result shape map written. Omitted, the compatibility pattern engine runs,\nexactly as before this flag existed.")
                .long("xpath-regex")
                .checked(|raw| parse_xpath_regex(raw).map(drop))
                .possible(xpath_regex_names),
Arg::new("matcher_maximum_states", Kind::Value, "COUNT", "Maximum assignment-prefix states per ambiguous neighbourhood, including\nterminal cardinality checks. Exhaustion fails the whole shape map.")
                .long("matcher-maximum-states")
                .default_value("200000")
                .checked(|raw| parse_number::<u64>(raw).map(drop)),
Arg::new("map", Kind::Positional, "MAP", "The query shape map: `<node>@<shape>` associations separated by commas, where a\nnode is `<iri>` / `_:label` / a Turtle literal / a triple-pattern selector\n(`{FOCUS <p> _}`, `{FOCUS a <C>}`, `{_ <p> FOCUS}`), and a shape is `START` or\n`<label>`. Its grammar admits no prefixed name, and a relative IRI in it resolves\nagainst `--base` alone; both are decided against the argument before any document\nis opened. A label the schema does not declare is a separate failure, and cannot\nbe decided until the schema has been read.")
                .required(),
Arg::new("output", Kind::Positional, "OUT", "Result-shape-map path `OUT`, or `-` for stdout (the default).")
                .default_value("-"),
        ]
    }

    fn build(p: &Parsed) -> Result<Self, ArgError> {
        let m = &p.matches;
        Ok(Self {
            schema: m.string("schema")?,
            schema_from: m.choice::<CliShexFormat>("schema_from")?,
            imports: m.strings("imports")?,
            data: m.string("data")?,
            yamlld_input_options: m.opt_path("yamlld_input_options"),
            from: m.choice::<CliRdfFormat>("from")?,
            base: m.parsed("base", parse_base_iri)?,
            xpath_regex: m.parsed("xpath_regex", parse_xpath_regex)?,
            matcher_maximum_states: m.parsed_req("matcher_maximum_states", parse_number::<u64>)?,
            map: m.string("map")?,
            output: m.string("output")?,
        })
    }
}

// The arguments of the `Describe` subcommand, kept out of the enum so the
// derive-generated builder functions stay small in an unoptimized build.
#[derive(Debug)]
pub(crate) struct DescribeArgs {
    pub yamlld_input_options: Option<PathBuf>,
    pub iris: Vec<String>,
    pub from: Option<CliRdfFormat>,
    pub to: Option<CliRdfFormat>,
    pub base: Option<String>,
    pub input: String,
    pub output: String,
}

impl Node for DescribeArgs {
    fn args() -> Vec<Arg> {
        vec![
Arg::new("yamlld_input_options", Kind::Value, "PATH", "Closed version-one YAML-LD Basic input-options JSON file, for primary IN only.")
                .long("yamlld-input-options")
                .binary(),
Arg::new("iris", Kind::Multiple, "IRI", "A resource to describe: repeatable, and at least one is required. Several are\ndescribed as ONE union subgraph (the same union `DESCRIBE <a> <b>` returns), not\nas several documents. A RELATIVE reference resolves against the base in force —\nthe same base the data graph parses under, so `--iri alice` denotes what\n`<alice>` written inside the document denotes — and one with no base in scope is\nrefused rather than silently matching nothing. An IRI the graph does not mention\nis a legitimate EMPTY description, not an error.")
                .long("iri")
                .required(),
Arg::new("from", Kind::Value, "FROM", "Input format override; inferred from the input extension when omitted.")
                .long("from")
                .choice::<CliRdfFormat>(),
Arg::new("to", Kind::Value, "TO", "Output format override; inferred from the output extension when omitted.")
                .long("to")
                .choice::<CliRdfFormat>(),
Arg::new("base", Kind::Value, "IRI", "Base IRI, on THREE legs: relative IRIs in the input resolve against it while\nparsing, every `--iri` selector resolves against it, and a `--to` syntax that can\nwrite a base directive (turtle, trig, rdfxml, jsonld, yamlld) emits it as the\ndescription's base and relativizes against it. When omitted, a filesystem input\nis still parsed — and its `--iri` selectors resolved — under its own `file://`\nretrieval IRI. Because `--iri` is required and always resolves against it, this\nflag is never inert here and is never refused, even against a pack or GTS source\nwhose own syntax could not spend it.")
                .long("base")
                .checked(|raw| parse_base_iri(raw).map(drop)),
Arg::new("input", Kind::Positional, "IN", "Input path `IN`, or `-` for stdin (which requires `--from`).")
                .default_value("-"),
Arg::new("output", Kind::Positional, "OUT", "Output path `OUT`, or `-` for stdout (which requires `--to`).")
                .default_value("-"),
        ]
    }

    fn build(p: &Parsed) -> Result<Self, ArgError> {
        let m = &p.matches;
        Ok(Self {
            yamlld_input_options: m.opt_path("yamlld_input_options"),
            iris: m.strings("iris")?,
            from: m.choice::<CliRdfFormat>("from")?,
            to: m.choice::<CliRdfFormat>("to")?,
            base: m.parsed("base", parse_base_iri)?,
            input: m.string("input")?,
            output: m.string("output")?,
        })
    }
}

// The arguments of the `Rules` subcommand, kept out of the enum so the
// derive-generated builder functions stay small in an unoptimized build.
#[derive(Debug)]
pub(crate) struct RulesArgs {
    pub import_yamlld_input_options: Vec<String>,
    pub now: Option<String>,
    pub entropy_seed: Option<String>,
    pub shapes: Option<String>,
    pub shapes_from: Option<CliRdfFormat>,
    pub shapes_base: Option<String>,
    pub shapes_graph: Option<String>,
    pub rule_dataset_law: Option<CliRuleDatasetLaw>,
    pub srl: Option<String>,
    pub srl_base: Option<String>,
    pub srl_draft: CliSrlDraft,
    pub import: Vec<String>,
    pub check: Option<CliSrlCheckLevel>,
    #[allow(clippy::option_option)]
    pub explain: Option<Option<PathBuf>>,
    pub max_term_generating_rounds: Option<u64>,
    pub max_generated_terms: Option<u64>,
    pub max_stored_facts: Option<u64>,
    pub max_join_steps: Option<u64>,
    pub xpath_regex: Option<Profile>,
    pub from: Option<CliRdfFormat>,
    pub yamlld_input_options: Option<PathBuf>,
    pub shapes_yamlld_input_options: Option<PathBuf>,
    pub to: Option<CliRdfFormat>,
    pub base: Option<String>,
    pub input: String,
    pub output: String,
}

impl Node for RulesArgs {
    fn args() -> Vec<Arg> {
        vec![
Arg::new("import_yamlld_input_options", Kind::Multiple, "IRI=PATH", "Independent YAML-LD Basic options for one declared RDF import; repeatable.")
                .long("import-yamlld-input-options")
                .requires(&["import", "shapes"])
                .conflicts(&["srl", "check"]),
Arg::new("now", Kind::Value, "XSD_DATE_TIME", "Exact caller-supplied `xsd:dateTime` for every rule query's `NOW()`.\nOmitted, the native host-clock behavior is unchanged.")
                .long("now")
                .conflicts(&["check"])
                .allow_hyphen(),
Arg::new("entropy_seed", Kind::Value, "U64", "Initial unsigned seed for the rule execution's query-seed sequence.\nZero is a supplied seed; omitted, native entropy behavior is unchanged.")
                .long("entropy-seed")
                .conflicts(&["check"])
                .allow_hyphen(),
Arg::new("shapes", Kind::Value, "FILE", "The SHACL shapes graph `FILE` whose rules run (its default rule set), or `-` for\nstdin (which requires `--shapes-from`). Exactly one of this and `--srl` is\nrequired: a shapes graph and a SPARQL 1.2 RL rule set are two rule sets, and\nneither specification defines running them as one.")
                .long("shapes")
                .required_unless("srl")
                .conflicts(&["srl"]),
Arg::new("shapes_from", Kind::Value, "SHAPES_FROM", "Shapes-graph format override; inferred from the shapes path's extension when\nomitted.")
                .long("shapes-from")
                .requires(&["shapes"])
                .choice::<CliRdfFormat>(),
Arg::new("shapes_base", Kind::Value, "IRI", "Base IRI the SHAPES document's relative IRI references resolve against, in place\nof its `file://` retrieval IRI; also its own IRI for `owl:imports`. The same flag\n`validate --shapes-base` is.")
                .long("shapes-base")
                .requires(&["shapes"])
                .checked(|raw| parse_base_iri(raw).map(drop)),
Arg::new("shapes_graph", Kind::Value, "IRI", "Expose the shapes graph to the SHACL-SPARQL rules as a named graph under this\nIRI, as `validate --shapes-graph` does: a `sh:SPARQLRule`'s `$shapesGraph` is\npre-bound to it and `GRAPH $shapesGraph { … }` reads the shapes graph. PurRDF\nmints no vocabulary IRIs, so there is no default: without this flag\n`$shapesGraph` is an ordinary variable. A relative value resolves against the\nshapes document's base and is refused when it has none. A SPARQL 1.2 RL rule set\nhas no shapes graph, so the flag requires `--shapes`.")
                .long("shapes-graph")
                .requires(&["shapes"]),
Arg::new("rule_dataset_law", Kind::Value, "LAW", "Select the dataset visible to SHACL SPARQL rules. The editor's draft law\nadds a named graph containing the original input without inferred triples.")
                .long("rule-dataset-law")
                .requires(&["shapes"])
                .choice::<CliRuleDatasetLaw>(),
Arg::new("srl", Kind::Value, "FILE", "The SPARQL 1.2 RL rule-set `FILE`, or `-` for stdin.")
                .long("srl"),
Arg::new("srl_base", Kind::Value, "IRI", "Base IRI the rule set's relative IRI references resolve against, in place of its\n`file://` retrieval IRI. Stdin has no retrieval IRI, so this is the only base a\n`--srl -` rule set can have.")
                .long("srl-base")
                .requires(&["srl"])
                .checked(|raw| parse_base_iri(raw).map(drop)),
Arg::new("srl_draft", Kind::Value, "DRAFT", "Select the SPARQL Rules grammar and scope for the rule set and every import. Defaults to 2026-12-22.")
                .long("srl-draft")
                .requires(&["srl"])
                .choice::<CliSrlDraft>(),
Arg::new("import", Kind::Multiple, "IRI=FILE", "Resolve an import of the rule source to a LOCAL document: an `owl:imports` of\nthe shapes graph, or an `IMPORTS` of the SPARQL 1.2 RL rule set. Repeatable and\nfollowed transitively. PurRDF fetches nothing, so an import no pair resolves is\nrefused by name (exit 1), and a pair the imports never reach is refused as\nunused (exit 2).")
                .long("import"),
Arg::new("check", Kind::Optional, "LEVEL", "Check the `--srl` rule set and evaluate NOTHING: no data graph is read and no\nrule runs. `LEVEL` is how far the check goes, each level including the ones\nbefore it: `syntax` (the SPARQL 1.2 RL grammar, the rule set and every document\nits imports read), `well-formed` (every rule, imported ones included, is well\nformed) or `stratified` (the combined rule set can be stratified — every static\ncheck a run applies before it evaluates). Bare `--check` is `--check=stratified`.\nOn success one summary line goes to stdout; a refusal names the stage and exits 1.\nThe data-graph, output, proof and limit flags configure an evaluation, which a\ncheck does not run, so they are refused beside it.")
                .long("check")
                .requires(&["srl"])
                .conflicts(&["explain", "max_term_generating_rounds", "max_generated_terms", "max_stored_facts", "max_join_steps", "from", "to", "base", "input", "output"])
                .missing_value("stratified")
                .choice::<CliSrlCheckLevel>(),
Arg::new("explain", Kind::Optional, "PATH", "Write the PROOF of every inferred triple: bare writes it to stderr,\n`--explain=PATH` writes it to PATH. One block per inferred triple, in the\noutput's order — `derived S P O .`, then `  rule R` and one `  premise S P O .`\nper fact the rule's body matched (a SHACL rule executed as one producer over the\nwhole graph — every rule but a global SPARQL rule whose query is a conjunctive\npattern — lists none), or `  data-block` for a SPARQL 1.2 RL data-block\ntriple. Terms are N-Triples 1.2, with the blank-node labels of the evaluation.")
                .long("explain")
                .binary(),
Arg::new("max_term_generating_rounds", Kind::Value, "N", "Permit exactly `N` evaluation rounds that infer a term the evaluation graph did\nnot hold; one more fails the run naming the limit, the numbers and the rules\nthat inferred a new term last. Omitted, the limit is 16384 rounds: a rule\nstepping a value to 10,000 completes, and one counting with no bound is refused\nin well under a second. A rule set that needs more states it here.")
                .long("max-term-generating-rounds")
                .checked(|raw| parse_number::<u64>(raw).map(drop)),
Arg::new("max_generated_terms", Kind::Value, "N", "Permit exactly `N` terms inferred beyond the input's; one more fails the run\nnaming the budget and the numbers. Omitted, the budget is max(65536, 4 × T)\nfor T distinct input terms: a rule set whose new terms multiply every\niteration is refused within a few iterations. A rule set that needs more\nstates it here.")
                .long("max-generated-terms")
                .checked(|raw| parse_number::<u64>(raw).map(drop)),
Arg::new("max_stored_facts", Kind::Value, "N", "Permit exactly `N` facts in the evaluation store — the data graph, a rule set's\ndata and every inferred triple; one more fails the run naming the limit and the\nnumbers. Omitted, no logical ceiling is applied.\nThe limit can only refuse: a run it admits writes exactly the\ninference graph a larger limit would.")
                .long("max-stored-facts")
                .checked(|raw| parse_number::<u64>(raw).map(drop)),
Arg::new("max_join_steps", Kind::Value, "N", "Permit exactly `N` join steps — candidate solutions the rule bodies enumerate;\none more fails the run naming the limit and the numbers. Omitted, no logical\nceiling is applied. It bounds a rule body that enumerates far more candidates than\nit infers triples.")
                .long("max-join-steps")
                .checked(|raw| parse_number::<u64>(raw).map(drop)),
Arg::new("xpath_regex", Kind::Value, "PROFILE", "Evaluate every pattern the rules decide — `REGEX`/`REPLACE` in a `sh:SPARQLRule`,\na SHACL-AF function, a node expression or a SPARQL 1.2 RL filter or assignment,\nand `sh:pattern` in a rule's condition or filter shape — under a dated native\nXPath pattern law: `xpath-2.0-2010-12-14` or `xpath-3.1-2017-03-21`, named\nexactly. Both admit backreferences; only 3.1 admits non-capturing groups and the\n`q` flag. A pattern the selected law does not define behaves as an ill-formed\npattern always does (an expression error, a nonconforming value). A pattern or\nmatch that exceeds the native law's production resource limits fails the run\n(exit 1) with no graph written. Omitted, the compatibility pattern engine runs,\nexactly as before this flag existed.")
                .long("xpath-regex")
                .conflicts(&["check"])
                .checked(|raw| parse_xpath_regex(raw).map(drop))
                .possible(xpath_regex_names),
Arg::new("from", Kind::Value, "FROM", "Data-graph format override; inferred from the input extension when omitted.")
                .long("from")
                .choice::<CliRdfFormat>(),
Arg::new("yamlld_input_options", Kind::Value, "PATH", "Bounded YAML-LD Basic input options for the primary data graph only.")
                .long("yamlld-input-options")
                .conflicts(&["check"])
                .binary(),
Arg::new("shapes_yamlld_input_options", Kind::Value, "PATH", "Independent YAML-LD Basic input options for the root shapes document only.")
                .long("shapes-yamlld-input-options")
                .requires(&["shapes"])
                .conflicts(&["srl", "check"])
                .binary(),
Arg::new("to", Kind::Value, "TO", "Output format override; inferred from the output extension when omitted.")
                .long("to")
                .choice::<CliRdfFormat>(),
Arg::new("base", Kind::Value, "IRI", "Base IRI, on BOTH legs of the data: a relative IRI in `IN` resolves against it\nwhile parsing, and a `--to` syntax that can write a base directive emits it as\nthe inference graph's base and relativizes against it.")
                .long("base")
                .checked(|raw| parse_base_iri(raw).map(drop)),
Arg::new("input", Kind::Positional, "IN", "Data-graph path `IN`, or `-` for stdin (which requires `--from`).")
                .default_value("-"),
Arg::new("output", Kind::Positional, "OUT", "Output path `OUT`, or `-` for stdout (which requires `--to`).")
                .default_value("-"),
        ]
    }

    fn build(p: &Parsed) -> Result<Self, ArgError> {
        let m = &p.matches;
        Ok(Self {
            import_yamlld_input_options: m.strings("import_yamlld_input_options")?,
            now: m.opt_string("now")?,
            entropy_seed: m.opt_string("entropy_seed")?,
            shapes: m.opt_string("shapes")?,
            shapes_from: m.choice::<CliRdfFormat>("shapes_from")?,
            shapes_base: m.parsed("shapes_base", parse_base_iri)?,
            shapes_graph: m.opt_string("shapes_graph")?,
            rule_dataset_law: m.choice::<CliRuleDatasetLaw>("rule_dataset_law")?,
            srl: m.opt_string("srl")?,
            srl_base: m.parsed("srl_base", parse_base_iri)?,
            srl_draft: m.choice::<CliSrlDraft>("srl_draft")?.unwrap_or_default(),
            import: m.strings("import")?,
            check: m.choice::<CliSrlCheckLevel>("check")?,
            explain: m.opt_opt_path("explain"),
            max_term_generating_rounds: m
                .parsed("max_term_generating_rounds", parse_number::<u64>)?,
            max_generated_terms: m.parsed("max_generated_terms", parse_number::<u64>)?,
            max_stored_facts: m.parsed("max_stored_facts", parse_number::<u64>)?,
            max_join_steps: m.parsed("max_join_steps", parse_number::<u64>)?,
            xpath_regex: m.parsed("xpath_regex", parse_xpath_regex)?,
            from: m.choice::<CliRdfFormat>("from")?,
            yamlld_input_options: m.opt_path("yamlld_input_options"),
            shapes_yamlld_input_options: m.opt_path("shapes_yamlld_input_options"),
            to: m.choice::<CliRdfFormat>("to")?,
            base: m.parsed("base", parse_base_iri)?,
            input: m.string("input")?,
            output: m.string("output")?,
        })
    }
}

// The arguments of the `NodeExpr` subcommand, kept out of the enum so the
// derive-generated builder functions stay small in an unoptimized build.
#[derive(Debug)]
pub(crate) struct NodeExprArgs {
    pub import_yamlld_input_options: Vec<String>,
    pub shapes: String,
    pub shapes_from: Option<CliRdfFormat>,
    pub shapes_base: Option<String>,
    pub import: Vec<String>,
    pub expr: Option<String>,
    pub expr_at: Option<String>,
    pub expr_via: Vec<String>,
    pub expr_turtle: Option<String>,
    pub expr_turtle_file: Option<String>,
    pub focus: String,
    pub scope: Vec<String>,
    pub shacl_profile: Option<String>,
    pub xpath_regex: Option<Profile>,
    pub from: Option<CliRdfFormat>,
    pub yamlld_input_options: Option<PathBuf>,
    pub shapes_yamlld_input_options: Option<PathBuf>,
    pub base: Option<String>,
    pub input: String,
    pub output: String,
}

impl Node for NodeExprArgs {
    fn args() -> Vec<Arg> {
        vec![
Arg::new("import_yamlld_input_options", Kind::Multiple, "IRI=PATH", "Independent YAML-LD Basic options for one declared RDF import; repeatable.")
                .long("import-yamlld-input-options")
                .requires(&["import"]),
Arg::new("shapes", Kind::Value, "FILE", "The shapes graph `FILE` carrying the expression, or `-` for stdin (which\nrequires `--shapes-from`).")
                .long("shapes")
                .required(),
Arg::new("shapes_from", Kind::Value, "SHAPES_FROM", "Shapes-graph format override; inferred from the shapes path's extension when\nomitted.")
                .long("shapes-from")
                .choice::<CliRdfFormat>(),
Arg::new("shapes_base", Kind::Value, "IRI", "Base IRI the SHAPES document's relative IRI references resolve against, in place\nof its `file://` retrieval IRI.")
                .long("shapes-base")
                .checked(|raw| parse_base_iri(raw).map(drop)),
Arg::new("import", Kind::Multiple, "IRI=FILE", "Resolve an `owl:imports` in the shapes graph to a LOCAL document, as `validate\n--import` does.")
                .long("import"),
Arg::new("expr", Kind::Value, "IRI|_:LABEL", "The expression node: an absolute IRI, or `_:LABEL` for a blank node the shapes\ndocument labels `_:LABEL`. An IRI that is the subject of no triple is a constant\nexpression, evaluating to itself; a label the document never wrote is refused.")
                .long("expr"),
Arg::new("expr_at", Kind::Value, "IRI|_:LABEL", "Name the expression by a walk: start from this node (an absolute IRI, or\n`_:LABEL`) and follow each `--expr-via` predicate in turn. Every step must reach\nexactly one value of the shapes graph; none or several is refused, naming the\nstep and the count.")
                .long("expr-at")
                .requires(&["expr_via"]),
Arg::new("expr_via", Kind::Multiple, "IRI", "One predicate (an absolute IRI) of the `--expr-at` walk. Repeatable, followed\nin the order given.")
                .long("expr-via")
                .requires(&["expr_at"]),
Arg::new("expr_turtle", Kind::Value, "TURTLE", "The expression, inline, as a Turtle document read under the shapes document's\nprefixes and base (its own directives outrank them), e.g. `'[ sh:path ex:p ] .'`.\nIts blank nodes are standardized apart from the shapes document's.")
                .long("expr-turtle"),
Arg::new("expr_turtle_file", Kind::Value, "FILE", "`--expr-turtle`, read from `FILE` (`-` is not accepted: stdin is `IN`'s or\n`--shapes`').")
                .long("expr-turtle-file"),
Arg::new("focus", Kind::Value, "TERM", "The focus node: an absolute IRI, or any N-Triples 1.2 term (`\"-3\"^^<…>`,\n`_:b`, …). A blank node names the node the data document labels so.")
                .long("focus")
                .required(),
Arg::new("scope", Kind::Multiple, "NAME=TERM", "Bind a scope variable, read by `shnex:var \"NAME\"`: `NAME=TERM`, the term spelled\nas `--focus` is. Repeatable; a name bound twice, and the name `focusNode` (which\nSHACL 1.2 Node Expressions resolves to the focus node before the scope is\nsearched), are refused, since neither binding could ever be read.")
                .long("scope"),
Arg::new("shacl_profile", Kind::Value, "ID", "Exact dated SHACL law; omitted, preserves compatibility behavior.")
                .long("shacl-profile"),
Arg::new("xpath_regex", Kind::Value, "PROFILE", "Evaluate every pattern the expression decides — `sh:pattern` in a filter shape,\nand `REGEX`/`REPLACE` in a function call or a SPARQL-based expression — under a\ndated native XPath pattern law: `xpath-2.0-2010-12-14` or\n`xpath-3.1-2017-03-21`, named exactly. Both admit backreferences; only 3.1 admits\nnon-capturing groups and the `q` flag. A pattern the selected law does not define\nbehaves as an ill-formed pattern always does. A pattern or match that exceeds the\nnative law's production resource limits fails the run (exit 1) with no output.\nOmitted, the compatibility pattern engine runs, exactly as before this flag\nexisted.")
                .long("xpath-regex")
                .checked(|raw| parse_xpath_regex(raw).map(drop))
                .possible(xpath_regex_names),
Arg::new("from", Kind::Value, "FROM", "Data-graph format override; inferred from the input extension when omitted.")
                .long("from")
                .choice::<CliRdfFormat>(),
Arg::new("yamlld_input_options", Kind::Value, "PATH", "Bounded YAML-LD Basic input options for the primary data graph only.")
                .long("yamlld-input-options")
                .binary(),
Arg::new("shapes_yamlld_input_options", Kind::Value, "PATH", "Independent YAML-LD Basic input options for the root shapes document only.")
                .long("shapes-yamlld-input-options")
                .requires(&["shapes"])
                .binary(),
Arg::new("base", Kind::Value, "IRI", "Base IRI for resolving relative IRIs while parsing the DATA graph.")
                .long("base")
                .checked(|raw| parse_base_iri(raw).map(drop)),
Arg::new("input", Kind::Positional, "IN", "Data-graph path `IN`, or `-` for stdin (which requires `--from`).")
                .default_value("-"),
Arg::new("output", Kind::Positional, "OUT", "Output path `OUT`, or `-` for stdout (the default).")
                .default_value("-"),
        ]
    }

    fn build(p: &Parsed) -> Result<Self, ArgError> {
        let m = &p.matches;
        Ok(Self {
            import_yamlld_input_options: m.strings("import_yamlld_input_options")?,
            shapes: m.string("shapes")?,
            shapes_from: m.choice::<CliRdfFormat>("shapes_from")?,
            shapes_base: m.parsed("shapes_base", parse_base_iri)?,
            import: m.strings("import")?,
            expr: m.opt_string("expr")?,
            expr_at: m.opt_string("expr_at")?,
            expr_via: m.strings("expr_via")?,
            expr_turtle: m.opt_string("expr_turtle")?,
            expr_turtle_file: m.opt_string("expr_turtle_file")?,
            focus: m.string("focus")?,
            scope: m.strings("scope")?,
            shacl_profile: m.opt_string("shacl_profile")?,
            xpath_regex: m.parsed("xpath_regex", parse_xpath_regex)?,
            from: m.choice::<CliRdfFormat>("from")?,
            yamlld_input_options: m.opt_path("yamlld_input_options"),
            shapes_yamlld_input_options: m.opt_path("shapes_yamlld_input_options"),
            base: m.parsed("base", parse_base_iri)?,
            input: m.string("input")?,
            output: m.string("output")?,
        })
    }
}

/// The `shapes` subcommands.
#[derive(Debug)]
pub(crate) enum ShapesCommand {
    Lint {
        import_yamlld_input_options: Vec<String>,
        yamlld_input_options: Option<PathBuf>,
        from: Option<CliRdfFormat>,
        base: Option<String>,
        import: Vec<String>,
        box_role_vocab: Option<String>,
        shapes_graph: Option<String>,
        input: String,
        output: String,
    },
}

impl Subcommands for ShapesCommand {
    fn variants() -> Vec<Variant> {
        vec![
            Variant { name: "lint", summary: "Certify a shapes graph, COLD: everything PurRDF can say about it before any data is validated, in one deterministic report.", details: "Certify a shapes graph, COLD: everything PurRDF can say about it before any data is\nvalidated, in one deterministic report.\n\nSix sections. `load`: the loader's own verdict — accepted, or the refusal it\nraised (an unknown `sh:` term, an ill-typed parameter, an unresolved function, a\nSHACL-SPARQL or SHACL-AF declaration that violates a syntax rule — every such\nviolation, each with its rule id, whether or not a shape reaches it — or a\npre-binding violation in a query a shape executes, …).\n`shacl-shacl`: every result of validating the shapes graph, as data, against the\nW3C's `shacl-shacl.ttl`, the shapes graph for shapes graphs; a result SHACL 1.2\nCore makes well-formed where that file still flags it (`sh:closed sh:ByTypes`, a\nlist-valued `sh:nodeKind`, …) is marked `superseded NAME` and is not a finding.\n`functions`: which implementation every node-expression function call binds to —\n`native`, `custom`, `sparql-registered` or `host-extension`. `validators`: every\nvalidator the graph declares for a built-in constraint component (a vocabulary\nsuch as DASH gives SHACL Core components SPARQL validators), which the native\nimplementation supersedes and never runs; never a finding. `unexecuted`: every\nquery that violates a pre-binding restriction (a `MINUS`, a `VALUES`, an `AS ?var`\nfor a pre-bound variable) and that nothing executes — a validator of a built-in\ncomponent, a validator no use of its component selects, a `sh:SPARQLFunction`\nnothing calls — which the load accepts; each is a finding. `diagnostics`: every\nshape whose `sh:in` or `sh:xone` list is empty (`diagnostic in-minListLength|\nxone-minListLength SHAPE`) — a mandatory diagnostic: the graph is well-formed and\nvalidates, and each line is a finding. `unanchored-imports`:\nevery `owl:imports` triple of the closure whose subject is no anchor of its\ndocument — not the IRI it was read or imported under, not an ontology header, not a\nshapes graph, not a node versioning one of those — so it is data and imported\nnothing (`unanchored SUBJECT OBJECT document -|<IRI>`); never a finding.\n\nValidation never pays for the `shacl-shacl.ttl` pass; this verb is where it is paid,\non request.\n\nExit codes follow `shacl verify`, the other certify verb: **0** when the report is\nclean — the loader accepted the graph, every `shacl-shacl` result is superseded, no\nunexecuted query violates a pre-binding restriction and no mandatory diagnostic\napplies.\n**1** when it carries a finding, and for a document that does not parse or an\n`owl:imports` no `--import` resolves; the report is still written when there is one.\n**2** for a usage error. `shapes lint clean true|false` and `shapes lint findings N`\nare always written to stderr.", spec: Spec { args: Vec::from([
Arg::new("import_yamlld_input_options", Kind::Multiple, "IRI=PATH", "Independent YAML-LD Basic options for one declared RDF import; repeatable.")
                .long("import-yamlld-input-options")
                .requires(&["import"]),
Arg::new("yamlld_input_options", Kind::Value, "PATH", "Bounded YAML-LD Basic input options for the root shapes document only.")
                .long("yamlld-input-options")
                .binary(),
Arg::new("from", Kind::Value, "FROM", "Shapes-graph format override; inferred from the path's extension when omitted.")
                .long("from")
                .choice::<CliRdfFormat>(),
Arg::new("base", Kind::Value, "IRI", "Base IRI the shapes document's relative IRI references resolve against, in place\nof its `file://` retrieval IRI.")
                .long("base")
                .checked(|raw| parse_base_iri(raw).map(drop)),
Arg::new("import", Kind::Multiple, "IRI=FILE", "Resolve an `owl:imports` in the shapes graph to a LOCAL document, as `validate\n--import` does: the graph certified is the one validation would use.")
                .long("import"),
Arg::new("box_role_vocab", Kind::Value, "NS", "The graph-box role vocabulary NAMESPACE the loader is configured with, as\n`validate --box-role-vocab`.")
                .long("box-role-vocab"),
Arg::new("shapes_graph", Kind::Value, "IRI", "The shapes-graph IRI the loader is configured with, as `validate\n--shapes-graph`; resolved against the document's base.")
                .long("shapes-graph"),
Arg::new("input", Kind::Positional, "FILE", "Shapes-graph path `FILE`, or `-` for stdin (which requires `--from`).")
                .default_value("-"),
Arg::new("output", Kind::Positional, "OUT", "Report path `OUT`, or `-` for stdout (the default).")
                .default_value("-"),
]), groups: Vec::new(), subcommands: None } },
        ]
    }

    fn build(p: &Parsed) -> Result<Self, ArgError> {
        match p.name {
            "lint" => {
                let m = &p.matches;
                Ok(Self::Lint {
                    import_yamlld_input_options: m.strings("import_yamlld_input_options")?,
                    yamlld_input_options: m.opt_path("yamlld_input_options"),
                    from: m.choice::<CliRdfFormat>("from")?,
                    base: m.parsed("base", parse_base_iri)?,
                    import: m.strings("import")?,
                    box_role_vocab: m.opt_string("box_role_vocab")?,
                    shapes_graph: m.opt_string("shapes_graph")?,
                    input: m.string("input")?,
                    output: m.string("output")?,
                })
            }
            other => Err(ArgError(format!("unknown subcommand '{other}'"))),
        }
    }
}

/// The `--format` choices `validate` accepts: the nine native RDF syntaxes, which serialize
/// the W3C SHACL **validation report graph**, plus `sarif`, which projects the same report
/// into a SARIF 2.1.0 log.
///
/// # Why the results graph is the default and SARIF is the option
///
/// Both already ship, and both come from the same engine run, so the choice is about which
/// one is the ANSWER and which is a projection of it.
///
/// The SHACL specification defines the validation process to produce a **validation report**,
/// an RDF graph of `sh:ValidationResult` nodes hung off a `sh:ValidationReport`. That graph is
/// the answer in the language of the question: it names the focus node, the value node, the
/// result path, the source shape and the source constraint component as RDF terms, and it
/// composes with the rest of this binary — a report is a document `purrdf query` can query,
/// `purrdf convert` can transcode, and `purrdf validate` can itself validate. Making it the
/// default means the command's out-of-the-box answer is the artifact the specification names.
///
/// SARIF is a projection of that report into a different vocabulary for a different consumer:
/// a `level`, a `ruleId` and a `physicalLocation` an editor or a code-scanning dashboard can
/// render. It is genuinely lossy in the direction that matters here — several SHACL severities
/// collapse onto SARIF's three levels (the verbatim IRI survives only in a property bag), and
/// the RDF term structure becomes strings. That makes it exactly right for the CI consumer and
/// exactly wrong as the artifact everything else is derived from, so it is a named opt-in
/// rather than the default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ValidateFormat {
    /// The SHACL results graph as N-Triples (the default).
    Ntriples,
    /// The SHACL results graph as Turtle.
    Turtle,
    /// The SHACL results graph as TriG.
    Trig,
    /// The SHACL results graph as N-Quads.
    Nquads,
    /// The SHACL results graph as RDF/XML.
    Rdfxml,
    /// The SHACL results graph as TriX.
    Trix,
    /// The SHACL results graph as HexTuples.
    Hextuples,
    /// The SHACL results graph as JSON-LD.
    Jsonld,
    /// The SHACL results graph as YAML-LD.
    Yamlld,
    /// SARIF 2.1.0 JSON, for an editor or a code-scanning dashboard.
    Sarif,
}

impl ValueChoice for ValidateFormat {
    const NAMES: &'static [&'static str] = &[
        "ntriples",
        "turtle",
        "trig",
        "nquads",
        "rdfxml",
        "trix",
        "hextuples",
        "jsonld",
        "yamlld",
        "sarif",
    ];
    const DOCS: &'static [&'static str] = &[
        "The SHACL results graph as N-Triples (the default)",
        "The SHACL results graph as Turtle",
        "The SHACL results graph as TriG",
        "The SHACL results graph as N-Quads",
        "The SHACL results graph as RDF/XML",
        "The SHACL results graph as TriX",
        "The SHACL results graph as HexTuples",
        "The SHACL results graph as JSON-LD",
        "The SHACL results graph as YAML-LD",
        "SARIF 2.1.0 JSON, for an editor or a code-scanning dashboard",
    ];

    fn from_choice(raw: &str) -> Option<Self> {
        match raw {
            "ntriples" | "nt" | "n-triples" => Some(Self::Ntriples),
            "turtle" | "ttl" => Some(Self::Turtle),
            "trig" => Some(Self::Trig),
            "nquads" | "nq" | "n-quads" => Some(Self::Nquads),
            "rdfxml" | "rdf" | "xml" => Some(Self::Rdfxml),
            "trix" => Some(Self::Trix),
            "hextuples" | "hext" => Some(Self::Hextuples),
            "jsonld" | "json-ld" => Some(Self::Jsonld),
            "yamlld" | "yaml-ld" => Some(Self::Yamlld),
            "sarif" => Some(Self::Sarif),
            _ => None,
        }
    }
}

impl ValidateFormat {
    /// The [`NativeRdfFormat`] this choice serializes the results GRAPH through, or `None`
    /// for [`Self::Sarif`], which is not RDF at all.
    ///
    /// `None` is the single discriminator the `validate` lane branches on, so the SARIF
    /// arm is never reached by a fallible unwrap of a format that does not exist.
    pub(crate) const fn to_rdf_format(self) -> Option<NativeRdfFormat> {
        use NativeRdfFormat as N;
        match self {
            Self::Ntriples => Some(N::NTriples),
            Self::Turtle => Some(N::Turtle),
            Self::Trig => Some(N::TriG),
            Self::Nquads => Some(N::NQuads),
            Self::Rdfxml => Some(N::RdfXml),
            Self::Trix => Some(N::TriX),
            Self::Hextuples => Some(N::HexTuples),
            Self::Jsonld => Some(N::JsonLd),
            Self::Yamlld => Some(N::YamlLd),
            Self::Sarif => None,
        }
    }
}

/// The ShEx schema syntaxes `--schema-from` accepts.
///
/// Two, because the ShEx 2.1 specification defines two and `purrdf-shex` implements both:
/// the compact syntax (ShExC, §6) and the JSON wire format (ShExJ, Appendix A). They are the
/// same schema, and `purrdf shex` decides between them the way every other format in this
/// binary is decided — an explicit choice wins, otherwise the path's extension classifies it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CliShexFormat {
    /// ShExC, the compact syntax (`.shex`, `.shexc`).
    Shexc,
    /// ShExJ, the JSON wire format (`.shexj`, `.json`).
    Shexj,
}

impl ValueChoice for CliShexFormat {
    const NAMES: &'static [&'static str] = &["shexc", "shexj"];
    const DOCS: &'static [&'static str] = &[
        "ShExC, the compact syntax (`.shex`, `.shexc`)",
        "ShExJ, the JSON wire format (`.shexj`, `.json`)",
    ];

    fn from_choice(raw: &str) -> Option<Self> {
        match raw {
            "shexc" | "shex" | "compact" => Some(Self::Shexc),
            "shexj" | "json" => Some(Self::Shexj),
            _ => None,
        }
    }
}

/// The `pack` subcommands.
#[derive(Debug)]
pub(crate) enum PackCommand {
    Verify { input: String },
}

impl Subcommands for PackCommand {
    fn variants() -> Vec<Variant> {
        vec![Variant {
            name: "verify",
            summary: "Verify a pack container's full integrity — every section digest AND the canonical-identity digest, recomputed with the function that recorded it (format 1: the `purrdf-rdfc12` profile; format 2: the canonical line sequence), neither of which is an RDFC-1.0 digest. Prints the verified 64-hex digest and exits 0; a corrupt or non-pack input exits non-zero with a message.",
            details: "Verify a pack container's full integrity — every section digest AND the\ncanonical-identity digest, recomputed with the function that recorded it\n(format 1: the `purrdf-rdfc12` profile; format 2: the canonical line\nsequence), neither of which is an RDFC-1.0 digest. Prints the verified\n64-hex digest and exits 0; a corrupt or non-pack input exits non-zero with\na message.\n\nThe ordinary read/reason paths already verify a pack on every open (nothing\nenters the pipeline unverified); this is the explicit surface for confirming a\npack in isolation, without running a conversion or query.",
            spec: Spec {
                args: Vec::from([Arg::new(
                    "input",
                    Kind::Positional,
                    "IN",
                    "Pack path `IN`, or `-` for stdin.",
                )
                .default_value("-")]),
                groups: Vec::new(),
                subcommands: None,
            },
        }]
    }

    fn build(p: &Parsed) -> Result<Self, ArgError> {
        match p.name {
            "verify" => {
                let m = &p.matches;
                Ok(Self::Verify {
                    input: m.string("input")?,
                })
            }
            other => Err(ArgError(format!("unknown subcommand '{other}'"))),
        }
    }
}

/// The `shacl` subcommands: write a prepared shapes product, corroborate one, and read
/// back what one says it was compiled from.
#[derive(Debug)]
pub(crate) enum ShaclCommand {
    Pack {
        import_yamlld_input_options: Vec<String>,
        yamlld_input_options: Option<PathBuf>,
        shapes: String,
        shapes_from: Option<CliRdfFormat>,
        base: Option<String>,
        import: Vec<String>,
        shapes_graph: Option<String>,
        box_role_vocab: Option<String>,
        out: String,
    },
    Verify {
        input: String,
    },
    Explain {
        input: String,
    },
    Diff {
        a: String,
        b: String,
    },
}

impl Subcommands for ShaclCommand {
    fn variants() -> Vec<Variant> {
        vec![
            Variant { name: "pack", summary: "Parse a shapes graph, fold its `owl:imports` closure, prepare the result, and write the prepared product.", details: "Parse a shapes graph, fold its `owl:imports` closure, prepare the result, and write\nthe prepared product.\n\nThe product carries the compiled model AND the shapes dataset it was derived from —\nthe ROOT graph merged with every document `--import` resolved — both under the\ncontainer's per-section SHA-256 and whole-container digest, plus the binding of every\ninput it was compiled against: the base, the prefix map, the `sh:shapesGraph` IRI, the\nvocabulary configuration, the function/aggregate/property registries and the class\ncatalog. Restoring it under different ones is REFUSED, not silently executed against a\nshapes graph nobody asked about.\n\nByte-deterministic: two runs over the same document, base and import table produce\nidentical bytes — no hash-iteration order, no wall clock and no randomness reach the\nwriter.", spec: Spec { args: Vec::from([
Arg::new("import_yamlld_input_options", Kind::Multiple, "IRI=PATH", "Independent YAML-LD Basic options for one declared RDF import; repeatable.")
                .long("import-yamlld-input-options")
                .requires(&["import"]),
Arg::new("yamlld_input_options", Kind::Value, "PATH", "Bounded YAML-LD Basic input options for the root shapes document only.")
                .long("yamlld-input-options")
                .binary(),
Arg::new("shapes", Kind::Value, "FILE", "The shapes graph `FILE`, read as Turtle unless `--shapes-from` names another\nsyntax. Its prefix map — the fallback prefix environment every SHACL-SPARQL and\nSHACL-AF query resolves against — is recorded in the product.")
                .long("shapes")
                .required(),
Arg::new("shapes_from", Kind::Value, "SHAPES_FROM", "The shapes document's syntax; Turtle when omitted. The prefix map its codec\nrecords — Turtle's and TriG's `@prefix`/`PREFIX`, RDF/XML's `xmlns` — and the\nbase it declares travel with it exactly as they do on `validate --shapes`, so\none shapes graph packs to the same product whichever of those it is spelled in.")
                .long("shapes-from")
                .choice::<CliRdfFormat>(),
Arg::new("base", Kind::Value, "IRI", "Base IRI the shapes document's relative IRI references resolve against, RECORDED\nin the product so a restore resolves them identically without the document.\nOmitted, the document's own `file://` retrieval IRI is derived — the same base\n`validate --shapes` parses it under.")
                .long("base")
                .checked(|raw| parse_base_iri(raw).map(drop)),
Arg::new("import", Kind::Multiple, "IRI=FILE", "Resolve an `owl:imports` in the shapes graph to a LOCAL document: the ontology\nIRI the shapes document imports, then the file that is it. Repeatable, and\nfollowed transitively — an imported document's own `owl:imports` are resolved\nfrom the same table. PurRDF ships no HTTP client and fetches nothing, so an\nimport is only ever the document the operator named. An import of the shapes\ndocument's own IRI (`--base`, its `file://` retrieval IRI, or `@base`), of a\ngraph already IN the shapes graph (`<X> a owl:Ontology`, `<X> a sh:ShapesGraph`,\nor an ontology whose `owl:versionIRI` is `<X>`) needs no pair. Only an\n`owl:imports` on the shapes document's own IRI, on an `owl:Ontology` header, on a\n`sh:ShapesGraph` (`sh:RulesGraph` and subclasses included), or on a node naming\none of those as its `owl:versionIRI` is an import; on any other node it is data (a\nnode that is only a `sh:DataGraph`, and SHACL's\n`sh:prefixes/owl:imports*/sh:declare` prefix edges, among them). Any import no\npair resolves is refused by name (exit 1) rather than packed as if the shapes graph were\ncomplete, exactly as `validate --shapes` refuses it, and a pair the closure never\nreaches is refused as unused (exit 2).")
                .long("import"),
Arg::new("shapes_graph", Kind::Value, "IRI", "RECORD the shapes graph as exposed under this IRI to SHACL-SPARQL paths,\noverriding a `sh:shapesGraph` the shapes document declares. PurRDF mints no\nvocabulary IRIs, so there is no default: without this flag and without a\n`sh:shapesGraph` declaration the product simply records no shapes graph, and\n`GRAPH $shapesGraph { … }` in a `sh:select` body binds no rows, exactly as it\nwould restoring `validate --shapes` with neither. A relative value resolves\nagainst the shapes document's own base — the same base `--shapes-graph` resolves\nagainst on `validate --shapes`, and the same base a `sh:shapesGraph` declared in\nthe document itself would resolve against — and is refused when the shapes\ngraph's base cannot be derived (`--shapes -`).\n\nThis is the ONE way to make a packed product and `validate --shapes\n--shapes-graph IRI` reach the identical verdict over a shapes graph whose\nSHACL-SPARQL bodies read `$shapesGraph`: the product's identity binds the IRI it\nwas packed with, and `validate --shapes-product` restores exactly that binding —\nit has no `--shapes-graph` of its own to disagree with it.")
                .long("shapes-graph"),
Arg::new("box_role_vocab", Kind::Value, "NS", "RECORD the caller-supplied graph-box role vocabulary NAMESPACE, deriving the\nsix term IRIs `purrdf_shapes::model::BoxRoleVocab::for_namespace` mints by\nconcatenation (`graphBoxRole`, `boxABox`, `boxTBox`, `boxRBox`, `boxCBox`,\n`boxConfigBox`). PurRDF mints no vocabulary IRIs of its own, so there is no\ndefault: without this flag the box-role annotation feature is simply\nINACTIVE — the shapes graph packs fine, and the product's `box-role-vocab`\nidentity component records ABSENT, exactly as it always has.\n\nRECORDED into the product's identity, the same way `--shapes-graph` and\n`--base` are: a restore under a DIFFERENT namespace, or under none, is\nrefused rather than silently validated with a different role feature than\nthe one this product was packed under. This is the ONE way to make a packed\nproduct and `validate --shapes --box-role-vocab NS` reach the identical\nverdict over a shapes graph whose validation results the vocabulary\nannotates.")
                .long("box-role-vocab"),
Arg::new("out", Kind::Value, "OUT", "Product path `OUT`, or `-` for stdout.")
                .long("out")
                .required(),
]), groups: Vec::new(), subcommands: None } },
            Variant { name: "verify", summary: "Corroborate a prepared product's shapes dataset against the identity it claims.", details: "Corroborate a prepared product's shapes dataset against the identity it claims.\n\nThe codec's COLD path, and deliberately not reachable from a restore: it\ncanonicalizes the shapes graph's blank nodes, which can cost more than the shapes\nparse the product exists to eliminate. Prints the product's identity digest and\nexits 0; a refusal names its dimension on stderr and exits 1.", spec: Spec { args: Vec::from([
Arg::new("input", Kind::Positional, "IN", "Product path `IN`, or `-` for stdin.")
                .default_value("-"),
]), groups: Vec::new(), subcommands: None } },
            Variant { name: "explain", summary: "Print what a prepared product says it was compiled from, WITHOUT admitting it.", details: "Print what a prepared product says it was compiled from, WITHOUT admitting it.\n\nDeterministic `key value` lines on stdout: the container format version, the\npreparation stage id and whether this build knows it, the identity digest and every\nlabelled identity component, and the recorded parse inputs (base, `sh:shapesGraph`\nIRI, prefix map). This is what makes a named refusal actionable — a restore refused\non `prefixes` is answered by reading which prefix map the product actually carries.", spec: Spec { args: Vec::from([
Arg::new("input", Kind::Positional, "IN", "Product path `IN`, or `-` for stdin.")
                .default_value("-"),
]), groups: Vec::new(), subcommands: None } },
            Variant { name: "diff", summary: "Compare two prepared products' declared identities, WITHOUT admitting either.", details: "Compare two prepared products' declared identities, WITHOUT admitting either.\n\n`explain` answers \"what does THIS product say it was compiled from\"; `diff` is\nthe same question over TWO products, answered once instead of by running\n`explain` twice and comparing the rendering by eye. This is what makes a\nrestore refused on a named dimension actionable when the operator's next\nquestion is \"which of these two products actually carries the input that\nchanged\" — printed as deterministic `key value` lines (`diff-count N`, then\n`diff <label> <value-in-a> <value-in-b>` for each differing component, in `A`'s\nown component order).\n\nLike `explain`, this never admits either product: it decodes each one's\nself-described identity and compares the two, so it works even when `A`, `B`,\nor both carry a preparation stage id this build does not recognize — the\nexact situation an operator reaches for a diff to make sense of.\n\nExit codes: **0** when the two identities are identical (a decided, useful\nanswer, the same way `verify` exits 0 when a product certifies). **1** when\nthey differ — mirroring `verify`'s 0/success vs. 1/refused split, so a script\ncan branch on `purrdf shacl diff A B` without parsing stdout, and a genuine\nnon-difference stays the only exit that is silent. **2** for a usage error.", spec: Spec { args: Vec::from([
Arg::new("a", Kind::Positional, "A", "The first product `A`.")
                .required(),
Arg::new("b", Kind::Positional, "B", "The second product `B`.")
                .required(),
]), groups: Vec::new(), subcommands: None } },
        ]
    }

    fn build(p: &Parsed) -> Result<Self, ArgError> {
        match p.name {
            "pack" => {
                let m = &p.matches;
                Ok(Self::Pack {
                    import_yamlld_input_options: m.strings("import_yamlld_input_options")?,
                    yamlld_input_options: m.opt_path("yamlld_input_options"),
                    shapes: m.string("shapes")?,
                    shapes_from: m.choice::<CliRdfFormat>("shapes_from")?,
                    base: m.parsed("base", parse_base_iri)?,
                    import: m.strings("import")?,
                    shapes_graph: m.opt_string("shapes_graph")?,
                    box_role_vocab: m.opt_string("box_role_vocab")?,
                    out: m.string("out")?,
                })
            }
            "verify" => {
                let m = &p.matches;
                Ok(Self::Verify {
                    input: m.string("input")?,
                })
            }
            "explain" => {
                let m = &p.matches;
                Ok(Self::Explain {
                    input: m.string("input")?,
                })
            }
            "diff" => {
                let m = &p.matches;
                Ok(Self::Diff {
                    a: m.string("a")?,
                    b: m.string("b")?,
                })
            }
            other => Err(ArgError(format!("unknown subcommand '{other}'"))),
        }
    }
}

/// Projection profiles accepted by `purrdf project`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CliProjectionProfile {
    /// Generic deterministic LPG CSV.
    LpgCsv,
    /// Neo4j Admin Import CSV.
    Neo4jCsv,
    /// Closed deterministic openCypher.
    OpenCypher,
    /// GraphML 1.0.
    Graphml,
    /// Exact lossless RDF 1.2 CSVW.
    CsvwExact,
    /// Caller-declared curated CSVW terms view.
    CsvwTerms,
    /// Caller-declared OKF v0.1 concept-bundle view.
    OkfTerms,
    /// OBO Graphs 0.3.2 JSON view.
    OboGraphs,
    /// SKOS Turtle concept-scheme view.
    Skos,
    /// Croissant 1.1 research-object package.
    Croissant11,
    /// RO-Crate 1.3 research-object package.
    RoCrate13,
    /// DataCite Metadata Schema 4.6 package.
    DataCite46,
    /// DCAT 3 research-object package.
    Dcat3,
    /// Native RDF DCAT description view.
    DcatRdf,
    /// VoID dataset-description and linkset view.
    Void,
    /// Frictionless Data Package v1.
    FrictionlessDataPackage1,
}

impl ValueChoice for CliProjectionProfile {
    const NAMES: &'static [&'static str] = &[
        "lpg-csv",
        "neo4j-csv",
        "open-cypher",
        "graphml",
        "csvw-exact",
        "csvw-terms",
        "okf-terms",
        "obo-graphs",
        "skos",
        "croissant-1.1",
        "ro-crate-1.3",
        "datacite-4.6",
        "dcat-3",
        "dcat-rdf",
        "void",
        "frictionless-data-package-1",
    ];
    const DOCS: &'static [&'static str] = &[
        "Generic deterministic LPG CSV",
        "Neo4j Admin Import CSV",
        "Closed deterministic openCypher",
        "GraphML 1.0",
        "Exact lossless RDF 1.2 CSVW",
        "Caller-declared curated CSVW terms view",
        "Caller-declared OKF v0.1 concept-bundle view",
        "OBO Graphs 0.3.2 JSON view",
        "SKOS Turtle concept-scheme view",
        "Croissant 1.1 research-object package",
        "RO-Crate 1.3 research-object package",
        "DataCite Metadata Schema 4.6 package",
        "DCAT 3 research-object package",
        "Native RDF DCAT description view",
        "VoID dataset-description and linkset view",
        "Frictionless Data Package v1",
    ];

    fn from_choice(raw: &str) -> Option<Self> {
        match raw {
            "lpg-csv" => Some(Self::LpgCsv),
            "neo4j-csv" => Some(Self::Neo4jCsv),
            "open-cypher" => Some(Self::OpenCypher),
            "graphml" => Some(Self::Graphml),
            "csvw-exact" => Some(Self::CsvwExact),
            "csvw-terms" => Some(Self::CsvwTerms),
            "okf-terms" => Some(Self::OkfTerms),
            "obo-graphs" => Some(Self::OboGraphs),
            "skos" => Some(Self::Skos),
            "croissant-1.1" => Some(Self::Croissant11),
            "ro-crate-1.3" => Some(Self::RoCrate13),
            "datacite-4.6" => Some(Self::DataCite46),
            "dcat-3" => Some(Self::Dcat3),
            "dcat-rdf" => Some(Self::DcatRdf),
            "void" => Some(Self::Void),
            "frictionless-data-package-1" => Some(Self::FrictionlessDataPackage1),
            _ => None,
        }
    }
}

impl CliProjectionProfile {
    /// Convert to the library's closed profile enum.
    pub(crate) const fn to_profile(self) -> ProjectionProfile {
        match self {
            Self::LpgCsv => ProjectionProfile::LpgCsv,
            Self::Neo4jCsv => ProjectionProfile::Neo4jCsv,
            Self::OpenCypher => ProjectionProfile::OpenCypher,
            Self::Graphml => ProjectionProfile::Graphml,
            Self::CsvwExact => ProjectionProfile::CsvwExact,
            Self::CsvwTerms => ProjectionProfile::CsvwTerms,
            Self::OkfTerms => ProjectionProfile::OkfTerms,
            Self::OboGraphs => ProjectionProfile::OboGraphs,
            Self::Skos => ProjectionProfile::Skos,
            Self::Croissant11 => ProjectionProfile::Croissant11,
            Self::RoCrate13 => ProjectionProfile::RoCrate13,
            Self::DataCite46 => ProjectionProfile::DataCite46,
            Self::Dcat3 => ProjectionProfile::Dcat3,
            Self::DcatRdf => ProjectionProfile::DcatRdf,
            Self::Void => ProjectionProfile::Void,
            Self::FrictionlessDataPackage1 => ProjectionProfile::FrictionlessDataPackage1,
        }
    }
}

/// Bidirectional profiles accepted by `purrdf lift`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CliLiftProfile {
    /// Generic deterministic LPG CSV.
    LpgCsv,
    /// Neo4j Admin Import CSV.
    Neo4jCsv,
    /// Closed deterministic openCypher.
    OpenCypher,
    /// GraphML 1.0.
    Graphml,
    /// Exact lossless RDF 1.2 CSVW.
    CsvwExact,
    /// Croissant 1.1 research-object package.
    Croissant11,
    /// RO-Crate 1.3 research-object package.
    RoCrate13,
    /// DataCite Metadata Schema 4.6 package.
    DataCite46,
    /// DCAT 3 research-object package.
    Dcat3,
    /// Frictionless Data Package v1.
    FrictionlessDataPackage1,
}

impl ValueChoice for CliLiftProfile {
    const NAMES: &'static [&'static str] = &[
        "lpg-csv",
        "neo4j-csv",
        "open-cypher",
        "graphml",
        "csvw-exact",
        "croissant-1.1",
        "ro-crate-1.3",
        "datacite-4.6",
        "dcat-3",
        "frictionless-data-package-1",
    ];
    const DOCS: &'static [&'static str] = &[
        "Generic deterministic LPG CSV",
        "Neo4j Admin Import CSV",
        "Closed deterministic openCypher",
        "GraphML 1.0",
        "Exact lossless RDF 1.2 CSVW",
        "Croissant 1.1 research-object package",
        "RO-Crate 1.3 research-object package",
        "DataCite Metadata Schema 4.6 package",
        "DCAT 3 research-object package",
        "Frictionless Data Package v1",
    ];

    fn from_choice(raw: &str) -> Option<Self> {
        match raw {
            "lpg-csv" => Some(Self::LpgCsv),
            "neo4j-csv" => Some(Self::Neo4jCsv),
            "open-cypher" => Some(Self::OpenCypher),
            "graphml" => Some(Self::Graphml),
            "csvw-exact" => Some(Self::CsvwExact),
            "croissant-1.1" => Some(Self::Croissant11),
            "ro-crate-1.3" => Some(Self::RoCrate13),
            "datacite-4.6" => Some(Self::DataCite46),
            "dcat-3" => Some(Self::Dcat3),
            "frictionless-data-package-1" => Some(Self::FrictionlessDataPackage1),
            _ => None,
        }
    }
}

impl CliLiftProfile {
    /// Convert to the library's write/read profile enum.
    pub(crate) const fn to_profile(self) -> LiftProfile {
        match self {
            Self::LpgCsv => LiftProfile::LpgCsv,
            Self::Neo4jCsv => LiftProfile::Neo4jCsv,
            Self::OpenCypher => LiftProfile::OpenCypher,
            Self::Graphml => LiftProfile::Graphml,
            Self::CsvwExact => LiftProfile::CsvwExact,
            Self::Croissant11 => LiftProfile::Croissant11,
            Self::RoCrate13 => LiftProfile::RoCrate13,
            Self::DataCite46 => LiftProfile::DataCite46,
            Self::Dcat3 => LiftProfile::Dcat3,
            Self::FrictionlessDataPackage1 => LiftProfile::FrictionlessDataPackage1,
        }
    }
}

/// Native RDF output syntaxes accepted by `purrdf lift`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CliNativeRdfFormat {
    /// Turtle.
    Turtle,
    /// TriG.
    Trig,
    /// N-Triples.
    Ntriples,
    /// N-Quads.
    Nquads,
    /// RDF/XML.
    Rdfxml,
    /// TriX.
    Trix,
    /// HexTuples.
    Hextuples,
    /// JSON-LD.
    Jsonld,
    /// YAML-LD.
    Yamlld,
}

impl ValueChoice for CliNativeRdfFormat {
    const NAMES: &'static [&'static str] = &[
        "turtle",
        "trig",
        "ntriples",
        "nquads",
        "rdfxml",
        "trix",
        "hextuples",
        "jsonld",
        "yamlld",
    ];
    const DOCS: &'static [&'static str] = &[
        "Turtle",
        "TriG",
        "N-Triples",
        "N-Quads",
        "RDF/XML",
        "TriX",
        "HexTuples",
        "JSON-LD",
        "YAML-LD",
    ];

    fn from_choice(raw: &str) -> Option<Self> {
        match raw {
            "turtle" | "ttl" => Some(Self::Turtle),
            "trig" => Some(Self::Trig),
            "ntriples" | "nt" | "n-triples" => Some(Self::Ntriples),
            "nquads" | "nq" | "n-quads" => Some(Self::Nquads),
            "rdfxml" | "rdf" | "xml" => Some(Self::Rdfxml),
            "trix" => Some(Self::Trix),
            "hextuples" | "hext" => Some(Self::Hextuples),
            "jsonld" | "json-ld" => Some(Self::Jsonld),
            "yamlld" | "yaml-ld" => Some(Self::Yamlld),
            _ => None,
        }
    }
}

impl CliNativeRdfFormat {
    /// Convert to the native codec enum.
    pub(crate) const fn to_native(self) -> NativeRdfFormat {
        match self {
            Self::Turtle => NativeRdfFormat::Turtle,
            Self::Trig => NativeRdfFormat::TriG,
            Self::Ntriples => NativeRdfFormat::NTriples,
            Self::Nquads => NativeRdfFormat::NQuads,
            Self::Rdfxml => NativeRdfFormat::RdfXml,
            Self::Trix => NativeRdfFormat::TriX,
            Self::Hextuples => NativeRdfFormat::HexTuples,
            Self::Jsonld => NativeRdfFormat::JsonLd,
            Self::Yamlld => NativeRdfFormat::YamlLd,
        }
    }
}

/// How far `rules --check` takes a SPARQL 1.2 RL rule set: each level is one of the
/// specification's conformance questions and includes the ones before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CliSrlCheckLevel {
    /// The SPARQL 1.2 RL grammar, for the rule set and every document its imports read.
    Syntax,
    /// `syntax`, and every rule — imported ones included — is well formed.
    WellFormed,
    /// `well-formed`, and the combined rule set can be stratified.
    Stratified,
}

impl ValueChoice for CliSrlCheckLevel {
    const NAMES: &'static [&'static str] = &["syntax", "well-formed", "stratified"];
    const DOCS: &'static [&'static str] = &[
        "The SPARQL 1.2 RL grammar, for the rule set and every document its imports read",
        "`syntax`, and every rule — imported ones included — is well formed",
        "`well-formed`, and the combined rule set can be stratified",
    ];

    fn from_choice(raw: &str) -> Option<Self> {
        match raw {
            "syntax" => Some(Self::Syntax),
            "well-formed" => Some(Self::WellFormed),
            "stratified" => Some(Self::Stratified),
            _ => None,
        }
    }
}

/// Explicit selection of the SHACL rule query dataset.
#[derive(Clone, Copy, Debug)]
pub(crate) enum CliRuleDatasetLaw {
    /// Preserve the compatibility dataset.
    Legacy,
    /// Make the original base graph available as `urn:graph:base`.
    Shacl12Ed20261123,
}

impl ValueChoice for CliRuleDatasetLaw {
    const NAMES: &'static [&'static str] = &["legacy", "shacl12-ed-2026-11-23"];
    const DOCS: &'static [&'static str] = &[
        "Preserve the compatibility dataset",
        "Make the original base graph available as `urn:graph:base`",
    ];

    fn from_choice(raw: &str) -> Option<Self> {
        match raw {
            "legacy" => Some(Self::Legacy),
            "shacl12-ed-2026-11-23" => Some(Self::Shacl12Ed20261123),
            _ => None,
        }
    }
}

impl CliRuleDatasetLaw {
    pub(crate) const fn law(self) -> purrdf::shapes::RuleDatasetLaw {
        match self {
            Self::Legacy => purrdf::shapes::RuleDatasetLaw::Legacy,
            Self::Shacl12Ed20261123 => purrdf::shapes::RuleDatasetLaw::Shacl12Ed20261123,
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct CliSrlDraft(pub(crate) purrdf::shapes::srl::Draft);

impl ValueChoice for CliSrlDraft {
    const NAMES: &'static [&'static str] = &["2026-12-22", "2026-09-19"];
    const DOCS: &'static [&'static str] = &[
        "Use GROUND, grouping and localized blank nodes",
        "Use the historical DATA qualifier",
    ];

    fn from_choice(raw: &str) -> Option<Self> {
        use purrdf::shapes::srl::Draft;
        match raw {
            "2026-12-22" => Some(Self(Draft::December2026)),
            "2026-09-19" => Some(Self(Draft::September2026)),
            _ => None,
        }
    }
}

impl CliSrlCheckLevel {
    /// The engine's level.
    pub(crate) const fn level(self) -> purrdf::shapes::srl::CheckLevel {
        match self {
            Self::Syntax => purrdf::shapes::srl::CheckLevel::Syntax,
            Self::WellFormed => purrdf::shapes::srl::CheckLevel::WellFormed,
            Self::Stratified => purrdf::shapes::srl::CheckLevel::Stratified,
        }
    }
}

/// The input/output format choices `--from`/`--to` accept: the nine native RDF
/// syntaxes plus the native `pack` container.
///
/// Each variant's canonical value is the one `--help` lists; the short
/// extension/id spellings the native codec [`classify`](purrdf_rdf::classify)
/// accepts (e.g. `ttl`, `nt`, `nq`) are registered as hidden aliases so the same
/// name works on the command line and in a filename.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CliRdfFormat {
    /// Turtle.
    Turtle,
    /// TriG.
    Trig,
    /// N-Triples.
    Ntriples,
    /// N-Quads.
    Nquads,
    /// RDF/XML.
    Rdfxml,
    /// TriX.
    Trix,
    /// HexTuples.
    Hextuples,
    /// JSON-LD.
    Jsonld,
    /// YAML-LD.
    Yamlld,
    /// The native PurRDF pack container.
    Pack,
    /// Read GTS v1 or v2. With convert, write one committed GTS v2 segment.
    Gts,
}

impl ValueChoice for CliRdfFormat {
    const NAMES: &'static [&'static str] = &[
        "turtle",
        "trig",
        "ntriples",
        "nquads",
        "rdfxml",
        "trix",
        "hextuples",
        "jsonld",
        "yamlld",
        "pack",
        "gts",
    ];
    const DOCS: &'static [&'static str] = &[
        "Turtle",
        "TriG",
        "N-Triples",
        "N-Quads",
        "RDF/XML",
        "TriX",
        "HexTuples",
        "JSON-LD",
        "YAML-LD",
        "The native PurRDF pack container",
        "Read GTS v1 or v2. With convert, write one committed GTS v2 segment",
    ];

    fn from_choice(raw: &str) -> Option<Self> {
        match raw {
            "turtle" | "ttl" => Some(Self::Turtle),
            "trig" => Some(Self::Trig),
            "ntriples" | "nt" | "n-triples" => Some(Self::Ntriples),
            "nquads" | "nq" | "n-quads" => Some(Self::Nquads),
            "rdfxml" | "rdf" | "xml" => Some(Self::Rdfxml),
            "trix" => Some(Self::Trix),
            "hextuples" | "hext" => Some(Self::Hextuples),
            "jsonld" | "json-ld" => Some(Self::Jsonld),
            "yamlld" | "yaml-ld" => Some(Self::Yamlld),
            "pack" => Some(Self::Pack),
            "gts" => Some(Self::Gts),
            _ => None,
        }
    }
}

impl CliRdfFormat {
    /// Resolve this explicit choice to the pipeline's [`SourceFormat`].
    pub(crate) fn to_source_format(self) -> SourceFormat {
        use purrdf_rdf::NativeRdfFormat as N;
        use purrdf_rdf::SourceFormat as S;
        match self {
            Self::Turtle => S::Native(N::Turtle),
            Self::Trig => S::Native(N::TriG),
            Self::Ntriples => S::Native(N::NTriples),
            Self::Nquads => S::Native(N::NQuads),
            Self::Rdfxml => S::Native(N::RdfXml),
            Self::Trix => S::Native(N::TriX),
            Self::Hextuples => S::Native(N::HexTuples),
            Self::Jsonld => S::Native(N::JsonLd),
            Self::Yamlld => S::Native(N::YamlLd),
            Self::Pack => S::Pack,
            Self::Gts => S::Gts,
        }
    }
}

/// The `--transport` choices: how a gzip/zstd wrapper around an input is handled.
///
/// A transport encoding is not a format — `data.nt.gz` is an N-Triples document that
/// arrived gzipped — so it is decided by its own flag rather than by `--from`. `auto` is
/// the default and the only value most callers ever need; the three explicit values
/// exist so an operator can OVERRIDE the sniff rather than argue with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum CliTransport {
    /// Sniff the leading bytes (gzip `1f 8b`, zstd `28 b5 2f fd`), then the filename
    /// suffix, and decode whatever is found.
    #[default]
    Auto,
    /// Read the bytes verbatim; do not decode even a stream that sniffs as wrapped.
    None,
    /// Decode as gzip. A stream that is not gzip hard-fails.
    Gzip,
    /// Decode as zstd. A stream that is not zstd hard-fails.
    Zstd,
}

impl ValueChoice for CliTransport {
    const NAMES: &'static [&'static str] = &["auto", "none", "gzip", "zstd"];
    const DOCS: &'static [&'static str] = &[
        "Sniff the leading bytes (gzip `1f 8b`, zstd `28 b5 2f fd`), then the filename suffix, and decode whatever is found",
        "Read the bytes verbatim; do not decode even a stream that sniffs as wrapped",
        "Decode as gzip. A stream that is not gzip hard-fails",
        "Decode as zstd. A stream that is not zstd hard-fails",
    ];

    fn from_choice(raw: &str) -> Option<Self> {
        match raw {
            "auto" => Some(Self::Auto),
            "none" => Some(Self::None),
            "gzip" | "gz" => Some(Self::Gzip),
            "zstd" | "zst" => Some(Self::Zstd),
            _ => None,
        }
    }
}

impl CliTransport {
    /// The pipeline policy this choice names.
    pub(crate) fn to_policy(self) -> TransportPolicy {
        match self {
            Self::Auto => TransportPolicy::Detect,
            Self::None => TransportPolicy::Verbatim,
            Self::Gzip => TransportPolicy::Forced(TransportEncoding::Gzip),
            Self::Zstd => TransportPolicy::Forced(TransportEncoding::Zstd),
        }
    }
}

/// The `--results-format` choices the `query` subcommand accepts: a SUPERSET of the
/// four W3C SPARQL-results serializations (for SELECT solutions / ASK booleans) and
/// the nine native RDF syntaxes (for CONSTRUCT / DESCRIBE graphs).
///
/// The result SHAPE selects which half is legal: a SELECT/ASK result serializes
/// through a SPARQL-results format, a CONSTRUCT/DESCRIBE graph through an RDF syntax.
/// A shape/format-kind mismatch (e.g. a graph with `csv`, or solutions with
/// `turtle`) is a hard error at emit time. [`Self::to_results_format`] and
/// [`Self::to_rdf_format`] project a choice into whichever half it names.
///
/// A results format is read by [`SparqlResultsFormat::from_name`], the one reading every
/// host shares, so `--results-format` accepts exactly the names the C ABI, the wasm
/// package and the Python binding accept (a media type, `srj`, any ASCII case); every
/// other name is read as an RDF syntax. See [`QueryFormatParser`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum QueryFormat {
    /// A SPARQL-results serialization (SELECT solutions / ASK boolean).
    Results(SparqlResultsFormat),
    /// A native RDF syntax (CONSTRUCT / DESCRIBE graph).
    Rdf(QueryRdfFormat),
}

/// The RDF-syntax half of [`QueryFormat`]: the nine native syntaxes a CONSTRUCT or
/// DESCRIBE graph serializes to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum QueryRdfFormat {
    /// Turtle.
    Turtle,
    /// TriG.
    Trig,
    /// N-Triples.
    Ntriples,
    /// N-Quads.
    Nquads,
    /// RDF/XML. (`xml` names the SPARQL-results format, so RDF/XML aliases `rdf`.)
    Rdfxml,
    /// TriX.
    Trix,
    /// HexTuples.
    Hextuples,
    /// JSON-LD.
    Jsonld,
    /// YAML-LD.
    Yamlld,
}

impl ValueChoice for QueryRdfFormat {
    const NAMES: &'static [&'static str] = &[
        "turtle",
        "trig",
        "ntriples",
        "nquads",
        "rdfxml",
        "trix",
        "hextuples",
        "jsonld",
        "yamlld",
    ];
    const DOCS: &'static [&'static str] = &[
        "Turtle",
        "TriG",
        "N-Triples",
        "N-Quads",
        "RDF/XML. (`xml` names the SPARQL-results format, so RDF/XML aliases `rdf`.)",
        "TriX",
        "HexTuples",
        "JSON-LD",
        "YAML-LD",
    ];

    fn from_choice(raw: &str) -> Option<Self> {
        match raw {
            "turtle" | "ttl" => Some(Self::Turtle),
            "trig" => Some(Self::Trig),
            "ntriples" | "nt" | "n-triples" => Some(Self::Ntriples),
            "nquads" | "nq" | "n-quads" => Some(Self::Nquads),
            "rdfxml" | "rdf" => Some(Self::Rdfxml),
            "trix" => Some(Self::Trix),
            "hextuples" | "hext" => Some(Self::Hextuples),
            "jsonld" | "json-ld" => Some(Self::Jsonld),
            "yamlld" | "yaml-ld" => Some(Self::Yamlld),
            _ => None,
        }
    }
}

impl QueryFormat {
    /// `json`, the choice an omitted `--results-format` stands for.
    pub(crate) const DEFAULT: Self = Self::Results(SparqlResultsFormat::Json);

    /// The [`SparqlResultsFormat`] this choice names, or `None` when it names an
    /// RDF syntax (a graph target).
    pub(crate) const fn to_results_format(self) -> Option<SparqlResultsFormat> {
        match self {
            Self::Results(format) => Some(format),
            Self::Rdf(_) => None,
        }
    }

    /// The [`NativeRdfFormat`] this choice names, or `None` when it names a
    /// SPARQL-results format (a solutions/boolean target).
    pub(crate) const fn to_rdf_format(self) -> Option<NativeRdfFormat> {
        use NativeRdfFormat as N;
        let Self::Rdf(format) = self else {
            return None;
        };
        Some(match format {
            QueryRdfFormat::Turtle => N::Turtle,
            QueryRdfFormat::Trig => N::TriG,
            QueryRdfFormat::Ntriples => N::NTriples,
            QueryRdfFormat::Nquads => N::NQuads,
            QueryRdfFormat::Rdfxml => N::RdfXml,
            QueryRdfFormat::Trix => N::TriX,
            QueryRdfFormat::Hextuples => N::HexTuples,
            QueryRdfFormat::Jsonld => N::JsonLd,
            QueryRdfFormat::Yamlld => N::YamlLd,
        })
    }

    /// The canonical CLI token that names this choice (for diagnostics).
    pub(crate) const fn token(self) -> &'static str {
        match self {
            Self::Results(format) => format.token(),
            Self::Rdf(QueryRdfFormat::Turtle) => "turtle",
            Self::Rdf(QueryRdfFormat::Trig) => "trig",
            Self::Rdf(QueryRdfFormat::Ntriples) => "ntriples",
            Self::Rdf(QueryRdfFormat::Nquads) => "nquads",
            Self::Rdf(QueryRdfFormat::Rdfxml) => "rdfxml",
            Self::Rdf(QueryRdfFormat::Trix) => "trix",
            Self::Rdf(QueryRdfFormat::Hextuples) => "hextuples",
            Self::Rdf(QueryRdfFormat::Jsonld) => "jsonld",
            Self::Rdf(QueryRdfFormat::Yamlld) => "yamlld",
        }
    }
}

/// `--results-format`'s value parser: a SPARQL-results name through
/// [`SparqlResultsFormat::from_name`], otherwise an RDF syntax through
/// [`QueryRdfFormat`]'s names and aliases.
///
/// The possible values `--help` lists and a refusal names are the four results
/// tokens followed by the nine RDF syntaxes.
pub(crate) fn parse_query_format(text: &str) -> Result<QueryFormat, String> {
    if let Some(format) = SparqlResultsFormat::from_name(text) {
        return Ok(QueryFormat::Results(format));
    }
    if let Some(format) = <QueryRdfFormat as ValueChoice>::from_choice(text) {
        return Ok(QueryFormat::Rdf(format));
    }
    let names: Vec<&str> = SparqlResultsFormat::ALL
        .into_iter()
        .map(SparqlResultsFormat::token)
        .chain(<QueryRdfFormat as ValueChoice>::NAMES.iter().copied())
        .collect();
    Err(format!("[possible values: {}]", names.join(", ")))
}

/// The `--results-format` names: the SPARQL-results tokens, then the RDF syntax names.
pub(crate) fn query_format_names() -> Vec<(&'static str, &'static str)> {
    let rdf = <QueryRdfFormat as ValueChoice>::NAMES
        .iter()
        .enumerate()
        .map(|(index, name)| {
            let doc = <QueryRdfFormat as ValueChoice>::DOCS
                .get(index)
                .copied()
                .unwrap_or("");
            (*name, doc)
        });
    SparqlResultsFormat::ALL
        .into_iter()
        .map(|format| (format.token(), ""))
        .chain(rdf)
        .collect()
}

/// `--xpath-regex`'s value parser: a dated XPath pattern law, named exactly by its stable
/// [`Profile::name`] and decoded through [`Profile::from_name`].
///
/// The accepted names `--help` lists and a refusal names are read off [`Profile::ALL`],
/// so they cannot drift from the laws the library defines. Matching is exact, as
/// `from_name` is: a different case, an abbreviation or an undated alias is a usage error
/// (exit 2), never a guess at which edition was meant.
pub(crate) fn parse_xpath_regex(text: &str) -> Result<Profile, String> {
    Profile::from_name(text).ok_or_else(|| {
        let names: Vec<&str> = Profile::ALL.into_iter().map(Profile::name).collect();
        format!("[possible values: {}]", names.join(", "))
    })
}

/// The dated XPath pattern law names `--xpath-regex` accepts.
pub(crate) fn xpath_regex_names() -> Vec<(&'static str, &'static str)> {
    Profile::ALL
        .into_iter()
        .map(|profile| (profile.name(), ""))
        .collect()
}

/// The entailment-regime choices `--regime` accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CliRegime {
    /// Simple entailment (a faithful copy of the source).
    Simple,
    /// RDF entailment.
    Rdf,
    /// RDFS entailment.
    Rdfs,
    /// OWL 2 RL entailment.
    OwlRl,
    /// OWL Direct (DL) entailment via the tableau. A document pipeline has no
    /// query to direct it, so it runs the query-independent augmentation.
    OwlDirect,
    /// RIF-Core entailment under the rule set `--rules` names.
    Rif,
    /// Datatype (D) entailment — Simple plus OWL 2 Profiles §4.3 Table 8.
    D,
}

impl ValueChoice for CliRegime {
    const NAMES: &'static [&'static str] =
        &["simple", "rdf", "rdfs", "owl-rl", "owl-direct", "rif", "d"];
    const DOCS: &'static [&'static str] = &[
        "Simple entailment (a faithful copy of the source)",
        "RDF entailment",
        "RDFS entailment",
        "OWL 2 RL entailment",
        "OWL Direct (DL) entailment via the tableau. A document pipeline has no query to direct it, so it runs the query-independent augmentation",
        "RIF-Core entailment under the rule set `--rules` names",
        "Datatype (D) entailment — Simple plus OWL 2 Profiles §4.3 Table 8",
    ];

    fn from_choice(raw: &str) -> Option<Self> {
        match raw {
            "simple" => Some(Self::Simple),
            "rdf" => Some(Self::Rdf),
            "rdfs" => Some(Self::Rdfs),
            "owl-rl" => Some(Self::OwlRl),
            "owl-direct" => Some(Self::OwlDirect),
            "rif" => Some(Self::Rif),
            "d" => Some(Self::D),
            _ => None,
        }
    }
}

impl CliRegime {
    /// The library [`Regime`] this choice maps to.
    pub(crate) fn to_native(self) -> Regime {
        match self {
            Self::Simple => Regime::Simple,
            Self::Rdf => Regime::Rdf,
            Self::Rdfs => Regime::Rdfs,
            Self::OwlRl => Regime::OwlRl,
            Self::OwlDirect => Regime::OwlDirect,
            Self::Rif => Regime::Rif,
            Self::D => Regime::D,
        }
    }
}

impl Cli {
    /// Known input, import, artifact and report paths, before any canonical operation starts.
    pub(crate) fn canonical_paths(&self) -> Vec<PathBuf> {
        let mut paths = Vec::new();
        paths.extend(self.jsonld_options.iter().cloned());
        paths.extend(self.geo_profile.iter().cloned());
        if let Some(Some(path)) = &self.loss_ledger {
            paths.push(path.clone());
        }
        match &self.cmd {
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
                paths.extend([request, input, output].into_iter().map(PathBuf::from));
            }
            Command::DocumentFrame(DocumentFrameArgs {
                request,
                input,
                frame,
                output,
            }) => {
                paths.extend(
                    [request, input, frame, output]
                        .into_iter()
                        .map(PathBuf::from),
                );
            }
            Command::YamlSource { command } => paths.extend(command.paths()),
            Command::Glob(GlobArgs { pattern, .. }) => {
                paths.push(PathBuf::from(pattern));
            }
            Command::Geo(GeoArgs { input, output, .. }) => {
                paths.push(PathBuf::from(input));
                paths.push(PathBuf::from(output));
            }
            Command::Convert(ConvertArgs {
                yamlld_input_options,
                inputs,
                rules,
                report,
                imports,
                input,
                output,
                import_yamlld_input_options,
                ..
            }) => {
                for mapping in import_yamlld_input_options {
                    if let Some((_, path)) = mapping.split_once('=') {
                        paths.push(PathBuf::from(path));
                    }
                }
                paths.extend(yamlld_input_options.iter().cloned());
                paths.extend(inputs.iter().map(PathBuf::from));
                if let Some(path) = rules {
                    paths.push(path.clone());
                }
                if let Some(Some(path)) = report {
                    paths.push(path.clone());
                }
                for pair in imports {
                    if let Some((_, path)) = pair.split_once('=') {
                        paths.push(PathBuf::from(path));
                    }
                }
                paths.push(PathBuf::from(input));
                paths.push(PathBuf::from(output));
            }
            Command::Query(QueryArgs {
                data,
                yamlld_input_options,
                rules,
                report,
                imports,
                query,
                import_yamlld_input_options,
                ..
            }) => {
                for mapping in import_yamlld_input_options {
                    if let Some((_, path)) = mapping.split_once('=') {
                        paths.push(PathBuf::from(path));
                    }
                }
                paths.push(PathBuf::from(data));
                paths.extend(yamlld_input_options.iter().cloned());
                if let Some(path) = rules {
                    paths.push(path.clone());
                }
                if let Some(Some(path)) = report {
                    paths.push(path.clone());
                }
                for pair in imports {
                    if let Some((_, path)) = pair.split_once('=') {
                        paths.push(PathBuf::from(path));
                    }
                }
                if let Some(path) = query.strip_prefix('@') {
                    paths.push(PathBuf::from(path));
                }
            }
            Command::Update(UpdateArgs {
                data,
                output,
                update,
                yamlld_input_options,
                ..
            }) => {
                paths.push(PathBuf::from(data));
                paths.push(PathBuf::from(output));
                paths.extend(yamlld_input_options.iter().cloned());
                if let Some(path) = update.strip_prefix('@') {
                    paths.push(PathBuf::from(path));
                }
            }
            Command::Reason(ReasonArgs {
                yamlld_input_options,
                rules,
                report,
                imports,
                input,
                output,
                import_yamlld_input_options,
                ..
            }) => {
                for mapping in import_yamlld_input_options {
                    if let Some((_, path)) = mapping.split_once('=') {
                        paths.push(PathBuf::from(path));
                    }
                }
                paths.extend(yamlld_input_options.iter().cloned());
                if let Some(path) = rules {
                    paths.push(path.clone());
                }
                if let Some(Some(path)) = report {
                    paths.push(path.clone());
                }
                for pair in imports {
                    if let Some((_, path)) = pair.split_once('=') {
                        paths.push(PathBuf::from(path));
                    }
                }
                paths.push(PathBuf::from(input));
                paths.push(PathBuf::from(output));
            }
            Command::Entails {
                premise,
                conclusion,
                pattern,
                imports,
                report,
                output,
                yamlld_input_options,
                conclusion_yamlld_input_options,
                import_yamlld_input_options,
                ..
            } => {
                for mapping in import_yamlld_input_options {
                    if let Some((_, path)) = mapping.split_once('=') {
                        paths.push(PathBuf::from(path));
                    }
                }
                paths.extend(yamlld_input_options.iter().cloned());
                paths.extend(conclusion_yamlld_input_options.iter().cloned());
                paths.push(PathBuf::from(premise));
                if let Some(path) = conclusion {
                    paths.push(PathBuf::from(path));
                }
                if let Some(path) = pattern {
                    paths.push(PathBuf::from(path));
                }
                for pair in imports {
                    if let Some((_, path)) = pair.split_once('=') {
                        paths.push(PathBuf::from(path));
                    }
                }
                if let Some(Some(path)) = report {
                    paths.push(path.clone());
                }
                paths.push(PathBuf::from(output));
            }
            Command::Consistency(ConsistencyArgs {
                yamlld_input_options,
                check_proof,
                imports,
                input,
                import_yamlld_input_options,
                ..
            }) => {
                for mapping in import_yamlld_input_options {
                    if let Some((_, path)) = mapping.split_once('=') {
                        paths.push(PathBuf::from(path));
                    }
                }
                paths.extend(yamlld_input_options.iter().cloned());
                if let Some(path) = check_proof {
                    paths.push(path.clone());
                }
                for pair in imports {
                    if let Some((_, path)) = pair.split_once('=') {
                        paths.push(PathBuf::from(path));
                    }
                }
                paths.push(PathBuf::from(input));
            }
            Command::Project(ProjectArgs {
                yamlld_input_options,
                config,
                assets,
                input,
                output,
                ..
            }) => {
                paths.extend(yamlld_input_options.iter().cloned());
                paths.push(PathBuf::from(config));
                if let Some(path) = assets {
                    paths.push(PathBuf::from(path));
                }
                paths.push(PathBuf::from(input));
                paths.push(PathBuf::from(output));
            }
            Command::Lift(LiftArgs {
                config,
                input,
                output,
                ..
            }) => {
                paths.push(PathBuf::from(config));
                paths.push(PathBuf::from(input));
                paths.push(PathBuf::from(output));
            }
            Command::Serve(args) => {
                paths.push(PathBuf::from(&args.archive));
                paths.push(PathBuf::from(&args.policy));
            }
            Command::SnapshotQuery(query) => paths.push(PathBuf::from(&query.request)),
            Command::Validate(ValidateArgs {
                yamlld_input_options,
                shapes_yamlld_input_options,
                shapes,
                shapes_product,
                import,
                changes,
                changes_removed,
                input,
                output,
                import_yamlld_input_options,
                changes_yamlld_input_options,
                changes_removed_yamlld_input_options,
                ..
            }) => {
                paths.extend(changes_yamlld_input_options.iter().cloned());
                paths.extend(changes_removed_yamlld_input_options.iter().cloned());
                for mapping in import_yamlld_input_options {
                    if let Some((_, path)) = mapping.split_once('=') {
                        paths.push(PathBuf::from(path));
                    }
                }
                paths.extend(yamlld_input_options.iter().cloned());
                paths.extend(shapes_yamlld_input_options.iter().cloned());
                if let Some(path) = shapes {
                    paths.push(PathBuf::from(path));
                }
                if let Some(path) = shapes_product {
                    paths.push(PathBuf::from(path));
                }
                for pair in import {
                    if let Some((_, path)) = pair.split_once('=') {
                        paths.push(PathBuf::from(path));
                    }
                }
                if let Some(path) = changes {
                    paths.push(PathBuf::from(path));
                }
                if let Some(path) = changes_removed {
                    paths.push(PathBuf::from(path));
                }
                paths.push(PathBuf::from(input));
                paths.push(PathBuf::from(output));
            }
            Command::Shex(ShexArgs {
                schema,
                imports,
                data,
                output,
                yamlld_input_options,
                ..
            }) => {
                paths.extend(yamlld_input_options.iter().cloned());
                paths.push(PathBuf::from(schema));
                for pair in imports {
                    if let Some((_, path)) = pair.split_once('=') {
                        paths.push(PathBuf::from(path));
                    }
                }
                paths.push(PathBuf::from(data));
                paths.push(PathBuf::from(output));
            }
            Command::Describe(DescribeArgs {
                input,
                output,
                yamlld_input_options,
                ..
            }) => {
                paths.extend(yamlld_input_options.iter().cloned());
                paths.push(PathBuf::from(input));
                paths.push(PathBuf::from(output));
            }
            Command::Rules(RulesArgs {
                shapes,
                srl,
                import,
                explain,
                input,
                output,
                yamlld_input_options,
                shapes_yamlld_input_options,
                import_yamlld_input_options,
                ..
            }) => {
                for mapping in import_yamlld_input_options {
                    if let Some((_, path)) = mapping.split_once('=') {
                        paths.push(PathBuf::from(path));
                    }
                }
                paths.extend(yamlld_input_options.iter().cloned());
                paths.extend(shapes_yamlld_input_options.iter().cloned());
                if let Some(path) = shapes {
                    paths.push(PathBuf::from(path));
                }
                if let Some(path) = srl {
                    paths.push(PathBuf::from(path));
                }
                for pair in import {
                    if let Some((_, path)) = pair.split_once('=') {
                        paths.push(PathBuf::from(path));
                    }
                }
                if let Some(Some(path)) = explain {
                    paths.push(path.clone());
                }
                paths.push(PathBuf::from(input));
                paths.push(PathBuf::from(output));
            }
            Command::NodeExpr(NodeExprArgs {
                shapes,
                import,
                expr_turtle_file,
                input,
                output,
                yamlld_input_options,
                shapes_yamlld_input_options,
                import_yamlld_input_options,
                ..
            }) => {
                for mapping in import_yamlld_input_options {
                    if let Some((_, path)) = mapping.split_once('=') {
                        paths.push(PathBuf::from(path));
                    }
                }
                paths.extend(yamlld_input_options.iter().cloned());
                paths.extend(shapes_yamlld_input_options.iter().cloned());
                paths.push(PathBuf::from(shapes));
                for pair in import {
                    if let Some((_, path)) = pair.split_once('=') {
                        paths.push(PathBuf::from(path));
                    }
                }
                if let Some(path) = expr_turtle_file {
                    paths.push(PathBuf::from(path));
                }
                paths.push(PathBuf::from(input));
                paths.push(PathBuf::from(output));
            }
            Command::Pack { command } => match command {
                PackCommand::Verify { input, .. } => {
                    paths.push(PathBuf::from(input));
                }
            },
            Command::Shacl { command } => match command {
                ShaclCommand::Pack {
                    shapes,
                    import,
                    out,
                    yamlld_input_options,
                    import_yamlld_input_options,
                    ..
                } => {
                    for mapping in import_yamlld_input_options {
                        if let Some((_, path)) = mapping.split_once('=') {
                            paths.push(PathBuf::from(path));
                        }
                    }
                    paths.extend(yamlld_input_options.iter().cloned());
                    paths.push(PathBuf::from(shapes));
                    for pair in import {
                        if let Some((_, path)) = pair.split_once('=') {
                            paths.push(PathBuf::from(path));
                        }
                    }
                    paths.push(PathBuf::from(out));
                }
                ShaclCommand::Verify { input, .. } => {
                    paths.push(PathBuf::from(input));
                }
                ShaclCommand::Explain { input, .. } => {
                    paths.push(PathBuf::from(input));
                }
                ShaclCommand::Diff { a, b, .. } => {
                    paths.push(PathBuf::from(a));
                    paths.push(PathBuf::from(b));
                }
            },
            Command::Shapes { command } => match command {
                ShapesCommand::Lint {
                    import,
                    input,
                    output,
                    yamlld_input_options,
                    import_yamlld_input_options,
                    ..
                } => {
                    for mapping in import_yamlld_input_options {
                        if let Some((_, path)) = mapping.split_once('=') {
                            paths.push(PathBuf::from(path));
                        }
                    }
                    paths.extend(yamlld_input_options.iter().cloned());
                    for pair in import {
                        if let Some((_, path)) = pair.split_once('=') {
                            paths.push(PathBuf::from(path));
                        }
                    }
                    paths.push(PathBuf::from(input));
                    paths.push(PathBuf::from(output));
                }
            },
            Command::GlobRdf(args) => {
                paths.push(PathBuf::from(&args.plan));
                paths.push(PathBuf::from(&args.input));
            }
            Command::GlobFilesRdf(args) => {
                paths.push(PathBuf::from(&args.plan));
                paths.push(args.directory.clone());
            }
            Command::GlobDescriptionRdf(args) => paths.push(PathBuf::from(&args.plan)),
            Command::Shape(args) => paths.push(PathBuf::from(&args.input)),
            Command::GlobSet(GlobSetArgs { .. }) | Command::Fingerprint(FingerprintArgs { .. }) => {
            }
            Command::WordId { command } => command.paths(&mut paths),
        }
        paths
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_requested_document_flag_is_refused_and_absent_ones_pass() {
        let refuse = |ledger: &LedgerTarget, jsonld: Option<&JsonLdSerializeOptions>| {
            refuse_document_flags(ledger, jsonld, "no ledger here", "no JSON-LD here")
                .map_err(|error| error.to_string())
        };
        assert_eq!(refuse(&LedgerTarget::Silent, None), Ok(()));
        assert_eq!(
            refuse(&LedgerTarget::Stderr, None),
            Err("no ledger here".to_owned())
        );
        let options = JsonLdSerializeOptions::expanded();
        assert_eq!(
            refuse(&LedgerTarget::Silent, Some(&options)),
            Err("no JSON-LD here".to_owned())
        );
    }
}
