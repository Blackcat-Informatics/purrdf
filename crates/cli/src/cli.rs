// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The clap command tree: the `purrdf` binary's argument model.
//!
//! One pipeline of subcommands ([`Command`]), with global document, geographic and
//! explicit canonical-search policy/receipt flags. The format / regime / results-format
//! choices are modeled as
//! [`clap::ValueEnum`] wrappers so `--help` enumerates the legal values and clap
//! validates them at parse time, and each wrapper carries a total conversion into
//! its library counterpart.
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
//! [`query`](crate::query), rather than as a bare clap conflict.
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

use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};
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
/// is a clap usage error naming the fix, instead of a codec diagnostic surfacing much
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
#[derive(Parser, Debug)]
#[command(
    name = "purrdf",
    version,
    about = "PurRDF: convert, query, update, reason, decide entailment, decide consistency, \
             validate with SHACL or ShEx, describe a resource, project, and lift RDF 1.2 data",
    propagate_version = true
)]
pub(crate) struct Cli {
    /// The subcommand to run.
    #[command(subcommand)]
    pub(crate) cmd: Command,
    /// Exact canonical search policy (a bound on the labelling engine's work): unlimited or canonical unsigned decimal u64, with no default.
    #[arg(long, global = true, requires = "canonicalization_receipts")]
    pub(crate) canonical_search: Option<String>,
    /// Required canonical-search evidence destination; '-' writes stderr.
    #[arg(
        long,
        global = true,
        requires = "canonical_search",
        value_name = "DEST"
    )]
    pub(crate) canonicalization_receipts: Option<PathBuf>,
    /// Bound GTS input and transport expansion before parsing either generation.
    #[arg(long, global = true)]
    pub(crate) gts_safe_read: bool,
    /// Override a bounded GTS read ceiling as `RESOURCE=MAX`. Repeat for
    /// multiple resources; supplying any override selects bounded reading.
    /// `encoded-input-bytes`, `items`, and `total-decoded-bytes` apply to both
    /// generations. `rows` also applies to authenticated generation 2 reads;
    /// other overrides are for generation 1.
    /// Resources are `encoded-input-bytes`, `items`, `encoded-frame-bytes`,
    /// `decoded-frame-bytes`, `decoded-blob-bytes`, `total-decoded-bytes`,
    /// `terms`, `rows`, `metadata-entries`, `diagnostics`, and `work`.
    #[arg(long, global = true, value_name = "RESOURCE=MAX")]
    pub(crate) gts_read_limit: Vec<String>,
    /// Caller-pinned GTS key as `KEY_ID_HEX:ALGORITHM:PUBLIC_KEY_HEX`.
    /// Repeat for key rotation. `ALGORITHM` is `ed25519` or `composite`.
    #[arg(
        long,
        global = true,
        value_name = "KEY_ID_HEX:ALGORITHM:PUBLIC_KEY_HEX"
    )]
    pub(crate) gts_trusted_key: Vec<String>,
    /// Exact expected final GTS chain head as canonical lowercase hex.
    /// Authenticated generation 1 accepts exactly one visible segment.
    #[arg(long, global = true)]
    pub(crate) gts_expected_head: Option<String>,
    /// Authenticated GTS signature law. The supported V1 value is `v1-all-trusted`.
    #[arg(long, global = true, value_name = "POLICY")]
    pub(crate) gts_signature_policy: Option<String>,
    /// Write authenticated GTS evidence as one JSON record to standard error.
    #[arg(long, global = true)]
    pub(crate) gts_authentication_evidence: bool,

    /// Surface the conversion/projection loss ledger: bare writes it to stderr,
    /// `--loss-ledger=PATH` writes it to PATH.
    //
    // `Option<Option<PathBuf>>` is clap's idiom for an optional-value flag (the
    // three states are: absent / present-bare / present-with-value); it is the
    // only place this shape appears — `Cli::ledger_target` projects it into the
    // self-documenting `LedgerTarget` the pipeline actually threads.
    #[allow(clippy::option_option)]
    #[arg(
        long,
        global = true,
        value_name = "PATH",
        num_args = 0..=1,
        require_equals = true
    )]
    pub(crate) loss_ledger: Option<Option<PathBuf>>,

    /// Versioned JSON options document for configured JSON-LD/YAML-LD output.
    /// The selected output must be JSON-LD or YAML-LD; otherwise the option is
    /// rejected instead of ignored.
    #[arg(long, global = true, value_name = "PATH")]
    pub(crate) jsonld_options: Option<PathBuf>,
    /// Strict version-one geographic profile for geo, query, and update.
    /// Omitting it selects the declared standard `CRS84` profile.
    #[arg(long, global = true, value_name = "PATH")]
    pub(crate) geo_profile: Option<PathBuf>,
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
/// a JSON-LD/YAML-LD serializer. clap accepts both on every subcommand, so on a command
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
        reason = "clap's encoding of an optional-value flag; this is the one place it is decoded"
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
#[derive(clap::ValueEnum, Debug, Clone, Copy)]
pub(crate) enum GlobMode {
    Text,
    Path,
}

/// Explicit lexical input selection for the compiled glob command.
#[derive(clap::ValueEnum, Debug, Clone, Copy)]
pub(crate) enum GlobSurface {
    Literal,
    Iri,
    IriScheme,
    IriAuthority,
    IriPath,
    IriQuery,
    IriFragment,
}

/// Execute an RDF-authored ordered plan against one original RDF object.
#[derive(clap::Args, Debug)]
pub(crate) struct GlobRdfArgs {
    /// Source-backed RDF plan document.
    pub plan: String,
    /// RDF input document containing the selected object.
    pub input: String,
    #[command(flatten)]
    pub options: GlobPlanOptions,
    /// Absolute IRI of the subject selecting the original input object.
    #[arg(long)]
    pub input_subject: String,
    /// Absolute IRI of the predicate selecting the original input object.
    #[arg(long)]
    pub input_predicate: String,
}

/// Execute a path-mode RDF plan against a contained directory tree.
#[derive(clap::Args, Debug)]
pub(crate) struct GlobFilesRdfArgs {
    /// Source-backed RDF plan document.
    pub plan: String,
    /// Directory to enumerate without following symbolic links.
    pub directory: PathBuf,
    #[command(flatten)]
    pub options: GlobPlanOptions,
    /// Caller-owned absolute IRI identifying the directory.
    #[arg(long)]
    pub directory_iri: String,
    /// Caller-owned predicate linking the evaluation to its directory IRI.
    #[arg(long)]
    pub directory_predicate: String,
    /// Caller-owned predicate linking the evaluation to each file result.
    #[arg(long)]
    pub file_predicate: String,
}

#[derive(clap::Args, Debug)]
pub(crate) struct GlobPlanOptions {
    /// Absolute IRI identifying the plan resource.
    #[arg(long)]
    pub root: String,
    /// Caller-owned absolute IRI for this evaluation.
    #[arg(long)]
    pub evaluation: String,
    /// Explicit role=IRI vocabulary mapping; every role is required.
    #[arg(long = "vocabulary", required = true)]
    pub vocabulary: Vec<String>,
    /// Input document syntax: turtle or ntriples.
    #[arg(long, value_enum)]
    pub from: CliNativeRdfFormat,
    /// Output syntax: turtle or ntriples.
    #[arg(long, value_enum)]
    pub to: CliNativeRdfFormat,
    /// Aggregate matching work allowance; refusal emits no RDF result.
    #[arg(long)]
    pub max_work: u64,
}

#[derive(clap::ValueEnum, Debug, Clone, Copy)]
pub(crate) enum GlobDescriptionAction {
    Create,
    Verify,
}

#[derive(clap::ValueEnum, Debug, Clone, Copy)]
pub(crate) enum GlobDescriptionLaw {
    Blake3V1,
}

/// Create or verify a portable compiled-plan description.
#[derive(clap::Args, Debug)]
pub(crate) struct GlobDescriptionRdfArgs {
    #[arg(value_enum)]
    pub action: GlobDescriptionAction,
    pub plan: String,
    /// Absolute IRI of the authored plan.
    #[arg(long)]
    pub root: String,
    /// Absolute IRI of the separate compiled description.
    #[arg(long)]
    pub description: String,
    /// Caller vocabulary class for the description.
    #[arg(long)]
    pub description_class: String,
    /// Caller vocabulary predicate for the digest literal.
    #[arg(long)]
    pub digest_predicate: String,
    /// Explicit digest and framing version.
    #[arg(long, value_enum)]
    pub law: GlobDescriptionLaw,
    /// Explicit role=IRI mappings for all authored plan roles.
    #[arg(long = "vocabulary", required = true)]
    pub vocabulary: Vec<String>,
    #[arg(long, value_enum)]
    pub from: CliNativeRdfFormat,
    #[arg(long, value_enum)]
    pub to: CliNativeRdfFormat,
}

/// The pipeline subcommands.
#[derive(Subcommand, Debug)]
pub(crate) enum Command {
    /// Expand JSON-LD/YAML-LD document structure without creating an RDF dataset.
    DocumentExpand(DocumentExpandArgs),
    /// Compact JSON-LD/YAML-LD document structure under an explicit output context.
    DocumentCompact(DocumentCompactArgs),
    /// Flatten JSON-LD/YAML-LD, optionally compacting under an output context.
    DocumentFlatten(DocumentFlattenArgs),
    /// Frame original source and frame documents without constructing an RDF dataset.
    DocumentFrame(DocumentFrameArgs),
    /// Export and reconstruct exact YAML presentation through RDF metadata.
    YamlSource {
        #[command(subcommand)]
        command: crate::yaml_source::Command,
    },
    /// Convert complete checked BLAKE3 word identities with explicit formats.
    WordId {
        /// Encode, decode, inspect or stream an ordered batch.
        #[command(subcommand)]
        command: crate::word_id::Command,
    },
    /// Present a full BLAKE3 identity with native emoji, spoken labels and randomart.
    Fingerprint(FingerprintArgs),
    /// Execute an RDF-authored plan and emit its description and membership provenance.
    GlobRdf(GlobRdfArgs),
    /// Expand an RDF-authored path plan within a Linux directory and emit provenance.
    GlobFilesRdf(GlobFilesRdfArgs),
    /// Create or verify a versioned compiled RDF glob description.
    GlobDescriptionRdf(GlobDescriptionRdfArgs),
    /// Return every matching index from an ordered compiled pattern set.
    GlobSet(GlobSetArgs),
    /// Match one complete literal or explicitly selected IRI surface.
    Glob(GlobArgs),
    /// Execute a strict geographic scalar, batch, conversion, cover or index request.
    Geo(GeoArgs),
    /// Convert RDF between syntaxes, and to/from the native pack container.
    Convert(ConvertArgs),
    /// Evaluate a SPARQL query over an RDF or pack data source.
    Query(QueryArgs),
    /// Apply a SPARQL UPDATE and serialize the resulting RDF dataset.
    Update(UpdateArgs),
    /// Materialize an entailment regime's closure over a source graph.
    Reason(ReasonArgs),
    /// Decide whether a premise entails a conclusion under an entailment regime.
    Entails {
        /// Independent YAML-LD Basic options for one premise RDF import; repeatable.
        #[arg(long, value_name = "IRI=PATH", requires = "imports")]
        import_yamlld_input_options: Vec<String>,
        /// The entailment regime to decide under. Five of the seven are served;
        /// `owl-direct` and `rif` are each defined by an input this question does
        /// not carry, and the boundary refuses them by name.
        #[arg(long, value_enum)]
        regime: CliRegime,
        /// The premise document `FILE`, or `-` for stdin (which requires `--from`).
        #[arg(long, value_name = "FILE")]
        premise: String,
        /// Bounded YAML-LD Basic input options for the premise only.
        #[arg(long, value_name = "PATH")]
        yamlld_input_options: Option<PathBuf>,
        /// Independent YAML-LD Basic input options for the conclusion only.
        #[arg(
            long,
            value_name = "PATH",
            requires = "conclusion",
            conflicts_with = "pattern"
        )]
        conclusion_yamlld_input_options: Option<PathBuf>,
        /// The conclusion graph `FILE`, or `-` for stdin. The answer is a verdict:
        /// `entailed`, `not-entailed` (a proof), or `undecided`.
        #[arg(
            long,
            value_name = "FILE",
            conflicts_with = "pattern",
            required_unless_present = "pattern"
        )]
        conclusion: Option<String>,
        /// A basic graph pattern `FILE` (N-Triples with `?name` in any position,
        /// the predicate included), or `-` for stdin. The answer is its certain
        /// answers. A pattern is not an RDF document, so its bytes are handed to
        /// the boundary untranscoded and `--from` says nothing about it.
        #[arg(long, value_name = "FILE")]
        pattern: Option<String>,
        /// Re-decide the warrant of an `entailed` verdict WITHOUT running a
        /// reasoner, adding `warrant` and `verified` lines to the answer.
        #[arg(long, conflicts_with = "pattern")]
        verify: bool,
        /// An `owl:imports` the premise declares, resolved to a local document:
        /// repeatable, `IRI=FILE`. PurRDF fetches nothing, so an import no pair
        /// resolves, that does not name the premise document itself (its `file://`
        /// retrieval IRI or `--base`), and whose ontology the premise does not already
        /// hold (`<X> a owl:Ontology`, `<X> a sh:ShapesGraph`, or an `owl:versionIRI`
        /// naming it), is refused by name rather than treated as an empty document. The
        /// premise's imports are the `owl:imports` on its own IRI, on an `owl:Ontology`
        /// header, on a `sh:ShapesGraph` (`sh:RulesGraph` and subclasses included), or on a
        /// node naming one of those as its `owl:versionIRI`; any other is a premise triple.
        /// The IRI half must be ABSOLUTE — it is matched against the premise's
        /// `owl:imports` objects, which are — and a relative or malformed one is
        /// refused by name here rather than surfacing as an unresolved import
        /// attributed to the premise's data.
        #[arg(long = "import", value_name = "IRI=FILE")]
        imports: Vec<String>,
        /// Permit exactly `N` facts in each evaluation store the question is answered with —
        /// the premise's closure and every re-chase a mechanism beyond the rule table runs —
        /// for the `rdf`, `rdfs`, `owl-rl` and `d` regimes; one more fails the run (exit 1)
        /// naming the limit and the numbers. Omitted, no logical ceiling is applied. The limit
        /// can only refuse: a run it admits answers exactly as a larger limit would.
        #[arg(long = "max-stored-facts", value_name = "N")]
        max_stored_facts: Option<u64>,
        /// Permit exactly `N` join steps — candidate solutions the rule bodies enumerate —
        /// in each of those evaluations; one more fails the run (exit 1).
        /// Omitted, no logical ceiling is applied.
        #[arg(long = "max-join-steps", value_name = "N")]
        max_join_steps: Option<u64>,
        /// Permit exactly `BYTES` bytes of interned term spellings in each evaluation
        /// store for the `rdf`, `rdfs`, `owl-rl` and `d` regimes; one more fails the run
        /// (exit 1) naming the limit and the numbers. Omitted, no logical ceiling is applied.
        #[arg(long = "max-term-arena-bytes", value_name = "BYTES")]
        max_term_arena_bytes: Option<u64>,
        /// Surface the reasoning certificate: bare writes it to stderr,
        /// `--report=PATH` writes it to PATH.
        #[allow(clippy::option_option)]
        #[arg(long, value_name = "PATH", num_args = 0..=1, require_equals = true)]
        report: Option<Option<PathBuf>>,
        /// Input format override for the premise, the conclusion and every
        /// `--import` document; inferred from each path's extension when omitted.
        #[arg(long, value_enum)]
        from: Option<CliRdfFormat>,
        /// Base IRI for resolving relative IRIs while parsing those documents. A
        /// PARSE base only: the answer is a verdict rather than a document, and each
        /// input crosses the entailment boundary as N-Quads, whose grammar can
        /// express no base directive.
        #[arg(long, value_name = "IRI", value_parser = parse_base_iri)]
        base: Option<String>,
        /// Answer path `OUT`, or `-` for stdout.
        #[arg(value_name = "OUT", default_value = "-")]
        output: String,
    },
    /// Decide whether an OWL-Direct ontology has a model.
    ///
    /// The one DL service `reason`/`entails` cannot reach: both require a closure or a
    /// conclusion to exist, and an INCONSISTENT ontology has neither — it entails every
    /// triple, so `reason --regime owl-direct` refuses it and `entails` has no closure to
    /// decide a conclusion against. `consistency` asks the question directly, through
    /// [`purrdf_validate::regime::consistency_to_string`], the same string boundary the
    /// Python, WebAssembly and C-ABI hosts already reach.
    ///
    /// Prints two things to stdout, always: the one-line verdict (`consistency true |
    /// false | unknown`), then the full DL certificate — completeness, the reverse
    /// mapping's boundary list, and the search-cost counters (`steps`, `budget`, `work`,
    /// `work-budget`, `decisions`, `peak-nodes`, `disjunctions`, `peak-depth`). Unlike `--report` on the
    /// four materializing subcommands, the certificate here is not optional and not
    /// redirectable: this command answers exactly one question, and the certificate is
    /// the ONLY evidence of how completely the tableau answered it — hiding it behind a
    /// flag would restore the "the reasoner says no" ambiguity the certificate exists to
    /// remove, for the one caller — running this command by hand and reading the search's
    /// own completeness off it — who most needs it in hand by default.
    ///
    /// Exit codes: **0** for `true` OR `false` — both are DECIDED verdicts, and a decided
    /// `false` is not a failure of this command any more than a `false` ASK answer is a
    /// failure of `query`. **3** for `unknown`, exactly like a `query` a governor cut
    /// short: the certificate's `completeness budget-exhausted` line says a hypertableau
    /// run reached its round cap OR its work cap before saturating, so the run stopped
    /// incomplete rather than failed, and the exit code carries that distinction to a
    /// shell the same way it does for a tripped query. Which cap it was is read off the
    /// certificate: an exhausted run has `steps` at `budget` or `work` at `work-budget`.
    Consistency(ConsistencyArgs),
    /// Project RDF into a deterministic graph, tabular, or research-object USTAR carrier.
    Project(ProjectArgs),
    /// Lift a strict bidirectional graph, tabular, or research-object carrier into RDF.
    Lift(LiftArgs),
    /// Validate an RDF data graph against a SHACL shapes graph.
    ///
    /// The answer is the W3C SHACL **validation report** — the artifact the SHACL
    /// specification defines the validation process to produce — serialized through
    /// `--format` into any of the nine native RDF syntaxes, or projected into SARIF 2.1.0
    /// for an editor or a code-scanning dashboard. Both come from the SAME
    /// `purrdf_shapes::engine` run and the SAME `purrdf_validate` writer the Python,
    /// WebAssembly and C-ABI hosts reach; there is no CLI-local validator and no CLI-local
    /// SARIF mapping.
    ///
    /// Exit codes: **0** whether the data CONFORMS or does not — both are decided verdicts,
    /// exactly as `consistency true|false` and a `false` ASK are, and the report on stdout is
    /// the answer either way. **1** for a malformed data or shapes document, for an
    /// unsupported SHACL construct (the engine hard-fails rather than skipping it), and for
    /// an `owl:imports` in the shapes graph or a data-graph `sh:shapesGraph` link that is
    /// unresolved (see `--import`). **2** for
    /// a usage error. **3** when a `--fuel`/`--deadline`/`--max-*` ceiling stopped the run:
    /// the engine returns no partial report by design (every SHACL constraint is a negative
    /// claim, so a truncated solution bag and a complete empty one read identically), so
    /// stdout carries NOTHING and stderr carries the governor report.
    ///
    /// The one-line verdict (`shacl conforms true|false`) and the result count are ALWAYS
    /// written to stderr, followed by one `shacl diagnostic RULE SHAPE` line per shape with
    /// an empty `sh:in` or `sh:xone` list (a mandatory diagnostic that changes neither the
    /// verdict nor the report), so a shell learns the answer without parsing the artifact on
    /// stdout — and stdout stays a well-formed RDF or SARIF document, which it could not if
    /// the verdict were interleaved into it.
    Validate(ValidateArgs),
    /// Validate RDF nodes against a ShEx 2.1 schema through a query shape map.
    ///
    /// The answer is the ShapeMap specification's **result shape map**: a JSON array of
    /// `{"node","shape","status","reason"?}` objects, one per resolved association, in the
    /// engine's own deterministic order (query selectors de-duplicate and sort by term
    /// string). That is `purrdf_shex`'s single rendered form, so there is no `--format`
    /// choice to make and no second renderer to disagree with it.
    ///
    /// Exit codes: **0** whether every association CONFORMS or none does. **1** for a
    /// malformed schema, a schema that violates the spec §5.7 structural requirements, an
    /// unresolved `IMPORT`, an `EXTERNAL` shape with no semantics to decide against, a
    /// malformed shape map, or an unreadable data graph. **2** for a usage error. There is no
    /// **3**: the ShEx engine takes no execution governors.
    ///
    /// The one-line verdict (`shex conformant true|false`) and the entry counts are ALWAYS
    /// written to stderr, for the reason `validate`'s are.
    Shex(ShexArgs),
    /// Extract the Symmetric Concise Bounded Description of one or more resources.
    ///
    /// The SCBD is what `purrdf_core::describe` computes and what SPARQL `DESCRIBE` returns
    /// in this engine — one authority, reached here through the same `Describer` rather than
    /// re-derived. It is symmetric (incoming links as well as outgoing), closes blank nodes
    /// transitively in both directions, and carries the RDF 1.2 statement layer: the reifiers
    /// whose reified triple touches the closure, and their annotations.
    ///
    /// A dedicated verb rather than sugar over `query "DESCRIBE <iri>"`, for three reasons an
    /// operator meets immediately. The SPARQL route's `--results-format` defaults to `json`,
    /// which is illegal for a graph result — so the obvious `purrdf query --data d.ttl
    /// 'DESCRIBE <x>'` HARD-FAILS, while `describe` resolves `--to`/the `OUT` extension
    /// exactly as `convert` and `reason` do. It takes IRIs as ARGUMENTS, so a script naming
    /// a resource does not have to build SPARQL text around it. And being an RDF-emitting
    /// verb, `--loss-ledger` and `--jsonld-options` apply to it exactly as they do to
    /// `convert` — a description whose statement layer cannot survive the target syntax
    /// records the drop instead of losing it silently.
    Describe(DescribeArgs),
    /// Pack container utilities.
    Pack {
        /// The pack subcommand to run.
        #[command(subcommand)]
        command: PackCommand,
    },
    /// Prepared SHACL shapes-product utilities.
    ///
    /// A shapes graph is parsed, analyzed and compiled before a single focus node is
    /// looked at, and that work is identical on every validation of the same document.
    /// `shacl pack` does it once and writes the result as a prepared product; `validate
    /// --shapes-product` restores it instead of re-parsing. `verify` and `explain` are the
    /// admission surface for those bytes — a product that comes back from disk is
    /// untrusted, and both verbs report a refusal's DIMENSION so a caller can tell a
    /// corrupt cache from a stale artifact from their own misconfiguration.
    Shacl {
        /// The shacl subcommand to run.
        #[command(subcommand)]
        command: ShaclCommand,
    },
    /// Run a rule set over a data graph and write the INFERENCE GRAPH: the SHACL 1.2 rules
    /// of a shapes graph (`--shapes`), or a SPARQL 1.2 RL rule set (`--srl`).
    ///
    /// The output is the inferred triples alone — SHACL 1.2 Inference Rules' "inferred
    /// triples", SPARQL 1.2 RL's "graph GI of inferred triples" — never the data graph they
    /// were inferred from, serialized in the `--to` syntax in one canonical order, so two
    /// runs with the same supplied coordinates and inputs write identical bytes. Both frontends lower to the one
    /// rules engine every PurRDF host reaches (`purrdf_shapes::infer`,
    /// `purrdf_shapes::srl::infer`).
    ///
    /// Exit codes: **0** when the rule set ran to completion, whether it inferred anything
    /// or not. **1** for a malformed data graph, shapes graph or rule set; a rule set that is
    /// ill-formed or cannot be stratified; a `sh:ruleProcessor` this engine does not handle;
    /// a rule that fails during execution; a rule set that holds or enumerates more than
    /// `--max-stored-facts` or `--max-join-steps` permits; and a rule set that passes
    /// `--max-term-generating-rounds` or `--max-generated-terms` — SHACL 1.2 Inference Rules
    /// lets an engine "report a failure after a pre-configured maximum iteration count has
    /// been exceeded", and this one does, writing no graph. **2** for a usage error.
    ///
    /// The count of inferred triples is always written to stderr as `rules inferred N`.
    ///
    /// `--check` runs no rule: it applies every static check SPARQL 1.2 RL defines to the
    /// `--srl` rule set — the grammar, the `IMPORTS` closure resolved from `--import`,
    /// well-formedness and stratification — reads no data graph, and writes one summary line
    /// to stdout. It exits **0** when the rule set passes, **1** when a check refuses it
    /// (naming the stage), and **2** for a usage error or an `--import` pair the closure
    /// never reaches, exactly as a run would.
    Rules(RulesArgs),
    /// Evaluate ONE node expression of a shapes graph against a focus node of a data graph
    /// — SHACL 1.2 Node Expressions' `evalExpr(expr, focusGraph, focusNode, scope)`.
    ///
    /// The expression is a node of the shapes graph, parsed by the shapes parser itself,
    /// so its custom-function calls, shape references and SPARQL prefixes bind exactly as
    /// they would inside a shape. The answer is the expression's output nodes, one
    /// N-Triples 1.2 term per line, in the order its sequence semantics define.
    ///
    /// The expression is named exactly one way. `--expr` names the node itself.
    /// `--expr-at NODE --expr-via PREDICATE…` names the node a walk reaches from a named
    /// node, each step reaching exactly one value — how an anonymous `[ … ]` expression is
    /// named: `--expr-at ex:S --expr-via sh:values` (IRIs written in full) is `ex:S`'s
    /// `sh:values` expression, and a W3C `sht:EvalNodeExpr` entry's expression is
    /// `--expr-at ENTRY --expr-via mf:action --expr-via sht:nodeExpr`. `--expr-turtle` and
    /// `--expr-turtle-file` give the expression inline, as a Turtle document read under
    /// the shapes document's prefixes and base and merged into the shapes graph; the
    /// expression is its one root, the blank node that is the subject of a triple and the
    /// object of none.
    ///
    /// Exit codes: **0** when the expression evaluated, whether to nodes or to none.
    /// **1** for a malformed shapes graph or data graph, an expression that does not parse
    /// or fails to evaluate, an expression blank node the shapes document never labelled,
    /// a walk step reaching no value or several, and an inline expression that is not
    /// Turtle or has no single root. **2** for a usage error, including a selector term
    /// that is not one. The output count is always written to stderr as `node-expr
    /// outputs N`, followed by one `shacl diagnostic RULE SHAPE` line per shape of the
    /// shapes graph's `owl:imports` closure with an empty `sh:in` or `sh:xone` list — the
    /// mandatory diagnostic every run reports, exactly as `validate` and `rules` print it.
    /// A diagnostic changes no output and no exit code.
    #[command(group(
        clap::ArgGroup::new("expression")
            .required(true)
            .multiple(false)
            .args(["expr", "expr_at", "expr_turtle", "expr_turtle_file"])
    ))]
    NodeExpr(NodeExprArgs),
    /// Shapes-graph authoring tools.
    Shapes {
        /// The shapes subcommand to run.
        #[command(subcommand)]
        command: ShapesCommand,
    },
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

// The arguments of the `DocumentExpand` subcommand, kept out of the enum so the
// derive-generated builder functions stay small in an unoptimized build.
#[derive(clap::Args, Debug)]
pub(crate) struct DocumentExpandArgs {
    /// Closed version-one request JSON path, or - for standard input.
    #[arg(long)]
    pub request: String,
    /// Original source path, or - for standard input.
    pub input: String,
    /// Expanded JSON destination, or - for standard output.
    pub output: String,
}

// The arguments of the `DocumentCompact` subcommand, kept out of the enum so the
// derive-generated builder functions stay small in an unoptimized build.
#[derive(clap::Args, Debug)]
pub(crate) struct DocumentCompactArgs {
    /// Closed version-one request JSON path, or - for standard input.
    #[arg(long)]
    pub request: String,
    /// Original source path, or - for standard input.
    pub input: String,
    /// Compacted JSON destination, or - for standard output.
    pub output: String,
}

// The arguments of the `DocumentFlatten` subcommand, kept out of the enum so the
// derive-generated builder functions stay small in an unoptimized build.
#[derive(clap::Args, Debug)]
pub(crate) struct DocumentFlattenArgs {
    /// Closed version-one request JSON path, or - for standard input.
    #[arg(long)]
    pub request: String,
    /// Original source path, or - for standard input.
    pub input: String,
    /// Flattened JSON destination, or - for standard output.
    pub output: String,
}

// The arguments of the `DocumentFrame` subcommand, kept out of the enum so the
// derive-generated builder functions stay small in an unoptimized build.
#[derive(clap::Args, Debug)]
pub(crate) struct DocumentFrameArgs {
    /// Closed version-one request JSON path, or - for standard input.
    #[arg(long)]
    pub request: String,
    /// Original source path, or - for standard input.
    pub input: String,
    /// Original frame path, or - for standard input.
    pub frame: String,
    /// Framed JSON destination, or - for standard output.
    pub output: String,
}

// The arguments of the `Fingerprint` subcommand, kept out of the enum so the
// derive-generated builder functions stay small in an unoptimized build.
#[derive(clap::Args, Debug)]
pub(crate) struct FingerprintArgs {
    /// Complete 64-digit hexadecimal digest; either case is accepted.
    #[arg(long)]
    pub digest: String,
    /// Positive number of emoji and corresponding spoken labels.
    #[arg(long)]
    pub symbols: usize,
    /// Inclusive live UTF-8 rendering-storage allowance.
    #[arg(long)]
    pub max_bytes: usize,
    /// Inclusive native parse, scan and output-copy work allowance.
    #[arg(long)]
    pub max_work: u64,
}

// The arguments of the `GlobSet` subcommand, kept out of the enum so the
// derive-generated builder functions stay small in an unoptimized build.
#[derive(clap::Args, Debug)]
pub(crate) struct GlobSetArgs {
    /// Verbatim literal value or IRI reference.
    pub value: String,
    /// Source pattern, repeatable; order and duplicate occurrences survive.
    #[arg(long = "pattern")]
    pub patterns: Vec<String>,
    /// Treat slashes as ordinary text or path-component boundaries.
    #[arg(long, value_enum)]
    pub mode: GlobMode,
    /// Select the literal or an exact lexical component of a parsed IRI.
    #[arg(long, value_enum)]
    pub surface: GlobSurface,
    /// Aggregate work allowance; exhaustion publishes no result.
    #[arg(long)]
    pub max_work: u64,
}

// The arguments of the `Glob` subcommand, kept out of the enum so the
// derive-generated builder functions stay small in an unoptimized build.
#[derive(clap::Args, Debug)]
pub(crate) struct GlobArgs {
    /// Unicode pattern in the purrdf-glob-v2 language.
    pub pattern: String,
    /// Verbatim literal value or IRI reference.
    pub value: String,
    /// Treat slashes as ordinary text or path-component boundaries.
    #[arg(long, value_enum)]
    pub mode: GlobMode,
    /// Select the literal or an exact lexical component of a parsed IRI.
    #[arg(long, value_enum)]
    pub surface: GlobSurface,
    /// Maximum deterministic work units; exhaustion publishes no decision.
    #[arg(long)]
    pub max_work: u64,
}

// The arguments of the `Geo` subcommand, kept out of the enum so the
// derive-generated builder functions stay small in an unoptimized build.
#[derive(clap::Args, Debug)]
pub(crate) struct GeoArgs {
    /// Request JSON source; `-` reads standard input.
    #[arg(default_value = "-")]
    pub input: String,
    /// Canonical response; `-` writes stdout. Operational failures use stderr.
    #[arg(default_value = "-")]
    pub output: String,
}

// The arguments of the `Convert` subcommand, kept out of the enum so the
// derive-generated builder functions stay small in an unoptimized build.
#[derive(clap::Args, Debug)]
pub(crate) struct ConvertArgs {
    /// Independent YAML-LD Basic options for one premise RDF import; repeatable.
    #[arg(long, value_name = "IRI=PATH", requires_all = ["imports", "entailment"])]
    pub import_yamlld_input_options: Vec<String>,
    /// Closed version-one YAML-LD Basic input-options JSON file.
    #[arg(long, value_name = "PATH")]
    pub yamlld_input_options: Option<PathBuf>,
    /// Input format override; inferred from each input's extension when omitted.
    /// Applies to EVERY source in the list, including each `--input`.
    #[arg(long, value_enum)]
    pub from: Option<CliRdfFormat>,
    /// An ADDITIONAL input source, repeatable. The effective ordered source list
    /// is the positional `IN` followed by each `--input` in the order written;
    /// two or more sources are merged with the deterministic dataset union, under
    /// a separate blank-node scope per source.
    #[arg(long = "input", value_name = "PATH")]
    pub inputs: Vec<String>,
    /// How a gzip/zstd transport wrapper around each input is handled: `auto`
    /// sniffs the leading bytes then the filename suffix, `none` reads the bytes
    /// verbatim, and `gzip`/`zstd` decode under exactly that encoding. A
    /// truncated or corrupt stream is always a hard failure, never a short read.
    #[arg(long, value_enum, value_name = "ENCODING", default_value = "auto")]
    pub transport: CliTransport,
    /// Output format override; inferred from the output extension when omitted.
    #[arg(long, value_enum)]
    pub to: Option<CliRdfFormat>,
    /// Base IRI, on BOTH legs of the conversion. A relative IRI in the input
    /// resolves against it while parsing, and a target syntax that can write a
    /// base directive (turtle, trig, rdfxml, jsonld, yamlld) emits it as the
    /// output document's base and relativizes against it; a target that cannot
    /// (ntriples, nquads, trix, hextuples) writes absolute IRIs. When omitted, a
    /// filesystem input still parses under its own `file://` retrieval IRI —
    /// stdin has none, so a relative IRI there is an error — and no base is
    /// written on output.
    #[arg(long, value_name = "IRI", value_parser = parse_base_iri)]
    pub base: Option<String>,
    /// Materialize an entailment regime's closure in memory before
    /// serializing (applied before `--canonical`).
    #[arg(long, value_enum, value_name = "REGIME")]
    pub entailment: Option<CliRegime>,
    /// RIF-in-XML rule document for `rif`; required by that regime and
    /// refused for every other (their rule table is the specification's).
    #[arg(long, value_name = "FILE")]
    pub rules: Option<PathBuf>,
    /// Surface the reasoning report for `--entailment`: bare writes it to
    /// stderr, `--report=PATH` writes it to PATH. Requires `--entailment`.
    #[allow(clippy::option_option)]
    #[arg(long, value_name = "PATH", num_args = 0..=1, require_equals = true)]
    pub report: Option<Option<PathBuf>>,
    /// Permit exactly `N` facts in each evaluation store — one per graph of the input,
    /// holding its triples, the regime's axioms and every conclusion — for the `rdf`,
    /// `rdfs`, `owl-rl` and `d` regimes; one more fails the run (exit 1) naming the limit
    /// and the numbers. Omitted, no logical ceiling is applied. The limit can only refuse:
    /// a run it admits writes exactly the closure a larger limit would.
    #[arg(long = "max-stored-facts", value_name = "N", requires = "entailment")]
    pub max_stored_facts: Option<u64>,
    /// Permit exactly `N` join steps — candidate solutions the rule bodies enumerate —
    /// for the `rdf`, `rdfs`, `owl-rl` and `d` regimes; one more fails the run (exit 1)
    /// naming the limit and the numbers. Omitted, no logical ceiling is applied.
    #[arg(long = "max-join-steps", value_name = "N", requires = "entailment")]
    pub max_join_steps: Option<u64>,
    /// Permit exactly `BYTES` bytes of interned term spellings while materializing the
    /// `rdf`, `rdfs`, `owl-rl` or `d` closure; one more fails the run (exit 1) naming
    /// the limit and the numbers. Omitted, no logical ceiling is applied.
    #[arg(
        long = "max-term-arena-bytes",
        value_name = "BYTES",
        requires = "entailment"
    )]
    pub max_term_arena_bytes: Option<u64>,
    /// An `owl:imports` the premise declares, resolved to a local document:
    /// repeatable, `IRI=FILE`, followed transitively. OWL 2 defines an ontology's
    /// imports closure to BE the ontology, so the `--entailment` closure is
    /// materialized over the premise — the merged sources — with every imported document. PurRDF fetches nothing: an
    /// `owl:imports` no pair resolves, that does not name the premise document itself
    /// (a source's `file://` retrieval IRI or `--base`), and whose ontology the premise does
    /// not already hold, is refused by name (exit 1), and a pair the closure never
    /// reaches is refused as unused (exit 2). The premise's imports are the
    /// `owl:imports` on its own IRI, on an `owl:Ontology` header, on a
    /// `sh:ShapesGraph`, or on a node naming one of those as its `owl:versionIRI`; any
    /// other is a premise triple. The IRI half must be ABSOLUTE.
    #[arg(long = "import", value_name = "IRI=FILE", requires = "entailment")]
    pub imports: Vec<String>,
    /// Emit the canonical line-sequence N-Quads instead of `--to`. Canonical output is
    /// always N-Quads, so `--to` may be omitted — and is REFUSED (not silently
    /// ignored) when named beside `--canonical`, since it would otherwise be
    /// accepted and never read. Combine with `--entailment` to canonicalize the
    /// closure.
    #[arg(long)]
    pub canonical: bool,
    /// First input path `IN`, or `-` for stdin (which requires `--from`). Every
    /// `--input` is appended AFTER this one.
    #[arg(value_name = "IN", default_value = "-")]
    pub input: String,
    /// Output path `OUT`, or `-` for stdout (which requires `--to`).
    #[arg(value_name = "OUT", default_value = "-")]
    pub output: String,
}

// The arguments of the `Query` subcommand, kept out of the enum so the
// derive-generated builder functions stay small in an unoptimized build.
// Each bool is an independent command-line switch, not a state machine.
#[allow(clippy::struct_excessive_bools)]
#[derive(clap::Args, Debug)]
pub(crate) struct QueryArgs {
    /// Independent YAML-LD Basic options for one premise RDF import; repeatable.
    #[arg(long, value_name = "IRI=PATH", requires_all = ["imports", "entailment"])]
    pub import_yamlld_input_options: Vec<String>,
    /// Closed version-one YAML-LD Basic input-options JSON file, for --data only.
    /// Premise imports keep their default input policy.
    #[arg(long, value_name = "PATH")]
    pub yamlld_input_options: Option<PathBuf>,
    /// Data-source path (format inferred from its extension). A pack file is
    /// queried zero-copy (unless `--entailment` forces materialization).
    #[arg(long)]
    pub data: String,
    /// Base IRI for resolving relative IRIs while parsing the data AND in the
    /// query text. A CONSTRUCT/DESCRIBE graph written through an RDF
    /// `--results-format` that can express a base (turtle, trig, rdfxml, jsonld,
    /// yamlld) is additionally serialized under it; a SPARQL-results
    /// serialization has no base surface to carry one.
    #[arg(long, value_name = "IRI", value_parser = parse_base_iri)]
    pub base: Option<String>,
    /// Materialize an entailment regime's closure in memory before querying
    /// (the query then runs over the closure, not the raw view). Combines with
    /// every governor flag: the ceilings bound the QUERY over the closure, and
    /// `--deadline` additionally bounds computing the closure itself. The query
    /// governors never become limits on the reasoning run; `--max-stored-facts`,
    /// `--max-join-steps` and `--max-term-arena-bytes` are its limits. Like every
    /// evaluation limit they can only refuse, never truncate a closure. A deadline that expires while the
    /// closure is still being computed prints the governor report, writes no rows,
    /// and exits 3.
    #[arg(long, value_enum, value_name = "REGIME")]
    pub entailment: Option<CliRegime>,
    /// RIF-in-XML rule document for `rif`; required by that regime and
    /// refused for every other (their rule table is the specification's).
    #[arg(long, value_name = "FILE")]
    pub rules: Option<PathBuf>,
    /// Surface the reasoning report for `--entailment`: bare writes it to
    /// stderr, `--report=PATH` writes it to PATH. Requires `--entailment`.
    #[allow(clippy::option_option)]
    #[arg(long, value_name = "PATH", num_args = 0..=1, require_equals = true)]
    pub report: Option<Option<PathBuf>>,
    /// An `owl:imports` the data declares, resolved to a local document:
    /// repeatable, `IRI=FILE`, followed transitively. OWL 2 defines an ontology's
    /// imports closure to BE the ontology, so the `--entailment` closure the query
    /// runs over is materialized over the data merged with every imported document.
    /// PurRDF fetches nothing: an `owl:imports` no pair resolves, that does not name
    /// the data document itself (its `file://` retrieval IRI or `--base`), and whose
    /// ontology the data does not already hold, is refused by name (exit 1), and a
    /// pair the closure never reaches is refused as unused (exit 2). The data's
    /// imports are the `owl:imports` on its own IRI, on an `owl:Ontology` header, on a
    /// `sh:ShapesGraph`, or on a node naming one of those as its `owl:versionIRI`; any
    /// other is a data triple. The IRI half must be ABSOLUTE; each document's format
    /// is inferred from its extension.
    #[arg(long = "import", value_name = "IRI=FILE", requires = "entailment")]
    pub imports: Vec<String>,
    /// Permit exactly `N` facts in each evaluation store the `--entailment` closure is
    /// computed in, for the `rdf`, `rdfs`, `owl-rl` and `d` regimes; one more fails the
    /// run (exit 1) naming the limit and the numbers. Omitted, no logical ceiling is
    /// applied. The limit can only refuse: a run it admits answers over exactly the
    /// closure a larger limit would.
    #[arg(long = "max-stored-facts", value_name = "N", requires = "entailment")]
    pub max_stored_facts: Option<u64>,
    /// Permit exactly `N` join steps — candidate solutions the rule bodies enumerate —
    /// while the `--entailment` closure is computed, for the `rdf`, `rdfs`, `owl-rl` and
    /// `d` regimes; one more fails the run (exit 1). Omitted, no logical ceiling is applied.
    #[arg(long = "max-join-steps", value_name = "N", requires = "entailment")]
    pub max_join_steps: Option<u64>,
    /// Permit exactly `BYTES` bytes of interned term spellings while materializing the
    /// `rdf`, `rdfs`, `owl-rl` or `d` closure; one more fails the run (exit 1) naming
    /// the limit and the numbers. Omitted, no logical ceiling is applied.
    #[arg(
        long = "max-term-arena-bytes",
        value_name = "BYTES",
        requires = "entailment"
    )]
    pub max_term_arena_bytes: Option<u64>,
    /// Result serialization: a SPARQL-results format (json/xml/csv/tsv, its media
    /// type, or `srj`, in any case) for SELECT/ASK, or an RDF syntax
    /// (turtle/trig/…) for CONSTRUCT/DESCRIBE. Defaults to `json` when omitted. `None` here (the flag genuinely
    /// absent, not merely defaulted) is load-bearing: it is what lets
    /// `--explain` tell "the operator asked for a serialization" apart from
    /// "nothing was named" and refuse the former (see
    /// `crate::query::refuse_unenforceable_combinations`) rather than
    /// silently ignore it.
    #[arg(long, value_parser = QueryFormatParser)]
    pub results_format: Option<QueryFormat>,
    /// Bound the query's abstract execution steps. The unit is the engine's own
    /// charge schedule, which `--explain` prints, so a fuel budget is comparable
    /// only against the same schedule. The ceiling is inclusive, and `0` is a valid
    /// one that trips at the first charge. A trip prints the answers it certified
    /// and exits 3.
    #[arg(long, value_name = "UNITS")]
    pub fuel: Option<u64>,
    /// Bound the query's wall-clock EVALUATION time: a run of count+unit components
    /// over `ms`, `s`, `m`, `h` (`750ms`, `30s`, `1m30s`, `2h`). The budget starts
    /// when evaluation starts — reading and parsing the data source happen before
    /// it — and the engine observes it when it enters an algebra node, so an
    /// evaluation overruns it by at most one operator rather than being killed
    /// mid-step. This is not a timeout on the process.
    #[arg(long, value_name = "DURATION", value_parser = crate::governors::parse_deadline)]
    pub deadline: Option<std::time::Duration>,
    /// Bound the ANSWER SEQUENCE: solution rows for SELECT, output statements for
    /// CONSTRUCT/DESCRIBE (an ASK boolean has no sequence to bound). This is an
    /// operational ceiling and never `LIMIT`: `LIMIT` is query semantics and applies
    /// before this is tested. Inclusive.
    #[arg(long, value_name = "ROWS")]
    pub max_answers: Option<u64>,
    /// Bound the largest INTERMEDIATE solution bag, in cells (rows × columns) — the
    /// ceiling that actually bounds allocation. Compared against the largest single
    /// bag rather than a running total, and a plan whose ESTIMATED peak already
    /// exceeds it is refused before evaluation starts.
    #[arg(long, value_name = "CELLS")]
    pub max_intermediate_cells: Option<u64>,
    /// Bound the bytes value-constructing operations mint into the per-query scratch
    /// arena, which grow independently of any row or cell count.
    #[arg(long, value_name = "BYTES")]
    pub max_scratch_bytes: Option<u64>,
    /// Bound the requests issued to a remote or federated endpoint by a `SERVICE`
    /// clause. The ceiling is enforced and reported like any other; this binary
    /// configures no federation source, so a `SERVICE` clause fails — or, under
    /// `SILENT`, is the join identity — before it can be charged.
    #[arg(long, value_name = "REQUESTS")]
    pub max_remote_requests: Option<u64>,
    /// Bound logical user-function depth. The default is thirty-two.
    #[arg(long, value_name = "DEPTH", conflicts_with_all = ["unlimited_udf_depth", "explain"])]
    pub max_udf_depth: Option<u64>,
    /// Remove the logical user-function depth ceiling.
    #[arg(long, conflicts_with_all = ["max_udf_depth", "explain"])]
    pub unlimited_udf_depth: bool,
    /// Decline every ceiling AND all accounting: the query runs as if no governor
    /// existed, rather than metered against ceilings nothing can reach (the base every
    /// governed run otherwise starts from). Combines with `--deadline`, which is a stop
    /// signal rather than a ceiling; refused beside any numeric ceiling, and beside
    /// `--explain`, which meters by definition.
    #[arg(long, conflicts_with = "explain")]
    pub no_ceiling: bool,
    /// Print what the engine does with the query and what it costs — the charge
    /// schedule it was priced under, the per-node ledger with the planner's estimate
    /// beside the cardinality that materialized, the cost-based join orders, and the
    /// per-dimension consumption — INSTEAD of the query's answers. The query is
    /// evaluated to produce it, under the metering profile: every counter engaged at
    /// a ceiling nothing can reach. The rendering is plain text, so it is refused
    /// beside every flag that names something about the ANSWERS: a governor flag,
    /// `--entailment`, `--results-format` (which serialization to use),
    /// `--loss-ledger` (which lossy transcode to report), and `--jsonld-options`
    /// (which JSON-LD/YAML-LD serializer to configure) — none of which this lane
    /// can honor.
    #[arg(long)]
    pub explain: bool,
    /// Register purrdf's first-party statistical aggregate set (`MEDIAN`,
    /// `PERCENTILE`, `STDDEV`, `STDDEV_POP`, `VARIANCE`, `VAR_POP`, `MODE`, `FIRST`,
    /// `LAST`, `TOPK`) under this IRI namespace, so the query text can call
    /// `AGG(<{NAMESPACE}NAME>, args…)`, e.g. `AGG(<https://ex.example/agg#MEDIAN>,
    /// ?x)`. There is no default namespace (PurRDF mints no vocabulary IRIs of its
    /// own) — omit this flag and every one of the ten names is an ordinary
    /// unregistered custom-aggregate IRI, refused at parse time exactly as before.
    /// This is the CLOSED, namespace-only statistical set; it carries no surface for
    /// an arbitrary caller-defined aggregate, which is host Rust closures that cannot
    /// cross this command-line boundary as a string.
    #[arg(long, value_name = "IRI")]
    pub aggregate_namespace: Option<String>,
    /// Anchor the additive `purrdf` provenance extension under `PREFIX=IRI`
    /// (e.g. `prov=https://example.org/ns/prov#`) on a SPARQL-results JSON/XML
    /// `--results-format`. PurRDF mints no vocabulary IRIs of its own — there is no
    /// default namespace, and omitting this flag emits pure-W3C output exactly as
    /// before it existed. `PREFIX` must be a valid XML NCName (neither `xml` nor
    /// `xmlns`) and `IRI` must be an absolute IRI; CSV/TSV have no extension point,
    /// so this flag is REFUSED (not silently ignored) when combined with
    /// `--results-format csv`/`tsv`. Read the extension back with
    /// `purrdf_sparql_results::provenance_from_json`/`provenance_from_xml` under the
    /// SAME namespace.
    #[arg(long, value_name = "PREFIX=IRI", value_parser = crate::query::parse_provenance_namespace)]
    pub provenance_namespace: Option<(String, String)>,
    /// Register a PATH-WITNESS relation under `iri=`, callable from predicate
    /// position as `?start <IRI> ( ?end ?pathId ?len ?step ?node ?edge )`. Repeatable:
    /// one flag registers one relation. Unlike a property path, which answers only
    /// with the endpoint pair, this binds the DERIVATION — one row per hop, carrying
    /// the traversed statement as a first-class RDF 1.2 term — so `GROUP BY ?pathId`
    /// with `ORDER BY ?step` reassembles the whole walk inside the query language.
    ///
    /// The value is semicolon-separated `key=value` pairs:
    /// `iri=IRI;forward=IRI;inverse=IRI;min-hops=N;max-hops=N;max-paths-per-seed=N;max-expansions=N;mode=walk|shortest`.
    /// `forward`/`inverse` build the hop's ordered alternation of directed predicates
    /// and may each repeat; at least one must appear. Every other key is MANDATORY and
    /// has NO default: PurRDF mints no vocabulary IRIs of its own, so the relation IRI
    /// is caller-supplied and there is no default namespace, and a traversal envelope
    /// this binary invented would be a limit the operator never read — a zero-hop path
    /// has no witness and an unbounded depth is a stack-overflow abort. `mode=walk`
    /// enumerates every simple-prefix witness (exponential in the worst case);
    /// `mode=shortest` yields one shortest witness per reachable pair (polynomial).
    ///
    /// `;` is legal inside an IRI, so the separator is escapable: write `\;` for a
    /// literal semicolon and `\\` for a literal backslash. Any other backslash escape
    /// is refused rather than passed through, so a typo cannot become a predicate that
    /// registers and then silently matches nothing.
    ///
    /// Beside `--entailment`, the step is snapshotted over the CLOSURE — the dataset
    /// the query is answered over — so a regime that DERIVES a quad under the step's
    /// predicate widens the walk exactly as it widens a `p+` in the same query. The
    /// one refused pairing is `--entailment owl-direct` on an ontology whose
    /// restricted chase mints existential witnesses; the refusal names itself and the
    /// regimes that accept it.
    #[arg(long, value_name = "SPEC", value_parser = crate::path_relation::parse_path_relation)]
    pub path_relation: Vec<crate::path_relation::PathRelationSpec>,
    /// Evaluate `REGEX` and `REPLACE` under a DATED native XPath pattern law, named by
    /// its stable edition-dated name: `xpath-2.0-2010-12-14` (XPath F&O 2.0 Second
    /// Edition) or `xpath-3.1-2017-03-21` (XPath F&O 3.1). Both laws admit
    /// backreferences; only 3.1 admits non-capturing groups and the `q` flag. A pattern
    /// the selected law does not define is an expression error, exactly as any other
    /// invalid pattern is. A pattern or match that exceeds the native law's production
    /// resource limits fails the whole query (exit 1) naming the refused resource; it is
    /// never an unbound value, a `false` or a dropped row. Omitted, the compatibility
    /// pattern engine runs, exactly as before this flag existed. The name is matched
    /// exactly, and any other value is a usage error listing the accepted names.
    #[arg(long, value_name = "PROFILE", value_parser = XPathRegexParser)]
    pub xpath_regex: Option<Profile>,
    /// The precision of an `xsd:integer`/`xsd:decimal` quotient, for `/`, `AVG` and
    /// the statistical aggregates alike. `exact` answers every quotient with a finite
    /// decimal expansion exactly and leaves one without (`1 / 3`) unbound, an
    /// expression error (`err:FOAR0002`, reported on stderr by a governed run); `N`
    /// keeps `N` fractional
    /// digits truncated toward zero, and `N:ROUNDING` rounds them instead
    /// (`toward-zero`, `away-from-zero`, `floor`, `ceiling`, `half-even`,
    /// `half-away-from-zero`, `half-toward-zero`, `half-ceiling`, `half-floor`).
    /// Omitted, exact when terminating or eighteen digits rounded half to even.
    #[arg(long, value_name = "POLICY", value_parser = crate::query::parse_division)]
    pub division: Option<purrdf_sparql_eval::DivisionPolicy>,
    /// Supply the exact `xsd:dateTime` returned by NOW(), including its fraction
    /// and timezone. Omitted, execution samples the host clock.
    #[arg(long, value_name = "XSD_DATE_TIME", allow_hyphen_values = true)]
    pub now: Option<String>,
    /// Supply the unsigned 64-bit seed for RAND(), UUID() and STRUUID().
    /// Zero is valid. Omitted, execution samples host entropy.
    #[arg(long, value_name = "U64", allow_hyphen_values = true)]
    pub entropy_seed: Option<String>,
    /// Bind the `purrdf-execution` receipt on stderr to the data's content: it then
    /// also carries `contentIdentity`, a digest of every row of the data source, and
    /// `executionIdentity`, which binds the run identity to it. Omitted, the receipt
    /// carries the run identity only and the data is never hashed. A run that cannot
    /// have an execution identity (`--aggregate-namespace` or `--path-relation` call
    /// code nothing certifies) prints its receipt, writes no result and exits 2.
    /// Refused beside `--entailment`, whose closure is not the data source.
    #[arg(long, conflicts_with = "entailment")]
    pub content_identity: bool,
    /// The SPARQL query text.
    pub query: String,
}

// The arguments of the `Update` subcommand, kept out of the enum so the
// derive-generated builder functions stay small in an unoptimized build.
#[derive(clap::Args, Debug)]
pub(crate) struct UpdateArgs {
    /// Closed version-one YAML-LD Basic input-options JSON file, for --data only.
    #[arg(long, value_name = "PATH")]
    pub yamlld_input_options: Option<PathBuf>,
    /// Exact supplied `xsd:dateTime` for every WHERE operation's `NOW()`.
    /// Omitted, native host-clock behavior is unchanged.
    #[arg(long, value_name = "XSD_DATE_TIME", allow_hyphen_values = true)]
    pub now: Option<String>,
    /// Initial seed for one random stream across this UPDATE request.
    /// Zero is a supplied seed; omitted, native entropy behavior is unchanged.
    #[arg(long, value_name = "U64", allow_hyphen_values = true)]
    pub entropy_seed: Option<String>,
    /// Input dataset path; format is inferred from its extension unless `--from` is set.
    #[arg(long)]
    pub data: String,
    /// Input format override, required when `--data -` reads stdin.
    #[arg(long, value_enum)]
    pub from: Option<CliRdfFormat>,
    /// Output path, or `-` for stdout (the default).
    #[arg(long, default_value = "-")]
    pub output: String,
    /// Output format override, required when `--output -` writes stdout.
    #[arg(long, value_enum)]
    pub to: Option<CliRdfFormat>,
    /// Base IRI for parsing the data and the UPDATE request, and for the
    /// mutated dataset on the way out: a `--to` syntax that can express a base
    /// (turtle, trig, rdfxml, jsonld, yamlld) writes it and relativizes against
    /// it.
    #[arg(long, value_name = "IRI", value_parser = parse_base_iri)]
    pub base: Option<String>,
    /// Bound abstract execution steps. Inclusive; zero trips on the first charge.
    #[arg(long, value_name = "UNITS")]
    pub fuel: Option<u64>,
    /// Wall-clock UPDATE budget (`750ms`, `30s`, `1m30s`, `2h`). A trip applies
    /// nothing, writes no dataset, prints its receipt, and exits 3.
    #[arg(long, value_name = "DURATION", value_parser = crate::governors::parse_deadline)]
    pub deadline: Option<std::time::Duration>,
    /// Bound the largest intermediate solution bag in cells (rows × columns).
    #[arg(long, value_name = "CELLS")]
    pub max_intermediate_cells: Option<u64>,
    /// Bound bytes minted into the per-request scratch arena.
    #[arg(long, value_name = "BYTES")]
    pub max_scratch_bytes: Option<u64>,
    /// Bound remote/federated requests issued while computing the mutation.
    #[arg(long, value_name = "REQUESTS")]
    pub max_remote_requests: Option<u64>,
    /// Bound logical user-function depth. The default is thirty-two.
    #[arg(long, value_name = "DEPTH", conflicts_with = "unlimited_udf_depth")]
    pub max_udf_depth: Option<u64>,
    /// Remove the logical user-function depth ceiling.
    #[arg(long, conflicts_with = "max_udf_depth")]
    pub unlimited_udf_depth: bool,
    /// Decline every ceiling AND all accounting, rather than metering the mutation
    /// against ceilings nothing can reach. Combines with `--deadline`; refused beside
    /// any numeric ceiling.
    #[arg(long)]
    pub no_ceiling: bool,
    /// Register purrdf's first-party statistical aggregate set under this IRI
    /// namespace — identical to `query --aggregate-namespace`, reachable from a
    /// `DELETE`/`INSERT … WHERE` clause through a nested `SELECT … GROUP BY`, which
    /// is the only place SPARQL UPDATE's grammar admits an aggregate. Omit it and
    /// every one of the ten names stays an unregistered custom-aggregate IRI.
    #[arg(long, value_name = "IRI")]
    pub aggregate_namespace: Option<String>,
    /// Register a path-witness relation — identical to `query --path-relation`, and
    /// reachable from a `DELETE`/`INSERT … WHERE` clause, which is a triple-pattern
    /// context exactly as a query's is. The relation is snapshotted from the
    /// PRE-update dataset, which is the same state the `WHERE` clause matches.
    #[arg(long, value_name = "SPEC", value_parser = crate::path_relation::parse_path_relation)]
    pub path_relation: Vec<crate::path_relation::PathRelationSpec>,
    /// Evaluate `REGEX` and `REPLACE` in the request's `WHERE` clauses and templates
    /// under a dated native XPath pattern law — identical to `query --xpath-regex`. A
    /// native resource refusal fails the request (exit 1) and applies nothing; omitted,
    /// the compatibility pattern engine runs.
    #[arg(long, value_name = "PROFILE", value_parser = XPathRegexParser)]
    pub xpath_regex: Option<Profile>,
    /// The precision of an `xsd:integer`/`xsd:decimal` quotient in the request's
    /// `WHERE` clauses and expressions — identical to `query --division`. Omitted,
    /// exact when terminating or eighteen digits rounded half to even.
    #[arg(long, value_name = "POLICY", value_parser = crate::query::parse_division)]
    pub division: Option<purrdf_sparql_eval::DivisionPolicy>,
    /// Named-graph lifetime: remember-empty retains empty slots until DROP;
    /// implicit withdraws a graph when its last physical row is removed.
    #[arg(long, value_name = "MODE", default_value = "remember-empty", value_parser = crate::update::parse_graph_existence)]
    pub graph_existence: purrdf_core::GraphExistenceMode,
    /// The SPARQL UPDATE text.
    pub update: String,
}

// The arguments of the `Reason` subcommand, kept out of the enum so the
// derive-generated builder functions stay small in an unoptimized build.
#[derive(clap::Args, Debug)]
pub(crate) struct ReasonArgs {
    /// Independent YAML-LD Basic options for one premise RDF import; repeatable.
    #[arg(long, value_name = "IRI=PATH", requires = "imports")]
    pub import_yamlld_input_options: Vec<String>,
    /// Closed version-one YAML-LD Basic input-options JSON file, for primary IN only.
    /// Imports keep their current input controls and existing --from policy.
    #[arg(long, value_name = "PATH")]
    pub yamlld_input_options: Option<PathBuf>,
    /// The entailment regime to close under.
    #[arg(long, value_enum)]
    pub regime: CliRegime,
    /// RIF-in-XML rule document for `rif`; required by that regime and
    /// refused for every other (their rule table is the specification's).
    #[arg(long, value_name = "FILE")]
    pub rules: Option<PathBuf>,
    /// Surface the reasoning report: bare writes it to stderr,
    /// `--report=PATH` writes it to PATH.
    #[allow(clippy::option_option)]
    #[arg(long, value_name = "PATH", num_args = 0..=1, require_equals = true)]
    pub report: Option<Option<PathBuf>>,
    /// Permit exactly `N` facts in each evaluation store — one per graph of the input,
    /// holding its triples, the regime's axioms and every conclusion — for the `rdf`,
    /// `rdfs`, `owl-rl` and `d` regimes; one more fails the run (exit 1) naming the limit
    /// and the numbers. Omitted, no logical ceiling is applied. The limit can only refuse:
    /// a run it admits writes exactly the closure a larger limit would.
    #[arg(long = "max-stored-facts", value_name = "N")]
    pub max_stored_facts: Option<u64>,
    /// Permit exactly `N` join steps — candidate solutions the rule bodies enumerate —
    /// for the `rdf`, `rdfs`, `owl-rl` and `d` regimes; one more fails the run (exit 1)
    /// naming the limit and the numbers. Omitted, no logical ceiling is applied.
    #[arg(long = "max-join-steps", value_name = "N")]
    pub max_join_steps: Option<u64>,
    /// Permit exactly `BYTES` bytes of interned term spellings in each evaluation
    /// store for the `rdf`, `rdfs`, `owl-rl` and `d` regimes; one more fails the run
    /// (exit 1) naming the limit and the numbers. Omitted, no logical ceiling is applied.
    #[arg(long = "max-term-arena-bytes", value_name = "BYTES")]
    pub max_term_arena_bytes: Option<u64>,
    /// An `owl:imports` the premise declares, resolved to a local document:
    /// repeatable, `IRI=FILE`, followed transitively. OWL 2 defines an ontology's
    /// imports closure to BE the ontology, so the closure is materialized over the
    /// premise merged with every imported document. PurRDF fetches nothing: an
    /// `owl:imports` no pair resolves, that does not name the premise document itself
    /// (its `file://` retrieval IRI or `--base`), and whose ontology the premise does
    /// not already hold, is refused by name (exit 1), and a pair the closure never
    /// reaches is refused as unused (exit 2). The premise's imports are the
    /// `owl:imports` on its own IRI, on an `owl:Ontology` header, on a
    /// `sh:ShapesGraph`, or on a node naming one of those as its `owl:versionIRI`; any
    /// other is a premise triple. The IRI half must be ABSOLUTE.
    #[arg(long = "import", value_name = "IRI=FILE")]
    pub imports: Vec<String>,
    /// Input format override (the input and every `--import` document); inferred from
    /// each path's extension when omitted.
    #[arg(long, value_enum)]
    pub from: Option<CliRdfFormat>,
    /// Output format override; inferred from the output extension when omitted.
    #[arg(long, value_enum)]
    pub to: Option<CliRdfFormat>,
    /// Base IRI, on BOTH legs. A relative IRI in the input resolves against it
    /// while parsing, and a target syntax that can write a base directive
    /// (turtle, trig, rdfxml, jsonld, yamlld) emits it as the closure document's
    /// base and relativizes against it. When omitted, a filesystem input still
    /// parses under its own `file://` retrieval IRI; stdin has none, so a
    /// relative IRI there is an error.
    #[arg(long, value_name = "IRI", value_parser = parse_base_iri)]
    pub base: Option<String>,
    /// Input path `IN`, or `-` for stdin (which requires `--from`).
    #[arg(value_name = "IN", default_value = "-")]
    pub input: String,
    /// Output path `OUT`, or `-` for stdout (which requires `--to`).
    #[arg(value_name = "OUT", default_value = "-")]
    pub output: String,
}

// The arguments of the `Consistency` subcommand, kept out of the enum so the
// derive-generated builder functions stay small in an unoptimized build.
#[derive(clap::Args, Debug)]
pub(crate) struct ConsistencyArgs {
    /// Independent YAML-LD Basic options for one premise RDF import; repeatable.
    #[arg(long, value_name = "IRI=PATH", requires = "imports")]
    pub import_yamlld_input_options: Vec<String>,
    /// Closed version-one YAML-LD Basic input-options JSON file, for primary IN only.
    /// Imports keep their current input controls and existing --from policy.
    #[arg(long, value_name = "PATH")]
    pub yamlld_input_options: Option<PathBuf>,
    /// Also record the run's PROOF TERM and print it after the certificate.
    ///
    /// Opt-in, and it costs what it records: the completion graph of every tableau run
    /// the decision made. Without it nothing is recorded and the run is exactly the one
    /// this command has always made — the verdict and the certificate are byte-identical
    /// either way, because recording is an observation the reasoner makes of itself
    /// rather than a lever it reads.
    ///
    /// The document is a `purrdf-dl-proof 1` block: a header derived from the term, then
    /// the term's own canonical bytes as lowercase hex. `--check-proof` verifies one.
    #[arg(long)]
    pub proof: bool,
    /// CHECK a `purrdf-dl-proof 1` document at PATH against THIS ontology, this question
    /// and this run's own answer, printing a `purrdf-dl-proof-check 1` report.
    ///
    /// Nothing about the check trusts the producer: the ontology is the one named on this
    /// command line, the question is re-derived here, and the claims are read out of this
    /// run's own answer. A proof for a different ontology, or a proof of a different
    /// answer, is refused. A document reading `availability not-recorded` is refused too,
    /// by name — an answer nobody asked to record is never presented as a verified one.
    #[arg(long, value_name = "PATH")]
    pub check_proof: Option<PathBuf>,
    /// Narrow the per-decision round cap the ontology's own size already derives;
    /// `0` (the default) applies no narrowing and runs under the derived cap alone.
    /// This can only TIGHTEN the cap, never loosen it — mirrors the `step_cap`
    /// parameter [`purrdf_validate::regime::consistency_to_string`] takes, so a
    /// caller narrowing here narrows the exact same knob the Python/WASM/C-ABI hosts
    /// do. A run this narrows into its cap answers `unknown` (exit 3) rather than
    /// `false`, never the reverse.
    #[arg(long, value_name = "N", default_value_t = 0)]
    pub step_cap: u32,
    /// Narrow the per-decision WORK cap the ontology's own size already derives; `0`
    /// (the default) applies no narrowing and runs under the derived cap alone. Like
    /// `--step-cap` this can only TIGHTEN, and it mirrors the `work_cap` parameter
    /// [`purrdf_validate::regime::consistency_to_string`] takes.
    ///
    /// It bounds what `--step-cap` structurally cannot. A round is a PASS over the
    /// completion graph rather than a unit of cost, so an ontology can make every
    /// round enormously more expensive without making the search take more rounds —
    /// one individual co-typed with several equivalence-defined classes does exactly
    /// that, and used to grind while the certificate reported a few percent of the
    /// round budget. This cap counts the matcher, scan, closure and clone work
    /// itself, and a run that reaches it answers `unknown` (exit 3) with `work` equal
    /// to `work-budget` in its certificate.
    #[arg(long, value_name = "N", default_value_t = 0)]
    pub work_cap: u32,
    /// An `owl:imports` the ontology declares, resolved to a local document:
    /// repeatable, `IRI=FILE`, followed transitively. OWL 2 defines an ontology's
    /// imports closure to BE the ontology, so consistency is decided for the ontology
    /// merged with every imported document, and the certificate names
    /// `ontology-import-resolved`. PurRDF fetches nothing: an `owl:imports` no pair
    /// resolves, that does not name the input document itself (its `file://` retrieval
    /// IRI or `--base`), and whose ontology the input does not already hold, is refused
    /// by name (exit 1) rather than decided over a smaller ontology, and a pair the
    /// closure never reaches is refused as unused (exit 2). The input's imports are the
    /// `owl:imports` on its own IRI, on an `owl:Ontology` header, on a
    /// `sh:ShapesGraph`, or on a node naming one of those as its `owl:versionIRI`; any
    /// other is an ontology triple. The IRI half must be ABSOLUTE. `--proof` records,
    /// and `--check-proof` checks, a proof over that merged ontology.
    #[arg(long = "import", value_name = "IRI=FILE")]
    pub imports: Vec<String>,
    /// Input format override (the input and every `--import` document); inferred from
    /// each path's extension when omitted.
    #[arg(long, value_enum)]
    pub from: Option<CliRdfFormat>,
    /// Base IRI for resolving relative IRIs while parsing the input. A PARSE
    /// base only: this command answers with a verdict and a certificate rather
    /// than a document, so there is no serializer for one to reach.
    #[arg(long, value_name = "IRI", value_parser = parse_base_iri)]
    pub base: Option<String>,
    /// Input path `IN`, or `-` for stdin (which requires `--from`).
    #[arg(value_name = "IN", default_value = "-")]
    pub input: String,
}

// The arguments of the `Project` subcommand, kept out of the enum so the
// derive-generated builder functions stay small in an unoptimized build.
#[derive(clap::Args, Debug)]
pub(crate) struct ProjectArgs {
    /// Closed version-one YAML-LD Basic input-options JSON file, for primary IN only.
    /// Projection configuration and assets keep their existing input policy.
    #[arg(long, value_name = "PATH")]
    pub yamlld_input_options: Option<PathBuf>,
    /// Closed projection carrier profile.
    #[arg(long, value_enum)]
    pub profile: CliProjectionProfile,
    /// Profile-tagged mandatory JSON configuration path, or `-` for stdin.
    #[arg(long, value_name = "PATH")]
    pub config: String,
    /// Canonical payload-only USTAR path for attached RO-Crate output.
    #[arg(long, value_name = "PATH")]
    pub assets: Option<String>,
    /// Input RDF/pack format override; inferred from the input extension when omitted.
    #[arg(long, value_enum)]
    pub from: Option<CliRdfFormat>,
    /// Base IRI for resolving relative IRIs while parsing input RDF. A PARSE
    /// base only: the output is a carrier archive rather than an RDF document,
    /// so no serializer leg reads it.
    #[arg(long, value_name = "IRI", value_parser = parse_base_iri)]
    pub base: Option<String>,
    /// Input path `IN`, or `-` for stdin (which requires `--from`).
    #[arg(value_name = "IN", default_value = "-")]
    pub input: String,
    /// Canonical USTAR output path `OUT`, or `-` for stdout.
    #[arg(value_name = "OUT", default_value = "-")]
    pub output: String,
}

// The arguments of the `Lift` subcommand, kept out of the enum so the
// derive-generated builder functions stay small in an unoptimized build.
#[derive(clap::Args, Debug)]
pub(crate) struct LiftArgs {
    /// Bidirectional carrier profile; OBO Graphs and SKOS are intentionally absent.
    #[arg(long, value_enum)]
    pub profile: CliLiftProfile,
    /// Profile-tagged mandatory JSON configuration path, or `-` for stdin.
    #[arg(long, value_name = "PATH")]
    pub config: String,
    /// Native RDF output syntax.
    #[arg(long, value_enum)]
    pub to: CliNativeRdfFormat,
    /// Base IRI the RDF SERIALIZER writes as the output document's base and
    /// relativizes against, on a `--to` syntax that can express one (turtle,
    /// trig, rdfxml, jsonld, yamlld). `lift` reads a USTAR carrier archive
    /// rather than an RDF document, so there is no parse leg for a base to feed
    /// and no `file://` retrieval IRI is derived for the input.
    #[arg(long, value_name = "IRI", value_parser = parse_base_iri)]
    pub base: Option<String>,
    /// Canonical USTAR input path `IN`, or `-` for stdin.
    #[arg(value_name = "IN", default_value = "-")]
    pub input: String,
    /// RDF output path `OUT`, or `-` for stdout.
    #[arg(value_name = "OUT", default_value = "-")]
    pub output: String,
}

// The arguments of the `Validate` subcommand, kept out of the enum so the
// derive-generated builder functions stay small in an unoptimized build.
// Each bool is an independent command-line switch, not a state machine; the fields
// were already these switches when they sat inline in the enum variant.
#[allow(clippy::struct_excessive_bools)]
#[derive(clap::Args, Debug)]
pub(crate) struct ValidateArgs {
    /// Independent YAML-LD Basic options for one declared RDF import; repeatable.
    #[arg(long, value_name = "IRI=PATH", requires_all = ["import", "shapes"], conflicts_with = "shapes_product")]
    pub import_yamlld_input_options: Vec<String>,
    /// Closed version-one YAML-LD Basic input-options JSON file, for primary IN only.
    /// Shapes, products, imports and change documents keep their existing policy.
    #[arg(long, value_name = "PATH")]
    pub yamlld_input_options: Option<PathBuf>,
    /// Independent YAML-LD Basic input options for the root shapes document only.
    #[arg(
        long,
        value_name = "PATH",
        requires = "shapes",
        conflicts_with = "shapes_product"
    )]
    pub shapes_yamlld_input_options: Option<PathBuf>,
    /// The SHACL shapes graph `FILE`, or `-` for stdin (which requires `--shapes-from`).
    /// Exactly one of this and `--shapes-product` is required: they are two spellings of
    /// the same input, a document to parse or a preparation to restore.
    #[arg(
        long,
        value_name = "FILE",
        required_unless_present = "shapes_product",
        conflicts_with = "shapes_product"
    )]
    pub shapes: Option<String>,
    /// A PREPARED SHACL product `FILE` written by `purrdf shacl pack`, restored instead of
    /// parsing a shapes document. The product carries its own shapes graph, the base it was
    /// parsed under, its prefix map, its `sh:shapesGraph` IRI and its box-role vocabulary, so
    /// `--shapes-from`, `--shapes-graph`, `--shapes-base`, `--import` and
    /// `--box-role-vocab` name a parse that does not happen here and are refused by name
    /// rather than accepted and ignored.
    ///
    /// The bytes are UNTRUSTED: the product's stage id, profile and full input binding are
    /// checked before any of it reaches the validator, and a mismatch is refused on a named
    /// dimension (written to stderr as `shacl dimension <label>`) rather than validated
    /// under the wrong configuration. `purrdf shacl explain` reads that binding back
    /// without admitting it.
    #[arg(long = "shapes-product", value_name = "FILE")]
    pub shapes_product: Option<String>,
    /// Require `--shapes-product` to be the product whose INPUT BINDING is `HEX` — the
    /// 64 hexadecimal digits `purrdf shacl explain` prints on its `identity-digest`
    /// line, passed back unchanged. The restore is refused before anything is decoded
    /// when the product carries a different binding, so a consumer that names the
    /// wrong file learns it here instead of receiving a well-formed report about a
    /// shapes graph nobody asked about.
    ///
    /// Everything else `--shapes-product` checks is a question about THIS PROCESS —
    /// its build, its registries, its class analysis. This is the one question about
    /// the artifact, and only the caller can ask it: the product cannot know which
    /// product was wanted. Without it the wrong product validates silently.
    ///
    /// Refused against `--shapes`: a shapes DOCUMENT has no prepared binding to
    /// require, and a flag whose whole job is to fail closed must never be the flag
    /// that silently did nothing.
    #[arg(long = "expect-identity", value_name = "HEX")]
    pub expect_identity: Option<String>,
    /// Restore `--shapes-product` from its carried shapes DATASET, re-deriving the
    /// preparation rather than admitting its memo — the forward-compatibility path
    /// for a stage id this build does not recognize.
    ///
    /// Without this flag, `--shapes-product` refuses such a product on `shacl
    /// dimension stage-id` and names this flag as the remedy on stderr. With it, no
    /// RDF text is parsed and no file other than the product itself is read: the
    /// shapes dataset travels inside the product under its own digests, and this
    /// re-derives the shapes graph from it.
    ///
    /// Also accepted, and does the identical work, when the product's stage id IS
    /// one this build knows — rebuilding a CURRENT product re-derives from the same
    /// carried dataset admission would restore a memo of, so the two routes reach
    /// the byte-identical report. This flag is a second DOOR onto one product, never
    /// a second, divergent answer.
    ///
    /// Composes with `--expect-identity`: the two ask different questions — which
    /// restore strategy to use, and which artifact was meant — and both are
    /// answered in full. The expectation is still checked FIRST, exactly as it is
    /// without this flag, so a product that is not the one required is refused on
    /// `shapes-graph` before anything is re-derived; `--rebuild` bypasses the memo,
    /// never the binding a caller required.
    ///
    /// Refused against `--shapes`: a shapes DOCUMENT has no memo to skip and no
    /// carried dataset to re-derive from — it is parsed on this run either way.
    #[arg(long)]
    pub rebuild: bool,
    /// Shapes-graph format override; inferred from the shapes path's extension when
    /// omitted. Whatever the syntax, the shapes DOCUMENT's own declarations travel with
    /// its graph: the prefix map its codec recorded — Turtle's and TriG's
    /// `@prefix`/`PREFIX`, RDF/XML's `xmlns` — is the fallback prefix environment for
    /// SHACL-SPARQL and SHACL-AF queries, and the base it declares (`@base`, a root
    /// `xml:base`, a JSON-LD `@base`) is its own IRI for `owl:imports`. So the same
    /// shapes graph written in Turtle, TriG or RDF/XML validates identically. A syntax
    /// that declares no prefixes (N-Triples, N-Quads, TriX, HexTuples, JSON-LD, YAML-LD,
    /// a pack, GTS) has no fallback, and its queries declare their own `sh:prefixes`.
    #[arg(long = "shapes-from", value_enum)]
    pub shapes_from: Option<CliRdfFormat>,
    /// Expose the shapes graph to SHACL-SPARQL paths as a named graph under this IRI,
    /// overriding a `sh:shapesGraph` the shapes document declares. PurRDF mints no
    /// vocabulary IRIs, so there is no default: without this flag and without a
    /// `sh:shapesGraph` declaration the shapes graph is simply not exposed. A relative
    /// value resolves against the shapes document's own base — the same base the
    /// `sh:shapesGraph` it overrides would resolve against — and is refused when the
    /// shapes graph has none (stdin, or a container).
    #[arg(long = "shapes-graph", value_name = "IRI")]
    pub shapes_graph: Option<String>,
    /// Base IRI the SHAPES document's relative IRI references resolve against, in place
    /// of its `file://` retrieval IRI — the same flag `shacl pack --base` is, for the
    /// shapes document `validate --shapes` parses. It is also the shapes document's own
    /// IRI for `owl:imports`: an import of it names the document being read, so it needs
    /// no `--import`. An `@base` inside the document still wins over it there, as Turtle
    /// specifies. `--shapes-graph` resolves against it too. Stdin has no retrieval IRI,
    /// so this is the only base a `--shapes -` document can have.
    ///
    /// Refused against `--shapes-product`, which recorded the base it was packed under,
    /// and against a pack or GTS shapes container, which stores resolved IRIs and has no
    /// base to set.
    #[arg(long = "shapes-base", value_name = "IRI", value_parser = parse_base_iri)]
    pub shapes_base: Option<String>,
    /// Resolve an `owl:imports` in the shapes graph to a LOCAL document: the ontology
    /// IRI the shapes document imports, then the file that is it. Repeatable, and
    /// followed transitively — an imported document's own `owl:imports` are resolved
    /// from the same table. PurRDF ships no HTTP client and fetches nothing, so an
    /// import is only ever the document the operator named. An import of the shapes
    /// document's own IRI (`--shapes-base`, its `file://` retrieval IRI, or `@base`), of a
    /// graph already IN the shapes graph (`<X> a owl:Ontology`, `<X> a sh:ShapesGraph`,
    /// or an ontology whose `owl:versionIRI` is `<X>`) needs no pair. Only an
    /// `owl:imports` on the shapes document's own IRI, on an `owl:Ontology` header, on a
    /// `sh:ShapesGraph` (`sh:RulesGraph` and subclasses included), or on a node naming
    /// one of those as its `owl:versionIRI` is an import; on any other node it is data (a
    /// node that is only a `sh:DataGraph`, and SHACL's
    /// `sh:prefixes/owl:imports*/sh:declare` prefix edges, among them). The data
    /// graph's own `owl:imports` are never enacted. Any import no pair resolves
    /// is refused by name (exit 1) rather than validated as if the shapes graph were
    /// complete, and a pair the closure never reaches is refused as unused (exit 2).
    ///
    /// The same pairs resolve the DATA graph's `sh:shapesGraph` links (SHACL 1.2 Core
    /// section 6.4): a `sh:shapesGraph` on the data document's own IRI (`--base` or its
    /// `file://` retrieval IRI) or on a `sh:DataGraph` node names a graph that is folded
    /// into the shapes graph exactly as an import is — version IRI, own `owl:imports`
    /// and all — or refused by name (exit 1). On any other node it is data. A
    /// `--shapes-product` cannot take a graph in, so a link it does not hold is refused.
    #[arg(long, value_name = "IRI=FILE")]
    pub import: Vec<String>,
    /// The caller-supplied graph-box role vocabulary NAMESPACE — the SAME namespace
    /// `purrdf shacl pack --box-role-vocab` records, deriving the six term IRIs
    /// `purrdf_shapes::model::BoxRoleVocab::for_namespace` mints by concatenation
    /// (`graphBoxRole`, `boxABox`, `boxTBox`, `boxRBox`, `boxCBox`, `boxConfigBox`).
    /// PurRDF mints no vocabulary IRIs, so there is no default: without this flag
    /// the box-role annotation feature is simply INACTIVE — shapes parse fine, and
    /// no role annotation is collected or stamped on a validation result.
    ///
    /// Refused against `--shapes-product`: a product already recorded the
    /// vocabulary (or its deliberate absence) it was packed under, which its
    /// identity binds, so it cannot be changed without re-preparing. Pass
    /// `--box-role-vocab` to `purrdf shacl pack` instead, and re-pack.
    #[arg(long = "box-role-vocab", value_name = "NS")]
    pub box_role_vocab: Option<String>,
    /// A severity IRI in the conformance-disallow set: a result whose severity is in
    /// the set makes the data non-conforming — the report's `sh:conforms` and every
    /// nested `sh:node` / `sh:not` / `sh:and` / `sh:or` / `sh:xone` /
    /// `sh:qualifiedValueShape` check alike — and a result whose severity is not in it
    /// is reported without blocking. Repeatable; the set is exactly the IRIs named.
    /// Omitted, the set is SHACL's default, `sh:Violation`, `sh:Warning` and
    /// `sh:Info` (`sh:Debug` and `sh:Trace` are "not a constraint violation"). A
    /// non-default set is echoed in the report as `sh:conformanceDisallows`. Each
    /// value must be an absolute IRI, for example
    /// `http://www.w3.org/ns/shacl#Violation`; any IRI is a severity, so a custom
    /// one blocks exactly when it is named here.
    #[arg(long = "conformance-disallows", value_name = "IRI")]
    pub conformance_disallows: Vec<String>,
    /// SHACL 1.2 Core §6.3's `subClassOfInShapesGraph`: read the shapes graph's
    /// `rdfs:subClassOf` triples, in addition to the data graph's, wherever SHACL
    /// type decides class membership — `sh:targetClass`, implicit class targets,
    /// `sh:class`, `sh:rootClass` and `shnex:instancesOf`. Off by default, as the
    /// specification's default is the data graph alone. Only class membership
    /// changes: the shapes graph's triples do not become data-graph triples, and
    /// `rdf:type` triples are still read from the data graph only.
    #[arg(long = "subclass-of-in-shapes-graph")]
    pub subclass_of_in_shapes_graph: bool,
    /// Data-graph format override; inferred from the input extension when omitted.
    #[arg(long, value_enum)]
    pub from: Option<CliRdfFormat>,
    /// Base IRI for resolving relative IRIs while parsing the DATA graph. The shapes
    /// graph is a separate document and resolves against its OWN `file://` retrieval
    /// IRI, `--shapes-base`, or its own `@base`, so this flag never silently retargets
    /// it. A PARSE
    /// base only: the validation report is a graph the engine mints with absolute
    /// terms, and it is serialized with no base rather than under this one.
    #[arg(long, value_name = "IRI", value_parser = parse_base_iri)]
    pub base: Option<String>,
    /// The rows ADDED to `IN`: the insert half of a change set, as a document in any
    /// input syntax. Naming either half takes this run down the INCREMENTAL lane —
    /// the engine expands the change into the focus nodes whose verdict it can move
    /// and re-validates only those, instead of validating the merged graph whole.
    ///
    /// **The report then describes the AFFECTED focus nodes, not the whole graph.**
    /// `shacl conforms true` on this lane means the change introduced no violation,
    /// not that `IN` plus the change conforms — a pre-existing violation at a node
    /// the change cannot reach is not re-reported, which is the entire saving. For
    /// those affected nodes the results are identical, and in the identical order, to
    /// what a full validation of the merged graph reports about them.
    ///
    /// A shapes graph that reads through SPARQL query text has no bounded change
    /// footprint, and such a run validates the merged graph in FULL rather than
    /// under-reporting. Which of the two happened is always written to stderr as a
    /// `shacl change-expansion bounded N` or `shacl change-expansion everything
    /// <reason>` line, so the scope of a verdict is never guessed at.
    ///
    /// With neither half named, this command behaves exactly as it did before the
    /// flag existed.
    #[arg(long, value_name = "FILE")]
    pub changes: Option<String>,
    /// Independent YAML-LD Basic input options for this change document only.
    #[arg(long, value_name = "PATH", requires = "changes")]
    pub changes_yamlld_input_options: Option<PathBuf>,
    /// The rows REMOVED from `IN`: the retract half of a change set, and the reason
    /// `--changes` alone would be half of one — a SHACL verdict moves when a row
    /// leaves the graph just as readily as when one joins it.
    ///
    /// Composes with `--changes`: a change set may add rows, remove rows, or both,
    /// and the expansion covers every focus node either direction can move. A row
    /// named here that `IN` does not carry retracts nothing, which is a no-op rather
    /// than an error — the same contract `remove` carries everywhere else in PurRDF.
    ///
    /// Takes the identical incremental lane `--changes` does; see it for what the
    /// resulting report does and does not describe.
    #[arg(long = "changes-removed", value_name = "FILE")]
    pub changes_removed: Option<String>,
    /// Independent YAML-LD Basic input options for this change document only.
    #[arg(long, value_name = "PATH", requires = "changes_removed")]
    pub changes_removed_yamlld_input_options: Option<PathBuf>,
    /// Change-document format override for `--changes` and `--changes-removed`;
    /// inferred from each path's extension when omitted. Both halves are read as the
    /// same syntax, because they are two halves of one change set.
    ///
    /// Refused when neither half is named: there would be no document for it to
    /// label, and a format flag that silently named nothing is the no-op this
    /// pipeline refuses everywhere else.
    #[arg(long = "changes-from", value_enum)]
    pub changes_from: Option<CliRdfFormat>,
    /// How to serialize the validation report: an RDF syntax for the SHACL results
    /// graph (the default, `ntriples`), or `sarif` for SARIF 2.1.0 JSON.
    #[arg(long, value_enum, default_value = "ntriples")]
    pub format: ValidateFormat,
    /// Bound the abstract execution steps every SHACL-SPARQL and SHACL-AF path in the
    /// validation charges, against ONE budget for the whole run. Inclusive; `0` trips at
    /// the first charge. Core constraint evaluation reads the IR directly and charges
    /// nothing, so a shapes graph with no SPARQL in it validates under any budget.
    #[arg(long, value_name = "UNITS")]
    pub fuel: Option<u64>,
    /// Wall-clock VALIDATION budget (`750ms`, `30s`, `1m30s`, `2h`). A trip writes no
    /// report, prints the governor receipt to stderr, and exits 3.
    #[arg(long, value_name = "DURATION", value_parser = crate::governors::parse_deadline)]
    pub deadline: Option<std::time::Duration>,
    /// Bound the largest intermediate solution bag, in cells (rows × columns), across
    /// every SPARQL path the validation runs.
    #[arg(long, value_name = "CELLS")]
    pub max_intermediate_cells: Option<u64>,
    /// Bound the bytes minted into the per-validation scratch arena.
    #[arg(long, value_name = "BYTES")]
    pub max_scratch_bytes: Option<u64>,
    /// Bound the requests a `SERVICE` clause in a SHACL-SPARQL constraint issues.
    #[arg(long, value_name = "REQUESTS")]
    pub max_remote_requests: Option<u64>,
    /// Bound logical user-function depth. The default is thirty-two.
    #[arg(long, value_name = "DEPTH", conflicts_with = "unlimited_udf_depth")]
    pub max_udf_depth: Option<u64>,
    /// Remove the logical user-function depth ceiling.
    #[arg(long, conflicts_with = "max_udf_depth")]
    pub unlimited_udf_depth: bool,
    /// Decline every ceiling AND all accounting, rather than metering the validation
    /// against ceilings nothing can reach. Combines with `--deadline`; refused beside
    /// any numeric ceiling.
    #[arg(long)]
    pub no_ceiling: bool,
    /// Evaluate every pattern the validation decides — `sh:pattern` (with its
    /// `sh:flags`), and `REGEX`/`REPLACE` in SHACL-SPARQL targets, constraints and
    /// functions — under a dated native XPath pattern law: `xpath-2.0-2010-12-14` or
    /// `xpath-3.1-2017-03-21`, named exactly. Both admit backreferences; only 3.1 admits
    /// non-capturing groups and the `q` flag. A pattern the selected law does not
    /// define is reported as it always is, as a finding of the shape that declares it.
    /// A pattern or match that exceeds the native law's production resource limits
    /// fails the run (exit 1) with no report. Applies to `--shapes` and
    /// `--shapes-product` alike, and to the `--changes` lane. Omitted, the
    /// compatibility pattern engine runs, exactly as before this flag existed.
    #[arg(long, value_name = "PROFILE", value_parser = XPathRegexParser)]
    pub xpath_regex: Option<Profile>,
    /// Validate under one exact, dated SHACL law, named by its stable id:
    /// `shacl-rec-2017-07-20` (the 2017 Recommendation), `shacl-wd-2026-09-18` (the
    /// SHACL 1.2 working draft) or `shacl-ed-2026-10-16` (the data-shapes editor's draft
    /// the W3C SHACL 1.2 test suite is graded under). The id is decoded once, exactly,
    /// by `purrdf_validate::complete_profile`; an id it does not know is refused with
    /// its `unsupported-profile` status (exit 2), never mapped to a nearby edition.
    /// A dated law carries its own XPath pattern law, so `--xpath-regex` may only name
    /// that same law: `--shacl-profile shacl-ed-2026-10-16 --xpath-regex xpath-2.0-2010-12-14`
    /// is a usage error (exit 2). Applies to `--shapes` and `--shapes-product` alike
    /// (a product stores no SHACL law; the restore takes it from this request) and to
    /// the `--changes` lane. Omitted, the compatibility law runs, exactly as before this
    /// flag existed.
    #[arg(long = "shacl-profile", value_name = "ID")]
    pub shacl_profile: Option<String>,
    /// Select least (`lfp`) or greatest (`gfp`) fixed-point SHACL recursion.
    /// Requires both recursion limits. With all three flags omitted, recursive
    /// shapes are refused. Applies to shapes documents, products and changes.
    #[arg(long, value_name = "MODE")]
    pub recursion: Option<String>,
    /// Maximum number of shape and focus-node pairs in recursive validation.
    #[arg(long, value_name = "COUNT")]
    pub recursion_max_pairs: Option<u64>,
    /// Maximum number of fixed-point iterations in recursive validation.
    #[arg(long, value_name = "COUNT")]
    pub recursion_max_iterations: Option<u64>,
    /// Data-graph path `IN`, or `-` for stdin (which requires `--from`).
    #[arg(value_name = "IN", default_value = "-")]
    pub input: String,
    /// Report path `OUT`, or `-` for stdout (the default).
    #[arg(value_name = "OUT", default_value = "-")]
    pub output: String,
}

// The arguments of the `Shex` subcommand, kept out of the enum so the
// derive-generated builder functions stay small in an unoptimized build.
#[derive(clap::Args, Debug)]
pub(crate) struct ShexArgs {
    /// The ShEx schema `FILE`, or `-` for stdin (which requires `--schema-from`).
    #[arg(long, value_name = "FILE")]
    pub schema: String,
    /// Schema syntax override; inferred from the schema path's extension when omitted
    /// (`.shex`/`.shexc` → `shexc`, `.json`/`.shexj` → `shexj`).
    #[arg(long = "schema-from", value_enum)]
    pub schema_from: Option<CliShexFormat>,
    /// An `IMPORT` the schema declares, resolved to a local document: repeatable,
    /// `IRI=FILE`. PurRDF fetches nothing, so an import no pair resolves is refused by
    /// name rather than treated as an empty schema — and a pair the schema's import
    /// closure never reaches is refused too, rather than silently unused. Each imported
    /// document's syntax is inferred from its own extension. The IRI half must be
    /// ABSOLUTE — it is matched against the schema's `IMPORT` IRIs, which are, and it is
    /// the base its document parses under — and a relative or malformed one is refused
    /// against the argument before any document is opened.
    #[arg(long = "import", value_name = "IRI=FILE")]
    pub imports: Vec<String>,
    /// Data-graph path, or `-` for stdin (which requires `--from`).
    #[arg(long)]
    pub data: String,
    /// Bounded YAML-LD Basic input options for the data graph only.
    #[arg(long, value_name = "PATH")]
    pub yamlld_input_options: Option<PathBuf>,
    /// Data-graph format override; inferred from `--data`'s extension when omitted.
    #[arg(long, value_enum)]
    pub from: Option<CliRdfFormat>,
    /// Base IRI for the relative IRIs of the DATA graph and the MAP. It OVERRIDES the
    /// data graph's own `file://` retrieval IRI, and it is the only base the MAP can
    /// ever have (a shape map is command-line text, so it has no retrieval IRI) — which
    /// is why this flag is never inert here and never refused, even against a pack or
    /// GTS data source that cannot spend it. NOT the schema's: `--schema` is an independent
    /// document and resolves its relative IRIs — in BOTH syntaxes, since ShExJ is a
    /// JSON-LD dialect whose IRI-valued members are document-relative exactly as ShExC's
    /// IRIREFs are — against its own `file://` retrieval IRI, or its `BASE` directive.
    /// Each `--import`ed document likewise resolves against the import IRI.
    #[arg(long, value_name = "IRI", value_parser = parse_base_iri)]
    pub base: Option<String>,
    /// Evaluate every ShEx string-facet `PATTERN` (`/…/flags` in ShExC, `pattern` and
    /// `flags` in ShExJ) under a dated native XPath pattern law: `xpath-2.0-2010-12-14`
    /// or `xpath-3.1-2017-03-21`, named exactly. Both admit backreferences; only 3.1
    /// admits non-capturing groups and the `q` flag. A pattern the selected law does not
    /// define fails its facet, as it always does. A pattern or match that exceeds the
    /// native law's production resource limits fails the whole shape map (exit 1), with
    /// no result shape map written. Omitted, the compatibility pattern engine runs,
    /// exactly as before this flag existed.
    #[arg(long, value_name = "PROFILE", value_parser = XPathRegexParser)]
    pub xpath_regex: Option<Profile>,
    /// Maximum assignment-prefix states per ambiguous neighbourhood, including
    /// terminal cardinality checks. Exhaustion fails the whole shape map.
    #[arg(long, value_name = "COUNT", default_value_t = 200_000)]
    pub matcher_maximum_states: u64,
    /// The query shape map: `<node>@<shape>` associations separated by commas, where a
    /// node is `<iri>` / `_:label` / a Turtle literal / a triple-pattern selector
    /// (`{FOCUS <p> _}`, `{FOCUS a <C>}`, `{_ <p> FOCUS}`), and a shape is `START` or
    /// `<label>`. Its grammar admits no prefixed name, and a relative IRI in it resolves
    /// against `--base` alone; both are decided against the argument before any document
    /// is opened. A label the schema does not declare is a separate failure, and cannot
    /// be decided until the schema has been read.
    #[arg(value_name = "MAP")]
    pub map: String,
    /// Result-shape-map path `OUT`, or `-` for stdout (the default).
    #[arg(value_name = "OUT", default_value = "-")]
    pub output: String,
}

// The arguments of the `Describe` subcommand, kept out of the enum so the
// derive-generated builder functions stay small in an unoptimized build.
#[derive(clap::Args, Debug)]
pub(crate) struct DescribeArgs {
    /// Closed version-one YAML-LD Basic input-options JSON file, for primary IN only.
    #[arg(long, value_name = "PATH")]
    pub yamlld_input_options: Option<PathBuf>,
    /// A resource to describe: repeatable, and at least one is required. Several are
    /// described as ONE union subgraph (the same union `DESCRIBE <a> <b>` returns), not
    /// as several documents. A RELATIVE reference resolves against the base in force —
    /// the same base the data graph parses under, so `--iri alice` denotes what
    /// `<alice>` written inside the document denotes — and one with no base in scope is
    /// refused rather than silently matching nothing. An IRI the graph does not mention
    /// is a legitimate EMPTY description, not an error.
    #[arg(long = "iri", value_name = "IRI", required = true)]
    pub iris: Vec<String>,
    /// Input format override; inferred from the input extension when omitted.
    #[arg(long, value_enum)]
    pub from: Option<CliRdfFormat>,
    /// Output format override; inferred from the output extension when omitted.
    #[arg(long, value_enum)]
    pub to: Option<CliRdfFormat>,
    /// Base IRI, on THREE legs: relative IRIs in the input resolve against it while
    /// parsing, every `--iri` selector resolves against it, and a `--to` syntax that can
    /// write a base directive (turtle, trig, rdfxml, jsonld, yamlld) emits it as the
    /// description's base and relativizes against it. When omitted, a filesystem input
    /// is still parsed — and its `--iri` selectors resolved — under its own `file://`
    /// retrieval IRI. Because `--iri` is required and always resolves against it, this
    /// flag is never inert here and is never refused, even against a pack or GTS source
    /// whose own syntax could not spend it.
    #[arg(long, value_name = "IRI", value_parser = parse_base_iri)]
    pub base: Option<String>,
    /// Input path `IN`, or `-` for stdin (which requires `--from`).
    #[arg(value_name = "IN", default_value = "-")]
    pub input: String,
    /// Output path `OUT`, or `-` for stdout (which requires `--to`).
    #[arg(value_name = "OUT", default_value = "-")]
    pub output: String,
}

// The arguments of the `Rules` subcommand, kept out of the enum so the
// derive-generated builder functions stay small in an unoptimized build.
#[derive(clap::Args, Debug)]
pub(crate) struct RulesArgs {
    /// Independent YAML-LD Basic options for one declared RDF import; repeatable.
    #[arg(long, value_name = "IRI=PATH", requires_all = ["import", "shapes"], conflicts_with_all = ["srl", "check"])]
    pub import_yamlld_input_options: Vec<String>,
    /// Exact caller-supplied `xsd:dateTime` for every rule query's `NOW()`.
    /// Omitted, the native host-clock behavior is unchanged.
    #[arg(
        long,
        value_name = "XSD_DATE_TIME",
        allow_hyphen_values = true,
        conflicts_with = "check"
    )]
    pub now: Option<String>,
    /// Initial unsigned seed for the rule execution's query-seed sequence.
    /// Zero is a supplied seed; omitted, native entropy behavior is unchanged.
    #[arg(
        long,
        value_name = "U64",
        allow_hyphen_values = true,
        conflicts_with = "check"
    )]
    pub entropy_seed: Option<String>,
    /// The SHACL shapes graph `FILE` whose rules run (its default rule set), or `-` for
    /// stdin (which requires `--shapes-from`). Exactly one of this and `--srl` is
    /// required: a shapes graph and a SPARQL 1.2 RL rule set are two rule sets, and
    /// neither specification defines running them as one.
    #[arg(
        long,
        value_name = "FILE",
        required_unless_present = "srl",
        conflicts_with = "srl"
    )]
    pub shapes: Option<String>,
    /// Shapes-graph format override; inferred from the shapes path's extension when
    /// omitted.
    #[arg(long = "shapes-from", value_enum, requires = "shapes")]
    pub shapes_from: Option<CliRdfFormat>,
    /// Base IRI the SHAPES document's relative IRI references resolve against, in place
    /// of its `file://` retrieval IRI; also its own IRI for `owl:imports`. The same flag
    /// `validate --shapes-base` is.
    #[arg(
        long = "shapes-base",
        value_name = "IRI",
        value_parser = parse_base_iri,
        requires = "shapes"
    )]
    pub shapes_base: Option<String>,
    /// Expose the shapes graph to the SHACL-SPARQL rules as a named graph under this
    /// IRI, as `validate --shapes-graph` does: a `sh:SPARQLRule`'s `$shapesGraph` is
    /// pre-bound to it and `GRAPH $shapesGraph { … }` reads the shapes graph. PurRDF
    /// mints no vocabulary IRIs, so there is no default: without this flag
    /// `$shapesGraph` is an ordinary variable. A relative value resolves against the
    /// shapes document's base and is refused when it has none. A SPARQL 1.2 RL rule set
    /// has no shapes graph, so the flag requires `--shapes`.
    #[arg(long = "shapes-graph", value_name = "IRI", requires = "shapes")]
    pub shapes_graph: Option<String>,
    /// Select the dataset visible to SHACL SPARQL rules. The editor's draft law
    /// adds a named graph containing the original input without inferred triples.
    #[arg(long, value_enum, value_name = "LAW", requires = "shapes")]
    pub rule_dataset_law: Option<CliRuleDatasetLaw>,
    /// The SPARQL 1.2 RL rule-set `FILE`, or `-` for stdin.
    #[arg(long, value_name = "FILE")]
    pub srl: Option<String>,
    /// Base IRI the rule set's relative IRI references resolve against, in place of its
    /// `file://` retrieval IRI. Stdin has no retrieval IRI, so this is the only base a
    /// `--srl -` rule set can have.
    #[arg(
        long = "srl-base",
        value_name = "IRI",
        value_parser = parse_base_iri,
        requires = "srl"
    )]
    pub srl_base: Option<String>,
    /// Resolve an import of the rule source to a LOCAL document: an `owl:imports` of
    /// the shapes graph, or an `IMPORTS` of the SPARQL 1.2 RL rule set. Repeatable and
    /// followed transitively. PurRDF fetches nothing, so an import no pair resolves is
    /// refused by name (exit 1), and a pair the imports never reach is refused as
    /// unused (exit 2).
    #[arg(long, value_name = "IRI=FILE")]
    pub import: Vec<String>,
    /// Check the `--srl` rule set and evaluate NOTHING: no data graph is read and no
    /// rule runs. `LEVEL` is how far the check goes, each level including the ones
    /// before it: `syntax` (the SPARQL 1.2 RL grammar, the rule set and every document
    /// its imports read), `well-formed` (every rule, imported ones included, is well
    /// formed) or `stratified` (the combined rule set can be stratified — every static
    /// check a run applies before it evaluates). Bare `--check` is `--check=stratified`.
    /// On success one summary line goes to stdout; a refusal names the stage and exits 1.
    /// The data-graph, output, proof and limit flags configure an evaluation, which a
    /// check does not run, so they are refused beside it.
    #[arg(
        long,
        value_enum,
        value_name = "LEVEL",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "stratified",
        requires = "srl",
        conflicts_with_all = [
            "explain",
            "max_term_generating_rounds",
            "max_generated_terms",
            "max_stored_facts",
            "max_join_steps",
            "from",
            "to",
            "base",
            "input",
            "output",
        ]
    )]
    pub check: Option<CliSrlCheckLevel>,
    /// Write the PROOF of every inferred triple: bare writes it to stderr,
    /// `--explain=PATH` writes it to PATH. One block per inferred triple, in the
    /// output's order — `derived S P O .`, then `  rule R` and one `  premise S P O .`
    /// per fact the rule's body matched (a SHACL rule executed as one producer over the
    /// whole graph — every rule but a global SPARQL rule whose query is a conjunctive
    /// pattern — lists none), or `  data-block` for a SPARQL 1.2 RL data-block
    /// triple. Terms are N-Triples 1.2, with the blank-node labels of the evaluation.
    #[allow(clippy::option_option)]
    #[arg(long, value_name = "PATH", num_args = 0..=1, require_equals = true)]
    pub explain: Option<Option<PathBuf>>,
    /// Permit exactly `N` evaluation rounds that infer a term the evaluation graph did
    /// not hold; one more fails the run naming the limit, the numbers and the rules
    /// that inferred a new term last. Omitted, the limit is 16384 rounds: a rule
    /// stepping a value to 10,000 completes, and one counting with no bound is refused
    /// in well under a second. A rule set that needs more states it here.
    #[arg(long = "max-term-generating-rounds", value_name = "N")]
    pub max_term_generating_rounds: Option<u64>,
    /// Permit exactly `N` terms inferred beyond the input's; one more fails the run
    /// naming the budget and the numbers. Omitted, the budget is max(65536, 4 × T)
    /// for T distinct input terms: a rule set whose new terms multiply every
    /// iteration is refused within a few iterations. A rule set that needs more
    /// states it here.
    #[arg(long = "max-generated-terms", value_name = "N")]
    pub max_generated_terms: Option<u64>,
    /// Permit exactly `N` facts in the evaluation store — the data graph, a rule set's
    /// data and every inferred triple; one more fails the run naming the limit and the
    /// numbers. Omitted, no logical ceiling is applied.
    /// The limit can only refuse: a run it admits writes exactly the
    /// inference graph a larger limit would.
    #[arg(long = "max-stored-facts", value_name = "N")]
    pub max_stored_facts: Option<u64>,
    /// Permit exactly `N` join steps — candidate solutions the rule bodies enumerate;
    /// one more fails the run naming the limit and the numbers. Omitted, no logical
    /// ceiling is applied. It bounds a rule body that enumerates far more candidates than
    /// it infers triples.
    #[arg(long = "max-join-steps", value_name = "N")]
    pub max_join_steps: Option<u64>,
    /// Evaluate every pattern the rules decide — `REGEX`/`REPLACE` in a `sh:SPARQLRule`,
    /// a SHACL-AF function, a node expression or a SPARQL 1.2 RL filter or assignment,
    /// and `sh:pattern` in a rule's condition or filter shape — under a dated native
    /// XPath pattern law: `xpath-2.0-2010-12-14` or `xpath-3.1-2017-03-21`, named
    /// exactly. Both admit backreferences; only 3.1 admits non-capturing groups and the
    /// `q` flag. A pattern the selected law does not define behaves as an ill-formed
    /// pattern always does (an expression error, a nonconforming value). A pattern or
    /// match that exceeds the native law's production resource limits fails the run
    /// (exit 1) with no graph written. Omitted, the compatibility pattern engine runs,
    /// exactly as before this flag existed.
    #[arg(
        long,
        value_name = "PROFILE",
        value_parser = XPathRegexParser,
        conflicts_with = "check"
    )]
    pub xpath_regex: Option<Profile>,
    /// Data-graph format override; inferred from the input extension when omitted.
    #[arg(long, value_enum)]
    pub from: Option<CliRdfFormat>,
    /// Bounded YAML-LD Basic input options for the primary data graph only.
    #[arg(long, value_name = "PATH", conflicts_with = "check")]
    pub yamlld_input_options: Option<PathBuf>,
    /// Independent YAML-LD Basic input options for the root shapes document only.
    #[arg(long, value_name = "PATH", requires = "shapes", conflicts_with_all = ["srl", "check"])]
    pub shapes_yamlld_input_options: Option<PathBuf>,
    /// Output format override; inferred from the output extension when omitted.
    #[arg(long, value_enum)]
    pub to: Option<CliRdfFormat>,
    /// Base IRI, on BOTH legs of the data: a relative IRI in `IN` resolves against it
    /// while parsing, and a `--to` syntax that can write a base directive emits it as
    /// the inference graph's base and relativizes against it.
    #[arg(long, value_name = "IRI", value_parser = parse_base_iri)]
    pub base: Option<String>,
    /// Data-graph path `IN`, or `-` for stdin (which requires `--from`).
    #[arg(value_name = "IN", default_value = "-")]
    pub input: String,
    /// Output path `OUT`, or `-` for stdout (which requires `--to`).
    #[arg(value_name = "OUT", default_value = "-")]
    pub output: String,
}

// The arguments of the `NodeExpr` subcommand, kept out of the enum so the
// derive-generated builder functions stay small in an unoptimized build.
#[derive(clap::Args, Debug)]
pub(crate) struct NodeExprArgs {
    /// Independent YAML-LD Basic options for one declared RDF import; repeatable.
    #[arg(long, value_name = "IRI=PATH", requires = "import")]
    pub import_yamlld_input_options: Vec<String>,
    /// The shapes graph `FILE` carrying the expression, or `-` for stdin (which
    /// requires `--shapes-from`).
    #[arg(long, value_name = "FILE")]
    pub shapes: String,
    /// Shapes-graph format override; inferred from the shapes path's extension when
    /// omitted.
    #[arg(long = "shapes-from", value_enum)]
    pub shapes_from: Option<CliRdfFormat>,
    /// Base IRI the SHAPES document's relative IRI references resolve against, in place
    /// of its `file://` retrieval IRI.
    #[arg(long = "shapes-base", value_name = "IRI", value_parser = parse_base_iri)]
    pub shapes_base: Option<String>,
    /// Resolve an `owl:imports` in the shapes graph to a LOCAL document, as `validate
    /// --import` does.
    #[arg(long, value_name = "IRI=FILE")]
    pub import: Vec<String>,
    /// The expression node: an absolute IRI, or `_:LABEL` for a blank node the shapes
    /// document labels `_:LABEL`. An IRI that is the subject of no triple is a constant
    /// expression, evaluating to itself; a label the document never wrote is refused.
    #[arg(long, value_name = "IRI|_:LABEL")]
    pub expr: Option<String>,
    /// Name the expression by a walk: start from this node (an absolute IRI, or
    /// `_:LABEL`) and follow each `--expr-via` predicate in turn. Every step must reach
    /// exactly one value of the shapes graph; none or several is refused, naming the
    /// step and the count.
    #[arg(long = "expr-at", value_name = "IRI|_:LABEL", requires = "expr_via")]
    pub expr_at: Option<String>,
    /// One predicate (an absolute IRI) of the `--expr-at` walk. Repeatable, followed
    /// in the order given.
    #[arg(long = "expr-via", value_name = "IRI", requires = "expr_at")]
    pub expr_via: Vec<String>,
    /// The expression, inline, as a Turtle document read under the shapes document's
    /// prefixes and base (its own directives outrank them), e.g. `'[ sh:path ex:p ] .'`.
    /// Its blank nodes are standardized apart from the shapes document's.
    #[arg(long = "expr-turtle", value_name = "TURTLE")]
    pub expr_turtle: Option<String>,
    /// `--expr-turtle`, read from `FILE` (`-` is not accepted: stdin is `IN`'s or
    /// `--shapes`').
    #[arg(long = "expr-turtle-file", value_name = "FILE")]
    pub expr_turtle_file: Option<String>,
    /// The focus node: an absolute IRI, or any N-Triples 1.2 term (`"-3"^^<…>`,
    /// `_:b`, …). A blank node names the node the data document labels so.
    #[arg(long, value_name = "TERM")]
    pub focus: String,
    /// Bind a scope variable, read by `shnex:var "NAME"`: `NAME=TERM`, the term spelled
    /// as `--focus` is. Repeatable; a name bound twice, and the name `focusNode` (which
    /// SHACL 1.2 Node Expressions resolves to the focus node before the scope is
    /// searched), are refused, since neither binding could ever be read.
    #[arg(long, value_name = "NAME=TERM")]
    pub scope: Vec<String>,
    /// Exact dated SHACL law; omitted, preserves compatibility behavior.
    #[arg(long = "shacl-profile", value_name = "ID")]
    pub shacl_profile: Option<String>,
    /// Evaluate every pattern the expression decides — `sh:pattern` in a filter shape,
    /// and `REGEX`/`REPLACE` in a function call or a SPARQL-based expression — under a
    /// dated native XPath pattern law: `xpath-2.0-2010-12-14` or
    /// `xpath-3.1-2017-03-21`, named exactly. Both admit backreferences; only 3.1 admits
    /// non-capturing groups and the `q` flag. A pattern the selected law does not define
    /// behaves as an ill-formed pattern always does. A pattern or match that exceeds the
    /// native law's production resource limits fails the run (exit 1) with no output.
    /// Omitted, the compatibility pattern engine runs, exactly as before this flag
    /// existed.
    #[arg(long, value_name = "PROFILE", value_parser = XPathRegexParser)]
    pub xpath_regex: Option<Profile>,
    /// Data-graph format override; inferred from the input extension when omitted.
    #[arg(long, value_enum)]
    pub from: Option<CliRdfFormat>,
    /// Bounded YAML-LD Basic input options for the primary data graph only.
    #[arg(long, value_name = "PATH")]
    pub yamlld_input_options: Option<PathBuf>,
    /// Independent YAML-LD Basic input options for the root shapes document only.
    #[arg(long, value_name = "PATH", requires = "shapes")]
    pub shapes_yamlld_input_options: Option<PathBuf>,
    /// Base IRI for resolving relative IRIs while parsing the DATA graph.
    #[arg(long, value_name = "IRI", value_parser = parse_base_iri)]
    pub base: Option<String>,
    /// Data-graph path `IN`, or `-` for stdin (which requires `--from`).
    #[arg(value_name = "IN", default_value = "-")]
    pub input: String,
    /// Output path `OUT`, or `-` for stdout (the default).
    #[arg(value_name = "OUT", default_value = "-")]
    pub output: String,
}

/// The `shapes` subcommands.
#[derive(Subcommand, Debug)]
pub(crate) enum ShapesCommand {
    /// Certify a shapes graph, COLD: everything PurRDF can say about it before any data is
    /// validated, in one deterministic report.
    ///
    /// Six sections. `load`: the loader's own verdict — accepted, or the refusal it
    /// raised (an unknown `sh:` term, an ill-typed parameter, an unresolved function, a
    /// SHACL-SPARQL or SHACL-AF declaration that violates a syntax rule — every such
    /// violation, each with its rule id, whether or not a shape reaches it — or a
    /// pre-binding violation in a query a shape executes, …).
    /// `shacl-shacl`: every result of validating the shapes graph, as data, against the
    /// W3C's `shacl-shacl.ttl`, the shapes graph for shapes graphs; a result SHACL 1.2
    /// Core makes well-formed where that file still flags it (`sh:closed sh:ByTypes`, a
    /// list-valued `sh:nodeKind`, …) is marked `superseded NAME` and is not a finding.
    /// `functions`: which implementation every node-expression function call binds to —
    /// `native`, `custom`, `sparql-registered` or `host-extension`. `validators`: every
    /// validator the graph declares for a built-in constraint component (a vocabulary
    /// such as DASH gives SHACL Core components SPARQL validators), which the native
    /// implementation supersedes and never runs; never a finding. `unexecuted`: every
    /// query that violates a pre-binding restriction (a `MINUS`, a `VALUES`, an `AS ?var`
    /// for a pre-bound variable) and that nothing executes — a validator of a built-in
    /// component, a validator no use of its component selects, a `sh:SPARQLFunction`
    /// nothing calls — which the load accepts; each is a finding. `diagnostics`: every
    /// shape whose `sh:in` or `sh:xone` list is empty (`diagnostic in-minListLength|
    /// xone-minListLength SHAPE`) — a mandatory diagnostic: the graph is well-formed and
    /// validates, and each line is a finding. `unanchored-imports`:
    /// every `owl:imports` triple of the closure whose subject is no anchor of its
    /// document — not the IRI it was read or imported under, not an ontology header, not a
    /// shapes graph, not a node versioning one of those — so it is data and imported
    /// nothing (`unanchored SUBJECT OBJECT document -|<IRI>`); never a finding.
    ///
    /// Validation never pays for the `shacl-shacl.ttl` pass; this verb is where it is paid,
    /// on request.
    ///
    /// Exit codes follow `shacl verify`, the other certify verb: **0** when the report is
    /// clean — the loader accepted the graph, every `shacl-shacl` result is superseded, no
    /// unexecuted query violates a pre-binding restriction and no mandatory diagnostic
    /// applies.
    /// **1** when it carries a finding, and for a document that does not parse or an
    /// `owl:imports` no `--import` resolves; the report is still written when there is one.
    /// **2** for a usage error. `shapes lint clean true|false` and `shapes lint findings N`
    /// are always written to stderr.
    Lint {
        /// Independent YAML-LD Basic options for one declared RDF import; repeatable.
        #[arg(long, value_name = "IRI=PATH", requires = "import")]
        import_yamlld_input_options: Vec<String>,
        /// Bounded YAML-LD Basic input options for the root shapes document only.
        #[arg(long, value_name = "PATH")]
        yamlld_input_options: Option<PathBuf>,
        /// Shapes-graph format override; inferred from the path's extension when omitted.
        #[arg(long, value_enum)]
        from: Option<CliRdfFormat>,
        /// Base IRI the shapes document's relative IRI references resolve against, in place
        /// of its `file://` retrieval IRI.
        #[arg(long, value_name = "IRI", value_parser = parse_base_iri)]
        base: Option<String>,
        /// Resolve an `owl:imports` in the shapes graph to a LOCAL document, as `validate
        /// --import` does: the graph certified is the one validation would use.
        #[arg(long, value_name = "IRI=FILE")]
        import: Vec<String>,
        /// The graph-box role vocabulary NAMESPACE the loader is configured with, as
        /// `validate --box-role-vocab`.
        #[arg(long = "box-role-vocab", value_name = "NS")]
        box_role_vocab: Option<String>,
        /// The shapes-graph IRI the loader is configured with, as `validate
        /// --shapes-graph`; resolved against the document's base.
        #[arg(long = "shapes-graph", value_name = "IRI")]
        shapes_graph: Option<String>,
        /// Shapes-graph path `FILE`, or `-` for stdin (which requires `--from`).
        #[arg(value_name = "FILE", default_value = "-")]
        input: String,
        /// Report path `OUT`, or `-` for stdout (the default).
        #[arg(value_name = "OUT", default_value = "-")]
        output: String,
    },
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
#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ValidateFormat {
    /// The SHACL results graph as N-Triples (the default).
    #[value(name = "ntriples", alias = "nt", alias = "n-triples")]
    Ntriples,
    /// The SHACL results graph as Turtle.
    #[value(name = "turtle", alias = "ttl")]
    Turtle,
    /// The SHACL results graph as TriG.
    #[value(name = "trig")]
    Trig,
    /// The SHACL results graph as N-Quads.
    #[value(name = "nquads", alias = "nq", alias = "n-quads")]
    Nquads,
    /// The SHACL results graph as RDF/XML.
    #[value(name = "rdfxml", alias = "rdf", alias = "xml")]
    Rdfxml,
    /// The SHACL results graph as TriX.
    #[value(name = "trix")]
    Trix,
    /// The SHACL results graph as HexTuples.
    #[value(name = "hextuples", alias = "hext")]
    Hextuples,
    /// The SHACL results graph as JSON-LD.
    #[value(name = "jsonld", alias = "json-ld")]
    Jsonld,
    /// The SHACL results graph as YAML-LD.
    #[value(name = "yamlld", alias = "yaml-ld")]
    Yamlld,
    /// SARIF 2.1.0 JSON, for an editor or a code-scanning dashboard.
    #[value(name = "sarif")]
    Sarif,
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
#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CliShexFormat {
    /// ShExC, the compact syntax (`.shex`, `.shexc`).
    #[value(name = "shexc", alias = "shex", alias = "compact")]
    Shexc,
    /// ShExJ, the JSON wire format (`.shexj`, `.json`).
    #[value(name = "shexj", alias = "json")]
    Shexj,
}

/// The `pack` subcommands.
#[derive(Subcommand, Debug)]
pub(crate) enum PackCommand {
    /// Verify a pack container's full integrity — every section digest AND the
    /// canonical-identity digest, recomputed with the function that recorded it
    /// (format 1: the `purrdf-rdfc12` profile; format 2: the canonical line
    /// sequence), neither of which is an RDFC-1.0 digest. Prints the verified
    /// 64-hex digest and exits 0; a corrupt or non-pack input exits non-zero with
    /// a message.
    ///
    /// The ordinary read/reason paths already verify a pack on every open (nothing
    /// enters the pipeline unverified); this is the explicit surface for confirming a
    /// pack in isolation, without running a conversion or query.
    Verify {
        /// Pack path `IN`, or `-` for stdin.
        #[arg(value_name = "IN", default_value = "-")]
        input: String,
    },
}

/// The `shacl` subcommands: write a prepared shapes product, corroborate one, and read
/// back what one says it was compiled from.
#[derive(Subcommand, Debug)]
pub(crate) enum ShaclCommand {
    /// Parse a shapes graph, fold its `owl:imports` closure, prepare the result, and write
    /// the prepared product.
    ///
    /// The product carries the compiled model AND the shapes dataset it was derived from —
    /// the ROOT graph merged with every document `--import` resolved — both under the
    /// container's per-section SHA-256 and whole-container digest, plus the binding of every
    /// input it was compiled against: the base, the prefix map, the `sh:shapesGraph` IRI, the
    /// vocabulary configuration, the function/aggregate/property registries and the class
    /// catalog. Restoring it under different ones is REFUSED, not silently executed against a
    /// shapes graph nobody asked about.
    ///
    /// Byte-deterministic: two runs over the same document, base and import table produce
    /// identical bytes — no hash-iteration order, no wall clock and no randomness reach the
    /// writer.
    Pack {
        /// Independent YAML-LD Basic options for one declared RDF import; repeatable.
        #[arg(long, value_name = "IRI=PATH", requires = "import")]
        import_yamlld_input_options: Vec<String>,
        /// Bounded YAML-LD Basic input options for the root shapes document only.
        #[arg(long, value_name = "PATH")]
        yamlld_input_options: Option<PathBuf>,
        /// The shapes graph `FILE`, read as Turtle unless `--shapes-from` names another
        /// syntax. Its prefix map — the fallback prefix environment every SHACL-SPARQL and
        /// SHACL-AF query resolves against — is recorded in the product.
        #[arg(long, value_name = "FILE", required = true)]
        shapes: String,
        /// The shapes document's syntax; Turtle when omitted. The prefix map its codec
        /// records — Turtle's and TriG's `@prefix`/`PREFIX`, RDF/XML's `xmlns` — and the
        /// base it declares travel with it exactly as they do on `validate --shapes`, so
        /// one shapes graph packs to the same product whichever of those it is spelled in.
        #[arg(long = "shapes-from", value_enum)]
        shapes_from: Option<CliRdfFormat>,
        /// Base IRI the shapes document's relative IRI references resolve against, RECORDED
        /// in the product so a restore resolves them identically without the document.
        /// Omitted, the document's own `file://` retrieval IRI is derived — the same base
        /// `validate --shapes` parses it under.
        #[arg(long, value_name = "IRI", value_parser = parse_base_iri)]
        base: Option<String>,
        /// Resolve an `owl:imports` in the shapes graph to a LOCAL document: the ontology
        /// IRI the shapes document imports, then the file that is it. Repeatable, and
        /// followed transitively — an imported document's own `owl:imports` are resolved
        /// from the same table. PurRDF ships no HTTP client and fetches nothing, so an
        /// import is only ever the document the operator named. An import of the shapes
        /// document's own IRI (`--base`, its `file://` retrieval IRI, or `@base`), of a
        /// graph already IN the shapes graph (`<X> a owl:Ontology`, `<X> a sh:ShapesGraph`,
        /// or an ontology whose `owl:versionIRI` is `<X>`) needs no pair. Only an
        /// `owl:imports` on the shapes document's own IRI, on an `owl:Ontology` header, on a
        /// `sh:ShapesGraph` (`sh:RulesGraph` and subclasses included), or on a node naming
        /// one of those as its `owl:versionIRI` is an import; on any other node it is data (a
        /// node that is only a `sh:DataGraph`, and SHACL's
        /// `sh:prefixes/owl:imports*/sh:declare` prefix edges, among them). Any import no
        /// pair resolves is refused by name (exit 1) rather than packed as if the shapes graph were
        /// complete, exactly as `validate --shapes` refuses it, and a pair the closure never
        /// reaches is refused as unused (exit 2).
        #[arg(long, value_name = "IRI=FILE")]
        import: Vec<String>,
        /// RECORD the shapes graph as exposed under this IRI to SHACL-SPARQL paths,
        /// overriding a `sh:shapesGraph` the shapes document declares. PurRDF mints no
        /// vocabulary IRIs, so there is no default: without this flag and without a
        /// `sh:shapesGraph` declaration the product simply records no shapes graph, and
        /// `GRAPH $shapesGraph { … }` in a `sh:select` body binds no rows, exactly as it
        /// would restoring `validate --shapes` with neither. A relative value resolves
        /// against the shapes document's own base — the same base `--shapes-graph` resolves
        /// against on `validate --shapes`, and the same base a `sh:shapesGraph` declared in
        /// the document itself would resolve against — and is refused when the shapes
        /// graph's base cannot be derived (`--shapes -`).
        ///
        /// This is the ONE way to make a packed product and `validate --shapes
        /// --shapes-graph IRI` reach the identical verdict over a shapes graph whose
        /// SHACL-SPARQL bodies read `$shapesGraph`: the product's identity binds the IRI it
        /// was packed with, and `validate --shapes-product` restores exactly that binding —
        /// it has no `--shapes-graph` of its own to disagree with it.
        #[arg(long = "shapes-graph", value_name = "IRI")]
        shapes_graph: Option<String>,
        /// RECORD the caller-supplied graph-box role vocabulary NAMESPACE, deriving the
        /// six term IRIs `purrdf_shapes::model::BoxRoleVocab::for_namespace` mints by
        /// concatenation (`graphBoxRole`, `boxABox`, `boxTBox`, `boxRBox`, `boxCBox`,
        /// `boxConfigBox`). PurRDF mints no vocabulary IRIs of its own, so there is no
        /// default: without this flag the box-role annotation feature is simply
        /// INACTIVE — the shapes graph packs fine, and the product's `box-role-vocab`
        /// identity component records ABSENT, exactly as it always has.
        ///
        /// RECORDED into the product's identity, the same way `--shapes-graph` and
        /// `--base` are: a restore under a DIFFERENT namespace, or under none, is
        /// refused rather than silently validated with a different role feature than
        /// the one this product was packed under. This is the ONE way to make a packed
        /// product and `validate --shapes --box-role-vocab NS` reach the identical
        /// verdict over a shapes graph whose validation results the vocabulary
        /// annotates.
        #[arg(long = "box-role-vocab", value_name = "NS")]
        box_role_vocab: Option<String>,
        /// Product path `OUT`, or `-` for stdout.
        #[arg(long, value_name = "OUT", required = true)]
        out: String,
    },
    /// Corroborate a prepared product's shapes dataset against the identity it claims.
    ///
    /// The codec's COLD path, and deliberately not reachable from a restore: it
    /// canonicalizes the shapes graph's blank nodes, which can cost more than the shapes
    /// parse the product exists to eliminate. Prints the product's identity digest and
    /// exits 0; a refusal names its dimension on stderr and exits 1.
    Verify {
        /// Product path `IN`, or `-` for stdin.
        #[arg(value_name = "IN", default_value = "-")]
        input: String,
    },
    /// Print what a prepared product says it was compiled from, WITHOUT admitting it.
    ///
    /// Deterministic `key value` lines on stdout: the container format version, the
    /// preparation stage id and whether this build knows it, the identity digest and every
    /// labelled identity component, and the recorded parse inputs (base, `sh:shapesGraph`
    /// IRI, prefix map). This is what makes a named refusal actionable — a restore refused
    /// on `prefixes` is answered by reading which prefix map the product actually carries.
    Explain {
        /// Product path `IN`, or `-` for stdin.
        #[arg(value_name = "IN", default_value = "-")]
        input: String,
    },
    /// Compare two prepared products' declared identities, WITHOUT admitting either.
    ///
    /// `explain` answers "what does THIS product say it was compiled from"; `diff` is
    /// the same question over TWO products, answered once instead of by running
    /// `explain` twice and comparing the rendering by eye. This is what makes a
    /// restore refused on a named dimension actionable when the operator's next
    /// question is "which of these two products actually carries the input that
    /// changed" — printed as deterministic `key value` lines (`diff-count N`, then
    /// `diff <label> <value-in-a> <value-in-b>` for each differing component, in `A`'s
    /// own component order).
    ///
    /// Like `explain`, this never admits either product: it decodes each one's
    /// self-described identity and compares the two, so it works even when `A`, `B`,
    /// or both carry a preparation stage id this build does not recognize — the
    /// exact situation an operator reaches for a diff to make sense of.
    ///
    /// Exit codes: **0** when the two identities are identical (a decided, useful
    /// answer, the same way `verify` exits 0 when a product certifies). **1** when
    /// they differ — mirroring `verify`'s 0/success vs. 1/refused split, so a script
    /// can branch on `purrdf shacl diff A B` without parsing stdout, and a genuine
    /// non-difference stays the only exit that is silent. **2** for a usage error.
    Diff {
        /// The first product `A`.
        #[arg(value_name = "A")]
        a: String,
        /// The second product `B`.
        #[arg(value_name = "B")]
        b: String,
    },
}

/// Projection profiles accepted by `purrdf project`.
#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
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
    #[value(name = "croissant-1.1")]
    Croissant11,
    /// RO-Crate 1.3 research-object package.
    #[value(name = "ro-crate-1.3")]
    RoCrate13,
    /// DataCite Metadata Schema 4.6 package.
    #[value(name = "datacite-4.6")]
    DataCite46,
    /// DCAT 3 research-object package.
    #[value(name = "dcat-3")]
    Dcat3,
    /// Native RDF DCAT description view.
    #[value(name = "dcat-rdf")]
    DcatRdf,
    /// VoID dataset-description and linkset view.
    Void,
    /// Frictionless Data Package v1.
    #[value(name = "frictionless-data-package-1")]
    FrictionlessDataPackage1,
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
#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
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
    #[value(name = "croissant-1.1")]
    Croissant11,
    /// RO-Crate 1.3 research-object package.
    #[value(name = "ro-crate-1.3")]
    RoCrate13,
    /// DataCite Metadata Schema 4.6 package.
    #[value(name = "datacite-4.6")]
    DataCite46,
    /// DCAT 3 research-object package.
    #[value(name = "dcat-3")]
    Dcat3,
    /// Frictionless Data Package v1.
    #[value(name = "frictionless-data-package-1")]
    FrictionlessDataPackage1,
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
#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CliNativeRdfFormat {
    /// Turtle.
    #[value(alias = "ttl")]
    Turtle,
    /// TriG.
    Trig,
    /// N-Triples.
    #[value(alias = "nt", alias = "n-triples")]
    Ntriples,
    /// N-Quads.
    #[value(alias = "nq", alias = "n-quads")]
    Nquads,
    /// RDF/XML.
    #[value(alias = "rdf", alias = "xml")]
    Rdfxml,
    /// TriX.
    Trix,
    /// HexTuples.
    #[value(alias = "hext")]
    Hextuples,
    /// JSON-LD.
    #[value(alias = "json-ld")]
    Jsonld,
    /// YAML-LD.
    #[value(alias = "yaml-ld")]
    Yamlld,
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
#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CliSrlCheckLevel {
    /// The SPARQL 1.2 RL grammar, for the rule set and every document its imports read.
    Syntax,
    /// `syntax`, and every rule — imported ones included — is well formed.
    WellFormed,
    /// `well-formed`, and the combined rule set can be stratified.
    Stratified,
}

/// Explicit selection of the SHACL rule query dataset.
#[derive(Clone, Copy, Debug, clap::ValueEnum)]
pub(crate) enum CliRuleDatasetLaw {
    /// Preserve the compatibility dataset.
    Legacy,
    /// Make the original base graph available as `urn:graph:base`.
    #[value(name = "shacl12-ed-2026-11-23")]
    Shacl12Ed20261123,
}

impl CliRuleDatasetLaw {
    pub(crate) const fn law(self) -> purrdf::shapes::RuleDatasetLaw {
        match self {
            Self::Legacy => purrdf::shapes::RuleDatasetLaw::Legacy,
            Self::Shacl12Ed20261123 => purrdf::shapes::RuleDatasetLaw::Shacl12Ed20261123,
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
#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CliRdfFormat {
    /// Turtle.
    #[value(name = "turtle", alias = "ttl")]
    Turtle,
    /// TriG.
    #[value(name = "trig")]
    Trig,
    /// N-Triples.
    #[value(name = "ntriples", alias = "nt", alias = "n-triples")]
    Ntriples,
    /// N-Quads.
    #[value(name = "nquads", alias = "nq", alias = "n-quads")]
    Nquads,
    /// RDF/XML.
    #[value(name = "rdfxml", alias = "rdf", alias = "xml")]
    Rdfxml,
    /// TriX.
    #[value(name = "trix")]
    Trix,
    /// HexTuples.
    #[value(name = "hextuples", alias = "hext")]
    Hextuples,
    /// JSON-LD.
    #[value(name = "jsonld", alias = "json-ld")]
    Jsonld,
    /// YAML-LD.
    #[value(name = "yamlld", alias = "yaml-ld")]
    Yamlld,
    /// The native PurRDF pack container.
    // No explicit `#[value(name = ...)]`: clap's default kebab-case rendering of this
    // variant IS the pack container's clap spelling, so it is not re-declared as a
    // literal here — the identifier lives once, in `purrdf_rdf::PACK_EXTENSIONS`.
    Pack,
    /// Read GTS v1 or v2. With convert, write one committed GTS v2 segment.
    // Same rule as `Pack`: clap's kebab-case rendering IS the spelling, so the literal
    // lives once, in `purrdf_rdf::GTS_EXTENSIONS`.
    Gts,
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
#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum CliTransport {
    /// Sniff the leading bytes (gzip `1f 8b`, zstd `28 b5 2f fd`), then the filename
    /// suffix, and decode whatever is found.
    #[default]
    #[value(name = "auto")]
    Auto,
    /// Read the bytes verbatim; do not decode even a stream that sniffs as wrapped.
    #[value(name = "none")]
    None,
    /// Decode as gzip. A stream that is not gzip hard-fails.
    #[value(name = "gzip", alias = "gz")]
    Gzip,
    /// Decode as zstd. A stream that is not zstd hard-fails.
    #[value(name = "zstd", alias = "zst")]
    Zstd,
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
#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum QueryRdfFormat {
    /// Turtle.
    #[value(name = "turtle", alias = "ttl")]
    Turtle,
    /// TriG.
    #[value(name = "trig")]
    Trig,
    /// N-Triples.
    #[value(name = "ntriples", alias = "nt", alias = "n-triples")]
    Ntriples,
    /// N-Quads.
    #[value(name = "nquads", alias = "nq", alias = "n-quads")]
    Nquads,
    /// RDF/XML. (`xml` names the SPARQL-results format, so RDF/XML aliases `rdf`.)
    #[value(name = "rdfxml", alias = "rdf")]
    Rdfxml,
    /// TriX.
    #[value(name = "trix")]
    Trix,
    /// HexTuples.
    #[value(name = "hextuples", alias = "hext")]
    Hextuples,
    /// JSON-LD.
    #[value(name = "jsonld", alias = "json-ld")]
    Jsonld,
    /// YAML-LD.
    #[value(name = "yamlld", alias = "yaml-ld")]
    Yamlld,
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
/// [`QueryRdfFormat`]'s clap names and aliases.
///
/// The possible values `--help` lists and a refusal names are the four results
/// tokens followed by the nine RDF syntaxes.
#[derive(Debug, Clone, Copy)]
pub(crate) struct QueryFormatParser;

impl clap::builder::TypedValueParser for QueryFormatParser {
    type Value = QueryFormat;

    fn parse_ref(
        &self,
        cmd: &clap::Command,
        arg: Option<&clap::Arg>,
        value: &std::ffi::OsStr,
    ) -> Result<Self::Value, clap::Error> {
        let text = value
            .to_str()
            .ok_or_else(|| clap::Error::new(clap::error::ErrorKind::InvalidUtf8).with_cmd(cmd))?;
        if let Some(format) = SparqlResultsFormat::from_name(text) {
            return Ok(QueryFormat::Results(format));
        }
        clap::builder::EnumValueParser::<QueryRdfFormat>::new()
            .parse_ref(cmd, arg, value)
            .map(QueryFormat::Rdf)
            .map_err(|_| invalid_value(cmd, arg, text, self.possible_values()))
    }

    fn possible_values(
        &self,
    ) -> Option<Box<dyn Iterator<Item = clap::builder::PossibleValue> + '_>> {
        let results = SparqlResultsFormat::ALL
            .into_iter()
            .map(|format| clap::builder::PossibleValue::new(format.token()));
        let rdf = QueryRdfFormat::value_variants()
            .iter()
            .filter_map(ValueEnum::to_possible_value);
        Some(Box::new(results.chain(rdf)))
    }
}

/// The usage error a hand-written value parser raises for a value it does not accept:
/// clap's own `InvalidValue`, naming the argument, the value and every accepted value,
/// so it renders and exits (2) exactly as a `ValueEnum` refusal does.
fn invalid_value(
    cmd: &clap::Command,
    arg: Option<&clap::Arg>,
    text: &str,
    accepted: Option<Box<dyn Iterator<Item = clap::builder::PossibleValue> + '_>>,
) -> clap::Error {
    let mut error = clap::Error::new(clap::error::ErrorKind::InvalidValue).with_cmd(cmd);
    if let Some(arg) = arg {
        error.insert(
            clap::error::ContextKind::InvalidArg,
            clap::error::ContextValue::String(arg.to_string()),
        );
    }
    error.insert(
        clap::error::ContextKind::InvalidValue,
        clap::error::ContextValue::String(text.to_owned()),
    );
    error.insert(
        clap::error::ContextKind::ValidValue,
        clap::error::ContextValue::Strings(
            accepted
                .into_iter()
                .flatten()
                .map(|value| value.get_name().to_owned())
                .collect(),
        ),
    );
    error
}

/// `--xpath-regex`'s value parser: a dated XPath pattern law, named exactly by its stable
/// [`Profile::name`] and decoded through [`Profile::from_name`].
///
/// The accepted names `--help` lists and a refusal names are read off [`Profile::ALL`],
/// so they cannot drift from the laws the library defines. Matching is exact, as
/// `from_name` is: a different case, an abbreviation or an undated alias is a usage error
/// (exit 2), never a guess at which edition was meant.
#[derive(Debug, Clone, Copy)]
pub(crate) struct XPathRegexParser;

impl clap::builder::TypedValueParser for XPathRegexParser {
    type Value = Profile;

    fn parse_ref(
        &self,
        cmd: &clap::Command,
        arg: Option<&clap::Arg>,
        value: &std::ffi::OsStr,
    ) -> Result<Self::Value, clap::Error> {
        let text = value
            .to_str()
            .ok_or_else(|| clap::Error::new(clap::error::ErrorKind::InvalidUtf8).with_cmd(cmd))?;
        Profile::from_name(text)
            .ok_or_else(|| invalid_value(cmd, arg, text, self.possible_values()))
    }

    fn possible_values(
        &self,
    ) -> Option<Box<dyn Iterator<Item = clap::builder::PossibleValue> + '_>> {
        Some(Box::new(Profile::ALL.into_iter().map(|profile| {
            clap::builder::PossibleValue::new(profile.name())
        })))
    }
}

/// The entailment-regime choices `--regime` accepts.
#[derive(ValueEnum, Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CliRegime {
    /// Simple entailment (a faithful copy of the source).
    #[value(name = "simple")]
    Simple,
    /// RDF entailment.
    #[value(name = "rdf")]
    Rdf,
    /// RDFS entailment.
    #[value(name = "rdfs")]
    Rdfs,
    /// OWL 2 RL entailment.
    #[value(name = "owl-rl")]
    OwlRl,
    /// OWL Direct (DL) entailment via the tableau. A document pipeline has no
    /// query to direct it, so it runs the query-independent augmentation.
    #[value(name = "owl-direct")]
    OwlDirect,
    /// RIF-Core entailment under the rule set `--rules` names.
    #[value(name = "rif")]
    Rif,
    /// Datatype (D) entailment — Simple plus OWL 2 Profiles §4.3 Table 8.
    #[value(name = "d")]
    D,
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
