// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The CLI's exit contract: the single error type, and the one outcome that is not an
//! error.
//!
//! Every fallible step in the pipeline funnels its error into [`CliError`], whose
//! [`CliError::exit_code`] classifies it into the exit contract the shell sees:
//!
//! * **2** — argument / usage errors ([`CliError::Usage`]). This matches the parser's own
//!   exit code for a malformed command line, so a usage error the pipeline detects
//!   (e.g. stdin with no explicit format, or `--regime rif` without `--rules`) is
//!   indistinguishable to a caller from one the argument parser rejects.
//! * **1** — every other runtime failure including [`CliError::Native`]: a parse/serialize
//!   diagnostic, a pack-integrity failure, an I/O error, or a results-serialization
//!   error.
//! * **3** — a caller-set governor stopped a query ([`CliOutcome::BudgetExhausted`]).
//!   This one is **not** a [`CliError`] and never becomes one; see below.
//!
//! # There is no unsupported-regime exit code, and a refused regime is still named
//!
//! A third code (**3**) used to classify an entailment-regime boundary the CLI could
//! not cross: `owl-direct` and `rif` were refused because a `Regime` value carried
//! neither the query's class expressions nor a rule set. `purrdf_entail::materialize`
//! takes a `Materialization` now, which carries both, and
//! [`EntailmentPlan`](crate::reason::EntailmentPlan) is where the CLI supplies them —
//! so every one of the seven regimes MATERIALIZES and the code that classified their
//! refusal has nothing left to classify. What remains is ordinary: `--regime rif`
//! without `--rules` is an incomplete command line (exit 2), and an unreadable or
//! malformed rule document is a runtime failure (exit 1), exactly like an unreadable
//! input.
//!
//! [`entails`](crate::entails) asks a different question, and it is total over five of
//! the seven rather than all of them: `owl-direct` is directed by a query's class
//! expressions and `rif` entails under the caller's rule document, and "premise,
//! conclusion, regime" carries neither. That refusal comes back from the shared
//! `purrdf-validate` boundary as a message NAMING the regime, and it is a
//! [`CliError::Runtime`] (exit 1) rather than a fourth code: the CLI does not keep its
//! own list of which regimes that service serves, because a second list is a second
//! opinion, and it prints the boundary's own diagnostic instead. What it never does is
//! answer under a weaker regime and label the answer with the one the operator asked
//! for.
//!
//! # Exit **3** is a governed query that was cut short, and it is not a failure
//!
//! The two categories above are categories of FAILURE, and a governor trip is not one.
//! `--fuel`, `--deadline`, `--max-answers` and their siblings are a POLICY the caller set
//! on their own query. When one of them trips, nothing went wrong: the engine did exactly
//! what it was told, evaluated as far as the policy allowed, and handed back a certificate
//! saying what the rows it reached bound. That is a SUCCESSFUL run that a caller-set
//! ceiling stopped, and neither existing code can carry it.
//!
//! * **1 would be a lie.** It would put a truncated answer in the same bucket as a corrupt
//!   pack and an unparseable document, and a shell pipeline would have no way to tell "your
//!   query was cut short — here is the certified prefix on stdout" from "your query failed
//!   and there is nothing on stdout to read". The distinction is exactly the one a caller
//!   who set the budget needs to act on: raise the ceiling and re-run, versus fix the data.
//! * **0 would be worse.** A truncated answer reported as a complete one is silently wrong,
//!   and every consumer downstream believes it. Making that unrepresentable is the whole
//!   reason the engine returns
//!   [`GovernedOutcome`](purrdf_sparql_eval::GovernedOutcome) rather than a `Result`, and a
//!   process boundary that flattens the two back together undoes it.
//!
//! So the trip is a third code, and it is carried by [`CliOutcome`] rather than by
//! [`CliError`]: it never travels the `?` path, it is never printed with the `purrdf: `
//! error prefix, and the answers it certified are still written to stdout in the requested
//! serialization. Three things — and only three — distinguish a tripped run: the exit code,
//! the governor report on stderr, and the fact that stdout may hold fewer rows than the
//! query has answers.
//!
//! ## This amends the section above; it does not reopen it
//!
//! The argument against a third code still binds, because it was an argument about
//! something else. The code that used to be **3** classified an entailment-regime boundary
//! *the CLI decided for itself*, and it was removed because the CLI had stopped keeping its
//! own taxonomy of what the library can do — the boundary's own diagnostic said it better,
//! as a plain runtime failure. A budget trip is not a taxonomy the CLI keeps. It is an
//! outcome the ENGINE reports, in a type whose entire design states that it is neither a
//! result nor an error, and the exit code is the only channel a process boundary has for
//! carrying that distinction to a shell. The rule is unchanged in both directions: never
//! invent a category the library does not have, and never flatten one it does.
//!
//! The `From` conversions below let the pipeline propagate library errors with `?`.

use std::fmt;

use purrdf_core::{PackError, RdfDiagnostic};
use purrdf_entail::EntailError;

/// How a run that did **not** fail ended.
///
/// The success side of the exit contract. A command that returns this ran to the end of
/// what it was asked to do; the only question left is whether a caller-set governor
/// stopped the query on the way, which is a fact about the caller's policy rather than
/// about the run's health — see the module documentation for why that is a third exit code
/// and not a [`CliError`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CliOutcome {
    /// The command produced everything it was asked for (exit code 0).
    Complete,
    /// A governor stopped a query before it finished. The answers it certified are on
    /// stdout and the governor report is on stderr (exit code 3).
    BudgetExhausted,
}

impl CliOutcome {
    /// The process exit code for this outcome (0 complete / 3 budget-exhausted).
    pub(crate) const fn exit_code(self) -> i32 {
        match self {
            Self::Complete => 0,
            Self::BudgetExhausted => 3,
        }
    }
}

/// A CLI-level failure, carrying its rendered message and its exit classification.
#[derive(Debug)]
pub enum CliError {
    /// Original entailment refusal with command advice and exit classification.
    Entailment {
        message: String,
        usage: bool,
        cause: Box<dyn purrdf_hash::error::NativeError>,
    },
    /// Check or import refusal from an authored SPARQL rule document.
    RuleCheck {
        path: String,
        message: String,
        cause: Box<purrdf::shapes::srl::SrlError>,
    },
    /// Original processor refusal with its rule source or XPath profile.
    RuleEvaluation {
        context: String,
        cause: Box<dyn purrdf_hash::error::NativeError>,
    },
    /// Original profile request with its command-line selection.
    ShaclProfileRequest {
        id: String,
        cause: purrdf::shapes::profile::ProfileRequestError,
    },
    /// Original fixed-point recursion request refusal.
    ShaclRecursionRequest(purrdf_validate::RecursionRequestError),
    /// Native recursive validation refusal with its CLI context.
    ShaclRecursion {
        message: String,
        cause: purrdf::shapes::RecursionRefusal,
    },
    /// Original request/source acquisition refusal before document parsing.
    DocumentInput {
        /// File path or - for standard input.
        path: String,
        /// Original I/O, byte limit or physical storage refusal.
        cause: crate::source::RawReadError,
    },
    /// A GTS input could not be read or projected as an RDF dataset.
    GtsInput {
        /// File path or - for standard input.
        path: String,
        /// Original reader or RDF admission failure.
        cause: Box<dyn purrdf_hash::error::NativeError>,
    },
    /// A GTS refusal whose input, location and counters must stay out of a shape report.
    ShapeGtsRead {
        /// Static native resource label, when the read exceeded a resource limit.
        resource: Option<&'static str>,
        /// Original source acquisition, reader or RDF diagnostic.
        original: Box<Self>,
    },
    /// A native allocation refusal while measuring aggregate shape figures.
    ShapeStorage(std::collections::TryReserveError),
    /// Original source-carrier boundary, acquisition or RDF refusal.
    YamlSource(Box<crate::YamlSourceFailure>),
    /// Original RDF parse or serialization diagnostic and native cause.
    Diagnostic(RdfDiagnostic),
    /// Original output-target open, write or flush failure.
    OutputIo(std::io::Error),
    /// The failed output's cleanup, retaining the original native failure.
    PartialOutputRemoved {
        /// Original failure before cleanup.
        original: Box<Self>,
        /// Removed partial output path.
        path: std::path::PathBuf,
    },
    /// Original source/output file-identity inspection failure.
    FileIdentity(std::io::Error),
    /// Original checked word conversion, record or I/O refusal.
    WordId(Box<crate::word_id::Failure>),
    /// Original native fingerprint or output refusal.
    Fingerprint(crate::fingerprint::Failure),
    /// An argument / usage error (exit code 2).
    Usage(String),
    /// Original argument refusal, with the option that selected the operation.
    NativeUsage {
        flag: Option<&'static str>,
        cause: Box<dyn purrdf_hash::error::NativeError>,
    },
    /// The requested format cannot carry the named graphs of a result.
    NamedGraphs(purrdf_core::named_graph::NamedGraphRefusal),
    /// Contradictory governor flags, retaining the rejected ceiling.
    Governor(purrdf_validate::governors::GovernorPartsError),
    /// An IRI supplied as a command argument failed validation.
    ArgumentIri {
        flag: &'static str,
        iri: String,
        message: String,
        cause: Box<purrdf_iri::IriError>,
    },
    /// Original authenticated GTS policy refusal discovered at the argument boundary.
    AuthenticatedGtsPolicy(RdfDiagnostic),
    /// An owned engine or host failure together with command context.
    Native {
        context: String,
        cause: Box<dyn purrdf_hash::error::NativeError>,
    },
    /// A runtime message without a native cause.
    Runtime(String),
    /// Original native canonicalization refusal and its owned payload admission.
    Canonical {
        message: String,
        cause: Box<purrdf_core::CanonError>,
    },
    /// Evidence output failed; any original refusal remains owned and visible.
    ReceiptPublication {
        destination: std::path::PathBuf,
        cause: std::io::Error,
        original: Option<Box<Self>>,
    },
    /// A deferred output failed while the original operation was already refused.
    OutputPublication {
        original: Box<Self>,
        failure: Box<Self>,
    },
    /// Original compiled glob syntax or storage refusal.
    GlobCompile(purrdf::glob::CompileError),
    /// Original compiled glob execution refusal.
    GlobMatch(purrdf::glob::MatchError),
    /// Original ordered pattern-set compilation refusal.
    GlobSetCompile(purrdf::glob::SetCompileError),
    /// Original ordered pattern-set workspace or work refusal.
    GlobSetMatch(purrdf::glob::SetMatchError),
    /// Original IRI parse failure for an explicitly selected glob IRI surface.
    GlobIri(purrdf_iri::IriReadError),
    /// A downstream reader closed the pipe before the document finished.
    ///
    /// Not a failure: the standard Unix filter contract is to exit 0 silently when
    /// the consumer stops reading. Carried as a variant rather than swallowed at the
    /// write so the serializer still STOPS — the write that produced it failed, which
    /// is what ends the emission early instead of formatting the rest of a document
    /// nobody is reading.
    DownstreamClosed,
    /// Original RDF plan, input, codec or I/O refusal and its retained owners.
    GlobRdf(Box<crate::GlobRdfFailure>),
    /// Original refusal while admitting a native diagnostic owner.
    GlobRdfStorage(purrdf_lex::allocation::StorageError),
    /// `--content-identity` asked for an execution identity the run cannot have
    /// (exit code 2): the receipt is still printed, without one.
    ContentIdentityRefused(purrdf_sparql_eval::ReceiptError),
    /// `--content-identity` asked for the dataset's content identity and the view
    /// refused to produce it (exit code 1): the receipt is still printed, without
    /// one.
    ContentIdentityFailed(Box<dyn purrdf_hash::error::NativeError>),
}

impl CliError {
    /// The process exit code for this error's category (2 usage / 1 runtime).
    pub(crate) fn exit_code(&self) -> i32 {
        match self {
            Self::RuleCheck { cause, .. }
                if matches!(
                    cause.as_ref(),
                    purrdf::shapes::srl::SrlError::UnreachedImports { .. }
                ) =>
            {
                2
            }
            Self::Entailment { usage, .. } => {
                if *usage {
                    2
                } else {
                    1
                }
            }
            Self::WordId(error) if matches!(&**error, crate::WordIdFailure::Usage(_)) => 2,
            Self::Governor(_)
            | Self::NamedGraphs(_)
            | Self::Usage(_)
            | Self::NativeUsage { .. }
            | Self::ArgumentIri { .. }
            | Self::AuthenticatedGtsPolicy(_)
            | Self::ShaclProfileRequest { .. }
            | Self::ShaclRecursionRequest(_)
            | Self::ContentIdentityRefused(_) => 2,
            Self::OutputPublication { .. }
            | Self::OutputIo(_)
            | Self::PartialOutputRemoved { .. }
            | Self::FileIdentity(_)
            | Self::WordId(_)
            | Self::Canonical { .. }
            | Self::ReceiptPublication { .. }
            | Self::Native { .. }
            | Self::Runtime(_)
            | Self::RuleCheck { .. }
            | Self::RuleEvaluation { .. }
            | Self::ShaclRecursion { .. }
            | Self::ContentIdentityFailed(_)
            | Self::GlobCompile(_)
            | Self::GlobMatch(_)
            | Self::GlobIri(_)
            | Self::GlobSetCompile(_)
            | Self::GlobSetMatch(_)
            | Self::GlobRdf(_)
            | Self::GlobRdfStorage(_) => 1,
            Self::YamlSource(_)
            | Self::Diagnostic(_)
            | Self::DocumentInput { .. }
            | Self::GtsInput { .. }
            | Self::ShapeGtsRead { .. }
            | Self::ShapeStorage(_) => 1,
            Self::Fingerprint(_) => 1,
            Self::DownstreamClosed => 0,
        }
    }
}

purrdf_lex::variant_from!(CliError { WordId(crate::WordIdFailure) via Box::new });

impl fmt::Display for CliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Entailment{message,..}|Self::RuleCheck {message,..} => f.write_str(message),
            Self::RuleEvaluation {context, cause} => write!(f, "{context}: {cause}"),
            Self::DocumentInput { path, cause } => write!(f, "{path}: {cause}"),
            Self::GtsInput { path, cause } => write!(f, "{path}: {cause}"),
            Self::ShapeGtsRead { resource: Some(resource), .. } => {
                write!(f, "shape: the GTS read limit for {resource} was exceeded")
            }
            Self::ShapeGtsRead { resource: None, .. } => f.write_str(
                "shape: the input could not be read as gts; no detail is printed, because it could quote the input",
            ),
            Self::ShapeStorage(_) => f.write_str("shape: working storage for the figures was refused"),
            Self::YamlSource(error) => error.fmt(f),
            Self::Diagnostic(error) => error.fmt(f),
            Self::OutputIo(error) => error.fmt(f),
            Self::PartialOutputRemoved { original, path } => write!(
                f,
                "{original}; the partial output file `{}` was removed (its previous contents were replaced when the write began)",
                path.display()
            ),
            Self::FileIdentity(error) => error.fmt(f),
            Self::WordId(error) => error.fmt(f),
            Self::ShaclProfileRequest { id, cause } => write!(f, "--shacl-profile {id}: {cause}"),
            Self::ShaclRecursionRequest(cause) => write!(
                f,
                "--recursion: {cause}. Supply --recursion lfp or gfp with --recursion-max-pairs and --recursion-max-iterations"
            ),
            Self::ShaclRecursion { message, .. } => f.write_str(message),
            Self::Native {context,cause}=>write!(f,"{context}{cause}"),
            Self::NativeUsage { flag, cause } => {
                if let Some(flag) = flag {
                    write!(f, "{flag}: ")?;
                }
                write!(f, "{cause}")
            },
            Self::NamedGraphs(cause)=>cause.fmt(f),
            Self::Governor(cause)=>f.write_str(&crate::governors::refusal(*cause)),
            Self::Usage(msg) | Self::Runtime(msg) | Self::ArgumentIri{message:msg,..}=> f.write_str(msg),
            Self::AuthenticatedGtsPolicy(cause) => {
                write!(f, "authenticated GTS V1 policy: {cause}")
            }
            Self::Canonical { message, .. } => f.write_str(message),
            Self::OutputPublication { original, failure } => {
                write!(f, "{original}; output publication failed: {failure}")
            }
            Self::ReceiptPublication {
                destination,
                cause,
                original,
            } => {
                if let Some(original) = original {
                    write!(f, "{original}; ")?;
                }
                write!(
                    f,
                    "cannot publish --canonicalization-receipts {}: {cause}; choose a writable distinct destination",
                    destination.display()
                )
            }
            Self::GlobCompile(error) => error.fmt(f),
            Self::GlobMatch(error) => error.fmt(f),
            Self::GlobSetCompile(error) => error.fmt(f),
            Self::GlobSetMatch(error) => error.fmt(f),
            Self::GlobIri(error) => error.fmt(f),
            Self::GlobRdf(error) => error.fmt(f),
            Self::GlobRdfStorage(error) => error.fmt(f),
            Self::ContentIdentityRefused(error) => write!(f, "--content-identity: {error}"),
            Self::ContentIdentityFailed(error) => {
                write!(f, "--content-identity: the content identity: {error}")
            }
            Self::Fingerprint(error) => error.fmt(f),
            // Never printed: this variant exits 0 and reports nothing, which is the
            // whole point of a filter whose reader stopped reading.
            Self::DownstreamClosed => Ok(()),
        }
    }
}

impl std::error::Error for CliError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::RuleCheck { cause, .. } => Some(cause.as_ref()),
            Self::Entailment { cause, .. } | Self::RuleEvaluation { cause, .. } => {
                Some(cause.as_ref())
            }
            Self::DocumentInput { cause, .. } => Some(cause),
            Self::ArgumentIri { cause, .. } => Some(cause.as_ref()),
            Self::NamedGraphs(cause) => Some(cause),
            Self::Governor(cause) => Some(cause),
            Self::Native { cause, .. } | Self::NativeUsage { cause, .. } => Some(cause.as_ref()),
            Self::GtsInput { cause, .. } => Some(cause.as_ref()),
            Self::ShapeGtsRead { original, .. } => Some(original.as_ref()),
            Self::ShapeStorage(cause) => Some(cause),
            Self::YamlSource(error) => Some(&**error),
            Self::Diagnostic(error) => Some(error),
            Self::ShaclProfileRequest { cause, .. } => Some(cause),
            Self::ShaclRecursionRequest(cause) => Some(cause),
            Self::ShaclRecursion { cause, .. } => Some(cause),
            Self::OutputIo(error) => Some(error),
            Self::PartialOutputRemoved { original, .. } => Some(&**original),
            Self::FileIdentity(error) => Some(error),
            Self::WordId(error) => Some(&**error),
            Self::AuthenticatedGtsPolicy(cause) => Some(cause),
            Self::Canonical { cause, .. } => Some(cause.as_ref()),
            Self::OutputPublication { original, .. } => Some(&**original),
            Self::ReceiptPublication {
                original: Some(original),
                ..
            } => Some(&**original),
            Self::ReceiptPublication { cause, .. } => Some(cause),
            Self::GlobCompile(error) => Some(error),
            Self::GlobMatch(error) => Some(error),
            Self::GlobSetCompile(error) => Some(error),
            Self::GlobSetMatch(error) => Some(error),
            Self::GlobIri(error) => Some(error),
            Self::GlobRdf(error) => Some(&**error),
            Self::GlobRdfStorage(error) => Some(error),
            Self::ContentIdentityRefused(error) => Some(error),
            Self::ContentIdentityFailed(error) => Some(&**error),
            Self::Fingerprint(error) => Some(error),
            _ => None,
        }
    }
}

impl CliError {
    pub(crate) fn gts_input(
        path: &str,
        cause: impl purrdf_hash::error::NativeError + 'static,
    ) -> Self {
        Self::GtsInput {
            path: path.to_owned(),
            cause: Box::new(cause),
        }
    }

    pub(crate) fn retain(
        build: impl FnOnce(
            &mut purrdf_lex::allocation::Memory<'_, purrdf_lex::allocation::Resident>,
        ) -> Result<Self, purrdf_lex::allocation::StorageError>,
    ) -> Self {
        build(&mut purrdf_lex::allocation::Memory::new(
            &mut purrdf_lex::allocation::Resident,
        ))
        .unwrap_or_else(|storage| Self::Diagnostic(storage.into()))
    }

    pub(crate) fn usage(
        flag: Option<&'static str>,
        error: impl purrdf_hash::error::NativeError + 'static,
    ) -> Self {
        Self::retain(|memory| {
            Ok(Self::NativeUsage {
                flag,
                cause: memory.boxed(error)?,
            })
        })
    }

    pub(crate) fn coordinates(
        context: &'static str,
        error: purrdf_validate::query::CoordinateInputError,
    ) -> Self {
        use purrdf_validate::query::CoordinateInputError;
        let flag = match &error {
            CoordinateInputError::Now(_) => "--now",
            CoordinateInputError::EntropySeed(_) => "--entropy-seed",
            _ => context,
        };
        Self::usage(Some(flag), error)
    }

    pub(crate) fn native(error: impl purrdf_hash::error::NativeError + 'static) -> Self {
        Self::native_in("", error)
    }

    pub(crate) fn native_in(
        context: &(impl fmt::Display + ?Sized),
        error: impl purrdf_hash::error::NativeError + 'static,
    ) -> Self {
        let mut source = Some(&error as &(dyn std::error::Error + 'static));
        while let Some(current) = source {
            if let Some(cause) = current.downcast_ref::<purrdf::shapes::RecursionRefusal>() {
                return Self::ShaclRecursion {
                    message: format!("{context}{error}"),
                    cause: cause.clone(),
                };
            }
            source = current.source();
        }
        match purrdf_validate::canonical::native_canonical_cause(&error) {
            Some(cause) => Self::Canonical {
                message: format!("{context}{error}"),
                cause: Box::new(cause.clone()),
            },
            None => Self::retain(|m| {
                Ok(Self::Native {
                    context: m.format(context)?,
                    cause: m.boxed(error)?,
                })
            }),
        }
    }
}

purrdf_lex::variant_from!(CliError {
    native(PackError),
    native(purrdf_validate::canonical::CanonicalServiceError),
    native(purrdf_validate::ShapesError),
});

/// The refusal for a command-line IRI value that denotes nothing.
///
/// `value` names the flag and the value as written (`--iri `x``). The refusal carries
/// the shared [`purrdf_iri::IriError::diagnostic_code`], so it groups with every other
/// IRI failure in this toolkit. When the error is the flag's relative-reference code
/// (`relative_code`), the message is the flag's own `relative_remedy`, and never the
/// library's remedy: that one names document directives (`@base`, `xml:base`, `BASE`),
/// and argv text is in no document, so naming a fix the operator cannot apply is worse
/// than naming none. Any other failure reads `{value}: {code}: {detail}{error}`.
///
/// Every argv IRI flag refuses through this one shape, so the wording of an IRI refusal
/// cannot drift from flag to flag. It is a usage error (exit 2): nothing was read to
/// discover it.
pub(crate) fn argv_iri_refusal(
    flag: &'static str,
    iri: &str,
    value: &str,
    error: purrdf_iri::IriError,
    relative_code: &str,
    relative_remedy: &str,
    detail: &str,
) -> CliError {
    let code = error.diagnostic_code();
    let message = if code == relative_code {
        format!("{value}: {code}: {relative_remedy}")
    } else {
        format!("{value}: {code}: {detail}{error}")
    };
    let mut resident = purrdf_lex::allocation::Resident;
    let mut memory = purrdf_lex::allocation::Memory::new(&mut resident);
    memory
        .string(iri)
        .and_then(|iri| {
            memory.boxed(error).map(|cause| CliError::ArgumentIri {
                flag,
                iri,
                message,
                cause,
            })
        })
        .unwrap_or_else(|storage| CliError::Diagnostic(storage.into()))
}

// Every library failure the pipeline propagates with `?` is a runtime failure (exit 1)
// carrying the original error and its fields.
purrdf_lex::variant_from!(CliError {
    Diagnostic(RdfDiagnostic),
    ShapeStorage(std::collections::TryReserveError)
});
purrdf_lex::variant_from!(CliError {
    native(purrdf_rdf::ProjectionError),
    native(purrdf_rdf::TransportError),
    native(std::io::Error),
    native(purrdf_sparql_results::Error),
});

purrdf_lex::variant_from!(impl [E] CliError where [E: purrdf_hash::error::NativeError + 'static] {
    native(EntailError<E>),native(purrdf_core::DatasetMaterializationError<E>)
});

impl purrdf_hash::error::StructuredError for CliError {
    purrdf_hash::error_visit! {
        Entailment{message,usage,cause}=>"cli-entailment"{"message"=>Message(message),"usage"=>Boolean(*usage),"cause"=>Cause(cause.as_ref())},
        RuleCheck { path, message, cause } => "cli-rule-check" { "path" => Text(path), "message" => Message(message), "cause" => Cause(cause.as_ref()) },
        RuleEvaluation { context, cause } => "cli-rule-evaluation" { "context" => Text(context), "cause" => Cause(cause.as_ref()) },
        ShaclProfileRequest { id, cause } => "cli-shacl-profile-request" {
            "id" => Text(id),
            "cause" => Cause(cause),
        },
        ShaclRecursionRequest(cause) => "cli-shacl-recursion-request" { "cause" => Cause(cause) },
        ShaclRecursion { message, cause } => "cli-shacl-recursion" {
            "message" => Message(message),
            "cause" => Cause(cause),
        },
        DocumentInput { path, cause } => "cli-document-input" {
            "path" => Text(path),
            "cause" => Cause(cause),
        },
        GtsInput { path, cause } => "cli-gts-input" {
            "path" => Text(path),
            "cause" => Cause(&**cause),
        },
        ShapeGtsRead { resource, original } => "cli-shape-gts-read" {
            "resource" => Value(resource.map_or(
                purrdf_hash::error::ErrorValue::Absent,
                purrdf_hash::error::ErrorValue::Code,
            )),
            "original" => Cause(&**original),
        },
        ShapeStorage(cause) => "cli-shape-storage" { "cause" => Cause(cause) },
        YamlSource(cause) => "cli-yaml-source" { "cause" => Cause(&**cause) },
        Diagnostic(cause) => "cli-diagnostic" { "cause" => Cause(cause) },
        OutputIo(cause) => "cli-output-io" { "cause" => Cause(cause) },
        PartialOutputRemoved { original, path } => "cli-partial-output-removed" {
            "original" => Cause(&**original),
            "path" => Bytes(path.as_os_str().as_encoded_bytes()),
        },
        FileIdentity(cause) => "cli-file-identity" { "cause" => Cause(cause) },
        WordId(cause) => "cli-word-id" { "cause" => Cause(&**cause) },
        Fingerprint(cause) => "cli-fingerprint" { "cause" => Cause(cause) },
        ArgumentIri{flag,iri,message,cause}=>"cli-argument-iri"{"flag"=>Code(flag),"iri"=>Iri(iri),"message"=>Message(message),"cause"=>Cause(cause.as_ref())},
        Governor(cause) => "cli-governor" { "cause" => Cause(cause) },
        NamedGraphs(cause) => "cli-named-graphs" { "cause" => Cause(cause) },
        Usage(message) => "cli-usage" { "message" => Message(message) },
        NativeUsage { flag, cause } => "cli-native-usage" {
            "flag" => Value(flag.map_or(purrdf_hash::error::ErrorValue::Absent, purrdf_hash::error::ErrorValue::Code)),
            "cause" => Cause(cause.as_ref()),
        },
        AuthenticatedGtsPolicy(cause) => "cli-authenticated-gts-policy" { "cause" => Cause(cause) },
        Native{context,cause}=>"cli-native"{"context"=>Text(context),"cause"=>Cause(cause.as_ref())},
        Runtime(message) => "cli-runtime" { "message" => Message(message) },
        Canonical { message, cause } => "cli-canonical" {
            "message" => Message(message),
            "cause" => Cause(&**cause),
        },
        ReceiptPublication { destination, cause, original } => "cli-receipt-publication" {
            "destination" => Bytes(destination.as_os_str().as_encoded_bytes()),
            "cause" => Cause(cause),
            "original" => Value(original.as_deref().map_or(
                purrdf_hash::error::ErrorValue::Absent,
                |original| purrdf_hash::error::ErrorValue::Cause(original),
            )),
        },
        OutputPublication { original, failure } => "cli-output-publication" {
            "original" => Cause(&**original),
            "failure" => Cause(&**failure),
        },
        GlobCompile(cause) => "cli-glob-compile" { "cause" => Cause(cause) },
        GlobMatch(cause) => "cli-glob-match" { "cause" => Cause(cause) },
        GlobSetCompile(cause) => "cli-glob-set-compile" { "cause" => Cause(cause) },
        GlobSetMatch(cause) => "cli-glob-set-match" { "cause" => Cause(cause) },
        GlobIri(cause) => "cli-glob-iri" { "cause" => Cause(cause) },
        DownstreamClosed => "cli-downstream-closed" {},
        GlobRdf(cause) => "cli-glob-rdf" { "cause" => Cause(&**cause) },
        GlobRdfStorage(cause) => "cli-glob-rdf-storage" { "cause" => Cause(cause) },
        ContentIdentityRefused(cause) => "cli-content-identity-refused" { "cause" => Cause(cause) },
        ContentIdentityFailed(cause) => "cli-content-identity-failed" { "cause" => Cause(&**cause) },
    }
}

#[cfg(test)]
mod tests {
    use purrdf_iri::IriError;

    use super::*;

    #[test]
    fn import_advice_retains_the_native_iri_and_exit_classification() {
        let iri = "https://example.org/other";
        let missing: EntailError = EntailError::UnresolvedImport(iri.to_owned());
        let error = crate::report::import_refusal(missing);
        assert_eq!(error.exit_code(), 1);
        assert!(
            error
                .to_string()
                .contains("--import https://example.org/other=FILE")
        );
        let native = purrdf_testkit::error_capture::Capture::read(&error).child("cause");
        assert_eq!(native.code, "entailment-unresolved-import");
        assert!(
            matches!(native.field("iri"),purrdf_hash::error::ErrorValue::Iri(value) if value==iri)
        );
        let unused: EntailError = EntailError::UnreachedImport {
            iris: vec![iri.to_owned()],
            unanchored: vec![iri.to_owned()],
        };
        let error = crate::report::import_refusal(unused);
        assert_eq!(error.exit_code(), 2);
        assert_eq!(
            purrdf_testkit::error_capture::Capture::read(&error)
                .child("cause")
                .code,
            "entailment-unreached-import"
        );
    }
    #[test]
    fn shapes_storage_refusal_keeps_the_original_message_and_runtime_exit() {
        use purrdf_lex::allocation::{CapacityError, CapacitySpace, StorageError};
        use purrdf_validate::ShapesError;

        for storage in [
            StorageError::Capacity(CapacityError::new(
                CapacitySpace::GlobalTerms,
                u128::from(u64::MAX) + 1,
                u128::from(u64::MAX),
            )),
            StorageError::AllocationFailed,
            StorageError::AdmissionFailed,
        ] {
            let error = CliError::from(ShapesError::Storage(storage));
            assert_eq!(error.exit_code(), 1);
            assert_eq!(error.to_string(), storage.to_string());
        }
    }

    #[test]
    fn an_argv_iri_refusal_names_the_flag_remedy_only_for_its_relative_code() {
        let relative = IriError::NonAbsoluteBase("rel".to_owned());
        let refusal = argv_iri_refusal(
            "--flag",
            "rel",
            "--flag `rel`",
            relative,
            "iri-non-absolute-base",
            "write it absolute",
            "detail: ",
        );
        assert_eq!(refusal.exit_code(), 2);
        let captured = purrdf_testkit::error_capture::Capture::read(&refusal);
        assert_eq!(captured.child("cause").code, "iri-non-absolute-base");
        assert!(matches!(
            captured.field("flag"),
            purrdf_hash::error::ErrorValue::Code("--flag")
        ));
        assert_eq!(
            refusal.to_string(),
            "--flag `rel`: iri-non-absolute-base: write it absolute"
        );
        let other = argv_iri_refusal(
            "--flag",
            "",
            "--flag ``",
            IriError::Empty,
            "iri-non-absolute-base",
            "write it absolute",
            "detail: ",
        );
        assert_eq!(
            other.to_string(),
            format!("--flag ``: iri-empty: detail: {}", IriError::Empty)
        );
    }
}

#[cfg(test)]
mod structured_inspection {
    use super::CliError;
    use purrdf_hash::error::ErrorValue;
    use purrdf_testkit::error_capture::Capture;

    /// A nested original failure and an exact path survive inspection, and a
    /// caller-supplied message is tagged as a message, not as a native cause.
    #[test]
    fn a_removed_partial_output_keeps_its_original_failure_and_exact_path() {
        let error = CliError::PartialOutputRemoved {
            original: Box::new(CliError::Usage("bad flag".to_owned())),
            path: std::path::PathBuf::from("out/partial.nt"),
        };
        let capture = Capture::read(&error);
        assert_eq!(capture.code, "cli-partial-output-removed");
        assert!(matches!(
            capture.field("path"),
            ErrorValue::Bytes(b"out/partial.nt")
        ));
        let original = capture.child("original");
        assert_eq!(original.code, "cli-usage");
        assert!(matches!(
            original.field("message"),
            ErrorValue::Message("bad flag")
        ));

        let plain = Capture::read(&CliError::DownstreamClosed);
        assert_eq!(plain.code, "cli-downstream-closed");
    }
}
