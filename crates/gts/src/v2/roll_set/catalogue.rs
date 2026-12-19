// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc. <paudley@blackcatinformatics.ca>
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! The application projection of a checked PF-rollset catalogue.

use core::num::NonZeroU64;
use std::borrow::Cow;
use std::collections::TryReserveError;
use std::fmt;
use std::io::{self, Write};

use purrdf_hash::error::ErrorValue;
use purrdf_iri::vocab::rdf;
use purrdf_lex::allocation::try_boxed;
use purrdf_xsd::datatype::XSD_NON_NEGATIVE_INTEGER;

use crate::FastSet;
use crate::v2::forward::OpenerState;
use crate::v2::profile::roll_set::{CATALOGUE, CatalogueIndex, MEMBER, Property, project};
use crate::v2::sealing::SealingInputs;
use crate::v2::writer::Buffer;
use crate::v2::{
    DIGEST_LENGTH, FileEnd, FoldError, Line, Lineage, Profile, ProfileViolation, RdfFold, RdfGraph,
    ReadError, ReadGraph, ReadLimits, SegmentWriteError, SegmentWriter, SignatureInputs, Term,
    TermId, TypedValue, read_with_inputs,
};

use super::{MemberIdentity, PageVocabulary, RollSetError, RollSetMember, summarize_fold};

const BIND_CONTENT: &str = "https://w3id.org/gts/pf/rollset#content";
const BIND_HEAD: &str = "https://w3id.org/gts/pf/rollset#head";
const BIND_BYTES: &str = "https://w3id.org/gts/pf/rollset#bytes";

type SegmentTip = ([u8; DIGEST_LENGTH], Option<u64>);

/// A member identity selected by the profile's `binds` property.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum CatalogueBinding {
    /// Compare the content digest of the member's fold.
    Content,
    /// Compare the checked head of the member's last segment.
    Head,
    /// Compare the digest of the entire member file.
    Bytes,
}

impl CatalogueBinding {
    pub(in crate::v2) fn from_iri(iri: &str) -> Option<Self> {
        Some(match iri {
            BIND_CONTENT => Self::Content,
            BIND_HEAD => Self::Head,
            BIND_BYTES => Self::Bytes,
            _ => return None,
        })
    }
}

/// A member of a validated catalogue, with term handles in that catalogue's fold.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct CatalogueMember {
    /// IRI or blank node that identifies the member in the catalogue.
    pub node: TermId,
    /// One-based member ordinal.
    pub ordinal: u64,
    /// Node of the immediately preceding member, when present.
    pub predecessor: Option<TermId>,
    /// Typed octets that state the last segment head.
    pub head: TermId,
    /// Typed octets that state the digest of the whole file.
    pub file_digest: TermId,
    /// Entry count stated by the application.
    pub entry_count: u64,
    /// Lower and upper bounds in the declared ordering datatype.
    pub order: [TermId; 2],
    /// Identity selected by the member entry.
    pub binding: CatalogueBinding,
    /// Typed octets that state the fold digest for a content binding.
    pub content_digest: Option<TermId>,
}

/// The members and visible RDF fold of a checked PF-rollset catalogue.
#[derive(Debug)]
pub struct Catalogue {
    fold: RdfFold,
    index: CatalogueIndex,
    hash_algorithm: NonZeroU64,
    end: FileEnd,
    tail: Option<SegmentTip>,
}

impl Catalogue {
    /// The visible catalogue fold, including statements in the caller's vocabulary.
    #[must_use]
    pub const fn fold(&self) -> &RdfFold {
        &self.fold
    }

    /// The unique catalogue node.
    #[must_use]
    pub const fn node(&self) -> TermId {
        self.index.node
    }

    /// The predicate and datatype of the order values, as handles in the fold.
    #[must_use]
    pub const fn order_definition(&self) -> [TermId; 2] {
        [self.index.order_predicate, self.index.order_datatype]
    }

    /// Hash algorithm declared by the first segment of the catalogue.
    #[must_use]
    pub const fn hash_algorithm(&self) -> NonZeroU64 {
        self.hash_algorithm
    }

    /// Members in increasing ordinal order.
    #[must_use]
    pub fn members(&self) -> &[CatalogueMember] {
        &self.index.members
    }

    /// The original image's end relative to its last valid commit.
    #[must_use]
    pub const fn end(&self) -> FileEnd {
        self.end
    }
}

/// Why a PF-rollset catalogue could not be read or written.
#[derive(Debug)]
#[non_exhaustive]
pub enum CatalogueError {
    /// The underlying read refused the input or withheld content.
    Read(Box<ReadError>),
    /// The readable whole file does not declare PF-rollset.
    NotRollSet,
    /// The first structural check failure in the whole-file report.
    Profile(ProfileViolation),
    /// A checked catalogue lacks required native fold or opener evidence.
    MissingEvidence,
    /// The supplied unit has no complete committed generation two fold.
    UnsealedMember,
    /// A sealed member's caller-defined page metadata is unusable.
    MemberPages(RollSetError),
    /// The allocator refused catalogue storage.
    Resource(TryReserveError),
    /// An authored term, value or statement was refused.
    Fold(FoldError),
    /// The native writer could not encode the segment.
    Write(SegmentWriteError),
    /// The sink refused a write or flush.
    Io(io::Error),
    /// The sink may contain a partial append and requires recovery.
    WriterFailed,
    /// The catalogue or predicate names are invalid or ambiguous.
    Settings,
    /// The existing bytes do not name an appendable catalogue with these settings.
    AppendHistory,
    /// The member identity is invalid or already used by the catalogue.
    MemberIdentity,
    /// The member has a different ordinal than the next append requires.
    Ordinal {
        /// The ordinal of the next entry.
        expected: u64,
        /// The supplied member ordinal.
        actual: u64,
    },
    /// Event bounds require the caller's event predicates.
    EventPredicates,
    /// A catalogue member has unavailable or malformed tick bounds.
    MemberTimes(u64),
}

impl fmt::Display for CatalogueError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read(error) => write!(f, "catalogue read failed: {error}"),
            Self::NotRollSet => f.write_str("the file does not declare PF-rollset"),
            Self::Profile(finding) => {
                write!(
                    f,
                    "rollset catalogue check {} failed",
                    finding.check.number()
                )
            }
            Self::MissingEvidence => f.write_str("catalogue fold or opener evidence is missing"),
            Self::UnsealedMember => {
                f.write_str("a member requires a complete committed generation two fold")
            }
            Self::MemberPages(error) => write!(f, "member page metadata refused: {error}"),
            Self::Resource(error) => write!(f, "catalogue storage refused: {error}"),
            Self::Fold(error) => write!(f, "catalogue fold refused: {error}"),
            Self::Write(error) => write!(f, "catalogue segment refused: {error}"),
            Self::Io(error) => write!(f, "catalogue append failed: {error}"),
            Self::WriterFailed => f.write_str("recover the catalogue after the failed append"),
            Self::Settings => f.write_str("catalogue settings require distinct valid IRI names"),
            Self::AppendHistory => {
                f.write_str("the catalogue history cannot be appended with these settings")
            }
            Self::MemberIdentity => {
                f.write_str("the member requires a distinct unused IRI identity")
            }
            Self::Ordinal { expected, actual } => {
                write!(f, "catalogue expects ordinal {expected}, got {actual}")
            }
            Self::EventPredicates => f.write_str("supply predicates for both event bounds"),
            Self::MemberTimes(ordinal) => write!(f, "member {ordinal} has unusable time bounds"),
        }
    }
}

impl std::error::Error for CatalogueError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Read(error) => Some(error.as_ref()),
            Self::Resource(error) => Some(error),
            Self::Fold(error) => Some(error),
            Self::Write(error) => Some(error),
            Self::Io(error) => Some(error),
            Self::MemberPages(error) => Some(error),
            _ => None,
        }
    }
}

impl purrdf_hash::error::StructuredError for CatalogueError {
    purrdf_hash::error_visit! {
        Read(cause) => "gts-roll-set-catalogue-read" { "cause" => Cause(cause.as_ref()) },
        NotRollSet => "gts-roll-set-catalogue-profile-missing" {},
        Profile(finding) => "gts-roll-set-catalogue-profile" {
            "profile" => Unsigned(u128::from(finding.check.profile() as u8)),
            "check" => Unsigned(u128::from(finding.check.number())),
            "segment" => Unsigned(u128::from(finding.segment)),
            "position" => Value(finding.position.map_or(ErrorValue::Absent, |value| ErrorValue::Unsigned(u128::from(value)))),
            "offset" => Value(finding.offset.map_or(ErrorValue::Absent, |value| ErrorValue::ByteCount(u128::from(value)))),
            "length" => Value(finding.length.map_or(ErrorValue::Absent, |value| ErrorValue::ByteCount(u128::from(value)))),
            "count" => Value(finding.count.map_or(ErrorValue::Absent, |value| ErrorValue::Unsigned(u128::from(value)))),
        },
        MissingEvidence => "gts-roll-set-catalogue-evidence" {},
        UnsealedMember => "gts-roll-set-catalogue-unsealed-member" {},
        MemberPages(cause) => "gts-roll-set-catalogue-member-pages" { "cause" => Cause(cause) },
        Resource(cause) => "gts-roll-set-catalogue-resource" { "cause" => Cause(cause) },
        Fold(cause) => "gts-roll-set-catalogue-fold" { "cause" => Cause(cause) },
        Write(cause) => "gts-roll-set-catalogue-write" { "cause" => Cause(cause) },
        Io(cause) => "gts-roll-set-catalogue-io" { "cause" => Cause(cause) },
        WriterFailed => "gts-roll-set-catalogue-writer-failed" {},
        Settings => "gts-roll-set-catalogue-settings" {},
        AppendHistory => "gts-roll-set-catalogue-append-history" {},
        MemberIdentity => "gts-roll-set-catalogue-member-identity" {},
        Ordinal { expected, actual } => "gts-roll-set-catalogue-ordinal" {
            "expected" => Unsigned(u128::from(*expected)), "actual" => Unsigned(u128::from(*actual)),
        },
        EventPredicates => "gts-roll-set-catalogue-event-predicates" {},
        MemberTimes(ordinal) => "gts-roll-set-catalogue-member-times" {
            "ordinal" => Unsigned(u128::from(*ordinal)),
        },
    }
}

impl CatalogueError {
    pub(super) fn read(error: ReadError) -> Self {
        match try_boxed(error) {
            Ok(error) => Self::Read(error),
            Err(error) => Self::Resource(error),
        }
    }
}

/// Read a complete PF-rollset catalogue from its GTS bytes.
///
/// The projection retains the visible fold and uses the catalogue's ordinals.
/// The read checks only the catalogue's own statements. It opens no member files.
///
/// # Errors
/// Returns a native read refusal, a missing profile declaration, a failed
/// profile check or an allocation refusal. An incomplete last item returns the
/// native framing failure. A complete uncommitted suffix is visible through
/// [`Catalogue::end`].
pub fn read_catalogue(
    bytes: &[u8],
    limits: ReadLimits,
    signatures: &SignatureInputs<'_>,
    sealing: Option<&SealingInputs>,
) -> Result<Catalogue, CatalogueError> {
    let ReadGraph::Second(graph) =
        read_with_inputs(bytes, limits, signatures, sealing).map_err(CatalogueError::read)?
    else {
        return Err(CatalogueError::NotRollSet);
    };
    let graph = graph
        .require_complete_content()
        .map_err(CatalogueError::read)?;
    if !graph
        .profile_declarations
        .iter()
        .any(|declaration| declaration.profile == Profile::RollSet)
    {
        return Err(CatalogueError::NotRollSet);
    }
    if let Some(finding) = graph
        .profile_violations
        .iter()
        .find(|finding| finding.check.profile() == Profile::RollSet)
    {
        return Err(CatalogueError::Profile(*finding));
    }
    let Some(OpenerState::Readable { hash_algorithm, .. }) = graph
        .segments_with_extents()
        .next()
        .and_then(|extent| extent.opener)
    else {
        return Err(CatalogueError::MissingEvidence);
    };
    let index = project(&graph)
        .map_err(CatalogueError::Resource)?
        .ok_or(CatalogueError::MissingEvidence)?;
    let end = graph.end;
    let tail = graph.append_tail.last_segment;
    let fold = graph.into_complete_rdf().map_err(CatalogueError::read)?;
    Ok(Catalogue {
        fold,
        index,
        hash_algorithm,
        end,
        tail,
    })
}

/// The caller's vocabulary for a receipt-ordered catalogue.
///
/// The ordering predicate names receipt times in the caller's clock units.
/// These unsigned values use `xsd:nonNegativeInteger`. Optional event
/// extrema use a distinct pair of caller predicates with the same datatype.
#[derive(Clone, Copy, Debug)]
pub struct CatalogueSettings<'a> {
    node: &'a str,
    receipt_predicate: &'a str,
    events: Option<[&'a str; 2]>,
}

impl<'a> CatalogueSettings<'a> {
    /// Supply the catalogue node IRI, receipt ordering predicate and optional
    /// event lower and upper predicates in that order.
    ///
    /// # Errors
    /// Returns an error if a name is not an absolute IRI or the event
    /// predicates collide with each other, the receipt predicate or a
    /// structural catalogue predicate.
    pub fn new(
        node: &'a str,
        receipt_predicate: &'a str,
        events: Option<[&'a str; 2]>,
    ) -> Result<Self, CatalogueError> {
        if !absolute(node) || !absolute(receipt_predicate) {
            return Err(CatalogueError::Settings);
        }
        if let Some([from, to]) = events
            && (from == to
                || [from, to].into_iter().any(|iri| {
                    !absolute(iri)
                        || iri == receipt_predicate
                        || iri == rdf::TYPE
                        || iri.starts_with("https://w3id.org/gts/pf/rollset#")
                }))
        {
            return Err(CatalogueError::Settings);
        }
        Ok(Self {
            node,
            receipt_predicate,
            events,
        })
    }
}

fn absolute(iri: &str) -> bool {
    matches!(purrdf_iri::is_absolute(iri), Ok(true))
}

/// The identity to bind when appending a sealed member.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub enum AuthoredBinding<'a> {
    /// Bind this checked content digest of the member's entire fold.
    Content(&'a [u8; DIGEST_LENGTH]),
    /// Bind the member's last checked head.
    Head,
    /// Bind the digest of the entire member file.
    Bytes,
}

/// The file and caller-assigned coordinates of a sealed roll-set member.
#[derive(Debug)]
pub struct SealedMember<'a> {
    /// Stable IRI identifying this member in its catalogue.
    pub identity: MemberIdentity,
    /// One-based member ordinal.
    pub ordinal: u64,
    /// Complete sealed unit bytes.
    pub bytes: &'a [u8],
}

/// Rebuild a receipt-ordered PF-rollset catalogue from sealed units.
///
/// The caller supplies the member identities and the page predicates. Physical
/// input order may differ from catalogue order. Every member uses the selected
/// identity binding. The returned bytes contain one committed segment per
/// member, or a committed catalogue declaration for an empty set.
///
/// # Errors
/// Returns a native read or writer refusal, unusable page metadata, an
/// uncommitted member, or an invalid, duplicate or nonconsecutive ordinal or
/// identity. No catalogue bytes are returned when a member fails.
pub fn rebuild_catalogue<'a>(
    units: impl IntoIterator<Item = SealedMember<'a>>,
    settings: CatalogueSettings<'_>,
    vocabulary: &PageVocabulary,
    binding: CatalogueBinding,
    limits: ReadLimits,
    signatures: &SignatureInputs<'_>,
    sealing: Option<&SealingInputs>,
) -> Result<Vec<u8>, CatalogueError> {
    let mut ordered = Vec::new();
    for unit in units {
        crate::v2::fields::push(&mut ordered, unit).map_err(CatalogueError::Resource)?;
    }
    ordered.sort_unstable_by_key(|unit| unit.ordinal);
    if ordered.is_empty() {
        let (fold, _) = catalogue_fold(settings).map_err(CatalogueError::Fold)?;
        return encode_segment(&fold, None).map(|(bytes, _)| bytes);
    }
    let mut writer = CatalogueWriter::new(Buffer::default(), settings);
    for unit in ordered {
        writer.append_sealed(unit, vocabulary, binding, limits, signatures, sealing)?;
    }
    Ok(writer.into_inner().into_inner())
}

/// Appends one committed PF-rollset segment for each sealed member.
#[derive(Debug)]
pub struct CatalogueWriter<'a, W> {
    sink: W,
    settings: CatalogueSettings<'a>,
    members: FastSet<String>,
    predecessor: Option<String>,
    tail: Option<SegmentTip>,
    failed: bool,
}

impl<'a, W: Write> CatalogueWriter<'a, W> {
    /// Start a receipt-ordered catalogue on an empty sink.
    pub fn new(sink: W, settings: CatalogueSettings<'a>) -> Self {
        Self {
            sink,
            settings,
            members: FastSet::default(),
            predecessor: None,
            tail: None,
            failed: false,
        }
    }

    /// Resume with the sink positioned immediately after the checked,
    /// committed catalogue bytes. The caller holds exclusive write access
    /// from reading those bytes until the append sequence finishes and uses
    /// the same tick size and event predicates.
    ///
    /// # Errors
    /// Returns an error if the catalogue or ordering declaration mismatches,
    /// the hash is unavailable to the writer, the history is uncommitted, or
    /// any prior identity cannot be named by a new segment.
    pub fn resume(
        sink: W,
        settings: CatalogueSettings<'a>,
        catalogue: &Catalogue,
    ) -> Result<Self, CatalogueError> {
        let iri = |id| match catalogue.fold().term(id) {
            Some(Term::Iri(iri)) => Some(iri.as_ref()),
            _ => None,
        };
        let [predicate, datatype] = catalogue.order_definition();
        if !committed(catalogue.end)
            || catalogue.hash_algorithm().get() != crate::v2::BLAKE3_256
            || catalogue
                .tail
                .and_then(|(head, ordinal)| Lineage::next(head, ordinal))
                .is_none()
            || iri(catalogue.node()) != Some(settings.node)
            || iri(predicate) != Some(settings.receipt_predicate)
            || iri(datatype) != Some(XSD_NON_NEGATIVE_INTEGER)
        {
            return Err(CatalogueError::AppendHistory);
        }
        let mut writer = Self::new(sink, settings);
        writer.tail = catalogue.tail;
        writer
            .members
            .try_reserve(catalogue.members().len())
            .map_err(CatalogueError::Resource)?;
        for member in catalogue.members() {
            let id = iri(member.node).ok_or(CatalogueError::AppendHistory)?;
            if id == settings.node || !absolute(id) {
                return Err(CatalogueError::AppendHistory);
            }
            if let Some(previous) = writer.predecessor.replace(copy_iri(id)?) {
                writer.members.insert(previous);
            }
        }
        Ok(writer)
    }

    /// Read a sealed member once, derive its metadata and append its committed
    /// catalogue segment. A content binding enables whole-fold labelling with
    /// its standard limits if the caller supplies none.
    ///
    /// # Errors
    /// Returns a native read, metadata or append refusal, or an error for an
    /// uncommitted unit, unsupported hash or unavailable content identity.
    pub fn append_sealed(
        &mut self,
        unit: SealedMember<'_>,
        vocabulary: &PageVocabulary,
        binding: CatalogueBinding,
        mut limits: ReadLimits,
        signatures: &SignatureInputs<'_>,
        sealing: Option<&SealingInputs>,
    ) -> Result<(), CatalogueError> {
        if self.failed {
            return Err(CatalogueError::WriterFailed);
        }
        if binding == CatalogueBinding::Content {
            limits.labelling.get_or_insert_default();
        }
        let ReadGraph::Second(graph) = read_with_inputs(unit.bytes, limits, signatures, sealing)
            .map_err(CatalogueError::read)?
        else {
            return Err(CatalogueError::UnsealedMember);
        };
        let graph = graph
            .require_complete_content()
            .map_err(CatalogueError::read)?;
        if !committed(graph.end) {
            return Err(CatalogueError::UnsealedMember);
        }
        let head =
            bound_head(&graph, crate::v2::BLAKE3_256).ok_or(CatalogueError::MissingEvidence)?;
        let content = content_digest(&graph);
        let binding = match binding {
            CatalogueBinding::Content => {
                AuthoredBinding::Content(content.as_ref().ok_or(CatalogueError::MissingEvidence)?)
            }
            CatalogueBinding::Head => AuthoredBinding::Head,
            CatalogueBinding::Bytes => AuthoredBinding::Bytes,
        };
        let fold = graph.into_complete_rdf().map_err(CatalogueError::read)?;
        let summary = summarize_fold(&fold, vocabulary, crate::wire::blake3_256(unit.bytes))
            .map_err(CatalogueError::MemberPages)?;
        self.append(
            &summary.into_member(unit.identity, unit.ordinal),
            &head,
            binding,
        )
    }

    /// Append a sealed member and flush its committed segment.
    ///
    /// `head` is the checked last segment head of the sealed file. For a
    /// content binding, supply the checked file-fold digest. All digests use
    /// the catalogue's BLAKE3-256 algorithm.
    ///
    /// # Errors
    /// Returns an error for a duplicate or invalid identity, an unexpected
    /// ordinal, unmapped event bounds, or a storage, sink or native writer
    /// refusal. A failed sink write or flush prevents further appends.
    pub fn append(
        &mut self,
        member: &RollSetMember,
        head: &[u8; DIGEST_LENGTH],
        binding: AuthoredBinding<'_>,
    ) -> Result<(), CatalogueError> {
        if self.failed {
            return Err(CatalogueError::WriterFailed);
        }
        let name = member.identity().as_str();
        if name == self.settings.node
            || self.predecessor.as_deref() == Some(name)
            || self.members.contains(name)
            || !absolute(name)
        {
            return Err(CatalogueError::MemberIdentity);
        }
        let expected = self.members.len() as u64 + u64::from(self.predecessor.is_some()) + 1;
        if member.ordinal() != expected {
            return Err(CatalogueError::Ordinal {
                expected,
                actual: member.ordinal(),
            });
        }
        if self.settings.events.is_none() && member.events().is_some() {
            return Err(CatalogueError::EventPredicates);
        }
        self.members
            .try_reserve(1)
            .map_err(CatalogueError::Resource)?;
        let id = copy_iri(name)?;
        let fold = member_fold(
            self.settings,
            self.predecessor.as_deref(),
            member,
            head,
            binding,
        )
        .map_err(CatalogueError::Fold)?;
        let lineage = self
            .tail
            .as_ref()
            .map(|(head, ordinal)| {
                Lineage::next(head, *ordinal).ok_or(CatalogueError::AppendHistory)
            })
            .transpose()?;
        let (bytes, segment_head) = encode_segment(&fold, lineage)?;
        if let Err(error) = self.sink.write_all(&bytes).and_then(|()| self.sink.flush()) {
            self.failed = true;
            return Err(CatalogueError::Io(error));
        }
        if let Some(previous) = self.predecessor.replace(id) {
            self.members.insert(previous);
        }
        self.tail = Some((segment_head, lineage.map(|link| link.ordinal.get())));
        Ok(())
    }

    /// Return the sink, including any partial bytes left by a refused write.
    pub fn into_inner(self) -> W {
        self.sink
    }
}

fn committed(end: FileEnd) -> bool {
    matches!(end, FileEnd::AtValidCommit | FileEnd::AtAuthenticatedCommit)
}

pub(super) fn bound_head(graph: &RdfGraph<'_>, algorithm: u64) -> Option<[u8; DIGEST_LENGTH]> {
    uses_hash(graph, algorithm)
        .then(|| graph.append_tail.last_segment.map(|(head, _)| head))
        .flatten()
}

pub(super) fn uses_hash(graph: &RdfGraph<'_>, algorithm: u64) -> bool {
    let mut segments = graph.segments_with_extents().peekable();
    segments.peek().is_some()
        && segments.all(|segment| {
            matches!(segment.opener, Some(OpenerState::Readable { hash_algorithm, .. }) if hash_algorithm.get() == algorithm)
        })
}

pub(super) fn content_digest(graph: &RdfGraph<'_>) -> Option<[u8; DIGEST_LENGTH]> {
    graph
        .read_labelling()?
        .file
        .as_ref()
        .ok()?
        .as_ref()?
        .content_digest
}

fn encode_segment(
    fold: &RdfFold,
    lineage: Option<Lineage<&[u8; DIGEST_LENGTH]>>,
) -> Result<(Vec<u8>, [u8; DIGEST_LENGTH]), CatalogueError> {
    let mut segment =
        SegmentWriter::new_roll_set(Buffer::default(), lineage).map_err(CatalogueError::Io)?;
    segment.add_rdf(fold).map_err(CatalogueError::Write)?;
    let head = segment.add_commit().map_err(CatalogueError::Write)?;
    Ok((segment.into_inner().into_inner(), head))
}

fn copy_iri(iri: &str) -> Result<String, CatalogueError> {
    let mut owned = String::new();
    owned
        .try_reserve_exact(iri.len())
        .map_err(CatalogueError::Resource)?;
    owned.push_str(iri);
    Ok(owned)
}

fn member_fold(
    settings: CatalogueSettings<'_>,
    predecessor: Option<&str>,
    member: &RollSetMember,
    head: &[u8; DIGEST_LENGTH],
    binding: AuthoredBinding<'_>,
) -> Result<RdfFold, FoldError> {
    let (mut fold, catalogue) = catalogue_fold(settings)?;
    let node = iri_term(&mut fold, member.identity().as_str())?;
    let member_type = iri_term(&mut fold, MEMBER)?;
    let (binds, content_digest) = match binding {
        AuthoredBinding::Content(digest) => (BIND_CONTENT, Some(digest)),
        AuthoredBinding::Head => (BIND_HEAD, None),
        AuthoredBinding::Bytes => (BIND_BYTES, None),
    };
    let binds = iri_term(&mut fold, binds)?;
    let types = iri_term(&mut fold, rdf::TYPE)?;
    fold.add_line(Line::Quad([node, types, member_type], None))?;
    for (subject, property, object) in [
        (catalogue, Property::Member, node),
        (node, Property::Binds, binds),
    ] {
        statement(&mut fold, subject, property.iri(), object)?;
    }
    for (property, value) in [
        (Property::Ordinal, TypedValue::Unsigned(member.ordinal())),
        (Property::Head, TypedValue::Octets(head)),
        (Property::FileDigest, TypedValue::Octets(member.digest())),
        (
            Property::EntryCount,
            TypedValue::Unsigned(member.records().get()),
        ),
        (
            Property::OrderMin,
            TypedValue::Unsigned(member.receipt().first()),
        ),
        (
            Property::OrderMax,
            TypedValue::Unsigned(member.receipt().last()),
        ),
    ] {
        value_statement(&mut fold, node, property.iri(), value)?;
    }
    if let Some(previous) = predecessor {
        let previous = iri_term(&mut fold, previous)?;
        statement(&mut fold, node, Property::Predecessor.iri(), previous)?;
    }
    if let Some(digest) = content_digest {
        value_statement(
            &mut fold,
            node,
            Property::ContentDigest.iri(),
            TypedValue::Octets(digest),
        )?;
    }
    if let (Some([from, to]), Some(events)) = (settings.events, member.events()) {
        value_statement(&mut fold, node, from, TypedValue::Unsigned(events.first()))?;
        value_statement(&mut fold, node, to, TypedValue::Unsigned(events.last()))?;
    }
    Ok(fold)
}

fn catalogue_fold(settings: CatalogueSettings<'_>) -> Result<(RdfFold, TermId), FoldError> {
    let mut fold = RdfFold::default();
    let node = iri_term(&mut fold, settings.node)?;
    let catalogue = iri_term(&mut fold, CATALOGUE)?;
    let predicate = iri_term(&mut fold, settings.receipt_predicate)?;
    let datatype = iri_term(&mut fold, XSD_NON_NEGATIVE_INTEGER)?;
    statement(&mut fold, node, rdf::TYPE, catalogue)?;
    statement(&mut fold, node, Property::OrderPredicate.iri(), predicate)?;
    statement(&mut fold, node, Property::OrderDatatype.iri(), datatype)?;
    Ok((fold, node))
}

fn iri_term(fold: &mut RdfFold, iri: &str) -> Result<TermId, FoldError> {
    fold.intern_term(Term::Iri(Cow::Borrowed(iri)))
}

fn statement(
    fold: &mut RdfFold,
    subject: TermId,
    predicate: &str,
    object: TermId,
) -> Result<(), FoldError> {
    let predicate = iri_term(fold, predicate)?;
    fold.add_line(Line::Quad([subject, predicate, object], None))
}

fn value_statement(
    fold: &mut RdfFold,
    subject: TermId,
    predicate: &str,
    value: TypedValue<'_>,
) -> Result<(), FoldError> {
    let object = fold.intern_literal_value(value)?;
    statement(fold, subject, predicate, object)
}
