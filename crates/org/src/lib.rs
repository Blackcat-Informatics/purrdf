// SPDX-FileCopyrightText: 2026 Blackcat Informatics Inc.
// SPDX-License-Identifier: MIT OR Apache-2.0 OR MulanPSL-2.0

//! Lossless Org syntax under an explicit vocabulary and bounds.
//!
//! Optimization guide: <https://blackcat-informatics.github.io/purrdf/guides/crates/org.html>

#![forbid(unsafe_code)]
#![doc = include_str!("../README.md")]

mod class;
mod edit;
mod error;
mod graph;
mod scan;

pub use error::{EditFault, GraphFault, IdentityFault, ProfileFault};
pub use graph::{author, decode_document, project};
use purrdf_core::{BaseIri, ContentDigest};
use purrdf_hash::{Domain, frame::frame_le_into, sha2::Sha256};
use purrdf_lex::allocation::{Memory, Resident};
use std::ops::Range;

const PROFILE_DOMAIN: Domain = Domain::new(b"purrdf-org-profile-v1");
const DOCUMENT_DOMAIN: Domain = Domain::new(b"purrdf-org-document-v1");

/// Original refusal and its context. No document text is included in diagnostics.
#[derive(Debug)]
#[non_exhaustive]
pub enum OrgError {
    /// An invalid absolute identifier.
    Iri(purrdf_core::IriError),
    /// The native dataset rejected a term or statement.
    Rdf(purrdf_core::RdfDiagnostic),
    /// The shared byte cover failed to reconstruct.
    Cover(purrdf_core::cover::ReconstructError),
    /// The allocation account refused growth.
    Storage(purrdf_lex::allocation::StorageError),
    /// The source is not UTF-8; the native cause carries the valid prefix
    /// length and the length of the invalid sequence.
    Utf8(std::str::Utf8Error),
    /// A carrier integer field does not parse as an unsigned 32-bit integer;
    /// the local field name and the native cause (syntax or range).
    Integer(&'static str, std::num::ParseIntError),
    /// Invalid configuration.
    Profile(ProfileFault),
    /// Resource and inclusive maximum.
    Limit(&'static str, usize),
    /// Invalid carrier graph or authored draft.
    Graph(GraphFault),
    /// An authored ID does not identify one heading.
    Identity(IdentityFault),
    /// Revision differs from the caller's base.
    Stale,
    /// Occurrence and violated edit constraint.
    Edit(usize, EditFault),
}

impl std::fmt::Display for OrgError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Iri(e) => e.fmt(f),
            Self::Rdf(e) => e.fmt(f),
            Self::Cover(e) => e.fmt(f),
            Self::Storage(e) => e.fmt(f),
            Self::Utf8(e) => write!(f, "invalid Org UTF-8 at byte {}", e.valid_up_to()),
            Self::Integer(field, e) => write!(f, "invalid Org integer field {field}: {e}"),
            Self::Profile(fault) => write!(f, "invalid Org profile: {fault}"),
            Self::Limit(resource, limit) => write!(f, "Org {resource} exceeds {limit}"),
            Self::Graph(fault) => write!(f, "invalid Org graph: {fault}"),
            Self::Identity(fault) => write!(f, "Org ID does not identify one heading: {fault}"),
            Self::Stale => f.write_str("Org revision changed"),
            Self::Edit(at, fault) => write!(f, "Org occurrence {at}: {fault}"),
        }
    }
}

thin_rust_error::error_sources!(
    OrgError,
    patterns Self::Iri(e) => e,
    Self::Rdf(e) => e,
    Self::Cover(e) => e,
    Self::Storage(e) => e,
    Self::Utf8(e) => e,
    Self::Integer(_, e) => e,
);
thin_rust_error::variant_from!(OrgError {
    Iri(purrdf_core::IriError), Rdf(purrdf_core::RdfDiagnostic),
    Cover(purrdf_core::cover::ReconstructError), Storage(purrdf_lex::allocation::StorageError)
});

impl thin_rust_error::StructuredError for OrgError {
    thin_rust_error::error_visit! {
        Iri(e) => "org-iri" { "cause" => Cause(e) },
        Rdf(e) => "org-rdf" { "cause" => Cause(e) },
        Cover(e) => "org-cover" { "cause" => Cause(e) },
        Storage(e) => "org-storage" { "cause" => Cause(e) },
        Utf8(e) => "org-utf8" { "cause" => Cause(e) },
        Integer(field, e) => "org-integer" { "field" => Code(field), "cause" => Cause(e) },
        Profile(fault) => "org-profile" { "fault" => Record(fault) },
        Limit(resource, limit) => "org-limit" { "resource" => Code(resource), "limit" => Unsigned(*limit as u128) },
        Graph(fault) => "org-graph" { "fault" => Record(fault) },
        Identity(fault) => "org-identity" { "fault" => Record(fault) },
        Stale => "org-stale" {},
        Edit(at, fault) => "org-edit" { "at" => Unsigned(*at as u128), "fault" => Record(fault) },
    }
}

/// Inclusive admission limits for one document.
#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Total UTF-8 source bytes.
    pub bytes: u32,
    /// Physical lines and structural details combined.
    pub nodes: u32,
    /// Maximum heading star count.
    pub depth: u32,
}

/// Version one binds the vocabulary, TODO vocabulary and resource limits.
#[derive(Debug)]
pub struct Profile<'a> {
    base: &'a str,
    tasks: &'a [&'a str],
    limits: Limits,
    identity: ContentDigest,
}

impl<'a> Profile<'a> {
    /// Select a namespace ending in slash or hash and ordered, case-sensitive TODO words.
    ///
    /// # Errors
    /// [`OrgError::Profile`] names the cause: an overlong namespace, a namespace
    /// without a slash or hash ending, too many words, a zero limit, or an
    /// empty, overlong, whitespace-bearing or repeated word. A namespace that
    /// is not an absolute IRI returns [`OrgError::Iri`].
    pub fn new(base: &'a str, tasks: &'a [&'a str], limits: Limits) -> Result<Self, OrgError> {
        let fault = |f| Err(OrgError::Profile(f));
        if base.len() > 2048 {
            return fault(ProfileFault::NamespaceLength);
        }
        if !base.ends_with(['/', '#']) {
            return fault(ProfileFault::NamespaceSuffix);
        }
        if tasks.len() > 256 {
            return fault(ProfileFault::TaskCount);
        }
        for (name, value) in [
            ("bytes", limits.bytes),
            ("nodes", limits.nodes),
            ("depth", limits.depth),
        ] {
            if value == 0 {
                return fault(ProfileFault::ZeroLimit(name));
            }
        }
        BaseIri::parse(base)?;
        let mut bytes = Sha256::new();
        frame_le_into(&mut bytes, PROFILE_DOMAIN.as_bytes());
        frame_le_into(&mut bytes, base.as_bytes());
        for (i, word) in tasks.iter().enumerate() {
            if word.is_empty() {
                return fault(ProfileFault::TaskEmpty(i));
            }
            if word.len() > 128 {
                return fault(ProfileFault::TaskLength(i));
            }
            if word.contains([' ', '\t', '\r', '\n']) {
                return fault(ProfileFault::TaskWhitespace(i));
            }
            if tasks[..i].contains(word) {
                return fault(ProfileFault::TaskDuplicate(i));
            }
            frame_le_into(&mut bytes, word.as_bytes());
        }
        for value in [limits.bytes, limits.nodes, limits.depth] {
            bytes.update(&value.to_le_bytes());
        }
        Ok(Self {
            base,
            tasks,
            limits,
            identity: ContentDigest::from_raw(bytes.finalize()),
        })
    }
}

/// Structural line or detail. Spelling in the graph is the variant name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum Kind {
    /// Heading line.
    Heading,
    /// Leading stars.
    Level,
    /// Configured task keyword.
    Todo,
    /// Priority cookie.
    Priority,
    /// Heading title.
    Title,
    /// Individual tag name.
    Tag,
    /// Planning line.
    Planning,
    /// Schedule keyword.
    Scheduled,
    /// Deadline keyword.
    Deadline,
    /// Completion keyword.
    Closed,
    /// Drawer opener.
    Drawer,
    /// Property drawer opener.
    Properties,
    /// Logbook opener.
    Logbook,
    /// Drawer terminator.
    EndDrawer,
    /// Property declaration.
    Property,
    /// Property key.
    Key,
    /// Property value.
    Value,
    /// Authored ID value.
    Id,
    /// Active or inactive timestamp.
    Timestamp,
    /// Repeater token.
    Repeater,
    /// Bracket link.
    Link,
    /// Attachment link.
    Attachment,
    /// Org citation.
    Citation,
    /// List item.
    ListItem,
    /// Checkbox cookie.
    Checkbox,
    /// Table row.
    Table,
    /// Source block opener.
    Source,
    /// Other block opener.
    Block,
    /// Opaque block body.
    Body,
    /// Matching block terminator.
    EndBlock,
    /// Comment line.
    Comment,
    /// Keyword or include.
    Directive,
    /// Diary expression.
    Diary,
    /// Unclassified line.
    Text,
    /// Blank line.
    Blank,
}

impl Kind {
    /// The variant name, which is also the local name of its RDF class.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Heading => "Heading",
            Self::Level => "Level",
            Self::Todo => "Todo",
            Self::Priority => "Priority",
            Self::Title => "Title",
            Self::Tag => "Tag",
            Self::Planning => "Planning",
            Self::Scheduled => "Scheduled",
            Self::Deadline => "Deadline",
            Self::Closed => "Closed",
            Self::Drawer => "Drawer",
            Self::Properties => "Properties",
            Self::Logbook => "Logbook",
            Self::EndDrawer => "EndDrawer",
            Self::Property => "Property",
            Self::Key => "Key",
            Self::Value => "Value",
            Self::Id => "Id",
            Self::Timestamp => "Timestamp",
            Self::Repeater => "Repeater",
            Self::Link => "Link",
            Self::Attachment => "Attachment",
            Self::Citation => "Citation",
            Self::ListItem => "ListItem",
            Self::Checkbox => "Checkbox",
            Self::Table => "Table",
            Self::Source => "Source",
            Self::Block => "Block",
            Self::Body => "Body",
            Self::EndBlock => "EndBlock",
            Self::Comment => "Comment",
            Self::Directive => "Directive",
            Self::Diary => "Diary",
            Self::Text => "Text",
            Self::Blank => "Blank",
        }
    }
}

/// A physical line covers its ending. Detail spans cover their exact lexical form.
#[derive(Clone, Debug)]
pub struct Node {
    /// Recognized syntax.
    pub kind: Kind,
    /// Half-open byte offsets into the source.
    pub span: Range<usize>,
    /// Index of the containing occurrence, or none at document level.
    pub parent: Option<usize>,
    /// Whether this is a member of the disjoint line cover.
    pub line: bool,
}

/// Immutable source and flat, ordered occurrence arena.
#[derive(Debug)]
pub struct Document<'a> {
    source: &'a str,
    text: &'a str,
    nodes: Vec<Node>,
    profile: ContentDigest,
    id: String,
    digest: ContentDigest,
}

/// One whole line to insert. The text carries no line ending; the document's
/// own ending is appended.
#[derive(Clone, Copy, Debug)]
pub struct NewLine<'a> {
    /// The kind the line must parse as.
    pub kind: Kind,
    /// Exact spelling without a line ending.
    pub text: &'a str,
}

/// A localized change selected against one immutable document revision.
#[derive(Clone, Copy, Debug)]
#[non_exhaustive]
pub enum Edit<'a> {
    /// Replace the spelling of one detail, or the content of one line without
    /// its ending, by `value`. The occurrence must be of `kind` and parse as
    /// that kind afterwards.
    Replace {
        /// Zero-based node ordinal.
        index: usize,
        /// Required syntactic type.
        kind: Kind,
        /// Exact replacement spelling.
        value: &'a str,
    },
    /// Insert whole lines before the line `before`, or at the end of the
    /// document when `before` is the node count. Each inserted line parses as
    /// its stated kind with parent `under` (a line ordinal, or none for the
    /// document level) or an earlier line of the same insertion.
    Insert {
        /// Line ordinal to insert before, or the node count.
        before: usize,
        /// Line ordinal of the containing occurrence, or none.
        under: Option<usize>,
        /// Lines in order.
        lines: &'a [NewLine<'a>],
    },
    /// Remove one whole line with its ending. The line must be of `kind`.
    Remove {
        /// Zero-based node ordinal of a line.
        index: usize,
        /// Required syntactic type.
        kind: Kind,
    },
}

impl Document<'_> {
    /// Content-addressed revision IRI. The source IRI survives edits.
    pub fn id(&self) -> &str {
        &self.id
    }
    /// Ordered lines and details.
    pub fn nodes(&self) -> &[Node] {
        &self.nodes
    }
    /// Original spelling for an in-bounds ordinal.
    pub fn spelling(&self, index: usize) -> Option<&str> {
        self.nodes
            .get(index)
            .map(|node| &self.text[node.span.clone()])
    }
    /// Resolve one authored ID to its heading.
    ///
    /// # Errors
    /// [`OrgError::Identity`] with [`IdentityFault::Empty`] for an empty ID,
    /// `Missing` when no property carries it, `Repeated` when several do and
    /// `Unowned` when the one property is in the zeroth section.
    pub fn heading(&self, id: &str) -> Result<usize, OrgError> {
        let fault = |f| Err(OrgError::Identity(f));
        if id.is_empty() {
            return fault(IdentityFault::Empty);
        }
        let mut hits = self
            .nodes
            .iter()
            .filter(|n| n.kind == Kind::Id && &self.text[n.span.clone()] == id);
        let Some(first) = hits.next() else {
            return fault(IdentityFault::Missing);
        };
        if hits.next().is_some() {
            return fault(IdentityFault::Repeated);
        }
        let mut index = first.parent;
        while let Some(i) = index {
            if self.nodes[i].kind == Kind::Heading {
                return Ok(i);
            }
            index = self.nodes[i].parent;
        }
        // The property sits in the zeroth section, above every heading.
        fault(IdentityFault::Unowned)
    }
}

fn bounded_append(
    out: &mut String,
    part: &str,
    profile: &Profile<'_>,
    memory: &mut Memory<'_, Resident>,
) -> Result<(), OrgError> {
    let max = profile.limits.bytes as usize;
    if part.len() > max.saturating_sub(out.len()) {
        return Err(OrgError::Limit("bytes", max));
    }
    memory.push_str(out, part)?;
    Ok(())
}

/// Parse UTF-8 without executing Org constructs or reading external state.
///
/// # Errors
/// Rejects invalid or overlong source IRIs, invalid encoding, exhausted limits
/// and storage refusals. Unrecognized syntax retains its exact bytes.
pub fn analyze<'a>(
    source: &'a str,
    bytes: &'a [u8],
    profile: &Profile<'_>,
) -> Result<Document<'a>, OrgError> {
    if source.len() > 8192 {
        return Err(OrgError::Limit("source IRI", 8192));
    }
    BaseIri::parse(source)?;
    if bytes.len() > profile.limits.bytes as usize {
        return Err(OrgError::Limit("bytes", profile.limits.bytes as usize));
    }
    let text = std::str::from_utf8(bytes).map_err(OrgError::Utf8)?;
    let nodes = scan::parse(text, profile)?;
    let digest = ContentDigest::of(bytes);
    let mut key = Sha256::new();
    frame_le_into(&mut key, DOCUMENT_DOMAIN.as_bytes());
    frame_le_into(&mut key, source.as_bytes());
    key.update(profile.identity.as_bytes());
    key.update(digest.as_bytes());
    let revision = ContentDigest::from_raw(key.finalize());
    let id = Memory::new(&mut Resident).format(&format_args!("urn:purrdf:org:{revision}"))?;
    Ok(Document {
        source,
        text,
        nodes,
        digest,
        id,
        profile: profile.identity,
    })
}
