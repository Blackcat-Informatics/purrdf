// SPDX-FileCopyrightText: 2026 Blackcat Informatics® Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The input source: reading a path (or stdin) into a queryable/serializable view.
//!
//! ## Dispatching over a non-object-safe `DatasetView`
//!
//! [`DatasetView`] uses return-position `impl Trait` in
//! its methods, so it is **not** object-safe: there is no `&dyn DatasetView`.
//! The pipeline therefore cannot erase the concrete view type behind a trait
//! object. Instead it dispatches by input KIND and runs a **generic operation**
//! monomorphized per arm:
//!
//! * a text/graph source is parsed into a concrete `RdfDataset` and the operation
//!   runs over `&RdfDataset`;
//! * a pack source is opened as a `PackView` and the operation runs over
//!   `&PackView` — zero materialization;
//! * a GTS source is folded into a `GtsBundle` by the authoritative importer and the
//!   operation runs over its `&RdfDataset`.
//!
//! Because a Rust closure cannot itself be generic, the operation is expressed as
//! a [`ViewOp`] trait whose single `run` method is generic over the view type;
//! [`run_over_input`] calls `op.run(&view)` in each arm so the compiler emits one
//! monomorphization per concrete view.
//!
//! ## Pack sources and immutable acquisition
//!
//! A pack source is acquired through [`ImmutableInput`],
//! which yields bytes guaranteed **stable and un-truncatable** for the lifetime of
//! the owner: a disk pack is memory-mapped only when the mapping cannot be faulted
//! by a hostile concurrent pathname writer (a verified kernel seal, or our own
//! sealed `memfd` snapshot), and otherwise — and always for a **stdin** pack —
//! read into an owned buffer. The verified bytes are then handed to
//! [`PackView::from_bytes`] zero-copy, and the owner is held alive for the whole
//! operation, so the `PackView` reads it with no materialization.
//!
//! Integrity is verified **once**, unconditionally, via [`verify_pack`] over the
//! already-immutable bytes — *after* acquisition, closing the
//! time-of-check/time-of-use gap the previous "map then verify a mutable file" seam
//! left open. There is no longer any raw, memory-unsafe `mmap` of an unverified,
//! mutable file: the safety is enforced by [`ImmutableInput`](crate::immutable), not
//! promised by a contract on the caller.
//!
//! ## GTS sources, the envelope and the tag fold
//!
//! [`load_gts`] selects a reader from the opening item and preserves per-segment
//! blank-node scopes. For generation 1, [`import_gts_events_with_limits`] requires a diagnostic-free
//! read. The loss ledger records the envelope fields and language tag case folds.
//! For generation 2, the transport reader requires a complete RDF fold. The ledger
//! records segment records, blob declarations, signatures, typed value definitions
//! and non-unit annotation counts omitted by RDF projection, as well as language tag
//! case folds.
//!
//! ## Transport encoding
//!
//! Every byte-oriented read goes through [`read_bytes`], which sniffs gzip / zstd
//! through `purrdf_rdf::detect_transport` (the workspace's one transport authority, in
//! `purrdf-gts`) and decodes with `read_to_end`, so a truncated or corrupt stream is an
//! ERROR and not a short read. [`crate::format::resolve`] strips the matching filename
//! suffix before inferring a format; the two halves share the one suffix table rather
//! than each keeping their own.
//!
//! A pack is the one input that does NOT take this path: it is acquired as immutable
//! bytes and verified in place, which a decode step would defeat. A transport-wrapped
//! pack is therefore refused by name in [`acquire_pack_input`] rather than handed to the
//! verifier as garbage.
//!
//! ## Streaming the line-oriented syntaxes
//!
//! A LINE-ORIENTED RDF source (N-Triples, N-Quads, HexTuples — the set
//! [`NativeRdfFormat::is_line_oriented`] names) is never read into a byte buffer at all.
//! [`load_native`] opens the file (or standard input), sniffs the transport wrapper from
//! the leading magic-byte window WITHOUT consuming it, wraps the stream in the matching
//! *streaming* decoder, and hands that `Read` straight to
//! `purrdf_rdf::parse_dataset_from_reader`, which pulls one line at a time.
//!
//! The order matters and is the point: the decoder is a `Read` adapter, so the parser
//! pulls THROUGH it. Decoding first and parsing second would re-materialize exactly the
//! buffer this lane exists to avoid.
//!
//! What this bounds is the SOURCE side, and nothing more. The dataset the parser builds
//! is proportional to the document's content and always will be — the RDF 1.2
//! statement-layer fold is two-pass, so a row cannot be classified until the document
//! ends — and the OUTPUT side still materializes (`serialize_dataset_to_format` returns
//! a complete buffer and [`crate::sink::write_out`] takes `&[u8]`). The honest claim is
//! that the source text and the parser's intermediate statement list, each proportional
//! to the input, leave peak residency. It is not end-to-end constant memory.
//!
//! Every other syntax is read whole, because its grammar requires it: Turtle and TriG
//! rebind `@prefix` / `@base` mid-document, and RDF/XML, TriX, JSON-LD and YAML-LD are
//! tree syntaxes with no line structure. Those take [`read_bytes`] exactly as before.
//!
//! ## The retrieval IRI is derived ONCE, for every platform, and not here
//!
//! [`retrieval_base_iri`] turns a filesystem path into the RFC-8089 `file://` IRI RFC-3986
//! §5.1.3 makes the base of last resort — but it does not IMPLEMENT that turn. The
//! derivation is `purrdf::slice::retrieval_base_iri`, the workspace's single
//! implementation, shared with the slice catalogue and the SHACL shape-union loader, which
//! read their own on-disk documents through the same function.
//!
//! That sharing is the point, not an economy. A POSIX path is already an IRI path, so it
//! is percent-encoded and used verbatim; a Windows path is a different language and is
//! translated — the extended-length `\\?\` / `\\?\UNC\` prefix `std::fs::canonicalize`
//! returns is stripped, a UNC host becomes the IRI's AUTHORITY, and `\` becomes `/`. A
//! second transcription of that in this crate is precisely how one surface would come to
//! emit `file://%5C%5C%3F%5CC%3A%5C…` while another emitted the right thing. What stays
//! here is only the CLI's diagnostic: the path as the operator spelled it, plus the
//! `--base` escape hatch a library error cannot know about.

use std::borrow::Cow;
use std::io::{Read, Write};
use std::sync::Arc;

use purrdf::gts::reader::GtsReadLimits;
use purrdf::gts::v2::{Line, RdfGraph, ReadGraph, ReadLimits};
use purrdf_core::{
    DatasetView, LossDetail, LossEntry, LossLedger, LossSite, LossSubject, PackView, RdfDataset,
    RdfDiagnostic, RdfLookaside, dataset_from_view, verify_pack,
};
use purrdf_rdf::gts::{
    GTS_OPENER_PROBE_BYTES, dataset_from_gts_v2_fold_with_language_tag_forms,
    dataset_from_gts_v2_fold_with_losses, has_gts_v2_opener,
};
use purrdf_rdf::{
    LanguageTagForms, NativeRdfFormat, ParseOutcome, SerializeOutcome, SourceFormat,
    TransportEncoding, TransportError, decode_transport, detect_transport,
    import_gts_events_from_reader_with_language_tag_forms, import_gts_events_with_limits,
    parse_dataset_from_reader, parse_dataset_from_reader_with_language_tag_forms,
    parse_dataset_with_language_tag_forms, serialize_dataset_to_format, sniff_transport,
    transport_reader,
};

use crate::error::CliError;
use crate::immutable::ImmutableInput;

/// What to do about a possible gzip / zstd transport wrapper around an input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum TransportPolicy {
    /// Sniff the leading bytes, then the filename suffix, and decode what is found.
    /// The default, and what every subcommand without an explicit override uses.
    #[default]
    Detect,
    /// Read the bytes verbatim — do not decode even a stream that sniffs as wrapped.
    Verbatim,
    /// Decode under exactly this encoding; a stream that is not it hard-fails.
    Forced(TransportEncoding),
}

/// A generic operation to run over whichever concrete [`DatasetView`] the input
/// resolves to.
///
/// The one method is generic over the view type (`D`), which is exactly why this
/// is a trait rather than a closure: it lets [`run_over_input`] hand the operation
/// either a `&RdfDataset` or a `&PackView` and have the compiler monomorphize
/// `run` for each, sidestepping `DatasetView`'s lack of object safety.
pub(crate) trait ViewOp {
    /// What the operation produces on success.
    type Output;

    /// Run the operation over a borrowed concrete view.
    fn run<D: InputView>(
        self,
        view: &D,
        canonical: &mut crate::canonical::Request,
    ) -> Result<Self::Output, CliError>;
}

/// Every view an input resolves to: resident and never failing, and able to state
/// its content identity when an operation is asked for one (`--content-identity`).
/// Nothing computes that identity unless asked.
pub(crate) trait InputView:
    DatasetView<ReadError = std::convert::Infallible>
    + purrdf_core::ContentIdentified<IdentityError: purrdf_hash::error::NativeError + 'static>
    + Sync
{
}

impl<
    D: DatasetView<ReadError = std::convert::Infallible>
        + purrdf_core::ContentIdentified<IdentityError: purrdf_hash::error::NativeError + 'static>
        + Sync,
> InputView for D
{
}

/// Read every byte of a path, or of stdin when `path` is `-`, WITHOUT decoding.
pub(crate) fn read_raw_bytes(path: &str) -> std::io::Result<Vec<u8>> {
    if path == "-" {
        let mut buffer = Vec::new();
        std::io::stdin().read_to_end(&mut buffer)?;
        Ok(buffer)
    } else {
        std::fs::read(path)
    }
}

/// The filename a transport sniff may consult, or `None` for stdin (which has none —
/// stdin is decided by its leading bytes alone).
fn transport_name(path: &str) -> Option<&str> {
    (path != "-").then_some(path)
}

/// Read every byte of a path (or stdin when `path` is `-`), decoding a detected gzip /
/// zstd transport wrapper.
///
/// Decoding is all-or-nothing: the decoder is drained with `read_to_end`, so a
/// truncated or corrupt stream returns an error rather than the prefix it inflated.
pub(crate) fn read_bytes(path: &str) -> Result<Vec<u8>, CliError> {
    read_bytes_with_transport(path, TransportPolicy::Detect)
}

/// Read `path` (or stdin) as UTF-8 text, with no format resolution. `what` names the
/// flag in the refusal of a document that is not UTF-8 (exit 1).
///
/// The reader for every argument that is text but not an RDF document (a ShEx schema, a
/// basic graph pattern): there is no format to resolve, and the text goes to its own
/// parser exactly as written.
pub(crate) fn read_text(path: &str, what: &str) -> Result<String, CliError> {
    read_text_at(path, path, what)
}

/// Read the resolved filename while using the supplied name for transport
/// detection and diagnostics.
pub(crate) fn read_text_at(resolved: &str, path: &str, what: &str) -> Result<String, CliError> {
    let bytes = decode_bytes(read_raw_bytes(resolved)?, path, TransportPolicy::Detect)?;
    String::from_utf8(bytes)
        .map_err(|error| CliError::Runtime(format!("{what} {path}: not UTF-8 text: {error}")))
}

/// [`read_bytes`] under an explicit [`TransportPolicy`].
pub(crate) fn read_bytes_with_transport(
    path: &str,
    policy: TransportPolicy,
) -> Result<Vec<u8>, CliError> {
    decode_bytes(read_raw_bytes(path)?, path, policy)
}

fn decode_bytes(raw: Vec<u8>, path: &str, policy: TransportPolicy) -> Result<Vec<u8>, CliError> {
    let encoding = match policy {
        TransportPolicy::Verbatim => None,
        TransportPolicy::Detect => detect_transport(&raw, transport_name(path)),
        TransportPolicy::Forced(encoding) => Some(encoding),
    };
    match encoding {
        None => Ok(raw),
        Some(encoding) => decode_transport(&raw, encoding)
            .map_err(|error| CliError::native_in(&format!("{}: ", display_path(path)), error)),
    }
}

/// How a source names itself in a diagnostic: `-` reads as `<stdin>`.
fn display_path(path: &str) -> &str {
    if path == "-" { "<stdin>" } else { path }
}

enum RawStream {
    Stdin(std::io::StdinLock<'static>),
    File(std::fs::File),
}

impl Read for RawStream {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match self {
            Self::Stdin(stdin) => stdin.read(buf),
            Self::File(file) => file.read(buf),
        }
    }
}

/// Open the source without reading ahead or allocating a reader box.
fn open_raw_stream(path: &str) -> std::io::Result<RawStream> {
    if path == "-" {
        Ok(RawStream::Stdin(std::io::stdin().lock()))
    } else {
        std::fs::File::open(path).map(RawStream::File)
    }
}

/// Original raw acquisition refusal, before transport decoding or parsing.
#[derive(Debug)]
pub enum RawReadError {
    /// Original file or standard-input failure.
    Io(std::io::Error),
    /// Original transport-wrapper construction failure.
    Transport(TransportError),
    /// Original physical buffer admission/allocation refusal.
    Storage(purrdf_lex::allocation::StorageError),
    /// Input contained more bytes than the caller admitted.
    Limit {
        /// Maximum source bytes, independent of buffer capacity.
        maximum: usize,
    },
    /// Encoded GTS transport contained more source bytes than admitted.
    GtsTransportLimit {
        /// Maximum encoded transport bytes before decoder construction.
        maximum: usize,
    },
    /// Decoded GTS transport contained more bytes than the caller admitted.
    DecodedLimit {
        /// Maximum decoded bytes, independent of buffer capacity.
        maximum: usize,
    },
}
impl std::fmt::Display for RawReadError {
    fn fmt(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(cause) => cause.fmt(out),
            Self::Transport(cause) => cause.fmt(out),
            Self::Storage(cause) => cause.fmt(out),
            Self::Limit { maximum } => write!(out, "raw input exceeds {maximum} bytes"),
            Self::GtsTransportLimit { maximum } => write!(
                out,
                "encoded GTS transport input requires more than {maximum} bytes"
            ),
            Self::DecodedLimit { maximum } => {
                write!(out, "decoded GTS input exceeds {maximum} bytes")
            }
        }
    }
}
impl std::error::Error for RawReadError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(cause) => Some(cause),
            Self::Transport(cause) => Some(cause),
            Self::Storage(cause) => Some(cause),
            Self::Limit { .. } | Self::GtsTransportLimit { .. } | Self::DecodedLimit { .. } => None,
        }
    }
}
impl purrdf_hash::error::StructuredError for RawReadError {
    purrdf_hash::error_visit! {
        Io(cause) => "raw-input-io" { "cause" => Cause(cause) },
        Transport(cause) => "raw-input-transport" { "cause" => Cause(cause) },
        Storage(cause) => "raw-input-storage" { "cause" => Cause(cause) },
        Limit { maximum } => "raw-input-limit" { "maximum" => ByteCount(*maximum as u128) },
        GtsTransportLimit { maximum } => "raw-input-limit" { "maximum" => ByteCount(*maximum as u128) },
        DecodedLimit { maximum } => "decoded-gts-input-limit" { "maximum" => ByteCount(*maximum as u128) },
    }
}

/// Acquire at most `maximum` raw bytes, probing one further byte without retaining it.
/// The content limit is separate from Vec capacity and other phase accounts.
pub(crate) fn read_raw_bytes_bounded(path: &str, maximum: usize) -> Result<Vec<u8>, RawReadError> {
    let input = open_raw_stream(path).map_err(RawReadError::Io)?;
    read_stream_bounded(input, maximum, |maximum| RawReadError::Limit { maximum })
}

/// Acquire a named input with its error context already admitted. A refused
/// buffer must not require another allocation to remember its path.
pub(crate) fn acquire_document(path: &str, maximum: usize) -> Result<Vec<u8>, CliError> {
    use purrdf_lex::allocation::{Memory, Resident};
    let path = Memory::new(&mut Resident)
        .string(path)
        .map_err(RdfDiagnostic::from)?;
    read_raw_bytes_bounded(&path, maximum).map_err(|cause| CliError::DocumentInput { path, cause })
}

/// Keep both the file name and the underlying read refusal across the
/// diagnostic boundary shared by snapshot publication and query callbacks.
pub(crate) fn read_snapshot_file(path: &str, maximum: usize) -> Result<Vec<u8>, RdfDiagnostic> {
    acquire_document(path, maximum).map_err(|error| {
        let storage = match &error {
            CliError::DocumentInput {
                cause: RawReadError::Storage(cause),
                ..
            } => Some(*cause),
            CliError::Diagnostic(diagnostic) => diagnostic.storage_error(),
            _ => None,
        };
        purrdf_validate::native_error::diagnostic("gts-shard-file", error, storage)
    })
}

fn read_stream_bounded(
    mut input: impl Read,
    maximum: usize,
    limit_error: impl FnOnce(usize) -> RawReadError + Copy,
) -> Result<Vec<u8>, RawReadError> {
    use purrdf_lex::allocation::{Memory, Resident};
    let mut bytes = Vec::new();
    let mut resident = Resident;
    let mut memory = Memory::new(&mut resident);
    let mut chunk = [0_u8; 8192];
    loop {
        let remaining = maximum - bytes.len();
        let requested = remaining.saturating_add(1).min(chunk.len());
        let read = match input.read(&mut chunk[..requested]) {
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) => {
                if let Some(limit) = gts_transport_input_limit(&error) {
                    return Err(RawReadError::GtsTransportLimit {
                        maximum: limit.maximum,
                    });
                }
                return Err(RawReadError::Io(error));
            }
            Ok(read) => read,
        };
        if read == 0 {
            return Ok(bytes);
        }
        if read > remaining {
            return Err(limit_error(maximum));
        }
        memory
            .extend(&mut bytes, chunk[..read].iter().copied())
            .map_err(RawReadError::Storage)?;
    }
}

fn gts_transport_input_limit<'a>(
    error: &'a (dyn std::error::Error + 'static),
) -> Option<&'a GtsTransportInputLimit> {
    let mut current = Some(error);
    while let Some(cause) = current {
        if let Some(limit) = cause.downcast_ref::<GtsTransportInputLimit>() {
            return Some(limit);
        }
        if let Some(limit) = cause
            .downcast_ref::<std::io::Error>()
            .and_then(std::io::Error::get_ref)
            .and_then(|inner| inner.downcast_ref::<GtsTransportInputLimit>())
        {
            return Some(limit);
        }
        current = cause.source();
    }
    None
}

/// The RFC-8089 `file://` IRI of a filesystem input — the document's **retrieval IRI**.
///
/// RFC-3986 §5.1.3 makes the retrieval URI the base of last resort, and this is one of the
/// three surfaces in this project that HAS one. The derivation itself is NOT here: it is
/// [`purrdf::slice::retrieval_base_iri`], the workspace's single implementation, which
/// `purrdf-slice` (the slice catalogue) and `purrdf-shapes` (the shape-union loader) read
/// their own documents through. A second transcription here is exactly how a platform
/// divergence hides — the Windows extended-length and UNC translation lives with the
/// derivation, so every surface gets it or none does.
///
/// What this function adds is the CLI's own diagnostic: the path as the operator spelled
/// it, and the `--base` escape hatch, which the library error cannot know about.
///
/// The path is canonicalized (by the shared derivation), so the base does not depend on
/// the working directory or on `..` segments in the argument. A path that cannot be
/// expressed as a `file://` IRI is a hard error, never a silent fall back to "no base".
pub(crate) fn retrieval_base_iri(path: &str) -> Result<String, CliError> {
    file_retrieval_iri(path).map_err(|error| {
        CliError::Runtime(format!(
            "{}: {error}; pass --base explicitly",
            display_path(path)
        ))
    })
}

/// Derive the same file retrieval IRI the CLI uses, retaining the native path refusal.
///
/// The shared slice derivation owns the original path and filesystem or IRI cause.
/// The CLI adds its path display and `--base` hint only when presenting the refusal.
///
/// # Errors
///
/// When `path` does not canonicalize, is not UTF-8, or has no usable `file://` IRI.
pub fn file_retrieval_iri(path: &str) -> Result<String, purrdf::slice::SliceError> {
    purrdf::slice::retrieval_base_iri(std::path::Path::new(path))
        .map(|base| base.as_str().to_owned())
}

/// The RFC-8089 `file://` IRI of an ALREADY-ABSOLUTE platform path, touching no filesystem.
///
/// Re-exported from the shared derivation rather than reimplemented: [`crate::cli`]'s
/// `--base` diagnostic must name the spelling that would have worked for a path that does
/// not exist yet, and it must name the SAME spelling the pipeline would have derived —
/// including the Windows extended-length and UNC translation.
pub(crate) use purrdf::slice::file_iri_for_absolute_path;

/// The base to parse `path` under: an explicit `--base` always wins, otherwise the
/// input's own retrieval IRI.
///
/// `-` (stdin) gets NO base and keeps the hard error, because a piped document has no
/// retrieval IRI to derive one from — there is no honest answer, so the parse refuses.
/// The refusal reaches the operator through [`with_cli_base_hint`], which is where the
/// message gets to name `--base`; this function only decides that there is no base, and
/// deliberately does not fabricate one. A syntax whose grammar admits no relative
/// reference gets no derived base either: it could not use one, and deriving it would
/// only pay a `canonicalize` to hand over a value that is never read.
pub(crate) fn effective_base(
    path: &str,
    format: NativeRdfFormat,
    base: Option<&str>,
) -> Result<Option<String>, CliError> {
    if let Some(explicit) = base {
        return Ok(Some(explicit.to_owned()));
    }
    if path == "-" || !format.admits_relative_iri() {
        return Ok(None);
    }
    retrieval_base_iri(path).map(Some)
}

/// Read an RDF text source at `path` into a dataset, STREAMING it when its syntax
/// allows.
///
/// This is the one seam every RDF-text input in the CLI passes through, so the decision
/// "stream or buffer" is made once, from the format's own
/// [`is_line_oriented`](NativeRdfFormat::is_line_oriented) property, rather than
/// re-decided per subcommand.
///
/// The streaming arm sniffs the transport wrapper off the leading four bytes and puts
/// them back (correct on a pipe, where seeking back is not available), then wraps the
/// stream in the matching decoder and parses THROUGH it. A truncated or corrupt frame
/// surfaces as a read failure part-way through and fails the whole parse: there is no
/// partial success, and nothing is written, exactly as on the buffered lane.
///
/// The buffered arm is unchanged — [`read_bytes_with_transport`] then the shared RDF input boundary —
/// and is what every non-line-oriented syntax takes.
///
/// The base the document parses under is [`effective_base`]'s answer, so an explicit
/// `--base` and the derived retrieval IRI are decided in one place rather than per lane.
pub(crate) fn load_native(
    path: &str,
    format: NativeRdfFormat,
    base: Option<&str>,
    policy: TransportPolicy,
    input_options: Option<&[u8]>,
) -> Result<Arc<RdfDataset>, CliError> {
    if input_options.is_some() && format != NativeRdfFormat::YamlLd {
        return Err(CliError::Usage(
            "YAML-LD input options require YAML-LD input".into(),
        ));
    }
    let base = effective_base(path, format, base)?;
    let base = base.as_deref();
    if !format.is_line_oriented() {
        let bytes = read_bytes_with_transport(path, policy)?;
        return purrdf_validate::rdf_input::parse(&bytes, format.media_type(), base, input_options)
            .map(|outcome| outcome.dataset)
            .map_err(|error| with_cli_base_hint(&error, base));
    }

    let decoded = open_native_line_stream(path, policy)?;
    parse_dataset_from_reader(decoded, format.media_type(), base)
        .map_err(|error| with_cli_base_hint(&error, base))
}

/// Like the ordinary source acquisition, additionally recording written tag forms.
pub(crate) fn load_native_with_forms(
    path: &str,
    format: NativeRdfFormat,
    base: Option<&str>,
) -> Result<(Arc<RdfDataset>, LanguageTagForms), CliError> {
    let base = effective_base(path, format, base)?;
    let base = base.as_deref();
    let policy = TransportPolicy::Detect;
    if format.is_line_oriented() {
        let decoded = open_native_line_stream(path, policy)?;
        parse_dataset_from_reader_with_language_tag_forms(decoded, format.media_type(), base)
    } else {
        let bytes = read_bytes_with_transport(path, policy)?;
        parse_dataset_with_language_tag_forms(&bytes, format.media_type(), base)
    }
    .map_err(|error| with_cli_base_hint(&error, base))
}

fn open_native_line_stream(path: &str, policy: TransportPolicy) -> Result<impl Read, CliError> {
    let stream = open_raw_stream(path)?;
    // Sniff before decoding, and only ever the magic-byte window: `Verbatim` skips the
    // sniff entirely (and so reads nothing ahead), `Forced` names the encoding without
    // consulting the content, and `Detect` applies the same content-first-then-name rule
    // the buffered lane applies.
    let (encoding, stream) = match policy {
        TransportPolicy::Verbatim => (None, sniff_nothing(stream)),
        TransportPolicy::Detect => sniff_transport(stream, transport_name(path))?,
        TransportPolicy::Forced(encoding) => {
            let (_sniffed, stream) = sniff_transport(stream, transport_name(path))?;
            (Some(encoding), stream)
        }
    };
    transport_reader(stream, encoding)
        .map_err(|error| CliError::native_in(&format!("{}: ", display_path(path)), error))
}

/// Read an RDF text source at `path` WHOLE and report everything its one parse learned:
/// the dataset, the base the document ended under, and the prefix map its syntax declared
/// (`purrdf_validate::rdf_input::parse`).
///
/// [`load_native`] is the lane for data, which streams a line-oriented syntax and needs
/// neither; this is the lane for a document whose DECLARATIONS are part of what it means —
/// a shapes graph, whose SHACL-SPARQL queries fall back on its prefix map and whose
/// `owl:imports` of its own IRI name the base it declares. It resolves the base and decodes
/// the transport exactly as [`load_native`] does, so the same file reads to the same graph
/// on both lanes.
pub(crate) fn load_native_document(
    path: &str,
    format: NativeRdfFormat,
    base: Option<&str>,
    input_options: Option<&[u8]>,
) -> Result<ParseOutcome, CliError> {
    if input_options.is_some() && format != NativeRdfFormat::YamlLd {
        return Err(CliError::Usage(
            "YAML-LD input options require YAML-LD input".into(),
        ));
    }
    let base = effective_base(path, format, base)?;
    let base = base.as_deref();
    let bytes = read_bytes_with_transport(path, TransportPolicy::Detect)?;
    purrdf_validate::rdf_input::parse(&bytes, format.media_type(), base, input_options)
        .map_err(|error| with_cli_base_hint(&error, base))
}

/// Close the sentence the library error cannot finish: name `--base`.
///
/// `purrdf-iri`'s `iri-relative-no-base` message ends at *"or pass a base IRI to the
/// API"*, and that is the furthest a library can honestly go — it does not know it is
/// being driven by a CLI, and it must read the same on the Rust, wasm, C and Python
/// surfaces. `--base` IS that API here, and every subcommand that reads an RDF document
/// carries the flag, so this layer is the one that can say so. Without this the operator
/// was told to "pass a base IRI to the API" by a program they were invoking as a command,
/// which names no action they can take.
///
/// The hint is appended ONLY for the base-less code, and only when no base was in force.
/// A relative reference that failed *despite* a base is a different fact — the base was
/// applied and did not cover the reference — and telling that user to pass `--base` would
/// send them to re-supply what they already gave. Every other diagnostic passes through
/// untouched, so an unrelated parse error never grows a suggestion that cannot help it.
fn with_cli_base_hint(error: &RdfDiagnostic, base: Option<&str>) -> CliError {
    if error.code == "iri-relative-no-base" && base.is_none() {
        return CliError::Runtime(format!("{error}; on this command that is `--base <IRI>`"));
    }
    CliError::Runtime(error.to_string())
}

/// Match the stream type from [`sniff_transport`] without reading ahead
/// when the caller has already selected the transport.
fn sniff_nothing<R: Read>(reader: R) -> purrdf_rdf::SniffedStream<R> {
    std::io::Cursor::new(Vec::new()).chain(reader)
}

/// Acquire a pack `path` (or stdin when `path` is `-`) as an immutable byte owner,
/// **without** verifying it.
///
/// The bytes are obtained through [`ImmutableInput`] — memory-safe against a hostile
/// concurrent pathname writer. Almost every consumer wants [`verified_pack_input`],
/// which additionally runs [`verify_pack`]; the standalone `pack verify` verb uses
/// this raw acquisition so it can surface the [`PackDigest`](purrdf_core::PackDigest)
/// that `verify_pack` returns rather than discard it.
///
/// A transport-wrapped pack is refused here by name. The pack lane's whole point is
/// that the bytes are acquired immutably and verified IN PLACE; decoding them into a
/// fresh buffer would discard exactly the property the lane exists for, so a gzip/zstd
/// pack is a request this pipeline declines rather than one it silently re-routes.
pub(crate) fn acquire_pack_input(path: &str) -> Result<ImmutableInput, CliError> {
    acquire_sealed_input(path, "pack container")
}

/// Acquire a prepared SHACL shapes product `path` (or stdin when `path` is `-`) as an
/// immutable byte owner, **without** admitting it.
///
/// A product is the same KIND of input a pack is — a digest-chained container whose
/// integrity is checked over the bytes in hand — so it is acquired through the same
/// [`ImmutableInput`] authority, for the same reason: a hostile concurrent pathname
/// writer must not be able to move the bytes out from under the verification. The
/// `purrdf_shapes::product::ShapesProductView` a caller opens borrows this owner's
/// bytes, so the owner has to stay alive for the whole operation.
pub(crate) fn acquire_product_input(path: &str) -> Result<ImmutableInput, CliError> {
    acquire_sealed_input(path, "prepared shapes product")
}

/// The one sealed-acquisition body both container inputs share, with `what` naming the
/// container in the transport refusal.
///
/// Parameterizing the noun rather than copying the function is what keeps the two lanes
/// from drifting apart on the property that matters — every byte a container check runs
/// over is acquired immutably — while still naming the right thing in the diagnostic.
fn acquire_sealed_input(path: &str, what: &str) -> Result<ImmutableInput, CliError> {
    let input = if path == "-" {
        ImmutableInput::from_stdin()?
    } else {
        ImmutableInput::from_disk_path(path)?
    };
    if let Some(encoding) = detect_transport(input.as_bytes(), transport_name(path)) {
        return Err(CliError::Usage(format!(
            "{}: the {what} cannot be read through a {encoding} transport wrapper. A \
             {what} is acquired as immutable bytes and verified in place; decoding it into a \
             fresh buffer would discard that guarantee. Decompress it first",
            display_path(path)
        )));
    }
    Ok(input)
}

/// Acquire a pack `path` (or stdin) as an immutable owner and verify it **once**.
///
/// [`verify_pack`] (fail-closed, canonical integrity) runs over the already-immutable
/// bytes, so nothing enters the pipeline unverified. The returned owner must be held
/// alive for as long as its bytes are used: a [`PackView`] borrows them zero-copy, so
/// callers keep the [`ImmutableInput`] in scope for the whole operation. This is the
/// single acquisition seam the pipeline arms below and `convert`'s pack→pack byte
/// passthrough route through.
pub(crate) fn verified_pack_input(
    path: &str,
    canonical: &mut crate::canonical::Request,
) -> Result<ImmutableInput, CliError> {
    let input = acquire_pack_input(path)?;
    verify_pack_input_with_control(input, canonical.control()?)
}

pub(crate) fn verify_pack_input_with_control(
    input: ImmutableInput,
    control: &mut purrdf_core::CanonicalizationControl<'_>,
) -> Result<ImmutableInput, CliError> {
    // Unconditional canonical integrity, once, over the stable bytes.
    verify_pack(input.as_bytes(), control)?;
    Ok(input)
}

/// The input budget and the scope of explicit CLI overrides.
#[derive(Clone, Copy)]
pub(crate) struct GtsInputLimits {
    pub(crate) legacy: GtsReadLimits,
    pub(crate) requires_generation_one: bool,
    pub(crate) rows_override: bool,
}

impl Default for GtsInputLimits {
    fn default() -> Self {
        Self {
            legacy: GtsReadLimits::UNBOUNDED,
            requires_generation_one: false,
            rows_override: false,
        }
    }
}

/// Fold a GTS source without signer authentication into its dataset AND the ledger of what the read dropped: the
/// envelope material and every language tag the dataset folded to lower case.
///
/// Both generation readers preserve per-segment blank-node scope. The generation 2
/// path requires a complete RDF fold and records the transport material and annotation
/// multiplicities omitted by the RDF projection.
pub(crate) fn load_gts(
    path: &str,
    policy: TransportPolicy,
    limits: GtsInputLimits,
    authentication: Option<&purrdf::gts::AuthenticatedGtsPolicyV1>,
) -> Result<(Arc<RdfDataset>, LossLedger), CliError> {
    let (dataset, losses, _) = load_gts_impl(path, policy, limits, authentication)?;
    Ok((dataset, losses))
}

pub(crate) fn load_gts_with_forms(
    path: &str,
    limits: GtsInputLimits,
) -> Result<(Arc<RdfDataset>, LanguageTagForms), CliError> {
    let maximum = limits.legacy.encoded_input_bytes;
    let mut decoded = open_gts_stream(path, TransportPolicy::Detect, maximum)?;
    let mut prefix = [0_u8; GTS_OPENER_PROBE_BYTES];
    let mut len = 0;
    while len < prefix.len() {
        match decoded.read(&mut prefix[len..]) {
            Ok(0) => break,
            Ok(bytes) => len += bytes,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            Err(error) => {
                return Err(CliError::DocumentInput {
                    path: display_path(path).to_owned(),
                    cause: RawReadError::Io(error),
                });
            }
        }
    }
    let prefix = &prefix[..len];
    let decoded = prefix.chain(decoded);
    let source = display_path(path);
    if !has_gts_v2_opener(prefix) {
        let (bundle, forms) =
            import_gts_events_from_reader_with_language_tag_forms(decoded, limits.legacy)?;
        return Ok((bundle.dataset, forms));
    }
    check_gts_v2_limits(limits, false, source)?;
    let bytes = read_stream_bounded(decoded, maximum, |maximum| RawReadError::DecodedLimit {
        maximum,
    })
    .map_err(|cause| CliError::DocumentInput {
        path: source.to_owned(),
        cause,
    })?;
    let (dataset, _, forms) = load_gts_projection(
        &bytes,
        true,
        limits,
        limits.legacy != GtsReadLimits::UNBOUNDED,
        source,
        true,
    )?;
    let forms =
        forms.ok_or_else(|| CliError::Runtime("shape requires GTS language tag counts".into()))?;
    Ok((dataset, forms))
}

/// Name a GTS read ceiling without rendering the retained native error or its location.
pub(crate) fn shape_gts_limit(error: &CliError) -> Option<&'static str> {
    use purrdf::gts::reader::{GtsReadLimitError, GtsReadResource};
    use purrdf::gts::v2::{PayloadRefusal, ReadFailure};

    const DECODED_INPUT_BYTES: &str = "decoded-gts-input-bytes";

    if let CliError::DocumentInput { cause, .. } = error {
        match cause {
            RawReadError::DecodedLimit { .. } => return Some(DECODED_INPUT_BYTES),
            RawReadError::GtsTransportLimit { .. } => {
                return Some(GtsReadResource::EncodedInputBytes.label());
            }
            _ => {}
        }
    }
    if gts_transport_input_limit(error).is_some() {
        return Some(GtsReadResource::EncodedInputBytes.label());
    }

    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(cause) = current {
        if let Some(refusal) = cause.downcast_ref::<GtsReadLimitError>() {
            // The GTS reader counts its input after transport decoding.
            return Some(match refusal.resource {
                GtsReadResource::EncodedInputBytes => DECODED_INPUT_BYTES,
                resource => resource.label(),
            });
        }
        if let Some(failure) = cause.downcast_ref::<ReadFailure>() {
            match failure {
                ReadFailure::ItemCapacity { .. } => return Some(GtsReadResource::Items.label()),
                ReadFailure::PayloadRefusal(PayloadRefusal::TotalDecoded(_)) => {
                    return Some(GtsReadResource::TotalDecodedBytes.label());
                }
                _ => {}
            }
        }
        current = cause.source();
    }
    None
}

type GtsProjection = (Arc<RdfDataset>, LossLedger, Option<LanguageTagForms>);

fn load_gts_impl(
    path: &str,
    policy: TransportPolicy,
    limits: GtsInputLimits,
    authentication: Option<&purrdf::gts::AuthenticatedGtsPolicyV1>,
) -> Result<GtsProjection, CliError> {
    let bounded = limits.legacy != GtsReadLimits::UNBOUNDED;
    let bytes = if bounded {
        read_gts_bytes_with_transport(path, policy, limits.legacy.encoded_input_bytes)?
    } else {
        read_bytes_with_transport(path, policy)?
    };
    let source = display_path(path);
    let is_v2 = has_gts_v2_opener(&bytes);
    if is_v2 {
        check_gts_v2_limits(limits, authentication.is_some(), source)?;
    }
    if let Some(authentication) = authentication {
        let imported = purrdf::gts::authenticated_import_gts_v1(&bytes, authentication)
            .map_err(|cause| CliError::gts_input(source, cause))?;
        let (dataset, evidence, losses) = imported.into_parts_with_losses();
        let ledger = authenticated_gts_loss_ledger(&losses, source);
        let mut stderr = std::io::stderr().lock();
        write_authentication_evidence(
            &mut stderr,
            evidence.generation().label(),
            evidence.observed_head(),
            evidence.signatures(),
            evidence.authenticated_segments(),
            evidence.trusted_keys_supplied(),
        )
        .map_err(CliError::OutputIo)?;
        return Ok((dataset, ledger, None));
    }
    load_gts_projection(&bytes, is_v2, limits, bounded, source, false)
}

fn check_gts_v2_limits(
    limits: GtsInputLimits,
    authenticated: bool,
    source: &str,
) -> Result<(), CliError> {
    if limits.requires_generation_one {
        return Err(CliError::Runtime(format!(
            "{source}: a GTS read limit override requires generation 1. For generation 2, use encoded-input-bytes, items or total-decoded-bytes; authenticated reads also accept rows."
        )));
    }
    if limits.rows_override && !authenticated {
        return Err(CliError::Runtime(format!(
            "{source}: a rows limit for generation 2 requires authenticated GTS input"
        )));
    }
    Ok(())
}

fn load_gts_projection(
    bytes: &[u8],
    is_v2: bool,
    limits: GtsInputLimits,
    bounded: bool,
    source: &str,
    count_language_tags: bool,
) -> Result<GtsProjection, CliError> {
    if is_v2 {
        let graph_limits = if bounded {
            purrdf::gts::authenticated_gts_read_limits_v1(limits.legacy)
        } else {
            ReadLimits::default()
        };
        let read = purrdf::gts::v2::read_with_limits(bytes, graph_limits)
            .map_err(|cause| CliError::gts_input(source, cause))?;
        let ReadGraph::Second(graph) = read else {
            return Err(CliError::Runtime(format!(
                "{source}: the GTS opener did not select the generation 2 reader"
            )));
        };
        let mut ledger = gts_v2_loss_ledger(&graph, source);
        let fold = graph
            .into_complete_rdf()
            .map_err(|cause| CliError::gts_input(source, cause))?;
        let (dataset, losses, forms) = if count_language_tags {
            dataset_from_gts_v2_fold_with_language_tag_forms(&fold)
                .map(|(dataset, losses, forms)| (dataset, losses, Some(forms)))
        } else {
            dataset_from_gts_v2_fold_with_losses(&fold)
                .map(|(dataset, losses)| (dataset, losses, None))
        }
        .map_err(|cause| CliError::gts_input(source, cause))?;
        for entry in losses.entries() {
            ledger.record(entry.clone());
        }
        return Ok((dataset, ledger, forms));
    }
    let bundle = import_gts_events_with_limits(bytes, limits.legacy)
        .map_err(|diagnostic| CliError::Runtime(format!("{source}: {diagnostic}")))?;
    let mut ledger = gts_envelope_ledger(&bundle.envelope.lookaside, source);
    for entry in bundle.envelope.losses.entries() {
        ledger.record(entry.clone());
    }
    Ok((bundle.dataset, ledger, None))
}

fn write_authentication_evidence(
    output: &mut impl Write,
    generation: &str,
    observed_head: &[u8],
    signatures: usize,
    authenticated_segments: usize,
    trusted_keys_supplied: usize,
) -> std::io::Result<()> {
    writeln!(
        output,
        "{{\"contract\":\"authenticated-gts-v1\",\"generation\":\"{generation}\",\"observed_head\":\"{}\",\"signatures\":{signatures},\"authenticated_segments\":{authenticated_segments},\"trusted_keys_supplied\":{trusted_keys_supplied}}}",
        purrdf_hash::hex::Lower(observed_head),
    )?;
    output.flush()
}

fn gts_v2_loss_ledger(graph: &RdfGraph<'_>, source: &str) -> LossLedger {
    let annotation_rows = graph
        .rdf
        .lines()
        .filter(|&line| {
            matches!(line, Line::Annotation(_, count, _) if count.get() > 1)
                && !graph.references.visible.hides_line(line)
        })
        .count();
    let signature_records = graph
        .signatures
        .iter()
        .map(|frame| frame.checks.len())
        .sum();
    gts_v2_loss_ledger_from_counts(
        [
            graph.segment_authentication.len(),
            graph.blobs.len() + graph.external_blobs.len(),
            signature_records,
            graph.rdf.values().len(),
            graph.references.bindings.len(),
            graph.references.suppressions.len(),
            annotation_rows,
        ],
        source,
    )
}

fn authenticated_gts_loss_ledger(
    losses: &purrdf::gts::AuthenticatedGtsLossesV1,
    source: &str,
) -> LossLedger {
    let mut ledger = match losses.second_generation() {
        Some(summary) => gts_v2_loss_ledger_from_counts(
            [
                summary.segments(),
                summary.blobs(),
                summary.signatures(),
                summary.typed_values(),
                summary.bindings(),
                summary.suppressions(),
                summary.annotation_multiplicities(),
            ],
            source,
        ),
        None => gts_envelope_ledger(&losses.envelope().lookaside, source),
    };
    for entry in losses.envelope().losses.entries() {
        ledger.record(entry.clone());
    }
    ledger
}

fn gts_v2_loss_ledger_from_counts(counts: [usize; 7], source: &str) -> LossLedger {
    let descriptions = [
        (
            GTS_LOSS_CODES[0].0,
            "GTS segment framing and authentication summaries are omitted from the RDF dataset.",
        ),
        (
            GTS_LOSS_CODES[3].0,
            "GTS inline and external blob declarations are omitted from the RDF dataset.",
        ),
        (
            GTS_LOSS_CODES[6].0,
            "The retained GTS signature check records are omitted from the RDF dataset.",
        ),
        (
            "gts-v2-typed-values-dropped",
            "GTS typed value definitions are omitted. RDF literal lexical forms are preserved.",
        ),
        (
            "gts-v2-bindings-dropped",
            "GTS transport bindings are omitted from the RDF dataset.",
        ),
        (
            "gts-v2-suppression-record-dropped",
            "GTS suppression records determine the visible RDF lines and are omitted from the RDF dataset.",
        ),
        (
            "gts-v2-annotation-multiplicity-dropped",
            "RDF projection represents each annotation with set semantics.",
        ),
    ];
    let mut ledger = LossLedger::new();
    for ((code, note), count) in descriptions.into_iter().zip(counts) {
        if count != 0 {
            ledger.record(gts_loss_entry(
                code,
                note,
                source,
                vec![LossDetail::count("count", count as u64)],
            ));
        }
    }
    ledger
}

fn read_gts_bytes_with_transport(
    path: &str,
    policy: TransportPolicy,
    maximum: usize,
) -> Result<Vec<u8>, CliError> {
    let decoded = open_gts_stream(path, policy, maximum)?;
    read_stream_bounded(decoded, maximum, |maximum| RawReadError::DecodedLimit {
        maximum,
    })
    .map_err(|cause| CliError::DocumentInput {
        path: display_path(path).to_owned(),
        cause,
    })
}

fn open_gts_stream(
    path: &str,
    policy: TransportPolicy,
    maximum: usize,
) -> Result<impl Read, CliError> {
    let document_error = |cause| CliError::DocumentInput {
        path: display_path(path).to_owned(),
        cause,
    };
    let source = LimitedGtsTransport::new(
        open_raw_stream(path).map_err(|error| document_error(RawReadError::Io(error)))?,
        maximum,
    );
    let (encoding, stream) = match policy {
        TransportPolicy::Verbatim => (None, sniff_nothing(source)),
        TransportPolicy::Forced(encoding) => (Some(encoding), sniff_nothing(source)),
        TransportPolicy::Detect => sniff_transport(source, transport_name(path))
            .map_err(|error| document_error(RawReadError::Io(error)))?,
    };
    transport_reader(stream, encoding)
        .map_err(|error| document_error(RawReadError::Transport(error)))
}

/// Raw transport input admitted before sniffing or decoder construction.
///
/// Zstandard skippable frames are consumed while the transport reader is
/// constructed, so limiting only its decoded output would leave that work
/// unbounded. This adapter permits exactly the configured source byte maximum
/// and probes one adjacent byte only when a consumer asks whether the stream
/// ended.
struct LimitedGtsTransport<R> {
    inner: R,
    remaining: usize,
    maximum: usize,
}

#[derive(Debug)]
struct GtsTransportInputLimit {
    maximum: usize,
}

impl std::fmt::Display for GtsTransportInputLimit {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "encoded GTS transport input requires more than {} bytes",
            self.maximum
        )
    }
}

impl std::error::Error for GtsTransportInputLimit {}

impl<R> LimitedGtsTransport<R> {
    const fn new(inner: R, maximum: usize) -> Self {
        Self {
            inner,
            remaining: maximum,
            maximum,
        }
    }
}

impl<R: Read> Read for LimitedGtsTransport<R> {
    fn read(&mut self, output: &mut [u8]) -> std::io::Result<usize> {
        if output.is_empty() {
            return Ok(0);
        }
        if self.remaining > 0 {
            let width = self.remaining.min(output.len());
            let count = self.inner.read(&mut output[..width])?;
            self.remaining -= count;
            return Ok(count);
        }
        let mut adjacent = [0_u8; 1];
        loop {
            match self.inner.read(&mut adjacent) {
                Ok(0) => return Ok(0),
                Ok(_) => {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        GtsTransportInputLimit {
                            maximum: self.maximum,
                        },
                    ));
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(error) => return Err(error),
            }
        }
    }
}

/// The GTS loss-ledger code family: what a GTS envelope carried and an RDF dataset
/// cannot. Each is recorded ONLY when the imported bundle actually carried that
/// material, with the count read off the bundle.
const GTS_LOSS_CODES: [(&str, &str); 7] = [
    (
        "gts-segment-ledger-dropped",
        "segment record(s) (head id, declared profile, streamable-layout claim) are not \
         representable in an RDF dataset. The segments' BLANK-NODE SCOPES ARE PRESERVED — the \
         authoritative event importer reads the file per segment — so this is the loss of the \
         segment LEDGER, not of segment identity in the graph",
    ),
    (
        "gts-sidecar-resources-dropped",
        "typed sidecar resource declaration(s) (SHACL/ShEx/docs/logic/schema/query companions) \
         travel beside the hot graph in the GTS envelope and have no place in an RDF dataset",
    ),
    (
        "gts-metadata-dropped",
        "scoped key/value metadata entr(y|ies) from the GTS envelope are not triples and are \
         not carried into the RDF dataset",
    ),
    (
        "gts-blob-references-dropped",
        "content-addressed blob reference(s) (digest plus origin segments, never the payload \
         bytes) are envelope material with no RDF dataset representation",
    ),
    (
        "gts-suppressions-dropped",
        "`suppress` directive(s) (GTS section 11) are an overlay on the transport, not \
         statements, and do not survive into an RDF dataset",
    ),
    (
        "gts-opaque-nodes-dropped",
        "frame(s) the reader preserved as opaque nodes rather than decoded content are \
         envelope material and are not carried into the RDF dataset",
    ),
    (
        "gts-signature-records-dropped",
        "COSE frame signature record(s) certify the TRANSPORT rather than any triple, so they \
         do not survive into an RDF dataset",
    ),
];

/// The ledger of what a GTS envelope carried and the RDF dataset could not.
///
/// Every entry's count comes from the [`RdfLookaside`] the importer returned, and an
/// empty table records nothing — an envelope that carried no blobs must not claim a blob
/// loss. The segment entry additionally carries the segment head ids verbatim, in
/// segment order, so an operator can trace a converted document back to the exact
/// segments it came from: the provenance the envelope held, surfaced at the moment it
/// stops travelling with the graph.
fn gts_envelope_ledger(lookaside: &RdfLookaside, source: &str) -> LossLedger {
    let counts = [
        lookaside.segments.len(),
        lookaside.resources.len(),
        lookaside.metadata.len(),
        lookaside.blobs.len(),
        lookaside.suppressions.len(),
        lookaside.opaque_nodes.len(),
        lookaside.signatures.len(),
    ];

    let mut ledger = LossLedger::new();
    for ((code, note), count) in GTS_LOSS_CODES.into_iter().zip(counts) {
        if count == 0 {
            continue;
        }
        let mut detail = vec![LossDetail::count("count", count as u64)];
        if code == GTS_LOSS_CODES[0].0 {
            // One fact per segment, in segment order, so an operator can trace a
            // converted document back to the exact segments it came from: the
            // head id, or the position of a segment that carries none.
            detail.extend(
                lookaside
                    .segments
                    .iter()
                    .enumerate()
                    .map(|(position, segment)| {
                        segment.head.as_deref().map_or_else(
                            // usize widens to u64 without loss on every supported target.
                            || LossDetail::count("headless-segment", position as u64),
                            |head| LossDetail::identifier("segment-head", head),
                        )
                    }),
            );
        }
        ledger.record(gts_loss_entry(code, note, source, detail));
    }
    ledger
}

fn gts_loss_entry(
    code: &'static str,
    note: &'static str,
    source: &str,
    detail: Vec<LossDetail>,
) -> LossEntry {
    LossEntry {
        code: Cow::Borrowed(code),
        from: Cow::Borrowed("gts"),
        to: Cow::Borrowed("rdf-1.2-dataset"),
        note: Cow::Borrowed(note),
        site: LossSite::Document {
            path: Some(source.to_owned()),
            line: None,
            column: None,
        },
        subject: LossSubject::Absent,
        detail,
    }
}

/// Open `path` as the concrete view its `format` implies and run `op` over it.
///
/// The text arm parses into an `RdfDataset`; the pack arm acquires a verified,
/// immutable byte owner ([`verified_pack_input`]) and opens a zero-copy `PackView`
/// over it. The owner is held alive for the whole `op.run` call. The GTS arm folds the
/// file through [`load_gts`] and runs over the resulting dataset.
///
/// The GTS envelope ledger is DISCARDED here, because this entry point answers a
/// question (a query, a description, an entailment) rather than converting a document,
/// and none of those verbs surfaces a conversion ledger for their input. `convert`,
/// which does, routes a GTS source through [`load_dataset_reporting`] instead.
pub(crate) fn run_over_input<Op: ViewOp>(
    path: &str,
    format: SourceFormat,
    base: Option<&str>,
    input_options: Option<&[u8]>,
    op: Op,
    canonical: &mut crate::canonical::Request,
) -> Result<Op::Output, CliError> {
    run_over_input_with_transport(
        path,
        format,
        base,
        TransportPolicy::Detect,
        input_options,
        op,
        canonical,
    )
}

/// [`run_over_input`] under an explicit [`TransportPolicy`].
///
/// `convert` is the one subcommand that offers `--transport`, and it reaches this
/// variant so an explicitly-named encoding is HONOURED on the zero-copy lane rather than
/// quietly overridden by the sniff — a flag accepted and ignored being the shape this
/// pipeline refuses everywhere else.
pub(crate) fn run_over_input_with_transport<Op: ViewOp>(
    path: &str,
    format: SourceFormat,
    base: Option<&str>,
    policy: TransportPolicy,
    input_options: Option<&[u8]>,
    op: Op,
    canonical: &mut crate::canonical::Request,
) -> Result<Op::Output, CliError> {
    canonical.note_gts_input(format == SourceFormat::Gts);
    refuse_container_input_options(format, input_options)?;
    match format {
        SourceFormat::Native(rdf_format) => {
            let dataset = load_native(path, rdf_format, base, policy, input_options)?;
            op.run(&*dataset, canonical)
        }
        SourceFormat::Pack => {
            let input = verified_pack_input(path, canonical)?;
            let view = PackView::from_bytes(input.as_bytes())?;
            op.run(&view, canonical)
        }
        SourceFormat::Gts => {
            let (dataset, _envelope_ledger) = load_gts(
                path,
                policy,
                canonical.gts_read_limits(),
                canonical.gts_authentication(),
            )?;
            op.run(&*dataset, canonical)
        }
        _ => Err(crate::format::unsupported_format(
            format,
            "the input source",
        )),
    }
}

/// Open `path` and reconstruct a concrete `Arc<RdfDataset>`, whatever its kind.
///
/// The text arm parses directly; the pack arm opens a verified zero-copy `PackView`
/// (over an immutable byte owner) and reconstructs a concrete dataset via
/// [`dataset_from_view`]; the GTS arm folds the file through the authoritative event
/// importer. This is the entry point for steps that genuinely need an owned MUTABLE
/// dataset (e.g. SPARQL UPDATE), which cannot run over an immutable view; read-only
/// reasoning enters the reasoner over the `PackView` directly through
/// [`run_over_input`] instead.
///
/// A GTS envelope ledger is discarded here for the reason [`run_over_input`] discards
/// one; [`load_dataset_reporting`] is the variant that carries it.
pub(crate) fn load_dataset(
    path: &str,
    format: SourceFormat,
    base: Option<&str>,
    input_options: Option<&[u8]>,
    canonical: &mut crate::canonical::Request,
) -> Result<Arc<RdfDataset>, CliError> {
    load_dataset_reporting(
        path,
        format,
        base,
        TransportPolicy::Detect,
        input_options,
        canonical,
    )
    .map(|(dataset, _)| dataset)
}

/// [`load_dataset`] plus the ledger of what reading this source dropped.
///
/// The ledger is empty for every source but GTS, whose envelope and folded language
/// tags are the only input-side material this pipeline loses on the way in (see
/// [`gts_envelope_ledger`] and [`load_gts`]).
pub(crate) fn load_dataset_reporting(
    path: &str,
    format: SourceFormat,
    base: Option<&str>,
    policy: TransportPolicy,
    input_options: Option<&[u8]>,
    canonical: &mut crate::canonical::Request,
) -> Result<(Arc<RdfDataset>, LossLedger), CliError> {
    canonical.note_gts_input(format == SourceFormat::Gts);
    refuse_container_input_options(format, input_options)?;
    match format {
        SourceFormat::Native(rdf_format) => Ok((
            load_native(path, rdf_format, base, policy, input_options)?,
            LossLedger::new(),
        )),
        SourceFormat::Pack => {
            let input = verified_pack_input(path, canonical)?;
            let view = PackView::from_bytes(input.as_bytes())?;
            Ok((dataset_from_view(&view)?, LossLedger::new()))
        }
        SourceFormat::Gts => {
            let loaded = load_gts(
                path,
                policy,
                canonical.gts_read_limits(),
                canonical.gts_authentication(),
            )?;
            Ok(loaded)
        }
        _ => Err(crate::format::unsupported_format(
            format,
            "the input source",
        )),
    }
}

/// Reject native text controls before a pack or GTS container is acquired.
fn refuse_container_input_options(
    format: SourceFormat,
    input_options: Option<&[u8]>,
) -> Result<(), CliError> {
    if input_options.is_some() && !matches!(format, SourceFormat::Native(_)) {
        return Err(CliError::Usage(
            "YAML-LD input options require YAML-LD input".into(),
        ));
    }
    Ok(())
}

/// Admit formats and read one bounded, named YAML-LD options file before data I/O.
pub(crate) fn read_yamlld_input_options(
    path: &std::path::Path,
    formats: &[SourceFormat],
) -> Result<Vec<u8>, CliError> {
    if formats
        .iter()
        .any(|format| *format != SourceFormat::Native(NativeRdfFormat::YamlLd))
    {
        return Err(CliError::Usage(
            "--yamlld-input-options requires every input to be YAML-LD".into(),
        ));
    }
    let file = std::fs::File::open(path)
        .map_err(|error| CliError::native_in(&format!("{}: ", path.display()), error))?;
    let mut bytes = Vec::new();
    file.take((purrdf_validate::rdf_input::MAX_OPTIONS_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(|error| CliError::native_in(&format!("{}: ", path.display()), error))?;
    purrdf_validate::rdf_input::options(&bytes).map_err(CliError::native)?;
    Ok(bytes)
}

/// Serialize the input at `path` (text, pack, or GTS) to N-Quads over its view.
///
/// A pack is **not** rebuilt into an owned `RdfDataset` to be serialized: the
/// `PackView` is serialized directly. This is the read side of the `entails` and
/// `consistency` string boundaries, which decide over N-Quads text.
pub(crate) fn serialize_input_to_nquads(
    path: &str,
    format: SourceFormat,
    base: Option<&str>,
    input_options: Option<&[u8]>,
    canonical: &mut crate::canonical::Request,
) -> Result<SerializeOutcome, CliError> {
    struct NQuadsOp;

    impl ViewOp for NQuadsOp {
        type Output = SerializeOutcome;

        fn run<D: InputView>(
            self,
            view: &D,
            _canonical: &mut crate::canonical::Request,
        ) -> Result<Self::Output, CliError> {
            // No EGRESS base, and `None` is the right value rather than an omission:
            // `base` is the INGRESS base, which `run_over_input` has already applied
            // while parsing, and N-Quads' `emits_base` registry column is `false`, so
            // `serialize_dataset_to_format` would discard anything passed here anyway
            // (its `resolve_base` filters on exactly that column). This boundary decides
            // over absolute N-Quads by design.
            Ok(serialize_dataset_to_format(
                view,
                NativeRdfFormat::NQuads,
                None,
            )?)
        }
    }

    run_over_input(path, format, base, input_options, NQuadsOp, canonical)
}

impl purrdf_hash::error::StructuredError for GtsTransportInputLimit {
    purrdf_hash::error_visit! {
        @record self { maximum } => "gts-transport-input-limit" {
            "maximum" => ByteCount(self.maximum as u128),
        }
    }
}

#[cfg(test)]
mod retrieval_tests {
    use super::{display_path, file_retrieval_iri, retrieval_base_iri};

    #[test]
    fn retrieval_refusal_retains_the_path_and_native_io_cause_before_cli_presentation() {
        let missing = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("Cargo.toml")
            .join("missing.ttl");
        let path = missing.to_str().expect("manifest path is UTF-8");
        let expected = std::fs::canonicalize(&missing)
            .expect_err("a regular manifest file cannot contain a child path");
        let error = file_retrieval_iri(path).expect_err("missing file cannot supply a base");
        let purrdf::slice::SliceError::InvalidPath(
            purrdf::slice::error::PathRefusal::Canonicalize {
                path: offered,
                cause,
            },
        ) = &error
        else {
            panic!("expected original path refusal, got {error:?}");
        };
        assert_eq!(offered, &missing);
        assert_eq!(cause.original().kind(), expected.kind());
        assert_eq!(cause.original().raw_os_error(), expected.raw_os_error());
        assert_eq!(
            retrieval_base_iri(path)
                .expect_err("CLI must refuse the same missing file")
                .to_string(),
            format!("{}: {error}; pass --base explicitly", display_path(path))
        );
    }
}

#[cfg(test)]
mod transport_limit_tests {
    use super::{LimitedGtsTransport, RawReadError, read_stream_bounded};
    use purrdf_hash::error::ErrorValue;
    use purrdf_testkit::error_capture::Capture;

    #[test]
    fn gts_transport_limit_retains_its_structured_resource_and_maximum() {
        let exact = LimitedGtsTransport::new(std::io::Cursor::new(b"abc"), 3);
        assert_eq!(
            read_stream_bounded(exact, 16, |maximum| RawReadError::DecodedLimit { maximum })
                .expect("the exact encoded transport input remains valid"),
            b"abc"
        );

        let adjacent = LimitedGtsTransport::new(std::io::Cursor::new(b"abcd"), 3);
        let error = read_stream_bounded(adjacent, 16, |maximum| RawReadError::DecodedLimit {
            maximum,
        })
        .expect_err("the adjacent encoded transport byte is refused");
        assert!(matches!(
            error,
            RawReadError::GtsTransportLimit { maximum: 3 }
        ));
        let captured = Capture::read(&error);
        assert_eq!(captured.code, "raw-input-limit");
        assert!(matches!(
            captured.field("maximum"),
            ErrorValue::ByteCount(3)
        ));
    }
}

#[cfg(test)]
mod authentication_evidence_tests {
    use std::io::{self, Write};

    use super::write_authentication_evidence;

    struct RefusingWriter {
        refuse_flush: bool,
    }

    impl Write for RefusingWriter {
        fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
            if self.refuse_flush {
                Ok(bytes.len())
            } else {
                Err(io::Error::other("evidence write refused"))
            }
        }

        fn flush(&mut self) -> io::Result<()> {
            if self.refuse_flush {
                Err(io::Error::other("evidence flush refused"))
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn authentication_evidence_requires_complete_output_protocol_success() {
        let head = [0xab; 32];
        let mut output = Vec::new();
        write_authentication_evidence(&mut output, "v2", &head, 3, 2, 4)
            .expect("the exact evidence protocol remains writable");
        assert_eq!(
            String::from_utf8(output).unwrap(),
            format!(
                "{{\"contract\":\"authenticated-gts-v1\",\"generation\":\"v2\",\"observed_head\":\"{}\",\"signatures\":3,\"authenticated_segments\":2,\"trusted_keys_supplied\":4}}\n",
                "ab".repeat(32)
            )
        );

        let write = write_authentication_evidence(
            &mut RefusingWriter {
                refuse_flush: false,
            },
            "v2",
            &head,
            3,
            2,
            4,
        )
        .expect_err("a refused evidence write prevents success");
        assert_eq!(write.kind(), io::ErrorKind::Other);

        let flush = write_authentication_evidence(
            &mut RefusingWriter { refuse_flush: true },
            "v2",
            &head,
            3,
            2,
            4,
        )
        .expect_err("a refused evidence flush prevents success");
        assert_eq!(flush.kind(), io::ErrorKind::Other);
    }
}
